//! Phase 0' / STAB-1 端到端毒信防线与重启恢复验收。
//!
//! 1. 10,000 层嵌套 multipart 邮件经真实 IMAP 同步 → 不触发栈溢出 abort、安全降级落库、游标前进；
//! 2. 预置上次崩溃残留的 `in_flight` 标记（UID 1）→ 重启同步自动隔离 UID 1 降级存储、
//!    正常解析后续 UID 2、游标前进，彻底消除重启崩溃循环。

mod common;

use std::time::Duration;

use common::fake_mail::FakeMail;
use cordis::Context;
use maild::parse_guard::ParseGuard;
use maild::store::Store;
use maild::Accounts;

fn build_nested_multipart(levels: usize) -> Vec<u8> {
    let mut raw = Vec::with_capacity(levels * 64 + 128);
    raw.extend_from_slice(b"From: attacker@example.test\r\n");
    raw.extend_from_slice(b"To: victim@example.test\r\n");
    raw.extend_from_slice(b"Subject: Nested 10k Poison\r\n");
    for i in 0..levels {
        raw.extend_from_slice(
            format!("Content-Type: multipart/mixed; boundary=b{i}\r\n\r\n--b{i}\r\n").as_bytes(),
        );
    }
    raw.extend_from_slice(b"Content-Type: text/plain\r\n\r\nDeep leaf\r\n");
    for i in (0..levels).rev() {
        raw.extend_from_slice(format!("--b{i}--\r\n").as_bytes());
    }
    raw
}

fn plain_mail(subject: &str, body: &str) -> Vec<u8> {
    format!(
        "From: friend@example.test\r\n\
         To: victim@example.test\r\n\
         Subject: {subject}\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         \r\n\
         {body}\r\n"
    )
    .into_bytes()
}

fn assembly_toml(imap_port: u16, db_path: &str) -> String {
    format!(
        r#"
[plugins.store]
[plugins.store.config]
db_path = "{db_path}"

[[accounts]]
account = "e2e"
server = "127.0.0.1"
port = {imap_port}
username = "dev"
password = "dev"
"#
    )
}

async fn wait_until<F: Fn() -> bool>(what: &str, deadline: Duration, check: F) {
    let until = tokio::time::Instant::now() + deadline;
    while tokio::time::Instant::now() < until {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("超时: {what}");
}

#[tokio::test(flavor = "current_thread")]
async fn imap_sync_survives_10000_level_nested_multipart_and_advances_cursor() {
    let server = FakeMail::start().await.expect("假邮件服务器启动");
    server.deliver_to("INBOX", "", build_nested_multipart(10_000));
    server.deliver_to(
        "INBOX",
        "",
        plain_mail("Normal After Poison", "Hello world"),
    );
    let (uid1, uid2) = (1u32, 2u32);

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("mail.sqlite3");
    let ctx = Context::new();
    let mut assembly = maild::assemble(
        &ctx,
        &assembly_toml(server.imap_addr.port(), db_path.to_str().unwrap()),
    )
    .expect("装配成功");
    assert!(assembly.errors.is_empty(), "{:?}", assembly.errors);

    let accounts = ctx.get::<Accounts>().expect("accounts");
    tokio::time::timeout(
        Duration::from_secs(10),
        accounts.snapshot()[0].2.wait_online(),
    )
    .await
    .expect("10s 内在线");

    let store = ctx.get::<Store>().expect("store");
    let probe = store.clone();
    wait_until(
        "两封邮件均落库且游标前进",
        Duration::from_secs(10),
        || {
            probe.count_messages(Some("e2e"), Some("INBOX")).unwrap() == 2
                && probe
                    .folder_by_name("e2e", "INBOX")
                    .unwrap()
                    .and_then(|f| f.last_seen_uid)
                    .is_some_and(|cursor| cursor >= uid2)
        },
    )
    .await;

    let degraded = store
        .get_message("e2e", Some("INBOX"), &uid1.to_string())
        .unwrap()
        .expect("降级邮件应已落库");
    assert_eq!(degraded.sender, "attacker@example.test");
    assert_eq!(degraded.subject, "Nested 10k Poison");
    assert!(degraded.body_html.is_empty());
    assert!(
        !degraded.has_attachments,
        "纯文本叶子的深度超限降级邮件不得误标 has_attachments=true"
    );
    assert_eq!(degraded.attachments.len(), 1);
    assert_eq!(degraded.attachments[0].filename, "message.eml");

    let normal = store
        .get_message("e2e", Some("INBOX"), &uid2.to_string())
        .unwrap()
        .expect("后续正常邮件应正常落库");
    assert_eq!(normal.subject, "Normal After Poison");
    assert_eq!(normal.body, "Hello world");

    assembly.dispose().await;
}

#[tokio::test(flavor = "current_thread")]
async fn imap_sync_quarantines_preseeded_poison_pill_uid_and_advances_cursor() {
    let server = FakeMail::start().await.expect("假邮件服务器启动");
    server.deliver_to(
        "INBOX",
        "",
        plain_mail("Crashed Previously", "Should not be full-parsed"),
    );
    server.deliver_to("INBOX", "", plain_mail("Healthy Next", "Normal body"));
    let (uid1, uid2) = (1u32, 2u32);

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("mail.sqlite3");
    let guard = ParseGuard::from_db_path(db_path.to_str().unwrap()).unwrap();
    // 预置上一次进程在解析 UID 1 时崩溃遗留的 in_flight 标记。
    guard.mark_in_flight("e2e", "INBOX", uid1).unwrap();

    let ctx = Context::new();
    let mut assembly = maild::assemble(
        &ctx,
        &assembly_toml(server.imap_addr.port(), db_path.to_str().unwrap()),
    )
    .expect("装配成功");
    assert!(assembly.errors.is_empty(), "{:?}", assembly.errors);

    let accounts = ctx.get::<Accounts>().expect("accounts");
    tokio::time::timeout(
        Duration::from_secs(10),
        accounts.snapshot()[0].2.wait_online(),
    )
    .await
    .expect("10s 内在线");

    let store = ctx.get::<Store>().expect("store");
    let probe = store.clone();
    wait_until(
        "隔离邮件与后续正常邮件均落库且游标前进",
        Duration::from_secs(10),
        || {
            probe.count_messages(Some("e2e"), Some("INBOX")).unwrap() == 2
                && probe
                    .folder_by_name("e2e", "INBOX")
                    .unwrap()
                    .and_then(|f| f.last_seen_uid)
                    .is_some_and(|cursor| cursor >= uid2)
        },
    )
    .await;

    assert!(
        guard.is_quarantined("e2e", "INBOX", uid1),
        "UID 1 应已持久化进入隔离集合"
    );
    assert!(
        !guard.is_quarantined("e2e", "INBOX", uid2),
        "UID 2 不应被误隔离"
    );

    let quarantined = store
        .get_message("e2e", Some("INBOX"), &uid1.to_string())
        .unwrap()
        .expect("被隔离的邮件应以安全降级形式落库");
    assert_eq!(quarantined.subject, "Crashed Previously");
    assert!(
        !quarantined.body.contains("Should not be full-parsed"),
        "隔离路径不得执行完整 MIME 正文解析: {}",
        quarantined.body
    );
    assert!(
        !quarantined.has_attachments,
        "纯文本隔离邮件不得误标 has_attachments=true"
    );
    assert_eq!(quarantined.attachments.len(), 1);
    assert_eq!(quarantined.attachments[0].filename, "message.eml");

    let healthy = store
        .get_message("e2e", Some("INBOX"), &uid2.to_string())
        .unwrap()
        .expect("UID 2 应正常解析落库");
    assert_eq!(healthy.subject, "Healthy Next");
    assert_eq!(healthy.body, "Normal body");

    assembly.dispose().await;
}
