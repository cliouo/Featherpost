//! RFC 8058 One-Click Unsubscribe 硬化执行器与视图规范化（v0.6 P3-PR3）。
//!
//! 安全不变量：
//! - **零 `reqwest` 生产新增**：复用 [`crate::oauth::establish_https_http1_connection`] 与
//!   [`crate::oauth::build_strict_tls_connector`]（`hyper 1.11` HTTP/1.1 + `ProxyConnector` +
//!   严格系统根 `tokio-native-tls`），绝不继承邮件自签证书开关；
//! - **单次 DNS 解析 Connect-Time SSRF 防护**：每跳连接均先执行
//!   [`maild_proxy::ssrf::validate_public_host_syntax`]，并通过
//!   `ConnectOptions::default().with_addr_policy(maild_proxy::ssrf::is_public_ip)` 与
//!   `ProxyContextDefaults::unsubscribe()` 交由 `ProxyConnector` 在单次 DNS 解析后校验全部 IP；
//! - **严格 RFC 8058 POST**：仅发 `POST` + 固定请求体 `List-Unsubscribe=One-Click`（26 字节）+
//!   最小安全头（`Host`、`Content-Type`、`Content-Length`、`Connection: close`、`User-Agent`），
//!   绝不发送 `Cookie`、`Authorization`、`Referer` 或用户邮箱地址；
//! - **严格重定向策略**：最多 2 跳，仅跟随 `307`/`308` 且要求 `https://`、无 userinfo、
//!   合法公网主机、[`maild_proxy::ssrf::is_same_site_redirect`] 同站校验通过；
//!   遇 `301`/`302`/`303`、跨站、超 2 跳或 `http://` 降级立即终止并返回
//!   `redirect_requires_browser`；绝不将远端响应体或 `Location` 原文透出给 UI；
//! - **有界预算与防重入**：15 秒总超时、64 响应头上限、4 KiB 响应体排空丢弃、全局并发上限 4、
//!   按 `(account, folder, uid)` 合并并发在途请求防止双击重复 POST。

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use cordis::Service;
use http::header::{
    CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, LOCATION, TRANSFER_ENCODING, USER_AGENT,
};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt as _, Full};
use maild_proxy::{
    ConnectOptions, ProxyConnector, ProxyContextDefaults, ProxyErrorKind, ProxyTarget, TargetScheme,
};
use serde::Serialize;
use tokio::sync::{watch, Semaphore};

use crate::mime::{MAX_MAILTO_BODY_BYTES, MAX_MAILTO_SUBJECT_BYTES, MAX_UNSUBSCRIBE_URI_BYTES};
use crate::oauth::{
    build_strict_tls_connector, establish_https_http1_connection, Http1ConnectError,
};
use crate::proxy_preference::ProxyService;
use crate::store::UnsubscribeTarget;

/// RFC 8058 One-Click 执行总超时预算（覆盖并发排队、全部跳数、TLS 与响应体排空）。
pub const UNSUBSCRIBE_OVERALL_TIMEOUT: Duration = Duration::from_secs(15);
/// 单跳连接/代理握手超时上限（始终受总超时剩余预算约束）。
const PER_HOP_CONNECT_CAP: Duration = Duration::from_secs(10);
/// 严格重定向最大跳数（仅允许 307/308 同站 HTTPS）。
pub const MAX_UNSUBSCRIBE_REDIRECTS: usize = 2;
/// 单跳 HTTP 响应头数量上限。
pub const MAX_UNSUBSCRIBE_RESPONSE_HEADERS: usize = 64;
/// 2xx 响应体排空丢弃上限（4 KiB），绝不透出给 UI。
pub const MAX_UNSUBSCRIBE_RESPONSE_BODY_BYTES: usize = 4 * 1024;
/// 全局同时执行的 One-Click POST 并发上限。
pub const MAX_UNSUBSCRIBE_CONCURRENCY: usize = 4;
/// RFC 8058 固定表单请求体（26 字节）。
pub const ONE_CLICK_POST_BODY: &[u8] = b"List-Unsubscribe=One-Click";

/// 按消息身份去重的键：`(account, folder, uid)`。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UnsubscribeKey {
    pub account: String,
    pub folder: String,
    pub uid: String,
}

impl UnsubscribeKey {
    pub fn new(
        account: impl Into<String>,
        folder: impl Into<String>,
        uid: impl Into<String>,
    ) -> Self {
        Self {
            account: account.into(),
            folder: folder.into(),
            uid: uid.into(),
        }
    }
}

/// 供 `getMessage` 序列化的 `mailto:` 退订字段。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnsubscribeMailtoView {
    pub to: String,
    pub subject: Option<String>,
    pub body: Option<String>,
}

/// 供 `getMessage` 序列化的规范化退订元数据（优先级 `one_click > https > mailto`）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnsubscribeView {
    /// `"one_click"` | `"https"` | `"mailto"`
    pub kind: &'static str,
    pub target_host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mailto: Option<UnsubscribeMailtoView>,
    pub unsubscribed_at: Option<u64>,
    pub sender_unsubscribed_at: Option<u64>,
}

/// 结构化退订失败原因码（不含远端响应体、不含 `Location` 原文）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnsubscribeFailureKind {
    RedirectRequiresBrowser,
    SsrfBlocked,
    HttpStatus,
    Timeout,
    NetworkFailed,
}

impl UnsubscribeFailureKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RedirectRequiresBrowser => "redirect_requires_browser",
            Self::SsrfBlocked => "ssrf_blocked",
            Self::HttpStatus => "http_status",
            Self::Timeout => "timeout",
            Self::NetworkFailed => "network_failed",
        }
    }
}

/// RFC 8058 执行失败结构化错误（仅含安全原因码与可选数字 HTTP 状态码）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsubscribeError {
    pub kind: UnsubscribeFailureKind,
    pub http_status: Option<u16>,
}

impl UnsubscribeError {
    pub const fn redirect_requires_browser() -> Self {
        Self {
            kind: UnsubscribeFailureKind::RedirectRequiresBrowser,
            http_status: None,
        }
    }

    pub const fn ssrf_blocked() -> Self {
        Self {
            kind: UnsubscribeFailureKind::SsrfBlocked,
            http_status: None,
        }
    }

    pub const fn http_status(code: u16) -> Self {
        Self {
            kind: UnsubscribeFailureKind::HttpStatus,
            http_status: Some(code),
        }
    }

    pub const fn timeout() -> Self {
        Self {
            kind: UnsubscribeFailureKind::Timeout,
            http_status: None,
        }
    }

    pub const fn network_failed() -> Self {
        Self {
            kind: UnsubscribeFailureKind::NetworkFailed,
            http_status: None,
        }
    }

    pub const fn reason_code(&self) -> &'static str {
        self.kind.as_str()
    }
}

impl fmt::Display for UnsubscribeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.http_status {
            Some(code) => write!(f, "unsubscribe failed: {} (http {})", self.reason_code(), code),
            None => write!(f, "unsubscribe failed: {}", self.reason_code()),
        }
    }
}

impl std::error::Error for UnsubscribeError {}

/// 单次 RFC 8058 POST 成功结果（不含远端响应体）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OneClickPostSuccess {
    pub status: u16,
    pub target_host: String,
    pub redirects: usize,
}

/// 含持久化时间戳的 One-Click 执行结果（用于同消息并发去重广播）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OneClickExecutionOutcome {
    pub status: u16,
    pub target_host: String,
    pub redirects: usize,
    pub unsubscribed_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExecutePersistError {
    Unsubscribe(UnsubscribeError),
    Storage(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CoalescedResult {
    Ok(OneClickExecutionOutcome),
    Err(UnsubscribeError),
    StorageFailed(String),
}

type AddrPolicyFn = fn(&IpAddr) -> bool;

/// 仅 `#[cfg(test)]` 可用的本地 TLS / 回环拨号测试钩子；生产构建不编译此结构体。
#[cfg(test)]
#[derive(Clone, Debug, Default)]
pub(crate) struct UnsubscribeTestOverrides {
    pub extra_root_ca_der: Option<Vec<u8>>,
    /// 覆盖底层 TCP 拨号主机（如 `"127.0.0.1"`），同时完整保留 URL 主机名用于
    /// `Host` 头、TLS SNI 证书校验、`validate_public_host_syntax` 与 `is_same_site_redirect`。
    pub connect_host_override: Option<String>,
    /// 覆盖 `ConnectOptions.addr_policy`：`None` 表示使用生产默认 `Some(is_public_ip)`；
    /// `Some(policy)` 表示使用测试指定策略（例如 `Some(None)` 允许回环本地 TLS 服务）。
    pub addr_policy_override: Option<Option<AddrPolicyFn>>,
    pub timeout_override: Option<Duration>,
}

/// 全局有界并发 + 按消息去重的 RFC 8058 One-Click 执行器。
pub struct UnsubscribeExecutor {
    semaphore: Arc<Semaphore>,
    in_flight: Arc<Mutex<HashMap<UnsubscribeKey, watch::Sender<Option<CoalescedResult>>>>>,
    #[cfg(test)]
    test_overrides: UnsubscribeTestOverrides,
}

impl Service for UnsubscribeExecutor {
    fn name(&self) -> &'static str {
        "unsubscribe_executor"
    }
}

impl Default for UnsubscribeExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl UnsubscribeExecutor {
    pub fn new() -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(MAX_UNSUBSCRIBE_CONCURRENCY)),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(test)]
            test_overrides: UnsubscribeTestOverrides::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_overrides(test_overrides: UnsubscribeTestOverrides) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(MAX_UNSUBSCRIBE_CONCURRENCY)),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            test_overrides,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_concurrency_and_overrides(
        max_concurrency: usize,
        test_overrides: UnsubscribeTestOverrides,
    ) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrency.max(1))),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            test_overrides,
        }
    }

    /// 执行一次 RFC 8058 One-Click POST（带全局并发上限与同消息并发合并）。
    pub async fn execute_one_click(
        &self,
        key: UnsubscribeKey,
        https_url: &str,
        proxy: Option<&ProxyService>,
    ) -> Result<OneClickPostSuccess, UnsubscribeError> {
        self.execute_one_click_with_persist(key, https_url, proxy, |_| async { Ok(0u64) })
            .await
            .map(|outcome| OneClickPostSuccess {
                status: outcome.status,
                target_host: outcome.target_host,
                redirects: outcome.redirects,
            })
            .map_err(|err| match err {
                ExecutePersistError::Unsubscribe(e) => e,
                ExecutePersistError::Storage(_) => UnsubscribeError::network_failed(),
            })
    }

    /// 执行 RFC 8058 One-Click POST，并在同消息去重临界区内执行 `on_success` 落库回调，
    /// 确保并发合并的后续调用方醒来时已具备一致的 `unsubscribed_at` 与 RYOW 语义。
    pub(crate) async fn execute_one_click_with_persist<F, Fut>(
        &self,
        key: UnsubscribeKey,
        https_url: &str,
        proxy: Option<&ProxyService>,
        on_success: F,
    ) -> Result<OneClickExecutionOutcome, ExecutePersistError>
    where
        F: FnOnce(&OneClickPostSuccess) -> Fut,
        Fut: Future<Output = Result<u64, String>>,
    {
        // 预先校验 URL 语法与公网主机（不占用并发槽，快速失败）。
        let initial_url =
            parse_initial_https_url(https_url).map_err(ExecutePersistError::Unsubscribe)?;

        // 按 (account, folder, uid) 合并并发在途请求（在 `.await` 之前彻底释放锁以保持 Future: Send）。
        let leader_or_waiter = {
            let mut map = self
                .in_flight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(existing_tx) = map.get(&key) {
                Err(existing_tx.subscribe())
            } else {
                let (tx, _rx) = watch::channel(None);
                map.insert(key.clone(), tx.clone());
                Ok(tx)
            }
        };

        let tx = match leader_or_waiter {
            Ok(tx) => tx,
            Err(mut rx) => {
                return match rx.wait_for(Option::is_some).await {
                    Ok(guard) => match guard.as_ref().expect("wait_for ensured Some") {
                        CoalescedResult::Ok(outcome) => Ok(outcome.clone()),
                        CoalescedResult::Err(err) => {
                            Err(ExecutePersistError::Unsubscribe(err.clone()))
                        }
                        CoalescedResult::StorageFailed(msg) => {
                            Err(ExecutePersistError::Storage(msg.clone()))
                        }
                    },
                    Err(_) => Err(ExecutePersistError::Unsubscribe(
                        UnsubscribeError::network_failed(),
                    )),
                };
            }
        };

        let mut guard = InFlightGuard {
            in_flight: Arc::clone(&self.in_flight),
            key: Some(key.clone()),
        };

        let overall_timeout = self.effective_timeout();
        let deadline = tokio::time::Instant::now() + overall_timeout;

        let post_result = async {
            let _permit = match tokio::time::timeout_at(deadline, self.semaphore.acquire()).await {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) => return Err(UnsubscribeError::network_failed()),
                Err(_) => return Err(UnsubscribeError::timeout()),
            };

            match tokio::time::timeout_at(
                deadline,
                self.run_hops(initial_url, &key.account, proxy, deadline),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => Err(UnsubscribeError::timeout()),
            }
        }
        .await;

        let coalesced = match post_result {
            Ok(success) => match on_success(&success).await {
                Ok(unsubscribed_at) => CoalescedResult::Ok(OneClickExecutionOutcome {
                    status: success.status,
                    target_host: success.target_host,
                    redirects: success.redirects,
                    unsubscribed_at,
                }),
                Err(err) => CoalescedResult::StorageFailed(err),
            },
            Err(err) => CoalescedResult::Err(err),
        };

        guard.remove_now();
        let _ = tx.send(Some(coalesced.clone()));

        match coalesced {
            CoalescedResult::Ok(outcome) => Ok(outcome),
            CoalescedResult::Err(err) => Err(ExecutePersistError::Unsubscribe(err)),
            CoalescedResult::StorageFailed(msg) => Err(ExecutePersistError::Storage(msg)),
        }
    }

    fn effective_timeout(&self) -> Duration {
        #[cfg(test)]
        if let Some(t) = self.test_overrides.timeout_override {
            return t;
        }
        UNSUBSCRIBE_OVERALL_TIMEOUT
    }

    fn effective_extra_root_ca_der(&self) -> Option<&[u8]> {
        #[cfg(test)]
        {
            self.test_overrides.extra_root_ca_der.as_deref()
        }
        #[cfg(not(test))]
        {
            None
        }
    }

    fn effective_connect_host<'a>(&'a self, url_host: &'a str) -> &'a str {
        #[cfg(test)]
        if let Some(ref override_host) = self.test_overrides.connect_host_override {
            return override_host.as_str();
        }
        url_host
    }

    fn effective_addr_policy(&self) -> Option<AddrPolicyFn> {
        #[cfg(test)]
        if let Some(policy) = self.test_overrides.addr_policy_override {
            return policy;
        }
        Some(maild_proxy::ssrf::is_public_ip)
    }

    async fn run_hops(
        &self,
        initial_url: ParsedHttpsUrl,
        account: &str,
        proxy: Option<&ProxyService>,
        deadline: tokio::time::Instant,
    ) -> Result<OneClickPostSuccess, UnsubscribeError> {
        let mut defaults = ProxyContextDefaults::unsubscribe();
        if !account.is_empty() {
            defaults = defaults.with_account_id(account);
        }
        let connector = proxy
            .map(|service| service.connector_with_context(defaults.clone()))
            .unwrap_or_else(|| ProxyConnector::direct_only().with_context_defaults(defaults.clone()));

        let tls_connector = build_strict_tls_connector(self.effective_extra_root_ca_der())
            .map_err(|_| UnsubscribeError::network_failed())?;

        let user_agent = format!("{}/{}", maild_brand::PRODUCT_NAME, env!("CARGO_PKG_VERSION"));
        let addr_policy = self.effective_addr_policy();

        let mut current = initial_url;
        let mut redirects = 0usize;

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(UnsubscribeError::timeout());
            }

            let connect_host = self.effective_connect_host(&current.host);
            let proxy_ctx = defaults.build_context(ProxyTarget::new(
                connect_host,
                current.port,
                TargetScheme::Https,
            ));

            let mut connect_opts = ConnectOptions {
                connect_per_addr: remaining.min(PER_HOP_CONNECT_CAP),
                connect_total: remaining,
                proxy_handshake: remaining,
                tcp_nodelay: true,
                tcp_keepalive: false,
                ..ConnectOptions::default()
            };
            if let Some(policy) = addr_policy {
                connect_opts = connect_opts.with_addr_policy(policy);
            }

            let (mut sender, conn) = establish_https_http1_connection(
                &connector,
                &proxy_ctx,
                &tls_connector,
                &current.host,
                connect_opts,
                MAX_UNSUBSCRIBE_RESPONSE_HEADERS,
            )
            .await
            .map_err(map_connect_error)?;

            let conn_task = tokio::spawn(async move {
                let _ = conn.await;
            });

            let request = Request::builder()
                .method(Method::POST)
                .uri(&current.path_and_query)
                .header(HOST, current.host_header())
                .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(CONTENT_LENGTH, ONE_CLICK_POST_BODY.len().to_string())
                .header(CONNECTION, "close")
                .header(USER_AGENT, &user_agent)
                .body(Full::new(Bytes::from_static(ONE_CLICK_POST_BODY)))
                .map_err(|_| {
                    conn_task.abort();
                    UnsubscribeError::network_failed()
                })?;

            let response = match sender.send_request(request).await {
                Ok(resp) => resp,
                Err(_) => {
                    conn_task.abort();
                    return Err(UnsubscribeError::network_failed());
                }
            };

            // 拒绝同时带 Content-Length 与 Transfer-Encoding 的歧义帧。
            if response.headers().contains_key(CONTENT_LENGTH)
                && response.headers().contains_key(TRANSFER_ENCODING)
            {
                conn_task.abort();
                return Err(UnsubscribeError::network_failed());
            }

            let status = response.status();
            if status.is_success() {
                drain_and_discard_body(response.into_body(), MAX_UNSUBSCRIBE_RESPONSE_BODY_BYTES)
                    .await;
                conn_task.abort();
                return Ok(OneClickPostSuccess {
                    status: status.as_u16(),
                    target_host: current.host,
                    redirects,
                });
            }

            if matches!(
                status,
                StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT
            ) {
                if redirects >= MAX_UNSUBSCRIBE_REDIRECTS {
                    conn_task.abort();
                    return Err(UnsubscribeError::redirect_requires_browser());
                }
                let location = extract_single_location(response.headers());
                conn_task.abort();
                let Some(location) = location else {
                    return Err(UnsubscribeError::redirect_requires_browser());
                };
                let next = resolve_redirect_location(&current, &location)?;
                redirects += 1;
                current = next;
                continue;
            }

            conn_task.abort();
            if status.is_redirection() {
                // 301 / 302 / 303 或其他非 307/308 重定向：绝不将 POST 降级为 GET，交由浏览器兜底。
                return Err(UnsubscribeError::redirect_requires_browser());
            }

            return Err(UnsubscribeError::http_status(status.as_u16()));
        }
    }
}

struct InFlightGuard {
    in_flight: Arc<Mutex<HashMap<UnsubscribeKey, watch::Sender<Option<CoalescedResult>>>>>,
    key: Option<UnsubscribeKey>,
}

impl InFlightGuard {
    fn remove_now(&mut self) {
        if let Some(key) = self.key.take() {
            let mut map = self
                .in_flight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.remove(&key);
        }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.remove_now();
    }
}

/// 进程级全局 RFC 8058 执行器单例（并发上限 4 + 按消息在途去重）。
pub fn global_executor() -> &'static UnsubscribeExecutor {
    static EXECUTOR: OnceLock<UnsubscribeExecutor> = OnceLock::new();
    EXECUTOR.get_or_init(UnsubscribeExecutor::new)
}

fn map_connect_error(err: Http1ConnectError) -> UnsubscribeError {
    match err {
        Http1ConnectError::Proxy(ProxyErrorKind::AddressBlocked) => {
            UnsubscribeError::ssrf_blocked()
        }
        Http1ConnectError::Proxy(
            ProxyErrorKind::DirectConnectTimeout | ProxyErrorKind::ProxyTimeout,
        ) => UnsubscribeError::timeout(),
        Http1ConnectError::Proxy(_)
        | Http1ConnectError::TlsHandshake { .. }
        | Http1ConnectError::Http1Handshake => UnsubscribeError::network_failed(),
    }
}

async fn drain_and_discard_body(mut body: hyper::body::Incoming, max_bytes: usize) {
    let mut read_bytes = 0usize;
    while let Some(frame_result) = body.frame().await {
        let Ok(frame) = frame_result else {
            break;
        };
        if let Some(data) = frame.data_ref() {
            read_bytes = read_bytes.saturating_add(data.len());
            if read_bytes >= max_bytes {
                break;
            }
        }
    }
}

fn extract_single_location(headers: &http::HeaderMap) -> Option<String> {
    let mut iter = headers.get_all(LOCATION).iter();
    let first = iter.next()?;
    if iter.next().is_some() {
        return None;
    }
    let text = first.to_str().ok()?.trim();
    if text.is_empty() {
        return None;
    }
    Some(text.to_string())
}

// —— HTTPS URL 解析与同站安全重定向解析（零新增外部 URL crate） ——

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedHttpsUrl {
    /// 规范化小写主机名（IPv6 不含方括号，DNS 主机不含末尾点）。
    pub host: String,
    pub is_ipv6: bool,
    pub port: u16,
    /// 始终以 `/` 开头、不含 `#fragment` 的 path + optional query。
    pub path_and_query: String,
}

impl ParsedHttpsUrl {
    pub(crate) fn host_header(&self) -> String {
        if self.is_ipv6 {
            if self.port == 443 {
                format!("[{}]", self.host)
            } else {
                format!("[{}]:{}", self.host, self.port)
            }
        } else if self.port == 443 {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

fn has_disallowed_url_chars(raw: &str) -> bool {
    raw.is_empty()
        || raw.len() > MAX_UNSUBSCRIBE_URI_BYTES
        || !raw.is_ascii()
        || raw
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'<' | b'>' | b'"' | b'\\'))
}

fn parse_valid_port(port_str: &str) -> Option<u16> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u16 = port_str.parse().ok()?;
    (port > 0).then_some(port)
}

fn normalize_path_and_query(raw_suffix: &str) -> Option<String> {
    let without_frag = raw_suffix.split('#').next().unwrap_or("");
    let pq = if without_frag.is_empty() {
        "/".to_string()
    } else if without_frag.starts_with('?') {
        format!("/{without_frag}")
    } else if without_frag.starts_with('/') {
        without_frag.to_string()
    } else {
        return None;
    };
    if pq.len() > MAX_UNSUBSCRIBE_URI_BYTES {
        return None;
    }
    http::Uri::try_from(pq.as_str()).ok()?;
    Some(pq)
}

fn parse_https_url_parts(raw: &str) -> Result<ParsedHttpsUrl, UrlParseError> {
    if has_disallowed_url_chars(raw) {
        return Err(UrlParseError::InvalidSyntax);
    }
    let Some(scheme) = raw.get(..8) else {
        return Err(UrlParseError::NonHttpsScheme);
    };
    if !scheme.eq_ignore_ascii_case("https://") {
        return Err(UrlParseError::NonHttpsScheme);
    }
    let rest = &raw[8..];
    let auth_end = rest
        .bytes()
        .position(|b| matches!(b, b'/' | b'?' | b'#'))
        .unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let suffix = &rest[auth_end..];
    if authority.is_empty() || authority.contains('@') {
        return Err(UrlParseError::InvalidAuthority);
    }

    let (host, is_ipv6, port) = if authority.starts_with('[') {
        let Some(close) = authority.bytes().position(|b| b == b']') else {
            return Err(UrlParseError::InvalidAuthority);
        };
        let host_bracketed = &authority[..=close];
        let after_bracket = &authority[close + 1..];
        let normalized_v6 = maild_proxy::ssrf::validate_public_host_syntax(host_bracketed)
            .map_err(|_| UrlParseError::SsrfBlocked)?;
        let port = if after_bracket.is_empty() {
            443
        } else {
            let Some(port_str) = after_bracket.strip_prefix(':') else {
                return Err(UrlParseError::InvalidAuthority);
            };
            parse_valid_port(port_str).ok_or(UrlParseError::InvalidAuthority)?
        };
        (normalized_v6, true, port)
    } else {
        if authority.contains('[') || authority.contains(']') {
            return Err(UrlParseError::InvalidAuthority);
        }
        let (raw_host, port) = match authority.split_once(':') {
            Some((h, p)) => (
                h,
                parse_valid_port(p).ok_or(UrlParseError::InvalidAuthority)?,
            ),
            None => (authority, 443),
        };
        let normalized_host = maild_proxy::ssrf::validate_public_host_syntax(raw_host)
            .map_err(|_| UrlParseError::SsrfBlocked)?;
        (normalized_host, false, port)
    };

    let path_and_query = normalize_path_and_query(suffix).ok_or(UrlParseError::InvalidSyntax)?;
    Ok(ParsedHttpsUrl {
        host,
        is_ipv6,
        port,
        path_and_query,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UrlParseError {
    NonHttpsScheme,
    InvalidAuthority,
    SsrfBlocked,
    InvalidSyntax,
}

pub(crate) fn parse_initial_https_url(raw: &str) -> Result<ParsedHttpsUrl, UnsubscribeError> {
    parse_https_url_parts(raw).map_err(|err| match err {
        UrlParseError::SsrfBlocked | UrlParseError::InvalidAuthority => {
            UnsubscribeError::ssrf_blocked()
        }
        UrlParseError::NonHttpsScheme | UrlParseError::InvalidSyntax => {
            UnsubscribeError::network_failed()
        }
    })
}

fn split_uri_scheme(raw: &str) -> Option<(&str, &str)> {
    let colon = raw.bytes().position(|b| b == b':')?;
    let before = &raw[..colon];
    if before.is_empty() || !before.as_bytes()[0].is_ascii_alphabetic() {
        return None;
    }
    if before
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        Some((before, &raw[colon + 1..]))
    } else {
        None
    }
}

/// RFC 3986 §5.2.4 `remove_dot_segments`。
fn remove_dot_segments(path: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    let trailing_slash = path.ends_with('/') || path.ends_with("/.") || path.ends_with("/..");
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            seg => segments.push(seg),
        }
    }
    let mut out = String::from("/");
    out.push_str(&segments.join("/"));
    if trailing_slash && !out.ends_with('/') {
        out.push('/');
    }
    out
}

pub(crate) fn resolve_redirect_location(
    base: &ParsedHttpsUrl,
    location: &str,
) -> Result<ParsedHttpsUrl, UnsubscribeError> {
    if has_disallowed_url_chars(location) {
        return Err(UnsubscribeError::redirect_requires_browser());
    }

    // 1. 协议相对 URL：`//host[:port]/path` -> 继承 `https:`
    if location.starts_with("//") {
        let candidate = format!("https:{location}");
        return parse_and_check_same_site_redirect(base, &candidate);
    }

    // 2. 带显式 scheme 的绝对 URL（例如 `https://...` 或降级 `http://...`）
    if let Some((scheme, rest)) = split_uri_scheme(location) {
        if scheme.eq_ignore_ascii_case("https") && rest.starts_with("//") {
            return parse_and_check_same_site_redirect(base, location);
        }
        // `http://` 降级或其他非 https scheme：一律拒绝跟随并交由浏览器兜底。
        return Err(UnsubscribeError::redirect_requires_browser());
    }

    // 3. 同源相对路径 / 查询串引用
    let without_frag = location.split('#').next().unwrap_or("");
    let next_pq = if without_frag.is_empty() {
        base.path_and_query.clone()
    } else if without_frag.starts_with('/') {
        let (path, query) = match without_frag.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (without_frag, None),
        };
        let norm_path = remove_dot_segments(path);
        match query {
            Some(q) => format!("{norm_path}?{q}"),
            None => norm_path,
        }
    } else if without_frag.starts_with('?') {
        let base_path = base.path_and_query.split('?').next().unwrap_or("/");
        format!("{base_path}{without_frag}")
    } else {
        let base_path = base.path_and_query.split('?').next().unwrap_or("/");
        let base_dir = match base_path.rfind('/') {
            Some(idx) => &base_path[..=idx],
            None => "/",
        };
        let (rel_path, query) = match without_frag.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (without_frag, None),
        };
        let merged = format!("{base_dir}{rel_path}");
        let norm_path = remove_dot_segments(&merged);
        match query {
            Some(q) => format!("{norm_path}?{q}"),
            None => norm_path,
        }
    };

    if next_pq.len() > MAX_UNSUBSCRIBE_URI_BYTES || http::Uri::try_from(next_pq.as_str()).is_err() {
        return Err(UnsubscribeError::redirect_requires_browser());
    }

    // 同源相对重定向，仍复核公网主机与同站不变量。
    let host_check = if base.is_ipv6 {
        format!("[{}]", base.host)
    } else {
        base.host.clone()
    };
    if maild_proxy::ssrf::validate_public_host_syntax(&host_check).is_err() {
        return Err(UnsubscribeError::ssrf_blocked());
    }

    Ok(ParsedHttpsUrl {
        host: base.host.clone(),
        is_ipv6: base.is_ipv6,
        port: base.port,
        path_and_query: next_pq,
    })
}

fn parse_and_check_same_site_redirect(
    base: &ParsedHttpsUrl,
    candidate: &str,
) -> Result<ParsedHttpsUrl, UnsubscribeError> {
    let next = parse_https_url_parts(candidate).map_err(|err| match err {
        UrlParseError::SsrfBlocked => UnsubscribeError::ssrf_blocked(),
        UrlParseError::NonHttpsScheme
        | UrlParseError::InvalidAuthority
        | UrlParseError::InvalidSyntax => UnsubscribeError::redirect_requires_browser(),
    })?;
    if !maild_proxy::ssrf::is_same_site_redirect(&base.host, &next.host) {
        return Err(UnsubscribeError::redirect_requires_browser());
    }
    Ok(next)
}

// —— `getMessage` / `recordManual` 退订视图与 mailto 解析 ——

/// 解析已持久化的安全 `mailto:` URI 为结构化视图（仅提取 `to` / `subject` / `body`）。
pub fn parse_mailto_view(mailto_uri: &str) -> Option<UnsubscribeMailtoView> {
    let trimmed = mailto_uri.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_UNSUBSCRIBE_URI_BYTES {
        return None;
    }
    let prefix = trimmed.get(..7)?;
    if !prefix.eq_ignore_ascii_case("mailto:") {
        return None;
    }
    let rest = &trimmed[7..];
    let (raw_addr, raw_query) = match rest.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (rest, None),
    };
    let decoded_addr = percent_encoding::percent_decode_str(raw_addr)
        .decode_utf8()
        .ok()?;
    let to = decoded_addr.trim().to_string();
    maild_client::validate_send_field(maild_client::SendField::To, &to).ok()?;

    let mut subject: Option<String> = None;
    let mut body: Option<String> = None;
    if let Some(query) = raw_query {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let Some((raw_k, raw_v)) = pair.split_once('=') else {
                continue;
            };
            let Ok(decoded_k) = percent_encoding::percent_decode_str(raw_k).decode_utf8() else {
                continue;
            };
            let key = decoded_k.trim();
            let (slot, max_bytes) = if key.eq_ignore_ascii_case("subject") {
                (&mut subject, MAX_MAILTO_SUBJECT_BYTES)
            } else if key.eq_ignore_ascii_case("body") {
                (&mut body, MAX_MAILTO_BODY_BYTES)
            } else {
                continue;
            };
            if slot.is_some() {
                continue;
            }
            let Ok(decoded_v) = percent_encoding::percent_decode_str(raw_v).decode_utf8() else {
                continue;
            };
            let mut cleaned: String = decoded_v.chars().filter(|ch| !ch.is_control()).collect();
            truncate_utf8_bytes(&mut cleaned, max_bytes);
            if !cleaned.is_empty() {
                *slot = Some(cleaned);
            }
        }
    }

    Some(UnsubscribeMailtoView { to, subject, body })
}

fn truncate_utf8_bytes(value: &mut String, max_bytes: usize) {
    if value.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
}

/// 将存储层 `UnsubscribeTarget` 与发件人退订历史归一化为 `getMessage` 响应视图。
///
/// 优先级：`one_click > https > mailto`。
pub fn build_unsubscribe_view(
    target: &UnsubscribeTarget,
    sender_unsubscribed_at: Option<u64>,
) -> Option<UnsubscribeView> {
    let parsed_https = (!target.https_url.is_empty())
        .then(|| parse_https_url_parts(&target.https_url).ok())
        .flatten();
    let parsed_mailto = (!target.mailto_uri.is_empty())
        .then(|| parse_mailto_view(&target.mailto_uri))
        .flatten();

    if let Some(https) = parsed_https {
        let kind = if target.one_click {
            "one_click"
        } else {
            "https"
        };
        return Some(UnsubscribeView {
            kind,
            target_host: https.host,
            url: Some(target.https_url.clone()),
            mailto: parsed_mailto,
            unsubscribed_at: target.unsubscribed_at,
            sender_unsubscribed_at,
        });
    }

    if let Some(mailto) = parsed_mailto {
        let target_host = crate::addresses::domain_of(&mailto.to)
            .unwrap_or("")
            .to_ascii_lowercase();
        return Some(UnsubscribeView {
            kind: "mailto",
            target_host,
            url: None,
            mailto: Some(mailto),
            unsubscribed_at: target.unsubscribed_at,
            sender_unsubscribed_at,
        });
    }

    None
}

/// 提取 `recordManual: true` 写入 `unsubscribe_history.target_host` 所需的目标主机/域名。
pub fn extract_target_host_for_manual(target: &UnsubscribeTarget) -> Option<String> {
    if !target.https_url.is_empty() {
        if let Ok(parsed) = parse_https_url_parts(&target.https_url) {
            return Some(parsed.host);
        }
    }
    if !target.mailto_uri.is_empty() {
        if let Some(mailto) = parse_mailto_view(&target.mailto_uri) {
            let domain = crate::addresses::domain_of(&mailto.to)
                .unwrap_or("")
                .to_ascii_lowercase();
            if !domain.is_empty() {
                return Some(domain);
            }
        }
    }
    None
}

/// 从 `From` 头提取规范化小写邮箱地址，供 `unsubscribe_history` 读写使用。
pub fn normalized_sender_addr(from_header: &str) -> String {
    crate::compose::extract_addresses(from_header)
        .into_iter()
        .next()
        .map(|addr| addr.trim().to_ascii_lowercase())
        .unwrap_or_default()
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    pub(crate) struct TestTlsMaterial {
        pub(crate) ca_der: Vec<u8>,
        pub(crate) acceptor: tokio_rustls::TlsAcceptor,
    }

    impl TestTlsMaterial {
        pub(crate) fn new(subject_dns_names: &[&str]) -> Self {
            let _ = rustls::crypto::ring::default_provider().install_default();
            let now = std::time::SystemTime::now();
            let mut ca_params = rcgen::CertificateParams::default();
            ca_params.distinguished_name = rcgen::DistinguishedName::new();
            ca_params
                .distinguished_name
                .push(rcgen::DnType::CommonName, "Featherpost Unsubscribe Test CA");
            ca_params.not_before = (now - Duration::from_secs(86_400)).into();
            ca_params.not_after = (now + Duration::from_secs(3650 * 86_400)).into();
            ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            ca_params.key_usages = vec![
                rcgen::KeyUsagePurpose::KeyCertSign,
                rcgen::KeyUsagePurpose::CrlSign,
            ];
            ca_params.use_authority_key_identifier_extension = true;
            let ca_key = rcgen::KeyPair::generate().expect("ca key");
            let ca_cert = ca_params.self_signed(&ca_key).expect("ca self-signed");
            let ca_issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);

            let mut leaf_params = rcgen::CertificateParams::new(
                subject_dns_names
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect::<Vec<_>>(),
            )
            .expect("leaf params");
            leaf_params.distinguished_name = rcgen::DistinguishedName::new();
            leaf_params.distinguished_name.push(
                rcgen::DnType::CommonName,
                subject_dns_names.first().copied().unwrap_or("localhost"),
            );
            leaf_params.not_before = (now - Duration::from_secs(86_400)).into();
            leaf_params.not_after = (now + Duration::from_secs(30 * 86_400)).into();
            leaf_params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
            leaf_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
            leaf_params.use_authority_key_identifier_extension = true;
            let leaf_key = rcgen::KeyPair::generate().expect("leaf key");
            let leaf_cert = leaf_params
                .signed_by(&leaf_key, &ca_issuer)
                .expect("leaf signed");

            let chain = vec![
                rustls::pki_types::CertificateDer::from(leaf_cert.der().to_vec()),
                rustls::pki_types::CertificateDer::from(ca_cert.der().to_vec()),
            ];
            let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
                rustls::pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der()),
            );
            let server_cfg = rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(chain, key_der)
                .expect("rustls server config");

            Self {
                ca_der: ca_cert.der().to_vec(),
                acceptor: tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg)),
            }
        }
    }

    #[derive(Clone, Debug)]
    pub(crate) struct RecordedHttpRequest {
        pub(crate) request_line: String,
        pub(crate) headers: Vec<(String, String)>,
        pub(crate) body: String,
    }

    pub(crate) async fn spawn_https_server<F>(
        tls: tokio_rustls::TlsAcceptor,
        handler: F,
    ) -> (
        SocketAddr,
        Arc<Mutex<Vec<RecordedHttpRequest>>>,
        tokio::task::JoinHandle<()>,
    )
    where
        F: Fn(&RecordedHttpRequest) -> Vec<u8> + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_clone = Arc::clone(&recorded);
        let handler = Arc::new(handler);

        let task = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let tls = tls.clone();
                let handler = Arc::clone(&handler);
                let recorded = Arc::clone(&recorded_clone);
                tokio::spawn(async move {
                    let Ok(mut stream) = tls.accept(tcp).await else {
                        return;
                    };
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let Ok(n) = stream.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let headers_str = String::from_utf8_lossy(&buf[..pos]);
                                for line in headers_str.lines().skip(1) {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.trim().eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(end) = header_end {
                            if buf.len() >= end + content_len {
                                break;
                            }
                        }
                    }
                    let Some(end) = header_end else {
                        return;
                    };
                    let head = String::from_utf8_lossy(&buf[..end - 4]);
                    let mut lines = head.lines();
                    let request_line = lines.next().unwrap_or_default().to_string();
                    let mut headers = Vec::new();
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
                        }
                    }
                    let body_end = (end + content_len).min(buf.len());
                    let body = String::from_utf8_lossy(&buf[end..body_end]).to_string();
                    let req = RecordedHttpRequest {
                        request_line,
                        headers,
                        body,
                    };
                    recorded.lock().unwrap().push(req.clone());
                    let response_bytes = handler(&req);
                    let _ = stream.write_all(&response_bytes).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (addr, recorded, task)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{spawn_https_server, TestTlsMaterial};
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn one_click_post_sends_exact_rfc8058_wire_format_without_tracking_headers() {
        let tls = TestTlsMaterial::new(&["unsub.example.com"]);
        let (addr, recorded, server_task) = spawn_https_server(tls.acceptor, |_| {
            let big_body = "x".repeat(8 * 1024);
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                big_body.len(),
                big_body
            )
            .into_bytes()
        })
        .await;

        let executor = UnsubscribeExecutor::with_test_overrides(UnsubscribeTestOverrides {
            extra_root_ca_der: Some(tls.ca_der),
            connect_host_override: Some("127.0.0.1".to_string()),
            addr_policy_override: Some(None),
            timeout_override: Some(Duration::from_secs(5)),
        });

        let url = format!("https://unsub.example.com:{}/u/token?a=1#frag", addr.port());
        let outcome = executor
            .execute_one_click(UnsubscribeKey::new("acc", "INBOX", "1"), &url, None)
            .await
            .expect("200 OK should succeed even with >4KiB response body drained safely");

        assert_eq!(outcome.status, 200);
        assert_eq!(outcome.target_host, "unsub.example.com");
        assert_eq!(outcome.redirects, 0);

        let requests = recorded.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        let req = &requests[0];
        assert_eq!(req.request_line, "POST /u/token?a=1 HTTP/1.1");
        assert_eq!(req.body, "List-Unsubscribe=One-Click");

        let header = |name: &str| {
            req.headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(
            header("host"),
            Some(format!("unsub.example.com:{}", addr.port()).as_str())
        );
        assert_eq!(
            header("content-type"),
            Some("application/x-www-form-urlencoded")
        );
        assert_eq!(header("content-length"), Some("26"));
        assert_eq!(header("connection"), Some("close"));
        assert!(
            header("user-agent")
                .is_some_and(|ua| ua.starts_with(&format!("{}/", maild_brand::PRODUCT_NAME))),
            "unexpected User-Agent: {:?}",
            header("user-agent")
        );
        assert_eq!(header("cookie"), None);
        assert_eq!(header("authorization"), None);
        assert_eq!(header("referer"), None);
        assert_eq!(header("origin"), None);

        server_task.abort();
    }

    #[tokio::test]
    async fn production_ssrf_policy_blocks_loopback_before_any_tcp_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_clone = Arc::clone(&accepts);
        let accept_task = tokio::spawn(async move {
            while let Ok((_sock, _)) = listener.accept().await {
                accepts_clone.fetch_add(1, Ordering::SeqCst);
            }
        });

        // 1. 生产默认执行器：127.0.0.1 与 localhost 均在语法层阻断。
        let prod_executor = UnsubscribeExecutor::new();
        for blocked_url in [
            format!("https://127.0.0.1:{}/unsub", addr.port()),
            format!("https://localhost:{}/unsub", addr.port()),
            format!("https://10.0.0.1:{}/unsub", addr.port()),
            format!("https://[::1]:{}/unsub", addr.port()),
            format!("https://svc.internal:{}/unsub", addr.port()),
        ] {
            let err = prod_executor
                .execute_one_click(UnsubscribeKey::new("acc", "INBOX", "1"), &blocked_url, None)
                .await
                .expect_err("non-public host must be blocked");
            assert_eq!(err, UnsubscribeError::ssrf_blocked(), "url={blocked_url}");
        }

        // 2. 模拟公网域名在 DNS 解析阶段落到 127.0.0.1（DNS rebinding）：
        //    保持生产 addr_policy (Some(is_public_ip))，仅将拨号目标指向 127.0.0.1。
        let rebind_executor = UnsubscribeExecutor::with_test_overrides(UnsubscribeTestOverrides {
            extra_root_ca_der: None,
            connect_host_override: Some("127.0.0.1".to_string()),
            addr_policy_override: None, // 强制使用生产 is_public_ip！
            timeout_override: Some(Duration::from_secs(5)),
        });
        let err = rebind_executor
            .execute_one_click(
                UnsubscribeKey::new("acc", "INBOX", "2"),
                &format!("https://rebind.example.com:{}/unsub", addr.port()),
                None,
            )
            .await
            .expect_err("connect-time addr_policy must block loopback before TCP connect");
        assert_eq!(err, UnsubscribeError::ssrf_blocked());

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            0,
            "ZERO TCP handshakes may reach loopback listener when SSRF policy blocks"
        );
        accept_task.abort();
    }

    #[tokio::test]
    async fn redirects_allow_up_to_two_same_site_307_308_and_reject_302_cross_site_downgrade_or_too_many_hops() {
        let tls = TestTlsMaterial::new(&[
            "unsub.example.com",
            "confirm.unsub.example.com",
            "example.com",
            "evil.other.org",
        ]);
        let port_cell = Arc::new(std::sync::atomic::AtomicU16::new(0));
        let port_for_handler = Arc::clone(&port_cell);
        let (addr, recorded, server_task) = spawn_https_server(tls.acceptor, move |req| {
            let port = port_for_handler.load(Ordering::SeqCst);
            let path = req
                .request_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("/");
            match path {
                "/hop1" => format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: https://confirm.unsub.example.com:{port}/hop2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .into_bytes(),
                "/hop2" => b"HTTP/1.1 308 Permanent Redirect\r\nLocation: /done\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                "/done" => b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                "/r302" => b"HTTP/1.1 302 Found\r\nLocation: /done\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                "/cross" => format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: https://evil.other.org:{port}/done\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .into_bytes(),
                "/downgrade" => format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://unsub.example.com:{port}/done\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .into_bytes(),
                "/ssrf-redirect" => format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: https://127.0.0.1:{port}/done\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .into_bytes(),
                "/loop1" => b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /loop2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                "/loop2" => b"HTTP/1.1 308 Permanent Redirect\r\nLocation: /loop3\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                "/loop3" => b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /done\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                "/err410" => b"HTTP/1.1 410 Gone\r\nContent-Length: 14\r\nConnection: close\r\n\r\nSECRET_RAW_ERR".to_vec(),
                _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            }
        })
        .await;
        port_cell.store(addr.port(), Ordering::SeqCst);

        let executor = UnsubscribeExecutor::with_test_overrides(UnsubscribeTestOverrides {
            extra_root_ca_der: Some(tls.ca_der),
            connect_host_override: Some("127.0.0.1".to_string()),
            addr_policy_override: Some(None),
            timeout_override: Some(Duration::from_secs(5)),
        });

        // 1. 2 跳同站 307 -> 308 -> 202 成功，每跳均保留 POST 与固定 body。
        let ok = executor
            .execute_one_click(
                UnsubscribeKey::new("acc", "INBOX", "ok"),
                &format!("https://unsub.example.com:{}/hop1", addr.port()),
                None,
            )
            .await
            .expect("2-hop same-site 307/308 should succeed");
        assert_eq!(ok.status, 202);
        assert_eq!(ok.target_host, "confirm.unsub.example.com");
        assert_eq!(ok.redirects, 2);
        {
            let reqs = recorded.lock().unwrap();
            assert_eq!(reqs.len(), 3);
            for req in reqs.iter() {
                assert!(req.request_line.starts_with("POST "));
                assert_eq!(req.body, "List-Unsubscribe=One-Click");
            }
        }

        // 2. 302 -> redirect_requires_browser
        let err = executor
            .execute_one_click(
                UnsubscribeKey::new("acc", "INBOX", "302"),
                &format!("https://unsub.example.com:{}/r302", addr.port()),
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err, UnsubscribeError::redirect_requires_browser());

        // 3. 跨站 307 -> redirect_requires_browser
        let err = executor
            .execute_one_click(
                UnsubscribeKey::new("acc", "INBOX", "cross"),
                &format!("https://unsub.example.com:{}/cross", addr.port()),
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err, UnsubscribeError::redirect_requires_browser());

        // 4. http:// 降级 -> redirect_requires_browser
        let err = executor
            .execute_one_click(
                UnsubscribeKey::new("acc", "INBOX", "downgrade"),
                &format!("https://unsub.example.com:{}/downgrade", addr.port()),
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err, UnsubscribeError::redirect_requires_browser());

        // 5. 超过 2 跳（第 3 次 307）-> redirect_requires_browser
        let err = executor
            .execute_one_click(
                UnsubscribeKey::new("acc", "INBOX", "too-many"),
                &format!("https://unsub.example.com:{}/loop1", addr.port()),
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err, UnsubscribeError::redirect_requires_browser());

        // 6. 重定向到内网 IP -> ssrf_blocked
        let err = executor
            .execute_one_click(
                UnsubscribeKey::new("acc", "INBOX", "ssrf-redir"),
                &format!("https://unsub.example.com:{}/ssrf-redirect", addr.port()),
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err, UnsubscribeError::ssrf_blocked());

        // 7. 410 非 2xx -> http_status(410)，绝不含远端响应体。
        let err = executor
            .execute_one_click(
                UnsubscribeKey::new("acc", "INBOX", "410"),
                &format!("https://unsub.example.com:{}/err410", addr.port()),
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err, UnsubscribeError::http_status(410));
        assert!(!err.to_string().contains("SECRET_RAW_ERR"));

        server_task.abort();
    }

    #[tokio::test]
    async fn concurrent_calls_for_same_message_coalesce_into_single_post() {
        let tls = TestTlsMaterial::new(&["unsub.example.com"]);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let acceptor = tls.acceptor.clone();

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                let hits = Arc::clone(&hits_clone);
                tokio::spawn(async move {
                    let Ok(mut stream) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    hits.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let executor = Arc::new(UnsubscribeExecutor::with_test_overrides(
            UnsubscribeTestOverrides {
                extra_root_ca_der: Some(tls.ca_der),
                connect_host_override: Some("127.0.0.1".to_string()),
                addr_policy_override: Some(None),
                timeout_override: Some(Duration::from_secs(5)),
            },
        ));
        let url = format!("https://unsub.example.com:{}/dedup", addr.port());
        let key = UnsubscribeKey::new("acc", "INBOX", "42");

        let (r1, r2, r3) = tokio::join!(
            executor.execute_one_click(key.clone(), &url, None),
            executor.execute_one_click(key.clone(), &url, None),
            executor.execute_one_click(key.clone(), &url, None),
        );

        assert_eq!(r1.unwrap().status, 200);
        assert_eq!(r2.unwrap().status, 200);
        assert_eq!(r3.unwrap().status, 200);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "concurrent calls for the same (account, folder, uid) must send exactly 1 POST"
        );

        server_task.abort();
    }

    #[test]
    fn build_unsubscribe_view_enforces_priority_one_click_then_https_then_mailto() {
        let one_click_target = UnsubscribeTarget {
            message_id: 1,
            https_url: "https://unsub.example.com/u/1".into(),
            mailto_uri: "mailto:leave@example.com?subject=Stop%20Now&body=Please%20remove".into(),
            one_click: true,
            unsubscribed_at: Some(1_700_000_001),
        };
        let view = build_unsubscribe_view(&one_click_target, Some(1_700_000_002)).unwrap();
        assert_eq!(view.kind, "one_click");
        assert_eq!(view.target_host, "unsub.example.com");
        assert_eq!(view.url.as_deref(), Some("https://unsub.example.com/u/1"));
        assert_eq!(
            view.mailto,
            Some(UnsubscribeMailtoView {
                to: "leave@example.com".into(),
                subject: Some("Stop Now".into()),
                body: Some("Please remove".into()),
            })
        );
        assert_eq!(view.unsubscribed_at, Some(1_700_000_001));
        assert_eq!(view.sender_unsubscribed_at, Some(1_700_000_002));

        let https_target = UnsubscribeTarget {
            one_click: false,
            ..one_click_target.clone()
        };
        let view = build_unsubscribe_view(&https_target, None).unwrap();
        assert_eq!(view.kind, "https");
        assert_eq!(view.target_host, "unsub.example.com");
        assert_eq!(view.url.as_deref(), Some("https://unsub.example.com/u/1"));

        let mailto_target = UnsubscribeTarget {
            message_id: 2,
            https_url: String::new(),
            mailto_uri: "mailto:unsub@news.example.org?subject=Unsub".into(),
            one_click: false,
            unsubscribed_at: None,
        };
        let view = build_unsubscribe_view(&mailto_target, None).unwrap();
        assert_eq!(view.kind, "mailto");
        assert_eq!(view.target_host, "news.example.org");
        assert_eq!(view.url, None);
        assert_eq!(
            view.mailto,
            Some(UnsubscribeMailtoView {
                to: "unsub@news.example.org".into(),
                subject: Some("Unsub".into()),
                body: None,
            })
        );
    }

    #[test]
    fn resolve_redirect_location_handles_relative_scheme_relative_and_dot_segments() {
        let base = parse_initial_https_url("https://unsub.example.com/a/b/c?x=1").unwrap();
        assert_eq!(
            resolve_redirect_location(&base, "/done?ok=1#frag").unwrap(),
            ParsedHttpsUrl {
                host: "unsub.example.com".into(),
                is_ipv6: false,
                port: 443,
                path_and_query: "/done?ok=1".into(),
            }
        );
        assert_eq!(
            resolve_redirect_location(&base, "?step=2#frag").unwrap().path_and_query,
            "/a/b/c?step=2"
        );
        assert_eq!(
            resolve_redirect_location(&base, "../confirm?y=2").unwrap().path_and_query,
            "/a/confirm?y=2"
        );
        assert_eq!(
            resolve_redirect_location(&base, "//sub.unsub.example.com/step2")
                .unwrap()
                .host,
            "sub.unsub.example.com"
        );
        assert_eq!(
            resolve_redirect_location(&base, "//evil.other.org/step2").unwrap_err(),
            UnsubscribeError::redirect_requires_browser()
        );
        assert_eq!(
            resolve_redirect_location(&base, "http://unsub.example.com/plain").unwrap_err(),
            UnsubscribeError::redirect_requires_browser()
        );
        assert_eq!(
            resolve_redirect_location(&base, "https://user:pass@unsub.example.com/step2")
                .unwrap_err(),
            UnsubscribeError::redirect_requires_browser()
        );
        assert_eq!(
            resolve_redirect_location(&base, "https://127.0.0.1/steal").unwrap_err(),
            UnsubscribeError::ssrf_blocked()
        );
    }

    #[tokio::test]
    async fn concurrency_semaphore_caps_parallel_posts_and_timeout_triggers_cleanly() {
        let tls = TestTlsMaterial::new(&["unsub.example.com"]);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let active_clone = Arc::clone(&active);
        let peak_clone = Arc::clone(&peak);
        let acceptor = tls.acceptor.clone();

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                let active = Arc::clone(&active_clone);
                let peak = Arc::clone(&peak_clone);
                tokio::spawn(async move {
                    let Ok(mut stream) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let executor = Arc::new(UnsubscribeExecutor::with_concurrency_and_overrides(
            2,
            UnsubscribeTestOverrides {
                extra_root_ca_der: Some(tls.ca_der.clone()),
                connect_host_override: Some("127.0.0.1".to_string()),
                addr_policy_override: Some(None),
                timeout_override: Some(Duration::from_secs(5)),
            },
        ));
        let url = format!("https://unsub.example.com:{}/u", addr.port());
        let (r1, r2, r3, r4) = tokio::join!(
            executor.execute_one_click(UnsubscribeKey::new("acc", "INBOX", "1"), &url, None),
            executor.execute_one_click(UnsubscribeKey::new("acc", "INBOX", "2"), &url, None),
            executor.execute_one_click(UnsubscribeKey::new("acc", "INBOX", "3"), &url, None),
            executor.execute_one_click(UnsubscribeKey::new("acc", "INBOX", "4"), &url, None),
        );
        assert!(r1.is_ok() && r2.is_ok() && r3.is_ok() && r4.is_ok());
        assert!(
            peak.load(Ordering::SeqCst) <= 2,
            "peak concurrency exceeded semaphore cap: {}",
            peak.load(Ordering::SeqCst)
        );

        // 超时预算：挂起连接应在 timeout_override 内返回 Timeout。
        let slow_executor = UnsubscribeExecutor::with_test_overrides(UnsubscribeTestOverrides {
            extra_root_ca_der: Some(tls.ca_der),
            connect_host_override: Some("127.0.0.1".to_string()),
            addr_policy_override: Some(None),
            timeout_override: Some(Duration::from_millis(20)),
        });
        let err = slow_executor
            .execute_one_click(UnsubscribeKey::new("acc", "INBOX", "slow"), &url, None)
            .await
            .unwrap_err();
        assert_eq!(err, UnsubscribeError::timeout());

        // 严格 TLS：未信任 CA 必须被拒绝（network_failed），绝不跳过证书校验。
        let untrusted_executor = UnsubscribeExecutor::with_test_overrides(UnsubscribeTestOverrides {
            extra_root_ca_der: None,
            connect_host_override: Some("127.0.0.1".to_string()),
            addr_policy_override: Some(None),
            timeout_override: Some(Duration::from_secs(5)),
        });
        let err = untrusted_executor
            .execute_one_click(UnsubscribeKey::new("acc", "INBOX", "tls"), &url, None)
            .await
            .unwrap_err();
        assert_eq!(err, UnsubscribeError::network_failed());

        server_task.abort();
    }
}
