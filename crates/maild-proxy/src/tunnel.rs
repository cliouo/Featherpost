//! Tunnel stream and connector supporting Direct TCP, HTTP CONNECT, HTTPS CONNECT (TLS to proxy),
//! SOCKS5 (local DNS), and SOCKS5h (remote DNS) with RFC 1928 & RFC 1929 authentication.

use std::fmt;
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use base64::Engine as _;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};
use tokio::net::TcpStream;
use zeroize::Zeroizing;

use crate::bypass::is_loopback_host;
use crate::model::{
    format_host_port, normalize_host, ProxyConfig, ProxyEndpoint, ProxyError, ProxyProtocol,
    ProxyTarget, ResolvedRoute, SystemProxySnapshot,
};
use crate::resolve::{resolve_route_with_options, ResolveOptions};
use crate::routing::{ProxyContext, ProxyContextDefaults, ProxyDecision, ProxyPurpose, ProxyResolver};

/// Maximum HTTP CONNECT response header size (8 KiB).
pub const MAX_HTTP_CONNECT_HEADER_BYTES: usize = 8 * 1024;

#[cfg(unix)]
const TCP_KEEPALIVE_IDLE_SECS: libc::c_int = 120;

/// Underlying stream returned by [`ProxyConnector::connect`].
pub enum ProxyStream {
    Direct(TcpStream),
    Tls(Box<tokio_native_tls::TlsStream<TcpStream>>),
}

impl fmt::Debug for ProxyStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Direct(_) => f.write_str("ProxyStream::Direct(..)"),
            Self::Tls(_) => f.write_str("ProxyStream::Tls(..)"),
        }
    }
}

impl AsyncRead for ProxyStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Direct(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ProxyStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Self::Direct(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Direct(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Direct(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

/// Connection timeout, socket tuning, and optional connect-time IP policy options.
#[derive(Clone, Copy)]
pub struct ConnectOptions {
    pub connect_per_addr: Duration,
    pub connect_total: Duration,
    pub proxy_handshake: Duration,
    pub tcp_nodelay: bool,
    pub tcp_keepalive: bool,
    /// Optional connect-time target IP policy (for example [`crate::ssrf::is_public_ip`]).
    ///
    /// Enforcement semantics by route:
    /// - **Direct TCP**: applied to the target IP literal or EVERY resolved `SocketAddr::ip()`
    ///   from a single DNS lookup immediately before opening any socket (zero double-lookup
    ///   TOCTOU). Empty resolution or any rejected IP fails with
    ///   [`crate::model::ProxyErrorKind::AddressBlocked`].
    /// - **SOCKS5 (local DNS)**: applied to the target IP literal or EVERY locally resolved IP
    ///   before dialing the proxy or sending SOCKS5 CONNECT (zero double-lookup TOCTOU). Never
    ///   applied to the proxy server's own address.
    /// - **HTTP / HTTPS CONNECT & SOCKS5h (remote DNS)**: DNS resolution happens remotely on
    ///   the user's configured proxy, so `addr_policy` validates the target when `target.host`
    ///   is already an IP literal and otherwise delegates remote DNS SSRF policy to the user's
    ///   proxy.
    pub addr_policy: Option<fn(&IpAddr) -> bool>,
}

impl fmt::Debug for ConnectOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectOptions")
            .field("connect_per_addr", &self.connect_per_addr)
            .field("connect_total", &self.connect_total)
            .field("proxy_handshake", &self.proxy_handshake)
            .field("tcp_nodelay", &self.tcp_nodelay)
            .field("tcp_keepalive", &self.tcp_keepalive)
            .field("has_addr_policy", &self.addr_policy.is_some())
            .finish()
    }
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            connect_per_addr: Duration::from_secs(10),
            connect_total: Duration::from_secs(20),
            proxy_handshake: Duration::from_secs(15),
            tcp_nodelay: true,
            tcp_keepalive: false,
            addr_policy: None,
        }
    }
}

impl ConnectOptions {
    /// Short budget suitable for `testProxy` diagnostics.
    pub fn test_default() -> Self {
        Self {
            connect_per_addr: Duration::from_secs(5),
            connect_total: Duration::from_secs(10),
            proxy_handshake: Duration::from_secs(10),
            tcp_nodelay: true,
            tcp_keepalive: false,
            addr_policy: None,
        }
    }

    /// Attach a connect-time target IP policy (for example [`crate::ssrf::is_public_ip`]).
    pub fn with_addr_policy(mut self, policy: fn(&IpAddr) -> bool) -> Self {
        self.addr_policy = Some(policy);
        self
    }
}

/// Snapshot-backed proxy connector for TCP-based mail protocols (IMAP, SMTP, Probe, Autodiscover).
#[derive(Clone)]
pub struct ProxyConnector {
    config: ProxyConfig,
    system: SystemProxySnapshot,
    resolver: Option<Arc<dyn ProxyResolver>>,
    context_defaults: ProxyContextDefaults,
    resolve_options: ResolveOptions,
    #[cfg(any(test, debug_assertions))]
    accept_invalid_proxy_certs: bool,
}

impl fmt::Debug for ProxyConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyConnector")
            .field("config", &self.config)
            .field("system", &self.system)
            .field("has_resolver", &self.resolver.is_some())
            .field("context_defaults", &self.context_defaults)
            .field("resolve_options", &self.resolve_options)
            .finish()
    }
}

impl ProxyConnector {
    pub fn new(config: ProxyConfig, system: SystemProxySnapshot) -> Self {
        Self {
            config,
            system,
            resolver: None,
            context_defaults: ProxyContextDefaults::default(),
            resolve_options: ResolveOptions::default(),
            #[cfg(any(test, debug_assertions))]
            accept_invalid_proxy_certs: false,
        }
    }

    /// Always-direct connector (used when no ProxyService is mounted, e.g. isolated unit tests).
    pub fn direct_only() -> Self {
        Self::new(
            ProxyConfig {
                mode: crate::model::ProxyMode::Direct,
                custom: None,
            },
            SystemProxySnapshot::default(),
        )
    }

    /// Attach a [`ProxyResolver`] evaluated before global config + system proxy fallback.
    pub fn with_resolver(mut self, resolver: Arc<dyn ProxyResolver>) -> Self {
        self.resolver = Some(resolver);
        self
    }

    /// Attach optional [`ProxyResolver`].
    pub fn with_optional_resolver(mut self, resolver: Option<Arc<dyn ProxyResolver>>) -> Self {
        self.resolver = resolver;
        self
    }

    /// Attach default [`ProxyContext`] metadata applied to calls on this connector.
    pub fn with_context_defaults(mut self, defaults: ProxyContextDefaults) -> Self {
        self.context_defaults = defaults;
        self
    }

    pub fn with_purpose(mut self, purpose: ProxyPurpose) -> Self {
        self.context_defaults.purpose = purpose;
        self
    }

    pub fn with_plugin_id(mut self, plugin_id: impl Into<String>) -> Self {
        self.context_defaults.plugin_id = Some(plugin_id.into());
        self
    }

    pub fn with_account_id(mut self, account_id: impl Into<String>) -> Self {
        self.context_defaults.account_id = Some(account_id.into());
        self
    }

    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.context_defaults.tags.push(tag.into());
        self
    }

    #[cfg(any(test, debug_assertions))]
    pub fn with_allow_loopback_proxy(mut self, allow: bool) -> Self {
        self.resolve_options.allow_loopback_proxy = allow;
        self
    }

    #[cfg(any(test, debug_assertions))]
    pub fn with_accept_invalid_proxy_certs(mut self, accept: bool) -> Self {
        self.accept_invalid_proxy_certs = accept;
        self
    }

    fn allow_loopback(&self) -> bool {
        #[cfg(any(test, debug_assertions))]
        {
            self.resolve_options.allow_loopback_proxy
        }
        #[cfg(not(any(test, debug_assertions)))]
        {
            false
        }
    }

    pub fn resolve(&self, target: &ProxyTarget) -> ResolvedRoute {
        let ctx = self.context_defaults.build_context(target.clone());
        self.resolve_context(&ctx)
    }

    /// Resolve the effective route for a rich [`ProxyContext`].
    ///
    /// Precedence:
    /// 1. Mandatory loopback bypass (unless opted out in test/debug).
    /// 2. Attached [`ProxyResolver`] (if any); first non-[`ProxyDecision::Inherit`] wins.
    /// 3. Global [`ProxyConfig`] + [`SystemProxySnapshot`] fallback.
    pub fn resolve_context(&self, ctx: &ProxyContext) -> ResolvedRoute {
        if !self.allow_loopback() && is_loopback_host(&ctx.target.host) {
            return ResolvedRoute::Direct;
        }
        if let Some(resolver) = &self.resolver {
            let effective = self.context_defaults.apply_to(ctx);
            match resolver.resolve(&effective) {
                ProxyDecision::Direct => return ResolvedRoute::Direct,
                ProxyDecision::Use(ep) => return ResolvedRoute::Proxy(ep),
                ProxyDecision::Inherit => {}
            }
        }
        resolve_route_with_options(&self.config, &self.system, &ctx.target, self.resolve_options)
    }

    /// Establish a direct or proxied stream to `target`.
    pub async fn connect(
        &self,
        target: &ProxyTarget,
        opts: ConnectOptions,
    ) -> Result<(ProxyStream, ResolvedRoute), ProxyError> {
        let ctx = self.context_defaults.build_context(target.clone());
        self.connect_context(&ctx, opts).await
    }

    /// Establish a direct or proxied stream using full [`ProxyContext`] routing metadata.
    pub async fn connect_context(
        &self,
        ctx: &ProxyContext,
        opts: ConnectOptions,
    ) -> Result<(ProxyStream, ResolvedRoute), ProxyError> {
        let route = self.resolve_context(ctx);
        let target = &ctx.target;
        let stream = match &route {
            ResolvedRoute::Direct => {
                let tcp = connect_tcp_addrs(&target.host, target.port, opts, false).await?;
                ProxyStream::Direct(tcp)
            }
            ResolvedRoute::Proxy(endpoint) => {
                let accept_invalid = {
                    #[cfg(any(test, debug_assertions))]
                    {
                        self.accept_invalid_proxy_certs
                    }
                    #[cfg(not(any(test, debug_assertions)))]
                    {
                        false
                    }
                };
                connect_via_endpoint(endpoint, target, opts, accept_invalid).await?
            }
        };
        Ok((stream, route))
    }
}

/// Connect through a specific [`ProxyEndpoint`] to `target`.
///
/// When [`ConnectOptions::addr_policy`] is set:
/// - If `target.host` is already an IP literal, it is validated immediately before dialing the
///   proxy (covering HTTP/HTTPS CONNECT, SOCKS5, and SOCKS5h).
/// - For [`ProxyProtocol::Socks5`] (local DNS), `target.host` is resolved locally ONCE and every
///   resolved IP is validated against `addr_policy` before dialing the proxy; the validated IP is
///   then forwarded directly into the SOCKS5 CONNECT frame without re-resolving.
/// - For [`ProxyProtocol::Http`], [`ProxyProtocol::Https`], and [`ProxyProtocol::Socks5h`], DNS
///   resolution happens remotely on the user's configured proxy, so non-literal hostnames delegate
///   remote DNS SSRF enforcement to that proxy.
/// - `addr_policy` is never applied to `endpoint.host` (proxies commonly listen on loopback/LAN).
pub async fn connect_via_endpoint(
    endpoint: &ProxyEndpoint,
    target: &ProxyTarget,
    opts: ConnectOptions,
    accept_invalid_proxy_certs: bool,
) -> Result<ProxyStream, ProxyError> {
    let clean_target_host = normalize_host(&target.host).map_err(ProxyError::invalid_config)?;
    if target.port == 0 {
        return Err(ProxyError::invalid_config("目标端口不能为 0"));
    }
    let clean_target = ProxyTarget {
        host: clean_target_host,
        port: target.port,
        scheme: target.scheme,
    };

    // Enforce `addr_policy` immediately when target is an IP literal (applies to all proxy
    // protocols before any socket is opened to the proxy server).
    let target_ip_literal = clean_target.host.parse::<IpAddr>().ok();
    if let (Some(policy), Some(ip)) = (opts.addr_policy, target_ip_literal) {
        if !policy(&ip) {
            return Err(ProxyError::address_blocked(
                "目标地址被安全策略拦截",
                Some(format!("地址 {ip} 不满足连接策略")),
            ));
        }
    }

    // For local-DNS SOCKS5 (`ProxyProtocol::Socks5`), resolve the target hostname ONCE here and
    // validate EVERY resolved IP against `addr_policy` before opening the proxy TCP connection.
    let resolved_socks5_ip = if endpoint.protocol == ProxyProtocol::Socks5 {
        if let Some(ip) = target_ip_literal {
            Some(ip)
        } else {
            let addrs: Vec<std::net::SocketAddr> = match tokio::time::timeout(
                opts.connect_total,
                tokio::net::lookup_host((clean_target.host.as_str(), clean_target.port)),
            )
            .await
            {
                Ok(Ok(iter)) => iter.collect(),
                Ok(Err(error)) => {
                    return Err(ProxyError::tunnel_failed(
                        None,
                        None,
                        "SOCKS5 本地 DNS 解析失败",
                        Some(error.to_string()),
                    ));
                }
                Err(_) => {
                    return Err(ProxyError::proxy_timeout("SOCKS5 本地 DNS 解析超时"));
                }
            };
            if let Some(policy) = opts.addr_policy {
                if addrs.is_empty() {
                    return Err(ProxyError::address_blocked(
                        "目标地址被安全策略拦截",
                        Some("SOCKS5 本地 DNS 未返回任何可用地址".to_string()),
                    ));
                }
                if let Some(blocked) = addrs.iter().find(|addr| !policy(&addr.ip())) {
                    return Err(ProxyError::address_blocked(
                        "目标地址被安全策略拦截",
                        Some(format!("地址 {} 不满足连接策略", blocked.ip())),
                    ));
                }
            }
            let first = addrs.first().ok_or_else(|| {
                ProxyError::tunnel_failed(None, None, "SOCKS5 本地 DNS 无可用地址", None)
            })?;
            Some(first.ip())
        }
    } else {
        None
    };

    let tcp = connect_tcp_addrs(&endpoint.host, endpoint.port, opts, true).await?;
    let handshake_budget = opts.proxy_handshake;

    match endpoint.protocol {
        ProxyProtocol::Http => {
            let mut tcp = tcp;
            tokio::time::timeout(
                handshake_budget,
                http_connect_handshake(&mut tcp, endpoint, &clean_target),
            )
            .await
            .map_err(|_| ProxyError::proxy_timeout("HTTP 代理 CONNECT 握手超时"))??;
            Ok(ProxyStream::Direct(tcp))
        }
        ProxyProtocol::Https => {
            let mut builder = native_tls::TlsConnector::builder();
            #[cfg(any(test, debug_assertions))]
            if accept_invalid_proxy_certs {
                builder.danger_accept_invalid_certs(true);
            }
            #[cfg(not(any(test, debug_assertions)))]
            let _ = accept_invalid_proxy_certs;
            let ntls = builder.build().map_err(|e| {
                ProxyError::proxy_connect_failed("构建 HTTPS 代理 TLS 连接器失败", Some(e.to_string()))
            })?;
            let tls_connector = tokio_native_tls::TlsConnector::from(ntls);

            let deadline = tokio::time::Instant::now() + handshake_budget;
            let mut tls_stream = tokio::time::timeout_at(
                deadline,
                tls_connector.connect(&endpoint.host, tcp),
            )
            .await
            .map_err(|_| ProxyError::proxy_timeout("HTTPS 代理 TLS 握手超时"))?
            .map_err(|e| {
                ProxyError::proxy_connect_failed("HTTPS 代理 TLS 握手失败", Some(e.to_string()))
            })?;

            tokio::time::timeout_at(
                deadline,
                http_connect_handshake(&mut tls_stream, endpoint, &clean_target),
            )
            .await
            .map_err(|_| ProxyError::proxy_timeout("HTTPS 代理 CONNECT 握手超时"))??;
            Ok(ProxyStream::Tls(Box::new(tls_stream)))
        }
        ProxyProtocol::Socks5 | ProxyProtocol::Socks5h => {
            let mut tcp = tcp;
            let remote_dns = endpoint.protocol == ProxyProtocol::Socks5h;
            tokio::time::timeout(
                handshake_budget,
                socks5_handshake(
                    &mut tcp,
                    endpoint,
                    &clean_target,
                    remote_dns,
                    resolved_socks5_ip,
                ),
            )
            .await
            .map_err(|_| ProxyError::proxy_timeout("SOCKS5 代理握手超时"))??;
            Ok(ProxyStream::Direct(tcp))
        }
    }
}

async fn connect_tcp_addrs(
    host: &str,
    port: u16,
    opts: ConnectOptions,
    is_proxy: bool,
) -> Result<TcpStream, ProxyError> {
    let deadline = tokio::time::Instant::now() + opts.connect_total;
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let addrs: Vec<std::net::SocketAddr> = if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        vec![std::net::SocketAddr::new(ip, port)]
    } else {
        match tokio::time::timeout(
            opts.connect_total,
            tokio::net::lookup_host((unbracketed, port)),
        )
        .await
        {
            Ok(Ok(iter)) => iter.collect(),
            Ok(Err(error)) => {
                return Err(if is_proxy {
                    ProxyError::proxy_connect_failed(
                        "代理服务器 DNS 解析失败",
                        Some(error.to_string()),
                    )
                } else {
                    ProxyError::direct_failed("DNS 解析失败", Some(error.to_string()))
                });
            }
            Err(_) => {
                return Err(if is_proxy {
                    ProxyError::proxy_timeout("代理服务器 DNS 解析超时")
                } else {
                    ProxyError::direct_timeout("DNS 解析超时")
                });
            }
        }
    };

    // Enforce target `addr_policy` on direct connections against EVERY resolved IP from the
    // single lookup above (zero double-lookup TOCTOU). Never applied to proxy endpoints.
    if !is_proxy {
        if let Some(policy) = opts.addr_policy {
            if addrs.is_empty() {
                return Err(ProxyError::address_blocked(
                    "目标地址被安全策略拦截",
                    Some("DNS 解析未返回任何可用地址".to_string()),
                ));
            }
            if let Some(blocked) = addrs.iter().find(|addr| !policy(&addr.ip())) {
                return Err(ProxyError::address_blocked(
                    "目标地址被安全策略拦截",
                    Some(format!("地址 {} 不满足连接策略", blocked.ip())),
                ));
            }
        }
    }

    if addrs.is_empty() {
        return Err(if is_proxy {
            ProxyError::proxy_connect_failed("代理服务器无可用地址", None)
        } else {
            ProxyError::direct_failed("没有可用地址", None)
        });
    }

    let mut last_error = if is_proxy {
        ProxyError::proxy_connect_failed("无法连接代理服务器", None)
    } else {
        ProxyError::direct_failed("连接失败", None)
    };

    for addr in addrs {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            last_error = if is_proxy {
                ProxyError::proxy_timeout("连接代理服务器超时")
            } else {
                ProxyError::direct_timeout("连接超时")
            };
            break;
        }
        match tokio::time::timeout(opts.connect_per_addr.min(remaining), TcpStream::connect(addr))
            .await
        {
            Ok(Ok(stream)) => {
                tune_tcp_stream(&stream, opts);
                return Ok(stream);
            }
            Ok(Err(error)) => {
                last_error = if is_proxy {
                    ProxyError::proxy_connect_failed("无法连接代理服务器", Some(error.to_string()))
                } else {
                    ProxyError::direct_failed("连接失败", Some(error.to_string()))
                };
            }
            Err(_) => {
                last_error = if is_proxy {
                    ProxyError::proxy_timeout("连接代理服务器超时")
                } else {
                    ProxyError::direct_timeout(format!("{addr} 连接超时"))
                };
            }
        }
    }
    Err(last_error)
}

fn tune_tcp_stream(stream: &TcpStream, opts: ConnectOptions) {
    if opts.tcp_nodelay {
        let _ = stream.set_nodelay(true);
    }
    #[cfg(unix)]
    if opts.tcp_keepalive {
        use std::os::fd::AsRawFd;
        let fd = stream.as_raw_fd();
        let set = |level: libc::c_int, name: libc::c_int, value: libc::c_int| {
            // SAFETY: fd is valid for the lifetime of `stream`; `value` is a stack `c_int`.
            unsafe {
                libc::setsockopt(
                    fd,
                    level,
                    name,
                    &value as *const libc::c_int as *const libc::c_void,
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                );
            }
        };
        set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1);
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        set(libc::IPPROTO_TCP, libc::TCP_KEEPALIVE, TCP_KEEPALIVE_IDLE_SECS);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        set(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, TCP_KEEPALIVE_IDLE_SECS);
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "linux",
            target_os = "android"
        ))]
        {
            set(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 30);
            set(libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 4);
        }
    }
}

/// HTTP CONNECT handshake over any stream (plain TCP or TLS).
///
/// Guards against CRLF/whitespace injection and reads response headers byte-by-byte up to
/// `\r\n\r\n` (capped at 8 KiB) with zero `BufReader` over-read.
///
/// Note on [`ConnectOptions::addr_policy`]: HTTP/HTTPS CONNECT sends the authority string directly
/// to the proxy so DNS resolution happens remotely on the user's configured proxy. IP literals are
/// checked against `addr_policy` in [`connect_via_endpoint`] before dialing the proxy; non-literal
/// hostnames delegate remote DNS SSRF policy to the user's proxy.
async fn http_connect_handshake<S>(
    stream: &mut S,
    endpoint: &ProxyEndpoint,
    target: &ProxyTarget,
) -> Result<(), ProxyError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // Defense-in-depth injection check before writing HTTP request line.
    if target.host.is_empty()
        || target
            .host
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(ProxyError::invalid_config("目标主机名包含非法字符"));
    }
    let authority = format_host_port(&target.host, target.port);
    let mut request = Zeroizing::new(format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: Keep-Alive\r\n"
    ));

    let user = endpoint.username.as_deref().unwrap_or("");
    let pass = endpoint.password.as_deref().unwrap_or("");
    if !user.is_empty() || !pass.is_empty() {
        if user.chars().any(char::is_control)
            || user.contains(':')
            || pass.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
        {
            return Err(ProxyError::invalid_config("代理认证凭据包含非法字符"));
        }
        let raw_creds = Zeroizing::new(format!("{user}:{pass}"));
        let encoded = Zeroizing::new(
            base64::engine::general_purpose::STANDARD.encode(raw_creds.as_bytes()),
        );
        request.push_str("Proxy-Authorization: Basic ");
        request.push_str(encoded.as_str());
        request.push_str("\r\n");
    }
    request.push_str("\r\n");

    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|e| ProxyError::proxy_connect_failed("发送 HTTP CONNECT 请求失败", Some(e.to_string())))?;
    stream
        .flush()
        .await
        .map_err(|e| ProxyError::proxy_connect_failed("刷新 HTTP CONNECT 请求失败", Some(e.to_string())))?;
    drop(request);

    // Byte-by-byte read until `\r\n\r\n` so zero target payload bytes are over-read.
    let mut header_bytes = Vec::with_capacity(128);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await.map_err(|e| {
            ProxyError::tunnel_failed(None, None, "读取 HTTP CONNECT 响应失败", Some(e.to_string()))
        })?;
        if n == 0 {
            return Err(ProxyError::tunnel_failed(
                None,
                None,
                "代理在 HTTP CONNECT 响应结束前关闭连接",
                None,
            ));
        }
        if header_bytes.len() >= MAX_HTTP_CONNECT_HEADER_BYTES {
            return Err(ProxyError::tunnel_failed(
                None,
                None,
                "HTTP CONNECT 响应头超过 8 KiB 上限",
                None,
            ));
        }
        header_bytes.push(byte[0]);
        if header_bytes.ends_with(b"\r\n\r\n") {
            break;
        }
    }

    let status_line_end = header_bytes
        .windows(2)
        .position(|w| w == b"\r\n")
        .unwrap_or(header_bytes.len());
    let status_line = std::str::from_utf8(&header_bytes[..status_line_end]).map_err(|_| {
        ProxyError::tunnel_failed(None, None, "HTTP CONNECT 状态行不是有效的 UTF-8", None)
    })?;

    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    let code_str = parts.next().unwrap_or("");
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(ProxyError::tunnel_failed(
            None,
            None,
            "HTTP CONNECT 响应协议无效",
            None,
        ));
    }
    let code: u16 = code_str.parse().map_err(|_| {
        ProxyError::tunnel_failed(None, None, "HTTP CONNECT 状态码无效", None)
    })?;

    match code {
        200..=299 => Ok(()),
        407 => Err(ProxyError::auth_required(
            Some(407),
            "代理要求身份认证（HTTP 407）",
        )),
        _ => Err(ProxyError::tunnel_failed(
            Some(code),
            None,
            format!("HTTP CONNECT 隧道被拒绝（HTTP {code}）"),
            None,
        )),
    }
}

/// SOCKS5 (RFC 1928) + Username/Password auth (RFC 1929).
///
/// For local-DNS `socks5` (`remote_dns == false`), `resolved_local_ip` carries the pre-resolved
/// (and `addr_policy`-validated) IP address from [`connect_via_endpoint`] so DNS is never looked
/// up twice. For remote-DNS `socks5h` (`remote_dns == true`), hostnames are transmitted verbatim
/// (`ATYP = 0x03`) so DNS resolution happens remotely on the user's configured proxy.
async fn socks5_handshake<S>(
    stream: &mut S,
    endpoint: &ProxyEndpoint,
    target: &ProxyTarget,
    remote_dns: bool,
    resolved_local_ip: Option<IpAddr>,
) -> Result<(), ProxyError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let user = endpoint.username.as_deref().unwrap_or("");
    let pass = endpoint.password.as_deref().unwrap_or("");
    let has_auth = !user.is_empty() || !pass.is_empty();

    // 1. Greeting: version 5 + offered methods.
    if has_auth {
        if user.len() > 255 || pass.len() > 255 {
            return Err(ProxyError::invalid_config(
                "SOCKS5 认证用户名或密码超过 255 字节上限",
            ));
        }
        stream
            .write_all(&[0x05, 0x02, 0x00, 0x02])
            .await
            .map_err(|e| ProxyError::proxy_connect_failed("发送 SOCKS5 握手失败", Some(e.to_string())))?;
    } else {
        stream
            .write_all(&[0x05, 0x01, 0x00])
            .await
            .map_err(|e| ProxyError::proxy_connect_failed("发送 SOCKS5 握手失败", Some(e.to_string())))?;
    }
    stream
        .flush()
        .await
        .map_err(|e| ProxyError::proxy_connect_failed("刷新 SOCKS5 握手失败", Some(e.to_string())))?;

    let mut method_reply = [0u8; 2];
    stream.read_exact(&mut method_reply).await.map_err(|e| {
        ProxyError::tunnel_failed(None, None, "读取 SOCKS5 认证协商失败", Some(e.to_string()))
    })?;
    if method_reply[0] != 0x05 {
        return Err(ProxyError::tunnel_failed(
            None,
            None,
            format!("SOCKS5 协议版本无效（0x{:02x}）", method_reply[0]),
            None,
        ));
    }

    match method_reply[1] {
        0x00 => {}
        0x02 => {
            if !has_auth {
                return Err(ProxyError::auth_required(
                    None,
                    "SOCKS5 代理要求用户名和密码认证",
                ));
            }
            // RFC 1929: VER(1) ULEN(1) UNAME PLEN(1) PASSWD
            let mut auth_req = Zeroizing::new(Vec::with_capacity(3 + user.len() + pass.len()));
            auth_req.push(0x01);
            auth_req.push(user.len() as u8);
            auth_req.extend_from_slice(user.as_bytes());
            auth_req.push(pass.len() as u8);
            auth_req.extend_from_slice(pass.as_bytes());
            stream.write_all(&auth_req).await.map_err(|e| {
                ProxyError::proxy_connect_failed("发送 SOCKS5 认证请求失败", Some(e.to_string()))
            })?;
            stream.flush().await.map_err(|e| {
                ProxyError::proxy_connect_failed("刷新 SOCKS5 认证请求失败", Some(e.to_string()))
            })?;
            drop(auth_req);

            let mut auth_reply = [0u8; 2];
            stream.read_exact(&mut auth_reply).await.map_err(|e| {
                ProxyError::tunnel_failed(None, None, "读取 SOCKS5 认证响应失败", Some(e.to_string()))
            })?;
            if auth_reply[0] != 0x01 || auth_reply[1] != 0x00 {
                return Err(ProxyError::auth_required(
                    None,
                    "SOCKS5 代理拒绝了用户名或密码",
                ));
            }
        }
        0xFF => {
            return Err(ProxyError::auth_required(
                None,
                "SOCKS5 代理没有可接受的认证方式（可能需要用户名和密码）",
            ));
        }
        other => {
            return Err(ProxyError::auth_required(
                None,
                format!("SOCKS5 代理选择了不支持的认证方式（0x{other:02x}）"),
            ));
        }
    }

    // 2. CONNECT request: VER(5) CMD(1=CONNECT) RSV(0) ATYP DST.ADDR DST.PORT
    let mut req = Vec::with_capacity(7 + target.host.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00]);
    if let Ok(ip) = target.host.parse::<IpAddr>() {
        push_socks5_ip(&mut req, ip);
    } else if remote_dns {
        if target.host.len() > 255 {
            return Err(ProxyError::invalid_config("SOCKS5h 目标域名超过 255 字节"));
        }
        req.push(0x03);
        req.push(target.host.len() as u8);
        req.extend_from_slice(target.host.as_bytes());
    } else {
        // Local DNS resolution for `socks5` (non-`h`) already completed and passed `addr_policy`
        // in `connect_via_endpoint`; reuse that exact IP with zero second lookup.
        let ip = resolved_local_ip.ok_or_else(|| {
            ProxyError::tunnel_failed(None, None, "SOCKS5 本地 DNS 无可用地址", None)
        })?;
        push_socks5_ip(&mut req, ip);
    }
    req.extend_from_slice(&target.port.to_be_bytes());

    stream
        .write_all(&req)
        .await
        .map_err(|e| ProxyError::tunnel_failed(None, None, "发送 SOCKS5 CONNECT 失败", Some(e.to_string())))?;
    stream
        .flush()
        .await
        .map_err(|e| ProxyError::tunnel_failed(None, None, "刷新 SOCKS5 CONNECT 失败", Some(e.to_string())))?;

    // 3. CONNECT reply: VER(5) REP RSV ATYP BND.ADDR BND.PORT
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).await.map_err(|e| {
        ProxyError::tunnel_failed(None, None, "读取 SOCKS5 CONNECT 响应失败", Some(e.to_string()))
    })?;
    if header[0] != 0x05 {
        return Err(ProxyError::tunnel_failed(
            None,
            None,
            format!("SOCKS5 响应版本无效（0x{:02x}）", header[0]),
            None,
        ));
    }
    let rep = header[1];
    let atyp = header[3];

    // Drain BND.ADDR + BND.PORT completely before returning so no trailing protocol bytes remain.
    match atyp {
        0x01 => {
            let mut rest = [0u8; 6];
            stream.read_exact(&mut rest).await.map_err(|e| {
                ProxyError::tunnel_failed(None, Some(rep), "读取 SOCKS5 IPv4 绑定地址失败", Some(e.to_string()))
            })?;
        }
        0x04 => {
            let mut rest = [0u8; 18];
            stream.read_exact(&mut rest).await.map_err(|e| {
                ProxyError::tunnel_failed(None, Some(rep), "读取 SOCKS5 IPv6 绑定地址失败", Some(e.to_string()))
            })?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await.map_err(|e| {
                ProxyError::tunnel_failed(None, Some(rep), "读取 SOCKS5 域名绑定长度失败", Some(e.to_string()))
            })?;
            let mut rest = vec![0u8; len[0] as usize + 2];
            stream.read_exact(&mut rest).await.map_err(|e| {
                ProxyError::tunnel_failed(None, Some(rep), "读取 SOCKS5 域名绑定地址失败", Some(e.to_string()))
            })?;
        }
        other => {
            return Err(ProxyError::tunnel_failed(
                None,
                Some(rep),
                format!("SOCKS5 响应包含未知地址类型（0x{other:02x}）"),
                None,
            ));
        }
    }

    if rep == 0x00 {
        return Ok(());
    }
    Err(ProxyError::tunnel_failed(
        None,
        Some(rep),
        format!("SOCKS5 连接目标失败: {}", socks5_rep_description(rep)),
        None,
    ))
}

fn push_socks5_ip(buf: &mut Vec<u8>, ip: IpAddr) {
    match ip {
        IpAddr::V4(v4) => {
            buf.push(0x01);
            buf.extend_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            buf.push(0x04);
            buf.extend_from_slice(&v6.octets());
        }
    }
}

fn socks5_rep_description(rep: u8) -> &'static str {
    match rep {
        0x01 => "general SOCKS server failure (0x01)",
        0x02 => "connection not allowed by ruleset (0x02)",
        0x03 => "network unreachable (0x03)",
        0x04 => "host unreachable (0x04)",
        0x05 => "connection refused (0x05)",
        0x06 => "TTL expired (0x06)",
        0x07 => "command not supported (0x07)",
        0x08 => "address type not supported (0x08)",
        _ => "unknown SOCKS5 error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ProxyErrorKind, TargetScheme};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn http_connect_does_not_overread_trailing_banner() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = vec![0u8; 512];
            let n = sock.read(&mut req).await.unwrap();
            let text = std::str::from_utf8(&req[..n]).unwrap();
            assert!(text.starts_with("CONNECT imap.example.com:993 HTTP/1.1\r\n"));
            assert!(text.contains("Proxy-Authorization: Basic YWxpY2U6c2VjcmV0\r\n"));
            // Send HTTP 200 header + immediate target banner in the same write!
            sock.write_all(b"HTTP/1.1 200 Connection Established\r\nX-Test: ok\r\n\r\n* OK IMAP READY\r\n")
                .await
                .unwrap();
        });

        let ep = ProxyEndpoint {
            protocol: ProxyProtocol::Http,
            host: "127.0.0.1".into(),
            port: addr.port(),
            username: Some("alice".into()),
            password: Some("secret".into()),
        };
        let target = ProxyTarget::new("imap.example.com", 993, TargetScheme::Imaps);
        let mut stream = connect_via_endpoint(&ep, &target, ConnectOptions::test_default(), false)
            .await
            .unwrap();
        let mut banner = [0u8; 17];
        stream.read_exact(&mut banner).await.unwrap();
        assert_eq!(&banner, b"* OK IMAP READY\r\n");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn http_connect_maps_407_and_rejects_oversized_headers_and_injection() {
        // CRLF injection guard
        let ep = ProxyEndpoint {
            protocol: ProxyProtocol::Http,
            host: "127.0.0.1".into(),
            port: 1,
            username: None,
            password: None,
        };
        let injected = ProxyTarget::new("evil.com\r\nX-Evil: 1", 993, TargetScheme::Imaps);
        let err = connect_via_endpoint(&ep, &injected, ConnectOptions::test_default(), false)
            .await
            .unwrap_err();
        assert_eq!(err.kind, ProxyErrorKind::InvalidConfig);

        // 407 -> AuthRequired
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let _ = sock.read(&mut buf).await;
            sock.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                .await
                .unwrap();
        });
        let ep407 = ProxyEndpoint {
            protocol: ProxyProtocol::Http,
            host: "127.0.0.1".into(),
            port: addr.port(),
            username: None,
            password: None,
        };
        let err = connect_via_endpoint(
            &ep407,
            &ProxyTarget::new("imap.example.com", 993, TargetScheme::Imaps),
            ConnectOptions::test_default(),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, ProxyErrorKind::AuthRequired);
        assert_eq!(err.status_code, Some(407));
        server.await.unwrap();

        // > 8 KiB response headers rejected
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let _ = sock.read(&mut buf).await;
            let mut big = b"HTTP/1.1 200 OK\r\nX-Pad: ".to_vec();
            big.extend(std::iter::repeat_n(b'A', MAX_HTTP_CONNECT_HEADER_BYTES + 64));
            big.extend_from_slice(b"\r\n\r\n");
            let _ = sock.write_all(&big).await;
        });
        let ep_big = ProxyEndpoint {
            protocol: ProxyProtocol::Http,
            host: "127.0.0.1".into(),
            port: addr.port(),
            username: None,
            password: None,
        };
        let err = connect_via_endpoint(
            &ep_big,
            &ProxyTarget::new("imap.example.com", 993, TargetScheme::Imaps),
            ConnectOptions::test_default(),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, ProxyErrorKind::TunnelFailed);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn socks5h_with_rfc1929_auth_and_domain_bnd_addr() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut greet = [0u8; 4];
            sock.read_exact(&mut greet).await.unwrap();
            assert_eq!(greet, [0x05, 0x02, 0x00, 0x02]);
            sock.write_all(&[0x05, 0x02]).await.unwrap();

            // RFC 1929 auth
            let mut auth = [0u8; 13]; // 1 + 1 + 4("user") + 1 + 6("pw1234")
            sock.read_exact(&mut auth).await.unwrap();
            assert_eq!(&auth, b"\x01\x04user\x06pw1234");
            sock.write_all(&[0x01, 0x00]).await.unwrap();

            // CONNECT with ATYP=0x03 (domain)
            let mut hdr = [0u8; 5];
            sock.read_exact(&mut hdr).await.unwrap();
            assert_eq!(&hdr[..4], &[0x05, 0x01, 0x00, 0x03]);
            let dlen = hdr[4] as usize;
            let mut body = vec![0u8; dlen + 2];
            sock.read_exact(&mut body).await.unwrap();
            assert_eq!(&body[..dlen], b"imap.remote.test");
            assert_eq!(u16::from_be_bytes([body[dlen], body[dlen + 1]]), 993);

            // Reply with domain BND.ADDR + immediate target payload
            let mut reply = vec![0x05, 0x00, 0x00, 0x03, 0x04];
            reply.extend_from_slice(b"bind");
            reply.extend_from_slice(&993u16.to_be_bytes());
            reply.extend_from_slice(b"PAYLOAD");
            sock.write_all(&reply).await.unwrap();
        });

        let ep = ProxyEndpoint {
            protocol: ProxyProtocol::Socks5h,
            host: "127.0.0.1".into(),
            port: addr.port(),
            username: Some("user".into()),
            password: Some("pw1234".into()),
        };
        let mut stream = connect_via_endpoint(
            &ep,
            &ProxyTarget::new("imap.remote.test", 993, TargetScheme::Imaps),
            ConnectOptions::test_default(),
            false,
        )
        .await
        .unwrap();
        let mut payload = [0u8; 7];
        stream.read_exact(&mut payload).await.unwrap();
        assert_eq!(&payload, b"PAYLOAD");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn socks5_maps_auth_rejection_and_rep_errors() {
        // Bad password
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut greet = [0u8; 4];
            sock.read_exact(&mut greet).await.unwrap();
            sock.write_all(&[0x05, 0x02]).await.unwrap();
            let mut auth = [0u8; 9];
            sock.read_exact(&mut auth).await.unwrap();
            sock.write_all(&[0x01, 0x01]).await.unwrap();
        });
        let ep = ProxyEndpoint {
            protocol: ProxyProtocol::Socks5h,
            host: "127.0.0.1".into(),
            port: addr.port(),
            username: Some("bad".into()),
            password: Some("pwd".into()),
        };
        let err = connect_via_endpoint(
            &ep,
            &ProxyTarget::new("imap.remote.test", 993, TargetScheme::Imaps),
            ConnectOptions::test_default(),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, ProxyErrorKind::AuthRequired);
        assert!(!err.to_string().contains("pwd"));
        server.await.unwrap();

        // REP = 0x05 (connection refused)
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut greet = [0u8; 3];
            sock.read_exact(&mut greet).await.unwrap();
            sock.write_all(&[0x05, 0x00]).await.unwrap();
            let mut req = [0u8; 10]; // VER CMD RSV ATYP(1) IPv4(4) PORT(2)
            sock.read_exact(&mut req).await.unwrap();
            assert_eq!(req[3], 0x01);
            sock.write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await
                .unwrap();
        });
        let ep = ProxyEndpoint {
            protocol: ProxyProtocol::Socks5,
            host: "127.0.0.1".into(),
            port: addr.port(),
            username: None,
            password: None,
        };
        let err = connect_via_endpoint(
            &ep,
            &ProxyTarget::new("127.0.0.1", 993, TargetScheme::Imaps),
            ConnectOptions::test_default(),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, ProxyErrorKind::TunnelFailed);
        assert_eq!(err.socks_rep, Some(0x05));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn https_proxy_establishes_tls_then_http_connect() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let certified = rcgen::generate_simple_self_signed(vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
        ])
        .unwrap();
        let cert_der = certified.cert.der().clone();
        let key_der =
            rustls::pki_types::PrivateKeyDer::try_from(certified.signing_key.serialize_der())
                .unwrap();
        let server_cfg = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(server_cfg));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.unwrap();
            let mut buf = vec![0u8; 512];
            let n = tls.read(&mut buf).await.unwrap();
            let text = std::str::from_utf8(&buf[..n]).unwrap();
            assert!(text.starts_with("CONNECT smtp.example.com:465 HTTP/1.1\r\n"));
            tls.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n220 SMTP READY\r\n")
                .await
                .unwrap();
            tls.flush().await.unwrap();
        });

        let ep = ProxyEndpoint {
            protocol: ProxyProtocol::Https,
            host: "127.0.0.1".into(),
            port: addr.port(),
            username: None,
            password: None,
        };
        let mut stream = connect_via_endpoint(
            &ep,
            &ProxyTarget::new("smtp.example.com", 465, TargetScheme::Smtps),
            ConnectOptions::test_default(),
            true,
        )
        .await
        .unwrap();
        assert!(matches!(stream, ProxyStream::Tls(_)));
        let mut banner = [0u8; 16];
        stream.read_exact(&mut banner).await.unwrap();
        assert_eq!(&banner, b"220 SMTP READY\r\n");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn direct_connect_addr_policy_blocks_loopback_without_opening_socket() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use crate::ssrf::is_public_ip;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let _ = sock.write_all(b"OK").await;
            }
        });

        let connector = ProxyConnector::direct_only();
        let blocked_opts = ConnectOptions::test_default().with_addr_policy(is_public_ip);

        // 1. Direct to 127.0.0.1, localhost, and [::1] must fail immediately with AddressBlocked.
        for host in ["127.0.0.1", "localhost", "::1", "[::1]"] {
            let err = connector
                .connect(&ProxyTarget::new(host, addr.port(), TargetScheme::Http), blocked_opts)
                .await
                .unwrap_err();
            assert_eq!(
                err.kind,
                ProxyErrorKind::AddressBlocked,
                "direct connect to {host} must be rejected by is_public_ip"
            );
        }
        // Yield briefly to ensure no stray TCP connection reached the listener.
        tokio::task::yield_now().await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "blocked direct connect must NEVER open a TCP socket to the loopback server"
        );

        // 2. Direct connect with addr_policy: None still succeeds to the local listener.
        let (mut stream, route) = connector
            .connect(
                &ProxyTarget::new("127.0.0.1", addr.port(), TargetScheme::Http),
                ConnectOptions::test_default(),
            )
            .await
            .unwrap();
        assert_eq!(route, ResolvedRoute::Direct);
        let mut buf = [0u8; 2];
        stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"OK");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // 3. Custom policy explicitly allowing loopback also succeeds.
        fn allow_loopback(ip: &IpAddr) -> bool {
            ip.is_loopback()
        }
        let (mut stream2, _) = connector
            .connect(
                &ProxyTarget::new("127.0.0.1", addr.port(), TargetScheme::Http),
                ConnectOptions::test_default().with_addr_policy(allow_loopback),
            )
            .await
            .unwrap();
        let mut buf2 = [0u8; 2];
        stream2.read_exact(&mut buf2).await.unwrap();
        assert_eq!(&buf2, b"OK");
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        server.abort();
    }

    #[tokio::test]
    async fn socks5_local_dns_addr_policy_rejects_loopback_before_dialing_proxy() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use crate::model::{CustomProxyConfig, ProxyMode};
        use crate::ssrf::is_public_ip;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let proxy_hits = Arc::new(AtomicUsize::new(0));
        let proxy_hits_bg = Arc::clone(&proxy_hits);
        let server = tokio::spawn(async move {
            while let Ok((_sock, _)) = listener.accept().await {
                proxy_hits_bg.fetch_add(1, Ordering::SeqCst);
            }
        });

        let ep = ProxyEndpoint {
            protocol: ProxyProtocol::Socks5,
            host: "127.0.0.1".into(),
            port: proxy_addr.port(),
            username: None,
            password: None,
        };
        let opts = ConnectOptions::test_default().with_addr_policy(is_public_ip);

        // Reject both IP literal and locally-resolved `localhost` via SOCKS5 local-DNS branch.
        for host in ["127.0.0.1", "localhost", "::1"] {
            let err = connect_via_endpoint(
                &ep,
                &ProxyTarget::new(host, 443, TargetScheme::Https),
                opts,
                false,
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.kind,
                ProxyErrorKind::AddressBlocked,
                "SOCKS5 local-DNS branch must block {host}"
            );
        }

        // Also verify through `ProxyConnector::connect` with loopback proxy routing enabled.
        let connector = ProxyConnector::new(
            ProxyConfig {
                mode: ProxyMode::Custom,
                custom: Some(CustomProxyConfig {
                    protocol: ProxyProtocol::Socks5,
                    host: "127.0.0.1".into(),
                    port: proxy_addr.port(),
                    username: None,
                    password: None,
                    bypass: vec![],
                }),
            },
            SystemProxySnapshot::default(),
        )
        .with_allow_loopback_proxy(true);
        let err = connector
            .connect(&ProxyTarget::new("localhost", 443, TargetScheme::Https), opts)
            .await
            .unwrap_err();
        assert_eq!(err.kind, ProxyErrorKind::AddressBlocked);

        tokio::task::yield_now().await;
        assert_eq!(
            proxy_hits.load(Ordering::SeqCst),
            0,
            "blocked SOCKS5 target must not even open a TCP connection to the proxy"
        );
        server.abort();
    }

    #[tokio::test]
    async fn remote_dns_proxies_block_ip_literals_but_allow_domain_via_loopback_proxy() {
        use crate::ssrf::is_public_ip;

        // 1. HTTP CONNECT & SOCKS5h reject non-public IP literals immediately without dialing proxy.
        for proto in [ProxyProtocol::Http, ProxyProtocol::Socks5h] {
            let ep = ProxyEndpoint {
                protocol: proto,
                host: "127.0.0.1".into(),
                port: 1,
                username: None,
                password: None,
            };
            let err = connect_via_endpoint(
                &ep,
                &ProxyTarget::new("127.0.0.1", 443, TargetScheme::Https),
                ConnectOptions::test_default().with_addr_policy(is_public_ip),
                false,
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.kind,
                ProxyErrorKind::AddressBlocked,
                "{proto:?} must reject non-public IP literal"
            );
        }

        // 2. Non-literal domain target via a local loopback HTTP CONNECT proxy succeeds even when
        //    `addr_policy: Some(is_public_ip)` is set (proxy's own loopback IP is NOT blocked).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = vec![0u8; 512];
            let n = sock.read(&mut req).await.unwrap();
            let text = std::str::from_utf8(&req[..n]).unwrap();
            assert!(text.starts_with("CONNECT unsubscribe.example.com:443 HTTP/1.1\r\n"));
            sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\nOK")
                .await
                .unwrap();
        });

        let ep = ProxyEndpoint {
            protocol: ProxyProtocol::Http,
            host: "127.0.0.1".into(),
            port: addr.port(),
            username: None,
            password: None,
        };
        let mut stream = connect_via_endpoint(
            &ep,
            &ProxyTarget::new("unsubscribe.example.com", 443, TargetScheme::Https),
            ConnectOptions::test_default().with_addr_policy(is_public_ip),
            false,
        )
        .await
        .unwrap();
        let mut payload = [0u8; 2];
        stream.read_exact(&mut payload).await.unwrap();
        assert_eq!(&payload, b"OK");
        server.await.unwrap();
    }
}
