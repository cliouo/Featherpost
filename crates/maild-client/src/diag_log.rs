//! 有界、脱敏、`0600` 权限轮转生产诊断日志（Phase 0' / STAB-3）。
//!
//! 解决 macOS Login Item / 后台进程 FD 2 重定向到 `/dev/null` 导致故障日志永久丢失的问题：
//! - 写入 `AppPaths::log_dir`（如 `agent.log` / `menu.log`），双文件大小轮转（默认 `2 × 5 MiB = 10 MiB` 上限）；
//! - Unix 强制目录 `0700`、日志文件 `0600`，拒绝跟随符号链接；
//! - 写盘前自动脱敏邮箱 PII、账户标识、Bearer 令牌与常见密钥键值，且绝不记录邮件正文；
//! - 交互运行 / 测试环境仍原样输出到 `stderr`，不破坏现有 CLI 与测试契约。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// 单个日志文件默认上限（5 MiB）；配合 `.1` 归档总计严格 ≤ 10 MiB。
pub const DEFAULT_MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// 单条日志行写入磁盘时的最大字节数，避免极端错误文本单条击穿文件配额。
const MAX_LINE_BYTES: usize = 2048;

static PROCESS_LOG: OnceLock<Mutex<RotatingLog>> = OnceLock::new();
static HEALTH: HealthCounters = HealthCounters::new();

/// 轻量进程健康计数（供生产诊断与自动化验收观测）。
pub struct HealthCounters {
    pub data_push_dropped: AtomicU64,
    pub poison_pills_quarantined: AtomicU64,
    pub mime_depth_degraded: AtomicU64,
    pub imap_timeouts: AtomicU64,
}

impl HealthCounters {
    const fn new() -> Self {
        Self {
            data_push_dropped: AtomicU64::new(0),
            poison_pills_quarantined: AtomicU64::new(0),
            mime_depth_degraded: AtomicU64::new(0),
            imap_timeouts: AtomicU64::new(0),
        }
    }

    pub fn record_data_push_dropped(&self) -> u64 {
        self.data_push_dropped.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn record_poison_pill_quarantined(&self) -> u64 {
        self.poison_pills_quarantined
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }

    pub fn record_mime_depth_degraded(&self) -> u64 {
        self.mime_depth_degraded.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn record_imap_timeout(&self) -> u64 {
        self.imap_timeouts.fetch_add(1, Ordering::Relaxed) + 1
    }
}

pub fn health() -> &'static HealthCounters {
    &HEALTH
}

/// 初始化当前进程的全局有界轮转日志文件（幂等，仅首次生效）。
pub fn init_process_log(log_dir: &Path, filename: &str) -> io::Result<()> {
    if PROCESS_LOG.get().is_some() {
        return Ok(());
    }
    let logger = RotatingLog::open(log_dir, filename, DEFAULT_MAX_FILE_BYTES)?;
    let _ = PROCESS_LOG.set(Mutex::new(logger));
    Ok(())
}

/// 通过 `AppPaths::discover().log_dir` 初始化当前进程的全局有界轮转日志文件（幂等）。
pub fn init_default_process_log(filename: &str) -> io::Result<()> {
    let paths = maild_paths::AppPaths::discover().map_err(io::Error::other)?;
    init_process_log(&paths.log_dir, filename)
}

/// 向已初始化的脱敏轮转日志与 `stderr` 同步输出一条诊断记录。
pub fn emit_line(message: &str) {
    if let Some(sink) = PROCESS_LOG.get() {
        if let Ok(mut guard) = sink.lock() {
            let _ = guard.write_line(message);
        }
    }
    eprintln!("{message}");
}

/// 仅向已初始化的脱敏轮转日志写入一条诊断记录（不写 `stderr`）。
pub fn write_file_only(message: &str) {
    if let Some(sink) = PROCESS_LOG.get() {
        if let Ok(mut guard) = sink.lock() {
            let _ = guard.write_line(message);
        }
    }
}

/// 双文件有界大小轮转日志（`<filename>` + `<filename>.1`）。
pub struct RotatingLog {
    active_path: PathBuf,
    archive_path: PathBuf,
    max_file_bytes: u64,
    current_len: u64,
    file: File,
}

impl RotatingLog {
    pub fn open(log_dir: &Path, filename: &str, max_file_bytes: u64) -> io::Result<Self> {
        if filename.is_empty()
            || filename.contains('/')
            || filename.contains('\\')
            || filename.contains("..")
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid log filename",
            ));
        }
        let max_file_bytes = max_file_bytes.max(64);
        ensure_secure_log_dir(log_dir)?;
        let active_path = log_dir.join(filename);
        let archive_path = log_dir.join(format!("{filename}.1"));
        let (file, current_len) = open_secure_log_file(&active_path, false)?;
        Ok(Self {
            active_path,
            archive_path,
            max_file_bytes,
            current_len,
            file,
        })
    }

    /// 脱敏、加时间戳并写入一行；达到单文件上限时自动轮转到 `.1`。
    pub fn write_line(&mut self, message: &str) -> io::Result<()> {
        let redacted = redact_log_line(message);
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut line = format!("[{ts}] {redacted}");
        let max_body = (self.max_file_bytes as usize)
            .saturating_sub(1)
            .min(MAX_LINE_BYTES);
        truncate_utf8(&mut line, max_body);
        line.push('\n');

        let line_len = line.len() as u64;
        if self.current_len > 0 && self.current_len.saturating_add(line_len) > self.max_file_bytes {
            self.rotate()?;
        }
        self.file.write_all(line.as_bytes())?;
        self.file.flush()?;
        self.current_len = self.current_len.saturating_add(line_len);
        Ok(())
    }

    pub fn active_path(&self) -> &Path {
        &self.active_path
    }

    pub fn archive_path(&self) -> &Path {
        &self.archive_path
    }

    fn rotate(&mut self) -> io::Result<()> {
        // 先检查归档目标不是符号链接，避免被诱导覆盖任意文件。
        if let Ok(meta) = fs::symlink_metadata(&self.archive_path) {
            if meta.file_type().is_symlink() {
                return Err(io::Error::other(
                    "refusing to overwrite symlink log archive",
                ));
            }
            #[cfg(windows)]
            let _ = fs::remove_file(&self.archive_path);
        }
        let _ = self.file.flush();
        fs::rename(&self.active_path, &self.archive_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(&self.archive_path, fs::Permissions::from_mode(0o600));
        }
        let (file, current_len) = open_secure_log_file(&self.active_path, true)?;
        self.file = file;
        self.current_len = current_len;
        Ok(())
    }
}

fn ensure_secure_log_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return Err(io::Error::other("log directory must be a real directory"));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
                if meta.uid() != unsafe { libc::geteuid() } {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "log directory is not owned by current user",
                    ));
                }
                if meta.mode() & 0o077 != 0 {
                    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
                }
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = dir.parent() {
                if !parent.as_os_str().is_empty() && !parent.exists() {
                    fs::create_dir_all(parent)?;
                }
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                fs::DirBuilder::new().mode(0o700).create(dir)?;
            }
            #[cfg(not(unix))]
            {
                fs::create_dir_all(dir)?;
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn open_secure_log_file(path: &Path, truncate: bool) -> io::Result<(File, u64)> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.is_file() || meta.file_type().is_symlink() {
            return Err(io::Error::other("log target must be a regular file"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if meta.uid() != unsafe { libc::geteuid() } {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "log file is not owned by current user",
                ));
            }
        }
    }
    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    if truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    Ok((file, len))
}

fn truncate_utf8(value: &mut String, max_bytes: usize) {
    if value.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
}

/// 脱敏一条日志文本：
/// 1. 剥离控制字符与换行（防日志注入）；
/// 2. 脱敏所有邮箱地址（`local@domain` → `[redacted-email]`）；
/// 3. 脱敏 `账户 <id>` / `account=<id>` / `account: <id>` 中的账户标识；
/// 4. 脱敏 `Bearer <tok>` 及 `password`/`token`/`secret`/`authorization` 等敏感字段值。
pub fn redact_log_line(raw: &str) -> String {
    // 1. 折叠换行与控制字符。
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch == '\n' || ch == '\r' || ch == '\t' {
                ' '
            } else if ch.is_control() {
                '?'
            } else {
                ch
            }
        })
        .collect();

    // 2. 脱敏邮箱地址。
    let step1 = redact_emails(&cleaned);
    // 3. 脱敏中文 `账户 <name>` 模式。
    let step2 = redact_labeled_value(&step1, "账户 ", "[redacted-account]");
    // 4. 脱敏 Bearer 令牌与常见密钥键值。
    redact_sensitive_kv(&step2)
}

fn is_email_local_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'.' | b'_'
                | b'%'
                | b'+'
                | b'-'
                | b'!'
                | b'#'
                | b'$'
                | b'&'
                | b'\''
                | b'*'
                | b'/'
                | b'='
                | b'?'
                | b'^'
                | b'`'
                | b'{'
                | b'|'
                | b'}'
                | b'~'
        )
}

fn is_email_domain_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'.' || b == b'-'
}

fn redact_emails(input: &str) -> String {
    if !input.contains('@') {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut emitted = 0usize;
    let mut i = 0usize;

    while i < len {
        if bytes[i] != b'@' {
            i += 1;
            continue;
        }
        // 向左扩展 local-part（必须在 emitted 之后）。
        let mut local_start = i;
        while local_start > emitted && is_email_local_byte(bytes[local_start - 1]) {
            local_start -= 1;
        }
        // 向右扩展 domain。
        let mut domain_end = i + 1;
        while domain_end < len && is_email_domain_byte(bytes[domain_end]) {
            domain_end += 1;
        }
        // 去掉域名末尾误吞的标点 `.` / `-`。
        while domain_end > i + 1 && matches!(bytes[domain_end - 1], b'.' | b'-') {
            domain_end -= 1;
        }
        let has_local = local_start < i;
        let domain = &bytes[i + 1..domain_end];
        let has_domain = domain.len() >= 3 && domain.contains(&b'.') && domain[0] != b'.';

        if has_local && has_domain {
            out.push_str(&input[emitted..local_start]);
            out.push_str("[redacted-email]");
            emitted = domain_end;
            i = domain_end;
        } else {
            i += 1;
        }
    }
    out.push_str(&input[emitted..]);
    out
}

fn is_value_delimiter(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            ':' | '：' | ',' | '，' | ';' | '；' | ')' | ']' | '}' | '"' | '\'' | '>'
        )
}

fn redact_labeled_value(input: &str, label: &str, replacement: &str) -> String {
    if !input.contains(label) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some((before, after)) = rest.split_once(label) {
        out.push_str(before);
        out.push_str(label);
        if after.starts_with('[') {
            // 已经被脱敏（例如 `[redacted-email]`），保持原样。
            rest = after;
            continue;
        }
        let end = after
            .char_indices()
            .find(|(_, ch)| is_value_delimiter(*ch))
            .map(|(idx, _)| idx)
            .unwrap_or(after.len());
        if end == 0 {
            rest = after;
        } else {
            out.push_str(replacement);
            rest = &after[end..];
        }
    }
    out.push_str(rest);
    out
}

fn redact_sensitive_kv(input: &str) -> String {
    const KEYS: &[(&str, &str)] = &[
        ("bearer ", "[redacted-token]"),
        ("authorization:", "[redacted-secret]"),
        ("authorization=", "[redacted-secret]"),
        ("access_token=", "[redacted-token]"),
        ("access_token:", "[redacted-token]"),
        ("refresh_token=", "[redacted-token]"),
        ("refresh_token:", "[redacted-token]"),
        ("password=", "[redacted-secret]"),
        ("password:", "[redacted-secret]"),
        ("passwd=", "[redacted-secret]"),
        ("secret=", "[redacted-secret]"),
        ("secret:", "[redacted-secret]"),
        ("token=", "[redacted-token]"),
        ("token:", "[redacted-token]"),
        ("account=", "[redacted-account]"),
        ("account:", "[redacted-account]"),
    ];

    let mut current = input.to_string();
    for &(key, replacement) in KEYS {
        current = redact_case_insensitive_key(&current, key, replacement);
    }
    current
}

fn redact_case_insensitive_key(input: &str, key_lower: &str, replacement: &str) -> String {
    let lower = input.to_ascii_lowercase();
    if !lower.contains(key_lower) {
        return input.to_string();
    }
    let key_len = key_lower.len();
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    while pos < input.len() {
        let Some(rel) = lower[pos..].find(key_lower) else {
            out.push_str(&input[pos..]);
            break;
        };
        let match_start = pos + rel;
        let match_end = match_start + key_len;
        // 要求 key 位于词边界（行首或非字母数字下划线之后），避免误伤普通英文单词。
        let at_word_boundary = match_start == 0
            || !input.as_bytes()[match_start - 1].is_ascii_alphanumeric()
                && input.as_bytes()[match_start - 1] != b'_';
        if !at_word_boundary {
            out.push_str(&input[pos..match_end]);
            pos = match_end;
            continue;
        }
        out.push_str(&input[pos..match_end]);
        let mut val_start = match_end;
        // 允许冒号后跟空格，例如 `Authorization: Bearer ...` 或 `account: foo`
        while val_start < input.len() && input.as_bytes()[val_start] == b' ' {
            out.push(' ');
            val_start += 1;
        }
        if input[val_start..].starts_with('[') {
            pos = val_start;
            continue;
        }
        let val_end = input[val_start..]
            .char_indices()
            .find(|(_, ch)| is_value_delimiter(*ch))
            .map(|(idx, _)| val_start + idx)
            .unwrap_or(input.len());
        if val_end > val_start {
            out.push_str(replacement);
            pos = val_end;
        } else {
            pos = val_start;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_emails_accounts_and_secrets_without_losing_diagnostic_context() {
        let line = "[maild/receive] 账户 alice.smith+work@example.com: IMAP 同步失败 (account=personal_box, Bearer eyJhbGciOi.secret.sig, password=hunter2)";
        let redacted = redact_log_line(line);
        assert!(!redacted.contains("alice.smith"), "{redacted}");
        assert!(!redacted.contains("example.com"), "{redacted}");
        assert!(!redacted.contains("personal_box"), "{redacted}");
        assert!(!redacted.contains("eyJhbGciOi"), "{redacted}");
        assert!(!redacted.contains("hunter2"), "{redacted}");
        assert!(redacted.contains("[redacted-email]"), "{redacted}");
        assert!(redacted.contains("[redacted-account]"), "{redacted}");
        assert!(redacted.contains("[redacted-token]"), "{redacted}");
        assert!(redacted.contains("[redacted-secret]"), "{redacted}");
        assert!(redacted.contains("IMAP 同步失败"), "{redacted}");

        // 中文账户名同样脱敏
        let zh = redact_log_line("[maild/receive] 账户 工作邮箱: 连接断开");
        assert!(!zh.contains("工作邮箱"), "{zh}");
        assert!(zh.contains("账户 [redacted-account]: 连接断开"), "{zh}");
    }

    #[test]
    fn rotating_log_enforces_size_cap_redacts_pii_and_sets_0600_on_unix() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("logs");
        let max_file_bytes = 512u64;
        let mut log = RotatingLog::open(&log_dir, "agent.log", max_file_bytes).unwrap();

        for i in 0..40 {
            log.write_line(&format!(
                "[maild/receive] 账户 secret.user{i}@corp.example.org: event #{i} refresh_token=tok_{i}_secret"
            ))
            .unwrap();
        }

        let active_meta = fs::metadata(log.active_path()).unwrap();
        let archive_meta = fs::metadata(log.archive_path()).unwrap();
        assert!(
            active_meta.len() <= max_file_bytes,
            "active log {} exceeded cap {max_file_bytes}",
            active_meta.len()
        );
        assert!(
            archive_meta.len() <= max_file_bytes,
            "archive log {} exceeded cap {max_file_bytes}",
            archive_meta.len()
        );
        assert!(
            active_meta.len() + archive_meta.len() <= max_file_bytes * 2,
            "total log size exceeded 2x cap"
        );

        let combined = format!(
            "{}\n{}",
            fs::read_to_string(log.archive_path()).unwrap(),
            fs::read_to_string(log.active_path()).unwrap()
        );
        assert!(!combined.contains("secret.user"), "{combined}");
        assert!(!combined.contains("corp.example.org"), "{combined}");
        assert!(!combined.contains("tok_"), "{combined}");
        assert!(combined.contains("[redacted-email]"), "{combined}");
        assert!(combined.contains("[redacted-token]"), "{combined}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(&log_dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(active_meta.permissions().mode() & 0o777, 0o600);
            assert_eq!(archive_meta.permissions().mode() & 0o777, 0o600);
        }
    }
}
