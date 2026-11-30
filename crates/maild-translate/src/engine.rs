//! High-level translation orchestrator combining [`TranslationRegistry`], [`TranslationCache`],
//! negotiated [`BatchLimits`], bounded `JoinSet` dispatch, per-batch active budgets + 90s
//! no-progress watchdog + 15-minute whole-email backstop, frozen provider `(id, generation,
//! variant_revision)` across multi-batch jobs, atomic all-or-nothing cache commits,
//! `force_refresh` failure preservation, and `clear_epoch` write-back protection.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::task::JoinSet;

use crate::cache::{
    CacheKeyInput, CacheWriteInput, CacheWriteOutcome, TranslationCache, CACHE_SCHEMA_VERSION,
};
use crate::error::TranslateError;
use crate::types::{
    plan_batches, plan_batches_for_builtin, validate_batch_response, BatchExecutionContext,
    BatchLimits, ContentKind, ProviderKind, ProviderMetadata, TextBlock, TranslatedBlock,
    TranslationBatchRequest, TranslationProvider, TranslationRegistry, DEFAULT_MAX_EXPANSION_RATIO,
    HOST_DEFAULT_BATCH_LIMITS, HOST_MAX_BATCH_LIMITS,
};

/// Current version of block chunking and placeholder formatting (included in cache key).
pub const CHUNKER_AND_PLACEHOLDER_VERSION: u32 = 1;

/// Current version of built-in prompt contract (included in cache key).
pub const PROMPT_VERSION: u32 = 1;

/// Default per-batch active execution budget computed at dispatch time (45s).
pub const DEFAULT_BATCH_ACTIVE_BUDGET: Duration = Duration::from_secs(45);

/// Default no-progress watchdog reset on every verified successful batch completion (90s).
pub const DEFAULT_NO_PROGRESS_WATCHDOG: Duration = Duration::from_secs(90);

/// Default whole-email bounded backstop deadline (15 minutes).
pub const DEFAULT_WHOLE_EMAIL_BACKSTOP: Duration = Duration::from_secs(15 * 60);

/// Request to translate an ordered set of text blocks through a specific provider.
#[derive(Clone, Debug)]
pub struct TranslateDocumentRequest {
    pub job_id: String,
    pub provider_id: String,
    /// Optional required provider generation; if set and mismatched, fails closed immediately.
    pub expected_generation: Option<u64>,
    pub resolved_source_lang: String,
    pub target_lang: String,
    pub content_kind: ContentKind,
    pub blocks: Vec<TextBlock>,
    /// When true, bypasses reading from cache, calls the provider, and ONLY replaces the cached
    /// entry if ALL batches succeed (preserving the previous valid cache entry on failure).
    pub force_refresh: bool,
    pub host_limits: BatchLimits,
    /// Optional whole-email wall-clock backstop override. When `None`, defaults to
    /// [`DEFAULT_WHOLE_EMAIL_BACKSTOP`] (15 minutes).
    pub total_deadline: Option<Duration>,
    /// Independent per-batch active execution budget computed at dispatch time (default: 45s).
    pub batch_active_budget: Duration,
    /// No-progress watchdog duration reset on every verified successful batch (default: 90s).
    pub no_progress_timeout: Duration,
    pub cancel_flag: Option<Arc<AtomicBool>>,
}

impl TranslateDocumentRequest {
    pub fn new(
        job_id: impl Into<String>,
        provider_id: impl Into<String>,
        resolved_source_lang: impl Into<String>,
        target_lang: impl Into<String>,
        content_kind: ContentKind,
        blocks: Vec<TextBlock>,
    ) -> Self {
        Self {
            job_id: job_id.into(),
            provider_id: provider_id.into(),
            expected_generation: None,
            resolved_source_lang: resolved_source_lang.into(),
            target_lang: target_lang.into(),
            content_kind,
            blocks,
            force_refresh: false,
            host_limits: HOST_DEFAULT_BATCH_LIMITS,
            total_deadline: None,
            batch_active_budget: DEFAULT_BATCH_ACTIVE_BUDGET,
            no_progress_timeout: DEFAULT_NO_PROGRESS_WATCHDOG,
            cancel_flag: None,
        }
    }
}

/// Completed translation output from [`TranslationEngine::translate_document`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranslateDocumentResult {
    pub cache_key: String,
    pub from_cache: bool,
    pub cache_write: Option<CacheWriteOutcome>,
    pub provider_id: String,
    pub provider_generation: u64,
    pub provider_variant_revision: String,
    pub items: Vec<TranslatedBlock>,
}

/// Pure-Rust translation engine orchestrator.
pub struct TranslationEngine {
    registry: Arc<TranslationRegistry>,
    cache: Arc<TranslationCache>,
}

impl TranslationEngine {
    pub fn new(registry: Arc<TranslationRegistry>, cache: Arc<TranslationCache>) -> Self {
        Self { registry, cache }
    }

    pub fn registry(&self) -> &Arc<TranslationRegistry> {
        &self.registry
    }

    pub fn cache(&self) -> &Arc<TranslationCache> {
        &self.cache
    }

    /// Translate ordered blocks end-to-end with cache lookup, frozen provider generation &
    /// variant revision across all batches, negotiated batch limits, bounded concurrent dispatch,
    /// atomic commit on full success, and `clear_epoch` race guard.
    pub async fn translate_document(
        &self,
        req: TranslateDocumentRequest,
    ) -> Result<TranslateDocumentResult, TranslateError> {
        self.translate_document_with_progress(req, None, |_, _| {})
            .await
    }

    /// Like [`Self::translate_document`], plus an optional [`tokio::sync::Notify`] for immediate
    /// mid-batch / mid-cooldown cancellation and a progress callback
    /// `(completed_batches, total_batches)` exclusively driven by the single parent reaper task.
    pub async fn translate_document_with_progress<F>(
        &self,
        req: TranslateDocumentRequest,
        cancel_notify: Option<Arc<tokio::sync::Notify>>,
        mut on_progress: F,
    ) -> Result<TranslateDocumentResult, TranslateError>
    where
        F: FnMut(usize, usize),
    {
        let provider = match req.expected_generation {
            Some(gen) => self.registry.get_with_generation(&req.provider_id, gen)?,
            None => self.registry.get(&req.provider_id).ok_or_else(|| {
                TranslateError::ProviderUnavailable("provider not registered".into())
            })?,
        };

        // Freeze provider identity, generation, variant revision, and (for built-in providers)
        // the exact runtime endpoint configuration snapshot for the ENTIRE document so a mid-job
        // hot-swap can never stitch cross-generation or mixed-config batches into one cache entry.
        let frozen_meta = provider.metadata();
        let frozen_provider = match provider
            .freeze_for_job(frozen_meta.generation, &frozen_meta.variant_revision)?
        {
            Some(frozen) => frozen,
            None => Arc::clone(&provider),
        };

        let cache_key = CacheKeyInput {
            schema_ver: CACHE_SCHEMA_VERSION,
            resolved_source_lang: &req.resolved_source_lang,
            resolved_target_lang: &req.target_lang,
            content_kind: req.content_kind,
            chunker_and_placeholder_ver: CHUNKER_AND_PLACEHOLDER_VERSION,
            prompt_ver: PROMPT_VERSION,
            blocks: &req.blocks,
            provider_id: &frozen_meta.id,
            provider_variant_revision: &frozen_meta.variant_revision,
        }
        .compute_key();

        if req.blocks.is_empty() {
            return Ok(TranslateDocumentResult {
                cache_key,
                from_cache: true,
                cache_write: None,
                provider_id: frozen_meta.id,
                provider_generation: frozen_meta.generation,
                provider_variant_revision: frozen_meta.variant_revision,
                items: Vec::new(),
            });
        }

        // Capture clear_epoch BEFORE checking/starting translation so any concurrent cache clear
        // prevents stale write-back.
        let captured_clear_epoch = self.cache.current_clear_epoch()?;

        if !req.force_refresh {
            if let Some(cached) = self.cache.get(&cache_key, &req.blocks)? {
                return Ok(TranslateDocumentResult {
                    cache_key,
                    from_cache: true,
                    cache_write: None,
                    provider_id: cached.provider_id,
                    provider_generation: frozen_meta.generation,
                    provider_variant_revision: cached.provider_variant_revision,
                    items: cached.items,
                });
            }
        }

        // Negotiate effective hard batch limits:
        // - External plugins strictly preserve `BatchLimits::negotiate(host, plugin)` and NEVER
        //   receive built-in soft batching defaults.
        // - Built-in providers keep `min(host, provider)` for batch items/chars and honor their
        //   adaptive concurrency ceiling (up to HOST_MAX_BATCH_LIMITS) unless host explicitly
        //   passed custom limits.
        let negotiated = BatchLimits::negotiate(req.host_limits, frozen_meta.capabilities.limits);
        let hard_limits = if frozen_meta.kind == ProviderKind::Builtin
            && req.host_limits == HOST_DEFAULT_BATCH_LIMITS
        {
            BatchLimits {
                max_batch_items: negotiated.max_batch_items,
                max_batch_chars: negotiated.max_batch_chars,
                max_concurrency: frozen_meta
                    .capabilities
                    .limits
                    .max_concurrency
                    .clamp(1, HOST_MAX_BATCH_LIMITS.max_concurrency),
            }
        } else {
            negotiated
        };

        let plan = if frozen_meta.kind == ProviderKind::Builtin {
            let initial_target_concurrency = frozen_provider
                .desired_concurrency()
                .clamp(1, hard_limits.max_concurrency);
            plan_batches_for_builtin(&req.blocks, hard_limits, initial_target_concurrency)?
        } else {
            plan_batches(&req.blocks, hard_limits)?
        };

        let total_batches = plan.batches.len();
        on_progress(0, total_batches);

        let started_at = Instant::now();
        let overall_backstop = req.total_deadline.unwrap_or(DEFAULT_WHOLE_EMAIL_BACKSTOP);
        let overall_deadline = started_at
            .checked_add(overall_backstop)
            .unwrap_or_else(|| started_at + DEFAULT_WHOLE_EMAIL_BACKSTOP);
        let no_progress_window = req.no_progress_timeout.max(Duration::from_millis(1));
        let mut no_progress_deadline = started_at
            .checked_add(no_progress_window)
            .map_or(overall_deadline, |d| d.min(overall_deadline));
        let mut cooldown_extension_used_since_progress = false;

        let job_retry_count = Arc::new(AtomicUsize::new(0));
        let mut completed_batches: usize = 0;
        let mut next_batch_idx: usize = 0;
        let mut chunk_outputs: HashMap<u32, String> = HashMap::new();
        let mut join_set: JoinSet<(usize, Result<crate::types::TranslationBatchResponse, TranslateError>)> =
            JoinSet::new();

        let source_lang_opt = (!req.resolved_source_lang.is_empty()
            && !req.resolved_source_lang.eq_ignore_ascii_case("unknown"))
        .then(|| req.resolved_source_lang.clone());

        let handles_budget_internally = frozen_provider.handles_batch_budget_internally();

        while completed_batches < total_batches {
            if is_cancelled(req.cancel_flag.as_deref()) {
                abort_and_cancel(&mut join_set, &frozen_provider, &req.job_id).await;
                return Err(TranslateError::Cancelled);
            }

            if Instant::now() >= overall_deadline {
                abort_and_cancel(&mut join_set, &frozen_provider, &req.job_id).await;
                return Err(TranslateError::Timeout);
            }

            if let Err(err) = verify_provider_unchanged(&self.registry, &frozen_meta) {
                abort_and_cancel(&mut join_set, &frozen_provider, &req.job_id).await;
                return Err(err);
            }

            // Fill JoinSet up to the currently allowed in-flight window.
            // If rate-limiting shrinks `allowed_inflight` below `join_set.len()`, we simply stop
            // dispatching new batches and drain in-flight completions without ever blocking the
            // reaper loop on a permit.
            let allowed_inflight = frozen_provider
                .desired_concurrency()
                .clamp(1, hard_limits.max_concurrency);

            while next_batch_idx < total_batches && join_set.len() < allowed_inflight {
                if is_cancelled(req.cancel_flag.as_deref()) {
                    abort_and_cancel(&mut join_set, &frozen_provider, &req.job_id).await;
                    return Err(TranslateError::Cancelled);
                }
                if let Err(err) = verify_provider_unchanged(&self.registry, &frozen_meta) {
                    abort_and_cancel(&mut join_set, &frozen_provider, &req.job_id).await;
                    return Err(err);
                }

                let now = Instant::now();
                if now >= overall_deadline {
                    abort_and_cancel(&mut join_set, &frozen_provider, &req.job_id).await;
                    return Err(TranslateError::Timeout);
                }

                // Compute each batch's independent 45s active budget AT DISPATCH TIME!
                let remaining_overall = overall_deadline.saturating_duration_since(now);
                let active_budget = req
                    .batch_active_budget
                    .max(Duration::from_millis(1))
                    .min(remaining_overall);
                let batch_deadline = now
                    .checked_add(active_budget)
                    .map_or(overall_deadline, |d| d.min(overall_deadline));

                let idx = next_batch_idx;
                next_batch_idx += 1;

                let batch_req = TranslationBatchRequest {
                    job_id: req.job_id.clone(),
                    batch_index: idx as u32,
                    source_lang: source_lang_opt.clone(),
                    target_lang: req.target_lang.clone(),
                    content_kind: req.content_kind,
                    items: plan.batches[idx].items.clone(),
                    deadline: Some(batch_deadline),
                };
                let batch_ctx = BatchExecutionContext {
                    active_budget: Some(active_budget),
                    overall_deadline: Some(overall_deadline),
                    cancel_flag: req.cancel_flag.clone(),
                    cancel_notify: cancel_notify.clone(),
                    job_retry_count: Some(Arc::clone(&job_retry_count)),
                    max_rate_limit_retries: None,
                };

                let provider_for_task = Arc::clone(&frozen_provider);
                join_set.spawn(async move {
                    let res = if handles_budget_internally {
                        provider_for_task
                            .translate_batch_with_context(batch_req, batch_ctx)
                            .await
                    } else {
                        match tokio::time::timeout_at(
                            tokio::time::Instant::from_std(batch_deadline),
                            provider_for_task.translate_batch_with_context(batch_req, batch_ctx),
                        )
                        .await
                        {
                            Ok(inner) => inner,
                            Err(_) => Err(TranslateError::Timeout),
                        }
                    };
                    (idx, res)
                });
            }

            let wake_at = no_progress_deadline.min(overall_deadline);
            let cancel_wait = async {
                match cancel_notify.as_ref() {
                    Some(notify) => {
                        let notified = notify.notified();
                        tokio::pin!(notified);
                        if is_cancelled(req.cancel_flag.as_deref()) {
                            return;
                        }
                        notified.await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };

            let reaped = tokio::select! {
                biased;
                () = cancel_wait => {
                    abort_and_cancel(&mut join_set, &frozen_provider, &req.job_id).await;
                    return Err(TranslateError::Cancelled);
                }
                next = join_set.join_next() => next,
                () = tokio::time::sleep_until(tokio::time::Instant::from_std(wake_at)) => {
                    let now = Instant::now();
                    if now >= overall_deadline {
                        let in_cooldown = frozen_provider
                            .cooldown_until()
                            .is_some_and(|until| until > now);
                        abort_and_cancel(&mut join_set, &frozen_provider, &req.job_id).await;
                        return Err(if in_cooldown {
                            TranslateError::RateLimited
                        } else {
                            TranslateError::Timeout
                        });
                    }

                    // Track known 429 cooldown separately from silent stalls without letting
                    // repeated 429s renew the no-progress watchdog!
                    if !cooldown_extension_used_since_progress {
                        if let Some(until) = frozen_provider.cooldown_until() {
                            if until > now {
                                if until >= overall_deadline {
                                    abort_and_cancel(&mut join_set, &frozen_provider, &req.job_id)
                                        .await;
                                    return Err(TranslateError::RateLimited);
                                }
                                cooldown_extension_used_since_progress = true;
                                let probe_allowance =
                                    req.batch_active_budget.min(no_progress_window);
                                no_progress_deadline = until
                                    .checked_add(probe_allowance)
                                    .map_or(overall_deadline, |d| d.min(overall_deadline));
                                continue;
                            }
                        }
                    }

                    let in_cooldown = frozen_provider
                        .cooldown_until()
                        .is_some_and(|until| until > now);
                    abort_and_cancel(&mut join_set, &frozen_provider, &req.job_id).await;
                    return Err(if in_cooldown {
                        TranslateError::RateLimited
                    } else {
                        TranslateError::Timeout
                    });
                }
            };

            let Some(join_result) = reaped else {
                break;
            };

            let (batch_idx, batch_res) = match join_result {
                Ok(pair) => pair,
                Err(_) => {
                    abort_and_cancel(&mut join_set, &frozen_provider, &req.job_id).await;
                    return Err(TranslateError::Network(
                        "translation batch task aborted unexpectedly".into(),
                    ));
                }
            };

            // Re-verify cancellation and provider generation/variant AFTER waiting!
            if is_cancelled(req.cancel_flag.as_deref()) {
                abort_and_cancel(&mut join_set, &frozen_provider, &req.job_id).await;
                return Err(TranslateError::Cancelled);
            }
            if let Err(err) = verify_provider_unchanged(&self.registry, &frozen_meta) {
                abort_and_cancel(&mut join_set, &frozen_provider, &req.job_id).await;
                return Err(err);
            }

            let resp = match batch_res {
                Ok(r) => r,
                Err(err) => {
                    abort_and_cancel(&mut join_set, &frozen_provider, &req.job_id).await;
                    return Err(err);
                }
            };

            let validated = match validate_batch_response(
                &plan.batches[batch_idx].items,
                &resp.items,
                DEFAULT_MAX_EXPANSION_RATIO,
            ) {
                Ok(items) => items,
                Err(err) => {
                    abort_and_cancel(&mut join_set, &frozen_provider, &req.job_id).await;
                    return Err(err);
                }
            };

            for item in validated {
                chunk_outputs.insert(item.id, item.text);
            }

            // Single parent reaper exclusively increments completed += 1 (NEVER batch_idx + 1!),
            // resets the no-progress watchdog, and emits accurate progress.
            completed_batches += 1;
            no_progress_deadline = Instant::now()
                .checked_add(no_progress_window)
                .map_or(overall_deadline, |d| d.min(overall_deadline));
            cooldown_extension_used_since_progress = false;
            on_progress(completed_batches, total_batches);
        }

        // Final re-verification of cancellation, generation, and variant_revision BEFORE commit
        // so a hot-swap during the final wave never mixes generations or commits stale results.
        if is_cancelled(req.cancel_flag.as_deref()) {
            let _ = frozen_provider.cancel(&req.job_id).await;
            return Err(TranslateError::Cancelled);
        }
        verify_provider_unchanged(&self.registry, &frozen_meta)?;

        // Reassemble any split oversized single blocks by block ID and validate the full document.
        let assembled = plan.reassemble(&chunk_outputs)?;
        let final_items =
            validate_batch_response(&req.blocks, &assembled, DEFAULT_MAX_EXPANSION_RATIO)?;

        // Atomic all-or-nothing commit guarded by captured clear_epoch.
        // Note: on force_refresh failure above, we returned Err BEFORE reaching here, leaving any
        // previous valid cache entry completely untouched!
        let write_outcome = self.cache.put_atomic(
            CacheWriteInput {
                cache_key: cache_key.clone(),
                provider_id: frozen_meta.id.clone(),
                provider_variant_revision: frozen_meta.variant_revision.clone(),
                content_kind: req.content_kind,
                source_lang: req.resolved_source_lang,
                target_lang: req.target_lang,
                expected_blocks: req.blocks,
                translated_blocks: final_items.clone(),
            },
            captured_clear_epoch,
        )?;

        Ok(TranslateDocumentResult {
            cache_key,
            from_cache: false,
            cache_write: Some(write_outcome),
            provider_id: frozen_meta.id,
            provider_generation: frozen_meta.generation,
            provider_variant_revision: frozen_meta.variant_revision,
            items: final_items,
        })
    }
}

fn is_cancelled(flag: Option<&AtomicBool>) -> bool {
    flag.is_some_and(|f| f.load(Ordering::SeqCst))
}

fn verify_provider_unchanged(
    registry: &TranslationRegistry,
    frozen_meta: &ProviderMetadata,
) -> Result<(), TranslateError> {
    let current = registry.get_with_generation(&frozen_meta.id, frozen_meta.generation)?;
    if current.metadata().variant_revision != frozen_meta.variant_revision {
        return Err(TranslateError::ProviderUnavailable(
            "provider variant revision changed mid-job".into(),
        ));
    }
    Ok(())
}

async fn abort_and_cancel<T: 'static>(
    join_set: &mut JoinSet<T>,
    provider: &Arc<dyn TranslationProvider>,
    job_id: &str,
) {
    join_set.abort_all();
    while join_set.join_next().await.is_some() {}
    let _ = provider.cancel(job_id).await;
}
