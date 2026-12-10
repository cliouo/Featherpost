//! Fixed, bundled frontend recovery (ADR-0039). No caller-selected source or download.
//!
//! Online callers hold the API mutation lane and frontend-directory lease. Offline entry points
//! acquire Agent, frontend-directory and (when configured) database leases. This module
//! never opens SQLite, edits accounts, or starts a frontend executable.

mod files;
#[cfg(test)]
pub(crate) mod tests;

use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use cordis::Service;
use maild_paths::AppPaths;
use serde::Serialize;

use crate::agent_lifecycle::AgentLifecycleLock;
use crate::store::{DatabaseLock, StoreConfig};

pub const BUNDLED_FRONTEND_ID: &str = maild_brand::BUNDLED_FRONTEND_ID;

#[derive(Clone, Copy)]
pub(crate) struct BundledIdentity {
    pub id: &'static str,
    pub app: &'static str,
    pub binary: &'static str,
}
pub(crate) const BUNDLED_PAYLOAD: BundledIdentity = BundledIdentity {
    id: BUNDLED_FRONTEND_ID,
    app: maild_brand::UI_BUNDLE_NAME,
    binary: maild_brand::UI_BIN,
};
const STATE: &str = ".default.json";
const BACKUPS: &str = ".repair-backups";
/// 事务发布并 `fsync` 之后最多保留的已完成历史 `upgrade-*` 备份份数（ADR-0039/0040）。
/// 保留 2 份（含本次事务新建的那份）兼顾回退安全与磁盘占用上限。
const MAX_RETAINED_UPGRADE_BACKUPS: usize = 2;

/// One-shot preinstall marker beside the installed packages (`.preinstalled-<frontend id>`).
fn marker_for(id: &str) -> String {
    format!(".preinstalled-{id}")
}

/// Default-selection state written by repair for `id`.
fn default_state_for(id: &str) -> Vec<u8> {
    format!("{{\"version\":1,\"default\":\"{id}\"}}\n").into_bytes()
}

#[cfg(test)]
fn marker() -> String {
    marker_for(BUNDLED_FRONTEND_ID)
}

#[cfg(test)]
fn default_state() -> Vec<u8> {
    default_state_for(BUNDLED_FRONTEND_ID)
}

/// Bundle-relative executables (launcher, Agent) that locate the top-level app bundle.
fn bundle_entry_points() -> [PathBuf; 2] {
    [
        Path::new("Contents/MacOS").join(maild_brand::LAUNCHER_BIN),
        Path::new("Contents/Library/LoginItems")
            .join(maild_brand::AGENT_BUNDLE_NAME)
            .join("Contents/MacOS")
            .join(maild_brand::AGENT_BIN),
    ]
}

/// A source derived from the running app bundle (`maild_brand::APP_BUNDLE_NAME`), never from RPC parameters or configuration.
#[derive(Clone)]
pub struct BundledFrontend {
    app: PathBuf,
    source: PathBuf,
    identity: BundledIdentity,
}

impl Service for BundledFrontend {
    fn name(&self) -> &'static str {
        "frontend.bundled-recovery"
    }
}

impl BundledFrontend {
    /// Bare development executables and old bundles have no recovery payload.
    pub fn discover() -> Result<Option<Self>, String> {
        Self::from_executable(&std::env::current_exe().map_err(|_| "无法确定应用位置")?)
    }

    fn from_executable(exe: &Path) -> Result<Option<Self>, String> {
        let suffixes = bundle_entry_points();
        let Some(app) = suffixes.iter().find_map(|suffix| {
            let count = suffix.components().count();
            let app = exe.ancestors().nth(count)?;
            (app.file_name()? == maild_brand::APP_BUNDLE_NAME && app.join(suffix) == exe)
                .then_some(app)
        }) else {
            return Ok(None);
        };
        // Validate every bundle-relative component, including the executable's enclosing app.
        files::check_chain(app, exe.parent().ok_or("应用位置无效")?)?;
        files::check_file(exe)?;
        let source = app
            .join("Contents/Resources/frontends")
            .join(BUNDLED_FRONTEND_ID);
        // A missing payload is expected in pre-09 bundles; an unsafe existing path is an error.
        if !files::check_optional_chain(app, &source)? {
            return Ok(None);
        }
        Ok(Some(Self {
            app: app.into(),
            source,
            identity: BUNDLED_PAYLOAD,
        }))
    }

    fn stage(
        &self,
        root: &Path,
    ) -> Result<(maild_client::StagedPluginPackage, PathBuf, String), String> {
        files::check_chain(&self.app, &self.source)?;
        let staged = maild_client::stage_plugin_package_into(&self.source, root)
            .map_err(|_| "内置前端复制失败，未替换现有包")?;
        let path = root.join(".incoming").join(staged.staging());
        let version = crate::frontend::inspect_bundled_payload(&path, self.identity)?;
        files::sync_tree(&path)?;
        Ok((staged, path, version))
    }

    /// Caller owns the frontend-directory lease plus the lifecycle or API mutation lane.
    /// The marker is durable BEFORE publication, so removal is never silently undone on retry.
    pub(crate) fn preinstall(&self, root: &Path) -> Result<PreinstallOutcome, String> {
        let marker = marker_for(self.identity.id);
        files::check_directory(root)?;
        if files::exists(&root.join(&marker))? {
            return Ok(PreinstallOutcome::AlreadyConsidered);
        }
        if files::exists(&root.join(self.identity.id))? {
            files::mark_once(root, &marker)?;
            return Ok(PreinstallOutcome::ExistingPreserved);
        }
        crate::frontend::check_bundled_capacity(root, self.identity.id)?;
        let (_stage, staged, _) = self.stage(root)?;
        files::mark_once(root, &marker)?;
        files::rename_new(&staged, &root.join(self.identity.id))
            .map_err(|_| "首次预装未发布；现有条目保留，请使用显式修复")?;
        files::sync_directory(root)?;
        Ok(PreinstallOutcome::Installed)
    }

    /// App upgrade: replace the installed bundled frontend when the bundled copy has a strictly
    /// newer numeric version, or the same version with a different executable (a rebuilt or
    /// re-signed app installed over the old one, which the launcher would otherwise route to
    /// native recovery). Absent (user-removed), unreadable, newer, and same-version packages
    /// whose bytes already match are left alone; the default selection is never touched. Historical `protocol_version` values
    /// (`1..=API_PROTOCOL_VERSION`) are accepted so upgrades across a protocol bump still advance
    /// the installed copy. The old package is retained in `.repair-backups`. Caller owns the
    /// frontend-directory lease (Agent startup).
    pub(crate) fn refresh(&self, root: &Path) -> Result<RefreshOutcome, String> {
        self.refresh_up_to(root, crate::frontend::API_PROTOCOL_VERSION)
    }

    pub(crate) fn refresh_up_to(
        &self,
        root: &Path,
        max_protocol_version: u32,
    ) -> Result<RefreshOutcome, String> {
        self.refresh_up_to_with(root, max_protocol_version, |_| Ok(()))
    }

    fn refresh_up_to_with(
        &self,
        root: &Path,
        max_protocol_version: u32,
        checkpoint: impl Fn(&str) -> Result<(), String>,
    ) -> Result<RefreshOutcome, String> {
        files::check_directory(root)?;
        let target = root.join(self.identity.id);
        if !files::exists(&target)? {
            return Ok(RefreshOutcome::Absent);
        }
        // An unreadable installed package or a future protocol generation is left for explicit
        // repair, never guessed over or silently downgraded.
        let Ok(installed_version) = crate::frontend::inspect_installed_payload_for_upgrade(
            &target,
            max_protocol_version,
            self.identity,
        ) else {
            return Ok(RefreshOutcome::Kept);
        };
        let bundled = self.bundled_version()?;
        let same_version = match (parse_version(&installed_version), parse_version(&bundled)) {
            (Some(old), Some(new)) if new > old => false,
            // Same version, different build (rebuilt or re-signed app installed over the old
            // one): the installed copy is stale, not damaged, so it follows the bundled bytes.
            (Some(old), Some(new))
                if new == old
                    && crate::frontend::installed_payload_is_stale(
                        &target,
                        &self.source,
                        self.identity,
                    ) =>
            {
                true
            }
            _ => return Ok(RefreshOutcome::Kept),
        };
        let (_stage, staged, version) = self.stage(root)?;
        let backups = root.join(BACKUPS);
        files::ensure_directory(&backups)?;
        let backup = tempfile::Builder::new()
            .prefix("upgrade-")
            .tempdir_in(&backups)
            .map_err(|_| "无法建立升级备份目录")?
            .keep();
        files::sync_directory(&backups)?;
        let old_package = backup.join(self.identity.id);
        files::rename_new(&target, &old_package).map_err(|_| "旧前端备份失败，未升级")?;
        files::sync_directory(root)?;
        files::sync_directory(&backup)?;

        let mut published = false;
        let publish_result: Result<(), String> = (|| {
            checkpoint("backed_up")?;
            files::rename_new(&staged, &target).map_err(|_| "前端升级发布失败")?;
            published = true;
            checkpoint("package_published")?;
            files::sync_directory(root)?;
            checkpoint("synced")?;
            Ok(())
        })();
        if publish_result.is_err() {
            // Put the original back; on an uncertain rollback both copies stay on disk.
            let rollback = (|| {
                if published {
                    files::rename_new(&target, &backup.join("candidate"))?;
                }
                files::rename_new(&old_package, &target)?;
                Ok::<_, std::io::Error>(())
            })();
            if rollback.is_err()
                || files::sync_directory(root).is_err()
                || files::sync_directory(&backup).is_err()
            {
                return Err(
                    "前端升级未完成，旧包保留于 .repair-backups，请从修复入口恢复".into(),
                );
            }
            return Err("前端升级发布失败，已保留原包".into());
        }
        // ADR-0039 / ADR-0040：仅在前端服务锁内、且新版本发布并 fsync 成功之后，
        // 清理已完成的历史 `upgrade-*` 备份（绝不删本次事务目录或含 `candidate*` 的目录）。
        prune_upgrade_backups(
            &backups,
            backup.file_name(),
            self.identity.id,
            MAX_RETAINED_UPGRADE_BACKUPS,
        );
        if same_version {
            return Ok(RefreshOutcome::Resynced { version });
        }
        Ok(RefreshOutcome::Upgraded {
            from: installed_version,
            to: version,
        })
    }

    /// Cheap pre-check from the bundled manifest; the staged copy is fully inspected before use.
    fn bundled_version(&self) -> Result<String, String> {
        let manifest = self.source.join("frontend.toml");
        files::check_file(&manifest)?;
        let mut text = String::new();
        fs::File::open(&manifest)
            .map_err(|_| "内置前端清单不可读取")?
            .take(64 * 1024 + 1)
            .read_to_string(&mut text)
            .map_err(|_| "内置前端清单读取失败")?;
        let table: toml::Table = toml::from_str(&text).map_err(|_| "内置前端清单无效")?;
        table
            .get("version")
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "内置前端清单缺少版本".into())
    }

    /// Explicit replacement of the bundled frontend, including same-version/corrupt packages.
    /// Old bytes are retained and the bundled frontend is selected as default. Caller must
    /// serialize this with all package/default mutations.
    pub(crate) fn repair(&self, root: &Path) -> Result<RepairOutcome, String> {
        self.repair_with(root, |_| Ok(()))
    }

    fn repair_with(
        &self,
        root: &Path,
        checkpoint: impl Fn(&str) -> Result<(), String>,
    ) -> Result<RepairOutcome, String> {
        let id = self.identity.id;
        files::check_directory(root)?;
        crate::frontend::check_bundled_capacity(root, id)?;
        let (_stage, staged, version) = self.stage(root)?;
        files::mark_once(root, &marker_for(id))?;
        let backups = root.join(BACKUPS);
        files::ensure_directory(&backups)?;
        let backup = tempfile::Builder::new()
            .prefix("repair-")
            .tempdir_in(&backups)
            .map_err(|_| "无法建立恢复备份目录")?
            .keep();
        // Backups are deliberately retained even after a failed transaction.
        files::sync_directory(&backups)?;
        let target = root.join(id);
        let state = root.join(STATE);
        let old_package = backup.join(id);
        let old_state = backup.join(STATE);
        let mut package_saved = false;
        let mut state_saved = false;
        let mut published = false;
        let mut state_published = false;
        let result: Result<(), String> = (|| {
            if files::exists(&target)? {
                files::rename_new(&target, &old_package).map_err(|_| "旧包备份失败")?;
                package_saved = true;
            }
            if files::exists(&state)? {
                // Rename the entry itself, even when damaged/a symlink. Never follow it.
                files::rename_new(&state, &old_state).map_err(|_| "旧默认选择备份失败")?;
                state_saved = true;
            }
            files::sync_directory(&backup)?;
            files::sync_directory(root)?;
            checkpoint("backed_up")?;
            files::rename_new(&staged, &target).map_err(|_| "内置前端发布失败")?;
            published = true;
            files::sync_directory(root)?;
            checkpoint("package_published")?;
            // No overwrite: an unexpected new choice aborts the transaction.
            let mut temp = tempfile::NamedTempFile::new_in(root).map_err(|_| "默认选择暂存失败")?;
            use std::io::Write as _;
            temp.write_all(&default_state_for(id))
                .map_err(|_| "默认选择写入失败")?;
            temp.as_file().sync_all().map_err(|_| "默认选择落盘失败")?;
            temp.persist_noclobber(&state)
                .map_err(|_| "默认选择发布失败")?;
            state_published = true;
            files::sync_directory(root)?;
            checkpoint("state_published")?;
            Ok(())
        })();
        if let Err(error) = result {
            // Do not delete either candidate or original; retain both on uncertain rollback.
            let rollback = (|| {
                if state_published {
                    files::rename_new(&state, &backup.join("candidate-default.json"))?;
                }
                if published {
                    files::rename_new(&target, &backup.join("candidate"))?;
                }
                if package_saved {
                    files::rename_new(&old_package, &target)?;
                }
                if state_saved {
                    files::rename_new(&old_state, &state)?;
                }
                Ok::<_, std::io::Error>(())
            })();
            if rollback.is_err()
                || files::sync_directory(root).is_err()
                || files::sync_directory(&backup).is_err()
            {
                return Err(
                    "恢复未完成，回退状态不确定；旧数据保留于 .repair-backups，请勿自动重试".into(),
                );
            }
            return Err(format!("{error}；已回退，备份保留"));
        }
        // 发布与 fsync 均已完成后，顺带回收超额的已完成历史 `upgrade-*` 目录；
        // `repair-*` 目录与本次事务备份永远保留，含 `candidate*` 的目录绝不触碰。
        prune_upgrade_backups(
            &backups,
            backup.file_name(),
            id,
            MAX_RETAINED_UPGRADE_BACKUPS,
        );
        Ok(RepairOutcome {
            id: id.into(),
            version,
            backup: backup
                .file_name()
                .ok_or("恢复备份名称无效")?
                .to_string_lossy()
                .into_owned(),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreinstallOutcome {
    Installed,
    ExistingPreserved,
    AlreadyConsidered,
}

#[derive(Debug, Eq, PartialEq)]
pub enum RefreshOutcome {
    Absent,
    Kept,
    Upgraded { from: String, to: String },
    /// Same version, but the installed executable no longer matches the bundled checksum.
    Resynced { version: String },
}

/// 事务安全的 `.repair-backups/` 历史 `upgrade-*` 清理（ADR-0039 / ADR-0040）：
/// - 调用方必须持有 ADR-0039 前端目录锁，且仅在新版本发布成功并 `fsync` 之后执行；
/// - 绝不删除本次事务目录（`current_backup_name`）；
/// - 绝不触碰非 `upgrade-` 目录（如 `repair-*`）、符号链接或含 `candidate*` / 未知产物的目录；
/// - 仅清理已完成的历史 `upgrade-*` 目录，保留最近 `retain` 份（含本次 `upgrade-*`）。
fn prune_upgrade_backups(
    backups_dir: &Path,
    current_backup_name: Option<&std::ffi::OsStr>,
    expected_package_id: &str,
    retain: usize,
) {
    if files::check_directory(backups_dir).is_err() {
        return;
    }
    let Ok(entries) = fs::read_dir(backups_dir) else {
        return;
    };

    let current_is_upgrade = current_backup_name
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("upgrade-"));
    let historical_keep = retain.saturating_sub(usize::from(current_is_upgrade));

    let mut candidates: Vec<(std::time::SystemTime, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name_os = entry.file_name();
        if current_backup_name.is_some_and(|cur| cur == name_os.as_os_str()) {
            continue;
        }
        let Some(name) = name_os.to_str() else {
            continue;
        };
        if !name.starts_with("upgrade-") {
            continue;
        }
        let path = entry.path();
        if files::check_directory(&path).is_err() {
            continue;
        }
        if !is_completed_upgrade_backup(&path, expected_package_id) {
            continue;
        }
        let modified = fs::symlink_metadata(&path)
            .and_then(|meta| meta.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        candidates.push((modified, name.to_string(), path));
    }

    if candidates.len() <= historical_keep {
        return;
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut removed_any = false;
    for (_, _, old_path) in candidates.into_iter().skip(historical_keep) {
        if fs::remove_dir_all(&old_path).is_ok() {
            removed_any = true;
        }
    }
    if removed_any {
        let _ = files::sync_directory(backups_dir);
    }
}

/// 判定一个 `upgrade-*` 目录是否为可安全回收的已完成历史升级备份：
/// 1. 不得包含任何 `candidate*` 文件或目录（忽略大小写）；
/// 2. 必须包含预期的非符号链接归档包目录（`expected_package_id`）；
/// 3. 不得包含其他未知子条目（排除不确定/失败恢复产物）。
fn is_completed_upgrade_backup(dir: &Path, expected_package_id: &str) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mut saw_expected_package = false;
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            return false;
        };
        if name.to_ascii_lowercase().starts_with("candidate") {
            return false;
        }
        if name == expected_package_id {
            if files::check_directory(&entry.path()).is_err() {
                return false;
            }
            saw_expected_package = true;
            continue;
        }
        return false;
    }
    saw_expected_package
}

/// `X`, `X.Y` or `X.Y.Z` numeric versions (the bundle's CFBundleShortVersionString form).
/// Anything else is not comparable and therefore never triggers an automatic replacement.
fn parse_version(value: &str) -> Option<[u64; 3]> {
    let mut parts = [0u64; 3];
    let mut count = 0;
    for part in value.split('.') {
        if count == 3 || part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts[count] = part.parse().ok()?;
        count += 1;
    }
    (count > 0).then_some(parts)
}

#[derive(Debug, Serialize)]
pub struct RepairOutcome {
    pub id: String,
    pub version: String,
    /// Relative child of `.repair-backups`, never a source path or mail identity.
    pub backup: String,
}

/// Native launcher's offline entry. A live Agent or CLI daemon makes this fail without repairs.
pub fn repair_offline() -> Result<RepairOutcome, String> {
    let source = BundledFrontend::discover()?.ok_or("当前应用没有内置前端恢复副本")?;
    let paths = AppPaths::discover().map_err(|_| "无法确定平台目录")?;
    offline(&paths, |root| source.repair(root))
}

/// First-run bootstrap for the native launcher, before starting its embedded Agent.
pub fn preinstall_offline() -> Result<PreinstallOutcome, String> {
    let source = BundledFrontend::discover()?.ok_or("当前应用没有内置前端恢复副本")?;
    let paths = AppPaths::discover().map_err(|_| "无法确定平台目录")?;
    offline(&paths, |root| source.preinstall(root))
}

fn offline<T>(
    paths: &AppPaths,
    action: impl FnOnce(&Path) -> Result<T, String>,
) -> Result<T, String> {
    let managed = if paths.runtime_dir.starts_with(&paths.data_dir) {
        &paths.data_dir
    } else {
        &paths.runtime_dir
    };
    let _agent = AgentLifecycleLock::acquire(managed, &paths.runtime_dir)
        .map_err(|_| "后台仍在运行或生命周期锁不可用，请先停止后台")?;
    let db = configured_database(paths)?;
    let _database = db
        .as_deref()
        .map(DatabaseLock::acquire)
        .transpose()
        .map_err(|_| "数据库仍被使用或维护锁不可用，未执行修复")?;
    files::ensure_directory(&paths.data_dir)?;
    files::ensure_directory(&paths.frontend_dir)?;
    let _frontends = crate::frontend::FrontendDirectoryLease::acquire(&paths.frontend_dir)?;
    action(&paths.frontend_dir)
}

fn configured_database(paths: &AppPaths) -> Result<Option<PathBuf>, String> {
    // Malformed/missing config is not permission to guess a different database maintenance lock.
    files::check_directory(&paths.config_dir)?;
    files::check_file(&paths.config_file)?;
    let mut text = String::new();
    fs::File::open(&paths.config_file)
        .map_err(|_| "无法读取后台配置")?
        .take(1024 * 1024 + 1)
        .read_to_string(&mut text)
        .map_err(|_| "后台配置读取失败")?;
    if text.len() > 1024 * 1024 {
        return Err("后台配置过大".into());
    }
    let config = crate::loader::plugin_config::<StoreConfig>(&text, "store")
        .map_err(|_| "后台配置无效，不能安全确定数据库维护锁")?;
    config
        .map(|config| crate::paths::resolve_store_path(&config, paths))
        .transpose()
        .map(Option::flatten)
        .map_err(|_| "数据库路径配置无效".into())
}
