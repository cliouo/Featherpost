//! receive：每账户一条 imap-idle 长连接，断线退避重连。
//!
//! 新邮件 → `MailReceived` waterfall（过滤链；R4 无 filters 插件，终端默认 Accept）
//! → 接受后发 `MailFiltered`。
//!
//! 依赖 tokio 运行时上下文（守护进程内运行）；`apply` 时无运行时则报错（fiber 置 Idle）。
//! 重连重放安全：已处理 UID 去重（内存态；重启重放由 store 的 (account,uid) 唯一键兜底，
//! otp 的 (account,uid) 去重防重复通知）。
//!
//! 低占用约束（ADR-0041）：会话内去重按文件夹有界（O(folders) 常驻内存）；冷启动只拉最新
//! `initial_sync_limit` 封正文并按 [`FETCH_BATCH_SIZE`] 分批；连接带 TCP keepalive 与分阶段
//! 超时；断线按指数退避重连，且退避可被 [`Receive::trigger_sync`] 立即打断。

use std::any::TypeId;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_imap::Client;
use cordis::{Context, Plugin, PluginError, RealmId, Service};
use futures::StreamExt;
use maild_client::{
    TransportReceiveRequest, TransportReceiveResponse,
};
use maild_proxy::{
    ConnectOptions, NetworkPowerDebouncer, NetworkPowerEvent, NetworkPowerWatcher, ProxyConnector,
    ProxyError, ProxyErrorKind, ProxyStream, ProxyTarget, TargetScheme,
};
use mailparse::{parse_mail, MailHeaderMap};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};
use zeroize::Zeroizing;

use crate::account_catalog::AuthMethod;
use crate::config::Merge;
use crate::credential::SecretBuffer;
use crate::events::{
    emit_mailbox_changed, AccountDetailCode, AccountState, AccountStateInfo, AccountStateKind,
    FilterDecision, MailFiltered, MailMessage, MailReceived, MessageSummary,
};
use crate::folders::{self, FolderRole};
use crate::mime;
use crate::parse_guard::{ParseDisposition, ParseGuard};
use crate::pending::{ObservedFlags, OpKind, OpState, PendingOp};
use crate::scheduler::{InitialDelay, JitterPolicy, ScheduleError, ScheduleSpec, Scheduler};
use crate::store::{emit_committed_primary, FolderUpsert, InsertOutcome, Store};

/// 同步链路阻塞工作（SQLite 写事务 + MIME 解析 + ParseGuard 原子文件）全局并发上限：
/// 把重 CPU/磁盘操作全部移出 `current_thread` Tokio 反应堆以保障 UI 只读 RPC 低延迟，
/// 同时把阻塞线程数控制在 2（1 核解析 MIME + 1 核写 SQLite），避免多账户冷启动时
/// 派生多余阻塞线程栈与 malloc arena 推高常驻内存（ADR-0041）。
const MAX_SYNC_BLOCKING_CONCURRENCY: usize = 2;

fn sync_blocking_semaphore() -> &'static Arc<tokio::sync::Semaphore> {
    static SEM: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_SYNC_BLOCKING_CONCURRENCY)))
}

async fn run_sync_blocking<T, F>(f: F) -> Result<T, tokio::task::JoinError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let permit = Arc::clone(sync_blocking_semaphore())
        .acquire_owned()
        .await
        .expect("sync blocking semaphore never closed");
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        f()
    })
    .await
}

fn blocking_task_error(label: &'static str) -> impl FnOnce(tokio::task::JoinError) -> ReceiveError {
    move |error| ReceiveError::with_detail(AccountDetailCode::Internal, label, error)
}

/// async-imap 要求的连接：tokio 异步读写 + Debug（组合 trait 对象）。
pub(crate) trait ImapIo: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + std::fmt::Debug {}

impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + std::fmt::Debug> ImapIo
    for T
{
}

pub(crate) type Conn = Box<dyn ImapIo>;

/// 记录单条 IMAP 会话最近一次收发真实字节的时间戳，以及会话是否因超时/取消而帧失步。
///
/// 一旦命令 future 在响应中途被丢弃（超时或停机强制取消），`async-imap` 内部读状态未定义，
/// 必须立即置 `poisoned = true` 并作废重建会话，绝不可继续复用该会话（P1-5）。
#[derive(Debug)]
struct IoActivity {
    epoch: tokio::time::Instant,
    last_ms: AtomicU64,
    poisoned: AtomicBool,
}

impl IoActivity {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            epoch: tokio::time::Instant::now(),
            last_ms: AtomicU64::new(0),
            poisoned: AtomicBool::new(false),
        })
    }

    fn touch(&self) {
        let ms = u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_ms.store(ms, Ordering::Release);
    }

    fn last_activity(&self) -> tokio::time::Instant {
        self.epoch + Duration::from_millis(self.last_ms.load(Ordering::Acquire))
    }

    fn mark_poisoned(&self) {
        self.poisoned.store(true, Ordering::SeqCst);
    }

    fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::SeqCst)
    }
}

#[derive(Debug)]
struct ActivityIo {
    inner: Conn,
    activity: Arc<IoActivity>,
}

impl tokio::io::AsyncRead for ActivityIo {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(poll, std::task::Poll::Ready(Ok(()))) && buf.filled().len() > before {
            self.activity.touch();
        }
        poll
    }
}

impl tokio::io::AsyncWrite for ActivityIo {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let poll = std::pin::Pin::new(&mut self.inner).poll_write(cx, buf);
        if let std::task::Poll::Ready(Ok(n)) = poll {
            if n > 0 {
                self.activity.touch();
            }
        }
        poll
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommandAbort {
    TimedOut,
    Shutdown,
}

fn imap_timeout_error(abort: CommandAbort) -> async_imap::error::Error {
    let message = match abort {
        CommandAbort::TimedOut => "IMAP 命令超时",
        CommandAbort::Shutdown => "IMAP 命令因关断而中止",
    };
    async_imap::error::Error::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, message))
}

/// 控制类 IMAP 命令的有界超时包装（`CAPABILITY`/`ID`/`LIST`/`SELECT`/`STORE`/`MOVE`/`COPY`/`EXPUNGE`/`SEARCH`）。
///
/// 关断信号到达后给在途 op 留出 [`SHUTDOWN_INFLIGHT_GRACE`] 优雅收尾窗口，减少 ADR-0027 `unknown` 状态；
/// 超时或强制取消时立即将 `activity` 置为 `poisoned`，确保会话绝不被复用。
async fn with_control_timeout<F, T>(
    activity: &IoActivity,
    receive: &Receive,
    limit: Duration,
    fut: F,
) -> Result<T, CommandAbort>
where
    F: std::future::Future<Output = T>,
{
    if activity.is_poisoned() {
        return Err(CommandAbort::TimedOut);
    }
    let grace = stage_timeouts().shutdown_grace;
    let mut shutdown_rx = receive.shutdown_rx();
    let mut shutdown_triggered = receive.is_shutdown();
    let now = tokio::time::Instant::now();
    let mut deadline = now + limit;
    if shutdown_triggered {
        deadline = deadline.min(now + grace);
    }
    tokio::pin!(fut);
    loop {
        tokio::select! {
            biased;
            res = &mut fut => return Ok(res),
            _ = tokio::time::sleep_until(deadline) => {
                activity.mark_poisoned();
                if shutdown_triggered {
                    return Err(CommandAbort::Shutdown);
                }
                crate::diag_log::health().record_imap_timeout();
                return Err(CommandAbort::TimedOut);
            }
            _ = shutdown_rx.changed(), if !shutdown_triggered => {
                shutdown_triggered = true;
                deadline = deadline.min(tokio::time::Instant::now() + grace);
            }
        }
    }
}

/// 数据面 IMAP 命令的不活动超时包装（`FETCH BODY`/`FETCH HEADER`/`FETCH FLAGS`/`APPEND`）。
///
/// 只要底层 TCP/TLS 流持续收发字节（例如 64 KB/s 慢代理拉取 30 MiB 邮件），超时就会顺延而不会误杀；
/// 一旦黑洞代理连续 `limit` 无字节进展，则立即置 `poisoned` 并中断重连（P1-5）。
async fn with_inactivity_timeout<F, T>(
    activity: &IoActivity,
    receive: &Receive,
    limit: Duration,
    fut: F,
) -> Result<T, CommandAbort>
where
    F: std::future::Future<Output = T>,
{
    if activity.is_poisoned() {
        return Err(CommandAbort::TimedOut);
    }
    activity.touch();
    let grace = stage_timeouts().shutdown_grace;
    let mut shutdown_rx = receive.shutdown_rx();
    let mut shutdown_deadline = receive
        .is_shutdown()
        .then(|| tokio::time::Instant::now() + grace);
    tokio::pin!(fut);
    loop {
        let inactivity_deadline = activity.last_activity() + limit;
        let effective_deadline = match shutdown_deadline {
            Some(sd) => inactivity_deadline.min(sd),
            None => inactivity_deadline,
        };
        tokio::select! {
            biased;
            res = &mut fut => return Ok(res),
            _ = tokio::time::sleep_until(effective_deadline) => {
                let now = tokio::time::Instant::now();
                if shutdown_deadline.is_some_and(|sd| now >= sd) {
                    activity.mark_poisoned();
                    return Err(CommandAbort::Shutdown);
                }
                if now >= activity.last_activity() + limit {
                    activity.mark_poisoned();
                    crate::diag_log::health().record_imap_timeout();
                    return Err(CommandAbort::TimedOut);
                }
            }
            _ = shutdown_rx.changed(), if shutdown_deadline.is_none() => {
                shutdown_deadline = Some(tokio::time::Instant::now() + grace);
            }
        }
    }
}

/// 并发排空 `async-imap 0.9.7` 的 `bounded(100)` 未请求响应通道，防止单条命令期间收到 >100 条
/// unsolicited 响应时阻塞读循环（P0-1）；随会话结束自动 abort。
struct UnsolicitedDrainGuard(tokio::task::JoinHandle<()>);

impl Drop for UnsolicitedDrainGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 每次连接尝试前取回秘密的同步回调。受管密码账户经 Keychain 取入短生命周期缓冲，
/// 秘密不进入长期 `ReceiveConfig`（ADR-0015 §5）。
pub type SecretFetcher = Arc<dyn Fn() -> Result<SecretBuffer, ReceiveError> + Send + Sync>;

/// 每次连接尝试前取回秘密的异步回调（OAuth2 账户经有界 HTTPS 刷新获取短期 access_token）。
pub type AsyncSecretFuture = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<SecretBuffer, ReceiveError>> + Send>,
>;
pub type AsyncSecretFetcher = Arc<dyn Fn() -> AsyncSecretFuture + Send + Sync>;

enum CredentialSource {
    Inline,
    Sync(SecretFetcher),
    Async(AsyncSecretFetcher),
}

/// 收信循环的错误（ADR-0048 L6）：稳定 code + 服务器/系统原文。
///
/// `Display` 是今天的中文整句，日志与账户状态的 `detail` 逐字节不变；前端改按 `code` 成文，
/// `server_detail` 作为数据原样展示。原文全由我们自己判断（超时、凭据库、本地库、装配缺失）
/// 时 `server_detail` 为空——那些文字是界面文案，不是数据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceiveError {
    code: AccountDetailCode,
    message: String,
    server_detail: String,
    retry_after: Option<Duration>,
    /// 用户取消或钥匙串拒绝访问（`-128` / `-25293`）：立即停止自动 5–300s 重试与网络/代理唤醒，
    /// 仅等待显式用户手动同步、重连或关断。
    halt_auto_retry: bool,
}

impl ReceiveError {
    /// 整句都是我们写的：没有外来原文。
    pub fn new(code: AccountDetailCode, message: impl Into<String>) -> Self {
        ReceiveError {
            code,
            message: message.into(),
            server_detail: String::new(),
            retry_after: None,
            halt_auto_retry: false,
        }
    }

    /// `{prefix}: {detail}`：`prefix` 是界面文字，`detail` 是服务器或系统原文。
    pub fn with_detail(
        code: AccountDetailCode,
        prefix: impl std::fmt::Display,
        detail: impl std::fmt::Display,
    ) -> Self {
        let detail = detail.to_string();
        ReceiveError {
            code,
            message: format!("{prefix}: {detail}"),
            server_detail: crate::probe::sanitize_detail(&detail),
            retry_after: None,
            halt_auto_retry: false,
        }
    }

    pub fn with_retry_after(mut self, delay: Option<Duration>) -> Self {
        self.retry_after = delay;
        self
    }

    pub fn with_halt_until_manual_retry(mut self) -> Self {
        self.halt_auto_retry = true;
        self
    }

    pub fn halts_auto_retry(&self) -> bool {
        self.halt_auto_retry
    }

    pub fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }

    pub fn code(&self) -> AccountDetailCode {
        self.code
    }

    pub fn server_detail(&self) -> &str {
        &self.server_detail
    }
}

impl std::fmt::Display for ReceiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ReceiveError {}

// —— 按阶段的 `map_err` 辅助：一处决定 code，各调用点只写前缀 ——

/// 带服务器/系统原文的阶段失败：`.map_err(stage(code, "前缀"))` 得到 `前缀: 原文`。
fn stage<E: std::fmt::Display, P: std::fmt::Display>(
    code: AccountDetailCode,
    prefix: P,
) -> impl FnOnce(E) -> ReceiveError {
    move |error| ReceiveError::with_detail(code, prefix, error)
}

/// IMAP 同步命令（LIST / SELECT / FETCH / 对账）失败。
fn sync_stage<E: std::fmt::Display, P: std::fmt::Display>(
    prefix: P,
) -> impl FnOnce(E) -> ReceiveError {
    stage(AccountDetailCode::SyncFailed, prefix)
}

/// 本地库（游标、modseq、对账写回）失败：整句仍是 `前缀: 报错`，但报错是我们自己的文字，
/// 不作为 `server_detail` 透出。归 `sync_failed`（ADR-0048 L6 计划：游标属于同步阶段）。
fn store_stage<E: std::fmt::Display, P: std::fmt::Display>(
    prefix: P,
) -> impl FnOnce(E) -> ReceiveError {
    move |error| ReceiveError::new(AccountDetailCode::SyncFailed, format!("{prefix}: {error}"))
}

/// 整句是固定文案的失败（超时、我们自己的判断）：丢弃底层错误值。
fn fixed<E>(code: AccountDetailCode, message: &'static str) -> impl FnOnce(E) -> ReceiveError {
    move |_| ReceiveError::new(code, message)
}

/// STARTTLS 协商逐字节读行的 IO 失败。`read_line_exact` 在对端提前关闭时自己写了一句中文，
/// 那不是系统原文，不透出。
fn line_stage<P: std::fmt::Display>(
    code: AccountDetailCode,
    prefix: P,
) -> impl FnOnce(tokio::io::Error) -> ReceiveError {
    move |error| {
        if error.kind() == tokio::io::ErrorKind::UnexpectedEof {
            ReceiveError::new(code, format!("{prefix}: {error}"))
        } else {
            ReceiveError::with_detail(code, prefix, error)
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct ReceiveConfig {
    /// 账户名（事件载荷用；多账户各配一个 receive 实例）。
    #[serde(default)]
    pub account: String,
    #[serde(default)]
    pub server: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default = "default_mailbox")]
    pub mailbox: String,
    /// 断线重连间隔（秒）。
    #[serde(default = "default_reconnect_secs")]
    pub reconnect_secs: u64,
    /// false → 轮询兜底（poll_secs 间隔；供不支持 IDLE 的服务器）。
    #[serde(default = "default_idle")]
    pub idle: bool,
    #[serde(default = "default_poll_secs")]
    pub poll_secs: u64,
    /// 非主文件夹的 sweep 周期（秒）。IDLE 只挂在主文件夹上，其余文件夹在同一条连接上
    /// 周期性增量同步（ADR-0026 决策 3）。
    #[serde(default = "default_folder_poll_secs")]
    pub folder_poll_secs: u64,
    /// "none"（默认，明文）| "starttls"（手动协商升级）| "implicit"（993 直连 TLS）。
    #[serde(default = "default_tls")]
    pub tls: String,
    /// 跳过证书校验（仅测试/自签场景；生产必须 false，走系统根证书）。
    #[serde(default)]
    pub accept_invalid_certs: bool,
    /// 冷启动（文件夹尚无持久游标）时最多拉取多少封最新邮件的正文（ADR-0041 决策 1）。
    /// 更早的历史走服务器检索 + [`Receive::fetch_message_by_uid`] 按需拉取。`0` = 不限制。
    #[serde(default = "default_initial_sync_limit")]
    pub initial_sync_limit: usize,
    /// IMAP 认证方式（默认 Password；OAuth2 走 `AUTHENTICATE XOAUTH2` 且拒绝明文连接）。
    #[serde(default)]
    pub auth: AuthMethod,
}

fn default_port() -> u16 {
    143
}
fn default_mailbox() -> String {
    "INBOX".into()
}
fn default_reconnect_secs() -> u64 {
    5
}
fn default_idle() -> bool {
    true
}
fn default_poll_secs() -> u64 {
    60
}
fn default_folder_poll_secs() -> u64 {
    300
}
fn default_tls() -> String {
    "none".into()
}
fn default_initial_sync_limit() -> usize {
    DEFAULT_INITIAL_SYNC_LIMIT
}

/// 冷启动同步窗口的默认值（ADR-0041 决策 1）。
pub const DEFAULT_INITIAL_SYNC_LIMIT: usize = 200;
/// 一条 `UID FETCH (UID FLAGS BODY.PEEK[])` 最多携带的 UID 数（ADR-0041 决策 1）。
pub const FETCH_BATCH_SIZE: usize = 50;
/// 仅当 `RFC822.SIZE` 超过此阈值（512 KiB）时才启用 `BODYSTRUCTURE` 选择性抓取，
/// 常规小邮件保持 1-RTT 直接 `BODY.PEEK[]`（避免额外 RTT 与 QQ/163 怪癖暴露）。
pub const SELECTIVE_FETCH_THRESHOLD_BYTES: u32 = 512 * 1024;
/// 冷启动发生截断时，只有最新这么多封走实时通知链路，其余直接静默落库。
const COLD_START_NOTIFY_TAIL: usize = 5;
/// 每个文件夹会话内去重环的容量：只为吸收 IDLE 唤醒重叠，不是历史记录。
const SESSION_DEDUP_CAPACITY: usize = 256;

impl Service for ReceiveConfig {
    fn name(&self) -> &'static str {
        "receive.config"
    }
}

impl Default for ReceiveConfig {
    /// 与 serde 默认值一致（防 `Default`/反序列化两条路径漂移）。
    fn default() -> Self {
        ReceiveConfig {
            account: String::new(),
            server: String::new(),
            port: default_port(),
            username: String::new(),
            password: String::new(),
            mailbox: default_mailbox(),
            reconnect_secs: default_reconnect_secs(),
            idle: default_idle(),
            poll_secs: default_poll_secs(),
            folder_poll_secs: default_folder_poll_secs(),
            tls: default_tls(),
            accept_invalid_certs: false,
            initial_sync_limit: default_initial_sync_limit(),
            auth: AuthMethod::Password,
        }
    }
}

impl Merge for ReceiveConfig {
    /// 字段级覆盖（空/零值 = 不覆盖）。
    fn merge(&self, frag: &Self) -> Self {
        let or = |a: &str, b: &str| {
            if b.is_empty() {
                a.to_string()
            } else {
                b.to_string()
            }
        };
        ReceiveConfig {
            account: or(&self.account, &frag.account),
            server: or(&self.server, &frag.server),
            port: if frag.port == 0 { self.port } else { frag.port },
            username: or(&self.username, &frag.username),
            password: or(&self.password, &frag.password),
            mailbox: or(&self.mailbox, &frag.mailbox),
            reconnect_secs: if frag.reconnect_secs == 0 {
                self.reconnect_secs
            } else {
                frag.reconnect_secs
            },
            idle: self.idle || frag.idle,
            poll_secs: if frag.poll_secs == 0 {
                self.poll_secs
            } else {
                frag.poll_secs
            },
            folder_poll_secs: if frag.folder_poll_secs == 0 {
                self.folder_poll_secs
            } else {
                frag.folder_poll_secs
            },
            tls: or(&self.tls, &frag.tls),
            accept_invalid_certs: self.accept_invalid_certs || frag.accept_invalid_certs,
            // 与其他数值字段同一约定：零值 = 不覆盖。
            initial_sync_limit: if frag.initial_sync_limit == 0 {
                self.initial_sync_limit
            } else {
                frag.initial_sync_limit
            },
            auth: match frag.auth {
                AuthMethod::Password => self.auth,
                AuthMethod::OAuth2 => AuthMethod::OAuth2,
            },
        }
    }
}

/// 账户连接状态句柄（api 插件 / 健康检查 / e2e 等待用）。
#[derive(Clone)]
pub struct Receive {
    inner: Arc<ReceiveInner>,
}

impl Service for Receive {
    fn name(&self) -> &'static str {
        "receive"
    }
}

struct ReceiveInner {
    account: String,
    state: Mutex<AccountStateInfo>,
    online: watch::Sender<bool>,
    shutdown: watch::Sender<bool>,
    /// OAuth2 撤权/过期挂起标志：置位后停止自动刷新与手工同步，仅等待关断/重授权重挂载。
    reauth_required: AtomicBool,
    reauth_wake: watch::Sender<bool>,
    /// 写路径的唤醒计数（ADR-0027 决策 8）：API 只入队 + 敲一下，
    /// 命令的实际执行发生在收信循环里。
    wake: watch::Sender<u64>,
    /// 服务器侧 `SEARCH` 的请求投递口（ADR-0029 决策 11）。形状与 wake 同源，
    /// 区别是它要回传结果，所以每条请求自带一个 oneshot。
    search: mpsc::Sender<ServerSearchRequest>,
    /// 接收端由 `serve` 独占——同一时刻只有一条连接在跑。
    search_rx: tokio::sync::Mutex<mpsc::Receiver<ServerSearchRequest>>,
    /// 「立即同步」计数（ADR-0041 决策 4）：打断 IDLE / 轮询等待 / 断线退避睡眠。
    sync_wake: watch::Sender<u64>,
    /// 触发下一轮周期性次级文件夹 sweep（不重置 `reconciled`，用于确定性验证 `LIST-STATUS` 门控）。
    sweep_wake: watch::Sender<u64>,
    manual_sync: Mutex<Option<ManualSync>>,
    inbox_folders: Mutex<Option<InboxFolders>>,
    /// 按需单封拉取的投递口（ADR-0041 决策 4），与 `search` 同构。
    fetch: mpsc::Sender<FetchByUidRequest>,
    fetch_rx: tokio::sync::Mutex<mpsc::Receiver<FetchByUidRequest>>,
    /// 曾触发 wire 级 `BODYSTRUCTURE` 解析故障的 `(folder, uid)` 集合（跨重连保留、有界防无限循环）。
    bodystructure_skip_uids: Mutex<std::collections::HashSet<(String, u32)>>,
    /// 当收信循环因钥匙串取消/拒绝挂起后收到用户显式手动同步时触发的回调（例如清除 OAuth 凭据挂起位）。
    on_manual_retry: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// 当前是否正挂起于 `wait_for_manual_retry_or_shutdown`（用于 KEK 解锁后唤醒同进程其他被挂起账户）。
    credential_halted: AtomicBool,
}

struct ManualSync {
    id: u64,
    queued: bool,
    folder: Option<String>,
    outcome: Option<Result<(), String>>,
}

#[derive(Clone)]
pub(crate) struct InboxFolders {
    pub primary: Option<String>,
    pub search: Option<String>,
}

static NEXT_MANUAL_SYNC: AtomicU64 = AtomicU64::new(1);

/// 一次按需单封拉取请求。
pub(crate) struct FetchByUidRequest {
    folder: String,
    uid: u32,
    reply: oneshot::Sender<Result<Option<MailMessage>, String>>,
}

/// 按需拉取队列容量：有界，满了立刻拒绝而不是无限排队。
const FETCH_BY_UID_QUEUE: usize = 4;

/// 一次服务器侧检索请求。
pub(crate) struct ServerSearchRequest {
    folder: String,
    query: String,
    since: Option<u64>,
    until: Option<u64>,
    reply: oneshot::Sender<Result<Vec<MessageSummary>, String>>,
}

/// 服务器检索的总时限。收信循环可能正卡在一次同步里，但用户不该无限等。
const SERVER_SEARCH_TIMEOUT: Duration = Duration::from_secs(30);
/// 按需单封拉取的总时限（同上）。
const FETCH_BY_UID_TIMEOUT: Duration = Duration::from_secs(30);

// —— 连接阶段超时与 keepalive（ADR-0041 决策 3）——
/// 单个解析地址的 TCP 连接上限。
const CONNECT_PER_ADDR_TIMEOUT: Duration = Duration::from_secs(10);
/// 整个 TCP 连接阶段（含 DNS 与多地址逐个尝试）的上限。
const CONNECT_TOTAL_TIMEOUT: Duration = Duration::from_secs(20);
/// TLS / STARTTLS 握手上限。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(15);
const IDLE_INIT_TIMEOUT: Duration = Duration::from_secs(15);
const IDLE_DONE_TIMEOUT: Duration = Duration::from_secs(10);
/// 控制面 IMAP 命令（SELECT/STORE/MOVE/COPY/EXPUNGE/SEARCH/LIST/CAPABILITY/ID）有界超时。
const CONTROL_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// 数据面 IMAP 命令（FETCH BODY/FLAGS、APPEND）不活动超时：无字节收发达此时长才判死连接。
const DATA_INACTIVITY_TIMEOUT: Duration = Duration::from_secs(30);
/// 关断信号到达时给在途 IMAP 命令的优雅收尾窗口，尽量减少 ADR-0027 `unknown` 状态。
const SHUTDOWN_INFLIGHT_GRACE: Duration = Duration::from_secs(2);
/// `LOGOUT` 优雅挥手上限。
const LOGOUT_TIMEOUT: Duration = Duration::from_secs(2);
/// 休眠唤醒 / 网络切换后探活（IDLE `DONE` 与 `NOOP`）的短超时：半开连接在 1.5s 内即判死重建，
/// 避免挂死 240–300s。
const NETWORK_WAKE_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// 单次 IDLE 的最长等待：RFC 2177 建议 ≤29 分钟续期，留余量取 25 分钟。
const IDLE_RENEW_INTERVAL: Duration = Duration::from_secs(25 * 60);
/// TCP keepalive 空闲探测起点已迁入 `maild-proxy::tunnel`（ADR-0041 决策 3）。
/// 断线退避上限与指数封顶。
const RECONNECT_BACKOFF_MAX: Duration = Duration::from_secs(300);
const RECONNECT_BACKOFF_MAX_EXPONENT: u32 = 6;

/// 分阶段超时的一份取值。生产恒为上面的常量；单测在本线程临时缩短，以确定性地走到各个超时
/// 分支（ADR-0048 L6 要求每个 code 都有触发路径）。
#[derive(Clone, Copy, Debug)]
struct StageTimeouts {
    connect_per_addr: Duration,
    connect_total: Duration,
    handshake: Duration,
    login: Duration,
    idle_init: Duration,
    idle_done: Duration,
    control_command: Duration,
    data_inactivity: Duration,
    shutdown_grace: Duration,
    network_wake_probe: Duration,
    /// `None` = 用 provider 模块的反向调用预算。
    provider_call: Option<Duration>,
}

const STAGE_TIMEOUTS: StageTimeouts = StageTimeouts {
    connect_per_addr: CONNECT_PER_ADDR_TIMEOUT,
    connect_total: CONNECT_TOTAL_TIMEOUT,
    handshake: HANDSHAKE_TIMEOUT,
    login: LOGIN_TIMEOUT,
    idle_init: IDLE_INIT_TIMEOUT,
    idle_done: IDLE_DONE_TIMEOUT,
    control_command: CONTROL_COMMAND_TIMEOUT,
    data_inactivity: DATA_INACTIVITY_TIMEOUT,
    shutdown_grace: SHUTDOWN_INFLIGHT_GRACE,
    network_wake_probe: NETWORK_WAKE_PROBE_TIMEOUT,
    provider_call: None,
};

#[cfg(not(test))]
fn stage_timeouts() -> StageTimeouts {
    STAGE_TIMEOUTS
}

#[cfg(test)]
thread_local! {
    static TEST_STAGE_TIMEOUTS: std::cell::Cell<Option<StageTimeouts>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn stage_timeouts() -> StageTimeouts {
    TEST_STAGE_TIMEOUTS.with(|cell| cell.get()).unwrap_or(STAGE_TIMEOUTS)
}

fn provider_call_budget() -> Duration {
    stage_timeouts()
        .provider_call
        .unwrap_or_else(crate::provider::receive_call_budget)
}

impl Receive {
    pub(crate) fn new(account: &str) -> Receive {
        let (online, _) = watch::channel(false);
        let (shutdown, _) = watch::channel(false);
        let (reauth_wake, _) = watch::channel(false);
        let (wake, _) = watch::channel(0);
        // 容量 1：同一时刻只允许一次服务器检索在途，第二次立刻得到明确拒绝而不是排队。
        let (search, search_rx) = mpsc::channel(1);
        let (sync_wake, _) = watch::channel(0);
        let (sweep_wake, _) = watch::channel(0);
        let (fetch, fetch_rx) = mpsc::channel(FETCH_BY_UID_QUEUE);
        Receive {
            inner: Arc::new(ReceiveInner {
                account: account.to_string(),
                wake,
                search,
                search_rx: tokio::sync::Mutex::new(search_rx),
                sync_wake,
                sweep_wake,
                manual_sync: Mutex::new(None),
                inbox_folders: Mutex::new(None),
                fetch,
                fetch_rx: tokio::sync::Mutex::new(fetch_rx),
                bodystructure_skip_uids: Mutex::new(std::collections::HashSet::new()),
                on_manual_retry: Mutex::new(None),
                credential_halted: AtomicBool::new(false),
                state: Mutex::new(AccountStateInfo::plain(account, AccountStateKind::Connecting)),
                online,
                shutdown,
                reauth_required: AtomicBool::new(false),
                reauth_wake,
            }),
        }
    }

    pub fn state(&self) -> AccountStateInfo {
        self.inner.state.lock().unwrap().clone()
    }

    pub(crate) fn inbox_folders(&self) -> Option<InboxFolders> {
        self.inner.inbox_folders.lock().unwrap().clone()
    }

    /// 等到首次在线（e2e 同步点；超时由调用方包一层 `tokio::time::timeout`）。
    pub async fn wait_online(&self) {
        let mut rx = self.inner.online.subscribe();
        if *rx.borrow() {
            return;
        }
        let _ = rx.wait_for(|v| *v).await;
    }

    /// 当前连接是否处于 `Online`（已登录、已完成文件夹发现）。
    pub fn is_online(&self) -> bool {
        *self.inner.online.borrow()
    }

    fn set_online(&self, v: bool) {
        // send_replace 无条件更新（无 receiver 也保留值）：wait_online 的 receiver
        // 可能在 send 之后才 subscribe，用 send 会丢值导致 wait_for 死等。
        let _ = self.inner.online.send_replace(v);
        if !v {
            self.cancel_manual_sync();
        }
    }

    /// 没有原因的状态（连接中、在线、重连中）。
    fn set_state(&self, ctx: &Context, state: AccountStateKind) {
        self.publish(ctx, AccountStateInfo::plain(self.inner.account.clone(), state));
    }

    /// 离线并附原因：`detail` 是今天的整句，另带稳定 code 与服务器原文（ADR-0048 L6）。
    fn set_offline(&self, ctx: &Context, error: &ReceiveError) {
        self.publish(
            ctx,
            AccountStateInfo {
                account: self.inner.account.clone(),
                state: AccountStateKind::Offline,
                detail: error.to_string(),
                detail_code: Some(error.code()),
                server_detail: error.server_detail().to_string(),
            },
        );
    }

    fn publish(&self, ctx: &Context, info: AccountStateInfo) {
        *self.inner.state.lock().unwrap() = info.clone();
        ctx.emit::<AccountState>(info);
    }

    pub(crate) fn shutdown(&self) {
        let _ = self.inner.shutdown.send_replace(true);
        self.cancel_manual_sync();
    }

    pub fn is_reauth_required(&self) -> bool {
        self.inner.reauth_required.load(Ordering::SeqCst)
    }

    /// 当前是否处于因凭据取消/拒绝而暂停自动重试的挂起态。
    pub(crate) fn is_credential_halted(&self) -> bool {
        self.inner.credential_halted.load(Ordering::Acquire)
    }

    /// 撤权进入挂起态：仅发一次 `Offline(OAuthReauthRequired)` 通知，挂起后台刷新与手工同步，
    /// 直至账户重授权后被重挂载或关断。
    pub(crate) fn halt_for_reauth(&self, ctx: &Context, error: &ReceiveError) {
        let first = !self.inner.reauth_required.swap(true, Ordering::SeqCst);
        let _ = self.inner.reauth_wake.send_replace(true);
        if first {
            self.set_offline(ctx, error);
        }
        self.set_online(false);
    }

    fn reauth_rx(&self) -> watch::Receiver<bool> {
        self.inner.reauth_wake.subscribe()
    }

    /// 注册用户显式手动重试时触发的钩子（例如解除 OAuth2 凭据访问取消/拒绝挂起态）。
    pub(crate) fn set_on_manual_retry(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self.inner.on_manual_retry.lock().unwrap() = Some(hook);
    }

    fn notify_manual_retry(&self) {
        let hook = self.inner.on_manual_retry.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// 敲醒收信循环去清写队列。账户离线时是空操作——op 留在库里等下次连接。
    pub fn wake_writes(&self) {
        let next = self.inner.wake.borrow().wrapping_add(1);
        let _ = self.inner.wake.send_replace(next);
    }

    fn wake_rx(&self) -> watch::Receiver<u64> {
        self.inner.wake.subscribe()
    }

    /// 在收信循环那条连接上跑一次服务器侧 `SEARCH`（ADR-0029 决策 11）。
    ///
    /// 账户离线时立即返回明确错误，而不是把请求排进一个不知道什么时候会被消费的队列。
    pub async fn server_search(
        &self,
        folder: &str,
        query: &str,
        since: Option<u64>,
        until: Option<u64>,
    ) -> Result<Vec<MessageSummary>, String> {
        if !*self.inner.online.borrow() {
            return Err("账户当前离线，无法执行服务器检索".into());
        }
        let (reply, wait) = oneshot::channel();
        self.inner
            .search
            .try_send(ServerSearchRequest {
                folder: folder.to_string(),
                query: query.to_string(),
                since,
                until,
                reply,
            })
            .map_err(|_| "已有一次服务器检索在执行，请稍后重试".to_string())?;
        match tokio::time::timeout(SERVER_SEARCH_TIMEOUT, wait).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("服务器检索被中止：连接已断开".into()),
            Err(_) => Err("服务器检索超时".into()),
        }
    }

    /// 立即唤醒收信循环跑一轮增量同步（含非主文件夹 sweep）与写队列排空（ADR-0041 决策 4）。
    ///
    /// 打断三种等待：IDLE、轮询间隔、断线退避睡眠——用户点「立即同步」不必等退避倒计时。
    /// 循环正忙于一次同步时，信号会在这次同步结束后立刻生效。
    pub fn trigger_sync(&self) {
        if self.is_reauth_required() {
            return;
        }
        self.inner
            .sync_wake
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    pub(crate) fn start_manual_sync(&self, folder: Option<String>) -> Result<u64, String> {
        let mut state = self.inner.manual_sync.lock().unwrap();
        if self.is_reauth_required() {
            return Err("OAuth 登录授权已过期或被撤销，请重新授权".into());
        }
        if self.is_shutdown() {
            return Err("账户当前离线，无法同步".into());
        }
        if state.as_ref().is_some_and(|sync| sync.outcome.is_none()) {
            return Err("账户正在同步".into());
        }
        let id = NEXT_MANUAL_SYNC.fetch_add(1, Ordering::Relaxed);
        *state = Some(ManualSync {
            id,
            queued: true,
            folder,
            outcome: None,
        });
        self.trigger_sync();
        Ok(id)
    }

    pub(crate) fn manual_sync_done(&self, id: u64) -> Result<bool, String> {
        let state = self.inner.manual_sync.lock().unwrap();
        match state.as_ref().filter(|sync| sync.id == id) {
            Some(sync) => match &sync.outcome {
                None => Ok(false),
                Some(outcome) => outcome.clone().map(|()| true),
            },
            None => Err("同步请求已失效".into()),
        }
    }

    fn take_manual_sync(&self) -> Option<(u64, Option<String>)> {
        let mut state = self.inner.manual_sync.lock().unwrap();
        let sync = state
            .as_mut()
            .filter(|sync| sync.queued && sync.outcome.is_none())?;
        sync.queued = false;
        Some((sync.id, sync.folder.take()))
    }

    fn has_queued_manual_sync(&self) -> bool {
        self.inner
            .manual_sync
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|sync| sync.queued && sync.outcome.is_none())
    }

    fn cancel_manual_sync(&self) {
        let mut state = self.inner.manual_sync.lock().unwrap();
        if let Some(sync) = state.as_mut().filter(|sync| sync.outcome.is_none()) {
            sync.outcome = Some(Err("同步被中止：连接已断开".into()));
        }
    }

    fn finish_manual_sync(&self, id: u64, outcome: Result<(), String>) {
        let mut state = self.inner.manual_sync.lock().unwrap();
        if let Some(sync) = state
            .as_mut()
            .filter(|sync| sync.id == id && sync.outcome.is_none())
        {
            sync.outcome = Some(outcome);
        }
    }

    fn sync_rx(&self) -> watch::Receiver<u64> {
        self.inner.sync_wake.subscribe()
    }

    /// 触发一次周期性次级文件夹 sweep（走 `LIST-STATUS` 门控而不重置会话内首轮对账状态）。
    pub fn trigger_secondary_sweep(&self) {
        if self.is_reauth_required() {
            return;
        }
        self.inner
            .sweep_wake
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    fn sweep_rx(&self) -> watch::Receiver<u64> {
        self.inner.sweep_wake.subscribe()
    }

    fn should_skip_bodystructure(&self, folder: &str, uid: u32) -> bool {
        self.inner
            .bodystructure_skip_uids
            .lock()
            .unwrap()
            .contains(&(folder.to_string(), uid))
    }

    fn mark_bodystructure_skip(&self, folder: &str, uid: u32) {
        let mut guard = self.inner.bodystructure_skip_uids.lock().unwrap();
        if guard.len() >= SESSION_DEDUP_CAPACITY {
            guard.clear();
        }
        guard.insert((folder.to_string(), uid));
    }

    /// 在收信循环那条连接上按需拉取一封邮件的完整报文并幂等落库（ADR-0041 决策 4）。
    ///
    /// 冷启动只同步最新一段窗口，更早的历史经服务器检索定位后由这里补齐。服务器上该 UID
    /// 不存在时返回 `Ok(None)`。与 [`Receive::server_search`] 一样不新建连接。
    pub async fn fetch_message_by_uid(
        &self,
        folder: &str,
        uid: u32,
    ) -> Result<Option<MailMessage>, String> {
        if uid == 0 {
            return Err("UID 必须是正整数".into());
        }
        if !self.is_online() {
            return Err("账户当前离线，无法按需拉取邮件".into());
        }
        let (reply, wait) = oneshot::channel();
        self.inner
            .fetch
            .try_send(FetchByUidRequest {
                folder: folder.to_string(),
                uid,
                reply,
            })
            .map_err(|_| "按需拉取请求过多，请稍后重试".to_string())?;
        match tokio::time::timeout(FETCH_BY_UID_TIMEOUT, wait).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("按需拉取被中止：连接已断开".into()),
            Err(_) => Err("按需拉取超时".into()),
        }
    }
}

#[cfg(target_os = "macos")]
struct MacosWorkspaceWakeObserver {
    observer: objc2::rc::Retained<
        objc2::runtime::ProtocolObject<dyn objc2_foundation::NSObjectProtocol>,
    >,
}

// SAFETY: Apple documents `NSNotificationCenter::removeObserver` as thread-safe.
#[cfg(target_os = "macos")]
unsafe impl Send for MacosWorkspaceWakeObserver {}
#[cfg(target_os = "macos")]
unsafe impl Sync for MacosWorkspaceWakeObserver {}

#[cfg(target_os = "macos")]
impl MacosWorkspaceWakeObserver {
    fn start(on_wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        use std::ptr::NonNull;

        use block2::RcBlock;
        use objc2_app_kit::{NSWorkspace, NSWorkspaceDidWakeNotification};
        use objc2_foundation::NSNotification;

        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        let block = RcBlock::new(move |_notification: NonNull<NSNotification>| {
            (on_wake)();
        });
        // SAFETY: `NSWorkspaceDidWakeNotification` is a valid static notification name and
        // `block` is copied/retained by `NSNotificationCenter` until `removeObserver` in `Drop`.
        let observer = unsafe {
            center.addObserverForName_object_queue_usingBlock(
                Some(NSWorkspaceDidWakeNotification),
                None,
                None,
                &block,
            )
        };
        Self { observer }
    }
}

#[cfg(target_os = "macos")]
impl Drop for MacosWorkspaceWakeObserver {
    fn drop(&mut self) {
        let center = objc2_app_kit::NSWorkspace::sharedWorkspace().notificationCenter();
        // SAFETY: `self.observer` is the opaque Objective-C observer token returned by
        // `addObserverForName_object_queue_usingBlock`.
        let obj: &objc2::runtime::AnyObject = unsafe {
            &*std::ptr::from_ref(&*self.observer).cast::<objc2::runtime::AnyObject>()
        };
        unsafe { center.removeObserver(obj) };
    }
}

/// macOS 系统休眠与锁屏（屏幕休眠）监听器：触发时调用 `lock_session()` 立即清零内存 32B KEK。
#[cfg(target_os = "macos")]
pub(crate) struct MacosSessionLockObserver {
    observers: Vec<
        objc2::rc::Retained<
            objc2::runtime::ProtocolObject<dyn objc2_foundation::NSObjectProtocol>,
        >,
    >,
}

// SAFETY: Apple documents `NSNotificationCenter::removeObserver` as thread-safe.
#[cfg(target_os = "macos")]
unsafe impl Send for MacosSessionLockObserver {}
#[cfg(target_os = "macos")]
unsafe impl Sync for MacosSessionLockObserver {}

#[cfg(target_os = "macos")]
impl MacosSessionLockObserver {
    pub(crate) fn start(on_lock: Arc<dyn Fn() + Send + Sync>) -> Self {
        use std::ptr::NonNull;

        use block2::RcBlock;
        use objc2_app_kit::{
            NSWorkspace, NSWorkspaceScreensDidSleepNotification, NSWorkspaceWillSleepNotification,
        };
        use objc2_foundation::NSNotification;

        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        let mut observers = Vec::with_capacity(2);
        for name in [
            unsafe { NSWorkspaceWillSleepNotification },
            unsafe { NSWorkspaceScreensDidSleepNotification },
        ] {
            let cb = Arc::clone(&on_lock);
            let block = RcBlock::new(move |_notification: NonNull<NSNotification>| {
                (cb)();
            });
            // SAFETY: valid static `NSNotificationName` and `RcBlock` copied by `NSNotificationCenter`
            // until `removeObserver` in `Drop`.
            let obs = unsafe {
                center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block)
            };
            observers.push(obs);
        }
        Self { observers }
    }
}

#[cfg(target_os = "macos")]
impl Drop for MacosSessionLockObserver {
    fn drop(&mut self) {
        let center = objc2_app_kit::NSWorkspace::sharedWorkspace().notificationCenter();
        for observer in &self.observers {
            // SAFETY: opaque Objective-C observer token returned by `addObserverForName_object_queue_usingBlock`.
            let obj: &objc2::runtime::AnyObject = unsafe {
                &*std::ptr::from_ref(&**observer).cast::<objc2::runtime::AnyObject>()
            };
            unsafe { center.removeObserver(obj) };
        }
    }
}

/// 跨平台系统休眠唤醒与网络接口切换广播服务：所有账户共享 1 份 OS 监听与防抖器。
pub struct NetworkWakeService {
    tx: Arc<watch::Sender<(u64, NetworkPowerEvent)>>,
    debouncer: Option<Arc<NetworkPowerDebouncer>>,
    watcher: Mutex<Option<NetworkPowerWatcher>>,
    #[cfg(target_os = "macos")]
    ns_wake_observer: Mutex<Option<MacosWorkspaceWakeObserver>>,
}

impl Service for NetworkWakeService {
    fn name(&self) -> &'static str {
        "receive.network_wake"
    }
}

impl NetworkWakeService {
    /// 测试或受控场景用：不挂载真实 OS watcher，按指定防抖窗口合并模拟突发事件。
    pub fn new_manual(debounce: Duration) -> Arc<Self> {
        let (tx, _) = watch::channel((0u64, NetworkPowerEvent::NetworkChanged));
        let tx = Arc::new(tx);
        let emit_tx = Arc::clone(&tx);
        let debouncer = NetworkPowerDebouncer::new(
            debounce,
            Arc::new(move |event| {
                emit_tx.send_modify(|(seq, last)| {
                    *seq = seq.wrapping_add(1);
                    *last = event;
                });
            }),
        );
        Arc::new(Self {
            tx,
            debouncer: Some(debouncer),
            watcher: Mutex::new(None),
            #[cfg(target_os = "macos")]
            ns_wake_observer: Mutex::new(None),
        })
    }

    /// 生产路径：启动跨平台 `NetworkPowerWatcher`（macOS `IPv4`/`IPv6` + IOKit + `NSWorkspaceDidWakeNotification`；
    /// Windows `NotifyIpInterfaceChange` + `WM_POWERBROADCAST`）并在 `Context` 卸载时自动停止。
    pub fn start_system(ctx: &Context) -> Arc<Self> {
        let (tx, _) = watch::channel((0u64, NetworkPowerEvent::NetworkChanged));
        let tx = Arc::new(tx);
        let emit_tx = Arc::clone(&tx);
        let watcher = NetworkPowerWatcher::start(Arc::new(move |event| {
            emit_tx.send_modify(|(seq, last)| {
                *seq = seq.wrapping_add(1);
                *last = event;
            });
        }));
        let service = Arc::new(Self {
            tx,
            debouncer: None,
            watcher: Mutex::new(Some(watcher)),
            #[cfg(target_os = "macos")]
            ns_wake_observer: Mutex::new(None),
        });

        #[cfg(target_os = "macos")]
        {
            let weak = Arc::downgrade(&service);
            let observer = MacosWorkspaceWakeObserver::start(Arc::new(move || {
                if let Some(svc) = weak.upgrade() {
                    svc.trigger(NetworkPowerEvent::SystemWake);
                }
            }));
            *service.ns_wake_observer.lock().unwrap() = Some(observer);
        }

        let teardown = Arc::downgrade(&service);
        let _ = ctx.try_effect_sync(move || {
            if let Some(svc) = teardown.upgrade() {
                svc.stop();
            }
        });
        service
    }

    /// 注入一次原始网络/唤醒事件（经防抖窗口合并后广播给所有已订阅的 IMAP 会话）。
    pub fn trigger(&self, event: NetworkPowerEvent) {
        if let Some(watcher) = self.watcher.lock().unwrap().as_ref() {
            watcher.notify_external(event);
            return;
        }
        if let Some(debouncer) = self.debouncer.as_ref() {
            debouncer.trigger(event);
            return;
        }
        self.tx.send_modify(|(seq, last)| {
            *seq = seq.wrapping_add(1);
            *last = event;
        });
    }

    pub fn subscribe(&self) -> watch::Receiver<(u64, NetworkPowerEvent)> {
        self.tx.subscribe()
    }

    pub fn generation(&self) -> u64 {
        self.tx.borrow().0
    }

    pub fn stop(&self) {
        #[cfg(target_os = "macos")]
        {
            self.ns_wake_observer.lock().unwrap().take();
        }
        self.watcher.lock().unwrap().take();
        if let Some(debouncer) = self.debouncer.as_ref() {
            debouncer.stop();
        }
    }
}

/// 断线退避睡眠结束原因。
enum BackoffWake {
    /// 到期或手动同步唤醒。
    Retry,
    /// 代理配置或系统代理变化：应清零退避计数并立刻按新代理重连。
    ProxyChanged,
    /// 系统休眠唤醒或网络接口切换：应清零退避计数并立刻重连。
    NetworkChanged,
    /// OAuth 授权被撤销：立即停止重连循环，等待关断或重授权。
    ReauthRequired,
    /// 收到关断信号。
    Shutdown,
}

/// 钥匙串用户取消/拒绝挂起后的唤醒原因：不响应定时器、网络或代理事件，仅响应显式手动同步、撤权或关断。
enum CredentialHaltWake {
    ManualRetry,
    ReauthRequired,
    Shutdown,
}

/// 一次 IMAP 会话的正常退出原因。
#[derive(Debug)]
enum ServeExit {
    Shutdown,
    ProxyChanged,
    NetworkChanged,
    ReauthRequired,
}

async fn wait_proxy_changed(proxy_rx: &mut Option<watch::Receiver<u64>>) {
    match proxy_rx.as_mut() {
        Some(rx) => {
            if rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
        None => std::future::pending::<()>().await,
    }
}

async fn wait_network_wake(
    network_rx: &mut Option<watch::Receiver<(u64, NetworkPowerEvent)>>,
) -> NetworkPowerEvent {
    match network_rx.as_mut() {
        Some(rx) => {
            if rx.changed().await.is_err() {
                std::future::pending::<NetworkPowerEvent>().await
            } else {
                rx.borrow_and_update().1
            }
        }
        None => std::future::pending::<NetworkPowerEvent>().await,
    }
}

/// 断线退避睡眠（可被关断、手动同步、代理变化或网络/休眠唤醒立即打断）。
impl Receive {
    async fn backoff_sleep(&self, delay: Duration) -> bool {
        !matches!(
            self.backoff_sleep_with_proxy(delay, &mut None, &mut None)
                .await,
            BackoffWake::Shutdown
        )
    }

    async fn backoff_sleep_with_proxy(
        &self,
        delay: Duration,
        proxy_rx: &mut Option<watch::Receiver<u64>>,
        network_rx: &mut Option<watch::Receiver<(u64, NetworkPowerEvent)>>,
    ) -> BackoffWake {
        let mut shutdown_rx = self.shutdown_rx();
        let mut reauth_rx = self.reauth_rx();
        let mut sync_rx = self.sync_rx();
        if self.is_shutdown() {
            return BackoffWake::Shutdown;
        }
        if self.is_reauth_required() {
            return BackoffWake::ReauthRequired;
        }
        if self.has_queued_manual_sync() {
            return BackoffWake::Retry;
        }
        let woke = tokio::select! {
            _ = tokio::time::sleep(delay) => BackoffWake::Retry,
            _ = sync_rx.changed() => BackoffWake::Retry,
            _ = wait_proxy_changed(proxy_rx) => BackoffWake::ProxyChanged,
            _ = wait_network_wake(network_rx) => BackoffWake::NetworkChanged,
            _ = reauth_rx.changed() => BackoffWake::ReauthRequired,
            _ = shutdown_rx.changed() => BackoffWake::Shutdown,
        };
        if self.is_shutdown() {
            BackoffWake::Shutdown
        } else if self.is_reauth_required() {
            BackoffWake::ReauthRequired
        } else {
            woke
        }
    }

    async fn wait_for_shutdown_only(&self) {
        let mut shutdown_rx = self.shutdown_rx();
        while !self.is_shutdown() {
            if shutdown_rx.changed().await.is_err() {
                break;
            }
        }
    }

    /// 在钥匙串被用户取消（`-128`）或拒绝（`-25293`）后挂起自动重连：
    /// 不设 5–300s 定时器、不监听网络/休眠唤醒与代理变化，仅等待用户显式手动同步或关断。
    async fn wait_for_manual_retry_or_shutdown(
        &self,
        sync_before_fetch: u64,
    ) -> CredentialHaltWake {
        struct HaltFlagGuard<'a>(&'a AtomicBool);
        impl Drop for HaltFlagGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        self.inner.credential_halted.store(true, Ordering::Release);
        let _guard = HaltFlagGuard(&self.inner.credential_halted);

        let mut shutdown_rx = self.shutdown_rx();
        let mut reauth_rx = self.reauth_rx();
        let mut sync_rx = self.sync_rx();
        if self.is_shutdown() {
            return CredentialHaltWake::Shutdown;
        }
        if self.is_reauth_required() {
            return CredentialHaltWake::ReauthRequired;
        }
        if self.has_queued_manual_sync() || *sync_rx.borrow() != sync_before_fetch {
            return CredentialHaltWake::ManualRetry;
        }
        let woke = tokio::select! {
            _ = sync_rx.changed() => CredentialHaltWake::ManualRetry,
            _ = reauth_rx.changed() => CredentialHaltWake::ReauthRequired,
            _ = shutdown_rx.changed() => CredentialHaltWake::Shutdown,
        };
        if self.is_shutdown() {
            CredentialHaltWake::Shutdown
        } else if self.is_reauth_required() {
            CredentialHaltWake::ReauthRequired
        } else {
            woke
        }
    }

    fn is_shutdown(&self) -> bool {
        *self.inner.shutdown.borrow()
    }

    fn shutdown_rx(&self) -> watch::Receiver<bool> {
        self.inner.shutdown.subscribe()
    }
}

/// receive 插件：inject 配置 → provide Receive → 启动 IDLE 任务。
pub struct ReceivePlugin;

impl Plugin for ReceivePlugin {
    fn inject(&self) -> Vec<TypeId> {
        vec![TypeId::of::<ReceiveConfig>()]
    }

    fn apply(&self, ctx: &Context) -> Result<(), PluginError> {
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|_| "receive 插件需要在 tokio 运行时内挂载（用守护进程运行）")?;
        let cfg = ctx.get::<ReceiveConfig>().expect("inject 就绪");
        let scheduler = if cfg.idle {
            None
        } else {
            Some(
                ctx.get::<Scheduler>()
                    .ok_or("轮询 receive 需要先装配 scheduler 插件")?
                    .as_ref()
                    .clone(),
            )
        };

        let receive = Receive::new(&cfg.account);
        ctx.provide::<Receive>(Arc::new(receive.clone()));

        let ctx2 = ctx.clone();
        let task = handle.spawn(run_loop(
            cfg.as_ref().clone(),
            ctx2,
            receive.clone(),
            scheduler,
            CredentialSource::Inline,
        ));

        // 卸载逆：关断信号 → 给在途 op 留出优雅收尾窗口，超时后再 abort
        ctx.effect_async(async move {
            receive.shutdown();
            let mut task = task;
            let grace = stage_timeouts().shutdown_grace + Duration::from_millis(500);
            if tokio::time::timeout(grace, &mut task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        });
        Ok(())
    }
}

/// 连接生命周期：连上服务 → 断线 → 退避重连，直到关断。
///
/// `secret_fetcher` 为 Some 时（受管账户），每次连接尝试前重新取回秘密；
/// 为 None 时使用旧配置内嵌密码（legacy / hermetic 测试路径）。
async fn run_loop(
    cfg: ReceiveConfig,
    ctx: Context,
    receive: Receive,
    scheduler: Option<Scheduler>,
    credential_source: CredentialSource,
) {
    let mut first = true;
    // 连续未能进入 Online 的次数；驱动指数退避（ADR-0041 决策 3）。
    let mut consecutive_failures: u32 = 0;
    let mut proxy_rx = ctx
        .get::<crate::proxy_preference::ProxyService>()
        .map(|service| service.subscribe_generation());
    let mut network_rx = ctx
        .get::<NetworkWakeService>()
        .map(|service| service.subscribe());
    loop {
        if receive.is_shutdown() {
            return;
        }
        if receive.is_reauth_required() {
            receive.wait_for_shutdown_only().await;
            return;
        }
        let state = if first {
            AccountStateKind::Connecting
        } else {
            AccountStateKind::Reconnecting
        };
        receive.set_state(&ctx, state);
        first = false;

        // 在每次尝试建立连接前消费当前代理、网络与手动同步代号，确保并发唤醒绝不丢失。
        if let Some(rx) = proxy_rx.as_mut() {
            rx.borrow_and_update();
        }
        if let Some(rx) = network_rx.as_mut() {
            rx.borrow_and_update();
        }
        let sync_before_fetch = *receive.inner.sync_wake.borrow();

        // 钥匙串读取是同步阻塞的系统调用：`SecItemCopyMatching` 要等 securityd，
        // 钥匙串锁定或 Agent 签名变更时还会弹授权窗。守护进程跑在 tokio
        // current_thread 上，直接在这里调用会把整个运行时钉死——连 API socket
        // 都不再应答（2026-08-28 实测到过一次）。所以同步 fetcher 移出运行时线程；
        // OAuth2 账户冷启/重连时，并发重叠单条 IMAP TCP+TLS 建连与 HTTPS 换票（Scenario 10），
        // 严格遵守 ADR-0026/0041 每账户单连接与访问令牌纯内存约束。
        let (secret, preconnected) = match (&cfg.auth, &credential_source) {
            (AuthMethod::OAuth2, CredentialSource::Async(fetch)) => {
                let connector = imap_proxy_connector(&ctx, &cfg.account);
                match overlap_oauth_and_connect(
                    &receive,
                    connect_raw_with_proxy(&cfg, &connector),
                    fetch(),
                )
                .await
                {
                    Ok((secret, connected)) => (secret, Some(connected)),
                    Err(OverlapConnectOutcome::Shutdown) => return,
                    Err(OverlapConnectOutcome::ReauthRequired) => {
                        receive.wait_for_shutdown_only().await;
                        return;
                    }
                    Err(OverlapConnectOutcome::TokenError(error)) => {
                        if error.code() == AccountDetailCode::OAuthReauthRequired {
                            receive.halt_for_reauth(&ctx, &error);
                            receive.wait_for_shutdown_only().await;
                            return;
                        }
                        receive.set_offline(&ctx, &error);
                        receive.set_online(false);
                        if error.halts_auto_retry() {
                            match receive
                                .wait_for_manual_retry_or_shutdown(sync_before_fetch)
                                .await
                            {
                                CredentialHaltWake::Shutdown => return,
                                CredentialHaltWake::ReauthRequired => {
                                    receive.wait_for_shutdown_only().await;
                                    return;
                                }
                                CredentialHaltWake::ManualRetry => {
                                    consecutive_failures = 0;
                                    receive.notify_manual_retry();
                                    continue;
                                }
                            }
                        }
                        let mut delay = reconnect_backoff(cfg.reconnect_secs, consecutive_failures);
                        if let Some(retry_after) = error.retry_after() {
                            delay = delay.max(retry_after);
                        }
                        consecutive_failures = consecutive_failures.saturating_add(1);
                        match receive
                            .backoff_sleep_with_proxy(delay, &mut proxy_rx, &mut network_rx)
                            .await
                        {
                            BackoffWake::Shutdown => return,
                            BackoffWake::ReauthRequired => {
                                receive.wait_for_shutdown_only().await;
                                return;
                            }
                            BackoffWake::ProxyChanged | BackoffWake::NetworkChanged => {
                                consecutive_failures = 0;
                            }
                            BackoffWake::Retry => {}
                        }
                        continue;
                    }
                    Err(OverlapConnectOutcome::ConnectError(error)) => {
                        if receive.is_shutdown() {
                            return;
                        }
                        if error.code() == AccountDetailCode::OAuthReauthRequired {
                            receive.halt_for_reauth(&ctx, &error);
                            receive.wait_for_shutdown_only().await;
                            return;
                        }
                        if receive.is_online() {
                            consecutive_failures = 0;
                        }
                        receive.set_offline(&ctx, &error);
                        receive.set_online(false);
                        eprintln!("[maild/receive] 账户 {}: {error}", cfg.account);
                        if error.halts_auto_retry() {
                            match receive
                                .wait_for_manual_retry_or_shutdown(sync_before_fetch)
                                .await
                            {
                                CredentialHaltWake::Shutdown => return,
                                CredentialHaltWake::ReauthRequired => {
                                    receive.wait_for_shutdown_only().await;
                                    return;
                                }
                                CredentialHaltWake::ManualRetry => {
                                    consecutive_failures = 0;
                                    receive.notify_manual_retry();
                                    continue;
                                }
                            }
                        }
                        let delay = reconnect_backoff(cfg.reconnect_secs, consecutive_failures);
                        consecutive_failures = consecutive_failures.saturating_add(1);
                        match receive
                            .backoff_sleep_with_proxy(delay, &mut proxy_rx, &mut network_rx)
                            .await
                        {
                            BackoffWake::Shutdown => return,
                            BackoffWake::ReauthRequired => {
                                receive.wait_for_shutdown_only().await;
                                return;
                            }
                            BackoffWake::ProxyChanged | BackoffWake::NetworkChanged => {
                                consecutive_failures = 0;
                            }
                            BackoffWake::Retry => {}
                        }
                        continue;
                    }
                }
            }
            _ => {
                let fetched: Result<SecretBuffer, ReceiveError> = match &credential_source {
                    CredentialSource::Sync(fetch) => {
                        let fetch = Arc::clone(fetch);
                        tokio::task::spawn_blocking(move || fetch())
                            .await
                            .unwrap_or_else(|_| {
                                Err(ReceiveError::new(
                                    AccountDetailCode::CredentialUnavailable,
                                    "凭据读取任务失败",
                                ))
                            })
                    }
                    CredentialSource::Async(fetch) => fetch().await,
                    CredentialSource::Inline => {
                        Ok(SecretBuffer::new(cfg.password.clone().into_bytes()))
                    }
                };
                match fetched {
                    Ok(secret) => (secret, None),
                    Err(error) => {
                        // OAuth 撤权/需要重新同意：立即挂起自动刷新与手工同步，仅发一次通知，等待重授权或关断。
                        if error.code() == AccountDetailCode::OAuthReauthRequired {
                            receive.halt_for_reauth(&ctx, &error);
                            receive.wait_for_shutdown_only().await;
                            return;
                        }
                        receive.set_offline(&ctx, &error);
                        receive.set_online(false);
                        // 钥匙串用户取消（-128）或拒绝访问（-25293）：立即停止自动 5–300s 重试，
                        // 且绝不因网络切换/休眠唤醒/代理变更恢复，直到用户显式手动重试或重连。
                        if error.halts_auto_retry() {
                            match receive
                                .wait_for_manual_retry_or_shutdown(sync_before_fetch)
                                .await
                            {
                                CredentialHaltWake::Shutdown => return,
                                CredentialHaltWake::ReauthRequired => {
                                    receive.wait_for_shutdown_only().await;
                                    return;
                                }
                                CredentialHaltWake::ManualRetry => {
                                    consecutive_failures = 0;
                                    receive.notify_manual_retry();
                                    continue;
                                }
                            }
                        }
                        // 其余凭据读取失败（例如钥匙串临时锁定、429、5xx、网络故障）是可恢复状态：退避后重试。
                        let mut delay = reconnect_backoff(cfg.reconnect_secs, consecutive_failures);
                        if let Some(retry_after) = error.retry_after() {
                            delay = delay.max(retry_after);
                        }
                        consecutive_failures = consecutive_failures.saturating_add(1);
                        match receive
                            .backoff_sleep_with_proxy(delay, &mut proxy_rx, &mut network_rx)
                            .await
                        {
                            BackoffWake::Shutdown => return,
                            BackoffWake::ReauthRequired => {
                                receive.wait_for_shutdown_only().await;
                                return;
                            }
                            BackoffWake::ProxyChanged | BackoffWake::NetworkChanged => {
                                consecutive_failures = 0;
                            }
                            BackoffWake::Retry => {}
                        }
                        continue;
                    }
                }
            }
        };

        match serve_with_preconnected(
            &cfg,
            &ctx,
            &receive,
            scheduler.as_ref(),
            secret,
            preconnected,
            &mut proxy_rx,
            &mut network_rx,
        )
        .await
        {
            Ok(ServeExit::Shutdown) => return, // 正常关断
            Ok(ServeExit::ReauthRequired) => {
                receive.wait_for_shutdown_only().await;
                return;
            }
            Ok(ServeExit::ProxyChanged | ServeExit::NetworkChanged) => {
                // 代理变更或休眠唤醒/切网后探活失效：立刻清零退避重建连接，不等待 5–300s 退避。
                consecutive_failures = 0;
                receive.set_online(false);
                continue;
            }
            Err(e) => {
                if receive.is_shutdown() {
                    return;
                }
                if e.code() == AccountDetailCode::OAuthReauthRequired {
                    receive.halt_for_reauth(&ctx, &e);
                    receive.wait_for_shutdown_only().await;
                    return;
                }
                // 这次会话曾经上线 = 网络本身可用，断线是偶发的：退避从头计。
                if receive.is_online() {
                    consecutive_failures = 0;
                }
                receive.set_offline(&ctx, &e);
                receive.set_online(false);
                eprintln!("[maild/receive] 账户 {}: {e}", cfg.account);
                if e.halts_auto_retry() {
                    match receive
                        .wait_for_manual_retry_or_shutdown(sync_before_fetch)
                        .await
                    {
                        CredentialHaltWake::Shutdown => return,
                        CredentialHaltWake::ReauthRequired => {
                            receive.wait_for_shutdown_only().await;
                            return;
                        }
                        CredentialHaltWake::ManualRetry => {
                            consecutive_failures = 0;
                            receive.notify_manual_retry();
                            continue;
                        }
                    }
                }
                let delay = reconnect_backoff(cfg.reconnect_secs, consecutive_failures);
                consecutive_failures = consecutive_failures.saturating_add(1);
                match receive
                    .backoff_sleep_with_proxy(delay, &mut proxy_rx, &mut network_rx)
                    .await
                {
                    BackoffWake::Shutdown => return,
                    BackoffWake::ReauthRequired => {
                        receive.wait_for_shutdown_only().await;
                        return;
                    }
                    BackoffWake::ProxyChanged | BackoffWake::NetworkChanged => {
                        consecutive_failures = 0;
                    }
                    BackoffWake::Retry => {}
                }
            }
        }
    }
}

/// 断线重连的退避时长：`base * 2^min(failures, 6)`，封顶 300s，再加 ≤10% 的抖动
/// （ADR-0041 决策 3）。断网时不再每 5 秒空转一次 CPU 与钥匙串；多账户的重连也被错开。
fn reconnect_backoff(base_secs: u64, failures: u32) -> Duration {
    let exponent = failures.min(RECONNECT_BACKOFF_MAX_EXPONENT);
    let base = Duration::from_secs(base_secs.max(1));
    let capped = base
        .saturating_mul(1u32 << exponent)
        .min(RECONNECT_BACKOFF_MAX.max(base));
    let jitter_ceiling_ms = (capped.as_millis() / 10).max(1) as u64;
    capped + Duration::from_millis(pseudo_random() % jitter_ceiling_ms)
}

/// 退避抖动用的廉价伪随机数：不需要密码学强度，只需要多账户之间错开。
fn pseudo_random() -> u64 {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_ok() {
        return u64::from_le_bytes(bytes);
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.subsec_nanos() as u64)
        .unwrap_or(0)
}

/// 默认单条 CONDSTORE 存在性对账压缩 UID-set 命令长度上限（~1 KiB）。
pub const MAX_UID_SET_CHUNK_BYTES: usize = 1024;

/// 非主文件夹与冷启动静默落库单事务最大批大小（`synchronous = FULL` 下减少 fsync 次数）。
const SILENT_INSERT_BATCH_SIZE: usize = 50;

/// 长连接会话内 CONDSTORE 低频 `EXPUNGE` 对账周期（不挂在 IDLE 热路径）。
const CONDSTORE_EXPUNGE_RECONCILE_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// 将本地数字 UID 压缩为 RFC 3501 sequence-set 分块（如 `50,100:150,50000:50020`），
/// 每块严格 `<= max_chunk_bytes`（单区间超限时独自成块），绝不将稀疏空洞展开为 `min:max`。
pub fn compress_uid_set_chunks(uids: &[u32], max_chunk_bytes: usize) -> Vec<String> {
    if uids.is_empty() {
        return Vec::new();
    }
    let mut sorted: Vec<u32> = uids.iter().copied().filter(|&uid| uid > 0).collect();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.is_empty() {
        return Vec::new();
    }
    let max_bytes = max_chunk_bytes.max(1);
    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut run_start = sorted[0];
    let mut run_end = sorted[0];

    let mut push_range = |start: u32, end: u32| {
        let token = if start == end {
            start.to_string()
        } else {
            format!("{start}:{end}")
        };
        if current.is_empty() {
            current.push_str(&token);
        } else if current.len() + 1 + token.len() <= max_bytes {
            current.push(',');
            current.push_str(&token);
        } else {
            chunks.push(std::mem::take(&mut current));
            current.push_str(&token);
        }
    };

    for &uid in &sorted[1..] {
        if uid == run_end.saturating_add(1) {
            run_end = uid;
        } else {
            push_range(run_start, run_end);
            run_start = uid;
            run_end = uid;
        }
    }
    push_range(run_start, run_end);
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// 合并建连后的 `CAPABILITY` 读取与可选 RFC 2971 `ID` / RFC 7162 `ENABLE QRESYNC` 握手：
/// 至多发送 1 次 `CAPABILITY`，从同一份结果中提取 `MOVE`/`UIDPLUS`/`CONDSTORE`/`QRESYNC` 与 `ID` 能力。
///
/// ID 与 QRESYNC 均为可选扩展：服务器返回 `NO`/`BAD` 不终止会话；但任一命令超时导致帧失步时必须
/// 返回错误并作废重建会话（P1-5）。
async fn negotiate_capabilities_and_id(
    session: &mut async_imap::Session<Conn>,
    account: &str,
    activity: &IoActivity,
    receive: &Receive,
) -> Result<ServerCapabilities, ReceiveError> {
    let timeout = stage_timeouts().control_command;
    let caps_outcome = with_control_timeout(activity, receive, timeout, session.capabilities())
        .await
        .map_err(|abort| match abort {
            CommandAbort::Shutdown => ReceiveError::new(AccountDetailCode::SyncFailed, "IMAP 握手因关断中止"),
            CommandAbort::TimedOut => ReceiveError::new(AccountDetailCode::SyncFailed, "IMAP CAPABILITY 超时"),
        })?;
    let (mut capabilities, supports_id, advertises_qresync) = match caps_outcome {
        Ok(capabilities) => (
            ServerCapabilities {
                move_command: capabilities.has_str("MOVE"),
                uidplus: capabilities.has_str("UIDPLUS"),
                condstore: capabilities.has_str("CONDSTORE"),
                qresync: false,
                list_status: capabilities.has_str("LIST-STATUS"),
                special_use: capabilities.has_str("SPECIAL-USE"),
            },
            capabilities.has_str("ID"),
            capabilities.has_str("QRESYNC"),
        ),
        Err(error) => {
            eprintln!("[maild/receive] 账户 {account}: 读取 CAPABILITY 失败（按最小能力处理）: {error}");
            (ServerCapabilities::default(), false, false)
        }
    };
    if supports_id {
        let identification = [
            ("name", Some(maild_brand::SLUG)),
            ("version", Some(env!("CARGO_PKG_VERSION"))),
        ];
        match with_control_timeout(activity, receive, timeout, session.id(identification)).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                eprintln!("[maild/receive] 账户 {account}: IMAP ID 被拒绝（继续）: {error}");
            }
            Err(CommandAbort::Shutdown) => {
                return Err(ReceiveError::new(
                    AccountDetailCode::SyncFailed,
                    "IMAP ID 因关断中止",
                ));
            }
            Err(CommandAbort::TimedOut) => {
                return Err(ReceiveError::new(
                    AccountDetailCode::SyncFailed,
                    "IMAP ID 超时",
                ));
            }
        }
    }
    if advertises_qresync {
        match enable_qresync(session, activity, receive).await {
            Ok(enabled) => capabilities.qresync = enabled,
            Err(error) => {
                if activity.is_poisoned() || receive.is_shutdown() {
                    return Err(error);
                }
                eprintln!("[maild/receive] 账户 {account}: ENABLE QRESYNC 失败（回退压缩 UID-set 对账）: {error}");
            }
        }
    }
    Ok(capabilities)
}

async fn enable_qresync(
    session: &mut async_imap::Session<Conn>,
    activity: &IoActivity,
    receive: &Receive,
) -> Result<bool, ReceiveError> {
    use async_imap::imap_proto::{Response, Status};

    let timeout = stage_timeouts().control_command;
    let request = with_control_timeout(activity, receive, timeout, session.run_command("ENABLE QRESYNC"))
        .await
        .map_err(fixed(AccountDetailCode::SyncFailed, "ENABLE QRESYNC 超时"))?
        .map_err(sync_stage("ENABLE QRESYNC 失败"))?;
    while let Some(response) =
        with_control_timeout(activity, receive, timeout, session.read_response())
            .await
            .map_err(fixed(AccountDetailCode::SyncFailed, "ENABLE QRESYNC 响应超时"))?
    {
        let response = response.map_err(sync_stage("ENABLE QRESYNC 响应出错"))?;
        match response.parsed() {
            Response::Done { tag, status, .. } if tag == &request => {
                return Ok(*status == Status::Ok);
            }
            Response::Data {
                status: Status::Bye,
                information,
                ..
            } => {
                return Err(sync_stage("ENABLE QRESYNC 连接已断开")(
                    information.as_deref().unwrap_or_default(),
                ));
            }
            _ => {}
        }
    }
    Ok(false)
}

enum OverlapConnectOutcome {
    Shutdown,
    ReauthRequired,
    TokenError(ReceiveError),
    ConnectError(ReceiveError),
}

fn imap_proxy_connector(ctx: &Context, account: &str) -> ProxyConnector {
    ctx.get::<crate::proxy_preference::ProxyService>()
        .map(|service| {
            service.connector_with_context(
                maild_proxy::ProxyContextDefaults::mail().with_account_id(account),
            )
        })
        .unwrap_or_else(ProxyConnector::direct_only)
}

/// 并发重叠 OAuth2 令牌刷新与单条 IMAP TCP+TLS 建连（Scenario 10，ADR-0026/0041 严格单连接）：
/// - biased 优先轮询令牌 future，若账户已撤权或处于 429 退避窗口则零网络建连快失败；
/// - 若 TCP+TLS 先就绪而 OAuth 刷新失败/停机，显式 `shutdown()` + `drop()` 关闭底层套接字。
async fn overlap_oauth_and_connect<FConn, FTok>(
    receive: &Receive,
    conn_fut: FConn,
    token_fut: FTok,
) -> Result<(SecretBuffer, (Client<Conn>, Arc<IoActivity>)), OverlapConnectOutcome>
where
    FConn: std::future::Future<Output = Result<(Conn, Arc<IoActivity>), ReceiveError>>,
    FTok: std::future::Future<Output = Result<SecretBuffer, ReceiveError>>,
{
    async fn close_conn(mut conn: Conn) {
        let _ = tokio::time::timeout(Duration::from_millis(200), conn.shutdown()).await;
        drop(conn);
    }

    tokio::pin!(conn_fut);
    tokio::pin!(token_fut);
    let mut shutdown_rx = receive.shutdown_rx();
    let mut reauth_rx = receive.reauth_rx();
    let mut ready_conn: Option<(Conn, Arc<IoActivity>)> = None;
    let mut ready_secret: Option<SecretBuffer> = None;

    loop {
        if receive.is_shutdown() {
            if let Some((conn, _)) = ready_conn.take() {
                close_conn(conn).await;
            }
            return Err(OverlapConnectOutcome::Shutdown);
        }
        if receive.is_reauth_required() {
            if let Some((conn, _)) = ready_conn.take() {
                close_conn(conn).await;
            }
            return Err(OverlapConnectOutcome::ReauthRequired);
        }
        if ready_secret.is_some() && ready_conn.is_some() {
            let secret = ready_secret.take().expect("ready_secret checked");
            let (conn, activity) = ready_conn.take().expect("ready_conn checked");
            return Ok((secret, (Client::new(conn), activity)));
        }

        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                if let Some((conn, _)) = ready_conn.take() {
                    close_conn(conn).await;
                }
                return Err(OverlapConnectOutcome::Shutdown);
            }
            _ = reauth_rx.changed() => {
                if let Some((conn, _)) = ready_conn.take() {
                    close_conn(conn).await;
                }
                return Err(OverlapConnectOutcome::ReauthRequired);
            }
            res = &mut token_fut, if ready_secret.is_none() => {
                match res {
                    Ok(secret) => ready_secret = Some(secret),
                    Err(error) => {
                        if let Some((conn, _)) = ready_conn.take() {
                            close_conn(conn).await;
                        }
                        return Err(OverlapConnectOutcome::TokenError(error));
                    }
                }
            }
            res = &mut conn_fut, if ready_conn.is_none() => {
                match res {
                    Ok(connected) => ready_conn = Some(connected),
                    Err(error) => {
                        return Err(OverlapConnectOutcome::ConnectError(error));
                    }
                }
            }
        }
    }
}

/// 当本地 `Store` 已有该账户的在席文件夹目录时，构造缓存主收件箱目标供冷启优先同步
/// （Scenario 10：先同步 `INBOX` 拉到最新邮件，再跑全量 `LIST` 与次级文件夹 sweep）。
async fn load_cached_primary_target(
    ctx: &Context,
    cfg: &ReceiveConfig,
) -> Option<(SyncTarget, InboxFolders)> {
    let store = store_of(ctx)?;
    let account = cfg.account.clone();
    let mailbox = cfg.mailbox.clone();
    run_sync_blocking(move || {
        let records = store.list_folders_for_sync(&account).ok()?;
        let present: Vec<_> = records.into_iter().filter(|record| record.present).collect();
        if present.is_empty() {
            return None;
        }
        let inbox_idx = present
            .iter()
            .position(|record| record.name.eq_ignore_ascii_case("INBOX"))
            .or_else(|| {
                present
                    .iter()
                    .position(|record| record.role == Some(FolderRole::Inbox))
            });
        let primary_idx = present
            .iter()
            .position(|record| record.name.eq_ignore_ascii_case(&mailbox))
            .or(inbox_idx)?;
        let primary_rec = &present[primary_idx];
        let target = SyncTarget {
            name: primary_rec.name.clone(),
            display_name: primary_rec.display_name.clone(),
            role: primary_rec.role,
            folder_id: Some(primary_rec.id),
            is_primary: true,
        };
        let inboxes = InboxFolders {
            primary: Some(primary_rec.name.clone()),
            search: inbox_idx.map(|idx| present[idx].name.clone()),
        };
        Some((target, inboxes))
    })
    .await
    .ok()
    .flatten()
}

/// 一次连接会话：登录 → SELECT → 抓取循环（IDLE 或轮询），直到断线或关断。
///
/// 秘密以短生命周期缓冲传入：认证完成后立即释放，不在会话期间长期驻留。
#[cfg_attr(not(test), allow(dead_code))]
async fn serve(
    cfg: &ReceiveConfig,
    ctx: &Context,
    receive: &Receive,
    scheduler: Option<&Scheduler>,
    secret: SecretBuffer,
    proxy_rx: &mut Option<watch::Receiver<u64>>,
    network_rx: &mut Option<watch::Receiver<(u64, NetworkPowerEvent)>>,
) -> Result<ServeExit, ReceiveError> {
    serve_with_preconnected(
        cfg, ctx, receive, scheduler, secret, None, proxy_rx, network_rx,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn serve_with_preconnected(
    cfg: &ReceiveConfig,
    ctx: &Context,
    receive: &Receive,
    scheduler: Option<&Scheduler>,
    secret: SecretBuffer,
    preconnected: Option<(Client<Conn>, Arc<IoActivity>)>,
    proxy_rx: &mut Option<watch::Receiver<u64>>,
    network_rx: &mut Option<watch::Receiver<(u64, NetworkPowerEvent)>>,
) -> Result<ServeExit, ReceiveError> {
    let (client, activity) = match preconnected {
        Some(connected) => connected,
        None => {
            let connector = imap_proxy_connector(ctx, &cfg.account);
            connect_client_with_proxy(cfg, &connector).await?
        }
    };
    let password = std::str::from_utf8(secret.expose()).map_err(fixed(
        AccountDetailCode::CredentialInvalid,
        "账户密码不是有效的 UTF-8 文本",
    ))?;
    // 休眠唤醒后的半开连接上，LOGIN / AUTHENTICATE 可能永远等不到应答（ADR-0041 决策 3）。
    let login_timeout = stage_timeouts().login;
    let mut session = match cfg.auth {
        AuthMethod::Password => {
            tokio::time::timeout(login_timeout, client.login(&cfg.username, password))
                .await
                .map_err(fixed(AccountDetailCode::LoginTimeout, "IMAP 登录超时"))?
                .map_err(|(e, _)| {
                    ReceiveError::with_detail(AccountDetailCode::LoginFailed, "IMAP 登录失败", e)
                })?
        }
        AuthMethod::OAuth2 => {
            authenticate_imap_xoauth2(client, &cfg.username, password, login_timeout).await?
        }
    };
    // 认证完成：立即释放秘密缓冲（协议库内部的一次性拷贝由其自身边界负责）。
    // password 是 secret 的借用，NLL 在此之后结束；drop(secret) 清零并释放缓冲。
    drop(secret);

    // 启动与会话同生命周期的并发排空任务，持续消费 `async-imap 0.9.7` 的 `bounded(100)`
    // 未请求响应通道，防止单条命令期间收到 >100 条响应时读循环死锁（P0-1）；
    // 同时记录同步/写队列间隙收到的非零 `EXISTS`，避免进入 IDLE 前丢掉新邮件到达信号。
    let unsolicited_rx = session.unsolicited_responses.clone();
    let unsolicited_exists = Arc::new(AtomicBool::new(false));
    let unsolicited_exists_bg = Arc::clone(&unsolicited_exists);
    let _unsolicited_drain = UnsolicitedDrainGuard(tokio::spawn(async move {
        while let Ok(resp) = unsolicited_rx.recv().await {
            if matches!(resp, async_imap::types::UnsolicitedResponse::Exists(n) if n > 0) {
                unsolicited_exists_bg.store(true, Ordering::Release);
            }
        }
    }));

    let capabilities =
        negotiate_capabilities_and_id(&mut session, &cfg.account, &activity, receive).await?;

    // 上次会话停在 in_flight 的 op 与失联同处境：可重放的回到 pending，
    // 不可重放的落到 unknown 交用户裁决（ADR-0027 决策 2）。
    if let Some(store) = store_of(ctx) {
        let account = cfg.account.clone();
        let now = now_unix();
        match run_sync_blocking(move || store.recover_in_flight_ops(&account, now)).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                eprintln!("[maild/receive] 账户 {}: 收敛在途 op 失败: {error}", cfg.account);
            }
            Err(error) => {
                eprintln!("[maild/receive] 账户 {}: 收敛在途 op 任务失败: {error}", cfg.account);
            }
        }
    }

    // 会话内每文件夹状态（游标 / 对账标记 / 有界去重环）：常驻内存 O(folders)，
    // 与挂机时长无关（ADR-0041 决策 2）。跨重启的去重由 (account, folder_id, uid) 唯一索引兜底。
    let mut sync = SyncSession {
        account: &cfg.account,
        ctx,
        receive,
        activity: Arc::clone(&activity),
        capabilities,
        initial_sync_limit: cfg.initial_sync_limit,
        folders: HashMap::new(),
        selected: None,
        secondary_sweep_done: false,
    };

    // Scenario 10：若本地已缓存文件夹目录，先在单条 IMAP 连接上同步主收件箱（INBOX），
    // 让新邮件最快到达；随后再执行全量 `LIST` 刷新目录并扫次级文件夹。
    let cached_primary = load_cached_primary_target(ctx, cfg).await;
    let mut pre_synced_primary: Option<String> = None;
    let mut online_announced = false;
    let mut cached_fallback: Option<SyncTarget> = None;
    if let Some((cached_target, cached_inboxes)) = cached_primary {
        *receive.inner.inbox_folders.lock().unwrap() = Some(cached_inboxes);
        receive.set_state(ctx, AccountStateKind::Online);
        receive.set_online(true);
        online_announced = true;
        unsolicited_exists.store(false, Ordering::Release);
        match sync.sync_folder(&mut session, &cached_target).await {
            Ok(()) => {
                pre_synced_primary = Some(cached_target.name.clone());
                cached_fallback = Some(cached_target);
            }
            Err(error) => {
                if receive.is_shutdown() {
                    let _ = tokio::time::timeout(LOGOUT_TIMEOUT, session.logout()).await;
                    return Ok(ServeExit::Shutdown);
                }
                if activity.is_poisoned() {
                    return Err(error);
                }
                eprintln!(
                    "[maild/receive] 账户 {}: 缓存主文件夹 {} 优先同步失败，回退 LIST 后重试: {error}",
                    cfg.account, cached_target.display_name
                );
                sync.selected = None;
            }
        }
    }

    // LIST → 单事务登记文件夹 → 决定本次会话的同步目标。targets[0] 用于挂 IDLE。
    let mut targets = match discover_folders(&mut session, cfg, ctx, receive, &activity).await {
        Ok(mut targets) if !targets.is_empty() => {
            targets.truncate(MAX_SYNCED_FOLDERS);
            targets
        }
        result => {
            if let Err(error) = result {
                if receive.is_shutdown() {
                    let _ = tokio::time::timeout(LOGOUT_TIMEOUT, session.logout()).await;
                    return Ok(ServeExit::Shutdown);
                }
                if activity.is_poisoned() {
                    return Err(error);
                }
                eprintln!(
                    "[maild/receive] 账户 {}: LIST 失败，退回单信箱: {error}",
                    cfg.account
                );
            }
            vec![cached_fallback.unwrap_or_else(|| fallback_target(cfg))]
        }
    };

    let mut sync_rx = receive.sync_rx();
    let mut sweep_rx = receive.sweep_rx();
    if receive.has_queued_manual_sync() {
        sync_rx.mark_changed();
    }
    if !online_announced {
        receive.set_state(ctx, AccountStateKind::Online);
        receive.set_online(true);
    }

    let mut shutdown_rx = receive.shutdown_rx();
    let mut reauth_rx = receive.reauth_rx();
    let mut wake_rx = receive.wake_rx();
    // 接收端独占到本次连接结束；断线后请求方会收到 oneshot 断开而不是静默丢弃。
    let mut search_rx = receive.inner.search_rx.lock().await;
    let mut fetch_rx = receive.inner.fetch_rx.lock().await;
    // sweep 周期设下界，防配置成 0 把连接烧成忙循环。
    let sweep_interval = Duration::from_secs(cfg.folder_poll_secs.max(30));
    // 首次连接立刻扫一遍非主文件夹。
    let mut next_sweep = tokio::time::Instant::now();

    if cfg.idle {
        loop {
            if receive.is_shutdown() {
                let _ = tokio::time::timeout(LOGOUT_TIMEOUT, session.logout()).await;
                return Ok(ServeExit::Shutdown);
            }
            if pre_synced_primary.take().as_deref() != Some(targets[0].name.as_str()) {
                unsolicited_exists.store(false, Ordering::Release);
                sync.sync_folder(&mut session, &targets[0]).await?;
            }
            if tokio::time::Instant::now() >= next_sweep {
                sync.sweep_secondary_folders(&mut session, &mut targets, false)
                    .await?;
                next_sweep = tokio::time::Instant::now() + sweep_interval;
            }
            // 写队列在 IDLE 之间的间隙执行：读写因此天然串行，
            // IMAP 会话的选中状态不需要并发保护（ADR-0027 决策 8）。
            drain_pending_ops(
                &mut session,
                &cfg.account,
                ctx,
                &mut sync.selected,
                capabilities,
                &activity,
                receive,
            )
            .await?;
            // 清完队列可能已经离开首个文件夹，IDLE 必须挂回去。
            ensure_selected(
                &mut session,
                &mut sync.selected,
                &targets[0].name,
                capabilities.condstore,
                &activity,
                receive,
            )
            .await?;
            drain_unsolicited(&session);
            // 进入 IDLE 前清除 SELECT 缓存的 `uid_next`：IDLE 期间随时可能有新邮件到达，
            // 唤醒后的 `sync_folder` 绝不能拿 IDLE 之前的旧 `uid_next` 短路跳过同步。
            if let Some(current) = sync.selected.as_mut() {
                current.uid_next = None;
            }
            // 若在同步/写队列间隙收到了新的 `* N EXISTS` 推送，立即补拉一轮再挂 IDLE。
            if unsolicited_exists.swap(false, Ordering::AcqRel) {
                continue;
            }

            let mut idle = session.idle();
            tokio::time::timeout(stage_timeouts().idle_init, idle.init())
                .await
                .map_err(|_| {
                    activity.mark_poisoned();
                    crate::diag_log::health().record_imap_timeout();
                    ReceiveError::new(AccountDetailCode::IdleTimeout, "IDLE 启动超时")
                })?
                .map_err(stage(AccountDetailCode::IdleFailed, "IDLE 失败"))?;
            let (waiter, stop) = idle.wait();
            // sweep 到期要能把 IDLE 叫醒；续期点再按 RFC 2177 封顶 25 分钟。
            let until_sweep = next_sweep.saturating_duration_since(tokio::time::Instant::now());
            let idle_for = until_sweep
                .min(IDLE_RENEW_INTERVAL)
                .max(Duration::from_secs(1));
            tokio::select! {
                res = waiter => {
                    drop(stop);
                    if let Err(e) = res {
                        let _ = tokio::time::timeout(stage_timeouts().idle_done, idle.done()).await;
                        return Err(ReceiveError::with_detail(
                            AccountDetailCode::IdleFailed,
                            "IDLE 出错",
                            e,
                        ));
                    }
                    session = finish_idle(idle, &activity).await?;
                }
                _ = tokio::time::sleep(idle_for) => {
                    drop(stop);
                    session = finish_idle(idle, &activity).await?;
                }
                _ = wake_rx.changed() => {
                    drop(stop);
                    session = finish_idle(idle, &activity).await?;
                }
                _ = sweep_rx.changed() => {
                    drop(stop);
                    session = finish_idle(idle, &activity).await?;
                    next_sweep = tokio::time::Instant::now();
                }
                _ = sync_rx.changed() => {
                    drop(stop);
                    session = finish_idle(idle, &activity).await?;
                    match sync.refresh_on_wake(&mut session, cfg, receive, &mut targets).await? {
                        Some(true) => next_sweep = tokio::time::Instant::now() + sweep_interval,
                        Some(false) => {}
                        None => next_sweep = tokio::time::Instant::now(),
                    }
                }
                request = search_rx.recv() => {
                    drop(stop);
                    session = finish_idle(idle, &activity).await?;
                    if let Some(request) = request {
                        serve_server_search(
                            &mut session,
                            &cfg.account,
                            &mut sync.selected,
                            capabilities,
                            &activity,
                            receive,
                            request,
                        )
                        .await?;
                    }
                }
                request = fetch_rx.recv() => {
                    drop(stop);
                    session = finish_idle(idle, &activity).await?;
                    if let Some(request) = request {
                        sync.serve_fetch_by_uid(&mut session, &targets, request).await?;
                    }
                }
                _ = wait_proxy_changed(proxy_rx) => {
                    drop(stop);
                    if let Ok(mut session) = finish_idle(idle, &activity).await {
                        let _ = tokio::time::timeout(LOGOUT_TIMEOUT, session.logout()).await;
                    }
                    return Ok(ServeExit::ProxyChanged);
                }
                _event = wait_network_wake(network_rx) => {
                    drop(stop);
                    let probe_timeout = stage_timeouts().network_wake_probe;
                    match finish_idle_with_timeout(idle, &activity, probe_timeout).await {
                        Ok(recovered) => {
                            session = recovered;
                            if probe_session_noop(&mut session, &activity, receive, probe_timeout)
                                .await
                                .is_err()
                            {
                                return Ok(ServeExit::NetworkChanged);
                            }
                        }
                        Err(_) => {
                            return Ok(ServeExit::NetworkChanged);
                        }
                    }
                }
                _ = reauth_rx.changed() => {
                    drop(stop);
                    if let Ok(mut session) = finish_idle(idle, &activity).await {
                        let _ = tokio::time::timeout(LOGOUT_TIMEOUT, session.logout()).await;
                    }
                    return Ok(ServeExit::ReauthRequired);
                }
                _ = shutdown_rx.changed() => {
                    drop(stop);
                    if let Ok(mut session) = finish_idle(idle, &activity).await {
                        let _ = tokio::time::timeout(LOGOUT_TIMEOUT, session.logout()).await;
                    }
                    return Ok(ServeExit::Shutdown);
                }
            }
        }
    } else {
        // 每次连接先立即抓取一次（若已通过缓存目录完成 INBOX-first 预同步则跳过重复抓取），
        // 之后由共享 scheduler 产生固定延迟 tick。
        if pre_synced_primary.take().as_deref() != Some(targets[0].name.as_str()) {
            sync.sync_folder(&mut session, &targets[0]).await?;
        }
        drain_pending_ops(
            &mut session,
            &cfg.account,
            ctx,
            &mut sync.selected,
            capabilities,
            &activity,
            receive,
        )
        .await?;
        let scheduler = scheduler.ok_or_else(|| {
            ReceiveError::new(AccountDetailCode::PollFailed, "轮询 receive 缺少 scheduler 服务")
        })?;
        let (tick_tx, mut tick_rx) = mpsc::channel(1);
        let account = cfg.account.clone();
        let _poll_job = scheduler
            .schedule_account(
                account,
                ScheduleSpec::Interval {
                    every: Duration::from_secs(cfg.poll_secs.max(1)),
                    initial: InitialDelay::AfterPeriod,
                    jitter: JitterPolicy::Default,
                },
                move |_| {
                    let tick_tx = tick_tx.clone();
                    Box::pin(async move {
                        match tick_tx.try_send(()) {
                            Ok(()) | Err(mpsc::error::TrySendError::Full(())) => Ok(()),
                            Err(mpsc::error::TrySendError::Closed(())) => {
                                Err(ScheduleError::Cancelled)
                            }
                        }
                    })
                },
            )
            .map_err(|error| {
                ReceiveError::new(AccountDetailCode::PollFailed, format!("注册轮询任务失败: {error}"))
            })?;

        loop {
            drain_unsolicited(&session);
            if let Some(current) = sync.selected.as_mut() {
                current.uid_next = None;
            }
            // 轮询路径的一轮完整同步：首个文件夹 → 到期则 sweep → 清写队列。
            let full_round = tokio::select! {
                tick = tick_rx.recv() => {
                    if tick.is_none() {
                        return Err(ReceiveError::new(
                            AccountDetailCode::PollFailed,
                            "轮询 scheduler 通道已关闭",
                        ));
                    }
                    true
                }
                _ = sync_rx.changed() => {
                    match sync.refresh_on_wake(&mut session, cfg, receive, &mut targets).await? {
                        Some(all) => {
                            if all {
                                next_sweep = tokio::time::Instant::now() + sweep_interval;
                            }
                            false
                        }
                        None => {
                            next_sweep = tokio::time::Instant::now();
                            true
                        }
                    }
                }
                _ = wake_rx.changed() => {
                    drain_pending_ops(
                        &mut session,
                        &cfg.account,
                        ctx,
                        &mut sync.selected,
                        capabilities,
                        &activity,
                        receive,
                    )
                    .await?;
                    false
                }
                _ = sweep_rx.changed() => {
                    next_sweep = tokio::time::Instant::now();
                    true
                }
                request = search_rx.recv() => {
                    if let Some(request) = request {
                        serve_server_search(
                            &mut session,
                            &cfg.account,
                            &mut sync.selected,
                            capabilities,
                            &activity,
                            receive,
                            request,
                        )
                        .await?;
                    }
                    false
                }
                request = fetch_rx.recv() => {
                    if let Some(request) = request {
                        sync.serve_fetch_by_uid(&mut session, &targets, request).await?;
                    }
                    false
                }
                _ = reauth_rx.changed() => {
                    let _ = tokio::time::timeout(LOGOUT_TIMEOUT, session.logout()).await;
                    return Ok(ServeExit::ReauthRequired);
                }
                _ = wait_proxy_changed(proxy_rx) => {
                    let _ = tokio::time::timeout(LOGOUT_TIMEOUT, session.logout()).await;
                    return Ok(ServeExit::ProxyChanged);
                }
                _event = wait_network_wake(network_rx) => {
                    let probe_timeout = stage_timeouts().network_wake_probe;
                    if probe_session_noop(&mut session, &activity, receive, probe_timeout)
                        .await
                        .is_err()
                    {
                        return Ok(ServeExit::NetworkChanged);
                    }
                    true
                }
                _ = shutdown_rx.changed() => {
                    let _ = tokio::time::timeout(LOGOUT_TIMEOUT, session.logout()).await;
                    return Ok(ServeExit::Shutdown);
                }
            };
            if !full_round {
                continue;
            }
            sync.sync_folder(&mut session, &targets[0]).await?;
            if tokio::time::Instant::now() >= next_sweep {
                sync.sweep_secondary_folders(&mut session, &mut targets, false)
                    .await?;
                next_sweep = tokio::time::Instant::now() + sweep_interval;
            }
            drain_pending_ops(
                &mut session,
                &cfg.account,
                ctx,
                &mut sync.selected,
                capabilities,
                &activity,
                receive,
            )
            .await?;
        }
    }
}

/// 结束一次 IDLE 并取回会话。`DONE` 之后等不到 tagged 应答 = 连接已死（ADR-0041 决策 3）。
async fn finish_idle(
    idle: async_imap::extensions::idle::Handle<Conn>,
    activity: &IoActivity,
) -> Result<async_imap::Session<Conn>, ReceiveError> {
    finish_idle_with_timeout(idle, activity, stage_timeouts().idle_done).await
}

async fn finish_idle_with_timeout(
    idle: async_imap::extensions::idle::Handle<Conn>,
    activity: &IoActivity,
    timeout: Duration,
) -> Result<async_imap::Session<Conn>, ReceiveError> {
    tokio::time::timeout(timeout, idle.done())
        .await
        .map_err(|_| {
            activity.mark_poisoned();
            crate::diag_log::health().record_imap_timeout();
            ReceiveError::new(
                AccountDetailCode::IdleTimeout,
                "IDLE done 超时（连接可能已失效）",
            )
        })?
        .map_err(stage(AccountDetailCode::IdleFailed, "IDLE done 失败"))
}

/// 休眠唤醒 / 网络切换后发 `NOOP` 短超时探活：存活则立即继续补同步，失败或超时则作废重建。
async fn probe_session_noop(
    session: &mut async_imap::Session<Conn>,
    activity: &IoActivity,
    receive: &Receive,
    timeout: Duration,
) -> Result<(), ReceiveError> {
    with_control_timeout(activity, receive, timeout, session.noop())
        .await
        .map_err(fixed(AccountDetailCode::SyncFailed, "休眠唤醒 NOOP 探活超时"))?
        .map_err(sync_stage("休眠唤醒 NOOP 探活失败"))
}

/// 丢弃积压的未请求响应（只为释放内存；新邮件由 IDLE / 增量同步发现）。
fn drain_unsolicited(session: &async_imap::Session<Conn>) {
    while session.unsolicited_responses.try_recv().is_ok() {}
}

/// IMAP 引用串：`\` 与 `"` 转义后加双引号。
fn imap_quoted(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// 在当前连接上执行一次服务器检索并回传结果（ADR-0029 决策 11）。
///
/// 业务级拒绝（NO/BAD）回给请求方而不带走收信连接；但若命令超时导致帧状态未定义
/// （`activity.is_poisoned()`），必须返回致命错误立即作废并重建会话（P1-5）。
#[allow(clippy::too_many_arguments)]
async fn serve_server_search(
    session: &mut async_imap::Session<Conn>,
    account: &str,
    selected: &mut Selected,
    capabilities: ServerCapabilities,
    activity: &IoActivity,
    receive: &Receive,
    request: ServerSearchRequest,
) -> Result<(), ReceiveError> {
    let outcome = run_server_search(
        session,
        account,
        selected,
        capabilities,
        activity,
        receive,
        &request.folder,
        &request.query,
        request.since,
        request.until,
    )
    .await;
    let _ = request.reply.send(outcome);
    if activity.is_poisoned() {
        return Err(ReceiveError::new(
            AccountDetailCode::SyncFailed,
            "服务器检索超时，重建 IMAP 会话",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_server_search(
    session: &mut async_imap::Session<Conn>,
    account: &str,
    selected: &mut Selected,
    capabilities: ServerCapabilities,
    activity: &IoActivity,
    receive: &Receive,
    folder: &str,
    query: &str,
    since: Option<u64>,
    until: Option<u64>,
) -> Result<Vec<MessageSummary>, String> {
    // 服务器检索是 RPC，报错仍是协议 `error.message`（ADR-0048 L6 不涉及）。
    ensure_selected(
        session,
        selected,
        folder,
        capabilities.condstore,
        activity,
        receive,
    )
    .await
    .map_err(|error| error.to_string())?;
    // 非 ASCII 查询必须声明字符集。RFC 3501 严格来说要求用 literal 传 8bit，
    // 但那需要续行握手；这里用 `CHARSET UTF-8` + 引用串，服务器不接受时回 BAD，
    // 原样透出给用户，而不是假装搜过了（ADR-0029 决策 11）。
    let criteria = if query.is_ascii() {
        format!("TEXT {}", imap_quoted(query))
    } else {
        format!("CHARSET UTF-8 TEXT {}", imap_quoted(query))
    };
    let control_timeout = stage_timeouts().control_command;
    let data_timeout = stage_timeouts().data_inactivity;
    let hits = with_control_timeout(activity, receive, control_timeout, session.uid_search(criteria))
        .await
        .map_err(|_| "服务器检索超时".to_string())?
        .map_err(|error| format!("服务器检索失败: {error}"))?;
    let mut uids: Vec<u32> = hits.into_iter().collect();
    // 最近的在前，并且有上限——服务器可能命中整个信箱。
    uids.sort_unstable_by(|left, right| right.cmp(left));
    uids.truncate(crate::search::MAX_SERVER_SEARCH_HITS);
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    let set = uids.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
    let fetches = with_inactivity_timeout(
        activity,
        receive,
        data_timeout,
        session.uid_fetch(set, "(UID FLAGS INTERNALDATE BODY.PEEK[HEADER])"),
    )
    .await
    .map_err(|_| "服务器检索取头超时".to_string())?
    .map_err(|error| format!("服务器检索取头失败: {error}"))?;
    futures::pin_mut!(fetches);
    let now = now_unix();
    let max_arrival = now.saturating_add(mime::DATE_FUTURE_TOLERANCE_SECS);
    let mut out: Vec<MessageSummary> = Vec::new();
    while let Some(fetch) = with_inactivity_timeout(activity, receive, data_timeout, fetches.next())
        .await
        .map_err(|_| "服务器检索取头超时".to_string())?
    {
        let fetch = fetch.map_err(|error| format!("服务器检索取头出错: {error}"))?;
        let Some(uid) = fetch.uid else { continue };
        let header = fetch.header().unwrap_or_default().to_vec();
        let received_at = fetch
            .internal_date()
            .and_then(|dt| u64::try_from(dt.timestamp()).ok())
            .filter(|ts| (mime::EARLIEST_PLAUSIBLE_DATE_SECS..=max_arrival).contains(ts))
            .unwrap_or(0);
        let account_owned = account.to_string();
        let uid_str = uid.to_string();
        let mut message = run_sync_blocking(move || {
            parse_message_at(&account_owned, &uid_str, &header, received_at)
        })
        .await
        .map_err(|error| format!("服务器检索头解析任务失败: {error}"))?;
        message.folder = folder.to_string();
        apply_flags(&mut message, &fetch);
        // 有可信 INTERNALDATE 时按标准 sort_key 锚定；服务器省去 INTERNALDATE 时仍挡住远未来伪造 Date。
        message.sort_at = if received_at > 0 {
            mime::sort_key(message.date_at, received_at)
        } else {
            message
                .date_at
                .filter(|date| *date <= max_arrival)
                .unwrap_or(0)
        };
        let summary = MessageSummary::from(&message);
        if since.is_some_and(|bound| summary.sort_at < bound)
            || until.is_some_and(|bound| summary.sort_at > bound)
        {
            continue;
        }
        out.push(summary);
    }
    out.sort_by_key(|summary| std::cmp::Reverse(summary.sort_at));
    Ok(out)
}

fn emit_folder_mailbox_changed(ctx: &Context, account: &str, folder: &str) {
    emit_mailbox_changed(
        ctx,
        "folder",
        (!account.is_empty()).then(|| account.to_string()),
        (!folder.is_empty()).then(|| folder.to_string()),
    );
}

/// 与服务器对账标记位，并发现已被其他客户端 `EXPUNGE` 的消息。
///
/// - 非 CONDSTORE 或首次对账（无 `stored_modseq`）：`UID FETCH 1:* (UID FLAGS)` 全量对账标记与存在性；
/// - QRESYNC 服务器：`UID FETCH 1:* (UID FLAGS) (CHANGEDSINCE M VANISHED)` 一次完成增量标记与 `VANISHED` 清理；
/// - 普通 CONDSTORE 服务器：先按 `CHANGEDSINCE` 同步标记变化，再用压缩本地 UID 集合（分块 `<= 1 KiB`，
///   绝不使用 `min:max`）发轻量 `UID FETCH <compressed_uids> (UID)` 做存在性对账，根除远端 `EXPUNGE` 僵尸邮件。
#[allow(clippy::too_many_arguments)]
async fn reconcile_folder_flags(
    session: &mut async_imap::Session<Conn>,
    target: &SyncTarget,
    folder_id: i64,
    account: &str,
    ctx: &Context,
    selected: &Selected,
    capabilities: ServerCapabilities,
    activity: &IoActivity,
    receive: &Receive,
) -> Result<(), ReceiveError> {
    let server_modseq = selected
        .as_ref()
        .filter(|current| current.name == target.name)
        .and_then(|current| current.highest_modseq);
    let stored_modseq = match store_of(ctx) {
        Some(store) => run_sync_blocking(move || store.folder_modseq(folder_id))
            .await
            .map_err(blocking_task_error("读取 modseq 任务失败"))?
            .map_err(store_stage("读取 modseq 失败"))?,
        None => return Ok(()),
    };

    let protect_after = now_unix().saturating_sub(RECONCILE_SKIP_SECS);
    // CONDSTORE 短路：HIGHESTMODSEQ 未变 = 无标记变化；但普通 CONDSTORE 仍需低频检查远端 EXPUNGE。
    if capabilities.condstore && server_modseq.is_some() && server_modseq == stored_modseq {
        if !capabilities.qresync {
            let outcome = reconcile_condstore_expunged(
                session,
                target,
                folder_id,
                account,
                ctx,
                protect_after,
                activity,
                receive,
            )
            .await?;
            if outcome.removed > 0 {
                eprintln!(
                    "[maild/receive] 账户 {account}: 文件夹 {} CONDSTORE 存在性对账 移除 {} / 保护 {}",
                    target.display_name, outcome.removed, outcome.protected
                );
            }
        }
        return Ok(());
    }

    let changed_since = capabilities.condstore.then_some(stored_modseq).flatten();

    // QRESYNC 优先路径：利用 `CHANGEDSINCE <modseq> VANISHED` 同步标记与已删除 UID。
    if capabilities.qresync {
        if let Some(modseq) = changed_since {
            match fetch_condstore_vanished(session, modseq, activity, receive).await {
                Ok((observed, vanished)) => {
                    let Some(store) = store_of(ctx) else {
                        return Ok(());
                    };
                    let (flag_outcome, vanished_outcome) = run_sync_blocking(move || {
                        let flag_outcome = store
                            .reconcile_flags(folder_id, &observed, false, protect_after)
                            .map_err(store_stage("对账写回失败"))?;
                        let vanished_outcome = store
                            .reconcile_vanished_uids(folder_id, &vanished, protect_after)
                            .map_err(store_stage("QRESYNC VANISHED 写回失败"))?;
                        store
                            .set_folder_modseq(folder_id, server_modseq)
                            .map_err(store_stage("写入 modseq 失败"))?;
                        Ok::<_, ReceiveError>((flag_outcome, vanished_outcome))
                    })
                    .await
                    .map_err(blocking_task_error("QRESYNC 对账任务失败"))??;
                    let removed = flag_outcome.removed + vanished_outcome.removed;
                    let protected = flag_outcome.protected + vanished_outcome.protected;
                    if flag_outcome.updated > 0 || removed > 0 {
                        eprintln!(
                            "[maild/receive] 账户 {account}: 文件夹 {} QRESYNC 对账 更新 {} / 移除 {} / 保护 {}",
                            target.display_name, flag_outcome.updated, removed, protected
                        );
                        emit_folder_mailbox_changed(ctx, account, &target.name);
                    }
                    return Ok(());
                }
                Err(error) => {
                    if activity.is_poisoned() || receive.is_shutdown() {
                        return Err(error);
                    }
                    eprintln!(
                        "[maild/receive] 账户 {account}: 文件夹 {} QRESYNC VANISHED 失败，回退压缩 UID-set 对账: {error}",
                        target.display_name
                    );
                }
            }
        }
    }

    let query = match changed_since {
        Some(modseq) => format!("(UID FLAGS) (CHANGEDSINCE {modseq})"),
        None => "(UID FLAGS)".to_string(),
    };

    let data_timeout = stage_timeouts().data_inactivity;
    let mut observed: Vec<(u32, ObservedFlags)> = Vec::new();
    {
        let fetches = with_inactivity_timeout(
            activity,
            receive,
            data_timeout,
            session.uid_fetch("1:*", query),
        )
        .await
        .map_err(fixed(AccountDetailCode::SyncFailed, "对账 FETCH 超时"))?
        .map_err(sync_stage("对账 FETCH 失败"))?;
        futures::pin_mut!(fetches);
        while let Some(fetch) =
            with_inactivity_timeout(activity, receive, data_timeout, fetches.next())
                .await
                .map_err(fixed(AccountDetailCode::SyncFailed, "对账 FETCH 流超时"))?
        {
            let fetch = fetch.map_err(sync_stage("对账 FETCH 流出错"))?;
            let Some(uid) = fetch.uid else { continue };
            let mut flags = ObservedFlags::default();
            for flag in fetch.flags() {
                match flag {
                    async_imap::types::Flag::Seen => flags.seen = true,
                    async_imap::types::Flag::Flagged => flags.flagged = true,
                    async_imap::types::Flag::Answered => flags.answered = true,
                    async_imap::types::Flag::Deleted => flags.deleted = true,
                    _ => {}
                }
            }
            observed.push((uid, flags));
        }
    }

    // 非 CONDSTORE 或首次无 modseq 轮次已拿到完整 UID 集合；CONDSTORE CHANGEDSINCE 轮次再补压缩 UID-set 存在性检查。
    let full = changed_since.is_none();
    let Some(store) = store_of(ctx) else {
        return Ok(());
    };
    let mut outcome = run_sync_blocking(move || {
        store.reconcile_flags(folder_id, &observed, full, protect_after)
    })
    .await
    .map_err(blocking_task_error("对账写回任务失败"))?
    .map_err(store_stage("对账写回失败"))?;
    let flags_mutated = outcome.updated > 0 || outcome.removed > 0;
    let mut expunge_emitted = false;
    if !full {
        match reconcile_condstore_expunged(
            session,
            target,
            folder_id,
            account,
            ctx,
            protect_after,
            activity,
            receive,
        )
        .await
        {
            Ok(expunge_outcome) => {
                expunge_emitted = expunge_outcome.removed > 0;
                outcome.removed += expunge_outcome.removed;
                outcome.protected += expunge_outcome.protected;
            }
            Err(error) => {
                if flags_mutated {
                    emit_folder_mailbox_changed(ctx, account, &target.name);
                }
                return Err(error);
            }
        }
    }
    if let Some(store) = store_of(ctx) {
        run_sync_blocking(move || store.set_folder_modseq(folder_id, server_modseq))
            .await
            .map_err(blocking_task_error("写入 modseq 任务失败"))?
            .map_err(store_stage("写入 modseq 失败"))?;
    }
    if outcome.updated > 0 || outcome.removed > 0 {
        eprintln!(
            "[maild/receive] 账户 {account}: 文件夹 {} 对账 更新 {} / 移除 {} / 保护 {}",
            target.display_name, outcome.updated, outcome.removed, outcome.protected
        );
        if !expunge_emitted {
            emit_folder_mailbox_changed(ctx, account, &target.name);
        }
    }
    Ok(())
}

/// 通过压缩本地 UID 集合（分块 `<= 1 KiB`，如 `50,50000:50020`）发 `UID FETCH <chunk> (UID)`，
/// 清除服务器已 `EXPUNGE` 但本地残留的邮件（尊重 `pending_ops` 与 `protect_after` 护栏）。
#[allow(clippy::too_many_arguments)]
async fn reconcile_condstore_expunged(
    session: &mut async_imap::Session<Conn>,
    target: &SyncTarget,
    folder_id: i64,
    account: &str,
    ctx: &Context,
    protect_after: u64,
    activity: &IoActivity,
    receive: &Receive,
) -> Result<crate::pending::ReconcileOutcome, ReceiveError> {
    let Some(store) = store_of(ctx) else {
        return Ok(crate::pending::ReconcileOutcome::default());
    };
    let local_uids = run_sync_blocking(move || store.folder_numeric_uids(folder_id))
        .await
        .map_err(blocking_task_error("读取本地 UID 列表任务失败"))?
        .map_err(store_stage("读取本地 UID 列表失败"))?;
    if local_uids.is_empty() {
        return Ok(crate::pending::ReconcileOutcome::default());
    }
    let chunks = compress_uid_set_chunks(&local_uids, MAX_UID_SET_CHUNK_BYTES);
    let mut present_uids = std::collections::HashSet::with_capacity(local_uids.len());
    for chunk in &chunks {
        let returned = fetch_uid_list(session, chunk, activity, receive).await?;
        present_uids.extend(returned);
    }
    let Some(store) = store_of(ctx) else {
        return Ok(crate::pending::ReconcileOutcome::default());
    };
    let outcome = run_sync_blocking(move || {
        store.reconcile_expunged_uids(folder_id, &local_uids, &present_uids, protect_after)
    })
    .await
    .map_err(blocking_task_error("清理远端 EXPUNGE 任务失败"))?
    .map_err(store_stage("清理远端 EXPUNGE 失败"))?;
    if outcome.removed > 0 {
        emit_folder_mailbox_changed(ctx, account, &target.name);
    }
    Ok(outcome)
}

/// QRESYNC `UID FETCH 1:* (UID FLAGS) (CHANGEDSINCE <modseq> VANISHED)`。
async fn fetch_condstore_vanished(
    session: &mut async_imap::Session<Conn>,
    modseq: u64,
    activity: &IoActivity,
    receive: &Receive,
) -> Result<(Vec<(u32, ObservedFlags)>, Vec<std::ops::RangeInclusive<u32>>), ReceiveError> {
    use async_imap::imap_proto::{AttributeValue, Response, Status};

    let data_timeout = stage_timeouts().data_inactivity;
    let cmd = format!("UID FETCH 1:* (UID FLAGS) (CHANGEDSINCE {modseq} VANISHED)");
    let request = with_inactivity_timeout(activity, receive, data_timeout, session.run_command(&cmd))
        .await
        .map_err(fixed(AccountDetailCode::SyncFailed, "QRESYNC FETCH 超时"))?
        .map_err(sync_stage("QRESYNC FETCH 失败"))?;

    let mut observed: Vec<(u32, ObservedFlags)> = Vec::new();
    let mut vanished: Vec<std::ops::RangeInclusive<u32>> = Vec::new();
    while let Some(response) =
        with_inactivity_timeout(activity, receive, data_timeout, session.read_response())
            .await
            .map_err(fixed(AccountDetailCode::SyncFailed, "QRESYNC FETCH 流超时"))?
    {
        let response = response.map_err(sync_stage("QRESYNC FETCH 流出错"))?;
        match response.parsed() {
            Response::Done {
                tag,
                status,
                information,
                ..
            } if tag == &request => {
                if *status == Status::Ok {
                    return Ok((observed, vanished));
                }
                return Err(sync_stage("QRESYNC FETCH 失败")(format_args!(
                    "{status:?} {}",
                    information.as_deref().unwrap_or_default()
                )));
            }
            Response::Data {
                status: Status::Bye,
                information,
                ..
            } => {
                return Err(sync_stage("QRESYNC FETCH 连接已断开")(
                    information.as_deref().unwrap_or_default(),
                ));
            }
            Response::Vanished { uids, .. } => {
                vanished.extend(uids.iter().cloned());
            }
            Response::Fetch(_, attrs) => {
                let mut uid = None;
                let mut flags = ObservedFlags::default();
                for attr in attrs {
                    match attr {
                        AttributeValue::Uid(value) => uid = Some(*value),
                        AttributeValue::Flags(list) => {
                            for flag in list {
                                match flag.as_ref() {
                                    "\\Seen" => flags.seen = true,
                                    "\\Flagged" => flags.flagged = true,
                                    "\\Answered" => flags.answered = true,
                                    "\\Deleted" => flags.deleted = true,
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(uid) = uid {
                    observed.push((uid, flags));
                }
            }
            _ => {}
        }
    }
    Err(ReceiveError::new(
        AccountDetailCode::SyncFailed,
        "QRESYNC FETCH 未收到命令完成响应",
    ))
}

/// 单次因果波最多合并的 `Flag` pending_ops 条数（`Move`/`Append` 始终单条执行，P1-19）。
const MAX_FLAG_OP_WAVE: usize = 256;

fn flag_sort_key(flag: crate::pending::MessageFlag) -> u8 {
    match flag {
        crate::pending::MessageFlag::Seen => 0,
        crate::pending::MessageFlag::Flagged => 1,
        crate::pending::MessageFlag::Answered => 2,
        crate::pending::MessageFlag::Deleted => 3,
    }
}

#[derive(Debug)]
struct CoalescedFlagTarget {
    uid: u32,
    flag: crate::pending::MessageFlag,
    final_value: bool,
    /// 该 `(uid, flag)` 在本波内按 `op.id` 升序排列的原始 op 列表。
    ops: Vec<PendingOp>,
}

#[derive(Debug)]
struct FlagWaveChunk {
    flag: crate::pending::MessageFlag,
    value: bool,
    uid_set: String,
    targets: Vec<CoalescedFlagTarget>,
}

/// 将同一 `(account, folder)` 因果波内的 `Flag` op 合并为最小数量的压缩 UID-set 命令块：
/// - 对同一 `(uid, flag)` 的多次/相反操作（如 `Seen -> Unseen`）严格保留最终意图；
/// - 相同 `(flag, value)` 的不同 UID 按连续区间压缩（如 `1:50`）并分块 `<= max_chunk_bytes`。
fn plan_flag_wave_chunks(wave: Vec<PendingOp>, max_chunk_bytes: usize) -> Vec<FlagWaveChunk> {
    use std::collections::BTreeMap;

    let mut by_uid_flag: BTreeMap<(u32, u8), CoalescedFlagTarget> = BTreeMap::new();
    for op in wave {
        let Ok(uid) = op.uid.parse::<u32>() else {
            continue;
        };
        let Some(payload) = op.flag_payload() else {
            continue;
        };
        let key = (uid, flag_sort_key(payload.flag));
        match by_uid_flag.get_mut(&key) {
            Some(existing) => {
                existing.final_value = payload.value;
                existing.ops.push(op);
            }
            None => {
                by_uid_flag.insert(
                    key,
                    CoalescedFlagTarget {
                        uid,
                        flag: payload.flag,
                        final_value: payload.value,
                        ops: vec![op],
                    },
                );
            }
        }
    }

    let mut by_action: BTreeMap<(u8, bool), (crate::pending::MessageFlag, Vec<CoalescedFlagTarget>)> =
        BTreeMap::new();
    for target in by_uid_flag.into_values() {
        let key = (flag_sort_key(target.flag), target.final_value);
        by_action
            .entry(key)
            .or_insert_with(|| (target.flag, Vec::new()))
            .1
            .push(target);
    }

    let mut chunks = Vec::new();
    for (_, (flag, targets)) in by_action {
        chunks.extend(pack_flag_targets_into_chunks(
            flag,
            targets[0].final_value,
            targets,
            max_chunk_bytes,
        ));
    }
    chunks
}

fn pack_flag_targets_into_chunks(
    flag: crate::pending::MessageFlag,
    value: bool,
    targets: Vec<CoalescedFlagTarget>,
    max_chunk_bytes: usize,
) -> Vec<FlagWaveChunk> {
    if targets.is_empty() {
        return Vec::new();
    }
    let max_bytes = max_chunk_bytes.max(1);
    let mut runs: Vec<(String, Vec<CoalescedFlagTarget>)> = Vec::new();
    let mut current_run: Vec<CoalescedFlagTarget> = Vec::new();
    for target in targets {
        if let Some(last) = current_run.last() {
            if target.uid != last.uid.saturating_add(1) {
                let token = format_uid_run(&current_run);
                runs.push((token, std::mem::take(&mut current_run)));
            }
        }
        current_run.push(target);
    }
    if !current_run.is_empty() {
        let token = format_uid_run(&current_run);
        runs.push((token, current_run));
    }

    let mut chunks = Vec::new();
    let mut uid_set = String::new();
    let mut chunk_targets: Vec<CoalescedFlagTarget> = Vec::new();
    for (token, mut run_targets) in runs {
        if uid_set.is_empty() {
            uid_set.push_str(&token);
            chunk_targets.append(&mut run_targets);
        } else if uid_set.len() + 1 + token.len() <= max_bytes {
            uid_set.push(',');
            uid_set.push_str(&token);
            chunk_targets.append(&mut run_targets);
        } else {
            chunks.push(FlagWaveChunk {
                flag,
                value,
                uid_set: std::mem::take(&mut uid_set),
                targets: std::mem::take(&mut chunk_targets),
            });
            uid_set.push_str(&token);
            chunk_targets.append(&mut run_targets);
        }
    }
    if !uid_set.is_empty() {
        chunks.push(FlagWaveChunk {
            flag,
            value,
            uid_set,
            targets: chunk_targets,
        });
    }
    chunks
}

fn format_uid_run(run: &[CoalescedFlagTarget]) -> String {
    let start = run.first().expect("non-empty run").uid;
    let end = run.last().expect("non-empty run").uid;
    if start == end {
        start.to_string()
    } else {
        format!("{start}:{end}")
    }
}

async fn settle_flag_batch_async(
    ctx: &Context,
    settlements: Vec<(PendingOp, OpState, String)>,
    requeue_unexecuted: Vec<PendingOp>,
) {
    if settlements.is_empty() && requeue_unexecuted.is_empty() {
        return;
    }
    let Some(store) = store_of(ctx) else { return };
    let now = now_unix();
    let _ = run_sync_blocking(move || {
        let borrowed: Vec<(&PendingOp, OpState, &str)> = settlements
            .iter()
            .map(|(op, state, detail)| (op, *state, detail.as_str()))
            .collect();
        let requeued: Vec<&PendingOp> = requeue_unexecuted.iter().collect();
        match store.finish_flag_ops_batch(&borrowed, &requeued, now) {
            Ok(settled_states) => {
                for ((op, _, detail), settled) in settlements.iter().zip(settled_states) {
                    if settled != OpState::Done {
                        crate::diag_log::emit_line(&format!(
                            "[maild/receive] 账户 {}: op #{} ({}) → {}: {detail}",
                            op.account,
                            op.id,
                            op.kind.as_str(),
                            settled.as_str()
                        ));
                    }
                }
            }
            Err(error) => crate::diag_log::emit_line(&format!(
                "[maild/receive] 批量落定 {} 条 flag op 失败: {error}",
                settlements.len()
            )),
        }
    })
    .await;
}

/// 批量执行同一 `(account, folder)` 因果波内的幂等 `Flag` op（P1-19）：
/// - 单条压缩 `UID STORE <uid_set> ±FLAGS.SILENT (<flag>)`；
/// - 服务器返回 `NO`/`BAD` 时安全降级为按原始 `op.id` 逐条执行，保留精确 ADR-0027 逐条归因；
/// - 全部结算在单个 SQLite 事务内原子提交。
#[allow(clippy::too_many_arguments)]
async fn execute_flag_wave(
    session: &mut async_imap::Session<Conn>,
    ctx: &Context,
    wave: Vec<PendingOp>,
    selected: &mut Selected,
    capabilities: ServerCapabilities,
    activity: &IoActivity,
    receive: &Receive,
) -> Result<(), ReceiveError> {
    let folder = wave[0].folder.clone();
    if let Err(error) = select_mailbox(
        session,
        selected,
        &folder,
        capabilities.condstore,
        activity,
        receive,
    )
    .await
    {
        let (state, detail, fatal) = op_failure(op_select_prefix(&folder), &error);
        let settlements: Vec<(PendingOp, OpState, String)> = wave
            .into_iter()
            .map(|op| (op, state, detail.clone()))
            .collect();
        settle_flag_batch_async(ctx, settlements, Vec::new()).await;
        if let Some(fatal_error) = fatal {
            return Err(fatal_error);
        }
        return Ok(());
    }

    let chunks = plan_flag_wave_chunks(wave, MAX_UID_SET_CHUNK_BYTES);
    let mut settlements: Vec<(PendingOp, OpState, String)> = Vec::new();
    let mut chunks_iter = chunks.into_iter();
    while let Some(chunk) = chunks_iter.next() {
        let sign = if chunk.value { "+" } else { "-" };
        let query = format!("{sign}FLAGS.SILENT ({})", chunk.flag.imap_name());
        match drain_store(session, &chunk.uid_set, &query, activity, receive).await {
            Ok(()) => {
                for target in chunk.targets {
                    for op in target.ops {
                        settlements.push((op, OpState::Done, String::new()));
                    }
                }
            }
            Err(error) => {
                let (state, detail, fatal) = op_failure(OP_STORE_FAILED, &error);
                if let Some(fatal_error) = fatal {
                    for target in chunk.targets {
                        for op in target.ops {
                            settlements.push((op, state, detail.clone()));
                        }
                    }
                    let mut unexecuted: Vec<PendingOp> = Vec::new();
                    for rem in chunks_iter {
                        for target in rem.targets {
                            unexecuted.extend(target.ops);
                        }
                    }
                    settle_flag_batch_async(ctx, settlements, unexecuted).await;
                    return Err(fatal_error);
                }

                // 批量命令收到服务器明确拒绝（NO/BAD）：若仅单条 op 直接结算；
                // 否则按原始 `op.id` 升序安全回退逐条执行，确保合法 UID 成功且错误归因精确。
                let is_single_op = chunk.targets.len() == 1 && chunk.targets[0].ops.len() == 1;
                if is_single_op {
                    for target in chunk.targets {
                        for op in target.ops {
                            settlements.push((op, state, detail.clone()));
                        }
                    }
                    continue;
                }

                let mut fallback_ops: Vec<PendingOp> = chunk
                    .targets
                    .into_iter()
                    .flat_map(|target| target.ops)
                    .collect();
                fallback_ops.sort_by_key(|op| op.id);

                let mut fallback_iter = fallback_ops.into_iter();
                while let Some(op) = fallback_iter.next() {
                    let Some(payload) = op.flag_payload() else {
                        settlements.push((op, OpState::Failed, "flag 载荷无法解析".into()));
                        continue;
                    };
                    let op_sign = if payload.value { "+" } else { "-" };
                    let op_query = format!("{op_sign}FLAGS.SILENT ({})", payload.flag.imap_name());
                    match drain_store(session, &op.uid, &op_query, activity, receive).await {
                        Ok(()) => settlements.push((op, OpState::Done, String::new())),
                        Err(op_err) => {
                            let (op_state, op_detail, op_fatal) =
                                op_failure(OP_STORE_FAILED, &op_err);
                            settlements.push((op, op_state, op_detail));
                            if let Some(fatal_error) = op_fatal {
                                let mut unexecuted: Vec<PendingOp> = fallback_iter.collect();
                                for rem in chunks_iter {
                                    for target in rem.targets {
                                        unexecuted.extend(target.ops);
                                    }
                                }
                                settle_flag_batch_async(ctx, settlements, unexecuted).await;
                                return Err(fatal_error);
                            }
                        }
                    }
                }
            }
        }
    }

    settle_flag_batch_async(ctx, settlements, Vec::new()).await;
    Ok(())
}

/// 执行队列里的待办，直到清空。
///
/// 幂等的 `Flag` 待办按同一 `(account, folder)` 因果波批量执行并在单事务内原子落定；
/// 不可重放的 `Move` / `Append` 始终保持单条执行（P1-19）。
/// 连接类错误立刻中止整轮并向上传播——会话已经不可用，剩下的 op 留给重连后的下一轮
/// （它们会被 `recover_in_flight_ops` 收敛，ADR-0027 决策 2）。
async fn drain_pending_ops(
    session: &mut async_imap::Session<Conn>,
    account: &str,
    ctx: &Context,
    selected: &mut Selected,
    capabilities: ServerCapabilities,
    activity: &IoActivity,
    receive: &Receive,
) -> Result<(), ReceiveError> {
    loop {
        if receive.is_shutdown() {
            return Ok(());
        }
        let Some(store) = store_of(ctx) else {
            return Ok(());
        };
        let account_owned = account.to_string();
        let now = now_unix();
        let wave = run_sync_blocking(move || {
            store.claim_next_op_wave(&account_owned, MAX_FLAG_OP_WAVE, now)
        })
        .await
        .map_err(blocking_task_error("取出待办任务失败"))?
        .map_err(store_stage("取出待办失败"))?;
        if wave.is_empty() {
            return Ok(());
        }

        if wave.len() > 1 {
            execute_flag_wave(session, ctx, wave, selected, capabilities, activity, receive)
                .await?;
            continue;
        }

        let op = wave.into_iter().next().expect("wave len == 1");
        if op.folder.is_empty() {
            settle_op_async(ctx, op, OpState::Failed, "文件夹记录已丢失".to_string()).await;
            continue;
        }
        let (outcome, detail, fatal) =
            execute_op(session, &op, selected, capabilities, activity, receive).await;
        settle_op_async(ctx, op, outcome, detail).await;
        if let Some(error) = fatal {
            return Err(error);
        }
    }
}

// —— 写队列命令失败说明的前缀（ADR-0048 L6）——
// `listPendingOps` 摘要按同一张表拆出服务器原文（`detail_code = "server_rejected"`），两边不能漂移。
// `SELECT` 的前缀带文件夹名，见 [`op_select_prefix`]。
const OP_APPEND_FAILED: &str = "APPEND 失败";
const OP_STORE_FAILED: &str = "STORE 失败";
const OP_MOVE_FAILED: &str = "MOVE 失败";
const OP_COPY_FAILED: &str = "COPY 失败";
const OP_COPY_UNMARKED: &str = "COPY 已成功但标记删除失败";
const OP_EXPUNGE_FAILED: &str = "已复制并标记删除，EXPUNGE 失败";
const OP_FAILURE_PREFIXES: [&str; 6] = [
    OP_APPEND_FAILED,
    OP_STORE_FAILED,
    OP_MOVE_FAILED,
    OP_COPY_FAILED,
    OP_COPY_UNMARKED,
    OP_EXPUNGE_FAILED,
];

fn op_select_prefix(folder: &str) -> String {
    format!("SELECT {folder} 失败")
}

/// 写队列 op 失败说明里服务器给的原文（`前缀: 原文` 的后半段）。说明不是服务器命令失败
/// （用户放弃、载荷无法解析、文件夹记录丢失……）时为 `None`。老版本落库的说明同形，同样适用。
pub(crate) fn op_failure_server_text<'a>(folder: &str, detail: &'a str) -> Option<&'a str> {
    let select = op_select_prefix(folder);
    OP_FAILURE_PREFIXES
        .iter()
        .copied()
        .chain(std::iter::once(select.as_str()))
        .find_map(|prefix| detail.strip_prefix(prefix)?.strip_prefix(": "))
}

/// 一次写队列命令失败：按 IMAP 错误决定终态与是否连接级故障（ADR-0027 决策 2）。
/// 说明是 `前缀: 原文`；连接级故障另返回同一句的错误，让收信循环带着 code 掉线。
fn op_failure(
    prefix: impl std::fmt::Display,
    error: &async_imap::error::Error,
) -> (OpState, String, Option<ReceiveError>) {
    let (state, fatal) = classify_op_error(error);
    let failure = ReceiveError::with_detail(AccountDetailCode::SyncFailed, prefix, error);
    (state, failure.to_string(), fatal.then_some(failure))
}

async fn settle_op_async(ctx: &Context, op: PendingOp, outcome: OpState, detail: String) {
    let Some(store) = store_of(ctx) else { return };
    let now = now_unix();
    let _ = run_sync_blocking(move || match store.finish_op(&op, outcome, &detail, now) {
        Ok(settled) => {
            if settled != OpState::Done {
                crate::diag_log::emit_line(&format!(
                    "[maild/receive] 账户 {}: op #{} ({}) → {}: {detail}",
                    op.account,
                    op.id,
                    op.kind.as_str(),
                    settled.as_str()
                ));
            }
        }
        Err(error) => crate::diag_log::emit_line(&format!(
            "[maild/receive] 落定 op #{} 失败: {error}",
            op.id
        )),
    })
    .await;
}

/// 返回 (终态, 详情, 连接级故障)。连接级故障为 `Some` 时整轮中止、收信循环掉线。
async fn execute_op(
    session: &mut async_imap::Session<Conn>,
    op: &PendingOp,
    selected: &mut Selected,
    capabilities: ServerCapabilities,
    activity: &IoActivity,
    receive: &Receive,
) -> (OpState, String, Option<ReceiveError>) {
    let done = || (OpState::Done, String::new(), None);
    let timeouts = stage_timeouts();
    if op.kind == OpKind::Append {
        // APPEND 属于数据面大载荷上传：按不活动超时计时，允许慢代理连续上传大邮件（P1-5）。
        return match with_inactivity_timeout(
            activity,
            receive,
            timeouts.data_inactivity,
            session.append(&op.folder, op.payload.as_bytes()),
        )
        .await
        {
            Ok(Ok(())) => done(),
            Ok(Err(error)) => op_failure(OP_APPEND_FAILED, &error),
            Err(abort) => op_failure(OP_APPEND_FAILED, &imap_timeout_error(abort)),
        };
    }
    if let Err(error) = select_mailbox(
        session,
        selected,
        &op.folder,
        capabilities.condstore,
        activity,
        receive,
    )
    .await
    {
        // 服务器明确拒绝（文件夹不存在）= 命令根本没发出，是 failed 而不是未知——
        // 消息应该回到源文件夹，而不是留在「结果未知」的限台上等用户裁决。
        return op_failure(op_select_prefix(&op.folder), &error);
    }
    match op.kind {
        // 上面已提前返回。
        OpKind::Append => (OpState::Failed, "不可达".into(), None),
        OpKind::Flag => {
            let Some(payload) = op.flag_payload() else {
                return (OpState::Failed, "flag 载荷无法解析".into(), None);
            };
            let sign = if payload.value { "+" } else { "-" };
            let query = format!("{sign}FLAGS.SILENT ({})", payload.flag.imap_name());
            match drain_store(session, &op.uid, &query, activity, receive).await {
                Ok(()) => done(),
                Err(error) => op_failure(OP_STORE_FAILED, &error),
            }
        }
        OpKind::Move => {
            let Some(payload) = op.move_payload() else {
                return (OpState::Failed, "move 载荷无法解析".into(), None);
            };
            if capabilities.move_command {
                return match with_control_timeout(
                    activity,
                    receive,
                    timeouts.control_command,
                    session.uid_mv(&op.uid, &payload.target),
                )
                .await
                {
                    Ok(Ok(())) => done(),
                    Ok(Err(error)) => op_failure(OP_MOVE_FAILED, &error),
                    Err(abort) => op_failure(OP_MOVE_FAILED, &imap_timeout_error(abort)),
                };
            }
            // 降级链：COPY → +\Deleted →（仅在 UIDPLUS 下）UID EXPUNGE。
            match with_control_timeout(
                activity,
                receive,
                timeouts.control_command,
                session.uid_copy(&op.uid, &payload.target),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return op_failure(OP_COPY_FAILED, &error),
                Err(abort) => return op_failure(OP_COPY_FAILED, &imap_timeout_error(abort)),
            }
            if let Err(error) =
                drain_store(session, &op.uid, "+FLAGS.SILENT (\\Deleted)", activity, receive).await
            {
                let (state, detail, fatal) = op_failure(OP_COPY_UNMARKED, &error);
                // COPY 已经成功，源件是否清理未知——不能报成 failed（会把消息放回来）。
                let state = if state == OpState::Failed {
                    OpState::Unknown
                } else {
                    state
                };
                return (state, detail, fatal);
            }
            if !capabilities.uidplus {
                // 裸 EXPUNGE 会连带清除其他客户端标记 \Deleted 的邮件——那是别人的数据。
                return (
                    OpState::Done,
                    "服务器无 UIDPLUS：已复制并标记删除，未 EXPUNGE".into(),
                    None,
                );
            }
            match drain_expunge(session, &op.uid, activity, receive).await {
                Ok(()) => done(),
                Err(error) => {
                    // 同上：COPY 已成功，源件残留与否不改变「移动已完成」这个事实。
                    let (_, detail, fatal) = op_failure(OP_EXPUNGE_FAILED, &error);
                    (OpState::Done, detail, fatal)
                }
            }
        }
    }
}

/// 执行 `UID STORE <uid_set> <query>` 并严格校验 tagged `Done` 状态。
///
/// 注意：`async-imap 0.9.7` 的 `session.uid_store()` 内部 `parse_fetches` 仅按 `tag != command_tag`
/// 终止流，会静默吞掉 `NO`/`BAD` 终态；这里直接经 `run_command` + `read_response` 检查 `Status`，
/// 确保批量 `Flag` 的 `NO`/`BAD` 准确触发逐条回退与 ADR-0027 错误归因。
async fn drain_store(
    session: &mut async_imap::Session<Conn>,
    uid: &str,
    query: &str,
    activity: &IoActivity,
    receive: &Receive,
) -> Result<(), async_imap::error::Error> {
    use async_imap::error::Error;
    use async_imap::imap_proto::{Response, Status};

    let timeout = stage_timeouts().control_command;
    let cmd = format!("UID STORE {uid} {query}");
    with_control_timeout(activity, receive, timeout, async {
        let request = session.run_command(&cmd).await?;
        while let Some(response) = session.read_response().await {
            let response = response?;
            match response.parsed() {
                Response::Done {
                    tag,
                    status,
                    information,
                    ..
                } if tag == &request => {
                    let info = information.as_deref().unwrap_or_default().to_string();
                    return match status {
                        Status::Ok => Ok(()),
                        Status::No => Err(Error::No(info)),
                        Status::Bad => Err(Error::Bad(info)),
                        _ => Err(Error::ConnectionLost),
                    };
                }
                Response::Data {
                    status: Status::Bye,
                    ..
                } => return Err(Error::ConnectionLost),
                _ => {}
            }
        }
        Err(Error::ConnectionLost)
    })
    .await
    .map_err(imap_timeout_error)?
}

async fn drain_expunge(
    session: &mut async_imap::Session<Conn>,
    uid: &str,
    activity: &IoActivity,
    receive: &Receive,
) -> Result<(), async_imap::error::Error> {
    let timeout = stage_timeouts().control_command;
    with_control_timeout(activity, receive, timeout, async {
        let expunged = session.uid_expunge(uid).await?;
        futures::pin_mut!(expunged);
        while let Some(item) = expunged.next().await {
            item?;
        }
        Ok(())
    })
    .await
    .map_err(imap_timeout_error)?
}

/// 按 `tls` 模式建立连接：
/// - none：明文
/// - starttls：手动协商（greeting → `a0 STARTTLS` → OK → 就地 TLS 握手）
/// - implicit：直接 TLS 握手（993）
#[cfg(test)]
async fn connect_client(cfg: &ReceiveConfig) -> Result<Client<Conn>, ReceiveError> {
    connect_client_with_proxy(cfg, &ProxyConnector::direct_only())
        .await
        .map(|(client, _)| client)
}

async fn connect_raw_with_proxy(
    cfg: &ReceiveConfig,
    connector: &ProxyConnector,
) -> Result<(Conn, Arc<IoActivity>), ReceiveError> {
    let stream = connect_via_proxy(cfg, connector).await?;
    // 握手阶段同样可能撞上半开连接：整体设上限（ADR-0041 决策 3）。
    let conn = tokio::time::timeout(stage_timeouts().handshake, negotiate(cfg, stream))
        .await
        .map_err(fixed(AccountDetailCode::TlsTimeout, "TLS / STARTTLS 握手超时"))??;
    let activity = IoActivity::new();
    let wrapped: Conn = Box::new(ActivityIo {
        inner: conn,
        activity: Arc::clone(&activity),
    });
    Ok((wrapped, activity))
}

async fn connect_client_with_proxy(
    cfg: &ReceiveConfig,
    connector: &ProxyConnector,
) -> Result<(Client<Conn>, Arc<IoActivity>), ReceiveError> {
    let (wrapped, activity) = connect_raw_with_proxy(cfg, connector).await?;
    Ok((Client::new(wrapped), activity))
}

/// 经 [`ProxyConnector`] 建立直连或代理隧道（单地址 10s、总计 20s，含 TCP keepalive）。
async fn connect_via_proxy(
    cfg: &ReceiveConfig,
    connector: &ProxyConnector,
) -> Result<ProxyStream, ReceiveError> {
    let timeouts = stage_timeouts();
    let prefix = format!("连接 {}:{} 失败", cfg.server, cfg.port);
    let scheme = if cfg.tls == "implicit" {
        TargetScheme::Imaps
    } else {
        TargetScheme::Imap
    };
    let target = ProxyTarget::new(&cfg.server, cfg.port, scheme);
    let opts = ConnectOptions {
        connect_per_addr: timeouts.connect_per_addr,
        connect_total: timeouts.connect_total,
        proxy_handshake: timeouts.handshake,
        tcp_nodelay: true,
        tcp_keepalive: true,
        addr_policy: None,
    };
    connector
        .connect(&target, opts)
        .await
        .map(|(stream, _route)| stream)
        .map_err(|error| map_proxy_error(&prefix, error))
}

fn map_proxy_error(prefix: &str, error: ProxyError) -> ReceiveError {
    match error.kind {
        ProxyErrorKind::DirectConnectFailed | ProxyErrorKind::AddressBlocked => match error.detail {
            Some(detail) if !detail.is_empty() => {
                ReceiveError::with_detail(AccountDetailCode::ConnectFailed, prefix, detail)
            }
            _ => ReceiveError::new(
                AccountDetailCode::ConnectFailed,
                format!("{prefix}: {}", error.message),
            ),
        },
        ProxyErrorKind::DirectConnectTimeout => ReceiveError::new(
            AccountDetailCode::ConnectTimeout,
            format!("{prefix}: {}", error.message),
        ),
        ProxyErrorKind::ProxyConnectFailed | ProxyErrorKind::ProxyTimeout => match error.detail {
            Some(detail) if !detail.is_empty() => {
                ReceiveError::with_detail(AccountDetailCode::ProxyConnectFailed, prefix, detail)
            }
            _ => ReceiveError::new(
                AccountDetailCode::ProxyConnectFailed,
                format!("{prefix}: {}", error.message),
            ),
        },
        ProxyErrorKind::AuthRequired => ReceiveError::new(
            AccountDetailCode::ProxyAuthFailed,
            format!("{prefix}: {}", error.message),
        ),
        ProxyErrorKind::TunnelFailed | ProxyErrorKind::InvalidConfig => match error.detail {
            Some(detail) if !detail.is_empty() => {
                ReceiveError::with_detail(AccountDetailCode::ProxyTunnelFailed, prefix, detail)
            }
            _ => ReceiveError::new(
                AccountDetailCode::ProxyTunnelFailed,
                format!("{prefix}: {}", error.message),
            ),
        },
    }
}

async fn negotiate(cfg: &ReceiveConfig, stream: ProxyStream) -> Result<Conn, ReceiveError> {
    match cfg.tls.as_str() {
        "implicit" => {
            let conn = build_tls_connector(cfg)?;
            let mut tls = conn
                .connect(&cfg.server, stream)
                .await
                .map_err(stage(AccountDetailCode::TlsFailed, "TLS 握手失败"))?;
            // RFC 8314 §3.3 / async-imap 0.9.7：隐式 TLS 建立后必须先消费并校验一次
            // untagged greeting，否则 `authenticate("XOAUTH2", ...)` 会因误读欢迎行而永久卡死。
            let greeting = read_line_exact(&mut tls)
                .await
                .map_err(line_stage(AccountDetailCode::GreetingInvalid, "读 greeting 失败"))?;
            if !greeting.starts_with("* OK") && !greeting.starts_with("* PREAUTH") {
                if cfg.auth == AuthMethod::OAuth2 {
                    return Err(ReceiveError::new(
                        AccountDetailCode::GreetingInvalid,
                        "IMAP greeting 异常",
                    ));
                }
                return Err(ReceiveError::with_detail(
                    AccountDetailCode::GreetingInvalid,
                    "IMAP greeting 异常",
                    greeting,
                ));
            }
            Ok(Box::new(tls) as Conn)
        }
        "starttls" => {
            // RFC 2595 §2.2：逐字节读行——OK 之后的 TLS ClientHello 字节
            // 必须原样交给 TLS 层，不能用缓冲读；升级后不再有第二次 greeting。
            let mut stream = stream;
            let greeting = read_line_exact(&mut stream)
                .await
                .map_err(line_stage(AccountDetailCode::GreetingInvalid, "读 greeting 失败"))?;
            if !greeting.starts_with("* OK") && !greeting.starts_with("* PREAUTH") {
                if cfg.auth == AuthMethod::OAuth2 {
                    return Err(ReceiveError::new(
                        AccountDetailCode::GreetingInvalid,
                        "IMAP greeting 异常",
                    ));
                }
                return Err(ReceiveError::with_detail(
                    AccountDetailCode::GreetingInvalid,
                    "IMAP greeting 异常",
                    greeting,
                ));
            }
            stream
                .write_all(b"a0 STARTTLS\r\n")
                .await
                .map_err(stage(AccountDetailCode::TlsFailed, "写 STARTTLS 失败"))?;
            let resp = read_line_exact(&mut stream)
                .await
                .map_err(line_stage(AccountDetailCode::TlsFailed, "读 STARTTLS 响应失败"))?;
            if !resp.starts_with("a0 OK") {
                if cfg.auth == AuthMethod::OAuth2 {
                    return Err(ReceiveError::new(
                        AccountDetailCode::StarttlsUnsupported,
                        "服务器不支持 STARTTLS",
                    ));
                }
                return Err(ReceiveError::with_detail(
                    AccountDetailCode::StarttlsUnsupported,
                    "服务器不支持 STARTTLS",
                    resp,
                ));
            }
            let conn = build_tls_connector(cfg)?;
            let tls = conn
                .connect(&cfg.server, stream)
                .await
                .map_err(stage(AccountDetailCode::TlsFailed, "TLS 握手失败"))?;
            Ok(Box::new(tls) as Conn)
        }
        _ => {
            if cfg.auth == AuthMethod::OAuth2 {
                return Err(ReceiveError::new(
                    AccountDetailCode::TlsFailed,
                    "OAuth2 收信拒绝明文 IMAP 连接",
                ));
            }
            Ok(Box::new(stream) as Conn)
        }
    }
}

/// 离开作用域即清零的 SASL 原始字节包装（供 `async-imap::Authenticator` 使用）。
pub(crate) struct ZeroizedBytes(Zeroizing<Vec<u8>>);

impl AsRef<[u8]> for ZeroizedBytes {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

/// IMAP `AUTHENTICATE XOAUTH2` 认证器（receive 与 probe 共享）：
/// - 返回原始 `user=<mailbox>\x01auth=Bearer <access_token>\x01\x01` 字节（交由 `async-imap 0.9.7`
///   单次 Base64 编码，严禁双重编码）；
/// - 凭据最多发送一次；服务端错误质询返回空字节促使服务端发送最终 tagged `NO`/`BAD`。
pub(crate) struct Xoauth2Authenticator {
    payload: Zeroizing<Vec<u8>>,
    sent: bool,
}

impl Xoauth2Authenticator {
    pub(crate) fn new(mailbox: &str, access_token: &str) -> Self {
        let mut raw = Vec::with_capacity(mailbox.len() + access_token.len() + 24);
        raw.extend_from_slice(b"user=");
        raw.extend_from_slice(mailbox.as_bytes());
        raw.push(0x01);
        raw.extend_from_slice(b"auth=Bearer ");
        raw.extend_from_slice(access_token.as_bytes());
        raw.push(0x01);
        raw.push(0x01);
        Self {
            payload: Zeroizing::new(raw),
            sent: false,
        }
    }
}

impl async_imap::Authenticator for Xoauth2Authenticator {
    type Response = ZeroizedBytes;

    fn process(&mut self, _challenge: &[u8]) -> Self::Response {
        if self.sent {
            ZeroizedBytes(Zeroizing::new(Vec::new()))
        } else {
            self.sent = true;
            ZeroizedBytes(Zeroizing::new(std::mem::take(&mut *self.payload)))
        }
    }
}

/// 执行带 TRACE 屏蔽、总 deadline 与脱敏错误分类的 IMAP `AUTHENTICATE XOAUTH2`。
/// 调用前必须已完成隐式 TLS（993）的 untagged greeting 消费（STARTTLS 已在升级前消费）。
pub(crate) async fn authenticate_imap_xoauth2(
    client: Client<Conn>,
    username: &str,
    access_token: &str,
    timeout: Duration,
) -> Result<async_imap::Session<Conn>, ReceiveError> {
    let _trace_guard = crate::oauth::suppress_imap_trace_logging();
    let authenticator = Xoauth2Authenticator::new(username, access_token);
    let outcome = tokio::time::timeout(timeout, client.authenticate("XOAUTH2", authenticator))
        .await
        .map_err(fixed(AccountDetailCode::LoginTimeout, "IMAP OAuth2 认证超时"))?;
    match outcome {
        Ok(session) => Ok(session),
        Err((error, _client)) => {
            // 仅在进程内部分类策略错误，绝不把上游原文、质询或 token 透出到事件/日志。
            let lower = error.to_string().to_ascii_lowercase();
            if lower.contains("user is authenticated but not connected")
                || lower.contains("imap is disabled")
                || lower.contains("imap access is disabled")
            {
                Err(ReceiveError::new(
                    AccountDetailCode::OAuthImapDisabled,
                    "邮箱或组织策略未启用 IMAP 访问",
                ))
            } else {
                Err(ReceiveError::new(
                    AccountDetailCode::LoginFailed,
                    "IMAP OAuth2 认证失败",
                ))
            }
        }
    }
}

fn build_tls_connector(cfg: &ReceiveConfig) -> Result<tokio_native_tls::TlsConnector, ReceiveError> {
    let mut b = native_tls::TlsConnector::builder();
    // legacy 配置可显式携带自签开关；受管路径恒为 false，
    // 只有 debug 构建下的 hermetic 环境变量能打开豁免。
    if cfg.accept_invalid_certs || crate::credential::test_accept_invalid_certs() {
        b.danger_accept_invalid_certs(true);
    }
    let ntls = b
        .build()
        .map_err(stage(AccountDetailCode::TlsFailed, "构建 TLS connector 失败"))?;
    Ok(tokio_native_tls::TlsConnector::from(ntls))
}

/// 逐字节读一行（到 `\n` 为止，剥离 `\r`），带 16 KiB 行长上限。
/// STARTTLS 与隐式 TLS greeting 消费专用：不预读任何多余字节（不缓冲）。
pub(crate) async fn read_line_exact<S>(stream: &mut S) -> Result<String, tokio::io::Error>
where
    S: AsyncRead + Unpin,
{
    const MAX_IMAP_GREETING_LINE_BYTES: usize = 16 * 1024;
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            return Err(tokio::io::Error::new(
                tokio::io::ErrorKind::UnexpectedEof,
                "连接在行尾前关闭",
            ));
        }
        if byte[0] == b'\n' {
            break;
        }
        if line.len() >= MAX_IMAP_GREETING_LINE_BYTES {
            return Err(tokio::io::Error::new(
                tokio::io::ErrorKind::InvalidData,
                "IMAP 响应行超过长度上限",
            ));
        }
        line.push(byte[0]);
    }
    Ok(String::from_utf8_lossy(&line)
        .trim_end_matches('\r')
        .to_string())
}

/// 同步的文件夹数硬上限：防一个病态账户（或恶意服务器）用几千个 mailbox 拖垮 sweep。
const MAX_SYNCED_FOLDERS: usize = 64;

/// 每次操作现取 store，**绝不跨 await 持有强引用**。
///
/// 受管账户的停止是尽力而为的：`AccountManager::stop_runtime` 等待 `RUNTIME_STOP_TIMEOUT`
/// 后就放弃 join，任务可能继续存活（设计如此——一个卡住的服务器不该挡住守护进程退出）。
/// 如果收信循环长期握着 `Arc<Store>`，数据库锁就被扣在一个已经被放弃的任务里，
/// 下一次启动会打不开库。所以这里只在单次同步操作的范围内取用。
fn store_of(ctx: &Context) -> Option<Arc<Store>> {
    ctx.get::<Store>()
}

/// 一个同步目标。`folder_id` 缺席表示本次装配没有 store——退化为会话内游标，
/// 行为与 v4 之前的单信箱路径一致。
struct SyncTarget {
    /// 服务器线上原名（`SELECT` 的实参）。
    name: String,
    display_name: String,
    role: Option<FolderRole>,
    folder_id: Option<i64>,
    is_primary: bool,
}

/// 当前已选中的 mailbox 及其 `UIDVALIDITY` / `HIGHESTMODSEQ`。
///
/// RFC 3501 保证 `UIDVALIDITY` 在会话内对同一 mailbox 恒定，因此缓存它是安全的，
/// 且能省掉每次 IDLE 唤醒后的一次多余 `SELECT`。
///
/// 一律用 `SELECT` 而不是 `EXAMINE`：写路径（ADR-0027）需要可写会话，`CONDSTORE` 的
/// `HIGHESTMODSEQ` 也只在 `SELECT` 上取得到。正文一律 `BODY.PEEK`，不会隐式置 `\Seen`。
#[derive(Clone, Debug)]
struct SelectedMailbox {
    name: String,
    uid_validity: u32,
    highest_modseq: Option<u64>,
    /// SELECT 时的 EXISTS（冷启动窗口判定用）。
    exists: u32,
    /// SELECT 时的 UIDNEXT。只在刚 SELECT 完的那一刻可信，由 `sync_folder` 取走即作废
    /// （ADR-0041 决策 1）。
    uid_next: Option<u32>,
}

type Selected = Option<SelectedMailbox>;

/// 本次会话读到的服务器能力（ADR-0027 决策 3/7 + RFC 5819 LIST-STATUS）。
#[derive(Clone, Copy, Debug, Default)]
struct ServerCapabilities {
    move_command: bool,
    uidplus: bool,
    condstore: bool,
    qresync: bool,
    list_status: bool,
    special_use: bool,
}

/// 单个文件夹最近观测到的 STATUS / SELECT 元数据快照（用于 RFC 5819 `LIST-STATUS` 门控）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct FolderStatusSnapshot {
    uid_validity: Option<u32>,
    uid_next: Option<u32>,
    highest_modseq: Option<u64>,
    messages: Option<u32>,
}

impl FolderStatusSnapshot {
    fn is_unchanged(&self, remote: &Self, condstore: bool) -> bool {
        let uid_validity_same =
            self.uid_validity.is_some() && self.uid_validity == remote.uid_validity;
        let uid_next_same = self.uid_next.is_some() && self.uid_next == remote.uid_next;
        let messages_same = self.messages.is_some() && self.messages == remote.messages;
        let modseq_same = if condstore && (self.highest_modseq.is_some() || remote.highest_modseq.is_some()) {
            self.highest_modseq == remote.highest_modseq
        } else {
            true
        };
        uid_validity_same && uid_next_same && messages_same && modseq_same
    }

    fn needs_reconcile(&self, remote: &Self, condstore: bool) -> bool {
        if self.uid_validity != remote.uid_validity {
            return true;
        }
        if condstore && self.highest_modseq != remote.highest_modseq {
            return true;
        }
        match (self.messages, remote.messages) {
            (Some(prev), Some(curr)) if curr < prev => true,
            (Some(prev), Some(curr)) if curr == prev && self.uid_next != remote.uid_next => true,
            _ => false,
        }
    }
}

/// 对账只跳过「最近这么久」内的本地乐观改写（ADR-0027 决策 6）。
const RECONCILE_SKIP_SECS: u64 = 60;

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0)
}

/// 确保目标 mailbox 已选中；已经选中则不再重发 `SELECT`。
///
/// 保留 IMAP 错误类型：写路径要靠它区分「文件夹不存在」（服务器明确拒绝）与
/// 「连接断了」（结果未知），两者对 op 的后果完全不同。
async fn select_mailbox(
    session: &mut async_imap::Session<Conn>,
    selected: &mut Selected,
    name: &str,
    condstore: bool,
    activity: &IoActivity,
    receive: &Receive,
) -> Result<(), async_imap::error::Error> {
    if selected.as_ref().is_some_and(|current| current.name == name) {
        return Ok(());
    }
    *selected = None;
    let timeout = stage_timeouts().control_command;
    let mailbox = if condstore {
        with_control_timeout(activity, receive, timeout, session.select_condstore(name))
            .await
            .map_err(imap_timeout_error)??
    } else {
        with_control_timeout(activity, receive, timeout, session.select(name))
            .await
            .map_err(imap_timeout_error)??
    };
    *selected = Some(SelectedMailbox {
        name: name.to_string(),
        uid_validity: mailbox.uid_validity.unwrap_or(0),
        highest_modseq: mailbox.highest_modseq,
        exists: mailbox.exists,
        uid_next: mailbox.uid_next,
    });
    Ok(())
}

async fn ensure_selected(
    session: &mut async_imap::Session<Conn>,
    selected: &mut Selected,
    name: &str,
    condstore: bool,
    activity: &IoActivity,
    receive: &Receive,
) -> Result<(), ReceiveError> {
    select_mailbox(session, selected, name, condstore, activity, receive)
        .await
        .map_err(sync_stage(format!("SELECT {name} 失败")))
}

/// IMAP 错误 → op 终态（ADR-0027 决策 2）。
///
/// `NO`/`BAD`/`VALIDATE` 是服务器**明确拒绝**，语义确定；`IO`/`ConnectionLost`/`Parse`
/// 意味着我们没看到 tagged 响应——命令是否送达未知。
fn classify_op_error(error: &async_imap::error::Error) -> (crate::pending::OpState, bool) {
    use async_imap::error::Error;
    match error {
        Error::No(_) | Error::Bad(_) | Error::Validate(_) => (crate::pending::OpState::Failed, false),
        _ => (crate::pending::OpState::Unknown, true),
    }
}

/// RFC 6154 特殊用途属性 → `\Xxx` 字符串。判定逻辑在 `folders` 模块里，与网络层解耦。
fn special_use_token(attribute: &async_imap::types::NameAttribute<'_>) -> Option<String> {
    use async_imap::types::NameAttribute;
    Some(match attribute {
        NameAttribute::All => "\\All",
        NameAttribute::Archive => "\\Archive",
        NameAttribute::Drafts => "\\Drafts",
        NameAttribute::Junk => "\\Junk",
        NameAttribute::Sent => "\\Sent",
        NameAttribute::Trash => "\\Trash",
        NameAttribute::Extension(value) if value.eq_ignore_ascii_case("\\Inbox") => "\\Inbox",
        _ => return None,
    }
    .to_string())
}

/// `LIST "" "*"` → 登记文件夹 → 返回本次会话要同步的目标（主文件夹在最前）。
///
/// 连接启动失败时退回配置里的 mailbox；手动刷新失败时保留已有目标。
fn fallback_target(cfg: &ReceiveConfig) -> SyncTarget {
    SyncTarget {
        name: cfg.mailbox.clone(),
        display_name: folders::decode_modified_utf7(&cfg.mailbox),
        role: Some(FolderRole::Inbox),
        folder_id: None,
        is_primary: true,
    }
}

async fn discover_folders(
    session: &mut async_imap::Session<Conn>,
    cfg: &ReceiveConfig,
    ctx: &Context,
    receive: &Receive,
    activity: &IoActivity,
) -> Result<Vec<SyncTarget>, ReceiveError> {
    if store_of(ctx).is_none() {
        return Ok(vec![fallback_target(cfg)]);
    }

    let listed = with_control_timeout(
        activity,
        receive,
        stage_timeouts().control_command,
        list_mailboxes(session),
    )
    .await
    .map_err(fixed(AccountDetailCode::SyncFailed, "LIST 超时"))??;
    if !listed.iter().any(|entry| entry.selectable) {
        return Err(ReceiveError::new(
            AccountDetailCode::SyncFailed,
            "LIST 未返回可选文件夹",
        ));
    }

    let Some(store) = store_of(ctx) else {
        return Ok(vec![fallback_target(cfg)]);
    };
    let upserts: Vec<FolderUpsert> = listed
        .iter()
        .map(|entry| FolderUpsert {
            name: entry.name.clone(),
            display_name: entry.display_name.clone(),
            role: entry.role,
        })
        .collect();
    let account = cfg.account.clone();
    // 网络 `LIST` 已完整结束，此时在单次 `IMMEDIATE` 事务内原子提交全部文件夹（保持 synchronous = FULL，
    // 绝不跨网络持锁、绝不提交半批）。
    let folder_ids = run_sync_blocking(move || store.upsert_folders_batch(&account, &upserts))
        .await
        .map_err(blocking_task_error("批量登记文件夹任务失败"))?
        .map_err(store_stage("批量登记文件夹失败"))?;

    let mut targets = Vec::new();
    let mut special_use_inbox = None;
    for (entry, folder_id) in listed.into_iter().zip(folder_ids) {
        // `\NoSelect` 是纯层级节点：登记但不同步。
        if !entry.selectable {
            continue;
        }
        if entry.is_special_use_inbox {
            special_use_inbox.get_or_insert(targets.len());
        }
        targets.push(SyncTarget {
            name: entry.name,
            display_name: entry.display_name,
            role: entry.role,
            folder_id: Some(folder_id),
            is_primary: false,
        });
    }
    if targets.is_empty() {
        return Ok(targets);
    }

    let inbox = targets
        .iter()
        .position(|target| target.name.eq_ignore_ascii_case("INBOX"))
        .or(special_use_inbox)
        .or_else(|| targets.iter().position(|target| target.role == Some(FolderRole::Inbox)));
    let primary = targets
        .iter()
        .position(|target| target.name.eq_ignore_ascii_case(&cfg.mailbox))
        .or(inbox);
    let inbox_folders = InboxFolders {
        primary: primary.map(|index| targets[index].name.clone()),
        search: inbox.map(|index| targets[index].name.clone()),
    };
    // 有主文件夹时排在最前；否则首个文件夹只用于挂 IDLE。
    if let Some(primary) = primary {
        targets[primary].is_primary = true;
        targets.swap(0, primary);
    }
    *receive.inner.inbox_folders.lock().unwrap() = Some(inbox_folders);
    Ok(targets)
}

struct ListedFolder {
    name: String,
    display_name: String,
    role: Option<FolderRole>,
    selectable: bool,
    is_special_use_inbox: bool,
}

/// async-imap 的 LIST 流丢弃 tagged 状态，需读到对应的 OK 才能使用结果。
async fn list_mailboxes(
    session: &mut async_imap::Session<Conn>,
) -> Result<Vec<ListedFolder>, ReceiveError> {
    use async_imap::imap_proto::{MailboxDatum, Response, Status};
    use async_imap::types::NameAttribute;

    let request = session
        .run_command(r#"LIST "" "*""#)
        .await
        .map_err(sync_stage("LIST 失败"))?;
    let mut out = Vec::new();
    while let Some(response) = session.read_response().await {
        let response = response.map_err(sync_stage("LIST 流出错"))?;
        match response.parsed() {
            Response::Done {
                tag,
                status,
                information,
                ..
            } if tag == &request => {
                if *status == Status::Ok {
                    return Ok(out);
                }
                return Err(sync_stage("LIST 失败")(format_args!(
                    "{status:?} {}",
                    information.as_deref().unwrap_or_default()
                )));
            }
            Response::Data {
                status: Status::Bye,
                information,
                ..
            } => {
                return Err(sync_stage("LIST 连接已断开")(
                    information.as_deref().unwrap_or_default(),
                ));
            }
            Response::MailboxData(MailboxDatum::List {
                name,
                name_attributes,
                delimiter,
            }) if !name.is_empty() => {
                let attributes: Vec<String> = name_attributes
                    .iter()
                    .filter_map(special_use_token)
                    .collect();
                let display_name = folders::decode_modified_utf7(name);
                let role =
                    folders::resolve_role(&attributes, name, &display_name, delimiter.as_deref());
                out.push(ListedFolder {
                    name: name.to_string(),
                    display_name,
                    role,
                    selectable: !name_attributes.contains(&NameAttribute::NoSelect),
                    is_special_use_inbox: attributes.iter().any(|attribute| attribute == "\\Inbox"),
                });
            }
            _ => {}
        }
    }
    Err(ReceiveError::new(
        AccountDetailCode::SyncFailed,
        "LIST 未收到命令完成响应",
    ))
}

/// RFC 5819 `LIST-STATUS`：单条命令取回文件夹清单与各文件夹的 STATUS 元数据。
async fn list_mailboxes_with_status(
    session: &mut async_imap::Session<Conn>,
    capabilities: ServerCapabilities,
    activity: &IoActivity,
    receive: &Receive,
) -> Result<(Vec<ListedFolder>, HashMap<String, FolderStatusSnapshot>), ReceiveError> {
    use async_imap::imap_proto::{MailboxDatum, Response, Status, StatusAttribute};
    use async_imap::types::NameAttribute;

    let status_items = if capabilities.condstore {
        "UIDVALIDITY UIDNEXT HIGHESTMODSEQ MESSAGES"
    } else {
        "UIDVALIDITY UIDNEXT MESSAGES"
    };
    let command = if capabilities.special_use {
        format!(r#"LIST "" "*" RETURN (SPECIAL-USE STATUS ({status_items}))"#)
    } else {
        format!(r#"LIST "" "*" RETURN (STATUS ({status_items}))"#)
    };
    let timeout = stage_timeouts().control_command;
    let request = with_control_timeout(activity, receive, timeout, session.run_command(&command))
        .await
        .map_err(fixed(AccountDetailCode::SyncFailed, "LIST-STATUS 超时"))?
        .map_err(sync_stage("LIST-STATUS 失败"))?;

    let mut folders = Vec::new();
    let mut statuses: HashMap<String, FolderStatusSnapshot> = HashMap::new();
    while let Some(response) =
        with_control_timeout(activity, receive, timeout, session.read_response())
            .await
            .map_err(fixed(AccountDetailCode::SyncFailed, "LIST-STATUS 流超时"))?
    {
        let response = response.map_err(sync_stage("LIST-STATUS 流出错"))?;
        match response.parsed() {
            Response::Done {
                tag,
                status,
                information,
                ..
            } if tag == &request => {
                if *status == Status::Ok {
                    return Ok((folders, statuses));
                }
                return Err(sync_stage("LIST-STATUS 失败")(format_args!(
                    "{status:?} {}",
                    information.as_deref().unwrap_or_default()
                )));
            }
            Response::Data {
                status: Status::Bye,
                information,
                ..
            } => {
                return Err(sync_stage("LIST-STATUS 连接已断开")(
                    information.as_deref().unwrap_or_default(),
                ));
            }
            Response::MailboxData(MailboxDatum::List {
                name,
                name_attributes,
                delimiter,
            }) if !name.is_empty() => {
                let attributes: Vec<String> = name_attributes
                    .iter()
                    .filter_map(special_use_token)
                    .collect();
                let display_name = folders::decode_modified_utf7(name);
                let role =
                    folders::resolve_role(&attributes, name, &display_name, delimiter.as_deref());
                folders.push(ListedFolder {
                    name: name.to_string(),
                    display_name,
                    role,
                    selectable: !name_attributes.contains(&NameAttribute::NoSelect),
                    is_special_use_inbox: attributes.iter().any(|attribute| attribute == "\\Inbox"),
                });
            }
            Response::MailboxData(MailboxDatum::Status { mailbox, status }) => {
                let entry = statuses.entry(mailbox.to_string()).or_default();
                for attr in status {
                    match attr {
                        StatusAttribute::UidValidity(value) => entry.uid_validity = Some(*value),
                        StatusAttribute::UidNext(value) => entry.uid_next = Some(*value),
                        StatusAttribute::HighestModSeq(value) => {
                            entry.highest_modseq = Some(*value);
                        }
                        StatusAttribute::Messages(value) => entry.messages = Some(*value),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    Err(ReceiveError::new(
        AccountDetailCode::SyncFailed,
        "LIST-STATUS 未收到命令完成响应",
    ))
}

/// 把 IMAP 标记位快照到消息上。
///
/// 只在**首次抓取**时记录：服务器改标记不改 UID，UID 游标看不见它。
/// 全量对账归 M4.5-05（ADR-0026 非目标）。
fn apply_flags(message: &mut MailMessage, fetch: &async_imap::types::Fetch) {
    use async_imap::types::Flag;
    for flag in fetch.flags() {
        match flag {
            Flag::Seen => message.seen = true,
            Flag::Flagged => message.flagged = true,
            Flag::Answered => message.answered = true,
            Flag::Deleted => message.deleted = true,
            _ => {}
        }
    }
}

/// 会话内某个文件夹的同步状态。全部字段定长，常驻内存与挂机时长无关（ADR-0041 决策 2）。
#[derive(Debug, Default)]
struct FolderSession {
    /// 无 store 装配时的会话内游标（有 store 时游标持久化在 folders 表）。
    cursor: Option<u32>,
    /// 本次会话是否已做过标记对账（对账是 O(mailbox)，每会话一次）。
    reconciled: bool,
    /// 上次执行对账的时间戳（长连接内控制低频 CONDSTORE `EXPUNGE` 对账周期）。
    last_reconciled_at: Option<tokio::time::Instant>,
    /// 上次 `SELECT` / `LIST-STATUS` 观测到的文件夹元数据快照。
    last_status: Option<FolderStatusSnapshot>,
    recent: RecentUids,
}

/// 有界去重：最高已处理 UID + 最近 [`SESSION_DEDUP_CAPACITY`] 个 UID 的环。
///
/// 只负责吸收 IDLE 唤醒重叠导致的重复推送。新邮件的 UID 严格递增（RFC 3501 §2.3.1.1），
/// 所以被挤出环的旧 UID 一律视为已处理——`floor` 记住被挤出的最大值即可。
#[derive(Debug, Default)]
struct RecentUids {
    highest: u32,
    floor: u32,
    ring: VecDeque<u32>,
}

impl RecentUids {
    /// 首次见到返回 true 并记录；重复返回 false。
    fn insert(&mut self, uid: u32) -> bool {
        if uid <= self.floor || self.ring.contains(&uid) {
            return false;
        }
        if self.ring.len() >= SESSION_DEDUP_CAPACITY {
            if let Some(evicted) = self.ring.pop_front() {
                self.floor = self.floor.max(evicted);
            }
        }
        self.ring.push_back(uid);
        self.highest = self.highest.max(uid);
        true
    }

    fn reset(&mut self) {
        *self = RecentUids::default();
    }
}

/// 一次正文抓取计划。
enum FetchPlan {
    /// 刚 SELECT 过且 UIDNEXT 表明游标之后没有新邮件，或 UID 探针确认无新 UID：零正文开销。
    Nothing,
    /// `{start}:*` 一条命令流式处理（仅在已知有新邮件的冷启小信箱或刚 SELECT 且 UIDNEXT > start 时使用）。
    Stream,
    /// 已知 UID 清单，按 [`FETCH_BATCH_SIZE`] 分批抓取。`notify_from` 之前的
    /// 主文件夹邮件静默落库（冷启动截断，ADR-0041 决策 1）。
    Batches {
        uids: Vec<u32>,
        /// 由 `(UID RFC822.SIZE)` 探针带回的字节大小表（用于 >512 KiB 选择性 `BODYSTRUCTURE` 门控）。
        sizes: HashMap<u32, u32>,
        highest: u32,
        notify_from: u32,
        shrink_memory: bool,
    },
}

/// 一次连接会话的同步上下文：把原先散落在 `serve` 里的会话状态收拢到一处。
struct SyncSession<'a> {
    account: &'a str,
    ctx: &'a Context,
    receive: &'a Receive,
    activity: Arc<IoActivity>,
    capabilities: ServerCapabilities,
    initial_sync_limit: usize,
    /// 以服务器线上文件夹名为键；条目数受 `MAX_SYNCED_FOLDERS` 约束。
    folders: HashMap<String, FolderSession>,
    selected: Selected,
    /// 本次会话是否已完成首轮全量次级文件夹 sweep（P1-18：首轮必须完整 `SELECT` 对账，
    /// 后续周期性 sweep 才走 `LIST-STATUS` 门控）。
    secondary_sweep_done: bool,
}

impl SyncSession<'_> {
    async fn refresh_on_wake(
        &mut self,
        session: &mut async_imap::Session<Conn>,
        cfg: &ReceiveConfig,
        receive: &Receive,
        targets: &mut Vec<SyncTarget>,
    ) -> Result<Option<bool>, ReceiveError> {
        let request = receive.take_manual_sync();
        let outcome = match discover_folders(session, cfg, self.ctx, receive, &self.activity).await
        {
            Err(error) => Err(error),
            Ok(mut refreshed) => {
                self.selected = None;
                let result = match &request {
                    Some((_, Some(name))) => {
                        match refreshed.iter().find(|target| &target.name == name) {
                            Some(target) => {
                                self.folder_mut(&target.name).reconciled = false;
                                self.sync_folder(session, target).await
                            }
                            None => Ok(()),
                        }
                    }
                    Some((_, None)) if !refreshed.is_empty() => {
                        for target in &refreshed {
                            let state = self.folder_mut(&target.name);
                            state.reconciled = false;
                            state.last_status = None;
                        }
                        match self.sync_folder(session, &refreshed[0]).await {
                            Ok(()) => self
                                .sweep_secondary_folders(session, &mut refreshed, true)
                                .await
                                .and_then(|failure| failure.map_or(Ok(()), Err)),
                            Err(error) => Err(error),
                        }
                    }
                    _ => {
                        for target in &refreshed {
                            let state = self.folder_mut(&target.name);
                            state.reconciled = false;
                            state.last_status = None;
                        }
                        Ok(())
                    }
                };
                if !refreshed.is_empty() {
                    refreshed.truncate(MAX_SYNCED_FOLDERS);
                    self.folders
                        .retain(|name, _| refreshed.iter().any(|target| &target.name == name));
                    *targets = refreshed;
                }
                result
            }
        };
        let fatal_error = if self.activity.is_poisoned() || self.receive.is_shutdown() {
            outcome.as_ref().err().cloned()
        } else {
            None
        };
        if let Err(error) = &outcome {
            eprintln!(
                "[maild/receive] 账户 {}: 手动同步失败: {error}",
                self.account
            );
        }
        let swept = request.map(|(id, folder)| {
            let swept_all = folder.is_none() && outcome.is_ok();
            receive.finish_manual_sync(id, outcome.map_err(|error| error.to_string()));
            swept_all
        });
        if let Some(error) = fatal_error {
            return Err(error);
        }
        Ok(swept)
    }

    fn folder_mut(&mut self, name: &str) -> &mut FolderSession {
        if !self.folders.contains_key(name) {
            self.folders.insert(name.to_string(), FolderSession::default());
        }
        self.folders.get_mut(name).expect("刚插入")
    }

    /// 逐个增量同步剩余文件夹。
    ///
    /// - **首轮 sweep（P1-18）**：每个会话建连后的第一次次级文件夹 sweep 始终完整 `SELECT` + 对账，
    ///   保证 QQ/163 等非 CONDSTORE 服务器（`STATUS` 无法反映远端已读/星标变化）不停止同步次级文件夹标记；
    /// - **后续周期性 sweep**：若服务器支持 RFC 5819 `LIST-STATUS`，单条
    ///   `LIST "" "*" RETURN (... STATUS (...))` 获取所有文件夹状态快照，跳过未变化的非当前选中文件夹
    ///   （严格遵守 RFC 3501 §6.3.10，绝不依赖当前已选中邮箱的 `STATUS`），仅 `SELECT` 发生变更或新发现的文件夹；
    /// - 不支持 `LIST-STATUS` 时退回安全顺序扫描，不做协议不支持的管线化假设。
    ///
    /// 单个文件夹的业务级失败不终止整轮；但若会话超时/帧失步（`activity.is_poisoned()`），
    /// 必须立即返回致命错误作废并重建会话（P1-5）。
    async fn sweep_secondary_folders(
        &mut self,
        session: &mut async_imap::Session<Conn>,
        targets: &mut Vec<SyncTarget>,
        force_full: bool,
    ) -> Result<Option<ReceiveError>, ReceiveError> {
        let mut status_gate: Option<HashMap<String, FolderStatusSnapshot>> = None;
        if self.secondary_sweep_done && !force_full && self.capabilities.list_status {
            match list_mailboxes_with_status(
                session,
                self.capabilities,
                &self.activity,
                self.receive,
            )
            .await
            {
                Ok((listed, statuses)) => {
                    self.merge_listed_folders(targets, &listed).await;
                    status_gate = Some(statuses);
                }
                Err(error) => {
                    if self.activity.is_poisoned() || self.receive.is_shutdown() {
                        return Err(error);
                    }
                    eprintln!(
                        "[maild/receive] 账户 {}: LIST-STATUS 失败，回退顺序扫描: {error}",
                        self.account
                    );
                    self.capabilities.list_status = false;
                }
            }
        }

        let mut first_error = None;
        for target in targets.iter().skip(1) {
            if self.receive.is_shutdown() {
                break;
            }
            let target_name = target.name.clone();
            let is_currently_selected = self
                .selected
                .as_ref()
                .is_some_and(|current| current.name == target_name);
            if let Some(statuses) = status_gate.as_ref() {
                // RFC 3501 §6.3.10 / RFC 5819：绝不依赖当前已 `SELECT` 邮箱的 `STATUS`。
                if !is_currently_selected {
                    if let (Some(state), Some(remote)) =
                        (self.folders.get(&target_name), statuses.get(&target_name))
                    {
                        if state.reconciled {
                            if let Some(cached) = state.last_status {
                                if cached.is_unchanged(remote, self.capabilities.condstore) {
                                    continue;
                                }
                                if cached.needs_reconcile(remote, self.capabilities.condstore) {
                                    self.folder_mut(&target_name).reconciled = false;
                                }
                            }
                        }
                    }
                }
            }
            if let Err(error) = self.sync_folder(session, target).await {
                if self.activity.is_poisoned() || self.receive.is_shutdown() {
                    return Err(error);
                }
                eprintln!(
                    "[maild/receive] 账户 {}: 同步文件夹 {} 失败（继续）: {error}",
                    self.account, target.display_name
                );
                self.selected = None;
                first_error.get_or_insert(error);
            } else if let Some(remote) = status_gate
                .as_ref()
                .and_then(|statuses| statuses.get(&target_name))
            {
                // 若服务器 SELECT 未回传某些字段（如 HIGHESTMODSEQ），用 LIST-STATUS 快照补齐缓存。
                let entry = self.folder_mut(&target_name);
                if let Some(cached) = entry.last_status.as_mut() {
                    if cached.uid_validity.is_none() {
                        cached.uid_validity = remote.uid_validity;
                    }
                    if cached.uid_next.is_none() {
                        cached.uid_next = remote.uid_next;
                    }
                    if cached.highest_modseq.is_none() {
                        cached.highest_modseq = remote.highest_modseq;
                    }
                    if cached.messages.is_none() {
                        cached.messages = remote.messages;
                    }
                }
            }
        }
        if !self.receive.is_shutdown() {
            self.secondary_sweep_done = true;
        }
        Ok(first_error)
    }

    /// 把 `LIST-STATUS` 返回的新增/缺席文件夹在单事务内原子同步进本地 `Store` 与会话 `targets`。
    async fn merge_listed_folders(&mut self, targets: &mut Vec<SyncTarget>, listed: &[ListedFolder]) {
        if listed.is_empty() {
            return;
        }
        let folder_ids: Option<Vec<i64>> = if let Some(store) = store_of(self.ctx) {
            let account = self.account.to_string();
            let upserts: Vec<FolderUpsert> = listed
                .iter()
                .map(|entry| FolderUpsert {
                    name: entry.name.clone(),
                    display_name: entry.display_name.clone(),
                    role: entry.role,
                })
                .collect();
            match run_sync_blocking(move || store.upsert_folders_batch(&account, &upserts)).await {
                Ok(Ok(ids)) => Some(ids),
                Ok(Err(error)) => {
                    eprintln!(
                        "[maild/receive] 账户 {}: 批量更新文件夹失败（继续）: {error}",
                        self.account
                    );
                    None
                }
                Err(error) => {
                    eprintln!(
                        "[maild/receive] 账户 {}: 批量更新文件夹任务失败（继续）: {error}",
                        self.account
                    );
                    None
                }
            }
        } else {
            None
        };
        // 移除服务端已消失的次级文件夹（保留 targets[0] 主文件夹不动）。
        let selectable_names: std::collections::HashSet<&str> = listed
            .iter()
            .filter(|entry| entry.selectable)
            .map(|entry| entry.name.as_str())
            .collect();
        if targets.len() > 1 {
            let primary_name = targets[0].name.clone();
            targets.retain(|target| {
                target.name == primary_name || selectable_names.contains(target.name.as_str())
            });
            self.folders
                .retain(|name, _| targets.iter().any(|target| &target.name == name));
        }
        // 登记新发现的可选文件夹并追加到 targets，本轮即会被 SELECT 同步。
        for (idx, entry) in listed.iter().enumerate() {
            if !entry.selectable {
                continue;
            }
            if targets.iter().any(|target| target.name == entry.name) {
                continue;
            }
            if targets.len() >= MAX_SYNCED_FOLDERS {
                break;
            }
            let folder_id = folder_ids.as_ref().and_then(|ids| ids.get(idx).copied());
            targets.push(SyncTarget {
                name: entry.name.clone(),
                display_name: entry.display_name.clone(),
                role: entry.role,
                folder_id,
                is_primary: false,
            });
        }
    }

    /// 增量同步一个文件夹。
    ///
    /// 主文件夹走既有 `MailReceived` waterfall → `MailFiltered` 链路；其余文件夹直接落库，
    /// 不经过 filters、不触发 OTP、不发通知（ADR-0026 决策 9）。
    ///
    /// 低占用约束（ADR-0041 决策 1 + Phase 1'A P0-1）：
    /// - 刚 SELECT 过时用 UIDNEXT 判断游标之后有没有新邮件，没有就一条 FETCH 都不发；
    /// - `uid_next` 未知时先发轻量 `UID FETCH {start}:* (UID)` 探针（几十字节），确认有
    ///   `uid >= start_uid` 才拉 `BODY.PEEK[]`，根除 RFC 3501 `N:*` 重复下载最新大邮件；
    /// - 冷启动（无游标）且信箱超过 `initial_sync_limit` 封时，只拉最新的那一段；
    /// - 待抓 UID 多时按 [`FETCH_BATCH_SIZE`] 分批。
    async fn sync_folder(
        &mut self,
        session: &mut async_imap::Session<Conn>,
        target: &SyncTarget,
    ) -> Result<(), ReceiveError> {
        let account = self.account;
        let ctx = self.ctx;
        let receive = self.receive;
        let activity = Arc::clone(&self.activity);
        ensure_selected(
            session,
            &mut self.selected,
            &target.name,
            self.capabilities.condstore,
            &activity,
            receive,
        )
        .await?;
        // UIDNEXT 只在刚 SELECT 完的那一刻可信：取走即作废，之后的同步改走轻量 UID 探针。
        let (uid_validity, exists, fresh_uid_next, selected_modseq) = match self.selected.as_mut() {
            Some(current) => (
                current.uid_validity,
                current.exists,
                current.uid_next.take(),
                current.highest_modseq,
            ),
            None => (0, 0, None, None),
        };
        if uid_validity == 0 {
            // 没有 UIDVALIDITY 就没有 UID 空间的稳定性保证，增量游标失去意义。
            eprintln!(
                "[maild/receive] 账户 {account}: 文件夹 {} 未返回 UIDVALIDITY，跳过",
                target.display_name
            );
            return Ok(());
        }

        let mut start_uid: u32 = 1;
        let mut rebuilt_this_sync = false;
        let is_cold_start = match (store_of(ctx), target.folder_id) {
            (Some(store), Some(folder_id)) => {
                let account_owned = account.to_string();
                let folder_name = target.name.clone();
                let (cold, resolved_start_uid, rebuilt_removed) = run_sync_blocking(move || {
                    let record = store
                        .folder_by_name(&account_owned, &folder_name)
                        .map_err(store_stage("读取文件夹游标失败"))?;
                    let cold = record.as_ref().is_none_or(|r| r.last_seen_uid.is_none());
                    let mut next_start = 1u32;
                    let mut rebuilt_removed = None;
                    if let Some(record) = record {
                        if record.uid_validity.is_some_and(|value| value != uid_validity) {
                            // UIDVALIDITY 翻转 = UID 空间已重编号，旧 UID 与新 UID 没有对应关系。
                            let removed = store
                                .rebuild_folder(folder_id, uid_validity)
                                .map_err(store_stage("重建文件夹失败"))?;
                            rebuilt_removed = Some(removed);
                        } else if let Some(last) = record.last_seen_uid {
                            next_start = last.saturating_add(1);
                        }
                    }
                    Ok::<_, ReceiveError>((cold, next_start, rebuilt_removed))
                })
                .await
                .map_err(blocking_task_error("读取或重建文件夹游标任务失败"))??;
                start_uid = resolved_start_uid;
                if let Some(removed) = rebuilt_removed {
                    rebuilt_this_sync = true;
                    self.folder_mut(&target.name).recent.reset();
                    eprintln!(
                        "[maild/receive] 账户 {account}: 文件夹 {} UIDVALIDITY 变化，重建 {removed} 行",
                        target.display_name
                    );
                }
                cold
            }
            _ => {
                let cursor = self.folders.get(&target.name).and_then(|state| state.cursor);
                if let Some(last) = cursor {
                    start_uid = last.saturating_add(1);
                }
                cursor.is_none()
            }
        };
        let is_live_arrival =
            compute_is_live_arrival(target.is_primary, is_cold_start, rebuilt_this_sync);

        let plan = self
            .plan_fetch(session, start_uid, exists, fresh_uid_next)
            .await?;
        let mut highest = start_uid.saturating_sub(1);
        let mut batched = false;
        match plan {
            FetchPlan::Nothing => {}
            FetchPlan::Stream => {
                let query = format!("{start_uid}:*");
                let state = self.folder_mut(&target.name);
                fetch_and_deliver(
                    session,
                    ctx,
                    account,
                    target,
                    state,
                    &query,
                    start_uid,
                    0,
                    is_live_arrival,
                    &mut highest,
                    &activity,
                    receive,
                )
                .await?;
            }
            FetchPlan::Batches {
                uids,
                sizes,
                highest: listed_highest,
                notify_from,
                shrink_memory,
            } => {
                batched = shrink_memory && !uids.is_empty();
                let state = self.folder_mut(&target.name);
                for chunk in uids.chunks(FETCH_BATCH_SIZE) {
                    let mut normal_uids: Vec<u32> = Vec::with_capacity(chunk.len());
                    let mut oversized_uids: Vec<u32> = Vec::new();
                    for &uid in chunk {
                        let is_oversized = sizes
                            .get(&uid)
                            .is_some_and(|&size| size > SELECTIVE_FETCH_THRESHOLD_BYTES);
                        if is_oversized && !receive.should_skip_bodystructure(&target.name, uid) {
                            oversized_uids.push(uid);
                        } else {
                            normal_uids.push(uid);
                        }
                    }
                    if !normal_uids.is_empty() {
                        let set = normal_uids
                            .iter()
                            .map(u32::to_string)
                            .collect::<Vec<_>>()
                            .join(",");
                        fetch_and_deliver(
                            session,
                            ctx,
                            account,
                            target,
                            state,
                            &set,
                            start_uid,
                            notify_from,
                            is_live_arrival,
                            &mut highest,
                            &activity,
                            receive,
                        )
                        .await?;
                    }
                    for uid in oversized_uids {
                        fetch_oversized_and_deliver(
                            session,
                            ctx,
                            account,
                            target,
                            state,
                            uid,
                            start_uid,
                            notify_from,
                            is_live_arrival,
                            &mut highest,
                            &activity,
                            receive,
                        )
                        .await?;
                    }
                }
                // 截断窗口之外的旧邮件不再是「新邮件」：游标直接推进到清单里最大的 UID。
                highest = highest.max(listed_highest);
            }
        }

        // 每个文件夹每次会话对账一次；长连接 CONDSTORE 会话额外按低频周期执行存在性对账，
        // 绝不挂在 IDLE 唤醒热路径上。
        if let Some(folder_id) = target.folder_id {
            let condstore = self.capabilities.condstore;
            let folder_state = self.folder_mut(&target.name);
            let first_time = !std::mem::replace(&mut folder_state.reconciled, true);
            let periodic_condstore_due = condstore
                && folder_state
                    .last_reconciled_at
                    .is_some_and(|at| at.elapsed() >= CONDSTORE_EXPUNGE_RECONCILE_INTERVAL);
            if first_time || periodic_condstore_due {
                folder_state.last_reconciled_at = Some(tokio::time::Instant::now());
                if let Err(error) = reconcile_folder_flags(
                    session,
                    target,
                    folder_id,
                    account,
                    ctx,
                    &self.selected,
                    self.capabilities,
                    &activity,
                    receive,
                )
                .await
                {
                    if activity.is_poisoned() || receive.is_shutdown() {
                        return Err(error);
                    }
                    eprintln!(
                        "[maild/receive] 账户 {account}: 文件夹 {} 标记对账失败（继续）: {error}",
                        target.display_name
                    );
                }
            }
        }

        let effective_uid_next = fresh_uid_next
            .map(|next| next.max(highest.saturating_add(1)))
            .or_else(|| (highest > 0).then(|| highest.saturating_add(1)));
        self.folder_mut(&target.name).last_status = Some(FolderStatusSnapshot {
            uid_validity: Some(uid_validity),
            uid_next: effective_uid_next,
            highest_modseq: selected_modseq,
            messages: Some(exists),
        });

        let last_seen = (highest > 0).then_some(highest);
        match (store_of(ctx), target.folder_id) {
            (Some(store), Some(folder_id)) => {
                let now = now_unix();
                run_sync_blocking(move || {
                    store
                        .advance_folder_cursor(folder_id, uid_validity, last_seen, now)
                        .map_err(store_stage("更新文件夹游标失败"))?;
                    if batched {
                        // 冷启动 / 大批补拉刚把一大段报文流过内存：收紧页缓存与 WAL，再把阻塞线程的空闲堆页还给内核。
                        store.shrink_memory();
                        crate::daemon::release_unused_memory();
                    }
                    Ok::<_, ReceiveError>(())
                })
                .await
                .map_err(blocking_task_error("更新文件夹游标任务失败"))??;
            }
            _ => {
                if let Some(last) = last_seen {
                    self.folder_mut(&target.name).cursor = Some(last);
                }
            }
        }
        if batched {
            crate::daemon::release_unused_memory();
        }
        Ok(())
    }

    /// 决定这一轮怎么抓正文（ADR-0041 决策 1 + Phase 1'A P0-1）。
    async fn plan_fetch(
        &mut self,
        session: &mut async_imap::Session<Conn>,
        start_uid: u32,
        exists: u32,
        fresh_uid_next: Option<u32>,
    ) -> Result<FetchPlan, ReceiveError> {
        if let Some(uid_next) = fresh_uid_next {
            // UIDNEXT ≤ start：游标之后不可能有邮件。
            if uid_next <= start_uid || exists == 0 {
                return Ok(FetchPlan::Nothing);
            }
        }
        let limit = self.initial_sync_limit;
        let cold = start_uid <= 1;
        if cold && limit > 0 && exists as usize > limit {
            // 冷启动大信箱：先只要 UID（几个字节一条），绝不发 `UID FETCH 1:* BODY.PEEK[]`。
            let mut uids =
                list_uids_for_cold_start(session, exists, limit, &self.activity, self.receive)
                    .await?;
            let total = uids.len().max(exists as usize);
            let highest = uids.last().copied().unwrap_or(0);
            let truncated = total > limit;
            if uids.len() > limit {
                uids.drain(..uids.len() - limit);
            }
            let notify_from = if truncated {
                uids.len()
                    .checked_sub(COLD_START_NOTIFY_TAIL)
                    .map(|index| uids[index])
                    .unwrap_or(0)
            } else {
                0
            };
            if truncated {
                eprintln!(
                    "[maild/receive] 账户 {}: 冷启动信箱共 {total} 封，只同步最新 {} 封正文",
                    self.account,
                    uids.len()
                );
            }
            return Ok(FetchPlan::Batches {
                uids,
                sizes: HashMap::new(),
                highest,
                notify_from,
                shrink_memory: true,
            });
        }
        // `uid_next` 未知（IDLE 唤醒 / 续期 / 本地写队列触发）或增量续拉（`start_uid > 1`）：
        // 先发轻量 `UID FETCH {start}:* (UID RFC822.SIZE)` 探针，既根除 RFC 3501 `N:*` 重复下载最新整信，
        // 又为 `> 512 KiB` 大邮件提供零额外 RTT 的大小门控；常规 `<= 512 KiB` 邮件直接走 1-RTT `BODY.PEEK[]`。
        if fresh_uid_next.is_none() || start_uid > 1 {
            let range = format!("{start_uid}:*");
            let probed =
                fetch_uid_size_list(session, &range, &self.activity, self.receive).await?;
            let mut uids = Vec::with_capacity(probed.len());
            let mut sizes = HashMap::new();
            for (uid, size) in probed {
                if uid >= start_uid {
                    uids.push(uid);
                    if let Some(bytes) = size {
                        sizes.insert(uid, bytes);
                    }
                }
            }
            uids.sort_unstable();
            uids.dedup();
            if uids.is_empty() {
                return Ok(FetchPlan::Nothing);
            }
            let highest = uids.last().copied().unwrap_or(0);
            let shrink_memory = uids.len() > FETCH_BATCH_SIZE;
            return Ok(FetchPlan::Batches {
                uids,
                sizes,
                highest,
                notify_from: 0,
                shrink_memory,
            });
        }
        // 已知积压超过一批（长时间离线后重连）：先取 UID 清单再分批。
        let backlog = fresh_uid_next.map(|next| next.saturating_sub(start_uid) as usize);
        if backlog.is_some_and(|count| count > FETCH_BATCH_SIZE) {
            let uids = list_uids_from(session, start_uid, &self.activity, self.receive).await?;
            let highest = uids.last().copied().unwrap_or(0);
            return Ok(FetchPlan::Batches {
                uids,
                sizes: HashMap::new(),
                highest,
                notify_from: 0,
                shrink_memory: true,
            });
        }
        Ok(FetchPlan::Stream)
    }

    /// 在当前连接上按需拉取一封并回传结果（ADR-0041 决策 4）。
    ///
    /// 业务级失败不带走收信连接；但若命令超时导致会话帧状态未定义（`activity.is_poisoned()`），
    /// 必须向上返回致命错误立即重建会话（P1-5）。
    async fn serve_fetch_by_uid(
        &mut self,
        session: &mut async_imap::Session<Conn>,
        targets: &[SyncTarget],
        request: FetchByUidRequest,
    ) -> Result<(), ReceiveError> {
        let outcome = self
            .fetch_by_uid(session, targets, &request.folder, request.uid)
            .await;
        let _ = request.reply.send(outcome);
        if self.activity.is_poisoned() {
            return Err(ReceiveError::new(
                AccountDetailCode::SyncFailed,
                "按需拉取超时，重建 IMAP 会话",
            ));
        }
        Ok(())
    }

    async fn fetch_by_uid(
        &mut self,
        session: &mut async_imap::Session<Conn>,
        targets: &[SyncTarget],
        folder: &str,
        uid: u32,
    ) -> Result<Option<MailMessage>, String> {
        // 按需拉取是 RPC，报错仍是协议 `error.message`（ADR-0048 L6 不涉及）。
        ensure_selected(
            session,
            &mut self.selected,
            folder,
            self.capabilities.condstore,
            &self.activity,
            self.receive,
        )
        .await
        .map_err(|error| error.to_string())?;
        let role = match targets.iter().find(|target| target.name == folder) {
            Some(target) => target.role,
            None => match store_of(self.ctx) {
                Some(store) => {
                    let account_owned = self.account.to_string();
                    let folder_owned = folder.to_string();
                    run_sync_blocking(move || {
                        store
                            .folder_by_name(&account_owned, &folder_owned)
                            .ok()
                            .flatten()
                            .and_then(|record| record.role)
                    })
                    .await
                    .ok()
                    .flatten()
                }
                None => None,
            },
        };
        let guard = parse_guard_of(self.ctx);
        let now = now_unix();
        let data_timeout = stage_timeouts().data_inactivity;
        let mut found: Option<(MailMessage, bool)> = None;
        {
            let fetches = with_inactivity_timeout(
                &self.activity,
                self.receive,
                data_timeout,
                session.uid_fetch(uid.to_string(), "(UID FLAGS INTERNALDATE BODY.PEEK[])"),
            )
            .await
            .map_err(|_| "按需拉取 FETCH 超时".to_string())?
            .map_err(|error| format!("按需拉取 FETCH 失败: {error}"))?;
            futures::pin_mut!(fetches);
            while let Some(fetch) =
                with_inactivity_timeout(&self.activity, self.receive, data_timeout, fetches.next())
                    .await
                    .map_err(|_| "按需拉取 FETCH 流超时".to_string())?
            {
                let fetch = fetch.map_err(|error| format!("按需拉取 FETCH 流出错: {error}"))?;
                // 服务器可能夹带别的 FETCH（例如并发的标记变化）；只认请求的那一封。
                if fetch.uid != Some(uid) || found.is_some() {
                    continue;
                }
                let Some(body) = fetch.body() else { continue };
                let raw = body.to_vec();
                let received_at = arrival_from_fetch(&fetch, now);
                let flags = extract_fetch_flags(&fetch);
                let guard_bg = guard.clone();
                let account_owned = self.account.to_string();
                let folder_owned = folder.to_string();
                let folder_role = FolderRole::to_column(role).to_string();
                let (mut message, quarantined) = run_sync_blocking(move || {
                    let quarantined = guard_bg.as_ref().is_some_and(|g| {
                        g.begin_parse(&account_owned, &folder_owned, uid)
                            == ParseDisposition::Quarantined
                    });
                    let message = if quarantined {
                        crate::diag_log::health().record_poison_pill_quarantined();
                        crate::diag_log::emit_line(&format!(
                            "[maild/receive] 账户 {account_owned}: 文件夹 {folder_owned} UID {uid} 命中上次崩溃残留标记，按需拉取已隔离降级解析"
                        ));
                        parse_quarantined_message_at(
                            &account_owned,
                            &uid.to_string(),
                            &raw,
                            received_at,
                        )
                    } else {
                        parse_message_at(&account_owned, &uid.to_string(), &raw, received_at)
                    };
                    (message, quarantined)
                })
                .await
                .map_err(|error| format!("按需拉取解析任务失败: {error}"))?;
                message.folder = folder.to_string();
                message.folder_role = folder_role;
                apply_observed_flags(&mut message, flags);
                found = Some((message, quarantined));
            }
        }
        let message = match found {
            Some((message, quarantined)) => {
                let store_opt = store_of(self.ctx);
                let guard_bg = (!quarantined).then_some(guard).flatten();
                let account_owned = self.account.to_string();
                let folder_owned = folder.to_string();
                let stored = run_sync_blocking(move || {
                    let mut message = message;
                    if let Some(store) = store_opt {
                        let outcome = store
                            .insert_message_returning(&message)
                            .map_err(|error| format!("按需拉取落库失败: {error}"))?;
                        if outcome.inserted {
                            message.thread_id = outcome.thread_id;
                            message.thread_muted = outcome.thread_muted;
                        }
                    }
                    if let Some(g) = &guard_bg {
                        g.finish_parse(&account_owned, &folder_owned, uid);
                    }
                    Ok::<_, String>(message)
                })
                .await
                .map_err(|error| format!("按需拉取落库任务失败: {error}"))??;
                Some(stored)
            }
            None => None,
        };
        Ok(message)
    }
}

/// 冷启动的 UID 清单：用 `UID SEARCH <seq>:*` 只要最新 `limit` 封的 UID；服务器不支持或
/// 结果异常时回退到 `UID FETCH 1:* (UID)`（每条只有几个字节）。返回升序。
async fn list_uids_for_cold_start(
    session: &mut async_imap::Session<Conn>,
    exists: u32,
    limit: usize,
    activity: &IoActivity,
    receive: &Receive,
) -> Result<Vec<u32>, ReceiveError> {
    let from_seq = (exists as usize).saturating_sub(limit).saturating_add(1);
    let search_outcome = with_control_timeout(
        activity,
        receive,
        stage_timeouts().control_command,
        session.uid_search(format!("{from_seq}:*")),
    )
    .await
    .map_err(fixed(AccountDetailCode::SyncFailed, "冷启动 UID SEARCH 超时"))?;
    if let Ok(hits) = search_outcome {
        let mut uids: Vec<u32> = hits.into_iter().collect();
        if !uids.is_empty() {
            uids.sort_unstable();
            uids.dedup();
            return Ok(uids);
        }
    }
    let mut uids = fetch_uid_list(session, "1:*", activity, receive).await?;
    uids.sort_unstable();
    uids.dedup();
    Ok(uids)
}

/// 游标之后的 UID 清单（增量积压分批用）。返回升序，已滤掉 `< start_uid` 的那条
/// （RFC 3501：`N:*` 在 N 大于最大 UID 时仍返回最大 UID）。
async fn list_uids_from(
    session: &mut async_imap::Session<Conn>,
    start_uid: u32,
    activity: &IoActivity,
    receive: &Receive,
) -> Result<Vec<u32>, ReceiveError> {
    let range = format!("{start_uid}:*");
    let search_outcome = with_control_timeout(
        activity,
        receive,
        stage_timeouts().control_command,
        session.uid_search(format!("UID {range}")),
    )
    .await
    .map_err(fixed(AccountDetailCode::SyncFailed, "增量 UID SEARCH 超时"))?;
    let mut uids: Vec<u32> = match search_outcome {
        Ok(hits) if !hits.is_empty() => hits.into_iter().collect(),
        _ => fetch_uid_list(session, &range, activity, receive).await?,
    };
    uids.retain(|uid| *uid >= start_uid);
    uids.sort_unstable();
    uids.dedup();
    Ok(uids)
}

/// `UID FETCH <range> (UID)`：只取 UID，不带标记与正文。
async fn fetch_uid_list(
    session: &mut async_imap::Session<Conn>,
    range: &str,
    activity: &IoActivity,
    receive: &Receive,
) -> Result<Vec<u32>, ReceiveError> {
    let timeout = stage_timeouts().control_command;
    let fetches = with_inactivity_timeout(activity, receive, timeout, session.uid_fetch(range, "(UID)"))
        .await
        .map_err(fixed(AccountDetailCode::SyncFailed, "UID 清单 FETCH 超时"))?
        .map_err(sync_stage("UID 清单 FETCH 失败"))?;
    futures::pin_mut!(fetches);
    let mut uids = Vec::new();
    while let Some(fetch) = with_inactivity_timeout(activity, receive, timeout, fetches.next())
        .await
        .map_err(fixed(AccountDetailCode::SyncFailed, "UID 清单 FETCH 流超时"))?
    {
        let fetch = fetch.map_err(sync_stage("UID 清单 FETCH 流出错"))?;
        if let Some(uid) = fetch.uid {
            uids.push(uid);
        }
    }
    Ok(uids)
}

/// `UID FETCH <range> (UID RFC822.SIZE)`：轻量探针，同时带回各封邮件的字节大小以供 >512 KiB 门控。
async fn fetch_uid_size_list(
    session: &mut async_imap::Session<Conn>,
    range: &str,
    activity: &IoActivity,
    receive: &Receive,
) -> Result<Vec<(u32, Option<u32>)>, ReceiveError> {
    let timeout = stage_timeouts().control_command;
    let fetches = with_inactivity_timeout(
        activity,
        receive,
        timeout,
        session.uid_fetch(range, "(UID RFC822.SIZE)"),
    )
    .await
    .map_err(fixed(AccountDetailCode::SyncFailed, "UID/SIZE 清单 FETCH 超时"))?
    .map_err(sync_stage("UID/SIZE 清单 FETCH 失败"))?;
    futures::pin_mut!(fetches);
    let mut entries = Vec::new();
    while let Some(fetch) = with_inactivity_timeout(activity, receive, timeout, fetches.next())
        .await
        .map_err(fixed(AccountDetailCode::SyncFailed, "UID/SIZE 清单 FETCH 流超时"))?
    {
        let fetch = fetch.map_err(sync_stage("UID/SIZE 清单 FETCH 流出错"))?;
        if let Some(uid) = fetch.uid {
            entries.push((uid, fetch.size));
        }
    }
    Ok(entries)
}

#[derive(Debug)]
enum SelectivePartRole {
    BodyText,
    BodyHtml,
    InlineOrSmallAttachment {
        filename: String,
        mime_type: String,
        content_id: String,
        inline: bool,
    },
    SkippedAttachment {
        filename: String,
        mime_type: String,
        content_id: String,
        inline: bool,
        estimated_size: u64,
    },
}

#[derive(Debug)]
struct SelectivePartPlan {
    part_index: u32,
    section: Vec<u32>,
    content_type: String,
    charset: String,
    transfer_encoding: String,
    role: SelectivePartRole,
}

#[derive(Debug)]
struct SelectiveFetchPlan {
    parts: Vec<SelectivePartPlan>,
}

fn find_body_param<'a>(
    params: Option<&'a [(std::borrow::Cow<'a, str>, std::borrow::Cow<'a, str>)]>,
    key: &str,
) -> Option<&'a str> {
    params?.iter().find_map(|(k, v)| {
        k.eq_ignore_ascii_case(key).then_some(v.as_ref())
    })
}

fn format_section_path(section: &[u32]) -> String {
    section
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

/// 遍历 `BODYSTRUCTURE` 生成选择性抓取计划（与 `mime::collect_parts` 的 `part_index` 与上限规则一致）。
///
/// 返回 `None` 表示不可安全拆分（如嵌套深度超限、空 multipart、含 `message/rfc822` 嵌套信件，
/// 或没有任何超过 `mime.rs` 落库上限的可跳过附件）——调用方应立即回退 1-RTT `BODY.PEEK[]`。
fn build_selective_fetch_plan(
    bs: &async_imap::imap_proto::BodyStructure<'_>,
) -> Option<SelectiveFetchPlan> {
    let mut parts = Vec::new();
    let mut part_index: u32 = 0;
    let mut inlined_total: u64 = 0;
    let mut skipped_any = false;
    if !walk_bodystructure(
        bs,
        0,
        &[],
        &mut part_index,
        &mut inlined_total,
        &mut parts,
        &mut skipped_any,
    ) {
        return None;
    }
    if !skipped_any {
        return None;
    }
    Some(SelectiveFetchPlan { parts })
}

fn walk_bodystructure(
    node: &async_imap::imap_proto::BodyStructure<'_>,
    depth: usize,
    section_path: &[u32],
    part_index: &mut u32,
    inlined_total: &mut u64,
    out_parts: &mut Vec<SelectivePartPlan>,
    skipped_any: &mut bool,
) -> bool {
    use async_imap::imap_proto::{BodyStructure, ContentEncoding};

    if depth > mime::MAX_MULTIPART_DEPTH {
        return false;
    }
    let current_index = *part_index;
    *part_index = part_index.saturating_add(1);

    match node {
        BodyStructure::Multipart { bodies, .. } => {
            if bodies.is_empty() {
                return false;
            }
            for (i, child) in bodies.iter().enumerate() {
                let mut child_section = section_path.to_vec();
                child_section.push((i + 1) as u32);
                if !walk_bodystructure(
                    child,
                    depth.saturating_add(1),
                    &child_section,
                    part_index,
                    inlined_total,
                    out_parts,
                    skipped_any,
                ) {
                    return false;
                }
            }
            true
        }
        // `message/rfc822` 的节号规则在各服务器间差异极大：直接回退 `BODY.PEEK[]` 保证零歧义。
        BodyStructure::Message { .. } => false,
        BodyStructure::Basic { common, other, .. } | BodyStructure::Text { common, other, .. } => {
            let section = if section_path.is_empty() {
                vec![1]
            } else {
                section_path.to_vec()
            };
            let mime_type = format!("{}/{}", common.ty.ty, common.ty.subtype).to_ascii_lowercase();
            let is_attachment_disposition = common
                .disposition
                .as_ref()
                .is_some_and(|d| d.ty.eq_ignore_ascii_case("attachment"));
            let raw_filename = common
                .disposition
                .as_ref()
                .and_then(|d| find_body_param(d.params.as_deref(), "filename"))
                .or_else(|| find_body_param(common.ty.params.as_deref(), "name"))
                .unwrap_or("");
            let filename = mime::sanitize_header(raw_filename, 255);
            let content_id = other
                .id
                .as_deref()
                .map(|v| {
                    mime::sanitize_header(&mime::strip_angle_brackets(v), mime::MAX_MESSAGE_ID_BYTES)
                })
                .unwrap_or_default();
            let charset = find_body_param(common.ty.params.as_deref(), "charset")
                .unwrap_or("utf-8")
                .to_string();
            let transfer_encoding = match &other.transfer_encoding {
                ContentEncoding::SevenBit => "7bit".to_string(),
                ContentEncoding::EightBit => "8bit".to_string(),
                ContentEncoding::Binary => "binary".to_string(),
                ContentEncoding::Base64 => "base64".to_string(),
                ContentEncoding::QuotedPrintable => "quoted-printable".to_string(),
                ContentEncoding::Other(value) => value.to_string(),
            };
            let estimated_size: u64 = match &other.transfer_encoding {
                ContentEncoding::Base64 => ((other.octets as u64) * 3) / 4,
                _ => other.octets as u64,
            };

            let is_body_candidate = (mime_type == "text/plain" || mime_type == "text/html")
                && !is_attachment_disposition
                && filename.is_empty();
            if is_body_candidate {
                // 异常巨大的纯文本/HTML 正文直接回退整信处理，避免无界内存占用。
                if estimated_size > mime::ATTACHMENT_INLINE_MAX_BYTES as u64 {
                    return false;
                }
                let role = if mime_type == "text/plain" {
                    SelectivePartRole::BodyText
                } else {
                    SelectivePartRole::BodyHtml
                };
                out_parts.push(SelectivePartPlan {
                    part_index: current_index,
                    section,
                    content_type: mime_type,
                    charset,
                    transfer_encoding,
                    role,
                });
                return true;
            }

            let inline = !is_attachment_disposition && !content_id.is_empty();
            let exceeds_cap = estimated_size > mime::ATTACHMENT_INLINE_MAX_BYTES as u64
                || inlined_total.saturating_add(estimated_size)
                    > mime::ATTACHMENT_INLINE_TOTAL_MAX_BYTES as u64;
            let sanitized_mime = mime::sanitize_header(&mime_type, 255);
            let role = if exceeds_cap {
                *skipped_any = true;
                SelectivePartRole::SkippedAttachment {
                    filename,
                    mime_type: sanitized_mime,
                    content_id,
                    inline,
                    estimated_size,
                }
            } else {
                *inlined_total = inlined_total.saturating_add(estimated_size);
                SelectivePartRole::InlineOrSmallAttachment {
                    filename,
                    mime_type: sanitized_mime,
                    content_id,
                    inline,
                }
            };
            out_parts.push(SelectivePartPlan {
                part_index: current_index,
                section,
                content_type: mime_type,
                charset,
                transfer_encoding,
                role,
            });
            true
        }
    }
}

fn decode_section_part(
    content_type: &str,
    charset: &str,
    transfer_encoding: &str,
    raw_section: &[u8],
) -> Option<(String, Vec<u8>)> {
    let safe_ct = mime::sanitize_header(content_type, 255);
    let safe_cs = mime::sanitize_header(charset, 64);
    let safe_te = mime::sanitize_header(transfer_encoding, 64);
    let header = format!(
        "Content-Type: {safe_ct}; charset=\"{safe_cs}\"\r\nContent-Transfer-Encoding: {safe_te}\r\n\r\n"
    );
    let mut synthetic = Vec::with_capacity(header.len() + raw_section.len());
    synthetic.extend_from_slice(header.as_bytes());
    synthetic.extend_from_slice(raw_section);
    let parsed = parse_mail(&synthetic).ok()?;
    let text = parsed.get_body().unwrap_or_default();
    let raw = parsed.get_body_raw().ok()?;
    Some((text, raw))
}

fn assemble_selective_message(
    account: &str,
    uid: u32,
    received_at: u64,
    header_bytes: &[u8],
    plan: &SelectiveFetchPlan,
    fetched_sections: &HashMap<Vec<u32>, Vec<u8>>,
) -> Option<MailMessage> {
    let (headers, _) = mailparse::parse_headers(header_bytes).ok()?;
    let get = |name: &str| -> String { headers.get_first_value(name).unwrap_or_default() };

    let mut texts: Vec<String> = Vec::new();
    let mut htmls: Vec<String> = Vec::new();
    let mut attachments: Vec<crate::events::MailAttachment> = Vec::new();
    let mut inlined_total: usize = 0;

    for part in &plan.parts {
        match &part.role {
            SelectivePartRole::BodyText => {
                let raw = fetched_sections.get(&part.section)?;
                let (decoded, _) = decode_section_part(
                    &part.content_type,
                    &part.charset,
                    &part.transfer_encoding,
                    raw,
                )?;
                let trimmed = decoded.trim_end().to_string();
                if !trimmed.is_empty() {
                    texts.push(trimmed);
                }
            }
            SelectivePartRole::BodyHtml => {
                let raw = fetched_sections.get(&part.section)?;
                let (decoded, _) = decode_section_part(
                    &part.content_type,
                    &part.charset,
                    &part.transfer_encoding,
                    raw,
                )?;
                let trimmed = decoded.trim_end().to_string();
                if !trimmed.is_empty() {
                    htmls.push(trimmed);
                }
            }
            SelectivePartRole::InlineOrSmallAttachment {
                filename,
                mime_type,
                content_id,
                inline,
            } => {
                let raw = fetched_sections.get(&part.section)?;
                let (_, bytes) = decode_section_part(
                    &part.content_type,
                    &part.charset,
                    &part.transfer_encoding,
                    raw,
                )?;
                let size = bytes.len();
                let content = if size <= mime::ATTACHMENT_INLINE_MAX_BYTES
                    && inlined_total.saturating_add(size)
                        <= mime::ATTACHMENT_INLINE_TOTAL_MAX_BYTES
                {
                    inlined_total = inlined_total.saturating_add(size);
                    Some(bytes)
                } else {
                    None
                };
                attachments.push(crate::events::MailAttachment {
                    part_index: part.part_index,
                    filename: filename.clone(),
                    mime_type: mime_type.clone(),
                    content_id: content_id.clone(),
                    inline: *inline,
                    size: size as u64,
                    stored: content.is_some(),
                    content,
                });
            }
            SelectivePartRole::SkippedAttachment {
                filename,
                mime_type,
                content_id,
                inline,
                estimated_size,
            } => {
                attachments.push(crate::events::MailAttachment {
                    part_index: part.part_index,
                    filename: filename.clone(),
                    mime_type: mime_type.clone(),
                    content_id: content_id.clone(),
                    inline: *inline,
                    size: *estimated_size,
                    stored: false,
                    content: None,
                });
            }
        }
    }

    let text_joined = texts.join("\n");
    let html_joined = htmls.join("\n");
    let mut body = if text_joined.is_empty() {
        mime::html_to_text(&html_joined)
    } else {
        text_joined
    };
    mime::truncate_utf8_bytes(&mut body, mime::MAX_STORED_TEXT_BYTES);
    let mut body_html = html_joined;
    if mime::truncate_utf8_bytes(&mut body_html, mime::MAX_STORED_HTML_BYTES) {
        body_html.push_str(mime::HTML_TRUNCATION_MARKER);
    }
    let snippet = mime::snippet_of(&body);

    let date_at = mime::parse_date_header(&get("Date"));
    let sort_at = mime::sort_key(date_at, received_at);
    let has_attachments = attachments.iter().any(|attachment| !attachment.inline);
    let unsubscribe = mime::parse_unsubscribe_headers(&headers);

    Some(MailMessage {
        account: account.to_string(),
        uid: uid.to_string(),
        sender: get("From"),
        recipient: sanitize_detail_owned(&get("To")),
        subject: get("Subject"),
        body,
        received_at,
        message_id: mime::sanitize_header(
            &mime::strip_angle_brackets(&get("Message-ID")),
            mime::MAX_MESSAGE_ID_BYTES,
        ),
        in_reply_to: mime::sanitize_header(
            &mime::strip_angle_brackets(&get("In-Reply-To")),
            mime::MAX_MESSAGE_ID_BYTES,
        ),
        references: mime::sanitize_header(&get("References"), mime::MAX_REFERENCES_BYTES),
        cc: mime::sanitize_header(&get("Cc"), mime::MAX_ADDRESS_LIST_BYTES),
        bcc: mime::sanitize_header(&get("Bcc"), mime::MAX_ADDRESS_LIST_BYTES),
        reply_to: mime::sanitize_header(&get("Reply-To"), mime::MAX_ADDRESS_LIST_BYTES),
        date_at,
        sort_at,
        body_html,
        snippet,
        has_attachments,
        seen: false,
        flagged: false,
        answered: false,
        deleted: false,
        attachments,
        folder: String::new(),
        folder_role: String::new(),
        thread_id: 0,
        unsubscribe,
        thread_muted: false,
        declutter_silent: false,
    })
}

enum SelectiveAttempt {
    Delivered(Box<MailMessage>),
    /// 会话帧完整，可直接在同一连接上回退 `BODY.PEEK[]`。
    FallbackClean,
    /// `BODYSTRUCTURE` 响应破坏了 wire 解析缓冲或超时：已标记跳过该 UID，需重建会话后改走 `BODY.PEEK[]`。
    Fatal(ReceiveError),
}

async fn try_fetch_oversized_via_bodystructure(
    session: &mut async_imap::Session<Conn>,
    account: &str,
    target: &SyncTarget,
    uid: u32,
    activity: &IoActivity,
    receive: &Receive,
) -> SelectiveAttempt {
    use async_imap::imap_proto::SectionPath;

    let data_timeout = stage_timeouts().data_inactivity;
    let uid_str = uid.to_string();
    let now = now_unix();

    let mut header_bytes: Option<Vec<u8>> = None;
    let mut plan: Option<SelectiveFetchPlan> = None;
    let mut received_at = now;
    let mut flags = ObservedFlags::default();

    {
        let fetches = match with_inactivity_timeout(
            activity,
            receive,
            data_timeout,
            session.uid_fetch(
                &uid_str,
                "(UID FLAGS INTERNALDATE BODYSTRUCTURE BODY.PEEK[HEADER])",
            ),
        )
        .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => {
                return classify_bodystructure_error(
                    error,
                    &target.name,
                    uid,
                    activity,
                    receive,
                );
            }
            Err(abort) => {
                receive.mark_bodystructure_skip(&target.name, uid);
                return SelectiveAttempt::Fatal(fixed(
                    AccountDetailCode::SyncFailed,
                    "BODYSTRUCTURE FETCH 超时",
                )(abort));
            }
        };
        futures::pin_mut!(fetches);
        while let Some(item) =
            match with_inactivity_timeout(activity, receive, data_timeout, fetches.next()).await {
                Ok(item) => item,
                Err(abort) => {
                    receive.mark_bodystructure_skip(&target.name, uid);
                    return SelectiveAttempt::Fatal(fixed(
                        AccountDetailCode::SyncFailed,
                        "BODYSTRUCTURE FETCH 流超时",
                    )(abort));
                }
            }
        {
            let fetch = match item {
                Ok(fetch) => fetch,
                Err(error) => {
                    return classify_bodystructure_error(
                        error,
                        &target.name,
                        uid,
                        activity,
                        receive,
                    );
                }
            };
            if fetch.uid != Some(uid) {
                continue;
            }
            received_at = arrival_from_fetch(&fetch, now);
            for flag in fetch.flags() {
                match flag {
                    async_imap::types::Flag::Seen => flags.seen = true,
                    async_imap::types::Flag::Flagged => flags.flagged = true,
                    async_imap::types::Flag::Answered => flags.answered = true,
                    async_imap::types::Flag::Deleted => flags.deleted = true,
                    _ => {}
                }
            }
            if let Some(hdr) = fetch.header() {
                header_bytes = Some(hdr.to_vec());
            }
            if let Some(bs) = fetch.bodystructure() {
                plan = build_selective_fetch_plan(bs);
            }
        }
    }

    let (Some(header_bytes), Some(plan)) = (header_bytes, plan) else {
        return SelectiveAttempt::FallbackClean;
    };

    let needed_sections: Vec<Vec<u32>> = plan
        .parts
        .iter()
        .filter(|part| !matches!(part.role, SelectivePartRole::SkippedAttachment { .. }))
        .map(|part| part.section.clone())
        .collect();

    let mut fetched_sections: HashMap<Vec<u32>, Vec<u8>> = HashMap::new();
    if !needed_sections.is_empty() {
        let items = needed_sections
            .iter()
            .map(|sec| format!("BODY.PEEK[{}]", format_section_path(sec)))
            .collect::<Vec<_>>()
            .join(" ");
        let query = format!("(UID {items})");
        let fetches = match with_inactivity_timeout(
            activity,
            receive,
            data_timeout,
            session.uid_fetch(&uid_str, &query),
        )
        .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => {
                return classify_bodystructure_error(
                    error,
                    &target.name,
                    uid,
                    activity,
                    receive,
                );
            }
            Err(abort) => {
                receive.mark_bodystructure_skip(&target.name, uid);
                return SelectiveAttempt::Fatal(fixed(
                    AccountDetailCode::SyncFailed,
                    "选择性正文节 FETCH 超时",
                )(abort));
            }
        };
        futures::pin_mut!(fetches);
        while let Some(item) =
            match with_inactivity_timeout(activity, receive, data_timeout, fetches.next()).await {
                Ok(item) => item,
                Err(abort) => {
                    receive.mark_bodystructure_skip(&target.name, uid);
                    return SelectiveAttempt::Fatal(fixed(
                        AccountDetailCode::SyncFailed,
                        "选择性正文节 FETCH 流超时",
                    )(abort));
                }
            }
        {
            let fetch = match item {
                Ok(fetch) => fetch,
                Err(error) => {
                    return classify_bodystructure_error(
                        error,
                        &target.name,
                        uid,
                        activity,
                        receive,
                    );
                }
            };
            if fetch.uid != Some(uid) {
                continue;
            }
            for sec in &needed_sections {
                if let Some(bytes) = fetch.section(&SectionPath::Part(sec.clone(), None)) {
                    fetched_sections.insert(sec.clone(), bytes.to_vec());
                }
            }
        }
    }

    if needed_sections
        .iter()
        .any(|sec| !fetched_sections.contains_key(sec))
    {
        return SelectiveAttempt::FallbackClean;
    }

    let account_owned = account.to_string();
    let folder_name = target.name.clone();
    let folder_role = FolderRole::to_column(target.role).to_string();
    let Ok(Some(mut message)) = run_sync_blocking(move || {
        assemble_selective_message(
            &account_owned,
            uid,
            received_at,
            &header_bytes,
            &plan,
            &fetched_sections,
        )
    })
    .await
    else {
        return SelectiveAttempt::FallbackClean;
    };
    message.folder = folder_name;
    message.folder_role = folder_role;
    message.seen = flags.seen;
    message.flagged = flags.flagged;
    message.answered = flags.answered;
    message.deleted = flags.deleted;
    SelectiveAttempt::Delivered(Box::new(message))
}

fn classify_bodystructure_error(
    error: async_imap::error::Error,
    folder: &str,
    uid: u32,
    activity: &IoActivity,
    receive: &Receive,
) -> SelectiveAttempt {
    use async_imap::error::Error;
    match error {
        // 服务器以合法 IMAP 帧拒绝命令：会话流干净，当场回退 `BODY.PEEK[]`。
        Error::No(_) | Error::Bad(_) | Error::Validate(_) => SelectiveAttempt::FallbackClean,
        // wire 解析错误或连接故障：async-imap 读缓冲可能停留在畸形行，必须标记跳过并重建会话。
        other => {
            receive.mark_bodystructure_skip(folder, uid);
            activity.mark_poisoned();
            SelectiveAttempt::Fatal(sync_stage("BODYSTRUCTURE 解析失败，重建会话回退整信")(other))
        }
    }
}

/// 判定当前同步批次是否为真正的「主文件夹增量实时到达」：
/// 仅当同步目标为主文件夹、既非冷启动（已有持久化 `last_seen_uid`）又未在本轮发生 `UIDVALIDITY` 重建时为真。
pub(crate) fn compute_is_live_arrival(
    is_primary: bool,
    is_cold_start: bool,
    rebuilt_this_sync: bool,
) -> bool {
    is_primary && !is_cold_start && !rebuilt_this_sync
}

/// 统一落库后钩子（供测试记录落库观测事实）。
fn on_message_stored(
    ctx: &Context,
    message: &MailMessage,
    outcome: InsertOutcome,
    is_live_arrival: bool,
) {
    #[cfg(test)]
    if let Some(log) = ctx.get::<tests::TestArrivalLog>() {
        log.record(message, outcome, is_live_arrival);
    }
    #[cfg(not(test))]
    let _ = (ctx, message, outcome, is_live_arrival);
}

/// 全部 3 条主收件箱投递路径（大邮件选择性抓取 / 常规 IMAP 抓取 / 外部 provider）的唯一权威落库与广播入口：
/// 1. 严格先在有界阻塞池完成 `insert_message_returning` 落库；
/// 2. 回填权威 `thread_id` / `thread_muted`；
/// 3. 在提交广播之前统一执行 `declutter::apply_post_store`；
/// 4. 若 `auto_moved == true`（已显式发出 `MailboxChanged(scope="account")`），跳过通知广播；
///    否则通过强类型 [`crate::store::MailCommitted`] 事件广播（由 `StorePlugin` 跳过重复落库后
///    沿原始作用域投递 `MailFiltered`），写库失败绝不跳过或误发广播。
///
/// 返回是否成功落库（用于 provider 批次计数）。
async fn commit_and_emit_primary_async(
    ctx: &Context,
    account: &str,
    message: MailMessage,
    is_live_arrival: bool,
    receive: &Receive,
    error_label: &'static str,
) -> bool {
    let Some(store) = store_of(ctx) else {
        ctx.emit::<MailFiltered>(message);
        return true;
    };
    let store_id = store.instance_id();
    let ctx_bg = ctx.clone();
    let receive_bg = receive.clone();
    let account_owned = account.to_string();
    let now = now_unix();
    let outcome = run_sync_blocking(move || {
        let mut message = message;
        match store.insert_message_returning(&message) {
            Ok(outcome) => {
                if outcome.inserted {
                    message.thread_id = outcome.thread_id;
                    message.thread_muted = outcome.thread_muted;
                }
                on_message_stored(&ctx_bg, &message, outcome, is_live_arrival);
                let declutter = crate::declutter::apply_post_store(
                    &ctx_bg,
                    &store,
                    &mut message,
                    outcome,
                    is_live_arrival,
                    now,
                    Some(&receive_bg),
                );
                Some((!declutter.auto_moved, message))
            }
            Err(error) => {
                crate::diag_log::emit_line(&format!(
                    "[maild/receive] 账户 {account_owned}: {error_label}: {error}"
                ));
                None
            }
        }
    })
    .await;
    match outcome {
        Ok(Some((should_emit, message))) => {
            if should_emit {
                emit_committed_primary(ctx, store_id, message);
            }
            true
        }
        Ok(None) => false,
        Err(error) => {
            crate::diag_log::emit_line(&format!(
                "[maild/receive] 账户 {account}: {error_label}任务失败: {error}"
            ));
            false
        }
    }
}

/// 对 `> 512 KiB` 大邮件尝试 `BODYSTRUCTURE` 选择性抓取（跳过超过 `mime.rs` 上限的大附件，
/// 保留附件元数据）；若服务器不支持或响应异常，立即安全回退到 `BODY.PEEK[]` 且零漏信。
#[allow(clippy::too_many_arguments)]
async fn fetch_oversized_and_deliver(
    session: &mut async_imap::Session<Conn>,
    ctx: &Context,
    account: &str,
    target: &SyncTarget,
    state: &mut FolderSession,
    uid: u32,
    start_uid: u32,
    notify_from: u32,
    is_live_arrival: bool,
    highest: &mut u32,
    activity: &IoActivity,
    receive: &Receive,
) -> Result<(), ReceiveError> {
    if uid < start_uid {
        return Ok(());
    }
    match try_fetch_oversized_via_bodystructure(session, account, target, uid, activity, receive)
        .await
    {
        SelectiveAttempt::Delivered(boxed) => {
            let message = *boxed;
            *highest = (*highest).max(uid);
            if !state.recent.insert(uid) {
                return Ok(());
            }
            if target.is_primary && uid >= notify_from {
                let decision = ctx
                    .waterfall::<MailReceived, _>(message.clone(), |_m| {
                        Box::pin(async move { FilterDecision::Accept })
                    })
                    .await;
                if decision == FilterDecision::Accept {
                    commit_and_emit_primary_async(
                        ctx,
                        account,
                        message,
                        is_live_arrival,
                        receive,
                        "主文件夹落库失败",
                    )
                    .await;
                }
            } else if let Some(store) = store_of(ctx) {
                let account_owned = account.to_string();
                let folder_name = target.name.clone();
                let ctx_bg = ctx.clone();
                let inserted = run_sync_blocking(move || {
                    let mut message = message;
                    match store.insert_message_returning(&message) {
                        Ok(outcome) => {
                            if outcome.inserted {
                                message.thread_id = outcome.thread_id;
                                message.thread_muted = outcome.thread_muted;
                            }
                            on_message_stored(&ctx_bg, &message, outcome, is_live_arrival);
                            outcome.inserted
                        }
                        Err(error) => {
                            crate::diag_log::emit_line(&format!(
                                "[maild/receive] 账户 {account_owned}: 次级文件夹选择性落库失败: {error}"
                            ));
                            false
                        }
                    }
                })
                .await
                .unwrap_or(false);
                if inserted {
                    emit_folder_mailbox_changed(ctx, account, &folder_name);
                }
            }
            Ok(())
        }
        SelectiveAttempt::FallbackClean => {
            let set = uid.to_string();
            fetch_and_deliver(
                session,
                ctx,
                account,
                target,
                state,
                &set,
                start_uid,
                notify_from,
                is_live_arrival,
                highest,
                activity,
                receive,
            )
            .await
        }
        SelectiveAttempt::Fatal(error) => Err(error),
    }
}

#[cfg(test)]
fn flush_silent_batch(
    ctx: &Context,
    account: &str,
    folder: &str,
    is_live_arrival: bool,
    batch: &mut Vec<MailMessage>,
) -> usize {
    if batch.is_empty() {
        return 0;
    }
    let mut inserted = 0;
    if let Some(store) = store_of(ctx) {
        match store.insert_messages_batch(batch) {
            Ok(outcomes) => {
                for (msg, outcome) in batch.iter_mut().zip(outcomes) {
                    if outcome.inserted {
                        inserted += 1;
                        msg.thread_id = outcome.thread_id;
                        msg.thread_muted = outcome.thread_muted;
                    }
                    on_message_stored(ctx, msg, outcome, is_live_arrival);
                }
                if inserted > 0 {
                    emit_folder_mailbox_changed(ctx, account, folder);
                }
            }
            Err(error) => {
                crate::diag_log::emit_line(&format!(
                    "[maild/receive] 账户 {account}: 静默批量落库失败: {error}"
                ));
            }
        }
    }
    batch.clear();
    inserted
}

async fn flush_silent_batch_async(
    ctx: &Context,
    account: &str,
    folder: &str,
    is_live_arrival: bool,
    batch: &mut Vec<MailMessage>,
) -> usize {
    if batch.is_empty() {
        return 0;
    }
    let taken = std::mem::take(batch);
    let Some(store) = store_of(ctx) else {
        return 0;
    };
    let ctx_bg = ctx.clone();
    let account_owned = account.to_string();
    let inserted = run_sync_blocking(move || {
        let mut taken = taken;
        let mut inserted = 0usize;
        match store.insert_messages_batch(&taken) {
            Ok(outcomes) => {
                for (msg, outcome) in taken.iter_mut().zip(outcomes) {
                    if outcome.inserted {
                        inserted += 1;
                        msg.thread_id = outcome.thread_id;
                        msg.thread_muted = outcome.thread_muted;
                    }
                    on_message_stored(&ctx_bg, msg, outcome, is_live_arrival);
                }
            }
            Err(error) => {
                crate::diag_log::emit_line(&format!(
                    "[maild/receive] 账户 {account_owned}: 静默批量落库失败: {error}"
                ));
            }
        }
        inserted
    })
    .await
    .unwrap_or(0);
    if inserted > 0 {
        emit_folder_mailbox_changed(ctx, account, folder);
    }
    inserted
}

fn extract_fetch_flags(fetch: &async_imap::types::Fetch) -> ObservedFlags {
    let mut flags = ObservedFlags::default();
    for flag in fetch.flags() {
        match flag {
            async_imap::types::Flag::Seen => flags.seen = true,
            async_imap::types::Flag::Flagged => flags.flagged = true,
            async_imap::types::Flag::Answered => flags.answered = true,
            async_imap::types::Flag::Deleted => flags.deleted = true,
            _ => {}
        }
    }
    flags
}

fn apply_observed_flags(message: &mut MailMessage, flags: ObservedFlags) {
    message.seen = flags.seen;
    message.flagged = flags.flagged;
    message.answered = flags.answered;
    message.deleted = flags.deleted;
}

/// 抓一组 UID 的完整报文并逐封投递。报文以流的形式逐封解析，同一时刻只有一封驻留内存。
///
/// `notify_from > 0` 时，主文件夹里 UID 小于它的邮件静默落库而不走实时通知链路
/// （冷启动截断时防止一次性轰炸几百条通知，ADR-0041 决策 1）。
#[allow(clippy::too_many_arguments)]
async fn fetch_and_deliver(
    session: &mut async_imap::Session<Conn>,
    ctx: &Context,
    account: &str,
    target: &SyncTarget,
    state: &mut FolderSession,
    uid_set: &str,
    start_uid: u32,
    notify_from: u32,
    is_live_arrival: bool,
    highest: &mut u32,
    activity: &IoActivity,
    receive: &Receive,
) -> Result<(), ReceiveError> {
    let data_timeout = stage_timeouts().data_inactivity;
    let fetches = with_inactivity_timeout(
        activity,
        receive,
        data_timeout,
        session.uid_fetch(uid_set, "(UID FLAGS INTERNALDATE BODY.PEEK[])"),
    )
    .await
    .map_err(fixed(AccountDetailCode::SyncFailed, "UID FETCH 超时"))?
    .map_err(sync_stage("UID FETCH 失败"))?;
    futures::pin_mut!(fetches);
    let guard = parse_guard_of(ctx);
    let now = now_unix();
    let mut silent_batch: Vec<MailMessage> = Vec::new();
    while let Some(fetch) = match with_inactivity_timeout(activity, receive, data_timeout, fetches.next()).await {
        Ok(item) => item,
        Err(abort) => {
            flush_silent_batch_async(ctx, account, &target.name, is_live_arrival, &mut silent_batch)
                .await;
            return Err(fixed(AccountDetailCode::SyncFailed, "FETCH 流超时")(abort));
        }
    } {
        let fetch = match fetch {
            Ok(fetch) => fetch,
            Err(error) => {
                flush_silent_batch_async(
                    ctx,
                    account,
                    &target.name,
                    is_live_arrival,
                    &mut silent_batch,
                )
                .await;
                return Err(sync_stage("FETCH 流出错")(error));
            }
        };
        let Some(uid) = fetch.uid else { continue };
        // RFC 3501 的 `N:*`：当 N 大于最大 UID 时服务器仍会返回最大 UID 那一条。
        // 不过滤就会每次重复处理最后一封。
        if uid < start_uid {
            continue;
        }
        *highest = (*highest).max(uid);
        if !state.recent.insert(uid) {
            continue;
        }
        let Some(body) = fetch.body() else { continue };
        let raw = body.to_vec();
        let received_at = arrival_from_fetch(&fetch, now);
        let flags = extract_fetch_flags(&fetch);
        let deliver_primary = target.is_primary && uid >= notify_from;

        // 无论报文大小（小尺寸深嵌套 MIME 也可能慢），统一下沉有界阻塞池执行
        // 原子 `ParseGuard` + MIME 解析，保证 `current_thread` Tokio 反应堆零阻塞。
        let guard_bg = guard.clone();
        let account_owned = account.to_string();
        let folder_name = target.name.clone();
        let display_name = target.display_name.clone();
        let folder_role = FolderRole::to_column(target.role).to_string();
        let (mut message, quarantined) = run_sync_blocking(move || {
            let quarantined = guard_bg.as_ref().is_some_and(|g| {
                g.begin_parse(&account_owned, &folder_name, uid) == ParseDisposition::Quarantined
            });
            let message = if quarantined {
                crate::diag_log::health().record_poison_pill_quarantined();
                crate::diag_log::emit_line(&format!(
                    "[maild/receive] 账户 {account_owned}: 文件夹 {display_name} UID {uid} 命中上次崩溃残留标记，已隔离降级解析"
                ));
                parse_quarantined_message_at(&account_owned, &uid.to_string(), &raw, received_at)
            } else {
                parse_message_at(&account_owned, &uid.to_string(), &raw, received_at)
            };
            // 非主文件夹或冷启动静默回填：解析已完成即清除单条 `in_flight` 标记（原子替换，保留 quarantined 集）。
            if !deliver_primary && !quarantined {
                if let Some(g) = &guard_bg {
                    g.finish_parse(&account_owned, &folder_name, uid);
                }
            }
            (message, quarantined)
        })
        .await
        .map_err(blocking_task_error("MIME 解析任务失败"))?;
        message.folder = target.name.clone();
        message.folder_role = folder_role;
        apply_observed_flags(&mut message, flags);

        if deliver_primary {
            flush_silent_batch_async(ctx, account, &target.name, is_live_arrival, &mut silent_batch)
                .await;
            // `mail/received` waterfall 过滤链：绝不跨 `.await` 持有 SQLite 写事务（P1-10）。
            let decision = ctx
                .waterfall::<MailReceived, _>(message.clone(), |_m| {
                    Box::pin(async move { FilterDecision::Accept })
                })
                .await;
            if decision == FilterDecision::Accept {
                // 严格事件顺序不变量（P1-10）+ ADR-0052 落库后整理：
                // 先完成 SQLite 提交与 declutter 编排，再发出强类型已提交事件。
                commit_and_emit_primary_async(
                    ctx,
                    account,
                    message,
                    is_live_arrival,
                    receive,
                    "主文件夹落库失败",
                )
                .await;
            }
            if !quarantined {
                if let Some(g) = guard.clone() {
                    let account_owned = account.to_string();
                    let folder_name = target.name.clone();
                    let _ = run_sync_blocking(move || {
                        g.finish_parse(&account_owned, &folder_name, uid);
                    })
                    .await;
                }
            }
        } else {
            // 非主文件夹或冷启动静默回填：按最多 50 封合 1 次 `synchronous = FULL` 事务批量提交（不跨 `.await`）。
            silent_batch.push(message);
            if silent_batch.len() >= SILENT_INSERT_BATCH_SIZE {
                flush_silent_batch_async(
                    ctx,
                    account,
                    &target.name,
                    is_live_arrival,
                    &mut silent_batch,
                )
                .await;
            }
        }
    }
    flush_silent_batch_async(ctx, account, &target.name, is_live_arrival, &mut silent_batch).await;
    Ok(())
}

fn arrival_from_fetch(fetch: &async_imap::types::Fetch, now: u64) -> u64 {
    fetch
        .internal_date()
        .and_then(|dt| u64::try_from(dt.timestamp()).ok())
        .map(|ts| mime::sanitize_arrival_secs(ts, now))
        .unwrap_or(now)
}

/// MIME → [`MailMessage`]：解析 RFC 5322 事实、正文（纯文本 + HTML 原文）与附件（ADR-0025）。
pub fn parse_message(account: &str, uid: &str, raw: &[u8]) -> MailMessage {
    let received_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    parse_message_at(account, uid, raw, received_at)
}

fn parse_guard_of(ctx: &Context) -> Option<ParseGuard> {
    if let Some(guard) = ctx.get::<ParseGuard>() {
        return Some((*guard).clone());
    }
    store_of(ctx).and_then(|store| ParseGuard::from_db_path(&store.db_path))
}

/// [`parse_message`] 的可注入到达时间版本。`received_at` 是最佳已知到达时刻（IMAP
/// `INTERNALDATE`、provider 收信时刻，缺失时回退本机首次观测时刻），与 `Date` 头无关；
/// 显式传入使排序与可信度判定可确定性测试。
pub fn parse_message_at(account: &str, uid: &str, raw: &[u8], received_at: u64) -> MailMessage {
    // 在调用 `mailparse::parse_mail` 前做线性无递归 multipart 深度预扫描，阻断
    // `mailparse 0.16` 递归解析与 `ParsedMail::drop` 在 2 MiB 线程栈上的栈溢出 abort。
    if mime::exceeds_multipart_depth_limit(raw, mime::MAX_MULTIPART_DEPTH) {
        crate::diag_log::health().record_mime_depth_degraded();
        crate::diag_log::emit_line(&format!(
            "[maild/receive] 账户 {account}: UID {uid} 超过 multipart 嵌套深度上限 ({})，已降级解析",
            mime::MAX_MULTIPART_DEPTH
        ));
        return parse_degraded_depth_exceeded_at(account, uid, raw, received_at);
    }

    let parsed = parse_mail(raw).ok();
    let get = |name: &str| -> String {
        parsed
            .as_ref()
            .and_then(|m| m.get_headers().get_first_value(name))
            .unwrap_or_default()
    };

    let parts = parsed.as_ref().map(mime::collect_parts).unwrap_or_default();
    // text/plain 优先；只有 HTML 的邮件走真正的 HTML → 文本转换，
    // 而不是删标签（`<style>` / `<script>` 的内容不得进正文）。
    let mut body = if parts.text.is_empty() {
        mime::html_to_text(&parts.html)
    } else {
        parts.text
    };
    mime::truncate_utf8_bytes(&mut body, mime::MAX_STORED_TEXT_BYTES);
    let mut body_html = parts.html;
    if mime::truncate_utf8_bytes(&mut body_html, mime::MAX_STORED_HTML_BYTES) {
        body_html.push_str(mime::HTML_TRUNCATION_MARKER);
    }
    let snippet = mime::snippet_of(&body);

    let date_at = mime::parse_date_header(&get("Date"));
    let sort_at = mime::sort_key(date_at, received_at);
    let attachments = parts.attachments;
    let has_attachments = attachments.iter().any(|attachment| !attachment.inline);
    let unsubscribe = parsed
        .as_ref()
        .and_then(|mail| mime::parse_unsubscribe_headers(&mail.headers));

    MailMessage {
        account: account.to_string(),
        uid: uid.to_string(),
        sender: get("From"),
        // ADR-0022：收件人取 To 头首值，有界脱敏（展示性元数据）。
        recipient: sanitize_detail_owned(&get("To")),
        subject: get("Subject"),
        body,
        received_at,
        message_id: mime::sanitize_header(
            &mime::strip_angle_brackets(&get("Message-ID")),
            mime::MAX_MESSAGE_ID_BYTES,
        ),
        in_reply_to: mime::sanitize_header(
            &mime::strip_angle_brackets(&get("In-Reply-To")),
            mime::MAX_MESSAGE_ID_BYTES,
        ),
        references: mime::sanitize_header(&get("References"), mime::MAX_REFERENCES_BYTES),
        cc: mime::sanitize_header(&get("Cc"), mime::MAX_ADDRESS_LIST_BYTES),
        bcc: mime::sanitize_header(&get("Bcc"), mime::MAX_ADDRESS_LIST_BYTES),
        reply_to: mime::sanitize_header(&get("Reply-To"), mime::MAX_ADDRESS_LIST_BYTES),
        date_at,
        sort_at,
        body_html,
        snippet,
        has_attachments,
        // 标记位由 M4.5-05 的写路径与同步填充；解析阶段一律 false。
        seen: false,
        flagged: false,
        answered: false,
        deleted: false,
        attachments,
        // 文件夹由同步路径填充：解析器只看报文，报文里没有「它在哪个信箱」。
        folder: String::new(),
        folder_role: String::new(),
        // 线程由 store 在落库时归并：它要查库里已有的边，解析阶段判定不了。
        thread_id: 0,
        unsubscribe,
        thread_muted: false,
        declutter_silent: false,
    }
}

/// 超过 multipart 嵌套深度上限时的安全降级解析：绝不调用 `mailparse::parse_mail`，
/// 仅用迭代式 `mailparse::parse_headers` 保留顶层头部，正文降级为有界纯文本并可选保留
/// 原始 `.eml` 附件。
fn parse_degraded_depth_exceeded_at(
    account: &str,
    uid: &str,
    raw: &[u8],
    received_at: u64,
) -> MailMessage {
    let (headers, body_offset) = mailparse::parse_headers(raw).unwrap_or_else(|_| (Vec::new(), 0));
    let get = |name: &str| -> String { headers.get_first_value(name).unwrap_or_default() };
    let raw_body = raw.get(body_offset..).unwrap_or_default();
    let preview_slice = &raw_body[..raw_body.len().min(mime::MAX_STORED_TEXT_BYTES)];
    let mut body: String = String::from_utf8_lossy(preview_slice)
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect();
    mime::truncate_utf8_bytes(&mut body, mime::MAX_STORED_TEXT_BYTES);
    let snippet = mime::snippet_of(&body);

    let date_at = mime::parse_date_header(&get("Date"));
    let sort_at = mime::sort_key(date_at, received_at);
    let attachments = vec![raw_fallback_attachment(raw)];
    let has_attachments = degraded_top_level_has_attachment(&get("Content-Disposition"));
    let unsubscribe = mime::parse_unsubscribe_headers(&headers);

    MailMessage {
        account: account.to_string(),
        uid: uid.to_string(),
        sender: get("From"),
        recipient: sanitize_detail_owned(&get("To")),
        subject: get("Subject"),
        body,
        received_at,
        message_id: mime::sanitize_header(
            &mime::strip_angle_brackets(&get("Message-ID")),
            mime::MAX_MESSAGE_ID_BYTES,
        ),
        in_reply_to: mime::sanitize_header(
            &mime::strip_angle_brackets(&get("In-Reply-To")),
            mime::MAX_MESSAGE_ID_BYTES,
        ),
        references: mime::sanitize_header(&get("References"), mime::MAX_REFERENCES_BYTES),
        cc: mime::sanitize_header(&get("Cc"), mime::MAX_ADDRESS_LIST_BYTES),
        bcc: mime::sanitize_header(&get("Bcc"), mime::MAX_ADDRESS_LIST_BYTES),
        reply_to: mime::sanitize_header(&get("Reply-To"), mime::MAX_ADDRESS_LIST_BYTES),
        date_at,
        sort_at,
        body_html: String::new(),
        snippet,
        has_attachments,
        seen: false,
        flagged: false,
        answered: false,
        deleted: false,
        attachments,
        folder: String::new(),
        folder_role: String::new(),
        thread_id: 0,
        unsubscribe,
        thread_muted: false,
        declutter_silent: false,
    }
}

/// 命中持久化毒信隔离标记时的安全降级解析：完全绕过 `mailparse`（含 `parse_headers`），
/// 仅对前 64 KiB 顶层原始字节做纯 Rust 头部提取，正文落安全占位说明并可选附带原始 `.eml`。
pub fn parse_quarantined_message_at(
    account: &str,
    uid: &str,
    raw: &[u8],
    received_at: u64,
) -> MailMessage {
    let header_map = scan_raw_top_headers(raw);
    let get = |name: &str| -> String {
        header_map
            .get(&name.to_ascii_lowercase())
            .cloned()
            .unwrap_or_default()
    };
    let body = "[此邮件因上次解析异常已被安全隔离，仅保留基础头部与原始附件]".to_string();
    let snippet = mime::snippet_of(&body);
    let attachments = vec![raw_fallback_attachment(raw)];
    let has_attachments = degraded_top_level_has_attachment(&get("Content-Disposition"));

    MailMessage {
        account: account.to_string(),
        uid: uid.to_string(),
        sender: mime::sanitize_header(&get("From"), mime::MAX_ADDRESS_LIST_BYTES),
        recipient: sanitize_detail_owned(&get("To")),
        subject: mime::sanitize_header(&get("Subject"), mime::MAX_ADDRESS_LIST_BYTES),
        body,
        received_at,
        message_id: mime::sanitize_header(
            &mime::strip_angle_brackets(&get("Message-ID")),
            mime::MAX_MESSAGE_ID_BYTES,
        ),
        in_reply_to: mime::sanitize_header(
            &mime::strip_angle_brackets(&get("In-Reply-To")),
            mime::MAX_MESSAGE_ID_BYTES,
        ),
        references: mime::sanitize_header(&get("References"), mime::MAX_REFERENCES_BYTES),
        cc: mime::sanitize_header(&get("Cc"), mime::MAX_ADDRESS_LIST_BYTES),
        bcc: mime::sanitize_header(&get("Bcc"), mime::MAX_ADDRESS_LIST_BYTES),
        reply_to: mime::sanitize_header(&get("Reply-To"), mime::MAX_ADDRESS_LIST_BYTES),
        date_at: None,
        sort_at: received_at,
        body_html: String::new(),
        snippet,
        has_attachments,
        seen: false,
        flagged: false,
        answered: false,
        deleted: false,
        attachments,
        folder: String::new(),
        folder_role: String::new(),
        thread_id: 0,
        unsubscribe: None,
        thread_muted: false,
        declutter_silent: false,
    }
}

/// 降级/隔离解析不展开深层 MIME 树；合成的 `message.eml` 仅作为原始报文恢复件，
/// 不得将纯文本或深度超限邮件误标为 `has_attachments = true`（污染「带附件」快速视图）。
/// 仅当顶层 `Content-Disposition` 显式声明为 `attachment` 时才返回 `true`。
fn degraded_top_level_has_attachment(content_disposition: &str) -> bool {
    content_disposition
        .split(';')
        .next()
        .is_some_and(|token| token.trim().eq_ignore_ascii_case("attachment"))
}

fn raw_fallback_attachment(raw: &[u8]) -> crate::events::MailAttachment {
    let content = (raw.len() <= mime::ATTACHMENT_INLINE_MAX_BYTES).then(|| raw.to_vec());
    crate::events::MailAttachment {
        part_index: 0,
        filename: "message.eml".to_string(),
        mime_type: "message/rfc822".to_string(),
        content_id: String::new(),
        inline: false,
        size: raw.len() as u64,
        stored: content.is_some(),
        content,
    }
}

/// 零依赖纯 Rust 顶层头部扫描（仅看前 64 KiB、遇空行停止），供毒信隔离路径使用。
fn scan_raw_top_headers(raw: &[u8]) -> HashMap<String, String> {
    let mut headers: HashMap<String, String> = HashMap::new();
    let bounded = &raw[..raw.len().min(64 * 1024)];
    let text = String::from_utf8_lossy(bounded);
    let mut current_key: Option<String> = None;
    for line in text.lines() {
        let trimmed_end = line.trim_end_matches('\r');
        if trimmed_end.is_empty() {
            break;
        }
        if trimmed_end.starts_with([' ', '\t']) {
            if let Some(key) = &current_key {
                if let Some(existing) = headers.get_mut(key) {
                    if existing.len() < mime::MAX_REFERENCES_BYTES {
                        existing.push(' ');
                        existing.push_str(trimmed_end.trim());
                    }
                }
            }
            continue;
        }
        if let Some((name, value)) = trimmed_end.split_once(':') {
            let key = name.trim().to_ascii_lowercase();
            if !key.is_empty() {
                headers
                    .entry(key.clone())
                    .or_insert_with(|| value.trim().to_string());
                current_key = Some(key);
            }
        }
    }
    headers
}

/// 为受管账户启动收信循环（ADR-0015 §7）。
///
/// 与 legacy 路径的区别：不经插件装配，事件走独立 realm scope（账户事件只见本账户 + ROOT），
/// 秘密经 [`SecretFetcher`] 每次连接前取入短生命周期缓冲。停止协议由调用方
/// （AccountManager）负责：`receive.shutdown()` 后 await 任务句柄，LIFO 逆序释放。
pub fn spawn_managed_receive(
    ctx: &Context,
    realm: RealmId,
    cfg: ReceiveConfig,
    secret_fetcher: SecretFetcher,
    scheduler: Option<Scheduler>,
) -> Result<(Receive, tokio::task::JoinHandle<()>), String> {
    let handle = tokio::runtime::Handle::try_current()
        .map_err(|_| "受管账户收信循环需要在 tokio 运行时内启动".to_string())?;
    let scoped = ctx.scoped(realm);
    let receive = Receive::new(&cfg.account);
    let task = handle.spawn(run_loop(
        cfg,
        scoped,
        receive.clone(),
        scheduler,
        CredentialSource::Sync(secret_fetcher),
    ));
    Ok((receive, task))
}

/// 为 OAuth2 受管账户启动异步取票收信循环（每次连接前经单飞令牌服务异步刷新 access_token）。
pub fn spawn_managed_receive_async(
    ctx: &Context,
    realm: RealmId,
    cfg: ReceiveConfig,
    secret_fetcher: AsyncSecretFetcher,
    scheduler: Option<Scheduler>,
) -> Result<(Receive, tokio::task::JoinHandle<()>), String> {
    let handle = tokio::runtime::Handle::try_current()
        .map_err(|_| "受管账户收信循环需要在 tokio 运行时内启动".to_string())?;
    let scoped = ctx.scoped(realm);
    let receive = Receive::new(&cfg.account);
    let task = handle.spawn(run_loop(
        cfg,
        scoped,
        receive.clone(),
        scheduler,
        CredentialSource::Async(secret_fetcher),
    ));
    Ok((receive, task))
}

// —— 委托收信（M4-05，ADR-0021）——

/// 委托收信批大小上限：响应必须落在 1 MiB 单帧内，内核侧 clamp，不信插件。
pub(crate) const PROVIDER_RECEIVE_BATCH_MAX: u64 = 20;
/// 单次轮询 tick 的连续拉取预算：超过后留待下一 tick 继续（防慢 provider 拖住任务）。
const PROVIDER_DRAIN_BUDGET: Duration = Duration::from_secs(90);

/// 委托收信的运行参数。
#[derive(Clone, Debug)]
pub(crate) struct ProviderReceiveSpec {
    pub(crate) account: String,
    /// 账户的规范远端邮箱地址；与可变 alias recipient 分开传递。
    pub(crate) address: String,
    pub(crate) provider_id: String,
    pub(crate) poll_secs: u64,
}

/// 为委托 incoming 的账户启动轮询收信循环。v1 仅 poll（无 IDLE 等价物），
/// 游标是库内最大数字 uid；停止协议与 [`spawn_managed_receive`] 相同。
pub(crate) fn spawn_provider_receive(
    ctx: &Context,
    realm: RealmId,
    spec: ProviderReceiveSpec,
) -> Result<(Receive, tokio::task::JoinHandle<()>), String> {
    let handle = tokio::runtime::Handle::try_current()
        .map_err(|_| "委托账户收信循环需要在 tokio 运行时内启动".to_string())?;
    let scoped = ctx.scoped(realm);
    let receive = Receive::new(&spec.account);
    let task = handle.spawn(run_provider_loop(spec, scoped, receive.clone()));
    Ok((receive, task))
}

async fn run_provider_loop(spec: ProviderReceiveSpec, ctx: Context, receive: Receive) {
    let mut first = true;
    let mut sync_rx = receive.sync_rx();
    let mut shutdown_rx = receive.shutdown_rx();
    loop {
        if receive.is_shutdown() {
            return;
        }
        receive.set_state(
            &ctx,
            if first {
                AccountStateKind::Connecting
            } else {
                AccountStateKind::Reconnecting
            },
        );
        first = false;
        let request = receive.take_manual_sync();
        let result = provider_drain(&spec, &ctx, &receive).await;
        if let Some((id, _)) = request {
            receive
                .finish_manual_sync(id, result.as_ref().map(|_| ()).map_err(ToString::to_string));
        }
        match result {
            Ok(count) => {
                eprintln!(
                    "[maild/provider] 委托收信 account={} provider={} outcome=delivered count={count}",
                    spec.account, spec.provider_id
                );
            }
            Err(error) => {
                receive.set_offline(&ctx, &error);
                receive.set_online(false);
                eprintln!(
                    "[maild/provider] 委托收信 account={} provider={} outcome=failed detail={error}",
                    spec.account, spec.provider_id
                );
                if receive.is_shutdown() {
                    return;
                }
                // 失败退避复用 reconnect 节奏的下限，避免紧贴 provider 重试。
                if !receive.backoff_sleep(Duration::from_secs(5)).await {
                    return;
                }
                sync_rx.borrow_and_update();
                continue;
            }
        }
        if receive.is_shutdown() {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(spec.poll_secs.max(1))) => {}
            _ = sync_rx.changed() => {}
            _ = shutdown_rx.changed() => {}
        }
    }
}

/// 一个轮询 tick：注册检查 → 以库内 max(uid) 为游标分批拉取 → 投递 waterfall。
/// 成功返回本 tick 实际投递条数。
async fn provider_drain(
    spec: &ProviderReceiveSpec,
    ctx: &Context,
    receive: &Receive,
) -> Result<usize, ReceiveError> {
    let registry = ctx
        .get::<crate::provider::ProviderRegistry>()
        .ok_or_else(|| ReceiveError::new(AccountDetailCode::Internal, "provider 注册表未装配"))?;
    let endpoint = registry.endpoint_of(&spec.provider_id).ok_or_else(|| {
        ReceiveError::new(
            AccountDetailCode::ProviderUnavailable,
            format!("provider {} 未注册", spec.provider_id),
        )
    })?;
    let store = ctx
        .get::<Store>()
        .ok_or_else(|| ReceiveError::new(AccountDetailCode::Internal, "store 服务未装配"))?;
    let account_owned = spec.account.clone();
    let initial_since = run_sync_blocking(move || store.max_numeric_uid(&account_owned))
        .await
        .map_err(blocking_task_error("游标查询任务失败"))?
        .map_err(store_stage("游标查询失败"))?
        .unwrap_or(0);
    let is_live_arrival = initial_since > 0;
    let mut since = initial_since;

    receive.set_state(ctx, AccountStateKind::Online);
    receive.set_online(true);

    let deadline = std::time::Instant::now() + PROVIDER_DRAIN_BUDGET;
    let mut delivered = 0_usize;
    loop {
        let value = endpoint
            .call(
                "transport/receive",
                serde_json::to_value(TransportReceiveRequest {
                    account: spec.account.clone(),
                    address: spec.address.clone(),
                    since_uid: since.to_string(),
                    max: PROVIDER_RECEIVE_BATCH_MAX,
                })
                .expect("transport receive DTO is serializable"),
                provider_call_budget(),
            )
            .await
            .map_err(provider_call_detail)?;
        let messages = parse_provider_messages(&spec.account, &value)?;
        if messages.is_empty() {
            return Ok(delivered);
        }
        let batch_len = messages.len() as u64;
        for msg in messages {
            if let Ok(uid) = msg.uid.parse::<u64>() {
                since = since.max(uid);
            }
            // 与 IMAP 路径同一条过滤链：store/filters/OTP/notify/推送全复用。
            let decision = ctx
                .waterfall::<MailReceived, _>(msg.clone(), |_m| {
                    Box::pin(async move { FilterDecision::Accept })
                })
                .await;
            if decision == FilterDecision::Accept
                && commit_and_emit_primary_async(
                    ctx,
                    &spec.account,
                    msg,
                    is_live_arrival,
                    receive,
                    "委托收信落库失败",
                )
                .await
            {
                delivered += 1;
            }
        }
        if batch_len < PROVIDER_RECEIVE_BATCH_MAX || std::time::Instant::now() >= deadline {
            return Ok(delivered);
        }
    }
}

/// 反向调用失败 → 循环可展示的 detail（不含插件消息体内容）。
///
/// `Unavailable` 的说明是 provider 模块自己写的（连接已关闭、端点已失效），不是插件原文，
/// 不作为 `server_detail` 透出；`Upstream` 的消息来自插件，脱敏后透出。
fn provider_call_detail(error: crate::provider::ProviderCallError) -> ReceiveError {
    match error {
        crate::provider::ProviderCallError::Unavailable(detail) => ReceiveError::new(
            AccountDetailCode::ProviderUnavailable,
            format!("provider 不可用: {detail}"),
        ),
        crate::provider::ProviderCallError::Timeout => {
            ReceiveError::new(AccountDetailCode::ProviderTimeout, "provider 响应超时")
        }
        crate::provider::ProviderCallError::Upstream { code, message } => ReceiveError::with_detail(
            AccountDetailCode::ProviderFailed,
            format!("provider 上报失败({code})"),
            crate::probe::sanitize_detail(&message),
        ),
    }
}

/// 校验并转换 transport/receive 应答。uid 必须是不超过 20 位十进制数字；
/// 字段长度沿用协议上限；account 由内核覆盖（不信任载荷中的同名键）。
fn parse_provider_messages(
    account: &str,
    value: &serde_json::Value,
) -> Result<Vec<MailMessage>, ReceiveError> {
    let invalid =
        |message: &str| ReceiveError::new(AccountDetailCode::ProviderResponseInvalid, message);
    let response: TransportReceiveResponse = serde_json::from_value(value.clone())
        .map_err(|_| invalid("provider receive 应答结构无效"))?;
    let now = now_unix();
    let mut out = Vec::with_capacity(response.messages.len());
    for item in response.messages {
        let uid = item.uid;
        if uid.is_empty() || uid.len() > 20 || !uid.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid("provider 返回非法 uid（必须是十进制数字）"));
        }
        if item.received_at > mime::LATEST_PLAUSIBLE_DATE_SECS {
            return Err(invalid("provider 返回非法 received_at"));
        }
        let received_at = if item.received_at >= mime::EARLIEST_PLAUSIBLE_DATE_SECS {
            mime::sanitize_arrival_secs(item.received_at, now)
        } else {
            item.received_at
        };
        let sender = sanitize_detail_owned(&item.sender);
        // recipient 是 ADR-0022 增补的可选键（地址层溯源）；缺省为空。
        let recipient = sanitize_detail_owned(&item.recipient);
        let subject = sanitize_detail_owned(&item.subject);
        let mut body = item.body;
        if body.len() > maild_client::MAX_BODY_BYTES {
            return Err(invalid("provider 消息正文超过协议上限"));
        }
        mime::truncate_utf8_bytes(&mut body, mime::MAX_STORED_TEXT_BYTES);
        // ADR-0025：provider 合同新增的可选头部键，缺省保持既有行为。
        let date_at = mime::parse_date_header(&item.date);
        let sort_at = mime::sort_key(date_at, received_at);
        let snippet = mime::snippet_of(&body);
        out.push(MailMessage {
            account: account.to_string(),
            uid,
            sender,
            recipient,
            subject,
            body,
            received_at,
            message_id: mime::sanitize_header(
                &mime::strip_angle_brackets(&item.message_id),
                mime::MAX_MESSAGE_ID_BYTES,
            ),
            cc: mime::sanitize_header(&item.cc, mime::MAX_ADDRESS_LIST_BYTES),
            reply_to: mime::sanitize_header(&item.reply_to, mime::MAX_ADDRESS_LIST_BYTES),
            date_at,
            sort_at,
            snippet,
            ..MailMessage::default()
        });
    }
    Ok(out)
}

fn sanitize_detail_owned(value: &str) -> String {
    let mut sanitized: String = value.chars().filter(|ch| !ch.is_control()).collect();
    if sanitized.len() > 512 {
        sanitized = sanitized.chars().take(512).collect();
    }
    sanitized
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) struct TestArrivalRecord {
        pub(super) account: String,
        pub(super) folder: String,
        pub(super) uid: String,
        pub(super) is_live_arrival: bool,
        pub(super) outcome: InsertOutcome,
    }

    #[derive(Default)]
    pub(super) struct TestArrivalLog {
        entries: Mutex<Vec<TestArrivalRecord>>,
    }

    impl Service for TestArrivalLog {
        fn name(&self) -> &'static str {
            "receive.test_arrival_log"
        }
    }

    impl TestArrivalLog {
        pub(super) fn record(
            &self,
            message: &MailMessage,
            outcome: InsertOutcome,
            is_live_arrival: bool,
        ) {
            self.entries.lock().unwrap().push(TestArrivalRecord {
                account: message.account.clone(),
                folder: message.folder.clone(),
                uid: message.uid.clone(),
                is_live_arrival,
                outcome,
            });
        }

        pub(super) fn snapshot(&self) -> Vec<TestArrivalRecord> {
            self.entries.lock().unwrap().clone()
        }
    }

    #[test]
    fn recent_uids_stay_bounded_and_reject_replays() {
        let mut recent = RecentUids::default();
        for uid in 1..=10_000 {
            assert!(recent.insert(uid), "首次见到 {uid}");
        }
        assert_eq!(recent.ring.len(), SESSION_DEDUP_CAPACITY, "环容量有界");
        assert_eq!(recent.highest, 10_000);
        // 环内的重放与早已挤出环的旧 UID 都视为已处理。
        assert!(!recent.insert(10_000));
        assert!(!recent.insert(9_999));
        assert!(!recent.insert(1));
        assert!(recent.insert(10_001));
        recent.reset();
        assert!(recent.insert(1), "UIDVALIDITY 翻转后重新计数");
    }

    #[test]
    fn reconnect_backoff_grows_exponentially_and_is_capped() {
        let within = |delay: Duration, base: u64| {
            delay >= Duration::from_secs(base) && delay <= Duration::from_millis(base * 1100)
        };
        assert!(within(reconnect_backoff(5, 0), 5), "首次失败按基数");
        assert!(within(reconnect_backoff(5, 1), 10));
        assert!(within(reconnect_backoff(5, 3), 40));
        assert!(within(reconnect_backoff(5, 6), 300), "封顶 300s");
        assert!(within(reconnect_backoff(5, 60), 300), "指数封顶不溢出");
        // 基数本身超过上限时尊重配置。
        assert!(within(reconnect_backoff(3_600, 2), 3_600));
        assert!(within(reconnect_backoff(0, 0), 1), "基数下界 1s");
    }

    #[test]
    fn initial_sync_limit_defaults_and_merges() {
        let base = ReceiveConfig::default();
        assert_eq!(base.initial_sync_limit, DEFAULT_INITIAL_SYNC_LIMIT);
        let parsed: ReceiveConfig = toml::from_str("account = \"a\"").unwrap();
        assert_eq!(parsed.initial_sync_limit, DEFAULT_INITIAL_SYNC_LIMIT);
        let frag = ReceiveConfig {
            initial_sync_limit: 0,
            ..ReceiveConfig::default()
        };
        assert_eq!(base.merge(&frag).initial_sync_limit, DEFAULT_INITIAL_SYNC_LIMIT, "零值不覆盖");
        let frag = ReceiveConfig {
            initial_sync_limit: 50,
            ..ReceiveConfig::default()
        };
        assert_eq!(base.merge(&frag).initial_sync_limit, 50);
    }

    #[test]
    fn provider_messages_reject_millisecond_received_at_and_clamp_far_future() {
        let bad = serde_json::json!({
            "messages": [{
                "uid": "1",
                "sender": "s@example.test",
                "subject": "ms bug",
                "body": "hi",
                "received_at": 1_795_000_000_000_u64
            }]
        });
        let err = parse_provider_messages("acc", &bad).unwrap_err().to_string();
        assert!(err.contains("received_at"), "{err}");

        let now = now_unix();
        let future = serde_json::json!({
            "messages": [{
                "uid": "2",
                "sender": "s@example.test",
                "subject": "future",
                "body": "hi",
                "received_at": 4_102_444_800_u64
            }]
        });
        let parsed = parse_provider_messages("acc", &future).unwrap();
        assert!(parsed[0].received_at <= now.saturating_add(60));
    }

    // —— ADR-0048 L6：每个 detail code 至少一条真实触发路径，整句与改造前逐字节一致 ——

    use tokio::io::AsyncBufReadExt;

    /// 本线程临时缩短分阶段超时；guard 释放时恢复。`#[tokio::test]` 是 current_thread，
    /// 被测 future 与它 spawn 的任务都跑在测试线程上。
    struct ShortTimeouts;

    impl ShortTimeouts {
        fn apply(patch: impl FnOnce(&mut StageTimeouts)) -> ShortTimeouts {
            let mut timeouts = STAGE_TIMEOUTS;
            patch(&mut timeouts);
            TEST_STAGE_TIMEOUTS.with(|cell| cell.set(Some(timeouts)));
            ShortTimeouts
        }
    }

    impl Drop for ShortTimeouts {
        fn drop(&mut self) {
            TEST_STAGE_TIMEOUTS.with(|cell| cell.set(None));
        }
    }

    const SHORT: Duration = Duration::from_millis(200);

    /// 单连接脚本化 IMAP 服务器：先写 `greeting`，之后每读到一行命令就写回
    /// `reply(tag, 命令名)`；`None` 表示不应答（模拟半开连接）。连接保持到客户端挂断。
    async fn scripted_server(greeting: &'static str, reply: fn(&str, &str) -> Option<String>) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else { return };
            let (read, mut write) = stream.into_split();
            if write.write_all(greeting.as_bytes()).await.is_err() {
                return;
            }
            let mut lines = tokio::io::BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut parts = line.splitn(3, ' ');
                let tag = parts.next().unwrap_or_default().to_string();
                let command = parts.next().unwrap_or_default().to_ascii_uppercase();
                if let Some(text) = reply(&tag, &command) {
                    if write.write_all(text.as_bytes()).await.is_err() {
                        return;
                    }
                }
            }
        });
        port
    }

    /// 接受连接后一言不发、只读不写（TLS 握手卡住）。
    async fn silent_server() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else { return };
            let mut sink = [0u8; 512];
            while matches!(stream.read(&mut sink).await, Ok(n) if n > 0) {}
        });
        port
    }

    /// 能走到 IDLE 的应答：CAPABILITY、SELECT 正常，其余交给 `rest`。
    fn session_reply(tag: &str, command: &str) -> Option<String> {
        match command {
            "LOGIN" => Some(format!("{tag} OK LOGIN completed\r\n")),
            "CAPABILITY" => Some(format!("* CAPABILITY IMAP4rev1 IDLE\r\n{tag} OK done\r\n")),
            "SELECT" => Some(format!(
                "* 0 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 1] ok\r\n{tag} OK [READ-WRITE] done\r\n"
            )),
            "LOGOUT" => Some(format!("* BYE\r\n{tag} OK bye\r\n")),
            _ => None,
        }
    }

    fn config(port: u16, tls: &str) -> ReceiveConfig {
        ReceiveConfig {
            account: "acc".into(),
            server: "127.0.0.1".into(),
            port,
            username: "dev".into(),
            password: "dev".into(),
            tls: tls.into(),
            reconnect_secs: 3600,
            ..ReceiveConfig::default()
        }
    }

    async fn serve_once(cfg: &ReceiveConfig, secret: &[u8]) -> ReceiveError {
        let ctx = Context::new();
        let receive = Receive::new(&cfg.account);
        let mut no_proxy = None;
        let mut no_network = None;
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            serve(
                cfg,
                &ctx,
                &receive,
                None,
                SecretBuffer::new(secret.to_vec()),
                &mut no_proxy,
                &mut no_network,
            ),
        )
        .await
        .expect("serve 必须在时限内失败");
        outcome.expect_err("serve 应失败")
    }

    fn assert_fixed(error: &ReceiveError, code: AccountDetailCode, sentence: &str) {
        assert_eq!(error.code(), code, "{error}");
        assert_eq!(error.to_string(), sentence);
        assert_eq!(error.server_detail(), "", "我们自己写的整句不透出原文: {error}");
    }

    /// 整句 = `前缀: 原文`，`server_detail` 就是原文。
    fn assert_prefixed(error: &ReceiveError, code: AccountDetailCode, prefix: &str) {
        assert_eq!(error.code(), code, "{error}");
        assert!(!error.server_detail().is_empty(), "{error}");
        assert_eq!(error.to_string(), format!("{prefix}: {}", error.server_detail()));
    }

    #[test]
    fn detail_codes_serialize_as_their_stable_names() {
        let mut seen = std::collections::BTreeSet::new();
        for code in AccountDetailCode::ALL {
            assert_eq!(serde_json::to_value(code).unwrap(), code.as_str());
            assert!(seen.insert(code.as_str()), "重复的 code {}", code.as_str());
        }
        let info = AccountStateInfo {
            detail: "IMAP 登录失败: no response: bad".into(),
            detail_code: Some(AccountDetailCode::LoginFailed),
            server_detail: "no response: bad".into(),
            ..AccountStateInfo::plain("acc", AccountStateKind::Offline)
        };
        assert_eq!(
            serde_json::to_value(&info).unwrap(),
            serde_json::json!({
                "account": "acc",
                "state": "offline",
                "detail": "IMAP 登录失败: no response: bad",
                "detail_code": "login_failed",
                "server_detail": "no response: bad",
            })
        );
        // 在线状态不带这两个键，老客户端看到的帧与以前相同。
        assert_eq!(
            serde_json::to_value(AccountStateInfo::plain("acc", AccountStateKind::Online)).unwrap(),
            serde_json::json!({"account": "acc", "state": "online", "detail": ""})
        );
    }

    #[test]
    fn server_detail_is_sanitized_but_the_sentence_is_not() {
        let raw = format!("line\r\nbreak {}", "x".repeat(400));
        let error = ReceiveError::with_detail(AccountDetailCode::SyncFailed, "LIST 失败", &raw);
        assert_eq!(error.to_string(), format!("LIST 失败: {raw}"), "整句逐字节保留");
        assert!(error.server_detail().len() <= 160);
        assert!(!error.server_detail().contains('\n'));
    }

    #[tokio::test]
    async fn connect_failed_reaches_the_account_state_with_code_and_os_text() {
        // 先占一个端口再关掉：连接被拒绝。
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let cfg = config(port, "none");
        let ctx = Context::new();
        let receive = Receive::new(&cfg.account);
        let task = tokio::spawn(run_loop(
            cfg,
            ctx,
            receive.clone(),
            None,
            CredentialSource::Inline,
        ));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while receive.state().state != AccountStateKind::Offline {
            assert!(tokio::time::Instant::now() < deadline, "应进入离线");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let state = receive.state();
        receive.shutdown();
        task.await.unwrap();
        assert_eq!(state.detail_code, Some(AccountDetailCode::ConnectFailed));
        assert!(!state.server_detail.is_empty());
        assert_eq!(
            state.detail,
            format!("连接 127.0.0.1:{port} 失败: {}", state.server_detail),
            "detail 整句与改造前相同"
        );
    }

    #[tokio::test]
    async fn connect_timeout_when_the_connect_budget_is_spent() {
        let _short = ShortTimeouts::apply(|t| t.connect_total = Duration::ZERO);
        let error = connect_client(&config(1, "none")).await.err().unwrap();
        assert_fixed(&error, AccountDetailCode::ConnectTimeout, "连接 127.0.0.1:1 失败: 连接超时");
    }

    #[tokio::test]
    async fn tls_failed_when_the_server_does_not_speak_tls() {
        let port = scripted_server("* OK plain text, not TLS\r\n", |_, _| None).await;
        let error = connect_client(&config(port, "implicit")).await.err().unwrap();
        assert_prefixed(&error, AccountDetailCode::TlsFailed, "TLS 握手失败");
    }

    #[tokio::test]
    async fn tls_timeout_when_the_handshake_hangs() {
        let _short = ShortTimeouts::apply(|t| t.handshake = SHORT);
        let port = silent_server().await;
        let error = connect_client(&config(port, "implicit")).await.err().unwrap();
        assert_fixed(&error, AccountDetailCode::TlsTimeout, "TLS / STARTTLS 握手超时");
    }

    #[tokio::test]
    async fn greeting_invalid_and_starttls_unsupported_carry_the_server_line() {
        let port = scripted_server("* BYE go away\r\n", |_, _| None).await;
        let error = connect_client(&config(port, "starttls")).await.err().unwrap();
        assert_prefixed(&error, AccountDetailCode::GreetingInvalid, "IMAP greeting 异常");
        assert_eq!(error.server_detail(), "* BYE go away");

        let port = scripted_server("* OK ready\r\n", |tag, _| Some(format!("{tag} BAD no tls\r\n"))).await;
        let error = connect_client(&config(port, "starttls")).await.err().unwrap();
        assert_prefixed(&error, AccountDetailCode::StarttlsUnsupported, "服务器不支持 STARTTLS");
        assert_eq!(error.server_detail(), "a0 BAD no tls");
    }

    /// 对端在 greeting 行尾前关闭：`read_line_exact` 自己写的中文不作为原文透出。
    #[tokio::test]
    async fn greeting_cut_off_hides_our_own_eof_text() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream.write_all(b"* OK").await;
            }
        });
        let error = connect_client(&config(port, "starttls")).await.err().unwrap();
        assert_fixed(
            &error,
            AccountDetailCode::GreetingInvalid,
            "读 greeting 失败: 连接在行尾前关闭",
        );
    }

    #[tokio::test]
    async fn login_failed_carries_the_server_response() {
        let port = scripted_server("* OK ready\r\n", |tag, command| match command {
            "LOGIN" => Some(format!("{tag} NO [AUTHENTICATIONFAILED] bad credentials\r\n")),
            _ => None,
        })
        .await;
        let error = serve_once(&config(port, "none"), b"wrong").await;
        assert_prefixed(&error, AccountDetailCode::LoginFailed, "IMAP 登录失败");
        assert!(error.server_detail().contains("bad credentials"), "{error}");
    }

    #[tokio::test]
    async fn login_timeout_when_login_is_never_answered() {
        let _short = ShortTimeouts::apply(|t| t.login = SHORT);
        let port = scripted_server("* OK ready\r\n", |_, _| None).await;
        let error = serve_once(&config(port, "none"), b"dev").await;
        assert_fixed(&error, AccountDetailCode::LoginTimeout, "IMAP 登录超时");
    }

    #[tokio::test]
    async fn credential_invalid_when_the_secret_is_not_utf8() {
        let port = scripted_server("* OK ready\r\n", |_, _| None).await;
        let error = serve_once(&config(port, "none"), &[0xff, 0xfe]).await;
        assert_fixed(&error, AccountDetailCode::CredentialInvalid, "账户密码不是有效的 UTF-8 文本");
    }

    #[tokio::test]
    async fn credential_unavailable_reaches_the_account_state_without_our_text() {
        let cfg = config(1, "none");
        let ctx = Context::new();
        let receive = Receive::new(&cfg.account);
        let fetcher: SecretFetcher = Arc::new(|| {
            Err(ReceiveError::new(
                AccountDetailCode::CredentialUnavailable,
                "凭据读取失败: 钥匙串已锁定",
            ))
        });
        let task = tokio::spawn(run_loop(
            cfg,
            ctx,
            receive.clone(),
            None,
            CredentialSource::Sync(fetcher),
        ));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while receive.state().state != AccountStateKind::Offline {
            assert!(tokio::time::Instant::now() < deadline, "应进入离线");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let state = receive.state();
        receive.shutdown();
        task.await.unwrap();
        assert_eq!(state.detail, "凭据读取失败: 钥匙串已锁定");
        assert_eq!(state.detail_code, Some(AccountDetailCode::CredentialUnavailable));
        assert_eq!(state.server_detail, "");
    }

    #[tokio::test]
    async fn sync_failed_when_the_primary_folder_cannot_be_selected() {
        let port = scripted_server("* OK ready\r\n", |tag, command| match command {
            "SELECT" => Some(format!("{tag} NO no such mailbox\r\n")),
            _ => session_reply(tag, command),
        })
        .await;
        let error = serve_once(&config(port, "none"), b"dev").await;
        assert_prefixed(&error, AccountDetailCode::SyncFailed, "SELECT INBOX 失败");
        assert!(error.server_detail().contains("no such mailbox"), "{error}");
    }

    #[tokio::test]
    async fn idle_failed_when_the_server_refuses_idle() {
        let port = scripted_server("* OK ready\r\n", |tag, command| match command {
            "IDLE" => Some(format!("{tag} BAD idle refused\r\n")),
            _ => session_reply(tag, command),
        })
        .await;
        let error = serve_once(&config(port, "none"), b"dev").await;
        assert_prefixed(&error, AccountDetailCode::IdleFailed, "IDLE 失败");
        assert!(error.server_detail().contains("idle refused"), "{error}");
    }

    #[tokio::test]
    async fn idle_timeout_when_idle_is_never_acknowledged() {
        let _short = ShortTimeouts::apply(|t| t.idle_init = SHORT);
        let port = scripted_server("* OK ready\r\n", session_reply).await;
        let error = serve_once(&config(port, "none"), b"dev").await;
        assert_fixed(&error, AccountDetailCode::IdleTimeout, "IDLE 启动超时");
    }

    #[tokio::test]
    async fn poll_failed_without_a_scheduler() {
        let port = scripted_server("* OK ready\r\n", session_reply).await;
        let cfg = ReceiveConfig {
            idle: false,
            ..config(port, "none")
        };
        let error = serve_once(&cfg, b"dev").await;
        assert_fixed(&error, AccountDetailCode::PollFailed, "轮询 receive 缺少 scheduler 服务");
    }

    // —— 委托收信 ——

    fn provider_spec() -> ProviderReceiveSpec {
        ProviderReceiveSpec {
            account: "acc".into(),
            address: "acc@example.test".into(),
            provider_id: "org.example.provider".into(),
            poll_secs: 60,
        }
    }

    /// 装配好 store 与注册表，注册一个端点；返回端点与它的出站帧接收端。
    fn provider_context() -> (
        Context,
        Arc<crate::provider::ProviderEndpoint>,
        mpsc::Receiver<String>,
    ) {
        let ctx = Context::new();
        ctx.provide::<Store>(Arc::new(Store::open("").unwrap()));
        let registry = crate::provider::ProviderRegistry::new();
        let (output, frames) = mpsc::channel(8);
        let endpoint = Arc::new(crate::provider::ProviderEndpoint::new(
            "org.example.provider".into(),
            output,
            crate::provider::SessionCallState::new(),
        ));
        registry.register(Arc::clone(&endpoint));
        ctx.provide::<crate::provider::ProviderRegistry>(registry);
        (ctx, endpoint, frames)
    }

    /// 回答下一帧反向调用。
    fn answer_next(
        endpoint: Arc<crate::provider::ProviderEndpoint>,
        mut frames: mpsc::Receiver<String>,
        reply: crate::provider::ProviderReply,
    ) {
        tokio::spawn(async move {
            let frame = frames.recv().await.expect("反向调用帧");
            let value: serde_json::Value = serde_json::from_str(&frame).unwrap();
            let id = value["id"].to_string();
            assert!(endpoint.calls().route(id.trim_matches('"'), reply));
            // 保持接收端存活，后续帧不至于变成「连接已关闭」。
            while frames.recv().await.is_some() {}
        });
    }

    async fn drain_once(ctx: &Context) -> ReceiveError {
        let receive = Receive::new("acc");
        tokio::time::timeout(Duration::from_secs(10), provider_drain(&provider_spec(), ctx, &receive))
            .await
            .expect("provider_drain 必须在时限内返回")
            .expect_err("provider_drain 应失败")
    }

    #[tokio::test]
    async fn internal_and_provider_unavailable_for_missing_registry_or_endpoint() {
        let error = drain_once(&Context::new()).await;
        assert_fixed(&error, AccountDetailCode::Internal, "provider 注册表未装配");

        let ctx = Context::new();
        ctx.provide::<crate::provider::ProviderRegistry>(crate::provider::ProviderRegistry::new());
        let error = drain_once(&ctx).await;
        assert_fixed(
            &error,
            AccountDetailCode::ProviderUnavailable,
            "provider org.example.provider 未注册",
        );

        // 端点的连接已断：provider 模块自己写的说明不透出。
        let (ctx, _endpoint, frames) = provider_context();
        drop(frames);
        let error = drain_once(&ctx).await;
        assert_fixed(
            &error,
            AccountDetailCode::ProviderUnavailable,
            "provider 不可用: provider 连接已关闭",
        );
    }

    #[tokio::test]
    async fn provider_timeout_when_the_plugin_never_answers() {
        let _short = ShortTimeouts::apply(|t| t.provider_call = Some(SHORT));
        let (ctx, _endpoint, _frames) = provider_context();
        let error = drain_once(&ctx).await;
        assert_fixed(&error, AccountDetailCode::ProviderTimeout, "provider 响应超时");
    }

    #[tokio::test]
    async fn provider_failed_carries_the_sanitized_plugin_message() {
        let (ctx, endpoint, frames) = provider_context();
        answer_next(
            endpoint,
            frames,
            crate::provider::ProviderReply::Err {
                code: -32020,
                message: "mailbox\nlocked".into(),
            },
        );
        let error = drain_once(&ctx).await;
        assert_eq!(error.code(), AccountDetailCode::ProviderFailed);
        assert_eq!(error.to_string(), "provider 上报失败(-32020): mailboxlocked");
        assert_eq!(error.server_detail(), "mailboxlocked");
    }

    #[tokio::test]
    async fn provider_response_invalid_for_a_malformed_batch() {
        let (ctx, endpoint, frames) = provider_context();
        answer_next(
            endpoint,
            frames,
            crate::provider::ProviderReply::Ok(serde_json::json!({"messages": [{"uid": "x1"}]})),
        );
        let error = drain_once(&ctx).await;
        assert_fixed(
            &error,
            AccountDetailCode::ProviderResponseInvalid,
            "provider receive 应答结构无效",
        );
    }

    #[test]
    fn op_failure_texts_split_into_prefix_and_server_text() {
        assert_eq!(
            op_failure_server_text("INBOX", "APPEND 失败: no response: quota"),
            Some("no response: quota")
        );
        assert_eq!(
            op_failure_server_text("Work/Old", "SELECT Work/Old 失败: no response: gone"),
            Some("no response: gone")
        );
        assert_eq!(
            op_failure_server_text("INBOX", "已复制并标记删除，EXPUNGE 失败: connection lost"),
            Some("connection lost")
        );
        for ours in ["用户放弃", "flag 载荷无法解析", "文件夹记录已丢失", "SELECT Other 失败: x"] {
            assert_eq!(op_failure_server_text("INBOX", ours), None, "{ours}");
        }
    }

    // —— Phase 1'A 门禁 2：IMAP 超时作废防错位、慢链路大邮件不活动超时、黑洞代理与停机优雅窗口 ——

    #[tokio::test(flavor = "current_thread")]
    async fn store_timeout_invalidates_session_and_prevents_response_misalignment() {
        let _short = ShortTimeouts::apply(|t| {
            t.control_command = Duration::from_millis(250);
            t.data_inactivity = Duration::from_millis(250);
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let sessions = Arc::new(AtomicU64::new(0));
        let conn2_tags = Arc::new(Mutex::new(Vec::<String>::new()));

        let server_sessions = Arc::clone(&sessions);
        let server_tags = Arc::clone(&conn2_tags);
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { break };
                let session_num = server_sessions.fetch_add(1, Ordering::SeqCst) + 1;
                let tags = Arc::clone(&server_tags);
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut lines = tokio::io::BufReader::new(r).lines();
                    if w.write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] ready\r\n").await.is_err() {
                        return;
                    }
                    let mut idling = false;
                    let mut idle_tag = String::new();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let trimmed = line.trim_end_matches('\r');
                        if idling && trimmed.trim() == "DONE" {
                            idling = false;
                            let _ = w.write_all(format!("{idle_tag} OK IDLE done\r\n").as_bytes()).await;
                            continue;
                        }
                        let parts: Vec<&str> = trimmed.split_whitespace().collect();
                        let (Some(tag), Some(cmd)) = (parts.first(), parts.get(1)) else {
                            continue;
                        };
                        let tag = tag.to_string();
                        let upper = cmd.to_ascii_uppercase();
                        if session_num >= 2 {
                            tags.lock().unwrap().push(format!("{tag}:{upper}"));
                        }
                        match upper.as_str() {
                            "CAPABILITY" => {
                                let _ = w
                                    .write_all(
                                        format!(
                                            "* CAPABILITY IMAP4rev1 IDLE\r\n{tag} OK CAPABILITY\r\n"
                                        )
                                        .as_bytes(),
                                    )
                                    .await;
                            }
                            "LOGIN" => {
                                let _ = w.write_all(format!("{tag} OK LOGIN\r\n").as_bytes()).await;
                            }
                            "LIST" => {
                                let _ = w
                                    .write_all(
                                        format!(
                                            "* LIST () \"/\" \"INBOX\"\r\n{tag} OK LIST\r\n"
                                        )
                                        .as_bytes(),
                                    )
                                    .await;
                            }
                            "SELECT" => {
                                let _ = w
                                    .write_all(
                                        format!(
                                            "* FLAGS (\\Seen \\Flagged)\r\n* 1 EXISTS\r\n* OK [UIDVALIDITY 1] v\r\n* OK [UIDNEXT 2] n\r\n{tag} OK [READ-WRITE] SELECT\r\n"
                                        )
                                        .as_bytes(),
                                    )
                                    .await;
                            }
                            "IDLE" => {
                                idling = true;
                                idle_tag = tag;
                                let _ = w.write_all(b"+ idling\r\n").await;
                            }
                            "UID" if parts.get(2).map(|s| s.to_ascii_uppercase()).as_deref() == Some("FETCH") => {
                                let raw = b"From: a@example.test\r\nSubject: test\r\n\r\nhi";
                                let items = parts.get(4..).map(|r| r.join(" ")).unwrap_or_default();
                                if items.to_ascii_uppercase().contains("BODY") {
                                    let _ = w
                                        .write_all(
                                            format!(
                                                "* 1 FETCH (UID 1 FLAGS () BODY[] {{{}}}\r\n",
                                                raw.len()
                                            )
                                            .as_bytes(),
                                        )
                                        .await;
                                    let _ = w.write_all(raw).await;
                                    let _ = w.write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes()).await;
                                } else {
                                    let _ = w
                                        .write_all(
                                            format!(
                                                "* 1 FETCH (UID 1 FLAGS ())\r\n{tag} OK FETCH\r\n"
                                            )
                                            .as_bytes(),
                                        )
                                        .await;
                                }
                            }
                            "UID" if parts.get(2).map(|s| s.to_ascii_uppercase()).as_deref() == Some("STORE") => {
                                if session_num == 1 {
                                    // 延迟超过 control_command(250ms)，随后发送迟到响应验证会话已被作废而非错位读入。
                                    tokio::time::sleep(Duration::from_millis(600)).await;
                                    let _ = w.write_all(format!("{tag} OK STALE STORE\r\n").as_bytes()).await;
                                } else {
                                    let _ = w.write_all(format!("{tag} OK STORE\r\n").as_bytes()).await;
                                }
                            }
                            "LOGOUT" => {
                                let _ = w.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes()).await;
                                break;
                            }
                            _ => {
                                let _ = w.write_all(format!("{tag} OK\r\n").as_bytes()).await;
                            }
                        }
                    }
                });
            }
        });

        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        ctx.provide::<Store>(Arc::clone(&store));
        let cfg = ReceiveConfig {
            account: "acc".into(),
            server: "127.0.0.1".into(),
            port,
            username: "u".into(),
            password: "p".into(),
            reconnect_secs: 1,
            idle: true,
            tls: "none".into(),
            ..ReceiveConfig::default()
        };
        let receive = Receive::new("acc");
        let task = tokio::spawn(run_loop(
            cfg,
            ctx.clone(),
            receive.clone(),
            None,
            CredentialSource::Inline,
        ));

        tokio::time::timeout(Duration::from_secs(5), receive.wait_online())
            .await
            .expect("首次上线");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while store.folder_by_name("acc", "INBOX").unwrap().is_none() {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        // 入队本地 Flag op：会话 1 上 STORE 超时 → 立即作废会话 1，op 进入 unknown 并由 Flag 重试机制在会话 2 干净执行。
        let msg = MailMessage {
            account: "acc".into(),
            folder: "INBOX".into(),
            uid: "1".into(),
            ..MailMessage::default()
        };
        store.insert_message(&msg).unwrap();
        let receipt = store
            .queue_flag_receipt(
                "acc",
                "INBOX",
                &["1".to_string()],
                crate::pending::MessageFlag::Seen,
                true,
                now_unix(),
            )
            .unwrap();
        assert_eq!(receipt.queued_uids.len(), 1);
        receive.wake_writes();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            let s = sessions.load(Ordering::SeqCst);
            let pending_ops = store.list_pending_ops(Some("acc"), true, 50).unwrap();
            let op_done = pending_ops.is_empty();
            if s >= 2 && op_done {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "会话未在超时后重建并完成后续 op: sessions={s}, pending={pending_ops:?}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(sessions.load(Ordering::SeqCst) >= 2, "超时后必须作废旧会话并建立新连接");
        assert!(
            conn2_tags.lock().unwrap().iter().any(|entry| entry.ends_with(":UID")),
            "重建会话 2 上应正常执行后续 UID STORE 且无 tagged 响应错位: {:?}",
            *conn2_tags.lock().unwrap()
        );

        receive.shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
        server_task.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slow_throttled_stream_completes_multi_mb_fetch_without_inactivity_timeout() {
        // 不活动超时设为 350ms，但总传输耗时 ~1000ms（约 3 倍于不活动超时），验证活跃流式传输绝不被误杀。
        let _short = ShortTimeouts::apply(|t| {
            t.data_inactivity = Duration::from_millis(350);
            t.control_command = Duration::from_secs(5);
        });

        let payload_len = 2 * 1024 * 1024; // 2 MiB
        let mut raw = b"From: big@example.test\r\nSubject: throttled-multi-mb\r\n\r\n".to_vec();
        raw.extend(std::iter::repeat_n(b'A', payload_len));
        let raw = Arc::new(raw);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let sessions = Arc::new(AtomicU64::new(0));
        let server_sessions = Arc::clone(&sessions);
        let server_raw = Arc::clone(&raw);

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { break };
                server_sessions.fetch_add(1, Ordering::SeqCst);
                let raw = Arc::clone(&server_raw);
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut lines = tokio::io::BufReader::new(r).lines();
                    if w.write_all(b"* OK ready\r\n").await.is_err() {
                        return;
                    }
                    let mut idling = false;
                    let mut idle_tag = String::new();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let trimmed = line.trim_end_matches('\r');
                        if idling && trimmed.trim() == "DONE" {
                            idling = false;
                            let _ = w.write_all(format!("{idle_tag} OK IDLE\r\n").as_bytes()).await;
                            continue;
                        }
                        let parts: Vec<&str> = trimmed.split_whitespace().collect();
                        let (Some(tag), Some(cmd)) = (parts.first(), parts.get(1)) else {
                            continue;
                        };
                        let tag = tag.to_string();
                        match cmd.to_ascii_uppercase().as_str() {
                            "CAPABILITY" => {
                                let _ = w.write_all(format!("* CAPABILITY IMAP4rev1 IDLE\r\n{tag} OK\r\n").as_bytes()).await;
                            }
                            "LOGIN" => {
                                let _ = w.write_all(format!("{tag} OK LOGIN\r\n").as_bytes()).await;
                            }
                            "LIST" => {
                                let _ = w.write_all(format!("* LIST () \"/\" \"INBOX\"\r\n{tag} OK LIST\r\n").as_bytes()).await;
                            }
                            "SELECT" => {
                                let _ = w.write_all(format!("* FLAGS (\\Seen)\r\n* 1 EXISTS\r\n* OK [UIDVALIDITY 1] v\r\n* OK [UIDNEXT 2] n\r\n{tag} OK [READ-WRITE] SELECT\r\n").as_bytes()).await;
                            }
                            "IDLE" => {
                                idling = true;
                                idle_tag = tag;
                                let _ = w.write_all(b"+ idling\r\n").await;
                            }
                            "UID" if parts.get(2).map(|s| s.to_ascii_uppercase()).as_deref() == Some("FETCH") => {
                                let items = parts.get(4..).map(|r| r.join(" ")).unwrap_or_default();
                                if items.to_ascii_uppercase().contains("BODY") {
                                    let _ = w
                                        .write_all(
                                            format!(
                                                "* 1 FETCH (UID 1 FLAGS () BODY[] {{{}}}\r\n",
                                                raw.len()
                                            )
                                            .as_bytes(),
                                        )
                                        .await;
                                    // 32 次 × 64 KiB，每次间隔 30ms ≈ 960ms（> 2.5× data_inactivity），持续有字节流。
                                    for chunk in raw.chunks(64 * 1024) {
                                        if w.write_all(chunk).await.is_err() {
                                            return;
                                        }
                                        let _ = w.flush().await;
                                        tokio::time::sleep(Duration::from_millis(30)).await;
                                    }
                                    let _ = w.write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes()).await;
                                } else {
                                    let _ = w.write_all(format!("* 1 FETCH (UID 1 FLAGS ())\r\n{tag} OK FETCH\r\n").as_bytes()).await;
                                }
                            }
                            "LOGOUT" => {
                                let _ = w.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes()).await;
                                break;
                            }
                            _ => {
                                let _ = w.write_all(format!("{tag} OK\r\n").as_bytes()).await;
                            }
                        }
                    }
                });
            }
        });

        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        ctx.provide::<Store>(Arc::clone(&store));
        let received = Arc::new(Mutex::new(Vec::<MailMessage>::new()));
        let rec_clone = Arc::clone(&received);
        let _listener = ctx.on_emit::<MailFiltered>(move |msg| {
            rec_clone.lock().unwrap().push(msg);
        });
        let cfg = ReceiveConfig {
            account: "slow".into(),
            server: "127.0.0.1".into(),
            port,
            username: "u".into(),
            password: "p".into(),
            idle: true,
            tls: "none".into(),
            ..ReceiveConfig::default()
        };
        let receive = Receive::new("slow");
        let start = tokio::time::Instant::now();
        let task = tokio::spawn(run_loop(
            cfg,
            ctx,
            receive.clone(),
            None,
            CredentialSource::Inline,
        ));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while received.lock().unwrap().is_empty() {
            assert!(tokio::time::Instant::now() < deadline, "限速大邮件应在不活动超时下完整送达");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            start.elapsed() >= Duration::from_millis(700),
            "传输应真实跨越多个不活动窗口: {:?}",
            start.elapsed()
        );
        assert_eq!(sessions.load(Ordering::SeqCst), 1, "单连接完成慢速大邮件，绝不触发重连");
        assert_eq!(received.lock().unwrap()[0].subject, "throttled-multi-mb");

        receive.shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
        server_task.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn blackhole_proxy_aborts_within_inactivity_timeout_and_respects_shutdown_grace() {
        // 1) 黑洞代理在 FETCH 正文中途停流：必须在 data_inactivity(300ms) 内中止并递增超时计数。
        {
            let _short = ShortTimeouts::apply(|t| {
                t.data_inactivity = Duration::from_millis(300);
                t.control_command = Duration::from_secs(5);
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server_task = tokio::spawn(async move {
                let Ok((stream, _)) = listener.accept().await else { return };
                let (r, mut w) = stream.into_split();
                let mut lines = tokio::io::BufReader::new(r).lines();
                let _ = w.write_all(b"* OK ready\r\n").await;
                while let Ok(Some(line)) = lines.next_line().await {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    let (Some(tag), Some(cmd)) = (parts.first(), parts.get(1)) else { continue };
                    match cmd.to_ascii_uppercase().as_str() {
                        "CAPABILITY" => {
                            let _ = w.write_all(format!("* CAPABILITY IMAP4rev1 IDLE\r\n{tag} OK\r\n").as_bytes()).await;
                        }
                        "LOGIN" => {
                            let _ = w.write_all(format!("{tag} OK LOGIN\r\n").as_bytes()).await;
                        }
                        "SELECT" => {
                            let _ = w.write_all(format!("* FLAGS (\\Seen)\r\n* 1 EXISTS\r\n* OK [UIDVALIDITY 1] v\r\n* OK [UIDNEXT 2] n\r\n{tag} OK [READ-WRITE] SELECT\r\n").as_bytes()).await;
                        }
                        "UID" => {
                            // 宣告 10000 字节但只发 16 字节随后黑洞静默。
                            let _ = w.write_all(b"* 1 FETCH (UID 1 FLAGS () BODY[] {10000}\r\nSubject: stall\r\n").await;
                            let _ = w.flush().await;
                            std::future::pending::<()>().await;
                        }
                        _ => {
                            let _ = w.write_all(format!("{tag} OK\r\n").as_bytes()).await;
                        }
                    }
                }
            });

            let before = crate::diag_log::health().imap_timeouts.load(Ordering::Relaxed);
            let started = tokio::time::Instant::now();
            let err = serve_once(&config(port, "none"), b"p").await;
            let elapsed = started.elapsed();
            assert_eq!(err.code(), AccountDetailCode::SyncFailed);
            assert!(
                elapsed < Duration::from_secs(2),
                "黑洞流应在 300ms 不活动超时后迅速中止，实际 {elapsed:?}"
            );
            assert!(
                crate::diag_log::health().imap_timeouts.load(Ordering::Relaxed) > before,
                "黑洞超时应记录 imap_timeouts 健康计数"
            );
            server_task.abort();
        }

        // 2) 长不活动超时（30s）下遇到黑洞流时收到 shutdown_rx：须在 ~2s 优雅窗口后立即干净退出。
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let in_fetch = Arc::new(tokio::sync::Notify::new());
            let in_fetch_srv = Arc::clone(&in_fetch);
            let server_task = tokio::spawn(async move {
                let Ok((stream, _)) = listener.accept().await else { return };
                let (r, mut w) = stream.into_split();
                let mut lines = tokio::io::BufReader::new(r).lines();
                let _ = w.write_all(b"* OK ready\r\n").await;
                while let Ok(Some(line)) = lines.next_line().await {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    let (Some(tag), Some(cmd)) = (parts.first(), parts.get(1)) else { continue };
                    match cmd.to_ascii_uppercase().as_str() {
                        "CAPABILITY" => {
                            let _ = w.write_all(format!("* CAPABILITY IMAP4rev1 IDLE\r\n{tag} OK\r\n").as_bytes()).await;
                        }
                        "LOGIN" => {
                            let _ = w.write_all(format!("{tag} OK LOGIN\r\n").as_bytes()).await;
                        }
                        "SELECT" => {
                            let _ = w.write_all(format!("* FLAGS (\\Seen)\r\n* 1 EXISTS\r\n* OK [UIDVALIDITY 1] v\r\n* OK [UIDNEXT 2] n\r\n{tag} OK [READ-WRITE] SELECT\r\n").as_bytes()).await;
                        }
                        "UID" => {
                            let _ = w.write_all(b"* 1 FETCH (UID 1 FLAGS () BODY[] {10000}\r\nSubject: blackhole\r\n").await;
                            let _ = w.flush().await;
                            in_fetch_srv.notify_one();
                            std::future::pending::<()>().await;
                        }
                        _ => {
                            let _ = w.write_all(format!("{tag} OK\r\n").as_bytes()).await;
                        }
                    }
                }
            });

            let ctx = Context::new();
            let receive = Receive::new("bh");
            let task = tokio::spawn(run_loop(
                config(port, "none"),
                ctx,
                receive.clone(),
                None,
                CredentialSource::Inline,
            ));
            tokio::time::timeout(Duration::from_secs(5), in_fetch.notified())
                .await
                .expect("进入黑洞 FETCH");
            let shutdown_at = tokio::time::Instant::now();
            receive.shutdown();
            tokio::time::timeout(Duration::from_secs(4), task)
                .await
                .expect("shutdown_rx 必须在 ~2-3s 内中止黑洞流")
                .unwrap();
            let elapsed = shutdown_at.elapsed();
            assert!(
                elapsed >= Duration::from_millis(1800) && elapsed <= Duration::from_secs(3),
                "应提供 ~2s 优雅窗口后中止，实际 {elapsed:?}"
            );
            server_task.abort();
        }
    }

    async fn mock_imap_session<F, Fut>(
        responder: F,
    ) -> (
        async_imap::Session<Conn>,
        Arc<IoActivity>,
        tokio::task::JoinHandle<()>,
    )
    where
        F: FnOnce(tokio::io::DuplexStream) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let (client_io, server_io) = tokio::io::duplex(65536);
        let server_task = tokio::spawn(responder(server_io));
        let activity = IoActivity::new();
        let conn: Conn = Box::new(ActivityIo {
            inner: Box::new(client_io),
            activity: Arc::clone(&activity),
        });
        let client = Client::new(conn);
        let session = client
            .login("u", "p")
            .await
            .map_err(|(e, _)| e)
            .expect("mock login succeeds");
        (session, activity, server_task)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconcile_folder_flags_emits_mailbox_changed_only_on_actual_mutations() {
        use crate::events::{MailboxChanged, MailboxChangedEvent};

        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        ctx.provide::<Store>(Arc::clone(&store));
        let folder_id = store
            .upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        for uid in ["1", "2"] {
            store
                .insert_message(&MailMessage {
                    account: "acc".into(),
                    folder: "INBOX".into(),
                    uid: uid.into(),
                    seen: false,
                    ..MailMessage::default()
                })
                .unwrap();
        }

        let events = Arc::new(Mutex::new(Vec::<MailboxChangedEvent>::new()));
        let events_clone = Arc::clone(&events);
        let _listener = ctx.on_emit::<MailboxChanged>(move |event| {
            events_clone.lock().unwrap().push(event);
        });

        let pass = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_pass = Arc::clone(&pass);
        let (mut session, activity, server_task) = mock_imap_session(move |stream| async move {
            let (r, mut w) = tokio::io::split(stream);
            let mut lines = tokio::io::BufReader::new(r).lines();
            w.write_all(b"* OK ready\r\n").await.unwrap();
            while let Ok(Some(line)) = lines.next_line().await {
                let parts: Vec<&str> = line.split_whitespace().collect();
                let (Some(tag), Some(cmd)) = (parts.first(), parts.get(1)) else {
                    continue;
                };
                match cmd.to_ascii_uppercase().as_str() {
                    "LOGIN" => {
                        w.write_all(format!("{tag} OK LOGIN\r\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    "UID" => {
                        let step = server_pass.fetch_add(1, Ordering::SeqCst);
                        match step {
                            // Pass 0: identical flags -> no-op.
                            0 => {
                                w.write_all(
                                    format!(
                                        "* 1 FETCH (UID 1 FLAGS ())\r\n\
                                         * 2 FETCH (UID 2 FLAGS ())\r\n\
                                         {tag} OK FETCH\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await
                                .unwrap();
                            }
                            // Pass 1: UID 1 becomes \Seen -> updated == 1.
                            1 => {
                                w.write_all(
                                    format!(
                                        "* 1 FETCH (UID 1 FLAGS (\\Seen))\r\n\
                                         * 2 FETCH (UID 2 FLAGS ())\r\n\
                                         {tag} OK FETCH\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await
                                .unwrap();
                            }
                            // Pass 2: identical flags again -> no-op.
                            2 => {
                                w.write_all(
                                    format!(
                                        "* 1 FETCH (UID 1 FLAGS (\\Seen))\r\n\
                                         * 2 FETCH (UID 2 FLAGS ())\r\n\
                                         {tag} OK FETCH\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await
                                .unwrap();
                            }
                            // Pass 3: UID 2 missing from server -> removed == 1.
                            3 => {
                                w.write_all(
                                    format!(
                                        "* 1 FETCH (UID 1 FLAGS (\\Seen))\r\n\
                                         {tag} OK FETCH\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await
                                .unwrap();
                            }
                            // Pass 4: QRESYNC CHANGEDSINCE VANISHED with no changes -> no-op.
                            4 => {
                                w.write_all(format!("{tag} OK FETCH\r\n").as_bytes())
                                    .await
                                    .unwrap();
                            }
                            // Pass 5: QRESYNC VANISHED 3 -> removed == 1.
                            5 => {
                                w.write_all(
                                    format!("* VANISHED 3\r\n{tag} OK FETCH\r\n").as_bytes(),
                                )
                                .await
                                .unwrap();
                            }
                            _ => {
                                w.write_all(format!("{tag} OK\r\n").as_bytes())
                                    .await
                                    .unwrap();
                            }
                        }
                    }
                    _ => {
                        w.write_all(format!("{tag} OK\r\n").as_bytes())
                            .await
                            .unwrap();
                    }
                }
            }
        })
        .await;

        let target = SyncTarget {
            name: "INBOX".into(),
            display_name: "INBOX".into(),
            role: Some(FolderRole::Inbox),
            folder_id: Some(folder_id),
            is_primary: true,
        };
        let receive = Receive::new("acc");
        let selected: Selected = Some(SelectedMailbox {
            name: "INBOX".into(),
            uid_validity: 1,
            highest_modseq: None,
            exists: 2,
            uid_next: Some(3),
        });
        let plain_caps = ServerCapabilities::default();

        // Pass 0: no-op full reconcile -> 0 events.
        reconcile_folder_flags(
            &mut session,
            &target,
            folder_id,
            "acc",
            &ctx,
            &selected,
            plain_caps,
            &activity,
            &receive,
        )
        .await
        .unwrap();
        assert!(events.lock().unwrap().is_empty());

        // Pass 1: flag mutated -> 1 folder event.
        reconcile_folder_flags(
            &mut session,
            &target,
            folder_id,
            "acc",
            &ctx,
            &selected,
            plain_caps,
            &activity,
            &receive,
        )
        .await
        .unwrap();
        {
            let recorded = events.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].scope, "folder");
            assert_eq!(recorded[0].account.as_deref(), Some("acc"));
            assert_eq!(recorded[0].folder.as_deref(), Some("INBOX"));
        }

        // Pass 2: identical repeat -> still 1 event.
        reconcile_folder_flags(
            &mut session,
            &target,
            folder_id,
            "acc",
            &ctx,
            &selected,
            plain_caps,
            &activity,
            &receive,
        )
        .await
        .unwrap();
        assert_eq!(events.lock().unwrap().len(), 1);

        // Pass 3: full reconcile removes UID 2 -> 2 events.
        reconcile_folder_flags(
            &mut session,
            &target,
            folder_id,
            "acc",
            &ctx,
            &selected,
            plain_caps,
            &activity,
            &receive,
        )
        .await
        .unwrap();
        {
            let recorded = events.lock().unwrap();
            assert_eq!(recorded.len(), 2);
            assert_eq!(recorded[1].scope, "folder");
            assert_eq!(recorded[1].account.as_deref(), Some("acc"));
            assert_eq!(recorded[1].folder.as_deref(), Some("INBOX"));
        }

        // Seed UID 3 for QRESYNC tests.
        store
            .insert_message(&MailMessage {
                account: "acc".into(),
                folder: "INBOX".into(),
                uid: "3".into(),
                seen: false,
                ..MailMessage::default()
            })
            .unwrap();
        store.set_folder_modseq(folder_id, Some(10)).unwrap();
        let qresync_caps = ServerCapabilities {
            condstore: true,
            qresync: true,
            ..ServerCapabilities::default()
        };
        let qresync_selected_11: Selected = Some(SelectedMailbox {
            name: "INBOX".into(),
            uid_validity: 1,
            highest_modseq: Some(11),
            exists: 2,
            uid_next: Some(4),
        });

        // Pass 4: QRESYNC no-op -> still 2 events.
        reconcile_folder_flags(
            &mut session,
            &target,
            folder_id,
            "acc",
            &ctx,
            &qresync_selected_11,
            qresync_caps,
            &activity,
            &receive,
        )
        .await
        .unwrap();
        assert_eq!(events.lock().unwrap().len(), 2);

        // Pass 5: QRESYNC VANISHED 3 -> 3 events.
        let qresync_selected_12: Selected = Some(SelectedMailbox {
            name: "INBOX".into(),
            uid_validity: 1,
            highest_modseq: Some(12),
            exists: 1,
            uid_next: Some(4),
        });
        reconcile_folder_flags(
            &mut session,
            &target,
            folder_id,
            "acc",
            &ctx,
            &qresync_selected_12,
            qresync_caps,
            &activity,
            &receive,
        )
        .await
        .unwrap();
        {
            let recorded = events.lock().unwrap();
            assert_eq!(recorded.len(), 3);
            assert_eq!(recorded[2].scope, "folder");
            assert_eq!(recorded[2].account.as_deref(), Some("acc"));
            assert_eq!(recorded[2].folder.as_deref(), Some("INBOX"));
        }

        drop(session);
        server_task.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconcile_condstore_expunged_emits_mailbox_changed_only_when_rows_removed() {
        use crate::events::{MailboxChanged, MailboxChangedEvent};

        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        ctx.provide::<Store>(Arc::clone(&store));
        let folder_id = store
            .upsert_folder("acc", "Archive", "Archive", Some(FolderRole::Archive))
            .unwrap();
        for uid in ["10", "20"] {
            store
                .insert_message(&MailMessage {
                    account: "acc".into(),
                    folder: "Archive".into(),
                    uid: uid.into(),
                    ..MailMessage::default()
                })
                .unwrap();
        }

        let events = Arc::new(Mutex::new(Vec::<MailboxChangedEvent>::new()));
        let events_clone = Arc::clone(&events);
        let _listener = ctx.on_emit::<MailboxChanged>(move |event| {
            events_clone.lock().unwrap().push(event);
        });

        let pass = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_pass = Arc::clone(&pass);
        let (mut session, activity, server_task) = mock_imap_session(move |stream| async move {
            let (r, mut w) = tokio::io::split(stream);
            let mut lines = tokio::io::BufReader::new(r).lines();
            w.write_all(b"* OK ready\r\n").await.unwrap();
            while let Ok(Some(line)) = lines.next_line().await {
                let parts: Vec<&str> = line.split_whitespace().collect();
                let (Some(tag), Some(cmd)) = (parts.first(), parts.get(1)) else {
                    continue;
                };
                match cmd.to_ascii_uppercase().as_str() {
                    "LOGIN" => {
                        w.write_all(format!("{tag} OK LOGIN\r\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    "UID" => {
                        let step = server_pass.fetch_add(1, Ordering::SeqCst);
                        if step == 0 {
                            // Both UIDs still present -> removed == 0.
                            w.write_all(
                                format!(
                                    "* 1 FETCH (UID 10)\r\n\
                                     * 2 FETCH (UID 20)\r\n\
                                     {tag} OK FETCH\r\n"
                                )
                                .as_bytes(),
                            )
                            .await
                            .unwrap();
                        } else {
                            // UID 20 expunged -> removed == 1.
                            w.write_all(
                                format!(
                                    "* 1 FETCH (UID 10)\r\n\
                                     {tag} OK FETCH\r\n"
                                )
                                .as_bytes(),
                            )
                            .await
                            .unwrap();
                        }
                    }
                    _ => {
                        w.write_all(format!("{tag} OK\r\n").as_bytes())
                            .await
                            .unwrap();
                    }
                }
            }
        })
        .await;

        let target = SyncTarget {
            name: "Archive".into(),
            display_name: "Archive".into(),
            role: Some(FolderRole::Archive),
            folder_id: Some(folder_id),
            is_primary: false,
        };
        let receive = Receive::new("acc");
        let protect_after = now_unix().saturating_sub(RECONCILE_SKIP_SECS);

        // Pass 0: removed == 0 -> emits nothing.
        let outcome = reconcile_condstore_expunged(
            &mut session,
            &target,
            folder_id,
            "acc",
            &ctx,
            protect_after,
            &activity,
            &receive,
        )
        .await
        .unwrap();
        assert_eq!(outcome.removed, 0);
        assert!(events.lock().unwrap().is_empty());

        // Pass 1: removed == 1 -> emits 1 folder event.
        let outcome = reconcile_condstore_expunged(
            &mut session,
            &target,
            folder_id,
            "acc",
            &ctx,
            protect_after,
            &activity,
            &receive,
        )
        .await
        .unwrap();
        assert_eq!(outcome.removed, 1);
        {
            let recorded = events.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].scope, "folder");
            assert_eq!(recorded[0].account.as_deref(), Some("acc"));
            assert_eq!(recorded[0].folder.as_deref(), Some("Archive"));
        }

        drop(session);
        server_task.abort();
    }

    #[test]
    fn flush_silent_batch_emits_mailbox_changed_only_when_rows_inserted() {
        use crate::events::{MailboxChanged, MailboxChangedEvent};

        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        ctx.provide::<Store>(Arc::clone(&store));

        let events = Arc::new(Mutex::new(Vec::<MailboxChangedEvent>::new()));
        let events_clone = Arc::clone(&events);
        let _listener = ctx.on_emit::<MailboxChanged>(move |event| {
            events_clone.lock().unwrap().push(event);
        });

        // 1. Empty batch -> 0 inserted, 0 events.
        let mut batch = Vec::new();
        assert_eq!(flush_silent_batch(&ctx, "acc", "Sent", false, &mut batch), 0);
        assert!(events.lock().unwrap().is_empty());

        // 2. Fresh messages -> inserted == 2, emits 1 folder event and clears batch.
        let mk = |uid: &str| MailMessage {
            account: "acc".into(),
            folder: "Sent".into(),
            uid: uid.into(),
            subject: format!("msg {uid}"),
            ..MailMessage::default()
        };
        batch.push(mk("101"));
        batch.push(mk("102"));
        assert_eq!(flush_silent_batch(&ctx, "acc", "Sent", false, &mut batch), 2);
        assert!(batch.is_empty());
        {
            let recorded = events.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].scope, "folder");
            assert_eq!(recorded[0].account.as_deref(), Some("acc"));
            assert_eq!(recorded[0].folder.as_deref(), Some("Sent"));
        }

        // 3. All duplicates -> inserted == 0, emits nothing and clears batch.
        batch.push(mk("101"));
        batch.push(mk("102"));
        assert_eq!(flush_silent_batch(&ctx, "acc", "Sent", false, &mut batch), 0);
        assert!(batch.is_empty());
        assert_eq!(events.lock().unwrap().len(), 1);
    }

    #[test]
    fn degraded_and_quarantined_parse_do_not_pollute_has_attachments_for_plain_messages() {
        let plain = b"From: alice@example.test\r\n\
To: bob@example.test\r\n\
Subject: Plain Quarantined\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
Just a plain message with no attachments.\r\n";
        let quarantined = parse_quarantined_message_at("acc", "1", plain, 1_700_000_000);
        assert!(
            !quarantined.has_attachments,
            "纯文本隔离报文不得因合成 message.eml 污染 has_attachments=true"
        );
        assert_eq!(quarantined.attachments.len(), 1);
        assert_eq!(quarantined.attachments[0].filename, "message.eml");

        let depth_degraded = parse_degraded_depth_exceeded_at("acc", "2", plain, 1_700_000_000);
        assert!(
            !depth_degraded.has_attachments,
            "纯文本深度降级报文不得污染 has_attachments=true"
        );
        assert_eq!(depth_degraded.attachments.len(), 1);
        assert_eq!(depth_degraded.attachments[0].filename, "message.eml");

        // 顶层显式 Content-Disposition: attachment 仍应识别为带附件。
        let top_att = b"From: alice@example.test\r\n\
To: bob@example.test\r\n\
Subject: Single Part Attachment\r\n\
Content-Type: application/pdf\r\n\
Content-Disposition: attachment; filename=\"invoice.pdf\"\r\n\
\r\n\
%PDF-1.7\r\n";
        let quarantined_att = parse_quarantined_message_at("acc", "3", top_att, 1_700_000_000);
        assert!(quarantined_att.has_attachments);
        let depth_att = parse_degraded_depth_exceeded_at("acc", "4", top_att, 1_700_000_000);
        assert!(depth_att.has_attachments);

        // 顶层 Content-Disposition: inline 不计入 has_attachments。
        let top_inline = b"From: alice@example.test\r\n\
To: bob@example.test\r\n\
Subject: Inline Only\r\n\
Content-Type: text/plain\r\n\
Content-Disposition: inline\r\n\
\r\n\
hello\r\n";
        assert!(!parse_quarantined_message_at("acc", "5", top_inline, 1_700_000_000).has_attachments);
    }

    #[test]
    fn unsubscribe_headers_wired_across_normal_selective_degraded_and_skipped_in_quarantined() {
        let raw = b"From: news@example.com\r\n\
To: user@example.test\r\n\
Subject: Weekly Digest\r\n\
List-Unsubscribe: <https://unsub.example.com/u/1>, <mailto:unsub@example.com?subject=Stop>\r\n\
List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
Hello newsletter\r\n";
        let expected = Some(mime::UnsubscribeMeta {
            https_url: "https://unsub.example.com/u/1".into(),
            mailto_uri: "mailto:unsub@example.com?subject=Stop".into(),
            one_click: true,
        });

        // 1. Normal path (`parse_message_at`)
        let normal = parse_message_at("acc", "1", raw, 1_700_000_000);
        assert_eq!(normal.unsubscribe, expected);

        // 2. Selective path (`assemble_selective_message`)
        let mut sections = HashMap::new();
        sections.insert(vec![1], b"Hello newsletter".to_vec());
        let plan = SelectiveFetchPlan {
            parts: vec![SelectivePartPlan {
                part_index: 0,
                section: vec![1],
                content_type: "text/plain".into(),
                charset: "utf-8".into(),
                transfer_encoding: "7bit".into(),
                role: SelectivePartRole::BodyText,
            }],
        };
        let selective =
            assemble_selective_message("acc", 2, 1_700_000_000, raw, &plan, &sections).unwrap();
        assert_eq!(selective.unsubscribe, expected);

        // 3. Degraded depth-exceeded path (`parse_degraded_depth_exceeded_at`)
        let degraded = parse_degraded_depth_exceeded_at("acc", "3", raw, 1_700_000_000);
        assert_eq!(degraded.unsubscribe, expected);

        // 4. Quarantined path (`parse_quarantined_message_at`) MUST stay `None`
        let quarantined = parse_quarantined_message_at("acc", "4", raw, 1_700_000_000);
        assert_eq!(quarantined.unsubscribe, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sync_folder_tracks_cold_start_rebuilt_this_sync_and_live_arrival_with_mute_backfill() {
        assert!(!compute_is_live_arrival(true, true, false));
        assert!(!compute_is_live_arrival(true, false, true));
        assert!(!compute_is_live_arrival(false, false, false));
        assert!(compute_is_live_arrival(true, false, false));

        #[derive(Clone)]
        struct MockMsg {
            uid: u32,
            raw: Vec<u8>,
        }
        struct MockMailbox {
            uid_validity: u32,
            messages: Vec<MockMsg>,
        }

        let mk_raw = |msg_id: &str, in_reply_to: &str, subject: &str| -> Vec<u8> {
            let mut s = format!(
                "From: sender@example.test\r\nTo: me@example.test\r\nSubject: {subject}\r\nMessage-ID: <{msg_id}>\r\n"
            );
            if !in_reply_to.is_empty() {
                s.push_str(&format!("In-Reply-To: <{in_reply_to}>\r\nReferences: <{in_reply_to}>\r\n"));
            }
            s.push_str("\r\nHello body\r\n");
            s.into_bytes()
        };

        // Start with 3 messages (<= 200 cold start limit!) in INBOX.
        let mailbox = Arc::new(Mutex::new(MockMailbox {
            uid_validity: 100,
            messages: vec![
                MockMsg { uid: 1, raw: mk_raw("m1@example.test", "", "cold-1") },
                MockMsg { uid: 2, raw: mk_raw("m2@example.test", "", "cold-2") },
                MockMsg { uid: 3, raw: mk_raw("m3@example.test", "", "cold-3") },
            ],
        }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_mailbox = Arc::clone(&mailbox);
        let server_task = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut r = tokio::io::BufReader::new(r);
            w.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n").await.unwrap();
            let mut line = String::new();
            loop {
                line.clear();
                if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim();
                let parts: Vec<&str> = trimmed.split_whitespace().collect();
                if parts.len() < 2 {
                    continue;
                }
                let tag = parts[0];
                let cmd = parts[1].to_ascii_uppercase();
                match cmd.as_str() {
                    "CAPABILITY" => {
                        w.write_all(format!("* CAPABILITY IMAP4rev1\r\n{tag} OK CAPABILITY\r\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    "LOGIN" => {
                        w.write_all(format!("{tag} OK LOGIN\r\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    "SELECT" => {
                        let (exists, uid_next, uv) = {
                            let mb = server_mailbox.lock().unwrap();
                            (
                                mb.messages.len(),
                                mb.messages.iter().map(|m| m.uid).max().unwrap_or(0) + 1,
                                mb.uid_validity,
                            )
                        };
                        w.write_all(
                            format!(
                                "* {exists} EXISTS\r\n\
                                 * OK [UIDVALIDITY {uv}] ok\r\n\
                                 * OK [UIDNEXT {uid_next}] ok\r\n\
                                 {tag} OK [READ-WRITE] SELECT\r\n"
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                    }
                    "UID" if parts.get(2).map(|s| s.to_ascii_uppercase()).as_deref() == Some("FETCH") => {
                        let range = parts.get(3).copied().unwrap_or("1:*");
                        let upper = trimmed.to_ascii_uppercase();
                        let want_body = upper.contains("BODY.PEEK[]");
                        let want_flags_only = upper.contains("FLAGS") && !want_body;
                        let msgs = {
                            let mb = server_mailbox.lock().unwrap();
                            mb.messages.clone()
                        };
                        let matching: Vec<(usize, &MockMsg)> = msgs
                            .iter()
                            .enumerate()
                            .filter(|(_, m)| {
                                if let Some((start_s, end_s)) = range.split_once(':') {
                                    let start: u32 = start_s.parse().unwrap_or(1);
                                    let end: u32 = if end_s == "*" {
                                        u32::MAX
                                    } else {
                                        end_s.parse().unwrap_or(u32::MAX)
                                    };
                                    m.uid >= start && m.uid <= end
                                } else {
                                    range
                                        .split(',')
                                        .filter_map(|s| s.parse::<u32>().ok())
                                        .any(|u| u == m.uid)
                                }
                            })
                            .collect();
                        for (idx, m) in matching {
                            let seq = idx + 1;
                            if want_body {
                                let header = format!(
                                    "* {seq} FETCH (UID {} FLAGS () BODY[] {{{}}}\r\n",
                                    m.uid,
                                    m.raw.len()
                                );
                                w.write_all(header.as_bytes()).await.unwrap();
                                w.write_all(&m.raw).await.unwrap();
                                w.write_all(b")\r\n").await.unwrap();
                            } else if want_flags_only {
                                w.write_all(
                                    format!("* {seq} FETCH (UID {} FLAGS ())\r\n", m.uid).as_bytes(),
                                )
                                .await
                                .unwrap();
                            } else {
                                w.write_all(
                                    format!(
                                        "* {seq} FETCH (UID {} RFC822.SIZE {})\r\n",
                                        m.uid,
                                        m.raw.len()
                                    )
                                    .as_bytes(),
                                )
                                .await
                                .unwrap();
                            }
                        }
                        w.write_all(format!("{tag} OK UID FETCH\r\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    "LOGOUT" => {
                        w.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes())
                            .await
                            .unwrap();
                        break;
                    }
                    _ => {
                        w.write_all(format!("{tag} OK\r\n").as_bytes()).await.unwrap();
                    }
                }
            }
        });

        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        let inbox_id = store
            .upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        ctx.provide::<Store>(Arc::clone(&store));
        let arrival_log = Arc::new(TestArrivalLog::default());
        ctx.provide::<TestArrivalLog>(Arc::clone(&arrival_log));

        let filtered_seen = Arc::new(Mutex::new(Vec::<(String, i64, bool)>::new()));
        let filtered_seen_c = Arc::clone(&filtered_seen);
        let _filtered_listener = ctx.on_emit::<MailFiltered>(move |msg| {
            filtered_seen_c
                .lock()
                .unwrap()
                .push((msg.uid, msg.thread_id, msg.thread_muted));
        });

        let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let activity = IoActivity::new();
        let io: Conn = Box::new(ActivityIo {
            inner: Box::new(stream),
            activity: Arc::clone(&activity),
        });
        let client = Client::new(io);
        let mut session = client.login("u", "p").await.map_err(|(e, _)| e).unwrap();
        let receive = Receive::new("acc");
        let target = SyncTarget {
            name: "INBOX".into(),
            display_name: "INBOX".into(),
            role: Some(FolderRole::Inbox),
            folder_id: Some(inbox_id),
            is_primary: true,
        };
        let mut sync_ctx = SyncSession {
            account: "acc",
            ctx: &ctx,
            receive: &receive,
            activity,
            capabilities: ServerCapabilities::default(),
            selected: None,
            folders: HashMap::new(),
            initial_sync_limit: DEFAULT_INITIAL_SYNC_LIMIT,
            secondary_sweep_done: false,
        };

        // 1. Cold start (<= 200 messages, 3 messages): MUST have `is_live_arrival == false`.
        sync_ctx.sync_folder(&mut session, &target).await.unwrap();
        let after_cold = arrival_log.snapshot();
        assert_eq!(after_cold.len(), 3);
        for rec in &after_cold {
            assert!(!rec.is_live_arrival, "cold start <= 200 msgs must NOT be live arrival: {rec:?}");
            assert!(rec.outcome.inserted);
            assert!(!rec.outcome.thread_muted);
        }

        // Mute thread of UID 1 (`m1@example.test`).
        assert!(store.mute_thread("acc", "INBOX", "1", 1000).unwrap().found);

        // 2. Incremental arrival (UID 4 replying to muted `m1@example.test`):
        //    MUST have `is_live_arrival == true`, `outcome.inserted == true`, `outcome.thread_muted == true`,
        //    and `MailFiltered` carries backfilled `thread_id > 0` and `thread_muted == true`!
        {
            let mut mb = mailbox.lock().unwrap();
            mb.messages.push(MockMsg {
                uid: 4,
                raw: mk_raw("m4@example.test", "m1@example.test", "live-muted-reply"),
            });
        }
        sync_ctx.sync_folder(&mut session, &target).await.unwrap();
        let after_inc = arrival_log.snapshot();
        assert_eq!(after_inc.len(), 4);
        let live_rec = &after_inc[3];
        assert_eq!(live_rec.uid, "4");
        assert!(live_rec.is_live_arrival, "incremental arrival must be live arrival");
        assert!(live_rec.outcome.inserted);
        assert!(live_rec.outcome.thread_muted);
        assert!(live_rec.outcome.thread_id > 0);
        let filtered_4 = filtered_seen
            .lock()
            .unwrap()
            .iter()
            .find(|(uid, _, _)| uid == "4")
            .cloned()
            .expect("UID 4 should emit MailFiltered");
        assert_eq!(filtered_4.1, live_rec.outcome.thread_id);
        assert!(filtered_4.2, "MailFiltered must backfill thread_muted = true");

        // 3. UIDVALIDITY flip (`100 -> 200`): triggers `rebuild_folder` -> `rebuilt_this_sync == true`
        //    so `is_live_arrival == false`, while muted thread reply STILL has `outcome.thread_muted == true`!
        {
            let mut mb = mailbox.lock().unwrap();
            mb.uid_validity = 200;
            mb.messages = vec![
                MockMsg {
                    uid: 10,
                    raw: mk_raw("m5@example.test", "m4@example.test", "after-uv-flip"),
                },
            ];
        }
        // Clear `selected` so `ensure_selected` issues a fresh SELECT seeing the new UIDVALIDITY.
        sync_ctx.selected = None;
        sync_ctx.sync_folder(&mut session, &target).await.unwrap();
        let after_rebuild = arrival_log.snapshot();
        assert_eq!(after_rebuild.len(), 5);
        let rebuild_rec = &after_rebuild[4];
        assert_eq!(rebuild_rec.uid, "10");
        assert!(
            !rebuild_rec.is_live_arrival,
            "UIDVALIDITY rebuild sync must keep is_live_arrival == false"
        );
        assert!(rebuild_rec.outcome.inserted);
        assert!(
            rebuild_rec.outcome.thread_muted,
            "muted_thread_refs must survive rebuild_folder and catch new reply"
        );

        // 4. Subsequent incremental arrival after rebuild completes: `is_live_arrival == true`!
        {
            let mut mb = mailbox.lock().unwrap();
            mb.messages.push(MockMsg {
                uid: 11,
                raw: mk_raw("m6@example.test", "", "live-after-rebuild"),
            });
        }
        sync_ctx.sync_folder(&mut session, &target).await.unwrap();
        let after_post = arrival_log.snapshot();
        assert_eq!(after_post.len(), 6);
        let post_rec = &after_post[5];
        assert_eq!(post_rec.uid, "11");
        assert!(post_rec.is_live_arrival, "post-rebuild incremental arrival must be live");
        assert!(post_rec.outcome.inserted);
        assert!(!post_rec.outcome.thread_muted);

        let _ = session.logout().await;
        server_task.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_drain_tracks_initial_vs_incremental_live_arrival() {
        let (ctx, endpoint, mut frames) = provider_context();
        let arrival_log = Arc::new(TestArrivalLog::default());
        ctx.provide::<TestArrivalLog>(Arc::clone(&arrival_log));

        let responder = tokio::spawn(async move {
            // 1st drain: initial_since == 0 -> returns UID 10
            let frame1 = frames.recv().await.unwrap();
            let v1: serde_json::Value = serde_json::from_str(&frame1).unwrap();
            let id1 = v1["id"].to_string();
            assert_eq!(v1["params"]["since_uid"], "0");
            assert!(endpoint.calls().route(
                id1.trim_matches('"'),
                crate::provider::ProviderReply::Ok(serde_json::json!({
                    "messages": [{
                        "uid": "10",
                        "sender": "s@example.test",
                        "subject": "initial",
                        "body": "hello",
                        "received_at": 1_700_000_000u64,
                        "message_id": "<p10@example.test>"
                    }]
                })),
            ));

            // 2nd drain: initial_since == 10 -> returns UID 11
            let frame2 = frames.recv().await.unwrap();
            let v2: serde_json::Value = serde_json::from_str(&frame2).unwrap();
            let id2 = v2["id"].to_string();
            assert_eq!(v2["params"]["since_uid"], "10");
            assert!(endpoint.calls().route(
                id2.trim_matches('"'),
                crate::provider::ProviderReply::Ok(serde_json::json!({
                    "messages": [{
                        "uid": "11",
                        "sender": "s@example.test",
                        "subject": "incremental",
                        "body": "world",
                        "received_at": 1_700_000_010u64,
                        "message_id": "<p11@example.test>"
                    }]
                })),
            ));
        });

        let receive = Receive::new("acc");
        let n1 = provider_drain(&provider_spec(), &ctx, &receive)
            .await
            .unwrap();
        assert_eq!(n1, 1);

        let n2 = provider_drain(&provider_spec(), &ctx, &receive)
            .await
            .unwrap();
        assert_eq!(n2, 1);

        responder.await.unwrap();
        let records = arrival_log.snapshot();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].uid, "10");
        assert!(
            !records[0].is_live_arrival,
            "initial provider drain (since=0) must keep is_live_arrival == false"
        );
        assert!(records[0].outcome.inserted);
        assert_eq!(records[1].uid, "11");
        assert!(
            records[1].is_live_arrival,
            "incremental provider drain (since>0) must set is_live_arrival == true"
        );
        assert!(records[1].outcome.inserted);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn declutter_fake_imap_cold_start_over_200_rebuild_live_mute_rules_and_secondary_sync() {
        use crate::events::{MailboxChanged, MailboxChangedEvent};
        use crate::inbox_rules::{InboxRule, InboxRulesService, RuleAction, RuleMatchKind};
        use crate::notify::Notifier;
        use crate::otp::{OtpConfig, OtpPlugin};
        use crate::rules::{RulesConfig, RulesPlugin};

        #[derive(Clone)]
        struct MockMsg {
            uid: u32,
            raw: Vec<u8>,
            fake_size: Option<usize>,
        }
        struct MockState {
            selected_folder: String,
            inbox_uv: u32,
            inbox: Vec<MockMsg>,
            archive: Vec<MockMsg>,
        }

        let mk_raw = |from: &str, msg_id: &str, in_reply_to: &str, subject: &str, body: &str| -> Vec<u8> {
            let mut s = format!(
                "From: {from}\r\nTo: me@example.test\r\nSubject: {subject}\r\nMessage-ID: <{msg_id}>\r\n"
            );
            if !in_reply_to.is_empty() {
                s.push_str(&format!(
                    "In-Reply-To: <{in_reply_to}>\r\nReferences: <{in_reply_to}>\r\n"
                ));
            }
            s.push_str("\r\n");
            s.push_str(body);
            s.push_str("\r\n");
            s.into_bytes()
        };

        // 1) 冷启动 > 200 封（205 封，触发 initial_sync_limit = 200 截断路径）。
        let mut initial_inbox = Vec::with_capacity(205);
        for u in 1..=205u32 {
            initial_inbox.push(MockMsg {
                uid: u,
                raw: mk_raw(
                    "news@promo.test",
                    &format!("cold{u}@promo.test"),
                    "",
                    &format!("Cold Promo #{u}"),
                    "Cold start body",
                ),
                fake_size: None,
            });
        }
        let state = Arc::new(Mutex::new(MockState {
            selected_folder: "INBOX".into(),
            inbox_uv: 100,
            inbox: initial_inbox,
            archive: Vec::new(),
        }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv_state = Arc::clone(&state);
        let server_task = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut r = tokio::io::BufReader::new(r);
            w.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n").await.unwrap();
            let mut line = String::new();
            loop {
                line.clear();
                if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim();
                let parts: Vec<&str> = trimmed.split_whitespace().collect();
                if parts.len() < 2 {
                    continue;
                }
                let tag = parts[0];
                let cmd = parts[1].to_ascii_uppercase();
                match cmd.as_str() {
                    "CAPABILITY" => {
                        w.write_all(format!("* CAPABILITY IMAP4rev1\r\n{tag} OK CAPABILITY\r\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    "LOGIN" => {
                        w.write_all(format!("{tag} OK LOGIN\r\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    "SELECT" => {
                        let folder = parts
                            .get(2)
                            .copied()
                            .unwrap_or("INBOX")
                            .trim_matches('"')
                            .to_string();
                        let (exists, uid_next, uv) = {
                            let mut st = srv_state.lock().unwrap();
                            st.selected_folder = folder.clone();
                            let (msgs, uv) = if folder == "Archive" {
                                (&st.archive, 500)
                            } else {
                                (&st.inbox, st.inbox_uv)
                            };
                            (
                                msgs.len(),
                                msgs.iter().map(|m| m.uid).max().unwrap_or(0) + 1,
                                uv,
                            )
                        };
                        w.write_all(
                            format!(
                                "* {exists} EXISTS\r\n\
                                 * OK [UIDVALIDITY {uv}] ok\r\n\
                                 * OK [UIDNEXT {uid_next}] ok\r\n\
                                 {tag} OK [READ-WRITE] SELECT\r\n"
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                    }
                    "UID" if parts.get(2).map(|s| s.to_ascii_uppercase()).as_deref() == Some("SEARCH") => {
                        let seq_spec = parts.get(3).copied().unwrap_or("1:*");
                        let start_seq: usize = seq_spec
                            .split_once(':')
                            .and_then(|(s, _)| s.parse().ok())
                            .unwrap_or(1);
                        let uids: Vec<String> = {
                            let st = srv_state.lock().unwrap();
                            let msgs = if st.selected_folder == "Archive" {
                                &st.archive
                            } else {
                                &st.inbox
                            };
                            msgs.iter()
                                .enumerate()
                                .filter(|(idx, _)| idx + 1 >= start_seq)
                                .map(|(_, m)| m.uid.to_string())
                                .collect()
                        };
                        w.write_all(
                            format!("* SEARCH {}\r\n{tag} OK UID SEARCH\r\n", uids.join(" "))
                                .as_bytes(),
                        )
                        .await
                        .unwrap();
                    }
                    "UID" if parts.get(2).map(|s| s.to_ascii_uppercase()).as_deref() == Some("FETCH") => {
                        let range = parts.get(3).copied().unwrap_or("1:*");
                        let upper = trimmed.to_ascii_uppercase();
                        let msgs = {
                            let st = srv_state.lock().unwrap();
                            if st.selected_folder == "Archive" {
                                st.archive.clone()
                            } else {
                                st.inbox.clone()
                            }
                        };
                        let matching: Vec<(usize, &MockMsg)> = msgs
                            .iter()
                            .enumerate()
                            .filter(|(_, m)| {
                                if let Some((start_s, end_s)) = range.split_once(':') {
                                    let start: u32 = start_s.parse().unwrap_or(1);
                                    let end: u32 = if end_s == "*" {
                                        u32::MAX
                                    } else {
                                        end_s.parse().unwrap_or(u32::MAX)
                                    };
                                    m.uid >= start && m.uid <= end
                                } else {
                                    range
                                        .split(',')
                                        .filter_map(|s| s.parse::<u32>().ok())
                                        .any(|u| u == m.uid)
                                }
                            })
                            .collect();
                        for (idx, m) in matching {
                            let seq = idx + 1;
                            if upper.contains("BODYSTRUCTURE") {
                                // 模拟单个大文本 part（供 oversized 选择性抓取路径直接走通）。
                                w.write_all(
                                    format!(
                                        "* {seq} FETCH (UID {} FLAGS () BODYSTRUCTURE (\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" 64 2))\r\n",
                                        m.uid
                                    )
                                    .as_bytes(),
                                )
                                .await
                                .unwrap();
                            } else if upper.contains("BODY.PEEK[HEADER]") {
                                let sep = m
                                    .raw
                                    .windows(4)
                                    .position(|w| w == b"\r\n\r\n")
                                    .map(|p| p + 4)
                                    .unwrap_or(m.raw.len());
                                let hdr = &m.raw[..sep];
                                w.write_all(
                                    format!(
                                        "* {seq} FETCH (UID {} BODY[HEADER] {{{}}}\r\n",
                                        m.uid,
                                        hdr.len()
                                    )
                                    .as_bytes(),
                                )
                                .await
                                .unwrap();
                                w.write_all(hdr).await.unwrap();
                                w.write_all(b")\r\n").await.unwrap();
                            } else if upper.contains("BODY.PEEK[1]") {
                                let sep = m
                                    .raw
                                    .windows(4)
                                    .position(|w| w == b"\r\n\r\n")
                                    .map(|p| p + 4)
                                    .unwrap_or(m.raw.len());
                                let body = &m.raw[sep..];
                                w.write_all(
                                    format!(
                                        "* {seq} FETCH (UID {} BODY[1] {{{}}}\r\n",
                                        m.uid,
                                        body.len()
                                    )
                                    .as_bytes(),
                                )
                                .await
                                .unwrap();
                                w.write_all(body).await.unwrap();
                                w.write_all(b")\r\n").await.unwrap();
                            } else if upper.contains("BODY.PEEK[]") {
                                w.write_all(
                                    format!(
                                        "* {seq} FETCH (UID {} FLAGS () BODY[] {{{}}}\r\n",
                                        m.uid,
                                        m.raw.len()
                                    )
                                    .as_bytes(),
                                )
                                .await
                                .unwrap();
                                w.write_all(&m.raw).await.unwrap();
                                w.write_all(b")\r\n").await.unwrap();
                            } else if upper.contains("FLAGS") {
                                w.write_all(
                                    format!("* {seq} FETCH (UID {} FLAGS ())\r\n", m.uid).as_bytes(),
                                )
                                .await
                                .unwrap();
                            } else {
                                let sz = m.fake_size.unwrap_or(m.raw.len());
                                w.write_all(
                                    format!(
                                        "* {seq} FETCH (UID {} RFC822.SIZE {sz})\r\n",
                                        m.uid
                                    )
                                    .as_bytes(),
                                )
                                .await
                                .unwrap();
                            }
                        }
                        w.write_all(format!("{tag} OK UID FETCH\r\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    _ => {
                        w.write_all(format!("{tag} OK\r\n").as_bytes()).await.unwrap();
                    }
                }
            }
        });

        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        let inbox_id = store
            .upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        let archive_id = store
            .upsert_folder("acc", "Archive", "Archive", Some(FolderRole::Archive))
            .unwrap();
        ctx.provide::<Store>(Arc::clone(&store));

        // 挂载通知栈（RulesPlugin + OtpPlugin + Notifier）与扁平规则（自动归档 promo.test）。
        let notifier = Arc::new(Notifier::new("dev-log").unwrap());
        ctx.provide::<Notifier>(Arc::clone(&notifier));
        ctx.provide::<RulesConfig>(Arc::new(RulesConfig {
            show_sensitive: true,
            notify_new_mail: true,
            ..RulesConfig::default()
        }));
        RulesPlugin::new(&RulesConfig::default()).apply(&ctx).unwrap();
        ctx.provide::<OtpConfig>(Arc::new(OtpConfig::default()));
        OtpPlugin.apply(&ctx).unwrap();

        let rules = Arc::new(InboxRulesService::ephemeral());
        rules
            .set_rules(
                vec![InboxRule {
                    id: "arch_promo".into(),
                    enabled: true,
                    account: None,
                    match_kind: RuleMatchKind::Domain,
                    pattern: "promo.test".into(),
                    action: RuleAction::Archive,
                }],
                None,
            )
            .unwrap();
        ctx.provide::<InboxRulesService>(Arc::clone(&rules));

        let filtered_uids = Arc::new(Mutex::new(Vec::<String>::new()));
        let filtered_uids_c = Arc::clone(&filtered_uids);
        let _f = ctx.on_emit::<MailFiltered>(move |m| filtered_uids_c.lock().unwrap().push(m.uid));

        let changed_events = Arc::new(Mutex::new(Vec::<MailboxChangedEvent>::new()));
        let changed_events_c = Arc::clone(&changed_events);
        let _c = ctx.on_emit::<MailboxChanged>(move |e| changed_events_c.lock().unwrap().push(e));

        let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let activity = IoActivity::new();
        let io: Conn = Box::new(ActivityIo {
            inner: Box::new(stream),
            activity: Arc::clone(&activity),
        });
        let client = Client::new(io);
        let mut session = client.login("u", "p").await.map_err(|(e, _)| e).unwrap();
        let receive = Receive::new("acc");
        let inbox_target = SyncTarget {
            name: "INBOX".into(),
            display_name: "INBOX".into(),
            role: Some(FolderRole::Inbox),
            folder_id: Some(inbox_id),
            is_primary: true,
        };
        let archive_target = SyncTarget {
            name: "Archive".into(),
            display_name: "Archive".into(),
            role: Some(FolderRole::Archive),
            folder_id: Some(archive_id),
            is_primary: false,
        };
        let mut sync_ctx = SyncSession {
            account: "acc",
            ctx: &ctx,
            receive: &receive,
            activity,
            capabilities: ServerCapabilities::default(),
            selected: None,
            folders: HashMap::new(),
            initial_sync_limit: 200,
            secondary_sweep_done: false,
        };

        // 阶段 1：冷启动 > 200 封（205 封），即使全部命中 promo.test 规则，绝不能触发自动归档！
        sync_ctx.sync_folder(&mut session, &inbox_target).await.unwrap();
        assert!(
            store.list_pending_ops(Some("acc"), false, 100).unwrap().is_empty(),
            "冷启动 >200 封绝不能触发扁平规则"
        );
        // 同时验证冷启动 <= 200 封（3 封）且命中同一规则时同样绝不触发！
        {
            let small_inbox_id = store
                .upsert_folder("acc_small", "INBOX", "INBOX", Some(FolderRole::Inbox))
                .unwrap();
            store
                .upsert_folder("acc_small", "Archive", "Archive", Some(FolderRole::Archive))
                .unwrap();
            let prev_inbox = {
                let mut st = state.lock().unwrap();
                let saved = st.inbox.clone();
                st.inbox = saved[..3].to_vec();
                saved
            };
            let small_receive = Receive::new("acc_small");
            let mut small_sync = SyncSession {
                account: "acc_small",
                ctx: &ctx,
                receive: &small_receive,
                activity: IoActivity::new(),
                capabilities: ServerCapabilities::default(),
                selected: None,
                folders: HashMap::new(),
                initial_sync_limit: 200,
                secondary_sweep_done: false,
            };
            let small_target = SyncTarget {
                name: "INBOX".into(),
                display_name: "INBOX".into(),
                role: Some(FolderRole::Inbox),
                folder_id: Some(small_inbox_id),
                is_primary: true,
            };
            small_sync.sync_folder(&mut session, &small_target).await.unwrap();
            assert!(
                store.list_pending_ops(Some("acc_small"), false, 100).unwrap().is_empty(),
                "冷启动 <=200 封绝不能触发扁平规则"
            );
            state.lock().unwrap().inbox = prev_inbox;
            sync_ctx.selected = None;
        }
        notifier.clear();
        filtered_uids.lock().unwrap().clear();
        changed_events.lock().unwrap().clear();

        // 静音 UID 205 所在线程。
        assert!(store.mute_thread("acc", "INBOX", "205", 1000).unwrap().found);

        // 阶段 2：实时增量到达（静音线程新回复 + 含验证码）：
        // 必须自动归档（pending_ops）、显式发 MailboxChanged(scope=account)、跳过 MailFiltered、静默 OTP 与普适通知！
        let muted_reply_raw = mk_raw(
            "human@other.test",
            "reply206@other.test",
            "cold205@promo.test",
            "Re: Cold Promo #205",
            "Your verification code is 123456",
        );
        {
            let mut st = state.lock().unwrap();
            st.inbox.push(MockMsg {
                uid: 206,
                raw: muted_reply_raw.clone(),
                fake_size: None,
            });
        }
        sync_ctx.sync_folder(&mut session, &inbox_target).await.unwrap();
        let ops_after_mute = store.list_pending_ops(Some("acc"), false, 100).unwrap();
        assert_eq!(ops_after_mute.len(), 1);
        assert_eq!(ops_after_mute[0].kind, OpKind::Move);
        assert_eq!(ops_after_mute[0].uid, "206");
        assert!(ops_after_mute[0].payload.contains("Archive"));
        assert!(
            !filtered_uids.lock().unwrap().iter().any(|u| u == "206"),
            "auto_moved 邮件必须跳过 MailFiltered"
        );
        assert!(
            changed_events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.scope == "account" && e.account.as_deref() == Some("acc")),
            "auto_moved 必须显式广播 MailboxChanged(scope=account)"
        );
        assert!(
            notifier.sent().is_empty(),
            "静音线程回复必须同时抑制 mail_notify 与 OtpPlugin"
        );

        // 阶段 3：次级文件夹（Archive）同步同一封邮件，绝不触发任何循环或新 pending_ops！
        {
            let mut st = state.lock().unwrap();
            st.archive.push(MockMsg {
                uid: 901,
                raw: muted_reply_raw,
                fake_size: None,
            });
        }
        sync_ctx.sync_folder(&mut session, &archive_target).await.unwrap();
        assert_eq!(
            store.list_pending_ops(Some("acc"), false, 100).unwrap().len(),
            1,
            "次级 Archive 同步绝不能再次触发归档/规则循环"
        );

        // 阶段 4：大邮件（oversized BODYSTRUCTURE 路径，fake_size > 512 KiB）实时到达命中 Archive 规则！
        changed_events.lock().unwrap().clear();
        filtered_uids.lock().unwrap().clear();
        {
            let mut st = state.lock().unwrap();
            st.inbox.push(MockMsg {
                uid: 207,
                raw: mk_raw(
                    "big@promo.test",
                    "big207@promo.test",
                    "",
                    "Big Newsletter",
                    "Your verification code is 998877",
                ),
                fake_size: Some(600 * 1024),
            });
        }
        sync_ctx.sync_folder(&mut session, &inbox_target).await.unwrap();
        let ops_after_oversized = store.list_pending_ops(Some("acc"), false, 100).unwrap();
        assert_eq!(
            ops_after_oversized.len(),
            2,
            "oversized BODYSTRUCTURE 路径也必须执行 declutter 自动归档"
        );
        assert!(
            ops_after_oversized.iter().any(|op| op.uid == "207" && op.kind == OpKind::Move),
            "UID 207 应已入队自动归档: {ops_after_oversized:?}"
        );
        assert!(!filtered_uids.lock().unwrap().iter().any(|u| u == "207"));
        assert!(notifier.sent().is_empty());

        // 阶段 5：UIDVALIDITY 翻转重建（rebuilt_this_sync = true），命中规则与静音线程都绝不触发！
        {
            let mut st = state.lock().unwrap();
            st.inbox_uv = 200;
            st.inbox = vec![MockMsg {
                uid: 10,
                raw: mk_raw(
                    "news@promo.test",
                    "rebuild10@promo.test",
                    "reply206@other.test",
                    "Rebuild Promo",
                    "Rebuilt after UV flip",
                ),
                fake_size: None,
            }];
        }
        sync_ctx.selected = None;
        sync_ctx.sync_folder(&mut session, &inbox_target).await.unwrap();
        assert_eq!(
            store.list_pending_ops(Some("acc"), false, 100).unwrap().len(),
            2,
            "UIDVALIDITY 重建绝不能触发静音归档或扁平规则"
        );

        let _ = session.logout().await;
        server_task.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn declutter_provider_drain_applies_rules_only_on_live_arrival() {
        use crate::events::{MailboxChanged, MailboxChangedEvent};
        use crate::inbox_rules::{InboxRule, InboxRulesService, RuleAction, RuleMatchKind};

        let (ctx, endpoint, mut frames) = provider_context();
        let store = ctx.get::<Store>().unwrap();
        store
            .upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        store
            .upsert_folder("acc", "Archive", "Archive", Some(FolderRole::Archive))
            .unwrap();

        let rules = Arc::new(InboxRulesService::ephemeral());
        rules
            .set_rules(
                vec![InboxRule {
                    id: "p_arch".into(),
                    enabled: true,
                    account: Some("acc".into()),
                    match_kind: RuleMatchKind::Domain,
                    pattern: "news.test".into(),
                    action: RuleAction::Archive,
                }],
                None,
            )
            .unwrap();
        ctx.provide::<InboxRulesService>(rules);

        let filtered = Arc::new(Mutex::new(Vec::<String>::new()));
        let filtered_c = Arc::clone(&filtered);
        let _f = ctx.on_emit::<MailFiltered>(move |m| filtered_c.lock().unwrap().push(m.uid));

        let changed = Arc::new(Mutex::new(Vec::<MailboxChangedEvent>::new()));
        let changed_c = Arc::clone(&changed);
        let _c = ctx.on_emit::<MailboxChanged>(move |e| changed_c.lock().unwrap().push(e));

        let responder = tokio::spawn(async move {
            // 首次排空（since=0，冷启动）：命中规则也不得自动归档。
            let f1 = frames.recv().await.unwrap();
            let v1: serde_json::Value = serde_json::from_str(&f1).unwrap();
            let id1 = v1["id"].to_string();
            assert!(endpoint.calls().route(
                id1.trim_matches('"'),
                crate::provider::ProviderReply::Ok(serde_json::json!({
                    "messages": [{
                        "uid": "10",
                        "sender": "bot@news.test",
                        "subject": "Initial",
                        "body": "hello",
                        "received_at": 1_700_000_000u64,
                        "message_id": "<p10@news.test>"
                    }]
                })),
            ));

            // 增量排空（since=10，实时到达）：命中规则 -> 自动归档、发 MailboxChanged、跳过 MailFiltered。
            let f2 = frames.recv().await.unwrap();
            let v2: serde_json::Value = serde_json::from_str(&f2).unwrap();
            let id2 = v2["id"].to_string();
            assert!(endpoint.calls().route(
                id2.trim_matches('"'),
                crate::provider::ProviderReply::Ok(serde_json::json!({
                    "messages": [{
                        "uid": "11",
                        "sender": "bot@news.test",
                        "subject": "Live",
                        "body": "world",
                        "received_at": 1_700_000_010u64,
                        "message_id": "<p11@news.test>"
                    }]
                })),
            ));
        });

        let receive = Receive::new("acc");
        assert_eq!(provider_drain(&provider_spec(), &ctx, &receive).await.unwrap(), 1);
        assert!(store.list_pending_ops(Some("acc"), false, 100).unwrap().is_empty());
        assert_eq!(filtered.lock().unwrap().as_slice(), &["10"]);

        assert_eq!(provider_drain(&provider_spec(), &ctx, &receive).await.unwrap(), 1);
        responder.await.unwrap();

        let ops = store.list_pending_ops(Some("acc"), false, 100).unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].kind, OpKind::Move);
        assert_eq!(ops[0].uid, "11");
        assert_eq!(filtered.lock().unwrap().as_slice(), &["10"]);
        assert!(changed
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.scope == "account" && e.account.as_deref() == Some("acc")));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn phase1b_primary_live_arrival_inserts_once_and_failed_commit_never_emits() {
        use crate::store::{StoreConfig, StorePlugin};

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("primary-single-insert.sqlite3");
        let ctx = Context::new();
        ctx.provide::<StoreConfig>(Arc::new(StoreConfig {
            db_path: db_path.to_string_lossy().into_owned(),
        }));
        StorePlugin.apply(&ctx).unwrap();
        let store = ctx.get::<Store>().unwrap();

        let emitted = Arc::new(Mutex::new(Vec::<(String, i64)>::new()));
        let emitted_cb = Arc::clone(&emitted);
        let _listener = ctx.on_emit::<MailFiltered>(move |msg| {
            emitted_cb.lock().unwrap().push((msg.uid, msg.thread_id));
        });

        let receive = Receive::new("acc");
        let msg = MailMessage {
            account: "acc".into(),
            folder: "INBOX".into(),
            uid: "77".into(),
            sender: "alice@example.test".into(),
            subject: "Live primary".into(),
            body: "hello".into(),
            message_id: "<m77@example.test>".into(),
            ..Default::default()
        };
        assert!(
            commit_and_emit_primary_async(
                &ctx,
                "acc",
                msg,
                true,
                &receive,
                "主文件夹落库失败",
            )
            .await
        );
        assert_eq!(
            store.insert_message_call_count(),
            1,
            "live primary commit must NOT double-insert via StorePlugin::on_emit::<MailFiltered>"
        );
        let seen = emitted.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "77");
        assert!(seen[0].1 > 0, "MailFiltered must carry committed thread_id");

        // 模拟落库失败（触发 SQLite BEFORE INSERT 拒绝）：必须返回 false 且绝不发出 MailFiltered。
        {
            let raw = rusqlite::Connection::open(&db_path).unwrap();
            raw.execute_batch(
                "CREATE TRIGGER fail_uid_78 BEFORE INSERT ON messages
                 WHEN NEW.uid = '78'
                 BEGIN
                   SELECT RAISE(ABORT, 'simulated commit failure');
                 END;",
            )
            .unwrap();
        }
        let failing = MailMessage {
            account: "acc".into(),
            folder: "INBOX".into(),
            uid: "78".into(),
            subject: "should fail".into(),
            ..Default::default()
        };
        assert!(
            !commit_and_emit_primary_async(
                &ctx,
                "acc",
                failing,
                true,
                &receive,
                "主文件夹落库失败",
            )
            .await
        );
        assert_eq!(
            emitted.lock().unwrap().len(),
            1,
            "failed primary commit must NEVER emit MailFiltered"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn phase1b_sync_batch_and_mime_offload_keeps_ui_read_rpc_responsive_and_drains_cleanly() {
        use crate::api::{dispatch, JsonRpcRequest};
        use crate::store::{StoreConfig, StorePlugin};
        use tokio::io::AsyncBufReadExt;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("sync-stress.sqlite3");
        let ctx = Context::new();
        ctx.provide::<StoreConfig>(Arc::new(StoreConfig {
            db_path: db_path.to_string_lossy().into_owned(),
        }));
        StorePlugin.apply(&ctx).unwrap();
        let store = ctx.get::<Store>().unwrap();

        // 预置 20 封收件箱邮件供 UI 并发查询。
        let inbox_id = store
            .upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        let seed: Vec<MailMessage> = (1..=20u32)
            .map(|uid| MailMessage {
                account: "acc".into(),
                folder: "INBOX".into(),
                uid: uid.to_string(),
                sender: format!("seed{uid}@example.test"),
                subject: format!("Seeded {uid}"),
                body: format!("Seeded body {uid}"),
                received_at: 1_700_000_000 + uid as u64,
                sort_at: 1_700_000_000 + uid as u64,
                ..Default::default()
            })
            .collect();
        store.insert_messages_batch(&seed).unwrap();
        store
            .advance_folder_cursor(inbox_id, 1, Some(20), 1_700_000_020)
            .unwrap();

        // 构造 50 封带嵌套 multipart HTML/Text 正文的原始报文模拟重同步批次。
        let batch_raw: Arc<Vec<Vec<u8>>> = Arc::new(
            (1..=50u32)
                .map(|uid| {
                    let html_chunk = "<p>Quarterly report row data with styling.</p>".repeat(60);
                    format!(
                        "From: Sender {uid} <s{uid}@example.test>\r\n\
                         To: bob@example.test\r\n\
                         Subject: Batch sync {uid}\r\n\
                         Date: Fri, 01 May 2026 10:00:00 +0000\r\n\
                         Message-ID: <batch-{uid}@example.test>\r\n\
                         MIME-Version: 1.0\r\n\
                         Content-Type: multipart/alternative; boundary=\"b{uid}\"\r\n\
                         \r\n\
                         --b{uid}\r\n\
                         Content-Type: text/plain; charset=utf-8\r\n\
                         \r\n\
                         Plain body for message {uid}\r\n\
                         --b{uid}\r\n\
                         Content-Type: text/html; charset=utf-8\r\n\
                         \r\n\
                         <html><body>{html_chunk}</body></html>\r\n\
                         --b{uid}--\r\n"
                    )
                    .into_bytes()
                })
                .collect(),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payloads = Arc::clone(&batch_raw);
        let imap_server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let (r, mut w) = tokio::io::split(stream);
            let mut lines = tokio::io::BufReader::new(r).lines();
            let _ = w.write_all(b"* OK ready\r\n").await;
            let mut selected = String::new();
            while let Ok(Some(line)) = lines.next_line().await {
                let parts: Vec<&str> = line.split_whitespace().collect();
                let (Some(tag), Some(cmd)) = (parts.first(), parts.get(1)) else {
                    continue;
                };
                match cmd.to_ascii_uppercase().as_str() {
                    "LOGIN" => {
                        let _ = w.write_all(format!("{tag} OK LOGIN\r\n").as_bytes()).await;
                    }
                    "CAPABILITY" => {
                        let _ = w
                            .write_all(format!("* CAPABILITY IMAP4rev1 IDLE\r\n{tag} OK\r\n").as_bytes())
                            .await;
                    }
                    "LIST" => {
                        let _ = w
                            .write_all(
                                format!(
                                    "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n\
                                     * LIST (\\HasNoChildren \\Archive) \"/\" \"Archive\"\r\n\
                                     {tag} OK LIST\r\n"
                                )
                                .as_bytes(),
                            )
                            .await;
                    }
                    "SELECT" => {
                        let mbox = parts
                            .get(2)
                            .copied()
                            .unwrap_or("INBOX")
                            .trim_matches('"')
                            .to_string();
                        selected = mbox.clone();
                        let (exists, uidnext) = if mbox == "Archive" { (50, 51) } else { (20, 21) };
                        let _ = w
                            .write_all(
                                format!(
                                    "* {exists} EXISTS\r\n\
                                     * OK [UIDVALIDITY 1]\r\n\
                                     * OK [UIDNEXT {uidnext}]\r\n\
                                     {tag} OK SELECT\r\n"
                                )
                                .as_bytes(),
                            )
                            .await;
                    }
                    "UID" => {
                        let upper = line.to_ascii_uppercase();
                        if selected == "Archive" && upper.contains("BODY.PEEK[]") {
                            for (idx, raw) in payloads.iter().enumerate() {
                                let uid = idx + 1;
                                let header = format!(
                                    "* {uid} FETCH (UID {uid} FLAGS (\\Seen) BODY[] {{{}}}\r\n",
                                    raw.len()
                                );
                                if w.write_all(header.as_bytes()).await.is_err() {
                                    return;
                                }
                                if w.write_all(raw).await.is_err() {
                                    return;
                                }
                                if w.write_all(b")\r\n").await.is_err() {
                                    return;
                                }
                            }
                            let _ = w.write_all(format!("{tag} OK FETCH\r\n").as_bytes()).await;
                        } else if selected == "Archive" && upper.contains("FLAGS") {
                            let mut resp = String::new();
                            for uid in 1..=50 {
                                resp.push_str(&format!("* {uid} FETCH (UID {uid} FLAGS (\\Seen))\r\n"));
                            }
                            resp.push_str(&format!("{tag} OK FETCH\r\n"));
                            let _ = w.write_all(resp.as_bytes()).await;
                        } else {
                            let mut resp = String::new();
                            for uid in 1..=20 {
                                resp.push_str(&format!("* {uid} FETCH (UID {uid} FLAGS ())\r\n"));
                            }
                            resp.push_str(&format!("{tag} OK FETCH\r\n"));
                            let _ = w.write_all(resp.as_bytes()).await;
                        }
                    }
                    "IDLE" => {
                        let _ = w.write_all(b"+ idling\r\n").await;
                        while let Ok(Some(done)) = lines.next_line().await {
                            if done.eq_ignore_ascii_case("DONE") {
                                let _ = w.write_all(format!("{tag} OK IDLE\r\n").as_bytes()).await;
                                break;
                            }
                        }
                    }
                    "LOGOUT" => {
                        let _ = w
                            .write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes())
                            .await;
                        break;
                    }
                    _ => {
                        let _ = w.write_all(format!("{tag} OK\r\n").as_bytes()).await;
                    }
                }
            }
        });

        let cfg = ReceiveConfig {
            account: "acc".into(),
            server: "127.0.0.1".into(),
            port: addr.port(),
            username: "u".into(),
            password: "p".into(),
            mailbox: "INBOX".into(),
            tls: "none".into(),
            idle: true,
            reconnect_secs: 1,
            initial_sync_limit: 200,
            ..ReceiveConfig::default()
        };
        ctx.provide::<ReceiveConfig>(Arc::new(cfg));
        ReceivePlugin.apply(&ctx).unwrap();

        // 在 50 封 MIME 解析 + 批量同步在后台运行的同时，于同一 `current_thread` 运行时
        // 连续执行 UI 只读 RPC（`listMessageSummaries` + `getMessage`），测量响应延迟。
        let mut rpc_latencies = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while store.count().unwrap_or(0) < 70 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "50-message sync batch did not complete in time; count={}",
                store.count().unwrap_or(0)
            );
            let t0 = std::time::Instant::now();
            let list_resp = dispatch(
                &ctx,
                &JsonRpcRequest {
                    jsonrpc: "2.0".into(),
                    method: "listMessageSummaries".into(),
                    params: serde_json::json!({ "account": "acc", "folder": "INBOX", "limit": 20 }),
                    id: serde_json::json!(1),
                },
            )
            .await;
            assert!(list_resp.error.is_none(), "listMessageSummaries error: {list_resp:?}");
            let msg_resp = dispatch(
                &ctx,
                &JsonRpcRequest {
                    jsonrpc: "2.0".into(),
                    method: "getMessage".into(),
                    params: serde_json::json!({ "account": "acc", "folder": "INBOX", "uid": "1" }),
                    id: serde_json::json!(2),
                },
            )
            .await;
            assert!(msg_resp.error.is_none(), "getMessage error: {msg_resp:?}");
            rpc_latencies.push(t0.elapsed());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }

        assert_eq!(store.count_messages(Some("acc"), Some("Archive")).unwrap(), 50);
        assert!(
            !rpc_latencies.is_empty(),
            "UI RPCs should have executed alongside sync"
        );
        // 即使在 debug build 下，单个 UI 读写对也不应被 50 封 MIME/SQLite 整批钉死。
        rpc_latencies.sort_unstable();
        let median = rpc_latencies[rpc_latencies.len() / 2];
        assert!(
            median < Duration::from_millis(250),
            "UI RPC median latency too high during sync offload: {median:?}"
        );

        // 验证 `ctx.dispose().await` 干净排干全部 `ReceivePlugin` + `spawn_blocking` 任务且不泄露 Store。
        drop(store);
        ctx.dispose().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), imap_server).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn phase1b_oauth_imap_overlap_runs_concurrently_and_closes_tcp_on_refresh_failure() {
        use tokio::io::AsyncReadExt;

        // 子用例 1：IMAP TCP 建连与 OAuth 令牌刷新真正并发重叠（且严格仅建立 1 条 TCP 连接）。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(tokio::sync::Notify::new());
        let accepted_srv = Arc::clone(&accepted);
        let accept_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accept_count_srv = Arc::clone(&accept_count);
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            accept_count_srv.fetch_add(1, Ordering::SeqCst);
            sock.write_all(b"* OK ready\r\n").await.unwrap();
            accepted_srv.notify_one();
            let mut buf = [0u8; 16];
            let _ = sock.read(&mut buf).await;
        });

        let cfg = ReceiveConfig {
            account: "oauth-acc".into(),
            server: "127.0.0.1".into(),
            port: addr.port(),
            username: "u@example.test".into(),
            // 测试使用明文回环 TCP 模拟底层连接（真实 OAuth2 强制 TLS，由 `negotiate` 拒绝明文）。
            auth: AuthMethod::Password,
            tls: "none".into(),
            ..ReceiveConfig::default()
        };
        let receive = Receive::new("oauth-acc");
        let connector = ProxyConnector::direct_only();
        let accepted_tok = Arc::clone(&accepted);
        let (secret, (client, _activity)) = tokio::time::timeout(
            Duration::from_secs(5),
            overlap_oauth_and_connect(
                &receive,
                connect_raw_with_proxy(&cfg, &connector),
                async move {
                    // 仅当 IMAP TCP 连接已被服务端 accept 后才返回令牌——若串行执行必然超时死锁！
                    accepted_tok.notified().await;
                    Ok(SecretBuffer::new(b"access-tok-123".to_vec()))
                },
            ),
        )
        .await
        .expect("OAuth token refresh and IMAP connect must overlap concurrently")
        .ok()
        .expect("overlap must succeed");
        assert_eq!(secret.expose(), b"access-tok-123");
        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            1,
            "must open strictly 1 IMAP connection per account"
        );
        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;

        // 子用例 2：IMAP TCP 先完成连接，随后 OAuth 刷新失败 → 必须显式关闭 TCP 套接字（服务端立刻读到 EOF）。
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let (eof_tx, eof_rx) = oneshot::channel::<usize>();
        let srv2 = tokio::spawn(async move {
            let (mut sock, _) = listener2.accept().await.unwrap();
            sock.write_all(b"* OK ready\r\n").await.unwrap();
            let mut buf = [0u8; 64];
            let n = sock.read(&mut buf).await.unwrap_or(usize::MAX);
            let _ = eof_tx.send(n);
        });
        let cfg2 = ReceiveConfig {
            port: addr2.port(),
            ..cfg.clone()
        };
        let (connected_tx, connected_rx) = oneshot::channel::<()>();
        let outcome = overlap_oauth_and_connect(
            &receive,
            async {
                let conn = connect_raw_with_proxy(&cfg2, &connector).await?;
                let _ = connected_tx.send(());
                Ok(conn)
            },
            async move {
                // 等待 TCP+greeting 完成后再返回刷新失败，验证已连上的套接字被干净关闭。
                let _ = connected_rx.await;
                Err(ReceiveError::new(
                    AccountDetailCode::OAuthReauthRequired,
                    "OAuth 授权已失效",
                ))
            },
        )
        .await;
        assert!(matches!(
            outcome,
            Err(OverlapConnectOutcome::TokenError(ref err))
                if err.code() == AccountDetailCode::OAuthReauthRequired
        ));
        let bytes_read = tokio::time::timeout(Duration::from_secs(2), eof_rx)
            .await
            .expect("server must observe TCP EOF immediately after OAuth failure")
            .unwrap();
        assert_eq!(bytes_read, 0, "TCP socket must be cleanly closed (EOF)");
        let _ = srv2.await;

        // 子用例 3：令牌立即返回已撤权错误时 biased 快失败，不等待挂起的 TCP 连接。
        let fast_outcome = tokio::time::timeout(
            Duration::from_millis(200),
            overlap_oauth_and_connect(
                &receive,
                std::future::pending::<Result<(Conn, Arc<IoActivity>), ReceiveError>>(),
                std::future::ready(Err(ReceiveError::new(
                    AccountDetailCode::OAuthReauthRequired,
                    "revoked",
                ))),
            ),
        )
        .await
        .expect("already-revoked token must fail fast without waiting on TCP");
        assert!(matches!(
            fast_outcome,
            Err(OverlapConnectOutcome::TokenError(ref err))
                if err.code() == AccountDetailCode::OAuthReauthRequired
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn phase1b_cached_folder_catalog_syncs_inbox_before_list_sweep() {
        use tokio::io::AsyncBufReadExt;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("inbox-first.sqlite3");
        let store = Arc::new(Store::open(db_path.to_str().unwrap()).unwrap());
        // 预先写入已缓存的本地文件夹目录（模拟冷启/重连场景）。
        store
            .upsert_folders_batch(
                "acc",
                &[
                    FolderUpsert {
                        name: "INBOX".into(),
                        display_name: "INBOX".into(),
                        role: Some(FolderRole::Inbox),
                    },
                    FolderUpsert {
                        name: "Archive".into(),
                        display_name: "Archive".into(),
                        role: Some(FolderRole::Archive),
                    },
                ],
            )
            .unwrap();

        let ctx = Context::new();
        ctx.provide::<Store>(Arc::clone(&store));
        let receive = Receive::new("acc");

        let commands = Arc::new(Mutex::new(Vec::<String>::new()));
        let commands_srv = Arc::clone(&commands);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let raw_inbox = b"From: alice@example.test\r\nSubject: Fast Inbox\r\n\r\nhello inbox\r\n";
        let raw_arch = b"From: bob@example.test\r\nSubject: Old Archive\r\n\r\nhello archive\r\n";

        let srv = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let (r, mut w) = tokio::io::split(stream);
            let mut lines = tokio::io::BufReader::new(r).lines();
            let _ = w.write_all(b"* OK ready\r\n").await;
            let mut selected = String::new();
            while let Ok(Some(line)) = lines.next_line().await {
                let parts: Vec<&str> = line.split_whitespace().collect();
                let (Some(tag), Some(cmd)) = (parts.first(), parts.get(1)) else {
                    continue;
                };
                let upper_cmd = cmd.to_ascii_uppercase();
                if matches!(upper_cmd.as_str(), "SELECT" | "LIST" | "IDLE") {
                    commands_srv.lock().unwrap().push(line.clone());
                }
                match upper_cmd.as_str() {
                    "LOGIN" => {
                        let _ = w.write_all(format!("{tag} OK LOGIN\r\n").as_bytes()).await;
                    }
                    "CAPABILITY" => {
                        let _ = w
                            .write_all(format!("* CAPABILITY IMAP4rev1 IDLE\r\n{tag} OK\r\n").as_bytes())
                            .await;
                    }
                    "SELECT" => {
                        selected = parts
                            .get(2)
                            .copied()
                            .unwrap_or("INBOX")
                            .trim_matches('"')
                            .to_string();
                        let _ = w
                            .write_all(
                                format!(
                                    "* 1 EXISTS\r\n\
                                     * OK [UIDVALIDITY 1]\r\n\
                                     * OK [UIDNEXT 2]\r\n\
                                     {tag} OK SELECT\r\n"
                                )
                                .as_bytes(),
                            )
                            .await;
                    }
                    "LIST" => {
                        let _ = w
                            .write_all(
                                format!(
                                    "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n\
                                     * LIST (\\HasNoChildren \\Archive) \"/\" \"Archive\"\r\n\
                                     {tag} OK LIST\r\n"
                                )
                                .as_bytes(),
                            )
                            .await;
                    }
                    "UID" => {
                        let upper = line.to_ascii_uppercase();
                        if upper.contains("BODY.PEEK[]") {
                            let body = if selected == "Archive" {
                                raw_arch.as_slice()
                            } else {
                                raw_inbox.as_slice()
                            };
                            let hdr = format!(
                                "* 1 FETCH (UID 1 FLAGS () BODY[] {{{}}}\r\n",
                                body.len()
                            );
                            let _ = w.write_all(hdr.as_bytes()).await;
                            let _ = w.write_all(body).await;
                            let _ = w.write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes()).await;
                        } else {
                            let _ = w
                                .write_all(
                                    format!("* 1 FETCH (UID 1 FLAGS ())\r\n{tag} OK FETCH\r\n")
                                        .as_bytes(),
                                )
                                .await;
                        }
                    }
                    "IDLE" => {
                        let _ = w.write_all(b"+ idling\r\n").await;
                        while let Ok(Some(done)) = lines.next_line().await {
                            if done.eq_ignore_ascii_case("DONE") {
                                let _ = w.write_all(format!("{tag} OK IDLE\r\n").as_bytes()).await;
                                break;
                            }
                        }
                    }
                    "LOGOUT" => {
                        let _ = w
                            .write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes())
                            .await;
                        break;
                    }
                    _ => {
                        let _ = w.write_all(format!("{tag} OK\r\n").as_bytes()).await;
                    }
                }
            }
        });

        let cfg = ReceiveConfig {
            account: "acc".into(),
            server: "127.0.0.1".into(),
            port: addr.port(),
            username: "u".into(),
            password: "p".into(),
            mailbox: "INBOX".into(),
            tls: "none".into(),
            idle: true,
            reconnect_secs: 1,
            initial_sync_limit: 50,
            ..ReceiveConfig::default()
        };
        let ctx_serve = ctx.clone();
        let recv_serve = receive.clone();
        let serve_task = tokio::spawn(async move {
            let mut no_proxy = None;
            let mut no_net = None;
            serve(
                &cfg,
                &ctx_serve,
                &recv_serve,
                None,
                SecretBuffer::new(b"p".to_vec()),
                &mut no_proxy,
                &mut no_net,
            )
            .await
        });

        // 等待进入 IDLE（说明 INBOX 优先同步、LIST 与 Archive sweep 均已完成）。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.to_ascii_uppercase().contains("IDLE"))
        {
            assert!(tokio::time::Instant::now() < deadline, "did not reach IDLE");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        receive.shutdown();
        let exit = tokio::time::timeout(Duration::from_secs(2), serve_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(exit, ServeExit::Shutdown));
        let _ = srv.await;

        let log = commands.lock().unwrap().clone();
        let first_select_inbox = log
            .iter()
            .position(|c| c.contains("SELECT") && c.contains("INBOX"))
            .expect("SELECT INBOX recorded");
        let list_idx = log
            .iter()
            .position(|c| c.contains("LIST"))
            .expect("LIST recorded");
        let select_archive = log
            .iter()
            .position(|c| c.contains("SELECT") && c.contains("Archive"))
            .expect("SELECT Archive recorded");
        assert!(
            first_select_inbox < list_idx,
            "cached folder catalog must sync INBOX BEFORE LIST: {log:?}"
        );
        assert!(
            list_idx < select_archive,
            "LIST must precede secondary Archive sweep: {log:?}"
        );
        assert!(store.get_message("acc", Some("INBOX"), "1").unwrap().is_some());
        assert!(store.get_message("acc", Some("Archive"), "1").unwrap().is_some());
    }

    /// 回归测试：钥匙串取消（-128）与认证拒绝（-25293）通过 `with_halt_until_manual_retry()`
    /// 立即终止自动 5–300s 重试，且不因网络/休眠唤醒或代理变化触发重试；仅用户显式 `trigger_sync()`
    /// 后重试一次并触发 `on_manual_retry` 钩子。
    #[tokio::test(flavor = "current_thread")]
    async fn user_canceled_and_auth_denied_halt_auto_retries_even_on_network_and_proxy_wake() {
        use std::sync::atomic::AtomicUsize;

        for label in ["user_canceled", "auth_denied"] {
            let ctx = Context::new();
            let network_wake = NetworkWakeService::new_manual(Duration::from_millis(1));
            ctx.provide(Arc::clone(&network_wake));
            let dir = tempfile::tempdir().unwrap();
            let system_port = Arc::new(AtomicUsize::new(7890));
            let system_port_c = Arc::clone(&system_port);
            let proxy_svc = Arc::new(crate::proxy_preference::ProxyService::open_with_system(
                dir.path().join(crate::proxy_preference::PREFERENCE_FILE),
                move || maild_proxy::SystemProxySnapshot {
                    https: Some(maild_proxy::ProxyEndpoint {
                        protocol: maild_proxy::ProxyProtocol::Http,
                        host: "10.0.0.1".into(),
                        port: system_port_c.load(Ordering::SeqCst) as u16,
                        username: None,
                        password: None,
                    }),
                    source: "test".into(),
                    ..Default::default()
                },
            ));
            ctx.provide(Arc::clone(&proxy_svc));

            let fetch_calls = Arc::new(AtomicUsize::new(0));
            let manual_hook_calls = Arc::new(AtomicUsize::new(0));
            let fetch_calls_c = Arc::clone(&fetch_calls);
            let manual_hook_c = Arc::clone(&manual_hook_calls);

            let fetcher: AsyncSecretFetcher = Arc::new(move || {
                let calls = Arc::clone(&fetch_calls_c);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err(ReceiveError::new(
                        AccountDetailCode::CredentialLocked,
                        format!("simulated {label}"),
                    )
                    .with_halt_until_manual_retry())
                })
            });

            let cfg = ReceiveConfig {
                account: format!("acct-{label}"),
                server: "127.0.0.1".into(),
                port: 993,
                username: "u@example.test".into(),
                password: String::new(),
                mailbox: "INBOX".into(),
                reconnect_secs: 1, // Even with 1s base reconnect, MUST stay at 0 auto-retries.
                idle: true,
                tls: "implicit".into(),
                ..ReceiveConfig::default()
            };

            let realm = ctx.alloc_realm();
            let (receive, task) =
                spawn_managed_receive_async(&ctx, realm, cfg, fetcher, None).unwrap();
            receive.set_on_manual_retry(Arc::new(move || {
                manual_hook_c.fetch_add(1, Ordering::SeqCst);
            }));

            // Wait for the initial fetch attempt to fail and transition Offline(CredentialLocked).
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while fetch_calls.load(Ordering::SeqCst) == 0
                || receive.state().state != AccountStateKind::Offline
            {
                assert!(tokio::time::Instant::now() < deadline, "initial fetch did not run");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(fetch_calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                receive.state().detail_code,
                Some(AccountDetailCode::CredentialLocked)
            );

            // Fire network/power wake AND bump proxy generation AND wait past reconnect_secs (1.3s):
            // MUST remain at exactly 1 call (0 automatic retries)!
            network_wake.trigger(NetworkPowerEvent::SystemWake);
            network_wake.trigger(NetworkPowerEvent::NetworkChanged);
            system_port.store(8899, Ordering::SeqCst);
            assert!(proxy_svc.refresh_system_proxy_async(Some(&ctx)).await);
            tokio::time::sleep(Duration::from_millis(1300)).await;
            assert_eq!(
                fetch_calls.load(Ordering::SeqCst),
                1,
                "{label}: automatic backoff, network wake, and proxy change MUST NOT retry"
            );
            assert_eq!(manual_hook_calls.load(Ordering::SeqCst), 0);

            // Explicit user manual trigger retries ONCE and invokes on_manual_retry hook.
            receive.trigger_sync();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while fetch_calls.load(Ordering::SeqCst) < 2 {
                assert!(tokio::time::Instant::now() < deadline, "manual retry did not fire");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(manual_hook_calls.load(Ordering::SeqCst), 1);

            // After the manual retry fails again, it re-enters halt (0 further auto-retries).
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(fetch_calls.load(Ordering::SeqCst), 2);

            receive.shutdown();
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
    }
}
