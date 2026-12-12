//! Dedicated integration test binary with a global `log::Log` installed at `LevelFilter::Trace`
//! to prove that sentinel Bearer / refresh tokens and Base64 SASL payloads NEVER leak into
//! logs (including `async_imap::imap_stream` TRACE!), events, or errors.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use maild::account_catalog::{
    generate_account_id, AuthMethod, CredentialKey, CredentialRole, OAuthAccountRef, SecurityMode,
};
use maild::credential::{CredentialStore, MemoryCredentialStore};
use maild::oauth::{
    ApprovedEndpoint, OAuth2ProviderRegistry, OAuth2ProviderSpec, OAuthHttpsEndpoint,
    OAuthMailScope, OAuthTokenService, MICROSOFT_PROVIDER_ID, MICROSOFT_SCOPE_IMAP,
    MICROSOFT_SCOPE_SMTP,
};
use maild::probe::{probe_incoming, probe_outgoing, IncomingProbe, OutgoingProbe};
use maild::transport::{Transport, TransportConfig};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const SENTINEL_ACCESS_TOKEN: &str = "SENTINEL_ACCESS_TOKEN_9876543210_SECRET";
const SENTINEL_REFRESH_TOKEN: &str = "SENTINEL_REFRESH_TOKEN_1234567890_SECRET";
const SENTINEL_ERROR_DESC: &str = "SENTINEL_UPSTREAM_ERROR_DESCRIPTION_SECRET";
const TEST_CLIENT_ID: &str = "305437cf-d1e2-42da-bb81-ac6eb5c4aa87";
const TEST_TENANT_ID: &str = "9188040d-6c67-4c5b-b112-36a304b66dad";

struct CapturingTraceLogger {
    records: Mutex<Vec<String>>,
}

static LOGGER: OnceLock<CapturingTraceLogger> = OnceLock::new();

impl log::Log for CapturingTraceLogger {
    fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        let entry = format!(
            "[{} {}] {}",
            record.level(),
            record.target(),
            record.args()
        );
        self.records.lock().unwrap().push(entry);
    }

    fn flush(&self) {}
}

fn install_trace_logger() -> &'static CapturingTraceLogger {
    let logger = LOGGER.get_or_init(|| CapturingTraceLogger {
        records: Mutex::new(Vec::new()),
    });
    let _ = log::set_logger(logger);
    log::set_max_level(log::LevelFilter::Trace);
    logger
}

fn make_tls(host: &str) -> (Vec<u8>, tokio_rustls::TlsAcceptor) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let now = std::time::SystemTime::now();
    let mut ca_params = rcgen::CertificateParams::default();
    ca_params.distinguished_name = rcgen::DistinguishedName::new();
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Trace Test CA");
    ca_params.not_before = (now - Duration::from_secs(86_400)).into();
    ca_params.not_after = (now + Duration::from_secs(3650 * 86_400)).into();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
    ];
    ca_params.use_authority_key_identifier_extension = true;
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);

    let mut leaf_params = rcgen::CertificateParams::new(vec![host.to_string()]).unwrap();
    leaf_params.distinguished_name = rcgen::DistinguishedName::new();
    leaf_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, host);
    leaf_params.not_before = (now - Duration::from_secs(86_400)).into();
    leaf_params.not_after = (now + Duration::from_secs(30 * 86_400)).into();
    leaf_params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
    leaf_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    leaf_params.use_authority_key_identifier_extension = true;
    let leaf_key = rcgen::KeyPair::generate().unwrap();
    let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

    let cfg = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![
                rustls::pki_types::CertificateDer::from(leaf_cert.der().to_vec()),
                rustls::pki_types::CertificateDer::from(ca_cert.der().to_vec()),
            ],
            rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
                leaf_key.serialize_der(),
            )),
        )
        .unwrap();
    (
        ca_cert.der().to_vec(),
        tokio_rustls::TlsAcceptor::from(Arc::new(cfg)),
    )
}

#[tokio::test]
async fn sentinel_tokens_never_leak_into_trace_logs_or_errors() {
    let logger = install_trace_logger();
    std::env::set_var("MAILD_TEST_ACCEPT_INVALID_CERTS", "1");

    let (token_ca, token_tls) = make_tls("token.trace.test");
    let (_, mail_tls) = make_tls("127.0.0.1");

    // 1. Fake HTTPS token endpoint returning sentinel access/refresh tokens (and an error on 2nd call).
    let token_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let token_port = token_listener.local_addr().unwrap().port();
    let call_num = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let call_num_srv = Arc::clone(&call_num);
    tokio::spawn(async move {
        while let Ok((tcp, _)) = token_listener.accept().await {
            let tls = token_tls.clone();
            let calls = Arc::clone(&call_num_srv);
            tokio::spawn(async move {
                let Ok(mut s) = tls.accept(tcp).await else { return };
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).await;
                let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let resp = if n == 0 {
                    let body = serde_json::json!({
                        "token_type": "Bearer",
                        "access_token": SENTINEL_ACCESS_TOKEN,
                        "refresh_token": SENTINEL_REFRESH_TOKEN,
                        "expires_in": 3600,
                        "scope": format!("{MICROSOFT_SCOPE_IMAP} {MICROSOFT_SCOPE_SMTP}")
                    })
                    .to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    let body = serde_json::json!({
                        "error": "invalid_grant",
                        "error_description": SENTINEL_ERROR_DESC
                    })
                    .to_string();
                    format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                };
                let _ = s.write_all(resp.as_bytes()).await;
                let _ = s.shutdown().await;
            });
        }
    });

    // 2. Fake IMAP 993 server (handles XOAUTH2 + SELECT + CAPABILITY + LOGOUT).
    let imap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let imap_port = imap_listener.local_addr().unwrap().port();
    let imap_tls = mail_tls.clone();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = imap_listener.accept().await {
            let tls = imap_tls.clone();
            tokio::spawn(async move {
                let Ok(s) = tls.accept(tcp).await else { return };
                let (r, mut w) = tokio::io::split(s);
                let _ = w.write_all(b"* OK ready\r\n").await;
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                    line.clear();
                    let parts: Vec<&str> = trimmed.split_whitespace().collect();
                    let (Some(tag), Some(cmd)) = (parts.first(), parts.get(1)) else { continue };
                    match cmd.to_ascii_uppercase().as_str() {
                        "AUTHENTICATE" => {
                            let _ = w.write_all(b"+ \r\n").await;
                            let mut payload = String::new();
                            let _ = reader.read_line(&mut payload).await;
                            let _ = w.write_all(format!("{tag} OK authenticated\r\n").as_bytes()).await;
                        }
                        "SELECT" => {
                            let _ = w.write_all(format!("* 0 EXISTS\r\n{tag} OK selected\r\n").as_bytes()).await;
                        }
                        "CAPABILITY" => {
                            let _ = w.write_all(format!("* CAPABILITY IMAP4rev1 IDLE\r\n{tag} OK cap\r\n").as_bytes()).await;
                        }
                        "LOGOUT" => {
                            let _ = w.write_all(format!("* BYE\r\n{tag} OK bye\r\n").as_bytes()).await;
                            return;
                        }
                        _ => {
                            let _ = w.write_all(format!("{tag} OK ok\r\n").as_bytes()).await;
                        }
                    }
                }
            });
        }
    });

    // 3. Fake SMTP STARTTLS server.
    let smtp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let smtp_port = smtp_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = smtp_listener.accept().await {
            let tls = mail_tls.clone();
            tokio::spawn(async move {
                let _ = tcp.write_all(b"220 smtp.trace ESMTP\r\n").await;
                async fn read_plain(s: &mut tokio::net::TcpStream) -> String {
                    let mut out = Vec::new();
                    let mut b = [0u8; 1];
                    while s.read(&mut b).await.unwrap_or(0) > 0 {
                        if b[0] == b'\n' {
                            break;
                        }
                        out.push(b[0]);
                    }
                    String::from_utf8_lossy(&out)
                        .trim_end_matches('\r')
                        .to_string()
                }
                let _ = read_plain(&mut tcp).await;
                let _ = tcp.write_all(b"250-smtp.trace\r\n250 STARTTLS\r\n").await;
                let _ = read_plain(&mut tcp).await;
                let _ = tcp.write_all(b"220 Go ahead\r\n").await;
                let Ok(s) = tls.accept(tcp).await else { return };
                let (r, mut w) = tokio::io::split(s);
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let cmd = line.trim_end_matches(['\r', '\n']).to_string();
                    line.clear();
                    let upper = cmd.to_ascii_uppercase();
                    if upper.starts_with("EHLO") {
                        let _ = w.write_all(b"250-smtp.trace\r\n250 AUTH XOAUTH2\r\n").await;
                    } else if upper == "AUTH XOAUTH2" {
                        let _ = w.write_all(b"334\r\n").await;
                        let mut b64 = String::new();
                        let _ = reader.read_line(&mut b64).await;
                        let _ = w.write_all(b"235 OK\r\n").await;
                    } else if upper.starts_with("MAIL FROM") || upper.starts_with("RCPT TO") {
                        let _ = w.write_all(b"250 OK\r\n").await;
                    } else if upper == "DATA" {
                        let _ = w.write_all(b"354 Go\r\n").await;
                        let mut d = String::new();
                        while reader.read_line(&mut d).await.unwrap_or(0) > 0 {
                            let done = d == ".\r\n";
                            d.clear();
                            if done { break; }
                        }
                        let _ = w.write_all(b"250 Queued\r\n").await;
                    } else if upper == "QUIT" {
                        let _ = w.write_all(b"221 Bye\r\n").await;
                        return;
                    }
                }
            });
        }
    });

    // Run token refresh + IMAP XOAUTH2 probe + SMTP XOAUTH2 send & probe + error refresh!
    let mut spec = OAuth2ProviderSpec::microsoft();
    spec.token_endpoint = OAuthHttpsEndpoint::new("token.trace.test", token_port, "/token")
        .with_connect_host_override("127.0.0.1");
    spec.approved_imap_endpoints =
        vec![ApprovedEndpoint::new("127.0.0.1", imap_port, SecurityMode::Implicit)];
    spec.approved_smtp_endpoints =
        vec![ApprovedEndpoint::new("127.0.0.1", smtp_port, SecurityMode::StartTls)];
    spec.extra_root_ca_der = Some(token_ca);

    let store = Arc::new(MemoryCredentialStore::new());
    let acct = generate_account_id();
    store
        .save(
            &CredentialKey::new(&acct, CredentialRole::OAuthRefresh, 1),
            SENTINEL_REFRESH_TOKEN.as_bytes(),
        )
        .unwrap();
    let svc = OAuthTokenService::new(
        Arc::new(OAuth2ProviderRegistry::from_specs([spec])),
        store,
        None,
    );
    let oauth_ref = OAuthAccountRef {
        provider: MICROSOFT_PROVIDER_ID.into(),
        client_id: TEST_CLIENT_ID.into(),
        issuer: format!("https://login.microsoftonline.com/{TEST_TENANT_ID}/v2.0"),
        subject: "sub-trace".into(),
        credential_generation: 1,
    };

    let access_token = svc
        .get_access_token(&acct, &oauth_ref, OAuthMailScope::Imap)
        .await
        .unwrap();
    assert_eq!(access_token.as_str(), SENTINEL_ACCESS_TOKEN);

    // IMAP 993 XOAUTH2 under global TRACE logger!
    let imap_out = probe_incoming(
        IncomingProbe {
            server: "127.0.0.1",
            port: imap_port,
            security: SecurityMode::Implicit,
            username: "alice@outlook.com",
            secret: access_token.as_bytes(),
            mailbox: "INBOX",
            idle: true,
            auth: AuthMethod::OAuth2,
        },
        Duration::from_secs(5),
    )
    .await;
    assert!(imap_out.ok, "{imap_out:?}");

    // Confirm global log::max_level() was restored to Trace after IMAP XOAUTH2 finished!
    assert_eq!(log::max_level(), log::LevelFilter::Trace);

    // SMTP STARTTLS XOAUTH2 probe & send!
    let smtp_out = probe_outgoing(
        OutgoingProbe {
            server: "127.0.0.1",
            port: smtp_port,
            security: SecurityMode::StartTls,
            username: "alice@outlook.com",
            secret: Some(access_token.as_bytes()),
            auth: AuthMethod::OAuth2,
        },
        Duration::from_secs(5),
    )
    .await;
    assert!(smtp_out.ok, "{smtp_out:?}");

    Transport::from_config(TransportConfig {
        server: "127.0.0.1".into(),
        port: smtp_port,
        username: "alice@outlook.com".into(),
        password: access_token.to_string(),
        tls: "starttls".into(),
        accept_invalid_certs: true,
        auth: AuthMethod::OAuth2,
    })
    .send("alice@outlook.com", "bob@example.test", "trace", "check")
    .await
    .unwrap();

    // Error refresh with sentinel error_description!
    svc.purge_account(&acct).await;
    let err = svc
        .get_access_token(&acct, &oauth_ref, OAuthMailScope::Imap)
        .await
        .unwrap_err();
    let err_display = format!("{err} | {err:?}");
    assert!(!err_display.contains(SENTINEL_ERROR_DESC), "{err_display}");
    assert!(!err_display.contains(SENTINEL_ACCESS_TOKEN), "{err_display}");
    assert!(!err_display.contains(SENTINEL_REFRESH_TOKEN), "{err_display}");

    // Verify ZERO sentinel values (raw OR Base64 SASL!) appeared in ANY captured TRACE log!
    let sasl_raw = format!(
        "user=alice@outlook.com\x01auth=Bearer {SENTINEL_ACCESS_TOKEN}\x01\x01"
    );
    let sasl_b64 = base64::engine::general_purpose::STANDARD.encode(sasl_raw.as_bytes());
    let access_b64 = base64::engine::general_purpose::STANDARD.encode(SENTINEL_ACCESS_TOKEN.as_bytes());

    let captured = logger.records.lock().unwrap().clone();
    // Sanity check: non-auth IMAP commands AFTER auth DID log at TRACE (proving our logger works!).
    assert!(
        captured.iter().any(|line| line.contains("async_imap::imap_stream")),
        "expected non-auth IMAP TRACE logs after auth guard dropped"
    );
    for line in &captured {
        assert!(!line.contains(SENTINEL_ACCESS_TOKEN), "access token leaked in log: {line}");
        assert!(!line.contains(SENTINEL_REFRESH_TOKEN), "refresh token leaked in log: {line}");
        assert!(!line.contains(SENTINEL_ERROR_DESC), "error_description leaked in log: {line}");
        assert!(!line.contains(&sasl_b64), "Base64 XOAUTH2 SASL leaked in log: {line}");
        assert!(!line.contains(&access_b64), "Base64 access token leaked in log: {line}");
    }
}
