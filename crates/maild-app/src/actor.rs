use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use maild_client::{
    BootstrapSessionResult, BootstrapSessionStatus, ClientError, ErrorKind, IncomingRaw,
    JsonRpcError, Notification, RpcClient, ServerNotification, StreamConnection, StreamWriter,
};
use serde_json::{json, value::RawValue, Value};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::{
    AccountsResult, ActorOptions, AppEvent, ConnectionPhase, IdentityFailure,
    MessageSummariesResult, MessageSummary, StatusResult, ViewState,
};

/// 启动期快速建连窗口：仅在首次 `connect_stream()` 尚未成功前的 2s 内生效，
/// 使用 5ms → 8ms 有界轮询避免错过 Agent 监听后直接跌入 `ReconnectPolicy` 250ms 退避格。
const BOOT_CONNECT_WINDOW: Duration = Duration::from_secs(2);
const BOOT_CONNECT_INITIAL_DELAY: Duration = Duration::from_millis(5);
const BOOT_CONNECT_STEP_DELAY: Duration = Duration::from_millis(8);

/// 跨进程统一冷启动 `launch_id` 追踪钩子（`FEATHERPOST_TRACE_FILE` 未设置时零开销）。
mod launch_trace {
    use std::fs::OpenOptions;
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::sync::OnceLock;

    const TRACE_FILE_ENV: &str = "FEATHERPOST_TRACE_FILE";
    const LAUNCH_ID_ENV: &str = "FEATHERPOST_LAUNCH_ID";

    struct TraceSink {
        path: PathBuf,
        launch_id: String,
    }

    static SINK: OnceLock<Option<TraceSink>> = OnceLock::new();

    fn sink() -> Option<&'static TraceSink> {
        SINK.get_or_init(|| {
            let path = std::env::var_os(TRACE_FILE_ENV).filter(|v| !v.is_empty())?;
            let launch_id = std::env::var(LAUNCH_ID_ENV)
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| format!("pid-{}", std::process::id()));
            Some(TraceSink {
                path: PathBuf::from(path),
                launch_id,
            })
        })
        .as_ref()
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn mono_ns() -> u64 {
        #[repr(C)]
        struct Timespec {
            tv_sec: std::ffi::c_long,
            tv_nsec: std::ffi::c_long,
        }
        #[cfg(target_os = "macos")]
        const CLOCK_ID: std::ffi::c_int = 8; // CLOCK_UPTIME_RAW
        #[cfg(target_os = "linux")]
        const CLOCK_ID: std::ffi::c_int = 1; // CLOCK_MONOTONIC
        extern "C" {
            fn clock_gettime(clk_id: std::ffi::c_int, tp: *mut Timespec) -> std::ffi::c_int;
        }
        let mut ts = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: valid mutable pointer to `Timespec`.
        let rc = unsafe { clock_gettime(CLOCK_ID, &mut ts) };
        if rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
            return (ts.tv_sec as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(ts.tv_nsec as u64);
        }
        0
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn mono_ns() -> u64 {
        static START: OnceLock<std::time::Instant> = OnceLock::new();
        let start = START.get_or_init(std::time::Instant::now);
        u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    #[inline]
    pub(super) fn emit(stage: &str) {
        let Some(sink) = sink() else {
            return;
        };
        if let Ok(mut line) = serde_json::to_string(&serde_json::json!({
            "launch_id": sink.launch_id,
            "proc": "app",
            "stage": stage,
            "mono_ns": mono_ns(),
        })) {
            line.push('\n');
            if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&sink.path) {
                let _ = file.write_all(line.as_bytes());
            }
        }
    }
}

const MAX_BUFFERED_NOTIFICATIONS: usize = 256;
const MAX_BUFFERED_NOTIFICATION_BYTES: usize = 2 * 1024 * 1024;
const MAX_NOTIFICATION_TEXT_BYTES: usize = 8 * 1024;
const MAX_NOTIFICATION_BODY_BYTES: usize = 64 * 1024;
const MAX_ACCOUNTS: usize = 256;
const MAX_PENDING_REQUESTS: usize = 64;
const MAX_REFRESH_WAITERS: usize = 64;
const MAX_IMMEDIATE_REFRESHES: usize = 1;
/// ADR-0048：daemon 规范化后最多 8 项、每项不超过 35 字节；这里留余量，只防失控的对端。
const MAX_LOCALE_TAGS: usize = 32;
const MAX_LOCALE_TAG_BYTES: usize = 64;
/// 快照一次发出的请求数：status、listAccounts、listMessageSummaries、getLocalePreference。
const SNAPSHOT_REQUESTS: usize = 4;

#[cfg(test)]
static TEST_DEADLINE_WAKEUPS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

type RefreshWaiter = oneshot::Sender<Result<(), ClientError>>;

pub(crate) enum Command {
    Request {
        method: String,
        params: Value,
        deadline: Instant,
        reply: oneshot::Sender<Result<Value, ClientError>>,
    },
    RequestRaw {
        method: String,
        params: Value,
        deadline: Instant,
        reply: oneshot::Sender<Result<Box<RawValue>, ClientError>>,
    },
    Refresh {
        deadline: Instant,
        reply: RefreshWaiter,
    },
}

struct Actor {
    client: Arc<RpcClient>,
    options: ActorOptions,
    commands: mpsc::Receiver<Command>,
    state_tx: watch::Sender<ViewState>,
    events: broadcast::Sender<AppEvent>,
    shutdown: watch::Receiver<bool>,
    state: ViewState,
}

enum LoopControl {
    Continue,
    Stop,
}

enum SessionExit {
    Disconnected {
        error: ClientError,
        synchronized: bool,
    },
    Stop,
}

enum IdentityBindOutcome {
    /// 现代 daemon：单连接首帧 `bootstrapSession` 零令牌/零 fsync 完成降权并返回最小启动元数据。
    Bootstrapped {
        result: Box<BootstrapSessionResult>,
        early_notifications: Vec<Notification>,
    },
    /// 老 daemon（仅明确顶层 `-32601`）：在全新连接上完成旧三步握手。
    Legacy { principal: String },
}

enum InitialBootstrap {
    Bootstrapped {
        result: Box<BootstrapSessionResult>,
        early_notifications: Vec<Notification>,
    },
}

enum PendingKind {
    User(oneshot::Sender<Result<Value, ClientError>>),
    UserRaw(oneshot::Sender<Result<Box<RawValue>, ClientError>>),
    Snapshot(SnapshotPart),
}

struct PendingRequest {
    deadline: Instant,
    kind: PendingKind,
}

#[derive(Clone, Copy)]
enum SnapshotPart {
    Status,
    Accounts,
    Messages,
    Locale,
}

struct SnapshotTracker {
    include_messages: bool,
    status: Option<Result<Value, ClientError>>,
    accounts: Option<Result<Value, ClientError>>,
    messages: Option<Result<Value, ClientError>>,
    locale: Option<Result<Value, ClientError>>,
    /// 快照进行中收到了 `preferences/locale`：推送比快照里的 `getLocalePreference` 应答更新，
    /// 收尾时不再用应答覆盖它。
    locale_pushed: bool,
    buffered: VecDeque<ServerNotification>,
    buffered_bytes: usize,
    overflowed: bool,
    waiters: Vec<RefreshWaiter>,
}

struct SnapshotOutcome {
    follow_up: bool,
    waiters: Vec<RefreshWaiter>,
}

impl SnapshotTracker {
    #[cfg(test)]
    fn new() -> Self {
        Self::with_messages(true)
    }

    fn with_messages(include_messages: bool) -> Self {
        Self {
            include_messages,
            status: None,
            accounts: None,
            messages: None,
            locale: None,
            locale_pushed: false,
            buffered: VecDeque::new(),
            buffered_bytes: 0,
            overflowed: false,
            waiters: Vec::new(),
        }
    }

    fn record(&mut self, part: SnapshotPart, result: Result<Value, ClientError>) {
        match part {
            SnapshotPart::Status => self.status = Some(result),
            SnapshotPart::Accounts => self.accounts = Some(result),
            SnapshotPart::Messages => self.messages = Some(result),
            SnapshotPart::Locale => self.locale = Some(result),
        }
    }

    fn is_complete(&self) -> bool {
        self.status.is_some()
            && self.accounts.is_some()
            && (!self.include_messages || self.messages.is_some())
            && self.locale.is_some()
    }

    fn buffer(&mut self, notification: ServerNotification) {
        if matches!(notification, ServerNotification::Unknown(_)) {
            return;
        }
        let bytes = notification_bytes(&notification);
        while self.buffered.len() == MAX_BUFFERED_NOTIFICATIONS
            || self.buffered_bytes.saturating_add(bytes) > MAX_BUFFERED_NOTIFICATION_BYTES
        {
            let Some(dropped) = self.buffered.pop_front() else {
                break;
            };
            self.buffered_bytes = self
                .buffered_bytes
                .saturating_sub(notification_bytes(&dropped));
            self.overflowed = true;
        }
        if bytes > MAX_BUFFERED_NOTIFICATION_BYTES {
            self.overflowed = true;
            return;
        }
        self.buffered_bytes = self.buffered_bytes.saturating_add(bytes);
        self.buffered.push_back(notification);
    }
}

pub(crate) async fn run(
    client: RpcClient,
    options: ActorOptions,
    commands: mpsc::Receiver<Command>,
    state_tx: watch::Sender<ViewState>,
    events: broadcast::Sender<AppEvent>,
    shutdown: watch::Receiver<bool>,
) {
    let state = state_tx.borrow().clone();
    let mut actor = Actor {
        client: Arc::new(client),
        options,
        commands,
        state_tx,
        events,
        shutdown,
        state,
    };
    if actor.client.endpoint().supports_notifications() {
        actor.run_ipc().await;
    } else {
        actor.run_http().await;
    }
    actor.stop();
}

impl Actor {
    fn publish(&mut self) {
        self.state.revision = self.state.revision.saturating_add(1);
        self.state_tx.send_replace(self.state.clone());
    }

    fn set_phase(&mut self, phase: ConnectionPhase) {
        self.state.phase = phase;
        self.publish();
    }

    fn set_error(&mut self, error: &ClientError) {
        self.state.last_error = Some(error.to_string());
    }

    fn stop(&mut self) {
        if self.state.phase != ConnectionPhase::Stopped {
            self.state.phase = ConnectionPhase::Stopped;
            self.publish();
        }
    }

    fn shutdown_requested(&self) -> bool {
        *self.shutdown.borrow()
    }

    async fn run_ipc(&mut self) {
        let mut attempt = 0_u32;
        let mut reconnect_attempt = 0_u32;
        let mut boot_deadline = Some(Instant::now() + BOOT_CONNECT_WINDOW);
        loop {
            self.set_phase(ConnectionPhase::Connecting { attempt });
            let client = self.client.clone();
            let connection = client.connect_stream();
            tokio::pin!(connection);
            let mut shutdown = self.shutdown.clone();
            let connection = loop {
                tokio::select! {
                    biased;
                    _ = wait_for_shutdown(&mut shutdown) => break None,
                    result = &mut connection => break Some(result),
                    command = self.commands.recv() => {
                        match self.handle_offline_command(command, "连接尚未建立").await {
                            LoopControl::Continue => {}
                            LoopControl::Stop => break None,
                        }
                    }
                }
            };
            let Some(connection) = connection else {
                return;
            };
            let connection = match connection {
                Ok(connection) => {
                    // 一旦成功建立首次连接即关闭启动期快连窗口，后续重连全部走 `ReconnectPolicy`。
                    let first_connect = boot_deadline.take().is_some();
                    if first_connect {
                        launch_trace::emit("app_connect");
                    }
                    connection
                }
                Err(error) => {
                    self.set_error(&error);
                    attempt = attempt.saturating_add(1);
                    let delay = if let Some(deadline) = boot_deadline {
                        let now = Instant::now();
                        if now < deadline {
                            let step = if attempt == 1 {
                                BOOT_CONNECT_INITIAL_DELAY
                            } else {
                                BOOT_CONNECT_STEP_DELAY
                            };
                            step.min(deadline.saturating_duration_since(now))
                        } else {
                            boot_deadline = None;
                            reconnect_attempt = reconnect_attempt.saturating_add(1);
                            self.options.reconnect.delay(reconnect_attempt)
                        }
                    } else {
                        reconnect_attempt = reconnect_attempt.saturating_add(1);
                        self.options.reconnect.delay(reconnect_attempt)
                    };
                    if matches!(self.wait_retry_delay(attempt, delay).await, LoopControl::Stop) {
                        return;
                    }
                    continue;
                }
            };

            // Phase 1c / ADR-0030 决策 6：身份绑定发生在同用户流式 IPC 建连后的首帧。
            // 优先在单条连接首帧走零令牌、零 fsync 的 `bootstrapSession`；仅当老 daemon 明确返回
            // 顶层 `-32601` 时关闭首条连接并在全新连接上回退旧三步握手。失败按连接失败退避，
            // 原因单独落 `identity_failure` / `identity_failure_code`。
            let mut initial_bootstrap = None;
            let mut connection = connection;
            if let Some(identity) = self.options.identity.clone() {
                let mut shutdown = self.shutdown.clone();
                let timeout = self.options.request_timeout;
                let bound = await_or_shutdown(
                    &mut shutdown,
                    tokio::time::timeout(
                        timeout,
                        bootstrap_or_bind_identity(&client, connection, &identity, timeout),
                    ),
                )
                .await;
                let Some(bound) = bound else {
                    return;
                };
                let bound = bound
                    .map_err(|_| {
                        (
                            IdentityFailure::Unavailable,
                            ClientError::connection("前端身份绑定超时"),
                        )
                    })
                    .and_then(|result| result);
                match bound {
                    Ok((
                        bound_connection,
                        IdentityBindOutcome::Bootstrapped {
                            result,
                            early_notifications,
                        },
                    )) => {
                        connection = bound_connection;
                        self.state.principal = Some(result.principal.clone());
                        self.state.identity_failure = None;
                        self.state.identity_failure_code = None;
                        initial_bootstrap = Some(InitialBootstrap::Bootstrapped {
                            result,
                            early_notifications,
                        });
                    }
                    Ok((bound_connection, IdentityBindOutcome::Legacy { principal })) => {
                        connection = bound_connection;
                        self.state.principal = Some(principal);
                        self.state.identity_failure = None;
                        self.state.identity_failure_code = None;
                        self.publish();
                    }
                    Err((code, error)) => {
                        self.state.principal = None;
                        self.state.identity_failure = Some(error.message.clone());
                        self.state.identity_failure_code = Some(code);
                        self.set_error(&error);
                        attempt = attempt.saturating_add(1);
                        reconnect_attempt = reconnect_attempt.saturating_add(1);
                        let delay = self.options.reconnect.delay(reconnect_attempt);
                        if matches!(self.wait_retry_delay(attempt, delay).await, LoopControl::Stop) {
                            return;
                        }
                        continue;
                    }
                }
            }

            match self.run_ipc_session_with_bootstrap(connection, initial_bootstrap).await {
                SessionExit::Stop => return,
                SessionExit::Disconnected {
                    error,
                    synchronized,
                } => {
                    // 主体随连接消亡：下一条连接要重新 bootstrap 才有。
                    self.state.principal = None;
                    self.set_error(&error);
                    if synchronized {
                        attempt = 0;
                        reconnect_attempt = 0;
                    }
                    attempt = attempt.saturating_add(1);
                    reconnect_attempt = reconnect_attempt.saturating_add(1);
                    let delay = self.options.reconnect.delay(reconnect_attempt);
                    if matches!(self.wait_retry_delay(attempt, delay).await, LoopControl::Stop) {
                        return;
                    }
                }
            }
        }
    }

    #[cfg(test)]
    async fn run_ipc_session(&mut self, connection: StreamConnection) -> SessionExit {
        self.run_ipc_session_with_bootstrap(connection, None).await
    }

    async fn run_ipc_session_with_bootstrap(
        &mut self,
        connection: StreamConnection,
        initial_bootstrap: Option<InitialBootstrap>,
    ) -> SessionExit {
        let (mut reader, mut writer) = connection.into_split();
        let mut pending = BTreeMap::new();
        let mut snapshot = None;
        let mut synchronized = false;
        let mut immediate_refreshes = 0_usize;
        match initial_bootstrap {
            Some(InitialBootstrap::Bootstrapped {
                result,
                early_notifications,
            }) => {
                if !self.options.fetch_initial_messages || result.status.is_none() {
                    self.apply_bootstrap_session_online(*result);
                    synchronized = true;
                } else if let Err(error) = self
                    .start_bootstrap_messages_snapshot(
                        &mut writer,
                        &mut pending,
                        &mut snapshot,
                        *result,
                    )
                    .await
                {
                    if self.shutdown_requested() {
                        return SessionExit::Stop;
                    }
                    return SessionExit::Disconnected {
                        error,
                        synchronized,
                    };
                }
                for notification in early_notifications {
                    if let Err(error) = self.handle_incoming(
                        IncomingRaw::Notification(notification),
                        &mut pending,
                        &mut snapshot,
                        &mut synchronized,
                        immediate_refreshes < MAX_IMMEDIATE_REFRESHES,
                    ) {
                        fail_pending(&mut pending, &mut snapshot, &error);
                        return SessionExit::Disconnected {
                            error,
                            synchronized,
                        };
                    }
                }
            }
            None => {
                if let Err(error) = self
                    .start_snapshot(&mut writer, &mut pending, &mut snapshot, None, Vec::new())
                    .await
                {
                    if self.shutdown_requested() {
                        return SessionExit::Stop;
                    }
                    return SessionExit::Disconnected {
                        error,
                        synchronized,
                    };
                }
            }
        }
        // 仅在 `pending` 非空时动态挂接 `sleep_until(min_deadline)`，空闲期间彻底消除 10 Hz 定时唤醒（Phase 1'A）。
        loop {
            let mut shutdown = self.shutdown.clone();
            let next_deadline = pending.values().map(|request| request.deadline).min();
            let deadline_sleep = async {
                if let Some(deadline) = next_deadline {
                    tokio::time::sleep_until(deadline).await;
                }
            };
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown) => {
                    let error = ClientError::connection("连接 actor 正在关闭");
                    fail_pending(&mut pending, &mut snapshot, &error);
                    return SessionExit::Stop;
                }
                incoming = reader.next_incoming_raw_value() => {
                    let incoming = match incoming {
                        Ok(incoming) => incoming,
                        Err(error) => {
                            fail_pending(&mut pending, &mut snapshot, &error);
                            return SessionExit::Disconnected { error, synchronized };
                        }
                    };
                    let follow_up_waiters = match self.handle_incoming(
                        incoming,
                        &mut pending,
                        &mut snapshot,
                        &mut synchronized,
                        immediate_refreshes < MAX_IMMEDIATE_REFRESHES,
                    ) {
                        Ok(follow_up_waiters) => follow_up_waiters,
                        Err(error) => {
                            fail_pending(&mut pending, &mut snapshot, &error);
                            return SessionExit::Disconnected { error, synchronized };
                        }
                    };
                    if let Some(waiters) = follow_up_waiters {
                        immediate_refreshes = immediate_refreshes.saturating_add(1);
                        if let Err(error) = self.start_snapshot(
                            &mut writer,
                            &mut pending,
                            &mut snapshot,
                            None,
                            waiters,
                        ).await {
                            if self.shutdown_requested() {
                                fail_pending(&mut pending, &mut snapshot, &error);
                                return SessionExit::Stop;
                            }
                            fail_pending(&mut pending, &mut snapshot, &error);
                            return SessionExit::Disconnected { error, synchronized };
                        }
                    } else if snapshot.is_none() {
                        immediate_refreshes = 0;
                    }
                }
                command = self.commands.recv() => {
                    match command {
                        Some(Command::Request { method, params, deadline, reply }) => {
                            if reply.is_closed() || deadline <= Instant::now() {
                                let _ = reply.send(Err(ClientError::connection("JSON-RPC 请求超时")));
                                continue;
                            }
                            if pending.len() >= MAX_PENDING_REQUESTS {
                                let _ = reply.send(Err(ClientError::connection("pending 请求已达上限")));
                                continue;
                            }
                            let mut shutdown = self.shutdown.clone();
                            let send = await_or_shutdown(
                                &mut shutdown,
                                tokio::time::timeout_at(deadline, writer.send_request(&method, params)),
                            ).await;
                            let Some(send) = send else {
                                let error = ClientError::connection("连接 actor 正在关闭");
                                let _ = reply.send(Err(error.clone()));
                                fail_pending(&mut pending, &mut snapshot, &error);
                                return SessionExit::Stop;
                            };
                            let send = send
                                .map_err(|_| ClientError::connection("JSON-RPC 请求超时"))
                                .and_then(|result| result);
                            match send {
                                Ok(id) => {
                                    let Some(id) = id.as_u64() else {
                                        let error = ClientError::rpc("客户端生成了无效请求 id");
                                        let _ = reply.send(Err(error.clone()));
                                        fail_pending(&mut pending, &mut snapshot, &error);
                                        return SessionExit::Disconnected { error, synchronized };
                                    };
                                    pending.insert(id, PendingRequest {
                                        deadline,
                                        kind: PendingKind::User(reply),
                                    });
                                }
                                Err(error) if error.kind == ErrorKind::Rpc => {
                                    let _ = reply.send(Err(error));
                                }
                                Err(error) => {
                                    let _ = reply.send(Err(error.clone()));
                                    fail_pending(&mut pending, &mut snapshot, &error);
                                    return SessionExit::Disconnected { error, synchronized };
                                }
                            }
                        }
                        Some(Command::RequestRaw { method, params, deadline, reply }) => {
                            if reply.is_closed() || deadline <= Instant::now() {
                                let _ = reply.send(Err(ClientError::connection("JSON-RPC 请求超时")));
                                continue;
                            }
                            if pending.len() >= MAX_PENDING_REQUESTS {
                                let _ = reply.send(Err(ClientError::connection("pending 请求已达上限")));
                                continue;
                            }
                            let mut shutdown = self.shutdown.clone();
                            let send = await_or_shutdown(
                                &mut shutdown,
                                tokio::time::timeout_at(deadline, writer.send_request(&method, params)),
                            ).await;
                            let Some(send) = send else {
                                let error = ClientError::connection("连接 actor 正在关闭");
                                let _ = reply.send(Err(error.clone()));
                                fail_pending(&mut pending, &mut snapshot, &error);
                                return SessionExit::Stop;
                            };
                            let send = send
                                .map_err(|_| ClientError::connection("JSON-RPC 请求超时"))
                                .and_then(|result| result);
                            match send {
                                Ok(id) => {
                                    let Some(id) = id.as_u64() else {
                                        let error = ClientError::rpc("客户端生成了无效请求 id");
                                        let _ = reply.send(Err(error.clone()));
                                        fail_pending(&mut pending, &mut snapshot, &error);
                                        return SessionExit::Disconnected { error, synchronized };
                                    };
                                    pending.insert(id, PendingRequest {
                                        deadline,
                                        kind: PendingKind::UserRaw(reply),
                                    });
                                }
                                Err(error) if error.kind == ErrorKind::Rpc => {
                                    let _ = reply.send(Err(error));
                                }
                                Err(error) => {
                                    let _ = reply.send(Err(error.clone()));
                                    fail_pending(&mut pending, &mut snapshot, &error);
                                    return SessionExit::Disconnected { error, synchronized };
                                }
                            }
                        }
                        Some(Command::Refresh { deadline, reply }) => {
                            if reply.is_closed() || deadline <= Instant::now() {
                                let _ = reply.send(Err(ClientError::connection("刷新请求超时")));
                                continue;
                            }
                            immediate_refreshes = 0;
                            let result = self.start_snapshot(
                                &mut writer,
                                &mut pending,
                                &mut snapshot,
                                Some(deadline),
                                vec![reply],
                            ).await;
                            if let Err(error) = result {
                                if self.shutdown_requested() {
                                    fail_pending(&mut pending, &mut snapshot, &error);
                                    return SessionExit::Stop;
                                }
                                fail_pending(&mut pending, &mut snapshot, &error);
                                return SessionExit::Disconnected { error, synchronized };
                            }
                        }
                        None => {
                            let error = ClientError::connection("所有连接 handle 已释放");
                            fail_pending(&mut pending, &mut snapshot, &error);
                            return SessionExit::Stop;
                        }
                    }
                }
                _ = deadline_sleep, if next_deadline.is_some() => {
                    #[cfg(test)]
                    TEST_DEADLINE_WAKEUPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let now = Instant::now();
                    let timed_out = pending
                        .iter()
                        .filter_map(|(id, request)| (request.deadline <= now).then_some(*id))
                        .collect::<Vec<_>>();
                    for id in timed_out {
                        if let Some(request) = pending.remove(&id) {
                            let error = ClientError::connection("JSON-RPC 请求超时");
                            match request.kind {
                                PendingKind::User(reply) => { let _ = reply.send(Err(error)); }
                                PendingKind::UserRaw(reply) => { let _ = reply.send(Err(error)); }
                                PendingKind::Snapshot(part) => {
                                    if let Some(snapshot) = snapshot.as_mut() {
                                        snapshot.record(part, Err(error));
                                    }
                                }
                            }
                        }
                    }
                    if snapshot.as_ref().is_some_and(SnapshotTracker::is_complete) {
                        let outcome = match self.finish_snapshot(
                            &mut snapshot,
                            immediate_refreshes < MAX_IMMEDIATE_REFRESHES,
                            !synchronized,
                        ) {
                            Ok(outcome) => outcome,
                            Err(error) => {
                                fail_pending(&mut pending, &mut snapshot, &error);
                                return SessionExit::Disconnected { error, synchronized };
                            }
                        };
                        if outcome.follow_up {
                            immediate_refreshes = immediate_refreshes.saturating_add(1);
                            if let Err(error) = self.start_snapshot(
                                &mut writer,
                                &mut pending,
                                &mut snapshot,
                                None,
                                outcome.waiters,
                            ).await {
                                if self.shutdown_requested() {
                                    fail_pending(&mut pending, &mut snapshot, &error);
                                    return SessionExit::Stop;
                                }
                                fail_pending(&mut pending, &mut snapshot, &error);
                                return SessionExit::Disconnected { error, synchronized };
                            }
                        } else {
                            immediate_refreshes = 0;
                        }
                        synchronized = true;
                    }
                }
            }
        }
    }

    async fn start_snapshot(
        &mut self,
        writer: &mut StreamWriter,
        pending: &mut BTreeMap<u64, PendingRequest>,
        snapshot: &mut Option<SnapshotTracker>,
        deadline: Option<Instant>,
        mut waiters: Vec<RefreshWaiter>,
    ) -> Result<(), ClientError> {
        if let Some(snapshot) = snapshot.as_mut() {
            for waiter in waiters {
                if snapshot.waiters.len() >= MAX_REFRESH_WAITERS {
                    let _ = waiter.send(Err(ClientError::connection("等待中的刷新请求已达上限")));
                } else {
                    snapshot.waiters.push(waiter);
                }
            }
            return Ok(());
        }
        let deadline = deadline.unwrap_or_else(|| Instant::now() + self.options.request_timeout);
        if deadline <= Instant::now() {
            let error = ClientError::connection("刷新请求超时");
            if !waiters.is_empty() {
                fail_refresh_waiters(&mut waiters, &error);
                return Ok(());
            }
            return Err(error);
        }
        let include_messages = self.options.fetch_initial_messages;
        let required_slots = if include_messages {
            SNAPSHOT_REQUESTS
        } else {
            SNAPSHOT_REQUESTS - 1
        };
        if pending.len().saturating_add(required_slots) > MAX_PENDING_REQUESTS {
            let error = ClientError::connection("pending 请求不足以容纳刷新快照");
            if !waiters.is_empty() {
                fail_refresh_waiters(&mut waiters, &error);
                return Ok(());
            }
            return Err(error);
        }
        self.set_phase(ConnectionPhase::Synchronizing);
        let mut tracker = SnapshotTracker::with_messages(include_messages);
        tracker.waiters = waiters;
        *snapshot = Some(tracker);
        let mut requests = Vec::with_capacity(required_slots);
        // Phase 0：启动快照无需 `runtime` 磁盘/附件字节统计，传入 `include_runtime: false`
        // 跳过 340 ms 真冷盘 `attachments` 全表扫描（兼容旧 daemon 忽略多余字段）。
        requests.push((
            SnapshotPart::Status,
            "status",
            json!({ "include_runtime": false }),
        ));
        requests.push((SnapshotPart::Accounts, "listAccounts", json!({})));
        if include_messages {
            requests.push((
                SnapshotPart::Messages,
                "listMessageSummaries",
                json!({ "limit": self.options.initial_page_size, "offset": 0 }),
            ));
        }
        // ADR-0048：每次（重）连接与刷新都重读偏好——推送是尽力而为，`system` 模式下系统语言
        // 变化也只在重读时体现。
        requests.push((SnapshotPart::Locale, "getLocalePreference", json!({})));
        for (part, method, params) in requests {
            let mut shutdown = self.shutdown.clone();
            let id = await_or_shutdown(
                &mut shutdown,
                tokio::time::timeout_at(deadline, writer.send_request(method, params)),
            )
            .await
            .ok_or_else(|| ClientError::connection("连接 actor 正在关闭"))?
            .map_err(|_| ClientError::connection("快照请求超时"))??;
            let id = id
                .as_u64()
                .ok_or_else(|| ClientError::rpc("客户端生成了无效快照请求 id"))?;
            pending.insert(
                id,
                PendingRequest {
                    deadline,
                    kind: PendingKind::Snapshot(part),
                },
            );
        }
        Ok(())
    }

    /// 将 `bootstrapSession` 返回的已鉴权最小启动元数据直接落地为 `ConnectionPhase::Online`，
    /// 避免 `fetch_initial_messages == false`（如 Studio）在建连后再发 `status` / `listAccounts` / `getLocalePreference`。
    fn apply_bootstrap_session_online(&mut self, result: BootstrapSessionResult) {
        let version = result
            .status
            .as_ref()
            .map(|status| status.version.clone())
            .unwrap_or_else(|| result.agent_info.version.clone());
        let accounts = result
            .accounts
            .or_else(|| result.status.as_ref().map(|status| status.accounts.clone()))
            .unwrap_or_default();
        let total_messages = result
            .status
            .as_ref()
            .map(|status| status.message_count)
            .unwrap_or(0);
        self.state.principal = Some(result.principal);
        self.state.identity_failure = None;
        self.state.identity_failure_code = None;
        self.state.version = Some(version);
        self.state.accounts = accounts;
        self.state.messages.clear();
        self.state.total_messages = total_messages;
        match result.locale {
            Some(locale) => {
                if validate_locale(&locale.effective).is_ok() {
                    self.state.locale = Some(locale.effective);
                }
            }
            None => self.state.locale = None,
        }
        self.state.partial_snapshot = false;
        self.state.last_error = None;
        self.state.phase = ConnectionPhase::Online;
        self.state.connection_epoch = self.state.connection_epoch.saturating_add(1);
        if self.state.connection_epoch == 1 {
            launch_trace::emit("app_online");
        }
        self.publish();
    }

    /// 当调用方声明了 `identity` 且同时要求 `fetch_initial_messages == true` 时，
    /// 复用 `bootstrapSession` 已取回的 `status`/`accounts`/`locale`，仅补发单条 `listMessageSummaries`。
    async fn start_bootstrap_messages_snapshot(
        &mut self,
        writer: &mut StreamWriter,
        pending: &mut BTreeMap<u64, PendingRequest>,
        snapshot: &mut Option<SnapshotTracker>,
        result: BootstrapSessionResult,
    ) -> Result<(), ClientError> {
        let status = result
            .status
            .expect("start_bootstrap_messages_snapshot requires status");
        let accounts = result
            .accounts
            .unwrap_or_else(|| status.accounts.clone());
        let deadline = Instant::now() + self.options.request_timeout;
        self.set_phase(ConnectionPhase::Synchronizing);
        let mut tracker = SnapshotTracker::with_messages(true);
        tracker.record(
            SnapshotPart::Status,
            Ok(json!({
                "version": status.version,
                "accounts": status.accounts,
                "message_count": status.message_count,
            })),
        );
        tracker.record(SnapshotPart::Accounts, Ok(json!({ "accounts": accounts })));
        tracker.record(
            SnapshotPart::Locale,
            match result.locale {
                Some(locale) => Ok(json!({ "effective": locale.effective })),
                None => Err(ClientError {
                    kind: ErrorKind::Rpc,
                    message: "locale preference unavailable".into(),
                    rpc_code: Some(-32601),
                    rpc_data: None,
                }),
            },
        );
        *snapshot = Some(tracker);
        let mut shutdown = self.shutdown.clone();
        let id = await_or_shutdown(
            &mut shutdown,
            tokio::time::timeout_at(
                deadline,
                writer.send_request(
                    "listMessageSummaries",
                    json!({ "limit": self.options.initial_page_size, "offset": 0 }),
                ),
            ),
        )
        .await
        .ok_or_else(|| ClientError::connection("连接 actor 正在关闭"))?
        .map_err(|_| ClientError::connection("快照请求超时"))??;
        let id = id
            .as_u64()
            .ok_or_else(|| ClientError::rpc("客户端生成了无效快照请求 id"))?;
        pending.insert(
            id,
            PendingRequest {
                deadline,
                kind: PendingKind::Snapshot(SnapshotPart::Messages),
            },
        );
        Ok(())
    }

    fn handle_incoming(
        &mut self,
        incoming: IncomingRaw,
        pending: &mut BTreeMap<u64, PendingRequest>,
        snapshot: &mut Option<SnapshotTracker>,
        synchronized: &mut bool,
        allow_follow_up: bool,
    ) -> Result<Option<Vec<RefreshWaiter>>, ClientError> {
        match incoming {
            // ADR-0021 反向请求只面向注册了 provider 的插件连接；
            // 桌面连接不是 provider，正常流里不会出现。出现即按协议错误处理。
            IncomingRaw::Request { id, .. } => Err(ClientError::rpc(format!(
                "收到意外的反向请求 id={id}（本连接不是 transport provider）"
            ))),
            IncomingRaw::Notification(notification) => {
                let notification = notification.into_server_notification()?;
                validate_notification(&notification)?;
                if matches!(notification, ServerNotification::Unknown(_)) {
                    return Ok(None);
                }
                // ADR-0045：意图唤醒不是快照状态——不进同步缓冲（否则快照收尾会重放、重复计数），
                // 同步期间也立即生效。只认发给本连接所声明前端的那一条。
                if let ServerNotification::FrontendIntent { frontend } = &notification {
                    if self
                        .options
                        .identity
                        .as_ref()
                        .is_some_and(|identity| identity.frontend_id == *frontend)
                    {
                        self.state.intent_epoch = self.state.intent_epoch.wrapping_add(1);
                        self.publish();
                        let _ = self.events.send(AppEvent::Notification(notification));
                    }
                    return Ok(None);
                }
                // ADR-0046：停机信号同样不是快照状态，不进缓冲、不重放；只在首次收到时发布一次。
                if matches!(notification, ServerNotification::AgentStopping) {
                    if !self.state.shutdown_requested {
                        self.state.shutdown_requested = true;
                        self.publish();
                        let _ = self.events.send(AppEvent::Notification(notification));
                    }
                    return Ok(None);
                }
                // ADR-0048：语言偏好即时生效，不进缓冲；同步期间收到时它比快照里的应答新。
                if let ServerNotification::LocalePreference { effective } = &notification {
                    if let Some(snapshot) = snapshot.as_mut() {
                        snapshot.locale_pushed = true;
                    }
                    if self.state.locale.as_ref() != Some(effective) {
                        self.state.locale = Some(effective.clone());
                        self.publish();
                    }
                    let _ = self.events.send(AppEvent::Notification(notification));
                    return Ok(None);
                }
                // 全局代理偏好变化不进快照缓冲，防卫性剥离任何密码后直接转发给前端/插件监听方。
                if let ServerNotification::ProxyPreference(mut event) = notification {
                    strip_proxy_event_secrets(&mut event);
                    let _ = self
                        .events
                        .send(AppEvent::Notification(ServerNotification::ProxyPreference(
                            event,
                        )));
                    return Ok(None);
                }
                // ADR-0050：外部翻译 provider 注册/状态变更不进快照缓冲，直接转发给前端监听方按 generation 合并。
                if let ServerNotification::TranslationProviders(event) = notification {
                    let _ = self.events.send(AppEvent::Notification(
                        ServerNotification::TranslationProviders(event),
                    ));
                    return Ok(None);
                }
                // Phase 3'B（P1-12）：轻量信箱失效提示与数据滞后事件直通事件总线，不触发 `UiSnapshot` 重投影。
                if matches!(
                    notification,
                    ServerNotification::MailboxChanged(_) | ServerNotification::StreamLagged { .. }
                ) {
                    let _ = self.events.send(AppEvent::Notification(notification));
                    return Ok(None);
                }
                let synchronizing = snapshot.is_some();
                if let Some(snapshot) = snapshot.as_mut() {
                    snapshot.buffer(notification.clone());
                }
                if apply_notification(
                    &mut self.state,
                    &notification,
                    self.options.initial_page_size,
                    true,
                ) {
                    self.publish();
                    let _ = self.events.send(AppEvent::Notification(notification));
                } else if synchronizing {
                    let _ = self.events.send(AppEvent::Notification(notification));
                }
                Ok(None)
            }
            IncomingRaw::Response { id, result } => {
                let id = id
                    .as_u64()
                    .ok_or_else(|| ClientError::rpc("服务端响应 id 必须是无符号整数"))?;
                let Some(request) = pending.remove(&id) else {
                    return Ok(None);
                };
                let result = result.map_err(rpc_error);
                match request.kind {
                    PendingKind::UserRaw(reply) => {
                        let _ = reply.send(result);
                    }
                    PendingKind::User(reply) => {
                        let decoded = result.and_then(|raw| {
                            serde_json::from_str::<Value>(raw.get()).map_err(|error| {
                                ClientError::rpc(format!("解析 JSON-RPC result 失败: {error}"))
                            })
                        });
                        let _ = reply.send(decoded);
                    }
                    PendingKind::Snapshot(part) => {
                        let decoded = result.and_then(|raw| {
                            serde_json::from_str::<Value>(raw.get()).map_err(|error| {
                                ClientError::rpc(format!("解析 JSON-RPC result 失败: {error}"))
                            })
                        });
                        if let Some(snapshot) = snapshot.as_mut() {
                            snapshot.record(part, decoded);
                        }
                        if snapshot.as_ref().is_some_and(SnapshotTracker::is_complete) {
                            let outcome =
                                self.finish_snapshot(snapshot, allow_follow_up, !*synchronized)?;
                            *synchronized = true;
                            return Ok(outcome.follow_up.then_some(outcome.waiters));
                        }
                    }
                }
                Ok(None)
            }
        }
    }

    fn finish_snapshot(
        &mut self,
        snapshot: &mut Option<SnapshotTracker>,
        allow_follow_up: bool,
        new_connection: bool,
    ) -> Result<SnapshotOutcome, ClientError> {
        let mut snapshot = snapshot
            .take()
            .ok_or_else(|| ClientError::rpc("内部快照状态缺失"))?;
        let locale = snapshot
            .locale
            .take()
            .expect("complete snapshot has locale");
        if !snapshot.locale_pushed {
            apply_locale_result(&mut self.state, locale);
        }
        let status_value = match snapshot
            .status
            .take()
            .expect("complete snapshot has status")
        {
            Ok(value) => value,
            Err(error) => {
                fail_refresh_waiters(&mut snapshot.waiters, &error);
                return Err(error);
            }
        };
        let status: StatusResult = match decode("status", status_value) {
            Ok(status) => status,
            Err(error) => {
                fail_refresh_waiters(&mut snapshot.waiters, &error);
                return Err(error);
            }
        };
        if let Err(error) = validate_status(&status) {
            fail_refresh_waiters(&mut snapshot.waiters, &error);
            return Err(error);
        }
        let mut partial_errors = Vec::new();

        let accounts = match snapshot
            .accounts
            .take()
            .expect("complete snapshot has accounts")
        {
            Ok(value) => match decode::<AccountsResult>("listAccounts", value) {
                Ok(result) => match validate_accounts(&result.accounts) {
                    Ok(()) => result.accounts,
                    Err(error) => {
                        partial_errors.push(error.to_string());
                        status.accounts.clone()
                    }
                },
                Err(error) => {
                    partial_errors.push(error.to_string());
                    status.accounts.clone()
                }
            },
            Err(error) => {
                partial_errors.push(error.to_string());
                status.accounts.clone()
            }
        };
        let messages = if snapshot.include_messages {
            match snapshot
                .messages
                .take()
                .expect("complete snapshot has messages")
            {
                Ok(value) => match decode::<MessageSummariesResult>("listMessageSummaries", value) {
                    Ok(result) => match validate_messages(&result, self.options.initial_page_size) {
                        Ok(()) => Some(result),
                        Err(error) => {
                            partial_errors.push(error.to_string());
                            None
                        }
                    },
                    Err(error) => {
                        partial_errors.push(error.to_string());
                        None
                    }
                },
                Err(error) => {
                    partial_errors.push(error.to_string());
                    None
                }
            }
        } else {
            None
        };

        self.state.version = Some(status.version);
        self.state.accounts = accounts;
        if let Some(messages) = messages {
            self.state.messages = messages.messages;
            self.state.total_messages = messages.total;
        } else {
            if !snapshot.include_messages {
                self.state.messages.clear();
            }
            self.state.total_messages = status.message_count;
        }
        let mut dropped_unknown_account = false;
        let mut missing_buffered_message = false;
        for notification in snapshot.buffered {
            if snapshot.include_messages {
                if let ServerNotification::MessageReceived(message) = &notification {
                    missing_buffered_message |= !self.state.messages.iter().any(|candidate| {
                        candidate.account == message.account && candidate.uid == message.uid
                    });
                }
            }
            if !apply_notification(
                &mut self.state,
                &notification,
                self.options.initial_page_size,
                false,
            ) {
                dropped_unknown_account = true;
            }
        }
        let refresh_requested = snapshot.overflowed || missing_buffered_message;
        let follow_up = refresh_requested && allow_follow_up;
        if snapshot.overflowed {
            partial_errors.push("通知缓冲达到上限，正在重新同步".into());
        } else if missing_buffered_message {
            partial_errors.push("快照页外收到新消息，正在确认最新总数".into());
        }
        if dropped_unknown_account {
            partial_errors.push("已丢弃未知账户通知".into());
        }
        if refresh_requested && !allow_follow_up {
            partial_errors.push("连续自动重新同步已达上限，请稍后手动刷新".into());
        }
        self.state.partial_snapshot = !partial_errors.is_empty();
        self.state.last_error = (!partial_errors.is_empty()).then(|| partial_errors.join("; "));
        self.state.phase = if follow_up {
            ConnectionPhase::Synchronizing
        } else {
            ConnectionPhase::Online
        };
        if new_connection {
            self.state.connection_epoch = self.state.connection_epoch.saturating_add(1);
            if self.state.phase == ConnectionPhase::Online && self.state.connection_epoch == 1 {
                launch_trace::emit("app_online");
            }
        }
        self.publish();
        let mut waiters = snapshot.waiters;
        if !follow_up {
            if refresh_requested {
                fail_refresh_waiters(
                    &mut waiters,
                    &ClientError::rpc("连续通知导致快照无法稳定，请稍后重试"),
                );
            } else {
                for waiter in std::mem::take(&mut waiters) {
                    let _ = waiter.send(Ok(()));
                }
            }
        }
        Ok(SnapshotOutcome { follow_up, waiters })
    }

    async fn run_http(&mut self) {
        let mut attempt = 0_u32;
        loop {
            self.set_phase(ConnectionPhase::Connecting { attempt });
            self.set_phase(ConnectionPhase::Synchronizing);
            let deadline = Instant::now() + self.options.request_timeout;
            let mut shutdown = self.shutdown.clone();
            let Some(reconcile) =
                await_or_shutdown(&mut shutdown, self.reconcile_http(deadline, true)).await
            else {
                return;
            };
            if let Err(error) = reconcile {
                self.set_error(&error);
                attempt = attempt.saturating_add(1);
                if matches!(self.wait_retry(attempt).await, LoopControl::Stop) {
                    return;
                }
                continue;
            }
            attempt = 0;
            let poll = tokio::time::sleep(self.options.http_poll_interval);
            tokio::pin!(poll);
            loop {
                let mut shutdown = self.shutdown.clone();
                tokio::select! {
                    biased;
                    _ = wait_for_shutdown(&mut shutdown) => return,
                    _ = &mut poll => {
                        self.set_phase(ConnectionPhase::Synchronizing);
                        let deadline = Instant::now() + self.options.request_timeout;
                        let mut shutdown = self.shutdown.clone();
                        let Some(reconcile) = await_or_shutdown(
                            &mut shutdown,
                            self.reconcile_http(deadline, false),
                        ).await else {
                            return;
                        };
                        match reconcile {
                            Ok(()) => poll.as_mut().reset(Instant::now() + self.options.http_poll_interval),
                            Err(error) => {
                                self.set_error(&error);
                                attempt = attempt.saturating_add(1);
                                break;
                            }
                        }
                    }
                    command = self.commands.recv() => {
                        match command {
                            Some(Command::Request { method, params, deadline, reply }) => {
                                if reply.is_closed() || deadline <= Instant::now() {
                                    let _ = reply.send(Err(ClientError::connection("JSON-RPC 请求超时")));
                                    continue;
                                }
                                let mut shutdown = self.shutdown.clone();
                                let Some(result) = await_or_shutdown(
                                    &mut shutdown,
                                    self.http_request_at(&method, params, deadline),
                                ).await else {
                                    let _ = reply.send(Err(ClientError::connection("连接 actor 正在关闭")));
                                    return;
                                };
                                let disconnected = result.as_ref().is_err_and(|error| error.kind == ErrorKind::Connection);
                                let _ = reply.send(result.clone());
                                if disconnected {
                                    self.set_error(&result.expect_err("checked error"));
                                    attempt = attempt.saturating_add(1);
                                    break;
                                }
                            }
                            Some(Command::RequestRaw { method, params, deadline, reply }) => {
                                if reply.is_closed() || deadline <= Instant::now() {
                                    let _ = reply.send(Err(ClientError::connection("JSON-RPC 请求超时")));
                                    continue;
                                }
                                let mut shutdown = self.shutdown.clone();
                                let Some(result) = await_or_shutdown(
                                    &mut shutdown,
                                    self.http_request_at(&method, params, deadline),
                                ).await else {
                                    let _ = reply.send(Err(ClientError::connection("连接 actor 正在关闭")));
                                    return;
                                };
                                let disconnected = result.as_ref().is_err_and(|error| error.kind == ErrorKind::Connection);
                                let raw_result = result.clone().and_then(|value| {
                                    serde_json::value::to_raw_value(&value).map_err(|error| {
                                        ClientError::rpc(format!("JSON-RPC 响应编码失败: {error}"))
                                    })
                                });
                                let _ = reply.send(raw_result);
                                if disconnected {
                                    self.set_error(&result.expect_err("checked error"));
                                    attempt = attempt.saturating_add(1);
                                    break;
                                }
                            }
                            Some(Command::Refresh { deadline, reply }) => {
                                if reply.is_closed() || deadline <= Instant::now() {
                                    let _ = reply.send(Err(ClientError::connection("刷新请求超时")));
                                    continue;
                                }
                                self.set_phase(ConnectionPhase::Synchronizing);
                                let mut shutdown = self.shutdown.clone();
                                let Some(result) = await_or_shutdown(
                                    &mut shutdown,
                                    self.reconcile_http(deadline, false),
                                ).await else {
                                    let _ = reply.send(Err(ClientError::connection("连接 actor 正在关闭")));
                                    return;
                                };
                                let _ = reply.send(result.clone());
                                if let Err(error) = result {
                                    self.set_error(&error);
                                    attempt = attempt.saturating_add(1);
                                    break;
                                }
                                poll.as_mut().reset(Instant::now() + self.options.http_poll_interval);
                            }
                            None => return,
                        }
                    }
                }
            }
            if matches!(self.wait_retry(attempt).await, LoopControl::Stop) {
                return;
            }
        }
    }

    async fn reconcile_http(
        &mut self,
        deadline: Instant,
        new_connection: bool,
    ) -> Result<(), ClientError> {
        let status: StatusResult = self
            .http_request_typed_at("status", json!({ "include_runtime": false }), deadline)
            .await?;
        validate_status(&status)?;
        let accounts = self
            .http_request_typed_at::<AccountsResult>("listAccounts", json!({}), deadline)
            .await;
        let messages = self
            .http_request_typed_at::<MessageSummariesResult>(
                "listMessageSummaries",
                json!({ "limit": self.options.initial_page_size, "offset": 0 }),
                deadline,
            )
            .await;
        // ADR-0048 的语言偏好只在 IPC 快照里取：HTTP 会话恒为 user 主体、不承载推送，
        // 以前端身份运行的壳（maild-ui）不会走到这里，`locale` 保持 `None`。
        if let Err(error) = &accounts {
            if error.kind == ErrorKind::Connection {
                return Err(error.clone());
            }
        }
        if let Err(error) = &messages {
            if error.kind == ErrorKind::Connection {
                return Err(error.clone());
            }
        }
        let mut partial_errors = Vec::new();
        self.state.version = Some(status.version);
        self.state.accounts = match accounts {
            Ok(accounts) => match validate_accounts(&accounts.accounts) {
                Ok(()) => accounts.accounts,
                Err(error) => {
                    partial_errors.push(error.to_string());
                    status.accounts
                }
            },
            Err(error) => {
                partial_errors.push(error.to_string());
                status.accounts
            }
        };
        match messages {
            Ok(messages) => match validate_messages(&messages, self.options.initial_page_size) {
                Ok(()) => {
                    self.state.messages = messages.messages;
                    self.state.total_messages = messages.total;
                }
                Err(error) => {
                    partial_errors.push(error.to_string());
                    self.state.total_messages = status.message_count;
                }
            },
            Err(error) => {
                partial_errors.push(error.to_string());
                self.state.total_messages = status.message_count;
            }
        }
        self.state.partial_snapshot = !partial_errors.is_empty();
        self.state.last_error = (!partial_errors.is_empty()).then(|| partial_errors.join("; "));
        self.state.phase = ConnectionPhase::Online;
        if new_connection {
            self.state.connection_epoch = self.state.connection_epoch.saturating_add(1);
            if self.state.phase == ConnectionPhase::Online && self.state.connection_epoch == 1 {
                launch_trace::emit("app_online");
            }
        }
        self.publish();
        Ok(())
    }

    async fn http_request_at(
        &self,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, ClientError> {
        tokio::time::timeout_at(deadline, self.client.call(method, params))
            .await
            .map_err(|_| ClientError::connection("HTTP JSON-RPC 请求超时"))?
    }

    async fn http_request_typed_at<T>(
        &self,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<T, ClientError>
    where
        T: serde::de::DeserializeOwned,
    {
        decode(
            method,
            self.http_request_at(method, params, deadline).await?,
        )
    }

    async fn wait_retry(&mut self, attempt: u32) -> LoopControl {
        let delay = self.options.reconnect.delay(attempt);
        self.wait_retry_delay(attempt, delay).await
    }

    async fn wait_retry_delay(&mut self, attempt: u32, delay: Duration) -> LoopControl {
        self.set_phase(ConnectionPhase::RetryWaiting { attempt, delay });
        let sleep = tokio::time::sleep(delay);
        tokio::pin!(sleep);
        loop {
            let mut shutdown = self.shutdown.clone();
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown) => return LoopControl::Stop,
                _ = &mut sleep => return LoopControl::Continue,
                command = self.commands.recv() => {
                    if matches!(self.handle_offline_command(command, "连接正在等待重试").await, LoopControl::Stop) {
                        return LoopControl::Stop;
                    }
                }
            }
        }
    }

    async fn handle_offline_command(
        &mut self,
        command: Option<Command>,
        detail: &str,
    ) -> LoopControl {
        let error = ClientError::connection(detail);
        match command {
            Some(Command::Request { reply, .. }) => {
                let _ = reply.send(Err(error));
                LoopControl::Continue
            }
            Some(Command::RequestRaw { reply, .. }) => {
                let _ = reply.send(Err(error));
                LoopControl::Continue
            }
            Some(Command::Refresh { reply, .. }) => {
                let _ = reply.send(Err(error));
                LoopControl::Continue
            }
            None => LoopControl::Stop,
        }
    }
}

fn decode<T>(method: &str, value: Value) -> Result<T, ClientError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(value)
        .map_err(|error| ClientError::rpc(format!("{method} 响应结构无效: {error}")))
}

fn rpc_error(error: JsonRpcError) -> ClientError {
    ClientError {
        kind: ErrorKind::Rpc,
        message: error.message,
        rpc_code: Some(error.code),
        rpc_data: error.data,
    }
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow() {
            return;
        }
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

async fn await_or_shutdown<T>(
    shutdown: &mut watch::Receiver<bool>,
    future: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = wait_for_shutdown(shutdown) => None,
        result = future => Some(result),
    }
}

fn fail_refresh_waiters(
    waiters: &mut Vec<oneshot::Sender<Result<(), ClientError>>>,
    error: &ClientError,
) {
    for waiter in std::mem::take(waiters) {
        let _ = waiter.send(Err(error.clone()));
    }
}

fn fail_pending(
    pending: &mut BTreeMap<u64, PendingRequest>,
    snapshot: &mut Option<SnapshotTracker>,
    error: &ClientError,
) {
    for (_, request) in std::mem::take(pending) {
        match request.kind {
            PendingKind::User(reply) => {
                let _ = reply.send(Err(error.clone()));
            }
            PendingKind::UserRaw(reply) => {
                let _ = reply.send(Err(error.clone()));
            }
            PendingKind::Snapshot(_) => {}
        }
    }
    if let Some(snapshot) = snapshot.as_mut() {
        fail_refresh_waiters(&mut snapshot.waiters, error);
    }
}

fn notification_bytes(notification: &ServerNotification) -> usize {
    const OVERHEAD: usize = 128;
    match notification {
        ServerNotification::AccountState(update) => OVERHEAD
            .saturating_add(update.account.len())
            .saturating_add(update.state.len())
            .saturating_add(update.detail.len())
            .saturating_add(update.detail_code.as_deref().map_or(0, str::len))
            .saturating_add(update.server_detail.len()),
        ServerNotification::MessageReceived(message) => OVERHEAD
            .saturating_add(message.account.len())
            .saturating_add(message.uid.len())
            .saturating_add(message.sender.len())
            .saturating_add(message.subject.len())
            .saturating_add(message.body.len()),
        ServerNotification::FrontendIntent { frontend } => OVERHEAD.saturating_add(frontend.len()),
        ServerNotification::AgentStopping => OVERHEAD,
        ServerNotification::LocalePreference { effective } => effective
            .iter()
            .fold(OVERHEAD, |total, tag| total.saturating_add(tag.len())),
        ServerNotification::ProxyPreference(event) => {
            let mut total = OVERHEAD
                .saturating_add(event.config.mode.len())
                .saturating_add(event.effective_system.source.len())
                .saturating_add(event.effective_system.pac_url.as_deref().map_or(0, str::len));
            if let Some(custom) = &event.config.custom {
                total = total
                    .saturating_add(custom.protocol.len())
                    .saturating_add(custom.host.len())
                    .saturating_add(custom.username.as_deref().map_or(0, str::len));
                for entry in &custom.bypass {
                    total = total.saturating_add(entry.len());
                }
            }
            for endpoint in [
                event.effective_system.http.as_ref(),
                event.effective_system.https.as_ref(),
                event.effective_system.socks5.as_ref(),
            ]
            .into_iter()
            .flatten()
            {
                total = total
                    .saturating_add(endpoint.protocol.len())
                    .saturating_add(endpoint.host.len())
                    .saturating_add(endpoint.username.as_deref().map_or(0, str::len));
            }
            for entry in &event.effective_system.bypass {
                total = total.saturating_add(entry.len());
            }
            total
        }
        ServerNotification::TranslationProviders(event) => {
            let mut total = OVERHEAD;
            for provider in &event.providers {
                total = total
                    .saturating_add(provider.id.len())
                    .saturating_add(provider.name.len())
                    .saturating_add(provider.description.as_deref().map_or(0, str::len))
                    .saturating_add(provider.version.len())
                    .saturating_add(provider.lifecycle.len())
                    .saturating_add(provider.state.len())
                    .saturating_add(provider.variant_revision.len());
                for lang in &provider.supported_languages {
                    total = total.saturating_add(lang.len());
                }
            }
            total
        }
        ServerNotification::MailboxChanged(event) => OVERHEAD
            .saturating_add(event.scope.len())
            .saturating_add(event.account.as_deref().map_or(0, str::len))
            .saturating_add(event.folder.as_deref().map_or(0, str::len)),
        ServerNotification::MenuSnapshot(snapshot) => {
            let mut total = OVERHEAD;
            for locale in &snapshot.effective_locales {
                total = total.saturating_add(locale.len());
            }
            if let Some(otp) = &snapshot.recent_otp {
                total = total
                    .saturating_add(otp.account.len())
                    .saturating_add(otp.folder.len())
                    .saturating_add(otp.uid.len())
                    .saturating_add(otp.sender_label.len())
                    .saturating_add(otp.account_label.len());
            }
            for item in &snapshot.messages {
                total = total
                    .saturating_add(item.account.len())
                    .saturating_add(item.account_label.len())
                    .saturating_add(item.folder.len())
                    .saturating_add(item.uid.len())
                    .saturating_add(item.sender_label.len())
                    .saturating_add(item.subject.len())
                    .saturating_add(item.archive_folder.as_deref().map_or(0, str::len));
            }
            total
        }
        ServerNotification::StreamLagged { .. } => OVERHEAD,
        ServerNotification::Unknown(value) => OVERHEAD
            .saturating_add(value.method.len())
            .saturating_add(value.params.to_string().len()),
    }
}

fn validate_text(label: &str, value: &str, max_bytes: usize) -> Result<(), ClientError> {
    if value.len() > max_bytes {
        return Err(ClientError::rpc(format!(
            "{label} 超过 {max_bytes} bytes 的通知上限"
        )));
    }
    Ok(())
}

fn validate_accounts(accounts: &[crate::AccountState]) -> Result<(), ClientError> {
    if accounts.len() > MAX_ACCOUNTS {
        return Err(ClientError::rpc(format!(
            "账户快照超过 {MAX_ACCOUNTS} 条上限"
        )));
    }
    for account in accounts {
        validate_text("账户名", &account.account, MAX_NOTIFICATION_TEXT_BYTES)?;
        validate_text("账户状态", &account.state, MAX_NOTIFICATION_TEXT_BYTES)?;
        validate_text("账户详情", &account.detail, MAX_NOTIFICATION_TEXT_BYTES)?;
        if let Some(code) = &account.detail_code {
            validate_text("账户详情 code", code, MAX_NOTIFICATION_TEXT_BYTES)?;
        }
        validate_text("账户服务器原文", &account.server_detail, MAX_NOTIFICATION_TEXT_BYTES)?;
    }
    Ok(())
}

fn validate_status(status: &crate::StatusResult) -> Result<(), ClientError> {
    validate_text("服务端版本", &status.version, MAX_NOTIFICATION_TEXT_BYTES)?;
    if status.message_count < 0 {
        return Err(ClientError::rpc("status message_count 不能为负数"));
    }
    validate_accounts(&status.accounts)
}

fn validate_messages(
    messages: &crate::MessageSummariesResult,
    limit: u64,
) -> Result<(), ClientError> {
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    if messages.messages.len() > limit {
        return Err(ClientError::rpc(format!(
            "邮件快照超过请求的 {limit} 条上限"
        )));
    }
    if messages.total < 0 {
        return Err(ClientError::rpc("邮件快照 total 不能为负数"));
    }
    if messages.total < messages.messages.len() as i64 {
        return Err(ClientError::rpc("邮件快照 total 不能小于当前页条数"));
    }
    for message in &messages.messages {
        validate_text("邮件账户", &message.account, MAX_NOTIFICATION_TEXT_BYTES)?;
        validate_text("邮件 UID", &message.uid, MAX_NOTIFICATION_TEXT_BYTES)?;
        validate_text("邮件发件人", &message.sender, MAX_NOTIFICATION_TEXT_BYTES)?;
        validate_text("邮件主题", &message.subject, MAX_NOTIFICATION_TEXT_BYTES)?;
    }
    Ok(())
}

fn validate_notification(notification: &ServerNotification) -> Result<(), ClientError> {
    match notification {
        ServerNotification::AccountState(update) => {
            validate_text(
                "account/state account",
                &update.account,
                MAX_NOTIFICATION_TEXT_BYTES,
            )?;
            validate_text(
                "account/state state",
                &update.state,
                MAX_NOTIFICATION_TEXT_BYTES,
            )?;
            validate_text(
                "account/state detail",
                &update.detail,
                MAX_NOTIFICATION_TEXT_BYTES,
            )?;
            if let Some(code) = &update.detail_code {
                validate_text("account/state detail_code", code, MAX_NOTIFICATION_TEXT_BYTES)?;
            }
            validate_text(
                "account/state server_detail",
                &update.server_detail,
                MAX_NOTIFICATION_TEXT_BYTES,
            )
        }
        ServerNotification::MessageReceived(message) => {
            validate_text(
                "message/received account",
                &message.account,
                MAX_NOTIFICATION_TEXT_BYTES,
            )?;
            validate_text(
                "message/received uid",
                &message.uid,
                MAX_NOTIFICATION_TEXT_BYTES,
            )?;
            validate_text(
                "message/received sender",
                &message.sender,
                MAX_NOTIFICATION_TEXT_BYTES,
            )?;
            validate_text(
                "message/received subject",
                &message.subject,
                MAX_NOTIFICATION_TEXT_BYTES,
            )?;
            validate_text(
                "message/received body",
                &message.body,
                MAX_NOTIFICATION_BODY_BYTES,
            )
        }
        ServerNotification::FrontendIntent { frontend } => validate_text(
            "frontend/intent frontend",
            frontend,
            MAX_NOTIFICATION_TEXT_BYTES,
        ),
        ServerNotification::LocalePreference { effective } => validate_locale(effective),
        ServerNotification::ProxyPreference(event) => validate_proxy_preference(event),
        ServerNotification::TranslationProviders(event) => validate_translation_providers(event),
        ServerNotification::MailboxChanged(event) => {
            validate_text("mailbox/changed scope", &event.scope, MAX_NOTIFICATION_TEXT_BYTES)?;
            if let Some(account) = &event.account {
                validate_text("mailbox/changed account", account, MAX_NOTIFICATION_TEXT_BYTES)?;
            }
            if let Some(folder) = &event.folder {
                validate_text("mailbox/changed folder", folder, MAX_NOTIFICATION_TEXT_BYTES)?;
            }
            Ok(())
        }
        ServerNotification::MenuSnapshot(_)
        | ServerNotification::StreamLagged { .. }
        | ServerNotification::AgentStopping
        | ServerNotification::Unknown(_) => Ok(()),
    }
}

const MAX_TRANSLATION_PROVIDERS_IN_EVENT: usize = 64;
const MAX_TRANSLATION_LANGUAGES_IN_EVENT: usize = 256;

fn validate_translation_providers(
    event: &maild_client::TranslationProvidersResult,
) -> Result<(), ClientError> {
    if event.providers.len() > MAX_TRANSLATION_PROVIDERS_IN_EVENT {
        return Err(ClientError::rpc(format!(
            "translation/providers 超过 {MAX_TRANSLATION_PROVIDERS_IN_EVENT} 项上限"
        )));
    }
    for provider in &event.providers {
        validate_text("translation provider id", &provider.id, MAX_NOTIFICATION_TEXT_BYTES)?;
        validate_text("translation provider name", &provider.name, MAX_NOTIFICATION_TEXT_BYTES)?;
        if let Some(description) = &provider.description {
            validate_text(
                "translation provider description",
                description,
                MAX_NOTIFICATION_TEXT_BYTES,
            )?;
        }
        validate_text(
            "translation provider version",
            &provider.version,
            MAX_NOTIFICATION_TEXT_BYTES,
        )?;
        validate_text(
            "translation provider lifecycle",
            &provider.lifecycle,
            MAX_NOTIFICATION_TEXT_BYTES,
        )?;
        validate_text(
            "translation provider state",
            &provider.state,
            MAX_NOTIFICATION_TEXT_BYTES,
        )?;
        validate_text(
            "translation provider variant_revision",
            &provider.variant_revision,
            MAX_NOTIFICATION_TEXT_BYTES,
        )?;
        if provider.supported_languages.len() > MAX_TRANSLATION_LANGUAGES_IN_EVENT {
            return Err(ClientError::rpc("translation provider 语言列表超过上限"));
        }
        for lang in &provider.supported_languages {
            validate_text("translation provider language", lang, MAX_LOCALE_TAG_BYTES)?;
        }
    }
    Ok(())
}

/// `effective` 的形状上限（ADR-0048 决策 2：永不为空）。内容是否合法 BCP 47 由前端协商时自行判断，
/// 认不出的标签只是匹配不上。
fn validate_locale(effective: &[String]) -> Result<(), ClientError> {
    if effective.is_empty() {
        return Err(ClientError::rpc("语言偏好 effective 不能为空"));
    }
    if effective.len() > MAX_LOCALE_TAGS {
        return Err(ClientError::rpc(format!(
            "语言偏好 effective 超过 {MAX_LOCALE_TAGS} 项上限"
        )));
    }
    for tag in effective {
        validate_text("语言标签", tag, MAX_LOCALE_TAG_BYTES)?;
    }
    Ok(())
}

const MAX_PROXY_BYPASS_ENTRIES: usize = 512;

fn validate_proxy_endpoint(
    label: &str,
    endpoint: &maild_client::ProxyEndpointInfo,
) -> Result<(), ClientError> {
    validate_text(label, &endpoint.protocol, MAX_NOTIFICATION_TEXT_BYTES)?;
    validate_text(label, &endpoint.host, MAX_NOTIFICATION_TEXT_BYTES)?;
    if let Some(username) = &endpoint.username {
        validate_text(label, username, MAX_NOTIFICATION_TEXT_BYTES)?;
    }
    Ok(())
}

fn validate_proxy_preference(
    event: &maild_client::ProxyPreferenceChanged,
) -> Result<(), ClientError> {
    validate_text(
        "preferences/proxy mode",
        &event.config.mode,
        MAX_NOTIFICATION_TEXT_BYTES,
    )?;
    if let Some(custom) = &event.config.custom {
        validate_text(
            "preferences/proxy protocol",
            &custom.protocol,
            MAX_NOTIFICATION_TEXT_BYTES,
        )?;
        validate_text(
            "preferences/proxy host",
            &custom.host,
            MAX_NOTIFICATION_TEXT_BYTES,
        )?;
        if let Some(username) = &custom.username {
            validate_text(
                "preferences/proxy username",
                username,
                MAX_NOTIFICATION_TEXT_BYTES,
            )?;
        }
        if custom.bypass.len() > MAX_PROXY_BYPASS_ENTRIES {
            return Err(ClientError::rpc(format!(
                "preferences/proxy bypass 超过 {MAX_PROXY_BYPASS_ENTRIES} 条上限"
            )));
        }
        for entry in &custom.bypass {
            validate_text(
                "preferences/proxy bypass",
                entry,
                MAX_NOTIFICATION_TEXT_BYTES,
            )?;
        }
    }
    validate_text(
        "preferences/proxy source",
        &event.effective_system.source,
        MAX_NOTIFICATION_TEXT_BYTES,
    )?;
    if let Some(pac_url) = &event.effective_system.pac_url {
        validate_text(
            "preferences/proxy pac_url",
            pac_url,
            MAX_NOTIFICATION_TEXT_BYTES,
        )?;
    }
    if let Some(http) = &event.effective_system.http {
        validate_proxy_endpoint("preferences/proxy system.http", http)?;
    }
    if let Some(https) = &event.effective_system.https {
        validate_proxy_endpoint("preferences/proxy system.https", https)?;
    }
    if let Some(socks5) = &event.effective_system.socks5 {
        validate_proxy_endpoint("preferences/proxy system.socks5", socks5)?;
    }
    if event.effective_system.bypass.len() > MAX_PROXY_BYPASS_ENTRIES {
        return Err(ClientError::rpc(format!(
            "preferences/proxy system bypass 超过 {MAX_PROXY_BYPASS_ENTRIES} 条上限"
        )));
    }
    for entry in &event.effective_system.bypass {
        validate_text(
            "preferences/proxy system bypass",
            entry,
            MAX_NOTIFICATION_TEXT_BYTES,
        )?;
    }
    Ok(())
}

fn strip_proxy_event_secrets(event: &mut maild_client::ProxyPreferenceChanged) {
    if let Some(custom) = &mut event.config.custom {
        custom.password = None;
    }
    for endpoint in [
        event.effective_system.http.as_mut(),
        event.effective_system.https.as_mut(),
        event.effective_system.socks5.as_mut(),
    ]
    .into_iter()
    .flatten()
    {
        endpoint.password = None;
    }
}

/// `getLocalePreference` 应答（ADR-0048）。只取 `effective`：偏好模式由设置页按需另取。
#[derive(serde::Deserialize)]
struct LocaleSnapshot {
    effective: Vec<String>,
}

/// 把一次 `getLocalePreference` 的结果落进状态。
///
/// - 成功：更新为新的 `effective`。
/// - `-32601`（老 daemon 没有这个方法）或 `-32016`（老 daemon 的授权表不认识它，对前端主体
///   fail-closed）：daemon 不提供偏好，清空为 `None`，前端回落基础语言。
/// - 其他失败（超时、应答结构不对）：保留上一次的值，不让一次抖动把界面语言打回默认；也不记进
///   `partial_snapshot`——语言偏好不是邮箱数据。
fn apply_locale_result(state: &mut ViewState, result: Result<Value, ClientError>) {
    match result {
        Ok(value) => {
            if let Ok(effective) = decode::<LocaleSnapshot>("getLocalePreference", value)
                .and_then(|locale| validate_locale(&locale.effective).map(|()| locale.effective))
            {
                state.locale = Some(effective);
            }
        }
        Err(error) if matches!(error.rpc_code, Some(-32601 | -32016)) => state.locale = None,
        Err(_) => {}
    }
}

fn validate_bootstrap_status(status: &BootstrapSessionStatus) -> Result<(), ClientError> {
    validate_text("服务端版本", &status.version, MAX_NOTIFICATION_TEXT_BYTES)?;
    if status.message_count < 0 {
        return Err(ClientError::rpc("bootstrapSession status message_count 不能为负数"));
    }
    validate_accounts(&status.accounts)
}

fn validate_bootstrap_session_result(
    result: &BootstrapSessionResult,
    identity: &crate::FrontendIdentity,
) -> Result<(), (IdentityFailure, ClientError)> {
    let expected = identity.expected_principal();
    if result.principal != expected {
        return Err((
            IdentityFailure::PrincipalMismatch,
            ClientError::rpc(format!(
                "会话主体是 {}，不是预期的 {expected}",
                result.principal
            )),
        ));
    }
    if result.agent_info.protocol_version != maild_client::PROTOCOL_VERSION {
        return Err((
            IdentityFailure::Rejected,
            ClientError::rpc(format!(
                "daemon 协议代数 {} 与当前客户端要求 {} 不匹配",
                result.agent_info.protocol_version,
                maild_client::PROTOCOL_VERSION
            )),
        ));
    }
    validate_text(
        "服务端版本",
        &result.agent_info.version,
        MAX_NOTIFICATION_TEXT_BYTES,
    )
    .map_err(|error| (IdentityFailure::Rejected, error))?;
    if let Some(status) = &result.status {
        validate_bootstrap_status(status).map_err(|error| (IdentityFailure::Rejected, error))?;
    }
    if let Some(accounts) = &result.accounts {
        validate_accounts(accounts).map_err(|error| (IdentityFailure::Rejected, error))?;
    }
    Ok(())
}

/// Phase 1c：优先单连接首帧 `bootstrapSession`（零令牌、零 fsync、1 RTT）；
/// **仅**在老 daemon 明确返回顶层 `-32601`（Method not found）时关闭当前连接，
/// 另开全新连接回退旧三步握手（`revealPluginToken` → `authenticate` → `whoami`）。
/// 对超时、连接错误、`-32602`、`-32014`、`-32015`、`-32016`、主体不符或协议代数不符**绝不回退**。
async fn bootstrap_or_bind_identity(
    client: &RpcClient,
    mut connection: StreamConnection,
    identity: &crate::FrontendIdentity,
    timeout: Duration,
) -> Result<(StreamConnection, IdentityBindOutcome), (IdentityFailure, ClientError)> {
    let mut early_notifications = Vec::new();
    match connection
        .bootstrap_session_with_timeout(&identity.frontend_id, timeout, |notif| {
            early_notifications.push(notif);
        })
        .await
    {
        Ok(result) => {
            validate_bootstrap_session_result(&result, identity)?;
            Ok((
                connection,
                IdentityBindOutcome::Bootstrapped {
                    result: Box::new(result),
                    early_notifications,
                },
            ))
        }
        Err(error) if error.kind == ErrorKind::Rpc && error.rpc_code == Some(-32601) => {
            // 仅明确顶层 -32601 允许回退；必须先关闭当前连接，再开全新连接走旧握手（Codex B2）。
            drop(connection);
            let mut fresh = client
                .connect_stream()
                .await
                .map_err(|conn_err| (IdentityFailure::Unavailable, conn_err))?;
            let principal = bind_identity_legacy(client, &mut fresh, identity).await?;
            Ok((fresh, IdentityBindOutcome::Legacy { principal }))
        }
        Err(error) => {
            let mapped = match error.kind {
                ErrorKind::Connection => (IdentityFailure::Unavailable, error),
                ErrorKind::Rpc => match error.rpc_code {
                    Some(-32602) => (
                        IdentityFailure::NotInstalled,
                        ClientError::rpc(format!(
                            "前端包 `{}` 未安装或没有身份条目（{}）",
                            identity.frontend_id, error.message
                        )),
                    ),
                    Some(-32015 | -32001) => (
                        IdentityFailure::Unavailable,
                        ClientError::rpc(format!(
                            "前端 `{}` 身份服务暂不可用（{}）",
                            identity.frontend_id, error.message
                        )),
                    ),
                    _ => (
                        IdentityFailure::Rejected,
                        ClientError::rpc(format!(
                            "前端 `{}` 身份绑定被拒绝：{}",
                            identity.frontend_id, error.message
                        )),
                    ),
                },
            };
            Err(mapped)
        }
    }
}

/// 兼容老 daemon（仅顶层 `-32601` 触发）的 ADR-0030 决策 6 三步握手：
/// 短命 user 连接取回并轮换 token → 全新长连接 authenticate → whoami 校验。
async fn bind_identity_legacy(
    client: &RpcClient,
    connection: &mut StreamConnection,
    identity: &crate::FrontendIdentity,
) -> Result<String, (IdentityFailure, ClientError)> {
    let token = client
        .reveal_plugin_token(&identity.frontend_id, Some("frontend"))
        .await
        .map_err(|error| match error.kind {
            // 参数错误 = 包不在册或没有身份条目：修复动作是安装，不是等待。
            ErrorKind::Rpc => (
                IdentityFailure::NotInstalled,
                ClientError::rpc(format!(
                    "前端包 `{}` 未安装或没有身份条目（{}）",
                    identity.frontend_id, error.message
                )),
            ),
            ErrorKind::Connection => (IdentityFailure::Unavailable, error),
        })?;
    connection.authenticate(&token).await.map_err(|error| {
        (
            IdentityFailure::Rejected,
            ClientError::rpc(format!("前端 `{}` 认证被拒绝：{}", identity.frontend_id, error.message)),
        )
    })?;
    drop(token);
    let whoami = connection
        .call("whoami", json!({}), |_| {})
        .await
        .map_err(|error| match error.kind {
            ErrorKind::Connection => (IdentityFailure::Unavailable, error),
            ErrorKind::Rpc => (IdentityFailure::Rejected, error),
        })?;
    let principal = whoami["principal"].as_str().ok_or_else(|| {
        (
            IdentityFailure::Rejected,
            ClientError::rpc("whoami 应答缺少 principal"),
        )
    })?;
    let expected = identity.expected_principal();
    if principal != expected {
        return Err((
            IdentityFailure::PrincipalMismatch,
            ClientError::rpc(format!("会话主体是 {principal}，不是预期的 {expected}")),
        ));
    }
    Ok(principal.to_owned())
}

fn apply_notification(
    state: &mut ViewState,
    notification: &ServerNotification,
    limit: u64,
    count_new: bool,
) -> bool {
    match notification {
        ServerNotification::AccountState(update) => {
            if let Some(account) = state
                .accounts
                .iter_mut()
                .find(|account| account.account == update.account)
            {
                *account = update.clone();
                true
            } else {
                false
            }
        }
        ServerNotification::MessageReceived(message) => {
            if !state
                .accounts
                .iter()
                .any(|account| account.account == message.account)
            {
                return false;
            }
            let existing = state.messages.iter().position(|candidate| {
                candidate.account == message.account && candidate.uid == message.uid
            });
            if let Some(index) = existing {
                state.messages.remove(index);
            } else if count_new {
                state.total_messages = state.total_messages.saturating_add(1);
            }
            state.messages.push(MessageSummary::from(message.as_ref()));
            state.messages.sort_by(|left, right| {
                right
                    .sort_at
                    .cmp(&left.sort_at)
                    .then_with(|| right.uid.cmp(&left.uid))
            });
            state.messages.truncate(limit as usize);
            true
        }
        // 由 `handle_incoming` 直接处理，从不进快照缓冲。
        ServerNotification::FrontendIntent { .. }
        | ServerNotification::AgentStopping
        | ServerNotification::LocalePreference { .. }
        | ServerNotification::ProxyPreference(_)
        | ServerNotification::TranslationProviders(_)
        | ServerNotification::MailboxChanged(_)
        | ServerNotification::MenuSnapshot(_)
        | ServerNotification::StreamLagged { .. }
        | ServerNotification::Unknown(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ConnectionHandle, MailMessage, ReconnectPolicy, TransportKind};
    use maild_client::Endpoint;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    fn test_options() -> ActorOptions {
        ActorOptions {
            initial_page_size: 10,
            fetch_initial_messages: true,
            request_timeout: Duration::from_millis(100),
            http_poll_interval: Duration::from_secs(1),
            reconnect: ReconnectPolicy {
                initial_delay: Duration::from_millis(100),
                max_delay: Duration::from_millis(200),
            },
            identity: None,
        }
    }

    fn test_actor() -> (
        Actor,
        mpsc::Sender<Command>,
        watch::Receiver<ViewState>,
        broadcast::Receiver<AppEvent>,
        watch::Sender<bool>,
    ) {
        let client = RpcClient::new(Endpoint::Http {
            url: "http://127.0.0.1:9/rpc".into(),
            token: "t".repeat(32),
        })
        .unwrap();
        let (commands_tx, commands_rx) = mpsc::channel(16);
        let state = ViewState::new(TransportKind::Unix);
        let (state_tx, state_rx) = watch::channel(state.clone());
        let (events_tx, events_rx) = broadcast::channel(16);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        (
            Actor {
                client: Arc::new(client),
                options: test_options(),
                commands: commands_rx,
                state_tx,
                events: events_tx,
                shutdown: shutdown_rx,
                state,
            },
            commands_tx,
            state_rx,
            events_rx,
            shutdown_tx,
        )
    }

    /// 假 daemon：只认 ADR-0030 决策 6 的握手。每条连接的首个方法都记进日志，
    /// 让测试能断言「reveal 走的是另一条短命连接」「长连接首帧是 authenticate」。
    #[cfg(unix)]
    mod identity_server {
        use super::*;
        use std::sync::Mutex;
        use tokio::net::UnixListener;

        #[derive(Clone, Copy, PartialEq, Eq)]
        pub enum Mode {
            Honest,
            /// revealPluginToken 回 -32602：包不在册。
            NotInstalled,
            /// whoami 回一个别的主体。
            WrongPrincipal,
        }

        pub struct Server {
            pub path: std::path::PathBuf,
            /// 每条连接按顺序收到的方法名。
            pub connections: Arc<Mutex<Vec<Vec<String>>>>,
            pub mode: Arc<Mutex<Mode>>,
            /// ADR-0048：`None` = 老 daemon，`getLocalePreference` 回 `-32601`。
            pub locale: Arc<Mutex<Option<Vec<String>>>>,
            _dir: tempfile::TempDir,
        }

        pub async fn start(mode: Mode) -> Server {
            start_with_locale(mode, None).await
        }

        pub async fn start_with_locale(mode: Mode, locale: Option<Vec<String>>) -> Server {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("s.sock");
            let listener = UnixListener::bind(&path).unwrap();
            let connections: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
            let mode = Arc::new(Mutex::new(mode));
            let locale = Arc::new(Mutex::new(locale));
            let log = connections.clone();
            let mode_ref = mode.clone();
            let locale_ref = locale.clone();
            tokio::spawn(async move {
                let issued: Arc<Mutex<Option<String>>> = Arc::default();
                let mut counter = 0_u64;
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        return;
                    };
                    counter += 1;
                    let index = {
                        let mut log = log.lock().unwrap();
                        log.push(Vec::new());
                        log.len() - 1
                    };
                    let log = log.clone();
                    let issued = issued.clone();
                    let mode = mode_ref.clone();
                    let locale = locale_ref.clone();
                    tokio::spawn(async move {
                        let (read, mut write) = tokio::io::split(stream);
                        let mut read = BufReader::new(read);
                        let mut authenticated = false;
                        loop {
                            let mut line = String::new();
                            if read.read_line(&mut line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let request: Value = serde_json::from_str(&line).unwrap();
                            let method = request["method"].as_str().unwrap().to_owned();
                            log.lock().unwrap()[index].push(method.clone());
                            let id = request["id"].clone();
                            let mode = *mode.lock().unwrap();
                            let current_locale = locale.lock().unwrap().clone();
                            let mut push = None;
                            let reply = match method.as_str() {
                                "getLocalePreference" if current_locale.is_some() => json!({
                                    "jsonrpc": "2.0", "id": id,
                                    "result": {
                                        "preference": {"mode": "system", "languages": []},
                                        "effective": current_locale,
                                        "persisted": true
                                    }
                                }),
                                // 真 daemon 的行为：应答之后向所有流式连接推送新的 effective。
                                "setLocalePreference" if current_locale.is_some() => {
                                    let languages = request["params"]["languages"].clone();
                                    let effective: Vec<String> =
                                        serde_json::from_value(languages).unwrap();
                                    *locale.lock().unwrap() = Some(effective.clone());
                                    push = Some(json!({
                                        "jsonrpc": "2.0",
                                        "method": "preferences/locale",
                                        "params": {"effective": effective}
                                    }));
                                    json!({"jsonrpc": "2.0", "id": id, "result": {
                                        "preference": {"mode": "explicit", "languages": effective},
                                        "effective": effective,
                                        "persisted": true
                                    }})
                                }
                                "revealPluginToken" if mode == Mode::NotInstalled => json!({
                                    "jsonrpc": "2.0", "id": id,
                                    "error": {"code": -32602, "message": "插件未安装或没有身份条目"}
                                }),
                                "revealPluginToken" => {
                                    let token = format!("tok-{counter}-{}", "x".repeat(32));
                                    *issued.lock().unwrap() = Some(token.clone());
                                    json!({"jsonrpc": "2.0", "id": id, "result": {"token": token}})
                                }
                                "authenticate" => {
                                    let ok = issued.lock().unwrap().as_deref()
                                        == request["params"]["token"].as_str();
                                    if ok {
                                        authenticated = true;
                                        json!({"jsonrpc": "2.0", "id": id, "result": {}})
                                    } else {
                                        json!({"jsonrpc": "2.0", "id": id,
                                               "error": {"code": -32014, "message": "凭证无效"}})
                                    }
                                }
                                "whoami" => {
                                    let principal = match (authenticated, mode) {
                                        (true, Mode::WrongPrincipal) => "frontend:org.other",
                                        (true, _) => "frontend:com.example.shell",
                                        (false, _) => "user",
                                    };
                                    json!({"jsonrpc": "2.0", "id": id, "result": {"principal": principal}})
                                }
                                "status" => json!({"jsonrpc": "2.0", "id": id,
                                    "result": {"version": "0.1.0", "accounts": [], "message_count": 0}}),
                                "listAccounts" => json!({"jsonrpc": "2.0", "id": id, "result": {"accounts": []}}),
                                "listMessageSummaries" => json!({"jsonrpc": "2.0", "id": id,
                                    "result": {"messages": [], "total": 0}}),
                                _ => json!({"jsonrpc": "2.0", "id": id,
                                    "error": {"code": -32601, "message": "method not found"}}),
                            };
                            for frame in std::iter::once(reply).chain(push) {
                                let mut bytes = serde_json::to_vec(&frame).unwrap();
                                bytes.push(b'\n');
                                if write.write_all(&bytes).await.is_err() {
                                    return;
                                }
                            }
                        }
                    });
                }
            });
            Server {
                path,
                connections,
                mode,
                locale,
                _dir: dir,
            }
        }
    }

    #[cfg(unix)]
    fn shell_options() -> ActorOptions {
        ActorOptions {
            identity: Some(crate::FrontendIdentity {
                frontend_id: "com.example.shell".into(),
            }),
            ..test_options()
        }
    }

    async fn wait_until(
        state: &mut watch::Receiver<ViewState>,
        mut predicate: impl FnMut(&ViewState) -> bool,
    ) -> ViewState {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if predicate(&state.borrow()) {
                    return state.borrow().clone();
                }
                state.changed().await.unwrap();
            }
        })
        .await
        .expect("状态未在 3s 内到达预期")
    }

    /// 兼容老 daemon（`-32601`）回退：首条连接探测 `bootstrapSession` 得 `-32601` 后立即关闭，
    /// 另开全新长连接执行 ADR-0030 决策 6 的 `revealPluginToken`（短命 user 连接）→ `authenticate` → `whoami`。
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn frontend_identity_binds_on_a_fresh_long_connection() {
        let server = identity_server::start(identity_server::Mode::Honest).await;
        let handle = ConnectionHandle::spawn(
            Endpoint::Unix {
                path: server.path.clone(),
            },
            shell_options(),
        )
        .unwrap();
        let mut state = handle.subscribe_state();
        let online = wait_until(&mut state, |s| s.phase == ConnectionPhase::Online).await;
        assert_eq!(online.principal.as_deref(), Some("frontend:com.example.shell"));
        assert_eq!(online.identity_failure, None);

        let connections = server.connections.lock().unwrap().clone();
        assert_eq!(
            connections.len(),
            3,
            "老 daemon -32601 回退应恰为 3 条连接（首条探测即关 + 短命 reveal + 全新 authenticate 长连接）: {connections:?}"
        );
        let probe = connections
            .iter()
            .find(|c| c.first().map(String::as_str) == Some("bootstrapSession"))
            .expect("首条连接探测 bootstrapSession 后应立即关闭");
        assert_eq!(probe, &vec!["bootstrapSession".to_string()]);
        let reveal = connections
            .iter()
            .find(|c| c.first().map(String::as_str) == Some("revealPluginToken"))
            .expect("有一条只做 reveal 的短命连接");
        assert_eq!(reveal, &vec!["revealPluginToken".to_string()]);
        let long = connections
            .iter()
            .find(|c| c.first().map(String::as_str) == Some("authenticate"))
            .expect("回退长连接必须在全新连接上以 authenticate 为首帧");
        assert_eq!(long[1], "whoami");
        assert!(long[2..].iter().any(|m| m == "status"));

        handle.shutdown().await.unwrap();
    }

    /// 包不在册：失败原因单独落 identity_failure（修复动作是安装，不是等网络），并按退避重试。
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn missing_frontend_package_is_reported_and_retried_until_installed() {
        let server = identity_server::start(identity_server::Mode::NotInstalled).await;
        let handle = ConnectionHandle::spawn(
            Endpoint::Unix {
                path: server.path.clone(),
            },
            shell_options(),
        )
        .unwrap();
        let mut state = handle.subscribe_state();
        let failed = wait_until(&mut state, |s| s.identity_failure.is_some()).await;
        assert!(
            failed.identity_failure.as_deref().unwrap().contains("未安装"),
            "{failed:?}"
        );
        assert_eq!(failed.principal, None);
        assert_eq!(failed.identity_failure_code, Some(IdentityFailure::NotInstalled));
        assert_ne!(failed.phase, ConnectionPhase::Online);

        // 第二次 reveal 到达 = 在退避重试，而不是放弃。
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let reveals = server
                    .connections
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|c| c.first().map(String::as_str) == Some("revealPluginToken"))
                    .count();
                if reveals >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("应持续重试 reveal");

        // 用户装好包：下一次重试即绑定成功，失败原因清空。
        *server.mode.lock().unwrap() = identity_server::Mode::Honest;
        let online = wait_until(&mut state, |s| s.phase == ConnectionPhase::Online).await;
        assert_eq!(online.identity_failure, None);
        assert_eq!(online.identity_failure_code, None, "成功绑定同时清空 code");
        assert_eq!(online.principal.as_deref(), Some("frontend:com.example.shell"));
        handle.shutdown().await.unwrap();
    }

    /// whoami 回报的主体不是自己：不接受一条身份可疑的连接。
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_mismatched_principal_is_refused() {
        let server = identity_server::start(identity_server::Mode::WrongPrincipal).await;
        let handle = ConnectionHandle::spawn(
            Endpoint::Unix {
                path: server.path.clone(),
            },
            shell_options(),
        )
        .unwrap();
        let mut state = handle.subscribe_state();
        let failed = wait_until(&mut state, |s| s.identity_failure.is_some()).await;
        assert!(failed.identity_failure.as_deref().unwrap().contains("frontend:org.other"));
        assert_eq!(failed.identity_failure_code, Some(IdentityFailure::PrincipalMismatch));
        assert_eq!(failed.principal, None);
        handle.shutdown().await.unwrap();
    }

    /// 不声明身份的消费者（旧桌面壳、Menu）行为零变化：没有 reveal，没有 authenticate。
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn consumers_without_identity_still_connect_as_user() {
        let server = identity_server::start(identity_server::Mode::Honest).await;
        let handle = ConnectionHandle::spawn(
            Endpoint::Unix {
                path: server.path.clone(),
            },
            test_options(),
        )
        .unwrap();
        let mut state = handle.subscribe_state();
        let online = wait_until(&mut state, |s| s.phase == ConnectionPhase::Online).await;
        assert_eq!(online.principal, None);
        let connections = server.connections.lock().unwrap().clone();
        assert_eq!(connections.len(), 1);
        assert!(!connections[0].iter().any(|m| m == "authenticate" || m == "revealPluginToken"));
        handle.shutdown().await.unwrap();
    }

    /// ADR-0048：每条新连接的首个快照带上 `getLocalePreference`；之后 `preferences/locale` 推送
    /// 即时更新 `locale` 并广播事件。
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn locale_preference_is_fetched_on_connect_and_follows_pushes() {
        let server = identity_server::start_with_locale(
            identity_server::Mode::Honest,
            Some(vec!["zh-Hans-CN".into(), "en-US".into()]),
        )
        .await;
        let handle = ConnectionHandle::spawn(
            Endpoint::Unix {
                path: server.path.clone(),
            },
            shell_options(),
        )
        .unwrap();
        let mut events = handle.subscribe_events();
        let mut state = handle.subscribe_state();
        let online = wait_until(&mut state, |s| s.phase == ConnectionPhase::Online).await;
        assert_eq!(
            online.locale,
            Some(vec!["zh-Hans-CN".to_string(), "en-US".to_string()])
        );
        let connections = server.connections.lock().unwrap().clone();
        let long = connections
            .iter()
            .find(|c| c.first().map(String::as_str) == Some("authenticate"))
            .unwrap();
        assert!(long.iter().any(|m| m == "getLocalePreference"), "{long:?}");

        handle
            .request(
                "setLocalePreference",
                json!({ "mode": "explicit", "languages": ["en"] }),
            )
            .await
            .unwrap();
        let switched = wait_until(&mut state, |s| {
            s.locale.as_deref() == Some(&["en".to_string()])
        })
        .await;
        assert_eq!(
            switched.phase,
            ConnectionPhase::Online,
            "推送不触发重新同步"
        );
        assert_eq!(
            server.locale.lock().unwrap().clone(),
            Some(vec!["en".to_string()])
        );
        let event = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let AppEvent::Notification(ServerNotification::LocalePreference { effective }) =
                    events.recv().await.unwrap()
                {
                    return effective;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(event, vec!["en".to_string()]);
        handle.shutdown().await.unwrap();
    }

    /// 老 daemon（`-32601`）：连接照常上线，`locale` 保持 `None`，界面停在基础语言。
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn an_old_daemon_without_locale_preference_leaves_locale_unset() {
        let server = identity_server::start(identity_server::Mode::Honest).await;
        let handle = ConnectionHandle::spawn(
            Endpoint::Unix {
                path: server.path.clone(),
            },
            shell_options(),
        )
        .unwrap();
        let mut state = handle.subscribe_state();
        let online = wait_until(&mut state, |s| s.phase == ConnectionPhase::Online).await;
        assert_eq!(online.locale, None);
        assert!(!online.partial_snapshot, "缺少语言偏好不算部分快照");
        assert_eq!(online.last_error, None);
        handle.shutdown().await.unwrap();
    }

    #[test]
    fn locale_results_update_clear_or_keep_the_preference() {
        let rpc = |code| ClientError {
            kind: ErrorKind::Rpc,
            message: "x".into(),
            rpc_code: Some(code),
            rpc_data: None,
        };
        let mut state = ViewState::new(TransportKind::Unix);
        apply_locale_result(
            &mut state,
            Ok(json!({
                "preference": { "mode": "explicit", "languages": ["en"] },
                "effective": ["en"],
                "persisted": true
            })),
        );
        assert_eq!(state.locale, Some(vec!["en".to_string()]));
        // 抖动与坏应答不把界面语言打回默认。
        apply_locale_result(
            &mut state,
            Err(ClientError::connection("JSON-RPC 请求超时")),
        );
        apply_locale_result(&mut state, Err(rpc(-32603)));
        apply_locale_result(&mut state, Ok(json!({ "effective": [] })));
        apply_locale_result(&mut state, Ok(json!({ "effective": "en" })));
        apply_locale_result(
            &mut state,
            Ok(json!({ "effective": ["x".repeat(MAX_LOCALE_TAG_BYTES + 1)] })),
        );
        assert_eq!(state.locale, Some(vec!["en".to_string()]));
        // daemon 不提供该方法：老 daemon 的 -32601，或其授权表对前端主体 fail-closed 的 -32016。
        for code in [-32601, -32016] {
            state.locale = Some(vec!["en".into()]);
            apply_locale_result(&mut state, Err(rpc(code)));
            assert_eq!(state.locale, None, "{code}");
        }
    }

    #[test]
    fn locale_push_applies_immediately_and_wins_over_the_snapshot_reply() {
        let (mut actor, _commands, state, mut events, _shutdown) = test_actor();
        let push = |effective: &[&str]| {
            IncomingRaw::Notification(maild_client::Notification {
                method: maild_client::LOCALE_PREFERENCE_NOTIFICATION.into(),
                params: json!({ "effective": effective }),
            })
        };
        let mut pending = BTreeMap::new();
        let mut snapshot = Some(page_out_snapshot());
        let mut synchronized = false;

        actor
            .handle_incoming(
                push(&["en-GB"]),
                &mut pending,
                &mut snapshot,
                &mut synchronized,
                true,
            )
            .unwrap();
        let first = state.borrow().clone();
        assert_eq!(first.locale, Some(vec!["en-GB".to_string()]));
        assert!(matches!(
            events.try_recv(),
            Ok(AppEvent::Notification(ServerNotification::LocalePreference { effective }))
                if effective == ["en-GB"]
        ));
        let tracker = snapshot.as_ref().unwrap();
        assert!(tracker.locale_pushed);
        assert_eq!(tracker.buffered.len(), 1, "推送不进快照缓冲");

        // 同一列表重复推送：不重复发布状态。
        actor
            .handle_incoming(
                push(&["en-GB"]),
                &mut pending,
                &mut snapshot,
                &mut synchronized,
                true,
            )
            .unwrap();
        assert_eq!(state.borrow().revision, first.revision);

        // 快照里的应答（zh-Hans-CN）早于推送，收尾时不覆盖。
        actor.finish_snapshot(&mut snapshot, false, true).unwrap();
        assert_eq!(actor.state.locale, Some(vec!["en-GB".to_string()]));

        // 形状不对的推送是协议错误，与其他通知一致。
        assert!(actor
            .handle_incoming(
                push(&[]),
                &mut pending,
                &mut snapshot,
                &mut synchronized,
                true
            )
            .is_err());
    }

    #[test]
    fn agent_stopping_requests_shutdown_once_without_entering_the_snapshot_buffer() {
        let (mut actor, _commands, state, mut events, _shutdown) = test_actor();
        let stopping = || {
            IncomingRaw::Notification(maild_client::Notification {
                method: "agent/stopping".into(),
                params: json!({}),
            })
        };
        let mut pending = BTreeMap::new();
        // 同步进行中：验证停机信号即时生效且不进缓冲。
        let mut snapshot = Some(SnapshotTracker::new());
        let mut synchronized = false;
        assert!(!state.borrow().shutdown_requested);

        actor
            .handle_incoming(
                stopping(),
                &mut pending,
                &mut snapshot,
                &mut synchronized,
                true,
            )
            .unwrap();
        let first = state.borrow().clone();
        assert!(first.shutdown_requested);
        assert!(matches!(
            events.try_recv(),
            Ok(AppEvent::Notification(ServerNotification::AgentStopping))
        ));
        assert!(
            snapshot.as_ref().unwrap().buffered.is_empty(),
            "停机信号不进快照缓冲，快照收尾不会重放"
        );

        actor
            .handle_incoming(
                stopping(),
                &mut pending,
                &mut snapshot,
                &mut synchronized,
                true,
            )
            .unwrap();
        assert_eq!(state.borrow().revision, first.revision, "重复帧不再发布");
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn notification_reducer_deduplicates_and_caps_messages() {
        let mut state = ViewState::new(TransportKind::Unix);
        state.accounts.push(crate::AccountState {
            account: "personal".into(),
            state: "online".into(),
            detail: String::new(),
            ..Default::default()
        });
        state.total_messages = 4;
        for uid in ["1", "2", "3"] {
            let at = uid.parse().unwrap();
            apply_notification(
                &mut state,
                &ServerNotification::MessageReceived(Box::new(MailMessage {
                    account: "personal".into(),
                    uid: uid.into(),
                    sender: "sender@example.com".into(),
                    recipient: String::new(),
                    subject: uid.into(),
                    body: String::new(),
                    received_at: at,
                    sort_at: at,
                    ..Default::default()
                })),
                2,
                true,
            );
        }
        assert_eq!(state.messages.len(), 2);
        assert_eq!(state.messages[0].uid, "3");
        assert_eq!(state.total_messages, 7);

        let duplicate = state.messages[0].clone();
        apply_notification(
            &mut state,
            &ServerNotification::MessageReceived(Box::new(MailMessage {
                account: duplicate.account,
                uid: duplicate.uid,
                sender: duplicate.sender,
                recipient: String::new(),
                subject: duplicate.subject,
                body: String::new(),
                received_at: duplicate.received_at,
                sort_at: duplicate.sort_at,
                ..Default::default()
            })),
            2,
            true,
        );
        assert_eq!(state.total_messages, 7);

        // Historical sync mail observed later (`received_at` = 999) with an older `sort_at`
        // must NOT jump ahead of newer `sort_at` mail.
        apply_notification(
            &mut state,
            &ServerNotification::MessageReceived(Box::new(MailMessage {
                account: "personal".into(),
                uid: "99".into(),
                sender: "sender@example.com".into(),
                recipient: String::new(),
                subject: "historical".into(),
                body: String::new(),
                received_at: 999,
                sort_at: 1,
                ..Default::default()
            })),
            3,
            true,
        );
        assert_eq!(
            state
                .messages
                .iter()
                .map(|m| m.uid.as_str())
                .collect::<Vec<_>>(),
            vec!["3", "2", "99"]
        );

        assert!(!apply_notification(
            &mut state,
            &ServerNotification::AccountState(crate::AccountState {
                account: "unknown".into(),
                state: "online".into(),
                detail: String::new(),
                ..Default::default()
            }),
            2,
            true,
        ));
        assert_eq!(state.accounts.len(), 1);

        let oversized_page = crate::MessageSummariesResult {
            messages: (0..3)
                .map(|index| MessageSummary {
                    account: "personal".into(),
                    uid: index.to_string(),
                    sender: "sender@example.com".into(),
                    recipient: String::new(),
                    subject: "subject".into(),
                    received_at: index,
                    ..Default::default()
                })
                .collect(),
            total: 3,
            ..Default::default()
        };
        assert!(validate_messages(&oversized_page, 2).is_err());

        let mut oversized_subject = oversized_page;
        oversized_subject.messages.truncate(1);
        oversized_subject.messages[0].subject = "x".repeat(MAX_NOTIFICATION_TEXT_BYTES + 1);
        assert!(validate_messages(&oversized_subject, 2).is_err());

        let mut invalid_total = oversized_subject;
        invalid_total.total = 0;
        assert!(validate_messages(&invalid_total, 2).is_err());

        let invalid_status = crate::StatusResult {
            version: "0.1.0".into(),
            accounts: Vec::new(),
            message_count: -1,
            runtime: None,
        };
        assert!(validate_status(&invalid_status).is_err());
    }

    #[test]
    fn snapshot_notification_buffer_is_bounded_and_marks_refresh() {
        let mut snapshot = SnapshotTracker::new();
        for index in 0..=MAX_BUFFERED_NOTIFICATIONS {
            snapshot.buffer(ServerNotification::AccountState(crate::AccountState {
                account: format!("account-{index}"),
                state: "online".into(),
                detail: String::new(),
                ..Default::default()
            }));
        }
        assert_eq!(snapshot.buffered.len(), MAX_BUFFERED_NOTIFICATIONS);
        assert!(snapshot.buffered_bytes <= MAX_BUFFERED_NOTIFICATION_BYTES);
        assert!(snapshot.overflowed);

        let mut byte_bounded = SnapshotTracker::new();
        for index in 0..40 {
            byte_bounded.buffer(ServerNotification::MessageReceived(Box::new(MailMessage {
                account: "personal".into(),
                uid: index.to_string(),
                sender: "sender@example.com".into(),
                recipient: String::new(),
                subject: "subject".into(),
                body: "x".repeat(MAX_NOTIFICATION_BODY_BYTES),
                received_at: index,
                ..Default::default()
            })));
        }
        assert!(byte_bounded.buffered_bytes <= MAX_BUFFERED_NOTIFICATION_BYTES);
        assert!(byte_bounded.overflowed);

        let oversized = ServerNotification::MessageReceived(Box::new(MailMessage {
            account: "personal".into(),
            uid: "1".into(),
            sender: "sender@example.com".into(),
            recipient: String::new(),
            subject: "subject".into(),
            body: "x".repeat(MAX_NOTIFICATION_BODY_BYTES + 1),
            received_at: 1,
            ..Default::default()
        }));
        assert!(validate_notification(&oversized).is_err());
    }

    #[test]
    fn snapshot_page_out_notification_does_not_double_count_total() {
        let (mut actor, _commands, _state, _events, _shutdown) = test_actor();
        let mut snapshot = Some(page_out_snapshot());

        let outcome = actor.finish_snapshot(&mut snapshot, true, false).unwrap();
        assert!(outcome.follow_up);
        assert_eq!(actor.state.total_messages, 10);
        assert!(actor
            .state
            .messages
            .iter()
            .any(|message| message.uid == "page-out"));
        assert_eq!(actor.state.phase, ConnectionPhase::Synchronizing);
    }

    #[test]
    fn automatic_follow_up_is_bounded_and_keeps_refresh_waiter() {
        let (mut actor, _commands, _state, _events, _shutdown) = test_actor();
        let (reply_tx, mut reply_rx) = oneshot::channel();
        let mut first = page_out_snapshot();
        first.waiters.push(reply_tx);
        let mut snapshot = Some(first);

        let first = actor.finish_snapshot(&mut snapshot, true, false).unwrap();
        assert!(first.follow_up);
        assert!(matches!(
            reply_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));

        let mut second = page_out_snapshot();
        second.waiters = first.waiters;
        snapshot = Some(second);
        let second = actor.finish_snapshot(&mut snapshot, false, false).unwrap();
        assert!(!second.follow_up);
        assert!(matches!(reply_rx.try_recv(), Ok(Err(_))));
        assert_eq!(actor.state.phase, ConnectionPhase::Online);
        assert!(actor.state.partial_snapshot);
    }

    fn page_out_snapshot() -> SnapshotTracker {
        let mut tracker = SnapshotTracker::new();
        tracker.status = Some(Ok(json!({
            "version": "0.1.0",
            "accounts": [{ "account": "personal", "state": "online", "detail": "" }],
            "message_count": 10
        })));
        tracker.accounts = Some(Ok(json!({
            "accounts": [{ "account": "personal", "state": "online", "detail": "" }]
        })));
        tracker.messages = Some(Ok(json!({
            "messages": [{
                "account": "personal",
                "uid": "newest",
                "sender": "sender@example.com",
                "subject": "newest",
                "body": "preview",
                "received_at": 10,
                "sort_at": 10
            }],
            "total": 10
        })));
        tracker.buffer(ServerNotification::MessageReceived(Box::new(MailMessage {
            account: "personal".into(),
            uid: "page-out".into(),
            sender: "sender@example.com".into(),
            recipient: String::new(),
            subject: "older".into(),
            body: "preview".into(),
            received_at: 9,
            sort_at: 9,
            ..Default::default()
        })));
        tracker.locale = Some(Ok(json!({
            "preference": { "mode": "system", "languages": [] },
            "effective": ["zh-Hans-CN"],
            "persisted": true
        })));
        tracker
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ipc_refresh_waiter_completes_after_snapshot_is_applied() {
        let (client, _server) = tokio::io::duplex(16 * 1024);
        let (_reader, mut writer) = StreamConnection::from_stream(client).into_split();
        let (mut actor, _commands, _state, _events, _shutdown) = test_actor();
        let mut pending = BTreeMap::new();
        let mut snapshot = None;
        let (reply_tx, mut reply_rx) = oneshot::channel();
        actor
            .start_snapshot(
                &mut writer,
                &mut pending,
                &mut snapshot,
                Some(Instant::now() + Duration::from_secs(1)),
                vec![reply_tx],
            )
            .await
            .unwrap();
        assert!(matches!(
            reply_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));

        {
            let tracker = snapshot.as_mut().unwrap();
            tracker.record(
                SnapshotPart::Status,
                Ok(json!({ "version": "0.1.0", "accounts": [], "message_count": 0 })),
            );
            tracker.record(SnapshotPart::Accounts, Ok(json!({ "accounts": [] })));
            tracker.record(
                SnapshotPart::Messages,
                Ok(json!({ "messages": [], "total": 0 })),
            );
            assert!(!tracker.is_complete(), "语言偏好也是快照的一部分");
            tracker.record(
                SnapshotPart::Locale,
                Err(ClientError {
                    kind: ErrorKind::Rpc,
                    message: "method not found".into(),
                    rpc_code: Some(-32601),
                    rpc_data: None,
                }),
            );
        }
        assert!(
            !actor
                .finish_snapshot(&mut snapshot, true, false)
                .unwrap()
                .follow_up
        );
        reply_rx.await.unwrap().unwrap();
        assert_eq!(actor.state.phase, ConnectionPhase::Online);
        assert_eq!(
            actor.state.locale, None,
            "老 daemon：不提供偏好，前端回落基础语言"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ipc_session_reconciles_notifications_and_fails_pending_on_disconnect() {
        let (client, server) = tokio::io::duplex(16 * 1024);
        let (mut actor, commands, mut state_rx, mut events, _shutdown) = test_actor();
        let session = tokio::spawn(async move {
            actor
                .run_ipc_session(StreamConnection::from_stream(client))
                .await
        });
        let fake_server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(server);
            let mut read = BufReader::new(read);
            let mut requests = BTreeMap::new();
            for _ in 0..SNAPSHOT_REQUESTS {
                let mut line = String::new();
                read.read_line(&mut line).await.unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                requests.insert(
                    request["method"].as_str().unwrap().to_owned(),
                    request["id"].clone(),
                );
            }
            let message = json!({
                "account": "personal",
                "uid": "7",
                "sender": "sender@example.com",
                "subject": "hello",
                "body": "preview",
                "received_at": 7
            });
            write.write_all(
                format!("{{\"jsonrpc\":\"2.0\",\"method\":\"message/received\",\"params\":{message}}}\n").as_bytes()
            ).await.unwrap();
            write.write_all(
                format!("{{\"jsonrpc\":\"2.0\",\"result\":{{\"messages\":[{message}],\"total\":1}},\"id\":{}}}\n", requests["listMessageSummaries"]).as_bytes()
            ).await.unwrap();
            write.write_all(
                format!("{{\"jsonrpc\":\"2.0\",\"result\":{{\"preference\":{{\"mode\":\"explicit\",\"languages\":[\"en\"]}},\"effective\":[\"en\"],\"persisted\":true}},\"id\":{}}}\n", requests["getLocalePreference"]).as_bytes()
            ).await.unwrap();
            write.write_all(
                format!("{{\"jsonrpc\":\"2.0\",\"result\":{{\"version\":\"0.1.0\",\"accounts\":[],\"message_count\":1}},\"id\":{}}}\n", requests["status"]).as_bytes()
            ).await.unwrap();
            write
                .write_all(
                    format!(
                        "{{\"jsonrpc\":\"2.0\",\"result\":{{\"accounts\":[{{\"account\":\"personal\",\"state\":\"online\",\"detail\":\"\"}}]}},\"id\":{}}}\n",
                        requests["listAccounts"]
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let mut line = String::new();
            read.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            write
                .write_all(
                    format!(
                        "{{\"jsonrpc\":\"2.0\",\"result\":{{\"ok\":true}},\"id\":{}}}\n",
                        request["id"]
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            line.clear();
            read.read_line(&mut line).await.unwrap();
        });

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if state_rx.borrow().phase == ConnectionPhase::Online {
                    break;
                }
                state_rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(state_rx.borrow().messages.len(), 1);
        assert_eq!(state_rx.borrow().total_messages, 1);
        assert_eq!(state_rx.borrow().locale, Some(vec!["en".to_string()]));
        assert!(matches!(
            events.recv().await.unwrap(),
            AppEvent::Notification(ServerNotification::MessageReceived(message)) if message.uid == "7"
        ));

        let (expired_tx, expired_rx) = oneshot::channel();
        commands
            .send(Command::Request {
                method: "status".into(),
                params: json!({}),
                deadline: Instant::now() - Duration::from_millis(1),
                reply: expired_tx,
            })
            .await
            .unwrap();
        assert!(expired_rx
            .await
            .unwrap()
            .unwrap_err()
            .message
            .contains("超时"));

        let (reply_tx, reply_rx) = oneshot::channel();
        commands
            .send(Command::Request {
                method: "send".into(),
                params: json!({}),
                deadline: Instant::now() + Duration::from_secs(1),
                reply: reply_tx,
            })
            .await
            .unwrap();
        assert_eq!(reply_rx.await.unwrap().unwrap()["ok"], true);

        let (reply_tx, reply_rx) = oneshot::channel();
        commands
            .send(Command::Request {
                method: "status".into(),
                params: json!({}),
                deadline: Instant::now() + Duration::from_secs(1),
                reply: reply_tx,
            })
            .await
            .unwrap();
        fake_server.await.unwrap();
        let error = reply_rx.await.unwrap().unwrap_err();
        assert_eq!(error.kind, ErrorKind::Connection);
        assert!(error.message.contains("关闭"));
        assert!(matches!(
            session.await.unwrap(),
            SessionExit::Disconnected {
                synchronized: true,
                ..
            }
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn http_actor_retries_then_polls_a_fresh_snapshot() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut successful_requests = 0_u64;
            for request_index in 0..7 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_http_json(&mut stream).await;
                if request_index == 0 {
                    stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                    continue;
                }
                successful_requests += 1;
                let round = if successful_requests <= 3 { 1 } else { 2 };
                let result = match request["method"].as_str().unwrap() {
                    "status" => {
                        json!({ "version": "0.1.0", "accounts": [], "message_count": round })
                    }
                    "listAccounts" => json!({ "accounts": [] }),
                    "listMessageSummaries" => json!({ "messages": [], "total": round }),
                    method => panic!("unexpected method {method}"),
                };
                let body =
                    json!({ "jsonrpc": "2.0", "result": result, "id": request["id"] }).to_string();
                stream.write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()
                ).await.unwrap();
            }
        });
        let handle = ConnectionHandle::spawn(
            Endpoint::Http {
                url: format!("http://{address}/rpc"),
                token: "t".repeat(32),
            },
            test_options(),
        )
        .unwrap();
        let mut states = handle.subscribe_state();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let state = states.borrow().clone();
                if state.phase == ConnectionPhase::Online && state.total_messages == 2 {
                    break;
                }
                states.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert!(states.borrow().revision >= 5);
        assert_eq!(states.borrow().connection_epoch, 1);
        handle.shutdown().await.unwrap();
        assert_eq!(handle.state().phase, ConnectionPhase::Stopped);
        server.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn http_reconnect_increments_connection_epoch() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for request_index in 0..7 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_http_json(&mut stream).await;
                if request_index == 3 {
                    stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                    continue;
                }
                let recovered = request_index >= 4;
                let result = match request["method"].as_str().unwrap() {
                    "status" => json!({
                        "version": "0.1.0",
                        "accounts": [],
                        "message_count": if recovered { 2 } else { 1 }
                    }),
                    "listAccounts" => json!({ "accounts": [] }),
                    "listMessageSummaries" => json!({
                        "messages": [],
                        "total": if recovered { 2 } else { 1 }
                    }),
                    method => panic!("unexpected method {method}"),
                };
                write_http_result(&mut stream, &request, result).await;
            }
        });
        let handle = ConnectionHandle::spawn(
            Endpoint::Http {
                url: format!("http://{address}/rpc"),
                token: "t".repeat(32),
            },
            test_options(),
        )
        .unwrap();
        let mut states = handle.subscribe_state();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let state = states.borrow().clone();
                if state.phase == ConnectionPhase::Online
                    && state.connection_epoch == 2
                    && state.total_messages == 2
                {
                    break;
                }
                states.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        handle.shutdown().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn http_snapshot_stays_online_when_optional_services_fail() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_http_json(&mut stream).await;
                let response = match request["method"].as_str().unwrap() {
                    "status" => json!({
                        "jsonrpc": "2.0",
                        "result": {
                            "version": "0.1.0",
                            "accounts": [{ "account": "personal", "state": "offline", "detail": "" }],
                            "message_count": 3
                        },
                        "id": request["id"]
                    }),
                    "listAccounts" | "listMessageSummaries" => json!({
                        "jsonrpc": "2.0",
                        "error": { "code": -32001, "message": "service unavailable" },
                        "id": request["id"]
                    }),
                    method => panic!("unexpected method {method}"),
                };
                let body = response.to_string();
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        let handle = ConnectionHandle::spawn(
            Endpoint::Http {
                url: format!("http://{address}/rpc"),
                token: "t".repeat(32),
            },
            ActorOptions {
                http_poll_interval: Duration::from_secs(60),
                ..test_options()
            },
        )
        .unwrap();
        let mut states = handle.subscribe_state();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if states.borrow().phase == ConnectionPhase::Online {
                    break;
                }
                states.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let state = states.borrow().clone();
        assert!(state.partial_snapshot);
        assert_eq!(state.accounts.len(), 1);
        assert_eq!(state.total_messages, 3);
        assert!(state.last_error.unwrap().contains("service unavailable"));
        handle.shutdown().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn http_connection_failure_after_status_enters_retry() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_http_json(&mut stream).await;
            assert_eq!(request["method"], "status");
            write_http_result(
                &mut stream,
                &request,
                json!({ "version": "0.1.0", "accounts": [], "message_count": 0 }),
            )
            .await;
        });
        let handle = ConnectionHandle::spawn(
            Endpoint::Http {
                url: format!("http://{address}/rpc"),
                token: "t".repeat(32),
            },
            ActorOptions {
                http_poll_interval: Duration::from_secs(60),
                ..test_options()
            },
        )
        .unwrap();
        let mut states = handle.subscribe_state();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if matches!(states.borrow().phase, ConnectionPhase::RetryWaiting { .. }) {
                    break;
                }
                states.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_ne!(states.borrow().phase, ConnectionPhase::Online);
        handle.shutdown().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shutdown_cancels_stalled_http_snapshot() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_http_json(&mut stream).await;
            let _ = accepted_tx.send(());
            std::future::pending::<()>().await;
        });
        let handle = ConnectionHandle::spawn(
            Endpoint::Http {
                url: format!("http://{address}/rpc"),
                token: "t".repeat(32),
            },
            ActorOptions {
                request_timeout: Duration::from_secs(2),
                http_poll_interval: Duration::from_secs(60),
                ..test_options()
            },
        )
        .unwrap();
        accepted_rx.await.unwrap();
        tokio::time::timeout(Duration::from_millis(100), handle.shutdown())
            .await
            .expect("shutdown should preempt the stalled HTTP request")
            .unwrap();
        assert_eq!(handle.state().phase, ConnectionPhase::Stopped);
        server.abort();
    }

    async fn read_http_json(stream: &mut tokio::net::TcpStream) -> Value {
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; 1024];
        let header_end = loop {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0);
            bytes.extend_from_slice(&chunk[..read]);
            if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let headers = String::from_utf8_lossy(&bytes[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap();
        while bytes.len() < header_end + content_length {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0);
            bytes.extend_from_slice(&chunk[..read]);
        }
        serde_json::from_slice(&bytes[header_end..header_end + content_length]).unwrap()
    }

    #[test]
    fn proxy_preference_push_strips_secrets_and_broadcasts_immediately() {
        let (mut actor, _cmd_tx, _state_rx, mut events, _shutdown) = test_actor();
        let mut pending = BTreeMap::new();
        let mut snapshot = Some(SnapshotTracker::new());
        let mut synchronized = false;

        let notification = maild_client::Notification {
            method: maild_client::PROXY_PREFERENCE_NOTIFICATION.into(),
            params: json!({
                "config": {
                    "mode": "custom",
                    "custom": {
                        "protocol": "socks5h",
                        "host": "127.0.0.1",
                        "port": 7890,
                        "username": "alice",
                        "password": "must-never-leak-through-actor",
                        "bypass": ["*.local"]
                    }
                },
                "has_password": true,
                "effective_system": {
                    "http": {
                        "protocol": "http",
                        "host": "127.0.0.1",
                        "port": 8080,
                        "username": "sys",
                        "password": "sys-secret-must-be-stripped"
                    },
                    "bypass": [],
                    "exclude_simple_hostnames": false,
                    "source": "env"
                },
                "persisted": true,
                "generation": 4
            }),
        };

        let follow_up = actor
            .handle_incoming(
                IncomingRaw::Notification(notification),
                &mut pending,
                &mut snapshot,
                &mut synchronized,
                true,
            )
            .unwrap();
        assert!(follow_up.is_none());
        assert!(
            snapshot.as_ref().unwrap().buffered.is_empty(),
            "preferences/proxy 不应进入快照缓冲"
        );

        let AppEvent::Notification(ServerNotification::ProxyPreference(event)) =
            events.try_recv().unwrap()
        else {
            panic!("expected ProxyPreference event");
        };
        assert_eq!(event.generation, 4);
        assert!(event.has_password);
        assert_eq!(event.config.custom.as_ref().unwrap().password, None);
        assert_eq!(
            event.effective_system.http.as_ref().unwrap().password,
            None
        );
        let serialized = serde_json::to_string(&event).unwrap();
        assert!(!serialized.contains("must-never-leak-through-actor"));
        assert!(!serialized.contains("sys-secret-must-be-stripped"));
    }

    #[test]
    fn translation_providers_notification_forwards_directly_without_buffering() {
        let client = RpcClient::new(Endpoint::Http {
            url: "http://127.0.0.1:7394/rpc".into(),
            token: "t".repeat(32),
        })
        .unwrap();
        let (_cmd_tx, cmd_rx) = mpsc::channel(4);
        let (state_tx, _state_rx) = watch::channel(ViewState::new(TransportKind::Unix));
        let (event_tx, mut events) = broadcast::channel(8);
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut actor = Actor {
            client: Arc::new(client),
            options: test_options(),
            commands: cmd_rx,
            state_tx,
            events: event_tx,
            shutdown: shutdown_rx,
            state: ViewState::new(TransportKind::Unix),
        };
        let mut pending = BTreeMap::new();
        let mut snapshot = Some(SnapshotTracker::new());
        let mut synchronized = false;

        let notification = maild_client::Notification {
            method: maild_client::TRANSLATION_PROVIDERS_NOTIFICATION.into(),
            params: json!({
                "generation": 7,
                "providers": [{
                    "id": "org.example.translator",
                    "name": "Example Translator",
                    "version": "1.0.0",
                    "lifecycle": "supervised",
                    "enabled": true,
                    "state": "running",
                    "has_ui": false,
                    "registered": true,
                    "generation": 3,
                    "supported_languages": ["en", "zh-Hans"],
                    "max_batch_items": 16,
                    "max_batch_chars": 12000,
                    "max_concurrency": 2,
                    "supports_cancel": true,
                    "variant_revision": "demo-v1"
                }]
            }),
        };

        let follow_up = actor
            .handle_incoming(
                IncomingRaw::Notification(notification),
                &mut pending,
                &mut snapshot,
                &mut synchronized,
                true,
            )
            .unwrap();
        assert!(follow_up.is_none());
        assert!(
            snapshot.as_ref().unwrap().buffered.is_empty(),
            "translation/providers 不应进入快照缓冲"
        );

        let AppEvent::Notification(ServerNotification::TranslationProviders(event)) =
            events.try_recv().unwrap()
        else {
            panic!("expected TranslationProviders event");
        };
        assert_eq!(event.generation, 7);
        assert_eq!(event.providers.len(), 1);
        assert_eq!(event.providers[0].id, "org.example.translator");
        assert_eq!(event.providers[0].generation, 3);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn proxy_rpc_returns_method_not_found_on_old_daemon() {
        let server = identity_server::start(identity_server::Mode::Honest).await;
        let handle = ConnectionHandle::spawn(
            Endpoint::Unix {
                path: server.path.clone(),
            },
            shell_options(),
        )
        .unwrap();
        let mut state = handle.subscribe_state();
        wait_until(&mut state, |s| s.phase == ConnectionPhase::Online).await;
        let err = handle.proxy_config().await.unwrap_err();
        assert_eq!(err.rpc_code, Some(-32601));
        handle.shutdown().await.unwrap();
    }

    async fn write_http_result(stream: &mut tokio::net::TcpStream, request: &Value, result: Value) {
        let body = json!({ "jsonrpc": "2.0", "result": result, "id": request["id"] }).to_string();
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn idle_ipc_actor_incurs_zero_timer_wakeups_and_fires_pending_deadlines_promptly() {
        let client = RpcClient::new(Endpoint::Http {
            url: "http://127.0.0.1:7394/rpc".into(),
            token: "t".repeat(32),
        })
        .unwrap();
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let (state_tx, mut state_rx) = watch::channel(ViewState::new(TransportKind::Unix));
        let (event_tx, _events) = broadcast::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut options = test_options();
        options.request_timeout = Duration::from_millis(150);
        let mut actor = Actor {
            client: Arc::new(client),
            options,
            commands: cmd_rx,
            state_tx,
            events: event_tx,
            shutdown: shutdown_rx,
            state: ViewState::new(TransportKind::Unix),
        };
        let (server, client_stream) = tokio::io::duplex(64 * 1024);
        let (srv_read, mut srv_write) = tokio::io::split(server);
        let mut srv_lines = tokio::io::BufReader::new(srv_read).lines();

        // 模拟服务端：仅回复初始 4 条快照请求；后续用户请求有意静默不回以测试超时精准触发。
        let server_task = tokio::spawn(async move {
            while let Ok(Some(line)) = srv_lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or("");
                let result = match method {
                    "status" => json!({"version": "0.1.0", "accounts": [], "message_count": 0}),
                    "listAccounts" => json!({"accounts": []}),
                    "listMessageSummaries" => json!({"messages": [], "total": 0}),
                    "getLocalePreference" => json!({"effective": ["zh-Hans"]}),
                    _ => continue,
                };
                let resp = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                srv_write.write_all(resp.as_bytes()).await.unwrap();
                srv_write.write_all(b"\n").await.unwrap();
                srv_write.flush().await.unwrap();
            }
        });

        let session_task = tokio::spawn(async move {
            actor
                .run_ipc_session(StreamConnection::from_stream(client_stream))
                .await
        });

        // 等快照全部完成，此时 pending 为空。
        wait_until(&mut state_rx, |s| s.phase == ConnectionPhase::Online).await;
        tokio::task::yield_now().await;

        TEST_DEADLINE_WAKEUPS.store(0, std::sync::atomic::Ordering::SeqCst);
        // 空闲静置 350ms（旧 100ms 固定 tick 会唤醒 3-4 次）：必须是严格的 0 Hz（零定时唤醒）。
        tokio::time::sleep(Duration::from_millis(350)).await;
        assert_eq!(
            TEST_DEADLINE_WAKEUPS.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "pending 为空时 IPC actor 空闲期间必须为 0 次定时唤醒"
        );

        // 发送一个 150ms 超时的挂起请求：必须按 deadline 精准超时且只触发 1 次唤醒。
        let (reply_tx, reply_rx) = oneshot::channel();
        let sent_at = Instant::now();
        cmd_tx
            .send(Command::Request {
                method: "slowNoReply".into(),
                params: json!({}),
                deadline: sent_at + Duration::from_millis(150),
                reply: reply_tx,
            })
            .await
            .unwrap();
        let err = tokio::time::timeout(Duration::from_secs(2), reply_rx)
            .await
            .expect("挂起请求须在 2s 内超时返回")
            .unwrap()
            .expect_err("静默请求必须超时失败");
        let elapsed = sent_at.elapsed();
        assert_eq!(err.kind, ErrorKind::Connection);
        assert!(
            elapsed >= Duration::from_millis(130) && elapsed < Duration::from_millis(500),
            "deadline 应精准触发，实际耗时 {elapsed:?}"
        );
        assert_eq!(
            TEST_DEADLINE_WAKEUPS.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "单个超时请求只应触发 1 次 deadline 唤醒"
        );

        // 恢复空闲后再静置 350ms：回到严格 0 Hz，唤醒计数不再增长。
        tokio::time::sleep(Duration::from_millis(350)).await;
        assert_eq!(
            TEST_DEADLINE_WAKEUPS.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "pending 清空后再次空闲必须保持 0 次额外定时唤醒"
        );

        let _ = shutdown_tx.send(true);
        let _ = session_task.await;
        server_task.abort();
    }

    #[tokio::test]
    async fn desktop_options_skip_initial_summaries_use_raw_passthrough_and_forward_invalidation_without_bumping_snapshot() {
        let (mut actor, cmd_tx, mut state_rx, mut event_rx, shutdown_tx) = test_actor();
        actor.options.fetch_initial_messages = false;

        let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
        let saw_initial_summaries = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_flag = Arc::clone(&saw_initial_summaries);
        let server_task = tokio::spawn(async move {
            let (srv_read, mut srv_write) = tokio::io::split(server_stream);
            let mut lines = BufReader::new(srv_read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or("");
                let result = match method {
                    "status" => json!({"version": "0.5.0", "accounts": [], "message_count": 42}),
                    "listAccounts" => json!({"accounts": []}),
                    "listMessageSummaries" => {
                        saw_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        json!({"messages": [], "total": 0})
                    }
                    "getLocalePreference" => json!({"effective": ["en-US"]}),
                    "customRawProbe" => json!({"ok": true, "count": 99}),
                    _ => continue,
                };
                let resp = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                srv_write.write_all(resp.as_bytes()).await.unwrap();
                srv_write.write_all(b"\n").await.unwrap();
                srv_write.flush().await.unwrap();
                if method == "customRawProbe" {
                    // 推送一条 mailbox/changed 和一条 stream/lagged。
                    for push in [
                        json!({
                            "jsonrpc": "2.0",
                            "method": "mailbox/changed",
                            "params": { "scope": "folder", "account": "demo", "folder": "INBOX", "rev": 7 }
                        }),
                        json!({
                            "jsonrpc": "2.0",
                            "method": "stream/lagged",
                            "params": { "dropped": 3 }
                        }),
                    ] {
                        let line = push.to_string();
                        srv_write.write_all(line.as_bytes()).await.unwrap();
                        srv_write.write_all(b"\n").await.unwrap();
                    }
                    srv_write.flush().await.unwrap();
                }
            }
        });

        let session_task = tokio::spawn(async move {
            actor
                .run_ipc_session(StreamConnection::from_stream(client_stream))
                .await
        });

        wait_until(&mut state_rx, |s| s.phase == ConnectionPhase::Online).await;
        assert!(
            !saw_initial_summaries.load(std::sync::atomic::Ordering::SeqCst),
            "fetch_initial_messages=false 不得在快照阶段发无用的 listMessageSummaries(50)"
        );
        let rev_before = state_rx.borrow().revision;

        // 通过 RequestRaw 路径零中间 Value 透传解码。
        let (reply_tx, reply_rx) = oneshot::channel();
        cmd_tx
            .send(Command::RequestRaw {
                method: "customRawProbe".into(),
                params: json!({}),
                deadline: Instant::now() + Duration::from_secs(2),
                reply: reply_tx,
            })
            .await
            .unwrap();
        let raw = tokio::time::timeout(Duration::from_secs(2), reply_rx)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        #[derive(serde::Deserialize, Debug, PartialEq)]
        struct Probe {
            ok: bool,
            count: u32,
        }
        let parsed: Probe = serde_json::from_str(raw.get()).unwrap();
        assert_eq!(parsed, Probe { ok: true, count: 99 });

        // 两条推送均直通 AppEvent，且绝不触发 ViewState::revision 递增（零多余 UiSnapshot 广播）。
        let ev1 = tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let ev2 = tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ev1,
            AppEvent::Notification(ServerNotification::MailboxChanged(
                maild_client::MailboxChangedEvent {
                    scope: "folder".into(),
                    account: Some("demo".into()),
                    folder: Some("INBOX".into()),
                    rev: 7,
                }
            ))
        );
        assert_eq!(
            ev2,
            AppEvent::Notification(ServerNotification::StreamLagged { dropped: 3 })
        );
        assert_eq!(state_rx.borrow().revision, rev_before);

        let _ = shutdown_tx.send(true);
        let _ = session_task.await;
        server_task.abort();
    }

    /// Phase 0 deterministic boot-phase connect window test:
    /// When the agent starts listening after 50 / 150 / 300 / 1000 ms (while default
    /// `ReconnectPolicy` initial_delay is 250 ms), `maild-app` must connect within <= 30 ms
    /// of bind, pass `{"include_runtime": false}` to `status`, and fall back to normal
    /// `ReconnectPolicy` (>= 250 ms) on any disconnect after the initial connection.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn boot_connect_window_connects_within_30ms_of_delayed_bind_and_falls_back_to_reconnect_policy()
    {
        for delay_ms in [50_u64, 150, 300, 1000] {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join(format!("boot-{delay_ms}.sock"));
            let saw_include_runtime_false = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let saw_flag = Arc::clone(&saw_include_runtime_false);

            let (bind_tx, bind_rx) = oneshot::channel::<std::time::Instant>();
            let (accept_tx, accept_rx) = oneshot::channel::<std::time::Instant>();
            let (drop_tx, drop_rx) = oneshot::channel::<()>();

            let server_socket = socket.clone();
            let server_task = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                let listener = tokio::net::UnixListener::bind(&server_socket).unwrap();
                let _ = bind_tx.send(std::time::Instant::now());
                let (stream, _) = listener.accept().await.unwrap();
                let _ = accept_tx.send(std::time::Instant::now());
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();
                for _ in 0..3 {
                    line.clear();
                    if tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line)
                        .await
                        .unwrap()
                        == 0
                    {
                        break;
                    }
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let id = req["id"].clone();
                    let result = match req["method"].as_str().unwrap_or_default() {
                        "status" => {
                            if req["params"]["include_runtime"] == json!(false) {
                                saw_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                            json!({"version": "0.4.0", "accounts": [], "message_count": 0})
                        }
                        "listAccounts" => json!({"accounts": []}),
                        "getLocalePreference" => json!({"mode": "system", "effective": ["en"]}),
                        _ => json!({}),
                    };
                    let resp = format!("{{\"jsonrpc\":\"2.0\",\"result\":{result},\"id\":{id}}}\n");
                    tokio::io::AsyncWriteExt::write_all(&mut write_half, resp.as_bytes())
                        .await
                        .unwrap();
                }
                let _ = drop_rx.await;
                drop(write_half);
                drop(listener);
                let _ = std::fs::remove_file(&server_socket);
            });

            let handle = ConnectionHandle::spawn(
                Endpoint::Unix { path: socket },
                ActorOptions {
                    fetch_initial_messages: false,
                    reconnect: ReconnectPolicy::default(), // 250ms initial_delay
                    ..ActorOptions::default()
                },
            )
            .unwrap();
            let mut state_rx = handle.subscribe_state();

            wait_until(&mut state_rx, |s| s.phase == ConnectionPhase::Online).await;
            let bind_at = bind_rx.await.unwrap();
            let accepted_at = accept_rx.await.unwrap();
            let connect_lag = accepted_at.saturating_duration_since(bind_at);
            assert!(
                connect_lag <= Duration::from_millis(30),
                "delayed bind {delay_ms}ms: expected connect <= 30ms after bind, got {connect_lag:?}"
            );
            assert!(
                saw_include_runtime_false.load(std::sync::atomic::Ordering::SeqCst),
                "start_snapshot must pass include_runtime=false to status"
            );

            // On the shortest run, also verify a post-connect disconnect uses ReconnectPolicy (>= 250ms).
            if delay_ms == 50 {
                let _ = drop_tx.send(());
                wait_until(&mut state_rx, |s| {
                    matches!(
                        s.phase,
                        ConnectionPhase::RetryWaiting { delay, .. }
                            if delay >= Duration::from_millis(250)
                    )
                })
                .await;
            } else {
                let _ = drop_tx.send(());
            }

            handle.shutdown().await.unwrap();
            let _ = server_task.await;
        }
    }

    /// Phase 1c：现代 daemon 上，带 `FrontendIdentity` + `fetch_initial_messages = false`
    /// 的连接在 1 条 UDS 连接、1 次 `bootstrapSession` 往返内直接进入 `Online`（零 `revealPluginToken`、
    /// 零 `authenticate`、零 `whoami`、零 `status`/`listAccounts`/`getLocalePreference`），
    /// 且断线重连后在新连接首帧重新绑定并递增 `connection_epoch`。
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn bootstrap_session_uses_single_socket_single_rpc_and_rebinds_on_reconnect() {
        use std::sync::Mutex;
        use tokio::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bs-single.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let connections: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
        let conn_log = Arc::clone(&connections);
        let (drop_first_tx, drop_first_rx) = oneshot::channel::<()>();
        let drop_first_rx = Arc::new(tokio::sync::Mutex::new(Some(drop_first_rx)));

        let server = tokio::spawn(async move {
            let mut conn_num = 0_u64;
            while let Ok((stream, _)) = listener.accept().await {
                conn_num += 1;
                let idx = {
                    let mut log = conn_log.lock().unwrap();
                    log.push(Vec::new());
                    log.len() - 1
                };
                let log = Arc::clone(&conn_log);
                let drop_rx = Arc::clone(&drop_first_rx);
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    let mut first_drop = if conn_num == 1 {
                        drop_rx.lock().await.take()
                    } else {
                        None
                    };
                    loop {
                        line.clear();
                        let read_res = if let Some(rx) = first_drop.as_mut() {
                            tokio::select! {
                                _ = rx => break,
                                res = reader.read_line(&mut line) => res,
                            }
                        } else {
                            reader.read_line(&mut line).await
                        };
                        let Ok(n) = read_res else { break };
                        if n == 0 {
                            break;
                        }
                        let req: Value = serde_json::from_str(&line).unwrap();
                        let method = req["method"].as_str().unwrap().to_owned();
                        log.lock().unwrap()[idx].push(method.clone());
                        let id = req["id"].clone();
                        let resp = match method.as_str() {
                            "bootstrapSession" => {
                                assert_eq!(req["params"]["frontend_id"], "com.example.shell");
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "principal": "frontend:com.example.shell",
                                        "agentInfo": {
                                            "version": "0.4.0",
                                            "protocol_version": maild_client::PROTOCOL_VERSION,
                                            "pid": 1000 + conn_num,
                                            "started_at": 123456
                                        },
                                        "locale": {
                                            "preference": { "mode": "explicit", "languages": ["zh-Hans"] },
                                            "effective": ["zh-Hans"],
                                            "persisted": true
                                        },
                                        "accounts": [
                                            { "account": "demo", "state": "online", "detail": "" }
                                        ],
                                        "status": {
                                            "version": "0.4.0",
                                            "accounts": [
                                                { "account": "demo", "state": "online", "detail": "" }
                                            ],
                                            "message_count": 17
                                        }
                                    }
                                })
                            }
                            _ => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": -32601, "message": "unexpected method" }
                            }),
                        };
                        let mut out = serde_json::to_vec(&resp).unwrap();
                        out.push(b'\n');
                        if w.write_all(&out).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let handle = ConnectionHandle::spawn(
            Endpoint::Unix { path: path.clone() },
            ActorOptions {
                fetch_initial_messages: false,
                ..shell_options()
            },
        )
        .unwrap();
        let mut state = handle.subscribe_state();
        let online1 = wait_until(&mut state, |s| s.phase == ConnectionPhase::Online).await;
        assert_eq!(online1.connection_epoch, 1);
        assert_eq!(online1.principal.as_deref(), Some("frontend:com.example.shell"));
        assert_eq!(online1.version.as_deref(), Some("0.4.0"));
        assert_eq!(online1.total_messages, 17);
        assert_eq!(online1.accounts.len(), 1);
        assert_eq!(online1.locale, Some(vec!["zh-Hans".to_string()]));
        assert_eq!(online1.identity_failure, None);
        assert_eq!(online1.identity_failure_code, None);

        {
            let recorded = connections.lock().unwrap().clone();
            assert_eq!(
                recorded,
                vec![vec!["bootstrapSession".to_string()]],
                "首连必须严格只开 1 条 UDS 连接且仅发 1 次 bootstrapSession"
            );
        }

        // 模拟服务端断线：actor 必须在全新连接上重新走 bootstrapSession 并递增 connection_epoch。
        let _ = drop_first_tx.send(());
        let online2 = wait_until(&mut state, |s| {
            s.phase == ConnectionPhase::Online && s.connection_epoch == 2
        })
        .await;
        assert_eq!(online2.principal.as_deref(), Some("frontend:com.example.shell"));
        assert_eq!(online2.total_messages, 17);
        {
            let recorded = connections.lock().unwrap().clone();
            assert_eq!(
                recorded,
                vec![
                    vec!["bootstrapSession".to_string()],
                    vec!["bootstrapSession".to_string()],
                ],
                "重连后同样只走 1 次 bootstrapSession，绝不发 revealPluginToken"
            );
        }

        handle.shutdown().await.unwrap();
        server.abort();
    }

    /// Phase 1c（Codex B2 负向回退矩阵）：除明确顶层 `-32601` 之外的任何失败
    /// （`-32602` / `-32015` / `-32014` / `-32016` / 主体不符 / 协议代数不符 / 嵌套伪造 -32601 / 超时）
    /// 都**绝不能**回退到 `revealPluginToken`，且必须精确映射到四类 `IdentityFailure`。
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn bootstrap_session_never_falls_back_on_non_32601_failures() {
        use std::sync::Mutex;
        use tokio::net::UnixListener;

        #[derive(Clone, Copy)]
        enum Case {
            NotInstalled32602,
            Unavailable32015,
            Rejected32014,
            Forbidden32016,
            PrincipalMismatch,
            ProtocolVersionMismatch,
            NestedFake32601,
            Timeout,
        }

        let cases = [
            (Case::NotInstalled32602, IdentityFailure::NotInstalled),
            (Case::Unavailable32015, IdentityFailure::Unavailable),
            (Case::Rejected32014, IdentityFailure::Rejected),
            (Case::Forbidden32016, IdentityFailure::Rejected),
            (Case::PrincipalMismatch, IdentityFailure::PrincipalMismatch),
            (Case::ProtocolVersionMismatch, IdentityFailure::Rejected),
            (Case::NestedFake32601, IdentityFailure::Rejected),
            (Case::Timeout, IdentityFailure::Unavailable),
        ];

        for (idx_case, (case, expected_failure)) in cases.into_iter().enumerate() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(format!("neg-{idx_case}.sock"));
            let listener = UnixListener::bind(&path).unwrap();
            let methods: Arc<Mutex<Vec<String>>> = Arc::default();
            let methods_srv = Arc::clone(&methods);

            let server = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let methods_conn = Arc::clone(&methods_srv);
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let req: Value = serde_json::from_str(&line).unwrap();
                        let method = req["method"].as_str().unwrap_or("").to_owned();
                        methods_conn.lock().unwrap().push(method);
                        let id = req["id"].clone();
                        let resp = match case {
                            Case::NotInstalled32602 => json!({
                                "jsonrpc": "2.0", "id": id,
                                "error": { "code": -32602, "message": "前端包未安装或没有身份条目" }
                            }),
                            Case::Unavailable32015 => json!({
                                "jsonrpc": "2.0", "id": id,
                                "error": { "code": -32015, "message": "插件身份缝停摆" }
                            }),
                            Case::Rejected32014 => json!({
                                "jsonrpc": "2.0", "id": id,
                                "error": { "code": -32014, "message": "bootstrapSession 仅允许作为连接首帧请求" }
                            }),
                            Case::Forbidden32016 => json!({
                                "jsonrpc": "2.0", "id": id,
                                "error": { "code": -32016, "message": "该方法仅限用户主体" }
                            }),
                            Case::PrincipalMismatch => json!({
                                "jsonrpc": "2.0", "id": id,
                                "result": {
                                    "principal": "frontend:org.evil.other",
                                    "agentInfo": {
                                        "version": "0.4.0",
                                        "protocol_version": maild_client::PROTOCOL_VERSION,
                                        "pid": 1,
                                        "started_at": 1
                                    }
                                }
                            }),
                            Case::ProtocolVersionMismatch => json!({
                                "jsonrpc": "2.0", "id": id,
                                "result": {
                                    "principal": "frontend:com.example.shell",
                                    "agentInfo": {
                                        "version": "0.4.0",
                                        "protocol_version": maild_client::PROTOCOL_VERSION + 99,
                                        "pid": 1,
                                        "started_at": 1
                                    }
                                }
                            }),
                            Case::NestedFake32601 => json!({
                                "jsonrpc": "2.0", "id": id,
                                "result": { "error": { "code": -32601, "message": "nested spoof" } }
                            }),
                            Case::Timeout => {
                                tokio::time::sleep(Duration::from_secs(5)).await;
                                return;
                            }
                        };
                        let mut out = serde_json::to_vec(&resp).unwrap();
                        out.push(b'\n');
                        let _ = w.write_all(&out).await;
                    });
                }
            });

            let handle = ConnectionHandle::spawn(
                Endpoint::Unix { path },
                ActorOptions {
                    fetch_initial_messages: false,
                    request_timeout: Duration::from_millis(80),
                    ..shell_options()
                },
            )
            .unwrap();
            let mut state = handle.subscribe_state();
            let failed = wait_until(&mut state, |s| s.identity_failure_code.is_some()).await;
            assert_eq!(
                failed.identity_failure_code,
                Some(expected_failure),
                "case #{idx_case} error taxonomy mismatch: {failed:?}"
            );
            assert_eq!(failed.principal, None);
            assert_ne!(failed.phase, ConnectionPhase::Online);

            let seen = methods.lock().unwrap().clone();
            assert!(
                seen.iter().all(|m| m == "bootstrapSession"),
                "case #{idx_case} 绝不允许回退 revealPluginToken/authenticate，实际收到: {seen:?}"
            );

            handle.shutdown().await.unwrap();
            server.abort();
        }
    }

    /// Phase 1c：受限前端（无 `messages_read`）收到省略 `status`/`accounts` 的 `bootstrapSession`
    /// 应答后可干净进入 `Online`；同时往返期间提前到达的 `preferences/locale` 推送优先于快照中的 locale。
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn bootstrap_session_handles_restricted_frontend_and_early_notifications() {
        use tokio::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bs-restricted.sock");
        let listener = UnixListener::bind(&path).unwrap();

        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let (r, mut w) = stream.into_split();
            let mut reader = BufReader::new(r);
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                return;
            }
            let req: Value = serde_json::from_str(&line).unwrap();
            let id = req["id"].clone();
            // 模拟降权完成后、应答发出前抢先到达的一条 `preferences/locale` 与 `frontend/intent`。
            let frames = [
                json!({
                    "jsonrpc": "2.0",
                    "method": "preferences/locale",
                    "params": { "effective": ["en-GB"] }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "method": "frontend/intent",
                    "params": { "frontend": "com.example.shell" }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "principal": "frontend:com.example.shell",
                        "agentInfo": {
                            "version": "0.4.0",
                            "protocol_version": maild_client::PROTOCOL_VERSION,
                            "pid": 42,
                            "started_at": 1
                        },
                        "locale": {
                            "preference": { "mode": "explicit", "languages": ["zh-Hans"] },
                            "effective": ["zh-Hans"],
                            "persisted": true
                        }
                    }
                }),
            ];
            for frame in frames {
                let mut out = serde_json::to_vec(&frame).unwrap();
                out.push(b'\n');
                w.write_all(&out).await.unwrap();
            }
            w.flush().await.unwrap();
            // 保持连接打开直到客户端关闭。
            let _ = reader.read_line(&mut line).await;
        });

        let handle = ConnectionHandle::spawn(
            Endpoint::Unix { path },
            ActorOptions {
                fetch_initial_messages: true,
                ..shell_options()
            },
        )
        .unwrap();
        let mut state = handle.subscribe_state();
        let online = wait_until(&mut state, |s| {
            s.phase == ConnectionPhase::Online && s.intent_epoch == 1
        })
        .await;
        assert_eq!(online.principal.as_deref(), Some("frontend:com.example.shell"));
        assert_eq!(online.version.as_deref(), Some("0.4.0"));
        assert!(online.accounts.is_empty());
        assert_eq!(online.total_messages, 0);
        assert_eq!(
            online.locale,
            Some(vec!["en-GB".to_string()]),
            "往返期间到达的 preferences/locale 推送必须覆盖 bootstrapSession 里的旧 locale"
        );
        assert_eq!(online.intent_epoch, 1);

        handle.shutdown().await.unwrap();
        server.abort();
    }
}
