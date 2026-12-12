//! Hermetic PR 1 tests for Outlook / Microsoft 365 OAuth2 core:
//! - `accounts.toml` v1, valid v2 plugin, v3, unknown v99 (zero side effects)
//! - Client ID precedence & persisted binding
//! - Keychain role budgets, single-flight refresh, in-place rotation, save failure, refresh/reauth/remove races
//! - Bounded `hyper` 1.11 HTTPS client (proxy routing, wrong-hostname cert rejection, chunked/CL/EOF,
//!   >64 KiB cap, deadline timeout, 3xx rejection, 429/5xx)
//! - JWKS ID-token verification (RS256/ES256, tenant iss + JWK issuer, aud/nonce/exp/nbf, alg=none rejection)
//! - IMAP 993 real untagged greeting consumption + `XOAUTH2` success, error challenge, IMAP disabled, deadline
//! - SMTP `AUTH XOAUTH2` long JWT (>512B), `334 ` & bare `334`, error `334`->`535`, direct `535`,
//!   org SMTP AUTH disabled (`5.7.139`), repeated `334` disconnect, NO `PLAIN` fallback
//! - Revocation (`invalid_grant`) halts background/sync/send retries & emits `NeedsCredentials` once, recovers on reauth
//! - Test-only Gmail `OAuth2ProviderSpec` proving zero catalog schema changes needed later
//! - `autodiscover` Outlook personal vs Microsoft 365 metadata

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use cordis::Context;
use http::Method;
use maild::account_catalog::{
    generate_account_id, load_catalog, load_catalog_with_oauth_registry, save_catalog,
    save_catalog_with_oauth_registry, validate_profile, AccountCatalog, AccountProfile,
    AuthMethod, CatalogError, CredentialKey, CredentialRole, CredentialSharing, IncomingSettings,
    OAuthAccountRef, OutgoingSettings, SecurityMode, CATALOG_FORMAT_VERSION,
    MAX_OAUTH_SECRET_BYTES, MAX_SECRET_BYTES,
};
use maild::accounts::{
    AccountManager, Accounts, ManagedAccountsOptions, ManagerError,
};
use maild::autodiscover::{
    classify_microsoft_domain, detect_from_address, list_presets, microsoft_endpoints,
    AuthGuideKind, MicrosoftAccountClass,
};
use maild::credential::{
    CredentialErrorKind, CredentialStore, MemoryCredentialStore, UnsupportedCredentialStore,
};
use maild::events::{AccountDetailCode, AccountState};
use maild::oauth::{
    bounded_https_request, exchange_authorization_code, ApprovedEndpoint, ClientIdFormat,
    IssuerPolicy, OAuth2ProviderRegistry, OAuth2ProviderSpec, OAuthErrorKind, OAuthHttpsEndpoint,
    OAuthMailScope, OAuthStage, OAuthTokenService, MAX_OAUTH_HTTP_BODY_BYTES,
    MICROSOFT_PROVIDER_ID, MICROSOFT_SCOPE_IMAP, MICROSOFT_SCOPE_SMTP,
};
use maild::probe::{
    probe_incoming, probe_outgoing, IncomingProbe, OutgoingProbe, ProbeStage,
};
use maild::proxy_preference::{CustomProxyUpdate, ProxyConfigUpdate, ProxyService};
use maild::transport::{Transport, TransportConfig};
use maild_proxy::{ProxyMode, ProxyProtocol};
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair as _, ECDSA_P256_SHA256_FIXED_SIGNING};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const TEST_CLIENT_ID: &str = "305437cf-d1e2-42da-bb81-ac6eb5c4aa87";
const TEST_TENANT_ID: &str = "9188040d-6c67-4c5b-b112-36a304b66dad";

fn secure_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    dir
}

fn write_mode_600(path: &std::path::Path, contents: &str) {
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .unwrap();
        f.write_all(contents.as_bytes()).unwrap();
    }
    #[cfg(not(unix))]
    std::fs::write(path, contents).unwrap();
}

/// Generate a local CA + leaf certificate signed by that CA for `subject_dns_names`.
struct TestTlsMaterial {
    ca_der: Vec<u8>,
    acceptor: tokio_rustls::TlsAcceptor,
}

impl TestTlsMaterial {
    fn new(subject_dns_names: &[&str]) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let now = SystemTime::now();
        let mut ca_params = rcgen::CertificateParams::default();
        ca_params.distinguished_name = rcgen::DistinguishedName::new();
        ca_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Featherpost Test CA");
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
        let leaf_cert = leaf_params.signed_by(&leaf_key, &ca_issuer).expect("leaf signed");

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

/// Minimal scripted HTTPS/1.1 server that reads one HTTP request per connection and invokes `handler`.
async fn spawn_https_server<F>(
    tls: tokio_rustls::TlsAcceptor,
    handler: F,
) -> (SocketAddr, tokio::task::JoinHandle<()>)
where
    F: Fn(String, String) -> Vec<u8> + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let tls = tls.clone();
            let handler = Arc::clone(&handler);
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
                            let headers = String::from_utf8_lossy(&buf[..pos]);
                            for line in headers.lines() {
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
                let head = String::from_utf8_lossy(&buf[..end]).to_string();
                let body = String::from_utf8_lossy(&buf[end..end + content_len]).to_string();
                let resp = handler(head, body);
                let _ = stream.write_all(&resp).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (addr, task)
}

/// Minimal HTTP CONNECT proxy for testing proxy routing of OAuth HTTPS traffic.
async fn spawn_http_connect_proxy() -> (SocketAddr, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hits_clone);
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if client.read(&mut b).await.unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(b[0]);
                }
                let text = String::from_utf8_lossy(&head);
                let first = text.lines().next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let (Some("CONNECT"), Some(target)) = (parts.next(), parts.next()) else {
                    let _ = client.write_all(b"HTTP/1.1 405 Method Not Allowed\r\n\r\n").await;
                    return;
                };
                hits.fetch_add(1, Ordering::SeqCst);
                let Ok(mut upstream) = tokio::net::TcpStream::connect(target).await else {
                    let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                    return;
                };
                let _ = client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await;
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });
    (addr, hits, task)
}

fn sample_ms_oauth_profile(id: &str, smtp_host: &str) -> AccountProfile {
    AccountProfile {
        id: id.to_string(),
        revision: 1,
        display_name: "Outlook Account".into(),
        address: "alice@outlook.com".into(),
        enabled: true,
        archived_at: None,
        incoming_credential_revision: None,
        outgoing_credential_revision: None,
        oauth: Some(OAuthAccountRef {
            provider: MICROSOFT_PROVIDER_ID.into(),
            client_id: TEST_CLIENT_ID.into(),
            issuer: format!("https://login.microsoftonline.com/{TEST_TENANT_ID}/v2.0"),
            subject: "sub-stable-12345".into(),
            credential_generation: 1,
        }),
        incoming: IncomingSettings::Imap {
            server: "outlook.office365.com".into(),
            port: 993,
            security: SecurityMode::Implicit,
            username: "alice@outlook.com".into(),
            mailbox: "INBOX".into(),
            idle: true,
            poll_secs: 60,
            auth: AuthMethod::OAuth2,
        },
        outgoing: Some(OutgoingSettings::Smtp {
            server: smtp_host.into(),
            port: 587,
            security: SecurityMode::StartTls,
            username: "alice@outlook.com".into(),
            credential: CredentialSharing::Incoming,
            auth: AuthMethod::OAuth2,
        }),
    }
}

// =========================================================================
// 1. Catalog v1 / valid v2 plugin / v3 / unknown v99 (zero side effects)
// =========================================================================

#[test]
fn catalog_versions_v1_v2_plugin_v3_and_v99_behave_correctly() {
    let dir = secure_dir();
    let path = dir.path().join("accounts.toml");
    let id = generate_account_id();

    // v1 password account -> loads & normalizes to v3 with auth = Password.
    write_mode_600(
        &path,
        &format!(
            r#"
format_version = 1
[[profiles]]
id = "{id}"
revision = 1
display_name = "Legacy"
address = "u@example.test"
enabled = true
incoming_credential_revision = 1
[profiles.incoming]
kind = "imap"
server = "imap.example.test"
port = 993
security = "implicit"
username = "u@example.test"
mailbox = "INBOX"
"#
        ),
    );
    let loaded_v1 = load_catalog(&path).unwrap().unwrap();
    assert_eq!(loaded_v1.format_version, CATALOG_FORMAT_VERSION);
    assert_eq!(loaded_v1.profiles[0].incoming.auth(), Some(AuthMethod::Password));

    // Valid v2 plugin account -> MUST NOT be rejected by version check (Codex P0 #4 regression!).
    write_mode_600(
        &path,
        &format!(
            r#"
format_version = 2
[[profiles]]
id = "{id}"
revision = 2
display_name = "Plugin Account"
address = "u@example.test"
enabled = true
[profiles.incoming]
kind = "plugin"
provider = "org.example.mail"
poll_secs = 30
[profiles.outgoing]
kind = "plugin"
provider = "org.example.mail"
"#
        ),
    );
    let loaded_v2 = load_catalog(&path).unwrap().unwrap();
    assert_eq!(loaded_v2.format_version, CATALOG_FORMAT_VERSION);
    assert_eq!(loaded_v2.profiles[0].incoming.provider(), Some("org.example.mail"));
    assert_eq!(
        loaded_v2.profiles[0].outgoing.as_ref().unwrap().provider(),
        Some("org.example.mail")
    );

    // v2 with OAuth fields -> rejected.
    write_mode_600(
        &path,
        &format!(
            r#"
format_version = 2
[[profiles]]
id = "{id}"
revision = 1
display_name = "Bad v2"
address = "alice@outlook.com"
enabled = true
[profiles.oauth]
provider = "microsoft"
client_id = "{TEST_CLIENT_ID}"
issuer = "https://login.microsoftonline.com/{TEST_TENANT_ID}/v2.0"
subject = "sub-1"
credential_generation = 1
[profiles.incoming]
kind = "imap"
server = "outlook.office365.com"
port = 993
security = "implicit"
username = "alice@outlook.com"
mailbox = "INBOX"
auth = "oauth2"
"#
        ),
    );
    assert!(matches!(load_catalog(&path), Err(CatalogError::Invalid(_))));

    // v3 Microsoft personal & M365 & receive-only round-trip.
    for smtp_host in ["smtp-mail.outlook.com", "smtp.office365.com"] {
        let mut catalog = AccountCatalog::empty();
        catalog.profiles.push(sample_ms_oauth_profile(&id, smtp_host));
        save_catalog(&path, &catalog).unwrap();
        let reloaded = load_catalog(&path).unwrap().unwrap();
        assert_eq!(reloaded, catalog);
    }

    // Receive-only OAuth2 account (e.g. M365 org disabled SMTP AUTH).
    let mut rx_only = sample_ms_oauth_profile(&id, "smtp.office365.com");
    rx_only.outgoing = None;
    assert!(validate_profile(&rx_only).is_ok());

    // Endpoint lock: arbitrary host / wrong port / downgraded TLS MUST be rejected!
    let mut evil_imap = sample_ms_oauth_profile(&id, "smtp-mail.outlook.com");
    evil_imap.incoming = IncomingSettings::Imap {
        server: "evil.attacker.test".into(),
        port: 993,
        security: SecurityMode::Implicit,
        username: "alice@outlook.com".into(),
        mailbox: "INBOX".into(),
        idle: true,
        poll_secs: 60,
        auth: AuthMethod::OAuth2,
    };
    assert!(validate_profile(&evil_imap).is_err());

    let evil_smtp = sample_ms_oauth_profile(&id, "evil.smtp.test");
    assert!(validate_profile(&evil_smtp).is_err());

    let mut downgraded_imap = sample_ms_oauth_profile(&id, "smtp-mail.outlook.com");
    downgraded_imap.incoming = IncomingSettings::Imap {
        server: "outlook.office365.com".into(),
        port: 143,
        security: SecurityMode::StartTls,
        username: "alice@outlook.com".into(),
        mailbox: "INBOX".into(),
        idle: true,
        poll_secs: 60,
        auth: AuthMethod::OAuth2,
    };
    assert!(validate_profile(&downgraded_imap).is_err());

    // Exclude Plugin + OAuth2 combinations.
    let mut plugin_combo = sample_ms_oauth_profile(&id, "smtp-mail.outlook.com");
    plugin_combo.outgoing = Some(OutgoingSettings::Plugin {
        provider: "org.example.mail".into(),
    });
    assert!(validate_profile(&plugin_combo).is_err());

    // Reject Separate credential sharing for OAuth2 SMTP.
    let mut separate_smtp = sample_ms_oauth_profile(&id, "smtp-mail.outlook.com");
    separate_smtp.outgoing = Some(OutgoingSettings::Smtp {
        server: "smtp-mail.outlook.com".into(),
        port: 587,
        security: SecurityMode::StartTls,
        username: "alice@outlook.com".into(),
        credential: CredentialSharing::Separate,
        auth: AuthMethod::OAuth2,
    });
    assert!(validate_profile(&separate_smtp).is_err());

    // Unknown v99 with unknown future fields fails closed with FutureVersion BEFORE parsing fields.
    write_mode_600(
        &path,
        r#"
format_version = 99
[[profiles]]
id = "future_schema_shape"
totally_new_field = { nested = true }
"#,
    );
    assert!(matches!(
        load_catalog(&path),
        Err(CatalogError::FutureVersion(99))
    ));
}

#[tokio::test]
async fn unknown_v99_catalog_fails_before_touching_keychain_or_network() {
    let dir = secure_dir();
    let catalog_path = dir.path().join("accounts.toml");
    write_mode_600(
        &catalog_path,
        "format_version = 99\nfuture_table = { enabled = true }\n",
    );

    let ctx = Context::new();
    let err = maild::accounts::assemble_with_options(
        &ctx,
        "",
        Some(ManagedAccountsOptions { catalog_path }),
    )
    .err()
    .expect("v99 must fail closed");
    assert!(err.to_string().contains("99"), "{err}");
    assert!(ctx.get::<AccountManager>().is_none());
}

// =========================================================================
// 2. Client ID precedence & credential store role budgets / Unsupported
// =========================================================================

#[test]
fn client_id_precedence_and_validation() {
    let spec = OAuth2ProviderSpec::microsoft();
    let override_id = "11111111-2222-3333-4444-555555555555";
    let env_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

    // Explicit override wins over env & default.
    assert_eq!(
        spec.resolve_client_id_with_env(Some(override_id), |_| Some(env_id.to_string()))
            .unwrap(),
        override_id
    );
    // Env wins over default when override absent.
    assert_eq!(
        spec.resolve_client_id_with_env(None, |_| Some(env_id.to_string()))
            .unwrap(),
        env_id
    );
    // Default from maild_brand when both absent.
    assert_eq!(
        spec.resolve_client_id_with_env(None, |_| None).unwrap(),
        maild_brand::OUTLOOK_OAUTH_CLIENT_ID
    );
    // Invalid UUID override fails strictly (never silently falls back).
    assert_eq!(
        spec.resolve_client_id_with_env(Some("not-a-uuid"), |_| Some(env_id.to_string()))
            .unwrap_err()
            .kind,
        OAuthErrorKind::InvalidClientId
    );
    // Invalid UUID env fails strictly.
    assert_eq!(
        spec.resolve_client_id_with_env(None, |_| Some("bad-env-id".to_string()))
            .unwrap_err()
            .kind,
        OAuthErrorKind::InvalidClientId
    );
}

#[test]
fn credential_store_role_budgets_and_unsupported_platform() {
    let store = MemoryCredentialStore::new();
    let id = generate_account_id();

    let pw_key = CredentialKey::new(&id, CredentialRole::Incoming, 1);
    let rt_key = CredentialKey::new(&id, CredentialRole::OAuthRefresh, 1);

    // Password role capped at 4096 bytes.
    assert!(store.save(&pw_key, &vec![b'p'; MAX_SECRET_BYTES]).is_ok());
    assert_eq!(
        store
            .save(&pw_key, &vec![b'p'; MAX_SECRET_BYTES + 1])
            .unwrap_err()
            .kind(),
        CredentialErrorKind::InvalidInput
    );

    // OAuthRefresh role accepts >4096 up to 16384 bytes, rejects 16385 with explicit error.
    let big_rt = vec![b'r'; MAX_OAUTH_SECRET_BYTES];
    assert!(store.save(&rt_key, &big_rt).is_ok());
    assert_eq!(store.load(&rt_key).unwrap().expose().len(), MAX_OAUTH_SECRET_BYTES);
    let oversize = store
        .save(&rt_key, &vec![b'r'; MAX_OAUTH_SECRET_BYTES + 1])
        .unwrap_err();
    assert_eq!(oversize.kind(), CredentialErrorKind::InvalidInput);
    assert!(oversize.to_string().contains("16384"), "{oversize}");

    // Attr roundtrip for oauth_refresh role.
    let attr = rt_key.attr_account();
    assert_eq!(CredentialKey::parse(&attr), Some(rt_key));

    // Unsupported store reports clear Unsupported error BEFORE auth starts.
    let unsupported = UnsupportedCredentialStore;
    assert!(!unsupported.is_supported());
    assert_eq!(
        unsupported.check_oauth_storage_supported().unwrap_err().kind(),
        CredentialErrorKind::Unsupported
    );
}

// =========================================================================
// 3. Bounded hyper 1.11 HTTPS client: proxy, cert mismatch, framing, cap, timeout, 3xx
// =========================================================================

#[tokio::test]
async fn bounded_https_client_enforces_tls_proxy_framing_size_timeout_and_no_redirects() {
    let valid_tls = TestTlsMaterial::new(&["oauth.example.test"]);
    let wrong_host_tls = TestTlsMaterial::new(&["wrong.example.test"]);
    let untrusted_tls = TestTlsMaterial::new(&["oauth.example.test"]);

    // Server supporting multiple routes to test Content-Length, chunked, EOF, >64KiB, 3xx, timeout.
    let (addr, _srv) = spawn_https_server(valid_tls.acceptor.clone(), |head, _body| {
        let path = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("/");
        match path {
            "/cl" => {
                let body = r#"{"ok":"content-length"}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .into_bytes()
            }
            "/chunked" => {
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
                  7\r\n{\"ok\":\"\r\n9\r\nchunked\"}\r\n0\r\n\r\n"
                    .to_vec()
            }
            "/eof" => b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"ok\":\"eof\"}".to_vec(),
            "/truncated" => {
                b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\nConnection: close\r\n\r\n{\"partial\":true"
                    .to_vec()
            }
            "/oversize-cl" => {
                let body = "a".repeat(MAX_OAUTH_HTTP_BODY_BYTES + 10);
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .into_bytes()
            }
            "/oversize-chunked" => {
                let mut resp = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
                let chunk = "b".repeat(8192);
                for _ in 0..9 {
                    resp.extend_from_slice(format!("{:x}\r\n{}\r\n", chunk.len(), chunk).as_bytes());
                }
                resp.extend_from_slice(b"0\r\n\r\n");
                resp
            }
            "/redirect" => {
                b"HTTP/1.1 302 Found\r\nLocation: https://evil.test/SENTINEL_LOCATION_LEAK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            }
            _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        }
    })
    .await;

    let endpoint = |path: &str| {
        OAuthHttpsEndpoint::new("oauth.example.test", addr.port(), path)
            .with_connect_host_override("127.0.0.1")
    };

    // Content-Length, chunked, and valid EOF all succeed.
    for (path, expected) in [
        ("/cl", r#"{"ok":"content-length"}"#),
        ("/chunked", r#"{"ok":"chunked"}"#),
        ("/eof", r#"{"ok":"eof"}"#),
    ] {
        let resp = bounded_https_request(
            &endpoint(path),
            Method::GET,
            None,
            None,
            None,
            Some(&valid_tls.ca_der),
            Duration::from_secs(5),
            OAuthStage::JwksFetch,
        )
        .await
        .unwrap_or_else(|e| panic!("{path} failed: {e}"));
        assert_eq!(std::str::from_utf8(&resp.body).unwrap(), expected);
    }

    // Truncated body rejected.
    let err = bounded_https_request(
        &endpoint("/truncated"),
        Method::GET,
        None,
        None,
        None,
        Some(&valid_tls.ca_der),
        Duration::from_secs(5),
        OAuthStage::JwksFetch,
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, OAuthErrorKind::InvalidResponse);

    // Oversize Content-Length and oversize chunked both rejected with ResponseTooLarge.
    for path in ["/oversize-cl", "/oversize-chunked"] {
        let err = bounded_https_request(
            &endpoint(path),
            Method::GET,
            None,
            None,
            None,
            Some(&valid_tls.ca_der),
            Duration::from_secs(5),
            OAuthStage::JwksFetch,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, OAuthErrorKind::ResponseTooLarge, "{path}: {err}");
    }

    // 3xx redirect rejected and Location NEVER leaked!
    let redir_err = bounded_https_request(
        &endpoint("/redirect"),
        Method::GET,
        None,
        None,
        None,
        Some(&valid_tls.ca_der),
        Duration::from_secs(5),
        OAuthStage::TokenRefresh,
    )
    .await
    .unwrap_err();
    assert_eq!(redir_err.kind, OAuthErrorKind::RedirectRejected);
    assert_eq!(redir_err.http_status, Some(302));
    assert!(!redir_err.to_string().contains("SENTINEL_LOCATION_LEAK"));
    assert!(!format!("{redir_err:?}").contains("SENTINEL_LOCATION_LEAK"));

    // Wrong hostname cert signed by the SAME trusted CA is rejected!
    let (wrong_addr, _wrong_srv) = spawn_https_server(wrong_host_tls.acceptor, |_, _| {
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_vec()
    })
    .await;
    let wrong_ep = OAuthHttpsEndpoint::new("oauth.example.test", wrong_addr.port(), "/cl")
        .with_connect_host_override("127.0.0.1");
    let tls_err = bounded_https_request(
        &wrong_ep,
        Method::GET,
        None,
        None,
        None,
        Some(&wrong_host_tls.ca_der),
        Duration::from_secs(5),
        OAuthStage::TokenRefresh,
    )
    .await
    .unwrap_err();
    assert_eq!(tls_err.kind, OAuthErrorKind::TlsFailed);

    // Untrusted self-signed cert rejected EVEN when MAILD_TEST_ACCEPT_INVALID_CERTS=1!
    std::env::set_var("MAILD_TEST_ACCEPT_INVALID_CERTS", "1");
    let (untrusted_addr, _u_srv) = spawn_https_server(untrusted_tls.acceptor, |_, _| {
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_vec()
    })
    .await;
    let untrusted_ep = OAuthHttpsEndpoint::new("oauth.example.test", untrusted_addr.port(), "/cl")
        .with_connect_host_override("127.0.0.1");
    let untrusted_err = bounded_https_request(
        &untrusted_ep,
        Method::GET,
        None,
        None,
        None,
        None, // no injected trust root
        Duration::from_secs(5),
        OAuthStage::TokenRefresh,
    )
    .await
    .unwrap_err();
    assert_eq!(untrusted_err.kind, OAuthErrorKind::TlsFailed);

    // Absolute deadline timeout on stalled server.
    let stall_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stall_port = stall_listener.local_addr().unwrap().port();
    let stall_tls = valid_tls.acceptor.clone();
    tokio::spawn(async move {
        if let Ok((tcp, _)) = stall_listener.accept().await {
            if let Ok(mut s) = stall_tls.accept(tcp).await {
                let mut sink = [0u8; 256];
                let _ = s.read(&mut sink).await;
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        }
    });
    let stall_ep = OAuthHttpsEndpoint::new("oauth.example.test", stall_port, "/slow")
        .with_connect_host_override("127.0.0.1");
    let timeout_err = bounded_https_request(
        &stall_ep,
        Method::GET,
        None,
        None,
        None,
        Some(&valid_tls.ca_der),
        Duration::from_millis(200),
        OAuthStage::TokenRefresh,
    )
    .await
    .unwrap_err();
    assert_eq!(timeout_err.kind, OAuthErrorKind::Timeout);

    // Proxy routing through HTTP CONNECT proxy with mail + oauth context.
    let (proxy_addr, proxy_hits, _proxy_task) = spawn_http_connect_proxy().await;
    let dir = secure_dir();
    let proxy_service = ProxyService::open(dir.path().join("proxy.toml"));
    proxy_service.set_allow_loopback_proxy(true);
    proxy_service
        .set(&ProxyConfigUpdate {
            mode: ProxyMode::Custom,
            custom: Some(CustomProxyUpdate {
                protocol: ProxyProtocol::Http,
                host: "127.0.0.1".into(),
                port: proxy_addr.port(),
                username: None,
                password: None,
                clear_password: false,
                bypass: vec![],
            }),
            clear_password: false,
        })
        .unwrap();
    let proxied = bounded_https_request(
        &endpoint("/cl"),
        Method::GET,
        None,
        Some(&proxy_service),
        Some("acct_aaaaaaaaaaaaaaaaaaaaaaaaaa"),
        Some(&valid_tls.ca_der),
        Duration::from_secs(5),
        OAuthStage::TokenRefresh,
    )
    .await
    .expect("OAuth HTTPS through CONNECT proxy must succeed");
    assert_eq!(std::str::from_utf8(&proxied.body).unwrap(), r#"{"ok":"content-length"}"#);
    assert!(proxy_hits.load(Ordering::SeqCst) >= 1);
}

#[derive(Clone, Copy)]
enum ScriptedProxyAction {
    /// Reply `200 Connection established` and immediately close (clean 0-byte EOF).
    Connect200ThenImmediateEof,
    /// Reply `200 Connection Established` and tunnel to the requested upstream target.
    Forward,
    /// Reply `407 Proxy Authentication Required` and close.
    AuthRequired407,
}

async fn spawn_scripted_http_connect_proxy<F>(
    decide: F,
) -> (SocketAddr, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)
where
    F: Fn(usize) -> ScriptedProxyAction + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let decide = Arc::new(decide);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hits_clone);
            let decide = Arc::clone(&decide);
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if client.read(&mut b).await.unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(b[0]);
                }
                let text = String::from_utf8_lossy(&head);
                let first = text.lines().next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let (Some("CONNECT"), Some(target)) = (parts.next(), parts.next()) else {
                    let _ = client
                        .write_all(b"HTTP/1.1 405 Method Not Allowed\r\n\r\n")
                        .await;
                    return;
                };
                let attempt = hits.fetch_add(1, Ordering::SeqCst) + 1;
                match decide(attempt) {
                    ScriptedProxyAction::Connect200ThenImmediateEof => {
                        let _ = client
                            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                            .await;
                        let _ = client.flush().await;
                        let _ = client.shutdown().await;
                    }
                    ScriptedProxyAction::Forward => {
                        let Ok(mut upstream) = tokio::net::TcpStream::connect(target).await else {
                            let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                            return;
                        };
                        let _ = client
                            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                            .await;
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                    }
                    ScriptedProxyAction::AuthRequired407 => {
                        let _ = client
                            .write_all(
                                b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        let _ = client.shutdown().await;
                    }
                }
            });
        }
    });
    (addr, hits, task)
}

fn loopback_http_proxy_service(port: u16) -> (tempfile::TempDir, ProxyService) {
    let dir = secure_dir();
    let proxy_service = ProxyService::open(dir.path().join("proxy.toml"));
    proxy_service.set_allow_loopback_proxy(true);
    proxy_service
        .set(&ProxyConfigUpdate {
            mode: ProxyMode::Custom,
            custom: Some(CustomProxyUpdate {
                protocol: ProxyProtocol::Http,
                host: "127.0.0.1".into(),
                port,
                username: None,
                password: None,
                clear_password: false,
                bypass: vec![],
            }),
            clear_password: false,
        })
        .unwrap();
    (dir, proxy_service)
}

#[tokio::test]
async fn bounded_https_proxy_connect_200_then_zero_byte_eof_classifies_as_proxy_failed_after_retries()
{
    let valid_tls = TestTlsMaterial::new(&["oauth.example.test"]);
    let (proxy_addr, proxy_hits, _proxy_task) =
        spawn_scripted_http_connect_proxy(|_| ScriptedProxyAction::Connect200ThenImmediateEof).await;
    let (_dir, proxy_service) = loopback_http_proxy_service(proxy_addr.port());

    let endpoint = OAuthHttpsEndpoint::new("oauth.example.test", 443, "/token")
        .with_connect_host_override("127.0.0.1");
    let err = bounded_https_request(
        &endpoint,
        Method::POST,
        None,
        Some(&proxy_service),
        Some("acct_proxy_eof_all_attempts"),
        Some(&valid_tls.ca_der),
        Duration::from_secs(5),
        OAuthStage::TokenExchange,
    )
    .await
    .unwrap_err();

    assert_eq!(err.kind, OAuthErrorKind::ProxyFailed, "unexpected error: {err}");
    assert_eq!(err.to_detail_code(), AccountDetailCode::ProxyTunnelFailed);
    assert_eq!(
        proxy_hits.load(Ordering::SeqCst),
        3,
        "must retry pre-request proxy 0-byte EOF up to 3 total attempts"
    );
}

#[tokio::test]
async fn bounded_https_proxy_retries_once_after_connect_200_eof_and_succeeds() {
    let valid_tls = TestTlsMaterial::new(&["oauth.example.test"]);
    let server_hits = Arc::new(AtomicUsize::new(0));
    let server_hits_clone = Arc::clone(&server_hits);
    let (addr, _srv) = spawn_https_server(valid_tls.acceptor.clone(), move |_head, _body| {
        server_hits_clone.fetch_add(1, Ordering::SeqCst);
        let body = r#"{"ok":"retried-after-proxy-eof"}"#;
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes()
    })
    .await;

    let (proxy_addr, proxy_hits, _proxy_task) = spawn_scripted_http_connect_proxy(|attempt| {
        if attempt == 1 {
            ScriptedProxyAction::Connect200ThenImmediateEof
        } else {
            ScriptedProxyAction::Forward
        }
    })
    .await;
    let (_dir, proxy_service) = loopback_http_proxy_service(proxy_addr.port());

    let endpoint = OAuthHttpsEndpoint::new("oauth.example.test", addr.port(), "/token")
        .with_connect_host_override("127.0.0.1");
    let resp = bounded_https_request(
        &endpoint,
        Method::POST,
        None,
        Some(&proxy_service),
        Some("acct_proxy_eof_retry_ok"),
        Some(&valid_tls.ca_der),
        Duration::from_secs(5),
        OAuthStage::TokenExchange,
    )
    .await
    .expect("2nd attempt through proxy must succeed after 1st attempt 0-byte EOF");

    assert_eq!(
        std::str::from_utf8(&resp.body).unwrap(),
        r#"{"ok":"retried-after-proxy-eof"}"#
    );
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 2);
    assert_eq!(server_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn bounded_https_tls_cert_and_hostname_errors_fail_fast_without_retry() {
    let wrong_host_tls = TestTlsMaterial::new(&["wrong.example.test"]);
    let untrusted_tls = TestTlsMaterial::new(&["oauth.example.test"]);

    // Helper: spawn a counting TLS server that counts raw TCP accepts before TLS handshake.
    async fn spawn_counting_tls_server(
        acceptor: tokio_rustls::TlsAcceptor,
    ) -> (SocketAddr, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_clone = Arc::clone(&accepts);
        let task = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                accepts_clone.fetch_add(1, Ordering::SeqCst);
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let _ = acceptor.accept(tcp).await;
                });
            }
        });
        (addr, accepts, task)
    }

    // 1. Wrong hostname cert (signed by trusted CA) via proxy -> TlsFailed, ZERO retry.
    let (wrong_addr, wrong_accepts, _wrong_srv) =
        spawn_counting_tls_server(wrong_host_tls.acceptor.clone()).await;
    let (proxy_addr, proxy_hits, _proxy_task) =
        spawn_scripted_http_connect_proxy(|_| ScriptedProxyAction::Forward).await;
    let (_dir, proxy_service) = loopback_http_proxy_service(proxy_addr.port());

    let wrong_ep = OAuthHttpsEndpoint::new("oauth.example.test", wrong_addr.port(), "/token")
        .with_connect_host_override("127.0.0.1");
    let err = bounded_https_request(
        &wrong_ep,
        Method::GET,
        None,
        Some(&proxy_service),
        None,
        Some(&wrong_host_tls.ca_der),
        Duration::from_secs(5),
        OAuthStage::TokenRefresh,
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, OAuthErrorKind::TlsFailed, "wrong hostname via proxy: {err}");
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 1, "TlsFailed must never retry");
    assert_eq!(wrong_accepts.load(Ordering::SeqCst), 1);

    // 2. Wrong hostname cert direct -> TlsFailed, ZERO retry.
    let err = bounded_https_request(
        &wrong_ep,
        Method::GET,
        None,
        None,
        None,
        Some(&wrong_host_tls.ca_der),
        Duration::from_secs(5),
        OAuthStage::TokenRefresh,
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, OAuthErrorKind::TlsFailed, "wrong hostname direct: {err}");
    assert_eq!(wrong_accepts.load(Ordering::SeqCst), 2, "TlsFailed direct must never retry");

    // 3. Untrusted self-signed cert via proxy -> TlsFailed, ZERO retry.
    let (untrusted_addr, untrusted_accepts, _untrusted_srv) =
        spawn_counting_tls_server(untrusted_tls.acceptor.clone()).await;
    let untrusted_ep =
        OAuthHttpsEndpoint::new("oauth.example.test", untrusted_addr.port(), "/token")
            .with_connect_host_override("127.0.0.1");
    let err = bounded_https_request(
        &untrusted_ep,
        Method::GET,
        None,
        Some(&proxy_service),
        None,
        None,
        Duration::from_secs(5),
        OAuthStage::TokenRefresh,
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, OAuthErrorKind::TlsFailed, "untrusted cert via proxy: {err}");
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 2, "untrusted cert via proxy must never retry");
    assert_eq!(untrusted_accepts.load(Ordering::SeqCst), 1);

    // 4. Untrusted self-signed cert direct -> TlsFailed, ZERO retry.
    let err = bounded_https_request(
        &untrusted_ep,
        Method::GET,
        None,
        None,
        None,
        None,
        Duration::from_secs(5),
        OAuthStage::TokenRefresh,
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, OAuthErrorKind::TlsFailed, "untrusted cert direct: {err}");
    assert_eq!(untrusted_accepts.load(Ordering::SeqCst), 2, "untrusted cert direct must never retry");
}

#[tokio::test]
async fn bounded_https_never_retries_proxy_auth_required_or_post_send_disconnect() {
    let valid_tls = TestTlsMaterial::new(&["oauth.example.test"]);

    // 1. Proxy 407 AuthRequired -> ProxyFailed on 1st attempt with ZERO retry.
    let (proxy_addr, proxy_hits, _proxy_task) =
        spawn_scripted_http_connect_proxy(|_| ScriptedProxyAction::AuthRequired407).await;
    let (_dir, proxy_service) = loopback_http_proxy_service(proxy_addr.port());
    let ep = OAuthHttpsEndpoint::new("oauth.example.test", 443, "/token")
        .with_connect_host_override("127.0.0.1");
    let err = bounded_https_request(
        &ep,
        Method::POST,
        None,
        Some(&proxy_service),
        None,
        Some(&valid_tls.ca_der),
        Duration::from_secs(5),
        OAuthStage::TokenExchange,
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, OAuthErrorKind::ProxyFailed);
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 1, "AuthRequired must never retry");

    // 2. Post-send disconnect (server accepts TLS, receives request bytes, then closes without response)
    // -> NetworkFailed on 1st attempt with ZERO retry.
    let drop_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let drop_port = drop_listener.local_addr().unwrap().port();
    let post_send_hits = Arc::new(AtomicUsize::new(0));
    let post_send_hits_clone = Arc::clone(&post_send_hits);
    let drop_tls = valid_tls.acceptor.clone();
    let _drop_srv = tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = drop_listener.accept().await else {
                break;
            };
            let tls = drop_tls.clone();
            let hits = Arc::clone(&post_send_hits_clone);
            tokio::spawn(async move {
                if let Ok(mut stream) = tls.accept(tcp).await {
                    let mut buf = [0u8; 512];
                    let _ = stream.read(&mut buf).await;
                    hits.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.shutdown().await;
                }
            });
        }
    });
    let drop_ep = OAuthHttpsEndpoint::new("oauth.example.test", drop_port, "/token")
        .with_connect_host_override("127.0.0.1");
    let err = bounded_https_request(
        &drop_ep,
        Method::POST,
        None,
        None,
        None,
        Some(&valid_tls.ca_der),
        Duration::from_secs(5),
        OAuthStage::TokenExchange,
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, OAuthErrorKind::NetworkFailed);
    assert_eq!(
        post_send_hits.load(Ordering::SeqCst),
        1,
        "errors after send_request must never retry"
    );

    // 3. Direct 0-byte EOF before TLS ServerHello -> NetworkFailed (NOT TlsFailed, NOT ProxyFailed)
    // after bounded retries (3 attempts).
    let eof_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let eof_port = eof_listener.local_addr().unwrap().port();
    let eof_hits = Arc::new(AtomicUsize::new(0));
    let eof_hits_clone = Arc::clone(&eof_hits);
    let _eof_srv = tokio::spawn(async move {
        loop {
            let Ok((mut tcp, _)) = eof_listener.accept().await else {
                break;
            };
            eof_hits_clone.fetch_add(1, Ordering::SeqCst);
            let _ = tcp.shutdown().await;
        }
    });
    let eof_ep = OAuthHttpsEndpoint::new("oauth.example.test", eof_port, "/token")
        .with_connect_host_override("127.0.0.1");
    let err = bounded_https_request(
        &eof_ep,
        Method::GET,
        None,
        None,
        None,
        Some(&valid_tls.ca_der),
        Duration::from_secs(5),
        OAuthStage::TokenRefresh,
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, OAuthErrorKind::NetworkFailed);
    assert_eq!(eof_hits.load(Ordering::SeqCst), 3);
}

// =========================================================================
// 4. JWKS ID Token Verification
// =========================================================================

fn sign_es256_jwt(
    key_pair: &EcdsaKeyPair,
    header_json: &serde_json::Value,
    claims_json: &serde_json::Value,
) -> String {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let h = b64.encode(serde_json::to_vec(header_json).unwrap());
    let p = b64.encode(serde_json::to_vec(claims_json).unwrap());
    let signing_input = format!("{h}.{p}");
    let rng = SystemRandom::new();
    let sig = key_pair.sign(&rng, signing_input.as_bytes()).unwrap();
    let s = b64.encode(sig.as_ref());
    format!("{signing_input}.{s}")
}

#[tokio::test]
async fn jwks_id_token_verification_checks_sig_alg_issuer_aud_nonce_and_expiry() {
    let tls = TestTlsMaterial::new(&["login.example.test"]);
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
    let key_pair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).unwrap();
    let pub_bytes = key_pair.public_key().as_ref();
    assert_eq!(pub_bytes.len(), 65);
    assert_eq!(pub_bytes[0], 0x04);
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let x = b64.encode(&pub_bytes[1..33]);
    let y = b64.encode(&pub_bytes[33..65]);

    let jwks_hits = Arc::new(AtomicUsize::new(0));
    let jwks_hits_srv = Arc::clone(&jwks_hits);
    let jwks_body = serde_json::json!({
        "keys": [{
            "kty": "EC",
            "use": "sig",
            "crv": "P-256",
            "kid": "k1",
            "alg": "ES256",
            "issuer": "https://login.microsoftonline.com/{tenantid}/v2.0",
            "x": x,
            "y": y
        }]
    })
    .to_string();

    let (addr, _srv) = spawn_https_server(tls.acceptor, move |_, _| {
        jwks_hits_srv.fetch_add(1, Ordering::SeqCst);
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            jwks_body.len(),
            jwks_body
        )
        .into_bytes()
    })
    .await;

    let mut spec = OAuth2ProviderSpec::microsoft();
    spec.jwks_endpoint = OAuthHttpsEndpoint::new("login.example.test", addr.port(), "/keys")
        .with_connect_host_override("127.0.0.1");
    spec.extra_root_ca_der = Some(tls.ca_der);

    let service = OAuthTokenService::new(
        Arc::new(OAuth2ProviderRegistry::from_specs([spec])),
        Arc::new(MemoryCredentialStore::new()),
        None,
    );

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let iss = format!("https://login.microsoftonline.com/{TEST_TENANT_ID}/v2.0");

    let valid_token = sign_es256_jwt(
        &key_pair,
        &serde_json::json!({"alg": "ES256", "kid": "k1", "typ": "JWT"}),
        &serde_json::json!({
            "iss": iss,
            "tid": TEST_TENANT_ID,
            "sub": "stable-subject-xyz",
            "aud": TEST_CLIENT_ID,
            "exp": now + 600,
            "nbf": now - 10,
            "nonce": "nonce-secret-123",
            "email": "alice@outlook.com"
        }),
    );

    let verified = service
        .verify_id_token(
            MICROSOFT_PROVIDER_ID,
            &valid_token,
            TEST_CLIENT_ID,
            "nonce-secret-123",
            Some(now),
            None,
        )
        .await
        .expect("valid ID token must verify");
    assert_eq!(verified.issuer, iss);
    assert_eq!(verified.subject, "stable-subject-xyz");
    assert_eq!(verified.email_hint.as_deref(), Some("alice@outlook.com"));

    // Second verification uses JWKS cache (still 1 HTTP request total!).
    service
        .verify_id_token(
            MICROSOFT_PROVIDER_ID,
            &valid_token,
            TEST_CLIENT_ID,
            "nonce-secret-123",
            Some(now),
            None,
        )
        .await
        .unwrap();
    assert_eq!(jwks_hits.load(Ordering::SeqCst), 1);

    // Wrong nonce rejected.
    assert_eq!(
        service
            .verify_id_token(
                MICROSOFT_PROVIDER_ID,
                &valid_token,
                TEST_CLIENT_ID,
                "wrong-nonce",
                Some(now),
                None,
            )
            .await
            .unwrap_err()
            .kind,
        OAuthErrorKind::IdTokenInvalid
    );

    // Wrong aud rejected.
    assert_eq!(
        service
            .verify_id_token(
                MICROSOFT_PROVIDER_ID,
                &valid_token,
                "11111111-2222-3333-4444-555555555555",
                "nonce-secret-123",
                Some(now),
                None,
            )
            .await
            .unwrap_err()
            .kind,
        OAuthErrorKind::IdTokenInvalid
    );

    // Expired token rejected.
    assert_eq!(
        service
            .verify_id_token(
                MICROSOFT_PROVIDER_ID,
                &valid_token,
                TEST_CLIENT_ID,
                "nonce-secret-123",
                Some(now + 1000),
                None,
            )
            .await
            .unwrap_err()
            .kind,
        OAuthErrorKind::IdTokenInvalid
    );

    // alg=none rejected.
    let none_token = format!(
        "{}.{}.{}",
        b64.encode(br#"{"alg":"none","kid":"k1"}"#),
        b64.encode(
            serde_json::to_vec(&serde_json::json!({
                "iss": iss,
                "tid": TEST_TENANT_ID,
                "sub": "s",
                "aud": TEST_CLIENT_ID,
                "exp": now + 600,
                "nonce": "nonce-secret-123"
            }))
            .unwrap()
        ),
        b64.encode(b"fake")
    );
    assert_eq!(
        service
            .verify_id_token(
                MICROSOFT_PROVIDER_ID,
                &none_token,
                TEST_CLIENT_ID,
                "nonce-secret-123",
                Some(now),
                None,
            )
            .await
            .unwrap_err()
            .kind,
        OAuthErrorKind::IdTokenInvalid
    );

    // Mismatched tenant issuer rejected.
    let bad_iss = sign_es256_jwt(
        &key_pair,
        &serde_json::json!({"alg": "ES256", "kid": "k1"}),
        &serde_json::json!({
            "iss": "https://login.microsoftonline.com/00000000-0000-0000-0000-000000000000/v2.0",
            "tid": TEST_TENANT_ID,
            "sub": "s",
            "aud": TEST_CLIENT_ID,
            "exp": now + 600,
            "nonce": "nonce-secret-123"
        }),
    );
    assert_eq!(
        service
            .verify_id_token(
                MICROSOFT_PROVIDER_ID,
                &bad_iss,
                TEST_CLIENT_ID,
                "nonce-secret-123",
                Some(now),
                None,
            )
            .await
            .unwrap_err()
            .kind,
        OAuthErrorKind::IdTokenInvalid
    );
}

// =========================================================================
// 5. Concurrent single-flight refresh, in-place RT rotation, save failure,
//    missing RT on initial auth, and refresh/reauth/remove race
// =========================================================================

#[tokio::test]
async fn single_flight_refresh_rotates_in_place_and_handles_keychain_failure() {
    let tls = TestTlsMaterial::new(&["token.example.test"]);
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let return_new_rt = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let return_new_rt_srv = Arc::clone(&return_new_rt);

    let (addr, _srv) = spawn_https_server(tls.acceptor, move |_, body| {
        let count = hits_srv.fetch_add(1, Ordering::SeqCst) + 1;
        // Brief delay to ensure concurrent callers pile up on the single-flight lock.
        std::thread::sleep(Duration::from_millis(40));
        let is_auth_code = body.contains("grant_type=authorization_code");
        let resp_json = if is_auth_code && !return_new_rt_srv.load(Ordering::SeqCst) {
            serde_json::json!({
                "token_type": "Bearer",
                "access_token": format!("at-{count}"),
                "expires_in": 3600,
                "scope": format!("{MICROSOFT_SCOPE_IMAP} {MICROSOFT_SCOPE_SMTP}")
            })
        } else if return_new_rt_srv.load(Ordering::SeqCst) {
            serde_json::json!({
                "token_type": "Bearer",
                "access_token": format!("at-{count}"),
                "refresh_token": format!("rt-rotated-{count}"),
                "expires_in": 3600,
                "scope": format!("{MICROSOFT_SCOPE_IMAP} {MICROSOFT_SCOPE_SMTP}")
            })
        } else {
            serde_json::json!({
                "token_type": "Bearer",
                "access_token": format!("at-{count}"),
                "expires_in": 3600,
                "scope": format!("{MICROSOFT_SCOPE_IMAP} {MICROSOFT_SCOPE_SMTP}")
            })
        };
        let payload = resp_json.to_string();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            payload.len(),
            payload
        )
        .into_bytes()
    })
    .await;

    let mut spec = OAuth2ProviderSpec::microsoft();
    spec.token_endpoint = OAuthHttpsEndpoint::new("token.example.test", addr.port(), "/token")
        .with_connect_host_override("127.0.0.1");
    spec.extra_root_ca_der = Some(tls.ca_der);

    let store = Arc::new(MemoryCredentialStore::new());
    let account_id = generate_account_id();
    let rt_key = CredentialKey::new(&account_id, CredentialRole::OAuthRefresh, 1);
    store.save(&rt_key, b"rt-initial").unwrap();

    let service = Arc::new(OAuthTokenService::new(
        Arc::new(OAuth2ProviderRegistry::from_specs([spec.clone()])),
        store.clone(),
        None,
    ));
    let oauth_ref = OAuthAccountRef {
        provider: MICROSOFT_PROVIDER_ID.into(),
        client_id: TEST_CLIENT_ID.into(),
        issuer: format!("https://login.microsoftonline.com/{TEST_TENANT_ID}/v2.0"),
        subject: "sub-1".into(),
        credential_generation: 1,
    };

    // 8 concurrent IMAP + SMTP refreshes -> MUST collapse to 1 upstream request & 1 in-place RT update!
    let mut handles = Vec::new();
    for idx in 0..8 {
        let svc = Arc::clone(&service);
        let acct = account_id.clone();
        let oref = oauth_ref.clone();
        let scope = if idx % 2 == 0 {
            OAuthMailScope::Imap
        } else {
            OAuthMailScope::Smtp
        };
        handles.push(tokio::spawn(async move {
            svc.get_access_token(&acct, &oref, scope).await.unwrap()
        }));
    }
    let mut tokens = Vec::new();
    for h in handles {
        tokens.push(h.await.unwrap());
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1, "single-flight must make only 1 upstream call");
    assert!(tokens.iter().all(|t| t.as_str() == "at-1"));
    // Rotated in-place on the SAME credential_generation = 1.
    assert_eq!(store.load(&rt_key).unwrap().expose(), b"rt-rotated-1");
    assert_eq!(store.list_attrs().unwrap().len(), 1);

    // Keychain save failure preserves old RT and does NOT publish memory cache!
    service.purge_account(&account_id).await;
    store.set_save_failure(true);
    let err = service
        .get_access_token(&account_id, &oauth_ref, OAuthMailScope::Imap)
        .await
        .unwrap_err();
    assert_eq!(err.kind, OAuthErrorKind::CredentialLocked);
    assert_eq!(store.load(&rt_key).unwrap().expose(), b"rt-rotated-1", "old RT preserved");
    store.set_save_failure(false);

    // Upstream omitting new refresh_token keeps old RT intact.
    return_new_rt.store(false, Ordering::SeqCst);
    let token = service
        .get_access_token(&account_id, &oauth_ref, OAuthMailScope::Imap)
        .await
        .unwrap();
    assert_eq!(token.as_str(), "at-3");
    assert_eq!(store.load(&rt_key).unwrap().expose(), b"rt-rotated-1");

    // Initial authorization_code exchange lacking refresh_token fails clearly.
    let init_err = exchange_authorization_code(
        &spec,
        TEST_CLIENT_ID,
        "auth-code",
        "http://127.0.0.1:12345",
        "pkce-verifier",
        None,
        None,
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert_eq!(init_err.kind, OAuthErrorKind::MissingRefreshToken);
}

// =========================================================================
// 6. IMAP 993 real untagged greeting + XOAUTH2 (non-hanging!), error challenge,
//    IMAP disabled, infinite continuation deadline
// =========================================================================

#[derive(Clone, Copy)]
enum FakeImapXoauthMode {
    Success,
    ErrorChallengeThenNo,
    ImapDisabled,
    InfiniteContinuation,
}

async fn spawn_tls_imap_xoauth2_server(
    tls: tokio_rustls::TlsAcceptor,
    expected_user: &'static str,
    expected_token: &'static str,
    mode: FakeImapXoauthMode,
) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let observed_srv = Arc::clone(&observed);
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let tls = tls.clone();
            let observed = Arc::clone(&observed_srv);
            tokio::spawn(async move {
                let Ok(stream) = tls.accept(tcp).await else {
                    return;
                };
                let (r, mut w) = tokio::io::split(stream);
                // Real 993 IMAP server ALWAYS sends untagged greeting immediately after TLS!
                if w.write_all(b"* OK [CAPABILITY IMAP4rev1 AUTH=XOAUTH2 IDLE] outlook-fake ready\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                    line.clear();
                    observed.lock().unwrap().push(trimmed.clone());
                    let parts: Vec<&str> = trimmed.split_whitespace().collect();
                    let (Some(tag), Some(cmd)) = (parts.first(), parts.get(1)) else {
                        continue;
                    };
                    match cmd.to_ascii_uppercase().as_str() {
                        "AUTHENTICATE" => {
                            let _ = w.write_all(b"+ \r\n").await;
                            let mut b64_line = String::new();
                            if reader.read_line(&mut b64_line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let decoded = base64::engine::general_purpose::STANDARD
                                .decode(b64_line.trim_end_matches(['\r', '\n']))
                                .unwrap_or_default();
                            let expected = format!(
                                "user={expected_user}\x01auth=Bearer {expected_token}\x01\x01"
                            );
                            match mode {
                                FakeImapXoauthMode::Success => {
                                    if decoded == expected.as_bytes() {
                                        let _ = w
                                            .write_all(format!("{tag} OK AUTHENTICATE completed\r\n").as_bytes())
                                            .await;
                                    } else {
                                        let _ = w
                                            .write_all(format!("{tag} NO bad xoauth2 payload\r\n").as_bytes())
                                            .await;
                                    }
                                }
                                FakeImapXoauthMode::ErrorChallengeThenNo => {
                                    let err_b64 = base64::engine::general_purpose::STANDARD
                                        .encode(br#"{"status":"401","schemes":"Bearer"}"#);
                                    let _ = w
                                        .write_all(format!("+ {err_b64}\r\n").as_bytes())
                                        .await;
                                    // Expect empty client ack line
                                    let mut ack = String::new();
                                    let _ = reader.read_line(&mut ack).await;
                                    let _ = w
                                        .write_all(format!("{tag} NO AUTHENTICATE failed\r\n").as_bytes())
                                        .await;
                                }
                                FakeImapXoauthMode::ImapDisabled => {
                                    let _ = w
                                        .write_all(
                                            format!(
                                                "{tag} NO User is authenticated but not connected.\r\n"
                                            )
                                            .as_bytes(),
                                        )
                                        .await;
                                }
                                FakeImapXoauthMode::InfiniteContinuation => {
                                    for _ in 0..32 {
                                        if w.write_all(b"+ e30=\r\n").await.is_err() {
                                            return;
                                        }
                                        let mut ack = String::new();
                                        if reader.read_line(&mut ack).await.unwrap_or(0) == 0 {
                                            return;
                                        }
                                        tokio::time::sleep(Duration::from_millis(50)).await;
                                    }
                                }
                            }
                        }
                        "SELECT" => {
                            let _ = w
                                .write_all(
                                    format!(
                                        "* 0 EXISTS\r\n* OK [UIDVALIDITY 1] ok\r\n{tag} OK [READ-WRITE] SELECT completed\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await;
                        }
                        "CAPABILITY" => {
                            let _ = w
                                .write_all(
                                    format!("* CAPABILITY IMAP4rev1 IDLE\r\n{tag} OK CAPABILITY completed\r\n")
                                        .as_bytes(),
                                )
                                .await;
                        }
                        "LOGOUT" => {
                            let _ = w
                                .write_all(format!("* BYE\r\n{tag} OK LOGOUT completed\r\n").as_bytes())
                                .await;
                            return;
                        }
                        _ => {
                            let _ = w.write_all(format!("{tag} OK done\r\n").as_bytes()).await;
                        }
                    }
                }
            });
        }
    });
    (port, observed)
}

#[tokio::test]
async fn imap_993_greeting_and_xoauth2_succeed_and_handle_error_challenges() {
    std::env::set_var("MAILD_TEST_ACCEPT_INVALID_CERTS", "1");
    let tls = TestTlsMaterial::new(&["127.0.0.1"]);

    // 1. Real 993 greeting + XOAUTH2 success (must complete rapidly, never hang!).
    let (ok_port, _) = spawn_tls_imap_xoauth2_server(
        tls.acceptor.clone(),
        "alice@outlook.com",
        "token-abc-123",
        FakeImapXoauthMode::Success,
    )
    .await;
    let outcome = probe_incoming(
        IncomingProbe {
            server: "127.0.0.1",
            port: ok_port,
            security: SecurityMode::Implicit,
            username: "alice@outlook.com",
            secret: b"token-abc-123",
            mailbox: "INBOX",
            idle: true,
            auth: AuthMethod::OAuth2,
        },
        Duration::from_secs(3),
    )
    .await;
    assert!(outcome.ok, "993 IMAP XOAUTH2 must succeed without hanging: {outcome:?}");
    assert_eq!(outcome.stage, ProbeStage::Ready);

    // 2. Error challenge (+ base64-json -> empty ack -> tagged NO) terminates cleanly.
    let (err_port, _) = spawn_tls_imap_xoauth2_server(
        tls.acceptor.clone(),
        "alice@outlook.com",
        "token-abc-123",
        FakeImapXoauthMode::ErrorChallengeThenNo,
    )
    .await;
    let err_out = probe_incoming(
        IncomingProbe {
            server: "127.0.0.1",
            port: err_port,
            security: SecurityMode::Implicit,
            username: "alice@outlook.com",
            secret: b"token-abc-123",
            mailbox: "INBOX",
            idle: true,
            auth: AuthMethod::OAuth2,
        },
        Duration::from_secs(3),
    )
    .await;
    assert!(!err_out.ok);
    assert_eq!(err_out.stage, ProbeStage::Auth);
    assert!(!err_out.detail.contains("401"));

    // 3. Exchange IMAP disabled surfaces dedicated fixed message.
    let (dis_port, _) = spawn_tls_imap_xoauth2_server(
        tls.acceptor.clone(),
        "alice@outlook.com",
        "token-abc-123",
        FakeImapXoauthMode::ImapDisabled,
    )
    .await;
    let dis_out = probe_incoming(
        IncomingProbe {
            server: "127.0.0.1",
            port: dis_port,
            security: SecurityMode::Implicit,
            username: "alice@outlook.com",
            secret: b"token-abc-123",
            mailbox: "INBOX",
            idle: true,
            auth: AuthMethod::OAuth2,
        },
        Duration::from_secs(3),
    )
    .await;
    assert!(!dis_out.ok);
    assert_eq!(dis_out.stage, ProbeStage::Auth);
    assert!(dis_out.detail.contains("未启用 IMAP"), "{}", dis_out.detail);

    // 4. Infinite continuation server terminates at deadline without hanging.
    let (loop_port, _) = spawn_tls_imap_xoauth2_server(
        tls.acceptor,
        "alice@outlook.com",
        "token-abc-123",
        FakeImapXoauthMode::InfiniteContinuation,
    )
    .await;
    let loop_out = probe_incoming(
        IncomingProbe {
            server: "127.0.0.1",
            port: loop_port,
            security: SecurityMode::Implicit,
            username: "alice@outlook.com",
            secret: b"token-abc-123",
            mailbox: "INBOX",
            idle: true,
            auth: AuthMethod::OAuth2,
        },
        Duration::from_millis(400),
    )
    .await;
    assert!(!loop_out.ok);
}

// =========================================================================
// 7. SMTP AUTH XOAUTH2: long JWT (>512B), `334 ` & bare `334`, error 334->535,
//    direct 535, org SMTP AUTH disabled, repeated 334, NO PLAIN fallback
// =========================================================================

#[derive(Clone, Copy)]
enum FakeSmtpXoauthMode {
    SuccessSpaced334,
    SuccessBare334,
    Error334Then535,
    Direct535,
    OrgSmtpDisabled535,
    Repeated334,
    PlainOnlyNoXoauth2,
}

async fn spawn_starttls_smtp_xoauth2_server(
    tls: tokio_rustls::TlsAcceptor,
    expected_user: String,
    expected_token: String,
    mode: FakeSmtpXoauthMode,
) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen_cmds = Arc::new(Mutex::new(Vec::new()));
    let seen_srv = Arc::clone(&seen_cmds);

    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let tls = tls.clone();
            let expected_user = expected_user.clone();
            let expected_token = expected_token.clone();
            let seen = Arc::clone(&seen_srv);
            tokio::spawn(async move {
                // Plaintext greeting + EHLO + STARTTLS
                if tcp.write_all(b"220 smtp.fake ESMTP\r\n").await.is_err() {
                    return;
                }
                async fn read_plain_line(s: &mut tokio::net::TcpStream) -> String {
                    let mut line = Vec::new();
                    let mut b = [0u8; 1];
                    while s.read(&mut b).await.unwrap_or(0) > 0 {
                        if b[0] == b'\n' {
                            break;
                        }
                        line.push(b[0]);
                    }
                    String::from_utf8_lossy(&line)
                        .trim_end_matches('\r')
                        .to_string()
                }
                let _ehlo1 = read_plain_line(&mut tcp).await;
                let _ = tcp
                    .write_all(b"250-smtp.fake\r\n250 STARTTLS\r\n")
                    .await;
                let st = read_plain_line(&mut tcp).await;
                if !st.eq_ignore_ascii_case("STARTTLS") {
                    return;
                }
                let _ = tcp.write_all(b"220 Ready to start TLS\r\n").await;
                let Ok(stream) = tls.accept(tcp).await else {
                    return;
                };
                let (r, mut w) = tokio::io::split(stream);
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let cmd = line.trim_end_matches(['\r', '\n']).to_string();
                    line.clear();
                    let upper = cmd.to_ascii_uppercase();
                    seen.lock().unwrap().push(cmd.clone());
                    if upper.starts_with("EHLO") {
                        let auth_line = match mode {
                            FakeSmtpXoauthMode::PlainOnlyNoXoauth2 => {
                                b"250-smtp.fake\r\n250 AUTH PLAIN LOGIN\r\n".as_slice()
                            }
                            _ => b"250-smtp.fake\r\n250 AUTH LOGIN XOAUTH2\r\n".as_slice(),
                        };
                        let _ = w.write_all(auth_line).await;
                    } else if upper == "AUTH XOAUTH2" {
                        let challenge = match mode {
                            FakeSmtpXoauthMode::SuccessBare334 => b"334\r\n".as_slice(),
                            _ => b"334 \r\n".as_slice(),
                        };
                        let _ = w.write_all(challenge).await;
                        let mut b64_line = String::new();
                        if reader.read_line(&mut b64_line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let raw_b64 = b64_line.trim_end_matches(['\r', '\n']);
                        // Must be a single unwrapped Base64 line!
                        assert!(!raw_b64.contains('\r') && !raw_b64.contains('\n'));
                        let decoded = base64::engine::general_purpose::STANDARD
                            .decode(raw_b64)
                            .unwrap_or_default();
                        let expected = format!(
                            "user={expected_user}\x01auth=Bearer {expected_token}\x01\x01"
                        );
                        match mode {
                            FakeSmtpXoauthMode::SuccessSpaced334
                            | FakeSmtpXoauthMode::SuccessBare334 => {
                                if decoded == expected.as_bytes() {
                                    let _ = w.write_all(b"235 2.7.0 Authentication successful\r\n").await;
                                } else {
                                    let _ = w.write_all(b"535 5.7.3 Mismatch\r\n").await;
                                }
                            }
                            FakeSmtpXoauthMode::Error334Then535 => {
                                let _ = w.write_all(b"334 eyJzdGF0dXMiOiI0MDEifQ==\r\n").await;
                                let mut empty_ack = String::new();
                                let _ = reader.read_line(&mut empty_ack).await;
                                assert_eq!(empty_ack, "\r\n");
                                let _ = w.write_all(b"535 5.7.3 Authentication unsuccessful\r\n").await;
                            }
                            FakeSmtpXoauthMode::Direct535 => {
                                let _ = w.write_all(b"535 5.7.3 Authentication unsuccessful\r\n").await;
                            }
                            FakeSmtpXoauthMode::OrgSmtpDisabled535 => {
                                let _ = w
                                    .write_all(
                                        b"535 5.7.139 Authentication unsuccessful, SmtpClientAuthentication is disabled for the Tenant.\r\n",
                                    )
                                    .await;
                            }
                            FakeSmtpXoauthMode::Repeated334 => {
                                let _ = w.write_all(b"334 eyJzdGF0dXMiOiI0MDEifQ==\r\n").await;
                                let mut empty_ack = String::new();
                                let _ = reader.read_line(&mut empty_ack).await;
                                let _ = w.write_all(b"334 eyJzdGF0dXMiOiI0MDEifQ==\r\n").await;
                            }
                            FakeSmtpXoauthMode::PlainOnlyNoXoauth2 => {
                                let _ = w.write_all(b"504 Unrecognized\r\n").await;
                            }
                        }
                    } else if upper.starts_with("MAIL FROM") || upper.starts_with("RCPT TO") {
                        let _ = w.write_all(b"250 OK\r\n").await;
                    } else if upper == "DATA" {
                        let _ = w.write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n").await;
                        let mut data_line = String::new();
                        while reader.read_line(&mut data_line).await.unwrap_or(0) > 0 {
                            let done = data_line == ".\r\n";
                            data_line.clear();
                            if done {
                                break;
                            }
                        }
                        let _ = w.write_all(b"250 2.0.0 Queued\r\n").await;
                    } else if upper == "QUIT" {
                        let _ = w.write_all(b"221 Bye\r\n").await;
                        return;
                    }
                }
            });
        }
    });
    (port, seen_cmds)
}

#[tokio::test]
async fn smtp_xoauth2_handles_long_jwt_both_334_formats_errors_and_never_falls_back_to_plain() {
    std::env::set_var("MAILD_TEST_ACCEPT_INVALID_CERTS", "1");
    let tls = TestTlsMaterial::new(&["127.0.0.1"]);
    // >512 bytes JWT (2 KiB Microsoft-sized token)
    let long_jwt = format!("eyJhbGciOiJSUzI1NiJ9.{}.sig", "A".repeat(2048));

    // 1. Both `334 ` and bare 3-byte `334` succeed with 2 KiB JWT across Transport & Probe!
    for mode in [
        FakeSmtpXoauthMode::SuccessSpaced334,
        FakeSmtpXoauthMode::SuccessBare334,
    ] {
        let (port, _) = spawn_starttls_smtp_xoauth2_server(
            tls.acceptor.clone(),
            "alice@outlook.com".into(),
            long_jwt.clone(),
            mode,
        )
        .await;

        let transport = Transport::from_config(TransportConfig {
            server: "127.0.0.1".into(),
            port,
            username: "alice@outlook.com".into(),
            password: long_jwt.clone(),
            tls: "starttls".into(),
            accept_invalid_certs: true,
            auth: AuthMethod::OAuth2,
        });
        transport
            .send("alice@outlook.com", "bob@example.test", "OAuth2 test", "hello")
            .await
            .expect("SMTP XOAUTH2 send must succeed with >512B JWT");

        let probe_res = probe_outgoing(
            OutgoingProbe {
                server: "127.0.0.1",
                port,
                security: SecurityMode::StartTls,
                username: "alice@outlook.com",
                secret: Some(long_jwt.as_bytes()),
                auth: AuthMethod::OAuth2,
            },
            Duration::from_secs(5),
        )
        .await;
        assert!(probe_res.ok, "SMTP XOAUTH2 probe must succeed: {probe_res:?}");
    }

    // 2. Error 334 -> empty CRLF -> 535, direct 535, repeated 334 disconnect.
    for mode in [
        FakeSmtpXoauthMode::Error334Then535,
        FakeSmtpXoauthMode::Direct535,
        FakeSmtpXoauthMode::Repeated334,
    ] {
        let (port, _) = spawn_starttls_smtp_xoauth2_server(
            tls.acceptor.clone(),
            "alice@outlook.com".into(),
            long_jwt.clone(),
            mode,
        )
        .await;
        let out = probe_outgoing(
            OutgoingProbe {
                server: "127.0.0.1",
                port,
                security: SecurityMode::StartTls,
                username: "alice@outlook.com",
                secret: Some(long_jwt.as_bytes()),
                auth: AuthMethod::OAuth2,
            },
            Duration::from_secs(5),
        )
        .await;
        assert!(!out.ok);
        assert_eq!(out.stage, ProbeStage::Auth);
    }

    // 3. Exchange Online org SMTP AUTH disabled (`535 5.7.139`).
    let (dis_port, _) = spawn_starttls_smtp_xoauth2_server(
        tls.acceptor.clone(),
        "alice@contoso.com".into(),
        long_jwt.clone(),
        FakeSmtpXoauthMode::OrgSmtpDisabled535,
    )
    .await;
    let dis_out = probe_outgoing(
        OutgoingProbe {
            server: "127.0.0.1",
            port: dis_port,
            security: SecurityMode::StartTls,
            username: "alice@contoso.com",
            secret: Some(long_jwt.as_bytes()),
            auth: AuthMethod::OAuth2,
        },
        Duration::from_secs(5),
    )
    .await;
    assert!(!dis_out.ok);
    assert_eq!(dis_out.stage, ProbeStage::Auth);
    assert!(
        dis_out.detail.contains("SMTP AUTH"),
        "expected SMTP AUTH disabled guidance, got: {}",
        dis_out.detail
    );

    // 4. NO PLAIN fallback when EHLO only offers PLAIN/LOGIN!
    let (plain_port, seen_cmds) = spawn_starttls_smtp_xoauth2_server(
        tls.acceptor,
        "alice@outlook.com".into(),
        long_jwt.clone(),
        FakeSmtpXoauthMode::PlainOnlyNoXoauth2,
    )
    .await;
    let no_fb = Transport::from_config(TransportConfig {
        server: "127.0.0.1".into(),
        port: plain_port,
        username: "alice@outlook.com".into(),
        password: long_jwt.clone(),
        tls: "starttls".into(),
        accept_invalid_certs: true,
        auth: AuthMethod::OAuth2,
    })
    .send("alice@outlook.com", "bob@example.test", "test", "body")
    .await
    .unwrap_err();
    assert!(no_fb.contains("XOAUTH2"), "{no_fb}");
    let cmds = seen_cmds.lock().unwrap().clone();
    assert!(
        !cmds.iter().any(|c| c.to_ascii_uppercase().starts_with("AUTH PLAIN")
            || c.to_ascii_uppercase().starts_with("AUTH LOGIN")),
        "OAuth2 account MUST NEVER attempt AUTH PLAIN or LOGIN: {cmds:?}"
    );

    // 5. Plaintext (`none`) SMTP rejected for OAuth2!
    let plaintext_err = Transport::from_config(TransportConfig {
        server: "127.0.0.1".into(),
        port: plain_port,
        username: "alice@outlook.com".into(),
        password: long_jwt,
        tls: "none".into(),
        accept_invalid_certs: false,
        auth: AuthMethod::OAuth2,
    })
    .send("alice@outlook.com", "bob@example.test", "test", "body")
    .await
    .unwrap_err();
    assert!(plaintext_err.contains("明文"), "{plaintext_err}");
}

// =========================================================================
// 8. Revocation (`invalid_grant`) halts background/sync/send retries & emits
//    NeedsCredentials ONCE; re-authorization recovers cleanly; remove deletes RT
// =========================================================================

#[tokio::test]
async fn revocation_halts_all_retries_emits_needs_credentials_once_and_recovers_on_reauth() {
    std::env::set_var("MAILD_TEST_ACCEPT_INVALID_CERTS", "1");
    let token_tls = TestTlsMaterial::new(&["token.example.test"]);
    let mail_tls = TestTlsMaterial::new(&["127.0.0.1"]);

    let (imap_port, _) = spawn_tls_imap_xoauth2_server(
        mail_tls.acceptor.clone(),
        "alice@outlook.com",
        "at-recovered",
        FakeImapXoauthMode::Success,
    )
    .await;
    let (smtp_port, _) = spawn_starttls_smtp_xoauth2_server(
        mail_tls.acceptor,
        "alice@outlook.com".into(),
        "at-recovered".into(),
        FakeSmtpXoauthMode::SuccessBare334,
    )
    .await;

    let token_hits = Arc::new(AtomicUsize::new(0));
    let token_hits_srv = Arc::clone(&token_hits);
    let (token_addr, _token_srv) = spawn_https_server(token_tls.acceptor, move |_, body| {
        token_hits_srv.fetch_add(1, Ordering::SeqCst);
        if body.contains("refresh_token=rt-revoked") {
            let payload = serde_json::json!({
                "error": "invalid_grant",
                "error_description": "SENTINEL_ERROR_DESC_MUST_NOT_LEAK"
            })
            .to_string();
            format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            )
            .into_bytes()
        } else {
            let payload = serde_json::json!({
                "token_type": "Bearer",
                "access_token": "at-recovered",
                "refresh_token": "rt-fresh-2",
                "expires_in": 3600,
                "scope": format!("{MICROSOFT_SCOPE_IMAP} {MICROSOFT_SCOPE_SMTP}")
            })
            .to_string();
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            )
            .into_bytes()
        }
    })
    .await;

    let mut spec = OAuth2ProviderSpec::microsoft();
    spec.token_endpoint = OAuthHttpsEndpoint::new("token.example.test", token_addr.port(), "/token")
        .with_connect_host_override("127.0.0.1");
    spec.approved_imap_endpoints = vec![ApprovedEndpoint::new("127.0.0.1", imap_port, SecurityMode::Implicit)];
    spec.approved_smtp_endpoints = vec![ApprovedEndpoint::new("127.0.0.1", smtp_port, SecurityMode::StartTls)];
    spec.extra_root_ca_der = Some(token_tls.ca_der);
    let registry = Arc::new(OAuth2ProviderRegistry::from_specs([spec]));

    let dir = secure_dir();
    let catalog_path = dir.path().join("accounts.toml");
    let store = Arc::new(MemoryCredentialStore::new());
    let id = generate_account_id();

    let mut profile = sample_ms_oauth_profile(&id, "127.0.0.1");
    profile.incoming = IncomingSettings::Imap {
        server: "127.0.0.1".into(),
        port: imap_port,
        security: SecurityMode::Implicit,
        username: "alice@outlook.com".into(),
        mailbox: "INBOX".into(),
        idle: true,
        poll_secs: 60,
        auth: AuthMethod::OAuth2,
    };
    profile.outgoing = Some(OutgoingSettings::Smtp {
        server: "127.0.0.1".into(),
        port: smtp_port,
        security: SecurityMode::StartTls,
        username: "alice@outlook.com".into(),
        credential: CredentialSharing::Incoming,
        auth: AuthMethod::OAuth2,
    });

    // Seed both an active RT (gen 1) and an orphaned oauth_refresh entry (gen 99).
    let key_gen1 = CredentialKey::new(&id, CredentialRole::OAuthRefresh, 1);
    let key_orphan = CredentialKey::new(&id, CredentialRole::OAuthRefresh, 99);
    store.save(&key_gen1, b"rt-revoked").unwrap();
    store.save(&key_orphan, b"rt-orphan").unwrap();

    let mut catalog = AccountCatalog::empty();
    catalog.profiles.push(profile.clone());
    save_catalog_with_oauth_registry(&catalog_path, &catalog, &registry).unwrap();

    let ctx = Context::new();
    let reauth_events = Arc::new(AtomicUsize::new(0));
    let reauth_events_sub = Arc::clone(&reauth_events);
    let _sub = ctx.on_emit::<AccountState>(move |info| {
        assert!(!info.detail.contains("SENTINEL_ERROR_DESC_MUST_NOT_LEAK"));
        assert!(!info.server_detail.contains("SENTINEL_ERROR_DESC_MUST_NOT_LEAK"));
        if info.detail_code == Some(AccountDetailCode::OAuthReauthRequired) {
            reauth_events_sub.fetch_add(1, Ordering::SeqCst);
        }
    });

    let accounts = Arc::new(Accounts::empty());
    let manager = AccountManager::start_with_store_and_oauth(
        &ctx,
        ManagedAccountsOptions {
            catalog_path: catalog_path.clone(),
        },
        catalog,
        accounts.clone(),
        Vec::new(),
        store.clone(),
        registry.clone(),
    )
    .unwrap();

    // Orphan oauth_refresh entry was swept at startup; active gen 1 preserved.
    assert!(!store.contains(&key_orphan).unwrap());
    assert!(store.contains(&key_gen1).unwrap());

    // Wait for background receive to hit `invalid_grant` and emit OAuthReauthRequired.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while reauth_events.load(Ordering::SeqCst) == 0 {
        assert!(tokio::time::Instant::now() < deadline, "expected OAuthReauthRequired event");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Profiles view MUST project `needs_credentials` even though RT item still exists in Keychain!
    let view = manager.profiles_view(false).into_iter().find(|p| p.id == id).unwrap();
    assert_eq!(view.runtime.state, "needs_credentials");
    assert_eq!(
        view.runtime.detail_code,
        Some(AccountDetailCode::OAuthReauthRequired)
    );

    let hits_after_revoke = token_hits.load(Ordering::SeqCst);
    assert_eq!(hits_after_revoke, 1, "must only call token endpoint once before halting");

    // Manual sync trigger and repeated send attempts MUST NOT hit token endpoint again!
    let receive = accounts.snapshot()[0].2.clone();
    receive.trigger_sync();
    for _ in 0..3 {
        let send_err = manager
            .send_from_account(&id, "bob@example.test", "subject", "body")
            .await
            .unwrap_err();
        assert!(matches!(send_err, ManagerError::Credential(_)), "{send_err:?}");
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        token_hits.load(Ordering::SeqCst),
        hits_after_revoke,
        "revocation must stop ALL background, manual sync, and send refresh retries"
    );
    assert_eq!(
        reauth_events.load(Ordering::SeqCst),
        1,
        "must emit OAuthReauthRequired notification exactly ONCE"
    );

    // Re-authorization with new RT (gen 2) recovers runtime, deletes gen 1 RT, and allows send!
    let updated = manager
        .rotate_oauth_credential(
            &id,
            1,
            OAuthAccountRef {
                provider: MICROSOFT_PROVIDER_ID.into(),
                client_id: TEST_CLIENT_ID.into(),
                issuer: format!("https://login.microsoftonline.com/{TEST_TENANT_ID}/v2.0"),
                subject: "sub-1".into(),
                credential_generation: 2,
            },
            b"rt-fresh-1",
        )
        .await
        .expect("reauthorization must succeed");
    assert_eq!(updated.revision, 2);
    assert!(!store.contains(&key_gen1).unwrap(), "old generation cleaned up");
    let key_gen2 = CredentialKey::new(&id, CredentialRole::OAuthRefresh, 2);
    assert!(store.contains(&key_gen2).unwrap());

    let new_receive = accounts.snapshot()[0].2.clone();
    tokio::time::timeout(Duration::from_secs(5), new_receive.wait_online())
        .await
        .expect("reauthorized account must come back online");

    manager
        .send_from_account(&id, "bob@example.test", "after reauth", "works!")
        .await
        .expect("SMTP send must work after reauthorization");

    // Remove account cleans up OAuthRefresh Keychain item and clears `oauth` on archived profile.
    let outcome = manager.remove_account(&id, 2).await.unwrap();
    assert!(outcome.archived);
    assert!(outcome.credentials_deleted);
    assert!(!store.contains(&key_gen2).unwrap());

    ctx.dispose().await;
}

// =========================================================================
// 9. Test-only Gmail OAuth2ProviderSpec proves zero schema change needed
// =========================================================================

#[test]
fn test_only_gmail_provider_works_with_zero_catalog_schema_changes() {
    let gmail_spec = OAuth2ProviderSpec {
        id: "gmail".into(),
        display_name: "Gmail (Test Only)".into(),
        authorize_endpoint: OAuthHttpsEndpoint::new(
            "accounts.google.com",
            443,
            "/o/oauth2/v2/auth",
        ),
        token_endpoint: OAuthHttpsEndpoint::new("oauth2.googleapis.com", 443, "/token"),
        jwks_endpoint: OAuthHttpsEndpoint::new("www.googleapis.com", 443, "/oauth2/v3/certs"),
        issuer_policy: IssuerPolicy::Exact(vec![
            "https://accounts.google.com".into(),
            "accounts.google.com".into(),
        ]),
        default_client_id: Some("gmail-test-client.apps.googleusercontent.com".into()),
        client_id_env_var: None,
        client_id_format: ClientIdFormat::NonEmptyAscii,
        scopes: vec!["https://mail.google.com/".into(), "openid".into()],
        required_imap_scope: "https://mail.google.com/".into(),
        required_smtp_scope: "https://mail.google.com/".into(),
        approved_imap_endpoints: vec![ApprovedEndpoint::new(
            "imap.gmail.com",
            993,
            SecurityMode::Implicit,
        )],
        approved_smtp_endpoints: vec![
            ApprovedEndpoint::new("smtp.gmail.com", 465, SecurityMode::Implicit),
            ApprovedEndpoint::new("smtp.gmail.com", 587, SecurityMode::StartTls),
        ],
        extra_root_ca_der: None,
    };

    let id = generate_account_id();
    let gmail_profile = AccountProfile {
        id: id.clone(),
        revision: 1,
        display_name: "Gmail Test".into(),
        address: "alice@gmail.com".into(),
        enabled: true,
        archived_at: None,
        incoming_credential_revision: None,
        outgoing_credential_revision: None,
        oauth: Some(OAuthAccountRef {
            provider: "gmail".into(),
            client_id: "gmail-test-client.apps.googleusercontent.com".into(),
            issuer: "https://accounts.google.com".into(),
            subject: "10769150350006150715113082367".into(),
            credential_generation: 1,
        }),
        incoming: IncomingSettings::Imap {
            server: "imap.gmail.com".into(),
            port: 993,
            security: SecurityMode::Implicit,
            username: "alice@gmail.com".into(),
            mailbox: "INBOX".into(),
            idle: true,
            poll_secs: 60,
            auth: AuthMethod::OAuth2,
        },
        outgoing: Some(OutgoingSettings::Smtp {
            server: "smtp.gmail.com".into(),
            port: 465,
            security: SecurityMode::Implicit,
            username: "alice@gmail.com".into(),
            credential: CredentialSharing::Incoming,
            auth: AuthMethod::OAuth2,
        }),
    };

    // Production builtin registry still rejects Gmail (PR 1–3 only enable Microsoft).
    assert!(validate_profile(&gmail_profile).is_err());

    // With Gmail spec registered, the exact same v3 catalog schema saves & reloads cleanly!
    let mut registry = OAuth2ProviderRegistry::builtin();
    registry.insert(gmail_spec);
    let dir = secure_dir();
    let path = dir.path().join("accounts.toml");
    let mut catalog = AccountCatalog::empty();
    catalog.profiles.push(gmail_profile);
    save_catalog_with_oauth_registry(&path, &catalog, &registry).unwrap();
    let loaded = load_catalog_with_oauth_registry(&path, &registry)
        .unwrap()
        .unwrap();
    assert_eq!(loaded, catalog);
}

// =========================================================================
// 10. Autodiscover Outlook personal vs Microsoft 365 metadata
// =========================================================================

#[test]
fn autodiscover_distinguishes_outlook_personal_and_m365_while_keeping_notice() {
    let personal = detect_from_address("alice@outlook.com").unwrap();
    assert_eq!(personal.provider_id, "outlook");
    assert_eq!(personal.incoming.server, "outlook.office365.com");
    assert_eq!(personal.incoming.port, 993);
    assert_eq!(personal.outgoing.server, "smtp-mail.outlook.com");
    assert_eq!(personal.outgoing.port, 587);
    assert_eq!(personal.outgoing.security, SecurityMode::StartTls);
    assert_eq!(personal.auth_kind, AuthGuideKind::OAuth2RequiredNotice);

    let m365 = list_presets()
        .into_iter()
        .find(|p| p.provider_id == "microsoft_365")
        .expect("microsoft_365 preset present");
    assert_eq!(m365.incoming.server, "outlook.office365.com");
    assert_eq!(m365.incoming.port, 993);
    assert_eq!(m365.outgoing.server, "smtp.office365.com");
    assert_eq!(m365.outgoing.port, 587);
    assert_eq!(m365.outgoing.security, SecurityMode::StartTls);
    assert_eq!(m365.auth_kind, AuthGuideKind::OAuth2RequiredNotice);

    assert_eq!(
        classify_microsoft_domain("alice@hotmail.com"),
        MicrosoftAccountClass::Personal
    );
    assert_eq!(
        classify_microsoft_domain("alice@contoso.com"),
        MicrosoftAccountClass::Microsoft365
    );
    let (_, p_smtp) = microsoft_endpoints(MicrosoftAccountClass::Personal);
    let (_, w_smtp) = microsoft_endpoints(MicrosoftAccountClass::Microsoft365);
    assert_eq!(p_smtp.server, "smtp-mail.outlook.com");
    assert_eq!(w_smtp.server, "smtp.office365.com");
}

// =========================================================================
// 11. Refresh vs remove_account race + 429 / 5xx / locked / missing-scope
// =========================================================================

#[tokio::test]
async fn refresh_remove_race_never_resurrects_deleted_keychain_item() {
    let token_tls = TestTlsMaterial::new(&["race.example.test"]);
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let token_port = listener.local_addr().unwrap().port();
    let acceptor = token_tls.acceptor.clone();
    tokio::spawn(async move {
        if let Ok((tcp, _)) = listener.accept().await {
            let Ok(mut s) = acceptor.accept(tcp).await else {
                return;
            };
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf).await;
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = release_rx.lock().await.take() {
                let _ = rx.await;
            }
            let payload = serde_json::json!({
                "token_type": "Bearer",
                "access_token": "at-late",
                "refresh_token": "rt-must-not-resurrect",
                "expires_in": 3600,
                "scope": format!("{MICROSOFT_SCOPE_IMAP} {MICROSOFT_SCOPE_SMTP}")
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            let _ = s.write_all(resp.as_bytes()).await;
            let _ = s.shutdown().await;
        }
    });

    let mut spec = OAuth2ProviderSpec::microsoft();
    spec.token_endpoint = OAuthHttpsEndpoint::new("race.example.test", token_port, "/token")
        .with_connect_host_override("127.0.0.1");
    spec.extra_root_ca_der = Some(token_tls.ca_der);
    let registry = Arc::new(OAuth2ProviderRegistry::from_specs([spec]));

    let dir = secure_dir();
    let catalog_path = dir.path().join("accounts.toml");
    let store = Arc::new(MemoryCredentialStore::new());
    let id = generate_account_id();
    let mut profile = sample_ms_oauth_profile(&id, "smtp-mail.outlook.com");
    profile.enabled = false; // Don't auto-mount receive; drive refresh explicitly.
    let key = CredentialKey::new(&id, CredentialRole::OAuthRefresh, 1);
    store.save(&key, b"rt-initial").unwrap();

    let mut catalog = AccountCatalog::empty();
    catalog.profiles.push(profile.clone());
    save_catalog_with_oauth_registry(&catalog_path, &catalog, &registry).unwrap();

    let ctx = Context::new();
    let manager = AccountManager::start_with_store_and_oauth(
        &ctx,
        ManagedAccountsOptions { catalog_path },
        catalog,
        Arc::new(Accounts::empty()),
        Vec::new(),
        store.clone(),
        registry,
    )
    .unwrap();

    // Mark profile active in-memory via set_account_enabled? Keep enabled=false so active_checker
    // returns false? Actually we want refresh to enter upstream while active, then remove_account
    // waits on account_lock and deletes it cleanly! Let's enable with an isolated service check:
    let oauth_ref = profile.oauth.clone().unwrap();
    let svc = manager.oauth_service().clone();
    // Override checker to allow this refresh to enter upstream, while remove_account acquires the
    // exact same account_lock and deletes the Keychain item after refresh finishes (no resurrection!).
    svc.set_active_generation_checker(Arc::new(|_, _| true));

    let acct_for_refresh = id.clone();
    let oref_for_refresh = oauth_ref.clone();
    let svc_for_refresh = svc.clone();
    let refresh_task = tokio::spawn(async move {
        svc_for_refresh
            .get_access_token(&acct_for_refresh, &oref_for_refresh, OAuthMailScope::Imap)
            .await
    });

    // Wait until refresh is actively inside the upstream HTTPS call holding account_lock.
    entered_rx.await.unwrap();

    // Start remove_account concurrently — it MUST serialize on account_lock!
    let mgr_for_remove = manager.clone();
    let id_for_remove = id.clone();
    let remove_task = tokio::spawn(async move { mgr_for_remove.remove_account(&id_for_remove, 1).await });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!remove_task.is_finished(), "remove_account must serialize on shared account_lock");

    // Release upstream response; refresh finishes, then remove_account runs and deletes the rotated item!
    let _ = release_tx.send(());
    let _ = refresh_task.await.unwrap().unwrap();
    let removed = remove_task.await.unwrap().unwrap();
    assert!(removed.archived);
    assert!(removed.credentials_deleted);
    assert!(
        !store.contains(&key).unwrap(),
        "Keychain item must stay deleted after concurrent refresh + remove"
    );

    ctx.dispose().await;
}

#[tokio::test]
async fn distinct_error_codes_for_keychain_locked_429_5xx_and_missing_scope() {
    let tls = TestTlsMaterial::new(&["errors.example.test"]);
    let mode = Arc::new(AtomicUsize::new(0));
    let mode_srv = Arc::clone(&mode);

    let (addr, _srv) = spawn_https_server(tls.acceptor, move |_, body| {
        // Verify persisted client_id is always sent verbatim (not affected by env).
        assert!(body.contains(&format!("client_id={TEST_CLIENT_ID}")));
        match mode_srv.load(Ordering::SeqCst) {
            0 => b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                .to_vec(),
            1 => b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                .to_vec(),
            _ => {
                // Missing SMTP.Send scope (only IMAP granted)
                let body = serde_json::json!({
                    "token_type": "Bearer",
                    "access_token": "at-imap-only",
                    "expires_in": 3600,
                    "scope": MICROSOFT_SCOPE_IMAP
                })
                .to_string();
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .into_bytes()
            }
        }
    })
    .await;

    let mut spec = OAuth2ProviderSpec::microsoft();
    spec.token_endpoint = OAuthHttpsEndpoint::new("errors.example.test", addr.port(), "/token")
        .with_connect_host_override("127.0.0.1");
    spec.extra_root_ca_der = Some(tls.ca_der);

    let store = Arc::new(MemoryCredentialStore::new());
    let acct = generate_account_id();
    store
        .save(&CredentialKey::new(&acct, CredentialRole::OAuthRefresh, 1), b"rt-1")
        .unwrap();
    let svc = OAuthTokenService::new(
        Arc::new(OAuth2ProviderRegistry::from_specs([spec])),
        store.clone(),
        None,
    );
    let oauth_ref = OAuthAccountRef {
        provider: MICROSOFT_PROVIDER_ID.into(),
        client_id: TEST_CLIENT_ID.into(),
        issuer: format!("https://login.microsoftonline.com/{TEST_TENANT_ID}/v2.0"),
        subject: "sub-err".into(),
        credential_generation: 1,
    };

    // 1. Keychain locked -> CredentialLocked
    store.set_load_failure(Some(CredentialErrorKind::Unavailable));
    let locked = svc
        .get_access_token(&acct, &oauth_ref, OAuthMailScope::Imap)
        .await
        .unwrap_err();
    assert_eq!(locked.kind, OAuthErrorKind::CredentialLocked);
    assert_eq!(locked.to_detail_code(), AccountDetailCode::CredentialLocked);
    store.set_load_failure(None);

    // 2. HTTP 429 -> RateLimited / OAuthRateLimited
    mode.store(0, Ordering::SeqCst);
    let e429 = svc
        .get_access_token(&acct, &oauth_ref, OAuthMailScope::Imap)
        .await
        .unwrap_err();
    assert_eq!(e429.kind, OAuthErrorKind::RateLimited);
    assert_eq!(e429.to_detail_code(), AccountDetailCode::OAuthRateLimited);

    // 3. HTTP 503 -> ProviderUnavailable / OAuthProviderUnavailable
    mode.store(1, Ordering::SeqCst);
    let e503 = svc
        .get_access_token(&acct, &oauth_ref, OAuthMailScope::Imap)
        .await
        .unwrap_err();
    assert_eq!(e503.kind, OAuthErrorKind::ProviderUnavailable);
    assert_eq!(
        e503.to_detail_code(),
        AccountDetailCode::OAuthProviderUnavailable
    );

    // 4. Missing SMTP scope -> IMAP succeeds, SMTP returns MissingScope / OAuthScopeMissing
    mode.store(2, Ordering::SeqCst);
    let imap_tok = svc
        .get_access_token(&acct, &oauth_ref, OAuthMailScope::Imap)
        .await
        .unwrap();
    assert_eq!(imap_tok.as_str(), "at-imap-only");
    let smtp_err = svc
        .get_access_token(&acct, &oauth_ref, OAuthMailScope::Smtp)
        .await
        .unwrap_err();
    assert_eq!(smtp_err.kind, OAuthErrorKind::MissingScope);
    assert_eq!(smtp_err.to_detail_code(), AccountDetailCode::OAuthScopeMissing);
}

