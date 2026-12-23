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

struct MergePlan {
    folder_ids: Vec<i64>,
    /// 仅包含可被 `idx_messages_folder_sort` 覆盖的字面量布尔谓词（`m.seen = 0/1`、`m.flagged = 0`）。
    bool_clauses: String,
}

const MAX_MERGE_FOLDERS: usize = 16;
const MAX_MERGE_OFFSET: usize = 500;

struct SummaryCountSql {
    sql: String,
    values: Vec<rusqlite::types::Value>,
    cacheable: bool,
}

fn folder_stats_count_expr(query: &SummaryFilter, prefix: &str) -> Option<String> {
    if query.has_attachments.is_some() {
        return None;
    }
    match (query.seen, query.flagged) {
        (None, None) => Some(format!("{prefix}visible_count")),
        (Some(false), None) => Some(format!("{prefix}unread_count")),
        (Some(true), None) => Some(format!("{prefix}visible_count - {prefix}unread_count")),
        (None, Some(true)) => Some(format!("{prefix}flagged_count")),
        (None, Some(false)) => Some(format!("{prefix}visible_count - {prefix}flagged_count")),
        (Some(_), Some(_)) => None,
    }
}

fn build_folder_stats_count_sql(
    query: &SummaryFilter,
    accounts: Option<&[&str]>,
    folder_filter: &FolderFilter,
) -> Option<SummaryCountSql> {
    let bare_expr = folder_stats_count_expr(query, "")?;
    let fs_expr = folder_stats_count_expr(query, "folder_stats.")?;
    let built = match folder_filter {
        FolderFilter::One(id) => SummaryCountSql {
            sql: format!(
                "SELECT COALESCE(SUM({bare_expr}), 0) FROM folder_stats WHERE folder_id = ?1"
            ),
            values: vec![(*id).into()],
            cacheable: true,
        },
        FolderFilter::Many(ids) => {
            let mut values = Vec::with_capacity(ids.len());
            let mut placeholders = Vec::with_capacity(ids.len());
            for id in ids {
                values.push((*id).into());
                placeholders.push(format!("?{}", values.len()));
            }
            SummaryCountSql {
                sql: format!(
                    "SELECT COALESCE(SUM({bare_expr}), 0) FROM folder_stats WHERE folder_id IN ({})",
                    placeholders.join(", ")
                ),
                values,
                cacheable: false,
            }
        }
        FolderFilter::Any => match accounts {
            None | Some([]) => SummaryCountSql {
                sql: format!("SELECT COALESCE(SUM({bare_expr}), 0) FROM folder_stats"),
                values: Vec::new(),
                cacheable: true,
            },
            Some([single]) => SummaryCountSql {
                sql: format!(
                    "SELECT COALESCE(SUM({fs_expr}), 0) \
                     FROM folders f JOIN folder_stats ON folder_stats.folder_id = f.id \
                     WHERE f.account = ?1"
                ),
                values: vec![(*single).to_owned().into()],
                cacheable: true,
            },
            Some(list) => {
                let mut values = Vec::with_capacity(list.len());
                let mut placeholders = Vec::with_capacity(list.len());
                for acc in list {
                    values.push((*acc).to_owned().into());
                    placeholders.push(format!("?{}", values.len()));
                }
                SummaryCountSql {
                    sql: format!(
                        "SELECT COALESCE(SUM({fs_expr}), 0) \
                         FROM folders f JOIN folder_stats ON folder_stats.folder_id = f.id \
                         WHERE f.account IN ({})",
                        placeholders.join(", ")
                    ),
                    values,
                    cacheable: false,
                }
            }
        },
        FolderFilter::Exclude(excluded_ids) => match accounts {
            None | Some([]) => {
                if let [single] = excluded_ids.as_slice() {
                    SummaryCountSql {
                        sql: format!(
                            "SELECT COALESCE(SUM({bare_expr}), 0) FROM folder_stats WHERE folder_id != ?1"
                        ),
                        values: vec![(*single).into()],
                        cacheable: true,
                    }
                } else {
                    let mut values = Vec::with_capacity(excluded_ids.len());
                    let mut placeholders = Vec::with_capacity(excluded_ids.len());
                    for id in excluded_ids {
                        values.push((*id).into());
                        placeholders.push(format!("?{}", values.len()));
                    }
                    SummaryCountSql {
                        sql: format!(
                            "SELECT COALESCE(SUM({bare_expr}), 0) FROM folder_stats \
                             WHERE folder_id NOT IN ({})",
                            placeholders.join(", ")
                        ),
                        values,
                        cacheable: false,
                    }
                }
            }
            Some([single]) => {
                let mut values: Vec<rusqlite::types::Value> = vec![(*single).to_owned().into()];
                let (excl_clause, cacheable) = if let [excl] = excluded_ids.as_slice() {
                    values.push((*excl).into());
                    ("folder_stats.folder_id != ?2".to_string(), true)
                } else {
                    let mut placeholders = Vec::with_capacity(excluded_ids.len());
                    for id in excluded_ids {
                        values.push((*id).into());
                        placeholders.push(format!("?{}", values.len()));
                    }
                    (
                        format!("folder_stats.folder_id NOT IN ({})", placeholders.join(", ")),
                        false,
                    )
                };
                SummaryCountSql {
                    sql: format!(
                        "SELECT COALESCE(SUM({fs_expr}), 0) \
                         FROM folders f JOIN folder_stats ON folder_stats.folder_id = f.id \
                         WHERE f.account = ?1 AND {excl_clause}"
                    ),
                    values,
                    cacheable,
                }
            }
            Some(list) => {
                let mut values = Vec::with_capacity(list.len() + excluded_ids.len());
                let mut acc_placeholders = Vec::with_capacity(list.len());
                for acc in list {
                    values.push((*acc).to_owned().into());
                    acc_placeholders.push(format!("?{}", values.len()));
                }
                let mut excl_placeholders = Vec::with_capacity(excluded_ids.len());
                for id in excluded_ids {
                    values.push((*id).into());
                    excl_placeholders.push(format!("?{}", values.len()));
                }
                SummaryCountSql {
                    sql: format!(
                        "SELECT COALESCE(SUM({fs_expr}), 0) \
                         FROM folders f JOIN folder_stats ON folder_stats.folder_id = f.id \
                         WHERE f.account IN ({}) AND folder_stats.folder_id NOT IN ({})",
                        acc_placeholders.join(", "),
                        excl_placeholders.join(", ")
                    ),
                    values,
                    cacheable: false,
                }
            }
        },
        FolderFilter::Empty => return None,
    };
    Some(built)
}

struct PreparedSummaryFilter {
    clauses: Vec<String>,
    values: Vec<rusqlite::types::Value>,
    cacheable: bool,
    merge_plan: Option<MergePlan>,
    count_sql: SummaryCountSql,
}

fn prepare_summary_base_filter(
    conn: &Connection,
    query: &SummaryFilter,
) -> rusqlite::Result<Option<PreparedSummaryFilter>> {
    let accounts = normalize_accounts(query.account.as_deref(), query.accounts.as_deref());
    if matches!(accounts.as_deref(), Some([])) {
        return Ok(None);
    }
    let folder_filter = match resolve_folder_ids_for_accounts(
        conn,
        accounts.as_deref(),
        query.folder.as_deref(),
        query.role.as_deref(),
        query.exclude_trash_spam,
    )? {
        FolderFilter::Many(mut ids) => {
            ids.sort_unstable();
            ids.dedup();
            match ids.len() {
                0 => FolderFilter::Empty,
                1 => FolderFilter::One(ids[0]),
                _ => FolderFilter::Many(ids),
            }
        }
        other => other,
    };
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
    let merge_plan = match &folder_filter {
        FolderFilter::Many(ids)
            if (2..=MAX_MERGE_FOLDERS).contains(&ids.len())
                && query.flagged != Some(true)
                && query.has_attachments.is_none() =>
        {
            let mut bool_clauses = String::new();
            if let Some(seen) = query.seen {
                bool_clauses.push_str(&format!(" AND m.seen = {}", i32::from(seen)));
            }
            if let Some(flagged) = query.flagged {
                bool_clauses.push_str(&format!(" AND m.flagged = {}", i32::from(flagged)));
            }
            Some(MergePlan {
                folder_ids: ids.clone(),
                bool_clauses,
            })
        }
        _ => None,
    };
    let cacheable = !matches!(folder_filter, FolderFilter::Many(_))
        && !matches!(&folder_filter, FolderFilter::Exclude(ids) if ids.len() > 1)
        && !matches!(accounts.as_deref(), Some(list) if list.len() > 1);
    let count_sql = build_folder_stats_count_sql(query, accounts.as_deref(), &folder_filter)
        .unwrap_or_else(|| {
            let base_where = format!("WHERE {}", clauses.join(" AND "));
            SummaryCountSql {
                sql: format!("SELECT COUNT(*) FROM messages m {base_where}"),
                values: values.clone(),
                cacheable,
            }
        });
    Ok(Some(PreparedSummaryFilter {
        clauses,
        values,
        cacheable,
        merge_plan,
        count_sql,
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

struct SummaryPageSql {
    sql: String,
    values: Vec<rusqlite::types::Value>,
    reverse: bool,
    cacheable: bool,
}

fn build_legacy_summary_page_sql(
    prepared: &PreparedSummaryFilter,
    limit: usize,
    offset: usize,
    before: Option<SummaryCursor>,
    after: Option<SummaryCursor>,
) -> SummaryPageSql {
    let mut page_clauses = prepared.clauses.clone();
    let mut page_values = prepared.values.clone();
    let (order_clause, reverse) =
        push_keyset_cursor_clause(before, after, &mut page_clauses, &mut page_values);
    let page_where = format!("WHERE {}", page_clauses.join(" AND "));
    let use_keyset = before.is_some() || after.is_some();
    let limit_plus_one = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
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
        page_values.push(i64::try_from(offset).unwrap_or(i64::MAX).into());
        format!(
            "SELECT {SUMMARY_COLUMNS}, m.id {MESSAGE_FROM} {page_where} {order_clause} LIMIT ?{limit_idx} OFFSET ?{offset_idx}"
        )
    };
    SummaryPageSql {
        sql,
        values: page_values,
        reverse,
        cacheable: prepared.cacheable,
    }
}

/// SQLite Form B 直接复合 `UNION ALL` `MERGE` 分页查询：
/// - 严禁给每个分支包一层子查询 `LIMIT`（Form A 仍会触发 `USE TEMP B-TREE FOR ORDER BY`）；
/// - 直接用 `UNION ALL` 复合查询 + 外层 `ORDER BY` + `LIMIT`/`OFFSET`，让 SQLite 以
///   `CO-ROUTINE win | MERGE (UNION ALL)` 沿覆盖索引 `idx_messages_folder_sort` 做多路归并，
///   零 `TEMP B-TREE`、零新索引、完整保留 `SUMMARY_COLUMNS`（含 `EXISTS(muted_thread_refs)`）。
fn build_form_b_merge_sql(
    plan: &MergePlan,
    limit: usize,
    offset: usize,
    before: Option<SummaryCursor>,
    after: Option<SummaryCursor>,
) -> SummaryPageSql {
    let mut values: Vec<rusqlite::types::Value> = Vec::with_capacity(plan.folder_ids.len() + 4);
    let (cursor_clause, cte_order, reverse) = if let Some(cursor) = before {
        values.push(i64::try_from(cursor.sort_at).unwrap_or(i64::MAX).into());
        values.push(cursor.id.into());
        (
            " AND (m.sort_at, m.id) < (?1, ?2)",
            "ORDER BY 1 DESC, 2 DESC",
            false,
        )
    } else if let Some(cursor) = after {
        values.push(i64::try_from(cursor.sort_at).unwrap_or(i64::MAX).into());
        values.push(cursor.id.into());
        (
            " AND (m.sort_at, m.id) > (?1, ?2)",
            "ORDER BY 1 ASC, 2 ASC",
            true,
        )
    } else {
        ("", "ORDER BY 1 DESC, 2 DESC", false)
    };

    let mut arms = Vec::with_capacity(plan.folder_ids.len());
    for folder_id in &plan.folder_ids {
        values.push((*folder_id).into());
        let folder_idx = values.len();
        arms.push(format!(
            "SELECT m.sort_at, m.id FROM messages m \
             WHERE {VISIBLE} AND m.folder_id = ?{folder_idx}{}{cursor_clause}",
            plan.bool_clauses
        ));
    }

    let use_keyset = before.is_some() || after.is_some();
    let limit_plus_one = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let cte_limit = if use_keyset || offset == 0 {
        let limit_idx = values.len() + 1;
        values.push(limit_plus_one.into());
        format!("LIMIT ?{limit_idx}")
    } else {
        let limit_idx = values.len() + 1;
        let offset_idx = values.len() + 2;
        values.push(limit_plus_one.into());
        values.push(i64::try_from(offset).unwrap_or(i64::MAX).into());
        format!("LIMIT ?{limit_idx} OFFSET ?{offset_idx}")
    };

    // `CROSS JOIN` 锁定 `win` 为驱动外层，按合并序直接回表主键查找 `messages` 与 `folders`，
    // 无需外层重排且绝不引入 `TEMP B-TREE`。
    let sql = format!(
        "WITH win(sort_at, id) AS (\n{}\n{cte_order} {cte_limit}\n)\n\
         SELECT {SUMMARY_COLUMNS}, m.id \
         FROM win \
         CROSS JOIN messages m ON m.id = win.id \
         LEFT JOIN folders f ON f.id = m.folder_id",
        arms.join("\nUNION ALL\n")
    );
    SummaryPageSql {
        sql,
        values,
        reverse,
        cacheable: false,
    }
}

fn build_summary_page_sql(
    prepared: &PreparedSummaryFilter,
    limit: usize,
    offset: usize,
    before: Option<SummaryCursor>,
    after: Option<SummaryCursor>,
) -> SummaryPageSql {
    let use_keyset = before.is_some() || after.is_some();
    if let Some(plan) = prepared
        .merge_plan
        .as_ref()
        .filter(|_| use_keyset || offset <= MAX_MERGE_OFFSET)
    {
        return build_form_b_merge_sql(plan, limit, offset, before, after);
    }
    build_legacy_summary_page_sql(prepared, limit, offset, before, after)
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
            "SELECT COALESCE(SUM(unread_count), 0) FROM folder_stats WHERE folder_id = ?1"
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
                    "SELECT COALESCE(SUM(unread_count), 0) FROM folder_stats \
                     WHERE folder_id IN ({})",
                    placeholders.join(", ")
                ),
                values,
            )
        }
    }
}

/// `getBootstrapSnapshot` 单事务只读参数：仅查询调用方已授权且请求的存储块。
#[derive(Default)]
pub struct BootstrapSnapshotReadRequest {
    pub include_folders: bool,
    pub folders_account: Option<String>,
    pub inbox_filter: Option<(SummaryFilter, usize)>,
    pub include_draft_count: bool,
    pub draft_account: Option<String>,
    pub draft_accounts: Option<Vec<String>>,
}

/// `getBootstrapSnapshot` 单事务只读结果：文件夹计数、初始列表页与草稿计数同属一个原子 WAL MVCC 快照。
#[derive(Default)]
pub struct BootstrapSnapshotReadResult {
    pub folders: Option<Vec<(FolderRecord, i64, i64)>>,
    pub inbox: Option<SummaryPage>,
    pub draft_count: Option<i64>,
}

fn summary_page_on_conn(
    conn: &Connection,
    query: &SummaryFilter,
    limit: usize,
    offset: usize,
    before: Option<SummaryCursor>,
    after: Option<SummaryCursor>,
) -> rusqlite::Result<SummaryPage> {
    let Some(prepared) = prepare_summary_base_filter(conn, query)? else {
        return Ok(SummaryPage::default());
    };
    // 简单计数优先走 Schema v13 O(1) `folder_stats` 物化计数；复合/附件过滤回退部分覆盖索引。
    let total: i64 = if prepared.count_sql.cacheable {
        conn.prepare_cached(&prepared.count_sql.sql)?.query_row(
            rusqlite::params_from_iter(prepared.count_sql.values.iter()),
            |r| r.get(0),
        )?
    } else {
        conn.query_row(
            &prepared.count_sql.sql,
            rusqlite::params_from_iter(prepared.count_sql.values.iter()),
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
    let built = build_summary_page_sql(&prepared, limit, offset, before, after);
    let rows: Vec<(MessageSummary, i64)> = if built.cacheable {
        conn.prepare_cached(&built.sql)?
            .query_map(
                rusqlite::params_from_iter(built.values.iter()),
                decode_summary_with_id,
            )?
            .collect::<rusqlite::Result<_>>()?
    } else {
        conn.prepare(&built.sql)?
            .query_map(
                rusqlite::params_from_iter(built.values.iter()),
                decode_summary_with_id,
            )?
            .collect::<rusqlite::Result<_>>()?
    };
    Ok(build_summary_page(rows, total, limit, built.reverse))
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

    /// 返回 `summary_page_with_cursors` 计数查询的 SQLite `EXPLAIN QUERY PLAN` 明细（供回归测试断言覆盖索引或 `folder_stats`）。
    pub fn explain_summary_count_plan(&self, query: &SummaryFilter) -> rusqlite::Result<Vec<String>> {
        self.with_read_conn(|conn| {
            let Some(prepared) = prepare_summary_base_filter(conn, query)? else {
                return Ok(Vec::new());
            };
            let sql = format!("EXPLAIN QUERY PLAN {}", prepared.count_sql.sql);
            let mut stmt = conn.prepare(&sql)?;
            let plan = stmt
                .query_map(
                    rusqlite::params_from_iter(prepared.count_sql.values.iter()),
                    |row| row.get::<_, String>(3),
                )?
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
            let built = build_summary_page_sql(&prepared, limit, 0, before, after);
            let sql = format!("EXPLAIN QUERY PLAN {}", built.sql);
            let mut stmt = conn.prepare(&sql)?;
            let plan = stmt
                .query_map(rusqlite::params_from_iter(built.values.iter()), |row| {
                    row.get::<_, String>(3)
                })?
                .collect::<rusqlite::Result<_>>()?;
            Ok(plan)
        })
    }

    /// 返回 `summary_page`（OFFSET 分页模式）主查询的 SQLite `EXPLAIN QUERY PLAN` 明细。
    pub fn explain_summary_page_plan(
        &self,
        query: &SummaryFilter,
        limit: usize,
        offset: usize,
    ) -> rusqlite::Result<Vec<String>> {
        self.with_read_conn(|conn| {
            let Some(prepared) = prepare_summary_base_filter(conn, query)? else {
                return Ok(Vec::new());
            };
            let built = build_summary_page_sql(&prepared, limit, offset, None, None);
            let sql = format!("EXPLAIN QUERY PLAN {}", built.sql);
            let mut stmt = conn.prepare(&sql)?;
            let plan = stmt
                .query_map(rusqlite::params_from_iter(built.values.iter()), |row| {
                    row.get::<_, String>(3)
                })?
                .collect::<rusqlite::Result<_>>()?;
            Ok(plan)
        })
    }

    /// `getBootstrapSnapshot` 单 `ReadPool` 借出 + 单 `TransactionBehavior::Deferred` 只读事务查询：
    /// 在同一个原子 WAL MVCC 快照内读取文件夹及计数、初始列表页（复用 Phase 0 Form B `UNION ALL`
    /// `MERGE`）与草稿总数，确保计数与列表行严格一致；返回前关闭事务，先于 JSON 序列化归还读连接。
    pub fn bootstrap_snapshot_read(
        &self,
        req: &BootstrapSnapshotReadRequest,
    ) -> rusqlite::Result<BootstrapSnapshotReadResult> {
        if !req.include_folders && req.inbox_filter.is_none() && !req.include_draft_count {
            return Ok(BootstrapSnapshotReadResult::default());
        }
        self.with_read_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
            let folders = if req.include_folders {
                Some(list_folders_with_counts_on_conn(
                    &tx,
                    req.folders_account.as_deref(),
                )?)
            } else {
                None
            };
            let inbox = if let Some((ref filter, limit)) = req.inbox_filter {
                Some(summary_page_on_conn(&tx, filter, limit, 0, None, None)?)
            } else {
                None
            };
            let draft_count = if req.include_draft_count {
                Some(count_drafts_on_conn(
                    &tx,
                    req.draft_account.as_deref(),
                    req.draft_accounts.as_deref(),
                )?)
            } else {
                None
            };
            tx.finish()?;
            Ok(BootstrapSnapshotReadResult {
                folders,
                inbox,
                draft_count,
            })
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
            summary_page_on_conn(conn, query, limit, offset, before, after)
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

#[cfg(test)]
mod form_b_merge_tests {
    use super::*;
    use std::collections::HashSet;

    fn run_legacy_summary_page(
        store: &Store,
        query: &SummaryFilter,
        limit: usize,
        offset: usize,
        before: Option<SummaryCursor>,
        after: Option<SummaryCursor>,
    ) -> SummaryPage {
        store
            .with_read_conn(|conn| {
                let Some(prepared) = prepare_summary_base_filter(conn, query)? else {
                    return Ok(SummaryPage::default());
                };
                let base_where = format!("WHERE {}", prepared.clauses.join(" AND "));
                let count_sql = format!("SELECT COUNT(*) FROM messages m {base_where}");
                let total: i64 = conn.query_row(
                    &count_sql,
                    rusqlite::params_from_iter(prepared.values.iter()),
                    |r| r.get(0),
                )?;
                if total == 0 || limit == 0 {
                    return Ok(SummaryPage {
                        messages: Vec::new(),
                        total,
                        next_cursor: None,
                        prev_cursor: None,
                        has_more: false,
                    });
                }
                let built = build_legacy_summary_page_sql(&prepared, limit, offset, before, after);
                let rows: Vec<(MessageSummary, i64)> = conn
                    .prepare(&built.sql)?
                    .query_map(
                        rusqlite::params_from_iter(built.values.iter()),
                        decode_summary_with_id,
                    )?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(build_summary_page(rows, total, limit, built.reverse))
            })
            .unwrap()
    }

    fn assert_pages_equal(label: &str, actual: &SummaryPage, expected: &SummaryPage) {
        assert_eq!(actual.total, expected.total, "{label}: total mismatch");
        assert_eq!(
            actual.has_more, expected.has_more,
            "{label}: has_more mismatch"
        );
        assert_eq!(
            actual.prev_cursor, expected.prev_cursor,
            "{label}: prev_cursor mismatch"
        );
        assert_eq!(
            actual.next_cursor, expected.next_cursor,
            "{label}: next_cursor mismatch"
        );
        assert_eq!(
            actual.messages.len(),
            expected.messages.len(),
            "{label}: len mismatch"
        );
        for (idx, (a, e)) in actual
            .messages
            .iter()
            .zip(expected.messages.iter())
            .enumerate()
        {
            assert_eq!(
                (
                    &a.account,
                    &a.folder,
                    &a.folder_role,
                    &a.uid,
                    a.sort_at,
                    a.seen,
                    a.flagged,
                    a.has_attachments,
                    a.thread_id,
                    a.thread_muted,
                    &a.subject,
                ),
                (
                    &e.account,
                    &e.folder,
                    &e.folder_role,
                    &e.uid,
                    e.sort_at,
                    e.seen,
                    e.flagged,
                    e.has_attachments,
                    e.thread_id,
                    e.thread_muted,
                    &e.subject,
                ),
                "{label}: row {idx} mismatch"
            );
        }
    }

    fn seed_multi_account_inbox(store: &Store) {
        for acc in ["acc1", "acc2", "acc3"] {
            store
                .upsert_folder(acc, "INBOX", "INBOX", Some(FolderRole::Inbox))
                .unwrap();
            store
                .upsert_folder(acc, "Sent", "Sent", Some(FolderRole::Sent))
                .unwrap();
            store
                .upsert_folder(acc, "Trash", "Trash", Some(FolderRole::Trash))
                .unwrap();
        }
        // 插入 600 封邮件（每 6 封共享同秒 `sort_at`），跨 3 账户 INBOX + Sent + Trash。
        let mut batch = Vec::with_capacity(600);
        for i in 1..=600usize {
            let acc = match i % 3 {
                0 => "acc1",
                1 => "acc2",
                _ => "acc3",
            };
            let folder = match i % 10 {
                0 => "Sent",
                9 => "Trash",
                _ => "INBOX",
            };
            let sort_at = 1_700_000_000 + ((i - 1) / 6) as u64;
            batch.push(MailMessage {
                account: acc.into(),
                folder: folder.into(),
                uid: format!("u{i}"),
                sender: format!("sender{i}@example.test"),
                recipient: "me@example.test".into(),
                subject: format!("subject {i}"),
                body: format!("body {i}"),
                snippet: format!("snippet {i}"),
                message_id: format!("msg-{i}@example.test"),
                received_at: sort_at,
                date_at: Some(sort_at),
                sort_at,
                seen: i.is_multiple_of(2),
                flagged: i.is_multiple_of(11),
                has_attachments: i.is_multiple_of(13),
                ..Default::default()
            });
        }
        store.insert_messages_batch(&batch).unwrap();

        // 注入 100 条 `muted_thread_refs` 均匀覆盖全部三账户与已读/未读 INBOX 邮件，验证真实 EXISTS 谓词结果一致。
        let mut muted_inserted = 0usize;
        let mut inbox_seen = 0usize;
        for i in (1..=600usize).rev() {
            if muted_inserted >= 100 {
                break;
            }
            if i % 10 != 0 && i % 10 != 9 {
                inbox_seen += 1;
                if inbox_seen.is_multiple_of(3) {
                    let acc = match i % 3 {
                        0 => "acc1",
                        1 => "acc2",
                        _ => "acc3",
                    };
                    let res = store
                        .mute_thread(acc, "INBOX", &format!("u{i}"), 1_700_100_000)
                        .unwrap();
                    assert!(res.found);
                    muted_inserted += 1;
                }
            }
        }
        assert_eq!(muted_inserted, 100);

        // 标记少量 `pending_removal = 1` 验证合并分支正确过滤待移除消息。
        store
            .queue_move_ops("acc1", "INBOX", &["u3".into(), "u6".into()], "Trash", 999)
            .unwrap();
    }

    #[test]
    fn form_b_union_all_merge_hits_covering_index_without_temp_btree_and_matches_legacy_parity() {
        let store = Store::open("").unwrap();
        seed_multi_account_inbox(&store);

        let unified_all = SummaryFilter {
            role: Some("inbox".into()),
            ..Default::default()
        };
        let unified_accounts = SummaryFilter {
            accounts: Some(vec!["acc1".into(), "acc2".into(), "acc3".into()]),
            role: Some("inbox".into()),
            ..Default::default()
        };
        let unified_subset_unread = SummaryFilter {
            accounts: Some(vec!["acc1".into(), "acc3".into()]),
            role: Some("inbox".into()),
            seen: Some(false),
            ..Default::default()
        };

        // 1. EXPLAIN QUERY PLAN：offset=0、offset=150、before、after 均必须走 MERGE (UNION ALL) 且零 TEMP B-TREE。
        for (label, filter, offset) in [
            ("unified-all-offset-0", &unified_all, 0usize),
            ("unified-all-offset-150", &unified_all, 150usize),
            ("unified-accounts-offset-0", &unified_accounts, 0usize),
            ("unified-accounts-offset-150", &unified_accounts, 150usize),
            (
                "unified-subset-unread-offset-0",
                &unified_subset_unread,
                0usize,
            ),
        ] {
            let plan = store
                .explain_summary_page_plan(filter, 50, offset)
                .unwrap()
                .join(" | ");
            assert!(
                plan.contains("MERGE (UNION ALL)"),
                "{label} must use MERGE (UNION ALL), got: {plan}"
            );
            assert!(
                plan.contains("COVERING INDEX idx_messages_folder_sort"),
                "{label} must use COVERING INDEX idx_messages_folder_sort, got: {plan}"
            );
            assert!(
                !plan.contains("TEMP B-TREE"),
                "{label} must not use TEMP B-TREE, got: {plan}"
            );
            assert!(
                plan.contains("CORRELATED SCALAR SUBQUERY"),
                "{label} must retain real EXISTS(muted_thread_refs), got: {plan}"
            );
        }

        let mid_cursor = SummaryCursor {
            sort_at: 1_700_000_050,
            id: 300,
        };
        for (dir, before, after) in [
            ("before", Some(mid_cursor), None),
            ("after", None, Some(mid_cursor)),
        ] {
            let plan = store
                .explain_summary_keyset_plan(&unified_accounts, 50, before, after)
                .unwrap()
                .join(" | ");
            assert!(
                plan.contains("MERGE (UNION ALL)"),
                "keyset {dir} must use MERGE (UNION ALL), got: {plan}"
            );
            assert!(
                plan.contains("COVERING INDEX idx_messages_folder_sort"),
                "keyset {dir} must use COVERING INDEX idx_messages_folder_sort, got: {plan}"
            );
            assert!(
                !plan.contains("TEMP B-TREE"),
                "keyset {dir} must not use TEMP B-TREE, got: {plan}"
            );
        }

        // 2. 精确 50/50 行 + `thread_muted` + 游标对账：offset=0、offset=150、子集未读、flagged=false。
        for (label, filter, offset) in [
            ("unified-all offset=0", &unified_all, 0usize),
            ("unified-all offset=150", &unified_all, 150usize),
            ("unified-accounts offset=0", &unified_accounts, 0usize),
            ("unified-accounts offset=150", &unified_accounts, 150usize),
            ("subset-unread offset=0", &unified_subset_unread, 0usize),
            (
                "unflagged offset=0",
                &SummaryFilter {
                    accounts: Some(vec!["acc1".into(), "acc2".into(), "acc3".into()]),
                    role: Some("inbox".into()),
                    flagged: Some(false),
                    ..Default::default()
                },
                0usize,
            ),
        ] {
            let actual = store
                .summary_page_with_cursors(filter, 50, offset, None, None)
                .unwrap();
            let expected = run_legacy_summary_page(&store, filter, 50, offset, None, None);
            assert_eq!(actual.messages.len(), 50, "{label} should return full page");
            assert_pages_equal(label, &actual, &expected);
            let muted_in_page = actual.messages.iter().filter(|m| m.thread_muted).count();
            assert!(
                muted_in_page > 0 && muted_in_page < 50,
                "{label} should contain both muted and unmuted threads, got {muted_in_page}/50"
            );
        }

        // 3. 完整 `before` 正向与 `after` 反向游标翻页：每页与 legacy 逐行一致，零重复、零漏行。
        let mut forward_keys: Vec<(String, String)> = Vec::new();
        let mut seen_keys: HashSet<(String, String)> = HashSet::new();
        let mut before = None;
        let tail_cursor;
        loop {
            let actual = store
                .summary_page_keyset(&unified_accounts, 50, before, None)
                .unwrap();
            let expected = run_legacy_summary_page(&store, &unified_accounts, 50, 0, before, None);
            assert_pages_equal("keyset-before", &actual, &expected);
            for msg in &actual.messages {
                let key = (msg.account.clone(), msg.uid.clone());
                assert!(seen_keys.insert(key.clone()), "duplicate row {key:?}");
                forward_keys.push(key);
            }
            if !actual.has_more {
                tail_cursor = actual.next_cursor;
                break;
            }
            before = actual.next_cursor;
        }
        assert_eq!(forward_keys.len(), expected_inbox_count(&store, &unified_accounts));

        let mut backward_chunks: Vec<Vec<(String, String)>> = Vec::new();
        let mut after = tail_cursor;
        let tail_key = forward_keys.last().unwrap().clone();
        loop {
            let actual = store
                .summary_page_keyset(&unified_accounts, 50, None, after)
                .unwrap();
            let expected = run_legacy_summary_page(&store, &unified_accounts, 50, 0, None, after);
            assert_pages_equal("keyset-after", &actual, &expected);
            if actual.messages.is_empty() {
                break;
            }
            backward_chunks.push(
                actual
                    .messages
                    .iter()
                    .map(|m| (m.account.clone(), m.uid.clone()))
                    .collect(),
            );
            if !actual.has_more {
                break;
            }
            after = actual.prev_cursor;
        }
        let mut reconstructed: Vec<(String, String)> = Vec::with_capacity(forward_keys.len());
        for chunk in backward_chunks.into_iter().rev() {
            reconstructed.extend(chunk);
        }
        reconstructed.push(tail_key);
        assert_eq!(reconstructed, forward_keys);
    }

    fn expected_inbox_count(store: &Store, filter: &SummaryFilter) -> usize {
        run_legacy_summary_page(store, filter, 1, 0, None, None).total as usize
    }

    #[test]
    fn form_b_merge_falls_back_cleanly_for_sparse_filters_deep_offset_and_many_folders() {
        let store = Store::open("").unwrap();
        // 18 个账户（> MAX_MERGE_FOLDERS = 16）验证超上限平滑回退。
        for i in 1..=18usize {
            let acc = format!("acc{i:02}");
            store
                .upsert_folder(&acc, "INBOX", "INBOX", Some(FolderRole::Inbox))
                .unwrap();
            for j in 1..=35usize {
                let mut msg = MailMessage {
                    account: acc.clone(),
                    folder: "INBOX".into(),
                    uid: format!("u{j}"),
                    sender: "s@example.test".into(),
                    recipient: "me@example.test".into(),
                    subject: format!("s-{i}-{j}"),
                    body: "b".into(),
                    snippet: "b".into(),
                    received_at: 1_700_000_000 + (i * 100 + j) as u64,
                    date_at: Some(1_700_000_000 + (i * 100 + j) as u64),
                    sort_at: 1_700_000_000 + (i * 100 + j) as u64,
                    flagged: j.is_multiple_of(5),
                    has_attachments: j.is_multiple_of(7),
                    ..Default::default()
                };
                msg.message_id = format!("m-{i}-{j}@example.test");
                store.insert_message(&msg).unwrap();
            }
        }

        // > 16 folders 回退至 legacy
        let many_filter = SummaryFilter {
            role: Some("inbox".into()),
            ..Default::default()
        };
        let many_plan = store
            .explain_summary_page_plan(&many_filter, 50, 0)
            .unwrap()
            .join(" | ");
        assert!(
            !many_plan.contains("MERGE (UNION ALL)"),
            ">16 folders must fall back to legacy SQL, got: {many_plan}"
        );
        let many_actual = store
            .summary_page_with_cursors(&many_filter, 50, 0, None, None)
            .unwrap();
        let many_expected = run_legacy_summary_page(&store, &many_filter, 50, 0, None, None);
        assert_pages_equal(">16 folders", &many_actual, &many_expected);

        // 3 个账户但 offset > 500 / flagged=true / has_attachments=true 均平滑回退至 legacy。
        let three_accs = Some(vec!["acc01".into(), "acc02".into(), "acc03".into()]);
        let deep_filter = SummaryFilter {
            accounts: three_accs.clone(),
            role: Some("inbox".into()),
            ..Default::default()
        };
        let deep_plan = store
            .explain_summary_page_plan(&deep_filter, 50, 501)
            .unwrap()
            .join(" | ");
        assert!(!deep_plan.contains("MERGE (UNION ALL)"));

        for (label, filter) in [
            (
                "sparse flagged=true",
                SummaryFilter {
                    accounts: three_accs.clone(),
                    role: Some("inbox".into()),
                    flagged: Some(true),
                    ..Default::default()
                },
            ),
            (
                "sparse has_attachments=true",
                SummaryFilter {
                    accounts: three_accs,
                    role: Some("inbox".into()),
                    has_attachments: Some(true),
                    ..Default::default()
                },
            ),
        ] {
            let plan = store
                .explain_summary_page_plan(&filter, 50, 0)
                .unwrap()
                .join(" | ");
            assert!(
                !plan.contains("MERGE (UNION ALL)"),
                "{label} must fall back to legacy SQL, got: {plan}"
            );
            let actual = store
                .summary_page_with_cursors(&filter, 50, 0, None, None)
                .unwrap();
            let expected = run_legacy_summary_page(&store, &filter, 50, 0, None, None);
            assert_pages_equal(label, &actual, &expected);
        }
    }

    #[test]
    fn bootstrap_snapshot_read_matches_individual_queries_in_single_deferred_tx() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bootstrap-read.sqlite3");
        let store = Store::open(db_path.to_str().unwrap()).unwrap();
        seed_multi_account_inbox(&store);
        store
            .create_draft("d1", "acc1", &DraftPatch::default(), 100)
            .unwrap();
        store
            .create_draft("d2", "acc2", &DraftPatch::default(), 101)
            .unwrap();
        store
            .create_draft("d3", "acc3", &DraftPatch::default(), 102)
            .unwrap();

        let inbox_filter = SummaryFilter {
            role: Some("inbox".into()),
            ..Default::default()
        };
        let snap = store
            .bootstrap_snapshot_read(&BootstrapSnapshotReadRequest {
                include_folders: true,
                folders_account: None,
                inbox_filter: Some((
                    SummaryFilter {
                        role: Some("inbox".into()),
                        ..Default::default()
                    },
                    50,
                )),
                include_draft_count: true,
                draft_account: None,
                draft_accounts: None,
            })
            .unwrap();

        let expected_folders = store.list_folders_with_counts(None).unwrap();
        let expected_inbox = store
            .summary_page_with_cursors(&inbox_filter, 50, 0, None, None)
            .unwrap();
        let (_, expected_drafts) = store.list_drafts(None, 50, 0).unwrap();

        assert_eq!(snap.folders.unwrap(), expected_folders);
        assert_pages_equal("bootstrap-inbox", &snap.inbox.unwrap(), &expected_inbox);
        assert_eq!(snap.draft_count, Some(expected_drafts));
        assert_eq!(snap.draft_count, Some(3));

        // 多账户子集过滤与空集合护栏。
        let subset = store
            .bootstrap_snapshot_read(&BootstrapSnapshotReadRequest {
                include_folders: false,
                folders_account: None,
                inbox_filter: Some((
                    SummaryFilter {
                        accounts: Some(vec!["acc1".into(), "acc3".into()]),
                        role: Some("inbox".into()),
                        ..Default::default()
                    },
                    25,
                )),
                include_draft_count: true,
                draft_account: None,
                draft_accounts: Some(vec!["acc1".into(), "acc3".into()]),
            })
            .unwrap();
        assert!(subset.folders.is_none());
        assert_eq!(subset.draft_count, Some(2));
        assert_eq!(subset.inbox.unwrap().messages.len(), 25);

        let empty_accs = store
            .bootstrap_snapshot_read(&BootstrapSnapshotReadRequest {
                include_folders: false,
                folders_account: None,
                inbox_filter: Some((
                    SummaryFilter {
                        accounts: Some(Vec::new()),
                        role: Some("inbox".into()),
                        ..Default::default()
                    },
                    50,
                )),
                include_draft_count: true,
                draft_account: None,
                draft_accounts: Some(Vec::new()),
            })
            .unwrap();
        assert_eq!(empty_accs.draft_count, Some(0));
        assert_eq!(empty_accs.inbox.unwrap().total, 0);

        let none_requested = store
            .bootstrap_snapshot_read(&BootstrapSnapshotReadRequest::default())
            .unwrap();
        assert!(none_requested.folders.is_none());
        assert!(none_requested.inbox.is_none());
        assert!(none_requested.draft_count.is_none());
    }
}
