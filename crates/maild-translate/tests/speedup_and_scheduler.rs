use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use async_trait::async_trait;
use maild_proxy::{
    CustomProxyConfig, ProxyConfig, ProxyMode, ProxyProtocol, ResolveOptions, SystemProxySnapshot,
};
use maild_translate::{
    extract_html_blocks, parse_retry_after_at, plan_batches, plan_batches_for_builtin,
    render_html_translation, shared_endpoint_scheduler, AnchorSlot, BatchLimits,
    CacheWriteOutcome, ContentKind, EndpointTransport, NormalizedServiceIdentity,
    OpenAiCompatibleProvider, OpenAiHttpLimits, ProbeResult, ProbeStage, ProviderCapabilities,
    ProviderKind, ProviderMetadata, ResolvedOpenAiConfig, TextBlock, TranslateDocumentRequest,
    TranslateError, TranslatedBlock, TranslationBatchRequest, TranslationBatchResponse,
    TranslationCache, TranslationEngine, TranslationProvider, TranslationRegistry,
    BUILTIN_OPENAI_BATCH_LIMITS, BUILTIN_OPENAI_PROVIDER_ID, HOST_DEFAULT_BATCH_LIMITS,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use zeroize::Zeroizing;

fn make_blocks(count: usize, chars_each: usize) -> Vec<TextBlock> {
    (0..count)
        .map(|i| TextBlock {
            id: i as u32,
            text: "a".repeat(chars_each),
            anchors: Vec::new(),
        })
        .collect()
}

// ============================================================================
// 1. Two-Tier Soft Batching (Built-in Policy Only) & External Preservation
// ============================================================================

#[test]
fn two_tier_builtin_batching_and_hard_limit_invariants() {
    let hard = BUILTIN_OPENAI_BATCH_LIMITS; // 24 items / 12,000 chars / 3 concurrency

    // 1. Short email (<= 600 chars) -> 1 batch (zero extra overhead).
    let short_blocks = make_blocks(6, 80); // 480 chars
    let short_plan = plan_batches_for_builtin(&short_blocks, hard, 2).unwrap();
    assert_eq!(short_plan.batches.len(), 1);

    // Exact boundary 600 chars -> still 1 batch.
    let boundary_short = make_blocks(6, 100); // 600 chars
    let boundary_plan = plan_batches_for_builtin(&boundary_short, hard, 2).unwrap();
    assert_eq!(boundary_plan.batches.len(), 1);

    // 2. Normal email (<= 10,000 chars and <= 100 blocks): adaptive 2-3 batches capped at 1,200 / 10.
    let normal_2k = make_blocks(12, 160); // 1,920 chars
    let plan_c2 = plan_batches_for_builtin(&normal_2k, hard, 2).unwrap();
    assert_eq!(plan_c2.batches.len(), 2, "1920 chars @ c=2 should split into 2 batches");

    let normal_3k = make_blocks(18, 160); // 2,880 chars
    let plan_c3 = plan_batches_for_builtin(&normal_3k, hard, 3).unwrap();
    assert_eq!(plan_c3.batches.len(), 3, "2880 chars @ c=3 should split into 3 batches");

    // 3. Long email (> 10,000 chars or > 100 blocks): 2,400 chars / 20 items tier!
    // Codex table: 25,000 chars / 400 blocks (avg 62-63 chars) -> 20 batches (NOT 40!).
    let long_25k_400: Vec<TextBlock> = (0..400)
        .map(|i| TextBlock {
            id: i,
            text: "x".repeat(if i < 200 { 63 } else { 62 }),
            anchors: Vec::new(),
        })
        .collect();
    let long_plan = plan_batches_for_builtin(&long_25k_400, hard, 2).unwrap();
    assert_eq!(
        long_plan.batches.len(),
        20,
        "25k/400 blocks must produce 20 batches under 2,400/20 tier, not 40"
    );

    // Codex table: 25,000 chars / 50 blocks (500 chars each) -> 13 batches!
    let long_25k_50 = make_blocks(50, 500);
    let plan_25k_50 = plan_batches_for_builtin(&long_25k_50, hard, 2).unwrap();
    assert_eq!(plan_25k_50.batches.len(), 13);

    // Codex table: 120,000 chars / 400 blocks (300 chars each) -> 50 batches!
    let long_120k_400 = make_blocks(400, 300);
    let plan_120k_400 = plan_batches_for_builtin(&long_120k_400, hard, 3).unwrap();
    assert_eq!(plan_120k_400.batches.len(), 50);

    // 4. Single oversized block is ONLY split when exceeding negotiated HARD max_batch_chars,
    //    and is NEVER exempted just because block count is small!
    let mixed_large_para = vec![
        TextBlock {
            id: 0,
            text: "b".repeat(1_800), // > soft 1,200, <= hard 12,000 -> MUST NOT be split!
            anchors: Vec::new(),
        },
        TextBlock {
            id: 1,
            text: "c".repeat(500),
            anchors: Vec::new(),
        },
    ];
    let mixed_plan = plan_batches_for_builtin(&mixed_large_para, hard, 2).unwrap();
    assert_eq!(mixed_plan.batches.len(), 2);
    assert_eq!(mixed_plan.reassembly[0].1.len(), 1, "1,800-char block <= hard 12,000 must not be split");

    // Small block count (1 block) exceeding small provider hard limit (200 chars) MUST be split!
    let small_hard = BatchLimits {
        max_batch_items: 10,
        max_batch_chars: 200,
        max_concurrency: 2,
    };
    let single_500 = make_blocks(1, 500);
    let split_plan = plan_batches_for_builtin(&single_500, small_hard, 2).unwrap();
    assert!(split_plan.batches.len() >= 3);
    for b in &split_plan.batches {
        for item in &b.items {
            assert!(item.text.chars().count() <= 200);
        }
    }

    // 5. External plugins use `plan_batches` with `HOST_DEFAULT_BATCH_LIMITS` (unchanged: 24 / 12,000).
    let ext_plan = plan_batches(&normal_2k, HOST_DEFAULT_BATCH_LIMITS).unwrap();
    assert_eq!(
        ext_plan.batches.len(),
        1,
        "external plugins must NOT inherit built-in soft batching"
    );
}

// ============================================================================
// 2. Placeholder Split Boundary Regression Tests
// ============================================================================

#[test]
fn placeholder_split_regression_cases_and_controlled_degradation() {
    // Regression 1: `abc[[1]]link[[/1]]tail` with 16-char window MUST NOT tear `[[1]]` from `[[/1]]`.
    let block1 = vec![TextBlock {
        id: 0,
        text: "abc[[1]]link[[/1]]tail".into(),
        anchors: vec![AnchorSlot {
            slot_id: 1,
            link_index: 0,
        }],
    }];
    let limits16 = BatchLimits {
        max_batch_items: 1,
        max_batch_chars: 16,
        max_concurrency: 1,
    };
    let plan1 = plan_batches(&block1, limits16).unwrap();
    assert!(plan1.batches.len() >= 2);
    let mut outputs1 = HashMap::new();
    for b in &plan1.batches {
        for item in &b.items {
            assert!(
                item.text.chars().count() <= 16,
                "chunk exceeded 16 chars: {:?}",
                item.text
            );
            assert_eq!(
                item.text.contains("[[1]]"),
                item.text.contains("[[/1]]"),
                "torn placeholder pair in chunk: {:?}",
                item.text
            );
            outputs1.insert(item.id, item.text.clone());
        }
    }
    let reassembled1 = plan1.reassemble(&outputs1).unwrap();
    assert_eq!(reassembled1[0].text, "abc[[1]]link[[/1]]tail");

    // Regression 2: `abcdefg[[1]]x[[/1]]` with 8-char window MUST NOT emit stray `[` or loop.
    let block2 = vec![TextBlock {
        id: 0,
        text: "abcdefg[[1]]x[[/1]]".into(),
        anchors: vec![AnchorSlot {
            slot_id: 1,
            link_index: 0,
        }],
    }];
    let limits8 = BatchLimits {
        max_batch_items: 1,
        max_batch_chars: 8,
        max_concurrency: 1,
    };
    let plan2 = plan_batches(&block2, limits8).unwrap();
    let mut outputs2 = HashMap::new();
    for b in &plan2.batches {
        for item in &b.items {
            assert!(
                item.text.chars().count() <= 8,
                "chunk exceeded 8 chars: {:?}",
                item.text
            );
            assert!(
                !item.text.ends_with('[') && !item.text.contains("[[1]]") && !item.text.contains("[[/1]]"),
                "chunk must not contain torn tag or stray bracket: {:?}",
                item.text
            );
            outputs2.insert(item.id, item.text.clone());
        }
    }
    let reassembled2 = plan2.reassemble(&outputs2).unwrap();
    assert_eq!(reassembled2[0].text, "abcdefg[[1]]x[[/1]]");

    // Regression 3: Candidate sentence boundary inside anchor span MUST NOT cut inside `[[1]]...[[/1]]`.
    let block3 = vec![TextBlock {
        id: 0,
        text: "Intro text. [[1]]Visit Dr. Smith's website.[[/1]] Trailing words that exceed window."
            .into(),
        anchors: vec![AnchorSlot {
            slot_id: 1,
            link_index: 0,
        }],
    }];
    let limits55 = BatchLimits {
        max_batch_items: 1,
        max_batch_chars: 55,
        max_concurrency: 1,
    };
    let plan3 = plan_batches(&block3, limits55).unwrap();
    for b in &plan3.batches {
        for item in &b.items {
            assert!(item.text.chars().count() <= 55);
            assert_eq!(
                item.text.contains("[[1]]"),
                item.text.contains("[[/1]]"),
                "sentence punctuation inside anchor caused torn split: {:?}",
                item.text
            );
        }
    }

    // Regression 4: Mixed HTML anchors + CJK (3 bytes per char vs char count) + oversized single
    // anchor controlled degradation -> end-to-end HTML link reconstruction preserves `<a href>`.
    let raw_html = r#"<p>前言段落包含中文内容。<a href="fp://localhost/link/tok/0">这是一个非常长的中文超链接文本需要跨多个批次安全拆分并重组。</a>后文继续补充说明。</p>"#;
    let extracted = extract_html_blocks(raw_html, None, "fp://localhost/link/tok/").unwrap();
    assert_eq!(extracted.blocks.len(), 1);
    let cjk_limits = BatchLimits {
        max_batch_items: 1,
        max_batch_chars: 14, // Shorter than the anchor span, testing UTF-8 char/byte safety + degradation!
        max_concurrency: 1,
    };
    let plan4 = plan_batches(&extracted.blocks, cjk_limits).unwrap();
    let mut outputs4 = HashMap::new();
    for b in &plan4.batches {
        for item in &b.items {
            assert!(
                item.text.chars().count() <= 14,
                "CJK chunk exceeded char limit: {:?}",
                item.text
            );
            outputs4.insert(item.id, item.text.clone());
        }
    }
    let reassembled4 = plan4.reassemble(&outputs4).unwrap();
    let rendered = render_html_translation(raw_html, &extracted, &reassembled4).unwrap();
    assert!(
        rendered
            .translated_html
            .contains("href=\"fp://localhost/link/tok/0\""),
        "reassembled oversized anchor must preserve real clickable link: {}",
        rendered.translated_html
    );

    // Regression 5: Pathological tiny hard cap (`max_batch_chars = 1`) and empty anchor `[[1]][[/1]]`
    // MUST terminate without looping and never exceed 1 char per chunk.
    let tiny = vec![TextBlock {
        id: 0,
        text: "a[[1]][[/1]]b[[2]]cd[[/2]]".into(),
        anchors: vec![
            AnchorSlot {
                slot_id: 1,
                link_index: 0,
            },
            AnchorSlot {
                slot_id: 2,
                link_index: 1,
            },
        ],
    }];
    let limits1 = BatchLimits {
        max_batch_items: 1,
        max_batch_chars: 1,
        max_concurrency: 1,
    };
    let plan5 = plan_batches(&tiny, limits1).unwrap();
    let mut outputs5 = HashMap::new();
    for b in &plan5.batches {
        for item in &b.items {
            assert!(item.text.chars().count() <= 1);
            outputs5.insert(item.id, item.text.clone());
        }
    }
    let reassembled5 = plan5.reassemble(&outputs5).unwrap();
    assert_eq!(reassembled5[0].text, "a[[1]][[/1]]b[[2]]cd[[/2]]");
}

// ============================================================================
// 3. Retry-After Parsing (Delta-Seconds & HTTP-Date)
// ============================================================================

#[test]
fn retry_after_parses_delta_seconds_and_http_dates() {
    // 2026-11-29 12:00:00 UTC
    let base = UNIX_EPOCH + Duration::from_secs(1_795_953_600);

    assert_eq!(parse_retry_after_at("60", base), Some(Duration::from_secs(60)));
    assert_eq!(parse_retry_after_at(" 120 ", base), Some(Duration::from_secs(120)));
    assert_eq!(parse_retry_after_at("0", base), Some(Duration::ZERO));

    // IMF-fixdate 60 seconds in the future (2026-11-29 12:01:00 GMT)
    assert_eq!(
        parse_retry_after_at("Sun, 29 Nov 2026 12:01:00 GMT", base),
        Some(Duration::from_secs(60))
    );
    // Past IMF-fixdate -> 0s
    assert_eq!(
        parse_retry_after_at("Sun, 06 Nov 1994 08:49:37 GMT", base),
        Some(Duration::ZERO)
    );
    // RFC 850 format
    assert_eq!(
        parse_retry_after_at("Sunday, 29-Nov-26 12:02:00 GMT", base),
        Some(Duration::from_secs(120))
    );
    // ANSI C asctime() format
    assert_eq!(
        parse_retry_after_at("Sun Nov 29 12:01:30 2026", base),
        Some(Duration::from_secs(90))
    );
    // Invalid values return None
    assert_eq!(parse_retry_after_at("", base), None);
    assert_eq!(parse_retry_after_at("not-a-date", base), None);
    assert_eq!(parse_retry_after_at("-5", base), None);
    // Overflowing delta-seconds are safely capped (never panic)
    assert!(parse_retry_after_at("999999999999", base).is_some());
}

// ============================================================================
// 4. Controllable Mock Provider Tests for Engine Concurrency, Out-of-Order,
//    Hot-Swap, Force Refresh, Clear Epoch, Budgets & Existing Cache Hit
// ============================================================================

struct DelayMockProvider {
    meta: ProviderMetadata,
    delay_by_batch: Arc<dyn Fn(u32) -> Duration + Send + Sync>,
    fail_on_batch: Option<u32>,
    fail_all: Arc<AtomicBool>,
    in_flight: Arc<AtomicUsize>,
    peak_in_flight: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
    cancelled_jobs: Arc<Mutex<Vec<String>>>,
    on_batch_start: Option<Arc<dyn Fn(u32) + Send + Sync>>,
    prefix: String,
}

impl DelayMockProvider {
    fn new(id: &str, generation: u64, variant: &str, limits: BatchLimits) -> Self {
        Self {
            meta: ProviderMetadata {
                id: id.to_string(),
                kind: if id.starts_with("builtin.") {
                    ProviderKind::Builtin
                } else {
                    ProviderKind::External
                },
                display_name: "Delay Mock".into(),
                version: "1.0.0".into(),
                variant_revision: variant.to_string(),
                generation,
                capabilities: ProviderCapabilities {
                    supported_languages: vec!["en".into(), "zh-CN".into()],
                    limits,
                    supports_cancel: true,
                },
            },
            delay_by_batch: Arc::new(|_| Duration::ZERO),
            fail_on_batch: None,
            fail_all: Arc::new(AtomicBool::new(false)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            peak_in_flight: Arc::new(AtomicUsize::new(0)),
            calls: Arc::new(AtomicUsize::new(0)),
            cancelled_jobs: Arc::new(Mutex::new(Vec::new())),
            on_batch_start: None,
            prefix: "TR:".into(),
        }
    }
}

#[async_trait]
impl TranslationProvider for DelayMockProvider {
    fn metadata(&self) -> ProviderMetadata {
        self.meta.clone()
    }

    async fn translate_batch(
        &self,
        request: TranslationBatchRequest,
    ) -> Result<TranslationBatchResponse, TranslateError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak_in_flight.fetch_max(cur, Ordering::SeqCst);

        struct DropGuard(Arc<AtomicUsize>);
        impl Drop for DropGuard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let _guard = DropGuard(Arc::clone(&self.in_flight));

        if let Some(ref hook) = self.on_batch_start {
            hook(request.batch_index);
        }

        let delay = (self.delay_by_batch)(request.batch_index);
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }

        if self.fail_all.load(Ordering::SeqCst)
            || self.fail_on_batch == Some(request.batch_index)
        {
            return Err(TranslateError::UpstreamStatus {
                status: 503,
                reason: "mock batch failure".into(),
            });
        }

        let items = request
            .items
            .into_iter()
            .map(|b| TranslatedBlock {
                id: b.id,
                text: format!("{}{}", self.prefix, b.text),
            })
            .collect();
        Ok(TranslationBatchResponse {
            items,
            detected_source_lang: Some("en".into()),
        })
    }

    async fn probe(&self, _target_lang: &str) -> ProbeResult {
        ProbeResult {
            ok: true,
            stage: ProbeStage::Done,
            reason: "ok".into(),
            latency_ms: 1,
            route: "mock".into(),
            plaintext_lan_transport: false,
        }
    }

    async fn cancel(&self, job_id: &str) -> Result<(), TranslateError> {
        self.cancelled_jobs.lock().unwrap().push(job_id.to_string());
        Ok(())
    }
}

#[tokio::test]
async fn normal_email_real_concurrency_and_out_of_order_monotonic_progress() {
    let dir = tempfile::tempdir().unwrap();
    let cache = Arc::new(TranslationCache::open(dir.path()).unwrap());
    let reg = Arc::new(TranslationRegistry::new());
    let engine = TranslationEngine::new(Arc::clone(&reg), Arc::clone(&cache));

    let provider = Arc::new(DelayMockProvider {
        // Reverse completion order: batch 0 is slowest, batch 2 is fastest!
        delay_by_batch: Arc::new(|idx| match idx {
            0 => Duration::from_millis(180),
            1 => Duration::from_millis(110),
            _ => Duration::from_millis(40),
        }),
        ..DelayMockProvider::new(
            "builtin.mock_concurrent",
            1,
            "v1",
            BUILTIN_OPENAI_BATCH_LIMITS, // concurrency = 3
        )
    });
    let peak = Arc::clone(&provider.peak_in_flight);
    reg.register_builtin(provider).unwrap();

    // 18 blocks * 160 chars = 2,880 chars -> splits into 3 batches under built-in soft tier!
    let blocks = make_blocks(18, 160);
    let started = Instant::now();
    let mut progress = Vec::new();
    let res = engine
        .translate_document_with_progress(
            TranslateDocumentRequest::new(
                "job-concurrent",
                "builtin.mock_concurrent",
                "en",
                "zh-CN",
                ContentKind::Plain,
                blocks.clone(),
            ),
            None,
            |done, total| progress.push((done, total)),
        )
        .await
        .unwrap();
    let elapsed = started.elapsed();

    assert_eq!(peak.load(Ordering::SeqCst), 3, "must run all 3 batches concurrently");
    assert!(
        elapsed < Duration::from_millis(290),
        "concurrent 3-batch execution should finish near max(180,110,40)ms, took {elapsed:?}"
    );
    // Out-of-order completions MUST still report strictly monotonic completed += 1!
    assert_eq!(progress, vec![(0, 3), (1, 3), (2, 3), (3, 3)]);
    // Reassembled in exact original block ID order!
    assert_eq!(res.items.len(), 18);
    for (i, item) in res.items.iter().enumerate() {
        assert_eq!(item.id, i as u32);
        assert_eq!(item.text, format!("TR:{}", blocks[i].text));
    }
}

#[tokio::test]
async fn hot_swap_during_final_wave_fails_closed_without_mixing_or_committing() {
    let dir = tempfile::tempdir().unwrap();
    let cache = Arc::new(TranslationCache::open(dir.path()).unwrap());
    let reg = Arc::new(TranslationRegistry::new());
    let engine = TranslationEngine::new(Arc::clone(&reg), Arc::clone(&cache));

    let reg_for_hook = Arc::clone(&reg);
    let swapped = Arc::new(AtomicBool::new(false));
    let swapped_c = Arc::clone(&swapped);

    let limits = BatchLimits {
        max_batch_items: 1,
        max_batch_chars: 1_000,
        max_concurrency: 2,
    };

    let v1 = Arc::new(DelayMockProvider {
        delay_by_batch: Arc::new(|idx| {
            if idx == 1 {
                Duration::from_millis(80)
            } else {
                Duration::from_millis(20)
            }
        }),
        on_batch_start: Some(Arc::new(move |idx| {
            // Hot-swap provider to generation 2 right as the final batch starts!
            if idx == 1 && !swapped_c.swap(true, Ordering::SeqCst) {
                let v2 = Arc::new(DelayMockProvider::new(
                    "com.example.hotswap",
                    2,
                    "v2",
                    limits,
                ));
                reg_for_hook.register_external(v2).unwrap();
            }
        })),
        ..DelayMockProvider::new("com.example.hotswap", 1, "v1", limits)
    });
    reg.register_external(v1).unwrap();

    let blocks = make_blocks(2, 50);
    let err = engine
        .translate_document(TranslateDocumentRequest::new(
            "job-hotswap",
            "com.example.hotswap",
            "en",
            "zh-CN",
            ContentKind::Plain,
            blocks,
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(err, TranslateError::ProviderUnavailable(_)),
        "hot-swap during final wave must fail closed, got {err:?}"
    );
    assert_eq!(
        cache.stats().unwrap().entry_count,
        0,
        "aborted hot-swap job must never commit mixed-generation cache"
    );
}

#[tokio::test]
async fn independent_per_batch_budget_and_no_progress_watchdog() {
    let dir = tempfile::tempdir().unwrap();
    let cache = Arc::new(TranslationCache::open(dir.path()).unwrap());
    let reg = Arc::new(TranslationRegistry::new());
    let engine = TranslationEngine::new(Arc::clone(&reg), Arc::clone(&cache));

    // 4 batches each taking 90ms sequentially (total 360ms > 180ms per-batch budget).
    // Because each batch gets its OWN independent budget at dispatch time, ALL 4 succeed!
    let limits = BatchLimits {
        max_batch_items: 1,
        max_batch_chars: 1_000,
        max_concurrency: 1,
    };
    let slow_but_steady = Arc::new(DelayMockProvider {
        delay_by_batch: Arc::new(|_| Duration::from_millis(90)),
        ..DelayMockProvider::new("com.example.steady", 1, "v1", limits)
    });
    reg.register_external(slow_but_steady).unwrap();

    let mut req = TranslateDocumentRequest::new(
        "job-steady",
        "com.example.steady",
        "en",
        "zh-CN",
        ContentKind::Plain,
        make_blocks(4, 20),
    );
    req.batch_active_budget = Duration::from_millis(200);
    req.no_progress_timeout = Duration::from_millis(250);
    req.total_deadline = Some(Duration::from_secs(5));

    let res = engine.translate_document(req).await.unwrap();
    assert_eq!(res.items.len(), 4);

    // Silent stall exceeding no_progress_timeout triggers Timeout and cancels job on provider!
    let stalled = Arc::new(DelayMockProvider {
        delay_by_batch: Arc::new(|_| Duration::from_secs(5)),
        ..DelayMockProvider::new("com.example.stalled", 1, "v1", limits)
    });
    let cancelled = Arc::clone(&stalled.cancelled_jobs);
    reg.register_external(stalled).unwrap();

    let mut stall_req = TranslateDocumentRequest::new(
        "job-stalled",
        "com.example.stalled",
        "en",
        "zh-CN",
        ContentKind::Plain,
        make_blocks(2, 20),
    );
    stall_req.batch_active_budget = Duration::from_secs(2);
    stall_req.no_progress_timeout = Duration::from_millis(120);
    stall_req.total_deadline = Some(Duration::from_secs(5));

    let err = engine.translate_document(stall_req).await.unwrap_err();
    assert_eq!(err, TranslateError::Timeout);
    assert!(cancelled.lock().unwrap().iter().any(|id| id == "job-stalled"));
}

#[tokio::test]
async fn existing_single_batch_sqlite_cache_hits_under_new_multi_batch_policy() {
    let dir = tempfile::tempdir().unwrap();
    let cache = Arc::new(TranslationCache::open(dir.path()).unwrap());
    let reg = Arc::new(TranslationRegistry::new());
    let engine = TranslationEngine::new(Arc::clone(&reg), Arc::clone(&cache));

    let blocks = make_blocks(12, 160); // 1,920 chars

    // 1. Seed SQLite cache via a single-batch run (simulating pre-PR single-batch cache entry).
    let legacy_single = Arc::new(DelayMockProvider {
        prefix: "LEGACY:".into(),
        ..DelayMockProvider::new(
            BUILTIN_OPENAI_PROVIDER_ID,
            1,
            "https://api.example.test:443/v1|gpt-4o-mini",
            BatchLimits {
                max_batch_items: 24,
                max_batch_chars: 12_000,
                max_concurrency: 1,
            },
        )
    });
    reg.register_builtin(legacy_single).unwrap();

    let mut seed_req = TranslateDocumentRequest::new(
        "job-seed",
        BUILTIN_OPENAI_PROVIDER_ID,
        "en",
        "zh-CN",
        ContentKind::Plain,
        blocks.clone(),
    );
    // Force legacy single-batch via custom host_limits.
    seed_req.host_limits = BatchLimits {
        max_batch_items: 24,
        max_batch_chars: 12_000,
        max_concurrency: 1,
    };
    let seeded = engine.translate_document(seed_req).await.unwrap();
    assert!(!seeded.from_cache);
    assert_eq!(seeded.cache_write, Some(CacheWriteOutcome::Committed));

    // 2. Replace with new multi-batch built-in provider having identical variant_revision.
    let new_multi = Arc::new(DelayMockProvider {
        prefix: "NEW:".into(),
        ..DelayMockProvider::new(
            BUILTIN_OPENAI_PROVIDER_ID,
            1,
            "https://api.example.test:443/v1|gpt-4o-mini",
            BUILTIN_OPENAI_BATCH_LIMITS,
        )
    });
    let new_calls = Arc::clone(&new_multi.calls);
    reg.register_builtin(new_multi).unwrap();

    let hit = engine
        .translate_document(TranslateDocumentRequest::new(
            "job-hit",
            BUILTIN_OPENAI_PROVIDER_ID,
            "en",
            "zh-CN",
            ContentKind::Plain,
            blocks,
        ))
        .await
        .unwrap();
    assert!(hit.from_cache, "existing SQLite cache entry MUST hit under new batching");
    assert_eq!(new_calls.load(Ordering::SeqCst), 0);
    assert_eq!(hit.items[0].text, seeded.items[0].text);
}

// ============================================================================
// 5. Mock HTTP Server + Shared Endpoint Scheduler, 429 Cooldown, Single Probe,
//    Immediate Cancel During Cooldown, Quota Exhausted, Loopback=1, Public 2->3
// ============================================================================

type MockHttpHandler = Arc<dyn Fn(usize, String) -> (String, Duration) + Send + Sync>;

async fn spawn_http_mock(
    handler: MockHttpHandler,
) -> (SocketAddr, Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let inflight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));

    let hits_c = Arc::clone(&hits);
    let inflight_c = Arc::clone(&inflight);
    let peak_c = Arc::clone(&peak);

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let handler = Arc::clone(&handler);
            let hits = Arc::clone(&hits_c);
            let inflight = Arc::clone(&inflight_c);
            let peak = Arc::clone(&peak_c);
            tokio::spawn(async move {
                let cur = inflight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(cur, Ordering::SeqCst);
                struct Guard(Arc<AtomicUsize>);
                impl Drop for Guard {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::SeqCst);
                    }
                }
                let _g = Guard(inflight);

                let mut raw = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let Ok(n) = stream.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let headers_str = String::from_utf8_lossy(&raw[..pos]);
                            for line in headers_str.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if raw.len() >= end + content_len {
                            break;
                        }
                    }
                }

                let end = header_end.unwrap_or(raw.len());
                let body = String::from_utf8_lossy(&raw[end..raw.len().min(end + content_len)])
                    .to_string();
                let hit_no = hits.fetch_add(1, Ordering::SeqCst);
                let (resp, delay) = handler(hit_no, body);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    (addr, hits, inflight, peak)
}

fn echo_openai_ok(req_body: &str) -> String {
    let parsed: serde_json::Value = serde_json::from_str(req_body).unwrap_or_default();
    let user_content = parsed["messages"][1]["content"].as_str().unwrap_or("{}");
    let payload: serde_json::Value = serde_json::from_str(user_content).unwrap_or_default();
    let out_items: Vec<serde_json::Value> = payload["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|it| {
            let id = it["id"].as_u64().unwrap_or(0);
            let text = it["text"].as_str().unwrap_or("");
            serde_json::json!({ "id": id, "text": format!("ZH:{text}") })
        })
        .collect();
    let content = serde_json::json!({ "items": out_items }).to_string();
    let body = serde_json::json!({
        "choices": [{ "message": { "content": content } }]
    })
    .to_string();
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn http_429_response(retry_after: Option<&str>, body: &str) -> String {
    let ra_header = match retry_after {
        Some(v) => format!("Retry-After: {v}\r\n"),
        None => String::new(),
    };
    format!(
        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\n{ra_header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn make_provider_for_loopback(addr: SocketAddr, revision: u64) -> Arc<OpenAiCompatibleProvider> {
    let p = Arc::new(OpenAiCompatibleProvider::new(OpenAiHttpLimits::default()));
    p.apply_proxy_snapshot(ProxyConfig::default(), SystemProxySnapshot::default(), 1)
        .unwrap();
    p.set_config(Some(ResolvedOpenAiConfig {
        identity: NormalizedServiceIdentity::parse(&format!("http://127.0.0.1:{}/v1", addr.port()))
            .unwrap(),
        model: "qwen2.5:7b".into(),
        api_key: None,
        allow_plaintext_lan: false,
        revision,
    }));
    p
}

#[tokio::test]
async fn loopback_stays_at_concurrency_1_while_public_https_ramps_2_to_3() {
    // 1. Loopback endpoint MUST start at 1 and stay at 1 even across many batches!
    let (addr, hits, _, peak) =
        spawn_http_mock(Arc::new(|_, body| (echo_openai_ok(&body), Duration::from_millis(35))))
            .await;
    let dir = tempfile::tempdir().unwrap();
    let cache = Arc::new(TranslationCache::open(dir.path()).unwrap());
    let reg = Arc::new(TranslationRegistry::new());
    let provider = make_provider_for_loopback(addr, 1);
    reg.register_builtin(provider).unwrap();

    let engine = TranslationEngine::new(Arc::clone(&reg), Arc::clone(&cache));
    // 3,000 chars / 20 blocks -> multiple batches under built-in soft batching.
    let res = engine
        .translate_document(TranslateDocumentRequest::new(
            "job-loopback",
            BUILTIN_OPENAI_PROVIDER_ID,
            "en",
            "zh-CN",
            ContentKind::Plain,
            make_blocks(20, 150),
        ))
        .await
        .unwrap();
    assert_eq!(res.items.len(), 20);
    assert!(hits.load(Ordering::SeqCst) >= 3);
    assert_eq!(
        peak.load(Ordering::SeqCst),
        1,
        "loopback endpoint must stay at concurrency 1"
    );

    // Verify LAN transport scheduler also starts and stays at 1.
    let lan_id = NormalizedServiceIdentity::parse("https://192.168.1.99:8443/v1").unwrap();
    assert_eq!(lan_id.transport, EndpointTransport::LanHttps);
    let lan_sched = shared_endpoint_scheduler(&lan_id);
    assert_eq!(lan_sched.snapshot().window, 1);
    assert_eq!(lan_sched.snapshot().max_window, 1);

    // 2. PublicHttps endpoint via loopback HTTP CONNECT proxy + self-signed TLS:
    //    cold-starts at 2 and ramps to 3 after 2 consecutive congestion-free full windows!
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let pub_inflight = Arc::new(AtomicUsize::new(0));
    let pub_peak = Arc::new(AtomicUsize::new(0));
    let pub_inflight_c = Arc::clone(&pub_inflight);
    let pub_peak_c = Arc::clone(&pub_peak);

    let cert = rcgen::generate_simple_self_signed(vec!["ramp.openai.test".to_string()]).unwrap();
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
            let acceptor = tls_acceptor.clone();
            let inflight = Arc::clone(&pub_inflight_c);
            let peak = Arc::clone(&pub_peak_c);
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if !String::from_utf8_lossy(&buf[..n]).starts_with("CONNECT ") {
                    return;
                }
                let _ = stream
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await;
                let Ok(mut tls_stream) = acceptor.accept(stream).await else {
                    return;
                };

                let cur = inflight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(cur, Ordering::SeqCst);
                struct G(Arc<AtomicUsize>);
                impl Drop for G {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::SeqCst);
                    }
                }
                let _g = G(inflight);

                let mut raw = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let Ok(rn) = tls_stream.read(&mut tmp).await else {
                        return;
                    };
                    if rn == 0 {
                        break;
                    }
                    raw.extend_from_slice(&tmp[..rn]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let h = String::from_utf8_lossy(&raw[..pos]);
                            for line in h.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if raw.len() >= end + content_len {
                            break;
                        }
                    }
                }
                let end = header_end.unwrap_or(raw.len());
                let req_body =
                    String::from_utf8_lossy(&raw[end..raw.len().min(end + content_len)]).to_string();
                tokio::time::sleep(Duration::from_millis(60)).await;
                let resp = echo_openai_ok(&req_body);
                let _ = tls_stream.write_all(resp.as_bytes()).await;
                let _ = tls_stream.shutdown().await;
            });
        }
    });

    let pub_id = NormalizedServiceIdentity::parse("https://ramp.openai.test/v1").unwrap();
    assert_eq!(pub_id.transport, EndpointTransport::PublicHttps);
    let sched = shared_endpoint_scheduler(&pub_id);
    assert_eq!(sched.snapshot().window, 2, "PublicHttps must cold-start at 2");
    assert_eq!(sched.snapshot().max_window, 3, "PublicHttps V1 cap must be 3");

    let pub_provider = Arc::new(OpenAiCompatibleProvider::default());
    pub_provider.set_test_options(ResolveOptions::default(), true);
    pub_provider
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
    pub_provider.set_config(Some(ResolvedOpenAiConfig {
        identity: pub_id.clone(),
        model: "gpt-4o-mini".into(),
        api_key: Some(Zeroizing::new("sk-ramp-test".into())),
        allow_plaintext_lan: false,
        revision: 1,
    }));

    let reg2 = Arc::new(TranslationRegistry::new());
    reg2.register_builtin(pub_provider).unwrap();
    let engine2 = TranslationEngine::new(reg2, cache);

    // 9,600 chars across 80 blocks -> 8 batches of 10 items (1,200 chars each):
    // Wave 1 (batches 0,1 @ 2) + Wave 2 (batches 2,3 @ 2) -> ramps to 3!
    // Remaining batches 4,5,6,7 execute with peak concurrency 3!
    let res2 = engine2
        .translate_document(TranslateDocumentRequest::new(
            "job-public-ramp",
            BUILTIN_OPENAI_PROVIDER_ID,
            "en",
            "zh-CN",
            ContentKind::Plain,
            make_blocks(80, 120),
        ))
        .await
        .unwrap();
    assert_eq!(res2.items.len(), 80);
    assert_eq!(
        sched.snapshot().window,
        3,
        "PublicHttps must ramp from 2 -> 3 after 2 congestion-free full windows"
    );
    assert_eq!(
        pub_peak.load(Ordering::SeqCst),
        3,
        "PublicHttps must reach peak concurrency 3 (and never exceed V1 cap 3)"
    );
}

#[tokio::test]
async fn two_concurrent_windows_429_retry_after_60_merges_cooldown_and_cancels_immediately() {
    // Public HTTPS via proxy so both windows can hit 429 concurrently (cold-start window = 2).
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);

    let cert = rcgen::generate_simple_self_signed(vec!["cooldown60.openai.test".to_string()]).unwrap();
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
            let acceptor = tls_acceptor.clone();
            let hits = Arc::clone(&hits_c);
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if !String::from_utf8_lossy(&buf[..n]).starts_with("CONNECT ") {
                    return;
                }
                let _ = stream
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await;
                let Ok(mut tls_stream) = acceptor.accept(stream).await else {
                    return;
                };
                let mut tmp = [0u8; 4096];
                let _ = tls_stream.read(&mut tmp).await;
                hits.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(30)).await;
                let resp = http_429_response(Some("60"), r#"{"error":{"message":"rate limit"}}"#);
                let _ = tls_stream.write_all(resp.as_bytes()).await;
                let _ = tls_stream.shutdown().await;
            });
        }
    });

    let pub_id = NormalizedServiceIdentity::parse("https://cooldown60.openai.test/v1").unwrap();
    let sched = shared_endpoint_scheduler(&pub_id);

    let make_window_engine = || {
        let dir = tempfile::tempdir().unwrap();
        let cache = Arc::new(TranslationCache::open(dir.path()).unwrap());
        let reg = Arc::new(TranslationRegistry::new());
        let p = Arc::new(OpenAiCompatibleProvider::default());
        p.set_test_options(ResolveOptions::default(), true);
        p.apply_proxy_snapshot(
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
        p.set_config(Some(ResolvedOpenAiConfig {
            identity: pub_id.clone(),
            model: "gpt-4o-mini".into(),
            api_key: Some(Zeroizing::new("sk-test".into())),
            allow_plaintext_lan: false,
            revision: 1,
        }));
        reg.register_builtin(p).unwrap();
        (dir, Arc::new(TranslationEngine::new(reg, cache)))
    };

    // Two independent windows / engines targeting the SAME normalized endpoint!
    let (_dir_a, engine_a) = make_window_engine();
    let (_dir_b, engine_b) = make_window_engine();

    let cancel_flag_a = Arc::new(AtomicBool::new(false));
    let cancel_notify_a = Arc::new(Notify::new());
    let cancel_flag_b = Arc::new(AtomicBool::new(false));
    let cancel_notify_b = Arc::new(Notify::new());

    let mut req_a = TranslateDocumentRequest::new(
        "win-a",
        BUILTIN_OPENAI_PROVIDER_ID,
        "en",
        "zh-CN",
        ContentKind::Plain,
        make_blocks(2, 40),
    );
    req_a.cancel_flag = Some(Arc::clone(&cancel_flag_a));
    let mut req_b = TranslateDocumentRequest::new(
        "win-b",
        BUILTIN_OPENAI_PROVIDER_ID,
        "en",
        "zh-CN",
        ContentKind::Plain,
        make_blocks(2, 40),
    );
    req_b.cancel_flag = Some(Arc::clone(&cancel_flag_b));

    let notify_a_c = Arc::clone(&cancel_notify_a);
    let task_a = tokio::spawn(async move {
        engine_a
            .translate_document_with_progress(req_a, Some(notify_a_c), |_, _| {})
            .await
    });
    let notify_b_c = Arc::clone(&cancel_notify_b);
    let task_b = tokio::spawn(async move {
        engine_b
            .translate_document_with_progress(req_b, Some(notify_b_c), |_, _| {})
            .await
    });

    // Wait until cooldown is established.
    let deadline = Instant::now() + Duration::from_secs(3);
    while sched.cooldown_until().is_none() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // Verify 60s Retry-After was NOT clamped down to 5s!
    let cooldown = sched.cooldown_until().expect("shared 60s cooldown must be active");
    let remaining_cooldown = cooldown.saturating_duration_since(Instant::now());
    assert!(
        remaining_cooldown >= Duration::from_secs(50),
        "Retry-After: 60 must NOT be clamped down to 5s, got {remaining_cooldown:?}"
    );

    // Wait briefly and verify ZERO retry storm & released in-flight slots during cooldown!
    tokio::time::sleep(Duration::from_millis(150)).await;
    let snap = sched.snapshot();
    assert_eq!(snap.window, 1, "429 must halve window from 2 -> 1");
    assert_eq!(snap.in_flight, 0, "in-flight slots must be released while parked in cooldown");
    assert!(snap.probe_required, "single probe must be armed after cooldown");
    assert!(
        hits.load(Ordering::SeqCst) <= 2,
        "must not retry storm during 60s cooldown, hits={}",
        hits.load(Ordering::SeqCst)
    );

    // Cancelling Window A during 60s cooldown must return Cancelled IMMEDIATELY!
    let cancel_started = Instant::now();
    cancel_flag_a.store(true, Ordering::SeqCst);
    cancel_notify_a.notify_waiters();
    let res_a = task_a.await.unwrap();
    assert_eq!(res_a.unwrap_err(), TranslateError::Cancelled);
    assert!(
        cancel_started.elapsed() < Duration::from_millis(300),
        "cancellation during cooldown must be immediate, took {:?}",
        cancel_started.elapsed()
    );

    // Cleanly cancel Window B too so test finishes promptly.
    cancel_flag_b.store(true, Ordering::SeqCst);
    cancel_notify_b.notify_waiters();
    assert_eq!(task_b.await.unwrap().unwrap_err(), TranslateError::Cancelled);
}

#[tokio::test]
async fn single_probe_recovery_after_short_cooldown_and_quota_exhausted_fail_fast() {
    // 1. Short Retry-After: 1s -> after cooldown expires, EXACTLY 1 probe runs before others resume!
    let probe_phase_peak = Arc::new(AtomicUsize::new(0));
    let probe_phase_peak_c = Arc::clone(&probe_phase_peak);
    let active_in_probe = Arc::new(AtomicUsize::new(0));
    let active_in_probe_c = Arc::clone(&active_in_probe);

    let (addr, hits, _, _) = spawn_http_mock(Arc::new(move |hit_no, body| {
        if hit_no == 0 {
            (
                http_429_response(Some("1"), r#"{"error":{"message":"slow down"}}"#),
                Duration::ZERO,
            )
        } else if hit_no == 1 {
            // During the probe request, record active count and delay 100ms so any rogue
            // concurrent request arriving during the probe would bump peak > 1!
            let cur = active_in_probe_c.fetch_add(1, Ordering::SeqCst) + 1;
            probe_phase_peak_c.fetch_max(cur, Ordering::SeqCst);
            let active_release = Arc::clone(&active_in_probe_c);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(95)).await;
                active_release.fetch_sub(1, Ordering::SeqCst);
            });
            (echo_openai_ok(&body), Duration::from_millis(100))
        } else {
            let cur = active_in_probe_c.fetch_add(1, Ordering::SeqCst) + 1;
            probe_phase_peak_c.fetch_max(cur, Ordering::SeqCst);
            active_in_probe_c.fetch_sub(1, Ordering::SeqCst);
            (echo_openai_ok(&body), Duration::ZERO)
        }
    }))
    .await;

    let dir = tempfile::tempdir().unwrap();
    let cache = Arc::new(TranslationCache::open(dir.path()).unwrap());
    let reg = Arc::new(TranslationRegistry::new());
    let provider = make_provider_for_loopback(addr, 1);
    reg.register_builtin(provider).unwrap();
    let engine = Arc::new(TranslationEngine::new(Arc::clone(&reg), Arc::clone(&cache)));

    // Launch two concurrent jobs targeting the same endpoint; job 1 hits 429 Retry-After: 1,
    // both wait, then ONLY 1 probe executes before the second resumes!
    let e1 = Arc::clone(&engine);
    let e2 = Arc::clone(&engine);
    let j1 = tokio::spawn(async move {
        e1.translate_document(TranslateDocumentRequest::new(
            "probe-1",
            BUILTIN_OPENAI_PROVIDER_ID,
            "en",
            "zh-CN",
            ContentKind::Plain,
            vec![TextBlock {
                id: 0,
                text: "First email".into(),
                anchors: vec![],
            }],
        ))
        .await
    });
    let j2 = tokio::spawn(async move {
        e2.translate_document(TranslateDocumentRequest::new(
            "probe-2",
            BUILTIN_OPENAI_PROVIDER_ID,
            "en",
            "zh-CN",
            ContentKind::Plain,
            vec![TextBlock {
                id: 0,
                text: "Second email".into(),
                anchors: vec![],
            }],
        ))
        .await
    });

    let r1 = j1.await.unwrap().unwrap();
    let r2 = j2.await.unwrap().unwrap();
    assert_eq!(r1.items[0].text, "ZH:First email");
    assert_eq!(r2.items[0].text, "ZH:Second email");
    assert_eq!(
        probe_phase_peak.load(Ordering::SeqCst),
        1,
        "after cooldown expires, EXACTLY 1 probe request must run"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 3, "1 initial 429 + 1 probe + 1 second job");

    // 2. Explicit quota-exhausted 429 MUST fail immediately with 0 retries!
    let (q_addr, q_hits, _, _) = spawn_http_mock(Arc::new(|_, _| {
        (
            http_429_response(
                Some("60"),
                r#"{"error":{"code":"insufficient_quota","message":"You exceeded your current quota"}}"#,
            ),
            Duration::ZERO,
        )
    }))
    .await;
    let q_provider = make_provider_for_loopback(q_addr, 2);
    reg.register_builtin(q_provider).unwrap();
    let started = Instant::now();
    let err = engine
        .translate_document(TranslateDocumentRequest::new(
            "job-quota",
            BUILTIN_OPENAI_PROVIDER_ID,
            "en",
            "zh-CN",
            ContentKind::Plain,
            vec![TextBlock {
                id: 0,
                text: "Quota test".into(),
                anchors: vec![],
            }],
        ))
        .await
        .unwrap_err();
    assert_eq!(err, TranslateError::RateLimited);
    assert_eq!(q_hits.load(Ordering::SeqCst), 1, "quota-exhausted must NOT retry");
    assert!(started.elapsed() < Duration::from_secs(1));

    // 3. Retry-After exceeding remaining overall_deadline MUST fail immediately with RateLimited!
    let (ra_addr, ra_hits, _, _) = spawn_http_mock(Arc::new(|_, _| {
        (
            http_429_response(Some("120"), r#"{"error":{"message":"rate limit"}}"#),
            Duration::ZERO,
        )
    }))
    .await;
    let ra_provider = make_provider_for_loopback(ra_addr, 3);
    reg.register_builtin(ra_provider).unwrap();
    let mut tight_req = TranslateDocumentRequest::new(
        "job-ra-exceeds",
        BUILTIN_OPENAI_PROVIDER_ID,
        "en",
        "zh-CN",
        ContentKind::Plain,
        vec![TextBlock {
            id: 0,
            text: "Budget check".into(),
            anchors: vec![],
        }],
    );
    tight_req.total_deadline = Some(Duration::from_secs(5));
    let started2 = Instant::now();
    let err2 = engine.translate_document(tight_req).await.unwrap_err();
    assert_eq!(err2, TranslateError::RateLimited);
    assert_eq!(ra_hits.load(Ordering::SeqCst), 1);
    assert!(started2.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn builtin_openai_hotswap_during_final_wave_freezes_config_and_rejects_commit() {
    let seen_models = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_models_c = Arc::clone(&seen_models);
    let swap_trigger = Arc::new(Notify::new());
    let swap_trigger_c = Arc::clone(&swap_trigger);

    let (addr, _, _, _) = spawn_http_mock(Arc::new(move |hit_no, body| {
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        let model = parsed["model"].as_str().unwrap_or("").to_string();
        seen_models_c.lock().unwrap().push(model);
        if hit_no == 0 {
            swap_trigger_c.notify_one();
            (echo_openai_ok(&body), Duration::from_millis(80))
        } else {
            (echo_openai_ok(&body), Duration::from_millis(30))
        }
    }))
    .await;

    let dir = tempfile::tempdir().unwrap();
    let cache = Arc::new(TranslationCache::open(dir.path()).unwrap());
    let reg = Arc::new(TranslationRegistry::new());
    let provider = make_provider_for_loopback(addr, 1);
    reg.register_builtin(Arc::clone(&provider) as Arc<dyn TranslationProvider>)
        .unwrap();
    let engine = Arc::new(TranslationEngine::new(Arc::clone(&reg), Arc::clone(&cache)));

    // Hot-swap built-in config to revision 2 / model "new-model" while batch 0 is in flight!
    let provider_for_swap = Arc::clone(&provider);
    let swapper = tokio::spawn(async move {
        swap_trigger.notified().await;
        provider_for_swap.set_config(Some(ResolvedOpenAiConfig {
            identity: NormalizedServiceIdentity::parse(&format!(
                "http://127.0.0.1:{}/v1",
                addr.port()
            ))
            .unwrap(),
            model: "new-model".into(),
            api_key: None,
            allow_plaintext_lan: false,
            revision: 2,
        }));
    });

    let err = engine
        .translate_document(TranslateDocumentRequest::new(
            "job-builtin-hotswap",
            BUILTIN_OPENAI_PROVIDER_ID,
            "en",
            "zh-CN",
            ContentKind::Plain,
            make_blocks(12, 160), // 2 batches
        ))
        .await
        .unwrap_err();
    swapper.await.unwrap();

    assert!(
        matches!(err, TranslateError::ProviderUnavailable(_)),
        "built-in config hot-swap must fail closed, got {err:?}"
    );
    assert_eq!(cache.stats().unwrap().entry_count, 0);
    // Every HTTP request actually sent during the job MUST have used the frozen model "qwen2.5:7b"!
    let models = seen_models.lock().unwrap().clone();
    assert!(!models.is_empty());
    assert!(
        models.iter().all(|m| m == "qwen2.5:7b"),
        "frozen config snapshot must prevent sending new model mid-job: {models:?}"
    );
}

#[tokio::test]
async fn concurrent_force_refresh_partial_failure_preserves_cache_and_clear_epoch_guards_writeback() {
    let dir = tempfile::tempdir().unwrap();
    let cache = Arc::new(TranslationCache::open(dir.path()).unwrap());
    let reg = Arc::new(TranslationRegistry::new());
    let engine = TranslationEngine::new(Arc::clone(&reg), Arc::clone(&cache));

    let blocks = make_blocks(18, 160); // 3 concurrent batches

    // 1. Seed valid cache under concurrency 3.
    let v1 = Arc::new(DelayMockProvider {
        prefix: "OLD:".into(),
        ..DelayMockProvider::new(
            "builtin.concurrent_cache",
            1,
            "v1",
            BUILTIN_OPENAI_BATCH_LIMITS,
        )
    });
    reg.register_builtin(v1).unwrap();
    let initial = engine
        .translate_document(TranslateDocumentRequest::new(
            "job-init",
            "builtin.concurrent_cache",
            "en",
            "zh-CN",
            ContentKind::Plain,
            blocks.clone(),
        ))
        .await
        .unwrap();
    assert!(!initial.from_cache);
    assert_eq!(initial.cache_write, Some(CacheWriteOutcome::Committed));

    // 2. force_refresh where batch 2 fails while batches 0 & 1 succeed MUST preserve OLD cache!
    let partial = Arc::new(DelayMockProvider {
        prefix: "NEW:".into(),
        fail_on_batch: Some(2),
        delay_by_batch: Arc::new(|idx| Duration::from_millis(20 * u64::from(idx))),
        ..DelayMockProvider::new(
            "builtin.concurrent_cache",
            1,
            "v1",
            BUILTIN_OPENAI_BATCH_LIMITS,
        )
    });
    reg.register_builtin(partial).unwrap();
    let mut refresh = TranslateDocumentRequest::new(
        "job-refresh",
        "builtin.concurrent_cache",
        "en",
        "zh-CN",
        ContentKind::Plain,
        blocks.clone(),
    );
    refresh.force_refresh = true;
    assert!(engine.translate_document(refresh).await.is_err());

    // Old cache entry MUST still be intact and hit from_cache!
    let preserved = engine
        .translate_document(TranslateDocumentRequest::new(
            "job-preserved",
            "builtin.concurrent_cache",
            "en",
            "zh-CN",
            ContentKind::Plain,
            blocks.clone(),
        ))
        .await
        .unwrap();
    assert!(preserved.from_cache);
    assert!(preserved.items[0].text.starts_with("OLD:"));

    // 3. Cache clear while concurrent batches are in flight discards writeback via clear_epoch!
    let cache_for_clear = Arc::clone(&cache);
    let cleared_once = Arc::new(AtomicBool::new(false));
    let cleared_once_c = Arc::clone(&cleared_once);
    let racing = Arc::new(DelayMockProvider {
        prefix: "RACE:".into(),
        delay_by_batch: Arc::new(|_| Duration::from_millis(30)),
        on_batch_start: Some(Arc::new(move |_| {
            if !cleared_once_c.swap(true, Ordering::SeqCst) {
                let _ = cache_for_clear.clear().unwrap();
            }
        })),
        ..DelayMockProvider::new(
            "builtin.concurrent_cache",
            1,
            "v1",
            BUILTIN_OPENAI_BATCH_LIMITS,
        )
    });
    reg.register_builtin(racing).unwrap();
    let mut race_req = TranslateDocumentRequest::new(
        "job-race-concurrent",
        "builtin.concurrent_cache",
        "en",
        "zh-CN",
        ContentKind::Plain,
        blocks,
    );
    race_req.force_refresh = true;
    let raced = engine.translate_document(race_req).await.unwrap();
    assert_eq!(raced.cache_write, Some(CacheWriteOutcome::DiscardedByClear));
    assert_eq!(cache.stats().unwrap().entry_count, 0);
}

