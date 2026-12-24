//! account_catalog：受管账户目录 `accounts.toml`（ADR-0015 §1/§2）。
//!
//! 边界：
//! - 仅非秘密配置；秘密只进平台凭据库（`crate::credential`）；
//! - 仅由 Agent 写入；同目录临时文件 + fsync + 原子 rename + 父目录 fsync 发布；
//! - owner 必须是当前用户，普通文件、单硬链接、无符号链接，Unix mode 0600；
//! - 未知 `format_version` 在任何凭据或网络副作用之前 fail-closed；
//! - 首次保存才创建文件，空安装不制造额外状态。

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 当前目录格式版本。未来版本在任何副作用前拒绝。
/// - v1：仅内置 imap/smtp 密码变体；
/// - v2（M4-05，ADR-0021）：新增委托变体 `kind="plugin"`；
/// - v3：新增单一共享 OAuth2 凭据引用与按协议 `auth = "password" | "oauth2"`；
///
/// 读取兼容 v1/v2/v3，任何写入一律落盘 v3。
pub const CATALOG_FORMAT_VERSION: u64 = 3;
/// 仍可读取的最老目录版本（v1：仅内置 imap/smtp 密码变体）。
pub const MIN_SUPPORTED_FORMAT_VERSION: u64 = 1;
/// 未归档 profile 数量上限。
pub const MAX_UNARCHIVED_PROFILES: usize = 64;
pub const MAX_DISPLAY_NAME_BYTES: usize = 128;
pub const MAX_ADDRESS_BYTES: usize = 320;
pub const MAX_USERNAME_BYTES: usize = 320;
pub const MAX_HOST_BYTES: usize = 253;
pub const MAX_MAILBOX_BYTES: usize = 255;
/// 密码类角色单条秘密字节上限。
pub const MAX_SECRET_BYTES: usize = 4096;
/// OAuth2 refresh token 角色独立字节上限（微软/Entra 刷新令牌可超过 4 KiB）。
pub const MAX_OAUTH_SECRET_BYTES: usize = 16384;
/// 凭据库 service 名（不随 bundle ID 改名，见 ADR-0015 §5；取自 `brand.toml` 的
/// `keychain_service`）。
pub const CREDENTIAL_SERVICE: &str = maild_brand::KEYCHAIN_SERVICE;
/// 目录文件读取上限（防误配超大文件拖垮启动）。
const MAX_CATALOG_BYTES: u64 = 1024 * 1024;

// —— 数据模型 ——

/// 受管账户允许的传输安全模式。明文与自签开关只保留给旧配置和 hermetic 测试。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecurityMode {
    /// TLS 直连（993/465 风格）。
    Implicit,
    /// 明文连接后协商 STARTTLS。
    StartTls,
}

impl SecurityMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SecurityMode::Implicit => "implicit",
            SecurityMode::StartTls => "starttls",
        }
    }
}

/// 邮件协议认证方式（v3 新增；v1/v2 缺省一律按 `Password`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthMethod {
    #[default]
    Password,
    OAuth2,
}

impl AuthMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            AuthMethod::Password => "password",
            AuthMethod::OAuth2 => "oauth2",
        }
    }
}

fn is_password_auth(auth: &AuthMethod) -> bool {
    *auth == AuthMethod::Password
}

/// 账户级单一共享 OAuth2 凭据槽的非秘密元数据引用（v3）。
///
/// IMAP 与 SMTP 的 `auth = "oauth2"` 共用同一份 `refresh_token`（存在平台凭据库的
/// `CredentialRole::OAuthRefresh` 角色下，由 `(account_id, oauth_refresh, credential_generation)`
/// 定位），避免双份 RT 轮换失步。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthAccountRef {
    /// 通用 OAuth2 provider 稳定 ID（如 `"microsoft"`；扩展 Gmail 无需改本 schema）。
    pub provider: String,
    /// 本次授权解析并锁定的 OAuth2 `client_id`（不随环境变量变更重绑旧 RT）。
    pub client_id: String,
    /// ID Token 校验得到的稳定租户/签发方 `iss`。
    pub issuer: String,
    /// ID Token 校验得到的稳定主体 `sub`（与 `issuer` 共同标识唯一登录主体）。
    pub subject: String,
    /// 凭据代号（从 1 起单调递增；普通刷新原位复用同代号，重授权/换 client 递增）。
    pub credential_generation: u32,
}

/// 收信 endpoint。运行时始终保存已解析的显式配置，preset 不进入本 schema。
/// `Plugin`（M4-05，ADR-0021）：收信整体委托给受授权插件，凭据不经过本目录。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum IncomingSettings {
    Imap {
        server: String,
        port: u16,
        security: SecurityMode,
        username: String,
        mailbox: String,
        #[serde(default = "default_idle")]
        idle: bool,
        #[serde(default = "default_poll_secs")]
        poll_secs: u64,
        #[serde(default, skip_serializing_if = "is_password_auth")]
        auth: AuthMethod,
    },
    Plugin {
        provider: String,
        /// 委托收信的轮询间隔（秒）。v1 仅 poll（ADR-0021 §4：间隔复用 poll_secs）。
        #[serde(default = "default_poll_secs")]
        poll_secs: u64,
    },
}

fn default_idle() -> bool {
    true
}

fn default_poll_secs() -> u64 {
    60
}

impl IncomingSettings {
    /// 解构 IMAP 字段；委托变体返回 None。
    pub fn imap(
        &self,
    ) -> Option<(
        &str,
        u16,
        SecurityMode,
        &str,
        &str,
        bool,
        u64,
    )> {
        match self {
            IncomingSettings::Imap {
                server,
                port,
                security,
                username,
                mailbox,
                idle,
                poll_secs,
                ..
            } => Some((server, *port, *security, username, mailbox, *idle, *poll_secs)),
            IncomingSettings::Plugin { .. } => None,
        }
    }

    /// 内置 IMAP 的认证方式；委托变体返回 None。
    pub fn auth(&self) -> Option<AuthMethod> {
        match self {
            IncomingSettings::Imap { auth, .. } => Some(*auth),
            IncomingSettings::Plugin { .. } => None,
        }
    }

    /// 委托方向的受托插件 id。
    pub fn provider(&self) -> Option<&str> {
        match self {
            IncomingSettings::Imap { .. } => None,
            IncomingSettings::Plugin { provider, .. } => Some(provider),
        }
    }

    /// 委托方向的轮询间隔（内置 IMAP 复用其字段；此处统一出口）。
    pub fn poll_secs(&self) -> u64 {
        match self {
            IncomingSettings::Imap { poll_secs, .. } => *poll_secs,
            IncomingSettings::Plugin { poll_secs, .. } => *poll_secs,
        }
    }
}

/// SMTP 密码复用方式：与收件相同，或独立保存一份。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CredentialSharing {
    Incoming,
    Separate,
}

/// 发信 endpoint（可省略）。`Plugin`（M4-05，ADR-0021）：发信整体委托给
/// 受授权插件；`from` 由内核填 profile.address，账户凭据不跨缝。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum OutgoingSettings {
    Smtp {
        server: String,
        port: u16,
        security: SecurityMode,
        username: String,
        credential: CredentialSharing,
        #[serde(default, skip_serializing_if = "is_password_auth")]
        auth: AuthMethod,
    },
    Plugin {
        provider: String,
    },
}

impl OutgoingSettings {
    pub fn smtp(&self) -> Option<(&str, u16, SecurityMode, &str, CredentialSharing)> {
        match self {
            OutgoingSettings::Smtp {
                server,
                port,
                security,
                username,
                credential,
                ..
            } => Some((server, *port, *security, username, *credential)),
            OutgoingSettings::Plugin { .. } => None,
        }
    }

    /// 内置 SMTP 的认证方式；委托变体返回 None。
    pub fn auth(&self) -> Option<AuthMethod> {
        match self {
            OutgoingSettings::Smtp { auth, .. } => Some(*auth),
            OutgoingSettings::Plugin { .. } => None,
        }
    }

    /// 委托方向的受托插件 id。
    pub fn provider(&self) -> Option<&str> {
        match self {
            OutgoingSettings::Smtp { .. } => None,
            OutgoingSettings::Plugin { provider } => Some(provider),
        }
    }
}

/// 单个受管账户的非秘密快照。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccountProfile {
    /// `acct_` + 26 位小写 base32 随机标识；创建后不可修改。
    pub id: String,
    /// 从 1 开始，每次成功修改递增（乐观并发控制）。
    pub revision: u64,
    pub display_name: String,
    /// 默认发件地址与账户展示地址。
    pub address: String,
    pub enabled: bool,
    /// 非空表示已移除（软归档）；不挂载且不得保留有效凭据。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<u64>,
    /// 当前 IMAP 密码凭据 item revision（OAuth2 与插件变体必须为空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incoming_credential_revision: Option<u32>,
    /// 独立 SMTP 密码凭据 item revision；复用收件密码、OAuth2 或插件时为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outgoing_credential_revision: Option<u32>,
    /// 单一共享 OAuth2 凭据槽引用（v3）；非 OAuth2 或已归档账户必须为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<OAuthAccountRef>,
    pub incoming: IncomingSettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outgoing: Option<OutgoingSettings>,
}

/// `accounts.toml` 的内存形态。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AccountCatalog {
    pub format_version: u64,
    #[serde(default)]
    pub profiles: Vec<AccountProfile>,
}

impl AccountCatalog {
    pub fn empty() -> Self {
        Self {
            format_version: CATALOG_FORMAT_VERSION,
            profiles: Vec::new(),
        }
    }

    pub fn profile(&self, id: &str) -> Option<&AccountProfile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    pub fn profile_mut(&mut self, id: &str) -> Option<&mut AccountProfile> {
        self.profiles.iter_mut().find(|p| p.id == id)
    }

    /// 全量校验（保存前与加载后都必须通过；使用生产内置 OAuth2 provider 注册表）。
    pub fn validate(&self) -> Result<(), CatalogError> {
        self.validate_with_oauth_registry(&crate::oauth::OAuth2ProviderRegistry::builtin())
    }

    /// 使用指定 OAuth2 provider 注册表执行全量校验（测试可注入本地/Gmail provider）。
    pub fn validate_with_oauth_registry(
        &self,
        oauth_registry: &crate::oauth::OAuth2ProviderRegistry,
    ) -> Result<(), CatalogError> {
        if self.format_version != CATALOG_FORMAT_VERSION {
            return Err(CatalogError::FutureVersion(self.format_version));
        }
        let mut ids = std::collections::HashSet::new();
        let mut unarchived = 0usize;
        for profile in &self.profiles {
            validate_profile_with_oauth_registry(profile, oauth_registry)
                .map_err(CatalogError::Invalid)?;
            if !ids.insert(profile.id.as_str()) {
                return Err(CatalogError::Invalid(format!(
                    "重复的账户 id: {}",
                    profile.id
                )));
            }
            if profile.archived_at.is_none() {
                unarchived += 1;
            }
        }
        if unarchived > MAX_UNARCHIVED_PROFILES {
            return Err(CatalogError::Invalid(format!(
                "未归档账户超过上限 {MAX_UNARCHIVED_PROFILES}"
            )));
        }
        Ok(())
    }
}

// —— 校验 ——

/// 校验单个 profile 的字段边界（ADR-0015 §2 + v3 OAuth2 端点与凭据槽约束）。
pub fn validate_profile(profile: &AccountProfile) -> Result<(), String> {
    validate_profile_with_oauth_registry(profile, &crate::oauth::OAuth2ProviderRegistry::builtin())
}

/// 使用指定 OAuth2 provider 注册表校验单个 profile。
pub fn validate_profile_with_oauth_registry(
    profile: &AccountProfile,
    oauth_registry: &crate::oauth::OAuth2ProviderRegistry,
) -> Result<(), String> {
    validate_account_id(&profile.id)?;
    if profile.revision < 1 {
        return Err(format!("账户 {} revision 必须从 1 开始", profile.id));
    }
    validate_display_name(&profile.display_name)?;
    validate_address(&profile.address)?;
    if profile.enabled && profile.archived_at.is_some() {
        return Err(format!("账户 {} 已归档则不得处于启用状态", profile.id));
    }
    if profile.archived_at.is_some()
        && (profile.incoming_credential_revision.is_some()
            || profile.outgoing_credential_revision.is_some()
            || profile.oauth.is_some())
    {
        return Err(format!("账户 {} 已归档则不得引用有效凭据", profile.id));
    }

    let incoming_oauth = profile.incoming.auth() == Some(AuthMethod::OAuth2);
    let outgoing_oauth = profile
        .outgoing
        .as_ref()
        .and_then(OutgoingSettings::auth)
        == Some(AuthMethod::OAuth2);
    let any_plugin = matches!(profile.incoming, IncomingSettings::Plugin { .. })
        || matches!(profile.outgoing, Some(OutgoingSettings::Plugin { .. }));

    // 委托方向（ADR-0021）没有本目录凭据，也不得与 OAuth2 混用。
    if matches!(profile.incoming, IncomingSettings::Plugin { .. })
        && profile.incoming_credential_revision.is_some()
    {
        return Err(format!(
            "账户 {} incoming 委托给插件时不得保留收信凭据 revision",
            profile.id
        ));
    }
    if any_plugin && (profile.oauth.is_some() || incoming_oauth || outgoing_oauth) {
        return Err(format!(
            "账户 {} 委托给插件时不得组合 OAuth2 凭据",
            profile.id
        ));
    }
    if incoming_oauth && profile.incoming_credential_revision.is_some() {
        return Err(format!(
            "账户 {} incoming 使用 OAuth2 时不得保留密码凭据 revision",
            profile.id
        ));
    }
    if outgoing_oauth && profile.outgoing_credential_revision.is_some() {
        return Err(format!(
            "账户 {} outgoing 使用 OAuth2 时不得保留密码凭据 revision",
            profile.id
        ));
    }

    match &profile.incoming {
        IncomingSettings::Imap { .. } => {
            let (server, port, _security, username, mailbox, _idle, _poll_secs) =
                profile.incoming.imap().expect("Imap 变体已匹配");
            validate_host("incoming.server", server)?;
            validate_port(port)?;
            validate_username(username)?;
            validate_mailbox_field(mailbox)?;
        }
        IncomingSettings::Plugin { provider, .. } => {
            validate_provider_id(provider)
                .map_err(|reason| format!("账户 {} incoming.{reason}", profile.id))?;
        }
    }
    if profile.incoming.poll_secs() < 1 {
        return Err(format!("账户 {} incoming.poll_secs 必须 ≥ 1", profile.id));
    }
    match &profile.outgoing {
        Some(OutgoingSettings::Smtp { .. }) => {
            let (server, port, _security, username, sharing) = profile
                .outgoing
                .as_ref()
                .and_then(|o| o.smtp())
                .expect("Smtp 变体已匹配");
            validate_host("outgoing.server", server)?;
            validate_port(port)?;
            validate_username(username)?;
            // 复用收件密码要求收信侧是内置 IMAP（委托方向没有本目录凭据）。
            if matches!(sharing, CredentialSharing::Incoming)
                && matches!(profile.incoming, IncomingSettings::Plugin { .. })
            {
                return Err(format!(
                    "账户 {} outgoing 复用收件密码要求 incoming 为内置 IMAP",
                    profile.id
                ));
            }
            if outgoing_oauth && !matches!(sharing, CredentialSharing::Incoming) {
                return Err(format!(
                    "账户 {} outgoing 使用 OAuth2 时必须复用账户单一共享 OAuth 凭据槽（credential = \"incoming\"）",
                    profile.id
                ));
            }
            if !outgoing_oauth && incoming_oauth && matches!(sharing, CredentialSharing::Incoming) {
                return Err(format!(
                    "账户 {} outgoing 使用密码认证时不得复用 OAuth2 收信凭据槽",
                    profile.id
                ));
            }
        }
        Some(OutgoingSettings::Plugin { provider }) => {
            validate_provider_id(provider)
                .map_err(|reason| format!("账户 {} outgoing.{reason}", profile.id))?;
            if profile.outgoing_credential_revision.is_some() {
                return Err(format!(
                    "账户 {} outgoing 委托给插件时不得保留发信凭据 revision",
                    profile.id
                ));
            }
        }
        None => {}
    }

    // 单一共享 OAuth 凭据槽与批准端点锁定（P0 #3 & #4）。
    if incoming_oauth || outgoing_oauth {
        if profile.archived_at.is_none() {
            let oauth_ref = profile.oauth.as_ref().ok_or_else(|| {
                format!("账户 {} 启用了 OAuth2 但缺少 oauth 凭据引用", profile.id)
            })?;
            crate::oauth::validate_oauth_account_binding(
                oauth_registry,
                oauth_ref,
                &profile.incoming,
                profile.outgoing.as_ref(),
            )
            .map_err(|reason| format!("账户 {} {reason}", profile.id))?;
        }
    } else if profile.oauth.is_some() {
        return Err(format!(
            "账户 {} 未启用 OAuth2 时不得保留 oauth 凭据引用",
            profile.id
        ));
    }

    Ok(())
}

/// 受托插件 id 语法（与 external 包 id 同一语法；只校验形状，不要求已安装——
/// 委托是惰性绑定，未就绪时调用期报 -32018）。
pub fn validate_provider_id(value: &str) -> Result<(), String> {
    let bytes = value.as_bytes();
    if value.is_empty()
        || value.len() > 128
        || !bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        || !bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        || value.contains("..")
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err("provider 插件 id 无效".into());
    }
    Ok(())
}

/// `acct_` + 26 位小写 base32（RFC 4648 字母表的小写形式）。
pub fn validate_account_id(id: &str) -> Result<(), String> {
    let rest = id
        .strip_prefix("acct_")
        .ok_or_else(|| format!("账户 id 必须以 acct_ 开头: {id}"))?;
    if rest.len() != 26 || !rest.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) {
        return Err(format!("账户 id 必须是 acct_ 加 26 位小写 base32: {id}"));
    }
    if rest.bytes().any(|b| !BASE32_LOWER.contains(&b)) {
        return Err(format!("账户 id 含 base32 字母表之外的字符: {id}"));
    }
    Ok(())
}

pub fn validate_display_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("display_name 不能为空".into());
    }
    if name.len() > MAX_DISPLAY_NAME_BYTES {
        return Err(format!(
            "display_name 过长（上限 {MAX_DISPLAY_NAME_BYTES} 字节）"
        ));
    }
    if name.chars().any(char::is_control) {
        return Err("display_name 不能包含控制字符".into());
    }
    Ok(())
}

pub fn validate_address(address: &str) -> Result<(), String> {
    if address.len() > MAX_ADDRESS_BYTES {
        return Err(format!("address 过长（上限 {MAX_ADDRESS_BYTES} 字节）"));
    }
    crate::transport::validate_mailbox("address", address)
}

fn validate_host(label: &str, host: &str) -> Result<(), String> {
    if host.is_empty() {
        return Err(format!("{label} 不能为空"));
    }
    if host.len() > MAX_HOST_BYTES {
        return Err(format!("{label} 过长（上限 {MAX_HOST_BYTES} 字节）"));
    }
    if host.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!("{label} 不能包含空白或控制字符"));
    }
    Ok(())
}

fn validate_port(port: u16) -> Result<(), String> {
    if port == 0 {
        return Err("port 必须在 1..=65535".into());
    }
    Ok(())
}

fn validate_username(username: &str) -> Result<(), String> {
    if username.is_empty() {
        return Err("username 不能为空".into());
    }
    if username.len() > MAX_USERNAME_BYTES {
        return Err(format!("username 过长（上限 {MAX_USERNAME_BYTES} 字节）"));
    }
    if username.chars().any(char::is_control) {
        return Err("username 不能包含控制字符".into());
    }
    Ok(())
}

fn validate_mailbox_field(mailbox: &str) -> Result<(), String> {
    if mailbox.is_empty() {
        return Err("mailbox 不能为空".into());
    }
    if mailbox.len() > MAX_MAILBOX_BYTES {
        return Err(format!("mailbox 过长（上限 {MAX_MAILBOX_BYTES} 字节）"));
    }
    if mailbox.chars().any(char::is_control) {
        return Err("mailbox 不能包含控制字符".into());
    }
    Ok(())
}

/// 生成新的账户 id（130 位随机熵）。
pub fn generate_account_id() -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut random = [0u8; 26];
    getrandom::fill(&mut random).expect("系统随机源不可用");
    let mut id = String::with_capacity(31);
    id.push_str("acct_");
    for byte in random {
        id.push(ALPHABET[(byte & 31) as usize] as char);
    }
    debug_assert!(validate_account_id(&id).is_ok());
    id
}

// —— 凭据键 ——

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CredentialRole {
    Incoming,
    Outgoing,
    OAuthRefresh,
}

impl CredentialRole {
    pub fn as_str(self) -> &'static str {
        match self {
            CredentialRole::Incoming => "incoming",
            CredentialRole::Outgoing => "outgoing",
            CredentialRole::OAuthRefresh => "oauth_refresh",
        }
    }

    /// 该凭据角色允许的最大秘密字节数（密码类 4096；OAuth2 refresh token 独立 16384）。
    pub const fn max_secret_bytes(self) -> usize {
        match self {
            CredentialRole::Incoming | CredentialRole::Outgoing => MAX_SECRET_BYTES,
            CredentialRole::OAuthRefresh => MAX_OAUTH_SECRET_BYTES,
        }
    }
}

/// 平台凭据库中的 item 定位：service 固定，account 为 `<id>/<role>/<revision>`。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CredentialKey {
    pub account_id: String,
    pub role: CredentialRole,
    pub revision: u32,
}

impl CredentialKey {
    pub fn new(account_id: impl Into<String>, role: CredentialRole, revision: u32) -> Self {
        Self {
            account_id: account_id.into(),
            role,
            revision,
        }
    }

    /// Keychain generic password item 的 account 属性。
    pub fn attr_account(&self) -> String {
        format!(
            "{}/{}/{}",
            self.account_id,
            self.role.as_str(),
            self.revision
        )
    }

    /// 从枚举出的 item account 属性还原键；不属于本产品命名约定时返回 None。
    pub fn parse(attr: &str) -> Option<Self> {
        let (account_id, rest) = attr.split_once('/')?;
        let (role, revision) = rest.rsplit_once('/')?;
        let role = match role {
            "incoming" => CredentialRole::Incoming,
            "outgoing" => CredentialRole::Outgoing,
            "oauth_refresh" => CredentialRole::OAuthRefresh,
            _ => return None,
        };
        let revision = revision.parse().ok()?;
        if validate_account_id(account_id).is_err() {
            return None;
        }
        Some(Self {
            account_id: account_id.to_string(),
            role,
            revision,
        })
    }
}

// —— 文件 IO ——

/// 受管账户目录的加载来源：明确区分「磁盘上已存在且通过校验的 `accounts.toml`」与
/// 「因文件缺失而在内存中合成的空目录」，防止目录缺失时触发破坏性 Keychain 孤儿清理。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogLoadOrigin {
    /// 从磁盘上已存在且通过形状/版本/内容校验的 `accounts.toml` 加载。
    Existing,
    /// 磁盘上不存在 `accounts.toml`，内存中合成为空目录。
    Missing,
}

/// 附带来源元信息的目录加载结果。
#[derive(Clone, Debug, PartialEq)]
pub struct LoadedCatalog {
    pub catalog: AccountCatalog,
    pub origin: CatalogLoadOrigin,
}

impl LoadedCatalog {
    pub fn missing_empty() -> Self {
        Self {
            catalog: AccountCatalog::empty(),
            origin: CatalogLoadOrigin::Missing,
        }
    }

    pub fn existing(catalog: AccountCatalog) -> Self {
        Self {
            catalog,
            origin: CatalogLoadOrigin::Existing,
        }
    }
}

/// `accounts.toml` 旁的跨进程排他建议锁（`.accounts.toml.lock`），
/// 串行化不同进程之间的目录发布与凭据孤儿收敛。
///
/// 锁文件刻意常驻不删（与 `DatabaseLock` 相同）：删除 inode 会让两个进程分别锁住不同 inode。
pub struct CatalogLock {
    file: std::fs::File,
    path: PathBuf,
}

impl CatalogLock {
    pub fn lock_path_for(catalog_path: &Path) -> Result<PathBuf, CatalogError> {
        let parent = catalog_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or_else(|| {
                CatalogError::Invalid(format!("账户目录路径缺少父目录: {catalog_path:?}"))
            })?;
        let file_name = catalog_path
            .file_name()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                CatalogError::Invalid(format!("账户目录路径缺少文件名: {catalog_path:?}"))
            })?;
        let mut lock_name = std::ffi::OsString::from(".");
        lock_name.push(file_name);
        lock_name.push(".lock");
        Ok(parent.join(lock_name))
    }

    pub fn try_acquire(catalog_path: &Path) -> Result<Self, CatalogError> {
        let lock_path = Self::lock_path_for(catalog_path)?;
        let parent = lock_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or_else(|| {
                CatalogError::Invalid(format!("账户目录锁缺少父目录: {lock_path:?}"))
            })?;
        check_lock_parent_dir(parent)?;
        let file = open_catalog_lock_file(&lock_path)?;
        validate_catalog_lock_file(&file, &lock_path)?;
        match file.try_lock() {
            Ok(()) => Ok(Self {
                file,
                path: lock_path,
            }),
            Err(std::fs::TryLockError::WouldBlock) => Err(CatalogError::Locked { path: lock_path }),
            Err(std::fs::TryLockError::Error(source)) => Err(CatalogError::Io {
                path: lock_path,
                source,
            }),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for CatalogLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn open_catalog_lock_file(path: &Path) -> Result<std::fs::File, CatalogError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        options
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path).map_err(|source| {
        #[cfg(unix)]
        if source.raw_os_error() == Some(libc::ELOOP) {
            return CatalogError::UnsafeShape {
                path: path.to_path_buf(),
                reason: "账户目录锁文件不能是符号链接".into(),
            };
        }
        CatalogError::Io {
            path: path.to_path_buf(),
            source,
        }
    })
}

fn validate_catalog_lock_file(file: &std::fs::File, path: &Path) -> Result<(), CatalogError> {
    let metadata = file.metadata().map_err(|source| CatalogError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !metadata.is_file() {
        return Err(CatalogError::UnsafeShape {
            path: path.to_path_buf(),
            reason: "账户目录锁必须是普通文件".into(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.permissions().mode() & 0o077 != 0
        {
            return Err(CatalogError::UnsafeShape {
                path: path.to_path_buf(),
                reason: "账户目录锁必须由当前用户拥有且权限不宽于 0600".into(),
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(CatalogError::UnsafeShape {
                path: path.to_path_buf(),
                reason: "账户目录锁不能是重解析点/符号链接".into(),
            });
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct CatalogVersionHeader {
    format_version: u64,
}

/// 加载受管账户目录并保留来源元信息（`Existing` vs `Missing`）。
pub fn load_catalog_with_origin(path: &Path) -> Result<LoadedCatalog, CatalogError> {
    load_catalog_with_origin_and_oauth_registry(
        path,
        &crate::oauth::OAuth2ProviderRegistry::builtin(),
    )
}

/// 使用指定 OAuth2 provider 注册表加载受管账户目录并保留来源元信息。
pub fn load_catalog_with_origin_and_oauth_registry(
    path: &Path,
    oauth_registry: &crate::oauth::OAuth2ProviderRegistry,
) -> Result<LoadedCatalog, CatalogError> {
    match load_catalog_with_oauth_registry(path, oauth_registry)? {
        Some(catalog) => Ok(LoadedCatalog::existing(catalog)),
        None => Ok(LoadedCatalog::missing_empty()),
    }
}

/// 加载受管账户目录。文件不存在返回 `Ok(None)`（空安装不制造状态）。
pub fn load_catalog(path: &Path) -> Result<Option<AccountCatalog>, CatalogError> {
    load_catalog_with_oauth_registry(path, &crate::oauth::OAuth2ProviderRegistry::builtin())
}

/// 使用指定 OAuth2 provider 注册表加载受管账户目录（测试可注入自定义/Gmail provider）。
pub fn load_catalog_with_oauth_registry(
    path: &Path,
    oauth_registry: &crate::oauth::OAuth2ProviderRegistry,
) -> Result<Option<AccountCatalog>, CatalogError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(CatalogError::Io {
                path: path.to_path_buf(),
                source,
            })
        }
    };
    check_file_shape(path, &metadata)?;
    let bytes = std::fs::read(path).map_err(|source| CatalogError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if bytes.len() as u64 > MAX_CATALOG_BYTES {
        return Err(CatalogError::Invalid(format!(
            "accounts.toml 超过 {MAX_CATALOG_BYTES} 字节上限"
        )));
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        CatalogError::Invalid("accounts.toml 不是有效的 UTF-8".into())
    })?;

    // 先辨版本，再解析与校验该版本允许的字段和组合；未知版本在碰 Keychain/网络前 fail-closed。
    let header: CatalogVersionHeader = toml::from_str(&text)
        .map_err(|error| CatalogError::Parse(error.to_string()))?;
    if !matches!(
        header.format_version,
        MIN_SUPPORTED_FORMAT_VERSION..=CATALOG_FORMAT_VERSION
    ) {
        return Err(CatalogError::FutureVersion(header.format_version));
    }

    let mut catalog: AccountCatalog = toml::from_str(&text)
        .map_err(|error| CatalogError::Parse(error.to_string()))?;
    match catalog.format_version {
        1 => {
            for profile in &catalog.profiles {
                if matches!(profile.incoming, IncomingSettings::Plugin { .. })
                    || matches!(profile.outgoing, Some(OutgoingSettings::Plugin { .. }))
                {
                    return Err(CatalogError::Invalid(format!(
                        "账户 {} 在 format_version 1 下不得使用 plugin 委托变体",
                        profile.id
                    )));
                }
                if profile.oauth.is_some()
                    || profile.incoming.auth() == Some(AuthMethod::OAuth2)
                    || profile
                        .outgoing
                        .as_ref()
                        .and_then(OutgoingSettings::auth)
                        == Some(AuthMethod::OAuth2)
                {
                    return Err(CatalogError::Invalid(format!(
                        "账户 {} 在 format_version 1 下不得使用 OAuth2 字段",
                        profile.id
                    )));
                }
            }
        }
        2 => {
            // v2 合法支持 plugin 委托变体，但尚不支持 OAuth2 字段。
            for profile in &catalog.profiles {
                if profile.oauth.is_some()
                    || profile.incoming.auth() == Some(AuthMethod::OAuth2)
                    || profile
                        .outgoing
                        .as_ref()
                        .and_then(OutgoingSettings::auth)
                        == Some(AuthMethod::OAuth2)
                {
                    return Err(CatalogError::Invalid(format!(
                        "账户 {} 在 format_version 2 下不得使用 OAuth2 字段",
                        profile.id
                    )));
                }
            }
        }
        3 => {}
        other => return Err(CatalogError::FutureVersion(other)),
    }
    // validate() 只接受当前内存版本；兼容格式完成专属门禁后归一化为 v3。
    catalog.format_version = CATALOG_FORMAT_VERSION;
    catalog.validate_with_oauth_registry(oauth_registry)?;
    Ok(Some(catalog))
}

/// 原子发布账户目录：校验 → 取得目录排他锁 → 同目录临时文件（0600）→ fsync → rename → 父目录 fsync。
pub fn save_catalog(path: &Path, catalog: &AccountCatalog) -> Result<(), CatalogError> {
    save_catalog_with_oauth_registry(path, catalog, &crate::oauth::OAuth2ProviderRegistry::builtin())
}

/// 使用指定 OAuth2 provider 注册表原子发布账户目录（独立调用入口，自行持有短暂 `CatalogLock`）。
pub fn save_catalog_with_oauth_registry(
    path: &Path,
    catalog: &AccountCatalog,
    oauth_registry: &crate::oauth::OAuth2ProviderRegistry,
) -> Result<(), CatalogError> {
    catalog.validate_with_oauth_registry(oauth_registry)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| CatalogError::Invalid(format!("账户目录路径缺少父目录: {path:?}")))?;
    check_private_dir(parent)?;
    let _lock = CatalogLock::try_acquire(path)?;
    save_catalog_with_lock_held(path, catalog, oauth_registry)
}

/// 在调用方已经持有该路径 [`CatalogLock`]（例如 `AccountManager` 进程级常驻锁）时执行原子发布。
pub(crate) fn save_catalog_with_lock_held(
    path: &Path,
    catalog: &AccountCatalog,
    oauth_registry: &crate::oauth::OAuth2ProviderRegistry,
) -> Result<(), CatalogError> {
    catalog.validate_with_oauth_registry(oauth_registry)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| CatalogError::Invalid(format!("账户目录路径缺少父目录: {path:?}")))?;
    check_private_dir(parent)?;

    let body = toml::to_string_pretty(catalog)
        .map_err(|error| CatalogError::Invalid(format!("账户目录序列化失败: {error}")))?;

    // 复用同一随机源生成唯一临时名；仅在 rename 前失败时清理残留临时文件。
    let temp = parent.join(format!(".accounts.toml.tmp-{}", generate_account_id()));
    if let Err(error) = publish_atomically(&temp, path, body.as_bytes()) {
        if error.is_definitely_pre_rename() {
            let _ = std::fs::remove_file(&temp);
        }
        return Err(error);
    }
    Ok(())
}

fn publish_atomically(temp: &Path, target: &Path, body: &[u8]) -> Result<(), CatalogError> {
    use std::io::Write as _;

    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(temp)
            .map_err(|source| CatalogError::Io {
                path: temp.to_path_buf(),
                source,
            })?
    };
    #[cfg(not(unix))]
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp)
        .map_err(|source| CatalogError::Io {
            path: temp.to_path_buf(),
            source,
        })?;

    file.write_all(body).map_err(|source| CatalogError::Io {
        path: temp.to_path_buf(),
        source,
    })?;
    file.sync_all().map_err(|source| CatalogError::Io {
        path: temp.to_path_buf(),
        source,
    })?;
    drop(file);

    std::fs::rename(temp, target).map_err(|source| CatalogError::Io {
        path: target.to_path_buf(),
        source,
    })?;
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    sync_dir(parent).map_err(|source| CatalogError::PostRenameSyncFailed {
        path: parent.to_path_buf(),
        source,
    })
}

#[cfg(test)]
static INJECT_SYNC_DIR_ERROR_DIRS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, usize>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
pub(crate) fn inject_post_rename_sync_dir_error_for(dir: &Path) {
    inject_post_rename_sync_dir_error_after_skips_for(dir, 0);
}

#[cfg(test)]
pub(crate) fn inject_post_rename_sync_dir_error_after_skips_for(dir: &Path, skips: usize) {
    INJECT_SYNC_DIR_ERROR_DIRS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
        .lock()
        .unwrap()
        .insert(dir.to_path_buf(), skips);
}

#[cfg(test)]
pub(crate) fn clear_injected_sync_dir_error_for(dir: &Path) {
    if let Some(map) = INJECT_SYNC_DIR_ERROR_DIRS.get() {
        map.lock().unwrap().remove(dir);
    }
}

fn sync_dir(dir: &Path) -> Result<(), std::io::Error> {
    #[cfg(test)]
    if let Some(map) = INJECT_SYNC_DIR_ERROR_DIRS.get() {
        let mut guard = map.lock().unwrap();
        if let Some(remaining_skips) = guard.get_mut(dir) {
            if *remaining_skips == 0 {
                return Err(std::io::Error::other(
                    "injected post-rename sync_dir failure",
                ));
            }
            *remaining_skips -= 1;
        }
    }
    #[cfg(unix)]
    {
        let file = std::fs::File::open(dir)?;
        file.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}


/// 文件形状检查：普通文件、非符号链接、单硬链接、当前用户、0600。
fn check_file_shape(path: &Path, metadata: &std::fs::Metadata) -> Result<(), CatalogError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(CatalogError::UnsafeShape {
                path: path.to_path_buf(),
                reason: "必须是普通文件且不能是符号链接".into(),
            });
        }
        if metadata.nlink() != 1 {
            return Err(CatalogError::UnsafeShape {
                path: path.to_path_buf(),
                reason: format!("必须只有单个硬链接（当前 {}）", metadata.nlink()),
            });
        }
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(CatalogError::UnsafeShape {
                path: path.to_path_buf(),
                reason: "owner 必须是当前用户".into(),
            });
        }
        let mode = metadata.permissions().mode();
        if mode & 0o177 != 0 {
            return Err(CatalogError::UnsafeShape {
                path: path.to_path_buf(),
                reason: format!("权限必须是 0600（当前 {:o}）", mode & 0o777),
            });
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, metadata);
    }
    Ok(())
}

/// 目录锁父目录校验（与 `DatabaseLock::validate_unix_owned_directory` 同口径）：
/// 非符号链接目录、当前用户拥有且不可被组或其他用户写入（`0o022`）。
fn check_lock_parent_dir(dir: &Path) -> Result<(), CatalogError> {
    let metadata = std::fs::symlink_metadata(dir).map_err(|source| CatalogError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(CatalogError::UnsafeShape {
            path: dir.to_path_buf(),
            reason: "父目录必须是非符号链接目录".into(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.permissions().mode() & 0o022 != 0
        {
            return Err(CatalogError::UnsafeShape {
                path: dir.to_path_buf(),
                reason: "父目录必须由当前用户拥有且不可被其他用户写入".into(),
            });
        }
    }
    Ok(())
}

fn check_private_dir(dir: &Path) -> Result<(), CatalogError> {
    let metadata =
        std::fs::symlink_metadata(dir).map_err(|source| CatalogError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(CatalogError::UnsafeShape {
            path: dir.to_path_buf(),
            reason: "父目录必须是非符号链接目录".into(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.permissions().mode() & 0o077 != 0
        {
            return Err(CatalogError::UnsafeShape {
                path: dir.to_path_buf(),
                reason: "父目录必须由当前用户独占（0700）".into(),
            });
        }
    }
    Ok(())
}

// —— 错误 ——

#[derive(Debug)]
pub enum CatalogError {
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// `rename` 已将新目录替换到位，但后续父目录 `fsync` 失败。
    /// 磁盘 `accounts.toml` 可能已经引用新凭据，调用方绝不可回滚删除已 stage 的凭据。
    PostRenameSyncFailed {
        path: PathBuf,
        source: std::io::Error,
    },
    /// `accounts.toml` 旁的排他锁已被另一进程持有。
    Locked {
        path: PathBuf,
    },
    Parse(String),
    /// 未知未来版本：必须在任何凭据或网络副作用前拒绝。
    FutureVersion(u64),
    Invalid(String),
    UnsafeShape {
        path: PathBuf,
        reason: String,
    },
}

impl CatalogError {
    /// 仅当可以确定 `rename` 尚未替换目标文件时返回 `true`（此时可安全回滚删除 staged 凭据）。
    pub fn is_definitely_pre_rename(&self) -> bool {
        !matches!(self, CatalogError::PostRenameSyncFailed { .. })
    }
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CatalogError::Io { path, source } => {
                write!(f, "访问账户目录 {path:?} 失败: {source}")
            }
            CatalogError::PostRenameSyncFailed { path, source } => {
                write!(f, "账户目录已替换但同步父目录 {path:?} 失败: {source}")
            }
            CatalogError::Locked { path } => {
                write!(f, "账户目录锁已被另一进程持有: {path:?}")
            }
            CatalogError::Parse(detail) => write!(f, "账户目录解析失败: {detail}"),
            CatalogError::FutureVersion(version) => write!(
                f,
                "账户目录 format_version {version} 高于本程序支持的 {CATALOG_FORMAT_VERSION}，拒绝处理"
            ),
            CatalogError::Invalid(detail) => write!(f, "账户目录内容无效: {detail}"),
            CatalogError::UnsafeShape { path, reason } => {
                write!(f, "账户目录 {path:?} 形状不安全: {reason}")
            }
        }
    }
}

impl std::error::Error for CatalogError {}

const BASE32_LOWER: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::io::Write as _;

    #[test]
    fn valid_v1_catalog_is_upgraded_in_memory_before_validation() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(
                dir.path(),
                std::fs::Permissions::from_mode(0o700),
            )
            .unwrap();
        }
        let path = dir.path().join("accounts.toml");
        let profile = AccountProfile {
            id: "acct_abcdefghijklmnopqrstuvwxyz0".chars().take(31).collect(),
            revision: 1,
            display_name: "Legacy account".into(),
            address: "me@example.test".into(),
            enabled: true,
            archived_at: None,
            incoming_credential_revision: Some(1),
            outgoing_credential_revision: None,
            oauth: None,
            incoming: IncomingSettings::Imap {
                server: "imap.example.test".into(),
                port: 993,
                security: SecurityMode::Implicit,
                username: "me@example.test".into(),
                mailbox: "INBOX".into(),
                idle: true,
                poll_secs: 60,
                auth: AuthMethod::Password,
            },
            outgoing: None,
        };
        let mut catalog = AccountCatalog::empty();
        catalog.profiles.push(profile);
        save_catalog(&path, &catalog).unwrap();

        let v3 = std::fs::read_to_string(&path).unwrap();
        let v1 = v3.replacen("format_version = 3", "format_version = 1", 1);
        assert_ne!(v1, v3);
        std::fs::write(&path, v1).unwrap();

        let loaded = load_catalog(&path).unwrap().unwrap();
        assert_eq!(loaded.format_version, CATALOG_FORMAT_VERSION);
        assert_eq!(loaded.profiles.len(), 1);
        assert!(matches!(
            loaded.profiles[0].incoming,
            IncomingSettings::Imap { .. }
        ));
    }

    /// M4-05（ADR-0021）：委托 profile 的 TOML 往返 + v1 目录禁 plugin 变体。
    #[test]
    fn plugin_variants_round_trip_and_v1_rejects_them() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(
                dir.path(),
                std::fs::Permissions::from_mode(0o700),
            )
            .unwrap();
        }
        #[cfg(not(unix))]
        let _ = &dir;
        let path = dir.path().join("accounts.toml");
        let profile = AccountProfile {
            id: "acct_abcdefghijklmnopqrstuvwxyz0".chars().take(31).collect(),
            revision: 1,
            display_name: "委托邮箱".into(),
            address: "me@example.test".into(),
            enabled: true,
            archived_at: None,
            incoming_credential_revision: None,
            outgoing_credential_revision: None,
            oauth: None,
            incoming: IncomingSettings::Plugin {
                provider: "org.example.transport".into(),
                poll_secs: 30,
            },
            outgoing: Some(OutgoingSettings::Plugin {
                provider: "org.example.transport".into(),
            }),
        };
        // id 必须满足 acct_ + 26 位小写 base32；上面 take(31) 恰好构造合法形状。
        assert!(validate_account_id(&profile.id).is_ok(), "{}", profile.id);
        let mut catalog = AccountCatalog::empty();
        catalog.profiles.push(profile);
        catalog.validate().unwrap();
        save_catalog(&path, &catalog).unwrap();

        let reloaded = load_catalog(&path).unwrap().unwrap();
        assert_eq!(reloaded.format_version, CATALOG_FORMAT_VERSION);
        let loaded_profile = &reloaded.profiles[0];
        assert_eq!(
            loaded_profile.incoming.provider(),
            Some("org.example.transport")
        );
        assert_eq!(
            loaded_profile.outgoing.as_ref().unwrap().provider(),
            Some("org.example.transport")
        );

        // v1 文件带 plugin 变体（手编防御）：拒绝且不清理。
        std::fs::write(
            &path,
            r#"
format_version = 1
[[profiles]]
id = "acct_abcdefghijklmnopqrstuvwxyz0"
revision = 1
display_name = "x"
address = "me@example.test"
enabled = true

[profiles.incoming]
kind = "plugin"
provider = "org.example.transport"
"#,
        )
        .unwrap();
        let error = load_catalog(&path).unwrap_err();
        assert!(matches!(error, CatalogError::Invalid(_)), "{error:?}");

        // 未来版本照旧 fail-closed。
        std::fs::write(&path, "format_version = 999\n").unwrap();
        let error = load_catalog(&path).unwrap_err();
        assert!(matches!(error, CatalogError::FutureVersion(999)));
    }


    fn imap(server: &str) -> IncomingSettings {
        IncomingSettings::Imap {
            server: server.into(),
            port: 993,
            security: SecurityMode::Implicit,
            username: "user@example.test".into(),
            mailbox: "INBOX".into(),
            idle: true,
            poll_secs: 60,
            auth: AuthMethod::Password,
        }
    }

    fn smtp() -> OutgoingSettings {
        OutgoingSettings::Smtp {
            server: "smtp.example.test".into(),
            port: 587,
            security: SecurityMode::StartTls,
            username: "user@example.test".into(),
            credential: CredentialSharing::Incoming,
            auth: AuthMethod::Password,
        }
    }

    fn sample(id: &str) -> AccountProfile {
        AccountProfile {
            id: id.into(),
            revision: 1,
            display_name: "Main".into(),
            address: "user@example.test".into(),
            enabled: true,
            archived_at: None,
            incoming_credential_revision: Some(1),
            outgoing_credential_revision: None,
            oauth: None,
            incoming: imap("imap.example.test"),
            outgoing: Some(smtp()),
        }
    }

    #[test]
    fn generated_ids_match_the_frozen_shape() {
        for _ in 0..32 {
            let id = generate_account_id();
            assert_eq!(id.len(), 31);
            assert!(validate_account_id(&id).is_ok());
        }
        assert!(validate_account_id("acct_").is_err());
        assert!(validate_account_id("main").is_err());
        assert!(validate_account_id("acct_ABCDEFGHIJKLMNOPQRSTUVWXYZ234567").is_err());
    }

    #[test]
    fn profile_validation_enforces_field_caps_and_archive_rules() {
        let mut profile = sample(&generate_account_id());
        assert!(validate_profile(&profile).is_ok());

        profile.display_name = "x".repeat(MAX_DISPLAY_NAME_BYTES + 1);
        assert!(validate_profile(&profile).is_err());
        profile.display_name = "bad\nname".into();
        assert!(validate_profile(&profile).is_err());
        profile.display_name = "Main".into();

        profile.address = "not-an-address".into();
        assert!(validate_profile(&profile).is_err());
        profile.address = "user@example.test".into();

        profile.revision = 0;
        assert!(validate_profile(&profile).is_err());
        profile.revision = 1;

        profile.archived_at = Some(123);
        assert!(validate_profile(&profile).is_err(), "归档不得引用凭据");
        profile.incoming_credential_revision = None;
        profile.outgoing_credential_revision = Some(2);
        assert!(validate_profile(&profile).is_err());
        profile.outgoing_credential_revision = None;
        profile.enabled = true;
        assert!(validate_profile(&profile).is_err(), "归档不得启用");
        profile.enabled = false;
        assert!(validate_profile(&profile).is_ok());

        let mut bad = sample(&generate_account_id());
        bad.incoming = IncomingSettings::Imap {
            server: "imap.example.test".into(),
            port: 0,
            security: SecurityMode::Implicit,
            username: "u".into(),
            mailbox: "INBOX".into(),
            idle: true,
            poll_secs: 60,
            auth: AuthMethod::Password,
        };
        assert!(validate_profile(&bad).is_err());
    }

    #[test]
    fn catalog_roundtrips_through_toml_and_rejects_future_versions() {
        let dir = tempfile::tempdir().unwrap();
        // 发布要求父目录当前用户独占（0700）；测试里显式准备一个私有目录。
        let config_dir = dir.path().join("config");
        std::fs::create_dir(&config_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let path = config_dir.join("accounts.toml");
        assert!(load_catalog(&path).unwrap().is_none(), "空安装无文件");

        let mut catalog = AccountCatalog::empty();
        catalog.profiles.push(sample(&generate_account_id()));
        save_catalog(&path, &catalog).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let loaded = load_catalog(&path).unwrap().unwrap();
        assert_eq!(loaded, catalog);

        let future = r#"
            format_version = 999
            [[profiles]]
            id = "acct_abcdefghijklmnopqrstuvwxyz23"
            revision = 1
            display_name = "x"
            address = "a@b.test"
            enabled = false
            [profiles.incoming]
            kind = "imap"
            server = "imap.example.test"
            port = 993
            security = "implicit"
            username = "u@b.test"
            mailbox = "INBOX"
            idle = true
            poll_secs = 60
        "#;
        let parsed: AccountCatalog = toml::from_str(future).unwrap();
        assert!(matches!(
            parsed.validate(),
            Err(CatalogError::FutureVersion(999))
        ));
        let future_path = config_dir.join("future.toml");
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&future_path)
                .unwrap()
                .write_all(future.as_bytes())
                .unwrap();
        }
        #[cfg(not(unix))]
        std::fs::write(&future_path, future).unwrap();
        assert!(matches!(
            load_catalog(&future_path),
            Err(CatalogError::FutureVersion(999))
        ));

        std::fs::write(&path, "format_version = 1\n[[profiles]]\nbroken").unwrap();
        assert!(matches!(load_catalog(&path), Err(CatalogError::Parse(_))));
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_file_shapes_fail_closed() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config");
        std::fs::create_dir(&config_dir).unwrap();
        std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = config_dir.join("accounts.toml");

        let mut catalog = AccountCatalog::empty();
        catalog.profiles.push(sample(&generate_account_id()));
        save_catalog(&path, &catalog).unwrap();

        // 宽权限
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            load_catalog(&path),
            Err(CatalogError::UnsafeShape { .. })
        ));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        // 第二硬链接
        let link = dir.path().join("hardlink.toml");
        std::fs::hard_link(&path, &link).unwrap();
        assert!(matches!(
            load_catalog(&path),
            Err(CatalogError::UnsafeShape { .. })
        ));
        std::fs::remove_file(&link).unwrap();

        // 符号链接
        let target = dir.path().join("real.toml");
        std::fs::write(&target, "format_version = 1\n").unwrap();
        let alias = dir.path().join("alias.toml");
        symlink(&target, &alias).unwrap();
        assert!(matches!(
            load_catalog(&alias),
            Err(CatalogError::UnsafeShape { .. })
        ));

        // 宽权限父目录拒绝写入
        let loose = tempfile::tempdir().unwrap();
        let loose_dir = loose.path().join("config");
        std::fs::create_dir(&loose_dir).unwrap();
        std::fs::set_permissions(&loose_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(save_catalog(&loose_dir.join("accounts.toml"), &catalog).is_err());
    }

    #[test]
    fn duplicate_ids_and_cap_are_rejected() {
        let mut catalog = AccountCatalog::empty();
        let id = generate_account_id();
        catalog.profiles.push(sample(&id));
        catalog.profiles.push(sample(&id));
        assert!(catalog.validate().is_err());

        let mut many = AccountCatalog::empty();
        for _ in 0..=MAX_UNARCHIVED_PROFILES {
            many.profiles.push(sample(&generate_account_id()));
        }
        assert!(many.validate().is_err());
        many.profiles.pop();
        assert!(many.validate().is_ok());
    }

    #[test]
    fn credential_keys_roundtrip_through_the_attr_shape() {
        let id = generate_account_id();
        let key = CredentialKey::new(id.clone(), CredentialRole::Outgoing, 7);
        let attr = key.attr_account();
        assert_eq!(CredentialKey::parse(&attr).unwrap(), key);
        assert_eq!(CredentialKey::parse(&attr).unwrap().attr_account(), attr);

        // Non-canonical numeric encodings parse to a CredentialKey, so callers MUST enforce
        // exact canonical round-trip (`parsed.attr_account() == attr`) before deletion.
        let leading_zero = format!("{id}/incoming/01");
        let parsed_lz = CredentialKey::parse(&leading_zero).unwrap();
        assert_ne!(parsed_lz.attr_account(), leading_zero);
        let plus_sign = format!("{id}/incoming/+1");
        let parsed_plus = CredentialKey::parse(&plus_sign).unwrap();
        assert_ne!(parsed_plus.attr_account(), plus_sign);

        assert!(CredentialKey::parse("other-service-item").is_none());
        assert!(CredentialKey::parse("acct_short/incoming/1").is_none());
        assert!(CredentialKey::parse(&format!("{id}/bogus/1")).is_none());
    }

    #[test]
    fn load_catalog_with_origin_distinguishes_missing_from_existing_and_lock_is_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config");
        std::fs::create_dir(&config_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let path = config_dir.join("accounts.toml");

        let missing = load_catalog_with_origin(&path).unwrap();
        assert_eq!(missing.origin, CatalogLoadOrigin::Missing);
        assert!(missing.catalog.profiles.is_empty());

        let mut catalog = AccountCatalog::empty();
        catalog.profiles.push(sample(&generate_account_id()));
        save_catalog(&path, &catalog).unwrap();

        let existing = load_catalog_with_origin(&path).unwrap();
        assert_eq!(existing.origin, CatalogLoadOrigin::Existing);
        assert_eq!(existing.catalog, catalog);

        // Exclusive advisory lock beside accounts.toml blocks concurrent lock acquisition and save_catalog.
        let lock = CatalogLock::try_acquire(&path).unwrap();
        assert!(matches!(
            CatalogLock::try_acquire(&path),
            Err(CatalogError::Locked { .. })
        ));
        assert!(matches!(
            save_catalog(&path, &catalog),
            Err(CatalogError::Locked { .. })
        ));
        drop(lock);
        assert!(save_catalog(&path, &catalog).is_ok());

        // Post-rename sync_dir failure is distinguished from pre-rename failure.
        inject_post_rename_sync_dir_error_for(&config_dir);
        let err = save_catalog(&path, &catalog).unwrap_err();
        clear_injected_sync_dir_error_for(&config_dir);
        assert!(matches!(err, CatalogError::PostRenameSyncFailed { .. }));
        assert!(!err.is_definitely_pre_rename());
    }
}
