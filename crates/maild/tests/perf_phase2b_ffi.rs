//! Phase 2'B verification tests:
//! - Keychain FFI offload off the `current_thread` Tokio reactor (`accounts.rs`)
//! - `accounts.state` mutex is NEVER held across Keychain I/O
//! - In-memory credential-presence bit invalidates accurately on save / update / delete / reset
//! - System Proxy FFI offload (`proxy_preference.rs`) avoids synchronous per-connection FFI

mod common;

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cordis::Context;
use maild::account_catalog::{
    AccountCatalog, AuthMethod, CredentialKey, CredentialRole, CredentialSharing, IncomingSettings,
    OutgoingSettings, SecurityMode,
};
use maild::accounts::{
    AccountCredentials, AccountDraft, AccountManager, AccountPatch, Accounts,
    ManagedAccountsOptions,
};
use maild::credential::{CredentialError, CredentialStore, MemoryCredentialStore, SecretBuffer};
use maild::events::ProxyPreferenceChanged;
use maild::oauth::OAuth2ProviderRegistry;
use maild::proxy_preference::{ProxyService, PREFERENCE_FILE};
use maild_proxy::{ProxyEndpoint, ProxyProtocol, ProxyTarget, SystemProxySnapshot, TargetScheme};

use common::fake_mail::FakeMail;

struct SlowCredentialStore {
    inner: MemoryCredentialStore,
    delay: Duration,
    save_calls: AtomicUsize,
    load_calls: AtomicUsize,
    delete_calls: AtomicUsize,
    contains_calls: AtomicUsize,
    /// Optional hook triggered when `contains()` begins (used to prove `state` mutex is not held).
    contains_pause: Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
}

impl SlowCredentialStore {
    fn new(delay: Duration) -> Self {
        Self {
            inner: MemoryCredentialStore::new(),
            delay,
            save_calls: AtomicUsize::new(0),
            load_calls: AtomicUsize::new(0),
            delete_calls: AtomicUsize::new(0),
            contains_calls: AtomicUsize::new(0),
            contains_pause: Mutex::new(None),
        }
    }

    fn arm_contains_pause(&self) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *self.contains_pause.lock().unwrap() = Some((entered_tx, release_rx));
        (entered_rx, release_tx)
    }

    fn direct_delete(&self, key: &CredentialKey) -> bool {
        self.inner.delete(key).unwrap()
    }
}

impl CredentialStore for SlowCredentialStore {
    fn save(&self, key: &CredentialKey, secret: &[u8]) -> Result<(), CredentialError> {
        self.save_calls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.delay);
        self.inner.save(key, secret)
    }

    fn load(&self, key: &CredentialKey) -> Result<SecretBuffer, CredentialError> {
        self.load_calls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.delay);
        self.inner.load(key)
    }

    fn delete(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
        self.delete_calls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.delay);
        self.inner.delete(key)
    }

    fn list_attrs(&self) -> Result<Vec<String>, CredentialError> {
        self.inner.list_attrs()
    }

    fn contains(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
        self.contains_calls.fetch_add(1, Ordering::SeqCst);
        if let Some((entered_tx, release_rx)) = self.contains_pause.lock().unwrap().take() {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        }
        std::thread::sleep(self.delay);
        self.inner.contains(key)
    }
}

/// Runs a 5 ms timer ticker on the current `current_thread` Tokio reactor and tracks maximum
/// scheduling jitter in milliseconds. Any synchronous FFI call >= 100 ms on the reactor thread
/// would blow past the 20 ms threshold immediately.
/// Shared CI debug VMs (e.g., 3-core macOS runners) exhibit occasional 25–40 ms scheduler jitter,
/// while any synchronous FFI call on the reactor thread blocks for >= 120 ms (240 ms on 2-secret save).
const JITTER_LIMIT_MS: f64 = if cfg!(debug_assertions) { 60.0 } else { 20.0 };

struct ReactorJitterMonitor {
    stop: Arc<AtomicBool>,
    max_jitter_us: Arc<AtomicU64>,
    ticks: Arc<AtomicUsize>,
    handle: tokio::task::JoinHandle<()>,
}

impl ReactorJitterMonitor {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let max_jitter_us = Arc::new(AtomicU64::new(0));
        let ticks = Arc::new(AtomicUsize::new(0));

        let stop_c = Arc::clone(&stop);
        let max_c = Arc::clone(&max_jitter_us);
        let ticks_c = Arc::clone(&ticks);
        let period = Duration::from_millis(5);

        let handle = tokio::spawn(async move {
            let mut next = Instant::now() + period;
            while !stop_c.load(Ordering::Relaxed) {
                tokio::time::sleep_until(tokio::time::Instant::from_std(next)).await;
                let now = Instant::now();
                let jitter = now.saturating_duration_since(next);
                let jitter_us = jitter.as_micros() as u64;
                max_c.fetch_max(jitter_us, Ordering::Relaxed);
                ticks_c.fetch_add(1, Ordering::Relaxed);
                next = now + period;
            }
        });

        Self {
            stop,
            max_jitter_us,
            ticks,
            handle,
        }
    }

    fn reset_max(&self) {
        self.max_jitter_us.store(0, Ordering::Relaxed);
    }

    fn max_jitter_ms(&self) -> f64 {
        self.max_jitter_us.load(Ordering::Relaxed) as f64 / 1_000.0
    }

    async fn finish(self) -> (f64, usize) {
        self.stop.store(true, Ordering::Relaxed);
        let max_jitter = self.max_jitter_us.clone();
        let ticks = self.ticks.clone();
        let _ = self.handle.await;
        (
            max_jitter.load(Ordering::Relaxed) as f64 / 1_000.0,
            ticks.load(Ordering::Relaxed),
        )
    }
}

fn secure_tempdir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    dir
}

#[tokio::test(flavor = "current_thread")]
async fn keychain_ffi_is_offloaded_off_reactor_and_never_holds_state_mutex() {
    std::env::set_var("MAILD_TEST_ACCEPT_INVALID_CERTS", "1");
    // Start FakeMail on its own dedicated thread/runtime (just like a real remote IMAP/SMTP
    // server does not share the daemon's single-threaded `current_thread` Tokio reactor), and
    // warm OS TLS root-cert initialization once before measuring reactor jitter.
    let (server_tx, server_rx) = std::sync::mpsc::channel();
    let _server_thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let server = FakeMail::start_imap_implicit_and_smtp_starttls()
                .await
                .unwrap();
            let addrs = (server.imap_addr, server.smtp_addr);
            let _ = server_tx.send(addrs);
            std::future::pending::<()>().await;
            drop(server);
        });
    });
    let (imap_addr, smtp_addr) = server_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // Pre-warm one probe connection (or TLS stack) so cold OS TLS initialization doesn't pollute
    // the Keychain FFI jitter measurement.
    let dir = secure_tempdir();
    let catalog_path = dir.path().join("accounts.toml");
    let ctx = Context::new();
    let accounts = Arc::new(Accounts::empty());
    let slow_store = Arc::new(SlowCredentialStore::new(Duration::from_millis(120)));

    let manager = AccountManager::start_with_store_and_oauth(
        &ctx,
        ManagedAccountsOptions { catalog_path },
        AccountCatalog::empty(),
        accounts,
        Vec::new(),
        slow_store.clone(),
        Arc::new(OAuth2ProviderRegistry::builtin()),
    )
    .unwrap();

    let draft = AccountDraft {
        display_name: "Slow Keychain Test".into(),
        address: "alice@example.com".into(),
        incoming: IncomingSettings::Imap {
            server: "127.0.0.1".into(),
            port: imap_addr.port(),
            security: SecurityMode::Implicit,
            username: "alice".into(),
            mailbox: "INBOX".into(),
            idle: true,
            poll_secs: 60,
            auth: AuthMethod::Password,
        },
        outgoing: Some(OutgoingSettings::Smtp {
            server: "127.0.0.1".into(),
            port: smtp_addr.port(),
            security: SecurityMode::StartTls,
            username: "alice".into(),
            credential: CredentialSharing::Separate,
            auth: AuthMethod::Password,
        }),
    };
    let creds = AccountCredentials {
        incoming: b"in-pass-v1".to_vec(),
        outgoing: Some(b"out-pass-v1".to_vec()),
    };

    // Warm the OS TLS framework once with a read-only probe before starting jitter measurement.
    let _ = manager.probe_account(&draft, &creds).await;

    let monitor = ReactorJitterMonitor::start();
    // Let ticker settle before measuring.
    tokio::time::sleep(Duration::from_millis(15)).await;
    monitor.reset_max();

    // 1. create_account saves 2 secrets (2 * 120ms = 240ms Keychain FFI) -> offloaded off reactor!
    let (created, _active) = manager.create_account(draft, creds).await.unwrap();
    let id = created.id.clone();
    assert_eq!(slow_store.save_calls.load(Ordering::SeqCst), 2);
    let create_jitter = monitor.max_jitter_ms();
    eprintln!("[perf_phase2b_ffi] create_account (2x120ms Keychain save) max_jitter = {create_jitter:.2}ms");
    assert!(
        create_jitter < JITTER_LIMIT_MS,
        "create_account must not block current_thread reactor (jitter={create_jitter:.2}ms, limit={JITTER_LIMIT_MS}ms)"
    );

    // 2. Repeated `profiles_view` (used by `listAccountProfiles`) hits in-memory presence cache
    //    with 0 Keychain IPC calls and < 20 ms reactor jitter!
    monitor.reset_max();
    for _ in 0..50 {
        let views = manager.profiles_view(false);
        let view = views.iter().find(|v| v.id == id).unwrap();
        assert_eq!(view.credentials.incoming, "saved");
        assert_eq!(view.credentials.outgoing.as_deref(), Some("saved"));
    }
    assert_eq!(
        slow_store.contains_calls.load(Ordering::SeqCst),
        0,
        "profiles_view must use in-memory presence cache instead of Keychain IPC"
    );
    assert!(
        monitor.max_jitter_ms() < JITTER_LIMIT_MS,
        "profiles_view must not stall reactor (jitter={:.2}ms, limit={JITTER_LIMIT_MS}ms)",
        monitor.max_jitter_ms()
    );

    // 3. Cold cache miss via `profiles_view_async` offloads `store.contains` to `spawn_blocking`
    //    so even 2 * 120ms Keychain probes keep reactor jitter < 20ms!
    manager.reset_credential_presence_cache();
    monitor.reset_max();
    let views = manager.profiles_view_async(false).await;
    let view = views.iter().find(|v| v.id == id).unwrap();
    assert_eq!(view.credentials.incoming, "saved");
    assert_eq!(view.credentials.outgoing.as_deref(), Some("saved"));
    assert_eq!(slow_store.contains_calls.load(Ordering::SeqCst), 2);
    assert!(
        monitor.max_jitter_ms() < JITTER_LIMIT_MS,
        "profiles_view_async cold miss must not stall reactor (jitter={:.2}ms, limit={JITTER_LIMIT_MS}ms)",
        monitor.max_jitter_ms()
    );

    // 4. Prove `profiles_view` is strictly non-blocking cache-only: even on a cold invalidated key
    //    when `store.contains()` is paused, `profiles_view` returns immediately with `"unknown"`,
    //    schedules a background refresh off the reactor, and `has_account()` never stalls on `state`.
    let inc_key = CredentialKey::new(id.clone(), CredentialRole::Incoming, 1);
    manager.invalidate_credential_presence(&inc_key);
    let (entered_rx, release_tx) = slow_store.arm_contains_pause();
    let call_started = Instant::now();
    let cold_views = manager.profiles_view(false);
    assert!(
        call_started.elapsed() < Duration::from_millis(20),
        "cache-only profiles_view must return immediately on cold miss (took {:?})",
        call_started.elapsed()
    );
    assert_eq!(
        cold_views
            .iter()
            .find(|v| v.id == id)
            .unwrap()
            .credentials
            .incoming,
        "unknown"
    );
    tokio::task::spawn_blocking(move || {
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("background refresh should enter store.contains on invalidated key")
    })
    .await
    .unwrap();
    let lock_started = Instant::now();
    assert!(
        manager.has_account(&id),
        "has_account must acquire state mutex immediately while background store.contains is in flight"
    );
    assert!(
        lock_started.elapsed() < Duration::from_millis(20),
        "state mutex must not be blocked during Keychain I/O (waited {:?})",
        lock_started.elapsed()
    );
    let _ = release_tx.send(());
    let warm_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let views = manager.profiles_view(false);
        if views
            .iter()
            .find(|v| v.id == id)
            .unwrap()
            .credentials
            .incoming
            == "saved"
        {
            break;
        }
        assert!(
            Instant::now() < warm_deadline,
            "background presence refresh did not converge to saved"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 5. `send_from_account` (`outgoing_secret`) offloads Keychain `load` to `spawn_blocking`!
    monitor.reset_max();
    manager
        .send_from_account(&id, "bob@example.com", "Phase 2B test", "Hello off reactor")
        .await
        .unwrap();
    assert!(slow_store.load_calls.load(Ordering::SeqCst) >= 1);
    assert!(
        monitor.max_jitter_ms() < JITTER_LIMIT_MS,
        "outgoing_secret load must not stall reactor (jitter={:.2}ms, limit={JITTER_LIMIT_MS}ms)",
        monitor.max_jitter_ms()
    );

    // 6. Presence cache invalidation on update / external delete + reset / remove_account:
    monitor.reset_max();
    let updated = manager
        .update_account(
            &id,
            1,
            AccountPatch::default(),
            Some(AccountCredentials {
                incoming: b"in-pass-v2".to_vec(),
                outgoing: None,
            }),
        )
        .await
        .unwrap();
    assert_eq!(updated.revision, 2);
    assert_eq!(updated.credentials.incoming, "saved");
    assert_eq!(updated.credentials.outgoing.as_deref(), Some("saved"));
    assert!(
        monitor.max_jitter_ms() < JITTER_LIMIT_MS,
        "update_account must not stall reactor (jitter={:.2}ms, limit={JITTER_LIMIT_MS}ms)",
        monitor.max_jitter_ms()
    );

    // Simulate external deletion of the new incoming key, then reset cache -> accurately sees "missing".
    let inc_key_v2 = CredentialKey::new(id.clone(), CredentialRole::Incoming, 2);
    assert!(slow_store.direct_delete(&inc_key_v2));
    manager.invalidate_credential_presence(&inc_key_v2);
    let after_ext_delete = manager.profiles_view_async(false).await;
    assert_eq!(
        after_ext_delete
            .iter()
            .find(|v| v.id == id)
            .unwrap()
            .credentials
            .incoming,
        "missing"
    );

    // remove_account deletes remaining credentials off reactor -> jitter stays < 20 ms!
    monitor.reset_max();
    let removed = manager.remove_account(&id, 2).await.unwrap();
    assert!(removed.archived);
    assert!(
        monitor.max_jitter_ms() < JITTER_LIMIT_MS,
        "remove_account must not stall reactor (jitter={:.2}ms, limit={JITTER_LIMIT_MS}ms)",
        monitor.max_jitter_ms()
    );

    let archived_views = manager.profiles_view_async(true).await;
    let archived = archived_views.iter().find(|v| v.id == id).unwrap();
    assert_eq!(archived.credentials.incoming, "missing");

    let (_max_jitter, ticks) = monitor.finish().await;
    assert!(ticks >= 10, "expected heartbeat ticks to run concurrently");
    manager.shutdown_all().await;
}

#[tokio::test(flavor = "current_thread")]
async fn system_proxy_resolution_uses_cached_snapshot_and_async_refresh_without_stalling_reactor() {
    let dir = secure_tempdir();
    let reader_calls = Arc::new(AtomicUsize::new(0));
    let current_snap = Arc::new(Mutex::new(SystemProxySnapshot {
        http: Some(ProxyEndpoint {
            protocol: ProxyProtocol::Http,
            host: "10.0.0.1".into(),
            port: 7890,
            username: None,
            password: None,
        }),
        https: Some(ProxyEndpoint {
            protocol: ProxyProtocol::Http,
            host: "10.0.0.1".into(),
            port: 7890,
            username: None,
            password: None,
        }),
        source: "simulated_slow_scdynamicstore".into(),
        ..Default::default()
    }));

    let calls_c = Arc::clone(&reader_calls);
    let snap_c = Arc::clone(&current_snap);
    let service = Arc::new(ProxyService::open_with_system(
        dir.path().join(PREFERENCE_FILE),
        move || {
            let n = calls_c.fetch_add(1, Ordering::SeqCst);
            // Skip sleep on the very first startup read, sleep 120ms on every subsequent read.
            if n > 0 {
                std::thread::sleep(Duration::from_millis(120));
            }
            snap_c.lock().unwrap().clone()
        },
    ));
    assert_eq!(reader_calls.load(Ordering::SeqCst), 1);

    let ctx = Context::new();
    let emitted = Arc::new(AtomicUsize::new(0));
    let emitted_c = Arc::clone(&emitted);
    let _sub = ctx.on_emit::<ProxyPreferenceChanged>(move |_| {
        emitted_c.fetch_add(1, Ordering::SeqCst);
    });

    let monitor = ReactorJitterMonitor::start();
    tokio::time::sleep(Duration::from_millis(15)).await;
    monitor.reset_max();

    // 1. 100 consecutive proxy resolutions / connector builds / views MUST use cached snapshot
    //    with 0 additional synchronous OS FFI calls and < 20ms reactor jitter!
    let target = ProxyTarget::new("imap.example.com", 993, TargetScheme::Imaps);
    for _ in 0..100 {
        let sys = service.effective_system();
        assert_eq!(sys.https.as_ref().unwrap().port, 7890);
        let route = service.connector().resolve(&target);
        assert!(matches!(
            route,
            maild_proxy::ResolvedRoute::Proxy(ref ep) if ep.port == 7890
        ));
        let view = service.view(false);
        assert_eq!(view.effective_system.https.as_ref().unwrap().port, 7890);
    }
    assert_eq!(
        reader_calls.load(Ordering::SeqCst),
        1,
        "cached proxy snapshot must eliminate per-connection synchronous OS FFI"
    );
    assert!(
        monitor.max_jitter_ms() < JITTER_LIMIT_MS,
        "cached proxy resolution must not stall reactor (jitter={:.2}ms, limit={JITTER_LIMIT_MS}ms)",
        monitor.max_jitter_ms()
    );

    // 2. On-demand `refresh_system_proxy_async` offloads the 120ms OS read to `spawn_blocking`,
    //    updates snapshot + generation + emits ProxyPreferenceChanged, with reactor jitter < 20ms!
    current_snap.lock().unwrap().https.as_mut().unwrap().port = 8899;
    monitor.reset_max();
    let changed = service.refresh_system_proxy_async(Some(&ctx)).await;
    assert!(changed);
    assert_eq!(reader_calls.load(Ordering::SeqCst), 2);
    assert_eq!(service.generation(), 1);
    assert_eq!(emitted.load(Ordering::SeqCst), 1);
    assert_eq!(
        service.effective_system().https.as_ref().unwrap().port,
        8899
    );
    assert!(
        monitor.max_jitter_ms() < JITTER_LIMIT_MS,
        "refresh_system_proxy_async must offload slow OS FFI off reactor (jitter={:.2}ms, limit={JITTER_LIMIT_MS}ms)",
        monitor.max_jitter_ms()
    );

    let (_max_jitter, ticks) = monitor.finish().await;
    // Windows default timer granularity is ~15.6 ms, so a ~135 ms window delivers ~7-9 ticks
    // instead of ~25 (whereas blocking the reactor for 120 ms would still drop to <= 1 tick).
    let min_ticks = if cfg!(windows) { 5 } else { 10 };
    assert!(
        ticks >= min_ticks,
        "expected heartbeat ticks to run concurrently (ticks={ticks}, min={min_ticks})"
    );
}
