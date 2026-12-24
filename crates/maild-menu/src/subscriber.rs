//! Zero-polling background `menuSubscribe` subscriber & triage RPC dispatcher.
//!
//! Runs as tasks on the single `"maild-menu-rpc"` current-thread Tokio runtime (0 extra OS threads).
//! While connected, awaits ONLY socket frames (`reader.next_incoming()`) and UI commands
//! (`cmd_rx.recv()`) — zero timers, zero intervals, zero heartbeat pings, 0.00% idle CPU.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use maild_client::{
    connect_stream, Endpoint, ErrorKind, Incoming, MenuSnapshot, OpenIntent, RpcClient,
    ServerNotification,
};
use tokio::sync::mpsc;

use crate::state::{backoff_delay, normalize_folder};

/// JSON-RPC `-32601 METHOD_NOT_FOUND` returned by legacy pre-v0.6 daemons lacking `menuSubscribe`.
const JSON_RPC_METHOD_NOT_FOUND: i64 = -32601;

/// Upper bound for one non-blocking legacy `getLocalePreference` lookup.
const LEGACY_LOCALE_TIMEOUT: Duration = Duration::from_secs(2);

/// Ephemeral OTP string that never prints in `Debug` and scrubs its buffer on drop.
#[derive(Eq, PartialEq)]
pub(crate) struct SecretCode(String);

impl SecretCode {
    pub(crate) fn new(code: String) -> Self {
        Self(code)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretCode([REDACTED])")
    }
}

impl Drop for SecretCode {
    fn drop(&mut self) {
        // SAFETY: writing ASCII NUL (`0x00`) bytes keeps the `String` valid UTF-8.
        let bytes = unsafe { self.0.as_bytes_mut() };
        for byte in bytes {
            // SAFETY: `byte` is a valid, aligned mutable reference inside `self.0`.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
        self.0.clear();
    }
}

/// Commands sent from the main AppKit thread to the background subscriber task.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SubscriberCmd {
    /// macOS `NSWorkspaceDidWakeNotification`: interrupt backoff immediately or cleanly
    /// re-subscribe on wake so stale half-open sockets recover fast.
    Wake,
    MarkRead {
        account: String,
        folder: String,
        uid: String,
    },
    Archive {
        account: String,
        folder: String,
        uid: String,
        archive_folder: String,
    },
    CopyOtp {
        account: String,
        folder: String,
        uid: String,
    },
    OpenMessage {
        account: String,
        folder: String,
        uid: String,
    },
    OpenFrontend {
        frontend: Option<&'static str>,
        intent: OpenIntent,
    },
    SyncNow,
    Quit,
}

/// Updates pushed from the background subscriber task to the main AppKit thread.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum UiUpdate {
    Snapshot(MenuSnapshot),
    LocalePreference(Vec<String>),
    Disconnected,
    LegacyDaemon,
    OtpCode(SecretCode),
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum InflightAction {
    MarkRead,
    Archive,
    CopyOtp,
    OpenMessage,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct InflightKey {
    action: InflightAction,
    account: String,
    folder: String,
    uid: String,
}

struct InflightGuard {
    set: Arc<Mutex<HashSet<InflightKey>>>,
    key: InflightKey,
}

impl InflightGuard {
    fn acquire(set: &Arc<Mutex<HashSet<InflightKey>>>, key: InflightKey) -> Option<Self> {
        let mut guard = set.lock().unwrap_or_else(|e| e.into_inner());
        if guard.insert(key.clone()) {
            Some(Self {
                set: Arc::clone(set),
                key,
            })
        } else {
            None
        }
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        let mut guard = self.set.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.key);
    }
}

fn jitter_seed(attempt: u32) -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    nanos ^ (u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

#[derive(Default)]
struct CachedEndpointSlot {
    epoch: u64,
    endpoint: Option<Endpoint>,
}

/// Per-connection-epoch endpoint cache so triage clicks (`MarkRead` / `Archive` / `CopyOtp` /
/// `OpenMessage` / `OpenFrontend` / `SyncNow`) never re-read or re-parse `featherpost.toml`
/// while connected, while still refreshing cleanly on connection errors, wake, and reconnects.
struct EndpointCache<E> {
    provider: E,
    slot: Mutex<CachedEndpointSlot>,
}

impl<E> EndpointCache<E>
where
    E: Fn() -> Option<Endpoint>,
{
    fn new(provider: E) -> Self {
        Self {
            provider,
            slot: Mutex::new(CachedEndpointSlot::default()),
        }
    }

    /// Advance the connection epoch and perform one fresh endpoint discovery.
    fn refresh_for_new_epoch(&self) -> (u64, Option<Endpoint>) {
        let discovered = (self.provider)();
        let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        guard.epoch = guard.epoch.wrapping_add(1);
        guard.endpoint = discovered.clone();
        (guard.epoch, discovered)
    }

    /// Return the cached endpoint for the active epoch, discovering once only on a cold/invalidated slot.
    fn get_or_discover(&self) -> Option<(u64, Endpoint)> {
        {
            let guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref ep) = guard.endpoint {
                return Some((guard.epoch, ep.clone()));
            }
        }
        let discovered = (self.provider)();
        let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref ep) = guard.endpoint {
            return Some((guard.epoch, ep.clone()));
        }
        if let Some(ep) = discovered {
            guard.endpoint = Some(ep.clone());
            Some((guard.epoch, ep))
        } else {
            None
        }
    }

    /// Invalidate the cached endpoint only if it still belongs to `epoch`, preventing an old
    /// failing triage task from wiping a newer reconnected epoch.
    fn invalidate_if_epoch(&self, epoch: u64) {
        let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if guard.epoch == epoch {
            guard.endpoint = None;
        }
    }
}

/// Run the long-lived `menuSubscribe` subscriber loop until `SubscriberCmd::Quit` or channel close.
pub(crate) async fn run_subscriber<E, F>(
    endpoint_provider: E,
    mut cmd_rx: mpsc::UnboundedReceiver<SubscriberCmd>,
    on_update: F,
) where
    E: Fn() -> Option<Endpoint> + Send + Sync + 'static,
    F: Fn(UiUpdate) + Send + Sync + 'static,
{
    let endpoint_cache = Arc::new(EndpointCache::new(endpoint_provider));
    let on_update = Arc::new(on_update);
    let inflight: Arc<Mutex<HashSet<InflightKey>>> = Arc::new(Mutex::new(HashSet::new()));

    let mut attempt: u32 = 0;
    let mut online = false;

    loop {
        // 1. Discover endpoint once for this connection epoch and open a persistent `menuSubscribe` stream.
        let (epoch, endpoint) = endpoint_cache.refresh_for_new_epoch();
        let connect_outcome = match endpoint {
            Some(ref ep) => {
                connect_and_subscribe(ep, &mut cmd_rx, &endpoint_cache, &inflight, &on_update)
                    .await
            }
            None => ConnectOutcome::Failed,
        };

        let conn = match connect_outcome {
            ConnectOutcome::Quit => return,
            ConnectOutcome::Legacy => {
                on_update(UiUpdate::LegacyDaemon);
                // One non-blocking locale refresh so legacy v0.5 daemons keep explicit locale.
                if let Some((legacy_epoch, ep)) = endpoint_cache.get_or_discover() {
                    let on_update_clone = Arc::clone(&on_update);
                    let cache_clone = Arc::clone(&endpoint_cache);
                    tokio::spawn(async move {
                        match RpcClient::new(ep) {
                            Ok(client) => {
                                match tokio::time::timeout(
                                    LEGACY_LOCALE_TIMEOUT,
                                    client.locale_preference(),
                                )
                                .await
                                {
                                    Ok(Ok(res)) => {
                                        on_update_clone(UiUpdate::LocalePreference(res.effective));
                                    }
                                    Ok(Err(err)) if err.kind == ErrorKind::Connection => {
                                        cache_clone.invalidate_if_epoch(legacy_epoch);
                                    }
                                    _ => {}
                                }
                            }
                            Err(_) => cache_clone.invalidate_if_epoch(legacy_epoch),
                        }
                    });
                }
                // Legacy idle loop: ZERO reconnect attempts, ZERO timers; still serves static commands.
                while let Some(cmd) = cmd_rx.recv().await {
                    match cmd {
                        SubscriberCmd::Quit => return,
                        SubscriberCmd::Wake => {}
                        other => dispatch_action(other, &endpoint_cache, &inflight, &on_update),
                    }
                }
                return;
            }
            ConnectOutcome::Failed => {
                endpoint_cache.invalidate_if_epoch(epoch);
                if online {
                    online = false;
                    on_update(UiUpdate::Disconnected);
                }
                if !wait_backoff(
                    &mut attempt,
                    &mut cmd_rx,
                    &endpoint_cache,
                    &inflight,
                    &on_update,
                )
                .await
                {
                    return;
                }
                continue;
            }
            ConnectOutcome::Connected(conn, initial_snapshot) => {
                attempt = 0;
                online = true;
                on_update(UiUpdate::Snapshot(*initial_snapshot));
                conn
            }
        };

        // 2. Streaming loop: ZERO timers, ZERO intervals, ZERO sleep while connected!
        let (mut reader, _writer) = conn.into_split();
        let mut wake_resubscribe = false;

        loop {
            tokio::select! {
                incoming = reader.next_incoming() => {
                    match incoming {
                        Ok(Incoming::Notification(notification)) => {
                            match notification.into_server_notification() {
                                Ok(ServerNotification::MenuSnapshot(snapshot)) => {
                                    on_update(UiUpdate::Snapshot(snapshot));
                                }
                                Ok(ServerNotification::LocalePreference { effective }) => {
                                    on_update(UiUpdate::LocalePreference(effective));
                                }
                                Ok(_) | Err(_) => {}
                            }
                        }
                        Ok(_) => {}
                        Err(_) => {
                            endpoint_cache.invalidate_if_epoch(epoch);
                            if online {
                                online = false;
                                on_update(UiUpdate::Disconnected);
                            }
                            break;
                        }
                    }
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        None | Some(SubscriberCmd::Quit) => return,
                        Some(SubscriberCmd::Wake) => {
                            // Immediately re-subscribe on wake so half-open sockets recover fast.
                            // Keep `online = true` until the immediate reconnect succeeds or fails
                            // to avoid needlessly flashing the badge during healthy wakes.
                            endpoint_cache.invalidate_if_epoch(epoch);
                            wake_resubscribe = true;
                            attempt = 0;
                            break;
                        }
                        Some(action_cmd) => {
                            dispatch_action(action_cmd, &endpoint_cache, &inflight, &on_update);
                        }
                    }
                }
            }
        }

        if wake_resubscribe {
            continue;
        }

        if !wait_backoff(
            &mut attempt,
            &mut cmd_rx,
            &endpoint_cache,
            &inflight,
            &on_update,
        )
        .await
        {
            return;
        }
    }
}

enum ConnectOutcome {
    Connected(maild_client::StreamConnection, Box<MenuSnapshot>),
    Legacy,
    Failed,
    Quit,
}

async fn connect_and_subscribe<E, F>(
    endpoint: &Endpoint,
    cmd_rx: &mut mpsc::UnboundedReceiver<SubscriberCmd>,
    endpoint_cache: &Arc<EndpointCache<E>>,
    inflight: &Arc<Mutex<HashSet<InflightKey>>>,
    on_update: &Arc<F>,
) -> ConnectOutcome
where
    E: Fn() -> Option<Endpoint> + Send + Sync + 'static,
    F: Fn(UiUpdate) + Send + Sync + 'static,
{
    let subscribe_fut = async {
        let mut conn = connect_stream(endpoint).await?;
        let snapshot = conn.menu_subscribe().await?;
        Ok::<_, maild_client::ClientError>((conn, snapshot))
    };
    tokio::pin!(subscribe_fut);

    loop {
        tokio::select! {
            result = &mut subscribe_fut => {
                return match result {
                    Ok((conn, snapshot)) => ConnectOutcome::Connected(conn, Box::new(snapshot)),
                    Err(err) if err.rpc_code == Some(JSON_RPC_METHOD_NOT_FOUND) => {
                        ConnectOutcome::Legacy
                    }
                    Err(_) => ConnectOutcome::Failed,
                };
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    None | Some(SubscriberCmd::Quit) => return ConnectOutcome::Quit,
                    Some(SubscriberCmd::Wake) => {
                        // Already in the middle of connecting/subscribing.
                    }
                    Some(action_cmd) => {
                        dispatch_action(action_cmd, endpoint_cache, inflight, on_update);
                    }
                }
            }
        }
    }
}

/// Wait for the bounded exponential backoff delay; returns `false` if asked to quit.
/// `SubscriberCmd::Wake` interrupts the backoff sleep immediately and resets `attempt` to `0`.
async fn wait_backoff<E, F>(
    attempt: &mut u32,
    cmd_rx: &mut mpsc::UnboundedReceiver<SubscriberCmd>,
    endpoint_cache: &Arc<EndpointCache<E>>,
    inflight: &Arc<Mutex<HashSet<InflightKey>>>,
    on_update: &Arc<F>,
) -> bool
where
    E: Fn() -> Option<Endpoint> + Send + Sync + 'static,
    F: Fn(UiUpdate) + Send + Sync + 'static,
{
    let delay = backoff_delay(*attempt, jitter_seed(*attempt));
    *attempt = attempt.saturating_add(1);
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);

    loop {
        tokio::select! {
            _ = &mut sleep => return true,
            cmd = cmd_rx.recv() => {
                match cmd {
                    None | Some(SubscriberCmd::Quit) => return false,
                    Some(SubscriberCmd::Wake) => {
                        *attempt = 0;
                        return true;
                    }
                    Some(action_cmd) => {
                        dispatch_action(action_cmd, endpoint_cache, inflight, on_update);
                    }
                }
            }
        }
    }
}

/// Invalidate the cached endpoint on connection errors without replaying triage/OTP/sync actions.
fn invalidate_on_connection_error<E, T>(
    res: &Result<T, maild_client::ClientError>,
    cache: &EndpointCache<E>,
    epoch: u64,
) where
    E: Fn() -> Option<Endpoint>,
{
    if let Err(err) = res {
        if err.kind == ErrorKind::Connection {
            cache.invalidate_if_epoch(epoch);
        }
    }
}

fn dispatch_action<E, F>(
    cmd: SubscriberCmd,
    endpoint_cache: &Arc<EndpointCache<E>>,
    inflight: &Arc<Mutex<HashSet<InflightKey>>>,
    on_update: &Arc<F>,
) where
    E: Fn() -> Option<Endpoint> + Send + Sync + 'static,
    F: Fn(UiUpdate) + Send + Sync + 'static,
{
    let Some((epoch, endpoint)) = endpoint_cache.get_or_discover() else {
        maild_client::diag_log::emit_line("[maild-menu] local API endpoint unavailable");
        return;
    };

    match cmd {
        SubscriberCmd::Wake | SubscriberCmd::Quit => {}
        SubscriberCmd::MarkRead {
            account,
            folder,
            uid,
        } => {
            let folder = normalize_folder(&folder);
            let key = InflightKey {
                action: InflightAction::MarkRead,
                account: account.clone(),
                folder: folder.clone(),
                uid: uid.clone(),
            };
            let Some(guard) = InflightGuard::acquire(inflight, key) else {
                return;
            };
            let cache = Arc::clone(endpoint_cache);
            tokio::spawn(async move {
                let _guard = guard;
                let res = match RpcClient::new(endpoint) {
                    Ok(client) => client
                        .mark_messages(&account, &folder, &[uid], "seen", true)
                        .await
                        .map(|_| ()),
                    Err(err) => Err(err),
                };
                invalidate_on_connection_error(&res, &cache, epoch);
                if res.is_err() {
                    maild_client::diag_log::emit_line("[maild-menu] markMessages failed");
                }
            });
        }
        SubscriberCmd::Archive {
            account,
            folder,
            uid,
            archive_folder,
        } => {
            if archive_folder.is_empty() {
                return;
            }
            let folder = normalize_folder(&folder);
            let key = InflightKey {
                action: InflightAction::Archive,
                account: account.clone(),
                folder: folder.clone(),
                uid: uid.clone(),
            };
            let Some(guard) = InflightGuard::acquire(inflight, key) else {
                return;
            };
            let cache = Arc::clone(endpoint_cache);
            tokio::spawn(async move {
                let _guard = guard;
                let res = match RpcClient::new(endpoint) {
                    Ok(client) => client
                        .move_messages(&account, &folder, &[uid], &archive_folder)
                        .await
                        .map(|_| ()),
                    Err(err) => Err(err),
                };
                invalidate_on_connection_error(&res, &cache, epoch);
                if res.is_err() {
                    maild_client::diag_log::emit_line("[maild-menu] moveMessages failed");
                }
            });
        }
        SubscriberCmd::CopyOtp {
            account,
            folder,
            uid,
        } => {
            let folder = normalize_folder(&folder);
            let key = InflightKey {
                action: InflightAction::CopyOtp,
                account: account.clone(),
                folder: folder.clone(),
                uid: uid.clone(),
            };
            let Some(guard) = InflightGuard::acquire(inflight, key) else {
                return;
            };
            let on_update = Arc::clone(on_update);
            let cache = Arc::clone(endpoint_cache);
            tokio::spawn(async move {
                let _guard = guard;
                let res = match RpcClient::new(endpoint) {
                    Ok(client) => client.get_menu_otp_code(&account, &folder, &uid).await,
                    Err(err) => Err(err),
                };
                invalidate_on_connection_error(&res, &cache, epoch);
                match res {
                    Ok(otp) => {
                        if let Some(code) = otp.code.filter(|c| !c.is_empty()) {
                            on_update(UiUpdate::OtpCode(SecretCode::new(code)));
                        }
                    }
                    Err(_) => {
                        maild_client::diag_log::emit_line("[maild-menu] getMenuOtpCode failed");
                    }
                }
            });
        }
        SubscriberCmd::OpenMessage {
            account,
            folder,
            uid,
        } => {
            let folder = normalize_folder(&folder);
            let key = InflightKey {
                action: InflightAction::OpenMessage,
                account: account.clone(),
                folder: folder.clone(),
                uid: uid.clone(),
            };
            let Some(guard) = InflightGuard::acquire(inflight, key) else {
                return;
            };
            let cache = Arc::clone(endpoint_cache);
            tokio::spawn(async move {
                let _guard = guard;
                let intent = OpenIntent::Message {
                    account,
                    uid,
                    folder: Some(folder),
                };
                let res = match RpcClient::new(endpoint) {
                    Ok(client) => client.open_frontend_with(None, &intent).await.map(|_| ()),
                    Err(err) => Err(err),
                };
                invalidate_on_connection_error(&res, &cache, epoch);
                if res.is_err() {
                    maild_client::diag_log::emit_line("[maild-menu] openFrontend message failed");
                }
            });
        }
        SubscriberCmd::OpenFrontend { frontend, intent } => {
            let cache = Arc::clone(endpoint_cache);
            tokio::spawn(async move {
                let res = match RpcClient::new(endpoint) {
                    Ok(client) => client
                        .open_frontend_with(frontend, &intent)
                        .await
                        .map(|_| ()),
                    Err(err) => Err(err),
                };
                invalidate_on_connection_error(&res, &cache, epoch);
                if res.is_err() {
                    maild_client::diag_log::emit_line("[maild-menu] openFrontend failed");
                }
            });
        }
        SubscriberCmd::SyncNow => {
            let cache = Arc::clone(endpoint_cache);
            tokio::spawn(async move {
                let res = match RpcClient::new(endpoint) {
                    Ok(client) => client.sync_messages(None).await.map(|_| ()),
                    Err(err) => Err(err),
                };
                invalidate_on_connection_error(&res, &cache, epoch);
                if res.is_err() {
                    maild_client::diag_log::emit_line("[maild-menu] syncMessages failed");
                }
            });
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    use super::*;

    struct TempSocketDir(PathBuf);

    impl TempSocketDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            // Keep Unix socket path short so macOS CI's long `$TMPDIR` never overflows `SUN_LEN`.
            let base = if std::path::Path::new("/tmp").is_dir() {
                PathBuf::from("/tmp")
            } else {
                std::env::temp_dir()
            };
            let _ = label;
            let dir = base.join(format!("mm-{}-{seq}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            Self(dir)
        }

        fn socket_path(&self) -> PathBuf {
            self.0.join("api.sock")
        }
    }

    impl Drop for TempSocketDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn write_frame(writer: &mut tokio::net::unix::OwnedWriteHalf, value: &Value) {
        let mut line = serde_json::to_vec(value).unwrap();
        line.push(b'\n');
        writer.write_all(&line).await.unwrap();
        writer.flush().await.unwrap();
    }

    async fn read_request(reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>) -> Option<Value> {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.ok()?;
        if n == 0 {
            return None;
        }
        serde_json::from_str(&line).ok()
    }

    #[tokio::test]
    async fn subscriber_receives_snapshots_locale_and_executes_triage_actions() {
        let tmp = TempSocketDir::new("sub-live");
        let sock_path = tmp.socket_path();
        let listener = UnixListener::bind(&sock_path).unwrap();

        let (recorded_tx, mut recorded_rx) = mpsc::unbounded_channel::<(String, Value)>();
        let (push_tx, push_rx) = mpsc::unbounded_channel::<Value>();

        // Mock daemon Unix-socket server.
        let server = tokio::spawn(async move {
            let mut push_rx = Some(push_rx);
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let recorded_tx = recorded_tx.clone();
                let mut stream_push_rx = push_rx.take();
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    if let Some(req) = read_request(&mut reader).await {
                        let method = req["method"].as_str().unwrap_or("").to_string();
                        let id = req["id"].clone();
                        let params = req["params"].clone();
                        let _ = recorded_tx.send((method.clone(), params.clone()));

                        match method.as_str() {
                            "menuSubscribe" => {
                                write_frame(
                                    &mut write_half,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "unread_count": 2,
                                            "show_sensitive": true,
                                            "effective_locales": ["zh-Hans"],
                                            "recent_otp": null,
                                            "messages": [],
                                            "rev": 1
                                        }
                                    }),
                                )
                                .await;
                                if let Some(mut rx) = stream_push_rx.take() {
                                    while let Some(notif) = rx.recv().await {
                                        write_frame(&mut write_half, &notif).await;
                                    }
                                }
                            }
                            "getMenuOtpCode" => {
                                write_frame(
                                    &mut write_half,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "code": "849201", "expires_at": 1_900_000_000 }
                                    }),
                                )
                                .await;
                            }
                            "markMessages" | "moveMessages" => {
                                write_frame(
                                    &mut write_half,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "ok": true, "queued": 1, "mode": "flag" }
                                    }),
                                )
                                .await;
                            }
                            "openFrontend" => {
                                write_frame(
                                    &mut write_half,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "queued": true, "activation_requested": true }
                                    }),
                                )
                                .await;
                            }
                            _ => {}
                        }
                    }
                });
            }
        });

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (update_tx, mut update_rx) = mpsc::unbounded_channel();
        let ep_path = sock_path.clone();

        let sub_task = tokio::spawn(run_subscriber(
            move || Some(Endpoint::Unix { path: ep_path.clone() }),
            cmd_rx,
            move |update| {
                let _ = update_tx.send(update);
            },
        ));

        // 1. Initial snapshot from `menuSubscribe`.
        let first = tokio::time::timeout(Duration::from_secs(3), update_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let UiUpdate::Snapshot(snap1) = first else {
            panic!("expected initial snapshot, got {first:?}");
        };
        assert_eq!(snap1.unread_count, 2);
        assert_eq!(snap1.rev, 1);

        // 2. Pushed `menu/snapshot` update.
        push_tx
            .send(json!({
                "jsonrpc": "2.0",
                "method": "menu/snapshot",
                "params": {
                    "unread_count": 1,
                    "show_sensitive": true,
                    "effective_locales": ["zh-Hans"],
                    "recent_otp": null,
                    "messages": [],
                    "rev": 2
                }
            }))
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(3), update_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let UiUpdate::Snapshot(snap2) = second else {
            panic!("expected pushed snapshot, got {second:?}");
        };
        assert_eq!(snap2.unread_count, 1);
        assert_eq!(snap2.rev, 2);

        // 3. Pushed `preferences/locale` notification.
        push_tx
            .send(json!({
                "jsonrpc": "2.0",
                "method": "preferences/locale",
                "params": { "effective": ["en-US"] }
            }))
            .unwrap();
        let third = tokio::time::timeout(Duration::from_secs(3), update_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(third, UiUpdate::LocalePreference(vec!["en-US".into()]));

        // 4. On-demand `getMenuOtpCode` returns SecretCode.
        cmd_tx
            .send(SubscriberCmd::CopyOtp {
                account: "work".into(),
                folder: "".into(),
                uid: "42".into(),
            })
            .unwrap();
        let fourth = tokio::time::timeout(Duration::from_secs(3), update_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let UiUpdate::OtpCode(code) = fourth else {
            panic!("expected OtpCode, got {fourth:?}");
        };
        assert_eq!(code.as_str(), "849201");
        assert_eq!(format!("{code:?}"), "SecretCode([REDACTED])");

        // 5. Triage actions: MarkRead, Archive, OpenMessage (empty folder normalizes to "INBOX").
        cmd_tx
            .send(SubscriberCmd::MarkRead {
                account: "work".into(),
                folder: "INBOX".into(),
                uid: "42".into(),
            })
            .unwrap();
        cmd_tx
            .send(SubscriberCmd::Archive {
                account: "work".into(),
                folder: "INBOX".into(),
                uid: "43".into(),
                archive_folder: "Archive".into(),
            })
            .unwrap();
        cmd_tx
            .send(SubscriberCmd::OpenMessage {
                account: "work".into(),
                folder: "".into(),
                uid: "44".into(),
            })
            .unwrap();

        let mut seen_methods = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while seen_methods.len() < 5 && Instant::now() < deadline {
            if let Ok(Some((method, params))) =
                tokio::time::timeout(Duration::from_millis(500), recorded_rx.recv()).await
            {
                if method == "getMenuOtpCode" {
                    assert_eq!(params["folder"], "INBOX");
                } else if method == "markMessages" {
                    assert_eq!(params["flag"], "seen");
                    assert_eq!(params["value"], true);
                } else if method == "moveMessages" {
                    assert_eq!(params["target"], "Archive");
                } else if method == "openFrontend" {
                    assert_eq!(params["intent"]["route"], "message");
                    assert_eq!(params["intent"]["folder"], "INBOX");
                }
                seen_methods.push(method);
            }
        }
        assert!(seen_methods.contains(&"menuSubscribe".to_string()));
        assert!(seen_methods.contains(&"getMenuOtpCode".to_string()));
        assert!(seen_methods.contains(&"markMessages".to_string()));
        assert!(seen_methods.contains(&"moveMessages".to_string()));
        assert!(seen_methods.contains(&"openFrontend".to_string()));

        cmd_tx.send(SubscriberCmd::Quit).unwrap();
        tokio::time::timeout(Duration::from_secs(2), sub_task)
            .await
            .unwrap()
            .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn disconnect_enters_backoff_and_wake_reconnects_immediately() {
        let tmp = TempSocketDir::new("sub-wake");
        let sock_path = tmp.socket_path();
        let listener = UnixListener::bind(&sock_path).unwrap();
        let subscribe_count = Arc::new(AtomicUsize::new(0));
        let count_for_server = Arc::clone(&subscribe_count);

        let (drop_first_tx, mut drop_first_rx) = mpsc::unbounded_channel::<()>();

        // Connection 1: accept and succeed, then drop on signal.
        // Connections 2..=4: close immediately to drive backoff up to >= 2s.
        // Connection 5: succeed again (triggered immediately by Wake!).
        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let n = count_for_server.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    if let Some(req) = read_request(&mut reader).await {
                        write_frame(
                            &mut write_half,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": req["id"],
                                "result": {
                                    "unread_count": 4,
                                    "show_sensitive": true,
                                    "effective_locales": ["en"],
                                    "recent_otp": null,
                                    "messages": [],
                                    "rev": 1
                                }
                            }),
                        )
                        .await;
                        let _ = drop_first_rx.recv().await;
                    }
                    drop(write_half);
                    drop(reader);
                } else if n <= 4 {
                    // Immediate EOF causes backoff attempt to escalate: 250ms, 500ms, 1s -> next is 2s!
                    drop(stream);
                } else {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    if let Some(req) = read_request(&mut reader).await {
                        write_frame(
                            &mut write_half,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": req["id"],
                                "result": {
                                    "unread_count": 7,
                                    "show_sensitive": true,
                                    "effective_locales": ["en"],
                                    "recent_otp": null,
                                    "messages": [],
                                    "rev": 2
                                }
                            }),
                        )
                        .await;
                        // Hold open until quit.
                        let _ = read_request(&mut reader).await;
                    }
                }
            }
        });

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (update_tx, mut update_rx) = mpsc::unbounded_channel();
        let ep_path = sock_path.clone();

        let sub_task = tokio::spawn(run_subscriber(
            move || Some(Endpoint::Unix { path: ep_path.clone() }),
            cmd_rx,
            move |update| {
                let _ = update_tx.send(update);
            },
        ));

        // 1. Connected with rev=1.
        let first = tokio::time::timeout(Duration::from_secs(3), update_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(first, UiUpdate::Snapshot(s) if s.unread_count == 4));

        // 2. Drop stream -> must emit Disconnected immediately.
        drop_first_tx.send(()).unwrap();
        let second = tokio::time::timeout(Duration::from_secs(2), update_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second, UiUpdate::Disconnected);

        // 3. Wait until 4 attempts have happened (250ms + 500ms + 1s ≈ 1.75s; now sleeping in ~2s backoff).
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while subscribe_count.load(Ordering::SeqCst) < 4 && Instant::now() < wait_deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(subscribe_count.load(Ordering::SeqCst), 4);
        // Tiny settle so subscriber enters the 2s sleep.
        tokio::time::sleep(Duration::from_millis(40)).await;

        // 4. Send Wake -> must interrupt 2s backoff and reconnect well under 500ms!
        let wake_start = Instant::now();
        cmd_tx.send(SubscriberCmd::Wake).unwrap();
        let third = tokio::time::timeout(Duration::from_millis(600), update_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(third, UiUpdate::Snapshot(s) if s.unread_count == 7));
        assert!(
            wake_start.elapsed() < Duration::from_millis(600),
            "Wake did not interrupt backoff promptly: {:?}",
            wake_start.elapsed()
        );

        cmd_tx.send(SubscriberCmd::Quit).unwrap();
        tokio::time::timeout(Duration::from_secs(2), sub_task)
            .await
            .unwrap()
            .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn legacy_daemon_method_not_found_stops_reconnecting() {
        let tmp = TempSocketDir::new("sub-legacy");
        let sock_path = tmp.socket_path();
        let listener = UnixListener::bind(&sock_path).unwrap();
        let subscribe_calls = Arc::new(AtomicUsize::new(0));
        let calls_for_server = Arc::clone(&subscribe_calls);

        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let calls = Arc::clone(&calls_for_server);
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    if let Some(req) = read_request(&mut reader).await {
                        let method = req["method"].as_str().unwrap_or("");
                        match method {
                            "menuSubscribe" => {
                                calls.fetch_add(1, Ordering::SeqCst);
                                write_frame(
                                    &mut write_half,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": req["id"],
                                        "error": {
                                            "code": -32601,
                                            "message": "method not found"
                                        }
                                    }),
                                )
                                .await;
                            }
                            "getLocalePreference" => {
                                write_frame(
                                    &mut write_half,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": req["id"],
                                        "result": {
                                            "preference": { "mode": "explicit", "languages": ["en"] },
                                            "effective": ["en"],
                                            "persisted": true
                                        }
                                    }),
                                )
                                .await;
                            }
                            _ => {}
                        }
                    }
                });
            }
        });

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (update_tx, mut update_rx) = mpsc::unbounded_channel();
        let ep_path = sock_path.clone();

        let sub_task = tokio::spawn(run_subscriber(
            move || Some(Endpoint::Unix { path: ep_path.clone() }),
            cmd_rx,
            move |update| {
                let _ = update_tx.send(update);
            },
        ));

        let first = tokio::time::timeout(Duration::from_secs(2), update_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first, UiUpdate::LegacyDaemon);

        // One non-blocking locale preference fetch arrives cleanly.
        let second = tokio::time::timeout(Duration::from_secs(2), update_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second, UiUpdate::LocalePreference(vec!["en".into()]));

        // Even after waiting past initial backoff (250ms) and sending Wake, NO further menuSubscribe!
        cmd_tx.send(SubscriberCmd::Wake).unwrap();
        tokio::time::sleep(Duration::from_millis(450)).await;
        assert_eq!(subscribe_calls.load(Ordering::SeqCst), 1);

        cmd_tx.send(SubscriberCmd::Quit).unwrap();
        tokio::time::timeout(Duration::from_secs(2), sub_task)
            .await
            .unwrap()
            .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn inflight_dedup_suppresses_concurrent_duplicate_triage_clicks() {
        let tmp = TempSocketDir::new("sub-dedup");
        let sock_path = tmp.socket_path();
        let listener = UnixListener::bind(&sock_path).unwrap();
        let mark_calls = Arc::new(AtomicUsize::new(0));
        let mark_calls_server = Arc::clone(&mark_calls);
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);

        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let mark_calls = Arc::clone(&mark_calls_server);
                let mut release_rx = release_rx.clone();
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    if let Some(req) = read_request(&mut reader).await {
                        match req["method"].as_str().unwrap_or("") {
                            "menuSubscribe" => {
                                write_frame(
                                    &mut write_half,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": req["id"],
                                        "result": {
                                            "unread_count": 1,
                                            "show_sensitive": true,
                                            "effective_locales": ["en"],
                                            "recent_otp": null,
                                            "messages": [],
                                            "rev": 1
                                        }
                                    }),
                                )
                                .await;
                                let _ = read_request(&mut reader).await;
                            }
                            "markMessages" => {
                                mark_calls.fetch_add(1, Ordering::SeqCst);
                                let _ = release_rx.wait_for(|released| *released).await;
                                write_frame(
                                    &mut write_half,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": req["id"],
                                        "result": { "ok": true, "queued": 1, "mode": "flag" }
                                    }),
                                )
                                .await;
                            }
                            _ => {}
                        }
                    }
                });
            }
        });

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (update_tx, mut update_rx) = mpsc::unbounded_channel();
        let ep_path = sock_path.clone();

        let sub_task = tokio::spawn(run_subscriber(
            move || Some(Endpoint::Unix { path: ep_path.clone() }),
            cmd_rx,
            move |update| {
                let _ = update_tx.send(update);
            },
        ));

        let _ = tokio::time::timeout(Duration::from_secs(2), update_rx.recv())
            .await
            .unwrap()
            .unwrap();

        // Fire two identical MarkRead commands back-to-back while the first is in-flight.
        for _ in 0..2 {
            cmd_tx
                .send(SubscriberCmd::MarkRead {
                    account: "work".into(),
                    folder: "INBOX".into(),
                    uid: "99".into(),
                })
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(mark_calls.load(Ordering::SeqCst), 1);

        // Release the first call; guard drops so a later retry is permitted.
        let _ = release_tx.send(true);
        tokio::time::sleep(Duration::from_millis(80)).await;

        cmd_tx
            .send(SubscriberCmd::MarkRead {
                account: "work".into(),
                folder: "INBOX".into(),
                uid: "99".into(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while mark_calls.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(mark_calls.load(Ordering::SeqCst), 2);

        cmd_tx.send(SubscriberCmd::Quit).unwrap();
        tokio::time::timeout(Duration::from_secs(2), sub_task)
            .await
            .unwrap()
            .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn endpoint_cache_reuses_per_epoch_and_invalidates_on_error_without_replaying() {
        let tmp = TempSocketDir::new("sub-ep-cache");
        let sock_path = tmp.socket_path();
        let listener = UnixListener::bind(&sock_path).unwrap();
        let discover_calls = Arc::new(AtomicUsize::new(0));
        let mark_calls = Arc::new(AtomicUsize::new(0));
        let sync_calls = Arc::new(AtomicUsize::new(0));
        let fail_next_mark = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let mark_calls_server = Arc::clone(&mark_calls);
        let sync_calls_server = Arc::clone(&sync_calls);
        let fail_next_mark_server = Arc::clone(&fail_next_mark);

        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let mark_calls = Arc::clone(&mark_calls_server);
                let sync_calls = Arc::clone(&sync_calls_server);
                let fail_mark = Arc::clone(&fail_next_mark_server);
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    if let Some(req) = read_request(&mut reader).await {
                        match req["method"].as_str().unwrap_or("") {
                            "menuSubscribe" => {
                                write_frame(
                                    &mut write_half,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": req["id"],
                                        "result": {
                                            "unread_count": 1,
                                            "show_sensitive": true,
                                            "effective_locales": ["en"],
                                            "recent_otp": null,
                                            "messages": [],
                                            "rev": 1
                                        }
                                    }),
                                )
                                .await;
                                let _ = read_request(&mut reader).await;
                            }
                            "markMessages" => {
                                mark_calls.fetch_add(1, Ordering::SeqCst);
                                if fail_mark.swap(false, Ordering::SeqCst) {
                                    // Drop connection immediately to trigger ClientError::Connection.
                                    return;
                                }
                                write_frame(
                                    &mut write_half,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": req["id"],
                                        "result": { "ok": true, "queued": 1, "mode": "flag" }
                                    }),
                                )
                                .await;
                            }
                            "syncMessages" => {
                                sync_calls.fetch_add(1, Ordering::SeqCst);
                                write_frame(
                                    &mut write_half,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": req["id"],
                                        "result": { "ok": true }
                                    }),
                                )
                                .await;
                            }
                            _ => {}
                        }
                    }
                });
            }
        });

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (update_tx, mut update_rx) = mpsc::unbounded_channel();
        let ep_path = sock_path.clone();
        let discover_for_provider = Arc::clone(&discover_calls);

        let sub_task = tokio::spawn(run_subscriber(
            move || {
                discover_for_provider.fetch_add(1, Ordering::SeqCst);
                Some(Endpoint::Unix {
                    path: ep_path.clone(),
                })
            },
            cmd_rx,
            move |update| {
                let _ = update_tx.send(update);
            },
        ));

        let _ = tokio::time::timeout(Duration::from_secs(2), update_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(discover_calls.load(Ordering::SeqCst), 1);

        // Multiple triage actions in the same connection epoch MUST reuse the cached Endpoint
        // without re-discovering `featherpost.toml`.
        cmd_tx
            .send(SubscriberCmd::MarkRead {
                account: "work".into(),
                folder: "INBOX".into(),
                uid: "10".into(),
            })
            .unwrap();
        cmd_tx.send(SubscriberCmd::SyncNow).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while (mark_calls.load(Ordering::SeqCst) < 1 || sync_calls.load(Ordering::SeqCst) < 1)
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(mark_calls.load(Ordering::SeqCst), 1);
        assert_eq!(sync_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            discover_calls.load(Ordering::SeqCst),
            1,
            "triage clicks in the same epoch must not re-discover endpoint"
        );

        // Force a connection error on a triage click: must invalidate cache WITHOUT blindly replaying!
        fail_next_mark.store(true, Ordering::SeqCst);
        cmd_tx
            .send(SubscriberCmd::MarkRead {
                account: "work".into(),
                folder: "INBOX".into(),
                uid: "11".into(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while mark_calls.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            mark_calls.load(Ordering::SeqCst),
            2,
            "failed triage click must NOT be replayed automatically"
        );

        // Next user-initiated action sees invalidated cache and re-discovers endpoint once.
        cmd_tx.send(SubscriberCmd::SyncNow).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while sync_calls.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(
            discover_calls.load(Ordering::SeqCst),
            2,
            "connection error must invalidate cache so next action re-discovers once"
        );

        // Wake forces a new connection epoch -> fresh endpoint discovery.
        cmd_tx.send(SubscriberCmd::Wake).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), update_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(discover_calls.load(Ordering::SeqCst), 3);

        cmd_tx.send(SubscriberCmd::Quit).unwrap();
        tokio::time::timeout(Duration::from_secs(2), sub_task)
            .await
            .unwrap()
            .unwrap();
        server.abort();
    }
}
