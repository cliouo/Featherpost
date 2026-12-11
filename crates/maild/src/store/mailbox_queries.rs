use super::*;
use crate::events::{SummaryCursor, SummaryPage};

#[derive(Default)]
pub struct SummaryFilter {
    pub account: Option<String>,
    /// 多账户单次查询过滤（替代客户端 N-账户 fan-out 合并；空 Vec 表示空集合，不退化为全库查询）。
    pub accounts: Option<Vec<String>>,
    pub folder: Option<String>,
    pub role: Option<String>,
    pub seen: Option<bool>,
    pub flagged: Option<bool>,
    pub has_attachments: Option<bool>,
    /// 排除 `role IN ('trash', 'spam')` 文件夹内的邮件（供全局「已星标」「带附件」等快速视图使用）。
    pub exclude_trash_spam: bool,
}

/// 规范化多账户过滤集合：去重且过滤空串。
/// 返回 `Ok(None)` 表示未按账户过滤；`Ok(Some(vec))` 中空 `Vec` 表示显式空集合。
fn normalize_accounts<'a>(
    account: Option<&'a str>,
    accounts: Option<&'a [String]>,
) -> Option<Vec<&'a str>> {
    if let Some(list) = accounts {
        let mut dedup = Vec::with_capacity(list.len());
        for acc in list {
            if !acc.is_empty() && !dedup.contains(&acc.as_str()) {
                dedup.push(acc.as_str());
            }
        }
        return Some(dedup);
    }
    account.map(|acc| vec![acc])
}

fn resolve_excluded_trash_spam_ids(
    conn: &Connection,
    accounts: Option<&[&str]>,
) -> rusqlite::Result<FolderFilter> {
    let ids: Vec<i64> = match accounts {
        None => conn
            .prepare_cached("SELECT id FROM folders WHERE role IN ('trash', 'spam')")?
            .query_map([], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<_>>()?,
        Some([]) => return Ok(FolderFilter::Empty),
        Some([single]) => conn
            .prepare_cached(
                "SELECT id FROM folders WHERE account = ?1 AND role IN ('trash', 'spam')",
            )?
            .query_map(params![*single], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<_>>()?,
        Some(list) => {
            let mut values: Vec<rusqlite::types::Value> = Vec::with_capacity(list.len());
            let mut placeholders = Vec::with_capacity(list.len());
            for acc in list {
                values.push((*acc).to_owned().into());
                placeholders.push(format!("?{}", values.len()));
            }
            let sql = format!(
                "SELECT id FROM folders WHERE account IN ({}) AND role IN ('trash', 'spam')",
                placeholders.join(", ")
            );
            conn.prepare(&sql)?
                .query_map(rusqlite::params_from_iter(values.iter()), |row| {
                    row.get::<_, i64>(0)
                })?
                .collect::<rusqlite::Result<_>>()?
        }
    };
    Ok(if ids.is_empty() {
        FolderFilter::Any
    } else {
        FolderFilter::Exclude(ids)
    })
}

fn resolve_folder_ids_for_accounts(
    conn: &Connection,
    accounts: Option<&[&str]>,
    folder: Option<&str>,
    role: Option<&str>,
    exclude_trash_spam: bool,
) -> rusqlite::Result<FolderFilter> {
    if folder.is_none() && role.is_none() {
        return if exclude_trash_spam {
            resolve_excluded_trash_spam_ids(conn, accounts)
        } else {
            Ok(FolderFilter::Any)
        };
    }
    if exclude_trash_spam && matches!(role, Some("trash" | "spam")) {
        return Ok(FolderFilter::Empty);
    }
    if !exclude_trash_spam {
        match accounts {
            None => return resolve_folder_ids(conn, None, folder, role),
            Some([]) => return Ok(FolderFilter::Empty),
            Some([single]) => return resolve_folder_ids(conn, Some(single), folder, role),
            Some(_) => {}
        }
    }
    if matches!(accounts, Some([])) {
        return Ok(FolderFilter::Empty);
    }
    let mut clauses = Vec::new();
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    match accounts {
        None | Some([]) => {}
        Some([single]) => {
            values.push((*single).to_owned().into());
            clauses.push(format!("account = ?{}", values.len()));
        }
        Some(list) => {
            let mut placeholders = Vec::with_capacity(list.len());
            for acc in list {
                values.push((*acc).to_owned().into());
                placeholders.push(format!("?{}", values.len()));
            }
            clauses.push(format!("account IN ({})", placeholders.join(", ")));
        }
    }
    if let Some(name) = folder {
        values.push(name.to_owned().into());
        clauses.push(format!("name = ?{}", values.len()));
    }
    if let Some(r) = role {
        values.push(r.to_owned().into());
        clauses.push(format!("role = ?{}", values.len()));
    }
    if exclude_trash_spam {
        clauses.push("role NOT IN ('trash', 'spam')".to_string());
    }
    let sql = format!("SELECT id FROM folders WHERE {}", clauses.join(" AND "));
    let ids: Vec<i64> = conn
        .prepare(&sql)?
        .query_map(rusqlite::params_from_iter(values.iter()), |row| {
            row.get::<_, i64>(0)
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(match ids.len() {
        0 => FolderFilter::Empty,
        1 => FolderFilter::One(ids[0]),
        _ => FolderFilter::Many(ids),
    })
}

struct PreparedSummaryFilter {
    clauses: Vec<String>,
    values: Vec<rusqlite::types::Value>,
    cacheable: bool,
}

fn prepare_summary_base_filter(
    conn: &Connection,
    query: &SummaryFilter,
) -> rusqlite::Result<Option<PreparedSummaryFilter>> {
    let accounts = normalize_accounts(query.account.as_deref(), query.accounts.as_deref());
    if matches!(accounts.as_deref(), Some([])) {
        return Ok(None);
    }
    let folder_filter = resolve_folder_ids_for_accounts(
        conn,
        accounts.as_deref(),
        query.folder.as_deref(),
        query.role.as_deref(),
        query.exclude_trash_spam,
    )?;
    if matches!(folder_filter, FolderFilter::Empty) {
        return Ok(None);
    }
    let mut clauses: Vec<String> = vec![VISIBLE.to_string()];
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    let prefer_sparse_partial_index = (query.flagged == Some(true)
        || query.has_attachments == Some(true))
        && matches!(folder_filter, FolderFilter::Any | FolderFilter::Exclude(_));
    push_accounts_filter_clauses(
        accounts.as_deref(),
        prefer_sparse_partial_index,
        &mut clauses,
        &mut values,
    );
    push_folder_filter_clauses(&folder_filter, &mut clauses, &mut values);
    // 布尔列一律使用 SQL 字面量 `1`/`0`（而非 `?N` 绑定），以便 SQLite 匹配部分覆盖索引。
    for (column, value) in [
        ("seen", query.seen),
        ("flagged", query.flagged),
        ("has_attachments", query.has_attachments),
    ] {
        if let Some(value) = value {
            clauses.push(format!("m.{column} = {}", i32::from(value)));
        }
    }
    let cacheable = !matches!(folder_filter, FolderFilter::Many(_))
        && !matches!(&folder_filter, FolderFilter::Exclude(ids) if ids.len() > 1)
        && !matches!(accounts.as_deref(), Some(list) if list.len() > 1);
    Ok(Some(PreparedSummaryFilter {
        clauses,
        values,
        cacheable,
    }))
}

fn push_accounts_filter_clauses(
    accounts: Option<&[&str]>,
    prefer_sparse_partial_index: bool,
    clauses: &mut Vec<String>,
    values: &mut Vec<rusqlite::types::Value>,
) {
    // SQLite 规划器对 `account = ?` 等值查全量索引 (`idx_messages_account_folder_sort`) 有静态偏好，
    // 即使 `sqlite_stat1` 显示 `idx_messages_flagged_sort` / `idx_messages_attachments_sort` 只有极少行。
    // 在无特定文件夹约束的稀疏快速视图（`flagged = 1` / `has_attachments = 1`）中，使用 SQLite 官方
    // 一元 `+` 恒等运算符（保持 TEXT 类型与精确比较语义）引导规划器命中稀疏部分覆盖索引。
    let col = if prefer_sparse_partial_index {
        "+m.account"
    } else {
        "m.account"
    };
    match accounts {
        None | Some([]) => {}
        Some([single]) => {
            values.push((*single).to_owned().into());
            clauses.push(format!("{col} = ?{}", values.len()));
        }
        Some(list) => {
            let mut placeholders = Vec::with_capacity(list.len());
            for acc in list {
                values.push((*acc).to_owned().into());
                placeholders.push(format!("?{}", values.len()));
            }
            clauses.push(format!("{col} IN ({})", placeholders.join(", ")));
        }
    }
}

fn decode_summary_with_id(row: &rusqlite::Row<'_>) -> rusqlite::Result<(MessageSummary, i64)> {
    let summary = decode_summary_row(row)?;
    let id: i64 = row.get(18)?;
    Ok((summary, id))
}

fn build_summary_page(
    mut rows: Vec<(MessageSummary, i64)>,
    total: i64,
    limit: usize,
    reverse: bool,
) -> SummaryPage {
    let has_more = rows.len() > limit;
    if has_more {
        rows.truncate(limit);
    }
    if reverse {
        rows.reverse();
    }
    let prev_cursor = rows.first().map(|(msg, id)| SummaryCursor {
        sort_at: msg.sort_at,
        id: *id,
    });
    let next_cursor = rows.last().map(|(msg, id)| SummaryCursor {
        sort_at: msg.sort_at,
        id: *id,
    });
    let messages = rows.into_iter().map(|(msg, _)| msg).collect();
    SummaryPage {
        messages,
        total,
        next_cursor,
        prev_cursor,
        has_more,
    }
}

fn push_keyset_cursor_clause(
    before: Option<SummaryCursor>,
    after: Option<SummaryCursor>,
    clauses: &mut Vec<String>,
    values: &mut Vec<rusqlite::types::Value>,
) -> (&'static str, bool) {
    if let Some(cursor) = before {
        let sort_idx = values.len() + 1;
        let id_idx = values.len() + 2;
        values.push(i64::try_from(cursor.sort_at).unwrap_or(i64::MAX).into());
        values.push(cursor.id.into());
        clauses.push(format!("(m.sort_at, m.id) < (?{sort_idx}, ?{id_idx})"));
        (MESSAGE_ORDER, false)
    } else if let Some(cursor) = after {
        let sort_idx = values.len() + 1;
        let id_idx = values.len() + 2;
        values.push(i64::try_from(cursor.sort_at).unwrap_or(i64::MAX).into());
        values.push(cursor.id.into());
        clauses.push(format!("(m.sort_at, m.id) > (?{sort_idx}, ?{id_idx})"));
        ("ORDER BY m.sort_at ASC, m.id ASC", true)
    } else {
        (MESSAGE_ORDER, false)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MenuInboxMessageRow {
    pub account: String,
    pub folder: String,
    pub uid: String,
    pub sender: String,
    pub subject: String,
    pub sort_at: u64,
    pub archive_folder: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MenuInboxQueryResult {
    pub unread_count: u64,
    pub messages: Vec<MenuInboxMessageRow>,
}

fn resolve_present_inbox_folders(
    conn: &Connection,
    accounts: &[&str],
) -> rusqlite::Result<Vec<(i64, String, String)>> {
    match accounts {
        [] => Ok(Vec::new()),
        [single] => conn
            .prepare_cached(
                "SELECT id, account, name FROM folders
                 WHERE account = ?1 AND role = 'inbox' AND present = 1
                 ORDER BY id ASC",
            )?
            .query_map(params![*single], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect(),
        list => {
            let mut values: Vec<rusqlite::types::Value> = Vec::with_capacity(list.len());
            let mut placeholders = Vec::with_capacity(list.len());
            for acc in list {
                values.push((*acc).to_owned().into());
                placeholders.push(format!("?{}", values.len()));
            }
            let sql = format!(
                "SELECT id, account, name FROM folders
                 WHERE account IN ({}) AND role = 'inbox' AND present = 1
                 ORDER BY id ASC",
                placeholders.join(", ")
            );
            conn.prepare(&sql)?
                .query_map(rusqlite::params_from_iter(values.iter()), |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?
                .collect()
        }
    }
}

fn resolve_present_archive_folders(
    conn: &Connection,
    accounts: &[&str],
) -> rusqlite::Result<HashMap<String, Vec<String>>> {
    let rows: Vec<(String, String)> = match accounts {
        [] => Vec::new(),
        [single] => conn
            .prepare_cached(
                "SELECT account, name FROM folders
                 WHERE account = ?1 AND role = 'archive' AND present = 1
                 ORDER BY id ASC",
            )?
            .query_map(params![*single], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?,
        list => {
            let mut values: Vec<rusqlite::types::Value> = Vec::with_capacity(list.len());
            let mut placeholders = Vec::with_capacity(list.len());
            for acc in list {
                values.push((*acc).to_owned().into());
                placeholders.push(format!("?{}", values.len()));
            }
            let sql = format!(
                "SELECT account, name FROM folders
                 WHERE account IN ({}) AND role = 'archive' AND present = 1
                 ORDER BY id ASC",
                placeholders.join(", ")
            );
            conn.prepare(&sql)?
                .query_map(rusqlite::params_from_iter(values.iter()), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<_>>()?
        }
    };
    let mut by_account: HashMap<String, Vec<String>> = HashMap::new();
    for (account, name) in rows {
        by_account.entry(account).or_default().push(name);
    }
    Ok(by_account)
}

fn build_menu_inbox_count_sql(folder_ids: &[i64]) -> (String, Vec<rusqlite::types::Value>) {
    match folder_ids {
        [single] => (
            "SELECT COUNT(*) FROM messages m \
             WHERE m.pending_removal = 0 AND m.folder_id = ?1 AND m.seen = 0"
                .to_string(),
            vec![(*single).into()],
        ),
        many => {
            let mut values = Vec::with_capacity(many.len());
            let mut placeholders = Vec::with_capacity(many.len());
            for id in many {
                values.push((*id).into());
                placeholders.push(format!("?{}", values.len()));
            }
            (
                format!(
                    "SELECT COUNT(*) FROM messages m \
                     WHERE m.pending_removal = 0 AND m.folder_id IN ({}) AND m.seen = 0",
                    placeholders.join(", ")
                ),
                values,
            )
        }
    }
}

impl Store {
    /// 菜单栏伴侣单事务只读查询：在单个 WAL 快照内同时读取指定活跃账户集合的收件箱未读总数、
    /// 最近未读邮件（按 `(sort_at DESC, id DESC)`，至多 `limit` 条）以及各账户可用的归档文件夹。
    ///
    /// - 仅统计 `folders.role = 'inbox' AND folders.present = 1` 且 `m.pending_removal = 0 AND m.seen = 0`；
    /// - 空 `accounts` 返回 0 与空列表，绝不退化为全库查询；
    /// - `COUNT(*)` 命中 v11 部分覆盖索引 `idx_messages_folder_sort`（零回表、零 TEMP B-TREE）。
    pub fn menu_inbox_unread_and_recent(
        &self,
        accounts: &[String],
        limit: usize,
    ) -> rusqlite::Result<MenuInboxQueryResult> {
        let Some(norm_accounts) = normalize_accounts(None, Some(accounts)) else {
            return Ok(MenuInboxQueryResult::default());
        };
        if norm_accounts.is_empty() {
            return Ok(MenuInboxQueryResult::default());
        }
        self.with_read_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let inbox_folders = resolve_present_inbox_folders(&tx, &norm_accounts)?;
            if inbox_folders.is_empty() {
                tx.finish()?;
                return Ok(MenuInboxQueryResult::default());
            }
            let mut inbox_ids = Vec::with_capacity(inbox_folders.len());
            let mut inbox_names: HashMap<i64, String> = HashMap::with_capacity(inbox_folders.len());
            for (id, _, name) in &inbox_folders {
                inbox_ids.push(*id);
                inbox_names.insert(*id, name.clone());
            }

            let (count_sql, count_values) = build_menu_inbox_count_sql(&inbox_ids);
            let count: i64 = if inbox_ids.len() == 1 {
                tx.prepare_cached(&count_sql)?
                    .query_row(rusqlite::params_from_iter(count_values.iter()), |row| {
                        row.get(0)
                    })?
            } else {
                tx.query_row(
                    &count_sql,
                    rusqlite::params_from_iter(count_values.iter()),
                    |row| row.get(0),
                )?
            };
            let unread_count = u64::try_from(count).unwrap_or(0);
            if unread_count == 0 || limit == 0 {
                tx.finish()?;
                return Ok(MenuInboxQueryResult {
                    unread_count,
                    messages: Vec::new(),
                });
            }

            let archive_by_account = resolve_present_archive_folders(&tx, &norm_accounts)?;

            let raw_rows: Vec<(String, i64, String, String, String, u64)> =
                if inbox_ids.len() == 1 {
                    tx.prepare_cached(
                        "SELECT m.account, m.folder_id, m.uid, m.sender, m.subject, m.sort_at
                         FROM messages m
                         WHERE m.pending_removal = 0 AND m.folder_id = ?1 AND m.seen = 0
                         ORDER BY m.sort_at DESC, m.id DESC
                         LIMIT ?2",
                    )?
                    .query_map(params![inbox_ids[0], limit as i64], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, String>(4)?,
                            row.get::<_, i64>(5)? as u64,
                        ))
                    })?
                    .collect::<rusqlite::Result<_>>()?
                } else {
                    let mut values: Vec<rusqlite::types::Value> =
                        Vec::with_capacity(inbox_ids.len() + 1);
                    let mut placeholders = Vec::with_capacity(inbox_ids.len());
                    for id in &inbox_ids {
                        values.push((*id).into());
                        placeholders.push(format!("?{}", values.len()));
                    }
                    let limit_idx = values.len() + 1;
                    values.push((limit as i64).into());
                    let sql = format!(
                        "SELECT m.account, m.folder_id, m.uid, m.sender, m.subject, m.sort_at
                         FROM messages m
                         WHERE m.pending_removal = 0 AND m.folder_id IN ({}) AND m.seen = 0
                         ORDER BY m.sort_at DESC, m.id DESC
                         LIMIT ?{limit_idx}",
                        placeholders.join(", ")
                    );
                    tx.prepare(&sql)?
                        .query_map(rusqlite::params_from_iter(values.iter()), |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, i64>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, String>(3)?,
                                row.get::<_, String>(4)?,
                                row.get::<_, i64>(5)? as u64,
                            ))
                        })?
                        .collect::<rusqlite::Result<_>>()?
                };
            tx.finish()?;

            let messages = raw_rows
                .into_iter()
                .map(|(account, folder_id, uid, sender, subject, sort_at)| {
                    let folder = inbox_names.get(&folder_id).cloned().unwrap_or_default();
                    let archive_folder = archive_by_account.get(&account).and_then(|candidates| {
                        candidates
                            .iter()
                            .find(|candidate| candidate.as_str() != folder.as_str())
                            .cloned()
                    });
                    MenuInboxMessageRow {
                        account,
                        folder,
                        uid,
                        sender,
                        subject,
                        sort_at,
                        archive_folder,
                    }
                })
                .collect();

            Ok(MenuInboxQueryResult {
                unread_count,
                messages,
            })
        })
    }

    /// 返回 `menu_inbox_unread_and_recent` 中 `COUNT(*)` 的 `EXPLAIN QUERY PLAN` 明细（测试断言覆盖索引）。
    pub fn explain_menu_inbox_count_plan(
        &self,
        accounts: &[String],
    ) -> rusqlite::Result<Vec<String>> {
        let Some(norm_accounts) = normalize_accounts(None, Some(accounts)) else {
            return Ok(Vec::new());
        };
        if norm_accounts.is_empty() {
            return Ok(Vec::new());
        }
        self.with_read_conn(|conn| {
            let inbox_folders = resolve_present_inbox_folders(conn, &norm_accounts)?;
            if inbox_folders.is_empty() {
                return Ok(Vec::new());
            }
            let inbox_ids: Vec<i64> = inbox_folders.into_iter().map(|(id, _, _)| id).collect();
            let (count_sql, count_values) = build_menu_inbox_count_sql(&inbox_ids);
            let sql = format!("EXPLAIN QUERY PLAN {count_sql}");
            conn.prepare(&sql)?
                .query_map(rusqlite::params_from_iter(count_values.iter()), |row| {
                    row.get::<_, String>(3)
                })?
                .collect()
        })
    }

    /// 点查一条 `(account, folder, uid)` 是否仍是可见的收件箱未读邮件，并返回其 `sender`。
    /// 供 `MenuSummaryHub` 验证不在最近 8 封列表中的 5 分钟内 OTP 指针。
    pub fn lookup_unread_inbox_sender(
        &self,
        account: &str,
        folder: &str,
        uid: &str,
    ) -> rusqlite::Result<Option<String>> {
        let folder = normalized_folder(folder);
        self.with_read_conn(|conn| {
            let Some(folder_id) = conn
                .prepare_cached(
                    "SELECT id FROM folders
                     WHERE account = ?1 AND name = ?2 AND role = 'inbox' AND present = 1",
                )?
                .query_row(params![account, folder], |row| row.get::<_, i64>(0))
                .optional()?
            else {
                return Ok(None);
            };
            conn.prepare_cached(
                "SELECT sender FROM messages
                 WHERE account = ?1 AND folder_id = ?2 AND uid = ?3
                   AND pending_removal = 0 AND seen = 0",
            )?
            .query_row(params![account, folder_id, uid], |row| {
                row.get::<_, String>(0)
            })
            .optional()
        })
    }

    pub fn summary_page(
        &self,
        query: &SummaryFilter,
        limit: usize,
        offset: usize,
    ) -> rusqlite::Result<(Vec<MessageSummary>, i64)> {
        let page = self.summary_page_with_cursors(query, limit, offset, None, None)?;
        Ok((page.messages, page.total))
    }

    /// Keyset 游标分页查询（无 `OFFSET` 扫描），支持 `before`（更早）与 `after`（更新）两个方向。
    pub fn summary_page_keyset(
        &self,
        query: &SummaryFilter,
        limit: usize,
        before: Option<SummaryCursor>,
        after: Option<SummaryCursor>,
    ) -> rusqlite::Result<SummaryPage> {
        self.summary_page_with_cursors(query, limit, 0, before, after)
    }

    /// 返回 `summary_page_with_cursors` 计数查询的 SQLite `EXPLAIN QUERY PLAN` 明细（供回归测试断言覆盖索引）。
    pub fn explain_summary_count_plan(&self, query: &SummaryFilter) -> rusqlite::Result<Vec<String>> {
        self.with_read_conn(|conn| {
            let Some(prepared) = prepare_summary_base_filter(conn, query)? else {
                return Ok(Vec::new());
            };
            let base_where = format!("WHERE {}", prepared.clauses.join(" AND "));
            let sql = format!("EXPLAIN QUERY PLAN SELECT COUNT(*) FROM messages m {base_where}");
            let mut stmt = conn.prepare(&sql)?;
            let plan = stmt
                .query_map(rusqlite::params_from_iter(prepared.values.iter()), |row| {
                    row.get::<_, String>(3)
                })?
                .collect::<rusqlite::Result<_>>()?;
            Ok(plan)
        })
    }

    /// 返回 `summary_page_keyset` 主查询的 SQLite `EXPLAIN QUERY PLAN` 明细（供回归测试断言覆盖索引）。
    pub fn explain_summary_keyset_plan(
        &self,
        query: &SummaryFilter,
        limit: usize,
        before: Option<SummaryCursor>,
        after: Option<SummaryCursor>,
    ) -> rusqlite::Result<Vec<String>> {
        self.with_read_conn(|conn| {
            let Some(prepared) = prepare_summary_base_filter(conn, query)? else {
                return Ok(Vec::new());
            };
            let mut clauses = prepared.clauses;
            let mut values = prepared.values;
            let (order_clause, _) =
                push_keyset_cursor_clause(before, after, &mut clauses, &mut values);
            let where_clause = format!("WHERE {}", clauses.join(" AND "));
            let limit_idx = values.len() + 1;
            values.push((limit.saturating_add(1) as i64).into());
            let sql = format!(
                "EXPLAIN QUERY PLAN SELECT {SUMMARY_COLUMNS}, m.id {MESSAGE_FROM} {where_clause} {order_clause} LIMIT ?{limit_idx}"
            );
            let mut stmt = conn.prepare(&sql)?;
            let plan = stmt
                .query_map(rusqlite::params_from_iter(values.iter()), |row| {
                    row.get::<_, String>(3)
                })?
                .collect::<rusqlite::Result<_>>()?;
            Ok(plan)
        })
    }

    pub fn summary_page_with_cursors(
        &self,
        query: &SummaryFilter,
        limit: usize,
        offset: usize,
        before: Option<SummaryCursor>,
        after: Option<SummaryCursor>,
    ) -> rusqlite::Result<SummaryPage> {
        self.with_read_conn(|conn| {
            let Some(prepared) = prepare_summary_base_filter(conn, query)? else {
                return Ok(SummaryPage::default());
            };
            let base_clauses = prepared.clauses;
            let base_values = prepared.values;
            let cacheable = prepared.cacheable;
            let base_where = format!("WHERE {}", base_clauses.join(" AND "));
            // `COUNT(*)` 不做 `LEFT JOIN folders`，直接命中 `WHERE pending_removal = 0` 部分覆盖索引。
            let count_sql = format!("SELECT COUNT(*) FROM messages m {base_where}");
            let total: i64 = if cacheable {
                conn.prepare_cached(&count_sql)?
                    .query_row(rusqlite::params_from_iter(base_values.iter()), |r| r.get(0))?
            } else {
                conn.query_row(
                    &count_sql,
                    rusqlite::params_from_iter(base_values.iter()),
                    |r| r.get(0),
                )?
            };
            if total == 0 || limit == 0 {
                return Ok(SummaryPage {
                    messages: Vec::new(),
                    total,
                    next_cursor: None,
                    prev_cursor: None,
                    has_more: false,
                });
            }
            let mut page_clauses = base_clauses;
            let mut page_values = base_values;
            let (order_clause, reverse) =
                push_keyset_cursor_clause(before, after, &mut page_clauses, &mut page_values);
            let page_where = format!("WHERE {}", page_clauses.join(" AND "));
            let use_keyset = before.is_some() || after.is_some();
            let limit_plus_one = limit.saturating_add(1) as i64;
            let sql = if use_keyset {
                let limit_idx = page_values.len() + 1;
                page_values.push(limit_plus_one.into());
                format!(
                    "SELECT {SUMMARY_COLUMNS}, m.id {MESSAGE_FROM} {page_where} {order_clause} LIMIT ?{limit_idx}"
                )
            } else {
                let limit_idx = page_values.len() + 1;
                let offset_idx = page_values.len() + 2;
                page_values.push(limit_plus_one.into());
                page_values.push((offset as i64).into());
                format!(
                    "SELECT {SUMMARY_COLUMNS}, m.id {MESSAGE_FROM} {page_where} {order_clause} LIMIT ?{limit_idx} OFFSET ?{offset_idx}"
                )
            };
            let rows: Vec<(MessageSummary, i64)> = if cacheable {
                conn.prepare_cached(&sql)?
                    .query_map(
                        rusqlite::params_from_iter(page_values.iter()),
                        decode_summary_with_id,
                    )?
                    .collect::<rusqlite::Result<_>>()?
            } else {
                conn.prepare(&sql)?
                    .query_map(
                        rusqlite::params_from_iter(page_values.iter()),
                        decode_summary_with_id,
                    )?
                    .collect::<rusqlite::Result<_>>()?
            };
            Ok(build_summary_page(rows, total, limit, reverse))
        })
    }

    /// 本地检索（支持单账户、多账户 `accounts` 与可选 keyset 游标 `before`/`after`）。
    pub fn search_messages_page(
        &self,
        query: &SearchQuery,
        accounts: Option<&[String]>,
        before: Option<SummaryCursor>,
        after: Option<SummaryCursor>,
    ) -> rusqlite::Result<SummaryPage> {
        self.with_read_conn(|conn| {
            let norm_accounts = normalize_accounts(query.account.as_deref(), accounts);
            if matches!(norm_accounts.as_deref(), Some([])) {
                return Ok(SummaryPage::default());
            }
            let folder_name = query.folder.as_deref().map(normalized_folder);
            let folder_filter = resolve_folder_ids_for_accounts(
                conn,
                norm_accounts.as_deref(),
                folder_name,
                None,
                false,
            )?;
            if matches!(folder_filter, FolderFilter::Empty) {
                return Ok(SummaryPage::default());
            }
            // 若调用方传了多账户，避免在 `search_clauses` 中重复绑定单账户条件。
            let base_query = if accounts.is_some() {
                SearchQuery {
                    account: None,
                    ..query.clone()
                }
            } else {
                query.clone()
            };
            let (join, mut filter, mut params) = search_clauses(&base_query, &folder_filter);
            if accounts.is_some() {
                let mut acc_clauses = Vec::new();
                push_accounts_filter_clauses(
                    norm_accounts.as_deref(),
                    false,
                    &mut acc_clauses,
                    &mut params,
                );
                for clause in acc_clauses {
                    filter.push_str(" AND ");
                    filter.push_str(&clause);
                }
            }
            let total: i64 = conn.query_row(
                &format!("SELECT COUNT(*) FROM messages m{join} {filter}"),
                rusqlite::params_from_iter(params.iter()),
                |row| row.get(0),
            )?;
            if total == 0 || query.limit == 0 {
                return Ok(SummaryPage {
                    messages: Vec::new(),
                    total,
                    next_cursor: None,
                    prev_cursor: None,
                    has_more: false,
                });
            }
            let mut extra_clauses = Vec::new();
            let (order_clause, reverse) =
                push_keyset_cursor_clause(before, after, &mut extra_clauses, &mut params);
            for clause in extra_clauses {
                filter.push_str(" AND ");
                filter.push_str(&clause);
            }
            let use_keyset = before.is_some() || after.is_some();
            let limit_plus_one = query.limit.saturating_add(1) as i64;
            let sql = if use_keyset {
                let limit_idx = params.len() + 1;
                params.push(limit_plus_one.into());
                format!(
                    "SELECT {SUMMARY_COLUMNS}, m.id {MESSAGE_FROM}{join} {filter} {order_clause} LIMIT ?{limit_idx}"
                )
            } else {
                let limit_idx = params.len() + 1;
                let offset_idx = params.len() + 2;
                params.push(limit_plus_one.into());
                params.push((query.offset as i64).into());
                format!(
                    "SELECT {SUMMARY_COLUMNS}, m.id {MESSAGE_FROM}{join} {filter} {order_clause} LIMIT ?{limit_idx} OFFSET ?{offset_idx}"
                )
            };
            let mut stmt = conn.prepare(&sql)?;
            let rows: Vec<(MessageSummary, i64)> = stmt
                .query_map(
                    rusqlite::params_from_iter(params.iter()),
                    decode_summary_with_id,
                )?
                .collect::<rusqlite::Result<_>>()?;
            Ok(build_summary_page(rows, total, query.limit, reverse))
        })
    }

    pub fn thread_page(
        &self,
        account: &str,
        thread_id: i64,
        limit: usize,
        offset: usize,
    ) -> rusqlite::Result<(Vec<MessageSummary>, i64)> {
        self.with_read_conn(|conn| {
            let total: i64 = conn
                .prepare_cached(
                    "SELECT COUNT(*) FROM messages m
                     WHERE m.pending_removal = 0 AND m.account = ?1 AND m.thread_id = ?2",
                )?
                .query_row(params![account, thread_id], |r| r.get(0))?;
            if total == 0 || limit == 0 {
                return Ok((Vec::new(), total));
            }
            let messages = conn
                .prepare_cached(&format!(
                    "SELECT {SUMMARY_COLUMNS} {MESSAGE_FROM}
                     WHERE {VISIBLE} AND m.account = ?1 AND m.thread_id = ?2
                     ORDER BY m.sort_at ASC, m.id ASC LIMIT ?3 OFFSET ?4"
                ))?
                .query_map(
                    params![account, thread_id, limit as i64, offset as i64],
                    decode_summary_row,
                )?
                .collect::<rusqlite::Result<_>>()?;
            Ok((messages, total))
        })
    }

    /// A bounded header lookup also finds locally hidden move sources, without MIME/body reads.
    pub fn pending_op_subject(&self, id: i64) -> rusqlite::Result<Option<String>> {
        self.with_read_conn(|conn| {
            conn.prepare_cached(
                "SELECT substr(m.subject,1,512)
                 FROM pending_ops o
                 JOIN messages m ON m.account=o.account AND m.folder_id=o.folder_id AND m.uid=o.uid
                 WHERE o.id=?1",
            )?
            .query_row(params![id], |row| row.get(0))
            .optional()
        })
    }

    pub fn pending_op_page(
        &self,
        account: Option<&str>,
        only_open: bool,
        limit: usize,
        before_id: Option<i64>,
        summary: bool,
    ) -> rusqlite::Result<Vec<PendingOp>> {
        self.with_read_conn(|conn| {
            let mut clauses = vec!["1=1".to_string()];
            let mut values: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(account) = account {
                values.push(account.to_owned().into());
                clauses.push(format!("o.account=?{}", values.len()));
            }
            if let Some(id) = before_id {
                values.push(id.into());
                clauses.push(format!("o.id<?{}", values.len()));
            }
            if only_open {
                clauses.push("o.state IN ('pending','in_flight','unknown')".into());
            }
            // Never materialize an APPEND's potentially multi-megabyte MIME in summary queries.
            let columns = if summary {
                PENDING_OP_COLUMNS
                    .replace(
                        "o.payload",
                        "CASE WHEN o.kind='append' THEN '' ELSE o.payload END",
                    )
                    .replace("o.detail", "substr(o.detail,1,512)")
            } else {
                PENDING_OP_COLUMNS.into()
            };
            values.push((limit as i64).into());
            let rows = conn
                .prepare(&format!(
                    "SELECT {columns} {PENDING_OP_FROM} WHERE {} ORDER BY o.id DESC LIMIT ?{}",
                    clauses.join(" AND "),
                    values.len()
                ))?
                .query_map(
                    rusqlite::params_from_iter(values.iter()),
                    decode_pending_op_row,
                )?
                .collect();
            rows
        })
    }
}

#[derive(Default)]
pub struct WriteReceipt {
    pub queued_uids: Vec<String>,
    pub unchanged_uids: Vec<String>,
    pub missing_uids: Vec<String>,
}
