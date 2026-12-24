//! api：headless 接口（JSON-RPC over stdio / HTTP / 本地 IPC）。
//!
//! ARCHITECTURE §8：前端壳 / CLI / 脚本与守护进程之间只有 JSON-RPC 一个协议面。
//! 本插件提供 stdio（stdin/stdout 行分隔）、本地 HTTP 或本地 IPC 传输 + 最小方法集：
//! `status` / `listAccounts` / `listMessageSummaries` / `listMessages` /
//! `getMessage` / `send` / `getSettings` / `setSettings` / 通知授权；运行时设置当前只开放 rules，服务端推送
//! `message/received` / `account/state` 在 stdio、Unix domain socket 和 Windows
//! named pipe 上推送；HTTP 保持请求/响应语义，不承载推送。
//!
//! 方法按需查询服务（`ctx.get::<T>()`），未装配则返回 `SERVICE_UNAVAILABLE`，
//! 因此 api 插件本身只 inject 配置即可常驻——不因 store/transport 缺失而停摆。

use std::any::TypeId;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use cordis::{Context, Disposer, Plugin, PluginError, Service};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

use crate::accounts::Accounts;
use crate::events::{
    emit_mailbox_changed, next_mailbox_rev, AccountDetailCode, AccountState, AccountStateInfo,
    AgentLifecycleEvents, DraftStateChanged, DraftStateEvent, FrontendIntentQueued,
    LocalePreferenceChanged, MailFiltered, MailMessage, MailboxChanged, MailboxChangedEvent,
    MenuSnapshotChanged, ProxyPreferenceChanged, ProxyPreferenceEvent, RulesSettingsChanged,
    SummaryCursor, TranslationProvidersChanged,
};
use crate::frontend::is_builtin_frontend;
use crate::inbox_rules::{self, InboxRule, InboxRulesError, InboxRulesService};
use crate::loader::plugin_config;
use crate::locale_preference::{LocalePreference, LocalePreferenceRequest, SetError};
use crate::menu_summary::{MenuSubscriberGuard, MenuSummaryHub};
use crate::notify::{NotificationAvailability, Notifier};
use crate::plugin_identity::{
    IdentitySeam, PluginKind, Principal, RotateError, SharedPrincipal, VerifyError,
};
use crate::proxy_preference::{ProxyConfigUpdate, ProxyService, SetError as ProxySetError};
use crate::reading_policy::{PatchError, PolicyPatch, ReadingPolicy, RemoteContentDecision};
use crate::rules::{RulesPatch, RulesSettings};
use crate::store::{AttachmentChunkLookup, Store};
use crate::transport::Transport;

const MAX_FRAME_BYTES: usize = 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// ADR-0032 决策 1：`readAttachment` 单块原始字节上限。base64 后约 700 KiB，加应答信封
/// 落在 `MAX_RESPONSE_BYTES` 内；单测钉住最大块的整帧长度。
pub const MAX_ATTACHMENT_CHUNK_BYTES: usize = 512 * 1024;
const MAX_REQUEST_ID_BYTES: usize = 4 * 1024;
/// Phase 3'B：收紧 `message/received` 推送正文上限（64 KiB → 2 KiB），
/// 保留外部/CLI 订阅者的短文本与验证码摘要兼容，同时切断大正文广播开销；
/// 前端 UI 改走无正文的合并失效提示 `mailbox/changed`。
const MAX_PUSH_BODY_BYTES: usize = 2 * 1024;
const MAX_PUSH_TEXT_BYTES: usize = 8 * 1024;
/// 控制道单会话合并的 `mailbox/changed` 范围条目上限；超过即折叠为 `scope = "all"`，内存 O(1)。
const MAX_COALESCED_MAILBOX_SCOPES: usize = 16;
const MAX_QUERY_ACCOUNTS: usize = 256;
/// 单条流式连接允许并发在途的白名单慢网络 RPC 上限。
const MAX_INFLIGHT_LONG_TASKS: usize = 32;
/// 单条流式连接允许并发在途的纯只读 RPC 上限（Phase 1b，严格受双向 RYOW 屏障约束）。
const MAX_INFLIGHT_READ_TASKS: usize = 4;
/// 跨全部流式会话允许并发在途的纯只读 RPC 全局上限（与 `MAX_RESPONSE_BYTES` 共同封顶并发读响应内存）。
const MAX_GLOBAL_INFLIGHT_READ_TASKS: usize = 16;
const OUTPUT_QUEUE_CAPACITY: usize = 32;
/// 写端单帧写出超时：防止永久挂起的慢连接无限占用 writer_task。
const WRITER_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_STREAM_SESSIONS: usize = 64;
const DEFAULT_HTTP_LISTEN: &str = "127.0.0.1:7394";
const MIN_BEARER_TOKEN_BYTES: usize = 32;
pub const API_TOKEN_ENV: &str = maild_brand::TOKEN_ENV;

#[cfg(unix)]
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 103;
#[cfg(windows)]
const NAMED_PIPE_PREFIX: &str = r"\\.\pipe\";

// —— JSON-RPC 2.0 协议类型 ——

/// 标准错误码（JSON-RPC 2.0）+ 应用自定义。
pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
/// 所需服务未装配（如未配 store / transport）。
pub const SERVICE_UNAVAILABLE: i64 = -32001;
/// 请求的消息不存在。
pub const MESSAGE_NOT_FOUND: i64 = -32002;
/// ADR-0032：消息存在，但 `part_index` 不是它的附件。
pub const ATTACHMENT_NOT_FOUND: i64 = -32003;
/// ADR-0032：附件 part 存在，但字节未落库（超过内联上限或迁移前的历史缓存）。
pub const ATTACHMENT_NOT_STORED: i64 = -32004;
/// ADR-0034：草稿 id 不存在（或刚被另一个编辑者丢弃）。
pub const DRAFT_NOT_FOUND: i64 = -32005;
/// ADR-0034 决策 3：`base_version` 与当前版本不符，一个字节都没写。
/// `data.version` 给出当前版本，调用方据此重取再决定。
pub const DRAFT_CONFLICT: i64 = -32006;
/// ADR-0034 决策 5：超过草稿的字段/条数上限。`data` 指出字段与上限；**内容不被截断**。
pub const DRAFT_TOO_LARGE: i64 = -32007;
/// 账户 ID 不存在或已不可操作（ADR-0015 §9）。
pub const ACCOUNT_NOT_FOUND: i64 = -32010;
/// revision、ID 或 legacy 冲突。
pub const ACCOUNT_CONFLICT: i64 = -32011;
/// create/update 强制探测未通过。
pub const ACCOUNT_PROBE_FAILED: i64 = -32012;
/// 凭据库不支持、锁定或访问失败。
pub const CREDENTIAL_UNAVAILABLE: i64 = -32013;

/// ADR-0017：认证凭证无效、已吊销或会话已认证。应答后连接关闭（fail-closed）。
pub const AUTH_REJECTED: i64 = -32014;
/// ADR-0017：authenticate 在不支持身份的传输（stdio/HTTP）上、身份缝未装配或停摆。
pub const AUTH_UNSUPPORTED_ORIGIN: i64 = -32015;
/// ADR-0018：插件主体缺少方法所需的 capability，或方法仅限用户主体。连接不断开。
pub const METHOD_NOT_PERMITTED: i64 = -32016;
/// ADR-0019：插件安装/升级/回滚/移除/启停事务失败。message 带非秘密细节。
pub const PLUGIN_TRANSACTION_FAILED: i64 = -32017;

/// 请求来源。由传输层在 accept 时确定，客户端无法自报（ADR-0015 §9）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestOrigin {
    /// stdin/stdout 行分隔 JSON-RPC。
    Stdio,
    /// 同用户 Unix domain socket 会话。
    UnixSocket,
    /// 当前用户 Windows named pipe 会话。
    NamedPipe,
    /// 回环 HTTP + Bearer。
    Http,
}

impl RequestOrigin {
    /// 携带秘密的账户方法首版只接受同用户 Unix socket；
    /// Windows named pipe 待凭据 provider 落地后放开；HTTP 一律拒绝。
    pub fn allows_secret_mutations(self) -> bool {
        matches!(self, RequestOrigin::UnixSocket)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            RequestOrigin::Stdio => "stdio",
            RequestOrigin::UnixSocket => "unix",
            RequestOrigin::NamedPipe => "named_pipe",
            RequestOrigin::Http => "http",
        }
    }
}

/// JSON-RPC 请求。`id` 为 null = 通知（不响应）；`params` 缺失 → null。
#[derive(Debug, Clone, Deserialize)]
pub struct JsonRpcRequest {
    #[serde(default = "default_jsonrpc")]
    pub jsonrpc: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
    #[serde(default = "default_id")]
    pub id: Value,
}

fn default_jsonrpc() -> String {
    "2.0".into()
}

fn default_id() -> Value {
    Value::Null
}

/// JSON-RPC 错误对象。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// JSON-RPC 响应：result 与 error 恰一非空。
#[derive(Debug, Clone, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
    pub id: Value,
}

impl JsonRpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        JsonRpcResponse {
            jsonrpc: "2.0",
            result: Some(result),
            error: None,
            id,
        }
    }

    fn err(id: Value, error: JsonRpcError) -> Self {
        JsonRpcResponse {
            jsonrpc: "2.0",
            result: None,
            error: Some(error),
            id,
        }
    }

    /// 序列化为一行（stdio 传输用）。
    pub fn to_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".into())
    }
}

/// JSON-RPC 2.0 强类型成功应答信封：跳过 `serde_json::Value` DOM 树构造，直接将热路径结构体
/// 序列化为目标 JSON 字节流（零双次分配）。字段序与 [`JsonRpcResponse`] 保持严格一致。
#[derive(Serialize)]
struct TypedJsonRpcOk<'a, T: Serialize> {
    jsonrpc: &'static str,
    result: &'a T,
    id: &'a Value,
}

/// `getMessage` 强类型响应载荷：与历史 `json!({ "message", "remote_content", "thread_muted", "unsubscribe"? })`
/// 线协议形状、字段名与省略语义逐字节一致。
#[derive(Serialize)]
struct MessageDetailPayload {
    message: MailMessage,
    remote_content: RemoteContentDecision,
    thread_muted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    unsubscribe: Option<crate::unsubscribe::UnsubscribeView>,
}

/// `listMessageSummaries` / `getBootstrapSnapshot.inbox` 强类型分页响应载荷。
#[derive(Serialize)]
struct SummaryPagePayload {
    messages: Vec<crate::events::MessageSummary>,
    total: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<SummaryCursor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prev_cursor: Option<SummaryCursor>,
    has_more: bool,
}

impl SummaryPagePayload {
    fn from_page(page: crate::events::SummaryPage, scope: Option<&'static str>) -> Self {
        Self {
            messages: page.messages,
            total: page.total,
            scope,
            next_cursor: page.next_cursor,
            prev_cursor: page.prev_cursor,
            has_more: page.has_more,
        }
    }
}

/// `listFolders` / `getBootstrapSnapshot.folders` 单条文件夹载荷。
#[derive(Serialize)]
struct FolderPayload {
    account: String,
    name: String,
    display_name: String,
    role: &'static str,
    present: bool,
    total: i64,
    unseen: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_primary: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_search_inbox: Option<bool>,
}

/// `getAgentInfo` / `getBootstrapSnapshot.agentInfo` 载荷。
#[derive(Serialize)]
struct AgentInfoPayload {
    version: &'static str,
    protocol_version: u64,
    pid: u32,
    started_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_rev: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    executable_path: Option<String>,
}

/// `getReadingPolicy` / `getBootstrapSnapshot.readingPolicy` 载荷。
#[derive(Serialize)]
struct ReadingPolicyPayload {
    policy: crate::reading_policy::PolicySnapshot,
    persisted: bool,
}

/// `getBootstrapSnapshot` 强类型只读启动快照载荷：
/// - 绝不消费 `OpenIntent`（保持只读）；
/// - 绝不包含任何代理密码或凭据秘密；
/// - 每个受保护分段按绑定主体 capability 严格过滤，未授权分段彻底省略。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BootstrapSnapshotPayload {
    agent_info: AgentInfoPayload,
    #[serde(skip_serializing_if = "Option::is_none")]
    locale: Option<crate::locale_preference::LocaleView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reading_policy: Option<ReadingPolicyPayload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    accounts: Option<Vec<AccountStateInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    profiles: Option<Vec<crate::accounts::ProfileView>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    folders: Option<Vec<FolderPayload>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inbox: Option<SummaryPagePayload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    draft_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    translation_providers: Option<maild_client::TranslationProvidersResult>,
}

/// `bootstrapSession` 轻量状态分段（不含 `runtime` / 附件全表扫描）。
#[derive(Serialize)]
struct BootstrapSessionStatusPayload {
    version: &'static str,
    accounts: Vec<AccountStateInfo>,
    message_count: i64,
}

/// `bootstrapSession` 强类型应答载荷（Phase 1c）：
/// 严格在会话不可逆降权为 `Principal::Frontend(frontend_id)` **之后**，
/// 按新主体的有效 capability 逐段构造：
/// - `principal` / `agentInfo` / `locale`：对应 `Open` 策略（任何主体可见，无敏感数据）；
/// - `accounts` / `status`：仅在持有 `messages_read` 时返回，否则彻底省略（绝不以 `User` 构造后透传）；
/// - 绝不含代理密码、凭据秘密、`OpenIntent`（不消费意图）或附件全表扫描。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BootstrapSessionPayload {
    principal: String,
    agent_info: AgentInfoPayload,
    #[serde(skip_serializing_if = "Option::is_none")]
    locale: Option<crate::locale_preference::LocaleView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    accounts: Option<Vec<AccountStateInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<BootstrapSessionStatusPayload>,
}

/// 热路径免 `Value` DOM 构造的强类型结果变体。
enum DirectResult {
    MessageDetail(Box<MessageDetailPayload>),
    SummaryPage(SummaryPagePayload),
    BootstrapSnapshot(Box<BootstrapSnapshotPayload>),
    BootstrapSession(Box<BootstrapSessionPayload>),
}

/// 内部统一分发应答：传输层直接序列化 [`DispatchResponse::Direct`] 为 JSON 字节，
/// 公开 [`dispatch_with_session`] 按需物化为 [`JsonRpcResponse`] 保持 100% 向后兼容。
enum DispatchResponse {
    Value(JsonRpcResponse),
    Direct { id: Value, result: DirectResult },
}

impl DispatchResponse {
    fn ok_direct(id: Value, result: DirectResult) -> Self {
        Self::Direct { id, result }
    }

    fn err(id: Value, error: JsonRpcError) -> Self {
        Self::Value(JsonRpcResponse::err(id, error))
    }

    fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Value(response) => bounded_response_bytes(response),
            Self::Direct { id, result } => match result {
                DirectResult::MessageDetail(payload) => bounded_serialized_bytes(
                    &id,
                    &TypedJsonRpcOk {
                        jsonrpc: "2.0",
                        result: payload.as_ref(),
                        id: &id,
                    },
                ),
                DirectResult::SummaryPage(payload) => bounded_serialized_bytes(
                    &id,
                    &TypedJsonRpcOk {
                        jsonrpc: "2.0",
                        result: &payload,
                        id: &id,
                    },
                ),
                DirectResult::BootstrapSnapshot(payload) => bounded_serialized_bytes(
                    &id,
                    &TypedJsonRpcOk {
                        jsonrpc: "2.0",
                        result: payload.as_ref(),
                        id: &id,
                    },
                ),
                DirectResult::BootstrapSession(payload) => bounded_serialized_bytes(
                    &id,
                    &TypedJsonRpcOk {
                        jsonrpc: "2.0",
                        result: payload.as_ref(),
                        id: &id,
                    },
                ),
            },
        }
    }

    fn into_line(self) -> String {
        // `serde_json::to_vec` 保证产出合法 UTF-8。
        String::from_utf8(self.into_bytes()).unwrap_or_else(|_| "{}".into())
    }

    fn into_json_rpc_response(self) -> JsonRpcResponse {
        match self {
            Self::Value(response) => response,
            Self::Direct { id, result } => {
                let encoded = match result {
                    DirectResult::MessageDetail(payload) => serde_json::to_value(*payload),
                    DirectResult::SummaryPage(payload) => serde_json::to_value(payload),
                    DirectResult::BootstrapSnapshot(payload) => serde_json::to_value(*payload),
                    DirectResult::BootstrapSession(payload) => serde_json::to_value(*payload),
                };
                match encoded {
                    Ok(value) => JsonRpcResponse::ok(id, value),
                    Err(error) => {
                        JsonRpcResponse::err(id, internal(format!("响应序列化失败: {error}")))
                    }
                }
            }
        }
    }
}

/// 服务端推送（JSON-RPC 通知：无 `id`）。
#[derive(Debug, Serialize)]
pub struct JsonRpcNotification {
    pub jsonrpc: &'static str,
    pub method: String,
    pub params: Value,
}

// —— 配置 ——

#[derive(Clone, Debug, Deserialize)]
pub struct ApiConfig {
    /// 传输："stdio"（默认）/ "http" / "unix" / "named_pipe"。
    #[serde(default = "default_transport")]
    pub transport: String,
    /// HTTP 监听地址；只接受 IP 字面量回环地址。
    #[serde(default = "default_http_listen")]
    pub listen: String,
    /// HTTP Bearer token；`<ENV_PREFIX>_TOKEN` 环境变量（[`API_TOKEN_ENV`]）优先。
    #[serde(default)]
    pub bearer_token: Option<String>,
}

fn default_transport() -> String {
    "stdio".into()
}

fn default_http_listen() -> String {
    DEFAULT_HTTP_LISTEN.into()
}

impl Default for ApiConfig {
    fn default() -> Self {
        ApiConfig {
            transport: default_transport(),
            listen: default_http_listen(),
            bearer_token: None,
        }
    }
}

impl Service for ApiConfig {
    fn name(&self) -> &'static str {
        "api.config"
    }
}

impl crate::loader::Merge for ApiConfig {
    fn merge(&self, fragment: &Self) -> Self {
        fragment.clone()
    }
}

/// 从 loader 使用的 TOML 结构中读取启用的 api 配置。
pub fn config_from_toml(toml_text: &str) -> Result<Option<ApiConfig>, String> {
    plugin_config(toml_text, "api").map_err(|error| error.to_string())
}

/// 配置文件内含 bearer token 时，Unix 上拒绝 group/other 可读写执行的文件。
pub fn validate_config_file_security(path: &Path, cfg: &ApiConfig) -> Result<(), String> {
    if cfg.bearer_token.is_none() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mode = std::fs::metadata(path)
            .map_err(|e| format!("读取配置权限失败 {}: {e}", path.display()))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(format!(
                "HTTP bearer token 所在配置文件权限过宽: {}（当前 {:o}，请 chmod 600）",
                path.display(),
                mode & 0o777
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn validate_http_config(cfg: &ApiConfig) -> Result<(SocketAddr, String), String> {
    let listen: SocketAddr = cfg
        .listen
        .parse()
        .map_err(|_| format!("api.listen 必须是 IP:PORT，收到: {}", cfg.listen))?;
    if !listen.ip().is_loopback() {
        return Err(format!("api HTTP 只允许回环地址，收到: {listen}"));
    }
    let token = std::env::var(API_TOKEN_ENV)
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| cfg.bearer_token.clone())
        .ok_or_else(|| format!("api HTTP 需要 bearer_token 或 {API_TOKEN_ENV}"))?;
    validate_bearer_token(&token)?;
    Ok((listen, token))
}

/// 在创建监听器前校验 API 传输配置。
///
/// `socket` / `unix_socket` 和 `pipe` 是为早期配置保留的别名；`ipc`
/// 在 Unix 上选 Unix socket，在 Windows 上选 named pipe。
pub fn validate_api_config(cfg: &ApiConfig) -> Result<(), String> {
    match cfg.transport.as_str() {
        "stdio" => Ok(()),
        "http" => validate_http_config(cfg).map(|_| ()),
        #[cfg(unix)]
        "unix" | "unix_socket" | "socket" | "ipc" => validate_unix_socket_path(&cfg.listen),
        #[cfg(not(unix))]
        "unix" | "unix_socket" | "socket" => Err("api Unix socket 传输只在 Unix 平台可用".into()),
        #[cfg(windows)]
        "named_pipe" | "pipe" => validate_named_pipe_name(&cfg.listen),
        #[cfg(not(windows))]
        "named_pipe" | "pipe" => Err("api named pipe 传输只在 Windows 可用".into()),
        #[cfg(all(windows, not(unix)))]
        "ipc" => validate_named_pipe_name(&cfg.listen),
        #[cfg(all(not(unix), not(windows)))]
        "ipc" => Err("当前平台不支持 api IPC 传输".into()),
        other => Err(format!(
            "api 传输必须是 stdio、http、unix 或 named_pipe，收到: {other}"
        )),
    }
}

#[cfg(unix)]
fn validate_unix_socket_path(value: &str) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    let path = Path::new(value);
    if value.is_empty() || !path.is_absolute() {
        return Err(format!(
            "api Unix socket listen 必须是绝对路径，收到: {value}"
        ));
    }
    if path.as_os_str().as_bytes().len() > MAX_UNIX_SOCKET_PATH_BYTES {
        return Err(format!(
            "api Unix socket 路径过长（最多 {MAX_UNIX_SOCKET_PATH_BYTES} 字节）: {value}"
        ));
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| format!("api Unix socket 路径缺少父目录: {value}"))?;
    let euid = unsafe { libc::geteuid() } as u32;
    let parent_metadata = std::fs::symlink_metadata(parent).map_err(|error| {
        format!(
            "api Unix socket 父目录不存在或无法读取 {}: {error}",
            parent.display()
        )
    })?;
    if parent_metadata.file_type().is_symlink() || !parent_metadata.file_type().is_dir() {
        return Err(format!(
            "api Unix socket 父目录必须是非符号链接目录: {}",
            parent.display()
        ));
    }
    let canonical_parent = std::fs::canonicalize(parent).map_err(|error| {
        format!(
            "api Unix socket 父目录无法规范化 {}: {error}",
            parent.display()
        )
    })?;
    let mut ancestor = canonical_parent.as_path();
    loop {
        let metadata = std::fs::symlink_metadata(ancestor).map_err(|error| {
            format!(
                "api Unix socket 父目录不存在或无法读取 {}: {error}",
                ancestor.display()
            )
        })?;
        if !metadata.file_type().is_dir() {
            return Err(format!(
                "api Unix socket 路径祖先必须是目录: {}",
                ancestor.display()
            ));
        }
        let mode = metadata.permissions().mode();
        if metadata.uid() != euid && metadata.uid() != 0 {
            return Err(format!(
                "api Unix socket 路径祖先必须由当前用户或 root 拥有: {}",
                ancestor.display()
            ));
        }
        let public_writable = mode & 0o022 != 0;
        let sticky_safe = mode & 0o1000 != 0 && metadata.uid() == 0;
        if public_writable && !sticky_safe {
            return Err(format!(
                "api Unix socket 路径祖先不能被任意用户写入（sticky root 目录除外）: {}",
                ancestor.display()
            ));
        }
        if ancestor == Path::new("/") {
            break;
        }
        ancestor = ancestor.parent().ok_or_else(|| {
            format!(
                "api Unix socket 路径缺少可验证的祖先: {}",
                ancestor.display()
            )
        })?;
    }
    // The leaf directory is checked before bind and must be private to the
    // current user. This closes pathname replacement through writable parents.
    if parent_metadata.uid() != euid || parent_metadata.permissions().mode() & 0o077 != 0 {
        return Err(format!(
            "api Unix socket 父目录必须由当前用户独占（请 chmod 700）: {}",
            parent.display()
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn validate_named_pipe_name(value: &str) -> Result<(), String> {
    let Some(name) = value.strip_prefix(NAMED_PIPE_PREFIX) else {
        return Err(format!(
            r"api named pipe listen 必须以 \\.\pipe\ 开头，收到: {value}"
        ));
    };
    if name.is_empty() {
        return Err("api named pipe 名不能为空".into());
    }
    Ok(())
}

fn validate_bearer_token(token: &str) -> Result<(), String> {
    if token.len() < MIN_BEARER_TOKEN_BYTES || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!(
            "api bearer token 至少 {MIN_BEARER_TOKEN_BYTES} 个 ASCII 可见字符"
        ));
    }
    Ok(())
}

// —— 方法分发 ——

type HandlerResult = Result<Value, JsonRpcError>;

fn unavailable(service: &str) -> JsonRpcError {
    JsonRpcError {
        code: SERVICE_UNAVAILABLE,
        message: format!("服务未装配: {service}（检查 [plugins.{service}] 配置）"),
        data: None,
    }
}

fn invalid_params(msg: &str) -> JsonRpcError {
    JsonRpcError {
        code: INVALID_PARAMS,
        message: msg.into(),
        data: None,
    }
}

fn internal(msg: String) -> JsonRpcError {
    JsonRpcError {
        code: INTERNAL_ERROR,
        message: msg,
        data: None,
    }
}

fn valid_request_id(id: &Value) -> bool {
    matches!(id, Value::Null | Value::String(_) | Value::Number(_))
        && serde_json::to_vec(id).is_ok_and(|encoded| encoded.len() <= MAX_REQUEST_ID_BYTES)
}

/// 分发一个 JSON-RPC 请求为响应。通知（`id` 为 null）由调用方提前拦截，不响应。
///
/// 兼容入口：按 stdio 来源处理。流式/HTTP 传输必须用 [`dispatch_with_origin`]。
pub async fn dispatch(ctx: &Context, request: &JsonRpcRequest) -> JsonRpcResponse {
    dispatch_with_origin(ctx, RequestOrigin::Stdio, request).await
}

/// 携带可信来源的分发入口。
///
/// 每次调用都是独立会话（主体恒为 `User`）；需要 `authenticate` 绑定的流式传输
/// （Unix socket / named pipe）必须自持 [`SessionAuth`] 并走 [`dispatch_with_session`]。
pub async fn dispatch_with_origin(
    ctx: &Context,
    origin: RequestOrigin,
    request: &JsonRpcRequest,
) -> JsonRpcResponse {
    let mut session = SessionAuth::new(origin);
    dispatch_with_session(ctx, origin, &mut session, request).await
}

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

/// 流式会话事件推送模式（v0.6 P2-PR1 + Phase 1c `PendingAuth` 推送门控）。
///
/// - `PendingAuth`（0）：本地流式 IPC（Unix socket / Windows named pipe）首帧完成前的待判定态；
///   抑制一切 `User` 级敏感数据推送（`MailFiltered` / `MailboxChanged` / `AccountState` /
///   `DraftStateChanged` / `TranslationProvidersChanged` / `FrontendIntentQueued` /
///   `AgentStoppingEvent` / `MenuSnapshotChanged`），确保首帧走 `bootstrapSession` 或
///   `authenticate` 的前端在降权前绝不入队或收到 `User` 级完整正文 `message/received`；
///   仅放行 `Open` 非敏感偏好通知（`preferences/locale`、`preferences/proxy`）；
/// - `Default`（1）：常规流式连接，主体已确定，按主体 capability 接收已授权事件，不接收 `menu/snapshot`；
/// - `MenuCompanion`（2）：经 `menuSubscribe` 切换后的菜单栏伴侣模式，仅接收
///   `menu/snapshot` 与 `preferences/locale`，抑制其余高噪音事件。
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionEventMode {
    PendingAuth = 0,
    Default = 1,
    MenuCompanion = 2,
}

fn event_mode_of(event_mode: &AtomicU8) -> SessionEventMode {
    match event_mode.load(Ordering::Acquire) {
        0 => SessionEventMode::PendingAuth,
        2 => SessionEventMode::MenuCompanion,
        _ => SessionEventMode::Default,
    }
}

fn is_default_event_mode(event_mode: &AtomicU8) -> bool {
    event_mode_of(event_mode) == SessionEventMode::Default
}

fn is_menu_companion_mode(event_mode: &AtomicU8) -> bool {
    event_mode_of(event_mode) == SessionEventMode::MenuCompanion
}

/// 会话级认证状态（ADR-0017 / Phase 1c）。每个连接一份，由 serve 循环持有；
/// `authenticate` / `bootstrapSession` 成功后主体不可逆绑定且连接内不可变；
/// `AUTH_REJECTED` 或任何 `bootstrapSession` 失败应答后立即关闭连接。
/// 主体存于 [`SharedPrincipal`]：推送监听器持同一句柄做投递前过滤（ADR-0018）。
pub struct SessionAuth {
    session_id: u64,
    principal: SharedPrincipal,
    event_mode: Arc<AtomicU8>,
    menu_subscriber: Option<MenuSubscriberGuard>,
    first_frame_consumed: bool,
    close_after_reply: bool,
    /// 会话输出句柄（providerRegister / translationProviderRegister 借给端点写反向请求帧）。
    outbound: Option<tokio::sync::mpsc::Sender<String>>,
    /// 出站反向调用状态：共享数字 id 分配器 + 按角色隔离的 pending 表（ADR-0021 / ADR-0050）。
    calls: Arc<crate::provider::SessionCallState>,
    /// 本连接注册的 transport provider 端点（连接关闭时按属主注销）。
    registered: Option<(String, Arc<crate::provider::ProviderEndpoint>)>,
    /// 本连接注册的 translation provider 端点（独立于 transport 角色，互不误伤）。
    registered_translation: Option<(
        String,
        Arc<crate::translation_provider::TranslationProviderEndpoint>,
    )>,
}

impl SessionAuth {
    fn new(origin: RequestOrigin) -> Self {
        // 仅同用户本地流式 IPC（UnixSocket / NamedPipe）允许首帧身份降权，
        // 故默认以 `PendingAuth` 门控敏感推送；stdio 恒为 `User`（保持被动订阅契约）。
        let initial_mode = match origin {
            RequestOrigin::UnixSocket | RequestOrigin::NamedPipe => SessionEventMode::PendingAuth,
            RequestOrigin::Stdio | RequestOrigin::Http => SessionEventMode::Default,
        };
        Self {
            session_id: NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            principal: SharedPrincipal::new(),
            event_mode: Arc::new(AtomicU8::new(initial_mode as u8)),
            menu_subscriber: None,
            first_frame_consumed: false,
            close_after_reply: false,
            outbound: None,
            calls: crate::provider::SessionCallState::new(),
            registered: None,
            registered_translation: None,
        }
    }

    pub(crate) fn session_id(&self) -> u64 {
        self.session_id
    }

    /// 消费并回报是否为本连接首帧（最外层读循环与直接 dispatch 共享同一状态，绝不可重置）。
    fn consume_first_frame(&mut self) -> bool {
        if self.first_frame_consumed {
            false
        } else {
            self.first_frame_consumed = true;
            true
        }
    }

    /// 当前会话主体的共享句柄（推送过滤用）。
    pub fn shared_principal(&self) -> SharedPrincipal {
        self.principal.clone()
    }

    /// 当前会话事件推送模式的共享句柄（推送监听器快速过滤用）。
    pub fn shared_event_mode(&self) -> Arc<AtomicU8> {
        Arc::clone(&self.event_mode)
    }

    /// 退出 `PendingAuth` 并切入 `Default` 推送模式（释放前防卫性清空所有敏感控制队列；
    /// `Ordering::Release` 与监听器的 `Ordering::Acquire` 构成 happens-before，确保监听器
    /// 一旦观察到 `Default` 必见已写入的最新主体）。
    fn activate_default_pushes_if_pending(&self, control: &ControlLane) {
        if event_mode_of(&self.event_mode) == SessionEventMode::PendingAuth {
            control.clear_sensitive_pending();
            self.event_mode
                .store(SessionEventMode::Default as u8, Ordering::Release);
        }
    }

    /// 切换为 `MenuCompanion` 推送模式并登记活跃订阅者计数（幂等；连接断开自动释放）。
    fn enter_menu_companion(&mut self, hub: &Arc<MenuSummaryHub>) {
        self.event_mode
            .store(SessionEventMode::MenuCompanion as u8, Ordering::Release);
        if self.menu_subscriber.is_none() {
            self.menu_subscriber = Some(hub.subscribe_guard());
        }
    }

    /// 当前会话主体快照。
    pub fn principal(&self) -> Principal {
        self.principal.get()
    }

    /// 应答发送后是否应关闭连接。
    pub fn close_after_reply(&self) -> bool {
        self.close_after_reply
    }

    /// serve 循环建立输出通道后挂接（反向请求帧经同一写任务出站）。
    fn attach_output(&mut self, output: tokio::sync::mpsc::Sender<String>) {
        self.outbound = Some(output);
    }

    /// providerRegister 时的出站句柄。
    fn outbound_handle(&self) -> Option<tokio::sync::mpsc::Sender<String>> {
        self.outbound.clone()
    }

    /// 入站反向请求应答的路由表。
    pub(crate) fn provider_calls(&self) -> Arc<crate::provider::SessionCallState> {
        self.calls.clone()
    }

    /// providerRegister 成功后登记端点；返回被顶替的本连接旧端点（如有）。
    fn set_registered(
        &mut self,
        plugin_id: String,
        endpoint: Arc<crate::provider::ProviderEndpoint>,
    ) -> Option<(String, Arc<crate::provider::ProviderEndpoint>)> {
        self.registered.replace((plugin_id, endpoint))
    }

    /// 连接关闭时的属主注销凭据。
    fn take_registered(
        &mut self,
    ) -> Option<(String, Arc<crate::provider::ProviderEndpoint>)> {
        self.registered.take()
    }

    /// translationProviderRegister 成功后登记翻译端点；与 transport 端点完全独立。
    fn set_registered_translation(
        &mut self,
        plugin_id: String,
        endpoint: Arc<crate::translation_provider::TranslationProviderEndpoint>,
    ) -> Option<(
        String,
        Arc<crate::translation_provider::TranslationProviderEndpoint>,
    )> {
        self.registered_translation.replace((plugin_id, endpoint))
    }

    /// 连接关闭时的翻译端点属主注销凭据。
    fn take_registered_translation(
        &mut self,
    ) -> Option<(
        String,
        Arc<crate::translation_provider::TranslationProviderEndpoint>,
    )> {
        self.registered_translation.take()
    }
}

// —— 方法级 capability enforcement（ADR-0018）——

/// 方法的主体策略。表外方法一律 `UserOnly`（fail-closed 默认：新增的用户方法
/// 自动不对插件主体开放；需要开放的必须在下表显式登记）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MethodPolicy {
    /// 任何主体可用（握手与认证面自身）。
    Open,
    /// 插件主体需声明对应 capability。
    Capability(&'static str),
    /// 仅限用户主体；插件主体永远拒绝。
    UserOnly,
}

fn method_policy(method: &str) -> MethodPolicy {
    match method {
        "authenticate" | "whoami" | "getAgentInfo" => MethodPolicy::Open,
        // Phase 1a：只读启动快照对任何主体开放入口，但每个受保护分段在 handler 内按绑定主体
        // capability 严格过滤（未授权分段彻底省略），绝不消费 OpenIntent，绝不返回代理密码。
        "getBootstrapSnapshot" => MethodPolicy::Open,
        // ADR-0048 决策 2：语言偏好不敏感，后台插件也可能要按用户语言渲染自己的文字，
        // 与 `getAgentInfo` 同级；改偏好与 setSettings / setReadingPolicy 同属应用级开关域，
        // 不新增授权词。
        "getLocalePreference" => MethodPolicy::Open,
        "setLocalePreference" => MethodPolicy::Capability("settings_write"),
        // 全局代理偏好：读配置（默认不含密码）对所有主体开放；修改与连通性测试复用既有 settings_write，
        // 不新增授权词。
        "getProxyConfig" => MethodPolicy::Open,
        "setProxyConfig" | "testProxy" => MethodPolicy::Capability("settings_write"),
        "listAccounts" | "listFolders" | "listMessageSummaries" | "listMessages"
        | "getMessage" | "searchMessages" | "searchContacts" | "getThread"
        | "getSearchIndexStatus" => {
            // 换一个检索维度不构成新的权限面：读到的是 `listMessages` 已经能读的同一批
            // 可见消息数据（ADR-0029 决策 12；ADR-0034：searchContacts 绝不读 drafts 表）。
            MethodPolicy::Capability("messages_read")
        }
        // `status` 返回版本 + 账户状态 + 落库计数。`getAgentInfo`（Open）已给版本、
        // `listAccounts`（messages_read）已给账户状态——它不比已授权的方法多暴露什么
        // （ADR-0030 决策 8）。
        "status" => MethodPolicy::Capability("messages_read"),
        // v0.6 P2-PR1：菜单栏伴侣摘要订阅，返回未读计数与最近未读摘要（无正文、无明文 OTP），
        // 与 `listMessageSummaries` 同属 `messages_read` 权限面。
        "menuSubscribe" => MethodPolicy::Capability("messages_read"),
        // ADR-0041 决策 4：「立即同步」只是提前一次本来就会发生的增量同步；按 UID 补拉一封
        // 服务器历史邮件与 `searchMessages(scope=server)` 读到的是同一批数据，落库只是缓存。
        // 两者都不改服务器状态，不构成 messages_read 之外的权限面。
        "syncMessages" | "fetchServerMessage" => MethodPolicy::Capability("messages_read"),
        // 纯读：查原信并按 ADR-0028 拼会话头返回草稿，不落库、不发信。能读原文才谈得上引用
        // 原文；投递仍要 messages_send。
        "prepareReply" => MethodPolicy::Capability("messages_read"),
        // ADR-0032 决策 4：附件字节属于同一封信的同一份内容——能读完整 HTML 原文与附件元数据的
        // 主体读它的字节不构成新的权限面。
        "readAttachment" => MethodPolicy::Capability("messages_read"),
        // ADR-0032 决策 4：远程内容策略是应用级开关，与 getSettings/setSettings 同域。
        "getReadingPolicy" => MethodPolicy::Capability("settings_read"),
        "setReadingPolicy" => MethodPolicy::Capability("settings_write"),
        // ADR-0052：收件箱扁平规则与回填预览/执行。规则读写归 settings_read/_write；
        // 预览只读收件箱摘要归 messages_read；执行回填与线程静音归 mailbox_write。
        "getInboxRules" => MethodPolicy::Capability("settings_read"),
        "setInboxRules" => MethodPolicy::Capability("settings_write"),
        "previewInboxRuleBackfill" => MethodPolicy::Capability("messages_read"),
        "applyInboxRuleBackfill" | "setThreadMuted" => MethodPolicy::Capability("mailbox_write"),
        // ADR-0034 决策 7：草稿自成一域。不并进 `messages_read`——收件箱里的信是既成事实，
        // 草稿是用户还没决定要不要发的字；也不并进 `messages_send`——能改草稿的主体可以在
        // 用户按下发送之前换掉收件人，两者谁也不包含谁。读写分词照 settings_read/_write 的形状。
        "listDrafts" | "getDraft" => MethodPolicy::Capability("drafts_read"),
        "beginAttachmentUpload"
        | "writeAttachmentUpload"
        | "finishAttachmentUpload"
        | "cancelAttachmentUpload"
        | "createDraft"
        | "updateDraft"
        | "deleteDraft" => MethodPolicy::Capability("drafts_write"),
        // M3.7 之后受管账户是发信的唯一正路，`send` 走全局 transport 反而是遗留形态。选哪个
        // 自己的账户/别名不比「能发信」更大（ADR-0030 决策 8）。
        "sendDraft" | "resolveDraftSend" | "send" | "sendFromAccount" => {
            MethodPolicy::Capability("messages_send")
        }
        "getSettings" => MethodPolicy::Capability("settings_read"),
        // 通知授权只能触发系统提示，不能授予自己权限；与 setSettings 同属应用级开关域。
        "setSettings" | "requestNotificationAuthorization" => {
            MethodPolicy::Capability("settings_write")
        }
        "getNotificationStatus" => MethodPolicy::Capability("notifications_read"),
        // M4.5-G01（ADR-0030 决策 4）：信箱状态写回自己一个词。并进 messages_read 会让任何
        // 可读主体删用户的邮件，并进 messages_send 是投递域——ADR-0027 决策 9 的判断成立，
        // 缺的只是它自己的词。
        "markMessages" | "moveMessages" | "deleteMessages" | "listPendingOps"
        | "resolvePendingOp" | "unsubscribeMessage" => MethodPolicy::Capability("mailbox_write"),
        // 受托管理面（ADR-0030 决策 4/5）：仅前端 manifest 可声明，external plugin 词表不含
        // 它们——后台插件没有理由改账户配置，更没有理由装下一个插件。
        "listAccountProfiles" | "probeAccount" | "createAccount" | "updateAccount"
        | "setAccountEnabled" | "removeAccount" | "oauthStart" | "oauthStatus" | "oauthCancel" => {
            MethodPolicy::Capability("accounts_manage")
        }
        // ADR-0042：服务商自动发现是添加账户向导的一步；可选的公网探测只在调用方显式
        // `allow_network = true` 时发生，且受域名公网校验约束。与 probeAccount 同域。
        "discoverEmailProvider" | "listEmailPresets" => {
            MethodPolicy::Capability("accounts_manage")
        }
        "listAddresses" | "createAddress" | "updateAddress" | "removeAddress" => {
            MethodPolicy::Capability("addresses_manage")
        }
        "listExternalPlugins" | "openExternalPluginUi" | "commitPluginInstall" | "removePlugin"
        | "rollbackPlugin" | "setPluginEnabled" | "refreshPlugins"
        | "getPluginInstallRoot" | "previewPluginPackage" | "setDefaultFrontend"
        | "listTranslationProviders" => {
            MethodPolicy::Capability("plugins_manage")
        }
        "listFrontends" | "claimNextOpenIntent" | "openFrontend" => {
            MethodPolicy::Capability("frontend_open")
        }
        // M4-05（ADR-0021）：transport provider 服务注册。仅 external manifest
        // 可声明该词；frontend route 翻译表不含它，前端主体天然拿不到。
        // User 主体在 handler 内显式拒绝（注册是插件主体的动作）。
        "providerRegister" => MethodPolicy::Capability("transport_provider"),
        // ADR-0050：外部翻译 provider 注册/调用/取消/探测。
        // 除下述 capability 门控外，handler 进一步收紧来源（同 UID 流式 IPC）与主体（受托 Studio / 已启用 Plugin）。
        "translationProviderRegister" => MethodPolicy::Capability("translation_provider"),
        "invokeTranslation" | "cancelTranslation" => MethodPolicy::Capability("messages_read"),
        "testTranslationProvider" => MethodPolicy::Capability("settings_read"),
        // 提权防线（ADR-0018 决策 1，ADR-0030 决策 6 保留并加强）：持有一份凭证的主体不得
        // 铸造凭证，否则声明上限可以自己给自己改。ADR-0039 另保留原生恢复维护例外。
        // v0.6 P2-PR1：`getMenuOtpCode` 按需提取明文一次性验证码，严格限定用户主体（拒绝 Plugin/Frontend）。
        // Phase 1c：`bootstrapSession` 仅限未降权 User 主体在同用户流式 IPC 首帧发起单向降权；
        // 已降权主体再次调用一律 `-32016` 拒绝并关闭连接。
        "bootstrapSession" | "revealPluginToken" | "repairBuiltinFrontend"
        | "resyncBuiltinFrontend" | "stopManagedAgent" | "getMenuOtpCode" => MethodPolicy::UserOnly,
        // fail-closed 默认：未登记的方法对插件主体一律拒绝。
        _ => MethodPolicy::UserOnly,
    }
}

/// 服务端推送所需的 capability（ADR-0018 §3）：邮件与账户事件同属
/// `messages_read` 域（与 listAccounts/listMessages 一致）。
const EVENT_CAPABILITY: &str = "messages_read";

/// 主体是否持有某 capability。User 恒真；插件查 manifest 原词表；
/// 前端经 route 翻译表；**id 不在册 → 空表**（fail-closed）。
fn principal_has_capability(ctx: &Context, principal: &Principal, capability: &str) -> bool {
    match principal {
        Principal::User => true,
        Principal::Plugin(id) => ctx
            .get::<crate::external::ExternalPluginManager>()
            .and_then(|manager| manager.capabilities_of(id))
            .is_some_and(|caps| caps.iter().any(|cap| cap == capability)),
        Principal::Frontend(id) => ctx
            .get::<crate::frontend::FrontendBroker>()
            .and_then(|broker| broker.api_capabilities_of(id))
            .is_some_and(|caps| caps.contains(&capability)),
    }
}

/// dispatch 前置授权检查。User 主体直接放行；插件主体按策略表判定，
/// 拒绝记入身份缝计数并返回 -32016（连接不断开）。
fn ensure_principal_allowed(
    ctx: &Context,
    session: &SessionAuth,
    method: &str,
) -> Result<(), JsonRpcError> {
    let principal = session.principal();
    if matches!(principal, Principal::User) {
        return Ok(());
    }
    let denial = |missing: String| -> JsonRpcError {
        if let Some(seam) = ctx.get::<IdentitySeam>() {
            seam.record_denial(&principal.as_str());
        }
        eprintln!(
            "[maild/auth] 拒绝 {} 调用 {}（{}）",
            principal.as_str(),
            method,
            missing
        );
        JsonRpcError {
            code: METHOD_NOT_PERMITTED,
            message: format!("插件主体无权调用 {method}：{missing}"),
            data: None,
        }
    };
    match method_policy(method) {
        MethodPolicy::Open => Ok(()),
        MethodPolicy::UserOnly => Err(denial("该方法仅限用户主体".into())),
        MethodPolicy::Capability(capability) => {
            if principal_has_capability(ctx, &principal, capability) {
                Ok(())
            } else {
                Err(denial(format!("缺少 capability {capability}")))
            }
        }
    }
}

/// 流式传输的分发入口：会话状态由调用方持有，跨请求保持绑定。
pub async fn dispatch_with_session(
    ctx: &Context,
    origin: RequestOrigin,
    session: &mut SessionAuth,
    request: &JsonRpcRequest,
) -> JsonRpcResponse {
    dispatch_response_with_session(ctx, origin, session, request)
        .await
        .into_json_rpc_response()
}

async fn dispatch_response_with_session(
    ctx: &Context,
    origin: RequestOrigin,
    session: &mut SessionAuth,
    request: &JsonRpcRequest,
) -> DispatchResponse {
    let is_first_frame = session.consume_first_frame();
    if request.method == "bootstrapSession" {
        return bootstrap_session_rpc(ctx, origin, session, None, request, is_first_frame).await;
    }
    if request.jsonrpc != "2.0"
        || request.method.is_empty()
        || !matches!(
            request.params,
            Value::Null | Value::Array(_) | Value::Object(_)
        )
        || !valid_request_id(&request.id)
    {
        return DispatchResponse::err(
            Value::Null,
            JsonRpcError {
                code: INVALID_REQUEST,
                message: "invalid JSON-RPC 2.0 request".into(),
                data: None,
            },
        );
    }
    // 方法级授权（ADR-0018）：先于参数与依赖校验——无权的主体连参数都不必给。
    if let Err(error) = ensure_principal_allowed(ctx, session, &request.method) {
        return DispatchResponse::err(request.id.clone(), error);
    }
    if matches!(request.method.as_str(), "send" | "sendFromAccount")
        && request
            .params
            .get("attachments")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().any(|v| v.get("upload_id").is_some()))
        && !principal_has_capability(ctx, &session.principal(), "drafts_read")
    {
        return DispatchResponse::err(
            request.id.clone(),
            JsonRpcError {
                code: METHOD_NOT_PERMITTED,
                message: "发送草稿附件还需 drafts_read".into(),
                data: None,
            },
        );
    }
    if matches!(request.method.as_str(), "sendDraft" | "resolveDraftSend")
        && (!principal_has_capability(ctx, &session.principal(), "drafts_read")
            || !principal_has_capability(ctx, &session.principal(), "drafts_write"))
    {
        return DispatchResponse::err(
            request.id.clone(),
            JsonRpcError {
                code: METHOD_NOT_PERMITTED,
                message: "发送草稿需要 drafts_read/drafts_write/messages_send".into(),
                data: None,
            },
        );
    }
    if matches!(
        request.method.as_str(),
        "listPendingOps" | "resolvePendingOp"
    ) && request.params.get("summary_only").and_then(Value::as_bool) == Some(true)
        && !principal_has_capability(ctx, &session.principal(), "messages_read")
    {
        if let Some(seam) = ctx.get::<IdentitySeam>() {
            seam.record_denial(&session.principal().as_str());
        }
        return DispatchResponse::err(
            request.id.clone(),
            JsonRpcError {
                code: METHOD_NOT_PERMITTED,
                message: "活动邮件摘要还需 messages_read".into(),
                data: None,
            },
        );
    }
    // 热路径强类型直接序列化：跳过 `serde_json::Value` DOM 树构造，直接编码为线协议字节。
    match request.method.as_str() {
        "getMessage" => {
            return match get_message_typed(ctx, &request.params).await {
                Ok(payload) => DispatchResponse::ok_direct(
                    request.id.clone(),
                    DirectResult::MessageDetail(Box::new(payload)),
                ),
                Err(error) => DispatchResponse::err(request.id.clone(), error),
            };
        }
        "listMessageSummaries" => {
            return match list_message_summaries_typed(ctx, &request.params).await {
                Ok(payload) => DispatchResponse::ok_direct(
                    request.id.clone(),
                    DirectResult::SummaryPage(payload),
                ),
                Err(error) => DispatchResponse::err(request.id.clone(), error),
            };
        }
        "getBootstrapSnapshot" => {
            return match get_bootstrap_snapshot_typed(ctx, session.principal(), &request.params)
                .await
            {
                Ok(payload) => DispatchResponse::ok_direct(
                    request.id.clone(),
                    DirectResult::BootstrapSnapshot(Box::new(payload)),
                ),
                Err(error) => DispatchResponse::err(request.id.clone(), error),
            };
        }
        _ => {}
    }
    let result = match request.method.as_str() {
        "authenticate" => {
            authenticate_session(ctx, origin, session, &request.params, request.id.is_null())
        }
        "whoami" => whoami_session(session, &request.params).await,
        "revealPluginToken" => reveal_plugin_token(ctx, origin, &request.params).await,
        "status" => status(ctx, &request.params).await,
        "menuSubscribe" => menu_subscribe(ctx, session, &request.params).await,
        "getMenuOtpCode" => get_menu_otp_code(ctx, &request.params).await,
        "syncMessages" => sync_messages(ctx, &request.params).await,
        "fetchServerMessage" => fetch_server_message(ctx, &request.params).await,
        "discoverEmailProvider" => discover_email_provider(ctx, &request.params).await,
        "listEmailPresets" => list_email_presets(&request.params),
        "listAccounts" => list_accounts(ctx).await,
        "listFolders" => list_folders(ctx, &request.params).await,
        "listMessages" => list_messages(ctx, &request.params).await,
        "readAttachment" => read_attachment(ctx, &request.params).await,
        "getReadingPolicy" => get_reading_policy(ctx).await,
        "setReadingPolicy" => set_reading_policy(ctx, &request.params).await,
        "getInboxRules" => get_inbox_rules(ctx, &request.params).await,
        "setInboxRules" => set_inbox_rules(ctx, &request.params).await,
        "previewInboxRuleBackfill" => preview_inbox_rule_backfill(ctx, &request.params).await,
        "applyInboxRuleBackfill" => apply_inbox_rule_backfill(ctx, &request.params).await,
        "setThreadMuted" => set_thread_muted(ctx, &request.params).await,
        "getLocalePreference" => get_locale_preference(ctx, &request.params).await,
        "setLocalePreference" => set_locale_preference(ctx, &request.params).await,
        "getProxyConfig" => get_proxy_config(ctx, origin, &request.params).await,
        "setProxyConfig" => set_proxy_config(ctx, &request.params).await,
        "testProxy" => test_proxy(ctx, &request.params).await,
        "searchMessages" => search_messages(ctx, &request.params).await,
        "searchContacts" => search_contacts(ctx, &request.params).await,
        "getThread" => get_thread(ctx, &request.params).await,
        "getSearchIndexStatus" => search_index_status(ctx, &request.params).await,
        "markMessages" => mark_messages(ctx, &request.params).await,
        "moveMessages" => move_messages(ctx, &request.params).await,
        "deleteMessages" => delete_messages(ctx, &request.params).await,
        "listPendingOps" => list_pending_ops(ctx, &request.params).await,
        "resolvePendingOp" => resolve_pending_op(ctx, &request.params).await,
        "unsubscribeMessage" => unsubscribe_message(ctx, &request.params).await,
        "send" => send(ctx, &request.params).await,
        "getSettings" => get_settings(ctx).await,
        "setSettings" => set_settings(ctx, &request.params).await,
        "getNotificationStatus" => notification_status(ctx, &request.params).await,
        "requestNotificationAuthorization" => {
            request_notification_authorization(ctx, &request.params).await
        }
        "claimNextOpenIntent" => claim_next_open_intent(ctx, session, &request.params).await,
        "listFrontends" => list_frontends(ctx, &request.params).await,
        "listExternalPlugins" => list_external_plugins(ctx, &request.params).await,
        "openExternalPluginUi" => open_external_plugin_ui(ctx, &request.params).await,
        "openFrontend" => open_frontend(ctx, &request.params).await,
        "getAgentInfo" => get_agent_info(&request.params).await,
        "getPluginInstallRoot" => plugin_install_root(ctx, &request.params).await,
        "previewPluginPackage" => preview_plugin_package(ctx, &request.params).await,
        "setDefaultFrontend" => set_default_frontend(ctx, &request.params).await,
        "repairBuiltinFrontend" => repair_builtin_frontend(ctx, origin, &request.params).await,
        "resyncBuiltinFrontend" => resync_builtin_frontend(ctx, origin, &request.params).await,
        "stopManagedAgent" => stop_managed_agent(ctx, origin, &request.params),
        "commitPluginInstall" => commit_plugin_install(ctx, &request.params).await,
        "removePlugin" => remove_plugin(ctx, &request.params).await,
        "rollbackPlugin" => rollback_plugin(ctx, &request.params).await,
        "setPluginEnabled" => set_plugin_enabled(ctx, &request.params).await,
        "refreshPlugins" => refresh_plugins(ctx, &request.params).await,
        "listAccountProfiles" => list_account_profiles(ctx, &request.params).await,
        "oauthStart" => oauth_start_rpc(ctx, origin, session, &request.params).await,
        "oauthStatus" => oauth_status_rpc(ctx, origin, session, &request.params).await,
        "oauthCancel" => oauth_cancel_rpc(ctx, origin, session, &request.params).await,
        "probeAccount" => probe_account_rpc(ctx, origin, session, &request.params).await,
        "createAccount" => create_account_rpc(ctx, origin, session, &request.params).await,
        "updateAccount" => update_account_rpc(ctx, origin, session, &request.params).await,
        "setAccountEnabled" => set_account_enabled_rpc(ctx, &request.params).await,
        "removeAccount" => remove_account_rpc(ctx, &request.params).await,
        "sendFromAccount" => send_from_account_rpc(ctx, &request.params).await,
        "prepareReply" => prepare_reply(ctx, &request.params).await,
        "listDrafts" => list_drafts(ctx, &request.params).await,
        "getDraft" => get_draft(ctx, &request.params).await,
        "createDraft" => create_draft(ctx, &request.params).await,
        "sendDraft" => send_draft(ctx, &request.params, false).await,
        "resolveDraftSend" => send_draft(ctx, &request.params, true).await,
        "updateDraft" => update_draft(ctx, &request.params).await,
        "beginAttachmentUpload"
        | "writeAttachmentUpload"
        | "finishAttachmentUpload"
        | "cancelAttachmentUpload" => {
            attachment_upload(ctx, session, &request.method, &request.params).await
        }
        "deleteDraft" => delete_draft(ctx, &request.params).await,
        "listAddresses" => list_addresses_rpc(ctx, &request.params).await,
        "createAddress" => create_address_rpc(ctx, &request.params).await,
        "updateAddress" => update_address_rpc(ctx, &request.params).await,
        "removeAddress" => remove_address_rpc(ctx, &request.params).await,
        "providerRegister" => provider_register(ctx, origin, session, &request.params).await,
        "translationProviderRegister" => {
            translation_provider_register(ctx, origin, session, &request.params).await
        }
        "listTranslationProviders" => list_translation_providers(ctx, &request.params).await,
        "invokeTranslation" => invoke_translation_rpc(ctx, origin, session, &request.params).await,
        "cancelTranslation" => cancel_translation_rpc(ctx, origin, session, &request.params).await,
        "testTranslationProvider" => {
            test_translation_provider_rpc(ctx, origin, session, &request.params).await
        }
        _ => Err(JsonRpcError {
            code: METHOD_NOT_FOUND,
            message: format!("method not found: {}", request.method),
            data: None,
        }),
    };
    DispatchResponse::Value(match result {
        Ok(v) => JsonRpcResponse::ok(request.id.clone(), v),
        Err(e) => JsonRpcResponse::err(request.id.clone(), e),
    })
}

fn parse_request(frame: &[u8]) -> Result<JsonRpcRequest, Box<JsonRpcResponse>> {
    let value = serde_json::from_slice::<Value>(frame).map_err(|e| {
        Box::new(JsonRpcResponse::err(
            Value::Null,
            JsonRpcError {
                code: PARSE_ERROR,
                message: format!("parse error: {e}"),
                data: None,
            },
        ))
    })?;
    let id = value
        .as_object()
        .and_then(|object| object.get("id"))
        .filter(|id| valid_request_id(id))
        .cloned()
        .unwrap_or(Value::Null);
    let valid = value
        .as_object()
        .map(|object| {
            object.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
                && object
                    .get("method")
                    .and_then(Value::as_str)
                    .is_some_and(|method| !method.is_empty())
                && object
                    .get("params")
                    .is_none_or(|params| matches!(params, Value::Array(_) | Value::Object(_)))
                && object.get("id").is_none_or(valid_request_id)
        })
        .unwrap_or(false);
    if !valid {
        return Err(Box::new(JsonRpcResponse::err(
            id,
            JsonRpcError {
                code: INVALID_REQUEST,
                message: "invalid JSON-RPC 2.0 request".into(),
                data: None,
            },
        )));
    }
    serde_json::from_value(value).map_err(|_| {
        Box::new(JsonRpcResponse::err(
            id,
            JsonRpcError {
                code: INVALID_REQUEST,
                message: "invalid JSON-RPC 2.0 request".into(),
                data: None,
            },
        ))
    })
}

/// `status`：守护进程版本 + 账户状态 + 落库消息数。
///
/// ADR-0041 决策 6 的观测面以 additive `runtime` 对象附加：既有三个字段逐字不变。
/// 默认 `include_runtime = true`（兼容 `maildctl` 与既有调用方）；显式传
/// `{"include_runtime": false}` 时跳过 `store.storage_metrics()`（避免冷启动全扫
/// `attachments` BLOB 列及重复计数）并省略 `runtime`。
async fn status(ctx: &Context, params: &Value) -> HandlerResult {
    let include_runtime = match params {
        Value::Null => true,
        Value::Object(object) => {
            if object.keys().any(|key| key != "include_runtime") {
                return Err(invalid_params("未知 status 参数"));
            }
            match object.get("include_runtime") {
                None | Some(Value::Null) => true,
                Some(Value::Bool(value)) => *value,
                Some(_) => return Err(invalid_params("`include_runtime` 必须是布尔值")),
            }
        }
        _ => return Err(invalid_params("status 参数必须是对象")),
    };
    if !include_runtime {
        let message_count = match ctx.get::<Store>() {
            Some(store) => tokio::task::spawn_blocking(move || store.count().unwrap_or(0))
                .await
                .unwrap_or(0),
            None => 0,
        };
        return Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "accounts": account_states(ctx),
            "message_count": message_count,
        }));
    }
    let (message_count, metrics) = match ctx.get::<Store>() {
        Some(store) => tokio::task::spawn_blocking(move || {
            (store.count().unwrap_or(0), Some(store.storage_metrics()))
        })
        .await
        .unwrap_or((0, None)),
        None => (0, None),
    };
    let (rss_bytes, phys_footprint_bytes) = match crate::daemon::current_process_memory_bytes() {
        Some((rss, footprint)) => (Some(rss), footprint),
        None => (None, None),
    };
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "accounts": account_states(ctx),
        "message_count": message_count,
        "runtime": {
            "rss_bytes": rss_bytes,
            "phys_footprint_bytes": phys_footprint_bytes,
            "store_db_bytes": metrics.as_ref().map(|m| m.db_bytes),
            "store_wal_bytes": metrics.as_ref().map(|m| m.wal_bytes),
            "stored_messages": metrics.as_ref().map(|m| m.message_count),
            "stored_attachment_bytes": metrics.as_ref().map(|m| m.stored_attachment_bytes),
        },
    }))
}

/// 按名字找一个当前在线循环里的账户句柄（`Accounts` 只含启用账户）。
fn receive_for(ctx: &Context, account: &str) -> Option<crate::receive::Receive> {
    ctx.get::<Accounts>().and_then(|accounts| {
        accounts
            .snapshot()
            .into_iter()
            .find(|(name, _, _)| name == account)
            .map(|(_, _, receive)| receive)
    })
}

/// `syncMessages`：唤醒收信循环立即跑一轮增量同步（ADR-0041 决策 4）。
///
/// 默认只敲门；`track` 为指定账户返回可查询的同步 ID，可选 `folder`。
async fn sync_messages(ctx: &Context, params: &Value) -> HandlerResult {
    let (account, folder, track, sync_id) = match params {
        Value::Null => (None, None, false, None),
        Value::Object(object) => {
            if object
                .keys()
                .any(|key| !["account", "folder", "track", "sync_id"].contains(&key.as_str()))
            {
                return Err(invalid_params("未知同步参数"));
            }
            let folder = optional_account(object, "folder")?;
            let track = match object.get("track") {
                None => false,
                Some(Value::Bool(track)) => *track,
                _ => return Err(invalid_params("`track` 必须是布尔值")),
            };
            let sync_id = object
                .get("sync_id")
                .map(|value| {
                    value
                        .as_u64()
                        .filter(|id| *id > 0)
                        .ok_or_else(|| invalid_params("`sync_id` 必须是正整数"))
                })
                .transpose()?;
            (optional_account(object, "account")?, folder, track, sync_id)
        }
        _ => return Err(invalid_params("参数必须是对象")),
    };
    if track || folder.is_some() || sync_id.is_some() {
        if folder
            .as_ref()
            .is_some_and(|name| !track || name.len() > MAX_FOLDER_NAME_BYTES)
            || (track && sync_id.is_some())
        {
            return Err(invalid_params("同步参数组合无效"));
        }
        let account = account.ok_or_else(|| invalid_params("必须指定账户"))?;
        let receive =
            receive_for(ctx, &account).ok_or_else(|| invalid_params("账户不存在或未启用"))?;
        if let Some(id) = sync_id {
            let done = receive.manual_sync_done(id).map_err(internal)?;
            return Ok(json!({ "done": done }));
        }
        if let Some(manager) = ctx.get::<crate::accounts::AccountManager>() {
            manager.user_retry();
        }
        let id = receive.start_manual_sync(folder).map_err(internal)?;
        return Ok(json!({ "sync_id": id }));
    }
    if let Some(manager) = ctx.get::<crate::accounts::AccountManager>() {
        manager.user_retry();
    }
    let entries = ctx
        .get::<Accounts>()
        .map(|accounts| accounts.snapshot())
        .unwrap_or_default();
    let targets: Vec<_> = entries
        .into_iter()
        .filter(|(name, _, _)| account.as_ref().is_none_or(|wanted| wanted == name))
        .collect();
    if account.is_some() && targets.is_empty() {
        return Err(invalid_params("账户不存在或未启用"));
    }
    let mut triggered = Vec::with_capacity(targets.len());
    let mut online_count = 0usize;
    for (name, _, receive) in targets {
        receive.trigger_sync();
        if receive.is_online() {
            online_count += 1;
        }
        triggered.push(name);
    }
    Ok(json!({ "triggered": triggered, "online_count": online_count }))
}

/// `fetchServerMessage`：本地有就直接返回；没有就在该账户的收信连接上按 UID 拉回并落库
/// （ADR-0041 决策 4）。服务器上也没有 → `-32002`。返回形状与 `getMessage` 一致。
async fn fetch_server_message(ctx: &Context, params: &Value) -> HandlerResult {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    if object
        .keys()
        .any(|key| !["account", "folder", "uid"].contains(&key.as_str()))
    {
        return Err(invalid_params("参数只能包含 `account`、`folder` 和 `uid`"));
    }
    let text = |key: &str, max: usize| -> Result<String, JsonRpcError> {
        object
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= max)
            .map(str::to_owned)
            .ok_or_else(|| invalid_params(&format!("`{key}` 必须是非空字符串")))
    };
    let account = text("account", 256)?;
    let folder = text("folder", MAX_FOLDER_NAME_BYTES)?;
    let uid = text("uid", 10)?;
    let uid_num = uid
        .parse::<u32>()
        .ok()
        .filter(|value| *value > 0 && value.to_string() == uid)
        .ok_or_else(|| invalid_params("`uid` 必须是正整数"))?;
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;

    let lookup = || {
        let store = store.clone();
        let (account, folder, uid) = (account.clone(), folder.clone(), uid.clone());
        tokio::task::spawn_blocking(move || store.get_message(&account, Some(&folder), &uid))
    };
    let local = lookup()
        .await
        .map_err(|error| internal(format!("查询任务失败: {error}")))?
        .map_err(|error| internal(format!("查询失败: {error}")))?;
    let message = match local {
        Some(message) => message,
        None => {
            let receive = receive_for(ctx, &account)
                .ok_or_else(|| invalid_params("账户不存在或未启用"))?;
            let fetched = receive
                .fetch_message_by_uid(&folder, uid_num)
                .await
                .map_err(|detail| JsonRpcError {
                    code: SERVICE_UNAVAILABLE,
                    message: detail,
                    data: None,
                })?
                .ok_or_else(|| JsonRpcError {
                    code: MESSAGE_NOT_FOUND,
                    message: "message not found".into(),
                    data: None,
                })?;
            // 落库后的那份才带 thread_id/folder 规范名等派生字段；读不回来就用拉回的原件。
            let stored = lookup()
                .await
                .ok()
                .and_then(Result::ok)
                .flatten()
                .unwrap_or(fetched);
            emit_mailbox_changed(
                ctx,
                "folder",
                Some(stored.account.clone()),
                (!stored.folder.is_empty()).then(|| stored.folder.clone()),
            );
            stored
        }
    };
    let unsubscribe = {
        let store = store.clone();
        let msg_ref = message.clone();
        tokio::task::spawn_blocking(move || load_unsubscribe_view(&store, &msg_ref))
            .await
            .map_err(|e| internal(format!("查询任务失败: {e}")))?
            .map_err(|e| internal(format!("查询失败: {e}")))?
    };
    let remote_content = ctx
        .get::<ReadingPolicy>()
        .map(|policy| policy.decide(&message.sender))
        .unwrap_or(RemoteContentDecision::FALLBACK);
    build_message_detail_payload(message, remote_content, unsubscribe)
}

/// `discoverEmailProvider`：添加账户向导的服务商识别（ADR-0042）。
///
/// 本地知识库优先、零网络；`allow_network = true` 才做有界的公网可达性探测。`input`
/// 为空串时返回预设卡片列表（与 `listEmailPresets` 相同）。
async fn discover_email_provider(ctx: &Context, params: &Value) -> HandlerResult {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    if object
        .keys()
        .any(|key| key != "input" && key != "allow_network")
    {
        return Err(invalid_params("参数只能包含 `input` 和 `allow_network`"));
    }
    let input = match object.get("input") {
        Some(Value::String(value)) if value.len() <= 320 => value.trim().to_owned(),
        _ => return Err(invalid_params("`input` 必须是不超过 320 字节的字符串")),
    };
    let allow_network = match object.get("allow_network") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(invalid_params("`allow_network` 必须是布尔")),
    };
    if input.is_empty() {
        return Ok(json!({ "presets": crate::autodiscover::list_presets() }));
    }
    let proxy = ctx.get::<ProxyService>().map(|service| {
        service.connector_with_context(maild_proxy::ProxyContextDefaults::mail())
    });
    let discovery =
        crate::autodiscover::discover_provider_with_proxy(&input, allow_network, proxy.as_ref())
            .await
            .map_err(|detail| invalid_params(&detail))?;
    serde_json::to_value(discovery).map_err(|error| internal(format!("序列化失败: {error}")))
}

/// `listEmailPresets`：常用服务商预设卡片（纯本地数据）。
fn list_email_presets(params: &Value) -> HandlerResult {
    require_empty_params(params)?;
    Ok(json!({ "presets": crate::autodiscover::list_presets() }))
}

fn build_agent_info_payload() -> AgentInfoPayload {
    AgentInfoPayload {
        version: env!("CARGO_PKG_VERSION"),
        protocol_version: maild_client::PROTOCOL_VERSION,
        pid: std::process::id(),
        started_at: started_at_epoch_millis(),
        // 打包脚本注入 MAILD_BUILD_REV 时才出现；开发构建省略。
        build_rev: option_env!("MAILD_BUILD_REV"),
        executable_path: std::env::current_exe()
            .ok()
            .map(|path| path.to_string_lossy().into_owned()),
    }
}

/// 内核身份与协议代数（ADR-0016）。判定只依据 `protocol_version`；其余字段仅诊断展示，
/// 客户端不得让其参与逻辑。方法名是全新的：旧内核的 -32601 应答本身就是遗留判定信号。
async fn get_agent_info(params: &Value) -> HandlerResult {
    require_empty_params(params)?;
    serde_json::to_value(build_agent_info_payload())
        .map_err(|error| internal(format!("agentInfo 序列化失败: {error}")))
}

/// 进程级启动时刻（epoch 毫秒）。api 插件装配时初始化；测试环境回退为首次查询时刻。
fn started_at_epoch_millis() -> u64 {
    static STARTED_AT: OnceLock<SystemTime> = OnceLock::new();
    let started = STARTED_AT.get_or_init(SystemTime::now);
    started
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn require_empty_params(params: &Value) -> Result<(), JsonRpcError> {
    match params {
        Value::Null => Ok(()),
        Value::Object(object) if object.is_empty() => Ok(()),
        _ => Err(invalid_params("参数必须为空对象")),
    }
}

/// 查询系统通知授权；只刷新 settings，不会触发授权界面。
async fn notification_status(ctx: &Context, params: &Value) -> HandlerResult {
    require_empty_params(params)?;
    let notifier = ctx.get::<Notifier>().ok_or_else(|| unavailable("notify"))?;
    let status = tokio::task::spawn_blocking(move || {
        notifier
            .refresh_status()
            .unwrap_or_else(|_| notifier.status())
    })
    .await
    .map_err(|_| internal("通知状态任务失败".into()))?;
    serde_json::to_value(status).map_err(|_| internal("通知状态序列化失败".into()))
}

/// 显式请求系统通知授权；只有 not_determined 会调用系统授权 API。
async fn request_notification_authorization(ctx: &Context, params: &Value) -> HandlerResult {
    require_empty_params(params)?;
    let notifier = ctx.get::<Notifier>().ok_or_else(|| unavailable("notify"))?;
    let status = tokio::task::spawn_blocking(move || notifier.request_authorization())
        .await
        .map_err(|_| internal("通知授权任务失败".into()))?
        .map_err(|_| internal("通知授权请求失败".into()))?;
    if status.availability != NotificationAvailability::Available {
        return Err(unavailable("macos notification identity"));
    }
    serde_json::to_value(status).map_err(|_| internal("通知状态序列化失败".into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimOpenIntentParams {
    frontend: String,
}

/// Claim one bounded navigation intent. Authentication stays at the local API transport layer.
async fn claim_next_open_intent(
    ctx: &Context,
    session: &SessionAuth,
    params: &Value,
) -> HandlerResult {
    let params: ClaimOpenIntentParams =
        serde_json::from_value(params.clone()).map_err(|_| invalid_params("frontend 参数无效"))?;
    // ADR-0031 决策 8：前端主体隐含 frontend_open，但只能消费排给自己的导航意图——
    // 替别的前端 claim 等于把用户的一次点击吞掉。user 与插件主体沿用 ADR-0014 的同信任域语义。
    if let Principal::Frontend(id) = session.principal() {
        if id != params.frontend {
            return Err(invalid_params("前端主体只能 claim 自己的 intent"));
        }
    }
    let broker = ctx
        .get::<crate::frontend::FrontendBroker>()
        .ok_or_else(|| unavailable("frontend"))?;
    let intent = broker
        .claim(&params.frontend)
        .map_err(|_| invalid_params("frontend 参数无效"))?;
    serde_json::to_value(maild_client::OpenIntentResult { intent })
        .map_err(|_| internal("前端意图序列化失败".into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenFrontendParams {
    #[serde(default)]
    frontend: Option<String>,
    intent: maild_client::OpenIntent,
}

async fn list_frontends(ctx: &Context, params: &Value) -> HandlerResult {
    require_empty_params(params)?;
    let broker = ctx
        .get::<crate::frontend::FrontendBroker>()
        .ok_or_else(|| unavailable("frontend"))?;
    serde_json::to_value(broker.frontends(ctx.get::<IdentitySeam>().as_deref()))
        .map_err(|_| internal("frontend 清单序列化失败".into()))
}

async fn list_external_plugins(ctx: &Context, params: &Value) -> HandlerResult {
    require_empty_params(params)?;
    let manager = ctx
        .get::<crate::external::ExternalPluginManager>()
        .ok_or_else(|| unavailable("external"))?;
    serde_json::to_value(manager.status(
        ctx.get::<IdentitySeam>().as_deref(),
        ctx.get::<crate::provider::ProviderRegistry>().as_deref(),
    ))
        .map_err(|_| internal("external 插件状态序列化失败".into()))
}

async fn open_external_plugin_ui(ctx: &Context, params: &Value) -> HandlerResult {
    let params: PluginIdParams = serde_json::from_value(params.clone())
        .map_err(|_| invalid_params("openExternalPluginUi 参数无效"))?;
    if params.kind.is_some() {
        return Err(invalid_params("openExternalPluginUi 不接受 kind"));
    }
    let manager = ctx
        .get::<crate::external::ExternalPluginManager>()
        .ok_or_else(|| unavailable("external"))?;
    serde_json::to_value(manager.open_ui(&params.id).map_err(transaction_error)?)
        .map_err(|_| internal("插件界面启动结果序列化失败".into()))
}

/// Submit a typed navigation request. Local transport authentication is the caller boundary.
async fn open_frontend(ctx: &Context, params: &Value) -> HandlerResult {
    let params: OpenFrontendParams =
        serde_json::from_value(params.clone()).map_err(|_| invalid_params("intent 参数无效"))?;
    let broker = ctx
        .get::<crate::frontend::FrontendBroker>()
        .ok_or_else(|| unavailable("frontend"))?;
    let activation_requested = broker
        .open_for(params.frontend.as_deref(), params.intent)
        .map_err(|_| invalid_params("frontend 或 intent 参数无效"))?;
    serde_json::to_value(maild_client::OpenFrontendResult {
        queued: true,
        activation_requested,
    })
    .map_err(|_| internal("前端激活结果序列化失败".into()))
}

/// `listAccounts`：账户名 + 连接状态列表。
async fn list_accounts(ctx: &Context) -> HandlerResult {
    Ok(json!({ "accounts": account_states(ctx) }))
}

/// 账户状态列表（无账户 → 空数组）。
fn account_states_typed(ctx: &Context) -> Vec<AccountStateInfo> {
    match ctx.get::<Accounts>() {
        Some(accounts) => accounts
            .snapshot()
            .iter()
            .map(|(_, _, rx)| rx.state())
            .collect(),
        None => Vec::new(),
    }
}

fn account_states(ctx: &Context) -> Vec<Value> {
    account_states_typed(ctx)
        .into_iter()
        .map(|state| serde_json::to_value(state).unwrap_or(Value::Null))
        .collect()
}

/// `listMessages`：分页（`limit` 默认 50 上限 500，`offset` 默认 0，最近在前）。
async fn list_messages(ctx: &Context, params: &Value) -> HandlerResult {
    let object = match params {
        Value::Null => None,
        Value::Object(object) => Some(object),
        _ => return Err(invalid_params("参数必须是对象")),
    };
    if object.is_some_and(|object| object.keys().any(|key| key != "limit" && key != "offset")) {
        return Err(invalid_params("参数只能包含 `limit` 和 `offset`"));
    }
    let limit = match object.and_then(|object| object.get("limit")) {
        None => 50,
        Some(value) => value
            .as_u64()
            .filter(|limit| (1..=500).contains(limit))
            .ok_or_else(|| invalid_params("`limit` 必须是 1 到 500 的整数"))?,
    } as usize;
    let offset = match object.and_then(|object| object.get("offset")) {
        None => 0,
        Some(value) => value
            .as_u64()
            .ok_or_else(|| invalid_params("`offset` 必须是非负整数"))?,
    };
    let offset = usize::try_from(offset)
        .ok()
        .filter(|v| *v <= i64::MAX as usize)
        .ok_or_else(|| invalid_params("`offset` 过大"))?;
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let (messages, total) = tokio::task::spawn_blocking(move || {
        let messages = store.list_messages(limit, offset)?;
        let total = store.count()?;
        Ok::<_, rusqlite::Error>((messages, total))
    })
    .await
    .map_err(|e| internal(format!("查询任务失败: {e}")))?
    .map_err(|e| internal(format!("查询失败: {e}")))?;
    Ok(json!({ "messages": messages, "total": total }))
}

fn optional_accounts_list(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<Vec<String>>, JsonRpcError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            if items.len() > MAX_QUERY_ACCOUNTS {
                return Err(invalid_params(&format!(
                    "`{key}` 最多只能包含 {MAX_QUERY_ACCOUNTS} 个账户"
                )));
            }
            let mut accounts = Vec::with_capacity(items.len());
            for item in items {
                let Some(value) = item.as_str().filter(|s| !s.is_empty()) else {
                    return Err(invalid_params(&format!("`{key}` 元素必须是非空字符串")));
                };
                accounts.push(value.to_owned());
            }
            Ok(Some(accounts))
        }
        Some(_) => Err(invalid_params(&format!("`{key}` 必须是字符串数组或 null"))),
    }
}

fn optional_summary_cursor(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<SummaryCursor>, JsonRpcError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => {
            if map.keys().any(|k| k != "sort_at" && k != "id") {
                return Err(invalid_params(&format!(
                    "`{key}` 游标只能包含 `sort_at` 和 `id`"
                )));
            }
            let sort_at = map
                .get("sort_at")
                .and_then(Value::as_u64)
                .filter(|v| *v <= i64::MAX as u64)
                .ok_or_else(|| {
                    invalid_params(&format!("`{key}.sort_at` 必须是非负整数"))
                })?;
            let id = map
                .get("id")
                .and_then(Value::as_i64)
                .filter(|v| *v >= 0)
                .ok_or_else(|| invalid_params(&format!("`{key}.id` 必须是非负整数")))?;
            Ok(Some(SummaryCursor { sort_at, id }))
        }
        Some(_) => Err(invalid_params(&format!("`{key}` 必须是游标对象或 null"))),
    }
}

fn summary_page_response(page: crate::events::SummaryPage, scope: Option<&str>) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("messages".into(), json!(page.messages));
    map.insert("total".into(), json!(page.total));
    if let Some(scope) = scope {
        map.insert("scope".into(), json!(scope));
    }
    if let Some(cursor) = page.next_cursor {
        map.insert("next_cursor".into(), json!(cursor));
    }
    if let Some(cursor) = page.prev_cursor {
        map.insert("prev_cursor".into(), json!(cursor));
    }
    map.insert("has_more".into(), json!(page.has_more));
    Value::Object(map)
}

/// `listMessageSummaries`：按账户/多账户可选过滤的轻量分页列表，支持 keyset 游标与兼容 offset，不返回正文。
async fn list_message_summaries_typed(
    ctx: &Context,
    params: &Value,
) -> Result<SummaryPagePayload, JsonRpcError> {
    let object = match params {
        Value::Null => None,
        Value::Object(object) => Some(object),
        _ => return Err(invalid_params("参数必须是对象")),
    };
    if object.is_some_and(|object| {
        object.keys().any(|key| {
            ![
                "limit",
                "offset",
                "account",
                "accounts",
                "folder",
                "role",
                "seen",
                "flagged",
                "hasAttachments",
                "excludeTrashSpam",
                "before",
                "after",
            ]
            .contains(&key.as_str())
        })
    }) {
        return Err(invalid_params("摘要查询参数无效"));
    }
    let limit = match object.and_then(|object| object.get("limit")) {
        None => 50,
        Some(value) => value
            .as_u64()
            .filter(|limit| (1..=500).contains(limit))
            .ok_or_else(|| invalid_params("`limit` 必须是 1 到 500 的整数"))?,
    } as usize;
    let offset = match object.and_then(|object| object.get("offset")) {
        None => 0,
        Some(value) => value
            .as_u64()
            .ok_or_else(|| invalid_params("`offset` 必须是非负整数"))?,
    };
    let offset = usize::try_from(offset)
        .ok()
        .filter(|value| *value <= i64::MAX as usize)
        .ok_or_else(|| invalid_params("`offset` 过大"))?;
    let account = match object.and_then(|object| object.get("account")) {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        Some(_) => return Err(invalid_params("`account` 必须是非空字符串或 null")),
    };
    let accounts = match object {
        Some(object) => optional_accounts_list(object, "accounts")?,
        None => None,
    };
    if account.is_some() && accounts.is_some() {
        return Err(invalid_params("`account` 与 `accounts` 不能同时指定"));
    }
    let before = match object {
        Some(object) => optional_summary_cursor(object, "before")?,
        None => None,
    };
    let after = match object {
        Some(object) => optional_summary_cursor(object, "after")?,
        None => None,
    };
    if before.is_some() && after.is_some() {
        return Err(invalid_params("`before` 与 `after` 不能同时指定"));
    }
    if (before.is_some() || after.is_some()) && offset > 0 {
        return Err(invalid_params("keyset 游标与非零 `offset` 不能同时指定"));
    }
    // ADR-0026：省略 `folder` = 不按文件夹过滤，旧客户端行为逐字节不变。
    let folder = match object.and_then(|object| object.get("folder")) {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() && value.len() <= MAX_FOLDER_NAME_BYTES => {
            Some(value.clone())
        }
        Some(_) => return Err(invalid_params("`folder` 必须是非空字符串或 null")),
    };
    let role = match object.and_then(|o| o.get("role")) {
        None | Some(Value::Null) => None,
        Some(Value::String(v))
            if ["inbox", "sent", "drafts", "archive", "trash", "spam"].contains(&v.as_str()) =>
        {
            Some(v.clone())
        }
        _ => return Err(invalid_params("role 必须是已知文件夹角色")),
    };
    let boolean = |key: &str| match object.and_then(|o| o.get(key)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        _ => Err(invalid_params("布尔筛选参数必须为 true/false")),
    };
    let query = crate::store::SummaryFilter {
        account,
        accounts,
        folder,
        role,
        seen: boolean("seen")?,
        flagged: boolean("flagged")?,
        has_attachments: boolean("hasAttachments")?,
        exclude_trash_spam: boolean("excludeTrashSpam")?.unwrap_or(false),
    };
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let page = tokio::task::spawn_blocking(move || {
        store.summary_page_with_cursors(&query, limit, offset, before, after)
    })
    .await
    .map_err(|error| internal(format!("查询任务失败: {error}")))?
    .map_err(|error| internal(format!("查询失败: {error}")))?;
    Ok(SummaryPagePayload::from_page(page, None))
}

/// `getBootstrapSnapshot`（Phase 1a）：单次只读启动快照 RPC。
///
/// 安全不变量：
/// - 绝不消费 `OpenIntent`（与 mutating `claimNextOpenIntent` 严格隔离）；
/// - 绝不接受或暴露代理密码（未知字段含 `include_secret` 一律 `-32602`）；
/// - 每个分段均按会话绑定主体的 capability 严格过滤，未授权分段彻底省略；
/// - 文件夹及计数、初始列表页（Form B `UNION ALL` `MERGE`）与草稿总数在单次 `ReadPool` 借出 +
///   单个 `TransactionBehavior::Deferred` 只读事务内读取，并在序列化 JSON 之前释放读连接。
async fn get_bootstrap_snapshot_typed(
    ctx: &Context,
    principal: Principal,
    params: &Value,
) -> Result<BootstrapSnapshotPayload, JsonRpcError> {
    let object = match params {
        Value::Null => None,
        Value::Object(object) => Some(object),
        _ => return Err(invalid_params("参数必须是对象")),
    };
    const ALLOWED_KEYS: &[&str] = &[
        "account",
        "accounts",
        "folder",
        "role",
        "seen",
        "flagged",
        "hasAttachments",
        "excludeTrashSpam",
        "limit",
        "includeInbox",
        "includeProfiles",
        "includeArchivedProfiles",
        "includeTranslationProviders",
    ];
    if object.is_some_and(|object| {
        object
            .keys()
            .any(|key| !ALLOWED_KEYS.contains(&key.as_str()))
    }) {
        return Err(invalid_params("getBootstrapSnapshot 包含未知参数"));
    }
    let account = match object.and_then(|object| object.get("account")) {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        Some(_) => return Err(invalid_params("`account` 必须是非空字符串或 null")),
    };
    let accounts = match object {
        Some(object) => optional_accounts_list(object, "accounts")?,
        None => None,
    };
    if account.is_some() && accounts.is_some() {
        return Err(invalid_params("`account` 与 `accounts` 不能同时指定"));
    }
    let folder = match object.and_then(|object| object.get("folder")) {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() && value.len() <= MAX_FOLDER_NAME_BYTES => {
            Some(value.clone())
        }
        Some(_) => return Err(invalid_params("`folder` 必须是非空字符串或 null")),
    };
    let role = match object.and_then(|o| o.get("role")) {
        None | Some(Value::Null) => None,
        Some(Value::String(v))
            if ["inbox", "sent", "drafts", "archive", "trash", "spam"].contains(&v.as_str()) =>
        {
            Some(v.clone())
        }
        _ => return Err(invalid_params("role 必须是已知文件夹角色")),
    };
    let limit = match object.and_then(|object| object.get("limit")) {
        None | Some(Value::Null) => 50,
        Some(value) => value
            .as_u64()
            .filter(|limit| (1..=500).contains(limit))
            .ok_or_else(|| invalid_params("`limit` 必须是 1 到 500 的整数"))?,
    } as usize;
    let opt_bool = |key: &str| match object.and_then(|o| o.get(key)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        _ => Err(invalid_params(&format!("`{key}` 必须是布尔值或 null"))),
    };
    let seen = opt_bool("seen")?;
    let flagged = opt_bool("flagged")?;
    let has_attachments = opt_bool("hasAttachments")?;
    let exclude_trash_spam = opt_bool("excludeTrashSpam")?.unwrap_or(false);
    let include_inbox = opt_bool("includeInbox")?.unwrap_or(true);
    let include_profiles = opt_bool("includeProfiles")?.unwrap_or(true);
    let include_archived_profiles = opt_bool("includeArchivedProfiles")?.unwrap_or(false);
    let include_translation_providers = opt_bool("includeTranslationProviders")?.unwrap_or(false);

    let can_read_messages = principal_has_capability(ctx, &principal, "messages_read");
    let can_read_settings = principal_has_capability(ctx, &principal, "settings_read");
    let can_manage_accounts = principal_has_capability(ctx, &principal, "accounts_manage");
    let can_read_drafts = principal_has_capability(ctx, &principal, "drafts_read");
    let can_manage_plugins = principal_has_capability(ctx, &principal, "plugins_manage");

    let agent_info = build_agent_info_payload();
    let locale = ctx.get::<LocalePreference>().map(|pref| pref.view());
    let reading_policy = if can_read_settings {
        ctx.get::<ReadingPolicy>().map(|policy| ReadingPolicyPayload {
            policy: policy.snapshot(),
            persisted: policy.is_ready(),
        })
    } else {
        None
    };
    let accounts_view = can_read_messages.then(|| account_states_typed(ctx));
    let profiles = if can_manage_accounts && include_profiles {
        // 严格只读内存缓存（未命中返回 "unknown" 并后台刷新），绝不在单线程 reactor 触发同步 Keychain IPC。
        ctx.get::<crate::accounts::AccountManager>()
            .map(|manager| manager.profiles_view(include_archived_profiles))
    } else {
        None
    };
    let translation_providers = if can_manage_plugins && include_translation_providers {
        match (
            ctx.get::<crate::external::ExternalPluginManager>(),
            ctx.get::<crate::translation_provider::TranslationProviderRegistry>(),
        ) {
            (Some(manager), Some(registry)) => Some(registry.snapshot_providers(
                manager.translation_provider_packages(),
                registry.catalog_generation(),
            )),
            _ => None,
        }
    } else {
        None
    };

    let (folders, inbox, draft_count) = if (can_read_messages || can_read_drafts)
        && ctx.get::<Store>().is_some()
    {
        let store = ctx.get::<Store>().expect("Store presence checked");
        let inbox_folders = if can_read_messages {
            collect_inbox_folders(ctx)
        } else {
            std::collections::HashMap::new()
        };
        let effective_role = if folder.is_none() && role.is_none() {
            Some("inbox".to_owned())
        } else {
            role
        };
        let read_req = crate::store::BootstrapSnapshotReadRequest {
            include_folders: can_read_messages,
            folders_account: account.clone(),
            inbox_filter: (can_read_messages && include_inbox).then(|| {
                (
                    crate::store::SummaryFilter {
                        account: account.clone(),
                        accounts: accounts.clone(),
                        folder,
                        role: effective_role,
                        seen,
                        flagged,
                        has_attachments,
                        exclude_trash_spam,
                    },
                    limit,
                )
            }),
            include_draft_count: can_read_drafts,
            draft_account: account,
            draft_accounts: accounts,
        };
        let snapshot = tokio::task::spawn_blocking(move || store.bootstrap_snapshot_read(&read_req))
            .await
            .map_err(|error| internal(format!("查询任务失败: {error}")))?
            .map_err(|error| internal(format!("查询失败: {error}")))?;
        let folders = snapshot
            .folders
            .map(|records| build_folder_payloads(records, &inbox_folders));
        let inbox = snapshot
            .inbox
            .map(|page| SummaryPagePayload::from_page(page, None));
        (folders, inbox, snapshot.draft_count)
    } else {
        (None, None, None)
    };

    Ok(BootstrapSnapshotPayload {
        agent_info,
        locale,
        reading_policy,
        accounts: accounts_view,
        profiles,
        folders,
        inbox,
        draft_count,
        translation_providers,
    })
}

/// IMAP mailbox 名的协议上限。RFC 3501 没有硬性规定，这里取一个宽松但有界的值。
const MAX_FOLDER_NAME_BYTES: usize = 512;

const SEARCH_KEYS: &[&str] = &[
    "query",
    "account",
    "accounts",
    "folder",
    "from",
    "to",
    "subject",
    "since",
    "until",
    "hasAttachments",
    "seen",
    "flagged",
    "limit",
    "offset",
    "before",
    "after",
    "scope",
];

const SEARCH_CONTACTS_KEYS: &[&str] = &["account", "query", "limit"];

fn contact_search_semaphore() -> &'static tokio::sync::Semaphore {
    static SEMAPHORE: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    SEMAPHORE.get_or_init(|| {
        tokio::sync::Semaphore::new(crate::contacts::MAX_CONCURRENT_CONTACT_SEARCHES)
    })
}

fn optional_account(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, JsonRpcError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.is_empty() => Ok(Some(value.clone())),
        Some(_) => Err(invalid_params(&format!("`{key}` 必须是非空字符串或 null"))),
    }
}

fn optional_search_text(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, JsonRpcError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            if value.is_empty() {
                return Err(invalid_params(&format!("`{key}` 必须是非空字符串或 null")));
            }
            if value.len() > crate::search::MAX_QUERY_BYTES {
                return Err(invalid_params(&format!(
                    "`{key}` 不能超过 {} 字节",
                    crate::search::MAX_QUERY_BYTES
                )));
            }
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(_) => Err(invalid_params(&format!("`{key}` 必须是非空字符串或 null"))),
    }
}

fn optional_search_bool(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<bool>, JsonRpcError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid_params(&format!("`{key}` 必须是布尔或 null"))),
    }
}

fn optional_unix_secs(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<u64>, JsonRpcError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => Ok(Some(
            value
                .as_u64()
                .filter(|secs| *secs <= i64::MAX as u64)
                .ok_or_else(|| {
                    invalid_params(&format!("`{key}` 必须是不超过 i64::MAX 的非负整数 unix 秒"))
                })?,
        )),
    }
}

/// `searchMessages`：本地全文检索 + 结构化过滤（ADR-0029）。
///
/// `scope: "server"` 改走服务器侧 `SEARCH`，用于本地索引覆盖不到的历史。
async fn search_messages(ctx: &Context, params: &Value) -> HandlerResult {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    if object.keys().any(|key| !SEARCH_KEYS.contains(&key.as_str())) {
        return Err(invalid_params(
            "参数只能包含 `query`、`account`、`folder`、`from`、`to`、`subject`、`since`、`until`、\
`hasAttachments`、`seen`、`flagged`、`limit`、`offset` 和 `scope`",
        ));
    }
    let text = match object.get("query") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.clone(),
        Some(_) => return Err(invalid_params("`query` 必须是字符串或 null")),
    };
    let account = optional_account(object, "account")?;
    let accounts = optional_accounts_list(object, "accounts")?;
    if account.is_some() && accounts.is_some() {
        return Err(invalid_params("`account` 与 `accounts` 不能同时指定"));
    }
    let before = optional_summary_cursor(object, "before")?;
    let after = optional_summary_cursor(object, "after")?;
    if before.is_some() && after.is_some() {
        return Err(invalid_params("`before` 与 `after` 不能同时指定"));
    }
    let folder = match object.get("folder") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() && value.len() <= MAX_FOLDER_NAME_BYTES => {
            Some(value.clone())
        }
        Some(_) => return Err(invalid_params("`folder` 必须是非空字符串或 null")),
    };
    let sender = optional_search_text(object, "from")?;
    let recipient = optional_search_text(object, "to")?;
    let subject = optional_search_text(object, "subject")?;
    let since = optional_unix_secs(object, "since")?;
    let until = optional_unix_secs(object, "until")?;
    if let (Some(since), Some(until)) = (since, until) {
        if since > until {
            return Err(invalid_params("`since` 不能晚于 `until`"));
        }
    }
    let has_attachments = optional_search_bool(object, "hasAttachments")?;
    let seen = optional_search_bool(object, "seen")?;
    let flagged = optional_search_bool(object, "flagged")?;
    let limit = match object.get("limit") {
        None => 50,
        Some(value) => value
            .as_u64()
            .filter(|limit| (1..=200).contains(limit))
            .ok_or_else(|| invalid_params("`limit` 必须是 1 到 200 的整数"))?,
    } as usize;
    let offset = match object.get("offset") {
        None => 0,
        Some(value) => value
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .filter(|value| *value <= i64::MAX as usize)
            .ok_or_else(|| invalid_params("`offset` 必须是非负整数"))?,
    };
    if (before.is_some() || after.is_some()) && offset > 0 {
        return Err(invalid_params("keyset 游标与非零 `offset` 不能同时指定"));
    }
    let scope = match object.get("scope") {
        None | Some(Value::Null) => "local",
        Some(Value::String(value)) if value == "local" || value == "server" => value.as_str(),
        Some(_) => return Err(invalid_params("`scope` 必须是 local 或 server")),
    };

    if scope == "server" {
        if accounts.is_some() || before.is_some() || after.is_some() {
            return Err(invalid_params(
                "`scope=server` 不支持 `accounts` 或 keyset 游标",
            ));
        }
        if recipient.is_some() || subject.is_some() || seen.is_some() || flagged.is_some() {
            return Err(invalid_params(
                "`scope=server` 不支持 `to`、`subject`、`seen` 或 `flagged` 筛选",
            ));
        }
        // 服务器检索必须落到一个具体信箱：`SEARCH` 只作用于当前 SELECT 的 mailbox。
        let account = account.ok_or_else(|| invalid_params("`scope=server` 必须指定 `account`"))?;
        let folder = folder.ok_or_else(|| invalid_params("`scope=server` 必须指定 `folder`"))?;
        if text.trim().is_empty() {
            return Err(invalid_params("`scope=server` 必须提供非空 `query`"));
        }
        let receive = ctx
            .get::<crate::Accounts>()
            .and_then(|accounts| {
                accounts
                    .snapshot()
                    .into_iter()
                    .find(|(name, _, _)| name == &account)
                    .map(|(_, _, receive)| receive)
            })
            .ok_or_else(|| invalid_params("账户不存在或未启用"))?;
        let messages = receive
            .server_search(&folder, &text, since, until)
            .await
            .map_err(internal)?;
        let total = messages.len() as i64;
        return Ok(json!({
            "messages": messages,
            "total": total,
            "scope": "server",
            "truncated": messages.len() >= crate::search::MAX_SERVER_SEARCH_HITS,
        }));
    }

    let query = crate::store::SearchQuery {
        text,
        account,
        folder,
        sender,
        recipient,
        subject,
        since,
        until,
        has_attachments,
        seen,
        flagged,
        limit,
        offset,
    };
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let page = tokio::task::spawn_blocking(move || {
        store.search_messages_page(&query, accounts.as_deref(), before, after)
    })
    .await
    .map_err(|error| internal(format!("查询任务失败: {error}")))?
    .map_err(|error| internal(format!("查询失败: {error}")))?;
    Ok(summary_page_response(page, Some("local")))
}

/// `searchContacts`：按发件账户检索近期与历史联系人建议（只读，`messages_read`）。
///
/// ADR-0034 合规：绝不读取 `drafts` 表，仅扫描当前 `account` 下存在且非 spam/trash/drafts
/// 文件夹中的可见未删消息，并在锁外完成 `mailparse` 解析与排名。
async fn search_contacts(ctx: &Context, params: &Value) -> HandlerResult {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    if object
        .keys()
        .any(|key| !SEARCH_CONTACTS_KEYS.contains(&key.as_str()))
    {
        return Err(invalid_params(
            "参数只能包含 `account`、`query` 和 `limit`",
        ));
    }
    let account = match object.get("account") {
        Some(Value::String(value))
            if !value.is_empty()
                && value.len() <= crate::contacts::MAX_CONTACT_ACCOUNT_BYTES
                && !value.chars().any(char::is_control) =>
        {
            value.clone()
        }
        _ => return Err(invalid_params("`account` 必须是非空字符串")),
    };
    let query = match object.get("query") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value))
            if value.len() <= crate::contacts::MAX_CONTACT_QUERY_BYTES
                && !value.chars().any(char::is_control) =>
        {
            value.clone()
        }
        Some(Value::String(_)) => {
            return Err(invalid_params("`query` 过长或包含控制字符"));
        }
        Some(_) => return Err(invalid_params("`query` 必须是字符串或 null")),
    };
    let limit = match object.get("limit") {
        None | Some(Value::Null) => crate::contacts::DEFAULT_CONTACT_LIMIT,
        Some(value) => value
            .as_u64()
            .filter(|limit| *limit >= 1)
            .map(|limit| {
                limit.min(crate::contacts::MAX_CONTACT_LIMIT as u64) as usize
            })
            .ok_or_else(|| invalid_params("`limit` 必须是正整数或 null"))?,
    };

    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let account_manager = ctx.get::<crate::accounts::AccountManager>();
    let _permit = contact_search_semaphore()
        .acquire()
        .await
        .map_err(|_| internal("联系人检索并发控制器不可用".into()))?;

    let contacts = tokio::task::spawn_blocking(move || {
        let own_addresses = match account_manager {
            Some(manager) => manager.own_addresses(&account),
            None => store
                .list_addresses(Some(&account))
                .map(|records| {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    records
                        .into_iter()
                        .filter(|r| {
                            r.effective_state(now) == crate::addresses::AddressState::Active
                        })
                        .map(|r| r.address)
                        .collect()
                })
                .unwrap_or_default(),
        };
        store.search_contacts(&account, &query, &own_addresses, limit)
    })
    .await
    .map_err(|error| internal(format!("联系人查询任务失败: {error}")))?
    .map_err(|error| internal(format!("联系人查询失败: {error}")))?;

    Ok(json!({ "contacts": contacts }))
}

/// `getThread`：一条会话的全部消息，时间正序，跨文件夹（ADR-0029 决策 7）。
async fn get_thread(ctx: &Context, params: &Value) -> HandlerResult {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    if object.keys().any(|key| {
        !["account", "folder", "uid", "threadId", "limit", "offset"].contains(&key.as_str())
    }) {
        return Err(invalid_params(
            "参数只能包含 `account`、`folder`、`uid` 和 `threadId`",
        ));
    }
    let account = optional_account(object, "account")?
        .ok_or_else(|| invalid_params("`account` 必须是非空字符串"))?;
    let folder = match object.get("folder") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() && value.len() <= MAX_FOLDER_NAME_BYTES => {
            Some(value.clone())
        }
        Some(_) => return Err(invalid_params("`folder` 必须是非空字符串或 null")),
    };
    let thread_id = match object.get("threadId") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_i64()
                .filter(|value| *value > 0)
                .ok_or_else(|| invalid_params("`threadId` 必须是正整数"))?,
        ),
    };
    let uid = match object.get("uid") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        Some(_) => return Err(invalid_params("`uid` 必须是非空字符串或 null")),
    };
    if thread_id.is_none() && uid.is_none() {
        return Err(invalid_params("必须提供 `uid` 或 `threadId` 之一"));
    }
    let limit = match object.get("limit") {
        None => None,
        Some(v) => Some(
            v.as_u64()
                .filter(|v| (1..=200).contains(v))
                .ok_or_else(|| invalid_params("limit 必须为 1..200"))? as usize,
        ),
    };
    let offset = object
        .get("offset")
        .map(|v| {
            v.as_u64()
                .filter(|v| *v <= i64::MAX as u64)
                .ok_or_else(|| invalid_params("offset 无效"))
        })
        .transpose()?
        .unwrap_or(0) as usize;
    if offset > 0 && limit.is_none() {
        return Err(invalid_params("offset 需要 limit"));
    }
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let result = tokio::task::spawn_blocking(move || {
        let thread_id = match thread_id {
            Some(id) => Some(id),
            None => store.thread_of(&account, folder.as_deref(), uid.as_deref().unwrap_or(""))?,
        };
        // 线程 0 = 该消息还没被回填索引；返回空线程而不是把整批未回填消息串在一起。
        let (messages, total) = match thread_id {
            Some(id) if id > 0 => match limit {
                Some(limit) => store.thread_page(&account, id, limit, offset)?,
                None => {
                    let messages = store.thread_summaries(&account, id)?;
                    let total = messages.len() as i64;
                    (messages, total)
                }
            },
            _ => (Vec::new(), 0),
        };
        Ok::<_, rusqlite::Error>((thread_id.unwrap_or(0), messages, total))
    })
    .await
    .map_err(|error| internal(format!("查询任务失败: {error}")))?
    .map_err(|error| internal(format!("查询失败: {error}")))?;
    Ok(json!({ "threadId": result.0, "messages": result.1, "total": result.2 }))
}

/// `getSearchIndexStatus`：回填进度（ADR-0029 决策 9）。
/// 回填期间结果是部分的，前端据此提示「索引中」而不是让用户以为邮件丢了。
async fn search_index_status(ctx: &Context, params: &Value) -> HandlerResult {
    if !matches!(params, Value::Null) && !matches!(params, Value::Object(object) if object.is_empty())
    {
        return Err(invalid_params("该方法不接受参数"));
    }
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let progress = tokio::task::spawn_blocking(move || store.search_index_status())
        .await
        .map_err(|error| internal(format!("查询任务失败: {error}")))?
        .map_err(|error| internal(format!("查询失败: {error}")))?;
    Ok(json!({ "pending": progress.pending, "done": progress.done }))
}

fn collect_inbox_folders(
    ctx: &Context,
) -> std::collections::HashMap<String, crate::receive::InboxFolders> {
    ctx.get::<Accounts>()
        .map(|accounts| {
            accounts
                .snapshot()
                .into_iter()
                .filter_map(|(name, _, receive)| {
                    receive.inbox_folders().map(|folders| (name, folders))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn build_folder_payloads(
    records: Vec<(crate::folders::FolderRecord, i64, i64)>,
    inbox_folders: &std::collections::HashMap<String, crate::receive::InboxFolders>,
) -> Vec<FolderPayload> {
    let mut out = Vec::with_capacity(records.len());
    for (record, total, unseen) in records {
        let (is_primary, is_search_inbox) = match inbox_folders.get(&record.account) {
            Some(inboxes) => {
                let name = Some(record.name.as_str());
                (
                    Some(inboxes.primary.as_deref() == name),
                    Some(inboxes.search.as_deref() == name),
                )
            }
            None => (None, None),
        };
        out.push(FolderPayload {
            account: record.account,
            name: record.name,
            display_name: record.display_name,
            role: record.role.map(|role| role.as_str()).unwrap_or(""),
            present: record.present,
            total,
            unseen,
            is_primary,
            is_search_inbox,
        });
    }
    out
}

/// `listFolders`：按账户可选过滤的文件夹清单（ADR-0026）。
///
/// `present` 为 false 表示它不在服务器最近一次 `LIST` 里——不再同步，但消息保留。
async fn list_folders(ctx: &Context, params: &Value) -> HandlerResult {
    let object = match params {
        Value::Null => None,
        Value::Object(object) => Some(object),
        _ => return Err(invalid_params("参数必须是对象")),
    };
    if object.is_some_and(|object| object.keys().any(|key| key != "account")) {
        return Err(invalid_params("参数只能包含 `account`"));
    }
    let account = match object.and_then(|object| object.get("account")) {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        Some(_) => return Err(invalid_params("`account` 必须是非空字符串或 null")),
    };
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let inbox_folders = collect_inbox_folders(ctx);
    let folders = tokio::task::spawn_blocking(move || {
        let records = store.list_folders_with_counts(account.as_deref())?;
        Ok::<_, rusqlite::Error>(build_folder_payloads(records, &inbox_folders))
    })
    .await
    .map_err(|error| internal(format!("查询任务失败: {error}")))?
    .map_err(|error| internal(format!("查询失败: {error}")))?;
    Ok(json!({ "folders": folders }))
}

/// `getMessage`：按账户和 UID 查询完整持久化消息（单 ReadPool 借出 + 单 Deferred 只读事务，
/// 归还读连接后再直接按强类型结构体序列化为 JSON 线帧）。
async fn get_message_typed(
    ctx: &Context,
    params: &Value,
) -> Result<MessageDetailPayload, JsonRpcError> {
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("`account` 和 `uid` 必须是非空字符串"))?;
    let account = object
        .get("account")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_params("`account` 必须是非空字符串"))?;
    let uid = object
        .get("uid")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_params("`uid` 必须是非空字符串"))?;
    // ADR-0026：UID 只在 mailbox 内唯一。省略 `folder` 时按固定规则消歧
    // （收件箱优先、其次落库序最早），客户端应当带上摘要里返回的 `folder`。
    let folder = match object.get("folder") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() && value.len() <= MAX_FOLDER_NAME_BYTES => {
            Some(value.clone())
        }
        Some(_) => return Err(invalid_params("`folder` 必须是非空字符串或 null")),
    };
    let account = account.to_owned();
    let uid = uid.to_owned();
    let detail = tokio::task::spawn_blocking(move || {
        store.get_message_detail(&account, folder.as_deref(), &uid)
    })
    .await
    .map_err(|e| internal(format!("查询任务失败: {e}")))?
    .map_err(|e| internal(format!("查询失败: {e}")))?
    .ok_or_else(|| JsonRpcError {
        code: MESSAGE_NOT_FOUND,
        message: "message not found".into(),
        data: None,
    })?;
    let unsubscribe = detail
        .unsubscribe_target
        .as_ref()
        .and_then(|target| {
            crate::unsubscribe::build_unsubscribe_view(target, detail.sender_unsubscribed_at)
        });
    // ADR-0032 决策 5：策略结论放在 `message` 的同级——它不是这封信的事实，是此刻的策略。
    // 服务未装配时给与缺省策略一致的结论，消费者永远能读到这个键。
    let remote_content = ctx
        .get::<ReadingPolicy>()
        .map(|policy| policy.decide(&detail.message.sender))
        .unwrap_or(RemoteContentDecision::FALLBACK);
    let thread_muted = detail.message.thread_muted;
    Ok(MessageDetailPayload {
        message: detail.message,
        remote_content,
        thread_muted,
        unsubscribe,
    })
}

fn load_unsubscribe_view(
    store: &Store,
    message: &MailMessage,
) -> Result<Option<crate::unsubscribe::UnsubscribeView>, rusqlite::Error> {
    let Some(target) =
        store.lookup_unsubscribe_target(&message.account, &message.folder, &message.uid)?
    else {
        return Ok(None);
    };
    let sender_addr = crate::unsubscribe::normalized_sender_addr(&message.sender);
    let sender_unsubscribed_at = if sender_addr.is_empty() {
        None
    } else {
        store.unsubscribed_sender_at(&message.account, &sender_addr)?
    };
    Ok(crate::unsubscribe::build_unsubscribe_view(
        &target,
        sender_unsubscribed_at,
    ))
}

fn build_message_detail_payload(
    message: MailMessage,
    remote_content: RemoteContentDecision,
    unsubscribe: Option<crate::unsubscribe::UnsubscribeView>,
) -> HandlerResult {
    let thread_muted = message.thread_muted;
    serde_json::to_value(MessageDetailPayload {
        message,
        remote_content,
        thread_muted,
        unsubscribe,
    })
    .map_err(|e| internal(format!("序列化消息详情失败: {e}")))
}

/// `unsubscribeMessage`：执行 RFC 8058 One-Click 退订或记录手动退订（v0.6 P3-PR3）。
///
/// 安全约束：绝不接受调用方传入的任何 URL 参数，仅按 `(account, folder, uid)`
/// 从本地 `Store` 读取已校验的 `message_unsubscribe` 目标。
async fn unsubscribe_message(ctx: &Context, params: &Value) -> HandlerResult {
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "account" | "folder" | "uid" | "recordManual"))
    {
        return Err(invalid_params(
            "参数只能包含 `account`、`folder`、`uid` 与可选 `recordManual`",
        ));
    }
    let account = object
        .get("account")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 256)
        .ok_or_else(|| invalid_params("`account` 必须是非空字符串"))?
        .to_owned();
    let folder = object
        .get("folder")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= MAX_FOLDER_NAME_BYTES)
        .ok_or_else(|| invalid_params("`folder` 必须是非空字符串"))?
        .to_owned();
    let uid = object
        .get("uid")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= MAX_ATTACHMENT_UID_BYTES)
        .ok_or_else(|| invalid_params("`uid` 必须是非空字符串"))?
        .to_owned();
    let record_manual = match object.get("recordManual") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(invalid_params("`recordManual` 必须是布尔值或 null")),
    };

    let (message, target) = {
        let store = store.clone();
        let (account, folder, uid) = (account.clone(), folder.clone(), uid.clone());
        tokio::task::spawn_blocking(move || {
            let Some(message) = store.get_message(&account, Some(&folder), &uid)? else {
                return Ok::<_, rusqlite::Error>(None);
            };
            let target = store.lookup_unsubscribe_target(&account, &folder, &uid)?;
            Ok(Some((message, target)))
        })
        .await
        .map_err(|e| internal(format!("查询任务失败: {e}")))?
        .map_err(|e| internal(format!("查询失败: {e}")))?
        .ok_or_else(|| JsonRpcError {
            code: MESSAGE_NOT_FOUND,
            message: "message not found".into(),
            data: None,
        })?
    };

    let canonical_folder = if message.folder.is_empty() {
        folder
    } else {
        message.folder.clone()
    };
    let sender_addr = crate::unsubscribe::normalized_sender_addr(&message.sender);

    if record_manual {
        let target_host = target
            .as_ref()
            .and_then(crate::unsubscribe::extract_target_host_for_manual)
            .ok_or_else(|| JsonRpcError {
                code: INVALID_PARAMS,
                message: "message has no valid unsubscribe metadata".into(),
                data: Some(json!({ "reason": "no_unsubscribe_metadata" })),
            })?;
        let now = unix_now();
        let recorded = {
            let store = store.clone();
            let (account, canonical_folder, uid, sender_addr, target_host) = (
                account.clone(),
                canonical_folder.clone(),
                uid.clone(),
                sender_addr.clone(),
                target_host.clone(),
            );
            tokio::task::spawn_blocking(move || {
                store.record_unsubscribed(
                    &account,
                    &canonical_folder,
                    &uid,
                    &sender_addr,
                    &target_host,
                    now,
                )
            })
            .await
            .map_err(|e| internal(format!("写入任务失败: {e}")))?
            .map_err(|e| internal(format!("写入退订记录失败: {e}")))?
        };
        if !recorded {
            return Err(JsonRpcError {
                code: MESSAGE_NOT_FOUND,
                message: "message not found".into(),
                data: None,
            });
        }
        emit_mailbox_changed(
            ctx,
            "folder",
            Some(account),
            Some(canonical_folder),
        );
        return Ok(json!({
            "ok": true,
            "mode": "manual",
            "unsubscribedAt": now,
            "targetHost": target_host,
        }));
    }

    let target = target
        .filter(|t| t.one_click && !t.https_url.is_empty())
        .ok_or_else(|| JsonRpcError {
            code: INVALID_PARAMS,
            message: "message does not support RFC 8058 one-click unsubscribe".into(),
            data: Some(json!({ "reason": "one_click_unsupported" })),
        })?;

    let injected_executor = ctx.get::<crate::unsubscribe::UnsubscribeExecutor>();
    let executor: &crate::unsubscribe::UnsubscribeExecutor = match injected_executor.as_deref() {
        Some(custom) => custom,
        None => crate::unsubscribe::global_executor(),
    };
    let proxy = ctx.get::<ProxyService>();
    let key = crate::unsubscribe::UnsubscribeKey::new(
        account.clone(),
        canonical_folder.clone(),
        uid.clone(),
    );

    let persist_ctx = ctx.clone();
    let persist_store = store.clone();
    let persist_account = account.clone();
    let persist_folder = canonical_folder.clone();
    let persist_uid = uid.clone();
    let persist_sender = sender_addr.clone();

    match executor
        .execute_one_click_with_persist(key, &target.https_url, proxy.as_deref(), move |success| {
            let target_host = success.target_host.clone();
            async move {
                let now = unix_now();
                let acct = persist_account.clone();
                let fld = persist_folder.clone();
                let u = persist_uid.clone();
                let snd = persist_sender.clone();
                let host = target_host.clone();
                tokio::task::spawn_blocking(move || {
                    persist_store.record_unsubscribed(&acct, &fld, &u, &snd, &host, now)
                })
                .await
                .map_err(|e| format!("写入任务失败: {e}"))?
                .map_err(|e| format!("写入退订记录失败: {e}"))?;
                emit_mailbox_changed(
                    &persist_ctx,
                    "folder",
                    Some(persist_account),
                    Some(persist_folder),
                );
                Ok(now)
            }
        })
        .await
    {
        Ok(outcome) => Ok(json!({
            "ok": true,
            "mode": "one_click",
            "unsubscribedAt": outcome.unsubscribed_at,
            "targetHost": outcome.target_host,
        })),
        Err(crate::unsubscribe::ExecutePersistError::Unsubscribe(err)) => {
            let mut payload = json!({
                "ok": false,
                "mode": "one_click",
                "reason": err.reason_code(),
            });
            if let Some(status) = err.http_status {
                payload["httpStatus"] = json!(status);
            }
            Ok(payload)
        }
        Err(crate::unsubscribe::ExecutePersistError::Storage(msg)) => Err(internal(msg)),
    }
}

// —— 附件字节通道与阅读策略（ADR-0032） ——

/// `readAttachment`：按完整四元组分块读取已落库的附件字节（决策 1/2/3）。
async fn read_attachment(ctx: &Context, params: &Value) -> HandlerResult {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    let account = object
        .get("account")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_params("`account` 必须是非空字符串"))?
        .to_owned();
    // 决策 2：字节读取不给 `getMessage` 那种省略 `folder` 的消歧便利。
    let folder = object
        .get("folder")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= MAX_FOLDER_NAME_BYTES)
        .ok_or_else(|| invalid_params("`folder` 必须是非空字符串（附件读取不做文件夹消歧）"))?
        .to_owned();
    let uid = object
        .get("uid")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= MAX_ATTACHMENT_UID_BYTES)
        .ok_or_else(|| invalid_params("`uid` 必须是非空字符串"))?
        .to_owned();
    let part_index = object
        .get("part_index")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| invalid_params("`part_index` 必须是非负整数"))?;
    let offset = match object.get("offset") {
        None | Some(Value::Null) => 0,
        Some(value) => value
            .as_u64()
            .ok_or_else(|| invalid_params("`offset` 必须是非负整数"))?,
    };
    let length = match object.get("length") {
        None | Some(Value::Null) => MAX_ATTACHMENT_CHUNK_BYTES as u64,
        Some(value) => value
            .as_u64()
            .filter(|value| (1..=MAX_ATTACHMENT_CHUNK_BYTES as u64).contains(value))
            .ok_or_else(|| {
                invalid_params(&format!(
                    "`length` 必须在 1 到 {MAX_ATTACHMENT_CHUNK_BYTES} 之间"
                ))
            })?,
    };
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let lookup = tokio::task::spawn_blocking(move || {
        store.read_attachment_chunk(&account, &folder, &uid, part_index, offset, length)
    })
    .await
    .map_err(|e| internal(format!("查询任务失败: {e}")))?
    .map_err(|e| internal(format!("查询失败: {e}")))?;
    let (attachment, chunk, total_bytes) = match lookup {
        AttachmentChunkLookup::MessageMissing => {
            return Err(JsonRpcError {
                code: MESSAGE_NOT_FOUND,
                message: "message not found".into(),
                data: None,
            })
        }
        AttachmentChunkLookup::PartMissing => {
            return Err(JsonRpcError {
                code: ATTACHMENT_NOT_FOUND,
                message: "attachment not found".into(),
                data: None,
            })
        }
        AttachmentChunkLookup::NotStored(_) => {
            return Err(JsonRpcError {
                code: ATTACHMENT_NOT_STORED,
                message: "attachment not stored（超过内联上限或迁移前的历史缓存）".into(),
                data: None,
            })
        }
        AttachmentChunkLookup::OffsetOutOfRange { .. } => {
            return Err(invalid_params("`offset` 超出附件大小"));
        }
        AttachmentChunkLookup::Chunk {
            attachment,
            bytes,
            total_bytes,
        } => (attachment, bytes, total_bytes),
    };
    let returned_len = chunk.len() as u64;
    let end = offset.saturating_add(returned_len);
    use base64::Engine as _;
    Ok(json!({
        "attachment": attachment,
        "offset": offset,
        "length": returned_len,
        "data": base64::engine::general_purpose::STANDARD.encode(&chunk),
        "eof": end >= total_bytes,
    }))
}

/// `uid` 上限：IMAP UID 是 32 位整数，provider 的字符串 uid 也远在此内。
const MAX_ATTACHMENT_UID_BYTES: usize = 64;

fn reading_policy_unavailable() -> JsonRpcError {
    JsonRpcError {
        code: SERVICE_UNAVAILABLE,
        message: "阅读策略服务未装配（daemon 未以配置文件方式启动）".into(),
        data: None,
    }
}

fn reading_policy_response(policy: &ReadingPolicy, snapshot: crate::reading_policy::PolicySnapshot) -> Value {
    json!({ "policy": snapshot, "persisted": policy.is_ready() })
}

/// `getReadingPolicy`：远程内容默认策略与可信发件人名单（决策 5）。
async fn get_reading_policy(ctx: &Context) -> HandlerResult {
    let policy = ctx
        .get::<ReadingPolicy>()
        .ok_or_else(reading_policy_unavailable)?;
    Ok(reading_policy_response(&policy, policy.snapshot()))
}

/// `setReadingPolicy`：原子 patch；任一项非法整包 `-32602`，文件停摆 `-32001` 且不覆盖。
async fn set_reading_policy(ctx: &Context, params: &Value) -> HandlerResult {
    let patch: PolicyPatch = serde_json::from_value(params.clone())
        .map_err(|error| invalid_params(&format!("阅读策略 patch 无效: {error}")))?;
    let policy = ctx
        .get::<ReadingPolicy>()
        .ok_or_else(reading_policy_unavailable)?;
    let next = policy.apply(&patch, unix_now()).map_err(|error| match error {
        PatchError::Invalid(reason) => invalid_params(&format!("阅读策略 patch 无效: {reason}")),
        PatchError::Unavailable(reason) => JsonRpcError {
            code: SERVICE_UNAVAILABLE,
            message: format!("阅读策略文件停摆，拒绝覆盖: {reason}"),
            data: None,
        },
        PatchError::Io(reason) => internal(format!("阅读策略写入失败: {reason}")),
    })?;
    Ok(reading_policy_response(&policy, next))
}

fn locale_preference_unavailable() -> JsonRpcError {
    JsonRpcError {
        code: SERVICE_UNAVAILABLE,
        message: "语言偏好服务未装配（daemon 未以配置文件方式启动）".into(),
        data: None,
    }
}

fn locale_view_response(view: crate::locale_preference::LocaleView) -> HandlerResult {
    serde_json::to_value(view).map_err(|_| internal("语言偏好序列化失败".into()))
}

/// `getLocalePreference`：用户的有序语言偏好与解析结果（ADR-0048 决策 2）。`system` 模式下每次
/// 都重读系统首选语言。
async fn get_locale_preference(ctx: &Context, params: &Value) -> HandlerResult {
    require_empty_params(params)?;
    let preference = ctx
        .get::<LocalePreference>()
        .ok_or_else(locale_preference_unavailable)?;
    locale_view_response(preference.view())
}

/// `setLocalePreference`：整包替换；任一项非法 `-32602` 不落盘，文件停摆 `-32001` 且不覆盖。
/// 成功且 `effective` 变化时广播 [`LocalePreferenceChanged`]（→ `preferences/locale` 推送）。
async fn set_locale_preference(ctx: &Context, params: &Value) -> HandlerResult {
    let request: LocalePreferenceRequest = serde_json::from_value(params.clone())
        .map_err(|error| invalid_params(&format!("语言偏好参数无效: {error}")))?;
    crate::locale_preference::validate_request(&request)
        .map_err(|reason| invalid_params(&format!("语言偏好参数无效: {reason}")))?;
    let preference = ctx
        .get::<LocalePreference>()
        .ok_or_else(locale_preference_unavailable)?;
    let before = preference.effective();
    let view = preference.set(&request).map_err(|error| match error {
        SetError::Invalid(reason) => invalid_params(&format!("语言偏好参数无效: {reason}")),
        SetError::Unavailable(reason) => JsonRpcError {
            code: SERVICE_UNAVAILABLE,
            message: format!("语言偏好文件停摆，拒绝覆盖: {reason}"),
            data: None,
        },
        SetError::Io(reason) => internal(format!("语言偏好写入失败: {reason}")),
    })?;
    if view.effective != before {
        ctx.emit::<LocalePreferenceChanged>(view.effective.clone());
    }
    locale_view_response(view)
}

fn proxy_service_unavailable() -> JsonRpcError {
    JsonRpcError {
        code: SERVICE_UNAVAILABLE,
        message: "全局代理服务未装配（daemon 未以配置文件方式启动）".into(),
        data: None,
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetProxyConfigParams {
    #[serde(default)]
    include_secret: bool,
}

/// `getProxyConfig`：返回 `{ config, has_password, effective_system, persisted }`。
///
/// 默认剥离密码；仅本机流式 IPC 允许 `include_secret = true`（HTTP 端点一律拒绝）。
async fn get_proxy_config(ctx: &Context, origin: RequestOrigin, params: &Value) -> HandlerResult {
    let parsed: GetProxyConfigParams = if params.is_null() {
        GetProxyConfigParams::default()
    } else {
        serde_json::from_value(params.clone())
            .map_err(|error| invalid_params(&format!("代理配置查询参数无效: {error}")))?
    };
    if parsed.include_secret && matches!(origin, RequestOrigin::Http) {
        return Err(JsonRpcError {
            code: INVALID_REQUEST,
            message: "getProxyConfig 的 include_secret 仅支持本地流式 IPC 传输".into(),
            data: None,
        });
    }
    let service = ctx
        .get::<ProxyService>()
        .ok_or_else(proxy_service_unavailable)?;
    serde_json::to_value(service.view(parsed.include_secret))
        .map_err(|_| internal("代理配置序列化失败".into()))
}

/// `setProxyConfig`：更新并原子落盘全局代理配置。
///
/// 省略 `password` 保留已存密码；传入新 `password` 替换；`clear_password: true` 清除密码。
/// 变更成功后递增 generation 并向所有流式连接推送 `preferences/proxy`（不含密码）。
async fn set_proxy_config(ctx: &Context, params: &Value) -> HandlerResult {
    let update: ProxyConfigUpdate = serde_json::from_value(params.clone())
        .map_err(|error| invalid_params(&format!("代理配置参数无效: {error}")))?;
    let service = ctx
        .get::<ProxyService>()
        .ok_or_else(proxy_service_unavailable)?;
    let (view, event, changed) = service.set(&update).map_err(|error| match error {
        ProxySetError::Invalid(reason) => invalid_params(&format!("代理配置参数无效: {reason}")),
        ProxySetError::Unavailable(reason) => JsonRpcError {
            code: SERVICE_UNAVAILABLE,
            message: format!("代理配置文件停摆，拒绝覆盖: {reason}"),
            data: None,
        },
        ProxySetError::Io(reason) => internal(format!("代理配置写入失败: {reason}")),
    })?;
    if changed {
        ctx.emit::<ProxyPreferenceChanged>(event);
    }
    serde_json::to_value(view).map_err(|_| internal("代理配置序列化失败".into()))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TestProxyParams {
    #[serde(default)]
    config: Option<ProxyConfigUpdate>,
    #[serde(default)]
    use_saved_password: bool,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    scheme: Option<maild_proxy::TargetScheme>,
}

/// `testProxy`：测试当前活动代理或未保存草稿到目标的连通性，不落盘、不修改运行状态。
async fn test_proxy(ctx: &Context, params: &Value) -> HandlerResult {
    let parsed: TestProxyParams = if params.is_null() {
        TestProxyParams::default()
    } else {
        serde_json::from_value(params.clone())
            .map_err(|error| invalid_params(&format!("代理测试参数无效: {error}")))?
    };
    let service = ctx
        .get::<ProxyService>()
        .ok_or_else(proxy_service_unavailable)?;
    let test_config = match &parsed.config {
        Some(draft) => service
            .resolve_draft(draft, parsed.use_saved_password)
            .map_err(|reason| invalid_params(&format!("代理草稿配置无效: {reason}")))?,
        None => service.snapshot(),
    };
    let target = match parsed.target.as_deref() {
        Some(raw) => maild_proxy::ProxyTarget::parse_host_port(raw, parsed.scheme)
            .map_err(|reason| invalid_params(&format!("测试目标无效: {reason}")))?,
        None => {
            let (host, port, inferred_scheme) = ctx
                .get::<crate::accounts::AccountManager>()
                .and_then(|manager| manager.first_enabled_imap_target())
                .ok_or_else(|| {
                    invalid_params("未指定测试目标且没有已启用的 IMAP 账户，请提供 target（例如 imap.example.com:993）")
                })?;
            maild_proxy::ProxyTarget::new(host, port, parsed.scheme.unwrap_or(inferred_scheme))
        }
    };

    let connector = service.connector_for(test_config);
    let planned_route = connector.resolve(&target).describe();
    let started = std::time::Instant::now();
    match connector
        .connect(&target, maild_proxy::ConnectOptions::test_default())
        .await
    {
        Ok((stream, resolved)) => {
            drop(stream);
            let latency_ms = started.elapsed().as_millis() as u64;
            Ok(json!({
                "ok": true,
                "route": resolved.describe(),
                "stage": "ready",
                "latency_ms": latency_ms,
                "detail_code": Value::Null,
                "detail": "",
            }))
        }
        Err(error) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            let (stage, detail_code) = match error.kind {
                maild_proxy::ProxyErrorKind::ProxyConnectFailed
                | maild_proxy::ProxyErrorKind::ProxyTimeout => {
                    ("proxy_connect", AccountDetailCode::ProxyConnectFailed)
                }
                maild_proxy::ProxyErrorKind::AuthRequired => {
                    ("proxy_auth", AccountDetailCode::ProxyAuthFailed)
                }
                maild_proxy::ProxyErrorKind::TunnelFailed
                | maild_proxy::ProxyErrorKind::InvalidConfig => {
                    ("proxy_tunnel", AccountDetailCode::ProxyTunnelFailed)
                }
                maild_proxy::ProxyErrorKind::DirectConnectTimeout => {
                    ("connect", AccountDetailCode::ConnectTimeout)
                }
                maild_proxy::ProxyErrorKind::DirectConnectFailed
                | maild_proxy::ProxyErrorKind::AddressBlocked => {
                    ("connect", AccountDetailCode::ConnectFailed)
                }
            };
            Ok(json!({
                "ok": false,
                "route": planned_route,
                "stage": stage,
                "latency_ms": latency_ms,
                "detail_code": detail_code.as_str(),
                "detail": crate::probe::sanitize_detail(&error.public_message()),
            }))
        }
    }
}

/// 进程内读 `effective`（ADR-0048 决策 2）。没有装配偏好服务（纯 store 装配、测试）时回落
/// [`FALLBACK_LANGUAGE`](crate::locale_preference::FALLBACK_LANGUAGE)，即今天的中文行为。
fn effective_locales(ctx: &Context) -> Vec<String> {
    ctx.get::<LocalePreference>()
        .map(|preference| preference.effective())
        .unwrap_or_else(|| vec![crate::locale_preference::FALLBACK_LANGUAGE.to_owned()])
}

// —— 草稿（ADR-0034）——

use crate::drafts::{generate_draft_id, validate_patch, DraftInvalid, DraftPatch};
use crate::store::DraftWrite;

fn draft_not_found() -> JsonRpcError {
    JsonRpcError {
        code: DRAFT_NOT_FOUND,
        message: "draft not found".into(),
        data: None,
    }
}

/// 上限拒绝：**不截断**（决策 5）。`data` 说清是哪个字段、上限是多少，
/// 好让前端把话说准，而不是笼统地「保存失败」。
fn draft_too_large(invalid: &DraftInvalid) -> JsonRpcError {
    JsonRpcError {
        code: DRAFT_TOO_LARGE,
        message: invalid.to_string(),
        data: Some(json!({ "field": invalid.field(), "limit": invalid.limit() })),
    }
}

/// store 的写入结果 → JSON-RPC。附件的三种「拿不到」复用 `readAttachment` 的码，
/// 前端不用为草稿学第二套（决策 6）。
fn draft_write_error(outcome: DraftWrite) -> JsonRpcError {
    match outcome {
        DraftWrite::Saved(_) => internal("草稿写入成功却走进了错误分支".to_string()),
        DraftWrite::NotFound => draft_not_found(),
        DraftWrite::SendLocked => JsonRpcError {
            code: -32021,
            message: "draft is locked by its delivery state".into(),
            data: None,
        },
        DraftWrite::Conflict { version } => JsonRpcError {
            code: DRAFT_CONFLICT,
            message: "draft changed elsewhere（base_version 已过期，未写入任何内容）".into(),
            data: Some(json!({ "version": version })),
        },
        DraftWrite::LimitReached { limit } => JsonRpcError {
            code: DRAFT_TOO_LARGE,
            message: format!("该账户的草稿数已达上限 {limit}"),
            data: Some(json!({ "field": "drafts", "limit": limit })),
        },
        DraftWrite::AttachmentMessageMissing { position } => JsonRpcError {
            code: MESSAGE_NOT_FOUND,
            message: "message not found（附件引用指向的邮件不在本地缓存中）".into(),
            data: Some(json!({ "attachment": position })),
        },
        DraftWrite::AttachmentPartMissing { position } => JsonRpcError {
            code: ATTACHMENT_NOT_FOUND,
            message: "attachment not found".into(),
            data: Some(json!({ "attachment": position })),
        },
        DraftWrite::AttachmentNotStored { position } => JsonRpcError {
            code: ATTACHMENT_NOT_STORED,
            message: "attachment not stored（字节未落库的 part 不能引用进草稿）".into(),
            data: Some(json!({ "attachment": position })),
        },
    }
}

fn upload_error(error: crate::uploads::UploadError) -> JsonRpcError {
    use crate::uploads::UploadError::*;
    match error {
        Missing => JsonRpcError {
            code: -32008,
            message: "upload not found or expired".into(),
            data: None,
        },
        Invalid(message) => invalid_params(message),
        Limit(field, limit) => JsonRpcError {
            code: DRAFT_TOO_LARGE,
            message: "attachment limit exceeded".into(),
            data: Some(json!({"field": field, "limit": limit})),
        },
        State(offset, size) => JsonRpcError {
            code: -32009,
            message: "upload offset or size mismatch".into(),
            data: Some(json!({"offset": offset, "size": size})),
        },
        Draft(outcome) => draft_write_error(outcome),
        Io(_) | Sql(_) => internal("附件存储失败，请重试或取消上传".into()),
    }
}

async fn attachment_upload(
    ctx: &Context,
    session: &SessionAuth,
    method: &str,
    params: &Value,
) -> HandlerResult {
    use base64::Engine;
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Begin {
        draft_id: String,
        filename: String,
        mime_type: String,
        size: u64,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Write {
        upload_id: String,
        offset: u64,
        data: String,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Finish {
        upload_id: String,
        base_version: u64,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Cancel {
        upload_id: String,
    }
    let owner = session.principal().as_str();
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let bad = |_| invalid_params("附件上传参数无效");
    match method {
        "beginAttachmentUpload" => {
            let p: Begin = serde_json::from_value(params.clone()).map_err(bad)?;
            if p.draft_id.is_empty() || p.draft_id.len() > 64 {
                return Err(invalid_params("draft_id 无效"));
            }
            let result = tokio::task::spawn_blocking(move || {
                store.begin_attachment_upload(
                    &owner,
                    &p.draft_id,
                    &p.filename,
                    &p.mime_type,
                    p.size,
                )
            })
            .await
            .map_err(|_| internal("上传任务失败".into()))?
            .map_err(upload_error)?;
            Ok(json!({"upload": result}))
        }
        "writeAttachmentUpload" => {
            let p: Write = serde_json::from_value(params.clone()).map_err(bad)?;
            if p.data.len() > crate::uploads::CHUNK_BYTES.div_ceil(3) * 4 {
                return Err(invalid_params("上传块超过 512 KiB"));
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(p.data)
                .map_err(|_| invalid_params("data 必须是 base64"))?;
            let result = tokio::task::spawn_blocking(move || {
                store.write_attachment_upload(&owner, &p.upload_id, p.offset, &bytes)
            })
            .await
            .map_err(|_| internal("上传任务失败".into()))?
            .map_err(upload_error)?;
            Ok(json!({"upload": result}))
        }
        "finishAttachmentUpload" => {
            let p: Finish = serde_json::from_value(params.clone()).map_err(bad)?;
            if p.base_version == 0 || p.base_version > i64::MAX as u64 {
                return Err(invalid_params("base_version 无效"));
            }
            let result = tokio::task::spawn_blocking(move || {
                store.finish_attachment_upload(&owner, &p.upload_id, p.base_version, unix_now())
            })
            .await
            .map_err(|_| internal("上传任务失败".into()))?
            .map_err(upload_error)?;
            Ok(json!({"draft": result}))
        }
        _ => {
            let p: Cancel = serde_json::from_value(params.clone()).map_err(bad)?;
            tokio::task::spawn_blocking(move || {
                store.cancel_attachment_upload(&owner, &p.upload_id)
            })
            .await
            .map_err(|_| internal("上传任务失败".into()))?
            .map_err(upload_error)?;
            Ok(json!({"cancelled": true}))
        }
    }
}

fn draft_id_param(params: &Value) -> Result<String, JsonRpcError> {
    params
        .as_object()
        .and_then(|object| object.get("id"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 64)
        .map(str::to_owned)
        .ok_or_else(|| invalid_params("`id` 必须是非空字符串"))
}

/// 从请求对象里摘出补丁字段。未知键一律拒绝——写错字段名不该表现为「保存成功但没生效」。
fn draft_patch_from(
    object: &serde_json::Map<String, Value>,
    allowed: &[&str],
) -> Result<DraftPatch, JsonRpcError> {
    let mut fields = serde_json::Map::new();
    for (key, value) in object {
        if allowed.contains(&key.as_str()) {
            continue;
        }
        fields.insert(key.clone(), value.clone());
    }
    serde_json::from_value(Value::Object(fields))
        .map_err(|error| invalid_params(&format!("草稿字段无效: {error}")))
}

/// `listDrafts`：摘要页，正文不进列表。
async fn list_drafts(ctx: &Context, params: &Value) -> HandlerResult {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    if object
        .keys()
        .any(|key| key != "account" && key != "limit" && key != "offset")
    {
        return Err(invalid_params("参数只能包含 `account`、`limit` 和 `offset`"));
    }
    let account = match object.get("account") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        Some(_) => return Err(invalid_params("`account` 必须是非空字符串或 null")),
    };
    let limit = match object.get("limit") {
        None | Some(Value::Null) => 50,
        Some(value) => value
            .as_u64()
            .filter(|value| (1..=200).contains(value))
            .ok_or_else(|| invalid_params("`limit` 必须在 1 到 200 之间"))?,
    } as usize;
    let offset = match object.get("offset") {
        None | Some(Value::Null) => 0,
        Some(value) => value
            .as_u64()
            .filter(|value| *value <= i64::MAX as u64)
            .ok_or_else(|| invalid_params("`offset` 必须是非负整数"))?,
    } as usize;
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let (drafts, total) = tokio::task::spawn_blocking(move || {
        store.list_drafts(account.as_deref(), limit, offset)
    })
    .await
    .map_err(|error| internal(format!("查询任务失败: {error}")))?
    .map_err(|error| internal(format!("查询失败: {error}")))?;
    Ok(json!({ "drafts": drafts, "total": total }))
}

/// `getDraft`：一份完整草稿，附件引用带**现查的** `stored` 位。
async fn get_draft(ctx: &Context, params: &Value) -> HandlerResult {
    let id = draft_id_param(params)?;
    if params
        .as_object()
        .is_some_and(|object| object.keys().any(|key| key != "id"))
    {
        return Err(invalid_params("参数只能包含 `id`"));
    }
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let draft = tokio::task::spawn_blocking(move || store.get_draft(&id))
        .await
        .map_err(|error| internal(format!("查询任务失败: {error}")))?
        .map_err(|error| internal(format!("查询失败: {error}")))?
        .ok_or_else(draft_not_found)?;
    Ok(json!({ "draft": draft }))
}

/// `createDraft`：新建。`account` 必填；其余字段是同一套补丁语义。
async fn create_draft(ctx: &Context, params: &Value) -> HandlerResult {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    let account = object
        .get("account")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 128)
        .ok_or_else(|| invalid_params("`account` 必须是非空字符串"))?
        .to_owned();
    let patch = draft_patch_from(object, &["account"])?;
    validate_patch(&patch, &crate::drafts::Draft::default()).map_err(|invalid| match invalid {
        DraftInvalid::ControlCharacter { .. } => invalid_params(&invalid.to_string()),
        other => draft_too_large(&other),
    })?;
    // 账户管理器在场时校验账户存在：写一份发不出去的草稿没有意义。
    if let Some(manager) = ctx.get::<crate::accounts::AccountManager>() {
        if !manager.has_account(&account) {
            return Err(JsonRpcError {
                code: ACCOUNT_NOT_FOUND,
                message: format!("account not found: {account}"),
                data: None,
            });
        }
    }
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let id = generate_draft_id();
    let now = unix_now();
    let outcome = tokio::task::spawn_blocking(move || store.create_draft(&id, &account, &patch, now))
        .await
        .map_err(|error| internal(format!("写入任务失败: {error}")))?
        .map_err(|error| internal(format!("写入失败: {error}")))?;
    match outcome {
        DraftWrite::Saved(draft) => Ok(json!({ "draft": draft })),
        other => Err(draft_write_error(other)),
    }
}

/// `updateDraft`：带 `base_version` 的补丁（决策 3/4）。版本不符 → `-32006`，什么都不写。
async fn update_draft(ctx: &Context, params: &Value) -> HandlerResult {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    let id = draft_id_param(params)?;
    let base_version = object
        .get("base_version")
        .and_then(Value::as_u64)
        .filter(|value| *value >= 1)
        .ok_or_else(|| invalid_params("`base_version` 必须是不小于 1 的整数"))?;
    let patch = draft_patch_from(object, &["id", "base_version"])?;
    if let Some(account) = &patch.account {
        if account.is_empty()
            || ctx
                .get::<crate::accounts::AccountManager>()
                .is_some_and(|m| !m.has_account(account))
        {
            return Err(invalid_params("发件账户不存在"));
        }
    }
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    // 上限校验要看**合并后**的收件人总数，因此先取当前草稿。
    let current = {
        let store = Arc::clone(&store);
        let id = id.clone();
        tokio::task::spawn_blocking(move || store.get_draft(&id))
            .await
            .map_err(|error| internal(format!("查询任务失败: {error}")))?
            .map_err(|error| internal(format!("查询失败: {error}")))?
            .ok_or_else(draft_not_found)?
    };
    validate_patch(&patch, &current).map_err(|invalid| match invalid {
        DraftInvalid::ControlCharacter { .. } => invalid_params(&invalid.to_string()),
        other => draft_too_large(&other),
    })?;
    let now = unix_now();
    let outcome =
        tokio::task::spawn_blocking(move || store.update_draft(&id, base_version, &patch, now))
            .await
            .map_err(|error| internal(format!("写入任务失败: {error}")))?
            .map_err(|error| internal(format!("写入失败: {error}")))?;
    match outcome {
        DraftWrite::Saved(draft) => Ok(json!({ "draft": draft })),
        other => Err(draft_write_error(other)),
    }
}

/// `deleteDraft`：丢弃。`base_version` 可选——带上它就是「除非它在别处改过」。
async fn delete_draft(ctx: &Context, params: &Value) -> HandlerResult {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    if object
        .keys()
        .any(|key| key != "id" && key != "base_version")
    {
        return Err(invalid_params("参数只能包含 `id` 和 `base_version`"));
    }
    let id = draft_id_param(params)?;
    let base_version = match object.get("base_version") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .filter(|value| *value >= 1)
                .ok_or_else(|| invalid_params("`base_version` 必须是不小于 1 的整数"))?,
        ),
    };
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let outcome = tokio::task::spawn_blocking(move || store.delete_draft(&id, base_version))
        .await
        .map_err(|error| internal(format!("写入任务失败: {error}")))?
        .map_err(|error| internal(format!("写入失败: {error}")))?;
    match outcome {
        DraftWrite::Saved(draft) => Ok(json!({ "deleted": true, "draft": draft })),
        other => Err(draft_write_error(other)),
    }
}

use crate::compose;
use crate::folders::FolderRole;
use crate::pending::{MessageFlag, OpState};

/// 写路径共用的当前时刻（unix 秒）。
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0)
}

/// 一次写入请求的 uid 上限：请求体与单事务都要有界。
const MAX_WRITE_UIDS: usize = 500;

/// 解析写方法共用的 `{account, folder, uids}`。
fn parse_write_target(params: &Value) -> Result<(String, String, Vec<String>), JsonRpcError> {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    let account = object
        .get("account")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_params("`account` 必须是非空字符串"))?
        .to_owned();
    let folder = object
        .get("folder")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= MAX_FOLDER_NAME_BYTES)
        .ok_or_else(|| invalid_params("`folder` 必须是非空字符串"))?
        .to_owned();
    let uids = object
        .get("uids")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_params("`uids` 必须是数组"))?;
    if uids.is_empty() || uids.len() > MAX_WRITE_UIDS {
        return Err(invalid_params(
            "`uids` 必须是 1 到 500 项",
        ));
    }
    let mut parsed = Vec::with_capacity(uids.len());
    for uid in uids {
        let uid = uid
            .as_str()
            .filter(|value| !value.is_empty() && value.len() <= 20)
            .ok_or_else(|| invalid_params("`uids` 每项必须是非空字符串"))?;
        parsed.push(uid.to_owned());
    }
    Ok((account, folder, parsed))
}

/// 入队后敲醒该账户的收信循环。账户离线时是空操作——op 留在库里等下次连接。
fn wake_account_writes(ctx: &Context, account: &str) {
    let Some(accounts) = ctx.get::<crate::Accounts>() else {
        return;
    };
    for (name, _, receive) in accounts.snapshot() {
        if name == account {
            receive.wake_writes();
        }
    }
}

/// `markMessages`：置位或取消一个 IMAP 标记（ADR-0027）。本地立刻生效，写回排队。
async fn mark_messages(ctx: &Context, params: &Value) -> HandlerResult {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    if object.keys().any(|key| {
        key != "account" && key != "folder" && key != "uids" && key != "flag" && key != "value"
    }) {
        return Err(invalid_params(
            "参数只能包含 `account`、`folder`、`uids`、`flag` 和 `value`",
        ));
    }
    let (account, folder, uids) = parse_write_target(params)?;
    let flag = object
        .get("flag")
        .and_then(Value::as_str)
        .and_then(MessageFlag::parse)
        .ok_or_else(|| {
            invalid_params("`flag` 必须是 seen / flagged / answered / deleted 之一")
        })?;
    let value = object
        .get("value")
        .and_then(Value::as_bool)
        .ok_or_else(|| invalid_params("`value` 必须是布尔"))?;

    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let now = unix_now();
    let queued = tokio::task::spawn_blocking(move || {
        store.queue_flag_receipt(&account, &folder, &uids, flag, value, now)
    })
    .await
    .map_err(|error| internal(format!("入队任务失败: {error}")))?
    .map_err(|error| internal(format!("入队失败: {error}")))?;

    let account = params["account"].as_str().unwrap_or_default().to_owned();
    let folder = params["folder"].as_str().unwrap_or_default().to_owned();
    wake_account_writes(ctx, &account);
    if !queued.queued_uids.is_empty() {
        emit_mailbox_changed(
            ctx,
            "folder",
            Some(account),
            (!folder.is_empty()).then_some(folder),
        );
    }
    Ok(
        json!({ "ok": true, "queued": queued.queued_uids.len(), "queued_uids":queued.queued_uids, "unchanged_uids":queued.unchanged_uids, "missing_uids":queued.missing_uids }),
    )
}

/// `moveMessages`：移动到另一个文件夹。源文件夹立刻不再显示它们（ADR-0027 决策 5）。
async fn move_messages(ctx: &Context, params: &Value) -> HandlerResult {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    if object
        .keys()
        .any(|key| key != "account" && key != "folder" && key != "uids" && key != "target")
    {
        return Err(invalid_params(
            "参数只能包含 `account`、`folder`、`uids` 和 `target`",
        ));
    }
    let (account, folder, uids) = parse_write_target(params)?;
    let target = object
        .get("target")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= MAX_FOLDER_NAME_BYTES)
        .ok_or_else(|| invalid_params("`target` 必须是非空字符串"))?
        .to_owned();
    if target == folder {
        return Err(invalid_params("`target` 不能是源文件夹"));
    }
    queue_move(ctx, account, folder, uids, target).await
}

/// `deleteMessages`：有废纸篓就移进废纸篓，否则落 `\Deleted`（ADR-0027 决策 4）。
/// 判定在**入队时**完成，因此队列里每条 op 的可重放性在那一刻就已确定。
async fn delete_messages(ctx: &Context, params: &Value) -> HandlerResult {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    if object
        .keys()
        .any(|key| key != "account" && key != "folder" && key != "uids")
    {
        return Err(invalid_params("参数只能包含 `account`、`folder` 和 `uids`"));
    }
    let (account, folder, uids) = parse_write_target(params)?;
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let lookup_account = account.clone();
    let trash = tokio::task::spawn_blocking(move || store.list_folders(Some(&lookup_account)))
        .await
        .map_err(|error| internal(format!("查询任务失败: {error}")))?
        .map_err(|error| internal(format!("查询失败: {error}")))?
        .into_iter()
        .find(|record| record.role == Some(FolderRole::Trash))
        .map(|record| record.name);

    match trash {
        Some(trash) if trash != folder => queue_move(ctx, account, folder, uids, trash).await,
        _ => {
            // 已经在废纸篓里，或者这个账户根本没有废纸篓：走 RFC 3501 的删除模型。
            let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
            let now = unix_now();
            let wake_for = account.clone();
            let invalid_folder = folder.clone();
            let queued = tokio::task::spawn_blocking(move || {
                store.queue_flag_receipt(&account, &folder, &uids, MessageFlag::Deleted, true, now)
            })
            .await
            .map_err(|error| internal(format!("入队任务失败: {error}")))?
            .map_err(|error| internal(format!("入队失败: {error}")))?;
            wake_account_writes(ctx, &wake_for);
            if !queued.queued_uids.is_empty() {
                emit_mailbox_changed(
                    ctx,
                    "folder",
                    Some(wake_for),
                    (!invalid_folder.is_empty()).then_some(invalid_folder),
                );
            }
            Ok(
                json!({ "ok": true, "queued": queued.queued_uids.len(), "queued_uids":queued.queued_uids, "unchanged_uids":queued.unchanged_uids, "missing_uids":queued.missing_uids, "mode": "flag" }),
            )
        }
    }
}

async fn queue_move(
    ctx: &Context,
    account: String,
    folder: String,
    uids: Vec<String>,
    target: String,
) -> HandlerResult {
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let now = unix_now();
    let wake_for = account.clone();
    let queued = tokio::task::spawn_blocking(move || {
        store.queue_move_receipt(&account, &folder, &uids, &target, now)
    })
    .await
    .map_err(|error| internal(format!("入队任务失败: {error}")))?
    .map_err(|error| internal(format!("入队失败: {error}")))?;
    wake_account_writes(ctx, &wake_for);
    if !queued.queued_uids.is_empty() {
        emit_mailbox_changed(ctx, "account", Some(wake_for), None);
    }
    Ok(
        json!({ "ok": true, "queued": queued.queued_uids.len(), "queued_uids":queued.queued_uids, "unchanged_uids":queued.unchanged_uids, "missing_uids":queued.missing_uids, "mode": "move" }),
    )
}

/// `setThreadMuted`：静音或取消静音一条邮件所属的整条线程（ADR-0052）。
///
/// 静音时默认将同线程当前位于收件箱（`role = 'inbox'`）的消息归档至账户归档文件夹；
/// 若账户不存在归档文件夹，返回 `archiveUnavailable = true` 且绝不删除或伪造文件夹。
async fn set_thread_muted(ctx: &Context, params: &Value) -> HandlerResult {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    if object.keys().any(|key| {
        key != "account"
            && key != "folder"
            && key != "uid"
            && key != "muted"
            && key != "archiveExisting"
    }) {
        return Err(invalid_params(
            "参数只能包含 `account`、`folder`、`uid`、`muted` 和 `archiveExisting`",
        ));
    }
    let account = object
        .get("account")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 128)
        .ok_or_else(|| invalid_params("`account` 必须是非空字符串"))?
        .to_owned();
    let folder = object
        .get("folder")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= MAX_FOLDER_NAME_BYTES)
        .ok_or_else(|| invalid_params("`folder` 必须是非空字符串"))?
        .to_owned();
    let uid = object
        .get("uid")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 20)
        .ok_or_else(|| invalid_params("`uid` 必须是非空字符串"))?
        .to_owned();
    let muted = object
        .get("muted")
        .and_then(Value::as_bool)
        .ok_or_else(|| invalid_params("`muted` 必须是布尔"))?;
    let archive_existing = match object.get("archiveExisting") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(invalid_params("`archiveExisting` 必须是布尔")),
    };

    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let now = unix_now();
    let wake_account = account.clone();

    if muted {
        let result = tokio::task::spawn_blocking(move || -> Result<_, rusqlite::Error> {
            let outcome = store.mute_thread(&account, &folder, &uid, now)?;
            if !outcome.found {
                return Ok(None);
            }
            let mut archived = 0usize;
            let mut archive_unavailable = false;
            if archive_existing && !outcome.inbox_messages.is_empty() {
                match store.find_present_archive_folder(&account)? {
                    Some(archive) => {
                        let mut by_folder: std::collections::BTreeMap<String, Vec<String>> =
                            std::collections::BTreeMap::new();
                        for (src_folder, msg_uid) in outcome.inbox_messages {
                            if src_folder != archive {
                                by_folder.entry(src_folder).or_default().push(msg_uid);
                            }
                        }
                        for (src_folder, uids) in by_folder {
                            let receipt = store.queue_move_receipt(
                                &account,
                                &src_folder,
                                &uids,
                                &archive,
                                now,
                            )?;
                            archived += receipt.queued_uids.len();
                        }
                    }
                    None => {
                        archive_unavailable = true;
                    }
                }
            }
            Ok(Some((
                outcome.thread_id,
                outcome.muted_ref_count,
                archived,
                archive_unavailable,
            )))
        })
        .await
        .map_err(|error| internal(format!("线程静音任务失败: {error}")))?
        .map_err(|error| internal(format!("线程静音失败: {error}")))?;

        let Some((thread_id, muted_ref_count, archived, archive_unavailable)) = result else {
            return Err(JsonRpcError {
                code: MESSAGE_NOT_FOUND,
                message: "消息不存在".into(),
                data: None,
            });
        };
        if archived > 0 {
            wake_account_writes(ctx, &wake_account);
        }
        emit_mailbox_changed(ctx, "account", Some(wake_account), None);
        Ok(json!({
            "ok": true,
            "muted": true,
            "threadId": thread_id,
            "mutedRefCount": muted_ref_count,
            "archived": archived,
            "archiveUnavailable": archive_unavailable,
        }))
    } else {
        let result = tokio::task::spawn_blocking(move || -> Result<Option<bool>, rusqlite::Error> {
            if !store.visible_message_exists(&account, &folder, &uid)? {
                return Ok(None);
            }
            let changed = store.unmute_thread(&account, &folder, &uid)?;
            Ok(Some(changed))
        })
        .await
        .map_err(|error| internal(format!("取消线程静音任务失败: {error}")))?
        .map_err(|error| internal(format!("取消线程静音失败: {error}")))?;

        let Some(changed) = result else {
            return Err(JsonRpcError {
                code: MESSAGE_NOT_FOUND,
                message: "消息不存在".into(),
                data: None,
            });
        };
        emit_mailbox_changed(ctx, "account", Some(wake_account), None);
        Ok(json!({
            "ok": true,
            "muted": false,
            "changed": changed,
            "archived": 0,
            "archiveUnavailable": false,
        }))
    }
}

fn inbox_rules_unavailable() -> JsonRpcError {
    JsonRpcError {
        code: SERVICE_UNAVAILABLE,
        message: "收件箱规则服务未装配".into(),
        data: None,
    }
}

/// `getInboxRules`：读取当前收件箱扁平规则快照与版本号（ADR-0052）。
async fn get_inbox_rules(ctx: &Context, params: &Value) -> HandlerResult {
    require_empty_params(params)?;
    let service = ctx
        .get::<InboxRulesService>()
        .ok_or_else(inbox_rules_unavailable)?;
    let snapshot = service.snapshot();
    Ok(json!({
        "revision": snapshot.revision,
        "rules": snapshot.rules,
        "persisted": service.is_persisted(),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetInboxRulesParams {
    rules: Vec<InboxRule>,
    #[serde(default, rename = "expectedRevision")]
    expected_revision: Option<u64>,
}

/// `setInboxRules`：整组校验并原子发布 `inbox_rules.toml`，支持乐观并发 `expectedRevision`（ADR-0052）。
async fn set_inbox_rules(ctx: &Context, params: &Value) -> HandlerResult {
    let parsed: SetInboxRulesParams = serde_json::from_value(params.clone())
        .map_err(|error| invalid_params(&format!("收件箱规则参数无效: {error}")))?;
    let service = ctx
        .get::<InboxRulesService>()
        .ok_or_else(inbox_rules_unavailable)?;
    let service_for_io = Arc::clone(&service);
    let next = tokio::task::spawn_blocking(move || {
        service_for_io.set_rules(parsed.rules, parsed.expected_revision)
    })
    .await
    .map_err(|error| internal(format!("收件箱规则写入任务失败: {error}")))?
    .map_err(|error| match error {
        InboxRulesError::Invalid(reason) => invalid_params(&format!("收件箱规则无效: {reason}")),
        InboxRulesError::Conflict { current_revision } => JsonRpcError {
            code: ACCOUNT_CONFLICT,
            message: format!("收件箱规则 revision 冲突（当前 revision={current_revision}）"),
            data: Some(json!({
                "reason": "conflict",
                "currentRevision": current_revision,
            })),
        },
        InboxRulesError::Unavailable(reason) => JsonRpcError {
            code: SERVICE_UNAVAILABLE,
            message: format!("收件箱规则文件停摆，拒绝覆盖: {reason}"),
            data: None,
        },
        InboxRulesError::Io(reason) => internal(format!("收件箱规则写入失败: {reason}")),
    })?;
    Ok(json!({
        "revision": next.revision,
        "rules": next.rules,
        "persisted": service.is_persisted(),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InboxRuleBackfillParams {
    rule: InboxRule,
}

/// `previewInboxRuleBackfill`：只读预览单条规则在收件箱（`role = 'inbox'`）上的命中数（ADR-0052）。
async fn preview_inbox_rule_backfill(ctx: &Context, params: &Value) -> HandlerResult {
    let parsed: InboxRuleBackfillParams = serde_json::from_value(params.clone())
        .map_err(|error| invalid_params(&format!("规则回填参数无效: {error}")))?;
    let rule = inbox_rules::validate_rule(&parsed.rule)
        .map_err(|reason| invalid_params(&format!("收件箱规则无效: {reason}")))?;
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let preview = tokio::task::spawn_blocking(move || inbox_rules::preview_backfill(&store, &rule))
        .await
        .map_err(|error| internal(format!("规则回填预览任务失败: {error}")))?
        .map_err(|error| match error {
            InboxRulesError::Invalid(reason) => invalid_params(&format!("收件箱规则无效: {reason}")),
            other => internal(other.to_string()),
        })?;
    Ok(json!({
        "matched": preview.matched,
        "cap": preview.cap,
        "truncated": preview.truncated,
    }))
}

/// `applyInboxRuleBackfill`：对收件箱（`role = 'inbox'`）最新最多 500 封匹配邮件入队写操作（ADR-0052）。
async fn apply_inbox_rule_backfill(ctx: &Context, params: &Value) -> HandlerResult {
    let parsed: InboxRuleBackfillParams = serde_json::from_value(params.clone())
        .map_err(|error| invalid_params(&format!("规则回填参数无效: {error}")))?;
    let rule = inbox_rules::validate_rule(&parsed.rule)
        .map_err(|reason| invalid_params(&format!("收件箱规则无效: {reason}")))?;
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let now = unix_now();
    let result =
        tokio::task::spawn_blocking(move || inbox_rules::apply_backfill(&store, &rule, now))
            .await
            .map_err(|error| internal(format!("规则回填执行任务失败: {error}")))?
            .map_err(|error| match error {
                InboxRulesError::Invalid(reason) => {
                    invalid_params(&format!("收件箱规则无效: {reason}"))
                }
                other => internal(other.to_string()),
            })?;
    for account in &result.affected_accounts {
        wake_account_writes(ctx, account);
        emit_mailbox_changed(ctx, "account", Some(account.clone()), None);
    }
    Ok(json!({
        "matched": result.matched,
        "queued": result.queued,
        "unchanged": result.unchanged,
        "remaining": result.remaining,
        "truncated": result.truncated,
        "archiveUnavailable": result.archive_unavailable,
    }))
}

fn pending_op_json(op: &crate::pending::PendingOp) -> Value {
    json!({
        "id": op.id,
        "account": op.account,
        "folder": op.folder,
        "uid": op.uid,
        "kind": op.kind.as_str(),
        "payload": op.payload,
        "state": op.state.as_str(),
        "attempts": op.attempts,
        "created_at": op.created_at,
        "updated_at": op.updated_at,
        "detail": op.detail,
        // 「结果未知」对不可重放的操作是终态，必须由用户裁决（ADR-0027 决策 2）。
        "needs_decision": op.state == OpState::Unknown
            || (op.state == OpState::Failed && !op.detail.is_empty()),
    })
}

fn pending_op_summary_json(op: &crate::pending::PendingOp, subject: Option<&str>) -> Value {
    let mut value = pending_op_json(op);
    value.as_object_mut().unwrap().remove("payload");
    value["subject"] = json!(subject);
    // ADR-0048 决策 3：摘要的 `detail` 是内核拼的固定句子，另给稳定 `detail_code` 让前端按界面
    // 语言成文；`detail` 照旧保留，老前端不受影响。
    // L6：服务器命令失败（`APPEND 失败: …` 等）另给 `server_rejected` 与去掉前缀的服务器原文
    // `server_detail`（有界脱敏，作为数据展示）；其他失败仍是 `rejected`。
    let server_text = crate::receive::op_failure_server_text(&op.folder, &op.detail);
    const REJECTED: &str = "服务器明确拒绝或重试次数已达上限，请核对账户与目标文件夹。";
    let (detail, code) = match op.state {
        OpState::Failed if op.detail == "用户放弃" => ("用户放弃", Some("discarded")),
        OpState::Failed if server_text.is_some() => (REJECTED, Some("server_rejected")),
        OpState::Failed => (REJECTED, Some("rejected")),
        OpState::Unknown => ("未收到最终回执，请先核对目标文件夹。", Some("unconfirmed")),
        _ => ("", None),
    };
    value["detail"] = json!(detail);
    if let Some(code) = code {
        value["detail_code"] = json!(code);
        if let Some(text) = server_text.map(crate::probe::sanitize_detail) {
            if !text.is_empty() {
                value["server_detail"] = json!(text);
            }
        }
    }
    if op.kind != crate::pending::OpKind::Append {
        if let Ok(payload) = serde_json::from_str::<Value>(&op.payload) {
            for key in ["target", "flag", "value"] {
                if let Some(v) = payload.get(key) {
                    value[key] = v.clone();
                }
            }
        }
    }
    value
}

/// `listPendingOps`：写队列观测。默认只返回未落定的。
async fn list_pending_ops(ctx: &Context, params: &Value) -> HandlerResult {
    let object = match params {
        Value::Null => None,
        Value::Object(object) => Some(object),
        _ => return Err(invalid_params("参数必须是对象")),
    };
    if object.is_some_and(|object| {
        object.keys().any(|key| {
            ![
                "account",
                "include_settled",
                "summary_only",
                "limit",
                "before_id",
            ]
            .contains(&key.as_str())
        })
    }) {
        return Err(invalid_params("参数只能包含 `account` 和 `include_settled`"));
    }
    let account = match object.and_then(|object| object.get("account")) {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        Some(_) => return Err(invalid_params("`account` 必须是非空字符串或 null")),
    };
    let include_settled = match object.and_then(|object| object.get("include_settled")) {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(invalid_params("`include_settled` 必须是布尔")),
    };
    let summary = match object.and_then(|o| o.get("summary_only")) {
        None => false,
        Some(Value::Bool(v)) => *v,
        _ => return Err(invalid_params("summary_only 必须为布尔")),
    };
    let limit = match object.and_then(|o| o.get("limit")) {
        None => 200,
        Some(v) => v
            .as_u64()
            .filter(|v| (1..=200).contains(v))
            .ok_or_else(|| invalid_params("limit 必须为 1..200"))? as usize,
    };
    let before = object
        .and_then(|o| o.get("before_id"))
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_i64()
                .filter(|v| *v > 0)
                .ok_or_else(|| invalid_params("before_id 必须为正整数"))
        })
        .transpose()?;
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let ops = tokio::task::spawn_blocking(move || {
        let ops = store.pending_op_page(
            account.as_deref(),
            !include_settled,
            limit + 1,
            before,
            summary,
        )?;
        ops.into_iter()
            .map(|op| {
                let subject = if summary {
                    store.pending_op_subject(op.id)?
                } else {
                    None
                };
                Ok((op, subject))
            })
            .collect::<Result<Vec<_>, rusqlite::Error>>()
    })
    .await
    .map_err(|error| internal(format!("查询任务失败: {error}")))?
    .map_err(|error| internal(format!("查询失败: {error}")))?;
    let more = ops.len() > limit;
    let ops: Vec<Value> = ops
        .iter()
        .take(limit)
        .map(|(op, subject)| {
            if summary {
                pending_op_summary_json(op, subject.as_deref())
            } else {
                pending_op_json(op)
            }
        })
        .collect();
    Ok(json!({ "ops": ops, "has_more": more }))
}

/// `resolvePendingOp`：用户对「失败」或「结果未知」的裁决。
async fn resolve_pending_op(ctx: &Context, params: &Value) -> HandlerResult {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    if object
        .keys()
        .any(|key| key != "id" && key != "resolution" && key != "summary_only")
    {
        return Err(invalid_params("参数只能包含 `id` 和 `resolution`"));
    }
    let summary = match object.get("summary_only") {
        None => false,
        Some(Value::Bool(v)) => *v,
        _ => return Err(invalid_params("summary_only 必须为布尔")),
    };
    let id = object
        .get("id")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .ok_or_else(|| invalid_params("`id` 必须是正整数"))?;
    let retry = match object.get("resolution").and_then(Value::as_str) {
        Some("retry") => true,
        Some("discard") => false,
        _ => return Err(invalid_params("`resolution` 必须是 retry 或 discard")),
    };
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let title_store = store.clone();
    let now = unix_now();
    let op = tokio::task::spawn_blocking(move || store.resolve_op(id, retry, now))
        .await
        .map_err(|error| internal(format!("裁决任务失败: {error}")))?
        .map_err(|error| internal(format!("裁决失败: {error}")))?
        .ok_or_else(|| JsonRpcError {
            code: MESSAGE_NOT_FOUND,
            message: "pending op not found".into(),
            data: None,
        })?;
    let subject = if summary {
        title_store
            .pending_op_subject(op.id)
            .map_err(|e| internal(format!("读取邮件摘要失败: {e}")))?
    } else {
        None
    };
    if retry {
        wake_account_writes(ctx, &op.account);
    }
    emit_mailbox_changed(ctx, "account", Some(op.account.clone()), None);
    Ok(
        json!({ "op": if summary {pending_op_summary_json(&op,subject.as_deref())} else {pending_op_json(&op)} }),
    )
}

/// `send`：走 transport 发一封纯文本邮件。params: from / to（必填）/ subject / body。
/// 发信请求允许出现的键。表外键一律拒绝，避免拼错的字段被静默忽略。
const COMPOSE_KEYS: &[&str] = &[
    "account",
    "from",
    "from_address",
    "to",
    "cc",
    "bcc",
    "subject",
    "body",
    "body_html",
    "in_reply_to",
    "references",
    "attachments",
];

/// 收件人字段：接受单个字符串或字符串数组，前者等价于单项数组（ADR-0028 决策 3）。
fn parse_recipients(value: Option<&Value>, field: &str) -> Result<Vec<String>, JsonRpcError> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(single)) if !single.is_empty() => Ok(vec![single.clone()]),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let address = item
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| invalid_params(&format!("`{field}` 每项必须是非空字符串")))?;
                out.push(address.to_string());
            }
            Ok(out)
        }
        Some(_) => Err(invalid_params(&format!("`{field}` 必须是字符串或字符串数组"))),
    }
}

/// **逐项**校验地址。校验的是每个 addr-spec，不是拼接后的字符串——
/// 这是头注入防线（ADR-0028 决策 2）。
fn validate_recipients(addresses: &[String], field: &str) -> Result<(), JsonRpcError> {
    for address in addresses {
        maild_client::validate_send_field(maild_client::SendField::To, address)
            .map_err(|error| invalid_params(&format!("`{field}`: {error}")))?;
    }
    Ok(())
}

fn optional_string<'a>(object: &'a serde_json::Map<String, Value>, key: &str) -> Result<&'a str, JsonRpcError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(""),
        Some(Value::String(value)) => Ok(value),
        Some(_) => Err(invalid_params(&format!("`{key}` 必须是字符串"))),
    }
}

/// 从库里取出待转发的附件（ADR-0028 决策 8：本片不接受新文件上传）。
fn collect_stored_attachments(
    ctx: &Context,
    value: Option<&Value>,
) -> Result<Vec<compose::OutgoingAttachment>, JsonRpcError> {
    let Some(items) = value else {
        return Ok(Vec::new());
    };
    let items = match items {
        Value::Null => return Ok(Vec::new()),
        Value::Array(items) => items,
        _ => return Err(invalid_params("`attachments` 必须是数组")),
    };
    if items.len() > crate::drafts::MAX_DRAFT_ATTACHMENTS {
        return Err(invalid_params("附件数量超过上限"));
    }
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let mut out = Vec::with_capacity(items.len());
    let mut total = 0u64;
    for item in items {
        let object = item
            .as_object()
            .ok_or_else(|| invalid_params("`attachments` 每项必须是对象"))?;
        if let Some(id) = object.get("upload_id") {
            if object.keys().any(|k| k != "upload_id" && k != "draft_id") {
                return Err(invalid_params("新附件只接受 draft_id/upload_id"));
            }
            let id = id
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| invalid_params("upload_id 无效"))?;
            let draft_id = object
                .get("draft_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| invalid_params("draft_id 无效"))?;
            let file = store
                .draft_file_content(draft_id, id)
                .map_err(|_| internal("附件读取失败".into()))?
                .ok_or_else(|| JsonRpcError {
                    code: ATTACHMENT_NOT_FOUND,
                    message: "draft attachment not found".into(),
                    data: None,
                })?;
            total += file.content.len() as u64;
            if total > crate::uploads::MESSAGE_BYTES {
                return Err(upload_error(crate::uploads::UploadError::Limit(
                    "attachment_total_bytes",
                    crate::uploads::MESSAGE_BYTES,
                )));
            }
            out.push(file);
            continue;
        }
        let account = object
            .get("account")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid_params("附件缺少 `account`"))?;
        let folder = object
            .get("folder")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= MAX_FOLDER_NAME_BYTES)
            .ok_or_else(|| invalid_params("附件缺少 `folder`"))?;
        let uid = object
            .get("uid")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid_params("附件缺少 `uid`"))?;
        let part_index = object
            .get("part_index")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| invalid_params("附件 part_index 无效"))?;
        let metadata = store
            .list_attachments(account, folder, uid)
            .map_err(|error| internal(format!("附件查询失败: {error}")))?
            .into_iter()
            .find(|attachment| attachment.part_index == part_index)
            .ok_or_else(|| invalid_params("附件不存在"))?;
        let content = store
            .attachment_content(account, folder, uid, part_index)
            .map_err(|error| internal(format!("附件读取失败: {error}")))?
            .ok_or_else(|| invalid_params("附件内容未缓存，无法转发"))?;
        total += content.len() as u64;
        if total > crate::uploads::MESSAGE_BYTES {
            return Err(upload_error(crate::uploads::UploadError::Limit(
                "attachment_total_bytes",
                crate::uploads::MESSAGE_BYTES,
            )));
        }
        out.push(compose::OutgoingAttachment {
            filename: metadata.filename,
            mime_type: metadata.mime_type,
            content,
        });
    }
    Ok(out)
}

/// 从请求体组装一封待发送的邮件。`from` 由调用方决定（`send` 用参数，
/// `sendFromAccount` 用账户/别名地址）。
fn build_outgoing(
    ctx: &Context,
    object: &serde_json::Map<String, Value>,
    from: &str,
) -> Result<compose::OutgoingMessage, JsonRpcError> {
    let to = parse_recipients(object.get("to"), "to")?;
    let cc = parse_recipients(object.get("cc"), "cc")?;
    let bcc = parse_recipients(object.get("bcc"), "bcc")?;
    if to.is_empty() && cc.is_empty() && bcc.is_empty() {
        return Err(invalid_params("至少需要一个收件人"));
    }
    validate_recipients(&to, "to")?;
    validate_recipients(&cc, "cc")?;
    validate_recipients(&bcc, "bcc")?;
    let subject = optional_string(object, "subject")?.to_string();
    let body = optional_string(object, "body")?.to_string();
    let body_html = optional_string(object, "body_html")?.to_string();
    maild_client::validate_send_field(maild_client::SendField::Subject, &subject)
        .map_err(|error| invalid_params(&error.to_string()))?;
    for value in [&body, &body_html] {
        maild_client::validate_send_field(maild_client::SendField::Body, value)
            .map_err(|error| invalid_params(&error.to_string()))?;
    }
    let in_reply_to = compose::sanitize_message_id(optional_string(object, "in_reply_to")?);
    let references = compose::sanitize_references(optional_string(object, "references")?);
    let attachments = collect_stored_attachments(ctx, object.get("attachments"))?;
    let now = unix_now();
    Ok(compose::OutgoingMessage {
        from: from.to_string(),
        to,
        cc,
        bcc,
        subject,
        body,
        body_html,
        in_reply_to,
        references,
        attachments,
        message_id: compose::new_message_id(from, now),
        date_unix: now,
    })
}

/// 投递成功后把同一份报文归档到已发送。失败不影响「已经发出去」这个事实
/// （ADR-0028 决策 9）。
fn queue_sent_append(ctx: &Context, account: &str, raw: &str) -> bool {
    let Some(store) = ctx.get::<Store>() else {
        return false;
    };
    let sent = store
        .list_folders(Some(account))
        .ok()
        .and_then(|folders| {
            folders
                .into_iter()
                .find(|record| record.role == Some(FolderRole::Sent))
        })
        .map(|record| record.name);
    let Some(sent) = sent else { return false };
    match store.queue_append_op(account, &sent, raw, unix_now()) {
        Ok(queued) => {
            if queued {
                wake_account_writes(ctx, account);
            }
            queued
        }
        Err(error) => {
            eprintln!("[maild/api] 归档到已发送入队失败: {error}");
            false
        }
    }
}

async fn send(ctx: &Context, params: &Value) -> HandlerResult {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    let from = object
        .get("from")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid_params("`from` 必填"))?;
    if object.keys().any(|key| !COMPOSE_KEYS.contains(&key.as_str())) {
        return Err(invalid_params("send 参数无效"));
    }
    maild_client::validate_send_field(maild_client::SendField::From, from)
        .map_err(|error| invalid_params(&error.to_string()))?;
    let message = build_outgoing(ctx, object, from)?;
    let transport = ctx
        .get::<Transport>()
        .ok_or_else(|| unavailable("transport"))?;
    transport
        .send_message(&message)
        .await
        .map_err(|e| internal(format!("发送失败: {e}")))?;
    Ok(json!({ "ok": true, "message_id": message.message_id }))
}

// —— 账户管理方法（M3.7 additive，ADR-0015 §9） ——

fn account_error(error: crate::accounts::ManagerError) -> JsonRpcError {
    use crate::accounts::ManagerError;
    match error {
        ManagerError::NotFound => JsonRpcError {
            code: ACCOUNT_NOT_FOUND,
            message: "account not found".into(),
            data: None,
        },
        ManagerError::Conflict(detail) => JsonRpcError {
            code: ACCOUNT_CONFLICT,
            message: detail,
            data: None,
        },
        ManagerError::Forbidden(detail) => JsonRpcError {
            code: METHOD_NOT_PERMITTED,
            message: detail,
            data: None,
        },
        ManagerError::ProbeFailed(report) => JsonRpcError {
            code: ACCOUNT_PROBE_FAILED,
            message: "account probe failed".into(),
            data: serde_json::to_value(report).ok(),
        },
        ManagerError::Credential(error) => {
            let data = (error.kind() == crate::credential::CredentialErrorKind::Unsupported)
                .then(|| json!({ "code": "unsupported_platform" }));
            JsonRpcError {
                code: CREDENTIAL_UNAVAILABLE,
                message: error.to_string(),
                data,
            }
        }
        ManagerError::Invalid(detail) => invalid_params(&detail),
        ManagerError::Unavailable(detail) => JsonRpcError {
            code: SERVICE_UNAVAILABLE,
            message: detail,
            data: None,
        },
        // M4-05（ADR-0021）：委托 transport 的失败原样携带 -32018/-32019/-32020。
        ManagerError::Provider(code, detail) => JsonRpcError {
            code,
            message: detail,
            data: None,
        },
        ManagerError::Delivery(error) => internal(format!("发送失败: {}", error.detail)),
        ManagerError::Internal(detail) => internal(detail),
    }
}

fn require_manager(ctx: &Context) -> Result<Arc<crate::accounts::AccountManager>, JsonRpcError> {
    ctx.get::<crate::accounts::AccountManager>()
        .ok_or_else(|| unavailable("account manager（需要平台默认配置启动的 Agent）"))
}

fn ensure_secret_origin(origin: RequestOrigin) -> Result<(), JsonRpcError> {
    if origin.allows_secret_mutations() {
        return Ok(());
    }
    Err(JsonRpcError {
        code: INVALID_REQUEST,
        message: format!(
            "携带秘密的账户方法只接受同用户 Unix socket 传输（当前 {}）",
            origin.as_str()
        ),
        data: None,
    })
}

// —— 插件身份认证（ADR-0017）——

/// `authenticate` 只接受同用户 IPC；stdio/HTTP 会话恒为 `User` 主体。
fn ensure_auth_origin(origin: RequestOrigin) -> Result<(), JsonRpcError> {
    if matches!(
        origin,
        RequestOrigin::UnixSocket | RequestOrigin::NamedPipe
    ) {
        return Ok(());
    }
    Err(JsonRpcError {
        code: AUTH_UNSUPPORTED_ORIGIN,
        message: format!(
            "authenticate 仅支持 Unix socket / named pipe 来源（当前 {}）",
            origin.as_str()
        ),
        data: None,
    })
}

/// 凭证发放（revealPluginToken）允许两种同用户 IPC：插件凭证不经 Keychain，
/// Windows named pipe 无平台提示障碍（与账户秘密的来源门禁不同）。
fn ensure_plugin_secret_origin(origin: RequestOrigin) -> Result<(), JsonRpcError> {
    if matches!(
        origin,
        RequestOrigin::UnixSocket | RequestOrigin::NamedPipe
    ) {
        return Ok(());
    }
    Err(JsonRpcError {
        code: INVALID_REQUEST,
        message: format!(
            "插件凭证发放只接受同用户 Unix socket / named pipe 传输（当前 {}）",
            origin.as_str()
        ),
        data: None,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthenticateParams {
    token: String,
}

/// 绑定会话主体。通知形态不落绑定（无应答通道，调用方也不发送响应）；
/// `-32014` 一律标记 `close_after_reply`，绝不静默降级为 `User`。
fn authenticate_session(
    ctx: &Context,
    origin: RequestOrigin,
    session: &mut SessionAuth,
    params: &Value,
    is_notification: bool,
) -> Result<Value, JsonRpcError> {
    if is_notification {
        return Ok(json!({}));
    }
    ensure_auth_origin(origin)?;
    if session.principal() != Principal::User {
        session.close_after_reply = true;
        eprintln!("[maild/auth] 拒绝重复 authenticate（origin={}）", origin.as_str());
        return Err(JsonRpcError {
            code: AUTH_REJECTED,
            message: "会话已认证，不能重复 authenticate".into(),
            data: None,
        });
    }
    let params: AuthenticateParams = serde_json::from_value(params.clone())
        .map_err(|_| invalid_params("authenticate 参数无效"))?;
    let Some(seam) = ctx.get::<IdentitySeam>() else {
        return Err(JsonRpcError {
            code: AUTH_UNSUPPORTED_ORIGIN,
            message: "插件身份缝未装配".into(),
            data: None,
        });
    };
    match seam.verify(&params.token) {
        Ok(principal) => {
            if !session.principal.bind_once(principal) {
                session.close_after_reply = true;
                return Err(JsonRpcError {
                    code: AUTH_REJECTED,
                    message: "会话已认证，不能重复 authenticate".into(),
                    data: None,
                });
            }
            eprintln!(
                "[maild/auth] 会话绑定主体 {}（origin={}）",
                session.principal().as_str(),
                origin.as_str()
            );
            Ok(json!({}))
        }
        Err(VerifyError::Invalid) => {
            session.close_after_reply = true;
            eprintln!("[maild/auth] 凭证无效或已吊销（origin={}）", origin.as_str());
            Err(JsonRpcError {
                code: AUTH_REJECTED,
                message: "凭证无效或已吊销".into(),
                data: None,
            })
        }
        Err(VerifyError::Unavailable) => {
            eprintln!(
                "[maild/auth] 身份缝停摆，拒绝 authenticate（origin={}）",
                origin.as_str()
            );
            Err(JsonRpcError {
                code: AUTH_UNSUPPORTED_ORIGIN,
                message: "插件身份缝停摆".into(),
                data: None,
            })
        }
    }
}

/// 诊断方法：报告当前会话主体（未认证恒为 `user`）。
async fn whoami_session(session: &SessionAuth, params: &Value) -> HandlerResult {
    require_empty_params(params)?;
    Ok(json!({ "principal": session.principal().as_str() }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BootstrapSessionParams {
    frontend_id: String,
}

fn valid_bootstrap_frontend_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    !value.is_empty()
        && value.len() <= 128
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && !value.contains("..")
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// Phase 1c：连接级无令牌前端身份绑定（`bootstrapSession { frontend_id }`）。
///
/// 严格安全不变量（Claude B3 / Codex B2）：
/// - 仅限同用户流式 IPC（Unix socket / Windows named pipe，`ensure_plugin_secret_origin`），
///   严禁 HTTP 与 stdio；
/// - 仅限连接首帧、禁止通知形态（必须非空 `id`）、禁止非 `User` 主体或重复调用；
/// - 任意失败一律置 `session.close_after_reply = true` 立即关闭连接，绝不回落 `User`；
/// - 零令牌发放、零 `plugin_auth.toml` 写入与 `fsync`，完整保留 `revealPluginToken` 吊销语义；
/// - fail-closed 核验权威 `FrontendBroker` 与 `IdentitySeam`，不可逆降权为
///   `Principal::Frontend(frontend_id)` 并解除 `PendingAuth` 推送门控后，才按新主体有效
///   capability 构造过滤后的最小启动元数据（绝不以 `User` 构造后透传，绝不含代理密码或消费 `OpenIntent`）。
async fn bootstrap_session_rpc(
    ctx: &Context,
    origin: RequestOrigin,
    session: &mut SessionAuth,
    control: Option<&ControlLane>,
    request: &JsonRpcRequest,
    is_first_frame: bool,
) -> DispatchResponse {
    let reply_id = if valid_request_id(&request.id) {
        request.id.clone()
    } else {
        Value::Null
    };
    let fail = |session: &mut SessionAuth, error: JsonRpcError| {
        session.close_after_reply = true;
        DispatchResponse::err(reply_id.clone(), error)
    };

    // 1. 禁止通知形态（缺 id 或 id=null）与非法 JSON-RPC 2.0 形态。
    if request.id.is_null() || !validate_request_shape(request) {
        return fail(
            session,
            JsonRpcError {
                code: INVALID_REQUEST,
                message: "bootstrapSession 必须是带非空 id 的合法 JSON-RPC 2.0 请求（禁止通知形态）"
                    .into(),
                data: None,
            },
        );
    }

    // 2. MethodPolicy::UserOnly：已降权主体（重复调用 / authenticate 后调用）返回 -32016、记拒并关闭。
    if let Err(error) = ensure_principal_allowed(ctx, session, "bootstrapSession") {
        return fail(session, error);
    }

    // 3. 严格首帧门禁（在读循环最外层与 SessionAuth 双重约束）。
    if !is_first_frame {
        eprintln!(
            "[maild/auth] 拒绝非首帧 bootstrapSession（origin={}）",
            origin.as_str()
        );
        return fail(
            session,
            JsonRpcError {
                code: AUTH_REJECTED,
                message: "bootstrapSession 仅允许作为连接首帧请求".into(),
                data: None,
            },
        );
    }

    // 4. 来源门禁：仅同用户 Unix socket / Windows named pipe；严格拒绝 HTTP 与 stdio。
    if let Err(error) = ensure_plugin_secret_origin(origin) {
        return fail(session, error);
    }

    // 5. 严格参数校验（deny_unknown_fields；拒绝非法 id 与内置恢复 id）。
    let params: BootstrapSessionParams = match serde_json::from_value(request.params.clone()) {
        Ok(params) => params,
        Err(_) => return fail(session, invalid_params("bootstrapSession 参数无效")),
    };
    if !valid_bootstrap_frontend_id(&params.frontend_id)
        || is_builtin_frontend(&params.frontend_id)
    {
        return fail(
            session,
            invalid_params("bootstrapSession frontend_id 无效或不可绑定"),
        );
    }

    // 6. 权威前端目录 fail-closed 核验：目录停摆/非权威 → -32015；未安装/已移除/损坏 → -32602。
    let Some(broker) = ctx.get::<crate::frontend::FrontendBroker>() else {
        return fail(
            session,
            JsonRpcError {
                code: AUTH_UNSUPPORTED_ORIGIN,
                message: "前端目录服务未装配".into(),
                data: None,
            },
        );
    };
    if !broker.permits_package_mutation() {
        return fail(
            session,
            JsonRpcError {
                code: AUTH_UNSUPPORTED_ORIGIN,
                message: "前端目录不可用，拒绝 bootstrapSession".into(),
                data: None,
            },
        );
    }
    if broker.api_capabilities_of(&params.frontend_id).is_none() {
        return fail(session, invalid_params("前端包未安装或不在权威目录中"));
    }

    // 7. 权威身份缝只读 fail-closed 核验（零盘写、零 fsync、不改动 plugin_auth.toml）。
    let Some(seam) = ctx.get::<IdentitySeam>() else {
        return fail(
            session,
            JsonRpcError {
                code: AUTH_UNSUPPORTED_ORIGIN,
                message: "插件身份缝未装配".into(),
                data: None,
            },
        );
    };
    if let Err(error) = seam.verify_registered(PluginKind::Frontend, &params.frontend_id) {
        return match error {
            RotateError::UnknownId => fail(session, invalid_params("前端包未安装或没有身份条目")),
            RotateError::Unavailable => fail(
                session,
                JsonRpcError {
                    code: AUTH_UNSUPPORTED_ORIGIN,
                    message: "插件身份缝停摆".into(),
                    data: None,
                },
            ),
        };
    }

    // 8. 原子、不可逆降权：Principal::User → Principal::Frontend(frontend_id)。
    let bound_principal = Principal::Frontend(params.frontend_id.clone());
    if !session.principal.bind_once(bound_principal.clone()) {
        return fail(
            session,
            JsonRpcError {
                code: AUTH_REJECTED,
                message: "会话已绑定主体，不能重复 bootstrapSession".into(),
                data: None,
            },
        );
    }
    // 严格在主体不可逆写入之后，清空预降权敏感队列并开启按新主体 capability 过滤的常规推送。
    if let Some(control) = control {
        session.activate_default_pushes_if_pending(control);
    }
    eprintln!(
        "[maild/auth] 会话经 bootstrapSession 绑定主体 {}（origin={}）",
        bound_principal.as_str(),
        origin.as_str()
    );

    // 9. 严格在降权之后，按新主体有效 capability 逐段构造响应（绝不以 User 构造）。
    let can_read_messages = principal_has_capability(ctx, &bound_principal, "messages_read");
    let agent_info = build_agent_info_payload();
    let locale = ctx.get::<LocalePreference>().map(|pref| pref.view());
    let (accounts, status) = if can_read_messages {
        let accounts_vec = account_states_typed(ctx);
        // O(1) 读取 `folder_stats` 物化可见总数（零 `SCAN messages`），避免冷盘首连扫描主表 B-tree。
        let message_count = match ctx.get::<Store>() {
            Some(store) => tokio::task::spawn_blocking(move || {
                store.visible_message_count().unwrap_or(0)
            })
            .await
            .unwrap_or(0),
            None => 0,
        };
        let status_payload = BootstrapSessionStatusPayload {
            version: env!("CARGO_PKG_VERSION"),
            accounts: accounts_vec.clone(),
            message_count,
        };
        (Some(accounts_vec), Some(status_payload))
    } else {
        (None, None)
    };

    DispatchResponse::ok_direct(
        reply_id,
        DirectResult::BootstrapSession(Box::new(BootstrapSessionPayload {
            principal: bound_principal.as_str(),
            agent_info,
            locale,
            accounts,
            status,
        })),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevealPluginTokenParams {
    id: String,
    /// 缺省 `plugin`；`frontend` 用于 on_demand 前端包。
    #[serde(default)]
    kind: Option<String>,
}

// —— 插件安装事务（ADR-0019）：全部方法落 ADR-0018 表外默认 = UserOnly ——

fn transaction_error(reason: String) -> JsonRpcError {
    JsonRpcError {
        code: PLUGIN_TRANSACTION_FAILED,
        message: reason,
        data: None,
    }
}

fn install_root_of(ctx: &Context, kind: crate::plugin_transactions::TxKind) -> Result<PathBuf, JsonRpcError> {
    match kind {
        crate::plugin_transactions::TxKind::External => Ok(ctx
            .get::<crate::external::ExternalInstallRoot>()
            .ok_or_else(|| unavailable("external"))?
            .root
            .clone()),
        crate::plugin_transactions::TxKind::Frontend => Ok(ctx
            .get::<crate::frontend::FrontendInstallRoot>()
            .ok_or_else(|| unavailable("frontend"))?
            .0
            .clone()),
    }
}

/// 事务落盘后的生效步骤：external 差异化 refresh；frontend 重扫目录、
/// 热替换快照并对账身份条目。
async fn apply_post_transaction(
    ctx: &Context,
    kind: crate::plugin_transactions::TxKind,
) -> Result<(), JsonRpcError> {
    match kind {
        crate::plugin_transactions::TxKind::External => {
            if let Some(manager) = ctx.get::<crate::external::ExternalPluginManager>() {
                manager.refresh().await.map_err(transaction_error)?;
            }
        }
        crate::plugin_transactions::TxKind::Frontend => {
            if let Some(broker) = ctx.get::<crate::frontend::FrontendBroker>() {
                let root = ctx.get::<crate::frontend::FrontendInstallRoot>().map(|r| r.0.clone());
                broker
                    .reload_from_disk(root.as_deref())
                    .map_err(transaction_error)?;
                if let Some(seam) = ctx.get::<IdentitySeam>() {
                    let ids: Vec<String> = broker
                        .frontend_ids()
                        .into_iter()
                        .filter(|id| !is_builtin_frontend(id))
                        .collect();
                    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
                    let _ = seam.reconcile(PluginKind::Frontend, &refs);
                }
            }
        }
    }
    Ok(())
}

// Package mutation and default selection share one serial publication lane.
static PLUGIN_MUTATION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn stop_managed_agent(ctx: &Context, origin: RequestOrigin, params: &Value) -> HandlerResult {
    if !matches!(origin, RequestOrigin::UnixSocket | RequestOrigin::NamedPipe) {
        return Err(invalid_params("后台停止仅接受同用户本地 IPC"));
    }
    require_empty_params(params)?;
    let control = ctx.get::<crate::agent_control::ManagedAgentControl>()
        .ok_or_else(|| unavailable("platform Agent control"))?;
    // Push `agent/stopping` to authenticated frontend streams first, so they spend the drain
    // window flushing drafts and leaving the Dock instead of discovering a dead socket.
    ctx.emit_agent_stopping();
    control.request_stop();
    Ok(json!({"stopping":true}))
}

/// All frontend writers retain filesystem ownership even if their plugin is being unloaded.
/// Roots outlive broker services during LIFO teardown; a root alone never authorizes a write.
fn frontend_mutation_lease(
    ctx: &Context,
    kind: crate::plugin_transactions::TxKind,
) -> Result<Option<Arc<crate::frontend::FrontendDirectoryLease>>, JsonRpcError> {
    if kind == crate::plugin_transactions::TxKind::External {
        return Ok(None);
    }
    let lease = ctx
        .get::<crate::frontend::FrontendDirectoryLease>()
        .ok_or_else(|| unavailable("frontend directory lease"))?;
    let broker = ctx.get::<crate::frontend::FrontendBroker>()
        .ok_or_else(|| unavailable("frontend"))?;
    if !broker.permits_package_mutation() { return Err(transaction_error("前端目录处于恢复状态，未执行包变更".into())); }
    Ok(Some(lease))
}

/// Native launcher only: rerun the startup refresh (newer or same-version-different-build bundled
/// frontend) for an Agent that outlived an app reinstall. Unlike repair, the persisted default
/// selection is left untouched.
async fn resync_builtin_frontend(
    ctx: &Context,
    origin: RequestOrigin,
    params: &Value,
) -> HandlerResult {
    if !matches!(origin, RequestOrigin::UnixSocket | RequestOrigin::NamedPipe) {
        return Err(invalid_params("内置前端同步只接受同用户本地 IPC"));
    }
    require_empty_params(params)?;
    let transaction = PLUGIN_MUTATION.lock().await;
    let source = ctx
        .get::<crate::recovery::BundledFrontend>()
        .ok_or_else(|| unavailable("bundled frontend recovery"))?;
    let root = install_root_of(ctx, crate::plugin_transactions::TxKind::Frontend)?;
    let broker = ctx
        .get::<crate::frontend::FrontendBroker>()
        .ok_or_else(|| unavailable("frontend"))?;
    let directory_lease = ctx
        .get::<crate::frontend::FrontendDirectoryLease>()
        .ok_or_else(|| unavailable("frontend directory lease"))?;
    tokio::task::spawn_blocking(move || {
        let _transaction = transaction;
        let _directory_lease = directory_lease;
        let outcome = match source.refresh(&root) {
            Ok(outcome) => outcome,
            Err(error) => {
                // A failure past the backup rename can leave the package missing on disk; never
                // keep advertising it from the stale in-memory catalog.
                let _ = broker.reload_from_disk(Some(&root));
                return Err(transaction_error(error));
            }
        };
        let replaced = !matches!(
            outcome,
            crate::recovery::RefreshOutcome::Absent | crate::recovery::RefreshOutcome::Kept
        );
        let ids = vec![crate::recovery::BUNDLED_FRONTEND_ID];
        let mut replaced_ids = Vec::new();
        if replaced {
            replaced_ids.push(crate::recovery::BUNDLED_FRONTEND_ID);
            broker.reload_from_disk(Some(&root)).map_err(|_| {
                transaction_error("前端已同步到磁盘，后台目录刷新失败，请重启后台".into())
            })?;
        }
        Ok(json!({
            "id": crate::recovery::BUNDLED_FRONTEND_ID,
            "ids": ids,
            "replaced": replaced,
            "replaced_ids": replaced_ids,
        }))
    })
    .await
    .map_err(|_| transaction_error("同步执行中断，磁盘状态不确定，请检查后台后再操作".into()))?
}

/// Native maintenance only: no package path supplied by a webview, plugin, HTTP or stdio caller.
async fn repair_builtin_frontend(
    ctx: &Context,
    origin: RequestOrigin,
    params: &Value,
) -> HandlerResult {
    if !matches!(origin, RequestOrigin::UnixSocket | RequestOrigin::NamedPipe) {
        return Err(invalid_params("内置前端修复只接受同用户本地 IPC"));
    }
    require_empty_params(params)?;
    let transaction = PLUGIN_MUTATION.lock().await;
    let source = ctx
        .get::<crate::recovery::BundledFrontend>()
        .ok_or_else(|| unavailable("bundled frontend recovery"))?;
    let root = install_root_of(ctx, crate::plugin_transactions::TxKind::Frontend)?;
    let broker = ctx
        .get::<crate::frontend::FrontendBroker>()
        .ok_or_else(|| unavailable("frontend"))?;
    let identity = ctx.get::<IdentitySeam>();
    let directory_lease = ctx
        .get::<crate::frontend::FrontendDirectoryLease>()
        .ok_or_else(|| unavailable("frontend directory lease"))?;
    // Copy/fsync may take time. Keep the publication lane, but never stall receive/API tasks.
    tokio::task::spawn_blocking(move || {
        // A disconnected client must not release the lane while copying still runs. Move the
        // lease AND snapshot refresh into the uncancellable blocking job.
        let _transaction = transaction;
        let _directory_lease = directory_lease;
        let outcome = source.repair(&root).map_err(transaction_error)?;
        broker.reload_after_repair(&root, &outcome.id).map_err(|_| {
            transaction_error("前端已恢复到磁盘，后台目录刷新失败，请重启后台".into())
        })?;
        if let Some(seam) = identity {
            let ids: Vec<String> = broker
                .frontend_ids()
                .into_iter()
                .filter(|id| !is_builtin_frontend(id))
                .collect();
            let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
            seam.reconcile(PluginKind::Frontend, &refs)
                .map_err(|_| transaction_error("前端已恢复，身份对账失败，请重启后台".into()))?;
        }
        serde_json::to_value(outcome).map_err(|_| internal("恢复结果序列化失败".into()))
    })
    .await
    .map_err(|_| transaction_error("修复执行中断，磁盘状态不确定，请检查后台后再操作".into()))?
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallRootParams { kind: Option<String> }
async fn plugin_install_root(ctx: &Context, params: &Value) -> HandlerResult {
    let p: InstallRootParams = serde_json::from_value(params.clone()).map_err(|_| invalid_params("kind 无效"))?;
    let kind = crate::plugin_transactions::TxKind::parse(p.kind.as_deref()).ok_or_else(|| invalid_params("kind 无效"))?;
    Ok(json!({"root": install_root_of(ctx, kind)?}))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewPackageParams { kind: Option<String>, staging: Option<String>, rollback_id: Option<String> }
async fn preview_plugin_package(ctx: &Context, params: &Value) -> HandlerResult {
    let _transaction = PLUGIN_MUTATION.lock().await;
    let p: PreviewPackageParams = serde_json::from_value(params.clone()).map_err(|_| invalid_params("预览参数无效"))?;
    let kind = crate::plugin_transactions::TxKind::parse(p.kind.as_deref()).ok_or_else(|| invalid_params("kind 无效"))?;
    let info = crate::plugin_transactions::preview(&install_root_of(ctx,kind)?,kind,p.staging.as_deref(),p.rollback_id.as_deref()).map_err(transaction_error)?;
    Ok(json!(info))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DefaultFrontendParams { id: String }
async fn set_default_frontend(ctx: &Context, params: &Value) -> HandlerResult {
    let _transaction = PLUGIN_MUTATION.lock().await;
    let _lease = frontend_mutation_lease(ctx, crate::plugin_transactions::TxKind::Frontend)?;
    let p: DefaultFrontendParams = serde_json::from_value(params.clone()).map_err(|_| invalid_params("前端 id 无效"))?;
    let broker = ctx.get::<crate::frontend::FrontendBroker>().ok_or_else(|| unavailable("frontend"))?;
    broker.set_default(&p.id).map_err(transaction_error)?;
    Ok(json!({"default":broker.default_frontend(),"persisted":true}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommitPluginInstallParams {
    /// 缺省 `plugin`；`frontend` 用于前端包。
    #[serde(default)]
    kind: Option<String>,
    staging: String,
    #[serde(default)]
    expected_preview: Option<maild_client::PackagePreview>,
}

async fn commit_plugin_install(ctx: &Context, params: &Value) -> HandlerResult {
    let _transaction = PLUGIN_MUTATION.lock().await;
    let params: CommitPluginInstallParams = serde_json::from_value(params.clone())
        .map_err(|_| invalid_params("commitPluginInstall 参数无效"))?;
    let kind = crate::plugin_transactions::TxKind::parse(params.kind.as_deref())
        .ok_or_else(|| invalid_params("未知 kind"))?;
    let _lease = frontend_mutation_lease(ctx, kind)?;
    let root = install_root_of(ctx, kind)?;
    if let Some(expected) = &params.expected_preview {
        let actual = crate::plugin_transactions::preview(&root, kind, Some(&params.staging), None).map_err(transaction_error)?;
        if &actual != expected { return Err(transaction_error("安装内容已变化，请重新确认".into())); }
    }
    let outcome = crate::plugin_transactions::commit_install(&root, kind, &params.staging)
        .map_err(transaction_error)?;
    apply_post_transaction(ctx, kind).await?;
    eprintln!(
        "[maild/auth] 插件事务完成: {} {}（{}）",
        outcome.action, outcome.id, outcome.version
    );
    serde_json::to_value(outcome).map_err(|_| internal("事务结果序列化失败".into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PluginIdParams {
    #[serde(default)]
    kind: Option<String>,
    id: String,
    #[serde(default)]
    expected_preview: Option<maild_client::PackagePreview>,
}

async fn remove_plugin(ctx: &Context, params: &Value) -> HandlerResult {
    let _transaction = PLUGIN_MUTATION.lock().await;
    let params: PluginIdParams = serde_json::from_value(params.clone())
        .map_err(|_| invalid_params("removePlugin 参数无效"))?;
    let kind = crate::plugin_transactions::TxKind::parse(params.kind.as_deref())
        .ok_or_else(|| invalid_params("未知 kind"))?;
    let _lease = frontend_mutation_lease(ctx, kind)?;
    let root = install_root_of(ctx, kind)?;
    if kind == crate::plugin_transactions::TxKind::Frontend {
        let broker = ctx.get::<crate::frontend::FrontendBroker>()
            .ok_or_else(|| unavailable("frontend"))?;
        if !broker.can_remove(&params.id) {
            return Err(transaction_error("请先选择其他默认前端；状态不确定时请先恢复后台".into()));
        }
    }
    // Persist disabled intent before moving the package: a crash after removal must not leave
    // a missing enabled id that prevents the next daemon startup. Failed removal stays disabled.
    if kind == crate::plugin_transactions::TxKind::External {
        if let Some(manager) = ctx.get::<crate::external::ExternalPluginManager>() {
            if manager.status(None, None).plugins.iter().any(|p| p.id == params.id && p.enabled) {
                manager.set_enabled(&params.id, false).await.map_err(transaction_error)?;
            }
        }
    }
    crate::plugin_transactions::remove_package(&root, &params.id).map_err(transaction_error)?;
    apply_post_transaction(ctx, kind).await?;
    Ok(json!({ "removed": params.id }))
}

async fn rollback_plugin(ctx: &Context, params: &Value) -> HandlerResult {
    let _transaction = PLUGIN_MUTATION.lock().await;
    let params: PluginIdParams = serde_json::from_value(params.clone())
        .map_err(|_| invalid_params("rollbackPlugin 参数无效"))?;
    let kind = crate::plugin_transactions::TxKind::parse(params.kind.as_deref())
        .ok_or_else(|| invalid_params("未知 kind"))?;
    let _lease = frontend_mutation_lease(ctx, kind)?;
    let root = install_root_of(ctx, kind)?;
    if let Some(expected) = &params.expected_preview {
        let actual = crate::plugin_transactions::preview(&root, kind, None, Some(&params.id)).map_err(transaction_error)?;
        if &actual != expected { return Err(transaction_error("回滚内容已变化，请重新确认".into())); }
    }
    let version = crate::plugin_transactions::rollback_package(&root, kind, &params.id)
        .map_err(transaction_error)?;
    apply_post_transaction(ctx, kind).await?;
    Ok(json!({ "id": params.id, "version": version }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetPluginEnabledParams {
    id: String,
    enabled: bool,
}

async fn set_plugin_enabled(ctx: &Context, params: &Value) -> HandlerResult {
    let _transaction = PLUGIN_MUTATION.lock().await;
    let params: SetPluginEnabledParams = serde_json::from_value(params.clone())
        .map_err(|_| invalid_params("setPluginEnabled 参数无效"))?;
    let manager = ctx
        .get::<crate::external::ExternalPluginManager>()
        .ok_or_else(|| unavailable("external"))?;
    manager
        .set_enabled(&params.id, params.enabled)
        .await
        .map_err(transaction_error)?;
    Ok(json!({ "id": params.id, "enabled": params.enabled }))
}

async fn refresh_plugins(ctx: &Context, params: &Value) -> HandlerResult {
    let _transaction = PLUGIN_MUTATION.lock().await;
    require_empty_params(params)?;
    let mut external = json!({});
    if let Some(manager) = ctx.get::<crate::external::ExternalPluginManager>() {
        let report = manager.refresh().await.map_err(transaction_error)?;
        external = serde_json::to_value(report).unwrap_or(json!({}));
    }
    let mut frontend = json!({});
    if let Some(broker) = ctx.get::<crate::frontend::FrontendBroker>() {
        let root = ctx.get::<crate::frontend::FrontendInstallRoot>().map(|r| r.0.clone());
        match broker.reload_from_disk(root.as_deref()) {
            Ok(()) => {
                if let Some(seam) = ctx.get::<IdentitySeam>() {
                    let ids: Vec<String> = broker
                        .frontend_ids()
                        .into_iter()
                        .filter(|id| !is_builtin_frontend(id))
                        .collect();
                    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
                    let _ = seam.reconcile(PluginKind::Frontend, &refs);
                }
                frontend = json!({ "reloaded": true });
            }
            Err(reason) => frontend = json!({ "reloaded": false, "detail": reason }),
        }
    }
    Ok(json!({ "external": external, "frontend": frontend }))
}

/// reveal 即轮换：每次生成新凭证、旧凭证对新连接失效，明文只在本次应答出现。
async fn reveal_plugin_token(
    ctx: &Context,
    origin: RequestOrigin,
    params: &Value,
) -> Result<Value, JsonRpcError> {
    ensure_plugin_secret_origin(origin)?;
    let params: RevealPluginTokenParams = serde_json::from_value(params.clone())
        .map_err(|_| invalid_params("revealPluginToken 参数无效"))?;
    let kind = match params.kind.as_deref() {
        None | Some("plugin") => PluginKind::External,
        Some("frontend") => PluginKind::Frontend,
        Some(other) => return Err(invalid_params(&format!("未知 kind: {other}"))),
    };
    let seam = ctx.get::<IdentitySeam>().ok_or_else(|| JsonRpcError {
        code: AUTH_UNSUPPORTED_ORIGIN,
        message: "插件身份缝未装配".into(),
        data: None,
    })?;
    let token = seam.reveal(kind, &params.id).map_err(|error| match error {
        RotateError::UnknownId => invalid_params("插件未安装或没有身份条目"),
        RotateError::Unavailable => JsonRpcError {
            code: AUTH_UNSUPPORTED_ORIGIN,
            message: "插件身份缝停摆".into(),
            data: None,
        },
    })?;
    eprintln!(
        "[maild/auth] 凭证已轮换并发放 {}:{}（origin={}）",
        kind.as_str(),
        params.id,
        origin.as_str()
    );
    Ok(json!({ "token": token }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListAccountProfilesParams {
    #[serde(default)]
    include_archived: Option<bool>,
}

async fn list_account_profiles(ctx: &Context, params: &Value) -> HandlerResult {
    let params: ListAccountProfilesParams = serde_json::from_value(params.clone())
        .map_err(|_| invalid_params("参数只允许 include_archived 布尔值"))?;
    let manager = require_manager(ctx)?;
    // 严格只读内存缓存（未命中返回 "unknown" 并后台刷新），绝不在单线程 reactor 触发同步 Keychain IPC。
    Ok(json!({
        "profiles": manager.profiles_view(params.include_archived.unwrap_or(false)),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OAuthStartParams {
    provider: String,
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    expected_revision: Option<u64>,
    #[serde(default)]
    email_hint: Option<String>,
    #[serde(default)]
    client_id_override: Option<String>,
}

async fn oauth_start_rpc(
    ctx: &Context,
    origin: RequestOrigin,
    session: &SessionAuth,
    params: &Value,
) -> HandlerResult {
    oauth_start_rpc_detached(ctx, origin, session.session_id(), session.principal(), params).await
}

async fn oauth_start_rpc_detached(
    ctx: &Context,
    origin: RequestOrigin,
    session_id: u64,
    principal: Principal,
    params: &Value,
) -> HandlerResult {
    ensure_secret_origin(origin)?;
    let params: OAuthStartParams =
        serde_json::from_value(params.clone()).map_err(|_| invalid_params("oauthStart 参数无效"))?;
    let manager = require_manager(ctx)?;
    let outcome = manager
        .start_oauth_flow(
            session_id,
            principal,
            &params.provider,
            params.account_id.as_deref(),
            params.expected_revision,
            params.email_hint.as_deref(),
            params.client_id_override.as_deref(),
        )
        .await
        .map_err(account_error)?;
    serde_json::to_value(outcome).map_err(|_| internal("oauthStart 结果序列化失败".into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OAuthFlowIdParams {
    flow_id: String,
}

fn oauth_flow_rpc_error(error: crate::oauth_flow::OAuthFlowError) -> JsonRpcError {
    use crate::oauth_flow::OAuthFlowError;
    match error {
        OAuthFlowError::UnsupportedPlatform(message) => JsonRpcError {
            code: CREDENTIAL_UNAVAILABLE,
            message,
            data: Some(json!({ "code": "unsupported_platform" })),
        },
        OAuthFlowError::Invalid(message) => invalid_params(&message),
        OAuthFlowError::NotFound(message) => JsonRpcError {
            code: ACCOUNT_NOT_FOUND,
            message,
            data: None,
        },
        OAuthFlowError::Forbidden(message) => JsonRpcError {
            code: METHOD_NOT_PERMITTED,
            message,
            data: None,
        },
        OAuthFlowError::Conflict(message) | OAuthFlowError::TooManyActive(message) => JsonRpcError {
            code: ACCOUNT_CONFLICT,
            message,
            data: None,
        },
        OAuthFlowError::Unavailable(message) => JsonRpcError {
            code: SERVICE_UNAVAILABLE,
            message,
            data: None,
        },
        OAuthFlowError::Internal(message) => internal(message),
    }
}

async fn oauth_status_rpc(
    ctx: &Context,
    origin: RequestOrigin,
    session: &SessionAuth,
    params: &Value,
) -> HandlerResult {
    ensure_secret_origin(origin)?;
    let params: OAuthFlowIdParams =
        serde_json::from_value(params.clone()).map_err(|_| invalid_params("oauthStatus 参数无效"))?;
    if params.flow_id.is_empty() {
        return Err(invalid_params("flow_id 不能为空"));
    }
    let manager = require_manager(ctx)?;
    let status = manager
        .oauth_flows()
        .flow_status(session.session_id(), &session.principal(), &params.flow_id)
        .map_err(oauth_flow_rpc_error)?;
    serde_json::to_value(status).map_err(|_| internal("oauthStatus 结果序列化失败".into()))
}

async fn oauth_cancel_rpc(
    ctx: &Context,
    origin: RequestOrigin,
    session: &SessionAuth,
    params: &Value,
) -> HandlerResult {
    ensure_secret_origin(origin)?;
    let params: OAuthFlowIdParams =
        serde_json::from_value(params.clone()).map_err(|_| invalid_params("oauthCancel 参数无效"))?;
    if params.flow_id.is_empty() {
        return Err(invalid_params("flow_id 不能为空"));
    }
    let manager = require_manager(ctx)?;
    let cancelled = manager
        .oauth_flows()
        .cancel_flow(session.session_id(), &session.principal(), &params.flow_id)
        .map_err(oauth_flow_rpc_error)?;
    Ok(json!({ "flow_id": params.flow_id, "cancelled": cancelled }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProbeAccountParams {
    draft: crate::accounts::AccountDraft,
    #[serde(default)]
    credentials: crate::accounts::AccountCredentials,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    expected_revision: Option<u64>,
    #[serde(default)]
    oauth_grant_id: Option<String>,
}

async fn probe_account_rpc(
    ctx: &Context,
    origin: RequestOrigin,
    session: &SessionAuth,
    params: &Value,
) -> HandlerResult {
    probe_account_rpc_detached(ctx, origin, session.session_id(), session.principal(), params).await
}

async fn probe_account_rpc_detached(
    ctx: &Context,
    origin: RequestOrigin,
    session_id: u64,
    principal: Principal,
    params: &Value,
) -> HandlerResult {
    ensure_secret_origin(origin)?;
    let params: ProbeAccountParams =
        serde_json::from_value(params.clone()).map_err(|_| invalid_params("draft/credentials 参数无效"))?;
    let manager = require_manager(ctx)?;
    let target = match (params.id.as_deref(), params.expected_revision) {
        (None, None) => None,
        (Some(id), Some(revision)) if !id.is_empty() && revision > 0 => Some((id, revision)),
        _ => return Err(invalid_params("已有账户探测须同时提供 id 和 expected_revision")),
    };
    let report = if let Some(grant_id) = params.oauth_grant_id.as_deref() {
        if grant_id.is_empty() {
            return Err(invalid_params("oauth_grant_id 不能为空"));
        }
        manager
            .probe_account_with_oauth(
                session_id,
                &principal,
                grant_id,
                target,
                &params.draft,
                &params.credentials,
            )
            .await
    } else {
        match target {
            None => manager.probe_account(&params.draft, &params.credentials).await,
            Some((id, revision)) => {
                manager
                    .probe_existing_account(id, revision, &params.draft, &params.credentials)
                    .await
            }
        }
    }
    .map_err(account_error)?;
    serde_json::to_value(report).map_err(|_| internal("探测结果序列化失败".into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateAccountParams {
    draft: crate::accounts::AccountDraft,
    #[serde(default)]
    credentials: crate::accounts::AccountCredentials,
    #[serde(default)]
    oauth_grant_id: Option<String>,
}

async fn create_account_rpc(
    ctx: &Context,
    origin: RequestOrigin,
    session: &SessionAuth,
    params: &Value,
) -> HandlerResult {
    ensure_secret_origin(origin)?;
    let params: CreateAccountParams =
        serde_json::from_value(params.clone()).map_err(|_| invalid_params("draft/credentials 参数无效"))?;
    let manager = require_manager(ctx)?;
    let (profile, active) = if let Some(grant_id) = params.oauth_grant_id.as_deref() {
        if grant_id.is_empty() {
            return Err(invalid_params("oauth_grant_id 不能为空"));
        }
        manager
            .create_account_with_oauth(
                session.session_id(),
                &session.principal(),
                grant_id,
                params.draft,
                params.credentials,
            )
            .await
    } else {
        manager
            .create_account(params.draft, params.credentials)
            .await
    }
    .map_err(account_error)?;
    // 严格只读内存缓存（createAccount 刚写入凭据已预热缓存位，绝不触发同步 Keychain IPC）。
    let view = manager
        .profiles_view(true)
        .into_iter()
        .find(|view| view.id == profile.id)
        .map(serde_json::to_value)
        .transpose()
        .map_err(|_| internal("profile 序列化失败".into()))?;
    Ok(json!({ "profile": view, "persisted": true, "active": active }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateAccountParams {
    id: String,
    expected_revision: u64,
    patch: crate::accounts::AccountPatch,
    #[serde(default)]
    credentials: Option<crate::accounts::AccountCredentials>,
    #[serde(default)]
    oauth_grant_id: Option<String>,
}

async fn update_account_rpc(
    ctx: &Context,
    origin: RequestOrigin,
    session: &SessionAuth,
    params: &Value,
) -> HandlerResult {
    let params: UpdateAccountParams =
        serde_json::from_value(params.clone()).map_err(|_| invalid_params("update 参数无效"))?;
    // 携带新密码或 OAuth2 授权句柄的更新一律受同用户 secret origin 限制；纯资料编辑走任意本地传输。
    if params.credentials.is_some() || params.oauth_grant_id.is_some() {
        ensure_secret_origin(origin)?;
    }
    let manager = require_manager(ctx)?;
    let view = if let Some(grant_id) = params.oauth_grant_id.as_deref() {
        if grant_id.is_empty() {
            return Err(invalid_params("oauth_grant_id 不能为空"));
        }
        manager
            .update_account_with_oauth(
                session.session_id(),
                &session.principal(),
                &params.id,
                params.expected_revision,
                params.patch,
                params.credentials,
                grant_id,
            )
            .await
    } else {
        manager
            .update_account(
                &params.id,
                params.expected_revision,
                params.patch,
                params.credentials,
            )
            .await
    }
    .map_err(account_error)?;
    serde_json::to_value(view).map_err(|_| internal("profile 序列化失败".into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetAccountEnabledParams {
    id: String,
    expected_revision: u64,
    enabled: bool,
}

async fn set_account_enabled_rpc(ctx: &Context, params: &Value) -> HandlerResult {
    let params: SetAccountEnabledParams =
        serde_json::from_value(params.clone()).map_err(|_| invalid_params("enabled 参数无效"))?;
    let manager = require_manager(ctx)?;
    let view = manager
        .set_account_enabled(&params.id, params.expected_revision, params.enabled)
        .await
        .map_err(account_error)?;
    serde_json::to_value(view).map_err(|_| internal("profile 序列化失败".into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveAccountParams {
    id: String,
    expected_revision: u64,
}

async fn remove_account_rpc(ctx: &Context, params: &Value) -> HandlerResult {
    let params: RemoveAccountParams =
        serde_json::from_value(params.clone()).map_err(|_| invalid_params("remove 参数无效"))?;
    let manager = require_manager(ctx)?;
    let outcome = manager
        .remove_account(&params.id, params.expected_revision)
        .await
        .map_err(account_error)?;
    serde_json::to_value(outcome).map_err(|_| internal("remove 结果序列化失败".into()))
}


async fn send_from_account_rpc(ctx: &Context, params: &Value) -> HandlerResult {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    if object.keys().any(|key| !COMPOSE_KEYS.contains(&key.as_str())) {
        return Err(invalid_params("sendFromAccount 参数无效"));
    }
    let account = object
        .get("account")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_params("`account` 必填"))?
        .to_owned();
    let from_address = match object.get("from_address") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        Some(_) => return Err(invalid_params("`from_address` 必须是非空字符串或 null")),
    };
    // From 由 manager 解析（别名校验），这里只用 account 占位生成一次草稿。
    let draft = build_outgoing(ctx, object, "draft@invalid")?;
    let manager = require_manager(ctx)?;
    let raw = manager
        .send_message_from_account(&account, &draft, from_address.as_deref())
        .await
        .map_err(account_error)?;
    let archived = queue_sent_append(ctx, &account, &raw);
    Ok(json!({ "ok": true, "archived": archived }))
}

struct DraftDeliveryGuard {
    store: std::sync::Weak<Store>,
    ctx: Context,
    id: String,
    account: String,
    version: u64,
    settled: bool,
}
impl Drop for DraftDeliveryGuard {
    fn drop(&mut self) {
        if !self.settled {
            if let Some(store) = self.store.upgrade() {
                if let Ok(DraftWrite::Saved(saved)) =
                    store.settle_draft_send(&self.id, self.version, "unknown", None, unix_now())
                {
                    self.ctx.emit::<DraftStateChanged>(DraftStateEvent {
                        id: saved.id,
                        account: saved.account,
                        version: saved.version,
                        send_state: saved.send_state,
                        sent_archive: saved.sent_archive,
                    });
                } else {
                    self.ctx.emit::<DraftStateChanged>(DraftStateEvent {
                        id: self.id.clone(),
                        account: self.account.clone(),
                        version: self.version,
                        send_state: "unknown".into(),
                        sent_archive: None,
                    });
                }
            }
        }
    }
}

/// `sendDraft` / `resolveDraftSend`（P0-2 异步投递解耦）：
/// - `claim_draft_send` 将草稿锁定为 `sending` 后立即返回给调用方，绝不在复用 UDS 上阻塞 SMTP 上行；
/// - 实际投递交由独立 detached 后台任务执行（每账户发信信号量与全局 4 槽目录锁隔离），
///   依托 `Transport` 自身的步骤/DATA 预算（大附件最长 15 分钟）与 `DraftDeliveryGuard` 安全收尾；
/// - 投递落定（`sent` / `failed` / `unknown`）后写库并广播 `draft/state` 通知，UI 通过通知或 `getDraft`
///   平滑流转 `sending → sent/failed/unknown`。
async fn send_draft(ctx: &Context, params: &Value, resolve: bool) -> HandlerResult {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        id: String,
        base_version: u64,
    }
    let input: Input = serde_json::from_value(params.clone())
        .map_err(|_| invalid_params("需要 id/base_version"))?;
    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    if resolve {
        return match store
            .resolve_draft_send(&input.id, input.base_version, unix_now())
            .map_err(|_| internal("草稿写入失败".into()))?
        {
            DraftWrite::Saved(draft) => {
                ctx.emit::<DraftStateChanged>(DraftStateEvent {
                    id: draft.id.clone(),
                    account: draft.account.clone(),
                    version: draft.version,
                    send_state: draft.send_state.clone(),
                    sent_archive: draft.sent_archive,
                });
                Ok(json!({"draft": draft}))
            }
            other => Err(draft_write_error(other)),
        };
    }
    let manager = require_manager(ctx)?;
    let current = store
        .get_draft(&input.id)
        .map_err(|_| internal("读取草稿失败".into()))?
        .ok_or_else(draft_not_found)?;
    if current.version != input.base_version {
        return Err(draft_write_error(DraftWrite::Conflict {
            version: current.version,
        }));
    }
    if !matches!(current.send_state.as_str(), "editing" | "failed") {
        return Err(draft_write_error(DraftWrite::SendLocked));
    }
    let attachments: Vec<Value> = current
        .attachments
        .iter()
        .map(|a| match &a.upload_id {
            Some(id) => json!({"draft_id":current.id,"upload_id":id}),
            None => {
                json!({"account":a.account,"folder":a.folder,"uid":a.uid,"part_index":a.part_index})
            }
        })
        .collect();
    let fields = json!({"to":current.to,"cc":current.cc,"bcc":current.bcc,"subject":current.subject,"body":current.body,
        "body_html":current.body_html,"in_reply_to":current.in_reply_to,"references":current.references,"attachments":attachments});
    let outgoing = build_outgoing(ctx, fields.as_object().unwrap(), "draft@invalid")?;
    let locked = match store
        .claim_draft_send(&input.id, input.base_version, unix_now())
        .map_err(|_| internal("锁定草稿失败".into()))?
    {
        DraftWrite::Saved(d) => d,
        other => return Err(draft_write_error(other)),
    };
    let guard = DraftDeliveryGuard {
        store: Arc::downgrade(&store),
        ctx: ctx.clone(),
        id: locked.id.clone(),
        account: locked.account.clone(),
        version: locked.version,
        settled: false,
    };
    drop(store); // The delivery fence must not pin the database lock across network waits.

    ctx.emit::<DraftStateChanged>(DraftStateEvent {
        id: locked.id.clone(),
        account: locked.account.clone(),
        version: locked.version,
        send_state: locked.send_state.clone(),
        sent_archive: locked.sent_archive,
    });

    let delivery_ctx = ctx.clone();
    let delivery_manager = Arc::clone(&manager);
    let locked_id = locked.id.clone();
    let locked_account = locked.account.clone();
    let locked_from = locked.from.clone();
    let locked_version = locked.version;
    let handle = tokio::spawn(async move {
        let mut guard = guard;
        let result = delivery_manager
            .send_message_from_account(
                &locked_account,
                &outgoing,
                (!locked_from.is_empty()).then_some(locked_from.as_str()),
            )
            .await;
        use crate::accounts::ManagerError;
        let state = match &result {
            Ok(_) => "sent",
            Err(ManagerError::Delivery(e)) if !e.uncertain => "failed",
            Err(
                ManagerError::Invalid(_)
                | ManagerError::NotFound
                | ManagerError::Conflict(_)
                | ManagerError::Credential(_)
                | ManagerError::Unavailable(_),
            ) => "failed",
            _ => "unknown",
        };
        let Some(store) = guard.store.upgrade() else {
            return;
        };
        let saved = match store.settle_draft_send(&locked_id, locked_version, state, None, unix_now())
        {
            Ok(DraftWrite::Saved(d)) => d,
            _ => return,
        };
        guard.settled = true;
        let mut final_archive = saved.sent_archive;
        if let Ok(raw) = result {
            let queued = queue_sent_append(&delivery_ctx, &locked_account, &raw);
            // Delivery already committed above. A failure to store this secondary fact cannot invite resending.
            if store.record_draft_archive(&locked_id, queued).is_ok() {
                final_archive = Some(queued);
            }
        }
        delivery_ctx.emit::<DraftStateChanged>(DraftStateEvent {
            id: saved.id,
            account: saved.account,
            version: saved.version,
            send_state: saved.send_state,
            sent_archive: final_archive,
        });
    });
    manager.track_draft_delivery(handle);

    Ok(json!({ "draft": locked }))
}

/// `prepareReply`：回复 / 全部回复 / 转发的草稿在内核成型（ADR-0028 决策 7）。
async fn prepare_reply(ctx: &Context, params: &Value) -> HandlerResult {
    let object = params
        .as_object()
        .ok_or_else(|| invalid_params("参数必须是对象"))?;
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "account" | "folder" | "uid" | "mode" | "locale"))
    {
        return Err(invalid_params(
            "参数只能包含 `account`、`folder`、`uid`、`mode` 和 `locale`",
        ));
    }
    let account = object
        .get("account")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_params("`account` 必须是非空字符串"))?
        .to_owned();
    let uid = object
        .get("uid")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_params("`uid` 必须是非空字符串"))?
        .to_owned();
    let folder = match object.get("folder") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() && value.len() <= MAX_FOLDER_NAME_BYTES => {
            Some(value.clone())
        }
        Some(_) => return Err(invalid_params("`folder` 必须是非空字符串或 null")),
    };
    let mode = object
        .get("mode")
        .and_then(Value::as_str)
        .and_then(compose::DraftMode::parse)
        .ok_or_else(|| invalid_params("`mode` 必须是 reply / reply_all / forward"))?;
    // ADR-0048 决策 7：引用块是邮件内容的语言，可与界面语言不同。给了 `locale` 就只用它协商，
    // 否则用偏好的 `effective` 列表；协商不出结果回落中文（即今天的行为）。
    let locale = match object.get("locale") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(
            crate::locale_preference::normalize_tag(value)
                .map_err(|error| invalid_params(&format!("`locale` 无效：{error}")))?,
        ),
        Some(_) => return Err(invalid_params("`locale` 必须是 BCP 47 字符串或 null")),
    };
    let quote = &match locale {
        Some(tag) => maild_l10n::negotiate(&[tag]),
        None => maild_l10n::negotiate(&effective_locales(ctx)),
    }
    .messages()
    .quote;

    let store = ctx.get::<Store>().ok_or_else(|| unavailable("store"))?;
    let lookup = (account.clone(), folder.clone(), uid.clone());
    let original = tokio::task::spawn_blocking(move || {
        store.get_message(&lookup.0, lookup.1.as_deref(), &lookup.2)
    })
    .await
    .map_err(|error| internal(format!("查询任务失败: {error}")))?
    .map_err(|error| internal(format!("查询失败: {error}")))?
    .ok_or_else(|| JsonRpcError {
        code: MESSAGE_NOT_FOUND,
        message: "message not found".into(),
        data: None,
    })?;

    // 没有账户管理器时（纯 store 装配）拿不到别名集合，全部回复可能带上自己。
    let mine = ctx
        .get::<crate::accounts::AccountManager>()
        .map(|manager| manager.own_addresses(&account))
        .unwrap_or_default();

    let date = compose::attribution_date(quote, original.date_at.unwrap_or(original.received_at));
    let sender_addresses = compose::extract_addresses(&original.sender);
    let draft = match mode {
        compose::DraftMode::Reply | compose::DraftMode::ReplyAll => {
            let reply_to = compose::extract_addresses(&original.reply_to);
            let to = if reply_to.is_empty() {
                sender_addresses.clone()
            } else {
                reply_to
            };
            let cc = if mode == compose::DraftMode::ReplyAll {
                let mut everyone = compose::extract_addresses(&original.recipient);
                everyone.extend(compose::extract_addresses(&original.cc));
                let without_recipients = compose::without_self(everyone, &mine);
                // 已经在 To 里的人不重复抄送。
                without_recipients
                    .into_iter()
                    .filter(|address| {
                        !to.iter().any(|existing| existing.eq_ignore_ascii_case(address))
                    })
                    .collect()
            } else {
                Vec::new()
            };
            json!({
                "to": compose::without_self(to, &mine),
                "cc": cc,
                "subject": compose::reply_subject(&original.subject),
                "body": compose::quote_reply(quote, &original.sender, &date, &original.body),
                "in_reply_to": original.message_id,
                "references": compose::inherited_references(
                    &original.references,
                    &original.in_reply_to,
                    &original.message_id,
                ),
                "attachments": [],
            })
        }
        compose::DraftMode::Forward => {
            let attachments: Vec<Value> = original
                .attachments
                .iter()
                .filter(|attachment| !attachment.inline)
                .map(|attachment| {
                    json!({
                        "account": account,
                        "folder": original.folder,
                        "uid": original.uid,
                        "part_index": attachment.part_index,
                        "filename": attachment.filename,
                        "size": attachment.size,
                    })
                })
                .collect();
            json!({
                "to": [],
                "cc": [],
                "subject": compose::forward_subject(&original.subject),
                "body": compose::quote_forward(
                    quote,
                    &original.sender,
                    &date,
                    &original.subject,
                    &original.recipient,
                    &original.body,
                ),
                // 转发开启的是新会话，不继承 In-Reply-To/References。
                "in_reply_to": "",
                "references": "",
                "attachments": attachments,
            })
        }
    };
    Ok(json!({ "draft": draft }))
}

// —— 地址族 RPC（M4-06，ADR-0022；全部 UserOnly） ——

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListAddressesParams {
    #[serde(default)]
    account: Option<String>,
    /// false = 仅 active（含惰性过期过滤后的存活项）。
    #[serde(default)]
    include_inactive: bool,
    /// 可选有界页；缺省维持 ADR-0022 的全量响应兼容。
    #[serde(default)]
    limit: Option<u64>,
    #[serde(default)]
    offset: Option<u64>,
}

async fn list_addresses_rpc(ctx: &Context, params: &Value) -> HandlerResult {
    let params: ListAddressesParams = serde_json::from_value(params.clone())
        .map_err(|_| invalid_params("listAddresses 参数无效"))?;
    let paged = params.limit.is_some() || params.offset.is_some();
    let limit = match params.limit {
        None if paged => 500,
        None => usize::MAX,
        Some(value) if (1..=1000).contains(&value) => value as usize,
        Some(_) => return Err(invalid_params("limit 必须是 1 到 1000 的整数")),
    };
    let offset = usize::try_from(params.offset.unwrap_or(0))
        .ok()
        .filter(|value| *value <= i64::MAX as usize)
        .ok_or_else(|| invalid_params("offset 过大"))?;
    let manager = require_manager(ctx)?;
    let account = params.account;
    let include_inactive = params.include_inactive;
    let mut views = tokio::task::spawn_blocking(move || {
        manager.list_addresses(account.as_deref(), include_inactive)
    })
    .await
    .map_err(|error| internal(format!("地址查询任务失败: {error}")))?
        .map_err(account_error)?;
    let total = views.len();
    if paged {
        views = views.into_iter().skip(offset).take(limit).collect();
    }
    Ok(json!({ "addresses": views, "total": total }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateAddressParams {
    account: String,
    /// "alias" | "disposable"。
    kind: String,
    /// alias 必填；disposable 可省略（daemon 随机生成）。
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    label: Option<String>,
    /// disposable TTL（秒）；缺省永久。
    #[serde(default)]
    expires_secs: Option<u64>,
}

async fn create_address_rpc(ctx: &Context, params: &Value) -> HandlerResult {
    let params: CreateAddressParams = serde_json::from_value(params.clone())
        .map_err(|_| invalid_params("createAddress 参数无效"))?;
    let manager = require_manager(ctx)?;
    let view = manager
        .create_address(
            &params.account,
            &params.kind,
            params.address.as_deref(),
            params.label.as_deref(),
            params.expires_secs,
        )
        .map_err(account_error)?;
    serde_json::to_value(view).map_err(|_| internal("地址视图序列化失败".into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateAddressParams {
    id: String,
    /// "active" | "disabled"（expired 为派生态，不可显式设置）。
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    label: Option<String>,
}

async fn update_address_rpc(ctx: &Context, params: &Value) -> HandlerResult {
    let params: UpdateAddressParams = serde_json::from_value(params.clone())
        .map_err(|_| invalid_params("updateAddress 参数无效"))?;
    if params.state.is_none() && params.label.is_none() {
        return Err(invalid_params("updateAddress 至少提供 state 或 label"));
    }
    let manager = require_manager(ctx)?;
    let view = manager
        .update_address(&params.id, params.state.as_deref(), params.label.as_deref())
        .map_err(account_error)?;
    serde_json::to_value(view).map_err(|_| internal("地址视图序列化失败".into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveAddressParams {
    id: String,
}

async fn remove_address_rpc(ctx: &Context, params: &Value) -> HandlerResult {
    let params: RemoveAddressParams = serde_json::from_value(params.clone())
        .map_err(|_| invalid_params("removeAddress 参数无效"))?;
    let manager = require_manager(ctx)?;
    manager.remove_address(&params.id).map_err(account_error)?;
    Ok(json!({ "ok": true }))
}

/// `providerRegister`（M4-05，ADR-0021）：把当前连接登记为该插件 id 的
/// 活跃 transport provider 端点。latest-wins；连接关闭自动注销。
async fn provider_register(
    ctx: &Context,
    origin: RequestOrigin,
    session: &mut SessionAuth,
    params: &Value,
) -> HandlerResult {
    match params {
        Value::Null => {}
        Value::Object(object) if object.is_empty() => {}
        _ => return Err(invalid_params("providerRegister 不接受参数")),
    }
    // 策略表放行了 User 主体（Capability 只约束插件主体）；注册本身是
    // 插件动作，这里显式收口。
    let plugin_id = match session.principal() {
        Principal::Plugin(id) => id,
        _ => {
            return Err(JsonRpcError {
                code: INVALID_REQUEST,
                message: "providerRegister 仅限已认证的插件主体".into(),
                data: None,
            })
        }
    };
    let registry = ctx.get::<crate::provider::ProviderRegistry>().ok_or_else(|| JsonRpcError {
        code: crate::provider::PROVIDER_UNAVAILABLE,
        message: "provider 注册表未装配".into(),
        data: None,
    })?;
    let output = session.outbound_handle().ok_or_else(|| internal("会话输出通道缺失".into()))?;

    let endpoint = Arc::new(crate::provider::ProviderEndpoint::new(
        plugin_id.clone(),
        output,
        session.provider_calls(),
    ));
    if let Some(previous) = registry.register(endpoint.clone()) {
        previous.fail_pending("provider 已被同一插件的另一连接顶替");
        eprintln!(
            "[maild/provider] 顶替 {} 的旧 provider 端点",
            previous.plugin_id()
        );
    }
    // 同一连接重复注册：先解除自己的旧属主，避免留下悬空登记。
    if let Some((old_id, old_endpoint)) = session.set_registered(plugin_id.clone(), endpoint) {
        let _ = registry.remove_if_owner(&old_id, &old_endpoint);
    }
    eprintln!(
        "[maild/provider] {} 注册为 transport provider（{}）",
        plugin_id,
        origin.as_str()
    );
    Ok(json!({}))
}

// —— ADR-0050：外部翻译 provider 总线 RPC ——

fn is_local_streaming_ipc(origin: RequestOrigin) -> bool {
    matches!(
        origin,
        RequestOrigin::UnixSocket | RequestOrigin::NamedPipe
    )
}

fn ensure_trusted_studio_ipc(
    ctx: &Context,
    origin: RequestOrigin,
    session: &SessionAuth,
    method: &str,
) -> Result<(), JsonRpcError> {
    if !is_local_streaming_ipc(origin) {
        return Err(JsonRpcError {
            code: METHOD_NOT_PERMITTED,
            message: format!(
                "{method} 仅支持同用户本地流式 IPC 传输（当前 {}）",
                origin.as_str()
            ),
            data: None,
        });
    }
    let principal = session.principal();
    match &principal {
        Principal::Frontend(id) if id == maild_brand::BUNDLED_FRONTEND_ID => Ok(()),
        _ => {
            if !matches!(principal, Principal::User) {
                if let Some(seam) = ctx.get::<IdentitySeam>() {
                    seam.record_denial(&principal.as_str());
                }
            }
            Err(JsonRpcError {
                code: METHOD_NOT_PERMITTED,
                message: format!(
                    "{method} 仅限受托 Studio 前端主体（{}），拒绝 {}",
                    maild_brand::BUNDLED_FRONTEND_ID,
                    principal.as_str()
                ),
                data: None,
            })
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TranslationProviderRegisterParams {
    #[serde(default)]
    supported_languages: Vec<String>,
    #[serde(default)]
    max_batch_items: Option<u32>,
    #[serde(default)]
    max_batch_chars: Option<u32>,
    #[serde(default)]
    max_concurrency: Option<u32>,
    #[serde(default)]
    supports_cancel: bool,
    #[serde(default)]
    variant_revision: String,
}

/// `translationProviderRegister`（ADR-0050）：仅限同 UID 流式 IPC 上已认证且已启用
/// 并声明 `translation_provider` 的外部插件主体。
async fn translation_provider_register(
    ctx: &Context,
    origin: RequestOrigin,
    session: &mut SessionAuth,
    params: &Value,
) -> HandlerResult {
    if !is_local_streaming_ipc(origin) {
        return Err(JsonRpcError {
            code: INVALID_REQUEST,
            message: format!(
                "translationProviderRegister 仅支持同用户本地流式 IPC（当前 {}）",
                origin.as_str()
            ),
            data: None,
        });
    }
    let plugin_id = match session.principal() {
        Principal::Plugin(id) => id,
        _ => {
            return Err(JsonRpcError {
                code: INVALID_REQUEST,
                message: "translationProviderRegister 仅限已认证的外部插件主体".into(),
                data: None,
            });
        }
    };
    let parsed: TranslationProviderRegisterParams = if params.is_null() {
        TranslationProviderRegisterParams::default()
    } else {
        serde_json::from_value(params.clone())
            .map_err(|_| invalid_params("translationProviderRegister 参数无效"))?
    };
    let validated = crate::translation_provider::ValidatedRegistration::validate(
        &maild_client::TranslationProviderRegisterRequest {
            supported_languages: parsed.supported_languages,
            max_batch_items: parsed.max_batch_items,
            max_batch_chars: parsed.max_batch_chars,
            max_concurrency: parsed.max_concurrency,
            supports_cancel: parsed.supports_cancel,
            variant_revision: parsed.variant_revision,
        },
    )
    .map_err(|reason| invalid_params(&reason))?;

    let manager = ctx
        .get::<crate::external::ExternalPluginManager>()
        .ok_or_else(|| unavailable("external"))?;
    let pkg = manager
        .installed_translation_provider(&plugin_id)
        .ok_or_else(|| JsonRpcError {
            code: METHOD_NOT_PERMITTED,
            message: format!("插件未安装或未声明 translation_provider: {plugin_id}"),
            data: None,
        })?;
    if !pkg.enabled {
        return Err(JsonRpcError {
            code: METHOD_NOT_PERMITTED,
            message: format!("插件未启用，拒绝注册 translation provider: {plugin_id}"),
            data: None,
        });
    }

    let registry = ctx
        .get::<crate::translation_provider::TranslationProviderRegistry>()
        .ok_or_else(|| JsonRpcError {
            code: crate::translation_provider::PROVIDER_UNAVAILABLE,
            message: "translation provider 注册表未装配".into(),
            data: None,
        })?;
    let output = session
        .outbound_handle()
        .ok_or_else(|| internal("会话输出通道缺失".into()))?;

    let (endpoint, previous) = registry.register(
        plugin_id.clone(),
        pkg.version,
        validated.clone(),
        output,
        session.provider_calls(),
    );
    if let Some(old) = previous {
        eprintln!(
            "[maild/translation] 顶替 {} 的旧翻译端点（generation={} -> {}）",
            old.plugin_id(),
            old.generation(),
            endpoint.generation()
        );
    }
    if let Some((old_id, old_endpoint)) =
        session.set_registered_translation(plugin_id.clone(), Arc::clone(&endpoint))
    {
        if !Arc::ptr_eq(&old_endpoint, &endpoint) {
            let _ = registry.remove_if_owner(
                &old_id,
                &old_endpoint,
                "同一连接重新注册 translation provider",
            );
        }
    }
    crate::translation_provider::emit_providers_changed(ctx);
    eprintln!(
        "[maild/translation] {} 注册为 translation provider（generation={}, {}）",
        plugin_id,
        endpoint.generation(),
        origin.as_str()
    );
    let response = maild_client::TranslationProviderRegisterResult {
        provider_id: plugin_id,
        generation: endpoint.generation(),
        max_batch_items: validated.max_batch_items,
        max_batch_chars: validated.max_batch_chars,
        max_concurrency: validated.max_concurrency,
        supports_cancel: validated.supports_cancel,
        variant_revision: validated.variant_revision,
    };
    serde_json::to_value(response).map_err(|_| internal("翻译注册结果序列化失败".into()))
}

/// `listTranslationProviders`（ADR-0050）：受 `plugins_manage` 保护，合并已安装包与实时注册代次。
async fn list_translation_providers(ctx: &Context, params: &Value) -> HandlerResult {
    require_empty_params(params)?;
    let manager = ctx
        .get::<crate::external::ExternalPluginManager>()
        .ok_or_else(|| unavailable("external"))?;
    let registry = ctx
        .get::<crate::translation_provider::TranslationProviderRegistry>()
        .ok_or_else(|| unavailable("translation provider registry"))?;
    let snapshot = registry.snapshot_providers(
        manager.translation_provider_packages(),
        registry.catalog_generation(),
    );
    serde_json::to_value(snapshot).map_err(|_| internal("翻译 provider 清单序列化失败".into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvokeTranslationParams {
    provider_id: String,
    generation: u64,
    job_id: String,
    #[serde(default)]
    batch_id: Option<String>,
    source_lang: String,
    target_lang: String,
    content_kind: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
    items: Vec<InvokeTranslationItemParam>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvokeTranslationItemParam {
    id: u32,
    text: String,
    #[serde(default)]
    context: Option<String>,
}

struct PreparedInvokeTranslation {
    registry: Arc<crate::translation_provider::TranslationProviderRegistry>,
    session_id: u64,
    request: maild_client::InvokeTranslationRequest,
    budget: crate::translation_provider::DispatchBudgetGuard,
}

fn prepare_invoke_translation(
    ctx: &Context,
    origin: RequestOrigin,
    session: &SessionAuth,
    params: &Value,
) -> Result<PreparedInvokeTranslation, JsonRpcError> {
    ensure_trusted_studio_ipc(ctx, origin, session, "invokeTranslation")?;
    let parsed: InvokeTranslationParams = serde_json::from_value(params.clone())
        .map_err(|_| invalid_params("invokeTranslation 参数无效"))?;
    let request = maild_client::InvokeTranslationRequest {
        provider_id: parsed.provider_id,
        generation: parsed.generation,
        job_id: parsed.job_id,
        batch_id: parsed.batch_id,
        source_lang: parsed.source_lang,
        target_lang: parsed.target_lang,
        content_kind: parsed.content_kind,
        timeout_ms: parsed.timeout_ms,
        items: parsed
            .items
            .into_iter()
            .map(|item| maild_client::TranslationBatchItem {
                id: item.id,
                text: item.text,
                context: item.context,
            })
            .collect(),
    };
    crate::translation_provider::validate_invoke_request(&request)
        .map_err(crate::translation_provider::TranslationError::into_rpc_error)?;
    let registry = ctx
        .get::<crate::translation_provider::TranslationProviderRegistry>()
        .ok_or_else(|| JsonRpcError {
            code: crate::translation_provider::PROVIDER_UNAVAILABLE,
            message: "translation provider 注册表未装配".into(),
            data: Some(json!({ "reason": "unavailable" })),
        })?;
    let bytes = crate::translation_provider::estimate_invoke_bytes(&request);
    let budget = registry
        .try_reserve_budget(session.session_id(), bytes)
        .map_err(crate::translation_provider::TranslationError::into_rpc_error)?;
    Ok(PreparedInvokeTranslation {
        registry,
        session_id: session.session_id(),
        request,
        budget,
    })
}

async fn execute_invoke_translation(
    ctx: &Context,
    prepared: PreparedInvokeTranslation,
) -> HandlerResult {
    let result = prepared
        .registry
        .invoke_translation(ctx, prepared.session_id, prepared.request, prepared.budget)
        .await
        .map_err(crate::translation_provider::TranslationError::into_rpc_error)?;
    serde_json::to_value(result).map_err(|_| internal("翻译结果序列化失败".into()))
}

async fn invoke_translation_rpc(
    ctx: &Context,
    origin: RequestOrigin,
    session: &SessionAuth,
    params: &Value,
) -> HandlerResult {
    let prepared = prepare_invoke_translation(ctx, origin, session, params)?;
    execute_invoke_translation(ctx, prepared).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelTranslationParams {
    job_id: String,
}

async fn cancel_translation_rpc(
    ctx: &Context,
    origin: RequestOrigin,
    session: &SessionAuth,
    params: &Value,
) -> HandlerResult {
    ensure_trusted_studio_ipc(ctx, origin, session, "cancelTranslation")?;
    let parsed: CancelTranslationParams = serde_json::from_value(params.clone())
        .map_err(|_| invalid_params("cancelTranslation 参数无效"))?;
    let registry = ctx
        .get::<crate::translation_provider::TranslationProviderRegistry>()
        .ok_or_else(|| JsonRpcError {
            code: crate::translation_provider::PROVIDER_UNAVAILABLE,
            message: "translation provider 注册表未装配".into(),
            data: Some(json!({ "reason": "unavailable" })),
        })?;
    let result = registry
        .cancel_job(session.session_id(), &parsed.job_id)
        .map_err(crate::translation_provider::TranslationError::into_rpc_error)?;
    serde_json::to_value(result).map_err(|_| internal("取消结果序列化失败".into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TestTranslationProviderParams {
    provider_id: String,
    #[serde(default)]
    generation: Option<u64>,
    target_lang: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

struct PreparedTestTranslationProvider {
    registry: Arc<crate::translation_provider::TranslationProviderRegistry>,
    request: maild_client::TestTranslationProviderRequest,
    budget: crate::translation_provider::DispatchBudgetGuard,
}

fn prepare_test_translation_provider(
    ctx: &Context,
    origin: RequestOrigin,
    session: &SessionAuth,
    params: &Value,
) -> Result<PreparedTestTranslationProvider, JsonRpcError> {
    ensure_trusted_studio_ipc(ctx, origin, session, "testTranslationProvider")?;
    let parsed: TestTranslationProviderParams = serde_json::from_value(params.clone())
        .map_err(|_| invalid_params("testTranslationProvider 参数无效"))?;
    crate::translation_provider::validate_safe_id("provider_id", &parsed.provider_id)
        .map_err(crate::translation_provider::TranslationError::into_rpc_error)?;
    crate::translation_provider::validate_lang_tag("target_lang", &parsed.target_lang, false)
        .map_err(crate::translation_provider::TranslationError::into_rpc_error)?;
    if parsed.generation == Some(0) {
        return Err(invalid_params("generation 若提供则必须大于 0"));
    }
    let registry = ctx
        .get::<crate::translation_provider::TranslationProviderRegistry>()
        .ok_or_else(|| JsonRpcError {
            code: crate::translation_provider::PROVIDER_UNAVAILABLE,
            message: "translation provider 注册表未装配".into(),
            data: Some(json!({ "reason": "unavailable" })),
        })?;
    let budget = registry
        .try_reserve_budget(session.session_id(), 1024)
        .map_err(crate::translation_provider::TranslationError::into_rpc_error)?;
    Ok(PreparedTestTranslationProvider {
        registry,
        request: maild_client::TestTranslationProviderRequest {
            provider_id: parsed.provider_id,
            generation: parsed.generation,
            target_lang: parsed.target_lang,
            timeout_ms: parsed.timeout_ms,
        },
        budget,
    })
}

async fn execute_test_translation_provider(
    ctx: &Context,
    prepared: PreparedTestTranslationProvider,
) -> HandlerResult {
    let result = prepared
        .registry
        .test_provider(ctx, prepared.request, prepared.budget)
        .await
        .map_err(crate::translation_provider::TranslationError::into_rpc_error)?;
    serde_json::to_value(result).map_err(|_| internal("翻译探测结果序列化失败".into()))
}

async fn test_translation_provider_rpc(
    ctx: &Context,
    origin: RequestOrigin,
    session: &SessionAuth,
    params: &Value,
) -> HandlerResult {
    let prepared = prepare_test_translation_provider(ctx, origin, session, params)?;
    execute_test_translation_provider(ctx, prepared).await
}

/// `getSettings`：读取 rules 运行时配置（不含账户凭据等秘密）。
async fn get_settings(ctx: &Context) -> HandlerResult {
    let settings = ctx
        .get::<RulesSettings>()
        .ok_or_else(|| unavailable("rules"))?;
    Ok(json!({ "rules": settings.snapshot(), "persisted": settings.is_persisted() }))
}

fn rules_patch_error(error: crate::rules::RulesPatchError) -> JsonRpcError {
    use crate::rules::RulesPatchError;
    match error {
        RulesPatchError::Invalid(detail) => invalid_params(&format!("rules 设置无效: {detail}")),
        RulesPatchError::Unavailable(detail) => JsonRpcError {
            code: SERVICE_UNAVAILABLE,
            message: format!("rules 持久化停摆: {detail}"),
            data: None,
        },
        RulesPatchError::Io(detail) => internal(format!("rules 持久化写入失败: {detail}")),
    }
}

/// `setSettings`：合并 rules 部分更新（ADR-0043）。
///
/// `persisted` 如实报告这次写入是否已原子落盘到 `rules_state.toml`：TOML 未开 `persist`
/// 时与 ADR-0006 一致只改内存（`false`）。可选 `persist: true` 在守护进程有受管配置目录
/// 时运行时挂载侧车；没有可用路径时 `-32001`，不静默降级。
async fn set_settings(ctx: &Context, params: &Value) -> HandlerResult {
    let settings = ctx
        .get::<RulesSettings>()
        .ok_or_else(|| unavailable("rules"))?;
    let object = params
        .as_object()
        .filter(|object| {
            object.contains_key("rules")
                && object.keys().all(|key| key == "rules" || key == "persist")
        })
        .ok_or_else(|| invalid_params("参数必须包含 `rules` 对象，可选 `persist`"))?;
    let rules = object
        .get("rules")
        .ok_or_else(|| invalid_params("`rules` 必须是对象"))?;
    let persist = match object.get("persist") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(invalid_params("`persist` 必须是布尔")),
    };
    let patch: RulesPatch = serde_json::from_value(rules.clone())
        .map_err(|error| invalid_params(&format!("rules 设置无效: {error}")))?;
    let before = settings.snapshot();
    if persist && !settings.is_persisted() {
        let path = ctx
            .get::<crate::rules::RulesStatePath>()
            .map(|path| path.0.clone())
            .ok_or_else(|| JsonRpcError {
                code: SERVICE_UNAVAILABLE,
                message: "rules 持久化不可用：守护进程没有受管配置目录".into(),
                data: None,
            })?;
        settings
            .enable_persistence(path)
            .map_err(rules_patch_error)?;
    }
    let next = settings.try_patch(&patch).map_err(rules_patch_error)?;
    if before.show_sensitive != next.show_sensitive
        || before.muted_accounts != next.muted_accounts
    {
        ctx.emit::<RulesSettingsChanged>(());
    }
    Ok(json!({ "rules": next, "persisted": settings.is_persisted() }))
}

// —— 菜单栏伴侣摘要与按需验证码（v0.6 P2-PR1） ——

/// `menuSubscribe`：切换本连接为 `MenuCompanion` 推送模式并立即返回首份完整 [`maild_client::MenuSnapshot`]。
async fn menu_subscribe(
    ctx: &Context,
    session: &mut SessionAuth,
    params: &Value,
) -> HandlerResult {
    require_empty_params(params)?;
    if ctx.get::<Store>().is_none() {
        return Err(unavailable("store"));
    }
    let hub = ctx
        .get::<MenuSummaryHub>()
        .ok_or_else(|| unavailable("menu_summary"))?;
    session.enter_menu_companion(&hub);
    let snapshot = hub.snapshot_for_subscribe().await.map_err(internal)?;
    serde_json::to_value(snapshot).map_err(|error| internal(format!("菜单快照序列化失败: {error}")))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetMenuOtpCodeParams {
    account: String,
    folder: String,
    uid: String,
}

/// `getMenuOtpCode`（`UserOnly`）：通过 SQLite RO 连接池按需重算指定邮件的验证码（零内存缓存）。
async fn get_menu_otp_code(ctx: &Context, params: &Value) -> HandlerResult {
    let req: GetMenuOtpCodeParams = serde_json::from_value(params.clone())
        .map_err(|error| invalid_params(&format!("getMenuOtpCode 参数无效: {error}")))?;
    if req.account.is_empty() || req.account.len() > 256 {
        return Err(invalid_params("`account` 必须是非空字符串（≤256 字节）"));
    }
    if req.folder.is_empty() || req.folder.len() > MAX_FOLDER_NAME_BYTES {
        return Err(invalid_params(&format!(
            "`folder` 必须是非空字符串（≤{MAX_FOLDER_NAME_BYTES} 字节）"
        )));
    }
    if req.uid.is_empty() || req.uid.len() > 256 {
        return Err(invalid_params("`uid` 必须是非空字符串（≤256 字节）"));
    }
    if ctx.get::<Store>().is_none() {
        return Err(unavailable("store"));
    }
    let hub = ctx
        .get::<MenuSummaryHub>()
        .ok_or_else(|| unavailable("menu_summary"))?;
    let result = hub
        .lookup_otp_code(req.account, req.folder, req.uid)
        .await
        .map_err(internal)?;
    serde_json::to_value(result).map_err(|error| internal(format!("验证码结果序列化失败: {error}")))
}

// —— stdio 传输 ——

/// 服务端推送：事件 → JSON-RPC 通知行。
fn notification(method: &str, params: Value) -> String {
    serde_json::to_string(&JsonRpcNotification {
        jsonrpc: "2.0",
        method: method.into(),
        params,
    })
    .unwrap_or_else(|_| "{}".into())
}

/// 单次序列化并校检 1 MiB 帧预算：测量与发送复用同一份字节缓冲，彻底消除二次 `to_string`（Phase 1'A）。
fn bounded_serialized_bytes<T: Serialize>(id: &Value, envelope: &T) -> Vec<u8> {
    // 计入行协议末尾的 `\n`，确保整帧不超过 1 MiB 预算。
    if let Ok(bytes) = serde_json::to_vec(envelope) {
        if bytes.len().saturating_add(1) <= MAX_RESPONSE_BYTES {
            return bytes;
        }
    }
    let fallback = JsonRpcResponse::err(
        id.clone(),
        internal(format!(
            "response too large (max {MAX_RESPONSE_BYTES} bytes); reduce page size"
        )),
    );
    if let Ok(bytes) = serde_json::to_vec(&fallback) {
        if bytes.len().saturating_add(1) <= MAX_RESPONSE_BYTES {
            return bytes;
        }
    }
    serde_json::to_vec(&JsonRpcResponse::err(
        Value::Null,
        internal(format!(
            "response too large (max {MAX_RESPONSE_BYTES} bytes); reduce page size"
        )),
    ))
    .unwrap_or_else(|_| b"{}".to_vec())
}

fn bounded_response_bytes(response: JsonRpcResponse) -> Vec<u8> {
    bounded_serialized_bytes(&response.id, &response)
}

fn response_line(response: JsonRpcResponse) -> String {
    // `serde_json::to_vec` 保证产出合法 UTF-8。
    String::from_utf8(bounded_response_bytes(response)).unwrap_or_else(|_| "{}".into())
}

fn truncate_utf8(value: &mut String, max_bytes: usize) {
    if value.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
}

fn mail_notification(mut msg: MailMessage) -> String {
    truncate_utf8(&mut msg.account, MAX_PUSH_TEXT_BYTES);
    truncate_utf8(&mut msg.uid, MAX_PUSH_TEXT_BYTES);
    truncate_utf8(&mut msg.sender, MAX_PUSH_TEXT_BYTES);
    truncate_utf8(&mut msg.recipient, MAX_PUSH_TEXT_BYTES);
    truncate_utf8(&mut msg.subject, MAX_PUSH_TEXT_BYTES);
    truncate_utf8(&mut msg.body, MAX_PUSH_BODY_BYTES);
    truncate_utf8(&mut msg.snippet, MAX_PUSH_TEXT_BYTES);
    truncate_utf8(&mut msg.cc, MAX_PUSH_TEXT_BYTES);
    truncate_utf8(&mut msg.bcc, MAX_PUSH_TEXT_BYTES);
    truncate_utf8(&mut msg.reply_to, MAX_PUSH_TEXT_BYTES);
    truncate_utf8(&mut msg.message_id, MAX_PUSH_TEXT_BYTES);
    truncate_utf8(&mut msg.in_reply_to, MAX_PUSH_TEXT_BYTES);
    truncate_utf8(&mut msg.references, MAX_PUSH_TEXT_BYTES);
    // 通知是「有新邮件」的信号，不是持久队列（协议文档已如此声明）：
    // HTML 原文与附件一律不进推送帧（ADR-0025 决策 6）。
    msg.body_html.clear();
    msg.attachments.clear();
    notification(
        "message/received",
        serde_json::to_value(msg).unwrap_or(Value::Null),
    )
}

fn account_notification(mut info: AccountStateInfo) -> String {
    truncate_utf8(&mut info.account, MAX_PUSH_TEXT_BYTES);
    truncate_utf8(&mut info.detail, MAX_PUSH_TEXT_BYTES);
    truncate_utf8(&mut info.server_detail, MAX_PUSH_TEXT_BYTES);
    notification(
        "account/state",
        serde_json::to_value(info).unwrap_or(Value::Null),
    )
}

/// ADR-0045：`frontend/intent` 只投给主体**恰好**是 `frontend:<target>` 的会话——user、插件与
/// 其他前端一律收不到。帧里只有 frontend id；意图本身仍须 `claimFrontendIntent` 一次性领取。
/// `agent/stopping` 只推给已认证前端：user、插件与未认证连接没有需要刷盘的窗口状态。
fn agent_stopping_notification(principal: &Principal) -> Option<String> {
    matches!(principal, Principal::Frontend(_)).then(|| notification("agent/stopping", json!({})))
}

/// 长连接控制事件通道（Phase 0'）：与高流量 `MailFiltered` 数据通道物理隔离，
/// 保证 `agent/stopping`、`account/state` 等关键控制事件在 32 槽数据队列打满时**绝不静默丢弃**；
/// 同时按事件语义做有界合并（单条最新值 / 每账户最新状态），常驻内存严格有界。
#[derive(Default)]
struct ControlState {
    agent_stopping: Option<String>,
    account_states: std::collections::BTreeMap<String, String>,
    draft_states: std::collections::BTreeMap<String, String>,
    frontend_intent: Option<String>,
    locale: Option<String>,
    /// v0.6 P2-PR1：`menu/snapshot` 单槽覆写位（仅向 `MenuCompanion` 连接推送，O(1) 内存）。
    menu_snapshot: Option<String>,
    proxy: Option<String>,
    translation_providers: Option<String>,
    /// Phase 3'B（P1-12）：按 `(account, folder)` 合并的提交后轻量失效提示（上限 16 槽，超限折叠为 `"all"`）。
    mailbox_changes: std::collections::BTreeMap<(Option<String>, Option<String>), MailboxChangedEvent>,
    lagged_dropped: u64,
    closed: bool,
}

#[derive(Clone, Default)]
struct ControlLane {
    inner: Arc<(std::sync::Mutex<ControlState>, tokio::sync::Notify)>,
}

impl ControlLane {
    fn new() -> Self {
        Self::default()
    }

    fn push_agent_stopping(&self, line: String) {
        let mut state = self.inner.0.lock().unwrap();
        state.agent_stopping = Some(line);
        drop(state);
        self.inner.1.notify_one();
    }

    fn push_account_state(&self, account: String, line: String) {
        let mut state = self.inner.0.lock().unwrap();
        state.account_states.insert(account, line);
        drop(state);
        self.inner.1.notify_one();
    }

    fn push_draft_state(&self, draft_id: String, line: String) {
        let mut state = self.inner.0.lock().unwrap();
        state.draft_states.insert(draft_id, line);
        drop(state);
        self.inner.1.notify_one();
    }

    fn push_frontend_intent(&self, line: String) {
        let mut state = self.inner.0.lock().unwrap();
        state.frontend_intent = Some(line);
        drop(state);
        self.inner.1.notify_one();
    }

    fn push_locale(&self, line: String) {
        let mut state = self.inner.0.lock().unwrap();
        state.locale = Some(line);
        drop(state);
        self.inner.1.notify_one();
    }

    fn push_menu_snapshot(&self, line: String) {
        let mut state = self.inner.0.lock().unwrap();
        state.menu_snapshot = Some(line);
        drop(state);
        self.inner.1.notify_one();
    }

    fn push_proxy(&self, line: String) {
        let mut state = self.inner.0.lock().unwrap();
        state.proxy = Some(line);
        drop(state);
        self.inner.1.notify_one();
    }

    fn push_translation_providers(&self, line: String) {
        let mut state = self.inner.0.lock().unwrap();
        state.translation_providers = Some(line);
        drop(state);
        self.inner.1.notify_one();
    }

    fn push_mailbox_changed(&self, mut event: MailboxChangedEvent) {
        if let Some(account) = event.account.as_mut() {
            truncate_utf8(account, MAX_PUSH_TEXT_BYTES);
        }
        if let Some(folder) = event.folder.as_mut() {
            truncate_utf8(folder, MAX_PUSH_TEXT_BYTES);
        }
        let mut state = self.inner.0.lock().unwrap();
        let all_key = (None, None);
        if event.scope == "all" || state.mailbox_changes.contains_key(&all_key) {
            let max_rev = state
                .mailbox_changes
                .values()
                .map(|existing| existing.rev)
                .max()
                .unwrap_or(0)
                .max(event.rev);
            state.mailbox_changes.clear();
            state.mailbox_changes.insert(
                all_key,
                MailboxChangedEvent {
                    scope: "all".into(),
                    account: None,
                    folder: None,
                    rev: max_rev,
                },
            );
        } else {
            let key = (event.account.clone(), event.folder.clone());
            if let Some(existing) = state.mailbox_changes.get_mut(&key) {
                existing.rev = existing.rev.max(event.rev);
            } else if state.mailbox_changes.len() >= MAX_COALESCED_MAILBOX_SCOPES {
                let max_rev = state
                    .mailbox_changes
                    .values()
                    .map(|existing| existing.rev)
                    .max()
                    .unwrap_or(0)
                    .max(event.rev);
                state.mailbox_changes.clear();
                state.mailbox_changes.insert(
                    all_key,
                    MailboxChangedEvent {
                        scope: "all".into(),
                        account: None,
                        folder: None,
                        rev: max_rev,
                    },
                );
            } else {
                state.mailbox_changes.insert(key, event);
            }
        }
        drop(state);
        self.inner.1.notify_one();
    }

    fn record_data_drop(&self) {
        let mut state = self.inner.0.lock().unwrap();
        state.lagged_dropped = state.lagged_dropped.saturating_add(1);
        drop(state);
        self.inner.1.notify_one();
    }

    /// 退出 `PendingAuth` 前防卫性清空所有敏感控制队列，确保绝不向降权后的前端投递预降权残留帧。
    fn clear_sensitive_pending(&self) {
        let mut state = self.inner.0.lock().unwrap();
        state.agent_stopping = None;
        state.account_states.clear();
        state.draft_states.clear();
        state.frontend_intent = None;
        state.translation_providers = None;
        state.mailbox_changes.clear();
        state.lagged_dropped = 0;
    }

    /// 进入 `MenuCompanion` 时清理所有非菜单伴侣控制事件（仅保留 `menu_snapshot` 与 `locale`）。
    fn clear_non_menu_pending(&self) {
        let mut state = self.inner.0.lock().unwrap();
        state.agent_stopping = None;
        state.account_states.clear();
        state.draft_states.clear();
        state.frontend_intent = None;
        state.proxy = None;
        state.translation_providers = None;
        state.mailbox_changes.clear();
        state.lagged_dropped = 0;
    }

    fn close(&self) {
        let mut state = self.inner.0.lock().unwrap();
        state.closed = true;
        drop(state);
        self.inner.1.notify_one();
    }

    fn pop_next(&self) -> Option<String> {
        let mut state = self.inner.0.lock().unwrap();
        if let Some(line) = state.agent_stopping.take() {
            return Some(line);
        }
        if let Some(first_key) = state.account_states.keys().next().cloned() {
            return state.account_states.remove(&first_key);
        }
        if let Some(first_key) = state.draft_states.keys().next().cloned() {
            return state.draft_states.remove(&first_key);
        }
        if let Some(line) = state.frontend_intent.take() {
            return Some(line);
        }
        if let Some(line) = state.locale.take() {
            return Some(line);
        }
        if let Some(line) = state.menu_snapshot.take() {
            return Some(line);
        }
        if let Some(line) = state.proxy.take() {
            return Some(line);
        }
        if let Some(line) = state.translation_providers.take() {
            return Some(line);
        }
        if let Some(first_key) = state.mailbox_changes.keys().next().cloned() {
            if let Some(event) = state.mailbox_changes.remove(&first_key) {
                return Some(mailbox_changed_notification(event));
            }
        }
        if state.lagged_dropped > 0 {
            let dropped = std::mem::take(&mut state.lagged_dropped);
            return Some(notification("stream/lagged", json!({ "dropped": dropped })));
        }
        None
    }

    fn is_closed(&self) -> bool {
        self.inner.0.lock().unwrap().closed
    }

    fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.inner.1.notified()
    }
}

async fn write_frame_bounded<W: AsyncWrite + Unpin>(w: &mut W, line: &str) -> bool {
    tokio::time::timeout(WRITER_WRITE_TIMEOUT, async {
        w.write_all(line.as_bytes()).await?;
        w.write_all(b"\n").await?;
        w.flush().await
    })
    .await
    .is_ok_and(|res| res.is_ok())
}

/// 长连接会话对 [`crate::events::AgentStoppingEvent`] 的订阅：按会话当前主体过滤后进入无损控制通道。
#[cfg(test)]
fn agent_stopping_listener(
    ctx: &Context,
    control: ControlLane,
    principal: SharedPrincipal,
) -> ListenerGuard {
    agent_stopping_listener_with_mode(
        ctx,
        control,
        principal,
        Arc::new(AtomicU8::new(SessionEventMode::Default as u8)),
    )
}

fn agent_stopping_listener_with_mode(
    ctx: &Context,
    control: ControlLane,
    principal: SharedPrincipal,
    event_mode: Arc<AtomicU8>,
) -> ListenerGuard {
    ListenerGuard::new(ctx.on_agent_stopping(move |_| {
        if !is_default_event_mode(&event_mode) {
            return;
        }
        if let Some(line) = agent_stopping_notification(&principal.get()) {
            control.push_agent_stopping(line);
        }
    }))
}

/// ADR-0048：`preferences/locale` 推给所有流式连接（`getLocalePreference` 是 `Open`）。
fn locale_notification(effective: Vec<String>) -> String {
    notification("preferences/locale", json!({ "effective": effective }))
}

/// v0.6 P2-PR1：`menu/snapshot` 仅推给已切换为 `MenuCompanion` 模式的流式连接。
fn menu_snapshot_notification(snapshot: maild_client::MenuSnapshot) -> String {
    notification(
        maild_client::MENU_SNAPSHOT_NOTIFICATION,
        serde_json::to_value(snapshot).expect("MenuSnapshot is serializable"),
    )
}

/// `preferences/proxy` 推给所有流式连接（不含密码的摘要 + `generation`）。
fn proxy_notification(event: ProxyPreferenceEvent) -> String {
    notification(
        "preferences/proxy",
        serde_json::to_value(event).expect("ProxyPreferenceEvent is serializable"),
    )
}

/// `translation/providers` 推给持有 `plugins_manage` 权限的流式连接（ADR-0050）。
fn translation_providers_notification(event: maild_client::TranslationProvidersResult) -> String {
    notification(
        maild_client::TRANSLATION_PROVIDERS_NOTIFICATION,
        serde_json::to_value(event).expect("TranslationProvidersResult is serializable"),
    )
}

fn draft_state_notification(event: DraftStateEvent) -> String {
    notification(
        "draft/state",
        serde_json::to_value(event).expect("DraftStateEvent is serializable"),
    )
}

fn mailbox_changed_notification(event: MailboxChangedEvent) -> String {
    notification(
        "mailbox/changed",
        serde_json::to_value(event).expect("MailboxChangedEvent is serializable"),
    )
}

fn global_read_rpc_semaphore() -> &'static Arc<tokio::sync::Semaphore> {
    static SEM: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_GLOBAL_INFLIGHT_READ_TASKS)))
}

fn validate_request_shape(request: &JsonRpcRequest) -> bool {
    request.jsonrpc == "2.0"
        && !request.method.is_empty()
        && matches!(
            request.params,
            Value::Null | Value::Array(_) | Value::Object(_)
        )
        && valid_request_id(&request.id)
}

/// Phase 1b 严格正白名单纯只读 RPC：
/// - 绝不修改 `&mut SessionAuth`、绝不写 SQLite、绝不消费 `OpenIntent`、绝不依赖反向 provider 应答；
/// - 在读循环同步完成请求形态校验与 `ensure_principal_allowed` 后，派发到有界 `read_tasks`
///   在 `ReadPool` 上并发执行；
/// - 认证（`authenticate` / `revealPluginToken` / `whoami`）、订阅（`menuSubscribe`）、
///   消费/写操作（`claimNextOpenIntent` / 写库 / OAuth / `openFrontend`）及反向调用注册
///   一律走串行路径，且到达时先排干全部在途 `read_tasks`（双向 RYOW 屏障）。
fn is_pure_read_rpc(request: &JsonRpcRequest) -> bool {
    match request.method.as_str() {
        "getAgentInfo"
        | "status"
        | "listAccounts"
        | "listAccountProfiles"
        | "listFolders"
        | "listMessageSummaries"
        | "getMessage"
        | "getThread"
        | "searchContacts"
        | "listDrafts"
        | "getSettings"
        | "getReadingPolicy"
        | "getLocalePreference"
        | "getInboxRules"
        | "getBootstrapSnapshot"
        | "listFrontends"
        | "listTranslationProviders"
        | "getProxyConfig" => true,
        "searchMessages" => {
            request
                .params
                .get("scope")
                .and_then(Value::as_str)
                != Some("server")
        }
        _ => false,
    }
}

async fn execute_pure_read_rpc(
    ctx: &Context,
    origin: RequestOrigin,
    principal: Principal,
    id: Value,
    method: &str,
    params: &Value,
) -> DispatchResponse {
    match method {
        "getMessage" => match get_message_typed(ctx, params).await {
            Ok(payload) => {
                DispatchResponse::ok_direct(id, DirectResult::MessageDetail(Box::new(payload)))
            }
            Err(error) => DispatchResponse::err(id, error),
        },
        "listMessageSummaries" => match list_message_summaries_typed(ctx, params).await {
            Ok(payload) => DispatchResponse::ok_direct(id, DirectResult::SummaryPage(payload)),
            Err(error) => DispatchResponse::err(id, error),
        },
        "getBootstrapSnapshot" => {
            match get_bootstrap_snapshot_typed(ctx, principal, params).await {
                Ok(payload) => DispatchResponse::ok_direct(
                    id,
                    DirectResult::BootstrapSnapshot(Box::new(payload)),
                ),
                Err(error) => DispatchResponse::err(id, error),
            }
        }
        _ => {
            let result = match method {
                "getAgentInfo" => get_agent_info(params).await,
                "status" => status(ctx, params).await,
                "listAccounts" => list_accounts(ctx).await,
                "listAccountProfiles" => list_account_profiles(ctx, params).await,
                "listFolders" => list_folders(ctx, params).await,
                "getThread" => get_thread(ctx, params).await,
                "searchMessages" => search_messages(ctx, params).await,
                "searchContacts" => search_contacts(ctx, params).await,
                "listDrafts" => list_drafts(ctx, params).await,
                "getSettings" => get_settings(ctx).await,
                "getReadingPolicy" => get_reading_policy(ctx).await,
                "getLocalePreference" => get_locale_preference(ctx, params).await,
                "getInboxRules" => get_inbox_rules(ctx, params).await,
                "listFrontends" => list_frontends(ctx, params).await,
                "listTranslationProviders" => list_translation_providers(ctx, params).await,
                "getProxyConfig" => get_proxy_config(ctx, origin, params).await,
                _ => Err(JsonRpcError {
                    code: METHOD_NOT_FOUND,
                    message: format!("method not found: {method}"),
                    data: None,
                }),
            };
            DispatchResponse::Value(match result {
                Ok(v) => JsonRpcResponse::ok(id, v),
                Err(e) => JsonRpcResponse::err(id, e),
            })
        }
    }
}

/// 双向 RYOW 屏障（Codex B3）：
/// 在任何非纯只读 RPC 执行之前，排干本会话全部在途 `read_tasks`（`R_before`），
/// 随后由单读循环同步执行 `W` 直至 SQLite `COMMIT` 才继续读取后续帧（`R_after`），
/// 严格保证 `W` 不超车 `R_before` 且 `R_after` 必见 `W` 的已提交状态。
/// 纯只读任务绝不依赖反向 provider 应答，因此排干不会与反向调用死锁。
async fn drain_read_tasks<F>(
    read_tasks: &mut tokio::task::JoinSet<()>,
    writer_done_rx: &mut oneshot::Receiver<()>,
    shutdown: &mut Pin<&mut F>,
) -> bool
where
    F: Future<Output = ()>,
{
    while !read_tasks.is_empty() {
        tokio::select! {
            _ = read_tasks.join_next() => {}
            _ = &mut *writer_done_rx => return false,
            _ = shutdown.as_mut() => return false,
        }
    }
    true
}

/// P1-9 白名单慢网络 RPC：不触碰 `&mut session`、不改变本地 Store 串行 RYOW 语义，
/// 在读循环内先完成请求校验与 `ensure_principal_allowed` 后，派发到 `long_tasks` 并发执行。
fn is_whitelisted_network_rpc(request: &JsonRpcRequest) -> bool {
    match request.method.as_str() {
        "probeAccount"
        | "fetchServerMessage"
        | "oauthStart"
        | "discoverEmailProvider"
        | "testProxy"
        | "send"
        | "sendFromAccount" => true,
        "searchMessages" => {
            request
                .params
                .get("scope")
                .and_then(Value::as_str)
                == Some("server")
        }
        "unsubscribeMessage" => {
            request
                .params
                .get("recordManual")
                .and_then(Value::as_bool)
                != Some(true)
        }
        _ => false,
    }
}

async fn execute_whitelisted_network_rpc(
    ctx: &Context,
    origin: RequestOrigin,
    session_id: u64,
    principal: Principal,
    method: &str,
    params: &Value,
) -> HandlerResult {
    match method {
        "searchMessages" => search_messages(ctx, params).await,
        "probeAccount" => probe_account_rpc_detached(ctx, origin, session_id, principal, params).await,
        "fetchServerMessage" => fetch_server_message(ctx, params).await,
        "oauthStart" => oauth_start_rpc_detached(ctx, origin, session_id, principal, params).await,
        "discoverEmailProvider" => discover_email_provider(ctx, params).await,
        "testProxy" => test_proxy(ctx, params).await,
        "send" => send(ctx, params).await,
        "sendFromAccount" => send_from_account_rpc(ctx, params).await,
        "unsubscribeMessage" => unsubscribe_message(ctx, params).await,
        _ => Err(JsonRpcError {
            code: METHOD_NOT_FOUND,
            message: format!("method not found: {method}"),
            data: None,
        }),
    }
}

fn frontend_intent_notification(principal: &Principal, target: &str) -> Option<String> {
    match principal {
        Principal::Frontend(id) if id == target => {
            Some(notification("frontend/intent", json!({ "frontend": target })))
        }
        _ => None,
    }
}

async fn read_frame<R>(reader: &mut R) -> io::Result<Option<Result<Vec<u8>, ()>>>
where
    R: AsyncBufRead + Unpin,
{
    let mut frame = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return if frame.is_empty() {
                Ok(None)
            } else {
                Ok(Some(Ok(frame)))
            };
        }
        let newline = available.iter().position(|b| *b == b'\n');
        let consumed = newline.map(|i| i + 1).unwrap_or(available.len());
        if frame.len().saturating_add(consumed) > MAX_FRAME_BYTES {
            reader.consume(consumed);
            return Ok(Some(Err(())));
        }
        frame.extend_from_slice(&available[..consumed]);
        reader.consume(consumed);
        if newline.is_some() {
            while matches!(frame.last(), Some(b'\n' | b'\r')) {
                frame.pop();
            }
            return Ok(Some(Ok(frame)));
        }
    }
}

/// `serve` 会话的同步事件订阅，正常返回或任务取消时都立即注销。
struct ListenerGuard(Option<Disposer>);

impl ListenerGuard {
    fn new(disposer: Disposer) -> Self {
        ListenerGuard(Some(disposer))
    }
}

impl Drop for ListenerGuard {
    fn drop(&mut self) {
        match self.0.take() {
            Some(Disposer::Sync(dispose)) => dispose(),
            Some(Disposer::Async(_)) => unreachable!("事件监听器应返回同步 disposer"),
            None => {}
        }
    }
}

/// A writer may remain blocked after its reader closes. Dropping a bare
/// `JoinHandle` detaches it, so bound the join and make cancellation explicit.
struct WriterTaskGuard(Option<tokio::task::JoinHandle<()>>);

impl WriterTaskGuard {
    fn new(task: tokio::task::JoinHandle<()>) -> Self {
        Self(Some(task))
    }

    async fn join(mut self) {
        let Some(mut task) = self.0.take() else {
            return;
        };
        if tokio::time::timeout(Duration::from_secs(1), &mut task)
            .await
            .is_err()
        {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for WriterTaskGuard {
    fn drop(&mut self) {
        if let Some(task) = self.0.as_ref() {
            task.abort();
        }
    }
}

/// JSON-RPC over 行分隔流：读请求 → 分发 → 写响应；事件 → 写通知。
///
/// 输出由单一写端任务独占，并拆分为三道（Phase 0'）：
/// - `control`：无损、有界合并的控制事件道（`agent/stopping`、`account/state`、`frontend/intent`、
///   偏好与 provider 变更、`stream/lagged`），`biased` 优先写出，绝不因邮件洪峰丢包；
/// - `tx/rx`：RPC 响应与反向 provider 请求道（异步 await，绝不丢包）；
/// - `data_tx/data_rx`：`MailFiltered`（`message/received`）数据推送道（32 槽背压，满时记录
///   健康计数并经控制道合并通知 `stream/lagged`）。
async fn serve_with_shutdown<R, W, F>(
    ctx: Context,
    origin: RequestOrigin,
    reader: R,
    writer: W,
    shutdown: F,
) where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<String>(OUTPUT_QUEUE_CAPACITY);
    let (data_tx, mut data_rx) = mpsc::channel::<String>(OUTPUT_QUEUE_CAPACITY);
    let control = ControlLane::new();

    // 会话状态先行：推送监听器需要共享主体句柄做投递前过滤（ADR-0018）。
    let mut session = SessionAuth::new(origin);
    // 反向请求帧与响应共用 RPC 写队列（ADR-0021）。
    session.attach_output(tx.clone());

    // 订阅事件 → 服务端推送（scope=ROOT：见所有账户）；按主体 capability 与会话模式过滤。
    // Phase 1c：敏感数据推送（MailFiltered/MailboxChanged/AccountState/FrontendIntent/
    // TranslationProviders/DraftState/AgentStopping）仅在 `SessionEventMode::Default` 下入队，
    // `PendingAuth`（同用户本地流式连接首帧完成前）与 `MenuCompanion` 一律抑制。
    let message_listener = {
        let data_tx = data_tx.clone();
        let control = control.clone();
        let filter_ctx = ctx.clone();
        let principal = session.shared_principal();
        let event_mode = session.shared_event_mode();
        ListenerGuard::new(ctx.on_emit::<MailFiltered>(move |msg| {
            if !is_default_event_mode(&event_mode) {
                return;
            }
            let current_principal = principal.get();
            if !principal_has_capability(&filter_ctx, &current_principal, EVENT_CAPABILITY) {
                return;
            }
            // Phase 3'B（P1-12）：桌面前端连接只收合并后的无正文 `{scope, account, folder, rev}`
            // 失效提示，不再推送 64 KiB 完整邮件体，既省带宽又走无损控制道不丢包。
            // 用户 CLI / 外部插件连接继续保留裁剪正文后的 `message/received` 以保持向后兼容。
            if matches!(current_principal, Principal::Frontend(_)) {
                control.push_mailbox_changed(MailboxChangedEvent {
                    scope: if msg.folder.is_empty() {
                        "account".into()
                    } else {
                        "folder".into()
                    },
                    account: (!msg.account.is_empty()).then_some(msg.account),
                    folder: (!msg.folder.is_empty()).then_some(msg.folder),
                    rev: next_mailbox_rev(),
                });
                return;
            }
            let line = mail_notification(msg);
            if data_tx.try_send(line).is_err() {
                crate::diag_log::health().record_data_push_dropped();
                control.record_data_drop();
            }
        }))
    };
    let mailbox_changed_listener = {
        let control = control.clone();
        let filter_ctx = ctx.clone();
        let principal = session.shared_principal();
        let event_mode = session.shared_event_mode();
        ListenerGuard::new(ctx.on_emit::<MailboxChanged>(move |event| {
            if !is_default_event_mode(&event_mode) {
                return;
            }
            if !principal_has_capability(&filter_ctx, &principal.get(), EVENT_CAPABILITY) {
                return;
            }
            control.push_mailbox_changed(event);
        }))
    };
    let account_listener = {
        let control = control.clone();
        let filter_ctx = ctx.clone();
        let principal = session.shared_principal();
        let event_mode = session.shared_event_mode();
        ListenerGuard::new(ctx.on_emit::<AccountState>(move |info| {
            if !is_default_event_mode(&event_mode) {
                return;
            }
            if !principal_has_capability(&filter_ctx, &principal.get(), EVENT_CAPABILITY) {
                return;
            }
            let account = info.account.clone();
            let line = account_notification(info);
            control.push_account_state(account, line);
        }))
    };
    // ADR-0045：意图入队 → 唤醒目标前端自己的长连接（隐藏在菜单栏的窗口收不到 Reopen）。
    let intent_listener = {
        let control = control.clone();
        let principal = session.shared_principal();
        let event_mode = session.shared_event_mode();
        ListenerGuard::new(ctx.on_emit::<FrontendIntentQueued>(move |frontend| {
            if !is_default_event_mode(&event_mode) {
                return;
            }
            if let Some(line) = frontend_intent_notification(&principal.get(), &frontend) {
                control.push_frontend_intent(line);
            }
        }))
    };
    // ADR-0048：语言偏好变化 → 所有流式连接（含 MenuCompanion；偏好本身对任何主体开放）。
    let locale_listener = {
        let control = control.clone();
        ListenerGuard::new(ctx.on_emit::<LocalePreferenceChanged>(move |effective| {
            control.push_locale(locale_notification(effective));
        }))
    };
    // v0.6 P2-PR1：菜单栏伴侣快照变更 → 仅推给已切换为 `MenuCompanion` 模式的流式连接。
    let menu_snapshot_listener = {
        let control = control.clone();
        let filter_ctx = ctx.clone();
        let principal = session.shared_principal();
        let event_mode = session.shared_event_mode();
        ListenerGuard::new(ctx.on_emit::<MenuSnapshotChanged>(move |snapshot| {
            if !is_menu_companion_mode(&event_mode) {
                return;
            }
            if !principal_has_capability(&filter_ctx, &principal.get(), EVENT_CAPABILITY) {
                return;
            }
            control.push_menu_snapshot(menu_snapshot_notification(snapshot));
        }))
    };
    // 全局代理偏好/系统代理变化 → 仅常规流式连接（Open 无秘密摘要；MenuCompanion 抑制）。
    let proxy_listener = {
        let control = control.clone();
        let event_mode = session.shared_event_mode();
        ListenerGuard::new(ctx.on_emit::<ProxyPreferenceChanged>(move |event| {
            if is_menu_companion_mode(&event_mode) {
                return;
            }
            control.push_proxy(proxy_notification(event));
        }))
    };
    // ADR-0050：外部翻译 provider 注册/状态变化 → 按 `plugins_manage` 权限过滤推送（PendingAuth / MenuCompanion 抑制）。
    let translation_providers_listener = {
        let control = control.clone();
        let filter_ctx = ctx.clone();
        let principal = session.shared_principal();
        let event_mode = session.shared_event_mode();
        ListenerGuard::new(ctx.on_emit::<TranslationProvidersChanged>(move |event| {
            if !is_default_event_mode(&event_mode) {
                return;
            }
            if !principal_has_capability(&filter_ctx, &principal.get(), "plugins_manage") {
                return;
            }
            control.push_translation_providers(translation_providers_notification(event));
        }))
    };
    // 用户请求整体停机 → 已认证前端在排空窗口内刷盘草稿、撤下 Dock 图标后自行退出（PendingAuth / MenuCompanion 抑制）。
    let stopping_listener = agent_stopping_listener_with_mode(
        &ctx,
        control.clone(),
        session.shared_principal(),
        session.shared_event_mode(),
    );
    // P0-2：后台草稿投递状态变迁（sending → sent/failed/unknown）按 `drafts_read` 过滤推送（PendingAuth / MenuCompanion 抑制）。
    let draft_listener = {
        let control = control.clone();
        let filter_ctx = ctx.clone();
        let principal = session.shared_principal();
        let event_mode = session.shared_event_mode();
        ListenerGuard::new(ctx.on_emit::<DraftStateChanged>(move |event| {
            if !is_default_event_mode(&event_mode) {
                return;
            }
            if !principal_has_capability(&filter_ctx, &principal.get(), "drafts_read") {
                return;
            }
            let draft_id = event.id.clone();
            control.push_draft_state(draft_id, draft_state_notification(event));
        }))
    };

    // 写端任务：独占 writer，`biased` 优先排空控制道，再处理 RPC 响应与数据推送，单帧写带超时。
    let (writer_done_tx, mut writer_done_rx) = oneshot::channel();
    let writer_control = control.clone();
    let writer_task = WriterTaskGuard::new(tokio::spawn(async move {
        let mut w = writer;
        let mut rpc_closed = false;
        let mut data_closed = false;
        loop {
            if let Some(line) = writer_control.pop_next() {
                if !write_frame_bounded(&mut w, &line).await {
                    break;
                }
                continue;
            }
            if rpc_closed && data_closed && writer_control.is_closed() {
                break;
            }
            let frame = tokio::select! {
                biased;
                _ = writer_control.notified() => {
                    continue;
                }
                maybe_rpc = rx.recv(), if !rpc_closed => match maybe_rpc {
                    Some(line) => line,
                    None => {
                        rpc_closed = true;
                        continue;
                    }
                },
                maybe_data = data_rx.recv(), if !data_closed => match maybe_data {
                    Some(line) => line,
                    None => {
                        data_closed = true;
                        continue;
                    }
                },
            };
            if !write_frame_bounded(&mut w, &frame).await {
                break;
            }
        }
        let _ = writer_done_tx.send(());
    }));

    // 已鉴权的翻译长任务（invokeTranslation / testTranslationProvider）与慢网络白名单任务脱离读循环并发执行；
    // 纯只读白名单任务走独立有界 `read_tasks`（<= MAX_INFLIGHT_READ_TASKS），受双向 RYOW 屏障保护。
    let mut long_tasks = tokio::task::JoinSet::<()>::new();
    let mut read_tasks = tokio::task::JoinSet::<()>::new();

    // 读端：逐行解析 → 分发 → 响应。会话状态（ADR-0017 主体绑定）随连接存续。
    let mut reader = reader;
    tokio::pin!(shutdown);
    'read_loop: loop {
        while long_tasks.try_join_next().is_some() {}
        while read_tasks.try_join_next().is_some() {}
        let next_frame = tokio::select! {
            result = read_frame(&mut reader) => result,
            _ = &mut writer_done_rx => break,
            _ = &mut shutdown => break,
        };
        let frame = match next_frame {
            Ok(Some(Ok(frame))) => frame,
            Ok(Some(Err(()))) => {
                let _ = session.consume_first_frame();
                let resp = JsonRpcResponse::err(
                    Value::Null,
                    JsonRpcError {
                        code: INVALID_REQUEST,
                        message: format!("request too large (max {MAX_FRAME_BYTES} bytes)"),
                        data: None,
                    },
                );
                let _ = tx.send(response_line(resp)).await;
                break;
            }
            Ok(None) | Err(_) => break,
        };
        if frame.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        // Phase 1c 最外层首帧门禁：凡非空帧（含坏帧、伪造反向应答、通知、并发读、重复认证）
        // 均在此立即消费首帧资格，彻底堵死一切旁路。
        let is_first_frame = session.consume_first_frame();
        // ADR-0021 / ADR-0050：按帧形状区分反向应答与普通请求；已命中与迟到丢弃的应答
        // 均直接 continue，绝不落回 parse_request 误发错误帧。
        if may_be_provider_response(&frame) {
            match route_provider_response(&ctx, &frame, &session) {
                crate::provider::ResponseRouteOutcome::Routed
                | crate::provider::ResponseRouteOutcome::DroppedLateResponse => continue,
                crate::provider::ResponseRouteOutcome::NotResponse => {}
            }
        }
        let request = match parse_request(&frame) {
            Ok(req) => req,
            Err(resp) => {
                let is_malformed_bootstrap = serde_json::from_slice::<Value>(&frame)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("method")
                            .and_then(Value::as_str)
                            .map(|method| method == "bootstrapSession")
                    })
                    .unwrap_or(false);
                if tx.send(response_line(*resp)).await.is_err() || is_malformed_bootstrap {
                    break;
                }
                continue;
            }
        };
        // Phase 1c：`bootstrapSession` 必须在最外层读循环拦截（绝不进入纯只读并发池、
        // 慢网络池或静默通知分支），校验首帧、非通知、来源、权威目录与身份缝；任意失败立即关闭连接。
        if request.method == "bootstrapSession" {
            if !drain_read_tasks(&mut read_tasks, &mut writer_done_rx, &mut shutdown).await {
                break;
            }
            let resp = bootstrap_session_rpc(
                &ctx,
                origin,
                &mut session,
                Some(&control),
                &request,
                is_first_frame,
            )
            .await;
            let send_ok = tx.send(resp.into_line()).await.is_ok();
            if !send_ok || session.close_after_reply() {
                break;
            }
            continue;
        }
        // 非认证/非 menuSubscribe 的合法首帧：若会话仍处于 `PendingAuth`，切入 `Default`
        // 放行常规 `User` 推送契约（保持 CLI / 外部脚本被动监听行为不变）。
        if request.method != "authenticate" && request.method != "menuSubscribe" {
            session.activate_default_pushes_if_pending(&control);
        }
        // Phase 1b：严格正白名单纯只读 RPC（并发走 `ReadPool`，单会话 <= 4、全局 <= 16）。
        if !request.id.is_null() && is_pure_read_rpc(&request) {
            if !validate_request_shape(&request) {
                let resp = JsonRpcResponse::err(
                    Value::Null,
                    JsonRpcError {
                        code: INVALID_REQUEST,
                        message: "invalid JSON-RPC 2.0 request".into(),
                        data: None,
                    },
                );
                if tx.send(response_line(resp)).await.is_err() {
                    break;
                }
                continue;
            }
            if let Err(error) = ensure_principal_allowed(&ctx, &session, &request.method) {
                let resp = JsonRpcResponse::err(request.id.clone(), error);
                if tx.send(response_line(resp)).await.is_err() {
                    break;
                }
                continue;
            }
            while read_tasks.len() >= MAX_INFLIGHT_READ_TASKS {
                tokio::select! {
                    _ = read_tasks.join_next() => {}
                    _ = &mut writer_done_rx => break 'read_loop,
                    _ = &mut shutdown => break 'read_loop,
                }
            }
            let global_permit = tokio::select! {
                permit = Arc::clone(global_read_rpc_semaphore()).acquire_owned() => {
                    match permit {
                        Ok(permit) => permit,
                        Err(_) => break 'read_loop,
                    }
                }
                _ = &mut writer_done_rx => break 'read_loop,
                _ = &mut shutdown => break 'read_loop,
            };
            let req_id = request.id.clone();
            let method = request.method.clone();
            let params = request.params.clone();
            let tx_reply = tx.clone();
            let task_ctx = ctx.clone();
            let principal = session.principal();
            read_tasks.spawn(async move {
                let _permit = global_permit;
                let resp =
                    execute_pure_read_rpc(&task_ctx, origin, principal, req_id, &method, &params)
                        .await;
                let _ = tx_reply.send(resp.into_line()).await;
            });
            continue;
        }
        // 双向 RYOW 屏障（Codex B3）：任意非纯只读请求执行前，先排干全部在途 `read_tasks`（`R_before`），
        // 且后续帧（`R_after`）在当前串行写/认证/订阅完成前不会进入读循环。
        if !drain_read_tasks(&mut read_tasks, &mut writer_done_rx, &mut shutdown).await {
            break;
        }
        if request.id.is_null() {
            let _ = dispatch_response_with_session(&ctx, origin, &mut session, &request).await;
            continue; // JSON-RPC 通知：执行，但不响应。
        }
        // ADR-0050：已鉴权的翻译长任务在读循环同步完成鉴权/参数/并发槽预留，随后异步派发。
        if matches!(
            request.method.as_str(),
            "invokeTranslation" | "testTranslationProvider"
        ) {
            if let Err(error) = ensure_principal_allowed(&ctx, &session, &request.method) {
                let resp = JsonRpcResponse::err(request.id.clone(), error);
                if tx.send(response_line(resp)).await.is_err() {
                    break;
                }
                continue;
            }
            let req_id = request.id.clone();
            let tx_reply = tx.clone();
            let task_ctx = ctx.clone();
            if request.method == "invokeTranslation" {
                match prepare_invoke_translation(&ctx, origin, &session, &request.params) {
                    Ok(prepared) => {
                        long_tasks.spawn(async move {
                            let resp = match execute_invoke_translation(&task_ctx, prepared).await {
                                Ok(v) => JsonRpcResponse::ok(req_id, v),
                                Err(e) => JsonRpcResponse::err(req_id, e),
                            };
                            let _ = tx_reply.send(response_line(resp)).await;
                        });
                    }
                    Err(error) => {
                        if tx
                            .send(response_line(JsonRpcResponse::err(req_id, error)))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            } else {
                match prepare_test_translation_provider(&ctx, origin, &session, &request.params) {
                    Ok(prepared) => {
                        long_tasks.spawn(async move {
                            let resp =
                                match execute_test_translation_provider(&task_ctx, prepared).await {
                                    Ok(v) => JsonRpcResponse::ok(req_id, v),
                                    Err(e) => JsonRpcResponse::err(req_id, e),
                                };
                            let _ = tx_reply.send(response_line(resp)).await;
                        });
                    }
                    Err(error) => {
                        if tx
                            .send(response_line(JsonRpcResponse::err(req_id, error)))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            continue;
        }
        // P1-9：白名单慢网络 RPC（不碰 `&mut session`，本地 Store 读写保持严格串行 RYOW）。
        if is_whitelisted_network_rpc(&request) {
            if !validate_request_shape(&request) {
                let resp = JsonRpcResponse::err(
                    Value::Null,
                    JsonRpcError {
                        code: INVALID_REQUEST,
                        message: "invalid JSON-RPC 2.0 request".into(),
                        data: None,
                    },
                );
                if tx.send(response_line(resp)).await.is_err() {
                    break;
                }
                continue;
            }
            if let Err(error) = ensure_principal_allowed(&ctx, &session, &request.method) {
                let resp = JsonRpcResponse::err(request.id.clone(), error);
                if tx.send(response_line(resp)).await.is_err() {
                    break;
                }
                continue;
            }
            if matches!(request.method.as_str(), "send" | "sendFromAccount")
                && request
                    .params
                    .get("attachments")
                    .and_then(Value::as_array)
                    .is_some_and(|items| items.iter().any(|v| v.get("upload_id").is_some()))
                && !principal_has_capability(&ctx, &session.principal(), "drafts_read")
            {
                let resp = JsonRpcResponse::err(
                    request.id.clone(),
                    JsonRpcError {
                        code: METHOD_NOT_PERMITTED,
                        message: "发送草稿附件还需 drafts_read".into(),
                        data: None,
                    },
                );
                if tx.send(response_line(resp)).await.is_err() {
                    break;
                }
                continue;
            }
            while long_tasks.len() >= MAX_INFLIGHT_LONG_TASKS {
                if long_tasks.join_next().await.is_none() {
                    break;
                }
            }
            let req_id = request.id.clone();
            let method = request.method.clone();
            let params = request.params.clone();
            let tx_reply = tx.clone();
            let task_ctx = ctx.clone();
            let session_id = session.session_id();
            let principal = session.principal();
            long_tasks.spawn(async move {
                let resp = match execute_whitelisted_network_rpc(
                    &task_ctx, origin, session_id, principal, &method, &params,
                )
                .await
                {
                    Ok(v) => JsonRpcResponse::ok(req_id, v),
                    Err(e) => JsonRpcResponse::err(req_id, e),
                };
                let _ = tx_reply.send(response_line(resp)).await;
            });
            continue;
        }
        let resp = dispatch_response_with_session(&ctx, origin, &mut session, &request).await;
        if request.method == "authenticate" && session.principal() != Principal::User {
            session.activate_default_pushes_if_pending(&control);
        } else if request.method == "menuSubscribe"
            && is_menu_companion_mode(&session.shared_event_mode())
        {
            control.clear_non_menu_pending();
        }
        if tx.send(resp.into_line()).await.is_err() {
            break;
        }
        if session.close_after_reply() {
            break; // ADR-0017：AUTH_REJECTED 应答后立即关闭，不降级为 User 会话。
        }
    }

    drop(message_listener);
    drop(mailbox_changed_listener);
    drop(account_listener);
    drop(intent_listener);
    drop(stopping_listener);
    drop(draft_listener);
    drop(locale_listener);
    drop(menu_snapshot_listener);
    drop(proxy_listener);
    drop(translation_providers_listener);
    // ADR-0050：调用会话断开 → 立即取消该会话全部在途翻译任务并尽力通知插件。
    if let Some(tr_registry) = ctx.get::<crate::translation_provider::TranslationProviderRegistry>()
    {
        tr_registry.cancel_session(session.session_id());
    }
    // OAuth2（PR 2）：IPC 会话断开 → 立即取消该会话活跃授权流程、关闭回环监听并丢弃未消费句柄。
    if let Some(manager) = ctx.get::<crate::accounts::AccountManager>() {
        manager.oauth_flows().cancel_session(session.session_id());
    }
    if tokio::time::timeout(Duration::from_millis(200), async {
        while read_tasks.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        read_tasks.abort_all();
        while read_tasks.join_next().await.is_some() {}
    }
    if tokio::time::timeout(Duration::from_millis(500), async {
        while long_tasks.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        long_tasks.abort_all();
        while long_tasks.join_next().await.is_some() {}
    }
    // ADR-0021：连接关闭 → 按属主注销 transport provider 端点并让其未决调用立即失败。
    if let Some((plugin_id, endpoint)) = session.take_registered() {
        let removed = ctx
            .get::<crate::provider::ProviderRegistry>()
            .map(|registry| registry.remove_if_owner(&plugin_id, &endpoint))
            .unwrap_or(false);
        endpoint.fail_pending("provider 连接已关闭");
        if removed {
            eprintln!("[maild/provider] {plugin_id} 的 provider 端点随连接注销");
        }
    }
    // ADR-0050：连接关闭 → 独立按属主注销 translation provider 端点、撤销活跃代次并广播变更。
    if let Some((plugin_id, endpoint)) = session.take_registered_translation() {
        let removed = ctx
            .get::<crate::translation_provider::TranslationProviderRegistry>()
            .map(|registry| {
                registry.remove_if_owner(&plugin_id, &endpoint, "translation provider 连接已关闭")
            })
            .unwrap_or(false);
        if removed {
            crate::translation_provider::emit_providers_changed(&ctx);
            eprintln!(
                "[maild/translation] {plugin_id}（generation={}）的翻译端点随连接注销",
                endpoint.generation()
            );
        }
    }
    session.provider_calls().fail_all("provider 连接已关闭");
    drop(session);
    drop(tx);
    drop(data_tx);
    control.close();
    writer_task.join().await;
}

/// 廉价预筛：可能成为反向应答的帧必含 result 或 error 键名。
fn may_be_provider_response(frame: &[u8]) -> bool {
    const NEEDLES: [&[u8]; 2] = [b"\"result\"", b"\"error\""];
    NEEDLES
        .iter()
        .any(|needle| window_contains(frame, needle))
}

fn window_contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// 把入站帧按反向调用应答路由到本会话的 pending 表。
///
/// 显式区分 `NotResponse`、`Routed`、`DroppedLateResponse`：
/// - 带 `method` 或缺非空 `id` 或未恰含 `result`/`error` 之一的帧返回 `NotResponse`；
/// - 命中 pending 表返回 `Routed`；
/// - 合法应答但 pending 已移除（超时/取消/撤销）则静默丢弃、计数并返回 `DroppedLateResponse`，
///   调用方不得落入请求解析或回发错误帧。
fn route_provider_response(
    ctx: &Context,
    frame: &[u8],
    session: &SessionAuth,
) -> crate::provider::ResponseRouteOutcome {
    use crate::provider::ResponseRouteOutcome;
    let Ok(value) = serde_json::from_slice::<Value>(frame) else {
        return ResponseRouteOutcome::NotResponse;
    };
    let Some(object) = value.as_object() else {
        return ResponseRouteOutcome::NotResponse;
    };
    if object.contains_key("method") || !object.contains_key("id") {
        return ResponseRouteOutcome::NotResponse;
    }
    let has_result = object.contains_key("result");
    let has_error = object.contains_key("error");
    if has_result == has_error {
        return ResponseRouteOutcome::NotResponse;
    }
    let Some(id) = object.get("id").filter(|id| !id.is_null()) else {
        return ResponseRouteOutcome::NotResponse;
    };
    let reply = if has_result {
        crate::provider::ProviderReply::Ok(object.get("result").cloned().unwrap_or(Value::Null))
    } else if let Some(error) = object.get("error").and_then(|error| error.as_object()) {
        crate::provider::ProviderReply::Err {
            code: error
                .get("code")
                .and_then(Value::as_i64)
                .unwrap_or(crate::provider::PROVIDER_ERROR),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        }
    } else {
        return ResponseRouteOutcome::NotResponse;
    };
    if session.provider_calls().route(&id.to_string(), reply) {
        ResponseRouteOutcome::Routed
    } else {
        if let Some(registry) = ctx.get::<crate::provider::ProviderRegistry>() {
            registry.note_late_response();
            eprintln!(
                "[maild/provider] 迟到应答丢弃 id={id}（累计 {}）",
                registry.late_responses()
            );
        }
        if let Some(registry) = ctx.get::<crate::translation_provider::TranslationProviderRegistry>()
        {
            registry.note_late_response();
        }
        ResponseRouteOutcome::DroppedLateResponse
    }
}

pub async fn serve<R, W>(ctx: Context, reader: R, writer: W)
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_with_origin(ctx, RequestOrigin::Stdio, reader, writer).await;
}

/// 显式指定请求来源的流式服务入口（Unix socket / named pipe 会话用）。
pub async fn serve_with_origin<R, W>(ctx: Context, origin: RequestOrigin, reader: R, writer: W)
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_with_shutdown(ctx, origin, reader, writer, std::future::pending()).await;
}

/// stdio 传输入口：stdin / stdout 行分隔 JSON-RPC。
async fn serve_stdio(ctx: Context) {
    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    serve(ctx, stdin, stdout).await;
}

// —— 本地 IPC 传输 ——

struct StreamSessions {
    tasks: tokio::task::JoinSet<()>,
    shutdown: watch::Sender<bool>,
}

impl StreamSessions {
    fn new() -> Self {
        Self {
            tasks: tokio::task::JoinSet::new(),
            shutdown: watch::channel(false).0,
        }
    }
}

fn spawn_stream_session<S>(
    sessions: &mut StreamSessions,
    stream: S,
    ctx: &Context,
    origin: RequestOrigin,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    if sessions.tasks.len() >= MAX_STREAM_SESSIONS {
        return;
    }
    let (read, write) = tokio::io::split(stream);
    let ctx = ctx.clone();
    let mut shutdown_rx = sessions.shutdown.subscribe();
    sessions.tasks.spawn(async move {
        serve_with_shutdown(
            ctx,
            origin,
            BufReader::new(read),
            write,
            async move {
                let _ = shutdown_rx.changed().await;
            },
        )
        .await;
    });
}

async fn close_stream_sessions(sessions: &mut StreamSessions) {
    sessions.shutdown.send_replace(true);
    let joined = tokio::time::timeout(Duration::from_secs(2), async {
        while sessions.tasks.join_next().await.is_some() {}
    })
    .await;
    if joined.is_err() {
        sessions.tasks.abort_all();
        while sessions.tasks.join_next().await.is_some() {}
    }
}

#[cfg(unix)]
struct UnixSocketGuard {
    path: PathBuf,
    device: u64,
    inode: u64,
    remove_on_drop: bool,
}

#[cfg(unix)]
impl UnixSocketGuard {
    fn capture(path: &Path, remove_on_drop: bool) -> Option<Self> {
        use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};

        let metadata = std::fs::symlink_metadata(path).ok()?;
        if !metadata.file_type().is_socket() || metadata.uid() != unsafe { libc::geteuid() } {
            return None;
        }
        Some(Self {
            path: path.to_owned(),
            device: metadata.dev(),
            inode: metadata.ino(),
            remove_on_drop,
        })
    }

    fn from_listener(listener: &tokio::net::UnixListener) -> Option<Self> {
        let address = listener.local_addr().ok()?;
        Self::capture(address.as_pathname()?, true)
    }
}

#[cfg(unix)]
impl Drop for UnixSocketGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};

        if !self.remove_on_drop {
            return;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&self.path) else {
            return;
        };
        if metadata.file_type().is_socket()
            && metadata.dev() == self.device
            && metadata.ino() == self.inode
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(unix)]
fn bind_unix_socket(path: &Path) -> Result<(tokio::net::UnixListener, UnixSocketGuard), String> {
    use std::os::unix::fs::PermissionsExt as _;

    validate_unix_socket_path(&path.to_string_lossy())?;
    let listener = match std::os::unix::net::UnixListener::bind(path) {
        Ok(listener) => listener,
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
            // A previous process can leave a socket inode behind after a crash,
            // but there is no atomic portable pathname operation that proves an
            // inode is still the one probed before unlink. Refuse every occupied
            // pathname instead of risking deletion of an active listener.
            return Err(format!(
                "api Unix socket 路径已被占用（不会自动删除 stale 文件）: {} ({error})",
                path.display()
            ));
        }
        Err(error) => {
            return Err(format!(
                "api Unix socket 绑定 {} 失败: {error}",
                path.display()
            ));
        }
    };
    let guard = UnixSocketGuard::capture(path, true).ok_or_else(|| {
        format!(
            "api Unix socket 绑定后无法确认路径所有权: {}",
            path.display()
        )
    })?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("api Unix socket 设置权限 {} 失败: {error}", path.display()))?;
    listener.set_nonblocking(true).map_err(|error| {
        format!(
            "api Unix socket 设置 nonblocking {} 失败: {error}",
            path.display()
        )
    })?;
    let listener = tokio::net::UnixListener::from_std(listener).map_err(|error| {
        format!(
            "api Unix socket listener 初始化 {} 失败: {error}",
            path.display()
        )
    })?;
    Ok((listener, guard))
}

#[cfg(unix)]
async fn serve_unix_guarded<F>(
    listener: tokio::net::UnixListener,
    ctx: Context,
    shutdown: F,
    _socket_guard: Option<UnixSocketGuard>,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let mut sessions = StreamSessions::new();
    tokio::pin!(shutdown);
    let result = loop {
        tokio::select! {
            _ = &mut shutdown => break Ok(()),
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    spawn_stream_session(&mut sessions, stream, &ctx, RequestOrigin::UnixSocket)
                }
                Err(error) => break Err(error),
            },
            joined = sessions.tasks.join_next(), if !sessions.tasks.is_empty() => {
                if let Some(Err(error)) = joined {
                    eprintln!("[maild/api] IPC session task failed: {error}");
                }
            }
        }
    };
    close_stream_sessions(&mut sessions).await;
    result
}

/// 在已绑定的 Unix domain socket 上提供多客户端 JSON-RPC。
///
/// 关闭时会结束已接受的会话，并仅在路径仍指向该 listener 时删除
/// socket 文件，避免删掉之后创建的新 listener。
#[cfg(unix)]
pub async fn serve_unix<F>(
    listener: tokio::net::UnixListener,
    ctx: Context,
    shutdown: F,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let guard = UnixSocketGuard::from_listener(&listener);
    serve_unix_guarded(listener, ctx, shutdown, guard).await
}

/// `serve_unix` 的显式别名。
#[cfg(unix)]
pub async fn serve_unix_socket<F>(
    listener: tokio::net::UnixListener,
    ctx: Context,
    shutdown: F,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    serve_unix(listener, ctx, shutdown).await
}

#[cfg(windows)]
fn create_named_pipe(
    name: &str,
    first: bool,
) -> io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let mut options = ServerOptions::new();
    options
        .first_pipe_instance(first)
        .reject_remote_clients(true);
    let mut security = NamedPipeSecurity::for_current_user()?;
    // Tokio's `create` passes a null SECURITY_ATTRIBUTES pointer, which gives
    // the pipe the default (often NULL-DACL) security descriptor. Keep the
    // descriptor alive through CreateNamedPipeW; the OS copies it on create.
    // Residual: this scopes access to the current Windows user SID (and keeps
    // remote clients rejected), so separate logon sessions of that same user
    // are intentionally not distinguished by this portable Tokio API.
    unsafe {
        options.create_with_security_attributes_raw(
            name,
            &mut security.attributes as *mut _ as *mut std::ffi::c_void,
        )
    }
}

#[cfg(windows)]
struct NamedPipeSecurity {
    attributes: windows_sys::Win32::Security::SECURITY_ATTRIBUTES,
    descriptor: windows_sys::Win32::Security::PSECURITY_DESCRIPTOR,
}

#[cfg(windows)]
impl NamedPipeSecurity {
    fn for_current_user() -> io::Result<Self> {
        use std::mem::size_of;
        use std::ptr::null_mut;
        use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
        use windows_sys::Win32::Security::Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        };
        use windows_sys::Win32::Security::{
            GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        let mut token = null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }

        let result = (|| {
            let mut required = 0;
            // The first query intentionally supplies no buffer to obtain the
            // variable-sized TOKEN_USER record.
            unsafe {
                GetTokenInformation(token, TokenUser, null_mut(), 0, &mut required);
            }
            if required == 0 {
                return Err(io::Error::last_os_error());
            }
            let word_count = (required as usize).div_ceil(size_of::<u64>());
            let mut token_user = vec![0u64; word_count];
            if unsafe {
                GetTokenInformation(
                    token,
                    TokenUser,
                    token_user.as_mut_ptr() as *mut _,
                    (token_user.len() * size_of::<u64>()) as u32,
                    &mut required,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            let token_user = unsafe { &*(token_user.as_ptr() as *const TOKEN_USER) };
            let mut sid_string = null_mut();
            if unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_string) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let sid = unsafe {
                let mut length = 0;
                while *sid_string.add(length) != 0 {
                    length += 1;
                }
                String::from_utf16_lossy(std::slice::from_raw_parts(sid_string, length))
            };
            unsafe { LocalFree(sid_string as _) };

            let sddl = format!("O:{sid}G:{sid}D:P(A;;GA;;;{sid})");
            let mut sddl_w: Vec<u16> = sddl.encode_utf16().collect();
            sddl_w.push(0);
            let mut descriptor = null_mut();
            let mut descriptor_size = 0;
            if unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl_w.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    &mut descriptor_size,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            if descriptor_size == 0 || descriptor.is_null() {
                unsafe { LocalFree(descriptor as _) };
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Windows named pipe security descriptor is empty",
                ));
            }
            Ok(Self {
                attributes: windows_sys::Win32::Security::SECURITY_ATTRIBUTES {
                    nLength: size_of::<windows_sys::Win32::Security::SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: descriptor,
                    bInheritHandle: 0,
                },
                descriptor,
            })
        })();
        unsafe { CloseHandle(token) };
        result
    }
}

#[cfg(windows)]
impl Drop for NamedPipeSecurity {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::LocalFree;

        if !self.descriptor.is_null() {
            unsafe { LocalFree(self.descriptor as _) };
        }
    }
}

#[cfg(windows)]
async fn serve_named_pipe_from<F>(
    name: String,
    mut server: tokio::net::windows::named_pipe::NamedPipeServer,
    ctx: Context,
    shutdown: F,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let mut sessions = StreamSessions::new();
    tokio::pin!(shutdown);
    let result = loop {
        tokio::select! {
            _ = &mut shutdown => break Ok(()),
            connected = server.connect() => {
                connected?;
                let stream = server;
                server = create_named_pipe(&name, false)?;
                spawn_stream_session(&mut sessions, stream, &ctx, RequestOrigin::NamedPipe);
            },
            joined = sessions.tasks.join_next(), if !sessions.tasks.is_empty() => {
                if let Some(Err(error)) = joined {
                    eprintln!("[maild/api] IPC session task failed: {error}");
                }
            }
        }
    };
    close_stream_sessions(&mut sessions).await;
    result
}

/// 在 Windows named pipe 上提供多客户端 JSON-RPC。
#[cfg(windows)]
pub async fn serve_named_pipe<F>(name: String, ctx: Context, shutdown: F) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    validate_named_pipe_name(&name)
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
    let server = create_named_pipe(&name, true)?;
    serve_named_pipe_from(name, server, ctx, shutdown).await
}

// —— HTTP 传输 ——

#[derive(Clone)]
struct HttpState {
    ctx: Context,
    token: Arc<str>,
}

fn bearer_matches(headers: &HeaderMap, expected: &str) -> bool {
    let Some(presented) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
    else {
        return false;
    };
    presented.len() == expected.len() && bool::from(presented.as_bytes().ct_eq(expected.as_bytes()))
}

async fn require_bearer(
    State(state): State<HttpState>,
    headers: HeaderMap,
    request: Request,
    next: Next,
) -> Response {
    if bearer_matches(&headers, &state.token) {
        return next.run(request).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
    )
        .into_response()
}

fn bounded_http_bytes(bytes: Vec<u8>) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        bytes,
    )
        .into_response()
}

fn bounded_http_response(response: JsonRpcResponse) -> Response {
    bounded_http_bytes(bounded_response_bytes(response))
}

async fn http_rpc(State(state): State<HttpState>, body: Bytes) -> Response {
    let request = match parse_request(&body) {
        Ok(request) => request,
        Err(response) => {
            return bounded_http_response(*response);
        }
    };
    let mut session = SessionAuth::new(RequestOrigin::Http);
    if request.id.is_null() {
        let _ =
            dispatch_response_with_session(&state.ctx, RequestOrigin::Http, &mut session, &request)
                .await;
        return StatusCode::NO_CONTENT.into_response();
    }
    let response =
        dispatch_response_with_session(&state.ctx, RequestOrigin::Http, &mut session, &request)
            .await;
    bounded_http_bytes(response.into_bytes())
}

fn http_router(ctx: Context, token: String) -> Router {
    let state = HttpState {
        ctx,
        token: Arc::from(token),
    };
    Router::new()
        .route("/rpc", post(http_rpc))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_bearer,
        ))
        .layer(DefaultBodyLimit::max(MAX_FRAME_BYTES))
        .with_state(state)
}

/// 在已绑定的回环 listener 上提供 JSON-RPC HTTP；主要供插件和 hermetic 测试复用。
pub async fn serve_http<F>(
    listener: tokio::net::TcpListener,
    ctx: Context,
    token: String,
    shutdown: F,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let local_addr = listener.local_addr()?;
    if !local_addr.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("api HTTP 只允许回环地址，收到: {local_addr}"),
        ));
    }
    validate_bearer_token(&token)
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
    axum::serve(listener, http_router(ctx, token))
        .with_graceful_shutdown(shutdown)
        .await
}

// —— 插件 ——

/// api 插件：inject 配置 → 启动 stdio、HTTP 或本地 IPC JSON-RPC server。
pub struct ApiPlugin;

impl Plugin for ApiPlugin {
    fn inject(&self) -> Vec<TypeId> {
        vec![TypeId::of::<ApiConfig>()]
    }

    fn apply(&self, ctx: &Context) -> Result<(), PluginError> {
        // 尽早固定进程启动时刻，供 getAgentInfo 诊断字段使用（ADR-0016）。
        started_at_epoch_millis();
        // 幂等挂载菜单栏伴侣摘要枢纽，供 `menuSubscribe` / `getMenuOtpCode` 使用（v0.6 P2-PR1）。
        MenuSummaryHub::mount(ctx);
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|_| "api 插件需要在 tokio 运行时内挂载（用守护进程运行）")?;
        let cfg = ctx.get::<ApiConfig>().expect("inject 就绪");
        validate_api_config(&cfg)?;
        let (task, shutdown) = match cfg.transport.as_str() {
            "stdio" => {
                let ctx2 = ctx.clone();
                let task = handle.spawn(async move {
                    serve_stdio(ctx2).await;
                });
                (task, None)
            }
            "http" => {
                let (listen, token) = validate_http_config(&cfg)?;
                let listener = std::net::TcpListener::bind(listen)
                    .map_err(|e| format!("api HTTP 绑定 {listen} 失败: {e}"))?;
                let bound_addr = listener
                    .local_addr()
                    .map_err(|e| format!("api HTTP 读取监听地址失败: {e}"))?;
                listener
                    .set_nonblocking(true)
                    .map_err(|e| format!("api HTTP 设置 nonblocking 失败: {e}"))?;
                let listener = tokio::net::TcpListener::from_std(listener)
                    .map_err(|e| format!("api HTTP listener 初始化失败: {e}"))?;
                let (shutdown_tx, shutdown_rx) = oneshot::channel();
                let ctx2 = ctx.clone();
                eprintln!("[maild/api] HTTP listening on http://{bound_addr}/rpc");
                let task = handle.spawn(async move {
                    if let Err(e) = serve_http(listener, ctx2, token, async move {
                        let _ = shutdown_rx.await;
                    })
                    .await
                    {
                        eprintln!("[maild] api HTTP 服务退出: {e}");
                    }
                });
                (task, Some(shutdown_tx))
            }
            #[cfg(unix)]
            "unix" | "unix_socket" | "socket" | "ipc" => {
                let path = PathBuf::from(&cfg.listen);
                let (listener, guard) = bind_unix_socket(&path)?;
                let (shutdown_tx, shutdown_rx) = oneshot::channel();
                let ctx2 = ctx.clone();
                eprintln!("[maild/api] Unix socket listening on {}", path.display());
                let task = handle.spawn(async move {
                    if let Err(error) = serve_unix_guarded(
                        listener,
                        ctx2,
                        async move {
                            let _ = shutdown_rx.await;
                        },
                        Some(guard),
                    )
                    .await
                    {
                        eprintln!("[maild] api Unix socket 服务退出: {error}");
                    }
                });
                (task, Some(shutdown_tx))
            }
            #[cfg(windows)]
            "named_pipe" | "pipe" | "ipc" => {
                let name = cfg.listen.clone();
                let server = create_named_pipe(&name, true)
                    .map_err(|error| format!("api named pipe 创建 {name} 失败: {error}"))?;
                let (shutdown_tx, shutdown_rx) = oneshot::channel();
                let ctx2 = ctx.clone();
                eprintln!("[maild/api] named pipe listening on {name}");
                let task = handle.spawn(async move {
                    if let Err(error) = serve_named_pipe_from(name, server, ctx2, async move {
                        let _ = shutdown_rx.await;
                    })
                    .await
                    {
                        eprintln!("[maild] api named pipe 服务退出: {error}");
                    }
                });
                (task, Some(shutdown_tx))
            }
            _ => unreachable!("transport was validated before dispatch"),
        };

        ctx.effect_async(async move {
            let mut task = task;
            if let Some(shutdown) = shutdown {
                let _ = shutdown.send(());
                if tokio::time::timeout(Duration::from_secs(5), &mut task)
                    .await
                    .is_err()
                {
                    task.abort();
                    let _ = task.await;
                }
            } else {
                task.abort();
                let _ = task.await;
            }
        });
        Ok(())
    }
}

#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod agent_control_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::Poll;

    use cordis::FiberState;
    use serde_json::json;

    /// ADR-0048 决策 3：写队列摘要的固定说明带稳定 code，服务器原文不进摘要。
    #[test]
    fn pending_op_summaries_carry_a_stable_detail_code() {
        use crate::pending::{OpKind, OpState, PendingOp};
        let op = |state, detail: &str| PendingOp {
            id: 1,
            account: "demo".into(),
            folder_id: 1,
            folder: "INBOX".into(),
            uid: "7".into(),
            kind: OpKind::Move,
            payload: r#"{"target":"Archive"}"#.into(),
            state,
            attempts: 3,
            created_at: 1,
            updated_at: 1,
            detail: detail.into(),
        };
        for (state, detail, code) in [
            (OpState::Failed, "用户放弃", Some("discarded")),
            (OpState::Failed, "NO [TRYCREATE] 文件夹不存在", Some("rejected")),
            (OpState::Unknown, "连接中断", Some("unconfirmed")),
            (OpState::Pending, "", None),
        ] {
            let summary = pending_op_summary_json(&op(state, detail), None);
            assert_eq!(summary.get("detail_code").and_then(Value::as_str), code, "{summary}");
            assert!(!summary["detail"].as_str().unwrap().contains("TRYCREATE"));
            assert!(summary.get("server_detail").is_none(), "{summary}");
        }
        assert!(pending_op_json(&op(OpState::Failed, "x")).get("detail_code").is_none());

        // ADR-0048 L6：收信循环写下的服务器命令失败给 `server_rejected` 与去掉前缀的原文；
        // `detail` 仍是老前端看到的固定句子。
        for (state, detail, code, server) in [
            (OpState::Failed, "APPEND 失败: No Response: [TRYCREATE] gone", "server_rejected", "No Response: [TRYCREATE] gone"),
            (OpState::Failed, "STORE 失败: Bad Response: bad flag", "server_rejected", "Bad Response: bad flag"),
            (OpState::Failed, "MOVE 失败: No Response: quota", "server_rejected", "No Response: quota"),
            (OpState::Failed, "COPY 失败: No Response: quota", "server_rejected", "No Response: quota"),
            (OpState::Failed, "SELECT INBOX 失败: No Response: missing", "server_rejected", "No Response: missing"),
            (OpState::Unknown, "COPY 已成功但标记删除失败: connection lost", "unconfirmed", "connection lost"),
        ] {
            let summary = pending_op_summary_json(&op(state, detail), None);
            assert_eq!(summary["detail_code"], code, "{summary}");
            assert_eq!(summary["server_detail"], server, "{summary}");
            assert!(!summary["detail"].as_str().unwrap().contains(server), "{summary}");
        }
        // 文件夹名不同的 SELECT 前缀不是这个 op 的服务器失败。
        let other = pending_op_summary_json(&op(OpState::Failed, "SELECT Other 失败: x"), None);
        assert_eq!(other["detail_code"], "rejected");
        assert_eq!(
            pending_op_summary_json(&op(OpState::Failed, "APPEND 失败: No"), None)["detail"],
            "服务器明确拒绝或重试次数已达上限，请核对账户与目标文件夹。"
        );
    }

    #[test]
    fn method_policy_table_pins_every_dispatched_method() {
        use MethodPolicy::{Capability, Open, UserOnly};
        let cases: &[(&str, MethodPolicy)] = &[
            ("authenticate", Open),
            ("whoami", Open),
            ("getAgentInfo", Open),
            ("getBootstrapSnapshot", Open),
            // ADR-0048 决策 2：读偏好任何主体可用；写偏好与 setSettings 同域，不新增授权词。
            ("getLocalePreference", Open),
            ("setLocalePreference", Capability("settings_write")),
            ("listAccounts", Capability("messages_read")),
            ("listFolders", Capability("messages_read")),
            // ADR-0030 决策 4：信箱写回有自己的词，既不是 messages_read 也不是 messages_send。
            ("markMessages", Capability("mailbox_write")),
            ("moveMessages", Capability("mailbox_write")),
            ("deleteMessages", Capability("mailbox_write")),
            ("listPendingOps", Capability("mailbox_write")),
            ("resolvePendingOp", Capability("mailbox_write")),
            ("unsubscribeMessage", Capability("mailbox_write")),
            // 纯读：拼草稿不落库、不投递（决策 8）。
            ("prepareReply", Capability("messages_read")),
            // ADR-0032 决策 4：附件字节属于同一封信的同一份内容；策略是应用级开关。
            ("readAttachment", Capability("messages_read")),
            ("getReadingPolicy", Capability("settings_read")),
            ("setReadingPolicy", Capability("settings_write")),
            // ADR-0052：收件箱自动整理、线程静音与安全回填五方法。
            ("getInboxRules", Capability("settings_read")),
            ("setInboxRules", Capability("settings_write")),
            ("previewInboxRuleBackfill", Capability("messages_read")),
            ("applyInboxRuleBackfill", Capability("mailbox_write")),
            ("setThreadMuted", Capability("mailbox_write")),
            ("getProxyConfig", Open),
            ("setProxyConfig", Capability("settings_write")),
            ("testProxy", Capability("settings_write")),
            // ADR-0034 决策 7：草稿自成一域，读写两个词。并进 messages_read 会让只申请
            // 「读邮件」的主体看到用户正在写什么；并进 messages_send 会让能发信的主体翻草稿箱。
            ("listDrafts", Capability("drafts_read")),
            ("getDraft", Capability("drafts_read")),
            ("createDraft", Capability("drafts_write")),
            ("updateDraft", Capability("drafts_write")),
            ("deleteDraft", Capability("drafts_write")),
            ("sendDraft", Capability("messages_send")),
            ("resolveDraftSend", Capability("messages_send")),
            ("beginAttachmentUpload", Capability("drafts_write")),
            ("writeAttachmentUpload", Capability("drafts_write")),
            ("finishAttachmentUpload", Capability("drafts_write")),
            ("cancelAttachmentUpload", Capability("drafts_write")),
            ("listMessageSummaries", Capability("messages_read")),
            ("listMessages", Capability("messages_read")),
            ("getMessage", Capability("messages_read")),
            // ADR-0029 决策 12：换检索维度不构成新的权限面。
            ("searchMessages", Capability("messages_read")),
            ("searchContacts", Capability("messages_read")),
            ("getThread", Capability("messages_read")),
            ("getSearchIndexStatus", Capability("messages_read")),
            ("send", Capability("messages_send")),
            ("getSettings", Capability("settings_read")),
            ("setSettings", Capability("settings_write")),
            ("getNotificationStatus", Capability("notifications_read")),
            ("listFrontends", Capability("frontend_open")),
            ("claimNextOpenIntent", Capability("frontend_open")),
            ("openFrontend", Capability("frontend_open")),
            // 不比 getAgentInfo + listAccounts 多暴露什么（决策 8）。
            ("status", Capability("messages_read")),
            // v0.6 P2-PR1：菜单栏伴侣摘要订阅与按需 OTP 提取。
            ("menuSubscribe", Capability("messages_read")),
            ("getMenuOtpCode", UserOnly),
            // 受管账户是 M3.7 之后发信的正路，选自己的账户不比「能发信」更大（决策 8）。
            ("sendFromAccount", Capability("messages_send")),
            // 只能触发系统提示，不能授予自己权限（决策 8）。
            ("requestNotificationAuthorization", Capability("settings_write")),
            // ADR-0030 决策 4/5：三个受托管理面，仅前端 manifest 可声明。
            ("listAccountProfiles", Capability("accounts_manage")),
            ("probeAccount", Capability("accounts_manage")),
            ("createAccount", Capability("accounts_manage")),
            ("updateAccount", Capability("accounts_manage")),
            ("setAccountEnabled", Capability("accounts_manage")),
            ("removeAccount", Capability("accounts_manage")),
            ("oauthStart", Capability("accounts_manage")),
            ("oauthStatus", Capability("accounts_manage")),
            ("oauthCancel", Capability("accounts_manage")),
            ("listAddresses", Capability("addresses_manage")),
            ("createAddress", Capability("addresses_manage")),
            ("updateAddress", Capability("addresses_manage")),
            ("removeAddress", Capability("addresses_manage")),
            ("listExternalPlugins", Capability("plugins_manage")),
            ("openExternalPluginUi", Capability("plugins_manage")),
            ("commitPluginInstall", Capability("plugins_manage")),
            ("removePlugin", Capability("plugins_manage")),
            ("rollbackPlugin", Capability("plugins_manage")),
            ("setPluginEnabled", Capability("plugins_manage")),
            ("refreshPlugins", Capability("plugins_manage")),
            // ADR-0021：仅 external manifest 可声明；frontend 侧既无路由也无授权词。
            ("providerRegister", Capability("transport_provider")),
            // ADR-0050：外部翻译 provider 总线五方法。
            ("translationProviderRegister", Capability("translation_provider")),
            ("listTranslationProviders", Capability("plugins_manage")),
            ("invokeTranslation", Capability("messages_read")),
            ("cancelTranslation", Capability("messages_read")),
            ("testTranslationProvider", Capability("settings_read")),
            // 提权防线（决策 6），另有 ADR-0039 原生维护例外与 Phase 1c 首帧降权入口。
            // 持证者不得铸证或再次降权，否则声明上限可以自己给自己改。
            ("bootstrapSession", UserOnly),
            ("revealPluginToken", UserOnly),
            ("repairBuiltinFrontend", UserOnly),
            ("resyncBuiltinFrontend", UserOnly),
            ("stopManagedAgent", UserOnly),
        ];
        for (method, expected) in cases {
            assert_eq!(&method_policy(method), expected, "policy of {method}");
        }
        // fail-closed 默认：未登记的未来方法对插件主体一律拒绝。
        assert_eq!(method_policy("someFutureMethod"), UserOnly);
    }

    #[test]
    fn denial_uses_dedicated_error_code_and_keeps_connection() {
        // -32016 与 -32014 语义分离：授权拒绝不断开连接。
        assert_ne!(METHOD_NOT_PERMITTED, AUTH_REJECTED);
        assert_eq!(METHOD_NOT_PERMITTED, -32016);
    }

    fn mount_account_manager(ctx: &Context) -> std::path::PathBuf {
        let dir = tempfile::tempdir().unwrap();
        let catalog_path = dir.path().join("accounts.toml");
        let accounts = Arc::new(crate::accounts::Accounts::with_entries(Vec::new()));
        let manager = crate::accounts::AccountManager::start(
            ctx,
            crate::accounts::ManagedAccountsOptions {
                catalog_path: catalog_path.clone(),
            },
            crate::account_catalog::LoadedCatalog::missing_empty(),
            accounts,
            Vec::new(),
        )
        .unwrap();
        // tempdir 在函数末尾释放；把目录留在原处由调用方管理。
        std::mem::forget(dir);
        ctx.provide::<crate::accounts::AccountManager>(manager);
        catalog_path
    }

    #[tokio::test(flavor = "current_thread")]
    async fn account_profile_methods_require_manager_and_validate_params() {
        let ctx = Context::new();
        let missing =
            dispatch(&ctx, &request("listAccountProfiles", json!({}), json!(1))).await;
        assert_eq!(missing.error.unwrap().code, SERVICE_UNAVAILABLE);

        mount_account_manager(&ctx);

        let empty = dispatch(&ctx, &request("listAccountProfiles", json!({}), json!(2)))
            .await
            .result
            .unwrap();
        assert_eq!(empty["profiles"], json!([]));

        let bad_params = dispatch(
            &ctx,
            &request("listAccountProfiles", json!({ "unknown": true }), json!(3)),
        )
        .await;
        assert_eq!(bad_params.error.unwrap().code, INVALID_PARAMS);

        let archived = dispatch(
            &ctx,
            &request("listAccountProfiles", json!({ "include_archived": true }), json!(4)),
        )
        .await
        .result
        .unwrap();
        assert_eq!(archived["profiles"], json!([]));
    }

    /// Deliverable 2: `getBootstrapSnapshot` and `listAccountProfiles` MUST use non-blocking
    /// cache-only `profiles_view()`, returning `"unknown"` immediately on cache miss even when
    /// `store.contains()` is stalled, then converging once the background refresh completes.
    #[tokio::test(flavor = "current_thread")]
    async fn bootstrap_snapshot_and_list_profiles_never_block_reactor_on_cold_contains() {
        use crate::credential::CredentialStore as _;
        use std::sync::Mutex as StdMutex;
        use std::time::{Duration, Instant};

        struct PausedContainsStore {
            inner: crate::credential::MemoryCredentialStore,
            entered: StdMutex<Option<std::sync::mpsc::SyncSender<()>>>,
            release: StdMutex<Option<std::sync::mpsc::Receiver<()>>>,
        }

        impl crate::credential::CredentialStore for PausedContainsStore {
            fn save(
                &self,
                key: &crate::account_catalog::CredentialKey,
                secret: &[u8],
            ) -> Result<(), crate::credential::CredentialError> {
                self.inner.save(key, secret)
            }
            fn load(
                &self,
                key: &crate::account_catalog::CredentialKey,
            ) -> Result<crate::credential::SecretBuffer, crate::credential::CredentialError>
            {
                self.inner.load(key)
            }
            fn delete(
                &self,
                key: &crate::account_catalog::CredentialKey,
            ) -> Result<bool, crate::credential::CredentialError> {
                self.inner.delete(key)
            }
            fn list_attrs(&self) -> Result<Vec<String>, crate::credential::CredentialError> {
                self.inner.list_attrs()
            }
            fn contains(
                &self,
                key: &crate::account_catalog::CredentialKey,
            ) -> Result<bool, crate::credential::CredentialError> {
                if let Some(tx) = self.entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release.lock().unwrap().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
                self.inner.contains(key)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let catalog_path = dir.path().join("accounts.toml");
        let id = crate::account_catalog::generate_account_id();
        let key = crate::account_catalog::CredentialKey::new(
            &id,
            crate::account_catalog::CredentialRole::Incoming,
            1,
        );
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let store = Arc::new(PausedContainsStore {
            inner: crate::credential::MemoryCredentialStore::new(),
            entered: StdMutex::new(Some(entered_tx)),
            release: StdMutex::new(Some(release_rx)),
        });
        store.inner.save(&key, b"secret-pw").unwrap();

        let mut catalog = crate::account_catalog::AccountCatalog::empty();
        catalog.profiles.push(crate::account_catalog::AccountProfile {
            id: id.clone(),
            revision: 1,
            display_name: "NonBlocking".into(),
            address: "nb@example.test".into(),
            enabled: false,
            archived_at: None,
            incoming_credential_revision: Some(1),
            outgoing_credential_revision: None,
            oauth: None,
            incoming: crate::account_catalog::IncomingSettings::Imap {
                server: "imap.example.test".into(),
                port: 993,
                security: crate::account_catalog::SecurityMode::Implicit,
                username: "nb@example.test".into(),
                mailbox: "INBOX".into(),
                idle: true,
                poll_secs: 60,
                auth: crate::account_catalog::AuthMethod::Password,
            },
            outgoing: None,
        });

        let ctx = Context::new();
        let accounts = Arc::new(crate::accounts::Accounts::empty());
        let manager = crate::accounts::AccountManager::start_with_store_and_oauth(
            &ctx,
            crate::accounts::ManagedAccountsOptions { catalog_path },
            catalog,
            accounts,
            Vec::new(),
            store,
            Arc::new(crate::oauth::OAuth2ProviderRegistry::builtin()),
        )
        .unwrap();
        manager.invalidate_credential_presence(&key);
        ctx.provide::<crate::accounts::AccountManager>(Arc::clone(&manager));

        // 1. `getBootstrapSnapshot` returns immediately with "unknown" (NEVER blocks on `contains()`).
        let t0 = Instant::now();
        let snap = dispatch(
            &ctx,
            &request("getBootstrapSnapshot", json!({ "includeProfiles": true }), json!(10)),
        )
        .await
        .result
        .unwrap();
        assert!(t0.elapsed() < Duration::from_millis(50));
        assert_eq!(snap["profiles"][0]["credentials"]["incoming"], "unknown");

        // Wait until background refresh enters `contains()`.
        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("background presence refresh entered contains()")
        })
        .await
        .unwrap();

        // 2. While `contains()` is stalled in background, `listAccountProfiles` ALSO returns immediately!
        let t1 = Instant::now();
        let list = dispatch(&ctx, &request("listAccountProfiles", json!({}), json!(11)))
            .await
            .result
            .unwrap();
        assert!(t1.elapsed() < Duration::from_millis(50));
        assert_eq!(list["profiles"][0]["credentials"]["incoming"], "unknown");

        // 3. Release background `contains()` -> cache converges cleanly to "saved".
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let list = dispatch(&ctx, &request("listAccountProfiles", json!({}), json!(12)))
                .await
                .result
                .unwrap();
            if list["profiles"][0]["credentials"]["incoming"] == "saved" {
                break;
            }
            assert!(Instant::now() < deadline, "did not converge to saved");
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        manager.shutdown_all().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn secret_account_mutations_are_gated_by_trusted_origin() {
        let ctx = Context::new();
        mount_account_manager(&ctx);
        let params = json!({
            "draft": {
                "display_name": "Main",
                "address": "user@example.test",
                "incoming": {
                    "kind": "imap",
                    "server": "127.0.0.1",
                    "port": 1,
                    "security": "implicit",
                    "username": "user@example.test",
                    "mailbox": "INBOX",
                    "idle": true,
                    "poll_secs": 60
                }
            },
            "credentials": { "incoming": "secret-password" }
        });

        for (origin, code) in [
            (RequestOrigin::Stdio, INVALID_REQUEST),
            (RequestOrigin::Http, INVALID_REQUEST),
            (RequestOrigin::NamedPipe, INVALID_REQUEST),
        ] {
            let response = dispatch_with_origin(
                &ctx,
                origin,
                &request("createAccount", params.clone(), json!(1)),
            )
            .await;
            let error = response.error.unwrap();
            assert_eq!(error.code, code, "{origin:?}");
            assert!(
                !error.message.contains("secret-password"),
                "错误信息不得回显秘密"
            );
        }

        // Unix socket 来源放行进入业务层（此处因探测失败返回 ACCOUNT_PROBE_FAILED，
        // 证明请求已穿过传输门禁）。
        let allowed = dispatch_with_origin(
            &ctx,
            RequestOrigin::UnixSocket,
            &request("createAccount", params, json!(2)),
        )
        .await;
        assert_eq!(allowed.error.unwrap().code, ACCOUNT_PROBE_FAILED);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn account_error_codes_are_stable() {
        let ctx = Context::new();
        mount_account_manager(&ctx);

        let enabled = dispatch(
            &ctx,
            &request(
                "setAccountEnabled",
                json!({ "id": "acct_aaaaaaaaaaaaaaaaaaaaaa", "expected_revision": 1, "enabled": false }),
                json!(1),
            ),
        )
        .await;
        assert_eq!(enabled.error.unwrap().code, ACCOUNT_NOT_FOUND);

        let remove = dispatch(
            &ctx,
            &request(
                "removeAccount",
                json!({ "id": "acct_aaaaaaaaaaaaaaaaaaaaaa", "expected_revision": 0 }),
                json!(2),
            ),
        )
        .await;
        assert_eq!(remove.error.unwrap().code, ACCOUNT_NOT_FOUND);

        let send = dispatch(
            &ctx,
            &request(
                "sendFromAccount",
                json!({ "account": "missing", "to": "b@test.local" }),
                json!(3),
            ),
        )
        .await;
        assert_eq!(send.error.unwrap().code, ACCOUNT_NOT_FOUND);
    }



    use crate::events::{MailMessage, NotifyRoute, NotifyRouteEvent};
    use crate::frontend::{
        FrontendBroker, FrontendConfig, OpenIntent, BUILTIN_RECOVERY_FRONTEND,
    };
    use crate::rules::{RulesConfig, RulesPlugin};
    use crate::store::{Store, StoreConfig};
    use crate::transport::{TransportConfig, TransportPlugin};

    fn request(method: &str, params: Value, id: Value) -> JsonRpcRequest {
        JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: method.into(),
            params,
            id,
        }
    }

    struct FailingWriter;

    impl AsyncWrite for FailingWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed")))
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn status_without_accounts_reports_empty() {
        let ctx = Context::new();
        ctx.provide::<Store>(Arc::new(Store::open("").unwrap()));
        let resp = dispatch(&ctx, &request("status", json!({}), json!(1))).await;
        assert_eq!(resp.id, json!(1));
        let r = resp.result.expect("成功");
        assert_eq!(r["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(r["message_count"], 0);
        assert_eq!(r["accounts"].as_array().unwrap().len(), 0);
        assert!(r["runtime"].is_object());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn status_include_runtime_false_skips_storage_metrics_and_default_preserves_runtime() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        let mut msg = MailMessage {
            account: "acc1".into(),
            folder: "INBOX".into(),
            uid: "1".into(),
            sender: "alice@example.test".into(),
            recipient: "me@example.test".into(),
            subject: "with attachment".into(),
            body: "hello".into(),
            received_at: 100,
            has_attachments: true,
            attachments: vec![crate::events::MailAttachment {
                part_index: 0,
                filename: "report.bin".into(),
                mime_type: "application/octet-stream".into(),
                content_id: String::new(),
                inline: false,
                size: 4096,
                stored: true,
                content: Some(vec![0xAB; 4096]),
            }],
            ..Default::default()
        };
        store.insert_message(&msg).unwrap();
        msg.uid = "2".into();
        msg.has_attachments = false;
        msg.attachments.clear();
        store.insert_message(&msg).unwrap();
        ctx.provide::<Store>(Arc::clone(&store));

        // 1. `include_runtime: false` 不调用 `storage_metrics()`（零 `SCAN attachments`），省略 `runtime`。
        let light_resp = dispatch(
            &ctx,
            &request("status", json!({ "include_runtime": false }), json!(10)),
        )
        .await;
        let light = light_resp.result.expect("include_runtime=false 应成功");
        assert_eq!(store.storage_metrics_call_count(), 0);
        assert_eq!(light["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(light["message_count"], 2);
        assert_eq!(light["accounts"].as_array().unwrap().len(), 0);
        assert!(light.get("runtime").is_none());
        let typed_light: maild_client::StatusResult =
            serde_json::from_value(light).expect("反序列化为 StatusResult");
        assert_eq!(typed_light.message_count, 2);
        assert_eq!(typed_light.runtime, None);

        // 2. 缺省 `{}`、`null`、`{"include_runtime": null}` 与 `{"include_runtime": true}` 保持完整 `runtime`。
        for (idx, params) in [
            json!({}),
            Value::Null,
            json!({ "include_runtime": null }),
            json!({ "include_runtime": true }),
        ]
        .into_iter()
        .enumerate()
        {
            let resp = dispatch(&ctx, &request("status", params, json!(20 + idx))).await;
            let full = resp.result.expect("默认/true status 应成功");
            assert_eq!(full["message_count"], 2);
            assert_eq!(full["runtime"]["stored_messages"], 2);
            assert_eq!(full["runtime"]["stored_attachment_bytes"], 4096);
            let typed_full: maild_client::StatusResult =
                serde_json::from_value(full).expect("反序列化完整 StatusResult");
            let runtime = typed_full.runtime.expect("runtime 必须存在");
            assert_eq!(runtime.stored_messages, Some(2));
            assert_eq!(runtime.stored_attachment_bytes, Some(4096));
        }
        assert_eq!(store.storage_metrics_call_count(), 4);

        // 3. 非法参数返回 INVALID_PARAMS。
        for bad in [
            json!({ "include_runtime": "false" }),
            json!({ "unknown_key": true }),
            json!([]),
        ] {
            let err = dispatch(&ctx, &request("status", bad, json!(99)))
                .await
                .error
                .expect("非法参数应报错");
            assert_eq!(err.code, INVALID_PARAMS);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn agent_info_reports_identity_and_protocol_generation() {
        let ctx = Context::new();
        let resp = dispatch(&ctx, &request("getAgentInfo", json!({}), json!(21))).await;
        let r = resp.result.expect("无服务依赖，任何装配下都应成功");
        assert_eq!(r["protocol_version"], maild_client::PROTOCOL_VERSION);
        assert_eq!(r["version"], env!("CARGO_PKG_VERSION"));
        assert!(r["pid"].as_u64().unwrap() > 0);
        assert!(r["started_at"].as_u64().unwrap() > 0);
        assert!(!r["executable_path"].as_str().unwrap().is_empty());
        // 开发构建未注入 MAILD_BUILD_REV 时省略该字段（ADR-0016）。
        assert!(r.get("build_rev").is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn agent_info_rejects_params_but_serves_every_origin() {
        let ctx = Context::new();
        let bad = dispatch(&ctx, &request("getAgentInfo", json!({"x": 1}), json!(22))).await;
        assert_eq!(bad.error.unwrap().code, INVALID_PARAMS);
        for origin in [RequestOrigin::Stdio, RequestOrigin::Http] {
            let resp =
                dispatch_with_origin(&ctx, origin, &request("getAgentInfo", json!({}), json!(23)))
                    .await;
            assert!(
                resp.error.is_none(),
                "{origin:?} 应可达: {:?}",
                resp.error
            );
            assert_eq!(
                resp.result.unwrap()["protocol_version"],
                maild_client::PROTOCOL_VERSION
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn notification_authorization_methods_are_explicit_and_strict() {
        let ctx = Context::new();
        let invalid = dispatch(
            &ctx,
            &request("getNotificationStatus", json!({ "extra": true }), json!(1)),
        )
        .await;
        assert_eq!(invalid.error.unwrap().code, INVALID_PARAMS);

        let unavailable =
            dispatch(&ctx, &request("getNotificationStatus", json!({}), json!(2))).await;
        assert_eq!(unavailable.error.unwrap().code, SERVICE_UNAVAILABLE);

        ctx.provide::<Notifier>(Arc::new(Notifier::new("dev-log").unwrap()));
        let status = dispatch(&ctx, &request("getNotificationStatus", json!({}), json!(3)))
            .await
            .result
            .unwrap();
        assert_eq!(status["provider"], "dev-log");
        assert_eq!(status["availability"], "available");
        assert_eq!(status["authorization"], "not_applicable");

        let requested = dispatch(
            &ctx,
            &request("requestNotificationAuthorization", json!({}), json!(4)),
        )
        .await
        .result
        .unwrap();
        assert_eq!(requested["authorization"], "not_applicable");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn frontend_intents_are_strict_bounded_and_one_shot() {
        let ctx = Context::new();
        let external_unavailable =
            dispatch(&ctx, &request("listExternalPlugins", json!({}), json!(1))).await;
        assert_eq!(
            external_unavailable.error.unwrap().code,
            SERVICE_UNAVAILABLE
        );
        ctx.provide::<crate::external::ExternalPluginManager>(Arc::new(
            crate::external::ExternalPluginManager::empty(),
        ));
        let external = dispatch(&ctx, &request("listExternalPlugins", json!({}), json!(1)))
            .await
            .result
            .unwrap();
        assert_eq!(external["plugins"], json!([]));
        let unavailable = dispatch(
            &ctx,
            &request(
                "claimNextOpenIntent",
                json!({ "frontend": "test.reader" }),
                json!(1),
            ),
        )
        .await;
        assert_eq!(unavailable.error.unwrap().code, SERVICE_UNAVAILABLE);

        // An installed independent reader: the bare daemon queues without platform activation.
        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("test.reader");
        std::fs::create_dir(&package).unwrap();
        std::fs::write(
            package.join("frontend.toml"),
            "schema_version = 1\nprotocol_version = 1\nid = \"test.reader\"\nname = \"Reader\"\nversion = \"1.0.0\"\nlifecycle = \"independent\"\ncapabilities = [\"inbox\", \"message\"]\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for (path, mode) in [(root.path(), 0o700), (package.as_path(), 0o700)] {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
            }
            std::fs::set_permissions(
                package.join("frontend.toml"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        let broker = Arc::new(
            FrontendBroker::with_install_root(
                &FrontendConfig {
                    default: "test.reader".into(),
                },
                Some(root.path()),
            )
            .unwrap(),
        );
        let intent = OpenIntent::Message {
            folder: None,
            account: "main".into(),
            uid: "42".into(),
        };
        ctx.provide::<FrontendBroker>(broker);

        let catalog = dispatch(&ctx, &request("listFrontends", json!({}), json!(2)))
            .await
            .result
            .unwrap();
        assert_eq!(catalog["default"], "test.reader");
        assert_eq!(catalog["frontends"][0]["id"], BUILTIN_RECOVERY_FRONTEND);
        assert_eq!(catalog["frontends"][1]["id"], "test.reader");

        let missing = dispatch(
            &ctx,
            &request(
                "openFrontend",
                json!({
                    "frontend": "org.example.missing",
                    "intent": { "route": "inbox" }
                }),
                json!(2),
            ),
        )
        .await;
        assert_eq!(missing.error.unwrap().code, INVALID_PARAMS);

        let rejected = dispatch(
            &ctx,
            &request(
                "openFrontend",
                json!({ "intent": { "route": "future_route" } }),
                json!(2),
            ),
        )
        .await;
        assert_eq!(rejected.error.unwrap().code, INVALID_PARAMS);

        // Explicit requests keep their one-shot intent; an independent frontend is not activated.
        // Default activation failures are separately covered as native recovery.
        let opened = dispatch(
            &ctx,
            &request(
                "openFrontend",
                json!({ "frontend": "test.reader", "intent": intent.clone() }),
                json!(3),
            ),
        )
        .await
        .result
        .unwrap();
        assert_eq!(opened["queued"], true);
        assert_eq!(opened["activation_requested"], false);

        let invalid = dispatch(
            &ctx,
            &request(
                "claimNextOpenIntent",
                json!({ "frontend": "../evil" }),
                json!(4),
            ),
        )
        .await;
        assert_eq!(invalid.error.unwrap().code, INVALID_PARAMS);

        let claimed = dispatch(
            &ctx,
            &request(
                "claimNextOpenIntent",
                json!({ "frontend": "test.reader" }),
                json!(5),
            ),
        )
        .await
        .result
        .unwrap();
        assert_eq!(claimed["intent"], serde_json::to_value(intent).unwrap());

        let empty = dispatch(
            &ctx,
            &request(
                "claimNextOpenIntent",
                json!({ "frontend": "test.reader" }),
                json!(6),
            ),
        )
        .await
        .result
        .unwrap();
        assert!(empty["intent"].is_null());
    }

    fn mount_rules(ctx: &Context) {
        let config = RulesConfig::default();
        ctx.provide::<RulesConfig>(Arc::new(config.clone()));
        ctx.plugin(Arc::new(RulesPlugin::new(&config)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn settings_patch_roundtrips_and_preserves_fields() {
        let ctx = Context::new();
        mount_rules(&ctx);

        let response = dispatch(
            &ctx,
            &request(
                "setSettings",
                json!({
                    "rules": {
                        "show_sensitive": false,
                        "silent_keywords": ["private"]
                    }
                }),
                json!(1),
            ),
        )
        .await;
        let result = response.result.expect("设置成功");
        assert_eq!(result["rules"]["show_sensitive"], false);
        assert_eq!(result["rules"]["timezone_offset_minutes"], 0);
        assert_eq!(result["persisted"], false);

        let response = dispatch(&ctx, &request("getSettings", json!({}), json!(2))).await;
        let result = response.result.expect("读取成功");
        assert_eq!(result["rules"]["show_sensitive"], false);
        assert_eq!(result["rules"]["silent_keywords"], json!(["private"]));
        assert_eq!(result["rules"]["quiet_hours"], json!([]));

        let route = ctx
            .bail::<NotifyRouteEvent>(NotifyRoute {
                channel: "system".into(),
                sensitive: true,
                subject: "runtime settings".into(),
                from: "sender@example.test".into(),
                ..Default::default()
            })
            .expect("runtime rule should decide");
        assert_eq!(route.channel, "silent", "patch immediately affects routing");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn set_settings_emits_rules_settings_changed_only_on_sensitive_or_muted_changes() {
        let ctx = Context::new();
        mount_rules(&ctx);

        let rules_events = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rules_events_clone = Arc::clone(&rules_events);
        let _rules_listener = ctx.on_emit::<RulesSettingsChanged>(move |()| {
            rules_events_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });

        let mailbox_events = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mailbox_events_clone = Arc::clone(&mailbox_events);
        let _mailbox_listener = ctx.on_emit::<MailboxChanged>(move |_| {
            mailbox_events_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });

        // 1. Unrelated fields must not emit either event.
        let response = dispatch(
            &ctx,
            &request(
                "setSettings",
                json!({
                    "rules": {
                        "silent_keywords": ["promo"],
                        "notify_new_mail": false
                    }
                }),
                json!(1),
            ),
        )
        .await;
        assert!(response.result.is_some());
        assert_eq!(rules_events.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(mailbox_events.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 2. Patching show_sensitive to its already-effective default (true) is a no-op.
        let response = dispatch(
            &ctx,
            &request(
                "setSettings",
                json!({ "rules": { "show_sensitive": true } }),
                json!(2),
            ),
        )
        .await;
        assert!(response.result.is_some());
        assert_eq!(rules_events.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(mailbox_events.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 3. Changing show_sensitive emits RulesSettingsChanged, never MailboxChanged.
        let response = dispatch(
            &ctx,
            &request(
                "setSettings",
                json!({ "rules": { "show_sensitive": false } }),
                json!(3),
            ),
        )
        .await;
        assert!(response.result.is_some());
        assert_eq!(rules_events.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(mailbox_events.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 4. Re-applying identical show_sensitive emits nothing.
        let response = dispatch(
            &ctx,
            &request(
                "setSettings",
                json!({ "rules": { "show_sensitive": false } }),
                json!(4),
            ),
        )
        .await;
        assert!(response.result.is_some());
        assert_eq!(rules_events.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(mailbox_events.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 5. Changing muted_accounts emits RulesSettingsChanged, never MailboxChanged.
        let response = dispatch(
            &ctx,
            &request(
                "setSettings",
                json!({ "rules": { "muted_accounts": ["acc1"] } }),
                json!(5),
            ),
        )
        .await;
        assert!(response.result.is_some());
        assert_eq!(rules_events.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(mailbox_events.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 6. Re-applying identical muted_accounts emits nothing.
        let response = dispatch(
            &ctx,
            &request(
                "setSettings",
                json!({ "rules": { "muted_accounts": ["acc1"] } }),
                json!(6),
            ),
        )
        .await;
        assert!(response.result.is_some());
        assert_eq!(rules_events.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(mailbox_events.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 7. Clearing muted_accounts emits RulesSettingsChanged again.
        let response = dispatch(
            &ctx,
            &request(
                "setSettings",
                json!({ "rules": { "muted_accounts": [] } }),
                json!(7),
            ),
        )
        .await;
        assert!(response.result.is_some());
        assert_eq!(rules_events.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(mailbox_events.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 8. Invalid patch must not emit anything.
        let response = dispatch(
            &ctx,
            &request(
                "setSettings",
                json!({ "rules": { "muted_accounts": [""] } }),
                json!(8),
            ),
        )
        .await;
        assert!(response.error.is_some());
        assert_eq!(rules_events.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(mailbox_events.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn settings_reject_unknown_and_invalid_rules() {
        let ctx = Context::new();
        mount_rules(&ctx);

        let response = dispatch(
            &ctx,
            &request(
                "setSettings",
                json!({ "rules": { "unknown": true } }),
                json!(1),
            ),
        )
        .await;
        assert_eq!(response.error.unwrap().code, INVALID_PARAMS);

        let response = dispatch(
            &ctx,
            &request(
                "setSettings",
                json!({
                    "rules": {
                        "quiet_hours": [{ "start": "25:00", "end": "07:00" }]
                    }
                }),
                json!(2),
            ),
        )
        .await;
        assert_eq!(response.error.unwrap().code, INVALID_PARAMS);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn settings_without_rules_are_unavailable() {
        let ctx = Context::new();
        let get = dispatch(&ctx, &request("getSettings", json!({}), json!(1))).await;
        assert_eq!(get.error.unwrap().code, SERVICE_UNAVAILABLE);
        let set = dispatch(
            &ctx,
            &request(
                "setSettings",
                json!({ "rules": { "show_sensitive": false } }),
                json!(2),
            ),
        )
        .await;
        assert_eq!(set.error.unwrap().code, SERVICE_UNAVAILABLE);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn list_messages_paginates_recent_first() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        for i in 1..=3u64 {
            store
                .insert_message(&MailMessage {
                    account: "a".into(),
                    uid: i.to_string(),
                    sender: "s".into(),
                    recipient: String::new(),
                    subject: format!("sub{i}"),
                    body: format!("b{i}"),
                    received_at: i,
                    ..Default::default()
                })
                .unwrap();
        }
        ctx.provide::<Store>(store);
        let resp = dispatch(
            &ctx,
            &request("listMessages", json!({ "limit": 2 }), json!(1)),
        )
        .await;
        let r = resp.result.expect("成功");
        assert_eq!(r["total"], 3);
        let msgs = r["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        // 最近在前：uid 3、2
        assert_eq!(msgs[0]["uid"], "3");
        assert_eq!(msgs[1]["uid"], "2");

        for params in [
            json!({ "limit": "2" }),
            json!({ "limit": 0 }),
            json!({ "limit": 501 }),
            json!({ "offset": -1 }),
            json!({ "offset": 1.5 }),
            json!({ "offset": (i64::MAX as u64) + 1 }),
            json!({ "unexpected": true }),
            json!([]),
        ] {
            let response = dispatch(&ctx, &request("listMessages", params, json!(2))).await;
            assert_eq!(response.error.unwrap().code, INVALID_PARAMS);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn search_messages_matches_chinese_and_applies_structured_filters() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        for (uid, subject, sender, attachments) in [
            ("1", "发票已开具", "zhang@example.test", true),
            ("2", "会议纪要", "li@example.test", false),
        ] {
            store
                .insert_message(&MailMessage {
                    account: "a".into(),
                    uid: uid.into(),
                    sender: sender.into(),
                    subject: subject.into(),
                    body: "正文".into(),
                    received_at: 100,
                    has_attachments: attachments,
                    ..Default::default()
                })
                .unwrap();
        }
        ctx.provide::<Store>(store);

        let result = dispatch(
            &ctx,
            &request("searchMessages", json!({ "query": "发票" }), json!(1)),
        )
        .await
        .result
        .expect("检索成功");
        assert_eq!(result["total"], 1);
        assert_eq!(result["scope"], "local");
        assert_eq!(result["messages"][0]["uid"], "1");

        let filtered = dispatch(
            &ctx,
            &request(
                "searchMessages",
                json!({ "from": "li@", "hasAttachments": false }),
                json!(2),
            ),
        )
        .await
        .result
        .expect("纯过滤也成立");
        assert_eq!(filtered["messages"][0]["uid"], "2");

        for params in [
            json!({ "limit": 0 }),
            json!({ "limit": 201 }),
            json!({ "offset": -1 }),
            json!({ "scope": "remote" }),
            json!({ "since": -1 }),
            json!({ "since": (i64::MAX as u64) + 1 }),
            json!({ "until": (i64::MAX as u64) + 1 }),
            json!({ "since": 200, "until": 100 }),
            json!({ "hasAttachments": "yes" }),
            json!({ "seen": "yes" }),
            json!({ "seen": 1 }),
            json!({ "flagged": "true" }),
            json!({ "flagged": 1 }),
            json!({ "from": "" }),
            json!({ "to": "" }),
            json!({ "subject": "" }),
            json!({ "to": 123 }),
            json!({ "subject": false }),
            json!({ "from": "a".repeat(crate::search::MAX_QUERY_BYTES + 1) }),
            json!({ "to": "a".repeat(crate::search::MAX_QUERY_BYTES + 1) }),
            json!({ "subject": "a".repeat(crate::search::MAX_QUERY_BYTES + 1) }),
            json!({ "unexpected": true }),
            json!([]),
            // 服务器检索必须落到一个具体信箱，且要有查询词。
            json!({ "scope": "server" }),
            json!({ "scope": "server", "account": "a" }),
            json!({ "scope": "server", "account": "a", "folder": "INBOX" }),
            // P0：scope=server 不接受新增结构化筛选（to / subject / seen / flagged）。
            json!({ "scope": "server", "account": "a", "folder": "INBOX", "query": "发票", "to": "bob@example.test" }),
            json!({ "scope": "server", "account": "a", "folder": "INBOX", "query": "发票", "subject": "合同" }),
            json!({ "scope": "server", "account": "a", "folder": "INBOX", "query": "发票", "seen": false }),
            json!({ "scope": "server", "account": "a", "folder": "INBOX", "query": "发票", "seen": true }),
            json!({ "scope": "server", "account": "a", "folder": "INBOX", "query": "发票", "flagged": true }),
            json!({ "scope": "server", "account": "a", "folder": "INBOX", "query": "发票", "flagged": false }),
        ] {
            let response = dispatch(&ctx, &request("searchMessages", params.clone(), json!(3))).await;
            assert_eq!(
                response.error.as_ref().map(|e| e.code),
                Some(INVALID_PARAMS),
                "应被 INVALID_PARAMS 拒绝: {params}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn search_messages_supports_to_subject_seen_flagged_and_whitespace_normalization() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        store
            .insert_message(&MailMessage {
                account: "a".into(),
                uid: "1".into(),
                sender: "zhang@example.test".into(),
                recipient: "alice@example.test".into(),
                cc: String::new(),
                subject: "项目周报_50%".into(),
                body: "正文".into(),
                received_at: 100,
                date_at: Some(100),
                seen: false,
                flagged: true,
                ..Default::default()
            })
            .unwrap();
        store
            .insert_message(&MailMessage {
                account: "a".into(),
                uid: "2".into(),
                sender: "li@example.test".into(),
                recipient: "other@example.test".into(),
                cc: "cc-only@example.test".into(),
                subject: "季度预算".into(),
                body: "正文".into(),
                received_at: 200,
                date_at: Some(200),
                seen: true,
                flagged: false,
                ..Default::default()
            })
            .unwrap();
        ctx.provide::<Store>(store);

        // `to` 仅命中 Cc + 前后空白规范化。
        let cc_hit = dispatch(
            &ctx,
            &request("searchMessages", json!({ "to": "  CC-ONLY@example.test  " }), json!(1)),
        )
        .await
        .result
        .expect("Cc 命中");
        assert_eq!(cc_hit["total"], 1);
        assert_eq!(cc_hit["messages"][0]["uid"], "2");

        // `subject` + `seen: false` + `flagged: true` 组合。
        let combined = dispatch(
            &ctx,
            &request(
                "searchMessages",
                json!({
                    "subject": "周报_50%",
                    "seen": false,
                    "flagged": true,
                    "since": 100,
                    "until": 100
                }),
                json!(2),
            ),
        )
        .await
        .result
        .expect("多条件命中");
        assert_eq!(combined["total"], 1);
        assert_eq!(combined["messages"][0]["uid"], "1");

        // 纯空白字符串规范化为省略（不报错、不误过滤）。
        let blank_normalized = dispatch(
            &ctx,
            &request(
                "searchMessages",
                json!({ "from": "   ", "to": " \t ", "subject": "   " }),
                json!(3),
            ),
        )
        .await
        .result
        .expect("纯空白规范化");
        assert_eq!(blank_normalized["total"], 2);

        // scope=server 带新字段时明确返回不支持筛选的错误（早于账户查找）。
        let server_rejected = dispatch(
            &ctx,
            &request(
                "searchMessages",
                json!({
                    "scope": "server",
                    "account": "a",
                    "folder": "INBOX",
                    "query": "正文",
                    "seen": false
                }),
                json!(4),
            ),
        )
        .await
        .error
        .expect("server scope 必须拒新筛选");
        assert_eq!(server_rejected.code, INVALID_PARAMS);
        assert!(
            server_rejected.message.contains("scope=server"),
            "{}",
            server_rejected.message
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn get_thread_returns_the_whole_conversation_and_index_status_is_readable() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        for (uid, message_id, in_reply_to) in [("1", "a@x", ""), ("2", "b@x", "a@x")] {
            store
                .insert_message(&MailMessage {
                    account: "a".into(),
                    uid: uid.into(),
                    sender: "s".into(),
                    subject: "会议安排".into(),
                    body: "正文".into(),
                    received_at: 100,
                    message_id: message_id.into(),
                    in_reply_to: in_reply_to.into(),
                    references: in_reply_to.into(),
                    ..Default::default()
                })
                .unwrap();
        }
        ctx.provide::<Store>(store);

        let thread = dispatch(
            &ctx,
            &request("getThread", json!({ "account": "a", "uid": "2" }), json!(1)),
        )
        .await
        .result
        .expect("取线程成功");
        assert!(thread["threadId"].as_i64().unwrap() > 0);
        let members = thread["messages"].as_array().unwrap();
        assert_eq!(members.len(), 2);
        // 线程按时间正序——它是要从头读到尾的。
        assert_eq!(members[0]["uid"], "1");
        assert_eq!(members[1]["uid"], "2");

        let status = dispatch(&ctx, &request("getSearchIndexStatus", json!({}), json!(2)))
            .await
            .result
            .expect("读取进度成功");
        assert_eq!(status["pending"], 0);
        assert_eq!(status["done"], true);

        for params in [
            json!({ "account": "a" }),
            json!({ "uid": "1" }),
            json!({ "account": "a", "uid": "1", "unexpected": true }),
            json!({ "account": "a", "threadId": 0 }),
        ] {
            let response = dispatch(&ctx, &request("getThread", params, json!(3))).await;
            assert_eq!(response.error.unwrap().code, INVALID_PARAMS);
        }
        let response = dispatch(
            &ctx,
            &request("getSearchIndexStatus", json!({ "any": 1 }), json!(4)),
        )
        .await;
        assert_eq!(response.error.unwrap().code, INVALID_PARAMS);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn list_message_summaries_filters_account_without_body() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        for (account, uid, received_at) in [("a", "1", 1), ("b", "2", 2), ("a", "3", 3)] {
            store
                .insert_message(&MailMessage {
                    account: account.into(),
                    uid: uid.into(),
                    sender: format!("{account}@example.test"),
                    recipient: String::new(),
                    subject: format!("subject {uid}"),
                    body: if uid == "3" {
                        "x".repeat(900 * 1024)
                    } else {
                        "正文不应进入摘要响应".into()
                    },
                    received_at,
                    ..Default::default()
                })
                .unwrap();
        }
        ctx.provide::<Store>(store);

        let response = dispatch(
            &ctx,
            &request(
                "listMessageSummaries",
                json!({ "account": "a", "limit": 1, "offset": 0 }),
                json!(1),
            ),
        )
        .await;
        let result = response.result.expect("成功");
        assert_eq!(result["total"], 2);
        assert_eq!(result["messages"][0]["uid"], "3");
        assert!(result["messages"][0].get("body").is_none());

        for params in [
            json!({ "account": "" }),
            json!({ "account": 1 }),
            json!({ "other": true }),
        ] {
            let response = dispatch(&ctx, &request("listMessageSummaries", params, json!(2))).await;
            assert_eq!(response.error.unwrap().code, INVALID_PARAMS);
        }
    }

    /// ADR-0026：文件夹清单、计数、缺席标记与 `folder` 过滤走同一条协议路径。
    #[tokio::test(flavor = "current_thread")]
    async fn list_folders_reports_roles_counts_and_presence() {
        use crate::folders::FolderRole;

        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        store
            .upsert_folder("a", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        store
            .upsert_folder("a", "&XfJT0ZAB-", "已发送", Some(FolderRole::Sent))
            .unwrap();
        for (uid, folder, seen) in [("1", "INBOX", false), ("2", "&XfJT0ZAB-", true)] {
            store
                .insert_message(&MailMessage {
                    account: "a".into(),
                    uid: uid.into(),
                    sender: "s@t".into(),
                    subject: format!("subject {uid}"),
                    body: "body".into(),
                    received_at: 1,
                    folder: folder.into(),
                    seen,
                    ..Default::default()
                })
                .unwrap();
        }
        store.mark_absent_folders("a", &["INBOX".into()]).unwrap();
        ctx.provide::<Store>(store);

        let response = dispatch(&ctx, &request("listFolders", json!({}), json!(1))).await;
        let folders = response.result.expect("成功")["folders"].clone();
        assert_eq!(folders.as_array().unwrap().len(), 2);
        let sent = folders
            .as_array()
            .unwrap()
            .iter()
            .find(|folder| folder["role"] == "sent")
            .expect("已发送");
        assert_eq!(sent["name"], "&XfJT0ZAB-");
        assert_eq!(sent["display_name"], "已发送");
        assert_eq!(sent["total"], 1);
        assert_eq!(sent["unseen"], 0);
        assert_eq!(sent["present"], false, "不在最近一次 LIST 里");

        // `folder` 过滤走线上原名；省略时与旧行为一致。
        let filtered = dispatch(
            &ctx,
            &request(
                "listMessageSummaries",
                json!({ "account": "a", "folder": "&XfJT0ZAB-" }),
                json!(2),
            ),
        )
        .await
        .result
        .expect("成功");
        assert_eq!(filtered["total"], 1);
        assert_eq!(filtered["messages"][0]["folder_role"], "sent");
        let unfiltered = dispatch(
            &ctx,
            &request("listMessageSummaries", json!({ "account": "a" }), json!(3)),
        )
        .await
        .result
        .expect("成功");
        assert_eq!(unfiltered["total"], 2);

        for params in [json!({ "account": 1 }), json!({ "other": true })] {
            let response = dispatch(&ctx, &request("listFolders", params, json!(4))).await;
            assert_eq!(response.error.unwrap().code, INVALID_PARAMS);
        }
    }

    /// ADR-0027：写入的本地效果、删除的废纸篓策略、队列观测与裁决走同一条协议路径。
    #[tokio::test(flavor = "current_thread")]
    async fn write_path_applies_locally_queues_and_exposes_decisions() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        store
            .upsert_folder("a", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        for uid in ["1", "2"] {
            store
                .insert_message(&MailMessage {
                    account: "a".into(),
                    uid: uid.into(),
                    sender: "s@t".into(),
                    subject: format!("subject {uid}"),
                    body: "body".into(),
                    received_at: 1,
                    folder: "INBOX".into(),
                    ..Default::default()
                })
                .unwrap();
        }
        ctx.provide::<Store>(Arc::clone(&store));

        let marked = dispatch(
            &ctx,
            &request(
                "markMessages",
                json!({
                    "account": "a",
                    "folder": "INBOX",
                    "uids": ["1"],
                    "flag": "seen",
                    "value": true,
                }),
                json!(1),
            ),
        )
        .await
        .result
        .expect("成功");
        assert_eq!(marked["queued"], 1);
        // 本地立刻生效——不等网络。
        let listed = dispatch(
            &ctx,
            &request("listMessageSummaries", json!({ "account": "a" }), json!(2)),
        )
        .await
        .result
        .expect("成功");
        let one = listed["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["uid"] == "1")
            .unwrap();
        assert_eq!(one["seen"], true);

        // 没有废纸篓：删除落 \Deleted，而不是凭空造一个文件夹。
        let deleted = dispatch(
            &ctx,
            &request(
                "deleteMessages",
                json!({ "account": "a", "folder": "INBOX", "uids": ["2"] }),
                json!(3),
            ),
        )
        .await
        .result
        .expect("成功");
        assert_eq!(deleted["mode"], "flag");

        // 有废纸篓：移进去。
        store
            .upsert_folder("a", "Trash", "Trash", Some(FolderRole::Trash))
            .unwrap();
        let deleted = dispatch(
            &ctx,
            &request(
                "deleteMessages",
                json!({ "account": "a", "folder": "INBOX", "uids": ["1"] }),
                json!(4),
            ),
        )
        .await
        .result
        .expect("成功");
        assert_eq!(deleted["mode"], "move");
        assert_eq!(deleted["queued"], 1);

        let ops = dispatch(&ctx, &request("listPendingOps", json!({}), json!(5)))
            .await
            .result
            .expect("成功");
        let ops = ops["ops"].as_array().unwrap().clone();
        assert_eq!(ops.len(), 3, "两个 flag + 一个 move");

        // 未落定的 op 不接受裁决；不存在的 id 报 -32002。
        let move_op = ops.iter().find(|op| op["kind"] == "move").unwrap();
        let resolved = dispatch(
            &ctx,
            &request(
                "resolvePendingOp",
                json!({ "id": move_op["id"], "resolution": "discard" }),
                json!(6),
            ),
        )
        .await
        .result
        .expect("成功");
        assert_eq!(resolved["op"]["state"], "pending");
        let missing = dispatch(
            &ctx,
            &request(
                "resolvePendingOp",
                json!({ "id": 9_999, "resolution": "retry" }),
                json!(7),
            ),
        )
        .await;
        assert_eq!(missing.error.unwrap().code, MESSAGE_NOT_FOUND);

        for (method, params) in [
            ("markMessages", json!({ "account": "a", "folder": "INBOX", "uids": [] })),
            ("markMessages", json!({ "account": "a", "folder": "INBOX", "uids": ["1"] })),
            ("moveMessages", json!({ "account": "a", "folder": "INBOX", "uids": ["1"], "target": "INBOX" })),
            ("deleteMessages", json!({ "account": "a", "folder": "", "uids": ["1"] })),
            ("listPendingOps", json!({ "other": true })),
            ("resolvePendingOp", json!({ "id": 1, "resolution": "maybe" })),
        ] {
            let response = dispatch(&ctx, &request(method, params, json!(8))).await;
            assert_eq!(
                response.error.expect(method).code,
                INVALID_PARAMS,
                "{method} 应拒绝非法参数"
            );
        }
    }

    /// ADR-0028：草稿在内核成型——头继承、主题归一、排除自己、转发带原附件。
    #[tokio::test(flavor = "current_thread")]
    async fn prepare_reply_shapes_the_draft_in_the_kernel() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        store
            .upsert_folder("a", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        store
            .insert_message(&MailMessage {
                account: "a".into(),
                uid: "7".into(),
                sender: "Alice <alice@example.test>".into(),
                recipient: "me@example.test, team@example.test".into(),
                cc: "carol@example.test".into(),
                subject: "Re: RE: 周会纪要".into(),
                body: "第一行\n第二行".into(),
                received_at: 1_646_128_800,
                date_at: Some(1_646_128_800),
                message_id: "parent@example.test".into(),
                references: "<root@example.test>".into(),
                folder: "INBOX".into(),
                attachments: vec![crate::events::MailAttachment {
                    part_index: 2,
                    filename: "报告.pdf".into(),
                    size: 3,
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        ctx.provide::<Store>(store);

        let reply = dispatch(
            &ctx,
            &request(
                "prepareReply",
                json!({ "account": "a", "folder": "INBOX", "uid": "7", "mode": "reply" }),
                json!(1),
            ),
        )
        .await
        .result
        .expect("成功")["draft"]
            .clone();
        assert_eq!(reply["to"], json!(["alice@example.test"]));
        assert_eq!(reply["cc"], json!([]));
        assert_eq!(reply["subject"], "Re: 周会纪要", "前缀不累积");
        assert_eq!(reply["in_reply_to"], "parent@example.test");
        assert_eq!(
            reply["references"],
            "<root@example.test> <parent@example.test>"
        );
        assert!(reply["body"].as_str().unwrap().contains("> 第一行"));

        let reply_all = dispatch(
            &ctx,
            &request(
                "prepareReply",
                json!({ "account": "a", "uid": "7", "mode": "reply_all" }),
                json!(2),
            ),
        )
        .await
        .result
        .expect("成功")["draft"]
            .clone();
        // 没有账户管理器时拿不到别名集合，但去重与「不重复抄送 To」仍然成立。
        let cc = reply_all["cc"].as_array().unwrap();
        assert!(cc.iter().any(|value| value == "team@example.test"));
        assert!(cc.iter().any(|value| value == "carol@example.test"));
        assert!(
            !cc.iter().any(|value| value == "alice@example.test"),
            "已经在 To 里的人不重复抄送"
        );

        let forward = dispatch(
            &ctx,
            &request(
                "prepareReply",
                json!({ "account": "a", "uid": "7", "mode": "forward" }),
                json!(3),
            ),
        )
        .await
        .result
        .expect("成功")["draft"]
            .clone();
        assert_eq!(forward["subject"], "Fwd: 周会纪要");
        assert_eq!(forward["to"], json!([]));
        assert_eq!(forward["in_reply_to"], "", "转发开启新会话");
        assert_eq!(forward["attachments"][0]["part_index"], 2);
        assert!(forward["body"].as_str().unwrap().contains("转发的邮件"));

        for params in [
            json!({ "account": "a", "uid": "7", "mode": "nope" }),
            json!({ "account": "a", "uid": "7" }),
            json!({ "account": "a", "uid": "7", "mode": "reply", "other": 1 }),
        ] {
            let response = dispatch(&ctx, &request("prepareReply", params, json!(4))).await;
            assert_eq!(response.error.unwrap().code, INVALID_PARAMS);
        }
        let missing = dispatch(
            &ctx,
            &request(
                "prepareReply",
                json!({ "account": "a", "uid": "404", "mode": "reply" }),
                json!(5),
            ),
        )
        .await;
        assert_eq!(missing.error.unwrap().code, MESSAGE_NOT_FOUND);
    }

    /// ADR-0048 决策 7：引用块语言 = `locale` 协商，缺省用 `effective` 协商；主题前缀与语言无关。
    #[tokio::test(flavor = "current_thread")]
    async fn prepare_reply_quote_language_follows_locale_then_effective() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        store
            .upsert_folder("a", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        store
            .insert_message(&MailMessage {
                account: "a".into(),
                uid: "7".into(),
                sender: "Alice <alice@example.test>".into(),
                recipient: "me@example.test".into(),
                subject: "答复: Weekly".into(),
                body: "line".into(),
                // < 1971：引用日期回退 RFC 5322，与时区、语言无关，断言才能逐字节。
                received_at: 1234,
                date_at: Some(1234),
                folder: "INBOX".into(),
                ..Default::default()
            })
            .unwrap();
        ctx.provide::<Store>(store);
        let draft = |params: Value| {
            let ctx = ctx.clone();
            async move {
                dispatch(&ctx, &request("prepareReply", params, json!(1)))
                    .await
                    .result
                    .expect("成功")["draft"]
                    .clone()
            }
        };
        let date = crate::compose::rfc5322_date(1234);

        // 没有偏好服务：回落 zh-Hans，与今天逐字节一致。
        let reply = draft(json!({ "account": "a", "uid": "7", "mode": "reply" })).await;
        assert_eq!(
            reply["body"],
            format!("\n\n在 {date}，Alice <alice@example.test> 写道：\n> line")
        );

        // 显式 `locale`：英文引用行；主题前缀仍是 `Re:`，中文前缀照样被剥掉。
        let reply = draft(json!({ "account": "a", "uid": "7", "mode": "reply", "locale": "EN-gb" })).await;
        assert_eq!(reply["subject"], "Re: Weekly");
        assert_eq!(
            reply["body"],
            format!("\n\nOn {date}, Alice <alice@example.test> wrote:\n> line")
        );
        let forward =
            draft(json!({ "account": "a", "uid": "7", "mode": "forward", "locale": "en" })).await;
        assert_eq!(forward["subject"], "Fwd: Weekly");
        assert_eq!(
            forward["body"],
            format!(
                "\n\n---------- Forwarded message ----------\n\
                 From: Alice <alice@example.test>\nDate: {date}\nSubject: 答复: Weekly\n\
                 To: me@example.test\n\nline"
            )
        );

        // 偏好的 `effective` 为英文首选：不带 `locale` 也是英文；`locale` 优先于 `effective`；
        // `null` 等于缺省；内核不支持的语言（含繁体）协商回落中文。
        ctx.provide::<LocalePreference>(Arc::new(LocalePreference::open_with_system(
            dir.path().join(crate::locale_preference::PREFERENCE_FILE),
            || vec!["en-US".into(), "zh-Hans-CN".into()],
        )));
        for (locale, english) in [
            (None, true),
            (Some(Value::Null), true),
            (Some(json!("zh-CN")), false),
            (Some(json!("zh-Hant-TW")), false),
            (Some(json!("ja")), false),
        ] {
            let mut params = json!({ "account": "a", "uid": "7", "mode": "reply" });
            if let Some(locale) = locale.clone() {
                params["locale"] = locale;
            }
            let body = draft(params).await["body"].as_str().unwrap().to_owned();
            assert_eq!(body.contains(" wrote:"), english, "{locale:?}: {body}");
            assert_eq!(body.contains("写道："), !english, "{locale:?}: {body}");
        }

        for locale in [json!(""), json!("not a tag"), json!("x".repeat(36)), json!(5), json!(["en"])] {
            let response = dispatch(
                &ctx,
                &request(
                    "prepareReply",
                    json!({ "account": "a", "uid": "7", "mode": "reply", "locale": locale }),
                    json!(2),
                ),
            )
            .await;
            assert_eq!(response.error.unwrap().code, INVALID_PARAMS, "{locale}");
        }
        assert!(
            !dir.path().join(crate::locale_preference::PREFERENCE_FILE).exists(),
            "prepareReply 只读偏好"
        );
    }

    /// ADR-0034：草稿的参数面也要「拼错就报错」。自动保存每隔几秒发一次，
    /// 一个被静默忽略的字段名意味着用户看着「已保存」而内容其实没存。
    #[tokio::test(flavor = "current_thread")]
    async fn draft_params_reject_unknown_fields_and_shape_errors() {
        let ctx = Context::new();
        ctx.provide::<Store>(Arc::new(Store::open("").unwrap()));

        let id = dispatch(
            &ctx,
            &request("createDraft", json!({ "account": "a", "body": "在写" }), json!(1)),
        )
        .await
        .result
        .expect("新建成功")["draft"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        for (params, what) in [
            (json!({ "account": "a", "bdoy": "拼错的字段名" }), "createDraft 未知字段"),
            (json!({ "body": "没有账户" }), "createDraft 缺 account"),
            (json!({ "account": "", "body": "空账户" }), "createDraft 空 account"),
        ] {
            let response = dispatch(&ctx, &request("createDraft", params, json!(2))).await;
            assert_eq!(response.error.expect(what).code, INVALID_PARAMS, "{what}");
        }
        for (params, what) in [
            (
                json!({ "id": id, "base_version": 1, "subjcet": "拼错" }),
                "updateDraft 未知字段",
            ),
            (json!({ "id": id, "subject": "没带版本" }), "updateDraft 缺 base_version"),
            (
                json!({ "id": id, "base_version": 0, "subject": "版本从 1 起" }),
                "updateDraft 版本为 0",
            ),
        ] {
            let response = dispatch(&ctx, &request("updateDraft", params, json!(3))).await;
            assert_eq!(response.error.expect(what).code, INVALID_PARAMS, "{what}");
        }

        // 空补丁是合法的一次「确认还在」，但仍然要带对版本号。
        let confirmed = dispatch(
            &ctx,
            &request("updateDraft", json!({ "id": id, "base_version": 1 }), json!(4)),
        )
        .await
        .result
        .expect("空补丁可接受")["draft"]
            .clone();
        assert_eq!(confirmed["body"], "在写");
        assert_eq!(confirmed["version"], 2);

        let missing = dispatch(&ctx, &request("getDraft", json!({ "id": "draft_nope" }), json!(5))).await;
        assert_eq!(missing.error.expect("不存在").code, DRAFT_NOT_FOUND);
    }

    /// ADR-0028 决策 2/3：收件人逐项校验，拼错的字段不被静默忽略。
    #[tokio::test(flavor = "current_thread")]
    async fn send_validates_every_recipient_and_rejects_unknown_keys() {
        let ctx = Context::new();
        for params in [
            // 头注入：即使藏在数组的第二项里也要被逐项挡下。
            json!({
                "from": "me@example.test",
                "to": ["ok@example.test", "victim@example.test\r\nBcc: leak@example.test"],
            }),
            json!({ "from": "me@example.test", "to": ["ok@example.test"], "cc": ["bad addr"] }),
            json!({ "from": "me@example.test", "to": ["ok@example.test"], "bcc": [""] }),
            json!({ "from": "me@example.test", "to": [] }),
            json!({ "from": "me@example.test", "to": "ok@example.test", "subjekt": "拼错了" }),
            json!({ "from": "me@example.test", "to": 42 }),
        ] {
            let response = dispatch(&ctx, &request("send", params.clone(), json!(1))).await;
            assert_eq!(
                response.error.expect("应拒绝").code,
                INVALID_PARAMS,
                "{params}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unknown_method_returns_method_not_found() {
        let ctx = Context::new();
        let resp = dispatch(&ctx, &request("nope", json!({}), json!(9))).await;
        let e = resp.error.expect("错误");
        assert_eq!(e.code, METHOD_NOT_FOUND);
        assert_eq!(resp.id, json!(9));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invalid_jsonrpc_shape_returns_invalid_request() {
        let ctx = Context::new();
        for frame in [
            br#"{}"#.as_slice(),
            br#"{"jsonrpc":"1.0","method":"status","id":7}"#.as_slice(),
            br#"{"jsonrpc":"2.0","method":"status","params":true,"id":7}"#.as_slice(),
        ] {
            let response = parse_request(frame).expect_err("非法请求结构");
            assert_eq!(response.error.unwrap().code, INVALID_REQUEST);
        }

        let response = dispatch(
            &ctx,
            &JsonRpcRequest {
                jsonrpc: "1.0".into(),
                method: "status".into(),
                params: Value::Null,
                id: json!(7),
            },
        )
        .await;
        assert_eq!(response.error.unwrap().code, INVALID_REQUEST);

        let oversized_id = "x".repeat(MAX_REQUEST_ID_BYTES - 1);
        let frame = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "method": "status",
            "id": oversized_id,
        }))
        .unwrap();
        let response = parse_request(&frame).expect_err("过大的 id 不是有效请求 id");
        assert_eq!(response.id, Value::Null);
        assert_eq!(response.error.unwrap().code, INVALID_REQUEST);

        let valid_id = "x".repeat(MAX_REQUEST_ID_BYTES - 2);
        let frame = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "method": "status",
            "params": {},
            "id": valid_id,
        }))
        .unwrap();
        let request = parse_request(&frame).expect("4 KiB id 有效");
        let response = dispatch(&ctx, &request).await;
        let line = response_line(response);
        let value: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            value["id"].as_str().unwrap().len(),
            MAX_REQUEST_ID_BYTES - 2
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn list_messages_without_store_is_unavailable() {
        let ctx = Context::new();
        let invalid = dispatch(&ctx, &request("listMessages", json!([]), json!(1))).await;
        assert_eq!(invalid.error.unwrap().code, INVALID_PARAMS);
        let resp = dispatch(&ctx, &request("listMessages", json!({}), json!(1))).await;
        let e = resp.error.expect("错误");
        assert_eq!(e.code, SERVICE_UNAVAILABLE);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn get_message_returns_account_scoped_full_detail() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        for (account, sender) in [("a", "alice"), ("b", "bob")] {
            store
                .insert_message(&MailMessage {
                    account: account.into(),
                    uid: "same".into(),
                    sender: sender.into(),
                    recipient: String::new(),
                    subject: "subject".into(),
                    body: "line one\nline two\n".into(),
                    received_at: 42,
                    ..Default::default()
                })
                .unwrap();
        }
        ctx.provide::<Store>(store);
        let resp = dispatch(
            &ctx,
            &request(
                "getMessage",
                json!({ "account": "b", "uid": "same" }),
                json!(11),
            ),
        )
        .await;
        assert_eq!(resp.id, json!(11));
        assert!(resp.error.is_none());
        let message = &resp.result.unwrap()["message"];
        assert_eq!(message["account"], "b");
        assert_eq!(message["uid"], "same");
        assert_eq!(message["sender"], "bob");
        assert_eq!(message["subject"], "subject");
        assert_eq!(message["body"], "line one\nline two\n");
        assert_eq!(message["received_at"], 42);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn get_message_rejects_invalid_identity_params() {
        let ctx = Context::new();
        ctx.provide::<Store>(Arc::new(Store::open("").unwrap()));
        for params in [
            Value::Null,
            json!([]),
            json!({}),
            json!({ "account": null, "uid": "1" }),
            json!({ "account": 1, "uid": "1" }),
            json!({ "account": "", "uid": "1" }),
            json!({ "account": "a", "uid": null }),
            json!({ "account": "a", "uid": 1 }),
            json!({ "account": "a", "uid": "" }),
        ] {
            let resp = dispatch(&ctx, &request("getMessage", params, json!(1))).await;
            assert_eq!(resp.error.unwrap().code, INVALID_PARAMS);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn get_message_without_store_is_unavailable() {
        let ctx = Context::new();
        let resp = dispatch(
            &ctx,
            &request(
                "getMessage",
                json!({ "account": "a", "uid": "1" }),
                json!(2),
            ),
        )
        .await;
        assert_eq!(resp.error.unwrap().code, SERVICE_UNAVAILABLE);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn get_message_missing_returns_message_not_found() {
        let ctx = Context::new();
        ctx.provide::<Store>(Arc::new(Store::open("").unwrap()));
        let resp = dispatch(
            &ctx,
            &request(
                "getMessage",
                json!({ "account": "a", "uid": "1" }),
                json!(3),
            ),
        )
        .await;
        assert_eq!(resp.id, json!(3));
        assert_eq!(resp.result, None);
        let error = resp.error.unwrap();
        assert_eq!(error.code, MESSAGE_NOT_FOUND);
        assert_eq!(error.message, "message not found");
        assert_eq!(error.data, None);
    }

    // —— ADR-0032：附件字节通道与阅读策略 ——

    /// 预置：收件箱与已发送各有一封 uid 相同的信，附件 part 2 内容不同；收件箱那封还带
    /// 一个未落库的超限 part 4 与一个零长 part 5。
    fn seed_attachment_store() -> Arc<Store> {
        let store = Arc::new(Store::open("").unwrap());
        store
            .upsert_folder("a", "INBOX", "收件箱", Some(FolderRole::Inbox))
            .unwrap();
        store
            .upsert_folder("a", "Sent", "已发送", Some(FolderRole::Sent))
            .unwrap();
        let inbox_bytes: Vec<u8> = (0..(MAX_ATTACHMENT_CHUNK_BYTES + 3))
            .map(|index| (index % 251) as u8)
            .collect();
        store
            .insert_message(&MailMessage {
                account: "a".into(),
                uid: "7".into(),
                sender: "Newsletter <News@Example.com>".into(),
                subject: "inbox".into(),
                folder: "INBOX".into(),
                has_attachments: true,
                attachments: vec![
                    crate::events::MailAttachment {
                        part_index: 2,
                        filename: "报告.pdf".into(),
                        mime_type: "application/pdf".into(),
                        size: inbox_bytes.len() as u64,
                        stored: true,
                        content: Some(inbox_bytes),
                        ..Default::default()
                    },
                    crate::events::MailAttachment {
                        part_index: 4,
                        filename: "big.bin".into(),
                        mime_type: "application/octet-stream".into(),
                        size: 3 * 1024 * 1024,
                        stored: false,
                        content: None,
                        ..Default::default()
                    },
                    crate::events::MailAttachment {
                        part_index: 5,
                        filename: "empty.txt".into(),
                        mime_type: "text/plain".into(),
                        size: 0,
                        stored: true,
                        content: Some(Vec::new()),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            })
            .unwrap();
        store
            .insert_message(&MailMessage {
                account: "a".into(),
                uid: "7".into(),
                sender: "me@example.org".into(),
                subject: "sent".into(),
                folder: "Sent".into(),
                has_attachments: true,
                attachments: vec![crate::events::MailAttachment {
                    part_index: 2,
                    filename: "sent.txt".into(),
                    mime_type: "text/plain".into(),
                    size: 4,
                    stored: true,
                    content: Some(b"sent".to_vec()),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        store
    }

    fn read_params(folder: &str, part: u32, offset: Option<u64>, length: Option<u64>) -> Value {
        let mut params = json!({ "account": "a", "folder": folder, "uid": "7", "part_index": part });
        if let Some(offset) = offset {
            params["offset"] = json!(offset);
        }
        if let Some(length) = length {
            params["length"] = json!(length);
        }
        params
    }

    fn decode_chunk(result: &Value) -> Vec<u8> {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(result["data"].as_str().unwrap())
            .unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_attachment_streams_bounded_chunks_that_fit_one_frame() {
        let ctx = Context::new();
        ctx.provide::<Store>(seed_attachment_store());
        let expected: Vec<u8> = (0..(MAX_ATTACHMENT_CHUNK_BYTES + 3))
            .map(|index| (index % 251) as u8)
            .collect();

        // 第一块：缺省 length = 上限，整帧落在响应上限内。
        let response = dispatch(&ctx, &request("readAttachment", read_params("INBOX", 2, None, None), json!(1))).await;
        let frame = serde_json::to_vec(&response).unwrap();
        assert!(frame.len() <= MAX_RESPONSE_BYTES, "最大块的整帧 {} 字节超过上限", frame.len());
        let result = response.result.expect("成功");
        assert_eq!(result["offset"], 0);
        assert_eq!(result["length"], MAX_ATTACHMENT_CHUNK_BYTES as u64);
        assert_eq!(result["eof"], false);
        assert_eq!(result["attachment"]["part_index"], 2);
        assert_eq!(result["attachment"]["filename"], "报告.pdf");
        assert_eq!(result["attachment"]["size"], expected.len() as u64);
        assert_eq!(result["attachment"]["stored"], true);
        assert!(result["attachment"].get("content").is_none(), "字节只在 data 里");
        let mut collected = decode_chunk(&result);

        // 第二块：客户端按已收字节推进 offset，收到 eof。
        let result = dispatch(
            &ctx,
            &request("readAttachment", read_params("INBOX", 2, Some(collected.len() as u64), None), json!(2)),
        )
        .await
        .result
        .expect("成功");
        assert_eq!(result["length"], 3);
        assert_eq!(result["eof"], true);
        collected.extend(decode_chunk(&result));
        assert_eq!(collected, expected, "跨块拼装后字节逐一相等");

        // offset == size：空块 + eof，循环终止条件不必特判零长。
        let result = dispatch(
            &ctx,
            &request("readAttachment", read_params("INBOX", 2, Some(expected.len() as u64), None), json!(3)),
        )
        .await
        .result
        .expect("成功");
        assert_eq!(result["length"], 0);
        assert_eq!(result["data"], "");
        assert_eq!(result["eof"], true);

        // 零长附件同理。
        let result = dispatch(&ctx, &request("readAttachment", read_params("INBOX", 5, None, None), json!(4)))
            .await
            .result
            .expect("成功");
        assert_eq!(result["eof"], true);
        assert_eq!(result["attachment"]["size"], 0);

        // 自定义 length 精确切片。
        let result = dispatch(&ctx, &request("readAttachment", read_params("INBOX", 2, Some(10), Some(5)), json!(5)))
            .await
            .result
            .expect("成功");
        assert_eq!(decode_chunk(&result), expected[10..15].to_vec());

        // 决策 2：同 uid 的已发送那封是另一封信，读到的是它自己的字节。
        let result = dispatch(&ctx, &request("readAttachment", read_params("Sent", 2, None, None), json!(6)))
            .await
            .result
            .expect("成功");
        assert_eq!(decode_chunk(&result), b"sent".to_vec());
        assert_eq!(result["attachment"]["filename"], "sent.txt");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_attachment_distinguishes_missing_message_part_and_bytes() {
        let ctx = Context::new();
        ctx.provide::<Store>(seed_attachment_store());
        let code_of = |params: Value| async {
            dispatch(&ctx, &request("readAttachment", params, json!(1)))
                .await
                .error
                .expect("应失败")
                .code
        };
        // 决策 3：三种「拿不到」各有其名。
        assert_eq!(code_of(json!({ "account": "nobody", "folder": "INBOX", "uid": "7", "part_index": 2 })).await, MESSAGE_NOT_FOUND);
        assert_eq!(code_of(json!({ "account": "a", "folder": "Archive", "uid": "7", "part_index": 2 })).await, MESSAGE_NOT_FOUND);
        assert_eq!(code_of(json!({ "account": "a", "folder": "INBOX", "uid": "8", "part_index": 2 })).await, MESSAGE_NOT_FOUND);
        assert_eq!(code_of(read_params("INBOX", 3, None, None)).await, ATTACHMENT_NOT_FOUND);
        assert_eq!(code_of(read_params("INBOX", 4, None, None)).await, ATTACHMENT_NOT_STORED);
        // 已发送那封没有 part 4/5——part 是按封的。
        assert_eq!(code_of(read_params("Sent", 4, None, None)).await, ATTACHMENT_NOT_FOUND);

        // 参数门：folder 必填、越界 offset、非法 length、非法 part_index。
        for params in [
            json!({ "account": "a", "uid": "7", "part_index": 2 }),
            json!({ "account": "a", "folder": "", "uid": "7", "part_index": 2 }),
            json!({ "account": "a", "folder": "INBOX", "uid": "7" }),
            json!({ "account": "a", "folder": "INBOX", "uid": "7", "part_index": -1 }),
            json!({ "account": "a", "folder": "INBOX", "uid": "7", "part_index": 2, "offset": -1 }),
            read_params("INBOX", 2, Some(MAX_ATTACHMENT_CHUNK_BYTES as u64 + 4), None),
            read_params("INBOX", 2, None, Some(0)),
            read_params("INBOX", 2, None, Some(MAX_ATTACHMENT_CHUNK_BYTES as u64 + 1)),
            Value::Null,
        ] {
            assert_eq!(code_of(params.clone()).await, INVALID_PARAMS, "{params}");
        }

        // 乐观删除中的信对字节通道同样不可见（ADR-0027 决策 5）。
        let store = ctx.get::<Store>().unwrap();
        assert_eq!(
            store
                .queue_move_ops("a", "INBOX", &["7".to_string()], "Archive", 1)
                .unwrap(),
            1
        );
        assert_eq!(code_of(read_params("INBOX", 2, None, None)).await, MESSAGE_NOT_FOUND);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn get_message_carries_stored_flags_and_the_remote_content_decision() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Context::new();
        ctx.provide::<Store>(seed_attachment_store());
        ctx.provide::<ReadingPolicy>(Arc::new(ReadingPolicy::open(
            dir.path().join(crate::reading_policy::POLICY_FILE),
        )));
        let get = || async {
            dispatch(&ctx, &request("getMessage", json!({ "account": "a", "folder": "INBOX", "uid": "7" }), json!(1)))
                .await
                .result
                .expect("成功")
        };

        let result = get().await;
        let attachments = result["message"]["attachments"].as_array().unwrap();
        assert_eq!(attachments.len(), 3);
        assert_eq!(attachments[0]["stored"], true);
        assert_eq!(attachments[1]["stored"], false, "超限 part 如实说没存");
        assert_eq!(attachments[2]["stored"], true);
        assert_eq!(result["remote_content"], json!({ "decision": "block", "reason": "default" }));

        // 信任地址 → 翻转；大小写不敏感。
        dispatch(&ctx, &request("setReadingPolicy", json!({ "trust": ["news@example.com"] }), json!(2)))
            .await
            .result
            .expect("成功");
        assert_eq!(get().await["remote_content"], json!({ "decision": "allow", "reason": "trusted_address" }));

        dispatch(&ctx, &request("setReadingPolicy", json!({ "untrust": ["news@example.com"], "trust": ["example.com"] }), json!(3)))
            .await
            .result
            .expect("成功");
        assert_eq!(get().await["remote_content"], json!({ "decision": "allow", "reason": "trusted_domain" }));

        dispatch(&ctx, &request("setReadingPolicy", json!({ "remote_content": "allow" }), json!(4)))
            .await
            .result
            .expect("成功");
        assert_eq!(get().await["remote_content"], json!({ "decision": "allow", "reason": "allow_all" }));

        // 没装配策略服务时结论与缺省一致，键仍在。
        let bare = Context::new();
        bare.provide::<Store>(seed_attachment_store());
        let result = dispatch(&bare, &request("getMessage", json!({ "account": "a", "folder": "INBOX", "uid": "7" }), json!(5)))
            .await
            .result
            .expect("成功");
        assert_eq!(result["remote_content"], json!({ "decision": "block", "reason": "default" }));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reading_policy_patch_is_validated_as_a_whole_and_reports_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Context::new();
        ctx.provide::<ReadingPolicy>(Arc::new(ReadingPolicy::open(
            dir.path().join(crate::reading_policy::POLICY_FILE),
        )));
        let result = dispatch(&ctx, &request("getReadingPolicy", json!({}), json!(1)))
            .await
            .result
            .expect("成功");
        assert_eq!(result["policy"]["remote_content"], "block");
        assert_eq!(result["policy"]["trusted_senders"], json!([]));
        assert_eq!(result["persisted"], true);

        for params in [
            json!({}),
            json!({ "remote_content": "maybe" }),
            json!({ "trust": ["not an address"] }),
            json!({ "trust": ["ok@example.com", "bad"] }),
            json!({ "trust": ["x@example.com"], "untrust": ["X@example.com"] }),
            json!({ "trusted": ["x@example.com"] }),
            json!({ "trust": "x@example.com" }),
            Value::Null,
        ] {
            let error = dispatch(&ctx, &request("setReadingPolicy", params.clone(), json!(2)))
                .await
                .error
                .unwrap_or_else(|| panic!("{params} 应被拒绝"));
            assert_eq!(error.code, INVALID_PARAMS, "{params}");
        }
        // 整包拒绝：名单仍为空，文件未创建。
        assert_eq!(
            dispatch(&ctx, &request("getReadingPolicy", json!({}), json!(3)))
                .await
                .result
                .unwrap()["policy"]["trusted_senders"],
            json!([])
        );
        assert!(!dir.path().join(crate::reading_policy::POLICY_FILE).exists());

        let result = dispatch(&ctx, &request("setReadingPolicy", json!({ "trust": ["Alice@Example.com"], "remote_content": "block" }), json!(4)))
            .await
            .result
            .expect("成功");
        assert_eq!(result["policy"]["trusted_senders"][0]["value"], "alice@example.com");
        assert_eq!(result["policy"]["trusted_senders"][0]["kind"], "address");
        assert!(result["policy"]["trusted_senders"][0]["added_at"].as_u64().unwrap() > 0);
        assert_eq!(result["persisted"], true);

        // 服务未装配：两个方法都 -32001。
        let bare = Context::new();
        for method in ["getReadingPolicy", "setReadingPolicy"] {
            let error = dispatch(&bare, &request(method, json!({ "remote_content": "block" }), json!(5)))
                .await
                .error
                .unwrap();
            assert_eq!(error.code, SERVICE_UNAVAILABLE, "{method}");
        }
    }

    fn locale_ctx(dir: &std::path::Path) -> Context {
        let ctx = Context::new();
        ctx.provide::<LocalePreference>(Arc::new(LocalePreference::open_with_system(
            dir.join(crate::locale_preference::PREFERENCE_FILE),
            || vec!["en-US".into(), "zh-Hans-CN".into()],
        )));
        ctx
    }

    #[tokio::test(flavor = "current_thread")]
    async fn locale_preference_is_validated_as_a_whole_and_reports_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(crate::locale_preference::PREFERENCE_FILE);
        let ctx = locale_ctx(dir.path());
        let result = dispatch(&ctx, &request("getLocalePreference", json!({}), json!(1)))
            .await
            .result
            .expect("成功");
        assert_eq!(
            result,
            json!({
                "preference": { "mode": "system", "languages": [] },
                "effective": ["en-US", "zh-Hans-CN"],
                "persisted": true
            })
        );
        assert!(!path.exists(), "只读从不落盘");
        let error = dispatch(&ctx, &request("getLocalePreference", json!({ "x": 1 }), json!(1)))
            .await
            .error
            .unwrap();
        assert_eq!(error.code, INVALID_PARAMS);

        let nine = json!(["en", "fr", "de", "ja", "ko", "es", "it", "pt", "ru"]);
        for params in [
            json!({}),
            json!({ "mode": "auto" }),
            json!({ "mode": "explicit" }),
            json!({ "mode": "explicit", "languages": [] }),
            json!({ "mode": "explicit", "languages": ["en", "not a tag"] }),
            json!({ "mode": "explicit", "languages": ["en_US"] }),
            json!({ "mode": "explicit", "languages": ["en-abcdefgh-abcdefgh-abcdefgh-abcdef"] }),
            json!({ "mode": "explicit", "languages": nine }),
            json!({ "mode": "explicit", "languages": "en" }),
            json!({ "mode": "explicit", "languages": [1] }),
            json!({ "mode": "system", "languages": ["en"] }),
            json!({ "mode": "system", "languages": [] }),
            json!({ "mode": "system", "extra": true }),
            json!({ "mode": "explicit", "languages": ["en"], "lang": "en" }),
            Value::Null,
        ] {
            let error = dispatch(&ctx, &request("setLocalePreference", params.clone(), json!(2)))
                .await
                .error
                .unwrap_or_else(|| panic!("{params} 应被拒绝"));
            assert_eq!(error.code, INVALID_PARAMS, "{params}");
        }
        assert!(!path.exists(), "整包拒绝不落盘");

        let result = dispatch(
            &ctx,
            &request("setLocalePreference", json!({ "mode": "explicit", "languages": ["EN", "zh-hans", "en"] }), json!(3)),
        )
        .await
        .result
        .expect("成功");
        assert_eq!(
            result,
            json!({
                "preference": { "mode": "explicit", "languages": ["en", "zh-Hans"] },
                "effective": ["en", "zh-Hans"],
                "persisted": true
            })
        );
        assert!(path.exists());
        assert_eq!(
            dispatch(&ctx, &request("getLocalePreference", json!({}), json!(4)))
                .await
                .result
                .unwrap(),
            result,
            "成功应答与 get 同形"
        );

        // 服务未装配：合法参数 -32001；非法参数仍先 -32602。
        let bare = Context::new();
        for (method, params) in [
            ("getLocalePreference", json!({})),
            ("setLocalePreference", json!({ "mode": "system" })),
        ] {
            let error = dispatch(&bare, &request(method, params, json!(5))).await.error.unwrap();
            assert_eq!(error.code, SERVICE_UNAVAILABLE, "{method}");
        }
        let error = dispatch(&bare, &request("setLocalePreference", json!({ "mode": "bad" }), json!(6)))
            .await
            .error
            .unwrap();
        assert_eq!(error.code, INVALID_PARAMS);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stalled_locale_preference_reads_default_and_refuses_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(crate::locale_preference::PREFERENCE_FILE);
        std::fs::write(&path, "format_version = 9\nmode = \"system\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let ctx = locale_ctx(dir.path());
        let result = dispatch(&ctx, &request("getLocalePreference", json!({}), json!(1)))
            .await
            .result
            .unwrap();
        assert_eq!(result["preference"]["mode"], "system");
        assert_eq!(result["effective"], json!(["en-US", "zh-Hans-CN"]));
        assert_eq!(result["persisted"], false);
        let error = dispatch(
            &ctx,
            &request("setLocalePreference", json!({ "mode": "explicit", "languages": ["en"] }), json!(2)),
        )
        .await
        .error
        .unwrap();
        assert_eq!(error.code, SERVICE_UNAVAILABLE);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "format_version = 9\nmode = \"system\"\n",
            "停摆文件不得被覆盖"
        );
    }

    /// `setLocalePreference` 成功后，所有流式连接（含发起者与未认证会话）都收到 `preferences/locale`；
    /// `effective` 没变的写入不再推送。
    #[tokio::test(flavor = "current_thread")]
    async fn locale_preference_push_reaches_every_streaming_connection() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = locale_ctx(dir.path());

        let (watcher, server) = tokio::io::duplex(64 * 1024);
        let (read, write) = tokio::io::split(server);
        let watcher_task = tokio::spawn(serve(ctx.clone(), BufReader::new(read), write));
        let (setter, server) = tokio::io::duplex(64 * 1024);
        let (read, write) = tokio::io::split(server);
        let setter_task = tokio::spawn(serve(ctx.clone(), BufReader::new(read), write));
        tokio::task::yield_now().await;

        let (setter_read, mut setter_write) = tokio::io::split(setter);
        let mut setter_lines = BufReader::new(setter_read).lines();
        let mut watcher_lines = BufReader::new(watcher).lines();
        async fn next<R: AsyncBufRead + Unpin>(lines: &mut tokio::io::Lines<R>) -> Value {
            let line = tokio::time::timeout(Duration::from_secs(1), lines.next_line())
                .await
                .expect("帧应到达")
                .unwrap()
                .unwrap();
            serde_json::from_str(&line).unwrap()
        }

        let set = |id: u64, params: Value| {
            format!(
                "{}\n",
                json!({ "jsonrpc": "2.0", "id": id, "method": "setLocalePreference", "params": params })
            )
        };
        setter_write
            .write_all(set(1, json!({ "mode": "explicit", "languages": ["fr", "en"] })).as_bytes())
            .await
            .unwrap();

        let expected = json!({
            "jsonrpc": "2.0",
            "method": "preferences/locale",
            "params": { "effective": ["fr", "en"] }
        });
        assert_eq!(next(&mut watcher_lines).await, expected);
        let mut setter_frames = [next(&mut setter_lines).await, next(&mut setter_lines).await];
        setter_frames.sort_by_key(|frame| frame.get("id").is_some());
        assert_eq!(setter_frames[0], expected);
        assert_eq!(setter_frames[1]["id"], 1);
        assert_eq!(setter_frames[1]["result"]["effective"], json!(["fr", "en"]));

        // 同一结果再写一次：应答照常，不推送；随后切回 system 再推一次。
        setter_write
            .write_all(set(2, json!({ "mode": "explicit", "languages": ["FR", "en"] })).as_bytes())
            .await
            .unwrap();
        let reply = next(&mut setter_lines).await;
        assert_eq!(reply["id"], 2, "effective 未变不推送: {reply}");
        setter_write
            .write_all(set(3, json!({ "mode": "system" })).as_bytes())
            .await
            .unwrap();
        assert_eq!(
            next(&mut watcher_lines).await["params"],
            json!({ "effective": ["en-US", "zh-Hans-CN"] }),
            "watcher 的下一帧就是切回 system 的推送"
        );

        drop(setter_write);
        drop(setter_lines);
        drop(watcher_lines);
        let _ = tokio::time::timeout(Duration::from_secs(1), setter_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(1), watcher_task).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn oversized_get_message_is_bounded_not_truncated() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        store
            .insert_message(&MailMessage {
                account: "a".into(),
                uid: "1".into(),
                sender: "s".into(),
                recipient: String::new(),
                subject: "s".into(),
                body: "x".repeat(MAX_RESPONSE_BYTES),
                received_at: 1,
                ..Default::default()
            })
            .unwrap();
        ctx.provide::<Store>(store);
        let resp = dispatch(
            &ctx,
            &request(
                "getMessage",
                json!({ "account": "a", "uid": "1" }),
                json!(4),
            ),
        )
        .await;
        let line = response_line(resp);
        assert!(line.len() <= MAX_RESPONSE_BYTES);
        let value: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["id"], 4);
        assert_eq!(value["error"]["code"], INTERNAL_ERROR);
        assert!(value.get("result").is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn send_without_transport_is_unavailable() {
        let ctx = Context::new();
        let invalid = dispatch(&ctx, &request("send", json!([]), json!(1))).await;
        assert_eq!(invalid.error.unwrap().code, INVALID_PARAMS);
        let resp = dispatch(
            &ctx,
            &request(
                "send",
                json!({ "from": "a@test.local", "to": "b@test.local" }),
                json!(2),
            ),
        )
        .await;
        let e = resp.error.expect("错误");
        assert_eq!(e.code, SERVICE_UNAVAILABLE);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn send_validates_params_before_connect() {
        let ctx = Context::new();
        ctx.provide::<TransportConfig>(Arc::new(TransportConfig::default()));
        ctx.plugin(Arc::new(TransportPlugin));
        // 缺 `to` → invalid params（在连网前短路）
        let resp = dispatch(&ctx, &request("send", json!({ "from": "a@b" }), json!(3))).await;
        let e = resp.error.expect("错误");
        assert_eq!(e.code, INVALID_PARAMS);

        let resp = dispatch(
            &ctx,
            &request(
                "send",
                json!({ "from": "a@b\r\nRCPT TO:<x@y>", "to": "b@c" }),
                json!(4),
            ),
        )
        .await;
        let e = resp.error.expect("拒绝 SMTP 注入");
        assert_eq!(e.code, INVALID_PARAMS);

        for params in [
            json!([]),
            json!({ "from": 1, "to": "b@c" }),
            json!({ "from": "a@b", "to": false }),
            json!({ "from": "a@b", "to": "b@c", "subject": 1 }),
            json!({ "from": "a@b", "to": "b@c", "body": false }),
            json!({ "from": format!("{}@b", "a".repeat(320)), "to": "b@c" }),
            json!({ "from": "a@b", "to": "b@c", "subject": "x".repeat(999) }),
            json!({ "from": "a@b", "to": "b@c", "body": "x".repeat(512 * 1024 + 1) }),
        ] {
            let response = dispatch(&ctx, &request("send", params, json!(5))).await;
            assert_eq!(response.error.unwrap().code, INVALID_PARAMS);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn oversized_frame_is_rejected_without_unbounded_buffering() {
        let input = vec![b'x'; MAX_FRAME_BYTES + 1];
        let mut reader = BufReader::new(input.as_slice());
        assert!(matches!(
            read_frame(&mut reader).await.unwrap(),
            Some(Err(()))
        ));
    }

    #[test]
    fn message_notification_caps_remote_text() {
        let line = mail_notification(MailMessage {
            account: "a".into(),
            uid: "1".into(),
            sender: "s".into(),
            recipient: "r".repeat(MAX_PUSH_TEXT_BYTES + 1),
            subject: "x".repeat(MAX_PUSH_TEXT_BYTES + 1),
            body: "中".repeat(MAX_PUSH_BODY_BYTES),
            received_at: 0,
            // ADR-0025：通知是「有新邮件」的信号，不是持久队列。
            body_html: "<p>".repeat(MAX_PUSH_BODY_BYTES),
            attachments: vec![crate::events::MailAttachment {
                part_index: 1,
                filename: "doc.pdf".into(),
                size: 9,
                ..Default::default()
            }],
            ..Default::default()
        });
        let value: Value = serde_json::from_str(&line).unwrap();
        assert!(value["params"]["recipient"].as_str().unwrap().len() <= MAX_PUSH_TEXT_BYTES);
        assert!(value["params"]["subject"].as_str().unwrap().len() <= MAX_PUSH_TEXT_BYTES);
        assert!(value["params"]["body"].as_str().unwrap().len() <= MAX_PUSH_BODY_BYTES);
        assert!(
            value["params"].get("body_html").is_none(),
            "推送帧不得携带 HTML 原文"
        );
        assert!(
            value["params"].get("attachments").is_none(),
            "推送帧不得携带附件"
        );
        assert!(line.len() <= MAX_FRAME_BYTES, "推送帧必须落在单帧上限内");
    }

    #[test]
    fn oversized_response_becomes_bounded_error() {
        let line = response_line(JsonRpcResponse::ok(
            json!(7),
            json!({ "body": "x".repeat(MAX_RESPONSE_BYTES) }),
        ));
        assert!(line.len() <= MAX_RESPONSE_BYTES);
        let value: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["id"], 7);
        assert_eq!(value["error"]["code"], INTERNAL_ERROR);
    }

    #[test]
    fn notification_line_has_no_id() {
        let line = notification("message/received", json!({ "a": 1 }));
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["jsonrpc"], "2.0");
        assert_eq!(v["method"], "message/received");
        assert!(v.get("id").is_none(), "通知无 id: {line}");
        assert_eq!(v["params"]["a"], 1);
    }

    #[test]
    fn frontend_intent_push_reaches_only_the_exact_frontend_principal() {
        let line = frontend_intent_notification(
            &Principal::Frontend(maild_brand::BUNDLED_FRONTEND_ID.into()),
            maild_brand::BUNDLED_FRONTEND_ID,
        )
        .expect("目标前端收到唤醒");
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["method"], "frontend/intent");
        assert_eq!(v["params"], json!({ "frontend": maild_brand::BUNDLED_FRONTEND_ID }));
        assert!(v.get("id").is_none());
        for other in [
            Principal::User,
            Principal::Plugin(maild_brand::BUNDLED_FRONTEND_ID.into()),
            Principal::Frontend("org.example.reader".into()),
            Principal::Frontend(format!("{}.evil", maild_brand::BUNDLED_FRONTEND_ID)),
        ] {
            assert_eq!(frontend_intent_notification(&other, maild_brand::BUNDLED_FRONTEND_ID), None, "{other:?}");
        }
    }

    /// 未认证（user）会话订阅了推送，但 `frontend/intent` 不会出现在它的流里。
    #[tokio::test(flavor = "current_thread")]
    async fn user_sessions_never_see_frontend_intent_pushes() {
        let ctx = Context::new();
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (read, write) = tokio::io::split(server);
        let task = tokio::spawn(serve(ctx.clone(), BufReader::new(read), write));
        tokio::task::yield_now().await;

        ctx.emit::<FrontendIntentQueued>(maild_brand::BUNDLED_FRONTEND_ID.into());
        ctx.emit::<AccountState>(AccountStateInfo::plain(
            "marker",
            crate::events::AccountStateKind::Online,
        ));
        let mut lines = BufReader::new(client).lines();
        let first = tokio::time::timeout(Duration::from_secs(1), lines.next_line())
            .await
            .expect("推送应到达")
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&first).unwrap();
        assert_eq!(v["method"], "account/state", "user 会话不该先收到意图唤醒: {first}");
        drop(lines);
        let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
    }

    #[test]
    fn api_plugin_requires_tokio_runtime() {
        // 无 tokio 运行时（普通 #[test]）→ apply 失败 → fiber 进入 Failed。
        let ctx = Context::new();
        ctx.provide::<ApiConfig>(Arc::new(ApiConfig::default()));
        let handle = ctx.plugin(Arc::new(ApiPlugin));
        assert_eq!(handle.state(), FiberState::Failed);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn api_plugin_rejects_non_loopback_http() {
        let ctx = Context::new();
        ctx.provide::<ApiConfig>(Arc::new(ApiConfig {
            transport: "http".into(),
            listen: "0.0.0.0:7394".into(),
            bearer_token: Some("a".repeat(MIN_BEARER_TOKEN_BYTES)),
        }));
        let handle = ctx.plugin(Arc::new(ApiPlugin));
        assert_eq!(handle.state(), FiberState::Failed, "非回环地址 → apply 失败");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn api_plugin_rejects_unknown_transport() {
        let ctx = Context::new();
        ctx.provide::<ApiConfig>(Arc::new(ApiConfig {
            transport: "websocket".into(),
            ..ApiConfig::default()
        }));
        let handle = ctx.plugin(Arc::new(ApiPlugin));
        assert_eq!(handle.state(), FiberState::Failed, "未知传输 → apply 失败");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ipc_shutdown_aborts_blocked_writer_and_joins_session() {
        use tokio::io::AsyncReadExt as _;

        let ctx = Context::new();
        let (mut client, server) = tokio::io::duplex(1);
        let mut sessions = StreamSessions::new();
        spawn_stream_session(&mut sessions, server, &ctx, RequestOrigin::UnixSocket);
        tokio::task::yield_now().await;

        ctx.emit::<MailFiltered>(MailMessage {
            account: "blocked-writer".into(),
            uid: "1".into(),
            sender: "sender@example.test".into(),
            recipient: String::new(),
            subject: "shutdown".into(),
            body: "x".repeat(1024),
            received_at: 1,
            ..Default::default()
        });
        tokio::task::yield_now().await;

        tokio::time::timeout(Duration::from_secs(3), close_stream_sessions(&mut sessions))
            .await
            .expect("blocked writer shutdown must be bounded");
        assert!(
            sessions.tasks.is_empty(),
            "all accepted sessions are joined"
        );

        let mut remaining = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), client.read_to_end(&mut remaining))
            .await
            .expect("client must observe EOF after session shutdown")
            .expect("read session EOF");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn writer_failure_ends_session_without_repolling_join_handle() {
        let ctx = Context::new();
        let (_client, server) = tokio::io::duplex(64);
        let (read, _) = tokio::io::split(server);
        let task = tokio::spawn(serve(ctx.clone(), BufReader::new(read), FailingWriter));
        tokio::task::yield_now().await;

        ctx.emit::<MailFiltered>(MailMessage {
            account: "writer-failure".into(),
            uid: "1".into(),
            sender: "sender@example.test".into(),
            recipient: String::new(),
            subject: "closed peer".into(),
            body: "body".into(),
            received_at: 1,
            ..Default::default()
        });

        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("writer failure must end the session")
            .expect("session must not panic");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ipc_session_count_is_bounded() {
        let ctx = Context::new();
        let mut sessions = StreamSessions::new();
        let mut clients = Vec::new();
        for _ in 0..(MAX_STREAM_SESSIONS + 8) {
            let (client, server) = tokio::io::duplex(64);
            clients.push(client);
            spawn_stream_session(&mut sessions, server, &ctx, RequestOrigin::UnixSocket);
        }
        assert_eq!(sessions.tasks.len(), MAX_STREAM_SESSIONS);
        close_stream_sessions(&mut sessions).await;
        assert!(sessions.tasks.is_empty());
        drop(clients);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn unix_plugin_owns_listener_and_removes_its_socket() {
        use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};

        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = Path::new("/tmp").join(format!(
            "maild-api-plugin-dir-{}-{suffix}",
            std::process::id()
        ));
        std::fs::create_dir(&directory).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.join("api.sock");
        let cfg = ApiConfig {
            transport: "unix".into(),
            listen: path.to_string_lossy().into_owned(),
            bearer_token: None,
        };

        let ctx = Context::new();
        ctx.provide::<ApiConfig>(Arc::new(cfg.clone()));
        let handle = ctx.plugin(Arc::new(ApiPlugin));
        assert_eq!(handle.state(), FiberState::Active);
        let metadata = std::fs::metadata(&path).expect("socket 文件已创建");
        assert!(metadata.file_type().is_socket());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);

        let other = Context::new();
        other.provide::<ApiConfig>(Arc::new(cfg));
        let duplicate = other.plugin(Arc::new(ApiPlugin));
        assert_eq!(duplicate.state(), FiberState::Failed, "重复监听必须同步失败");
        assert!(path.exists(), "失败的第二个实例不能删除现有 socket");

        handle.dispose().await;
        assert!(!path.exists(), "卸载后删除自己创建的 socket");
        std::fs::remove_dir(directory).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn unix_plugin_rejects_stale_socket_without_unlinking() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::net::UnixListener as StdUnixListener;

        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = Path::new("/tmp").join(format!(
            "maild-api-stale-dir-{}-{suffix}",
            std::process::id()
        ));
        std::fs::create_dir(&directory).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.join("api.sock");
        let stale = StdUnixListener::bind(&path).expect("创建 stale socket");
        drop(stale);
        assert!(path.exists());

        let ctx = Context::new();
        ctx.provide::<ApiConfig>(Arc::new(ApiConfig {
            transport: "unix".into(),
            listen: path.to_string_lossy().into_owned(),
            bearer_token: None,
        }));
        let handle = ctx.plugin(Arc::new(ApiPlugin));
        assert_eq!(
            handle.state(),
            FiberState::Failed,
            "stale socket 不应自动删除"
        );
        assert!(path.exists(), "拒绝 stale socket 时不得删除现有路径");
        handle.dispose().await;
        assert!(path.exists());
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unix_config_requires_absolute_existing_parent_and_bounded_path() {
        use std::os::unix::fs::PermissionsExt as _;

        let mut cfg = ApiConfig {
            transport: "unix".into(),
            listen: "relative.sock".into(),
            bearer_token: None,
        };
        assert!(validate_api_config(&cfg).unwrap_err().contains("绝对路径"));

        let directory = Path::new("/tmp").join(format!(
            "maild-api-config-dir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        cfg.listen = directory
            .join("maild-valid.sock")
            .to_string_lossy()
            .into_owned();
        assert!(validate_api_config(&cfg).is_ok());

        let parent = Path::new(&cfg.listen).parent().unwrap();
        std::fs::remove_dir(parent).unwrap();

        let insecure_directory = Path::new("/tmp").join(format!(
            "maild-api-insecure-dir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&insecure_directory).unwrap();
        std::fs::set_permissions(&insecure_directory, std::fs::Permissions::from_mode(0o755))
            .unwrap();
        cfg.listen = insecure_directory
            .join("maild-insecure.sock")
            .to_string_lossy()
            .into_owned();
        assert!(validate_api_config(&cfg)
            .unwrap_err()
            .contains("当前用户独占"));
        std::fs::remove_dir(insecure_directory).unwrap();

        let unsafe_ancestor = Path::new("/tmp").join(format!(
            "maild-api-unsafe-ancestor-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let private_leaf = unsafe_ancestor.join("private");
        std::fs::create_dir_all(&private_leaf).unwrap();
        std::fs::set_permissions(&unsafe_ancestor, std::fs::Permissions::from_mode(0o770)).unwrap();
        std::fs::set_permissions(&private_leaf, std::fs::Permissions::from_mode(0o700)).unwrap();
        cfg.listen = private_leaf
            .join(maild_brand::SOCKET_FILE_NAME)
            .to_string_lossy()
            .into_owned();
        assert!(validate_api_config(&cfg)
            .unwrap_err()
            .contains("路径祖先不能被任意用户写入"));
        std::fs::remove_dir(private_leaf).unwrap();
        std::fs::remove_dir(unsafe_ancestor).unwrap();

        cfg.listen = format!("/{}", "x".repeat(MAX_UNIX_SOCKET_PATH_BYTES + 1));
        assert!(validate_api_config(&cfg).unwrap_err().contains("路径过长"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn http_transport_auth_limits_and_notifications() {
        let ctx = Context::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let task = tokio::spawn(serve_http(
            listener,
            ctx,
            "a".repeat(MIN_BEARER_TOKEN_BYTES),
            async move {
                let _ = shutdown_rx.await;
            },
        ));
        let client = reqwest::Client::new();
        let url = format!("http://{addr}/rpc");

        let response = client
            .post(&url)
            .json(&json!({ "jsonrpc": "2.0", "method": "status", "id": 1 }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = client
            .post(&url)
            .bearer_auth("a".repeat(MIN_BEARER_TOKEN_BYTES))
            .json(&json!({ "jsonrpc": "2.0", "method": "status", "id": 1 }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["result"]["message_count"], 0);

        let response = client
            .post(&url)
            .bearer_auth("a".repeat(MIN_BEARER_TOKEN_BYTES))
            .json(&json!({ "jsonrpc": "2.0", "method": "status" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let response = client
            .post(&url)
            .bearer_auth("a".repeat(MIN_BEARER_TOKEN_BYTES))
            .body(vec![b'x'; MAX_FRAME_BYTES + 1])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let response = client
            .post(&url)
            .bearer_auth("a".repeat(MIN_BEARER_TOKEN_BYTES))
            .body("{")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], PARSE_ERROR);

        let _ = shutdown_tx.send(());
        task.await.unwrap().unwrap();
    }

    #[test]
    fn http_config_rejects_non_loopback_listener() {
        let cfg = ApiConfig {
            transport: "http".into(),
            listen: "0.0.0.0:7394".into(),
            bearer_token: Some("a".repeat(MIN_BEARER_TOKEN_BYTES)),
        };
        assert!(validate_http_config(&cfg)
            .unwrap_err()
            .contains("只允许回环地址"));
    }

    #[cfg(unix)]
    #[test]
    fn config_token_requires_private_unix_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("maild-api-perms-{suffix}.toml"));
        std::fs::write(&path, "token").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let cfg = ApiConfig {
            bearer_token: Some("a".repeat(MIN_BEARER_TOKEN_BYTES)),
            ..ApiConfig::default()
        };
        assert!(validate_config_file_security(&path, &cfg).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(validate_config_file_security(&path, &cfg).is_ok());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn api_config_is_service() {
        fn is_service<T: Service>() {}
        is_service::<ApiConfig>();
        is_service::<StoreConfig>();
        assert_eq!(ApiConfig::default().transport, "stdio");
        assert_eq!(ApiConfig::default().listen, DEFAULT_HTTP_LISTEN);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn menu_companion_stream_suppresses_noisy_events_coalesces_snapshots_and_reacts_to_rules_and_locale() {
        use maild_client::{Incoming, ServerNotification, StreamConnection};

        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        ctx.provide::<Store>(store.clone());
        ctx.provide::<crate::otp::OtpConfig>(Arc::new(crate::otp::OtpConfig::default()));
        let rules = crate::rules::RulesSettings::ephemeral(crate::rules::RulesConfig {
            show_sensitive: true,
            ..crate::rules::RulesConfig::default()
        });
        ctx.provide::<crate::rules::RulesSettings>(Arc::new(rules));
        let locale_dir = tempfile::tempdir().unwrap();
        ctx.provide::<LocalePreference>(Arc::new(LocalePreference::open_with_system(
            locale_dir.path().join("locale_preference.toml"),
            || vec!["zh-Hans".into()],
        )));
        let accounts = Arc::new(Accounts::with_entries(vec![
            (
                "acct-a".into(),
                ctx.alloc_realm(),
                crate::receive::Receive::new("acct-a"),
            ),
            (
                "acct-b".into(),
                ctx.alloc_realm(),
                crate::receive::Receive::new("acct-b"),
            ),
        ]));
        ctx.provide::<Accounts>(accounts);
        let _hub = MenuSummaryHub::mount(&ctx);

        store
            .upsert_folder("acct-a", "INBOX", "INBOX", Some(crate::folders::FolderRole::Inbox))
            .unwrap();
        store
            .upsert_folder(
                "acct-a",
                "Archive",
                "Archive",
                Some(crate::folders::FolderRole::Archive),
            )
            .unwrap();
        store
            .upsert_folder("acct-b", "INBOX", "INBOX", Some(crate::folders::FolderRole::Inbox))
            .unwrap();

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        store
            .insert_message(&MailMessage {
                account: "acct-a".into(),
                uid: "1".into(),
                folder: "INBOX".into(),
                folder_role: "inbox".into(),
                sender: "\"GitHub\" <noreply@github.com>".into(),
                subject: "GitHub 登录验证码".into(),
                body: "您的验证码是 482910，请勿泄露。".into(),
                received_at: now,
                sort_at: now,
                seen: false,
                ..Default::default()
            })
            .unwrap();
        store
            .insert_message(&MailMessage {
                account: "acct-b".into(),
                uid: "2".into(),
                folder: "INBOX".into(),
                folder_role: "inbox".into(),
                sender: "\"Billing\" <billing@example.test>".into(),
                subject: "Invoice".into(),
                body: "Your monthly invoice.".into(),
                received_at: now - 10,
                sort_at: now - 10,
                seen: false,
                ..Default::default()
            })
            .unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server_task = tokio::spawn(serve_with_shutdown(
            ctx.clone(),
            RequestOrigin::UnixSocket,
            BufReader::new(server_read),
            server_write,
            async move {
                let _ = shutdown_rx.await;
            },
        ));

        let mut conn = StreamConnection::from_stream(client_io);

        // 1. menuSubscribe 切换为 MenuCompanion 并返回首份完整快照。
        let initial = conn.menu_subscribe().await.unwrap();
        assert_eq!(initial.unread_count, 2);
        assert!(initial.show_sensitive);
        assert_eq!(initial.effective_locales, vec!["zh-Hans"]);
        assert_eq!(initial.messages.len(), 2);
        assert!(initial.recent_otp.is_none());
        assert!(initial.rev >= 1);
        assert!(
            serde_json::to_string(&initial).unwrap().len() <= crate::menu_summary::MAX_MENU_SNAPSHOT_BYTES
        );

        // 2. 发射全部应被抑制的高噪音事件 + 允许的 preferences/locale，验证只收到后者。
        ctx.emit::<MailFiltered>(MailMessage {
            account: "acct-a".into(),
            uid: "seen-noise".into(),
            folder: "INBOX".into(),
            sender: "noise@example.test".into(),
            subject: "noise".into(),
            body: "noise".into(),
            received_at: now,
            sort_at: now,
            seen: true,
            ..Default::default()
        });
        ctx.emit::<AccountState>(AccountStateInfo::plain(
            "acct-a",
            crate::events::AccountStateKind::Online,
        ));
        ctx.emit::<MailboxChanged>(MailboxChangedEvent {
            scope: "folder".into(),
            account: Some("acct-a".into()),
            folder: Some("INBOX".into()),
            rev: next_mailbox_rev(),
        });
        ctx.emit::<DraftStateChanged>(DraftStateEvent {
            id: "draft-1".into(),
            account: "acct-a".into(),
            version: 1,
            send_state: "sending".into(),
            sent_archive: None,
        });
        ctx.emit::<ProxyPreferenceChanged>(ProxyPreferenceEvent {
            config: maild_proxy::ProxyConfig::default(),
            has_password: false,
            effective_system: maild_proxy::SystemProxySnapshot::default(),
            persisted: false,
            generation: 1,
        });
        ctx.emit::<TranslationProvidersChanged>(maild_client::TranslationProvidersResult {
            providers: Vec::new(),
            generation: 1,
        });
        ctx.emit::<FrontendIntentQueued>(maild_brand::BUNDLED_FRONTEND_ID.into());
        ctx.emit::<LocalePreferenceChanged>(vec!["en-US".into()]);

        let Incoming::Notification(notif) =
            tokio::time::timeout(Duration::from_secs(2), conn.next_incoming())
                .await
                .expect("should receive locale notification")
                .unwrap()
        else {
            panic!("expected notification");
        };
        assert_eq!(
            notif.into_server_notification().unwrap(),
            ServerNotification::LocalePreference {
                effective: vec!["en-US".into()]
            }
        );

        // 3. 通过 setSettings 静音 acct-b（触发 RulesSettingsChanged）→ 立即推送更新后的 menu/snapshot。
        let mut received_during_rpc = Vec::new();
        conn.call(
            "setSettings",
            json!({ "rules": { "muted_accounts": ["acct-b"] } }),
            |n| received_during_rpc.push(n),
        )
        .await
        .unwrap();
        let snap_after_mute = loop {
            if let Some(n) = received_during_rpc.pop() {
                match n.into_server_notification().unwrap() {
                    ServerNotification::MenuSnapshot(s) if s.unread_count == 1 => break s,
                    ServerNotification::MenuSnapshot(_)
                    | ServerNotification::LocalePreference { .. } => continue,
                    other => panic!("unexpected notification in MenuCompanion mode: {other:?}"),
                }
            }
            let Incoming::Notification(n) =
                tokio::time::timeout(Duration::from_secs(2), conn.next_incoming())
                    .await
                    .expect("should push menu/snapshot after muting account")
                    .unwrap()
            else {
                panic!("expected notification");
            };
            match n.into_server_notification().unwrap() {
                ServerNotification::MenuSnapshot(s) if s.unread_count == 1 => break s,
                ServerNotification::MenuSnapshot(_)
                | ServerNotification::LocalePreference { .. } => continue,
                other => panic!("unexpected notification in MenuCompanion mode: {other:?}"),
            }
        };
        assert_eq!(snap_after_mute.unread_count, 1);
        assert_eq!(snap_after_mute.messages.len(), 1);
        assert_eq!(snap_after_mute.messages[0].account, "acct-a");
        assert!(snap_after_mute.rev > initial.rev);

        // 4. 切换 show_sensitive = false（触发 RulesSettingsChanged）→ 立即推送服务端脱敏后的 menu/snapshot。
        conn.call(
            "setSettings",
            json!({ "rules": { "show_sensitive": false } }),
            |n| received_during_rpc.push(n),
        )
        .await
        .unwrap();
        let snap_redacted = loop {
            if let Some(n) = received_during_rpc.pop() {
                match n.into_server_notification().unwrap() {
                    ServerNotification::MenuSnapshot(s) if !s.show_sensitive => break s,
                    ServerNotification::MenuSnapshot(_)
                    | ServerNotification::LocalePreference { .. } => continue,
                    other => panic!("unexpected notification in MenuCompanion mode: {other:?}"),
                }
            }
            let Incoming::Notification(n) =
                tokio::time::timeout(Duration::from_secs(2), conn.next_incoming())
                    .await
                    .expect("should push redacted menu/snapshot after show_sensitive=false")
                    .unwrap()
            else {
                panic!("expected notification");
            };
            match n.into_server_notification().unwrap() {
                ServerNotification::MenuSnapshot(s) if !s.show_sensitive => break s,
                ServerNotification::MenuSnapshot(_)
                | ServerNotification::LocalePreference { .. } => continue,
                other => panic!("unexpected notification in MenuCompanion mode: {other:?}"),
            }
        };
        assert!(!snap_redacted.show_sensitive);
        assert_eq!(snap_redacted.messages[0].sender_label, "");
        assert_eq!(snap_redacted.messages[0].subject, "");
        assert_eq!(snap_redacted.messages[0].account_label, "acct-a");

        // 5. 发射 OtpDetected → menu/snapshot 携带无明文指针，随后 getMenuOtpCode 按需取回明文。
        ctx.emit::<crate::events::OtpDetected>(crate::events::OtpHit {
            code: "482910".into(),
            from: "\"GitHub\" <noreply@github.com>".into(),
            subject: "GitHub 登录验证码".into(),
            account: "acct-a".into(),
            folder: "INBOX".into(),
            uid: "1".into(),
            detected_at: now,
        });
        let snap_with_otp = loop {
            let Incoming::Notification(n) =
                tokio::time::timeout(Duration::from_secs(2), conn.next_incoming())
                    .await
                    .expect("should push menu/snapshot after OtpDetected")
                    .unwrap()
            else {
                panic!("expected notification");
            };
            match n.into_server_notification().unwrap() {
                ServerNotification::MenuSnapshot(s) if s.recent_otp.is_some() => break s,
                ServerNotification::MenuSnapshot(_) => continue,
                other => panic!("unexpected notification in MenuCompanion mode: {other:?}"),
            }
        };
        let otp_ptr = snap_with_otp.recent_otp.as_ref().unwrap();
        assert_eq!(otp_ptr.account, "acct-a");
        assert_eq!(otp_ptr.folder, "INBOX");
        assert_eq!(otp_ptr.uid, "1");
        assert_eq!(otp_ptr.sender_label, "", "show_sensitive=false 时脱敏发件人");
        assert!(snap_with_otp.messages[0].has_otp);
        assert!(
            !serde_json::to_string(&snap_with_otp)
                .unwrap()
                .contains("482910"),
            "推送帧绝不得包含明文验证码"
        );

        let otp_result = conn.get_menu_otp_code("acct-a", "INBOX", "1").await.unwrap();
        assert_eq!(otp_result.code.as_deref(), Some("482910"));
        assert!(otp_result.expires_at.is_some());

        // 6. 突发多条新未读与 MailboxChanged 经 50ms 冷却窗口合并为最新快照。
        for uid in ["10", "11", "12"] {
            store
                .insert_message(&MailMessage {
                    account: "acct-a".into(),
                    uid: uid.into(),
                    folder: "INBOX".into(),
                    folder_role: "inbox".into(),
                    sender: "Burst <burst@example.test>".into(),
                    subject: format!("Burst {uid}"),
                    body: "burst".into(),
                    received_at: now + 5,
                    sort_at: now + 5,
                    seen: false,
                    ..Default::default()
                })
                .unwrap();
            emit_mailbox_changed(&ctx, "folder", Some("acct-a".into()), Some("INBOX".into()));
        }
        let snap_burst = loop {
            let Incoming::Notification(n) =
                tokio::time::timeout(Duration::from_secs(2), conn.next_incoming())
                    .await
                    .expect("should receive coalesced burst menu/snapshot")
                    .unwrap()
            else {
                panic!("expected notification");
            };
            match n.into_server_notification().unwrap() {
                ServerNotification::MenuSnapshot(s) if s.unread_count == 4 => break s,
                ServerNotification::MenuSnapshot(_) => continue,
                other => panic!("unexpected notification in MenuCompanion mode: {other:?}"),
            }
        };
        assert_eq!(snap_burst.unread_count, 4);

        drop(conn);
        let _ = shutdown_tx.send(());
        server_task.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn get_menu_otp_code_is_user_only_and_rejects_plugin_and_frontend_with_32016() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        ctx.provide::<Store>(store.clone());
        ctx.provide::<crate::otp::OtpConfig>(Arc::new(crate::otp::OtpConfig::default()));
        ctx.provide::<Accounts>(Arc::new(Accounts::with_entries(vec![(
            "acct-a".into(),
            ctx.alloc_realm(),
            crate::receive::Receive::new("acct-a"),
        )])));
        let _hub = MenuSummaryHub::mount(&ctx);

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        store
            .upsert_folder("acct-a", "INBOX", "INBOX", Some(crate::folders::FolderRole::Inbox))
            .unwrap();
        store
            .insert_message(&MailMessage {
                account: "acct-a".into(),
                uid: "7".into(),
                folder: "INBOX".into(),
                folder_role: "inbox".into(),
                sender: "Auth <auth@example.test>".into(),
                subject: "Login OTP".into(),
                body: "Your verification code is 739104.".into(),
                received_at: now,
                sort_at: now,
                seen: false,
                ..Default::default()
            })
            .unwrap();
        ctx.emit::<crate::events::OtpDetected>(crate::events::OtpHit {
            code: "739104".into(),
            from: "Auth <auth@example.test>".into(),
            subject: "Login OTP".into(),
            account: "acct-a".into(),
            folder: "INBOX".into(),
            uid: "7".into(),
            detected_at: now,
        });

        let req = request(
            "getMenuOtpCode",
            json!({ "account": "acct-a", "folder": "INBOX", "uid": "7" }),
            json!(1),
        );

        // Plugin 主体必须返回 -32016（UserOnly）。
        let mut plugin_session = SessionAuth::new(RequestOrigin::UnixSocket);
        plugin_session
            .principal
            .set(Principal::Plugin("org.example.plugin".into()));
        let plugin_resp =
            dispatch_with_session(&ctx, RequestOrigin::UnixSocket, &mut plugin_session, &req).await;
        assert_eq!(plugin_resp.error.unwrap().code, METHOD_NOT_PERMITTED);

        // Frontend 主体同样必须返回 -32016（UserOnly）。
        let mut frontend_session = SessionAuth::new(RequestOrigin::UnixSocket);
        frontend_session
            .principal
            .set(Principal::Frontend(maild_brand::BUNDLED_FRONTEND_ID.into()));
        let frontend_resp =
            dispatch_with_session(&ctx, RequestOrigin::UnixSocket, &mut frontend_session, &req)
                .await;
        assert_eq!(frontend_resp.error.unwrap().code, METHOD_NOT_PERMITTED);

        // User 主体成功按需重算并返回明文验证码与过期时间。
        let mut user_session = SessionAuth::new(RequestOrigin::UnixSocket);
        let user_resp =
            dispatch_with_session(&ctx, RequestOrigin::UnixSocket, &mut user_session, &req).await;
        let result = user_resp.result.expect("User principal should succeed");
        assert_eq!(result["code"], "739104");
        assert!(result["expires_at"].as_u64().is_some());

        // 非法参数（未知键、空字段）返回 -32602。
        for bad in [
            json!({ "account": "acct-a", "folder": "INBOX", "uid": "7", "extra": 1 }),
            json!({ "account": "", "folder": "INBOX", "uid": "7" }),
            json!({ "account": "acct-a", "folder": "", "uid": "7" }),
            json!({ "account": "acct-a", "folder": "INBOX", "uid": "" }),
        ] {
            let resp = dispatch_with_session(
                &ctx,
                RequestOrigin::UnixSocket,
                &mut user_session,
                &request("getMenuOtpCode", bad, json!(2)),
            )
            .await;
            assert_eq!(resp.error.unwrap().code, INVALID_PARAMS);
        }
    }

    fn unsub_test_message(
        account: &str,
        uid: &str,
        sender: &str,
        subject: &str,
        body: &str,
        received_at: u64,
    ) -> MailMessage {
        MailMessage {
            account: account.into(),
            uid: uid.into(),
            folder: "INBOX".into(),
            folder_role: "inbox".into(),
            sender: sender.into(),
            subject: subject.into(),
            body: body.into(),
            received_at,
            sort_at: received_at,
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn get_message_exposes_normalized_unsubscribe_view_with_priority_and_sender_history() {
        let store = Arc::new(Store::open("").unwrap());
        let mut m_one_click =
            unsub_test_message("acc", "1", "News <news@example.com>", "OneClick", "body", 100);
        m_one_click.unsubscribe = Some(crate::mime::UnsubscribeMeta {
            https_url: "https://unsub.example.com/u/1".into(),
            mailto_uri: "mailto:leave@example.com?subject=Stop%20Now&body=Bye".into(),
            one_click: true,
        });
        store.insert_message(&m_one_click).unwrap();

        let mut m_https = unsub_test_message("acc", "2", "news@example.com", "HttpsOnly", "body", 101);
        m_https.unsubscribe = Some(crate::mime::UnsubscribeMeta {
            https_url: "https://prefs.example.com/optout".into(),
            mailto_uri: "mailto:leave@example.com".into(),
            one_click: false,
        });
        store.insert_message(&m_https).unwrap();

        let mut m_mailto = unsub_test_message("acc", "3", "digest@list.org", "MailtoOnly", "body", 102);
        m_mailto.unsubscribe = Some(crate::mime::UnsubscribeMeta {
            https_url: String::new(),
            mailto_uri: "mailto:unsub@list.org?subject=Leave".into(),
            one_click: false,
        });
        store.insert_message(&m_mailto).unwrap();

        let m_plain = unsub_test_message("acc", "4", "friend@example.net", "Plain", "body", 103);
        store.insert_message(&m_plain).unwrap();

        let ctx = Context::new();
        ctx.provide::<Store>(Arc::clone(&store));

        // 1. one_click > https > mailto
        let r1 = dispatch(
            &ctx,
            &request("getMessage", json!({ "account": "acc", "folder": "INBOX", "uid": "1" }), json!(1)),
        )
        .await
        .result
        .expect("m1 ok");
        assert!(r1["message"].get("unsubscribe").is_none());
        assert_eq!(r1["unsubscribe"]["kind"], "one_click");
        assert_eq!(r1["unsubscribe"]["targetHost"], "unsub.example.com");
        assert_eq!(r1["unsubscribe"]["url"], "https://unsub.example.com/u/1");
        assert_eq!(r1["unsubscribe"]["mailto"]["to"], "leave@example.com");
        assert_eq!(r1["unsubscribe"]["mailto"]["subject"], "Stop Now");
        assert_eq!(r1["unsubscribe"]["mailto"]["body"], "Bye");
        assert_eq!(r1["unsubscribe"]["unsubscribedAt"], Value::Null);
        assert_eq!(r1["unsubscribe"]["senderUnsubscribedAt"], Value::Null);

        // 2. https > mailto when one_click == false
        let r2 = dispatch(
            &ctx,
            &request("getMessage", json!({ "account": "acc", "folder": "INBOX", "uid": "2" }), json!(2)),
        )
        .await
        .result
        .expect("m2 ok");
        assert_eq!(r2["unsubscribe"]["kind"], "https");
        assert_eq!(r2["unsubscribe"]["targetHost"], "prefs.example.com");
        assert_eq!(r2["unsubscribe"]["url"], "https://prefs.example.com/optout");

        // 3. mailto fallback when https_url is empty
        let r3 = dispatch(
            &ctx,
            &request("getMessage", json!({ "account": "acc", "folder": "INBOX", "uid": "3" }), json!(3)),
        )
        .await
        .result
        .expect("m3 ok");
        assert_eq!(r3["unsubscribe"]["kind"], "mailto");
        assert_eq!(r3["unsubscribe"]["targetHost"], "list.org");
        assert!(r3["unsubscribe"].get("url").is_none());
        assert_eq!(r3["unsubscribe"]["mailto"]["to"], "unsub@list.org");
        assert_eq!(r3["unsubscribe"]["mailto"]["subject"], "Leave");
        assert_eq!(r3["unsubscribe"]["mailto"]["body"], Value::Null);

        // 4. Plain message without List-Unsubscribe omits `unsubscribe`
        let r4 = dispatch(
            &ctx,
            &request("getMessage", json!({ "account": "acc", "folder": "INBOX", "uid": "4" }), json!(4)),
        )
        .await
        .result
        .expect("m4 ok");
        assert!(r4.get("unsubscribe").is_none());

        // 5. After recording manual unsubscribe on m1, m1 has unsubscribedAt + senderUnsubscribedAt,
        //    and m2 (same sender news@example.com) reflects senderUnsubscribedAt while its own unsubscribedAt stays null.
        let manual = dispatch(
            &ctx,
            &request(
                "unsubscribeMessage",
                json!({ "account": "acc", "folder": "INBOX", "uid": "1", "recordManual": true }),
                json!(5),
            ),
        )
        .await
        .result
        .expect("recordManual ok");
        let ts = manual["unsubscribedAt"].as_u64().expect("timestamp");
        assert_eq!(manual["ok"], true);
        assert_eq!(manual["mode"], "manual");

        let r1_after = dispatch(
            &ctx,
            &request("getMessage", json!({ "account": "acc", "folder": "INBOX", "uid": "1" }), json!(6)),
        )
        .await
        .result
        .unwrap();
        assert_eq!(r1_after["unsubscribe"]["unsubscribedAt"], ts);
        assert_eq!(r1_after["unsubscribe"]["senderUnsubscribedAt"], ts);

        let r2_after = dispatch(
            &ctx,
            &request("getMessage", json!({ "account": "acc", "folder": "INBOX", "uid": "2" }), json!(7)),
        )
        .await
        .result
        .unwrap();
        assert_eq!(r2_after["unsubscribe"]["unsubscribedAt"], Value::Null);
        assert_eq!(r2_after["unsubscribe"]["senderUnsubscribedAt"], ts);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unsubscribe_message_enforces_capability_rejects_unknown_fields_and_supports_record_manual() {
        let store = Arc::new(Store::open("").unwrap());
        let mut m_mailto =
            unsub_test_message("acc", "10", "Alerts <alerts@shop.example>", "Promo", "body", 200);
        m_mailto.unsubscribe = Some(crate::mime::UnsubscribeMeta {
            https_url: String::new(),
            mailto_uri: "mailto:leave@shop.example?subject=Stop".into(),
            one_click: false,
        });
        store.insert_message(&m_mailto).unwrap();

        let m_plain = unsub_test_message("acc", "11", "peer@shop.example", "Hi", "body", 201);
        store.insert_message(&m_plain).unwrap();

        let ctx = Context::new();
        ctx.provide::<Store>(Arc::clone(&store));

        let mailbox_events: Arc<std::sync::Mutex<Vec<MailboxChangedEvent>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let events_sink = Arc::clone(&mailbox_events);
        let _listener = ctx.on_emit::<MailboxChanged>(move |ev| {
            events_sink.lock().unwrap().push(ev);
        });

        // 1. Plugin & Frontend principals without `mailbox_write` receive -32016 (METHOD_NOT_PERMITTED).
        let req = request(
            "unsubscribeMessage",
            json!({ "account": "acc", "folder": "INBOX", "uid": "10", "recordManual": true }),
            json!(1),
        );
        let mut plugin_session = SessionAuth::new(RequestOrigin::UnixSocket);
        plugin_session
            .principal
            .set(Principal::Plugin("org.example.reader".into()));
        let plugin_resp =
            dispatch_with_session(&ctx, RequestOrigin::UnixSocket, &mut plugin_session, &req).await;
        assert_eq!(plugin_resp.error.unwrap().code, METHOD_NOT_PERMITTED);

        let mut frontend_session = SessionAuth::new(RequestOrigin::UnixSocket);
        frontend_session
            .principal
            .set(Principal::Frontend("org.example.readonly-ui".into()));
        let frontend_resp =
            dispatch_with_session(&ctx, RequestOrigin::UnixSocket, &mut frontend_session, &req)
                .await;
        assert_eq!(frontend_resp.error.unwrap().code, METHOD_NOT_PERMITTED);

        // 2. Reject caller-supplied unknown fields (especially `url` / `https_url` / `target`!).
        for bad_params in [
            json!({ "account": "acc", "folder": "INBOX", "uid": "10", "url": "https://evil.example.com/u" }),
            json!({ "account": "acc", "folder": "INBOX", "uid": "10", "https_url": "https://evil.example.com/u" }),
            json!({ "account": "acc", "folder": "INBOX", "uid": "10", "recordManual": "yes" }),
            json!({ "account": "acc", "uid": "10" }),
            json!({ "account": "", "folder": "INBOX", "uid": "10" }),
        ] {
            let resp = dispatch(&ctx, &request("unsubscribeMessage", bad_params, json!(2))).await;
            assert_eq!(resp.error.unwrap().code, INVALID_PARAMS);
        }

        // 3. Non-existent message -> MESSAGE_NOT_FOUND (-32002).
        let missing = dispatch(
            &ctx,
            &request(
                "unsubscribeMessage",
                json!({ "account": "acc", "folder": "INBOX", "uid": "999" }),
                json!(3),
            ),
        )
        .await;
        assert_eq!(missing.error.unwrap().code, MESSAGE_NOT_FOUND);

        // 4. `recordManual: true` on message without unsubscribe metadata -> INVALID_PARAMS.
        let no_meta = dispatch(
            &ctx,
            &request(
                "unsubscribeMessage",
                json!({ "account": "acc", "folder": "INBOX", "uid": "11", "recordManual": true }),
                json!(4),
            ),
        )
        .await;
        let err = no_meta.error.unwrap();
        assert_eq!(err.code, INVALID_PARAMS);
        assert_eq!(err.data.unwrap()["reason"], "no_unsubscribe_metadata");

        // 5. One-click on mailto-only message -> INVALID_PARAMS (`one_click_unsupported`).
        let unsupported = dispatch(
            &ctx,
            &request(
                "unsubscribeMessage",
                json!({ "account": "acc", "folder": "INBOX", "uid": "10" }),
                json!(5),
            ),
        )
        .await;
        let err = unsupported.error.unwrap();
        assert_eq!(err.code, INVALID_PARAMS);
        assert_eq!(err.data.unwrap()["reason"], "one_click_unsupported");

        // 6. `recordManual: true` on mailto-only message persists unsubscribed_at + history & emits MailboxChanged.
        let manual = dispatch(&ctx, &req).await.result.expect("manual ok");
        let ts = manual["unsubscribedAt"].as_u64().unwrap();
        assert_eq!(manual["ok"], true);
        assert_eq!(manual["mode"], "manual");
        assert_eq!(manual["targetHost"], "shop.example");
        assert_eq!(
            store
                .lookup_unsubscribe_target("acc", "INBOX", "10")
                .unwrap()
                .unwrap()
                .unsubscribed_at,
            Some(ts)
        );
        assert_eq!(
            store
                .unsubscribed_sender_at("acc", "alerts@shop.example")
                .unwrap(),
            Some(ts)
        );
        let events = mailbox_events.lock().unwrap().clone();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].scope, "folder");
        assert_eq!(events[0].account.as_deref(), Some("acc"));
        assert_eq!(events[0].folder.as_deref(), Some("INBOX"));
    }

    #[tokio::test]
    async fn unsubscribe_message_one_click_executes_persists_dedups_and_surfaces_structured_failures() {
        use crate::unsubscribe::test_support::{spawn_https_server, TestTlsMaterial};
        use crate::unsubscribe::{UnsubscribeExecutor, UnsubscribeTestOverrides};
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        let tls = TestTlsMaterial::new(&["unsub.example.com"]);
        let slow_hits = Arc::new(AtomicUsize::new(0));
        let slow_hits_clone = Arc::clone(&slow_hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = tls.acceptor.clone();
        let slow_server = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                let hits = Arc::clone(&slow_hits_clone);
                tokio::spawn(async move {
                    let Ok(mut stream) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let resp: &[u8] = match path {
                        "/ok" => {
                            hits.fetch_add(1, AtomicOrdering::SeqCst);
                            tokio::time::sleep(Duration::from_millis(120)).await;
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        }
                        "/r302" => {
                            b"HTTP/1.1 302 Found\r\nLocation: /ok\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        }
                        "/err500" => {
                            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 15\r\nConnection: close\r\n\r\nPRIVATE_HTML_DB"
                        }
                        _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    };
                    let _ = stream.write_all(resp).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let store = Arc::new(Store::open("").unwrap());
        let insert_one_click = |uid: &str, sender: &str, path: &str| {
            let mut m = unsub_test_message("acc", uid, sender, "Subj", "body", 300);
            m.unsubscribe = Some(crate::mime::UnsubscribeMeta {
                https_url: format!("https://unsub.example.com:{}{}", addr.port(), path),
                mailto_uri: String::new(),
                one_click: true,
            });
            store.insert_message(&m).unwrap();
        };
        insert_one_click("1", "Weekly <weekly@example.com>", "/ok");
        insert_one_click("2", "Redir <redir@example.com>", "/r302");
        insert_one_click("3", "Fail <fail@example.com>", "/err500");

        let ctx = Context::new();
        ctx.provide::<Store>(Arc::clone(&store));
        ctx.provide::<UnsubscribeExecutor>(Arc::new(UnsubscribeExecutor::with_test_overrides(
            UnsubscribeTestOverrides {
                extra_root_ca_der: Some(tls.ca_der.clone()),
                connect_host_override: Some("127.0.0.1".to_string()),
                addr_policy_override: Some(None),
                timeout_override: Some(Duration::from_secs(5)),
            },
        )));

        let mailbox_events: Arc<std::sync::Mutex<Vec<MailboxChangedEvent>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let events_sink = Arc::clone(&mailbox_events);
        let _listener = ctx.on_emit::<MailboxChanged>(move |ev| {
            events_sink.lock().unwrap().push(ev);
        });

        // 1. Concurrent calls for the same message coalesce into 1 HTTP POST + 1 MailboxChanged + identical unsubscribedAt.
        let req1 = request(
            "unsubscribeMessage",
            json!({ "account": "acc", "folder": "INBOX", "uid": "1" }),
            json!(10),
        );
        let req2 = request(
            "unsubscribeMessage",
            json!({ "account": "acc", "folder": "INBOX", "uid": "1" }),
            json!(11),
        );
        let (r1, r2) = tokio::join!(dispatch(&ctx, &req1), dispatch(&ctx, &req2));
        let res1 = r1.result.expect("call 1 ok");
        let res2 = r2.result.expect("call 2 ok");
        assert_eq!(res1["ok"], true);
        assert_eq!(res1["mode"], "one_click");
        assert_eq!(res1["targetHost"], "unsub.example.com");
        assert_eq!(res1["unsubscribedAt"], res2["unsubscribedAt"]);
        assert_eq!(slow_hits.load(AtomicOrdering::SeqCst), 1);
        let ts = res1["unsubscribedAt"].as_u64().unwrap();
        assert_eq!(
            store
                .lookup_unsubscribe_target("acc", "INBOX", "1")
                .unwrap()
                .unwrap()
                .unsubscribed_at,
            Some(ts)
        );
        assert_eq!(
            store
                .unsubscribed_sender_at("acc", "weekly@example.com")
                .unwrap(),
            Some(ts)
        );
        assert_eq!(mailbox_events.lock().unwrap().len(), 1);

        // 2. 302 redirect -> structured `redirect_requires_browser`, no DB write, no MailboxChanged.
        let r302 = dispatch(
            &ctx,
            &request(
                "unsubscribeMessage",
                json!({ "account": "acc", "folder": "INBOX", "uid": "2" }),
                json!(12),
            ),
        )
        .await
        .result
        .expect("structured failure result");
        assert_eq!(r302["ok"], false);
        assert_eq!(r302["mode"], "one_click");
        assert_eq!(r302["reason"], "redirect_requires_browser");
        assert_eq!(
            store
                .lookup_unsubscribe_target("acc", "INBOX", "2")
                .unwrap()
                .unwrap()
                .unsubscribed_at,
            None
        );
        assert_eq!(mailbox_events.lock().unwrap().len(), 1);

        // 3. 500 -> structured `http_status` with numeric code only (zero remote body leak).
        let r500 = dispatch(
            &ctx,
            &request(
                "unsubscribeMessage",
                json!({ "account": "acc", "folder": "INBOX", "uid": "3" }),
                json!(13),
            ),
        )
        .await
        .result
        .expect("structured failure result");
        assert_eq!(r500["ok"], false);
        assert_eq!(r500["reason"], "http_status");
        assert_eq!(r500["httpStatus"], 500);
        assert!(!r500.to_string().contains("PRIVATE_HTML_DB"));
        assert_eq!(mailbox_events.lock().unwrap().len(), 1);

        // 4. SSRF blocked (production addr_policy blocks loopback dial) -> `ssrf_blocked`.
        let ssrf_ctx = Context::new();
        ssrf_ctx.provide::<Store>(Arc::clone(&store));
        ssrf_ctx.provide::<UnsubscribeExecutor>(Arc::new(UnsubscribeExecutor::with_test_overrides(
            UnsubscribeTestOverrides {
                extra_root_ca_der: Some(tls.ca_der),
                connect_host_override: Some("127.0.0.1".to_string()),
                addr_policy_override: None, // production is_public_ip
                timeout_override: Some(Duration::from_secs(5)),
            },
        )));
        let (unused_addr, _rec, unused_server) = spawn_https_server(tls.acceptor, |_| Vec::new()).await;
        let mut m_ssrf = unsub_test_message("acc", "4", "ssrf@example.com", "S", "b", 301);
        m_ssrf.unsubscribe = Some(crate::mime::UnsubscribeMeta {
            https_url: format!("https://rebind.example.com:{}/u", unused_addr.port()),
            mailto_uri: String::new(),
            one_click: true,
        });
        store.insert_message(&m_ssrf).unwrap();

        let rssrf = dispatch(
            &ssrf_ctx,
            &request(
                "unsubscribeMessage",
                json!({ "account": "acc", "folder": "INBOX", "uid": "4" }),
                json!(14),
            ),
        )
        .await
        .result
        .expect("structured ssrf result");
        assert_eq!(rssrf["ok"], false);
        assert_eq!(rssrf["reason"], "ssrf_blocked");

        slow_server.abort();
        unused_server.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn declutter_and_inbox_rules_rpcs_roundtrip_conflict_backfill_and_capabilities() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        store
            .upsert_folder("with_arch", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        store
            .upsert_folder("with_arch", "Archive", "Archive", Some(FolderRole::Archive))
            .unwrap();
        store
            .upsert_folder("no_arch", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        ctx.provide::<Store>(Arc::clone(&store));
        ctx.provide::<InboxRulesService>(Arc::new(InboxRulesService::open(
            dir.path().join(crate::inbox_rules::INBOX_RULES_FILE),
        )));

        let changed = Arc::new(std::sync::Mutex::new(Vec::<MailboxChangedEvent>::new()));
        let changed_c = Arc::clone(&changed);
        let _chg = ctx.on_emit::<MailboxChanged>(move |ev| changed_c.lock().unwrap().push(ev));

        // 准备线程消息（含 2 封同线程收件箱邮件）与无归档账户消息。
        store
            .insert_message(&MailMessage {
                account: "with_arch".into(),
                folder: "INBOX".into(),
                uid: "1".into(),
                sender: "news@shop.test".into(),
                subject: "Deal 1".into(),
                message_id: "t1@shop.test".into(),
                received_at: 1_700_000_001,
                sort_at: 1_700_000_001,
                ..Default::default()
            })
            .unwrap();
        store
            .insert_message(&MailMessage {
                account: "with_arch".into(),
                folder: "INBOX".into(),
                uid: "2".into(),
                sender: "news@shop.test".into(),
                subject: "Re: Deal 1".into(),
                message_id: "t2@shop.test".into(),
                in_reply_to: "t1@shop.test".into(),
                received_at: 1_700_000_002,
                sort_at: 1_700_000_002,
                ..Default::default()
            })
            .unwrap();
        store
            .insert_message(&MailMessage {
                account: "no_arch".into(),
                folder: "INBOX".into(),
                uid: "10".into(),
                sender: "alerts@shop.test".into(),
                subject: "Alert".into(),
                message_id: "n10@shop.test".into(),
                received_at: 1_700_000_010,
                sort_at: 1_700_000_010,
                ..Default::default()
            })
            .unwrap();

        // 1. getInboxRules / setInboxRules 往返与乐观并发冲突。
        let r0 = dispatch(&ctx, &request("getInboxRules", json!({}), json!(1)))
            .await
            .result
            .expect("getInboxRules ok");
        assert_eq!(r0["revision"], 0);
        assert_eq!(r0["rules"], json!([]));
        assert_eq!(r0["persisted"], true);

        let rule_json = json!({
            "id": "archive_shop",
            "enabled": true,
            "account": "with_arch",
            "match_kind": "domain",
            "pattern": "shop.test",
            "action": { "type": "archive" }
        });

        let conflict = dispatch(
            &ctx,
            &request(
                "setInboxRules",
                json!({ "rules": [rule_json.clone()], "expectedRevision": 9 }),
                json!(2),
            ),
        )
        .await
        .error
        .expect("wrong expectedRevision must conflict");
        assert_eq!(conflict.code, ACCOUNT_CONFLICT);
        assert_eq!(conflict.data.as_ref().unwrap()["reason"], "conflict");
        assert_eq!(conflict.data.as_ref().unwrap()["currentRevision"], 0);

        let r1 = dispatch(
            &ctx,
            &request(
                "setInboxRules",
                json!({ "rules": [rule_json.clone()], "expectedRevision": 0 }),
                json!(3),
            ),
        )
        .await
        .result
        .expect("setInboxRules ok");
        assert_eq!(r1["revision"], 1);
        assert_eq!(r1["rules"].as_array().unwrap().len(), 1);

        // 非法规则（裸 TLD）返回 -32602。
        let bad_rule = dispatch(
            &ctx,
            &request(
                "setInboxRules",
                json!({
                    "rules": [{
                        "id": "bad",
                        "enabled": true,
                        "match_kind": "domain",
                        "pattern": "com",
                        "action": { "type": "archive" }
                    }]
                }),
                json!(4),
            ),
        )
        .await
        .error
        .expect("bare TLD must fail");
        assert_eq!(bad_rule.code, INVALID_PARAMS);

        // 2. previewInboxRuleBackfill & applyInboxRuleBackfill。
        let prev = dispatch(
            &ctx,
            &request(
                "previewInboxRuleBackfill",
                json!({ "rule": rule_json.clone() }),
                json!(5),
            ),
        )
        .await
        .result
        .expect("preview ok");
        assert_eq!(prev["matched"], 2);
        assert_eq!(prev["cap"], 500);
        assert_eq!(prev["truncated"], false);

        changed.lock().unwrap().clear();
        let applied = dispatch(
            &ctx,
            &request(
                "applyInboxRuleBackfill",
                json!({
                    "rule": {
                        "id": "mr_no_arch",
                        "enabled": true,
                        "account": "no_arch",
                        "match_kind": "domain",
                        "pattern": "shop.test",
                        "action": { "type": "archive" }
                    }
                }),
                json!(6),
            ),
        )
        .await
        .result
        .expect("apply without archive should degrade safely");
        assert_eq!(applied["matched"], 1);
        assert_eq!(applied["queued"], 0);
        assert_eq!(applied["archiveUnavailable"], true);

        // 3. setThreadMuted（有归档文件夹 -> 归档同线程 2 封收件箱邮件并广播 MailboxChanged）。
        changed.lock().unwrap().clear();
        let muted_ok = dispatch(
            &ctx,
            &request(
                "setThreadMuted",
                json!({
                    "account": "with_arch",
                    "folder": "INBOX",
                    "uid": "1",
                    "muted": true
                }),
                json!(7),
            ),
        )
        .await
        .result
        .expect("setThreadMuted with archive ok");
        assert_eq!(muted_ok["ok"], true);
        assert_eq!(muted_ok["muted"], true);
        assert_eq!(muted_ok["archived"], 2);
        assert_eq!(muted_ok["archiveUnavailable"], false);
        assert!(changed
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.scope == "account" && e.account.as_deref() == Some("with_arch")));

        // setThreadMuted（archiveExisting: false -> 仅静音不归档，即使存在归档文件夹）。
        store
            .insert_message(&MailMessage {
                account: "with_arch".into(),
                folder: "INBOX".into(),
                uid: "3".into(),
                sender: "keep@shop.test".into(),
                subject: "Keep in inbox".into(),
                message_id: "t3@shop.test".into(),
                received_at: 1_700_000_003,
                sort_at: 1_700_000_003,
                ..Default::default()
            })
            .unwrap();
        let muted_no_move = dispatch(
            &ctx,
            &request(
                "setThreadMuted",
                json!({
                    "account": "with_arch",
                    "folder": "INBOX",
                    "uid": "3",
                    "muted": true,
                    "archiveExisting": false
                }),
                json!(70),
            ),
        )
        .await
        .result
        .expect("setThreadMuted archiveExisting=false ok");
        assert_eq!(muted_no_move["archived"], 0);
        assert_eq!(muted_no_move["archiveUnavailable"], false);
        assert!(store.is_thread_muted("with_arch", "INBOX", "3").unwrap());

        // setThreadMuted（无归档文件夹 -> archiveUnavailable = true、0 pending_ops，不删不造）。
        let muted_no_arch = dispatch(
            &ctx,
            &request(
                "setThreadMuted",
                json!({
                    "account": "no_arch",
                    "folder": "INBOX",
                    "uid": "10",
                    "muted": true
                }),
                json!(8),
            ),
        )
        .await
        .result
        .expect("setThreadMuted without archive ok");
        assert_eq!(muted_no_arch["archived"], 0);
        assert_eq!(muted_no_arch["archiveUnavailable"], true);
        assert!(store.list_pending_ops(Some("no_arch"), false, 100).unwrap().is_empty());
        assert!(store.is_thread_muted("no_arch", "INBOX", "10").unwrap());

        // 取消静音。
        let unmuted = dispatch(
            &ctx,
            &request(
                "setThreadMuted",
                json!({
                    "account": "no_arch",
                    "folder": "INBOX",
                    "uid": "10",
                    "muted": false
                }),
                json!(9),
            ),
        )
        .await
        .result
        .expect("unmute ok");
        assert_eq!(unmuted["muted"], false);
        assert_eq!(unmuted["changed"], true);
        assert!(!store.is_thread_muted("no_arch", "INBOX", "10").unwrap());

        // 不存在的消息返回 MESSAGE_NOT_FOUND。
        let not_found = dispatch(
            &ctx,
            &request(
                "setThreadMuted",
                json!({
                    "account": "no_arch",
                    "folder": "INBOX",
                    "uid": "999",
                    "muted": true
                }),
                json!(10),
            ),
        )
        .await
        .error
        .expect("missing message must fail");
        assert_eq!(not_found.code, MESSAGE_NOT_FOUND);

        // 4. Capability 强制门控：未持对应 capability 的插件主体一律返回 -32016（METHOD_NOT_PERMITTED）。
        let mut plugin_session = SessionAuth::new(RequestOrigin::UnixSocket);
        plugin_session
            .principal
            .set(Principal::Plugin("org.example.unprivileged".into()));
        for (method, params) in [
            ("getInboxRules", json!({})),
            ("setInboxRules", json!({ "rules": [] })),
            ("previewInboxRuleBackfill", json!({ "rule": rule_json.clone() })),
            ("applyInboxRuleBackfill", json!({ "rule": rule_json })),
            (
                "setThreadMuted",
                json!({ "account": "no_arch", "folder": "INBOX", "uid": "10", "muted": true }),
            ),
        ] {
            let resp = dispatch_with_session(
                &ctx,
                RequestOrigin::UnixSocket,
                &mut plugin_session,
                &request(method, params, json!(11)),
            )
            .await;
            assert_eq!(
                resp.error.expect("must deny unprivileged plugin").code,
                METHOD_NOT_PERMITTED,
                "method {method} must enforce capability"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn get_message_exposes_top_level_thread_muted_without_changing_mail_message_wire_json() {
        let store = Arc::new(Store::open("").unwrap());
        store
            .upsert_folder("acc", "INBOX", "INBOX", Some(crate::folders::FolderRole::Inbox))
            .unwrap();
        let mut msg = unsub_test_message("acc", "1", "alice@example.test", "Hello", "body", 100);
        msg.message_id = "<root@example.test>".into();
        store.insert_message(&msg).unwrap();

        let ctx = Context::new();
        ctx.provide(store);

        let before = dispatch(
            &ctx,
            &request(
                "getMessage",
                json!({ "account": "acc", "folder": "INBOX", "uid": "1" }),
                json!(1),
            ),
        )
        .await
        .result
        .expect("getMessage before mute");
        assert_eq!(before["thread_muted"], json!(false));
        assert!(
            before["message"].get("thread_muted").is_none(),
            "MailMessage wire JSON must remain unchanged"
        );

        dispatch(
            &ctx,
            &request(
                "setThreadMuted",
                json!({
                    "account": "acc",
                    "folder": "INBOX",
                    "uid": "1",
                    "muted": true,
                    "archiveExisting": false,
                }),
                json!(2),
            ),
        )
        .await
        .result
        .expect("setThreadMuted ok");

        let muted = dispatch(
            &ctx,
            &request(
                "getMessage",
                json!({ "account": "acc", "folder": "INBOX", "uid": "1" }),
                json!(3),
            ),
        )
        .await
        .result
        .expect("getMessage after mute");
        assert_eq!(muted["thread_muted"], json!(true));
        assert!(muted["message"].get("thread_muted").is_none());

        dispatch(
            &ctx,
            &request(
                "setThreadMuted",
                json!({
                    "account": "acc",
                    "folder": "INBOX",
                    "uid": "1",
                    "muted": false,
                }),
                json!(4),
            ),
        )
        .await
        .result
        .expect("unmute ok");

        let after = dispatch(
            &ctx,
            &request(
                "getMessage",
                json!({ "account": "acc", "folder": "INBOX", "uid": "1" }),
                json!(5),
            ),
        )
        .await
        .result
        .expect("getMessage after unmute");
        assert_eq!(after["thread_muted"], json!(false));
        assert!(after["message"].get("thread_muted").is_none());
    }

    fn write_test_frontend_manifest(
        root: &std::path::Path,
        id: &str,
        capabilities: &[&str],
        permissions: &[&str],
    ) {
        let package = root.join(id);
        std::fs::create_dir_all(&package).unwrap();
        let caps_toml = capabilities
            .iter()
            .map(|c| format!("\"{c}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let perms_toml = permissions
            .iter()
            .map(|p| format!("\"{p}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let manifest_path = package.join("frontend.toml");
        std::fs::write(
            &manifest_path,
            format!(
                "schema_version = 2\n\
                 protocol_version = 1\n\
                 id = \"{id}\"\n\
                 name = \"Test {id}\"\n\
                 version = \"0.1.0\"\n\
                 lifecycle = \"independent\"\n\
                 capabilities = [{caps_toml}]\n\
                 permissions = [{perms_toml}]\n"
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&package, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::set_permissions(&manifest_path, std::fs::Permissions::from_mode(0o600))
                .unwrap();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn get_bootstrap_snapshot_matches_individual_rpcs_and_preserves_open_intent() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bootstrap.sqlite3");
        let store = Arc::new(Store::open(db_path.to_str().unwrap()).unwrap());

        for acc in ["acc1", "acc2"] {
            store
                .upsert_folder(acc, "INBOX", "INBOX", Some(crate::folders::FolderRole::Inbox))
                .unwrap();
            store
                .upsert_folder(acc, "Sent", "Sent", Some(crate::folders::FolderRole::Sent))
                .unwrap();
        }
        for i in 1..=6u64 {
            let acc = if i % 2 == 0 { "acc1" } else { "acc2" };
            let mut msg = unsub_test_message(
                acc,
                &format!("u{i}"),
                &format!("sender{i}@example.test"),
                &format!("Subject {i}"),
                &format!("Body {i}"),
                1_700_000_000 + i,
            );
            msg.message_id = format!("boot-{i}@example.test");
            msg.seen = i % 3 == 0;
            store.insert_message(&msg).unwrap();
        }
        store
            .mute_thread("acc1", "INBOX", "u6", 1_700_000_999)
            .unwrap();
        store
            .create_draft(
                "draft-1",
                "acc1",
                &crate::drafts::DraftPatch {
                    subject: Some("Draft 1".into()),
                    ..Default::default()
                },
                100,
            )
            .unwrap();
        store
            .create_draft(
                "draft-2",
                "acc2",
                &crate::drafts::DraftPatch {
                    subject: Some("Draft 2".into()),
                    ..Default::default()
                },
                101,
            )
            .unwrap();

        let ctx = Context::new();
        ctx.provide::<Store>(Arc::clone(&store));
        ctx.provide::<Accounts>(Arc::new(Accounts::with_entries(vec![
            ("acc1".into(), ctx.alloc_realm(), crate::receive::Receive::new("acc1")),
            ("acc2".into(), ctx.alloc_realm(), crate::receive::Receive::new("acc2")),
        ])));
        mount_account_manager(&ctx);

        let locale_service = Arc::new(LocalePreference::open_with_system(
            dir.path().join("locale_preference.toml"),
            || vec!["en-US".into(), "zh-Hans".into()],
        ));
        ctx.provide::<LocalePreference>(locale_service);

        let reading_policy = Arc::new(ReadingPolicy::open(dir.path().join("reading_policy.toml")));
        reading_policy
            .apply(
                &PolicyPatch {
                    remote_content: Some(crate::reading_policy::RemoteContent::Block),
                    trust: vec!["trusted@example.test".into()],
                    untrust: Vec::new(),
                },
                1_700_000_500,
            )
            .unwrap();
        ctx.provide::<ReadingPolicy>(reading_policy);

        // 装配代理服务并写入密码，验证 getBootstrapSnapshot 绝不暴露代理密码且拒收 include_secret。
        let proxy_service = Arc::new(ProxyService::open_with_system(
            dir.path().join("proxy.toml"),
            maild_proxy::SystemProxySnapshot::default,
        ));
        proxy_service
            .set(&ProxyConfigUpdate {
                mode: maild_proxy::ProxyMode::Custom,
                custom: Some(crate::proxy_preference::CustomProxyUpdate {
                    protocol: maild_proxy::ProxyProtocol::Http,
                    host: "127.0.0.1".into(),
                    port: 8888,
                    username: Some("proxy-user".into()),
                    password: Some("TOP-SECRET-PROXY-PASS".into()),
                    clear_password: false,
                    bypass: Vec::new(),
                }),
                clear_password: false,
            })
            .unwrap();
        ctx.provide::<ProxyService>(proxy_service);

        ctx.provide::<crate::external::ExternalPluginManager>(Arc::new(
            crate::external::ExternalPluginManager::empty(),
        ));
        ctx.provide::<crate::translation_provider::TranslationProviderRegistry>(
            crate::translation_provider::TranslationProviderRegistry::new(),
        );

        let fe_root = dir.path().join("frontends");
        std::fs::create_dir_all(&fe_root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&fe_root, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        write_test_frontend_manifest(
            &fe_root,
            "test.studio",
            &["inbox", "message", "compose", "settings"],
            &["drafts_read", "accounts_manage", "plugins_manage"],
        );
        let broker = Arc::new(
            crate::frontend::FrontendBroker::with_install_root(
                &crate::frontend::FrontendConfig {
                    default: "test.studio".into(),
                },
                Some(&fe_root),
            )
            .unwrap(),
        );
        let queued_intent = maild_client::OpenIntent::Message {
            account: "acc1".into(),
            folder: Some("INBOX".into()),
            uid: "u6".into(),
        };
        broker
            .open_for(Some("test.studio"), queued_intent.clone())
            .unwrap();
        ctx.provide::<crate::frontend::FrontendBroker>(broker);

        // 1. 直接序列化路径（零 Value DOM）输出合法 JSON-RPC 帧并反序列化为 maild_client::BootstrapSnapshotResult。
        let mut user_session = SessionAuth::new(RequestOrigin::UnixSocket);
        let snap_req = request(
            "getBootstrapSnapshot",
            json!({ "includeTranslationProviders": true }),
            json!("boot-1"),
        );
        let direct_line = dispatch_response_with_session(
            &ctx,
            RequestOrigin::UnixSocket,
            &mut user_session,
            &snap_req,
        )
        .await
        .into_line();
        assert!(
            !direct_line.contains("TOP-SECRET-PROXY-PASS"),
            "getBootstrapSnapshot must never leak proxy secrets"
        );
        let envelope: Value = serde_json::from_str(&direct_line).unwrap();
        assert_eq!(envelope["jsonrpc"], "2.0");
        assert_eq!(envelope["id"], "boot-1");
        let snap_val = envelope["result"].clone();
        let typed_snap: maild_client::BootstrapSnapshotResult =
            serde_json::from_value(snap_val.clone()).unwrap();

        // 2. 逐项对账各独立只读 RPC：确保 100% 字段与数值一致。
        let expected_agent = dispatch(&ctx, &request("getAgentInfo", json!({}), json!(1)))
            .await
            .result
            .unwrap();
        let expected_locale =
            dispatch(&ctx, &request("getLocalePreference", json!({}), json!(2)))
                .await
                .result
                .unwrap();
        let expected_policy = dispatch(&ctx, &request("getReadingPolicy", json!({}), json!(3)))
            .await
            .result
            .unwrap();
        let expected_accounts = dispatch(&ctx, &request("listAccounts", json!({}), json!(4)))
            .await
            .result
            .unwrap();
        let expected_profiles =
            dispatch(&ctx, &request("listAccountProfiles", json!({}), json!(5)))
                .await
                .result
                .unwrap();
        let expected_folders = dispatch(&ctx, &request("listFolders", json!({}), json!(6)))
            .await
            .result
            .unwrap();
        let expected_inbox = dispatch(
            &ctx,
            &request(
                "listMessageSummaries",
                json!({ "role": "inbox", "limit": 50 }),
                json!(7),
            ),
        )
        .await
        .result
        .unwrap();
        let expected_drafts = dispatch(&ctx, &request("listDrafts", json!({}), json!(8)))
            .await
            .result
            .unwrap();
        let expected_tr = dispatch(
            &ctx,
            &request("listTranslationProviders", json!({}), json!(9)),
        )
        .await
        .result
        .unwrap();

        assert_eq!(snap_val["agentInfo"], expected_agent);
        assert_eq!(snap_val["locale"], expected_locale);
        assert_eq!(snap_val["locale"]["preference"]["mode"], "system");
        assert_eq!(snap_val["locale"]["effective"], json!(["en-US", "zh-Hans"]));
        assert_eq!(snap_val["readingPolicy"], expected_policy);
        assert_eq!(snap_val["accounts"], expected_accounts["accounts"]);
        assert_eq!(snap_val["profiles"], expected_profiles["profiles"]);
        assert_eq!(snap_val["folders"], expected_folders["folders"]);
        assert_eq!(snap_val["inbox"], expected_inbox);
        assert_eq!(snap_val["draftCount"], expected_drafts["total"]);
        assert_eq!(snap_val["draftCount"], json!(2));
        assert_eq!(snap_val["translationProviders"], expected_tr);
        assert_eq!(typed_snap.draft_count, Some(2));
        assert_eq!(typed_snap.inbox.as_ref().unwrap().messages.len(), 6);
        assert!(typed_snap.inbox.as_ref().unwrap().messages[0].thread_muted);

        // 3. OpenIntent 严禁被 getBootstrapSnapshot 消费：随后的 claimNextOpenIntent 仍须完整取回。
        let claimed = dispatch(
            &ctx,
            &request(
                "claimNextOpenIntent",
                json!({ "frontend": "test.studio" }),
                json!(10),
            ),
        )
        .await
        .result
        .unwrap();
        let claimed_result: maild_client::OpenIntentResult =
            serde_json::from_value(claimed).unwrap();
        assert_eq!(claimed_result.intent, Some(queued_intent));

        // 4. 严禁接受 include_secret / includeSecret 或任何未知字段。
        for bad_params in [
            json!({ "include_secret": true }),
            json!({ "includeSecret": true }),
            json!({ "unknownField": 1 }),
            json!({ "account": "acc1", "accounts": ["acc1"] }),
        ] {
            let err = dispatch_with_session(
                &ctx,
                RequestOrigin::UnixSocket,
                &mut user_session,
                &request("getBootstrapSnapshot", bad_params, json!(11)),
            )
            .await
            .error
            .expect("invalid params must fail");
            assert_eq!(err.code, INVALID_PARAMS);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn get_bootstrap_snapshot_enforces_strict_per_capability_filtering() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bootstrap-caps.sqlite3");
        let store = Arc::new(Store::open(db_path.to_str().unwrap()).unwrap());
        store
            .upsert_folder("acc", "INBOX", "INBOX", Some(crate::folders::FolderRole::Inbox))
            .unwrap();
        store
            .insert_message(&unsub_test_message(
                "acc",
                "1",
                "alice@example.test",
                "Private mail",
                "Confidential body",
                1_700_000_001,
            ))
            .unwrap();
        store
            .create_draft(
                "d1",
                "acc",
                &crate::drafts::DraftPatch {
                    subject: Some("Secret draft".into()),
                    ..Default::default()
                },
                100,
            )
            .unwrap();

        let ctx = Context::new();
        ctx.provide::<Store>(store);
        ctx.provide::<Accounts>(Arc::new(Accounts::with_entries(vec![(
            "acc".into(),
            ctx.alloc_realm(),
            crate::receive::Receive::new("acc"),
        )])));
        mount_account_manager(&ctx);
        ctx.provide::<LocalePreference>(Arc::new(LocalePreference::open_with_system(
            dir.path().join("locale.toml"),
            || vec!["zh-Hans".into()],
        )));
        ctx.provide::<ReadingPolicy>(Arc::new(ReadingPolicy::open(
            dir.path().join("policy.toml"),
        )));
        ctx.provide::<crate::external::ExternalPluginManager>(Arc::new(
            crate::external::ExternalPluginManager::empty(),
        ));
        ctx.provide::<crate::translation_provider::TranslationProviderRegistry>(
            crate::translation_provider::TranslationProviderRegistry::new(),
        );

        let fe_root = dir.path().join("frontends");
        std::fs::create_dir_all(&fe_root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&fe_root, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        write_test_frontend_manifest(
            &fe_root,
            "test.compose_settings",
            &["compose", "settings"],
            &[],
        );
        write_test_frontend_manifest(&fe_root, "test.inbox_only", &["inbox"], &[]);
        write_test_frontend_manifest(
            &fe_root,
            "test.studio_full",
            &["inbox", "message", "compose", "settings"],
            &["drafts_read", "accounts_manage", "plugins_manage"],
        );
        let broker = Arc::new(
            crate::frontend::FrontendBroker::with_install_root(
                &crate::frontend::FrontendConfig {
                    default: "test.studio_full".into(),
                },
                Some(&fe_root),
            )
            .unwrap(),
        );
        ctx.provide::<crate::frontend::FrontendBroker>(broker);

        let req = request(
            "getBootstrapSnapshot",
            json!({ "includeTranslationProviders": true }),
            json!(1),
        );

        // 1. 仅具备 Compose + Settings 能力的前端（无 messages_read / accounts_manage / drafts_read / plugins_manage）：
        //    只能获得 agentInfo + locale + readingPolicy，严禁泄露邮件/文件夹/账户/profile/草稿数/翻译插件。
        let mut compose_settings_session = SessionAuth::new(RequestOrigin::UnixSocket);
        compose_settings_session
            .principal
            .set(Principal::Frontend("test.compose_settings".into()));
        let cs_val = dispatch_with_session(
            &ctx,
            RequestOrigin::UnixSocket,
            &mut compose_settings_session,
            &req,
        )
        .await
        .result
        .expect("compose+settings frontend should receive authorized subset");
        assert!(cs_val.get("agentInfo").is_some());
        assert!(cs_val.get("locale").is_some());
        assert!(cs_val.get("readingPolicy").is_some());
        for forbidden in [
            "accounts",
            "profiles",
            "folders",
            "inbox",
            "draftCount",
            "translationProviders",
        ] {
            assert!(
                cs_val.get(forbidden).is_none(),
                "Compose/Settings frontend must NOT receive `{forbidden}`, got: {cs_val}"
            );
        }

        // 2. 仅具备 Inbox 能力的前端（只有 messages_read，无 settings_read / accounts_manage / drafts_read / plugins_manage）。
        let mut inbox_only_session = SessionAuth::new(RequestOrigin::UnixSocket);
        inbox_only_session
            .principal
            .set(Principal::Frontend("test.inbox_only".into()));
        let io_val = dispatch_with_session(
            &ctx,
            RequestOrigin::UnixSocket,
            &mut inbox_only_session,
            &req,
        )
        .await
        .result
        .expect("inbox-only frontend should succeed");
        assert!(io_val.get("agentInfo").is_some());
        assert!(io_val.get("locale").is_some());
        assert!(io_val.get("accounts").is_some());
        assert!(io_val.get("folders").is_some());
        assert!(io_val.get("inbox").is_some());
        for forbidden in ["readingPolicy", "profiles", "draftCount", "translationProviders"] {
            assert!(
                io_val.get(forbidden).is_none(),
                "Inbox-only frontend must NOT receive `{forbidden}`, got: {io_val}"
            );
        }

        // 3. 无权限插件主体：只获得 Open 字段（agentInfo + locale）。
        let mut plugin_session = SessionAuth::new(RequestOrigin::UnixSocket);
        plugin_session
            .principal
            .set(Principal::Plugin("org.example.unprivileged".into()));
        let plugin_val = dispatch_with_session(
            &ctx,
            RequestOrigin::UnixSocket,
            &mut plugin_session,
            &req,
        )
        .await
        .result
        .expect("unprivileged plugin should only get Open sections");
        assert!(plugin_val.get("agentInfo").is_some());
        assert!(plugin_val.get("locale").is_some());
        for forbidden in [
            "readingPolicy",
            "accounts",
            "profiles",
            "folders",
            "inbox",
            "draftCount",
            "translationProviders",
        ] {
            assert!(
                plugin_val.get(forbidden).is_none(),
                "Unprivileged plugin must NOT receive `{forbidden}`"
            );
        }

        // 4. 全能力 Studio 前端：获得全部已装配分段。
        let mut studio_session = SessionAuth::new(RequestOrigin::UnixSocket);
        studio_session
            .principal
            .set(Principal::Frontend("test.studio_full".into()));
        let studio_val = dispatch_with_session(
            &ctx,
            RequestOrigin::UnixSocket,
            &mut studio_session,
            &req,
        )
        .await
        .result
        .expect("full studio frontend should succeed");
        for expected in [
            "agentInfo",
            "locale",
            "readingPolicy",
            "accounts",
            "profiles",
            "folders",
            "inbox",
            "draftCount",
            "translationProviders",
        ] {
            assert!(
                studio_val.get(expected).is_some(),
                "Full studio frontend should receive `{expected}`"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn get_message_direct_serialization_matches_legacy_wire_shape_and_preserves_inline_cids()
    {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("get-msg-direct.sqlite3");
        let store = Arc::new(Store::open(db_path.to_str().unwrap()).unwrap());
        store
            .upsert_folder("acc", "INBOX", "INBOX", Some(crate::folders::FolderRole::Inbox))
            .unwrap();
        store
            .upsert_folder(
                "acc",
                "Archive",
                "Archive",
                Some(crate::folders::FolderRole::Archive),
            )
            .unwrap();

        // 1. 含退订 + 发件人历史 + 常规附件
        let mut m_full = unsub_test_message(
            "acc",
            "10",
            "Newsletter <news@example.com>",
            "Full mail",
            "Hello plain",
            1_700_000_010,
        );
        m_full.body_html = "<p>Hello <b>HTML</b></p>".into();
        m_full.has_attachments = true;
        m_full.attachments = vec![crate::events::MailAttachment {
            part_index: 0,
            filename: "report.pdf".into(),
            mime_type: "application/pdf".into(),
            content_id: String::new(),
            inline: false,
            size: 12,
            stored: true,
            content: Some(b"%PDF-1.4-doc".to_vec()),
        }];
        m_full.unsubscribe = Some(crate::mime::UnsubscribeMeta {
            https_url: "https://unsub.example.com/u/10".into(),
            mailto_uri: "mailto:leave@example.com?subject=Bye".into(),
            one_click: true,
        });
        store.insert_message(&m_full).unwrap();
        store
            .record_unsubscribed("acc", "INBOX", "10", "news@example.com", "unsub.example.com", 1_700_000_555)
            .unwrap();

        // 2. 仅含内联 CID 附件（has_attachments = false！）——严禁漏掉内联附件！
        let mut m_inline = unsub_test_message(
            "acc",
            "20",
            "Brand <brand@example.com>",
            "Inline logo",
            "See logo",
            1_700_000_020,
        );
        m_inline.body_html = "<img src=\"cid:logo@brand\">".into();
        m_inline.has_attachments = false;
        m_inline.attachments = vec![crate::events::MailAttachment {
            part_index: 0,
            filename: "logo.png".into(),
            mime_type: "image/png".into(),
            content_id: "logo@brand".into(),
            inline: true,
            size: 4,
            stored: true,
            content: Some(vec![0x89, b'P', b'N', b'G']),
        }];
        store.insert_message(&m_inline).unwrap();

        // 3. 无附件、无退订纯文本邮件（即使同发件人曾在 unsubscribe_history 有记录也不得附加 unsubscribe）。
        let m_plain = unsub_test_message(
            "acc",
            "30",
            "news@example.com",
            "Plain follow-up",
            "Just text",
            1_700_000_030,
        );
        store.insert_message(&m_plain).unwrap();

        // 4. 降级兜底 `message.eml`（has_attachments = false 且 body_html 为空！）——严禁漏掉附件！
        let mut m_degraded = unsub_test_message(
            "acc",
            "40",
            "degraded@example.com",
            "Degraded plain",
            "Fallback plain",
            1_700_000_040,
        );
        m_degraded.has_attachments = false;
        m_degraded.attachments = vec![crate::events::MailAttachment {
            part_index: 0,
            filename: "message.eml".into(),
            mime_type: "message/rfc822".into(),
            content_id: String::new(),
            inline: false,
            size: 16,
            stored: true,
            content: Some(b"From: a\r\n\r\nhi".to_vec()),
        }];
        store.insert_message(&m_degraded).unwrap();

        // 5. 同 UID 同时在 Archive 与 INBOX：省略 folder 时应消歧到 INBOX。
        let mut m_arch = unsub_test_message(
            "acc",
            "20",
            "arch@example.com",
            "Archive copy",
            "Arch body",
            1_700_000_001,
        );
        m_arch.folder = "Archive".into();
        m_arch.folder_role = "archive".into();
        store.insert_message(&m_arch).unwrap();

        let ctx = Context::new();
        ctx.provide::<Store>(Arc::clone(&store));
        let policy = Arc::new(ReadingPolicy::open(dir.path().join("reading_policy.toml")));
        ctx.provide::<ReadingPolicy>(Arc::clone(&policy));

        let mut session = SessionAuth::new(RequestOrigin::UnixSocket);
        for (params, id) in [
            (json!({ "account": "acc", "folder": "INBOX", "uid": "10" }), json!(101)),
            (json!({ "account": "acc", "folder": "INBOX", "uid": "20" }), json!("str-id-20")),
            (json!({ "account": "acc", "folder": "INBOX", "uid": "30" }), json!(303)),
            (json!({ "account": "acc", "folder": "INBOX", "uid": "40" }), json!(404)),
            (json!({ "account": "acc", "uid": "20" }), json!(505)),
        ] {
            let req = request("getMessage", params.clone(), id.clone());
            let direct_line = dispatch_response_with_session(
                &ctx,
                RequestOrigin::UnixSocket,
                &mut session,
                &req,
            )
            .await
            .into_line();
            let direct_env: Value = serde_json::from_str(&direct_line).unwrap();

            // 构造历史 `serde_json::json!` 参考载荷做逐字段等价断言。
            let folder_arg = params.get("folder").and_then(Value::as_str);
            let uid_arg = params["uid"].as_str().unwrap();
            let legacy_msg = store.get_message("acc", folder_arg, uid_arg).unwrap().unwrap();
            let legacy_unsub = load_unsubscribe_view(&store, &legacy_msg).unwrap();
            let legacy_rc = policy.decide(&legacy_msg.sender);
            let mut legacy_result = json!({
                "message": legacy_msg,
                "remote_content": legacy_rc,
                "thread_muted": legacy_msg.thread_muted,
            });
            if let Some(u) = legacy_unsub {
                legacy_result["unsubscribe"] = serde_json::to_value(u).unwrap();
            }
            let legacy_line = response_line(JsonRpcResponse::ok(id.clone(), legacy_result));
            let legacy_env: Value = serde_json::from_str(&legacy_line).unwrap();

            assert_eq!(direct_env, legacy_env, "wire JSON parity mismatch for params={params}");
            let direct_typed: maild_client::MessageResult =
                serde_json::from_value(direct_env["result"].clone()).unwrap();
            let legacy_typed: maild_client::MessageResult =
                serde_json::from_value(legacy_env["result"].clone()).unwrap();
            assert_eq!(direct_typed, legacy_typed);
        }

        // 显式核对内联 CID 与降级兜底附件均完整保留、无退订消息不含 unsubscribe。
        let inline_res = dispatch(
            &ctx,
            &request("getMessage", json!({ "account": "acc", "folder": "INBOX", "uid": "20" }), json!(1)),
        )
        .await
        .result
        .unwrap();
        assert_eq!(inline_res["message"]["has_attachments"], json!(false));
        assert_eq!(inline_res["message"]["attachments"].as_array().unwrap().len(), 1);
        assert_eq!(inline_res["message"]["attachments"][0]["content_id"], "logo@brand");
        assert_eq!(inline_res["message"]["attachments"][0]["inline"], json!(true));

        let degraded_res = dispatch(
            &ctx,
            &request("getMessage", json!({ "account": "acc", "folder": "INBOX", "uid": "40" }), json!(2)),
        )
        .await
        .result
        .unwrap();
        assert_eq!(degraded_res["message"]["has_attachments"], json!(false));
        assert_eq!(degraded_res["message"]["attachments"][0]["filename"], "message.eml");

        let plain_res = dispatch(
            &ctx,
            &request("getMessage", json!({ "account": "acc", "folder": "INBOX", "uid": "30" }), json!(3)),
        )
        .await
        .result
        .unwrap();
        assert!(plain_res.get("unsubscribe").is_none());
        assert!(plain_res["message"].get("attachments").is_none());

        // 帧上限护栏：超大 DirectResult 仍返回相同 `-32603` 错误信封并保留原 id。
        let huge = DispatchResponse::ok_direct(
            json!("oversized-1"),
            DirectResult::MessageDetail(Box::new(MessageDetailPayload {
                message: MailMessage {
                    account: "acc".into(),
                    uid: "99".into(),
                    body: "x".repeat(MAX_RESPONSE_BYTES + 1024),
                    ..Default::default()
                },
                remote_content: RemoteContentDecision::FALLBACK,
                thread_muted: false,
                unsubscribe: None,
            })),
        );
        let huge_line = huge.into_line();
        assert!(huge_line.len() < MAX_RESPONSE_BYTES);
        let huge_env: Value = serde_json::from_str(&huge_line).unwrap();
        assert_eq!(huge_env["id"], "oversized-1");
        assert_eq!(huge_env["error"]["code"], INTERNAL_ERROR);
        assert!(huge_env["error"]["message"]
            .as_str()
            .unwrap()
            .contains("response too large"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn phase1b_pure_read_allowlist_and_concurrent_read_pool_overlap() {
        // 1. 验证严格正白名单：19 个纯只读方法允许并发（含 local searchMessages），
        //    其余认证、订阅、写操作、意图消费、server search 与反向注册一律串行/非纯读。
        for method in [
            "getAgentInfo",
            "status",
            "listAccounts",
            "listAccountProfiles",
            "listFolders",
            "listMessageSummaries",
            "getMessage",
            "getThread",
            "searchContacts",
            "listDrafts",
            "getSettings",
            "getReadingPolicy",
            "getLocalePreference",
            "getInboxRules",
            "getBootstrapSnapshot",
            "listFrontends",
            "listTranslationProviders",
            "getProxyConfig",
        ] {
            assert!(
                is_pure_read_rpc(&request(method, json!({}), json!(1))),
                "{method} must be in pure-read allowlist"
            );
        }
        assert!(is_pure_read_rpc(&request(
            "searchMessages",
            json!({ "query": "hi", "scope": "local" }),
            json!(1)
        )));
        assert!(is_pure_read_rpc(&request(
            "searchMessages",
            json!({ "query": "hi" }),
            json!(1)
        )));
        assert!(!is_pure_read_rpc(&request(
            "searchMessages",
            json!({ "query": "hi", "scope": "server" }),
            json!(1)
        )));
        for non_read in [
            "bootstrapSession",
            "authenticate",
            "revealPluginToken",
            "whoami",
            "menuSubscribe",
            "claimNextOpenIntent",
            "markMessages",
            "moveMessages",
            "deleteMessages",
            "createDraft",
            "updateDraft",
            "setSettings",
            "oauthStart",
            "openFrontend",
            "providerRegister",
            "translationProviderRegister",
        ] {
            assert!(
                !is_pure_read_rpc(&request(non_read, json!({}), json!(1))),
                "{non_read} must NEVER be in pure-read allowlist"
            );
        }

        // 2. 确定性并发重叠证明：在 ReadPool 借出钩子上放 2 线程 Barrier；
        //    两条纯只读 RPC（getMessage + listMessageSummaries）经单条流式连接管线化发送，
        //    若串行执行必然死锁，只有同时占用 RO#1 与懒打开 RO#2 才能双双通过 Barrier。
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("concurrent-reads.sqlite3");
        let store = Arc::new(Store::open(db_path.to_str().unwrap()).unwrap());
        assert_eq!(store.opened_reader_count(), 0);
        store
            .upsert_folder("acc", "INBOX", "INBOX", Some(crate::folders::FolderRole::Inbox))
            .unwrap();
        store
            .insert_message(&MailMessage {
                account: "acc".into(),
                folder: "INBOX".into(),
                uid: "1".into(),
                sender: "alice@example.test".into(),
                subject: "Overlap".into(),
                body: "hello".into(),
                ..Default::default()
            })
            .unwrap();

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let barrier_hook = Arc::clone(&barrier);
        store.set_read_checkout_hook(Some(Arc::new(move || {
            barrier_hook.wait();
        })));

        let ctx = Context::new();
        ctx.provide::<Store>(Arc::clone(&store));

        let (client, server) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server);
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let server_task = tokio::spawn(serve_with_shutdown(
            ctx.clone(),
            RequestOrigin::Stdio,
            BufReader::new(server_read),
            server_write,
            async move {
                let _ = stop_rx.await;
            },
        ));

        let (client_read, mut client_write) = tokio::io::split(client);
        let mut lines = BufReader::new(client_read).lines();
        let r1 = json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "getMessage",
            "params": { "account": "acc", "folder": "INBOX", "uid": "1" }
        });
        let r2 = json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "listMessageSummaries",
            "params": { "account": "acc", "folder": "INBOX", "limit": 10 }
        });
        client_write
            .write_all(format!("{r1}\n{r2}\n").as_bytes())
            .await
            .unwrap();

        let resp_a: Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(5), lines.next_line())
                .await
                .expect("two pure reads must overlap on 2 ReadPool connections without deadlock")
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        let resp_b: Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(5), lines.next_line())
                .await
                .expect("second concurrent read must finish")
                .unwrap()
                .unwrap(),
        )
        .unwrap();

        let mut ids = vec![
            resp_a["id"].as_i64().unwrap(),
            resp_b["id"].as_i64().unwrap(),
        ];
        ids.sort_unstable();
        assert_eq!(ids, vec![10, 11]);
        assert!(resp_a.get("error").is_none(), "{resp_a}");
        assert!(resp_b.get("error").is_none(), "{resp_b}");
        assert_eq!(
            store.opened_reader_count(),
            2,
            "lazy RO#2 must have opened on demand for concurrent pure reads"
        );

        store.set_read_checkout_hook(None);
        let _ = stop_tx.send(());
        drop(client_write);
        drop(lines);
        tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn phase1b_bidirectional_ryow_barrier_orders_r1_w_r2_strictly() {
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("ryow-barrier.sqlite3");
        let store = Arc::new(Store::open(db_path.to_str().unwrap()).unwrap());
        store
            .upsert_folder("acc", "INBOX", "INBOX", Some(crate::folders::FolderRole::Inbox))
            .unwrap();
        store
            .insert_message(&MailMessage {
                account: "acc".into(),
                folder: "INBOX".into(),
                uid: "1".into(),
                sender: "alice@example.test".into(),
                subject: "RYOW".into(),
                seen: false,
                ..Default::default()
            })
            .unwrap();

        // 钩子精确卡住第 1 次 ReadPool 借出（R1），直到测试主动放行。
        let checkout_count = Arc::new(AtomicUsize::new(0));
        let (r1_entered_tx, r1_entered_rx) = oneshot::channel::<()>();
        let r1_entered_slot = Arc::new(std::sync::Mutex::new(Some(r1_entered_tx)));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));

        let hook_count = Arc::clone(&checkout_count);
        let hook_entered = Arc::clone(&r1_entered_slot);
        let hook_release = Arc::clone(&release_rx);
        store.set_read_checkout_hook(Some(Arc::new(move || {
            let idx = hook_count.fetch_add(1, Ordering::SeqCst);
            if idx == 0 {
                if let Some(tx) = hook_entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = hook_release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
            }
        })));

        let ctx = Context::new();
        ctx.provide::<Store>(Arc::clone(&store));

        let (client, server) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server);
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let server_task = tokio::spawn(serve_with_shutdown(
            ctx.clone(),
            RequestOrigin::Stdio,
            BufReader::new(server_read),
            server_write,
            async move {
                let _ = stop_rx.await;
            },
        ));

        let (client_read, mut client_write) = tokio::io::split(client);
        let mut lines = BufReader::new(client_read).lines();

        // 连续管线化发送 R1 → W(markMessages seen=true) → R2。
        let r1 = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "getMessage",
            "params": { "account": "acc", "folder": "INBOX", "uid": "1" }
        });
        let w = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "markMessages",
            "params": {
                "account": "acc",
                "folder": "INBOX",
                "uids": ["1"],
                "flag": "seen",
                "value": true
            }
        });
        let r2 = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "getMessage",
            "params": { "account": "acc", "folder": "INBOX", "uid": "1" }
        });
        client_write
            .write_all(format!("{r1}\n{w}\n{r2}\n").as_bytes())
            .await
            .unwrap();

        // 确认 R1 已进入 ReadPool。
        tokio::time::timeout(Duration::from_secs(2), r1_entered_rx)
            .await
            .expect("R1 must enter ReadPool")
            .unwrap();

        // 停顿 50ms 核验：在 R1 完成前，W 绝不得超车执行、R2 也不得进入 ReadPool！
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            checkout_count.load(Ordering::SeqCst),
            1,
            "R2 must NOT enter ReadPool before W commits"
        );
        {
            let direct = rusqlite::Connection::open_with_flags(
                &db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let seen_val: i64 = direct
                .query_row("SELECT seen FROM messages WHERE uid = '1'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                seen_val, 0,
                "W must wait for in-flight R1 to drain before mutating SQLite"
            );
        }

        // 放行 R1 → 应依次完成 R1(seen=false) → W(commit) → R2(seen=true)。
        release_tx.send(()).unwrap();

        let mut replies = Vec::new();
        for _ in 0..3 {
            let line = tokio::time::timeout(Duration::from_secs(3), lines.next_line())
                .await
                .expect("RYOW response must arrive")
                .unwrap()
                .unwrap();
            let val: Value = serde_json::from_str(&line).unwrap();
            // 跳过 markMessages 附带的 mailbox/changed 通知帧（若有）。
            if val.get("id").is_some() {
                replies.push(val);
            } else {
                let extra = tokio::time::timeout(Duration::from_secs(3), lines.next_line())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                replies.push(serde_json::from_str(&extra).unwrap());
            }
        }
        // 严格顺序：R1 (id=1) 先完成，再 W (id=2)，最后 R2 (id=3)。
        assert_eq!(replies[0]["id"], 1);
        assert_eq!(replies[0]["result"]["message"]["seen"], json!(false));
        assert_eq!(replies[1]["id"], 2);
        assert!(replies[1].get("error").is_none(), "{:?}", replies[1]);
        assert_eq!(replies[2]["id"], 3);
        assert_eq!(
            replies[2]["result"]["message"]["seen"],
            json!(true),
            "R2 after W MUST observe W's committed state (RYOW)"
        );

        store.set_read_checkout_hook(None);
        let _ = stop_tx.send(());
        drop(client_write);
        drop(lines);
        tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn phase1b_shutdown_and_disconnect_drain_inflight_reads_without_leaking_tasks_or_store() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("read-drain.sqlite3");
        let store = Arc::new(Store::open(db_path.to_str().unwrap()).unwrap());
        store
            .upsert_folder("acc", "INBOX", "INBOX", Some(crate::folders::FolderRole::Inbox))
            .unwrap();

        let entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (both_entered_tx, both_entered_rx) = oneshot::channel::<()>();
        let both_slot = Arc::new(std::sync::Mutex::new(Some(both_entered_tx)));
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);

        let entered_hook = Arc::clone(&entered);
        let both_hook = Arc::clone(&both_slot);
        let release_hook = release_rx.clone();
        store.set_read_checkout_hook(Some(Arc::new(move || {
            if entered_hook.fetch_add(1, Ordering::SeqCst) + 1 == 2 {
                if let Some(tx) = both_hook.lock().unwrap().take() {
                    let _ = tx.send(());
                }
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !*release_hook.borrow() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        })));

        let ctx = Context::new();
        ctx.provide::<Store>(Arc::clone(&store));
        let baseline_refs = Arc::strong_count(&store);

        let (client, server) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server);
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let server_task = tokio::spawn(serve_with_shutdown(
            ctx.clone(),
            RequestOrigin::Stdio,
            BufReader::new(server_read),
            server_write,
            async move {
                let _ = stop_rx.await;
            },
        ));

        let (_client_read, mut client_write) = tokio::io::split(client);
        let r1 = json!({ "jsonrpc": "2.0", "id": 1, "method": "listFolders", "params": {} });
        let r2 = json!({ "jsonrpc": "2.0", "id": 2, "method": "listDrafts", "params": {} });
        client_write
            .write_all(format!("{r1}\n{r2}\n").as_bytes())
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), both_entered_rx)
            .await
            .expect("both reads must enter ReadPool")
            .unwrap();

        // 触发断连与关断，同时放行阻塞读：服务端必须迅速排干全部在途读任务并归还 Store 引用。
        drop(client_write);
        drop(_client_read);
        let _ = stop_tx.send(());
        let _ = release_tx.send(true);

        tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("serve_with_shutdown must exit cleanly on disconnect/shutdown")
            .unwrap();

        // 等待阻塞线程池释放最后一帧 closure 中的 Arc<Store>。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(&store) > baseline_refs {
            assert!(
                tokio::time::Instant::now() < deadline,
                "Arc<Store> leaked after read_tasks teardown: refs={} baseline={}",
                Arc::strong_count(&store),
                baseline_refs
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        store.set_read_checkout_hook(None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bootstrap_session_cross_platform_named_pipe_origin_and_first_frame_guard() {
        let dir = tempfile::tempdir().unwrap();
        let frontends_root = dir.path().join("frontends");
        let pkg_dir = frontends_root.join("org.example.winui");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(
            pkg_dir.join("frontend.toml"),
            "schema_version = 2\nprotocol_version = 1\nid = \"org.example.winui\"\nname = \"Win UI\"\nversion = \"1.0.0\"\nlifecycle = \"independent\"\ncapabilities = [\"compose\", \"settings\"]\npermissions = []\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&frontends_root, std::fs::Permissions::from_mode(0o700))
                .unwrap();
            std::fs::set_permissions(&pkg_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::set_permissions(
                pkg_dir.join("frontend.toml"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        let ctx = Context::new();
        let broker = Arc::new(
            crate::frontend::FrontendBroker::with_install_root(
                &crate::frontend::FrontendConfig {
                    default: "org.example.winui".into(),
                },
                Some(&frontends_root),
            )
            .unwrap(),
        );
        ctx.provide::<crate::frontend::FrontendBroker>(broker);
        let seam = IdentitySeam::open(dir.path().join("plugin_auth.toml"));
        seam.reconcile(PluginKind::Frontend, &["org.example.winui"])
            .unwrap();
        ctx.provide::<IdentitySeam>(seam);

        let bs_req = request(
            "bootstrapSession",
            json!({ "frontend_id": "org.example.winui" }),
            json!(1),
        );

        // 1. NamedPipe first frame succeeds, downgrades irreversibly, and filters out messages_read fields.
        let mut pipe_session = SessionAuth::new(RequestOrigin::NamedPipe);
        assert_eq!(
            event_mode_of(&pipe_session.shared_event_mode()),
            SessionEventMode::PendingAuth
        );
        let resp =
            dispatch_with_session(&ctx, RequestOrigin::NamedPipe, &mut pipe_session, &bs_req)
                .await;
        let result = resp.result.expect("NamedPipe bootstrapSession succeeds");
        assert_eq!(result["principal"], "frontend:org.example.winui");
        assert!(result.get("accounts").is_none());
        assert!(result.get("status").is_none());
        assert!(!pipe_session.close_after_reply());
        assert_eq!(
            pipe_session.principal(),
            Principal::Frontend("org.example.winui".into())
        );

        // Repeat call on downgraded session fails with -32016 and sets close_after_reply.
        let repeat =
            dispatch_with_session(&ctx, RequestOrigin::NamedPipe, &mut pipe_session, &bs_req)
                .await;
        assert_eq!(
            repeat.error.as_ref().map(|e| e.code),
            Some(METHOD_NOT_PERMITTED)
        );
        assert!(pipe_session.close_after_reply());

        // 2. Notification form (id: null) fails with -32600 and sets close_after_reply.
        let mut notif_session = SessionAuth::new(RequestOrigin::NamedPipe);
        let notif_req = request(
            "bootstrapSession",
            json!({ "frontend_id": "org.example.winui" }),
            Value::Null,
        );
        let notif_resp = dispatch_with_session(
            &ctx,
            RequestOrigin::NamedPipe,
            &mut notif_session,
            &notif_req,
        )
        .await;
        assert_eq!(
            notif_resp.error.as_ref().map(|e| e.code),
            Some(INVALID_REQUEST)
        );
        assert!(notif_session.close_after_reply());
        assert_eq!(notif_session.principal(), Principal::User);

        // 3. Non-first frame fails with -32014 and sets close_after_reply.
        let mut second_session = SessionAuth::new(RequestOrigin::NamedPipe);
        let whoami_req = request("whoami", json!({}), json!(1));
        let _ = dispatch_with_session(
            &ctx,
            RequestOrigin::NamedPipe,
            &mut second_session,
            &whoami_req,
        )
        .await;
        let late_resp = dispatch_with_session(
            &ctx,
            RequestOrigin::NamedPipe,
            &mut second_session,
            &bs_req,
        )
        .await;
        assert_eq!(late_resp.error.as_ref().map(|e| e.code), Some(AUTH_REJECTED));
        assert!(second_session.close_after_reply());

        // 4. HTTP and Stdio origins rejected with -32600 and set close_after_reply.
        for origin in [RequestOrigin::Http, RequestOrigin::Stdio] {
            let mut s = SessionAuth::new(origin);
            let r = dispatch_with_session(&ctx, origin, &mut s, &bs_req).await;
            assert_eq!(r.error.as_ref().map(|e| e.code), Some(INVALID_REQUEST));
            assert!(s.close_after_reply());
            assert_eq!(s.principal(), Principal::User);
        }
    }

    #[cfg(windows)]
    #[test]
    fn named_pipe_security_has_explicit_non_null_dacl() {
        use std::ptr::null_mut;
        use windows_sys::Win32::Security::{GetSecurityDescriptorDacl, ACL, PSECURITY_DESCRIPTOR};

        let security = NamedPipeSecurity::for_current_user().expect("current-user pipe ACL");
        assert!(!security.descriptor.is_null());
        let mut present = 0;
        let mut dacl: *mut ACL = null_mut();
        let mut defaulted = 0;
        assert_ne!(
            unsafe {
                GetSecurityDescriptorDacl(
                    security.descriptor as PSECURITY_DESCRIPTOR,
                    &mut present,
                    &mut dacl,
                    &mut defaulted,
                )
            },
            0
        );
        assert_eq!(present, 1, "explicit DACL must be present");
        assert!(!dacl.is_null(), "DACL must not be NULL");
    }
}
