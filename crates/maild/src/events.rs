//! 核心事件协议（对齐 ARCHITECTURE.md §5 的模式约定）。
//!
//! | 事件 | 模式 | 语义 |
//! |---|---|---|
//! | `MailReceived` | waterfall | 过滤链：监听器 `next()` 委托；直接返回即短路丢弃 |
//! | `MailFiltered` | emit | 过滤完成后的观察广播（store / otp 等消费者订阅） |
//! | `OtpDetected` | emit | 验证码提取结果（通知、剪贴板等消费者订阅） |
//! | `AccountState` | emit | 账户连接状态变化（连接中/在线/离线/重连中） |
//! | `NotifyRouteEvent` | bail | 通知路由决策（rules 插件用；R4 定义协议、暂不消费） |
//! | `QuietHoursQuery` | bail | 账户静默时段查询（rules 按本地时区或固定偏移即时判定） |
//! | `FrontendIntentQueued` | emit | 某前端有新的待领导航意图（ADR-0045：唤醒隐藏在菜单栏的窗口） |
//! | `AgentStoppingEvent` | emit | 用户经本机 IPC 请求整体停止 Agent（推给已认证前端先刷盘草稿并撤下 Dock 图标） |
//! | `LocalePreferenceChanged` | emit | 解析后的语言偏好列表变化（ADR-0048：推给所有流式连接） |

use cordis::{BailEvent, Context, Disposer, EmitEvent, WaterfallEvent};
use serde::{Deserialize, Serialize};

/// 一个附件 part（ADR-0025）。
///
/// `content` 只在进程内的事件载荷里携带，**不参与序列化**：协议单帧上限 1 MiB，
/// 附件字节走独立取回路径（M4.5-04）。序列化后剩下的是前端排版所需的元数据。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailAttachment {
    /// MIME 树深度优先遍历序，(account, uid) 内稳定。
    pub part_index: u32,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub mime_type: String,
    /// `Content-ID`（尖括号已剥离），供正文里的 `cid:` 引用。
    #[serde(default)]
    pub content_id: String,
    /// 内联（正文引用的图片等），不点亮「有附件」。
    #[serde(default)]
    pub inline: bool,
    /// 解码后字节数；即使内容超限未落库也如实记录。
    pub size: u64,
    /// 字节是否已落库（ADR-0032 决策 3）：`false` = 超过内联上限或迁移前的历史缓存，
    /// `readAttachment` 会得到 `-32004`。UI 据此决定要不要画一个能点的下载入口，
    /// 而不是先做按钮再让它失败。旧 daemon 缺省 `false`——不确定时不制造入口。
    #[serde(default)]
    pub stored: bool,
    /// 解码后的字节；`None` = 超过内联上限，需按需回源。
    #[serde(skip)]
    pub content: Option<Vec<u8>>,
}

/// 收到的邮件（进过滤链的载荷）。
///
/// 派生 `Default` 是为下游可演进性：ADR-0025 之后字段较多，让每个构造点逐字段书写
/// 会让「加一个字段」变成跨 crate 的机械改写，实际后果是字段被塞进 `body` 里凑合。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MailMessage {
    /// 账户名（receive 配置里的 account）。
    pub account: String,
    /// IMAP UID。
    pub uid: String,
    pub sender: String,
    /// 收件人（To 头首值；ADR-0022 地址层溯源用，可能因转发链失真，
    /// 仅作展示性元数据）。provider 合同缺省为空串。
    #[serde(default)]
    pub recipient: String,
    pub subject: String,
    /// 提取出的纯文本正文（优先 text/plain，否则由 HTML 转换而来）。
    pub body: String,
    /// **最佳已知到达时刻**（IMAP `INTERNALDATE`、provider 收信时刻，缺失时回退本机首次观测时刻；
    /// unix 秒），不是发信人声称的时间。发信时间见 [`MailMessage::date_at`]，排序键见 [`MailMessage::sort_at`]。
    pub received_at: u64,

    // —— ADR-0025：RFC 5322 事实、HTML 原文、摘要与标记位。全部 additive。——
    /// `Message-ID`（尖括号已剥离）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub in_reply_to: String,
    /// `References` 头原文，空格分隔（store 列名为 `reference_ids`：
    /// `references` 是 SQLite 关键字）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub references: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cc: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bcc: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reply_to: String,
    /// 解析成功的 `Date` 头（unix 秒）；缺失或不可解析为 `None`。
    /// 原样保留——即使它不可信到不能参与排序。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_at: Option<u64>,
    /// 列表排序键：可信的 `date_at`，否则 `received_at`（ADR-0025 决策 3）。
    #[serde(default)]
    pub sort_at: u64,
    /// HTML 原文，有界。`listMessages` 与 `message/received` 通知**不携带**它。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body_html: String,
    /// 列表预览（正文前若干字符，空白折叠）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub snippet: String,
    /// 是否存在非内联附件。
    #[serde(default)]
    pub has_attachments: bool,
    #[serde(default)]
    pub seen: bool,
    #[serde(default)]
    pub flagged: bool,
    #[serde(default)]
    pub answered: bool,
    #[serde(default)]
    pub deleted: bool,
    /// 附件（含内联）。字节只在进程内，见 [`MailAttachment::content`]。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<MailAttachment>,

    // —— ADR-0026：一封邮件的身份是 (account, folder, uid)。——
    /// 所属文件夹的**服务器线上原名**（可能是 modified UTF-7）。空 = 账户的 `INBOX`。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub folder: String,
    /// 所属文件夹的角色（inbox/sent/drafts/trash/archive/spam），无角色为空串。
    /// 读取路径填充；写入路径忽略（以 `folders` 表为准）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub folder_role: String,
    // —— ADR-0029：线程聚合。——
    /// 所属线程 id（`Message-ID` 图的连通分量，账户内唯一）。
    /// 尚未回填索引的历史消息为 0。
    #[serde(default)]
    pub thread_id: i64,

    // —— v0.6 进程内旁路字段：绝不改变外部插件/传输层看到的 `MailMessage` 线协议 JSON。——
    /// RFC 2369 / 8058 / 6068 退订元数据；仅在收信→落库与本机读取间进程内携带。
    #[serde(skip)]
    pub unsubscribe: Option<crate::mime::UnsubscribeMeta>,
    /// 所属线程是否被用户静音；仅进程内携带，不改变 `MailMessage` 线协议 JSON。
    #[serde(skip)]
    pub thread_muted: bool,
    /// 落库后整理（静音线程或扁平规则）要求静默全部通知（含 OTP）；仅进程内携带。
    #[serde(skip)]
    pub declutter_silent: bool,
}

/// 邮件列表使用的轻量摘要。完整正文只通过 `getMessage` 按需读取。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MessageSummary {
    pub account: String,
    pub uid: String,
    pub sender: String,
    #[serde(default)]
    pub recipient: String,
    pub subject: String,
    pub received_at: u64,

    // —— ADR-0025 ——
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_at: Option<u64>,
    #[serde(default)]
    pub sort_at: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub snippet: String,
    #[serde(default)]
    pub has_attachments: bool,
    #[serde(default)]
    pub seen: bool,
    #[serde(default)]
    pub flagged: bool,
    #[serde(default)]
    pub answered: bool,
    #[serde(default)]
    pub deleted: bool,

    // —— ADR-0026 ——
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub folder: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub folder_role: String,
    // —— ADR-0029：线程聚合。——
    /// 所属线程 id（`Message-ID` 图的连通分量，账户内唯一）。
    /// 尚未回填索引的历史消息为 0。
    #[serde(default)]
    pub thread_id: i64,
    /// 所属线程是否被用户静音（v0.6）。
    #[serde(default)]
    pub thread_muted: bool,
}

impl From<&MailMessage> for MessageSummary {
    fn from(message: &MailMessage) -> Self {
        Self {
            account: message.account.clone(),
            uid: message.uid.clone(),
            sender: message.sender.clone(),
            recipient: message.recipient.clone(),
            subject: message.subject.clone(),
            received_at: message.received_at,
            date_at: message.date_at,
            sort_at: message.sort_at,
            snippet: message.snippet.clone(),
            has_attachments: message.has_attachments,
            seen: message.seen,
            flagged: message.flagged,
            answered: message.answered,
            deleted: message.deleted,
            folder: message.folder.clone(),
            folder_role: message.folder_role.clone(),
            thread_id: message.thread_id,
            thread_muted: message.thread_muted,
        }
    }
}

/// 过滤决策。
#[derive(Clone, Debug, PartialEq)]
pub enum FilterDecision {
    /// 通过过滤链（继续投递 store / otp 等）。
    Accept,
    /// 丢弃。
    Reject,
}

/// `mail/received`：过滤链（waterfall）。
pub struct MailReceived;

impl WaterfallEvent for MailReceived {
    type Args = MailMessage;
    type Ret = FilterDecision;
}

/// `mail/filtered`：过滤完成后的观察广播。
pub struct MailFiltered;

impl EmitEvent for MailFiltered {
    type Args = MailMessage;
}

/// 验证码提取命中。
#[derive(Clone, Debug, PartialEq)]
pub struct OtpHit {
    pub code: String,
    pub from: String,
    pub subject: String,
    pub account: String,
    pub folder: String,
    pub uid: String,
    pub detected_at: u64,
}

/// `otp/detected`：验证码提取结果。
pub struct OtpDetected;

impl EmitEvent for OtpDetected {
    type Args = OtpHit;
}

/// 账户连接状态。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountStateKind {
    Connecting,
    Online,
    Offline,
    Reconnecting,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccountStateInfo {
    pub account: String,
    pub state: AccountStateKind,
    /// 附加信息（如断线原因）。同步循环拼的中文整句，日志与老前端照旧使用（ADR-0048 L6）。
    pub detail: String,
    /// `detail` 的稳定 code（ADR-0048 L6）：前端按它用界面语言成文。只在离线原因上出现。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail_code: Option<AccountDetailCode>,
    /// 服务器或系统的原文（去掉我们写的前缀、经 `sanitize_detail`）；原因全由我们判断时为空。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server_detail: String,
}

impl AccountStateInfo {
    /// 没有原因的状态（连接中、在线、重连中）。
    pub fn plain(account: impl Into<String>, state: AccountStateKind) -> Self {
        AccountStateInfo {
            account: account.into(),
            state,
            detail: String::new(),
            detail_code: None,
            server_detail: String::new(),
        }
    }
}

/// 账户状态原因的稳定 code（ADR-0048 L6）。新增 code 不算破坏性变更：前端遇到不认识的 code
/// 显示通用文案加 `server_detail`。`as_str` 与 serde 名一致（单测核对），前端测试按 `as_str`
/// 的分支核对每个 code 都有两种语言的文案。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountDetailCode {
    /// 从凭据库取回秘密失败（条目缺失或通用读取失败）。
    CredentialUnavailable,
    /// 系统凭据库已锁定或拒绝无交互访问（如 macOS Keychain 锁定）。
    CredentialLocked,
    /// 取回的秘密不能用于登录（不是 UTF-8 文本）。
    CredentialInvalid,
    /// OAuth2 授权已被撤销、过期或需重新交互同意（`invalid_grant` / `interaction_required` / `consent_required`）。
    #[serde(rename = "oauth_reauth_required")]
    OAuthReauthRequired,
    /// OAuth2 令牌端点限流（HTTP 429）。
    #[serde(rename = "oauth_rate_limited")]
    OAuthRateLimited,
    /// OAuth2 令牌端点临时不可用（HTTP 5xx）。
    #[serde(rename = "oauth_provider_unavailable")]
    OAuthProviderUnavailable,
    /// OAuth2 刷新或元数据请求发生网络/TLS/超时故障。
    #[serde(rename = "oauth_network_failed")]
    OAuthNetworkFailed,
    /// OAuth2 颁发的令牌缺少所需 IMAP/SMTP 权限范围（scope）。
    #[serde(rename = "oauth_scope_missing")]
    OAuthScopeMissing,
    /// 邮箱或组织策略禁用了 IMAP 访问。
    #[serde(rename = "oauth_imap_disabled")]
    OAuthImapDisabled,
    /// 邮箱或组织策略禁用了 SMTP AUTH 发信。
    #[serde(rename = "oauth_smtp_disabled")]
    OAuthSmtpDisabled,
    ConnectFailed,
    ConnectTimeout,
    TlsFailed,
    TlsTimeout,
    StarttlsUnsupported,
    GreetingInvalid,
    LoginFailed,
    LoginTimeout,
    IdleFailed,
    IdleTimeout,
    /// LIST / SELECT / FETCH / 对账 / 游标 / 写队列命令在连接层失败。
    SyncFailed,
    /// 轮询调度失败（注册任务、调度通道关闭）。
    PollFailed,
    /// 委托收信的 provider 未注册、连接已断或被顶替。
    ProviderUnavailable,
    ProviderTimeout,
    /// provider 应答了业务失败（`server_detail` 是插件给的消息）。
    ProviderFailed,
    ProviderResponseInvalid,
    /// 无法连接代理服务器或代理握手超时。
    ProxyConnectFailed,
    /// 代理要求身份认证或凭据被拒（HTTP 407 / SOCKS5 RFC 1929）。
    ProxyAuthFailed,
    /// 通过代理建立到目标服务器的隧道失败（HTTP 非 2xx / SOCKS5 REP != 0x00）。
    ProxyTunnelFailed,
    /// 装配缺失等内部错误。
    Internal,
}

impl AccountDetailCode {
    pub const ALL: [AccountDetailCode; 30] = [
        AccountDetailCode::CredentialUnavailable,
        AccountDetailCode::CredentialLocked,
        AccountDetailCode::CredentialInvalid,
        AccountDetailCode::OAuthReauthRequired,
        AccountDetailCode::OAuthRateLimited,
        AccountDetailCode::OAuthProviderUnavailable,
        AccountDetailCode::OAuthNetworkFailed,
        AccountDetailCode::OAuthScopeMissing,
        AccountDetailCode::OAuthImapDisabled,
        AccountDetailCode::OAuthSmtpDisabled,
        AccountDetailCode::ConnectFailed,
        AccountDetailCode::ConnectTimeout,
        AccountDetailCode::TlsFailed,
        AccountDetailCode::TlsTimeout,
        AccountDetailCode::StarttlsUnsupported,
        AccountDetailCode::GreetingInvalid,
        AccountDetailCode::LoginFailed,
        AccountDetailCode::LoginTimeout,
        AccountDetailCode::IdleFailed,
        AccountDetailCode::IdleTimeout,
        AccountDetailCode::SyncFailed,
        AccountDetailCode::PollFailed,
        AccountDetailCode::ProviderUnavailable,
        AccountDetailCode::ProviderTimeout,
        AccountDetailCode::ProviderFailed,
        AccountDetailCode::ProviderResponseInvalid,
        AccountDetailCode::ProxyConnectFailed,
        AccountDetailCode::ProxyAuthFailed,
        AccountDetailCode::ProxyTunnelFailed,
        AccountDetailCode::Internal,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            AccountDetailCode::CredentialUnavailable => "credential_unavailable",
            AccountDetailCode::CredentialLocked => "credential_locked",
            AccountDetailCode::CredentialInvalid => "credential_invalid",
            AccountDetailCode::OAuthReauthRequired => "oauth_reauth_required",
            AccountDetailCode::OAuthRateLimited => "oauth_rate_limited",
            AccountDetailCode::OAuthProviderUnavailable => "oauth_provider_unavailable",
            AccountDetailCode::OAuthNetworkFailed => "oauth_network_failed",
            AccountDetailCode::OAuthScopeMissing => "oauth_scope_missing",
            AccountDetailCode::OAuthImapDisabled => "oauth_imap_disabled",
            AccountDetailCode::OAuthSmtpDisabled => "oauth_smtp_disabled",
            AccountDetailCode::ConnectFailed => "connect_failed",
            AccountDetailCode::ConnectTimeout => "connect_timeout",
            AccountDetailCode::TlsFailed => "tls_failed",
            AccountDetailCode::TlsTimeout => "tls_timeout",
            AccountDetailCode::StarttlsUnsupported => "starttls_unsupported",
            AccountDetailCode::GreetingInvalid => "greeting_invalid",
            AccountDetailCode::LoginFailed => "login_failed",
            AccountDetailCode::LoginTimeout => "login_timeout",
            AccountDetailCode::IdleFailed => "idle_failed",
            AccountDetailCode::IdleTimeout => "idle_timeout",
            AccountDetailCode::SyncFailed => "sync_failed",
            AccountDetailCode::PollFailed => "poll_failed",
            AccountDetailCode::ProviderUnavailable => "provider_unavailable",
            AccountDetailCode::ProviderTimeout => "provider_timeout",
            AccountDetailCode::ProviderFailed => "provider_failed",
            AccountDetailCode::ProviderResponseInvalid => "provider_response_invalid",
            AccountDetailCode::ProxyConnectFailed => "proxy_connect_failed",
            AccountDetailCode::ProxyAuthFailed => "proxy_auth_failed",
            AccountDetailCode::ProxyTunnelFailed => "proxy_tunnel_failed",
            AccountDetailCode::Internal => "internal",
        }
    }
}

/// `account/state`：账户连接状态变化。
pub struct AccountState;

impl EmitEvent for AccountState {
    type Args = AccountStateInfo;
}

/// 通知路由（bail 决策的载荷与返回值：策略监听器直接返回最终通道）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NotifyRoute {
    /// 最终通道："system"（系统通知）| "silent"（静默，仅记录/跳过）。
    pub channel: String,
    /// 是否含敏感内容（通知总开关 + 预览策略用）。
    pub sensitive: bool,
    /// 通知标题（路由决策用；简化：并入载荷而非独立 RouteCtx）。
    pub subject: String,
    /// 来源（路由决策用）。
    pub from: String,
    /// 所属账户（v0.6 additive）。
    pub account: String,
    /// 落库后整理（静音线程或规则）标记为静默（v0.6 additive；强制降级为 `"silent"`）。
    pub declutter_silent: bool,
}

/// `notify/route`：通知路由决策。
pub struct NotifyRouteEvent;

impl BailEvent for NotifyRouteEvent {
    type Args = NotifyRoute;
    type Ret = NotifyRoute;
}

/// 静默时段查询参数。rules 提供策略，scheduler 不解释窗口内容。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QuietHoursRequest {
    pub account: String,
    pub at_unix_secs: u64,
}

/// `quiet-hours/query`：首个策略监听器返回最终是否静默。
pub struct QuietHoursQuery;

impl BailEvent for QuietHoursQuery {
    type Args = QuietHoursRequest;
    type Ret = bool;
}

/// `frontend/intent`：`FrontendBroker` 为某个前端入队了一条导航意图（ADR-0045）。
///
/// 载荷只有目标 frontend id——意图本身仍只经 `claimFrontendIntent` 一次性领取，推送帧不携带
/// 任何路由数据。API 层只把它投递给主体恰好是 `frontend:<id>` 的长连接，用来唤醒隐藏在
/// 菜单栏（`Accessory`）里、收不到 `Reopen` 的窗口。
pub struct FrontendIntentQueued;

impl EmitEvent for FrontendIntentQueued {
    type Args = String;
}

/// 事件总线上 [`AgentStoppingEvent`] 的稳定名称（日志/文档引用用；投递按类型分发）。
pub const EVENT_AGENT_STOPPING: &str = "maild.agent.stopping";

/// `agent/stopping`：用户经本机 IPC 调用 `stopManagedAgent`，Agent 即将整体停机。
///
/// 在 `ManagedAgentControl` 的排空窗口开始前广播；API 层只把它推给主体为
/// `Principal::Frontend(_)` 的已认证长连接，让正在打开/最小化的窗口先把未保存草稿刷盘、
/// 切回 `Accessory` 撤下 Dock 图标后再自行退出。载荷为空：推送帧不携带任何状态。
#[derive(Clone, Debug, Default)]
pub struct AgentStoppingEvent;

impl EmitEvent for AgentStoppingEvent {
    type Args = AgentStoppingEvent;
}

/// Agent 生命周期事件的便捷入口（对 [`Context`] 的扩展）。
pub trait AgentLifecycleEvents {
    /// 广播 [`AgentStoppingEvent`]（同步投递给当前全部监听器）。
    fn emit_agent_stopping(&self);
    /// 订阅 [`AgentStoppingEvent`]；返回的 disposer 撤销订阅。
    fn on_agent_stopping(
        &self,
        handler: impl Fn(AgentStoppingEvent) + Send + Sync + 'static,
    ) -> Disposer;
}

impl AgentLifecycleEvents for Context {
    fn emit_agent_stopping(&self) {
        self.emit::<AgentStoppingEvent>(AgentStoppingEvent);
    }

    fn on_agent_stopping(
        &self,
        handler: impl Fn(AgentStoppingEvent) + Send + Sync + 'static,
    ) -> Disposer {
        self.on_emit::<AgentStoppingEvent>(handler)
    }
}

/// `preferences/locale`：解析后的语言偏好列表（`effective`）变了（ADR-0048 决策 2）。
///
/// 载荷是新的 `effective` 列表（永不为空）。目前只在 `setLocalePreference` 成功且结果变化时广播；
/// `system` 模式下的系统语言变化不主动推送，前端在聚焦或重连时 `getLocalePreference` 追上。
/// API 层把它推给**所有**流式连接：`getLocalePreference` 本身是 `Open`，推送不多暴露任何东西。
pub struct LocalePreferenceChanged;

impl EmitEvent for LocalePreferenceChanged {
    type Args = Vec<String>;
}

/// `preferences/proxy` 推送载荷：非秘密代理摘要 + 单调递增 `generation`。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyPreferenceEvent {
    pub config: maild_proxy::ProxyConfig,
    pub has_password: bool,
    pub effective_system: maild_proxy::SystemProxySnapshot,
    pub persisted: bool,
    pub generation: u64,
}

/// `preferences/proxy`：代理偏好或系统代理变化时向所有流式连接推送非秘密摘要。
pub struct ProxyPreferenceChanged;

impl EmitEvent for ProxyPreferenceChanged {
    type Args = ProxyPreferenceEvent;
}

/// `translation/providers`：外部翻译 provider 安装/启用/版本变更/注册/注销时广播。
///
/// API 层按 `plugins_manage` capability 过滤（与 `listTranslationProviders` 同权限），
/// 载荷内含单调递增 `generation` 供前端合并并丢弃旧快照（ADR-0050）。
pub struct TranslationProvidersChanged;

impl EmitEvent for TranslationProvidersChanged {
    type Args = maild_client::TranslationProvidersResult;
}

/// `draft/state` 推送载荷：草稿异步投递状态变更的最小非秘密摘要（不含正文与附件，P0-2）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftStateEvent {
    pub id: String,
    pub account: String,
    pub version: u64,
    pub send_state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_archive: Option<bool>,
}

/// 列表 keyset 分页游标（对应 `ORDER BY m.sort_at DESC, m.id DESC`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryCursor {
    pub sort_at: u64,
    pub id: i64,
}

/// 带 keyset 游标的一页邮件摘要，供前端有界双向窗口分页与无 `OFFSET` 刷新使用。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SummaryPage {
    pub messages: Vec<MessageSummary>,
    pub total: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<SummaryCursor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_cursor: Option<SummaryCursor>,
    #[serde(default)]
    pub has_more: bool,
}

/// `mailbox/changed` 推送载荷：提交后的轻量失效提示（P1-12）。
///
/// 绝不携带邮件正文或在前端重算智能视图成员；前端收到后仅对当前可见窗口做合并刷新，
/// 保留 durable-receipt 自愈语义。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxChangedEvent {
    /// 失效范围：`"folder"` | `"account"` | `"all"`。
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// 单调递增的本地信箱变更序号。
    pub rev: u64,
}

/// `mailbox/changed`：邮件入库/标记/移动/删除/裁决提交后广播的轻量失效提示。
pub struct MailboxChanged;

impl EmitEvent for MailboxChanged {
    type Args = MailboxChangedEvent;
}

static MAILBOX_REV: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// 分配单调递增的本地信箱变更序号（供 [`MailboxChanged`] 与前端合并路径共享）。
pub(crate) fn next_mailbox_rev() -> u64 {
    MAILBOX_REV.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// 广播一条 [`MailboxChanged`] 事件，自动附带单调递增 `rev`。
pub(crate) fn emit_mailbox_changed(
    ctx: &Context,
    scope: &str,
    account: Option<String>,
    folder: Option<String>,
) {
    let rev = next_mailbox_rev();
    ctx.emit::<MailboxChanged>(MailboxChangedEvent {
        scope: scope.to_string(),
        account,
        folder,
        rev,
    });
}

/// `rules/settings-changed`：影响展示或视图策略的 rules 字段（`show_sensitive` / `muted_accounts`）
/// 实际发生变化时广播的进程内失效事件。
///
/// 与 [`MailboxChanged`] 刻意分离：不触发前端消息列表重载，仅供下游规则/伴侣消费者按需刷新。
pub struct RulesSettingsChanged;

impl EmitEvent for RulesSettingsChanged {
    type Args = ();
}

/// `menu/snapshot`：菜单栏伴侣快照实际发生变化时广播的进程内事件。
///
/// API 层仅向已通过 `menuSubscribe` 切换为 `MenuCompanion` 模式的流式连接经控制道单槽覆写推送。
pub struct MenuSnapshotChanged;

impl EmitEvent for MenuSnapshotChanged {
    type Args = maild_client::MenuSnapshot;
}

/// `draft/state`：草稿后台投递状态发生变迁（`sending` → `sent` / `failed` / `unknown`）时广播。
/// API 层按 `drafts_read` capability 过滤后推送至控制道。
pub struct DraftStateChanged;

impl EmitEvent for DraftStateChanged {
    type Args = DraftStateEvent;
}
