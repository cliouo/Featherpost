//! Hermetic PR 2 integration tests for Outlook / Microsoft 365 OAuth2 flow,
//! dedicated root-path (`GET /`) loopback callback listener, session-bound `oauth_grant_id`
//! RPCs, and `maildctl` (`featherpostctl`) single-`StreamConnection` CLI wizard.

#![cfg(unix)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use cordis::Context;
use maild::account_catalog::{
    load_catalog_with_oauth_registry, AccountCatalog, CredentialKey, CredentialRole, SecurityMode,
};
use maild::accounts::{AccountManager, Accounts, ManagedAccountsOptions};
use maild::api::{
    dispatch_with_origin, serve_unix, JsonRpcRequest, RequestOrigin,
    ACCOUNT_CONFLICT, CREDENTIAL_UNAVAILABLE, INVALID_REQUEST, METHOD_NOT_PERMITTED,
};
use maild::credential::{
    CredentialStore, MemoryCredentialStore, UnsupportedCredentialStore,
};
use maild::frontend::{FrontendBroker, FrontendConfig};
use maild::oauth::{
    ApprovedEndpoint, ClientIdFormat, IssuerPolicy, OAuth2ProviderRegistry, OAuth2ProviderSpec,
    OAuthHttpsEndpoint, MICROSOFT_PROVIDER_ID, MICROSOFT_SCOPE_IMAP, MICROSOFT_SCOPE_SMTP,
};
use maild::oauth_flow::{pkce_s256_challenge, MICROSOFT_CONSUMER_TENANT_ID};
use maild::plugin_identity::{IdentitySeam, PluginKind};
use maild_client::{
    connect_stream, AccountDraftInput, Endpoint, IncomingInput, OAuthStartRequest,
    OAuthStatusResult, OutgoingInput, StreamConnection, UpdatePatchInput,
};
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair as _, ECDSA_P256_SHA256_FIXED_SIGNING};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixListener};
use tokio::sync::{oneshot, Notify};

const TEST_CLIENT_ID: &str = "305437cf-d1e2-42da-bb81-ac6eb5c4aa87";
const TEST_ORG_TENANT_ID: &str = "11111111-2222-3333-4444-555555555555";

const SENTINEL_ACCESS_TOKEN: &str = "SENTINEL_ACCESS_TOKEN_PR2_SECRET_9911";
const SENTINEL_REFRESH_TOKEN: &str = "SENTINEL_REFRESH_TOKEN_PR2_SECRET_8822";
const SENTINEL_REFRESH_TOKEN_GEN2: &str = "SENTINEL_REFRESH_TOKEN_GEN2_SECRET_7733";
const SENTINEL_AUTH_CODE: &str = "SENTINEL_AUTH_CODE_PR2_SECRET_6644";
const SENTINEL_ERROR_DESC: &str = "UPSTREAM_SECRET_DESCRIPTION_DO_NOT_LEAK_5555";

// —— Test TLS & ES256 ID Token Helpers ——

struct TestTlsMaterial {
    ca_der: Vec<u8>,
    acceptor: tokio_rustls::TlsAcceptor,
}

impl TestTlsMaterial {
    fn new(subject_dns_names: &[&str]) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut ca_params = rcgen::CertificateParams::new(vec!["Featherpost PR2 CA".to_string()])
            .expect("ca params");
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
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
        leaf_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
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

struct TestJwtSigner {
    kid: String,
    key_pair: EcdsaKeyPair,
    x_b64: String,
    y_b64: String,
}

impl TestJwtSigner {
    fn new(kid: &str) -> Self {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .expect("generate ec key");
        let key_pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
                .expect("load ec key");
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let (x_b64, y_b64) = {
            let pub_bytes = key_pair.public_key().as_ref();
            assert_eq!(pub_bytes.len(), 65);
            assert_eq!(pub_bytes[0], 0x04);
            (
                b64.encode(&pub_bytes[1..33]),
                b64.encode(&pub_bytes[33..65]),
            )
        };
        Self {
            kid: kid.to_string(),
            key_pair,
            x_b64,
            y_b64,
        }
    }

    fn jwks_json(&self) -> String {
        json!({
            "keys": [{
                "kty": "EC",
                "use": "sig",
                "alg": "ES256",
                "kid": self.kid,
                "crv": "P-256",
                "x": self.x_b64,
                "y": self.y_b64,
                "issuer": "https://login.microsoftonline.com/{tenantid}/v2.0"
            }]
        })
        .to_string()
    }

    fn sign_id_token(
        &self,
        tenant_id: &str,
        sub: &str,
        aud: &str,
        nonce: &str,
        email: &str,
    ) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header = b64.encode(
            json!({ "alg": "ES256", "typ": "JWT", "kid": self.kid })
                .to_string()
                .as_bytes(),
        );
        let payload = b64.encode(
            json!({
                "iss": format!("https://login.microsoftonline.com/{tenant_id}/v2.0"),
                "sub": sub,
                "aud": aud,
                "tid": tenant_id,
                "nonce": nonce,
                "email": email,
                "preferred_username": email,
                "exp": now + 3600,
                "nbf": now.saturating_sub(10),
            })
            .to_string()
            .as_bytes(),
        );
        let signing_input = format!("{header}.{payload}");
        let rng = SystemRandom::new();
        let sig = self
            .key_pair
            .sign(&rng, signing_input.as_bytes())
            .expect("sign jwt");
        format!("{signing_input}.{}", b64.encode(sig.as_ref()))
    }
}

// —— Mock OAuth HTTPS (Token + JWKS) Server ——

#[derive(Clone)]
struct MockIdpConfig {
    tenant_id: String,
    sub: String,
    email: String,
    access_token: String,
    refresh_token: String,
    scopes: String,
    expected_nonce: String,
    expected_code_challenge: String,
    expected_redirect_uri: String,
}

struct MockIdpState {
    config: Mutex<MockIdpConfig>,
    token_hits: AtomicUsize,
    jwks_hits: AtomicUsize,
    last_token_form: Mutex<HashMap<String, String>>,
    /// Optional barrier: token POST signals `token_entered`, then waits for `token_release`.
    hold_token_exchange: AtomicBool,
    token_entered: Arc<Notify>,
    token_release: Arc<Notify>,
}

async fn spawn_mock_idp(
    tls: tokio_rustls::TlsAcceptor,
    signer: Arc<TestJwtSigner>,
    initial: MockIdpConfig,
) -> (SocketAddr, Arc<MockIdpState>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(MockIdpState {
        config: Mutex::new(initial),
        token_hits: AtomicUsize::new(0),
        jwks_hits: AtomicUsize::new(0),
        last_token_form: Mutex::new(HashMap::new()),
        hold_token_exchange: AtomicBool::new(false),
        token_entered: Arc::new(Notify::new()),
        token_release: Arc::new(Notify::new()),
    });
    let state_clone = Arc::clone(&state);

    let task = tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let tls = tls.clone();
            let signer = Arc::clone(&signer);
            let state = Arc::clone(&state_clone);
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
                let request_line = head.lines().next().unwrap_or("");
                let path = request_line.split_whitespace().nth(1).unwrap_or("");

                let (status, resp_body) = if path == "/common/discovery/v2.0/keys" {
                    state.jwks_hits.fetch_add(1, Ordering::SeqCst);
                    ("200 OK", signer.jwks_json())
                } else if path == "/common/oauth2/v2.0/token" {
                    state.token_hits.fetch_add(1, Ordering::SeqCst);
                    let form = parse_form(&body);
                    *state.last_token_form.lock().unwrap() = form.clone();

                    if state.hold_token_exchange.load(Ordering::SeqCst) {
                        state.token_entered.notify_waiters();
                        state.token_release.notified().await;
                    }

                    let cfg = state.config.lock().unwrap().clone();
                    let grant_type = form.get("grant_type").map(String::as_str).unwrap_or("");
                    if grant_type == "authorization_code" {
                        let verifier = form.get("code_verifier").map(String::as_str).unwrap_or("");
                        let redirect_uri = form.get("redirect_uri").map(String::as_str).unwrap_or("");
                        let client_id = form.get("client_id").map(String::as_str).unwrap_or("");
                        let bad_pkce = !cfg.expected_code_challenge.is_empty()
                            && pkce_s256_challenge(verifier) != cfg.expected_code_challenge;
                        let bad_redirect = !cfg.expected_redirect_uri.is_empty()
                            && redirect_uri != cfg.expected_redirect_uri;
                        if bad_pkce || bad_redirect {
                            ("400 Bad Request", json!({"error": "invalid_grant"}).to_string())
                        } else {
                            let id_token = signer.sign_id_token(
                                &cfg.tenant_id,
                                &cfg.sub,
                                client_id,
                                &cfg.expected_nonce,
                                &cfg.email,
                            );
                            (
                                "200 OK",
                                json!({
                                    "token_type": "Bearer",
                                    "expires_in": 3600,
                                    "scope": cfg.scopes,
                                    "access_token": cfg.access_token,
                                    "refresh_token": cfg.refresh_token,
                                    "id_token": id_token,
                                })
                                .to_string(),
                            )
                        }
                    } else {
                        // refresh_token grant
                        (
                            "200 OK",
                            json!({
                                "token_type": "Bearer",
                                "expires_in": 3600,
                                "scope": cfg.scopes,
                                "access_token": cfg.access_token,
                                "refresh_token": cfg.refresh_token,
                            })
                            .to_string(),
                        )
                    }
                } else {
                    ("404 Not Found", "{}".to_string())
                };

                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (addr, state, task)
}

// —— Mock TLS IMAP (Implicit 993-style with real untagged greeting) & SMTP (STARTTLS) Servers ——

async fn spawn_mock_imap_xoauth2(
    tls: tokio_rustls::TlsAcceptor,
    expected_user: String,
    expected_token: String,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let expected_sasl = base64::engine::general_purpose::STANDARD
        .encode(format!("user={expected_user}\x01auth=Bearer {expected_token}\x01\x01"));

    let task = tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let tls = tls.clone();
            let expected_sasl = expected_sasl.clone();
            tokio::spawn(async move {
                let Ok(stream) = tls.accept(tcp).await else {
                    return;
                };
                let (read, mut write) = tokio::io::split(stream);
                let mut reader = BufReader::new(read);
                // Real RFC 8314 untagged greeting!
                if write
                    .write_all(b"* OK The Microsoft Exchange IMAP4 service is ready.\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let trimmed = line.trim().to_string();
                    line.clear();
                    let mut parts = trimmed.split_whitespace();
                    let tag = parts.next().unwrap_or("A0");
                    let cmd = parts.next().unwrap_or("").to_ascii_uppercase();
                    match cmd.as_str() {
                        "AUTHENTICATE" => {
                            let _ = write.write_all(b"+ \r\n").await;
                            let mut payload = String::new();
                            if reader.read_line(&mut payload).await.unwrap_or(0) == 0 {
                                break;
                            }
                            if payload.trim() == expected_sasl {
                                let _ = write
                                    .write_all(format!("{tag} OK AUTHENTICATE completed.\r\n").as_bytes())
                                    .await;
                            } else {
                                let _ = write
                                    .write_all(format!("{tag} NO AUTHENTICATE failed.\r\n").as_bytes())
                                    .await;
                            }
                        }
                        "SELECT" => {
                            let _ = write
                                .write_all(
                                    format!(
                                        "* 0 EXISTS\r\n* FLAGS (\\Seen)\r\n{tag} OK [READ-WRITE] SELECT completed.\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await;
                        }
                        "CAPABILITY" => {
                            let _ = write
                                .write_all(
                                    format!(
                                        "* CAPABILITY IMAP4rev1 AUTH=XOAUTH2 IDLE\r\n{tag} OK CAPABILITY completed.\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await;
                        }
                        "IDLE" => {
                            let _ = write.write_all(b"+ idling\r\n").await;
                            let mut done = String::new();
                            let _ = reader.read_line(&mut done).await;
                            let _ = write
                                .write_all(format!("{tag} OK IDLE terminated.\r\n").as_bytes())
                                .await;
                        }
                        "NOOP" => {
                            let _ = write
                                .write_all(format!("{tag} OK NOOP completed.\r\n").as_bytes())
                                .await;
                        }
                        "LOGOUT" => {
                            let _ = write
                                .write_all(format!("* BYE\r\n{tag} OK LOGOUT completed.\r\n").as_bytes())
                                .await;
                            break;
                        }
                        _ => {
                            let _ = write
                                .write_all(format!("{tag} OK {cmd} completed.\r\n").as_bytes())
                                .await;
                        }
                    }
                }
            });
        }
    });
    (addr, task)
}

async fn spawn_mock_smtp_xoauth2(
    tls: tokio_rustls::TlsAcceptor,
    expected_user: String,
    expected_token: String,
    smtp_auth_disabled: Arc<AtomicBool>,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let expected_sasl = base64::engine::general_purpose::STANDARD
        .encode(format!("user={expected_user}\x01auth=Bearer {expected_token}\x01\x01"));

    let task = tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let tls = tls.clone();
            let expected_sasl = expected_sasl.clone();
            let smtp_auth_disabled = Arc::clone(&smtp_auth_disabled);
            tokio::spawn(async move {
                let mut reader = BufReader::new(tcp);
                if reader
                    .get_mut()
                    .write_all(b"220 smtp.office365.com Microsoft ESMTP\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                let mut line = String::new();
                // Pre-STARTTLS EHLO -> STARTTLS
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let cmd = line.trim().to_ascii_uppercase();
                    line.clear();
                    if cmd.starts_with("EHLO") {
                        let _ = reader
                            .get_mut()
                            .write_all(b"250-smtp.office365.com\r\n250 STARTTLS\r\n")
                            .await;
                    } else if cmd == "STARTTLS" {
                        let _ = reader
                            .get_mut()
                            .write_all(b"220 2.0.0 SMTP server ready\r\n")
                            .await;
                        break;
                    } else {
                        return;
                    }
                }
                let tcp = reader.into_inner();
                let Ok(stream) = tls.accept(tcp).await else {
                    return;
                };
                let (read, mut write) = tokio::io::split(stream);
                let mut reader = BufReader::new(read);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let trimmed = line.trim().to_string();
                    line.clear();
                    let upper = trimmed.to_ascii_uppercase();
                    if upper.starts_with("EHLO") {
                        let _ = write
                            .write_all(b"250-smtp.office365.com\r\n250 AUTH XOAUTH2\r\n")
                            .await;
                    } else if upper == "AUTH XOAUTH2" {
                        // Microsoft bare 334 continuation
                        let _ = write.write_all(b"334\r\n").await;
                        let mut payload = String::new();
                        if reader.read_line(&mut payload).await.unwrap_or(0) == 0 {
                            break;
                        }
                        if smtp_auth_disabled.load(Ordering::SeqCst) {
                            let _ = write
                                .write_all(
                                    b"535 5.7.139 Authentication unsuccessful, SmtpClientAuthentication is disabled for the Tenant.\r\n",
                                )
                                .await;
                        } else if payload.trim() == expected_sasl {
                            let _ = write
                                .write_all(b"235 2.7.0 Authentication successful\r\n")
                                .await;
                        } else {
                            let _ = write
                                .write_all(b"535 5.7.3 Authentication unsuccessful\r\n")
                                .await;
                        }
                    } else if upper == "QUIT" {
                        let _ = write.write_all(b"221 2.0.0 Bye\r\n").await;
                        break;
                    }
                }
            });
        }
    });
    (addr, task)
}

// —— Utility Helpers ——

fn parse_form(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = percent_encoding::percent_decode_str(&k.replace('+', " "))
            .decode_utf8_lossy()
            .into_owned();
        let v = percent_encoding::percent_decode_str(&v.replace('+', " "))
            .decode_utf8_lossy()
            .into_owned();
        map.insert(k, v);
    }
    map
}

fn parse_authorize_url_params(url: &str) -> HashMap<String, String> {
    let query = url.split_once('?').map(|(_, q)| q).unwrap_or("");
    parse_form(query)
}

struct RawHttpResponse {
    status_line: String,
    headers: HashMap<String, String>,
    body: String,
}

async fn raw_http_get(
    addr: SocketAddr,
    path_and_query: &str,
    host_header: &str,
) -> std::io::Result<RawHttpResponse> {
    let mut stream = TcpStream::connect(addr).await?;
    let req = format!(
        "GET {path_and_query} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or("").to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok(RawHttpResponse {
        status_line,
        headers,
        body: body.to_string(),
    })
}

fn redirect_addr(redirect_uri: &str) -> (SocketAddr, String) {
    let host_port = redirect_uri
        .strip_prefix("http://")
        .expect("redirect_uri must start with http://");
    assert!(
        !host_port.contains('/'),
        "redirect_uri must be exact root path with no /callback or trailing slash: {redirect_uri}"
    );
    let addr: SocketAddr = host_port.parse().expect("valid 127.0.0.1:<port>");
    (addr, host_port.to_string())
}

fn secure_tempdir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

struct TestHarness {
    _dir: tempfile::TempDir,
    sock_path: PathBuf,
    catalog_path: PathBuf,
    ctx: Context,
    manager: Arc<AccountManager>,
    store: Arc<MemoryCredentialStore>,
    registry: Arc<OAuth2ProviderRegistry>,
    idp_state: Arc<MockIdpState>,
    imap_addr: SocketAddr,
    smtp_addr: SocketAddr,
    smtp_auth_disabled: Arc<AtomicBool>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl TestHarness {
    async fn start(tenant_id: &str, email: &str, sub: &str) -> Self {
        std::env::set_var("MAILD_TEST_ACCEPT_INVALID_CERTS", "1");
        let dir = secure_tempdir();
        let catalog_path = dir.path().join("accounts.toml");
        let sock_path = dir.path().join("maild.sock");

        let idp_tls = TestTlsMaterial::new(&["login.microsoftonline.com"]);
        let mail_tls = TestTlsMaterial::new(&["127.0.0.1", "localhost"]);
        let signer = Arc::new(TestJwtSigner::new("test-kid-1"));

        let initial_idp = MockIdpConfig {
            tenant_id: tenant_id.to_string(),
            sub: sub.to_string(),
            email: email.to_string(),
            access_token: SENTINEL_ACCESS_TOKEN.to_string(),
            refresh_token: SENTINEL_REFRESH_TOKEN.to_string(),
            scopes: format!("{MICROSOFT_SCOPE_IMAP} {MICROSOFT_SCOPE_SMTP} offline_access openid profile email"),
            expected_nonce: String::new(),
            expected_code_challenge: String::new(),
            expected_redirect_uri: String::new(),
        };
        let (idp_addr, idp_state, idp_task) =
            spawn_mock_idp(idp_tls.acceptor, signer, initial_idp).await;
        let (imap_addr, imap_task) = spawn_mock_imap_xoauth2(
            mail_tls.acceptor.clone(),
            email.to_string(),
            SENTINEL_ACCESS_TOKEN.to_string(),
        )
        .await;
        let smtp_auth_disabled = Arc::new(AtomicBool::new(false));
        let (smtp_addr, smtp_task) = spawn_mock_smtp_xoauth2(
            mail_tls.acceptor,
            email.to_string(),
            SENTINEL_ACCESS_TOKEN.to_string(),
            Arc::clone(&smtp_auth_disabled),
        )
        .await;

        let spec = OAuth2ProviderSpec {
            id: MICROSOFT_PROVIDER_ID.to_string(),
            display_name: "Microsoft Outlook / Microsoft 365".to_string(),
            authorize_endpoint: OAuthHttpsEndpoint::new(
                "login.microsoftonline.com",
                443,
                "/common/oauth2/v2.0/authorize",
            ),
            token_endpoint: OAuthHttpsEndpoint::new(
                "login.microsoftonline.com",
                idp_addr.port(),
                "/common/oauth2/v2.0/token",
            )
            .with_connect_host_override("127.0.0.1"),
            jwks_endpoint: OAuthHttpsEndpoint::new(
                "login.microsoftonline.com",
                idp_addr.port(),
                "/common/discovery/v2.0/keys",
            )
            .with_connect_host_override("127.0.0.1"),
            issuer_policy: IssuerPolicy::MicrosoftEntraV2,
            default_client_id: Some(TEST_CLIENT_ID.to_string()),
            client_id_env_var: None,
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
                "127.0.0.1",
                imap_addr.port(),
                SecurityMode::Implicit,
            )],
            approved_smtp_endpoints: vec![ApprovedEndpoint::new(
                "127.0.0.1",
                smtp_addr.port(),
                SecurityMode::StartTls,
            )],
            extra_root_ca_der: Some(idp_tls.ca_der),
        };
        let registry = Arc::new(OAuth2ProviderRegistry::from_specs([spec]));

        let ctx = Context::new();
        let accounts = Arc::new(Accounts::empty());
        ctx.provide::<Accounts>(accounts.clone());
        let store = Arc::new(MemoryCredentialStore::new());
        let manager = AccountManager::start_with_store_and_oauth(
            &ctx,
            ManagedAccountsOptions {
                catalog_path: catalog_path.clone(),
            },
            AccountCatalog::empty(),
            accounts,
            Vec::new(),
            store.clone(),
            registry.clone(),
        )
        .expect("start AccountManager");
        ctx.provide::<AccountManager>(manager.clone());

        let listener = UnixListener::bind(&sock_path).unwrap();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server_ctx = ctx.clone();
        let server_task = tokio::spawn(async move {
            let _ = serve_unix(listener, server_ctx, async move {
                let _ = shutdown_rx.await;
            })
            .await;
        });

        Self {
            _dir: dir,
            sock_path,
            catalog_path,
            ctx,
            manager,
            store,
            registry,
            idp_state,
            imap_addr,
            smtp_addr,
            smtp_auth_disabled,
            shutdown_tx: Some(shutdown_tx),
            tasks: vec![idp_task, imap_task, smtp_task, server_task],
        }
    }

    async fn connect(&self) -> StreamConnection {
        connect_stream(&Endpoint::Unix {
            path: self.sock_path.clone(),
        })
        .await
        .expect("connect unix stream")
    }

    fn oauth_draft(&self, email: &str, with_smtp: bool) -> AccountDraftInput {
        AccountDraftInput {
            display_name: "Alice Outlook".to_string(),
            address: email.to_string(),
            incoming: IncomingInput::imap_oauth2(
                "127.0.0.1",
                self.imap_addr.port(),
                "implicit",
                email,
                "INBOX",
                true,
                60,
            ),
            outgoing: with_smtp.then(|| {
                OutgoingInput::smtp_oauth2(
                    "127.0.0.1",
                    self.smtp_addr.port(),
                    "starttls",
                    email,
                )
            }),
        }
    }

    async fn poll_until_terminal(
        &self,
        conn: &mut StreamConnection,
        flow_id: &str,
    ) -> OAuthStatusResult {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let status = conn.oauth_status(flow_id).await.expect("oauthStatus");
            match status {
                OAuthStatusResult::Pending { .. } | OAuthStatusResult::Exchanging { .. } => {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "timed out waiting for flow {flow_id} terminal state"
                    );
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                terminal => return terminal,
            }
        }
    }
}

impl Drop for TestHarness {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        self.manager.oauth_flows().shutdown();
        for task in &self.tasks {
            task.abort();
        }
    }
}

fn assert_no_secret_leak(haystack: &str, label: &str) {
    for sentinel in [
        SENTINEL_ACCESS_TOKEN,
        SENTINEL_REFRESH_TOKEN,
        SENTINEL_REFRESH_TOKEN_GEN2,
        SENTINEL_AUTH_CODE,
        SENTINEL_ERROR_DESC,
    ] {
        assert!(
            !haystack.contains(sentinel),
            "SECRET LEAK in {label}: found sentinel {sentinel}"
        );
    }
}

// —— 1. Full happy path: root GET /, PKCE+state+nonce, probe borrow, create consume, duplicate reject, SMTP disabled receive-only, zero leak ——

#[tokio::test]
async fn full_loopback_pkce_probe_borrow_create_consume_and_zero_leak() {
    let email = "alice@outlook.com";
    let harness = TestHarness::start(MICROSOFT_CONSUMER_TENANT_ID, email, "sub-alice-001").await;
    let mut conn = harness.connect().await;

    // Subscribe to account/state events on a second connection to verify grants/tokens NEVER broadcast.
    let mut event_conn = harness.connect().await;
    let _ = event_conn.call("status", json!({}), |_| {}).await.unwrap();

    // 1. Start OAuth flow
    let start = conn
        .oauth_start(&OAuthStartRequest {
            provider: "microsoft".into(),
            email_hint: Some(email.into()),
            ..Default::default()
        })
        .await
        .expect("oauthStart");
    let start_json = serde_json::to_string(&start).unwrap();
    assert_no_secret_leak(&start_json, "oauthStart response");

    let (cb_addr, cb_host) = redirect_addr(&start.redirect_uri);
    let auth_params = parse_authorize_url_params(&start.authorize_url);
    assert_eq!(
        auth_params.get("redirect_uri").map(String::as_str),
        Some(start.redirect_uri.as_str()),
        "authorize_url must use exact root redirect_uri"
    );
    assert_eq!(
        auth_params.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );
    let state_param = auth_params.get("state").expect("state in authorize_url").clone();
    let nonce_param = auth_params.get("nonce").expect("nonce in authorize_url").clone();
    let challenge_param = auth_params
        .get("code_challenge")
        .expect("code_challenge in authorize_url")
        .clone();
    assert!(state_param.len() >= 43, "state must be >= 32 bytes base64url");
    assert!(nonce_param.len() >= 43, "nonce must be >= 32 bytes base64url");

    // Configure mock IdP to enforce exact PKCE S256 verifier, exact redirect_uri, and exact nonce!
    {
        let mut cfg = harness.idp_state.config.lock().unwrap();
        cfg.expected_nonce = nonce_param;
        cfg.expected_code_challenge = challenge_param;
        cfg.expected_redirect_uri = start.redirect_uri.clone();
    }

    // 2. Non-root `/callback` path MUST return 404 and NOT disturb active flow
    let wrong_path_resp = raw_http_get(
        cb_addr,
        &format!("/callback?code={SENTINEL_AUTH_CODE}&state={state_param}"),
        &cb_host,
    )
    .await
    .expect("hit /callback");
    assert!(
        wrong_path_resp.status_line.contains("404"),
        "expected 404 on /callback, got {}",
        wrong_path_resp.status_line
    );
    assert_eq!(
        wrong_path_resp.headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    assert_eq!(
        wrong_path_resp.headers.get("referrer-policy").map(String::as_str),
        Some("no-referrer")
    );
    assert!(!wrong_path_resp.body.contains("<script"));
    assert_no_secret_leak(&wrong_path_resp.body, "/callback 404 HTML");

    assert!(matches!(
        conn.oauth_status(&start.flow_id).await.unwrap(),
        OAuthStatusResult::Pending { .. }
    ));

    // 3. Real root-path `GET /?code=...&state=...` callback
    let cb_resp = raw_http_get(
        cb_addr,
        &format!("/?code={SENTINEL_AUTH_CODE}&state={state_param}"),
        &cb_host,
    )
    .await
    .expect("hit GET /");
    assert!(
        cb_resp.status_line.contains("200"),
        "expected 200 on GET /, got {}",
        cb_resp.status_line
    );
    assert_eq!(
        cb_resp.headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    assert_eq!(
        cb_resp.headers.get("referrer-policy").map(String::as_str),
        Some("no-referrer")
    );
    let csp = cb_resp
        .headers
        .get("content-security-policy")
        .expect("CSP header");
    assert!(csp.contains("default-src 'none'"));
    assert!(!cb_resp.body.contains("<script"));
    assert!(!cb_resp.body.contains(&state_param));
    assert_no_secret_leak(&cb_resp.body, "callback 200 HTML");

    // 4. Poll oauthStatus until Authorized
    let status = harness.poll_until_terminal(&mut conn, &start.flow_id).await;
    let status_json = serde_json::to_string(&status).unwrap();
    assert_no_secret_leak(&status_json, "oauthStatus authorized response");

    let grant_id = match status {
        OAuthStatusResult::Authorized {
            oauth_grant_id,
            email: auth_email,
            account_kind,
            issuer,
            ..
        } => {
            assert_eq!(auth_email.as_deref(), Some(email));
            assert_eq!(account_kind, "personal");
            assert!(issuer.contains(MICROSOFT_CONSUMER_TENANT_ID));
            oauth_grant_id
        }
        other => panic!("expected Authorized, got {other:?}"),
    };

    // Verify token POST used exact same redirect_uri and valid code_verifier
    {
        let form = harness.idp_state.last_token_form.lock().unwrap();
        assert_eq!(
            form.get("redirect_uri").map(String::as_str),
            Some(start.redirect_uri.as_str())
        );
        let verifier = form.get("code_verifier").expect("code_verifier in token POST");
        assert!(verifier.len() >= 43);
        assert!(!start_json.contains(verifier), "code_verifier leaked in oauthStart");
        assert!(!status_json.contains(verifier), "code_verifier leaked in oauthStatus");
    }

    // Verify temporary loopback listener shut down after completion!
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        TcpStream::connect(cb_addr).await.is_err(),
        "loopback listener must shut down after authorization completes"
    );

    // 5. Reject unapproved custom host in probeAccount (Bearer receiver lock, P0 #3)
    let mut evil_draft = harness.oauth_draft(email, true);
    evil_draft.incoming = IncomingInput::imap_oauth2(
        "evil.attacker.invalid",
        993,
        "implicit",
        email,
        "INBOX",
        true,
        60,
    );
    let evil_err = conn
        .probe_account_with_oauth(&evil_draft, &grant_id, None)
        .await
        .expect_err("unapproved IMAP host must be rejected");
    assert_no_secret_leak(&evil_err.message, "unapproved host error");

    // 6. Test SMTP AUTH disabled: probeAccount borrows grant and reports structured IMAP ok + SMTP oauth_smtp_disabled
    harness.smtp_auth_disabled.store(true, Ordering::SeqCst);
    let full_draft = harness.oauth_draft(email, true);
    let report_disabled = conn
        .probe_account_with_oauth(&full_draft, &grant_id, None)
        .await
        .expect("probeAccount with SMTP disabled");
    assert!(report_disabled.incoming.ok, "IMAP should succeed");
    let out_disabled = report_disabled.outgoing.as_ref().expect("outgoing report");
    assert!(!out_disabled.ok, "SMTP should fail when disabled");
    assert_eq!(
        out_disabled.detail_code.as_deref(),
        Some("oauth_smtp_disabled"),
        "expected structured oauth_smtp_disabled detail_code"
    );
    assert_no_secret_leak(
        &serde_json::to_string(&report_disabled).unwrap(),
        "probeAccount SMTP disabled response",
    );

    // 7. Re-enable SMTP, probe AGAIN with the SAME borrowed grant (proving probe does NOT consume!)
    harness.smtp_auth_disabled.store(false, Ordering::SeqCst);
    let report_ok = conn
        .probe_account_with_oauth(&full_draft, &grant_id, None)
        .await
        .expect("second probeAccount borrowing same grant");
    assert!(report_ok.incoming.ok);
    assert!(report_ok.outgoing.as_ref().unwrap().ok);

    // 8. createAccount atomically claims & consumes grant
    let created = conn
        .create_account_with_oauth(&full_draft, &grant_id)
        .await
        .expect("createAccount with oauth_grant_id");
    assert!(created.persisted);
    assert_eq!(created.profile.incoming.auth.as_deref(), Some("oauth2"));
    assert_eq!(
        created.profile.outgoing.as_ref().and_then(|o| o.auth.as_deref()),
        Some("oauth2")
    );
    assert_eq!(
        created.profile.oauth.as_ref().map(|o| o.provider.as_str()),
        Some("microsoft")
    );
    assert_no_secret_leak(
        &serde_json::to_string(&created).unwrap(),
        "createAccount response",
    );

    // Verify Keychain has OAuthRefresh gen 1 & accounts.toml v3 contains ZERO secrets
    let rt = harness
        .store
        .load(&CredentialKey::new(
            created.profile.id.clone(),
            CredentialRole::OAuthRefresh,
            1,
        ))
        .expect("OAuthRefresh gen 1 saved");
    assert_eq!(rt.expose(), SENTINEL_REFRESH_TOKEN.as_bytes());
    let catalog_raw = std::fs::read_to_string(&harness.catalog_path).unwrap();
    assert_no_secret_leak(&catalog_raw, "accounts.toml");
    let reloaded = load_catalog_with_oauth_registry(&harness.catalog_path, &harness.registry)
        .expect("reload catalog v3")
        .expect("catalog exists");
    assert_eq!(reloaded.profiles.len(), 1);
    assert_eq!(
        reloaded.profiles[0].oauth.as_ref().unwrap().credential_generation,
        1
    );

    // 9. Duplicate consume rejected cleanly!
    let dup_err = conn
        .create_account_with_oauth(&full_draft, &grant_id)
        .await
        .expect_err("duplicate createAccount with consumed grant must fail");
    assert_eq!(dup_err.rpc_code, Some(ACCOUNT_CONFLICT));

    // Also verify probeAccount with consumed grant is rejected cleanly
    let probe_after_consume = conn
        .probe_account_with_oauth(&full_draft, &grant_id, None)
        .await
        .expect_err("probe after consume must fail");
    assert_eq!(probe_after_consume.rpc_code, Some(ACCOUNT_CONFLICT));
}

// —— 2. User denies consent (`?error=access_denied`) ——

#[tokio::test]
async fn user_denies_consent_results_in_clean_failed_state_and_no_reflection() {
    let harness = TestHarness::start(
        MICROSOFT_CONSUMER_TENANT_ID,
        "alice@outlook.com",
        "sub-alice-002",
    )
    .await;
    let mut conn = harness.connect().await;

    let start = conn
        .oauth_start(&OAuthStartRequest {
            provider: "microsoft".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let (cb_addr, cb_host) = redirect_addr(&start.redirect_uri);
    let state_param = parse_authorize_url_params(&start.authorize_url)
        .remove("state")
        .unwrap();

    let resp = raw_http_get(
        cb_addr,
        &format!(
            "/?error=access_denied&error_description={SENTINEL_ERROR_DESC}&state={state_param}"
        ),
        &cb_host,
    )
    .await
    .unwrap();
    assert!(resp.status_line.contains("200"));
    assert_no_secret_leak(&resp.body, "access_denied HTML");

    let status = conn.oauth_status(&start.flow_id).await.unwrap();
    let status_json = serde_json::to_string(&status).unwrap();
    assert_no_secret_leak(&status_json, "access_denied status");
    match status {
        OAuthStatusResult::Failed { code, .. } => assert_eq!(code, "access_denied"),
        other => panic!("expected Failed(access_denied), got {other:?}"),
    }
    assert_eq!(harness.idp_state.token_hits.load(Ordering::SeqCst), 0);

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        TcpStream::connect(cb_addr).await.is_err(),
        "listener should shut down after error callback"
    );
}

// —— 3. Wrong `state` & wrong `Host` do NOT cancel or consume active valid flow ——

#[tokio::test]
async fn wrong_state_and_wrong_host_do_not_consume_or_cancel_valid_flow() {
    let email = "bob@outlook.com";
    let harness = TestHarness::start(MICROSOFT_CONSUMER_TENANT_ID, email, "sub-bob-001").await;
    let mut conn = harness.connect().await;

    let start = conn
        .oauth_start(&OAuthStartRequest {
            provider: "microsoft".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let (cb_addr, cb_host) = redirect_addr(&start.redirect_uri);
    let params = parse_authorize_url_params(&start.authorize_url);
    let valid_state = params.get("state").unwrap().clone();
    harness.idp_state.config.lock().unwrap().expected_nonce = params.get("nonce").unwrap().clone();

    // Attack 1: wrong Host header (DNS rebinding attempt) with valid state
    let bad_host = raw_http_get(
        cb_addr,
        &format!("/?code=fake&state={valid_state}"),
        &format!("evil.example:{}", cb_addr.port()),
    )
    .await
    .unwrap();
    assert!(bad_host.status_line.contains("400"));

    // Attack 2: wrong state with XSS payload
    let bad_state = raw_http_get(
        cb_addr,
        "/?code=fake&state=wrong_state_%3Cscript%3Ealert(1)%3C/script%3E",
        &cb_host,
    )
    .await
    .unwrap();
    assert!(bad_state.status_line.contains("400"));
    assert!(!bad_state.body.contains("<script"));
    assert!(!bad_state.body.contains("wrong_state"));

    // Attack 3: duplicate state parameter
    let dup_state = raw_http_get(
        cb_addr,
        &format!("/?code=fake&state={valid_state}&state={valid_state}"),
        &cb_host,
    )
    .await
    .unwrap();
    assert!(dup_state.status_line.contains("400"));

    // Valid flow MUST still be Pending!
    assert!(matches!(
        conn.oauth_status(&start.flow_id).await.unwrap(),
        OAuthStatusResult::Pending { .. }
    ));

    // Real callback succeeds cleanly!
    let ok_resp = raw_http_get(
        cb_addr,
        &format!("/?code={SENTINEL_AUTH_CODE}&state={valid_state}"),
        &cb_host,
    )
    .await
    .unwrap();
    assert!(ok_resp.status_line.contains("200"));

    let status = harness.poll_until_terminal(&mut conn, &start.flow_id).await;
    assert!(matches!(status, OAuthStatusResult::Authorized { .. }));
}

// —— 4. Duplicate callback while exchanging & after completion rejected cleanly ——

#[tokio::test]
async fn duplicate_callback_during_exchange_and_after_completion_rejected() {
    let email = "carol@outlook.com";
    let harness = TestHarness::start(MICROSOFT_CONSUMER_TENANT_ID, email, "sub-carol-001").await;
    harness
        .idp_state
        .hold_token_exchange
        .store(true, Ordering::SeqCst);

    let mut conn = harness.connect().await;
    let start = conn
        .oauth_start(&OAuthStartRequest {
            provider: "microsoft".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let (cb_addr, cb_host) = redirect_addr(&start.redirect_uri);
    let params = parse_authorize_url_params(&start.authorize_url);
    let valid_state = params.get("state").unwrap().clone();
    harness.idp_state.config.lock().unwrap().expected_nonce = params.get("nonce").unwrap().clone();

    let entered = Arc::clone(&harness.idp_state.token_entered);
    let first = raw_http_get(
        cb_addr,
        &format!("/?code={SENTINEL_AUTH_CODE}&state={valid_state}"),
        &cb_host,
    )
    .await
    .unwrap();
    assert!(first.status_line.contains("200"));
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .expect("mock IdP entered token exchange");

    // Duplicate callback while in Exchanging state -> 409 Conflict, no second token POST!
    let dup = raw_http_get(
        cb_addr,
        &format!("/?code={SENTINEL_AUTH_CODE}&state={valid_state}"),
        &cb_host,
    )
    .await
    .unwrap();
    assert!(
        dup.status_line.contains("409"),
        "expected 409 Conflict on duplicate callback, got {}",
        dup.status_line
    );
    assert_eq!(harness.idp_state.token_hits.load(Ordering::SeqCst), 1);

    // Release token exchange and confirm clean completion + listener shutdown
    harness.idp_state.token_release.notify_waiters();
    let status = harness.poll_until_terminal(&mut conn, &start.flow_id).await;
    assert!(matches!(status, OAuthStatusResult::Authorized { .. }));
    assert_eq!(harness.idp_state.token_hits.load(Ordering::SeqCst), 1);

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(TcpStream::connect(cb_addr).await.is_err());
}

// —— 5. Cross-session isolation (`oauthStatus` / `oauthCancel` / `probeAccount` / `createAccount` / `updateAccount`) ——

#[tokio::test]
async fn cross_session_oauth_flow_and_grant_access_rejected() {
    let email = "dave@outlook.com";
    let harness = TestHarness::start(MICROSOFT_CONSUMER_TENANT_ID, email, "sub-dave-001").await;
    let mut session_a = harness.connect().await;
    let mut session_b = harness.connect().await;

    let start = session_a
        .oauth_start(&OAuthStartRequest {
            provider: "microsoft".into(),
            ..Default::default()
        })
        .await
        .unwrap();

    // Session B cannot read status or cancel Session A's flow
    let err_status = session_b
        .oauth_status(&start.flow_id)
        .await
        .expect_err("cross-session oauthStatus must fail");
    assert_eq!(err_status.rpc_code, Some(METHOD_NOT_PERMITTED));

    let err_cancel = session_b
        .oauth_cancel(&start.flow_id)
        .await
        .expect_err("cross-session oauthCancel must fail");
    assert_eq!(err_cancel.rpc_code, Some(METHOD_NOT_PERMITTED));

    // Complete flow for Session A
    let (cb_addr, cb_host) = redirect_addr(&start.redirect_uri);
    let params = parse_authorize_url_params(&start.authorize_url);
    harness.idp_state.config.lock().unwrap().expected_nonce = params.get("nonce").unwrap().clone();
    let cb = raw_http_get(
        cb_addr,
        &format!("/?code={SENTINEL_AUTH_CODE}&state={}", params["state"]),
        &cb_host,
    )
    .await
    .unwrap();
    assert!(cb.status_line.contains("200"));

    let grant_id = match harness.poll_until_terminal(&mut session_a, &start.flow_id).await {
        OAuthStatusResult::Authorized { oauth_grant_id, .. } => oauth_grant_id,
        other => panic!("expected Authorized, got {other:?}"),
    };

    // Session B cannot borrow (probe) or claim (create) Session A's grant
    let draft = harness.oauth_draft(email, true);
    let err_probe = session_b
        .probe_account_with_oauth(&draft, &grant_id, None)
        .await
        .expect_err("cross-session probeAccount must fail");
    assert_eq!(err_probe.rpc_code, Some(METHOD_NOT_PERMITTED));

    let err_create = session_b
        .create_account_with_oauth(&draft, &grant_id)
        .await
        .expect_err("cross-session createAccount must fail");
    assert_eq!(err_create.rpc_code, Some(METHOD_NOT_PERMITTED));

    // Session A can still create cleanly!
    let created = session_a
        .create_account_with_oauth(&draft, &grant_id)
        .await
        .expect("owning session createAccount succeeds");
    assert!(created.persisted);
}

// —— 6. Re-authorization: reject silent account switching (`sub` mismatch) & cross-account grant use; rotate generation on match ——

#[tokio::test]
async fn reauth_rejects_subject_mismatch_and_cross_account_then_rotates_generation() {
    let email = "erin@contoso.com";
    let harness = TestHarness::start(TEST_ORG_TENANT_ID, email, "sub-erin-original").await;
    let mut conn = harness.connect().await;

    // Create initial M365 account (gen 1, rev 1)
    let start1 = conn
        .oauth_start(&OAuthStartRequest {
            provider: "microsoft".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let (cb1, host1) = redirect_addr(&start1.redirect_uri);
    let p1 = parse_authorize_url_params(&start1.authorize_url);
    harness.idp_state.config.lock().unwrap().expected_nonce = p1["nonce"].clone();
    assert!(raw_http_get(
        cb1,
        &format!("/?code={SENTINEL_AUTH_CODE}&state={}", p1["state"]),
        &host1,
    )
    .await
    .unwrap()
    .status_line
    .contains("200"));
    let (grant1, kind1) = match harness.poll_until_terminal(&mut conn, &start1.flow_id).await {
        OAuthStatusResult::Authorized {
            oauth_grant_id,
            account_kind,
            ..
        } => (oauth_grant_id, account_kind),
        other => panic!("expected Authorized, got {other:?}"),
    };
    assert_eq!(kind1, "work_or_school");

    let draft = harness.oauth_draft(email, true);
    let created = conn
        .create_account_with_oauth(&draft, &grant1)
        .await
        .expect("create account");
    let account_id = created.profile.id.clone();
    assert_eq!(created.profile.revision, 1);

    // Attempt 1: Re-auth where IdP returns SAME display email but DIFFERENT `sub` -> MUST reject!
    let start_mismatch = conn
        .oauth_start(&OAuthStartRequest {
            provider: "microsoft".into(),
            account_id: Some(account_id.clone()),
            expected_revision: Some(1),
            email_hint: Some(email.into()),
            client_id_override: None,
        })
        .await
        .unwrap();
    let (cb_m, host_m) = redirect_addr(&start_mismatch.redirect_uri);
    let pm = parse_authorize_url_params(&start_mismatch.authorize_url);
    {
        let mut cfg = harness.idp_state.config.lock().unwrap();
        cfg.sub = "sub-mallory-different".to_string();
        cfg.expected_nonce = pm["nonce"].clone();
    }
    assert!(raw_http_get(
        cb_m,
        &format!("/?code={SENTINEL_AUTH_CODE}&state={}", pm["state"]),
        &host_m,
    )
    .await
    .unwrap()
    .status_line
    .contains("200"));
    match harness
        .poll_until_terminal(&mut conn, &start_mismatch.flow_id)
        .await
    {
        OAuthStatusResult::Failed { code, .. } => assert_eq!(code, "account_mismatch"),
        other => panic!("expected Failed(account_mismatch), got {other:?}"),
    }

    // Attempt 2: Re-auth with MATCHING `issuer + sub` and new refresh_token (gen 2)
    let start_ok = conn
        .oauth_start(&OAuthStartRequest {
            provider: "microsoft".into(),
            account_id: Some(account_id.clone()),
            expected_revision: Some(1),
            email_hint: Some(email.into()),
            client_id_override: None,
        })
        .await
        .unwrap();
    let (cb_ok, host_ok) = redirect_addr(&start_ok.redirect_uri);
    let pok = parse_authorize_url_params(&start_ok.authorize_url);
    {
        let mut cfg = harness.idp_state.config.lock().unwrap();
        cfg.sub = "sub-erin-original".to_string();
        cfg.refresh_token = SENTINEL_REFRESH_TOKEN_GEN2.to_string();
        cfg.expected_nonce = pok["nonce"].clone();
    }
    assert!(raw_http_get(
        cb_ok,
        &format!("/?code={SENTINEL_AUTH_CODE}&state={}", pok["state"]),
        &host_ok,
    )
    .await
    .unwrap()
    .status_line
    .contains("200"));
    let reauth_grant = match harness
        .poll_until_terminal(&mut conn, &start_ok.flow_id)
        .await
    {
        OAuthStatusResult::Authorized { oauth_grant_id, .. } => oauth_grant_id,
        other => panic!("expected Authorized, got {other:?}"),
    };

    // Re-auth grant MUST NOT work on createAccount (wrong purpose)
    let wrong_purpose = conn
        .create_account_with_oauth(&draft, &reauth_grant)
        .await
        .expect_err("reauth grant must not create new account");
    assert_eq!(wrong_purpose.rpc_code, Some(METHOD_NOT_PERMITTED));

    // Re-auth grant MUST NOT work on another account_id
    let wrong_acct = conn
        .update_account_with_oauth(
            "acct_aaaaaaaaaaaaaaaaaaaaaaaaaa",
            1,
            &UpdatePatchInput::default(),
            &reauth_grant,
        )
        .await
        .expect_err("reauth grant must not update different account");
    assert_eq!(wrong_acct.rpc_code, Some(METHOD_NOT_PERMITTED));

    // Re-auth grant MUST NOT work with wrong expected_revision
    let wrong_rev = conn
        .update_account_with_oauth(&account_id, 99, &UpdatePatchInput::default(), &reauth_grant)
        .await
        .expect_err("reauth grant must reject wrong expected_revision");
    assert_eq!(wrong_rev.rpc_code, Some(ACCOUNT_CONFLICT));

    // Cross-session updateAccount with this re-auth grant MUST fail
    let mut other_session = harness.connect().await;
    let cross_update = other_session
        .update_account_with_oauth(&account_id, 1, &UpdatePatchInput::default(), &reauth_grant)
        .await
        .expect_err("cross-session updateAccount must fail");
    assert_eq!(cross_update.rpc_code, Some(METHOD_NOT_PERMITTED));

    // Valid re-auth updateAccount succeeds: rev 1->2, gen 1->2, old gen 1 deleted from Keychain!
    let updated = conn
        .update_account_with_oauth(&account_id, 1, &UpdatePatchInput::default(), &reauth_grant)
        .await
        .expect("reauth updateAccount succeeds");
    assert_eq!(updated.revision, 2);

    assert!(
        harness
            .store
            .load(&CredentialKey::new(
                account_id.clone(),
                CredentialRole::OAuthRefresh,
                1,
            ))
            .is_err(),
        "old generation 1 refresh token must be cleaned up after re-auth"
    );
    let gen2 = harness
        .store
        .load(&CredentialKey::new(
            account_id.clone(),
            CredentialRole::OAuthRefresh,
            2,
        ))
        .expect("new generation 2 refresh token staged");
    assert_eq!(gen2.expose(), SENTINEL_REFRESH_TOKEN_GEN2.as_bytes());
}

// —— 7. Cancel racing with in-flight token exchange discards late result ——

#[tokio::test]
async fn cancel_racing_with_inflight_token_exchange_discards_late_result() {
    let harness = TestHarness::start(
        MICROSOFT_CONSUMER_TENANT_ID,
        "frank@outlook.com",
        "sub-frank-001",
    )
    .await;
    harness
        .idp_state
        .hold_token_exchange
        .store(true, Ordering::SeqCst);

    let mut conn = harness.connect().await;
    let start = conn
        .oauth_start(&OAuthStartRequest {
            provider: "microsoft".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let (cb_addr, cb_host) = redirect_addr(&start.redirect_uri);
    let params = parse_authorize_url_params(&start.authorize_url);
    harness.idp_state.config.lock().unwrap().expected_nonce = params["nonce"].clone();

    let entered = Arc::clone(&harness.idp_state.token_entered);
    assert!(raw_http_get(
        cb_addr,
        &format!("/?code={SENTINEL_AUTH_CODE}&state={}", params["state"]),
        &cb_host,
    )
    .await
    .unwrap()
    .status_line
    .contains("200"));

    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .expect("token exchange in flight");
    assert!(matches!(
        conn.oauth_status(&start.flow_id).await.unwrap(),
        OAuthStatusResult::Exchanging { .. }
    ));

    // Cancel while exchange is blocked in flight!
    let cancelled = conn.oauth_cancel(&start.flow_id).await.unwrap();
    assert!(cancelled.cancelled);

    // Release mock IdP response; late result MUST be discarded!
    harness.idp_state.token_release.notify_waiters();
    tokio::time::sleep(Duration::from_millis(120)).await;

    assert!(
        matches!(
            conn.oauth_status(&start.flow_id).await.unwrap(),
            OAuthStatusResult::Cancelled { .. }
        ),
        "flow must remain Cancelled after late token exchange"
    );
    assert!(
        TcpStream::connect(cb_addr).await.is_err(),
        "listener must be closed after cancel"
    );
}

// —— 8. Session disconnect & daemon shutdown clean up active listeners, flows, and unconsumed grants ——

#[tokio::test]
async fn session_disconnect_cleans_up_listener_and_unconsumed_grants() {
    let email = "grace@outlook.com";
    let harness = TestHarness::start(MICROSOFT_CONSUMER_TENANT_ID, email, "sub-grace-001").await;

    // Part A: Active flow listener shuts down on IPC disconnect
    let cb_addr_a = {
        let mut conn = harness.connect().await;
        let start = conn
            .oauth_start(&OAuthStartRequest {
                provider: "microsoft".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let (addr, _) = redirect_addr(&start.redirect_uri);
        assert!(TcpStream::connect(addr).await.is_ok(), "listener active");
        addr
        // `conn` drops here -> Unix socket closes -> api.rs invokes cancel_session!
    };

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while TcpStream::connect(cb_addr_a).await.is_ok() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "loopback listener was not cleaned up on IPC session disconnect"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Part B: Unconsumed grant is dropped on IPC disconnect
    let grant_id = {
        let mut conn = harness.connect().await;
        let start = conn
            .oauth_start(&OAuthStartRequest {
                provider: "microsoft".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let (cb_addr, cb_host) = redirect_addr(&start.redirect_uri);
        let params = parse_authorize_url_params(&start.authorize_url);
        harness.idp_state.config.lock().unwrap().expected_nonce = params["nonce"].clone();
        assert!(raw_http_get(
            cb_addr,
            &format!("/?code={SENTINEL_AUTH_CODE}&state={}", params["state"]),
            &cb_host,
        )
        .await
        .unwrap()
        .status_line
        .contains("200"));
        match harness.poll_until_terminal(&mut conn, &start.flow_id).await {
            OAuthStatusResult::Authorized { oauth_grant_id, .. } => oauth_grant_id,
            other => panic!("expected Authorized, got {other:?}"),
        }
        // Drop `conn` before createAccount -> unconsumed grant MUST be dropped!
    };

    tokio::time::sleep(Duration::from_millis(120)).await;
    // Verify grant no longer exists in OAuthFlowManager (NotFound even if queried internally)
    assert!(
        harness
            .manager
            .oauth_flows()
            .borrow_grant(1, &maild::plugin_identity::Principal::User, &grant_id, None)
            .is_err(),
        "unconsumed grant must be dropped on session disconnect"
    );

    // Part C: Daemon shutdown closes active listeners cleanly
    let mut conn = harness.connect().await;
    let start_c = conn
        .oauth_start(&OAuthStartRequest {
            provider: "microsoft".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let (cb_addr_c, _) = redirect_addr(&start_c.redirect_uri);
    harness.manager.shutdown_all().await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        TcpStream::connect(cb_addr_c).await.is_err(),
        "daemon shutdown must close active OAuth loopback listeners"
    );
}

// —— 9. HTTP & stdio origins rejected for ALL OAuth RPCs and `updateAccount` with `oauth_grant_id` ——

#[tokio::test]
async fn http_and_stdio_origins_rejected_for_oauth_rpcs_and_update_with_grant() {
    let harness = TestHarness::start(
        MICROSOFT_CONSUMER_TENANT_ID,
        "heidi@outlook.com",
        "sub-heidi-001",
    )
    .await;

    let methods_and_params: Vec<(&str, Value)> = vec![
        ("oauthStart", json!({ "provider": "microsoft" })),
        ("oauthStatus", json!({ "flow_id": "oauth_flow_dummy" })),
        ("oauthCancel", json!({ "flow_id": "oauth_flow_dummy" })),
        (
            "probeAccount",
            json!({
                "draft": harness.oauth_draft("heidi@outlook.com", true),
                "oauth_grant_id": "oauth_grant_dummy"
            }),
        ),
        (
            "createAccount",
            json!({
                "draft": harness.oauth_draft("heidi@outlook.com", true),
                "oauth_grant_id": "oauth_grant_dummy"
            }),
        ),
        (
            "updateAccount",
            json!({
                "id": "acct_aaaaaaaaaaaaaaaaaaaaaaaaaa",
                "expected_revision": 1,
                "patch": {},
                "oauth_grant_id": "oauth_grant_dummy"
            }),
        ),
    ];

    for origin in [RequestOrigin::Http, RequestOrigin::Stdio] {
        for (method, params) in &methods_and_params {
            let req = JsonRpcRequest {
                jsonrpc: "2.0".into(),
                method: (*method).into(),
                params: params.clone(),
                id: json!(1),
            };
            let resp = dispatch_with_origin(&harness.ctx, origin, &req).await;
            let err = resp
                .error
                .unwrap_or_else(|| panic!("{method} over {origin:?} must be rejected"));
            assert_eq!(
                err.code, INVALID_REQUEST,
                "{method} over {origin:?} expected INVALID_REQUEST, got {err:?}"
            );
        }
    }
}

// —— 10. Permission revocation (`accounts_manage` missing / revoked mid-session) rejected ——

#[tokio::test]
async fn missing_or_revoked_accounts_manage_capability_rejected() {
    let harness = TestHarness::start(
        MICROSOFT_CONSUMER_TENANT_ID,
        "ivan@outlook.com",
        "sub-ivan-001",
    )
    .await;

    let frontends_dir = harness._dir.path().join("frontends");
    let pkg_dir = frontends_dir.join("test-studio");
    std::fs::create_dir_all(&pkg_dir).unwrap();
    let manifest_path = pkg_dir.join("frontend.toml");

    // Start with `accounts_manage` granted
    std::fs::write(
        &manifest_path,
        "schema_version = 2\nprotocol_version = 1\nid = \"test-studio\"\nname = \"Test Studio\"\nversion = \"1.0.0\"\nlifecycle = \"independent\"\ncapabilities = [\"inbox\"]\npermissions = [\"accounts_manage\"]\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&frontends_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&pkg_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&manifest_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let broker = Arc::new(
        FrontendBroker::new(&FrontendConfig::default()).expect("frontend broker"),
    );
    broker
        .reload_from_disk(Some(&frontends_dir))
        .expect("load test frontend");
    let seam = IdentitySeam::open(harness._dir.path().join("identities.toml"));
    seam.reconcile(PluginKind::Frontend, &["test-studio"]).unwrap();
    let token = seam.reveal(PluginKind::Frontend, "test-studio").unwrap();

    harness.ctx.provide::<FrontendBroker>(broker.clone());
    harness.ctx.provide::<IdentitySeam>(seam);

    let mut conn = harness.connect().await;
    conn.authenticate(&token).await.expect("authenticate frontend");

    // With `accounts_manage`, oauthStart succeeds
    let start = conn
        .oauth_start(&OAuthStartRequest {
            provider: "microsoft".into(),
            ..Default::default()
        })
        .await
        .expect("oauthStart allowed with accounts_manage");

    // Revoke `accounts_manage` by reloading manifest without it
    std::fs::write(
        &manifest_path,
        "schema_version = 2\nprotocol_version = 1\nid = \"test-studio\"\nname = \"Test Studio\"\nversion = \"1.0.1\"\nlifecycle = \"independent\"\ncapabilities = [\"inbox\"]\npermissions = []\n",
    )
    .unwrap();
    broker
        .reload_from_disk(Some(&frontends_dir))
        .expect("reload broker");

    // Every OAuth RPC is now immediately rejected with METHOD_NOT_PERMITTED (-32016)
    let err_status = conn
        .oauth_status(&start.flow_id)
        .await
        .expect_err("revoked accounts_manage must block oauthStatus");
    assert_eq!(err_status.rpc_code, Some(METHOD_NOT_PERMITTED));

    let err_cancel = conn
        .oauth_cancel(&start.flow_id)
        .await
        .expect_err("revoked accounts_manage must block oauthCancel");
    assert_eq!(err_cancel.rpc_code, Some(METHOD_NOT_PERMITTED));

    let err_start = conn
        .oauth_start(&OAuthStartRequest {
            provider: "microsoft".into(),
            ..Default::default()
        })
        .await
        .expect_err("revoked accounts_manage must block oauthStart");
    assert_eq!(err_start.rpc_code, Some(METHOD_NOT_PERMITTED));
}

// —— 11. Platform credential store pre-flight check (`UnsupportedCredentialStore`) ——

#[tokio::test]
async fn unsupported_credential_store_fails_preflight_before_opening_listener() {
    let dir = secure_tempdir();
    let catalog_path = dir.path().join("accounts.toml");
    let sock_path = dir.path().join("unsupported.sock");

    let ctx = Context::new();
    let accounts = Arc::new(Accounts::empty());
    ctx.provide::<Accounts>(accounts.clone());
    let manager = AccountManager::start_with_store_and_oauth(
        &ctx,
        ManagedAccountsOptions { catalog_path },
        AccountCatalog::empty(),
        accounts,
        Vec::new(),
        Arc::new(UnsupportedCredentialStore),
        Arc::new(OAuth2ProviderRegistry::builtin()),
    )
    .expect("start with UnsupportedCredentialStore");
    ctx.provide::<AccountManager>(manager);

    let listener = UnixListener::bind(&sock_path).unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let server_ctx = ctx.clone();
    let server = tokio::spawn(async move {
        let _ = serve_unix(listener, server_ctx, async move {
            let _ = rx.await;
        })
        .await;
    });

    let mut conn = connect_stream(&Endpoint::Unix { path: sock_path })
        .await
        .unwrap();
    let err = conn
        .oauth_start(&OAuthStartRequest {
            provider: "microsoft".into(),
            ..Default::default()
        })
        .await
        .expect_err("unsupported platform must fail pre-flight");
    assert_eq!(err.rpc_code, Some(CREDENTIAL_UNAVAILABLE));
    assert_eq!(
        err.rpc_data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str),
        Some("unsupported_platform")
    );

    let _ = tx.send(());
    server.abort();
}

// —— 12. Real CLI (`featherpostctl`) single-StreamConnection wizard end-to-end (add + reauth) ——

#[tokio::test]
async fn cli_oauth_add_and_reauth_over_single_stream_connection_e2e() {
    let email = "judy@outlook.com";
    let harness = TestHarness::start(MICROSOFT_CONSUMER_TENANT_ID, email, "sub-judy-001").await;
    let cli_bin = env!("CARGO_BIN_EXE_featherpostctl");

    // 1. Spawn `featherpostctl --socket <sock> --json account add --oauth outlook --no-open --email judy@outlook.com`
    let mut child = tokio::process::Command::new(cli_bin)
        .args([
            "--socket",
            harness.sock_path.to_str().unwrap(),
            "--json",
            "account",
            "add",
            "--oauth",
            "outlook",
            "--no-open",
            "--email",
            email,
            "--display-name",
            "Judy Outlook",
            "--timeout-secs",
            "15",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn featherpostctl");

    let stderr = child.stderr.take().unwrap();
    let mut stderr_lines = BufReader::new(stderr).lines();
    let auth_url = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(line) = stderr_lines.next_line().await.unwrap() {
            if let Some(url) = line.strip_prefix("authorize_url: ") {
                return url.trim().to_string();
            }
        }
        panic!("featherpostctl exited without printing authorize_url");
    })
    .await
    .expect("timeout waiting for authorize_url");

    let params = parse_authorize_url_params(&auth_url);
    let redirect_uri = params.get("redirect_uri").expect("redirect_uri").clone();
    let (cb_addr, cb_host) = redirect_addr(&redirect_uri);
    {
        let mut cfg = harness.idp_state.config.lock().unwrap();
        cfg.expected_nonce = params["nonce"].clone();
        cfg.expected_code_challenge = params["code_challenge"].clone();
        cfg.expected_redirect_uri = redirect_uri;
    }

    // Complete loopback callback on the daemon's root-path listener
    let cb = raw_http_get(
        cb_addr,
        &format!("/?code={SENTINEL_AUTH_CODE}&state={}", params["state"]),
        &cb_host,
    )
    .await
    .unwrap();
    assert!(cb.status_line.contains("200"));

    // Wait for CLI to finish probe + createAccount on the SAME StreamConnection!
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .expect("cli add timeout")
        .expect("cli add output");
    assert!(
        output.status.success(),
        "cli add failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_no_secret_leak(&stdout, "cli add stdout");
    let created: Value = serde_json::from_str(stdout.trim()).expect("valid JSON from cli add");
    assert_eq!(created["persisted"], json!(true));
    assert_eq!(created["profile"]["address"], json!(email));
    assert_eq!(created["profile"]["incoming"]["auth"], json!("oauth2"));
    assert_eq!(created["profile"]["oauth"]["provider"], json!("microsoft"));
    let account_id = created["profile"]["id"].as_str().unwrap().to_string();

    // 2. Now run `featherpostctl --socket <sock> --json account reauth <id> --no-open` end-to-end!
    let mut reauth_child = tokio::process::Command::new(cli_bin)
        .args([
            "--socket",
            harness.sock_path.to_str().unwrap(),
            "--json",
            "account",
            "reauth",
            &account_id,
            "--no-open",
            "--timeout-secs",
            "15",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn featherpostctl reauth");

    let reauth_stderr = reauth_child.stderr.take().unwrap();
    let mut reauth_lines = BufReader::new(reauth_stderr).lines();
    let reauth_url = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(line) = reauth_lines.next_line().await.unwrap() {
            if let Some(url) = line.strip_prefix("authorize_url: ") {
                return url.trim().to_string();
            }
        }
        panic!("featherpostctl reauth exited without printing authorize_url");
    })
    .await
    .expect("timeout waiting for reauth authorize_url");

    let rparams = parse_authorize_url_params(&reauth_url);
    let r_redirect = rparams["redirect_uri"].clone();
    let (r_addr, r_host) = redirect_addr(&r_redirect);
    {
        let mut cfg = harness.idp_state.config.lock().unwrap();
        cfg.refresh_token = SENTINEL_REFRESH_TOKEN_GEN2.to_string();
        cfg.expected_nonce = rparams["nonce"].clone();
        cfg.expected_code_challenge = rparams["code_challenge"].clone();
        cfg.expected_redirect_uri = r_redirect;
    }

    let rcb = raw_http_get(
        r_addr,
        &format!("/?code={SENTINEL_AUTH_CODE}&state={}", rparams["state"]),
        &r_host,
    )
    .await
    .unwrap();
    assert!(rcb.status_line.contains("200"));

    let reauth_out = tokio::time::timeout(Duration::from_secs(10), reauth_child.wait_with_output())
        .await
        .expect("cli reauth timeout")
        .expect("cli reauth output");
    assert!(
        reauth_out.status.success(),
        "cli reauth failed: stdout={} stderr={}",
        String::from_utf8_lossy(&reauth_out.stdout),
        String::from_utf8_lossy(&reauth_out.stderr)
    );
    let reauth_stdout = String::from_utf8_lossy(&reauth_out.stdout);
    assert_no_secret_leak(&reauth_stdout, "cli reauth stdout");
    let updated: Value = serde_json::from_str(reauth_stdout.trim()).expect("valid JSON from reauth");
    assert_eq!(updated["id"], json!(account_id));
    assert_eq!(updated["revision"], json!(2));

    // Confirm gen 2 stored and gen 1 deleted
    assert!(harness
        .store
        .load(&CredentialKey::new(
            account_id.clone(),
            CredentialRole::OAuthRefresh,
            1
        ))
        .is_err());
    assert_eq!(
        harness
            .store
            .load(&CredentialKey::new(
                account_id,
                CredentialRole::OAuthRefresh,
                2
            ))
            .unwrap()
            .expose(),
        SENTINEL_REFRESH_TOKEN_GEN2.as_bytes()
    );
}

// —— 13. Flow TTL expiration shuts down loopback listener & rejects late callbacks ——

#[tokio::test]
async fn flow_ttl_expiration_closes_listener_and_marks_expired() {
    let dir = secure_tempdir();
    let catalog_path = dir.path().join("accounts.toml");
    let sock_path = dir.path().join("ttl.sock");

    let ctx = Context::new();
    let accounts = Arc::new(Accounts::empty());
    ctx.provide::<Accounts>(accounts.clone());
    let manager = AccountManager::start_with_store_oauth_and_ttls(
        &ctx,
        ManagedAccountsOptions { catalog_path },
        AccountCatalog::empty(),
        accounts,
        Vec::new(),
        Arc::new(MemoryCredentialStore::new()),
        Arc::new(OAuth2ProviderRegistry::builtin()),
        Duration::from_millis(120),
        Duration::from_secs(10),
    )
    .expect("start with short TTL");
    ctx.provide::<AccountManager>(manager);

    let listener = UnixListener::bind(&sock_path).unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let server_ctx = ctx.clone();
    let server = tokio::spawn(async move {
        let _ = serve_unix(listener, server_ctx, async move {
            let _ = rx.await;
        })
        .await;
    });

    let mut conn = connect_stream(&Endpoint::Unix { path: sock_path })
        .await
        .unwrap();
    let start = conn
        .oauth_start(&OAuthStartRequest {
            provider: "microsoft".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let (cb_addr, _) = redirect_addr(&start.redirect_uri);
    assert!(TcpStream::connect(cb_addr).await.is_ok());

    tokio::time::sleep(Duration::from_millis(220)).await;
    assert!(matches!(
        conn.oauth_status(&start.flow_id).await.unwrap(),
        OAuthStatusResult::Expired { .. }
    ));
    assert!(
        TcpStream::connect(cb_addr).await.is_err(),
        "expired flow must shut down its loopback listener"
    );

    let _ = tx.send(());
    server.abort();
}

// —— 14. SMTP AUTH disabled -> failed createAccount releases claim -> retry receive-only succeeds + zero broadcast leak ——

#[tokio::test]
async fn smtp_disabled_allows_receive_only_retry_with_same_grant_and_zero_broadcast_leak() {
    let email = "kate@contoso.com";
    let harness = TestHarness::start(TEST_ORG_TENANT_ID, email, "sub-kate-001").await;
    harness.smtp_auth_disabled.store(true, Ordering::SeqCst);

    let mut conn = harness.connect().await;
    let mut subscriber = harness.connect().await;

    let start = conn
        .oauth_start(&OAuthStartRequest {
            provider: "microsoft".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let (cb_addr, cb_host) = redirect_addr(&start.redirect_uri);
    let params = parse_authorize_url_params(&start.authorize_url);
    harness.idp_state.config.lock().unwrap().expected_nonce = params["nonce"].clone();
    assert!(raw_http_get(
        cb_addr,
        &format!("/?code={SENTINEL_AUTH_CODE}&state={}", params["state"]),
        &cb_host,
    )
    .await
    .unwrap()
    .status_line
    .contains("200"));

    let grant_id = match harness.poll_until_terminal(&mut conn, &start.flow_id).await {
        OAuthStatusResult::Authorized { oauth_grant_id, .. } => oauth_grant_id,
        other => panic!("expected Authorized, got {other:?}"),
    };

    // Attempt createAccount with SMTP enabled -> ProbeFailed with oauth_smtp_disabled
    let full_draft = harness.oauth_draft(email, true);
    let probe_err = conn
        .create_account_with_oauth(&full_draft, &grant_id)
        .await
        .expect_err("createAccount should fail when SMTP AUTH is disabled");
    assert_eq!(
        probe_err
            .rpc_data
            .as_ref()
            .and_then(|d| d.get("outgoing"))
            .and_then(|o| o.get("detail_code"))
            .and_then(Value::as_str),
        Some("oauth_smtp_disabled")
    );

    // Retry createAccount as Receive-Only (`outgoing: None`) with the SAME grant -> succeeds!
    let rx_only_draft = harness.oauth_draft(email, false);
    let created = conn
        .create_account_with_oauth(&rx_only_draft, &grant_id)
        .await
        .expect("receive-only retry with same grant succeeds");
    assert!(created.persisted);
    assert!(created.profile.outgoing.is_none());

    // Drain any pushed notifications on subscriber and verify ZERO secrets or grant_id leaked!
    while let Ok(Ok(incoming)) =
        tokio::time::timeout(Duration::from_millis(120), subscriber.next_incoming()).await
    {
        let serialized = format!("{incoming:?}");
        assert_no_secret_leak(&serialized, "broadcast notification");
        assert!(
            !serialized.contains(&grant_id),
            "oauth_grant_id must NEVER be broadcast: {serialized}"
        );
    }
}
