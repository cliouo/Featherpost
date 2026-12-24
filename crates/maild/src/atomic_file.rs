//! atomic_file：受管私有文件的形状校验与原子发布（`accounts.toml` 与 `credentials.vault` 共用）。
//!
//! 安全不变量：
//! - 仅允许普通文件、非符号链接、单硬链接、当前 UID 拥有、Unix 权限 0600；
//! - 读取使用 `O_NOFOLLOW`（Windows `FILE_FLAG_OPEN_REPARSE_POINT`）并对打开的文件描述符
//!   复验 `fstat`（含 Unix `dev`/`ino` 一致性）与严格字节上限，阻断 TOCTOU 符号链接替换与超大文件 DoS；
//! - 原子发布要求父目录为当前用户独占的非符号链接目录（Unix `0700`），同目录以 `O_CREAT|O_EXCL|O_NOFOLLOW`
//!   创建 0600 随机临时文件 → `write_all` → `sync_all` → `rename` → `sync_dir`；
//! - 明确区分 `rename` 前失败（确定未替换目标，可清理临时文件）与 `PostRenameSyncFailed`
//!   （目标可能已替换，绝不可假定未落盘）。

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum AtomicFileError {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    /// `rename` 已将新文件替换到位，但后续父目录 `fsync` 失败。
    PostRenameSyncFailed {
        path: PathBuf,
        source: io::Error,
    },
    UnsafeShape {
        path: PathBuf,
        reason: String,
    },
    TooLarge {
        path: PathBuf,
        size: u64,
        limit: u64,
    },
    InvalidPath(String),
}

impl AtomicFileError {
    /// 仅当可以确定 `rename` 尚未替换目标文件时返回 `true`。
    pub fn is_definitely_pre_rename(&self) -> bool {
        !matches!(self, AtomicFileError::PostRenameSyncFailed { .. })
    }
}

impl fmt::Display for AtomicFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AtomicFileError::Io { path, source } => {
                write!(f, "访问受管私有文件 {path:?} 失败: {source}")
            }
            AtomicFileError::PostRenameSyncFailed { path, source } => {
                write!(f, "受管文件已替换但同步父目录 {path:?} 失败: {source}")
            }
            AtomicFileError::UnsafeShape { path, reason } => {
                write!(f, "受管路径 {path:?} 形状不安全: {reason}")
            }
            AtomicFileError::TooLarge { path, size, limit } => {
                write!(
                    f,
                    "受管文件 {path:?} 体积 {size} 字节超过上限 {limit} 字节"
                )
            }
            AtomicFileError::InvalidPath(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for AtomicFileError {}

/// 文件形状检查：普通文件、非符号链接、单硬链接、当前用户、0600。
pub fn check_private_file_metadata(
    path: &Path,
    metadata: &fs::Metadata,
) -> Result<(), AtomicFileError> {
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(AtomicFileError::UnsafeShape {
            path: path.to_path_buf(),
            reason: "必须是普通文件且不能是符号链接".into(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        if metadata.nlink() != 1 {
            return Err(AtomicFileError::UnsafeShape {
                path: path.to_path_buf(),
                reason: format!("必须只有单个硬链接（当前 {}）", metadata.nlink()),
            });
        }
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(AtomicFileError::UnsafeShape {
                path: path.to_path_buf(),
                reason: "owner 必须是当前用户".into(),
            });
        }
        let mode = metadata.permissions().mode();
        if mode & 0o177 != 0 {
            return Err(AtomicFileError::UnsafeShape {
                path: path.to_path_buf(),
                reason: format!("权限必须是 0600（当前 {:o}）", mode & 0o777),
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(AtomicFileError::UnsafeShape {
                path: path.to_path_buf(),
                reason: "不能是重解析点或符号链接".into(),
            });
        }
    }
    Ok(())
}

/// 私有父目录校验：非符号链接目录、当前用户拥有且独占（Unix `0700`）。
pub fn check_private_dir(dir: &Path) -> Result<(), AtomicFileError> {
    let metadata = fs::symlink_metadata(dir).map_err(|source| AtomicFileError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(AtomicFileError::UnsafeShape {
            path: dir.to_path_buf(),
            reason: "父目录必须是非符号链接目录".into(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.permissions().mode() & 0o077 != 0
        {
            return Err(AtomicFileError::UnsafeShape {
                path: dir.to_path_buf(),
                reason: "父目录必须由当前用户独占（0700）".into(),
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(AtomicFileError::UnsafeShape {
                path: dir.to_path_buf(),
                reason: "父目录不能是重解析点或符号链接".into(),
            });
        }
    }
    Ok(())
}

/// 目录锁父目录校验（与 `DatabaseLock::validate_unix_owned_directory` 同口径）：
/// 非符号链接目录、当前用户拥有且不可被组或其他用户写入（Unix `0o022`）。
pub fn check_lock_parent_dir(dir: &Path) -> Result<(), AtomicFileError> {
    let metadata = fs::symlink_metadata(dir).map_err(|source| AtomicFileError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(AtomicFileError::UnsafeShape {
            path: dir.to_path_buf(),
            reason: "父目录必须是非符号链接目录".into(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.permissions().mode() & 0o022 != 0
        {
            return Err(AtomicFileError::UnsafeShape {
                path: dir.to_path_buf(),
                reason: "父目录必须由当前用户拥有且不可被其他用户写入".into(),
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(AtomicFileError::UnsafeShape {
                path: dir.to_path_buf(),
                reason: "父目录不能是重解析点或符号链接".into(),
            });
        }
    }
    Ok(())
}

/// 无符号链接跟随读取私有文件并强制字节上限。
///
/// 文件不存在返回 `Ok(None)`；符号链接、目录、多硬链接、宽权限、非当前用户拥有或超限均 fail-closed。
pub fn read_private_file(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>, AtomicFileError> {
    let lstat_meta = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(AtomicFileError::Io {
                path: path.to_path_buf(),
                source,
            })
        }
    };
    check_private_file_metadata(path, &lstat_meta)?;
    if lstat_meta.len() > max_bytes {
        return Err(AtomicFileError::TooLarge {
            path: path.to_path_buf(),
            size: lstat_meta.len(),
            limit: max_bytes,
        });
    }

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }

    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            #[cfg(unix)]
            if source.raw_os_error() == Some(libc::ELOOP) {
                return Err(AtomicFileError::UnsafeShape {
                    path: path.to_path_buf(),
                    reason: "必须是普通文件且不能是符号链接".into(),
                });
            }
            return Err(AtomicFileError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    let fd_meta = file.metadata().map_err(|source| AtomicFileError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    check_private_file_metadata(path, &fd_meta)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if fd_meta.dev() != lstat_meta.dev() || fd_meta.ino() != lstat_meta.ino() {
            return Err(AtomicFileError::UnsafeShape {
                path: path.to_path_buf(),
                reason: "打开文件期间检测到路径被替换".into(),
            });
        }
    }
    if fd_meta.len() > max_bytes {
        return Err(AtomicFileError::TooLarge {
            path: path.to_path_buf(),
            size: fd_meta.len(),
            limit: max_bytes,
        });
    }

    let cap = usize::try_from(fd_meta.len().min(max_bytes)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(cap);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| AtomicFileError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() as u64 > max_bytes {
        return Err(AtomicFileError::TooLarge {
            path: path.to_path_buf(),
            size: bytes.len() as u64,
            limit: max_bytes,
        });
    }
    Ok(Some(bytes))
}

/// 严格要求父目录也满足 `0700` 私有非符号链接目录前提后读取私有文件。
///
/// 若父目录本身尚不存在（空安装），返回 `Ok(None)`；若父目录存在但权限过宽或为符号链接，fail-closed。
pub fn read_private_file_in_private_dir(
    path: &Path,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, AtomicFileError> {
    let parent = require_parent(path)?;
    match fs::symlink_metadata(parent) {
        Ok(_) => check_private_dir(parent)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(AtomicFileError::Io {
                path: parent.to_path_buf(),
                source,
            })
        }
    }
    read_private_file(path, max_bytes)
}

/// 同目录独占随机临时文件（`0600` + `O_NOFOLLOW`）→ `write_all` → `sync_all` → 原子 `rename` → `sync_dir`。
pub fn publish_atomically(target: &Path, body: &[u8]) -> Result<(), AtomicFileError> {
    let parent = require_parent(target)?;
    let file_name = target
        .file_name()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| AtomicFileError::InvalidPath(format!("受管文件路径缺少文件名: {target:?}")))?;
    check_private_dir(parent)?;

    if let Ok(target_meta) = fs::symlink_metadata(target) {
        if target_meta.file_type().is_symlink() {
            return Err(AtomicFileError::UnsafeShape {
                path: target.to_path_buf(),
                reason: "目标文件不能是符号链接".into(),
            });
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
            if target_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(AtomicFileError::UnsafeShape {
                    path: target.to_path_buf(),
                    reason: "目标文件不能是重解析点或符号链接".into(),
                });
            }
        }
    }

    let temp = unique_temp_path(parent, file_name)?;
    if let Err(error) = publish_via_temp(&temp, target, parent, body) {
        if error.is_definitely_pre_rename() {
            let _ = fs::remove_file(&temp);
        }
        return Err(error);
    }
    Ok(())
}

/// 在已校验的 `0700` 私有同目录内重命名私有文件并同步父目录（如归档孤立 `credentials.vault`）。
pub fn rename_private_file(from: &Path, to: &Path) -> Result<(), AtomicFileError> {
    let from_parent = require_parent(from)?;
    let to_parent = require_parent(to)?;
    if from_parent != to_parent {
        return Err(AtomicFileError::InvalidPath(
            "私有文件重命名必须在同一父目录内进行".into(),
        ));
    }
    check_private_dir(from_parent)?;

    let from_meta = fs::symlink_metadata(from).map_err(|source| AtomicFileError::Io {
        path: from.to_path_buf(),
        source,
    })?;
    check_private_file_metadata(from, &from_meta)?;

    if let Ok(to_meta) = fs::symlink_metadata(to) {
        if to_meta.file_type().is_symlink() {
            return Err(AtomicFileError::UnsafeShape {
                path: to.to_path_buf(),
                reason: "归档目标不能是符号链接".into(),
            });
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
            if to_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(AtomicFileError::UnsafeShape {
                    path: to.to_path_buf(),
                    reason: "归档目标不能是重解析点或符号链接".into(),
                });
            }
        }
    }

    fs::rename(from, to).map_err(|source| AtomicFileError::Io {
        path: to.to_path_buf(),
        source,
    })?;
    sync_dir(from_parent).map_err(|source| AtomicFileError::PostRenameSyncFailed {
        path: from_parent.to_path_buf(),
        source,
    })
}

fn require_parent(path: &Path) -> Result<&Path, AtomicFileError> {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| AtomicFileError::InvalidPath(format!("受管文件路径缺少父目录: {path:?}")))
}

fn unique_temp_path(
    parent: &Path,
    file_name: &std::ffi::OsStr,
) -> Result<PathBuf, AtomicFileError> {
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).map_err(|error| AtomicFileError::Io {
        path: parent.to_path_buf(),
        source: io::Error::other(format!("系统随机源不可用: {error}")),
    })?;
    let mut hex = String::with_capacity(32);
    for byte in random {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    let mut name = OsString::from(".");
    name.push(file_name);
    name.push(".tmp-");
    name.push(&hex);
    Ok(parent.join(name))
}

fn publish_via_temp(
    temp: &Path,
    target: &Path,
    parent: &Path,
    body: &[u8],
) -> Result<(), AtomicFileError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }

    let mut file = options.open(temp).map_err(|source| AtomicFileError::Io {
        path: temp.to_path_buf(),
        source,
    })?;
    file.write_all(body).map_err(|source| AtomicFileError::Io {
        path: temp.to_path_buf(),
        source,
    })?;
    file.sync_all().map_err(|source| AtomicFileError::Io {
        path: temp.to_path_buf(),
        source,
    })?;
    drop(file);

    fs::rename(temp, target).map_err(|source| AtomicFileError::Io {
        path: target.to_path_buf(),
        source,
    })?;
    sync_dir(parent).map_err(|source| AtomicFileError::PostRenameSyncFailed {
        path: parent.to_path_buf(),
        source,
    })
}

#[cfg(test)]
static INJECT_SYNC_DIR_ERROR_DIRS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, usize>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
pub(crate) fn inject_post_rename_sync_dir_error_for(dir: &Path) {
    inject_post_rename_sync_dir_error_after_skips_for(dir, 0);
}

#[cfg(test)]
pub(crate) fn inject_post_rename_sync_dir_error_after_skips_for(dir: &Path, skips: usize) {
    INJECT_SYNC_DIR_ERROR_DIRS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
        .lock()
        .unwrap()
        .insert(dir.to_path_buf(), skips);
}

#[cfg(test)]
pub(crate) fn clear_injected_sync_dir_error_for(dir: &Path) {
    if let Some(map) = INJECT_SYNC_DIR_ERROR_DIRS.get() {
        map.lock().unwrap().remove(dir);
    }
}

pub fn sync_dir(dir: &Path) -> Result<(), io::Error> {
    #[cfg(test)]
    if let Some(map) = INJECT_SYNC_DIR_ERROR_DIRS.get() {
        let mut guard = map.lock().unwrap();
        if let Some(remaining_skips) = guard.get_mut(dir) {
            if *remaining_skips == 0 {
                return Err(io::Error::other("injected post-rename sync_dir failure"));
            }
            *remaining_skips -= 1;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir)?;
        file.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn private_dir(root: &Path) -> PathBuf {
        let dir = root.join("private");
        fs::create_dir(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        dir
    }

    #[test]
    fn publish_and_read_roundtrip_and_missing_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = private_dir(tmp.path());
        let file = dir.join("secret.bin");

        assert!(read_private_file_in_private_dir(&file, 1024)
            .unwrap()
            .is_none());
        assert!(
            read_private_file_in_private_dir(&tmp.path().join("absent-dir/secret.bin"), 1024)
                .unwrap()
                .is_none()
        );

        publish_atomically(&file, b"payload-v1").unwrap();
        assert_eq!(
            read_private_file_in_private_dir(&file, 1024).unwrap(),
            Some(b"payload-v1".to_vec())
        );

        publish_atomically(&file, b"payload-v2").unwrap();
        assert_eq!(
            read_private_file_in_private_dir(&file, 1024).unwrap(),
            Some(b"payload-v2".to_vec())
        );

        // Size cap enforced fail-closed.
        assert!(matches!(
            read_private_file_in_private_dir(&file, 4),
            Err(AtomicFileError::TooLarge {
                size: 10,
                limit: 4,
                ..
            })
        ));
    }

    #[test]
    fn post_rename_sync_failure_is_distinguished_from_pre_rename_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = private_dir(tmp.path());
        let file = dir.join("data.bin");

        inject_post_rename_sync_dir_error_for(&dir);
        let err = publish_atomically(&file, b"committed").unwrap_err();
        clear_injected_sync_dir_error_for(&dir);
        assert!(matches!(err, AtomicFileError::PostRenameSyncFailed { .. }));
        assert!(!err.is_definitely_pre_rename());
        assert_eq!(fs::read(&file).unwrap(), b"committed");

        // Pre-rename failure (parent missing) is pre-rename and leaves no temp file.
        let missing_target = tmp.path().join("does-not-exist/data.bin");
        let err = publish_atomically(&missing_target, b"x").unwrap_err();
        assert!(err.is_definitely_pre_rename());
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_modes_symlinks_hardlinks_and_loose_dirs_fail_closed() {
        use std::os::unix::fs::{symlink, PermissionsExt as _};

        let tmp = tempfile::tempdir().unwrap();
        let dir = private_dir(tmp.path());
        let file = dir.join("vault.bin");
        publish_atomically(&file, b"ok").unwrap();

        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // 0644 rejected
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            read_private_file_in_private_dir(&file, 1024),
            Err(AtomicFileError::UnsafeShape { .. })
        ));
        // 0700 (executable bit) rejected
        fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(
            read_private_file_in_private_dir(&file, 1024),
            Err(AtomicFileError::UnsafeShape { .. })
        ));
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();

        // Hardlink rejected
        let hard = dir.join("vault.hard");
        fs::hard_link(&file, &hard).unwrap();
        assert!(matches!(
            read_private_file_in_private_dir(&file, 1024),
            Err(AtomicFileError::UnsafeShape { .. })
        ));
        fs::remove_file(&hard).unwrap();

        // Symlink file rejected on read and publish
        let link = dir.join("vault.link");
        symlink(&file, &link).unwrap();
        assert!(matches!(
            read_private_file_in_private_dir(&link, 1024),
            Err(AtomicFileError::UnsafeShape { .. })
        ));
        assert!(matches!(
            publish_atomically(&link, b"nope"),
            Err(AtomicFileError::UnsafeShape { .. })
        ));
        fs::remove_file(&link).unwrap();

        // Symlink parent dir rejected
        let dir_link = tmp.path().join("dir-link");
        symlink(&dir, &dir_link).unwrap();
        assert!(matches!(
            read_private_file_in_private_dir(&dir_link.join("vault.bin"), 1024),
            Err(AtomicFileError::UnsafeShape { .. })
        ));
        assert!(matches!(
            publish_atomically(&dir_link.join("new.bin"), b"nope"),
            Err(AtomicFileError::UnsafeShape { .. })
        ));

        // 0755 parent dir rejected on both read_in_private_dir and publish
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            read_private_file_in_private_dir(&file, 1024),
            Err(AtomicFileError::UnsafeShape { .. })
        ));
        assert!(matches!(
            publish_atomically(&file, b"nope"),
            Err(AtomicFileError::UnsafeShape { .. })
        ));
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

        // Rename private file archives cleanly within the same 0700 directory.
        let archived = dir.join("vault.bin.orphaned");
        rename_private_file(&file, &archived).unwrap();
        assert!(!file.exists());
        assert_eq!(
            read_private_file_in_private_dir(&archived, 1024).unwrap(),
            Some(b"ok".to_vec())
        );
    }
}
