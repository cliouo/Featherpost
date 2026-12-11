//! Featherpost pure-Rust email translation core engine.
//!
//! Deliberately has ZERO dependency on Tauri or `maild-ui` so both the desktop UI shell and
//! PR 3's HTML/plain-text rewriter can consume it cleanly without circular dependencies.
//!
//! Modules:
//! - [`types`]: Pure-Rust ordered block/slot/batch DTOs, negotiated batch limits, response
//!   validator, Cordis [`TranslationProvider`] trait, and [`TranslationRegistry`] service.
//! - [`endpoint`]: Strict endpoint validation, normalization, transport classification, and
//!   service identity binding.
//! - [`config`]: No-follow `0600` (Unix) / user-private protected DACL (Windows) fail-closed
//!   [`TranslationConfigStore`] with credential-to-normalized-endpoint binding.
//! - [`openai`]: Built-in [`OpenAiCompatibleProvider`] routing through `maild-proxy`
//!   (`ProxyPurpose::Translation`) with first-snapshot guard, DNS pinning, redirect blocking,
//!   hard response/deadline caps, and narrow 400 `response_format` fallback.
//! - [`cache`]: Standalone content-addressed persistent SQLite [`TranslationCache`] with
//!   `clear_epoch` write-back guard and serialized out-of-transaction `VACUUM`.
//! - [`detect`]: Zero-dependency `<1ms` lightweight email language detector.
//! - [`engine`]: Multi-batch [`TranslationEngine`] orchestrating registry + cache atomically.

pub mod cache;
pub mod config;
pub mod detect;
pub mod endpoint;
pub mod engine;
pub mod error;
pub mod fs_security;
pub mod html_blocks;
pub mod openai;
pub mod plain_text;
pub mod types;

pub use cache::{
    CacheClearReport, CacheConfig, CacheKeyInput, CacheStats, CacheWriteInput, CacheWriteOutcome,
    CachedTranslation, PhysicalReclaimResult, TranslationCache, CACHE_DB_SCHEMA_VERSION,
    CACHE_SCHEMA_VERSION, DEFAULT_CACHE_MAX_ENTRIES, DEFAULT_CACHE_MAX_LOGICAL_BYTES,
    DEFAULT_CACHE_TTL_DAYS, READ_TOUCH_THROTTLE_MS, TRANSLATION_CACHE_FILE,
};
pub use config::{
    OpenAiConfigUpdate, OpenAiConfigView, ResolvedOpenAiConfig, StoredOpenAiConfig,
    TranslationConfigStore, TranslationPreference, TranslationPreferenceUpdate,
    TranslationPreferenceView, CONFIG_FORMAT_VERSION, MAX_CONFIG_BYTES,
    TRANSLATION_PREFERENCE_FILE,
};
pub use detect::{
    detect_language, normalize_lang_tag, DetectedLanguage, DetectionResult, MAX_SAMPLE_CHARS,
    MIN_EFFECTIVE_CHARS,
};
pub use endpoint::{
    is_public_ip, EndpointTransport, NormalizedServiceIdentity, MAX_BASE_URL_BYTES,
};
pub use engine::{
    TranslateDocumentRequest, TranslateDocumentResult, TranslationEngine,
    CHUNKER_AND_PLACEHOLDER_VERSION, DEFAULT_BATCH_ACTIVE_BUDGET, DEFAULT_NO_PROGRESS_WATCHDOG,
    DEFAULT_WHOLE_EMAIL_BACKSTOP, PROMPT_VERSION,
};
pub use error::{sanitize_http_status, sanitize_reqwest_error, TranslateError};
pub use html_blocks::{
    decode_html_entities, escape_html_text_with_br, extract_html_blocks, render_html_translation,
    ExtractedHtmlBlocks, RenderedHtmlTranslation, TRUSTED_TR_ATTR, TRUSTED_TR_VALUE,
};
#[cfg(any(test, debug_assertions))]
pub use openai::TestDnsLookupFn;
pub use openai::{
    parse_retry_after, parse_retry_after_at, shared_endpoint_scheduler, EndpointScheduler,
    EndpointSchedulerSnapshot, OpenAiCompatibleProvider, OpenAiHttpLimits, ProxySnapshotOutcome,
    BUILTIN_LOCAL_MAX_CONCURRENCY, BUILTIN_OPENAI_BATCH_LIMITS,
    BUILTIN_PUBLIC_INITIAL_CONCURRENCY, BUILTIN_PUBLIC_MAX_CONCURRENCY, DEFAULT_CONNECT_TIMEOUT,
    DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_PROBE_DEADLINE, DEFAULT_TOTAL_DEADLINE,
    MAX_BATCH_RATE_LIMIT_RETRIES, MAX_JOB_RATE_LIMIT_RETRIES,
};
pub use plain_text::{
    extract_plain_text, render_plain_text, ExtractedPlainText, PlainTextBlockView,
    RenderedPlainText,
};
pub use types::{
    compute_builtin_soft_limits, plan_batches, plan_batches_for_builtin, validate_batch_response,
    AnchorSlot, BatchExecutionContext, BatchLimits, ChunkPlan, ContentKind, DisplayMode,
    PlannedBatch, ProbeResult, ProbeStage, ProviderCapabilities, ProviderKind, ProviderMetadata,
    TextBlock, TranslatedBlock, TranslationBatchRequest, TranslationBatchResponse,
    TranslationProvider, TranslationRegistry, BUILTIN_LONG_SOFT_BATCH_CHARS,
    BUILTIN_LONG_SOFT_BATCH_ITEMS, BUILTIN_NORMAL_EMAIL_MAX_BLOCKS,
    BUILTIN_NORMAL_EMAIL_MAX_CHARS, BUILTIN_NORMAL_SOFT_BATCH_CHARS,
    BUILTIN_NORMAL_SOFT_BATCH_ITEMS, BUILTIN_OPENAI_PROVIDER_ID, BUILTIN_PROVIDER_PREFIX,
    BUILTIN_SHORT_EMAIL_MAX_CHARS, DEFAULT_MAX_EXPANSION_RATIO, HOST_DEFAULT_BATCH_LIMITS,
    HOST_MAX_BATCH_LIMITS, MAX_SINGLE_BLOCK_BYTES, MIN_TRANSLATED_ITEM_BYTES,
};
