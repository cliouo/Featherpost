//! macOS 原生 Quick Look 附件预览的核心策略、安全临时文件存储与 4 阶段清理（P1-PR4）。
//!
//! 跨平台编译无 `#[cfg(target_os = "macos")]` 泄漏：本模块持有纯策略校验、流式落盘、单飞代次
//! 状态与四阶段清理原语；AppKit / `QLPreviewPanel` 桥接完全隔离在 `macos_quicklook.rs`。

use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use base64::Engine as _;
use maild_client::{AttachmentChunk, ClientError, MailAttachment};

use crate::bridge::{UiError, UiErrorCode};

/// 单次 Quick Look 预览允许的最大附件字节数（32 MiB）。
pub const MAX_PREVIEW_BYTES: u64 = 32 * 1024 * 1024;

/// 临时会话目录前缀；完整目录名形如 `featherpost-quicklook-<uid>-<pid>-<rand8>`。
const SESSION_DIR_PREFIX: &str = "featherpost-quicklook-";

/// 预览文件名最大 UTF-8 字节长度（保留扩展名，避免超长文件名触发文件系统限制）。
const MAX_FILENAME_BYTES: usize = 200;

/// `BufWriter` 缓冲区大小（与 `readAttachment` 单块上限 512 KiB 匹配）。
const STREAM_BUFFER_BYTES: usize = 512 * 1024;

/// 正在预览的附件身份四元组（用于同附件再次触发时 toggle 关闭）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewIdentity {
    pub account: String,
    pub folder: String,
    pub uid: String,
    pub part_index: u32,
}

/// 当前落盘并受管的一份预览文件记录。
#[derive(Clone, Debug)]
pub struct ActivePreview {
    pub identity: PreviewIdentity,
    pub generation: u64,
    /// 随机单次子目录 `<session_dir>/<16-hex>`。
    pub subdir: PathBuf,
    /// 最终文件 `<session_dir>/<16-hex>/<sanitized_filename>`。
    pub file_path: PathBuf,
}

/// 预览文件落盘结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamOutcome {
    Ready {
        attachment: MailAttachment,
        subdir: PathBuf,
        file_path: PathBuf,
    },
    /// 流式下载途中被更新的预览请求或关闭动作抢占，临时子目录已自行清理。
    Cancelled,
}

/// 单调递增代次与会话临时目录状态（挂在 `AppState` 上）。
pub struct QuickLookStore {
    base_temp_dir: PathBuf,
    generation: AtomicU64,
    session_dir: Mutex<Option<PathBuf>>,
    active: Mutex<Option<ActivePreview>>,
}

impl Default for QuickLookStore {
    fn default() -> Self {
        Self::new()
    }
}

impl QuickLookStore {
    pub fn new() -> Self {
        Self::with_base_dir(std::env::temp_dir())
    }

    pub fn with_base_dir(base_temp_dir: PathBuf) -> Self {
        Self {
            base_temp_dir,
            generation: AtomicU64::new(0),
            session_dir: Mutex::new(None),
            active: Mutex::new(None),
        }
    }

    /// 推进并返回新的单飞代次；所有在途旧任务与旧关闭回调都会据此失效。
    pub fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub fn is_active_identity(&self, identity: &PreviewIdentity) -> bool {
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|active| active.identity == *identity)
    }

    /// 仅当传入 `generation` 仍是最新代次时登记新的活动预览，并立即返回待清理的旧预览子目录。
    /// 若代次已过时，返回 `Err(new_subdir)` 由调用方删除新子目录。
    pub fn install_active(
        &self,
        preview: ActivePreview,
    ) -> Result<Option<PathBuf>, PathBuf> {
        let mut guard = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.current_generation() != preview.generation {
            return Err(preview.subdir);
        }
        let prev = guard.replace(preview).map(|old| old.subdir);
        Ok(prev)
    }

    /// 阶段 2（`endPreviewPanelControl:` / `NSWindowWillCloseNotification`）幂等清理：
    /// 仅当当前活动预览仍属于 `expected_generation` 时删除其子目录，避免迟到的关闭回调误删新预览。
    pub fn clear_active_if_generation(&self, expected_generation: u64) {
        let to_remove = {
            let mut guard = self
                .active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard
                .as_ref()
                .is_some_and(|active| active.generation == expected_generation)
            {
                guard.take().map(|active| active.subdir)
            } else {
                None
            }
        };
        if let Some(subdir) = to_remove {
            let _ = fs::remove_dir_all(subdir);
        }
    }

    /// 无条件清理当前活动预览子目录（显式关闭预览或切换邮件时调用）。
    pub fn clear_active_preview(&self) {
        let to_remove = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .map(|active| active.subdir);
        if let Some(subdir) = to_remove {
            let _ = fs::remove_dir_all(subdir);
        }
    }

    /// 阶段 3（`retire_and_exit` / `RunEvent::Exit` / `handle_web_content_process_terminate`）：
    /// 推进代次使在途任务失效，并递归删除整个会话临时目录。
    pub fn cleanup_session_dir(&self) {
        self.next_generation();
        self.clear_active_preview();
        let dir = self
            .session_dir
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(dir) = dir {
            let _ = fs::remove_dir_all(dir);
        }
    }

    /// 懒创建 `0o700` 会话目录并校验非符号链接、归属当前用户。
    pub fn ensure_session_dir(&self) -> std::io::Result<PathBuf> {
        let mut guard = self
            .session_dir
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = guard.as_ref() {
            if verify_owned_dir(existing).is_ok() {
                return Ok(existing.clone());
            }
            // 会话目录若被外部删除或异常篡改，放弃旧路径重新创建全新随机目录。
            *guard = None;
        }
        let dir = create_session_dir(&self.base_temp_dir)?;
        *guard = Some(dir.clone());
        Ok(dir)
    }

    /// 在会话目录下分配一个新的随机 `0o700` 子目录 `<session_dir>/<16-hex>`。
    pub fn allocate_preview_subdir(&self) -> std::io::Result<PathBuf> {
        let session = self.ensure_session_dir()?;
        let sub_name = random_hex(8)?;
        let subdir = session.join(sub_name);
        create_private_dir(&subdir)?;
        verify_owned_dir(&subdir)?;
        Ok(subdir)
    }

    /// 测试或诊断用：查看当前会话目录路径（不会触发创建）。
    #[cfg(test)]
    pub(crate) fn current_session_dir(&self) -> Option<PathBuf> {
        self.session_dir
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// 所有 Unicode 双向文本控制字符（防 RLO 扩展名伪装攻击）。
pub fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

/// 规范化 MIME 类型：剥离 `; charset=...` 等参数、去首尾空白并转 ASCII 小写。
pub fn normalize_mime(mime_type: &str) -> String {
    mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// 清洗预览展示文件名：移除所有 Unicode Bidi 控制符、NUL，替换路径分隔符与控制字符，
/// 剥离首尾空白与点（禁止 `.` / `..` / 隐藏文件 / 尾部点空格），按字节上限截断且保留扩展名。
pub fn sanitize_preview_filename(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if is_bidi_control(ch) || ch == '\0' {
            continue;
        }
        match ch {
            '/' | '\\' | ':' => cleaned.push('_'),
            c if c.is_control() => cleaned.push(' '),
            c => cleaned.push(c),
        }
    }
    let trimmed = cleaned.trim_matches(|c: char| c.is_whitespace() || c == '.');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return String::new();
    }
    truncate_preserving_extension(trimmed, MAX_FILENAME_BYTES)
}

fn truncate_preserving_extension(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_string();
    }
    if let Some((stem, ext)) = split_extension(name) {
        let suffix_len = 1 + ext.len();
        if suffix_len < max_bytes {
            let stem_budget = max_bytes - suffix_len;
            let mut truncated_stem = String::new();
            for ch in stem.chars() {
                if truncated_stem.len() + ch.len_utf8() > stem_budget {
                    break;
                }
                truncated_stem.push(ch);
            }
            let truncated_stem = truncated_stem.trim_end_matches(|c: char| c.is_whitespace() || c == '.');
            if !truncated_stem.is_empty() {
                return format!("{truncated_stem}.{ext}");
            }
        }
    }
    let mut out = String::new();
    for ch in name.chars() {
        if out.len() + ch.len_utf8() > max_bytes {
            break;
        }
        out.push(ch);
    }
    out.trim_matches(|c: char| c.is_whitespace() || c == '.').to_string()
}

/// 从已清洗的文件名拆分 `(stem, ext)`；若无非空 stem 或无 ASCII 字母数字扩展名则返回 `None`。
fn split_extension(sanitized: &str) -> Option<(&str, &str)> {
    let dot = sanitized.rfind('.')?;
    let stem = &sanitized[..dot];
    let ext = &sanitized[dot + 1..];
    if stem.is_empty() || ext.is_empty() || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some((stem, ext))
}

/// 严格 `(Extension, Compatible MIME)` 双白名单：返回某扩展名允许的兼容 MIME 集合。
/// 未列出的任何扩展名（`.eml`, `.emlx`, `.mbox`, `.vcf`, `.html`, `.htm`, `.xhtml`,
/// `.mht`, `.mhtml`, `.webarchive`, `.svg`, `.rtfd`, `.textClipping`, `.webloc`,
/// `.url`, `.fileloc`, `.app`, `.command`, `.pkg`, `.dmg`, `.scpt`, `.sh`, `.py`,
/// `.exe`, `.js` 等）一律拒绝。
fn allowed_mimes_for_extension(ext_lower: &str) -> Option<&'static [&'static str]> {
    match ext_lower {
        "pdf" => Some(&["application/pdf"]),
        "png" => Some(&["image/png"]),
        "jpg" | "jpeg" => Some(&["image/jpeg"]),
        "gif" => Some(&["image/gif"]),
        "webp" => Some(&["image/webp"]),
        "heic" | "heif" => Some(&["image/heic", "image/heif"]),
        "bmp" => Some(&["image/bmp", "image/x-ms-bmp"]),
        "tiff" | "tif" => Some(&["image/tiff"]),
        "txt" | "log" => Some(&["text/plain"]),
        "csv" => Some(&["text/csv", "text/plain"]),
        "md" => Some(&["text/markdown", "text/plain"]),
        "json" => Some(&["application/json", "text/plain"]),
        "docx" => Some(&[
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "application/zip",
        ]),
        "xlsx" => Some(&[
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "application/zip",
        ]),
        "pptx" => Some(&[
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            "application/zip",
        ]),
        "ics" => Some(&["text/calendar"]),
        "zip" => Some(&["application/zip", "application/x-zip-compressed"]),
        "mp3" => Some(&["audio/mpeg"]),
        "m4a" => Some(&["audio/mp4", "audio/x-m4a"]),
        "wav" => Some(&["audio/wav", "audio/x-wav"]),
        "mp4" => Some(&["video/mp4"]),
        "mov" => Some(&["video/quicktime"]),
        _ => None,
    }
}

/// 当附件无扩展名时，仅当 MIME 唯一映射到白名单内的安全类型才放行，并返回要追加的安全扩展名。
/// `application/octet-stream` 不在此映射中，因此无扩展名 + `octet-stream` 必然被拒。
fn unique_safe_extension_for_mime(mime_lower: &str) -> Option<&'static str> {
    match mime_lower {
        "application/pdf" => Some("pdf"),
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        "image/heic" => Some("heic"),
        "image/heif" => Some("heif"),
        "image/bmp" | "image/x-ms-bmp" => Some("bmp"),
        "image/tiff" => Some("tiff"),
        "text/plain" => Some("txt"),
        "text/csv" => Some("csv"),
        "text/markdown" => Some("md"),
        "application/json" => Some("json"),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Some("docx"),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some("xlsx"),
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => Some("pptx"),
        "text/calendar" => Some("ics"),
        "application/zip" | "application/x-zip-compressed" => Some("zip"),
        "audio/mpeg" => Some("mp3"),
        "audio/mp4" | "audio/x-m4a" => Some("m4a"),
        "audio/wav" | "audio/x-wav" => Some("wav"),
        "video/mp4" => Some("mp4"),
        "video/quicktime" => Some("mov"),
        _ => None,
    }
}

/// 校验附件是否符合 `(Extension + MIME)` 严格双白名单，并返回可安全落盘的展示文件名。
pub fn validate_preview_attachment(
    filename: &str,
    mime_type: &str,
    part_index: u32,
) -> Result<String, UiError> {
    let mime = normalize_mime(mime_type);
    let sanitized = sanitize_preview_filename(filename);

    let resolved = if let Some((_stem, ext)) = split_extension(&sanitized) {
        let ext_lower = ext.to_ascii_lowercase();
        let allowed_mimes = allowed_mimes_for_extension(&ext_lower).ok_or_else(|| {
            UiError::invalid(
                "preview_unsupported_type",
                "出于安全考虑，此文件类型不支持快速预览，请先保存后再打开。",
            )
        })?;
        // 邮件服务器常对已知扩展名给出 `application/octet-stream`，仅对白名单内扩展名放行。
        let mime_ok =
            mime == "application/octet-stream" || allowed_mimes.contains(&mime.as_str());
        if !mime_ok {
            return Err(UiError::invalid(
                "preview_unsupported_type",
                "出于安全考虑，此文件类型不支持快速预览，请先保存后再打开。",
            ));
        }
        sanitized
    } else {
        // 无扩展名：只允许能唯一映射到安全白名单扩展名的 MIME。
        let inferred_ext = unique_safe_extension_for_mime(&mime).ok_or_else(|| {
            UiError::invalid(
                "preview_unsupported_type",
                "出于安全考虑，此文件类型不支持快速预览，请先保存后再打开。",
            )
        })?;
        let base = if sanitized.is_empty() {
            format!("attachment-{part_index}")
        } else {
            sanitized
        };
        truncate_preserving_extension(&format!("{base}.{inferred_ext}"), MAX_FILENAME_BYTES)
    };

    // 纵深防御断言：最终文件名绝不包含路径分隔符、控制符、Bidi 字符或 `.`/`..`。
    if resolved.is_empty()
        || resolved == "."
        || resolved == ".."
        || resolved.starts_with('.')
        || resolved
            .chars()
            .any(|c| c == '/' || c == '\\' || c == ':' || c.is_control() || is_bidi_control(c))
    {
        return Err(UiError::invalid(
            "preview_unsupported_type",
            "出于安全考虑，此文件类型不支持快速预览，请先保存后再打开。",
        ));
    }

    Ok(resolved)
}

/// 校验附件体积是否在预览上限内（首块元数据校验，零落盘）。
pub fn validate_preview_size(size: u64, max_bytes: u64) -> Result<(), UiError> {
    if size > max_bytes {
        return Err(UiError {
            code: UiErrorCode::Limit,
            reason: "preview_too_large",
            message: "附件超过 32 MiB 预览上限，请先保存后再打开。".into(),
        });
    }
    Ok(())
}

fn preview_failed(detail: impl std::fmt::Display) -> UiError {
    UiError::failed(
        "preview_attachment",
        detail,
        "preview_failed",
        "无法打开附件预览，请稍后重试或先保存附件。",
    )
}

/// 校验块 0 元数据后按块流式解码写入随机 `0o700` 子目录中的 `O_CREAT | O_EXCL | O_NOFOLLOW` 文件。
///
/// - 体积超限或不在双白名单内：在块 0 立即拒绝，**绝不创建任何临时目录或文件**。
/// - 写完后 `flush` 落入页缓存并关闭句柄（临时预览文件随面板关闭/切信即删，省略昂贵的 `sync_all` / APFS `F_FULLFSYNC`），施加 `com.apple.quarantine`（macOS）并设只读权限 `0o400`（Unix）。
/// - 中途取消或任意 I/O / 协议错误：立即删除随机子目录，不留孤儿文件。
pub async fn stream_chunks_to_preview_file<F, Fut, C>(
    store: &QuickLookStore,
    part_index: u32,
    max_bytes: u64,
    is_cancelled: C,
    mut fetch_chunk: F,
) -> Result<StreamOutcome, UiError>
where
    F: FnMut(u64) -> Fut,
    Fut: Future<Output = Result<AttachmentChunk, ClientError>>,
    C: Fn() -> bool,
{
    if is_cancelled() {
        return Ok(StreamOutcome::Cancelled);
    }

    // 1. 先取块 0 并校验元数据（大小 + 扩展名/MIME 双白名单），未通过时零落盘。
    let first_chunk = fetch_chunk(0)
        .await
        .map_err(|err| UiError::from_client("readAttachment", err))?;

    if is_cancelled() {
        return Ok(StreamOutcome::Cancelled);
    }

    let attachment = first_chunk.attachment.clone();
    let expected_size = attachment.size;
    validate_preview_size(expected_size, max_bytes)?;
    let safe_name =
        validate_preview_attachment(&attachment.filename, &attachment.mime_type, part_index)?;

    if first_chunk.offset != 0 {
        return Err(preview_failed(format!(
            "chunk 0 offset mismatch: {}",
            first_chunk.offset
        )));
    }

    // 2. 元数据校验通过后，才在阻塞池中创建 `0o700` 随机子目录并以 `O_CREAT|O_EXCL|O_NOFOLLOW` 建文件。
    let first_bytes = decode_and_check_chunk(&first_chunk, 0, expected_size)?;
    let mut written = first_bytes.len() as u64;
    let first_eof = first_chunk.eof;
    if !first_eof && first_bytes.is_empty() {
        return Err(preview_failed("readAttachment returned empty non-eof chunk"));
    }

    let subdir = store.allocate_preview_subdir().map_err(preview_failed)?;
    let file_path = subdir.join(&safe_name);

    let open_path = file_path.clone();
    let open_result = tokio::task::spawn_blocking(move || -> std::io::Result<BufWriter<File>> {
        let file = open_preview_file_exclusive(&open_path)?;
        let mut writer = BufWriter::with_capacity(STREAM_BUFFER_BYTES, file);
        if !first_bytes.is_empty() {
            writer.write_all(&first_bytes)?;
        }
        Ok(writer)
    })
    .await;

    let mut writer = match open_result {
        Ok(Ok(w)) => w,
        Ok(Err(err)) => {
            let _ = fs::remove_dir_all(&subdir);
            return Err(preview_failed(err));
        }
        Err(err) => {
            let _ = fs::remove_dir_all(&subdir);
            return Err(preview_failed(err));
        }
    };

    // 3. 如未到 eof，继续按 512 KiB 分块流式写入。
    let mut eof = first_eof;
    while !eof {
        if is_cancelled() {
            drop(writer);
            let _ = fs::remove_dir_all(&subdir);
            return Ok(StreamOutcome::Cancelled);
        }
        let chunk = match fetch_chunk(written).await {
            Ok(c) => c,
            Err(err) => {
                drop(writer);
                let _ = fs::remove_dir_all(&subdir);
                return Err(UiError::from_client("readAttachment", err));
            }
        };
        if chunk.attachment.size != expected_size
            || chunk.attachment.part_index != attachment.part_index
        {
            drop(writer);
            let _ = fs::remove_dir_all(&subdir);
            return Err(preview_failed("attachment metadata changed mid-stream"));
        }
        let decoded = match decode_and_check_chunk(&chunk, written, expected_size) {
            Ok(bytes) => bytes,
            Err(err) => {
                drop(writer);
                let _ = fs::remove_dir_all(&subdir);
                return Err(err);
            }
        };
        if !chunk.eof && decoded.is_empty() {
            drop(writer);
            let _ = fs::remove_dir_all(&subdir);
            return Err(preview_failed("readAttachment returned empty non-eof chunk"));
        }
        written = written.saturating_add(decoded.len() as u64);
        eof = chunk.eof;

        let write_result = tokio::task::spawn_blocking(move || -> std::io::Result<BufWriter<File>> {
            if !decoded.is_empty() {
                writer.write_all(&decoded)?;
            }
            Ok(writer)
        })
        .await;
        writer = match write_result {
            Ok(Ok(w)) => w,
            Ok(Err(err)) => {
                let _ = fs::remove_dir_all(&subdir);
                return Err(preview_failed(err));
            }
            Err(err) => {
                let _ = fs::remove_dir_all(&subdir);
                return Err(preview_failed(err));
            }
        };
    }

    if written != expected_size {
        drop(writer);
        let _ = fs::remove_dir_all(&subdir);
        return Err(preview_failed(format!(
            "readAttachment eof at {written} bytes, expected {expected_size}"
        )));
    }

    if is_cancelled() {
        drop(writer);
        let _ = fs::remove_dir_all(&subdir);
        return Ok(StreamOutcome::Cancelled);
    }

    // 4. 刷出缓冲、关闭句柄（临时预览文件可随时从 daemon 重建且随会话清理，不做 APFS `F_FULLFSYNC`）、
    //    写入 `com.apple.quarantine`（macOS）并设为只读 `0o400`（Unix）。
    let finalize_path = file_path.clone();
    let finalize_result = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        writer.flush()?;
        let file = writer.into_inner().map_err(|e| e.into_error())?;
        drop(file);
        #[cfg(target_os = "macos")]
        apply_macos_quarantine(&finalize_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&finalize_path, fs::Permissions::from_mode(0o400))?;
        }
        #[cfg(not(unix))]
        let _ = &finalize_path;
        Ok(())
    })
    .await;

    match finalize_result {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            let _ = fs::remove_dir_all(&subdir);
            return Err(preview_failed(err));
        }
        Err(err) => {
            let _ = fs::remove_dir_all(&subdir);
            return Err(preview_failed(err));
        }
    }

    if is_cancelled() {
        let _ = fs::remove_dir_all(&subdir);
        return Ok(StreamOutcome::Cancelled);
    }

    Ok(StreamOutcome::Ready {
        attachment,
        subdir,
        file_path,
    })
}

fn decode_and_check_chunk(
    chunk: &AttachmentChunk,
    expected_offset: u64,
    expected_size: u64,
) -> Result<Vec<u8>, UiError> {
    if chunk.offset != expected_offset {
        return Err(preview_failed(format!(
            "readAttachment offset {} != expected {expected_offset}",
            chunk.offset
        )));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(chunk.data.as_bytes())
        .map_err(|err| preview_failed(format!("invalid base64 in readAttachment: {err}")))?;
    if decoded.len() as u64 != chunk.length {
        return Err(preview_failed(format!(
            "decoded length {} != chunk.length {}",
            decoded.len(),
            chunk.length
        )));
    }
    if expected_offset.saturating_add(decoded.len() as u64) > expected_size {
        return Err(preview_failed(format!(
            "accumulated bytes exceed declared size {expected_size}"
        )));
    }
    Ok(decoded)
}

/// 在 macOS 上为附件（预览临时文件与「保存附件」写入文件）写入 `com.apple.quarantine` 扩展属性，
/// 触发系统 Gatekeeper 防护（不跟随符号链接）。
#[cfg(target_os = "macos")]
pub fn apply_macos_quarantine(path: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    use std::time::{SystemTime, UNIX_EPOCH};

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let value = format!("0081;{ts:08x};Featherpost;");
    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL byte")
    })?;
    let attr = c"com.apple.quarantine";
    // SAFETY: `c_path` 与 `attr` 均为合法 NUL 结尾 C 字符串；`value` 指向有效字节切片；
    // `XATTR_NOFOLLOW` 防止跟随符号链接。
    let rc = unsafe {
        libc::setxattr(
            c_path.as_ptr(),
            attr.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// 阶段 4（启动后台清理）：扫描 `<temp_dir>/featherpost-quicklook-<uid>-*`，
/// 删除属主为当前用户、非符号链接且对应 `<pid>` 已死亡（`kill(pid, 0) == ESRCH`）的残留会话目录。
pub fn sweep_stale_preview_dirs(base_dir: &Path) -> usize {
    sweep_stale_preview_dirs_with(base_dir, current_uid(), std::process::id(), is_pid_dead)
}

pub(crate) fn sweep_stale_preview_dirs_with(
    base_dir: &Path,
    uid: u32,
    current_pid: u32,
    pid_is_dead: impl Fn(u32) -> bool,
) -> usize {
    let prefix = format!("{SESSION_DIR_PREFIX}{uid}-");
    let Ok(entries) = fs::read_dir(base_dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix(&prefix) else {
            continue;
        };
        let Some(pid_str) = rest.split('-').next() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == 0 || pid == current_pid {
            continue;
        }
        let path = entry.path();
        if verify_owned_dir_for_uid(&path, uid).is_err() {
            continue;
        }
        if !pid_is_dead(pid) {
            continue;
        }
        if fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // SAFETY: `geteuid()` 无前置条件且不会失败。
    unsafe { libc::geteuid() }
}

#[cfg(not(unix))]
fn current_uid() -> u32 {
    0
}

#[cfg(unix)]
fn is_pid_dead(pid: u32) -> bool {
    let Ok(pid_t) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid_t <= 0 {
        return false;
    }
    // SAFETY: 信号 0 仅检查进程是否存在，不发送实际信号。
    let rc = unsafe { libc::kill(pid_t, 0) };
    rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(not(unix))]
fn is_pid_dead(_pid: u32) -> bool {
    false
}

fn random_hex(num_bytes: usize) -> std::io::Result<String> {
    let mut buf = vec![0u8; num_bytes];
    getrandom::fill(&mut buf)
        .map_err(|err| std::io::Error::other(format!("getrandom failed: {err}")))?;
    Ok(hex::encode(buf))
}

fn create_session_dir(base_dir: &Path) -> std::io::Result<PathBuf> {
    let uid = current_uid();
    let pid = std::process::id();
    let rand8 = random_hex(4)?;
    let dir = base_dir.join(format!("{SESSION_DIR_PREFIX}{uid}-{pid}-{rand8}"));
    create_private_dir(&dir)?;
    verify_owned_dir(&dir)?;
    Ok(dir)
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        fs::DirBuilder::new().create(path)?;
    }
    Ok(())
}

fn verify_owned_dir(path: &Path) -> std::io::Result<()> {
    verify_owned_dir_for_uid(path, current_uid())
}

fn verify_owned_dir_for_uid(path: &Path, expected_uid: u32) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "preview directory must be a real directory, not a symlink",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.uid() != expected_uid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "preview directory is not owned by the current user",
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = expected_uid;
    Ok(())
}

fn open_preview_file_exclusive(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_attachment(filename: &str, mime_type: &str, size: u64) -> MailAttachment {
        MailAttachment {
            part_index: 2,
            filename: filename.to_string(),
            mime_type: mime_type.to_string(),
            content_id: String::new(),
            inline: false,
            size,
            stored: true,
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn read_macos_quarantine(path: &Path) -> Option<String> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;

        let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
        let attr = c"com.apple.quarantine";
        let mut buf = [0u8; 256];
        let len = unsafe {
            libc::getxattr(
                c_path.as_ptr(),
                attr.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        if len < 0 {
            return None;
        }
        String::from_utf8(buf[..len as usize].to_vec()).ok()
    }

    #[test]
    fn dual_allowlist_permits_safe_extension_and_mime_pairs() {
        let allowed = [
            ("report.pdf", "application/pdf"),
            ("REPORT.PDF", "application/pdf; name=\"report.pdf\""),
            ("diagram.png", "image/png"),
            ("photo.jpg", "image/jpeg"),
            ("photo.jpeg", "image/jpeg"),
            ("anim.gif", "image/gif"),
            ("pic.webp", "image/webp"),
            ("shot.heic", "image/heic"),
            ("shot.heif", "image/heif"),
            ("old.bmp", "image/bmp"),
            ("old2.bmp", "image/x-ms-bmp"),
            ("scan.tiff", "image/tiff"),
            ("scan.tif", "image/tiff"),
            ("notes.txt", "text/plain; charset=utf-8"),
            ("app.log", "text/plain"),
            ("data.csv", "text/csv"),
            ("data2.csv", "text/plain"),
            ("readme.md", "text/markdown"),
            ("readme2.md", "text/plain"),
            ("payload.json", "application/json"),
            ("payload2.json", "text/plain"),
            (
                "doc.docx",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            ),
            ("doc2.docx", "application/zip"),
            (
                "sheet.xlsx",
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            ),
            (
                "deck.pptx",
                "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            ),
            ("invite.ics", "text/calendar"),
            ("archive.zip", "application/zip"),
            ("archive2.zip", "application/x-zip-compressed"),
            ("audio.mp3", "audio/mpeg"),
            ("voice.m4a", "audio/mp4"),
            ("voice2.m4a", "audio/x-m4a"),
            ("clip.wav", "audio/wav"),
            ("clip2.wav", "audio/x-wav"),
            ("video.mp4", "video/mp4"),
            ("movie.mov", "video/quicktime"),
            // `application/octet-stream` allowed ONLY with an allowlisted extension.
            ("report.pdf", "application/octet-stream"),
            ("photo.png", "application/octet-stream"),
        ];
        for (filename, mime) in allowed {
            let res = validate_preview_attachment(filename, mime, 1);
            assert!(res.is_ok(), "expected allow for ({filename:?}, {mime:?}), got {res:?}");
        }
    }

    #[test]
    fn dual_allowlist_rejects_remote_content_executable_and_mismatched_types() {
        let rejected = [
            // Remote-content / active / nested mail formats (ADR-0033)
            ("forwarded.eml", "message/rfc822"),
            ("apple.emlx", "message/rfc822"),
            ("mailbox.mbox", "application/mbox"),
            ("contact.vcf", "text/vcard"),
            ("page.html", "text/html"),
            ("page.htm", "text/html"),
            ("page.xhtml", "application/xhtml+xml"),
            ("saved.mht", "multipart/related"),
            ("saved.mhtml", "multipart/related"),
            ("snap.webarchive", "application/x-webarchive"),
            ("vector.svg", "image/svg+xml"),
            ("rich.rtfd", "application/rtf"),
            ("clip.textClipping", "application/octet-stream"),
            ("link.webloc", "application/octet-stream"),
            ("link.url", "text/plain"),
            ("alias.fileloc", "application/octet-stream"),
            // Executables & scripts
            ("malware.app", "application/octet-stream"),
            ("run.command", "text/plain"),
            ("installer.pkg", "application/octet-stream"),
            ("disk.dmg", "application/x-apple-diskimage"),
            ("auto.scpt", "application/octet-stream"),
            ("deploy.sh", "text/x-shellscript"),
            ("script.py", "text/x-python"),
            ("setup.exe", "application/x-msdownload"),
            ("bundle.js", "application/javascript"),
            // Unknown extension + octet-stream MUST be rejected
            ("unknown.bin", "application/octet-stream"),
            ("foo.xyz", "application/octet-stream"),
            // Mismatched MIME & extension MUST be rejected
            ("invoice.pdf", "text/html"),
            ("page.html", "application/pdf"),
            ("notes.txt", "image/svg+xml"),
            ("report.pdf", ""),
            // Extensionless + unknown / octet-stream / html MUST be rejected
            ("README", "application/octet-stream"),
            ("", "application/octet-stream"),
            ("index", "text/html"),
            ("vector", "image/svg+xml"),
            ("nested", "message/rfc822"),
            // RLO spoofing: visually looks like "invoice_exe.pdf" but real ext is .exe
            ("invoice_\u{202E}fdp.exe", "application/octet-stream"),
            ("invoice_\u{202E}fdp.exe", "application/pdf"),
            // Double extension ending in disallowed ext
            ("report.pdf.html", "text/html"),
            ("report.pdf.command", "application/octet-stream"),
        ];
        for (filename, mime) in rejected {
            let err = validate_preview_attachment(filename, mime, 1)
                .expect_err(&format!("must reject ({filename:?}, {mime:?})"));
            assert_eq!(err.code, UiErrorCode::Invalid);
            assert_eq!(err.reason, "preview_unsupported_type");
        }
    }

    #[test]
    fn extensionless_safe_mime_infers_extension() {
        assert_eq!(
            validate_preview_attachment("quarterly-report", "application/pdf", 3).unwrap(),
            "quarterly-report.pdf"
        );
        assert_eq!(
            validate_preview_attachment("", "image/png", 4).unwrap(),
            "attachment-4.png"
        );
        assert_eq!(
            validate_preview_attachment("...", "text/plain; charset=utf-8", 5).unwrap(),
            "attachment-5.txt"
        );
    }

    #[test]
    fn sanitize_strips_bidi_path_traversal_control_chars_and_trailing_dots() {
        // Bidi characters (all required ranges)
        let with_bidi = "re\u{061C}po\u{200E}rt\u{200F}\u{202A}\u{202E}\u{2066}\u{2069}.pdf";
        assert_eq!(sanitize_preview_filename(with_bidi), "report.pdf");
        assert_eq!(
            validate_preview_attachment(with_bidi, "application/pdf", 1).unwrap(),
            "report.pdf"
        );

        // Path traversal neutralized
        let traversal = "../../etc/secret.pdf";
        let sanitized = validate_preview_attachment(traversal, "application/pdf", 1).unwrap();
        assert!(!sanitized.contains('/'));
        assert!(!sanitized.contains('\\'));
        assert!(!sanitized.starts_with('.'));
        assert!(sanitized.ends_with(".pdf"));

        // Windows backslash + trailing spaces/dots + control chars
        let weird = "  ..\\folder\\my\x07file.pdf...   ";
        let sanitized2 = validate_preview_attachment(weird, "application/pdf", 1).unwrap();
        assert!(!sanitized2.contains('\\'));
        assert!(!sanitized2.chars().any(char::is_control));
        assert!(sanitized2.ends_with(".pdf"));

        // Long filename preserves extension within 200-byte cap
        let long = format!("{}.pdf", "文".repeat(100));
        let truncated = validate_preview_attachment(&long, "application/pdf", 1).unwrap();
        assert!(truncated.len() <= MAX_FILENAME_BYTES);
        assert!(truncated.ends_with(".pdf"));
    }

    #[tokio::test]
    async fn chunk_zero_rejection_writes_nothing_to_disk() {
        let base = tempfile::tempdir().unwrap();
        let store = QuickLookStore::with_base_dir(base.path().to_path_buf());

        // 1. Over 32 MiB cap rejected at chunk 0 with zero disk write
        let err = stream_chunks_to_preview_file(
            &store,
            1,
            MAX_PREVIEW_BYTES,
            || false,
            |_offset| async {
                Ok(AttachmentChunk {
                    attachment: sample_attachment("huge.pdf", "application/pdf", MAX_PREVIEW_BYTES + 1),
                    offset: 0,
                    length: 0,
                    data: String::new(),
                    eof: true,
                })
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, UiErrorCode::Limit);
        assert_eq!(err.reason, "preview_too_large");
        assert!(store.current_session_dir().is_none());
        assert_eq!(fs::read_dir(base.path()).unwrap().count(), 0);

        // 2. Disallowed type rejected at chunk 0 with zero disk write
        let err = stream_chunks_to_preview_file(
            &store,
            1,
            MAX_PREVIEW_BYTES,
            || false,
            |_offset| async {
                Ok(AttachmentChunk {
                    attachment: sample_attachment("evil.html", "text/html", 12),
                    offset: 0,
                    length: 12,
                    data: base64::engine::general_purpose::STANDARD.encode(b"<html></html>"),
                    eof: true,
                })
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, UiErrorCode::Invalid);
        assert_eq!(err.reason, "preview_unsupported_type");
        assert!(store.current_session_dir().is_none());
        assert_eq!(fs::read_dir(base.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn multi_chunk_stream_writes_file_sets_0400_and_quarantine() {
        let base = tempfile::tempdir().unwrap();
        let store = QuickLookStore::with_base_dir(base.path().to_path_buf());
        let part1 = b"%PDF-1.7\nhello ";
        let part2 = b"world!\n%%EOF";
        let total = (part1.len() + part2.len()) as u64;

        let outcome = stream_chunks_to_preview_file(
            &store,
            2,
            MAX_PREVIEW_BYTES,
            || false,
            move |offset| {
                let att = sample_attachment("季度报告.pdf", "application/pdf", total);
                async move {
                    if offset == 0 {
                        Ok(AttachmentChunk {
                            attachment: att,
                            offset: 0,
                            length: part1.len() as u64,
                            data: base64::engine::general_purpose::STANDARD.encode(part1),
                            eof: false,
                        })
                    } else {
                        Ok(AttachmentChunk {
                            attachment: att,
                            offset: part1.len() as u64,
                            length: part2.len() as u64,
                            data: base64::engine::general_purpose::STANDARD.encode(part2),
                            eof: true,
                        })
                    }
                }
            },
        )
        .await
        .unwrap();

        let StreamOutcome::Ready {
            subdir, file_path, ..
        } = outcome
        else {
            panic!("expected Ready");
        };
        assert!(subdir.is_dir());
        assert_eq!(
            file_path.file_name().and_then(|n| n.to_str()),
            Some("季度报告.pdf")
        );
        let mut expected = Vec::new();
        expected.extend_from_slice(part1);
        expected.extend_from_slice(part2);
        assert_eq!(fs::read(&file_path).unwrap(), expected);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let file_mode = fs::symlink_metadata(&file_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o400, "preview file must be read-only 0o400");
            let sub_mode = fs::symlink_metadata(&subdir).unwrap().permissions().mode() & 0o777;
            assert_eq!(sub_mode, 0o700, "preview subdir must be 0o700");
        }

        #[cfg(target_os = "macos")]
        {
            let q = read_macos_quarantine(&file_path).expect("com.apple.quarantine must be set");
            assert!(
                q.starts_with("0081;") && q.ends_with(";Featherpost;"),
                "unexpected quarantine value: {q}"
            );
        }

        // Stage 3 cleanup removes session dir cleanly
        let session = store.current_session_dir().unwrap();
        assert!(session.exists());
        store.cleanup_session_dir();
        assert!(!session.exists());
    }

    #[tokio::test]
    async fn single_flight_cancellation_cleans_up_stale_subdir() {
        let base = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(QuickLookStore::with_base_dir(base.path().to_path_buf()));
        let gen = store.next_generation();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_for_fetch = calls.clone();
        let store_for_fetch = store.clone();

        let outcome = stream_chunks_to_preview_file(
            &store,
            2,
            MAX_PREVIEW_BYTES,
            || store.current_generation() != gen,
            move |offset| {
                let n = calls_for_fetch.fetch_add(1, Ordering::SeqCst);
                let att = sample_attachment("a.txt", "text/plain", 15);
                // Chunk 0 writes to disk creating a subdir; during chunk 1 a newer preview
                // bumps `generation`, so the stale task cancels and removes its subdir.
                if n == 1 {
                    let _ = store_for_fetch.next_generation();
                }
                async move {
                    let (payload, eof) = match n {
                        0 => (b"hello".as_slice(), false),
                        1 => (b"world".as_slice(), false),
                        _ => (b"!!!!!".as_slice(), true),
                    };
                    Ok(AttachmentChunk {
                        attachment: att,
                        offset,
                        length: payload.len() as u64,
                        data: base64::engine::general_purpose::STANDARD.encode(payload),
                        eof,
                    })
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(outcome, StreamOutcome::Cancelled);
        // Subdir was created for chunk 0 and MUST be cleaned up on cancellation!
        let session = store
            .current_session_dir()
            .expect("session dir should have been created after chunk 0");
        assert_eq!(fs::read_dir(session).unwrap().count(), 0);
    }

    #[test]
    fn stage4_startup_sweep_removes_dead_pid_dirs_and_keeps_live_and_symlinks() {
        let base = tempfile::tempdir().unwrap();
        let uid = current_uid();
        let my_pid = std::process::id();
        let dead_pid = 999_991u32;
        let alive_pid = 999_992u32;

        let dead_dir = base
            .path()
            .join(format!("{SESSION_DIR_PREFIX}{uid}-{dead_pid}-a1b2c3d4"));
        let alive_dir = base
            .path()
            .join(format!("{SESSION_DIR_PREFIX}{uid}-{alive_pid}-e5f60708"));
        let self_dir = base
            .path()
            .join(format!("{SESSION_DIR_PREFIX}{uid}-{my_pid}-11223344"));
        let other_dir = base.path().join("unrelated-dir");

        fs::create_dir(&dead_dir).unwrap();
        fs::write(dead_dir.join("stale.pdf"), b"x").unwrap();
        fs::create_dir(&alive_dir).unwrap();
        fs::create_dir(&self_dir).unwrap();
        fs::create_dir(&other_dir).unwrap();

        #[cfg(unix)]
        let symlink_target = {
            let target = base.path().join("real-target");
            fs::create_dir(&target).unwrap();
            let link = base
                .path()
                .join(format!("{SESSION_DIR_PREFIX}{uid}-999993-deadbeef"));
            std::os::unix::fs::symlink(&target, &link).unwrap();
            (target, link)
        };

        let removed =
            sweep_stale_preview_dirs_with(base.path(), uid, my_pid, |pid| pid == dead_pid || pid == 999_993);

        assert_eq!(removed, 1);
        assert!(!dead_dir.exists(), "dead PID dir must be removed");
        assert!(alive_dir.exists(), "live PID dir must be preserved");
        assert!(self_dir.exists(), "current process dir must be preserved");
        assert!(other_dir.exists(), "unrelated dir must be preserved");
        #[cfg(unix)]
        {
            assert!(symlink_target.0.exists(), "symlink target must never be deleted");
            assert!(symlink_target.1.symlink_metadata().is_ok(), "symlink itself must not be removed");
        }
    }
}
