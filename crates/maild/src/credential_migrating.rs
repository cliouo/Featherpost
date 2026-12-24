//! credential_migrating：单 KEK 保险库与旧版逐账号 Keychain 之间的懒迁移存储适配器
//! （ADR-0053：`S0 -> S1 -> S2 -> S3`）。
//!
//! 关键安全不变量：
//! - 零新增依赖、零新增后台线程（在现有单线程 `CredentialWorker` 上串行执行）；
//! - 写路径（`save`）只写保险库，绝不回写旧逐账号 Keychain；
//! - 读路径（`load`）优先查保险库：
//!   - 命中保险库且标记来自旧条目时，若无弹窗 `mdat` 检查发现旧条目被回滚后的旧版更新
//!     （`current_mdat > record.legacy_mdat`），重新读取旧条目并重新迁入保险库（`S2`）；
//!   - 未命中保险库时读取旧条目并原子写入保险库（`S1 -> S2`）；若仅保险库写盘失败，
//!     仍返回旧条目秘密以保持账户可用，且绝不删除旧条目；
//!   - 旧条目读取遇 `-128`/`-25293` 只挂起该单账号，**绝不**锁存进程级 KEK 粘性失败；
//! - 元数据路径（`contains_presence` / `list_attrs_with_completeness`）绝不解锁 KEK 或弹窗；
//!   未解锁时 `complete = false`，防止 `sweep_orphan_credentials` 在锁定态误删；
//! - 孤立保险库（`KekMissing`，已确认 KEK 副本数为 0）在 `load` 路径绝不自动归档或重建，
//!   仅在用户显式 `save` 时归档为 `credentials.vault.orphaned` 并初始化新库。

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use crate::account_catalog::CredentialKey;
use crate::credential::{
    check_secret_budget, CredentialAttrListing, CredentialError, CredentialErrorKind,
    CredentialPresence, CredentialStore, LegacyKeychainBackend, SecretBuffer,
};
use crate::credential_kek::KekProvider;
use crate::credential_vault::{VaultPresence, VaultStore, RECORD_FLAG_MIGRATED_FROM_LEGACY};

/// 跨平台泛型懒迁移凭据存储：生产 macOS 装配 `MigratingStore<MacosKekProvider, MacosKeychainStore>`，
/// 单测使用 `MigratingStore<SharedMemoryKek, MemoryLegacyKeychain>` 做全路径确定性故障注入。
pub struct MigratingStore<K: KekProvider, L: LegacyKeychainBackend> {
    vault: VaultStore<K>,
    legacy: L,
}

impl<K: KekProvider, L: LegacyKeychainBackend> MigratingStore<K, L> {
    pub fn new(vault_path: PathBuf, kek_provider: K, legacy: L) -> Self {
        Self {
            vault: VaultStore::new(vault_path, kek_provider),
            legacy,
        }
    }

    pub fn vault(&self) -> &VaultStore<K> {
        &self.vault
    }

    pub fn legacy(&self) -> &L {
        &self.legacy
    }

    pub fn vault_path(&self) -> &Path {
        self.vault.vault_path()
    }

    fn delete_legacy_or_scrub(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
        match self.legacy.delete_legacy(key) {
            Ok(deleted) => Ok(deleted),
            Err(error) if error.kind() == CredentialErrorKind::AclBlocked => {
                // 显式删除的键已不再被任何账户引用：遇 -25244 时按 E4 执行 1 字节 [0u8] 覆写抹密。
                self.legacy.scrub_unreferenced_legacy(key)?;
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }
}

impl<K: KekProvider, L: LegacyKeychainBackend> CredentialStore for MigratingStore<K, L> {
    fn save(&self, key: &CredentialKey, secret: &[u8]) -> Result<(), CredentialError> {
        // 新写入只进保险库（移除待裁剪队列、首次自动创建 KEK+Vault、KekMissing 归档 .orphaned）。
        self.vault.save(key, secret)
    }

    fn update_existing(&self, key: &CredentialKey, secret: &[u8]) -> Result<(), CredentialError> {
        check_secret_budget(key, secret, true)?;
        match self.vault.update_existing(key, secret) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == CredentialErrorKind::NotFound => {
                // 保险库未命中：无弹窗检查旧条目是否存在；存在则将新值直接迁入保险库（S2）。
                match self.legacy.mdat_for(key)? {
                    Some(legacy_mdat) => self.vault.save_record(
                        key,
                        secret,
                        RECORD_FLAG_MIGRATED_FROM_LEGACY,
                        legacy_mdat,
                        self.vault.launch_id(),
                    ),
                    None => Err(CredentialError::not_found(
                        None,
                        "待更新的凭据条目在保险库与旧钥匙串中均不存在",
                    )),
                }
            }
            Err(error) => Err(error),
        }
    }

    fn load(&self, key: &CredentialKey) -> Result<SecretBuffer, CredentialError> {
        match self.vault.load_record(key) {
            Ok(record) => {
                // 若记录仍带有旧条目残留标志（S2），无弹窗探测旧条目 mdat：
                // 若回滚旧版曾就地轮换 OAuth RT 使 mdat > record.legacy_mdat，则重新迁入最新秘密。
                if record.flags & RECORD_FLAG_MIGRATED_FROM_LEGACY != 0 {
                    if let Ok(Some(current_mdat)) = self.legacy.mdat_for(key) {
                        if current_mdat > record.legacy_mdat {
                            match self.legacy.load_with_mdat(key) {
                                Ok((fresh_secret, fresh_mdat)) => {
                                    let effective_mdat = fresh_mdat.max(current_mdat);
                                    if let Err(vault_err) = self.vault.save_record(
                                        key,
                                        fresh_secret.expose(),
                                        RECORD_FLAG_MIGRATED_FROM_LEGACY,
                                        effective_mdat,
                                        self.vault.launch_id(),
                                    ) {
                                        eprintln!(
                                            "[maild/credential] 回滚新值重新迁入保险库失败（保留旧条目稍后重试）: {vault_err}"
                                        );
                                    }
                                    return Ok(fresh_secret);
                                }
                                // 若旧条目在竞态窗口已被清理，安全回落至已认证保险库记录；
                                // 其余错误（如旧条目被用户取消/拒绝）原样返回，绝不静默吐出陈旧 OAuth RT。
                                Err(err) if err.kind() == CredentialErrorKind::NotFound => {}
                                Err(err) => return Err(err),
                            }
                        }
                    }
                }
                Ok(SecretBuffer::new(record.secret.to_vec()))
            }
            Err(error) if error.kind() == CredentialErrorKind::NotFound => {
                // 保险库未命中（S0 空库或该键尚未迁入）：读旧条目；
                // 旧条目 -128/-25293 直接返回，只挂起本账号，绝不锁存 KEK 粘性失败！
                let (secret, legacy_mdat) = self.legacy.load_with_mdat(key)?;
                // 原子懒迁入保险库（S1 -> S2）；若仅保险库写盘失败，仍返回秘密并保留旧条目待下次重试。
                if let Err(vault_err) = self.vault.save_record(
                    key,
                    secret.expose(),
                    RECORD_FLAG_MIGRATED_FROM_LEGACY,
                    legacy_mdat,
                    self.vault.launch_id(),
                ) {
                    eprintln!(
                        "[maild/credential] 懒迁移写入凭据保险库失败（已保留旧条目，稍后重试）: {vault_err}"
                    );
                }
                Ok(secret)
            }
            Err(error) if error.kind() == CredentialErrorKind::KekMissing => {
                // 孤立保险库（0 KEK 副本）：load 路径严禁归档或重建保险库；
                // 若仍处于 S2 且旧条目尚在，可只读回落返回旧秘密；否则返回 KekMissing 引导恢复。
                if matches!(self.legacy.contains_legacy(key), Ok(true)) {
                    let (secret, _) = self.legacy.load_with_mdat(key)?;
                    return Ok(secret);
                }
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    fn delete(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
        let vault_res = self.vault.delete(key);
        match vault_res {
            Ok(vault_deleted) => {
                let legacy_deleted = self.delete_legacy_or_scrub(key)?;
                Ok(vault_deleted || legacy_deleted)
            }
            Err(vault_err) => {
                // 即使保险库删除失败（例如 KekMissing 孤立库），仍尽力清除对应旧条目以免秘密残留。
                let _ = self.delete_legacy_or_scrub(key);
                Err(vault_err)
            }
        }
    }

    fn list_attrs(&self) -> Result<Vec<String>, CredentialError> {
        self.list_attrs_with_completeness().map(|l| l.attrs)
    }

    fn list_attrs_with_completeness(&self) -> Result<CredentialAttrListing, CredentialError> {
        // 绝不解锁 KEK 或弹窗：未解锁且存在 KEK 副本时 vault_listing.complete 恒为 false。
        let vault_listing = self.vault.list_attrs_with_completeness()?;
        let (legacy_map, legacy_complete) = match self.legacy.list_attrs_with_mdat() {
            Ok(pair) => pair,
            Err(error) if error.kind() == CredentialErrorKind::Unavailable => {
                // 钥匙串临时锁定时仍返回已知已认证保险库键供正向预热，但标记 complete = false。
                return Ok(CredentialAttrListing {
                    attrs: vault_listing.attrs,
                    complete: false,
                });
            }
            Err(error) => return Err(error),
        };

        let mut merged: BTreeSet<String> = vault_listing.attrs.into_iter().collect();
        merged.extend(legacy_map.into_keys());
        Ok(CredentialAttrListing {
            attrs: merged.into_iter().collect(),
            complete: vault_listing.complete && legacy_complete,
        })
    }

    fn contains(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
        match self.contains_presence(key)? {
            CredentialPresence::Saved => Ok(true),
            CredentialPresence::Missing => Ok(false),
            CredentialPresence::Unknown => Err(CredentialError::unavailable(
                None,
                "凭据保险库尚未解锁，存在性未知",
            )),
        }
    }

    fn contains_presence(&self, key: &CredentialKey) -> Result<CredentialPresence, CredentialError> {
        // 严格无弹窗：绝不解锁 KEK。
        match self.vault.presence(key)? {
            VaultPresence::Saved => Ok(CredentialPresence::Saved),
            VaultPresence::Missing => match self.legacy.contains_legacy(key) {
                Ok(true) => Ok(CredentialPresence::Saved),
                Ok(false) => Ok(CredentialPresence::Missing),
                Err(error) if error.kind() == CredentialErrorKind::Unavailable => {
                    Ok(CredentialPresence::Unknown)
                }
                Err(error) => Err(error),
            },
            VaultPresence::Unknown => match self.legacy.contains_legacy(key) {
                Ok(true) => Ok(CredentialPresence::Saved),
                Ok(false) => Ok(CredentialPresence::Unknown),
                Err(error) if error.kind() == CredentialErrorKind::Unavailable => {
                    Ok(CredentialPresence::Unknown)
                }
                Err(error) => Err(error),
            },
        }
    }

    fn user_retry(&self) {
        self.vault.user_retry();
    }

    fn after_startup_settled(&self, referenced: &HashSet<String>) {
        // 仅在本次启动中保险库已通过 AEAD 认证解锁时执行，绝不主动解锁 KEK 或弹窗！
        if !self.vault.is_unlocked() {
            return;
        }
        let current_launch = self.vault.launch_id();
        let _ = self.vault.with_authenticated_snapshot_mut(|records| {
            // 先扫描是否存在由早先启动迁入（migrated_launch != current_launch）且仍带旧条目残余标志的记录。
            let has_candidates = records.iter().any(|rec| {
                (rec.flags & RECORD_FLAG_MIGRATED_FROM_LEGACY != 0)
                    && rec.migrated_launch != current_launch
            });
            if !has_candidates {
                return false;
            }

            let Ok((legacy_map, complete)) = self.legacy.list_attrs_with_mdat() else {
                return false;
            };

            let mut changed = false;
            for rec in records.iter_mut() {
                if (rec.flags & RECORD_FLAG_MIGRATED_FROM_LEGACY == 0)
                    || rec.migrated_launch == current_launch
                {
                    continue;
                }
                match legacy_map.get(&rec.attr) {
                    None => {
                        // 旧条目已不存在（仅在完整枚举下确认清除标志，推进 S2 -> S3）。
                        if complete {
                            rec.flags &= !RECORD_FLAG_MIGRATED_FROM_LEGACY;
                            rec.legacy_mdat = 0;
                            rec.migrated_launch = [0u8; 16];
                            changed = true;
                        }
                    }
                    Some(&current_mdat) => {
                        // 若旧条目 mdat 与迁移快照不一致（尤其 current_mdat > record.legacy_mdat，
                        // 说明曾回滚旧版并更新了凭据），严禁删除，留待下次读取重新迁入！
                        if current_mdat != rec.legacy_mdat {
                            continue;
                        }
                        let Some(key) = CredentialKey::parse(&rec.attr)
                            .filter(|k| k.attr_account() == rec.attr)
                        else {
                            continue;
                        };
                        match self.legacy.delete_legacy(&key) {
                            Ok(_) => {
                                rec.flags &= !RECORD_FLAG_MIGRATED_FROM_LEGACY;
                                rec.legacy_mdat = 0;
                                rec.migrated_launch = [0u8; 16];
                                changed = true;
                            }
                            Err(err) if err.kind() == CredentialErrorKind::NotFound => {
                                rec.flags &= !RECORD_FLAG_MIGRATED_FROM_LEGACY;
                                rec.legacy_mdat = 0;
                                rec.migrated_launch = [0u8; 16];
                                changed = true;
                            }
                            Err(err) if err.kind() == CredentialErrorKind::AclBlocked => {
                                // E6 (-25244)：仍被引用的键严禁覆写，原样保留；
                                // 仅对不再被任何账户引用的废弃键按 E4 执行 1 字节 [0u8] 覆写抹密。
                                if !referenced.contains(&rec.attr)
                                    && self.legacy.scrub_unreferenced_legacy(&key).is_ok()
                                {
                                    rec.flags &= !RECORD_FLAG_MIGRATED_FROM_LEGACY;
                                    rec.legacy_mdat = 0;
                                    rec.migrated_launch = [0u8; 16];
                                    changed = true;
                                }
                            }
                            Err(_) => {
                                // 临时错误（如钥匙串锁定）：保留标志，留待下次启动重试。
                            }
                        }
                    }
                }
            }
            changed
        });
    }

    fn lock_session(&self) {
        self.vault.lock_session();
    }

    fn queue_orphan_prune(&self, keys: Vec<String>) {
        self.vault.queue_orphan_prune(keys);
    }

    fn authenticated_vault_keys(&self) -> Option<HashSet<String>> {
        self.vault.authenticated_keys()
    }

    fn has_sticky_failure(&self) -> bool {
        self.vault.has_sticky_failure()
    }

    fn defers_orphan_prune(&self) -> bool {
        true
    }
}

// —— 跨平台测试替身：MemoryLegacyKeychain（支持 mdat 推进、逐键故障与 E4 1 字节抹密验证） ——

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use zeroize::Zeroizing;

    use crate::account_catalog::CredentialKey;
    use crate::credential::{
        CredentialError, CredentialErrorKind, LegacyKeychainBackend, SecretBuffer,
    };
    use crate::credential_kek::{KekCopyMeta, KekId, KekProvider, MemoryKekProvider, KEK_LEN};

    /// 跨重启共享 `Arc<MemoryKekProvider>` 的轻量适配器。
    #[derive(Clone)]
    pub(crate) struct SharedMemoryKek(pub(crate) Arc<MemoryKekProvider>);

    impl KekProvider for SharedMemoryKek {
        fn current_owner_tag(&self) -> Result<String, CredentialError> {
            self.0.current_owner_tag()
        }
        fn list_copies(&self, kek_id: &KekId) -> Result<Vec<KekCopyMeta>, CredentialError> {
            self.0.list_copies(kek_id)
        }
        fn read_copy(
            &self,
            kek_id: &KekId,
            owner_tag: &str,
        ) -> Result<Zeroizing<[u8; KEK_LEN]>, CredentialError> {
            self.0.read_copy(kek_id, owner_tag)
        }
        fn add_copy(
            &self,
            kek_id: &KekId,
            owner_tag: &str,
            key: &[u8; KEK_LEN],
        ) -> Result<(), CredentialError> {
            self.0.add_copy(kek_id, owner_tag, key)
        }
        fn delete_copy(&self, kek_id: &KekId, owner_tag: &str) -> Result<(), CredentialError> {
            self.0.delete_copy(kek_id, owner_tag)
        }
    }

    #[derive(Clone)]
    struct LegacyEntry {
        secret: Vec<u8>,
        mdat: i64,
    }

    struct LegacyInner {
        entries: HashMap<String, LegacyEntry>,
        load_fault: Option<(Option<String>, CredentialErrorKind)>,
        one_shot_load_fault: Option<(Option<String>, CredentialErrorKind)>,
        delete_fault: Option<(Option<String>, CredentialErrorKind)>,
        scrub_fault: Option<CredentialErrorKind>,
        list_fault: Option<CredentialErrorKind>,
    }

    /// 模拟旧版 macOS `featherpost.account.credentials.v1` 钥匙串后端。
    pub(crate) struct MemoryLegacyKeychain {
        inner: Mutex<LegacyInner>,
        list_complete: AtomicBool,
        load_count: AtomicUsize,
        delete_count: AtomicUsize,
        scrub_count: AtomicUsize,
        list_count: AtomicUsize,
    }

    impl Default for MemoryLegacyKeychain {
        fn default() -> Self {
            Self::new()
        }
    }

    impl MemoryLegacyKeychain {
        pub(crate) fn new() -> Self {
            Self {
                inner: Mutex::new(LegacyInner {
                    entries: HashMap::new(),
                    load_fault: None,
                    one_shot_load_fault: None,
                    delete_fault: None,
                    scrub_fault: None,
                    list_fault: None,
                }),
                list_complete: AtomicBool::new(true),
                load_count: AtomicUsize::new(0),
                delete_count: AtomicUsize::new(0),
                scrub_count: AtomicUsize::new(0),
                list_count: AtomicUsize::new(0),
            }
        }

        pub(crate) fn seed(&self, key: &CredentialKey, secret: &[u8], mdat: i64) {
            self.inner.lock().unwrap().entries.insert(
                key.attr_account(),
                LegacyEntry {
                    secret: secret.to_vec(),
                    mdat,
                },
            );
        }

        #[allow(dead_code)]
        pub(crate) fn seed_raw(&self, attr: impl Into<String>, secret: &[u8], mdat: i64) {
            self.inner.lock().unwrap().entries.insert(
                attr.into(),
                LegacyEntry {
                    secret: secret.to_vec(),
                    mdat,
                },
            );
        }

        /// 模拟回滚旧版 `preview.5` 后就地更新 OAuth RT（推进 `mdat`）。
        pub(crate) fn update_in_place_as_old_build(
            &self,
            key: &CredentialKey,
            new_secret: &[u8],
            new_mdat: i64,
        ) {
            self.seed(key, new_secret, new_mdat);
        }

        pub(crate) fn raw_secret(&self, key: &CredentialKey) -> Option<Vec<u8>> {
            self.inner
                .lock()
                .unwrap()
                .entries
                .get(&key.attr_account())
                .map(|e| e.secret.clone())
        }

        pub(crate) fn has_attr(&self, attr: &str) -> bool {
            self.inner.lock().unwrap().entries.contains_key(attr)
        }

        pub(crate) fn len(&self) -> usize {
            self.inner.lock().unwrap().entries.len()
        }

        pub(crate) fn set_load_fault(
            &self,
            target_attr: Option<&str>,
            fault: Option<CredentialErrorKind>,
        ) {
            self.inner.lock().unwrap().load_fault =
                fault.map(|k| (target_attr.map(ToOwned::to_owned), k));
        }

        pub(crate) fn set_one_shot_load_fault(
            &self,
            target_attr: Option<&str>,
            fault: CredentialErrorKind,
        ) {
            self.inner.lock().unwrap().one_shot_load_fault =
                Some((target_attr.map(ToOwned::to_owned), fault));
        }

        pub(crate) fn set_delete_fault(
            &self,
            target_attr: Option<&str>,
            fault: Option<CredentialErrorKind>,
        ) {
            self.inner.lock().unwrap().delete_fault =
                fault.map(|k| (target_attr.map(ToOwned::to_owned), k));
        }

        #[allow(dead_code)]
        pub(crate) fn set_scrub_fault(&self, fault: Option<CredentialErrorKind>) {
            self.inner.lock().unwrap().scrub_fault = fault;
        }

        pub(crate) fn set_list_fault(&self, fault: Option<CredentialErrorKind>) {
            self.inner.lock().unwrap().list_fault = fault;
        }

        pub(crate) fn set_list_complete(&self, complete: bool) {
            self.list_complete.store(complete, Ordering::SeqCst);
        }

        pub(crate) fn load_count(&self) -> usize {
            self.load_count.load(Ordering::SeqCst)
        }

        pub(crate) fn delete_count(&self) -> usize {
            self.delete_count.load(Ordering::SeqCst)
        }

        pub(crate) fn scrub_count(&self) -> usize {
            self.scrub_count.load(Ordering::SeqCst)
        }

        #[allow(dead_code)]
        pub(crate) fn list_count(&self) -> usize {
            self.list_count.load(Ordering::SeqCst)
        }

        pub(crate) fn reset_counters(&self) {
            self.load_count.store(0, Ordering::SeqCst);
            self.delete_count.store(0, Ordering::SeqCst);
            self.scrub_count.store(0, Ordering::SeqCst);
            self.list_count.store(0, Ordering::SeqCst);
        }

        fn make_err(kind: CredentialErrorKind) -> CredentialError {
            match kind {
                CredentialErrorKind::UserCanceled => CredentialError::user_canceled(Some(-128)),
                CredentialErrorKind::AuthDenied => CredentialError::auth_denied(Some(-25293)),
                CredentialErrorKind::AclBlocked => CredentialError::acl_blocked(Some(-25244)),
                CredentialErrorKind::NotFound => {
                    CredentialError::not_found(Some(-25300), "legacy item not found")
                }
                CredentialErrorKind::Unavailable => {
                    CredentialError::unavailable(Some(-25308), "legacy keychain unavailable")
                }
                other => CredentialError::new(other, None, "injected legacy error"),
            }
        }
    }

    #[derive(Clone)]
    pub(crate) struct SharedMemoryLegacy(pub(crate) Arc<MemoryLegacyKeychain>);

    impl LegacyKeychainBackend for SharedMemoryLegacy {
        fn load_with_mdat(
            &self,
            key: &CredentialKey,
        ) -> Result<(SecretBuffer, i64), CredentialError> {
            self.0.load_with_mdat(key)
        }

        fn list_attrs_with_mdat(&self) -> Result<(HashMap<String, i64>, bool), CredentialError> {
            self.0.list_attrs_with_mdat()
        }

        fn mdat_for(&self, key: &CredentialKey) -> Result<Option<i64>, CredentialError> {
            self.0.mdat_for(key)
        }

        fn contains_legacy(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
            self.0.contains_legacy(key)
        }

        fn delete_legacy(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
            self.0.delete_legacy(key)
        }

        fn scrub_unreferenced_legacy(&self, key: &CredentialKey) -> Result<(), CredentialError> {
            self.0.scrub_unreferenced_legacy(key)
        }
    }

    impl LegacyKeychainBackend for MemoryLegacyKeychain {
        fn load_with_mdat(
            &self,
            key: &CredentialKey,
        ) -> Result<(SecretBuffer, i64), CredentialError> {
            self.load_count.fetch_add(1, Ordering::SeqCst);
            let attr = key.attr_account();
            let mut inner = self.inner.lock().unwrap();
            if let Some((filter, kind)) = inner.one_shot_load_fault.as_ref() {
                if filter.as_deref().is_none_or(|f| f == attr) {
                    let kind = *kind;
                    inner.one_shot_load_fault = None;
                    return Err(Self::make_err(kind));
                }
            }
            if let Some((filter, kind)) = inner.load_fault.as_ref() {
                if filter.as_deref().is_none_or(|f| f == attr) {
                    return Err(Self::make_err(*kind));
                }
            }
            inner
                .entries
                .get(&attr)
                .map(|e| (SecretBuffer::new(e.secret.clone()), e.mdat))
                .ok_or_else(|| Self::make_err(CredentialErrorKind::NotFound))
        }

        fn list_attrs_with_mdat(&self) -> Result<(HashMap<String, i64>, bool), CredentialError> {
            self.list_count.fetch_add(1, Ordering::SeqCst);
            let inner = self.inner.lock().unwrap();
            if let Some(kind) = inner.list_fault {
                return Err(Self::make_err(kind));
            }
            let map = inner
                .entries
                .iter()
                .map(|(k, v)| (k.clone(), v.mdat))
                .collect();
            Ok((map, self.list_complete.load(Ordering::SeqCst)))
        }

        fn contains_legacy(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
            let inner = self.inner.lock().unwrap();
            if let Some(kind) = inner.list_fault {
                return Err(Self::make_err(kind));
            }
            Ok(inner.entries.contains_key(&key.attr_account()))
        }

        fn delete_legacy(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
            self.delete_count.fetch_add(1, Ordering::SeqCst);
            let attr = key.attr_account();
            let mut inner = self.inner.lock().unwrap();
            if let Some((filter, kind)) = inner.delete_fault.as_ref() {
                if filter.as_deref().is_none_or(|f| f == attr) {
                    return Err(Self::make_err(*kind));
                }
            }
            Ok(inner.entries.remove(&attr).is_some())
        }

        fn scrub_unreferenced_legacy(&self, key: &CredentialKey) -> Result<(), CredentialError> {
            self.scrub_count.fetch_add(1, Ordering::SeqCst);
            let attr = key.attr_account();
            let mut inner = self.inner.lock().unwrap();
            if let Some(kind) = inner.scrub_fault {
                return Err(Self::make_err(kind));
            }
            if let Some(entry) = inner.entries.get_mut(&attr) {
                // E4：update-only 1 字节 [0u8] 覆写抹密（条目仍在但原秘密已彻底擦除）。
                entry.secret = vec![0u8];
                entry.mdat += 1;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use super::test_support::{MemoryLegacyKeychain, SharedMemoryKek, SharedMemoryLegacy};
    use super::*;
    use crate::account_catalog::{generate_account_id, CredentialRole};
    use crate::credential_kek::{KekFault, MemoryKekProvider};
    use crate::credential_vault::{parse_vault_header, VaultStore};

    fn private_vault_path(root: &Path) -> PathBuf {
        let dir = root.join("config");
        fs::create_dir(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        dir.join("credentials.vault")
    }

    fn key(account_id: &str, role: CredentialRole, rev: u32) -> CredentialKey {
        CredentialKey::new(account_id.to_string(), role, rev)
    }

    #[test]
    fn lazy_migration_s0_s1_s2_handles_faults_at_every_edge_and_never_deletes_legacy_in_launch_1() {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let kek = Arc::new(MemoryKekProvider::new("build-v1"));
        let legacy = Arc::new(MemoryLegacyKeychain::new());

        let k1 = key(&generate_account_id(), CredentialRole::Incoming, 1);
        let k2 = key(&generate_account_id(), CredentialRole::OAuthRefresh, 1);
        legacy.seed(&k1, b"legacy-pw-1", 1_700_000_100);
        legacy.seed(&k2, b"legacy-rt-2", 1_700_000_200);

        let store = MigratingStore::new(
            vault_path.clone(),
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );

        // S0: before any load, presence sees legacy without touching KEK.
        assert_eq!(store.contains_presence(&k1).unwrap(), CredentialPresence::Saved);
        assert_eq!(kek.list_count(), 0);
        assert!(!vault_path.exists());

        // Edge fault 1: KEK add_copy fails during S0->S1 migration -> load STILL returns legacy secret,
        // no vault file created, legacy untouched, retries next time!
        kek.set_one_shot_add_fault(KekFault::Unavailable);
        assert_eq!(store.load(&k1).unwrap().expose(), b"legacy-pw-1");
        assert!(!vault_path.exists());
        assert_eq!(legacy.raw_secret(&k1).as_deref(), Some(b"legacy-pw-1".as_slice()));
        assert_eq!(legacy.delete_count(), 0);

        // Edge fault 2: KEK readback fails during S0->S1 -> load STILL returns legacy secret!
        kek.set_one_shot_read_fault(Some("build-v1"), KekFault::Unavailable);
        assert_eq!(store.load(&k1).unwrap().expose(), b"legacy-pw-1");
        assert!(!vault_path.exists());
        assert_eq!(legacy.delete_count(), 0);

        // Edge fault 3: Post-rename sync_dir error during S1->S2 -> vault IS on disk, secret returned,
        // legacy untouched!
        let parent = vault_path.parent().unwrap().to_path_buf();
        crate::atomic_file::inject_post_rename_sync_dir_error_for(&parent);
        assert_eq!(store.load(&k1).unwrap().expose(), b"legacy-pw-1");
        crate::atomic_file::clear_injected_sync_dir_error_for(&parent);
        assert!(vault_path.exists());
        assert_eq!(legacy.delete_count(), 0, "launch #1 MUST NEVER delete legacy");

        // Now k1 is in vault (S2) with FLAG_HAS_LEGACY + legacy_mdat + current launch_id.
        let rec1 = store.vault().load_record(&k1).unwrap();
        assert_eq!(rec1.flags & RECORD_FLAG_MIGRATED_FROM_LEGACY, RECORD_FLAG_MIGRATED_FROM_LEGACY);
        assert_eq!(rec1.legacy_mdat, 1_700_000_100);
        assert_eq!(rec1.migrated_launch, store.vault().launch_id());

        // Load k2 cleanly -> S1->S2; second load of k1 & k2 hits vault with ZERO legacy loads!
        assert_eq!(store.load(&k2).unwrap().expose(), b"legacy-rt-2");
        let legacy_loads_after_migration = legacy.load_count();
        assert_eq!(store.load(&k1).unwrap().expose(), b"legacy-pw-1");
        assert_eq!(store.load(&k2).unwrap().expose(), b"legacy-rt-2");
        assert_eq!(
            legacy.load_count(),
            legacy_loads_after_migration,
            "subsequent loads in S2 must serve from vault without reading legacy secret"
        );
        assert_eq!(legacy.delete_count(), 0);

        // Edge fault 4: missing managed parent dir refuses vault write and leaves 0 orphan KEKs,
        // while load STILL returns legacy secret!
        let missing_vault = dir.path().join("absent-config-dir/credentials.vault");
        let kek_missing = Arc::new(MemoryKekProvider::new("build-v1"));
        let store_missing = MigratingStore::new(
            missing_vault.clone(),
            SharedMemoryKek(Arc::clone(&kek_missing)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );
        assert_eq!(store_missing.load(&k1).unwrap().expose(), b"legacy-pw-1");
        assert!(!missing_vault.exists());
        assert_eq!(kek_missing.add_count(), 0);
        assert!(store_missing.save(&k1, b"new-pw").is_err());
        assert_eq!(kek_missing.add_count(), 0);
    }

    #[test]
    fn approve_two_of_three_and_cancel_third_does_not_latch_kek_and_relaunch_resumes_only_third() {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let kek = Arc::new(MemoryKekProvider::new("build-v1"));
        let legacy = Arc::new(MemoryLegacyKeychain::new());

        let k1 = key(&generate_account_id(), CredentialRole::Incoming, 1);
        let k2 = key(&generate_account_id(), CredentialRole::Incoming, 1);
        let k3 = key(&generate_account_id(), CredentialRole::Incoming, 1);
        legacy.seed(&k1, b"pw-1", 100);
        legacy.seed(&k2, b"pw-2", 200);
        legacy.seed(&k3, b"pw-3", 300);

        // User cancels legacy prompt on k3 ONLY.
        legacy.set_load_fault(Some(&k3.attr_account()), Some(CredentialErrorKind::UserCanceled));

        let launch1 = MigratingStore::new(
            vault_path.clone(),
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );
        assert_eq!(launch1.load(&k1).unwrap().expose(), b"pw-1");
        assert_eq!(launch1.load(&k2).unwrap().expose(), b"pw-2");
        assert_eq!(
            launch1.load(&k3).unwrap_err().kind(),
            CredentialErrorKind::UserCanceled
        );

        // CRITICAL: Legacy -128 on k3 MUST NOT sticky-latch KEK! k1 & k2 keep working!
        assert!(!launch1.has_sticky_failure());
        assert_eq!(launch1.load(&k1).unwrap().expose(), b"pw-1");
        assert_eq!(launch1.load(&k2).unwrap().expose(), b"pw-2");
        assert_eq!(legacy.raw_secret(&k3).as_deref(), Some(b"pw-3".as_slice()));

        // Relaunch on the SAME build with k3 now approved:
        // - k1 and k2 come from vault with 0 KEK prompts and 0 legacy loads!
        // - ONLY k3 loads from legacy (1 legacy load) and migrates into vault!
        legacy.set_load_fault(None, None);
        legacy.reset_counters();
        kek.reset_counters();

        let launch2 = MigratingStore::new(
            vault_path,
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );
        assert_eq!(launch2.load(&k1).unwrap().expose(), b"pw-1");
        assert_eq!(launch2.load(&k2).unwrap().expose(), b"pw-2");
        assert_eq!(kek.prompt_count(), 0);
        assert_eq!(legacy.load_count(), 0);

        assert_eq!(launch2.load(&k3).unwrap().expose(), b"pw-3");
        assert_eq!(legacy.load_count(), 1, "only k3 should hit legacy on relaunch");
        assert_eq!(kek.prompt_count(), 0);

        // Subsequent load of k3 now hits vault (0 extra legacy loads).
        assert_eq!(launch2.load(&k3).unwrap().expose(), b"pw-3");
        assert_eq!(legacy.load_count(), 1);
    }

    #[test]
    fn rollback_with_newer_legacy_mdat_remigrates_fresh_oauth_token() {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let kek = Arc::new(MemoryKekProvider::new("build-v1"));
        let legacy = Arc::new(MemoryLegacyKeychain::new());

        let k_rt = key(&generate_account_id(), CredentialRole::OAuthRefresh, 1);
        legacy.seed(&k_rt, b"rt-initial", 1_700_000_100);

        let store = MigratingStore::new(
            vault_path.clone(),
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );
        assert_eq!(store.load(&k_rt).unwrap().expose(), b"rt-initial");

        // User rolls back to preview.5, which rotates the OAuth RT in-place in legacy Keychain (newer mdat!).
        legacy.update_in_place_as_old_build(&k_rt, b"rt-rotated-on-preview5", 1_700_000_999);

        // User upgrades back to Vault build:
        let store2 = MigratingStore::new(
            vault_path,
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );
        // If legacy prompt for the fresher token is canceled, MUST return error (not stale RT!) and NOT latch KEK.
        legacy.set_one_shot_load_fault(Some(&k_rt.attr_account()), CredentialErrorKind::UserCanceled);
        assert_eq!(
            store2.load(&k_rt).unwrap_err().kind(),
            CredentialErrorKind::UserCanceled
        );
        assert!(!store2.has_sticky_failure());

        // User approves -> loads fresh RT, re-migrates into vault with updated legacy_mdat!
        assert_eq!(
            store2.load(&k_rt).unwrap().expose(),
            b"rt-rotated-on-preview5"
        );
        let rec = store2.vault().load_record(&k_rt).unwrap();
        assert_eq!(rec.legacy_mdat, 1_700_000_999);
        assert_eq!(&*rec.secret, b"rt-rotated-on-preview5");

        // Next load with unchanged mdat serves directly from vault (0 extra legacy loads).
        let loads_now = legacy.load_count();
        assert_eq!(
            store2.load(&k_rt).unwrap().expose(),
            b"rt-rotated-on-preview5"
        );
        assert_eq!(legacy.load_count(), loads_now);
    }

    #[test]
    fn oauth_rotation_succeeds_while_keychain_locked_after_unlock_and_update_existing_migrates_legacy()
    {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let kek = Arc::new(MemoryKekProvider::new("build-v1"));
        let legacy = Arc::new(MemoryLegacyKeychain::new());

        let k1 = key(&generate_account_id(), CredentialRole::OAuthRefresh, 1);
        let k2 = key(&generate_account_id(), CredentialRole::OAuthRefresh, 1);
        let k_missing = key(&generate_account_id(), CredentialRole::OAuthRefresh, 1);
        legacy.seed(&k1, b"rt-1-init", 100);
        legacy.seed(&k2, b"rt-2-legacy-only", 200);

        let store = MigratingStore::new(
            vault_path,
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );

        // Migrate k1 into vault (unlocks KEK in session).
        assert_eq!(store.load(&k1).unwrap().expose(), b"rt-1-init");

        // update_existing on legacy-only k2 writes new value directly into vault (S2 with legacy_mdat = 200).
        store.update_existing(&k2, b"rt-2-rotated").unwrap();
        let rec2 = store.vault().load_record(&k2).unwrap();
        assert_eq!(&*rec2.secret, b"rt-2-rotated");
        assert_eq!(rec2.legacy_mdat, 200);
        assert_eq!(rec2.flags & RECORD_FLAG_MIGRATED_FROM_LEGACY, RECORD_FLAG_MIGRATED_FROM_LEGACY);

        // update_existing on key absent from BOTH vault and legacy -> NotFound!
        assert_eq!(
            store.update_existing(&k_missing, b"nope").unwrap_err().kind(),
            CredentialErrorKind::NotFound
        );

        // Simulate macOS Keychain locking mid-session (both KEK and legacy return Unavailable):
        kek.set_read_fault(None, Some(KekFault::Unavailable));
        kek.set_list_fault(Some(KekFault::Unavailable));
        kek.set_add_fault(Some(KekFault::Unavailable));
        legacy.set_list_fault(Some(CredentialErrorKind::Unavailable));
        legacy.set_load_fault(None, Some(CredentialErrorKind::Unavailable));

        // OAuth rotation on unlocked session STILL succeeds with ZERO Keychain failures!
        store.update_existing(&k1, b"rt-1-rotated-while-locked").unwrap();
        assert_eq!(
            store.load(&k1).unwrap().expose(),
            b"rt-1-rotated-while-locked"
        );

        // lock_session() zeroizes KEK -> locked Keychain now blocks access.
        store.lock_session();
        assert_eq!(
            store.load(&k1).unwrap_err().kind(),
            CredentialErrorKind::Unavailable
        );
    }

    #[test]
    fn sixty_four_accounts_prompt_budget_sticky_cancel_and_user_retry() {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let kek = Arc::new(MemoryKekProvider::new("build-v1"));
        let legacy = Arc::new(MemoryLegacyKeychain::new());

        let keys: Vec<CredentialKey> = (0..64)
            .map(|_| key(&generate_account_id(), CredentialRole::Incoming, 1))
            .collect();

        // Populate 64 accounts into vault on build-v1.
        let store_v1 = MigratingStore::new(
            vault_path.clone(),
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );
        for (i, k) in keys.iter().enumerate() {
            store_v1.save(k, format!("pw-{i}").as_bytes()).unwrap();
        }
        assert_eq!(legacy.len(), 0, "save() must write to vault only");

        // Same-build relaunch: 0 prompts across 64 accounts!
        kek.reset_counters();
        let store_v1_relaunch = MigratingStore::new(
            vault_path.clone(),
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );
        // While locked, presence returns Unknown and listing is incomplete (0 prompts!).
        assert_eq!(
            store_v1_relaunch.contains_presence(&keys[0]).unwrap(),
            CredentialPresence::Unknown
        );
        assert!(!store_v1_relaunch.list_attrs_with_completeness().unwrap().complete);
        assert_eq!(kek.prompt_count(), 0);
        for (i, k) in keys.iter().enumerate() {
            assert_eq!(
                store_v1_relaunch.load(k).unwrap().expose(),
                format!("pw-{i}").as_bytes()
            );
        }
        assert_eq!(kek.prompt_count(), 0);

        // New build (build-v2): EXACTLY 1 prompt across all 64 accounts!
        kek.set_current_owner("build-v2");
        kek.reset_counters();
        let store_v2 = MigratingStore::new(
            vault_path.clone(),
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );
        for (i, k) in keys.iter().enumerate() {
            assert_eq!(
                store_v2.load(k).unwrap().expose(),
                format!("pw-{i}").as_bytes()
            );
        }
        assert_eq!(kek.prompt_count(), 1);

        // New build (build-v3) with Cancel: EXACTLY 1 prompt across all 64 accounts until user_retry()!
        kek.set_current_owner("build-v3");
        kek.reset_counters();
        kek.set_one_shot_read_fault(None, KekFault::UserCanceled);
        let store_v3 = MigratingStore::new(
            vault_path,
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );
        for k in &keys {
            assert_eq!(
                store_v3.load(k).unwrap_err().kind(),
                CredentialErrorKind::UserCanceled
            );
        }
        assert_eq!(kek.prompt_count(), 1);
        assert!(store_v3.has_sticky_failure());

        // user_retry() clears sticky failure; next load unlocks all 64 accounts with 1 prompt!
        store_v3.user_retry();
        assert!(!store_v3.has_sticky_failure());
        for (i, k) in keys.iter().enumerate() {
            assert_eq!(
                store_v3.load(k).unwrap().expose(),
                format!("pw-{i}").as_bytes()
            );
        }
        assert_eq!(kek.prompt_count(), 2);
    }

    #[test]
    fn delete_removes_both_and_scrubs_legacy_on_acl_blocked_and_orphaned_vault_archives_on_save() {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let kek = Arc::new(MemoryKekProvider::new("build-v1"));
        let legacy = Arc::new(MemoryLegacyKeychain::new());

        let k1 = key(&generate_account_id(), CredentialRole::Incoming, 1);
        let k2 = key(&generate_account_id(), CredentialRole::Incoming, 1);
        let k3 = key(&generate_account_id(), CredentialRole::Incoming, 1);
        legacy.seed(&k1, b"secret-1", 100);
        legacy.seed(&k2, b"secret-2", 200);

        let store = MigratingStore::new(
            vault_path.clone(),
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );
        assert_eq!(store.load(&k1).unwrap().expose(), b"secret-1");
        assert_eq!(store.load(&k2).unwrap().expose(), b"secret-2");

        // Normal delete removes from BOTH vault and legacy.
        assert!(store.delete(&k1).unwrap());
        assert!(!legacy.has_attr(&k1.attr_account()));
        assert_eq!(store.contains_presence(&k1).unwrap(), CredentialPresence::Missing);

        // Delete when legacy returns AclBlocked (-25244) -> 1-byte [0u8] scrub on explicitly deleted key!
        legacy.set_delete_fault(Some(&k2.attr_account()), Some(CredentialErrorKind::AclBlocked));
        assert!(store.delete(&k2).unwrap());
        assert_eq!(legacy.scrub_count(), 1);
        assert_eq!(
            legacy.raw_secret(&k2).as_deref(),
            Some([0u8].as_slice()),
            "explicitly deleted key blocked by -25244 must be scrubbed to 1-byte [0u8]"
        );
        legacy.set_delete_fault(None, None);

        // Seed k3 in vault only, then wipe KEK to test orphaned vault (KekMissing).
        store.save(&k3, b"vault-only-secret").unwrap();
        let original_bytes = fs::read(&vault_path).unwrap();
        let old_kek_id = parse_vault_header(&original_bytes).unwrap().kek_id;

        store.lock_session();
        kek.wipe_all_copies();

        assert_eq!(
            store.contains_presence(&k3).unwrap(),
            CredentialPresence::Missing,
            "orphaned vault with 0 KEK copies must report Missing"
        );
        assert_eq!(
            store.load(&k3).unwrap_err().kind(),
            CredentialErrorKind::KekMissing
        );
        assert!(
            !VaultStore::<SharedMemoryKek>::orphaned_vault_path(&vault_path).exists(),
            "load() must NEVER archive orphaned vault"
        );

        // Explicit save archives to credentials.vault.orphaned and initializes fresh KEK + vault.
        store.save(&k3, b"fresh-recovered-secret").unwrap();
        let orphaned = VaultStore::<SharedMemoryKek>::orphaned_vault_path(&vault_path);
        assert_eq!(fs::read(&orphaned).unwrap(), original_bytes);
        let new_kek_id = parse_vault_header(&fs::read(&vault_path).unwrap())
            .unwrap()
            .kek_id;
        assert_ne!(new_kek_id, old_kek_id);
        assert_eq!(store.load(&k3).unwrap().expose(), b"fresh-recovered-secret");
    }

    #[test]
    fn prune_then_reuse_keeps_live_key_and_locked_listing_is_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let kek = Arc::new(MemoryKekProvider::new("build-v1"));
        let legacy = Arc::new(MemoryLegacyKeychain::new());

        let id = generate_account_id();
        let k_live = key(&id, CredentialRole::Incoming, 1);
        let k_orphan = key(&id, CredentialRole::Incoming, 2);
        let k_reused = key(&id, CredentialRole::Incoming, 3);
        let k_legacy_only = key(&generate_account_id(), CredentialRole::Incoming, 1);
        legacy.seed(&k_legacy_only, b"legacy-pw", 100);

        let store = MigratingStore::new(
            vault_path,
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );
        store.save(&k_live, b"live").unwrap();
        store.save(&k_orphan, b"orphan").unwrap();
        store.save(&k_reused, b"old-staged").unwrap();

        // Lock session: listing MUST return complete = false, 0 KEK prompts, and legacy key still Saved.
        store.lock_session();
        kek.reset_counters();
        let listing = store.list_attrs_with_completeness().unwrap();
        assert!(!listing.complete);
        assert_eq!(kek.prompt_count(), 0);
        assert_eq!(kek.own_read_count(), 0);
        assert_eq!(
            store.contains_presence(&k_live).unwrap(),
            CredentialPresence::Unknown
        );
        assert_eq!(
            store.contains_presence(&k_legacy_only).unwrap(),
            CredentialPresence::Saved
        );

        // Queue orphan + reused while locked (0 KEK reads), then reuse k_reused via save().
        store.queue_orphan_prune(vec![k_orphan.attr_account(), k_reused.attr_account()]);
        assert_eq!(kek.own_read_count(), 0);
        store.save(&k_reused, b"reused-fresh").unwrap();

        // Even once unlocked, an incomplete legacy listing keeps complete == false!
        legacy.set_list_complete(false);
        assert!(!store.list_attrs_with_completeness().unwrap().complete);
        legacy.set_list_complete(true);
        assert!(store.list_attrs_with_completeness().unwrap().complete);

        assert_eq!(store.load(&k_live).unwrap().expose(), b"live");
        assert_eq!(store.load(&k_reused).unwrap().expose(), b"reused-fresh");
        assert_eq!(
            store.load(&k_orphan).unwrap_err().kind(),
            CredentialErrorKind::NotFound
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn oauth_rotation_with_migrating_store_locked_keychain_and_failed_vault_write_publishes_no_at(
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        use crate::account_catalog::OAuthAccountRef;
        use crate::oauth::{
            ClientIdFormat, OAuth2ProviderRegistry, OAuth2ProviderSpec, OAuthHttpsEndpoint,
            OAuthMailScope, OAuthTokenService,
        };

        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let cert_der = rustls::pki_types::CertificateDer::from(cert.cert.der().to_vec());
        let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()),
        );
        let tls_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls_cfg));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let returned_rt = Arc::new(Mutex::new(String::from("rt-rotated-while-locked")));
        let hits = Arc::new(AtomicUsize::new(0));
        let returned_rt_srv = Arc::clone(&returned_rt);
        let hits_srv = Arc::clone(&hits);
        let srv = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let returned_rt = Arc::clone(&returned_rt_srv);
                let hits = Arc::clone(&hits_srv);
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut buf = [0u8; 4096];
                    let _ = tls.read(&mut buf).await;
                    let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    let rt = returned_rt.lock().unwrap().clone();
                    let body = format!(
                        r#"{{"access_token":"at-{n}","refresh_token":"{rt}","expires_in":3600,"token_type":"Bearer","scope":"imap"}}"#
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.flush().await;
                });
            }
        });

        let mut spec = OAuth2ProviderSpec::microsoft();
        spec.id = "test_vault_oauth".into();
        spec.token_endpoint = OAuthHttpsEndpoint::new("127.0.0.1", port, "/token");
        spec.default_client_id = Some("client-vault".into());
        spec.client_id_env_var = None;
        spec.client_id_format = ClientIdFormat::NonEmptyAscii;
        spec.scopes = vec!["imap".into()];
        spec.required_imap_scope = "imap".into();
        spec.required_smtp_scope = "imap".into();
        spec.extra_root_ca_der = Some(cert.cert.der().to_vec());

        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let kek = Arc::new(MemoryKekProvider::new("build-v1"));
        let legacy = Arc::new(MemoryLegacyKeychain::new());
        let store = Arc::new(MigratingStore::new(
            vault_path.clone(),
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        ));

        let acct = generate_account_id();
        let rt_key = key(&acct, CredentialRole::OAuthRefresh, 1);
        store.save(&rt_key, b"rt-initial").unwrap();
        let oauth_ref = OAuthAccountRef {
            provider: "test_vault_oauth".into(),
            client_id: "client-vault".into(),
            issuer: "https://login.microsoftonline.com/test/v2.0".into(),
            subject: "sub-vault".into(),
            credential_generation: 1,
        };

        let svc = OAuthTokenService::new(
            Arc::new(OAuth2ProviderRegistry::from_specs([spec])),
            store.clone(),
            None,
        );

        // 1. Keychain locks mid-session after unlock -> OAuth RT rotation STILL succeeds!
        kek.set_read_fault(None, Some(KekFault::Unavailable));
        kek.set_list_fault(Some(KekFault::Unavailable));
        kek.set_add_fault(Some(KekFault::Unavailable));
        legacy.set_list_fault(Some(CredentialErrorKind::Unavailable));
        legacy.set_load_fault(None, Some(CredentialErrorKind::Unavailable));

        let at1 = svc
            .get_access_token(&acct, &oauth_ref, OAuthMailScope::Imap)
            .await
            .unwrap();
        assert_eq!(at1.as_str(), "at-1");
        assert_eq!(
            store.load(&rt_key).unwrap().expose(),
            b"rt-rotated-while-locked"
        );

        // 2. Failed vault write during RT rotation MUST NOT publish access_token!
        svc.purge_account(&acct).await;
        *returned_rt.lock().unwrap() = "rt-rotated-should-fail-write".into();
        // On Unix, chmod 0500 (owner r-x, still passes 0700 group/other mask) allows vault read
        // while rejecting temp file creation PRE-rename, leaving old RT intact and publishing no AT.
        #[cfg(unix)]
        {
            use crate::oauth::OAuthErrorKind;
            use std::os::unix::fs::PermissionsExt as _;

            let parent = vault_path.parent().unwrap().to_path_buf();
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o500)).unwrap();
            let err = svc
                .get_access_token(&acct, &oauth_ref, OAuthMailScope::Imap)
                .await
                .unwrap_err();
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(err.kind, OAuthErrorKind::CredentialStoreFailed);
            // Old RT remains intact in vault.
            assert_eq!(
                store.load(&rt_key).unwrap().expose(),
                b"rt-rotated-while-locked"
            );
            // Verify AT was NOT published to cache: next call MUST hit token endpoint (hits increases)!
            let hits_before = hits.load(Ordering::SeqCst);
            let at_next = svc
                .get_access_token(&acct, &oauth_ref, OAuthMailScope::Imap)
                .await
                .unwrap();
            assert_eq!(hits.load(Ordering::SeqCst), hits_before + 1);
            assert_eq!(at_next.as_str(), format!("at-{}", hits_before + 1));
        }

        srv.abort();
    }

    // —— PR 3：同版本第 2 次启动旧条目安全清理（S2 -> S3）回归测试 ——

    #[test]
    fn pr3_cleanup_never_runs_in_migrating_launch_and_cleans_on_launch_two_in_single_write() {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let kek = Arc::new(MemoryKekProvider::new("build-v1"));
        let legacy = Arc::new(MemoryLegacyKeychain::new());

        let k1 = key(&generate_account_id(), CredentialRole::Incoming, 1);
        let k2 = key(&generate_account_id(), CredentialRole::OAuthRefresh, 1);
        let k_gone = key(&generate_account_id(), CredentialRole::Outgoing, 1);
        legacy.seed(&k1, b"pw-1", 1_700_000_100);
        legacy.seed(&k2, b"rt-2", 1_700_000_200);
        legacy.seed(&k_gone, b"smtp-3", 1_700_000_300);

        let referenced: HashSet<String> = [k1.attr_account(), k2.attr_account(), k_gone.attr_account()]
            .into_iter()
            .collect();

        // Launch #1: lazy migrate all 3 keys into vault (S0 -> S2).
        let launch1 = MigratingStore::new(
            vault_path.clone(),
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );
        assert_eq!(launch1.load(&k1).unwrap().expose(), b"pw-1");
        assert_eq!(launch1.load(&k2).unwrap().expose(), b"rt-2");
        assert_eq!(launch1.load(&k_gone).unwrap().expose(), b"smtp-3");
        let seq_before_launch1_cleanup = launch1.vault().last_authenticated_seq().unwrap();

        // Calling after_startup_settled in Launch #1 MUST be a complete no-op:
        // migrated_launch == current_launch_id -> 0 legacy deletes, 0 vault writes!
        legacy.reset_counters();
        launch1.after_startup_settled(&referenced);
        assert_eq!(
            legacy.delete_count(),
            0,
            "cleanup MUST NEVER delete legacy items in the migrating launch"
        );
        assert_eq!(
            legacy.list_count(),
            0,
            "cleanup in migrating launch must skip even listing when no prior-launch candidates exist"
        );
        assert_eq!(
            launch1.vault().last_authenticated_seq().unwrap(),
            seq_before_launch1_cleanup
        );
        assert!(legacy.has_attr(&k1.attr_account()));
        assert!(legacy.has_attr(&k2.attr_account()));

        // Manually remove k_gone from legacy between launches (simulating already-gone legacy item).
        assert!(legacy.delete_legacy(&k_gone).unwrap());

        // Launch #2 (same build):
        // First, BEFORE vault is authenticated in Launch #2, after_startup_settled MUST be a no-op!
        legacy.reset_counters();
        kek.reset_counters();
        let launch2 = MigratingStore::new(
            vault_path,
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );
        launch2.after_startup_settled(&referenced);
        assert_eq!(kek.own_read_count(), 0, "cleanup MUST NEVER unlock KEK");
        assert_eq!(kek.prompt_count(), 0, "cleanup MUST NEVER prompt KEK");
        assert_eq!(legacy.delete_count(), 0);
        assert_eq!(legacy.list_count(), 0);

        // Authenticate vault in Launch #2 by loading k1 (0 prompts on same build).
        assert_eq!(launch2.load(&k1).unwrap().expose(), b"pw-1");
        let seq_before_cleanup = launch2.vault().last_authenticated_seq().unwrap();

        // Now after_startup_settled cleans up k1 + k2 AND clears k_gone flag in ONE atomic vault write!
        launch2.after_startup_settled(&referenced);
        assert_eq!(legacy.delete_count(), 2);
        assert!(!legacy.has_attr(&k1.attr_account()));
        assert!(!legacy.has_attr(&k2.attr_account()));
        assert_eq!(
            launch2.vault().last_authenticated_seq().unwrap(),
            seq_before_cleanup + 1,
            "ALL FLAG_HAS_LEGACY clears must persist in ONE single atomic vault write"
        );

        // Verify all 3 records transitioned S2 -> S3 (FLAG_HAS_LEGACY cleared) and secrets intact!
        for (k, expected) in [
            (&k1, b"pw-1".as_slice()),
            (&k2, b"rt-2".as_slice()),
            (&k_gone, b"smtp-3".as_slice()),
        ] {
            let rec = launch2.vault().load_record(k).unwrap();
            assert_eq!(rec.flags & RECORD_FLAG_MIGRATED_FROM_LEGACY, 0);
            assert_eq!(&*rec.secret, expected);
        }

        // Calling after_startup_settled a second time skips disk write completely (seq unchanged, 0 list calls)!
        legacy.reset_counters();
        let seq_after_cleanup = launch2.vault().last_authenticated_seq().unwrap();
        launch2.after_startup_settled(&referenced);
        assert_eq!(launch2.vault().last_authenticated_seq().unwrap(), seq_after_cleanup);
        assert_eq!(legacy.list_count(), 0);
    }

    #[test]
    fn pr3_cleanup_refuses_delete_when_legacy_mdat_increased_after_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let kek = Arc::new(MemoryKekProvider::new("build-v1"));
        let legacy = Arc::new(MemoryLegacyKeychain::new());

        let k_rotated = key(&generate_account_id(), CredentialRole::OAuthRefresh, 1);
        let k_unchanged = key(&generate_account_id(), CredentialRole::Incoming, 1);
        legacy.seed(&k_rotated, b"rt-old", 1_700_000_100);
        legacy.seed(&k_unchanged, b"pw-same", 1_700_000_200);

        let referenced: HashSet<String> = [k_rotated.attr_account(), k_unchanged.attr_account()]
            .into_iter()
            .collect();

        // Launch #1: migrate both.
        let launch1 = MigratingStore::new(
            vault_path.clone(),
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );
        assert_eq!(launch1.load(&k_rotated).unwrap().expose(), b"rt-old");
        assert_eq!(launch1.load(&k_unchanged).unwrap().expose(), b"pw-same");

        // Between launches, user rolled back to preview.5 which rotated k_rotated in-place (mdat increased!).
        legacy.update_in_place_as_old_build(&k_rotated, b"rt-fresher-from-old-build", 1_700_000_999);

        // Launch #2: unlock vault via k_unchanged, then run after_startup_settled:
        // - k_unchanged (mdat == 1_700_000_200) IS deleted and cleared to S3.
        // - k_rotated (mdat == 1_700_000_999 > 1_700_000_100) MUST NOT be deleted and keeps FLAG_HAS_LEGACY!
        let launch2 = MigratingStore::new(
            vault_path,
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );
        assert_eq!(launch2.load(&k_unchanged).unwrap().expose(), b"pw-same");
        launch2.after_startup_settled(&referenced);

        assert!(!legacy.has_attr(&k_unchanged.attr_account()));
        assert_eq!(
            legacy.raw_secret(&k_rotated).as_deref(),
            Some(b"rt-fresher-from-old-build".as_slice()),
            "newer legacy item MUST NOT be deleted by cleanup"
        );
        let rec_rot = launch2.vault().load_record(&k_rotated).unwrap();
        assert_eq!(
            rec_rot.flags & RECORD_FLAG_MIGRATED_FROM_LEGACY,
            RECORD_FLAG_MIGRATED_FROM_LEGACY
        );

        // Next load of k_rotated detects newer mdat and re-migrates the fresh token into vault!
        assert_eq!(
            launch2.load(&k_rotated).unwrap().expose(),
            b"rt-fresher-from-old-build"
        );
        assert_eq!(
            launch2.vault().load_record(&k_rotated).unwrap().legacy_mdat,
            1_700_000_999
        );
    }

    #[test]
    fn pr3_cleanup_acl_blocked_preserves_referenced_and_scrubs_only_unreferenced() {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let kek = Arc::new(MemoryKekProvider::new("build-v1"));
        let legacy = Arc::new(MemoryLegacyKeychain::new());

        let k_ref = key(&generate_account_id(), CredentialRole::Incoming, 1);
        let k_unref = key(&generate_account_id(), CredentialRole::Incoming, 2);
        legacy.seed(&k_ref, b"live-referenced-secret", 1_700_000_100);
        legacy.seed(&k_unref, b"stale-unreferenced-secret", 1_700_000_200);

        // Launch #1: migrate both into vault.
        let launch1 = MigratingStore::new(
            vault_path.clone(),
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );
        assert_eq!(launch1.load(&k_ref).unwrap().expose(), b"live-referenced-secret");
        assert_eq!(
            launch1.load(&k_unref).unwrap().expose(),
            b"stale-unreferenced-secret"
        );

        // Simulate Allow Once / E6 (-25244 AclBlocked) on legacy delete for BOTH keys!
        legacy.set_delete_fault(None, Some(CredentialErrorKind::AclBlocked));
        legacy.reset_counters();

        // Only k_ref is referenced by accounts.toml; k_unref is unreferenced (e.g. rotated/removed).
        let referenced: HashSet<String> = [k_ref.attr_account()].into_iter().collect();

        // Launch #2: unlock vault, then run after_startup_settled.
        let launch2 = MigratingStore::new(
            vault_path,
            SharedMemoryKek(Arc::clone(&kek)),
            SharedMemoryLegacy(Arc::clone(&legacy)),
        );
        assert_eq!(launch2.load(&k_ref).unwrap().expose(), b"live-referenced-secret");
        let seq_before = launch2.vault().last_authenticated_seq().unwrap();

        launch2.after_startup_settled(&referenced);

        // 1. Referenced key blocked by -25244 MUST stay 100% intact (NEVER scrubbed!) and keep FLAG_HAS_LEGACY.
        assert_eq!(
            legacy.raw_secret(&k_ref).as_deref(),
            Some(b"live-referenced-secret".as_slice()),
            "referenced legacy secret MUST NEVER be corrupted on -25244"
        );
        assert_eq!(
            launch2.vault().load_record(&k_ref).unwrap().flags & RECORD_FLAG_MIGRATED_FROM_LEGACY,
            RECORD_FLAG_MIGRATED_FROM_LEGACY
        );

        // 2. Unreferenced key blocked by -25244 IS 1-byte [0u8] scrubbed and cleared to S3!
        assert_eq!(legacy.scrub_count(), 1);
        assert_eq!(
            legacy.raw_secret(&k_unref).as_deref(),
            Some([0u8].as_slice()),
            "unreferenced legacy item blocked by -25244 must be scrubbed to 1-byte [0u8]"
        );
        assert_eq!(
            launch2.vault().load_record(&k_unref).unwrap().flags & RECORD_FLAG_MIGRATED_FROM_LEGACY,
            0
        );
        assert_eq!(launch2.vault().last_authenticated_seq().unwrap(), seq_before + 1);

        // 3. When ONLY referenced -25244 key remains, another after_startup_settled skips vault write!
        let seq_after = launch2.vault().last_authenticated_seq().unwrap();
        launch2.after_startup_settled(&referenced);
        assert_eq!(launch2.vault().last_authenticated_seq().unwrap(), seq_after);
        assert_eq!(legacy.scrub_count(), 1);
    }

    /// 隔离临时 `HOME` 真实 macOS `Security.framework` 端到端测试（`MacosKeychainStore` + `MacosKekProvider` + `MigratingStore`）：
    /// 绝不触碰当前用户的真实 `login.keychain-db`。
    /// 手动运行：`cargo test --offline --locked -p maild --lib macos_isolated_ -- --ignored --test-threads=1 --nocapture`
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "spawns an isolated temp-HOME macOS keychain via `security` CLI to verify real Security.framework FFI"]
    fn macos_isolated_migrating_store_real_keychain_e2e() {
        use std::process::Command;

        let temp_home = tempfile::tempdir().unwrap();
        let keychains_dir = temp_home.path().join("Library").join("Keychains");
        let prefs_dir = temp_home.path().join("Library").join("Preferences");
        fs::create_dir_all(&keychains_dir).unwrap();
        // 必须先创建 Library/Preferences，确保 `security default-keychain` 写入 temp_home 内的 plist。
        fs::create_dir_all(&prefs_dir).unwrap();
        // 避免命名为 login.keychain（macOS 27 securityd 对 login.keychain* 走 dp_login 特判）。
        let kc_path = keychains_dir.join("vault-test.keychain-db");
        let kc_pass = "isolated-migrating-test-pass";

        let run_security = |args: &[&str]| {
            let output = Command::new("/usr/bin/security")
                .args(args)
                .env("HOME", temp_home.path())
                .output()
                .expect("run /usr/bin/security");
            assert!(
                output.status.success(),
                "security {:?} failed: stdout={} stderr={}",
                args,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        };

        let kc_str = kc_path.to_str().unwrap();
        run_security(&["create-keychain", "-p", kc_pass, kc_str]);
        run_security(&["default-keychain", "-d", "user", "-s", kc_str]);
        run_security(&["list-keychains", "-d", "user", "-s", kc_str]);
        run_security(&["unlock-keychain", "-p", kc_pass, kc_str]);

        let exe = std::env::current_exe().unwrap();
        let output = Command::new(exe)
            .args([
                "--exact",
                "credential_migrating::tests::macos_isolated_migrating_store_real_keychain_subprocess_helper",
                "--ignored",
                "--nocapture",
            ])
            .env("HOME", temp_home.path())
            .env("MAILD_ISOLATED_MIGRATING_SUBPROCESS", "1")
            .output()
            .expect("spawn isolated migrating child process");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "isolated migrating child failed or ran 0 tests:\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "internal child helper for macos_isolated_migrating_store_real_keychain_e2e"]
    fn macos_isolated_migrating_store_real_keychain_subprocess_helper() {
        use std::os::unix::fs::PermissionsExt as _;

        use crate::credential::MacosKeychainStore;
        use crate::credential_kek::MacosKekProvider;

        // Guard so direct `--ignored` runs NEVER touch the real user login keychain.
        if std::env::var_os("MAILD_ISOLATED_MIGRATING_SUBPROCESS").is_none() {
            return;
        }

        let temp_home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let vault_path = private_vault_path(&temp_home);
        let legacy = MacosKeychainStore;

        // 1. Real MacosKeychainStore FFI verification on 3 legacy accounts.
        let (initial_map, initial_complete) = legacy.list_attrs_with_mdat().unwrap();
        assert!(initial_complete);
        assert!(initial_map.is_empty());

        let k1 = key(&generate_account_id(), CredentialRole::Incoming, 1);
        let k2 = key(&generate_account_id(), CredentialRole::OAuthRefresh, 1);
        let k3 = key(&generate_account_id(), CredentialRole::Outgoing, 1);
        let k_absent = key(&generate_account_id(), CredentialRole::Incoming, 9);

        legacy.save(&k1, b"legacy-imap-pw-1").unwrap();
        legacy.save(&k2, b"legacy-oauth-rt-2").unwrap();
        legacy.save(&k3, b"legacy-smtp-pw-3").unwrap();
        legacy
            .update_existing(&k3, b"legacy-smtp-pw-3-updated")
            .unwrap();
        assert_eq!(
            legacy.load(&k3).unwrap().expose(),
            b"legacy-smtp-pw-3-updated"
        );
        assert!(legacy.contains(&k1).unwrap());
        assert!(legacy.contains(&k2).unwrap());
        assert!(legacy.contains(&k3).unwrap());
        assert!(!legacy.contains(&k_absent).unwrap());

        let (mdat_map, complete) = legacy.list_attrs_with_mdat().unwrap();
        assert!(complete, "list_attrs_with_mdat must report complete=true");
        assert_eq!(mdat_map.len(), 3);
        for (k, expected_secret) in [
            (&k1, b"legacy-imap-pw-1".as_slice()),
            (&k2, b"legacy-oauth-rt-2".as_slice()),
            (&k3, b"legacy-smtp-pw-3-updated".as_slice()),
        ] {
            let attr = k.attr_account();
            let list_mdat = *mdat_map
                .get(&attr)
                .expect("account must appear in list_attrs_with_mdat");
            assert!(
                list_mdat > 1_700_000_000,
                "expected valid Unix mdat timestamp, got {list_mdat}"
            );
            assert_eq!(legacy.mdat_for(k).unwrap(), Some(list_mdat));

            let (loaded_secret, loaded_mdat) = legacy.load_with_mdat(k).unwrap();
            assert_eq!(loaded_secret.expose(), expected_secret);
            assert_eq!(
                loaded_mdat, list_mdat,
                "load_with_mdat timestamp must match list_attrs_with_mdat"
            );
        }
        assert_eq!(legacy.mdat_for(&k_absent).unwrap(), None);

        let referenced: HashSet<String> = [k1.attr_account(), k2.attr_account(), k3.attr_account()]
            .into_iter()
            .collect();

        // 2. MigratingStore Launch #1: lazy migration S0 -> S1 -> S2; legacy items stay intact.
        let launch1 = MigratingStore::new(
            vault_path.clone(),
            MacosKekProvider::new(),
            MacosKeychainStore,
        );
        assert!(!vault_path.exists());
        assert_eq!(
            launch1.contains_presence(&k1).unwrap(),
            CredentialPresence::Saved
        );
        assert_eq!(launch1.load(&k1).unwrap().expose(), b"legacy-imap-pw-1");
        assert_eq!(launch1.load(&k2).unwrap().expose(), b"legacy-oauth-rt-2");
        assert_eq!(
            launch1.load(&k3).unwrap().expose(),
            b"legacy-smtp-pw-3-updated"
        );

        let meta = fs::metadata(&vault_path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        for k in [&k1, &k2, &k3] {
            let rec = launch1.vault().load_record(k).unwrap();
            assert_eq!(
                rec.flags & RECORD_FLAG_MIGRATED_FROM_LEGACY,
                RECORD_FLAG_MIGRATED_FROM_LEGACY
            );
            assert_eq!(rec.legacy_mdat, mdat_map[&k.attr_account()]);
            assert_eq!(rec.migrated_launch, launch1.vault().launch_id());
        }

        // Launch #1 after_startup_settled MUST NOT delete any legacy items!
        launch1.after_startup_settled(&referenced);
        let (after_l1_map, after_l1_complete) = legacy.list_attrs_with_mdat().unwrap();
        assert!(after_l1_complete);
        assert_eq!(after_l1_map.len(), 3);

        // 3. MigratingStore Launch #2 (new launch_id): loads all 3 from vault + deletes all 3 legacy items (S2 -> S3).
        let launch2 = MigratingStore::new(
            vault_path.clone(),
            MacosKekProvider::new(),
            MacosKeychainStore,
        );
        assert_ne!(launch2.vault().launch_id(), launch1.vault().launch_id());

        // Before vault unlock, after_startup_settled must be a no-op.
        launch2.after_startup_settled(&referenced);
        assert_eq!(legacy.list_attrs_with_mdat().unwrap().0.len(), 3);

        assert_eq!(launch2.load(&k1).unwrap().expose(), b"legacy-imap-pw-1");
        assert_eq!(launch2.load(&k2).unwrap().expose(), b"legacy-oauth-rt-2");
        assert_eq!(
            launch2.load(&k3).unwrap().expose(),
            b"legacy-smtp-pw-3-updated"
        );

        launch2.after_startup_settled(&referenced);
        let (after_l2_map, after_l2_complete) = legacy.list_attrs_with_mdat().unwrap();
        assert!(after_l2_complete);
        assert!(
            after_l2_map.is_empty(),
            "all 3 legacy items must be deleted from real keychain after Launch #2 cleanup, remaining: {after_l2_map:?}"
        );
        for (k, expected_secret) in [
            (&k1, b"legacy-imap-pw-1".as_slice()),
            (&k2, b"legacy-oauth-rt-2".as_slice()),
            (&k3, b"legacy-smtp-pw-3-updated".as_slice()),
        ] {
            assert!(!legacy.contains(k).unwrap());
            assert_eq!(
                legacy.load_with_mdat(k).unwrap_err().kind(),
                CredentialErrorKind::NotFound
            );
            let rec = launch2.vault().load_record(k).unwrap();
            assert_eq!(rec.flags & RECORD_FLAG_MIGRATED_FROM_LEGACY, 0);
            assert_eq!(&*rec.secret, expected_secret);
        }

        // Launch #3 confirms vault-only operation after S3 transition.
        let launch3 = MigratingStore::new(
            vault_path,
            MacosKekProvider::new(),
            MacosKeychainStore,
        );
        assert_eq!(launch3.load(&k1).unwrap().expose(), b"legacy-imap-pw-1");
        assert_eq!(launch3.load(&k2).unwrap().expose(), b"legacy-oauth-rt-2");
        assert_eq!(
            launch3.load(&k3).unwrap().expose(),
            b"legacy-smtp-pw-3-updated"
        );

        // 4. scrub_unreferenced_legacy on an isolated unreferenced item overwrites secret to 1-byte [0u8].
        let k_unref = key(&generate_account_id(), CredentialRole::Incoming, 7);
        legacy.save(&k_unref, b"stale-unreferenced-secret").unwrap();
        let (single_map, single_complete) = legacy.list_attrs_with_mdat().unwrap();
        assert!(single_complete);
        assert_eq!(single_map.len(), 1);
        assert!(single_map[&k_unref.attr_account()] > 1_700_000_000);
        assert_eq!(
            legacy.load_with_mdat(&k_unref).unwrap().0.expose(),
            b"stale-unreferenced-secret"
        );
        legacy.scrub_unreferenced_legacy(&k_unref).unwrap();
        assert!(legacy.contains(&k_unref).unwrap());
        assert_eq!(legacy.load_with_mdat(&k_unref).unwrap().0.expose(), &[0u8]);
        assert_eq!(legacy.load(&k_unref).unwrap().expose(), &[0u8]);
        // Scrub on absent key succeeds cleanly (-25300 treated as Ok).
        legacy.scrub_unreferenced_legacy(&k_absent).unwrap();
        assert!(legacy.delete(&k_unref).unwrap());
        assert!(!legacy.delete(&k_unref).unwrap());
    }
}
