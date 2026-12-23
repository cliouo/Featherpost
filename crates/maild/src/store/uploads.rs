use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use super::*;
use crate::uploads::{UploadError, UploadStatus, IDLE_TTL, MESSAGE_BYTES};

struct CleanupController {
    runtime: tokio::runtime::Handle,
    weak_registry: Weak<Mutex<UploadRegistry>>,
    notify: Arc<tokio::sync::Notify>,
    stop_rx: tokio::sync::watch::Receiver<bool>,
    armed: bool,
    task: Option<tokio::task::JoinHandle<()>>,
}

/// 附件暂存表与懒武装清理调度器共用同一把互斥锁：
/// 空闲时零定时任务、零周期唤醒；仅在 `empty → non-empty` 时按最早过期时刻武装后台清理，
/// 并在末次清理确认清空后同锁解除武装，彻底消除末次清理与并发新上传之间的竞态。
pub(super) struct UploadRegistry {
    uploads: crate::uploads::Uploads,
    deadlines: HashMap<String, (String, Instant)>,
    idle_ttl: Duration,
    cleanup: Option<CleanupController>,
    #[cfg(test)]
    cleanup_arms: u64,
    #[cfg(test)]
    cleanup_sweeps: u64,
}

impl Default for UploadRegistry {
    fn default() -> Self {
        Self {
            uploads: crate::uploads::Uploads::default(),
            deadlines: HashMap::new(),
            idle_ttl: IDLE_TTL,
            cleanup: None,
            #[cfg(test)]
            cleanup_arms: 0,
            #[cfg(test)]
            cleanup_sweeps: 0,
        }
    }
}

impl UploadRegistry {
    fn sweep_instant(&self, now: Instant) -> Instant {
        if self.idle_ttl < IDLE_TTL {
            now + (IDLE_TTL - self.idle_ttl)
        } else {
            now
        }
    }

    fn sweep_locked(&mut self, now: Instant) {
        self.uploads.sweep(self.sweep_instant(now));
        self.deadlines.retain(|_, (_, expires_at)| *expires_at > now);
    }

    fn earliest_deadline(&self) -> Option<Instant> {
        self.deadlines.values().map(|(_, exp)| *exp).min()
    }

    fn arm_or_notify(&mut self) {
        let Some(ctrl) = self.cleanup.as_mut() else {
            return;
        };
        if *ctrl.stop_rx.borrow() {
            return;
        }
        if !ctrl.armed {
            ctrl.armed = true;
            #[cfg(test)]
            {
                self.cleanup_arms += 1;
            }
            let handle = ctrl.runtime.spawn(run_cleanup_loop(
                ctrl.weak_registry.clone(),
                Arc::clone(&ctrl.notify),
                ctrl.stop_rx.clone(),
            ));
            ctrl.task = Some(handle);
        } else {
            ctrl.notify.notify_one();
        }
    }

    fn notify_if_empty(&mut self) {
        if self.deadlines.is_empty() {
            if let Some(ctrl) = self.cleanup.as_ref() {
                if ctrl.armed {
                    ctrl.notify.notify_one();
                }
            }
        }
    }

    pub(super) fn discard_draft(&mut self, draft_id: &str) {
        self.uploads.discard_draft(draft_id);
        self.deadlines.retain(|_, (d, _)| d != draft_id);
        self.notify_if_empty();
    }

    fn remove(&mut self, id: &str) {
        self.uploads.remove(id);
        self.deadlines.remove(id);
        self.notify_if_empty();
    }
}

pub(super) struct StoredFile {
    pub filename: String,
    pub mime_type: String,
    pub content: Vec<u8>,
    pub owner: String,
}
impl StoredFile {
    pub fn reference(&self, account: &str, id: &str) -> DraftAttachmentRef {
        DraftAttachmentRef {
            upload_id: Some(id.into()),
            account: account.into(),
            filename: self.filename.clone(),
            mime_type: self.mime_type.clone(),
            size: self.content.len() as u64,
            stored: true,
            ..Default::default()
        }
    }
}
pub(super) fn load_file(
    conn: &Connection,
    draft_id: &str,
    upload_id: &str,
) -> rusqlite::Result<Option<StoredFile>> {
    // Validate length in SQLite before allocating a Vec, including after backup restore.
    conn.query_row(
        "SELECT filename, mime_type, upload_owner, size,
                CASE WHEN typeof(content)='blob' AND length(content)=size AND size <= ?3
                     THEN content ELSE NULL END
         FROM draft_attachments WHERE draft_id=?1 AND upload_id=?2 AND content IS NOT NULL",
        params![draft_id, upload_id, crate::uploads::FILE_BYTES],
        |row| {
            let filename: String = row.get(0)?;
            let mime_type: String = row.get(1)?;
            let size: u64 = row.get(3)?;
            crate::uploads::validate_metadata(&filename, &mime_type, size).map_err(|_| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    Type::Text,
                    Box::new(std::io::Error::other("invalid saved attachment metadata")),
                )
            })?;
            Ok(StoredFile {
                filename,
                mime_type,
                owner: row.get(2)?,
                content: row.get(4)?,
            })
        },
    )
    .optional()
}
pub(super) fn insert_file(
    conn: &Connection,
    draft_id: &str,
    account: &str,
    position: usize,
    id: &str,
    file: &StoredFile,
) -> rusqlite::Result<()> {
    conn.execute("INSERT INTO draft_attachments (draft_id, position, account, folder, uid, part_index, filename, mime_type, size, upload_id, upload_owner, content) VALUES (?1,?2,?3,'','',0,?4,?5,?6,?7,?8,?9)",
        params![draft_id, position as i64, account, file.filename, file.mime_type, file.content.len() as i64, id, file.owner, file.content])?;
    Ok(())
}
impl Store {
    pub fn begin_attachment_upload(
        &self,
        owner: &str,
        draft_id: &str,
        filename: &str,
        mime_type: &str,
        size: u64,
    ) -> Result<UploadStatus, UploadError> {
        // All paths that require both locks take uploads first, then the connection.
        let mut reg = self.uploads.lock().unwrap();
        let conn = self.conn.lock().unwrap();
        if load_draft(&conn, draft_id)?.is_none() {
            return Err(UploadError::Draft(DraftWrite::NotFound));
        }
        let now = Instant::now();
        reg.sweep_locked(now);
        let status = reg
            .uploads
            .begin(&self.db_path, owner, draft_id, filename, mime_type, size)?;
        let expires_at = Instant::now() + reg.idle_ttl;
        reg.deadlines
            .insert(status.upload_id.clone(), (draft_id.to_owned(), expires_at));
        reg.arm_or_notify();
        Ok(status)
    }
    pub fn write_attachment_upload(
        &self,
        owner: &str,
        id: &str,
        offset: u64,
        data: &[u8],
    ) -> Result<UploadStatus, UploadError> {
        let mut reg = self.uploads.lock().unwrap();
        let now = Instant::now();
        reg.sweep_locked(now);
        let status = reg.uploads.write(id, owner, offset, data)?;
        let expires_at = Instant::now() + reg.idle_ttl;
        if let Some((_, exp)) = reg.deadlines.get_mut(id) {
            *exp = expires_at;
        }
        Ok(status)
    }
    pub fn cancel_attachment_upload(&self, owner: &str, id: &str) -> Result<(), UploadError> {
        let mut reg = self.uploads.lock().unwrap();
        let now = Instant::now();
        reg.sweep_locked(now);
        reg.uploads.cancel(id, owner)?;
        reg.deadlines.remove(id);
        reg.notify_if_empty();
        Ok(())
    }
    pub fn finish_attachment_upload(
        &self,
        owner: &str,
        id: &str,
        version: u64,
        now: u64,
    ) -> Result<Draft, UploadError> {
        let mut reg = self.uploads.lock().unwrap();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // A dropped response can be retried even after daemon restart. Owner is not an RPC field.
        let completed: Option<String> = tx.query_row("SELECT draft_id FROM draft_attachments WHERE upload_id=?1 AND upload_owner=?2 AND content IS NOT NULL", params![id, owner], |r| r.get(0)).optional()?;
        if let Some(draft_id) = completed {
            let mut draft =
                load_draft(&tx, &draft_id)?.ok_or(UploadError::Draft(DraftWrite::NotFound))?;
            draft.attachments = read_draft_attachments(&tx, &draft_id)?;
            reg.remove(id);
            return Ok(draft);
        }
        reg.sweep_locked(Instant::now());
        let upload = reg.uploads.get(id, owner)?;
        let mut draft =
            load_draft(&tx, &upload.draft_id)?.ok_or(UploadError::Draft(DraftWrite::NotFound))?;
        if draft.version != version {
            return Err(UploadError::Draft(DraftWrite::Conflict {
                version: draft.version,
            }));
        }
        if !matches!(draft.send_state.as_str(), "editing" | "failed") {
            return Err(UploadError::Draft(DraftWrite::SendLocked));
        }
        draft.attachments = read_draft_attachments(&tx, &draft.id)?;
        if let Some(position) = draft
            .attachments
            .iter()
            .position(|a| a.upload_id.is_some() && !a.stored)
        {
            return Err(UploadError::Draft(DraftWrite::AttachmentNotStored {
                position,
            }));
        }
        if draft.attachments.len() >= crate::drafts::MAX_DRAFT_ATTACHMENTS {
            return Err(UploadError::Limit(
                "attachments",
                crate::drafts::MAX_DRAFT_ATTACHMENTS as u64,
            ));
        }
        if draft
            .attachments
            .iter()
            .try_fold(upload.size, |a, f| a.checked_add(f.size))
            .is_none_or(|n| n > MESSAGE_BYTES)
        {
            return Err(UploadError::Limit("attachment_total_bytes", MESSAGE_BYTES));
        }
        let file = StoredFile {
            content: upload.bytes()?,
            filename: upload.filename.clone(),
            mime_type: upload.mime_type.clone(),
            owner: owner.into(),
        };
        insert_file(
            &tx,
            &draft.id,
            &draft.account,
            draft.attachments.len(),
            id,
            &file,
        )?;
        draft.attachments.push(file.reference(&draft.account, id));
        draft.version += 1;
        draft.updated_at = now;
        tx.execute(
            "UPDATE drafts SET version=?2, updated_at=?3 WHERE id=?1",
            params![draft.id, draft.version as i64, now as i64],
        )?;
        tx.commit()?;
        reg.remove(id);
        Ok(draft)
    }
    pub fn draft_file_content(
        &self,
        draft_id: &str,
        upload_id: &str,
    ) -> rusqlite::Result<Option<crate::compose::OutgoingAttachment>> {
        self.with_read_conn(|conn| {
            Ok(
                load_file(conn, draft_id, upload_id)?.map(|f| crate::compose::OutgoingAttachment {
                    filename: f.filename,
                    mime_type: f.mime_type,
                    content: f.content,
                }),
            )
        })
    }
}

enum CleanupStep {
    Wait(Instant),
    Busy,
    Done,
}

fn sweep_step(guard: &mut UploadRegistry) -> CleanupStep {
    let now = Instant::now();
    guard.sweep_locked(now);
    #[cfg(test)]
    {
        guard.cleanup_sweeps += 1;
    }
    match guard.earliest_deadline() {
        Some(deadline) => CleanupStep::Wait(deadline),
        None => {
            if let Some(ctrl) = guard.cleanup.as_mut() {
                ctrl.armed = false;
                ctrl.task = None;
            }
            CleanupStep::Done
        }
    }
}

async fn run_cleanup_loop(
    weak: Weak<Mutex<UploadRegistry>>,
    notify: Arc<tokio::sync::Notify>,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        if *stop_rx.borrow() {
            return;
        }
        // 在锁外先注册通知，避免 `begin_attachment_upload` / `cancel` 在释放锁与进入 `.await` 间丢失唤醒。
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let step = {
            let Some(registry) = weak.upgrade() else {
                return;
            };
            let result = match registry.try_lock() {
                Ok(mut guard) => sweep_step(&mut guard),
                Err(std::sync::TryLockError::WouldBlock) => CleanupStep::Busy,
                Err(std::sync::TryLockError::Poisoned(e)) => sweep_step(&mut e.into_inner()),
            };
            result
        };

        match step {
            CleanupStep::Done => return,
            CleanupStep::Busy => {
                // Never block an async worker behind a large finish/write; bounded retry.
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                    _ = &mut notified => {}
                    _ = stop_rx.changed() => return,
                }
            }
            CleanupStep::Wait(next_deadline) => {
                let wait = next_deadline.saturating_duration_since(Instant::now());
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = &mut notified => {}
                    _ = stop_rx.changed() => return,
                }
            }
        }
    }
}

pub(super) fn spawn_cleanup(ctx: &Context, store: &Arc<Store>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let weak = Arc::downgrade(&store.uploads);
    let weak_for_drop = weak.clone();
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let notify = Arc::new(tokio::sync::Notify::new());
    {
        let mut reg = store.uploads.lock().unwrap();
        reg.cleanup = Some(CleanupController {
            runtime,
            weak_registry: weak,
            notify,
            stop_rx,
            armed: false,
            task: None,
        });
        if !reg.deadlines.is_empty() {
            reg.arm_or_notify();
        }
    }
    ctx.effect_async(async move {
        let _ = stop_tx.send_replace(true);
        let task = weak_for_drop.upgrade().and_then(|reg| {
            let mut guard = reg.lock().unwrap();
            guard.cleanup.as_mut().and_then(|ctrl| {
                ctrl.armed = false;
                ctrl.task.take()
            })
        });
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    });
}

#[cfg(test)]
impl Store {
    pub(crate) fn set_upload_idle_ttl_for_test(&self, ttl: Duration) {
        self.uploads.lock().unwrap().idle_ttl = ttl;
    }

    pub(crate) fn is_upload_cleanup_armed(&self) -> bool {
        self.uploads
            .lock()
            .unwrap()
            .cleanup
            .as_ref()
            .is_some_and(|ctrl| ctrl.armed)
    }

    pub(crate) fn upload_cleanup_arm_count(&self) -> u64 {
        self.uploads.lock().unwrap().cleanup_arms
    }

    pub(crate) fn upload_cleanup_sweep_count(&self) -> u64 {
        self.uploads.lock().unwrap().cleanup_sweeps
    }
}

#[cfg(test)]
mod lazy_cleanup_tests {
    use super::*;
    use crate::drafts::DraftPatch;

    #[tokio::test(flavor = "current_thread")]
    async fn lazy_cleanup_arms_on_first_upload_expires_to_idle_and_rearms_for_new_upload() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        store.set_upload_idle_ttl_for_test(Duration::from_millis(50));
        assert!(matches!(
            store
                .create_draft("d1", "acc", &DraftPatch::default(), 1)
                .unwrap(),
            DraftWrite::Saved(_)
        ));

        spawn_cleanup(&ctx, &store);

        // 1. 空闲态：零后台任务武装、零周期唤醒。
        assert!(!store.is_upload_cleanup_armed());
        assert_eq!(store.upload_cleanup_arm_count(), 0);
        assert_eq!(store.upload_cleanup_sweep_count(), 0);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(!store.is_upload_cleanup_armed());
        assert_eq!(store.upload_cleanup_arm_count(), 0);
        assert_eq!(store.upload_cleanup_sweep_count(), 0);

        // 2. empty → non-empty：首次上传立即懒武装。
        let u1 = store
            .begin_attachment_upload("user", "d1", "a.bin", "application/octet-stream", 4)
            .unwrap();
        assert!(store.is_upload_cleanup_armed());
        assert_eq!(store.upload_cleanup_arm_count(), 1);

        // 3. expire → idle：过期后自动清理并解除武装，回到空闲后零唤醒。
        let deadline = Instant::now() + Duration::from_secs(2);
        while store.is_upload_cleanup_armed() {
            assert!(Instant::now() < deadline, "清理任务应在 TTL 过期后解除武装");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(matches!(
            store.write_attachment_upload("user", &u1.upload_id, 0, b"abcd"),
            Err(UploadError::Missing)
        ));
        let sweeps_at_idle = store.upload_cleanup_sweep_count();
        assert!(sweeps_at_idle >= 1);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(!store.is_upload_cleanup_armed());
        assert_eq!(
            store.upload_cleanup_sweep_count(),
            sweeps_at_idle,
            "回到空闲后不得再周期唤醒"
        );

        // 4. idle → new-upload + 错峰双上传：前一个过期时后一个必须存活且不丢调度。
        let u2 = store
            .begin_attachment_upload("user", "d1", "b.bin", "application/octet-stream", 4)
            .unwrap();
        assert!(store.is_upload_cleanup_armed());
        assert_eq!(store.upload_cleanup_arm_count(), 2);

        tokio::time::sleep(Duration::from_millis(25)).await;
        let u3 = store
            .begin_attachment_upload("user", "d1", "c.bin", "application/octet-stream", 4)
            .unwrap();
        // 仍在已武装态内，复用同一清理循环不重复 spawn。
        assert_eq!(store.upload_cleanup_arm_count(), 2);

        // 等 u2 过期但 u3 仍有效（u2 约 50ms，u3 约 75ms）。
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert!(matches!(
            store.write_attachment_upload("user", &u2.upload_id, 0, b"1234"),
            Err(UploadError::Missing)
        ));
        store
            .write_attachment_upload("user", &u3.upload_id, 0, b"1234")
            .expect("后创建的 u3 必须存活且可写");
        assert!(store.is_upload_cleanup_armed());

        // 5. 取消最后一条活跃上传后立刻解除武装，无需等到 TTL。
        store.cancel_attachment_upload("user", &u3.upload_id).unwrap();
        let cancel_deadline = Instant::now() + Duration::from_secs(1);
        while store.is_upload_cleanup_armed() {
            assert!(
                Instant::now() < cancel_deadline,
                "取消最后一条上传后应立即解除武装"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // 6. 武装态下 dispose 干净退出，不泄漏 Arc<Store>。
        let _u4 = store
            .begin_attachment_upload("user", "d1", "d.bin", "application/octet-stream", 4)
            .unwrap();
        assert!(store.is_upload_cleanup_armed());
        ctx.dispose().await;
        assert!(!store.is_upload_cleanup_armed());
        assert_eq!(Arc::strong_count(&store), 1);
    }
}
