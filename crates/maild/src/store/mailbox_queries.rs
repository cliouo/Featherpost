use super::*;

#[derive(Default)]
pub struct SummaryFilter {
    pub account: Option<String>,
    pub folder: Option<String>,
    pub role: Option<String>,
    pub seen: Option<bool>,
    pub flagged: Option<bool>,
}

impl Store {
    pub fn summary_page(
        &self,
        query: &SummaryFilter,
        limit: usize,
        offset: usize,
    ) -> rusqlite::Result<(Vec<MessageSummary>, i64)> {
        self.with_read_conn(|conn| {
            let folder_filter = resolve_folder_ids(
                conn,
                query.account.as_deref(),
                query.folder.as_deref(),
                query.role.as_deref(),
            )?;
            if matches!(folder_filter, FolderFilter::Empty) {
                return Ok((Vec::new(), 0));
            }
            let mut clauses: Vec<String> = vec![VISIBLE.to_string()];
            let mut values: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(account) = &query.account {
                values.push(account.clone().into());
                clauses.push(format!("m.account = ?{}", values.len()));
            }
            push_folder_filter_clauses(&folder_filter, &mut clauses, &mut values);
            for (column, value) in [("seen", query.seen), ("flagged", query.flagged)] {
                if let Some(value) = value {
                    clauses.push(format!("m.{column} = {}", i32::from(value)));
                }
            }
            let where_clause = format!("WHERE {}", clauses.join(" AND "));
            let cacheable = !matches!(folder_filter, FolderFilter::Many(_));
            // `COUNT(*)` 不做 `LEFT JOIN folders`，直接命中 `WHERE pending_removal = 0` 部分覆盖索引。
            let count_sql = format!("SELECT COUNT(*) FROM messages m {where_clause}");
            let total: i64 = if cacheable {
                conn.prepare_cached(&count_sql)?
                    .query_row(rusqlite::params_from_iter(values.iter()), |r| r.get(0))?
            } else {
                conn.query_row(&count_sql, rusqlite::params_from_iter(values.iter()), |r| {
                    r.get(0)
                })?
            };
            if total == 0 || limit == 0 {
                return Ok((Vec::new(), total));
            }
            let limit_idx = values.len() + 1;
            let offset_idx = values.len() + 2;
            values.push((limit as i64).into());
            values.push((offset as i64).into());
            let sql = format!(
                "SELECT {SUMMARY_COLUMNS} {MESSAGE_FROM} {where_clause} {MESSAGE_ORDER} LIMIT ?{limit_idx} OFFSET ?{offset_idx}"
            );
            let messages = if cacheable {
                conn.prepare_cached(&sql)?
                    .query_map(
                        rusqlite::params_from_iter(values.iter()),
                        decode_summary_row,
                    )?
                    .collect::<rusqlite::Result<_>>()?
            } else {
                conn.prepare(&sql)?
                    .query_map(
                        rusqlite::params_from_iter(values.iter()),
                        decode_summary_row,
                    )?
                    .collect::<rusqlite::Result<_>>()?
            };
            Ok((messages, total))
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
