//! oauth_flow：专用 `axum` 根路径（`GET /`）回环回调监听、OAuth2 PKCE 授权状态机与
//! 会话绑定短命句柄（`oauth_grant_id`）。
//!
//! 安全不变量（P0 #5 & #6 / P1）：
//! - **精确根路径回环监听**：独占绑定 `127.0.0.1:0`（与 `/rpc` 彻底隔离），仅监听 `GET /`
//!   （绝非 `/callback`），与已注册 `http://127.0.0.1` 精确匹配；`authorize` URL 与 `token`
//!   POST 严格复用同一条 `http://127.0.0.1:<actual_port>`；
//! - **密码学与回调防护**：`state`、PKCE `code_verifier`（S256 / base64url 无填充 / `Zeroizing`）
//!   与 `nonce` 各自 32 字节真随机；严格校验 `Host: 127.0.0.1:<port>`、唯一 `state` 与
//!   `code`/`error`；**错误 `state` / 错误 `Host` / 非法查询绝不消费或取消有效流程**；
//! - **有界并发与一次性原子状态机**：短 TTL（默认 5 分钟）、全局与每会话并发上限、
//!   `Pending -> Exchanging -> Authorized | Failed` 一次性原子切换；完成、取消、过期、
//!   IPC 会话断开或守护进程关闭立即停用临时监听、丢弃迟到换票结果并清理未消费句柄；
//! - **静态无脚本 HTML 响应**：零 `<script>`、零外链、零查询参数反射，附带
//!   `Cache-Control: no-store`、`Referrer-Policy: no-referrer`、严格 CSP 与 `Connection: close`；
//! - **身份验证与零泄密**：经 PR 1 有界 `hyper` HTTPS 客户端（走 `ProxyService`）换票并做
//!   JWKS + `nonce` + `aud` + 租户 `iss` 校验；重授权严格比对 `issuer + sub` 拒绝静默换号；
//!   `access_token`、`refresh_token`、`id_token`、`code`、`code_verifier` 永不离开 `maild` 内存。

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::header::{
    CACHE_CONTROL, CONNECTION, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, PRAGMA,
    REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use base64::Engine as _;
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use zeroize::Zeroizing;

use crate::account_catalog::{OAuthAccountRef, SecurityMode, MAX_OAUTH_SECRET_BYTES};
use crate::oauth::{
    exchange_authorization_code, OAuthError, OAuthErrorKind, OAuthMailScope, OAuthTokenService,
    MICROSOFT_PROVIDER_ID,
};
use crate::plugin_identity::Principal;

// —— 有界常量 ——

/// 默认单次浏览器授权流程 TTL（5 分钟）。
pub const DEFAULT_FLOW_TTL: Duration = Duration::from_secs(300);
/// 授权完成后短命 `oauth_grant_id` 的默认 TTL（10 分钟；会话断开/关停时提前失效）。
pub const DEFAULT_GRANT_TTL: Duration = Duration::from_secs(600);
/// 全局同时活跃（未进入终态）授权流程上限。
pub const MAX_ACTIVE_FLOWS_GLOBAL: usize = 8;
/// 单 IPC 会话同时活跃授权流程上限。
pub const MAX_ACTIVE_FLOWS_PER_SESSION: usize = 4;
/// 内存中保留的已完结流程历史上限（防止无限增长）。
const MAX_RETAINED_FLOWS: usize = 64;
/// 内存中未消费 grant 句柄上限。
const MAX_PENDING_GRANTS: usize = 16;
/// 最近已消费 grant 记录上限（用于区分“重复消费”与“未知句柄”）。
const MAX_CONSUMED_GRANT_HISTORY: usize = 64;
/// 回环回调查询串最大字节长度。
const MAX_CALLBACK_QUERY_BYTES: usize = 8192;
/// 授权码最大字节长度。
const MAX_AUTH_CODE_BYTES: usize = 4096;
/// `email_hint` 最大字节长度。
const MAX_EMAIL_HINT_BYTES: usize = 320;
/// Microsoft 个人账户（MSA）在 Entra ID v2 ID Token 中的固定租户 ID。
pub const MICROSOFT_CONSUMER_TENANT_ID: &str = "9188040d-6c67-4c5b-b112-36a304b66dad";

// —— 静态 XSS 免疫 HTML 响应（零脚本、零外链、零查询参数反射） ——

const CALLBACK_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'";

const HTML_CALLBACK_RECEIVED: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Authorization Received</title>
<style>
body{font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif;background:#f6f7f9;color:#111827;margin:0;display:flex;align-items:center;justify-content:center;min-height:100vh}
main{background:#fff;border:1px solid #e5e7eb;border-radius:12px;padding:28px 32px;max-width:420px;text-align:center;box-shadow:0 4px 16px rgba(0,0,0,.06)}
h1{font-size:18px;margin:0 0 10px}
p{font-size:14px;line-height:1.6;color:#4b5563;margin:0}
</style>
</head>
<body>
<main>
<h1>Authorization received</h1>
<p>You may close this browser tab and return to the application.</p>
</main>
</body>
</html>"#;

const HTML_CALLBACK_DENIED: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Authorization Not Completed</title>
<style>
body{font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif;background:#f6f7f9;color:#111827;margin:0;display:flex;align-items:center;justify-content:center;min-height:100vh}
main{background:#fff;border:1px solid #e5e7eb;border-radius:12px;padding:28px 32px;max-width:420px;text-align:center;box-shadow:0 4px 16px rgba(0,0,0,.06)}
h1{font-size:18px;margin:0 0 10px}
p{font-size:14px;line-height:1.6;color:#4b5563;margin:0}
</style>
</head>
<body>
<main>
<h1>Authorization was not completed</h1>
<p>You may close this browser tab and return to the application.</p>
</main>
</body>
</html>"#;

const HTML_CALLBACK_INVALID: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Invalid Request</title>
<style>
body{font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif;background:#f6f7f9;color:#111827;margin:0;display:flex;align-items:center;justify-content:center;min-height:100vh}
main{background:#fff;border:1px solid #e5e7eb;border-radius:12px;padding:28px 32px;max-width:420px;text-align:center;box-shadow:0 4px 16px rgba(0,0,0,.06)}
h1{font-size:18px;margin:0 0 10px}
p{font-size:14px;line-height:1.6;color:#4b5563;margin:0}
</style>
</head>
<body>
<main>
<h1>Invalid authorization callback</h1>
<p>This request does not match an active authorization session. You may close this tab.</p>
</main>
</body>
</html>"#;

const HTML_CALLBACK_COMPLETED: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Session Completed</title>
<style>
body{font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif;background:#f6f7f9;color:#111827;margin:0;display:flex;align-items:center;justify-content:center;min-height:100vh}
main{background:#fff;border:1px solid #e5e7eb;border-radius:12px;padding:28px 32px;max-width:420px;text-align:center;box-shadow:0 4px 16px rgba(0,0,0,.06)}
h1{font-size:18px;margin:0 0 10px}
p{font-size:14px;line-height:1.6;color:#4b5563;margin:0}
</style>
</head>
<body>
<main>
<h1>Authorization already completed or expired</h1>
<p>You may close this browser tab and return to the application.</p>
</main>
</body>
</html>"#;

fn static_html_response(status: StatusCode, body: &'static str) -> Response {
    let mut response = (status, body).into_response();
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(PRAGMA, HeaderValue::from_static("no-cache"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CALLBACK_CSP),
    );
    headers.insert(CONNECTION, HeaderValue::from_static("close"));
    response
}

// —— 对外安全 DTO（零秘密） ——

/// 授权流程用途：新建账户或重授权既有账户（含版本与主体绑定）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OAuthFlowPurpose {
    Create,
    Reauth {
        account_id: String,
        expected_revision: u64,
        /// 既有 OAuth2 账户的稳定 `(issuer, subject)` 绑定；重授权时拒绝静默换号。
        expected_identity: Option<(String, String)>,
    },
}

/// 识别出的账户类别（用于个人版与 M365 SMTP 主机分流）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OAuthAccountKind {
    Personal,
    WorkOrSchool,
    Generic,
}

impl OAuthAccountKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            OAuthAccountKind::Personal => "personal",
            OAuthAccountKind::WorkOrSchool => "work_or_school",
            OAuthAccountKind::Generic => "generic",
        }
    }
}

/// 推荐的已批准邮件服务器端点（供 CLI 与 Studio 向导预填）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecommendedEndpoint {
    pub server: String,
    pub port: u16,
    pub security: SecurityMode,
}

/// `oauthStart` 的安全返回结果（绝不含 `code_verifier` 或任何令牌）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OAuthStartOutcome {
    pub flow_id: String,
    pub provider: String,
    pub authorize_url: String,
    pub redirect_uri: String,
    pub expires_at: u64,
}

/// 授权失败的稳定枚举码（绝不透传上游原文或 `error_description`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OAuthFlowErrorCode {
    AccessDenied,
    ConsentRequired,
    ProviderError,
    ProviderUnavailable,
    RateLimited,
    NetworkFailed,
    TlsFailed,
    ProxyFailed,
    Timeout,
    RedirectRejected,
    ResponseTooLarge,
    InvalidResponse,
    MissingRefreshToken,
    MissingScope,
    CredentialOversize,
    IdTokenInvalid,
    AccountMismatch,
}

impl OAuthFlowErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            OAuthFlowErrorCode::AccessDenied => "access_denied",
            OAuthFlowErrorCode::ConsentRequired => "consent_required",
            OAuthFlowErrorCode::ProviderError => "provider_error",
            OAuthFlowErrorCode::ProviderUnavailable => "provider_unavailable",
            OAuthFlowErrorCode::RateLimited => "rate_limited",
            OAuthFlowErrorCode::NetworkFailed => "network_failed",
            OAuthFlowErrorCode::TlsFailed => "tls_failed",
            OAuthFlowErrorCode::ProxyFailed => "proxy_failed",
            OAuthFlowErrorCode::Timeout => "timeout",
            OAuthFlowErrorCode::RedirectRejected => "redirect_rejected",
            OAuthFlowErrorCode::ResponseTooLarge => "response_too_large",
            OAuthFlowErrorCode::InvalidResponse => "invalid_response",
            OAuthFlowErrorCode::MissingRefreshToken => "missing_refresh_token",
            OAuthFlowErrorCode::MissingScope => "missing_scope",
            OAuthFlowErrorCode::CredentialOversize => "credential_oversize",
            OAuthFlowErrorCode::IdTokenInvalid => "id_token_invalid",
            OAuthFlowErrorCode::AccountMismatch => "account_mismatch",
        }
    }

    pub const fn fixed_message(self) -> &'static str {
        match self {
            OAuthFlowErrorCode::AccessDenied => "用户拒绝或取消了授权同意",
            OAuthFlowErrorCode::ConsentRequired => "该账户需要管理员或用户重新同意授权",
            OAuthFlowErrorCode::ProviderError => "OAuth2 服务商拒绝了本次授权请求",
            OAuthFlowErrorCode::ProviderUnavailable => "OAuth2 令牌服务暂时不可用，请稍后重试",
            OAuthFlowErrorCode::RateLimited => "OAuth2 服务限流，请稍后重试",
            OAuthFlowErrorCode::NetworkFailed => "连接 OAuth2 服务失败",
            OAuthFlowErrorCode::TlsFailed => "OAuth2 源站 TLS 证书或主机名校验失败",
            OAuthFlowErrorCode::ProxyFailed => "经代理连接 OAuth2 服务失败",
            OAuthFlowErrorCode::Timeout => "OAuth2 换票或公钥获取超时",
            OAuthFlowErrorCode::RedirectRejected => "OAuth2 端点返回了重定向，已拒绝",
            OAuthFlowErrorCode::ResponseTooLarge => "OAuth2 服务响应超过安全大小上限",
            OAuthFlowErrorCode::InvalidResponse => "OAuth2 服务返回了无效响应",
            OAuthFlowErrorCode::MissingRefreshToken => "授权响应缺少 refresh_token，请重新同意授权",
            OAuthFlowErrorCode::MissingScope => "OAuth2 授权缺少必需的 IMAP 邮件访问权限范围",
            OAuthFlowErrorCode::CredentialOversize => "OAuth2 刷新令牌超过存储字节上限",
            OAuthFlowErrorCode::IdTokenInvalid => "OAuth2 ID Token 签名或声明校验失败",
            OAuthFlowErrorCode::AccountMismatch => "登录账户与待重授权的原账户主体不一致，已拒绝切换",
        }
    }

    fn from_oauth_error(error: &OAuthError) -> Self {
        match error.kind {
            OAuthErrorKind::RateLimited => OAuthFlowErrorCode::RateLimited,
            OAuthErrorKind::ProviderUnavailable => OAuthFlowErrorCode::ProviderUnavailable,
            OAuthErrorKind::NetworkFailed => OAuthFlowErrorCode::NetworkFailed,
            OAuthErrorKind::TlsFailed => OAuthFlowErrorCode::TlsFailed,
            OAuthErrorKind::ProxyFailed => OAuthFlowErrorCode::ProxyFailed,
            OAuthErrorKind::Timeout => OAuthFlowErrorCode::Timeout,
            OAuthErrorKind::RedirectRejected => OAuthFlowErrorCode::RedirectRejected,
            OAuthErrorKind::ResponseTooLarge => OAuthFlowErrorCode::ResponseTooLarge,
            OAuthErrorKind::MissingRefreshToken => OAuthFlowErrorCode::MissingRefreshToken,
            OAuthErrorKind::MissingScope => OAuthFlowErrorCode::MissingScope,
            OAuthErrorKind::CredentialOversize => OAuthFlowErrorCode::CredentialOversize,
            OAuthErrorKind::IdTokenInvalid => OAuthFlowErrorCode::IdTokenInvalid,
            OAuthErrorKind::ReauthRequired => OAuthFlowErrorCode::ConsentRequired,
            OAuthErrorKind::InvalidResponse
            | OAuthErrorKind::UnsupportedPlatform
            | OAuthErrorKind::InvalidClientId
            | OAuthErrorKind::UnknownProvider
            | OAuthErrorKind::EndpointNotApproved
            | OAuthErrorKind::CredentialLocked
            | OAuthErrorKind::CredentialMissing
            | OAuthErrorKind::CredentialStoreFailed
            | OAuthErrorKind::AccountInactive => OAuthFlowErrorCode::InvalidResponse,
        }
    }
}

/// `oauthStatus` 返回的会话私有安全视图（绝不含令牌与授权码）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum OAuthFlowStatusView {
    Pending {
        flow_id: String,
        expires_at: u64,
    },
    Exchanging {
        flow_id: String,
        expires_at: u64,
    },
    Authorized {
        flow_id: String,
        oauth_grant_id: String,
        provider: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        email: Option<String>,
        issuer: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        subject_hint: Option<String>,
        account_kind: OAuthAccountKind,
        #[serde(skip_serializing_if = "Option::is_none")]
        recommended_imap: Option<RecommendedEndpoint>,
        #[serde(skip_serializing_if = "Option::is_none")]
        recommended_smtp: Option<RecommendedEndpoint>,
        expires_at: u64,
    },
    Failed {
        flow_id: String,
        code: OAuthFlowErrorCode,
        message: String,
    },
    Cancelled {
        flow_id: String,
    },
    Expired {
        flow_id: String,
    },
}

/// 流程 / 句柄操作错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OAuthFlowError {
    UnsupportedPlatform(String),
    Invalid(String),
    NotFound(String),
    Forbidden(String),
    Conflict(String),
    TooManyActive(String),
    Unavailable(String),
    Internal(String),
}

impl fmt::Display for OAuthFlowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OAuthFlowError::UnsupportedPlatform(msg)
            | OAuthFlowError::Invalid(msg)
            | OAuthFlowError::NotFound(msg)
            | OAuthFlowError::Forbidden(msg)
            | OAuthFlowError::Conflict(msg)
            | OAuthFlowError::TooManyActive(msg)
            | OAuthFlowError::Unavailable(msg)
            | OAuthFlowError::Internal(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for OAuthFlowError {}

// —— 借用与原子认领的 Grant 视图（仅在 maild 内部流转，Debug 脱敏） ——

/// `probeAccount` 借用的短期授权快照（不消费句柄）。
pub struct BorrowedOAuthGrant {
    pub grant_id: String,
    pub provider: String,
    pub client_id: String,
    pub issuer: String,
    pub subject: String,
    pub email: Option<String>,
    pub account_kind: OAuthAccountKind,
    pub access_token: Zeroizing<String>,
    pub granted_scopes: Vec<String>,
    pub purpose: OAuthFlowPurpose,
}

impl BorrowedOAuthGrant {
    pub fn has_scope(&self, required_scope: &str) -> bool {
        self.granted_scopes.is_empty()
            || self
                .granted_scopes
                .iter()
                .any(|s| s.eq_ignore_ascii_case(required_scope))
    }

    pub fn oauth_account_ref(&self, credential_generation: u32) -> OAuthAccountRef {
        OAuthAccountRef {
            provider: self.provider.clone(),
            client_id: self.client_id.clone(),
            issuer: self.issuer.clone(),
            subject: self.subject.clone(),
            credential_generation,
        }
    }
}

impl fmt::Debug for BorrowedOAuthGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BorrowedOAuthGrant")
            .field("grant_id", &self.grant_id)
            .field("provider", &self.provider)
            .field("client_id", &self.client_id)
            .field("issuer", &self.issuer)
            .field("account_kind", &self.account_kind)
            .field("access_token", &"[redacted]")
            .finish()
    }
}

/// `createAccount` / `updateAccount` 原子认领的授权句柄（RAII 守卫）。
///
/// - 认领期间阻塞同句柄的并发重复提交；
/// - 持久化成功后调用 [`ClaimedOAuthGrant::consume`] 永久消费并销毁内存中的令牌；
/// - 若前置探测失败或任务取消导致未消费即 drop，自动释放认领锁（会话仍活跃且未过期时可重试，
///   例如 SMTP 被组织策略禁用后改为仅收信保存）。
pub struct ClaimedOAuthGrant {
    manager_state: Arc<Mutex<FlowManagerState>>,
    pub grant_id: String,
    pub provider: String,
    pub client_id: String,
    pub issuer: String,
    pub subject: String,
    pub email: Option<String>,
    pub account_kind: OAuthAccountKind,
    pub access_token: Zeroizing<String>,
    pub access_token_expires_at: Instant,
    pub refresh_token: Zeroizing<String>,
    pub granted_scopes: Vec<String>,
    pub purpose: OAuthFlowPurpose,
    consumed: bool,
}

impl ClaimedOAuthGrant {
    pub fn has_scope(&self, required_scope: &str) -> bool {
        self.granted_scopes.is_empty()
            || self
                .granted_scopes
                .iter()
                .any(|s| s.eq_ignore_ascii_case(required_scope))
    }

    pub fn oauth_account_ref(&self, credential_generation: u32) -> OAuthAccountRef {
        OAuthAccountRef {
            provider: self.provider.clone(),
            client_id: self.client_id.clone(),
            issuer: self.issuer.clone(),
            subject: self.subject.clone(),
            credential_generation,
        }
    }

    /// 持久化与目录发布成功后永久消费本句柄。
    pub fn consume(mut self) {
        self.consumed = true;
        let mut state = self.manager_state.lock().unwrap();
        state.grants.remove(&self.grant_id);
        state.record_consumed_grant(&self.grant_id);
    }
}

impl Drop for ClaimedOAuthGrant {
    fn drop(&mut self) {
        if !self.consumed {
            if let Ok(mut state) = self.manager_state.lock() {
                if let Some(entry) = state.grants.get_mut(&self.grant_id) {
                    entry.claimed = false;
                }
            }
        }
    }
}

impl fmt::Debug for ClaimedOAuthGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClaimedOAuthGrant")
            .field("grant_id", &self.grant_id)
            .field("provider", &self.provider)
            .field("client_id", &self.client_id)
            .field("issuer", &self.issuer)
            .field("account_kind", &self.account_kind)
            .field("access_token", &"[redacted]")
            .field("refresh_token", &"[redacted]")
            .finish()
    }
}

// —— 内部状态机 ——

#[allow(clippy::large_enum_variant)]
enum FlowPhase {
    Pending,
    Exchanging,
    Authorized {
        oauth_grant_id: String,
        email: Option<String>,
        issuer: String,
        subject_hint: Option<String>,
        account_kind: OAuthAccountKind,
        recommended_imap: Option<RecommendedEndpoint>,
        recommended_smtp: Option<RecommendedEndpoint>,
        grant_expires_at_unix: u64,
    },
    Failed {
        code: OAuthFlowErrorCode,
    },
    Cancelled,
    Expired,
}

impl FlowPhase {
    fn is_active(&self) -> bool {
        matches!(self, FlowPhase::Pending | FlowPhase::Exchanging)
    }
}

struct FlowEntry {
    flow_id: String,
    owner_session_id: u64,
    owner_principal: Principal,
    provider: String,
    client_id: String,
    redirect_uri: String,
    expected_host: String,
    purpose: OAuthFlowPurpose,
    created_at: Instant,
    expires_at: Instant,
    expires_at_unix: u64,
    state_secret: Zeroizing<String>,
    code_verifier: Option<Zeroizing<String>>,
    nonce: Zeroizing<String>,
    phase: FlowPhase,
    listener_shutdown: Option<oneshot::Sender<()>>,
    listener_task: Option<tokio::task::JoinHandle<()>>,
    exchange_task: Option<tokio::task::JoinHandle<()>>,
    expiry_task: Option<tokio::task::JoinHandle<()>>,
}

impl FlowEntry {
    fn stop_listener_and_timers(&mut self) {
        if let Some(tx) = self.listener_shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.expiry_task.take() {
            handle.abort();
        }
    }

    fn abort_all_tasks(&mut self) {
        self.stop_listener_and_timers();
        if let Some(handle) = self.exchange_task.take() {
            handle.abort();
        }
        if let Some(handle) = self.listener_task.take() {
            handle.abort();
        }
        self.code_verifier = None;
    }

    fn status_view(&self) -> OAuthFlowStatusView {
        match &self.phase {
            FlowPhase::Pending => OAuthFlowStatusView::Pending {
                flow_id: self.flow_id.clone(),
                expires_at: self.expires_at_unix,
            },
            FlowPhase::Exchanging => OAuthFlowStatusView::Exchanging {
                flow_id: self.flow_id.clone(),
                expires_at: self.expires_at_unix,
            },
            FlowPhase::Authorized {
                oauth_grant_id,
                email,
                issuer,
                subject_hint,
                account_kind,
                recommended_imap,
                recommended_smtp,
                grant_expires_at_unix,
            } => OAuthFlowStatusView::Authorized {
                flow_id: self.flow_id.clone(),
                oauth_grant_id: oauth_grant_id.clone(),
                provider: self.provider.clone(),
                email: email.clone(),
                issuer: issuer.clone(),
                subject_hint: subject_hint.clone(),
                account_kind: *account_kind,
                recommended_imap: recommended_imap.clone(),
                recommended_smtp: recommended_smtp.clone(),
                expires_at: *grant_expires_at_unix,
            },
            FlowPhase::Failed { code } => OAuthFlowStatusView::Failed {
                flow_id: self.flow_id.clone(),
                code: *code,
                message: code.fixed_message().to_string(),
            },
            FlowPhase::Cancelled => OAuthFlowStatusView::Cancelled {
                flow_id: self.flow_id.clone(),
            },
            FlowPhase::Expired => OAuthFlowStatusView::Expired {
                flow_id: self.flow_id.clone(),
            },
        }
    }
}

struct GrantEntry {
    grant_id: String,
    flow_id: String,
    owner_session_id: u64,
    owner_principal: Principal,
    provider: String,
    client_id: String,
    issuer: String,
    subject: String,
    email: Option<String>,
    account_kind: OAuthAccountKind,
    purpose: OAuthFlowPurpose,
    access_token: Zeroizing<String>,
    access_token_expires_at: Instant,
    refresh_token: Zeroizing<String>,
    granted_scopes: Vec<String>,
    created_at: Instant,
    expires_at: Instant,
    claimed: bool,
}

#[derive(Default)]
struct FlowManagerState {
    shutting_down: bool,
    flows: HashMap<String, FlowEntry>,
    grants: HashMap<String, GrantEntry>,
    consumed_grants: VecDeque<String>,
}

impl FlowManagerState {
    fn record_consumed_grant(&mut self, grant_id: &str) {
        if self.consumed_grants.len() >= MAX_CONSUMED_GRANT_HISTORY {
            self.consumed_grants.pop_front();
        }
        self.consumed_grants.push_back(grant_id.to_string());
    }

    fn was_consumed(&self, grant_id: &str) -> bool {
        self.consumed_grants.iter().any(|id| id == grant_id)
    }

    fn prune_expired_locked(&mut self, now: Instant) {
        let expired_flow_ids: Vec<String> = self
            .flows
            .iter()
            .filter(|(_, entry)| entry.phase.is_active() && now >= entry.expires_at)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired_flow_ids {
            if let Some(entry) = self.flows.get_mut(&id) {
                entry.phase = FlowPhase::Expired;
                entry.abort_all_tasks();
            }
        }
        self.grants.retain(|_, grant| now < grant.expires_at);

        while self.flows.len() > MAX_RETAINED_FLOWS {
            let candidate = self
                .flows
                .iter()
                .filter(|(_, entry)| !entry.phase.is_active())
                .min_by_key(|(_, entry)| entry.created_at)
                .map(|(id, _)| id.clone());
            match candidate {
                Some(id) => {
                    self.flows.remove(&id);
                }
                None => break,
            }
        }
    }
}

/// 守护进程 OAuth2 授权流程与短命句柄管理器。
pub struct OAuthFlowManager {
    oauth: Arc<OAuthTokenService>,
    flow_ttl: Duration,
    grant_ttl: Duration,
    state: Arc<Mutex<FlowManagerState>>,
}

impl OAuthFlowManager {
    pub fn new(oauth: Arc<OAuthTokenService>) -> Self {
        Self {
            oauth,
            flow_ttl: DEFAULT_FLOW_TTL,
            grant_ttl: DEFAULT_GRANT_TTL,
            state: Arc::new(Mutex::new(FlowManagerState::default())),
        }
    }

    /// 测试缝：覆盖流程与 grant TTL。
    pub fn with_ttls(mut self, flow_ttl: Duration, grant_ttl: Duration) -> Self {
        self.flow_ttl = flow_ttl;
        self.grant_ttl = grant_ttl;
        self
    }

    /// 平台凭据存储前置检查（P1）：不支持的平台在绑定监听或打开浏览器前直接失败。
    pub fn check_storage_supported(&self) -> Result<(), OAuthFlowError> {
        self.oauth
            .store()
            .check_oauth_storage_supported()
            .map_err(|err| OAuthFlowError::UnsupportedPlatform(err.to_string()))
    }

    /// 启动新的浏览器授权流程：
    /// 1. 前置检查平台凭据库、provider、client_id、并发上限与 `email_hint`；
    /// 2. 独占绑定 `127.0.0.1:0` 启动专用 `axum` 仅 `GET /` 监听；
    /// 3. 生成 32 字节随机 `state` / PKCE `code_verifier` / `nonce`，返回安全授权 URL。
    #[allow(clippy::too_many_arguments)]
    pub async fn start_flow(
        self: &Arc<Self>,
        session_id: u64,
        principal: Principal,
        provider: &str,
        purpose: OAuthFlowPurpose,
        email_hint: Option<&str>,
        client_id_override: Option<&str>,
    ) -> Result<OAuthStartOutcome, OAuthFlowError> {
        self.check_storage_supported()?;

        let spec = self
            .oauth
            .registry()
            .get(provider)
            .ok_or_else(|| OAuthFlowError::Invalid(format!("不支持的 OAuth2 服务商: {provider}")))?
            .clone();

        let client_id = spec
            .resolve_client_id(client_id_override)
            .map_err(|err| OAuthFlowError::Invalid(err.fixed_message().to_string()))?;

        let validated_hint = match email_hint.map(str::trim).filter(|s| !s.is_empty()) {
            Some(hint) => {
                if hint.len() > MAX_EMAIL_HINT_BYTES
                    || hint.chars().any(|c| c.is_control() || c.is_whitespace())
                {
                    return Err(OAuthFlowError::Invalid("email_hint 格式无效".into()));
                }
                Some(hint.to_string())
            }
            None => None,
        };

        // 并发上限与关停检查（绑定端口之前）
        {
            let mut state = self.state.lock().unwrap();
            if state.shutting_down {
                return Err(OAuthFlowError::Unavailable("OAuth2 授权服务正在关闭".into()));
            }
            state.prune_expired_locked(Instant::now());
            let active_global = state.flows.values().filter(|f| f.phase.is_active()).count();
            if active_global >= MAX_ACTIVE_FLOWS_GLOBAL {
                return Err(OAuthFlowError::TooManyActive(
                    "同时进行的 OAuth2 授权流程已达全局上限，请取消或等待现有流程完成".into(),
                ));
            }
            let active_session = state
                .flows
                .values()
                .filter(|f| f.owner_session_id == session_id && f.phase.is_active())
                .count();
            if active_session >= MAX_ACTIVE_FLOWS_PER_SESSION {
                return Err(OAuthFlowError::TooManyActive(
                    "当前会话进行中的 OAuth2 授权流程过多，请先取消未完成的流程".into(),
                ));
            }
        }

        // 生成 32 字节真随机 state / PKCE code_verifier / nonce 与 flow_id
        let flow_id = format!("oauth_flow_{}", random_b64url(16)?);
        let state_secret = Zeroizing::new(random_b64url(32)?);
        let code_verifier = Zeroizing::new(random_b64url(32)?);
        let code_challenge = pkce_s256_challenge(&code_verifier);
        let nonce = Zeroizing::new(random_b64url(32)?);

        // 独占绑定 127.0.0.1:0（与 /rpc 彻底分离）
        let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .map_err(|err| OAuthFlowError::Internal(format!("绑定回环回调端口失败: {err}")))?;
        let local_addr = listener
            .local_addr()
            .map_err(|err| OAuthFlowError::Internal(format!("读取回环回调端口失败: {err}")))?;
        let port = local_addr.port();
        // 与已注册 http://127.0.0.1 精确匹配的根路径 redirect_uri（不含 /callback，不含末尾斜杠）
        let redirect_uri = format!("http://127.0.0.1:{port}");
        let expected_host = format!("127.0.0.1:{port}");

        let authorize_url = spec
            .build_authorize_url(
                &client_id,
                &redirect_uri,
                &state_secret,
                &code_challenge,
                &nonce,
                validated_hint.as_deref(),
            )
            .map_err(|err| OAuthFlowError::Invalid(err.fixed_message().to_string()))?;

        let now = Instant::now();
        let expires_at = now + self.flow_ttl;
        let expires_at_unix = unix_now_secs().saturating_add(self.flow_ttl.as_secs().max(1));

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let callback_state = CallbackRouteState {
            manager: Arc::clone(self),
            flow_id: flow_id.clone(),
        };
        let router = build_callback_router(callback_state);

        let listener_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
        });

        let expiry_manager = Arc::clone(self);
        let expiry_flow_id = flow_id.clone();
        let flow_ttl = self.flow_ttl;
        let expiry_task = tokio::spawn(async move {
            tokio::time::sleep(flow_ttl).await;
            expiry_manager.expire_flow(&expiry_flow_id);
        });

        {
            let mut state = self.state.lock().unwrap();
            if state.shutting_down {
                let _ = shutdown_tx.send(());
                listener_task.abort();
                expiry_task.abort();
                return Err(OAuthFlowError::Unavailable("OAuth2 授权服务正在关闭".into()));
            }
            state.flows.insert(
                flow_id.clone(),
                FlowEntry {
                    flow_id: flow_id.clone(),
                    owner_session_id: session_id,
                    owner_principal: principal,
                    provider: spec.id,
                    client_id,
                    redirect_uri: redirect_uri.clone(),
                    expected_host,
                    purpose,
                    created_at: now,
                    expires_at,
                    expires_at_unix,
                    state_secret,
                    code_verifier: Some(code_verifier),
                    nonce,
                    phase: FlowPhase::Pending,
                    listener_shutdown: Some(shutdown_tx),
                    listener_task: Some(listener_task),
                    exchange_task: None,
                    expiry_task: Some(expiry_task),
                },
            );
        }

        Ok(OAuthStartOutcome {
            flow_id,
            provider: provider.to_string(),
            authorize_url,
            redirect_uri,
            expires_at: expires_at_unix,
        })
    }

    /// 查询本会话所拥有流程的安全状态（跨会话/跨主体一律拒绝）。
    pub fn flow_status(
        &self,
        session_id: u64,
        principal: &Principal,
        flow_id: &str,
    ) -> Result<OAuthFlowStatusView, OAuthFlowError> {
        let mut state = self.state.lock().unwrap();
        state.prune_expired_locked(Instant::now());
        let entry = state
            .flows
            .get(flow_id)
            .ok_or_else(|| OAuthFlowError::NotFound("OAuth2 授权流程不存在或已失效".into()))?;
        if entry.owner_session_id != session_id || &entry.owner_principal != principal {
            return Err(OAuthFlowError::Forbidden(
                "无权访问其他会话发起的 OAuth2 授权流程".into(),
            ));
        }
        Ok(entry.status_view())
    }

    /// 取消本会话所拥有的授权流程，关闭回环监听，作废在途换票与未消费 grant。
    pub fn cancel_flow(
        &self,
        session_id: u64,
        principal: &Principal,
        flow_id: &str,
    ) -> Result<bool, OAuthFlowError> {
        let mut state = self.state.lock().unwrap();
        state.prune_expired_locked(Instant::now());
        let entry = state
            .flows
            .get_mut(flow_id)
            .ok_or_else(|| OAuthFlowError::NotFound("OAuth2 授权流程不存在或已失效".into()))?;
        if entry.owner_session_id != session_id || &entry.owner_principal != principal {
            return Err(OAuthFlowError::Forbidden(
                "无权取消其他会话发起的 OAuth2 授权流程".into(),
            ));
        }
        let was_active_or_authorized = entry.phase.is_active()
            || matches!(entry.phase, FlowPhase::Authorized { .. });
        entry.phase = FlowPhase::Cancelled;
        entry.abort_all_tasks();
        state
            .grants
            .retain(|_, grant| grant.flow_id != flow_id || grant.owner_session_id != session_id);
        Ok(was_active_or_authorized)
    }

    /// IPC 会话断开时立即取消该会话所有活跃流程、关闭监听并清除未消费 grant。
    pub fn cancel_session(&self, session_id: u64) {
        let mut state = self.state.lock().unwrap();
        for entry in state.flows.values_mut() {
            if entry.owner_session_id == session_id {
                if entry.phase.is_active() {
                    entry.phase = FlowPhase::Cancelled;
                }
                entry.abort_all_tasks();
            }
        }
        state
            .grants
            .retain(|_, grant| grant.owner_session_id != session_id);
    }

    /// 守护进程关停/重启时中止全部活跃流程、临时监听与未消费 grant。
    pub fn shutdown(&self) {
        let mut state = self.state.lock().unwrap();
        state.shutting_down = true;
        for entry in state.flows.values_mut() {
            if entry.phase.is_active() {
                entry.phase = FlowPhase::Cancelled;
            }
            entry.abort_all_tasks();
        }
        state.grants.clear();
    }

    /// `probeAccount` 借用 `oauth_grant_id`（不消费），校验会话/主体/用途与有效期。
    pub fn borrow_grant(
        &self,
        session_id: u64,
        principal: &Principal,
        grant_id: &str,
        target_account: Option<(&str, u64)>,
    ) -> Result<BorrowedOAuthGrant, OAuthFlowError> {
        let mut state = self.state.lock().unwrap();
        state.prune_expired_locked(Instant::now());
        if state.was_consumed(grant_id) {
            return Err(OAuthFlowError::Conflict(
                "OAuth2 授权句柄已被消费，请重新授权".into(),
            ));
        }
        let grant = state
            .grants
            .get(grant_id)
            .ok_or_else(|| OAuthFlowError::NotFound("OAuth2 授权句柄不存在或已过期".into()))?;
        validate_grant_access(grant, session_id, principal, target_account)?;
        if grant.claimed {
            return Err(OAuthFlowError::Conflict(
                "OAuth2 授权句柄正在被提交保存，请勿并发重复操作".into(),
            ));
        }
        Ok(BorrowedOAuthGrant {
            grant_id: grant.grant_id.clone(),
            provider: grant.provider.clone(),
            client_id: grant.client_id.clone(),
            issuer: grant.issuer.clone(),
            subject: grant.subject.clone(),
            email: grant.email.clone(),
            account_kind: grant.account_kind,
            access_token: grant.access_token.clone(),
            granted_scopes: grant.granted_scopes.clone(),
            purpose: grant.purpose.clone(),
        })
    }

    /// `createAccount` / `updateAccount` 原子认领 `oauth_grant_id`（阻塞并发重复提交）。
    pub fn claim_grant(
        &self,
        session_id: u64,
        principal: &Principal,
        grant_id: &str,
        target_account: Option<(&str, u64)>,
    ) -> Result<ClaimedOAuthGrant, OAuthFlowError> {
        let mut state = self.state.lock().unwrap();
        if state.shutting_down {
            return Err(OAuthFlowError::Unavailable("OAuth2 授权服务正在关闭".into()));
        }
        state.prune_expired_locked(Instant::now());
        if state.was_consumed(grant_id) {
            return Err(OAuthFlowError::Conflict(
                "OAuth2 授权句柄已被消费，请勿重复保存".into(),
            ));
        }
        let grant = state
            .grants
            .get_mut(grant_id)
            .ok_or_else(|| OAuthFlowError::NotFound("OAuth2 授权句柄不存在或已过期".into()))?;
        validate_grant_access(grant, session_id, principal, target_account)?;
        if grant.claimed {
            return Err(OAuthFlowError::Conflict(
                "OAuth2 授权句柄已被认领或正在提交保存，请勿重复保存".into(),
            ));
        }
        grant.claimed = true;
        Ok(ClaimedOAuthGrant {
            manager_state: Arc::clone(&self.state),
            grant_id: grant.grant_id.clone(),
            provider: grant.provider.clone(),
            client_id: grant.client_id.clone(),
            issuer: grant.issuer.clone(),
            subject: grant.subject.clone(),
            email: grant.email.clone(),
            account_kind: grant.account_kind,
            access_token: grant.access_token.clone(),
            access_token_expires_at: grant.access_token_expires_at,
            refresh_token: grant.refresh_token.clone(),
            granted_scopes: grant.granted_scopes.clone(),
            purpose: grant.purpose.clone(),
            consumed: false,
        })
    }

    fn expire_flow(&self, flow_id: &str) {
        let mut state = self.state.lock().unwrap();
        if let Some(entry) = state.flows.get_mut(flow_id) {
            if entry.phase.is_active() {
                entry.phase = FlowPhase::Expired;
                entry.abort_all_tasks();
            }
        }
    }

    /// 处理回环 `GET /` 回调请求（纯状态转换 + 异步派发换票）。
    fn handle_callback(self: &Arc<Self>, flow_id: &str, headers: &HeaderMap, uri: &Uri) -> Response {
        // 1. 严格校验 Host 头：必须是精确的 `127.0.0.1:<port>`。错误 Host 不消费有效流程。
        let host_header = headers.get(HOST).and_then(|v| v.to_str().ok());
        let Some(host_str) = host_header else {
            return static_html_response(StatusCode::BAD_REQUEST, HTML_CALLBACK_INVALID);
        };

        // 2. 校验查询串长度与语法（绝不记录或反射任何参数）。
        let raw_query = uri.query().unwrap_or("");
        if raw_query.is_empty() || raw_query.len() > MAX_CALLBACK_QUERY_BYTES {
            return static_html_response(StatusCode::BAD_REQUEST, HTML_CALLBACK_INVALID);
        }
        let parsed = match parse_callback_query(raw_query) {
            Ok(parsed) => parsed,
            Err(()) => {
                return static_html_response(StatusCode::BAD_REQUEST, HTML_CALLBACK_INVALID);
            }
        };
        let Some(incoming_state) = parsed.state else {
            return static_html_response(StatusCode::BAD_REQUEST, HTML_CALLBACK_INVALID);
        };

        // 3. 在互斥锁下完成 Host 校验、常量时间 state 校验与一次性原子状态转移。
        struct ExchangePayload {
            provider: String,
            client_id: String,
            redirect_uri: String,
            code: Zeroizing<String>,
            code_verifier: Zeroizing<String>,
            nonce: Zeroizing<String>,
            purpose: OAuthFlowPurpose,
        }

        enum Action {
            Exchange(Box<ExchangePayload>),
            ErrorRecorded,
            InvalidStateOrHost,
            AlreadyTerminalOrInProgress,
        }

        let action = {
            let mut state = self.state.lock().unwrap();
            state.prune_expired_locked(Instant::now());
            let Some(entry) = state.flows.get_mut(flow_id) else {
                return static_html_response(StatusCode::GONE, HTML_CALLBACK_COMPLETED);
            };
            // Host 必须严格等于本流程绑定的 `127.0.0.1:<port>`（绝不消耗流程）。
            if host_str != entry.expected_host {
                Action::InvalidStateOrHost
            } else if !constant_time_str_eq(&incoming_state, &entry.state_secret) {
                // P0 铁律：错误 state 绝不能消费、失败或取消有效活跃流程！
                Action::InvalidStateOrHost
            } else if !matches!(entry.phase, FlowPhase::Pending) {
                // 重复回调（已在换票中、已完成、已取消或已过期）：直接拒绝，不改状态。
                Action::AlreadyTerminalOrInProgress
            } else if let Some(err_code) = parsed.error {
                let code = map_callback_error_code(&err_code);
                entry.phase = FlowPhase::Failed { code };
                entry.code_verifier = None;
                entry.stop_listener_and_timers();
                Action::ErrorRecorded
            } else if let Some(code) = parsed.code {
                if code.is_empty()
                    || code.len() > MAX_AUTH_CODE_BYTES
                    || code.chars().any(char::is_control)
                {
                    Action::InvalidStateOrHost
                } else if let Some(code_verifier) = entry.code_verifier.take() {
                    entry.phase = FlowPhase::Exchanging;
                    Action::Exchange(Box::new(ExchangePayload {
                        provider: entry.provider.clone(),
                        client_id: entry.client_id.clone(),
                        redirect_uri: entry.redirect_uri.clone(),
                        code,
                        code_verifier,
                        nonce: entry.nonce.clone(),
                        purpose: entry.purpose.clone(),
                    }))
                } else {
                    Action::AlreadyTerminalOrInProgress
                }
            } else {
                // 既无 code 也无 error，视作无效回调但不破坏有效流程。
                Action::InvalidStateOrHost
            }
        };

        match action {
            Action::InvalidStateOrHost => {
                static_html_response(StatusCode::BAD_REQUEST, HTML_CALLBACK_INVALID)
            }
            Action::AlreadyTerminalOrInProgress => {
                static_html_response(StatusCode::CONFLICT, HTML_CALLBACK_COMPLETED)
            }
            Action::ErrorRecorded => {
                static_html_response(StatusCode::OK, HTML_CALLBACK_DENIED)
            }
            Action::Exchange(payload) => {
                let ExchangePayload {
                    provider,
                    client_id,
                    redirect_uri,
                    code,
                    code_verifier,
                    nonce,
                    purpose,
                } = *payload;
                let manager = Arc::clone(self);
                let flow_id_owned = flow_id.to_string();
                let handle = tokio::spawn(async move {
                    manager
                        .run_token_exchange(
                            flow_id_owned,
                            provider,
                            client_id,
                            redirect_uri,
                            code,
                            code_verifier,
                            nonce,
                            purpose,
                        )
                        .await;
                });
                let mut state = self.state.lock().unwrap();
                if let Some(entry) = state.flows.get_mut(flow_id) {
                    if matches!(entry.phase, FlowPhase::Exchanging) {
                        entry.exchange_task = Some(handle);
                    } else {
                        // 在派发间隙流程已被取消或过期：立即中止换票任务。
                        handle.abort();
                    }
                } else {
                    handle.abort();
                }
                static_html_response(StatusCode::OK, HTML_CALLBACK_RECEIVED)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_token_exchange(
        self: Arc<Self>,
        flow_id: String,
        provider: String,
        client_id: String,
        redirect_uri: String,
        code: Zeroizing<String>,
        code_verifier: Zeroizing<String>,
        nonce: Zeroizing<String>,
        purpose: OAuthFlowPurpose,
    ) {
        let Some(spec) = self.oauth.registry().get(&provider).cloned() else {
            self.finish_flow_failed(&flow_id, OAuthFlowErrorCode::InvalidResponse);
            return;
        };
        let account_id_opt = match &purpose {
            OAuthFlowPurpose::Create => None,
            OAuthFlowPurpose::Reauth { account_id, .. } => Some(account_id.as_str()),
        };

        // 1. 经 PR 1 有界 hyper HTTPS 客户端（走全局代理规则）完成授权码换票。
        let granted = match exchange_authorization_code(
            &spec,
            &client_id,
            &code,
            &redirect_uri,
            &code_verifier,
            self.oauth.proxy().map(|p| p.as_ref()),
            account_id_opt,
            self.oauth.http_timeout(),
        )
        .await
        {
            Ok(granted) => granted,
            Err(error) => {
                self.finish_flow_failed(&flow_id, OAuthFlowErrorCode::from_oauth_error(&error));
                return;
            }
        };
        drop(code);
        drop(code_verifier);

        // 校验 refresh_token 与大小预算
        let Some(refresh_token) = granted.refresh_token else {
            self.finish_flow_failed(&flow_id, OAuthFlowErrorCode::MissingRefreshToken);
            return;
        };
        if refresh_token.len() > MAX_OAUTH_SECRET_BYTES {
            self.finish_flow_failed(&flow_id, OAuthFlowErrorCode::CredentialOversize);
            return;
        }

        // 校验必需 IMAP scope（SMTP scope 允许缺失以支持组织禁用或仅收信场景）
        if !granted.scopes.is_empty()
            && !granted
                .scopes
                .iter()
                .any(|s| s.eq_ignore_ascii_case(spec.required_scope_for(OAuthMailScope::Imap)))
        {
            self.finish_flow_failed(&flow_id, OAuthFlowErrorCode::MissingScope);
            return;
        }

        // 2. 强制验证 ID Token（JWKS 签名/算法 + 租户 iss + aud == client_id + nonce + exp/nbf）
        let Some(id_token) = granted.id_token else {
            self.finish_flow_failed(&flow_id, OAuthFlowErrorCode::IdTokenInvalid);
            return;
        };
        let verified = match self
            .oauth
            .verify_id_token(&provider, &id_token, &client_id, &nonce, None, account_id_opt)
            .await
        {
            Ok(verified) => verified,
            Err(error) => {
                self.finish_flow_failed(&flow_id, OAuthFlowErrorCode::from_oauth_error(&error));
                return;
            }
        };
        drop(id_token);
        drop(nonce);

        // 3. 重授权主体绑定校验（P0 #6）：拒绝静默换号（即使展示地址相同）。
        if let OAuthFlowPurpose::Reauth {
            expected_identity: Some((expected_iss, expected_sub)),
            ..
        } = &purpose
        {
            if &verified.issuer != expected_iss || &verified.subject != expected_sub {
                self.finish_flow_failed(&flow_id, OAuthFlowErrorCode::AccountMismatch);
                return;
            }
        }

        let account_kind = classify_account_kind(&provider, verified.tenant_id.as_deref());
        let (recommended_imap, recommended_smtp) =
            recommended_endpoints_for(&spec, account_kind);
        let email = extract_safe_email(
            verified.email_hint.as_deref(),
            verified.preferred_username.as_deref(),
        );
        let subject_hint = verified
            .preferred_username
            .as_deref()
            .or(verified.email_hint.as_deref())
            .and_then(sanitize_hint);

        let grant_id = match random_b64url(24) {
            Ok(token) => format!("oauth_grant_{token}"),
            Err(_) => {
                self.finish_flow_failed(&flow_id, OAuthFlowErrorCode::InvalidResponse);
                return;
            }
        };

        // 4. 原子提交（P0 竞态防线）：
        // 若在换票期间流程已被取消、过期、会话断开或守护进程关停，直接丢弃所有令牌！
        let now = Instant::now();
        let grant_expires_at = now + self.grant_ttl;
        let grant_expires_at_unix = unix_now_secs().saturating_add(self.grant_ttl.as_secs().max(1));
        let access_expires_at = now + Duration::from_secs(granted.expires_in_secs);

        let mut state = self.state.lock().unwrap();
        if state.shutting_down {
            return;
        }
        state.prune_expired_locked(now);
        let (owner_session_id, owner_principal) = match state.flows.get_mut(&flow_id) {
            Some(entry) if matches!(entry.phase, FlowPhase::Exchanging) && now < entry.expires_at => {
                entry.exchange_task = None;
                entry.stop_listener_and_timers();
                entry.phase = FlowPhase::Authorized {
                    oauth_grant_id: grant_id.clone(),
                    email: email.clone(),
                    issuer: verified.issuer.clone(),
                    subject_hint,
                    account_kind,
                    recommended_imap,
                    recommended_smtp,
                    grant_expires_at_unix,
                };
                (entry.owner_session_id, entry.owner_principal.clone())
            }
            _ => {
                // 流程已被取消/过期/断线：迟到的令牌结果直接丢弃并由 Zeroizing 清零！
                return;
            }
        };

        // 有界淘汰最老未认领 grant，防止恶意堆积
        if state.grants.len() >= MAX_PENDING_GRANTS {
            if let Some(oldest) = state
                .grants
                .iter()
                .filter(|(_, g)| !g.claimed)
                .min_by_key(|(_, g)| g.created_at)
                .map(|(k, _)| k.clone())
            {
                state.grants.remove(&oldest);
            }
        }

        state.grants.insert(
            grant_id.clone(),
            GrantEntry {
                grant_id,
                flow_id,
                owner_session_id,
                owner_principal,
                provider,
                client_id,
                issuer: verified.issuer,
                subject: verified.subject,
                email,
                account_kind,
                purpose,
                access_token: granted.access_token,
                access_token_expires_at: access_expires_at,
                refresh_token,
                granted_scopes: granted.scopes,
                created_at: now,
                expires_at: grant_expires_at,
                claimed: false,
            },
        );
    }

    fn finish_flow_failed(&self, flow_id: &str, code: OAuthFlowErrorCode) {
        let mut state = self.state.lock().unwrap();
        if let Some(entry) = state.flows.get_mut(flow_id) {
            if matches!(entry.phase, FlowPhase::Exchanging) {
                entry.phase = FlowPhase::Failed { code };
                entry.exchange_task = None;
                entry.stop_listener_and_timers();
            }
        }
    }
}

// —— 路由与辅助函数 ——

#[derive(Clone)]
struct CallbackRouteState {
    manager: Arc<OAuthFlowManager>,
    flow_id: String,
}

fn build_callback_router(state: CallbackRouteState) -> Router {
    Router::new()
        .route("/", get(callback_root_handler))
        .fallback(callback_fallback_handler)
        .with_state(state)
}

async fn callback_root_handler(
    State(state): State<CallbackRouteState>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    state.manager.handle_callback(&state.flow_id, &headers, &uri)
}

async fn callback_fallback_handler() -> Response {
    static_html_response(StatusCode::NOT_FOUND, HTML_CALLBACK_INVALID)
}

struct ParsedCallbackQuery {
    state: Option<String>,
    code: Option<Zeroizing<String>>,
    error: Option<String>,
}

/// 严格解析 OAuth2 回调查询参数：拒绝重复的 `state` / `code` / `error` 参数。
fn parse_callback_query(raw: &str) -> Result<ParsedCallbackQuery, ()> {
    let mut state: Option<String> = None;
    let mut code: Option<Zeroizing<String>> = None;
    let mut error: Option<String> = None;

    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k_raw, v_raw) = pair.split_once('=').unwrap_or((pair, ""));
        let key = decode_form_component(k_raw)?;
        match key.as_str() {
            "state" => {
                if state.is_some() {
                    return Err(());
                }
                state = Some(decode_form_component(v_raw)?);
            }
            "code" => {
                if code.is_some() {
                    return Err(());
                }
                code = Some(Zeroizing::new(decode_form_component(v_raw)?));
            }
            "error" => {
                if error.is_some() {
                    return Err(());
                }
                error = Some(decode_form_component(v_raw)?);
            }
            _ => {}
        }
    }
    Ok(ParsedCallbackQuery { state, code, error })
}

fn decode_form_component(raw: &str) -> Result<String, ()> {
    let replaced = raw.replace('+', " ");
    percent_decode_str(&replaced)
        .decode_utf8()
        .map(|s| s.into_owned())
        .map_err(|_| ())
}

fn map_callback_error_code(raw: &str) -> OAuthFlowErrorCode {
    match raw {
        "access_denied" => OAuthFlowErrorCode::AccessDenied,
        "interaction_required" | "consent_required" | "login_required" => {
            OAuthFlowErrorCode::ConsentRequired
        }
        "temporarily_unavailable" | "server_error" => OAuthFlowErrorCode::ProviderUnavailable,
        _ => OAuthFlowErrorCode::ProviderError,
    }
}

fn validate_grant_access(
    grant: &GrantEntry,
    session_id: u64,
    principal: &Principal,
    target_account: Option<(&str, u64)>,
) -> Result<(), OAuthFlowError> {
    if grant.owner_session_id != session_id || &grant.owner_principal != principal {
        return Err(OAuthFlowError::Forbidden(
            "无权使用其他会话或主体持有的 OAuth2 授权句柄".into(),
        ));
    }
    match (&grant.purpose, target_account) {
        (OAuthFlowPurpose::Create, None) => Ok(()),
        (
            OAuthFlowPurpose::Reauth {
                account_id,
                expected_revision,
                ..
            },
            Some((req_id, req_rev)),
        ) => {
            if account_id != req_id {
                return Err(OAuthFlowError::Forbidden(
                    "OAuth2 授权句柄绑定的目标账户与当前请求不一致".into(),
                ));
            }
            if *expected_revision != req_rev {
                return Err(OAuthFlowError::Conflict(format!(
                    "OAuth2 授权句柄绑定的账户版本为 {expected_revision}，与当前请求的 {req_rev} 不一致"
                )));
            }
            Ok(())
        }
        (OAuthFlowPurpose::Create, Some(_)) => Err(OAuthFlowError::Forbidden(
            "新建账户的 OAuth2 授权句柄不能用于更新既有账户".into(),
        )),
        (OAuthFlowPurpose::Reauth { .. }, None) => Err(OAuthFlowError::Forbidden(
            "重授权既有账户的 OAuth2 授权句柄不能用于新建账户".into(),
        )),
    }
}

fn classify_account_kind(provider: &str, tenant_id: Option<&str>) -> OAuthAccountKind {
    if provider == MICROSOFT_PROVIDER_ID {
        if tenant_id.is_some_and(|tid| tid.eq_ignore_ascii_case(MICROSOFT_CONSUMER_TENANT_ID)) {
            OAuthAccountKind::Personal
        } else {
            OAuthAccountKind::WorkOrSchool
        }
    } else {
        OAuthAccountKind::Generic
    }
}

fn recommended_endpoints_for(
    spec: &crate::oauth::OAuth2ProviderSpec,
    kind: OAuthAccountKind,
) -> (Option<RecommendedEndpoint>, Option<RecommendedEndpoint>) {
    let imap = spec
        .approved_imap_endpoints
        .first()
        .map(|ep| RecommendedEndpoint {
            server: ep.host.clone(),
            port: ep.port,
            security: ep.security,
        });
    let smtp = if spec.id == MICROSOFT_PROVIDER_ID {
        let preferred_host = match kind {
            OAuthAccountKind::Personal => "smtp-mail.outlook.com",
            OAuthAccountKind::WorkOrSchool | OAuthAccountKind::Generic => "smtp.office365.com",
        };
        spec.approved_smtp_endpoints
            .iter()
            .find(|ep| ep.host.eq_ignore_ascii_case(preferred_host))
            .or_else(|| spec.approved_smtp_endpoints.first())
            .map(|ep| RecommendedEndpoint {
                server: ep.host.clone(),
                port: ep.port,
                security: ep.security,
            })
    } else {
        spec.approved_smtp_endpoints
            .first()
            .map(|ep| RecommendedEndpoint {
                server: ep.host.clone(),
                port: ep.port,
                security: ep.security,
            })
    };
    (imap, smtp)
}

fn extract_safe_email(email_claim: Option<&str>, upn_claim: Option<&str>) -> Option<String> {
    for candidate in [email_claim, upn_claim].into_iter().flatten() {
        let trimmed = candidate.trim();
        if trimmed.len() <= MAX_EMAIL_HINT_BYTES
            && !trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
            && crate::transport::validate_mailbox("oauth.email", trimmed).is_ok()
        {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn sanitize_hint(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(128)
        .collect();
    (!cleaned.is_empty()).then_some(cleaned)
}

fn random_b64url(num_bytes: usize) -> Result<String, OAuthFlowError> {
    let mut buf = Zeroizing::new(vec![0u8; num_bytes]);
    getrandom::fill(&mut buf)
        .map_err(|_| OAuthFlowError::Internal("系统安全随机源不可用".into()))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&*buf))
}

/// PKCE S256 挑战值：`BASE64URL-ENCODE(SHA256(ASCII(code_verifier)))`（无填充）。
pub fn pkce_s256_challenge(code_verifier: &str) -> String {
    let digest = Sha256::digest(code_verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

fn constant_time_str_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
