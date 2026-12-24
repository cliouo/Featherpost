//! credential：凭据存储缝（ADR-0015 §5）。
//!
//! - macOS 生产 provider：Security framework 的 generic password item，
//!   service 固定为 [`account_catalog::CREDENTIAL_SERVICE`]，不 shell out `security`；
//!   - 秘密写盘采用 update-first 精确 3 键谓词 `(class, service, account)`，仅更新 `kSecValueData`
//!     （绝不把 `kSecAttrLabel` 放入匹配谓词；仅在 `-25300` 时 `SecItemAdd` 并写入 label；
//!     遇 `-25299` 并发冲突重试 1 次 `SecItemUpdate`）；
//!   - `contains()` 与 `list_attrs()` 仅查属性（`load_attributes(true)`、`load_data(false)`、
//!     `load_refs(false)`），零解密弹窗，且绝不进入串行秘密写/解密工作队列；
//! - 专用单线程串行凭据工作队列（[`CredentialWorker`]）：所有秘密 `load`/`save`/`update_existing`/
//!   `delete` 在单一工作线程上串行化，无毒化风险、每次 FFI 前检查停机标志、高优处理 OAuth RT
//!   写盘，停机时直接丢弃未开始的任务；
//! - hermetic 测试 provider：内存实现 + 可注入失败点；
//! - 其余平台：返回 unsupported，等待独立阶段。
//!
//! 安全承诺是「不持久化、不长期驻留、尽快清零」：秘密只在认证前取入
//! [`SecretBuffer`]，离开作用域即清零；错误只暴露稳定分类与 OSStatus，
//! 不回传 Keychain localized description。

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use tokio::sync::oneshot;
use zeroize::{Zeroize, Zeroizing};

#[cfg(target_os = "macos")]
use crate::account_catalog::CREDENTIAL_SERVICE;
use crate::account_catalog::CredentialKey;

/// 短生命周期秘密缓冲：离开作用域即清零，Debug/Display 永不回显内容。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretBuffer(Zeroizing<Vec<u8>>);

impl SecretBuffer {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(Zeroizing::new(bytes))
    }

    pub fn expose(&self) -> &[u8] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[secret {} bytes]", self.0.len())
    }
}

/// 清零辅助：显式擦除可变缓冲（协议库边界用）。
pub fn wipe(buffer: &mut [u8]) {
    buffer.zeroize();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialErrorKind {
    /// 平台不支持凭据库（如 Windows provider 未落地）。
    Unsupported,
    /// 凭据库不可用：锁定、需要交互或系统服务失败（例如 macOS `-25308` / `-25291`）。
    Unavailable,
    /// 用户在系统钥匙串授权弹窗中显式取消（macOS `-128` `errSecUserCanceled`）。
    UserCanceled,
    /// 系统钥匙串拒绝访问或认证失败（macOS `-25293` `errSecAuthFailed`）。
    AuthDenied,
    /// 目标 item 不存在（macOS `-25300` `errSecItemNotFound`）。
    NotFound,
    /// 跨构建 ACL / 属主修改被钥匙串拒绝（macOS `-25244` `errSecInvalidOwnerEdit`）。
    AclBlocked,
    /// add-only item 已存在（macOS `-25299` `errSecDuplicateItem`）或查询命中多条歧义副本。
    Duplicate,
    /// 加密凭据保险库文件存在，但经无弹窗属性查询确认对应 KEK 副本数为 0（需用户显式恢复，绝不自动覆盖）。
    KekMissing,
    /// 输入超出平台限制。
    InvalidInput,
    /// 平台错误（附 OSStatus / 原始码）。
    Os,
}

impl CredentialErrorKind {
    /// 用户显式取消或系统钥匙串 ACL/认证拒绝：必须立即停止自动重试循环，
    /// 直到用户显式重连、重授权或手动触发同步。
    pub const fn requires_user_action(self) -> bool {
        matches!(self, Self::UserCanceled | Self::AuthDenied)
    }
}

/// 稳定分类错误：对外只暴露 kind、原始码与固定文案，不含平台描述文本。
#[derive(Debug)]
pub struct CredentialError {
    pub kind: CredentialErrorKind,
    /// 平台原始状态码（macOS 为 OSStatus），仅用于诊断。
    pub status: Option<i32>,
    message: String,
}

impl CredentialError {
    pub(crate) fn new(
        kind: CredentialErrorKind,
        status: Option<i32>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            status,
            message: message.into(),
        }
    }

    pub fn unsupported(platform: &str) -> Self {
        Self::new(
            CredentialErrorKind::Unsupported,
            None,
            format!("{platform} 凭据 provider 尚未落地"),
        )
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(CredentialErrorKind::InvalidInput, None, message)
    }

    pub fn user_canceled(status: Option<i32>) -> Self {
        Self::new(
            CredentialErrorKind::UserCanceled,
            status,
            "已取消系统钥匙串访问授权，请手动重试或重新连接账户",
        )
    }

    pub fn auth_denied(status: Option<i32>) -> Self {
        Self::new(
            CredentialErrorKind::AuthDenied,
            status,
            "系统钥匙串拒绝了凭据访问授权，请解锁或授权后手动重试",
        )
    }

    pub fn shutting_down() -> Self {
        Self::new(
            CredentialErrorKind::Unavailable,
            None,
            "凭据服务正在关闭，已取消未开始的钥匙串操作",
        )
    }

    pub fn acl_blocked(status: Option<i32>) -> Self {
        Self::new(
            CredentialErrorKind::AclBlocked,
            status,
            "当前构建无权修改或删除其他构建创建的钥匙串条目",
        )
    }

    pub fn duplicate(status: Option<i32>, message: impl Into<String>) -> Self {
        Self::new(CredentialErrorKind::Duplicate, status, message)
    }

    pub fn kek_missing() -> Self {
        Self::new(
            CredentialErrorKind::KekMissing,
            None,
            "凭据保险库存在但系统钥匙串中缺少对应的根密钥，请重新保存账户凭据以恢复",
        )
    }

    pub fn unavailable(status: Option<i32>, message: impl Into<String>) -> Self {
        Self::new(CredentialErrorKind::Unavailable, status, message)
    }

    pub fn not_found(status: Option<i32>, message: impl Into<String>) -> Self {
        Self::new(CredentialErrorKind::NotFound, status, message)
    }

    pub fn kind(&self) -> CredentialErrorKind {
        self.kind
    }

    pub const fn is_user_canceled(&self) -> bool {
        matches!(self.kind, CredentialErrorKind::UserCanceled)
    }

    pub const fn is_auth_denied(&self) -> bool {
        matches!(self.kind, CredentialErrorKind::AuthDenied)
    }

    pub const fn requires_user_action(&self) -> bool {
        self.kind.requires_user_action()
    }
}

impl fmt::Display for CredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status {
            Some(status) => write!(f, "{}（status {status}）", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for CredentialError {}

// macOS OSStatus 子集（稳定分类映射用；测试在全平台覆盖映射正确性）。
#[cfg(any(target_os = "macos", test))]
const ERR_SEC_SUCCESS: i32 = 0;
#[cfg(any(target_os = "macos", test))]
const ERR_SEC_USER_CANCELED: i32 = -128;
#[cfg(any(target_os = "macos", test))]
const ERR_SEC_NOT_AVAILABLE: i32 = -25291;
#[cfg(any(target_os = "macos", test))]
const ERR_SEC_AUTH_FAILED: i32 = -25293;
#[cfg(any(target_os = "macos", test))]
const ERR_SEC_DUPLICATE_ITEM: i32 = -25299;
#[cfg(any(target_os = "macos", test))]
const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
#[cfg(any(target_os = "macos", test))]
const ERR_SEC_INTERACTION_NOT_ALLOWED: i32 = -25308;

#[cfg(any(target_os = "macos", test))]
pub(crate) fn map_os_status_code(code: i32) -> CredentialErrorKind {
    match code {
        ERR_SEC_ITEM_NOT_FOUND => CredentialErrorKind::NotFound,
        ERR_SEC_USER_CANCELED => CredentialErrorKind::UserCanceled,
        ERR_SEC_AUTH_FAILED => CredentialErrorKind::AuthDenied,
        ERR_SEC_INTERACTION_NOT_ALLOWED | ERR_SEC_NOT_AVAILABLE => {
            CredentialErrorKind::Unavailable
        }
        _ => CredentialErrorKind::Os,
    }
}

#[cfg(any(target_os = "macos", test))]
fn map_os_status_error(code: i32) -> CredentialError {
    let kind = map_os_status_code(code);
    let message = match kind {
        CredentialErrorKind::NotFound => "系统钥匙串中未找到对应凭据",
        CredentialErrorKind::UserCanceled => {
            "已取消系统钥匙串访问授权，请手动重试或重新连接账户"
        }
        CredentialErrorKind::AuthDenied => {
            "系统钥匙串拒绝了凭据访问授权，请解锁或授权后手动重试"
        }
        CredentialErrorKind::Unavailable => "系统钥匙串已锁定或当前不可交互",
        _ => "Keychain 操作失败",
    };
    CredentialError::new(kind, Some(code), message)
}

#[cfg(target_os = "macos")]
fn map_security_framework_error(error: security_framework::base::Error) -> CredentialError {
    map_os_status_error(error.code())
}

/// 属性枚举结果（区分完整枚举与不完整/截断枚举，防不完整枚举触发孤儿误删）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialAttrListing {
    pub attrs: Vec<String>,
    /// 仅当后端可确认结果完整覆盖本 service 下全部条目时为 `true`。
    pub complete: bool,
}

/// 凭据存储 spine service。实现必须线程安全且无 panicking 路径。
pub trait CredentialStore: Send + Sync {
    /// 创建或更新一个 item。
    fn save(&self, key: &CredentialKey, secret: &[u8]) -> Result<(), CredentialError>;

    /// 仅原位更新已存在的 item（不执行 Add；若不存在则返回 `NotFound`）。
    /// 用于 OAuth2 常规刷新时的 refresh_token 轮换，防止在删除/竞争路径上意外复活条目。
    fn update_existing(&self, key: &CredentialKey, secret: &[u8]) -> Result<(), CredentialError> {
        if !self.contains(key)? {
            return Err(CredentialError::new(
                CredentialErrorKind::NotFound,
                None,
                "待更新的凭据 item 不存在",
            ));
        }
        self.save(key, secret)
    }

    /// 读取一个 item 到短生命周期缓冲。
    fn load(&self, key: &CredentialKey) -> Result<SecretBuffer, CredentialError>;

    /// 删除一个 item；返回是否确实存在过（不存在不算错误）。
    fn delete(&self, key: &CredentialKey) -> Result<bool, CredentialError>;

    /// 枚举本 service 下的全部 account 属性（孤儿收敛与存在性预热用）。
    /// 返回原始字符串，由调用方按严格规范往返解析过滤，避免误删无法解析或非规范的项。
    fn list_attrs(&self) -> Result<Vec<String>, CredentialError>;

    /// 带完整性标记的属性枚举；不完整枚举可用于正向预热，但绝不可用于破坏性孤儿清理。
    fn list_attrs_with_completeness(&self) -> Result<CredentialAttrListing, CredentialError> {
        self.list_attrs().map(|attrs| CredentialAttrListing {
            attrs,
            complete: true,
        })
    }

    /// 存在性检查：仅查元数据属性，绝不触发秘密解密或密码弹窗。
    fn contains(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
        match self.load(key) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == CredentialErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// 当前凭据存储后端是否已实现（macOS Keychain / 测试内存库为 true；Windows/Linux 占位为 false）。
    fn is_supported(&self) -> bool {
        true
    }

    /// 启动 OAuth 授权前显式检查平台凭据库能力，避免浏览器走完流程才在落盘时失败。
    fn check_oauth_storage_supported(&self) -> Result<(), CredentialError> {
        if self.is_supported() {
            Ok(())
        } else {
            Err(CredentialError::unsupported(std::env::consts::OS))
        }
    }
}

pub(crate) fn check_secret_budget(
    key: &CredentialKey,
    secret: &[u8],
    require_non_empty: bool,
) -> Result<(), CredentialError> {
    let limit = key.role.max_secret_bytes();
    if require_non_empty && secret.is_empty() {
        return Err(CredentialError::invalid(format!(
            "{} 秘密长度必须在 1..={limit} 字节",
            key.role.as_str()
        )));
    }
    if secret.len() > limit {
        return Err(CredentialError::invalid(match key.role {
            crate::account_catalog::CredentialRole::OAuthRefresh => {
                format!("OAuth refresh token 超过 {limit} 字节上限")
            }
            _ => format!("秘密超过 {limit} 字节上限"),
        }));
    }
    Ok(())
}

// —— 专用单线程串行凭据工作队列（仅用于秘密 load/save/update_existing/delete） ——

/// 秘密凭据操作优先级：已轮换的 OAuth2 refresh_token 写盘优先于新发起的普通读取/删除。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialOpPriority {
    Normal,
    High,
}

enum CredentialJob {
    Load {
        key: CredentialKey,
        reply: oneshot::Sender<Result<SecretBuffer, CredentialError>>,
    },
    Save {
        key: CredentialKey,
        secret: Zeroizing<Vec<u8>>,
        reply: oneshot::Sender<Result<(), CredentialError>>,
    },
    UpdateExisting {
        key: CredentialKey,
        secret: Zeroizing<Vec<u8>>,
        reply: oneshot::Sender<Result<(), CredentialError>>,
    },
    DeleteAsync {
        key: CredentialKey,
        reply: oneshot::Sender<Result<bool, CredentialError>>,
    },
    DeleteSync {
        key: CredentialKey,
        reply: std::sync::mpsc::SyncSender<Result<bool, CredentialError>>,
    },
}

impl CredentialJob {
    fn fail_shutting_down(self) {
        let err = CredentialError::shutting_down();
        match self {
            CredentialJob::Load { reply, .. } => {
                let _ = reply.send(Err(err));
            }
            CredentialJob::Save { reply, .. } | CredentialJob::UpdateExisting { reply, .. } => {
                let _ = reply.send(Err(err));
            }
            CredentialJob::DeleteAsync { reply, .. } => {
                let _ = reply.send(Err(err));
            }
            CredentialJob::DeleteSync { reply, .. } => {
                let _ = reply.send(Err(err));
            }
        }
    }

    fn execute(self, store: &dyn CredentialStore) {
        match self {
            CredentialJob::Load { key, reply } => {
                let _ = reply.send(store.load(&key));
            }
            CredentialJob::Save { key, secret, reply } => {
                let _ = reply.send(store.save(&key, &secret));
            }
            CredentialJob::UpdateExisting { key, secret, reply } => {
                let _ = reply.send(store.update_existing(&key, &secret));
            }
            CredentialJob::DeleteAsync { key, reply } => {
                let _ = reply.send(store.delete(&key));
            }
            CredentialJob::DeleteSync { key, reply } => {
                let _ = reply.send(store.delete(&key));
            }
        }
    }
}

struct WorkerQueue {
    high: VecDeque<CredentialJob>,
    normal: VecDeque<CredentialJob>,
    thread_spawned: bool,
}

struct WorkerShared {
    store: Arc<dyn CredentialStore>,
    queue: Mutex<WorkerQueue>,
    cvar: Condvar,
    /// 进入停机排空阶段：立即丢弃未开始的普通读/删任务，但短暂放行高优已轮换 OAuth RT 写盘。
    draining_normal: AtomicBool,
    /// 完全停机标志：工作线程在每次 FFI 调用前检查，已入队但未开始的所有任务立即取消。
    shutdown: AtomicBool,
}

impl WorkerShared {
    fn ensure_thread_spawned(self: &Arc<Self>, guard: &mut WorkerQueue) -> Result<(), CredentialError> {
        if guard.thread_spawned {
            return Ok(());
        }
        let shared = Arc::clone(self);
        std::thread::Builder::new()
            .name("maild-cred-worker".into())
            .spawn(move || worker_loop(shared))
            .map_err(|_| {
                CredentialError::new(
                    CredentialErrorKind::Unavailable,
                    None,
                    "无法启动专用凭据工作线程",
                )
            })?;
        guard.thread_spawned = true;
        Ok(())
    }
}

fn drain_queue(queue: &mut VecDeque<CredentialJob>) {
    while let Some(job) = queue.pop_front() {
        job.fail_shutting_down();
    }
}

fn worker_loop(shared: Arc<WorkerShared>) {
    loop {
        let job = {
            let mut guard = shared
                .queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            loop {
                if shared.shutdown.load(Ordering::Acquire) {
                    drain_queue(&mut guard.high);
                    drain_queue(&mut guard.normal);
                    return;
                }
                if let Some(job) = guard.high.pop_front() {
                    break job;
                }
                if shared.draining_normal.load(Ordering::Acquire) {
                    drain_queue(&mut guard.normal);
                } else if let Some(job) = guard.normal.pop_front() {
                    break job;
                }
                guard = shared
                    .cvar
                    .wait(guard)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };

        // 每次进入 Keychain FFI 前复检停机标志，避免取消或关停后继续弹出新的授权窗。
        if shared.shutdown.load(Ordering::Acquire) {
            job.fail_shutting_down();
            continue;
        }

        // 捕获潜在 panic：保证单一凭据工作线程永不死亡或导致锁毒化。
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            job.execute(shared.store.as_ref());
        }));
    }
}

/// 专用单线程串行秘密凭据工作器：
/// - 所有秘密 `load` / `save` / `update_existing` / `delete` 严格在单一工作线程上串行执行，
///   消除进程内并发 `SecItemAdd`/`SecItemUpdate`/`SecItemCopyMatching` 竞态；
/// - 元数据查询（`contains` / `list_attrs`）绝不经过本队列，密码弹窗打开时也不阻塞；
/// - `Drop` 时自动触发 `shutdown()`，后台线程立刻退出无泄漏。
pub struct CredentialWorker {
    shared: Arc<WorkerShared>,
}

impl CredentialWorker {
    pub fn new(store: Arc<dyn CredentialStore>) -> Arc<Self> {
        Arc::new(Self {
            shared: Arc::new(WorkerShared {
                store,
                queue: Mutex::new(WorkerQueue {
                    high: VecDeque::new(),
                    normal: VecDeque::new(),
                    thread_spawned: false,
                }),
                cvar: Condvar::new(),
                draining_normal: AtomicBool::new(false),
                shutdown: AtomicBool::new(false),
            }),
        })
    }

    pub fn store(&self) -> &Arc<dyn CredentialStore> {
        &self.shared.store
    }

    /// 停机阶段 1：取消并拒绝未开始的普通读写/删除，允许高优在途已轮换 OAuth RT 落盘完成。
    pub fn begin_drain_reads(&self) {
        self.shared.draining_normal.store(true, Ordering::SeqCst);
        let mut guard = self
            .shared
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        drain_queue(&mut guard.normal);
        self.shared.cvar.notify_all();
    }

    /// 停机阶段 2：设置停机标志、丢弃全部未开始任务（含高优）并唤醒工作线程退出。
    /// 绝不无限阻塞 `join()`，防止用户未关闭 Keychain 密码弹窗时拖死退出。
    pub fn shutdown(&self) {
        self.shared.draining_normal.store(true, Ordering::SeqCst);
        self.shared.shutdown.store(true, Ordering::SeqCst);
        let mut guard = self
            .shared
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        drain_queue(&mut guard.high);
        drain_queue(&mut guard.normal);
        self.shared.cvar.notify_all();
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shared.shutdown.load(Ordering::Acquire)
    }

    fn enqueue(&self, priority: CredentialOpPriority, job: CredentialJob) {
        if self.shared.shutdown.load(Ordering::Acquire)
            || (priority == CredentialOpPriority::Normal
                && self.shared.draining_normal.load(Ordering::Acquire))
        {
            job.fail_shutting_down();
            return;
        }
        let mut guard = self
            .shared
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.shared.shutdown.load(Ordering::Acquire)
            || (priority == CredentialOpPriority::Normal
                && self.shared.draining_normal.load(Ordering::Acquire))
        {
            drop(guard);
            job.fail_shutting_down();
            return;
        }
        if self.shared.ensure_thread_spawned(&mut guard).is_err() {
            drop(guard);
            job.fail_shutting_down();
            return;
        }
        match priority {
            CredentialOpPriority::High => guard.high.push_back(job),
            CredentialOpPriority::Normal => guard.normal.push_back(job),
        }
        self.shared.cvar.notify_one();
    }

    pub async fn load_async(&self, key: CredentialKey) -> Result<SecretBuffer, CredentialError> {
        let (tx, rx) = oneshot::channel();
        self.enqueue(
            CredentialOpPriority::Normal,
            CredentialJob::Load { key, reply: tx },
        );
        rx.await.unwrap_or_else(|_| {
            Err(CredentialError::new(
                CredentialErrorKind::Unavailable,
                None,
                "凭据读取工作任务异常中止",
            ))
        })
    }

    pub async fn save_async(
        &self,
        key: CredentialKey,
        secret: Zeroizing<Vec<u8>>,
        priority: CredentialOpPriority,
    ) -> Result<(), CredentialError> {
        let (tx, rx) = oneshot::channel();
        self.enqueue(
            priority,
            CredentialJob::Save {
                key,
                secret,
                reply: tx,
            },
        );
        rx.await.unwrap_or_else(|_| {
            Err(CredentialError::new(
                CredentialErrorKind::Unavailable,
                None,
                "凭据写入工作任务异常中止",
            ))
        })
    }

    pub async fn update_existing_async(
        &self,
        key: CredentialKey,
        secret: Zeroizing<Vec<u8>>,
        priority: CredentialOpPriority,
    ) -> Result<(), CredentialError> {
        let (tx, rx) = oneshot::channel();
        self.enqueue(
            priority,
            CredentialJob::UpdateExisting {
                key,
                secret,
                reply: tx,
            },
        );
        rx.await.unwrap_or_else(|_| {
            Err(CredentialError::new(
                CredentialErrorKind::Unavailable,
                None,
                "凭据原位更新工作任务异常中止",
            ))
        })
    }

    pub async fn delete_async(&self, key: CredentialKey) -> Result<bool, CredentialError> {
        let (tx, rx) = oneshot::channel();
        self.enqueue(
            CredentialOpPriority::Normal,
            CredentialJob::DeleteAsync { key, reply: tx },
        );
        rx.await.unwrap_or_else(|_| {
            Err(CredentialError::new(
                CredentialErrorKind::Unavailable,
                None,
                "凭据删除工作任务异常中止",
            ))
        })
    }

    /// 供后台 `spawn_blocking` 孤儿清理同步提交删除，仍复用同一单线程串行凭据工作器。
    pub fn delete_sync(&self, key: CredentialKey) -> Result<bool, CredentialError> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.enqueue(
            CredentialOpPriority::Normal,
            CredentialJob::DeleteSync { key, reply: tx },
        );
        rx.recv().unwrap_or_else(|_| {
            Err(CredentialError::new(
                CredentialErrorKind::Unavailable,
                None,
                "凭据删除工作任务异常中止",
            ))
        })
    }
}

impl Drop for CredentialWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// —— hermetic 内存 provider ——

/// 内存实现：单测与事务故障注入用。键即 [`CredentialKey::attr_account`]。
#[derive(Default)]
pub struct MemoryCredentialStore {
    items: Mutex<HashMap<String, Vec<u8>>>,
    fail_saves: AtomicBool,
    fail_loads: Mutex<Option<CredentialErrorKind>>,
}

impl MemoryCredentialStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注入保存失败点（模拟 Keychain 写入失败的事务回滚路径，不破坏既有条目）。
    pub fn set_save_failure(&self, enabled: bool) {
        self.fail_saves.store(enabled, Ordering::SeqCst);
    }

    /// 注入读取失败点（例如 `Some(CredentialErrorKind::Unavailable)` 模拟钥匙串锁定）。
    pub fn set_load_failure(&self, kind: Option<CredentialErrorKind>) {
        *self.fail_loads.lock().unwrap() = kind;
    }

    /// 测试辅助：插入原始未解析 attr 字符串（用于验证非规范/未知键永不被孤儿收敛误删）。
    #[cfg(test)]
    pub(crate) fn insert_raw_attr(&self, attr: impl Into<String>, secret: &[u8]) {
        self.items
            .lock()
            .unwrap()
            .insert(attr.into(), secret.to_vec());
    }

    #[cfg(test)]
    pub(crate) fn has_raw_attr(&self, attr: &str) -> bool {
        self.items.lock().unwrap().contains_key(attr)
    }

    fn attr(key: &CredentialKey) -> String {
        key.attr_account()
    }
}

impl CredentialStore for MemoryCredentialStore {
    fn save(&self, key: &CredentialKey, secret: &[u8]) -> Result<(), CredentialError> {
        let require_non_empty =
            key.role == crate::account_catalog::CredentialRole::OAuthRefresh;
        check_secret_budget(key, secret, require_non_empty)?;
        if self.fail_saves.load(Ordering::SeqCst) {
            return Err(CredentialError::new(
                CredentialErrorKind::Unavailable,
                None,
                "注入的保存失败",
            ));
        }
        let mut items = self.items.lock().unwrap();
        if let Some(mut previous) = items.insert(Self::attr(key), secret.to_vec()) {
            previous.zeroize();
        }
        Ok(())
    }

    fn update_existing(&self, key: &CredentialKey, secret: &[u8]) -> Result<(), CredentialError> {
        let require_non_empty =
            key.role == crate::account_catalog::CredentialRole::OAuthRefresh;
        check_secret_budget(key, secret, require_non_empty)?;
        if self.fail_saves.load(Ordering::SeqCst) {
            return Err(CredentialError::new(
                CredentialErrorKind::Unavailable,
                None,
                "注入的保存失败",
            ));
        }
        let attr = Self::attr(key);
        let mut items = self.items.lock().unwrap();
        let Some(existing) = items.get_mut(&attr) else {
            return Err(CredentialError::new(
                CredentialErrorKind::NotFound,
                None,
                format!("待更新的凭据 item 不存在: {attr}"),
            ));
        };
        existing.zeroize();
        *existing = secret.to_vec();
        Ok(())
    }

    fn load(&self, key: &CredentialKey) -> Result<SecretBuffer, CredentialError> {
        if let Some(kind) = *self.fail_loads.lock().unwrap() {
            return Err(CredentialError::new(kind, None, "注入的读取失败"));
        }
        let attr = Self::attr(key);
        self.items
            .lock()
            .unwrap()
            .get(&attr)
            .map(|bytes| SecretBuffer::new(bytes.clone()))
            .ok_or_else(|| {
                // 内存 provider 仅用于测试；attr 非秘密，可安全进入诊断信息。
                CredentialError::new(
                    CredentialErrorKind::NotFound,
                    None,
                    format!("凭据 item 不存在: {attr}"),
                )
            })
    }

    fn delete(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
        let removed = self.items.lock().unwrap().remove(&Self::attr(key));
        if let Some(mut secret) = removed {
            secret.zeroize();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn list_attrs(&self) -> Result<Vec<String>, CredentialError> {
        Ok(self.items.lock().unwrap().keys().cloned().collect())
    }

    fn contains(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
        // 仅元数据存在性检查：与 macOS `kSecReturnAttributes` 语义一致，不触发秘密读取故障。
        Ok(self.items.lock().unwrap().contains_key(&Self::attr(key)))
    }
}

// —— macOS Keychain update-first 状态机与直接 Security.framework FFI ——

/// Update-first 状态机（供 macOS 生产路径与跨平台单元测试共享）：
/// (a) 先以精确 `(class, service, account)` 谓词执行仅改 `kSecValueData` 的 `SecItemUpdate`；
/// (b) 仅当返回 `errSecItemNotFound (-25300)` 时执行带 `kSecAttrLabel` 的 `SecItemAdd`；
/// (c) 若 `SecItemAdd` 遭遇并发 `errSecDuplicateItem (-25299)`，仅重试 1 次 `SecItemUpdate`。
#[cfg(any(target_os = "macos", test))]
fn save_update_first_with<FUpdate, FAdd>(
    mut do_update: FUpdate,
    mut do_add: FAdd,
) -> Result<(), CredentialError>
where
    FUpdate: FnMut() -> i32,
    FAdd: FnMut() -> i32,
{
    match do_update() {
        ERR_SEC_SUCCESS => Ok(()),
        ERR_SEC_ITEM_NOT_FOUND => match do_add() {
            ERR_SEC_SUCCESS => Ok(()),
            ERR_SEC_DUPLICATE_ITEM => match do_update() {
                ERR_SEC_SUCCESS => Ok(()),
                code => Err(map_os_status_error(code)),
            },
            code => Err(map_os_status_error(code)),
        },
        code => Err(map_os_status_error(code)),
    }
}

#[cfg(target_os = "macos")]
mod macos_sec_ffi {
    use std::ffi::c_void;
    use std::ptr;

    #[repr(C)]
    struct CfOpaque {
        _private: [u8; 0],
    }

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const ERR_SEC_PARAM: i32 = -50;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFAllocatorDefault: *const c_void;
        static kCFTypeDictionaryKeyCallBacks: CfOpaque;
        static kCFTypeDictionaryValueCallBacks: CfOpaque;

        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> *const c_void;
        fn CFDataCreate(alloc: *const c_void, bytes: *const u8, length: isize) -> *const c_void;
        fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const CfOpaque,
            value_callbacks: *const CfOpaque,
        ) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "Security", kind = "framework")]
    extern "C" {
        static kSecClass: *const c_void;
        static kSecClassGenericPassword: *const c_void;
        static kSecAttrService: *const c_void;
        static kSecAttrAccount: *const c_void;
        static kSecAttrLabel: *const c_void;
        static kSecValueData: *const c_void;

        fn SecItemAdd(attributes: *const c_void, result: *mut *const c_void) -> i32;
        fn SecItemUpdate(query: *const c_void, attributes_to_update: *const c_void) -> i32;
    }

    struct CfOwned(*const c_void);

    impl CfOwned {
        fn new(ptr: *const c_void) -> Option<Self> {
            if ptr.is_null() {
                None
            } else {
                Some(Self(ptr))
            }
        }

        fn as_ptr(&self) -> *const c_void {
            self.0
        }
    }

    impl Drop for CfOwned {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was obtained from a CoreFoundation Create-rule API.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn cf_string(s: &str) -> Option<CfOwned> {
        let len = isize::try_from(s.len()).ok()?;
        // SAFETY: `s.as_ptr()` is valid for `len` UTF-8 bytes; CF copies them.
        let ptr = unsafe {
            CFStringCreateWithBytes(
                kCFAllocatorDefault,
                s.as_ptr(),
                len,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        CfOwned::new(ptr)
    }

    fn cf_data(bytes: &[u8]) -> Option<CfOwned> {
        let len = isize::try_from(bytes.len()).ok()?;
        // SAFETY: `bytes.as_ptr()` is valid for `len` bytes; CF copies them.
        let ptr = unsafe { CFDataCreate(kCFAllocatorDefault, bytes.as_ptr(), len) };
        CfOwned::new(ptr)
    }

    fn cf_dictionary(pairs: &[(*const c_void, *const c_void)]) -> Option<CfOwned> {
        let count = isize::try_from(pairs.len()).ok()?;
        let mut keys: Vec<*const c_void> = Vec::with_capacity(pairs.len());
        let mut vals: Vec<*const c_void> = Vec::with_capacity(pairs.len());
        for &(k, v) in pairs {
            keys.push(k);
            vals.push(v);
        }
        // SAFETY: `keys` and `vals` contain `count` valid CFTypeRefs and standard callbacks.
        let ptr = unsafe {
            CFDictionaryCreate(
                kCFAllocatorDefault,
                keys.as_ptr(),
                vals.as_ptr(),
                count,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            )
        };
        CfOwned::new(ptr)
    }

    /// 仅更新 `kSecValueData`；匹配谓词严格限定为 `(kSecClassGenericPassword, kSecAttrService, kSecAttrAccount)`，
    /// 绝不将 `kSecAttrLabel` 放入匹配谓词。
    pub(super) fn sec_item_update_value(service: &str, account: &str, secret: &[u8]) -> i32 {
        let (Some(cf_service), Some(cf_account), Some(cf_secret)) =
            (cf_string(service), cf_string(account), cf_data(secret))
        else {
            return ERR_SEC_PARAM;
        };
        let (Some(query), Some(update)) = (
            // SAFETY: immutable Security.framework CFStringRef constants.
            unsafe {
                cf_dictionary(&[
                    (kSecClass, kSecClassGenericPassword),
                    (kSecAttrService, cf_service.as_ptr()),
                    (kSecAttrAccount, cf_account.as_ptr()),
                ])
            },
            unsafe { cf_dictionary(&[(kSecValueData, cf_secret.as_ptr())]) },
        ) else {
            return ERR_SEC_PARAM;
        };
        // SAFETY: both arguments are valid immutable CFDictionaryRefs.
        unsafe { SecItemUpdate(query.as_ptr(), update.as_ptr()) }
    }

    /// 新增 generic password item；仅在 Add 路径设置 `kSecAttrLabel`。
    pub(super) fn sec_item_add_with_label(
        service: &str,
        account: &str,
        label: &str,
        secret: &[u8],
    ) -> i32 {
        let (Some(cf_service), Some(cf_account), Some(cf_label), Some(cf_secret)) = (
            cf_string(service),
            cf_string(account),
            cf_string(label),
            cf_data(secret),
        ) else {
            return ERR_SEC_PARAM;
        };
        // SAFETY: immutable Security.framework CFStringRef constants.
        let Some(attrs) = (unsafe {
            cf_dictionary(&[
                (kSecClass, kSecClassGenericPassword),
                (kSecAttrService, cf_service.as_ptr()),
                (kSecAttrAccount, cf_account.as_ptr()),
                (kSecAttrLabel, cf_label.as_ptr()),
                (kSecValueData, cf_secret.as_ptr()),
            ])
        }) else {
            return ERR_SEC_PARAM;
        };
        // SAFETY: `attrs` is a valid immutable CFDictionaryRef; NULL result skips returning item ref.
        unsafe { SecItemAdd(attrs.as_ptr(), ptr::null_mut()) }
    }
}

// —— macOS Keychain provider ——

/// macOS 生产 provider：generic password item，经 Security framework 直接调用。
#[cfg(target_os = "macos")]
pub struct MacosKeychainStore;

#[cfg(target_os = "macos")]
impl MacosKeychainStore {
    /// item 的 label 只含产品与账户展示名，不含服务器错误或秘密。
    fn label(account_display: &str) -> String {
        let mut label = String::from(maild_brand::PRODUCT_NAME);
        if !account_display.is_empty() {
            label.push_str(" · ");
            // 展示名限长并去控制字符，防 Keychain 访问列表出现怪异内容。
            for character in account_display.chars().take(64) {
                if character.is_control() {
                    break;
                }
                label.push(character);
            }
        }
        label
    }
}

#[cfg(target_os = "macos")]
impl CredentialStore for MacosKeychainStore {
    fn save(&self, key: &CredentialKey, secret: &[u8]) -> Result<(), CredentialError> {
        check_secret_budget(key, secret, true)?;
        let account = key.attr_account();
        let label = Self::label("");
        // Update-first：精确 (class, service, account) 谓词仅改 kSecValueData；
        // -25300 时 SecItemAdd（仅 Add 设 label）；-25299 竞争重试 1 次 SecItemUpdate。
        save_update_first_with(
            || macos_sec_ffi::sec_item_update_value(CREDENTIAL_SERVICE, &account, secret),
            || {
                macos_sec_ffi::sec_item_add_with_label(
                    CREDENTIAL_SERVICE,
                    &account,
                    &label,
                    secret,
                )
            },
        )
    }

    fn update_existing(&self, key: &CredentialKey, secret: &[u8]) -> Result<(), CredentialError> {
        check_secret_budget(key, secret, true)?;
        let account = key.attr_account();
        match macos_sec_ffi::sec_item_update_value(CREDENTIAL_SERVICE, &account, secret) {
            ERR_SEC_SUCCESS => Ok(()),
            code => Err(map_os_status_error(code)),
        }
    }

    fn load(&self, key: &CredentialKey) -> Result<SecretBuffer, CredentialError> {
        security_framework::passwords::get_generic_password(
            CREDENTIAL_SERVICE,
            &key.attr_account(),
        )
        .map(SecretBuffer::new)
        .map_err(map_security_framework_error)
    }

    fn delete(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
        match security_framework::passwords::delete_generic_password(
            CREDENTIAL_SERVICE,
            &key.attr_account(),
        ) {
            Ok(()) => Ok(true),
            Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(false),
            Err(error) => Err(map_security_framework_error(error)),
        }
    }

    fn list_attrs(&self) -> Result<Vec<String>, CredentialError> {
        self.list_attrs_with_completeness()
            .map(|listing| listing.attrs)
    }

    fn list_attrs_with_completeness(&self) -> Result<CredentialAttrListing, CredentialError> {
        use security_framework::item::{ItemClass, ItemSearchOptions, Limit, SearchResult};

        let mut options = ItemSearchOptions::new();
        options
            .class(ItemClass::generic_password())
            .service(CREDENTIAL_SERVICE)
            .limit(Limit::All)
            .load_attributes(true)
            .load_data(false)
            .load_refs(false);
        let results = match options.search() {
            Ok(results) => results,
            Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => {
                return Ok(CredentialAttrListing {
                    attrs: Vec::new(),
                    complete: true,
                });
            }
            Err(error) => return Err(map_security_framework_error(error)),
        };
        let mut attrs = Vec::with_capacity(results.len());
        let mut complete = true;
        for result in results {
            match result {
                SearchResult::Dict(dict) => {
                    if let Some(fields) = SearchResult::Dict(dict).simplify_dict() {
                        if let Some(attr) = fields.get("acct").filter(|s| !s.is_empty()) {
                            attrs.push(attr.clone());
                        } else {
                            complete = false;
                        }
                    } else {
                        complete = false;
                    }
                }
                _ => {
                    complete = false;
                }
            }
        }
        Ok(CredentialAttrListing { attrs, complete })
    }

    fn contains(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
        use security_framework::item::{ItemClass, ItemSearchOptions};

        // 仅属性查询：绝不请求 kSecReturnData / kSecReturnRef，零 Keychain 密码弹窗。
        let mut options = ItemSearchOptions::new();
        options
            .class(ItemClass::generic_password())
            .service(CREDENTIAL_SERVICE)
            .account(&key.attr_account())
            .load_attributes(true)
            .load_data(false)
            .load_refs(false);
        match options.search() {
            Ok(results) => Ok(!results.is_empty()),
            Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(false),
            Err(error) => Err(map_security_framework_error(error)),
        }
    }
}

// —— 其余平台 ——

/// 占位 provider：所有操作返回 unsupported（fail-closed）。
pub struct UnsupportedCredentialStore;

impl CredentialStore for UnsupportedCredentialStore {
    fn save(&self, _key: &CredentialKey, _secret: &[u8]) -> Result<(), CredentialError> {
        Err(CredentialError::unsupported("当前平台"))
    }

    fn update_existing(&self, _key: &CredentialKey, _secret: &[u8]) -> Result<(), CredentialError> {
        Err(CredentialError::unsupported("当前平台"))
    }

    fn load(&self, _key: &CredentialKey) -> Result<SecretBuffer, CredentialError> {
        Err(CredentialError::unsupported("当前平台"))
    }

    fn delete(&self, _key: &CredentialKey) -> Result<bool, CredentialError> {
        Err(CredentialError::unsupported("当前平台"))
    }

    fn list_attrs(&self) -> Result<Vec<String>, CredentialError> {
        Err(CredentialError::unsupported("当前平台"))
    }

    fn is_supported(&self) -> bool {
        false
    }
}

/// 平台默认 provider 工厂。
pub fn platform_store() -> std::sync::Arc<dyn CredentialStore> {
    #[cfg(target_os = "macos")]
    {
        std::sync::Arc::new(MacosKeychainStore)
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::sync::Arc::new(UnsupportedCredentialStore)
    }
}

/// Agent 装配使用的 provider 工厂。
///
/// 测试缝：`MAILD_TEST_CREDENTIAL_STORE=memory` 时改用按目录共享的内存实现，
/// 让 e2e 可以完全 hermetic 地验证事务、生命周期与跨重启持久性。
/// 该开关只在 debug 构建生效；release（Preview/正式 DMG）一律走平台凭据库。
/// 同一目录（同一份 accounts.toml 的宿主目录）在进程内共享同一实例，
/// 模拟「同一用户同一台机器」的真实语义；不同目录互不可见。
pub fn platform_store_for(catalog_path: &std::path::Path) -> std::sync::Arc<dyn CredentialStore> {
    if test_memory_store_requested() {
        use std::collections::HashMap;
        use std::sync::{Arc as StdArc, Mutex as StdMutex, OnceLock};

        static SHARED: OnceLock<StdMutex<HashMap<String, StdArc<MemoryCredentialStore>>>> =
            OnceLock::new();
        let map = SHARED.get_or_init(|| StdMutex::new(HashMap::new()));
        let scope = catalog_path
            .parent()
            .unwrap_or(std::path::Path::new(""))
            .to_string_lossy()
            .into_owned();
        let mut guard = map.lock().unwrap();
        let store = guard
            .entry(scope)
            .or_insert_with(|| StdArc::new(MemoryCredentialStore::new()))
            .clone();
        return store;
    }
    platform_store()
}

/// debug 构建专用的 hermetic 开关；release 恒为 false。
pub fn test_memory_store_requested() -> bool {
    cfg!(debug_assertions)
        && std::env::var_os("MAILD_TEST_CREDENTIAL_STORE").as_deref()
            == Some(std::ffi::OsStr::new("memory"))
}

/// debug 构建专用：允许 hermetic 自签证书（ADR-0015 §2 的测试豁免通道）。
/// release 恒为 false，受管 profile 本身也不携带任何自签开关。
pub fn test_accept_invalid_certs() -> bool {
    cfg!(debug_assertions)
        && std::env::var_os("MAILD_TEST_ACCEPT_INVALID_CERTS").as_deref()
            == Some(std::ffi::OsStr::new("1"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account_catalog::{generate_account_id, CredentialRole};
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    fn key(revision: u32) -> CredentialKey {
        CredentialKey::new(generate_account_id(), CredentialRole::Incoming, revision)
    }

    #[test]
    fn memory_store_supports_add_get_update_delete_and_list() {
        let store = MemoryCredentialStore::new();
        let k = key(1);

        assert!(matches!(
            store.load(&k).unwrap_err().kind(),
            CredentialErrorKind::NotFound
        ));
        assert!(!store.contains(&k).unwrap());
        assert!(matches!(
            store.update_existing(&k, b"nope").unwrap_err().kind(),
            CredentialErrorKind::NotFound
        ));

        store.save(&k, b"first").unwrap();
        assert!(store.contains(&k).unwrap());
        assert_eq!(store.load(&k).unwrap().expose(), b"first");

        // set_generic_password 语义：同键覆盖更新。
        store.save(&k, b"second").unwrap();
        assert_eq!(store.load(&k).unwrap().expose(), b"second");

        // update_existing 原位更新已存在项。
        store.update_existing(&k, b"third").unwrap();
        assert_eq!(store.load(&k).unwrap().expose(), b"third");

        let attrs = store.list_attrs().unwrap();
        assert_eq!(attrs, vec![k.attr_account()]);

        // contains 仅查元数据，不因 load 故障失败。
        store.set_load_failure(Some(CredentialErrorKind::UserCanceled));
        assert!(store.contains(&k).unwrap());
        assert_eq!(
            store.load(&k).unwrap_err().kind(),
            CredentialErrorKind::UserCanceled
        );
        store.set_load_failure(None);

        assert!(store.delete(&k).unwrap());
        assert!(!store.delete(&k).unwrap(), "重复删除不是错误但返回 false");
        assert!(matches!(
            store.load(&k).unwrap_err().kind(),
            CredentialErrorKind::NotFound
        ));
    }

    #[test]
    fn os_status_mapping_distinguishes_cancel_auth_denied_locked_and_not_found() {
        assert_eq!(map_os_status_code(-128), CredentialErrorKind::UserCanceled);
        assert!(map_os_status_error(-128).requires_user_action());
        assert_eq!(map_os_status_code(-25293), CredentialErrorKind::AuthDenied);
        assert!(map_os_status_error(-25293).requires_user_action());
        assert_eq!(map_os_status_code(-25308), CredentialErrorKind::Unavailable);
        assert!(!map_os_status_error(-25308).requires_user_action());
        assert_eq!(map_os_status_code(-25291), CredentialErrorKind::Unavailable);
        assert_eq!(map_os_status_code(-25300), CredentialErrorKind::NotFound);
        assert_eq!(map_os_status_code(-50), CredentialErrorKind::Os);
    }

    #[test]
    fn save_update_first_state_machine_covers_update_add_and_duplicate_race() {
        // 1. Item exists: Update succeeds on first try; Add is NEVER called.
        let mut updates = 0;
        let mut adds = 0;
        save_update_first_with(
            || {
                updates += 1;
                ERR_SEC_SUCCESS
            },
            || {
                adds += 1;
                ERR_SEC_SUCCESS
            },
        )
        .unwrap();
        assert_eq!((updates, adds), (1, 0));

        // 2. Item absent: Update returns -25300 -> Add succeeds.
        let mut updates = 0;
        let mut adds = 0;
        save_update_first_with(
            || {
                updates += 1;
                ERR_SEC_ITEM_NOT_FOUND
            },
            || {
                adds += 1;
                ERR_SEC_SUCCESS
            },
        )
        .unwrap();
        assert_eq!((updates, adds), (1, 1));

        // 3. Concurrent Add race: Update (-25300) -> Add (-25299) -> Update retried once (0).
        let mut updates = 0;
        let mut adds = 0;
        save_update_first_with(
            || {
                updates += 1;
                if updates == 1 {
                    ERR_SEC_ITEM_NOT_FOUND
                } else {
                    ERR_SEC_SUCCESS
                }
            },
            || {
                adds += 1;
                ERR_SEC_DUPLICATE_ITEM
            },
        )
        .unwrap();
        assert_eq!((updates, adds), (2, 1));

        // 4. Retry failure surfaces exact error code without looping.
        let mut updates = 0;
        let mut adds = 0;
        let err = save_update_first_with(
            || {
                updates += 1;
                if updates == 1 {
                    ERR_SEC_ITEM_NOT_FOUND
                } else {
                    ERR_SEC_AUTH_FAILED
                }
            },
            || {
                adds += 1;
                ERR_SEC_DUPLICATE_ITEM
            },
        )
        .unwrap_err();
        assert_eq!((updates, adds), (2, 1));
        assert_eq!(err.kind(), CredentialErrorKind::AuthDenied);
        assert_eq!(err.status, Some(ERR_SEC_AUTH_FAILED));

        // 5. UserCanceled on initial Update NEVER falls back to Add.
        let mut updates = 0;
        let mut adds = 0;
        let err = save_update_first_with(
            || {
                updates += 1;
                ERR_SEC_USER_CANCELED
            },
            || {
                adds += 1;
                ERR_SEC_SUCCESS
            },
        )
        .unwrap_err();
        assert_eq!((updates, adds), (1, 0));
        assert_eq!(err.kind(), CredentialErrorKind::UserCanceled);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn credential_worker_serializes_prioritizes_high_drops_on_shutdown_and_never_blocks_metadata()
    {
        struct BlockingProbeStore {
            inner: MemoryCredentialStore,
            gate_key: String,
            entered: Mutex<Option<std::sync::mpsc::SyncSender<()>>>,
            release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            active_secret_ops: AtomicUsize,
            max_concurrent_secret_ops: AtomicUsize,
            op_order: Mutex<Vec<String>>,
            panic_on_key: Option<String>,
        }

        impl CredentialStore for BlockingProbeStore {
            fn save(&self, key: &CredentialKey, secret: &[u8]) -> Result<(), CredentialError> {
                let cur = self.active_secret_ops.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_concurrent_secret_ops
                    .fetch_max(cur, Ordering::SeqCst);
                self.op_order
                    .lock()
                    .unwrap()
                    .push(format!("save:{}", key.revision));
                let res = self.inner.save(key, secret);
                self.active_secret_ops.fetch_sub(1, Ordering::SeqCst);
                res
            }

            fn update_existing(
                &self,
                key: &CredentialKey,
                secret: &[u8],
            ) -> Result<(), CredentialError> {
                let cur = self.active_secret_ops.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_concurrent_secret_ops
                    .fetch_max(cur, Ordering::SeqCst);
                self.op_order
                    .lock()
                    .unwrap()
                    .push(format!("update:{}", key.revision));
                let res = self.inner.update_existing(key, secret);
                self.active_secret_ops.fetch_sub(1, Ordering::SeqCst);
                res
            }

            fn load(&self, key: &CredentialKey) -> Result<SecretBuffer, CredentialError> {
                let cur = self.active_secret_ops.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_concurrent_secret_ops
                    .fetch_max(cur, Ordering::SeqCst);
                let attr = key.attr_account();
                if self.panic_on_key.as_deref() == Some(attr.as_str()) {
                    self.active_secret_ops.fetch_sub(1, Ordering::SeqCst);
                    panic!("simulated FFI panic");
                }
                if attr == self.gate_key {
                    if let Some(tx) = self.entered.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.release.lock().unwrap().take() {
                        let _ = rx.recv_timeout(Duration::from_secs(5));
                    }
                }
                self.op_order
                    .lock()
                    .unwrap()
                    .push(format!("load:{}", key.revision));
                let res = self.inner.load(key);
                self.active_secret_ops.fetch_sub(1, Ordering::SeqCst);
                res
            }

            fn delete(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
                self.inner.delete(key)
            }

            fn list_attrs(&self) -> Result<Vec<String>, CredentialError> {
                self.inner.list_attrs()
            }

            fn contains(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
                self.inner.contains(key)
            }
        }

        let k1 = key(1);
        let k2 = key(2);
        let k3 = key(3);
        let k_panic = key(9);
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);

        let probe = Arc::new(BlockingProbeStore {
            inner: MemoryCredentialStore::new(),
            gate_key: k1.attr_account(),
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(Some(release_rx)),
            active_secret_ops: AtomicUsize::new(0),
            max_concurrent_secret_ops: AtomicUsize::new(0),
            op_order: Mutex::new(Vec::new()),
            panic_on_key: Some(k_panic.attr_account()),
        });
        probe.inner.save(&k1, b"s1").unwrap();
        probe.inner.save(&k2, b"s2").unwrap();
        probe.inner.save(&k3, b"s3").unwrap();

        let worker = CredentialWorker::new(probe.clone());

        // Start a blocked load on k1 (simulating an open macOS Keychain password dialog).
        let w1 = Arc::clone(&worker);
        let k1_c = k1.clone();
        let t1 = tokio::spawn(async move { w1.load_async(k1_c).await });
        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("worker entered blocked load")
        })
        .await
        .unwrap();

        // While worker thread is blocked on k1:
        // 1. Metadata-only contains() & list_attrs() MUST NOT block on the worker!
        assert!(probe.contains(&k1).unwrap());
        assert_eq!(probe.list_attrs().unwrap().len(), 3);

        // 2. Queue a Normal load (k2) FIRST, then a High-priority RT update (k3) SECOND.
        //    High priority MUST run BEFORE the queued Normal load once k1 unblocks!
        let w2 = Arc::clone(&worker);
        let k2_c = k2.clone();
        let t2 = tokio::spawn(async move { w2.load_async(k2_c).await });
        tokio::task::yield_now().await;

        let w3 = Arc::clone(&worker);
        let k3_c = k3.clone();
        let t3 = tokio::spawn(async move {
            w3.update_existing_async(
                k3_c,
                Zeroizing::new(b"s3-rotated".to_vec()),
                CredentialOpPriority::High,
            )
            .await
        });
        tokio::task::yield_now().await;

        release_tx.send(()).unwrap();
        assert_eq!(t1.await.unwrap().unwrap().expose(), b"s1");
        assert_eq!(t2.await.unwrap().unwrap().expose(), b"s2");
        t3.await.unwrap().unwrap();
        assert_eq!(
            probe.max_concurrent_secret_ops.load(Ordering::SeqCst),
            1,
            "secret operations must execute strictly serially on one worker thread"
        );
        assert_eq!(
            *probe.op_order.lock().unwrap(),
            vec!["load:1", "update:3", "load:2"],
            "High-priority RT save must preempt queued Normal reads"
        );

        // 3. Poison-safety: panic inside FFI/store does NOT kill or poison the worker!
        let panic_err = worker.load_async(k_panic).await.unwrap_err();
        assert_eq!(panic_err.kind(), CredentialErrorKind::Unavailable);
        assert_eq!(worker.load_async(k2.clone()).await.unwrap().expose(), b"s2");

        // 4. Shutdown cleanly drops unstarted queued tasks EVEN WHILE the worker thread is blocked
        //    on an in-flight FFI call, and rejects new tasks immediately.
        let (b_entered_tx, b_entered_rx) = std::sync::mpsc::sync_channel(1);
        let (b_release_tx, b_release_rx) = std::sync::mpsc::sync_channel(1);
        let block_key = key(10);
        let unstarted_key = key(11);
        let probe2 = Arc::new(BlockingProbeStore {
            inner: MemoryCredentialStore::new(),
            gate_key: block_key.attr_account(),
            entered: Mutex::new(Some(b_entered_tx)),
            release: Mutex::new(Some(b_release_rx)),
            active_secret_ops: AtomicUsize::new(0),
            max_concurrent_secret_ops: AtomicUsize::new(0),
            op_order: Mutex::new(Vec::new()),
            panic_on_key: None,
        });
        probe2.inner.save(&block_key, b"s10").unwrap();
        probe2.inner.save(&unstarted_key, b"s11").unwrap();
        let worker2 = CredentialWorker::new(probe2.clone());

        let w_block = Arc::clone(&worker2);
        let bk = block_key.clone();
        let _inflight = tokio::spawn(async move { w_block.load_async(bk).await });
        tokio::task::spawn_blocking(move || {
            b_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("worker2 entered blocked load")
        })
        .await
        .unwrap();

        let w_queued = Arc::clone(&worker2);
        let uk = unstarted_key.clone();
        let queued_task = tokio::spawn(async move { w_queued.load_async(uk).await });
        tokio::task::yield_now().await;

        worker2.shutdown();
        let queued_err = tokio::time::timeout(Duration::from_millis(500), queued_task)
            .await
            .expect("queued unstarted task must fail immediately on shutdown")
            .unwrap()
            .unwrap_err();
        assert_eq!(queued_err.kind(), CredentialErrorKind::Unavailable);
        assert!(
            !probe2
                .op_order
                .lock()
                .unwrap()
                .iter()
                .any(|entry| entry == "load:11"),
            "unstarted task must never touch FFI after shutdown"
        );
        let _ = b_release_tx.send(());

        worker.shutdown();
        let after_shutdown = worker.load_async(k2).await.unwrap_err();
        assert_eq!(after_shutdown.kind(), CredentialErrorKind::Unavailable);
    }

    #[test]
    fn injected_save_failures_surface_as_unavailable() {
        let store = MemoryCredentialStore::new();
        store.set_save_failure(true);
        let error = store.save(&key(1), b"x").unwrap_err();
        assert_eq!(error.kind(), CredentialErrorKind::Unavailable);
        store.set_save_failure(false);
        assert!(store.save(&key(1), b"x").is_ok());
    }

    #[test]
    fn oversized_secrets_are_rejected_before_touching_storage() {
        let store = MemoryCredentialStore::new();
        let error = store
            .save(&key(1), &vec![0u8; crate::account_catalog::MAX_SECRET_BYTES + 1])
            .unwrap_err();
        assert_eq!(error.kind(), CredentialErrorKind::InvalidInput);
    }

    #[test]
    fn secret_buffers_never_leak_through_debug_or_display() {
        let secret = SecretBuffer::new(b"hunter2".to_vec());
        let debug = format!("{secret:?}");
        assert!(!debug.contains("hunter2"), "{debug}");
        assert_eq!(secret.expose(), b"hunter2");

        // wipe() 对可变切片生效（协议库边界清零用）。
        let mut owned = vec![9u8; 8];
        wipe(&mut owned);
        assert!(owned.iter().all(|b| *b == 0));
    }

    #[cfg(target_os = "macos")]
    mod macos_real_keychain {
        use super::*;

        /// 真实 Keychain 冒烟测试：写入 → 读回 → 更新 → 删除 → 枚举收敛。
        /// 会写入当前用户 login keychain，因此保持 #[ignore]，真机验收时显式运行：
        /// `cargo test -p maild --lib credential -- --ignored`
        #[test]
        #[ignore = "touches the real user login keychain"]
        fn keychain_roundtrip_with_cleanup() {
            let store = MacosKeychainStore;
            let k = CredentialKey::new(generate_account_id(), CredentialRole::Outgoing, 42);

            store.save(&k, b"probe-secret").unwrap();
            assert!(store.contains(&k).unwrap());
            assert_eq!(store.load(&k).unwrap().expose(), b"probe-secret");
            store.save(&k, b"rotated").unwrap();
            assert_eq!(store.load(&k).unwrap().expose(), b"rotated");
            store.update_existing(&k, b"rotated-2").unwrap();
            assert_eq!(store.load(&k).unwrap().expose(), b"rotated-2");
            assert!(store.list_attrs().unwrap().contains(&k.attr_account()));
            assert!(store.delete(&k).unwrap());
            assert!(!store.contains(&k).unwrap());
            assert!(!store.delete(&k).unwrap());
            assert!(matches!(
                store.load(&k).unwrap_err().kind(),
                CredentialErrorKind::NotFound
            ));
        }

        #[test]
        fn label_is_sanitized_and_bounded() {
            let label = MacosKeychainStore::label("Work\u{0}\u{1b}Account-very-long-name-that-keeps-going-and-going-and-going-and-going");
            assert!(label.starts_with(&format!("{} · Work", maild_brand::PRODUCT_NAME)));
            assert!(label.len() < 96);
            assert!(!label.contains('\u{1b}'));
        }
    }
}
