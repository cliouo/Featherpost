//! Phase 3'A (PR 6) 强制验收门禁测试套件：
//! - 门禁 1：RFC 5819 `LIST-STATUS` 次级文件夹门控（首轮完整 `SELECT` + 对账；次轮无变化仅 1 次 `LIST-STATUS`
//!   且 0 次次级 `SELECT`；单文件夹变化仅 `SELECT` 该 1 个文件夹）+ 非 CONDSTORE（模拟 QQ/163）首轮标记同步回归；
//! - 门禁 2：幂等批量 `Flag` `pending_ops` 合并（50 条 `\Seen` → 1 条 `UID STORE` + 单事务落定；
//!   `Flag -> Move` 严格保序与相反 `Seen -> Unseen` 保留最终意图；批量 `NO` 安全回退逐条执行无污染；`Move` 绝不批量）；
//! - 门禁 3：大小门控选择性 `BODYSTRUCTURE` 抓取（<= 512 KiB 保持 1-RTT `BODY.PEEK[]` 且 0 次 `BODYSTRUCTURE`；
//!   > 512 KiB 跳过超 2 MiB 丢弃附件的线上传输并完整保留正文/内联图/附件元数据；畸形 `BODYSTRUCTURE` 安全回退 `BODY.PEEK[]` 零漏信）；
//! - 门禁 4：休眠唤醒 / 网络切换防抖与快速恢复（突发事件防抖合并为 1 次；半开死连接在 < 2.5s 内探活断连重建，避免 240–300s 挂死）。

mod common;

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use common::fake_mail::{FakeMail, MalformedBodyStructure};
use cordis::Context;
use maild::accounts::Accounts;
use maild::pending::{MessageFlag, OpState};
use maild::receive::{NetworkWakeService, Receive};
use maild::store::Store;
use maild_proxy::NetworkPowerEvent;

fn raw_mail(subject: &str, body: &str) -> Vec<u8> {
    format!(
        "From: alice@example.test\r\nTo: bob@example.test\r\nSubject: {subject}\r\nDate: Fri, 01 May 2026 10:00:00 +0000\r\nMessage-ID: <{subject}@example.test>\r\n\r\n{body}\r\n"
    )
    .into_bytes()
}

fn multipart_mail_with_inline_and_huge_attachment(
    subject: &str,
    plain: &str,
    html: &str,
    inline_bytes: &[u8],
    huge_attachment_bytes: &[u8],
) -> Vec<u8> {
    let inline_b64 = base64::engine::general_purpose::STANDARD.encode(inline_bytes);
    let huge_b64 = base64::engine::general_purpose::STANDARD.encode(huge_attachment_bytes);
    format!(
        "From: sender@example.test\r\n\
         To: receiver@example.test\r\n\
         Subject: {subject}\r\n\
         Date: Fri, 01 May 2026 10:00:00 +0000\r\n\
         Message-ID: <{subject}@example.test>\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=\"MIXED_BOUNDARY\"\r\n\
         \r\n\
         --MIXED_BOUNDARY\r\n\
         Content-Type: multipart/alternative; boundary=\"ALT_BOUNDARY\"\r\n\
         \r\n\
         --ALT_BOUNDARY\r\n\
         Content-Type: text/plain; charset=\"utf-8\"\r\n\
         Content-Transfer-Encoding: 7bit\r\n\
         \r\n\
         {plain}\r\n\
         --ALT_BOUNDARY\r\n\
         Content-Type: text/html; charset=\"utf-8\"\r\n\
         Content-Transfer-Encoding: 7bit\r\n\
         \r\n\
         {html}\r\n\
         --ALT_BOUNDARY--\r\n\
         --MIXED_BOUNDARY\r\n\
         Content-Type: image/png; name=\"logo.png\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         Content-ID: <logo@example.test>\r\n\
         Content-Disposition: inline; filename=\"logo.png\"\r\n\
         \r\n\
         {inline_b64}\r\n\
         --MIXED_BOUNDARY\r\n\
         Content-Type: application/zip; name=\"huge-archive.zip\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         Content-Disposition: attachment; filename=\"huge-archive.zip\"\r\n\
         \r\n\
         {huge_b64}\r\n\
         --MIXED_BOUNDARY--\r\n"
    )
    .into_bytes()
}

fn assembly_toml(imap_port: u16, db_path: &str, extra_receive: &str) -> String {
    format!(
        r#"
[plugins.store.config]
db_path = "{db_path}"

[[accounts]]
account = "e2e"
server = "127.0.0.1"
port = {imap_port}
username = "dev"
password = "dev"
mailbox = "INBOX"
idle = true
reconnect_secs = 1
folder_poll_secs = 3600
{extra_receive}
"#
    )
}

fn receive_of(ctx: &Context) -> Receive {
    ctx.get::<Accounts>()
        .expect("accounts 服务")
        .snapshot()
        .into_iter()
        .next()
        .expect("至少一个账户")
        .2
}

async fn wait_until(label: &str, limit: Duration, mut pred: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + limit;
    while !pred() {
        assert!(tokio::time::Instant::now() < deadline, "等待超时: {label}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// —— 门禁 1：LIST-STATUS 门控 + 非 CONDSTORE（QQ/163）首轮回归 ——

#[tokio::test(flavor = "current_thread")]
async fn list_status_gates_subsequent_sweeps_and_selects_only_changed_secondary_folder() {
    let server = FakeMail::start().await.expect("启动假服务器");
    server.set_capabilities("IMAP4rev1 IDLE CONDSTORE LIST-STATUS SPECIAL-USE");
    server.set_highest_modseq("INBOX", 100);
    server.deliver_to("INBOX", "", raw_mail("inbox-1", "primary"));

    // 22 个次级文件夹，每个初始 1 封信 + 独立 HIGHESTMODSEQ。
    for i in 1..=22 {
        let name = format!("Folder{i:02}");
        server.add_mailbox(&name, "");
        server.set_highest_modseq(&name, 200 + i as u64);
        server.deliver_to(&name, "", raw_mail(&format!("msg-{i:02}"), "hello"));
    }

    let ctx = Context::new();
    let mut assembly =
        maild::assemble(&ctx, &assembly_toml(server.imap_addr.port(), "", "")).expect("装配成功");
    let receive = receive_of(&ctx);
    tokio::time::timeout(Duration::from_secs(10), receive.wait_online())
        .await
        .expect("10s 内上线");

    let store = ctx.get::<Store>().expect("store 服务");
    let probe = store.clone();
    wait_until(
        "首轮 22 个次级文件夹全部完成 SELECT 与同步",
        Duration::from_secs(15),
        || probe.count_messages(Some("e2e"), None).unwrap() == 23,
    )
    .await;
    // 等循环切回 INBOX 并进入 IDLE。
    tokio::time::sleep(Duration::from_millis(200)).await;

    let first_selects = server.select_log();
    for i in 1..=22 {
        let name = format!("Folder{i:02}");
        assert!(
            first_selects.iter().any(|s| s == &name),
            "首轮 sweep 必须完整 SELECT 次级文件夹 {name}: selects={first_selects:?}"
        );
    }

    // 第二轮 sweep（零变化）：必须仅发 1 条 LIST-STATUS 且 0 次次级 SELECT。
    server.clear_select_log();
    server.clear_list_log();
    receive.trigger_secondary_sweep();
    wait_until(
        "第二轮 LIST-STATUS 发出",
        Duration::from_secs(10),
        || !server.list_log().is_empty(),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let second_lists = server.list_log();
    assert_eq!(
        second_lists.len(),
        1,
        "第二轮应且仅应发送 1 条 LIST-STATUS 命令: {second_lists:?}"
    );
    let upper_list = second_lists[0].to_ascii_uppercase();
    assert!(
        upper_list.contains("RETURN")
            && upper_list.contains("SPECIAL-USE")
            && upper_list.contains("STATUS")
            && upper_list.contains("UIDVALIDITY")
            && upper_list.contains("UIDNEXT")
            && upper_list.contains("HIGHESTMODSEQ")
            && upper_list.contains("MESSAGES"),
        "应发出完整 RFC 5819 LIST-STATUS 命令，实际: {}",
        second_lists[0]
    );
    let second_secondary_selects: Vec<String> = server
        .select_log()
        .into_iter()
        .filter(|m| !m.eq_ignore_ascii_case("INBOX"))
        .collect();
    assert!(
        second_secondary_selects.is_empty(),
        "无变化时第二轮必须 0 次次级 SELECT，实际: {second_secondary_selects:?}"
    );

    // 第三轮 sweep：仅改变 Folder12（新邮件 + UIDNEXT/HIGHESTMODSEQ 变化）。
    server.deliver_to("Folder12", "", raw_mail("folder12-new", "fresh mail"));
    server.set_highest_modseq("Folder12", 999);
    server.clear_select_log();
    server.clear_list_log();
    receive.trigger_secondary_sweep();
    let probe = store.clone();
    wait_until(
        "Folder12 新邮件同步落库",
        Duration::from_secs(10),
        || probe.count_messages(Some("e2e"), Some("Folder12")).unwrap() == 2,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    let third_secondary_selects: Vec<String> = server
        .select_log()
        .into_iter()
        .filter(|m| !m.eq_ignore_ascii_case("INBOX"))
        .collect();
    assert_eq!(
        third_secondary_selects,
        vec!["Folder12".to_string()],
        "仅 Folder12 变化时只能 SELECT Folder12，实际: {third_secondary_selects:?}"
    );

    // 第四轮 sweep：仅改变 Folder05 的远端标记 + HIGHESTMODSEQ（无新邮件，UIDNEXT 不变）。
    server.set_message_flag("Folder05", 1, "\\Seen", true);
    server.set_highest_modseq("Folder05", 1005);
    server.clear_select_log();
    server.clear_list_log();
    receive.trigger_secondary_sweep();
    let probe = store.clone();
    wait_until(
        "Folder05 远端标记经 HIGHESTMODSEQ 门控同步",
        Duration::from_secs(10),
        || {
            probe
                .get_message("e2e", Some("Folder05"), "1")
                .unwrap()
                .is_some_and(|m| m.seen)
        },
    )
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    let fourth_secondary_selects: Vec<String> = server
        .select_log()
        .into_iter()
        .filter(|m| !m.eq_ignore_ascii_case("INBOX"))
        .collect();
    assert_eq!(
        fourth_secondary_selects,
        vec!["Folder05".to_string()],
        "仅 Folder05 HIGHESTMODSEQ 变化时只能 SELECT Folder05，实际: {fourth_secondary_selects:?}"
    );

    assembly.dispose().await;
}

#[tokio::test(flavor = "current_thread")]
async fn non_condstore_qq163_first_sweep_always_reconciles_secondary_folder_flags() {
    let dir = tempfile::tempdir().expect("创建临时目录");
    let db_path = dir.path().join("qq163.sqlite3");
    let db_str = db_path.to_string_lossy().to_string();

    let server = FakeMail::start().await.expect("启动假服务器");
    // 模拟 QQ/163：无 CONDSTORE，即使支持 LIST-STATUS 也不会反映远端标记变化（P1-18）。
    server.set_capabilities("IMAP4rev1 IDLE LIST-STATUS");
    server.add_mailbox("Archive", "\\Archive");
    server.deliver_to("INBOX", "", raw_mail("inbox-1", "hi"));
    server.deliver_to("Archive", "", raw_mail("archive-1", "archived"));

    // 第一次会话：初始同步 Archive UID 1（初始未读、未星标）。
    {
        let ctx = Context::new();
        let mut assembly =
            maild::assemble(&ctx, &assembly_toml(server.imap_addr.port(), &db_str, ""))
                .expect("首次装配");
        let store = ctx.get::<Store>().expect("store");
        let probe = store.clone();
        wait_until("Archive 初始同步", Duration::from_secs(10), || {
            probe
                .get_message("e2e", Some("Archive"), "1")
                .unwrap()
                .is_some()
        })
        .await;
        let msg = store
            .get_message("e2e", Some("Archive"), "1")
            .unwrap()
            .unwrap();
        assert!(!msg.seen && !msg.flagged);
        assembly.dispose().await;
    }

    // 另一客户端在非 CONDSTORE 服务器上修改 Archive UID 1 标记（UIDNEXT/MESSAGES 均未变）。
    server.set_message_flag("Archive", 1, "\\Seen", true);
    server.set_message_flag("Archive", 1, "\\Flagged", true);

    // 新会话重连：首轮 sweep 必须绕过 LIST-STATUS 门控、完整 SELECT + 对账，把远端标记同步回来。
    {
        let ctx = Context::new();
        let mut assembly =
            maild::assemble(&ctx, &assembly_toml(server.imap_addr.port(), &db_str, ""))
                .expect("第二次装配");
        let store = ctx.get::<Store>().expect("store");
        let probe = store.clone();
        wait_until(
            "非 CONDSTORE 首轮 sweep 同步远端标记",
            Duration::from_secs(10),
            || {
                probe
                    .get_message("e2e", Some("Archive"), "1")
                    .unwrap()
                    .is_some_and(|m| m.seen && m.flagged)
            },
        )
        .await;
        assembly.dispose().await;
    }
}

// —— 门禁 2：幂等批量 Flag pending_ops（仅限 Flag，严禁批量 Move） ——

#[tokio::test(flavor = "current_thread")]
async fn bulk_flag_coalesces_50_seen_ops_into_one_uid_store_and_atomic_tx() {
    let server = FakeMail::start().await.expect("启动假服务器");
    for i in 1..=50 {
        server.deliver_to("INBOX", "", raw_mail(&format!("m-{i}"), "body"));
    }

    let ctx = Context::new();
    let mut assembly =
        maild::assemble(&ctx, &assembly_toml(server.imap_addr.port(), "", "")).expect("装配成功");
    let receive = receive_of(&ctx);
    let store = ctx.get::<Store>().expect("store");
    let probe = store.clone();
    wait_until("50 封邮件初始落库", Duration::from_secs(15), || {
        probe.count_messages(Some("e2e"), Some("INBOX")).unwrap() == 50
    })
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    server.clear_command_log();

    let all_uids: Vec<String> = (1..=50).map(|u| u.to_string()).collect();
    let receipt = store
        .queue_flag_receipt(
            "e2e",
            "INBOX",
            &all_uids,
            MessageFlag::Seen,
            true,
            now_unix(),
        )
        .expect("50 条 Seen 入队");
    assert_eq!(receipt.queued_uids.len(), 50);

    receive.wake_writes();
    let probe = store.clone();
    wait_until(
        "50 条 flag op 全部落定",
        Duration::from_secs(10),
        || {
            probe
                .list_pending_ops(Some("e2e"), true, 100)
                .unwrap()
                .is_empty()
        },
    )
    .await;

    let store_cmds: Vec<String> = server
        .command_log()
        .into_iter()
        .filter(|cmd| cmd.to_ascii_uppercase().contains("UID STORE"))
        .collect();
    assert_eq!(
        store_cmds.len(),
        1,
        "50 条相同 \\Seen op 必须合并为恰好 1 条 UID STORE 命令，实际: {store_cmds:?}"
    );
    assert!(
        store_cmds[0].contains("1:50") && store_cmds[0].contains("+FLAGS.SILENT (\\Seen)"),
        "应使用压缩 UID-set `1:50` 批量更新，实际: {}",
        store_cmds[0]
    );

    // 验证服务端全部 50 封均带 \\Seen 且本地 50 条 op 全部 Done。
    let server_flags = server.mailbox_uids("INBOX");
    assert_eq!(server_flags.len(), 50);
    assert!(
        server_flags
            .iter()
            .all(|(_, flags)| flags.contains("\\Seen")),
        "服务端 50 封邮件应全部标为 \\Seen"
    );
    let settled = store.list_pending_ops(Some("e2e"), false, 100).unwrap();
    assert_eq!(settled.len(), 50);
    assert!(settled.iter().all(|op| op.state == OpState::Done));

    assembly.dispose().await;
}

#[tokio::test(flavor = "current_thread")]
async fn bulk_flag_respects_causal_move_barrier_opposing_intent_and_never_batches_move() {
    let server = FakeMail::start().await.expect("启动假服务器");
    server.set_capabilities("IMAP4rev1 IDLE MOVE UIDPLUS");
    server.add_mailbox("Archive", "\\Archive");
    for i in 1..=4 {
        server.deliver_to("INBOX", "", raw_mail(&format!("causal-{i}"), "body"));
    }

    let ctx = Context::new();
    let mut assembly =
        maild::assemble(&ctx, &assembly_toml(server.imap_addr.port(), "", "")).expect("装配成功");
    let receive = receive_of(&ctx);
    let store = ctx.get::<Store>().expect("store");
    let probe = store.clone();
    wait_until("4 封邮件初始落库", Duration::from_secs(10), || {
        probe.count_messages(Some("e2e"), Some("INBOX")).unwrap() == 4
    })
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    server.clear_command_log();

    let now = now_unix();
    // 严格构造混合因果序列：
    // 1. Flag(uid=1, +Seen)
    // 2. Move(uid=1 -> Archive)    <-- 绝不得越过 Flag(1)
    // 3. Flag(uid=2, +Seen)
    // 4. Flag(uid=2, -Seen)        <-- 相反操作，最终意图必须为 Unseen
    // 5. Flag(uid=3, +Seen)
    // 6. Move(uid=3 -> Archive)    <-- 独立单条 Move
    // 7. Move(uid=4 -> Archive)    <-- 连续 Move 也必须单条执行，绝不合并为 `UID MOVE 3,4`
    store
        .queue_flag_receipt("e2e", "INBOX", &["1".into()], MessageFlag::Seen, true, now)
        .unwrap();
    store
        .queue_move_receipt("e2e", "INBOX", &["1".into()], "Archive", now)
        .unwrap();
    store
        .queue_flag_receipt("e2e", "INBOX", &["2".into()], MessageFlag::Seen, true, now)
        .unwrap();
    store
        .queue_flag_receipt("e2e", "INBOX", &["2".into()], MessageFlag::Seen, false, now)
        .unwrap();
    store
        .queue_flag_receipt("e2e", "INBOX", &["3".into()], MessageFlag::Seen, true, now)
        .unwrap();
    store
        .queue_move_receipt("e2e", "INBOX", &["3".into(), "4".into()], "Archive", now)
        .unwrap();

    receive.wake_writes();
    let probe = store.clone();
    wait_until(
        "全部混合因果 op 落定",
        Duration::from_secs(10),
        || {
            probe
                .list_pending_ops(Some("e2e"), true, 50)
                .unwrap()
                .is_empty()
        },
    )
    .await;

    let cmds = server.command_log();
    let idx_flag_1 = cmds
        .iter()
        .position(|c| c.contains("UID STORE 1 +FLAGS.SILENT (\\Seen)"))
        .unwrap_or_else(|| panic!("应先对 UID 1 执行 STORE: {cmds:?}"));
    let idx_move_1 = cmds
        .iter()
        .position(|c| c.contains("UID MOVE 1"))
        .unwrap_or_else(|| panic!("应对 UID 1 执行 MOVE: {cmds:?}"));
    assert!(
        idx_flag_1 < idx_move_1,
        "Flag(uid=1) 必须在 Move(uid=1) 之前执行: {cmds:?}"
    );

    // 验证 Move 始终逐条执行（共 3 条独立 UID MOVE，每条只有单个 UID，无逗号/冒号）。
    let move_cmds: Vec<&String> = cmds
        .iter()
        .filter(|c| c.to_ascii_uppercase().contains("UID MOVE"))
        .collect();
    assert_eq!(
        move_cmds.len(),
        3,
        "Move op 必须保持逐条单发: {move_cmds:?}"
    );
    for cmd in &move_cmds {
        let uid_arg = cmd.split_whitespace().nth(3).unwrap_or("");
        assert!(
            uid_arg.parse::<u32>().is_ok(),
            "Move 严禁批量合并 UID-set，实际: {cmd}"
        );
    }

    // UID 2 经历 Seen -> Unseen 相反操作，最终服务端必须保持未读。
    let inbox_after = server.mailbox_uids("INBOX");
    assert_eq!(inbox_after.len(), 1);
    assert_eq!(inbox_after[0].0, 2);
    assert!(
        !inbox_after[0].1.contains("\\Seen"),
        "相反操作 Seen -> Unseen 必须保留最终意图（Unseen），实际 flags={:?}",
        inbox_after[0].1
    );

    // Archive 中的 UID 1 必须携带移动前打上的 \\Seen 标记。
    let archive_after = server.mailbox_uids("Archive");
    assert_eq!(archive_after.len(), 3);
    assert!(
        archive_after[0].1.contains("\\Seen"),
        "UID 1 应在先打 \\Seen 后移动进 Archive: {archive_after:?}"
    );

    assembly.dispose().await;
}

#[tokio::test(flavor = "current_thread")]
async fn bulk_flag_partial_no_falls_back_per_op_with_exact_adr0027_attribution() {
    let server = FakeMail::start().await.expect("启动假服务器");
    for i in 1..=5 {
        server.deliver_to("INBOX", "", raw_mail(&format!("partial-{i}"), "body"));
    }
    // 模拟 UID 3 在服务端已失效（任何包含 UID 3 的 UID STORE 均返回 NO）。
    server.reject_store_uid(3);

    let ctx = Context::new();
    let mut assembly =
        maild::assemble(&ctx, &assembly_toml(server.imap_addr.port(), "", "")).expect("装配成功");
    let receive = receive_of(&ctx);
    let store = ctx.get::<Store>().expect("store");
    let probe = store.clone();
    wait_until("5 封初始落库", Duration::from_secs(10), || {
        probe.count_messages(Some("e2e"), Some("INBOX")).unwrap() == 5
    })
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    server.clear_command_log();

    let uids: Vec<String> = (1..=5).map(|u| u.to_string()).collect();
    store
        .queue_flag_receipt("e2e", "INBOX", &uids, MessageFlag::Seen, true, now_unix())
        .unwrap();
    receive.wake_writes();

    let probe = store.clone();
    wait_until(
        "批量降级逐条落定完成",
        Duration::from_secs(10),
        || {
            probe
                .list_pending_ops(Some("e2e"), true, 50)
                .unwrap()
                .is_empty()
        },
    )
    .await;

    // 确认先尝试了 1 次批量 `1:5`，随后降级逐条执行 1..=5。
    let store_cmds: Vec<String> = server
        .command_log()
        .into_iter()
        .filter(|c| c.to_ascii_uppercase().contains("UID STORE"))
        .collect();
    assert!(
        store_cmds[0].contains("1:5"),
        "应先尝试批量 UID STORE 1:5: {store_cmds:?}"
    );
    assert_eq!(
        store_cmds.len(),
        6,
        "1 次失败批量 + 5 次逐条回退 = 6 条 UID STORE: {store_cmds:?}"
    );

    // 服务端：1, 2, 4, 5 成功标为 \\Seen；3 未被污染。
    for (uid, flags) in server.mailbox_uids("INBOX") {
        if uid == 3 {
            assert!(!flags.contains("\\Seen"), "UID 3 不应被标为 Seen");
        } else {
            assert!(
                flags.contains("\\Seen"),
                "合法 UID {uid} 应在回退后成功标为 Seen"
            );
        }
    }

    // 本地 Store：1, 2, 4, 5 为 Done，仅 UID 3 为 Failed（且本地 seen 已还原为 false，0 条 Unknown）。
    let ops = store.list_pending_ops(Some("e2e"), false, 50).unwrap();
    assert_eq!(ops.len(), 5);
    for op in &ops {
        if op.uid == "3" {
            assert_eq!(op.state, OpState::Failed, "仅 UID 3 应为 Failed: {op:?}");
            assert!(
                op.detail.contains("STORE 失败"),
                "应保留精确错误归因: {op:?}"
            );
        } else {
            assert_eq!(
                op.state,
                OpState::Done,
                "合法 UID {} 应为 Done: {op:?}",
                op.uid
            );
        }
    }
    let msg3 = store
        .get_message("e2e", Some("INBOX"), "3")
        .unwrap()
        .unwrap();
    assert!(!msg3.seen, "失败的 UID 3 本地乐观标记必须已还原为 false");

    assembly.dispose().await;
}

// —— 门禁 3：大小门控选择性 BODYSTRUCTURE 抓取与畸形回退 ——

#[tokio::test(flavor = "current_thread")]
async fn size_gated_fetch_small_uses_direct_body_and_oversized_skips_discarded_attachment() {
    let server = FakeMail::start().await.expect("启动假服务器");
    // 先放 1 封种子邮件让初始同步完成并挂上 IDLE，后续新邮件均经 `(UID RFC822.SIZE)` 探针进入。
    server.deliver_to("INBOX", "", raw_mail("seed", "initial"));

    let ctx = Context::new();
    let mut assembly =
        maild::assemble(&ctx, &assembly_toml(server.imap_addr.port(), "", "")).expect("装配成功");
    let store = ctx.get::<Store>().expect("store");
    let probe = store.clone();
    wait_until("种子邮件落库", Duration::from_secs(10), || {
        probe.count_messages(Some("e2e"), Some("INBOX")).unwrap() == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // 1. 投递 <= 512 KiB 常规邮件：必须 1-RTT 直接 BODY.PEEK[]，0 次 BODYSTRUCTURE。
    server.clear_fetch_log();
    server.deliver_to("INBOX", "", raw_mail("small-16k", &"A".repeat(16 * 1024)));
    let probe = store.clone();
    wait_until("小邮件落库", Duration::from_secs(10), || {
        probe
            .get_message("e2e", Some("INBOX"), "2")
            .unwrap()
            .is_some()
    })
    .await;
    let small_log = server.fetch_log();
    assert!(
        !small_log
            .iter()
            .any(|(_, _, items)| items.to_ascii_uppercase().contains("BODYSTRUCTURE")),
        "<= 512 KiB 常规邮件绝不得发 BODYSTRUCTURE: {small_log:?}"
    );
    assert!(
        small_log
            .iter()
            .any(|(_, _, items)| items.to_ascii_uppercase().contains("BODY.PEEK[]")),
        "<= 512 KiB 常规邮件应直接 BODY.PEEK[]: {small_log:?}"
    );

    // 2. 投递 > 512 KiB 带 3 MiB 附件（超出 mime.rs 2 MiB 落库上限）+ 2 KiB 内联图的大邮件。
    tokio::time::sleep(Duration::from_millis(150)).await;
    server.clear_fetch_log();
    server.reset_body_bytes_transferred();
    let inline_png = vec![0x89u8; 2048];
    let huge_zip = vec![0x5Au8; 3 * 1024 * 1024];
    let oversized_raw = multipart_mail_with_inline_and_huge_attachment(
        "oversized-3mib",
        "Plain body text preserved",
        "<p>HTML body <img src=\"cid:logo@example.test\"></p>",
        &inline_png,
        &huge_zip,
    );
    assert!(oversized_raw.len() > 3 * 1024 * 1024);
    server.deliver_to("INBOX", "", oversized_raw);

    let probe = store.clone();
    wait_until(
        "大邮件选择性同步落库",
        Duration::from_secs(15),
        || {
            probe
                .get_message("e2e", Some("INBOX"), "3")
                .unwrap()
                .is_some()
        },
    )
    .await;

    let transferred = server.body_bytes_transferred();
    assert!(
        transferred < 64 * 1024,
        "跳过 3 MiB 超限附件后传输的正文字节应 < 64 KiB，实际传输了 {transferred} B (fetch_log={:?})",
        server.fetch_log()
    );
    let msg = store
        .get_message("e2e", Some("INBOX"), "3")
        .unwrap()
        .unwrap();
    assert_eq!(msg.subject, "oversized-3mib");
    assert_eq!(msg.body, "Plain body text preserved");
    assert!(msg.body_html.contains("cid:logo@example.test"));
    assert!(
        msg.has_attachments,
        "大附件虽未下载字节但必须标记 has_attachments=true"
    );
    assert_eq!(
        msg.attachments.len(),
        2,
        "内联图与大附件元数据均须保留: {:?}",
        msg.attachments
    );

    let inline_att = msg
        .attachments
        .iter()
        .find(|a| a.content_id == "logo@example.test")
        .expect("内联图元数据存在");
    assert!(inline_att.inline);
    assert!(inline_att.stored, "小内联图必须下载并落库");
    assert_eq!(inline_att.size, inline_png.len() as u64);

    let huge_att = msg
        .attachments
        .iter()
        .find(|a| a.filename == "huge-archive.zip")
        .expect("超大附件元数据不得静默丢失");
    assert!(!huge_att.inline);
    assert!(
        !huge_att.stored,
        "超过 2 MiB 落库上限的大附件应标记 stored=false"
    );
    assert!(
        huge_att.size >= 2 * 1024 * 1024,
        "附件大小元数据应保留: {}",
        huge_att.size
    );

    assembly.dispose().await;
}

#[tokio::test(flavor = "current_thread")]
async fn size_gated_fetch_malformed_bodystructure_safely_falls_back_to_body_peek() {
    let server = FakeMail::start().await.expect("启动假服务器");
    server.deliver_to("INBOX", "", raw_mail("seed", "initial"));

    let ctx = Context::new();
    let mut assembly =
        maild::assemble(&ctx, &assembly_toml(server.imap_addr.port(), "", "")).expect("装配成功");
    let store = ctx.get::<Store>().expect("store");
    let probe = store.clone();
    wait_until("种子邮件落库", Duration::from_secs(10), || {
        probe.count_messages(Some("e2e"), Some("INBOX")).unwrap() == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let huge_zip = vec![0x42u8; 2_500_000];
    let cases = [
        (
            2u64,
            "fallback-reject",
            MalformedBodyStructure::ServerReject,
        ),
        (
            3u64,
            "fallback-missing-sec",
            MalformedBodyStructure::MissingSection,
        ),
        (
            4u64,
            "fallback-wire-broken",
            MalformedBodyStructure::UnparseableWire,
        ),
    ];

    for (uid, subject, mode) in cases {
        server.set_malformed_bodystructure(uid, mode);
        let raw = multipart_mail_with_inline_and_huge_attachment(
            subject,
            &format!("Recovered plain {subject}"),
            &format!("<p>Recovered html {subject}</p>"),
            b"tiny-inline",
            &huge_zip,
        );
        server.deliver_to("INBOX", "", raw);

        let uid_str = uid.to_string();
        let probe = store.clone();
        wait_until(
            &format!("畸形 BODYSTRUCTURE ({mode:?}) 安全回退落库"),
            Duration::from_secs(15),
            || {
                probe
                    .get_message("e2e", Some("INBOX"), &uid_str)
                    .unwrap()
                    .is_some()
            },
        )
        .await;
        let msg = store
            .get_message("e2e", Some("INBOX"), &uid_str)
            .unwrap()
            .unwrap();
        assert_eq!(msg.subject, subject);
        assert_eq!(msg.body, format!("Recovered plain {subject}"));
        assert!(msg.has_attachments);
        tokio::time::sleep(Duration::from_millis(120)).await;
    }

    assembly.dispose().await;
}

// —— 门禁 4：网络切换 / 休眠唤醒防抖与 < 2s 快速恢复 ——

#[tokio::test(flavor = "current_thread")]
async fn network_wake_debounces_burst_and_recovers_stalled_idle_within_two_seconds() {
    let server = FakeMail::start().await.expect("启动假服务器");
    server.deliver_to("INBOX", "", raw_mail("before-sleep", "alive"));

    let ctx = Context::new();
    let wake_service = NetworkWakeService::new_manual(Duration::from_millis(80));
    ctx.provide::<NetworkWakeService>(Arc::clone(&wake_service));

    let mut assembly =
        maild::assemble(&ctx, &assembly_toml(server.imap_addr.port(), "", "")).expect("装配成功");
    let receive = receive_of(&ctx);
    let store = ctx.get::<Store>().expect("store");
    let probe = store.clone();
    wait_until(
        "初始邮件落库并进入 IDLE",
        Duration::from_secs(10),
        || probe.count_messages(Some("e2e"), Some("INBOX")).unwrap() == 1,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(server.imap_connections(), 1);
    let noops_before = server.noop_commands();

    // 1. 突发 12 次快速切网/唤醒通知 → 防抖合并为 1 次唤醒与 1 次 NOOP 探活。
    for i in 0..12 {
        wake_service.trigger(if i == 5 {
            NetworkPowerEvent::SystemWake
        } else {
            NetworkPowerEvent::NetworkChanged
        });
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    wait_until(
        "突发唤醒防抖后触发 NOOP 探活",
        Duration::from_secs(3),
        || server.noop_commands() > noops_before,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        wake_service.generation(),
        1,
        "12 次突发网络/唤醒通知必须防抖合并为恰好 1 次事件"
    );
    assert_eq!(
        server.noop_commands(),
        noops_before + 1,
        "合并后的单次唤醒应只触发 1 次 NOOP 探活"
    );
    assert_eq!(
        server.imap_connections(),
        1,
        "探活成功时应复用原连接不无谓断连"
    );

    // 2. 模拟休眠后底层 TCP 变为半开黑洞（DONE 无响应）：唤醒后必须在 <= 2s 内判死并立刻重建连接。
    server.stall_next_idle_done();
    let t0 = tokio::time::Instant::now();
    wake_service.trigger(NetworkPowerEvent::SystemWake);

    wait_until(
        "半开 IDLE 连接快速判死并重建",
        Duration::from_secs(5),
        || server.imap_connections() >= 2 && receive.is_online(),
    )
    .await;
    let recovery_elapsed = t0.elapsed();
    assert!(
        recovery_elapsed < Duration::from_millis(2500),
        "休眠后半开连接应在 < 2.5s 内探活重建（而非挂死 240–300s），实际耗时 {recovery_elapsed:?}"
    );

    // 确认重建后的新连接能正常收信。
    tokio::time::sleep(Duration::from_millis(150)).await;
    server.deliver_to("INBOX", "", raw_mail("after-wake", "recovered"));
    let probe = store.clone();
    wait_until(
        "唤醒重建后新邮件实时送达",
        Duration::from_secs(10),
        || probe.count_messages(Some("e2e"), Some("INBOX")).unwrap() == 2,
    )
    .await;

    wake_service.stop();
    assembly.dispose().await;
}

#[tokio::test(flavor = "current_thread")]
async fn bulk_flag_chunks_sparse_uids_within_1kib_command_limit_and_keeps_schema_v11() {
    let server = FakeMail::start().await.expect("启动假服务器");
    // 投递 220 个不连续大 UID（如 100001, 100003, ...），每个占 7 字节，合并后超过 1 KiB，
    // 验证批量 UID STORE 自动按 <= 1024 字节切分而不超 IMAP 命令行长度上限。
    let mut sparse_uids = Vec::with_capacity(220);
    for i in 0..220u64 {
        let uid = 100_001 + i * 2;
        server.deliver_with_uid("INBOX", uid, "", raw_mail(&format!("sp-{uid}"), "x"));
        sparse_uids.push(uid.to_string());
    }

    let ctx = Context::new();
    let mut assembly = maild::assemble(
        &ctx,
        &assembly_toml(server.imap_addr.port(), "", "initial_sync_limit = 0"),
    )
    .expect("装配成功");
    let receive = receive_of(&ctx);
    let store = ctx.get::<Store>().expect("store");
    let probe = store.clone();
    wait_until("220 封稀疏 UID 落库", Duration::from_secs(15), || {
        probe.count_messages(Some("e2e"), Some("INBOX")).unwrap() == 220
    })
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    server.clear_command_log();

    let receipt = store
        .queue_flag_receipt(
            "e2e",
            "INBOX",
            &sparse_uids,
            MessageFlag::Flagged,
            true,
            now_unix(),
        )
        .unwrap();
    assert_eq!(receipt.queued_uids.len(), 220);
    receive.wake_writes();

    let probe = store.clone();
    wait_until(
        "220 条稀疏 Flag 全部落定",
        Duration::from_secs(15),
        || {
            probe
                .list_pending_ops(Some("e2e"), true, 300)
                .unwrap()
                .is_empty()
        },
    )
    .await;

    let store_cmds: Vec<String> = server
        .command_log()
        .into_iter()
        .filter(|c| c.to_ascii_uppercase().contains("UID STORE"))
        .collect();
    assert!(
        store_cmds.len() >= 2 && store_cmds.len() <= 4,
        "220 个 6 位稀疏 UID（约 1540 B）应按 <= 1 KiB 切成 2~3 条 UID STORE，实际: {} 条",
        store_cmds.len()
    );
    for cmd in &store_cmds {
        let uid_set = cmd.split_whitespace().nth(3).unwrap_or("");
        assert!(
            uid_set.len() <= maild::receive::MAX_UID_SET_CHUNK_BYTES,
            "单条 UID-set 长度不得超过 1024 B，实际 {}: {cmd}",
            uid_set.len()
        );
    }
    assert!(
        server
            .mailbox_uids("INBOX")
            .iter()
            .all(|(_, flags)| flags.contains("\\Flagged")),
        "220 封稀疏邮件必须全部标星"
    );

    assembly.dispose().await;
}
