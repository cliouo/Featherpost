//! Built-in OpenAI-compatible [`TranslationProvider`] routing through `maild-proxy`
//! (`ProxyPurpose::Translation`).
//!
//! Security & reliability invariants:
//! - **First valid proxy snapshot guard**: refuses outbound requests until `apply_proxy_snapshot`
//!   has succeeded at least once; rejects stale `generation` overwrites; never silently falls back
//!   to `Direct` on proxy fetch failure.
//! - **Transport hardening**: `redirect::Policy::none()`, rejects embedded userinfo/query/fragment,
//!   requires `https://` for public hosts, allows keyless `http://` on loopback (always `Direct`
//!   via `maild-proxy`), flags plaintext LAN `http://`.
//! - **DNS pinning for Direct public HTTPS**: resolves locally, rejects non-public IPs, and pins
//!   the verified `SocketAddr`s into the client builder to prevent DNS rebinding TOCTOU.
//! - **Strict JSON contract**: `temperature: 0.1`, `response_format: {"type": "json_object"}`,
//!   payload `{"items":[{"id":0,"text":"..."}]}`. Retries AT MOST ONCE without `response_format`
//!   within the same total deadline budget ONLY when upstream HTTP 400 clearly indicates
//!   `response_format` is unsupported.
//! - **Hard limits & sanitization**: connect timeout, total request deadline, max response bytes,
//!   max expansion ratio, strict item count + unique/complete ID validation, and sanitized errors
//!   (never leaking email text, API key, or raw upstream response body).

use std::collections::{HashMap, HashSet};
use std::fmt;
#[cfg(any(test, debug_assertions))]
use std::net::IpAddr;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use maild_proxy::reqwest_adapter::{apply_proxy_with_resolver, resolve_url_route};
use maild_proxy::{
    ProxyConfig, ProxyContextDefaults, ProxyMode, ProxyProtocol, ProxyResolver, ProxyTarget,
    ResolveOptions, ResolvedRoute, SystemProxySnapshot, TargetScheme,
};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HeaderValue, RETRY_AFTER};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Notify;

use crate::config::ResolvedOpenAiConfig;
use crate::endpoint::{
    classify_host, is_forbidden_ip, is_loopback_ip, is_public_ip, normalize_host,
    EndpointTransport, HostClass, NormalizedServiceIdentity,
};
use crate::error::{sanitize_http_status, sanitize_reqwest_error, TranslateError};
use crate::types::{
    validate_batch_response, BatchExecutionContext, BatchLimits, ContentKind, ProbeResult,
    ProbeStage, ProviderCapabilities, ProviderKind, ProviderMetadata, TextBlock, TranslatedBlock,
    TranslationBatchRequest, TranslationBatchResponse, TranslationProvider,
    BUILTIN_OPENAI_PROVIDER_ID, DEFAULT_MAX_EXPANSION_RATIO, HOST_DEFAULT_BATCH_LIMITS,
};

/// Default HTTP connect timeout for translation requests.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Default total active deadline budget for a single batch request (including any 400 fallback
/// and retry active calls, excluding known 429 cooldown waits).
pub const DEFAULT_TOTAL_DEADLINE: Duration = Duration::from_secs(45);
/// Default deadline for `probe`.
pub const DEFAULT_PROBE_DEADLINE: Duration = Duration::from_secs(15);
/// Default maximum raw HTTP response body size (256 KiB).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 256 * 1024;
/// Default whole-job backstop when a direct caller does not supply an explicit deadline.
const DEFAULT_FALLBACK_OVERALL_BACKSTOP: Duration = Duration::from_secs(15 * 60);

/// Built-in adaptive concurrency bounds (V1).
pub const BUILTIN_PUBLIC_INITIAL_CONCURRENCY: usize = 2;
pub const BUILTIN_PUBLIC_MAX_CONCURRENCY: usize = 3;
pub const BUILTIN_LOCAL_MAX_CONCURRENCY: usize = 1;
const CLEAN_WINDOWS_FOR_RAMP: usize = 2;

/// Rate-limit retry caps preventing retry storms across single batches and whole jobs.
pub const MAX_BATCH_RATE_LIMIT_RETRIES: usize = 3;
pub const MAX_JOB_RATE_LIMIT_RETRIES: usize = 8;
const MAX_RETRY_AFTER_CAP_SECS: u64 = 86_400; // 24h overflow guard for Instant arithmetic
const BASE_BACKOFF_MS: u64 = 500;
const MAX_BACKOFF_MS: u64 = 30_000;
const INITIAL_PACING_MS: u64 = 150;
const MAX_PACING_MS: u64 = 5_000;

/// Default batch limits for the built-in OpenAI-compatible provider (allows up to V1 cap 3 on
/// public HTTPS; loopback/LAN stays at 1). Does NOT alter `HOST_DEFAULT_BATCH_LIMITS`.
pub const BUILTIN_OPENAI_BATCH_LIMITS: BatchLimits = BatchLimits {
    max_batch_items: HOST_DEFAULT_BATCH_LIMITS.max_batch_items,
    max_batch_chars: HOST_DEFAULT_BATCH_LIMITS.max_batch_chars,
    max_concurrency: BUILTIN_PUBLIC_MAX_CONCURRENCY,
};

/// Configurable runtime limits for [`OpenAiCompatibleProvider`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenAiHttpLimits {
    pub connect_timeout: Duration,
    pub total_deadline: Duration,
    pub probe_deadline: Duration,
    pub max_response_bytes: usize,
    pub max_expansion_ratio: usize,
    pub batch_limits: BatchLimits,
}

impl Default for OpenAiHttpLimits {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            total_deadline: DEFAULT_TOTAL_DEADLINE,
            probe_deadline: DEFAULT_PROBE_DEADLINE,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            max_expansion_ratio: DEFAULT_MAX_EXPANSION_RATIO,
            batch_limits: BUILTIN_OPENAI_BATCH_LIMITS,
        }
    }
}

/// Process-wide shared endpoint scheduler keyed by normalized endpoint identity (`canonical_key`),
/// coordinating adaptive concurrency, 429 cooldown merging, single-probe recovery, and RPM pacing
/// across all emails and windows targeting the same built-in endpoint.
pub struct EndpointScheduler {
    state: Mutex<EndpointSchedulerState>,
    notify: Notify,
}

#[derive(Debug)]
struct EndpointSchedulerState {
    window: usize,
    max_window: usize,
    in_flight: usize,
    success_in_window: usize,
    clean_full_windows: usize,
    window_saturated: bool,
    blocked_until: Option<Instant>,
    probe_required: bool,
    probe_in_flight: bool,
    consecutive_429s: u32,
    cooldown_epoch: u64,
    min_launch_interval: Duration,
    next_launch_at: Option<Instant>,
}

/// Snapshot of an [`EndpointScheduler`]'s observable state (useful for diagnostics & tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EndpointSchedulerSnapshot {
    pub window: usize,
    pub max_window: usize,
    pub in_flight: usize,
    pub clean_full_windows: usize,
    pub probe_required: bool,
    pub probe_in_flight: bool,
    pub blocked_until: Option<Instant>,
    pub consecutive_429s: u32,
    pub min_launch_interval: Duration,
}

struct SchedulerPermit {
    scheduler: Arc<EndpointScheduler>,
    is_probe: bool,
    launch_epoch: u64,
    released: bool,
}

impl EndpointScheduler {
    pub fn for_transport(transport: EndpointTransport) -> Self {
        let (initial, max_window) = if transport.is_public() {
            (BUILTIN_PUBLIC_INITIAL_CONCURRENCY, BUILTIN_PUBLIC_MAX_CONCURRENCY)
        } else {
            (BUILTIN_LOCAL_MAX_CONCURRENCY, BUILTIN_LOCAL_MAX_CONCURRENCY)
        };
        Self {
            state: Mutex::new(EndpointSchedulerState {
                window: initial,
                max_window,
                in_flight: 0,
                success_in_window: 0,
                clean_full_windows: 0,
                window_saturated: false,
                blocked_until: None,
                probe_required: false,
                probe_in_flight: false,
                consecutive_429s: 0,
                cooldown_epoch: 0,
                min_launch_interval: Duration::ZERO,
                next_launch_at: None,
            }),
            notify: Notify::new(),
        }
    }

    pub fn current_window(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .window
    }

    pub fn cooldown_until(&self) -> Option<Instant> {
        let now = Instant::now();
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.blocked_until.filter(|&until| until > now)
    }

    pub fn snapshot(&self) -> EndpointSchedulerSnapshot {
        let g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        EndpointSchedulerSnapshot {
            window: g.window,
            max_window: g.max_window,
            in_flight: g.in_flight,
            clean_full_windows: g.clean_full_windows,
            probe_required: g.probe_required,
            probe_in_flight: g.probe_in_flight,
            blocked_until: g.blocked_until,
            consecutive_429s: g.consecutive_429s,
            min_launch_interval: g.min_launch_interval,
        }
    }

    async fn acquire(
        self: &Arc<Self>,
        overall_deadline: Instant,
        cancel_flag: Option<&AtomicBool>,
        cancel_notify: Option<&Notify>,
    ) -> Result<SchedulerPermit, TranslateError> {
        loop {
            if is_cancelled(cancel_flag) {
                return Err(TranslateError::Cancelled);
            }

            let notified = self.notify.notified();
            tokio::pin!(notified);

            let wait_target: Option<(Instant, bool)>;
            {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let now = Instant::now();

                // 1. Honor shared 429 cooldown without holding any in-flight slot.
                let mut blocked = None;
                if let Some(until) = state.blocked_until {
                    if until > now {
                        if until >= overall_deadline {
                            return Err(TranslateError::RateLimited);
                        }
                        blocked = Some((until, true));
                    } else {
                        state.blocked_until = None;
                    }
                }

                if blocked.is_some() {
                    wait_target = blocked;
                } else if state.probe_required {
                    // 2. After cooldown expires, allow EXACTLY 1 probe request while holding
                    //    all other waiters until the probe succeeds.
                    if !state.probe_in_flight && state.in_flight == 0 {
                        state.probe_in_flight = true;
                        state.in_flight = 1;
                        state.window_saturated = state.in_flight >= state.window;
                        let launch_epoch = state.cooldown_epoch;
                        return Ok(SchedulerPermit {
                            scheduler: Arc::clone(self),
                            is_probe: true,
                            launch_epoch,
                            released: false,
                        });
                    }
                    wait_target = None;
                } else if state.in_flight < state.window {
                    // 3. Enforce RPM launch pacing if active under sustained pressure.
                    let pacing_wait = state.next_launch_at.filter(|&next_at| next_at > now);
                    if let Some(next_at) = pacing_wait {
                        if next_at >= overall_deadline {
                            return Err(TranslateError::RateLimited);
                        }
                        wait_target = Some((next_at, true));
                    } else {
                        state.in_flight += 1;
                        if state.in_flight >= state.window {
                            state.window_saturated = true;
                        }
                        if !state.min_launch_interval.is_zero() {
                            state.next_launch_at = now.checked_add(state.min_launch_interval);
                        }
                        let launch_epoch = state.cooldown_epoch;
                        return Ok(SchedulerPermit {
                            scheduler: Arc::clone(self),
                            is_probe: false,
                            launch_epoch,
                            released: false,
                        });
                    }
                } else {
                    wait_target = None;
                }
            }

            if Instant::now() >= overall_deadline {
                return Err(if wait_target.is_some_and(|(_, rl)| rl) {
                    TranslateError::RateLimited
                } else {
                    TranslateError::Timeout
                });
            }

            let wake_at = match wait_target {
                Some((t, _)) => t.min(overall_deadline),
                None => overall_deadline,
            };

            let cancel_wait = async {
                match cancel_notify {
                    Some(n) => {
                        let fut = n.notified();
                        tokio::pin!(fut);
                        if is_cancelled(cancel_flag) {
                            return;
                        }
                        fut.await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                biased;
                () = cancel_wait => {
                    return Err(TranslateError::Cancelled);
                }
                () = &mut notified => {}
                () = tokio::time::sleep_until(tokio::time::Instant::from_std(wake_at)) => {}
            }
        }
    }

    fn complete_success(&self, is_probe: bool, launch_epoch: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        state.in_flight = state.in_flight.saturating_sub(1);
        if is_probe {
            state.probe_in_flight = false;
            if launch_epoch == state.cooldown_epoch {
                state.probe_required = false;
                state.consecutive_429s = 0;
                if !state.min_launch_interval.is_zero() {
                    state.next_launch_at = now.checked_add(state.min_launch_interval);
                }
            }
        }

        // Only count congestion-free successes from the current epoch (post any 429 wave).
        if launch_epoch == state.cooldown_epoch && !state.probe_required {
            state.success_in_window += 1;
            if state.success_in_window >= state.window && (state.window_saturated || state.window == 1)
            {
                state.success_in_window = 0;
                state.clean_full_windows += 1;
                state.window_saturated = state.in_flight >= state.window;

                // Relax RPM pacing on clean full windows.
                if !state.min_launch_interval.is_zero() {
                    let next = state.min_launch_interval / 2;
                    state.min_launch_interval = if next < Duration::from_millis(50) {
                        Duration::ZERO
                    } else {
                        next
                    };
                }

                // Increment concurrency +1 after 2 consecutive congestion-free full windows
                // (V1 cap: 3 for PublicHttps, 1 for Loopback/LAN).
                if state.clean_full_windows >= CLEAN_WINDOWS_FOR_RAMP {
                    state.clean_full_windows = 0;
                    if state.window < state.max_window {
                        state.window += 1;
                    }
                }
            }
        }
        drop(state);
        self.notify.notify_waiters();
    }

    fn complete_rate_limit(
        &self,
        is_probe: bool,
        launch_epoch: u64,
        retry_after: Option<Duration>,
    ) -> Instant {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        state.in_flight = state.in_flight.saturating_sub(1);
        if is_probe {
            state.probe_in_flight = false;
        }

        // New congestion wave (not a peer already in-flight before the current cooldown epoch).
        let is_new_wave = launch_epoch == state.cooldown_epoch;
        if is_new_wave {
            state.window = (state.window / 2).max(1);
            state.success_in_window = 0;
            state.clean_full_windows = 0;
            state.window_saturated = false;
            state.consecutive_429s = state.consecutive_429s.saturating_add(1);
            state.cooldown_epoch = state.cooldown_epoch.saturating_add(1);

            // Engage or tighten RPM pacing under sustained pressure.
            if state.min_launch_interval.is_zero() {
                state.min_launch_interval = Duration::from_millis(INITIAL_PACING_MS);
            } else if state.consecutive_429s >= 2 {
                let doubled = state
                    .min_launch_interval
                    .saturating_mul(2)
                    .min(Duration::from_millis(MAX_PACING_MS));
                state.min_launch_interval = doubled;
            }
        }

        let delay = match retry_after {
            Some(ra) => ra.min(Duration::from_secs(MAX_RETRY_AFTER_CAP_SECS)),
            None => compute_backoff_with_jitter(state.consecutive_429s.max(1)),
        };

        let target = now
            .checked_add(delay)
            .unwrap_or_else(|| now + Duration::from_secs(MAX_RETRY_AFTER_CAP_SECS));

        state.blocked_until = Some(match state.blocked_until {
            Some(existing) if existing > target => existing,
            _ => target,
        });
        state.probe_required = true;
        let effective_until = state.blocked_until.unwrap_or(target);

        drop(state);
        self.notify.notify_waiters();
        effective_until
    }

    fn complete_neutral(&self, is_probe: bool, launch_epoch: u64, clear_probe: bool) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.in_flight = state.in_flight.saturating_sub(1);
        if is_probe {
            state.probe_in_flight = false;
            if clear_probe && launch_epoch == state.cooldown_epoch {
                state.probe_required = false;
            }
        }
        drop(state);
        self.notify.notify_waiters();
    }
}

impl SchedulerPermit {
    fn record_success(mut self) {
        self.released = true;
        self.scheduler
            .complete_success(self.is_probe, self.launch_epoch);
    }

    fn record_rate_limit(mut self, retry_after: Option<Duration>) -> Instant {
        self.released = true;
        self.scheduler
            .complete_rate_limit(self.is_probe, self.launch_epoch, retry_after)
    }

    fn release_neutral(mut self, clear_probe: bool) {
        self.released = true;
        self.scheduler
            .complete_neutral(self.is_probe, self.launch_epoch, clear_probe);
    }
}

impl Drop for SchedulerPermit {
    fn drop(&mut self) {
        if !self.released {
            self.released = true;
            // Dropped via cancellation/abort/early error: release slot and probe lock so waiters
            // can make progress (keep `probe_required` intact if a probe was cancelled).
            self.scheduler
                .complete_neutral(self.is_probe, self.launch_epoch, false);
        }
    }
}

static SHARED_ENDPOINT_SCHEDULERS: OnceLock<Mutex<HashMap<String, Arc<EndpointScheduler>>>> =
    OnceLock::new();

/// Look up (or create) the process-wide shared [`EndpointScheduler`] for a normalized endpoint.
pub fn shared_endpoint_scheduler(identity: &NormalizedServiceIdentity) -> Arc<EndpointScheduler> {
    let key = identity.canonical_key();
    let map_lock = SHARED_ENDPOINT_SCHEDULERS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = map_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Arc::clone(
        map.entry(key)
            .or_insert_with(|| Arc::new(EndpointScheduler::for_transport(identity.transport))),
    )
}

fn is_cancelled(flag: Option<&AtomicBool>) -> bool {
    flag.is_some_and(|f| f.load(Ordering::SeqCst))
}

fn compute_backoff_with_jitter(consecutive_429s: u32) -> Duration {
    let shift = consecutive_429s.saturating_sub(1).min(6);
    let base_ms = (BASE_BACKOFF_MS.saturating_mul(1u64 << shift)).min(MAX_BACKOFF_MS);
    let jitter_span = (base_ms / 2).max(1);
    let mut rnd = [0u8; 8];
    let jitter_ms = if getrandom::fill(&mut rnd).is_ok() {
        u64::from_le_bytes(rnd) % (jitter_span + 1)
    } else {
        jitter_span / 2
    };
    Duration::from_millis(base_ms.saturating_add(jitter_ms).min(MAX_BACKOFF_MS))
}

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

/// Connect-time DNS resolver attached to the persistent [`reqwest::Client`].
///
/// Enforces SSRF & DNS-rebinding protection atomically at TCP connect time while preserving
/// HTTP/1.1 keep-alive and HTTP/2 connection pooling across translation batches:
/// - Public HTTPS endpoints (`HostClass::Public`): EVERY resolved IP must be globally routable
///   (`is_public_ip`). Any loopback/RFC1918/link-local/CGNAT/ULA/reserved IP is rejected before
///   connect.
/// - Loopback endpoints (`HostClass::Loopback`, e.g. `localhost` for local Ollama): every resolved
///   IP must be loopback.
/// - Explicitly configured LAN endpoints (`HostClass::Lan`, e.g. `.local`/`.lan`/single-label):
///   every resolved IP must be routable (`!is_forbidden_ip`).
/// - Active proxy hosts (`allowed_proxy_hosts`): exempted from public-IP restriction so local/LAN
///   proxies keep working while target endpoints remain strictly validated.
struct TranslationDnsResolver {
    allowed_proxy_hosts: Arc<RwLock<HashSet<String>>>,
    #[cfg(any(test, debug_assertions))]
    custom_lookup: Option<TestDnsLookupFn>,
}

impl Resolve for TranslationDnsResolver {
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
                        .map_err(|err| -> Box<dyn std::error::Error + Send + Sync> {
                            Box::new(err)
                        })?
                        .into_iter()
                        .map(|ip| SocketAddr::new(ip, 0))
                        .collect()
                } else {
                    tokio::net::lookup_host((host_raw.as_str(), 0))
                        .await
                        .map_err(|err| -> Box<dyn std::error::Error + Send + Sync> {
                            Box::new(err)
                        })?
                        .collect()
                }
                #[cfg(not(any(test, debug_assertions)))]
                {
                    tokio::net::lookup_host((host_raw.as_str(), 0))
                        .await
                        .map_err(|err| -> Box<dyn std::error::Error + Send + Sync> {
                            Box::new(err)
                        })?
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

            let is_proxy_host = allowed_proxy_hosts
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&host_norm);

            if is_proxy_host {
                if addrs.iter().any(|addr| is_forbidden_ip(&addr.ip())) {
                    let err: Box<dyn std::error::Error + Send + Sync> =
                        Box::new(SsrfDnsError("proxy host resolved to non-routable IP"));
                    return Err(err);
                }
            } else {
                match classify_host(&host_norm) {
                    HostClass::Public => {
                        if addrs.iter().any(|addr| !is_public_ip(&addr.ip())) {
                            let err: Box<dyn std::error::Error + Send + Sync> = Box::new(
                                SsrfDnsError("DNS resolved public endpoint to non-public IP"),
                            );
                            return Err(err);
                        }
                    }
                    HostClass::Loopback => {
                        if addrs.iter().any(|addr| !is_loopback_ip(&addr.ip())) {
                            let err: Box<dyn std::error::Error + Send + Sync> = Box::new(
                                SsrfDnsError("loopback hostname resolved to non-loopback IP"),
                            );
                            return Err(err);
                        }
                    }
                    HostClass::Lan => {
                        if addrs.iter().any(|addr| is_forbidden_ip(&addr.ip())) {
                            let err: Box<dyn std::error::Error + Send + Sync> = Box::new(
                                SsrfDnsError("LAN hostname resolved to non-routable IP"),
                            );
                            return Err(err);
                        }
                    }
                }
            }

            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

fn collect_proxy_hosts(config: &ProxyConfig, system: &SystemProxySnapshot) -> HashSet<String> {
    let mut hosts = HashSet::new();
    match config.mode {
        ProxyMode::Direct => {}
        ProxyMode::Custom => {
            if let Some(custom) = &config.custom {
                let host = normalize_host(&custom.host);
                if !host.is_empty() {
                    hosts.insert(host);
                }
            }
        }
        ProxyMode::System => {
            for ep in [&system.http, &system.https, &system.socks5]
                .into_iter()
                .flatten()
            {
                let host = normalize_host(&ep.host);
                if !host.is_empty() {
                    hosts.insert(host);
                }
            }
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

#[derive(Default)]
struct ProxySnapshotState {
    initialized: bool,
    generation: u64,
    config: ProxyConfig,
    system: SystemProxySnapshot,
    resolver: Option<Arc<dyn ProxyResolver>>,
    resolve_options: ResolveOptions,
    allowed_proxy_hosts: Arc<RwLock<HashSet<String>>>,
    client: Option<reqwest::Client>,
    #[cfg(any(test, debug_assertions))]
    accept_invalid_certs: bool,
    #[cfg(any(test, debug_assertions))]
    custom_dns_lookup: Option<TestDnsLookupFn>,
}

/// Result of calling [`OpenAiCompatibleProvider::apply_proxy_snapshot`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxySnapshotOutcome {
    Applied { generation: u64 },
    IgnoredStale { incoming: u64, current: u64 },
}

/// Built-in OpenAI-compatible provider supporting OpenAI, DeepSeek, compatible gateways, and
/// local loopback Ollama.
pub struct OpenAiCompatibleProvider {
    proxy_state: Arc<RwLock<ProxySnapshotState>>,
    endpoint_config: RwLock<Option<ResolvedOpenAiConfig>>,
    limits: OpenAiHttpLimits,
}

impl Default for OpenAiCompatibleProvider {
    fn default() -> Self {
        Self::new(OpenAiHttpLimits::default())
    }
}

impl OpenAiCompatibleProvider {
    pub fn new(limits: OpenAiHttpLimits) -> Self {
        Self {
            proxy_state: Arc::new(RwLock::new(ProxySnapshotState::default())),
            endpoint_config: RwLock::new(None),
            limits,
        }
    }

    /// Update the active validated endpoint configuration (from [`crate::TranslationConfigStore`]).
    pub fn set_config(&self, config: Option<ResolvedOpenAiConfig>) {
        let mut guard = self
            .endpoint_config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = config;
    }

    /// Returns whether at least one valid proxy snapshot has been loaded.
    pub fn is_proxy_ready(&self) -> bool {
        let guard = self
            .proxy_state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.initialized && guard.client.is_some()
    }

    /// Current applied proxy snapshot generation (if initialized).
    pub fn proxy_generation(&self) -> Option<u64> {
        let guard = self
            .proxy_state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.initialized.then_some(guard.generation)
    }

    /// Attach an optional [`ProxyResolver`] (e.g., conditional proxy rules).
    pub fn set_proxy_resolver(&self, resolver: Option<Arc<dyn ProxyResolver>>) {
        let mut guard = self
            .proxy_state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.resolver = resolver;
        if guard.initialized {
            let allowed_proxy_hosts =
                Arc::new(RwLock::new(collect_proxy_hosts(&guard.config, &guard.system)));
            if let Ok(client) = build_http_client(
                guard.config.clone(),
                guard.system.clone(),
                guard.resolver.clone(),
                guard.resolve_options,
                self.limits.connect_timeout,
                Arc::clone(&allowed_proxy_hosts),
                #[cfg(any(test, debug_assertions))]
                guard.accept_invalid_certs,
                #[cfg(any(test, debug_assertions))]
                guard.custom_dns_lookup.clone(),
            ) {
                guard.allowed_proxy_hosts = allowed_proxy_hosts;
                guard.client = Some(client);
            }
        }
    }

    /// Apply a new validated proxy snapshot from `maild` (or system snapshot).
    ///
    /// - Rejects stale updates (`generation <= current` once initialized).
    /// - Reuses the persistent [`reqwest::Client`] (preserving warm connection pools) when
    ///   effective proxy configuration and system proxy snapshot are unchanged.
    /// - If building the `reqwest::Client` fails, retains the previous valid snapshot and NEVER
    ///   silently falls back to `Direct`.
    pub fn apply_proxy_snapshot(
        &self,
        config: ProxyConfig,
        system: SystemProxySnapshot,
        generation: u64,
    ) -> Result<ProxySnapshotOutcome, TranslateError> {
        let mut guard = self
            .proxy_state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.initialized && generation <= guard.generation {
            return Ok(ProxySnapshotOutcome::IgnoredStale {
                incoming: generation,
                current: guard.generation,
            });
        }
        if guard.initialized
            && guard.client.is_some()
            && guard.config == config
            && guard.system == system
        {
            guard.generation = generation;
            return Ok(ProxySnapshotOutcome::Applied { generation });
        }
        let allowed_proxy_hosts = Arc::new(RwLock::new(collect_proxy_hosts(&config, &system)));
        let client = build_http_client(
            config.clone(),
            system.clone(),
            guard.resolver.clone(),
            guard.resolve_options,
            self.limits.connect_timeout,
            Arc::clone(&allowed_proxy_hosts),
            #[cfg(any(test, debug_assertions))]
            guard.accept_invalid_certs,
            #[cfg(any(test, debug_assertions))]
            guard.custom_dns_lookup.clone(),
        )
        .map_err(|_| TranslateError::Network("failed to build proxy HTTP client".into()))?;

        guard.config = config;
        guard.system = system;
        guard.generation = generation;
        guard.initialized = true;
        guard.allowed_proxy_hosts = allowed_proxy_hosts;
        guard.client = Some(client);
        Ok(ProxySnapshotOutcome::Applied { generation })
    }

    /// Record that fetching a proxy snapshot failed.
    ///
    /// Deliberately a no-op on the active snapshot: if no valid snapshot has been loaded yet,
    /// `is_proxy_ready()` remains `false` (blocking outbound traffic rather than silently falling
    /// back to `Direct`); if a previous valid snapshot exists, it is retained intact.
    pub fn record_proxy_fetch_failure(&self) {
        // Intentionally preserve existing state and never downgrade to Direct.
    }

    /// Test/debug-only helper for hermetic TLS / loopback proxy tests.
    #[cfg(any(test, debug_assertions))]
    pub fn set_test_options(&self, resolve_options: ResolveOptions, accept_invalid_certs: bool) {
        let mut guard = self
            .proxy_state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = guard.resolve_options != resolve_options
            || guard.accept_invalid_certs != accept_invalid_certs;
        guard.resolve_options = resolve_options;
        guard.accept_invalid_certs = accept_invalid_certs;
        if guard.initialized && (changed || guard.client.is_none()) {
            let allowed_proxy_hosts =
                Arc::new(RwLock::new(collect_proxy_hosts(&guard.config, &guard.system)));
            if let Ok(client) = build_http_client(
                guard.config.clone(),
                guard.system.clone(),
                guard.resolver.clone(),
                guard.resolve_options,
                self.limits.connect_timeout,
                Arc::clone(&allowed_proxy_hosts),
                guard.accept_invalid_certs,
                guard.custom_dns_lookup.clone(),
            ) {
                guard.allowed_proxy_hosts = allowed_proxy_hosts;
                guard.client = Some(client);
            }
        }
    }

    /// Test/debug-only hook injecting a deterministic DNS lookup function into the persistent
    /// connect-time SSRF `dns_resolver`.
    #[cfg(any(test, debug_assertions))]
    pub fn set_test_dns_lookup(&self, custom_lookup: Option<TestDnsLookupFn>) {
        let mut guard = self
            .proxy_state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.custom_dns_lookup = custom_lookup;
        if guard.initialized {
            let allowed_proxy_hosts =
                Arc::new(RwLock::new(collect_proxy_hosts(&guard.config, &guard.system)));
            if let Ok(client) = build_http_client(
                guard.config.clone(),
                guard.system.clone(),
                guard.resolver.clone(),
                guard.resolve_options,
                self.limits.connect_timeout,
                Arc::clone(&allowed_proxy_hosts),
                guard.accept_invalid_certs,
                guard.custom_dns_lookup.clone(),
            ) {
                guard.allowed_proxy_hosts = allowed_proxy_hosts;
                guard.client = Some(client);
            }
        }
    }

    /// Probe an unsaved draft configuration (resolved via [`crate::TranslationConfigStore::resolve_draft_openai`])
    /// using a fixed, email-free sample.
    pub async fn probe_config(
        &self,
        config: &ResolvedOpenAiConfig,
        target_lang: &str,
    ) -> ProbeResult {
        let started = Instant::now();
        let plaintext_lan_transport = config.identity.transport.is_plaintext_lan();
        let route = match describe_route_from_state(&self.proxy_state, &config.identity) {
            Ok(r) => r,
            Err(err) => {
                return ProbeResult {
                    ok: false,
                    stage: ProbeStage::Proxy,
                    reason: err.reason_code().to_string(),
                    latency_ms: started.elapsed().as_millis() as u64,
                    route: "uninitialized".to_string(),
                    plaintext_lan_transport,
                };
            }
        };

        let probe_deadline = Instant::now() + self.limits.probe_deadline;
        let request = TranslationBatchRequest {
            job_id: "probe".to_string(),
            batch_index: 0,
            source_lang: Some("en".to_string()),
            target_lang: target_lang.trim().to_string(),
            content_kind: ContentKind::Plain,
            items: vec![TextBlock {
                id: 0,
                text: "Hello".to_string(),
                anchors: Vec::new(),
            }],
            deadline: Some(probe_deadline),
        };
        let context = BatchExecutionContext {
            active_budget: Some(self.limits.probe_deadline),
            overall_deadline: Some(probe_deadline),
            cancel_flag: None,
            cancel_notify: None,
            job_retry_count: None,
            max_rate_limit_retries: Some(0),
        };

        match execute_batch_inner(&self.proxy_state, &self.limits, config, &request, &context).await
        {
            Ok(_) => ProbeResult {
                ok: true,
                stage: ProbeStage::Done,
                reason: "ok".to_string(),
                latency_ms: started.elapsed().as_millis() as u64,
                route,
                plaintext_lan_transport,
            },
            Err(err) => ProbeResult {
                ok: false,
                stage: classify_probe_stage(&err),
                reason: err.reason_code().to_string(),
                latency_ms: started.elapsed().as_millis() as u64,
                route,
                plaintext_lan_transport,
            },
        }
    }
}

fn describe_route_from_state(
    proxy_state: &RwLock<ProxySnapshotState>,
    identity: &NormalizedServiceIdentity,
) -> Result<String, TranslateError> {
    let guard = proxy_state
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !guard.initialized || guard.client.is_none() {
        return Err(TranslateError::ProxyNotReady);
    }
    let target = target_from_identity(identity);
    let ctx = ProxyContextDefaults::translation().build_context(target);
    let resolved = resolve_url_route(
        &guard.config,
        &guard.system,
        guard.resolver.as_deref(),
        &ctx,
        guard.resolve_options,
    );
    Ok(format_sanitized_route(&resolved, identity.transport))
}

fn effective_builtin_batch_limits(
    limits: &OpenAiHttpLimits,
    config: Option<&ResolvedOpenAiConfig>,
) -> BatchLimits {
    let mut bl = limits.batch_limits;
    bl.max_concurrency = match config {
        Some(cfg) if cfg.identity.transport.is_public() => {
            bl.max_concurrency.clamp(1, BUILTIN_PUBLIC_MAX_CONCURRENCY)
        }
        Some(_) => BUILTIN_LOCAL_MAX_CONCURRENCY,
        None => bl.max_concurrency.clamp(1, BUILTIN_PUBLIC_MAX_CONCURRENCY),
    };
    bl
}

fn metadata_for_config(
    limits: &OpenAiHttpLimits,
    config: Option<&ResolvedOpenAiConfig>,
) -> ProviderMetadata {
    let (variant_revision, generation) = match config {
        Some(cfg) => (cfg.variant_revision(), cfg.revision),
        None => ("unconfigured".to_string(), 0),
    };
    ProviderMetadata {
        id: BUILTIN_OPENAI_PROVIDER_ID.to_string(),
        kind: ProviderKind::Builtin,
        display_name: "OpenAI Compatible".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        variant_revision,
        generation,
        capabilities: ProviderCapabilities {
            supported_languages: Vec::new(),
            limits: effective_builtin_batch_limits(limits, config),
            supports_cancel: true,
        },
    }
}

/// Immutable per-job snapshot of [`OpenAiCompatibleProvider`] with a frozen [`ResolvedOpenAiConfig`],
/// guaranteeing hot-swaps during a multi-batch job can never execute batches against mixed configs.
struct FrozenOpenAiProvider {
    proxy_state: Arc<RwLock<ProxySnapshotState>>,
    config: ResolvedOpenAiConfig,
    limits: OpenAiHttpLimits,
}

#[async_trait]
impl TranslationProvider for FrozenOpenAiProvider {
    fn metadata(&self) -> ProviderMetadata {
        metadata_for_config(&self.limits, Some(&self.config))
    }

    async fn translate_batch(
        &self,
        request: TranslationBatchRequest,
    ) -> Result<TranslationBatchResponse, TranslateError> {
        execute_batch_inner(
            &self.proxy_state,
            &self.limits,
            &self.config,
            &request,
            &BatchExecutionContext::default(),
        )
        .await
    }

    async fn translate_batch_with_context(
        &self,
        request: TranslationBatchRequest,
        context: BatchExecutionContext,
    ) -> Result<TranslationBatchResponse, TranslateError> {
        execute_batch_inner(&self.proxy_state, &self.limits, &self.config, &request, &context).await
    }

    fn desired_concurrency(&self) -> usize {
        let cap = effective_builtin_batch_limits(&self.limits, Some(&self.config)).max_concurrency;
        shared_endpoint_scheduler(&self.config.identity)
            .current_window()
            .clamp(1, cap)
    }

    fn cooldown_until(&self) -> Option<Instant> {
        shared_endpoint_scheduler(&self.config.identity).cooldown_until()
    }

    fn handles_batch_budget_internally(&self) -> bool {
        true
    }

    async fn probe(&self, target_lang: &str) -> ProbeResult {
        let started = Instant::now();
        let plaintext_lan_transport = self.config.identity.transport.is_plaintext_lan();
        let route = match describe_route_from_state(&self.proxy_state, &self.config.identity) {
            Ok(r) => r,
            Err(err) => {
                return ProbeResult {
                    ok: false,
                    stage: ProbeStage::Proxy,
                    reason: err.reason_code().to_string(),
                    latency_ms: started.elapsed().as_millis() as u64,
                    route: "uninitialized".to_string(),
                    plaintext_lan_transport,
                };
            }
        };
        let probe_deadline = Instant::now() + self.limits.probe_deadline;
        let request = TranslationBatchRequest {
            job_id: "probe".to_string(),
            batch_index: 0,
            source_lang: Some("en".to_string()),
            target_lang: target_lang.trim().to_string(),
            content_kind: ContentKind::Plain,
            items: vec![TextBlock {
                id: 0,
                text: "Hello".to_string(),
                anchors: Vec::new(),
            }],
            deadline: Some(probe_deadline),
        };
        let context = BatchExecutionContext {
            active_budget: Some(self.limits.probe_deadline),
            overall_deadline: Some(probe_deadline),
            cancel_flag: None,
            cancel_notify: None,
            job_retry_count: None,
            max_rate_limit_retries: Some(0),
        };
        match execute_batch_inner(
            &self.proxy_state,
            &self.limits,
            &self.config,
            &request,
            &context,
        )
        .await
        {
            Ok(_) => ProbeResult {
                ok: true,
                stage: ProbeStage::Done,
                reason: "ok".to_string(),
                latency_ms: started.elapsed().as_millis() as u64,
                route,
                plaintext_lan_transport,
            },
            Err(err) => ProbeResult {
                ok: false,
                stage: classify_probe_stage(&err),
                reason: err.reason_code().to_string(),
                latency_ms: started.elapsed().as_millis() as u64,
                route,
                plaintext_lan_transport,
            },
        }
    }
}

async fn execute_batch_inner(
    proxy_state: &RwLock<ProxySnapshotState>,
    limits: &OpenAiHttpLimits,
    config: &ResolvedOpenAiConfig,
    request: &TranslationBatchRequest,
    context: &BatchExecutionContext,
) -> Result<TranslationBatchResponse, TranslateError> {
    if request.items.is_empty() {
        return Ok(TranslationBatchResponse {
            items: Vec::new(),
            detected_source_lang: request.source_lang.clone(),
        });
    }

    // Validate endpoint transport & API key policy.
    if config.identity.transport == EndpointTransport::LanHttp && !config.allow_plaintext_lan {
        return Err(TranslateError::EndpointRejected(
            "plaintext http:// on LAN requires explicit allow_plaintext_lan opt-in".into(),
        ));
    }
    let has_key = config
        .api_key
        .as_deref()
        .is_some_and(|k| !k.trim().is_empty());
    if !has_key && !config.identity.transport.allows_keyless() {
        return Err(TranslateError::InvalidConfig(
            "API key required for non-loopback endpoint".into(),
        ));
    }

    // Fast-fail if proxy snapshot has not been initialized yet (before touching scheduler).
    {
        let guard = proxy_state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.initialized || guard.client.is_none() {
            return Err(TranslateError::ProxyNotReady);
        }
    }

    let now = Instant::now();
    // Separate per-batch active budget (45s default, excluding known 429 cooldown waits)
    // from the overall wall-clock backstop deadline.
    let overall_deadline = match (context.overall_deadline, request.deadline) {
        (Some(overall), _) => overall,
        (None, Some(req_dl)) => req_dl,
        (None, None) => now + DEFAULT_FALLBACK_OVERALL_BACKSTOP,
    };
    let mut active_remaining = match (context.active_budget, request.deadline) {
        (Some(active), _) => active.min(overall_deadline.saturating_duration_since(now)),
        (None, Some(req_dl)) => req_dl.saturating_duration_since(now),
        (None, None) => limits.total_deadline,
    };
    if active_remaining.is_zero() || now >= overall_deadline {
        return Err(TranslateError::Timeout);
    }

    let url = config.identity.chat_completions_url()?;
    let api_key_str = config.api_key.as_deref().map(String::as_str);
    let scheduler = shared_endpoint_scheduler(&config.identity);

    let max_batch_retries = context
        .max_rate_limit_retries
        .unwrap_or(MAX_BATCH_RATE_LIMIT_RETRIES);
    let mut batch_rate_limit_retries: usize = 0;
    let mut used_fallback = false;
    let mut request_body = build_chat_completion_payload(config, request, true)?;

    // ALL outbound HTTP attempts (initial batch, 429 retries, and 400 response_format fallback)
    // flow through this single shared endpoint scheduler entry point!
    loop {
        if is_cancelled(context.cancel_flag.as_deref()) {
            return Err(TranslateError::Cancelled);
        }
        if active_remaining.is_zero() || Instant::now() >= overall_deadline {
            return Err(TranslateError::Timeout);
        }

        let permit = scheduler
            .acquire(
                overall_deadline,
                context.cancel_flag.as_deref(),
                context.cancel_notify.as_deref(),
            )
            .await?;

        let attempt_started = Instant::now();
        let Some(attempt_deadline) = attempt_started
            .checked_add(active_remaining)
            .map(|d| d.min(overall_deadline))
        else {
            return Err(TranslateError::Timeout);
        };
        if attempt_deadline <= attempt_started {
            return Err(TranslateError::Timeout);
        }

        let attempt_fut = async {
            let client = build_attempt_client(proxy_state, config, attempt_deadline).await?;
            send_single_attempt(
                &client,
                &url,
                api_key_str,
                request_body.clone(),
                attempt_deadline,
                limits.max_response_bytes,
            )
            .await
        };

        let attempt_result = if let Some(ref notify) = context.cancel_notify {
            tokio::pin!(attempt_fut);
            let notified = notify.notified();
            tokio::pin!(notified);
            if is_cancelled(context.cancel_flag.as_deref()) {
                return Err(TranslateError::Cancelled);
            }
            tokio::select! {
                biased;
                () = &mut notified => {
                    return Err(TranslateError::Cancelled);
                }
                res = &mut attempt_fut => res,
            }
        } else {
            attempt_fut.await
        };

        // Deduct only active attempt duration from the batch's 45s active budget (NOT cooldown wait).
        active_remaining = active_remaining.saturating_sub(attempt_started.elapsed());

        match attempt_result {
            Ok(raw_response) => {
                permit.record_success();
                return parse_and_validate_completion(
                    &raw_response,
                    &request.items,
                    limits.max_expansion_ratio,
                    used_fallback,
                );
            }
            Err(AttemptFailure::ResponseFormatUnsupported400) => {
                // Server responded cleanly (not rate-limited); release slot cleanly and retry ONCE
                // without `response_format` through the same scheduler entry point.
                permit.release_neutral(true);
                if used_fallback {
                    return Err(sanitize_http_status(400));
                }
                used_fallback = true;
                request_body = build_chat_completion_payload(config, request, false)?;
                continue;
            }
            Err(AttemptFailure::RateLimited {
                retry_after,
                quota_exhausted,
            }) => {
                if quota_exhausted {
                    // Explicit quota exhaustion: fail immediately without retrying!
                    permit.release_neutral(false);
                    return Err(TranslateError::RateLimited);
                }

                // Transient 429: immediately release in-flight slot, halve window, merge
                // `blocked_until = max(...)`, and require a single probe after cooldown!
                let blocked_until = permit.record_rate_limit(retry_after);

                if blocked_until >= overall_deadline {
                    return Err(TranslateError::RateLimited);
                }
                if batch_rate_limit_retries >= max_batch_retries {
                    return Err(TranslateError::RateLimited);
                }
                if let Some(ref job_retries) = context.job_retry_count {
                    let total_job_retries = job_retries.fetch_add(1, Ordering::SeqCst) + 1;
                    if total_job_retries > MAX_JOB_RATE_LIMIT_RETRIES {
                        return Err(TranslateError::RateLimited);
                    }
                }
                batch_rate_limit_retries += 1;
                // Re-enter loop -> `scheduler.acquire(...)` parks without holding a slot until
                // `blocked_until` expires (and is immediately cancelable).
                continue;
            }
            Err(AttemptFailure::Error(err)) => {
                permit.release_neutral(false);
                return Err(err);
            }
        }
    }
}

async fn build_attempt_client(
    proxy_state: &RwLock<ProxySnapshotState>,
    config: &ResolvedOpenAiConfig,
    attempt_deadline: Instant,
) -> Result<reqwest::Client, AttemptFailure> {
    let (base_client, proxy_cfg, sys_snap, resolver, resolve_options, allowed_proxy_hosts) = {
        let guard = proxy_state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.initialized {
            return Err(AttemptFailure::Error(TranslateError::ProxyNotReady));
        }
        let Some(client) = guard.client.clone() else {
            return Err(AttemptFailure::Error(TranslateError::ProxyNotReady));
        };
        (
            client,
            guard.config.clone(),
            guard.system.clone(),
            guard.resolver.clone(),
            guard.resolve_options,
            Arc::clone(&guard.allowed_proxy_hosts),
        )
    };

    let target = target_from_identity(&config.identity);
    let ctx = ProxyContextDefaults::translation().build_context(target);
    let route = resolve_url_route(
        &proxy_cfg,
        &sys_snap,
        resolver.as_deref(),
        &ctx,
        resolve_options,
    );

    if let ResolvedRoute::Proxy(ref ep) = route {
        let proxy_host = normalize_host(&ep.host);
        if !proxy_host.is_empty()
            && (ep.protocol != ProxyProtocol::Socks5 || proxy_host != config.identity.host)
        {
            let mut hosts = allowed_proxy_hosts
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            hosts.insert(proxy_host);
        }
        // For local-DNS `socks5` proxies (where reqwest resolves target outside the HTTP
        // connector's `dns_resolver`), verify target DNS before sending while still reusing
        // the persistent `reqwest::Client`.
        if ep.protocol == ProxyProtocol::Socks5
            && config.identity.transport.is_public()
            && !config.identity.is_ip_literal()
        {
            let remaining_before_dns = attempt_deadline
                .checked_duration_since(Instant::now())
                .ok_or(AttemptFailure::Error(TranslateError::Timeout))?;
            tokio::time::timeout(
                remaining_before_dns,
                resolve_and_verify_public_dns(&config.identity.host, config.identity.port),
            )
            .await
            .map_err(|_| AttemptFailure::Error(TranslateError::Timeout))?
            .map_err(AttemptFailure::Error)?;
        }
    }

    // For `Direct` routes, connect-time DNS resolution & SSRF validation runs atomically inside
    // `TranslationDnsResolver` attached to the persistent `reqwest::Client` — zero per-batch
    // client rebuilds and full HTTP/1.1 & HTTP/2 connection pooling!
    Ok(base_client)
}

async fn send_single_attempt(
    client: &reqwest::Client,
    url: &url::Url,
    api_key: Option<&str>,
    body: Vec<u8>,
    deadline: Instant,
    max_response_bytes: usize,
) -> Result<Vec<u8>, AttemptFailure> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or(AttemptFailure::Error(TranslateError::Timeout))?;

    let mut req = client
        .post(url.clone())
        .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
        .body(body);

    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        let auth_val = HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| {
            AttemptFailure::Error(TranslateError::InvalidConfig(
                "API key contains invalid HTTP header bytes".into(),
            ))
        })?;
        req = req.header(AUTHORIZATION, auth_val);
    }

    let mut response = tokio::time::timeout(remaining, req.send())
        .await
        .map_err(|_| AttemptFailure::Error(TranslateError::Timeout))?
        .map_err(|err| {
            if is_ssrf_dns_error(&err) {
                AttemptFailure::Error(TranslateError::DnsBlocked)
            } else {
                AttemptFailure::Error(sanitize_reqwest_error(&err))
            }
        })?;

    let status = response.status();
    if status.is_redirection() {
        return Err(AttemptFailure::Error(TranslateError::RedirectBlocked));
    }

    // Preserve Retry-After header at the HTTP response boundary BEFORE error mapping!
    let retry_after = if status == StatusCode::TOO_MANY_REQUESTS {
        response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_retry_after)
    } else {
        None
    };

    // Check declared Content-Length before reading body.
    if let Some(declared_len) = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<usize>().ok())
    {
        if declared_len > max_response_bytes {
            if status == StatusCode::TOO_MANY_REQUESTS {
                return Err(AttemptFailure::RateLimited {
                    retry_after,
                    quota_exhausted: false,
                });
            }
            return Err(AttemptFailure::Error(TranslateError::ResponseTooLarge));
        }
    }

    // Read response body incrementally within the same active deadline and byte cap.
    let mut bytes = Vec::new();
    let max_read = if status == StatusCode::TOO_MANY_REQUESTS {
        // For 429, we only need a small prefix to inspect quota-exhausted markers.
        max_response_bytes.min(8192)
    } else {
        max_response_bytes
    };
    loop {
        let chunk_budget = deadline
            .checked_duration_since(Instant::now())
            .ok_or(AttemptFailure::Error(TranslateError::Timeout))?;
        let next = tokio::time::timeout(chunk_budget, response.chunk())
            .await
            .map_err(|_| AttemptFailure::Error(TranslateError::Timeout))?
            .map_err(|err| AttemptFailure::Error(sanitize_reqwest_error(&err)))?;
        let Some(chunk) = next else {
            break;
        };
        if status == StatusCode::TOO_MANY_REQUESTS {
            let take = max_read.saturating_sub(bytes.len()).min(chunk.len());
            bytes.extend_from_slice(&chunk[..take]);
            if bytes.len() >= max_read {
                break;
            }
        } else {
            if bytes.len().saturating_add(chunk.len()) > max_response_bytes {
                return Err(AttemptFailure::Error(TranslateError::ResponseTooLarge));
            }
            bytes.extend_from_slice(&chunk);
        }
    }

    if status == StatusCode::TOO_MANY_REQUESTS {
        let quota_exhausted = indicates_quota_exhausted(&bytes);
        return Err(AttemptFailure::RateLimited {
            retry_after,
            quota_exhausted,
        });
    }
    if status == StatusCode::BAD_REQUEST && indicates_response_format_unsupported(&bytes) {
        return Err(AttemptFailure::ResponseFormatUnsupported400);
    }
    if !status.is_success() {
        // Raw response body is NEVER returned in the error.
        return Err(AttemptFailure::Error(sanitize_http_status(status.as_u16())));
    }

    Ok(bytes)
}

enum AttemptFailure {
    ResponseFormatUnsupported400,
    RateLimited {
        retry_after: Option<Duration>,
        quota_exhausted: bool,
    },
    Error(TranslateError),
}

#[async_trait]
impl TranslationProvider for OpenAiCompatibleProvider {
    fn metadata(&self) -> ProviderMetadata {
        let guard = self
            .endpoint_config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        metadata_for_config(&self.limits, guard.as_ref())
    }

    async fn translate_batch(
        &self,
        request: TranslationBatchRequest,
    ) -> Result<TranslationBatchResponse, TranslateError> {
        self.translate_batch_with_context(request, BatchExecutionContext::default())
            .await
    }

    async fn translate_batch_with_context(
        &self,
        request: TranslationBatchRequest,
        context: BatchExecutionContext,
    ) -> Result<TranslationBatchResponse, TranslateError> {
        let config = {
            let guard = self
                .endpoint_config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.clone().ok_or_else(|| {
                TranslateError::ProviderUnavailable("built-in provider is not configured".into())
            })?
        };
        execute_batch_inner(&self.proxy_state, &self.limits, &config, &request, &context).await
    }

    fn freeze_for_job(
        &self,
        expected_generation: u64,
        expected_variant_revision: &str,
    ) -> Result<Option<Arc<dyn TranslationProvider>>, TranslateError> {
        let config = {
            let guard = self
                .endpoint_config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.clone().ok_or_else(|| {
                TranslateError::ProviderUnavailable("built-in provider is not configured".into())
            })?
        };
        if config.revision != expected_generation
            || config.variant_revision() != expected_variant_revision
        {
            return Err(TranslateError::ProviderUnavailable(
                "provider configuration changed before job start".into(),
            ));
        }
        Ok(Some(Arc::new(FrozenOpenAiProvider {
            proxy_state: Arc::clone(&self.proxy_state),
            config,
            limits: self.limits,
        })))
    }

    fn desired_concurrency(&self) -> usize {
        let guard = self
            .endpoint_config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(cfg) = guard.as_ref() else {
            return 1;
        };
        let cap = effective_builtin_batch_limits(&self.limits, Some(cfg)).max_concurrency;
        shared_endpoint_scheduler(&cfg.identity)
            .current_window()
            .clamp(1, cap)
    }

    fn cooldown_until(&self) -> Option<Instant> {
        let guard = self
            .endpoint_config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cfg = guard.as_ref()?;
        shared_endpoint_scheduler(&cfg.identity).cooldown_until()
    }

    fn handles_batch_budget_internally(&self) -> bool {
        true
    }

    async fn probe(&self, target_lang: &str) -> ProbeResult {
        let config = {
            let guard = self
                .endpoint_config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.clone()
        };
        let Some(cfg) = config else {
            return ProbeResult {
                ok: false,
                stage: ProbeStage::Config,
                reason: "translation_provider_unconfigured".to_string(),
                latency_ms: 0,
                route: "unconfigured".to_string(),
                plaintext_lan_transport: false,
            };
        };
        self.probe_config(&cfg, target_lang).await
    }
}

#[allow(clippy::too_many_arguments)]
fn build_http_client(
    config: ProxyConfig,
    system: SystemProxySnapshot,
    resolver: Option<Arc<dyn ProxyResolver>>,
    resolve_options: ResolveOptions,
    connect_timeout: Duration,
    allowed_proxy_hosts: Arc<RwLock<HashSet<String>>>,
    #[cfg(any(test, debug_assertions))] accept_invalid_certs: bool,
    #[cfg(any(test, debug_assertions))] custom_dns_lookup: Option<TestDnsLookupFn>,
) -> Result<reqwest::Client, reqwest::Error> {
    let safe_dns = TranslationDnsResolver {
        allowed_proxy_hosts,
        #[cfg(any(test, debug_assertions))]
        custom_lookup: custom_dns_lookup,
    };
    let builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout)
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
        ProxyContextDefaults::translation(),
        resolve_options,
    )
    .build()
}

fn target_from_identity(identity: &NormalizedServiceIdentity) -> ProxyTarget {
    let scheme = if identity.scheme == "https" {
        TargetScheme::Https
    } else {
        TargetScheme::Http
    };
    ProxyTarget::new(&identity.host, identity.port, scheme)
}

fn format_sanitized_route(route: &ResolvedRoute, transport: EndpointTransport) -> String {
    match route {
        ResolvedRoute::Direct => match transport {
            EndpointTransport::LoopbackHttp | EndpointTransport::LoopbackHttps => {
                "direct (loopback)".to_string()
            }
            EndpointTransport::LanHttp => "direct (lan-plaintext-http)".to_string(),
            EndpointTransport::LanHttps => "direct (lan-https)".to_string(),
            EndpointTransport::PublicHttps => "direct".to_string(),
        },
        ResolvedRoute::Proxy(ep) => {
            let dns_note = match ep.protocol {
                ProxyProtocol::Socks5 => "local-dns",
                ProxyProtocol::Http | ProxyProtocol::Https | ProxyProtocol::Socks5h => "remote-dns",
            };
            format!("proxy {} ({dns_note})", ep.redacted_url())
        }
    }
}

async fn resolve_and_verify_public_dns(
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, TranslateError> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| TranslateError::Network("DNS resolution failed".into()))?
        .collect();
    if addrs.is_empty() {
        return Err(TranslateError::Network("DNS returned no addresses".into()));
    }
    if addrs.iter().any(|addr| !is_public_ip(&addr.ip())) {
        return Err(TranslateError::DnsBlocked);
    }
    Ok(addrs)
}

fn build_chat_completion_payload(
    config: &ResolvedOpenAiConfig,
    request: &TranslationBatchRequest,
    include_response_format: bool,
) -> Result<Vec<u8>, TranslateError> {
    #[derive(Serialize)]
    struct InputItem<'a> {
        id: u32,
        text: &'a str,
    }
    #[derive(Serialize)]
    struct InputEnvelope<'a> {
        items: Vec<InputItem<'a>>,
    }

    let source_clause = match request
        .source_lang
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
    {
        Some(src) => format!("from {src} "),
        None => String::new(),
    };
    let system_prompt = format!(
        "You are a precise email translator. Translate each item's `text` {source_clause}into {}. \
         Preserve every placeholder tag like [[1]]...[[/1]] verbatim without adding, removing, or renumbering tags. \
         Return ONLY a valid JSON object matching {{\"items\":[{{\"id\":0,\"text\":\"...\"}}]}} with the exact same item count and IDs. \
         Never add explanations or commentary.",
        request.target_lang
    );

    let user_payload = serde_json::to_string(&InputEnvelope {
        items: request
            .items
            .iter()
            .map(|b| InputItem {
                id: b.id,
                text: &b.text,
            })
            .collect(),
    })
    .map_err(|_| TranslateError::Io("failed to serialize translation batch".into()))?;

    let mut body = json!({
        "model": config.model,
        "temperature": 0.1,
        "messages": [
            { "role": "system", "content": system_prompt },
            { "role": "user", "content": user_payload }
        ]
    });
    if include_response_format {
        body["response_format"] = json!({ "type": "json_object" });
    }

    serde_json::to_vec(&body)
        .map_err(|_| TranslateError::Io("failed to serialize OpenAI request".into()))
}

/// Narrow check: returns true ONLY when a 400 response clearly states that `response_format` /
/// `json_object` is unsupported by the upstream server.
fn indicates_response_format_unsupported(body: &[u8]) -> bool {
    let preview_len = body.len().min(4096);
    let lower = String::from_utf8_lossy(&body[..preview_len]).to_ascii_lowercase();
    let mentions_param = lower.contains("response_format") || lower.contains("json_object");
    let mentions_rejection = lower.contains("unsupported")
        || lower.contains("not support")
        || lower.contains("not allowed")
        || lower.contains("unknown parameter")
        || lower.contains("unrecognized")
        || lower.contains("invalid parameter")
        || lower.contains("invalid_request_error");
    mentions_param && mentions_rejection
}

/// Narrow check: returns true when an HTTP 429 body explicitly reports hard quota / billing
/// exhaustion so we fail immediately without wasting retries or cooldown waits.
fn indicates_quota_exhausted(body: &[u8]) -> bool {
    let preview_len = body.len().min(4096);
    let lower = String::from_utf8_lossy(&body[..preview_len]).to_ascii_lowercase();
    lower.contains("insufficient_quota")
        || lower.contains("quota_exceeded")
        || lower.contains("exceeded your current quota")
        || lower.contains("billing_hard_limit_reached")
        || lower.contains("credit balance is too low")
        || lower.contains("account_deactivated")
        || lower.contains("daily limit exceeded")
        || lower.contains("free_tier_exhausted")
}

/// Parse an HTTP `Retry-After` header value supporting both delta-seconds (`"60"`) and RFC 9110
/// HTTP-dates (IMF-fixdate, RFC 850, and ANSI C `asctime()`).
pub fn parse_retry_after(raw: &str) -> Option<Duration> {
    parse_retry_after_at(raw, SystemTime::now())
}

/// Deterministic `Retry-After` parser relative to `now` (used for unit tests and HTTP boundary).
pub fn parse_retry_after_at(raw: &str, now: SystemTime) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // 1. Delta-seconds (RFC 9110 §10.2.3): non-negative integer seconds.
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let secs = trimmed.parse::<u64>().ok()?;
        return Some(Duration::from_secs(secs.min(MAX_RETRY_AFTER_CAP_SECS)));
    }

    // 2. HTTP-date (IMF-fixdate / RFC 850 / asctime).
    let target_unix_secs = parse_http_date_unix_secs(trimmed)?;
    let now_unix_secs = now.duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    if target_unix_secs <= now_unix_secs {
        Some(Duration::ZERO)
    } else {
        let delta = (target_unix_secs - now_unix_secs) as u64;
        Some(Duration::from_secs(delta.min(MAX_RETRY_AFTER_CAP_SECS)))
    }
}

fn parse_http_date_unix_secs(s: &str) -> Option<i64> {
    // Try IMF-fixdate: "Sun, 06 Nov 1994 08:49:37 GMT"
    // or RFC 850:      "Sunday, 06-Nov-94 08:49:37 GMT"
    if let Some((_, rest)) = s.split_once(',') {
        let tokens: Vec<&str> = rest.split_whitespace().collect();
        if tokens.len() == 5 && tokens[4].eq_ignore_ascii_case("gmt") {
            let day: u32 = tokens[0].parse().ok()?;
            let month = parse_month_abbr(tokens[1])?;
            let year: i64 = tokens[2].parse().ok()?;
            let (hour, min, sec) = parse_hms(tokens[3])?;
            return civil_to_unix_secs(year, month, day, hour, min, sec);
        }
        if tokens.len() == 3 && tokens[2].eq_ignore_ascii_case("gmt") {
            // RFC 850: "06-Nov-94 08:49:37 GMT"
            let date_parts: Vec<&str> = tokens[0].split('-').collect();
            if date_parts.len() == 3 {
                let day: u32 = date_parts[0].parse().ok()?;
                let month = parse_month_abbr(date_parts[1])?;
                let yy: i64 = date_parts[2].parse().ok()?;
                let year = if yy < 70 { 2000 + yy } else if yy < 100 { 1900 + yy } else { yy };
                let (hour, min, sec) = parse_hms(tokens[1])?;
                return civil_to_unix_secs(year, month, day, hour, min, sec);
            }
        }
        return None;
    }

    // Try ANSI C asctime(): "Sun Nov  6 08:49:37 1994"
    let tokens: Vec<&str> = s.split_whitespace().collect();
    if tokens.len() == 5 {
        let month = parse_month_abbr(tokens[1])?;
        let day: u32 = tokens[2].parse().ok()?;
        let (hour, min, sec) = parse_hms(tokens[3])?;
        let year: i64 = tokens[4].parse().ok()?;
        return civil_to_unix_secs(year, month, day, hour, min, sec);
    }

    None
}

fn parse_month_abbr(s: &str) -> Option<u32> {
    if s.eq_ignore_ascii_case("jan") {
        Some(1)
    } else if s.eq_ignore_ascii_case("feb") {
        Some(2)
    } else if s.eq_ignore_ascii_case("mar") {
        Some(3)
    } else if s.eq_ignore_ascii_case("apr") {
        Some(4)
    } else if s.eq_ignore_ascii_case("may") {
        Some(5)
    } else if s.eq_ignore_ascii_case("jun") {
        Some(6)
    } else if s.eq_ignore_ascii_case("jul") {
        Some(7)
    } else if s.eq_ignore_ascii_case("aug") {
        Some(8)
    } else if s.eq_ignore_ascii_case("sep") {
        Some(9)
    } else if s.eq_ignore_ascii_case("oct") {
        Some(10)
    } else if s.eq_ignore_ascii_case("nov") {
        Some(11)
    } else if s.eq_ignore_ascii_case("dec") {
        Some(12)
    } else {
        None
    }
}

fn parse_hms(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.split(':');
    let hour: u32 = parts.next()?.parse().ok()?;
    let min: u32 = parts.next()?.parse().ok()?;
    let sec: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || hour >= 24 || min >= 60 || sec > 60 {
        return None;
    }
    Some((hour, min, sec.min(59)))
}

fn civil_to_unix_secs(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    min: u32,
    sec: u32,
) -> Option<i64> {
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap {
                29
            } else {
                28
            }
        }
        _ => return None,
    };
    if day < 1 || day > max_day {
        return None;
    }

    // Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe as i64 - 719_468;

    Some(days * 86_400 + i64::from(hour) * 3_600 + i64::from(min) * 60 + i64::from(sec))
}

#[derive(Deserialize)]
struct OpenAiChatResponse {
    choices: Vec<OpenAiChoice>,
}

#[derive(Deserialize)]
struct OpenAiChoice {
    message: OpenAiMessage,
}

#[derive(Deserialize)]
struct OpenAiMessage {
    content: Option<String>,
}

#[derive(Deserialize)]
struct ModelItemsEnvelope {
    items: Vec<TranslatedBlock>,
}

fn parse_and_validate_completion(
    raw_bytes: &[u8],
    expected: &[TextBlock],
    max_expansion_ratio: usize,
    used_fallback: bool,
) -> Result<TranslationBatchResponse, TranslateError> {
    let chat: OpenAiChatResponse = serde_json::from_slice(raw_bytes)
        .map_err(|_| TranslateError::InvalidResponse("malformed upstream JSON envelope".into()))?;
    let content = chat
        .choices
        .into_iter()
        .next()
        .and_then(|c| c.message.content)
        .ok_or_else(|| TranslateError::InvalidResponse("missing choice message content".into()))?;

    let trimmed = content.trim();
    let json_str = if used_fallback {
        strip_markdown_json_fence(trimmed)
    } else {
        trimmed
    };

    let envelope: ModelItemsEnvelope = serde_json::from_str(json_str).map_err(|_| {
        TranslateError::InvalidResponse("model output did not match {\"items\":[...]}".into())
    })?;

    let ordered = validate_batch_response(expected, &envelope.items, max_expansion_ratio)?;
    Ok(TranslationBatchResponse {
        items: ordered,
        detected_source_lang: None,
    })
}

fn strip_markdown_json_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest
            .split_once('\n')
            .map(|(_, body)| body)
            .unwrap_or(rest);
        if let Some(inner) = after_lang.strip_suffix("```") {
            return inner.trim();
        }
    }
    trimmed
}

fn classify_probe_stage(err: &TranslateError) -> ProbeStage {
    match err {
        TranslateError::InvalidConfig(_)
        | TranslateError::CredentialRebindRequired
        | TranslateError::ConfigUnavailable(_)
        | TranslateError::EndpointRejected(_) => ProbeStage::Config,
        TranslateError::ProxyNotReady => ProbeStage::Proxy,
        TranslateError::AuthFailed => ProbeStage::Auth,
        TranslateError::RedirectBlocked
        | TranslateError::DnsBlocked
        | TranslateError::Network(_)
        | TranslateError::Timeout => ProbeStage::Network,
        TranslateError::RateLimited | TranslateError::UpstreamStatus { .. } => ProbeStage::Upstream,
        TranslateError::ResponseTooLarge | TranslateError::InvalidResponse(_) => ProbeStage::Response,
        _ => ProbeStage::Upstream,
    }
}
