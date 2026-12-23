//! 毒信持久化隔离（Phase 0' / STAB-1）：零数据库迁移。
//!
//! 在调用 `mailparse::parse_mail` 解析 `(account, folder, uid)` 原始字节之前，在数据目录的
//! `.parse-guard/` 下原子写入轻量 `in_flight` 标记文件（Unix `0600`，文件名仅含 SHA-256 哈希，
//! 不含账户名或文件夹名 PII）；解析完成并投递后清除。
//!
//! 若进程在解析某封恶意/畸形报文时发生不可捕获的崩溃（如栈溢出 abort、OOM、原生库崩溃），
//! 下次重启重连再次遇到同一 `(account, folder, uid)` 时会命中既有 `in_flight` 标记：
//! 将该 UID 永久记入有界 `quarantined` 列表，跳过完整 MIME 解析并降级存储，使同步游标
//! 正常前进，彻底打破重启崩溃循环。

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use cordis::Service;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

const GUARD_DIR_NAME: &str = ".parse-guard";
const MAX_QUARANTINED_PER_FOLDER: usize = 256;
const MAX_STATE_FILE_BYTES: u64 = 32 * 1024;

/// 解析某封邮件前的隔离判定。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParseDisposition {
    /// 未命中崩溃遗留标记：允许正常解析（仍受深度预扫描保护）。
    Proceed,
    /// 命中上一次崩溃遗留的 `in_flight` 标记或已隔离集合：禁止调用完整 MIME 解析，走安全降级。
    Quarantined,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct FolderGuardState {
    in_flight: Option<u32>,
    #[serde(default)]
    quarantined: Vec<u32>,
}

/// 进程级毒信隔离存储（挂载在数据库同目录的 `.parse-guard/`，或由测试经 `Context` 显式注入）。
#[derive(Clone, Debug)]
pub struct ParseGuard {
    root: PathBuf,
}

impl Service for ParseGuard {
    fn name(&self) -> &'static str {
        "receive.parse-guard"
    }
}

impl ParseGuard {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// 依据 `Store::db_path` 推导同目录下的 `.parse-guard/`；内存库（空路径）返回 `None`。
    pub fn from_db_path(db_path: &str) -> Option<Self> {
        if db_path.is_empty() {
            return None;
        }
        let parent = Path::new(db_path).parent()?;
        if parent.as_os_str().is_empty() {
            return None;
        }
        Some(Self::new(parent.join(GUARD_DIR_NAME)))
    }

    /// 解析开始前调用：检测是否命中上次崩溃遗留的同 UID 标记，否则原子写入 `in_flight = Some(uid)`。
    pub fn begin_parse(&self, account: &str, folder: &str, uid: u32) -> ParseDisposition {
        let mut state = self.read_state(account, folder).unwrap_or_default();
        if state.in_flight == Some(uid) || state.quarantined.contains(&uid) {
            state.in_flight = None;
            if !state.quarantined.contains(&uid) {
                state.quarantined.push(uid);
                if state.quarantined.len() > MAX_QUARANTINED_PER_FOLDER {
                    let drop_count = state.quarantined.len() - MAX_QUARANTINED_PER_FOLDER;
                    state.quarantined.drain(..drop_count);
                }
            }
            let _ = self.write_state(account, folder, &state, true);
            return ParseDisposition::Quarantined;
        }
        state.in_flight = Some(uid);
        let _ = self.write_state(account, folder, &state, false);
        ParseDisposition::Proceed
    }

    /// 解析并落库/投递完成后调用：清除 `in_flight`；若无隔离记录则删除文件，稳态零残留。
    pub fn finish_parse(&self, account: &str, folder: &str, uid: u32) {
        let Some(mut state) = self.read_state(account, folder) else {
            return;
        };
        if state.in_flight != Some(uid) {
            return;
        }
        state.in_flight = None;
        if state.quarantined.is_empty() {
            let path = self.state_path(account, folder);
            let _ = fs::remove_file(path);
        } else {
            let _ = self.write_state(account, folder, &state, false);
        }
    }

    /// 显式写入某 `(account, folder, uid)` 的 `in_flight` 标记（用于故障恢复测试与重启模拟）。
    pub fn mark_in_flight(&self, account: &str, folder: &str, uid: u32) -> std::io::Result<()> {
        let mut state = self.read_state(account, folder).unwrap_or_default();
        state.in_flight = Some(uid);
        self.write_state(account, folder, &state, true)
    }

    /// 检查某 `(account, folder, uid)` 是否已被标记为隔离。
    pub fn is_quarantined(&self, account: &str, folder: &str, uid: u32) -> bool {
        self.read_state(account, folder)
            .is_some_and(|state| state.quarantined.contains(&uid))
    }

    fn state_path(&self, account: &str, folder: &str) -> PathBuf {
        let mut hasher = Sha256::new();
        hasher.update(account.as_bytes());
        hasher.update([0u8]);
        hasher.update(folder.as_bytes());
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(32);
        for byte in digest.iter().take(16) {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        self.root.join(format!("guard-{hex}.json"))
    }

    fn ensure_root(&self) -> std::io::Result<()> {
        match fs::symlink_metadata(&self.root) {
            Ok(meta) => {
                if !meta.is_dir() || meta.file_type().is_symlink() {
                    return Err(std::io::Error::other(
                        "parse guard root must be a directory",
                    ));
                }
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt as _;
                    fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(&self.root)?;
                }
                #[cfg(not(unix))]
                {
                    fs::create_dir_all(&self.root)?;
                }
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn read_state(&self, account: &str, folder: &str) -> Option<FolderGuardState> {
        let path = self.state_path(account, folder);
        let meta = fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > MAX_STATE_FILE_BYTES {
            return None;
        }
        let bytes = fs::read(&path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn write_state(
        &self,
        account: &str,
        folder: &str,
        state: &FolderGuardState,
        sync: bool,
    ) -> std::io::Result<()> {
        self.ensure_root()?;
        let target = self.state_path(account, folder);
        if let Ok(meta) = fs::symlink_metadata(&target) {
            if meta.file_type().is_symlink() {
                return Err(std::io::Error::other("refusing to overwrite symlink"));
            }
        }
        let payload = serde_json::to_vec(state).map_err(std::io::Error::other)?;
        let mut temp = tempfile::Builder::new()
            .prefix(".guard-")
            .suffix(".tmp")
            .tempfile_in(&self.root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            temp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        temp.write_all(&payload)?;
        if sync {
            temp.as_file().sync_all()?;
        }
        temp.persist(&target).map_err(|error| error.error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crashed_in_flight_uid_is_quarantined_on_next_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let guard = ParseGuard::new(dir.path().join(".parse-guard"));

        // 正常流程：开始 → 完成，稳态不留文件。
        assert_eq!(
            guard.begin_parse("alice@example.com", "INBOX", 10),
            ParseDisposition::Proceed
        );
        guard.finish_parse("alice@example.com", "INBOX", 10);
        assert!(!guard.is_quarantined("alice@example.com", "INBOX", 10));

        // 模拟 UID 11 解析中途崩溃（未调用 finish_parse）。
        assert_eq!(
            guard.begin_parse("alice@example.com", "INBOX", 11),
            ParseDisposition::Proceed
        );

        // 重启后再次遇到 UID 11：命中残留标记 → 立即隔离。
        assert_eq!(
            guard.begin_parse("alice@example.com", "INBOX", 11),
            ParseDisposition::Quarantined
        );
        assert!(guard.is_quarantined("alice@example.com", "INBOX", 11));

        // UID 12 不受影响，照常解析。
        assert_eq!(
            guard.begin_parse("alice@example.com", "INBOX", 12),
            ParseDisposition::Proceed
        );
        guard.finish_parse("alice@example.com", "INBOX", 12);

        // 再次遇到 UID 11 仍保持隔离。
        assert_eq!(
            guard.begin_parse("alice@example.com", "INBOX", 11),
            ParseDisposition::Quarantined
        );

        // 文件名不含明文邮箱 PII。
        for entry in fs::read_dir(dir.path().join(".parse-guard")).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.contains("alice"), "filename leaked PII: {name}");
            assert!(!name.contains("INBOX"), "filename leaked folder: {name}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn atomic_replace_preserves_quarantined_set_across_offloaded_parses() {
        let dir = tempfile::tempdir().unwrap();
        let guard = ParseGuard::new(dir.path().join(".parse-guard"));

        // 模拟 UID 5 解析崩溃并隔离。
        assert_eq!(
            guard.begin_parse("acct", "INBOX", 5),
            ParseDisposition::Proceed
        );
        assert_eq!(
            guard.begin_parse("acct", "INBOX", 5),
            ParseDisposition::Quarantined
        );
        assert!(guard.is_quarantined("acct", "INBOX", 5));

        // 连续通过 `spawn_blocking` 顺序执行多封正常报文解析：每轮原子替换都必须完整保留 quarantined 集，
        // 且稳态不留 `.tmp` 临时文件。
        for uid in 6..=10 {
            let g = guard.clone();
            let disp = tokio::task::spawn_blocking(move || {
                let d = g.begin_parse("acct", "INBOX", uid);
                g.finish_parse("acct", "INBOX", uid);
                d
            })
            .await
            .unwrap();
            assert_eq!(disp, ParseDisposition::Proceed);
            assert!(
                guard.is_quarantined("acct", "INBOX", 5),
                "quarantined UID 5 must never be lost after UID {uid}"
            );
        }

        let entries: Vec<String> = fs::read_dir(dir.path().join(".parse-guard"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries.len(), 1);
        assert!(
            !entries[0].ends_with(".tmp"),
            "no leftover temp files: {entries:?}"
        );
    }
}
