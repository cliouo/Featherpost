//! Pure-Rust core DTOs, batch partitioning, response validation, and the Cordis
//! `TranslationProvider` / `TranslationRegistry` contract.
//!
//! Designed with zero Tauri or UI dependencies so both PR 3's HTML/plain-text rewriter and
//! `maild-ui`'s `ExternalTranslationProviderAdapter` can consume these types directly.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use cordis::Service;
use serde::{Deserialize, Serialize};

use crate::error::TranslateError;

/// Reserved provider ID prefix for built-in providers. External plugins MUST NOT claim it.
pub const BUILTIN_PROVIDER_PREFIX: &str = "builtin.";

/// Built-in OpenAI-compatible provider identifier.
pub const BUILTIN_OPENAI_PROVIDER_ID: &str = "builtin.openai_compatible";

/// Default host-side batch limits used when negotiating with providers.
pub const HOST_DEFAULT_BATCH_LIMITS: BatchLimits = BatchLimits {
    max_batch_items: 24,
    max_batch_chars: 12_000,
    max_concurrency: 2,
};

/// Absolute upper ceilings enforced by the host regardless of what a provider advertises.
pub const HOST_MAX_BATCH_LIMITS: BatchLimits = BatchLimits {
    max_batch_items: 64,
    max_batch_chars: 32_000,
    max_concurrency: 4,
};

/// Built-in two-tier soft batching thresholds (NEVER applied to external plugins).
pub const BUILTIN_SHORT_EMAIL_MAX_CHARS: usize = 600;
pub const BUILTIN_NORMAL_EMAIL_MAX_CHARS: usize = 10_000;
pub const BUILTIN_NORMAL_EMAIL_MAX_BLOCKS: usize = 100;
pub const BUILTIN_NORMAL_SOFT_BATCH_CHARS: usize = 1_200;
pub const BUILTIN_NORMAL_SOFT_BATCH_ITEMS: usize = 10;
pub const BUILTIN_LONG_SOFT_BATCH_CHARS: usize = 2_400;
pub const BUILTIN_LONG_SOFT_BATCH_ITEMS: usize = 20;
const BUILTIN_NORMAL_MIN_SOFT_CHARS: usize = 300;

/// Maximum UTF-8 byte length permitted for a single input block before rejection.
pub const MAX_SINGLE_BLOCK_BYTES: usize = 256 * 1024;

/// Default maximum ratio of translated byte length to source byte length (with minimum slack).
pub const DEFAULT_MAX_EXPANSION_RATIO: usize = 8;

/// Minimum allowed byte budget per translated item (so short strings like "OK" -> multi-byte UTF-8 pass).
pub const MIN_TRANSLATED_ITEM_BYTES: usize = 1024;

/// Source document format for translation and cache partitioning.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentKind {
    Html,
    Plain,
}

impl ContentKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Html => "html",
            Self::Plain => "plain",
        }
    }
}

/// Reading pane presentation mode configured in Settings -> Translation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayMode {
    #[default]
    Bilingual,
    TranslatedOnly,
}

impl DisplayMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bilingual => "bilingual",
            Self::TranslatedOnly => "translated_only",
        }
    }
}

/// Local link placeholder topology within a [`TextBlock`].
///
/// Only local slot/link indices are stored in core DTOs and cache keys; session-bound
/// document tokens and external URLs always come from the active document at render time.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AnchorSlot {
    /// 1-based placeholder index inside `TextBlock::text` (`[[1]]...[[/1]]`).
    pub slot_id: u32,
    /// Stable local link index inside the document's link map.
    pub link_index: u32,
}

/// An ordered, translatable text unit (e.g. `id = 0` for subject, `1..` for body blocks).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TextBlock {
    pub id: u32,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub anchors: Vec<AnchorSlot>,
}

/// Translated output corresponding to a [`TextBlock`] by `id`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranslatedBlock {
    pub id: u32,
    pub text: String,
}

/// Batch size and concurrency limits for a translation provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchLimits {
    pub max_batch_items: usize,
    pub max_batch_chars: usize,
    pub max_concurrency: usize,
}

impl Default for BatchLimits {
    fn default() -> Self {
        HOST_DEFAULT_BATCH_LIMITS
    }
}

impl BatchLimits {
    /// Negotiate effective batch limits by taking `min(host_limit, provider_limit)` for each
    /// dimension, clamped into `[1, HOST_MAX_BATCH_LIMITS]`.
    pub fn negotiate(host: BatchLimits, provider: BatchLimits) -> BatchLimits {
        let host_clamped = host.clamped_to_host_ceiling();
        let provider_clamped = provider.clamped_to_host_ceiling();
        BatchLimits {
            max_batch_items: host_clamped
                .max_batch_items
                .min(provider_clamped.max_batch_items)
                .max(1),
            max_batch_chars: host_clamped
                .max_batch_chars
                .min(provider_clamped.max_batch_chars)
                .max(1),
            max_concurrency: host_clamped
                .max_concurrency
                .min(provider_clamped.max_concurrency)
                .max(1),
        }
    }

    fn clamped_to_host_ceiling(self) -> BatchLimits {
        BatchLimits {
            max_batch_items: self
                .max_batch_items
                .clamp(1, HOST_MAX_BATCH_LIMITS.max_batch_items),
            max_batch_chars: self
                .max_batch_chars
                .clamp(1, HOST_MAX_BATCH_LIMITS.max_batch_chars),
            max_concurrency: self
                .max_concurrency
                .clamp(1, HOST_MAX_BATCH_LIMITS.max_concurrency),
        }
    }
}

/// Whether a provider is built-in or an external Cordis plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Builtin,
    External,
}

/// Capabilities declared by a translation provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    #[serde(default)]
    pub supported_languages: Vec<String>,
    #[serde(default)]
    pub limits: BatchLimits,
    #[serde(default)]
    pub supports_cancel: bool,
}

impl Default for ProviderCapabilities {
    fn default() -> Self {
        Self {
            supported_languages: Vec::new(),
            limits: HOST_DEFAULT_BATCH_LIMITS,
            supports_cancel: true,
        }
    }
}

/// Immutable snapshot of a registered provider's identity and capabilities.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderMetadata {
    pub id: String,
    pub kind: ProviderKind,
    pub display_name: String,
    pub version: String,
    /// Cache-relevant revision excluding secrets (normalized endpoint + model for built-in;
    /// plugin version + `variant_revision` for external plugins).
    pub variant_revision: String,
    /// Monotonic generation used to prevent stale cross-generation batch stitching.
    pub generation: u64,
    pub capabilities: ProviderCapabilities,
}

/// Single batch request dispatched to a [`TranslationProvider`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranslationBatchRequest {
    pub job_id: String,
    pub batch_index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_lang: Option<String>,
    pub target_lang: String,
    pub content_kind: ContentKind,
    pub items: Vec<TextBlock>,
    /// Optional total deadline budget shared across retries and batches.
    #[serde(skip)]
    pub deadline: Option<Instant>,
}

/// Single batch response returned by a [`TranslationProvider`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranslationBatchResponse {
    pub items: Vec<TranslatedBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_source_lang: Option<String>,
}

/// Structured stage reported by `probe`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeStage {
    Config,
    Proxy,
    Network,
    Tls,
    Auth,
    Upstream,
    Response,
    Done,
}

/// Sanitized result returned by [`TranslationProvider::probe`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeResult {
    pub ok: bool,
    pub stage: ProbeStage,
    pub reason: String,
    pub latency_ms: u64,
    /// Sanitized route string (never contains proxy credentials or API keys).
    pub route: String,
    /// True when the configured endpoint uses plaintext HTTP on a non-loopback LAN host.
    pub plaintext_lan_transport: bool,
}

/// Runtime execution context passed by [`crate::TranslationEngine`] to [`TranslationProvider`]s
/// for per-batch active budgets, overall job backstop, immediate cancellation during cooldowns,
/// and per-job retry accounting.
#[derive(Clone, Default)]
pub struct BatchExecutionContext {
    /// Active execution budget for this single batch (e.g. 45s), excluding known 429 cooldowns.
    pub active_budget: Option<Duration>,
    /// Whole-job wall-clock backstop deadline (e.g. 15 min or caller-supplied deadline).
    pub overall_deadline: Option<Instant>,
    /// Shared job cancellation flag.
    pub cancel_flag: Option<Arc<AtomicBool>>,
    /// Shared cancellation wake-up notifier for aborting waits/cooldowns immediately.
    pub cancel_notify: Option<Arc<tokio::sync::Notify>>,
    /// Shared per-job rate-limit retry counter enforcing the whole-job retry cap.
    pub job_retry_count: Option<Arc<AtomicUsize>>,
    /// Optional override for maximum transient rate-limit retries on this batch (e.g. `Some(0)` for probe).
    pub max_rate_limit_retries: Option<usize>,
}

/// Core Cordis translation provider trait implemented by built-in and external adapters.
#[async_trait]
pub trait TranslationProvider: Send + Sync {
    fn metadata(&self) -> ProviderMetadata;

    async fn translate_batch(
        &self,
        request: TranslationBatchRequest,
    ) -> Result<TranslationBatchResponse, TranslateError>;

    /// Context-aware batch translation used by [`crate::TranslationEngine`].
    /// Default implementation delegates to [`Self::translate_batch`].
    async fn translate_batch_with_context(
        &self,
        request: TranslationBatchRequest,
        _context: BatchExecutionContext,
    ) -> Result<TranslationBatchResponse, TranslateError> {
        self.translate_batch(request).await
    }

    /// Freeze an immutable provider handle for a single document job if this provider holds mutable
    /// runtime config (e.g. built-in OpenAI endpoint config). Returns `Ok(Some(frozen))` when a
    /// dedicated snapshot handle was created, or `Ok(None)` when `self` is already immutable for
    /// this `(expected_generation, expected_variant_revision)`.
    fn freeze_for_job(
        &self,
        expected_generation: u64,
        expected_variant_revision: &str,
    ) -> Result<Option<Arc<dyn TranslationProvider>>, TranslateError> {
        let meta = self.metadata();
        if meta.generation != expected_generation
            || meta.variant_revision != expected_variant_revision
        {
            return Err(TranslateError::ProviderUnavailable(
                "provider generation or variant changed".into(),
            ));
        }
        Ok(None)
    }

    /// Current desired concurrency window for this provider (may shrink on 429 or ramp on clean
    /// windows). Defaults to `metadata().capabilities.limits.max_concurrency.max(1)`.
    fn desired_concurrency(&self) -> usize {
        self.metadata().capabilities.limits.max_concurrency.max(1)
    }

    /// If this provider's endpoint is currently parked in a known rate-limit cooldown, returns the
    /// cooldown deadline so the engine can track known cooldowns separately from silent stalls.
    fn cooldown_until(&self) -> Option<Instant> {
        None
    }

    /// Whether `translate_batch_with_context` enforces `active_budget` and `overall_deadline`
    /// internally (e.g., separating known 429 cooldown waits from the 45s active batch budget).
    fn handles_batch_budget_internally(&self) -> bool {
        false
    }

    async fn probe(&self, target_lang: &str) -> ProbeResult;

    async fn cancel(&self, _job_id: &str) -> Result<(), TranslateError> {
        Ok(())
    }
}

/// Cordis service managing built-in and external [`TranslationProvider`] instances.
#[derive(Default)]
pub struct TranslationRegistry {
    providers: RwLock<BTreeMap<String, Arc<dyn TranslationProvider>>>,
}

impl Service for TranslationRegistry {
    fn name(&self) -> &'static str {
        "translation.registry"
    }
}

impl TranslationRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a built-in provider. Its ID MUST start with `builtin.`.
    pub fn register_builtin(
        &self,
        provider: Arc<dyn TranslationProvider>,
    ) -> Result<(), TranslateError> {
        let meta = provider.metadata();
        if meta.kind != ProviderKind::Builtin || !meta.id.starts_with(BUILTIN_PROVIDER_PREFIX) {
            return Err(TranslateError::InvalidConfig(
                "built-in provider id must use builtin.* prefix".into(),
            ));
        }
        let mut guard = self
            .providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(meta.id, provider);
        Ok(())
    }

    /// Register an external provider. Rejects reserved `builtin.*` IDs and stale generations.
    pub fn register_external(
        &self,
        provider: Arc<dyn TranslationProvider>,
    ) -> Result<(), TranslateError> {
        let meta = provider.metadata();
        if meta.kind != ProviderKind::External || meta.id.is_empty() {
            return Err(TranslateError::InvalidConfig(
                "invalid external provider metadata".into(),
            ));
        }
        if meta.id.starts_with(BUILTIN_PROVIDER_PREFIX) {
            return Err(TranslateError::InvalidConfig(
                "external providers cannot claim reserved builtin.* namespace".into(),
            ));
        }
        let mut guard = self
            .providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = guard.get(&meta.id) {
            if meta.generation < existing.metadata().generation {
                return Err(TranslateError::ProviderUnavailable(
                    "stale external provider generation".into(),
                ));
            }
        }
        guard.insert(meta.id, provider);
        Ok(())
    }

    /// Unregister any provider by ID.
    pub fn unregister(&self, id: &str) -> bool {
        let mut guard = self
            .providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(id).is_some()
    }

    /// Unregister a provider only if its current generation matches `expected_generation`.
    pub fn unregister_if_generation(&self, id: &str, expected_generation: u64) -> bool {
        let mut guard = self
            .providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard
            .get(id)
            .is_some_and(|p| p.metadata().generation == expected_generation)
        {
            guard.remove(id);
            true
        } else {
            false
        }
    }

    /// Look up a provider by exact ID. Never falls back to another provider.
    pub fn get(&self, id: &str) -> Option<Arc<dyn TranslationProvider>> {
        let guard = self
            .providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(id).cloned()
    }

    /// Look up a provider by exact ID and required generation.
    /// Fails closed with [`TranslateError::ProviderUnavailable`] if missing or generation changed.
    pub fn get_with_generation(
        &self,
        id: &str,
        expected_generation: u64,
    ) -> Result<Arc<dyn TranslationProvider>, TranslateError> {
        let provider = self
            .get(id)
            .ok_or_else(|| TranslateError::ProviderUnavailable("provider not registered".into()))?;
        let actual_gen = provider.metadata().generation;
        if actual_gen != expected_generation {
            return Err(TranslateError::ProviderUnavailable(
                "provider generation changed".into(),
            ));
        }
        Ok(provider)
    }

    /// Return metadata for all registered providers in deterministic ID order.
    pub fn list(&self) -> Vec<ProviderMetadata> {
        let guard = self
            .providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.values().map(|p| p.metadata()).collect()
    }
}

/// A planned translation batch, including reassembly metadata for split oversized blocks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedBatch {
    pub items: Vec<TextBlock>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ReassemblySegment {
    Chunk {
        id: u32,
        /// True when the original split before this chunk occurred on whitespace/punctuation
        /// (so two ASCII-alphanumeric translations should be separated by `' '` if the model
        /// trimmed edge whitespace); false for mid-word hard splits or right after `Literal`.
        allow_ascii_space_before: bool,
    },
    Literal(String),
}

/// Mapping from an expanded batch item back to an original block (or chunk of an oversized block).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkPlan {
    pub batches: Vec<PlannedBatch>,
    /// For each original block ID, the ordered list of synthetic chunk IDs that compose it.
    pub reassembly: Vec<(u32, Vec<u32>)>,
    /// Detailed ordered segments (synthetic chunks + preserved literal markers from oversized
    /// anchor degradation) used by [`Self::reassemble`].
    reassembly_segments: Vec<(u32, Vec<ReassemblySegment>)>,
}

impl ChunkPlan {
    /// Reassemble translated synthetic chunk outputs back into the original ordered [`TranslatedBlock`]s.
    pub fn reassemble(
        &self,
        chunk_outputs: &HashMap<u32, String>,
    ) -> Result<Vec<TranslatedBlock>, TranslateError> {
        let mut result = Vec::with_capacity(self.reassembly_segments.len());
        for (orig_id, segments) in &self.reassembly_segments {
            if segments.len() == 1 {
                match &segments[0] {
                    ReassemblySegment::Chunk { id: cid, .. } => {
                        let text = chunk_outputs
                            .get(cid)
                            .ok_or_else(|| {
                                TranslateError::InvalidResponse("missing translated block".into())
                            })?
                            .clone();
                        result.push(TranslatedBlock { id: *orig_id, text });
                    }
                    ReassemblySegment::Literal(lit) => {
                        result.push(TranslatedBlock {
                            id: *orig_id,
                            text: lit.clone(),
                        });
                    }
                }
            } else {
                let mut combined = String::new();
                let mut prev_was_chunk = false;
                for seg in segments {
                    match seg {
                        ReassemblySegment::Chunk {
                            id: cid,
                            allow_ascii_space_before,
                        } => {
                            let piece = chunk_outputs.get(cid).ok_or_else(|| {
                                TranslateError::InvalidResponse(
                                    "missing translated block chunk".into(),
                                )
                            })?;
                            if prev_was_chunk
                                && *allow_ascii_space_before
                                && !combined.is_empty()
                                && !piece.is_empty()
                            {
                                let last = combined.chars().last().unwrap_or(' ');
                                let first = piece.chars().next().unwrap_or(' ');
                                if !last.is_whitespace()
                                    && !first.is_whitespace()
                                    && last.is_ascii_alphanumeric()
                                    && first.is_ascii_alphanumeric()
                                {
                                    combined.push(' ');
                                }
                            }
                            combined.push_str(piece);
                            prev_was_chunk = true;
                        }
                        ReassemblySegment::Literal(lit) => {
                            combined.push_str(lit);
                            prev_was_chunk = false;
                        }
                    }
                }
                result.push(TranslatedBlock {
                    id: *orig_id,
                    text: combined,
                });
            }
        }
        Ok(result)
    }
}

/// Compute built-in two-tier soft packing limits `(max_items, max_chars)` clamped by `hard_limits`.
///
/// - Short email (`total_chars <= 600`): packs into 1 batch whenever it fits `hard_limits`.
/// - Normal email (`total_chars <= 10,000` and `blocks.len() <= 100`): adaptive soft target using
///   `target_concurrency` and `total_chars`, capped at `1,200 chars / 10 items`.
/// - Long email (`total_chars > 10,000` or `blocks.len() > 100`): soft target capped at
///   `2,400 chars / 20 items`.
pub fn compute_builtin_soft_limits(
    blocks: &[TextBlock],
    hard_limits: BatchLimits,
    target_concurrency: usize,
) -> (usize, usize) {
    let hard_items = hard_limits.max_batch_items.max(1);
    let hard_chars = hard_limits.max_batch_chars.max(1);
    let block_count = blocks.len();
    let total_chars: usize = blocks
        .iter()
        .map(|b| b.text.chars().count().max(1))
        .sum();

    if total_chars <= BUILTIN_SHORT_EMAIL_MAX_CHARS {
        return (hard_items, hard_chars);
    }

    if total_chars <= BUILTIN_NORMAL_EMAIL_MAX_CHARS
        && block_count <= BUILTIN_NORMAL_EMAIL_MAX_BLOCKS
    {
        let lanes = target_concurrency.clamp(1, hard_limits.max_concurrency.max(1));
        let adaptive_chars = total_chars
            .div_ceil(lanes)
            .clamp(BUILTIN_NORMAL_MIN_SOFT_CHARS, BUILTIN_NORMAL_SOFT_BATCH_CHARS);
        let adaptive_items = block_count
            .div_ceil(lanes)
            .clamp(1, BUILTIN_NORMAL_SOFT_BATCH_ITEMS);
        return (
            adaptive_items.min(hard_items).max(1),
            adaptive_chars.min(hard_chars).max(1),
        );
    }

    (
        BUILTIN_LONG_SOFT_BATCH_ITEMS.min(hard_items).max(1),
        BUILTIN_LONG_SOFT_BATCH_CHARS.min(hard_chars).max(1),
    )
}

/// Partition ordered [`TextBlock`]s for a built-in provider using the two-tier soft packing policy
/// while strictly honoring `hard_limits` (a single oversized block is ONLY split when exceeding
/// `hard_limits.max_batch_chars`, never exempted just because block count is small).
pub fn plan_batches_for_builtin(
    blocks: &[TextBlock],
    hard_limits: BatchLimits,
    target_concurrency: usize,
) -> Result<ChunkPlan, TranslateError> {
    let (soft_items, soft_chars) =
        compute_builtin_soft_limits(blocks, hard_limits, target_concurrency);
    plan_batches_with_packing(blocks, hard_limits, soft_items, soft_chars)
}

/// Partition ordered [`TextBlock`]s into batches honoring negotiated `limits`.
///
/// If a single block exceeds `limits.max_batch_chars`, it is deterministically split respecting
/// registered `[[k]]...[[/k]]` anchor spans into chunks of at most `max_batch_chars` chars so
/// oversized single paragraphs never overflow provider batch limits, then reassembled via
/// [`ChunkPlan::reassemble`].
pub fn plan_batches(
    blocks: &[TextBlock],
    limits: BatchLimits,
) -> Result<ChunkPlan, TranslateError> {
    plan_batches_with_packing(
        blocks,
        limits,
        limits.max_batch_items.max(1),
        limits.max_batch_chars.max(1),
    )
}

fn plan_batches_with_packing(
    blocks: &[TextBlock],
    hard_limits: BatchLimits,
    soft_max_items: usize,
    soft_max_chars: usize,
) -> Result<ChunkPlan, TranslateError> {
    let mut seen_ids = HashSet::with_capacity(blocks.len());
    for block in blocks {
        if !seen_ids.insert(block.id) {
            return Err(TranslateError::InvalidConfig(
                "duplicate input block id".into(),
            ));
        }
        if block.text.len() > MAX_SINGLE_BLOCK_BYTES {
            return Err(TranslateError::InvalidConfig(
                "single text block exceeds maximum size limit".into(),
            ));
        }
    }

    let hard_max_items = hard_limits.max_batch_items.max(1);
    let hard_max_chars = hard_limits.max_batch_chars.max(1);
    let pack_max_items = soft_max_items.min(hard_max_items).max(1);
    let pack_max_chars = soft_max_chars.min(hard_max_chars).max(1);

    let mut expanded: Vec<TextBlock> = Vec::with_capacity(blocks.len());
    let mut reassembly: Vec<(u32, Vec<u32>)> = Vec::with_capacity(blocks.len());
    let mut reassembly_segments: Vec<(u32, Vec<ReassemblySegment>)> =
        Vec::with_capacity(blocks.len());
    let mut next_synthetic_id: u32 = 0;

    for block in blocks {
        let char_count = block.text.chars().count();
        if char_count <= hard_max_chars {
            let sid = next_synthetic_id;
            next_synthetic_id = next_synthetic_id
                .checked_add(1)
                .ok_or_else(|| TranslateError::InvalidConfig("too many blocks".into()))?;
            expanded.push(TextBlock {
                id: sid,
                text: block.text.clone(),
                anchors: block.anchors.clone(),
            });
            reassembly.push((block.id, vec![sid]));
            reassembly_segments.push((
                block.id,
                vec![ReassemblySegment::Chunk {
                    id: sid,
                    allow_ascii_space_before: false,
                }],
            ));
        } else {
            let pieces =
                split_text_preserving_placeholders(&block.text, &block.anchors, hard_max_chars);
            let mut chunk_ids = Vec::with_capacity(pieces.len());
            let mut segments = Vec::with_capacity(pieces.len());
            for piece in pieces {
                match piece {
                    SplitPiece::Chunk {
                        text,
                        allow_ascii_space_before,
                    } => {
                        let sid = next_synthetic_id;
                        next_synthetic_id = next_synthetic_id.checked_add(1).ok_or_else(|| {
                            TranslateError::InvalidConfig("too many blocks".into())
                        })?;
                        expanded.push(TextBlock {
                            id: sid,
                            text,
                            anchors: Vec::new(),
                        });
                        chunk_ids.push(sid);
                        segments.push(ReassemblySegment::Chunk {
                            id: sid,
                            allow_ascii_space_before,
                        });
                    }
                    SplitPiece::Literal(lit) => {
                        segments.push(ReassemblySegment::Literal(lit));
                    }
                }
            }
            reassembly.push((block.id, chunk_ids));
            reassembly_segments.push((block.id, segments));
        }
    }

    let mut batches = Vec::new();
    let mut current_items: Vec<TextBlock> = Vec::new();
    let mut current_chars: usize = 0;

    for item in expanded {
        let item_chars = item.text.chars().count().max(1);
        if !current_items.is_empty()
            && (current_items.len() >= pack_max_items
                || current_chars + item_chars > pack_max_chars)
        {
            batches.push(PlannedBatch {
                items: std::mem::take(&mut current_items),
            });
            current_chars = 0;
        }
        current_chars += item_chars;
        current_items.push(item);
    }
    if !current_items.is_empty() {
        batches.push(PlannedBatch {
            items: current_items,
        });
    }

    Ok(ChunkPlan {
        batches,
        reassembly,
        reassembly_segments,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SplitPiece {
    Chunk {
        text: String,
        allow_ascii_space_before: bool,
    },
    Literal(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AnchorSpan {
    slot_id: u32,
    start: usize,
    inner_start: usize,
    inner_end: usize,
    end: usize,
}

/// Parse a `[[N]]` or `[[/N]]` placeholder marker at the start of `s`.
/// Returns `(is_close, slot_id, byte_len)`.
fn parse_placeholder_marker(s: &str) -> Option<(bool, u32, usize)> {
    let rest = s.strip_prefix("[[")?;
    let (is_close, digits_part) = match rest.strip_prefix('/') {
        Some(after_slash) => (true, after_slash),
        None => (false, rest),
    };
    let close_idx = digits_part.find("]]")?;
    let num_str = &digits_part[..close_idx];
    if num_str.is_empty() || num_str.len() > 10 || !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let id = num_str.parse::<u32>().ok()?;
    let byte_len = 2 + usize::from(is_close) + close_idx + 2;
    Some((is_close, id, byte_len))
}

/// Find non-overlapping balanced `[[k]]...[[/k]]` spans in `text`.
/// When `anchors` is non-empty, only registered `slot_id`s are treated as anchor spans.
fn find_anchor_spans(text: &str, anchors: &[AnchorSlot]) -> Vec<AnchorSpan> {
    let registered: Option<HashSet<u32>> = if anchors.is_empty() {
        None
    } else {
        Some(anchors.iter().map(|a| a.slot_id).collect())
    };

    let mut spans = Vec::new();
    let mut i = 0;

    while i < text.len() {
        let Some(rel) = text[i..].find("[[") else {
            break;
        };
        let open_pos = i + rel;
        let Some((false, id, open_len)) = parse_placeholder_marker(&text[open_pos..]) else {
            i = open_pos + 2;
            continue;
        };
        if registered.as_ref().is_some_and(|set| !set.contains(&id)) {
            i = open_pos + 2;
            continue;
        }

        let inner_start = open_pos + open_len;
        let mut scan = inner_start;
        let mut matched_close: Option<(usize, usize)> = None;

        while scan < text.len() {
            let Some(inner_rel) = text[scan..].find("[[") else {
                break;
            };
            let pos = scan + inner_rel;
            if let Some((is_close, other_id, len)) = parse_placeholder_marker(&text[pos..]) {
                let is_tracked = registered
                    .as_ref()
                    .is_none_or(|set| set.contains(&other_id));
                if is_tracked {
                    if is_close && other_id == id {
                        matched_close = Some((pos, len));
                        break;
                    }
                    if !is_close {
                        // Encountered another tracked opening marker before closing `id`;
                        // treat the outer open as unbalanced and let the outer loop rescan.
                        break;
                    }
                }
            }
            scan = pos + 2;
        }

        if let Some((close_pos, close_len)) = matched_close {
            let end = close_pos + close_len;
            spans.push(AnchorSpan {
                slot_id: id,
                start: open_pos,
                inner_start,
                inner_end: close_pos,
                end,
            });
            i = end;
        } else {
            i = open_pos + 2;
        }
    }

    spans
}

/// Split an oversized string into chunks of at most `max_chars` Unicode scalar values,
/// respecting registered `[[k]]...[[/k]]` anchor spans so a paired marker is NEVER split across
/// two chunks and candidate sentence/whitespace boundaries NEVER cut inside an anchor span.
///
/// If a single anchor span itself exceeds `max_chars`, uses an explicit, reassemblable controlled
/// degradation: preserves `[[k]]` and `[[/k]]` as literal reassembly boundaries while splitting
/// only the inner link text into plain chunks `<= max_chars` (guaranteeing hard-cap compliance and
/// forward progress).
fn split_text_preserving_placeholders(
    text: &str,
    anchors: &[AnchorSlot],
    max_chars: usize,
) -> Vec<SplitPiece> {
    let max_chars = max_chars.max(1);
    let spans = find_anchor_spans(text, anchors);
    split_with_spans(text, &spans, max_chars)
}

fn split_with_spans(text: &str, spans: &[AnchorSpan], max_chars: usize) -> Vec<SplitPiece> {
    let mut pieces = Vec::new();
    let mut cursor = 0usize;
    let mut next_allow_space = false;

    while cursor < text.len() {
        let remaining = &text[cursor..];
        if remaining.chars().count() <= max_chars {
            if !remaining.is_empty() {
                if remaining.chars().all(|c| c == ' ' || c == '\t') && !pieces.is_empty() {
                    pieces.push(SplitPiece::Literal(remaining.to_string()));
                } else {
                    pieces.push(SplitPiece::Chunk {
                        text: remaining.to_string(),
                        allow_ascii_space_before: next_allow_space,
                    });
                }
            }
            break;
        }

        // Byte offset of the `max_chars`-th Unicode scalar value after `cursor`.
        let hard_byte = remaining
            .char_indices()
            .nth(max_chars)
            .map(|(idx, _)| cursor + idx)
            .unwrap_or(text.len());

        // Check if any anchor span starts at `cursor` and itself exceeds `max_chars`, or crosses
        // `hard_byte` from an earlier start (`cursor < span.start < hard_byte < span.end`).
        let crossing_span = spans
            .iter()
            .copied()
            .find(|s| s.start >= cursor && s.start < hard_byte && hard_byte < s.end);

        if let Some(span) = crossing_span {
            if span.start == cursor {
                // Controlled degradation for an oversized single anchor span:
                // keep `[[k]]` and `[[/k]]` as explicit literal reassembly markers and split
                // the inner text into plain chunks strictly <= `max_chars`.
                pieces.push(SplitPiece::Literal(format!("[[{}]]", span.slot_id)));
                let inner = &text[span.inner_start..span.inner_end];
                if !inner.is_empty() {
                    for inner_piece in split_with_spans(inner, &[], max_chars) {
                        pieces.push(inner_piece);
                    }
                }
                pieces.push(SplitPiece::Literal(format!("[[/{}]]", span.slot_id)));
                cursor = span.end;
                next_allow_space = false;
                continue;
            }
        }

        // Clamp upper bound to before any crossing span so we never tear `[[k]]...[[/k]]`
        // or leave a stray `[` at the window edge.
        let safe_end = match crossing_span {
            Some(span) => span.start,
            None => hard_byte,
        };

        let split_at = find_best_break_avoiding_spans(text, cursor, safe_end, spans)
            .unwrap_or(safe_end);
        let split_at = if split_at <= cursor {
            // Guarantee strict forward progress even on pathological limits.
            remaining
                .char_indices()
                .nth(1)
                .map(|(idx, _)| cursor + idx)
                .unwrap_or(text.len())
        } else {
            split_at
        };

        let head = &text[cursor..split_at];
        pieces.push(SplitPiece::Chunk {
            text: head.to_string(),
            allow_ascii_space_before: next_allow_space,
        });
        cursor = split_at;

        // Allow ASCII space restoration on reassembly ONLY when the original split boundary had
        // whitespace (so hard mid-word splits like `"c"` + `"d"` never gain a bogus space).
        let head_ends_ws = head.chars().last().is_some_and(char::is_whitespace);
        let tail_starts_ws = text[cursor..].chars().next().is_some_and(char::is_whitespace);
        next_allow_space = head_ends_ws || tail_starts_ws;

        // Only skip redundant spaces/tabs when `head` already ends in whitespace, so spaces
        // following punctuation or `[[/k]]` are never eaten across chunks.
        if head_ends_ws {
            while cursor < text.len() {
                let next_ch = text[cursor..].chars().next();
                if matches!(next_ch, Some(' ' | '\t')) {
                    cursor += 1;
                } else {
                    break;
                }
            }
        }
    }

    pieces
}

fn is_inside_any_span(offset: usize, spans: &[AnchorSpan]) -> bool {
    spans.iter().any(|s| s.start < offset && offset < s.end)
}

fn find_best_break_avoiding_spans(
    text: &str,
    cursor: usize,
    safe_end: usize,
    spans: &[AnchorSpan],
) -> Option<usize> {
    if safe_end <= cursor {
        return None;
    }
    let slice = &text[cursor..safe_end];
    let total_chars = slice.chars().count();
    let min_keep_chars = total_chars / 3;

    // Precompute char counts for safe backward checks without cutting inside any anchor span.
    // 1. Prefer newline outside anchor spans.
    let mut char_pos = total_chars;
    for (rel_idx, ch) in slice.char_indices().rev() {
        let abs_after = cursor + rel_idx + ch.len_utf8();
        if char_pos < min_keep_chars {
            break;
        }
        if ch == '\n' && !is_inside_any_span(abs_after, spans) {
            return Some(abs_after);
        }
        char_pos -= 1;
    }

    // 2. Prefer sentence-ending punctuation outside anchor spans.
    let mut char_pos = total_chars;
    for (rel_idx, ch) in slice.char_indices().rev() {
        let abs_after = cursor + rel_idx + ch.len_utf8();
        if char_pos < min_keep_chars {
            break;
        }
        if matches!(ch, '.' | '!' | '?' | '。' | '！' | '？' | ';' | '；')
            && !is_inside_any_span(abs_after, spans)
        {
            return Some(abs_after);
        }
        char_pos -= 1;
    }

    // 3. Prefer whitespace outside anchor spans.
    let mut char_pos = total_chars;
    for (rel_idx, ch) in slice.char_indices().rev() {
        let abs_after = cursor + rel_idx + ch.len_utf8();
        if char_pos < min_keep_chars {
            break;
        }
        if ch.is_whitespace() && !is_inside_any_span(abs_after, spans) {
            return Some(abs_after);
        }
        char_pos -= 1;
    }

    // 4. Prefer a clean anchor span end boundary if `safe_end` would otherwise split a trailing
    //    non-whitespace token right after an anchor (e.g. `[[1]]link[[/1]]tail` -> `[[1]]link[[/1]]` + `tail`).
    for span in spans.iter().rev() {
        if span.end > cursor && span.end < safe_end {
            let kept_chars = text[cursor..span.end].chars().count();
            if kept_chars >= min_keep_chars {
                return Some(span.end);
            }
        }
    }

    None
}

/// Strictly validate translated batch outputs against expected input blocks:
/// - Exact count match
/// - Unique and complete ID set (no duplicates, no missing, no unknown IDs)
/// - Per-item byte expansion cap
///
/// Returns items ordered identically to `expected`.
pub fn validate_batch_response(
    expected: &[TextBlock],
    returned: &[TranslatedBlock],
    max_expansion_ratio: usize,
) -> Result<Vec<TranslatedBlock>, TranslateError> {
    if returned.len() != expected.len() {
        return Err(TranslateError::InvalidResponse(format!(
            "item count mismatch (expected {}, got {})",
            expected.len(),
            returned.len()
        )));
    }

    let expected_map: HashMap<u32, &TextBlock> = expected.iter().map(|b| (b.id, b)).collect();
    let mut returned_map: HashMap<u32, &str> = HashMap::with_capacity(returned.len());

    for item in returned {
        let Some(source) = expected_map.get(&item.id) else {
            return Err(TranslateError::InvalidResponse(
                "response contained unknown item id".into(),
            ));
        };
        if returned_map.insert(item.id, item.text.as_str()).is_some() {
            return Err(TranslateError::InvalidResponse(
                "response contained duplicate item id".into(),
            ));
        }
        let max_bytes = source
            .text
            .len()
            .saturating_mul(max_expansion_ratio.max(1))
            .max(MIN_TRANSLATED_ITEM_BYTES);
        if item.text.len() > max_bytes {
            return Err(TranslateError::InvalidResponse(
                "translated item exceeded expansion ratio cap".into(),
            ));
        }
    }

    let mut ordered = Vec::with_capacity(expected.len());
    for source in expected {
        let Some(text) = returned_map.get(&source.id) else {
            return Err(TranslateError::InvalidResponse(
                "response missing expected item id".into(),
            ));
        };
        ordered.push(TranslatedBlock {
            id: source.id,
            text: (*text).to_string(),
        });
    }

    Ok(ordered)
}
