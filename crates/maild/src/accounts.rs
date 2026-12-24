//! accounts：多账户装配（R4.5）+ 动态 AccountManager（M3.7 / ADR-0015）。
//!
//! 模式（对齐 rust-port-design.md §6 的多账户行）：
//! `let acct = ctx.scoped(r).isolate_at::<Receive>(r).isolate_at::<ReceiveConfig>(r);`
//! 每账户一个 realm：`Receive` / `ReceiveConfig` 独立绑定 + 事件 scope（账户事件只见本账户 + ROOT）。
//!
//! M3.7 演进：`Accounts` 从不可变 `Vec` 变为由 [`AccountManager`] 串行维护的快照服务；
//! 受管 profile 存独立版本化 `accounts.toml`（仅非秘密），秘密只进平台凭据库；
//! legacy `[[accounts]]` 只读兼容、editable=false；移除账户是软归档，本地邮件保留。

use std::any::TypeId;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use cordis::{Context, FiberHandle, Plugin, PluginError, RealmId, Service};
use maild_client::{TransportProbeRequest, TransportProbeResponse, TransportSendRequest};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use zeroize::Zeroizing;

use crate::account_catalog::{
    self, AccountCatalog, AccountProfile, AuthMethod, CatalogError, CatalogLoadOrigin, CatalogLock,
    CredentialKey, CredentialRole, CredentialSharing, IncomingSettings, LoadedCatalog,
    OAuthAccountRef, OutgoingSettings,
};
use crate::api::{ApiConfig, ApiPlugin};
use crate::credential::{
    CredentialError, CredentialErrorKind, CredentialOpPriority, CredentialPresence,
    CredentialStore, CredentialWorker, SecretBuffer,
};
use crate::daemon::{GuiSessionGate, GuiSessionReady};
use crate::external::{ExternalConfig, ExternalPlugin};
use crate::filters::{FiltersConfig, FiltersPlugin};
use crate::frontend::{FrontendConfig, FrontendPlugin};
use crate::loader::{load_parsed, Assembly, LoadError, ParsedConfig, Registry};
use crate::menu::{MenuConfig, MenuPlugin};
use crate::notify::{NotifyConfig, NotifyPlugin};
use crate::oauth::{
    validate_oauth_account_binding, OAuth2ProviderRegistry, OAuthMailScope, OAuthTokenService,
    StartupCredentialGate, DEFAULT_STARTUP_CREDENTIAL_STAGGER_TIMEOUT,
};
use crate::oauth_flow::{
    OAuthFlowError, OAuthFlowManager, OAuthFlowPurpose, OAuthStartOutcome,
};
use crate::otp::{OtpConfig, OtpPlugin};
use crate::plugin_identity::Principal;
use crate::probe::{
    probe_incoming_with_proxy, probe_outgoing_with_proxy, IncomingProbe, OutgoingProbe,
    ProbeOutcome, ProbeStage,
};
use crate::events::{emit_mailbox_changed, AccountDetailCode};
use crate::receive::{
    spawn_managed_receive_async, AsyncSecretFetcher, Receive, ReceiveConfig, ReceiveError,
    ReceivePlugin,
};
use crate::rules::{RulesConfig, RulesPlugin};
use crate::scheduler::{Scheduler, SchedulerConfig, SchedulerPlugin};
use crate::store::{StoreConfig, StorePlugin};
use crate::transport::{TransportConfig, TransportPlugin};

/// 探测与账户 mutation 共享的全局并发上限（ADR-0015 §8）。
const MAX_CONCURRENT_ACCOUNT_OPS: usize = 4;
/// 每账户独立发信并发上限（与全局 4 槽账户目录操作信号量解耦，慢附件上行绝不卡账户管理，P0-2）。
const MAX_CONCURRENT_SENDS_PER_ACCOUNT: usize = 2;
/// 单侧探测端到端 deadline。
const PROBE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);
/// 停止单个账户 runtime 的优雅收尾窗口（先给在途 op ~2s 落定再 `abort()`，P1-5）。
const RUNTIME_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// 停机时等待在途 detached OAuth2 刷新与后台发信落盘的有界窗口（P0-2 / P0-3）。
const OAUTH_REFRESH_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const DRAFT_DELIVERY_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

// —— Accounts 快照服务 ——

/// 账户列表服务（spine `ctx.accounts` 的最小形态）：(name, realm, 连接句柄)。
///
/// M3.7 起 entries 由 [`AccountManager`] 在运行时维护（create/update/disable/archive 时
/// 增量更新）；读取方一律走 [`Accounts::snapshot`]，锁内只做 O(1) clone。
pub struct Accounts {
    entries: Mutex<Vec<(String, RealmId, Receive)>>,
}

impl Accounts {
    #[allow(dead_code)]
    pub fn empty() -> Self {
        Self::with_entries(Vec::new())
    }

    pub(crate) fn with_entries(entries: Vec<(String, RealmId, Receive)>) -> Self {
        Self {
            entries: Mutex::new(entries),
        }
    }

    /// 当前账户句柄快照（legacy + 受管）。
    pub fn snapshot(&self) -> Vec<(String, RealmId, Receive)> {
        self.entries.lock().unwrap().clone()
    }

    fn upsert(&self, name: &str, realm: RealmId, receive: Receive) {
        let mut entries = self.entries.lock().unwrap();
        match entries.iter_mut().find(|(existing, _, _)| existing == name) {
            Some(slot) => slot.2 = receive,
            None => entries.push((name.to_string(), realm, receive)),
        }
    }

    fn remove(&self, name: &str) {
        self.entries
            .lock()
            .unwrap()
            .retain(|(existing, _, _)| existing != name);
    }
}

impl Service for Accounts {
    fn name(&self) -> &'static str {
        "accounts"
    }
}

pub(crate) fn enabled_account_ids(ctx: &Context) -> Vec<String> {
    let mut ids = Vec::new();
    if let Some(accounts) = ctx.get::<Accounts>() {
        for (name, _, _) in accounts.snapshot() {
            if !ids.contains(&name) {
                ids.push(name);
            }
        }
    } else if let Some(manager) = ctx.get::<AccountManager>() {
        for (name, _, _) in manager.accounts.snapshot() {
            if !ids.contains(&name) {
                ids.push(name);
            }
        }
    }
    ids
}

pub(crate) fn notification_label(ctx: &Context, account: &str) -> Option<String> {
    if let Some(manager) = ctx.get::<AccountManager>() {
        let state = manager.state.lock().unwrap();
        if let Some(profile) = state.catalog.profile(account) {
            return Some(if profile.display_name.trim().is_empty() {
                profile.address.clone()
            } else {
                profile.display_name.clone()
            });
        }
        return state
            .legacy
            .iter()
            .any(|(name, _, _, _)| name == account)
            .then(|| account.to_owned());
    }
    // With no manager, all mounted accounts use their configured legacy name as their key.
    ctx.get::<Accounts>().and_then(|accounts| {
        accounts
            .entries
            .lock()
            .unwrap()
            .iter()
            .any(|(name, _, _)| name == account)
            .then(|| account.to_owned())
    })
}

// —— 全局插件注册表与装配入口 ——

/// 当 macOS Agent 并行启动（`GuiSessionGate` 存在）且配置为 `macos` 原生通知时，
/// 借助 Cordis 响应式 `inject` 延后 `NotifyPlugin::apply` 至 `GuiSessionReady` 就绪，
/// 使 `StorePlugin`、`FrontendPlugin`、`ApiPlugin` 等非 AppKit 插件无需等待 `NSApplicationLoad()`。
struct GatedNotifyPlugin {
    require_gui_ready: bool,
}

impl Plugin for GatedNotifyPlugin {
    fn inject(&self) -> Vec<TypeId> {
        if self.require_gui_ready {
            vec![TypeId::of::<NotifyConfig>(), TypeId::of::<GuiSessionReady>()]
        } else {
            vec![TypeId::of::<NotifyConfig>()]
        }
    }

    fn apply(&self, ctx: &Context) -> Result<(), PluginError> {
        NotifyPlugin.apply(ctx)
    }
}

/// 全局插件注册表（filters / rules / store / frontend / notify / otp / transport / api / scheduler）。
/// receive 按账户装配，不在此列。
pub fn global_registry() -> Registry {
    let mut reg = Registry::default();
    reg.register(crate::loader::plugin::<FiltersConfig, FiltersPlugin, _>(
        "filters",
        |_: &Context, _: Arc<FiltersConfig>| Arc::new(FiltersPlugin),
    ));
    reg.register(crate::loader::plugin::<RulesConfig, RulesPlugin, _>(
        "rules",
        |_: &Context, cfg: Arc<RulesConfig>| Arc::new(RulesPlugin::new(&cfg)),
    ));
    reg.register(crate::loader::plugin::<StoreConfig, StorePlugin, _>(
        "store",
        |_: &Context, _: Arc<StoreConfig>| Arc::new(StorePlugin),
    ));
    reg.register(crate::loader::plugin::<ExternalConfig, ExternalPlugin, _>(
        "external",
        |_: &Context, _: Arc<ExternalConfig>| Arc::new(ExternalPlugin),
    ));
    reg.register(crate::loader::plugin::<FrontendConfig, FrontendPlugin, _>(
        "frontend",
        |_: &Context, _: Arc<FrontendConfig>| Arc::new(FrontendPlugin),
    ));
    reg.register(crate::loader::plugin::<MenuConfig, MenuPlugin, _>(
        "menu",
        |ctx: &Context, _: Arc<MenuConfig>| {
            Arc::new(MenuPlugin::new(ctx.get::<GuiSessionGate>().is_some()))
        },
    ));
    reg.register(crate::loader::plugin::<NotifyConfig, GatedNotifyPlugin, _>(
        "notify",
        |ctx: &Context, cfg: Arc<NotifyConfig>| {
            let require_gui_ready =
                cfg.provider.trim() == "macos" && ctx.get::<GuiSessionGate>().is_some();
            Arc::new(GatedNotifyPlugin { require_gui_ready })
        },
    ));
    reg.register(crate::loader::plugin::<OtpConfig, OtpPlugin, _>(
        "otp",
        |_: &Context, _: Arc<OtpConfig>| Arc::new(OtpPlugin),
    ));
    reg.register(
        crate::loader::plugin::<TransportConfig, TransportPlugin, _>(
            "transport",
            |_: &Context, _: Arc<TransportConfig>| Arc::new(TransportPlugin),
        ),
    );
    reg.register(crate::loader::plugin::<ApiConfig, ApiPlugin, _>(
        "api",
        |_: &Context, _: Arc<ApiConfig>| Arc::new(ApiPlugin),
    ));
    reg.register(
        crate::loader::plugin::<SchedulerConfig, SchedulerPlugin, _>(
            "scheduler",
            |_: &Context, _: Arc<SchedulerConfig>| Arc::new(SchedulerPlugin),
        ),
    );
    reg
}

/// 受管账户目录的运行参数（仅平台默认配置时由 paths 层提供）。
#[derive(Clone, Debug)]
pub struct ManagedAccountsOptions {
    /// 版本化 `accounts.toml` 的绝对路径。
    pub catalog_path: PathBuf,
}

/// 装配入口：`[plugins]` 全局插件 + `[[accounts]]` 每账户 receive。
/// 无 `accounts` 节 = 纯全局插件装配（兼容旧行为）。
pub fn assemble(ctx: &Context, toml_text: &str) -> Result<Assembly, LoadError> {
    assemble_with_options(ctx, toml_text, None)
}

/// 带受管账户目录的装配入口（生产 Agent 平台默认配置路径）。
pub fn assemble_with_options(
    ctx: &Context,
    toml_text: &str,
    managed: Option<ManagedAccountsOptions>,
) -> Result<Assembly, LoadError> {
    let parsed = ParsedConfig::parse(toml_text)?;
    assemble_with_parsed(ctx, &parsed, None, managed)
}

/// 待挂载的账户阶段状态：在 `StorePlugin` 取得数据库所有权校验通过后，
/// 再由 [`mount_pending_accounts`] 启动 [`AccountManager`] 与收信循环，
/// 避免未取得数据库所有权的进程（如重复启动的 `featherpostd`）提前触碰 Keychain 或目录锁。
pub(crate) struct PendingAccounts {
    account_configs: Vec<ReceiveConfig>,
    managed: Option<ManagedAccountsOptions>,
    loaded_catalog: LoadedCatalog,
    store_configured: bool,
}

/// 装配阶段 1：校验 `accounts.toml` 冲突并装配 `[plugins]` 全局插件（含 `StorePlugin` 锁检查），
/// 暂不启动 `AccountManager` 或账户收信任务。
pub(crate) fn assemble_global_plugins_parsed(
    ctx: &Context,
    parsed: &ParsedConfig,
    prevalidated_accounts: Option<Vec<ReceiveConfig>>,
    managed: Option<ManagedAccountsOptions>,
) -> Result<(Assembly, PendingAccounts), LoadError> {
    let account_configs = match prevalidated_accounts {
        Some(configs) => configs,
        None => validate_accounts_parsed(parsed)?,
    };

    // 受管目录在任何网络任务或凭据副作用之前完成解析与冲突检查（fail-closed，保留来源元信息）。
    let loaded_catalog = match &managed {
        Some(options) => match account_catalog::load_catalog_with_origin(&options.catalog_path) {
            Ok(loaded) => loaded,
            Err(error) => return Err(LoadError::Structure(error.to_string())),
        },
        None => LoadedCatalog::missing_empty(),
    };
    if let Some(conflict) = account_configs
        .iter()
        .find(|cfg| loaded_catalog.catalog.profile(&cfg.account).is_some())
    {
        return Err(LoadError::Structure(format!(
            "旧 [[accounts]] 名称 {} 与受管账户 id 冲突；请改名后重试",
            conflict.account
        )));
    }

    let store_configured = parsed.plugin_config::<StoreConfig>("store")?.is_some();

    if ctx
        .get::<crate::inbox_rules::InboxRulesService>()
        .is_none()
    {
        ctx.provide::<crate::inbox_rules::InboxRulesService>(Arc::new(
            crate::inbox_rules::InboxRulesService::ephemeral(),
        ));
    }

    let asm = load_parsed(&global_registry(), ctx, parsed)?;
    Ok((
        asm,
        PendingAccounts {
            account_configs,
            managed,
            loaded_catalog,
            store_configured,
        },
    ))
}

/// 装配阶段 2：在 `StorePlugin` 数据库所有权已确立后，等待可选 macOS GUI 会话门闩、
/// 挂载 legacy 账户并启动 `AccountManager`。
pub(crate) fn mount_pending_accounts(
    ctx: &Context,
    asm: &mut Assembly,
    pending: PendingAccounts,
) -> Result<(), LoadError> {
    // 纵深防御：即使调用方未显式检查 store 状态，只要配置了 store 且未能取得所有权，
    // 绝不启动 AccountManager、不碰 accounts.toml 锁、不碰 Keychain。
    if pending.store_configured
        && !asm
            .handles
            .iter()
            .any(|(name, handle)| name == "store" && handle.state() == cordis::FiberState::Active)
    {
        return Ok(());
    }

    // 若 macOS Agent 以并行 GUI 会话模式启动：Store / Frontend SHA-256 / External / Api socket
    // 已全部并行完成，此时等待主线程 `NSApplicationLoad()` 就绪，再激活 `NotifyPlugin`/`OtpPlugin`
    // 并挂载涉及 `NSWorkspace` 的 `NetworkWakeService`（零 AppKit 并发竞态）。
    if let Some(gate) = ctx.get::<GuiSessionGate>() {
        gate.wait_gui_ready();
        ctx.provide(Arc::new(GuiSessionReady));
        if ctx.get::<crate::receive::NetworkWakeService>().is_none() {
            let network_wake = crate::receive::NetworkWakeService::start_system(ctx);
            ctx.provide::<crate::receive::NetworkWakeService>(network_wake);
        }
    }

    let entries = mount_account_configs(ctx, pending.account_configs.clone(), asm);

    let accounts = Arc::new(Accounts::with_entries(entries));
    match pending.managed {
        Some(options) => {
            let manager = AccountManager::start(
                ctx,
                options,
                pending.loaded_catalog,
                accounts.clone(),
                pending.account_configs,
            )
            .map_err(LoadError::Structure)?;
            ctx.provide::<AccountManager>(manager);
            ctx.provide::<Accounts>(accounts);
        }
        None => {
            if !accounts.snapshot().is_empty() {
                ctx.provide::<Accounts>(accounts);
            }
        }
    }
    crate::menu_summary::MenuSummaryHub::mount(ctx);
    Ok(())
}

pub(crate) fn assemble_with_parsed(
    ctx: &Context,
    parsed: &ParsedConfig,
    prevalidated_accounts: Option<Vec<ReceiveConfig>>,
    managed: Option<ManagedAccountsOptions>,
) -> Result<Assembly, LoadError> {
    let (mut asm, pending) =
        assemble_global_plugins_parsed(ctx, parsed, prevalidated_accounts, managed)?;
    mount_pending_accounts(ctx, &mut asm, pending)?;
    Ok(asm)
}

/// Validate every account and global plugin config from an already-parsed TOML tree.
pub(crate) fn validate_accounts_parsed(parsed: &ParsedConfig) -> Result<Vec<ReceiveConfig>, LoadError> {
    validate_global_configs_parsed(parsed)?;
    parse_account_configs_from_value(parsed.root())
}

fn validate_global_configs_parsed(parsed: &ParsedConfig) -> Result<(), LoadError> {
    if let Some(config) = parsed.plugin_config::<RulesConfig>("rules")? {
        crate::rules::validate_config(&config).map_err(|detail| LoadError::Apply {
            plugin: "rules".into(),
            detail,
        })?;
    }
    if let Some(config) = parsed.plugin_config::<NotifyConfig>("notify")? {
        crate::notify::validate_config(&config).map_err(|detail| LoadError::Apply {
            plugin: "notify".into(),
            detail,
        })?;
    }
    if let Some(config) = parsed.plugin_config::<FrontendConfig>("frontend")? {
        crate::frontend::validate_config(&config).map_err(|detail| LoadError::Apply {
            plugin: "frontend".into(),
            detail,
        })?;
    }
    if let Some(config) = parsed.plugin_config::<ExternalConfig>("external")? {
        crate::external::validate_config(&config).map_err(|detail| LoadError::Apply {
            plugin: "external".into(),
            detail,
        })?;
    }
    if let Some(config) = parsed.plugin_config::<MenuConfig>("menu")? {
        crate::menu::validate_config(&config).map_err(|detail| LoadError::Apply {
            plugin: "menu".into(),
            detail,
        })?;
    }
    Ok(())
}

/// 逐账户装配 receive：scoped + isolate（Receive / ReceiveConfig 独立绑定），
/// provide 该账户配置后挂载 ReceivePlugin。
pub fn mount_accounts(
    ctx: &Context,
    toml_text: &str,
    asm: &mut Assembly,
) -> Result<Vec<(String, RealmId, Receive)>, LoadError> {
    let parsed = ParsedConfig::parse(toml_text)?;
    let configs = parse_account_configs_from_value(parsed.root())?;
    Ok(mount_account_configs(ctx, configs, asm))
}

fn parse_account_configs_from_value(root: &toml::Value) -> Result<Vec<ReceiveConfig>, LoadError> {
    let Some(accounts) = root.get("accounts") else {
        return Ok(Vec::new());
    };
    let Some(arr) = accounts.as_array() else {
        return Err(LoadError::Structure(
            "`accounts` 必须是表数组（[[accounts]]）".into(),
        ));
    };
    let mut configs = Vec::with_capacity(arr.len());
    let mut names = HashSet::new();
    for (i, entry) in arr.iter().enumerate() {
        let cfg: ReceiveConfig = entry
            .clone()
            .try_into()
            .map_err(|source| LoadError::Config {
                plugin: format!("accounts[{i}]"),
                source,
            })?;
        if cfg.account.is_empty() {
            return Err(LoadError::Structure(format!(
                "accounts[{i}] 缺少 account 名"
            )));
        }
        if !names.insert(cfg.account.clone()) {
            return Err(LoadError::Structure(format!(
                "accounts[{i}] 重复 account 名: {}",
                cfg.account
            )));
        }
        configs.push(cfg);
    }

    Ok(configs)
}

fn mount_account_configs(
    ctx: &Context,
    configs: Vec<ReceiveConfig>,
    asm: &mut Assembly,
) -> Vec<(String, RealmId, Receive)> {
    let mut entries = Vec::new();
    for cfg in configs {
        let realm = ctx.alloc_realm();
        let acct = ctx
            .scoped(realm)
            .isolate_at::<Receive>(realm)
            .isolate_at::<ReceiveConfig>(realm);
        acct.provide::<ReceiveConfig>(Arc::new(cfg.clone()));
        let handle: FiberHandle = acct.plugin(Arc::new(ReceivePlugin));
        let Some(receive) = acct.get::<Receive>() else {
            asm.errors.push(LoadError::Apply {
                plugin: format!("receive:{}", cfg.account),
                detail: "apply 未产出 Receive（需在 tokio 运行时内装配）".into(),
            });
            continue;
        };
        asm.handles
            .push((format!("receive:{}", cfg.account), handle));
        entries.push((cfg.account.clone(), realm, (*receive).clone()));
    }
    entries
}

// —— 动态 AccountManager（ADR-0015 §6/§7） ——

/// 账户管理错误。api 层负责映射为稳定 JSON-RPC 错误码。
#[derive(Debug)]
pub enum ManagerError {
    NotFound,
    Conflict(String),
    Forbidden(String),
    ProbeFailed(ProbeReport),
    Credential(CredentialError),
    Invalid(String),
    Unavailable(String),
    /// 委托 transport 的失败：(错误码 -32018/-32019/-32020, 脱敏 detail)。
    Provider(i64, String),
    Internal(String),
    Delivery(crate::transport::DeliveryFailure),
}

impl std::fmt::Display for ManagerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManagerError::NotFound => f.write_str("账户不存在或已不可操作"),
            ManagerError::Conflict(detail) => write!(f, "账户状态冲突: {detail}"),
            ManagerError::Forbidden(detail) => write!(f, "权限或会话绑定拒绝: {detail}"),
            ManagerError::ProbeFailed(_) => f.write_str("连接探测未通过"),
            ManagerError::Credential(error) => write!(f, "凭据库不可用: {error}"),
            ManagerError::Invalid(detail) => write!(f, "账户参数无效: {detail}"),
            ManagerError::Unavailable(detail) => write!(f, "账户服务不可用: {detail}"),
            ManagerError::Provider(_, detail) => write!(f, "委托 transport 失败: {detail}"),
            ManagerError::Delivery(error) => write!(f, "发送未完成: {}", error.detail),
            ManagerError::Internal(detail) => write!(f, "账户服务内部错误: {detail}"),
        }
    }
}

impl From<CatalogError> for ManagerError {
    fn from(error: CatalogError) -> Self {
        match error {
            CatalogError::FutureVersion(version) => {
                ManagerError::Conflict(format!("账户目录 format_version {version} 不受支持"))
            }
            other => ManagerError::Internal(other.to_string()),
        }
    }
}

/// 创建/探测用的账户草稿（preset 已在前端解析为显式 endpoint）。
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountDraft {
    pub display_name: String,
    pub address: String,
    pub incoming: IncomingSettings,
    #[serde(default)]
    pub outgoing: Option<OutgoingSettings>,
}

/// 一次性提交的秘密。JSON 形如 `{ "incoming": "…", "outgoing": "…" }`；
/// Debug 永不回显内容，序列化被显式禁止（秘密只写不读）。
#[derive(Clone, Default)]
pub struct AccountCredentials {
    pub incoming: Vec<u8>,
    pub outgoing: Option<Vec<u8>>,
}

impl<'de> Deserialize<'de> for AccountCredentials {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            #[serde(default)]
            incoming: Option<String>,
            #[serde(default)]
            outgoing: Option<String>,
        }
        let raw = Raw::deserialize(deserializer)?;
        Ok(Self {
            incoming: raw.incoming.map(String::into_bytes).unwrap_or_default(),
            outgoing: raw.outgoing.map(String::into_bytes),
        })
    }
}

impl std::fmt::Debug for AccountCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountCredentials")
            .field("incoming", &format!("[{} bytes]", self.incoming.len()))
            .field(
                "outgoing",
                &self
                    .outgoing
                    .as_ref()
                    .map(|secret| format!("[{} bytes]", secret.len())),
            )
            .finish()
    }
}

/// 部分更新。`outgoing` 双层 Option：缺省=不变，null=移除发信，对象=替换。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountPatch {
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub address: Option<String>,
    #[serde(default)]
    pub incoming: Option<IncomingSettings>,
    #[serde(default, deserialize_with = "deserialize_outgoing_patch")]
    pub outgoing: Option<Option<OutgoingSettings>>,
}

fn deserialize_outgoing_patch<'de, D: serde::Deserializer<'de>>(deserializer: D)
    -> Result<Option<Option<OutgoingSettings>>, D::Error> {
    // This hook only runs for a present key. Serde's nested Option otherwise collapses null
    // and omission, silently keeping SMTP when a client explicitly removes it.
    Option::<OutgoingSettings>::deserialize(deserializer).map(Some)
}

/// probeAccount 的双侧结果（不保存）。
#[derive(Clone, Debug, Serialize)]
pub struct ProbeReport {
    pub incoming: ProbeOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outgoing: Option<ProbeOutcome>,
}

/// removeAccount 结果。
#[derive(Clone, Debug, Serialize)]
pub struct RemoveOutcome {
    pub archived: bool,
    pub credentials_deleted: bool,
    pub messages_retained: bool,
}

struct ManagedRuntime {
    receive: Receive,
    task: tokio::task::JoinHandle<()>,
}

struct ManagerState {
    catalog: AccountCatalog,
    /// 插入序保持 LIFO 关停语义。
    runtimes: Vec<(String, ManagedRuntime)>,
    /// legacy 只读条目：(名称, 原始配置, realm, 连接句柄)。
    legacy: Vec<(String, ReceiveConfig, RealmId, Receive)>,
}

#[derive(Clone, Copy, Debug)]
struct PresenceEntry {
    state: Option<CredentialPresence>,
    rev: u64,
}

/// 带全局代次（`global_epoch`）与逐键单调版本（`rev`）护栏的凭据存在性缓存：
/// - `profiles_view` 严格只读缓存，未命中立即返回 `"unknown"` 并触发单飞后台元数据探测；
/// - 任何后台探测结果写回前均校验 `(global_epoch, rev)` 未被更新的写/删/失效/重置覆盖，
///   彻底杜绝陈旧后台探测回写覆盖新状态。
struct PresenceCache {
    global_epoch: u64,
    next_rev: u64,
    next_token: u64,
    entries: HashMap<String, PresenceEntry>,
    in_flight: HashMap<String, u64>,
}

impl PresenceCache {
    fn new() -> Self {
        Self {
            global_epoch: 1,
            next_rev: 1,
            next_token: 1,
            entries: HashMap::new(),
            in_flight: HashMap::new(),
        }
    }

    fn get(&self, attr: &str) -> Option<CredentialPresence> {
        self.entries.get(attr).and_then(|entry| entry.state)
    }

    fn record_authoritative(&mut self, attr: String, state: CredentialPresence) {
        self.next_rev = self.next_rev.wrapping_add(1);
        let rev = self.next_rev;
        self.in_flight.remove(&attr);
        self.entries.insert(
            attr,
            PresenceEntry {
                state: Some(state),
                rev,
            },
        );
    }

    fn invalidate(&mut self, attr: String) {
        self.next_rev = self.next_rev.wrapping_add(1);
        let rev = self.next_rev;
        self.in_flight.remove(&attr);
        self.entries.insert(attr, PresenceEntry { state: None, rev });
    }

    fn reset(&mut self) {
        self.global_epoch = self.global_epoch.wrapping_add(1);
        self.entries.clear();
        self.in_flight.clear();
    }

    fn snapshot_revs<'a>(&self, attrs: impl IntoIterator<Item = &'a String>) -> (u64, HashMap<String, u64>) {
        let mut revs = HashMap::new();
        for attr in attrs {
            let rev = self.entries.get(attr).map_or(0, |entry| entry.rev);
            revs.insert(attr.clone(), rev);
        }
        (self.global_epoch, revs)
    }

    fn apply_if_fresh(
        &mut self,
        captured_epoch: u64,
        captured_rev: u64,
        attr: &str,
        state: CredentialPresence,
    ) -> bool {
        if self.global_epoch != captured_epoch {
            return false;
        }
        let current_rev = self.entries.get(attr).map_or(0, |entry| entry.rev);
        if current_rev != captured_rev {
            return false;
        }
        self.next_rev = self.next_rev.wrapping_add(1);
        let rev = self.next_rev;
        self.entries.insert(
            attr.to_string(),
            PresenceEntry {
                state: Some(state),
                rev,
            },
        );
        true
    }

    fn claim_background_refresh(
        &mut self,
        keys: Vec<CredentialKey>,
    ) -> Vec<(CredentialKey, u64, u64, u64)> {
        let epoch = self.global_epoch;
        let mut claimed = Vec::new();
        for key in keys {
            let attr = key.attr_account();
            if self.get(&attr).is_some() || self.in_flight.contains_key(&attr) {
                continue;
            }
            let rev = self.entries.get(&attr).map_or(0, |entry| entry.rev);
            self.next_token = self.next_token.wrapping_add(1);
            let token = self.next_token;
            self.in_flight.insert(attr, token);
            claimed.push((key, epoch, rev, token));
        }
        claimed
    }

    fn complete_background_refresh(
        &mut self,
        attr: &str,
        captured_epoch: u64,
        captured_rev: u64,
        token: u64,
        state: Option<CredentialPresence>,
    ) {
        if self.global_epoch != captured_epoch {
            return;
        }
        if self.in_flight.get(attr) == Some(&token) {
            self.in_flight.remove(attr);
        }
        if let Some(state) = state {
            let _ = self.apply_if_fresh(captured_epoch, captured_rev, attr, state);
        }
    }
}

/// 目录发布失败上下文：严格区分 `rename` 之前失败（可安全回滚删除 staged 凭据）
/// 与 `rename` 之后失败（磁盘 `accounts.toml` 可能已引用新凭据，严禁删除 staged 凭据）。
struct PublishError {
    error: ManagerError,
    disk_may_reference_staged: bool,
}

/// 动态账户管理器：账户目录、凭据访问和运行时生命周期的唯一写入者。
pub struct AccountManager {
    ctx: Context,
    store: Arc<dyn CredentialStore>,
    /// 专用单线程串行秘密凭据工作器（与 `OAuthTokenService` 共享；元数据 `contains`/`list_attrs` 不经此队列）。
    cred_worker: Arc<CredentialWorker>,
    /// 凭据存在性位缓存（带 epoch/rev 护栏，仅存 Saved/Missing/Unknown，绝不缓存秘密）。
    credential_presence: Arc<Mutex<PresenceCache>>,
    /// 因进程级粘性 KEK 拒绝/取消（而非单账号旧条目取消）而挂起的账户集合：
    /// 一旦 KEK 解锁成功，逐一解除挂起并唤醒重连，避免其余账户滞留离线。
    kek_halted_accounts: Arc<Mutex<HashSet<String>>>,
    /// macOS 系统休眠/锁屏监听器（仅 GUI Agent 会话启用，触发时调用 `store.lock_session()` 清零 KEK）。
    #[cfg(target_os = "macos")]
    sleep_lock_observer: Mutex<Option<crate::receive::MacosSessionLockObserver>>,
    oauth: Arc<OAuthTokenService>,
    oauth_flows: Arc<OAuthFlowManager>,
    catalog_path: PathBuf,
    catalog_origin: CatalogLoadOrigin,
    /// 常驻排他目录锁（`.accounts.toml.lock`），在 `shutdown_all` 收尾释放。
    catalog_lock: Mutex<Option<CatalogLock>>,
    /// 启动期多账户初始凭据加载协调门闩。
    startup_gate: Arc<StartupCredentialGate>,
    /// 捕获的 Tokio 运行时句柄（供非阻塞 `profiles_view` 即使在外部线程调用也能调度后台元数据刷新）。
    runtime_handle: Option<tokio::runtime::Handle>,
    mutation_lock: Arc<tokio::sync::Mutex<()>>,
    /// 启动期后台 `sweep_orphan_credentials` 完成信号：所有后台凭据读/刷新路径
    /// （`incoming_fetcher`、`incoming_oauth_fetcher`、`build_transport_config`/`outgoing_secret`）
    /// 必须先等待其变为 `true`；所有显式写入口（`createAccount`/`updateAccount`/`removeAccount` 等）
    /// 则与 sweep 共享 `mutation_lock`，彻底消除 Codex B1 并发删新建凭据的竞态。
    sweep_done: watch::Receiver<bool>,
    sweep_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// 启动期全部初始凭据加载收敛后触发同构建第 2 次启动旧条目清理（PR 3）的一次性任务句柄。
    startup_cleanup_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    permits: Arc<tokio::sync::Semaphore>,
    /// 每账户独立发信信号量：与全局 4 槽 `permits` 隔离，避免慢发信饿死账户管理/探测。
    send_semaphores: Mutex<std::collections::HashMap<String, Arc<tokio::sync::Semaphore>>>,
    /// 在途后台草稿投递任务句柄（停机时有界等待再中止，避免泄漏并让 DraftDeliveryGuard 收尾）。
    draft_deliveries: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    state: Mutex<ManagerState>,
    accounts: Arc<Accounts>,
    shutting_down: Arc<AtomicBool>,
}

impl Service for AccountManager {
    fn name(&self) -> &'static str {
        "account.manager"
    }
}

impl AccountManager {
    /// 启动受管账户：取得 `accounts.toml` 排他锁 → 挂载已启用 profile → 后台收敛孤儿凭据
    /// （持有 `mutation_lock` + `sweep_done` 屏障，绝不在 `current_thread` reactor 上阻塞 Keychain IPC）
    /// 并注册关停逆序。
    pub(crate) fn start(
        ctx: &Context,
        options: ManagedAccountsOptions,
        loaded_catalog: LoadedCatalog,
        accounts: Arc<Accounts>,
        legacy_configs: Vec<ReceiveConfig>,
    ) -> Result<Arc<Self>, String> {
        let store = crate::credential::platform_store_for(&options.catalog_path);
        let cred_worker = CredentialWorker::new(store.clone());
        let oauth = Arc::new(OAuthTokenService::new_with_worker(
            Arc::new(OAuth2ProviderRegistry::builtin()),
            Arc::clone(&cred_worker),
            ctx.get::<crate::proxy_preference::ProxyService>(),
        ));
        let oauth_flows = Arc::new(OAuthFlowManager::new(oauth.clone()));
        Self::start_inner(
            ctx,
            options,
            loaded_catalog,
            accounts,
            legacy_configs,
            store,
            cred_worker,
            oauth,
            oauth_flows,
            true,
        )
    }

    /// 测试与扩展装配缝：允许注入自定义凭据库与 OAuth2 provider 注册表（生产 `start` 始终用内置注册表）。
    pub fn start_with_store_and_oauth(
        ctx: &Context,
        options: ManagedAccountsOptions,
        catalog: AccountCatalog,
        accounts: Arc<Accounts>,
        legacy_configs: Vec<ReceiveConfig>,
        store: Arc<dyn CredentialStore>,
        oauth_registry: Arc<OAuth2ProviderRegistry>,
    ) -> Result<Arc<Self>, String> {
        let origin = if catalog.profiles.is_empty() {
            CatalogLoadOrigin::Missing
        } else {
            CatalogLoadOrigin::Existing
        };
        Self::start_with_store_oauth_and_origin(
            ctx,
            options,
            LoadedCatalog { catalog, origin },
            accounts,
            legacy_configs,
            store,
            oauth_registry,
            false,
        )
    }

    /// 测试缝：显式指定 [`LoadedCatalog`]（含 `Existing`/`Missing` 来源）与延迟 sweep 开关。
    #[allow(clippy::too_many_arguments)]
    pub fn start_with_store_oauth_and_origin(
        ctx: &Context,
        options: ManagedAccountsOptions,
        loaded_catalog: LoadedCatalog,
        accounts: Arc<Accounts>,
        legacy_configs: Vec<ReceiveConfig>,
        store: Arc<dyn CredentialStore>,
        oauth_registry: Arc<OAuth2ProviderRegistry>,
        defer_sweep: bool,
    ) -> Result<Arc<Self>, String> {
        let cred_worker = CredentialWorker::new(store.clone());
        let oauth = Arc::new(OAuthTokenService::new_with_worker(
            oauth_registry,
            Arc::clone(&cred_worker),
            ctx.get::<crate::proxy_preference::ProxyService>(),
        ));
        let oauth_flows = Arc::new(OAuthFlowManager::new(oauth.clone()));
        Self::start_inner(
            ctx,
            options,
            loaded_catalog,
            accounts,
            legacy_configs,
            store,
            cred_worker,
            oauth,
            oauth_flows,
            defer_sweep,
        )
    }

    /// 测试缝：复用与生产 `start` 相同的延迟 `spawn_blocking` 孤儿凭据收敛 + 写屏障路径。
    #[cfg(test)]
    fn start_with_store_and_oauth_deferred(
        ctx: &Context,
        options: ManagedAccountsOptions,
        catalog: AccountCatalog,
        accounts: Arc<Accounts>,
        legacy_configs: Vec<ReceiveConfig>,
        store: Arc<dyn CredentialStore>,
        oauth_registry: Arc<OAuth2ProviderRegistry>,
    ) -> Result<Arc<Self>, String> {
        let origin = if catalog.profiles.is_empty() {
            CatalogLoadOrigin::Missing
        } else {
            CatalogLoadOrigin::Existing
        };
        Self::start_with_store_oauth_and_origin(
            ctx,
            options,
            LoadedCatalog { catalog, origin },
            accounts,
            legacy_configs,
            store,
            oauth_registry,
            true,
        )
    }

    pub fn oauth_service(&self) -> &Arc<OAuthTokenService> {
        &self.oauth
    }

    pub fn oauth_flows(&self) -> &Arc<OAuthFlowManager> {
        &self.oauth_flows
    }

    /// 测试缝：带自定义 OAuth 流程 TTL 的装配入口（生产始终用默认 TTL）。
    #[allow(clippy::too_many_arguments)]
    pub fn start_with_store_oauth_and_ttls(
        ctx: &Context,
        options: ManagedAccountsOptions,
        catalog: AccountCatalog,
        accounts: Arc<Accounts>,
        legacy_configs: Vec<ReceiveConfig>,
        store: Arc<dyn CredentialStore>,
        oauth_registry: Arc<OAuth2ProviderRegistry>,
        flow_ttl: std::time::Duration,
        grant_ttl: std::time::Duration,
    ) -> Result<Arc<Self>, String> {
        let origin = if catalog.profiles.is_empty() {
            CatalogLoadOrigin::Missing
        } else {
            CatalogLoadOrigin::Existing
        };
        let cred_worker = CredentialWorker::new(store.clone());
        let oauth = Arc::new(OAuthTokenService::new_with_worker(
            oauth_registry,
            Arc::clone(&cred_worker),
            ctx.get::<crate::proxy_preference::ProxyService>(),
        ));
        let oauth_flows = Arc::new(OAuthFlowManager::new(oauth.clone()).with_ttls(flow_ttl, grant_ttl));
        Self::start_inner(
            ctx,
            options,
            LoadedCatalog { catalog, origin },
            accounts,
            legacy_configs,
            store,
            cred_worker,
            oauth,
            oauth_flows,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_inner(
        ctx: &Context,
        options: ManagedAccountsOptions,
        loaded_catalog: LoadedCatalog,
        accounts: Arc<Accounts>,
        legacy_configs: Vec<ReceiveConfig>,
        store: Arc<dyn CredentialStore>,
        cred_worker: Arc<CredentialWorker>,
        oauth: Arc<OAuthTokenService>,
        oauth_flows: Arc<OAuthFlowManager>,
        defer_sweep: bool,
    ) -> Result<Arc<Self>, String> {
        // 先取得 `accounts.toml` 旁的跨进程排他锁（若父目录存在），避免两进程并发 sweep/publish。
        let catalog_lock = if options
            .catalog_path
            .parent()
            .is_some_and(|parent| !parent.as_os_str().is_empty() && parent.exists())
        {
            Some(CatalogLock::try_acquire(&options.catalog_path).map_err(|e| e.to_string())?)
        } else {
            None
        };

        let catalog = loaded_catalog.catalog;
        let catalog_origin = loaded_catalog.origin;
        let initial_imap_accounts: Vec<String> = catalog
            .profiles
            .iter()
            .filter(|profile| {
                profile.enabled
                    && profile.archived_at.is_none()
                    && matches!(profile.incoming, IncomingSettings::Imap { .. })
            })
            .map(|profile| profile.id.clone())
            .collect();
        let startup_gate = StartupCredentialGate::new(
            initial_imap_accounts,
            DEFAULT_STARTUP_CREDENTIAL_STAGGER_TIMEOUT,
        );
        oauth.set_startup_gate(Arc::clone(&startup_gate));

        let snapshot = accounts.snapshot();
        let legacy = legacy_configs
            .into_iter()
            .filter_map(|cfg| {
                let name = cfg.account.clone();
                snapshot
                    .iter()
                    .find(|(entry_name, _, _)| entry_name == &name)
                    .map(|(_, realm, receive)| (name, cfg, *realm, receive.clone()))
            })
            .collect();

        let current_runtime = tokio::runtime::Handle::try_current().ok();
        let runtime_handle = if defer_sweep {
            current_runtime.clone()
        } else {
            None
        };
        let (sweep_done_tx, sweep_done_rx) = watch::channel(runtime_handle.is_none());

        let manager = Arc::new(Self {
            ctx: ctx.clone(),
            store,
            cred_worker,
            credential_presence: Arc::new(Mutex::new(PresenceCache::new())),
            kek_halted_accounts: Arc::new(Mutex::new(HashSet::new())),
            #[cfg(target_os = "macos")]
            sleep_lock_observer: Mutex::new(None),
            oauth,
            oauth_flows,
            catalog_path: options.catalog_path,
            catalog_origin,
            catalog_lock: Mutex::new(catalog_lock),
            startup_gate,
            runtime_handle: current_runtime,
            mutation_lock: Arc::new(tokio::sync::Mutex::new(())),
            sweep_done: sweep_done_rx,
            sweep_task: Mutex::new(None),
            startup_cleanup_task: Mutex::new(None),
            permits: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_ACCOUNT_OPS)),
            send_semaphores: Mutex::new(std::collections::HashMap::new()),
            draft_deliveries: Mutex::new(Vec::new()),
            state: Mutex::new(ManagerState {
                catalog,
                runtimes: Vec::new(),
                legacy,
            }),
            accounts,
            shutting_down: Arc::new(AtomicBool::new(false)),
        });

        let weak_for_check = Arc::downgrade(&manager);
        manager.oauth.set_active_generation_checker(Arc::new(move |account_id, generation| {
            let Some(mgr) = weak_for_check.upgrade() else {
                return false;
            };
            let state = mgr.state.lock().unwrap();
            state.catalog.profile(account_id).is_some_and(|profile| {
                profile.archived_at.is_none()
                    && profile.enabled
                    && profile
                        .oauth
                        .as_ref()
                        .is_some_and(|oauth_ref| oauth_ref.credential_generation == generation)
            })
        }));

        let weak_for_reauth = Arc::downgrade(&manager);
        manager.oauth.set_reauth_required_hook(Arc::new(move |account_id, detail_code| {
            let Some(mgr) = weak_for_reauth.upgrade() else {
                return;
            };
            let runtime = mgr
                .accounts
                .snapshot()
                .into_iter()
                .find(|(name, _, _)| name == account_id);
            if let Some((_, realm, receive)) = runtime {
                let scoped = mgr.ctx.scoped(realm);
                let error = ReceiveError::new(
                    detail_code,
                    "OAuth 登录授权已过期或被撤销，请重新授权",
                );
                receive.halt_for_reauth(&scoped, &error);
            }
        }));

        // 当保险库在任意秘密操作中成功解锁或写入后，立即将内存存在性缓存从 "unknown" 刷新为
        // "saved"，并唤醒同进程中此前因粘性 KEK 拒绝/取消而挂起的其他账户（零轮询循环）。
        let weak_for_unlock = Arc::downgrade(&manager);
        manager
            .cred_worker
            .set_on_after_secret_op(Arc::new(move || {
                if let Some(mgr) = weak_for_unlock.upgrade() {
                    mgr.sync_after_vault_unlock();
                }
            }));

        #[cfg(target_os = "macos")]
        if ctx.get::<GuiSessionGate>().is_some() {
            let weak_for_sleep = Arc::downgrade(&manager);
            let observer = crate::receive::MacosSessionLockObserver::start(Arc::new(move || {
                if let Some(mgr) = weak_for_sleep.upgrade() {
                    mgr.store.lock_session();
                    mgr.reset_credential_presence_cache();
                }
            }));
            *manager.sleep_lock_observer.lock().unwrap() = Some(observer);
        }

        if let Some(handle) = runtime_handle {
            // Codex B1 关键屏障：在 `AccountManager` 暴露给任何 RPC 调用方之前同步拿下
            // `mutation_lock` 的 `OwnedMutexGuard`（tokio::sync::Mutex，跨 `.await` 安全）。
            // 所有写操作（create/update/remove/reauth/enable）均在 `mutation_lock` 后排队，
            // 所有后台读/刷新（incoming_fetcher / incoming_oauth_fetcher / SMTP）均等待
            // `sweep_done == true`——从而允许 `ApiPlugin` 立刻开始 accept 只读 RPC，同时
            // 保证 `list_attrs` + 孤儿清理期间绝无并发新建/刷新凭据被误删。
            let sweep_lock = Arc::clone(&manager.mutation_lock)
                .try_lock_owned()
                .expect("fresh AccountManager mutation_lock is uncontended");
            let sweep_mgr = Arc::clone(&manager);
            let task = handle.spawn(async move {
                let _serial = sweep_lock;
                let blocking_mgr = Arc::clone(&sweep_mgr);
                let _ = tokio::task::spawn_blocking(move || {
                    blocking_mgr.sweep_orphan_credentials();
                })
                .await;
                let _ = sweep_done_tx.send(true);
            });
            *manager.sweep_task.lock().unwrap() = Some(task);
        } else {
            manager.sweep_orphan_credentials();
        }
        manager.sweep_archived_addresses();
        let enabled: Vec<AccountProfile> = {
            let state = manager.state.lock().unwrap();
            state
                .catalog
                .profiles
                .iter()
                .filter(|profile| profile.enabled && profile.archived_at.is_none())
                .cloned()
                .collect()
        };
        for profile in enabled {
            if let Err(error) = manager.mount_runtime(&profile) {
                manager.startup_gate.mark_settled(&profile.id);
                eprintln!(
                    "[maild/accounts] 账户 {} 启动失败: {}",
                    truncate_short(&profile.id),
                    error
                );
            }
        }

        // PR 3：仅当 `accounts.toml` 明确存在且当前运行在 Tokio 运行时内时，在启动期初始凭据
        // 加载全部收敛后，经现有单线程 `cred_worker` 触发同构建第 2 次启动旧条目安全清理
        // （若保险库未在本次启动解锁，`after_startup_settled` 为零开销 no-op，绝不解锁 KEK）。
        if manager.catalog_origin == CatalogLoadOrigin::Existing {
            if let Some(handle) = manager.runtime_handle.clone() {
                let cleanup_mgr = Arc::clone(&manager);
                let cleanup_task = handle.spawn(async move {
                    cleanup_mgr
                        .startup_gate
                        .wait_all_initial_loads_done()
                        .await;
                    if cleanup_mgr.shutting_down.load(Ordering::Acquire) {
                        return;
                    }
                    cleanup_mgr.wait_sweep_complete().await;
                    if cleanup_mgr.shutting_down.load(Ordering::Acquire) {
                        return;
                    }
                    let referenced: HashSet<String> =
                        cleanup_mgr.all_referenced_attrs().into_iter().collect();
                    cleanup_mgr
                        .cred_worker
                        .after_startup_settled_async(referenced)
                        .await;
                });
                *manager.startup_cleanup_task.lock().unwrap() = Some(cleanup_task);
            }
        }

        let teardown = manager.clone();
        ctx.effect_async(async move {
            teardown.shutdown_all().await;
        });
        Ok(manager)
    }

    /// 孤儿凭据收敛：
    /// 1. 经元数据专用路径（绝不走串行秘密工作队列）枚举 service 下全部条目并预热存在性缓存；
    /// 2. 严格安全护栏：若 `accounts.toml` 缺失（`CatalogLoadOrigin::Missing`）、目录为空、
    ///    或枚举出错/不完整，**严禁执行任何破坏性 Keychain 删除**；
    /// 3. 仅删除 `CredentialKey::parse(attr)` 成功**且** `key.attr_account() == attr` 精确规范
    ///    往返匹配的未引用孤儿条目（通过专用单线程 `cred_worker` 串行执行删除）。
    fn sweep_orphan_credentials(&self) {
        let (referenced, catalog_is_empty): (HashSet<String>, bool) = {
            let state = self.state.lock().unwrap();
            let is_empty = state.catalog.profiles.is_empty();
            let refs = state
                .catalog
                .profiles
                .iter()
                .flat_map(|profile| {
                    [
                        profile.incoming_credential_revision.map(|revision| {
                            CredentialKey::new(
                                profile.id.clone(),
                                CredentialRole::Incoming,
                                revision,
                            )
                            .attr_account()
                        }),
                        profile.outgoing_credential_revision.map(|revision| {
                            CredentialKey::new(
                                profile.id.clone(),
                                CredentialRole::Outgoing,
                                revision,
                            )
                            .attr_account()
                        }),
                        profile.oauth.as_ref().map(|oauth_ref| {
                            CredentialKey::new(
                                profile.id.clone(),
                                CredentialRole::OAuthRefresh,
                                oauth_ref.credential_generation,
                            )
                            .attr_account()
                        }),
                    ]
                    .into_iter()
                    .flatten()
                })
                .collect();
            (refs, is_empty)
        };
        let (captured_epoch, captured_revs) = self
            .credential_presence
            .lock()
            .unwrap()
            .snapshot_revs(&referenced);

        // 元数据枚举在 `cred_worker` 之外执行，即使秘密工作线程停在密码弹窗也不会阻塞。
        let listing = match self.store.list_attrs_with_completeness() {
            Ok(listing) => listing,
            Err(error) => {
                eprintln!("[maild/accounts] 凭据孤儿收敛跳过: {error}");
                return;
            }
        };

        // 启动时借同一轮属性枚举预热凭据存在性位（带 epoch/rev 护栏，绝不覆盖更新后的写/删状态）；
        // 若枚举不完整，仅标记已观测到的条目为 Saved，绝不把未见条目误标为 Missing。
        {
            let present: HashSet<&str> = listing.attrs.iter().map(String::as_str).collect();
            let mut cache = self.credential_presence.lock().unwrap();
            for attr in &referenced {
                let captured_rev = captured_revs.get(attr).copied().unwrap_or(0);
                if present.contains(attr.as_str()) {
                    let _ = cache.apply_if_fresh(
                        captured_epoch,
                        captured_rev,
                        attr,
                        CredentialPresence::Saved,
                    );
                } else if listing.complete {
                    let _ = cache.apply_if_fresh(
                        captured_epoch,
                        captured_rev,
                        attr,
                        CredentialPresence::Missing,
                    );
                }
            }
        }

        // 破坏性孤儿清理安全护栏：`accounts.toml` 缺失、空目录或枚举不完整（含保险库未解锁）时严禁删除任何条目！
        if self.catalog_origin != CatalogLoadOrigin::Existing
            || catalog_is_empty
            || !listing.complete
        {
            return;
        }

        // 支持延迟裁剪的保险库/迁移后端：绝不把混合枚举送进旧钥匙串逐条删旧循环，
        // 仅将规范未引用孤儿键入队待下次已认证打开/写入时裁剪（且 `save()` 会移出复用键）。
        if self.store.defers_orphan_prune() {
            let orphans: Vec<String> = listing
                .attrs
                .into_iter()
                .filter(|attr| !referenced.contains(attr))
                .filter(|attr| {
                    CredentialKey::parse(attr).is_some_and(|key| key.attr_account() == *attr)
                })
                .collect();
            if !orphans.is_empty() {
                self.store.queue_orphan_prune(orphans);
            }
            return;
        }

        for attr in listing.attrs {
            if self.shutting_down.load(Ordering::Acquire) {
                return;
            }
            if referenced.contains(&attr) {
                continue;
            }
            let Some(key) = CredentialKey::parse(&attr) else {
                continue; // 无法证明归属本产品的遗留项不动
            };
            // 严格规范往返检查：拒绝前导零/非规范形式（如 `acct_.../incoming/01`），
            // 防止其解析成 `revision = 1` 后误删活跃键 `acct_.../incoming/1` 或未知未来键！
            if key.attr_account() != attr {
                continue;
            }
            if let Err(error) = self.cred_worker.delete_sync(key.clone()) {
                eprintln!("[maild/accounts] 删除孤儿凭据失败: {error}");
            } else {
                Self::record_credential_presence(
                    &self.credential_presence,
                    &key,
                    CredentialPresence::Missing,
                );
            }
        }
    }

    async fn wait_sweep_complete(&self) {
        let mut rx = self.sweep_done.clone();
        wait_sweep_done(&mut rx).await;
    }

    /// 收敛 removeAccount 在「catalog 已发布归档、SQLite DELETE 尚未完成」
    /// 之间异常退出留下的地址。只处理目录明确标记为 archived 的账户；
    /// 活跃/未知父账户一律不碰。
    fn sweep_archived_addresses(&self) {
        let archived: Vec<String> = {
            let state = self.state.lock().unwrap();
            state
                .catalog
                .profiles
                .iter()
                .filter(|profile| profile.archived_at.is_some())
                .map(|profile| profile.id.clone())
                .collect()
        };
        let Some(store) = self.ctx.get::<crate::store::Store>() else {
            return;
        };
        for account in archived {
            match store.delete_addresses_for_account(&account) {
                Ok(removed) if removed > 0 => eprintln!(
                    "[maild/accounts] 启动收敛归档账户地址 account={} removed={removed}",
                    account
                ),
                Ok(_) => {}
                Err(error) => eprintln!(
                    "[maild/accounts] 启动收敛归档账户地址失败 account={}: {error}",
                    account
                ),
            }
        }
    }

    fn build_receive_config(profile: &AccountProfile) -> ReceiveConfig {
        let (server, port, security, username, mailbox, idle, poll_secs) =
            profile.incoming.imap().expect("仅 Imap 变体进入内置收信");
        ReceiveConfig {
            account: profile.id.clone(),
            server: server.to_string(),
            port,
            username: username.to_string(),
            password: String::new(), // 秘密经 SecretFetcher / OAuthTokenService 短生命周期获取
            mailbox: mailbox.to_string(),
            reconnect_secs: 5,
            idle,
            poll_secs,
            folder_poll_secs: 300,
            tls: security.as_str().to_string(),
            accept_invalid_certs: false,
            initial_sync_limit: crate::receive::DEFAULT_INITIAL_SYNC_LIMIT,
            auth: profile.incoming.auth().unwrap_or(AuthMethod::Password),
        }
    }

    /// 失效单个凭据键的存在性缓存位（供外部恢复/测试重置；递增 rev 阻断在途旧刷新回写）。
    pub fn invalidate_credential_presence(&self, key: &CredentialKey) {
        self.credential_presence
            .lock()
            .unwrap()
            .invalidate(key.attr_account());
    }

    /// 清空全部内存凭据存在性缓存位（递增全局 epoch 使所有在途后台探测失效）。
    pub fn reset_credential_presence_cache(&self) {
        self.credential_presence.lock().unwrap().reset();
    }

    fn record_credential_presence(
        cache: &Mutex<PresenceCache>,
        key: &CredentialKey,
        presence: CredentialPresence,
    ) {
        cache
            .lock()
            .unwrap()
            .record_authoritative(key.attr_account(), presence);
    }

    fn invalidate_presence_entry(cache: &Mutex<PresenceCache>, key: &CredentialKey) {
        cache.lock().unwrap().invalidate(key.attr_account());
    }

    /// 显式用户手动重试/同步入口：清除底层凭据库进程级 KEK 粘性拒绝/取消态。
    pub fn user_retry(&self) {
        self.store.user_retry();
    }

    fn all_referenced_attrs(&self) -> Vec<String> {
        let state = self.state.lock().unwrap();
        state
            .catalog
            .profiles
            .iter()
            .flat_map(|profile| {
                let (incoming, outgoing) = Self::profile_credential_keys(profile);
                incoming.into_iter().chain(outgoing).map(|k| k.attr_account())
            })
            .collect()
    }

    /// 保险库已认证解锁后的轻量内存同步（绝不触碰磁盘或 Keychain）：
    /// 1) 将所有在已认证保险库中的引用键立即更新为 `Saved`（让 `"unknown"` 平滑转为 `"saved"`）；
    /// 2) 唤醒此前因进程级粘性 KEK 失败而挂起的其他兄弟账户。
    fn sync_after_vault_unlock(&self) {
        let Some(vault_keys) = self.store.authenticated_vault_keys() else {
            return;
        };
        let referenced = self.all_referenced_attrs();
        {
            let mut cache = self.credential_presence.lock().unwrap();
            for attr in referenced {
                if vault_keys.contains(&attr) {
                    if cache.get(&attr) != Some(CredentialPresence::Saved) {
                        cache.record_authoritative(attr, CredentialPresence::Saved);
                    }
                } else if cache.get(&attr) == Some(CredentialPresence::Unknown) {
                    // 保险库现已解锁但该键不在库中（可能仍在旧钥匙串或已丢失）：失效未知位以便单次无弹窗复核。
                    cache.invalidate(attr);
                }
            }
        }

        let halted: Vec<String> = {
            let mut guard = self.kek_halted_accounts.lock().unwrap();
            if guard.is_empty() {
                return;
            }
            guard.drain().collect()
        };
        let snapshot = self.accounts.snapshot();
        for account_id in halted {
            self.oauth.clear_credential_halt(&account_id);
            if let Some((_, _, receive)) = snapshot.iter().find(|(name, _, _)| name == &account_id)
            {
                if receive.is_credential_halted()
                    || receive.state().detail_code == Some(AccountDetailCode::CredentialLocked)
                {
                    receive.trigger_sync();
                }
            }
        }
    }

    fn presence_from_load_result(res: &Result<SecretBuffer, CredentialError>) -> CredentialPresence {
        match res {
            Ok(_) => CredentialPresence::Saved,
            Err(err)
                if matches!(
                    err.kind(),
                    CredentialErrorKind::NotFound | CredentialErrorKind::KekMissing
                ) =>
            {
                CredentialPresence::Missing
            }
            Err(_) => CredentialPresence::Unknown,
        }
    }

    fn presence_from_contains_presence_result(
        res: &Result<CredentialPresence, CredentialError>,
    ) -> CredentialPresence {
        match res {
            Ok(presence) => *presence,
            Err(_) => CredentialPresence::Unknown,
        }
    }

    /// 写凭据前确保受管配置目录已就绪时持有跨进程 `CatalogLock`（空目录首写兜底）。
    fn ensure_catalog_lock_for_write(&self) -> Result<(), ManagerError> {
        let mut guard = self.catalog_lock.lock().unwrap();
        if guard.is_some() {
            return Ok(());
        }
        if self
            .catalog_path
            .parent()
            .is_some_and(|parent| !parent.as_os_str().is_empty() && parent.exists())
        {
            let lock = CatalogLock::try_acquire(&self.catalog_path).map_err(|err| {
                ManagerError::Unavailable(format!("无法取得账户目录排他锁: {err}"))
            })?;
            *guard = Some(lock);
        }
        Ok(())
    }

    /// 经专用单线程串行凭据工作器执行 `save` 并维护存在性位缓存。
    async fn save_credential_blocking(
        &self,
        key: CredentialKey,
        secret: Vec<u8>,
    ) -> Result<(), ManagerError> {
        // 显式保存凭据是用户主动操作：解除此前进程级 KEK 粘性失败态。
        self.store.user_retry();
        self.ensure_catalog_lock_for_write()?;
        let presence = self.credential_presence.clone();
        let secret = Zeroizing::new(secret);
        let result = self
            .cred_worker
            .save_async(key.clone(), secret, CredentialOpPriority::Normal)
            .await;
        match &result {
            Ok(()) => Self::record_credential_presence(&presence, &key, CredentialPresence::Saved),
            Err(_) => Self::invalidate_presence_entry(&presence, &key),
        }
        result.map_err(ManagerError::Credential)
    }

    /// 经专用单线程串行凭据工作器执行 `delete` 并维护存在性位缓存。
    async fn delete_credential_blocking(
        &self,
        key: CredentialKey,
    ) -> Result<bool, ManagerError> {
        let presence = self.credential_presence.clone();
        let result = self.cred_worker.delete_async(key.clone()).await;
        match &result {
            Ok(_) => Self::record_credential_presence(&presence, &key, CredentialPresence::Missing),
            Err(_) => Self::invalidate_presence_entry(&presence, &key),
        }
        result.map_err(ManagerError::Credential)
    }

    /// 尽力清理多个 Keychain 项（经专用单线程串行凭据工作器执行，不阻塞 reactor）。
    async fn delete_credentials_best_effort(&self, keys: &[CredentialKey]) {
        if keys.is_empty() {
            return;
        }
        let presence = self.credential_presence.clone();
        for key in keys {
            match self.cred_worker.delete_async(key.clone()).await {
                Ok(_) => {
                    Self::record_credential_presence(&presence, key, CredentialPresence::Missing);
                }
                Err(_) => {
                    Self::invalidate_presence_entry(&presence, key);
                }
            }
        }
    }

    /// 经专用单线程串行凭据工作器执行 `load` 并更新存在性位缓存。
    async fn load_credential_blocking(
        &self,
        key: CredentialKey,
    ) -> Result<SecretBuffer, ManagerError> {
        let presence = self.credential_presence.clone();
        let result = self.cred_worker.load_async(key.clone()).await;
        Self::record_credential_presence(
            &presence,
            &key,
            Self::presence_from_load_result(&result),
        );
        result.map_err(ManagerError::Credential)
    }

    fn incoming_fetcher(&self, profile: &AccountProfile) -> Result<AsyncSecretFetcher, ManagerError> {
        let revision = profile
            .incoming_credential_revision
            .ok_or_else(|| ManagerError::Invalid("账户缺少收信凭据引用".into()))?;
        let key = CredentialKey::new(profile.id.clone(), CredentialRole::Incoming, revision);
        let account_id = profile.id.clone();
        let cred_worker = Arc::clone(&self.cred_worker);
        let store = Arc::clone(&self.store);
        let presence = self.credential_presence.clone();
        let kek_halted = Arc::clone(&self.kek_halted_accounts);
        let sweep_done = self.sweep_done.clone();
        let startup_gate = Arc::clone(&self.startup_gate);
        Ok(Arc::new(move || {
            let cred_worker = Arc::clone(&cred_worker);
            let store = Arc::clone(&store);
            let presence = presence.clone();
            let kek_halted = Arc::clone(&kek_halted);
            let key = key.clone();
            let account_id = account_id.clone();
            let mut sweep_done = sweep_done.clone();
            let startup_gate = Arc::clone(&startup_gate);
            Box::pin(async move {
                wait_sweep_done(&mut sweep_done).await;
                let res = cred_worker.load_async(key.clone()).await;
                startup_gate.mark_settled(&account_id);
                AccountManager::record_credential_presence(
                    &presence,
                    &key,
                    AccountManager::presence_from_load_result(&res),
                );
                // 凭据库的报错是我们自己的文字，不作为 `server_detail` 透出（ADR-0048 L6）。
                res.map_err(|error| {
                    if error.requires_user_action() {
                        if store.has_sticky_failure() {
                            kek_halted.lock().unwrap().insert(account_id.clone());
                        }
                        ReceiveError::new(
                            AccountDetailCode::CredentialLocked,
                            format!("凭据读取失败: {error}"),
                        )
                        .with_halt_until_manual_retry()
                    } else if error.kind() == CredentialErrorKind::Unavailable {
                        ReceiveError::new(
                            AccountDetailCode::CredentialLocked,
                            format!("凭据读取失败: {error}"),
                        )
                    } else {
                        ReceiveError::new(
                            AccountDetailCode::CredentialUnavailable,
                            format!("凭据读取失败: {error}"),
                        )
                    }
                })
            })
        }))
    }

    fn incoming_oauth_fetcher(
        &self,
        profile: &AccountProfile,
    ) -> Result<AsyncSecretFetcher, ManagerError> {
        let oauth_ref = profile
            .oauth
            .clone()
            .ok_or_else(|| ManagerError::Invalid("OAuth2 账户缺少 oauth 凭据引用".into()))?;
        validate_oauth_account_binding(
            self.oauth.registry(),
            &oauth_ref,
            &profile.incoming,
            profile.outgoing.as_ref(),
        )
        .map_err(ManagerError::Invalid)?;
        let account_id = profile.id.clone();
        let oauth_key = CredentialKey::new(
            profile.id.clone(),
            CredentialRole::OAuthRefresh,
            oauth_ref.credential_generation,
        );
        let oauth = self.oauth.clone();
        let store = Arc::clone(&self.store);
        let presence = self.credential_presence.clone();
        let kek_halted = Arc::clone(&self.kek_halted_accounts);
        let sweep_done = self.sweep_done.clone();
        Ok(Arc::new(move || {
            let account_id = account_id.clone();
            let oauth_key = oauth_key.clone();
            let oauth_ref = oauth_ref.clone();
            let oauth = oauth.clone();
            let store = Arc::clone(&store);
            let presence = presence.clone();
            let kek_halted = Arc::clone(&kek_halted);
            let mut sweep_done = sweep_done.clone();
            Box::pin(async move {
                wait_sweep_done(&mut sweep_done).await;
                let res = oauth
                    .get_access_token(&account_id, &oauth_ref, OAuthMailScope::Imap)
                    .await;
                match &res {
                    Ok(_) => AccountManager::record_credential_presence(
                        &presence,
                        &oauth_key,
                        CredentialPresence::Saved,
                    ),
                    Err(error) if error.kind == crate::oauth::OAuthErrorKind::CredentialMissing => {
                        AccountManager::record_credential_presence(
                            &presence,
                            &oauth_key,
                            CredentialPresence::Missing,
                        );
                    }
                    Err(_) => {}
                }
                res.map(|token| SecretBuffer::new(token.as_bytes().to_vec()))
                    .map_err(|error| {
                        let mut recv_err =
                            ReceiveError::new(error.to_detail_code(), error.fixed_message())
                                .with_retry_after(
                                    error.retry_after_secs.map(std::time::Duration::from_secs),
                                );
                        if error.requires_user_action() {
                            if store.has_sticky_failure() {
                                kek_halted.lock().unwrap().insert(account_id.clone());
                            }
                            recv_err = recv_err.with_halt_until_manual_retry();
                        }
                        recv_err
                    })
            })
        }))
    }

    /// 挂载（或重挂载）一个受管账户的收信 runtime，并同步 Accounts 快照。
    /// incoming 委托给插件（ADR-0021）时走 provider 轮询循环；否则按 idle/poll
    /// 与认证方式（密码 / OAuth2）选择 IMAP 路径。
    fn mount_runtime(&self, profile: &AccountProfile) -> Result<(), ManagerError> {
        let realm = self.ctx.alloc_realm();
        let (receive, task) = match &profile.incoming {
            IncomingSettings::Imap { .. } => {
                let (_, _, _, _, _, idle, _) = profile.incoming.imap().expect("Imap 变体已匹配");
                let scheduler = if idle {
                    None
                } else {
                    Some(self.ctx.get::<Scheduler>().ok_or_else(|| {
                        ManagerError::Internal("轮询账户需要 scheduler 插件".into())
                    })?.as_ref().clone())
                };
                if profile.incoming.auth() == Some(AuthMethod::OAuth2) {
                    let fetcher = self.incoming_oauth_fetcher(profile)?;
                    let (receive, task) = spawn_managed_receive_async(
                        &self.ctx,
                        realm,
                        Self::build_receive_config(profile),
                        fetcher,
                        scheduler,
                    )
                    .map_err(ManagerError::Internal)?;
                    let oauth = Arc::clone(&self.oauth);
                    let account_id = profile.id.clone();
                    receive.set_on_manual_retry(Arc::new(move || {
                        oauth.clear_credential_halt(&account_id);
                    }));
                    (receive, task)
                } else {
                    let fetcher = self.incoming_fetcher(profile)?;
                    let (receive, task) = spawn_managed_receive_async(
                        &self.ctx,
                        realm,
                        Self::build_receive_config(profile),
                        fetcher,
                        scheduler,
                    )
                    .map_err(ManagerError::Internal)?;
                    let store = Arc::clone(&self.store);
                    receive.set_on_manual_retry(Arc::new(move || {
                        store.user_retry();
                    }));
                    (receive, task)
                }
            }
            IncomingSettings::Plugin { provider, poll_secs } => {
                crate::receive::spawn_provider_receive(
                    &self.ctx,
                    realm,
                    crate::receive::ProviderReceiveSpec {
                        account: profile.id.clone(),
                        address: profile.address.clone(),
                        provider_id: provider.clone(),
                        poll_secs: *poll_secs,
                    },
                )
                .map_err(ManagerError::Internal)?
            }
        };
        {
            let mut state = self.state.lock().unwrap();
            state.runtimes.retain(|(id, _)| id != &profile.id);
            state.runtimes.push((
                profile.id.clone(),
                ManagedRuntime {
                    receive: receive.clone(),
                    task,
                },
            ));
        }
        self.accounts.upsert(&profile.id, realm, receive);
        Ok(())
    }

    /// 取出某账户的 runtime（从状态中移除）。
    fn take_runtime(&self, id: &str) -> Option<ManagedRuntime> {
        let mut state = self.state.lock().unwrap();
        state
            .runtimes
            .iter()
            .position(|(existing, _)| existing == id)
            .map(|index| state.runtimes.remove(index).1)
    }

    /// 停止一个 runtime：先发出关断信号等待 `RUNTIME_STOP_TIMEOUT`（~2s）让在途 op 优雅收敛，
    /// 超时后立即 `abort()` 并等待取消完成，防止黑洞代理拖死停机或遗留僵尸任务（P1-5）。
    async fn stop_runtime(mut runtime: ManagedRuntime) {
        runtime.receive.shutdown();
        if tokio::time::timeout(RUNTIME_STOP_TIMEOUT, &mut runtime.task)
            .await
            .is_err()
        {
            runtime.task.abort();
            let _ = runtime.task.await;
        }
    }

    /// 登记一个后台草稿投递任务，供停机时做有界收尾。
    pub(crate) fn track_draft_delivery(&self, handle: tokio::task::JoinHandle<()>) {
        let mut tasks = self.draft_deliveries.lock().unwrap();
        tasks.retain(|h| !h.is_finished());
        tasks.push(handle);
    }

    /// 关停全部受管 runtime（先拒绝新写请求、放行启动协调门闩、取消未开始的普通凭据读取并关闭
    /// OAuth 临时监听，再按插入序逆序释放，有界等待在途 detached OAuth 刷新高优写盘后彻底停用工作器）。
    pub async fn shutdown_all(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.startup_gate.release_all();
        self.oauth_flows.shutdown();
        // 阶段 1：取消并拒绝未开始的普通读/删任务，但短暂允许高优已轮换 OAuth RT 完成写盘。
        self.cred_worker.begin_drain_reads();
        let runtimes: Vec<ManagedRuntime> = {
            let mut state = self.state.lock().unwrap();
            state
                .runtimes
                .drain(..)
                .map(|(_, runtime)| runtime)
                .collect()
        };
        for runtime in runtimes.into_iter().rev() {
            Self::stop_runtime(runtime).await;
        }
        // 给在途后台草稿投递短暂收敛窗口；超时后 abort，触发 DraftDeliveryGuard 落定 unknown。
        let deliveries: Vec<tokio::task::JoinHandle<()>> = {
            let mut tasks = self.draft_deliveries.lock().unwrap();
            tasks.retain(|h| !h.is_finished());
            std::mem::take(&mut *tasks)
        };
        if !deliveries.is_empty() {
            let mut handles = deliveries;
            let wait_res = tokio::time::timeout(DRAFT_DELIVERY_SHUTDOWN_TIMEOUT, async {
                for handle in &mut handles {
                    let _ = handle.await;
                }
            })
            .await;
            if wait_res.is_err() {
                for handle in handles {
                    if !handle.is_finished() {
                        handle.abort();
                        let _ = handle.await;
                    }
                }
            }
        }
        // 有界等待在途 detached OAuth 刷新完成高优 Keychain 写盘（P0-3）。
        self.oauth
            .wait_for_inflight_refreshes(OAUTH_REFRESH_SHUTDOWN_TIMEOUT)
            .await;
        // 阶段 2：彻底关闭专用凭据工作器并丢弃所有残余未开始任务，绝不无限挂起退出。
        #[cfg(target_os = "macos")]
        {
            let _ = self.sleep_lock_observer.lock().unwrap().take();
        }
        self.cred_worker.shutdown();
        let cleanup_task = self.startup_cleanup_task.lock().unwrap().take();
        if let Some(cleanup_task) = cleanup_task {
            let _ = tokio::time::timeout(RUNTIME_STOP_TIMEOUT, cleanup_task).await;
        }
        let sweep_task = self.sweep_task.lock().unwrap().take();
        if let Some(sweep_task) = sweep_task {
            let _ = tokio::time::timeout(RUNTIME_STOP_TIMEOUT, sweep_task).await;
        }
        // 停机收尾立即清零内存 32B KEK 并清空存在性缓存。
        self.store.lock_session();
        self.reset_credential_presence_cache();
        // 收尾释放常驻目录排他锁，确保同进程重启测试可立即重新接管。
        let _ = self.catalog_lock.lock().unwrap().take();
    }

    fn reject_if_shutting_down(&self) -> Result<(), ManagerError> {
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(ManagerError::Unavailable("账户服务正在关闭".into()));
        }
        Ok(())
    }

    async fn acquire_permit(&self) -> Result<tokio::sync::OwnedSemaphorePermit, ManagerError> {
        self.permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ManagerError::Internal("并发信号量已关闭".into()))
    }

    /// 每账户独立发信并发许可（与全局 4 槽目录操作 `permits` 完全隔离，P0-2）。
    async fn acquire_send_permit(
        &self,
        account: &str,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, ManagerError> {
        let sem = {
            let mut map = self.send_semaphores.lock().unwrap();
            map.entry(account.to_string())
                .or_insert_with(|| {
                    Arc::new(tokio::sync::Semaphore::new(
                        MAX_CONCURRENT_SENDS_PER_ACCOUNT,
                    ))
                })
                .clone()
        };
        sem.acquire_owned()
            .await
            .map_err(|_| ManagerError::Internal("发信并发信号量已关闭".into()))
    }

    // —— 目录发布 ——

    fn save_catalog_inner(
        catalog_path: &std::path::Path,
        catalog: &AccountCatalog,
        oauth_registry: &OAuth2ProviderRegistry,
        holds_process_lock: bool,
    ) -> Result<(), CatalogError> {
        if holds_process_lock {
            account_catalog::save_catalog_with_lock_held(catalog_path, catalog, oauth_registry)
        } else {
            account_catalog::save_catalog_with_oauth_registry(catalog_path, catalog, oauth_registry)
        }
    }

    /// 在锁内修改目录并原子发布；返回发布前的目录快照用于回滚。
    ///
    /// 严格区分 `rename` 前失败（安全回滚内存并允许删除 staged 凭据）与
    /// `rename` 后 `sync_dir` / 任务中止失败（磁盘 `accounts.toml` 可能已经引用新凭据，
    /// 严禁删除 staged 凭据）。
    async fn publish_with<F>(&self, mutate: F) -> Result<AccountCatalog, PublishError>
    where
        F: FnOnce(&mut AccountCatalog),
    {
        let previous = self.state.lock().unwrap().catalog.clone();
        let next = {
            let mut state = self.state.lock().unwrap();
            mutate(&mut state.catalog);
            state.catalog.clone()
        };
        let catalog_path = self.catalog_path.clone();
        let oauth_registry = Arc::clone(self.oauth.registry());
        let holds_process_lock = self.catalog_lock.lock().unwrap().is_some();
        let save_res = tokio::task::spawn_blocking(move || {
            Self::save_catalog_inner(&catalog_path, &next, &oauth_registry, holds_process_lock)
        })
        .await;
        match save_res {
            Ok(Ok(())) => Ok(previous),
            Ok(Err(error)) => {
                if error.is_definitely_pre_rename() {
                    // rename 尚未发生：安全回滚内存目录，并允许调用方删除 staged 凭据。
                    self.state.lock().unwrap().catalog = previous;
                    Err(PublishError {
                        error: error.into(),
                        disk_may_reference_staged: false,
                    })
                } else {
                    // rename 已成功替换磁盘 accounts.toml，仅后续 sync_dir 失败：
                    // 磁盘已指向新目录与新凭据，绝不可回滚删除 staged 凭据。
                    eprintln!(
                        "[maild/accounts] accounts.toml rename 后同步父目录失败，保留 staged 凭据以防磁盘引用悬空: {error}"
                    );
                    Err(PublishError {
                        error: error.into(),
                        disk_may_reference_staged: true,
                    })
                }
            }
            Err(_) => {
                // 阻塞任务异常中止时无法证明 rename 未发生，保守保留 staged 凭据。
                Err(PublishError {
                    error: ManagerError::Internal("目录持久化阻塞任务异常中止".into()),
                    disk_may_reference_staged: true,
                })
            }
        }
    }

    /// 尝试将磁盘与内存目录回滚到 `previous`；仅在磁盘恢复明确成功时返回 `true`。
    /// 返回 `false` 时调用方**绝不可**删除 staged 凭据（磁盘仍可能引用它们）。
    async fn restore_catalog_confirmed(&self, previous: &AccountCatalog) -> bool {
        let catalog_path = self.catalog_path.clone();
        let oauth_registry = Arc::clone(self.oauth.registry());
        let holds_process_lock = self.catalog_lock.lock().unwrap().is_some();
        let previous_clone = previous.clone();
        let save_res = tokio::task::spawn_blocking(move || {
            Self::save_catalog_inner(
                &catalog_path,
                &previous_clone,
                &oauth_registry,
                holds_process_lock,
            )
        })
        .await;
        match save_res {
            Ok(Ok(())) => {
                self.state.lock().unwrap().catalog = previous.clone();
                true
            }
            Ok(Err(error)) => {
                eprintln!(
                    "[maild/accounts] 回滚 accounts.toml 失败，保留 staged 凭据以防磁盘引用悬空: {error}"
                );
                false
            }
            Err(_) => {
                eprintln!(
                    "[maild/accounts] 回滚 accounts.toml 阻塞任务异常中止，保留 staged 凭据以防磁盘引用悬空"
                );
                false
            }
        }
    }

    // —— 视图 ——

    /// 在 `self.state` 锁内拍取轻量快照后立即释放锁，绝不持锁访问 Keychain。
    fn snapshot_profiles_for_view(
        &self,
        include_archived: bool,
    ) -> (
        Vec<(AccountProfile, Option<crate::events::AccountStateInfo>)>,
        Vec<ProfileView>,
    ) {
        let state = self.state.lock().unwrap();
        let mut managed = Vec::with_capacity(state.catalog.profiles.len());
        for profile in &state.catalog.profiles {
            if !include_archived && profile.archived_at.is_some() {
                continue;
            }
            let runtime = state
                .runtimes
                .iter()
                .find(|(id, _)| id == &profile.id)
                .map(|(_, runtime)| runtime.receive.state());
            managed.push((profile.clone(), runtime));
        }
        let legacy: Vec<ProfileView> = state
            .legacy
            .iter()
            .map(|(name, cfg, _, receive)| legacy_view(name, cfg, receive.state()))
            .collect();
        (managed, legacy)
    }

    fn profile_credential_keys(
        profile: &AccountProfile,
    ) -> (Option<CredentialKey>, Option<CredentialKey>) {
        let incoming_key = if profile.incoming.auth() == Some(AuthMethod::OAuth2) {
            profile.oauth.as_ref().map(|oauth_ref| {
                CredentialKey::new(
                    profile.id.clone(),
                    CredentialRole::OAuthRefresh,
                    oauth_ref.credential_generation,
                )
            })
        } else {
            profile.incoming_credential_revision.map(|revision| {
                CredentialKey::new(profile.id.clone(), CredentialRole::Incoming, revision)
            })
        };
        let separate_outgoing = profile.outgoing.as_ref().is_some_and(|outgoing| {
            matches!(
                outgoing.smtp(),
                Some((_, _, _, _, CredentialSharing::Separate))
            )
        });
        let outgoing_key = if separate_outgoing {
            profile.outgoing_credential_revision.map(|revision| {
                CredentialKey::new(profile.id.clone(), CredentialRole::Outgoing, revision)
            })
        } else {
            None
        };
        (incoming_key, outgoing_key)
    }

    /// 调度带 epoch/rev 护栏的后台元数据存在性刷新（`store.contains`，绝不进入串行秘密工作器，
    /// 绝不阻塞单线程 Tokio reactor）。
    fn schedule_background_presence_refresh(&self, missing_keys: Vec<CredentialKey>) {
        if missing_keys.is_empty() || self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        if !self.store.is_supported() {
            let mut cache = self.credential_presence.lock().unwrap();
            for key in missing_keys {
                let attr = key.attr_account();
                if cache.get(&attr).is_none() {
                    cache.record_authoritative(attr, CredentialPresence::Unknown);
                }
            }
            return;
        }
        let Some(handle) = tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| self.runtime_handle.clone())
        else {
            return;
        };
        let claimed = self
            .credential_presence
            .lock()
            .unwrap()
            .claim_background_refresh(missing_keys);
        if claimed.is_empty() {
            return;
        }
        let store = Arc::clone(&self.store);
        let presence = Arc::clone(&self.credential_presence);
        let shutting_down = Arc::clone(&self.shutting_down);
        handle.spawn_blocking(move || {
            for (key, captured_epoch, captured_rev, token) in claimed {
                let attr = key.attr_account();
                if shutting_down.load(Ordering::Acquire) {
                    presence.lock().unwrap().complete_background_refresh(
                        &attr,
                        captured_epoch,
                        captured_rev,
                        token,
                        None,
                    );
                    continue;
                }
                let state =
                    Self::presence_from_contains_presence_result(&store.contains_presence(&key));
                presence.lock().unwrap().complete_background_refresh(
                    &attr,
                    captured_epoch,
                    captured_rev,
                    token,
                    Some(state),
                );
            }
        });
    }

    /// 非秘密 profile 视图（严格只读内存缓存，绝不触发同步 Keychain IPC）。
    ///
    /// 缓存未命中时立即返回 `"unknown"` 并异步调度带 epoch/rev 护栏的后台元数据 `contains()`
    /// 刷新，确保 `getBootstrapSnapshot` / `listAccountProfiles` / `createAccount` 在单线程
    /// Tokio reactor 上永不阻塞。
    pub fn profiles_view(&self, include_archived: bool) -> Vec<ProfileView> {
        let (managed, legacy) = self.snapshot_profiles_for_view(include_archived);
        let mut missing_keys: Vec<CredentialKey> = Vec::new();
        let mut seen_attrs: HashSet<String> = HashSet::new();
        let mut views = Vec::with_capacity(managed.len() + legacy.len());
        // 纯内存快路径：若保险库已在当前会话解锁，直接对命中的键补齐 Saved（零 I/O、零 Keychain、零轮询）。
        let unlocked_vault_keys = self.store.authenticated_vault_keys();
        {
            let mut cache = self.credential_presence.lock().unwrap();
            let mut resolve_key = |key: &CredentialKey| -> String {
                let attr = key.attr_account();
                if let Some(state) = cache.get(&attr) {
                    if state == CredentialPresence::Unknown
                        && unlocked_vault_keys
                            .as_ref()
                            .is_some_and(|keys| keys.contains(&attr))
                    {
                        cache.record_authoritative(attr, CredentialPresence::Saved);
                        return CredentialPresence::Saved.as_str().to_string();
                    }
                    return state.as_str().to_string();
                }
                if unlocked_vault_keys
                    .as_ref()
                    .is_some_and(|keys| keys.contains(&attr))
                {
                    cache.record_authoritative(attr, CredentialPresence::Saved);
                    return CredentialPresence::Saved.as_str().to_string();
                }
                if seen_attrs.insert(attr) {
                    missing_keys.push(key.clone());
                }
                CredentialPresence::Unknown.as_str().to_string()
            };
            for (profile, runtime) in &managed {
                let (incoming_key, outgoing_key) = Self::profile_credential_keys(profile);
                let incoming_state = match incoming_key.as_ref() {
                    None => "missing".to_string(),
                    Some(key) => resolve_key(key),
                };
                let outgoing_state = outgoing_key.as_ref().map(&mut resolve_key);
                views.push(self.build_managed_view(
                    profile,
                    runtime.clone(),
                    incoming_state,
                    outgoing_state,
                ));
            }
        }
        self.schedule_background_presence_refresh(missing_keys);
        views.extend(legacy);
        views
    }

    /// 异步版非秘密 profile 视图：先释放 `self.state` 锁，若存在缓存未命中的凭据键则将
    /// 元数据 `store.contains`（不走串行秘密工作器）批量迁至 `spawn_blocking`，并带
    /// epoch/rev 护栏回写缓存。
    pub async fn profiles_view_async(&self, include_archived: bool) -> Vec<ProfileView> {
        let (managed, legacy) = self.snapshot_profiles_for_view(include_archived);

        let mut missing_keys: Vec<CredentialKey> = Vec::new();
        let mut seen_attrs: HashSet<String> = HashSet::new();
        let (captured_epoch, captured_revs) = {
            let cache = self.credential_presence.lock().unwrap();
            let mut revs = HashMap::new();
            for (profile, _) in &managed {
                let (incoming_key, outgoing_key) = Self::profile_credential_keys(profile);
                for key in incoming_key.into_iter().chain(outgoing_key) {
                    let attr = key.attr_account();
                    if cache.get(&attr).is_none() && seen_attrs.insert(attr.clone()) {
                        let rev = cache.entries.get(&attr).map_or(0, |entry| entry.rev);
                        revs.insert(attr, rev);
                        missing_keys.push(key);
                    }
                }
            }
            (cache.global_epoch, revs)
        };

        if !missing_keys.is_empty() {
            if !self.store.is_supported() {
                let mut cache = self.credential_presence.lock().unwrap();
                for key in missing_keys {
                    let attr = key.attr_account();
                    let rev = captured_revs.get(&attr).copied().unwrap_or(0);
                    let _ = cache.apply_if_fresh(
                        captured_epoch,
                        rev,
                        &attr,
                        CredentialPresence::Unknown,
                    );
                }
            } else {
                let store = self.store.clone();
                let probed = tokio::task::spawn_blocking(move || {
                    missing_keys
                        .into_iter()
                        .map(|key| {
                            let state = Self::presence_from_contains_presence_result(
                                &store.contains_presence(&key),
                            );
                            (key, state)
                        })
                        .collect::<Vec<_>>()
                })
                .await;
                if let Ok(probed) = probed {
                    let mut cache = self.credential_presence.lock().unwrap();
                    for (key, state) in probed {
                        let attr = key.attr_account();
                        let rev = captured_revs.get(&attr).copied().unwrap_or(0);
                        let _ = cache.apply_if_fresh(captured_epoch, rev, &attr, state);
                    }
                }
            }
        }

        let mut views = Vec::with_capacity(managed.len() + legacy.len());
        for (profile, runtime) in &managed {
            let (incoming_key, outgoing_key) = Self::profile_credential_keys(profile);
            let incoming_state = self.credential_state_from_cache(incoming_key.as_ref());
            let outgoing_state = outgoing_key
                .as_ref()
                .map(|key| self.credential_state_from_cache(Some(key)));
            views.push(self.build_managed_view(
                profile,
                runtime.clone(),
                incoming_state,
                outgoing_state,
            ));
        }
        views.extend(legacy);
        views
    }

    fn credential_state_from_cache(&self, key: Option<&CredentialKey>) -> String {
        let Some(key) = key else {
            return "missing".into();
        };
        let cache = self.credential_presence.lock().unwrap();
        cache
            .get(&key.attr_account())
            .unwrap_or(CredentialPresence::Unknown)
            .as_str()
            .to_string()
    }

    /// 组装受管 profile 视图（不持有 `self.state` 锁，也不执行任何网络或 Keychain IO）。
    fn build_managed_view(
        &self,
        profile: &AccountProfile,
        runtime: Option<crate::events::AccountStateInfo>,
        incoming_credential_state: String,
        separate_outgoing_credential_state: Option<String>,
    ) -> ProfileView {
        let incoming_view = match &profile.incoming {
            IncomingSettings::Imap { auth, .. } => {
                let (server, port, security, username, mailbox, idle, poll_secs) =
                    profile.incoming.imap().expect("Imap 变体已匹配");
                IncomingView {
                    kind: "imap",
                    server: server.to_string(),
                    port,
                    security: security.as_str().to_string(),
                    username: username.to_string(),
                    mailbox: mailbox.to_string(),
                    idle,
                    poll_secs,
                    provider: None,
                    auth: (*auth == AuthMethod::OAuth2).then(|| auth.as_str().to_string()),
                }
            }
            IncomingSettings::Plugin { provider, poll_secs } => IncomingView {
                kind: "plugin",
                server: String::new(),
                port: 0,
                security: String::new(),
                username: String::new(),
                mailbox: String::new(),
                idle: false,
                poll_secs: *poll_secs,
                provider: Some(provider.clone()),
                auth: None,
            },
        };
        let outgoing_view = profile.outgoing.as_ref().map(|outgoing| match outgoing {
            OutgoingSettings::Smtp { auth, .. } => {
                let (server, port, security, username, credential) =
                    outgoing.smtp().expect("Smtp 变体已匹配");
                (
                    OutgoingView {
                        kind: "smtp",
                        server: server.to_string(),
                        port,
                        security: security.as_str().to_string(),
                        username: username.to_string(),
                        credential: match credential {
                            CredentialSharing::Incoming => "incoming".to_string(),
                            CredentialSharing::Separate => "separate".to_string(),
                        },
                        provider: None,
                        auth: (*auth == AuthMethod::OAuth2).then(|| auth.as_str().to_string()),
                    },
                    matches!(credential, CredentialSharing::Separate),
                )
            }
            OutgoingSettings::Plugin { provider } => (
                OutgoingView {
                    kind: "plugin",
                    server: String::new(),
                    port: 0,
                    security: String::new(),
                    username: String::new(),
                    credential: String::new(),
                    provider: Some(provider.clone()),
                    auth: None,
                },
                false,
            ),
        });
        let credentials = CredentialsView {
            incoming: incoming_credential_state,
            outgoing: outgoing_view.as_ref().map(|(_, separate)| {
                if *separate {
                    separate_outgoing_credential_state
                        .clone()
                        .unwrap_or_else(|| "missing".to_string())
                } else {
                    "shared".to_string()
                }
            }),
        };
        let delegated_incoming = matches!(profile.incoming, IncomingSettings::Plugin { .. });
        let oauth_revoked = profile
            .oauth
            .as_ref()
            .is_some_and(|oauth_ref| {
                self.oauth
                    .is_reauth_required(&profile.id, oauth_ref.credential_generation)
            });
        let runtime_state = match (&runtime, profile.enabled) {
            (None, false) => RuntimeState::Disabled,
            // 委托账户没有凭据语义：无 runtime 信息时按离线展示而非缺凭据。
            (None, true) if delegated_incoming => RuntimeState::Error,
            (None, true) => RuntimeState::NeedsCredentials,
            (Some(_), true) if oauth_revoked => RuntimeState::NeedsCredentials,
            (Some(info), _) => match info.state {
                crate::events::AccountStateKind::Connecting => RuntimeState::Connecting,
                crate::events::AccountStateKind::Online => RuntimeState::Online,
                crate::events::AccountStateKind::Reconnecting => RuntimeState::Reconnecting,
                crate::events::AccountStateKind::Offline => {
                    if info.detail_code == Some(AccountDetailCode::OAuthReauthRequired)
                        || (!delegated_incoming && credentials.incoming == "missing")
                    {
                        RuntimeState::NeedsCredentials
                    } else {
                        RuntimeState::Error
                    }
                }
            },
        };
        ProfileView {
            id: profile.id.clone(),
            revision: profile.revision,
            display_name: profile.display_name.clone(),
            address: profile.address.clone(),
            enabled: profile.enabled,
            archived_at: profile.archived_at,
            source: "managed",
            editable: true,
            incoming: incoming_view,
            outgoing: outgoing_view.map(|(view, _)| view),
            oauth: profile.oauth.as_ref().map(|oauth_ref| OAuthProfileView {
                provider: oauth_ref.provider.clone(),
                client_id: oauth_ref.client_id.clone(),
                issuer: oauth_ref.issuer.clone(),
            }),
            credentials,
            runtime: RuntimeView::from_info(runtime_state.label(), runtime.as_ref()),
        }
    }

    // —— 探测 ——

    /// 委托方向的 provider 端到端探测（M4-05/M4-07，ADR-0021/0023）。draft
    /// 阶段尚无账户 id，因此 `account` 为空；更新既有账户时传真实 id，让有
    /// 持久绑定的 provider 在目录发布前拒绝不安全的重绑定。`address` 是 provider
    /// 定位远端邮箱所需的稳定地址，不能从 alias `from` 反推。
    async fn provider_probe(
        &self,
        provider_id: &str,
        account: &str,
        address: &str,
        direction: &str,
    ) -> ProbeOutcome {
        let outcome = |ok, detail: String| ProbeOutcome::provider_outcome(ok, detail);
        let Some(registry) = self.ctx.get::<crate::provider::ProviderRegistry>() else {
            return outcome(false, "provider 注册表未装配".into());
        };
        let Some(endpoint) = registry.endpoint_of(provider_id) else {
            return outcome(false, format!("provider {provider_id} 未注册"));
        };
        match endpoint
            .call(
                "transport/probe",
                serde_json::to_value(TransportProbeRequest {
                    account: account.to_owned(),
                    address: address.to_owned(),
                    direction: direction.to_owned(),
                })
                .expect("transport probe DTO is serializable"),
                crate::provider::probe_budget(),
            )
            .await
        {
            Ok(value) => match serde_json::from_value::<TransportProbeResponse>(value) {
                Ok(response) if response.stage == "provider" => {
                    outcome(response.ok, response.detail)
                }
                _ => outcome(false, "provider 探测应答无效".into()),
            },
            Err(crate::provider::ProviderCallError::Timeout) => {
                outcome(false, "provider 响应超时".into())
            }
            Err(crate::provider::ProviderCallError::Unavailable(detail)) => {
                outcome(false, format!("provider 不可用: {detail}"))
            }
            Err(crate::provider::ProviderCallError::Upstream { message, .. }) => {
                outcome(false, message)
            }
        }
    }

    /// 双侧并发探测；任一侧失败不影响另一侧结果。委托方向改走 provider。
    /// 注意：守护进程使用 current_thread 运行时，禁止 block_in_place，直接 await。
    async fn draft_probe_report(
        &self,
        account: &str,
        draft: &AccountDraft,
        incoming_secret: &[u8],
        outgoing_secret: Option<&[u8]>,
    ) -> ProbeReport {
        let proxy = self
            .ctx
            .get::<crate::proxy_preference::ProxyService>()
            .map(|p| {
                let mut defaults = maild_proxy::ProxyContextDefaults::mail();
                if !account.is_empty() {
                    defaults = defaults.with_account_id(account);
                }
                p.connector_with_context(defaults)
            });
        let outgoing_side = async {
            match &draft.outgoing {
                None => None,
                Some(OutgoingSettings::Plugin { provider }) => {
                    Some(
                        self.provider_probe(provider, account, &draft.address, "outgoing")
                            .await,
                    )
                }
                Some(outgoing @ OutgoingSettings::Smtp { .. }) => {
                    let (server, port, security, username, _sharing) =
                        outgoing.smtp().expect("Smtp 变体已匹配");
                    Some(
                        probe_outgoing_with_proxy(
                            OutgoingProbe {
                                server,
                                port,
                                security,
                                username,
                                secret: outgoing_secret,
                                auth: outgoing.auth().unwrap_or(AuthMethod::Password),
                            },
                            PROBE_DEADLINE,
                            proxy.as_ref(),
                        )
                        .await,
                    )
                }
            }
        };
        let incoming_side = async {
            match &draft.incoming {
                IncomingSettings::Imap { .. } => {
                    let (server, port, security, username, mailbox, idle, _) =
                        draft.incoming.imap().expect("Imap 变体已匹配");
                    probe_incoming_with_proxy(
                        IncomingProbe {
                            server,
                            port,
                            security,
                            username,
                            secret: incoming_secret,
                            mailbox,
                            idle,
                            auth: draft.incoming.auth().unwrap_or(AuthMethod::Password),
                        },
                        PROBE_DEADLINE,
                        proxy.as_ref(),
                    )
                    .await
                }
                IncomingSettings::Plugin { provider, .. } => {
                    self.provider_probe(provider, account, &draft.address, "incoming")
                        .await
                }
            }
        };
        let (incoming, outgoing) = tokio::join!(incoming_side, outgoing_side);
        ProbeReport { incoming, outgoing }
    }

    /// probeAccount：双侧分阶段探测，不保存任何状态。
    pub async fn probe_account(
        &self,
        draft: &AccountDraft,
        credentials: &AccountCredentials,
    ) -> Result<ProbeReport, ManagerError> {
        self.reject_if_shutting_down()?;
        self.validate_draft(draft, credentials)?;
        let _permit = self.acquire_permit().await?;
        let outgoing_secret = self.draft_outgoing_secret(draft, credentials)?;
        Ok(self
            .draft_probe_report("", draft, &credentials.incoming, outgoing_secret.as_deref())
            .await)
    }

    /// An existing provider binding must be probed under its real account identity. The revision
    /// is checked on both sides of the network wait; this method never publishes configuration.
    pub async fn probe_existing_account(
        &self, id: &str, expected_revision: u64,
        draft: &AccountDraft, credentials: &AccountCredentials,
    ) -> Result<ProbeReport, ManagerError> {
        self.reject_if_shutting_down()?;
        self.validate_draft(draft, credentials)?;
        let _permit = self.acquire_permit().await?;
        let check_revision = || {
            let profile = self.require_live_profile(id)?;
            if profile.revision != expected_revision { return Err(ManagerError::Conflict("探测期间账户版本已变化".into())); }
            Ok(())
        };
        check_revision()?;
        let outgoing_secret = self.draft_outgoing_secret(draft, credentials)?;
        let report = self.draft_probe_report(id, draft, &credentials.incoming, outgoing_secret.as_deref()).await;
        check_revision()?;
        Ok(report)
    }

    // —— OAuth2 授权流程与会话绑定 grant（PR 2） ——

    /// `oauthStart`：检查关停/平台凭据库/重授权主体绑定后启动专用回环回调授权流程。
    #[allow(clippy::too_many_arguments)]
    pub async fn start_oauth_flow(
        &self,
        session_id: u64,
        principal: Principal,
        provider: &str,
        account_id: Option<&str>,
        expected_revision: Option<u64>,
        email_hint: Option<&str>,
        client_id_override: Option<&str>,
    ) -> Result<OAuthStartOutcome, ManagerError> {
        self.reject_if_shutting_down()?;
        let (purpose, effective_override) = match (account_id, expected_revision) {
            (None, None) => (
                OAuthFlowPurpose::Create,
                client_id_override.map(str::to_string),
            ),
            (Some(id), Some(revision)) if !id.is_empty() && revision > 0 => {
                let profile = self.require_live_profile(id)?;
                if profile.revision != revision {
                    return Err(ManagerError::Conflict(format!(
                        "revision 期望 {revision}，实际 {}",
                        profile.revision
                    )));
                }
                let (expected_identity, inherited_client_id) = match &profile.oauth {
                    Some(existing) => {
                        if existing.provider != provider {
                            return Err(ManagerError::Invalid(format!(
                                "重授权服务商 {provider} 与账户既有服务商 {} 不一致",
                                existing.provider
                            )));
                        }
                        (
                            Some((existing.issuer.clone(), existing.subject.clone())),
                            Some(existing.client_id.clone()),
                        )
                    }
                    None => (None, None),
                };
                let effective = client_id_override
                    .map(str::to_string)
                    .or(inherited_client_id);
                (
                    OAuthFlowPurpose::Reauth {
                        account_id: id.to_string(),
                        expected_revision: revision,
                        expected_identity,
                    },
                    effective,
                )
            }
            _ => {
                return Err(ManagerError::Invalid(
                    "重授权已有账户须同时提供有效的 account_id 与 expected_revision".into(),
                ));
            }
        };

        self.oauth_flows
            .start_flow(
                session_id,
                principal,
                provider,
                purpose,
                email_hint,
                effective_override.as_deref(),
            )
            .await
            .map_err(oauth_flow_error_to_manager_error)
    }

    /// 校验携带 `oauth_grant_id` 的账户草稿：拒绝把密码混入 OAuth 侧、拒绝插件混用，
    /// 并强制按 provider 批准列表锁定 IMAP/SMTP 主机、端口与 TLS 模式。
    fn validate_oauth_draft(
        &self,
        draft: &AccountDraft,
        credentials: &AccountCredentials,
        oauth_ref: &OAuthAccountRef,
    ) -> Result<(), ManagerError> {
        let incoming_oauth = draft.incoming.auth() == Some(AuthMethod::OAuth2);
        let outgoing_oauth = draft
            .outgoing
            .as_ref()
            .and_then(OutgoingSettings::auth)
            == Some(AuthMethod::OAuth2);
        if !incoming_oauth && !outgoing_oauth {
            return Err(ManagerError::Invalid(
                "携带 oauth_grant_id 时至少一侧必须配置为 auth = \"oauth2\"".into(),
            ));
        }
        if incoming_oauth && !credentials.incoming.is_empty() {
            return Err(ManagerError::Invalid(
                "OAuth2 收信账户不接受密码凭据".into(),
            ));
        }
        if outgoing_oauth && credentials.outgoing.is_some() {
            return Err(ManagerError::Invalid(
                "OAuth2 发信账户不接受独立密码凭据".into(),
            ));
        }
        let delegated_incoming = matches!(draft.incoming, IncomingSettings::Plugin { .. });
        let candidate = AccountProfile {
            id: VALIDATION_ONLY_ID.into(),
            revision: 1,
            display_name: draft.display_name.clone(),
            address: draft.address.clone(),
            enabled: true,
            archived_at: None,
            incoming_credential_revision: if delegated_incoming || incoming_oauth {
                None
            } else {
                Some(1)
            },
            outgoing_credential_revision: None,
            oauth: Some(oauth_ref.clone()),
            incoming: draft.incoming.clone(),
            outgoing: draft.outgoing.clone(),
        };
        account_catalog::validate_profile_with_oauth_registry(&candidate, self.oauth.registry())
            .map_err(ManagerError::Invalid)?;
        if !delegated_incoming && !incoming_oauth {
            validate_secret(&credentials.incoming)?;
        }
        if let Some(outgoing) = &draft.outgoing {
            if !outgoing_oauth
                && matches!(outgoing.smtp(), Some((_, _, _, _, CredentialSharing::Separate)))
            {
                validate_secret(
                    credentials
                        .outgoing
                        .as_deref()
                        .ok_or_else(|| ManagerError::Invalid("separate 发信凭据缺失".into()))?,
                )?;
            }
        }
        Ok(())
    }

    /// 携带 OAuth2 令牌与 scope 的双侧并发探测：缺少某侧 scope 时直接给出结构化
    /// `oauth_scope_missing`，另一侧仍照常探测（便于 SMTP 被策略/权限拒绝时保存为仅收信）。
    #[allow(clippy::too_many_arguments)]
    async fn draft_probe_report_with_oauth(
        &self,
        account: &str,
        draft: &AccountDraft,
        provider_id: &str,
        access_token: &[u8],
        has_imap_scope: bool,
        has_smtp_scope: bool,
        credentials: &AccountCredentials,
    ) -> ProbeReport {
        let _ = provider_id;
        let proxy = self
            .ctx
            .get::<crate::proxy_preference::ProxyService>()
            .map(|p| {
                let mut defaults = maild_proxy::ProxyContextDefaults::mail();
                if !account.is_empty() {
                    defaults = defaults.with_account_id(account);
                }
                p.connector_with_context(defaults)
            });

        let incoming_side = async {
            match &draft.incoming {
                IncomingSettings::Imap { auth: AuthMethod::OAuth2, .. } => {
                    if !has_imap_scope {
                        return ProbeOutcome::fail_with_code(
                            ProbeStage::Auth,
                            AccountDetailCode::OAuthScopeMissing,
                            "OAuth2 授权缺少必需的 IMAP 邮件访问权限范围",
                        );
                    }
                    let (server, port, security, username, mailbox, idle, _) =
                        draft.incoming.imap().expect("Imap 变体已匹配");
                    probe_incoming_with_proxy(
                        IncomingProbe {
                            server,
                            port,
                            security,
                            username,
                            secret: access_token,
                            mailbox,
                            idle,
                            auth: AuthMethod::OAuth2,
                        },
                        PROBE_DEADLINE,
                        proxy.as_ref(),
                    )
                    .await
                }
                IncomingSettings::Imap { .. } => {
                    let (server, port, security, username, mailbox, idle, _) =
                        draft.incoming.imap().expect("Imap 变体已匹配");
                    probe_incoming_with_proxy(
                        IncomingProbe {
                            server,
                            port,
                            security,
                            username,
                            secret: &credentials.incoming,
                            mailbox,
                            idle,
                            auth: AuthMethod::Password,
                        },
                        PROBE_DEADLINE,
                        proxy.as_ref(),
                    )
                    .await
                }
                IncomingSettings::Plugin { provider, .. } => {
                    self.provider_probe(provider, account, &draft.address, "incoming")
                        .await
                }
            }
        };

        let outgoing_side = async {
            match &draft.outgoing {
                None => None,
                Some(OutgoingSettings::Plugin { provider }) => Some(
                    self.provider_probe(provider, account, &draft.address, "outgoing")
                        .await,
                ),
                Some(outgoing @ OutgoingSettings::Smtp { auth: AuthMethod::OAuth2, .. }) => {
                    if !has_smtp_scope {
                        return Some(ProbeOutcome::fail_with_code(
                            ProbeStage::Auth,
                            AccountDetailCode::OAuthScopeMissing,
                            "OAuth2 授权缺少 SMTP 发信权限范围（可保存为仅收信）",
                        ));
                    }
                    let (server, port, security, username, _) =
                        outgoing.smtp().expect("Smtp 变体已匹配");
                    Some(
                        probe_outgoing_with_proxy(
                            OutgoingProbe {
                                server,
                                port,
                                security,
                                username,
                                secret: Some(access_token),
                                auth: AuthMethod::OAuth2,
                            },
                            PROBE_DEADLINE,
                            proxy.as_ref(),
                        )
                        .await,
                    )
                }
                Some(outgoing @ OutgoingSettings::Smtp { .. }) => {
                    let (server, port, security, username, sharing) =
                        outgoing.smtp().expect("Smtp 变体已匹配");
                    let secret = match sharing {
                        CredentialSharing::Incoming => Some(credentials.incoming.as_slice()),
                        CredentialSharing::Separate => credentials.outgoing.as_deref(),
                    };
                    Some(
                        probe_outgoing_with_proxy(
                            OutgoingProbe {
                                server,
                                port,
                                security,
                                username,
                                secret,
                                auth: AuthMethod::Password,
                            },
                            PROBE_DEADLINE,
                            proxy.as_ref(),
                        )
                        .await,
                    )
                }
            }
        };

        let (incoming, outgoing) = tokio::join!(incoming_side, outgoing_side);
        ProbeReport { incoming, outgoing }
    }

    /// `probeAccount`（携带 `oauth_grant_id`）：**借用**句柄（不消费），验证批准端点与
    /// IMAP/SMTP `XOAUTH2` 连通性；IMAP 成功而 SMTP 被策略禁用时分别返回结构化结果。
    #[allow(clippy::too_many_arguments)]
    pub async fn probe_account_with_oauth(
        &self,
        session_id: u64,
        principal: &Principal,
        grant_id: &str,
        target_account: Option<(&str, u64)>,
        draft: &AccountDraft,
        credentials: &AccountCredentials,
    ) -> Result<ProbeReport, ManagerError> {
        self.reject_if_shutting_down()?;
        let borrowed = self
            .oauth_flows
            .borrow_grant(session_id, principal, grant_id, target_account)
            .map_err(oauth_flow_error_to_manager_error)?;
        let oauth_ref = borrowed.oauth_account_ref(1);
        self.validate_oauth_draft(draft, credentials, &oauth_ref)?;
        let spec = self
            .oauth
            .registry()
            .get(&borrowed.provider)
            .ok_or_else(|| ManagerError::Invalid(format!("不支持的 OAuth2 服务商: {}", borrowed.provider)))?;
        let has_imap_scope = borrowed.has_scope(spec.required_scope_for(OAuthMailScope::Imap));
        let has_smtp_scope = borrowed.has_scope(spec.required_scope_for(OAuthMailScope::Smtp));

        let _permit = self.acquire_permit().await?;
        let check_revision = || -> Result<(), ManagerError> {
            if let Some((id, expected_revision)) = target_account {
                let profile = self.require_live_profile(id)?;
                if profile.revision != expected_revision {
                    return Err(ManagerError::Conflict("探测期间账户版本已变化".into()));
                }
            }
            Ok(())
        };
        check_revision()?;
        let account_label = target_account.map(|(id, _)| id).unwrap_or("");
        let report = self
            .draft_probe_report_with_oauth(
                account_label,
                draft,
                &borrowed.provider,
                borrowed.access_token.as_bytes(),
                has_imap_scope,
                has_smtp_scope,
                credentials,
            )
            .await;
        check_revision()?;
        Ok(report)
    }

    /// `createAccount`（携带 `oauth_grant_id`）：原子认领句柄 → 校验批准端点 → 强制 probe →
    /// 写入 `OAuthRefresh` generation 1 → 原子发布 `accounts.toml` v3 → 挂载 runtime → 消费句柄。
    pub async fn create_account_with_oauth(
        &self,
        session_id: u64,
        principal: &Principal,
        grant_id: &str,
        draft: AccountDraft,
        credentials: AccountCredentials,
    ) -> Result<(AccountProfile, bool), ManagerError> {
        self.reject_if_shutting_down()?;
        let claimed = self
            .oauth_flows
            .claim_grant(session_id, principal, grant_id, None)
            .map_err(oauth_flow_error_to_manager_error)?;
        let oauth_ref = claimed.oauth_account_ref(1);
        self.validate_oauth_draft(&draft, &credentials, &oauth_ref)?;
        let spec = self
            .oauth
            .registry()
            .get(&claimed.provider)
            .ok_or_else(|| ManagerError::Invalid(format!("不支持的 OAuth2 服务商: {}", claimed.provider)))?;
        let has_imap_scope = claimed.has_scope(spec.required_scope_for(OAuthMailScope::Imap));
        let has_smtp_scope = claimed.has_scope(spec.required_scope_for(OAuthMailScope::Smtp));

        let _permit = self.acquire_permit().await?;
        let _serial = self.mutation_lock.lock().await;

        {
            let state = self.state.lock().unwrap();
            let unarchived = state
                .catalog
                .profiles
                .iter()
                .filter(|profile| profile.archived_at.is_none())
                .count();
            if unarchived >= account_catalog::MAX_UNARCHIVED_PROFILES {
                return Err(ManagerError::Conflict(format!(
                    "未归档账户已达上限 {}",
                    account_catalog::MAX_UNARCHIVED_PROFILES
                )));
            }
            ensure_plugin_mailbox_binding_available(
                &state.catalog,
                &draft.address,
                &draft.incoming,
                draft.outgoing.as_ref(),
                None,
            )?;
        }

        // 1. 强制探测（若 SMTP 被策略禁用，返回 ProbeFailed 并释放 claim，用户可改仅收信重试）。
        let report = self
            .draft_probe_report_with_oauth(
                "",
                &draft,
                &claimed.provider,
                claimed.access_token.as_bytes(),
                has_imap_scope,
                has_smtp_scope,
                &credentials,
            )
            .await;
        ensure_probe_ok(&report)?;

        // 2. 分配唯一账户 id 并 stage OAuthRefresh generation 1。
        let id = loop {
            let candidate = account_catalog::generate_account_id();
            let taken = {
                let state = self.state.lock().unwrap();
                state.catalog.profile(&candidate).is_some()
            };
            if !taken {
                break candidate;
            }
        };
        let incoming_oauth = draft.incoming.auth() == Some(AuthMethod::OAuth2);
        let outgoing_oauth = draft
            .outgoing
            .as_ref()
            .and_then(OutgoingSettings::auth)
            == Some(AuthMethod::OAuth2);

        let mut profile = AccountProfile {
            id: id.clone(),
            revision: 1,
            display_name: draft.display_name.clone(),
            address: draft.address.clone(),
            enabled: true,
            archived_at: None,
            incoming_credential_revision: if incoming_oauth { None } else { Some(1) },
            outgoing_credential_revision: None,
            oauth: Some(oauth_ref),
            incoming: draft.incoming.clone(),
            outgoing: draft.outgoing.clone(),
        };

        let mut staged: Vec<CredentialKey> = Vec::new();
        let oauth_key = CredentialKey::new(id.clone(), CredentialRole::OAuthRefresh, 1);
        self.stage_credential(&oauth_key, claimed.refresh_token.as_bytes(), &staged)
            .await?;
        staged.push(oauth_key);

        if !incoming_oauth {
            let key = CredentialKey::new(id.clone(), CredentialRole::Incoming, 1);
            self.stage_credential(&key, &credentials.incoming, &staged)
                .await?;
            staged.push(key);
        }
        if let Some(outgoing) = &draft.outgoing {
            if !outgoing_oauth
                && matches!(outgoing.smtp(), Some((_, _, _, _, CredentialSharing::Separate)))
            {
                let secret = credentials
                    .outgoing
                    .as_deref()
                    .ok_or_else(|| ManagerError::Invalid("separate 发信凭据缺失".into()))?;
                let key = CredentialKey::new(id.clone(), CredentialRole::Outgoing, 1);
                self.stage_credential(&key, secret, &staged).await?;
                staged.push(key);
                profile.outgoing_credential_revision = Some(1);
            }
        }

        // 3. 原子发布 accounts.toml v3（仅在确认 rename 未发生时清理 staged 凭据）。
        let previous_catalog = match self
            .publish_with(|catalog| catalog.profiles.push(profile.clone()))
            .await
        {
            Ok(previous) => previous,
            Err(pub_err) => {
                if !pub_err.disk_may_reference_staged {
                    self.delete_credentials_best_effort(&staged).await;
                }
                return Err(pub_err.error);
            }
        };

        // 4. 预热内存短期 access_token 并挂载 runtime；失败时仅在目录恢复明确成功后清理 staged 凭据。
        let account_lock = self.oauth.account_lock(&id);
        let _account_guard = account_lock.lock().await;
        self.oauth.seed_access_token_locked(
            &id,
            1,
            claimed.access_token.clone(),
            claimed.access_token_expires_at,
            claimed.granted_scopes.clone(),
        );
        if let Err(error) = self.mount_runtime(&profile) {
            self.oauth.clear_account_cache_locked(&id);
            if self.restore_catalog_confirmed(&previous_catalog).await {
                self.delete_credentials_best_effort(&staged).await;
            }
            return Err(error);
        }

        // 5. 全部提交成功后永久消费 grant 句柄并广播全局信箱失效。
        claimed.consume();
        emit_mailbox_changed(&self.ctx, "all", None, None);
        let active = profile.enabled;
        Ok((profile, active))
    }

    /// `updateAccount`（携带 `oauth_grant_id`）：原子认领句柄 → 账户互斥锁 → 校验 revision 与
    /// 主体绑定 → 强制 probe → stage 新 `credential_generation` → 原子发布 v3 →
    /// 清空旧缓存/撤权态并重挂载 runtime → 清理旧代号/旧密码 Keychain 项 → 消费句柄。
    #[allow(clippy::too_many_arguments)]
    pub async fn update_account_with_oauth(
        &self,
        session_id: u64,
        principal: &Principal,
        id: &str,
        expected_revision: u64,
        patch: AccountPatch,
        credentials: Option<AccountCredentials>,
        grant_id: &str,
    ) -> Result<ProfileView, ManagerError> {
        self.reject_if_shutting_down()?;
        let claimed = self
            .oauth_flows
            .claim_grant(session_id, principal, grant_id, Some((id, expected_revision)))
            .map_err(oauth_flow_error_to_manager_error)?;

        let _permit = self.acquire_permit().await?;
        let _serial = self.mutation_lock.lock().await;
        let account_lock = self.oauth.account_lock(id);
        let _account_guard = account_lock.lock().await;

        let current = {
            let state = self.state.lock().unwrap();
            let profile = state.catalog.profile(id).ok_or(ManagerError::NotFound)?;
            if profile.archived_at.is_some() {
                return Err(ManagerError::NotFound);
            }
            if profile.revision != expected_revision {
                return Err(ManagerError::Conflict(format!(
                    "revision 期望 {expected_revision}，实际 {}",
                    profile.revision
                )));
            }
            profile.clone()
        };

        // 纵深防御：既有 OAuth 账户重授权严禁静默换号（issuer + sub 必须精确一致）。
        if let Some(old_ref) = &current.oauth {
            if old_ref.provider != claimed.provider
                || old_ref.issuer != claimed.issuer
                || old_ref.subject != claimed.subject
            {
                return Err(ManagerError::Forbidden(
                    "OAuth2 重授权主体与当前账户不一致，已拒绝静默换号".into(),
                ));
            }
        }

        let mut next = current.clone();
        if let Some(display_name) = &patch.display_name {
            next.display_name = display_name.clone();
        }
        if let Some(address) = &patch.address {
            next.address = address.clone();
        }
        if let Some(incoming) = &patch.incoming {
            next.incoming = incoming.clone();
        }
        let mut replaced_keys: Vec<CredentialKey> = Vec::new();
        match &patch.outgoing {
            None => {}
            Some(None) => {
                if let Some(revision) = next.outgoing_credential_revision.take() {
                    replaced_keys.push(CredentialKey::new(
                        id.to_string(),
                        CredentialRole::Outgoing,
                        revision,
                    ));
                }
                next.outgoing = None;
            }
            Some(Some(outgoing)) => {
                if Some(outgoing) != next.outgoing.as_ref() {
                    if let Some(revision) = next.outgoing_credential_revision.take() {
                        replaced_keys.push(CredentialKey::new(
                            id.to_string(),
                            CredentialRole::Outgoing,
                            revision,
                        ));
                    }
                }
                next.outgoing = Some(outgoing.clone());
            }
        }

        let incoming_oauth = next.incoming.auth() == Some(AuthMethod::OAuth2);
        let outgoing_oauth = next
            .outgoing
            .as_ref()
            .and_then(OutgoingSettings::auth)
            == Some(AuthMethod::OAuth2);
        if !incoming_oauth && !outgoing_oauth {
            return Err(ManagerError::Invalid(
                "携带 oauth_grant_id 更新账户时至少一侧必须配置为 auth = \"oauth2\"".into(),
            ));
        }

        let creds = credentials.unwrap_or_default();
        if incoming_oauth && !creds.incoming.is_empty() {
            return Err(ManagerError::Invalid(
                "OAuth2 收信账户不接受密码凭据".into(),
            ));
        }
        if outgoing_oauth && creds.outgoing.is_some() {
            return Err(ManagerError::Invalid(
                "OAuth2 发信账户不接受独立密码凭据".into(),
            ));
        }

        // 若从旧密码账户迁移到 OAuth2，标记旧密码 Keychain 条目待发布后清理。
        if incoming_oauth {
            if let Some(old_rev) = next.incoming_credential_revision.take() {
                replaced_keys.push(CredentialKey::new(
                    id.to_string(),
                    CredentialRole::Incoming,
                    old_rev,
                ));
            }
        }
        if outgoing_oauth {
            if let Some(old_rev) = next.outgoing_credential_revision.take() {
                replaced_keys.push(CredentialKey::new(
                    id.to_string(),
                    CredentialRole::Outgoing,
                    old_rev,
                ));
            }
        }

        let next_generation = current
            .oauth
            .as_ref()
            .map(|o| o.credential_generation.saturating_add(1))
            .unwrap_or(1);
        if let Some(old_ref) = &current.oauth {
            replaced_keys.push(CredentialKey::new(
                id.to_string(),
                CredentialRole::OAuthRefresh,
                old_ref.credential_generation,
            ));
        }
        next.oauth = Some(claimed.oauth_account_ref(next_generation));

        account_catalog::validate_profile_with_oauth_registry(&next, self.oauth.registry())
            .map_err(ManagerError::Invalid)?;
        {
            let state = self.state.lock().unwrap();
            ensure_plugin_mailbox_binding_available(
                &state.catalog,
                &next.address,
                &next.incoming,
                next.outgoing.as_ref(),
                Some(id),
            )?;
        }

        let spec = self
            .oauth
            .registry()
            .get(&claimed.provider)
            .ok_or_else(|| ManagerError::Invalid(format!("不支持的 OAuth2 服务商: {}", claimed.provider)))?;
        let has_imap_scope = claimed.has_scope(spec.required_scope_for(OAuthMailScope::Imap));
        let has_smtp_scope = claimed.has_scope(spec.required_scope_for(OAuthMailScope::Smtp));

        // 1. 使用新授权令牌执行强制 probe。
        let draft = AccountDraft {
            display_name: next.display_name.clone(),
            address: next.address.clone(),
            incoming: next.incoming.clone(),
            outgoing: next.outgoing.clone(),
        };
        let report = self
            .draft_probe_report_with_oauth(
                id,
                &draft,
                &claimed.provider,
                claimed.access_token.as_bytes(),
                has_imap_scope,
                has_smtp_scope,
                &creds,
            )
            .await;
        ensure_probe_ok(&report)?;

        // 2. 先 stage 新 generation 的 OAuthRefresh Keychain 项（绝不先删后写）。
        let staged_key =
            CredentialKey::new(id.to_string(), CredentialRole::OAuthRefresh, next_generation);
        self.stage_credential(&staged_key, claimed.refresh_token.as_bytes(), &[])
            .await?;

        next.revision = current.revision + 1;

        // 3. 原子发布 accounts.toml v3；仅在确认 rename 未发生时删除 staged 项。
        let previous_catalog = match self
            .publish_with(|catalog| {
                if let Some(slot) = catalog.profile_mut(id) {
                    *slot = next.clone();
                }
            })
            .await
        {
            Ok(previous) => previous,
            Err(pub_err) => {
                if !pub_err.disk_may_reference_staged {
                    let _ = self.delete_credential_blocking(staged_key.clone()).await;
                }
                return Err(pub_err.error);
            }
        };

        // 4. 清空旧缓存与撤权标记、预热新 access_token 并重挂载 runtime。
        self.oauth.clear_account_cache_locked(id);
        self.oauth.seed_access_token_locked(
            id,
            next_generation,
            claimed.access_token.clone(),
            claimed.access_token_expires_at,
            claimed.granted_scopes.clone(),
        );
        if next.enabled {
            if let Some(old) = self.take_runtime(id) {
                Self::stop_runtime(old).await;
                self.accounts.remove(id);
            }
            if let Err(error) = self.mount_runtime(&next) {
                self.oauth.clear_account_cache_locked(id);
                if self.restore_catalog_confirmed(&previous_catalog).await {
                    let _ = self.delete_credential_blocking(staged_key).await;
                    let _ = self.mount_runtime(&current);
                }
                return Err(error);
            }
        }

        // 5. 全部成功后清理被替换的旧代号 / 旧密码 Keychain 项并消费 grant 句柄。
        self.delete_credentials_best_effort(&replaced_keys).await;
        claimed.consume();

        Ok(self
            .profiles_view_async(true)
            .await
            .into_iter()
            .find(|view| view.id == id)
            .expect("刚重授权更新的 profile 必然在视图中"))
    }

    /// 发信探测用的秘密：SMTP separate 取独立凭据，复用取收信凭据，
    /// 委托（plugin）方向无凭据。
    fn draft_outgoing_secret(
        &self,
        draft: &AccountDraft,
        credentials: &AccountCredentials,
    ) -> Result<Option<Vec<u8>>, ManagerError> {
        match &draft.outgoing {
            None => Ok(None),
            Some(outgoing) => match outgoing.smtp() {
                Some((_, _, _, _, sharing)) => Ok(Some(match sharing {
                    CredentialSharing::Incoming => credentials.incoming.clone(),
                    CredentialSharing::Separate => credentials
                        .outgoing
                        .clone()
                        .ok_or_else(|| ManagerError::Invalid("separate 发信凭据缺失".into()))?,
                })),
                // Plugin 委托：凭据不跨缝。
                None => Ok(None),
            },
        }
    }

    fn validate_draft(
        &self,
        draft: &AccountDraft,
        credentials: &AccountCredentials,
    ) -> Result<(), ManagerError> {
        let delegated_incoming = matches!(draft.incoming, IncomingSettings::Plugin { .. });
        let delegated_outgoing = matches!(
            &draft.outgoing,
            Some(OutgoingSettings::Plugin { .. })
        );
        // 委托方向不保留凭据引用，也不接受提交的秘密（凭据不跨缝）。
        if delegated_incoming && !credentials.incoming.is_empty() {
            return Err(ManagerError::Invalid("incoming 委托给插件时不接受凭据".into()));
        }
        if delegated_outgoing && credentials.outgoing.is_some() {
            return Err(ManagerError::Invalid("outgoing 委托给插件时不接受凭据".into()));
        }
        let candidate = AccountProfile {
            id: VALIDATION_ONLY_ID.into(),
            revision: 1,
            display_name: draft.display_name.clone(),
            address: draft.address.clone(),
            enabled: true,
            archived_at: None,
            incoming_credential_revision: if delegated_incoming { None } else { Some(1) },
            outgoing_credential_revision: None,
            oauth: None,
            incoming: draft.incoming.clone(),
            outgoing: draft.outgoing.clone(),
        };
        account_catalog::validate_profile_with_oauth_registry(&candidate, self.oauth.registry())
            .map_err(ManagerError::Invalid)?;
        if !delegated_incoming {
            validate_secret(&credentials.incoming)?;
        }
        if let Some(outgoing) = &draft.outgoing {
            if matches!(outgoing.smtp(), Some((_, _, _, _, CredentialSharing::Separate))) {
                validate_secret(
                    credentials
                        .outgoing
                        .as_deref()
                        .ok_or_else(|| ManagerError::Invalid("separate 发信凭据缺失".into()))?,
                )?;
            }
        }
        Ok(())
    }

    // —— create ——

    /// createAccount：校验 → 强制 probe → 写凭据 → 发布目录 → 启动 runtime。
    pub async fn create_account(
        &self,
        draft: AccountDraft,
        credentials: AccountCredentials,
    ) -> Result<(AccountProfile, bool), ManagerError> {
        self.reject_if_shutting_down()?;
        self.validate_draft(&draft, &credentials)?;
        let _permit = self.acquire_permit().await?;
        let _serial = self.mutation_lock.lock().await;

        {
            let state = self.state.lock().unwrap();
            let unarchived = state
                .catalog
                .profiles
                .iter()
                .filter(|profile| profile.archived_at.is_none())
                .count();
            if unarchived >= account_catalog::MAX_UNARCHIVED_PROFILES {
                return Err(ManagerError::Conflict(format!(
                    "未归档账户已达上限 {}",
                    account_catalog::MAX_UNARCHIVED_PROFILES
                )));
            }
            ensure_plugin_mailbox_binding_available(
                &state.catalog,
                &draft.address,
                &draft.incoming,
                draft.outgoing.as_ref(),
                None,
            )?;
        }

        // 1. 强制 probe（用提交的秘密直连，不落盘；委托方向走 provider）。
        let outgoing_secret = self.draft_outgoing_secret(&draft, &credentials)?;
        let report = self
            .draft_probe_report("", &draft, &credentials.incoming, outgoing_secret.as_deref())
            .await;
        ensure_probe_ok(&report)?;

        // 2. 组装 profile 并以 revision 1 写入凭据。
        let id = loop {
            let candidate = account_catalog::generate_account_id();
            let taken = {
                let state = self.state.lock().unwrap();
                state.catalog.profile(&candidate).is_some()
            };
            if !taken {
                break candidate;
            }
        };
        let delegated_incoming = matches!(draft.incoming, IncomingSettings::Plugin { .. });
        let mut profile = AccountProfile {
            id: id.clone(),
            revision: 1,
            display_name: draft.display_name.clone(),
            address: draft.address.clone(),
            enabled: true,
            archived_at: None,
            incoming_credential_revision: if delegated_incoming { None } else { Some(1) },
            outgoing_credential_revision: None,
            oauth: None,
            incoming: draft.incoming.clone(),
            outgoing: draft.outgoing.clone(),
        };
        let mut staged: Vec<CredentialKey> = Vec::new();
        if !delegated_incoming {
            let incoming_key = CredentialKey::new(id.clone(), CredentialRole::Incoming, 1);
            self.save_credential_blocking(incoming_key.clone(), credentials.incoming.clone())
                .await?;
            staged.push(incoming_key);
        }
        if let Some(outgoing) = &draft.outgoing {
            if matches!(outgoing.smtp(), Some((_, _, _, _, CredentialSharing::Separate))) {
                let secret = credentials
                    .outgoing
                    .as_deref()
                    .ok_or_else(|| ManagerError::Invalid("separate 发信凭据缺失".into()))?;
                let key = CredentialKey::new(id.clone(), CredentialRole::Outgoing, 1);
                if let Err(error) = self
                    .save_credential_blocking(key.clone(), secret.to_vec())
                    .await
                {
                    self.delete_credentials_best_effort(&staged).await;
                    return Err(error);
                }
                staged.push(key);
                profile.outgoing_credential_revision = Some(1);
            }
        }

        // 3. 原子发布目录；仅在确认 rename 未发生时清理 staged 凭据。
        let previous_catalog = match self
            .publish_with(|catalog| catalog.profiles.push(profile.clone()))
            .await
        {
            Ok(previous) => previous,
            Err(pub_err) => {
                if !pub_err.disk_may_reference_staged {
                    self.delete_credentials_best_effort(&staged).await;
                }
                return Err(pub_err.error);
            }
        };

        // 4. 启动 runtime；内部失败时仅在目录恢复明确成功后清理 staged 凭据。
        if let Err(error) = self.mount_runtime(&profile) {
            if self.restore_catalog_confirmed(&previous_catalog).await {
                self.delete_credentials_best_effort(&staged).await;
            }
            return Err(error);
        }
        emit_mailbox_changed(&self.ctx, "all", None, None);
        let active = profile.enabled;
        Ok((profile, active))
    }

    // —— update ——

    /// updateAccount：revision 冲突检查 → 按 patch 重组 → 必要时 probe →
    /// stage 新凭据 → 发布 → 重挂载 runtime → 成功后删除被替换的旧凭据。
    pub async fn update_account(
        &self,
        id: &str,
        expected_revision: u64,
        patch: AccountPatch,
        credentials: Option<AccountCredentials>,
    ) -> Result<ProfileView, ManagerError> {
        self.reject_if_shutting_down()?;
        let _permit = self.acquire_permit().await?;
        let _serial = self.mutation_lock.lock().await;

        let current = {
            let state = self.state.lock().unwrap();
            let profile = state.catalog.profile(id).ok_or(ManagerError::NotFound)?;
            if profile.archived_at.is_some() {
                return Err(ManagerError::NotFound);
            }
            if profile.revision != expected_revision {
                return Err(ManagerError::Conflict(format!(
                    "revision 期望 {expected_revision}，实际 {}",
                    profile.revision
                )));
            }
            profile.clone()
        };

        let mut next = current.clone();
        let address_changed = patch
            .address
            .as_ref()
            .is_some_and(|address| address != &current.address);
        if let Some(display_name) = &patch.display_name {
            next.display_name = display_name.clone();
        }
        if let Some(address) = &patch.address {
            next.address = address.clone();
        }
        let incoming_changed = match &patch.incoming {
            Some(incoming) => {
                let changed = *incoming != next.incoming;
                next.incoming = incoming.clone();
                changed
            }
            None => false,
        };
        let mut replaced_keys: Vec<CredentialKey> = Vec::new();
        let outgoing_changed = match &patch.outgoing {
            None => false,
            Some(None) => {
                if let Some(revision) = next.outgoing_credential_revision.take() {
                    replaced_keys.push(CredentialKey::new(
                        id.to_string(),
                        CredentialRole::Outgoing,
                        revision,
                    ));
                }
                next.outgoing = None;
                true
            }
            Some(Some(outgoing)) => {
                let changed = Some(outgoing) != next.outgoing.as_ref();
                if changed {
                    if let Some(revision) = next.outgoing_credential_revision.take() {
                        replaced_keys.push(CredentialKey::new(
                            id.to_string(),
                            CredentialRole::Outgoing,
                            revision,
                        ));
                    }
                }
                next.outgoing = Some(outgoing.clone());
                changed
            }
        };
        let new_incoming_secret = credentials
            .as_ref()
            .map(|credentials| !credentials.incoming.is_empty())
            .unwrap_or(false);
        let new_outgoing_secret = credentials
            .as_ref()
            .and_then(|credentials| credentials.outgoing.as_deref())
            .is_some();

        // 委托方向（ADR-0021）：不接受秘密；切换为委托时释放既有凭据引用。
        if matches!(next.incoming, IncomingSettings::Plugin { .. }) {
            if new_incoming_secret {
                return Err(ManagerError::Invalid(
                    "incoming 委托给插件时不接受凭据".into(),
                ));
            }
            if incoming_changed {
                if let Some(revision) = next.incoming_credential_revision.take() {
                    replaced_keys.push(CredentialKey::new(
                        id.to_string(),
                        CredentialRole::Incoming,
                        revision,
                    ));
                }
            }
        }
        if matches!(&next.outgoing, Some(OutgoingSettings::Plugin { .. })) {
            if new_outgoing_secret {
                return Err(ManagerError::Invalid(
                    "outgoing 委托给插件时不接受凭据".into(),
                ));
            }
            if outgoing_changed {
                if let Some(revision) = next.outgoing_credential_revision.take() {
                    replaced_keys.push(CredentialKey::new(
                        id.to_string(),
                        CredentialRole::Outgoing,
                        revision,
                    ));
                }
            }
        }

        account_catalog::validate_profile_with_oauth_registry(&next, self.oauth.registry())
            .map_err(ManagerError::Invalid)?;
        {
            let state = self.state.lock().unwrap();
            ensure_plugin_mailbox_binding_available(
                &state.catalog,
                &next.address,
                &next.incoming,
                next.outgoing.as_ref(),
                Some(id),
            )?;
        }
        if let Some(credentials) = &credentials {
            if new_incoming_secret {
                validate_secret(&credentials.incoming)?;
            }
            if new_outgoing_secret {
                validate_secret(credentials.outgoing.as_deref().unwrap_or_default())?;
            }
        }

        // API provider 用规范 address 定位远端 mailbox；它变化时必须重新 probe。
        // incoming provider 的轮询 spec 也持有 address，因此复用既有重挂载事务，
        // 避免目录已更新、runtime 仍轮询旧邮箱的分裂状态。
        let provider_address_changed = address_changed
            && (matches!(next.incoming, IncomingSettings::Plugin { .. })
                || matches!(&next.outgoing, Some(OutgoingSettings::Plugin { .. })));
        let connection_changed = incoming_changed
            || outgoing_changed
            || new_incoming_secret
            || new_outgoing_secret
            || provider_address_changed;

        // 需要时 probe：endpoint、用户名或秘密变化才强制；纯展示字段编辑不打扰服务器。
        if connection_changed {
            let (incoming_secret, outgoing_secret) = self
                .effective_probe_secrets(&next, credentials.as_ref())
                .await?;
            let draft = AccountDraft {
                display_name: next.display_name.clone(),
                address: next.address.clone(),
                incoming: next.incoming.clone(),
                outgoing: next.outgoing.clone(),
            };
            let report =
                self.draft_probe_report(
                    id,
                    &draft,
                    &incoming_secret,
                    outgoing_secret.as_deref(),
                )
                .await;
            ensure_probe_ok(&report)?;
        }

        // stage 新凭据（revision 单调递增）。
        let mut staged: Vec<CredentialKey> = Vec::new();
        if new_incoming_secret {
            let revision = next.incoming_credential_revision.unwrap_or(0) + 1;
            let key = CredentialKey::new(id.to_string(), CredentialRole::Incoming, revision);
            let secret = credentials.as_ref().unwrap().incoming.clone();
            self.stage_credential(&key, &secret, &staged).await?;
            staged.push(key);
            next.incoming_credential_revision = Some(revision);
        }
        if let Some(outgoing) = &next.outgoing {
            if matches!(outgoing.smtp(), Some((_, _, _, _, CredentialSharing::Separate)))
                && new_outgoing_secret
            {
                let revision = next.outgoing_credential_revision.unwrap_or(0) + 1;
                let key = CredentialKey::new(id.to_string(), CredentialRole::Outgoing, revision);
                let secret = credentials
                    .as_ref()
                    .unwrap()
                    .outgoing
                    .clone()
                    .ok_or_else(|| ManagerError::Invalid("separate 发信凭据缺失".into()))?;
                self.stage_credential(&key, &secret, &staged).await?;
                staged.push(key);
                next.outgoing_credential_revision = Some(revision);
            }
        }
        // 复用收件密码的 outgoing 不保留独立 revision 引用。
        if let Some(outgoing) = &next.outgoing {
            if matches!(outgoing.smtp(), Some((_, _, _, _, CredentialSharing::Incoming))) {
                next.outgoing_credential_revision = None;
            }
        }

        next.revision = current.revision + 1;

        // 发布目录；仅在确认 rename 未发生时清理 staged 并保持旧文件/旧运行时。
        let previous_catalog = match self
            .publish_with(|catalog| {
                if let Some(slot) = catalog.profile_mut(id) {
                    *slot = next.clone();
                }
            })
            .await
        {
            Ok(previous) => previous,
            Err(pub_err) => {
                if !pub_err.disk_may_reference_staged {
                    self.delete_credentials_best_effort(&staged).await;
                }
                return Err(pub_err.error);
            }
        };

        // 重挂载 runtime：endpoint/username/secret 变化必须先停止旧 realm 再挂新 realm，
        // 避免两个 IDLE 连接并存。
        if connection_changed && next.enabled {
            if let Some(old) = self.take_runtime(id) {
                Self::stop_runtime(old).await;
                self.accounts.remove(id);
            }
            if let Err(error) = self.mount_runtime(&next) {
                // 运行时构造失败：仅在磁盘目录明确恢复到 previous 后再清理 staged 凭据。
                if self.restore_catalog_confirmed(&previous_catalog).await {
                    self.delete_credentials_best_effort(&staged).await;
                    let restored = current.clone();
                    let _ = self.mount_runtime(&restored);
                }
                return Err(error);
            }
        }

        // 成功后删除被替换的旧 revision。
        self.delete_credentials_best_effort(&replaced_keys).await;

        Ok(self
            .profiles_view_async(true)
            .await
            .into_iter()
            .find(|view| view.id == id)
            .expect("刚更新的 profile 必然在视图中"))
    }

    async fn effective_probe_secrets(
        &self,
        next: &AccountProfile,
        credentials: Option<&AccountCredentials>,
    ) -> Result<(Vec<u8>, Option<Vec<u8>>), ManagerError> {
        let incoming_secret = match &next.incoming {
            // 委托方向无凭据语义：探测秘密留空（provider 探测不使用它）。
            IncomingSettings::Plugin { .. } => Vec::new(),
            IncomingSettings::Imap { auth: AuthMethod::OAuth2, .. } => {
                let oauth_ref = next
                    .oauth
                    .as_ref()
                    .ok_or_else(|| ManagerError::Invalid("OAuth2 账户缺少 oauth 凭据引用".into()))?;
                // 显式探测是用户主动操作，清除此前的钥匙串取消/拒绝挂起位。
                self.oauth.clear_credential_halt(&next.id);
                self.oauth
                    .get_access_token(&next.id, oauth_ref, OAuthMailScope::Imap)
                    .await
                    .map_err(oauth_error_to_manager_error)?
                    .as_bytes()
                    .to_vec()
            }
            IncomingSettings::Imap { .. } => match credentials {
                Some(credentials) if !credentials.incoming.is_empty() => {
                    credentials.incoming.clone()
                }
                _ => {
                    let revision = next
                        .incoming_credential_revision
                        .ok_or_else(|| ManagerError::Invalid("账户缺少收信凭据引用".into()))?;
                    // 显式编辑/重探测密码账户是用户主动操作，清除进程级 KEK 粘性失败态。
                    self.store.user_retry();
                    self.load_credential_blocking(CredentialKey::new(
                        next.id.clone(),
                        CredentialRole::Incoming,
                        revision,
                    ))
                    .await?
                    .expose()
                    .to_vec()
                }
            },
        };
        let outgoing_secret = match &next.outgoing {
            None => None,
            // 委托方向无凭据。
            Some(OutgoingSettings::Plugin { .. }) => None,
            Some(OutgoingSettings::Smtp { auth: AuthMethod::OAuth2, .. }) => {
                let oauth_ref = next
                    .oauth
                    .as_ref()
                    .ok_or_else(|| ManagerError::Invalid("OAuth2 账户缺少 oauth 凭据引用".into()))?;
                self.oauth.clear_credential_halt(&next.id);
                Some(
                    self.oauth
                        .get_access_token(&next.id, oauth_ref, OAuthMailScope::Smtp)
                        .await
                        .map_err(oauth_error_to_manager_error)?
                        .as_bytes()
                        .to_vec(),
                )
            }
            Some(outgoing) => match outgoing.smtp().expect("Smtp 变体已匹配").4 {
                CredentialSharing::Incoming => Some(incoming_secret.clone()),
                CredentialSharing::Separate => match credentials {
                    Some(credentials) if !credentials.outgoing.as_deref().unwrap_or_default().is_empty() => {
                        credentials.outgoing.clone()
                    }
                    _ => match next.outgoing_credential_revision {
                        Some(revision) => {
                            self.store.user_retry();
                            Some(
                                self.load_credential_blocking(CredentialKey::new(
                                    next.id.clone(),
                                    CredentialRole::Outgoing,
                                    revision,
                                ))
                                .await?
                                .expose()
                                .to_vec(),
                            )
                        }
                        None => None,
                    },
                },
            },
        };
        Ok((incoming_secret, outgoing_secret))
    }

    async fn stage_credential(
        &self,
        key: &CredentialKey,
        secret: &[u8],
        staged: &[CredentialKey],
    ) -> Result<(), ManagerError> {
        if let Err(error) = self
            .save_credential_blocking(key.clone(), secret.to_vec())
            .await
        {
            self.delete_credentials_best_effort(staged).await;
            return Err(error);
        }
        Ok(())
    }

    // —— enable / disable ——

    /// setAccountEnabled：enable 挂载 runtime；disable 先停 realm 再发布最终状态。
    pub async fn set_account_enabled(
        &self,
        id: &str,
        expected_revision: u64,
        enabled: bool,
    ) -> Result<ProfileView, ManagerError> {
        self.reject_if_shutting_down()?;
        let _permit = self.acquire_permit().await?;
        let _serial = self.mutation_lock.lock().await;

        let current = {
            let state = self.state.lock().unwrap();
            let profile = state.catalog.profile(id).ok_or(ManagerError::NotFound)?;
            if profile.archived_at.is_some() {
                return Err(ManagerError::NotFound);
            }
            if profile.revision != expected_revision {
                return Err(ManagerError::Conflict(format!(
                    "revision 期望 {expected_revision}，实际 {}",
                    profile.revision
                )));
            }
            profile.clone()
        };
        if current.enabled == enabled {
            return Ok(self
                .profiles_view_async(true)
                .await
                .into_iter()
                .find(|view| view.id == id)
                .expect("存在的 profile 必然在视图中"));
        }

        let mut next = current.clone();
        next.enabled = enabled;
        next.revision = current.revision + 1;

        let previous_catalog = self
            .publish_with(|catalog| {
                if let Some(slot) = catalog.profile_mut(id) {
                    *slot = next.clone();
                }
            })
            .await
            .map_err(|pub_err| pub_err.error)?;

        if enabled {
            self.store.user_retry();
            self.oauth.clear_credential_halt(id);
            if let Err(error) = self.mount_runtime(&next) {
                let _ = self.restore_catalog_confirmed(&previous_catalog).await;
                return Err(error);
            }
        } else {
            self.startup_gate.mark_settled(id);
            if let Some(runtime) = self.take_runtime(id) {
                Self::stop_runtime(runtime).await;
                self.accounts.remove(id);
            }
        }

        emit_mailbox_changed(&self.ctx, "all", None, None);

        Ok(self
            .profiles_view_async(true)
            .await
            .into_iter()
            .find(|view| view.id == id)
            .expect("刚更新的 profile 必然在视图中"))
    }

    /// 重授权 / 更换 client 或 provider 时的原子 OAuth2 凭据代号轮换：
    /// 共享账户级异步互斥锁（与后台刷新和删除串行）→ 先 stage 新代号 RT → 原子发布 catalog →
    /// 清空旧缓存/撤权标记并重挂载 runtime → 最后清理旧代号 Keychain 项。
    pub async fn rotate_oauth_credential(
        &self,
        id: &str,
        expected_revision: u64,
        new_oauth: OAuthAccountRef,
        refresh_token: &[u8],
    ) -> Result<ProfileView, ManagerError> {
        self.reject_if_shutting_down()?;
        let _permit = self.acquire_permit().await?;
        let _serial = self.mutation_lock.lock().await;
        let account_lock = self.oauth.account_lock(id);
        let _account_guard = account_lock.lock().await;

        let current = {
            let state = self.state.lock().unwrap();
            let profile = state.catalog.profile(id).ok_or(ManagerError::NotFound)?;
            if profile.archived_at.is_some() {
                return Err(ManagerError::NotFound);
            }
            if profile.revision != expected_revision {
                return Err(ManagerError::Conflict(format!(
                    "revision 期望 {expected_revision}，实际 {}",
                    profile.revision
                )));
            }
            profile.clone()
        };

        let old_oauth = current.oauth.clone();
        let next_generation = old_oauth
            .as_ref()
            .map(|o| o.credential_generation.saturating_add(1))
            .unwrap_or(1)
            .max(new_oauth.credential_generation);

        let mut next = current.clone();
        next.oauth = Some(OAuthAccountRef {
            credential_generation: next_generation,
            ..new_oauth
        });
        next.revision = current.revision + 1;
        account_catalog::validate_profile_with_oauth_registry(&next, self.oauth.registry())
            .map_err(ManagerError::Invalid)?;

        // 1. 先 stage 新 generation 的 refresh_token（绝不删旧再写）。
        let staged_key =
            CredentialKey::new(id.to_string(), CredentialRole::OAuthRefresh, next_generation);
        self.stage_credential(&staged_key, refresh_token, &[])
            .await?;

        // 2. 原子发布目录；仅在确认 rename 未发生时清理 staged 项。
        let previous_catalog = match self
            .publish_with(|catalog| {
                if let Some(slot) = catalog.profile_mut(id) {
                    *slot = next.clone();
                }
            })
            .await
        {
            Ok(previous) => previous,
            Err(pub_err) => {
                if !pub_err.disk_may_reference_staged {
                    let _ = self.delete_credential_blocking(staged_key.clone()).await;
                }
                return Err(pub_err.error);
            }
        };

        // 3. 清除旧内存缓存与撤权状态，重挂载 runtime 恢复收信。
        self.oauth.clear_account_cache_locked(id);
        if next.enabled {
            if let Some(old) = self.take_runtime(id) {
                Self::stop_runtime(old).await;
                self.accounts.remove(id);
            }
            if let Err(error) = self.mount_runtime(&next) {
                if self.restore_catalog_confirmed(&previous_catalog).await {
                    let _ = self.delete_credential_blocking(staged_key).await;
                    let _ = self.mount_runtime(&current);
                }
                return Err(error);
            }
        }

        // 4. 目录发布与重挂载均成功后清理旧代号 Keychain 项。
        if let Some(old_ref) = old_oauth {
            if old_ref.credential_generation != next_generation {
                let old_key = CredentialKey::new(
                    id.to_string(),
                    CredentialRole::OAuthRefresh,
                    old_ref.credential_generation,
                );
                let _ = self.delete_credential_blocking(old_key).await;
            }
        }

        Ok(self
            .profiles_view_async(true)
            .await
            .into_iter()
            .find(|view| view.id == id)
            .expect("刚重授权的 profile 必然在视图中"))
    }

    // —— remove（软归档） ——

    /// removeAccount：停运行时 → 删凭据 → 归档发布。本地邮件一律保留。
    pub async fn remove_account(
        &self,
        id: &str,
        expected_revision: u64,
    ) -> Result<RemoveOutcome, ManagerError> {
        self.reject_if_shutting_down()?;
        let _permit = self.acquire_permit().await?;
        let _serial = self.mutation_lock.lock().await;
        // 与 OAuth 后台刷新/重授权共用同一账户级异步互斥锁，防止在途刷新复活已删 Keychain 项。
        let account_lock = self.oauth.account_lock(id);
        let _account_guard = account_lock.lock().await;

        let current = {
            let state = self.state.lock().unwrap();
            let profile = state.catalog.profile(id).ok_or(ManagerError::NotFound)?;
            profile.clone()
        };

        // 若上一次调用已发布归档、但地址 DELETE 因瞬时 SQLite 错误失败，
        // 或进程恰好在二者之间退出，允许后续 remove 重试完成级联；
        // 没有残留时仍保持 NotFound 契约。归档记录已经不可再变更，
        // 因而这里不以旧 expected_revision 阻断幂等清理。
        if current.archived_at.is_some() {
            if let Some(store) = self.ctx.get::<crate::store::Store>() {
                let removed = store.delete_addresses_for_account(id).map_err(|error| {
                    ManagerError::Internal(format!("归档账户地址重试清理失败: {error}"))
                })?;
                if removed > 0 {
                    eprintln!(
                        "[maild/accounts] 归档账户地址重试清理 account={} removed={removed}",
                        id
                    );
                    return Ok(RemoveOutcome {
                        archived: true,
                        // 归档记录已清空 credential revision，无法证明首次调用
                        // 在发布前是否已成功删除 Keychain item；保守报告 false。
                        credentials_deleted: false,
                        messages_retained: true,
                    });
                }
            }
            return Err(ManagerError::NotFound);
        }

        if current.revision != expected_revision {
            return Err(ManagerError::Conflict(format!(
                "revision 期望 {expected_revision}，实际 {}",
                current.revision
            )));
        }

        self.startup_gate.mark_settled(id);
        if let Some(runtime) = self.take_runtime(id) {
            Self::stop_runtime(runtime).await;
            self.accounts.remove(id);
        }

        let mut deleted = true;
        if let Some(revision) = current.incoming_credential_revision {
            deleted &= self
                .delete_credential_blocking(CredentialKey::new(
                    id.to_string(),
                    CredentialRole::Incoming,
                    revision,
                ))
                .await
                .unwrap_or(false);
        }
        if let Some(revision) = current.outgoing_credential_revision {
            deleted &= self
                .delete_credential_blocking(CredentialKey::new(
                    id.to_string(),
                    CredentialRole::Outgoing,
                    revision,
                ))
                .await
                .unwrap_or(false);
        }
        if let Some(oauth_ref) = &current.oauth {
            deleted &= self
                .delete_credential_blocking(CredentialKey::new(
                    id.to_string(),
                    CredentialRole::OAuthRefresh,
                    oauth_ref.credential_generation,
                ))
                .await
                .unwrap_or(false);
        }
        self.oauth.clear_account_cache_locked(id);

        let mut next = current.clone();
        next.enabled = false;
        next.archived_at = Some(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0),
        );
        next.incoming_credential_revision = None;
        next.outgoing_credential_revision = None;
        next.oauth = None;
        next.revision = current.revision + 1;

        self.publish_with(|catalog| {
            if let Some(slot) = catalog.profile_mut(id) {
                *slot = next;
            }
        })
        .await
        .map_err(|pub_err| pub_err.error)?;

        // 地址是账户的从属资源；邮件 recipient 只是历史文本，不随账户删除。
        // 目录发布后清理，避免发布失败时先丢地址。Store 未装配意味着本进程
        // 不存在地址层数据（精简测试上下文兼容）。
        if let Some(store) = self.ctx.get::<crate::store::Store>() {
            let removed = match store.delete_addresses_for_account(id) {
                Ok(removed) => removed,
                Err(error) => {
                    emit_mailbox_changed(&self.ctx, "all", None, None);
                    return Err(ManagerError::Internal(format!("账户地址清理失败: {error}")));
                }
            };
            eprintln!(
                "[maild/accounts] 账户地址清理 account={} removed={removed}",
                id
            );
        }

        emit_mailbox_changed(&self.ctx, "all", None, None);

        Ok(RemoveOutcome {
            archived: true,
            credentials_deleted: deleted,
            messages_retained: true,
        })
    }

    // —— per-account 发信 ——

    /// sendFromAccount：从 profile 固定选择发件地址、SMTP endpoint 和凭据，
    /// 不允许请求伪造 From。无 outgoing 或已停用的账户拒绝发信。
    pub async fn send_from_account(
        &self,
        account: &str,
        to: &str,
        subject: &str,
        body: &str,
    ) -> Result<(), ManagerError> {
        self.send_from_account_with_address(account, to, subject, body, None)
            .await
    }

    /// ADR-0022 additive 入口：在既有账户发信语义上选择一个 active 别名。
    pub async fn send_from_account_with_address(
        &self,
        account: &str,
        to: &str,
        subject: &str,
        body: &str,
        from_address: Option<&str>,
    ) -> Result<(), ManagerError> {
        self.reject_if_shutting_down()?;
        let _permit = self.acquire_permit().await?;

        let profile = {
            let state = self.state.lock().unwrap();
            let profile = state
                .catalog
                .profile(account)
                .ok_or(ManagerError::NotFound)?;
            if profile.archived_at.is_some() {
                return Err(ManagerError::NotFound);
            }
            profile.clone()
        };
        if !profile.enabled {
            return Err(ManagerError::Invalid("账户已停用，不能发信".into()));
        }
        // ADR-0022：可选别名发信。只重写 From——凭据、连接、规则语义、
        // 审计纪律全部沿用父账户，不可能绕过任何账户级纪律。
        let sender = self.resolve_send_from(&profile, from_address)?;
        let outgoing = profile
            .outgoing
            .clone()
            .ok_or_else(|| ManagerError::Invalid("账户未配置发信（SMTP）".into()))?;

        // 委托发信（M4-05，ADR-0021）：反向调用 provider；凭据不跨缝，
        // from 为 profile.address 或经校验的别名。永不静默回退内置 SMTP。
        if let OutgoingSettings::Plugin { provider } = &outgoing {
            crate::transport::validate_message(&sender, to, subject, body)
                .map_err(ManagerError::Invalid)?;
            return self
                .send_via_provider(&profile, provider, &sender, to, subject, body)
                .await;
        }

        crate::transport::validate_message(&sender, to, subject, body)
            .map_err(ManagerError::Invalid)?;

        let config = self.resolve_smtp_transport_config(&profile, &outgoing).await?;
        crate::transport::Transport::from_config_with_proxy_and_account(
            config,
            self.ctx.get::<crate::proxy_preference::ProxyService>(),
            Some(profile.id.clone()),
        )
        .send(&sender, to, subject, body)
        .await
        .map_err(|error| ManagerError::Internal(format!("发送失败: {error}")))
    }

    /// 富消息发信（ADR-0028）。`draft` 的 `from` 与 `message_id` 由这里覆盖——
    /// 发件地址要经过别名校验，`Message-ID` 的域名必须与最终 From 一致。
    ///
    /// 返回**投递出去的那一份报文**，调用方用它归档到已发送。
    pub async fn send_message_from_account(
        &self,
        account: &str,
        draft: &crate::compose::OutgoingMessage,
        from_address: Option<&str>,
    ) -> Result<String, ManagerError> {
        self.reject_if_shutting_down()?;
        let _permit = self.acquire_send_permit(account).await?;

        let profile = {
            let state = self.state.lock().unwrap();
            let profile = state
                .catalog
                .profile(account)
                .ok_or(ManagerError::NotFound)?;
            if profile.archived_at.is_some() {
                return Err(ManagerError::NotFound);
            }
            profile.clone()
        };
        if !profile.enabled {
            return Err(ManagerError::Invalid("账户已停用，不能发信".into()));
        }
        let sender = self.resolve_send_from(&profile, from_address)?;
        let outgoing = profile
            .outgoing
            .clone()
            .ok_or_else(|| ManagerError::Invalid("账户未配置发信（SMTP）".into()))?;

        let mut message = draft.clone();
        message.from = sender.clone();
        message.message_id = crate::compose::new_message_id(&sender, message.date_unix);

        if let OutgoingSettings::Plugin { provider } = &outgoing {
            // ADR-0028 决策 10：委托合同是纯文本单收件人。明确拒绝，不静默降级。
            if message.to.len() != 1
                || !message.cc.is_empty()
                || !message.bcc.is_empty()
                || !message.body_html.is_empty()
                || !message.attachments.is_empty()
            {
                return Err(ManagerError::Invalid(
                    "委托 provider 的发信合同只支持单收件人纯文本（不支持 Cc/Bcc/HTML/附件）"
                        .into(),
                ));
            }
            let to = message.to[0].clone();
            crate::transport::validate_message(&sender, &to, &message.subject, &message.body)
                .map_err(ManagerError::Invalid)?;
            self.send_via_provider(&profile, provider, &sender, &to, &message.subject, &message.body)
                .await?;
            return Ok(crate::compose::assemble(&message));
        }

        let config = self.resolve_smtp_transport_config(&profile, &outgoing).await?;
        crate::transport::Transport::from_config_with_proxy_and_account(
            config,
            self.ctx.get::<crate::proxy_preference::ProxyService>(),
            Some(profile.id.clone()),
        )
        .send_message_checked(&message)
        .await
        .map_err(ManagerError::Delivery)
    }

    /// 普通发信与富消息发信共用的 SMTP 配置与凭据解析入口：
    /// OAuth2 账户先校验批准端点锁定，再经单飞令牌服务获取短期 `access_token`（已撤权则零网络立即拒绝）。
    async fn resolve_smtp_transport_config(
        &self,
        profile: &AccountProfile,
        outgoing: &OutgoingSettings,
    ) -> Result<TransportConfig, ManagerError> {
        let (server, port, security, username, sharing) =
            outgoing.smtp().expect("Smtp 变体已匹配");
        let auth = outgoing.auth().unwrap_or(AuthMethod::Password);
        let password = match auth {
            AuthMethod::Password => {
                // 显式发信是用户主动动作，解除此前的进程级 KEK 粘性失败态。
                self.store.user_retry();
                let secret_bytes = self.outgoing_secret(profile, sharing).await?;
                String::from_utf8(secret_bytes)
                    .map_err(|_| ManagerError::Invalid("发信密码不是有效的 UTF-8 文本".into()))?
            }
            AuthMethod::OAuth2 => {
                let oauth_ref = profile
                    .oauth
                    .as_ref()
                    .ok_or_else(|| ManagerError::Invalid("OAuth2 账户缺少 oauth 凭据引用".into()))?;
                validate_oauth_account_binding(
                    self.oauth.registry(),
                    oauth_ref,
                    &profile.incoming,
                    Some(outgoing),
                )
                .map_err(ManagerError::Invalid)?;
                self.wait_sweep_complete().await;
                // 显式发信是用户主动动作，解除此前的钥匙串取消/拒绝自动重试挂起位。
                self.oauth.clear_credential_halt(&profile.id);
                let token = self
                    .oauth
                    .get_access_token(&profile.id, oauth_ref, OAuthMailScope::Smtp)
                    .await
                    .map_err(oauth_error_to_manager_error)?;
                token.to_string()
            }
        };
        Ok(TransportConfig {
            server: server.to_string(),
            port,
            username: username.to_string(),
            password,
            tls: security.as_str().to_string(),
            accept_invalid_certs: false,
            auth,
        })
    }

    async fn outgoing_secret(
        &self,
        profile: &AccountProfile,
        sharing: CredentialSharing,
    ) -> Result<Vec<u8>, ManagerError> {
        self.wait_sweep_complete().await;
        let (role, revision) = match sharing {
            CredentialSharing::Incoming => (
                CredentialRole::Incoming,
                profile
                    .incoming_credential_revision
                    .ok_or_else(|| ManagerError::Invalid("账户缺少收信凭据引用".into()))?,
            ),
            CredentialSharing::Separate => (
                CredentialRole::Outgoing,
                profile
                    .outgoing_credential_revision
                    .ok_or_else(|| ManagerError::Invalid("账户缺少发信凭据引用".into()))?,
            ),
        };
        Ok(self
            .load_credential_blocking(CredentialKey::new(profile.id.clone(), role, revision))
            .await?
            .expose()
            .to_vec())
    }

    /// 这个账户存不存在（受管 profile 或 legacy 配置项）。
    /// 草稿创建用它兜一道：写一份发不出去的草稿没有意义（ADR-0034）。
    pub fn has_account(&self, account: &str) -> bool {
        let state = self.state.lock().unwrap();
        state.catalog.profile(account).is_some()
            || state.legacy.iter().any(|(name, ..)| name == account)
    }

    /// 首个已启用账户的 IMAP `(host, port, scheme)`，供 `testProxy` 缺省目标使用。
    pub fn first_enabled_imap_target(&self) -> Option<(String, u16, maild_proxy::TargetScheme)> {
        let state = self.state.lock().unwrap();
        for profile in &state.catalog.profiles {
            if !profile.enabled || profile.archived_at.is_some() {
                continue;
            }
            if let Some((server, port, security, ..)) = profile.incoming.imap() {
                let scheme = match security {
                    crate::account_catalog::SecurityMode::Implicit => {
                        maild_proxy::TargetScheme::Imaps
                    }
                    crate::account_catalog::SecurityMode::StartTls => {
                        maild_proxy::TargetScheme::Imap
                    }
                };
                return Some((server.to_string(), port, scheme));
            }
        }
        for (_, cfg, _, _) in &state.legacy {
            if !cfg.server.is_empty() && cfg.port != 0 {
                let scheme = if cfg.tls == "implicit" {
                    maild_proxy::TargetScheme::Imaps
                } else {
                    maild_proxy::TargetScheme::Imap
                };
                return Some((cfg.server.clone(), cfg.port, scheme));
            }
        }
        None
    }

    /// 账户自身的地址集合：profile 地址 + 名下 active 别名。
    /// 「全部回复」用它排除自己（ADR-0028 决策 7）。
    pub fn own_addresses(&self, account: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        {
            let state = self.state.lock().unwrap();
            if let Some(profile) = state.catalog.profile(account) {
                out.push(profile.address.clone());
            }
        }
        if let Ok(addresses) = self.list_addresses(Some(account), false) {
            out.extend(addresses.into_iter().map(|view| view.address));
        }
        out
    }

    /// 解析发信 From：省略或显式主地址均使用 profile.address；其他地址必须是
    /// 本账户名下 active（含未过期）的地址行。审计只记地址行 id，不记地址串。
    fn resolve_send_from(
        &self,
        profile: &AccountProfile,
        from_address: Option<&str>,
    ) -> Result<String, ManagerError> {
        let Some(requested) = from_address else {
            return Ok(profile.address.clone());
        };
        if requested == profile.address {
            return Ok(profile.address.clone());
        }
        let store = self.address_store()?;
        store
            .expire_due_addresses(unix_now())
            .map_err(|error| ManagerError::Internal(format!("地址过期判定失败: {error}")))?;
        let records = store
            .list_addresses(Some(&profile.id))
            .map_err(|error| ManagerError::Internal(format!("地址读取失败: {error}")))?;
        let record = records
            .iter()
            .find(|record| record.address == requested)
            .ok_or_else(|| {
                ManagerError::Invalid("发信地址不存在或不属于该账户".to_string())
            })?;
        if record.effective_state(unix_now()) != crate::addresses::AddressState::Active {
            return Err(ManagerError::Invalid(
                "发信地址已停用或已过期".into(),
            ));
        }
        eprintln!(
            "[maild/accounts] alias 发信 account={} address_id={}",
            profile.id, record.id
        );
        Ok(record.address.clone())
    }

    /// 经 provider 插件发信。审计行只含 principal 维度缺失（用户动作经 RPC
    /// 触发）与结果，不含收件人/主题/正文。
    async fn send_via_provider(
        &self,
        profile: &AccountProfile,
        provider_id: &str,
        sender: &str,
        to: &str,
        subject: &str,
        body: &str,
    ) -> Result<(), ManagerError> {
        let unavailable = |code: i64, detail: String| ManagerError::Provider(code, detail);
        let Some(registry) = self.ctx.get::<crate::provider::ProviderRegistry>() else {
            return Err(unavailable(
                crate::provider::PROVIDER_UNAVAILABLE,
                "provider 注册表未装配".into(),
            ));
        };
        let Some(endpoint) = registry.endpoint_of(provider_id) else {
            return Err(unavailable(
                crate::provider::PROVIDER_UNAVAILABLE,
                format!("provider {provider_id} 未注册"),
            ));
        };
        let outcome = endpoint
            .call(
                "transport/send",
                serde_json::to_value(TransportSendRequest {
                    account: profile.id.clone(),
                    account_address: profile.address.clone(),
                    from: sender.to_owned(),
                    to: to.to_owned(),
                    subject: subject.to_owned(),
                    body: body.to_owned(),
                })
                .expect("transport send DTO is serializable"),
                crate::provider::send_budget(),
            )
            .await;
        match outcome {
            Ok(_) => {
                eprintln!(
                    "[maild/provider] 委托发信 account={} provider={} outcome=ok",
                    profile.id, provider_id
                );
                Ok(())
            }
            Err(crate::provider::ProviderCallError::Timeout) => {
                eprintln!(
                    "[maild/provider] 委托发信 account={} provider={} outcome=timeout",
                    profile.id, provider_id
                );
                Err(unavailable(
                    crate::provider::PROVIDER_TIMEOUT,
                    "provider 发信响应超时".into(),
                ))
            }
            Err(crate::provider::ProviderCallError::Unavailable(detail)) => {
                eprintln!(
                    "[maild/provider] 委托发信 account={} provider={} outcome=unavailable",
                    profile.id, provider_id
                );
                Err(unavailable(crate::provider::PROVIDER_UNAVAILABLE, detail))
            }
            Err(crate::provider::ProviderCallError::Upstream { code, message }) => {
                let detail = crate::probe::sanitize_detail(&message);
                eprintln!(
                    "[maild/provider] 委托发信 account={} provider={} outcome=error code={code}",
                    profile.id, provider_id
                );
                Err(unavailable(crate::provider::PROVIDER_ERROR, detail))
            }
        }
    }

    // —— 地址层（M4-06，ADR-0022） ——

    fn address_store(&self) -> Result<Arc<crate::store::Store>, ManagerError> {
        self.ctx
            .get::<crate::store::Store>()
            .ok_or_else(|| ManagerError::Internal("store 服务未装配".into()))
    }

    pub fn list_addresses(
        &self,
        account: Option<&str>,
        include_inactive: bool,
    ) -> Result<Vec<crate::addresses::AddressView>, ManagerError> {
        self.reject_if_shutting_down()?;
        if let Some(account) = account {
            self.require_live_profile(account)?;
        }
        let store = self.address_store()?;
        store
            .expire_due_addresses(unix_now())
            .map_err(|error| ManagerError::Internal(format!("地址过期判定失败: {error}")))?;
        let records = store
            .list_addresses(account)
            .map_err(|error| ManagerError::Internal(format!("地址读取失败: {error}")))?;
        Ok(records
            .into_iter()
            .filter(|record| {
                include_inactive || record.effective_state(unix_now()) == crate::addresses::AddressState::Active
            })
            .map(|record| record.into_view())
            .collect())
    }

    /// 创建别名或一次性地址。disposable 可省略 address（daemon 生成）。
    pub fn create_address(
        &self,
        account: &str,
        kind: &str,
        address: Option<&str>,
        label: Option<&str>,
        expires_secs: Option<u64>,
    ) -> Result<crate::addresses::AddressView, ManagerError> {
        self.reject_if_shutting_down()?;
        let kind = crate::addresses::AddressKind::parse(kind).ok_or_else(|| {
            ManagerError::Invalid("kind 必须是 alias 或 disposable".into())
        })?;
        if kind == crate::addresses::AddressKind::Alias && expires_secs.is_some() {
            return Err(ManagerError::Invalid(
                "expires_secs 仅适用于 disposable 地址".into(),
            ));
        }
        let label = match label {
            Some(label) => validate_address_label(label).map_err(ManagerError::Invalid)?,
            None => String::new(),
        };
        let expires_at = match expires_secs {
            None => None,
            Some(secs) => {
                if secs == 0 || secs > MAX_ADDRESS_TTL_SECS {
                    return Err(ManagerError::Invalid(format!(
                        "expires_secs 必须在 1..={MAX_ADDRESS_TTL_SECS}"
                    )));
                }
                Some(unix_now().saturating_add(secs))
            }
        };

        let profile = self.require_live_profile(account)?;
        let store = self.address_store()?;

        // 显式地址（两种 kind 都允许显式指定）；None 仅对 disposable 表示
        // 由 daemon 随机生成——冲突时换一个再试；显式地址唯一冲突直接报错。
        let explicit = address
            .map(|value| -> Result<String, ManagerError> {
                let value = value.trim();
                crate::addresses::validate_address(value).map_err(ManagerError::Invalid)?;
                Ok(value.to_owned())
            })
            .transpose()?;
        let domain = match kind {
            crate::addresses::AddressKind::Disposable if explicit.is_none() => Some(
                crate::addresses::domain_of(&profile.address)
                    .ok_or_else(|| ManagerError::Internal("账户地址缺少域名".into()))?
                    .to_owned(),
            ),
            _ => None,
        };
        let attempts = if domain.is_some() {
            DISPOSABLE_GENERATE_RETRIES
        } else {
            1
        };
        for _ in 0..attempts {
            let resolved = match (&explicit, &domain) {
                (Some(address), _) => address.clone(),
                (None, Some(domain)) => format!(
                    "{}@{domain}",
                    crate::addresses::generate_disposable_local_part()
                ),
                (None, None) => {
                    return Err(ManagerError::Invalid("alias 必须显式提供 address".into()));
                }
            };
            let record = crate::addresses::AddressRecord {
                id: crate::addresses::generate_address_id(),
                account: profile.id.clone(),
                address: resolved,
                kind,
                label: label.clone(),
                state: crate::addresses::AddressState::Active,
                created_at: unix_now(),
                expires_at,
            };
            match store.insert_address_bounded(
                &record,
                crate::addresses::MAX_ADDRESSES_PER_ACCOUNT,
            ) {
                Ok(crate::store::InsertAddressOutcome::Inserted) => {
                    // createAddress 与 removeAccount 走不同的同步/异步入口；
                    // 插入后复核父账户，覆盖“删除已发布并清理后才插入”的交错。
                    if let Err(profile_error) = self.require_live_profile(&profile.id) {
                        store.delete_address(&record.id).map_err(|error| {
                            ManagerError::Internal(format!("孤儿地址回收失败: {error}"))
                        })?;
                        return Err(profile_error);
                    }
                    eprintln!(
                        "[maild/accounts] 地址创建 account={} address_id={} kind={}",
                        profile.id,
                        record.id,
                        kind.as_str()
                    );
                    return Ok(record.into_view());
                }
                Ok(crate::store::InsertAddressOutcome::Duplicate) if domain.is_some() => continue,
                Ok(crate::store::InsertAddressOutcome::Duplicate) => {
                    return Err(ManagerError::Conflict("地址已存在".into()));
                }
                Ok(crate::store::InsertAddressOutcome::LimitReached) => {
                    return Err(ManagerError::Conflict(format!(
                        "该账户地址数已达上限 {}",
                        crate::addresses::MAX_ADDRESSES_PER_ACCOUNT
                    )));
                }
                Err(error) => {
                    return Err(ManagerError::Internal(format!("地址写入失败: {error}")));
                }
            }
        }
        Err(ManagerError::Conflict(
            "随机地址生成连续冲突，请重试".into(),
        ))
    }

    /// 更新状态/标签。expired 是派生态，不接受显式设置。
    pub fn update_address(
        &self,
        id: &str,
        state: Option<&str>,
        label: Option<&str>,
    ) -> Result<crate::addresses::AddressView, ManagerError> {
        self.reject_if_shutting_down()?;
        let new_state = match state {
            None => None,
            Some(value) => match crate::addresses::AddressState::parse(value) {
                Some(parsed @ (crate::addresses::AddressState::Active
                | crate::addresses::AddressState::Disabled)) => Some(parsed),
                _ => {
                    return Err(ManagerError::Invalid(
                        "state 只能是 active 或 disabled".into(),
                    ));
                }
            },
        };
        let new_label = match label {
            Some(label) => Some(validate_address_label(label).map_err(ManagerError::Invalid)?),
            None => None,
        };
        let store = self.address_store()?;
        let updated = match store
            .patch_address(id, new_state, new_label.as_deref(), unix_now())
            .map_err(|error| ManagerError::Internal(format!("地址更新失败: {error}")))?
        {
            crate::store::PatchAddressOutcome::Updated(record) => record,
            crate::store::PatchAddressOutcome::NotFound => return Err(ManagerError::NotFound),
            crate::store::PatchAddressOutcome::Expired => {
                return Err(ManagerError::Invalid(
                    "地址已过期，不能重新启用或停用".into(),
                ));
            }
        };
        eprintln!(
            "[maild/accounts] 地址更新 address_id={} state={}",
            id,
            updated.state.as_str()
        );
        Ok(updated.into_view())
    }

    /// 删除地址行；消息里的 recipient 成为悬垂文本（历史保留）。
    pub fn remove_address(&self, id: &str) -> Result<(), ManagerError> {
        self.reject_if_shutting_down()?;
        let store = self.address_store()?;
        let deleted = store
            .delete_address(id)
            .map_err(|error| ManagerError::Internal(format!("地址删除失败: {error}")))?;
        if !deleted {
            return Err(ManagerError::NotFound);
        }
        eprintln!("[maild/accounts] 地址删除 address_id={id}");
        Ok(())
    }

    /// 账户存在且未归档（地址族操作的前置）；返回 owned 快照。
    fn require_live_profile(&self, account: &str) -> Result<AccountProfile, ManagerError> {
        let state = self.state.lock().unwrap();
        let profile = state
            .catalog
            .profile(account)
            .ok_or(ManagerError::NotFound)?;
        if profile.archived_at.is_some() {
            return Err(ManagerError::NotFound);
        }
        Ok(profile.clone())
    }
}

/// unix 秒（时钟回退时取 0；地址 TTL 只要求单调近似）。
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// 地址标签上限（字节），无控制字符。
const MAX_ADDRESS_LABEL_BYTES: usize = 120;
/// disposable 随机生成唯一冲突的重试次数（60 bit 熵下概率不可达）。
const DISPOSABLE_GENERATE_RETRIES: u32 = 5;
/// TTL 上限：10 年。
const MAX_ADDRESS_TTL_SECS: u64 = 3650 * 24 * 3600;

fn validate_address_label(label: &str) -> Result<String, String> {
    if label.len() > MAX_ADDRESS_LABEL_BYTES {
        return Err(format!("label 过长（上限 {MAX_ADDRESS_LABEL_BYTES} 字节）"));
    }
    if label.chars().any(char::is_control) {
        return Err("label 不能包含控制字符".into());
    }
    Ok(label.to_owned())
}

/// 仅用于形状校验的占位 id（满足 acct_ + 26 位 base32 约束）。
const VALIDATION_ONLY_ID: &str = const_format_id();

/// 同一插件 transport 不得让两个未归档账户绑定同一远端邮箱。固定文案由
/// `account_error` 映射为稳定的 ACCOUNT_CONFLICT（-32011）。
const PLUGIN_MAILBOX_BINDING_CONFLICT: &str = "插件 provider 与邮箱地址组合已存在";

/// 返回 profile 两个方向实际使用的插件 provider；同一 provider 同时负责收发时
/// 只返回一次，避免把一个 profile 自己的双向委托算成两条绑定。
fn unique_plugin_providers<'a>(
    incoming: &'a IncomingSettings,
    outgoing: Option<&'a OutgoingSettings>,
) -> Vec<&'a str> {
    let mut providers = Vec::with_capacity(2);
    if let Some(provider) = incoming.provider() {
        providers.push(provider);
    }
    if let Some(provider) = outgoing.and_then(OutgoingSettings::provider) {
        if !providers.contains(&provider) {
            providers.push(provider);
        }
    }
    providers
}

/// 邮箱格式先复用宿主的权威校验，再按邮件地址语义只规范化大小写不敏感的域名；
/// local part 原样保留，避免把理论上区分大小写的两个邮箱合并。
fn canonical_plugin_mailbox(address: &str) -> Result<String, ManagerError> {
    account_catalog::validate_address(address).map_err(ManagerError::Invalid)?;
    let (local, domain) = address
        .rsplit_once('@')
        .ok_or_else(|| ManagerError::Invalid("address 不是有效邮箱地址".into()))?;
    Ok(format!("{local}@{}", domain.to_ascii_lowercase()))
}

/// 必须在 `mutation_lock` 持有期间调用，令“检查 → 发布”成为同一串行事务。
fn ensure_plugin_mailbox_binding_available(
    catalog: &AccountCatalog,
    address: &str,
    incoming: &IncomingSettings,
    outgoing: Option<&OutgoingSettings>,
    ignore_account: Option<&str>,
) -> Result<(), ManagerError> {
    let providers = unique_plugin_providers(incoming, outgoing);
    if providers.is_empty() {
        return Ok(());
    }
    let mailbox = canonical_plugin_mailbox(address)?;

    for profile in &catalog.profiles {
        if profile.archived_at.is_some() || ignore_account == Some(profile.id.as_str()) {
            continue;
        }
        if canonical_plugin_mailbox(&profile.address)? != mailbox {
            continue;
        }
        let existing = unique_plugin_providers(&profile.incoming, profile.outgoing.as_ref());
        if providers.iter().any(|provider| existing.contains(provider)) {
            return Err(ManagerError::Conflict(
                PLUGIN_MAILBOX_BINDING_CONFLICT.into(),
            ));
        }
    }
    Ok(())
}

const fn const_format_id() -> &'static str {
    // 编译期拼接，避免手数 26 个字符。
    concat!("acct_", "aaaaaaaaaaaaaaaaaaaaaaaaaa")
}

#[cfg(test)]
mod id_const_tests {
    #[test]
    fn validation_only_id_has_exactly_26_base32_chars() {
        assert_eq!(
            super::account_catalog::validate_account_id(super::VALIDATION_ONLY_ID),
            Ok(())
        );
    }
}

fn truncate_short(value: &str) -> String {
    value.chars().take(40).collect()
}

fn sanitize_detail(detail: &str) -> String {
    const MAX_DETAIL_BYTES: usize = 160;
    let cleaned: String = detail.chars().filter(|c| !c.is_control()).collect();
    if cleaned.len() <= MAX_DETAIL_BYTES {
        return cleaned;
    }
    let mut end = MAX_DETAIL_BYTES;
    while !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    cleaned[..end].to_string()
}

fn validate_secret(secret: &[u8]) -> Result<(), ManagerError> {
    if secret.is_empty() {
        return Err(ManagerError::Invalid("秘密不能为空".into()));
    }
    if secret.len() > account_catalog::MAX_SECRET_BYTES {
        return Err(ManagerError::Invalid(format!(
            "秘密超过 {} 字节上限",
            account_catalog::MAX_SECRET_BYTES
        )));
    }
    Ok(())
}

fn oauth_error_to_manager_error(error: crate::oauth::OAuthError) -> ManagerError {
    use crate::oauth::OAuthErrorKind;
    if let Some(cred_kind) = error.credential_error_kind {
        match cred_kind {
            CredentialErrorKind::UserCanceled => {
                return ManagerError::Credential(CredentialError::user_canceled(error.os_status));
            }
            CredentialErrorKind::AuthDenied => {
                return ManagerError::Credential(CredentialError::auth_denied(error.os_status));
            }
            _ => {}
        }
    }
    match error.kind {
        OAuthErrorKind::ReauthRequired
        | OAuthErrorKind::CredentialMissing
        | OAuthErrorKind::MissingScope => ManagerError::Credential(CredentialError::invalid(
            error.fixed_message(),
        )),
        OAuthErrorKind::CredentialLocked | OAuthErrorKind::CredentialStoreFailed => {
            ManagerError::Unavailable(error.fixed_message().to_string())
        }
        OAuthErrorKind::UnsupportedPlatform => {
            ManagerError::Credential(CredentialError::unsupported(std::env::consts::OS))
        }
        OAuthErrorKind::InvalidClientId
        | OAuthErrorKind::UnknownProvider
        | OAuthErrorKind::EndpointNotApproved
        | OAuthErrorKind::CredentialOversize
        | OAuthErrorKind::MissingRefreshToken => {
            ManagerError::Invalid(error.fixed_message().to_string())
        }
        OAuthErrorKind::AccountInactive => {
            ManagerError::Conflict(error.fixed_message().to_string())
        }
        OAuthErrorKind::RateLimited
        | OAuthErrorKind::ProviderUnavailable
        | OAuthErrorKind::RedirectRejected
        | OAuthErrorKind::ResponseTooLarge
        | OAuthErrorKind::Timeout
        | OAuthErrorKind::TlsFailed
        | OAuthErrorKind::ProxyFailed
        | OAuthErrorKind::NetworkFailed
        | OAuthErrorKind::InvalidResponse
        | OAuthErrorKind::IdTokenInvalid => {
            ManagerError::Unavailable(error.fixed_message().to_string())
        }
    }
}

fn oauth_flow_error_to_manager_error(error: OAuthFlowError) -> ManagerError {
    match error {
        OAuthFlowError::UnsupportedPlatform(_) => {
            ManagerError::Credential(CredentialError::unsupported(std::env::consts::OS))
        }
        OAuthFlowError::Invalid(msg) => ManagerError::Invalid(msg),
        OAuthFlowError::NotFound(_) => ManagerError::NotFound,
        OAuthFlowError::Forbidden(msg) => ManagerError::Forbidden(msg),
        OAuthFlowError::Conflict(msg) | OAuthFlowError::TooManyActive(msg) => {
            ManagerError::Conflict(msg)
        }
        OAuthFlowError::Unavailable(msg) => ManagerError::Unavailable(msg),
        OAuthFlowError::Internal(msg) => ManagerError::Internal(msg),
    }
}

fn ensure_probe_ok(report: &ProbeReport) -> Result<(), ManagerError> {
    if !report.incoming.ok {
        return Err(ManagerError::ProbeFailed(report.clone()));
    }
    if let Some(outgoing) = &report.outgoing {
        if !outgoing.ok {
            return Err(ManagerError::ProbeFailed(report.clone()));
        }
    }
    Ok(())
}

// —— 视图 DTO ——

#[derive(Clone, Debug, Serialize)]
pub struct OAuthProfileView {
    pub provider: String,
    pub client_id: String,
    pub issuer: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProfileView {
    pub id: String,
    pub revision: u64,
    pub display_name: String,
    pub address: String,
    pub enabled: bool,
    pub archived_at: Option<u64>,
    pub source: &'static str,
    pub editable: bool,
    pub incoming: IncomingView,
    pub outgoing: Option<OutgoingView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth: Option<OAuthProfileView>,
    pub credentials: CredentialsView,
    pub runtime: RuntimeView,
}

#[derive(Clone, Debug, Serialize)]
pub struct IncomingView {
    pub kind: &'static str,
    pub server: String,
    pub port: u16,
    pub security: String,
    pub username: String,
    pub mailbox: String,
    pub idle: bool,
    pub poll_secs: u64,
    /// kind=plugin 时的受托插件 id（ADR-0021）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// 认证方式：OAuth2 账户返回 `"oauth2"`；密码账户省略保持向后兼容。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct OutgoingView {
    pub kind: &'static str,
    pub server: String,
    pub port: u16,
    pub security: String,
    pub username: String,
    pub credential: String,
    /// kind=plugin 时的受托插件 id（ADR-0021）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// 认证方式：OAuth2 账户返回 `"oauth2"`；密码账户省略保持向后兼容。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CredentialsView {
    /// saved | missing | unknown | shared | embedded
    pub incoming: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outgoing: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RuntimeView {
    /// connecting | online | reconnecting | disabled | needs_credentials | error
    pub state: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    /// `detail` 的稳定 code（ADR-0048 L6），与 `account/state` 同一套。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail_code: Option<crate::events::AccountDetailCode>,
    /// 服务器或系统原文（不含我们的前缀），可空。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub server_detail: String,
}

impl RuntimeView {
    /// 由收信循环的状态投影：`detail` 与 `server_detail` 有界脱敏，code 原样。
    fn from_info(state: &str, info: Option<&crate::events::AccountStateInfo>) -> Self {
        RuntimeView {
            state: state.to_string(),
            detail: info.map(|info| sanitize_detail(&info.detail)).unwrap_or_default(),
            detail_code: info.and_then(|info| info.detail_code),
            server_detail: info
                .map(|info| sanitize_detail(&info.server_detail))
                .unwrap_or_default(),
        }
    }
}

enum RuntimeState {
    Connecting,
    Online,
    Reconnecting,
    Disabled,
    NeedsCredentials,
    Error,
}

impl RuntimeState {
    fn label(self) -> &'static str {
        match self {
            RuntimeState::Connecting => "connecting",
            RuntimeState::Online => "online",
            RuntimeState::Reconnecting => "reconnecting",
            RuntimeState::Disabled => "disabled",
            RuntimeState::NeedsCredentials => "needs_credentials",
            RuntimeState::Error => "error",
        }
    }
}

fn legacy_view(
    name: &str,
    cfg: &ReceiveConfig,
    state: crate::events::AccountStateInfo,
) -> ProfileView {
    ProfileView {
        id: name.to_string(),
        revision: 0,
        display_name: name.to_string(),
        address: cfg.username.clone(),
        enabled: true,
        archived_at: None,
        source: "legacy",
        editable: false,
        incoming: IncomingView {
            kind: "imap",
            server: cfg.server.clone(),
            port: cfg.port,
            security: cfg.tls.clone(),
            username: cfg.username.clone(),
            mailbox: cfg.mailbox.clone(),
            idle: cfg.idle,
            poll_secs: cfg.poll_secs,
            provider: None,
            auth: None,
        },
        outgoing: None,
        oauth: None,
        credentials: CredentialsView {
            incoming: "embedded".into(),
            outgoing: None,
        },
        runtime: RuntimeView::from_info(
            match state.state {
                crate::events::AccountStateKind::Connecting => "connecting",
                crate::events::AccountStateKind::Online => "online",
                crate::events::AccountStateKind::Reconnecting => "reconnecting",
                crate::events::AccountStateKind::Offline => "error",
            },
            Some(&state),
        ),
    }
}

async fn wait_sweep_done(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{MailFiltered, MailMessage};
    use crate::frontend::OpenIntent;
    use crate::notify::{Notification, Notifier};
    use crate::store::Store;

    fn notify_ctx(catalog: AccountCatalog, show_sensitive: bool) -> Context {
        let ctx = Context::new();
        let store: Arc<dyn CredentialStore> =
            Arc::new(crate::credential::MemoryCredentialStore::default());
        let cred_worker = CredentialWorker::new(store.clone());
        let oauth = Arc::new(OAuthTokenService::new_with_worker(
            Arc::new(OAuth2ProviderRegistry::builtin()),
            Arc::clone(&cred_worker),
            None,
        ));
        let oauth_flows = Arc::new(OAuthFlowManager::new(oauth.clone()));
        ctx.provide(Arc::new(AccountManager {
            ctx: ctx.clone(),
            store,
            cred_worker,
            credential_presence: Arc::new(Mutex::new(PresenceCache::new())),
            kek_halted_accounts: Arc::new(Mutex::new(HashSet::new())),
            #[cfg(target_os = "macos")]
            sleep_lock_observer: Mutex::new(None),
            oauth,
            oauth_flows,
            catalog_path: PathBuf::new(),
            catalog_origin: CatalogLoadOrigin::Missing,
            catalog_lock: Mutex::new(None),
            startup_gate: StartupCredentialGate::new(
                Vec::new(),
                DEFAULT_STARTUP_CREDENTIAL_STAGGER_TIMEOUT,
            ),
            runtime_handle: tokio::runtime::Handle::try_current().ok(),
            mutation_lock: Arc::new(tokio::sync::Mutex::new(())),
            sweep_done: watch::channel(true).1,
            sweep_task: Mutex::new(None),
            startup_cleanup_task: Mutex::new(None),
            permits: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_ACCOUNT_OPS)),
            send_semaphores: Mutex::new(std::collections::HashMap::new()),
            draft_deliveries: Mutex::new(Vec::new()),
            state: Mutex::new(ManagerState {
                catalog,
                runtimes: Vec::new(),
                legacy: Vec::new(),
            }),
            accounts: Arc::new(Accounts::with_entries(Vec::new())),
            shutting_down: Arc::new(AtomicBool::new(false)),
        }));
        ctx.provide(Arc::new(Store::open("").unwrap()));
        ctx.provide(Arc::new(Notifier::new("dev-log").unwrap()));
        ctx.provide(Arc::new(OtpConfig::default()));
        ctx.plugin(Arc::new(OtpPlugin));
        let rules = RulesConfig {
            notify_new_mail: true,
            show_sensitive,
            ..RulesConfig::default()
        };
        ctx.provide(Arc::new(rules.clone()));
        ctx.plugin(Arc::new(RulesPlugin::new(&rules)));
        ctx
    }

    fn sent(ctx: &Context) -> Vec<Notification> {
        let mut sent = ctx.get::<Notifier>().unwrap().sent();
        sent.sort_by_key(|notification| notification.id);
        sent
    }

    #[tokio::test]
    async fn notifications_use_managed_mailbox_name_or_address_without_changing_targets() {
        for (name, label) in [
            ("Work Mailbox", "Work Mailbox"),
            ("  ", "work@example.test"),
        ] {
            let id = account_catalog::generate_account_id();
            let mut catalog = AccountCatalog::empty();
            catalog.profiles.push(AccountProfile {
                id: id.clone(),
                revision: 1,
                display_name: name.into(),
                address: "work@example.test".into(),
                enabled: false,
                archived_at: None,
                incoming_credential_revision: None,
                outgoing_credential_revision: None,
                oauth: None,
                incoming: IncomingSettings::Plugin {
                    provider: "test.provider".into(),
                    poll_secs: 60,
                },
                outgoing: None,
            });
            let mail = |uid: &str| MailMessage {
                account: id.clone(),
                folder: "INBOX".into(),
                uid: uid.into(),
                subject: "Weekly report".into(),
                ..Default::default()
            };

            let ctx = notify_ctx(catalog.clone(), false);
            for uid in ["1", "2", "3", "4"] {
                ctx.emit::<MailFiltered>(mail(uid));
            }
            let masked = sent(&ctx);
            assert_eq!(masked.len(), 4);
            assert_eq!(masked[0].body, format!("账户 {label} 收到一封新邮件"));
            assert_eq!(masked[3].body, format!("账户 {label} 收到多封新邮件"));
            assert_eq!(
                masked[3].target,
                Some(OpenIntent::Inbox {
                    account: Some(id.clone()),
                })
            );
            ctx.dispose().await;

            let ctx = notify_ctx(catalog, true);
            ctx.emit::<MailFiltered>(mail("1"));
            ctx.emit::<MailFiltered>(MailMessage {
                body: "Your verification code is 135790".into(),
                sender: "sender@example.test".into(),
                ..mail("2")
            });
            let visible = sent(&ctx);
            assert_eq!(visible.len(), 2);
            assert_eq!(visible[0].title, label);
            assert_eq!(
                visible[1].body,
                format!("135790（{label} · 来自 sender@example.test）")
            );
            for (notification, uid) in visible.iter().zip(["1", "2"]) {
                assert_eq!(
                    notification.target,
                    Some(OpenIntent::Message {
                        account: id.clone(),
                        folder: Some("INBOX".into()),
                        uid: uid.into(),
                    })
                );
            }
            ctx.dispose().await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn account_lifecycle_mutations_emit_mailbox_changed_only_on_state_change() {
        use crate::events::{MailboxChanged, MailboxChangedEvent};

        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let catalog_path = config_dir.join("accounts.toml");

        let ctx = Context::new();
        ctx.provide::<Store>(Arc::new(Store::open("").unwrap()));

        // Register a mock delegated transport provider so create_account probe & runtime mount succeed hermetically.
        let registry = crate::provider::ProviderRegistry::new();
        let (output, mut frames) = tokio::sync::mpsc::channel(16);
        let endpoint = Arc::new(crate::provider::ProviderEndpoint::new(
            "org.example.lifecycle".into(),
            output,
            crate::provider::SessionCallState::new(),
        ));
        registry.register(Arc::clone(&endpoint));
        ctx.provide::<crate::provider::ProviderRegistry>(registry);

        let responder = tokio::spawn(async move {
            while let Some(frame) = frames.recv().await {
                let value: serde_json::Value = serde_json::from_str(&frame).unwrap();
                let id = value["id"].to_string();
                let method = value["method"].as_str().unwrap_or_default();
                let payload = match method {
                    "transport/probe" => serde_json::json!({
                        "stage": "provider",
                        "ok": true,
                        "detail": ""
                    }),
                    "transport/receive" => serde_json::json!({ "messages": [] }),
                    _ => serde_json::json!({}),
                };
                let _ = endpoint.calls().route(
                    id.trim_matches('"'),
                    crate::provider::ProviderReply::Ok(payload),
                );
            }
        });

        let accounts = Arc::new(Accounts::with_entries(Vec::new()));
        let cred_store: Arc<dyn CredentialStore> =
            Arc::new(crate::credential::MemoryCredentialStore::default());
        let manager = AccountManager::start_with_store_and_oauth(
            &ctx,
            ManagedAccountsOptions { catalog_path },
            AccountCatalog::empty(),
            accounts.clone(),
            Vec::new(),
            cred_store,
            Arc::new(OAuth2ProviderRegistry::builtin()),
        )
        .expect("AccountManager starts");

        let events = Arc::new(Mutex::new(Vec::<MailboxChangedEvent>::new()));
        let events_clone = Arc::clone(&events);
        let _listener = ctx.on_emit::<MailboxChanged>(move |event| {
            events_clone.lock().unwrap().push(event);
        });

        // 1. create_account emits scope = "all".
        let (profile, active) = manager
            .create_account(
                AccountDraft {
                    display_name: "Lifecycle".into(),
                    address: "lifecycle@example.test".into(),
                    incoming: IncomingSettings::Plugin {
                        provider: "org.example.lifecycle".into(),
                        poll_secs: 60,
                    },
                    outgoing: None,
                },
                AccountCredentials::default(),
            )
            .await
            .expect("create_account succeeds");
        assert!(active);
        {
            let recorded = events.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].scope, "all");
            assert_eq!(recorded[0].account, None);
            assert_eq!(recorded[0].folder, None);
        }

        // 2. No-op set_account_enabled(true) emits nothing.
        let view = manager
            .set_account_enabled(&profile.id, profile.revision, true)
            .await
            .expect("no-op enable succeeds");
        assert_eq!(view.revision, profile.revision);
        assert_eq!(events.lock().unwrap().len(), 1);

        // 3. Toggling enabled -> disabled emits scope = "all".
        let disabled = manager
            .set_account_enabled(&profile.id, view.revision, false)
            .await
            .expect("disable succeeds");
        assert!(!disabled.enabled);
        {
            let recorded = events.lock().unwrap();
            assert_eq!(recorded.len(), 2);
            assert_eq!(recorded[1].scope, "all");
            assert_eq!(recorded[1].account, None);
            assert_eq!(recorded[1].folder, None);
            assert!(recorded[1].rev > recorded[0].rev);
        }

        // 4. No-op set_account_enabled(false) emits nothing.
        let still_disabled = manager
            .set_account_enabled(&profile.id, disabled.revision, false)
            .await
            .expect("no-op disable succeeds");
        assert_eq!(still_disabled.revision, disabled.revision);
        assert_eq!(events.lock().unwrap().len(), 2);

        // 5. Toggling disabled -> enabled emits scope = "all".
        let reenabled = manager
            .set_account_enabled(&profile.id, still_disabled.revision, true)
            .await
            .expect("re-enable succeeds");
        assert!(reenabled.enabled);
        {
            let recorded = events.lock().unwrap();
            assert_eq!(recorded.len(), 3);
            assert_eq!(recorded[2].scope, "all");
            assert_eq!(recorded[2].account, None);
            assert_eq!(recorded[2].folder, None);
        }

        // 6. remove_account emits scope = "all".
        let outcome = manager
            .remove_account(&profile.id, reenabled.revision)
            .await
            .expect("remove succeeds");
        assert!(outcome.archived);
        {
            let recorded = events.lock().unwrap();
            assert_eq!(recorded.len(), 4);
            assert_eq!(recorded[3].scope, "all");
            assert_eq!(recorded[3].account, None);
            assert_eq!(recorded[3].folder, None);
        }

        // 7. Removing an already-removed account returns NotFound and emits nothing.
        let err = manager
            .remove_account(&profile.id, reenabled.revision)
            .await
            .expect_err("second remove returns NotFound");
        assert!(matches!(err, ManagerError::NotFound));
        assert_eq!(events.lock().unwrap().len(), 4);

        ctx.dispose().await;
        responder.abort();
    }

    /// Codex B1 regression test: deferred `sweep_orphan_credentials()` must NOT race with
    /// concurrent `createAccount` or OAuth token refresh writes before or during `list_attrs()`.
    /// Proves:
    /// 1. `AccountManager::start_with_store_and_oauth_deferred` returns immediately while
    ///    `list_attrs()` is paused on a barrier (non-blocking daemon startup);
    /// 2. Concurrent `create_account` (writes Incoming password) AND concurrent OAuth token
    ///    refresh (`incoming_oauth_fetcher` -> `oauth.get_access_token` -> `store.save`)
    ///    strictly wait behind `mutation_lock` / `sweep_done`;
    /// 3. Pre-existing orphan credentials ARE deleted, while 0 newly created or refreshed
    ///    credentials are ever deleted!
    #[tokio::test(flavor = "current_thread")]
    async fn deferred_orphan_sweep_never_deletes_concurrent_create_or_oauth_credentials() {
        use std::sync::atomic::AtomicUsize;
        use std::time::Duration;
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        struct BarrierCredentialStore {
            inner: crate::credential::MemoryCredentialStore,
            list_entered_tx: Mutex<Option<std::sync::mpsc::SyncSender<()>>>,
            list_release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            list_finished: AtomicBool,
            saves_before_sweep_done: AtomicUsize,
            deleted_keys: Mutex<Vec<String>>,
        }

        impl CredentialStore for BarrierCredentialStore {
            fn save(&self, key: &CredentialKey, secret: &[u8]) -> Result<(), CredentialError> {
                if !self.list_finished.load(Ordering::Acquire) {
                    self.saves_before_sweep_done.fetch_add(1, Ordering::SeqCst);
                }
                self.inner.save(key, secret)
            }

            fn load(&self, key: &CredentialKey) -> Result<SecretBuffer, CredentialError> {
                self.inner.load(key)
            }

            fn delete(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
                self.deleted_keys.lock().unwrap().push(key.attr_account());
                self.inner.delete(key)
            }

            fn list_attrs(&self) -> Result<Vec<String>, CredentialError> {
                if let Some(tx) = self.list_entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.list_release_rx.lock().unwrap().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
                let attrs = self.inner.list_attrs()?;
                self.list_finished.store(true, Ordering::Release);
                Ok(attrs)
            }

            fn contains(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
                self.inner.contains(key)
            }
        }

        // 1. Minimal loopback TLS IMAP server for `create_account` probe + receive.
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
        let imap_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        let imap_task = tokio::spawn(async move {
            while let Ok((tcp, _)) = imap_listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let (r, mut w) = tokio::io::split(tls);
                    let mut lines = BufReader::new(r).lines();
                    let _ = w.write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] mock ready\r\n").await;
                    while let Ok(Some(line)) = lines.next_line().await {
                        let tag = line.split_whitespace().next().unwrap_or("A0");
                        let upper = line.to_ascii_uppercase();
                        if upper.contains("LOGIN") {
                            let _ = w.write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes()).await;
                        } else if upper.contains("CAPABILITY") {
                            let _ = w.write_all(b"* CAPABILITY IMAP4rev1 IDLE\r\n").await;
                            let _ = w.write_all(format!("{tag} OK CAPABILITY completed\r\n").as_bytes()).await;
                        } else if upper.contains("LOGOUT") {
                            let _ = w.write_all(b"* BYE\r\n").await;
                            let _ = w.write_all(format!("{tag} OK LOGOUT completed\r\n").as_bytes()).await;
                            break;
                        } else {
                            let _ = w.write_all(format!("{tag} OK done\r\n").as_bytes()).await;
                        }
                    }
                });
            }
        });

        // 2. Minimal loopback HTTPS OAuth token server that rotates the refresh token (triggers `store.save`).
        let oauth_cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let oauth_cert_der = rustls::pki_types::CertificateDer::from(oauth_cert.cert.der().to_vec());
        let oauth_key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(oauth_cert.signing_key.serialize_der()),
        );
        let oauth_tls_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![oauth_cert_der], oauth_key_der)
        .unwrap();
        let oauth_acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(oauth_tls_cfg));
        let oauth_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let oauth_port = oauth_listener.local_addr().unwrap().port();
        let oauth_task = tokio::spawn(async move {
            while let Ok((tcp, _)) = oauth_listener.accept().await {
                let acceptor = oauth_acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut buf = [0_u8; 4096];
                    let _ = tokio::io::AsyncReadExt::read(&mut tls, &mut buf).await;
                    let body = r#"{"access_token":"at-new","refresh_token":"rt-rotated-v2","expires_in":3600,"token_type":"Bearer","scope":"imap"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.flush().await;
                });
            }
        });

        std::env::set_var("MAILD_TEST_ACCEPT_INVALID_CERTS", "1");

        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("cfg");
        std::fs::create_dir_all(&config_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let catalog_path = config_dir.join("accounts.toml");

        // Build an existing OAuth profile (gen 1) + pre-seed an orphan credential (gen 99).
        let oauth_acct_id = account_catalog::generate_account_id();
        let oauth_provider_id = "test_oauth_b1";
        let mut oauth_provider = crate::oauth::OAuth2ProviderSpec::microsoft();
        oauth_provider.id = oauth_provider_id.into();
        oauth_provider.display_name = "Test OAuth".into();
        oauth_provider.authorize_endpoint =
            crate::oauth::OAuthHttpsEndpoint::new("127.0.0.1", oauth_port, "/auth");
        oauth_provider.token_endpoint =
            crate::oauth::OAuthHttpsEndpoint::new("127.0.0.1", oauth_port, "/token");
        oauth_provider.jwks_endpoint =
            crate::oauth::OAuthHttpsEndpoint::new("127.0.0.1", oauth_port, "/keys");
        oauth_provider.default_client_id = Some("client-b1".into());
        oauth_provider.client_id_env_var = None;
        oauth_provider.client_id_format = crate::oauth::ClientIdFormat::NonEmptyAscii;
        oauth_provider.scopes = vec!["imap".into()];
        oauth_provider.required_imap_scope = "imap".into();
        oauth_provider.required_smtp_scope = "imap".into();
        oauth_provider.approved_imap_endpoints = vec![crate::oauth::ApprovedEndpoint::new(
            "127.0.0.1",
            imap_port,
            crate::account_catalog::SecurityMode::Implicit,
        )];
        oauth_provider.approved_smtp_endpoints = Vec::new();
        oauth_provider.extra_root_ca_der = Some(oauth_cert.cert.der().to_vec());
        let oauth_registry = Arc::new(OAuth2ProviderRegistry::from_specs([oauth_provider]));
        let existing_oauth_profile = AccountProfile {
            id: oauth_acct_id.clone(),
            revision: 1,
            display_name: "Existing OAuth".into(),
            address: "oauth@example.test".into(),
            enabled: true,
            archived_at: None,
            incoming_credential_revision: None,
            outgoing_credential_revision: None,
            oauth: Some(OAuthAccountRef {
                provider: oauth_provider_id.into(),
                client_id: "client-b1".into(),
                issuer: "https://login.microsoftonline.com/test/v2.0".into(),
                subject: "sub-b1".into(),
                credential_generation: 1,
            }),
            incoming: IncomingSettings::Imap {
                server: "127.0.0.1".into(),
                port: imap_port,
                security: crate::account_catalog::SecurityMode::Implicit,
                username: "oauth@example.test".into(),
                mailbox: "INBOX".into(),
                idle: true,
                poll_secs: 60,
                auth: AuthMethod::OAuth2,
            },
            outgoing: None,
        };
        let mut catalog = AccountCatalog::empty();
        catalog.profiles.push(existing_oauth_profile.clone());

        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let barrier_store = Arc::new(BarrierCredentialStore {
            inner: crate::credential::MemoryCredentialStore::default(),
            list_entered_tx: Mutex::new(Some(entered_tx)),
            list_release_rx: Mutex::new(Some(release_rx)),
            list_finished: AtomicBool::new(false),
            saves_before_sweep_done: AtomicUsize::new(0),
            deleted_keys: Mutex::new(Vec::new()),
        });
        let oauth_gen1_key = CredentialKey::new(&oauth_acct_id, CredentialRole::OAuthRefresh, 1);
        let orphan_key = CredentialKey::new(
            account_catalog::generate_account_id(),
            CredentialRole::Incoming,
            7,
        );
        barrier_store
            .inner
            .save(&oauth_gen1_key, b"rt-initial-v1")
            .unwrap();
        barrier_store
            .inner
            .save(&orphan_key, b"stale-orphan-secret")
            .unwrap();

        let ctx = Context::new();
        ctx.provide::<Store>(Arc::new(Store::open("").unwrap()));
        let accounts = Arc::new(Accounts::with_entries(Vec::new()));

        // Start manager with deferred sweep: must return IMMEDIATELY while `list_attrs()` is paused.
        let manager = AccountManager::start_with_store_and_oauth_deferred(
            &ctx,
            ManagedAccountsOptions { catalog_path },
            catalog,
            accounts,
            Vec::new(),
            barrier_store.clone(),
            oauth_registry,
        )
        .expect("AccountManager deferred start succeeds immediately");

        // Yield once so the spawned sweep task enters `list_attrs()` and hits the barrier.
        tokio::task::yield_now().await;
        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("deferred sweep entered list_attrs barrier")
        })
        .await
        .unwrap();

        // While `list_attrs()` is blocked at the barrier, concurrently launch:
        // (A) `create_account` writing a brand-new Incoming credential, AND
        // (B) `incoming_oauth_fetcher` triggering OAuth token refresh (`store.save`).
        let create_mgr = Arc::clone(&manager);
        let create_task = tokio::spawn(async move {
            create_mgr
                .create_account(
                    AccountDraft {
                        display_name: "Concurrent Created".into(),
                        address: "created@example.test".into(),
                        incoming: IncomingSettings::Imap {
                            server: "127.0.0.1".into(),
                            port: imap_port,
                            security: crate::account_catalog::SecurityMode::Implicit,
                            username: "created@example.test".into(),
                            mailbox: "INBOX".into(),
                            idle: true,
                            poll_secs: 60,
                            auth: AuthMethod::Password,
                        },
                        outgoing: None,
                    },
                    AccountCredentials {
                        incoming: b"brand-new-secret".to_vec(),
                        outgoing: None,
                    },
                )
                .await
        });
        let oauth_fetcher = manager
            .incoming_oauth_fetcher(&existing_oauth_profile)
            .expect("oauth fetcher builds");
        let oauth_refresh_task = tokio::spawn(async move { (oauth_fetcher)().await });

        // Give both concurrent tasks plenty of turns to attempt racing while sweep is paused.
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            !create_task.is_finished(),
            "create_account must wait on mutation_lock while startup sweep holds it"
        );
        assert!(
            !oauth_refresh_task.is_finished(),
            "incoming_oauth_fetcher must wait on sweep_done while startup sweep is in flight"
        );
        assert_eq!(
            barrier_store.saves_before_sweep_done.load(Ordering::SeqCst),
            0,
            "zero credential writes may run before startup sweep completes"
        );

        // Release `list_attrs()` barrier; sweep finishes, deletes pre-existing orphan, then
        // unblocks both `create_account` and OAuth token refresh.
        release_tx.send(()).unwrap();

        let (created_profile, _) = tokio::time::timeout(Duration::from_secs(5), create_task)
            .await
            .expect("create_account finishes after sweep")
            .unwrap()
            .expect("create_account succeeds");
        let refreshed_access = tokio::time::timeout(Duration::from_secs(5), oauth_refresh_task)
            .await
            .expect("oauth refresh finishes after sweep")
            .unwrap()
            .expect("oauth refresh succeeds");
        assert_eq!(refreshed_access.expose(), b"at-new");

        let created_key = CredentialKey::new(
            created_profile.id.clone(),
            CredentialRole::Incoming,
            created_profile.incoming_credential_revision.unwrap(),
        );
        // Verify: orphan was deleted, while newly created account credential AND rotated OAuth
        // refresh token BOTH survived with zero spurious deletes!
        assert!(
            !barrier_store.inner.contains(&orphan_key).unwrap(),
            "pre-existing orphan credential must be deleted by deferred sweep"
        );
        assert_eq!(
            barrier_store.inner.load(&created_key).unwrap().expose(),
            b"brand-new-secret",
            "newly created account credential must survive intact"
        );
        assert_eq!(
            barrier_store.inner.load(&oauth_gen1_key).unwrap().expose(),
            b"rt-rotated-v2",
            "rotated OAuth refresh token must survive intact"
        );
        {
            let deleted = barrier_store.deleted_keys.lock().unwrap();
            assert_eq!(
                deleted.as_slice(),
                &[orphan_key.attr_account()],
                "only the pre-existing orphan may be deleted; zero new credentials deleted"
            );
        }
        assert_eq!(
            barrier_store.saves_before_sweep_done.load(Ordering::SeqCst),
            0
        );

        ctx.dispose().await;
        imap_task.abort();
        oauth_task.abort();
    }

    fn make_secure_config_dir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("cfg");
        std::fs::create_dir_all(&config_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        (dir, config_dir)
    }

    fn make_disabled_imap_profile(id: &str, name: &str, rev: u32) -> AccountProfile {
        AccountProfile {
            id: id.into(),
            revision: 1,
            display_name: name.into(),
            address: format!("{name}@example.test"),
            enabled: false,
            archived_at: None,
            incoming_credential_revision: Some(rev),
            outgoing_credential_revision: None,
            oauth: None,
            incoming: IncomingSettings::Imap {
                server: "imap.example.test".into(),
                port: 993,
                security: crate::account_catalog::SecurityMode::Implicit,
                username: format!("{name}@example.test"),
                mailbox: "INBOX".into(),
                idle: true,
                poll_secs: 60,
                auth: AuthMethod::Password,
            },
            outgoing: None,
        }
    }

    /// Deliverable 1:
    /// - Missing `accounts.toml` (`CatalogLoadOrigin::Missing`) deletes **0** items even with existing credentials;
    /// - Empty existing `accounts.toml` deletes **0** items;
    /// - Incomplete enumeration (`complete == false`) deletes **0** items and never marks absent keys `missing`;
    /// - Non-canonical keys (`.../01`, `.../+1`, unknown future role, unrelated attr) are NEVER deleted
    ///   (and `.../01` NEVER deletes the live `.../1` key!);
    /// - `list_attrs` warms 3+ accounts cleanly with 0 `contains()` calls.
    #[tokio::test(flavor = "current_thread")]
    async fn safe_orphan_gc_guards_missing_empty_incomplete_noncanonical_and_warms_multi_account() {
        use std::sync::atomic::AtomicUsize;

        struct TrackingStore {
            inner: crate::credential::MemoryCredentialStore,
            complete: AtomicBool,
            deleted_attrs: Mutex<Vec<String>>,
            contains_calls: AtomicUsize,
        }

        impl CredentialStore for TrackingStore {
            fn save(&self, key: &CredentialKey, secret: &[u8]) -> Result<(), CredentialError> {
                self.inner.save(key, secret)
            }

            fn load(&self, key: &CredentialKey) -> Result<SecretBuffer, CredentialError> {
                self.inner.load(key)
            }

            fn delete(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
                self.deleted_attrs.lock().unwrap().push(key.attr_account());
                self.inner.delete(key)
            }

            fn list_attrs(&self) -> Result<Vec<String>, CredentialError> {
                self.inner.list_attrs()
            }

            fn list_attrs_with_completeness(
                &self,
            ) -> Result<crate::credential::CredentialAttrListing, CredentialError> {
                Ok(crate::credential::CredentialAttrListing {
                    attrs: self.inner.list_attrs()?,
                    complete: self.complete.load(Ordering::Acquire),
                })
            }

            fn contains(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
                self.contains_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.contains(key)
            }
        }

        // Case A: Missing accounts.toml deletes 0 items even with valid existing credentials.
        {
            let (_dir, config_dir) = make_secure_config_dir();
            let store = Arc::new(TrackingStore {
                inner: crate::credential::MemoryCredentialStore::new(),
                complete: AtomicBool::new(true),
                deleted_attrs: Mutex::new(Vec::new()),
                contains_calls: AtomicUsize::new(0),
            });
            let k1 = CredentialKey::new(account_catalog::generate_account_id(), CredentialRole::Incoming, 1);
            let k2 = CredentialKey::new(account_catalog::generate_account_id(), CredentialRole::OAuthRefresh, 2);
            store.inner.save(&k1, b"keep-1").unwrap();
            store.inner.save(&k2, b"keep-2").unwrap();

            let ctx = Context::new();
            let mgr = AccountManager::start_with_store_oauth_and_origin(
                &ctx,
                ManagedAccountsOptions {
                    catalog_path: config_dir.join("accounts.toml"),
                },
                LoadedCatalog::missing_empty(),
                Arc::new(Accounts::empty()),
                Vec::new(),
                store.clone(),
                Arc::new(OAuth2ProviderRegistry::builtin()),
                false,
            )
            .unwrap();
            assert!(store.deleted_attrs.lock().unwrap().is_empty());
            assert!(store.inner.contains(&k1).unwrap());
            assert!(store.inner.contains(&k2).unwrap());
            mgr.shutdown_all().await;
        }

        // Case B: Existing empty accounts.toml deletes 0 items.
        {
            let (_dir, config_dir) = make_secure_config_dir();
            let store = Arc::new(TrackingStore {
                inner: crate::credential::MemoryCredentialStore::new(),
                complete: AtomicBool::new(true),
                deleted_attrs: Mutex::new(Vec::new()),
                contains_calls: AtomicUsize::new(0),
            });
            let k1 = CredentialKey::new(account_catalog::generate_account_id(), CredentialRole::Incoming, 1);
            store.inner.save(&k1, b"keep-empty").unwrap();

            let ctx = Context::new();
            let mgr = AccountManager::start_with_store_oauth_and_origin(
                &ctx,
                ManagedAccountsOptions {
                    catalog_path: config_dir.join("accounts.toml"),
                },
                LoadedCatalog::existing(AccountCatalog::empty()),
                Arc::new(Accounts::empty()),
                Vec::new(),
                store.clone(),
                Arc::new(OAuth2ProviderRegistry::builtin()),
                false,
            )
            .unwrap();
            assert!(store.deleted_attrs.lock().unwrap().is_empty());
            assert!(store.inner.contains(&k1).unwrap());
            mgr.shutdown_all().await;
        }

        // Case C: Incomplete enumeration deletes 0 items and leaves unreturned keys "unknown" (not "missing").
        {
            let (_dir, config_dir) = make_secure_config_dir();
            let store = Arc::new(TrackingStore {
                inner: crate::credential::MemoryCredentialStore::new(),
                complete: AtomicBool::new(false),
                deleted_attrs: Mutex::new(Vec::new()),
                contains_calls: AtomicUsize::new(0),
            });
            let live_id = account_catalog::generate_account_id();
            let missing_in_partial_id = account_catalog::generate_account_id();
            let orphan_key = CredentialKey::new(account_catalog::generate_account_id(), CredentialRole::Incoming, 9);
            let live_key = CredentialKey::new(&live_id, CredentialRole::Incoming, 1);
            store.inner.save(&live_key, b"live-secret").unwrap();
            store.inner.save(&orphan_key, b"orphan-do-not-delete").unwrap();

            let mut catalog = AccountCatalog::empty();
            catalog.profiles.push(make_disabled_imap_profile(&live_id, "live", 1));
            catalog.profiles.push(make_disabled_imap_profile(&missing_in_partial_id, "unseen", 1));

            let ctx = Context::new();
            let mgr = AccountManager::start_with_store_oauth_and_origin(
                &ctx,
                ManagedAccountsOptions {
                    catalog_path: config_dir.join("accounts.toml"),
                },
                LoadedCatalog::existing(catalog),
                Arc::new(Accounts::empty()),
                Vec::new(),
                store.clone(),
                Arc::new(OAuth2ProviderRegistry::builtin()),
                false,
            )
            .unwrap();
            assert!(store.deleted_attrs.lock().unwrap().is_empty());
            assert!(store.inner.contains(&orphan_key).unwrap());
            let views = mgr.profiles_view(false);
            assert_eq!(
                views.iter().find(|v| v.id == live_id).unwrap().credentials.incoming,
                "saved"
            );
            assert_eq!(
                views
                    .iter()
                    .find(|v| v.id == missing_in_partial_id)
                    .unwrap()
                    .credentials
                    .incoming,
                "unknown",
                "incomplete enumeration must not falsely mark unseen accounts as missing"
            );
            mgr.shutdown_all().await;
        }

        // Case D: Valid existing catalog with 3 accounts + non-canonical keys + 1 true canonical orphan:
        // - All 3 accounts warm to "saved" via list_attrs with 0 contains() calls;
        // - Non-canonical `.../01`, `.../+1`, future role, and unrelated keys are NEVER deleted,
        //   AND `.../01` does NOT delete live `.../1`;
        // - Only the exact canonical orphan is deleted!
        {
            let (_dir, config_dir) = make_secure_config_dir();
            let store = Arc::new(TrackingStore {
                inner: crate::credential::MemoryCredentialStore::new(),
                complete: AtomicBool::new(true),
                deleted_attrs: Mutex::new(Vec::new()),
                contains_calls: AtomicUsize::new(0),
            });
            let id1 = account_catalog::generate_account_id();
            let id2 = account_catalog::generate_account_id();
            let id3 = account_catalog::generate_account_id();
            let mut catalog = AccountCatalog::empty();
            for (idx, id) in [&id1, &id2, &id3].iter().enumerate() {
                catalog
                    .profiles
                    .push(make_disabled_imap_profile(id, &format!("acct{idx}"), 1));
                store
                    .inner
                    .save(&CredentialKey::new((*id).clone(), CredentialRole::Incoming, 1), b"pw")
                    .unwrap();
            }

            // Inject non-canonical keys (including leading-zero colliding with live id1 rev 1!)
            let lz_attr = format!("{id1}/incoming/01");
            let plus_attr = format!("{id2}/incoming/+1");
            let future_attr = format!("{id3}/future_role/1");
            let foreign_attr = "unrelated-third-party-key".to_string();
            for attr in [&lz_attr, &plus_attr, &future_attr, &foreign_attr] {
                store.inner.insert_raw_attr(attr.clone(), b"preserve-me");
            }

            let true_orphan =
                CredentialKey::new(account_catalog::generate_account_id(), CredentialRole::Outgoing, 5);
            store.inner.save(&true_orphan, b"stale-orphan").unwrap();

            let ctx = Context::new();
            let mgr = AccountManager::start_with_store_oauth_and_origin(
                &ctx,
                ManagedAccountsOptions {
                    catalog_path: config_dir.join("accounts.toml"),
                },
                LoadedCatalog::existing(catalog),
                Arc::new(Accounts::empty()),
                Vec::new(),
                store.clone(),
                Arc::new(OAuth2ProviderRegistry::builtin()),
                false,
            )
            .unwrap();

            assert_eq!(
                *store.deleted_attrs.lock().unwrap(),
                vec![true_orphan.attr_account()],
                "ONLY the exact canonical orphan may be deleted"
            );
            assert!(store.inner.has_raw_attr(&lz_attr));
            assert!(store.inner.has_raw_attr(&plus_attr));
            assert!(store.inner.has_raw_attr(&future_attr));
            assert!(store.inner.has_raw_attr(&foreign_attr));
            // Live id1/incoming/1 must survive intact despite id1/incoming/01!
            assert!(store
                .inner
                .contains(&CredentialKey::new(id1.clone(), CredentialRole::Incoming, 1))
                .unwrap());

            let views = mgr.profiles_view(false);
            assert_eq!(views.len(), 3);
            for id in [&id1, &id2, &id3] {
                assert_eq!(
                    views.iter().find(|v| &v.id == id).unwrap().credentials.incoming,
                    "saved"
                );
            }
            assert_eq!(
                store.contains_calls.load(Ordering::SeqCst),
                0,
                "list_attrs must warm all 3 accounts with 0 contains() calls"
            );
            mgr.shutdown_all().await;
        }
    }

    /// Deliverable 2: stale background presence refresh MUST NOT overwrite a newer authoritative
    /// state or an intervening invalidation / global reset (epoch/rev guard).
    #[tokio::test(flavor = "current_thread")]
    async fn cache_only_profiles_view_epoch_rev_guard_discards_stale_background_refresh() {
        use std::time::Duration;

        struct StaleContainsStore {
            inner: crate::credential::MemoryCredentialStore,
            entered: Mutex<Option<std::sync::mpsc::SyncSender<()>>>,
            release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            forced_result: AtomicBool,
        }

        impl CredentialStore for StaleContainsStore {
            fn save(&self, key: &CredentialKey, secret: &[u8]) -> Result<(), CredentialError> {
                self.inner.save(key, secret)
            }

            fn load(&self, key: &CredentialKey) -> Result<SecretBuffer, CredentialError> {
                self.inner.load(key)
            }

            fn delete(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
                self.inner.delete(key)
            }

            fn list_attrs(&self) -> Result<Vec<String>, CredentialError> {
                self.inner.list_attrs()
            }

            fn contains(&self, _key: &CredentialKey) -> Result<bool, CredentialError> {
                if let Some(tx) = self.entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release.lock().unwrap().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
                Ok(self.forced_result.load(Ordering::Acquire))
            }
        }

        let (_dir, config_dir) = make_secure_config_dir();
        let id = account_catalog::generate_account_id();
        let key = CredentialKey::new(&id, CredentialRole::Incoming, 1);
        let mut catalog = AccountCatalog::empty();
        catalog.profiles.push(make_disabled_imap_profile(&id, "stale", 1));

        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let store = Arc::new(StaleContainsStore {
            inner: crate::credential::MemoryCredentialStore::new(),
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(Some(release_rx)),
            forced_result: AtomicBool::new(false), // Stale probe will report "missing"
        });

        let ctx = Context::new();
        let mgr = AccountManager::start_with_store_oauth_and_origin(
            &ctx,
            ManagedAccountsOptions {
                catalog_path: config_dir.join("accounts.toml"),
            },
            LoadedCatalog::existing(catalog),
            Arc::new(Accounts::empty()),
            Vec::new(),
            store.clone(),
            Arc::new(OAuth2ProviderRegistry::builtin()),
            false,
        )
        .unwrap();

        // Invalidate cache so `profiles_view` returns "unknown" and kicks off background `contains()`.
        mgr.invalidate_credential_presence(&key);
        let v1 = mgr.profiles_view(false);
        assert_eq!(v1[0].credentials.incoming, "unknown");

        // Wait until background refresh is paused inside `contains()`.
        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("background refresh entered contains()")
        })
        .await
        .unwrap();

        // While stale `contains()` (which will return `false` -> "missing") is still in flight,
        // save a fresh credential (bumps per-key `rev` and records authoritative `Saved`).
        mgr.save_credential_blocking(key.clone(), b"fresh-secret".to_vec())
            .await
            .unwrap();
        assert_eq!(mgr.profiles_view(false)[0].credentials.incoming, "saved");

        // Release stale background `contains()` and let it finish: MUST NOT overwrite "saved"!
        release_tx.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            mgr.profiles_view(false)[0].credentials.incoming,
            "saved",
            "stale background contains() must NOT overwrite newer authoritative Saved state"
        );

        mgr.shutdown_all().await;
    }

    /// Deliverable 6:
    /// - Post-rename `sync_dir` failure MUST preserve staged credentials (disk `accounts.toml` already references them);
    /// - `restore_catalog` failure on `mount_runtime` error MUST preserve staged credentials;
    /// - Second concurrent `AccountManager` on same `accounts.toml` fails closed on `CatalogLock`.
    #[tokio::test(flavor = "current_thread")]
    async fn post_rename_sync_dir_and_restore_catalog_failures_preserve_staged_credentials() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        std::env::set_var("MAILD_TEST_ACCEPT_INVALID_CERTS", "1");

        // Minimal loopback TLS IMAP server for create_account probe.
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
        let imap_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        let imap_task = tokio::spawn(async move {
            while let Ok((tcp, _)) = imap_listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let (r, mut w) = tokio::io::split(tls);
                    let mut lines = BufReader::new(r).lines();
                    let _ = w.write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] mock\r\n").await;
                    while let Ok(Some(line)) = lines.next_line().await {
                        let tag = line.split_whitespace().next().unwrap_or("A0");
                        let upper = line.to_ascii_uppercase();
                        if upper.contains("CAPABILITY") {
                            let _ = w.write_all(b"* CAPABILITY IMAP4rev1 IDLE\r\n").await;
                            let _ = w.write_all(format!("{tag} OK CAPABILITY\r\n").as_bytes()).await;
                        } else if upper.contains("LOGOUT") {
                            let _ = w.write_all(b"* BYE\r\n").await;
                            let _ = w.write_all(format!("{tag} OK LOGOUT\r\n").as_bytes()).await;
                            break;
                        } else {
                            let _ = w.write_all(format!("{tag} OK done\r\n").as_bytes()).await;
                        }
                    }
                });
            }
        });

        let (_dir, config_dir) = make_secure_config_dir();
        let catalog_path = config_dir.join("accounts.toml");
        let store = Arc::new(crate::credential::MemoryCredentialStore::new());
        let ctx = Context::new();
        let mgr = AccountManager::start_with_store_and_oauth(
            &ctx,
            ManagedAccountsOptions {
                catalog_path: catalog_path.clone(),
            },
            AccountCatalog::empty(),
            Arc::new(Accounts::empty()),
            Vec::new(),
            store.clone(),
            Arc::new(OAuth2ProviderRegistry::builtin()),
        )
        .unwrap();

        // Exclusive CatalogLock prevents a second concurrent AccountManager on the same catalog_path.
        let second_err = AccountManager::start_with_store_and_oauth(
            &Context::new(),
            ManagedAccountsOptions {
                catalog_path: catalog_path.clone(),
            },
            AccountCatalog::empty(),
            Arc::new(Accounts::empty()),
            Vec::new(),
            Arc::new(crate::credential::MemoryCredentialStore::new()),
            Arc::new(OAuth2ProviderRegistry::builtin()),
        )
        .err()
        .expect("second AccountManager on same accounts.toml must fail on CatalogLock");
        assert!(second_err.contains("锁"), "unexpected error: {second_err}");

        // 1. Inject post-rename sync_dir error: rename commits accounts.toml on disk, so staged
        //    credentials MUST survive!
        account_catalog::inject_post_rename_sync_dir_error_for(&config_dir);
        let err = mgr
            .create_account(
                AccountDraft {
                    display_name: "PostRename".into(),
                    address: "postrename@example.test".into(),
                    incoming: IncomingSettings::Imap {
                        server: "127.0.0.1".into(),
                        port: imap_port,
                        security: crate::account_catalog::SecurityMode::Implicit,
                        username: "postrename@example.test".into(),
                        mailbox: "INBOX".into(),
                        idle: true,
                        poll_secs: 60,
                        auth: AuthMethod::Password,
                    },
                    outgoing: None,
                },
                AccountCredentials {
                    incoming: b"survive-post-rename".to_vec(),
                    outgoing: None,
                },
            )
            .await
            .unwrap_err();
        account_catalog::clear_injected_sync_dir_error_for(&config_dir);
        assert!(matches!(err, ManagerError::Internal(_)), "{err:?}");

        let on_disk = account_catalog::load_catalog(&catalog_path).unwrap().unwrap();
        assert_eq!(on_disk.profiles.len(), 1);
        let survived_key = CredentialKey::new(
            on_disk.profiles[0].id.clone(),
            CredentialRole::Incoming,
            on_disk.profiles[0].incoming_credential_revision.unwrap(),
        );
        assert_eq!(
            store.load(&survived_key).unwrap().expose(),
            b"survive-post-rename",
            "staged credential MUST survive post-rename sync_dir failure!"
        );

        // 2. Inject restore_catalog failure when mount_runtime fails (idle=false without Scheduler
        //    plugin causes mount_runtime to fail AFTER publish succeeds): staged credential MUST survive
        //    if restore_catalog fails!
        // Use a fresh manager whose publish succeeds, then inject sync_dir error during restore_catalog
        // by wrapping via a read-only config_dir? Even simpler: inject sync_dir error on a second dir
        // ONLY after publish? Wait: we can inject via a fresh manager and check that if restore_catalog
        // fails (e.g. non-writable/injected sync_dir error), staged creds survive.
        let (_dir2, config_dir2) = make_secure_config_dir();
        let catalog_path2 = config_dir2.join("accounts.toml");
        let store2 = Arc::new(crate::credential::MemoryCredentialStore::new());
        let ctx2 = Context::new(); // No Scheduler plugin -> idle: false mount_runtime returns Err!
        let mgr2 = AccountManager::start_with_store_and_oauth(
            &ctx2,
            ManagedAccountsOptions {
                catalog_path: catalog_path2.clone(),
            },
            AccountCatalog::empty(),
            Arc::new(Accounts::empty()),
            Vec::new(),
            store2.clone(),
            Arc::new(OAuth2ProviderRegistry::builtin()),
        )
        .unwrap();
        // Verify: when mount_runtime fails AND restore_catalog succeeds, staged credential IS cleaned up.
        let mount_err = mgr2
            .create_account(
                AccountDraft {
                    display_name: "NoScheduler".into(),
                    address: "nosched@example.test".into(),
                    incoming: IncomingSettings::Imap {
                        server: "127.0.0.1".into(),
                        port: imap_port,
                        security: crate::account_catalog::SecurityMode::Implicit,
                        username: "nosched@example.test".into(),
                        mailbox: "INBOX".into(),
                        idle: false,
                        poll_secs: 60,
                        auth: AuthMethod::Password,
                    },
                    outgoing: None,
                },
                AccountCredentials {
                    incoming: b"rollback-ok".to_vec(),
                    outgoing: None,
                },
            )
            .await
            .unwrap_err();
        assert!(mount_err.to_string().contains("scheduler"), "{mount_err}");
        assert!(
            store2.list_attrs().unwrap().is_empty(),
            "when restore_catalog succeeds, staged credential is cleanly rolled back"
        );

        // 3. When mount_runtime fails AND restore_catalog fails (skip 1st sync_dir for initial
        //    publish, fail 2nd sync_dir inside restore_catalog_confirmed), staged credential MUST survive!
        account_catalog::inject_post_rename_sync_dir_error_after_skips_for(&config_dir2, 1);
        let mount_err2 = mgr2
            .create_account(
                AccountDraft {
                    display_name: "RestoreFailed".into(),
                    address: "restorefail@example.test".into(),
                    incoming: IncomingSettings::Imap {
                        server: "127.0.0.1".into(),
                        port: imap_port,
                        security: crate::account_catalog::SecurityMode::Implicit,
                        username: "restorefail@example.test".into(),
                        mailbox: "INBOX".into(),
                        idle: false,
                        poll_secs: 60,
                        auth: AuthMethod::Password,
                    },
                    outgoing: None,
                },
                AccountCredentials {
                    incoming: b"must-survive-restore-fail".to_vec(),
                    outgoing: None,
                },
            )
            .await
            .unwrap_err();
        account_catalog::clear_injected_sync_dir_error_for(&config_dir2);
        assert!(mount_err2.to_string().contains("scheduler"), "{mount_err2}");
        assert_eq!(
            store2.list_attrs().unwrap().len(),
            1,
            "when restore_catalog fails, staged credential MUST NOT be deleted!"
        );

        mgr.shutdown_all().await;
        mgr2.shutdown_all().await;
        imap_task.abort();
    }

    /// PR 2 回归：
    /// - 锁定态 `MigratingStore` 启动时 `sweep_orphan_credentials` 触发 0 次 KEK 弹窗、删除 0 条条目；
    /// - 解锁态 `MigratingStore` 下 `sweep_orphan_credentials` 通过 `queue_orphan_prune` 延迟裁剪保险库孤儿，
    ///   绝不误触旧钥匙串条目，且 `save()` 复用同键时保留活键；
    /// - 孤立保险库（0 KEK 副本）在 `profiles_view` 汇报 `"missing"`。
    #[tokio::test(flavor = "current_thread")]
    async fn migrating_store_sweep_never_prompts_kek_deletes_zero_while_locked_and_queues_vault_orphans(
    ) {
        use crate::credential_kek::MemoryKekProvider;
        use crate::credential_migrating::test_support::{
            MemoryLegacyKeychain, SharedMemoryKek, SharedMemoryLegacy,
        };
        use crate::credential_migrating::MigratingStore;

        // 1. Locked MigratingStore at startup: 0 KEK prompts, 0 deletes (neither vault nor legacy!).
        let (_dir, config_dir) = make_secure_config_dir();
        let catalog_path = config_dir.join("accounts.toml");
        let vault_path = config_dir.join("credentials.vault");
        let kek = Arc::new(MemoryKekProvider::new("build-v1"));
        let legacy = Arc::new(MemoryLegacyKeychain::new());

        let live_id = account_catalog::generate_account_id();
        let live_key = CredentialKey::new(&live_id, CredentialRole::Incoming, 1);
        let vault_orphan = CredentialKey::new(
            account_catalog::generate_account_id(),
            CredentialRole::Incoming,
            1,
        );
        let legacy_orphan = CredentialKey::new(
            account_catalog::generate_account_id(),
            CredentialRole::Outgoing,
            3,
        );

        let seed_store = MigratingStore::new(
            vault_path.clone(),
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );
        seed_store.save(&live_key, b"live-secret").unwrap();
        seed_store.save(&vault_orphan, b"vault-orphan").unwrap();
        legacy.seed(&legacy_orphan, b"legacy-orphan", 100);

        // Restart on new build (build-v2) with locked vault!
        kek.set_current_owner("build-v2");
        kek.reset_counters();
        legacy.reset_counters();

        let locked_store = Arc::new(MigratingStore::new(
            vault_path.clone(),
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        ));
        let mut catalog = AccountCatalog::empty();
        catalog
            .profiles
            .push(make_disabled_imap_profile(&live_id, "locked-live", 1));

        let ctx = Context::new();
        let mgr = AccountManager::start_with_store_oauth_and_origin(
            &ctx,
            ManagedAccountsOptions {
                catalog_path: catalog_path.clone(),
            },
            LoadedCatalog::existing(catalog.clone()),
            Arc::new(Accounts::empty()),
            Vec::new(),
            locked_store.clone(),
            Arc::new(OAuth2ProviderRegistry::builtin()),
            false,
        )
        .unwrap();

        assert_eq!(kek.prompt_count(), 0, "sweep must NEVER prompt KEK");
        assert_eq!(kek.own_read_count(), 0, "sweep must NEVER unlock KEK");
        assert_eq!(
            legacy.delete_count(),
            0,
            "sweep must delete 0 items while vault is locked (complete == false)"
        );
        assert!(legacy.has_attr(&legacy_orphan.attr_account()));
        assert_eq!(
            mgr.profiles_view(false)[0].credentials.incoming,
            "unknown",
            "locked vault-only key must report unknown before unlock"
        );
        // Unlock vault via load -> PresenceCache transitions "unknown" -> "saved" automatically!
        assert_eq!(
            mgr.load_credential_blocking(live_key.clone())
                .await
                .unwrap()
                .expose(),
            b"live-secret"
        );
        assert_eq!(
            mgr.profiles_view(false)[0].credentials.incoming,
            "saved",
            "PresenceCache must transition unknown -> saved upon vault unlock without polling"
        );
        // Verify vault_orphan was NOT deleted while locked!
        assert_eq!(
            locked_store.load(&vault_orphan).unwrap().expose(),
            b"vault-orphan"
        );
        mgr.shutdown_all().await;
        assert!(
            !locked_store.vault().is_unlocked(),
            "shutdown_all MUST call lock_session() to zeroize in-memory KEK"
        );

        // 2. Unlocked MigratingStore: sweep queues vault_orphan via queue_orphan_prune without
        //    calling legacy.delete; next authenticated load prunes vault_orphan while legacy untouched.
        kek.set_current_owner("build-v2");
        legacy.reset_counters();
        assert_eq!(locked_store.load(&live_key).unwrap().expose(), b"live-secret");
        let ctx2 = Context::new();
        let mgr2 = AccountManager::start_with_store_oauth_and_origin(
            &ctx2,
            ManagedAccountsOptions {
                catalog_path: catalog_path.clone(),
            },
            LoadedCatalog::existing(catalog.clone()),
            Arc::new(Accounts::empty()),
            Vec::new(),
            locked_store.clone(),
            Arc::new(OAuth2ProviderRegistry::builtin()),
            false,
        )
        .unwrap();
        assert_eq!(
            legacy.delete_count(),
            0,
            "deferred-prune sweep must NOT pass mixed listing to legacy delete loop"
        );
        // Next authenticated load applies deferred prune of vault_orphan.
        assert_eq!(locked_store.load(&live_key).unwrap().expose(), b"live-secret");
        assert_eq!(
            locked_store.load(&vault_orphan).unwrap_err().kind(),
            CredentialErrorKind::NotFound
        );
        assert!(legacy.has_attr(&legacy_orphan.attr_account()));
        mgr2.shutdown_all().await;

        // 3. Orphaned vault (KekMissing, 0 KEK copies): profiles_view reports "missing"!
        kek.wipe_all_copies();
        let orphan_store = Arc::new(MigratingStore::new(
            vault_path,
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        ));
        let ctx3 = Context::new();
        let mgr3 = AccountManager::start_with_store_oauth_and_origin(
            &ctx3,
            ManagedAccountsOptions { catalog_path },
            LoadedCatalog::existing(catalog),
            Arc::new(Accounts::empty()),
            Vec::new(),
            orphan_store,
            Arc::new(OAuth2ProviderRegistry::builtin()),
            false,
        )
        .unwrap();
        assert_eq!(
            mgr3.profiles_view_async(false).await[0].credentials.incoming,
            "missing",
            "orphaned vault with 0 KEK copies must report missing"
        );
        mgr3.shutdown_all().await;
    }

    /// PR 2 回归：粘性 KEK 失败（1 次弹窗覆盖多账号）+ Password 与 OAuth 两类账户的 `user_retry`
    /// 均能解除粘性态、解锁 KEK 后自动唤醒其余被挂起的 `CredentialLocked` 账户、同步更新
    /// `PresenceCache`（含禁用账户 `"unknown" -> "saved"`），并在关停时清零 KEK。
    #[tokio::test(flavor = "current_thread")]
    async fn sticky_kek_failure_resumes_all_halted_password_and_oauth_accounts_on_user_retry() {
        use std::sync::atomic::AtomicUsize;
        use std::time::Duration;
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

        use crate::credential_kek::{KekFault, MemoryKekProvider};
        use crate::credential_migrating::test_support::{
            MemoryLegacyKeychain, SharedMemoryKek, SharedMemoryLegacy,
        };
        use crate::credential_migrating::MigratingStore;
        use crate::oauth::{
            ApprovedEndpoint, ClientIdFormat, OAuth2ProviderSpec, OAuthHttpsEndpoint,
        };

        std::env::set_var("MAILD_TEST_ACCEPT_INVALID_CERTS", "1");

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

        // Minimal loopback OAuth token server.
        let oauth_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let oauth_port = oauth_listener.local_addr().unwrap().port();
        let oauth_acceptor = acceptor.clone();
        let oauth_srv = tokio::spawn(async move {
            while let Ok((tcp, _)) = oauth_listener.accept().await {
                let acceptor = oauth_acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut buf = [0u8; 4096];
                    let _ = tls.read(&mut buf).await;
                    let body = r#"{"access_token":"at-ok","refresh_token":"rt-v1","expires_in":3600,"token_type":"Bearer","scope":"imap"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.flush().await;
                });
            }
        });

        // Minimal loopback TLS IMAP server accepting both LOGIN and AUTHENTICATE XOAUTH2.
        let imap_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        let imap_logins = Arc::new(AtomicUsize::new(0));
        let imap_logins_srv = Arc::clone(&imap_logins);
        let imap_srv = tokio::spawn(async move {
            while let Ok((tcp, _)) = imap_listener.accept().await {
                let acceptor = acceptor.clone();
                let logins = Arc::clone(&imap_logins_srv);
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let (r, mut w) = tokio::io::split(tls);
                    let mut lines = BufReader::new(r).lines();
                    let _ = w
                        .write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE AUTH=XOAUTH2] mock\r\n")
                        .await;
                    while let Ok(Some(line)) = lines.next_line().await {
                        let tag = line.split_whitespace().next().unwrap_or("A0");
                        let upper = line.to_ascii_uppercase();
                        if upper.contains("LOGIN") || upper.contains("AUTHENTICATE") {
                            logins.fetch_add(1, Ordering::SeqCst);
                            let _ = w.write_all(format!("{tag} OK AUTH\r\n").as_bytes()).await;
                        } else if upper.contains("SELECT") {
                            let _ = w.write_all(b"* 0 EXISTS\r\n* OK [UIDVALIDITY 1]\r\n").await;
                            let _ = w.write_all(format!("{tag} OK [READ-WRITE] SELECT\r\n").as_bytes()).await;
                        } else if upper.contains("IDLE") {
                            let _ = w.write_all(b"+ idling\r\n").await;
                        } else if upper == "DONE" {
                            let _ = w.write_all(b"A0 OK IDLE done\r\n").await;
                        } else if upper.contains("LOGOUT") {
                            let _ = w.write_all(b"* BYE\r\n").await;
                            let _ = w.write_all(format!("{tag} OK LOGOUT\r\n").as_bytes()).await;
                            break;
                        } else {
                            let _ = w.write_all(format!("{tag} OK ok\r\n").as_bytes()).await;
                        }
                    }
                });
            }
        });

        let mut spec = OAuth2ProviderSpec::microsoft();
        spec.id = "test_sticky_oauth".into();
        spec.token_endpoint = OAuthHttpsEndpoint::new("127.0.0.1", oauth_port, "/token");
        spec.default_client_id = Some("client-sticky".into());
        spec.client_id_env_var = None;
        spec.client_id_format = ClientIdFormat::NonEmptyAscii;
        spec.scopes = vec!["imap".into()];
        spec.required_imap_scope = "imap".into();
        spec.required_smtp_scope = "imap".into();
        spec.approved_imap_endpoints = vec![ApprovedEndpoint::new(
            "127.0.0.1",
            imap_port,
            crate::account_catalog::SecurityMode::Implicit,
        )];
        spec.extra_root_ca_der = Some(cert.cert.der().to_vec());
        let oauth_registry = Arc::new(OAuth2ProviderRegistry::from_specs([spec]));

        for retry_via_oauth in [false, true] {
            let (_dir, config_dir) = make_secure_config_dir();
            let catalog_path = config_dir.join("accounts.toml");
            let vault_path = config_dir.join("credentials.vault");
            let kek = Arc::new(MemoryKekProvider::new("build-v1"));
            let legacy = Arc::new(MemoryLegacyKeychain::new());

            let pw1_id = account_catalog::generate_account_id();
            let pw2_id = account_catalog::generate_account_id();
            let oauth_id = account_catalog::generate_account_id();
            let disabled_id = account_catalog::generate_account_id();

            let seed = MigratingStore::new(
                vault_path.clone(),
                SharedMemoryKek(Arc::clone(&kek)),
                SharedMemoryLegacy(Arc::clone(&legacy)),
            );
            seed.save(&CredentialKey::new(&pw1_id, CredentialRole::Incoming, 1), b"pw1")
                .unwrap();
            seed.save(&CredentialKey::new(&pw2_id, CredentialRole::Incoming, 1), b"pw2")
                .unwrap();
            seed.save(
                &CredentialKey::new(&oauth_id, CredentialRole::OAuthRefresh, 1),
                b"rt-v1",
            )
            .unwrap();
            seed.save(
                &CredentialKey::new(&disabled_id, CredentialRole::Incoming, 1),
                b"pw-disabled",
            )
            .unwrap();

            // Upgrade to build-v2 and inject ONE UserCanceled on KEK read!
            kek.set_current_owner("build-v2");
            kek.reset_counters();
            kek.set_one_shot_read_fault(None, KekFault::UserCanceled);

            let store = Arc::new(MigratingStore::new(
                vault_path,
                SharedMemoryKek(Arc::clone(&kek)),
                SharedMemoryLegacy(Arc::clone(&legacy)),
            ));

            let make_enabled_pw = |id: &str, name: &str| AccountProfile {
                id: id.to_string(),
                revision: 1,
                display_name: name.to_string(),
                address: format!("{name}@example.test"),
                enabled: true,
                archived_at: None,
                incoming_credential_revision: Some(1),
                outgoing_credential_revision: None,
                oauth: None,
                incoming: IncomingSettings::Imap {
                    server: "127.0.0.1".into(),
                    port: imap_port,
                    security: crate::account_catalog::SecurityMode::Implicit,
                    username: format!("{name}@example.test"),
                    mailbox: "INBOX".into(),
                    idle: true,
                    poll_secs: 60,
                    auth: AuthMethod::Password,
                },
                outgoing: None,
            };
            let oauth_profile = AccountProfile {
                id: oauth_id.clone(),
                revision: 1,
                display_name: "oauth".into(),
                address: "oauth@example.test".into(),
                enabled: true,
                archived_at: None,
                incoming_credential_revision: None,
                outgoing_credential_revision: None,
                oauth: Some(OAuthAccountRef {
                    provider: "test_sticky_oauth".into(),
                    client_id: "client-sticky".into(),
                    issuer: "https://login.microsoftonline.com/test/v2.0".into(),
                    subject: "sub-sticky".into(),
                    credential_generation: 1,
                }),
                incoming: IncomingSettings::Imap {
                    server: "127.0.0.1".into(),
                    port: imap_port,
                    security: crate::account_catalog::SecurityMode::Implicit,
                    username: "oauth@example.test".into(),
                    mailbox: "INBOX".into(),
                    idle: true,
                    poll_secs: 60,
                    auth: AuthMethod::OAuth2,
                },
                outgoing: None,
            };

            let mut catalog = AccountCatalog::empty();
            catalog.profiles.push(make_enabled_pw(&pw1_id, "pw1"));
            catalog.profiles.push(make_enabled_pw(&pw2_id, "pw2"));
            catalog.profiles.push(oauth_profile);
            catalog
                .profiles
                .push(make_disabled_imap_profile(&disabled_id, "disabled", 1));

            let ctx = Context::new();
            let accounts = Arc::new(Accounts::empty());
            let mgr = AccountManager::start_with_store_oauth_and_origin(
                &ctx,
                ManagedAccountsOptions { catalog_path },
                LoadedCatalog::existing(catalog),
                Arc::clone(&accounts),
                Vec::new(),
                store.clone(),
                Arc::clone(&oauth_registry),
                false,
            )
            .unwrap();

            // Wait until ALL 3 enabled accounts enter Offline(CredentialLocked) halted state!
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let snap = accounts.snapshot();
                let all_halted = [&pw1_id, &pw2_id, &oauth_id].iter().all(|id| {
                    snap.iter().any(|(name, _, recv)| {
                        name == *id
                            && recv.is_credential_halted()
                            && recv.state().detail_code
                                == Some(AccountDetailCode::CredentialLocked)
                    })
                });
                if all_halted {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "all 3 accounts should halt on sticky KEK UserCanceled (retry_via_oauth={retry_via_oauth})"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(
                kek.prompt_count(),
                1,
                "ALL 3 accounts MUST share 1 single KEK prompt on Cancel"
            );
            assert!(store.has_sticky_failure());

            // Disabled account is still "unknown" while vault is locked.
            assert_eq!(
                mgr.profiles_view(false)
                    .into_iter()
                    .find(|v| v.id == disabled_id)
                    .unwrap()
                    .credentials
                    .incoming,
                "unknown"
            );

            // Trigger manual retry on EITHER Password account (pw1) OR OAuth account (oauth):
            // -> clears sticky KEK failure, unlocks KEK on 1 prompt, AND automatically resumes ALL
            //    other halted accounts (both password and OAuth)!
            let trigger_id = if retry_via_oauth { &oauth_id } else { &pw1_id };
            let target_recv = accounts
                .snapshot()
                .into_iter()
                .find(|(name, _, _)| name == trigger_id)
                .unwrap()
                .2;
            target_recv.trigger_sync();

            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let snap = accounts.snapshot();
                let all_online = [&pw1_id, &pw2_id, &oauth_id].iter().all(|id| {
                    snap.iter()
                        .any(|(name, _, recv)| name == *id && recv.is_online())
                });
                if all_online {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "ALL 3 accounts must come online after single user_retry (retry_via_oauth={retry_via_oauth})"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }

            assert_eq!(
                kek.prompt_count(),
                2,
                "unlock after user_retry must trigger 1 single KEK prompt across all 3 accounts"
            );
            assert!(!store.has_sticky_failure());
            assert!(store.vault().is_unlocked());

            // Disabled account's PresenceCache transitioned "unknown" -> "saved" on vault unlock!
            let views = mgr.profiles_view(false);
            for id in [&pw1_id, &pw2_id, &oauth_id, &disabled_id] {
                assert_eq!(
                    views.iter().find(|v| &v.id == id).unwrap().credentials.incoming,
                    "saved",
                    "account {id} must report saved after vault unlock"
                );
            }

            mgr.shutdown_all().await;
            assert!(
                !store.vault().is_unlocked(),
                "shutdown_all MUST zeroize in-memory KEK via lock_session()"
            );
        }

        oauth_srv.abort();
        imap_srv.abort();
    }

    /// PR 3 端到端回归：`AccountManager` + `StartupCredentialGate` 在启动期初始加载全部收敛后
    /// 自动调用 `after_startup_settled`：Launch #1 绝不删除旧条目，同构建 Launch #2（含单账户场景）
    /// 自动删除 `mdat` 一致的旧条目并推进 `S2 -> S3`，未解锁时零弹窗零删除。
    #[tokio::test(flavor = "current_thread")]
    async fn account_manager_startup_settled_runs_launch_two_legacy_cleanup_even_for_single_account(
    ) {
        use std::time::Duration;
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        use crate::credential_kek::MemoryKekProvider;
        use crate::credential_migrating::test_support::{
            MemoryLegacyKeychain, SharedMemoryKek, SharedMemoryLegacy,
        };
        use crate::credential_migrating::MigratingStore;
        use crate::credential_vault::RECORD_FLAG_MIGRATED_FROM_LEGACY;

        std::env::set_var("MAILD_TEST_ACCEPT_INVALID_CERTS", "1");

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
        let imap_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        let imap_srv = tokio::spawn(async move {
            while let Ok((tcp, _)) = imap_listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let (r, mut w) = tokio::io::split(tls);
                    let mut lines = BufReader::new(r).lines();
                    let _ = w.write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] mock\r\n").await;
                    while let Ok(Some(line)) = lines.next_line().await {
                        let tag = line.split_whitespace().next().unwrap_or("A0");
                        let upper = line.to_ascii_uppercase();
                        if upper.contains("SELECT") {
                            let _ = w.write_all(b"* 0 EXISTS\r\n* OK [UIDVALIDITY 1]\r\n").await;
                            let _ = w.write_all(format!("{tag} OK [READ-WRITE] SELECT\r\n").as_bytes()).await;
                        } else if upper.contains("IDLE") {
                            let _ = w.write_all(b"+ idling\r\n").await;
                        } else if upper == "DONE" {
                            let _ = w.write_all(b"A0 OK IDLE done\r\n").await;
                        } else if upper.contains("LOGOUT") {
                            let _ = w.write_all(b"* BYE\r\n").await;
                            let _ = w.write_all(format!("{tag} OK LOGOUT\r\n").as_bytes()).await;
                            break;
                        } else {
                            let _ = w.write_all(format!("{tag} OK ok\r\n").as_bytes()).await;
                        }
                    }
                });
            }
        });

        let (_dir, config_dir) = make_secure_config_dir();
        let catalog_path = config_dir.join("accounts.toml");
        let vault_path = config_dir.join("credentials.vault");
        let kek = Arc::new(MemoryKekProvider::new("build-v1"));
        let legacy = Arc::new(MemoryLegacyKeychain::new());

        let acct_id = account_catalog::generate_account_id();
        let key = CredentialKey::new(&acct_id, CredentialRole::Incoming, 1);
        legacy.seed(&key, b"pw-single", 1_700_000_555);

        let profile = AccountProfile {
            id: acct_id.clone(),
            revision: 1,
            display_name: "single".into(),
            address: "single@example.test".into(),
            enabled: true,
            archived_at: None,
            incoming_credential_revision: Some(1),
            outgoing_credential_revision: None,
            oauth: None,
            incoming: IncomingSettings::Imap {
                server: "127.0.0.1".into(),
                port: imap_port,
                security: crate::account_catalog::SecurityMode::Implicit,
                username: "single@example.test".into(),
                mailbox: "INBOX".into(),
                idle: true,
                poll_secs: 60,
                auth: AuthMethod::Password,
            },
            outgoing: None,
        };
        let mut catalog = AccountCatalog::empty();
        catalog.profiles.push(profile);

        // Launch #1: single enabled account migrates S0 -> S2; legacy MUST NOT be deleted in Launch #1!
        let store1 = Arc::new(MigratingStore::new(
            vault_path.clone(),
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        ));
        let ctx1 = Context::new();
        let accounts1 = Arc::new(Accounts::empty());
        let mgr1 = AccountManager::start_with_store_oauth_and_origin(
            &ctx1,
            ManagedAccountsOptions {
                catalog_path: catalog_path.clone(),
            },
            LoadedCatalog::existing(catalog.clone()),
            Arc::clone(&accounts1),
            Vec::new(),
            store1.clone(),
            Arc::new(OAuth2ProviderRegistry::builtin()),
            false,
        )
        .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !accounts1
            .snapshot()
            .iter()
            .any(|(name, _, recv)| name == &acct_id && recv.is_online())
        {
            assert!(tokio::time::Instant::now() < deadline, "launch #1 account did not come online");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Give startup_cleanup_task time to complete.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            legacy.has_attr(&key.attr_account()),
            "Launch #1 MUST NOT delete legacy Keychain item"
        );
        assert_eq!(legacy.delete_count(), 0);
        mgr1.shutdown_all().await;

        // Launch #2 (same build, single account): after startup load settles, cleanup automatically
        // deletes legacy item and transitions vault record S2 -> S3!
        let store2 = Arc::new(MigratingStore::new(
            vault_path,
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        ));
        let ctx2 = Context::new();
        let accounts2 = Arc::new(Accounts::empty());
        let mgr2 = AccountManager::start_with_store_oauth_and_origin(
            &ctx2,
            ManagedAccountsOptions { catalog_path },
            LoadedCatalog::existing(catalog),
            Arc::clone(&accounts2),
            Vec::new(),
            store2.clone(),
            Arc::new(OAuth2ProviderRegistry::builtin()),
            false,
        )
        .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while legacy.has_attr(&key.attr_account()) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "Launch #2 startup_cleanup_task must automatically delete legacy item even for 1 account"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(legacy.delete_count(), 1);
        assert_eq!(
            store2.vault().load_record(&key).unwrap().flags & RECORD_FLAG_MIGRATED_FROM_LEGACY,
            0,
            "Launch #2 cleanup must clear FLAG_HAS_LEGACY (S2 -> S3)"
        );

        mgr2.shutdown_all().await;
        imap_srv.abort();
    }
}
