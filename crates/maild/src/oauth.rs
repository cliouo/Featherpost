//! oauth：通用 OAuth2 Provider 底座、有界 `hyper` HTTPS 换票客户端、JWKS ID Token 校验
//! 与单飞（single-flight）按账户令牌刷新服务。
//!
//! 安全不变量（PR 1–3）：
//! - **零 `reqwest` 生产新增**：基于依赖树已有 `hyper 1.11`（`client` + `http1`）+
//!   `hyper-util`（`TokioIo`）+ `ProxyConnector`（`TargetScheme::Https`、`ProxyPurpose::Mail`
//!   + `"oauth"` 标签）+ `tokio-native-tls`；
//! - **严格 TLS 校验**：按固定 provider 源站主机做 SNI/主机名/证书链校验，**绝不继承**
//!   邮件自签证书开关（`MAILD_TEST_ACCEPT_INVALID_CERTS`）；仅测试构造的 spec 可注入本地 CA；
//! - **有界网络读取**：绝对 deadline 覆盖 DNS → 代理 → 双层 TLS → 写 → 收完整响应；
//!   拒绝全部 `3xx` 重定向；响应头数与累计 64 KiB body 双重上限；拒绝歧义帧与截断；
//! - **端点锁定**：OAuth Bearer 令牌只允许发往 provider 批准的 IMAP/SMTP 主机、端口与 TLS 模式；
//! - **零泄密**：错误只输出固定阶段、枚举与安全数字码，不含 token、`Location`、raw body、
//!   `error_description` 或可逆编码；IMAP OAuth 认证期间硬性屏蔽 `log` `TRACE` 级别；
//! - **单飞刷新与安全轮换**：每账户共享异步互斥锁覆盖刷新、重授权与删除；仅持久化 `refresh_token`
//!   （同代号原位更新，绝不先删后写），`access_token` 仅存有界内存缓存（`Zeroizing`）；
//!   遇 `invalid_grant` / `interaction_required` / `consent_required` 立即锁死该代号并转 `NeedsCredentials`。

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use bytes::Bytes;
use http::header::{
    ACCEPT, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, RETRY_AFTER, TRANSFER_ENCODING,
};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper_util::rt::TokioIo;
use maild_proxy::{
    ConnectOptions, ProxyConnector, ProxyContext, ProxyContextDefaults, ProxyErrorKind, ProxyStream,
    ProxyTarget, ResolvedRoute, TargetScheme,
};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::Deserialize;
use subtle::ConstantTimeEq as _;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use zeroize::Zeroizing;

use crate::account_catalog::{
    AuthMethod, CredentialKey, CredentialRole, IncomingSettings, OAuthAccountRef,
    OutgoingSettings, SecurityMode, MAX_OAUTH_SECRET_BYTES,
};
use crate::credential::{
    CredentialError, CredentialErrorKind, CredentialOpPriority, CredentialStore, CredentialWorker,
};
use crate::events::AccountDetailCode;
use crate::proxy_preference::ProxyService;

// —— 有界常量 ——

/// OAuth2 HTTPS 响应体累计字节硬上限（64 KiB）。
pub const MAX_OAUTH_HTTP_BODY_BYTES: usize = 64 * 1024;
/// OAuth2 HTTPS 响应头数量上限。
pub const MAX_OAUTH_HTTP_HEADERS: usize = 64;
/// 单次 OAuth2 HTTPS 请求默认绝对 deadline。
pub const DEFAULT_OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(20);
/// 提前刷新窗口：距离 access_token 过期不足 120 秒即触发刷新。
pub const EARLY_REFRESH_WINDOW: Duration = Duration::from_secs(120);
/// HTTP 429 `Retry-After` 最大退避上限（1 小时），防异常或恶意头锁死账户。
const MAX_RETRY_AFTER_SECS: u64 = 3600;
/// 内存 access_token 缓存条目上限（与最大未归档账户数匹配并留余量）。
pub const MAX_CACHED_ACCESS_TOKENS: usize = 128;
/// JWKS 缓存每 provider 最大公钥数量。
pub const MAX_JWKS_KEYS_PER_PROVIDER: usize = 64;
/// JWKS 缓存条目 TTL。
const JWKS_CACHE_TTL: Duration = Duration::from_secs(6 * 3600);
/// 未知 `kid` 触发强制拉取 JWKS 的最小间隔，防止异常流量打爆上游。
const JWKS_MIN_FORCE_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
/// ID Token 时效校验允许的时钟偏差。
const JWT_CLOCK_SKEW_SECS: u64 = 60;

/// Microsoft 全球云内置 provider 稳定 ID。
pub const MICROSOFT_PROVIDER_ID: &str = "microsoft";
/// Microsoft Exchange Online IMAP 委托 scope。
pub const MICROSOFT_SCOPE_IMAP: &str = "https://outlook.office.com/IMAP.AccessAsUser.All";
/// Microsoft Exchange Online SMTP 委托 scope。
pub const MICROSOFT_SCOPE_SMTP: &str = "https://outlook.office.com/SMTP.Send";

/// RFC 3986 / `application/x-www-form-urlencoded` 编码字符集。
const FORM_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

// —— TRACE 日志屏蔽守卫（防止 async-imap 0.9.7 在 TRACE 下记录出站 Base64 Bearer 令牌） ——

static IMAP_TRACE_SUPPRESS_STATE: Mutex<TraceSuppressState> = Mutex::new(TraceSuppressState {
    active_count: 0,
    saved_level: None,
});

struct TraceSuppressState {
    active_count: usize,
    saved_level: Option<log::LevelFilter>,
}

/// RAII 守卫：在 IMAP OAuth2 认证期间将全局 `log::max_level()` 从 `Trace` 降级至 `Debug`，
/// 阻断上游 `async_imap::imap_stream` 的 `log::trace!` 泄密；离开作用域后自动恢复。
pub struct ImapTraceSuppressGuard {
    _private: (),
}

pub fn suppress_imap_trace_logging() -> ImapTraceSuppressGuard {
    let mut guard = IMAP_TRACE_SUPPRESS_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.active_count == 0 {
        let current = log::max_level();
        if current == log::LevelFilter::Trace {
            guard.saved_level = Some(current);
            log::set_max_level(log::LevelFilter::Debug);
        }
    }
    guard.active_count += 1;
    ImapTraceSuppressGuard { _private: () }
}

impl Drop for ImapTraceSuppressGuard {
    fn drop(&mut self) {
        let mut guard = IMAP_TRACE_SUPPRESS_STATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.active_count = guard.active_count.saturating_sub(1);
        if guard.active_count == 0 {
            if let Some(previous) = guard.saved_level.take() {
                log::set_max_level(previous);
            }
        }
    }
}

// —— 错误模型（零原文、零 token、固定阶段 + 枚举 + 安全数字码） ——

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OAuthStage {
    Config,
    CredentialStore,
    TokenExchange,
    TokenRefresh,
    JwksFetch,
    IdTokenVerify,
    ProtocolAuth,
}

impl OAuthStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            OAuthStage::Config => "config",
            OAuthStage::CredentialStore => "credential_store",
            OAuthStage::TokenExchange => "token_exchange",
            OAuthStage::TokenRefresh => "token_refresh",
            OAuthStage::JwksFetch => "jwks_fetch",
            OAuthStage::IdTokenVerify => "id_token_verify",
            OAuthStage::ProtocolAuth => "protocol_auth",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OAuthErrorKind {
    UnsupportedPlatform,
    InvalidClientId,
    UnknownProvider,
    EndpointNotApproved,
    CredentialLocked,
    CredentialMissing,
    CredentialOversize,
    CredentialStoreFailed,
    /// `invalid_grant` / `interaction_required` / `consent_required`
    ReauthRequired,
    /// 首次授权响应缺少 `refresh_token`
    MissingRefreshToken,
    /// 授权范围缺少必需的 IMAP 或 SMTP scope
    MissingScope,
    /// HTTP 429
    RateLimited,
    /// HTTP 5xx
    ProviderUnavailable,
    /// HTTP 3xx 重定向被硬性拒绝
    RedirectRejected,
    /// 响应超过 64 KiB 上限
    ResponseTooLarge,
    /// 绝对 deadline 超时
    Timeout,
    /// 源站 TLS 证书/主机名/握手校验失败
    TlsFailed,
    /// 代理连接或认证失败
    ProxyFailed,
    /// 一般网络或协议错误
    NetworkFailed,
    /// 响应帧/状态码/JSON 无效
    InvalidResponse,
    /// ID Token 签名、算法、iss/aud/nonce/时效校验失败
    IdTokenInvalid,
    /// 刷新期间账户已删除、归档或凭据代号已变更
    AccountInactive,
}

/// 脱敏 OAuth2 错误：仅含固定阶段、错误分类枚举及安全数字码（HTTP status / OSStatus）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthError {
    pub stage: OAuthStage,
    pub kind: OAuthErrorKind,
    pub http_status: Option<u16>,
    pub os_status: Option<i32>,
    /// HTTP 429 `Retry-After` 解析后的等待秒数（已封顶 [`MAX_RETRY_AFTER_SECS`]）。
    pub retry_after_secs: Option<u64>,
    /// 保留底层凭据错误细分类型（例如 `UserCanceled` `-128` / `AuthDenied` `-25293`），
    /// 供调用方决定是否终止自动重试，同时保持 `OAuthErrorKind` 稳定兼容。
    pub credential_error_kind: Option<CredentialErrorKind>,
}

impl OAuthError {
    pub const fn new(stage: OAuthStage, kind: OAuthErrorKind) -> Self {
        Self {
            stage,
            kind,
            http_status: None,
            os_status: None,
            retry_after_secs: None,
            credential_error_kind: None,
        }
    }

    pub const fn with_http_status(stage: OAuthStage, kind: OAuthErrorKind, status: u16) -> Self {
        Self {
            stage,
            kind,
            http_status: Some(status),
            os_status: None,
            retry_after_secs: None,
            credential_error_kind: None,
        }
    }

    pub const fn with_retry_after(
        stage: OAuthStage,
        kind: OAuthErrorKind,
        status: u16,
        retry_after_secs: Option<u64>,
    ) -> Self {
        Self {
            stage,
            kind,
            http_status: Some(status),
            os_status: None,
            retry_after_secs,
            credential_error_kind: None,
        }
    }

    pub const fn with_os_status(
        stage: OAuthStage,
        kind: OAuthErrorKind,
        os_status: Option<i32>,
    ) -> Self {
        Self {
            stage,
            kind,
            http_status: None,
            os_status,
            retry_after_secs: None,
            credential_error_kind: None,
        }
    }

    pub const fn with_credential_kind(
        stage: OAuthStage,
        kind: OAuthErrorKind,
        credential_kind: CredentialErrorKind,
        os_status: Option<i32>,
    ) -> Self {
        Self {
            stage,
            kind,
            http_status: None,
            os_status,
            retry_after_secs: None,
            credential_error_kind: Some(credential_kind),
        }
    }

    pub fn from_credential_error(error: &CredentialError) -> Self {
        let kind = match error.kind() {
            CredentialErrorKind::Unsupported => OAuthErrorKind::UnsupportedPlatform,
            CredentialErrorKind::Unavailable
            | CredentialErrorKind::UserCanceled
            | CredentialErrorKind::AuthDenied => OAuthErrorKind::CredentialLocked,
            CredentialErrorKind::NotFound | CredentialErrorKind::KekMissing => {
                OAuthErrorKind::CredentialMissing
            }
            CredentialErrorKind::InvalidInput => OAuthErrorKind::CredentialOversize,
            CredentialErrorKind::Os
            | CredentialErrorKind::AclBlocked
            | CredentialErrorKind::Duplicate => OAuthErrorKind::CredentialStoreFailed,
        };
        Self::with_credential_kind(OAuthStage::CredentialStore, kind, error.kind(), error.status)
    }

    pub const fn is_reauth_required(&self) -> bool {
        matches!(self.kind, OAuthErrorKind::ReauthRequired)
    }

    /// 用户取消或钥匙串拒绝访问：必须停止自动重试，直到用户显式手动重试或重连。
    pub const fn requires_user_action(&self) -> bool {
        matches!(
            self.credential_error_kind,
            Some(CredentialErrorKind::UserCanceled | CredentialErrorKind::AuthDenied)
        )
    }

    /// 映射至账户状态稳定 `AccountDetailCode`。
    pub const fn to_detail_code(&self) -> AccountDetailCode {
        match self.kind {
            OAuthErrorKind::ReauthRequired => AccountDetailCode::OAuthReauthRequired,
            OAuthErrorKind::RateLimited => AccountDetailCode::OAuthRateLimited,
            OAuthErrorKind::ProviderUnavailable => AccountDetailCode::OAuthProviderUnavailable,
            OAuthErrorKind::MissingScope => AccountDetailCode::OAuthScopeMissing,
            OAuthErrorKind::CredentialLocked => AccountDetailCode::CredentialLocked,
            OAuthErrorKind::CredentialMissing
            | OAuthErrorKind::UnsupportedPlatform
            | OAuthErrorKind::CredentialStoreFailed => AccountDetailCode::CredentialUnavailable,
            OAuthErrorKind::CredentialOversize | OAuthErrorKind::MissingRefreshToken => {
                AccountDetailCode::CredentialInvalid
            }
            OAuthErrorKind::TlsFailed => AccountDetailCode::TlsFailed,
            OAuthErrorKind::ProxyFailed => AccountDetailCode::ProxyTunnelFailed,
            OAuthErrorKind::NetworkFailed
            | OAuthErrorKind::Timeout
            | OAuthErrorKind::RedirectRejected
            | OAuthErrorKind::ResponseTooLarge
            | OAuthErrorKind::InvalidResponse
            | OAuthErrorKind::IdTokenInvalid => AccountDetailCode::OAuthNetworkFailed,
            OAuthErrorKind::InvalidClientId
            | OAuthErrorKind::UnknownProvider
            | OAuthErrorKind::EndpointNotApproved
            | OAuthErrorKind::AccountInactive => AccountDetailCode::Internal,
        }
    }

    /// 面向日志与用户展示的固定安全文案（绝不包含任何上游原文或秘密）。
    pub const fn fixed_message(&self) -> &'static str {
        if let Some(cred_kind) = self.credential_error_kind {
            match cred_kind {
                CredentialErrorKind::UserCanceled => {
                    return "已取消系统凭据库授权，请手动重试或重新连接账户";
                }
                CredentialErrorKind::AuthDenied => {
                    return "系统凭据库拒绝了访问授权，请解锁或授权后手动重试";
                }
                _ => {}
            }
        }
        match self.kind {
            OAuthErrorKind::UnsupportedPlatform => "当前平台尚未支持安全凭据存储，无法使用 OAuth2 登录",
            OAuthErrorKind::InvalidClientId => "OAuth2 client_id 格式无效",
            OAuthErrorKind::UnknownProvider => "不支持的 OAuth2 服务商",
            OAuthErrorKind::EndpointNotApproved => "邮件服务器端点不在该 OAuth2 服务商批准范围内",
            OAuthErrorKind::CredentialLocked => "系统凭据库已锁定，请解锁后重试",
            OAuthErrorKind::CredentialMissing => "缺少已保存的 OAuth2 刷新令牌，请重新授权",
            OAuthErrorKind::CredentialOversize => "OAuth2 刷新令牌超过存储字节上限",
            OAuthErrorKind::CredentialStoreFailed => "读写系统凭据库失败",
            OAuthErrorKind::ReauthRequired => "OAuth2 授权已过期或被撤销，请重新授权",
            OAuthErrorKind::MissingRefreshToken => "授权响应缺少 refresh_token，请重新同意授权",
            OAuthErrorKind::MissingScope => "OAuth2 授权缺少所需邮件访问权限范围",
            OAuthErrorKind::RateLimited => "OAuth2 令牌服务限流，请稍后重试",
            OAuthErrorKind::ProviderUnavailable => "OAuth2 令牌服务暂时不可用，请稍后重试",
            OAuthErrorKind::RedirectRejected => "OAuth2 令牌或密钥端点返回了重定向，已拒绝跟随",
            OAuthErrorKind::ResponseTooLarge => "OAuth2 服务响应超过安全大小上限",
            OAuthErrorKind::Timeout => "OAuth2 网络请求超时",
            OAuthErrorKind::TlsFailed => "OAuth2 源站 TLS 证书或主机名校验失败",
            OAuthErrorKind::ProxyFailed => "经代理连接 OAuth2 服务失败",
            OAuthErrorKind::NetworkFailed => "连接 OAuth2 服务失败",
            OAuthErrorKind::InvalidResponse => "OAuth2 服务返回了无效响应",
            OAuthErrorKind::IdTokenInvalid => "OAuth2 ID Token 签名或声明校验失败",
            OAuthErrorKind::AccountInactive => "账户状态已变化，本次 OAuth2 刷新已中止",
        }
    }
}

impl fmt::Display for OAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "oauth[{}]: {}", self.stage.as_str(), self.fixed_message())?;
        if let Some(code) = self.http_status {
            write!(f, " (http {code})")?;
        }
        if let Some(code) = self.os_status {
            write!(f, " (status {code})")?;
        }
        Ok(())
    }
}

impl std::error::Error for OAuthError {}

// —— Provider 规范与端点锁定 ——

/// OAuth2 批准的邮件协议端点。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovedEndpoint {
    pub host: String,
    pub port: u16,
    pub security: SecurityMode,
}

impl ApprovedEndpoint {
    pub fn new(host: impl Into<String>, port: u16, security: SecurityMode) -> Self {
        Self {
            host: host.into(),
            port,
            security,
        }
    }

    pub fn matches(&self, host: &str, port: u16, security: SecurityMode) -> bool {
        self.host.eq_ignore_ascii_case(host) && self.port == port && self.security == security
    }
}

/// OAuth2 固定 HTTPS 端点（源站主机与路径固定，绝不允许用户编辑或重定向）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthHttpsEndpoint {
    /// 用于 TLS SNI、证书主机名校验与 HTTP `Host` 头的固定源站主机名。
    pub host: String,
    pub port: u16,
    /// 以 `/` 开头的固定路径。
    pub path: String,
    /// 仅 hermetic 测试使用：TCP 拨号到回环地址，但 TLS 校验与 `Host` 仍严格使用 `host`。
    pub connect_host_override: Option<String>,
}

impl OAuthHttpsEndpoint {
    pub fn new(host: impl Into<String>, port: u16, path: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            port,
            path: path.into(),
            connect_host_override: None,
        }
    }

    pub fn with_connect_host_override(mut self, connect_host: impl Into<String>) -> Self {
        self.connect_host_override = Some(connect_host.into());
        self
    }

    pub fn host_header(&self) -> String {
        if self.port == 443 {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientIdFormat {
    /// 微软 Entra ID 应用 ID：标准 8-4-4-4-12 UUID。
    Uuid,
    /// 通用非空 ASCII 标识符（如 Google OAuth client_id）。
    NonEmptyAscii,
}

/// ID Token 的签发方（`iss`）与 JWK `issuer` 校验策略。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IssuerPolicy {
    /// Microsoft Entra ID v2 多租户：`iss == https://login.microsoftonline.com/<tid>/v2.0`，
    /// 且 `tid` 为有效 UUID；若 JWK 含 `issuer` 模板（`{tenantid}`），展开后必须与 `iss` 一致。
    MicrosoftEntraV2,
    /// 精确白名单（例如 Google `https://accounts.google.com`）。
    Exact(Vec<String>),
}

/// 通用 OAuth2 Provider 规范（PR 1–3 生产仅启用 Microsoft；Gmail 以测试 provider 验证零 schema 迁移）。
#[derive(Clone, Debug)]
pub struct OAuth2ProviderSpec {
    pub id: String,
    pub display_name: String,
    pub authorize_endpoint: OAuthHttpsEndpoint,
    pub token_endpoint: OAuthHttpsEndpoint,
    pub jwks_endpoint: OAuthHttpsEndpoint,
    pub issuer_policy: IssuerPolicy,
    pub default_client_id: Option<String>,
    pub client_id_env_var: Option<String>,
    pub client_id_format: ClientIdFormat,
    pub scopes: Vec<String>,
    pub required_imap_scope: String,
    pub required_smtp_scope: String,
    pub approved_imap_endpoints: Vec<ApprovedEndpoint>,
    pub approved_smtp_endpoints: Vec<ApprovedEndpoint>,
    /// 仅 hermetic 测试注入的本地信任根 DER；生产规范恒为 `None`。
    pub extra_root_ca_der: Option<Vec<u8>>,
}

impl OAuth2ProviderSpec {
    /// Microsoft 全球云（个人 Outlook/Hotmail/Live + Microsoft 365 工作/学校）。
    pub fn microsoft() -> Self {
        Self {
            id: MICROSOFT_PROVIDER_ID.to_string(),
            display_name: "Microsoft Outlook / Microsoft 365".to_string(),
            authorize_endpoint: OAuthHttpsEndpoint::new(
                "login.microsoftonline.com",
                443,
                "/common/oauth2/v2.0/authorize",
            ),
            token_endpoint: OAuthHttpsEndpoint::new(
                "login.microsoftonline.com",
                443,
                "/common/oauth2/v2.0/token",
            ),
            jwks_endpoint: OAuthHttpsEndpoint::new(
                "login.microsoftonline.com",
                443,
                "/common/discovery/v2.0/keys",
            ),
            issuer_policy: IssuerPolicy::MicrosoftEntraV2,
            default_client_id: Some(maild_brand::OUTLOOK_OAUTH_CLIENT_ID.to_string()),
            client_id_env_var: Some(maild_brand::OUTLOOK_CLIENT_ID_ENV.to_string()),
            client_id_format: ClientIdFormat::Uuid,
            scopes: vec![
                MICROSOFT_SCOPE_IMAP.to_string(),
                MICROSOFT_SCOPE_SMTP.to_string(),
                "offline_access".to_string(),
                "openid".to_string(),
                "profile".to_string(),
                "email".to_string(),
            ],
            required_imap_scope: MICROSOFT_SCOPE_IMAP.to_string(),
            required_smtp_scope: MICROSOFT_SCOPE_SMTP.to_string(),
            approved_imap_endpoints: vec![ApprovedEndpoint::new(
                "outlook.office365.com",
                993,
                SecurityMode::Implicit,
            )],
            approved_smtp_endpoints: vec![
                ApprovedEndpoint::new("smtp-mail.outlook.com", 587, SecurityMode::StartTls),
                ApprovedEndpoint::new("smtp.office365.com", 587, SecurityMode::StartTls),
            ],
            extra_root_ca_der: None,
        }
    }

    pub fn validate_client_id(&self, client_id: &str) -> Result<(), OAuthError> {
        let trimmed = client_id.trim();
        let valid = match self.client_id_format {
            ClientIdFormat::Uuid => is_canonical_uuid(trimmed),
            ClientIdFormat::NonEmptyAscii => {
                !trimmed.is_empty()
                    && trimmed.len() <= 256
                    && trimmed.bytes().all(|b| b.is_ascii_graphic())
            }
        };
        if valid && trimmed == client_id {
            Ok(())
        } else {
            Err(OAuthError::new(
                OAuthStage::Config,
                OAuthErrorKind::InvalidClientId,
            ))
        }
    }

    /// 解析新授权的有效 `client_id`：显式 override > 环境变量 > 官方默认常量。
    /// 调用方须将解析结果持久化到 `OAuthAccountRef.client_id`，后续刷新不再读取环境变量。
    pub fn resolve_client_id(&self, explicit_override: Option<&str>) -> Result<String, OAuthError> {
        self.resolve_client_id_with_env(explicit_override, |name| std::env::var(name).ok())
    }

    /// 可注入环境变量读取器的 `client_id` 解析入口（单测无全局 env 竞态）。
    pub fn resolve_client_id_with_env<F>(
        &self,
        explicit_override: Option<&str>,
        env_lookup: F,
    ) -> Result<String, OAuthError>
    where
        F: Fn(&str) -> Option<String>,
    {
        if let Some(raw) = explicit_override {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                self.validate_client_id(trimmed)?;
                return Ok(trimmed.to_string());
            }
        }
        if let Some(env_name) = self.client_id_env_var.as_deref() {
            if let Some(raw) = env_lookup(env_name) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    self.validate_client_id(trimmed)?;
                    return Ok(trimmed.to_string());
                }
            }
        }
        if let Some(default_id) = self.default_client_id.as_deref() {
            self.validate_client_id(default_id)?;
            return Ok(default_id.to_string());
        }
        Err(OAuthError::new(
            OAuthStage::Config,
            OAuthErrorKind::InvalidClientId,
        ))
    }

    pub fn is_imap_endpoint_approved(
        &self,
        host: &str,
        port: u16,
        security: SecurityMode,
    ) -> bool {
        self.approved_imap_endpoints
            .iter()
            .any(|endpoint| endpoint.matches(host, port, security))
    }

    pub fn is_smtp_endpoint_approved(
        &self,
        host: &str,
        port: u16,
        security: SecurityMode,
    ) -> bool {
        self.approved_smtp_endpoints
            .iter()
            .any(|endpoint| endpoint.matches(host, port, security))
    }

    pub fn required_scope_for(&self, scope: OAuthMailScope) -> &str {
        match scope {
            OAuthMailScope::Imap => &self.required_imap_scope,
            OAuthMailScope::Smtp => &self.required_smtp_scope,
        }
    }

    /// 构造严格固定源站与路径的 OAuth2 授权跳转 URL（PKCE S256 + state + nonce）。
    pub fn build_authorize_url(
        &self,
        client_id: &str,
        redirect_uri: &str,
        state: &str,
        code_challenge: &str,
        nonce: &str,
        login_hint: Option<&str>,
    ) -> Result<String, OAuthError> {
        self.validate_client_id(client_id)?;
        let scope_str = self.scopes.join(" ");
        let mut pairs: Vec<(&str, &str)> = vec![
            ("client_id", client_id),
            ("response_type", "code"),
            ("redirect_uri", redirect_uri),
            ("response_mode", "query"),
            ("scope", &scope_str),
            ("state", state),
            ("code_challenge", code_challenge),
            ("code_challenge_method", "S256"),
            ("nonce", nonce),
            ("prompt", "select_account"),
        ];
        if let Some(hint) = login_hint.filter(|h| !h.is_empty()) {
            pairs.push(("login_hint", hint));
        }
        let query = encode_form_body(&pairs);
        let query_str = std::str::from_utf8(&query)
            .map_err(|_| OAuthError::new(OAuthStage::Config, OAuthErrorKind::InvalidResponse))?;
        let authority = self.authorize_endpoint.host_header();
        Ok(format!(
            "https://{}{}?{}",
            authority, self.authorize_endpoint.path, query_str
        ))
    }
}

/// OAuth2 Provider 注册表（生产仅包含内置 `microsoft`；测试可注入自定义/Gmail spec）。
#[derive(Clone, Debug)]
pub struct OAuth2ProviderRegistry {
    providers: HashMap<String, OAuth2ProviderSpec>,
}

impl OAuth2ProviderRegistry {
    /// 生产内置注册表：PR 1–3 仅启用 Microsoft。
    pub fn builtin() -> Self {
        let mut providers = HashMap::new();
        let ms = OAuth2ProviderSpec::microsoft();
        providers.insert(ms.id.clone(), ms);
        Self { providers }
    }

    /// 构造自定义注册表（hermetic 测试用）。
    pub fn from_specs(specs: impl IntoIterator<Item = OAuth2ProviderSpec>) -> Self {
        let mut providers = HashMap::new();
        for spec in specs {
            providers.insert(spec.id.clone(), spec);
        }
        Self { providers }
    }

    pub fn get(&self, id: &str) -> Option<&OAuth2ProviderSpec> {
        self.providers.get(id)
    }

    pub fn insert(&mut self, spec: OAuth2ProviderSpec) {
        self.providers.insert(spec.id.clone(), spec);
    }
}

/// 标准 UUID（`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`）严格校验。
pub fn is_canonical_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (index, &byte) in bytes.iter().enumerate() {
        if matches!(index, 8 | 13 | 18 | 23) {
            if byte != b'-' {
                return false;
            }
        } else if !byte.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// 校验账户 OAuth2 绑定：provider、client_id、issuer/subject 形态，以及批准端点锁定（P0 #3）。
pub fn validate_oauth_account_binding(
    registry: &OAuth2ProviderRegistry,
    oauth_ref: &OAuthAccountRef,
    incoming: &IncomingSettings,
    outgoing: Option<&OutgoingSettings>,
) -> Result<(), String> {
    let spec = registry
        .get(&oauth_ref.provider)
        .ok_or_else(|| format!("不支持的 OAuth2 provider: {}", oauth_ref.provider))?;
    if oauth_ref.credential_generation < 1 {
        return Err("oauth.credential_generation 必须 ≥ 1".into());
    }
    spec.validate_client_id(&oauth_ref.client_id)
        .map_err(|_| "oauth.client_id 格式无效".to_string())?;
    validate_issuer_shape(&oauth_ref.issuer)?;
    validate_subject_shape(&oauth_ref.subject)?;

    if incoming.auth() == Some(AuthMethod::OAuth2) {
        let (server, port, security, username, ..) = incoming
            .imap()
            .ok_or_else(|| "OAuth2 收信必须为内置 IMAP".to_string())?;
        if !spec.is_imap_endpoint_approved(server, port, security) {
            return Err(format!(
                "OAuth2 IMAP 端点 {server}:{port} ({}) 不在 provider {} 批准列表中",
                security.as_str(),
                spec.id
            ));
        }
        crate::transport::validate_mailbox("incoming.username", username)?;
    }

    if let Some(outgoing) = outgoing {
        if outgoing.auth() == Some(AuthMethod::OAuth2) {
            let (server, port, security, username, _) = outgoing
                .smtp()
                .ok_or_else(|| "OAuth2 发信必须为内置 SMTP".to_string())?;
            if !spec.is_smtp_endpoint_approved(server, port, security) {
                return Err(format!(
                    "OAuth2 SMTP 端点 {server}:{port} ({}) 不在 provider {} 批准列表中",
                    security.as_str(),
                    spec.id
                ));
            }
            crate::transport::validate_mailbox("outgoing.username", username)?;
        }
    }

    Ok(())
}

fn validate_issuer_shape(issuer: &str) -> Result<(), String> {
    if !issuer.starts_with("https://")
        || issuer.len() > 512
        || issuer.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("oauth.issuer 必须是合法 HTTPS URL".into());
    }
    Ok(())
}

fn validate_subject_shape(subject: &str) -> Result<(), String> {
    if subject.is_empty()
        || subject.len() > 256
        || subject.chars().any(char::is_control)
    {
        return Err("oauth.subject 无效".into());
    }
    Ok(())
}

// —— 有界 Hyper 1.11 HTTPS 客户端（ProxyConnector + 严格 native-tls） ——

/// 请求发送前（TCP/代理隧道/TLS 握手阶段）可重试瞬态错误的退避序列（共最多 3 次尝试：初次 + 50ms + 150ms）。
const PRE_REQUEST_RETRY_BACKOFFS: [Duration; 2] =
    [Duration::from_millis(50), Duration::from_millis(150)];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct HandshakeIoSnapshot {
    bytes_read: usize,
    saw_eof: bool,
    io_error_kind: Option<io::ErrorKind>,
}

impl HandshakeIoSnapshot {
    fn is_transport_disconnect(self) -> bool {
        (self.saw_eof && self.bytes_read == 0)
            || self
                .io_error_kind
                .is_some_and(is_handshake_disconnect_io_error)
    }
}

fn is_handshake_disconnect_io_error(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::TimedOut
    )
}

fn classify_tls_handshake_failure(
    route: &ResolvedRoute,
    snapshot: HandshakeIoSnapshot,
) -> OAuthErrorKind {
    if snapshot.is_transport_disconnect() {
        match route {
            ResolvedRoute::Proxy(_) => OAuthErrorKind::ProxyFailed,
            ResolvedRoute::Direct => OAuthErrorKind::NetworkFailed,
        }
    } else {
        OAuthErrorKind::TlsFailed
    }
}

fn classify_proxy_connect_error(kind: ProxyErrorKind) -> (OAuthErrorKind, bool) {
    match kind {
        ProxyErrorKind::DirectConnectTimeout | ProxyErrorKind::ProxyTimeout => {
            (OAuthErrorKind::Timeout, false)
        }
        ProxyErrorKind::AuthRequired | ProxyErrorKind::InvalidConfig => {
            (OAuthErrorKind::ProxyFailed, false)
        }
        ProxyErrorKind::ProxyConnectFailed | ProxyErrorKind::TunnelFailed => {
            (OAuthErrorKind::ProxyFailed, true)
        }
        ProxyErrorKind::DirectConnectFailed => (OAuthErrorKind::NetworkFailed, true),
        ProxyErrorKind::AddressBlocked => (OAuthErrorKind::NetworkFailed, false),
    }
}

#[derive(Clone)]
struct HandshakeIoHandle {
    state: Arc<Mutex<HandshakeIoSnapshot>>,
    tracking: Arc<AtomicBool>,
}

impl HandshakeIoHandle {
    fn finish_handshake(&self) {
        self.tracking.store(false, Ordering::Relaxed);
    }

    fn snapshot(&self) -> HandshakeIoSnapshot {
        *self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 包装传入 `tls_connector.connect` 的底层流，仅在 TLS 握手期间记录已读字节数、0 字节 EOF 与底层 socket 错误，
/// 以便区分“代理/网络提前断开隧道”与“真实源站 TLS 证书/主机名/协议错误”。
pub(crate) struct HandshakeIoTracker<S> {
    inner: S,
    state: Arc<Mutex<HandshakeIoSnapshot>>,
    tracking: Arc<AtomicBool>,
}

impl<S> HandshakeIoTracker<S> {
    fn new(inner: S) -> (Self, HandshakeIoHandle) {
        let state = Arc::new(Mutex::new(HandshakeIoSnapshot::default()));
        let tracking = Arc::new(AtomicBool::new(true));
        let handle = HandshakeIoHandle {
            state: Arc::clone(&state),
            tracking: Arc::clone(&tracking),
        };
        (
            Self {
                inner,
                state,
                tracking,
            },
            handle,
        )
    }

    fn record_io_error(&self, kind: io::ErrorKind) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.io_error_kind.is_none() {
            state.io_error_kind = Some(kind);
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for HandshakeIoTracker<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.tracking.load(Ordering::Relaxed) {
            return Pin::new(&mut self.inner).poll_read(cx, buf);
        }
        let had_capacity = buf.remaining() > 0;
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(result) = &poll {
            match result {
                Ok(()) => {
                    let read = buf.filled().len().saturating_sub(before);
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if read > 0 {
                        state.bytes_read = state.bytes_read.saturating_add(read);
                    } else if had_capacity {
                        state.saw_eof = true;
                    }
                }
                Err(err) => {
                    self.record_io_error(err.kind());
                }
            }
        }
        poll
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for HandshakeIoTracker<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if !self.tracking.load(Ordering::Relaxed) {
            return Pin::new(&mut self.inner).poll_write(cx, buf);
        }
        let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Err(err)) = &poll {
            self.record_io_error(err.kind());
        }
        poll
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        if !self.tracking.load(Ordering::Relaxed) {
            return Pin::new(&mut self.inner).poll_flush(cx);
        }
        let poll = Pin::new(&mut self.inner).poll_flush(cx);
        if let Poll::Ready(Err(err)) = &poll {
            self.record_io_error(err.kind());
        }
        poll
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        if !self.tracking.load(Ordering::Relaxed) {
            return Pin::new(&mut self.inner).poll_shutdown(cx);
        }
        let poll = Pin::new(&mut self.inner).poll_shutdown(cx);
        if let Poll::Ready(Err(err)) = &poll {
            self.record_io_error(err.kind());
        }
        poll
    }
}

pub(crate) type BoundedHttpsIo =
    TokioIo<tokio_native_tls::TlsStream<HandshakeIoTracker<ProxyStream>>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Http1ConnectError {
    Proxy(ProxyErrorKind),
    TlsHandshake {
        route: ResolvedRoute,
        snapshot: HandshakeIoSnapshot,
    },
    Http1Handshake,
}

/// 构造严格源站 TLS 连接器：绝不读取 `MAILD_TEST_ACCEPT_INVALID_CERTS`，绝不禁用证书或主机名校验。
pub(crate) fn build_strict_tls_connector(
    extra_root_ca_der: Option<&[u8]>,
) -> Result<tokio_native_tls::TlsConnector, native_tls::Error> {
    let mut tls_builder = native_tls::TlsConnector::builder();
    if let Some(der) = extra_root_ca_der {
        let cert = native_tls::Certificate::from_der(der)?;
        tls_builder.add_root_certificate(cert);
    }
    Ok(tokio_native_tls::TlsConnector::from(tls_builder.build()?))
}

/// 建立经 `ProxyConnector` + 严格 `tokio-native-tls`（SNI/主机名校验）的 HTTP/1.1 连接。
///
/// 由 `oauth` 与 `unsubscribe` 共享，避免引入第二套 HTTP 客户端栈（零 `reqwest` 生产依赖）。
pub(crate) async fn establish_https_http1_connection(
    connector: &ProxyConnector,
    proxy_ctx: &ProxyContext,
    tls_connector: &tokio_native_tls::TlsConnector,
    tls_server_name: &str,
    connect_opts: ConnectOptions,
    max_headers: usize,
) -> Result<
    (
        hyper::client::conn::http1::SendRequest<Full<Bytes>>,
        hyper::client::conn::http1::Connection<BoundedHttpsIo, Full<Bytes>>,
    ),
    Http1ConnectError,
> {
    let (stream, route) = connector
        .connect_context(proxy_ctx, connect_opts)
        .await
        .map_err(|err| Http1ConnectError::Proxy(err.kind))?;

    let (tracked, tracker_handle) = HandshakeIoTracker::new(stream);
    let tls_stream = match tls_connector.connect(tls_server_name, tracked).await {
        Ok(tls_stream) => {
            tracker_handle.finish_handshake();
            tls_stream
        }
        Err(_) => {
            let snapshot = tracker_handle.snapshot();
            return Err(Http1ConnectError::TlsHandshake { route, snapshot });
        }
    };

    let io = TokioIo::new(tls_stream);
    hyper::client::conn::http1::Builder::new()
        .max_headers(max_headers)
        .max_buf_size(16 * 1024)
        .handshake(io)
        .await
        .map_err(|_| Http1ConnectError::Http1Handshake)
}

async fn establish_oauth_http1_connection(
    connector: &ProxyConnector,
    tls_connector: &tokio_native_tls::TlsConnector,
    connect_host: &str,
    endpoint: &OAuthHttpsEndpoint,
    remaining: Duration,
    stage: OAuthStage,
) -> Result<
    (
        hyper::client::conn::http1::SendRequest<Full<Bytes>>,
        hyper::client::conn::http1::Connection<BoundedHttpsIo, Full<Bytes>>,
    ),
    (OAuthError, bool),
> {
    let proxy_ctx = ProxyContext::new(ProxyTarget::new(
        connect_host,
        endpoint.port,
        TargetScheme::Https,
    ));
    let opts = ConnectOptions {
        connect_per_addr: remaining.min(Duration::from_secs(10)),
        connect_total: remaining,
        proxy_handshake: remaining,
        tcp_nodelay: true,
        tcp_keepalive: false,
        addr_policy: None,
    };
    establish_https_http1_connection(
        connector,
        &proxy_ctx,
        tls_connector,
        &endpoint.host,
        opts,
        MAX_OAUTH_HTTP_HEADERS,
    )
    .await
    .map_err(|err| match err {
        Http1ConnectError::Proxy(kind) => {
            let (oauth_kind, retryable) = classify_proxy_connect_error(kind);
            (OAuthError::new(stage, oauth_kind), retryable)
        }
        Http1ConnectError::TlsHandshake { route, snapshot } => {
            let kind = classify_tls_handshake_failure(&route, snapshot);
            let retryable = matches!(
                kind,
                OAuthErrorKind::ProxyFailed | OAuthErrorKind::NetworkFailed
            );
            (OAuthError::new(stage, kind), retryable)
        }
        Http1ConnectError::Http1Handshake => {
            (OAuthError::new(stage, OAuthErrorKind::NetworkFailed), true)
        }
    })
}

#[derive(Debug)]
pub struct BoundedHttpsResponse {
    pub status: StatusCode,
    pub body: Zeroizing<Vec<u8>>,
    pub retry_after_secs: Option<u64>,
}

/// 解析 HTTP `Retry-After` 头（RFC 9110 §10.2.3）：支持非负整数秒或 IMF-fixdate HTTP-date，
/// 结果封顶 [`MAX_RETRY_AFTER_SECS`]。
fn parse_retry_after_header(value: &http::HeaderValue) -> Option<u64> {
    let text = value.to_str().ok()?.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(secs) = text.parse::<u64>() {
        return Some(secs.min(MAX_RETRY_AFTER_SECS));
    }
    let target_unix = crate::mime::parse_date_header(text)?;
    let now = unix_now_secs();
    Some(target_unix.saturating_sub(now).min(MAX_RETRY_AFTER_SECS))
}

/// 使用 `hyper 1.11`（HTTP/1.1）+ `ProxyConnector` + 严格 `tokio-native-tls` 发起单次有界 HTTPS 请求。
///
/// 不允许重定向，不继承邮件自签证书开关，绝对 deadline 覆盖全链路，body 硬上限 64 KiB。
#[allow(clippy::too_many_arguments)]
pub async fn bounded_https_request(
    endpoint: &OAuthHttpsEndpoint,
    method: Method,
    form_body: Option<Zeroizing<Vec<u8>>>,
    proxy: Option<&ProxyService>,
    account_id: Option<&str>,
    extra_root_ca_der: Option<&[u8]>,
    timeout: Duration,
    stage: OAuthStage,
) -> Result<BoundedHttpsResponse, OAuthError> {
    let deadline = tokio::time::Instant::now() + timeout;
    let connect_host = endpoint
        .connect_host_override
        .as_deref()
        .unwrap_or(&endpoint.host);

    let mut defaults = ProxyContextDefaults::mail().with_tag("oauth");
    if let Some(account_id) = account_id.filter(|s| !s.is_empty()) {
        defaults = defaults.with_account_id(account_id);
    }
    let connector = proxy
        .map(|service| service.connector_with_context(defaults))
        .unwrap_or_else(ProxyConnector::direct_only);

    // 严格源站 TLS：绝不读取 MAILD_TEST_ACCEPT_INVALID_CERTS，绝不禁用证书/主机名校验。
    let tls_connector = build_strict_tls_connector(extra_root_ca_der)
        .map_err(|_| OAuthError::new(stage, OAuthErrorKind::TlsFailed))?;

    let body_bytes: Bytes = match form_body {
        Some(buf) => Bytes::copy_from_slice(&buf),
        None => Bytes::new(),
    };
    let mut req_builder = Request::builder()
        .method(method)
        .uri(&endpoint.path)
        .header(HOST, endpoint.host_header())
        .header(ACCEPT, "application/json")
        .header(CONNECTION, "close");
    if !body_bytes.is_empty() {
        req_builder = req_builder
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(CONTENT_LENGTH, body_bytes.len().to_string());
    }
    let request = req_builder
        .body(Full::new(body_bytes))
        .map_err(|_| OAuthError::new(stage, OAuthErrorKind::ConfigErrorFallback()))?;

    let fut = async {
        // 仅在尚未发送任何 HTTP 请求字节前对瞬态隧道/网络失败做有界重试（最多 3 次尝试，
        // 50ms / 150ms 退避，严格受同一个总 deadline 约束）；绝不重试 TlsFailed、Timeout、
        // ProxyErrorKind::AuthRequired / InvalidConfig 或 send_request 之后的任何错误。
        let (mut sender, conn) = {
            let mut attempt = 0usize;
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return Err(OAuthError::new(stage, OAuthErrorKind::Timeout));
                }
                match establish_oauth_http1_connection(
                    &connector,
                    &tls_connector,
                    connect_host,
                    endpoint,
                    remaining,
                    stage,
                )
                .await
                {
                    Ok(pair) => break pair,
                    Err((err, retryable)) => {
                        if !retryable {
                            return Err(err);
                        }
                        let Some(&backoff) = PRE_REQUEST_RETRY_BACKOFFS.get(attempt) else {
                            return Err(err);
                        };
                        attempt += 1;
                        tokio::time::sleep(backoff).await;
                    }
                }
            }
        };

        let conn_task = tokio::spawn(async move {
            let _ = conn.await;
        });

        let response = match sender.send_request(request).await {
            Ok(resp) => resp,
            Err(_) => {
                conn_task.abort();
                return Err(OAuthError::new(stage, OAuthErrorKind::NetworkFailed));
            }
        };

        let status = response.status();
        // 硬性拒绝全部 3xx 重定向，且绝不读取或透出 Location 头。
        if status.is_redirection() {
            conn_task.abort();
            return Err(OAuthError::with_http_status(
                stage,
                OAuthErrorKind::RedirectRejected,
                status.as_u16(),
            ));
        }

        // 拒绝 Content-Length 与 Transfer-Encoding 同时存在的歧义帧。
        if response.headers().contains_key(CONTENT_LENGTH)
            && response.headers().contains_key(TRANSFER_ENCODING)
        {
            conn_task.abort();
            return Err(OAuthError::with_http_status(
                stage,
                OAuthErrorKind::InvalidResponse,
                status.as_u16(),
            ));
        }

        // 若声明的 Content-Length 已超 64 KiB，直接拒绝。
        if let Some(cl_val) = response.headers().get(CONTENT_LENGTH) {
            let declared = cl_val
                .to_str()
                .ok()
                .and_then(|s| s.trim().parse::<usize>().ok())
                .ok_or_else(|| {
                    conn_task.abort();
                    OAuthError::with_http_status(
                        stage,
                        OAuthErrorKind::InvalidResponse,
                        status.as_u16(),
                    )
                })?;
            if declared > MAX_OAUTH_HTTP_BODY_BYTES {
                conn_task.abort();
                return Err(OAuthError::with_http_status(
                    stage,
                    OAuthErrorKind::ResponseTooLarge,
                    status.as_u16(),
                ));
            }
        }

        let retry_after_secs = if status == StatusCode::TOO_MANY_REQUESTS {
            response
                .headers()
                .get(RETRY_AFTER)
                .and_then(parse_retry_after_header)
        } else {
            None
        };

        let mut incoming = response.into_body();
        let mut collected = Zeroizing::new(Vec::new());
        while let Some(frame_result) = incoming.frame().await {
            let frame = match frame_result {
                Ok(frame) => frame,
                Err(_) => {
                    conn_task.abort();
                    return Err(OAuthError::with_http_status(
                        stage,
                        OAuthErrorKind::InvalidResponse,
                        status.as_u16(),
                    ));
                }
            };
            if let Some(data) = frame.data_ref() {
                if collected.len().saturating_add(data.len()) > MAX_OAUTH_HTTP_BODY_BYTES {
                    conn_task.abort();
                    return Err(OAuthError::with_http_status(
                        stage,
                        OAuthErrorKind::ResponseTooLarge,
                        status.as_u16(),
                    ));
                }
                collected.extend_from_slice(data);
            }
        }
        conn_task.abort();

        Ok(BoundedHttpsResponse {
            status,
            body: collected,
            retry_after_secs,
        })
    };

    tokio::time::timeout_at(deadline, fut)
        .await
        .map_err(|_| OAuthError::new(stage, OAuthErrorKind::Timeout))?
}

impl OAuthErrorKind {
    #[allow(non_snake_case)]
    const fn ConfigErrorFallback() -> Self {
        OAuthErrorKind::InvalidResponse
    }
}

/// 构造 `application/x-www-form-urlencoded` 表单体（结果由 `Zeroizing` 包裹）。
pub fn encode_form_body(pairs: &[(&str, &str)]) -> Zeroizing<Vec<u8>> {
    let mut out = Zeroizing::new(Vec::new());
    for (idx, (k, v)) in pairs.iter().enumerate() {
        if idx > 0 {
            out.push(b'&');
        }
        for chunk in utf8_percent_encode(k, FORM_ENCODE_SET) {
            out.extend_from_slice(chunk.as_bytes());
        }
        out.push(b'=');
        for chunk in utf8_percent_encode(v, FORM_ENCODE_SET) {
            out.extend_from_slice(chunk.as_bytes());
        }
    }
    out
}

// —— Token 端点载荷（仅解析白名单字段，绝不透传 error_description） ——

#[derive(Deserialize)]
struct RawTokenResponse {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

/// 令牌端点成功应答（所有秘密字段由 `Zeroizing` 保护）。
pub struct TokenGrantResponse {
    pub access_token: Zeroizing<String>,
    pub refresh_token: Option<Zeroizing<String>>,
    pub id_token: Option<Zeroizing<String>>,
    pub expires_in_secs: u64,
    pub scopes: Vec<String>,
}

impl fmt::Debug for TokenGrantResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenGrantResponse")
            .field("access_token", &"[redacted]")
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("has_id_token", &self.id_token.is_some())
            .field("expires_in_secs", &self.expires_in_secs)
            .field("scopes", &self.scopes)
            .finish()
    }
}

fn parse_token_endpoint_response(
    response: BoundedHttpsResponse,
    stage: OAuthStage,
    require_refresh_token: bool,
) -> Result<TokenGrantResponse, OAuthError> {
    let status = response.status.as_u16();
    if status == 429 {
        return Err(OAuthError::with_retry_after(
            stage,
            OAuthErrorKind::RateLimited,
            status,
            response.retry_after_secs,
        ));
    }
    if (500..=599).contains(&status) {
        return Err(OAuthError::with_http_status(
            stage,
            OAuthErrorKind::ProviderUnavailable,
            status,
        ));
    }

    let parsed: RawTokenResponse = serde_json::from_slice(&response.body).map_err(|_| {
        OAuthError::with_http_status(stage, OAuthErrorKind::InvalidResponse, status)
    })?;

    if !response.status.is_success() || parsed.error.is_some() {
        let err_code = parsed.error.as_deref().unwrap_or("");
        let kind = match err_code {
            "invalid_grant" | "interaction_required" | "consent_required" => {
                OAuthErrorKind::ReauthRequired
            }
            "invalid_scope" => OAuthErrorKind::MissingScope,
            "temporarily_unavailable" | "server_error" => OAuthErrorKind::ProviderUnavailable,
            _ => OAuthErrorKind::InvalidResponse,
        };
        return Err(OAuthError::with_http_status(stage, kind, status));
    }

    if let Some(token_type) = parsed.token_type.as_deref() {
        if !token_type.eq_ignore_ascii_case("Bearer") {
            return Err(OAuthError::with_http_status(
                stage,
                OAuthErrorKind::InvalidResponse,
                status,
            ));
        }
    }

    let access_token = parsed
        .access_token
        .filter(|s| !s.is_empty())
        .map(Zeroizing::new)
        .ok_or_else(|| {
            OAuthError::with_http_status(stage, OAuthErrorKind::InvalidResponse, status)
        })?;

    let refresh_token = parsed
        .refresh_token
        .filter(|s| !s.is_empty())
        .map(Zeroizing::new);
    if require_refresh_token && refresh_token.is_none() {
        return Err(OAuthError::with_http_status(
            stage,
            OAuthErrorKind::MissingRefreshToken,
            status,
        ));
    }

    let id_token = parsed
        .id_token
        .filter(|s| !s.is_empty())
        .map(Zeroizing::new);

    let expires_in_secs = parsed.expires_in.unwrap_or(3600).clamp(1, 24 * 3600);
    let scopes = parsed
        .scope
        .map(|s| {
            s.split_ascii_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Ok(TokenGrantResponse {
        access_token,
        refresh_token,
        id_token,
        expires_in_secs,
        scopes,
    })
}

/// 以授权码换取初始令牌（PKCE `code_verifier`；要求响应必须携带 `refresh_token`）。
#[allow(clippy::too_many_arguments)]
pub async fn exchange_authorization_code(
    spec: &OAuth2ProviderSpec,
    client_id: &str,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
    proxy: Option<&ProxyService>,
    account_id: Option<&str>,
    timeout: Duration,
) -> Result<TokenGrantResponse, OAuthError> {
    spec.validate_client_id(client_id)?;
    let scope_str = spec.scopes.join(" ");
    let form = encode_form_body(&[
        ("grant_type", "authorization_code"),
        ("client_id", client_id),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", code_verifier),
        ("scope", &scope_str),
    ]);
    let response = bounded_https_request(
        &spec.token_endpoint,
        Method::POST,
        Some(form),
        proxy,
        account_id,
        spec.extra_root_ca_der.as_deref(),
        timeout,
        OAuthStage::TokenExchange,
    )
    .await?;
    parse_token_endpoint_response(response, OAuthStage::TokenExchange, true)
}

/// 以 `refresh_token` 换取新的 `access_token`（允许上游不返回新 `refresh_token`）。
pub async fn exchange_refresh_token(
    spec: &OAuth2ProviderSpec,
    client_id: &str,
    refresh_token: &str,
    proxy: Option<&ProxyService>,
    account_id: Option<&str>,
    timeout: Duration,
) -> Result<TokenGrantResponse, OAuthError> {
    spec.validate_client_id(client_id)?;
    let scope_str = spec.scopes.join(" ");
    let form = encode_form_body(&[
        ("grant_type", "refresh_token"),
        ("client_id", client_id),
        ("refresh_token", refresh_token),
        ("scope", &scope_str),
    ]);
    let response = bounded_https_request(
        &spec.token_endpoint,
        Method::POST,
        Some(form),
        proxy,
        account_id,
        spec.extra_root_ca_der.as_deref(),
        timeout,
        OAuthStage::TokenRefresh,
    )
    .await?;
    parse_token_endpoint_response(response, OAuthStage::TokenRefresh, false)
}

// —— JWKS 缓存与 ID Token 校验（P0 #6） ——

#[derive(Deserialize)]
struct RawJwksDocument {
    keys: Vec<RawJwk>,
}

#[derive(Clone, Deserialize)]
struct RawJwk {
    kty: String,
    #[serde(default)]
    kid: Option<String>,
    #[serde(default, rename = "use")]
    key_use: Option<String>,
    #[serde(default)]
    alg: Option<String>,
    #[serde(default)]
    issuer: Option<String>,
    // RSA fields
    #[serde(default)]
    n: Option<String>,
    #[serde(default)]
    e: Option<String>,
    // EC fields
    #[serde(default)]
    crv: Option<String>,
    #[serde(default)]
    x: Option<String>,
    #[serde(default)]
    y: Option<String>,
}

#[derive(Clone)]
enum JwkKeyMaterial {
    Rsa { n: Vec<u8>, e: Vec<u8> },
    Ec { crv: String, uncompressed: Vec<u8> },
}

#[derive(Clone)]
struct CachedJwk {
    kid: String,
    alg: Option<String>,
    issuer: Option<String>,
    material: JwkKeyMaterial,
}

#[derive(Clone)]
struct CachedJwks {
    fetched_at: Instant,
    keys: Vec<CachedJwk>,
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: String,
    #[serde(default)]
    kid: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum JwtAudience {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
struct JwtClaims {
    iss: String,
    sub: String,
    aud: JwtAudience,
    #[serde(default)]
    azp: Option<String>,
    exp: u64,
    #[serde(default)]
    nbf: Option<u64>,
    #[serde(default)]
    nonce: Option<String>,
    #[serde(default)]
    tid: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    preferred_username: Option<String>,
}

/// 经 JWKS 签名与声明校验的 ID Token 稳定身份结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedIdToken {
    pub issuer: String,
    pub subject: String,
    pub tenant_id: Option<String>,
    /// 仅供向导提示的可变邮箱声明，不作为账户稳定主键。
    pub email_hint: Option<String>,
    pub preferred_username: Option<String>,
}

fn decode_b64url_nopad(input: &str) -> Result<Vec<u8>, OAuthError> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(input)
        .map_err(|_| OAuthError::new(OAuthStage::IdTokenVerify, OAuthErrorKind::IdTokenInvalid))
}

fn parse_jwks_document(body: &[u8]) -> Result<Vec<CachedJwk>, OAuthError> {
    let doc: RawJwksDocument = serde_json::from_slice(body)
        .map_err(|_| OAuthError::new(OAuthStage::JwksFetch, OAuthErrorKind::InvalidResponse))?;
    let mut keys = Vec::new();
    for jwk in doc.keys.into_iter().take(MAX_JWKS_KEYS_PER_PROVIDER) {
        if jwk
            .key_use
            .as_deref()
            .is_some_and(|key_use| key_use != "sig")
        {
            continue;
        }
        let Some(kid) = jwk.kid.filter(|k| !k.is_empty() && k.len() <= 128) else {
            continue;
        };
        let material = match jwk.kty.as_str() {
            "RSA" => {
                let (Some(n_b64), Some(e_b64)) = (jwk.n.as_deref(), jwk.e.as_deref()) else {
                    continue;
                };
                let Ok(n) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(n_b64) else {
                    continue;
                };
                let Ok(e) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(e_b64) else {
                    continue;
                };
                if n.is_empty() || e.is_empty() {
                    continue;
                }
                JwkKeyMaterial::Rsa { n, e }
            }
            "EC" => {
                let (Some(crv), Some(x_b64), Some(y_b64)) =
                    (jwk.crv.as_deref(), jwk.x.as_deref(), jwk.y.as_deref())
                else {
                    continue;
                };
                let coord_len = match crv {
                    "P-256" => 32,
                    "P-384" => 48,
                    _ => continue,
                };
                let Ok(x) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(x_b64) else {
                    continue;
                };
                let Ok(y) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(y_b64) else {
                    continue;
                };
                if x.len() != coord_len || y.len() != coord_len {
                    continue;
                }
                let mut uncompressed = Vec::with_capacity(1 + coord_len * 2);
                uncompressed.push(0x04);
                uncompressed.extend_from_slice(&x);
                uncompressed.extend_from_slice(&y);
                JwkKeyMaterial::Ec {
                    crv: crv.to_string(),
                    uncompressed,
                }
            }
            _ => continue,
        };
        keys.push(CachedJwk {
            kid,
            alg: jwk.alg,
            issuer: jwk.issuer,
            material,
        });
    }
    if keys.is_empty() {
        return Err(OAuthError::new(
            OAuthStage::JwksFetch,
            OAuthErrorKind::InvalidResponse,
        ));
    }
    Ok(keys)
}

fn verify_jws_signature(
    jwk: &CachedJwk,
    alg: &str,
    signing_input: &[u8],
    signature: &[u8],
) -> Result<(), OAuthError> {
    if let Some(key_alg) = jwk.alg.as_deref() {
        if key_alg != alg {
            return Err(OAuthError::new(
                OAuthStage::IdTokenVerify,
                OAuthErrorKind::IdTokenInvalid,
            ));
        }
    }
    match (alg, &jwk.material) {
        ("RS256", JwkKeyMaterial::Rsa { n, e }) => {
            let key = ring::signature::RsaPublicKeyComponents { n, e };
            key.verify(
                &ring::signature::RSA_PKCS1_2048_8192_SHA256,
                signing_input,
                signature,
            )
            .map_err(|_| OAuthError::new(OAuthStage::IdTokenVerify, OAuthErrorKind::IdTokenInvalid))
        }
        ("RS384", JwkKeyMaterial::Rsa { n, e }) => {
            let key = ring::signature::RsaPublicKeyComponents { n, e };
            key.verify(
                &ring::signature::RSA_PKCS1_2048_8192_SHA384,
                signing_input,
                signature,
            )
            .map_err(|_| OAuthError::new(OAuthStage::IdTokenVerify, OAuthErrorKind::IdTokenInvalid))
        }
        ("RS512", JwkKeyMaterial::Rsa { n, e }) => {
            let key = ring::signature::RsaPublicKeyComponents { n, e };
            key.verify(
                &ring::signature::RSA_PKCS1_2048_8192_SHA512,
                signing_input,
                signature,
            )
            .map_err(|_| OAuthError::new(OAuthStage::IdTokenVerify, OAuthErrorKind::IdTokenInvalid))
        }
        ("ES256", JwkKeyMaterial::Ec { crv, uncompressed }) if crv == "P-256" => {
            let key = ring::signature::UnparsedPublicKey::new(
                &ring::signature::ECDSA_P256_SHA256_FIXED,
                uncompressed,
            );
            key.verify(signing_input, signature)
                .map_err(|_| OAuthError::new(OAuthStage::IdTokenVerify, OAuthErrorKind::IdTokenInvalid))
        }
        ("ES384", JwkKeyMaterial::Ec { crv, uncompressed }) if crv == "P-384" => {
            let key = ring::signature::UnparsedPublicKey::new(
                &ring::signature::ECDSA_P384_SHA384_FIXED,
                uncompressed,
            );
            key.verify(signing_input, signature)
                .map_err(|_| OAuthError::new(OAuthStage::IdTokenVerify, OAuthErrorKind::IdTokenInvalid))
        }
        _ => Err(OAuthError::new(
            OAuthStage::IdTokenVerify,
            OAuthErrorKind::IdTokenInvalid,
        )),
    }
}

fn validate_issuer_and_jwk_issuer(
    policy: &IssuerPolicy,
    claims: &JwtClaims,
    jwk: &CachedJwk,
) -> Result<(), OAuthError> {
    let invalid = || OAuthError::new(OAuthStage::IdTokenVerify, OAuthErrorKind::IdTokenInvalid);
    validate_issuer_shape(&claims.iss).map_err(|_| invalid())?;
    match policy {
        IssuerPolicy::MicrosoftEntraV2 => {
            let tid = claims.tid.as_deref().ok_or_else(invalid)?;
            if !is_canonical_uuid(tid) {
                return Err(invalid());
            }
            let expected_iss = format!("https://login.microsoftonline.com/{tid}/v2.0");
            if claims.iss != expected_iss {
                return Err(invalid());
            }
            if let Some(jwk_issuer) = jwk.issuer.as_deref() {
                let expanded = jwk_issuer.replace("{tenantid}", tid);
                if expanded != claims.iss {
                    return Err(invalid());
                }
            }
        }
        IssuerPolicy::Exact(allowed) => {
            if !allowed.iter().any(|candidate| candidate == &claims.iss) {
                return Err(invalid());
            }
            if let Some(jwk_issuer) = jwk.issuer.as_deref() {
                if jwk_issuer != claims.iss {
                    return Err(invalid());
                }
            }
        }
    }
    Ok(())
}

// —— 单飞（Single-Flight）按账户令牌服务 ——

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OAuthMailScope {
    Imap,
    Smtp,
}

struct CachedAccessToken {
    credential_generation: u32,
    access_token: Zeroizing<String>,
    expires_at: Instant,
    granted_scopes: Vec<String>,
    inserted_at: Instant,
}

#[derive(Clone, Debug)]
struct RevokedEntry {
    credential_generation: u32,
    detail_code: AccountDetailCode,
}

/// 校验账户在刷新/落盘时刻是否仍活跃且仍处于同一 `credential_generation` 的回调。
pub type ActiveGenerationChecker = Arc<dyn Fn(&str, u32) -> bool + Send + Sync>;
/// 当任意路径（含发信）触发撤权时通知收信 runtime 立即进入 `NeedsCredentials` 的回调。
pub type ReauthRequiredHook = Arc<dyn Fn(&str, AccountDetailCode) + Send + Sync>;

/// 启动期初始凭据读取协调门闩的默认有界等待上限（避免另一账户长期悬停密码弹窗拖死 OAuth 账户）。
pub const DEFAULT_STARTUP_CREDENTIAL_STAGGER_TIMEOUT: Duration = Duration::from_secs(15);

/// 启动期多账户初始凭据加载协调门闩：
/// 当启动时存在 2 个及以上已启用 IMAP 账户时，OAuth2 账户完成自身初始 RT 读取后会先短暂等待
/// 其余账户完成初始凭据读取，再发起首次 HTTPS 换票与高优 RT 写回——既完整保留
/// persist-before-publish 不变量，又防止已解锁 OAuth 账户在另一账户正弹窗期间发起 `SecItemUpdate`。
///
/// 一旦全部初始账户加载收敛（正常场景仅数毫秒）或有界超时/停机触发，门闩永久放行。
pub struct StartupCredentialGate {
    pending: Mutex<HashSet<String>>,
    /// 多账户 OAuth 换票错峰门闩（≤1 个初始账户时直接放行，避免单账户启动延迟）。
    settled: tokio::sync::watch::Sender<bool>,
    /// 全量初始凭据加载收敛门闩（严格等待全部初始账户完成首次读取，包括单账户场景；
    /// 供 PR 3 第 2 次启动旧条目清理在保险库完成解锁后再触发）。
    all_loads_done: tokio::sync::watch::Sender<bool>,
    timeout: Duration,
}

impl StartupCredentialGate {
    pub fn new(initial_accounts: Vec<String>, timeout: Duration) -> Arc<Self> {
        let pending: HashSet<String> = initial_accounts.into_iter().collect();
        let already_settled = pending.len() <= 1;
        let already_all_done = pending.is_empty();
        let (settled, _) = tokio::sync::watch::channel(already_settled);
        let (all_loads_done, _) = tokio::sync::watch::channel(already_all_done);
        Arc::new(Self {
            pending: Mutex::new(pending),
            settled,
            all_loads_done,
            timeout,
        })
    }

    pub fn mark_settled(&self, account_id: &str) {
        let mut pending = self.pending.lock().unwrap();
        pending.remove(account_id);
        if pending.is_empty() {
            let _ = self.settled.send_replace(true);
            let _ = self.all_loads_done.send_replace(true);
        }
    }

    pub fn release_all(&self) {
        let mut pending = self.pending.lock().unwrap();
        pending.clear();
        let _ = self.settled.send_replace(true);
        let _ = self.all_loads_done.send_replace(true);
    }

    pub fn is_settled(&self) -> bool {
        *self.settled.borrow()
    }

    pub async fn wait_settled(&self) {
        if *self.settled.borrow() {
            return;
        }
        let mut rx = self.settled.subscribe();
        if *rx.borrow() {
            return;
        }
        tokio::select! {
            _ = rx.wait_for(|done| *done) => {}
            _ = tokio::time::sleep(self.timeout) => {
                self.release_all();
            }
        }
    }

    /// 等待所有初始已启用账户（含单账户）完成首次凭据读取或有界超时/关停。
    pub async fn wait_all_initial_loads_done(&self) {
        if *self.all_loads_done.borrow() {
            return;
        }
        let mut rx = self.all_loads_done.subscribe();
        if *rx.borrow() {
            return;
        }
        tokio::select! {
            _ = rx.wait_for(|done| *done) => {}
            _ = tokio::time::sleep(self.timeout) => {
                self.release_all();
            }
        }
    }
}

/// 每账户共享的 OAuth2 令牌管理服务：
/// - JWKS 有界缓存与 ID Token 校验；
/// - 账户级异步互斥锁（刷新 / 重授权 / 删除共用），刷新通过 `lock_owned()` 将锁移入 detached
///   后台任务，确保调用方取消不会提前释放锁导致并发 `invalid_grant` 或删号后孤儿凭据（P0-3）；
/// - 内存有界 `access_token` 缓存（120s 提前刷新，双检锁）；
/// - 同代号 Keychain 原位 RT 轮换（不删旧再写，字节未变跳过写盘，写失败保留原项、不发布缓存）；
/// - 撤权代号锁死与停止重试；钥匙串取消/拒绝（`-128`/`-25293`）立即停止自动重试直至用户操作；
/// - HTTP 429 遵循 `Retry-After` 退避窗口。
pub struct OAuthTokenService {
    inner: Arc<OAuthTokenServiceInner>,
}

#[derive(Clone, Copy, Debug)]
struct CredentialHaltEntry {
    credential_generation: u32,
    kind: CredentialErrorKind,
    os_status: Option<i32>,
}

struct OAuthTokenServiceInner {
    registry: Arc<OAuth2ProviderRegistry>,
    store: Arc<dyn CredentialStore>,
    cred_worker: Arc<CredentialWorker>,
    proxy: Option<Arc<ProxyService>>,
    http_timeout: Duration,
    jwks_cache: Mutex<HashMap<String, CachedJwks>>,
    account_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    access_cache: Mutex<HashMap<String, CachedAccessToken>>,
    revoked_generations: Mutex<HashMap<String, RevokedEntry>>,
    /// 钥匙串被用户取消或拒绝访问的代号记录：阻断后台自动重试风暴，直到显式用户操作清除。
    credential_halted: Mutex<HashMap<String, CredentialHaltEntry>>,
    rate_limited_until: Mutex<HashMap<String, Instant>>,
    in_flight_refreshes: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    active_checker: Mutex<Option<ActiveGenerationChecker>>,
    reauth_hook: Mutex<Option<ReauthRequiredHook>>,
    startup_gate: Mutex<Option<Arc<StartupCredentialGate>>>,
}

impl OAuthTokenService {
    pub fn new(
        registry: Arc<OAuth2ProviderRegistry>,
        store: Arc<dyn CredentialStore>,
        proxy: Option<Arc<ProxyService>>,
    ) -> Self {
        let cred_worker = CredentialWorker::new(Arc::clone(&store));
        Self::new_with_worker(registry, cred_worker, proxy)
    }

    /// 与 `AccountManager` 共享同一 [`CredentialWorker`]，确保所有进程内秘密 Keychain 访问严格串行。
    pub fn new_with_worker(
        registry: Arc<OAuth2ProviderRegistry>,
        cred_worker: Arc<CredentialWorker>,
        proxy: Option<Arc<ProxyService>>,
    ) -> Self {
        let store = Arc::clone(cred_worker.store());
        Self {
            inner: Arc::new(OAuthTokenServiceInner {
                registry,
                store,
                cred_worker,
                proxy,
                http_timeout: DEFAULT_OAUTH_HTTP_TIMEOUT,
                jwks_cache: Mutex::new(HashMap::new()),
                account_locks: Mutex::new(HashMap::new()),
                access_cache: Mutex::new(HashMap::new()),
                revoked_generations: Mutex::new(HashMap::new()),
                credential_halted: Mutex::new(HashMap::new()),
                rate_limited_until: Mutex::new(HashMap::new()),
                in_flight_refreshes: Mutex::new(Vec::new()),
                active_checker: Mutex::new(None),
                reauth_hook: Mutex::new(None),
                startup_gate: Mutex::new(None),
            }),
        }
    }

    pub fn with_http_timeout(mut self, timeout: Duration) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("with_http_timeout is called before sharing")
            .http_timeout = timeout;
        self
    }

    pub fn registry(&self) -> &Arc<OAuth2ProviderRegistry> {
        &self.inner.registry
    }

    pub fn store(&self) -> &Arc<dyn CredentialStore> {
        &self.inner.store
    }

    pub fn proxy(&self) -> Option<&Arc<ProxyService>> {
        self.inner.proxy.as_ref()
    }

    pub fn http_timeout(&self) -> Duration {
        self.inner.http_timeout
    }

    pub fn set_active_generation_checker(&self, checker: ActiveGenerationChecker) {
        *self.inner.active_checker.lock().unwrap() = Some(checker);
    }

    pub fn set_reauth_required_hook(&self, hook: ReauthRequiredHook) {
        *self.inner.reauth_hook.lock().unwrap() = Some(hook);
    }

    pub fn set_startup_gate(&self, gate: Arc<StartupCredentialGate>) {
        *self.inner.startup_gate.lock().unwrap() = Some(gate);
    }

    /// 清除因钥匙串用户取消/拒绝造成的自动刷新挂起标记，并解除底层凭据库进程级 KEK 粘性失败态
    /// （仅在显式用户触发重试/重连/发信时调用）。
    pub fn clear_credential_halt(&self, account_id: &str) {
        self.inner
            .credential_halted
            .lock()
            .unwrap()
            .remove(account_id);
        self.inner.store.user_retry();
    }

    pub fn credential_halt_kind(
        &self,
        account_id: &str,
        credential_generation: u32,
    ) -> Option<(CredentialErrorKind, Option<i32>)> {
        self.inner
            .credential_halted
            .lock()
            .unwrap()
            .get(account_id)
            .filter(|entry| entry.credential_generation == credential_generation)
            .map(|entry| (entry.kind, entry.os_status))
    }

    /// 账户级共享异步互斥锁：刷新、重授权与删除均须获取该锁，避免并发竞态。
    pub fn account_lock(&self, account_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.inner.account_locks.lock().unwrap();
        locks
            .entry(account_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// 守护进程停机时以有界超时等待所有在途 detached OAuth 刷新完成（避免中断 Keychain 落盘）。
    pub async fn wait_for_inflight_refreshes(&self, timeout: Duration) {
        let handles: Vec<tokio::task::JoinHandle<()>> = {
            let mut list = self.inner.in_flight_refreshes.lock().unwrap();
            list.retain(|h| !h.is_finished());
            std::mem::take(&mut *list)
        };
        if handles.is_empty() {
            return;
        }
        let _ = tokio::time::timeout(timeout, async move {
            for handle in handles {
                let _ = handle.await;
            }
        })
        .await;
    }

    /// 判断某账户的指定凭据代号是否已因撤权进入 `NeedsCredentials`。
    pub fn is_reauth_required(&self, account_id: &str, credential_generation: u32) -> bool {
        self.reauth_detail_code(account_id, credential_generation)
            .is_some()
    }

    /// 返回指定代号的撤权 `AccountDetailCode`（未撤权则返回 `None`）。
    pub fn reauth_detail_code(
        &self,
        account_id: &str,
        credential_generation: u32,
    ) -> Option<AccountDetailCode> {
        self.inner
            .revoked_generations
            .lock()
            .unwrap()
            .get(account_id)
            .filter(|entry| entry.credential_generation == credential_generation)
            .map(|entry| entry.detail_code)
    }

    /// 显式标记某代号需要重新授权并清除内存 access_token 缓存。
    pub fn mark_reauth_required(
        &self,
        account_id: &str,
        credential_generation: u32,
        detail_code: AccountDetailCode,
    ) {
        self.inner
            .mark_reauth_required(account_id, credential_generation, detail_code);
    }

    /// 重授权或删除账户时在账户锁下清空旧缓存与撤权状态。
    pub async fn purge_account(&self, account_id: &str) {
        let lock = self.account_lock(account_id);
        let _guard = lock.lock().await;
        self.clear_account_cache_locked(account_id);
    }

    /// 调用方已持有 `account_lock(account_id)` 时直接清空缓存、撤权、凭据挂起与限流状态。
    pub fn clear_account_cache_locked(&self, account_id: &str) {
        self.inner.access_cache.lock().unwrap().remove(account_id);
        self.inner
            .revoked_generations
            .lock()
            .unwrap()
            .remove(account_id);
        self.inner
            .credential_halted
            .lock()
            .unwrap()
            .remove(account_id);
        self.inner
            .rate_limited_until
            .lock()
            .unwrap()
            .remove(account_id);
    }

    /// 调用方已持有 `account_lock(account_id)` 且完成凭据持久化与目录发布后，
    /// 将刚换取的短期 `access_token` 写入有界内存缓存，避免首次连接立刻重复刷新。
    pub fn seed_access_token_locked(
        &self,
        account_id: &str,
        credential_generation: u32,
        access_token: Zeroizing<String>,
        expires_at: Instant,
        granted_scopes: Vec<String>,
    ) {
        let now = Instant::now();
        if now + EARLY_REFRESH_WINDOW >= expires_at {
            return;
        }
        let mut cache = self.inner.access_cache.lock().unwrap();
        if cache.len() >= MAX_CACHED_ACCESS_TOKENS && !cache.contains_key(account_id) {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, entry)| entry.inserted_at)
                .map(|(k, _)| k.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(
            account_id.to_string(),
            CachedAccessToken {
                credential_generation,
                access_token,
                expires_at,
                granted_scopes,
                inserted_at: now,
            },
        );
    }

    /// 校验 OAuth2 ID Token（含签名/算法、租户 `iss` + JWK `issuer`、`aud == client_id`、
    /// `exp`/`nbf` 及 `nonce`），提取稳定 `issuer + sub` 身份。
    pub async fn verify_id_token(
        &self,
        provider_id: &str,
        id_token: &str,
        expected_client_id: &str,
        expected_nonce: &str,
        now_unix: Option<u64>,
        account_id: Option<&str>,
    ) -> Result<VerifiedIdToken, OAuthError> {
        let spec = self
            .inner
            .registry
            .get(provider_id)
            .ok_or_else(|| OAuthError::new(OAuthStage::Config, OAuthErrorKind::UnknownProvider))?;
        spec.validate_client_id(expected_client_id)?;
        let invalid = || OAuthError::new(OAuthStage::IdTokenVerify, OAuthErrorKind::IdTokenInvalid);

        let mut parts = id_token.split('.');
        let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(invalid());
        };
        if header_b64.is_empty() || payload_b64.is_empty() || sig_b64.is_empty() {
            return Err(invalid());
        }

        let header_bytes = decode_b64url_nopad(header_b64)?;
        let header: JwtHeader = serde_json::from_slice(&header_bytes).map_err(|_| invalid())?;
        if !matches!(
            header.alg.as_str(),
            "RS256" | "RS384" | "RS512" | "ES256" | "ES384"
        ) {
            return Err(invalid());
        }
        let kid = header.kid.as_deref().filter(|k| !k.is_empty()).ok_or_else(invalid)?;

        let payload_bytes = decode_b64url_nopad(payload_b64)?;
        let claims: JwtClaims = serde_json::from_slice(&payload_bytes).map_err(|_| invalid())?;
        let signature = decode_b64url_nopad(sig_b64)?;

        let jwk = self.lookup_jwk(spec, kid, account_id).await?;
        let signing_input = format!("{header_b64}.{payload_b64}");
        verify_jws_signature(&jwk, &header.alg, signing_input.as_bytes(), &signature)?;

        // 校验 aud / azp
        let aud_matches = match &claims.aud {
            JwtAudience::One(aud) => aud == expected_client_id,
            JwtAudience::Many(auds) => {
                auds.iter().any(|a| a == expected_client_id)
                    && claims
                        .azp
                        .as_deref()
                        .map(|azp| azp == expected_client_id)
                        .unwrap_or(auds.len() == 1)
            }
        };
        if !aud_matches {
            return Err(invalid());
        }

        // 校验 nonce（常量时间比较）
        let token_nonce = claims.nonce.as_deref().ok_or_else(invalid)?;
        if token_nonce.len() != expected_nonce.len()
            || !bool::from(token_nonce.as_bytes().ct_eq(expected_nonce.as_bytes()))
        {
            return Err(invalid());
        }

        // 校验 exp / nbf
        let now = now_unix.unwrap_or_else(unix_now_secs);
        if now >= claims.exp.saturating_add(JWT_CLOCK_SKEW_SECS) {
            return Err(invalid());
        }
        if let Some(nbf) = claims.nbf {
            if now.saturating_add(JWT_CLOCK_SKEW_SECS) < nbf {
                return Err(invalid());
            }
        }

        validate_subject_shape(&claims.sub).map_err(|_| invalid())?;
        validate_issuer_and_jwk_issuer(&spec.issuer_policy, &claims, &jwk)?;

        Ok(VerifiedIdToken {
            issuer: claims.iss,
            subject: claims.sub,
            tenant_id: claims.tid,
            email_hint: claims.email,
            preferred_username: claims.preferred_username,
        })
    }

    async fn lookup_jwk(
        &self,
        spec: &OAuth2ProviderSpec,
        kid: &str,
        account_id: Option<&str>,
    ) -> Result<CachedJwk, OAuthError> {
        let now = Instant::now();
        let (cached_hit, allow_force_refresh) = {
            let cache = self.inner.jwks_cache.lock().unwrap();
            match cache.get(&spec.id) {
                Some(entry) if now.duration_since(entry.fetched_at) < JWKS_CACHE_TTL => {
                    let hit = entry.keys.iter().find(|k| k.kid == kid).cloned();
                    let can_force =
                        now.duration_since(entry.fetched_at) >= JWKS_MIN_FORCE_REFRESH_INTERVAL;
                    (hit, can_force)
                }
                _ => (None, true),
            }
        };
        if let Some(jwk) = cached_hit {
            return Ok(jwk);
        }
        if !allow_force_refresh {
            return Err(OAuthError::new(
                OAuthStage::IdTokenVerify,
                OAuthErrorKind::IdTokenInvalid,
            ));
        }

        let response = bounded_https_request(
            &spec.jwks_endpoint,
            Method::GET,
            None,
            self.inner.proxy.as_deref(),
            account_id,
            spec.extra_root_ca_der.as_deref(),
            self.inner.http_timeout,
            OAuthStage::JwksFetch,
        )
        .await?;
        let status = response.status.as_u16();
        if status == 429 {
            return Err(OAuthError::with_retry_after(
                OAuthStage::JwksFetch,
                OAuthErrorKind::RateLimited,
                status,
                response.retry_after_secs,
            ));
        }
        if (500..=599).contains(&status) {
            return Err(OAuthError::with_http_status(
                OAuthStage::JwksFetch,
                OAuthErrorKind::ProviderUnavailable,
                status,
            ));
        }
        if !response.status.is_success() {
            return Err(OAuthError::with_http_status(
                OAuthStage::JwksFetch,
                OAuthErrorKind::InvalidResponse,
                status,
            ));
        }
        let keys = parse_jwks_document(&response.body)?;
        let found = keys.iter().find(|k| k.kid == kid).cloned();
        {
            let mut cache = self.inner.jwks_cache.lock().unwrap();
            if cache.len() >= 16 && !cache.contains_key(&spec.id) {
                if let Some(oldest_key) = cache
                    .iter()
                    .min_by_key(|(_, entry)| entry.fetched_at)
                    .map(|(k, _)| k.clone())
                {
                    cache.remove(&oldest_key);
                }
            }
            cache.insert(
                spec.id.clone(),
                CachedJwks {
                    fetched_at: Instant::now(),
                    keys,
                },
            );
        }
        found.ok_or_else(|| OAuthError::new(OAuthStage::IdTokenVerify, OAuthErrorKind::IdTokenInvalid))
    }

    /// 获取可用的短期 `access_token`（单飞锁 + detached 锁保护刷新 + 120s 提前刷新 + 同代号原位 RT 轮换）。
    pub async fn get_access_token(
        &self,
        account_id: &str,
        oauth_ref: &OAuthAccountRef,
        required_scope: OAuthMailScope,
    ) -> Result<Zeroizing<String>, OAuthError> {
        let spec = self
            .inner
            .registry
            .get(&oauth_ref.provider)
            .ok_or_else(|| OAuthError::new(OAuthStage::Config, OAuthErrorKind::UnknownProvider))?;
        spec.validate_client_id(&oauth_ref.client_id)?;
        let required_scope_str = spec.required_scope_for(required_scope);

        // 快速路径 1：该代号已撤权，零网络立即返回 ReauthRequired。
        if self.is_reauth_required(account_id, oauth_ref.credential_generation) {
            return Err(OAuthError::new(
                OAuthStage::TokenRefresh,
                OAuthErrorKind::ReauthRequired,
            ));
        }

        // 快速路径 2：缓存命中且未进入提前刷新窗口。
        if let Some(token) = self.inner.try_cached_token(
            account_id,
            oauth_ref.credential_generation,
            required_scope_str,
        )? {
            return Ok(token);
        }

        // 快速路径 3：仍处于上游 429 Retry-After 退避窗口内，不重复打上游。
        if let Some(remaining) = self.inner.rate_limit_remaining_secs(account_id) {
            return Err(OAuthError::with_retry_after(
                OAuthStage::TokenRefresh,
                OAuthErrorKind::RateLimited,
                429,
                Some(remaining),
            ));
        }

        // 快速路径 4：钥匙串已被用户取消或拒绝访问，停止自动刷新直到显式用户操作清除。
        if let Some((cred_kind, os_status)) =
            self.credential_halt_kind(account_id, oauth_ref.credential_generation)
        {
            return Err(OAuthError::with_credential_kind(
                OAuthStage::CredentialStore,
                OAuthErrorKind::CredentialLocked,
                cred_kind,
                os_status,
            ));
        }

        // 账户级单飞互斥锁（P0-3）：使用 `lock_owned()` 获取 `OwnedMutexGuard`，并连同锁一起
        // move 进 detached 后台任务；即使调用方 future 在 HTTP 换票期间被取消，锁也不会提前释放，
        // 彻底阻断并发 `invalid_grant` 误报重授权及删号后孤儿凭据写盘。
        let lock = self.account_lock(account_id);
        let guard = lock.lock_owned().await;

        // 锁内二次检查撤权、凭据挂起、缓存、限流与活跃代号。
        if self.is_reauth_required(account_id, oauth_ref.credential_generation) {
            return Err(OAuthError::new(
                OAuthStage::TokenRefresh,
                OAuthErrorKind::ReauthRequired,
            ));
        }
        if let Some((cred_kind, os_status)) =
            self.credential_halt_kind(account_id, oauth_ref.credential_generation)
        {
            return Err(OAuthError::with_credential_kind(
                OAuthStage::CredentialStore,
                OAuthErrorKind::CredentialLocked,
                cred_kind,
                os_status,
            ));
        }
        if let Some(token) = self.inner.try_cached_token(
            account_id,
            oauth_ref.credential_generation,
            required_scope_str,
        )? {
            return Ok(token);
        }
        if !self
            .inner
            .is_generation_active(account_id, oauth_ref.credential_generation)
        {
            return Err(OAuthError::new(
                OAuthStage::TokenRefresh,
                OAuthErrorKind::AccountInactive,
            ));
        }
        if let Some(remaining) = self.inner.rate_limit_remaining_secs(account_id) {
            return Err(OAuthError::with_retry_after(
                OAuthStage::TokenRefresh,
                OAuthErrorKind::RateLimited,
                429,
                Some(remaining),
            ));
        }

        let (tx, rx) = tokio::sync::oneshot::channel();
        let inner = Arc::clone(&self.inner);
        let account_id_owned = account_id.to_string();
        let oauth_ref_owned = oauth_ref.clone();
        let spec_owned = spec.clone();
        let required_scope_owned = required_scope_str.to_string();
        let handle = tokio::spawn(async move {
            let _guard = guard;
            let result = inner
                .refresh_and_persist_locked(
                    &account_id_owned,
                    &oauth_ref_owned,
                    &spec_owned,
                    &required_scope_owned,
                )
                .await;
            let _ = tx.send(result);
        });
        {
            let mut in_flight = self.inner.in_flight_refreshes.lock().unwrap();
            in_flight.retain(|h| !h.is_finished());
            in_flight.push(handle);
        }

        rx.await.unwrap_or_else(|_| {
            Err(OAuthError::new(
                OAuthStage::TokenRefresh,
                OAuthErrorKind::NetworkFailed,
            ))
        })
    }
}

impl OAuthTokenServiceInner {
    fn is_generation_active(&self, account_id: &str, generation: u32) -> bool {
        let checker = self.active_checker.lock().unwrap().clone();
        match checker {
            Some(check) => check(account_id, generation),
            None => true,
        }
    }

    fn mark_reauth_required(
        &self,
        account_id: &str,
        credential_generation: u32,
        detail_code: AccountDetailCode,
    ) {
        let should_notify = {
            let mut revoked = self.revoked_generations.lock().unwrap();
            let already = revoked
                .get(account_id)
                .is_some_and(|entry| entry.credential_generation == credential_generation);
            revoked.insert(
                account_id.to_string(),
                RevokedEntry {
                    credential_generation,
                    detail_code,
                },
            );
            !already
        };
        self.access_cache.lock().unwrap().remove(account_id);
        if should_notify {
            let hook = self.reauth_hook.lock().unwrap().clone();
            if let Some(hook) = hook {
                hook(account_id, detail_code);
            }
        }
    }

    fn rate_limit_remaining_secs(&self, account_id: &str) -> Option<u64> {
        let mut limits = self.rate_limited_until.lock().unwrap();
        let until = *limits.get(account_id)?;
        let now = Instant::now();
        if now >= until {
            limits.remove(account_id);
            return None;
        }
        let rem = until.duration_since(now);
        Some(rem.as_secs().max(1))
    }

    fn record_rate_limit(&self, account_id: &str, retry_after_secs: Option<u64>) {
        if let Some(secs) = retry_after_secs.filter(|s| *s > 0) {
            let clamped = secs.min(MAX_RETRY_AFTER_SECS);
            let until = Instant::now() + Duration::from_secs(clamped);
            self.rate_limited_until
                .lock()
                .unwrap()
                .insert(account_id.to_string(), until);
        }
    }

    fn mark_startup_settled(&self, account_id: &str) {
        if let Some(gate) = self.startup_gate.lock().unwrap().clone() {
            gate.mark_settled(account_id);
        }
    }

    async fn wait_startup_loads_settled(&self) {
        let gate = self.startup_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.wait_settled().await;
        }
    }

    fn record_credential_halt(
        &self,
        account_id: &str,
        credential_generation: u32,
        cred_kind: CredentialErrorKind,
        os_status: Option<i32>,
    ) {
        self.credential_halted.lock().unwrap().insert(
            account_id.to_string(),
            CredentialHaltEntry {
                credential_generation,
                kind: cred_kind,
                os_status,
            },
        );
    }

    /// 已持有账户 `OwnedMutexGuard` 期间执行完整刷新链路：经专用串行工作器读 RT →
    /// 等待启动期其余账户初始凭据加载收敛 → HTTPS 换票 → 比较字节（无变化跳过写盘）→
    /// 二次核对 generation → 高优原位写回新 RT → 发布内存缓存（严格保持 persist-before-publish）。
    async fn refresh_and_persist_locked(
        &self,
        account_id: &str,
        oauth_ref: &OAuthAccountRef,
        spec: &OAuth2ProviderSpec,
        required_scope_str: &str,
    ) -> Result<Zeroizing<String>, OAuthError> {
        // 经专用单线程串行凭据工作器读取 Keychain 中的 refresh_token，避免阻塞 reactor 与并发竞态。
        let key = CredentialKey::new(
            account_id.to_string(),
            CredentialRole::OAuthRefresh,
            oauth_ref.credential_generation,
        );
        let loaded_res = self.cred_worker.load_async(key.clone()).await;
        // 无论读取成功还是失败，标记本账户启动期初始凭据读取已收敛，放行同批协调门闩。
        self.mark_startup_settled(account_id);

        let loaded = loaded_res.map_err(|err| {
            let oauth_err = OAuthError::from_credential_error(&err);
            if oauth_err.requires_user_action() {
                self.record_credential_halt(
                    account_id,
                    oauth_ref.credential_generation,
                    err.kind(),
                    err.status,
                );
            }
            oauth_err
        })?;

        let refresh_token = Zeroizing::new(
            std::str::from_utf8(loaded.expose())
                .map_err(|_| {
                    OAuthError::new(
                        OAuthStage::CredentialStore,
                        OAuthErrorKind::CredentialStoreFailed,
                    )
                })?
                .to_string(),
        );
        drop(loaded);

        // 启动错峰协调：短暂等待其余已启用账户完成启动期初始凭据读取后再发起 HTTPS 换票，
        // 避免本账户拿到轮换 RT 后与另一账户正在弹出的 Keychain 密码窗竞争。
        self.wait_startup_loads_settled().await;

        if !self.is_generation_active(account_id, oauth_ref.credential_generation) {
            return Err(OAuthError::new(
                OAuthStage::TokenRefresh,
                OAuthErrorKind::AccountInactive,
            ));
        }

        let granted = match exchange_refresh_token(
            spec,
            &oauth_ref.client_id,
            &refresh_token,
            self.proxy.as_deref(),
            Some(account_id),
            self.http_timeout,
        )
        .await
        {
            Ok(granted) => granted,
            Err(error) => {
                if error.kind == OAuthErrorKind::RateLimited {
                    self.record_rate_limit(account_id, error.retry_after_secs);
                } else if error.is_reauth_required() {
                    self.mark_reauth_required(
                        account_id,
                        oauth_ref.credential_generation,
                        AccountDetailCode::OAuthReauthRequired,
                    );
                }
                return Err(error);
            }
        };

        // 写回 Keychain 前再次核对账户仍活跃且仍处于同一 generation（防删除/重授权竞态）。
        if !self.is_generation_active(account_id, oauth_ref.credential_generation) {
            return Err(OAuthError::new(
                OAuthStage::TokenRefresh,
                OAuthErrorKind::AccountInactive,
            ));
        }

        // 在释放 `refresh_token` 前做常量时间字节比对：若上游返回的 RT 与现有 RT 逐字节一致，
        // 直接跳过 Keychain 写盘（消除无意义的每小时 `SecItemUpdate`）。
        let rotated_rt = match granted.refresh_token {
            Some(new_rt) => {
                let unchanged = new_rt.len() == refresh_token.len()
                    && bool::from(new_rt.as_bytes().ct_eq(refresh_token.as_bytes()));
                if unchanged {
                    None
                } else {
                    Some(new_rt)
                }
            }
            None => None,
        };
        drop(refresh_token);

        // 普通刷新：仅当上游返回了不同的新 RT 时，以 High 优先级在同 generation 原位更新
        // （update-only，绝不先删后写；写失败时保留原 Keychain 条目、不发布新内存缓存、立即返回分类错误）。
        if let Some(new_rt) = rotated_rt {
            if new_rt.len() > MAX_OAUTH_SECRET_BYTES {
                return Err(OAuthError::new(
                    OAuthStage::CredentialStore,
                    OAuthErrorKind::CredentialOversize,
                ));
            }
            let bytes = Zeroizing::new(new_rt.as_bytes().to_vec());
            self.cred_worker
                .update_existing_async(key, bytes, CredentialOpPriority::High)
                .await
                .map_err(|err| {
                    let oauth_err = OAuthError::from_credential_error(&err);
                    if oauth_err.requires_user_action() {
                        self.record_credential_halt(
                            account_id,
                            oauth_ref.credential_generation,
                            err.kind(),
                            err.status,
                        );
                    }
                    oauth_err
                })?;
        }

        // 仅在持久化成功（或未返回新 RT）后发布到有界内存缓存，并清除任何旧限流记录。
        self.rate_limited_until.lock().unwrap().remove(account_id);
        let now = Instant::now();
        let expires_at = now + Duration::from_secs(granted.expires_in_secs);
        let token_out = granted.access_token.clone();
        let granted_scopes = granted.scopes;

        {
            let mut cache = self.access_cache.lock().unwrap();
            if cache.len() >= MAX_CACHED_ACCESS_TOKENS && !cache.contains_key(account_id) {
                if let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, entry)| entry.inserted_at)
                    .map(|(k, _)| k.clone())
                {
                    cache.remove(&oldest);
                }
            }
            cache.insert(
                account_id.to_string(),
                CachedAccessToken {
                    credential_generation: oauth_ref.credential_generation,
                    access_token: granted.access_token,
                    expires_at,
                    granted_scopes: granted_scopes.clone(),
                    inserted_at: now,
                },
            );
        }

        // 若响应明确给出 scope 列表，校验本次协议所需 scope 是否在其中。
        if !granted_scopes.is_empty()
            && !granted_scopes
                .iter()
                .any(|s| s.eq_ignore_ascii_case(required_scope_str))
        {
            return Err(OAuthError::new(
                OAuthStage::TokenRefresh,
                OAuthErrorKind::MissingScope,
            ));
        }

        Ok(token_out)
    }

    fn try_cached_token(
        &self,
        account_id: &str,
        credential_generation: u32,
        required_scope: &str,
    ) -> Result<Option<Zeroizing<String>>, OAuthError> {
        let cache = self.access_cache.lock().unwrap();
        let Some(entry) = cache.get(account_id) else {
            return Ok(None);
        };
        if entry.credential_generation != credential_generation {
            return Ok(None);
        }
        let now = Instant::now();
        if now + EARLY_REFRESH_WINDOW >= entry.expires_at {
            return Ok(None);
        }
        if !entry.granted_scopes.is_empty()
            && !entry
                .granted_scopes
                .iter()
                .any(|s| s.eq_ignore_ascii_case(required_scope))
        {
            return Err(OAuthError::new(
                OAuthStage::TokenRefresh,
                OAuthErrorKind::MissingScope,
            ));
        }
        Ok(Some(entry.access_token.clone()))
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use maild_proxy::{ProxyEndpoint, ProxyProtocol};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    fn sample_proxy_route() -> ResolvedRoute {
        ResolvedRoute::Proxy(ProxyEndpoint {
            protocol: ProxyProtocol::Http,
            host: "127.0.0.1".into(),
            port: 8080,
            username: None,
            password: None,
        })
    }

    #[test]
    fn classify_tls_handshake_failure_distinguishes_disconnect_from_tls_errors() {
        let proxy_route = sample_proxy_route();
        let direct_route = ResolvedRoute::Direct;

        // 0-byte EOF -> ProxyFailed on Proxy route, NetworkFailed on Direct route.
        let zero_eof = HandshakeIoSnapshot {
            bytes_read: 0,
            saw_eof: true,
            io_error_kind: None,
        };
        assert_eq!(
            classify_tls_handshake_failure(&proxy_route, zero_eof),
            OAuthErrorKind::ProxyFailed
        );
        assert_eq!(
            classify_tls_handshake_failure(&direct_route, zero_eof),
            OAuthErrorKind::NetworkFailed
        );

        // Socket-level disconnect kinds -> ProxyFailed / NetworkFailed.
        for kind in [
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::TimedOut,
        ] {
            let snap = HandshakeIoSnapshot {
                bytes_read: 0,
                saw_eof: false,
                io_error_kind: Some(kind),
            };
            assert_eq!(
                classify_tls_handshake_failure(&proxy_route, snap),
                OAuthErrorKind::ProxyFailed,
                "proxy disconnect {kind:?}"
            );
            assert_eq!(
                classify_tls_handshake_failure(&direct_route, snap),
                OAuthErrorKind::NetworkFailed,
                "direct disconnect {kind:?}"
            );
        }

        // Real TLS cert/hostname/protocol errors (handshake bytes received, no disconnect IO error)
        // strictly stay TlsFailed on both Proxy and Direct routes.
        let cert_err = HandshakeIoSnapshot {
            bytes_read: 1024,
            saw_eof: false,
            io_error_kind: None,
        };
        assert_eq!(
            classify_tls_handshake_failure(&proxy_route, cert_err),
            OAuthErrorKind::TlsFailed
        );
        assert_eq!(
            classify_tls_handshake_failure(&direct_route, cert_err),
            OAuthErrorKind::TlsFailed
        );

        // Alert bytes read followed by clean EOF still stays TlsFailed (bytes_read > 0).
        let alert_then_eof = HandshakeIoSnapshot {
            bytes_read: 7,
            saw_eof: true,
            io_error_kind: None,
        };
        assert_eq!(
            classify_tls_handshake_failure(&proxy_route, alert_then_eof),
            OAuthErrorKind::TlsFailed
        );
        assert_eq!(
            classify_tls_handshake_failure(&direct_route, alert_then_eof),
            OAuthErrorKind::TlsFailed
        );

        // Non-disconnect IO error kind (e.g. Other) with no 0-byte EOF stays TlsFailed.
        let other_err = HandshakeIoSnapshot {
            bytes_read: 128,
            saw_eof: false,
            io_error_kind: Some(io::ErrorKind::Other),
        };
        assert_eq!(
            classify_tls_handshake_failure(&proxy_route, other_err),
            OAuthErrorKind::TlsFailed
        );
    }

    #[test]
    fn classify_proxy_connect_error_retryability() {
        assert_eq!(
            classify_proxy_connect_error(ProxyErrorKind::ProxyConnectFailed),
            (OAuthErrorKind::ProxyFailed, true)
        );
        assert_eq!(
            classify_proxy_connect_error(ProxyErrorKind::TunnelFailed),
            (OAuthErrorKind::ProxyFailed, true)
        );
        assert_eq!(
            classify_proxy_connect_error(ProxyErrorKind::DirectConnectFailed),
            (OAuthErrorKind::NetworkFailed, true)
        );
        assert_eq!(
            classify_proxy_connect_error(ProxyErrorKind::AuthRequired),
            (OAuthErrorKind::ProxyFailed, false)
        );
        assert_eq!(
            classify_proxy_connect_error(ProxyErrorKind::InvalidConfig),
            (OAuthErrorKind::ProxyFailed, false)
        );
        assert_eq!(
            classify_proxy_connect_error(ProxyErrorKind::ProxyTimeout),
            (OAuthErrorKind::Timeout, false)
        );
        assert_eq!(
            classify_proxy_connect_error(ProxyErrorKind::DirectConnectTimeout),
            (OAuthErrorKind::Timeout, false)
        );
        assert_eq!(
            classify_proxy_connect_error(ProxyErrorKind::AddressBlocked),
            (OAuthErrorKind::NetworkFailed, false)
        );
    }

    #[tokio::test]
    async fn handshake_io_tracker_records_eof_bytes_and_stops_after_handshake() {
        let (mut server, client) = tokio::io::duplex(64);
        let (mut tracked, handle) = HandshakeIoTracker::new(client);

        // Zero-length read buffer must NOT count as EOF even when inner returns Ready(Ok(())).
        server.write_all(b"hello").await.unwrap();
        let mut empty = [];
        let n = tracked.read(&mut empty).await.unwrap();
        assert_eq!(n, 0);
        assert!(!handle.snapshot().saw_eof);

        // Read handshake bytes.
        let mut buf = [0u8; 16];
        let n = tracked.read(&mut buf).await.unwrap();
        assert_eq!(n, 5);
        assert_eq!(handle.snapshot().bytes_read, 5);
        assert!(!handle.snapshot().saw_eof);

        // After finish_handshake, subsequent EOF is not tracked.
        handle.finish_handshake();
        drop(server);
        let n = tracked.read(&mut buf).await.unwrap();
        assert_eq!(n, 0);
        assert!(!handle.snapshot().saw_eof);

        // Clean 0-byte EOF during handshake IS tracked.
        let (eof_server, eof_client) = tokio::io::duplex(64);
        let (mut eof_tracked, eof_handle) = HandshakeIoTracker::new(eof_client);
        drop(eof_server);
        let n = eof_tracked.read(&mut buf).await.unwrap();
        assert_eq!(n, 0);
        assert_eq!(
            eof_handle.snapshot(),
            HandshakeIoSnapshot {
                bytes_read: 0,
                saw_eof: true,
                io_error_kind: None,
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn identical_rt_skips_keychain_write_while_changed_rt_persists_before_publish() {
        use std::sync::atomic::AtomicUsize;

        struct CountingStore {
            inner: crate::credential::MemoryCredentialStore,
            write_calls: AtomicUsize,
            load_calls: AtomicUsize,
        }

        impl CredentialStore for CountingStore {
            fn save(&self, key: &CredentialKey, secret: &[u8]) -> Result<(), CredentialError> {
                self.write_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.save(key, secret)
            }

            fn update_existing(
                &self,
                key: &CredentialKey,
                secret: &[u8],
            ) -> Result<(), CredentialError> {
                self.write_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.update_existing(key, secret)
            }

            fn load(&self, key: &CredentialKey) -> Result<crate::credential::SecretBuffer, CredentialError> {
                self.load_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.load(key)
            }

            fn delete(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
                self.inner.delete(key)
            }

            fn list_attrs(&self) -> Result<Vec<String>, CredentialError> {
                self.inner.list_attrs()
            }

            fn contains(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
                self.inner.contains(key)
            }
        }

        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let cert_der = rustls::pki_types::CertificateDer::from(cert.cert.der().to_vec());
        let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()),
        );
        let tls_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls_cfg));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let returned_rt = Arc::new(Mutex::new(String::from("rt-same-v1")));
        let token_hits = Arc::new(AtomicUsize::new(0));
        let returned_rt_srv = Arc::clone(&returned_rt);
        let token_hits_srv = Arc::clone(&token_hits);
        let srv = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let returned_rt = Arc::clone(&returned_rt_srv);
                let hits = Arc::clone(&token_hits_srv);
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut buf = [0u8; 4096];
                    let _ = tls.read(&mut buf).await;
                    let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    let rt = returned_rt.lock().unwrap().clone();
                    let body = format!(
                        r#"{{"access_token":"at-{n}","refresh_token":"{rt}","expires_in":3600,"token_type":"Bearer","scope":"imap"}}"#
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.flush().await;
                });
            }
        });

        let mut spec = OAuth2ProviderSpec::microsoft();
        spec.id = "test_rt_skip".into();
        spec.token_endpoint = OAuthHttpsEndpoint::new("127.0.0.1", port, "/token");
        spec.default_client_id = Some("client-rt".into());
        spec.client_id_env_var = None;
        spec.client_id_format = ClientIdFormat::NonEmptyAscii;
        spec.scopes = vec!["imap".into()];
        spec.required_imap_scope = "imap".into();
        spec.required_smtp_scope = "imap".into();
        spec.extra_root_ca_der = Some(cert.cert.der().to_vec());

        let store = Arc::new(CountingStore {
            inner: crate::credential::MemoryCredentialStore::new(),
            write_calls: AtomicUsize::new(0),
            load_calls: AtomicUsize::new(0),
        });
        let acct = crate::account_catalog::generate_account_id();
        let key = CredentialKey::new(&acct, CredentialRole::OAuthRefresh, 1);
        store.inner.save(&key, b"rt-same-v1").unwrap();

        let service = OAuthTokenService::new(
            Arc::new(OAuth2ProviderRegistry::from_specs([spec])),
            store.clone(),
            None,
        );
        let oauth_ref = OAuthAccountRef {
            provider: "test_rt_skip".into(),
            client_id: "client-rt".into(),
            issuer: "https://login.microsoftonline.com/test/v2.0".into(),
            subject: "sub-rt".into(),
            credential_generation: 1,
        };

        // 1. Upstream returns identical RT bytes -> 0 Keychain write calls, AT is published.
        let at1 = service
            .get_access_token(&acct, &oauth_ref, OAuthMailScope::Imap)
            .await
            .unwrap();
        assert_eq!(at1.as_str(), "at-1");
        assert_eq!(
            store.write_calls.load(Ordering::SeqCst),
            0,
            "byte-identical refresh_token MUST trigger 0 Keychain write calls"
        );

        // 2. Upstream returns a changed RT while save fails -> persist-before-publish MUST NOT cache AT!
        service.purge_account(&acct).await;
        *returned_rt.lock().unwrap() = "rt-rotated-v2".into();
        store.inner.set_save_failure(true);
        let err = service
            .get_access_token(&acct, &oauth_ref, OAuthMailScope::Imap)
            .await
            .unwrap_err();
        assert_eq!(err.kind, OAuthErrorKind::CredentialLocked);
        assert_eq!(store.write_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            store.inner.load(&key).unwrap().expose(),
            b"rt-same-v1",
            "old RT must remain intact on save failure"
        );
        assert!(
            service
                .inner
                .try_cached_token(&acct, 1, "imap")
                .unwrap()
                .is_none(),
            "AT MUST NOT be published before rotated RT persists"
        );

        // 3. Re-enable save -> changed RT persists cleanly BEFORE AT is published.
        store.inner.set_save_failure(false);
        let at3 = service
            .get_access_token(&acct, &oauth_ref, OAuthMailScope::Imap)
            .await
            .unwrap();
        assert_eq!(at3.as_str(), "at-3");
        assert_eq!(store.write_calls.load(Ordering::SeqCst), 2);
        assert_eq!(store.inner.load(&key).unwrap().expose(), b"rt-rotated-v2");
        assert_eq!(
            service
                .inner
                .try_cached_token(&acct, 1, "imap")
                .unwrap()
                .unwrap()
                .as_str(),
            "at-3"
        );

        // 4. UserCanceled / AuthDenied halt automatic retries until explicitly cleared.
        service.purge_account(&acct).await;
        let loads_before = store.load_calls.load(Ordering::SeqCst);
        store
            .inner
            .set_load_failure(Some(CredentialErrorKind::UserCanceled));
        let err1 = service
            .get_access_token(&acct, &oauth_ref, OAuthMailScope::Imap)
            .await
            .unwrap_err();
        assert_eq!(err1.kind, OAuthErrorKind::CredentialLocked);
        assert_eq!(
            err1.credential_error_kind,
            Some(CredentialErrorKind::UserCanceled)
        );
        assert!(err1.requires_user_action());
        assert_eq!(store.load_calls.load(Ordering::SeqCst), loads_before + 1);
        // Second call is short-circuited with 0 extra Keychain loads!
        let err2 = service
            .get_access_token(&acct, &oauth_ref, OAuthMailScope::Imap)
            .await
            .unwrap_err();
        assert_eq!(err2.kind, OAuthErrorKind::CredentialLocked);
        assert_eq!(
            err2.credential_error_kind,
            Some(CredentialErrorKind::UserCanceled)
        );
        assert_eq!(
            store.load_calls.load(Ordering::SeqCst),
            loads_before + 1,
            "halted OAuth account must NOT re-prompt Keychain automatically"
        );
        // Clearing halt after explicit user action allows retry cleanly.
        store.inner.set_load_failure(None);
        service.clear_credential_halt(&acct);
        let at4 = service
            .get_access_token(&acct, &oauth_ref, OAuthMailScope::Imap)
            .await
            .unwrap();
        assert_eq!(at4.as_str(), "at-4");

        // 5. StartupCredentialGate defers OAuth HTTPS exchange until sibling startup load settles.
        service.purge_account(&acct).await;
        let gate = StartupCredentialGate::new(
            vec![acct.clone(), "acct_sibling_prompting".into()],
            Duration::from_secs(5),
        );
        service.set_startup_gate(Arc::clone(&gate));
        let hits_before_gate = token_hits.load(Ordering::SeqCst);
        let svc_arc = Arc::new(service);
        let svc_c = Arc::clone(&svc_arc);
        let acct_c = acct.clone();
        let oref_c = oauth_ref.clone();
        let staggered = tokio::spawn(async move {
            svc_c
                .get_access_token(&acct_c, &oref_c, OAuthMailScope::Imap)
                .await
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !staggered.is_finished(),
            "OAuth token exchange must wait while sibling account initial load is still pending"
        );
        assert_eq!(
            token_hits.load(Ordering::SeqCst),
            hits_before_gate,
            "0 HTTPS token requests before sibling initial load settles"
        );
        gate.mark_settled("acct_sibling_prompting");
        let at5 = tokio::time::timeout(Duration::from_secs(3), staggered)
            .await
            .expect("staggered refresh resumes immediately once gate settles")
            .unwrap()
            .unwrap();
        assert_eq!(at5.as_str(), "at-5");

        srv.abort();
    }
}
