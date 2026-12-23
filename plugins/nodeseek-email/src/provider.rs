use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use maild_client::{
    DiscoveryOptions, Endpoint, Incoming, JsonRpcError, ProxyConfigResult, StreamReader,
    StreamWriter, TransportProbeRequest, TransportReceiveRequest, TransportSendRequest,
};
use maild_proxy::{ProxyConfig, SystemProxySnapshot};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::time::Instant;
use zeroize::Zeroizing;

use crate::api::ApiClient;
use crate::error::{AppError, AppResult, ErrorCode};
use crate::proxy::{
    convert_client_proxy_result, convert_proxy_event, event_requires_secret_fetch,
    PluginProxyStore, ProxySnapshot,
};
use crate::secret::{PlatformSecretStore, SecretStore as _};
use crate::state::{canonicalize_address, MailboxBinding, StateStore};

const INVALID_PARAMS: i64 = -32602;
const METHOD_NOT_FOUND: i64 = -32601;
const PROVIDER_ERROR: i64 = -32050;
const DELIVERY_UNKNOWN: i64 = -32051;
const RATE_LIMITED: i64 = -32052;
const RECEIVE_OPERATION_TIMEOUT: Duration = Duration::from_secs(40);
const RECEIVE_RETURN_RESERVE: Duration = Duration::from_secs(8);
const PROXY_IPC_FETCH_TIMEOUT: Duration = Duration::from_secs(2);
const INIT_READY_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_DEFERRED_FRAMES: usize = 16;

pub struct ProviderRuntime {
    api: Arc<ApiClient>,
    state: StateStore,
    proxy_store: Option<Arc<PluginProxyStore>>,
    last_override_stamp: Arc<Mutex<Option<(SystemTime, u64)>>>,
}

impl ProviderRuntime {
    pub fn production() -> AppResult<Self> {
        Self::production_with_proxy(None)
    }

    /// Construct a production runtime, building `reqwest::Client` exactly once with the
    /// daemon-supplied global proxy config when available (falling back to OS detection only
    /// when talking to an older daemon without `getProxyConfig`).
    pub fn production_with_proxy(
        global_proxy: Option<(ProxyConfig, SystemProxySnapshot)>,
    ) -> AppResult<Self> {
        let secret = PlatformSecretStore.load()?;
        let state = StateStore::discover()?;
        let proxy_store = PluginProxyStore::discover().ok();
        let last_stamp = proxy_store.as_ref().and_then(PluginProxyStore::file_stamp);
        let plugin_override = proxy_store
            .as_ref()
            .and_then(|store| store.load().ok())
            .map(|settings| settings.proxy_override)
            .unwrap_or_default();
        let base_proxy = match global_proxy {
            Some((config, system)) => ProxySnapshot::from_global(config, system),
            None => ProxySnapshot::default_system(),
        };
        let proxy_snapshot = base_proxy.with_override(plugin_override);
        Ok(Self {
            api: Arc::new(ApiClient::production_with_proxy(secret, proxy_snapshot)?),
            state,
            proxy_store: proxy_store.map(Arc::new),
            last_override_stamp: Arc::new(Mutex::new(last_stamp)),
        })
    }

    #[cfg(any(test, debug_assertions))]
    pub fn for_test(
        api: ApiClient,
        state: StateStore,
        proxy_store: Option<PluginProxyStore>,
    ) -> Self {
        let last_stamp = proxy_store.as_ref().and_then(PluginProxyStore::file_stamp);
        Self {
            api: Arc::new(api),
            state,
            proxy_store: proxy_store.map(Arc::new),
            last_override_stamp: Arc::new(Mutex::new(last_stamp)),
        }
    }

    /// Hot-reload inherited global proxy configuration while preserving any plugin-level override.
    pub fn update_global_proxy(&self, config: ProxyConfig, system: SystemProxySnapshot) {
        if let Err(error) = self.api.update_global_proxy(config, system) {
            eprintln!("nodeseek-email-provider: 更新全局代理失败: {error}");
        }
    }

    /// Offload `reqwest::Client` rebuild off the `current_thread` Tokio reactor.
    async fn update_global_proxy_async(&self, config: ProxyConfig, system: SystemProxySnapshot) {
        let api = Arc::clone(&self.api);
        let outcome = tokio::task::spawn_blocking(move || api.update_global_proxy(config, system))
            .await;
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                eprintln!("nodeseek-email-provider: 更新全局代理失败: {error}");
            }
            Err(_) => {
                eprintln!("nodeseek-email-provider: 更新全局代理后台任务异常终止");
            }
        }
    }

    /// Check if `proxy_override.json` was updated externally (e.g. from UI or CLI) and reload it
    /// on the blocking pool so disk I/O and `reqwest::Client` rebuilds never stall the reactor.
    async fn refresh_local_override_async(&self) {
        let Some(store) = self.proxy_store.as_ref().map(Arc::clone) else {
            return;
        };
        let last_override_stamp = Arc::clone(&self.last_override_stamp);
        let api = Arc::clone(&self.api);
        let _ = tokio::task::spawn_blocking(move || {
            let stamp = store.file_stamp();
            let mut last = last_override_stamp
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *last == stamp {
                return;
            }
            *last = stamp;
            drop(last);
            if let Ok(settings) = store.load() {
                if let Err(error) = api.update_plugin_override(settings.proxy_override) {
                    eprintln!("nodeseek-email-provider: 更新插件代理覆盖失败: {error}");
                }
            }
        })
        .await;
    }

    /// Offload synchronous SQLite operations onto Tokio's blocking pool so reads, timers, and
    /// deadline cancellations on the `current_thread` runtime never stall.
    async fn run_state_blocking<T, F>(&self, op: F) -> AppResult<T>
    where
        T: Send + 'static,
        F: FnOnce(StateStore) -> AppResult<T> + Send + 'static,
    {
        let state = self.state.clone();
        tokio::task::spawn_blocking(move || op(state))
            .await
            .map_err(|_| AppError::state())?
    }

    pub async fn handle(&self, method: &str, params: Value) -> Result<Value, JsonRpcError> {
        self.refresh_local_override_async().await;
        match method {
            "transport/probe" => self.probe(parse_params(params)?).await,
            "transport/receive" => self.receive(parse_params(params)?).await,
            "transport/send" => self.send(parse_params(params)?).await,
            _ => Err(JsonRpcError {
                code: METHOD_NOT_FOUND,
                message: "provider 方法不存在".into(),
                data: None,
            }),
        }
    }

    async fn probe(&self, params: ProbeParams) -> Result<Value, JsonRpcError> {
        if !matches!(params.direction.as_str(), "incoming" | "outgoing") {
            return Err(invalid_params());
        }
        let mailbox = if params.account.is_empty() {
            let address = canonicalize_address(&params.address).map_err(provider_error)?;
            let address_for_state = address.clone();
            if self
                .run_state_blocking(move |state| state.binding_for_address(&address_for_state))
                .await
                .map_err(provider_error)?
                .is_some()
            {
                return Err(provider_error(AppError::new(
                    ErrorCode::Conflict,
                    "远端邮箱仍绑定到另一个本地账户；确认旧账户已归档后先解除本地导入",
                )));
            }
            self.api
                .resolve_mailbox(&address)
                .await
                .map_err(provider_error)?
        } else {
            self.probe_existing_mailbox(&params.account, &params.address)
                .await
                .map_err(provider_error)?
        };
        if params.direction == "outgoing" && mailbox.send_disabled == Some(true) {
            return Err(provider_error(AppError::new(
                ErrorCode::Forbidden,
                "该 NodeSeek Email 邮箱已禁用发信",
            )));
        }
        Ok(json!({
            "ok": true,
            "stage": "provider",
            "detail": "NodeSeek Email provider 可用"
        }))
    }

    async fn receive(&self, params: ReceiveParams) -> Result<Value, JsonRpcError> {
        self.receive_with_budget(params, RECEIVE_OPERATION_TIMEOUT, RECEIVE_RETURN_RESERVE)
            .await
    }

    async fn receive_with_budget(
        &self,
        params: ReceiveParams,
        operation_timeout: Duration,
        return_reserve: Duration,
    ) -> Result<Value, JsonRpcError> {
        if operation_timeout.is_zero() || return_reserve >= operation_timeout {
            return Err(provider_error(receive_timeout()));
        }
        let started = Instant::now();
        let hard_deadline = started + operation_timeout;
        let work_deadline = hard_deadline - return_reserve;
        tokio::time::timeout_at(
            hard_deadline,
            self.receive_before_deadline(params, work_deadline),
        )
        .await
        .unwrap_or_else(|_| Err(provider_error(receive_timeout())))
    }

    async fn receive_before_deadline(
        &self,
        params: ReceiveParams,
        work_deadline: Instant,
    ) -> Result<Value, JsonRpcError> {
        let since = parse_cursor(&params.since_uid)?;
        let max = usize::try_from(params.max).map_err(|_| invalid_params())?;
        if max == 0 || max > 20 {
            return Err(invalid_params());
        }
        let binding = before_receive_deadline(
            work_deadline,
            self.checked_binding(&params.account, &params.address),
        )
        .await
        .map_err(provider_error)?;
        let account_for_pending = params.account.clone();
        let mut pending = before_receive_deadline(
            work_deadline,
            self.run_state_blocking(move |state| state.pending(&account_for_pending, since, max)),
        )
        .await
        .map_err(provider_error)?;
        // Drain already-discovered mail before spending a request on another list page. When the
        // queue is empty, advance exactly one persisted discovery page so large inboxes make
        // progress across polls without exhausting the shared rate budget before details begin.
        if pending.is_empty() {
            let account_for_offset = params.account.clone();
            let offset = before_receive_deadline(
                work_deadline,
                self.run_state_blocking(move |state| state.scan_offset(&account_for_offset)),
            )
            .await
            .map_err(provider_error)?;
            let page = before_receive_deadline(
                work_deadline,
                self.api.remote_mail_ids_page(binding.mailbox_id, offset),
            )
            .await
            .map_err(provider_error)?;
            let account_for_update = params.account.clone();
            let page_ids = page.ids;
            let next_offset = page.next_offset;
            pending = self
                .run_state_blocking(move |state| {
                    state.assign_remote_ids(&account_for_update, &page_ids)?;
                    state.set_scan_offset(&account_for_update, next_offset)?;
                    state.pending(&account_for_update, since, max)
                })
                .await
                .map_err(provider_error)?;
        }

        let mut messages = Vec::with_capacity(pending.len());
        for pending_mail in pending {
            let remote = match before_receive_deadline(
                work_deadline,
                self.api
                    .mail(binding.mailbox_id, pending_mail.remote_mail_id),
            )
            .await
            {
                Ok(remote) => remote,
                Err(error) if error.code() == ErrorCode::NotFound => {
                    let account_for_missing = params.account.clone();
                    let remote_mail_id = pending_mail.remote_mail_id;
                    self.run_state_blocking(move |state| {
                        state.mark_remote_missing(&account_for_missing, remote_mail_id)
                    })
                    .await
                    .map_err(provider_error)?;
                    continue;
                }
                Err(error) if should_return_partial(&error, messages.len()) => break,
                Err(error) => return Err(provider_error(error)),
            };
            let item = json!({
                "uid": pending_mail.synthetic_uid.to_string(),
                "sender": remote.sender,
                "recipient": remote.recipient,
                "subject": remote.subject,
                "body": remote.body_text,
                "received_at": remote.received_at,
            });
            messages.push(item);
            let candidate = json!({ "messages": messages });
            let encoded = serde_json::to_vec(&candidate).map_err(|_| {
                provider_error(AppError::new(
                    ErrorCode::InvalidResponse,
                    "无法编码 provider 接收响应",
                ))
            })?;
            if encoded.len() >= maild_client::MAX_FRAME_BYTES.saturating_sub(1024) {
                messages.pop();
                if messages.is_empty() {
                    return Err(provider_error(AppError::new(
                        ErrorCode::ResponseTooLarge,
                        "单封邮件超过 provider 响应安全上限",
                    )));
                }
                break;
            }
        }
        Ok(json!({ "messages": messages }))
    }

    async fn send(&self, params: SendParams) -> Result<Value, JsonRpcError> {
        ensure_primary_from(&params.from, &params.account_address).map_err(provider_error)?;
        let binding = self
            .checked_binding(&params.account, &params.account_address)
            .await
            .map_err(provider_error)?;
        let mailbox = self
            .checked_remote_mailbox(&binding)
            .await
            .map_err(provider_error)?;
        if mailbox.send_disabled == Some(true) {
            return Err(provider_error(AppError::new(
                ErrorCode::Forbidden,
                "该 NodeSeek Email 邮箱已禁用发信",
            )));
        }
        self.api
            .send_plain_text(
                binding.mailbox_id,
                &params.to,
                &params.subject,
                &params.body,
            )
            .await
            .map_err(provider_error)?;
        Ok(json!({ "ok": true }))
    }

    async fn checked_binding(&self, account: &str, address: &str) -> AppResult<MailboxBinding> {
        let address = canonicalize_address(address)?;
        let account_owned = account.to_owned();
        let binding = match self
            .run_state_blocking(move |state| state.binding(&account_owned))
            .await
        {
            Ok(binding) => binding,
            Err(error) if error.code() == ErrorCode::NotFound => {
                let mailbox = self.api.resolve_mailbox(&address).await?;
                let account_for_import = account.to_owned();
                let mailbox_address = mailbox.address;
                let mailbox_id = mailbox.id;
                self.run_state_blocking(move |state| {
                    state.import_mailbox(&account_for_import, &mailbox_address, mailbox_id)
                })
                .await?
            }
            Err(error) => return Err(error),
        };
        if binding.address != address {
            return Err(AppError::new(
                ErrorCode::Conflict,
                "宿主账户地址与导入的远端邮箱不一致",
            ));
        }
        Ok(binding)
    }

    /// Probing never imports a binding. Receive/send still establish it after the host has saved
    /// the account; a discarded editor must not reserve this remote mailbox in local state.
    async fn probe_existing_mailbox(
        &self,
        account: &str,
        address: &str,
    ) -> AppResult<crate::api::Mailbox> {
        let address = canonicalize_address(address)?;
        let account_owned = account.to_owned();
        match self
            .run_state_blocking(move |state| state.binding(&account_owned))
            .await
        {
            Ok(binding) => {
                if binding.address != address {
                    return Err(AppError::new(
                        ErrorCode::Conflict,
                        "宿主账户地址与导入的远端邮箱不一致",
                    ));
                }
                self.checked_remote_mailbox(&binding).await
            }
            Err(error) if error.code() == ErrorCode::NotFound => {
                let address_for_state = address.clone();
                if self
                    .run_state_blocking(move |state| state.binding_for_address(&address_for_state))
                    .await?
                    .is_some()
                {
                    return Err(AppError::new(
                        ErrorCode::Conflict,
                        "远端邮箱仍绑定到另一个本地账户",
                    ));
                }
                self.api.resolve_mailbox(&address).await
            }
            Err(error) => Err(error),
        }
    }

    async fn checked_remote_mailbox(
        &self,
        binding: &MailboxBinding,
    ) -> AppResult<crate::api::Mailbox> {
        let mailbox = self.api.mailbox(binding.mailbox_id).await?;
        if mailbox.address != binding.address {
            return Err(AppError::new(
                ErrorCode::Conflict,
                "远端邮箱身份与本地导入映射不一致",
            ));
        }
        Ok(mailbox)
    }
}

type RuntimeFactory = Arc<
    dyn Fn(Option<(ProxyConfig, SystemProxySnapshot)>) -> AppResult<ProviderRuntime> + Send + Sync,
>;

#[derive(Clone, Debug)]
enum ProxyPolicyState {
    /// Initial `getProxyConfig` has not completed yet; lazy init MUST wait before constructing
    /// `reqwest::Client` so no request ever runs with an uninitialized proxy policy.
    Pending,
    /// Authoritative global proxy policy delivered by the daemon (`getProxyConfig` or push).
    Daemon {
        generation: u64,
        policy: Box<(ProxyConfig, SystemProxySnapshot)>,
    },
    /// Older daemon without `getProxyConfig` (or initial fetch timed out): fall back to OS
    /// detection inside `spawn_blocking` on first init.
    FallbackSystem { generation: u64 },
}

impl ProxyPolicyState {
    fn generation(&self) -> u64 {
        match self {
            Self::Pending => 0,
            Self::Daemon { generation, .. } | Self::FallbackSystem { generation } => *generation,
        }
    }
}

enum InitSlot {
    Uninitialized,
    Initializing(watch::Receiver<Option<AppResult<Arc<ProviderRuntime>>>>),
    Ready(Arc<ProviderRuntime>),
}

struct LazyInner {
    proxy_policy: ProxyPolicyState,
    slot: InitSlot,
}

/// Distinguishes `registered` (IPC handshake complete) from `ready` (Keychain, SQLite, and
/// `reqwest::Client` initialized with the daemon's proxy policy).
///
/// Initialization runs strictly after `authenticate` + `providerRegister` + `getProxyConfig`,
/// offloaded onto `spawn_blocking`, protected by a single-flight deadline-bounded readiness gate.
/// Failed attempts (e.g., missing Keychain credential before the user runs `configure`) reset to
/// `Uninitialized` so later requests can recover without restarting the provider process.
pub struct LazyProviderRuntime {
    inner: Arc<Mutex<LazyInner>>,
    policy_settled_tx: watch::Sender<bool>,
    policy_settled_rx: watch::Receiver<bool>,
    factory: RuntimeFactory,
    init_timeout: Duration,
}

impl LazyProviderRuntime {
    pub fn new_lazy_production() -> Self {
        Self::from_factory(
            Arc::new(ProviderRuntime::production_with_proxy),
            INIT_READY_TIMEOUT,
        )
    }

    pub fn ready(runtime: ProviderRuntime) -> Self {
        let (policy_settled_tx, policy_settled_rx) = watch::channel(true);
        Self {
            inner: Arc::new(Mutex::new(LazyInner {
                proxy_policy: ProxyPolicyState::FallbackSystem { generation: 0 },
                slot: InitSlot::Ready(Arc::new(runtime)),
            })),
            policy_settled_tx,
            policy_settled_rx,
            factory: Arc::new(|_| Err(AppError::state())),
            init_timeout: INIT_READY_TIMEOUT,
        }
    }

    fn from_factory(factory: RuntimeFactory, init_timeout: Duration) -> Self {
        let (policy_settled_tx, policy_settled_rx) = watch::channel(false);
        Self {
            inner: Arc::new(Mutex::new(LazyInner {
                proxy_policy: ProxyPolicyState::Pending,
                slot: InitSlot::Uninitialized,
            })),
            policy_settled_tx,
            policy_settled_rx,
            factory,
            init_timeout,
        }
    }

    pub fn is_ready(&self) -> bool {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        matches!(guard.slot, InitSlot::Ready(_))
    }

    /// Settle the initial daemon proxy policy once `getProxyConfig` completes (or falls back).
    pub async fn set_initial_proxy_policy(
        &self,
        initial: Option<(ProxyConfig, SystemProxySnapshot)>,
    ) {
        let ready_to_update = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let next_gen = guard.proxy_policy.generation().saturating_add(1);
            match &initial {
                Some((config, system)) => {
                    guard.proxy_policy = ProxyPolicyState::Daemon {
                        generation: next_gen,
                        policy: Box::new((config.clone(), system.clone())),
                    };
                }
                None => {
                    // Do not downgrade an already-delivered Daemon policy to FallbackSystem.
                    if matches!(guard.proxy_policy, ProxyPolicyState::Pending) {
                        guard.proxy_policy = ProxyPolicyState::FallbackSystem {
                            generation: next_gen,
                        };
                    }
                }
            }
            match (&guard.slot, initial) {
                (InitSlot::Ready(rt), Some((config, system))) => {
                    Some((Arc::clone(rt), config, system))
                }
                _ => None,
            }
        };
        let _ = self.policy_settled_tx.send(true);
        if let Some((runtime, config, system)) = ready_to_update {
            runtime.update_global_proxy_async(config, system).await;
        }
    }

    /// Record a live `preferences/proxy` update. If the runtime is not initialized yet, no
    /// `reqwest::Client` is built; if init is currently in flight, the single-flight task will
    /// apply this newer generation atomically before publishing `Ready`.
    pub async fn update_global_proxy(&self, config: ProxyConfig, system: SystemProxySnapshot) {
        let ready_rt = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let next_gen = guard.proxy_policy.generation().saturating_add(1);
            guard.proxy_policy = ProxyPolicyState::Daemon {
                generation: next_gen,
                policy: Box::new((config.clone(), system.clone())),
            };
            match &guard.slot {
                InitSlot::Ready(rt) => Some(Arc::clone(rt)),
                _ => None,
            }
        };
        let _ = self.policy_settled_tx.send(true);
        if let Some(runtime) = ready_rt {
            runtime.update_global_proxy_async(config, system).await;
        }
    }

    pub async fn ensure_ready(&self) -> AppResult<Arc<ProviderRuntime>> {
        self.ensure_ready_within(self.init_timeout).await
    }

    pub async fn ensure_ready_within(&self, timeout: Duration) -> AppResult<Arc<ProviderRuntime>> {
        {
            let guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let InitSlot::Ready(rt) = &guard.slot {
                return Ok(Arc::clone(rt));
            }
        }

        if timeout.is_zero() {
            return Err(init_timeout_error());
        }
        let deadline = Instant::now() + timeout;

        let mut settled_rx = self.policy_settled_rx.clone();
        if !*settled_rx.borrow() {
            tokio::time::timeout_at(deadline, settled_rx.wait_for(|&settled| settled))
                .await
                .map_err(|_| init_timeout_error())?
                .map_err(|_| AppError::state())?;
        }

        let mut wait_rx = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &guard.slot {
                InitSlot::Ready(rt) => return Ok(Arc::clone(rt)),
                InitSlot::Initializing(rx) => rx.clone(),
                InitSlot::Uninitialized => {
                    let (init_gen, initial_proxy) = match &guard.proxy_policy {
                        ProxyPolicyState::Pending => return Err(init_timeout_error()),
                        ProxyPolicyState::Daemon { generation, policy } => {
                            (*generation, Some((**policy).clone()))
                        }
                        ProxyPolicyState::FallbackSystem { generation } => (*generation, None),
                    };
                    let (tx, rx) = watch::channel(None);
                    guard.slot = InitSlot::Initializing(rx.clone());
                    let inner = Arc::clone(&self.inner);
                    let factory = Arc::clone(&self.factory);
                    tokio::spawn(async move {
                        run_single_flight_init(inner, factory, init_gen, initial_proxy, tx).await;
                    });
                    rx
                }
            }
        };

        tokio::time::timeout_at(deadline, async move {
            loop {
                if let Some(result) = wait_rx.borrow().clone() {
                    return result;
                }
                if wait_rx.changed().await.is_err() {
                    return Err(AppError::state());
                }
            }
        })
        .await
        .map_err(|_| init_timeout_error())?
    }

    pub async fn handle(&self, method: &str, params: Value) -> Result<Value, JsonRpcError> {
        if !matches!(
            method,
            "transport/probe" | "transport/receive" | "transport/send"
        ) {
            return Err(JsonRpcError {
                code: METHOD_NOT_FOUND,
                message: "provider 方法不存在".into(),
                data: None,
            });
        }
        if contains_reserved_credential_field(&params) {
            return Err(invalid_params());
        }
        let runtime = self.ensure_ready().await.map_err(provider_error)?;
        runtime.handle(method, params).await
    }
}

async fn run_single_flight_init(
    inner: Arc<Mutex<LazyInner>>,
    factory: RuntimeFactory,
    mut built_gen: u64,
    initial_proxy: Option<(ProxyConfig, SystemProxySnapshot)>,
    tx: watch::Sender<Option<AppResult<Arc<ProviderRuntime>>>>,
) {
    let built = tokio::task::spawn_blocking(move || factory(initial_proxy)).await;
    let runtime = match built {
        Ok(Ok(runtime)) => Arc::new(runtime),
        Ok(Err(error)) => {
            let mut guard = inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.slot = InitSlot::Uninitialized;
            drop(guard);
            let _ = tx.send(Some(Err(error)));
            return;
        }
        Err(_) => {
            let mut guard = inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.slot = InitSlot::Uninitialized;
            drop(guard);
            let _ = tx.send(Some(Err(AppError::state())));
            return;
        }
    };

    // Atomically publish `Ready` only once `runtime` has absorbed every proxy update observed
    // while `spawn_blocking` was running.
    loop {
        let newer = {
            let mut guard = inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &guard.proxy_policy {
                ProxyPolicyState::Daemon { generation, policy } if *generation > built_gen => {
                    let (config, system) = (**policy).clone();
                    Some((*generation, config, system))
                }
                _ => {
                    guard.slot = InitSlot::Ready(Arc::clone(&runtime));
                    None
                }
            }
        };
        match newer {
            Some((next_gen, config, system)) => {
                runtime.update_global_proxy_async(config, system).await;
                built_gen = next_gen;
            }
            None => break,
        }
    }

    let _ = tx.send(Some(Ok(runtime)));
}

const fn init_timeout_error() -> AppError {
    AppError::new(ErrorCode::Timeout, "NodeSeek Email provider 初始化超时")
}

fn ensure_primary_from(from: &str, account_address: &str) -> AppResult<()> {
    if from == account_address {
        Ok(())
    } else {
        Err(AppError::new(
            ErrorCode::Forbidden,
            "发件地址必须等于账户主地址",
        ))
    }
}

fn should_return_partial(error: &AppError, completed: usize) -> bool {
    completed > 0
        && matches!(
            error.code(),
            ErrorCode::RateLimited | ErrorCode::Network | ErrorCode::Timeout
        )
}

async fn before_receive_deadline<T>(
    deadline: Instant,
    future: impl Future<Output = AppResult<T>>,
) -> AppResult<T> {
    tokio::time::timeout_at(deadline, future)
        .await
        .unwrap_or_else(|_| Err(receive_timeout()))
}

const fn receive_timeout() -> AppError {
    AppError::new(ErrorCode::Timeout, "NodeSeek Email 接收操作已到达安全时限")
}

pub async fn run() -> AppResult<()> {
    let token = std::env::var(maild_brand::PLUGIN_TOKEN_ENV)
        .ok()
        .filter(|value| !value.is_empty())
        .map(Zeroizing::new)
        .ok_or_else(|| AppError::new(ErrorCode::CredentialMissing, "缺少宿主提供的插件认证令牌"))?;
    let endpoint = maild_client::discover_endpoint(&DiscoveryOptions::default())
        .map_err(|_| AppError::new(ErrorCode::Network, "无法发现宿主插件 IPC endpoint"))?;
    let runtime = Arc::new(LazyProviderRuntime::new_lazy_production());
    let outcome = run_with_lazy_runtime(runtime, endpoint, &token).await;
    drop(token);
    outcome
}

const CONNECT_RETRY_BUDGET: Duration = Duration::from_secs(2);

fn connect_retry_delay(attempt: usize) -> Duration {
    match attempt {
        0 => Duration::from_millis(10),
        1 => Duration::from_millis(20),
        _ => Duration::from_millis(50),
    }
}

/// 仅对初始 IPC 建连做有界快速重试（10→20→50 ms，上限 2s），消除 daemon 先拉起插件再绑定
/// socket 时的 2,000 ms 退避悬崖；绝不重试 `authenticate` 认证拒绝。
async fn connect_stream_with_retry(
    endpoint: &Endpoint,
    budget: Duration,
) -> AppResult<maild_client::StreamConnection> {
    let deadline = Instant::now() + budget;
    let mut attempt = 0usize;
    loop {
        match maild_client::connect_stream(endpoint).await {
            Ok(conn) => return Ok(conn),
            Err(_) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(AppError::new(ErrorCode::Network, "无法连接宿主插件 IPC"));
                }
                let wait = connect_retry_delay(attempt).min(deadline.saturating_duration_since(now));
                attempt = attempt.saturating_add(1);
                tokio::time::sleep(wait).await;
            }
        }
    }
}

pub async fn run_with_runtime(
    runtime: ProviderRuntime,
    endpoint: Endpoint,
    token: &str,
) -> AppResult<()> {
    run_with_lazy_runtime(Arc::new(LazyProviderRuntime::ready(runtime)), endpoint, token).await
}

pub async fn run_with_lazy_runtime(
    runtime: Arc<LazyProviderRuntime>,
    endpoint: Endpoint,
    token: &str,
) -> AppResult<()> {
    if !endpoint.supports_notifications() {
        return Err(AppError::new(
            ErrorCode::Unsupported,
            "transport provider 需要流式 IPC endpoint",
        ));
    }
    let mut connection = connect_stream_with_retry(&endpoint, CONNECT_RETRY_BUDGET).await?;
    connection
        .authenticate(token)
        .await
        .map_err(|_| AppError::new(ErrorCode::Authentication, "宿主插件认证失败"))?;
    connection
        .call("providerRegister", json!({}), |_| {})
        .await
        .map_err(|_| AppError::new(ErrorCode::Upstream, "宿主 provider 注册失败"))?;

    // Fetch initial global proxy configuration (including optional auth password) over local
    // stream IPC BEFORE lazily constructing `reqwest::Client`. Older daemons without
    // `getProxyConfig` fall back cleanly to system defaults on first init.
    let mut deferred: VecDeque<Incoming> = VecDeque::new();
    let initial_proxy = match connection
        .call_with_timeout(
            "getProxyConfig",
            json!({ "include_secret": true }),
            PROXY_IPC_FETCH_TIMEOUT,
            |notification| {
                if deferred.len() < MAX_DEFERRED_FRAMES {
                    deferred.push_back(Incoming::Notification(notification));
                }
            },
        )
        .await
    {
        Ok(value) => serde_json::from_value::<ProxyConfigResult>(value)
            .ok()
            .map(|result| convert_client_proxy_result(&result)),
        Err(_) => None,
    };
    runtime.set_initial_proxy_policy(initial_proxy).await;

    let (mut reader, mut writer) = connection.into_split();
    loop {
        let next = match deferred.pop_front() {
            Some(frame) => frame,
            None => reader
                .next_incoming()
                .await
                .map_err(|_| AppError::new(ErrorCode::Network, "宿主 provider IPC 已断开"))?,
        };
        match next {
            Incoming::Request { id, method, params } => {
                let outcome = runtime.handle(&method, params).await;
                writer.respond(&id, outcome).await.map_err(|_| {
                    AppError::new(ErrorCode::Network, "无法写入宿主 provider 应答")
                })?;
            }
            Incoming::Notification(notification) => {
                if let Some(Ok(event)) = notification.proxy_preference_changed() {
                    if event_requires_secret_fetch(&event) {
                        fetch_proxy_with_secret_on_stream(
                            &mut reader,
                            &mut writer,
                            &mut deferred,
                            &runtime,
                        )
                        .await?;
                    } else {
                        let (cfg, sys) = convert_proxy_event(&event);
                        runtime.update_global_proxy(cfg, sys).await;
                    }
                }
            }
            Incoming::Response { .. } => {
                return Err(AppError::new(
                    ErrorCode::InvalidResponse,
                    "宿主 provider 收到未匹配的响应",
                ));
            }
        }
    }
}

async fn fetch_proxy_with_secret_on_stream(
    reader: &mut StreamReader,
    writer: &mut StreamWriter,
    deferred: &mut VecDeque<Incoming>,
    runtime: &LazyProviderRuntime,
) -> AppResult<()> {
    let expected_id = writer
        .send_request("getProxyConfig", json!({ "include_secret": true }))
        .await
        .map_err(|_| AppError::new(ErrorCode::Network, "无法发送 getProxyConfig 请求"))?;
    let deadline = Instant::now() + PROXY_IPC_FETCH_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        let frame = match tokio::time::timeout(remaining, reader.next_incoming()).await {
            Ok(Ok(frame)) => frame,
            Ok(Err(_)) => {
                return Err(AppError::new(ErrorCode::Network, "宿主 provider IPC 已断开"));
            }
            Err(_) => return Ok(()),
        };
        match frame {
            Incoming::Response { id, result } if id == expected_id => {
                if let Ok(value) = result {
                    if let Ok(parsed) = serde_json::from_value::<ProxyConfigResult>(value) {
                        let (cfg, sys) = convert_client_proxy_result(&parsed);
                        runtime.update_global_proxy(cfg, sys).await;
                    }
                }
                return Ok(());
            }
            Incoming::Response { .. } => {
                return Err(AppError::new(
                    ErrorCode::InvalidResponse,
                    "宿主 provider 收到未匹配的响应",
                ));
            }
            other => {
                if deferred.len() < MAX_DEFERRED_FRAMES {
                    deferred.push_back(other);
                }
            }
        }
    }
}

fn parse_params<T: DeserializeOwned>(params: Value) -> Result<T, JsonRpcError> {
    if contains_reserved_credential_field(&params) {
        return Err(invalid_params());
    }
    serde_json::from_value(params).map_err(|_| invalid_params())
}

fn contains_reserved_credential_field(value: &Value) -> bool {
    match value {
        Value::Array(values) => values.iter().any(contains_reserved_credential_field),
        Value::Object(fields) => fields.iter().any(|(name, value)| {
            is_reserved_credential_field(name) || contains_reserved_credential_field(value)
        }),
        _ => false,
    }
}

fn is_reserved_credential_field(name: &str) -> bool {
    let normalized: String = name
        .bytes()
        .filter(|byte| byte.is_ascii_alphanumeric())
        .map(|byte| byte.to_ascii_lowercase() as char)
        .collect();
    matches!(
        normalized.as_str(),
        "apikey"
            | "apitoken"
            | "token"
            | "accesstoken"
            | "refreshtoken"
            | "authorization"
            | "auth"
            | "secret"
            | "clientsecret"
            | "password"
            | "passwd"
            | "credential"
            | "credentials"
            | "bearer"
    ) || normalized.ends_with("apikey")
        || normalized.ends_with("token")
        || normalized.ends_with("secret")
        || normalized.ends_with("password")
}

fn parse_cursor(value: &str) -> Result<u64, JsonRpcError> {
    if value.is_empty() || value.len() > 20 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid_params());
    }
    value.parse().map_err(|_| invalid_params())
}

fn invalid_params() -> JsonRpcError {
    JsonRpcError {
        code: INVALID_PARAMS,
        message: "provider 参数无效".into(),
        data: None,
    }
}

fn provider_error(error: AppError) -> JsonRpcError {
    let code = match error.code() {
        ErrorCode::DeliveryUnknown => DELIVERY_UNKNOWN,
        ErrorCode::RateLimited => RATE_LIMITED,
        _ => PROVIDER_ERROR,
    };
    JsonRpcError {
        code,
        message: format!("{}: {}", error.stable_code(), error.message()),
        data: Some(json!({ "kind": error.stable_code() })),
    }
}

type ProbeParams = TransportProbeRequest;
type ReceiveParams = TransportReceiveRequest;
type SendParams = TransportSendRequest;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    #[cfg(unix)]
    use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncWrite, BufReader};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    fn fake_secret() -> crate::secret::SecretBuffer {
        let mut key = crate::secret::api_key_prefix().into_bytes();
        key.extend(std::iter::repeat_n(b'b', 64));
        crate::secret::SecretBuffer::from_bytes(key).unwrap()
    }

    async fn mailbox_server() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let count = stream.read(&mut chunk).await.unwrap();
                assert!(count > 0);
                request.extend_from_slice(&chunk[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            assert!(request.starts_with(b"GET /openapi/v1/mailboxes "));
            let body = br#"{"data":[{"id":41,"address":"box@seek.li"}]}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(body).await.unwrap();
        });
        (format!("http://{address}/openapi/v1"), task)
    }

    async fn scripted_server(
        responses: Vec<(u16, &'static str)>,
    ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let task = tokio::spawn(async move {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 1024];
                    let count = stream.read(&mut chunk).await.unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&chunk[..count]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8(request).unwrap();
                captured
                    .lock()
                    .unwrap()
                    .push(request.lines().next().unwrap().to_owned());
                let reason = if status == 200 { "OK" } else { "Not Found" };
                let head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).await.unwrap();
                stream.write_all(body.as_bytes()).await.unwrap();
            }
        });
        (format!("http://{address}/openapi/v1"), requests, task)
    }

    async fn responses_then_stall_server(
        responses: Vec<&'static str>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            for body in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 1024];
                    let count = stream.read(&mut chunk).await.unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&chunk[..count]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).await.unwrap();
                stream.write_all(body.as_bytes()).await.unwrap();
            }
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let count = stream.read(&mut chunk).await.unwrap();
                if count == 0 {
                    return;
                }
                request.extend_from_slice(&chunk[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            std::future::pending::<()>().await;
        });
        (format!("http://{address}/openapi/v1"), task)
    }

    #[cfg(unix)]
    async fn read_json_line(reader: &mut (impl AsyncBufRead + Unpin)) -> Value {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).await.unwrap() > 0);
        serde_json::from_str(&line).unwrap()
    }

    #[cfg(unix)]
    async fn write_json_line(writer: &mut (impl AsyncWrite + Unpin), value: &Value) {
        writer
            .write_all(value.to_string().as_bytes())
            .await
            .unwrap();
        writer.write_all(b"\n").await.unwrap();
    }

    #[test]
    fn cursor_is_strict_decimal() {
        assert_eq!(parse_cursor("0").unwrap(), 0);
        assert!(parse_cursor("").is_err());
        assert!(parse_cursor("+1").is_err());
        assert!(parse_cursor("18446744073709551616").is_err());
    }

    #[test]
    fn params_accept_additive_unknown_fields() {
        let probe = json!({
            "account": "a",
            "address": "box@seek.li",
            "direction": "incoming",
            "trace_context": {"request_id": "future-field"}
        });
        assert!(parse_params::<ProbeParams>(probe).is_ok());
        let receive = json!({
            "account": "a",
            "address": "box@seek.li",
            "since_uid": "0",
            "max": 1,
            "future_limit_hint": 10
        });
        assert!(parse_params::<ReceiveParams>(receive).is_ok());
        let send = json!({
            "account": "a",
            "account_address": "box@seek.li",
            "from": "box@seek.li",
            "to": "recipient@example.test",
            "future_delivery_options": ["plain-text"]
        });
        assert!(parse_params::<SendParams>(send).is_ok());
    }

    #[test]
    fn params_reject_reserved_credential_fields_at_any_depth() {
        for field in [
            "api_key",
            "apiKey",
            "api-token",
            "token",
            "Authorization",
            "client_secret",
            "password",
            "credentials",
        ] {
            let mut value = json!({
                "account": "a",
                "address": "box@seek.li",
                "direction": "incoming"
            });
            value
                .as_object_mut()
                .unwrap()
                .insert(field.to_owned(), json!("must-not-be-accepted"));
            assert!(parse_params::<ProbeParams>(value).is_err(), "{field}");
        }
        let nested = json!({
            "account": "a",
            "address": "box@seek.li",
            "direction": "incoming",
            "future": {"access_token": "must-not-be-accepted"}
        });
        assert!(parse_params::<ProbeParams>(nested).is_err());
    }

    #[test]
    fn provider_error_is_stable_and_bounded() {
        let error = provider_error(AppError::new(
            ErrorCode::DeliveryUnknown,
            "邮件投递结果未知；已停止自动重放",
        ));
        assert_eq!(error.code, DELIVERY_UNKNOWN);
        assert!(!error.message.contains('@'));
        assert!(error.message.len() < 128);
    }

    #[test]
    fn alias_from_is_rejected_before_network_or_state_access() {
        assert!(ensure_primary_from("alias@seek.li", "box@seek.li").is_err());
        assert!(ensure_primary_from("box@seek.li", "box@seek.li").is_ok());
    }

    #[test]
    fn transient_detail_failure_returns_only_contiguous_partial_progress() {
        assert!(should_return_partial(
            &AppError::new(ErrorCode::RateLimited, "limited"),
            1
        ));
        assert!(should_return_partial(
            &AppError::new(ErrorCode::Network, "network"),
            1
        ));
        assert!(!should_return_partial(
            &AppError::new(ErrorCode::NotFound, "missing"),
            1
        ));
        assert!(!should_return_partial(
            &AppError::new(ErrorCode::Timeout, "timeout"),
            0
        ));
    }

    #[tokio::test]
    async fn missing_binding_is_imported_from_exact_remote_address() {
        let (origin, server) = mailbox_server().await;
        let root = tempfile::tempdir().unwrap();
        let state = StateStore::at_root(root.path().join("state")).unwrap();
        let runtime = ProviderRuntime::for_test(
            ApiClient::for_test(fake_secret(), &origin).unwrap(),
            state.clone(),
            None,
        );
        let binding = runtime
            .checked_binding("account-a", "box@seek.li")
            .await
            .unwrap();
        assert_eq!(binding.mailbox_id, 41);
        assert_eq!(state.binding("account-a").unwrap(), binding);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn draft_probe_rejects_stale_owner_before_network_then_allows_released_address() {
        let (origin, server) = mailbox_server().await;
        let root = tempfile::tempdir().unwrap();
        let state = StateStore::at_root(root.path().join("state")).unwrap();
        state
            .import_mailbox("account-old", "box@seek.li", 41)
            .unwrap();
        let runtime = ProviderRuntime::for_test(
            ApiClient::for_test(fake_secret(), &origin).unwrap(),
            state.clone(),
            None,
        );
        let params = json!({
            "account":"",
            "address":"box@SEEK.LI",
            "direction":"incoming"
        });

        let error = runtime
            .handle("transport/probe", params.clone())
            .await
            .unwrap_err();
        assert_eq!(error.data.unwrap()["kind"], "conflict");

        state
            .unimport_mailbox("account-old", "box@seek.li")
            .unwrap();
        let result = runtime.handle("transport/probe", params).await.unwrap();
        assert_eq!(result["ok"], true);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn existing_account_probe_does_not_import_an_unbound_mailbox() {
        let (origin,server)=mailbox_server().await;
        let root=tempfile::tempdir().unwrap();
        let state=StateStore::at_root(root.path().join("state")).unwrap();
        let runtime=ProviderRuntime::for_test(ApiClient::for_test(fake_secret(),&origin).unwrap(),state.clone(),None);
        let result=runtime.handle("transport/probe",json!({"account":"account-existing","address":"box@seek.li","direction":"incoming"})).await;
        assert_eq!(state.binding("account-existing").unwrap_err().code(),ErrorCode::NotFound,"probe must not import a binding before the user saves");
        assert_eq!(result.unwrap()["ok"],true);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn receive_advances_one_persisted_discovery_page_then_returns_details() {
        let list = r#"{
            "data":[
                {"id":1,"mailboxId":41},{"id":2,"mailboxId":41},
                {"id":3,"mailboxId":41},{"id":4,"mailboxId":41},
                {"id":5,"mailboxId":41},{"id":6,"mailboxId":41},
                {"id":7,"mailboxId":41},{"id":8,"mailboxId":41},
                {"id":9,"mailboxId":41},{"id":10,"mailboxId":41}
            ],
            "pagination":{"total":20,"limit":10,"offset":0}
        }"#;
        let detail = r#"{"data":{"id":1,"mailboxId":41,"fromAddress":"sender@example.test","toAddress":"box@seek.li","subject":"one","bodyText":"body","receivedAt":"2026-08-23T00:00:00Z"}}"#;
        let (origin, requests, server) = scripted_server(vec![(200, list), (200, detail)]).await;
        let root = tempfile::tempdir().unwrap();
        let state = StateStore::at_root(root.path().join("state")).unwrap();
        state
            .import_mailbox("account-a", "box@seek.li", 41)
            .unwrap();
        let runtime = ProviderRuntime::for_test(
            ApiClient::for_test(fake_secret(), &origin).unwrap(),
            state.clone(),
            None,
        );
        let result = runtime
            .handle(
                "transport/receive",
                json!({
                    "account":"account-a",
                    "address":"box@seek.li",
                    "since_uid":"0",
                    "max":1
                }),
            )
            .await
            .unwrap();
        assert_eq!(result["messages"][0]["uid"], "1");
        assert_eq!(state.scan_offset("account-a").unwrap(), 10);
        assert_eq!(state.pending("account-a", 1, 20).unwrap().len(), 9);
        server.await.unwrap();
        let requests = requests.lock().unwrap();
        assert!(requests[0].contains("/mailboxes/41/mails?"));
        assert!(requests[1].contains("/mails/1 "));
    }

    #[tokio::test]
    async fn deleted_remote_mail_is_tombstoned_without_blocking_later_uid() {
        let missing = r#"{"error":{"code":"not_found","message":"gone"}}"#;
        let detail = r#"{"data":{"id":20,"mailboxId":41,"fromAddress":"sender@example.test","toAddress":"box@seek.li","subject":"later","bodyText":"body","receivedAt":"2026-08-23T00:00:00Z"}}"#;
        let (origin, _requests, server) =
            scripted_server(vec![(404, missing), (200, detail)]).await;
        let root = tempfile::tempdir().unwrap();
        let state = StateStore::at_root(root.path().join("state")).unwrap();
        state
            .import_mailbox("account-a", "box@seek.li", 41)
            .unwrap();
        state.assign_remote_ids("account-a", &[10, 20]).unwrap();
        let runtime = ProviderRuntime::for_test(
            ApiClient::for_test(fake_secret(), &origin).unwrap(),
            state.clone(),
            None,
        );
        let result = runtime
            .handle(
                "transport/receive",
                json!({
                    "account":"account-a",
                    "address":"box@seek.li",
                    "since_uid":"0",
                    "max":20
                }),
            )
            .await
            .unwrap();
        assert_eq!(result["messages"].as_array().unwrap().len(), 1);
        assert_eq!(result["messages"][0]["uid"], "2");
        assert_eq!(state.pending("account-a", 0, 20).unwrap().len(), 1);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn receive_returns_contiguous_partial_progress_before_operation_budget() {
        let detail = r#"{"data":{"id":10,"mailboxId":41,"fromAddress":"sender@example.test","toAddress":"box@seek.li","subject":"first","bodyText":"body","receivedAt":"2026-08-23T00:00:00Z"}}"#;
        let (origin, server) = responses_then_stall_server(vec![detail]).await;
        let root = tempfile::tempdir().unwrap();
        let state = StateStore::at_root(root.path().join("state")).unwrap();
        state
            .import_mailbox("account-a", "box@seek.li", 41)
            .unwrap();
        state.assign_remote_ids("account-a", &[10, 20]).unwrap();
        let runtime = ProviderRuntime::for_test(
            ApiClient::for_test_with_read_timeout(
                fake_secret(),
                &origin,
                Duration::from_secs(2),
            )
            .unwrap(),
            state,
            None,
        );
        let started = Instant::now();
        let result = runtime
            .receive_with_budget(
                ReceiveParams {
                    account: "account-a".into(),
                    address: "box@seek.li".into(),
                    since_uid: "0".into(),
                    max: 20,
                },
                Duration::from_millis(350),
                Duration::from_millis(100),
            )
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        let messages = result["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["uid"], "1");
        server.abort();
    }

    #[tokio::test]
    async fn receive_without_progress_fails_at_bounded_deadline() {
        let (origin, server) = responses_then_stall_server(Vec::new()).await;
        let root = tempfile::tempdir().unwrap();
        let state = StateStore::at_root(root.path().join("state")).unwrap();
        state
            .import_mailbox("account-a", "box@seek.li", 41)
            .unwrap();
        state.assign_remote_ids("account-a", &[10]).unwrap();
        let runtime = ProviderRuntime::for_test(
            ApiClient::for_test_with_read_timeout(
                fake_secret(),
                &origin,
                Duration::from_secs(2),
            )
            .unwrap(),
            state,
            None,
        );
        let started = Instant::now();
        let error = runtime
            .receive_with_budget(
                ReceiveParams {
                    account: "account-a".into(),
                    address: "box@seek.li".into(),
                    since_uid: "0".into(),
                    max: 20,
                },
                Duration::from_millis(300),
                Duration::from_millis(100),
            )
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(error.data.unwrap()["kind"], "timeout");
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn provider_ipc_authenticates_registers_and_serves_basic_transport_chain() {
        let mailbox = r#"{"data":{"id":41,"address":"box@seek.li","sendDisabled":false}}"#;
        let detail = r#"{"data":{"id":10,"mailboxId":41,"fromAddress":"sender@example.test","toAddress":"box@seek.li","subject":"inbound","bodyText":"body","receivedAt":"2026-08-23T00:00:00Z"}}"#;
        let (origin, http_requests, http_server) = scripted_server(vec![
            (200, mailbox),
            (200, detail),
            (200, mailbox),
            (200, ""),
        ])
        .await;
        let root = tempfile::tempdir().unwrap();
        let state = StateStore::at_root(root.path().join("state")).unwrap();
        state
            .import_mailbox("account-a", "box@seek.li", 41)
            .unwrap();
        state.assign_remote_ids("account-a", &[10]).unwrap();
        let runtime = ProviderRuntime::for_test(
            ApiClient::for_test(fake_secret(), &origin).unwrap(),
            state,
            None,
        );

        let socket = root.path().join(maild_brand::SOCKET_FILE_NAME);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let ipc_server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = tokio::io::split(stream);
            let mut read = BufReader::new(read);

            let auth = read_json_line(&mut read).await;
            assert_eq!(auth["method"], "authenticate");
            assert_eq!(auth["params"]["token"], "mdp_test_token");
            write_json_line(
                &mut write,
                &json!({"jsonrpc":"2.0","id":auth["id"],"result":{}}),
            )
            .await;

            let register = read_json_line(&mut read).await;
            assert_eq!(register["method"], "providerRegister");
            write_json_line(
                &mut write,
                &json!({"jsonrpc":"2.0","id":register["id"],"result":{}}),
            )
            .await;

            let get_proxy = read_json_line(&mut read).await;
            assert_eq!(get_proxy["method"], "getProxyConfig");
            assert_eq!(get_proxy["params"]["include_secret"], true);
            write_json_line(
                &mut write,
                &json!({
                    "jsonrpc":"2.0",
                    "id":get_proxy["id"],
                    "result":{
                        "config":{"mode":"direct"},
                        "has_password":false,
                        "effective_system":{"bypass":[],"exclude_simple_hostnames":false,"source":"none"},
                        "persisted":true
                    }
                }),
            )
            .await;

            write_json_line(
                &mut write,
                &json!({
                    "jsonrpc":"2.0","id":"probe-1","method":"transport/probe",
                    "params":{"account":"account-a","address":"box@seek.li","direction":"incoming"}
                }),
            )
            .await;
            let probe = read_json_line(&mut read).await;

            write_json_line(
                &mut write,
                &json!({
                    "jsonrpc":"2.0","id":"receive-1","method":"transport/receive",
                    "params":{"account":"account-a","address":"box@seek.li","since_uid":"0","max":20}
                }),
            )
            .await;
            let receive = read_json_line(&mut read).await;

            write_json_line(
                &mut write,
                &json!({
                    "jsonrpc":"2.0","id":"send-1","method":"transport/send",
                    "params":{
                        "account":"account-a","account_address":"box@seek.li",
                        "from":"box@seek.li","to":"recipient@example.test",
                        "subject":"outbound","body":"body"
                    }
                }),
            )
            .await;
            let send = read_json_line(&mut read).await;
            (probe, receive, send)
        });

        let provider = tokio::spawn(run_with_runtime(
            runtime,
            Endpoint::Unix {
                path: socket.clone(),
            },
            "mdp_test_token",
        ));
        let (probe, receive, send) = ipc_server.await.unwrap();
        assert_eq!(probe["id"], "probe-1");
        assert_eq!(probe["result"]["ok"], true);
        assert_eq!(receive["id"], "receive-1");
        assert_eq!(receive["result"]["messages"][0]["uid"], "1");
        assert_eq!(send["id"], "send-1");
        assert_eq!(send["result"]["ok"], true);
        assert_eq!(
            provider.await.unwrap().unwrap_err().code(),
            ErrorCode::Network
        );
        http_server.await.unwrap();
        let requests = http_requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[3].starts_with("POST /openapi/v1/send "));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn provider_connect_retry_handles_boot_race_and_never_retries_auth_rejection() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("delayed.sock");
        let auth_attempts = Arc::new(AtomicUsize::new(0));
        let auth_attempts_server = Arc::clone(&auth_attempts);
        let server_socket = socket.clone();
        let server = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let listener = tokio::net::UnixListener::bind(&server_socket).unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut read = tokio::io::BufReader::new(read_half);
            let req = read_json_line(&mut read).await;
            assert_eq!(req["method"], "authenticate");
            auth_attempts_server.fetch_add(1, Ordering::SeqCst);
            write_json_line(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "error": { "code": -32010, "message": "invalid token" }
                }),
            )
            .await;
            tokio::time::sleep(Duration::from_millis(60)).await;
        });

        let state = StateStore::at_root(dir.path().join("state")).unwrap();
        let runtime = ProviderRuntime::for_test(
            ApiClient::for_test_with_read_timeout(
                fake_secret(),
                "http://127.0.0.1:1",
                Duration::from_secs(2),
            )
            .unwrap(),
            state,
            None,
        );
        let err = run_with_runtime(runtime, Endpoint::Unix { path: socket }, "bad-token")
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::Authentication);
        server.await.unwrap();
        assert_eq!(
            auth_attempts.load(Ordering::SeqCst),
            1,
            "authentication rejection must never be retried"
        );
    }

    async fn repeatable_mailbox_server(
        expected_hits: usize,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            for _ in 0..expected_hits {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 1024];
                    let count = stream.read(&mut chunk).await.unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&chunk[..count]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let req_text = String::from_utf8_lossy(&request);
                let target = req_text
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("");
                let body: &[u8] = if target.starts_with("/openapi/v1/mailboxes/") {
                    br#"{"data":{"id":41,"address":"box@seek.li","sendDisabled":false}}"#
                } else {
                    br#"{"data":[{"id":41,"address":"box@seek.li","sendDisabled":false}]}"#
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).await.unwrap();
                stream.write_all(body).await.unwrap();
            }
        });
        (format!("http://{address}/openapi/v1"), task)
    }

    async fn mini_http_proxy() -> (
        u16,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::sync::watch::Sender<bool>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let hits_clone = Arc::clone(&hits);
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    res = listener.accept() => res,
                    _ = stop_rx.changed() => break,
                };
                let Ok((mut stream, _)) = accepted else {
                    break;
                };
                let hits = Arc::clone(&hits_clone);
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(512);
                    let mut byte = [0_u8; 1];
                    loop {
                        let Ok(n) = stream.read(&mut byte).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.push(byte[0]);
                        if buf.ends_with(b"\r\n\r\n") || buf.len() > 16384 {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&buf);
                    let mut lines = text.split("\r\n");
                    let first = lines.next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let uri = parts.next().unwrap_or("");
                    let version = parts.next().unwrap_or("HTTP/1.1");
                    let Ok(parsed) = url::Url::parse(uri) else {
                        return;
                    };
                    let target_host = parsed.host_str().unwrap_or("127.0.0.1");
                    let target_port = parsed.port_or_known_default().unwrap_or(80);
                    let Ok(mut upstream) =
                        tokio::net::TcpStream::connect((target_host, target_port)).await
                    else {
                        return;
                    };
                    hits.fetch_add(1, Ordering::SeqCst);
                    let mut path = parsed.path().to_string();
                    if let Some(query) = parsed.query() {
                        path.push('?');
                        path.push_str(query);
                    }
                    let mut forwarded = format!("{method} {path} {version}\r\n");
                    for header in lines.filter(|line| !line.is_empty()) {
                        forwarded.push_str(header);
                        forwarded.push_str("\r\n");
                    }
                    forwarded.push_str("Connection: close\r\n\r\n");
                    if upstream.write_all(forwarded.as_bytes()).await.is_ok() {
                        let _ = upstream.flush().await;
                        let _ = tokio::io::copy(&mut upstream, &mut stream).await;
                    }
                });
            }
        });
        (port, hits, stop_tx)
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn lazy_provider_registers_before_init_and_builds_client_once_with_daemon_proxy() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (origin, api_server) = repeatable_mailbox_server(2).await;
        let (proxy_port, proxy_hits, _proxy_stop) = mini_http_proxy().await;
        let root = tempfile::tempdir().unwrap();
        let state_dir = root.path().join("state");
        let build_count = Arc::new(AtomicUsize::new(0));
        let build_count_factory = Arc::clone(&build_count);
        let origin_factory = origin.clone();

        let lazy = Arc::new(LazyProviderRuntime::from_factory(
            Arc::new(move |global_proxy| {
                build_count_factory.fetch_add(1, Ordering::SeqCst);
                let (cfg, sys) = global_proxy.expect("daemon proxy config must be passed to init");
                let snap = ProxySnapshot::from_global(cfg, sys).with_allow_loopback_proxy(true);
                let api = ApiClient::for_test_with_proxy(fake_secret(), &origin_factory, snap)?;
                let state = StateStore::at_root(state_dir.clone())?;
                Ok(ProviderRuntime::for_test(api, state, None))
            }),
            Duration::from_secs(2),
        ));

        let socket = root.path().join("lazy-provider.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let build_count_ipc = Arc::clone(&build_count);
        let lazy_ipc = Arc::clone(&lazy);
        let ipc_server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = tokio::io::split(stream);
            let mut read = BufReader::new(read);

            let auth = read_json_line(&mut read).await;
            assert_eq!(auth["method"], "authenticate");
            assert_eq!(build_count_ipc.load(Ordering::SeqCst), 0);
            write_json_line(&mut write, &json!({"jsonrpc":"2.0","id":auth["id"],"result":{}}))
                .await;

            let register = read_json_line(&mut read).await;
            assert_eq!(register["method"], "providerRegister");
            assert_eq!(
                build_count_ipc.load(Ordering::SeqCst),
                0,
                "provider must register before Keychain/SQLite/reqwest init"
            );
            assert!(!lazy_ipc.is_ready());
            write_json_line(
                &mut write,
                &json!({"jsonrpc":"2.0","id":register["id"],"result":{}}),
            )
            .await;

            let get_proxy = read_json_line(&mut read).await;
            assert_eq!(get_proxy["method"], "getProxyConfig");
            assert_eq!(build_count_ipc.load(Ordering::SeqCst), 0);
            write_json_line(
                &mut write,
                &json!({
                    "jsonrpc":"2.0",
                    "id":get_proxy["id"],
                    "result":{
                        "config":{
                            "mode":"custom",
                            "custom":{"protocol":"http","host":"127.0.0.1","port":proxy_port,"bypass":[]}
                        },
                        "has_password":false,
                        "effective_system":{"bypass":[],"exclude_simple_hostnames":false,"source":"none"},
                        "persisted":true
                    }
                }),
            )
            .await;

            // Two probes must trigger exactly one lazy client build and route through proxy_port.
            for id in ["probe-1", "probe-2"] {
                write_json_line(
                    &mut write,
                    &json!({
                        "jsonrpc":"2.0","id":id,"method":"transport/probe",
                        "params":{"account":"","address":"box@seek.li","direction":"incoming"}
                    }),
                )
                .await;
                let resp = read_json_line(&mut read).await;
                assert_eq!(resp["id"], id);
                assert_eq!(resp["result"]["ok"], true);
            }
        });

        let provider = tokio::spawn(run_with_lazy_runtime(
            Arc::clone(&lazy),
            Endpoint::Unix { path: socket },
            "mdp_test_token",
        ));

        ipc_server.await.unwrap();
        assert_eq!(
            provider.await.unwrap().unwrap_err().code(),
            ErrorCode::Network
        );
        api_server.await.unwrap();
        assert!(lazy.is_ready());
        assert_eq!(
            build_count.load(Ordering::SeqCst),
            1,
            "ApiClient / reqwest::Client must be constructed exactly once"
        );
        assert_eq!(
            proxy_hits.load(Ordering::SeqCst),
            2,
            "every request including the very first must honor daemon proxy policy"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lazy_init_single_flight_blocks_concurrent_first_requests_until_ready() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (origin, api_server) = repeatable_mailbox_server(4).await;
        let root = tempfile::tempdir().unwrap();
        let state_dir = root.path().join("state");
        let build_count = Arc::new(AtomicUsize::new(0));
        let build_count_factory = Arc::clone(&build_count);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));

        let lazy = Arc::new(LazyProviderRuntime::from_factory(
            Arc::new(move |_| {
                build_count_factory.fetch_add(1, Ordering::SeqCst);
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = release_rx.lock().unwrap().recv();
                let api = ApiClient::for_test(fake_secret(), &origin)?;
                let state = StateStore::at_root(state_dir.clone())?;
                Ok(ProviderRuntime::for_test(api, state, None))
            }),
            Duration::from_secs(2),
        ));
        lazy.set_initial_proxy_policy(Some((
            ProxyConfig {
                mode: maild_proxy::ProxyMode::Direct,
                custom: None,
            },
            SystemProxySnapshot::default(),
        )))
        .await;

        let params = json!({"account":"","address":"box@seek.li","direction":"incoming"});
        let lazy_gate = Arc::clone(&lazy);
        let build_count_gate = Arc::clone(&build_count);
        let releaser = tokio::spawn(async move {
            entered_rx.await.unwrap();
            // Let all 4 concurrent callers enter the single-flight wait before releasing.
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert_eq!(build_count_gate.load(Ordering::SeqCst), 1);
            assert!(!lazy_gate.is_ready());
            release_tx.send(()).unwrap();
        });

        let (r1, r2, r3, r4) = tokio::join!(
            lazy.handle("transport/probe", params.clone()),
            lazy.handle("transport/probe", params.clone()),
            lazy.handle("transport/probe", params.clone()),
            lazy.handle("transport/probe", params),
        );
        releaser.await.unwrap();
        api_server.await.unwrap();

        for resp in [r1, r2, r3, r4] {
            assert_eq!(resp.unwrap()["ok"], true);
        }
        assert!(lazy.is_ready());
        assert_eq!(
            build_count.load(Ordering::SeqCst),
            1,
            "4 concurrent first requests must trigger exactly 1 single-flight build"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lazy_init_respects_deadline_and_recovers_after_retryable_failure() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        // Part A: bounded init deadline returns timeout promptly without aborting in-flight init.
        let (origin, api_server) = repeatable_mailbox_server(1).await;
        let root = tempfile::tempdir().unwrap();
        let state_dir = root.path().join("state-a");
        let build_count = Arc::new(AtomicUsize::new(0));
        let build_count_factory = Arc::clone(&build_count);
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));

        let lazy = Arc::new(LazyProviderRuntime::from_factory(
            Arc::new(move |_| {
                build_count_factory.fetch_add(1, Ordering::SeqCst);
                let _ = release_rx.lock().unwrap().recv();
                let api = ApiClient::for_test(fake_secret(), &origin)?;
                let state = StateStore::at_root(state_dir.clone())?;
                Ok(ProviderRuntime::for_test(api, state, None))
            }),
            Duration::from_millis(60),
        ));
        lazy.set_initial_proxy_policy(Some((
            ProxyConfig {
                mode: maild_proxy::ProxyMode::Direct,
                custom: None,
            },
            SystemProxySnapshot::default(),
        )))
        .await;

        let params = json!({"account":"","address":"box@seek.li","direction":"incoming"});
        let started = Instant::now();
        let err = lazy
            .handle("transport/probe", params.clone())
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(err.data.unwrap()["kind"], "timeout");
        assert_eq!(build_count.load(Ordering::SeqCst), 1);

        // Once the in-flight init completes, the next caller succeeds reusing that same build.
        release_tx.send(()).unwrap();
        let ok = lazy.handle("transport/probe", params.clone()).await.unwrap();
        assert_eq!(ok["ok"], true);
        assert_eq!(build_count.load(Ordering::SeqCst), 1);
        api_server.await.unwrap();

        // Part B: retryable failure (e.g., missing Keychain credential) wakes all concurrent
        // waiters and resets to Uninitialized so a later request recovers cleanly.
        let (origin_b, api_server_b) = repeatable_mailbox_server(2).await;
        let state_dir_b = root.path().join("state-b");
        let key_ready = Arc::new(AtomicBool::new(false));
        let key_ready_factory = Arc::clone(&key_ready);
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_factory = Arc::clone(&attempts);

        let lazy_b = Arc::new(LazyProviderRuntime::from_factory(
            Arc::new(move |_| {
                attempts_factory.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(20));
                if !key_ready_factory.load(Ordering::SeqCst) {
                    return Err(AppError::new(
                        ErrorCode::CredentialMissing,
                        "Keychain 中没有可用的 NodeSeek Email API key",
                    ));
                }
                let api = ApiClient::for_test(fake_secret(), &origin_b)?;
                let state = StateStore::at_root(state_dir_b.clone())?;
                Ok(ProviderRuntime::for_test(api, state, None))
            }),
            Duration::from_secs(2),
        ));
        lazy_b
            .set_initial_proxy_policy(Some((
                ProxyConfig {
                    mode: maild_proxy::ProxyMode::Direct,
                    custom: None,
                },
                SystemProxySnapshot::default(),
            )))
            .await;

        let (e1, e2) = tokio::join!(
            lazy_b.handle("transport/probe", params.clone()),
            lazy_b.handle("transport/probe", params.clone()),
        );
        assert_eq!(e1.unwrap_err().data.unwrap()["kind"], "credential_missing");
        assert_eq!(e2.unwrap_err().data.unwrap()["kind"], "credential_missing");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(!lazy_b.is_ready());

        key_ready.store(true, Ordering::SeqCst);
        assert_eq!(
            lazy_b
                .handle("transport/probe", params.clone())
                .await
                .unwrap()["ok"],
            true
        );
        assert_eq!(
            lazy_b.handle("transport/probe", params).await.unwrap()["ok"],
            true
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert!(lazy_b.is_ready());
        api_server_b.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lazy_init_waits_for_proxy_policy_and_applies_mid_init_proxy_update() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Part A: Pending proxy policy blocks init until settled (never fires with unset policy).
        let factory_calls = Arc::new(AtomicUsize::new(0));
        let factory_calls_clone = Arc::clone(&factory_calls);
        let pending_lazy = LazyProviderRuntime::from_factory(
            Arc::new(move |_| {
                factory_calls_clone.fetch_add(1, Ordering::SeqCst);
                Err(AppError::state())
            }),
            Duration::from_millis(50),
        );
        let params = json!({"account":"","address":"box@seek.li","direction":"incoming"});
        let err = pending_lazy
            .handle("transport/probe", params.clone())
            .await
            .unwrap_err();
        assert_eq!(err.data.unwrap()["kind"], "timeout");
        assert_eq!(
            factory_calls.load(Ordering::SeqCst),
            0,
            "factory must never run before proxy policy is settled"
        );

        // Part B: A live proxy update arriving during single-flight init is absorbed atomically
        // before publishing Ready, so the very first request routes through the newer proxy.
        let (origin, api_server) = repeatable_mailbox_server(1).await;
        let (proxy_a_port, proxy_a_hits, _stop_a) = mini_http_proxy().await;
        let (proxy_b_port, proxy_b_hits, _stop_b) = mini_http_proxy().await;
        let root = tempfile::tempdir().unwrap();
        let state_dir = root.path().join("state-mid");

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));

        let lazy = Arc::new(LazyProviderRuntime::from_factory(
            Arc::new(move |global_proxy| {
                let (cfg, sys) = global_proxy.expect("initial proxy must be set");
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = release_rx.lock().unwrap().recv();
                let snap = ProxySnapshot::from_global(cfg, sys).with_allow_loopback_proxy(true);
                let api = ApiClient::for_test_with_proxy(fake_secret(), &origin, snap)?;
                let state = StateStore::at_root(state_dir.clone())?;
                Ok(ProviderRuntime::for_test(api, state, None))
            }),
            Duration::from_secs(2),
        ));

        let proxy_a = ProxyConfig {
            mode: maild_proxy::ProxyMode::Custom,
            custom: Some(maild_proxy::CustomProxyConfig {
                protocol: maild_proxy::ProxyProtocol::Http,
                host: "127.0.0.1".into(),
                port: proxy_a_port,
                username: None,
                password: None,
                bypass: vec![],
            }),
        };
        let proxy_b = ProxyConfig {
            mode: maild_proxy::ProxyMode::Custom,
            custom: Some(maild_proxy::CustomProxyConfig {
                protocol: maild_proxy::ProxyProtocol::Http,
                host: "127.0.0.1".into(),
                port: proxy_b_port,
                username: None,
                password: None,
                bypass: vec![],
            }),
        };
        lazy.set_initial_proxy_policy(Some((proxy_a, SystemProxySnapshot::default())))
            .await;

        let lazy_updater = Arc::clone(&lazy);
        let updater = tokio::spawn(async move {
            entered_rx.await.unwrap();
            lazy_updater
                .update_global_proxy(proxy_b, SystemProxySnapshot::default())
                .await;
            release_tx.send(()).unwrap();
        });

        let resp = lazy.handle("transport/probe", params).await.unwrap();
        updater.await.unwrap();
        api_server.await.unwrap();
        assert_eq!(resp["ok"], true);
        assert_eq!(proxy_a_hits.load(Ordering::SeqCst), 0);
        assert_eq!(
            proxy_b_hits.load(Ordering::SeqCst),
            1,
            "mid-init proxy update must take effect before first request executes"
        );
    }
}
