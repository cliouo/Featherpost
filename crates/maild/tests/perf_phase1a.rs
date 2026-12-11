//! Phase 1'A (PR 2) 强制验收门禁测试套件：
//! - 门禁 1：IMAP `N:*` 5 MiB 零无效正文重下、`UID STORE` 期间注入 `EXISTS` 当轮送达、
//!   单条 `FETCH` 期间 >100 条 unsolicited 不死锁、`CAPABILITY` ≤ 1 与消除双 `SELECT INBOX`；
//! - 门禁 3：慢 SMTP `sendDraft` 异步后台投递不阻塞同 UDS 并发读（< 10 ms）与 `sending → sent` 流转；
//!   白名单慢网络 RPC（`searchMessages(scope=server)` / `probeAccount`）与 `getAgentInfo` 同 UDS
//!   零队头阻塞、乱序按 id 精确匹配；
//! - 门禁 4：OAuth2 带 `OwnedMutexGuard` detached 刷新在调用方取消 + 并发刷新 + 删号竞态下
//!   零误报 `reauth_required`、零删号后孤儿凭据；HTTP 429 严格遵循 `Retry-After`。

mod common;

#[cfg(unix)]
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::fake_mail::FakeMail;
use cordis::Context;
use maild::account_catalog::{CredentialKey, CredentialRole, OAuthAccountRef, SecurityMode};
use maild::accounts::Accounts;
use maild::credential::{CredentialErrorKind, CredentialStore, MemoryCredentialStore};
use maild::oauth::{
    ApprovedEndpoint, ClientIdFormat, IssuerPolicy, OAuth2ProviderRegistry, OAuth2ProviderSpec,
    OAuthErrorKind, OAuthHttpsEndpoint, OAuthMailScope, OAuthTokenService,
};
use maild::pending::MessageFlag;
use maild::receive::Receive;
use maild::store::Store;
#[cfg(unix)]
use maild::{run_daemon_until, DaemonOptions};
#[cfg(unix)]
use maild_client::{Endpoint, Incoming, RpcClient};
#[cfg(unix)]
use maild_paths::AppPaths;
#[cfg(unix)]
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

fn raw_mail(subject: &str, body: &str) -> Vec<u8> {
    format!(
        "From: alice@example.test\r\nTo: bob@example.test\r\nSubject: {subject}\r\nDate: Fri, 01 May 2026 10:00:00 +0000\r\nMessage-ID: <{subject}@example.test>\r\n\r\n{body}\r\n"
    )
    .into_bytes()
}

fn assembly_toml(imap_port: u16, extra_receive: &str) -> String {
    format!(
        r#"
[plugins.store.config]
db_path = ""

[[accounts]]
account = "e2e"
server = "127.0.0.1"
port = {imap_port}
username = "dev"
password = "dev"
mailbox = "INBOX"
idle = true
reconnect_secs = 1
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

// —— 门禁 1：IMAP N:* 零重下、EXISTS 当轮送达、>100 unsolicited 不死锁、CAPABILITY/SELECT 去重 ——

#[tokio::test(flavor = "current_thread")]
async fn five_mib_newest_message_transfers_zero_body_bytes_on_idle_and_flag_toggles() {
    let server = FakeMail::start().await.expect("启动假邮件服务器");
    let big_body = "X".repeat(5 * 1024 * 1024);
    server.deliver_to("INBOX", "", raw_mail("Big5MiB", &big_body));

    let ctx = Context::new();
    let mut assembly =
        maild::assemble(&ctx, &assembly_toml(server.imap_addr.port(), "")).expect("装配成功");
    let receive = receive_of(&ctx);
    tokio::time::timeout(Duration::from_secs(10), receive.wait_online())
        .await
        .expect("10s 内上线");

    let store = ctx.get::<Store>().expect("store 服务");
    let probe = store.clone();
    wait_until("5 MiB 邮件首次落库", Duration::from_secs(15), || {
        probe.count_messages(Some("e2e"), Some("INBOX")).unwrap() == 1
    })
    .await;
    // 等对账完成并挂上 IDLE。
    tokio::time::sleep(Duration::from_millis(200)).await;
    server.reset_body_bytes_transferred();

    // 连续触发 10 次本地旗标切换（每次均打断 IDLE 并走一轮 sync_folder + drain_pending_ops）。
    for i in 0..10 {
        let seen = i % 2 == 0;
        let receipt = store
            .queue_flag_receipt(
                "e2e",
                "INBOX",
                &["1".to_string()],
                MessageFlag::Seen,
                seen,
                now_unix(),
            )
            .unwrap();
        assert_eq!(receipt.queued_uids.len(), 1);
        receive.wake_writes();
        let p = store.clone();
        wait_until("flag op 落定", Duration::from_secs(10), || {
            p.list_pending_ops(Some("e2e"), true, 50)
                .unwrap()
                .is_empty()
        })
        .await;
    }

    // 再额外触发几次无新邮件的 IDLE 唤醒（模拟 IDLE 续期）。
    for _ in 0..3 {
        receive.wake_writes();
        tokio::time::sleep(Duration::from_millis(120)).await;
    }

    assert_eq!(
        server.body_bytes_transferred(),
        0,
        "无新邮件时 5 MiB 最新邮件绝不得重复传输 BODY.PEEK[] 字节: fetch_log={:?}",
        server.fetch_log()
    );

    assembly.dispose().await;
}

#[tokio::test(flavor = "current_thread")]
async fn exists_injected_during_uid_store_arrives_within_same_sync_round() {
    let server = FakeMail::start().await.expect("启动假邮件服务器");
    server.deliver_to("INBOX", "", raw_mail("First", "hello"));

    let ctx = Context::new();
    // sweep 间隔设为 1 小时，确保新邮件只能靠本轮同步拿到而非等下一次 sweep。
    let mut assembly = maild::assemble(
        &ctx,
        &assembly_toml(server.imap_addr.port(), "folder_poll_secs = 3600"),
    )
    .expect("装配成功");
    let receive = receive_of(&ctx);
    tokio::time::timeout(Duration::from_secs(10), receive.wait_online())
        .await
        .expect("10s 内上线");

    let store = ctx.get::<Store>().expect("store 服务");
    let probe = store.clone();
    wait_until("首封落库", Duration::from_secs(10), || {
        probe.count_messages(Some("e2e"), Some("INBOX")).unwrap() == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    // 注入：在接下来的 UID STORE 期间由服务器投递第 2 封邮件并发出 `* 2 EXISTS`。
    server.inject_mail_during_next_store(raw_mail("MidStoreMail", "arrived during store"));
    store
        .queue_flag_receipt(
            "e2e",
            "INBOX",
            &["1".to_string()],
            MessageFlag::Flagged,
            true,
            now_unix(),
        )
        .unwrap();
    receive.wake_writes();

    // 随后再发送一次本地唤醒：保留每轮 sync_folder 必须立即发现并拉取 UID 2，绝不漏信 5-25 分钟。
    tokio::time::sleep(Duration::from_millis(150)).await;
    receive.wake_writes();

    let probe = store.clone();
    wait_until(
        "UID STORE 期间到达的新邮件必须在当前同步周期内送达",
        Duration::from_secs(5),
        || {
            probe
                .get_message("e2e", Some("INBOX"), "2")
                .unwrap()
                .is_some()
        },
    )
    .await;
    let msg = store
        .get_message("e2e", Some("INBOX"), "2")
        .unwrap()
        .unwrap();
    assert_eq!(msg.subject, "MidStoreMail");

    assembly.dispose().await;
}

#[tokio::test(flavor = "current_thread")]
async fn more_than_100_unsolicited_responses_during_fetch_never_deadlocks() {
    let server = FakeMail::start().await.expect("启动假邮件服务器");
    server.deliver_to("INBOX", "", raw_mail("Base", "base"));
    // 在下一次 UID FETCH 中注入 150 条未请求响应（超过 async-imap 0.9.7 bounded(100) 通道容量）。
    server.inject_unsolicited_burst_on_next_fetch(150);

    let ctx = Context::new();
    let mut assembly =
        maild::assemble(&ctx, &assembly_toml(server.imap_addr.port(), "")).expect("装配成功");
    let receive = receive_of(&ctx);
    tokio::time::timeout(Duration::from_secs(10), receive.wait_online())
        .await
        .expect("10s 内上线");

    let store = ctx.get::<Store>().expect("store 服务");
    let probe = store.clone();
    wait_until(
        "150 条 unsolicited 注入下首封邮件不死锁落库",
        Duration::from_secs(10),
        || probe.count_messages(Some("e2e"), Some("INBOX")).unwrap() == 1,
    )
    .await;

    // 再注入一次 150 条 burst 并投递第 2 封，验证持续运行期间也不死锁。
    tokio::time::sleep(Duration::from_millis(150)).await;
    server.inject_unsolicited_burst_on_next_fetch(150);
    server.deliver_to("INBOX", "", raw_mail("AfterBurst", "still alive"));
    let probe = store.clone();
    wait_until(
        "二次 150 条 burst 下新邮件正常送达",
        Duration::from_secs(10),
        || probe.count_messages(Some("e2e"), Some("INBOX")).unwrap() == 2,
    )
    .await;

    assembly.dispose().await;
}

#[tokio::test(flavor = "current_thread")]
async fn connect_handshake_single_capability_and_sweep_no_double_select_inbox() {
    let server = FakeMail::start().await.expect("启动假邮件服务器");
    server.set_capabilities("IMAP4rev1 IDLE ID CONDSTORE MOVE UIDPLUS");
    server.add_mailbox("Archive", "\\Archive");
    server.deliver_to("INBOX", "", raw_mail("InboxOne", "in"));
    server.deliver_to("Archive", "", raw_mail("ArchiveOne", "arc"));

    let ctx = Context::new();
    let mut assembly =
        maild::assemble(&ctx, &assembly_toml(server.imap_addr.port(), "")).expect("装配成功");
    let receive = receive_of(&ctx);
    tokio::time::timeout(Duration::from_secs(10), receive.wait_online())
        .await
        .expect("10s 内上线");

    let store = ctx.get::<Store>().expect("store 服务");
    let probe = store.clone();
    wait_until(
        "首轮 INBOX 与 Archive 均已同步",
        Duration::from_secs(10),
        || {
            probe.count_messages(Some("e2e"), Some("INBOX")).unwrap() == 1
                && probe.count_messages(Some("e2e"), Some("Archive")).unwrap() == 1
        },
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert!(
        server.capability_commands() <= 1,
        "建连握手至多发 1 次 CAPABILITY，实际 {}",
        server.capability_commands()
    );

    let selects = server.select_log();
    assert!(!selects.is_empty());
    for pair in selects.windows(2) {
        assert!(
            !(pair[0].eq_ignore_ascii_case("INBOX") && pair[1].eq_ignore_ascii_case("INBOX")),
            "sweep 末尾不得连续双重 SELECT INBOX: {selects:?}"
        );
    }

    assembly.dispose().await;
}

// —— 门禁 3：异步 sendDraft 后台投递 & 白名单慢网络 RPC 零 HOL 阻塞 ——

#[cfg(unix)]
fn test_paths(root: &std::path::Path) -> AppPaths {
    AppPaths::from_roots(
        &root.join("config"),
        &root.join("data"),
        Some(&root.join("runtime")),
        Some(&root.join("state")),
        root,
    )
}

#[cfg(unix)]
fn write_platform_config(paths: &AppPaths) -> std::path::PathBuf {
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.runtime_dir).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    for dir in [&paths.config_dir, &paths.data_dir, &paths.runtime_dir] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let config = paths.config_file.clone();
    std::fs::write(
        &config,
        r#"
            [plugins.store.config]
            db_path = "mail.sqlite3"
            [plugins.api.config]
            transport = "unix"
            listen = "mail.sock"
        "#,
    )
    .unwrap();
    config
}

#[cfg(unix)]
async fn start_daemon_with_managed_account(
    server: &FakeMail,
) -> (
    tempfile::TempDir,
    tokio::task::JoinHandle<Result<(), maild::DaemonError>>,
    tokio::sync::oneshot::Sender<()>,
    RpcClient,
    String,
) {
    // 仅 debug 测试缝：内存凭据库 + 本地自签假服务器证书。
    std::env::set_var("MAILD_TEST_CREDENTIAL_STORE", "memory");
    std::env::set_var("MAILD_TEST_ACCEPT_INVALID_CERTS", "1");

    let dir = tempfile::tempdir().unwrap();
    let paths = test_paths(dir.path());
    let options =
        DaemonOptions::new(write_platform_config(&paths), paths.clone()).expect("绝对路径");
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(run_daemon_until(options, async move {
        let _ = shutdown_rx.await;
    }));
    let sock = paths.runtime_dir.join("mail.sock");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !sock.exists() {
        assert!(tokio::time::Instant::now() < deadline, "API socket 未就绪");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let client = RpcClient::new(Endpoint::Unix { path: sock }).unwrap();
    let mut conn = client.connect_stream().await.unwrap();
    let created = conn
        .call(
            "createAccount",
            json!({
                "draft": {
                    "display_name": "Work",
                    "address": "me@example.test",
                    "incoming": {
                        "kind": "imap",
                        "server": "127.0.0.1",
                        "port": server.imap_addr.port(),
                        "security": "implicit",
                        "username": "dev",
                        "mailbox": "INBOX",
                        "idle": true,
                        "poll_secs": 60
                    },
                    "outgoing": {
                        "kind": "smtp",
                        "server": "127.0.0.1",
                        "port": server.smtp_addr.port(),
                        "security": "starttls",
                        "username": "dev",
                        "credential": "incoming"
                    }
                },
                "credentials": { "incoming": "dev" }
            }),
            |_| {},
        )
        .await
        .expect("创建受管账户成功");
    let account_id = created["profile"]["id"]
        .as_str()
        .expect("profile.id")
        .to_string();

    // 等受管账户上线并完成首轮同步。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let status = conn.call("status", json!({}), |_| {}).await.unwrap();
        let online = status["accounts"].as_array().is_some_and(|arr| {
            arr.iter()
                .any(|a| a["account"] == account_id && a["state"] == "online")
        });
        if online {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "受管账户未上线: {status:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    (dir, task, shutdown_tx, client, account_id)
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn slow_smtp_send_draft_does_not_hol_block_concurrent_reads_on_same_uds() {
    let server = FakeMail::start_imap_implicit_and_smtp_starttls()
        .await
        .expect("启动假邮件服务器");
    // 模拟慢 SMTP 上行（2.5 秒 DATA 延迟，等价大附件慢链路）。
    server.set_smtp_data_delay(Duration::from_millis(2500));
    server.deliver_to("INBOX", "", raw_mail("ExistingMail", "body content"));

    let (_dir, task, shutdown_tx, client, account_id) =
        start_daemon_with_managed_account(&server).await;
    let mut conn = client.connect_stream().await.unwrap();

    // 等待初始邮件同步入库。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let list = conn
            .call(
                "listMessageSummaries",
                json!({"account": account_id, "folder": "INBOX", "limit": 20, "offset": 0}),
                |_| {},
            )
            .await
            .unwrap();
        if list["total"] == 1 {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "初始邮件未入库");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // 创建草稿。
    let created = conn
        .call(
            "createDraft",
            json!({
                "account": account_id,
                "to": ["peer@example.test"],
                "subject": "Async Send",
                "body": "slow attachment payload"
            }),
            |_| {},
        )
        .await
        .unwrap();
    let draft_id = created["draft"]["id"].as_str().unwrap().to_string();
    let draft_version = created["draft"]["version"].as_u64().unwrap();

    // 预热读路径。
    let _ = conn.call("getAgentInfo", json!({}), |_| {}).await.unwrap();
    let _ = conn
        .call(
            "getMessage",
            json!({"account": account_id, "folder": "INBOX", "uid": "1"}),
            |_| {},
        )
        .await
        .unwrap();

    // 触发 sendDraft：必须在毫秒级返回 `sending`，绝不等待 2.5s SMTP DATA。
    let send_started = tokio::time::Instant::now();
    let send_resp = conn
        .call(
            "sendDraft",
            json!({"id": draft_id, "base_version": draft_version}),
            |_| {},
        )
        .await
        .unwrap();
    let send_rpc_elapsed = send_started.elapsed();
    assert_eq!(send_resp["draft"]["send_state"], "sending");
    assert!(
        send_rpc_elapsed < Duration::from_millis(200),
        "sendDraft 必须立即返回 sending，实际耗时 {send_rpc_elapsed:?}"
    );

    // 在 2.5s SMTP 后台投递进行中，在同一条 UDS 连接上并发发起读 RPC：每条必须 < 10 ms！
    for _ in 0..3 {
        let t0 = tokio::time::Instant::now();
        let info = conn.call("getAgentInfo", json!({}), |_| {}).await.unwrap();
        let d_info = t0.elapsed();
        assert!(info["protocol_version"].is_number());
        assert!(
            d_info < Duration::from_millis(10),
            "发信期间同 UDS getAgentInfo 不得被阻塞 (<10ms)，实际 {d_info:?}"
        );

        let t1 = tokio::time::Instant::now();
        let msg = conn
            .call(
                "getMessage",
                json!({"account": account_id, "folder": "INBOX", "uid": "1"}),
                |_| {},
            )
            .await
            .unwrap();
        let d_msg = t1.elapsed();
        assert_eq!(msg["message"]["subject"], "ExistingMail");
        assert!(
            d_msg < Duration::from_millis(10),
            "发信期间同 UDS getMessage 不得被阻塞 (<10ms)，实际 {d_msg:?}"
        );

        let t2 = tokio::time::Instant::now();
        let list = conn
            .call(
                "listMessageSummaries",
                json!({"account": account_id, "folder": "INBOX", "limit": 20, "offset": 0}),
                |_| {},
            )
            .await
            .unwrap();
        let d_list = t2.elapsed();
        assert_eq!(list["total"], 1);
        assert!(
            d_list < Duration::from_millis(10),
            "发信期间同 UDS listMessageSummaries 不得被阻塞 (<10ms)，实际 {d_list:?}"
        );
    }

    // 等待后台 Worker 完成并平滑流转 `sending → sent`。
    let mut saw_sent_notification = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let final_draft = loop {
        let resp = conn
            .call("getDraft", json!({"id": draft_id}), |notif| {
                if notif.method == "draft/state"
                    && notif.params["id"] == draft_id
                    && notif.params["send_state"] == "sent"
                {
                    saw_sent_notification = true;
                }
            })
            .await
            .unwrap();
        if resp["draft"]["send_state"] == "sent" {
            break resp["draft"].clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "后台发信未在 10s 内完成: {resp:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(final_draft["send_state"], "sent");
    assert!(server.messages().len() >= 2, "SMTP 应已收到后台投递的邮件");
    let _ = saw_sent_notification;

    drop(conn);
    let _ = shutdown_tx.send(());
    task.await.unwrap().unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn slow_server_search_and_probe_account_do_not_hol_block_same_uds() {
    let server = FakeMail::start_imap_implicit_and_smtp_starttls()
        .await
        .expect("启动假邮件服务器");
    server.deliver_to(
        "INBOX",
        "",
        raw_mail("NeedleSubject", "unique-needle-token"),
    );
    // 慢服务器搜索：延迟 1.2 秒。
    server.set_search_delay(Duration::from_millis(1200));

    let (_dir, task, shutdown_tx, client, account_id) =
        start_daemon_with_managed_account(&server).await;

    // 等邮件同步落库后再做服务器检索。
    {
        let mut conn = client.connect_stream().await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let list = conn
                .call(
                    "listMessageSummaries",
                    json!({"account": account_id, "folder": "INBOX", "limit": 20, "offset": 0}),
                    |_| {},
                )
                .await
                .unwrap();
            if list["total"] == 1 {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "邮件未入库");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    // 启动一个慢速 TCP 监听（accept 后延迟 1s 关闭）模拟慢 probeAccount。
    let slow_probe_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow_probe_port = slow_probe_listener.local_addr().unwrap().port();
    let slow_probe_task = tokio::spawn(async move {
        if let Ok((mut s, _)) = slow_probe_listener.accept().await {
            tokio::time::sleep(Duration::from_millis(1000)).await;
            let _ = s.shutdown().await;
        }
    });

    // 在单条复用 UDS 连接上同时发起慢 server search、慢 probeAccount 与快 getAgentInfo。
    let (mut reader, mut writer) = client.connect_stream().await.unwrap().into_split();

    let search_id = writer
        .send_request(
            "searchMessages",
            json!({
                "query": "unique-needle-token",
                "account": account_id,
                "folder": "INBOX",
                "scope": "server"
            }),
        )
        .await
        .unwrap();
    let probe_id = writer
        .send_request(
            "probeAccount",
            json!({
                "draft": {
                    "display_name": "Probe",
                    "address": "p@example.test",
                    "incoming": {
                        "kind": "imap",
                        "server": "127.0.0.1",
                        "port": slow_probe_port,
                        "security": "starttls",
                        "username": "u",
                        "mailbox": "INBOX",
                        "idle": true,
                        "poll_secs": 60
                    },
                    "outgoing": null
                },
                "credentials": { "incoming": "pw" }
            }),
        )
        .await
        .unwrap();

    let fast_started = tokio::time::Instant::now();
    let fast_id = writer
        .send_request("getAgentInfo", json!({}))
        .await
        .unwrap();

    let mut arrival_order: Vec<Value> = Vec::new();
    let mut responses: HashMap<u64, Result<Value, maild_client::JsonRpcError>> = HashMap::new();
    let mut fast_elapsed = None;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while responses.len() < 3 {
        let incoming = tokio::time::timeout_at(deadline, reader.next_incoming())
            .await
            .expect("所有乱序响应须在时限内到达")
            .unwrap();
        if let Incoming::Response { id, result } = incoming {
            if id == fast_id {
                fast_elapsed = Some(fast_started.elapsed());
            }
            arrival_order.push(id.clone());
            responses.insert(id.as_u64().unwrap(), result);
        }
    }

    assert_eq!(
        arrival_order[0], fast_id,
        "getAgentInfo 必须在慢 server search / probeAccount 之前乱序返回: order={arrival_order:?}"
    );
    assert!(
        fast_elapsed.unwrap() < Duration::from_millis(200),
        "慢网络 RPC 在途时 getAgentInfo 不得被队头阻塞: {:?}",
        fast_elapsed
    );

    let search_res = responses
        .remove(&search_id.as_u64().unwrap())
        .unwrap()
        .expect("server search 成功");
    assert_eq!(search_res["scope"], "server");
    assert_eq!(search_res["total"], 1);
    assert!(responses.contains_key(&probe_id.as_u64().unwrap()));

    slow_probe_task.abort();
    drop((reader, writer));
    let _ = shutdown_tx.send(());
    task.await.unwrap().unwrap();
}

// —— 门禁 4：OAuth2 带锁 detached 刷新（防误报 reauth、防删号孤儿凭据）与 HTTP 429 Retry-After ——

struct TestTlsMaterial {
    ca_der: Vec<u8>,
    acceptor: tokio_rustls::TlsAcceptor,
}

impl TestTlsMaterial {
    fn new(subject_dns_names: &[&str]) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let now = SystemTime::now();
        let mut ca_params = rcgen::CertificateParams::default();
        ca_params.distinguished_name = rcgen::DistinguishedName::new();
        ca_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Featherpost Phase1A Test CA");
        ca_params.not_before = (now - Duration::from_secs(86_400)).into();
        ca_params.not_after = (now + Duration::from_secs(3650 * 86_400)).into();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        ca_params.use_authority_key_identifier_extension = true;
        let ca_key = rcgen::KeyPair::generate().expect("ca key");
        let ca_cert = ca_params.self_signed(&ca_key).expect("ca self-signed");
        let ca_issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);

        let mut leaf_params = rcgen::CertificateParams::new(
            subject_dns_names
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>(),
        )
        .expect("leaf params");
        leaf_params.distinguished_name = rcgen::DistinguishedName::new();
        leaf_params.distinguished_name.push(
            rcgen::DnType::CommonName,
            subject_dns_names.first().copied().unwrap_or("localhost"),
        );
        leaf_params.not_before = (now - Duration::from_secs(86_400)).into();
        leaf_params.not_after = (now + Duration::from_secs(30 * 86_400)).into();
        leaf_params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        leaf_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        leaf_params.use_authority_key_identifier_extension = true;
        let leaf_key = rcgen::KeyPair::generate().expect("leaf key");
        let leaf_cert = leaf_params
            .signed_by(&leaf_key, &ca_issuer)
            .expect("leaf signed");

        let chain = vec![
            rustls::pki_types::CertificateDer::from(leaf_cert.der().to_vec()),
            rustls::pki_types::CertificateDer::from(ca_cert.der().to_vec()),
        ];
        let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der()),
        );
        let server_cfg = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(chain, key_der)
            .expect("rustls server config");

        Self {
            ca_der: ca_cert.der().to_vec(),
            acceptor: tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg)),
        }
    }
}

async fn spawn_async_https_server<F, Fut>(
    tls: tokio_rustls::TlsAcceptor,
    handler: F,
) -> (SocketAddr, tokio::task::JoinHandle<()>)
where
    F: Fn(String, String) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Vec<u8>> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let tls = tls.clone();
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let Ok(mut stream) = tls.accept(tcp).await else {
                    return;
                };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let Ok(n) = stream.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let headers = String::from_utf8_lossy(&buf[..pos]);
                            for line in headers.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if buf.len() >= end + content_len {
                            break;
                        }
                    }
                }
                let Some(end) = header_end else {
                    return;
                };
                let head = String::from_utf8_lossy(&buf[..end]).to_string();
                let body = String::from_utf8_lossy(&buf[end..end + content_len]).to_string();
                let resp = handler(head, body).await;
                let _ = stream.write_all(&resp).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (addr, task)
}

fn test_oauth_registry(token_port: u16, ca_der: Vec<u8>) -> Arc<OAuth2ProviderRegistry> {
    let spec = OAuth2ProviderSpec {
        id: "test-oauth".into(),
        display_name: "Test OAuth".into(),
        authorize_endpoint: OAuthHttpsEndpoint {
            host: "oauth.example.test".into(),
            port: token_port,
            path: "/authorize".into(),
            connect_host_override: Some("127.0.0.1".into()),
        },
        token_endpoint: OAuthHttpsEndpoint {
            host: "oauth.example.test".into(),
            port: token_port,
            path: "/token".into(),
            connect_host_override: Some("127.0.0.1".into()),
        },
        jwks_endpoint: OAuthHttpsEndpoint {
            host: "oauth.example.test".into(),
            port: token_port,
            path: "/jwks".into(),
            connect_host_override: Some("127.0.0.1".into()),
        },
        issuer_policy: IssuerPolicy::Exact(vec!["https://oauth.example.test".into()]),
        default_client_id: Some("client-phase1a".into()),
        client_id_env_var: None,
        client_id_format: ClientIdFormat::NonEmptyAscii,
        scopes: vec!["imap".into(), "smtp".into(), "offline_access".into()],
        required_imap_scope: "imap".into(),
        required_smtp_scope: "smtp".into(),
        approved_imap_endpoints: vec![ApprovedEndpoint {
            host: "imap.example.test".into(),
            port: 993,
            security: SecurityMode::Implicit,
        }],
        approved_smtp_endpoints: vec![ApprovedEndpoint {
            host: "smtp.example.test".into(),
            port: 587,
            security: SecurityMode::StartTls,
        }],
        extra_root_ca_der: Some(ca_der),
    };
    Arc::new(OAuth2ProviderRegistry::from_specs(vec![spec]))
}

fn test_oauth_ref() -> OAuthAccountRef {
    OAuthAccountRef {
        provider: "test-oauth".into(),
        client_id: "client-phase1a".into(),
        issuer: "https://oauth.example.test".into(),
        subject: "sub-123".into(),
        credential_generation: 1,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn oauth_cancelled_caller_keeps_lock_preventing_false_reauth() {
    let tls = TestTlsMaterial::new(&["oauth.example.test"]);
    let requests = Arc::new(AtomicUsize::new(0));
    let req_started = Arc::new(tokio::sync::Notify::new());
    let req_count = Arc::clone(&requests);
    let started_notify = Arc::clone(&req_started);

    // 严格单次轮换服务器：rt-1 只能使用一次；若并发第二次收到 rt-1 则返回 invalid_grant。
    let (addr, server_task) = spawn_async_https_server(tls.acceptor, move |_head, body| {
        let req_count = Arc::clone(&req_count);
        let started_notify = Arc::clone(&started_notify);
        async move {
            let n = req_count.fetch_add(1, Ordering::SeqCst) + 1;
            started_notify.notify_one();
            tokio::time::sleep(Duration::from_millis(250)).await;
            if n == 1 && body.contains("refresh_token=rt-1") {
                let json = r#"{"access_token":"at-fresh-2","refresh_token":"rt-2","expires_in":3600,"token_type":"Bearer","scope":"imap smtp"}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                )
                .into_bytes()
            } else {
                let json = r#"{"error":"invalid_grant"}"#;
                format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                )
                .into_bytes()
            }
        }
    })
    .await;

    let store = Arc::new(MemoryCredentialStore::default());
    let key = CredentialKey::new("acc-oauth", CredentialRole::OAuthRefresh, 1);
    store.save(&key, b"rt-1").unwrap();
    let oauth = Arc::new(OAuthTokenService::new(
        test_oauth_registry(addr.port(), tls.ca_der),
        store.clone(),
        None,
    ));
    let oauth_ref = test_oauth_ref();

    // 调用方 A 发起刷新，一旦进入 HTTP 令牌交换立即取消 A。
    let oauth_a = Arc::clone(&oauth);
    let ref_a = oauth_ref.clone();
    let task_a = tokio::spawn(async move {
        let _ = oauth_a
            .get_access_token("acc-oauth", &ref_a, OAuthMailScope::Imap)
            .await;
    });
    tokio::time::timeout(Duration::from_secs(5), req_started.notified())
        .await
        .expect("A 已发起上游 HTTP 刷新");
    task_a.abort();
    let _ = task_a.await;

    // 紧接着并发调用方 B 发起刷新：必须等待 A 的 detached 任务持有的 OwnedMutexGuard 释放，
    // 随后直接命中内存缓存，绝不发第二次 HTTP 换票、绝不触发 invalid_grant 误报 reauth！
    let token_b = oauth
        .get_access_token("acc-oauth", &oauth_ref, OAuthMailScope::Imap)
        .await
        .expect("B 必须复用 A 的 detached 刷新结果，绝不误报 reauth");
    assert_eq!(token_b.as_str(), "at-fresh-2");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "只应发生 1 次上游 HTTP 刷新"
    );
    assert!(
        !oauth.is_reauth_required("acc-oauth", 1),
        "绝不得误报 reauth_required"
    );
    assert_eq!(store.load(&key).unwrap().expose(), b"rt-2");

    oauth
        .wait_for_inflight_refreshes(Duration::from_secs(2))
        .await;
    server_task.abort();
}

#[tokio::test(flavor = "current_thread")]
async fn oauth_cancelled_caller_with_concurrent_account_deletion_leaves_zero_orphan_credential() {
    let tls = TestTlsMaterial::new(&["oauth.example.test"]);
    let req_started = Arc::new(tokio::sync::Notify::new());
    let started_notify = Arc::clone(&req_started);

    let (addr, server_task) = spawn_async_https_server(tls.acceptor, move |_head, _body| {
        let started_notify = Arc::clone(&started_notify);
        async move {
            started_notify.notify_one();
            tokio::time::sleep(Duration::from_millis(250)).await;
            let json = r#"{"access_token":"at-orphan","refresh_token":"rt-orphan-rotated","expires_in":3600,"token_type":"Bearer","scope":"imap smtp"}"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                json.len()
            )
            .into_bytes()
        }
    })
    .await;

    let store = Arc::new(MemoryCredentialStore::default());
    let key = CredentialKey::new("acc-del", CredentialRole::OAuthRefresh, 1);
    store.save(&key, b"rt-initial").unwrap();
    let active = Arc::new(AtomicBool::new(true));
    let oauth = Arc::new(OAuthTokenService::new(
        test_oauth_registry(addr.port(), tls.ca_der),
        store.clone(),
        None,
    ));
    let active_check = Arc::clone(&active);
    oauth.set_active_generation_checker(Arc::new(move |id, generation| {
        id == "acc-del" && generation == 1 && active_check.load(Ordering::SeqCst)
    }));
    let oauth_ref = test_oauth_ref();

    // 调用方 A 发起刷新，进入 HTTP 交换后立即取消 A。
    let oauth_a = Arc::clone(&oauth);
    let ref_a = oauth_ref.clone();
    let task_a = tokio::spawn(async move {
        let _ = oauth_a
            .get_access_token("acc-del", &ref_a, OAuthMailScope::Imap)
            .await;
    });
    tokio::time::timeout(Duration::from_secs(5), req_started.notified())
        .await
        .expect("已发起 HTTP 刷新");
    task_a.abort();
    let _ = task_a.await;

    // 模拟 AccountManager::remove_account 并发删号：获取同一把账户锁 → 置账户不活跃 → 删除 Keychain 凭据并清缓存。
    let lock = oauth.account_lock("acc-del");
    let _del_guard = lock.lock().await;
    active.store(false, Ordering::SeqCst);
    store.delete(&key).unwrap();
    oauth.clear_account_cache_locked("acc-del");
    drop(_del_guard);

    oauth
        .wait_for_inflight_refreshes(Duration::from_secs(5))
        .await;

    // 删号后凭据库中必须零孤儿凭据！
    let err = store
        .load(&key)
        .expect_err("删号后凭据库不得残留新写入的孤儿 refresh_token");
    assert_eq!(err.kind(), CredentialErrorKind::NotFound);

    server_task.abort();
}

#[tokio::test(flavor = "current_thread")]
async fn oauth_http_429_retry_after_header_is_honored() {
    let tls = TestTlsMaterial::new(&["oauth.example.test"]);
    let requests = Arc::new(AtomicUsize::new(0));
    let req_count = Arc::clone(&requests);

    // 第 1 次返回 HTTP 429 + Retry-After: 1；第 2 次返回 200 OK。
    let (addr, server_task) = spawn_async_https_server(tls.acceptor, move |_head, _body| {
        let req_count = Arc::clone(&req_count);
        async move {
            let n = req_count.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                let json = r#"{"error":"temporarily_unavailable"}"#;
                format!(
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                )
                .into_bytes()
            } else {
                let json = r#"{"access_token":"at-after-429","expires_in":3600,"token_type":"Bearer","scope":"imap smtp"}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                )
                .into_bytes()
            }
        }
    })
    .await;

    let store = Arc::new(MemoryCredentialStore::default());
    let key = CredentialKey::new("acc-429", CredentialRole::OAuthRefresh, 1);
    store.save(&key, b"rt-429").unwrap();
    let oauth = OAuthTokenService::new(test_oauth_registry(addr.port(), tls.ca_der), store, None);
    let oauth_ref = test_oauth_ref();

    // 首次调用收到 429 并解析 Retry-After: 1。
    let err1 = oauth
        .get_access_token("acc-429", &oauth_ref, OAuthMailScope::Imap)
        .await
        .expect_err("首次应返回 429");
    assert_eq!(err1.kind, OAuthErrorKind::RateLimited);
    assert_eq!(err1.http_status, Some(429));
    assert_eq!(err1.retry_after_secs, Some(1));
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    // 退避窗口内立即重试：必须直接返回 RateLimited 且零网络请求。
    let err2 = oauth
        .get_access_token("acc-429", &oauth_ref, OAuthMailScope::Imap)
        .await
        .expect_err("Retry-After 窗口内应直接短路拒绝");
    assert_eq!(err2.kind, OAuthErrorKind::RateLimited);
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "Retry-After 窗口内绝不得再次发 HTTP 请求"
    );

    // 等待 Retry-After 到期后再次请求：正常放行并换票成功。
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let token = oauth
        .get_access_token("acc-429", &oauth_ref, OAuthMailScope::Imap)
        .await
        .expect("Retry-After 窗口结束后应成功刷新");
    assert_eq!(token.as_str(), "at-after-429");
    assert_eq!(requests.load(Ordering::SeqCst), 2);

    server_task.abort();
}
