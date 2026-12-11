//! menu_summary：原生菜单栏伴侣的轻量摘要枢纽（v0.6 P2-PR1）。
//!
//! 设计约束：
//! - **零明文 OTP 驻留**：[`OtpCache`] 仅保存有界（64 条）定位指针 `{ account, folder, uid, detected_at }`，
//!   绝不在 daemon 堆内存中保留任何明文验证码，也不做冷启动全库扫描；明文验证码仅在用户点击
//!   `getMenuOtpCode` 时通过 SQLite 只读连接池按需重算并在序列化应答后立即释放；
//! - **零空转轮询唤醒**：同步事件监听器（`MailFiltered` / `OtpDetected` / `MailboxChanged` /
//!   `RulesSettingsChanged` / `LocalePreferenceChanged`）热路径零 SQLite I/O，只置脏位并唤醒
//!   单一后台合并任务；无活跃 `MenuCompanion` 订阅者时零查询零唤醒；收到首个信号立即刷新，
//!   随后进入 50ms 冷却窗口合并突发事件，快照内容（除 `rev`）未变时跳过广播；
//! - **互斥/静音口径一致**：未读角标、最近未读列表与顶部最近验证码快捷项均排除已禁用/已移除账户
//!   以及 `rules.muted_accounts`；
//! - **展示隐私脱敏**：`show_sensitive == false` 时由服务端在生成 `MenuSnapshot` 阶段清空
//!   `sender_label` 与 `subject`（仅保留 `account_label`）。注意：`Principal::User` 为同 UID
//!   本地 IPC，因此这里的脱敏属于防肩窥的展示隐私策略，而非跨进程安全边界。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cordis::{Context, Disposer, Service};
use maild_client::{MenuMessageItem, MenuOtpCodeResult, MenuOtpPointerSummary, MenuSnapshot};
use tokio::sync::{watch, Notify};

use crate::events::{
    LocalePreferenceChanged, MailFiltered, MailboxChanged, MenuSnapshotChanged, OtpDetected,
    OtpHit, RulesSettingsChanged,
};
use crate::locale_preference::{LocalePreference, FALLBACK_LANGUAGE};
use crate::otp::{OtpConfig, OTP_STALE_AFTER_SECS};
use crate::rules::{RulesConfig, RulesSettings};
use crate::store::Store;

/// 内存指针缓存容量上限（不含明文验证码）。
pub const MAX_CACHED_OTPS: usize = 64;
/// 顶部「复制最近验证码」快捷入口的新鲜度窗口（5 分钟）。
pub const RECENT_OTP_TTL_SECS: u64 = 5 * 60;
/// 邮件子菜单 `has_otp` 与 `getMenuOtpCode` 按需取回的新鲜度窗口（1 小时，对齐 [`OTP_STALE_AFTER_SECS`]）。
pub const OTP_POINTER_TTL_SECS: u64 = OTP_STALE_AFTER_SECS;
/// 菜单栏最近未读邮件列表上限。
pub const MENU_RECENT_LIMIT: usize = 8;
/// 单份 `MenuSnapshot` 序列化载荷上限（3 KiB）。
pub const MAX_MENU_SNAPSHOT_BYTES: usize = 3 * 1024;
/// 突发事件合并冷却窗口（首次事件立即触发，随后 50ms 内的突发合并为一次查询与推送）。
pub const COALESCE_COOLDOWN: Duration = Duration::from_millis(50);

const MAX_MENU_ACCOUNT_LABEL_BYTES: usize = 48;
const MAX_MENU_SENDER_BYTES: usize = 56;
const MAX_MENU_SUBJECT_BYTES: usize = 88;

/// 指针式 OTP 缓存条目：仅记录定位指针与检测时刻，**绝不保存明文验证码**。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OtpPointer {
    pub account: String,
    pub folder: String,
    pub uid: String,
    pub detected_at: u64,
}

/// 有界指针式 OTP 缓存（上限 [`MAX_CACHED_OTPS`] 条，按 `detected_at` 升序存储）。
#[derive(Debug, Default)]
pub(crate) struct OtpCache {
    entries: VecDeque<OtpPointer>,
}

impl OtpCache {
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// 清除在 `now` 时刻已超过 1 小时（[`OTP_POINTER_TTL_SECS`]）的过期指针。
    pub(crate) fn prune(&mut self, now: u64) {
        self.entries
            .retain(|entry| entry.detected_at.saturating_add(OTP_POINTER_TTL_SECS) > now);
    }

    /// 写入一条 OTP 定位指针（去重 + 清理过期 + 超限淘汰最旧条目）。
    pub(crate) fn insert_at(&mut self, mut pointer: OtpPointer, now: u64) {
        if pointer.folder.is_empty() {
            pointer.folder = "INBOX".to_string();
        }
        self.prune(now);
        if pointer.detected_at.saturating_add(OTP_POINTER_TTL_SECS) <= now {
            return;
        }
        self.entries.retain(|existing| {
            !(existing.account == pointer.account
                && existing.folder == pointer.folder
                && existing.uid == pointer.uid)
        });
        // 保持按 `detected_at` 升序（旧在前、新在后），正常实时到达 O(1) 尾插。
        let insert_pos = match self.entries.back() {
            Some(last) if last.detected_at <= pointer.detected_at => self.entries.len(),
            None => 0,
            Some(_) => self
                .entries
                .iter()
                .position(|existing| existing.detected_at > pointer.detected_at)
                .unwrap_or(self.entries.len()),
        };
        self.entries.insert(insert_pos, pointer);
        while self.entries.len() > MAX_CACHED_OTPS {
            self.entries.pop_front();
        }
    }

    /// 返回 `RECENT_OTP_TTL_SECS`（5 分钟）内、属于 `active_accounts` 的候选指针（最新在前）。
    pub(crate) fn recent_candidates(
        &self,
        active_accounts: &[String],
        now: u64,
    ) -> Vec<OtpPointer> {
        self.entries
            .iter()
            .rev()
            .filter(|entry| {
                entry.detected_at.saturating_add(RECENT_OTP_TTL_SECS) > now
                    && active_accounts.iter().any(|acc| acc == &entry.account)
            })
            .cloned()
            .collect()
    }

    /// 查询某封邮件在 1 小时（[`OTP_POINTER_TTL_SECS`]）内是否有有效 OTP 指针。
    pub(crate) fn pointer_for(
        &self,
        account: &str,
        folder: &str,
        uid: &str,
        now: u64,
    ) -> Option<OtpPointer> {
        let folder = normalized_folder(folder);
        self.entries
            .iter()
            .rev()
            .find(|entry| {
                entry.account == account
                    && entry.folder == folder
                    && entry.uid == uid
                    && entry.detected_at.saturating_add(OTP_POINTER_TTL_SECS) > now
            })
            .cloned()
    }

    pub(crate) fn has_fresh_pointer(
        &self,
        account: &str,
        folder: &str,
        uid: &str,
        now: u64,
    ) -> bool {
        self.pointer_for(account, folder, uid, now).is_some()
    }
}

/// 活跃 `MenuCompanion` 订阅计数守卫：会话断开自动递减，无订阅者时后台任务零唤醒。
pub struct MenuSubscriberGuard {
    hub: Weak<MenuSummaryHub>,
}

impl Drop for MenuSubscriberGuard {
    fn drop(&mut self) {
        if let Some(hub) = self.hub.upgrade() {
            hub.active_subscribers.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// 菜单栏伴侣摘要服务（Cordis [`Service`]）。
pub struct MenuSummaryHub {
    ctx: Context,
    otp_cache: Mutex<OtpCache>,
    dirty: AtomicBool,
    active_subscribers: AtomicUsize,
    notify: Arc<Notify>,
    rev: AtomicU64,
    last_published: Mutex<Option<MenuSnapshot>>,
    compute_lock: tokio::sync::Mutex<()>,
    listeners: Mutex<Vec<Disposer>>,
}

impl Service for MenuSummaryHub {
    fn name(&self) -> &'static str {
        "menu.summary"
    }
}

impl MenuSummaryHub {
    /// 幂等挂载到 `ctx`：注册事件监听、提供 [`MenuSummaryHub`] 服务，并在 tokio 运行时内
    /// 启动零空转合并任务（通过 `ctx.effect_async` 保证 LIFO 优雅停机）。
    pub fn mount(ctx: &Context) -> Arc<Self> {
        if let Some(existing) = ctx.get::<Self>() {
            return existing;
        }
        let hub = Arc::new(Self {
            ctx: ctx.clone(),
            otp_cache: Mutex::new(OtpCache::default()),
            dirty: AtomicBool::new(true),
            active_subscribers: AtomicUsize::new(0),
            notify: Arc::new(Notify::new()),
            rev: AtomicU64::new(1),
            last_published: Mutex::new(None),
            compute_lock: tokio::sync::Mutex::new(()),
            listeners: Mutex::new(Vec::new()),
        });

        let mut disposers = Vec::with_capacity(5);
        {
            let weak = Arc::downgrade(&hub);
            disposers.push(ctx.on_emit::<MailFiltered>(move |msg| {
                // 仅未读且未标删的新邮件会影响菜单栏未读角标/列表，避免历史同步已读信触发无谓刷新。
                if !msg.seen && !msg.deleted {
                    if let Some(hub) = weak.upgrade() {
                        hub.mark_dirty();
                    }
                }
            }));
        }
        {
            let weak = Arc::downgrade(&hub);
            disposers.push(ctx.on_emit::<OtpDetected>(move |hit| {
                if let Some(hub) = weak.upgrade() {
                    hub.record_otp_hit(&hit);
                    hub.mark_dirty();
                }
            }));
        }
        {
            let weak = Arc::downgrade(&hub);
            disposers.push(ctx.on_emit::<MailboxChanged>(move |_| {
                if let Some(hub) = weak.upgrade() {
                    hub.mark_dirty();
                }
            }));
        }
        {
            let weak = Arc::downgrade(&hub);
            disposers.push(ctx.on_emit::<RulesSettingsChanged>(move |()| {
                if let Some(hub) = weak.upgrade() {
                    hub.mark_dirty();
                }
            }));
        }
        {
            let weak = Arc::downgrade(&hub);
            disposers.push(ctx.on_emit::<LocalePreferenceChanged>(move |_| {
                if let Some(hub) = weak.upgrade() {
                    hub.mark_dirty();
                }
            }));
        }
        *hub.listeners.lock().unwrap() = disposers;

        ctx.provide::<Self>(hub.clone());

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let (stop_tx, stop_rx) = watch::channel(false);
            let task_hub = Arc::downgrade(&hub);
            let task_notify = Arc::clone(&hub.notify);
            let task = handle.spawn(run_coalescer(task_hub, task_notify, stop_rx));
            let teardown_hub = Arc::downgrade(&hub);
            ctx.effect_async(async move {
                let _ = stop_tx.send(true);
                let mut task = task;
                if tokio::time::timeout(Duration::from_secs(2), &mut task)
                    .await
                    .is_err()
                {
                    task.abort();
                    let _ = task.await;
                }
                if let Some(hub) = teardown_hub.upgrade() {
                    hub.dispose_listeners();
                }
            });
        } else {
            let teardown_hub = Arc::downgrade(&hub);
            ctx.effect_sync(move || {
                if let Some(hub) = teardown_hub.upgrade() {
                    hub.dispose_listeners();
                }
            });
        }

        hub
    }

    fn dispose_listeners(&self) {
        let disposers = std::mem::take(&mut *self.listeners.lock().unwrap());
        for disposer in disposers {
            if let Disposer::Sync(dispose) = disposer {
                dispose();
            }
        }
    }

    /// 登记一个活跃的 `MenuCompanion` 订阅者（持有期间后台合并任务可响应脏事件）。
    pub fn subscribe_guard(self: &Arc<Self>) -> MenuSubscriberGuard {
        self.active_subscribers.fetch_add(1, Ordering::AcqRel);
        MenuSubscriberGuard {
            hub: Arc::downgrade(self),
        }
    }

    /// 标记摘要脏位；零 SQLite I/O，仅在存在活跃订阅者时唤醒后台合并任务。
    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Release);
        if self.active_subscribers.load(Ordering::Acquire) > 0 {
            self.notify.notify_one();
        }
    }

    /// 仅记录 OTP 定位指针到有界缓存（忽略 `hit.code` 明文）。
    pub fn record_otp_hit(&self, hit: &OtpHit) {
        let now = unix_now_secs();
        let detected_at = if hit.detected_at == 0 {
            now
        } else {
            hit.detected_at
        };
        let pointer = OtpPointer {
            account: hit.account.clone(),
            folder: normalized_folder(&hit.folder).to_string(),
            uid: hit.uid.clone(),
            detected_at,
        };
        self.otp_cache.lock().unwrap().insert_at(pointer, now);
    }

    /// `menuSubscribe` 入口：串行化计算首份完整 [`MenuSnapshot`] 并同步刷新发布基线。
    pub async fn snapshot_for_subscribe(self: &Arc<Self>) -> Result<MenuSnapshot, String> {
        let _guard = self.compute_lock.lock().await;
        self.dirty.store(false, Ordering::Release);
        let hub = Arc::clone(self);
        let mut next = tokio::task::spawn_blocking(move || hub.compute_snapshot_at(unix_now_secs()))
            .await
            .map_err(|error| format!("菜单快照计算任务失败: {error}"))??;
        let mut last = self.last_published.lock().unwrap();
        if let Some(prev) = last.as_ref() {
            if snapshot_content_eq(prev, &next) {
                return Ok(prev.clone());
            }
        }
        next.rev = self.rev.fetch_add(1, Ordering::Relaxed);
        *last = Some(next.clone());
        Ok(next)
    }

    /// 重算快照；仅当内容（不含 `rev`）发生变化时递增 `rev` 并广播 [`MenuSnapshotChanged`]。
    pub(crate) async fn recompute_and_broadcast(self: &Arc<Self>) -> bool {
        let _guard = self.compute_lock.lock().await;
        let hub = Arc::clone(self);
        let computed =
            tokio::task::spawn_blocking(move || hub.compute_snapshot_at(unix_now_secs())).await;
        let Ok(Ok(mut next)) = computed else {
            return false;
        };
        let to_emit = {
            let mut last = self.last_published.lock().unwrap();
            if let Some(prev) = last.as_ref() {
                if snapshot_content_eq(prev, &next) {
                    return false;
                }
            }
            next.rev = self.rev.fetch_add(1, Ordering::Relaxed);
            *last = Some(next.clone());
            next
        };
        self.ctx.emit::<MenuSnapshotChanged>(to_emit);
        true
    }

    /// 按需重算指定邮件的验证码（SQLite 只读连接池 + `OtpConfig::detect`；零明文缓存）。
    pub async fn lookup_otp_code(
        self: &Arc<Self>,
        account: String,
        folder: String,
        uid: String,
    ) -> Result<MenuOtpCodeResult, String> {
        let hub = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            hub.lookup_otp_code_at(&account, &folder, &uid, unix_now_secs())
        })
        .await
        .map_err(|error| format!("验证码按需读取任务失败: {error}"))?
    }

    /// 同步计算指定时刻 `now` 的 [`MenuSnapshot`]（`rev` 置 0，由发布方分配）。
    pub(crate) fn compute_snapshot_at(&self, now: u64) -> Result<MenuSnapshot, String> {
        let store = self
            .ctx
            .get::<Store>()
            .ok_or_else(|| "store 服务未装配".to_string())?;
        let rules = self
            .ctx
            .get::<RulesSettings>()
            .map(|settings| settings.snapshot())
            .or_else(|| self.ctx.get::<RulesConfig>().map(|cfg| cfg.as_ref().clone()))
            .unwrap_or_default();
        let show_sensitive = rules.show_sensitive;
        let effective_locales = self
            .ctx
            .get::<LocalePreference>()
            .map(|pref| pref.effective())
            .filter(|list| !list.is_empty())
            .unwrap_or_else(|| vec![FALLBACK_LANGUAGE.to_string()]);

        // 活跃菜单账户 = 已启用账户（不含已禁用/已归档账户）减去 `rules.muted_accounts`。
        let enabled_accounts = crate::accounts::enabled_account_ids(&self.ctx);
        let active_accounts: Vec<String> = enabled_accounts
            .into_iter()
            .filter(|account| !rules.is_account_muted(account))
            .collect();

        let query_result = store
            .menu_inbox_unread_and_recent(&active_accounts, MENU_RECENT_LIMIT)
            .map_err(|error| format!("菜单栏未读查询失败: {error}"))?;

        let (recent_candidates, otp_flags) = {
            let mut cache = self.otp_cache.lock().unwrap();
            cache.prune(now);
            let candidates = cache.recent_candidates(&active_accounts, now);
            let flags: Vec<bool> = query_result
                .messages
                .iter()
                .map(|row| cache.has_fresh_pointer(&row.account, &row.folder, &row.uid, now))
                .collect();
            (candidates, flags)
        };

        let resolve_account_label = |account: &str| -> String {
            let raw = crate::accounts::notification_label(&self.ctx, account)
                .unwrap_or_else(|| account.to_string());
            sanitize_menu_text(&raw, MAX_MENU_ACCOUNT_LABEL_BYTES)
        };

        // 解析最近 5 分钟内仍为未读且位于收件箱（`pending_removal = 0`）的 OTP 指针。
        // 优先复用刚刚查出的 top-8 未读列表避免多余查询；若已被新邮件挤出前 8，则做一次主键点查。
        let mut recent_otp: Option<MenuOtpPointerSummary> = None;
        for candidate in recent_candidates {
            let sender = query_result
                .messages
                .iter()
                .find(|row| {
                    row.account == candidate.account
                        && row.folder == candidate.folder
                        && row.uid == candidate.uid
                })
                .map(|row| row.sender.clone())
                .or_else(|| {
                    store
                        .lookup_unread_inbox_sender(
                            &candidate.account,
                            &candidate.folder,
                            &candidate.uid,
                        )
                        .ok()
                        .flatten()
                });
            let Some(sender) = sender else {
                continue;
            };
            let account_label = resolve_account_label(&candidate.account);
            // Note: Principal::User is same-UID local IPC, so clearing sender_label when
            // show_sensitive == false provides shoulder-surfing presentation privacy for the
            // menu bar rather than a cross-process security boundary.
            let sender_label = if show_sensitive {
                let label = crate::rules::mail_notify::sender_label(&sender, &account_label);
                sanitize_menu_text(&label, MAX_MENU_SENDER_BYTES)
            } else {
                String::new()
            };
            recent_otp = Some(MenuOtpPointerSummary {
                account: candidate.account,
                folder: candidate.folder,
                uid: candidate.uid,
                sender_label,
                account_label,
                detected_at: candidate.detected_at,
                expires_at: candidate.detected_at.saturating_add(RECENT_OTP_TTL_SECS),
            });
            break;
        }

        let messages: Vec<MenuMessageItem> = query_result
            .messages
            .into_iter()
            .zip(otp_flags)
            .map(|(row, has_otp)| {
                let account_label = resolve_account_label(&row.account);
                // Note: Principal::User is same-UID local IPC; server-side redaction here is
                // shoulder-surfing presentation privacy, not a cross-process security boundary.
                let (sender_label, subject) = if show_sensitive {
                    let sender =
                        crate::rules::mail_notify::sender_label(&row.sender, &account_label);
                    (
                        sanitize_menu_text(&sender, MAX_MENU_SENDER_BYTES),
                        sanitize_menu_text(&row.subject, MAX_MENU_SUBJECT_BYTES),
                    )
                } else {
                    (String::new(), String::new())
                };
                let has_archive_folder = row.archive_folder.is_some();
                MenuMessageItem {
                    account: row.account,
                    account_label,
                    folder: row.folder,
                    uid: row.uid,
                    sender_label,
                    subject,
                    sort_at: row.sort_at,
                    has_archive_folder,
                    archive_folder: row.archive_folder,
                    has_otp,
                }
            })
            .collect();

        let mut snapshot = MenuSnapshot {
            unread_count: query_result.unread_count,
            show_sensitive,
            effective_locales,
            recent_otp,
            messages,
            rev: 0,
        };
        enforce_snapshot_budget(&mut snapshot);
        Ok(snapshot)
    }

    /// 同步按需重算指定时刻 `now` 的 OTP 验证码（绝不缓存明文）。
    pub(crate) fn lookup_otp_code_at(
        &self,
        account: &str,
        folder: &str,
        uid: &str,
        now: u64,
    ) -> Result<MenuOtpCodeResult, String> {
        let store = self
            .ctx
            .get::<Store>()
            .ok_or_else(|| "store 服务未装配".to_string())?;
        let folder = normalized_folder(folder);
        let enabled_accounts = crate::accounts::enabled_account_ids(&self.ctx);
        if !enabled_accounts.iter().any(|enabled| enabled == account) {
            return Ok(MenuOtpCodeResult::default());
        }
        let pointer = {
            let mut cache = self.otp_cache.lock().unwrap();
            cache.prune(now);
            cache.pointer_for(account, folder, uid, now)
        };
        let Some(pointer) = pointer else {
            return Ok(MenuOtpCodeResult::default());
        };
        let message = store
            .get_message(account, Some(&pointer.folder), uid)
            .map_err(|error| format!("读取邮件失败: {error}"))?;
        let Some(message) = message else {
            return Ok(MenuOtpCodeResult::default());
        };
        if message.deleted {
            return Ok(MenuOtpCodeResult::default());
        }
        let otp_config = self
            .ctx
            .get::<OtpConfig>()
            .map(|cfg| cfg.as_ref().clone())
            .unwrap_or_default();
        let Some(code) = otp_config.detect(&message.body, &message.subject) else {
            return Ok(MenuOtpCodeResult::default());
        };
        Ok(MenuOtpCodeResult {
            code: Some(code),
            expires_at: Some(pointer.detected_at.saturating_add(OTP_POINTER_TTL_SECS)),
        })
    }
}

/// 零空转合并循环：无事件时挂起在 `notify.notified()`（0 唤醒）；首个信号立即触发计算与推送，
/// 随后进入 50ms 冷却窗口，把窗口内的突发事件合并成 1 次 SQLite 查询 + 1 次推送。
async fn run_coalescer(
    hub: Weak<MenuSummaryHub>,
    notify: Arc<Notify>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        if *stop.borrow() {
            return;
        }
        let notified = notify.notified();
        tokio::pin!(notified);
        // 先注册等待者再检查脏位，彻底消除检查与挂起之间的丢唤醒竞态，
        // 且挂起期间不持有 `Arc<MenuSummaryHub>` 强引用。
        notified.as_mut().enable();
        let already_due = match hub.upgrade() {
            Some(strong) => {
                strong.dirty.load(Ordering::Acquire)
                    && strong.active_subscribers.load(Ordering::Acquire) > 0
            }
            None => return,
        };
        if !already_due {
            tokio::select! {
                _ = stop.changed() => return,
                _ = &mut notified => {}
            }
            if *stop.borrow() {
                return;
            }
        }
        loop {
            let Some(strong) = hub.upgrade() else {
                return;
            };
            if !strong.dirty.swap(false, Ordering::AcqRel) {
                break;
            }
            if strong.active_subscribers.load(Ordering::Acquire) == 0 {
                // 保留脏位，等下一次 `menuSubscribe` 时同步重算。
                strong.dirty.store(true, Ordering::Release);
                break;
            }
            strong.recompute_and_broadcast().await;
            drop(strong);
            tokio::select! {
                _ = stop.changed() => return,
                _ = tokio::time::sleep(COALESCE_COOLDOWN) => {}
            }
        }
    }
}

fn snapshot_content_eq(a: &MenuSnapshot, b: &MenuSnapshot) -> bool {
    a.unread_count == b.unread_count
        && a.show_sensitive == b.show_sensitive
        && a.effective_locales == b.effective_locales
        && a.recent_otp == b.recent_otp
        && a.messages == b.messages
}

fn normalized_folder(folder: &str) -> &str {
    if folder.is_empty() {
        "INBOX"
    } else {
        folder
    }
}

fn sanitize_menu_text(raw: &str, max_bytes: usize) -> String {
    let mut collapsed = String::new();
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !prev_space {
                collapsed.push(' ');
                prev_space = true;
            }
        } else {
            collapsed.push(ch);
            prev_space = false;
        }
    }
    if collapsed.ends_with(' ') {
        collapsed.pop();
    }
    truncate_utf8_with_ellipsis(&collapsed, max_bytes)
}

fn truncate_utf8_with_ellipsis(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    const ELLIPSIS: &str = "…";
    if max_bytes <= ELLIPSIS.len() {
        return String::new();
    }
    let mut end = max_bytes - ELLIPSIS.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text[..end].trim_end().to_string();
    out.push_str(ELLIPSIS);
    out
}

fn enforce_snapshot_budget(snapshot: &mut MenuSnapshot) {
    let fits = |snap: &MenuSnapshot| {
        serde_json::to_vec(snap)
            .map(|bytes| bytes.len() <= MAX_MENU_SNAPSHOT_BYTES)
            .unwrap_or(false)
    };
    if fits(snapshot) {
        return;
    }
    for item in &mut snapshot.messages {
        item.subject = truncate_utf8_with_ellipsis(&item.subject, 48);
        item.sender_label = truncate_utf8_with_ellipsis(&item.sender_label, 32);
    }
    if fits(snapshot) {
        return;
    }
    while !snapshot.messages.is_empty() && !fits(snapshot) {
        snapshot.messages.pop();
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::Accounts;
    use crate::events::MailMessage;
    use crate::folders::FolderRole;
    use crate::receive::Receive;

    fn mount_test_accounts(ctx: &Context, names: &[&str]) {
        let entries = names
            .iter()
            .map(|name| ((*name).to_string(), ctx.alloc_realm(), Receive::new(name)))
            .collect();
        ctx.provide::<Accounts>(Arc::new(Accounts::with_entries(entries)));
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_inbox_msg(
        store: &Store,
        account: &str,
        uid: &str,
        sender: &str,
        subject: &str,
        body: &str,
        sort_at: u64,
        seen: bool,
    ) {
        store
            .upsert_folder(account, "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        store
            .insert_message(&MailMessage {
                account: account.into(),
                uid: uid.into(),
                folder: "INBOX".into(),
                folder_role: "inbox".into(),
                sender: sender.into(),
                subject: subject.into(),
                body: body.into(),
                received_at: sort_at,
                sort_at,
                seen,
                ..Default::default()
            })
            .unwrap();
    }

    #[test]
    fn otp_cache_is_pointer_only_bounded_and_enforces_ttls() {
        let mut cache = OtpCache::default();
        let base = 1_795_000_000_u64;

        // 插入 70 条指针，校验上限 64 且最旧的 6 条被淘汰。
        for i in 0..70_u64 {
            cache.insert_at(
                OtpPointer {
                    account: "acct-a".into(),
                    folder: String::new(), // 空文件夹规范化为 INBOX
                    uid: format!("{i}"),
                    detected_at: base + i,
                },
                base + i,
            );
        }
        assert_eq!(cache.len(), MAX_CACHED_OTPS);
        assert!(cache.pointer_for("acct-a", "INBOX", "0", base + 70).is_none());
        assert!(cache.pointer_for("acct-a", "INBOX", "5", base + 70).is_none());
        assert!(cache.pointer_for("acct-a", "INBOX", "6", base + 70).is_some());
        assert!(cache.pointer_for("acct-a", "INBOX", "69", base + 70).is_some());

        // 同 (account, folder, uid) 重复插入不消耗额外槽位。
        cache.insert_at(
            OtpPointer {
                account: "acct-a".into(),
                folder: "INBOX".into(),
                uid: "69".into(),
                detected_at: base + 100,
            },
            base + 100,
        );
        assert_eq!(cache.len(), MAX_CACHED_OTPS);

        // 5 分钟（300s）顶部快捷窗口边界：299s 内命中，300s 过期。
        let active = vec!["acct-a".to_string()];
        let at_299 = base + 100 + RECENT_OTP_TTL_SECS - 1;
        let recent = cache.recent_candidates(&active, at_299);
        assert_eq!(recent.first().map(|p| p.uid.as_str()), Some("69"));
        let at_300 = base + 100 + RECENT_OTP_TTL_SECS;
        assert!(cache.recent_candidates(&active, at_300).is_empty());

        // 1 小时（3600s）单封邮件 has_otp / lookup 窗口边界：3599s 内命中，3600s 过期。
        let at_3599 = base + 100 + OTP_POINTER_TTL_SECS - 1;
        assert!(cache.has_fresh_pointer("acct-a", "INBOX", "69", at_3599));
        let at_3600 = base + 100 + OTP_POINTER_TTL_SECS;
        assert!(!cache.has_fresh_pointer("acct-a", "INBOX", "69", at_3600));
    }

    #[test]
    fn menu_summary_hub_filters_muted_disabled_removed_and_redacts_when_sensitive_hidden() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        ctx.provide::<Store>(store.clone());
        ctx.provide::<OtpConfig>(Arc::new(OtpConfig::default()));
        // 仅 acct-a 与 acct-muted 在线启用；acct-disabled 与 acct-removed 不在 Accounts 快照中。
        mount_test_accounts(&ctx, &["acct-a", "acct-muted"]);
        let rules = RulesSettings::ephemeral(RulesConfig {
            show_sensitive: true,
            muted_accounts: vec!["acct-muted".into()],
            ..RulesConfig::default()
        });
        ctx.provide::<RulesSettings>(Arc::new(rules.clone()));

        store
            .upsert_folder("acct-a", "Archive", "Archive", Some(FolderRole::Archive))
            .unwrap();
        let now = 1_795_000_500_u64;
        // 1. 被静音账户的未读信 + OTP（必须排除）。
        insert_inbox_msg(
            &store,
            "acct-muted",
            "m1",
            "Muted <muted@example.test>",
            "Muted OTP",
            "Your verification code is 111111",
            now - 5,
            false,
        );
        // 2. 已禁用/已移除账户的保留未读信（必须排除）。
        insert_inbox_msg(
            &store,
            "acct-disabled",
            "d1",
            "Dis <dis@example.test>",
            "Disabled",
            "Your verification code is 222222",
            now - 4,
            false,
        );
        insert_inbox_msg(
            &store,
            "acct-removed",
            "r1",
            "Rem <rem@example.test>",
            "Removed",
            "Your verification code is 333333",
            now - 3,
            false,
        );
        // 3. acct-a 中两条 OTP 邮件：较新的一条已读（应跳过），次新的一条未读（应成为 recent_otp）。
        insert_inbox_msg(
            &store,
            "acct-a",
            "otp_valid",
            "\"GitHub\" <noreply@github.com>",
            "GitHub 登录验证码",
            "您的验证码是 482910，5 分钟内有效",
            now - 60,
            false,
        );
        insert_inbox_msg(
            &store,
            "acct-a",
            "otp_seen",
            "\"Bank\" <alert@bank.test>",
            "已读验证码",
            "您的验证码是 999888",
            now - 20,
            true,
        );
        // 4. acct-a 中一条待乐观移动（pending_removal = 1）的 OTP 邮件（应跳过）。
        insert_inbox_msg(
            &store,
            "acct-a",
            "otp_removed",
            "\"Cloud\" <noreply@cloud.test>",
            "即将归档验证码",
            "Your OTP is 777666",
            now - 10,
            false,
        );
        store
            .queue_move_ops("acct-a", "INBOX", &["otp_removed".into()], "Archive", now)
            .unwrap();
        // 5. 再补 8 封更新的普通未读信，把 `otp_valid` 挤出 top-8 列表，验证点查兜底仍能选中它作为 recent_otp！
        for idx in 1..=8_u64 {
            insert_inbox_msg(
                &store,
                "acct-a",
                &format!("plain_{idx}"),
                "\"Alice\" <alice@example.test>",
                &format!("普通未读邮件 #{idx} {}", "很长的主题内容".repeat(12)),
                "hello world",
                now - 50 + idx,
                false,
            );
        }

        let hub = MenuSummaryHub::mount(&ctx);
        {
            let mut cache = hub.otp_cache.lock().unwrap();
            cache.insert_at(
                OtpPointer {
                    account: "acct-a".into(),
                    folder: "INBOX".into(),
                    uid: "otp_valid".into(),
                    detected_at: now - 60,
                },
                now,
            );
            cache.insert_at(
                OtpPointer {
                    account: "acct-a".into(),
                    folder: "INBOX".into(),
                    uid: "otp_seen".into(),
                    detected_at: now - 20,
                },
                now,
            );
            cache.insert_at(
                OtpPointer {
                    account: "acct-a".into(),
                    folder: "INBOX".into(),
                    uid: "otp_removed".into(),
                    detected_at: now - 10,
                },
                now,
            );
            cache.insert_at(
                OtpPointer {
                    account: "acct-muted".into(),
                    folder: "INBOX".into(),
                    uid: "m1".into(),
                    detected_at: now - 5,
                },
                now,
            );
            cache.insert_at(
                OtpPointer {
                    account: "acct-disabled".into(),
                    folder: "INBOX".into(),
                    uid: "d1".into(),
                    detected_at: now - 4,
                },
                now,
            );
        }

        // show_sensitive = true：未读计数 = 9（8 条普通 + 1 条 otp_valid），仅展示前 8 条，recent_otp 命中 otp_valid。
        let snap = hub.compute_snapshot_at(now).unwrap();
        assert_eq!(snap.unread_count, 9);
        assert!(snap.show_sensitive);
        assert_eq!(snap.messages.len(), MENU_RECENT_LIMIT);
        assert!(snap.messages.iter().all(|m| m.account == "acct-a"));
        assert!(snap.messages.iter().all(|m| m.has_archive_folder));
        assert!(snap
            .messages
            .iter()
            .all(|m| m.archive_folder.as_deref() == Some("Archive")));
        assert_eq!(snap.messages[0].sender_label, "Alice");
        assert!(!snap.messages[0].subject.is_empty());

        let otp = snap.recent_otp.as_ref().expect("应命中 otp_valid");
        assert_eq!(otp.account, "acct-a");
        assert_eq!(otp.folder, "INBOX");
        assert_eq!(otp.uid, "otp_valid");
        assert_eq!(otp.sender_label, "GitHub");
        assert_eq!(otp.account_label, "acct-a");
        assert_eq!(otp.expires_at, (now - 60) + RECENT_OTP_TTL_SECS);

        // 序列化载荷严格 <= 3 KiB，且绝不含任何明文 OTP 码。
        let wire = serde_json::to_string(&snap).unwrap();
        assert!(
            wire.len() <= MAX_MENU_SNAPSHOT_BYTES,
            "MenuSnapshot payload {} exceeded {} bytes",
            wire.len(),
            MAX_MENU_SNAPSHOT_BYTES
        );
        assert!(!wire.contains("482910"), "快照绝不得携带明文验证码: {wire}");

        // 切换 show_sensitive = false：服务端脱敏清空 sender_label 与 subject，仅留 account_label。
        rules
            .try_patch(&crate::rules::RulesPatch {
                show_sensitive: Some(false),
                ..Default::default()
            })
            .unwrap();
        let redacted = hub.compute_snapshot_at(now).unwrap();
        assert!(!redacted.show_sensitive);
        let redacted_otp = redacted.recent_otp.as_ref().expect("脱敏后仍保留指针");
        assert_eq!(redacted_otp.sender_label, "");
        assert_eq!(redacted_otp.account_label, "acct-a");
        for item in &redacted.messages {
            assert_eq!(item.sender_label, "");
            assert_eq!(item.subject, "");
            assert_eq!(item.account_label, "acct-a");
        }
        let redacted_wire = serde_json::to_string(&redacted).unwrap();
        assert!(!redacted_wire.contains("Alice"));
        assert!(!redacted_wire.contains("GitHub"));
        assert!(!redacted_wire.contains("普通未读邮件"));
    }

    #[test]
    fn lookup_otp_code_computes_on_demand_and_enforces_staleness_and_validity() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        ctx.provide::<Store>(store.clone());
        ctx.provide::<OtpConfig>(Arc::new(OtpConfig::default()));
        mount_test_accounts(&ctx, &["acct-a"]);

        let now = 1_795_001_000_u64;
        insert_inbox_msg(
            &store,
            "acct-a",
            "u1",
            "GitHub <noreply@github.com>",
            "Verification code",
            "Your verification code is 642810.",
            now - 30,
            false,
        );
        insert_inbox_msg(
            &store,
            "acct-a",
            "u_removed",
            "GitHub <noreply@github.com>",
            "Verification code",
            "Your verification code is 555444.",
            now - 30,
            false,
        );
        store
            .upsert_folder("acct-a", "Archive", "Archive", Some(FolderRole::Archive))
            .unwrap();
        store
            .queue_move_ops("acct-a", "INBOX", &["u_removed".into()], "Archive", now)
            .unwrap();
        insert_inbox_msg(
            &store,
            "acct-disabled",
            "d1",
            "GitHub <noreply@github.com>",
            "Verification code",
            "Your verification code is 123789.",
            now - 30,
            false,
        );

        let hub = MenuSummaryHub::mount(&ctx);
        {
            let mut cache = hub.otp_cache.lock().unwrap();
            for (account, uid) in [
                ("acct-a", "u1"),
                ("acct-a", "u_removed"),
                ("acct-disabled", "d1"),
            ] {
                cache.insert_at(
                    OtpPointer {
                        account: account.into(),
                        folder: "INBOX".into(),
                        uid: uid.into(),
                        detected_at: now - 30,
                    },
                    now,
                );
            }
        }

        // 1 小时内有效消息：按需从 SQLite RO 池重算返回验证码。
        let ok = hub.lookup_otp_code_at("acct-a", "INBOX", "u1", now).unwrap();
        assert_eq!(ok.code.as_deref(), Some("642810"));
        assert_eq!(ok.expires_at, Some((now - 30) + OTP_POINTER_TTL_SECS));

        // 超过 1 小时新鲜度窗口：拒绝返回。
        let stale = hub
            .lookup_otp_code_at("acct-a", "INBOX", "u1", now - 30 + OTP_POINTER_TTL_SECS)
            .unwrap();
        assert_eq!(stale, MenuOtpCodeResult::default());

        // 无指针的消息：拒绝返回。
        assert_eq!(
            hub.lookup_otp_code_at("acct-a", "INBOX", "unknown", now)
                .unwrap(),
            MenuOtpCodeResult::default()
        );

        // pending_removal = 1 的消息：拒绝返回。
        assert_eq!(
            hub.lookup_otp_code_at("acct-a", "INBOX", "u_removed", now)
                .unwrap(),
            MenuOtpCodeResult::default()
        );

        // 已禁用/已移除账户：拒绝返回。
        assert_eq!(
            hub.lookup_otp_code_at("acct-disabled", "INBOX", "d1", now)
                .unwrap(),
            MenuOtpCodeResult::default()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn recompute_and_broadcast_skips_unchanged_snapshot() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        ctx.provide::<Store>(store.clone());
        mount_test_accounts(&ctx, &["acct-a"]);
        let hub = MenuSummaryHub::mount(&ctx);

        let emitted = Arc::new(Mutex::new(Vec::<MenuSnapshot>::new()));
        let emitted_clone = Arc::clone(&emitted);
        let _listener = ctx.on_emit::<MenuSnapshotChanged>(move |snap| {
            emitted_clone.lock().unwrap().push(snap);
        });

        assert!(hub.recompute_and_broadcast().await);
        // 内容无变化时跳过广播，且 rev 不递增。
        assert!(!hub.recompute_and_broadcast().await);
        assert_eq!(emitted.lock().unwrap().len(), 1);
        assert_eq!(emitted.lock().unwrap()[0].rev, 1);

        // 插入一条新未读邮件后内容变化，递增 rev 并广播。
        insert_inbox_msg(
            &store,
            "acct-a",
            "1",
            "Bob <bob@example.test>",
            "Hi",
            "hello",
            1_795_002_000,
            false,
        );
        assert!(hub.recompute_and_broadcast().await);
        assert!(!hub.recompute_and_broadcast().await);
        let snapshots = emitted.lock().unwrap();
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[1].rev, 2);
        assert_eq!(snapshots[1].unread_count, 1);
    }
}
