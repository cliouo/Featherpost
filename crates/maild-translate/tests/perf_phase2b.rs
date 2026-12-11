use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use maild_proxy::{
    CustomProxyConfig, ProxyConfig, ProxyMode, ProxyProtocol, ResolveOptions, SystemProxySnapshot,
};
use maild_translate::{
    BatchLimits, CacheConfig, CacheKeyInput, CacheWriteInput, CacheWriteOutcome, ContentKind,
    NormalizedServiceIdentity, OpenAiCompatibleProvider, OpenAiHttpLimits, ProxySnapshotOutcome,
    ResolvedOpenAiConfig, TextBlock, TranslateDocumentRequest, TranslateError, TranslatedBlock,
    TranslationBatchRequest, TranslationCache, TranslationEngine, TranslationProvider,
    TranslationRegistry, BUILTIN_OPENAI_PROVIDER_ID, CACHE_DB_SCHEMA_VERSION, CACHE_SCHEMA_VERSION,
    CHUNKER_AND_PLACEHOLDER_VERSION, DEFAULT_CACHE_MAX_ENTRIES, DEFAULT_CACHE_MAX_LOGICAL_BYTES,
    PROMPT_VERSION, READ_TOUCH_THROTTLE_MS, TRANSLATION_CACHE_FILE,
};
use rusqlite::{params, Connection};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use zeroize::Zeroizing;

fn explain_plan_details(conn: &Connection, sql: &str) -> Vec<String> {
    let explain_sql = format!("EXPLAIN QUERY PLAN {sql}");
    let mut stmt = conn.prepare(&explain_sql).unwrap();
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(3))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    rows
}

fn make_cache_write(key: &str, text: &str, translated: &str) -> CacheWriteInput {
    CacheWriteInput {
        cache_key: key.to_string(),
        provider_id: BUILTIN_OPENAI_PROVIDER_ID.to_string(),
        provider_variant_revision: "https://api.openai.com:443/v1|gpt-4o-mini".to_string(),
        content_kind: ContentKind::Plain,
        source_lang: "en".to_string(),
        target_lang: "zh-CN".to_string(),
        expected_blocks: vec![TextBlock {
            id: 0,
            text: text.to_string(),
            anchors: vec![],
        }],
        translated_blocks: vec![TranslatedBlock {
            id: 0,
            text: translated.to_string(),
        }],
    }
}

#[test]
fn translation_cache_explain_query_plan_uses_covering_index_without_table_scan_or_temp_btree() {
    let dir = tempfile::tempdir().unwrap();
    let cache = TranslationCache::open(dir.path()).unwrap();
    let epoch = cache.current_clear_epoch().unwrap();
    cache
        .put_atomic(make_cache_write("k0", "hello", "你好"), epoch)
        .unwrap();

    let conn = Connection::open(cache.db_path()).unwrap();

    // Verify obsolete narrow index was dropped and covering LRU index exists.
    let indexes: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'translation_entries'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert!(
        indexes
            .iter()
            .any(|n| n == "idx_translation_entries_lru_cover"),
        "expected covering LRU index, got {indexes:?}"
    );
    assert!(
        !indexes.iter().any(|n| n == "idx_translation_entries_lru"),
        "obsolete narrow LRU index must be dropped, got {indexes:?}"
    );

    // 1. LRU victim selection query: must use covering index with 0 table SCAN and 0 TEMP B-TREE.
    let lru_plan = explain_plan_details(
        &conn,
        "SELECT cache_key, logical_bytes FROM translation_entries \
         ORDER BY last_accessed_at_ms ASC, created_at_ms ASC, cache_key ASC",
    );
    assert!(
        lru_plan
            .iter()
            .any(|d| d.contains("USING COVERING INDEX idx_translation_entries_lru_cover")),
        "LRU victim scan must use covering index, got: {lru_plan:?}"
    );
    for detail in &lru_plan {
        assert!(
            !detail.contains("TEMP B-TREE"),
            "LRU victim scan must have 0 TEMP B-TREE, got: {lru_plan:?}"
        );
        assert!(
            !(detail.contains("SCAN translation_entries")
                && !detail.contains("USING COVERING INDEX")),
            "LRU victim scan must not perform a bare table SCAN, got: {lru_plan:?}"
        );
    }

    // 2. Quota aggregation query: must use covering index (never scans payload_json overflow pages).
    let quota_plan = explain_plan_details(
        &conn,
        "SELECT COUNT(*), COALESCE(SUM(logical_bytes), 0) FROM translation_entries",
    );
    assert!(
        quota_plan
            .iter()
            .any(|d| d.contains("USING COVERING INDEX idx_translation_entries_lru_cover")),
        "quota sum/count must use covering index, got: {quota_plan:?}"
    );
    for detail in &quota_plan {
        assert!(
            !detail.contains("TEMP B-TREE"),
            "quota sum/count must have 0 TEMP B-TREE, got: {quota_plan:?}"
        );
        assert!(
            !(detail.contains("SCAN translation_entries")
                && !detail.contains("USING COVERING INDEX")),
            "quota sum/count must not perform a bare table SCAN, got: {quota_plan:?}"
        );
    }

    // 3. Expiry sweep and point lookup use index SEARCH without table SCAN or TEMP B-TREE.
    let exp_plan = explain_plan_details(
        &conn,
        "DELETE FROM translation_entries WHERE expires_at_ms <= 1000",
    );
    assert!(
        exp_plan
            .iter()
            .any(|d| d
                .contains("SEARCH translation_entries USING INDEX idx_translation_entries_exp")),
        "expiry prune must use expiry index SEARCH, got: {exp_plan:?}"
    );

    let point_plan = explain_plan_details(
        &conn,
        "SELECT provider_id, payload_json, last_accessed_at_ms FROM translation_entries WHERE cache_key = 'k0'",
    );
    assert!(
        point_plan
            .iter()
            .any(|d| d.contains("SEARCH translation_entries USING INDEX")),
        "point lookup must use primary key index SEARCH, got: {point_plan:?}"
    );
}

#[test]
fn translation_cache_2000_entries_zero_wal_delta_on_1000_hits_and_fast_batch_eviction() {
    let dir = tempfile::tempdir().unwrap();
    let clock_ms = Arc::new(AtomicI64::new(10_000_000));
    let clock_c = Arc::clone(&clock_ms);

    let cache = TranslationCache::open_with_clock(
        dir.path(),
        CacheConfig {
            max_entries: DEFAULT_CACHE_MAX_ENTRIES,
            max_logical_bytes: DEFAULT_CACHE_MAX_LOGICAL_BYTES,
            ttl: Duration::from_secs(30 * 24 * 3600),
        },
        move || clock_c.load(Ordering::SeqCst),
    )
    .unwrap();

    // Seed 2,009 entries totaling ~32 MiB logical bytes (~16.7 KiB each) under the default
    // 512 KiB SQLite page cache so inserting 1 normal translated email triggers 10 LRU evictions
    // in a single batch under `CacheConfig::default()` (2,000 entries / 32 MiB quota).
    let single_text = "x".repeat(16_680);
    let expected_block = vec![TextBlock {
        id: 0,
        text: "s".repeat(16_680),
        anchors: vec![],
    }];
    let payload_json = serde_json::to_string(&vec![TranslatedBlock {
        id: 0,
        text: single_text.clone(),
    }])
    .unwrap();
    let entry_bytes = payload_json.len() as i64;
    let seed_count: i64 = 2_009;
    assert!(
        entry_bytes * seed_count <= DEFAULT_CACHE_MAX_LOGICAL_BYTES as i64,
        "seed payload ({}) must fit within 32 MiB quota",
        entry_bytes * seed_count
    );
    assert!(
        entry_bytes * seed_count >= DEFAULT_CACHE_MAX_LOGICAL_BYTES as i64 - 65_536,
        "seed payload ({}) should exercise full ~32 MiB cache footprint",
        entry_bytes * seed_count
    );

    {
        let mut conn = Connection::open(cache.db_path()).unwrap();
        let tx = conn.transaction().unwrap();
        let mut stmt = tx
            .prepare(
                "INSERT INTO translation_entries (
                    cache_key, provider_id, provider_variant_revision, content_kind,
                    source_lang, target_lang, payload_json, logical_bytes,
                    created_at_ms, last_accessed_at_ms, expires_at_ms
                 ) VALUES (?1, ?2, ?3, 'plain', 'en', 'zh-CN', ?4, ?5, ?6, ?7, ?8)",
            )
            .unwrap();
        let base_ts = clock_ms.load(Ordering::SeqCst);
        let exp_ts = base_ts + 30 * 24 * 3600 * 1_000;
        for i in 0..seed_count {
            let key = format!("entry-{i:04}");
            let ts = base_ts + i;
            stmt.execute(params![
                key,
                BUILTIN_OPENAI_PROVIDER_ID,
                "v1",
                payload_json,
                entry_bytes,
                ts,
                ts,
                exp_ts,
            ])
            .unwrap();
        }
        drop(stmt);
        tx.commit().unwrap();
        // Checkpoint so WAL starts clean before measuring read-path WAL delta.
        let _: (i64, i64, i64) = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
    }

    // 1. Run 1,000 repeated `get()` hits within 60 seconds -> WAL size delta MUST be 0 bytes!
    let wal_before = cache.stats().unwrap().physical_wal_bytes;
    for step in 0..1_000 {
        clock_ms.fetch_add(60, Ordering::SeqCst); // 1,000 * 60ms = 60s (< 1h throttle)
        let key = format!("entry-{:04}", step % 100);
        let hit = cache.get(&key, &expected_block).unwrap();
        assert!(hit.is_some(), "expected cache hit for {key}");
    }
    let wal_after = cache.stats().unwrap().physical_wal_bytes;
    assert_eq!(
        wal_after.saturating_sub(wal_before),
        0,
        "1,000 read hits within 60s must produce 0 bytes WAL delta (before={wal_before}, after={wal_after})"
    );

    // 2. Advance past 1h throttle and touch entry-0000 -> its last_accessed_at_ms refreshes so it
    //    is NOT evicted when we trigger 10 evictions!
    clock_ms.fetch_add(READ_TOUCH_THROTTLE_MS + 10_000, Ordering::SeqCst);
    assert!(cache.get("entry-0000", &expected_block).unwrap().is_some());

    // 3. Insert a normal translated email entry triggering 10 LRU evictions in one batch
    //    (2,009 + 1 - 2,000 = 10 victims: entry-0001..=entry-0010) -> assert `put_atomic` < 5 ms!
    let trigger_src = "s".repeat(4_096);
    let trigger_tr = "z".repeat(4_096);
    let trigger_input = make_cache_write("entry-trigger-10", &trigger_src, &trigger_tr);
    let epoch = cache.current_clear_epoch().unwrap();

    // Warm the single connection's prepared statements & covering-index pages (just like production
    // steady state) before timing the 10-eviction put_atomic.
    let _ = cache.stats().unwrap();

    let started = Instant::now();
    let outcome = cache.put_atomic(trigger_input, epoch).unwrap();
    let elapsed = started.elapsed();
    assert_eq!(outcome, CacheWriteOutcome::Committed);
    eprintln!(
        "[perf_phase2b] translation_cache 2000-entry 32MiB 10-eviction put_atomic = {:?}",
        elapsed
    );
    assert!(
        elapsed < Duration::from_millis(5),
        "10-eviction put_atomic at 2,000 entries / 32 MiB must complete in < 5 ms, took {:?}",
        elapsed
    );

    let stats_after = cache.stats().unwrap();
    assert_eq!(
        stats_after.entry_count, DEFAULT_CACHE_MAX_ENTRIES as u64,
        "2,009 + 1 inserted - 10 evicted = 2,000 entries"
    );
    assert!(stats_after.logical_bytes <= DEFAULT_CACHE_MAX_LOGICAL_BYTES as u64);

    // Touched entry-0000 survived; oldest untouched entry-0001..=entry-0010 were evicted!
    assert!(
        cache.get("entry-0000", &expected_block).unwrap().is_some(),
        "touched entry-0000 must survive LRU eviction"
    );
    for idx in 1..=10 {
        let evicted_key = format!("entry-{idx:04}");
        assert!(
            cache.get(&evicted_key, &expected_block).unwrap().is_none(),
            "{evicted_key} should have been evicted"
        );
    }
    assert!(
        cache.get("entry-0011", &expected_block).unwrap().is_some(),
        "entry-0011 should still be cached"
    );
}

#[test]
fn translation_cache_migrates_v1_db_seamlessly_with_zero_data_loss() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join(TRANSLATION_CACHE_FILE);

    let blocks = vec![TextBlock {
        id: 0,
        text: "Hello from v1".into(),
        anchors: vec![],
    }];
    let key = CacheKeyInput {
        schema_ver: CACHE_SCHEMA_VERSION,
        resolved_source_lang: "en",
        resolved_target_lang: "zh-CN",
        content_kind: ContentKind::Plain,
        chunker_and_placeholder_ver: CHUNKER_AND_PLACEHOLDER_VERSION,
        prompt_ver: PROMPT_VERSION,
        blocks: &blocks,
        provider_id: BUILTIN_OPENAI_PROVIDER_ID,
        provider_variant_revision: "v1-rev",
    }
    .compute_key();
    let payload_json = serde_json::to_string(&vec![TranslatedBlock {
        id: 0,
        text: "来自 v1 的你好".into(),
    }])
    .unwrap();

    // Create a genuine legacy v1 translation_cache.sqlite3 on disk.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE cache_meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
             INSERT INTO cache_meta (key, value) VALUES ('clear_epoch', 7);
             CREATE TABLE translation_entries (
                cache_key TEXT PRIMARY KEY,
                provider_id TEXT NOT NULL,
                provider_variant_revision TEXT NOT NULL,
                content_kind TEXT NOT NULL,
                source_lang TEXT NOT NULL,
                target_lang TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                logical_bytes INTEGER NOT NULL,
                created_at_ms INTEGER NOT NULL,
                last_accessed_at_ms INTEGER NOT NULL,
                expires_at_ms INTEGER NOT NULL
             );
             CREATE INDEX idx_translation_entries_lru
                ON translation_entries (last_accessed_at_ms ASC);
             CREATE INDEX idx_translation_entries_exp
                ON translation_entries (expires_at_ms ASC);
             PRAGMA user_version = 1;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO translation_entries VALUES (?1, ?2, 'v1-rev', 'plain', 'en', 'zh-CN', ?3, ?4, 1000, 1000, 9999999999999)",
            params![key, BUILTIN_OPENAI_PROVIDER_ID, payload_json, payload_json.len() as i64],
        )
        .unwrap();
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    // Open with v2 TranslationCache -> migrates automatically with zero data loss.
    let cache = TranslationCache::open(dir.path()).unwrap();
    assert_eq!(cache.current_clear_epoch().unwrap(), 7);

    let hit = cache
        .get(&key, &blocks)
        .unwrap()
        .expect("legacy v1 entry must remain readable after v2 migration");
    assert_eq!(hit.items[0].text, "来自 v1 的你好");

    let conn = Connection::open(&db_path).unwrap();
    let user_ver: u32 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(user_ver, CACHE_DB_SCHEMA_VERSION);

    let has_old_idx: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_translation_entries_lru'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(has_old_idx, 0);

    let has_new_idx: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_translation_entries_lru_cover'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(has_new_idx, 1);
    drop(conn);
    drop(cache);

    // Reopen is idempotent.
    let reopened = TranslationCache::open(dir.path()).unwrap();
    assert_eq!(reopened.current_clear_epoch().unwrap(), 7);
    assert_eq!(
        reopened.get(&key, &blocks).unwrap().unwrap().items[0].text,
        "来自 v1 的你好"
    );

    // Future schema version fails closed.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "user_version", 99u32).unwrap();
    }
    assert!(matches!(
        TranslationCache::open(dir.path()),
        Err(TranslateError::Cache(_))
    ));
}

async fn read_one_http_request<S: tokio::io::AsyncRead + Unpin>(
    stream: &mut S,
    buf: &mut Vec<u8>,
) -> Option<(String, String)> {
    let mut tmp = [0u8; 4096];
    let header_end;
    let content_len;
    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers_str = String::from_utf8_lossy(&buf[..pos]);
            let mut cl = 0usize;
            for line in headers_str.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        cl = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            header_end = pos + 4;
            content_len = cl;
            break;
        }
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let body = String::from_utf8_lossy(&buf[header_end..header_end + content_len]).to_string();
    buf.drain(..header_end + content_len);
    Some((headers, body))
}

fn echo_openai_translation_json(req_body: &str) -> String {
    let parsed: serde_json::Value = serde_json::from_str(req_body).unwrap();
    let user_str = parsed["messages"][1]["content"].as_str().unwrap();
    let envelope: serde_json::Value = serde_json::from_str(user_str).unwrap();
    let items: Vec<serde_json::Value> = envelope["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            serde_json::json!({
                "id": item["id"].as_u64().unwrap(),
                "text": format!("ZH:{}", item["text"].as_str().unwrap()),
            })
        })
        .collect();
    let content = serde_json::json!({ "items": items }).to_string();
    serde_json::json!({
        "choices": [{
            "message": { "content": content }
        }]
    })
    .to_string()
}

fn keep_alive_json_response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
        body.len()
    )
}

async fn spawn_keepalive_http_server() -> (SocketAddr, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let accepted_c = Arc::clone(&accepted);
    let requests_c = Arc::clone(&requests);

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            accepted_c.fetch_add(1, Ordering::SeqCst);
            let reqs = Arc::clone(&requests_c);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                while let Some((_headers, body)) =
                    read_one_http_request(&mut stream, &mut buf).await
                {
                    reqs.fetch_add(1, Ordering::SeqCst);
                    let resp_body = echo_openai_translation_json(&body);
                    let resp = keep_alive_json_response(&resp_body);
                    if stream.write_all(resp.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    (addr, accepted, requests)
}

#[tokio::test]
async fn persistent_client_reuses_pooled_connections_across_10_batches_and_unchanged_proxy_snapshots(
) {
    let (addr, accepted, requests) = spawn_keepalive_http_server().await;

    let provider = Arc::new(OpenAiCompatibleProvider::new(OpenAiHttpLimits {
        batch_limits: BatchLimits {
            max_batch_items: 1,
            max_batch_chars: 1_000,
            max_concurrency: 1,
        },
        ..OpenAiHttpLimits::default()
    }));
    provider
        .apply_proxy_snapshot(ProxyConfig::default(), SystemProxySnapshot::default(), 1)
        .unwrap();
    provider.set_config(Some(ResolvedOpenAiConfig {
        identity: NormalizedServiceIdentity::parse(&format!("http://127.0.0.1:{}/v1", addr.port()))
            .unwrap(),
        model: "qwen2.5:7b".into(),
        api_key: None,
        allow_plaintext_lan: false,
        revision: 1,
    }));

    let dir = tempfile::tempdir().unwrap();
    let cache = Arc::new(TranslationCache::open(dir.path()).unwrap());
    let reg = Arc::new(TranslationRegistry::new());
    reg.register_builtin(provider.clone()).unwrap();
    let engine = TranslationEngine::new(reg, cache);

    let blocks: Vec<TextBlock> = (0..10)
        .map(|i| TextBlock {
            id: i,
            text: format!("Batch sentence number {i}"),
            anchors: vec![],
        })
        .collect();

    let res = engine
        .translate_document(TranslateDocumentRequest::new(
            "job-pool-10",
            BUILTIN_OPENAI_PROVIDER_ID,
            "en",
            "zh-CN",
            ContentKind::Plain,
            blocks,
        ))
        .await
        .unwrap();
    assert_eq!(res.items.len(), 10);
    assert_eq!(requests.load(Ordering::SeqCst), 10);
    assert!(
        accepted.load(Ordering::SeqCst) <= 1,
        "10 sequential loopback batches must reuse 1 pooled TCP connection, accepted={}",
        accepted.load(Ordering::SeqCst)
    );

    // Applying a newer generation with identical ProxyConfig + SystemProxySnapshot must NOT
    // rebuild the reqwest::Client or drop the warm connection pool!
    assert_eq!(
        provider
            .apply_proxy_snapshot(ProxyConfig::default(), SystemProxySnapshot::default(), 2)
            .unwrap(),
        ProxySnapshotOutcome::Applied { generation: 2 }
    );
    let _ = provider
        .translate_batch(TranslationBatchRequest {
            job_id: "job-pool-11".into(),
            batch_index: 0,
            source_lang: Some("en".into()),
            target_lang: "zh-CN".into(),
            content_kind: ContentKind::Plain,
            items: vec![TextBlock {
                id: 0,
                text: "Reuse warm pool".into(),
                anchors: vec![],
            }],
            deadline: None,
        })
        .await
        .unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 11);
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "unchanged proxy snapshot generation bump must keep warm connection pool intact"
    );
}

#[tokio::test]
async fn persistent_client_pools_tls_connections_across_10_batch_public_https_job() {
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let accepted_tunnels = Arc::new(AtomicUsize::new(0));
    let handled_requests = Arc::new(AtomicUsize::new(0));
    let accepted_c = Arc::clone(&accepted_tunnels);
    let handled_c = Arc::clone(&handled_requests);

    let cert =
        rcgen::generate_simple_self_signed(vec!["api.openai.pool.test".to_string()]).unwrap();
    let cert_der = cert.cert.der().clone();
    let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(cert.signing_key.serialize_der().into());
    let tls_cfg = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap(),
    );
    let tls_acceptor = tokio_rustls::TlsAcceptor::from(tls_cfg);

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = proxy_listener.accept().await {
            let tunnels = Arc::clone(&accepted_c);
            let reqs = Arc::clone(&handled_c);
            let acceptor = tls_acceptor.clone();
            tokio::spawn(async move {
                let mut connect_buf = Vec::new();
                let mut tmp = [0u8; 1024];
                loop {
                    let Ok(n) = stream.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    connect_buf.extend_from_slice(&tmp[..n]);
                    if connect_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                if !String::from_utf8_lossy(&connect_buf).starts_with("CONNECT ") {
                    return;
                }
                if stream
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                let Ok(mut tls_stream) = acceptor.accept(stream).await else {
                    return;
                };
                tunnels.fetch_add(1, Ordering::SeqCst);
                let mut req_buf = Vec::new();
                while let Some((_headers, body)) =
                    read_one_http_request(&mut tls_stream, &mut req_buf).await
                {
                    reqs.fetch_add(1, Ordering::SeqCst);
                    // Simulate minimal realistic upstream latency (10ms) so hyper's pool
                    // doesn't race speculative connects against sub-millisecond localhost replies.
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    let resp_body = echo_openai_translation_json(&body);
                    let resp = keep_alive_json_response(&resp_body);
                    if tls_stream.write_all(resp.as_bytes()).await.is_err()
                        || tls_stream.flush().await.is_err()
                    {
                        break;
                    }
                }
            });
        }
    });

    let max_concurrency = 3;
    let provider = Arc::new(OpenAiCompatibleProvider::new(OpenAiHttpLimits {
        batch_limits: BatchLimits {
            max_batch_items: 1,
            max_batch_chars: 1_000,
            max_concurrency,
        },
        ..OpenAiHttpLimits::default()
    }));
    provider.set_test_options(ResolveOptions::default(), true);
    provider
        .apply_proxy_snapshot(
            ProxyConfig {
                mode: ProxyMode::Custom,
                custom: Some(CustomProxyConfig {
                    protocol: ProxyProtocol::Http,
                    host: "127.0.0.1".into(),
                    port: proxy_addr.port(),
                    username: None,
                    password: None,
                    bypass: vec![],
                }),
            },
            SystemProxySnapshot::default(),
            1,
        )
        .unwrap();
    provider.set_config(Some(ResolvedOpenAiConfig {
        identity: NormalizedServiceIdentity::parse("https://api.openai.pool.test/v1").unwrap(),
        model: "gpt-4o-mini".into(),
        api_key: Some(Zeroizing::new("sk-pool-test".into())),
        allow_plaintext_lan: false,
        revision: 1,
    }));

    let dir = tempfile::tempdir().unwrap();
    let cache = Arc::new(TranslationCache::open(dir.path()).unwrap());
    let reg = Arc::new(TranslationRegistry::new());
    reg.register_builtin(provider).unwrap();
    let engine = TranslationEngine::new(reg, cache);

    let blocks: Vec<TextBlock> = (0..10)
        .map(|i| TextBlock {
            id: i,
            text: format!("Public HTTPS pooled batch {i}"),
            anchors: vec![],
        })
        .collect();

    let res = engine
        .translate_document(TranslateDocumentRequest::new(
            "job-https-pool-10",
            BUILTIN_OPENAI_PROVIDER_ID,
            "en",
            "zh-CN",
            ContentKind::Plain,
            blocks,
        ))
        .await
        .unwrap();
    assert_eq!(res.items.len(), 10);
    assert_eq!(handled_requests.load(Ordering::SeqCst), 10);
    assert!(
        accepted_tunnels.load(Ordering::SeqCst) <= max_concurrency,
        "10-batch public HTTPS job must reuse pooled TLS connections (accepted={} > max_concurrency={})",
        accepted_tunnels.load(Ordering::SeqCst),
        max_concurrency
    );
}

#[tokio::test]
async fn connect_time_ssrf_dns_resolver_blocks_private_ips_and_preserves_local_providers() {
    let (local_addr, accepted, requests) = spawn_keepalive_http_server().await;

    let provider = OpenAiCompatibleProvider::new(OpenAiHttpLimits {
        connect_timeout: Duration::from_secs(3),
        total_deadline: Duration::from_secs(5),
        ..OpenAiHttpLimits::default()
    });
    provider.set_test_options(ResolveOptions::default(), true);
    provider
        .apply_proxy_snapshot(
            ProxyConfig {
                mode: ProxyMode::Direct,
                custom: None,
            },
            SystemProxySnapshot::default(),
            1,
        )
        .unwrap();

    // 1. Public HTTPS endpoint resolving to loopback / RFC1918 / link-local / CGNAT / ULA /
    //    mixed public+private MUST be rejected at connect time with `DnsBlocked` and 0 TCP hits.
    let blocked_sets: Vec<Vec<IpAddr>> = vec![
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))],
        vec![IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1))],
        vec![IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))],
        vec![IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))],
        vec![IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))],
        vec![IpAddr::V6(Ipv6Addr::LOCALHOST)],
        vec![IpAddr::V6("fc00::1".parse().unwrap())],
        vec![IpAddr::V6("fe80::1".parse().unwrap())],
        vec![
            IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        ],
    ];

    provider.set_config(Some(ResolvedOpenAiConfig {
        identity: NormalizedServiceIdentity::parse(&format!(
            "https://rebind.example.com:{}/v1",
            local_addr.port()
        ))
        .unwrap(),
        model: "gpt-4o-mini".into(),
        api_key: Some(Zeroizing::new("sk-test".into())),
        allow_plaintext_lan: false,
        revision: 1,
    }));

    for ips in blocked_sets {
        let ips_clone = ips.clone();
        provider.set_test_dns_lookup(Some(Arc::new(move |_host| Ok(ips_clone.clone()))));
        let err = provider
            .translate_batch(TranslationBatchRequest {
                job_id: "ssrf-check".into(),
                batch_index: 0,
                source_lang: Some("en".into()),
                target_lang: "zh-CN".into(),
                content_kind: ContentKind::Plain,
                items: vec![TextBlock {
                    id: 0,
                    text: "Should be blocked".into(),
                    anchors: vec![],
                }],
                deadline: None,
            })
            .await
            .unwrap_err();
        assert_eq!(
            err,
            TranslateError::DnsBlocked,
            "public HTTPS host resolving to {ips:?} must be blocked at connect time"
        );
    }
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        0,
        "no TCP connection may reach loopback when SSRF DNS guard rejects"
    );

    // 2. Local loopback Ollama (`http://localhost:<port>/v1`) keeps working cleanly!
    provider.set_test_dns_lookup(Some(Arc::new(|_host| {
        Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])
    })));
    provider.set_config(Some(ResolvedOpenAiConfig {
        identity: NormalizedServiceIdentity::parse(&format!(
            "http://localhost:{}/v1",
            local_addr.port()
        ))
        .unwrap(),
        model: "qwen2.5:7b".into(),
        api_key: None,
        allow_plaintext_lan: false,
        revision: 2,
    }));
    let ok = provider
        .translate_batch(TranslationBatchRequest {
            job_id: "local-ollama".into(),
            batch_index: 0,
            source_lang: Some("en".into()),
            target_lang: "zh-CN".into(),
            content_kind: ContentKind::Plain,
            items: vec![TextBlock {
                id: 0,
                text: "Local Ollama".into(),
                anchors: vec![],
            }],
            deadline: None,
        })
        .await
        .unwrap();
    assert_eq!(ok.items[0].text, "ZH:Local Ollama");
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    // 3. Spoofed loopback hostname resolving to non-loopback metadata IP is rejected!
    provider.set_test_dns_lookup(Some(Arc::new(|_host| {
        Ok(vec![IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))])
    })));
    let spoofed_err = provider
        .translate_batch(TranslationBatchRequest {
            job_id: "spoofed-localhost".into(),
            batch_index: 0,
            source_lang: Some("en".into()),
            target_lang: "zh-CN".into(),
            content_kind: ContentKind::Plain,
            items: vec![TextBlock {
                id: 0,
                text: "Spoofed localhost".into(),
                anchors: vec![],
            }],
            deadline: None,
        })
        .await
        .unwrap_err();
    assert_eq!(spoofed_err, TranslateError::DnsBlocked);

    // 4. Explicitly configured LAN endpoint (`ollama.local` with allow_plaintext_lan = true) works!
    provider.set_test_dns_lookup(Some(Arc::new(|_host| {
        Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])
    })));
    provider.set_config(Some(ResolvedOpenAiConfig {
        identity: NormalizedServiceIdentity::parse(&format!(
            "http://ollama.local:{}/v1",
            local_addr.port()
        ))
        .unwrap(),
        model: "qwen2.5:7b".into(),
        api_key: Some(Zeroizing::new("sk-lan".into())),
        allow_plaintext_lan: true,
        revision: 3,
    }));
    let lan_ok = provider
        .translate_batch(TranslationBatchRequest {
            job_id: "lan-ollama".into(),
            batch_index: 0,
            source_lang: Some("en".into()),
            target_lang: "zh-CN".into(),
            content_kind: ContentKind::Plain,
            items: vec![TextBlock {
                id: 0,
                text: "LAN Ollama".into(),
                anchors: vec![],
            }],
            deadline: None,
        })
        .await
        .unwrap();
    assert_eq!(lan_ok.items[0].text, "ZH:LAN Ollama");
}
