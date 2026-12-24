//! 文档存储与资源通道（ADR-0033 决策 4）：令牌绑一封信，协议处理器只认令牌。
//!
//! 这里没有 Tauri 事件循环，只有纯数据结构与纯函数（路由解析、导航裁决、响应构造），
//! 好让「一份文档拿不到别的信的字节」与「除了自己的 URL 什么导航都不放行」在单测里钉死。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use tauri::http::{header, Response, StatusCode};
use tauri::Url;

use crate::html::{Link, LINK_PATH, REMOTE_PATH};

/// 文档与 part 走的自定义协议名（`brand.toml` 的 `uri_scheme`；须与 `tauri.conf.json` CSP 的
/// `frame-src` 一致）。
pub const SCHEME: &str = maild_brand::URI_SCHEME;
/// 同时保留的文档上限（LRU）。切信不再主动释放旧令牌，由本表作为有界暖缓存。
pub const MAX_DOCUMENTS: usize = 8;
/// 单份文档内 `/part/` 字节缓存上限（4 MiB）；单附件超 2 MiB 不进内存缓存。
pub const MAX_DOCUMENT_PART_CACHE_BYTES: usize = 4 * 1024 * 1024;
const MAX_SINGLE_CACHED_PART_BYTES: usize = 2 * 1024 * 1024;
/// `Route::Remote` 与 `Route::Part` 共享的并发抓取上限。
pub const MAX_CONCURRENT_RESOURCE_FETCHES: usize = 8;
/// `Route::Remote` 与 `Route::Part` 共享的在途字节总预算（32 MiB）。
pub const MAX_INFLIGHT_RESOURCE_BYTES: usize = 32 * 1024 * 1024;

/// 轻量协作式取消令牌（无外部 crate 依赖），绑定到单份文档的生命周期。
#[derive(Clone, Debug)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    pub fn cancel(&self) {
        if !self.cancelled.swap(true, Ordering::SeqCst) {
            self.notify.notify_waiters();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

/// 资源抓取并发与在途字节预算错误。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceBudgetError {
    Cancelled,
    ByteBudgetExceeded,
    Closed,
}

/// `Route::Remote` 与 `Route::Part` 共享的并发信号量与总在途字节预算。
#[derive(Debug)]
pub struct ResourceBudget {
    semaphore: Arc<tokio::sync::Semaphore>,
    inflight_bytes: Arc<AtomicUsize>,
    max_bytes: usize,
}

impl Default for ResourceBudget {
    fn default() -> Self {
        Self::new()
    }
}

impl ResourceBudget {
    pub fn new() -> Self {
        Self::with_limits(MAX_CONCURRENT_RESOURCE_FETCHES, MAX_INFLIGHT_RESOURCE_BYTES)
    }

    pub fn with_limits(max_concurrent: usize, max_bytes: usize) -> Self {
        Self {
            semaphore: Arc::new(tokio::sync::Semaphore::new(max_concurrent.max(1))),
            inflight_bytes: Arc::new(AtomicUsize::new(0)),
            max_bytes,
        }
    }

    pub async fn acquire_slot(
        &self,
        cancel: Option<&CancelToken>,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, ResourceBudgetError> {
        if let Some(token) = cancel {
            if token.is_cancelled() {
                return Err(ResourceBudgetError::Cancelled);
            }
            tokio::select! {
                biased;
                () = token.cancelled() => Err(ResourceBudgetError::Cancelled),
                permit = Arc::clone(&self.semaphore).acquire_owned() => {
                    permit.map_err(|_| ResourceBudgetError::Closed)
                }
            }
        } else {
            Arc::clone(&self.semaphore)
                .acquire_owned()
                .await
                .map_err(|_| ResourceBudgetError::Closed)
        }
    }

    pub fn reserve_bytes(&self, initial: usize) -> Result<InFlightBytesGuard, ResourceBudgetError> {
        let mut guard = InFlightBytesGuard {
            inflight_bytes: Arc::clone(&self.inflight_bytes),
            max_bytes: self.max_bytes,
            reserved: 0,
        };
        if initial > 0 {
            guard.try_grow(initial)?;
        }
        Ok(guard)
    }

    pub fn inflight_bytes(&self) -> usize {
        self.inflight_bytes.load(Ordering::SeqCst)
    }

    pub fn available_permits(&self) -> usize {
        self.semaphore.available_permits()
    }
}

/// RAII 在途字节预留守卫；丢弃时自动归还全部已预留字节。
#[derive(Debug)]
pub struct InFlightBytesGuard {
    inflight_bytes: Arc<AtomicUsize>,
    max_bytes: usize,
    reserved: usize,
}

impl InFlightBytesGuard {
    pub fn try_grow(&mut self, additional: usize) -> Result<(), ResourceBudgetError> {
        if additional == 0 {
            return Ok(());
        }
        let mut current = self.inflight_bytes.load(Ordering::SeqCst);
        loop {
            let next = current
                .checked_add(additional)
                .ok_or(ResourceBudgetError::ByteBudgetExceeded)?;
            if next > self.max_bytes {
                return Err(ResourceBudgetError::ByteBudgetExceeded);
            }
            match self.inflight_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    self.reserved += additional;
                    return Ok(());
                }
                Err(actual) => current = actual,
            }
        }
    }

    pub fn reserved(&self) -> usize {
        self.reserved
    }
}

impl Drop for InFlightBytesGuard {
    fn drop(&mut self) {
        if self.reserved > 0 {
            self.inflight_bytes
                .fetch_sub(self.reserved, Ordering::SeqCst);
        }
    }
}

/// 文档展示视图（原文 / 双语对照 / 仅译文）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TranslateView {
    Original,
    Bilingual,
    Translated,
}

/// 解析后的 `/doc/<token>?...` 查询参数（同时作为单视图暗黑缓存的精确 key `(view, rev, dark)`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DocQuery {
    pub view: TranslateView,
    pub rev: Option<u64>,
    pub dark: bool,
}

/// `/doc/<token>?...` 查询参数解析错误（所有非法/重复/缺 rev 均 fail-closed 返回 404）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocQueryError {
    DuplicateKey,
    InvalidTranslateValue,
    InvalidRev,
    MissingRev,
    UnexpectedRev,
    InvalidAppearanceValue,
}

/// 严格解析 `/doc/<token>` 查询参数：
/// - 重复的 `translate` / `rev` / `appearance` 键一律拒绝；
/// - `translate=bilingual|translated` 必须同时带合法 `rev >= 1`；
/// - 未带 `translate` 时不得携带 `rev`；
/// - `appearance` 仅接受 `light` 或 `dark`。
pub fn parse_doc_query(query: Option<&str>) -> Result<DocQuery, DocQueryError> {
    let Some(raw_query) = query.filter(|q| !q.is_empty()) else {
        return Ok(DocQuery {
            view: TranslateView::Original,
            rev: None,
            dark: false,
        });
    };

    let mut view: Option<TranslateView> = None;
    let mut rev: Option<u64> = None;
    let mut dark: Option<bool> = None;

    for pair in raw_query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, val) = pair.split_once('=').unwrap_or((pair, ""));
        match key {
            "translate" => {
                if view.is_some() {
                    return Err(DocQueryError::DuplicateKey);
                }
                view = Some(match val {
                    "bilingual" => TranslateView::Bilingual,
                    "translated" => TranslateView::Translated,
                    _ => return Err(DocQueryError::InvalidTranslateValue),
                });
            }
            "rev" => {
                if rev.is_some() {
                    return Err(DocQueryError::DuplicateKey);
                }
                if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(DocQueryError::InvalidRev);
                }
                let parsed = val.parse::<u64>().map_err(|_| DocQueryError::InvalidRev)?;
                if parsed == 0 {
                    return Err(DocQueryError::InvalidRev);
                }
                rev = Some(parsed);
            }
            "appearance" => {
                if dark.is_some() {
                    return Err(DocQueryError::DuplicateKey);
                }
                dark = Some(match val {
                    "dark" => true,
                    "light" => false,
                    _ => return Err(DocQueryError::InvalidAppearanceValue),
                });
            }
            _ => {}
        }
    }

    let resolved_view = view.unwrap_or(TranslateView::Original);
    match resolved_view {
        TranslateView::Original => {
            if rev.is_some() {
                return Err(DocQueryError::UnexpectedRev);
            }
        }
        TranslateView::Bilingual | TranslateView::Translated => {
            if rev.is_none() {
                return Err(DocQueryError::MissingRev);
            }
        }
    }

    Ok(DocQuery {
        view: resolved_view,
        rev,
        dark: dark.unwrap_or(false),
    })
}

/// 协议基址按平台不同（Tauri：macOS/Linux `scheme://localhost`，Windows `http://scheme.localhost`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtocolBase {
    /// 文档与 part URL 的前缀，不带尾斜杠。
    pub url_prefix: String,
    /// 写进 CSP `img-src` 的来源表达式。
    pub csp_source: String,
}

impl ProtocolBase {
    pub fn for_platform() -> Self {
        if cfg!(windows) {
            Self::windows()
        } else {
            Self::unix()
        }
    }

    /// macOS / Linux 自定义 scheme 基址。
    pub fn unix() -> Self {
        Self {
            url_prefix: format!("{SCHEME}://localhost"),
            csp_source: format!("{SCHEME}:"),
        }
    }

    /// Windows WebView2 HTTP 形式基址。
    pub fn windows() -> Self {
        Self {
            url_prefix: format!("http://{SCHEME}.localhost"),
            csp_source: format!("http://{SCHEME}.localhost"),
        }
    }

    pub fn doc_url(&self, token: &str) -> String {
        format!("{}/doc/{token}", self.url_prefix)
    }

    /// 本文档已改写的惰性链接前缀（`<url_prefix>/link/<token>/`）。
    pub fn link_prefix(&self, token: &str) -> String {
        format!("{}/{LINK_PATH}/{token}/", self.url_prefix)
    }

    /// 跨平台生成带视图/修订号/外观参数的文档 URL。
    pub fn translated_doc_url(
        &self,
        token: &str,
        view: TranslateView,
        rev: u64,
        dark: bool,
    ) -> String {
        let base = self.doc_url(token);
        let mut params = Vec::new();
        match view {
            TranslateView::Original => {}
            TranslateView::Bilingual => {
                params.push("translate=bilingual".to_string());
                params.push(format!("rev={rev}"));
            }
            TranslateView::Translated => {
                params.push("translate=translated".to_string());
                params.push(format!("rev={rev}"));
            }
        }
        if dark {
            params.push("appearance=dark".to_string());
        }
        if params.is_empty() {
            base
        } else {
            format!("{base}?{}", params.join("&"))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentIdentity {
    pub account: String,
    pub folder: String,
    pub uid: String,
}

/// 绑定在某份隔离文档上的已提交译文快照。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentTranslation {
    pub rev: u64,
    pub job_id: String,
    pub provider_id: String,
    pub provider_generation: u64,
    pub source_lang: String,
    pub target_lang: String,
    pub translated_subject: Option<String>,
    pub bilingual_html: String,
    pub translated_html: String,
}

/// 某份文档当前在途的翻译任务句柄，用于释放/淘汰/换 token 时立即取消。
#[derive(Clone, Debug)]
pub struct ActiveDocJob {
    pub job_id: String,
    pub cancel_flag: Arc<AtomicBool>,
    pub cancel_notify: Arc<tokio::sync::Notify>,
}

/// 文档准备时的摘要统计与内容指纹（供暖 LRU 命中时直接返回精确的 `UiDocument`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DocumentMeta {
    pub truncated: bool,
    pub remote_refs: usize,
    pub cid_resolved: usize,
    pub cid_missing: usize,
    pub dropped_refs: usize,
    pub fingerprint: u64,
}

#[derive(Default, Debug)]
struct PartCache {
    entries: HashMap<u32, (String, Arc<Vec<u8>>)>,
    order: Vec<u32>,
    total_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct RenderViewKey {
    view: TranslateView,
    rev: Option<u64>,
}

#[derive(Clone, Debug)]
struct RenderedViewEntry {
    view_key: RenderViewKey,
    light: Option<Arc<Vec<u8>>>,
    dark: Option<Arc<Vec<u8>>>,
    last_key: DocQuery,
}

type RenderedViewCache = Arc<Mutex<Option<RenderedViewEntry>>>;

/// 单份文档的运行时缓存与取消状态：
/// - `rendered_cache`：严格按当前活跃 `(view, rev)` 缓存轻色与暗黑变体，切换主题瞬间命中，
///   切换视图/修订号即淘汰旧视图以封顶内存；
/// - `text_sample`：`html::prepare` 单遍提取的有界可见正文样本（供语言检测直接复用，零重复解析）；
/// - `part_cache`：有界 `/part/` 字节缓存（≤ 4 MiB / 文档）；
/// - `cancel_token`：文档淘汰、释放或 WebContent 崩溃时立即取消全部在途远程图片/附件抓取。
#[derive(Clone, Debug)]
pub struct DocumentRuntime {
    pub meta: DocumentMeta,
    pub cancel_token: CancelToken,
    text_sample: Option<String>,
    rendered_cache: RenderedViewCache,
    render_cache_hits: Arc<AtomicU64>,
    part_cache: Arc<Mutex<PartCache>>,
}

impl Default for DocumentRuntime {
    fn default() -> Self {
        Self::with_meta(DocumentMeta::default())
    }
}

impl DocumentRuntime {
    pub fn with_meta(meta: DocumentMeta) -> Self {
        Self::with_meta_and_text_sample(meta, None)
    }

    pub fn with_meta_and_text_sample(meta: DocumentMeta, text_sample: Option<String>) -> Self {
        Self {
            meta,
            cancel_token: CancelToken::new(),
            text_sample,
            rendered_cache: Arc::new(Mutex::new(None)),
            render_cache_hits: Arc::new(AtomicU64::new(0)),
            part_cache: Arc::new(Mutex::new(PartCache::default())),
        }
    }
}

/// 一份准备好的文档。`html` 已重写；`parts` 是本封可经 part 通道取回的 `part_index → mime`；
/// `remote_urls` 是 `allow_remote = true` 时经 `/remote/<token>/<idx>` 通道抓取的远程图片白名单表。
#[derive(Clone, Debug)]
pub struct Document {
    pub identity: DocumentIdentity,
    pub subject: String,
    pub html: String,
    pub csp: String,
    pub links: Vec<Link>,
    pub parts: HashMap<u32, String>,
    pub remote_urls: Vec<String>,
    pub allow_remote: bool,
    pub translation: Arc<RwLock<Option<DocumentTranslation>>>,
    pub translation_rev: Arc<AtomicU64>,
    pub active_job: Arc<Mutex<Option<ActiveDocJob>>>,
    pub runtime: DocumentRuntime,
}

impl Document {
    pub fn cancel_token(&self) -> CancelToken {
        self.runtime.cancel_token.clone()
    }

    /// 返回 `html::prepare` 阶段单遍提取的有界可见正文样本（若文档由 `prepare` 构建）。
    pub fn text_sample(&self) -> Option<&str> {
        self.runtime.text_sample.as_deref()
    }

    /// 取消本份文档的全部在途工作（远程图片/part 抓取 + 翻译任务）。
    pub fn cancel_all(&self) -> Option<String> {
        self.runtime.cancel_token.cancel();
        self.cancel_active_translation()
    }

    fn try_get_cached_rendered(&self, key: DocQuery) -> Option<Arc<Vec<u8>>> {
        let view_key = RenderViewKey {
            view: key.view,
            rev: key.rev,
        };
        let mut guard = self
            .runtime
            .rendered_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = guard.as_mut()?;
        if entry.view_key != view_key {
            return None;
        }
        let slot = if key.dark {
            entry.dark.as_ref()
        } else {
            entry.light.as_ref()
        };
        let hit = slot.map(Arc::clone)?;
        entry.last_key = key;
        self.runtime.render_cache_hits.fetch_add(1, Ordering::SeqCst);
        Some(hit)
    }

    fn store_cached_rendered(&self, key: DocQuery, bytes: Arc<Vec<u8>>) {
        let view_key = RenderViewKey {
            view: key.view,
            rev: key.rev,
        };
        let mut guard = self
            .runtime
            .rendered_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.as_mut() {
            Some(entry) if entry.view_key == view_key => {
                if key.dark {
                    entry.dark = Some(bytes);
                } else {
                    entry.light = Some(bytes);
                }
                entry.last_key = key;
            }
            _ => {
                *guard = Some(RenderedViewEntry {
                    view_key,
                    light: (!key.dark).then_some(Arc::clone(&bytes)),
                    dark: key.dark.then_some(bytes),
                    last_key: key,
                });
            }
        }
    }

    /// 按严格 `(view, rev, dark)` key 读取或生成当前视图字节；
    /// 同一 `(view, rev)` 下分别缓存轻色与暗黑变体，切回另一外观瞬间命中；切视图即淘汰旧视图。
    pub fn rendered_html_bytes(&self, key: DocQuery, raw_html: &str) -> Arc<Vec<u8>> {
        if let Some(hit) = self.try_get_cached_rendered(key) {
            return hit;
        }
        let bytes = Arc::new(if key.dark {
            crate::html::dark_reading_html(raw_html).into_bytes()
        } else {
            raw_html.as_bytes().to_vec()
        });
        self.store_cached_rendered(key, Arc::clone(&bytes));
        bytes
    }

    /// 异步版 [`Self::rendered_html_bytes`]：深色阅读重写（`dark_reading_html`）固定卸载到
    /// `tokio::task::spawn_blocking`，防止大型 HTML 邮件（如 500 KB）阻塞 Tokio 异步工作线程；
    /// 若阻塞任务失败则安全回落到已净化的 `raw_html`（绝不回落未净化原文）。
    pub async fn rendered_html_bytes_async(
        &self,
        key: DocQuery,
        raw_html: String,
    ) -> Arc<Vec<u8>> {
        if let Some(hit) = self.try_get_cached_rendered(key) {
            return hit;
        }
        let bytes = if key.dark {
            let fallback = raw_html.clone();
            let adapted = tokio::task::spawn_blocking(move || {
                crate::html::dark_reading_html(&raw_html)
            })
            .await
            .unwrap_or(fallback);
            Arc::new(adapted.into_bytes())
        } else {
            Arc::new(raw_html.into_bytes())
        };
        let rev_still_current = match key.view {
            TranslateView::Original => true,
            TranslateView::Bilingual | TranslateView::Translated => self
                .current_translation()
                .is_some_and(|snapshot| Some(snapshot.rev) == key.rev),
        };
        if rev_still_current {
            self.store_cached_rendered(key, Arc::clone(&bytes));
        }
        bytes
    }

    /// 返回当前缓存最近命中的渲染视图 key（诊断与单测断言用）。
    pub fn cached_render_key(&self) -> Option<DocQuery> {
        self.runtime
            .rendered_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|entry| entry.last_key)
    }

    /// 当前文档缓存的活跃 `(view, rev)` 视图数（始终为 0 或 1）。
    pub fn cached_render_count(&self) -> usize {
        usize::from(self.cached_render_key().is_some())
    }

    /// 渲染缓存命中次数（测试与指标用）。
    pub fn render_cache_hits(&self) -> u64 {
        self.runtime.render_cache_hits.load(Ordering::SeqCst)
    }

    /// 从文档内有界 `/part/` 缓存读取附件字节。
    pub fn get_cached_part(&self, part_index: u32) -> Option<(String, Arc<Vec<u8>>)> {
        let guard = self
            .runtime
            .part_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .entries
            .get(&part_index)
            .map(|(mime, bytes)| (mime.clone(), Arc::clone(bytes)))
    }

    /// 将 `/part/` 字节写入文档内有界缓存（单附件 ≤ 2 MiB，总上限 ≤ 4 MiB）。
    pub fn cache_part(&self, part_index: u32, mime: String, bytes: Arc<Vec<u8>>) {
        let len = bytes.len();
        if len > MAX_SINGLE_CACHED_PART_BYTES {
            return;
        }
        let mut guard = self
            .runtime
            .part_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, prev)) = guard.entries.remove(&part_index) {
            guard.total_bytes = guard.total_bytes.saturating_sub(prev.len());
            guard.order.retain(|&idx| idx != part_index);
        }
        while guard.total_bytes.saturating_add(len) > MAX_DOCUMENT_PART_CACHE_BYTES {
            let Some(oldest) = guard.order.first().copied() else {
                break;
            };
            guard.order.remove(0);
            if let Some((_, removed)) = guard.entries.remove(&oldest) {
                guard.total_bytes = guard.total_bytes.saturating_sub(removed.len());
            }
        }
        if guard.total_bytes.saturating_add(len) <= MAX_DOCUMENT_PART_CACHE_BYTES {
            guard.entries.insert(part_index, (mime, bytes));
            guard.order.push(part_index);
            guard.total_bytes += len;
        }
    }
    /// 登记本份文档的新翻译任务；若已有旧在途任务则先立即取消它。
    pub fn begin_translation_job(
        &self,
        job_id: String,
    ) -> (Arc<AtomicBool>, Arc<tokio::sync::Notify>, Option<String>) {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_notify = Arc::new(tokio::sync::Notify::new());
        let mut guard = self
            .active_job
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let replaced_job_id = guard.take().map(|prev| {
            prev.cancel_flag.store(true, Ordering::SeqCst);
            prev.cancel_notify.notify_waiters();
            prev.job_id
        });
        *guard = Some(ActiveDocJob {
            job_id,
            cancel_flag: Arc::clone(&cancel_flag),
            cancel_notify: Arc::clone(&cancel_notify),
        });
        (cancel_flag, cancel_notify, replaced_job_id)
    }

    /// 立即取消本份文档的在途翻译任务（文档释放、LRU 淘汰或手动取消时调用）。
    pub fn cancel_active_translation(&self) -> Option<String> {
        let mut guard = self
            .active_job
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.take().map(|active| {
            active.cancel_flag.store(true, Ordering::SeqCst);
            active.cancel_notify.notify_waiters();
            active.job_id
        })
    }

    /// 若在途任务仍为 `job_id`，则清除占位（失败或取消清理用）。
    pub fn clear_active_job_if(&self, job_id: &str) {
        let mut guard = self
            .active_job
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.as_ref().is_some_and(|j| j.job_id == job_id) {
            *guard = None;
        }
    }

    /// 校验 `job_id` 仍为当前活跃且未取消任务后，原子递增 `rev` 并提交译文快照。
    #[allow(clippy::too_many_arguments)]
    pub fn commit_translation(
        &self,
        job_id: &str,
        provider_id: String,
        provider_generation: u64,
        source_lang: String,
        target_lang: String,
        translated_subject: Option<String>,
        bilingual_html: String,
        translated_html: String,
    ) -> Option<u64> {
        let mut active_guard = self
            .active_job
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let matches_active = active_guard
            .as_ref()
            .is_some_and(|j| j.job_id == job_id && !j.cancel_flag.load(Ordering::SeqCst));
        if !matches_active {
            return None;
        }
        let rev = self.translation_rev.fetch_add(1, Ordering::SeqCst) + 1;
        let snapshot = DocumentTranslation {
            rev,
            job_id: job_id.to_string(),
            provider_id,
            provider_generation,
            source_lang,
            target_lang,
            translated_subject,
            bilingual_html,
            translated_html,
        };
        let mut tr_guard = self
            .translation
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *tr_guard = Some(snapshot);
        *active_guard = None;
        *self
            .runtime
            .rendered_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Some(rev)
    }

    pub fn current_translation(&self) -> Option<DocumentTranslation> {
        self.translation
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[derive(Default)]
struct Inner {
    /// 旧 → 新。
    docs: Vec<(String, Arc<Document>)>,
}

/// 进程内文档表。令牌是 128 位随机数的十六进制。
#[derive(Default)]
pub struct DocumentStore {
    inner: Mutex<Inner>,
}

impl DocumentStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// 令牌由调用方先用 [`new_token`] 生成——文档里的 `cid:`/链接 URL 在插入前就要带上它。
    /// 若同令牌被替换或触发 LRU 淘汰，自动取消被移除文档的在途翻译任务。
    pub fn insert(&self, token: String, document: Document) {
        let _ = self.insert_with_evicted(token, document);
    }

    /// 同 [`Self::insert`]，并返回因替换或 LRU 淘汰而被取消的在途翻译 `job_id` 列表。
    pub fn insert_with_evicted(&self, token: String, document: Document) -> Vec<String> {
        let mut evicted_docs = Vec::new();
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut idx = 0;
            while idx < inner.docs.len() {
                if inner.docs[idx].0 == token {
                    evicted_docs.push(inner.docs.remove(idx).1);
                } else {
                    idx += 1;
                }
            }
            inner.docs.push((token, Arc::new(document)));
            while inner.docs.len() > MAX_DOCUMENTS {
                evicted_docs.push(inner.docs.remove(0).1);
            }
        }
        evicted_docs
            .into_iter()
            .filter_map(|doc| doc.cancel_all())
            .collect()
    }

    pub fn get(&self, token: &str) -> Option<Arc<Document>> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pos = inner
            .docs
            .iter()
            .position(|(candidate, _)| candidate == token)?;
        let entry = inner.docs.remove(pos);
        let doc = Arc::clone(&entry.1);
        inner.docs.push(entry);
        Some(doc)
    }

    /// 按 `(identity, allow_remote)` 命中暖 LRU 文档并提升到最近使用端。
    /// 若提供了 `expected_fingerprint`，仅当内容指纹一致时命中。
    pub fn find_by_identity_and_policy(
        &self,
        identity: &DocumentIdentity,
        allow_remote: bool,
        expected_fingerprint: Option<u64>,
    ) -> Option<(String, Arc<Document>)> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pos = inner.docs.iter().rposition(|(_, doc)| {
            doc.identity == *identity
                && doc.allow_remote == allow_remote
                && expected_fingerprint.is_none_or(|fp| doc.runtime.meta.fingerprint == fp)
        })?;
        let entry = inner.docs.remove(pos);
        let result = (entry.0.clone(), Arc::clone(&entry.1));
        inner.docs.push(entry);
        Some(result)
    }

    /// 移除指定邮件身份对应的所有旧令牌（例如切换 `allow_remote` 或正文变动时）并取消在途任务。
    pub fn remove_by_identity(&self, identity: &DocumentIdentity) -> Vec<String> {
        let mut removed = Vec::new();
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut idx = 0;
            while idx < inner.docs.len() {
                if inner.docs[idx].1.identity == *identity {
                    removed.push(inner.docs.remove(idx).1);
                } else {
                    idx += 1;
                }
            }
        }
        removed
            .into_iter()
            .filter_map(|doc| doc.cancel_all())
            .collect()
    }

    /// 清空全部缓存文档并取消全部在途抓取与翻译（WebContent 崩溃恢复时调用，确保不重开崩信）。
    pub fn clear_all(&self) -> Vec<String> {
        let removed: Vec<Arc<Document>> = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.docs.drain(..).map(|(_, doc)| doc).collect()
        };
        removed
            .into_iter()
            .filter_map(|doc| doc.cancel_all())
            .collect()
    }

    /// 校验该 `token` 仍在表中且指向同一份 `Document` 实例（防止放行/撤回远图换 token 后旧任务回写）。
    pub fn is_live_instance(&self, token: &str, document: &Arc<Document>) -> bool {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner
            .docs
            .iter()
            .find(|(candidate, _)| candidate == token)
            .is_some_and(|(_, live)| Arc::ptr_eq(live, document))
    }

    pub fn release(&self, token: &str) -> bool {
        self.release_and_cancel(token).0
    }

    /// 释放指定令牌，并同步取消其上的在途抓取与翻译任务；返回 `(是否找到并释放, 被取消的 job_id)`。
    pub fn release_and_cancel(&self, token: &str) -> (bool, Option<String>) {
        let removed = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner
                .docs
                .iter()
                .position(|(candidate, _)| candidate == token)
                .map(|pos| inner.docs.remove(pos).1)
        };
        match removed {
            Some(doc) => (true, doc.cancel_all()),
            None => (false, None),
        }
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .docs
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

pub fn new_token() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("系统随机源不可用");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn valid_token(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// 协议请求的路由。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    Doc(String),
    Part(String, u32),
    Remote(String, usize),
    Unknown,
}

pub fn route(path: &str) -> Route {
    let mut segments = path.trim_start_matches('/').split('/');
    match (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) {
        (Some("doc"), Some(token), None, _) if valid_token(token) => Route::Doc(token.to_string()),
        (Some("part"), Some(token), Some(part), None) if valid_token(token) => {
            match part.parse::<u32>() {
                Ok(part) => Route::Part(token.to_string(), part),
                Err(_) => Route::Unknown,
            }
        }
        (Some(seg), Some(token), Some(idx), None) if seg == REMOTE_PATH && valid_token(token) => {
            match idx.parse::<usize>() {
                Ok(idx) => Route::Remote(token.to_string(), idx),
                Err(_) => Route::Unknown,
            }
        }
        _ => Route::Unknown,
    }
}

/// `on_navigation` 的裁决（决策 2/6）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Deny,
    /// 邮件里的链接被点了：取消导航，翻译成事件。
    Link {
        token: String,
        index: usize,
    },
}

/// 放行的只有三类：应用自身的 URL（由调用方按 dev/embedded 判定）、`about:blank`、本协议的 `/doc/`。
/// 本协议的 `/link/<token>/<n>` 翻译成链接事件（并取消导航）；`/part/` 作为导航目标一律拒绝——
/// 它只该是子资源。其余（`http(s)`、`file:`、`javascript:`、未注册 scheme……）拒绝。
pub fn navigation_verdict(
    url: &Url,
    base: &ProtocolBase,
    app_allows: &dyn Fn(&Url) -> bool,
) -> Verdict {
    if app_allows(url) {
        return Verdict::Allow;
    }
    if url.scheme() == "about" {
        return Verdict::Allow;
    }
    let text = url.as_str();
    if let Some(rest) = text.strip_prefix(&format!("{}/doc/", base.url_prefix)) {
        let token = rest.split(['#', '?']).next().unwrap_or("");
        return if valid_token(token) {
            Verdict::Allow
        } else {
            Verdict::Deny
        };
    }
    if let Some(rest) = text.strip_prefix(&format!("{}/{LINK_PATH}/", base.url_prefix)) {
        let mut segments = rest.split(['#', '?']).next().unwrap_or("").split('/');
        if let (Some(token), Some(index), None) =
            (segments.next(), segments.next(), segments.next())
        {
            if valid_token(token) {
                if let Ok(index) = index.parse::<usize>() {
                    return Verdict::Link {
                        token: token.to_string(),
                        index,
                    };
                }
            }
        }
        return Verdict::Deny;
    }
    Verdict::Deny
}

pub fn document_response(document: &Document, dark: bool) -> Response<Vec<u8>> {
    let key = DocQuery {
        view: TranslateView::Original,
        rev: None,
        dark,
    };
    let bytes = document.rendered_html_bytes(key, &document.html);
    build_html_response_from_bytes((*bytes).clone(), &document.csp)
}

/// 根据 `/doc/<token>?translate=bilingual|translated&rev=<n>[&appearance=dark]` 构造响应。
///
/// - GET 永不触发翻译：仅返回已提交且 `rev` 精确匹配的译文快照；
/// - 重复键、非法参数、缺失/过期 `rev` 一律 fail-closed 返回 404；
/// - 暗黑与轻色渲染结果按精确 `(view, rev, dark)` 单视图缓存于 `Document` 中；
/// - 返回的隔离头（CSP、`no-referrer`、`nosniff`、`no-store`）与原文视图完全一致。
pub fn document_response_for_query(
    document: &Document,
    query: Option<&str>,
) -> Response<Vec<u8>> {
    let Ok(parsed) = parse_doc_query(query) else {
        return not_found();
    };
    match parsed.view {
        TranslateView::Original => {
            let bytes = document.rendered_html_bytes(parsed, &document.html);
            build_html_response_from_bytes((*bytes).clone(), &document.csp)
        }
        TranslateView::Bilingual => {
            let Some(requested_rev) = parsed.rev else {
                return not_found();
            };
            let tr = document.current_translation();
            match tr {
                Some(snapshot) if snapshot.rev == requested_rev => {
                    let bytes = document.rendered_html_bytes(parsed, &snapshot.bilingual_html);
                    build_html_response_from_bytes((*bytes).clone(), &document.csp)
                }
                _ => not_found(),
            }
        }
        TranslateView::Translated => {
            let Some(requested_rev) = parsed.rev else {
                return not_found();
            };
            let tr = document.current_translation();
            match tr {
                Some(snapshot) if snapshot.rev == requested_rev => {
                    let bytes = document.rendered_html_bytes(parsed, &snapshot.translated_html);
                    build_html_response_from_bytes((*bytes).clone(), &document.csp)
                }
                _ => not_found(),
            }
        }
    }
}

/// 异步版 [`document_response_for_query`]：在自定义协议异步处理器中调用，将深色阅读模式
/// `dark_reading_html` 卸载至 `tokio::task::spawn_blocking`，避免阻塞异步工作线程。
pub async fn document_response_for_query_async(
    document: &Document,
    query: Option<&str>,
) -> Response<Vec<u8>> {
    let Ok(parsed) = parse_doc_query(query) else {
        return not_found();
    };
    let raw_html = match parsed.view {
        TranslateView::Original => document.html.clone(),
        TranslateView::Bilingual => {
            let Some(requested_rev) = parsed.rev else {
                return not_found();
            };
            match document.current_translation() {
                Some(snapshot) if snapshot.rev == requested_rev => snapshot.bilingual_html,
                _ => return not_found(),
            }
        }
        TranslateView::Translated => {
            let Some(requested_rev) = parsed.rev else {
                return not_found();
            };
            match document.current_translation() {
                Some(snapshot) if snapshot.rev == requested_rev => snapshot.translated_html,
                _ => return not_found(),
            }
        }
    };
    let bytes = document.rendered_html_bytes_async(parsed, raw_html).await;
    build_html_response_from_bytes((*bytes).clone(), &document.csp)
}

fn build_html_response_from_bytes(body: Vec<u8>, csp: &str) -> Response<Vec<u8>> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CONTENT_SECURITY_POLICY, csp)
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CACHE_CONTROL, "no-store")
        .body(body)
        .expect("静态头部合法")
}

pub fn part_response(mime_type: &str, bytes: Vec<u8>) -> Response<Vec<u8>> {
    let mime = if mime_type.is_empty() || mime_type.contains(['\r', '\n']) {
        "application/octet-stream"
    } else {
        mime_type
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_LENGTH, bytes.len())
        .body(bytes)
        .expect("静态头部合法")
}

/// 远程图片响应（`Route::Remote`）：强制 `image/*` MIME、`X-Content-Type-Options: nosniff`、`Cache-Control: no-store`。
pub fn remote_image_response(content_type: &str, bytes: Vec<u8>) -> Response<Vec<u8>> {
    let valid_image_mime = !content_type.is_empty()
        && !content_type.contains(['\r', '\n'])
        && content_type
            .split(';')
            .next()
            .map(str::trim)
            .is_some_and(|media| media.to_ascii_lowercase().starts_with("image/"));
    if !valid_image_mime {
        return not_found();
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_LENGTH, bytes.len())
        .body(bytes)
        .expect("静态头部合法")
}

pub fn not_found() -> Response<Vec<u8>> {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(b"not found".to_vec())
        .expect("静态头部合法")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(uid: &str) -> Document {
        Document {
            identity: DocumentIdentity {
                account: "a".into(),
                folder: "INBOX".into(),
                uid: uid.into(),
            },
            subject: format!("Subject {uid}"),
            html: format!("<p>{uid}</p>"),
            csp: "default-src 'none'".into(),
            links: vec![],
            parts: HashMap::from([(2u32, "image/png".to_string())]),
            remote_urls: vec!["https://cdn.example.test/a.png".into()],
            allow_remote: false,
            translation: Arc::new(RwLock::new(None)),
            translation_rev: Arc::new(AtomicU64::new(0)),
            active_job: Arc::new(Mutex::new(None)),
            runtime: DocumentRuntime::default(),
        }
    }

    fn base() -> ProtocolBase {
        ProtocolBase {
            url_prefix: format!("{SCHEME}://localhost"),
            csp_source: format!("{SCHEME}:"),
        }
    }

    #[test]
    fn tokens_are_random_hex_and_scoped() {
        let store = DocumentStore::new();
        let (first, second) = (new_token(), new_token());
        store.insert(first.clone(), document("1"));
        store.insert(second.clone(), document("2"));
        assert_ne!(first, second);
        assert!(valid_token(&first));
        assert_eq!(store.get(&first).unwrap().identity.uid, "1");
        assert_eq!(store.get(&second).unwrap().identity.uid, "2");
        assert!(store.get("0000000000000000000000000000000000").is_none());
        assert!(store.release(&first));
        assert!(!store.release(&first), "重复释放是 no-op");
        assert!(store.get(&first).is_none(), "释放后拿不到");
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn the_store_is_bounded_oldest_first() {
        let store = DocumentStore::new();
        let tokens: Vec<String> = (0..(MAX_DOCUMENTS + 2))
            .map(|i| {
                let token = new_token();
                store.insert(token.clone(), document(&i.to_string()));
                token
            })
            .collect();
        assert_eq!(store.len(), MAX_DOCUMENTS);
        assert!(store.get(&tokens[0]).is_none());
        assert!(store.get(&tokens[1]).is_none());
        assert!(store.get(&tokens[2]).is_some());
        assert!(store.get(tokens.last().unwrap()).is_some());
    }

    #[test]
    fn routes_only_accept_well_formed_tokens() {
        let token = new_token();
        assert_eq!(route(&format!("/doc/{token}")), Route::Doc(token.clone()));
        assert_eq!(
            route(&format!("/part/{token}/7")),
            Route::Part(token.clone(), 7)
        );
        assert_eq!(
            route(&format!("/remote/{token}/0")),
            Route::Remote(token.clone(), 0)
        );
        assert_eq!(
            route(&format!("/remote/{token}/255")),
            Route::Remote(token.clone(), 255)
        );
        for bad in [
            &format!("/link/{token}/0"),
            "/doc/short",
            "/doc/../../etc",
            &format!("/doc/{token}/extra"),
            &format!("/part/{token}"),
            &format!("/part/{token}/x"),
            &format!("/part/{token}/1/2"),
            &format!("/remote/{token}"),
            &format!("/remote/{token}/x"),
            &format!("/remote/{token}/-1"),
            &format!("/remote/{token}/1/2"),
            "/remote/short/0",
            "/other",
            "/",
            "",
        ] {
            assert_eq!(route(bad), Route::Unknown, "{bad}");
        }
    }

    #[test]
    fn navigation_allows_only_the_app_and_document_urls() {
        let base = base();
        let token = new_token();
        let app = |url: &Url| url.scheme() == "tauri" || url.host_str() == Some("127.0.0.1");
        let verdict = |text: &str| navigation_verdict(&Url::parse(text).unwrap(), &base, &app);
        assert_eq!(verdict("tauri://localhost/index.html"), Verdict::Allow);
        assert_eq!(verdict("http://127.0.0.1:1420/"), Verdict::Allow);
        assert_eq!(verdict("about:blank"), Verdict::Allow);
        assert_eq!(
            verdict(&format!("{SCHEME}://localhost/doc/{token}")),
            Verdict::Allow
        );
        assert_eq!(
            verdict(&format!("{SCHEME}://localhost/doc/{token}#section")),
            Verdict::Allow
        );
        assert_eq!(verdict(&format!("{SCHEME}://localhost/doc/short")), Verdict::Deny);
        assert_eq!(
            verdict(&format!("{SCHEME}://localhost/part/{token}/2")),
            Verdict::Deny,
            "part 不是导航目标"
        );
        assert_eq!(
            verdict(&format!("{SCHEME}://localhost/remote/{token}/0")),
            Verdict::Deny,
            "remote 图片不是导航目标"
        );
        assert_eq!(
            verdict(&format!("{SCHEME}://localhost/link/{token}/3")),
            Verdict::Link {
                token: token.clone(),
                index: 3
            }
        );
        assert_eq!(verdict(&format!("{SCHEME}://localhost/link/zzz/0")), Verdict::Deny);
        assert_eq!(
            verdict(&format!("{SCHEME}://localhost/link/{token}/1/2")),
            Verdict::Deny
        );
        // 未注册 scheme：WebKit 在 sandbox 框架里根本不会送到这里；就算送到也拒绝。
        assert_eq!(
            verdict(&format!("maild-link://localhost/{token}/3")),
            Verdict::Deny
        );
        assert_eq!(
            verdict(&format!("{SCHEME}://localhost/link/{token}/x")),
            Verdict::Deny
        );
        for denied in [
            "https://example.com/",
            "http://evil.example/",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,hi",
            "ftp://x/",
            "tauri-x://localhost/",
        ] {
            assert_eq!(verdict(denied), Verdict::Deny, "{denied}");
        }
    }

    #[test]
    fn responses_carry_isolation_headers() {
        let doc = document("1");
        let response = document_response(&doc, false);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
        assert_eq!(
            response.headers()[header::CONTENT_SECURITY_POLICY],
            "default-src 'none'"
        );
        assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(response.body(), b"<p>1</p>");
        let dark = document_response(&doc, true);
        assert_eq!(
            dark.headers(),
            response.headers(),
            "appearance must not relax isolation headers"
        );
        assert!(String::from_utf8_lossy(dark.body()).contains(crate::html::DARK_SURFACE_BG));
        assert_eq!(doc.html, "<p>1</p>", "the cached original stays unchanged");

        let part = part_response("image/png", vec![1, 2, 3]);
        assert_eq!(part.headers()[header::CONTENT_TYPE], "image/png");
        assert_eq!(part.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(part.headers()[header::CONTENT_LENGTH], "3");
        let odd = part_response("image/png\r\nX-Injected: 1", vec![]);
        assert_eq!(
            odd.headers()[header::CONTENT_TYPE],
            "application/octet-stream"
        );
        let remote_ok = remote_image_response("image/webp", vec![4, 5, 6]);
        assert_eq!(remote_ok.status(), StatusCode::OK);
        assert_eq!(remote_ok.headers()[header::CONTENT_TYPE], "image/webp");
        assert_eq!(remote_ok.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(remote_ok.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(remote_ok.headers()[header::CONTENT_LENGTH], "3");
        assert_eq!(
            remote_image_response("text/html", b"<script>".to_vec()).status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            remote_image_response("image/png\r\nX-Bad: 1", vec![]).status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(not_found().status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn platform_base_matches_tauri_url_shapes() {
        let base = ProtocolBase::for_platform();
        if cfg!(windows) {
            assert_eq!(base.url_prefix, format!("http://{SCHEME}.localhost"));
        } else {
            assert_eq!(base.url_prefix, format!("{SCHEME}://localhost"));
            assert_eq!(base.csp_source, format!("{SCHEME}:"));
        }
        assert!(base.doc_url("t").ends_with("/doc/t"));
    }

    #[test]
    fn dark_and_translation_six_way_matrix_uses_single_view_cache_and_no_store() {
        let mut doc = document("42");
        doc.html = "<html><head></head><body><p>ORIGINAL_ONLY_BODY</p></body></html>".into();
        let (_flag, _notify, _) = doc.begin_translation_job("job-1".into());
        let rev = doc
            .commit_translation(
                "job-1",
                "builtin-openai".into(),
                1,
                "en".into(),
                "zh-CN".into(),
                Some("译文主题".into()),
                "<html><head></head><body><p>BILINGUAL_ORIG</p><p>BILINGUAL_TRANS</p></body></html>".into(),
                "<html><head></head><body><p>TRANSLATED_ONLY_BODY</p></body></html>".into(),
            )
            .expect("commit translation");
        assert_eq!(rev, 1);

        let bilingual_light_q = format!("translate=bilingual&rev={rev}&appearance=light");
        let bilingual_dark_q = format!("translate=bilingual&rev={rev}&appearance=dark");
        let translated_light_q = format!("translate=translated&rev={rev}&appearance=light");
        let translated_dark_q = format!("translate=translated&rev={rev}&appearance=dark");

        let cases: Vec<(Option<&str>, DocQuery, &str, &str, bool)> = vec![
            (
                Some("appearance=light"),
                DocQuery {
                    view: TranslateView::Original,
                    rev: None,
                    dark: false,
                },
                "ORIGINAL_ONLY_BODY",
                "TRANSLATED_ONLY_BODY",
                false,
            ),
            (
                Some("appearance=dark"),
                DocQuery {
                    view: TranslateView::Original,
                    rev: None,
                    dark: true,
                },
                "ORIGINAL_ONLY_BODY",
                "BILINGUAL_TRANS",
                true,
            ),
            (
                Some(bilingual_light_q.as_str()),
                DocQuery {
                    view: TranslateView::Bilingual,
                    rev: Some(rev),
                    dark: false,
                },
                "BILINGUAL_TRANS",
                "TRANSLATED_ONLY_BODY",
                false,
            ),
            (
                Some(bilingual_dark_q.as_str()),
                DocQuery {
                    view: TranslateView::Bilingual,
                    rev: Some(rev),
                    dark: true,
                },
                "BILINGUAL_TRANS",
                "TRANSLATED_ONLY_BODY",
                true,
            ),
            (
                Some(translated_light_q.as_str()),
                DocQuery {
                    view: TranslateView::Translated,
                    rev: Some(rev),
                    dark: false,
                },
                "TRANSLATED_ONLY_BODY",
                "BILINGUAL_ORIG",
                false,
            ),
            (
                Some(translated_dark_q.as_str()),
                DocQuery {
                    view: TranslateView::Translated,
                    rev: Some(rev),
                    dark: true,
                },
                "TRANSLATED_ONLY_BODY",
                "ORIGINAL_ONLY_BODY",
                true,
            ),
        ];

        // Rapidly toggle across all 6 combinations (twice to catch cross-view leakage in dark mode).
        for round in 0..2 {
            for (query, expected_key, must_contain, must_not_contain, expect_dark) in &cases {
                let first = document_response_for_query(&doc, *query);
                assert_eq!(first.status(), StatusCode::OK, "round {round} {query:?}");
                assert_eq!(
                    first.headers()[header::CACHE_CONTROL],
                    "no-store",
                    "Cache-Control must always be no-store"
                );
                assert_eq!(first.headers()[header::REFERRER_POLICY], "no-referrer");
                assert_eq!(first.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
                assert_eq!(first.headers()[header::CONTENT_SECURITY_POLICY], "default-src 'none'");

                let body = String::from_utf8_lossy(first.body());
                assert!(body.contains(must_contain), "missing {must_contain} in {body}");
                assert!(
                    !body.contains(must_not_contain),
                    "unexpected {must_not_contain} leaked into {body}"
                );
                assert_eq!(
                    body.contains(crate::html::DARK_SURFACE_BG),
                    *expect_dark,
                    "dark adaptation mismatch for {query:?}"
                );
                assert_eq!(
                    doc.cached_render_count(),
                    1,
                    "Document must cache strictly 1 rendered view at a time"
                );
                assert_eq!(doc.cached_render_key(), Some(*expected_key));

                // Second request with identical (view, rev, dark) hits the single-view cache.
                let hits_before = doc.render_cache_hits();
                let second = document_response_for_query(&doc, *query);
                assert_eq!(second.body(), first.body());
                assert_eq!(second.headers()[header::CACHE_CONTROL], "no-store");
                assert_eq!(doc.render_cache_hits(), hits_before + 1);
            }
        }

        // Switching to a new translation rev invalidates the cached view and fails closed on old rev.
        let (_f2, _n2, _) = doc.begin_translation_job("job-2".into());
        let rev2 = doc
            .commit_translation(
                "job-2",
                "builtin-openai".into(),
                2,
                "en".into(),
                "zh-CN".into(),
                None,
                "<p>BILINGUAL_V2</p>".into(),
                "<p>TRANSLATED_V2</p>".into(),
            )
            .expect("commit rev 2");
        assert_eq!(rev2, 2);
        assert_eq!(doc.cached_render_count(), 0);
        assert_eq!(
            document_response_for_query(&doc, Some(&bilingual_dark_q)).status(),
            StatusCode::NOT_FOUND
        );
        let v2_dark = document_response_for_query(
            &doc,
            Some("translate=translated&rev=2&appearance=dark"),
        );
        assert_eq!(v2_dark.status(), StatusCode::OK);
        assert!(String::from_utf8_lossy(v2_dark.body()).contains("TRANSLATED_V2"));
        assert_eq!(doc.cached_render_count(), 1);
    }

    #[tokio::test]
    async fn document_store_eviction_and_clear_all_cancel_per_doc_tokens() {
        let store = DocumentStore::new();
        let first_token = new_token();
        let first_doc = document("evict-me");
        let first_cancel = first_doc.cancel_token();
        store.insert(first_token.clone(), first_doc);
        assert!(!first_cancel.is_cancelled());

        // Insert MAX_DOCUMENTS more documents to evict the first one via LRU.
        for i in 0..MAX_DOCUMENTS {
            store.insert(new_token(), document(&format!("d-{i}")));
        }
        assert!(first_cancel.is_cancelled(), "LRU eviction must cancel per-doc CancelToken");
        assert!(store.get(&first_token).is_none());

        // clear_all() must cancel remaining documents (used on WebContent crash termination).
        let surviving_token = new_token();
        let surviving_doc = document("survive");
        let surviving_cancel = surviving_doc.cancel_token();
        store.insert(surviving_token, surviving_doc);
        assert!(!surviving_cancel.is_cancelled());
        let _ = store.clear_all();
        assert!(surviving_cancel.is_cancelled());
        assert!(store.is_empty());
    }

    #[tokio::test]
    async fn async_dark_response_offloads_and_caches_light_dark_variants_per_view_rev() {
        let mut doc = document("dark-async");
        doc.html = concat!(
            "<html><head></head><body>",
            "<p style=\"color:#111\">Sanitized body</p>",
            "<span class=\"fp-tr-block\" data-fp-tr=\"1\" style=\"color:#374151\">Translated line</span>",
            "</body></html>",
        )
        .into();

        // First dark render populates dark slot via spawn_blocking and keeps isolation headers.
        let dark_first = document_response_for_query_async(&doc, Some("appearance=dark")).await;
        assert_eq!(dark_first.status(), StatusCode::OK);
        assert_eq!(dark_first.headers()[header::CONTENT_SECURITY_POLICY], "default-src 'none'");
        assert_eq!(dark_first.headers()[header::REFERRER_POLICY], "no-referrer");
        assert_eq!(dark_first.headers()[header::CACHE_CONTROL], "no-store");
        let dark_body = String::from_utf8_lossy(dark_first.body());
        assert!(dark_body.contains(crate::html::DARK_SURFACE_BG));
        assert!(dark_body.contains("#cfd6e6!important"), "trusted data-fp-tr dark style intact");
        assert!(doc.html.contains("color:#111"), "original sanitized html remains untouched");

        // Toggling to light and back to dark on the same (view, rev) hits the cached dark variant!
        let light = document_response_for_query_async(&doc, Some("appearance=light")).await;
        assert_eq!(light.status(), StatusCode::OK);
        assert!(!String::from_utf8_lossy(light.body()).contains(crate::html::DARK_SURFACE_BG));

        let hits_before = doc.render_cache_hits();
        let dark_second = document_response_for_query_async(&doc, Some("appearance=dark")).await;
        assert_eq!(dark_second.body(), dark_first.body());
        assert_eq!(
            doc.render_cache_hits(),
            hits_before + 1,
            "toggling dark -> light -> dark on same (view, rev) must hit cache"
        );
        assert_eq!(doc.cached_render_count(), 1);

        // Switching to a different view evicts the old (view, rev) entry cleanly.
        let (_flag, _notify, _) = doc.begin_translation_job("job-async".into());
        let rev = doc
            .commit_translation(
                "job-async",
                "builtin-openai".into(),
                1,
                "en".into(),
                "zh-CN".into(),
                None,
                "<p>BILINGUAL</p>".into(),
                "<p>TRANSLATED</p>".into(),
            )
            .expect("commit");
        let bilingual_dark = document_response_for_query_async(
            &doc,
            Some(&format!("translate=bilingual&rev={rev}&appearance=dark")),
        )
        .await;
        assert_eq!(bilingual_dark.status(), StatusCode::OK);
        assert!(String::from_utf8_lossy(bilingual_dark.body()).contains("BILINGUAL"));
        assert_eq!(doc.cached_render_count(), 1);
    }
}
