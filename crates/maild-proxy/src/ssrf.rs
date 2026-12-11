//! Pure SSRF IP and host validation helpers shared across Featherpost crates.
//!
//! Single source of truth for:
//! - [`is_public_ip`]: strict global-unicast IPv4/IPv6 classification (blocking loopback,
//!   RFC 1918 private, link-local, CGNAT, unspecified, multicast, broadcast, documentation,
//!   benchmarking, reserved, ULA, NAT64, discard-only, and IPv4-mapped/6to4-wrapped non-public IPs).
//! - [`validate_public_host_syntax`]: syntactic pre-flight host validation for public HTTP/HTTPS
//!   targets (rejecting empty hosts, `localhost`/`*.localhost`, single-label hostnames,
//!   internal suffixes, non-public IP literals, `inet_aton` numeric shorthands, and invalid chars).
//! - [`is_same_site_redirect`]: conservative same-site host check for HTTP redirects
//!   (exact host or parent/subdomain match only, rejecting single-label hosts and bare public
//!   suffixes so redirects can never cross registrable domains).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::bypass::is_loopback_host;

/// Maximum DNS hostname length per RFC 1035 / RFC 1123 (excluding optional trailing dot).
const MAX_DNS_NAME_BYTES: usize = 253;

/// Internal/private DNS suffixes that must never be treated as public internet hosts.
const BLOCKED_INTERNAL_SUFFIXES: &[&str] = &[
    "local",
    "internal",
    "localdomain",
    "home.arpa",
    "lan",
];

/// Common multi-label public suffixes (ccTLD second-level registries and shared multi-tenant
/// hosting suffixes from the Public Suffix List) that must never act as a parent domain in
/// [`is_same_site_redirect`].
const BARE_MULTI_LABEL_PUBLIC_SUFFIXES: &[&str] = &[
    // United Kingdom
    "co.uk",
    "org.uk",
    "ac.uk",
    "gov.uk",
    "me.uk",
    "net.uk",
    "ltd.uk",
    "plc.uk",
    "sch.uk",
    // Australia
    "com.au",
    "net.au",
    "org.au",
    "edu.au",
    "gov.au",
    "asn.au",
    "id.au",
    // China / Hong Kong / Taiwan
    "com.cn",
    "net.cn",
    "org.cn",
    "gov.cn",
    "edu.cn",
    "ac.cn",
    "com.hk",
    "net.hk",
    "org.hk",
    "gov.hk",
    "edu.hk",
    "idv.hk",
    "com.tw",
    "net.tw",
    "org.tw",
    "gov.tw",
    "edu.tw",
    "idv.tw",
    // Japan
    "co.jp",
    "or.jp",
    "ne.jp",
    "ac.jp",
    "go.jp",
    "ed.jp",
    "gr.jp",
    "ad.jp",
    "lg.jp",
    // South Korea
    "co.kr",
    "or.kr",
    "ne.kr",
    "go.kr",
    "ac.kr",
    "re.kr",
    // Singapore / Malaysia / Indonesia / Thailand / Vietnam / Philippines
    "com.sg",
    "net.sg",
    "org.sg",
    "gov.sg",
    "edu.sg",
    "com.my",
    "net.my",
    "org.my",
    "gov.my",
    "edu.my",
    "co.id",
    "or.id",
    "ac.id",
    "go.id",
    "web.id",
    "co.th",
    "or.th",
    "ac.th",
    "go.th",
    "in.th",
    "com.vn",
    "net.vn",
    "org.vn",
    "gov.vn",
    "edu.vn",
    "com.ph",
    "net.ph",
    "org.ph",
    "gov.ph",
    "edu.ph",
    // New Zealand / India / South Africa / Israel
    "co.nz",
    "net.nz",
    "org.nz",
    "govt.nz",
    "ac.nz",
    "co.in",
    "net.in",
    "org.in",
    "gov.in",
    "ac.in",
    "nic.in",
    "co.za",
    "net.za",
    "org.za",
    "gov.za",
    "ac.za",
    "co.il",
    "org.il",
    "gov.il",
    "ac.il",
    // Americas
    "com.br",
    "net.br",
    "org.br",
    "gov.br",
    "edu.br",
    "com.mx",
    "org.mx",
    "gob.mx",
    "edu.mx",
    "com.ar",
    "org.ar",
    "gov.ar",
    "gob.ar",
    "com.co",
    "org.co",
    "gov.co",
    "edu.co",
    // Europe & Misc
    "com.tr",
    "org.tr",
    "gov.tr",
    "edu.tr",
    "com.pl",
    "net.pl",
    "org.pl",
    "com.ru",
    "net.ru",
    "org.ru",
    "com.es",
    "org.es",
    "nom.es",
    "com.fr",
    "asso.fr",
    "com.ua",
    "org.ua",
    "net.ua",
    "eu.org",
    // Multi-tenant hosting suffixes in the Mozilla PSL
    "github.io",
    "gitlab.io",
    "pages.dev",
    "workers.dev",
    "netlify.app",
    "vercel.app",
    "herokuapp.com",
    "appspot.com",
    "amazonaws.com",
    "cloudfront.net",
    "azurewebsites.net",
    "firebaseapp.com",
    "web.app",
    "fly.dev",
    "onrender.com",
];

/// Returns `true` iff `ip` is a globally routable public unicast IP address.
///
/// Rejects:
/// - **IPv4**: unspecified (`0.0.0.0/8`), loopback (`127.0.0.0/8`), RFC 1918 private
///   (`10/8`, `172.16/12`, `192.168/16`), link-local (`169.254/16`), CGNAT (`100.64/10`),
///   IETF protocol assignments (`192.0.0/24`), documentation (`192.0.2/24`, `198.51.100/24`,
///   `203.0.113/24`), benchmarking (`198.18/15`), multicast (`224/4`), reserved (`240/4`),
///   and broadcast (`255.255.255.255`).
/// - **IPv6**: unspecified (`::`), loopback (`::1`), ULA (`fc00::/7`), link-local (`fe80::/10`),
///   deprecated site-local (`fec0::/10`), multicast (`ff00::/8`), documentation (`2001:db8::/32`),
///   benchmarking (`2001:2::/48`), discard-only (`100::/64`), NAT64 (`64:ff9b::/96` &
///   `64:ff9b:1::/48`, entire `0064::/16`), reserved `::/16` (including IPv4-compatible and
///   IPv4-translated `::ffff:0:0:0/96`), IPv4-mapped (`::ffff:0:0/96`, unwrapped to the IPv4 check),
///   and 6to4 (`2002::/16`) embedding a non-public IPv4 address.
pub fn is_public_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

fn is_public_ipv4(ip: &Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0 // 0.0.0.0/8 ("this network")
        || (a == 100 && (64..128).contains(&b)) // CGNAT 100.64.0.0/10 (RFC 6598)
        || (a == 192 && b == 0 && c == 0) // IETF protocol assignments 192.0.0.0/24
        || (a == 198 && (18..20).contains(&b)) // Benchmarking 198.18.0.0/15 (RFC 2544)
        || a >= 240) // Reserved 240.0.0.0/4 (includes broadcast)
}

fn is_public_ipv6(ip: &Ipv6Addr) -> bool {
    // Unwrap IPv4-mapped IPv6 addresses (::ffff:0:0/96) and enforce the IPv4 rules.
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(&v4);
    }
    let [s0, s1, s2, s3, ..] = ip.segments();
    // Unwrap 6to4 (2002::/16) embedded IPv4 address so 2002:7f00:0001:: cannot bypass IPv4 checks.
    if s0 == 0x2002 {
        let embedded = Ipv4Addr::from([(s1 >> 8) as u8, s1 as u8, (s2 >> 8) as u8, s2 as u8]);
        if !is_public_ipv4(&embedded) {
            return false;
        }
    }
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || (s0 & 0xfe00) == 0xfc00 // ULA fc00::/7
        || (s0 & 0xffc0) == 0xfe80 // link-local fe80::/10
        || (s0 & 0xffc0) == 0xfec0 // deprecated site-local fec0::/10
        || (s0 == 0x2001 && s1 == 0x0db8) // documentation 2001:db8::/32
        || (s0 == 0x2001 && s1 == 0x0002 && s2 == 0x0000) // benchmarking 2001:2::/48
        || (s0 == 0x0100 && s1 == 0x0000 && s2 == 0x0000 && s3 == 0x0000) // discard-only 100::/64
        || s0 == 0x0064 // NAT64 64:ff9b::/96 & 64:ff9b:1::/48 (RFC 6052 / RFC 8215)
        || s0 == 0x0000) // rest of ::/16 (IPv4-compatible, IPv4-translated ::ffff:0:0:0/96, etc.)
}

/// Syntactically validate and normalize a public target host (hostname or public IP literal).
///
/// Rejects:
/// - Empty hosts and control characters
/// - Trailing-dot-normalized `localhost` and `*.localhost`
/// - Single-label hostnames (no `.`)
/// - Internal domain suffixes (`.local`, `.internal`, `.localdomain`, `.home.arpa`, `.lan`,
///   as well as bare `home.arpa`)
/// - IP literals failing [`is_public_ip`] (including bracketed IPv6 `[::1]`)
/// - Obsolete `inet_aton` numeric/hex IPv4 shorthands (e.g. `127.1`, `0177.0.0.1`, `0x7f.0.0.1`)
/// - Invalid hostname characters, malformed brackets, empty labels (`..`), or overlong labels/names
///
/// Returns the normalized lowercase host string (brackets stripped for IPv6, single trailing
/// dot stripped for DNS names).
pub fn validate_public_host_syntax(host: &str) -> Result<String, &'static str> {
    if host.chars().any(char::is_control) {
        return Err("invalid host characters");
    }
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return Err("empty host");
    }

    // Handle bracketed IPv6 literals (e.g. `[2606:4700:4700::1111]` or `[::1]`).
    if trimmed.starts_with('[') || trimmed.ends_with(']') {
        let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
            return Err("invalid host characters");
        };
        let v6: Ipv6Addr = inner.parse().map_err(|_| "invalid IPv6 literal")?;
        if !is_public_ip(&IpAddr::V6(v6)) {
            return Err("non-public IP literal");
        }
        return Ok(v6.to_string());
    }

    // Handle unbracketed IPv6 literals.
    if let Ok(v6) = trimmed.parse::<Ipv6Addr>() {
        if !is_public_ip(&IpAddr::V6(v6)) {
            return Err("non-public IP literal");
        }
        return Ok(v6.to_string());
    }

    // Strip at most one trailing dot (FQDN root label); multiple trailing dots fail label checks.
    let normalized = trimmed.strip_suffix('.').unwrap_or(trimmed).to_ascii_lowercase();
    if normalized.is_empty() {
        return Err("empty host");
    }

    // Handle canonical IPv4 literals.
    if let Ok(v4) = normalized.parse::<Ipv4Addr>() {
        if !is_public_ip(&IpAddr::V4(v4)) {
            return Err("non-public IP literal");
        }
        return Ok(v4.to_string());
    }

    if is_loopback_host(&normalized) {
        return Err("loopback host");
    }

    validate_dns_hostname(&normalized)?;

    if BLOCKED_INTERNAL_SUFFIXES
        .iter()
        .any(|suffix| normalized == *suffix || is_subdomain_of(&normalized, suffix))
    {
        return Err("internal domain suffix");
    }

    Ok(normalized)
}

/// Returns `true` iff redirecting from `from_host` to `to_host` stays within the same site:
/// exact host match or direct parent/subdomain relationship, without crossing registrable
/// domains.
///
/// Rejects empty/malformed hosts, single-label hostnames (e.g. `com`, `localhost`), and
/// bare multi-label public suffixes (e.g. `co.uk`, `com.cn`, `github.io`).
pub fn is_same_site_redirect(from_host: &str, to_host: &str) -> bool {
    let Some(from) = parse_redirect_host(from_host) else {
        return false;
    };
    let Some(to) = parse_redirect_host(to_host) else {
        return false;
    };

    match (from, to) {
        (RedirectHost::Ip(a), RedirectHost::Ip(b)) => a == b,
        (RedirectHost::Domain(a), RedirectHost::Domain(b)) => {
            if is_bare_public_suffix(&a) || is_bare_public_suffix(&b) {
                return false;
            }
            a == b || is_subdomain_of(&a, &b) || is_subdomain_of(&b, &a)
        }
        _ => false,
    }
}

enum RedirectHost {
    Ip(IpAddr),
    Domain(String),
}

fn parse_redirect_host(raw: &str) -> Option<RedirectHost> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('[') || trimmed.ends_with(']') {
        let inner = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']'))?;
        let v6: Ipv6Addr = inner.parse().ok()?;
        return Some(RedirectHost::Ip(IpAddr::V6(v6)));
    }
    if let Ok(v6) = trimmed.parse::<Ipv6Addr>() {
        return Some(RedirectHost::Ip(IpAddr::V6(v6)));
    }
    let normalized = trimmed.strip_suffix('.').unwrap_or(trimmed).to_ascii_lowercase();
    if normalized.is_empty() {
        return None;
    }
    if let Ok(v4) = normalized.parse::<Ipv4Addr>() {
        return Some(RedirectHost::Ip(IpAddr::V4(v4)));
    }
    validate_dns_hostname(&normalized).ok()?;
    Some(RedirectHost::Domain(normalized))
}

fn validate_dns_hostname(normalized: &str) -> Result<(), &'static str> {
    if !normalized.is_ascii() {
        return Err("invalid host characters");
    }
    if normalized.len() > MAX_DNS_NAME_BYTES {
        return Err("host too long");
    }
    let labels: Vec<&str> = normalized.split('.').collect();
    if labels.len() < 2 {
        return Err("single-label hostname");
    }
    for label in &labels {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("invalid host characters");
        }
    }
    // RFC 3696: top-level domain label must not be all-numeric (also blocks `127.1`, `0177.0.0.1`).
    let tld = labels[labels.len() - 1];
    if tld.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid host syntax");
    }
    // Reject `inet_aton` mixed/hex numeric shorthands such as `0x7f.0x0.0x0.0x1` or `127.0x1`.
    if labels.iter().all(|label| is_numeric_or_hex_label(label)) {
        return Err("invalid host syntax");
    }
    Ok(())
}

fn is_numeric_or_hex_label(label: &str) -> bool {
    if label.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    label
        .strip_prefix("0x")
        .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn is_subdomain_of(host: &str, suffix: &str) -> bool {
    host.len() > suffix.len()
        && host.ends_with(suffix)
        && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'
}

fn is_bare_public_suffix(normalized_domain: &str) -> bool {
    !normalized_domain.contains('.')
        || BARE_MULTI_LABEL_PUBLIC_SUFFIXES.contains(&normalized_domain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_public_ip_rejects_all_non_public_ipv4_and_ipv6_ranges() {
        let blocked = [
            // IPv4 unspecified / "this network" (0.0.0.0/8)
            "0.0.0.0",
            "0.1.2.3",
            // IPv4 loopback (127.0.0.0/8)
            "127.0.0.1",
            "127.255.255.254",
            // IPv4 RFC 1918 private
            "10.0.0.1",
            "10.255.255.255",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.0.1",
            "192.168.255.254",
            // IPv4 link-local (169.254.0.0/16)
            "169.254.0.1",
            "169.254.169.254",
            // IPv4 CGNAT (100.64.0.0/10)
            "100.64.0.1",
            "100.127.255.254",
            // IPv4 IETF protocol assignments (192.0.0.0/24)
            "192.0.0.1",
            // IPv4 documentation (TEST-NET-1/2/3)
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            // IPv4 benchmarking (198.18.0.0/15)
            "198.18.0.1",
            "198.19.255.254",
            // IPv4 multicast (224.0.0.0/4)
            "224.0.0.1",
            "239.255.255.255",
            // IPv4 reserved (240.0.0.0/4) & broadcast
            "240.0.0.1",
            "255.255.255.255",
            // IPv6 unspecified & loopback
            "::",
            "::1",
            // IPv6 ULA (fc00::/7)
            "fc00::1",
            "fd12:3456:789a::1",
            // IPv6 link-local (fe80::/10) & deprecated site-local (fec0::/10)
            "fe80::1",
            "febf::1",
            "fec0::1",
            // IPv6 multicast (ff00::/8)
            "ff02::1",
            "ff0e::1",
            // IPv6 documentation (2001:db8::/32) & benchmarking (2001:2::/48)
            "2001:db8::1",
            "2001:db8:ffff::1",
            "2001:2::1",
            // IPv6 discard-only (100::/64)
            "100::1",
            // IPv6 NAT64 (64:ff9b::/96 & 64:ff9b:1::/48)
            "64:ff9b::127.0.0.1",
            "64:ff9b::8.8.8.8",
            "64:ff9b:1::1",
            "64:ff9b:1:2::1",
            // IPv6 IPv4-mapped (::ffff:0:0/96) pointing to non-public IPv4
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:172.16.0.1",
            "::ffff:192.168.1.1",
            "::ffff:169.254.169.254",
            "::ffff:100.64.0.1",
            "::ffff:0.0.0.0",
            // IPv6 IPv4-compatible & IPv4-translated (::/16)
            "::127.0.0.1",
            "::8.8.8.8",
            "::ffff:0:127.0.0.1",
            // IPv6 6to4 embedding non-public IPv4
            "2002:7f00:0001::1",
            "2002:0a00:0001::1",
            "2002:a9fe:a9fe::1",
        ];

        for addr in blocked {
            let ip: IpAddr = addr.parse().unwrap();
            assert!(!is_public_ip(&ip), "{addr} must be rejected as non-public");
        }
    }

    #[test]
    fn is_public_ip_allows_global_unicast_ipv4_and_ipv6() {
        let allowed = [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "100.63.255.255", // just below CGNAT
            "100.128.0.1",    // just above CGNAT
            "172.15.255.255", // just below RFC 1918
            "172.32.0.1",     // just above RFC 1918
            "198.17.255.255", // just below benchmarking
            "198.20.0.1",     // just above benchmarking
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "::ffff:8.8.8.8",
            "::ffff:93.184.216.34",
        ];

        for addr in allowed {
            let ip: IpAddr = addr.parse().unwrap();
            assert!(is_public_ip(&ip), "{addr} must be accepted as public");
        }
    }

    #[test]
    fn validate_public_host_syntax_accepts_public_hosts_and_normalizes() {
        assert_eq!(
            validate_public_host_syntax("Example.COM.").unwrap(),
            "example.com"
        );
        assert_eq!(
            validate_public_host_syntax("  unsubscribe.mail.example.org  ").unwrap(),
            "unsubscribe.mail.example.org"
        );
        assert_eq!(
            validate_public_host_syntax("cdn.example.test").unwrap(),
            "cdn.example.test"
        );
        assert_eq!(
            validate_public_host_syntax("93.184.216.34").unwrap(),
            "93.184.216.34"
        );
        assert_eq!(
            validate_public_host_syntax("[2606:4700:4700::1111]").unwrap(),
            "2606:4700:4700::1111"
        );
        assert_eq!(
            validate_public_host_syntax("2606:4700:4700::1111").unwrap(),
            "2606:4700:4700::1111"
        );
        assert_eq!(
            validate_public_host_syntax("xn--bcher-kva.example").unwrap(),
            "xn--bcher-kva.example"
        );
    }

    #[test]
    fn validate_public_host_syntax_rejects_local_internal_private_and_malformed_hosts() {
        let rejected = [
            "",
            "   ",
            ".",
            "..",
            "localhost",
            "LOCALHOST.",
            "sub.localhost",
            "a.b.localhost.",
            "intranet",
            "metadata",
            "printer.local",
            "printer.local.",
            "service.internal",
            "box.localdomain",
            "router.home.arpa",
            "home.arpa",
            "nas.lan",
            "127.0.0.1",
            "127.0.0.1.",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "[::1]",
            "fe80::1",
            "[fe80::1]",
            "fc00::1",
            "::ffff:127.0.0.1",
            "[::ffff:10.0.0.1]",
            // inet_aton / numeric shorthand SSRF bypasses
            "2130706433",
            "0x7f000001",
            "127.1",
            "127.0.1",
            "0177.0.0.1",
            "0x7f.0.0.1",
            "0x7f.0x0.0x0.0x1",
            "127.0x1",
            // invalid syntax / characters
            "example.com..",
            ".example.com",
            "a..b.com",
            "-bad.example.com",
            "bad-.example.com",
            "bad host.com",
            "evil.com\r\nX-Inject: 1",
            "evil.com/path",
            "user@evil.com",
            "evil.com:443",
            "[2606:4700:4700::1111",
            "2606:4700:4700::1111]",
            "[not-ipv6]",
            "under_score.example.com",
            "bücher.example",
        ];

        for host in rejected {
            assert!(
                validate_public_host_syntax(host).is_err(),
                "{host:?} must be rejected by validate_public_host_syntax"
            );
        }
    }

    #[test]
    fn is_same_site_redirect_allows_exact_and_parent_subdomain_only() {
        // Allowed: exact match (case & trailing-dot insensitive)
        assert!(is_same_site_redirect("example.com", "example.com"));
        assert!(is_same_site_redirect("EXAMPLE.COM.", "example.com"));
        assert!(is_same_site_redirect(
            "unsubscribe.example.com",
            "unsubscribe.example.com"
        ));
        assert!(is_same_site_redirect("93.184.216.34", "93.184.216.34"));
        assert!(is_same_site_redirect(
            "[2606:4700:4700::1111]",
            "2606:4700:4700:0:0:0:0:1111"
        ));

        // Allowed: direct parent <-> subdomain match
        assert!(is_same_site_redirect("mail.example.com", "example.com"));
        assert!(is_same_site_redirect("example.com", "unsubscribe.example.com"));
        assert!(is_same_site_redirect("a.b.example.com", "example.com"));
        assert!(is_same_site_redirect("b.example.com", "a.b.example.com"));
        assert!(is_same_site_redirect(
            "mail.example.co.uk",
            "example.co.uk"
        ));
        assert!(is_same_site_redirect(
            "example.co.uk",
            "unsubscribe.example.co.uk"
        ));
        assert!(is_same_site_redirect(
            "sub.myorg.github.io",
            "myorg.github.io"
        ));

        // Rejected: cross-domain, sibling subdomains, substring tricks
        assert!(!is_same_site_redirect("example.com", "other.com"));
        assert!(!is_same_site_redirect("example.com", "example.org"));
        assert!(!is_same_site_redirect("evil-example.com", "example.com"));
        assert!(!is_same_site_redirect("example.com", "evil-example.com"));
        assert!(!is_same_site_redirect(
            "click.example.com",
            "unsubscribe.example.com"
        ));
        assert!(!is_same_site_redirect("victim.co.uk", "evil.co.uk"));
        assert!(!is_same_site_redirect("victim.github.io", "evil.github.io"));
        assert!(!is_same_site_redirect("93.184.216.34", "1.1.1.1"));
        assert!(!is_same_site_redirect("93.184.216.34", "example.com"));

        // Rejected: single-label & bare public suffix matches
        assert!(!is_same_site_redirect("com", "com"));
        assert!(!is_same_site_redirect("example.com", "com"));
        assert!(!is_same_site_redirect("com", "example.com"));
        assert!(!is_same_site_redirect("localhost", "localhost"));
        assert!(!is_same_site_redirect("sub.localhost", "localhost"));
        assert!(!is_same_site_redirect("co.uk", "co.uk"));
        assert!(!is_same_site_redirect("example.co.uk", "co.uk"));
        assert!(!is_same_site_redirect("co.uk", "evil.co.uk"));
        assert!(!is_same_site_redirect("example.com.cn", "com.cn"));
        assert!(!is_same_site_redirect("myorg.github.io", "github.io"));

        // Rejected: empty / malformed
        assert!(!is_same_site_redirect("", "example.com"));
        assert!(!is_same_site_redirect("example.com", ""));
        assert!(!is_same_site_redirect("example.com\r\n", "example.com"));
        assert!(!is_same_site_redirect("a..example.com", "example.com"));
    }
}
