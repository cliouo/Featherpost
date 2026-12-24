//! Phase 1c 负向安全、推送门控与向后兼容集成验收（ADR-0017 / 0018 / 0030 / 0031 补遗）。
//!
//! 覆盖：
//! 1. `bootstrapSession` 严禁 HTTP 与 stdio、严禁通知形态（缺 `id` / `id: null`）、严禁畸形帧、
//!    严禁非首帧（`whoami`/坏帧/伪造反向应答之后）、严禁已降权主体（`authenticate`/重复
//!    `bootstrapSession` 后）、严禁未知/外部插件/内置恢复/移除/身份缝停摆 ID，且任意失败立即关闭连接；
//! 2. 降权后一切 `UserOnly` 方法（`revealPluginToken` / `repairBuiltinFrontend` / `stopManagedAgent` /
//!    `getMenuOtpCode`）必返 `-32016` 且递增 `denied_calls`；
//! 3. 受限前端（仅 `compose`+`settings`，无 `messages_read`）调用 `bootstrapSession` 绝不拿到
//!    `accounts`、`status`、`message_count` 或任何代理密码，也不消费 `OpenIntent`；
//! 4. `PendingAuth` 首帧前推送门控：首帧完成前发射的 `MailFiltered`（含机密正文）、`AccountState`、
//!    `DraftStateChanged`、`TranslationProvidersChanged` 绝不泄露给随后降权的前端；降权后
//!    `messages_read` 前端仅收无正文 `mailbox/changed`，无 `messages_read` 前端零推送，
//!    普通 `User` 连接首帧走 `status` 后照常接收 `message/received`；
//! 5. 零盘写/零 `fsync` 与吊销持久性：连续多次 `bootstrapSession` 绝不改写 `plugin_auth.toml`，
//!    且 `revealPluginToken` 轮换吊销的旧令牌在 daemon 重启后依然被 `-32014` 拒绝。

#![cfg(unix)]

use std::sync::Arc;
use std::time::Duration;

use cordis::Context;
use maild::api::{
    dispatch_with_origin, serve_with_origin, JsonRpcRequest, RequestOrigin, AUTH_REJECTED,
    AUTH_UNSUPPORTED_ORIGIN, INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_PERMITTED,
};
use maild::events::{
    AccountState, AccountStateInfo, AccountStateKind, DraftStateChanged, DraftStateEvent,
    MailFiltered, MailMessage, MailboxChanged, MailboxChangedEvent, TranslationProvidersChanged,
};
use maild::folders::FolderRole;
use maild::frontend::{FrontendBroker, FrontendConfig};
use maild::locale_preference::LocalePreference;
use maild::plugin_identity::{IdentitySeam, PluginKind};
use maild::proxy_preference::{ProxyConfigUpdate, ProxyService};
use maild::store::Store;
use maild::{run_daemon_until, DaemonOptions};
use maild_client::{Endpoint, RpcClient};
use maild_paths::AppPaths;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;

const FULL_FRONTEND_ID: &str = "org.example.full-studio";
const RESTRICTED_FRONTEND_ID: &str = "org.example.compose-only";
const EXTERNAL_PLUGIN_ID: &str = "org.example.ext-plugin";

fn use_memory_credential_store() {
    std::env::set_var("MAILD_TEST_CREDENTIAL_STORE", "memory");
}

fn test_paths(root: &std::path::Path) -> AppPaths {
    AppPaths::from_roots(
        &root.join("config"),
        &root.join("data"),
        Some(&root.join("runtime")),
        Some(&root.join("state")),
        root,
    )
}

fn seal_dir_tree(root: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt as _;
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        out.push(dir.to_path_buf());
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    walk(&p, out);
                } else {
                    out.push(p);
                }
            }
        }
    }
    let mut entries = Vec::new();
    walk(root, &mut entries);
    for path in entries {
        let mode = if path.is_dir() { 0o700 } else { 0o600 };
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
}

fn write_frontend_manifest(
    frontend_dir: &std::path::Path,
    id: &str,
    capabilities: &str,
    permissions: &str,
) {
    let pkg = frontend_dir.join(id);
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(
        pkg.join("frontend.toml"),
        format!(
            "schema_version = 2\nprotocol_version = 1\nid = \"{id}\"\nname = \"Fixture {id}\"\nversion = \"1.0.0\"\nlifecycle = \"independent\"\ncapabilities = [{capabilities}]\npermissions = [{permissions}]\n"
        ),
    )
    .unwrap();
    seal_dir_tree(&pkg);
}

fn write_external_manifest(plugin_dir: &std::path::Path, id: &str) {
    let pkg = plugin_dir.join(id);
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(
        pkg.join("plugin.toml"),
        format!(
            "schema_version = 1\nprotocol_version = 1\nid = \"{id}\"\nname = \"External {id}\"\nversion = \"1.0.0\"\nlifecycle = \"independent\"\ncapabilities = [\"messages_read\"]\n"
        ),
    )
    .unwrap();
    seal_dir_tree(&pkg);
}

fn write_daemon_config(paths: &AppPaths) {
    use std::os::unix::fs::PermissionsExt as _;
    for dir in [
        &paths.config_dir,
        &paths.data_dir,
        &paths.runtime_dir,
        &paths.plugin_dir,
        &paths.frontend_dir,
    ] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::write(
        &paths.config_file,
        r#"
[plugins.store.config]
db_path = "mail.sqlite3"
[plugins.api.config]
transport = "unix"
listen = "mail.sock"
[plugins.frontend.config]
default = "builtin-egui"
[plugins.external.config]
"#,
    )
    .unwrap();
}

type DaemonTask = tokio::task::JoinHandle<Result<(), maild::DaemonError>>;

fn spawn_daemon(paths: &AppPaths) -> (DaemonTask, tokio::sync::oneshot::Sender<()>) {
    let options = DaemonOptions::new(paths.config_file.clone(), paths.clone()).unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(run_daemon_until(options, async move {
        let _ = shutdown_rx.await;
    }));
    (task, shutdown_tx)
}

async fn wait_socket_or_fail(task: &mut DaemonTask, socket: &std::path::Path) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        if tokio::time::Instant::now() >= deadline {
            let err = (&mut *task).await.expect("daemon task").err();
            panic!("socket 未出现，daemon 错误: {err:?}");
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

async fn send_raw_line_and_read(
    stream: &mut UnixStream,
    raw_line: &str,
) -> (Option<Value>, bool) {
    let (r, mut w) = stream.split();
    w.write_all(raw_line.as_bytes()).await.unwrap();
    w.write_all(b"\n").await.unwrap();
    w.flush().await.unwrap();
    let mut reader = BufReader::new(r);
    let mut line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut line))
        .await
        .expect("读取首帧应答超时")
        .unwrap();
    let first = if n == 0 {
        None
    } else {
        Some(serde_json::from_str::<Value>(line.trim()).expect("合法 JSON 应答"))
    };
    let mut eof_buf = String::new();
    let closed = matches!(
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut eof_buf)).await,
        Ok(Ok(0) | Err(_))
    );
    (first, closed)
}

fn setup_in_process_context(dir: &std::path::Path) -> (Context, Arc<IdentitySeam>) {
    use std::os::unix::fs::PermissionsExt as _;
    let frontends_root = dir.join("frontends");
    std::fs::create_dir_all(&frontends_root).unwrap();
    std::fs::set_permissions(&frontends_root, std::fs::Permissions::from_mode(0o700)).unwrap();

    write_frontend_manifest(
        &frontends_root,
        FULL_FRONTEND_ID,
        "\"inbox\", \"message\", \"compose\", \"settings\"",
        "\"mailbox_write\", \"accounts_manage\", \"plugins_manage\", \"drafts_read\"",
    );
    write_frontend_manifest(
        &frontends_root,
        RESTRICTED_FRONTEND_ID,
        "\"compose\", \"settings\"",
        "",
    );

    let ctx = Context::new();
    let store = Arc::new(Store::open("").unwrap());
    store
        .upsert_folder("acct-1", "INBOX", "INBOX", Some(FolderRole::Inbox))
        .unwrap();
    store
        .insert_message(&MailMessage {
            account: "acct-1".into(),
            folder: "INBOX".into(),
            uid: "1".into(),
            sender: "alice@example.test".into(),
            recipient: "me@example.test".into(),
            subject: "Secret Subject".into(),
            body: "Top secret stored body".into(),
            received_at: 100,
            sort_at: 100,
            ..Default::default()
        })
        .unwrap();
    ctx.provide::<Store>(store);

    let broker = Arc::new(
        FrontendBroker::with_install_root(
            &FrontendConfig {
                default: FULL_FRONTEND_ID.into(),
            },
            Some(&frontends_root),
        )
        .unwrap(),
    );
    ctx.provide::<FrontendBroker>(broker);

    let seam = IdentitySeam::open(dir.join("plugin_auth.toml"));
    seam.reconcile(
        PluginKind::Frontend,
        &[FULL_FRONTEND_ID, RESTRICTED_FRONTEND_ID],
    )
    .unwrap();
    ctx.provide::<IdentitySeam>(Arc::clone(&seam));

    let locale = Arc::new(LocalePreference::open_with_system(
        dir.join("locale_preference.toml"),
        || vec!["zh-Hans".into()],
    ));
    ctx.provide::<LocalePreference>(locale);

    let proxy = Arc::new(ProxyService::open(dir.join("proxy_preference.toml")));
    let proxy_update: ProxyConfigUpdate = serde_json::from_value(json!({
        "mode": "custom",
        "custom": {
            "protocol": "http",
            "host": "127.0.0.1",
            "port": 8888,
            "username": "proxy-user",
            "password": "SUPER-SECRET-PROXY-PASS",
            "clear_password": false,
            "bypass": []
        },
        "clear_password": false
    }))
    .unwrap();
    proxy.set(&proxy_update).unwrap();
    ctx.provide::<ProxyService>(proxy);

    (ctx, seam)
}

#[tokio::test(flavor = "current_thread")]
async fn bootstrap_session_rejects_http_and_stdio_and_closes_stdio_stream() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, _seam) = setup_in_process_context(dir.path());

    // 1. HTTP origin strictly rejected.
    let http_resp = dispatch_with_origin(
        &ctx,
        RequestOrigin::Http,
        &JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "bootstrapSession".into(),
            params: json!({ "frontend_id": FULL_FRONTEND_ID }),
            id: json!(1),
        },
    )
    .await;
    assert_eq!(
        http_resp.error.as_ref().map(|e| e.code),
        Some(INVALID_REQUEST),
        "HTTP must reject bootstrapSession: {http_resp:?}"
    );

    // 2. Stdio origin strictly rejected AND closes stream immediately.
    let (client, server) = tokio::io::duplex(16 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server);
    let srv = tokio::spawn(serve_with_origin(
        ctx.clone(),
        RequestOrigin::Stdio,
        BufReader::new(srv_r),
        srv_w,
    ));
    let (cli_r, mut cli_w) = tokio::io::split(client);
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "bootstrapSession",
        "params": { "frontend_id": FULL_FRONTEND_ID }
    });
    cli_w
        .write_all(format!("{req}\n").as_bytes())
        .await
        .unwrap();
    cli_w.flush().await.unwrap();
    let mut reader = BufReader::new(cli_r);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let val: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(val["error"]["code"], INVALID_REQUEST);
    let mut tail = String::new();
    let eof = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut tail))
        .await
        .expect("stdio must close immediately on bootstrapSession failure")
        .unwrap();
    assert_eq!(eof, 0, "stdio connection must close after failure");
    srv.await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn bootstrap_session_enforces_first_frame_non_notification_and_closes_on_every_failure() {
    use_memory_credential_store();
    let dir = tempfile::tempdir().unwrap();
    let paths = test_paths(dir.path());
    write_daemon_config(&paths);
    write_frontend_manifest(
        &paths.frontend_dir,
        FULL_FRONTEND_ID,
        "\"inbox\", \"message\", \"compose\", \"settings\"",
        "\"mailbox_write\"",
    );
    write_external_manifest(&paths.plugin_dir, EXTERNAL_PLUGIN_ID);

    let (mut task, shutdown) = spawn_daemon(&paths);
    let socket = paths.runtime_dir.join("mail.sock");
    wait_socket_or_fail(&mut task, &socket).await;

    // 1. Notification form (no id) -> rejected + socket closed.
    {
        let mut stream = UnixStream::connect(&socket).await.unwrap();
        let (resp, closed) = send_raw_line_and_read(
            &mut stream,
            &json!({
                "jsonrpc": "2.0",
                "method": "bootstrapSession",
                "params": { "frontend_id": FULL_FRONTEND_ID }
            })
            .to_string(),
        )
        .await;
        assert_eq!(resp.as_ref().unwrap()["error"]["code"], INVALID_REQUEST);
        assert!(closed, "notification form without id must close socket");
    }

    // 2. Notification form (explicit id: null) -> rejected + socket closed.
    {
        let mut stream = UnixStream::connect(&socket).await.unwrap();
        let (resp, closed) = send_raw_line_and_read(
            &mut stream,
            &json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "method": "bootstrapSession",
                "params": { "frontend_id": FULL_FRONTEND_ID }
            })
            .to_string(),
        )
        .await;
        assert_eq!(resp.as_ref().unwrap()["error"]["code"], INVALID_REQUEST);
        assert!(closed, "id:null notification form must close socket");
    }

    // 3. Malformed params (non-object params / unknown field) -> rejected + socket closed.
    {
        let mut stream = UnixStream::connect(&socket).await.unwrap();
        let (resp, closed) = send_raw_line_and_read(
            &mut stream,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "bootstrapSession",
                "params": "bad-string"
            })
            .to_string(),
        )
        .await;
        assert_eq!(resp.as_ref().unwrap()["error"]["code"], INVALID_REQUEST);
        assert!(closed, "malformed bootstrapSession frame must close socket");
    }
    {
        let mut stream = UnixStream::connect(&socket).await.unwrap();
        let (resp, closed) = send_raw_line_and_read(
            &mut stream,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "bootstrapSession",
                "params": { "frontend_id": FULL_FRONTEND_ID, "include_secret": true }
            })
            .to_string(),
        )
        .await;
        assert_eq!(resp.as_ref().unwrap()["error"]["code"], INVALID_PARAMS);
        assert!(closed, "unknown param must fail and close socket");
    }

    // 4. Unknown / external-plugin / builtin frontend IDs -> -32602 + socket closed.
    for bad_id in ["org.example.missing", EXTERNAL_PLUGIN_ID, "builtin-egui", "builtin-recovery", "../evil"] {
        let mut stream = UnixStream::connect(&socket).await.unwrap();
        let (resp, closed) = send_raw_line_and_read(
            &mut stream,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "bootstrapSession",
                "params": { "frontend_id": bad_id }
            })
            .to_string(),
        )
        .await;
        assert_eq!(
            resp.as_ref().unwrap()["error"]["code"],
            INVALID_PARAMS,
            "bad id {bad_id} must return -32602: {resp:?}"
        );
        assert!(closed, "bad id {bad_id} must close socket");
    }

    // 5. Non-first frame after `whoami`, after malformed JSON, and after fake reverse response -> -32014 + closed.
    for (label, first_frame) in [
        (
            "after_whoami",
            json!({"jsonrpc": "2.0", "id": 1, "method": "whoami", "params": {}}).to_string(),
        ),
        ("after_bad_json", "{not-json".to_string()),
        (
            "after_fake_provider_response",
            json!({"jsonrpc": "2.0", "id": 99, "result": {}}).to_string(),
        ),
    ] {
        let stream = UnixStream::connect(&socket).await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut reader = BufReader::new(r);
        w.write_all(format!("{first_frame}\n").as_bytes())
            .await
            .unwrap();
        w.flush().await.unwrap();
        if label != "after_fake_provider_response" {
            let mut first_reply = String::new();
            reader.read_line(&mut first_reply).await.unwrap();
        }
        let req2 = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "bootstrapSession",
            "params": { "frontend_id": FULL_FRONTEND_ID }
        });
        w.write_all(format!("{req2}\n").as_bytes()).await.unwrap();
        w.flush().await.unwrap();
        let mut reply2 = String::new();
        reader.read_line(&mut reply2).await.unwrap();
        let val: Value = serde_json::from_str(reply2.trim()).unwrap();
        assert_eq!(
            val["error"]["code"], AUTH_REJECTED,
            "{label}: non-first-frame bootstrapSession must return -32014: {val}"
        );
        let mut tail = String::new();
        let n = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut tail))
            .await
            .expect("must close after non-first-frame failure")
            .unwrap();
        assert_eq!(n, 0, "{label}: socket must close immediately");
    }

    // 6. Repeat bootstrapSession on already-bootstrapped session -> -32016 + closed.
    {
        let stream = UnixStream::connect(&socket).await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut reader = BufReader::new(r);
        let req1 = json!({
            "jsonrpc": "2.0", "id": 1, "method": "bootstrapSession",
            "params": { "frontend_id": FULL_FRONTEND_ID }
        });
        w.write_all(format!("{req1}\n").as_bytes()).await.unwrap();
        w.flush().await.unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let v1: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(v1["result"]["principal"], format!("frontend:{FULL_FRONTEND_ID}"));

        let req2 = json!({
            "jsonrpc": "2.0", "id": 2, "method": "bootstrapSession",
            "params": { "frontend_id": FULL_FRONTEND_ID }
        });
        w.write_all(format!("{req2}\n").as_bytes()).await.unwrap();
        w.flush().await.unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let v2: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(v2["error"]["code"], METHOD_NOT_PERMITTED);
        line.clear();
        let eof = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
            .await
            .expect("repeat bootstrapSession must close socket")
            .unwrap();
        assert_eq!(eof, 0);
    }

    // 7. bootstrapSession after `authenticate` (already downgraded to Plugin) -> -32016 + closed.
    {
        let client = RpcClient::new(Endpoint::Unix {
            path: socket.clone(),
        })
        .unwrap();
        let token = client
            .reveal_plugin_token(EXTERNAL_PLUGIN_ID, None)
            .await
            .unwrap();
        let stream = UnixStream::connect(&socket).await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut reader = BufReader::new(r);
        let auth = json!({
            "jsonrpc": "2.0", "id": 1, "method": "authenticate",
            "params": { "token": token }
        });
        w.write_all(format!("{auth}\n").as_bytes()).await.unwrap();
        w.flush().await.unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert!(serde_json::from_str::<Value>(&line).unwrap()["error"].is_null());

        let bs = json!({
            "jsonrpc": "2.0", "id": 2, "method": "bootstrapSession",
            "params": { "frontend_id": FULL_FRONTEND_ID }
        });
        w.write_all(format!("{bs}\n").as_bytes()).await.unwrap();
        w.flush().await.unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let val: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(val["error"]["code"], METHOD_NOT_PERMITTED);
        line.clear();
        let eof = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
            .await
            .expect("post-authenticate bootstrapSession must close socket")
            .unwrap();
        assert_eq!(eof, 0);
    }

    // 8. Removed frontend (deleted + refreshPlugins) -> immediately rejected (-32602) + socket closed.
    {
        std::fs::remove_dir_all(paths.frontend_dir.join(FULL_FRONTEND_ID)).unwrap();
        let client = RpcClient::new(Endpoint::Unix {
            path: socket.clone(),
        })
        .unwrap();
        let refreshed = client.call("refreshPlugins", json!({})).await.unwrap();
        assert_eq!(refreshed["frontend"]["reloaded"], true);
        let mut stream = UnixStream::connect(&socket).await.unwrap();
        let (resp, closed) = send_raw_line_and_read(
            &mut stream,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "bootstrapSession",
                "params": { "frontend_id": FULL_FRONTEND_ID }
            })
            .to_string(),
        )
        .await;
        assert_eq!(
            resp.as_ref().unwrap()["error"]["code"],
            INVALID_PARAMS,
            "removed frontend must fail closed with -32602: {resp:?}"
        );
        assert!(closed, "removed frontend failure must close socket");
    }

    let _ = shutdown.send(());
    task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn bootstrap_session_enforces_post_downgrade_capabilities_and_user_only_wall() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, seam) = setup_in_process_context(dir.path());

    // Queue an OpenIntent before bootstrapSession to verify it is NEVER consumed.
    ctx.get::<FrontendBroker>()
        .unwrap()
        .open_for(
            Some(RESTRICTED_FRONTEND_ID),
            maild::frontend::OpenIntent::Settings,
        )
        .unwrap();

    // A. Restricted frontend (Compose + Settings ONLY, NO messages_read):
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server);
    let srv_restricted = tokio::spawn(serve_with_origin(
        ctx.clone(),
        RequestOrigin::UnixSocket,
        BufReader::new(srv_r),
        srv_w,
    ));
    let mut conn = maild_client::StreamConnection::from_stream(client);
    let raw = conn
        .call(
            "bootstrapSession",
            json!({ "frontend_id": RESTRICTED_FRONTEND_ID }),
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(raw["principal"], format!("frontend:{RESTRICTED_FRONTEND_ID}"));
    assert_eq!(
        raw["agentInfo"]["protocol_version"],
        maild_client::PROTOCOL_VERSION
    );
    assert_eq!(raw["locale"]["effective"], json!(["zh-Hans"]));
    assert!(
        raw.get("accounts").is_none(),
        "restricted frontend without messages_read MUST NOT receive accounts: {raw}"
    );
    assert!(
        raw.get("status").is_none(),
        "restricted frontend without messages_read MUST NOT receive status/message_count: {raw}"
    );
    let serialized = serde_json::to_string(&raw).unwrap();
    assert!(!serialized.contains("SUPER-SECRET-PROXY-PASS"));
    assert!(!serialized.contains("proxy-user"));
    assert!(!serialized.contains("Top secret stored body"));
    assert!(!serialized.contains("message_count"));

    // OpenIntent was NOT consumed by bootstrapSession.
    let claimed = conn
        .call(
            "claimNextOpenIntent",
            json!({ "frontend": RESTRICTED_FRONTEND_ID }),
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(claimed["intent"]["route"], "settings");

    // Post-downgrade messages_read & UserOnly methods MUST return -32016!
    for (method, params) in [
        ("status", json!({})),
        ("listAccounts", json!({})),
        ("listMessages", json!({})),
        (
            "revealPluginToken",
            json!({ "id": FULL_FRONTEND_ID, "kind": "frontend" }),
        ),
        ("repairBuiltinFrontend", json!({})),
        ("stopManagedAgent", json!({})),
        (
            "getMenuOtpCode",
            json!({ "account": "acct-1", "folder": "INBOX", "uid": "1" }),
        ),
    ] {
        let err = conn.call(method, params, |_| {}).await.unwrap_err();
        assert_eq!(
            err.rpc_code,
            Some(METHOD_NOT_PERMITTED),
            "post-downgrade {method} must return -32016: {err:?}"
        );
    }
    assert!(
        seam.denied_total(&format!("frontend:{RESTRICTED_FRONTEND_ID}")) >= 7,
        "denials must be recorded on IdentitySeam"
    );
    drop(conn);
    srv_restricted.await.unwrap();

    // B. Full frontend (has messages_read): receives accounts & lightweight status (no runtime BLOB scan),
    //    AND post-downgrade UserOnly methods STILL return -32016.
    let (client2, server2) = tokio::io::duplex(64 * 1024);
    let (srv_r2, srv_w2) = tokio::io::split(server2);
    let srv_full = tokio::spawn(serve_with_origin(
        ctx.clone(),
        RequestOrigin::UnixSocket,
        BufReader::new(srv_r2),
        srv_w2,
    ));
    let mut conn2 = maild_client::StreamConnection::from_stream(client2);
    let full = conn2
        .bootstrap_session(FULL_FRONTEND_ID)
        .await
        .unwrap();
    assert_eq!(full.principal, format!("frontend:{FULL_FRONTEND_ID}"));
    assert_eq!(full.agent_info.protocol_version, maild_client::PROTOCOL_VERSION);
    assert_eq!(full.status.as_ref().map(|s| s.message_count), Some(1));
    assert!(full.accounts.is_some());
    assert_eq!(
        conn2.call("whoami", json!({}), |_| {}).await.unwrap()["principal"],
        format!("frontend:{FULL_FRONTEND_ID}")
    );
    for (method, params) in [
        (
            "revealPluginToken",
            json!({ "id": FULL_FRONTEND_ID, "kind": "frontend" }),
        ),
        ("repairBuiltinFrontend", json!({})),
        ("stopManagedAgent", json!({})),
    ] {
        let err = conn2.call(method, params, |_| {}).await.unwrap_err();
        assert_eq!(
            err.rpc_code,
            Some(METHOD_NOT_PERMITTED),
            "full frontend post-downgrade {method} must return -32016"
        );
    }
    drop(conn2);
    srv_full.await.unwrap();

    // C. Unavailable IdentitySeam fails closed with -32015 and closes connection.
    {
        use std::os::unix::fs::PermissionsExt as _;
        let broken_path = dir.path().join("broken_plugin_auth.toml");
        std::fs::write(&broken_path, "format_version = 99\n").unwrap();
        std::fs::set_permissions(&broken_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let broken_ctx = Context::new();
        broken_ctx.provide::<FrontendBroker>(ctx.get::<FrontendBroker>().unwrap());
        broken_ctx.provide::<IdentitySeam>(IdentitySeam::open(broken_path));
        let (c3, s3) = tokio::io::duplex(16 * 1024);
        let (sr3, sw3) = tokio::io::split(s3);
        let srv3 = tokio::spawn(serve_with_origin(
            broken_ctx,
            RequestOrigin::UnixSocket,
            BufReader::new(sr3),
            sw3,
        ));
        let mut conn3 = maild_client::StreamConnection::from_stream(c3);
        let err = conn3.bootstrap_session(FULL_FRONTEND_ID).await.unwrap_err();
        assert_eq!(err.rpc_code, Some(AUTH_UNSUPPORTED_ORIGIN));
        assert!(
            conn3.call("whoami", json!({}), |_| {}).await.is_err(),
            "unavailable seam failure must close socket"
        );
        srv3.await.unwrap();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn pending_auth_push_gate_blocks_pre_downgrade_user_body_leaks_and_preserves_user_cli_pushes()
{
    let dir = tempfile::tempdir().unwrap();
    let (ctx, _seam) = setup_in_process_context(dir.path());

    let emit_sensitive_burst = |ctx: &Context, marker: &str| {
        ctx.emit::<MailFiltered>(MailMessage {
            account: "acct-1".into(),
            folder: "INBOX".into(),
            uid: "99".into(),
            sender: "vip@example.test".into(),
            subject: format!("Subject {marker}"),
            body: format!("CONFIDENTIAL_BODY_{marker}"),
            received_at: 999,
            sort_at: 999,
            ..Default::default()
        });
        ctx.emit::<AccountState>(AccountStateInfo::plain("acct-1", AccountStateKind::Online));
        ctx.emit::<DraftStateChanged>(DraftStateEvent {
            id: "draft-secret".into(),
            account: "acct-1".into(),
            version: 1,
            send_state: "sending".into(),
            sent_archive: None,
        });
        ctx.emit::<TranslationProvidersChanged>(maild_client::TranslationProvidersResult {
            generation: 1,
            providers: vec![],
        });
        ctx.emit::<MailboxChanged>(MailboxChangedEvent {
            scope: "folder".into(),
            account: Some("acct-1".into()),
            folder: Some("INBOX".into()),
            rev: 1,
        });
    };

    // Case 1: Full frontend connects -> sensitive burst arrives BEFORE frame 1 -> bootstrapSession.
    // MUST receive ZERO User-level `message/received` frames and ZERO pre-auth secret body bytes!
    {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server);
        let srv = tokio::spawn(serve_with_origin(
            ctx.clone(),
            RequestOrigin::UnixSocket,
            BufReader::new(srv_r),
            srv_w,
        ));
        tokio::task::yield_now().await;

        emit_sensitive_burst(&ctx, "BEFORE_FRAME_1");
        tokio::task::yield_now().await;

        let mut conn = maild_client::StreamConnection::from_stream(client);
        let mut pre_or_mid_notifs = Vec::new();
        let res = conn
            .bootstrap_session_with_timeout(
                FULL_FRONTEND_ID,
                Duration::from_secs(3),
                |n| pre_or_mid_notifs.push(n),
            )
            .await
            .unwrap();
        assert_eq!(res.principal, format!("frontend:{FULL_FRONTEND_ID}"));
        let serialized_notifs = format!("{pre_or_mid_notifs:?}");
        assert!(
            !serialized_notifs.contains("message/received")
                && !serialized_notifs.contains("CONFIDENTIAL_BODY_BEFORE_FRAME_1")
                && !serialized_notifs.contains("draft/state")
                && !serialized_notifs.contains("account/state"),
            "PendingAuth gate MUST block all pre-downgrade sensitive frames: {pre_or_mid_notifs:?}"
        );

        // Post-downgrade MailFiltered MUST deliver body-less `mailbox/changed`, NEVER `message/received`.
        ctx.emit::<MailFiltered>(MailMessage {
            account: "acct-1".into(),
            folder: "INBOX".into(),
            uid: "100".into(),
            sender: "vip@example.test".into(),
            subject: "Post".into(),
            body: "POST_AUTH_SECRET_BODY".into(),
            received_at: 1000,
            sort_at: 1000,
            ..Default::default()
        });
        let post = tokio::time::timeout(Duration::from_secs(2), conn.next_incoming())
            .await
            .expect("expected post-downgrade mailbox/changed")
            .unwrap();
        let maild_client::Incoming::Notification(notif) = post else {
            panic!("expected notification");
        };
        assert_eq!(notif.method, "mailbox/changed");
        let post_json = serde_json::to_string(&notif.params).unwrap();
        assert!(!post_json.contains("POST_AUTH_SECRET_BODY"));

        drop(conn);
        srv.await.unwrap();
    }

    // Case 2: Restricted frontend (no messages_read / drafts_read / plugins_manage) gets ZERO
    // sensitive pushes both BEFORE and AFTER bootstrapSession!
    {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server);
        let srv = tokio::spawn(serve_with_origin(
            ctx.clone(),
            RequestOrigin::UnixSocket,
            BufReader::new(srv_r),
            srv_w,
        ));
        tokio::task::yield_now().await;

        emit_sensitive_burst(&ctx, "RESTRICTED_PRE");
        tokio::task::yield_now().await;

        let mut conn = maild_client::StreamConnection::from_stream(client);
        let mut captured = Vec::new();
        let res = conn
            .bootstrap_session_with_timeout(
                RESTRICTED_FRONTEND_ID,
                Duration::from_secs(3),
                |n| captured.push(n),
            )
            .await
            .unwrap();
        assert_eq!(res.principal, format!("frontend:{RESTRICTED_FRONTEND_ID}"));

        emit_sensitive_burst(&ctx, "RESTRICTED_POST");
        let _ = conn
            .call("whoami", json!({}), |n| captured.push(n))
            .await
            .unwrap();
        assert!(
            captured.is_empty(),
            "restricted frontend must receive ZERO unauthorized pushes pre/post downgrade: {captured:?}"
        );
        drop(conn);
        srv.await.unwrap();
    }

    // Case 3: Normal User CLI connection taking non-bootstrapSession frame 1 (`status`)
    // activates User pushes and receives `message/received` normally.
    {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server);
        let srv = tokio::spawn(serve_with_origin(
            ctx.clone(),
            RequestOrigin::UnixSocket,
            BufReader::new(srv_r),
            srv_w,
        ));
        let mut conn = maild_client::StreamConnection::from_stream(client);
        let _ = conn.call("status", json!({}), |_| {}).await.unwrap();
        ctx.emit::<MailFiltered>(MailMessage {
            account: "acct-1".into(),
            folder: "INBOX".into(),
            uid: "200".into(),
            sender: "cli@example.test".into(),
            subject: "CLI Push".into(),
            body: "CLI_USER_BODY".into(),
            received_at: 2000,
            sort_at: 2000,
            ..Default::default()
        });
        let incoming = tokio::time::timeout(Duration::from_secs(2), conn.next_incoming())
            .await
            .expect("User CLI connection must receive message/received after frame 1")
            .unwrap();
        let maild_client::Incoming::Notification(notif) = incoming else {
            panic!("expected notification");
        };
        assert_eq!(notif.method, "message/received");
        assert!(notif.params["body"].as_str().unwrap().contains("CLI_USER_BODY"));
        drop(conn);
        srv.await.unwrap();
    }

    // Case 4: Failed bootstrapSession with pre-frame-1 MailFiltered burst leaks ZERO messages and closes.
    {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server);
        let srv = tokio::spawn(serve_with_origin(
            ctx.clone(),
            RequestOrigin::UnixSocket,
            BufReader::new(srv_r),
            srv_w,
        ));
        tokio::task::yield_now().await;
        emit_sensitive_burst(&ctx, "FAILED_BOOTSTRAP");
        tokio::task::yield_now().await;

        let mut conn = maild_client::StreamConnection::from_stream(client);
        let mut leaked = Vec::new();
        let err = conn
            .bootstrap_session_with_timeout("org.example.missing", Duration::from_secs(2), |n| {
                leaked.push(n)
            })
            .await
            .unwrap_err();
        assert_eq!(err.rpc_code, Some(INVALID_PARAMS));
        assert!(
            leaked.is_empty(),
            "failed bootstrapSession must leak ZERO pre-frame-1 pushes: {leaked:?}"
        );
        assert!(conn.next_incoming().await.is_err(), "socket must close after failure");
        srv.await.unwrap();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn bootstrap_session_performs_zero_plugin_auth_writes_and_revocation_survives_restart() {
    use_memory_credential_store();
    let dir = tempfile::tempdir().unwrap();
    let paths = test_paths(dir.path());
    write_daemon_config(&paths);
    write_frontend_manifest(
        &paths.frontend_dir,
        FULL_FRONTEND_ID,
        "\"inbox\", \"message\", \"compose\", \"settings\"",
        "\"mailbox_write\"",
    );
    write_external_manifest(&paths.plugin_dir, EXTERNAL_PLUGIN_ID);

    let socket = paths.runtime_dir.join("mail.sock");
    let auth_registry = paths.config_dir.join("plugin_auth.toml");

    // 1. Start daemon #1, run legacy revealPluginToken twice so token1 is revoked by token2.
    let (mut task1, shutdown1) = spawn_daemon(&paths);
    wait_socket_or_fail(&mut task1, &socket).await;

    let user = RpcClient::new(Endpoint::Unix {
        path: socket.clone(),
    })
    .unwrap();
    let token1 = user
        .reveal_plugin_token(FULL_FRONTEND_ID, Some("frontend"))
        .await
        .unwrap();
    let token2 = user
        .reveal_plugin_token(FULL_FRONTEND_ID, Some("frontend"))
        .await
        .unwrap();
    assert_ne!(token1, token2);

    // Snapshot exact bytes & mtime of `plugin_auth.toml`.
    let before_bytes = std::fs::read(&auth_registry).unwrap();
    let before_mtime = std::fs::metadata(&auth_registry).unwrap().modified().unwrap();

    // 2. Run 5 fresh `bootstrapSession` connections: ZERO writes to `plugin_auth.toml`!
    for _ in 0..5 {
        let mut conn = user.connect_stream().await.unwrap();
        let res = conn.bootstrap_session(FULL_FRONTEND_ID).await.unwrap();
        assert_eq!(res.principal, format!("frontend:{FULL_FRONTEND_ID}"));
        assert_eq!(
            res.agent_info.protocol_version,
            maild_client::PROTOCOL_VERSION
        );
    }
    assert_eq!(
        std::fs::read(&auth_registry).unwrap(),
        before_bytes,
        "bootstrapSession must perform ZERO writes to plugin_auth.toml"
    );
    assert_eq!(
        std::fs::metadata(&auth_registry).unwrap().modified().unwrap(),
        before_mtime,
        "bootstrapSession must NOT touch or rewrite plugin_auth.toml mtime"
    );

    // 3. Restart daemon cleanly -> revoked token1 MUST STILL BE REJECTED (-32014),
    //    token2 MUST STILL WORK, and bootstrapSession MUST STILL WORK with 0 writes!
    let _ = shutdown1.send(());
    task1.await.unwrap().unwrap();

    let (mut task2, shutdown2) = spawn_daemon(&paths);
    wait_socket_or_fail(&mut task2, &socket).await;

    let mut revoked_conn = user.connect_stream().await.unwrap();
    let err = revoked_conn.authenticate(&token1).await.unwrap_err();
    assert_eq!(
        err.rpc_code,
        Some(AUTH_REJECTED),
        "revoked token1 must STILL be rejected after daemon restart"
    );

    let mut valid_conn = user.connect_stream().await.unwrap();
    valid_conn.authenticate(&token2).await.unwrap();
    assert_eq!(
        valid_conn.call("whoami", json!({}), |_| {}).await.unwrap()["principal"],
        format!("frontend:{FULL_FRONTEND_ID}")
    );

    let mut bs_conn = user.connect_stream().await.unwrap();
    let bs_after = bs_conn.bootstrap_session(FULL_FRONTEND_ID).await.unwrap();
    assert_eq!(bs_after.principal, format!("frontend:{FULL_FRONTEND_ID}"));
    assert_eq!(std::fs::read(&auth_registry).unwrap(), before_bytes);
    assert_eq!(
        std::fs::metadata(&auth_registry).unwrap().modified().unwrap(),
        before_mtime
    );

    let _ = shutdown2.send(());
    task2.await.unwrap().unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn bootstrap_session_message_count_uses_o1_folder_stats_and_preserves_status_physical_count()
{
    let dir = tempfile::tempdir().unwrap();
    let (ctx, _seam) = setup_in_process_context(dir.path());
    let store = ctx.get::<Store>().unwrap();

    // 验证 bootstrapSession 使用的查询计划走 O(1) `SCAN folder_stats`，零 `SCAN messages`。
    let plan = store
        .explain_visible_message_count_plan()
        .unwrap()
        .join(" | ");
    assert!(
        plan.contains("SCAN folder_stats"),
        "bootstrapSession message_count query must scan folder_stats: {plan}"
    );
    assert!(
        !plan.contains("messages"),
        "bootstrapSession message_count query must NOT scan messages: {plan}"
    );

    // setup_in_process_context 已在 acct-1/INBOX 写入 1 封邮件；再补 2 封（跨文件夹）并乐观移动 1 封。
    store
        .upsert_folder("acct-1", "Archive", "Archive", Some(FolderRole::Archive))
        .unwrap();
    store
        .upsert_folder("acct-2", "INBOX", "INBOX", Some(FolderRole::Inbox))
        .unwrap();
    for (account, folder, uid) in [("acct-1", "INBOX", "2"), ("acct-2", "INBOX", "3")] {
        store
            .insert_message(&MailMessage {
                account: account.into(),
                folder: folder.into(),
                uid: uid.into(),
                sender: "bob@example.test".into(),
                recipient: "me@example.test".into(),
                subject: format!("Subject {uid}"),
                body: "Body".into(),
                received_at: 200,
                sort_at: 200,
                ..Default::default()
            })
            .unwrap();
    }
    store
        .queue_move_ops("acct-1", "INBOX", &["2".into()], "Archive", 300)
        .unwrap();
    assert_eq!(store.visible_message_count().unwrap(), 2);
    assert_eq!(store.count().unwrap(), 3);

    // 1. bootstrapSession 返回准确可见计数（2，来自 folder_stats）。
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server);
    let srv = tokio::spawn(serve_with_origin(
        ctx.clone(),
        RequestOrigin::UnixSocket,
        BufReader::new(srv_r),
        srv_w,
    ));
    let mut conn = maild_client::StreamConnection::from_stream(client);
    let bs = conn.bootstrap_session(FULL_FRONTEND_ID).await.unwrap();
    assert_eq!(
        bs.status.as_ref().map(|s| s.message_count),
        Some(2),
        "bootstrapSession must return O(1) folder_stats visible message count"
    );
    drop(conn);
    srv.await.unwrap();

    // 2. 独立 status RPC 仍保持物理行数口径（3，语义 100% 不变）。
    let status_resp = dispatch_with_origin(
        &ctx,
        RequestOrigin::UnixSocket,
        &JsonRpcRequest {
            jsonrpc: "2.0".into(),
            id: json!(1),
            method: "status".into(),
            params: json!({ "include_runtime": false }),
        },
    )
    .await;
    assert_eq!(
        status_resp
            .result
            .as_ref()
            .and_then(|v| v["message_count"].as_i64()),
        Some(3),
        "standalone status RPC must preserve physical store.count() semantics"
    );
}
