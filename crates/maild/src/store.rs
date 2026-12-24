//! store：消息持久化（rusqlite，WAL）。
//!
//! 服务：`Store`——messages 表 + 查询。插件：监听 `MailFiltered` 落库。
//! 维护入口：`backup_database` 用 SQLite Online Backup API 生成经过校验的快照。
//! 插入用 `INSERT OR IGNORE`（(account, uid) 唯一）——receive 重连重放安全。

use std::any::TypeId;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use cordis::{BailEvent, Context, Plugin, PluginError, Service};
use rusqlite::{params, types::Type, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::Deserialize;

use crate::addresses::{AddressKind, AddressRecord, AddressState};
use crate::drafts::{
    Draft, DraftAttachmentInput, DraftAttachmentRef, DraftPatch, DraftSummary,
    MAX_DRAFTS_PER_ACCOUNT,
};
use crate::events::{MailAttachment, MailFiltered, MailMessage, MessageSummary};
use crate::folders::{FolderRecord, FolderRole};
use crate::pending::{
    FlagPayload, MessageFlag, MovePayload, ObservedFlags, OpKind, OpState, PendingOp,
    ReconcileOutcome, MAX_AUTO_ATTEMPTS,
};
use crate::loader::Merge;
use crate::mime;
use crate::search::{build_match_expression, segment, thread_ref_ids};

mod backup;
mod lock;
mod migrations;
mod restore;
mod uploads;
mod draft_send;
mod mailbox_queries;
pub use mailbox_queries::{
    BootstrapSnapshotReadRequest, BootstrapSnapshotReadResult, MenuInboxMessageRow,
    MenuInboxQueryResult, SummaryFilter, WriteReceipt,
};

pub use backup::{backup_database, BackupError};
pub use lock::{DatabaseLock, DatabaseLockError};
pub use migrations::{StoreOpenError, SCHEMA_VERSION};
pub use restore::{restore_database, RestoreError, RestoreOutcome};

#[derive(Clone, Debug, Deserialize, Default)]
pub struct StoreConfig {
    /// 数据库路径；空字符串 = 内存库（测试用）。
    #[serde(default)]
    pub db_path: String,
}

impl Service for StoreConfig {
    fn name(&self) -> &'static str {
        "store.config"
    }
}

impl Merge for StoreConfig {
    fn merge(&self, fragment: &Self) -> Self {
        fragment.clone()
    }
}

/// 数据库占用快照（ADR-0041 决策 5），供状态观测与基准断言。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoreMetrics {
    /// 主库文件字节数（内存库为页数 × 页大小）。
    pub db_bytes: u64,
    /// `-wal` 文件字节数（内存库恒为 0）。
    pub wal_bytes: u64,
    pub message_count: u64,
    /// 库内实际存放的附件字节（只计 `content` 非空的行）。
    pub stored_attachment_bytes: u64,
}

/// 单封消息落库结果（v0.6 P3-PR2）：调用方据此获取权威的 `inserted`、`thread_id` 与 `thread_muted`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InsertOutcome {
    pub inserted: bool,
    pub row_id: i64,
    pub folder_id: i64,
    pub thread_id: i64,
    pub thread_muted: bool,
}

/// 单条静音线程写入 `muted_thread_refs` 的引用上限（保留首条根引用与最新若干引用）。
pub const MAX_MUTED_REFS_PER_THREAD: usize = 128;

/// [`Store::mute_thread`] 的返回结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MuteThreadOutcome {
    /// 是否找到可见目标消息。
    pub found: bool,
    /// 目标消息所属线程 id（原为 0 时已先补算 `assign_thread`）。
    pub thread_id: i64,
    /// 本次写入/更新的 `muted_thread_refs` 引用数。
    pub muted_ref_count: usize,
    /// 该线程当前仍位于收件箱（`role = 'inbox'`）且可见的 `(folder, uid)` 列表，供调用方按需归档。
    pub inbox_messages: Vec<(String, String)>,
}

/// [`Store::lookup_unsubscribe_target`] / [`Store::get_unsubscribe_target`] 返回的退订目标。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnsubscribeTarget {
    pub message_id: i64,
    pub https_url: String,
    pub mailto_uri: String,
    pub one_click: bool,
    pub unsubscribed_at: Option<u64>,
}

/// [`Store::get_message_detail`] 在单次只读 WAL 事务内返回的消息详情与可选退订上下文。
#[derive(Clone, Debug, PartialEq)]
pub struct MessageDetail {
    pub message: MailMessage,
    pub unsubscribe_target: Option<UnsubscribeTarget>,
    pub sender_unsubscribed_at: Option<u64>,
}

/// 写连接与至多 2 个只读 WAL 连接共享严格 1,024 KiB 总页缓存预算：
/// 写连接 256 KiB + 主读连接 RO#1 512 KiB + 懒加载副读连接 RO#2 256 KiB = 1,024 KiB
/// （稳态单读仅占 768 KiB，零 `mmap_size`，遵守 ADR-0041）。
const RO_READER_COUNT: usize = 2;
const WRITER_CACHE_KIB: i64 = 256;
const PRIMARY_READER_CACHE_KIB: i64 = 512;
const SECONDARY_READER_CACHE_KIB: i64 = 256;
/// 写连接与只读连接的 prepared-statement LRU 缓存容量（固定 SQL 形状命中，动态 `IN (...)`
/// 仍走非缓存 `prepare`，避免缓存污染与冷/温切换淘汰抖动）。
const PREPARED_STMT_CACHE_CAPACITY: usize = 64;

static NEXT_STORE_ID: AtomicUsize = AtomicUsize::new(1);

/// 文件夹批量登记输入项（供 [`Store::upsert_folders_batch`] 在单次 `IMMEDIATE` 事务内原子提交）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderUpsert {
    pub name: String,
    pub display_name: String,
    pub role: Option<FolderRole>,
}

/// 主收件箱消息已完成权威落库与 `declutter` 编排后的内部提交事件载荷（Phase 1b）。
///
/// 由 `receive.rs::commit_and_emit_primary_async` 仅在 `Store::insert_message_returning` 成功提交
/// 且未被 `declutter` 自动移走之后经 [`emit_committed_primary`] 发出，保留发送方原始 `RealmId`
/// 作用域，并让对应的 `StorePlugin` 跳过对同一已提交消息的重复 `insert_message`。
#[derive(Clone)]
pub struct MailCommittedEvent {
    store_id: usize,
    message: Arc<Mutex<Option<MailMessage>>>,
    emitter: Context,
}

/// 强类型「主收件箱已提交」内部事件：
/// - `StorePlugin` 挂载时由其承接并在跳过重复落库的前提下沿原始作用域广播 `MailFiltered`；
/// - 非 `receive` 生产者或单元测试直接 `ctx.emit::<MailFiltered>` 不走此事件，照常由 `StorePlugin` 落库；
/// - 写库失败时绝不发出此事件。
pub struct MailCommitted;

impl BailEvent for MailCommitted {
    type Args = MailCommittedEvent;
    type Ret = ();
}

thread_local! {
    /// 线程局部 RAII 重入栈：仅在 `StorePlugin` 同步转发 `MailCommitted -> MailFiltered`
    /// 期间匹配精确的 `(store_id, account, folder, uid)`，防重入、防跨线程误伤、panic 安全。
    static COMMITTED_EMIT_STACK: RefCell<Vec<(usize, String, String, String)>> =
        const { RefCell::new(Vec::new()) };
}

struct CommittedEmitGuard;

impl CommittedEmitGuard {
    fn enter(store_id: usize, account: &str, folder: &str, uid: &str) -> Self {
        COMMITTED_EMIT_STACK.with(|stack| {
            stack.borrow_mut().push((
                store_id,
                account.to_owned(),
                folder.to_owned(),
                uid.to_owned(),
            ));
        });
        Self
    }

    fn is_active(store_id: usize, account: &str, folder: &str, uid: &str) -> bool {
        COMMITTED_EMIT_STACK.with(|stack| {
            stack.borrow().iter().rev().any(|(id, acc, fld, u)| {
                *id == store_id && acc == account && fld == folder && u == uid
            })
        })
    }
}

impl Drop for CommittedEmitGuard {
    fn drop(&mut self) {
        COMMITTED_EMIT_STACK.with(|stack| {
            let _ = stack.borrow_mut().pop();
        });
    }
}

/// 在 `Store::insert_message_returning` 成功提交后广播主收件箱消息：
/// 通过强类型 [`MailCommitted`] 事件通知对应的 `StorePlugin` 跳过重复 `insert_message`；
/// 若 `StorePlugin` 未挂载（例如单元测试手动 `ctx.provide::<Store>`），则直接广播 `MailFiltered`。
pub(crate) fn emit_committed_primary(ctx: &Context, store_id: usize, message: MailMessage) {
    let slot = Arc::new(Mutex::new(Some(message)));
    let handled = ctx
        .bail::<MailCommitted>(MailCommittedEvent {
            store_id,
            message: Arc::clone(&slot),
            emitter: ctx.clone(),
        })
        .is_some();
    if !handled {
        if let Some(msg) = slot.lock().unwrap().take() {
            ctx.emit::<MailFiltered>(msg);
        }
    }
}

struct ReadConn {
    conn: Connection,
    generation: u64,
    cache_kib: i64,
    is_primary: bool,
}

struct ReadPoolState {
    idle: Vec<ReadConn>,
    checked_out: usize,
    opening: usize,
    primary_assigned: bool,
    closed: bool,
}

/// 有界只读 WAL 连接池：与写连接的 `Mutex<Connection>` 解耦，使写入期间读不阻塞。
///
/// - **完全懒打开**：`Store::open` 期间零 RO 连接创建（消除启动期 2× schema 解析与 PRAGMA
///   开销，压低 `Store::open` 至 `<= 0.8 ms`）；
/// - 首次只读查询在锁外按需打开主读连接 RO#1（512 KiB，64 槽 prepared-statement 缓存）；
/// - 仅当第 2 个并发只读请求同时到达时在锁外单飞打开副读连接 RO#2（256 KiB）；
/// - 写连接 256 KiB + RO#1 512 KiB + RO#2 256 KiB = 严格 1,024 KiB 上限，零 `mmap_size`；
/// - `shrink_all()` 显式关闭全部空闲 RO 连接，释放 SQLite lookaside（~128 KiB/连接）、
///   解析后 schema 与 statement cache，使无头后台空闲态回到单连接 `<= 6.6 MiB` 占用。
struct ReadPool {
    path: std::path::PathBuf,
    generation: AtomicU64,
    state: Mutex<ReadPoolState>,
    available: Condvar,
}

impl ReadPool {
    fn open_one(path: &std::path::Path, cache_kib: i64) -> Result<Connection, rusqlite::Error> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)?;
        conn.set_prepared_statement_cache_capacity(PREPARED_STMT_CACHE_CAPACITY);
        migrations::apply_reader_pragmas(&conn, cache_kib)?;
        assert!(conn.is_autocommit(), "RO WAL 连接打开后必须处于 autocommit");
        Ok(conn)
    }

    fn new(path: &std::path::Path) -> Self {
        Self {
            path: path.to_path_buf(),
            generation: AtomicU64::new(0),
            state: Mutex::new(ReadPoolState {
                idle: Vec::with_capacity(RO_READER_COUNT),
                checked_out: 0,
                opening: 0,
                primary_assigned: false,
                closed: false,
            }),
            available: Condvar::new(),
        }
    }

    /// `PRAGMA optimize` 写入新版 `sqlite_stat1` 后递增代次：SQLite 不会自动向既有只读连接
    /// 重载 `sqlite_stat1`，在下次借出时按代次懒重开即可同步最新统计且不阻塞在途读。
    fn invalidate_stats(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    fn checkout(&self) -> Result<ReadLease<'_>, rusqlite::Error> {
        let mut entry = {
            let mut state = self.state.lock().unwrap();
            loop {
                if let Some(entry) = state.idle.pop() {
                    state.checked_out += 1;
                    break entry;
                }
                if state.closed {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                if state.idle.len() + state.checked_out + state.opening < RO_READER_COUNT {
                    let is_primary = !state.primary_assigned;
                    if is_primary {
                        state.primary_assigned = true;
                    }
                    let cache_kib = if is_primary {
                        PRIMARY_READER_CACHE_KIB
                    } else {
                        SECONDARY_READER_CACHE_KIB
                    };
                    state.opening += 1;
                    let open_gen = self.generation.load(Ordering::Acquire);
                    drop(state);
                    let opened = Self::open_one(&self.path, cache_kib);
                    state = self.state.lock().unwrap();
                    state.opening -= 1;
                    match opened {
                        Ok(conn) if !state.closed => {
                            state.checked_out += 1;
                            self.available.notify_one();
                            break ReadConn {
                                conn,
                                generation: open_gen,
                                cache_kib,
                                is_primary,
                            };
                        }
                        Ok(conn) => {
                            if is_primary {
                                state.primary_assigned = false;
                            }
                            self.available.notify_all();
                            drop(state);
                            drop(conn);
                            return Err(rusqlite::Error::InvalidQuery);
                        }
                        Err(err) => {
                            if is_primary {
                                state.primary_assigned = false;
                            }
                            let has_other_live =
                                !state.idle.is_empty() || state.checked_out > 0 || state.opening > 0;
                            self.available.notify_one();
                            if !has_other_live {
                                return Err(err);
                            }
                            state = self.available.wait(state).unwrap();
                        }
                    }
                    continue;
                }
                state = self.available.wait(state).unwrap();
            }
        };
        let target_gen = self.generation.load(Ordering::Acquire);
        if entry.generation != target_gen {
            if let Ok(fresh) = Self::open_one(&self.path, entry.cache_kib) {
                entry = ReadConn {
                    conn: fresh,
                    generation: target_gen,
                    cache_kib: entry.cache_kib,
                    is_primary: entry.is_primary,
                };
            }
        }
        Ok(ReadLease {
            pool: self,
            entry: Some(entry),
        })
    }

    /// 释放全部空闲 RO 连接（在锁外析构），彻底回收其 SQLite lookaside、解析 schema 与
    /// statement cache，同时不影响任何正在执行的并发只读借出。
    fn shrink_all(&self) {
        let dropped: Vec<ReadConn> = {
            let mut state = self.state.lock().unwrap();
            let dropped: Vec<ReadConn> = state.idle.drain(..).collect();
            for entry in &dropped {
                if entry.is_primary {
                    state.primary_assigned = false;
                }
            }
            if !dropped.is_empty() {
                self.available.notify_all();
            }
            dropped
        };
        for entry in &dropped {
            assert!(
                entry.conn.is_autocommit(),
                "RO WAL 连接在 shrink_all 关闭前必须保持 autocommit"
            );
        }
        drop(dropped);
    }

    fn close_all(&self) {
        let dropped: Vec<ReadConn> = {
            let mut state = self.state.lock().unwrap();
            state.closed = true;
            let dropped: Vec<ReadConn> = state.idle.drain(..).collect();
            for entry in &dropped {
                if entry.is_primary {
                    state.primary_assigned = false;
                }
            }
            self.available.notify_all();
            dropped
        };
        drop(dropped);
    }

    fn has_open_readers(&self) -> bool {
        let state = self.state.lock().unwrap();
        !state.idle.is_empty() || state.checked_out > 0 || state.opening > 0
    }

    #[cfg(test)]
    fn opened_count(&self) -> usize {
        let state = self.state.lock().unwrap();
        state.idle.len() + state.checked_out
    }
}

struct ReadLease<'a> {
    pool: &'a ReadPool,
    entry: Option<ReadConn>,
}

impl Drop for ReadLease<'_> {
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            if !std::thread::panicking() {
                assert!(
                    entry.conn.is_autocommit(),
                    "RO WAL 连接归还池前必须处于 autocommit，严禁泄露读事务导致 WAL checkpoint 饥饿"
                );
            }
            let drop_outside = {
                let mut state = self.pool.state.lock().unwrap();
                state.checked_out = state.checked_out.saturating_sub(1);
                if state.closed {
                    if entry.is_primary {
                        state.primary_assigned = false;
                    }
                    self.pool.available.notify_all();
                    Some(entry)
                } else {
                    state.idle.push(entry);
                    // 保持较大缓存的 RO#1（512 KiB）位于栈顶，单流读始终优先命中高缓存连接。
                    if state.idle.len() == 2 && state.idle[0].cache_kib > state.idle[1].cache_kib {
                        state.idle.swap(0, 1);
                    }
                    self.pool.available.notify_one();
                    None
                }
            };
            drop(drop_outside);
        }
    }
}

/// 消息存储服务（spine 服务之一）。
///
/// 字段声明序同时定义析构序：`readers` → `conn` → `uploads` → `_database_lock`，
/// 确保在释放进程文件锁前全部 RO/RW SQLite 句柄均已关闭，不留旧 inode 引用。
pub struct Store {
    instance_id: usize,
    readers: Option<ReadPool>,
    conn: Mutex<Connection>,
    uploads: Arc<Mutex<uploads::UploadRegistry>>,
    search_backfill_wake: Arc<tokio::sync::Notify>,
    startup_optimize_done: AtomicBool,
    #[cfg(test)]
    shrink_memory_calls: AtomicU64,
    #[cfg(test)]
    storage_metrics_calls: AtomicU64,
    #[cfg(test)]
    insert_message_calls: AtomicU64,
    #[cfg(test)]
    read_checkout_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    _database_lock: Option<DatabaseLock>,
    pub db_path: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StartupOptimizeOutcome {
    Ran,
    AlreadyRan,
    Busy,
}

impl Drop for Store {
    fn drop(&mut self) {
        if let Some(readers) = self.readers.take() {
            readers.close_all();
            drop(readers);
        }
        // `conn` 将紧随其后先于 `_database_lock` 析构。
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InsertAddressOutcome {
    Inserted,
    Duplicate,
    LimitReached,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PatchAddressOutcome {
    Updated(AddressRecord),
    NotFound,
    Expired,
}

fn invalid_address_column(index: usize, kind: Type, detail: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        kind,
        Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, detail)),
    )
}

fn decode_address_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AddressRecord> {
    let kind_value = row.get::<_, String>(3)?;
    let kind = AddressKind::parse(&kind_value).ok_or_else(|| {
        invalid_address_column(3, Type::Text, format!("未知地址 kind: {kind_value}"))
    })?;
    let state_value = row.get::<_, String>(5)?;
    let state = AddressState::parse(&state_value).ok_or_else(|| {
        invalid_address_column(5, Type::Text, format!("未知地址 state: {state_value}"))
    })?;
    let created_at_value = row.get::<_, i64>(6)?;
    let created_at = u64::try_from(created_at_value).map_err(|_| {
        invalid_address_column(
            6,
            Type::Integer,
            format!("地址 created_at 不能为负数: {created_at_value}"),
        )
    })?;
    let expires_at = row
        .get::<_, Option<i64>>(7)?
        .map(|value| {
            u64::try_from(value).map_err(|_| {
                invalid_address_column(
                    7,
                    Type::Integer,
                    format!("地址 expires_at 不能为负数: {value}"),
                )
            })
        })
        .transpose()?;
    Ok(AddressRecord {
        id: row.get(0)?,
        account: row.get(1)?,
        address: row.get(2)?,
        kind,
        label: row.get(4)?,
        state,
        created_at,
        expires_at,
    })
}

/// 消息读取的 FROM 子句（元数据 + 文件夹）。
const MESSAGE_FROM: &str = "FROM messages m LEFT JOIN folders f ON f.id = m.folder_id";

/// 含正文读取的 FROM 子句（v11 将正文拆至 `message_bodies`）。
const MESSAGE_WITH_BODY_FROM: &str =
    "FROM messages m LEFT JOIN folders f ON f.id = m.folder_id \
     LEFT JOIN message_bodies b ON b.message_id = m.id";

/// `messages` 的读取列（不含 `body_html`）。列序即 [`decode_message_row`] 的下标。
const MESSAGE_COLUMNS: &str = "m.uid, m.account, m.sender, m.recipient, m.subject, \
     COALESCE(b.body, ''), m.received_at, m.message_id, m.in_reply_to, m.reference_ids, \
     m.cc, m.bcc, m.reply_to, m.date_at, m.sort_at, m.snippet, m.has_attachments, \
     m.seen, m.flagged, m.answered, m.deleted, COALESCE(f.name, ''), COALESCE(f.role, ''), \
     m.thread_id, \
     EXISTS(SELECT 1 FROM thread_refs tr \
            JOIN muted_thread_refs tm ON tm.account = tr.account AND tm.ref_id = tr.ref_id \
            WHERE tr.account = m.account AND tr.message_row_id = m.id)";

/// 单文件夹点查列（已预解析 `folder_id` / `name` / `role`，无需 `LEFT JOIN folders`）。
///
/// 附带 `u.message_id`/`u.unsubscribed_at`（消除额外的 `lookup_unsubscribe_target` 往返）以及
/// `CASE WHEN m.has_attachments != 0 THEN 1 ELSE EXISTS(...) END`（经覆盖索引 `idx_attachments_folder_part`
/// 精准检测内联 CID 与降级兜底附件，无任何附件行时跳过二次 `attachments` 查询）。
const MESSAGE_DETAIL_BY_FOLDER_ID_SQL: &str = "SELECT \
     m.id, m.uid, m.account, m.sender, m.recipient, m.subject, COALESCE(b.body, ''), \
     m.received_at, m.message_id, m.in_reply_to, m.reference_ids, m.cc, m.bcc, m.reply_to, \
     m.date_at, m.sort_at, m.snippet, m.has_attachments, m.seen, m.flagged, m.answered, \
     m.deleted, m.thread_id, COALESCE(b.body_html, ''), \
     EXISTS(SELECT 1 FROM thread_refs tr \
            JOIN muted_thread_refs tm ON tm.account = tr.account AND tm.ref_id = tr.ref_id \
            WHERE tr.account = m.account AND tr.message_row_id = m.id), \
     COALESCE(u.https_url, ''), COALESCE(u.mailto_uri, ''), COALESCE(u.one_click, 0), \
     u.message_id, u.unsubscribed_at, \
     CASE WHEN m.has_attachments != 0 THEN 1 \
          ELSE EXISTS(SELECT 1 FROM attachments a \
                      WHERE a.account = m.account AND a.folder_id = m.folder_id AND a.uid = m.uid) \
     END \
     FROM messages m \
     LEFT JOIN message_bodies b ON b.message_id = m.id \
     LEFT JOIN message_unsubscribe u ON u.message_id = m.id \
     WHERE m.account = ?1 AND m.folder_id = ?2 AND m.uid = ?3 AND m.pending_removal = 0";

/// `MessageSummary` 的读取列。
const SUMMARY_COLUMNS: &str = "m.uid, m.account, m.sender, m.recipient, m.subject, \
     m.received_at, m.date_at, m.sort_at, m.snippet, m.has_attachments, m.seen, m.flagged, \
     m.answered, m.deleted, COALESCE(f.name, ''), COALESCE(f.role, ''), m.thread_id, \
     EXISTS(SELECT 1 FROM thread_refs tr \
            JOIN muted_thread_refs tm ON tm.account = tr.account AND tm.ref_id = tr.ref_id \
            WHERE tr.account = m.account AND tr.message_row_id = m.id)";

/// 列表排序：可信发信时间在前，同秒时以落库序稳定（ADR-0025 决策 3）。
const MESSAGE_ORDER: &str = "ORDER BY m.sort_at DESC, m.id DESC";

/// 乐观移动/删除期间的行对列表与计数不可见（ADR-0027 决策 5）。
const VISIBLE: &str = "m.pending_removal = 0";

/// 单次 `LEFT JOIN folder_stats` 读取指定账户全部文件夹及 O(1) 物化计数，零扫描 `messages`。
const SQL_LIST_FOLDERS_WITH_COUNTS_ACCOUNT: &str =
    "SELECT f.id, f.account, f.name, f.display_name, f.role, f.uid_validity, \
            f.last_seen_uid, f.synced_at, f.present, \
            COALESCE(fs.visible_count, 0), COALESCE(fs.unread_count, 0)
     FROM folders f
     LEFT JOIN folder_stats fs ON fs.folder_id = f.id
     WHERE f.account = ?1
     ORDER BY f.account, f.display_name, f.id";

/// 单次 `LEFT JOIN folder_stats` 读取全库全部文件夹及 O(1) 物化计数，零扫描 `messages`。
const SQL_LIST_FOLDERS_WITH_COUNTS_ALL: &str =
    "SELECT f.id, f.account, f.name, f.display_name, f.role, f.uid_validity, \
            f.last_seen_uid, f.synced_at, f.present, \
            COALESCE(fs.visible_count, 0), COALESCE(fs.unread_count, 0)
     FROM folders f
     LEFT JOIN folder_stats fs ON fs.folder_id = f.id
     ORDER BY f.account, f.display_name, f.id";

/// O(1) 读取单文件夹可见总数与未读数（命中 `folder_stats` 整数主键）。
const SQL_FOLDER_COUNTS_BY_ID: &str =
    "SELECT visible_count, unread_count FROM folder_stats WHERE folder_id = ?1";

/// O(1) 读取全库可见消息总数（汇总 `folder_stats` 物化计数表，零扫描 `messages`）。
const SQL_VISIBLE_MESSAGE_COUNT: &str =
    "SELECT COALESCE(SUM(visible_count), 0) FROM folder_stats";

/// 按 `(account, folder_id, uid)` 点删附件，命中 `idx_attachments_folder_part`。
const SQL_DELETE_ATTACHMENTS_BY_UID: &str =
    "DELETE FROM attachments WHERE account = ?1 AND folder_id = ?2 AND uid = ?3";

/// 按 `(account, folder_id, uid)` 点删消息，命中 `idx_messages_account_folder_uid`。
const SQL_DELETE_MESSAGE_BY_UID: &str =
    "DELETE FROM messages WHERE account = ?1 AND folder_id = ?2 AND uid = ?3";

/// 按 `(account, folder_id, uid)` 恢复乐观移除，命中 `idx_messages_account_folder_uid`。
const SQL_CLEAR_PENDING_REMOVAL_BY_UID: &str =
    "UPDATE messages SET pending_removal = 0 WHERE account = ?1 AND folder_id = ?2 AND uid = ?3";

/// 对账按 `(account, folder_id, uid)` 点更新标记位，命中 `idx_messages_account_folder_uid`。
const SQL_RECONCILE_UPDATE_FLAGS_BY_UID: &str =
    "UPDATE messages
     SET seen = ?4, flagged = ?5, answered = ?6, deleted = ?7
     WHERE account = ?1 AND folder_id = ?2 AND uid = ?3
       AND (flags_local_at IS NULL OR flags_local_at <= ?8)
       AND (seen != ?4 OR flagged != ?5 OR answered != ?6 OR deleted != ?7)";

fn sql_restore_flag_by_uid(column: &str) -> String {
    format!(
        "UPDATE messages SET {column} = ?4, flags_local_at = NULL
         WHERE account = ?1 AND folder_id = ?2 AND uid = ?3"
    )
}

fn decode_message_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MailMessage> {
    Ok(MailMessage {
        uid: row.get(0)?,
        account: row.get(1)?,
        sender: row.get(2)?,
        recipient: row.get(3)?,
        subject: row.get(4)?,
        body: row.get(5)?,
        received_at: row.get::<_, i64>(6)? as u64,
        message_id: row.get(7)?,
        in_reply_to: row.get(8)?,
        references: row.get(9)?,
        cc: row.get(10)?,
        bcc: row.get(11)?,
        reply_to: row.get(12)?,
        date_at: row.get::<_, Option<i64>>(13)?.map(|value| value as u64),
        sort_at: row.get::<_, i64>(14)? as u64,
        snippet: row.get(15)?,
        has_attachments: row.get(16)?,
        seen: row.get(17)?,
        flagged: row.get(18)?,
        answered: row.get(19)?,
        deleted: row.get(20)?,
        folder: row.get(21)?,
        folder_role: row.get(22)?,
        thread_id: row.get(23)?,
        // 只有 `get_message` 选取 body_html、退订元数据与附件；列表路径保持轻量。
        body_html: String::new(),
        attachments: Vec::new(),
        unsubscribe: None,
        thread_muted: row.get(24)?,
        declutter_silent: false,
    })
}

fn decode_summary_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MessageSummary> {
    Ok(MessageSummary {
        uid: row.get(0)?,
        account: row.get(1)?,
        sender: row.get(2)?,
        recipient: row.get(3)?,
        subject: row.get(4)?,
        received_at: row.get::<_, i64>(5)? as u64,
        date_at: row.get::<_, Option<i64>>(6)?.map(|value| value as u64),
        sort_at: row.get::<_, i64>(7)? as u64,
        snippet: row.get(8)?,
        has_attachments: row.get(9)?,
        seen: row.get(10)?,
        flagged: row.get(11)?,
        answered: row.get(12)?,
        deleted: row.get(13)?,
        folder: row.get(14)?,
        folder_role: row.get(15)?,
        thread_id: row.get(16)?,
        thread_muted: row.get(17)?,
    })
}

fn decode_attachment_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MailAttachment> {
    Ok(MailAttachment {
        part_index: row.get(0)?,
        filename: row.get(1)?,
        mime_type: row.get(2)?,
        content_id: row.get(3)?,
        inline: row.get(4)?,
        size: row.get::<_, i64>(5)? as u64,
        stored: row.get(6)?,
        content: None,
    })
}

/// [`Store::read_attachment`] 的四种结果（ADR-0032 决策 3）。
#[derive(Debug)]
pub enum AttachmentLookup {
    /// `(account, folder, uid)` 解析不到可见消息。
    MessageMissing,
    /// 消息存在，但 `part_index` 不是它的附件。
    PartMissing,
    /// part 存在，字节未落库（超限或历史缓存）。元数据完整，`content` 为 `None`。
    NotStored(MailAttachment),
    /// 元数据与字节齐全。
    Stored(MailAttachment),
}

/// [`Store::read_attachment_chunk`] 的结果：通过 SQLite `substr()` 按块切片读取，避免每次分块加载完整 BLOB。
#[derive(Debug)]
pub enum AttachmentChunkLookup {
    MessageMissing,
    PartMissing,
    NotStored(MailAttachment),
    OffsetOutOfRange {
        total_bytes: u64,
    },
    Chunk {
        attachment: MailAttachment,
        bytes: Vec<u8>,
        total_bytes: u64,
    },
}

// —— 草稿的行编解码与附件引用（ADR-0034）——

/// `drafts` 的完整读取列。列序即 [`decode_draft_row`] 的下标。
const DRAFT_COLUMNS: &str = "d.id, d.account, d.from_address, d.to_addrs, d.cc_addrs, \
     d.bcc_addrs, d.subject, d.body, d.body_html, d.in_reply_to, d.reference_ids, d.version, \
     d.created_at, d.updated_at, d.send_state, d.sent_archive";

/// `drafts` 列表摘要读取列（Schema v13：跳过 `body`/`body_html` 大字段，直读预计算的 `d.snippet`）。
const DRAFT_SUMMARY_COLUMNS: &str = "d.id, d.account, d.from_address, d.to_addrs, \
     d.subject, d.snippet, d.version, d.created_at, d.updated_at";

/// 一次草稿写入的结果（ADR-0034 决策 3/5/6）。
#[derive(Debug)]
pub enum DraftWrite {
    /// 已提交。`update` 与 `delete` 返回的分别是更新后与被删掉的那一份。
    /// 装箱是因为一份草稿比其余全部变体大两个数量级，而写入路径本来就已经做过一次事务提交。
    Saved(Box<Draft>),
    NotFound,
    /// `base_version` 与当前值不符，什么都没写。
    Conflict {
        version: u64,
    },
    SendLocked,
    /// 该账户的草稿份数已到顶。
    LimitReached { limit: i64 },
    /// 第 `position` 条附件引用的 `(account, folder, uid)` 解析不到可见消息。
    AttachmentMessageMissing { position: usize },
    /// 消息在，但 `part_index` 不是它的附件。
    AttachmentPartMissing { position: usize },
    /// part 在，但字节未落库——引用它的草稿发不出去，不如现在就拒绝。
    AttachmentNotStored { position: usize },
}

/// 收件人列表存成 JSON 数组：显示名形式（`"Doe, John" <j@d.example>`）里本来就有逗号，
/// 用逗号当分隔符等于自埋一个「收件人被劈成两个」的 bug（ADR-0034 决策 2）。
fn encode_addresses(values: &[String]) -> String {
    serde_json::to_string(values).expect("字符串数组可序列化")
}

fn decode_addresses(index: usize, text: &str) -> rusqlite::Result<Vec<String>> {
    serde_json::from_str(text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("草稿收件人列不是 JSON 字符串数组: {error}"),
            )),
        )
    })
}

fn decode_draft_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Draft> {
    Ok(Draft {
        id: row.get(0)?,
        account: row.get(1)?,
        from: row.get(2)?,
        to: decode_addresses(3, &row.get::<_, String>(3)?)?,
        cc: decode_addresses(4, &row.get::<_, String>(4)?)?,
        bcc: decode_addresses(5, &row.get::<_, String>(5)?)?,
        subject: row.get(6)?,
        body: row.get(7)?,
        body_html: row.get(8)?,
        in_reply_to: row.get(9)?,
        references: row.get(10)?,
        attachments: Vec::new(),
        version: row.get::<_, i64>(11)? as u64,
        created_at: row.get::<_, i64>(12)? as u64,
        updated_at: row.get::<_, i64>(13)? as u64,
        send_state: row.get(14)?,
        sent_archive: row.get(15)?,
    })
}

fn decode_draft_summary_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DraftSummary> {
    Ok(DraftSummary {
        id: row.get(0)?,
        account: row.get(1)?,
        from: row.get(2)?,
        to: decode_addresses(3, &row.get::<_, String>(3)?)?,
        subject: row.get(4)?,
        snippet: row.get(5)?,
        version: row.get::<_, i64>(6)? as u64,
        created_at: row.get::<_, i64>(7)? as u64,
        updated_at: row.get::<_, i64>(8)? as u64,
        attachment_count: row.get::<_, i64>(9)? as u32,
    })
}

fn load_draft(conn: &Connection, id: &str) -> Result<Option<Draft>, rusqlite::Error> {
    conn.query_row(
        &format!("SELECT {DRAFT_COLUMNS} FROM drafts d WHERE d.id = ?1"),
        params![id],
        decode_draft_row,
    )
    .optional()
}

/// 读回附件引用。`stored` 是**现查的**：源邮件可能在草稿写完之后被删掉，
/// 让 UI 能提前把话说在前面，而不是等到发信才失败（ADR-0034 决策 6）。
fn read_draft_attachments(
    conn: &Connection,
    draft_id: &str,
) -> Result<Vec<DraftAttachmentRef>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT account, folder, uid, part_index, filename, mime_type,
                CASE WHEN upload_id IS NOT NULL AND content IS NOT NULL THEN length(content) ELSE size END,
                upload_id, content IS NOT NULL AND typeof(content)='blob' AND length(content)=size AND size<=?2
         FROM draft_attachments WHERE draft_id = ?1 ORDER BY position",
    )?;
    let rows = stmt.query_map(params![draft_id, crate::uploads::FILE_BYTES], |row| {
        Ok(DraftAttachmentRef {
            account: row.get(0)?,
            folder: row.get(1)?,
            uid: row.get(2)?,
            part_index: row.get(3)?,
            filename: row.get(4)?,
            mime_type: row.get(5)?,
            size: row.get::<_, i64>(6)? as u64,
            stored: row.get(8)?,
            upload_id: row.get(7)?,
        })
    })?;
    let mut refs = Vec::new();
    for row in rows {
        let mut reference: DraftAttachmentRef = row?;
        if reference.upload_id.is_some() {
            reference.stored &= crate::uploads::validate_metadata(
                &reference.filename, &reference.mime_type, reference.size,
            ).is_ok();
        } else {
            reference.stored = matches!(
                lookup_attachment(
                    conn,
                    &reference.account,
                    &reference.folder,
                    &reference.uid,
                    reference.part_index,
                    false,
                )?,
                AttachmentLookup::Stored(_)
            );
        }
        refs.push(reference);
    }
    Ok(refs)
}

/// 整体替换一份草稿的附件引用。每条都要**当场**在库里查到且字节已落库，
/// 否则整次写入被拒绝——存进一条读的时候才发现不存在的引用毫无意义。
#[allow(clippy::type_complexity)]
fn write_draft_attachments(
    conn: &Connection,
    draft_id: &str,
    draft_account: &str,
    inputs: Option<&[DraftAttachmentInput]>,
) -> Result<Result<Vec<DraftAttachmentRef>, DraftWrite>, rusqlite::Error> {
    let Some(inputs) = inputs else {
        return Ok(Ok(Vec::new()));
    };
    let mut uploaded = std::collections::HashMap::new();
    for (position, input) in inputs.iter().enumerate() {
        if let Some(id) = &input.upload_id {
            if input.account.is_some()
                || !input.folder.is_empty()
                || !input.uid.is_empty()
                || input.part_index != 0
            {
                return Ok(Err(DraftWrite::AttachmentPartMissing { position }));
            }
            if let Some(row) = uploads::load_file(conn, draft_id, id)? {
                uploaded.insert(id.clone(), row);
            }
        }
    }
    conn.execute(
        "DELETE FROM draft_attachments WHERE draft_id = ?1",
        params![draft_id],
    )?;
    let mut refs = Vec::with_capacity(inputs.len());
    for (position, input) in inputs.iter().enumerate() {
        if let Some(id) = &input.upload_id {
            let Some(file) = uploaded.remove(id) else {
                return Ok(Err(DraftWrite::AttachmentPartMissing { position }));
            };
            uploads::insert_file(conn, draft_id, draft_account, position, id, &file)?;
            refs.push(file.reference(draft_account, id));
            continue;
        }
        let account = input.account.as_deref().unwrap_or(draft_account);
        let found = lookup_attachment(
            conn,
            account,
            &input.folder,
            &input.uid,
            input.part_index,
            false,
        )?;
        let attachment = match found {
            AttachmentLookup::Stored(attachment) => attachment,
            AttachmentLookup::MessageMissing => {
                return Ok(Err(DraftWrite::AttachmentMessageMissing { position }))
            }
            AttachmentLookup::PartMissing => {
                return Ok(Err(DraftWrite::AttachmentPartMissing { position }))
            }
            AttachmentLookup::NotStored(_) => {
                return Ok(Err(DraftWrite::AttachmentNotStored { position }))
            }
        };
        conn.execute(
            "INSERT INTO draft_attachments
                 (draft_id, position, account, folder, uid, part_index, filename, mime_type, size)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                draft_id,
                position as i64,
                account,
                input.folder,
                input.uid,
                input.part_index,
                attachment.filename,
                attachment.mime_type,
                attachment.size as i64,
            ],
        )?;
        refs.push(DraftAttachmentRef {
            upload_id: None,
            account: account.to_owned(),
            folder: input.folder.clone(),
            uid: input.uid.clone(),
            part_index: input.part_index,
            filename: attachment.filename,
            mime_type: attachment.mime_type,
            size: attachment.size,
            stored: true,
        });
    }
    Ok(Ok(refs))
}

/// 预解析后的文件夹过滤结果，避免在 `messages` 热查询中按文件夹名/角色 `LEFT JOIN folders`。
pub(super) enum FolderFilter {
    Any,
    Empty,
    One(i64),
    Many(Vec<i64>),
    Exclude(Vec<i64>),
}

pub(super) fn resolve_folder_ids(
    conn: &Connection,
    account: Option<&str>,
    folder: Option<&str>,
    role: Option<&str>,
) -> rusqlite::Result<FolderFilter> {
    if folder.is_none() && role.is_none() {
        return Ok(FolderFilter::Any);
    }
    let ids: Vec<i64> = match (account, folder, role) {
        (Some(acc), Some(name), None) => conn
            .prepare_cached("SELECT id FROM folders WHERE account = ?1 AND name = ?2")?
            .query_row(params![acc, name], |row| row.get::<_, i64>(0))
            .optional()?
            .into_iter()
            .collect(),
        (Some(acc), Some(name), Some(role)) => conn
            .prepare_cached(
                "SELECT id FROM folders WHERE account = ?1 AND name = ?2 AND role = ?3",
            )?
            .query_row(params![acc, name, role], |row| row.get::<_, i64>(0))
            .optional()?
            .into_iter()
            .collect(),
        (None, Some(name), None) => conn
            .prepare_cached("SELECT id FROM folders WHERE name = ?1")?
            .query_map(params![name], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<_>>()?,
        (None, Some(name), Some(role)) => conn
            .prepare_cached("SELECT id FROM folders WHERE name = ?1 AND role = ?2")?
            .query_map(params![name, role], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<_>>()?,
        (Some(acc), None, Some(role)) => conn
            .prepare_cached("SELECT id FROM folders WHERE account = ?1 AND role = ?2")?
            .query_map(params![acc, role], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<_>>()?,
        (None, None, Some(role)) => conn
            .prepare_cached("SELECT id FROM folders WHERE role = ?1")?
            .query_map(params![role], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<_>>()?,
        (_, None, None) => unreachable!("checked above"),
    };
    Ok(match ids.len() {
        0 => FolderFilter::Empty,
        1 => FolderFilter::One(ids[0]),
        _ => FolderFilter::Many(ids),
    })
}

pub(super) fn push_folder_filter_clauses(
    folder_filter: &FolderFilter,
    clauses: &mut Vec<String>,
    values: &mut Vec<rusqlite::types::Value>,
) {
    match folder_filter {
        FolderFilter::Any | FolderFilter::Empty => {}
        FolderFilter::One(id) => {
            values.push((*id).into());
            clauses.push(format!("m.folder_id = ?{}", values.len()));
        }
        FolderFilter::Many(ids) => {
            let mut placeholders = Vec::with_capacity(ids.len());
            for id in ids {
                values.push((*id).into());
                placeholders.push(format!("?{}", values.len()));
            }
            clauses.push(format!("m.folder_id IN ({})", placeholders.join(", ")));
        }
        FolderFilter::Exclude(ids) => match ids.as_slice() {
            [] => {}
            [single] => {
                values.push((*single).into());
                clauses.push(format!("m.folder_id != ?{}", values.len()));
            }
            many => {
                let mut placeholders = Vec::with_capacity(many.len());
                for id in many {
                    values.push((*id).into());
                    placeholders.push(format!("?{}", values.len()));
                }
                clauses.push(format!("m.folder_id NOT IN ({})", placeholders.join(", ")));
            }
        },
    }
}

struct DecodedMessageDetail {
    row_id: i64,
    message: MailMessage,
    unsubscribe_target: Option<UnsubscribeTarget>,
    has_any_attachment: bool,
}

fn decode_message_detail_row(
    row: &rusqlite::Row<'_>,
    folder_name: &str,
    folder_role: &str,
) -> rusqlite::Result<DecodedMessageDetail> {
    let row_id: i64 = row.get(0)?;
    let thread_muted: bool = row.get(24)?;
    let unsub_https: String = row.get(25)?;
    let unsub_mailto: String = row.get(26)?;
    let unsub_one_click: bool = row.get(27)?;
    let unsub_row_id: Option<i64> = row.get(28)?;
    let unsub_at = row
        .get::<_, Option<i64>>(29)?
        .and_then(|v| u64::try_from(v).ok());
    let has_any_attachment: bool = row.get(30)?;
    let unsubscribe_target = unsub_row_id.map(|message_id| UnsubscribeTarget {
        message_id,
        https_url: unsub_https.clone(),
        mailto_uri: unsub_mailto.clone(),
        one_click: unsub_one_click,
        unsubscribed_at: unsub_at,
    });
    let unsubscribe = (!unsub_https.is_empty() || !unsub_mailto.is_empty()).then_some(
        mime::UnsubscribeMeta {
            https_url: unsub_https,
            mailto_uri: unsub_mailto,
            one_click: unsub_one_click,
        },
    );
    let message = MailMessage {
        uid: row.get(1)?,
        account: row.get(2)?,
        sender: row.get(3)?,
        recipient: row.get(4)?,
        subject: row.get(5)?,
        body: row.get(6)?,
        received_at: row.get::<_, i64>(7)? as u64,
        message_id: row.get(8)?,
        in_reply_to: row.get(9)?,
        references: row.get(10)?,
        cc: row.get(11)?,
        bcc: row.get(12)?,
        reply_to: row.get(13)?,
        date_at: row.get::<_, Option<i64>>(14)?.map(|value| value as u64),
        sort_at: row.get::<_, i64>(15)? as u64,
        snippet: row.get(16)?,
        has_attachments: row.get(17)?,
        seen: row.get(18)?,
        flagged: row.get(19)?,
        answered: row.get(20)?,
        deleted: row.get(21)?,
        folder: folder_name.to_owned(),
        folder_role: folder_role.to_owned(),
        thread_id: row.get(22)?,
        body_html: row.get(23)?,
        attachments: Vec::new(),
        unsubscribe,
        thread_muted,
        declutter_silent: false,
    };
    Ok(DecodedMessageDetail {
        row_id,
        message,
        unsubscribe_target,
        has_any_attachment,
    })
}

fn get_message_detail_on_conn(
    conn: &Connection,
    account: &str,
    folder: Option<&str>,
    uid: &str,
    load_sender_unsub_history: bool,
) -> Result<Option<MessageDetail>, rusqlite::Error> {
    let found = if let Some(folder) = folder {
        let Some((folder_id, folder_name, folder_role)) =
            lookup_folder_meta(conn, account, folder)?
        else {
            return Ok(None);
        };
        let mut stmt = conn.prepare_cached(MESSAGE_DETAIL_BY_FOLDER_ID_SQL)?;
        stmt.query_row(params![account, folder_id, uid], |row| {
            decode_message_detail_row(row, &folder_name, &folder_role)
        })
        .optional()?
        .map(|decoded| (folder_id, decoded))
    } else {
        let folders: Vec<(i64, String, String)> = {
            let mut stmt = conn.prepare_cached(
                "SELECT id, name, role FROM folders WHERE account = ?1
                 ORDER BY (role = 'inbox') DESC, id ASC",
            )?;
            let rows = stmt.query_map(params![account], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let mut detail_stmt = conn.prepare_cached(MESSAGE_DETAIL_BY_FOLDER_ID_SQL)?;
        let mut best: Option<(bool, i64, DecodedMessageDetail)> = None;
        for (folder_id, folder_name, folder_role) in &folders {
            let is_inbox = folder_role == "inbox";
            if best
                .as_ref()
                .is_some_and(|(best_inbox, _, _)| *best_inbox && !is_inbox)
            {
                break;
            }
            if let Some(decoded) = detail_stmt
                .query_row(params![account, *folder_id, uid], |row| {
                    decode_message_detail_row(row, folder_name, folder_role)
                })
                .optional()?
            {
                let replace = match &best {
                    None => true,
                    Some((best_inbox, _, best_decoded)) => {
                        (is_inbox && !*best_inbox)
                            || (is_inbox == *best_inbox && decoded.row_id < best_decoded.row_id)
                    }
                };
                if replace {
                    best = Some((is_inbox, *folder_id, decoded));
                }
            }
        }
        best.map(|(_, folder_id, decoded)| (folder_id, decoded))
    };

    let Some((folder_id, mut decoded)) = found else {
        return Ok(None);
    };
    if decoded.has_any_attachment {
        decoded.message.attachments = list_attachments_by_folder_id(conn, account, folder_id, uid)?;
    }
    let sender_unsubscribed_at = if load_sender_unsub_history && decoded.unsubscribe_target.is_some()
    {
        let sender_norm = crate::unsubscribe::normalized_sender_addr(&decoded.message.sender);
        if sender_norm.is_empty() {
            None
        } else {
            conn.prepare_cached(
                "SELECT unsubscribed_at FROM unsubscribe_history
                 WHERE account = ?1 AND sender_addr = ?2",
            )?
            .query_row(params![account, sender_norm], |row| {
                Ok(row.get::<_, i64>(0)?.max(0) as u64)
            })
            .optional()?
        }
    } else {
        None
    };
    Ok(Some(MessageDetail {
        message: decoded.message,
        unsubscribe_target: decoded.unsubscribe_target,
        sender_unsubscribed_at,
    }))
}

fn insert_op(
    conn: &Connection,
    account: &str,
    folder_id: i64,
    uid: &str,
    kind: OpKind,
    payload: &str,
    now: u64,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "INSERT INTO pending_ops
           (account, folder_id, uid, kind, payload, state, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?6)",
        params![account, folder_id, uid, kind.as_str(), payload, now as i64],
    )?;
    Ok(())
}

fn decode_pending_op_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PendingOp> {
    let kind_value = row.get::<_, String>(5)?;
    let kind = OpKind::parse(&kind_value).ok_or_else(|| {
        invalid_address_column(5, Type::Text, format!("未知 op kind: {kind_value}"))
    })?;
    let state_value = row.get::<_, String>(7)?;
    let state = OpState::parse(&state_value).ok_or_else(|| {
        invalid_address_column(7, Type::Text, format!("未知 op state: {state_value}"))
    })?;
    Ok(PendingOp {
        id: row.get(0)?,
        account: row.get(1)?,
        folder_id: row.get(2)?,
        folder: row.get(3)?,
        uid: row.get(4)?,
        kind,
        payload: row.get(6)?,
        state,
        attempts: row.get(8)?,
        created_at: row.get::<_, i64>(9)? as u64,
        updated_at: row.get::<_, i64>(10)? as u64,
        detail: row.get(11)?,
    })
}

const PENDING_OP_COLUMNS: &str = "o.id, o.account, o.folder_id, COALESCE(f.name, ''), o.uid, \
     o.kind, o.payload, o.state, o.attempts, o.created_at, o.updated_at, o.detail";

const PENDING_OP_FROM: &str = "FROM pending_ops o LEFT JOIN folders f ON f.id = o.folder_id";

/// 空 `folder` 视为账户的 `INBOX`：v4 之前只有一个信箱，委托 provider 也只有一个
/// （ADR-0026 决策 2）。
fn normalized_folder(folder: &str) -> &str {
    if folder.is_empty() {
        "INBOX"
    } else {
        folder
    }
}

/// 按四元组解析一个 part（ADR-0032 决策 2/3）。`with_bytes = false` 时只取元数据——
/// 草稿的附件引用只需要知道「还在不在」，不需要把字节读进内存（ADR-0034 决策 6）。
///
/// `Store::read_attachment` 与草稿写入共用这一段：两处对「拿不到」的判定必须一致，
/// 否则草稿里会存进一条读的时候才发现不存在的引用。
fn lookup_attachment(
    conn: &Connection,
    account: &str,
    folder: &str,
    uid: &str,
    part_index: u32,
    with_bytes: bool,
) -> Result<AttachmentLookup, rusqlite::Error> {
    let Some(folder_id) = lookup_folder(conn, account, folder)? else {
        return Ok(AttachmentLookup::MessageMissing);
    };
    let visible: Option<i64> = conn
        .prepare_cached(
            "SELECT id FROM messages
             WHERE account = ?1 AND folder_id = ?2 AND uid = ?3 AND pending_removal = 0",
        )?
        .query_row(params![account, folder_id, uid], |row| row.get(0))
        .optional()?;
    if visible.is_none() {
        return Ok(AttachmentLookup::MessageMissing);
    }
    if with_bytes {
        let mut stmt = conn.prepare_cached(
            "SELECT part_index, filename, mime_type, content_id, inline, size,
                    content IS NOT NULL, content
             FROM attachments
             WHERE account = ?1 AND folder_id = ?2 AND uid = ?3 AND part_index = ?4",
        )?;
        let mut rows = stmt.query(params![account, folder_id, uid, part_index])?;
        let Some(row) = rows.next()? else {
            return Ok(AttachmentLookup::PartMissing);
        };
        let mut attachment = decode_attachment_row(row)?;
        if !attachment.stored {
            return Ok(AttachmentLookup::NotStored(attachment));
        }
        attachment.content = row.get(7)?;
        Ok(AttachmentLookup::Stored(attachment))
    } else {
        let mut stmt = conn.prepare_cached(
            "SELECT part_index, filename, mime_type, content_id, inline, size,
                    content IS NOT NULL
             FROM attachments
             WHERE account = ?1 AND folder_id = ?2 AND uid = ?3 AND part_index = ?4",
        )?;
        let mut rows = stmt.query(params![account, folder_id, uid, part_index])?;
        let Some(row) = rows.next()? else {
            return Ok(AttachmentLookup::PartMissing);
        };
        let attachment = decode_attachment_row(row)?;
        if !attachment.stored {
            return Ok(AttachmentLookup::NotStored(attachment));
        }
        Ok(AttachmentLookup::Stored(attachment))
    }
}

fn lookup_attachment_chunk(
    conn: &Connection,
    account: &str,
    folder: &str,
    uid: &str,
    part_index: u32,
    offset: u64,
    length: u64,
) -> Result<AttachmentChunkLookup, rusqlite::Error> {
    let Some(folder_id) = lookup_folder(conn, account, folder)? else {
        return Ok(AttachmentChunkLookup::MessageMissing);
    };
    let visible: Option<i64> = conn
        .prepare_cached(
            "SELECT id FROM messages
             WHERE account = ?1 AND folder_id = ?2 AND uid = ?3 AND pending_removal = 0",
        )?
        .query_row(params![account, folder_id, uid], |row| row.get(0))
        .optional()?;
    if visible.is_none() {
        return Ok(AttachmentChunkLookup::MessageMissing);
    }
    // `substr(blob, offset + 1, length)` 在 SQLite 侧切片（1-based），避免每次分块加载整块 BLOB。
    let offset_i64 = i64::try_from(offset).unwrap_or(i64::MAX);
    let start_1based = offset_i64.saturating_add(1);
    let length_i64 = i64::try_from(length).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare_cached(
        "SELECT part_index, filename, mime_type, content_id, inline, size,
                content IS NOT NULL,
                COALESCE(length(content), 0),
                CASE
                    WHEN content IS NOT NULL AND ?5 <= length(content)
                    THEN substr(content, ?6, ?7)
                    ELSE NULL
                END
         FROM attachments
         WHERE account = ?1 AND folder_id = ?2 AND uid = ?3 AND part_index = ?4",
    )?;
    let mut rows = stmt.query(params![
        account,
        folder_id,
        uid,
        part_index,
        offset_i64,
        start_1based,
        length_i64,
    ])?;
    let Some(row) = rows.next()? else {
        return Ok(AttachmentChunkLookup::PartMissing);
    };
    let attachment = decode_attachment_row(row)?;
    if !attachment.stored {
        return Ok(AttachmentChunkLookup::NotStored(attachment));
    }
    let total_bytes = row.get::<_, i64>(7)?.max(0) as u64;
    if offset > total_bytes {
        return Ok(AttachmentChunkLookup::OffsetOutOfRange { total_bytes });
    }
    let bytes: Vec<u8> = row.get::<_, Option<Vec<u8>>>(8)?.unwrap_or_default();
    Ok(AttachmentChunkLookup::Chunk {
        attachment,
        bytes,
        total_bytes,
    })
}

fn lookup_folder(
    conn: &Connection,
    account: &str,
    folder: &str,
) -> Result<Option<i64>, rusqlite::Error> {
    conn.prepare_cached("SELECT id FROM folders WHERE account = ?1 AND name = ?2")?
        .query_row(params![account, normalized_folder(folder)], |row| {
            row.get::<_, i64>(0)
        })
        .optional()
}

fn lookup_folder_meta(
    conn: &Connection,
    account: &str,
    folder: &str,
) -> Result<Option<(i64, String, String)>, rusqlite::Error> {
    conn.prepare_cached("SELECT id, name, role FROM folders WHERE account = ?1 AND name = ?2")?
        .query_row(params![account, normalized_folder(folder)], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .optional()
}

fn list_attachments_by_folder_id(
    conn: &Connection,
    account: &str,
    folder_id: i64,
    uid: &str,
) -> Result<Vec<MailAttachment>, rusqlite::Error> {
    let mut stmt = conn.prepare_cached(
        "SELECT part_index, filename, mime_type, content_id, inline, size, content IS NOT NULL
         FROM attachments
         WHERE account = ?1 AND folder_id = ?2 AND uid = ?3
         ORDER BY part_index",
    )?;
    let rows = stmt.query_map(params![account, folder_id, uid], decode_attachment_row)?;
    rows.collect()
}

/// 取回或创建文件夹行。落库路径不能因为「LIST 还没跑过」就丢消息；
/// 隐式创建时 role 只按名字判定，`LIST` 之后会被 `upsert_folder` 用服务器的明示声明纠正。
fn resolve_folder(
    conn: &Connection,
    account: &str,
    folder: &str,
) -> Result<i64, rusqlite::Error> {
    let name = normalized_folder(folder);
    if let Some(id) = lookup_folder(conn, account, name)? {
        return Ok(id);
    }
    let display_name = crate::folders::decode_modified_utf7(name);
    let role = crate::folders::resolve_role(&[], name, &display_name, None);
    conn.execute(
        "INSERT OR IGNORE INTO folders (account, name, role, display_name)
         VALUES (?1, ?2, ?3, ?4)",
        params![account, name, FolderRole::to_column(role), display_name],
    )?;
    lookup_folder(conn, account, name)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
}

/// 把一封消息写进 FTS5 索引（ADR-0029 决策 2、3）。
///
/// 先删后插，因此重复调用幂等——回填与实时落库都可能落到同一行上。
/// 写进去的不是原文而是**分析结果**：表意文字已逐字切开，任何路径都不会把它当正文读出来。
fn index_message(conn: &Connection, row_id: i64, msg: &MailMessage) -> Result<(), rusqlite::Error> {
    let recipients = if msg.cc.is_empty() {
        msg.recipient.clone()
    } else {
        format!("{} {}", msg.recipient, msg.cc)
    };
    conn.prepare_cached("DELETE FROM messages_fts WHERE rowid = ?1")?
        .execute(params![row_id])?;
    conn.prepare_cached(
        "INSERT INTO messages_fts (rowid, subject, sender, recipients, body)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![
        row_id,
        segment(&msg.subject),
        segment(&msg.sender),
        segment(&recipients),
        segment(&msg.body),
    ])?;
    Ok(())
}

/// 把一封消息并进线程图，返回它的 `thread_id`（ADR-0029 决策 7）。
///
/// 边包含**尚未见过的** id，所以到达顺序无关：先到的回复留下指向未来父信的边，
/// 父信后到时用自己的 `Message-ID` 就能查到它。回填与实时落库因此可以并发进行。
fn assign_thread(
    conn: &Connection,
    account: &str,
    row_id: i64,
    msg: &MailMessage,
) -> Result<i64, rusqlite::Error> {
    let refs = thread_ref_ids(&msg.message_id, &msg.in_reply_to, &msg.references);
    assign_thread_with_refs(conn, account, row_id, &refs)
}

fn assign_thread_with_refs(
    conn: &Connection,
    account: &str,
    row_id: i64,
    refs: &[String],
) -> Result<i64, rusqlite::Error> {
    let mut threads: Vec<i64> = Vec::new();
    if !refs.is_empty() {
        let mut stmt = conn.prepare_cached(
            "SELECT DISTINCT m.thread_id FROM thread_refs r
             JOIN messages m ON m.id = r.message_row_id
             WHERE r.account = ?1 AND r.ref_id = ?2 AND m.thread_id != 0 AND m.id != ?3",
        )?;
        for id in refs {
            let rows = stmt.query_map(params![account, id, row_id], |row| row.get::<_, i64>(0))?;
            for thread in rows {
                let thread = thread?;
                if !threads.contains(&thread) {
                    threads.push(thread);
                }
            }
        }
    }
    // 没有任何关联 → 用自己的行 id 开一条新线程（天然唯一，不需要额外计数器）。
    let thread_id = threads.iter().copied().min().unwrap_or(row_id);
    if !threads.is_empty() {
        let mut merge_stmt = conn.prepare_cached(
            "UPDATE messages SET thread_id = ?1 WHERE account = ?2 AND thread_id = ?3",
        )?;
        for other in threads.iter().copied().filter(|value| *value != thread_id) {
            merge_stmt.execute(params![thread_id, account, other])?;
        }
    }
    conn.prepare_cached("UPDATE messages SET thread_id = ?1 WHERE id = ?2")?
        .execute(params![thread_id, row_id])?;
    if !refs.is_empty() {
        let mut ref_stmt = conn.prepare_cached(
            "INSERT OR IGNORE INTO thread_refs (account, ref_id, message_row_id)
             VALUES (?1, ?2, ?3)",
        )?;
        for id in refs {
            ref_stmt.execute(params![account, id, row_id])?;
        }
    }
    Ok(thread_id)
}

/// 在既有 IMMEDIATE 事务内写入单条消息元数据、`message_bodies`、FTS5、线程、静音传播、退订元数据与附件。
fn insert_message_in_tx(
    tx: &Connection,
    folder_id: i64,
    msg: &MailMessage,
) -> Result<InsertOutcome, rusqlite::Error> {
    let sort_at = mime::sort_key(msg.date_at, msg.received_at);
    let inserted = tx
        .prepare_cached(
            "INSERT OR IGNORE INTO messages
               (folder_id, sort_at, received_at, date_at, seen, flagged, answered, deleted,
                has_attachments, pending_removal, thread_id, flags_local_at,
                account, uid, sender, recipient, subject, snippet,
                message_id, in_reply_to, reference_ids, cc, bcc, reply_to)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                     ?9, 0, 0, NULL,
                     ?10, ?11, ?12, ?13, ?14, ?15,
                     ?16, ?17, ?18, ?19, ?20, ?21)",
        )?
        .execute(params![
            folder_id,
            sort_at as i64,
            msg.received_at as i64,
            msg.date_at.map(|value| value as i64),
            msg.seen,
            msg.flagged,
            msg.answered,
            msg.deleted,
            msg.has_attachments,
            msg.account,
            msg.uid,
            msg.sender,
            msg.recipient,
            msg.subject,
            msg.snippet,
            msg.message_id,
            msg.in_reply_to,
            msg.references,
            msg.cc,
            msg.bcc,
            msg.reply_to,
        ])?;
    if inserted == 0 {
        return Ok(InsertOutcome {
            inserted: false,
            row_id: 0,
            folder_id,
            thread_id: 0,
            thread_muted: false,
        });
    }

    let row_id = tx.last_insert_rowid();
    tx.prepare_cached(
        "INSERT INTO message_bodies (message_id, body, body_html)
         VALUES (?1, ?2, ?3)",
    )?
    .execute(params![row_id, msg.body, msg.body_html])?;
    let cached_contacts =
        crate::contacts::encode_message_contacts(&msg.sender, &msg.recipient, &msg.cc);
    tx.prepare_cached(
        "INSERT INTO message_contacts (message_row_id, entries)
         VALUES (?1, ?2)",
    )?
    .execute(params![row_id, cached_contacts])?;
    index_message(tx, row_id, msg)?;
    let refs = thread_ref_ids(&msg.message_id, &msg.in_reply_to, &msg.references);
    let thread_id = assign_thread_with_refs(tx, &msg.account, row_id, &refs)?;

    let mut matched_muted_at: Option<i64> = None;
    if !refs.is_empty() {
        let mut mute_stmt = tx.prepare_cached(
            "SELECT muted_at FROM muted_thread_refs WHERE account = ?1 AND ref_id = ?2 LIMIT 1",
        )?;
        for ref_id in &refs {
            if let Some(at) = mute_stmt
                .query_row(params![msg.account, ref_id], |row| row.get::<_, i64>(0))
                .optional()?
            {
                matched_muted_at = Some(at);
                break;
            }
        }
    }
    let thread_muted = matched_muted_at.is_some();
    if let Some(muted_at) = matched_muted_at {
        // 命中静音线程时，将本消息的全部引用（含自身 Message-ID）同步写入 `muted_thread_refs`，
        // 确保后续仅引用本消息 `In-Reply-To` 的回复及乱序桥接合并后的兄弟回复均保持静音。
        let mut propagate_stmt = tx.prepare_cached(
            "INSERT OR IGNORE INTO muted_thread_refs (account, ref_id, muted_at)
             VALUES (?1, ?2, ?3)",
        )?;
        let safe_muted_at = muted_at.max(0);
        for ref_id in &refs {
            propagate_stmt.execute(params![msg.account, ref_id, safe_muted_at])?;
        }
    }

    if let Some(unsub) = msg.unsubscribe.as_ref().filter(|u| !u.is_empty()) {
        tx.prepare_cached(
            "INSERT OR REPLACE INTO message_unsubscribe
               (message_id, https_url, mailto_uri, one_click)
             VALUES (?1, ?2, ?3, ?4)",
        )?
        .execute(params![
            row_id,
            unsub.https_url,
            unsub.mailto_uri,
            i64::from(unsub.one_click),
        ])?;
    }

    if !msg.attachments.is_empty() {
        let mut att_stmt = tx.prepare_cached(
            "INSERT OR IGNORE INTO attachments
               (account, folder_id, uid, part_index, filename, mime_type, content_id,
                inline, size, content)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        for attachment in &msg.attachments {
            att_stmt.execute(params![
                msg.account,
                folder_id,
                msg.uid,
                attachment.part_index,
                attachment.filename,
                attachment.mime_type,
                attachment.content_id,
                attachment.inline,
                attachment.size as i64,
                attachment.content,
            ])?;
        }
    }

    Ok(InsertOutcome {
        inserted: true,
        row_id,
        folder_id,
        thread_id,
        thread_muted,
    })
}

/// 一次本地检索的全部维度（ADR-0029 决策 4、5）。
#[derive(Clone, Debug, Default)]
pub struct SearchQuery {
    /// 用户原文。内核自己切词并构造 `MATCH`，绝不透传给 FTS5。
    pub text: String,
    pub account: Option<String>,
    pub folder: Option<String>,
    /// 发件人子串（大小写不敏感）。
    pub sender: Option<String>,
    /// 收件人（`recipient` 或 `cc`）子串（大小写不敏感）。
    pub recipient: Option<String>,
    /// 主题子串（大小写不敏感）。
    pub subject: Option<String>,
    /// 时间范围按 `sort_at` —— 与列表显示的时间是同一个。
    pub since: Option<u64>,
    pub until: Option<u64>,
    pub has_attachments: Option<bool>,
    pub seen: Option<bool>,
    pub flagged: Option<bool>,
    pub limit: usize,
    pub offset: usize,
}

/// 检索索引的进度（ADR-0029 决策 9）。回填期间结果是部分的，这是事实，所以它可查询。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexProgress {
    /// 还没进索引的历史消息条数。
    pub pending: i64,
    pub done: bool,
}

/// 组装检索的 `JOIN` / `WHERE` / 绑定参数（已预解析 `folder_id`，保留精确 `instr(lower(...))` 子串语义）。
fn search_clauses(
    query: &SearchQuery,
    folder_filter: &FolderFilter,
) -> (&'static str, String, Vec<rusqlite::types::Value>) {
    use rusqlite::types::Value;
    let mut params: Vec<Value> = Vec::new();
    let mut clauses: Vec<String> = vec![VISIBLE.to_string()];
    let mut join = "";
    if let Some(expression) = build_match_expression(&query.text) {
        params.push(Value::Text(expression));
        join = " JOIN messages_fts ON messages_fts.rowid = m.id";
        clauses.push(format!("messages_fts MATCH ?{}", params.len()));
    }
    if let Some(account) = &query.account {
        params.push(Value::Text(account.clone()));
        clauses.push(format!("m.account = ?{}", params.len()));
    }
    push_folder_filter_clauses(folder_filter, &mut clauses, &mut params);
    if let Some(sender) = query.sender.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        params.push(Value::Text(sender.to_string()));
        clauses.push(format!("instr(lower(m.sender), lower(?{})) > 0", params.len()));
    }
    if let Some(recipient) = query
        .recipient
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        params.push(Value::Text(recipient.to_string()));
        let idx = params.len();
        clauses.push(format!(
            "((instr(lower(m.recipient), lower(?{idx})) > 0) OR (instr(lower(m.cc), lower(?{idx})) > 0))"
        ));
    }
    if let Some(subject) = query
        .subject
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        params.push(Value::Text(subject.to_string()));
        clauses.push(format!("instr(lower(m.subject), lower(?{})) > 0", params.len()));
    }
    if let Some(since) = query.since {
        params.push(Value::Integer(i64::try_from(since).unwrap_or(i64::MAX)));
        clauses.push(format!("m.sort_at >= ?{}", params.len()));
    }
    if let Some(until) = query.until {
        params.push(Value::Integer(i64::try_from(until).unwrap_or(i64::MAX)));
        clauses.push(format!("m.sort_at <= ?{}", params.len()));
    }
    // 布尔列使用 SQL 字面量 `1`/`0` 而非 `?N` 绑定参数，使 SQLite 能命中部分覆盖索引
    // `WHERE pending_removal = 0 AND flagged = 1` / `has_attachments = 1`。
    for (column, value) in [
        ("has_attachments", query.has_attachments),
        ("seen", query.seen),
        ("flagged", query.flagged),
    ] {
        if let Some(value) = value {
            clauses.push(format!("m.{column} = {}", i32::from(value)));
        }
    }
    (join, format!("WHERE {}", clauses.join(" AND ")), params)
}

fn read_index_state(conn: &Connection) -> Result<(i64, bool), rusqlite::Error> {
    conn.query_row(
        "SELECT cursor, done FROM index_state WHERE name = 'search'",
        [],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?)),
    )
    .optional()
    // 行缺失按「无待办」处理：索引不完整只影响搜索结果，不该挡住整库读取。
    .map(|value| value.unwrap_or((0, true)))
}

fn read_index_progress(conn: &Connection) -> Result<IndexProgress, rusqlite::Error> {
    let (cursor, done) = read_index_state(conn)?;
    if done {
        return Ok(IndexProgress { pending: 0, done: true });
    }
    let pending: i64 = conn.query_row(
        "SELECT COUNT(*) FROM messages WHERE id <= ?1",
        params![cursor],
        |row| row.get(0),
    )?;
    Ok(IndexProgress { pending, done: false })
}

fn decode_folder_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FolderRecord> {
    let role_value = row.get::<_, String>(4)?;
    Ok(FolderRecord {
        id: row.get(0)?,
        account: row.get(1)?,
        name: row.get(2)?,
        display_name: row.get(3)?,
        // 未知 role 字符串按「无角色」处理而不是报错：role 只影响图标与同步归类，
        // 让一个新版本写入的角色名挡住整库读取不值得。
        role: FolderRole::parse(&role_value),
        uid_validity: row.get::<_, Option<i64>>(5)?.map(|value| value as u32),
        last_seen_uid: row.get::<_, Option<i64>>(6)?.map(|value| value as u32),
        synced_at: row.get::<_, Option<i64>>(7)?.map(|value| value as u64),
        present: row.get(8)?,
    })
}

const FOLDER_COLUMNS: &str =
    "id, account, name, display_name, role, uid_validity, last_seen_uid, synced_at, present";

impl Service for Store {
    fn name(&self) -> &'static str {
        "store"
    }
}

impl Store {
    pub fn open(path: &str) -> Result<Store, StoreOpenError> {
        Self::open_with_space_probe(path, &migrations::available_disk_space)
    }

    /// 测试注入磁盘剩余空间探测器的入口（用于验证 v11 迁移磁盘不足快失败）。
    #[doc(hidden)]
    pub fn open_with_available_space_probe(
        path: &str,
        probe: fn(&std::path::Path) -> std::io::Result<u64>,
    ) -> Result<Store, StoreOpenError> {
        Self::open_with_space_probe(path, &probe)
    }

    fn open_with_space_probe(
        path: &str,
        space_probe: &dyn Fn(&std::path::Path) -> std::io::Result<u64>,
    ) -> Result<Store, StoreOpenError> {
        let (mut conn, database_lock, db_path) = if path.is_empty() {
            (Connection::open_in_memory()?, None, String::new())
        } else {
            let lock = DatabaseLock::acquire(std::path::Path::new(path))?;
            #[cfg(unix)]
            lock::secure_unix_database_file(lock.database_path())?;
            let db_path = lock.database_path().to_string_lossy().into_owned();
            let connection = Connection::open(lock.database_path())?;
            (connection, Some(lock), db_path)
        };
        let disk_path = database_lock
            .as_ref()
            .map(|lock| lock.database_path());
        migrations::prepare_with_space_probe(&mut conn, disk_path, space_probe)?;
        conn.set_prepared_statement_cache_capacity(PREPARED_STMT_CACHE_CAPACITY);
        if database_lock.is_some() {
            // 内存库的页就是数据本身，不能收紧页缓存；只对文件库生效。
            // 写连接 256 KiB + 主读连接 RO#1 512 KiB + 懒加载副读连接 RO#2 256 KiB = 严格 1,024 KiB 总缓存预算。
            migrations::apply_writer_pragmas(&conn, WRITER_CACHE_KIB);
        }
        // ADR-0036：崩溃中断的 `sending` 草稿必须在返回前同步降级为 `unknown`，防止重复投递；
        // 先走只读 `EXISTS` 快检，稳态（0 条 `sending`）零写事务、零 WAL 写。
        let has_sending_drafts: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM drafts WHERE send_state = 'sending')",
            [],
            |row| row.get(0),
        )?;
        if has_sending_drafts {
            conn.execute(
                "UPDATE drafts SET send_state='unknown', version=version+1 WHERE send_state='sending'",
                [],
            )?;
        }
        let readers = database_lock
            .as_ref()
            .map(|lock| ReadPool::new(lock.database_path()));
        Ok(Store {
            instance_id: NEXT_STORE_ID.fetch_add(1, Ordering::Relaxed),
            readers,
            conn: Mutex::new(conn),
            uploads: Arc::new(Mutex::new(uploads::UploadRegistry::default())),
            search_backfill_wake: Arc::new(tokio::sync::Notify::new()),
            startup_optimize_done: AtomicBool::new(false),
            #[cfg(test)]
            shrink_memory_calls: AtomicU64::new(0),
            #[cfg(test)]
            storage_metrics_calls: AtomicU64::new(0),
            #[cfg(test)]
            insert_message_calls: AtomicU64::new(0),
            #[cfg(test)]
            read_checkout_hook: Mutex::new(None),
            _database_lock: database_lock,
            db_path,
        })
    }

    fn finish_startup_optimize(&self, updated: bool) {
        if updated {
            if let Some(readers) = &self.readers {
                readers.invalidate_stats();
            }
            // ANALYZE 写入 `sqlite_stat1` 后立刻归还页缓存、截断 WAL 并释放未用堆内存，
            // 维持 ADR-0041 稳态常驻内存（≤ 7.0 MiB）与 WAL = 0 B。
            self.shrink_memory();
            crate::daemon::release_unused_memory();
        }
    }

    /// 单飞执行启动期 `PRAGMA optimize(0x10002)`（默认由后台低优先级任务延后触发，不阻塞冷启动）。
    /// 返回 `true` 表示本次实际执行，`false` 表示此前已执行。
    pub fn run_startup_optimize(&self) -> bool {
        if self.startup_optimize_done.load(Ordering::Acquire) {
            return false;
        }
        let conn = self.conn.lock().unwrap();
        if self
            .startup_optimize_done
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        let updated = migrations::run_optimize(&conn, true);
        drop(conn);
        self.finish_startup_optimize(updated);
        true
    }

    fn try_run_startup_optimize(&self) -> StartupOptimizeOutcome {
        if self.startup_optimize_done.load(Ordering::Acquire) {
            return StartupOptimizeOutcome::AlreadyRan;
        }
        let Ok(conn) = self.conn.try_lock() else {
            return StartupOptimizeOutcome::Busy;
        };
        if self
            .startup_optimize_done
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return StartupOptimizeOutcome::AlreadyRan;
        }
        let updated = migrations::run_optimize(&conn, true);
        drop(conn);
        self.finish_startup_optimize(updated);
        StartupOptimizeOutcome::Ran
    }

    pub(crate) fn instance_id(&self) -> usize {
        self.instance_id
    }

    #[cfg(test)]
    pub(crate) fn shrink_memory_call_count(&self) -> u64 {
        self.shrink_memory_calls.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn storage_metrics_call_count(&self) -> u64 {
        self.storage_metrics_calls.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn insert_message_call_count(&self) -> u64 {
        self.insert_message_calls.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn opened_reader_count(&self) -> usize {
        self.readers
            .as_ref()
            .map_or(0, ReadPool::opened_count)
    }

    #[cfg(test)]
    pub(crate) fn set_read_checkout_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.read_checkout_hook.lock().unwrap() = hook;
    }

    #[doc(hidden)]
    pub fn reader_pool_size(&self) -> usize {
        if self.readers.is_some() {
            RO_READER_COUNT
        } else {
            0
        }
    }

    /// 通过只读 WAL 连接池执行读查询（`:memory:` 自动回退单连接），并在返回前断言 `is_autocommit()`。
    pub(super) fn with_read_conn<T>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        if let Some(pool) = &self.readers {
            let lease = pool.checkout()?;
            #[cfg(test)]
            {
                let hook = self.read_checkout_hook.lock().unwrap().clone();
                if let Some(hook) = hook {
                    hook();
                }
            }
            let conn = &lease.entry.as_ref().expect("lease holds RO connection").conn;
            let result = f(conn);
            assert!(
                conn.is_autocommit(),
                "RO WAL 连接结束读查询后必须处于 autocommit"
            );
            result
        } else {
            let conn = self.conn.lock().unwrap();
            let result = f(&conn);
            assert!(
                conn.is_autocommit(),
                "SQLite 连接结束读查询后必须处于 autocommit"
            );
            result
        }
    }

    /// 诊断/统计读（`count`、`storage_metrics`）：若 `ReadPool` 当前尚无打开的 RO 连接且写连接
    /// `try_lock` 立即空闲，直接复用已打开的写连接执行只读查询，避免无头空闲守护进程仅因
    /// `status` 轮询就拉起整套 RO SQLite 实例（lookaside + 解析 schema + statement cache）；
    /// 一旦写连接忙或活跃 UI 已打开 RO 连接，立即走 `ReadPool`，零写锁阻塞。
    fn with_idle_writer_or_read_conn<T>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        if let Some(pool) = &self.readers {
            if !pool.has_open_readers() {
                if let Ok(conn) = self.conn.try_lock() {
                    let result = f(&conn);
                    assert!(
                        conn.is_autocommit(),
                        "SQLite 连接结束读查询后必须处于 autocommit"
                    );
                    return result;
                }
            }
        }
        self.with_read_conn(f)
    }

    /// 归还 SQLite 可释放的内存，并做一次不阻塞读写的 WAL checkpoint（ADR-0041 决策 5）。
    ///
    /// 在大批写入（冷启动同步、检索索引回填）结束后调用。尽力而为，失败静默。
    pub fn shrink_memory(&self) {
        #[cfg(test)]
        self.shrink_memory_calls.fetch_add(1, Ordering::Relaxed);
        if let Some(readers) = &self.readers {
            readers.shrink_all();
        }
        let conn = self.conn.lock().unwrap();
        let updated_stats = migrations::run_optimize(&conn, false);
        // 清空写连接预编译语句缓存后再调用 `PRAGMA shrink_memory`，彻底释放稳态常驻尾部内存。
        conn.flush_prepared_statement_cache();
        let _ = conn.execute_batch("PRAGMA shrink_memory;");
        // 先做不阻塞读写的 PASSIVE checkpoint；若全部帧已落盘（busy == 0 && checkpointed == log > 0），
        // 再以零等待（busy_timeout = 0）尝试非阻塞 TRUNCATE：无活跃读者时立即截断 -wal 回收磁盘，
        // 若此刻有读者进入则立刻返回 busy=1，绝不阻塞读/写。
        if let Ok((busy, log, checkpointed)) =
            conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
        {
            if busy == 0 && log > 0 && checkpointed == log {
                let prev_timeout = conn
                    .query_row("PRAGMA busy_timeout", [], |row| row.get::<_, i64>(0))
                    .ok();
                let _ = conn.busy_timeout(std::time::Duration::ZERO);
                let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    row.get::<_, i64>(0)
                });
                if let Some(ms) = prev_timeout {
                    let _ = conn.busy_timeout(std::time::Duration::from_millis(ms.max(0) as u64));
                }
            }
        }
        drop(conn);
        if updated_stats {
            if let Some(readers) = &self.readers {
                readers.invalidate_stats();
            }
        }
    }

    /// 当前数据库的磁盘与内容占用快照。读失败的分量按 0 计（观测接口不该报错）。
    pub fn storage_metrics(&self) -> StoreMetrics {
        #[cfg(test)]
        self.storage_metrics_calls.fetch_add(1, Ordering::Relaxed);
        let file_len = |path: &str| std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
        self.with_idle_writer_or_read_conn(|conn| {
            let count = |sql: &str| -> u64 {
                conn.query_row(sql, [], |row| row.get::<_, i64>(0))
                    .map(|value| value.max(0) as u64)
                    .unwrap_or(0)
            };
            let (db_bytes, wal_bytes) = if self.db_path.is_empty() {
                let pages = count("PRAGMA page_count");
                let page_size = count("PRAGMA page_size");
                (pages.saturating_mul(page_size), 0)
            } else {
                (
                    file_len(&self.db_path),
                    file_len(&format!("{}-wal", self.db_path)),
                )
            };
            let metrics = StoreMetrics {
                db_bytes,
                wal_bytes,
                message_count: count("SELECT COUNT(*) FROM messages"),
                stored_attachment_bytes: count(
                    "SELECT COALESCE(SUM(LENGTH(content)), 0) FROM attachments WHERE content IS NOT NULL",
                ),
            };
            // `attachments` 全表扫描会把冷 BLOB 页灌满页缓存：诊断扫描后即刻归还可释放页缓存。
            let _ = conn.execute_batch("PRAGMA shrink_memory;");
            Ok(metrics)
        })
        .unwrap_or_default()
    }

    /// 落库一条消息并返回权威 [`InsertOutcome`]；重复 `(account, folder, uid)` 返回 `inserted = false`。
    ///
    /// `sort_at` 在此**重新计算**而不是照抄载荷：排序键的可信度判定只有一处来源，
    /// 任何构造路径（IMAP、provider、回填）都不可能把它写错（ADR-0025 决策 3）。
    /// 消息行、正文行、退订元数据、静音传播与附件行在同一 IMMEDIATE 事务内提交。
    pub fn insert_message_returning(
        &self,
        msg: &MailMessage,
    ) -> Result<InsertOutcome, rusqlite::Error> {
        #[cfg(test)]
        self.insert_message_calls.fetch_add(1, Ordering::Relaxed);
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let folder_id = resolve_folder(&tx, &msg.account, &msg.folder)?;
        let outcome = insert_message_in_tx(&tx, folder_id, msg)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// 落库一条消息及其附件；重复 (account, uid) 幂等返回 `Ok(false)`。
    pub fn insert_message(&self, msg: &MailMessage) -> Result<bool, rusqlite::Error> {
        Ok(self.insert_message_returning(msg)?.inserted)
    }

    /// 批量落库静默消息（仅用于非主文件夹或冷启动静默回填批次）：单次 `synchronous = FULL`
    /// IMMEDIATE 事务提交整批，不跨 `.await`，按输入顺序返回每封消息的 [`InsertOutcome`]。
    pub fn insert_messages_batch(
        &self,
        messages: &[MailMessage],
    ) -> Result<Vec<InsertOutcome>, rusqlite::Error> {
        if messages.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut folder_cache: HashMap<(&str, &str), i64> = HashMap::new();
        let mut outcomes = Vec::with_capacity(messages.len());
        for msg in messages {
            let folder_name = normalized_folder(&msg.folder);
            let folder_id = match folder_cache.get(&(msg.account.as_str(), folder_name)) {
                Some(id) => *id,
                None => {
                    let id = resolve_folder(&tx, &msg.account, folder_name)?;
                    folder_cache.insert((msg.account.as_str(), folder_name), id);
                    id
                }
            };
            outcomes.push(insert_message_in_tx(&tx, folder_id, msg)?);
        }
        tx.commit()?;
        Ok(outcomes)
    }

    // —— v0.6 线程静音与退订元数据 ——

    /// 静音目标消息所在的整条线程（单表 `muted_thread_refs`）：
    /// - 若目标消息尚无 `thread_id`（`thread_id == 0`），先在同一事务内执行 `assign_thread`；
    /// - 收集该 `(account, thread_id)` 的全部 `thread_refs` 及目标消息自身引用（上限
    ///   [`MAX_MUTED_REFS_PER_THREAD`]，保留首条根引用与最新引用），写入 `muted_thread_refs`；
    /// - 返回该线程当前仍位于收件箱（`role = 'inbox'`）且可见的 `(folder, uid)` 列表，供调用方按需归档。
    pub fn mute_thread(
        &self,
        account: &str,
        folder: &str,
        uid: &str,
        now: u64,
    ) -> Result<MuteThreadOutcome, rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(folder_id) = lookup_folder(&tx, account, folder)? else {
            tx.commit()?;
            return Ok(MuteThreadOutcome::default());
        };
        let target_row: Option<(i64, i64, String, String, String)> = tx
            .prepare_cached(
                "SELECT id, thread_id, message_id, in_reply_to, reference_ids
                 FROM messages
                 WHERE account = ?1 AND folder_id = ?2 AND uid = ?3 AND pending_removal = 0",
            )?
            .query_row(params![account, folder_id, uid], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .optional()?;
        let Some((row_id, mut thread_id, message_id, in_reply_to, reference_ids)) = target_row
        else {
            tx.commit()?;
            return Ok(MuteThreadOutcome::default());
        };

        let own_refs = thread_ref_ids(&message_id, &in_reply_to, &reference_ids);
        if thread_id == 0 {
            thread_id = assign_thread_with_refs(&tx, account, row_id, &own_refs)?;
        }

        let mut refs: Vec<String> = Vec::new();
        let mut seen_refs: HashSet<String> = HashSet::new();
        {
            let mut stmt = tx.prepare_cached(
                "SELECT tr.ref_id
                 FROM thread_refs tr
                 JOIN messages m ON m.id = tr.message_row_id
                 WHERE tr.account = ?1 AND m.account = ?1 AND m.thread_id = ?2
                 ORDER BY m.sort_at ASC, m.id ASC, tr.id ASC",
            )?;
            let rows = stmt.query_map(params![account, thread_id], |row| row.get::<_, String>(0))?;
            for r in rows {
                let ref_id = r?;
                if !ref_id.is_empty() && seen_refs.insert(ref_id.clone()) {
                    refs.push(ref_id);
                }
            }
        }
        for ref_id in own_refs {
            if !ref_id.is_empty() && seen_refs.insert(ref_id.clone()) {
                refs.push(ref_id);
            }
        }

        if refs.len() > MAX_MUTED_REFS_PER_THREAD {
            let root = refs[0].clone();
            let tail_start = refs.len() - (MAX_MUTED_REFS_PER_THREAD - 1);
            let mut kept = Vec::with_capacity(MAX_MUTED_REFS_PER_THREAD);
            kept.push(root);
            kept.extend_from_slice(&refs[tail_start..]);
            let own_id = crate::compose::sanitize_message_id(&message_id);
            if !own_id.is_empty() && !kept.contains(&own_id) && kept.len() > 1 {
                kept[1] = own_id;
            }
            refs = kept;
        }

        let muted_at = i64::try_from(now).unwrap_or(i64::MAX).max(0);
        if !refs.is_empty() {
            let mut upsert_stmt = tx.prepare_cached(
                "INSERT INTO muted_thread_refs (account, ref_id, muted_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(account, ref_id) DO UPDATE SET muted_at = excluded.muted_at",
            )?;
            for ref_id in &refs {
                upsert_stmt.execute(params![account, ref_id, muted_at])?;
            }
        }

        let inbox_messages: Vec<(String, String)> = {
            let mut stmt = tx.prepare_cached(
                "SELECT f.name, m.uid
                 FROM messages m
                 JOIN folders f ON f.id = m.folder_id
                 WHERE m.account = ?1 AND m.thread_id = ?2
                   AND m.pending_removal = 0 AND f.role = 'inbox'
                 ORDER BY m.sort_at ASC, m.id ASC",
            )?;
            let rows = stmt.query_map(params![account, thread_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        tx.commit()?;
        Ok(MuteThreadOutcome {
            found: true,
            thread_id,
            muted_ref_count: refs.len(),
            inbox_messages,
        })
    }

    /// 取消静音目标消息所在的整条线程：删除该线程全部 `ref_id`（及目标消息自身引用）对应的 `muted_thread_refs` 行。
    /// 返回是否实际删除了至少一条静音记录。
    pub fn unmute_thread(
        &self,
        account: &str,
        folder: &str,
        uid: &str,
    ) -> Result<bool, rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(folder_id) = lookup_folder(&tx, account, folder)? else {
            tx.commit()?;
            return Ok(false);
        };
        let target_row: Option<(i64, i64, String, String, String)> = tx
            .prepare_cached(
                "SELECT id, thread_id, message_id, in_reply_to, reference_ids
                 FROM messages
                 WHERE account = ?1 AND folder_id = ?2 AND uid = ?3 AND pending_removal = 0",
            )?
            .query_row(params![account, folder_id, uid], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .optional()?;
        let Some((row_id, thread_id, message_id, in_reply_to, reference_ids)) = target_row else {
            tx.commit()?;
            return Ok(false);
        };

        let mut refs: HashSet<String> = HashSet::new();
        if thread_id != 0 {
            let mut stmt = tx.prepare_cached(
                "SELECT DISTINCT tr.ref_id
                 FROM thread_refs tr
                 JOIN messages m ON m.id = tr.message_row_id
                 WHERE tr.account = ?1 AND m.account = ?1 AND m.thread_id = ?2",
            )?;
            let rows = stmt.query_map(params![account, thread_id], |row| row.get::<_, String>(0))?;
            for r in rows {
                refs.insert(r?);
            }
        }
        {
            let mut stmt = tx.prepare_cached(
                "SELECT ref_id FROM thread_refs WHERE account = ?1 AND message_row_id = ?2",
            )?;
            let rows = stmt.query_map(params![account, row_id], |row| row.get::<_, String>(0))?;
            for r in rows {
                refs.insert(r?);
            }
        }
        for ref_id in thread_ref_ids(&message_id, &in_reply_to, &reference_ids) {
            refs.insert(ref_id);
        }

        let mut removed = 0usize;
        if !refs.is_empty() {
            let mut del_stmt = tx.prepare_cached(
                "DELETE FROM muted_thread_refs WHERE account = ?1 AND ref_id = ?2",
            )?;
            for ref_id in &refs {
                removed += del_stmt.execute(params![account, ref_id])?;
            }
        }
        tx.commit()?;
        Ok(removed > 0)
    }

    /// 查询指定可见消息所属线程当前是否处于静音状态。
    pub fn is_thread_muted(
        &self,
        account: &str,
        folder: &str,
        uid: &str,
    ) -> Result<bool, rusqlite::Error> {
        self.with_read_conn(|conn| {
            let Some(folder_id) = lookup_folder(conn, account, folder)? else {
                return Ok(false);
            };
            conn.prepare_cached(
                "SELECT EXISTS(
                   SELECT 1
                   FROM messages m
                   JOIN thread_refs tr ON tr.account = m.account AND tr.message_row_id = m.id
                   JOIN muted_thread_refs tm ON tm.account = tr.account AND tm.ref_id = tr.ref_id
                   WHERE m.account = ?1 AND m.folder_id = ?2 AND m.uid = ?3 AND m.pending_removal = 0
                 )",
            )?
            .query_row(params![account, folder_id, uid], |row| row.get::<_, bool>(0))
        })
    }

    /// 检查 `(account, folder, uid)` 是否存在且当前可见（`pending_removal = 0`）。
    pub fn visible_message_exists(
        &self,
        account: &str,
        folder: &str,
        uid: &str,
    ) -> Result<bool, rusqlite::Error> {
        self.with_read_conn(|conn| {
            let Some(folder_id) = lookup_folder(conn, account, folder)? else {
                return Ok(false);
            };
            conn.prepare_cached(
                "SELECT EXISTS(
                   SELECT 1 FROM messages
                   WHERE account = ?1 AND folder_id = ?2 AND uid = ?3 AND pending_removal = 0
                 )",
            )?
            .query_row(params![account, folder_id, uid], |row| row.get::<_, bool>(0))
        })
    }

    /// 查询账户当前在服务器上存在（`present = 1`）的归档文件夹名（`role = 'archive'`）。
    pub fn find_present_archive_folder(
        &self,
        account: &str,
    ) -> Result<Option<String>, rusqlite::Error> {
        self.with_read_conn(|conn| {
            conn.prepare_cached(
                "SELECT name FROM folders
                 WHERE account = ?1 AND role = 'archive' AND present = 1
                 ORDER BY id ASC
                 LIMIT 1",
            )?
            .query_row(params![account], |row| row.get::<_, String>(0))
            .optional()
        })
    }

    /// 检查指定文件夹在账户内是否存在且服务器上仍保留（`present = 1`）。
    pub fn is_folder_present(
        &self,
        account: &str,
        name: &str,
    ) -> Result<bool, rusqlite::Error> {
        self.with_read_conn(|conn| {
            conn.prepare_cached(
                "SELECT EXISTS(
                   SELECT 1 FROM folders
                   WHERE account = ?1 AND name = ?2 AND present = 1
                 )",
            )?
            .query_row(params![account, normalized_folder(name)], |row| {
                row.get::<_, bool>(0)
            })
        })
    }

    /// 按最新优先（`sort_at DESC, id DESC`）流式扫描收件箱（`folders.role = 'inbox'`）中
    /// 未被移除且未标记删除的邮件，供 `inbox_rules` 安全回填使用。
    pub fn scan_inbox_messages(
        &self,
        account: Option<&str>,
        only_unseen: bool,
        mut visitor: impl FnMut(&str, &str, &str, &str, &str),
    ) -> Result<(), rusqlite::Error> {
        self.with_read_conn(|conn| {
            let sql = match (account.is_some(), only_unseen) {
                (true, true) => {
                    "SELECT m.account, f.name, m.uid, m.sender, m.subject
                     FROM messages m
                     JOIN folders f ON f.id = m.folder_id
                     WHERE m.account = ?1 AND f.role = 'inbox'
                       AND m.pending_removal = 0 AND m.deleted = 0 AND m.seen = 0
                     ORDER BY m.sort_at DESC, m.id DESC"
                }
                (true, false) => {
                    "SELECT m.account, f.name, m.uid, m.sender, m.subject
                     FROM messages m
                     JOIN folders f ON f.id = m.folder_id
                     WHERE m.account = ?1 AND f.role = 'inbox'
                       AND m.pending_removal = 0 AND m.deleted = 0
                     ORDER BY m.sort_at DESC, m.id DESC"
                }
                (false, true) => {
                    "SELECT m.account, f.name, m.uid, m.sender, m.subject
                     FROM messages m
                     JOIN folders f ON f.id = m.folder_id
                     WHERE f.role = 'inbox'
                       AND m.pending_removal = 0 AND m.deleted = 0 AND m.seen = 0
                     ORDER BY m.sort_at DESC, m.id DESC"
                }
                (false, false) => {
                    "SELECT m.account, f.name, m.uid, m.sender, m.subject
                     FROM messages m
                     JOIN folders f ON f.id = m.folder_id
                     WHERE f.role = 'inbox'
                       AND m.pending_removal = 0 AND m.deleted = 0
                     ORDER BY m.sort_at DESC, m.id DESC"
                }
            };
            let mut stmt = conn.prepare_cached(sql)?;
            let mut rows = if let Some(acc) = account {
                stmt.query(params![acc])?
            } else {
                stmt.query([])?
            };
            while let Some(row) = rows.next()? {
                let acc: String = row.get(0)?;
                let folder: String = row.get(1)?;
                let uid: String = row.get(2)?;
                let sender: String = row.get(3)?;
                let subject: String = row.get(4)?;
                visitor(&acc, &folder, &uid, &sender, &subject);
            }
            Ok(())
        })
    }

    /// 按 `(account, folder, uid)` 查询可见消息的退订目标元数据。
    pub fn lookup_unsubscribe_target(
        &self,
        account: &str,
        folder: &str,
        uid: &str,
    ) -> Result<Option<UnsubscribeTarget>, rusqlite::Error> {
        self.with_read_conn(|conn| {
            let Some(folder_id) = lookup_folder(conn, account, folder)? else {
                return Ok(None);
            };
            conn.prepare_cached(
                "SELECT u.message_id, u.https_url, u.mailto_uri, u.one_click, u.unsubscribed_at
                 FROM messages m
                 JOIN message_unsubscribe u ON u.message_id = m.id
                 WHERE m.account = ?1 AND m.folder_id = ?2 AND m.uid = ?3 AND m.pending_removal = 0",
            )?
            .query_row(params![account, folder_id, uid], |row| {
                Ok(UnsubscribeTarget {
                    message_id: row.get(0)?,
                    https_url: row.get(1)?,
                    mailto_uri: row.get(2)?,
                    one_click: row.get(3)?,
                    unsubscribed_at: row
                        .get::<_, Option<i64>>(4)?
                        .and_then(|v| u64::try_from(v).ok()),
                })
            })
            .optional()
        })
    }

    /// [`Store::lookup_unsubscribe_target`] 的别名入口。
    pub fn get_unsubscribe_target(
        &self,
        account: &str,
        folder: &str,
        uid: &str,
    ) -> Result<Option<UnsubscribeTarget>, rusqlite::Error> {
        self.lookup_unsubscribe_target(account, folder, uid)
    }

    /// 记录一次成功的退订：更新目标消息的 `message_unsubscribe.unsubscribed_at` 并按 `(account, sender_addr)` 写入 `unsubscribe_history`。
    pub fn record_unsubscribed(
        &self,
        account: &str,
        folder: &str,
        uid: &str,
        sender_addr: &str,
        target_host: &str,
        now: u64,
    ) -> Result<bool, rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(folder_id) = lookup_folder(&tx, account, folder)? else {
            tx.commit()?;
            return Ok(false);
        };
        let row_id: Option<i64> = tx
            .prepare_cached(
                "SELECT id FROM messages
                 WHERE account = ?1 AND folder_id = ?2 AND uid = ?3 AND pending_removal = 0",
            )?
            .query_row(params![account, folder_id, uid], |row| row.get(0))
            .optional()?;
        let Some(row_id) = row_id else {
            tx.commit()?;
            return Ok(false);
        };
        let ts = i64::try_from(now).unwrap_or(i64::MAX).max(0);
        tx.prepare_cached(
            "UPDATE message_unsubscribe SET unsubscribed_at = ?2 WHERE message_id = ?1",
        )?
        .execute(params![row_id, ts])?;

        let sender_norm = sender_addr.trim().to_ascii_lowercase();
        if !sender_norm.is_empty() {
            let host_norm = target_host.trim().to_ascii_lowercase();
            tx.prepare_cached(
                "INSERT INTO unsubscribe_history (account, sender_addr, target_host, unsubscribed_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(account, sender_addr) DO UPDATE SET
                   target_host = excluded.target_host,
                   unsubscribed_at = excluded.unsubscribed_at",
            )?
            .execute(params![account, sender_norm, host_norm, ts])?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// 查询账户是否已记录过某发件人的退订历史（返回最近退订时间戳）。
    pub fn unsubscribed_sender_at(
        &self,
        account: &str,
        sender_addr: &str,
    ) -> Result<Option<u64>, rusqlite::Error> {
        let sender_norm = sender_addr.trim().to_ascii_lowercase();
        if sender_norm.is_empty() {
            return Ok(None);
        }
        self.with_read_conn(|conn| {
            conn.prepare_cached(
                "SELECT unsubscribed_at FROM unsubscribe_history
                 WHERE account = ?1 AND sender_addr = ?2",
            )?
            .query_row(params![account, sender_norm], |row| {
                Ok(row.get::<_, i64>(0)?.max(0) as u64)
            })
            .optional()
        })
    }

    /// 一条消息的附件元数据（不含字节），part 序。
    /// `folder` 是服务器线上原名，空串表示账户的 `INBOX`。
    pub fn list_attachments(
        &self,
        account: &str,
        folder: &str,
        uid: &str,
    ) -> Result<Vec<MailAttachment>, rusqlite::Error> {
        self.with_read_conn(|conn| {
            let Some(folder_id) = lookup_folder(conn, account, folder)? else {
                return Ok(Vec::new());
            };
            list_attachments_by_folder_id(conn, account, folder_id, uid)
        })
    }

    /// 按完整四元组读取一个附件 part 的元数据与字节（ADR-0032 决策 2/3）。
    pub fn read_attachment(
        &self,
        account: &str,
        folder: &str,
        uid: &str,
        part_index: u32,
    ) -> Result<AttachmentLookup, rusqlite::Error> {
        self.with_read_conn(|conn| {
            lookup_attachment(conn, account, folder, uid, part_index, true)
        })
    }

    /// 按完整四元组通过 SQLite `substr()` 分块读取附件字节，避免每次分块加载完整 BLOB。
    pub fn read_attachment_chunk(
        &self,
        account: &str,
        folder: &str,
        uid: &str,
        part_index: u32,
        offset: u64,
        length: u64,
    ) -> Result<AttachmentChunkLookup, rusqlite::Error> {
        self.with_read_conn(|conn| {
            lookup_attachment_chunk(conn, account, folder, uid, part_index, offset, length)
        })
    }

    /// 按 `Content-ID` 取回内联附件（含字节）。正文渲染的 `cid:` 解析用（M4.5-04）。
    /// `content` 为 `None` 表示该 part 超过内联上限，只有元数据。
    pub fn attachment_by_content_id(
        &self,
        account: &str,
        folder: &str,
        uid: &str,
        content_id: &str,
    ) -> Result<Option<MailAttachment>, rusqlite::Error> {
        if content_id.is_empty() {
            return Ok(None);
        }
        self.with_read_conn(|conn| {
            let Some(folder_id) = lookup_folder(conn, account, folder)? else {
                return Ok(None);
            };
            let mut stmt = conn.prepare_cached(
                "SELECT part_index, filename, mime_type, content_id, inline, size,
                        content IS NOT NULL, content
                 FROM attachments
                 WHERE account = ?1 AND folder_id = ?2 AND uid = ?3 AND content_id = ?4
                 ORDER BY part_index LIMIT 1",
            )?;
            let mut rows = stmt.query(params![account, folder_id, uid, content_id])?;
            let Some(row) = rows.next()? else {
                return Ok(None);
            };
            let mut attachment = decode_attachment_row(row)?;
            attachment.content = row.get(7)?;
            Ok(Some(attachment))
        })
    }

    /// 按 part 序号取回附件字节。
    pub fn attachment_content(
        &self,
        account: &str,
        folder: &str,
        uid: &str,
        part_index: u32,
    ) -> Result<Option<Vec<u8>>, rusqlite::Error> {
        self.with_read_conn(|conn| {
            let Some(folder_id) = lookup_folder(conn, account, folder)? else {
                return Ok(None);
            };
            conn.prepare_cached(
                "SELECT content FROM attachments
                 WHERE account = ?1 AND folder_id = ?2 AND uid = ?3 AND part_index = ?4",
            )?
            .query_row(params![account, folder_id, uid, part_index], |row| {
                row.get::<_, Option<Vec<u8>>>(0)
            })
            .optional()
            .map(Option::flatten)
        })
    }

    pub fn count(&self) -> Result<i64, rusqlite::Error> {
        self.with_idle_writer_or_read_conn(|conn| {
            conn.prepare_cached("SELECT COUNT(*) FROM messages")?
                .query_row([], |r| r.get(0))
        })
    }

    /// O(1) 读取全库可见消息总数（`pending_removal = 0`，直接汇总 `folder_stats`，零扫描 `messages`）。
    ///
    /// 供 `bootstrapSession` 等冷启动热路径使用，避免在冷盘上扫描 `messages` 主键 B-tree；
    /// 独立 `status` RPC 的物理行数口径仍由 [`Self::count`] 保持不变。
    pub fn visible_message_count(&self) -> Result<i64, rusqlite::Error> {
        self.with_idle_writer_or_read_conn(|conn| {
            conn.prepare_cached(SQL_VISIBLE_MESSAGE_COUNT)?
                .query_row([], |r| r.get(0))
        })
    }

    /// 返回 [`Self::visible_message_count`] 的 SQLite `EXPLAIN QUERY PLAN` 明细（供回归测试断言零扫描 `messages`）。
    pub fn explain_visible_message_count_plan(&self) -> Result<Vec<String>, rusqlite::Error> {
        self.with_idle_writer_or_read_conn(|conn| {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {SQL_VISIBLE_MESSAGE_COUNT}"))?;
            let plan = stmt
                .query_map([], |row| row.get::<_, String>(3))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(plan)
        })
    }

    /// 指定账户的最大数字 uid（委托收信游标，ADR-0021 §4）。无消息返回 None。
    /// 非数字 uid 不参与比较（内置 IMAP 账户不产生此类游标）。
    pub fn max_numeric_uid(&self, account: &str) -> Result<Option<u64>, rusqlite::Error> {
        self.with_read_conn(|conn| {
            conn.prepare_cached(
                "SELECT MAX(CAST(uid AS INTEGER)) FROM messages
                 WHERE account = ?1 AND uid GLOB '[0-9]*'",
            )?
            .query_row(params![account], |row| row.get::<_, Option<u64>>(0))
        })
    }

    /// 按账户统计消息；`None` 表示所有账户。
    pub fn count_messages(
        &self,
        account: Option<&str>,
        folder: Option<&str>,
    ) -> Result<i64, rusqlite::Error> {
        self.with_read_conn(|conn| {
            let folder_filter = resolve_folder_ids(conn, account, folder, None)?;
            if matches!(folder_filter, FolderFilter::Empty) {
                return Ok(0);
            }
            let mut clauses: Vec<String> = vec![VISIBLE.to_string()];
            let mut values: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(account) = account {
                values.push(account.to_owned().into());
                clauses.push(format!("m.account = ?{}", values.len()));
            }
            push_folder_filter_clauses(&folder_filter, &mut clauses, &mut values);
            conn.query_row(
                &format!("SELECT COUNT(*) FROM messages m WHERE {}", clauses.join(" AND ")),
                rusqlite::params_from_iter(values.iter()),
                |row| row.get(0),
            )
        })
    }

    /// 分页列出轻量消息摘要（最近在前），可按账户过滤。
    /// `folder` 是服务器线上原名；`None` = 不按文件夹过滤（旧客户端行为逐字节不变）。
    pub fn list_message_summaries(
        &self,
        account: Option<&str>,
        folder: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<MessageSummary>, rusqlite::Error> {
        self.with_read_conn(|conn| {
            let folder_filter = resolve_folder_ids(conn, account, folder, None)?;
            if matches!(folder_filter, FolderFilter::Empty) {
                return Ok(Vec::new());
            }
            let mut clauses: Vec<String> = vec![VISIBLE.to_string()];
            let mut values: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(account) = account {
                values.push(account.to_owned().into());
                clauses.push(format!("m.account = ?{}", values.len()));
            }
            push_folder_filter_clauses(&folder_filter, &mut clauses, &mut values);
            let limit_idx = values.len() + 1;
            let offset_idx = values.len() + 2;
            values.push((limit as i64).into());
            values.push((offset as i64).into());
            let sql = format!(
                "SELECT {SUMMARY_COLUMNS} {MESSAGE_FROM} WHERE {} {MESSAGE_ORDER}
                 LIMIT ?{limit_idx} OFFSET ?{offset_idx}",
                clauses.join(" AND ")
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(
                rusqlite::params_from_iter(values.iter()),
                decode_summary_row,
            )?;
            rows.collect()
        })
    }

    /// 分页列出消息（最近在前）。api 插件的 `listMessages` 用。
    ///
    /// **不返回 HTML 原文与附件**：该方法一次可返回 500 条完整消息，带上 HTML
    /// 会越过协议单帧上限（ADR-0025 决策 6）。HTML 正文只经 `getMessage` 取回。
    pub fn list_messages(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<MailMessage>, rusqlite::Error> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT {MESSAGE_COLUMNS} {MESSAGE_WITH_BODY_FROM} WHERE {VISIBLE} {MESSAGE_ORDER}
                 LIMIT ?1 OFFSET ?2"
            ))?;
            let rows = stmt.query_map(params![limit as i64, offset as i64], decode_message_row)?;
            rows.collect()
        })
    }

    /// 按账户、文件夹和 UID 查询完整持久化消息，含 HTML 原文与附件元数据。
    /// 附件字节不随消息返回（见 [`Store::attachment_by_content_id`]）。
    ///
    /// `folder` 为 `Some` 时先预解析 `folder_id` 直接点查 `idx_messages_account_folder_uid`；
    /// `folder` 为 `None` 时沿用固定消歧规则（收件箱优先，其次落库序最早），无 `TEMP B-TREE`。
    pub fn get_message(
        &self,
        account: &str,
        folder: Option<&str>,
        uid: &str,
    ) -> Result<Option<MailMessage>, rusqlite::Error> {
        self.with_read_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
            let detail = get_message_detail_on_conn(&tx, account, folder, uid, false)?;
            tx.finish()?;
            Ok(detail.map(|d| d.message))
        })
    }

    /// 单 `ReadPool` 借出 + 单 `Deferred` 只读事务查询完整消息、附件元数据与退订上下文：
    /// - 主查询同时带回 `message_unsubscribe` 全部字段，消除额外的 `lookup_unsubscribe_target` 往返；
    /// - 仅当存在 `message_unsubscribe` 行时在同一只读事务内查 `unsubscribe_history`；
    /// - 仅当 `has_attachments != 0` 或 `idx_attachments_folder_part` 存在内联/兜底附件行时才查 `attachments`。
    pub fn get_message_detail(
        &self,
        account: &str,
        folder: Option<&str>,
        uid: &str,
    ) -> Result<Option<MessageDetail>, rusqlite::Error> {
        self.with_read_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
            let detail = get_message_detail_on_conn(&tx, account, folder, uid, true)?;
            tx.finish()?;
            Ok(detail)
        })
    }

    // —— 本地检索与线程（ADR-0029） ——

    /// 全文检索 + 结构化过滤，返回一页摘要与命中总数。
    ///
    /// 保留 `from:`/`to:`/`subject:` 精确 `instr(lower(...))` 子串语义（零假阴性）；
    /// 预解析 `folder_id`，且 `COUNT(*)` 省略 `LEFT JOIN folders`。
    pub fn search_messages(
        &self,
        query: &SearchQuery,
    ) -> Result<(Vec<MessageSummary>, i64), rusqlite::Error> {
        self.with_read_conn(|conn| {
            let folder_name = query.folder.as_deref().map(normalized_folder);
            let folder_filter =
                resolve_folder_ids(conn, query.account.as_deref(), folder_name, None)?;
            if matches!(folder_filter, FolderFilter::Empty) {
                return Ok((Vec::new(), 0));
            }
            let (join, filter, mut params) = search_clauses(query, &folder_filter);
            let total: i64 = conn.query_row(
                &format!("SELECT COUNT(*) FROM messages m{join} {filter}"),
                rusqlite::params_from_iter(params.iter()),
                |row| row.get(0),
            )?;
            if total == 0 || query.limit == 0 {
                return Ok((Vec::new(), total));
            }
            let limit_idx = params.len() + 1;
            let offset_idx = params.len() + 2;
            params.push((query.limit as i64).into());
            params.push((query.offset as i64).into());
            let mut stmt = conn.prepare(&format!(
                "SELECT {SUMMARY_COLUMNS} {MESSAGE_FROM}{join} {filter} {MESSAGE_ORDER}
                 LIMIT ?{limit_idx} OFFSET ?{offset_idx}"
            ))?;
            let rows = stmt.query_map(
                rusqlite::params_from_iter(params.iter()),
                decode_summary_row,
            )?;
            Ok((rows.collect::<Result<Vec<_>, _>>()?, total))
        })
    }

    /// 联系人检索阶段 1（锁内只取有界样本）：从指定账户拉取近期样本与近期已发送样本。
    ///
    /// ADR-0034：绝不查询 `drafts` 表；仅读取存在且非 spam/trash/drafts 文件夹下的可见未删消息
    /// （`pending_removal = 0 AND deleted = 0`），严格绑定单个 `account`。
    /// Schema v13 通过主键 `LEFT JOIN message_contacts` 直读预解析缓存；仅对未缓存历史行拉取原始地址头。
    pub fn recent_contact_rows(
        &self,
        account: &str,
        recent_limit: usize,
        sent_limit: usize,
    ) -> Result<Vec<crate::contacts::ContactMessageRow>, rusqlite::Error> {
        let decode_contact_row = |row: &rusqlite::Row<'_>| {
            Ok(crate::contacts::ContactMessageRow {
                id: row.get(0)?,
                sender: row.get(1)?,
                recipient: row.get(2)?,
                cc: row.get(3)?,
                sort_at: row.get::<_, i64>(4)?.max(0) as u64,
                folder_role: row.get(5)?,
                cached_contacts: row.get(6)?,
            })
        };

        self.with_read_conn(|conn| {
            let mut out = Vec::new();
            if recent_limit > 0 {
                let mut stmt = conn.prepare_cached(
                    "SELECT m.id,
                            CASE WHEN mc.entries IS NULL THEN m.sender ELSE '' END,
                            CASE WHEN mc.entries IS NULL THEN m.recipient ELSE '' END,
                            CASE WHEN mc.entries IS NULL THEN m.cc ELSE '' END,
                            m.sort_at, f.role, mc.entries
                     FROM messages m
                     JOIN folders f ON f.id = m.folder_id AND f.account = m.account
                     LEFT JOIN message_contacts mc ON mc.message_row_id = m.id
                     WHERE m.account = ?1
                       AND m.pending_removal = 0
                       AND m.deleted = 0
                       AND f.role NOT IN ('spam', 'trash', 'drafts')
                     ORDER BY m.sort_at DESC, m.id DESC
                     LIMIT ?2",
                )?;
                let rows =
                    stmt.query_map(params![account, recent_limit as i64], decode_contact_row)?;
                for row in rows {
                    out.push(row?);
                }
            }

            if sent_limit > 0 {
                let sent_folder_ids: Vec<i64> = {
                    let mut stmt = conn.prepare_cached(
                        "SELECT id FROM folders WHERE account = ?1 AND role = 'sent'",
                    )?;
                    let rows = stmt.query_map(params![account], |row| row.get::<_, i64>(0))?;
                    rows.collect::<Result<Vec<_>, _>>()?
                };
                if !sent_folder_ids.is_empty() {
                    let mut stmt = conn.prepare_cached(
                        "SELECT m.id,
                                CASE WHEN mc.entries IS NULL THEN m.sender ELSE '' END,
                                CASE WHEN mc.entries IS NULL THEN m.recipient ELSE '' END,
                                CASE WHEN mc.entries IS NULL THEN m.cc ELSE '' END,
                                m.sort_at, 'sent', mc.entries
                         FROM messages m
                         LEFT JOIN message_contacts mc ON mc.message_row_id = m.id
                         WHERE m.folder_id = ?1
                           AND m.account = ?2
                           AND m.pending_removal = 0
                           AND m.deleted = 0
                         ORDER BY m.sort_at DESC, m.id DESC
                         LIMIT ?3",
                    )?;
                    for folder_id in sent_folder_ids {
                        let rows = stmt.query_map(
                            params![folder_id, account, sent_limit as i64],
                            decode_contact_row,
                        )?;
                        for row in rows {
                            out.push(row?);
                        }
                    }
                }
            }

            Ok(out)
        })
    }

    /// 联系人检索阶段 2（锁内只取有界样本）：仅在近期样本不足时执行有界转义 FTS5 前缀回退。
    ///
    /// `fts_match` 必须已限定 `{sender recipients}` 列并经转义，且 SQL 层再次强约束账户、可见性与文件夹角色。
    pub fn prefix_contact_rows(
        &self,
        account: &str,
        fts_match: &str,
        limit: usize,
    ) -> Result<Vec<crate::contacts::ContactMessageRow>, rusqlite::Error> {
        if limit == 0 || fts_match.is_empty() {
            return Ok(Vec::new());
        }
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT m.id,
                        CASE WHEN mc.entries IS NULL THEN m.sender ELSE '' END,
                        CASE WHEN mc.entries IS NULL THEN m.recipient ELSE '' END,
                        CASE WHEN mc.entries IS NULL THEN m.cc ELSE '' END,
                        m.sort_at, f.role, mc.entries
                 FROM messages_fts
                 JOIN messages m ON m.id = messages_fts.rowid
                 JOIN folders f ON f.id = m.folder_id AND f.account = m.account
                 LEFT JOIN message_contacts mc ON mc.message_row_id = m.id
                 WHERE messages_fts MATCH ?1
                   AND m.account = ?2
                   AND m.pending_removal = 0
                   AND m.deleted = 0
                   AND f.role NOT IN ('spam', 'trash', 'drafts')
                 ORDER BY m.sort_at DESC, m.id DESC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![fts_match, account, limit as i64], |row| {
                Ok(crate::contacts::ContactMessageRow {
                    id: row.get(0)?,
                    sender: row.get(1)?,
                    recipient: row.get(2)?,
                    cc: row.get(3)?,
                    sort_at: row.get::<_, i64>(4)?.max(0) as u64,
                    folder_role: row.get(5)?,
                    cached_contacts: row.get(6)?,
                })
            })?;
            rows.collect()
        })
    }

    /// 尽力而为惰性回填未缓存历史行的 `message_contacts`（非阻塞 `try_lock`，并发删行时
    /// 由 `WHERE EXISTS (SELECT 1 FROM messages WHERE id = ?1)` 严防产生任何孤儿行）。
    fn hydrate_and_cache_contact_rows(&self, rows: &mut [crate::contacts::ContactMessageRow]) {
        let mut newly_encoded: Vec<(i64, String)> = Vec::new();
        let mut seen_ids: std::collections::HashSet<i64> = std::collections::HashSet::new();
        for row in rows.iter_mut() {
            if row.cached_contacts.is_none() {
                let encoded = crate::contacts::encode_message_contacts(
                    &row.sender,
                    &row.recipient,
                    &row.cc,
                );
                if seen_ids.insert(row.id) {
                    newly_encoded.push((row.id, encoded.clone()));
                }
                row.cached_contacts = Some(encoded);
            }
        }
        if newly_encoded.is_empty() {
            return;
        }
        let Ok(mut conn) = self.conn.try_lock() else {
            return;
        };
        let Ok(tx) = conn.transaction_with_behavior(TransactionBehavior::Immediate) else {
            return;
        };
        {
            let Ok(mut stmt) = tx.prepare_cached(
                "INSERT OR IGNORE INTO message_contacts (message_row_id, entries)
                 SELECT ?1, ?2 WHERE EXISTS (SELECT 1 FROM messages WHERE id = ?1)",
            ) else {
                return;
            };
            for (row_id, encoded) in &newly_encoded {
                if stmt.execute(params![row_id, encoded]).is_err() {
                    return;
                }
            }
        }
        let _ = tx.commit();
    }

    /// 按发件账户检索联系人建议：SQLite 锁仅覆盖有界样本读取，所有解析、校验、去重与加权排名
    /// 均在锁外完成；已缓存消息零 `mailparse` 解析，升级前未缓存行透明回退并惰性回填。
    pub fn search_contacts(
        &self,
        account: &str,
        query: &str,
        own_addresses: &[String],
        limit: usize,
    ) -> Result<Vec<crate::contacts::ContactSuggestion>, rusqlite::Error> {
        let limit = limit.clamp(1, crate::contacts::MAX_CONTACT_LIMIT);
        let mut rows = self.recent_contact_rows(
            account,
            crate::contacts::RECENT_CONTACT_SAMPLE_LIMIT,
            crate::contacts::SENT_CONTACT_SAMPLE_LIMIT,
        )?;
        self.hydrate_and_cache_contact_rows(&mut rows);
        let first_pass = crate::contacts::rank_contacts(&rows, query, own_addresses, limit, None);
        if !query.trim().is_empty() && first_pass.len() < limit {
            if let Some(fts_expr) = crate::contacts::build_contact_fts_prefix_expression(query) {
                let mut extra = self.prefix_contact_rows(
                    account,
                    &fts_expr,
                    crate::contacts::FALLBACK_PREFIX_ROW_LIMIT,
                )?;
                if !extra.is_empty() {
                    self.hydrate_and_cache_contact_rows(&mut extra);
                    rows.extend(extra);
                    return Ok(crate::contacts::rank_contacts(
                        &rows,
                        query,
                        own_addresses,
                        limit,
                        None,
                    ));
                }
            }
        }
        Ok(first_pass)
    }

    /// 一条线程的全部消息，**时间正序**——线程是要从头读到尾的，不是列表。
    /// 跨文件夹：收件箱里的来信与已发送里的回复本来就属于同一条会话。
    pub fn thread_summaries(
        &self,
        account: &str,
        thread_id: i64,
    ) -> Result<Vec<MessageSummary>, rusqlite::Error> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT {SUMMARY_COLUMNS} {MESSAGE_FROM}
                 WHERE {VISIBLE} AND m.account = ?1 AND m.thread_id = ?2
                 ORDER BY m.sort_at ASC, m.id ASC"
            ))?;
            let rows = stmt.query_map(params![account, thread_id], decode_summary_row)?;
            rows.collect()
        })
    }

    /// 某封消息所属线程的 id。`folder` 为 `Some` 时预解析 `folder_id` 直接点查；
    /// `folder` 为 `None` 时沿用 `get_message` 的固定消歧规则，无 `TEMP B-TREE`。
    pub fn thread_of(
        &self,
        account: &str,
        folder: Option<&str>,
        uid: &str,
    ) -> Result<Option<i64>, rusqlite::Error> {
        self.with_read_conn(|conn| {
            if let Some(folder) = folder {
                let Some(folder_id) = lookup_folder(conn, account, folder)? else {
                    return Ok(None);
                };
                return conn
                    .prepare_cached(
                        "SELECT thread_id FROM messages
                         WHERE account = ?1 AND folder_id = ?2 AND uid = ?3 AND pending_removal = 0",
                    )?
                    .query_row(params![account, folder_id, uid], |row| row.get::<_, i64>(0))
                    .optional();
            }

            let folders: Vec<(i64, String)> = {
                let mut stmt = conn.prepare_cached(
                    "SELECT id, role FROM folders WHERE account = ?1
                     ORDER BY (role = 'inbox') DESC, id ASC",
                )?;
                let rows = stmt.query_map(params![account], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })?;
                rows.collect::<Result<Vec<_>, _>>()?
            };
            let mut stmt = conn.prepare_cached(
                "SELECT id, thread_id FROM messages
                 WHERE account = ?1 AND folder_id = ?2 AND uid = ?3 AND pending_removal = 0",
            )?;
            let mut best: Option<(bool, i64, i64)> = None;
            for (folder_id, role) in &folders {
                let is_inbox = role == "inbox";
                if best.is_some_and(|(best_inbox, _, _)| best_inbox && !is_inbox) {
                    break;
                }
                if let Some((row_id, thread_id)) = stmt
                    .query_row(params![account, *folder_id, uid], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                    })
                    .optional()?
                {
                    let replace = match best {
                        None => true,
                        Some((best_inbox, best_id, _)) => {
                            (is_inbox && !best_inbox)
                                || (is_inbox == best_inbox && row_id < best_id)
                        }
                    };
                    if replace {
                        best = Some((is_inbox, row_id, thread_id));
                    }
                }
            }
            Ok(best.map(|(_, _, thread_id)| thread_id))
        })
    }

    /// 索引回填的当前进度。
    pub fn search_index_status(&self) -> Result<IndexProgress, rusqlite::Error> {
        self.with_read_conn(read_index_progress)
    }

    /// 只读快检 `index_state.done`，不抢占写连接互斥锁，也不开启 `IMMEDIATE` 事务。
    pub(crate) fn is_search_index_done(&self) -> Result<bool, rusqlite::Error> {
        self.with_idle_writer_or_read_conn(|conn| Ok(read_index_state(conn)?.1))
    }

    /// 推进一批索引回填（ADR-0029 决策 9）。
    ///
    /// **游标与索引写入在同一个事务里提交**，所以崩溃后从上次提交处续跑，不重复也不遗漏。
    /// 游标从 `MAX(id)` 向下走：最近的邮件最先可搜。
    pub fn backfill_search_index(&self, batch: usize) -> Result<IndexProgress, rusqlite::Error> {
        self.backfill_search_index_counted(batch)
            .map(|(progress, _)| progress)
    }

    fn backfill_search_index_counted(
        &self,
        batch: usize,
    ) -> Result<(IndexProgress, usize), rusqlite::Error> {
        if self.is_search_index_done()? {
            return Ok((
                IndexProgress {
                    pending: 0,
                    done: true,
                },
                0,
            ));
        }
        let batch = batch.max(1);
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (cursor, done) = read_index_state(&tx)?;
        if done {
            tx.commit()?;
            return Ok((
                IndexProgress {
                    pending: 0,
                    done: true,
                },
                0,
            ));
        }
        let rows: Vec<(i64, MailMessage)> = {
            let mut stmt = tx.prepare_cached(
                "SELECT m.id, m.account, m.subject, m.sender, m.recipient, m.cc,
                        COALESCE(b.body, ''), m.message_id, m.in_reply_to, m.reference_ids
                 FROM messages m
                 LEFT JOIN message_bodies b ON b.message_id = m.id
                 WHERE m.id <= ?1 ORDER BY m.id DESC LIMIT ?2",
            )?;
            let mapped = stmt.query_map(params![cursor, batch as i64], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    MailMessage {
                        account: row.get(1)?,
                        subject: row.get(2)?,
                        sender: row.get(3)?,
                        recipient: row.get(4)?,
                        cc: row.get(5)?,
                        body: row.get(6)?,
                        message_id: row.get(7)?,
                        in_reply_to: row.get(8)?,
                        references: row.get(9)?,
                        ..MailMessage::default()
                    },
                ))
            })?;
            mapped.collect::<Result<Vec<_>, _>>()?
        };
        let indexed_count = rows.len();
        let mut lowest = cursor;
        for (row_id, message) in &rows {
            index_message(&tx, *row_id, message)?;
            assign_thread(&tx, &message.account, *row_id, message)?;
            lowest = *row_id;
        }
        // 取不满一批 = 下面已经没有行了，直接收尾；否则继续从这批最小 id 之下走。
        let next_cursor = if indexed_count < batch { 0 } else { lowest - 1 };
        let finished = next_cursor <= 0;
        tx.execute(
            "UPDATE index_state SET cursor = ?1, done = ?2 WHERE name = 'search'",
            params![next_cursor.max(0), finished],
        )?;
        let progress = read_index_progress(&tx)?;
        tx.commit()?;
        Ok((progress, indexed_count))
    }

    /// 丢弃并重建整个检索索引与线程图。回填游标重置到 `MAX(id)`，由后台任务重新推进。
    pub fn rebuild_search_index(&self) -> Result<(), rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM messages_fts", [])?;
        tx.execute("DELETE FROM thread_refs", [])?;
        tx.execute("UPDATE messages SET thread_id = 0", [])?;
        tx.execute(
            "INSERT OR REPLACE INTO index_state (name, cursor, done)
               SELECT 'search', COALESCE(MAX(id), 0),
                      CASE WHEN MAX(id) IS NULL THEN 1 ELSE 0 END
               FROM messages",
            [],
        )?;
        tx.commit()?;
        self.search_backfill_wake.notify_one();
        Ok(())
    }

    /// 最后落库的一条消息（插入序，非排序序；测试断言用）。
    pub fn latest(&self) -> Result<Option<MailMessage>, rusqlite::Error> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT {MESSAGE_COLUMNS} {MESSAGE_WITH_BODY_FROM} WHERE {VISIBLE} ORDER BY m.id DESC LIMIT 1"
            ))?;
            let mut rows = stmt.query([])?;
            let Some(row) = rows.next()? else {
                return Ok(None);
            };
            Ok(Some(decode_message_row(row)?))
        })
    }

    /// 该 (account, uid) 是否已发过 otp 通知（持久化去重，重启有效）。
    pub fn is_notified(&self, account: &str, uid: &str) -> Result<bool, rusqlite::Error> {
        self.with_idle_writer_or_read_conn(|conn| {
            let n: i64 = conn
                .prepare_cached(
                    "SELECT COUNT(*) FROM otp_notifications WHERE account = ?1 AND uid = ?2",
                )?
                .query_row(params![account, uid], |r| r.get(0))?;
            Ok(n > 0)
        })
    }

    /// 标记 (account, uid) 已发过 otp 通知；重复标记幂等返回 `Ok(false)`。
    pub fn mark_notified(&self, account: &str, uid: &str) -> Result<bool, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute(
            "INSERT OR IGNORE INTO otp_notifications (account, uid, notified_at)
             VALUES (?1, ?2, unixepoch())",
            params![account, uid],
        )?;
        Ok(n > 0)
    }

    // —— 文件夹（ADR-0026） ——

    /// 登记或更新一个文件夹，并标记它在最近一次 `LIST` 中出现过。
    /// 游标（`uid_validity` / `last_seen_uid`）不在此处改动。
    pub fn upsert_folder(
        &self,
        account: &str,
        name: &str,
        display_name: &str,
        role: Option<FolderRole>,
    ) -> Result<i64, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO folders (account, name, role, display_name, present)
             VALUES (?1, ?2, ?3, ?4, 1)
             ON CONFLICT(account, name) DO UPDATE SET
               role = excluded.role,
               display_name = excluded.display_name,
               present = 1",
            params![account, name, FolderRole::to_column(role), display_name],
        )?;
        lookup_folder(&conn, account, name)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
    }

    /// 在单次 `IMMEDIATE` 事务内原子完成 `mark_absent_folders` 与全量文件夹登记（Phase 1b）：
    /// - 保持 `PRAGMA synchronous = FULL`；
    /// - 全批要么全部提交要么全部回滚，绝不提交半批；
    /// - 既有行 `(role, display_name, present = 1)` 完全未变化时跳过冗余写，稳态重连零写页、零 fsync；
    /// - 按输入顺序返回各文件夹对应的 `folder_id`。
    pub fn upsert_folders_batch(
        &self,
        account: &str,
        folders: &[FolderUpsert],
    ) -> Result<Vec<i64>, rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut existing: HashMap<String, (i64, Option<FolderRole>, String, bool)> = HashMap::new();
        {
            let mut stmt = tx.prepare_cached(
                "SELECT id, name, role, display_name, present FROM folders WHERE account = ?1",
            )?;
            let rows = stmt.query_map(params![account], |row| {
                let id: i64 = row.get(0)?;
                let name: String = row.get(1)?;
                let role_col: String = row.get(2)?;
                let display_name: String = row.get(3)?;
                let present: i64 = row.get(4)?;
                Ok((
                    id,
                    name,
                    FolderRole::parse(&role_col),
                    display_name,
                    present != 0,
                ))
            })?;
            for row in rows {
                let (id, name, role, display_name, present) = row?;
                existing.insert(name, (id, role, display_name, present));
            }
        }

        let present_names: HashSet<&str> = folders.iter().map(|item| item.name.as_str()).collect();
        let mut absent_ids: Vec<i64> = Vec::new();
        for (name, (id, _, _, present)) in &existing {
            if *present && !present_names.contains(name.as_str()) {
                absent_ids.push(*id);
            }
        }
        if !absent_ids.is_empty() {
            let mut mark_absent_stmt =
                tx.prepare_cached("UPDATE folders SET present = 0 WHERE id = ?1")?;
            for id in absent_ids {
                mark_absent_stmt.execute(params![id])?;
            }
        }

        let mut ids = Vec::with_capacity(folders.len());
        {
            let mut upsert_stmt = tx.prepare_cached(
                "INSERT INTO folders (account, name, role, display_name, present)
                 VALUES (?1, ?2, ?3, ?4, 1)
                 ON CONFLICT(account, name) DO UPDATE SET
                   role = excluded.role,
                   display_name = excluded.display_name,
                   present = 1",
            )?;
            for item in folders {
                if let Some((id, role, display_name, present)) = existing.get(&item.name) {
                    if *present && *role == item.role && display_name == &item.display_name {
                        ids.push(*id);
                        continue;
                    }
                }
                upsert_stmt.execute(params![
                    account,
                    item.name,
                    FolderRole::to_column(item.role),
                    item.display_name,
                ])?;
                let id = lookup_folder(&tx, account, &item.name)?
                    .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
                existing.insert(
                    item.name.clone(),
                    (id, item.role, item.display_name.clone(), true),
                );
                ids.push(id);
            }
        }

        tx.commit()?;
        Ok(ids)
    }

    /// 把该账户下**不在**本次 `LIST` 结果里的文件夹标记为缺席。
    ///
    /// 只标记，不删除：`LIST` 是文件夹清单的权威，不是删除用户邮件的授权
    /// （ADR-0026 决策 8）。返回被标记的行数。
    pub fn mark_absent_folders(
        &self,
        account: &str,
        present_names: &[String],
    ) -> Result<usize, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        if present_names.is_empty() {
            return conn.execute(
                "UPDATE folders SET present = 0 WHERE account = ?1 AND present = 1",
                params![account],
            );
        }
        let placeholders = (2..present_names.len() + 2)
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut bound: Vec<&dyn rusqlite::ToSql> = vec![&account];
        for name in present_names {
            bound.push(name);
        }
        conn.execute(
            &format!(
                "UPDATE folders SET present = 0
                 WHERE account = ?1 AND present = 1 AND name NOT IN ({placeholders})"
            ),
            bound.as_slice(),
        )
    }

    /// 列出文件夹（账户内按 role 优先级、再按展示名）。`None` 列全部账户。
    pub fn list_folders(
        &self,
        account: Option<&str>,
    ) -> Result<Vec<FolderRecord>, rusqlite::Error> {
        self.with_read_conn(|conn| match account {
            Some(account) => {
                let mut stmt = conn.prepare_cached(&format!(
                    "SELECT {FOLDER_COLUMNS} FROM folders WHERE account = ?1
                     ORDER BY account, display_name, id"
                ))?;
                let rows = stmt.query_map(params![account], decode_folder_row)?;
                rows.collect()
            }
            None => {
                let mut stmt = conn.prepare_cached(&format!(
                    "SELECT {FOLDER_COLUMNS} FROM folders ORDER BY account, display_name, id"
                ))?;
                let rows = stmt.query_map([], decode_folder_row)?;
                rows.collect()
            }
        })
    }

    /// 同步冷启读取缓存文件夹目录：无活跃 UI 读者且写连接空闲时复用写连接，避免无头启动拉起多余 RO 连接。
    pub(crate) fn list_folders_for_sync(
        &self,
        account: &str,
    ) -> Result<Vec<FolderRecord>, rusqlite::Error> {
        self.with_idle_writer_or_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT {FOLDER_COLUMNS} FROM folders WHERE account = ?1
                 ORDER BY account, display_name, id"
            ))?;
            let rows = stmt.query_map(params![account], decode_folder_row)?;
            rows.collect()
        })
    }

    pub fn folder_by_name(
        &self,
        account: &str,
        name: &str,
    ) -> Result<Option<FolderRecord>, rusqlite::Error> {
        self.with_idle_writer_or_read_conn(|conn| {
            conn.prepare_cached(&format!(
                "SELECT {FOLDER_COLUMNS} FROM folders WHERE account = ?1 AND name = ?2"
            ))?
            .query_row(params![account, normalized_folder(name)], decode_folder_row)
            .optional()
        })
    }

    /// 列出文件夹及其可见消息总数/未读数（Schema v13：单次 `LEFT JOIN folder_stats` O(N_folders)，
    /// 零扫描 `messages`，并与列表 `pending_removal = 0` 可见性口径严格对齐）。
    pub fn list_folders_with_counts(
        &self,
        account: Option<&str>,
    ) -> Result<Vec<(FolderRecord, i64, i64)>, rusqlite::Error> {
        self.with_read_conn(|conn| list_folders_with_counts_on_conn(conn, account))
    }

    /// 文件夹内的可见消息总数与未读数（Schema v13：O(1) 主键点查 `folder_stats`）。
    pub fn folder_counts(&self, folder_id: i64) -> Result<(i64, i64), rusqlite::Error> {
        self.with_read_conn(|conn| {
            let row = conn
                .prepare_cached(SQL_FOLDER_COUNTS_BY_ID)?
                .query_row(params![folder_id], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            Ok(row.unwrap_or((0, 0)))
        })
    }

    /// 从 `messages` 离线/显式全量重算 `folder_stats`（原子 `IMMEDIATE` 事务）。
    pub fn recompute_folder_stats(&self) -> Result<(), rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        migrations::recompute_folder_stats_in_tx(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// 推进增量游标。`uid_validity` 一并写入，使「已同步过」这件事有据可查。
    pub fn advance_folder_cursor(
        &self,
        folder_id: i64,
        uid_validity: u32,
        last_seen_uid: Option<u32>,
        synced_at: u64,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE folders SET uid_validity = ?2,
               last_seen_uid = MAX(COALESCE(last_seen_uid, 0), COALESCE(?3, 0)),
               synced_at = ?4
             WHERE id = ?1",
            params![
                folder_id,
                uid_validity as i64,
                last_seen_uid.map(|value| value as i64),
                synced_at as i64,
            ],
        )?;
        Ok(())
    }

    /// `UIDVALIDITY` 翻转：该文件夹的消息与附件删除、游标清零、写入新的 `uid_validity`。
    ///
    /// 单个 IMMEDIATE 事务内完成——中途崩溃整体回滚，下次连接重放（ADR-0026 决策 5）。
    /// 返回删除的消息行数。
    pub fn rebuild_folder(
        &self,
        folder_id: i64,
        uid_validity: u32,
    ) -> Result<usize, rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM attachments WHERE (account, folder_id, uid) IN
               (SELECT account, folder_id, uid FROM messages WHERE folder_id = ?1)",
            params![folder_id],
        )?;
        let removed = tx.execute("DELETE FROM messages WHERE folder_id = ?1", params![folder_id])?;
        tx.execute("DELETE FROM folder_stats WHERE folder_id = ?1", params![folder_id])?;
        tx.execute(
            "UPDATE folders SET uid_validity = ?2, last_seen_uid = NULL WHERE id = ?1",
            params![folder_id, uid_validity as i64],
        )?;
        tx.commit()?;
        Ok(removed)
    }

    // —— 写路径与离线队列（ADR-0027） ——

    /// 乐观置位 + 入队，**同一个 IMMEDIATE 事务**。返回实际入队的条数
    /// （库里不存在的 uid 直接跳过）。
    pub fn queue_flag_ops(
        &self,
        account: &str,
        folder: &str,
        uids: &[String],
        flag: MessageFlag,
        value: bool,
        now: u64,
    ) -> Result<usize, rusqlite::Error> {
        Ok(self
            .queue_flag_receipt(account, folder, uids, flag, value, now)?
            .queued_uids
            .len())
    }

    pub fn queue_flag_receipt(
        &self,
        account: &str,
        folder: &str,
        uids: &[String],
        flag: MessageFlag,
        value: bool,
        now: u64,
    ) -> Result<WriteReceipt, rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(folder_id) = lookup_folder(&tx, account, folder)? else {
            return Ok(WriteReceipt {
                missing_uids: uids.to_vec(),
                ..Default::default()
            });
        };
        let column = flag.column();
        let mut receipt = WriteReceipt::default();
        let mut visited = std::collections::HashSet::new();
        for uid in uids {
            if !visited.insert(uid) {
                continue;
            }
            let previous: Option<bool> = tx
                .query_row(
                    &format!(
                        "SELECT {column} FROM messages
                         WHERE account = ?1 AND folder_id = ?2 AND uid = ?3"
                    ),
                    params![account, folder_id, uid],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(previous) = previous else {
                receipt.missing_uids.push(uid.clone());
                continue;
            };
            if previous == value {
                receipt.unchanged_uids.push(uid.clone());
                continue;
            }
            tx.execute(
                &format!(
                    "UPDATE messages SET {column} = ?4, flags_local_at = ?5
                     WHERE account = ?1 AND folder_id = ?2 AND uid = ?3"
                ),
                params![account, folder_id, uid, value, now as i64],
            )?;
            let payload = serde_json::to_string(&FlagPayload {
                flag,
                value,
                previous,
            })
            .expect("载荷可序列化");
            insert_op(&tx, account, folder_id, uid, OpKind::Flag, &payload, now)?;
            receipt.queued_uids.push(uid.clone());
        }
        tx.commit()?;
        Ok(receipt)
    }

    /// 乐观移除 + 入队移动。源行立刻对列表不可见（ADR-0027 决策 5）。
    pub fn queue_move_ops(
        &self,
        account: &str,
        folder: &str,
        uids: &[String],
        target: &str,
        now: u64,
    ) -> Result<usize, rusqlite::Error> {
        Ok(self
            .queue_move_receipt(account, folder, uids, target, now)?
            .queued_uids
            .len())
    }

    pub fn queue_move_receipt(
        &self,
        account: &str,
        folder: &str,
        uids: &[String],
        target: &str,
        now: u64,
    ) -> Result<WriteReceipt, rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(folder_id) = lookup_folder(&tx, account, folder)? else {
            return Ok(WriteReceipt {
                missing_uids: uids.to_vec(),
                ..Default::default()
            });
        };
        let payload = serde_json::to_string(&MovePayload {
            target: target.to_string(),
        })
        .expect("载荷可序列化");
        let mut receipt = WriteReceipt::default();
        let mut visited = std::collections::HashSet::new();
        for uid in uids {
            if !visited.insert(uid) {
                continue;
            }
            let affected = tx.execute(
                "UPDATE messages SET pending_removal = 1
                 WHERE account = ?1 AND folder_id = ?2 AND uid = ?3 AND pending_removal = 0",
                params![account, folder_id, uid],
            )?;
            if affected == 0 {
                receipt.missing_uids.push(uid.clone());
                continue;
            }
            insert_op(&tx, account, folder_id, uid, OpKind::Move, &payload, now)?;
            receipt.queued_uids.push(uid.clone());
        }
        tx.commit()?;
        Ok(receipt)
    }

    /// 入队一条「归档到已发送」（ADR-0028 决策 9）。
    ///
    /// `raw` 是**投递出去的那一份**报文——组装结果一定是纯 ASCII，因此可以原样进 TEXT 列。
    /// 账户没有已发送文件夹时返回 `Ok(false)`：没有归档目标，静默跳过而不是造一个。
    pub fn queue_append_op(
        &self,
        account: &str,
        sent_folder: &str,
        raw: &str,
        now: u64,
    ) -> Result<bool, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let Some(folder_id) = lookup_folder(&conn, account, sent_folder)? else {
            return Ok(false);
        };
        insert_op(&conn, account, folder_id, "", OpKind::Append, raw, now)?;
        Ok(true)
    }

    /// 崩溃或失联后停在 `in_flight` 的 op 与「命令发出未见响应」是同一种处境：
    /// 可重放的回到 `pending`，不可重放的落到 `unknown`（ADR-0027 决策 2）。
    pub fn recover_in_flight_ops(&self, account: &str, now: u64) -> Result<usize, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE pending_ops
             SET state = CASE WHEN kind = 'flag' THEN 'pending' ELSE 'unknown' END,
                 -- flag 幂等可重放；move / append 重放会产生重复副本。
                 detail = CASE WHEN kind = 'flag' THEN detail
                          ELSE '连接中断，命令是否送达未知' END,
                 updated_at = ?2
             WHERE account = ?1 AND state = 'in_flight'",
            params![account, now as i64],
        )
    }

    /// 取下一条待执行 op 并置为 `in_flight`。
    pub fn claim_next_op(
        &self,
        account: &str,
        now: u64,
    ) -> Result<Option<PendingOp>, rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let claimed = tx
            .query_row(
                &format!(
                    "SELECT {PENDING_OP_COLUMNS} {PENDING_OP_FROM}
                     WHERE o.account = ?1 AND o.state = 'pending' ORDER BY o.id LIMIT 1"
                ),
                params![account],
                decode_pending_op_row,
            )
            .optional()?;
        let Some(mut op) = claimed else {
            tx.commit()?;
            return Ok(None);
        };
        tx.execute(
            "UPDATE pending_ops SET state = 'in_flight', attempts = attempts + 1, updated_at = ?2
             WHERE id = ?1",
            params![op.id, now as i64],
        )?;
        tx.commit()?;
        op.state = OpState::InFlight;
        op.attempts += 1;
        Ok(Some(op))
    }

    /// 取下一波待执行 op 并置为 `in_flight`（P1-19：仅批量幂等的 `Flag` op，`Move`/`Append` 保持单条）。
    ///
    /// 严格按 `id ASC` 取同一 `(account, folder_id)` 内连续的合法 `Flag` op 前缀作为因果波（causal wave），
    /// 绝不将任何 `Flag` op 重排到同一队列中 `Move`/`Append` 或跨文件夹 op 之前。
    pub fn claim_next_op_wave(
        &self,
        account: &str,
        max_flag_batch: usize,
        now: u64,
    ) -> Result<Vec<PendingOp>, rusqlite::Error> {
        let limit = max_flag_batch.max(1) as i64;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows: Vec<PendingOp> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT {PENDING_OP_COLUMNS} {PENDING_OP_FROM}
                 WHERE o.account = ?1 AND o.state = 'pending' ORDER BY o.id LIMIT ?2"
            ))?;
            let iter = stmt.query_map(params![account, limit], decode_pending_op_row)?;
            iter.collect::<Result<Vec<_>, _>>()?
        };
        if rows.is_empty() {
            tx.commit()?;
            return Ok(Vec::new());
        }

        let is_batchable_flag = |op: &PendingOp| -> bool {
            op.kind == OpKind::Flag
                && !op.folder.is_empty()
                && op.flag_payload().is_some()
                && op.uid.parse::<u32>().is_ok_and(|uid| uid > 0)
        };

        let mut claimed: Vec<PendingOp> = Vec::new();
        let mut iter = rows.into_iter();
        let head = iter.next().expect("non-empty rows");
        let head_folder_id = head.folder_id;
        let batchable = is_batchable_flag(&head);
        claimed.push(head);
        if batchable {
            for op in iter {
                if op.folder_id == head_folder_id && is_batchable_flag(&op) {
                    claimed.push(op);
                } else {
                    break;
                }
            }
        }

        {
            let mut stmt = tx.prepare_cached(
                "UPDATE pending_ops SET state = 'in_flight', attempts = attempts + 1, updated_at = ?2
                 WHERE id = ?1",
            )?;
            for op in &mut claimed {
                stmt.execute(params![op.id, now as i64])?;
                op.state = OpState::InFlight;
                op.attempts += 1;
            }
        }
        tx.commit()?;
        Ok(claimed)
    }

    /// 在单个 SQLite 事务中原子落定一批 `Flag` op（以及可选地将未发出的尾部 op 退回 `pending`）。
    ///
    /// 保持 ADR-0027 语义：`Unknown` 对可重放的 `Flag` 自动回到 `pending`（超过
    /// [`MAX_AUTO_ATTEMPTS`] 才转 `failed`）；全部失败且无后续成功覆盖的 `(folder_id, uid, flag)`
    /// 按逆序还原为最早失败 op 的 `previous` 标记位。
    pub fn finish_flag_ops_batch(
        &self,
        settlements: &[(&PendingOp, OpState, &str)],
        requeue_unexecuted: &[&PendingOp],
        now: u64,
    ) -> Result<Vec<OpState>, rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut settled_states = Vec::with_capacity(settlements.len());
        let mut succeeded_keys: std::collections::HashSet<(i64, String, &'static str)> =
            std::collections::HashSet::new();

        {
            let mut update_stmt = tx.prepare_cached(
                "UPDATE pending_ops SET state = ?2, detail = ?3, updated_at = ?4 WHERE id = ?1",
            )?;
            for &(op, outcome, detail) in settlements {
                let mut settled = outcome;
                if outcome == OpState::Unknown && op.kind.replayable() {
                    settled = if op.attempts >= MAX_AUTO_ATTEMPTS {
                        OpState::Failed
                    } else {
                        OpState::Pending
                    };
                }
                if op.kind == OpKind::Flag && settled == OpState::Done {
                    if let Some(payload) = op.flag_payload() {
                        succeeded_keys.insert((op.folder_id, op.uid.clone(), payload.flag.as_str()));
                    }
                }
                update_stmt.execute(params![op.id, settled.as_str(), detail, now as i64])?;
                settled_states.push(settled);
            }
        }

        // 逆序还原失败 op 的本地标记（跳过本批中已有后续成功 op 覆盖的 (folder_id, uid, flag)）。
        for (&(op, _, _), &settled) in settlements.iter().zip(settled_states.iter()).rev() {
            if op.kind == OpKind::Flag && settled == OpState::Failed {
                if let Some(payload) = op.flag_payload() {
                    if !succeeded_keys.contains(&(op.folder_id, op.uid.clone(), payload.flag.as_str())) {
                        tx.execute(
                            &sql_restore_flag_by_uid(payload.flag.column()),
                            params![op.account, op.folder_id, op.uid, payload.previous],
                        )?;
                    }
                }
            }
        }

        if !requeue_unexecuted.is_empty() {
            let mut requeue_stmt = tx.prepare_cached(
                "UPDATE pending_ops
                 SET state = 'pending',
                     attempts = CASE WHEN attempts > 0 THEN attempts - 1 ELSE 0 END,
                     updated_at = ?2
                 WHERE id = ?1 AND state = 'in_flight'",
            )?;
            for op in requeue_unexecuted {
                requeue_stmt.execute(params![op.id, now as i64])?;
            }
        }

        tx.commit()?;
        Ok(settled_states)
    }

    /// 落定一条 op，并施加它对本地状态的后果（ADR-0027 决策 2/5）。
    ///
    /// `Unknown` 对可重放的种类不是终态：回到 `pending` 自动重试，超过
    /// [`MAX_AUTO_ATTEMPTS`] 才转 `failed`。
    pub fn finish_op(
        &self,
        op: &PendingOp,
        outcome: OpState,
        detail: &str,
        now: u64,
    ) -> Result<OpState, rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut settled = outcome;
        if outcome == OpState::Unknown && op.kind.replayable() {
            settled = if op.attempts >= MAX_AUTO_ATTEMPTS {
                OpState::Failed
            } else {
                OpState::Pending
            };
        }
        match (op.kind, settled) {
            (OpKind::Move, OpState::Done) => {
                // 目标文件夹会分配一个全新的 UID，源行到此为止。
                // 带上 `account = ?1` 精准命中 `idx_attachments_folder_part` 与
                // `idx_messages_account_folder_uid`（O(log N) 点查，避免按文件夹全扫）。
                tx.execute(
                    SQL_DELETE_ATTACHMENTS_BY_UID,
                    params![op.account, op.folder_id, op.uid],
                )?;
                tx.execute(
                    SQL_DELETE_MESSAGE_BY_UID,
                    params![op.account, op.folder_id, op.uid],
                )?;
            }
            (OpKind::Move, OpState::Failed) => {
                // 移动没成：消息回到源文件夹。
                tx.execute(
                    SQL_CLEAR_PENDING_REMOVAL_BY_UID,
                    params![op.account, op.folder_id, op.uid],
                )?;
            }
            (OpKind::Flag, OpState::Failed) => {
                // 还原成用户点击之前的样子，并交出保护——让对账以服务器为准。
                if let Some(payload) = op.flag_payload() {
                    tx.execute(
                        &sql_restore_flag_by_uid(payload.flag.column()),
                        params![op.account, op.folder_id, op.uid, payload.previous],
                    )?;
                }
            }
            _ => {}
        }
        // `Append` 的 payload 是整封原始 MIME 报文：仅在 `Done` 终态释放；
        // `Failed`/`Unknown` 绝不清空，保证 `resolve_op(retry=true)` 重发完整原信。
        if op.kind == OpKind::Append && settled == OpState::Done {
            tx.execute(
                "UPDATE pending_ops SET state = ?2, detail = ?3, payload = '', updated_at = ?4 WHERE id = ?1",
                params![op.id, settled.as_str(), detail, now as i64],
            )?;
        } else {
            tx.execute(
                "UPDATE pending_ops SET state = ?2, detail = ?3, updated_at = ?4 WHERE id = ?1",
                params![op.id, settled.as_str(), detail, now as i64],
            )?;
        }
        tx.commit()?;
        Ok(settled)
    }

    /// 列出 op。`only_open` 为真时只返回未落定的（`pending`/`in_flight`/`unknown`）。
    pub fn list_pending_ops(
        &self,
        account: Option<&str>,
        only_open: bool,
        limit: usize,
    ) -> Result<Vec<PendingOp>, rusqlite::Error> {
        self.with_read_conn(|conn| {
            let mut clauses: Vec<String> = Vec::new();
            let mut bound: Vec<String> = Vec::new();
            if let Some(account) = account {
                bound.push(account.to_string());
                clauses.push(format!("o.account = ?{}", bound.len()));
            }
            if only_open {
                clauses.push("o.state IN ('pending', 'in_flight', 'unknown')".into());
            }
            let filter = if clauses.is_empty() {
                String::new()
            } else {
                format!("WHERE {}", clauses.join(" AND "))
            };
            let limit = limit as i64;
            let mut stmt = conn.prepare(&format!(
                "SELECT {PENDING_OP_COLUMNS} {PENDING_OP_FROM} {filter}
                 ORDER BY o.id DESC LIMIT ?{}",
                bound.len() + 1
            ))?;
            let mut params: Vec<&dyn rusqlite::ToSql> =
                bound.iter().map(|value| value as &dyn rusqlite::ToSql).collect();
            params.push(&limit);
            let rows = stmt.query_map(params.as_slice(), decode_pending_op_row)?;
            rows.collect()
        })
    }

    /// 用户裁决一条已落定但未成功的 op。
    ///
    /// `retry` = 重新入队；否则放弃——清掉乐观移除标记，让存在性对账收敛真相
    /// （ADR-0027 决策 5/6）。
    pub fn resolve_op(
        &self,
        id: i64,
        retry: bool,
        now: u64,
    ) -> Result<Option<PendingOp>, rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = tx
            .query_row(
                &format!("SELECT {PENDING_OP_COLUMNS} {PENDING_OP_FROM} WHERE o.id = ?1"),
                params![id],
                decode_pending_op_row,
            )
            .optional()?;
        let Some(op) = existing else {
            tx.commit()?;
            return Ok(None);
        };
        if matches!(op.state, OpState::Pending | OpState::InFlight | OpState::Done) {
            // 还没落定、或者已经成功的 op 不接受裁决。
            tx.commit()?;
            return Ok(Some(op));
        }
        if retry {
            // 已被用户显式放弃并清空原信的 Append 不得再重发空信。
            if op.kind == OpKind::Append && op.payload.is_empty() {
                tx.commit()?;
                return Ok(Some(op));
            }
            tx.execute(
                "UPDATE pending_ops SET state = 'pending', attempts = 0, detail = '',
                   updated_at = ?2 WHERE id = ?1",
                params![id, now as i64],
            )?;
        } else {
            // 显式用户放弃：`Append` 已进入不可重试终态，释放可能数 MB 的原信 payload。
            if op.kind == OpKind::Append {
                tx.execute(
                    "UPDATE pending_ops SET state = 'failed', detail = '用户放弃', payload = '', updated_at = ?2
                     WHERE id = ?1",
                    params![id, now as i64],
                )?;
            } else {
                tx.execute(
                    "UPDATE pending_ops SET state = 'failed', detail = '用户放弃', updated_at = ?2
                     WHERE id = ?1",
                    params![id, now as i64],
                )?;
            }
            if op.kind == OpKind::Move {
                tx.execute(
                    SQL_CLEAR_PENDING_REMOVAL_BY_UID,
                    params![op.account, op.folder_id, op.uid],
                )?;
            }
        }
        let updated = tx.query_row(
            &format!("SELECT {PENDING_OP_COLUMNS} {PENDING_OP_FROM} WHERE o.id = ?1"),
            params![id],
            decode_pending_op_row,
        )?;
        tx.commit()?;
        Ok(Some(updated))
    }

    /// 与服务器对账标记位。
    ///
    /// 两条护栏（ADR-0027 决策 6）：最近 `protect_after` 之后有本地乐观改写的行跳过；
    /// 任何还有未落定 op 的 `(folder, uid)` 跳过。`full` 为真（本轮拿到了完整 UID 集合）
    /// 时顺带做存在性对账——本地有、服务器没有的行删除。
    pub fn reconcile_flags(
        &self,
        folder_id: i64,
        observed: &[(u32, ObservedFlags)],
        full: bool,
        protect_after: u64,
    ) -> Result<ReconcileOutcome, rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(account): Option<String> = tx
            .query_row(
                "SELECT account FROM folders WHERE id = ?1",
                params![folder_id],
                |row| row.get(0),
            )
            .optional()?
        else {
            tx.commit()?;
            return Ok(ReconcileOutcome::default());
        };
        let mut protected_uids: std::collections::HashSet<String> = std::collections::HashSet::new();
        {
            let mut stmt = tx.prepare(
                "SELECT uid FROM pending_ops
                 WHERE account = ?1 AND folder_id = ?2 AND state IN ('pending', 'in_flight', 'unknown')",
            )?;
            let rows = stmt.query_map(params![account, folder_id], |row| row.get::<_, String>(0))?;
            for uid in rows {
                protected_uids.insert(uid?);
            }
        }

        let mut outcome = ReconcileOutcome::default();
        {
            let mut update_stmt = tx.prepare_cached(SQL_RECONCILE_UPDATE_FLAGS_BY_UID)?;
            for (uid, flags) in observed {
                let uid = uid.to_string();
                if protected_uids.contains(&uid) {
                    outcome.protected += 1;
                    continue;
                }
                let updated = update_stmt.execute(params![
                    account,
                    folder_id,
                    uid,
                    flags.seen,
                    flags.flagged,
                    flags.answered,
                    flags.deleted,
                    protect_after as i64,
                ])?;
                outcome.updated += updated;
            }
        }

        if full {
            let mut existing: Vec<String> = Vec::new();
            {
                let mut stmt = tx.prepare_cached(
                    "SELECT uid FROM messages
                     WHERE account = ?1 AND folder_id = ?2
                       AND (flags_local_at IS NULL OR flags_local_at <= ?3)",
                )?;
                let rows =
                    stmt.query_map(params![account, folder_id, protect_after as i64], |row| {
                        row.get::<_, String>(0)
                    })?;
                for uid in rows {
                    existing.push(uid?);
                }
            }
            let seen_uids: HashSet<String> =
                observed.iter().map(|(uid, _)| uid.to_string()).collect();
            let mut del_att_stmt = tx.prepare_cached(SQL_DELETE_ATTACHMENTS_BY_UID)?;
            let mut del_msg_stmt = tx.prepare_cached(SQL_DELETE_MESSAGE_BY_UID)?;
            for uid in existing {
                if seen_uids.contains(&uid) {
                    continue;
                }
                if protected_uids.contains(&uid) {
                    outcome.protected += 1;
                    continue;
                }
                // 服务器上已经没有它了：其他客户端 EXPUNGE 过。
                del_att_stmt.execute(params![account, folder_id, uid])?;
                outcome.removed += del_msg_stmt.execute(params![account, folder_id, uid])?;
            }
        }
        tx.commit()?;
        Ok(outcome)
    }

    /// 列出指定文件夹本地所有数字 UID（升序去重，命中覆盖索引 `idx_messages_account_folder_uid`）。
    /// 供 CONDSTORE 低频压缩 UID-set `EXPUNGE` 存在性对账使用。
    pub fn folder_numeric_uids(&self, folder_id: i64) -> Result<Vec<u32>, rusqlite::Error> {
        self.with_read_conn(|conn| {
            let Some(account): Option<String> = conn
                .prepare_cached("SELECT account FROM folders WHERE id = ?1")?
                .query_row(params![folder_id], |row| row.get(0))
                .optional()?
            else {
                return Ok(Vec::new());
            };
            let mut stmt = conn.prepare_cached(
                "SELECT uid FROM messages WHERE account = ?1 AND folder_id = ?2",
            )?;
            let mut uids = Vec::new();
            let rows = stmt.query_map(params![account, folder_id], |row| row.get::<_, String>(0))?;
            for uid in rows {
                if let Ok(parsed) = uid?.parse::<u32>() {
                    if parsed > 0 {
                        uids.push(parsed);
                    }
                }
            }
            uids.sort_unstable();
            uids.dedup();
            Ok(uids)
        })
    }

    /// CONDSTORE 低频存在性对账：删除 `checked_uids` 中已不在 `present_uids` 的本地邮件
    /// （跳过受活动 `pending_ops` 或近期 `flags_local_at` 保护的行）。
    pub fn reconcile_expunged_uids(
        &self,
        folder_id: i64,
        checked_uids: &[u32],
        present_uids: &HashSet<u32>,
        protect_after: u64,
    ) -> Result<ReconcileOutcome, rusqlite::Error> {
        let missing: Vec<u32> = checked_uids
            .iter()
            .copied()
            .filter(|uid| !present_uids.contains(uid))
            .collect();
        if missing.is_empty() {
            return Ok(ReconcileOutcome::default());
        }
        self.delete_expunged_uids_guarded(folder_id, &missing, protect_after)
    }

    /// QRESYNC `VANISHED` 对账：与本地数字 UID 求交集后删除（防止服务端超大范围 DoS），
    /// 同样遵循活动 `pending_ops` 与 `flags_local_at` 保护护栏。
    pub fn reconcile_vanished_uids(
        &self,
        folder_id: i64,
        vanished_ranges: &[std::ops::RangeInclusive<u32>],
        protect_after: u64,
    ) -> Result<ReconcileOutcome, rusqlite::Error> {
        if vanished_ranges.is_empty() {
            return Ok(ReconcileOutcome::default());
        }
        let local_uids = self.folder_numeric_uids(folder_id)?;
        let missing: Vec<u32> = local_uids
            .into_iter()
            .filter(|uid| vanished_ranges.iter().any(|range| range.contains(uid)))
            .collect();
        if missing.is_empty() {
            return Ok(ReconcileOutcome::default());
        }
        self.delete_expunged_uids_guarded(folder_id, &missing, protect_after)
    }

    fn delete_expunged_uids_guarded(
        &self,
        folder_id: i64,
        candidate_uids: &[u32],
        protect_after: u64,
    ) -> Result<ReconcileOutcome, rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(account): Option<String> = tx
            .prepare_cached("SELECT account FROM folders WHERE id = ?1")?
            .query_row(params![folder_id], |row| row.get(0))
            .optional()?
        else {
            tx.commit()?;
            return Ok(ReconcileOutcome::default());
        };
        let mut protected_uids: HashSet<String> = HashSet::new();
        {
            let mut stmt = tx.prepare_cached(
                "SELECT uid FROM pending_ops
                 WHERE account = ?1 AND folder_id = ?2 AND state IN ('pending', 'in_flight', 'unknown')",
            )?;
            let rows = stmt.query_map(params![account, folder_id], |row| row.get::<_, String>(0))?;
            for uid in rows {
                protected_uids.insert(uid?);
            }
        }
        let mut outcome = ReconcileOutcome::default();
        {
            let mut check_stmt = tx.prepare_cached(
                "SELECT flags_local_at FROM messages
                 WHERE account = ?1 AND folder_id = ?2 AND uid = ?3",
            )?;
            let mut del_att_stmt = tx.prepare_cached(SQL_DELETE_ATTACHMENTS_BY_UID)?;
            let mut del_msg_stmt = tx.prepare_cached(SQL_DELETE_MESSAGE_BY_UID)?;
            for uid in candidate_uids {
                let uid_str = uid.to_string();
                if protected_uids.contains(&uid_str) {
                    outcome.protected += 1;
                    continue;
                }
                let Some(flags_local_at) = check_stmt
                    .query_row(params![account, folder_id, uid_str], |row| {
                        row.get::<_, Option<i64>>(0)
                    })
                    .optional()?
                else {
                    continue;
                };
                if flags_local_at.is_some_and(|ts| ts > protect_after as i64) {
                    outcome.protected += 1;
                    continue;
                }
                del_att_stmt.execute(params![account, folder_id, uid_str])?;
                outcome.removed += del_msg_stmt.execute(params![account, folder_id, uid_str])?;
            }
        }
        tx.commit()?;
        Ok(outcome)
    }

    /// 记录 CONDSTORE 的 `HIGHESTMODSEQ`（ADR-0027 决策 7）。
    pub fn set_folder_modseq(
        &self,
        folder_id: i64,
        modseq: Option<u64>,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.prepare_cached("UPDATE folders SET highest_modseq = ?2 WHERE id = ?1")?
            .execute(params![folder_id, modseq.map(|value| value as i64)])?;
        Ok(())
    }

    /// 该文件夹上次记录的 `HIGHESTMODSEQ`。
    pub fn folder_modseq(&self, folder_id: i64) -> Result<Option<u64>, rusqlite::Error> {
        self.with_idle_writer_or_read_conn(|conn| {
            conn.prepare_cached("SELECT highest_modseq FROM folders WHERE id = ?1")?
                .query_row(params![folder_id], |row| row.get::<_, Option<i64>>(0))
                .map(|value| value.map(|value| value as u64))
        })
    }

    // —— 地址层（ADR-0022） ——

    /// 在同一 IMMEDIATE 事务中执行单账户上限检查与插入，避免并发创建
    /// 越过上限。唯一地址冲突与上限命中分别返回稳定结果。
    pub(crate) fn insert_address_bounded(
        &self,
        record: &AddressRecord,
        max_per_account: usize,
    ) -> Result<InsertAddressOutcome, rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let count = tx.query_row(
            "SELECT COUNT(*) FROM addresses WHERE account = ?1",
            params![record.account],
            |row| row.get::<_, i64>(0),
        )?;
        if count >= max_per_account as i64 {
            return Ok(InsertAddressOutcome::LimitReached);
        }
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO addresses (id, account, address, kind, label, state, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                record.id,
                record.account,
                record.address,
                record.kind.as_str(),
                record.label,
                record.state.as_str(),
                record.created_at as i64,
                record.expires_at.map(|value| value as i64),
            ],
        )?;
        tx.commit()?;
        Ok(if inserted > 0 {
            InsertAddressOutcome::Inserted
        } else {
            InsertAddressOutcome::Duplicate
        })
    }

    /// 按父账户列出地址（id 创建序）；`None` 列全部。
    pub(crate) fn list_addresses(
        &self,
        account: Option<&str>,
    ) -> Result<Vec<AddressRecord>, rusqlite::Error> {
        self.with_read_conn(|conn| match account {
            Some(account) => {
                let mut stmt = conn.prepare_cached(
                    "SELECT id, account, address, kind, label, state, created_at, expires_at
                     FROM addresses WHERE account = ?1 ORDER BY created_at, id",
                )?;
                let rows = stmt.query_map(params![account], decode_address_row)?;
                rows.collect()
            }
            None => {
                let mut stmt = conn.prepare_cached(
                    "SELECT id, account, address, kind, label, state, created_at, expires_at
                     FROM addresses ORDER BY created_at, id",
                )?;
                let rows = stmt.query_map([], decode_address_row)?;
                rows.collect()
            }
        })
    }

    #[cfg(test)]
    fn get_address(&self, id: &str) -> Result<Option<AddressRecord>, rusqlite::Error> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT id, account, address, kind, label, state, created_at, expires_at
                 FROM addresses WHERE id = ?1",
            )?;
            let mut rows = stmt.query(params![id])?;
            let Some(row) = rows.next()? else {
                return Ok(None);
            };
            Ok(Some(decode_address_row(row)?))
        })
    }

    /// 在同一 IMMEDIATE 事务中完成惰性过期、状态门禁与字段 patch。
    /// 省略字段绝不用先前读取的快照回写，避免并发 label/state patch
    /// 互相覆盖；过期行的 label 仍可改，但状态不可复活。
    pub(crate) fn patch_address(
        &self,
        id: &str,
        state: Option<AddressState>,
        label: Option<&str>,
        now_unix_secs: u64,
    ) -> Result<PatchAddressOutcome, rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE addresses SET state = 'expired'
             WHERE id = ?1 AND state != 'expired'
               AND expires_at IS NOT NULL AND expires_at <= ?2",
            params![id, now_unix_secs as i64],
        )?;
        let existing = tx
            .query_row(
                "SELECT id, account, address, kind, label, state, created_at, expires_at
                 FROM addresses WHERE id = ?1",
                params![id],
                decode_address_row,
            )
            .optional()?;
        let Some(existing) = existing else {
            tx.commit()?;
            return Ok(PatchAddressOutcome::NotFound);
        };
        if state.is_some() && existing.state == AddressState::Expired {
            tx.commit()?;
            return Ok(PatchAddressOutcome::Expired);
        }

        match (state, label) {
            (Some(state), Some(label)) => tx.execute(
                "UPDATE addresses SET state = ?2, label = ?3 WHERE id = ?1",
                params![id, state.as_str(), label],
            )?,
            (Some(state), None) => tx.execute(
                "UPDATE addresses SET state = ?2 WHERE id = ?1",
                params![id, state.as_str()],
            )?,
            (None, Some(label)) => tx.execute(
                "UPDATE addresses SET label = ?2 WHERE id = ?1",
                params![id, label],
            )?,
            (None, None) => 0,
        };
        let updated = tx.query_row(
            "SELECT id, account, address, kind, label, state, created_at, expires_at
             FROM addresses WHERE id = ?1",
            params![id],
            decode_address_row,
        )?;
        tx.commit()?;
        Ok(PatchAddressOutcome::Updated(updated))
    }

    /// 删除地址行；消息里的 recipient 成为悬垂文本（ADR-0022 §7）。
    pub(crate) fn delete_address(&self, id: &str) -> Result<bool, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute("DELETE FROM addresses WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    /// 删除某账户的全部地址（账户移除级联）。
    pub(crate) fn delete_addresses_for_account(
        &self,
        account: &str,
    ) -> Result<usize, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM addresses WHERE account = ?1", params![account])
    }

    /// 单账户地址计数（上限护栏用）。
    pub fn count_addresses(&self, account: &str) -> Result<i64, rusqlite::Error> {
        self.with_read_conn(|conn| {
            conn.prepare_cached("SELECT COUNT(*) FROM addresses WHERE account = ?1")?
                .query_row(params![account], |row| row.get(0))
        })
    }

    /// 惰性过期回写：active 且已到期的行置为 expired，返回受影响行数。
    /// 无定时器——由读取/使用路径顺带调用（ADR-0022 §4）。
    pub(crate) fn expire_due_addresses(
        &self,
        now_unix_secs: u64,
    ) -> Result<usize, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE addresses SET state = 'expired'
             WHERE state != 'expired' AND expires_at IS NOT NULL AND expires_at <= ?1",
            params![now_unix_secs as i64],
        )
    }

    // —— 草稿（ADR-0034）——

    /// 新建一份草稿。`id` 由调用方生成（`drafts::generate_draft_id`）。
    ///
    /// 整件事在一个 immediate 事务里：附件引用的校验、行插入与计数上限都必须与并发的
    /// 另一次创建互斥，否则两个前端能同时把第 200 份草稿写进去。
    pub fn create_draft(
        &self,
        id: &str,
        account: &str,
        patch: &DraftPatch,
        now: u64,
    ) -> Result<DraftWrite, rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: i64 = tx.query_row(
            "SELECT COUNT(*) FROM drafts WHERE account = ?1",
            params![account],
            |row| row.get(0),
        )?;
        if existing >= MAX_DRAFTS_PER_ACCOUNT {
            return Ok(DraftWrite::LimitReached {
                limit: MAX_DRAFTS_PER_ACCOUNT,
            });
        }
        let mut draft = Draft {
            id: id.to_owned(),
            account: account.to_owned(),
            send_state: "editing".into(),
            version: 1,
            created_at: now,
            updated_at: now,
            ..Draft::default()
        };
        patch.apply_fields(&mut draft);
        let snippet = crate::drafts::snippet_of(&draft);
        tx.execute(
            "INSERT INTO drafts (id, account, from_address, to_addrs, cc_addrs, bcc_addrs,
                                 subject, body, body_html, in_reply_to, reference_ids,
                                 version, created_at, updated_at, snippet)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1, ?12, ?12, ?13)",
            params![
                draft.id,
                draft.account,
                draft.from,
                encode_addresses(&draft.to),
                encode_addresses(&draft.cc),
                encode_addresses(&draft.bcc),
                draft.subject,
                draft.body,
                draft.body_html,
                draft.in_reply_to,
                draft.references,
                now as i64,
                snippet,
            ],
        )?;
        match write_draft_attachments(&tx, &draft.id, account, patch.attachments.as_deref())? {
            Ok(attachments) => draft.attachments = attachments,
            Err(rejection) => return Ok(rejection),
        }
        tx.commit()?;
        Ok(DraftWrite::Saved(Box::new(draft)))
    }

    /// 按 `base_version` 更新一份草稿（ADR-0034 决策 3）。版本不符时**一个字节都不写**。
    pub fn update_draft(
        &self,
        id: &str,
        base_version: u64,
        patch: &DraftPatch,
        now: u64,
    ) -> Result<DraftWrite, rusqlite::Error> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(mut draft) = load_draft(&tx, id)? else {
            return Ok(DraftWrite::NotFound);
        };
        if draft.version != base_version {
            return Ok(DraftWrite::Conflict {
                version: draft.version,
            });
        }
        if !matches!(draft.send_state.as_str(), "editing" | "failed") {
            return Ok(DraftWrite::SendLocked);
        }
        if let Some(account) = &patch.account {
            if account != &draft.account
                && tx.query_row(
                    "SELECT count(*) FROM drafts WHERE account=?1",
                    [account],
                    |r| r.get::<_, i64>(0),
                )? >= MAX_DRAFTS_PER_ACCOUNT
            {
                return Ok(DraftWrite::LimitReached {
                    limit: MAX_DRAFTS_PER_ACCOUNT,
                });
            }
        }
        patch.apply_fields(&mut draft);
        draft.version += 1;
        draft.updated_at = now;
        let snippet = crate::drafts::snippet_of(&draft);
        tx.execute(
            "UPDATE drafts SET from_address = ?2, to_addrs = ?3, cc_addrs = ?4, bcc_addrs = ?5,
                               subject = ?6, body = ?7, body_html = ?8, in_reply_to = ?9,
                               reference_ids = ?10, version = ?11, updated_at = ?12, account = ?14,
                               snippet = ?15
             WHERE id = ?1 AND version = ?13",
            params![
                draft.id,
                draft.from,
                encode_addresses(&draft.to),
                encode_addresses(&draft.cc),
                encode_addresses(&draft.bcc),
                draft.subject,
                draft.body,
                draft.body_html,
                draft.in_reply_to,
                draft.references,
                draft.version as i64,
                now as i64,
                base_version as i64,
                draft.account,
                snippet,
            ],
        )?;
        if patch.attachments.is_some() {
            match write_draft_attachments(
                &tx,
                &draft.id,
                &draft.account,
                patch.attachments.as_deref(),
            )? {
                Ok(attachments) => draft.attachments = attachments,
                Err(rejection) => return Ok(rejection),
            }
        } else {
            draft.attachments = read_draft_attachments(&tx, &draft.id)?;
        }
        tx.commit()?;
        Ok(DraftWrite::Saved(Box::new(draft)))
    }

    /// 读一份完整草稿。附件引用的 `stored` 是**现查的**当前状态：源邮件可能已经被删掉。
    pub fn get_draft(&self, id: &str) -> Result<Option<Draft>, rusqlite::Error> {
        self.with_read_conn(|conn| {
            let Some(mut draft) = load_draft(conn, id)? else {
                return Ok(None);
            };
            draft.attachments = read_draft_attachments(conn, &draft.id)?;
            Ok(Some(draft))
        })
    }

    /// 列出草稿摘要，最近更新在前。Schema v13 直读预计算的 `drafts.snippet`（跳过最高 512 KiB 的
    /// `body`/`body_html` 列）并走 `prepare_cached` 绑定参数分页。
    pub fn list_drafts(
        &self,
        account: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<DraftSummary>, i64), rusqlite::Error> {
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let offset_i64 = i64::try_from(offset).unwrap_or(i64::MAX);
        self.with_read_conn(|conn| {
            let total: i64 = match account {
                Some(account) => conn
                    .prepare_cached("SELECT COUNT(*) FROM drafts WHERE account = ?1")?
                    .query_row(params![account], |row| row.get(0))?,
                None => conn
                    .prepare_cached("SELECT COUNT(*) FROM drafts")?
                    .query_row([], |row| row.get(0))?,
            };
            if total == 0 || limit == 0 {
                return Ok((Vec::new(), total));
            }
            let summaries = match account {
                Some(account) => {
                    let mut stmt = conn.prepare_cached(&format!(
                        "SELECT {DRAFT_SUMMARY_COLUMNS},
                                (SELECT COUNT(*) FROM draft_attachments a WHERE a.draft_id = d.id)
                         FROM drafts d
                         WHERE d.account = ?1
                         ORDER BY d.updated_at DESC, d.id
                         LIMIT ?2 OFFSET ?3"
                    ))?;
                    let rows =
                        stmt.query_map(params![account, limit_i64, offset_i64], decode_draft_summary_row)?;
                    rows.collect::<Result<Vec<_>, _>>()?
                }
                None => {
                    let mut stmt = conn.prepare_cached(&format!(
                        "SELECT {DRAFT_SUMMARY_COLUMNS},
                                (SELECT COUNT(*) FROM draft_attachments a WHERE a.draft_id = d.id)
                         FROM drafts d
                         ORDER BY d.updated_at DESC, d.id
                         LIMIT ?1 OFFSET ?2"
                    ))?;
                    let rows =
                        stmt.query_map(params![limit_i64, offset_i64], decode_draft_summary_row)?;
                    rows.collect::<Result<Vec<_>, _>>()?
                }
            };
            Ok((summaries, total))
        })
    }

    /// 丢弃一份草稿。`base_version` 为 `None` 时无条件删除——「丢弃」是用户看着这份草稿
    /// 做的决定；带上版本号则是「除非它在别处改过」。
    pub fn delete_draft(
        &self,
        id: &str,
        base_version: Option<u64>,
    ) -> Result<DraftWrite, rusqlite::Error> {
        let mut uploads = self.uploads.lock().unwrap();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(mut draft) = load_draft(&tx, id)? else {
            return Ok(DraftWrite::NotFound);
        };
        if base_version.is_some_and(|expected| expected != draft.version) {
            return Ok(DraftWrite::Conflict {
                version: draft.version,
            });
        }
        if draft.send_state == "sending" {
            return Ok(DraftWrite::SendLocked);
        }
        draft.attachments = read_draft_attachments(&tx, id)?;
        tx.execute("DELETE FROM draft_attachments WHERE draft_id = ?1", params![id])?;
        tx.execute("DELETE FROM drafts WHERE id = ?1", params![id])?;
        tx.commit()?;
        uploads.discard_draft(id);
        Ok(DraftWrite::Saved(Box::new(draft)))
    }

    /// 某账户当前的草稿份数（上限检查与 CLI 用）。
    pub fn count_drafts(&self, account: &str) -> Result<i64, rusqlite::Error> {
        self.with_read_conn(|conn| count_drafts_on_conn(conn, Some(account), None))
    }
}

pub(super) fn list_folders_with_counts_on_conn(
    conn: &Connection,
    account: Option<&str>,
) -> Result<Vec<(FolderRecord, i64, i64)>, rusqlite::Error> {
    let decode = |row: &rusqlite::Row<'_>| {
        let record = decode_folder_row(row)?;
        let total: i64 = row.get(9)?;
        let unseen: i64 = row.get(10)?;
        Ok((record, total, unseen))
    };
    match account {
        Some(account) => {
            let mut stmt = conn.prepare_cached(SQL_LIST_FOLDERS_WITH_COUNTS_ACCOUNT)?;
            let rows = stmt.query_map(params![account], decode)?;
            rows.collect()
        }
        None => {
            let mut stmt = conn.prepare_cached(SQL_LIST_FOLDERS_WITH_COUNTS_ALL)?;
            let rows = stmt.query_map([], decode)?;
            rows.collect()
        }
    }
}

pub(super) fn count_drafts_on_conn(
    conn: &Connection,
    account: Option<&str>,
    accounts: Option<&[String]>,
) -> Result<i64, rusqlite::Error> {
    if let Some(list) = accounts {
        let mut dedup: Vec<&str> = Vec::with_capacity(list.len());
        for acc in list {
            if !acc.is_empty() && !dedup.contains(&acc.as_str()) {
                dedup.push(acc.as_str());
            }
        }
        return match dedup.as_slice() {
            [] => Ok(0),
            [single] => conn
                .prepare_cached("SELECT COUNT(*) FROM drafts WHERE account = ?1")?
                .query_row(params![*single], |row| row.get(0)),
            many => {
                let mut values: Vec<rusqlite::types::Value> = Vec::with_capacity(many.len());
                let mut placeholders = Vec::with_capacity(many.len());
                for acc in many {
                    values.push((*acc).to_owned().into());
                    placeholders.push(format!("?{}", values.len()));
                }
                let sql = format!(
                    "SELECT COUNT(*) FROM drafts WHERE account IN ({})",
                    placeholders.join(", ")
                );
                conn.query_row(
                    &sql,
                    rusqlite::params_from_iter(values.iter()),
                    |row| row.get(0),
                )
            }
        };
    }
    match account {
        Some(account) => conn
            .prepare_cached("SELECT COUNT(*) FROM drafts WHERE account = ?1")?
            .query_row(params![account], |row| row.get(0)),
        None => conn
            .prepare_cached("SELECT COUNT(*) FROM drafts")?
            .query_row([], |row| row.get(0)),
    }
}

/// store 插件：inject 配置 → 打开库 → provide Store → 订阅 MailFiltered 落库。
pub struct StorePlugin;

impl Plugin for StorePlugin {
    fn inject(&self) -> Vec<TypeId> {
        vec![TypeId::of::<StoreConfig>()]
    }

    fn apply(&self, ctx: &Context) -> Result<(), PluginError> {
        let cfg = ctx.get::<StoreConfig>().expect("inject 就绪");
        let store = Arc::new(Store::open(&cfg.db_path)?);
        ctx.provide::<Store>(Arc::clone(&store));
        spawn_startup_optimize(ctx, &store);
        spawn_search_backfill(ctx, &store);
        uploads::spawn_cleanup(ctx, &store);
        let store_id = store.instance_id();
        ctx.on_bail_scoped::<MailCommitted>(move |event| {
            if event.store_id != store_id {
                return None;
            }
            let msg = event.message.lock().unwrap().take()?;
            let _guard =
                CommittedEmitGuard::enter(store_id, &msg.account, &msg.folder, &msg.uid);
            event.emitter.emit::<MailFiltered>(msg);
            Some(())
        });
        let s = store;
        ctx.on_emit_scoped::<MailFiltered>(move |msg| {
            if CommittedEmitGuard::is_active(store_id, &msg.account, &msg.folder, &msg.uid) {
                return;
            }
            if let Err(e) = s.insert_message(&msg) {
                eprintln!("[maild/store] 落库失败: {e}");
            }
        });
        Ok(())
    }
}

/// 启动后后台低优先级执行 `PRAGMA optimize(0x10002)` 的初始退让与重试退避。
const STARTUP_OPTIMIZE_INITIAL_DELAY: std::time::Duration = std::time::Duration::from_secs(2);
const STARTUP_OPTIMIZE_RETRY_BACKOFF: [std::time::Duration; 4] = [
    std::time::Duration::from_millis(500),
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(4),
];
const STARTUP_OPTIMIZE_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// 在冷启动热路径之外单飞执行 `PRAGMA optimize(0x10002)`：
/// - 仅持有 `Weak<Store>`，严禁跨 `.await` 持有 `Arc<Store>`（ADR-0026 决策 11）；
/// - 遇写锁竞争时通过 `try_lock` 立即退让并异步指数退避，不抢占首屏/同步写路径；
/// - 卸载时通过 `ctx.effect_async` 有界排干在途 `spawn_blocking`。
fn spawn_startup_optimize(ctx: &Context, store: &Arc<Store>) {
    spawn_startup_optimize_with_schedule(
        ctx,
        store,
        STARTUP_OPTIMIZE_INITIAL_DELAY,
        &STARTUP_OPTIMIZE_RETRY_BACKOFF,
    );
}

fn spawn_startup_optimize_with_schedule(
    ctx: &Context,
    store: &Arc<Store>,
    initial_delay: std::time::Duration,
    retry_backoff: &'static [std::time::Duration],
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let weak = Arc::downgrade(store);
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let task = handle.spawn(async move {
        tokio::select! {
            _ = tokio::time::sleep(initial_delay) => {}
            _ = stop_rx.changed() => return,
        }
        for attempt in 0..=retry_backoff.len() {
            if *stop_rx.borrow() {
                return;
            }
            let Some(store) = weak.upgrade() else {
                return;
            };
            let outcome =
                tokio::task::spawn_blocking(move || store.try_run_startup_optimize()).await;
            match outcome {
                Ok(StartupOptimizeOutcome::Ran | StartupOptimizeOutcome::AlreadyRan) | Err(_) => {
                    return;
                }
                Ok(StartupOptimizeOutcome::Busy) => {
                    let Some(&backoff) = retry_backoff.get(attempt) else {
                        return;
                    };
                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {}
                        _ = stop_rx.changed() => return,
                    }
                }
            }
        }
    });
    ctx.effect_async(async move {
        let _ = stop_tx.send_replace(true);
        let mut task = task;
        if tokio::time::timeout(STARTUP_OPTIMIZE_STOP_TIMEOUT, &mut task)
            .await
            .is_err()
        {
            task.abort();
            eprintln!("[maild/store] 后台 PRAGMA optimize 未在期限内停止，已放弃等待");
        }
    });
}

/// 一批回填的条数与批间停顿。约 1000 封/秒——足够快到升级当天就搜得到，
/// 又慢到不会和收信争数据库。
const SEARCH_BACKFILL_BATCH: usize = 200;
const SEARCH_BACKFILL_PAUSE: std::time::Duration = std::time::Duration::from_millis(200);
/// 卸载时等待在途批次收尾的上限。一批就是一个小事务，2 秒是宽裕的上界。
const SEARCH_BACKFILL_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// 启动索引回填的后台任务（ADR-0029 决策 9）。
///
/// 任务只持 `Weak<Store>`，每批临时 upgrade——这是 ADR-0026 决策 11 的直接应用：
/// 游离任务把 `Arc<Store>` 攥过 await 点，就等于把数据库锁一起攥住，daemon 停不下来。
///
/// 光有 `Weak` 还不够：一批正在 `spawn_blocking` 里跑时，那个闭包持有的是真 `Arc`。
/// 所以卸载逆是**异步**的——先发停止信号，再等在途批次收尾（有界），确认没有游离
/// 引用之后才让 dispose 继续。只 abort 不等待会把数据库锁扣在一个已经没人引用的
/// 阻塞任务里，下一次 `Store::open` 就打不开。
///
/// 没有 Tokio runtime 时（直接 `Store::open` 的单元测试）不启动，回填只在显式调用时推进。
fn spawn_search_backfill(ctx: &Context, store: &Arc<Store>) {
    spawn_search_backfill_with_params(ctx, store, SEARCH_BACKFILL_BATCH, SEARCH_BACKFILL_PAUSE);
}

fn spawn_search_backfill_with_params(
    ctx: &Context,
    store: &Arc<Store>,
    batch: usize,
    pause: std::time::Duration,
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let weak = Arc::downgrade(store);
    let wake = Arc::clone(&store.search_backfill_wake);
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let task = handle.spawn(async move {
        let mut total_indexed: usize = 0;
        loop {
            if *stop_rx.borrow() {
                return;
            }
            // 在 RO 读 `index_state.done` 前先注册通知，防止与运行时 `rebuild_search_index` 交错丢唤醒。
            let notified = wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let Some(store) = weak.upgrade() else {
                return;
            };
            let outcome = tokio::task::spawn_blocking(move || {
                if store.is_search_index_done()? {
                    return Ok((
                        IndexProgress {
                            pending: 0,
                            done: true,
                        },
                        0usize,
                    ));
                }
                store.backfill_search_index_counted(batch)
            })
            .await;
            match outcome {
                Ok(Ok((progress, indexed))) => {
                    total_indexed = total_indexed.saturating_add(indexed);
                    if progress.done {
                        if total_indexed > 0 {
                            total_indexed = 0;
                            // 仅在确实写入了索引行时收紧页缓存 / WAL 并归还空闲堆页，
                            // 稳态 `done=1` 启动绝不破坏刚预热的只读页缓存或触发写事务。
                            if let Some(store) = weak.upgrade() {
                                let _ =
                                    tokio::task::spawn_blocking(move || store.shrink_memory())
                                        .await;
                            }
                            crate::daemon::release_unused_memory();
                        }
                        // 空闲期零轮询休眠，仅等待运行时 `rebuild_search_index` 唤醒或关闭信号。
                        tokio::select! {
                            _ = &mut notified => continue,
                            _ = stop_rx.changed() => return,
                        }
                    }
                }
                Ok(Err(error)) => {
                    // 持续性的库错误重试也是同一个结果，停下并留下痕迹。
                    eprintln!("[maild/store] 检索索引回填失败: {error}");
                    return;
                }
                Err(_) => return,
            }
            tokio::select! {
                _ = tokio::time::sleep(pause) => {}
                _ = stop_rx.changed() => return,
            }
        }
    });
    ctx.effect_async(async move {
        let _ = stop_tx.send_replace(true);
        let mut task = task;
        if tokio::time::timeout(SEARCH_BACKFILL_STOP_TIMEOUT, &mut task)
            .await
            .is_err()
        {
            task.abort();
            eprintln!("[maild/store] 检索索引回填未在期限内停止，已放弃等待");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(id: &str, value: &str) -> AddressRecord {
        AddressRecord {
            id: id.into(),
            account: "acct_test".into(),
            address: value.into(),
            kind: AddressKind::Alias,
            label: String::new(),
            state: AddressState::Active,
            created_at: 1,
            expires_at: None,
        }
    }

    #[test]
    fn address_insert_limit_is_atomic_and_unknown_state_fails_closed() {
        let store = Store::open("").unwrap();
        let first = address("addr_first", "first@example.test");
        let second = address("addr_second", "second@example.test");
        assert_eq!(
            store.insert_address_bounded(&first, 1).unwrap(),
            InsertAddressOutcome::Inserted
        );
        assert_eq!(
            store.insert_address_bounded(&second, 1).unwrap(),
            InsertAddressOutcome::LimitReached
        );

        // 模拟来自历史/外部 SQLite 的语义坏值。即使绕过 DB CHECK，读取也
        // 必须报错，绝不能把未来状态默认成 Active 后允许发信。
        {
            let conn = store.conn.lock().unwrap();
            conn.execute_batch("PRAGMA ignore_check_constraints=ON;")
                .unwrap();
            conn.execute(
                "UPDATE addresses SET state = 'future-state' WHERE id = ?1",
                params![first.id],
            )
            .unwrap();
        }
        assert!(store.list_addresses(None).is_err());
        assert!(store.get_address(&first.id).is_err());
    }

    #[test]
    fn recent_contact_query_uses_account_sort_index_without_temp_btree() {
        let store = Store::open("").unwrap();
        let conn = store.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT m.id,
                        CASE WHEN mc.entries IS NULL THEN m.sender ELSE '' END,
                        CASE WHEN mc.entries IS NULL THEN m.recipient ELSE '' END,
                        CASE WHEN mc.entries IS NULL THEN m.cc ELSE '' END,
                        m.sort_at, f.role, mc.entries
                 FROM messages m
                 JOIN folders f ON f.id = m.folder_id AND f.account = m.account
                 LEFT JOIN message_contacts mc ON mc.message_row_id = m.id
                 WHERE m.account = ?1
                   AND m.pending_removal = 0
                   AND m.deleted = 0
                   AND f.role NOT IN ('spam', 'trash', 'drafts')
                 ORDER BY m.sort_at DESC, m.id DESC
                 LIMIT ?2",
            )
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map(params!["acc", 800_i64], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let joined = plan.join("\n");
        assert!(
            joined.contains("idx_messages_account_sort"),
            "近期样本查询必须走 idx_messages_account_sort: {joined}"
        );
        assert!(
            joined.contains("SEARCH mc USING INTEGER PRIMARY KEY"),
            "近期样本查询必须通过主键 LEFT JOIN message_contacts: {joined}"
        );
        assert!(
            !joined.contains("USE TEMP B-TREE FOR ORDER BY"),
            "近期样本查询不得引入临时 B-Tree 排序: {joined}"
        );
    }

    #[test]
    fn phase2a_v11_sqlite_queries_hit_expected_covering_and_point_indexes() {
        let store = Store::open("").unwrap();
        let inbox = store
            .upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        let sent = store
            .upsert_folder("acc", "Sent", "Sent", Some(FolderRole::Sent))
            .unwrap();
        for uid in 1..=5 {
            store
                .insert_message(&MailMessage {
                    account: "acc".into(),
                    uid: uid.to_string(),
                    folder: "INBOX".into(),
                    folder_role: "inbox".into(),
                    sender: "a@example.test".into(),
                    subject: format!("msg {uid}"),
                    body: "body".into(),
                    received_at: 1_700_000_000 + uid,
                    sort_at: 1_700_000_000 + uid,
                    ..Default::default()
                })
                .unwrap();
        }
        let _ = (inbox, sent);

        let conn = store.conn.lock().unwrap();
        let user_version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(user_version, SCHEMA_VERSION, "应处于当前 schema v11");

        let explain = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> String {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            stmt.query_map(params, |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n")
        };

        // finish_op / resolve_op / reconcile_flags 全部精准命中 idx_messages_account_folder_uid
        let del_msg = explain(SQL_DELETE_MESSAGE_BY_UID, params!["acc", inbox, "1"]);
        assert!(
            del_msg.contains("idx_messages_account_folder_uid"),
            "DELETE message 必须命中 idx_messages_account_folder_uid: {del_msg}"
        );
        let del_att = explain(SQL_DELETE_ATTACHMENTS_BY_UID, params!["acc", inbox, "1"]);
        assert!(
            del_att.contains("SEARCH attachments USING INDEX")
                && del_att.contains("(account=? AND folder_id=? AND uid=?)"),
            "DELETE attachments 必须按 (account, folder_id, uid) 索引点查: {del_att}"
        );
        let clear_pr = explain(SQL_CLEAR_PENDING_REMOVAL_BY_UID, params!["acc", inbox, "1"]);
        assert!(
            clear_pr.contains("idx_messages_account_folder_uid"),
            "clear pending_removal 必须命中 idx_messages_account_folder_uid: {clear_pr}"
        );
        let restore_flag = explain(
            &sql_restore_flag_by_uid("seen"),
            params!["acc", inbox, "1", true],
        );
        assert!(
            restore_flag.contains("idx_messages_account_folder_uid"),
            "restore flag 必须命中 idx_messages_account_folder_uid: {restore_flag}"
        );
        let reconcile_upd = explain(
            SQL_RECONCILE_UPDATE_FLAGS_BY_UID,
            params!["acc", inbox, "1", true, false, false, false, 100_i64],
        );
        assert!(
            reconcile_upd.contains("idx_messages_account_folder_uid"),
            "reconcile_flags UPDATE 必须命中 idx_messages_account_folder_uid: {reconcile_upd}"
        );

        // Schema v13：listFolders 与 folder_counts 直接走 folder_stats 主键点查，零扫描 messages。
        let fc_by_id = explain(SQL_FOLDER_COUNTS_BY_ID, params![inbox]);
        assert!(
            fc_by_id.contains("SEARCH folder_stats USING INTEGER PRIMARY KEY"),
            "folder_counts 应走 folder_stats 主键点查: {fc_by_id}"
        );
        assert!(
            !fc_by_id.contains("messages"),
            "folder_counts 不得扫描 messages: {fc_by_id}"
        );
        let list_acc = explain(SQL_LIST_FOLDERS_WITH_COUNTS_ACCOUNT, params!["acc"]);
        assert!(
            list_acc.contains("SEARCH fs USING INTEGER PRIMARY KEY"),
            "listFolders(account) 应走 folder_stats 主键关联: {list_acc}"
        );
        assert!(
            !list_acc.contains("messages"),
            "listFolders(account) 不得扫描 messages: {list_acc}"
        );
        let list_all = explain(SQL_LIST_FOLDERS_WITH_COUNTS_ALL, &[]);
        assert!(
            list_all.contains("SEARCH fs USING INTEGER PRIMARY KEY"),
            "listFolders(all) 应走 folder_stats 主键关联: {list_all}"
        );
        assert!(
            !list_all.contains("messages"),
            "listFolders(all) 不得扫描 messages: {list_all}"
        );
        let visible_total = explain(SQL_VISIBLE_MESSAGE_COUNT, &[]);
        assert!(
            visible_total.contains("SCAN folder_stats"),
            "visible_message_count 应扫描 folder_stats: {visible_total}"
        );
        assert!(
            !visible_total.contains("messages"),
            "visible_message_count 不得扫描 messages: {visible_total}"
        );
    }

    #[test]
    fn visible_message_count_sums_folder_stats_without_scanning_messages() {
        let store = Store::open("").unwrap();
        assert_eq!(store.visible_message_count().unwrap(), 0);
        assert_eq!(store.count().unwrap(), 0);

        let plan = store.explain_visible_message_count_plan().unwrap().join(" | ");
        assert!(
            plan.contains("SCAN folder_stats"),
            "visible_message_count 应走 SCAN folder_stats: {plan}"
        );
        assert!(
            !plan.contains("messages"),
            "visible_message_count 不得扫描 messages: {plan}"
        );

        store
            .upsert_folder("acc-a", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        store
            .upsert_folder("acc-a", "Archive", "Archive", Some(FolderRole::Archive))
            .unwrap();
        store
            .upsert_folder("acc-b", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        for (account, folder, uid) in [
            ("acc-a", "INBOX", "1"),
            ("acc-a", "INBOX", "2"),
            ("acc-b", "INBOX", "3"),
        ] {
            store
                .insert_message(&MailMessage {
                    account: account.into(),
                    uid: uid.into(),
                    folder: folder.into(),
                    folder_role: "inbox".into(),
                    sender: "s@example.test".into(),
                    subject: format!("s{uid}"),
                    body: "b".into(),
                    received_at: 100,
                    sort_at: 100,
                    ..Default::default()
                })
                .unwrap();
        }
        assert_eq!(store.visible_message_count().unwrap(), 3);
        assert_eq!(store.count().unwrap(), 3);

        // 乐观移动后 pending_removal = 1 不计入 visible_message_count，物理行数 count() 保持不变。
        store
            .queue_move_ops("acc-a", "INBOX", &["1".into()], "Archive", 200)
            .unwrap();
        assert_eq!(store.visible_message_count().unwrap(), 2);
        assert_eq!(store.count().unwrap(), 3);
    }

    #[test]
    fn folder_counts_and_list_folders_with_counts_exclude_pending_removal_rows() {
        let store = Store::open("").unwrap();
        let inbox = store
            .upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        let archive = store
            .upsert_folder("acc", "Archive", "Archive", Some(FolderRole::Archive))
            .unwrap();
        for (uid, seen) in [("1", false), ("2", false), ("3", true)] {
            store
                .insert_message(&MailMessage {
                    account: "acc".into(),
                    uid: uid.into(),
                    folder: "INBOX".into(),
                    folder_role: "inbox".into(),
                    sender: "s@example.test".into(),
                    subject: format!("s{uid}"),
                    body: "b".into(),
                    received_at: 100,
                    sort_at: 100,
                    seen,
                    ..Default::default()
                })
                .unwrap();
        }
        assert_eq!(store.folder_counts(inbox).unwrap(), (3, 2));

        // 乐观移动 UID 1（未读）后，pending_removal = 1 的行不得计入总数或未读数。
        store
            .queue_move_ops("acc", "INBOX", &["1".into()], "Archive", 200)
            .unwrap();
        assert_eq!(store.folder_counts(inbox).unwrap(), (2, 1));
        assert_eq!(store.folder_counts(archive).unwrap(), (0, 0));

        let listed = store.list_folders_with_counts(Some("acc")).unwrap();
        let inbox_entry = listed.iter().find(|(f, _, _)| f.id == inbox).unwrap();
        let archive_entry = listed.iter().find(|(f, _, _)| f.id == archive).unwrap();
        assert_eq!((inbox_entry.1, inbox_entry.2), (2, 1));
        assert_eq!((archive_entry.1, archive_entry.2), (0, 0));

        let listed_all = store.list_folders_with_counts(None).unwrap();
        let inbox_all = listed_all.iter().find(|(f, _, _)| f.id == inbox).unwrap();
        assert_eq!((inbox_all.1, inbox_all.2), (2, 1));
    }

    #[test]
    fn append_payload_survives_failed_and_unknown_for_retry_and_clears_only_on_done_or_abandon() {
        let store = Store::open("").unwrap();
        store
            .upsert_folder("acc", "Sent", "Sent", Some(FolderRole::Sent))
            .unwrap();
        let raw_mime = "From: a@example.test\r\nTo: b@example.test\r\nSubject: Hi\r\n\r\nFull body";

        // 场景 1：Failed → resolve_op(retry=true) → 完整原信重试 → Done 后清空 payload。
        assert!(store.queue_append_op("acc", "Sent", raw_mime, 100).unwrap());
        let op1 = store.claim_next_op("acc", 101).unwrap().unwrap();
        assert_eq!(op1.payload, raw_mime);
        assert_eq!(
            store.finish_op(&op1, OpState::Failed, "APPEND 失败: quota", 102).unwrap(),
            OpState::Failed
        );
        // Failed 后 payload 必须完整保留！
        let retried = store.resolve_op(op1.id, true, 103).unwrap().unwrap();
        assert_eq!(retried.state, OpState::Pending);
        assert_eq!(retried.payload, raw_mime);

        let reclaimed = store.claim_next_op("acc", 104).unwrap().unwrap();
        assert_eq!(reclaimed.payload, raw_mime);
        // Unknown 后 payload 也必须完整保留！
        assert_eq!(
            store.finish_op(&reclaimed, OpState::Unknown, "连接断开", 105).unwrap(),
            OpState::Unknown
        );
        let retried2 = store.resolve_op(op1.id, true, 106).unwrap().unwrap();
        assert_eq!(retried2.payload, raw_mime);

        let reclaimed2 = store.claim_next_op("acc", 107).unwrap().unwrap();
        assert_eq!(reclaimed2.payload, raw_mime);
        assert_eq!(
            store.finish_op(&reclaimed2, OpState::Done, "", 108).unwrap(),
            OpState::Done
        );
        let all_ops = store.list_pending_ops(Some("acc"), false, 10).unwrap();
        let finished = all_ops.iter().find(|o| o.id == op1.id).unwrap();
        assert_eq!(finished.state, OpState::Done);
        assert!(finished.payload.is_empty(), "Done 后必须释放 Append payload");

        // 场景 2：显式用户放弃（resolve_op retry=false）→ 清空 payload，且不可再空信重试。
        assert!(store.queue_append_op("acc", "Sent", raw_mime, 200).unwrap());
        let op2 = store.claim_next_op("acc", 201).unwrap().unwrap();
        store
            .finish_op(&op2, OpState::Unknown, "连接断开", 202)
            .unwrap();
        let abandoned = store.resolve_op(op2.id, false, 203).unwrap().unwrap();
        assert_eq!(abandoned.state, OpState::Failed);
        assert_eq!(abandoned.detail, "用户放弃");
        assert!(
            abandoned.payload.is_empty(),
            "用户放弃后必须释放 Append payload"
        );
        let refuse_retry = store.resolve_op(op2.id, true, 204).unwrap().unwrap();
        assert_eq!(
            refuse_retry.state,
            OpState::Failed,
            "已清空 payload 的 Append 不得重新入队发送空信"
        );
    }

    #[test]
    fn menu_inbox_unread_and_recent_filters_accounts_folders_pending_and_uses_covering_index() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("menu_query.sqlite3");
        // 文件 WAL 库同时覆盖 RO 连接池 + 单读事务 + autocommit 归还断言。
        let store = Store::open(db_path.to_str().unwrap()).unwrap();

        // acct-a：有 INBOX、Archive、Sent，以及一个已下线（present = 0）的旧收件箱。
        store
            .upsert_folder("acct-a", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        store
            .upsert_folder("acct-a", "Archive", "Archive", Some(FolderRole::Archive))
            .unwrap();
        store
            .upsert_folder("acct-a", "Sent", "Sent", Some(FolderRole::Sent))
            .unwrap();
        let gone_inbox = store
            .upsert_folder("acct-a", "OldInbox", "OldInbox", Some(FolderRole::Inbox))
            .unwrap();
        store
            .conn
            .lock()
            .unwrap()
            .execute("UPDATE folders SET present = 0 WHERE id = ?1", params![gone_inbox])
            .unwrap();

        // acct-b：有 INBOX，无 Archive。
        store
            .upsert_folder("acct-b", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        // acct-disabled / acct-removed / acct-muted：各自有未读 INBOX 邮件，但不在活跃账户集合中。
        for other in ["acct-disabled", "acct-removed", "acct-muted"] {
            store
                .upsert_folder(other, "INBOX", "INBOX", Some(FolderRole::Inbox))
                .unwrap();
            store
                .insert_message(&MailMessage {
                    account: other.into(),
                    uid: "1".into(),
                    folder: "INBOX".into(),
                    folder_role: "inbox".into(),
                    sender: format!("{other}@example.test"),
                    subject: format!("unread in {other}"),
                    body: "body".into(),
                    received_at: 500,
                    sort_at: 500,
                    seen: false,
                    ..Default::default()
                })
                .unwrap();
        }

        let insert = |account: &str, folder: &str, uid: &str, sort_at: u64, seen: bool| {
            store
                .insert_message(&MailMessage {
                    account: account.into(),
                    uid: uid.into(),
                    folder: folder.into(),
                    sender: format!("sender-{uid}@example.test"),
                    subject: format!("subject-{uid}"),
                    body: "body".into(),
                    received_at: sort_at,
                    sort_at,
                    seen,
                    ..Default::default()
                })
                .unwrap();
        };

        // acct-a: 3 条可见未读（1 条将被乐观移动隐藏），1 条已读，1 条 Sent 未读，1 条 present=0 旧收件箱未读。
        insert("acct-a", "INBOX", "a1", 100, false);
        insert("acct-a", "INBOX", "a2", 300, false);
        insert("acct-a", "INBOX", "a3", 400, false); // 将被 queue_move_ops 标为 pending_removal = 1
        insert("acct-a", "INBOX", "a_seen", 450, true);
        insert("acct-a", "Sent", "a_sent", 460, false);
        insert("acct-a", "OldInbox", "a_gone", 470, false);

        // acct-b: 2 条可见未读，1 条已读。
        insert("acct-b", "INBOX", "b1", 200, false);
        insert("acct-b", "INBOX", "b2", 350, false);
        insert("acct-b", "INBOX", "b_seen", 480, true);

        // 乐观移动 a3：pending_removal = 1，必须从计数与列表中排除。
        store
            .queue_move_ops("acct-a", "INBOX", &["a3".into()], "Archive", 999)
            .unwrap();

        // 空账户集合严禁退化为全库查询。
        let empty = store.menu_inbox_unread_and_recent(&[], 8).unwrap();
        assert_eq!(empty.unread_count, 0);
        assert!(empty.messages.is_empty());

        // 活跃账户集合（已排除 disabled / removed / muted）查询。
        let active = vec!["acct-a".to_string(), "acct-b".to_string()];
        let result = store.menu_inbox_unread_and_recent(&active, 8).unwrap();
        assert_eq!(result.unread_count, 4);
        let uids: Vec<&str> = result.messages.iter().map(|m| m.uid.as_str()).collect();
        assert_eq!(uids, vec!["b2", "a2", "b1", "a1"]);
        // acct-a 有 Archive，acct-b 无 Archive。
        assert_eq!(result.messages[0].archive_folder, None);
        assert_eq!(result.messages[1].archive_folder.as_deref(), Some("Archive"));
        assert_eq!(result.messages[2].archive_folder, None);
        assert_eq!(result.messages[3].archive_folder.as_deref(), Some("Archive"));

        // limit 截断最近列表但不影响完整 unread_count。
        let limited = store.menu_inbox_unread_and_recent(&active, 2).unwrap();
        assert_eq!(limited.unread_count, 4);
        assert_eq!(limited.messages.len(), 2);
        assert_eq!(limited.messages[0].uid, "b2");
        assert_eq!(limited.messages[1].uid, "a2");

        // lookup_unread_inbox_sender 点查：可见未读命中，已读/pending_removal/非收件箱/下线收件箱均返回 None。
        assert_eq!(
            store.lookup_unread_inbox_sender("acct-a", "INBOX", "a2").unwrap().as_deref(),
            Some("sender-a2@example.test")
        );
        assert_eq!(store.lookup_unread_inbox_sender("acct-a", "INBOX", "a_seen").unwrap(), None);
        assert_eq!(store.lookup_unread_inbox_sender("acct-a", "INBOX", "a3").unwrap(), None);
        assert_eq!(store.lookup_unread_inbox_sender("acct-a", "Sent", "a_sent").unwrap(), None);
        assert_eq!(store.lookup_unread_inbox_sender("acct-a", "OldInbox", "a_gone").unwrap(), None);

        // EXPLAIN QUERY PLAN 门禁：Schema v13 单账户与多账户未读总数均走 O(1) `folder_stats` 主键查找，零扫描 messages、零 TEMP B-TREE。
        for (label, query_accounts) in [
            ("single-account", vec!["acct-a".to_string()]),
            ("multi-account", active),
        ] {
            let plan = store.explain_menu_inbox_count_plan(&query_accounts).unwrap();
            let joined = plan.join(" | ");
            assert!(
                joined.contains("SEARCH folder_stats USING INTEGER PRIMARY KEY"),
                "{label} unread count must use folder_stats INTEGER PRIMARY KEY, got: {joined}"
            );
            assert!(
                !joined.contains("messages"),
                "{label} unread count must not scan messages, got: {joined}"
            );
            assert!(
                !joined.contains("TEMP B-TREE"),
                "{label} unread count must not use TEMP B-TREE, got: {joined}"
            );
        }
    }

    fn threaded_msg(
        account: &str,
        folder: &str,
        uid: &str,
        message_id: &str,
        in_reply_to: &str,
        references: &str,
        at: u64,
    ) -> MailMessage {
        MailMessage {
            account: account.into(),
            folder: folder.into(),
            uid: uid.into(),
            sender: "alice@example.test".into(),
            subject: format!("msg {uid}"),
            body: format!("body {uid}"),
            received_at: at,
            sort_at: at,
            message_id: message_id.into(),
            in_reply_to: in_reply_to.into(),
            references: references.into(),
            ..Default::default()
        }
    }

    #[test]
    fn single_table_mute_handles_out_of_order_merge_rebuild_chained_replies_and_isolation() {
        let store = Store::open("").unwrap();
        let inbox_a = store
            .upsert_folder("acc_a", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        store
            .upsert_folder("acc_a", "Sent", "Sent", Some(FolderRole::Sent))
            .unwrap();
        store
            .upsert_folder("acc_b", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();

        // 1. Out-of-order: reply arrives before root; mute reply -> root arrives later and is caught!
        let r1 = store
            .insert_message_returning(&threaded_msg(
                "acc_a",
                "INBOX",
                "10",
                "r1@example.test",
                "root@example.test",
                "<root@example.test>",
                100,
            ))
            .unwrap();
        assert!(r1.inserted);
        assert!(!r1.thread_muted);
        assert!(r1.thread_id > 0);

        // Sent copy in the same thread should NOT be returned in `inbox_messages`.
        store
            .insert_message_returning(&threaded_msg(
                "acc_a",
                "Sent",
                "1",
                "sent1@example.test",
                "r1@example.test",
                "<root@example.test> <r1@example.test>",
                101,
            ))
            .unwrap();

        let muted = store.mute_thread("acc_a", "INBOX", "10", 500).unwrap();
        assert!(muted.found);
        assert_eq!(muted.thread_id, r1.thread_id);
        assert!(muted.muted_ref_count >= 3);
        assert_eq!(
            muted.inbox_messages,
            vec![("INBOX".to_string(), "10".to_string())]
        );
        assert!(store.is_thread_muted("acc_a", "INBOX", "10").unwrap());
        assert!(
            store
                .get_message("acc_a", Some("INBOX"), "10")
                .unwrap()
                .unwrap()
                .thread_muted
        );
        let summaries = store
            .list_message_summaries(Some("acc_a"), Some("INBOX"), 10, 0)
            .unwrap();
        assert_eq!(summaries.len(), 1);
        assert!(summaries[0].thread_muted);

        // Root arrives out-of-order: MUST hit muted_thread_refs.
        let root_out = store
            .insert_message_returning(&threaded_msg(
                "acc_a",
                "INBOX",
                "11",
                "root@example.test",
                "",
                "",
                90,
            ))
            .unwrap();
        assert!(root_out.inserted);
        assert!(root_out.thread_muted);

        // Duplicate insert returns `inserted = false`.
        let dup = store
            .insert_message_returning(&threaded_msg(
                "acc_a",
                "INBOX",
                "11",
                "root@example.test",
                "",
                "",
                90,
            ))
            .unwrap();
        assert!(!dup.inserted);
        assert!(!dup.thread_muted);

        // 2. Chained reply referencing ONLY previous reply's Message-ID (truncated References):
        //    r2 references r1 -> r2's own id is propagated; r3 references ONLY r2 -> STILL caught!
        let r2 = store
            .insert_message_returning(&threaded_msg(
                "acc_a",
                "INBOX",
                "12",
                "r2@example.test",
                "r1@example.test",
                "",
                110,
            ))
            .unwrap();
        assert!(r2.inserted && r2.thread_muted);
        let r3 = store
            .insert_message_returning(&threaded_msg(
                "acc_a",
                "INBOX",
                "13",
                "r3@example.test",
                "r2@example.test",
                "",
                120,
            ))
            .unwrap();
        assert!(r3.inserted && r3.thread_muted);

        // 3. Bridging out-of-order merge: independent thread B arrives unmuted, then bridge C
        //    connects muted root and B -> C is muted, B becomes muted, and reply to B is muted!
        let b_out = store
            .insert_message_returning(&threaded_msg(
                "acc_a",
                "INBOX",
                "20",
                "b@example.test",
                "",
                "",
                130,
            ))
            .unwrap();
        assert!(b_out.inserted && !b_out.thread_muted);
        let bridge_out = store
            .insert_message_returning(&threaded_msg(
                "acc_a",
                "INBOX",
                "21",
                "bridge@example.test",
                "b@example.test",
                "<root@example.test> <b@example.test>",
                140,
            ))
            .unwrap();
        assert!(bridge_out.inserted && bridge_out.thread_muted);
        assert!(store.is_thread_muted("acc_a", "INBOX", "20").unwrap());
        let reply_to_b = store
            .insert_message_returning(&threaded_msg(
                "acc_a",
                "INBOX",
                "22",
                "b-child@example.test",
                "b@example.test",
                "",
                150,
            ))
            .unwrap();
        assert!(reply_to_b.inserted && reply_to_b.thread_muted);

        // 4. Multi-account isolation: same Message-ID in acc_b MUST NOT be muted!
        let acc_b_out = store
            .insert_message_returning(&threaded_msg(
                "acc_b",
                "INBOX",
                "1",
                "r4@example.test",
                "root@example.test",
                "<root@example.test>",
                160,
            ))
            .unwrap();
        assert!(acc_b_out.inserted && !acc_b_out.thread_muted);
        assert!(!store.is_thread_muted("acc_b", "INBOX", "1").unwrap());

        // 5. Full thread deletion / UIDVALIDITY rebuild: delete ALL local messages in INBOX,
        //    then receive a brand-new reply -> STILL returns `thread_muted == true`!
        let removed = store.rebuild_folder(inbox_a, 999).unwrap();
        assert!(removed >= 6);
        let after_rebuild = store
            .insert_message_returning(&threaded_msg(
                "acc_a",
                "INBOX",
                "1",
                "post-rebuild@example.test",
                "r3@example.test",
                "",
                200,
            ))
            .unwrap();
        assert!(after_rebuild.inserted && after_rebuild.thread_muted);

        // 6. Batch insert accurately reports per-message `InsertOutcome` (`inserted`, `thread_id`, `thread_muted`).
        let batch_outcomes = store
            .insert_messages_batch(&[
                threaded_msg(
                    "acc_a",
                    "INBOX",
                    "2",
                    "batch-muted@example.test",
                    "post-rebuild@example.test",
                    "",
                    201,
                ),
                threaded_msg(
                    "acc_a",
                    "INBOX",
                    "3",
                    "batch-fresh@example.test",
                    "",
                    "",
                    202,
                ),
                threaded_msg(
                    "acc_a",
                    "INBOX",
                    "3",
                    "batch-fresh@example.test",
                    "",
                    "",
                    202,
                ),
            ])
            .unwrap();
        assert_eq!(batch_outcomes.len(), 3);
        assert!(batch_outcomes[0].inserted && batch_outcomes[0].thread_muted);
        assert!(batch_outcomes[1].inserted && !batch_outcomes[1].thread_muted);
        assert!(!batch_outcomes[2].inserted);

        // 7. `unmute_thread` clears refs and restores `thread_muted == false`.
        assert!(store.unmute_thread("acc_a", "INBOX", "1").unwrap());
        assert!(!store.is_thread_muted("acc_a", "INBOX", "1").unwrap());
        assert!(!store.is_thread_muted("acc_a", "INBOX", "2").unwrap());
        let after_unmute = store
            .insert_message_returning(&threaded_msg(
                "acc_a",
                "INBOX",
                "4",
                "after-unmute@example.test",
                "batch-muted@example.test",
                "",
                210,
            ))
            .unwrap();
        assert!(after_unmute.inserted && !after_unmute.thread_muted);
    }

    #[test]
    fn mute_thread_backfills_zero_thread_id_and_caps_refs_preserving_root_and_newest() {
        let store = Store::open("").unwrap();
        store
            .upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();

        // 1. Legacy row with `thread_id == 0` (simulated pre-backfill state).
        store
            .insert_message(&threaded_msg(
                "acc",
                "INBOX",
                "1",
                "legacy-root@example.test",
                "",
                "",
                100,
            ))
            .unwrap();
        {
            let conn = store.conn.lock().unwrap();
            conn.execute("DELETE FROM thread_refs", []).unwrap();
            conn.execute("UPDATE messages SET thread_id = 0", [])
                .unwrap();
        }
        assert_eq!(store.thread_of("acc", Some("INBOX"), "1").unwrap(), Some(0));

        let muted = store.mute_thread("acc", "INBOX", "1", 1000).unwrap();
        assert!(muted.found);
        assert!(muted.thread_id > 0, "thread_id == 0 必须在静音前先补算");
        assert_eq!(
            store.thread_of("acc", Some("INBOX"), "1").unwrap(),
            Some(muted.thread_id)
        );
        assert!(store.is_thread_muted("acc", "INBOX", "1").unwrap());

        // 2. Cap at MAX_MUTED_REFS_PER_THREAD (128) preserving root + newest.
        let mut chain = Vec::new();
        for i in 0..160usize {
            let msg_id = format!("cap-{i}@example.test");
            let prev = if i == 0 {
                String::new()
            } else {
                format!("cap-{}@example.test", i - 1)
            };
            chain.push(threaded_msg(
                "acc",
                "INBOX",
                &format!("c{i}"),
                &msg_id,
                &prev,
                "",
                200 + i as u64,
            ));
        }
        store.insert_messages_batch(&chain).unwrap();
        let capped = store.mute_thread("acc", "INBOX", "c159", 2000).unwrap();
        assert!(capped.found);
        assert_eq!(capped.muted_ref_count, MAX_MUTED_REFS_PER_THREAD);
        // Root `cap-0` and newest `cap-159` must both be muted.
        assert!(store.is_thread_muted("acc", "INBOX", "c0").unwrap());
        assert!(store.is_thread_muted("acc", "INBOX", "c159").unwrap());
    }

    #[test]
    fn unsubscribe_storage_and_mail_message_wire_json_isolation() {
        let store = Store::open("").unwrap();
        store
            .upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();

        let mut msg = threaded_msg("acc", "INBOX", "1", "u1@example.test", "", "", 100);
        msg.unsubscribe = Some(mime::UnsubscribeMeta {
            https_url: "https://unsub.example.com/one".into(),
            mailto_uri: "mailto:unsub@example.com?subject=Bye".into(),
            one_click: true,
        });
        msg.thread_muted = true;

        // Wire JSON MUST NOT serialize sideband `#[serde(skip)]` fields.
        let wire = serde_json::to_value(&msg).unwrap();
        assert!(wire.get("unsubscribe").is_none());
        assert!(wire.get("thread_muted").is_none());

        let outcome = store.insert_message_returning(&msg).unwrap();
        assert!(outcome.inserted);
        let target = store
            .lookup_unsubscribe_target("acc", "INBOX", "1")
            .unwrap()
            .expect("unsubscribe target stored");
        assert_eq!(target.message_id, outcome.row_id);
        assert_eq!(target.https_url, "https://unsub.example.com/one");
        assert_eq!(target.mailto_uri, "mailto:unsub@example.com?subject=Bye");
        assert!(target.one_click);
        assert_eq!(target.unsubscribed_at, None);
        assert_eq!(
            store.get_unsubscribe_target("acc", "INBOX", "1").unwrap(),
            Some(target)
        );

        assert!(store
            .record_unsubscribed(
                "acc",
                "INBOX",
                "1",
                "News@Example.COM",
                "UNSUB.Example.COM",
                1_700_000_555,
            )
            .unwrap());
        let updated = store
            .lookup_unsubscribe_target("acc", "INBOX", "1")
            .unwrap()
            .unwrap();
        assert_eq!(updated.unsubscribed_at, Some(1_700_000_555));
        assert_eq!(
            store
                .unsubscribed_sender_at("acc", "news@example.com")
                .unwrap(),
            Some(1_700_000_555)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn spawn_search_backfill_skips_shrink_and_write_tx_when_done_and_wakes_on_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("backfill-idle.sqlite3");
        {
            let seed = Store::open(db_path.to_str().unwrap()).unwrap();
            seed.upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
                .unwrap();
            for i in 1..=5usize {
                seed.insert_message(&threaded_msg(
                    "acc",
                    "INBOX",
                    &format!("u{i}"),
                    &format!("bf-{i}@example.test"),
                    "",
                    "",
                    100 + i as u64,
                ))
                .unwrap();
            }
            assert!(seed.search_index_status().unwrap().done);
        }

        // 用独立 RO 连接观测 `PRAGMA data_version`，确认后台回填在 `done=1` 时零写事务。
        let observer = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
        let dv_before: i64 = observer
            .query_row("PRAGMA data_version", [], |row| row.get(0))
            .unwrap();

        let ctx = Context::new();
        let store = Arc::new(Store::open(db_path.to_str().unwrap()).unwrap());
        spawn_search_backfill_with_params(&ctx, &store, 2, std::time::Duration::from_millis(5));

        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert_eq!(
            store.shrink_memory_call_count(),
            0,
            "稳态 done=1 启动不得调用 shrink_memory()"
        );
        let dv_after_idle: i64 = observer
            .query_row("PRAGMA data_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            dv_after_idle, dv_before,
            "稳态 done=1 的 Store::open + spawn_search_backfill 不得产生写事务"
        );

        // 运行时触发 `rebuild_search_index()`：后台任务必须被唤醒，分 3 批（2+2+1）完成回填并恰好调用一次 shrink_memory()。
        store.rebuild_search_index().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let status = store.search_index_status().unwrap();
            if status.done && store.shrink_memory_call_count() >= 1 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "rebuild_search_index 应唤醒后台回填并在完成后执行 shrink_memory"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(store.shrink_memory_call_count(), 1);
        let (found, total) = store
            .search_messages(&SearchQuery {
                text: "body".into(),
                limit: 20,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(total, 5);
        assert_eq!(found.len(), 5);

        // 完成后重新休眠，不再重复 shrink_memory()。
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(store.shrink_memory_call_count(), 1);

        // 跨批累计计数回归：删除低位 id 的前 3 条（仅留 id=4,5）并按 batch=2 重建，
        // 第 1 批索引 2 行（next_cursor=3, done=false），末批查 `id <= 3` 索引 0 行并翻转为 done=1，
        // 累计 `total_indexed == 2 > 0`，仍必须执行一次 `shrink_memory()`。
        {
            let conn = store.conn.lock().unwrap();
            conn.execute("DELETE FROM messages WHERE id <= 3", [])
                .unwrap();
        }
        store.rebuild_search_index().unwrap();
        let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while store.shrink_memory_call_count() < 2 {
            assert!(
                std::time::Instant::now() < deadline2,
                "末批索引 0 行但前批已索引行时仍应触发 shrink_memory()"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(store.search_index_status().unwrap().done);
        assert_eq!(store.shrink_memory_call_count(), 2);

        ctx.dispose().await;
        assert_eq!(Arc::strong_count(&store), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn store_open_defers_optimize_avoids_clean_write_tx_and_recovers_sending_drafts() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("open-optimize.sqlite3");
        {
            let seed = Store::open(db_path.to_str().unwrap()).unwrap();
            seed.upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
                .unwrap();
            for i in 1..=20usize {
                seed.insert_message(&threaded_msg(
                    "acc",
                    "INBOX",
                    &format!("m{i}"),
                    &format!("opt-{i}@example.test"),
                    "",
                    "",
                    1_700_000_000 + i as u64,
                ))
                .unwrap();
            }
        }

        let observer = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
        let has_stat1 = |conn: &Connection| -> bool {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sqlite_stat1')",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert!(
            !has_stat1(&observer),
            "Store::open 阶段尚未跑 optimize，sqlite_stat1 不应存在"
        );
        let dv_before: i64 = observer
            .query_row("PRAGMA data_version", [], |row| row.get(0))
            .unwrap();

        // 1. 稳态重开（0 条 sending 草稿）：不跑同步 optimize，且零写事务。
        let store = Arc::new(Store::open(db_path.to_str().unwrap()).unwrap());
        assert!(!has_stat1(&observer));
        let dv_after_clean_open: i64 = observer
            .query_row("PRAGMA data_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            dv_after_clean_open, dv_before,
            "0 条 sending 草稿的稳态 Store::open 不得产生写事务"
        );

        // 2. 后台单飞 optimize：写锁被占用时优雅退避，释放后填充 sqlite_stat1，且再次调用单飞跳过。
        let ctx = Context::new();
        static TEST_BACKOFF: [std::time::Duration; 4] = [
            std::time::Duration::from_millis(10),
            std::time::Duration::from_millis(10),
            std::time::Duration::from_millis(10),
            std::time::Duration::from_millis(10),
        ];
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder_store = Arc::clone(&store);
        let holder = std::thread::spawn(move || {
            let _busy_guard = holder_store.conn.lock().unwrap();
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
        });
        locked_rx.recv().unwrap();

        spawn_startup_optimize_with_schedule(
            &ctx,
            &store,
            std::time::Duration::from_millis(5),
            &TEST_BACKOFF,
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!has_stat1(&observer), "写锁被占用时应退让而不阻塞");
        let _ = release_tx.send(());
        holder.join().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !has_stat1(&observer) || store.shrink_memory_call_count() < 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "写锁释放后后台 PRAGMA optimize(0x10002) 应填充 sqlite_stat1 并执行 shrink_memory()"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            store.shrink_memory_call_count(),
            1,
            "ANALYZE 更新 sqlite_stat1 后应恰好触发一次 shrink_memory()"
        );
        assert_eq!(
            store.storage_metrics().wal_bytes,
            0,
            "ANALYZE 完成后 shrink_memory() 应将 WAL 截断回 0 B"
        );
        assert!(
            !store.run_startup_optimize(),
            "单飞保护：后台执行过后不应重复执行"
        );
        ctx.dispose().await;
        assert_eq!(Arc::strong_count(&store), 1);

        // 2b. 已有 sqlite_stat1 的稳态重开：单 Deferred 只读事务零写事务，且 run_startup_optimize
        //     在无需更新 sqlite_stat1 时不触发 shrink_memory() 也不产生写事务。
        drop(store);
        let dv_with_stat1: i64 = observer
            .query_row("PRAGMA data_version", [], |row| row.get(0))
            .unwrap();
        let clean_reopen = Store::open(db_path.to_str().unwrap()).unwrap();
        let dv_after_reopen: i64 = observer
            .query_row("PRAGMA data_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            dv_after_reopen, dv_with_stat1,
            "已有 sqlite_stat1 的 v12 稳态重开（单 Deferred 事务）不得产生写事务"
        );
        assert!(clean_reopen.run_startup_optimize());
        assert_eq!(
            clean_reopen.shrink_memory_call_count(),
            0,
            "sqlite_stat1 无需更新时 run_startup_optimize 不应调用 shrink_memory()"
        );
        let dv_after_noop_opt: i64 = observer
            .query_row("PRAGMA data_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            dv_after_noop_opt, dv_with_stat1,
            "无更新的 run_startup_optimize 不得产生写事务"
        );

        // 3. ADR-0036：存在 `send_state='sending'` 草稿时，Store::open 必须同步降级为 `unknown` 并递增 version。
        assert!(matches!(
            clean_reopen
                .create_draft("sending-1", "acc", &DraftPatch::default(), 100)
                .unwrap(),
            DraftWrite::Saved(_)
        ));
        {
            let conn = clean_reopen.conn.lock().unwrap();
            conn.execute(
                "UPDATE drafts SET send_state = 'sending' WHERE id = 'sending-1'",
                [],
            )
            .unwrap();
        }
        drop(clean_reopen);

        let reopened = Store::open(db_path.to_str().unwrap()).unwrap();
        let recovered = reopened.get_draft("sending-1").unwrap().unwrap();
        assert_eq!(recovered.send_state, "unknown");
        assert_eq!(recovered.version, 2);
    }

    #[test]
    fn get_message_detail_single_tx_handles_attachments_inline_cids_and_unsubscribe() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("msg-detail.sqlite3");
        let store = Store::open(db_path.to_str().unwrap()).unwrap();
        store
            .upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        store
            .upsert_folder("acc", "Archive", "Archive", Some(FolderRole::Archive))
            .unwrap();

        // 1. 含退订 + 常规附件
        let mut with_unsub = threaded_msg("acc", "INBOX", "1", "u1@t", "", "", 100);
        with_unsub.sender = "News <news@example.com>".into();
        with_unsub.has_attachments = true;
        with_unsub.attachments = vec![MailAttachment {
            part_index: 0,
            filename: "doc.txt".into(),
            mime_type: "text/plain".into(),
            content_id: String::new(),
            inline: false,
            size: 5,
            stored: true,
            content: Some(b"hello".to_vec()),
        }];
        with_unsub.unsubscribe = Some(mime::UnsubscribeMeta {
            https_url: "https://unsub.example.com/1".into(),
            mailto_uri: String::new(),
            one_click: true,
        });
        let outcome = store.insert_message_returning(&with_unsub).unwrap();
        store
            .record_unsubscribed("acc", "INBOX", "1", "news@example.com", "unsub.example.com", 777)
            .unwrap();

        // 2. 仅内联 CID 附件（has_attachments = false）
        let mut inline_only = threaded_msg("acc", "INBOX", "2", "u2@t", "", "", 101);
        inline_only.has_attachments = false;
        inline_only.attachments = vec![MailAttachment {
            part_index: 0,
            filename: "pixel.png".into(),
            mime_type: "image/png".into(),
            content_id: "img1@cid".into(),
            inline: true,
            size: 3,
            stored: true,
            content: Some(vec![1, 2, 3]),
        }];
        store.insert_message(&inline_only).unwrap();

        // 3. 降级兜底 `message.eml`（has_attachments = false 且无 HTML 正文）
        let mut degraded = threaded_msg("acc", "INBOX", "3", "u3@t", "", "", 102);
        degraded.has_attachments = false;
        degraded.attachments = vec![MailAttachment {
            part_index: 0,
            filename: "message.eml".into(),
            mime_type: "message/rfc822".into(),
            content_id: String::new(),
            inline: false,
            size: 4,
            stored: true,
            content: Some(b"raw!".to_vec()),
        }];
        store.insert_message(&degraded).unwrap();

        // 4. 无附件、无退订（即便同发件人有退订历史，也应跳过 unsubscribe_history 查询返回 None）
        let mut plain = threaded_msg("acc", "INBOX", "4", "u4@t", "", "", 103);
        plain.sender = "news@example.com".into();
        store.insert_message(&plain).unwrap();

        // 5. 同 UID 在 Archive：省略 folder 时应消歧到 INBOX。
        let arch = threaded_msg("acc", "Archive", "2", "u2-arch@t", "", "", 50);
        store.insert_message(&arch).unwrap();

        let d1 = store
            .get_message_detail("acc", Some("INBOX"), "1")
            .unwrap()
            .expect("d1 found");
        assert_eq!(d1.message.attachments.len(), 1);
        assert_eq!(d1.message.attachments[0].filename, "doc.txt");
        let target = d1.unsubscribe_target.expect("unsub target");
        assert_eq!(target.message_id, outcome.row_id);
        assert_eq!(target.unsubscribed_at, Some(777));
        assert_eq!(d1.sender_unsubscribed_at, Some(777));

        let d2 = store
            .get_message_detail("acc", Some("INBOX"), "2")
            .unwrap()
            .expect("d2 found");
        assert!(!d2.message.has_attachments);
        assert_eq!(d2.message.attachments.len(), 1);
        assert_eq!(d2.message.attachments[0].content_id, "img1@cid");
        assert!(d2.unsubscribe_target.is_none());
        assert!(d2.sender_unsubscribed_at.is_none());

        let d3 = store
            .get_message_detail("acc", Some("INBOX"), "3")
            .unwrap()
            .expect("d3 found");
        assert!(!d3.message.has_attachments);
        assert_eq!(d3.message.attachments.len(), 1);
        assert_eq!(d3.message.attachments[0].filename, "message.eml");

        let d4 = store
            .get_message_detail("acc", Some("INBOX"), "4")
            .unwrap()
            .expect("d4 found");
        assert!(d4.message.attachments.is_empty());
        assert!(d4.unsubscribe_target.is_none());
        assert!(d4.sender_unsubscribed_at.is_none());

        let disambiguated = store
            .get_message_detail("acc", None, "2")
            .unwrap()
            .expect("disambiguated");
        assert_eq!(disambiguated.message.folder, "INBOX");
        assert_eq!(disambiguated.message.attachments.len(), 1);

        assert!(store
            .get_message_detail("acc", Some("INBOX"), "missing")
            .unwrap()
            .is_none());
    }

    #[test]
    fn upsert_folders_batch_is_atomic_updates_present_and_keeps_synchronous_full() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("folders-batch.sqlite3");
        let store = Store::open(db_path.to_str().unwrap()).unwrap();

        // 严格保持 PRAGMA synchronous = FULL (2) 与 mmap_size = 0。
        {
            let conn = store.conn.lock().unwrap();
            let sync: i64 = conn
                .pragma_query_value(None, "synchronous", |r| r.get(0))
                .unwrap();
            let mmap: i64 = conn
                .pragma_query_value(None, "mmap_size", |r| r.get(0))
                .unwrap();
            assert_eq!(sync, 2, "must keep PRAGMA synchronous = FULL");
            assert_eq!(mmap, 0, "must keep PRAGMA mmap_size = 0");
        }

        let batch1 = vec![
            FolderUpsert {
                name: "INBOX".into(),
                display_name: "INBOX".into(),
                role: Some(FolderRole::Inbox),
            },
            FolderUpsert {
                name: "Sent".into(),
                display_name: "Sent".into(),
                role: Some(FolderRole::Sent),
            },
            FolderUpsert {
                name: "Archive".into(),
                display_name: "Archive".into(),
                role: Some(FolderRole::Archive),
            },
            FolderUpsert {
                name: "OldLabel".into(),
                display_name: "Old Label".into(),
                role: None,
            },
        ];
        let ids1 = store.upsert_folders_batch("acc", &batch1).unwrap();
        assert_eq!(ids1.len(), 4);

        // 在 INBOX 上推进游标，验证后续批量更新绝不覆盖既有游标。
        store
            .advance_folder_cursor(ids1[0], 42, Some(99), 1_700_000_000)
            .unwrap();

        // 无变更重放：返回完全相同的 folder_id，零状态漂移。
        let ids_repeat = store.upsert_folders_batch("acc", &batch1).unwrap();
        assert_eq!(ids_repeat, ids1);

        // 删除 OldLabel、改名 Archive、新增 Projects、并包含重复 INBOX 条目：单事务原子完成。
        let batch2 = vec![
            FolderUpsert {
                name: "INBOX".into(),
                display_name: "INBOX".into(),
                role: Some(FolderRole::Inbox),
            },
            FolderUpsert {
                name: "Archive".into(),
                display_name: "All Archive".into(),
                role: Some(FolderRole::Archive),
            },
            FolderUpsert {
                name: "Projects".into(),
                display_name: "Projects".into(),
                role: None,
            },
            FolderUpsert {
                name: "INBOX".into(),
                display_name: "INBOX".into(),
                role: Some(FolderRole::Inbox),
            },
        ];
        let ids2 = store.upsert_folders_batch("acc", &batch2).unwrap();
        assert_eq!(ids2[0], ids1[0]);
        assert_eq!(ids2[1], ids1[2]);
        assert_eq!(ids2[3], ids1[0], "duplicate name resolves to same id");

        let inbox = store.folder_by_name("acc", "INBOX").unwrap().unwrap();
        assert!(inbox.present);
        assert_eq!(inbox.uid_validity, Some(42));
        assert_eq!(inbox.last_seen_uid, Some(99));

        let archive = store.folder_by_name("acc", "Archive").unwrap().unwrap();
        assert!(archive.present);
        assert_eq!(archive.display_name, "All Archive");

        let sent = store.folder_by_name("acc", "Sent").unwrap().unwrap();
        assert!(!sent.present, "absent folder must be marked present=0");
        let old = store.folder_by_name("acc", "OldLabel").unwrap().unwrap();
        assert!(!old.present, "absent folder must be marked present=0");
        let projects = store.folder_by_name("acc", "Projects").unwrap().unwrap();
        assert!(projects.present);
        assert_eq!(projects.id, ids2[2]);

        // 空列表将所有在席文件夹标记为缺席。
        assert!(store.upsert_folders_batch("acc", &[]).unwrap().is_empty());
        assert!(store
            .list_folders(Some("acc"))
            .unwrap()
            .into_iter()
            .all(|f| !f.present));
    }

    #[test]
    fn lazy_read_pool_opens_on_demand_respects_budget_and_drops_idle_on_shrink() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("lazy-pool.sqlite3");
        let store = Arc::new(Store::open(db_path.to_str().unwrap()).unwrap());

        assert_eq!(store.reader_pool_size(), 2);
        assert_eq!(
            store.opened_reader_count(),
            0,
            "Store::open must not eagerly open RO connections"
        );

        // 验证写连接预算为 256 KiB（256 + 512 + 256 = 1,024 KiB 总上限）。
        {
            let conn = store.conn.lock().unwrap();
            let writer_cache: i64 = conn
                .pragma_query_value(None, "cache_size", |r| r.get(0))
                .unwrap();
            assert_eq!(writer_cache, -WRITER_CACHE_KIB);
        }

        // 无头空闲态 `count()` / `storage_metrics()` 复用空闲写连接，不拉起多余 RO 连接。
        assert_eq!(store.count().unwrap(), 0);
        let _ = store.storage_metrics();
        assert_eq!(
            store.opened_reader_count(),
            0,
            "headless status diagnostics must not open idle RO connections"
        );

        // 首次常规只读查询仅懒打开 RO#1（512 KiB）。
        assert!(store.list_folders(None).unwrap().is_empty());
        assert_eq!(store.opened_reader_count(), 1);
        let first_cache: i64 = store
            .with_read_conn(|conn| conn.pragma_query_value(None, "cache_size", |r| r.get(0)))
            .unwrap();
        assert_eq!(first_cache, -PRIMARY_READER_CACHE_KIB);

        // 两个并发只读查询同时借出 RO#1 与懒打开的 RO#2（256 KiB）。
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let barrier_hook = Arc::clone(&barrier);
        store.set_read_checkout_hook(Some(Arc::new(move || {
            barrier_hook.wait();
        })));
        let caches = Arc::new(Mutex::new(Vec::<i64>::new()));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let s = Arc::clone(&store);
            let c = Arc::clone(&caches);
            handles.push(std::thread::spawn(move || {
                let sz: i64 = s
                    .with_read_conn(|conn| {
                        conn.pragma_query_value(None, "cache_size", |r| r.get(0))
                    })
                    .unwrap();
                c.lock().unwrap().push(sz);
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        store.set_read_checkout_hook(None);
        assert_eq!(store.opened_reader_count(), 2);
        let mut observed = caches.lock().unwrap().clone();
        observed.sort_unstable();
        assert_eq!(
            observed,
            vec![-PRIMARY_READER_CACHE_KIB, -SECONDARY_READER_CACHE_KIB],
            "total cache must be 256 + 512 + 256 = 1,024 KiB"
        );
        assert_eq!(
            WRITER_CACHE_KIB + PRIMARY_READER_CACHE_KIB + SECONDARY_READER_CACHE_KIB,
            1024
        );

        // `invalidate_stats` 递增代次后再次读正常重开并保持 autocommit。
        store.readers.as_ref().unwrap().invalidate_stats();
        assert!(store.list_folders(None).unwrap().is_empty());

        // `shrink_memory` 必须释放全部空闲 RO 连接，使无头空闲态回归单连接低占用。
        store.shrink_memory();
        assert_eq!(
            store.opened_reader_count(),
            0,
            "shrink_memory must drop all idle RO connections"
        );

        // 空闲释放后下一次常规读按需重新懒打开 RO#1。
        assert!(store.list_folders(None).unwrap().is_empty());
        assert_eq!(store.opened_reader_count(), 1);
    }

    #[test]
    fn mail_committed_skips_duplicate_store_plugin_insert_while_direct_mail_filtered_persists() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("committed-dedup.sqlite3");
        let ctx = Context::new();
        ctx.provide::<StoreConfig>(Arc::new(StoreConfig {
            db_path: db_path.to_string_lossy().into_owned(),
        }));
        StorePlugin.apply(&ctx).unwrap();
        let store = ctx.get::<Store>().unwrap();

        let received = Arc::new(Mutex::new(Vec::<String>::new()));
        let received_cb = Arc::clone(&received);
        let ctx_reentrant = ctx.clone();
        let _listener = ctx.on_emit::<MailFiltered>(move |msg| {
            received_cb.lock().unwrap().push(msg.uid.clone());
            // 模拟在 MailFiltered 回调里重入发出另一封不同消息：必须照常由 StorePlugin 落库。
            if msg.uid == "1" {
                ctx_reentrant.emit::<MailFiltered>(MailMessage {
                    account: "acc".into(),
                    folder: "INBOX".into(),
                    uid: "3".into(),
                    subject: "reentrant".into(),
                    ..Default::default()
                });
            }
        });

        // 1. 主收件箱权威落库 + 强类型 MailCommitted：StorePlugin 跳过重复落库但照常触发 MailFiltered。
        let m1 = MailMessage {
            account: "acc".into(),
            folder: "INBOX".into(),
            uid: "1".into(),
            subject: "primary".into(),
            ..Default::default()
        };
        let outcome = store.insert_message_returning(&m1).unwrap();
        assert!(outcome.inserted);
        assert_eq!(store.insert_message_call_count(), 1);
        emit_committed_primary(&ctx, store.instance_id(), m1);
        // m1 未重复写库（+0），重入的 m3 正常写库（+1）=> 总计 2。
        assert_eq!(store.insert_message_call_count(), 2);
        assert!(store.get_message("acc", Some("INBOX"), "1").unwrap().is_some());
        assert!(store.get_message("acc", Some("INBOX"), "3").unwrap().is_some());

        // 2. 非 receive 生产者 / 单元测试直接发 MailFiltered：StorePlugin 照常落库。
        ctx.emit::<MailFiltered>(MailMessage {
            account: "acc".into(),
            folder: "INBOX".into(),
            uid: "2".into(),
            subject: "direct".into(),
            ..Default::default()
        });
        assert_eq!(store.insert_message_call_count(), 3);
        assert!(store.get_message("acc", Some("INBOX"), "2").unwrap().is_some());
        assert_eq!(received.lock().unwrap().as_slice(), &["1", "3", "2"]);

        // 3. 未挂载 StorePlugin 时，`emit_committed_primary` 回退直接广播 `MailFiltered`。
        let bare_ctx = Context::new();
        let bare_seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let bare_seen_cb = Arc::clone(&bare_seen);
        let _bare_listener = bare_ctx.on_emit::<MailFiltered>(move |m| {
            bare_seen_cb.lock().unwrap().push(m.uid);
        });
        emit_committed_primary(
            &bare_ctx,
            store.instance_id(),
            MailMessage {
                account: "acc".into(),
                folder: "INBOX".into(),
                uid: "9".into(),
                ..Default::default()
            },
        );
        assert_eq!(bare_seen.lock().unwrap().as_slice(), &["9"]);
    }
}
