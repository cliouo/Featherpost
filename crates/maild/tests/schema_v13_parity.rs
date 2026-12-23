//! Phase 1d Minimal Schema v13 端到端一致性、属性模糊回归、降级/恢复与防护门禁测试。
//!
//! 覆盖：
//! 1. 随机操作序列（insert / batch / mark / move / pending_removal / delete / rebuild_folder /
//!    mute / unmute / draft CRUD / backup + restore）下的全量等价性断言：
//!    - `folder_stats` vs 全量 SQL 重算（100% 精确一致）；
//!    - `list_folders_with_counts` / `folder_counts` / `summary_page` / `menu_inbox_unread_and_recent`；
//!    - `drafts.snippet` vs `maild::drafts::snippet_of(&draft)`；
//!    - `search_contacts` 缓存路径 vs 原始 `mailparse::addrparse`（且 `message_contacts` 零孤儿）；
//!    - `PRAGMA integrity_check == ok`；
//!    - 双向 FTS5 rowid diff（0 漏行、0 幽灵行）。
//! 2. v11 / v12 / v13 备份 `restore_database` + 升级完整验证（保留 `validate_schema_v12`）；
//! 3. v12 → v13 磁盘空间不足快失败（不修改原 v12 库）；
//! 4. v12 夹带保留对象拒绝、v13 触发器篡改拒绝、v14 未来版本 fail-closed（不改 `journal_mode`）；
//! 5. 非计数列写入（`thread_id`/`answered`/`mute`）零触碰 `folder_stats`、`recompute_folder_stats` 恢复与
//!    `shrink_memory` 写连接预编译语句缓存清理。

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use maild::contacts::{
    rank_contacts, ContactMessageRow, FALLBACK_PREFIX_ROW_LIMIT, RECENT_CONTACT_SAMPLE_LIMIT,
    SENT_CONTACT_SAMPLE_LIMIT,
};
use maild::drafts::{generate_draft_id, snippet_of, DraftPatch};
use maild::events::MailMessage;
use maild::folders::FolderRole;
use maild::pending::{MessageFlag, OpState};
use maild::store::{
    backup_database, restore_database, Store, StoreOpenError, SummaryFilter, SCHEMA_VERSION,
};
use rusqlite::{params, Connection, OpenFlags};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn bool(&mut self) -> bool {
        self.next_u64() & 1 == 0
    }
}

fn downgrade_v13_to_v12(conn: &Connection) {
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS messages_folder_stats_insert;
         DROP TRIGGER IF EXISTS messages_folder_stats_delete;
         DROP TRIGGER IF EXISTS messages_folder_stats_update;
         DROP TRIGGER IF EXISTS messages_contacts_delete;
         DROP TABLE IF EXISTS folder_stats;
         DROP TABLE IF EXISTS message_contacts;
         CREATE TABLE drafts_v12 (
           id TEXT PRIMARY KEY NOT NULL,
           account TEXT NOT NULL,
           from_address TEXT NOT NULL DEFAULT '',
           to_addrs TEXT NOT NULL DEFAULT '[]',
           cc_addrs TEXT NOT NULL DEFAULT '[]',
           bcc_addrs TEXT NOT NULL DEFAULT '[]',
           subject TEXT NOT NULL DEFAULT '',
           body TEXT NOT NULL DEFAULT '',
           body_html TEXT NOT NULL DEFAULT '',
           in_reply_to TEXT NOT NULL DEFAULT '',
           reference_ids TEXT NOT NULL DEFAULT '',
           version INTEGER NOT NULL DEFAULT 1 CHECK(version >= 1),
           created_at INTEGER NOT NULL CHECK(created_at >= 0),
           updated_at INTEGER NOT NULL CHECK(updated_at >= 0),
           send_state TEXT NOT NULL DEFAULT 'editing',
           sent_archive INTEGER
         );
         INSERT INTO drafts_v12
           (id, account, from_address, to_addrs, cc_addrs, bcc_addrs,
            subject, body, body_html, in_reply_to, reference_ids,
            version, created_at, updated_at, send_state, sent_archive)
         SELECT
            id, account, from_address, to_addrs, cc_addrs, bcc_addrs,
            subject, body, body_html, in_reply_to, reference_ids,
            version, created_at, updated_at, send_state, sent_archive
         FROM drafts;
         DROP TABLE drafts;
         ALTER TABLE drafts_v12 RENAME TO drafts;
         CREATE INDEX idx_drafts_account_updated ON drafts(account, updated_at DESC, id);
         PRAGMA user_version=12;",
    )
    .unwrap();
}

fn downgrade_v13_to_v11(conn: &Connection) {
    downgrade_v13_to_v12(conn);
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS messages_unsubscribe_delete;
         DROP TABLE IF EXISTS message_unsubscribe;
         DROP TABLE IF EXISTS unsubscribe_history;
         DROP TABLE IF EXISTS muted_thread_refs;
         PRAGMA user_version=11;",
    )
    .unwrap();
}

fn raw_contact_search_oracle(
    conn: &Connection,
    account: &str,
    query: &str,
    own_addresses: &[String],
    limit: usize,
) -> Vec<maild::contacts::ContactSuggestion> {
    let mut rows: Vec<ContactMessageRow> = Vec::new();
    let decode = |row: &rusqlite::Row<'_>| {
        Ok(ContactMessageRow {
            id: row.get(0)?,
            sender: row.get(1)?,
            recipient: row.get(2)?,
            cc: row.get(3)?,
            sort_at: row.get::<_, i64>(4)?.max(0) as u64,
            folder_role: row.get(5)?,
            cached_contacts: None,
        })
    };
    {
        let mut stmt = conn
            .prepare(
                "SELECT m.id, m.sender, m.recipient, m.cc, m.sort_at, f.role
                 FROM messages m
                 JOIN folders f ON f.id = m.folder_id AND f.account = m.account
                 WHERE m.account = ?1 AND m.pending_removal = 0 AND m.deleted = 0
                   AND f.role NOT IN ('spam', 'trash', 'drafts')
                 ORDER BY m.sort_at DESC, m.id DESC
                 LIMIT ?2",
            )
            .unwrap();
        for row in stmt
            .query_map(params![account, RECENT_CONTACT_SAMPLE_LIMIT as i64], decode)
            .unwrap()
        {
            rows.push(row.unwrap());
        }
    }
    let sent_ids: Vec<i64> = {
        let mut stmt = conn
            .prepare("SELECT id FROM folders WHERE account = ?1 AND role = 'sent'")
            .unwrap();
        stmt.query_map(params![account], |r| r.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    for fid in sent_ids {
        let mut stmt = conn
            .prepare(
                "SELECT m.id, m.sender, m.recipient, m.cc, m.sort_at, 'sent'
                 FROM messages m
                 WHERE m.folder_id = ?1 AND m.account = ?2
                   AND m.pending_removal = 0 AND m.deleted = 0
                 ORDER BY m.sort_at DESC, m.id DESC
                 LIMIT ?3",
            )
            .unwrap();
        for row in stmt
            .query_map(
                params![fid, account, SENT_CONTACT_SAMPLE_LIMIT as i64],
                decode,
            )
            .unwrap()
        {
            rows.push(row.unwrap());
        }
    }

    let first_pass = rank_contacts(&rows, query, own_addresses, limit, None);
    if !query.trim().is_empty() && first_pass.len() < limit {
        if let Some(fts) = maild::contacts::build_contact_fts_prefix_expression(query) {
            let mut stmt = conn
                .prepare(
                    "SELECT m.id, m.sender, m.recipient, m.cc, m.sort_at, f.role
                     FROM messages_fts
                     JOIN messages m ON m.id = messages_fts.rowid
                     JOIN folders f ON f.id = m.folder_id AND f.account = m.account
                     WHERE messages_fts MATCH ?1 AND m.account = ?2
                       AND m.pending_removal = 0 AND m.deleted = 0
                       AND f.role NOT IN ('spam', 'trash', 'drafts')
                     ORDER BY m.sort_at DESC, m.id DESC
                     LIMIT ?3",
                )
                .unwrap();
            let extra: Vec<ContactMessageRow> = stmt
                .query_map(
                    params![fts, account, FALLBACK_PREFIX_ROW_LIMIT as i64],
                    decode,
                )
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            if !extra.is_empty() {
                rows.extend(extra);
                return rank_contacts(&rows, query, own_addresses, limit, None);
            }
        }
    }
    first_pass
}

fn assert_full_v13_parity(store: &Store, db_path: &Path, accounts: &[&str]) {
    let ro = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();

    // 1. PRAGMA integrity_check == ok
    let integrity: String = ro
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok", "integrity_check must be ok");

    // 2. 双向 FTS5 rowid diff：0 漏行，0 幽灵行
    let missing_fts: Vec<i64> = ro
        .prepare("SELECT id FROM messages EXCEPT SELECT rowid FROM messages_fts")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        missing_fts.is_empty(),
        "messages missing from messages_fts: {missing_fts:?}"
    );
    let ghost_fts: Vec<i64> = ro
        .prepare("SELECT rowid FROM messages_fts EXCEPT SELECT id FROM messages")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        ghost_fts.is_empty(),
        "ghost rowids in messages_fts: {ghost_fts:?}"
    );

    // 3. `message_contacts` 零孤儿行
    let orphan_contacts: Vec<i64> = ro
        .prepare("SELECT message_row_id FROM message_contacts EXCEPT SELECT id FROM messages")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        orphan_contacts.is_empty(),
        "orphan rows in message_contacts: {orphan_contacts:?}"
    );

    // 4. `folder_stats` vs 全量 SQL 重算（100% 精确一致）
    let mut expected_stats: BTreeMap<i64, (i64, i64, i64)> = BTreeMap::new();
    {
        let mut stmt = ro
            .prepare(
                "SELECT folder_id,
                        COUNT(*),
                        COALESCE(SUM(CASE WHEN seen = 0 THEN 1 ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN flagged = 1 THEN 1 ELSE 0 END), 0)
                 FROM messages
                 WHERE pending_removal = 0
                 GROUP BY folder_id",
            )
            .unwrap();
        for row in stmt
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?)))
            })
            .unwrap()
        {
            let (fid, triple) = row.unwrap();
            expected_stats.insert(fid, triple);
        }
    }
    let mut actual_stats: BTreeMap<i64, (i64, i64, i64)> = BTreeMap::new();
    {
        let mut stmt = ro
            .prepare("SELECT folder_id, visible_count, unread_count, flagged_count FROM folder_stats")
            .unwrap();
        for row in stmt
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?)))
            })
            .unwrap()
        {
            let (fid, triple) = row.unwrap();
            assert!(
                triple.0 >= 0 && triple.1 >= 0 && triple.2 >= 0,
                "negative folder_stats for {fid}: {triple:?}"
            );
            if triple != (0, 0, 0) {
                actual_stats.insert(fid, triple);
            }
        }
    }
    assert_eq!(
        actual_stats, expected_stats,
        "folder_stats drifted from full SQL recount"
    );

    // 5. `list_folders_with_counts` & `folder_counts` 精确对齐
    let all_listed = store.list_folders_with_counts(None).unwrap();
    for (folder, vis, unread) in &all_listed {
        let exp = expected_stats.get(&folder.id).copied().unwrap_or((0, 0, 0));
        assert_eq!(
            (*vis, *unread),
            (exp.0, exp.1),
            "list_folders_with_counts(None) mismatch for folder {}",
            folder.id
        );
        assert_eq!(
            store.folder_counts(folder.id).unwrap(),
            (exp.0, exp.1),
            "folder_counts mismatch for folder {}",
            folder.id
        );
    }
    for acc in accounts {
        let acc_listed = store.list_folders_with_counts(Some(acc)).unwrap();
        for (folder, vis, unread) in &acc_listed {
            let exp = expected_stats.get(&folder.id).copied().unwrap_or((0, 0, 0));
            assert_eq!(
                (*vis, *unread),
                (exp.0, exp.1),
                "list_folders_with_counts({acc}) mismatch for folder {}",
                folder.id
            );
        }
    }

    // 6. `summary_page` 全过滤矩阵 `total` 对齐原始 `SELECT COUNT(*) FROM messages`
    let raw_count = |where_sql: &str| -> i64 {
        ro.query_row(
            &format!(
                "SELECT COUNT(*) FROM messages m LEFT JOIN folders f ON f.id = m.folder_id \
                 WHERE m.pending_removal = 0 {where_sql}"
            ),
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    let check_summary_total = |label: &str, filter: SummaryFilter, raw_where: &str| {
        let page = store.summary_page_with_cursors(&filter, 10, 0, None, None).unwrap();
        let expected = raw_count(raw_where);
        assert_eq!(page.total, expected, "summary_page total mismatch for {label}");
    };
    check_summary_total("all", SummaryFilter::default(), "");
    check_summary_total(
        "unread",
        SummaryFilter {
            seen: Some(false),
            ..Default::default()
        },
        "AND m.seen = 0",
    );
    check_summary_total(
        "read",
        SummaryFilter {
            seen: Some(true),
            ..Default::default()
        },
        "AND m.seen = 1",
    );
    check_summary_total(
        "flagged",
        SummaryFilter {
            flagged: Some(true),
            ..Default::default()
        },
        "AND m.flagged = 1",
    );
    check_summary_total(
        "unflagged",
        SummaryFilter {
            flagged: Some(false),
            ..Default::default()
        },
        "AND m.flagged = 0",
    );
    check_summary_total(
        "unified inbox",
        SummaryFilter {
            role: Some("inbox".into()),
            ..Default::default()
        },
        "AND f.role = 'inbox'",
    );
    check_summary_total(
        "subset accounts unified inbox unread",
        SummaryFilter {
            accounts: Some(vec!["acc1".into(), "acc3".into()]),
            role: Some("inbox".into()),
            seen: Some(false),
            ..Default::default()
        },
        "AND m.account IN ('acc1', 'acc3') AND f.role = 'inbox' AND m.seen = 0",
    );
    check_summary_total(
        "single account all",
        SummaryFilter {
            account: Some("acc2".into()),
            ..Default::default()
        },
        "AND m.account = 'acc2'",
    );
    check_summary_total(
        "single account flagged exclude trash/spam",
        SummaryFilter {
            account: Some("acc1".into()),
            flagged: Some(true),
            exclude_trash_spam: true,
            ..Default::default()
        },
        "AND m.account = 'acc1' AND m.flagged = 1 AND f.role NOT IN ('trash', 'spam')",
    );
    check_summary_total(
        "global exclude trash/spam",
        SummaryFilter {
            exclude_trash_spam: true,
            ..Default::default()
        },
        "AND f.role NOT IN ('trash', 'spam')",
    );
    check_summary_total(
        "compound flagged+unread",
        SummaryFilter {
            flagged: Some(true),
            seen: Some(false),
            ..Default::default()
        },
        "AND m.flagged = 1 AND m.seen = 0",
    );
    check_summary_total(
        "has_attachments",
        SummaryFilter {
            has_attachments: Some(true),
            ..Default::default()
        },
        "AND m.has_attachments = 1",
    );

    // 7. `menu_inbox_unread_and_recent` 未读计数精确对齐
    let active_accs: Vec<String> = accounts.iter().map(|s| (*s).to_string()).collect();
    let menu = store.menu_inbox_unread_and_recent(&active_accs, 8).unwrap();
    let expected_menu_unread: i64 = ro
        .query_row(
            "SELECT COUNT(*) FROM messages m JOIN folders f ON f.id = m.folder_id
             WHERE m.pending_removal = 0 AND m.seen = 0 AND f.role = 'inbox' AND f.present = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(menu.unread_count, expected_menu_unread as u64);

    // 8. `drafts.snippet` 与 `list_drafts` 全量对齐 `get_draft` + `snippet_of(&draft)`
    let (draft_summaries, draft_total) = store.list_drafts(None, 500, 0).unwrap();
    assert_eq!(draft_summaries.len() as i64, draft_total);
    for summary in &draft_summaries {
        let full = store.get_draft(&summary.id).unwrap().expect("draft exists");
        assert_eq!(summary.snippet, snippet_of(&full));
        assert_eq!(summary.version, full.version);
        assert_eq!(summary.to, full.to);
        assert_eq!(summary.subject, full.subject);
        assert_eq!(summary.attachment_count as usize, full.attachments.len());
    }

    // 9. `search_contacts` 缓存路径与原始 `addrparse` 100% 等价
    for acc in accounts {
        let own = vec![format!("me@{acc}.example.test")];
        for q in ["", "alice", "bob", "team", "zzz"] {
            let actual = store.search_contacts(acc, q, &own, 12).unwrap();
            let expected = raw_contact_search_oracle(&ro, acc, q, &own, 12);
            assert_eq!(
                actual, expected,
                "search_contacts mismatch for account={acc} query={q:?}"
            );
        }
    }
}

#[test]
fn schema_v13_randomized_parity_fuzz_and_fts_bidirectional_diff() {
    assert_eq!(SCHEMA_VERSION, 13);
    let accounts = ["acc1", "acc2", "acc3"];
    let folders: [(&str, Option<FolderRole>); 6] = [
        ("INBOX", Some(FolderRole::Inbox)),
        ("Sent", Some(FolderRole::Sent)),
        ("Archive", Some(FolderRole::Archive)),
        ("Trash", Some(FolderRole::Trash)),
        ("Spam", Some(FolderRole::Spam)),
        ("Work", None),
    ];
    let sender_pool = [
        r#""Doe, Alice" <Alice.Doe@Example.COM>"#,
        "Bob Builder <bob@partner.org>",
        "Team Group: Carol <carol@team.test>, Dave <dave@team.test>;",
        "中文联系人 <cn.user@example.cn>",
        "invalid-no-at-sign",
        "me@acc1.example.test",
    ];
    let recipient_pool = [
        "me@acc1.example.test, Peer One <peer1@example.org>",
        r#""Smith, Eve" <eve@example.net>"#,
        "Bob Builder <bob@partner.org>, Carol <carol@team.test>",
        "",
    ];
    let cc_pool = [
        "",
        "CC User <cc.user@example.org>",
        "Team <team.alias@example.test>, Alice <Alice.Doe@Example.COM>",
    ];

    for seed in [0x51_30_13_01_u64, 0xCAFE_BABE_1302_u64] {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("fuzz.sqlite3");
        let mut store = Store::open(db_path.to_str().unwrap()).unwrap();
        let mut rng = Rng::new(seed);

        let mut folder_ids: HashMap<(&str, &str), i64> = HashMap::new();
        for acc in accounts {
            for (name, role) in folders {
                let id = store.upsert_folder(acc, name, name, role).unwrap();
                folder_ids.insert((acc, name), id);
            }
        }

        let mut next_uid: u64 = 1;
        let mut live_msgs: Vec<(String, String, String)> = Vec::new();
        let mut live_drafts: Vec<(String, String, u64)> = Vec::new();
        let mut now: u64 = 1_750_000_000;

        for step in 0..260usize {
            now += 10;
            let op = rng.range(100);
            match op {
                // 0..32: insert single message or small batch (with occasional duplicate UID)
                0..=32 => {
                    let batch_len = if rng.range(3) == 0 { 3 } else { 1 };
                    let mut batch = Vec::with_capacity(batch_len);
                    for _ in 0..batch_len {
                        let acc = accounts[rng.range(accounts.len())];
                        let (fname, frole) = folders[rng.range(folders.len())];
                        let uid = if !live_msgs.is_empty() && rng.range(10) == 0 {
                            // 触发 INSERT OR IGNORE 重复路径
                            live_msgs[rng.range(live_msgs.len())].2.clone()
                        } else {
                            let u = next_uid.to_string();
                            next_uid += 1;
                            u
                        };
                        let msg = MailMessage {
                            account: acc.into(),
                            folder: fname.into(),
                            folder_role: frole.map(|r| r.as_str().into()).unwrap_or_default(),
                            uid: uid.clone(),
                            sender: sender_pool[rng.range(sender_pool.len())].into(),
                            recipient: recipient_pool[rng.range(recipient_pool.len())].into(),
                            cc: cc_pool[rng.range(cc_pool.len())].into(),
                            subject: format!("Fuzz subject #{step}-{uid}"),
                            body: format!("Body content {step} {uid}"),
                            snippet: format!("Snippet {uid}"),
                            message_id: format!("fuzz-{step}-{uid}@example.test"),
                            received_at: now,
                            date_at: Some(now),
                            sort_at: now,
                            seen: rng.bool(),
                            flagged: rng.bool(),
                            answered: rng.bool(),
                            deleted: rng.range(12) == 0,
                            has_attachments: rng.range(5) == 0,
                            ..Default::default()
                        };
                        batch.push(msg);
                    }
                    if batch.len() == 1 {
                        let m = &batch[0];
                        if store.insert_message(m).unwrap() {
                            live_msgs.push((m.account.clone(), m.folder.clone(), m.uid.clone()));
                        }
                    } else {
                        let _ = store.insert_messages_batch(&batch).unwrap();
                        for m in &batch {
                            let key = (m.account.clone(), m.folder.clone(), m.uid.clone());
                            if !live_msgs.contains(&key) {
                                live_msgs.push(key);
                            }
                        }
                    }
                }
                // 33..52: queue_flag_ops (seen/flagged/answered/deleted) + settle Done or Failed rollback
                33..=52 if !live_msgs.is_empty() => {
                    let (acc, folder, uid) = live_msgs[rng.range(live_msgs.len())].clone();
                    let flag = match rng.range(4) {
                        0 => MessageFlag::Seen,
                        1 => MessageFlag::Flagged,
                        2 => MessageFlag::Answered,
                        _ => MessageFlag::Deleted,
                    };
                    let val = rng.bool();
                    let queued = store
                        .queue_flag_ops(&acc, &folder, &[uid], flag, val, now)
                        .unwrap();
                    if queued > 0 {
                        if let Some(pending) = store.claim_next_op(&acc, now + 1).unwrap() {
                            let outcome = if rng.range(4) == 0 {
                                OpState::Failed
                            } else {
                                OpState::Done
                            };
                            let _ = store.finish_op(&pending, outcome, "fuzz", now + 2).unwrap();
                        }
                    }
                }
                // 53..66: queue_move_ops (pending_removal = 1) + Done(delete) / Failed(restore) / leave pending
                53..=66 if !live_msgs.is_empty() => {
                    let idx = rng.range(live_msgs.len());
                    let (acc, folder, uid) = live_msgs[idx].clone();
                    let queued = store
                        .queue_move_ops(&acc, &folder, std::slice::from_ref(&uid), "Archive", now)
                        .unwrap();
                    if queued > 0 {
                        match rng.range(3) {
                            0 => {
                                // Done -> 物理删除行
                                if let Some(pending) = store.claim_next_op(&acc, now + 1).unwrap() {
                                    let _ = store
                                        .finish_op(&pending, OpState::Done, "", now + 2)
                                        .unwrap();
                                    live_msgs.swap_remove(idx);
                                }
                            }
                            1 => {
                                // Failed -> 恢复 pending_removal = 0
                                if let Some(pending) = store.claim_next_op(&acc, now + 1).unwrap() {
                                    let _ = store
                                        .finish_op(&pending, OpState::Failed, "err", now + 2)
                                        .unwrap();
                                }
                            }
                            _ => {
                                // 保持 pending_removal = 1 供下一轮验证排除逻辑
                            }
                        }
                    }
                }
                // 67..74: 直接跨文件夹更新 folder_id + seen + flagged（覆盖触发器跨文件夹路径）
                67..=74 if !live_msgs.is_empty() => {
                    let idx = rng.range(live_msgs.len());
                    let (acc, old_folder, uid) = live_msgs[idx].clone();
                    let (new_folder, _) = folders[rng.range(folders.len())];
                    let old_fid = folder_ids[&(acc.as_str(), old_folder.as_str())];
                    let new_fid = folder_ids[&(acc.as_str(), new_folder)];
                    let new_seen = i64::from(rng.bool());
                    let new_flagged = i64::from(rng.bool());
                    let rw = Connection::open(&db_path).unwrap();
                    let updated = rw
                        .execute(
                            "UPDATE OR IGNORE messages
                             SET folder_id = ?1, seen = ?2, flagged = ?3
                             WHERE account = ?4 AND folder_id = ?5 AND uid = ?6",
                            params![new_fid, new_seen, new_flagged, acc, old_fid, uid],
                        )
                        .unwrap();
                    if updated > 0 {
                        live_msgs[idx].1 = new_folder.to_string();
                    }
                }
                // 75..80: 显式删除单行
                75..=80 if !live_msgs.is_empty() => {
                    let idx = rng.range(live_msgs.len());
                    let (acc, folder, uid) = live_msgs.swap_remove(idx);
                    let fid = folder_ids[&(acc.as_str(), folder.as_str())];
                    let rw = Connection::open(&db_path).unwrap();
                    rw.execute(
                        "DELETE FROM messages WHERE account = ?1 AND folder_id = ?2 AND uid = ?3",
                        params![acc, fid, uid],
                    )
                    .unwrap();
                }
                // 81..84: rebuild_folder（清空整文件夹）
                81..=84 => {
                    let acc = accounts[rng.range(accounts.len())];
                    let (fname, _) = folders[rng.range(folders.len())];
                    let fid = folder_ids[&(acc, fname)];
                    let _ = store.rebuild_folder(fid, (step as u32) + 100).unwrap();
                    live_msgs.retain(|(a, f, _)| !(a == acc && f == fname));
                }
                // 85..89: mute / unmute thread
                85..=89 if !live_msgs.is_empty() => {
                    let (acc, folder, uid) = live_msgs[rng.range(live_msgs.len())].clone();
                    if rng.bool() {
                        let _ = store.mute_thread(&acc, &folder, &uid, now).unwrap();
                    } else {
                        let _ = store.unmute_thread(&acc, &folder, &uid).unwrap();
                    }
                }
                // 90..99: draft create / update / delete
                _ => {
                    if live_drafts.is_empty() || rng.range(3) == 0 {
                        let acc = accounts[rng.range(accounts.len())];
                        let id = generate_draft_id();
                        let bodies = [
                            "",
                            "   \r\n\t   ",
                            "你好世界！\n第二行\t多空白   测试 🚀 emoji",
                            &"Long draft paragraph 段落测试 ".repeat(200),
                        ];
                        let patch = DraftPatch {
                            to: Some(vec!["alice@example.test".into()]),
                            subject: Some(format!("Draft #{step}")),
                            body: Some(bodies[rng.range(bodies.len())].to_string()),
                            body_html: Some("<p>HTML ignored by snippet_of</p>".into()),
                            ..Default::default()
                        };
                        if let maild::store::DraftWrite::Saved(saved) =
                            store.create_draft(&id, acc, &patch, now).unwrap()
                        {
                            live_drafts.push((saved.id, saved.account, saved.version));
                        }
                    } else if rng.range(4) == 0 {
                        let idx = rng.range(live_drafts.len());
                        let (id, _, ver) = live_drafts.swap_remove(idx);
                        let _ = store.delete_draft(&id, Some(ver)).unwrap();
                    } else {
                        let idx = rng.range(live_drafts.len());
                        let (id, _, ver) = live_drafts[idx].clone();
                        let patch = if rng.bool() {
                            DraftPatch {
                                body: Some(format!("Updated \n\t body #{step} 中文摘要")),
                                ..Default::default()
                            }
                        } else {
                            DraftPatch {
                                subject: Some(format!("Subject-only update #{step}")),
                                ..Default::default()
                            }
                        };
                        if let maild::store::DraftWrite::Saved(saved) =
                            store.update_draft(&id, ver, &patch, now).unwrap()
                        {
                            live_drafts[idx].2 = saved.version;
                        }
                    }
                }
            }

            if step % 65 == 64 {
                assert_full_v13_parity(&store, &db_path, &accounts);
            }
        }

        // 终态全量等价性检查
        assert_full_v13_parity(&store, &db_path, &accounts);

        // backup_database + restore_database 往返后再次全量等价性检查
        let backup_path = dir.path().join("fuzz-backup.sqlite3");
        let rollback_path = dir.path().join("fuzz-rollback.sqlite3");
        backup_database(&db_path, &backup_path).unwrap();
        drop(store);
        restore_database(&db_path, &backup_path, &rollback_path).unwrap();
        store = Store::open(db_path.to_str().unwrap()).unwrap();
        assert_full_v13_parity(&store, &db_path, &accounts);
    }
}

#[test]
fn v12_to_v13_migration_refuses_insufficient_disk_space_without_mutating_db() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("v12-low-disk.sqlite3");

    {
        let store = Store::open(db_path.to_str().unwrap()).unwrap();
        store
            .upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        store
            .insert_message(&MailMessage {
                account: "acc".into(),
                folder: "INBOX".into(),
                uid: "1".into(),
                sender: "Alice <alice@example.test>".into(),
                recipient: "me@example.test".into(),
                subject: "Hello".into(),
                body: "Body".into(),
                received_at: 100,
                sort_at: 100,
                seen: false,
                flagged: true,
                ..Default::default()
            })
            .unwrap();
        store
            .create_draft(
                &generate_draft_id(),
                "acc",
                &DraftPatch {
                    subject: Some("Draft".into()),
                    body: Some("第一行\n  第二行   草稿内容".into()),
                    ..Default::default()
                },
                100,
            )
            .unwrap();
    }
    {
        let conn = Connection::open(&db_path).unwrap();
        downgrade_v13_to_v12(&conn);
    }

    fn tiny_space(_dir: &Path) -> std::io::Result<u64> {
        Ok(1024)
    }

    let err = match Store::open_with_available_space_probe(db_path.to_str().unwrap(), tiny_space) {
        Ok(_) => panic!("v12 → v13 磁盘剩余空间不足时必须拒绝升级"),
        Err(err) => err,
    };
    assert!(
        matches!(
            err,
            StoreOpenError::InsufficientDiskSpace {
                available_bytes: 1024,
                required_bytes,
                ..
            } if required_bytes > 1024
        ),
        "unexpected error: {err:?}"
    );

    // 拒绝升级不得修改原 v12 库：user_version 仍为 12，且无任何 v13 对象或 drafts.snippet 列。
    let ro = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert_eq!(
        ro.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        12
    );
    let v13_objects: i64 = ro
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('folder_stats', 'message_contacts')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(v13_objects, 0);
    let snippet_col: i64 = ro
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('drafts') WHERE name = 'snippet'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(snippet_col, 0);
    assert_eq!(
        ro.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    drop(ro);

    // 恢复正常磁盘空间后可顺利升级至 v13 并精确回填 folder_stats 与 drafts.snippet。
    let upgraded = Store::open(db_path.to_str().unwrap()).unwrap();
    let (drafts, total) = upgraded.list_drafts(Some("acc"), 10, 0).unwrap();
    assert_eq!(total, 1);
    assert_eq!(drafts[0].snippet, "第一行 第二行 草稿内容");
    let folders = upgraded.list_folders_with_counts(Some("acc")).unwrap();
    let inbox = folders.iter().find(|(f, _, _)| f.name == "INBOX").unwrap();
    assert_eq!((inbox.1, inbox.2), (1, 1));
}

#[test]
fn v11_v12_v13_restore_and_upgrade_preserves_stats_drafts_and_lazy_contacts_cache() {
    let dir = tempfile::tempdir().unwrap();
    let seed_path = dir.path().join("seed.sqlite3");
    let live_path = dir.path().join("live.sqlite3");

    let draft_id = generate_draft_id();
    let draft_body = "  你好，\r\n这是多行草稿正文\t包含   多空格与 🚀 emoji。".to_string();
    let expected_draft_snippet = maild::drafts::snippet_of_body(&draft_body);

    {
        let store = Store::open(seed_path.to_str().unwrap()).unwrap();
        store
            .upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        store
            .upsert_folder("acc", "Sent", "Sent", Some(FolderRole::Sent))
            .unwrap();
        store
            .upsert_folder("acc", "Trash", "Trash", Some(FolderRole::Trash))
            .unwrap();

        for (uid, folder, sender, recipient, seen, flagged) in [
            ("1", "INBOX", r#""Doe, Alice" <Alice@Example.COM>"#, "me@acc.test", false, true),
            ("2", "INBOX", "Bob <bob@example.org>", "me@acc.test", true, false),
            ("3", "INBOX", "Hidden <hidden@example.org>", "me@acc.test", false, true),
            ("4", "Sent", "me@acc.test", "Carol <carol@vip.org>", true, false),
            ("5", "Trash", "Spammer <trash@evil.test>", "me@acc.test", false, false),
        ] {
            store
                .insert_message(&MailMessage {
                    account: "acc".into(),
                    folder: folder.into(),
                    uid: uid.into(),
                    sender: sender.into(),
                    recipient: recipient.into(),
                    subject: format!("msg {uid}"),
                    body: format!("body {uid}"),
                    received_at: 1_700_000_000 + uid.parse::<u64>().unwrap(),
                    sort_at: 1_700_000_000 + uid.parse::<u64>().unwrap(),
                    seen,
                    flagged,
                    ..Default::default()
                })
                .unwrap();
        }
        // 将 UID 3 标为 pending_removal = 1，验证升级后 folder_stats 严格排除它。
        store
            .queue_move_ops("acc", "INBOX", &["3".into()], "Trash", 1_700_000_500)
            .unwrap();
        store
            .create_draft(
                &draft_id,
                "acc",
                &DraftPatch {
                    to: Some(vec!["carol@vip.org".into()]),
                    subject: Some("Upgrade Draft".into()),
                    body: Some(draft_body.clone()),
                    body_html: Some(format!("<p>{}</p>", "x".repeat(40_000))),
                    ..Default::default()
                },
                1_700_000_600,
            )
            .unwrap();
    }

    let v13_backup = dir.path().join("backup-v13.sqlite3");
    let v12_backup = dir.path().join("backup-v12.sqlite3");
    let v11_backup = dir.path().join("backup-v11.sqlite3");
    backup_database(&seed_path, &v13_backup).unwrap();

    std::fs::copy(&v13_backup, &v12_backup).unwrap();
    {
        let conn = Connection::open(&v12_backup).unwrap();
        downgrade_v13_to_v12(&conn);
    }

    std::fs::copy(&v13_backup, &v11_backup).unwrap();
    {
        let conn = Connection::open(&v11_backup).unwrap();
        downgrade_v13_to_v11(&conn);
    }

    // 准备目标 live 库
    drop(Store::open(live_path.to_str().unwrap()).unwrap());

    for (label, backup, expect_empty_contacts_initially) in [
        ("v11", &v11_backup, true),
        ("v12", &v12_backup, true),
        ("v13", &v13_backup, false),
    ] {
        let rollback = dir.path().join(format!("rollback-{label}.sqlite3"));
        restore_database(&live_path, backup, &rollback)
            .unwrap_or_else(|e| panic!("{label} restore failed: {e}"));

        // 校验版本与未阻塞迁移（v11/v12 升级后 message_contacts 初始为空，待惰性回填）
        {
            let ro = Connection::open_with_flags(&live_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
            assert_eq!(
                ro.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                    .unwrap(),
                SCHEMA_VERSION
            );
            let cached_count: i64 = ro
                .query_row("SELECT COUNT(*) FROM message_contacts", [], |r| r.get(0))
                .unwrap();
            if expect_empty_contacts_initially {
                assert_eq!(
                    cached_count, 0,
                    "{label} upgrade must not block migration backfilling message_contacts"
                );
            } else {
                assert_eq!(cached_count, 5);
            }
        }

        let reopened = Store::open(live_path.to_str().unwrap()).unwrap();
        // 1. folder_stats 精确排除 pending_removal = 1
        let folders = reopened.list_folders_with_counts(Some("acc")).unwrap();
        let inbox = folders.iter().find(|(f, _, _)| f.name == "INBOX").unwrap();
        assert_eq!((inbox.1, inbox.2), (2, 1), "{label} inbox counts mismatch");

        // 2. drafts.snippet 回填与 Rust snippet_of 100% 一致
        let (drafts, total) = reopened.list_drafts(Some("acc"), 10, 0).unwrap();
        assert_eq!(total, 1);
        assert_eq!(drafts[0].snippet, expected_draft_snippet);

        // 3. 首次 search_contacts 即使未缓存也与原始 addrparse 100% 一致，并惰性回填缓存
        let own = vec!["me@acc.test".to_string()];
        let first = reopened.search_contacts("acc", "", &own, 10).unwrap();
        let addrs: Vec<&str> = first.iter().map(|c| c.address.as_str()).collect();
        assert_eq!(
            addrs,
            vec!["carol@vip.org", "bob@example.org", "Alice@example.com", "me@acc.test"],
            "{label} first search_contacts mismatch"
        );
        // 惰性回填后可见非垃圾邮件已入缓存，第二次查询 100% 命中缓存且结果完全一致
        let second = reopened.search_contacts("acc", "", &own, 10).unwrap();
        assert_eq!(second, first, "{label} cached search_contacts must match first pass");

        assert_full_v13_parity(&reopened, &live_path, &["acc"]);
    }
}

#[test]
fn v12_rejects_reserved_v13_objects_v13_rejects_tampered_triggers_and_v14_fails_closed() {
    // 1. v12 提前包含任一 v13 保留对象必须 fail-closed 且不提升版本
    for (name, create_sql) in [
        ("folder_stats", "CREATE TABLE folder_stats (junk TEXT);"),
        ("message_contacts", "CREATE TABLE message_contacts (junk TEXT);"),
        (
            "messages_folder_stats_insert",
            "CREATE TRIGGER messages_folder_stats_insert AFTER INSERT ON messages BEGIN SELECT 1; END;",
        ),
        (
            "messages_folder_stats_delete",
            "CREATE TRIGGER messages_folder_stats_delete AFTER DELETE ON messages BEGIN SELECT 1; END;",
        ),
        (
            "messages_folder_stats_update",
            "CREATE TRIGGER messages_folder_stats_update AFTER UPDATE ON messages BEGIN SELECT 1; END;",
        ),
        (
            "messages_contacts_delete",
            "CREATE TRIGGER messages_contacts_delete AFTER DELETE ON messages BEGIN SELECT 1; END;",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("reserved-{name}.sqlite3"));
        drop(Store::open(path.to_str().unwrap()).unwrap());
        {
            let conn = Connection::open(&path).unwrap();
            downgrade_v13_to_v12(&conn);
            conn.execute_batch(create_sql).unwrap();
        }
        assert!(
            matches!(
                Store::open(path.to_str().unwrap()),
                Err(StoreOpenError::InvalidSchema(_))
            ),
            "v12 with reserved object {name} must fail closed"
        );
        let ver: i64 = Connection::open(&path)
            .unwrap()
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 12, "failed migration must not bump user_version");
    }

    // 2. 删除或篡改任一 v13 触发器必须在打开时 fail-closed
    for trigger in [
        "messages_folder_stats_insert",
        "messages_folder_stats_delete",
        "messages_folder_stats_update",
        "messages_contacts_delete",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("drop-{trigger}.sqlite3"));
        drop(Store::open(path.to_str().unwrap()).unwrap());
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!("DROP TRIGGER {trigger};")).unwrap();
        }
        assert!(
            matches!(
                Store::open(path.to_str().unwrap()),
                Err(StoreOpenError::InvalidSchema(_))
            ),
            "v13 missing trigger {trigger} must fail closed"
        );
    }

    // 3. 未来版本 v14 fail-closed（不切 journal_mode，不执行 DDL）
    let dir = tempfile::tempdir().unwrap();
    let v14_path = dir.path().join("future-v14.sqlite3");
    let initial_journal_mode: String = {
        let conn = Connection::open(&v14_path).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 14;
             CREATE TABLE future_only (k TEXT PRIMARY KEY);",
        )
        .unwrap();
        conn.pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap()
    };
    let err = match Store::open(v14_path.to_str().unwrap()) {
        Ok(_) => panic!("v14 future schema must fail closed"),
        Err(e) => e,
    };
    assert!(matches!(
        err,
        StoreOpenError::UnsupportedSchemaVersion {
            found: 14,
            supported: 13
        }
    ));
    let conn = Connection::open(&v14_path).unwrap();
    assert_eq!(
        conn.pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
            .unwrap(),
        initial_journal_mode,
        "future schema refusal must not switch journal_mode"
    );
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        14
    );
}

#[test]
fn folder_stats_trigger_ignores_non_counter_updates_recompute_recovers_and_shrink_flushes_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("trigger-isolation.sqlite3");
    let store = Store::open(db_path.to_str().unwrap()).unwrap();
    let inbox = store
        .upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
        .unwrap();
    store
        .insert_message(&MailMessage {
            account: "acc".into(),
            folder: "INBOX".into(),
            uid: "1".into(),
            sender: "a@example.test".into(),
            recipient: "me@example.test".into(),
            subject: "hi".into(),
            body: "body".into(),
            message_id: "m1@example.test".into(),
            received_at: 100,
            sort_at: 100,
            seen: false,
            flagged: false,
            ..Default::default()
        })
        .unwrap();

    // 1. 更新 thread_id / answered / deleted / flags_local_at 与无变化 seen=0 不得触发 folder_stats 写入：
    //    `total_changes()` 增量严格等于 1（仅 messages 自身 1 行，0 次触发器写）。
    {
        let rw = Connection::open(&db_path).unwrap();
        for sql in [
            "UPDATE messages SET thread_id = 999 WHERE uid = '1'",
            "UPDATE messages SET answered = 1, deleted = 1, flags_local_at = 200 WHERE uid = '1'",
            "UPDATE messages SET seen = 0, flagged = 0 WHERE uid = '1'",
        ] {
            let before = rw.total_changes();
            rw.execute(sql, []).unwrap();
            let delta = rw.total_changes() - before;
            assert_eq!(
                delta, 1,
                "SQL `{sql}` should not fire folder_stats trigger (expected 1 change, got {delta})"
            );
        }
        // 真正改变 seen（0 -> 1）时触发器写入 folder_stats（2 条语句：旧扣减 + 新 upsert = +2 变更 -> 共 3）
        let before = rw.total_changes();
        rw.execute("UPDATE messages SET seen = 1 WHERE uid = '1'", [])
            .unwrap();
        let delta = rw.total_changes() - before;
        assert!(delta > 1, "changing seen must fire folder_stats update trigger");
    }
    assert_eq!(store.folder_counts(inbox).unwrap(), (1, 0));

    // 2. `recompute_folder_stats` 从人为损坏中精确恢复
    {
        let rw = Connection::open(&db_path).unwrap();
        rw.execute(
            "UPDATE folder_stats SET visible_count = 999, unread_count = 777 WHERE folder_id = ?1",
            params![inbox],
        )
        .unwrap();
    }
    assert_eq!(store.folder_counts(inbox).unwrap(), (999, 777));
    store.recompute_folder_stats().unwrap();
    assert_eq!(store.folder_counts(inbox).unwrap(), (1, 0));

    // 3. `shrink_memory` 清空写连接预编译语句缓存并截断 WAL 为 0 B，且后续读写保持完全正常
    store.shrink_memory();
    let metrics = store.storage_metrics();
    assert_eq!(metrics.wal_bytes, 0, "WAL must truncate to 0 B after shrink_memory");
    assert_eq!(store.folder_counts(inbox).unwrap(), (1, 0));
    assert!(store
        .insert_message(&MailMessage {
            account: "acc".into(),
            folder: "INBOX".into(),
            uid: "2".into(),
            sender: "b@example.test".into(),
            recipient: "me@example.test".into(),
            subject: "after shrink".into(),
            body: "body".into(),
            received_at: 200,
            sort_at: 200,
            seen: false,
            ..Default::default()
        })
        .unwrap());
    assert_eq!(store.folder_counts(inbox).unwrap(), (2, 1));
}
