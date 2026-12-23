//! Remote email image fetcher for `Route::Remote(token, idx)`.
//!
//! All remote images allowed by reading policy (`allow_remote = true`) are rewritten by `html.rs`
//! into `<url_prefix>/remote/<token>/<idx>` while document CSP stays permanently locked to
//! `img-src <csp_source> data:`. The WebView itself never opens outbound network connections.
//!
//! This module fetches those remote images over `reqwest::Client` routed through `maild-proxy`
//! (`ProxyPurpose::RemoteImage`), enforcing strict scheme, redirect, SSRF, `Content-Type`,
//! size, and timeout invariants, and hot-reloading its `reqwest::Client` whenever `maild`'s
//! proxy configuration or OS system proxy changes.

use std::collections::HashSet;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use maild_proxy::reqwest_adapter::{apply_proxy_with_resolver, resolve_url_route};
use maild_proxy::{
    detect_system_proxy, is_loopback_host, CustomProxyConfig, ProxyConfig, ProxyContext,
    ProxyContextDefaults, ProxyEndpoint, ProxyMode, ProxyProtocol, ProxyResolver, ResolveOptions,
    ResolvedRoute, SystemProxySnapshot, TargetScheme,
};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{HeaderValue, ACCEPT, CONTENT_LENGTH, CONTENT_TYPE, LOCATION};
use reqwest::StatusCode;
use url::Url;

use crate::bridge::Bridge;
use crate::documents::{CancelToken, DocumentStore, ResourceBudget, ResourceBudgetError};

/// Maximum remote image body size (10 MiB).
pub const MAX_REMOTE_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// Maximum number of HTTP redirects followed per image request.
pub const MAX_REDIRECTS: usize = 5;
/// TCP/TLS connect timeout per hop.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Total end-to-end budget across all redirects and body streaming.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Successfully fetched and validated remote image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchedImage {
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// Failure classification for remote image fetching (never contains proxy credentials).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteImageError {
    NotFound,
    Blocked,
    Cancelled,
    BudgetExceeded,
    InvalidUrl(&'static str),
    SsrfBlocked(&'static str),
    TooManyRedirects,
    HttpStatus(u16),
    NonImageContentType,
    TooLarge,
    Timeout,
    Network,
}

impl fmt::Display for RemoteImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("document or remote image index not found"),
            Self::Blocked => f.write_str("remote content blocked for document"),
            Self::Cancelled => f.write_str("remote image fetch cancelled"),
            Self::BudgetExceeded => f.write_str("in-flight remote resource byte budget exceeded"),
            Self::InvalidUrl(reason) => write!(f, "invalid remote image url: {reason}"),
            Self::SsrfBlocked(reason) => write!(f, "blocked by SSRF guard: {reason}"),
            Self::TooManyRedirects => f.write_str("exceeded redirect limit"),
            Self::HttpStatus(code) => write!(f, "upstream returned HTTP {code}"),
            Self::NonImageContentType => f.write_str("upstream Content-Type is not image/*"),
            Self::TooLarge => f.write_str("remote image exceeds 10 MiB limit"),
            Self::Timeout => f.write_str("remote image request timed out"),
            Self::Network => f.write_str("remote image network request failed"),
        }
    }
}

impl std::error::Error for RemoteImageError {}

#[derive(Debug)]
struct SsrfDnsError(&'static str);

impl fmt::Display for SsrfDnsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SSRF DNS guard blocked host: {}", self.0)
    }
}

impl std::error::Error for SsrfDnsError {}

#[cfg(any(test, debug_assertions))]
pub type TestDnsLookupFn = Arc<dyn Fn(&str) -> Result<Vec<IpAddr>, std::io::Error> + Send + Sync>;

/// Custom connect-time DNS resolver attached to the persistent shared `reqwest::Client`.
///
/// Rejects any non-public IP address right at TCP connect time so DNS-rebinding TOCTOU between
/// pre-flight check and actual socket connect is impossible, while preserving HTTP connection
/// pooling and TLS session reuse. Explicitly configured proxy hosts are exempted because the
/// target URL itself is still validated by `check_ssrf_target`.
struct SafeDnsResolver {
    allowed_proxy_hosts: Arc<HashSet<String>>,
    #[cfg(any(test, debug_assertions))]
    custom_lookup: Option<TestDnsLookupFn>,
}

impl Resolve for SafeDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host_raw = name.as_str().to_string();
        let host_norm = normalize_host(&host_raw);
        let allowed_proxy_hosts = Arc::clone(&self.allowed_proxy_hosts);
        #[cfg(any(test, debug_assertions))]
        let custom_lookup = self.custom_lookup.clone();

        Box::pin(async move {
            let addrs: Vec<SocketAddr> = {
                #[cfg(any(test, debug_assertions))]
                if let Some(lookup) = custom_lookup {
                    lookup(&host_raw)
                        .map_err(|err| -> Box<dyn std::error::Error + Send + Sync> { Box::new(err) })?
                        .into_iter()
                        .map(|ip| SocketAddr::new(ip, 0))
                        .collect()
                } else {
                    tokio::net::lookup_host((host_raw.as_str(), 0))
                        .await
                        .map_err(|err| -> Box<dyn std::error::Error + Send + Sync> { Box::new(err) })?
                        .collect()
                }
                #[cfg(not(any(test, debug_assertions)))]
                {
                    tokio::net::lookup_host((host_raw.as_str(), 0))
                        .await
                        .map_err(|err| -> Box<dyn std::error::Error + Send + Sync> { Box::new(err) })?
                        .collect()
                }
            };

            if addrs.is_empty() {
                let err: Box<dyn std::error::Error + Send + Sync> = Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "no addresses resolved",
                ));
                return Err(err);
            }

            if !allowed_proxy_hosts.contains(&host_norm)
                && addrs.iter().any(|addr| !is_public_ip(&addr.ip()))
            {
                let err: Box<dyn std::error::Error + Send + Sync> =
                    Box::new(SsrfDnsError("DNS resolved to non-public IP"));
                return Err(err);
            }

            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

fn normalize_host(raw_host: &str) -> String {
    raw_host
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host.trim())
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn collect_proxy_hosts(config: &ProxyConfig, system: &SystemProxySnapshot) -> HashSet<String> {
    let mut hosts = HashSet::new();
    if let Some(custom) = &config.custom {
        let host = normalize_host(&custom.host);
        if !host.is_empty() {
            hosts.insert(host);
        }
    }
    for ep in [&system.http, &system.https, &system.socks5]
        .into_iter()
        .flatten()
    {
        let host = normalize_host(&ep.host);
        if !host.is_empty() {
            hosts.insert(host);
        }
    }
    hosts
}

fn is_ssrf_dns_error(err: &dyn std::error::Error) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = err.source();
    while let Some(source) = current {
        if source.is::<SsrfDnsError>() {
            return true;
        }
        current = source.source();
    }
    false
}

struct FetcherState {
    config: ProxyConfig,
    system: SystemProxySnapshot,
    resolver: Option<Arc<dyn ProxyResolver>>,
    client: Option<Arc<reqwest::Client>>,
    generation: u64,
    last_event_generation: u64,
    proxy_ready: bool,
    state_version: u64,
    resolve_options: ResolveOptions,
    #[cfg(any(test, debug_assertions))]
    accept_invalid_certs: bool,
    #[cfg(any(test, debug_assertions))]
    custom_dns_lookup: Option<TestDnsLookupFn>,
    #[cfg(any(test, debug_assertions))]
    fail_next_client_build: bool,
}

/// Thread-safe, hot-reloadable remote image fetcher backed by `maild-proxy`.
///
/// Reuses a single persistent `reqwest::Client` (preserving connection pooling & TLS sessions)
/// with a connect-time `SafeDnsResolver`, bounded concurrency (`Semaphore(8)`), total in-flight
/// byte budget (`32 MiB`), and per-document `CancelToken` cancellation. Intentionally holds NO
/// resident in-memory image LRU cache.
///
/// Use [`RemoteImageFetcher::new_lazy`] on app startup so neither `detect_system_proxy()` nor
/// `reqwest::Client::build()` runs on the pre-window main thread; the client is built lazily on
/// the first authorized fetch after a validated daemon proxy snapshot has been applied.
pub struct RemoteImageFetcher {
    state: RwLock<FetcherState>,
    proxy_ready_notify: tokio::sync::Notify,
    budget: Arc<ResourceBudget>,
    request_timeout: Duration,
}

impl Default for RemoteImageFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteImageFetcher {
    /// Construct lazily with ZERO pre-window main-thread syscalls (`detect_system_proxy` /
    /// `reqwest::Client::build` are deferred until the first remote fetch AFTER daemon proxy
    /// configuration arrives via [`Self::apply_proxy_config`]).
    pub fn new_lazy() -> Self {
        Self {
            state: RwLock::new(FetcherState {
                config: ProxyConfig::default(),
                system: SystemProxySnapshot::default(),
                resolver: None,
                client: None,
                generation: 0,
                last_event_generation: 0,
                proxy_ready: false,
                state_version: 0,
                resolve_options: ResolveOptions::default(),
                #[cfg(any(test, debug_assertions))]
                accept_invalid_certs: false,
                #[cfg(any(test, debug_assertions))]
                custom_dns_lookup: None,
                #[cfg(any(test, debug_assertions))]
                fail_next_client_build: false,
            }),
            proxy_ready_notify: tokio::sync::Notify::new(),
            budget: Arc::new(ResourceBudget::new()),
            request_timeout: REQUEST_TIMEOUT,
        }
    }

    /// Construct with default `ProxyMode::System` + current OS system proxy snapshot.
    pub fn new() -> Self {
        Self::with_proxy_config(ProxyConfig::default(), detect_system_proxy())
    }

    /// Construct with explicit proxy config and system snapshot.
    pub fn with_proxy_config(config: ProxyConfig, system: SystemProxySnapshot) -> Self {
        Self::with_proxy_config_and_budget(config, system, Arc::new(ResourceBudget::new()))
    }

    /// Construct with explicit proxy config, system snapshot, and shared [`ResourceBudget`].
    pub fn with_proxy_config_and_budget(
        config: ProxyConfig,
        system: SystemProxySnapshot,
        budget: Arc<ResourceBudget>,
    ) -> Self {
        let resolve_options = ResolveOptions::default();
        let client = build_http_client(
            config.clone(),
            system.clone(),
            None,
            resolve_options,
            #[cfg(any(test, debug_assertions))]
            false,
            #[cfg(any(test, debug_assertions))]
            None,
        )
        .expect("build default remote image reqwest client");
        Self {
            state: RwLock::new(FetcherState {
                config,
                system,
                resolver: None,
                client: Some(Arc::new(client)),
                generation: 0,
                last_event_generation: 0,
                proxy_ready: true,
                state_version: 1,
                resolve_options,
                #[cfg(any(test, debug_assertions))]
                accept_invalid_certs: false,
                #[cfg(any(test, debug_assertions))]
                custom_dns_lookup: None,
                #[cfg(any(test, debug_assertions))]
                fail_next_client_build: false,
            }),
            proxy_ready_notify: tokio::sync::Notify::new(),
            budget,
            request_timeout: REQUEST_TIMEOUT,
        }
    }

    /// Returns whether at least one validated proxy policy has been applied.
    pub fn is_proxy_ready(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .proxy_ready
    }

    /// Returns whether the underlying `reqwest::Client` has been lazily instantiated.
    pub fn has_client(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .client
            .is_some()
    }

    /// Shared concurrency + in-flight byte budget used by both `Route::Remote` and `Route::Part`.
    pub fn budget(&self) -> Arc<ResourceBudget> {
        Arc::clone(&self.budget)
    }

    /// Attach an optional [`ProxyResolver`] (e.g. conditional per-URL rules) evaluated before the
    /// global proxy config, atomically refreshing or invalidating the `reqwest::Client`.
    pub fn set_resolver(&self, resolver: Option<Arc<dyn ProxyResolver>>) {
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.resolver = resolver;
        guard.state_version = guard.state_version.wrapping_add(1);
        if guard.client.is_some() {
            match build_http_client(
                guard.config.clone(),
                guard.system.clone(),
                guard.resolver.clone(),
                guard.resolve_options,
                #[cfg(any(test, debug_assertions))]
                guard.accept_invalid_certs,
                #[cfg(any(test, debug_assertions))]
                guard.custom_dns_lookup.clone(),
            ) {
                Ok(client) => guard.client = Some(Arc::new(client)),
                Err(_) => guard.client = None,
            }
        }
    }

    #[cfg(any(test, debug_assertions))]
    pub fn set_accept_invalid_certs(&self, accept: bool) {
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.accept_invalid_certs = accept;
        guard.state_version = guard.state_version.wrapping_add(1);
        if guard.client.is_some() {
            match build_http_client(
                guard.config.clone(),
                guard.system.clone(),
                guard.resolver.clone(),
                guard.resolve_options,
                guard.accept_invalid_certs,
                guard.custom_dns_lookup.clone(),
            ) {
                Ok(client) => guard.client = Some(Arc::new(client)),
                Err(_) => guard.client = None,
            }
        }
    }

    #[cfg(any(test, debug_assertions))]
    pub fn set_custom_dns_lookup(&self, lookup: Option<TestDnsLookupFn>) {
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.custom_dns_lookup = lookup;
        guard.state_version = guard.state_version.wrapping_add(1);
        if guard.client.is_some() {
            match build_http_client(
                guard.config.clone(),
                guard.system.clone(),
                guard.resolver.clone(),
                guard.resolve_options,
                guard.accept_invalid_certs,
                guard.custom_dns_lookup.clone(),
            ) {
                Ok(client) => guard.client = Some(Arc::new(client)),
                Err(_) => guard.client = None,
            }
        }
    }

    #[cfg(any(test, debug_assertions))]
    pub fn fail_next_client_build_for_test(&self) {
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.fail_next_client_build = true;
    }

    #[cfg(any(test, debug_assertions))]
    pub fn client_identity(&self) -> usize {
        let guard = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .client
            .as_ref()
            .map_or(0, |client| Arc::as_ptr(client) as usize)
    }

    #[cfg(any(test, debug_assertions))]
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// Current proxy config snapshot (redacted; never exposes passwords).
    pub fn current_config_redacted(&self) -> (ProxyConfig, u64) {
        let guard = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (guard.config.without_secret(), guard.generation)
    }

    /// Atomically swap the active proxy config + system snapshot and drop any pooled
    /// `reqwest::Client` so stale connections to a previous proxy are closed immediately.
    /// The next authorized fetch lazily builds a fresh client matching this exact generation.
    ///
    /// Stale push generations (`generation > 0 && generation < last_event_generation`) are
    /// ignored; full resyncs (`generation == 0`) always refresh.
    pub fn apply_proxy_config(
        &self,
        config: ProxyConfig,
        system: SystemProxySnapshot,
        generation: u64,
    ) {
        {
            let mut guard = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if generation > 0 {
                if generation < guard.last_event_generation {
                    return;
                }
                guard.last_event_generation = generation;
            }
            guard.config = config;
            guard.system = system;
            guard.generation = generation;
            guard.proxy_ready = true;
            guard.state_version = guard.state_version.wrapping_add(1);
            // Drop any pooled client immediately; rebuild lazily on the next remote image fetch
            // so unused sessions never build a `reqwest::Client` or load TLS roots.
            guard.client = None;
        }
        self.proxy_ready_notify.notify_waiters();
    }

    /// Fetch the latest global proxy config (including optional auth secrets) from `maild` over
    /// local stream IPC (`getProxyConfig { include_secret: true }`) and atomically refresh the
    /// active proxy policy. Never touches OS Keychain and never logs credentials.
    pub async fn refresh_from_bridge(&self, bridge: &Bridge, generation: u64) {
        match bridge.proxy_config_with_secret().await {
            Ok(result) => {
                let (config, system) = convert_client_proxy_result(&result);
                self.apply_proxy_config(config, system, generation);
            }
            Err(error) if error.reason == "proxy_unsupported" => {
                let system = tokio::task::spawn_blocking(detect_system_proxy)
                    .await
                    .unwrap_or_default();
                self.apply_proxy_config(ProxyConfig::default(), system, generation);
            }
            Err(error) => {
                eprintln!(
                    "[maild-ui/remote-image] 同步代理配置失败: code={:?}, reason={}",
                    error.code, error.reason
                );
            }
        }
    }

    /// Handle `Route::Remote(token, idx)` against `store`.
    pub async fn serve_remote(
        &self,
        store: &DocumentStore,
        token: &str,
        index: usize,
    ) -> Result<FetchedImage, RemoteImageError> {
        let (url, cancel) = {
            let document = store.get(token).ok_or(RemoteImageError::NotFound)?;
            if !document.allow_remote {
                return Err(RemoteImageError::Blocked);
            }
            let url = document
                .remote_urls
                .get(index)
                .cloned()
                .ok_or(RemoteImageError::NotFound)?;
            (url, document.cancel_token())
        };
        let result = self.fetch_url_with_cancel(&url, Some(&cancel)).await;
        if let Err(ref err) = result {
            if !matches!(err, RemoteImageError::Cancelled) {
                let host = Url::parse(&url)
                    .ok()
                    .and_then(|u| u.host_str().map(ToOwned::to_owned))
                    .unwrap_or_else(|| "<invalid>".into());
                eprintln!("[maild-ui/remote-image] 抓取失败 ({host}): {err}");
            }
        }
        result
    }

    /// Fetch a single validated remote image URL through the active proxy configuration.
    pub async fn fetch_url(&self, raw_url: &str) -> Result<FetchedImage, RemoteImageError> {
        self.fetch_url_with_cancel(raw_url, None).await
    }

    /// Fetch a single validated remote image URL with optional cooperative cancellation.
    pub async fn fetch_url_with_cancel(
        &self,
        raw_url: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<FetchedImage, RemoteImageError> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(RemoteImageError::Cancelled);
        }
        let fut = self.fetch_url_bounded(raw_url, cancel);
        let timed = tokio::time::timeout(self.request_timeout, fut);
        if let Some(token) = cancel {
            tokio::select! {
                biased;
                () = token.cancelled() => Err(RemoteImageError::Cancelled),
                res = timed => res.map_err(|_| RemoteImageError::Timeout)?,
            }
        } else {
            timed.await.map_err(|_| RemoteImageError::Timeout)?
        }
    }

    async fn fetch_url_bounded(
        &self,
        raw_url: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<FetchedImage, RemoteImageError> {
        let _permit = self
            .budget
            .acquire_slot(cancel)
            .await
            .map_err(|err| match err {
                ResourceBudgetError::Cancelled => RemoteImageError::Cancelled,
                ResourceBudgetError::ByteBudgetExceeded => RemoteImageError::BudgetExceeded,
                ResourceBudgetError::Closed => RemoteImageError::Network,
            })?;
        self.fetch_url_inner(raw_url, cancel).await
    }

    async fn ensure_ready_and_client(
        &self,
        cancel: Option<&CancelToken>,
    ) -> Result<
        (
            Arc<reqwest::Client>,
            ProxyConfig,
            SystemProxySnapshot,
            Option<Arc<dyn ProxyResolver>>,
            ResolveOptions,
        ),
        RemoteImageError,
    > {
        struct BuildSnapshot {
            config: ProxyConfig,
            system: SystemProxySnapshot,
            resolver: Option<Arc<dyn ProxyResolver>>,
            resolve_options: ResolveOptions,
            captured_version: u64,
            #[cfg(any(test, debug_assertions))]
            accept_invalid_certs: bool,
            #[cfg(any(test, debug_assertions))]
            custom_dns_lookup: Option<TestDnsLookupFn>,
        }

        loop {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(RemoteImageError::Cancelled);
            }
            // Register waiter BEFORE inspecting `proxy_ready` to prevent lost wakeups.
            let notified = self.proxy_ready_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let build_snapshot = {
                let guard = self
                    .state
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !guard.proxy_ready {
                    None
                } else if let Some(client) = &guard.client {
                    return Ok((
                        Arc::clone(client),
                        guard.config.clone(),
                        guard.system.clone(),
                        guard.resolver.clone(),
                        guard.resolve_options,
                    ));
                } else {
                    Some(BuildSnapshot {
                        config: guard.config.clone(),
                        system: guard.system.clone(),
                        resolver: guard.resolver.clone(),
                        resolve_options: guard.resolve_options,
                        captured_version: guard.state_version,
                        #[cfg(any(test, debug_assertions))]
                        accept_invalid_certs: guard.accept_invalid_certs,
                        #[cfg(any(test, debug_assertions))]
                        custom_dns_lookup: guard.custom_dns_lookup.clone(),
                    })
                }
            };

            let Some(snap) = build_snapshot else {
                // Fail-closed until daemon proxy snapshot arrives (never sends unproxied requests).
                if let Some(token) = cancel {
                    tokio::select! {
                        biased;
                        () = token.cancelled() => return Err(RemoteImageError::Cancelled),
                        () = notified => {}
                    }
                } else {
                    notified.await;
                }
                continue;
            };

            #[cfg(any(test, debug_assertions))]
            {
                let mut guard = self
                    .state
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.fail_next_client_build {
                    guard.fail_next_client_build = false;
                    return Err(RemoteImageError::Network);
                }
            }

            let captured_version = snap.captured_version;
            let built = tokio::task::spawn_blocking(move || {
                build_http_client(
                    snap.config,
                    snap.system,
                    snap.resolver,
                    snap.resolve_options,
                    #[cfg(any(test, debug_assertions))]
                    snap.accept_invalid_certs,
                    #[cfg(any(test, debug_assertions))]
                    snap.custom_dns_lookup,
                )
            })
            .await
            .map_err(|_| RemoteImageError::Network)?
            .map_err(|_| {
                eprintln!("[maild-ui/remote-image] 懒初始化 HTTP 客户端失败，下次请求将重试");
                RemoteImageError::Network
            })?;

            let client = Arc::new(built);
            let mut guard = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.proxy_ready && guard.state_version == captured_version {
                guard.client = Some(Arc::clone(&client));
                return Ok((
                    client,
                    guard.config.clone(),
                    guard.system.clone(),
                    guard.resolver.clone(),
                    guard.resolve_options,
                ));
            }
            // A newer proxy generation arrived while building; drop stale client and retry.
        }
    }

    async fn fetch_url_inner(
        &self,
        raw_url: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<FetchedImage, RemoteImageError> {
        let mut current = parse_and_validate_url(raw_url)?;
        let (client, config, system, resolver, resolve_options) =
            self.ensure_ready_and_client(cancel).await?;

        let mut redirects = 0usize;
        loop {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(RemoteImageError::Cancelled);
            }
            let host = current
                .host_str()
                .ok_or(RemoteImageError::InvalidUrl("missing host"))?;
            let port = current
                .port_or_known_default()
                .ok_or(RemoteImageError::InvalidUrl("missing port"))?;
            let scheme = match current.scheme() {
                "https" => TargetScheme::Https,
                "http" => TargetScheme::Http,
                _ => return Err(RemoteImageError::InvalidUrl("scheme must be http or https")),
            };

            let route = resolve_url_route(
                &config,
                &system,
                resolver.as_deref(),
                &ProxyContext::new(maild_proxy::ProxyTarget::new(host, port, scheme))
                    .with_purpose(maild_proxy::ProxyPurpose::RemoteImage),
                resolve_options,
            );
            // Syntactic SSRF validation (loopback / private literals / internal suffixes) runs
            // before every hop; for Direct connections, connect-time IP validation is enforced
            // atomically by `SafeDnsResolver` on the persistent `reqwest::Client` (no TOCTOU).
            check_ssrf_target(host, port, &route).await?;

            // Build a brand-new request on every hop so no sensitive headers (`Authorization`,
            // `Cookie`, `Referer`) can ever be forwarded across redirects.
            let mut response = client
                .get(current.clone())
                .header("Referrer-Policy", HeaderValue::from_static("no-referrer"))
                .header(ACCEPT, HeaderValue::from_static("image/*"))
                .send()
                .await
                .map_err(|err| {
                    if is_ssrf_dns_error(&err) {
                        RemoteImageError::SsrfBlocked("DNS resolved to non-public IP")
                    } else if err.is_timeout() {
                        RemoteImageError::Timeout
                    } else {
                        RemoteImageError::Network
                    }
                })?;

            let status = response.status();
            if is_redirect(status) {
                if redirects >= MAX_REDIRECTS {
                    return Err(RemoteImageError::TooManyRedirects);
                }
                let location = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or(RemoteImageError::InvalidUrl("redirect missing Location"))?;
                let next = current
                    .join(location)
                    .map_err(|_| RemoteImageError::InvalidUrl("invalid redirect Location"))?;
                current = validate_parsed_url(next)?;
                redirects += 1;
                continue;
            }

            if !status.is_success() {
                return Err(RemoteImageError::HttpStatus(status.as_u16()));
            }

            let content_type = parse_image_content_type(response.headers())?;

            let declared_len = response
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<usize>().ok());
            if declared_len.is_some_and(|len| len > MAX_REMOTE_IMAGE_BYTES) {
                return Err(RemoteImageError::TooLarge);
            }

            let mut byte_guard = self
                .budget
                .reserve_bytes(declared_len.unwrap_or(0))
                .map_err(|_| RemoteImageError::BudgetExceeded)?;

            let mut bytes = Vec::with_capacity(declared_len.unwrap_or(0).min(64 * 1024));
            while let Some(chunk) = response.chunk().await.map_err(|err| {
                if err.is_timeout() {
                    RemoteImageError::Timeout
                } else {
                    RemoteImageError::Network
                }
            })? {
                if cancel.is_some_and(CancelToken::is_cancelled) {
                    return Err(RemoteImageError::Cancelled);
                }
                let new_len = bytes.len().saturating_add(chunk.len());
                if new_len > MAX_REMOTE_IMAGE_BYTES {
                    return Err(RemoteImageError::TooLarge);
                }
                if new_len > byte_guard.reserved() {
                    byte_guard
                        .try_grow(new_len - byte_guard.reserved())
                        .map_err(|_| RemoteImageError::BudgetExceeded)?;
                }
                bytes.extend_from_slice(&chunk);
            }

            return Ok(FetchedImage {
                content_type,
                bytes,
            });
        }
    }
}

fn build_http_client(
    config: ProxyConfig,
    system: SystemProxySnapshot,
    resolver: Option<Arc<dyn ProxyResolver>>,
    resolve_options: ResolveOptions,
    #[cfg(any(test, debug_assertions))] accept_invalid_certs: bool,
    #[cfg(any(test, debug_assertions))] custom_dns_lookup: Option<TestDnsLookupFn>,
) -> Result<reqwest::Client, reqwest::Error> {
    let allowed_proxy_hosts = Arc::new(collect_proxy_hosts(&config, &system));
    let safe_dns = SafeDnsResolver {
        allowed_proxy_hosts,
        #[cfg(any(test, debug_assertions))]
        custom_lookup: custom_dns_lookup,
    };
    let builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .dns_resolver(Arc::new(safe_dns));
    #[cfg(any(test, debug_assertions))]
    let builder = if accept_invalid_certs {
        builder.danger_accept_invalid_certs(true)
    } else {
        builder
    };
    apply_proxy_with_resolver(
        builder,
        config,
        system,
        resolver,
        ProxyContextDefaults::remote_image(),
        resolve_options,
    )
    .build()
}

fn is_redirect(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

fn parse_and_validate_url(raw: &str) -> Result<Url, RemoteImageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(RemoteImageError::InvalidUrl("empty or control chars"));
    }
    let parsed = Url::parse(trimmed).map_err(|_| RemoteImageError::InvalidUrl("parse failed"))?;
    validate_parsed_url(parsed)
}

fn validate_parsed_url(parsed: Url) -> Result<Url, RemoteImageError> {
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(RemoteImageError::InvalidUrl("unsupported scheme"));
    }
    if !parsed.has_host() {
        return Err(RemoteImageError::InvalidUrl("missing host"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(RemoteImageError::InvalidUrl("embedded credentials forbidden"));
    }
    Ok(parsed)
}

fn parse_image_content_type(
    headers: &reqwest::header::HeaderMap,
) -> Result<String, RemoteImageError> {
    let raw = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .ok_or(RemoteImageError::NonImageContentType)?;
    let media = raw.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let Some(subtype) = media.strip_prefix("image/") else {
        return Err(RemoteImageError::NonImageContentType);
    };
    if subtype.is_empty()
        || !subtype
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
    {
        return Err(RemoteImageError::NonImageContentType);
    }
    Ok(media)
}

/// SSRF guard evaluated before EVERY hop (initial URL + every redirect target).
///
/// - Rejects loopback hosts, internal/local domain suffixes, single-label hostnames, and
///   non-public IPv4/IPv6 literals regardless of proxy mode.
/// - For `Direct` and local-DNS `socks5`, resolves DNS locally and requires EVERY resolved IP to
///   be globally routable (`is_public_ip`).
async fn check_ssrf_target(
    raw_host: &str,
    port: u16,
    route: &ResolvedRoute,
) -> Result<(), RemoteImageError> {
    let host = raw_host
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host.trim())
        .trim_end_matches('.')
        .to_ascii_lowercase();

    if host.is_empty() {
        return Err(RemoteImageError::SsrfBlocked("empty host"));
    }
    if is_loopback_host(&host) {
        return Err(RemoteImageError::SsrfBlocked("loopback host"));
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !is_public_ip(&ip) {
            return Err(RemoteImageError::SsrfBlocked("non-public IP literal"));
        }
        return Ok(());
    }
    if !host.contains('.') {
        return Err(RemoteImageError::SsrfBlocked("single-label hostname"));
    }
    for suffix in [".local", ".internal", ".localdomain", ".home.arpa", ".lan"] {
        if host.ends_with(suffix) {
            return Err(RemoteImageError::SsrfBlocked("internal domain suffix"));
        }
    }

    // For `Direct` routes, connect-time DNS resolution & IP validation is performed atomically
    // inside `SafeDnsResolver` on the persistent `reqwest::Client`, eliminating the TOCTOU gap
    // between pre-flight lookup and TCP connect. For local-DNS `socks5` proxies (where reqwest
    // resolves locally outside the direct HTTP connector), we still validate DNS here.
    let needs_preflight_socks5_dns = match route {
        ResolvedRoute::Direct => false,
        ResolvedRoute::Proxy(ep) => ep.protocol == ProxyProtocol::Socks5,
    };
    if needs_preflight_socks5_dns {
        let resolved = tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|_| RemoteImageError::Network)?;
        let addrs: Vec<std::net::SocketAddr> = resolved.collect();
        if addrs.is_empty() {
            return Err(RemoteImageError::Network);
        }
        if addrs.iter().any(|addr| !is_public_ip(&addr.ip())) {
            return Err(RemoteImageError::SsrfBlocked("DNS resolved to non-public IP"));
        }
    }
    Ok(())
}

pub(crate) use maild_proxy::ssrf::is_public_ip;

/// Convert `maild_client::ProxyConfigResult` (from `getProxyConfig { include_secret: true }`)
/// into core `maild_proxy` types.
pub fn convert_client_proxy_result(
    result: &maild_client::ProxyConfigResult,
) -> (ProxyConfig, SystemProxySnapshot) {
    let mode = match result.config.mode.trim().to_ascii_lowercase().as_str() {
        "direct" => ProxyMode::Direct,
        "custom" => ProxyMode::Custom,
        _ => ProxyMode::System,
    };
    let custom = result.config.custom.as_ref().and_then(|c| {
        let protocol = ProxyProtocol::parse_scheme(&c.protocol).ok()?;
        if c.host.trim().is_empty() || c.port == 0 {
            return None;
        }
        Some(CustomProxyConfig {
            protocol,
            host: c.host.clone(),
            port: c.port,
            username: c.username.clone(),
            password: c.password.clone(),
            bypass: c.bypass.clone(),
        })
    });
    let config = if mode == ProxyMode::Custom && custom.is_none() {
        ProxyConfig::default()
    } else {
        ProxyConfig { mode, custom }
    };

    let convert_ep = |ep: &maild_client::ProxyEndpointInfo| -> Option<ProxyEndpoint> {
        let protocol = ProxyProtocol::parse_scheme(&ep.protocol).ok()?;
        if ep.host.trim().is_empty() || ep.port == 0 {
            return None;
        }
        Some(ProxyEndpoint {
            protocol,
            host: ep.host.clone(),
            port: ep.port,
            username: ep.username.clone(),
            password: ep.password.clone(),
        })
    };

    let sys = &result.effective_system;
    let system = SystemProxySnapshot {
        http: sys.http.as_ref().and_then(convert_ep),
        https: sys.https.as_ref().and_then(convert_ep),
        socks5: sys.socks5.as_ref().and_then(convert_ep),
        bypass: sys.bypass.clone(),
        exclude_simple_hostnames: sys.exclude_simple_hostnames,
        pac_url: sys.pac_url.clone(),
        source: sys.source.clone(),
    };
    (config, system)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation_allows_only_http_and_https_without_userinfo() {
        assert!(parse_and_validate_url("https://cdn.example.test/a.png").is_ok());
        assert!(parse_and_validate_url("http://cdn.example.test:8080/a.png").is_ok());
        assert!(parse_and_validate_url("file:///etc/passwd").is_err());
        assert!(parse_and_validate_url("ftp://cdn.example.test/a.png").is_err());
        assert!(parse_and_validate_url("data:image/png;base64,AA==").is_err());
        assert!(parse_and_validate_url("https://user:pass@cdn.example.test/a.png").is_err());
    }

    #[test]
    fn content_type_validation_requires_image_media_type() {
        let check = |value: &str| {
            let mut map = reqwest::header::HeaderMap::new();
            map.insert(CONTENT_TYPE, HeaderValue::from_str(value).unwrap());
            parse_image_content_type(&map)
        };
        assert_eq!(check("image/png").unwrap(), "image/png");
        assert_eq!(
            check("IMAGE/SVG+XML; charset=utf-8").unwrap(),
            "image/svg+xml"
        );
        assert_eq!(check("image/webp").unwrap(), "image/webp");
        assert!(check("text/html; charset=utf-8").is_err());
        assert!(check("application/javascript").is_err());
        assert!(check("image/").is_err());
        assert!(check("image/png/extra").is_err());
        assert!(parse_image_content_type(&reqwest::header::HeaderMap::new()).is_err());
    }

    #[tokio::test]
    async fn ssrf_guard_blocks_loopback_private_link_local_and_internal_hosts() {
        let via_proxy = ResolvedRoute::Proxy(ProxyEndpoint {
            protocol: ProxyProtocol::Http,
            host: "127.0.0.1".into(),
            port: 8080,
            username: None,
            password: None,
        });
        for blocked in [
            "localhost",
            "sub.localhost",
            "127.0.0.1",
            "127.5.6.7",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "[::1]",
            "fe80::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "printer.local",
            "metadata.internal",
            "intranet",
        ] {
            assert!(
                matches!(
                    check_ssrf_target(blocked, 80, &via_proxy).await,
                    Err(RemoteImageError::SsrfBlocked(_))
                ),
                "{blocked} must be blocked by SSRF guard"
            );
        }
        assert!(check_ssrf_target("cdn.example.test", 443, &via_proxy)
            .await
            .is_ok());
        assert!(check_ssrf_target("93.184.216.34", 443, &via_proxy)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn lazy_fetcher_defers_client_init_blocks_until_proxy_ready_and_retries_build_failures() {
        let fetcher = Arc::new(
            RemoteImageFetcher::new_lazy().with_request_timeout(Duration::from_millis(80)),
        );
        assert!(!fetcher.is_proxy_ready());
        assert!(!fetcher.has_client());

        // Before proxy policy arrives, remote fetches MUST NOT make unproxied requests.
        let err = fetcher
            .fetch_url("https://cdn.example.test/pixel.png")
            .await
            .expect_err("must not fetch before proxy policy is ready");
        assert_eq!(err, RemoteImageError::Timeout);
        assert!(!fetcher.has_client());

        // Applying generation 5 unlocks proxy readiness lazily (still no client until first fetch),
        // and stale generation 3 is ignored.
        let gen5 = ProxyConfig {
            mode: ProxyMode::Custom,
            custom: Some(CustomProxyConfig {
                protocol: ProxyProtocol::Http,
                host: "127.0.0.1".into(),
                port: 18080,
                username: None,
                password: None,
                bypass: vec![],
            }),
        };
        fetcher.apply_proxy_config(gen5.clone(), SystemProxySnapshot::default(), 5);
        assert!(fetcher.is_proxy_ready());
        assert!(!fetcher.has_client());
        fetcher.apply_proxy_config(ProxyConfig::default(), SystemProxySnapshot::default(), 3);
        let (cfg, generation) = fetcher.current_config_redacted();
        assert_eq!(generation, 5);
        assert_eq!(cfg.mode, ProxyMode::Custom);

        // Transient client-build failure is retryable and does NOT permanently poison the fetcher.
        fetcher.fail_next_client_build_for_test();
        let err = fetcher
            .fetch_url("https://cdn.example.test/pixel.png")
            .await
            .expect_err("injected transient client build error");
        assert_eq!(err, RemoteImageError::Network);
        assert!(!fetcher.has_client());

        // Subsequent request builds the client cleanly (and honors SSRF/DNS policy).
        fetcher.apply_proxy_config(
            ProxyConfig {
                mode: ProxyMode::Direct,
                custom: None,
            },
            SystemProxySnapshot::default(),
            6,
        );
        fetcher.set_custom_dns_lookup(Some(Arc::new(|_| {
            Ok(vec![IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)])
        })));
        let err = fetcher
            .fetch_url("http://rebind.example.test/pixel.png")
            .await
            .expect_err("DNS rebind blocked after retryable lazy client build");
        assert!(matches!(err, RemoteImageError::SsrfBlocked(_)));
        assert!(fetcher.has_client());
    }
}
