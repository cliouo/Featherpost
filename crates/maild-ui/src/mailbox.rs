//! Typed mailbox commands. Queue payloads and account credentials never reach JS.
use crate::bridge::{UiMessage, UiPage, UiSummary, UiSummaryCursor};
use crate::{Bridge, UiError, UiErrorCode};
use maild_client::{
    ClientError, ErrorKind, MessageResult, MessageSummariesResult, ProfilesResult,
    SetThreadMutedResult, UnsubscribeResult,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::future::Future;
use tokio::time::Instant;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailboxQuery {
    #[serde(default)]
    pub search: bool,
    pub account: Option<String>,
    #[serde(default)]
    pub accounts: Option<Vec<String>>,
    pub folder: Option<String>,
    pub role: Option<String>,
    pub seen: Option<bool>,
    pub flagged: Option<bool>,
    pub query: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub subject: Option<String>,
    pub since: Option<u64>,
    pub until: Option<u64>,
    pub has_attachments: Option<bool>,
    #[serde(default)]
    pub exclude_trash_spam: Option<bool>,
    #[serde(default)]
    pub limit: Option<u64>,
    #[serde(default)]
    pub before: Option<UiSummaryCursor>,
    #[serde(default)]
    pub after: Option<UiSummaryCursor>,
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct UiProfile {
    pub id: String,
    pub display_name: String,
    pub address: String,
    pub enabled: bool,
}
#[derive(Serialize)]
pub struct UiThread {
    pub thread_id: i64,
    pub messages: Vec<UiSummary>,
    pub total: i64,
}
#[derive(Deserialize, Serialize)]
pub struct UiIndex {
    pub pending: i64,
    pub done: bool,
}
#[derive(Deserialize, Serialize)]
pub struct UiOperation {
    pub subject: Option<String>,
    pub id: i64,
    pub account: String,
    pub folder: String,
    pub uid: String,
    pub kind: String,
    pub state: String,
    pub attempts: i64,
    pub created_at: u64,
    pub updated_at: u64,
    pub detail: String,
    /// ADR-0048 决策 3：摘要 detail 的稳定 code（`discarded` / `rejected` / `server_rejected` /
    /// `unconfirmed`）；老 daemon 没有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail_code: Option<String>,
    /// ADR-0048 L6：服务器命令失败时服务器给的原文（daemon 已有界脱敏），作为数据显示。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_detail: Option<String>,
    pub needs_decision: bool,
    pub target: Option<String>,
    pub flag: Option<String>,
    pub value: Option<bool>,
}
#[derive(Deserialize, Serialize)]
pub struct UiActivity {
    pub ops: Vec<UiOperation>,
    pub has_more: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailboxWrite {
    pub action: String,
    pub account: String,
    pub folder: String,
    pub uids: Vec<String>,
    pub flag: Option<String>,
    pub value: Option<bool>,
    pub target: Option<String>,
}
#[derive(Deserialize, Serialize)]
pub struct UiReceipt {
    pub queued: usize,
    pub mode: Option<String>,
    pub queued_uids: Vec<String>,
    pub unchanged_uids: Vec<String>,
    pub missing_uids: Vec<String>,
}

/// `ui_unsubscribe_message` 请求（v0.6 P3）：绝不接受外部 URL，仅按 `(account, folder, uid)` 定位。
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UiUnsubscribeRequest {
    pub account: String,
    pub folder: String,
    pub uid: String,
    #[serde(default)]
    pub record_manual: bool,
}

/// `ui_unsubscribe_message` 应答：保留 `ok`、`mode`、`unsubscribed_at`、`target_host` 与安全失败原因码。
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct UiUnsubscribeResult {
    pub ok: bool,
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsubscribed_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
}

impl From<UnsubscribeResult> for UiUnsubscribeResult {
    fn from(result: UnsubscribeResult) -> Self {
        Self {
            ok: result.ok,
            mode: result.mode,
            unsubscribed_at: result.unsubscribed_at,
            target_host: result.target_host,
            reason: result.reason,
            http_status: result.http_status,
        }
    }
}

/// `ui_set_thread_muted` 请求（ADR-0052）。
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UiSetThreadMutedRequest {
    pub account: String,
    pub folder: String,
    pub uid: String,
    pub muted: bool,
    #[serde(default)]
    pub archive_existing: Option<bool>,
}

/// `ui_set_thread_muted` 应答（保留 `archive_unavailable` 诚实降级标记）。
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct UiSetThreadMutedResult {
    pub ok: bool,
    pub muted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub muted_ref_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed: Option<bool>,
    pub archived: usize,
    pub archive_unavailable: bool,
}

impl From<SetThreadMutedResult> for UiSetThreadMutedResult {
    fn from(result: SetThreadMutedResult) -> Self {
        Self {
            ok: result.ok,
            muted: result.muted,
            thread_id: result.thread_id,
            muted_ref_count: result.muted_ref_count,
            changed: result.changed,
            archived: result.archived,
            archive_unavailable: result.archive_unavailable,
        }
    }
}

fn validate_message_identity(account: &str, folder: &str, uid: &str) -> Result<(), UiError> {
    if account.is_empty()
        || folder.is_empty()
        || uid.is_empty()
        || account.len() > 256
        || folder.len() > 512
        || uid.len() > 128
        || account.chars().any(char::is_control)
        || folder.chars().any(char::is_control)
        || uid.chars().any(char::is_control)
    {
        return Err(UiError::invalid(
            "message_identity_required",
            "account、folder、uid 不能为空",
        ));
    }
    Ok(())
}

fn is_legacy_unsupported(error: &ClientError) -> bool {
    error.rpc_code == Some(-32601)
        || (error.rpc_code == Some(-32016) && error.message.contains("仅限用户主体"))
}

pub(crate) fn unsubscribe_error(error: ClientError) -> UiError {
    eprintln!("[maild-ui] unsubscribeMessage 失败: {error}");
    if is_legacy_unsupported(&error) {
        return UiError {
            code: UiErrorCode::Failed,
            reason: "declutter_unsupported",
            message: "后台版本不支持收件箱整理功能，请更新后台后重试。".into(),
        };
    }
    if error.rpc_code == Some(-32602) {
        let data_reason = error
            .rpc_data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str);
        match data_reason {
            Some("no_unsubscribe_metadata") => {
                return UiError::invalid(
                    "no_unsubscribe_metadata",
                    "这封邮件不包含有效的退订信息。",
                );
            }
            Some("one_click_unsupported") => {
                return UiError::invalid(
                    "one_click_unsupported",
                    "这封邮件不支持一键退订，请改用网页或邮件方式退订。",
                );
            }
            _ => {}
        }
    }
    let (code, reason, message) = match (error.kind, error.rpc_code) {
        (ErrorKind::Connection, _) => (
            UiErrorCode::Offline,
            "offline",
            "后台连接不可用，正在自动重试。",
        ),
        (_, Some(-32016)) => (
            UiErrorCode::Denied,
            "denied",
            "当前前端没有执行这项操作的授权。",
        ),
        (_, Some(-32002)) => (
            UiErrorCode::NotFound,
            "message_not_cached",
            "这封邮件已不在本地缓存中。",
        ),
        (_, Some(-32602)) => (UiErrorCode::Invalid, "invalid_params", "请求参数无效。"),
        _ => (
            UiErrorCode::Failed,
            "unsubscribe_failed",
            "退订操作未完成，请稍后重试。",
        ),
    };
    UiError {
        code,
        reason,
        message: message.into(),
    }
}

pub(crate) fn thread_mute_error(error: ClientError) -> UiError {
    if is_legacy_unsupported(&error) {
        eprintln!("[maild-ui] setThreadMuted 失败（旧后台不支持）: {error}");
        return UiError {
            code: UiErrorCode::Failed,
            reason: "declutter_unsupported",
            message: "后台版本不支持收件箱整理功能，请更新后台后重试。".into(),
        };
    }
    UiError::from_client("setThreadMuted", error)
}

fn build_mailbox_query_rpc(
    q: MailboxQuery,
    offset: u64,
) -> Result<Option<(&'static str, serde_json::Value)>, UiError> {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    if q.before.is_some() && q.after.is_some() {
        return Err(UiError::invalid("invalid_params", "不能同时指定前后游标。"));
    }
    let mut params = if q.before.is_some() || q.after.is_some() {
        json!({ "limit": limit })
    } else {
        json!({ "limit": limit, "offset": offset })
    };
    if let Some(before) = q.before {
        params["before"] = json!(before);
    }
    if let Some(after) = q.after {
        params["after"] = json!(after);
    }
    if let Some(accounts) = q.accounts {
        if accounts.is_empty() {
            return Ok(None);
        }
        params["accounts"] = json!(accounts);
    }
    for (key, value) in [("account", q.account), ("folder", q.folder)] {
        if let Some(v) = value {
            params[key] = json!(v);
        }
    }
    let method = if q.search {
        if q.role.is_some() || q.exclude_trash_spam.is_some() {
            return Err(UiError::invalid("search_with_filter", "搜索不接受列表筛选。"));
        }
        for (k, v) in [
            ("query", q.query),
            ("from", q.from),
            ("to", q.to),
            ("subject", q.subject),
        ] {
            if let Some(v) = v {
                params[k] = json!(v);
            }
        }
        for (k, v) in [("since", q.since), ("until", q.until)] {
            if let Some(v) = v {
                params[k] = json!(v);
            }
        }
        for (k, v) in [
            ("hasAttachments", q.has_attachments),
            ("seen", q.seen),
            ("flagged", q.flagged),
        ] {
            if let Some(v) = v {
                params[k] = json!(v);
            }
        }
        "searchMessages"
    } else {
        if q.query.is_some()
            || q.from.is_some()
            || q.to.is_some()
            || q.subject.is_some()
            || q.since.is_some()
            || q.until.is_some()
        {
            return Err(UiError::invalid("search_query_required", "请使用搜索查询。"));
        }
        if let Some(v) = q.role {
            params["role"] = json!(v);
        }
        for (k, v) in [
            ("seen", q.seen),
            ("flagged", q.flagged),
            ("hasAttachments", q.has_attachments),
            ("excludeTrashSpam", q.exclude_trash_spam),
        ] {
            if let Some(v) = v {
                params[k] = json!(v);
            }
        }
        "listMessageSummaries"
    };
    Ok(Some((method, params)))
}

impl Bridge {
    pub async fn mailbox_profiles(&self) -> Result<Vec<UiProfile>, UiError> {
        let r: ProfilesResult = self.compose_call("listAccountProfiles", json!({})).await?;
        Ok(r.profiles
            .into_iter()
            .filter(|p| p.archived_at.is_none())
            .map(|p| UiProfile {
                id: p.id,
                display_name: p.display_name,
                address: p.address,
                enabled: p.enabled,
            })
            .collect())
    }
    pub async fn mailbox_query(&self, q: MailboxQuery, offset: u64) -> Result<UiPage, UiError> {
        let Some((method, params)) = build_mailbox_query_rpc(q, offset)? else {
            return Ok(UiPage {
                messages: Vec::new(),
                total: 0,
                next_cursor: None,
                prev_cursor: None,
                has_more: false,
            });
        };
        let r: MessageSummariesResult = self.compose_call(method, params).await?;
        let messages: Vec<UiSummary> = r.messages.into_iter().map(UiSummary::from).collect();
        let has_more = r.has_more
            || (r.next_cursor.is_none()
                && offset.saturating_add(messages.len() as u64) < r.total.max(0) as u64);
        Ok(UiPage {
            messages,
            total: r.total,
            next_cursor: r.next_cursor.map(UiSummaryCursor::from),
            prev_cursor: r.prev_cursor.map(UiSummaryCursor::from),
            has_more,
        })
    }
    pub async fn mailbox_thread(
        &self,
        account: String,
        folder: String,
        uid: String,
        offset: u64,
    ) -> Result<UiThread, UiError> {
        #[derive(Deserialize)]
        struct Reply {
            #[serde(rename = "threadId")]
            id: i64,
            messages: Vec<maild_client::MessageSummary>,
            total: i64,
        }
        let r: Reply = self
            .compose_call(
                "getThread",
                json!({"account":account,"folder":folder,"uid":uid,"limit":30,"offset":offset}),
            )
            .await?;
        Ok(UiThread {
            thread_id: r.id,
            messages: r.messages.into_iter().map(UiSummary::from).collect(),
            total: r.total,
        })
    }
    pub async fn mailbox_locate(
        &self,
        account: String,
        folder: String,
        uid: String,
    ) -> Result<UiMessage, UiError> {
        let r: MessageResult = self
            .compose_call(
                "getMessage",
                json!({"account":account,"folder":folder,"uid":uid}),
            )
            .await?;
        Ok(r.into())
    }
    pub async fn mailbox_index(&self) -> Result<UiIndex, UiError> {
        self.compose_call("getSearchIndexStatus", json!({})).await
    }
    pub async fn mailbox_write(&self, r: MailboxWrite) -> Result<UiReceipt, UiError> {
        if r.account.is_empty()
            || r.folder.is_empty()
            || r.uids.is_empty()
            || r.uids.len() > 500
            || r.uids.iter().any(|s| s.is_empty())
        {
            return Err(UiError::invalid("selection_size", "请选择 1 至 500 封同一文件夹的邮件。"));
        }
        let mut params = json!({"account":r.account,"folder":r.folder,"uids":r.uids});
        let method = match r.action.as_str() {
            "mark" => {
                let flag = r
                    .flag
                    .filter(|f| ["seen", "flagged"].contains(&f.as_str()))
                    .ok_or_else(|| UiError::invalid("flag_invalid", "标记无效。"))?;
                let value = r.value.ok_or_else(|| UiError::invalid("flag_value_missing", "缺少标记值。"))?;
                params["flag"] = json!(flag);
                params["value"] = json!(value);
                "markMessages"
            }
            "move" => {
                let target = r
                    .target
                    .filter(|t| !t.is_empty() && t != &r.folder)
                    .ok_or_else(|| UiError::invalid("move_target_required", "请选择其他文件夹。"))?;
                params["target"] = json!(target);
                "moveMessages"
            }
            "delete" => "deleteMessages",
            _ => return Err(UiError::invalid("mailbox_action_unknown", "未知邮箱操作。")),
        };
        self.compose_call(method, params).await
    }
    pub async fn mailbox_activity(
        &self,
        account: Option<String>,
        before_id: Option<i64>,
    ) -> Result<UiActivity, UiError> {
        self.compose_call("listPendingOps",json!({"account":account,"include_settled":true,"summary_only":true,"limit":40,"before_id":before_id})).await
    }
    pub async fn mailbox_resolve(
        &self,
        id: i64,
        resolution: String,
    ) -> Result<UiOperation, UiError> {
        if id <= 0 || !["retry", "discard"].contains(&resolution.as_str()) {
            return Err(UiError::invalid("resolution_invalid", "请选择有效的恢复动作。"));
        }
        #[derive(Deserialize)]
        struct Reply {
            op: UiOperation,
        }
        let r: Reply = self
            .compose_call(
                "resolvePendingOp",
                json!({"id":id,"resolution":resolution,"summary_only":true}),
            )
            .await?;
        Ok(r.op)
    }
}

/// 服务器检索一次最多回多少条给 webview（与 daemon 的 `MAX_SERVER_SEARCH_HITS` 同量级，
/// 这里再兜一道，免得旧/异常后台把一大包摘要塞进 webview）。
const MAX_SERVER_HITS: usize = 200;
const MAX_QUERY_BYTES: usize = 512;

impl Bridge {
    /// 「立即同步」（ADR-0041 决策 4）：敲醒后台收信循环。只敲门，不等同步完成——
    /// 新邮件经状态推送与列表刷新体现。`account = None` = 全部启用账户。
    pub async fn sync_mailbox(&self, account: Option<String>) -> Result<(), UiError> {
        let params = match account.filter(|account| !account.is_empty()) {
            Some(account) => json!({ "account": account }),
            None => json!({}),
        };
        let _: maild_client::SyncMessagesResult =
            self.compose_call("syncMessages", params).await?;
        Ok(())
    }

    pub async fn sync_mailbox_scope(
        &self,
        account: String,
        folder: Option<String>,
    ) -> Result<UiMailboxSyncOutcome, UiError> {
        #[derive(serde::Deserialize)]
        struct Started {
            sync_id: u64,
        }
        let deadline = Instant::now() + maild_client::REQUEST_TIMEOUT;
        let Started { sync_id } = self
            .compose_call(
                "syncMessages",
                json!({ "account": account, "folder": folder, "track": true }),
            )
            .await?;
        wait_for_mailbox_sync(deadline, sync_id, || self.mailbox_sync_status(&account, sync_id))
            .await
    }

    pub async fn mailbox_sync_status(&self, account: &str, sync_id: u64) -> Result<bool, UiError> {
        #[derive(serde::Deserialize)]
        struct Status {
            done: bool,
        }
        let status: Status = self
            .compose_call("syncMessages", json!({ "account": account, "sync_id": sync_id }))
            .await?;
        Ok(status.done)
    }

    /// 在服务器上检索本地缓存窗口之外的历史（`searchMessages` 的 `scope: "server"` 分支）。
    /// 结果只是摘要、不落库；要读全文请接着调 [`Bridge::fetch_server_message`]。
    pub async fn server_search(
        &self,
        account: String,
        folder: String,
        query: String,
    ) -> Result<Vec<UiSummary>, UiError> {
        self.mailbox_server_search(account, folder, query, None, None)
            .await
    }

    /// 带可选 `since` / `until`（按 `sort_at` 秒级边界过滤）的服务器历史检索。
    pub async fn mailbox_server_search(
        &self,
        account: String,
        folder: String,
        query: String,
        since: Option<u64>,
        until: Option<u64>,
    ) -> Result<Vec<UiSummary>, UiError> {
        let query = query.trim().to_string();
        if account.is_empty() || folder.is_empty() || query.is_empty() {
            return Err(UiError::invalid("server_search_required", "请选择账户与文件夹，并输入搜索内容。"));
        }
        if query.len() > MAX_QUERY_BYTES || query.chars().any(char::is_control) {
            return Err(UiError::invalid("server_search_invalid", "搜索内容过长或包含无效字符。"));
        }
        let mut params =
            json!({ "account": account, "folder": folder, "query": query, "scope": "server" });
        for (key, value) in [("since", since), ("until", until)] {
            if let Some(value) = value {
                params[key] = json!(value);
            }
        }
        let result: maild_client::SearchResult =
            self.compose_call("searchMessages", params).await?;
        Ok(result
            .messages
            .into_iter()
            .take(MAX_SERVER_HITS)
            .map(UiSummary::from)
            .collect())
    }

    /// 把一封服务器历史邮件拉回本地库并返回安全详情（不含 `body_html`；HTML 仍只走
    /// `ui_prepare_html` 的隔离文档——拉回后本地已有，隔离文档通道照常可用）。
    /// 服务器上也没有这封信 → `None`。
    pub async fn fetch_server_message(
        &self,
        account: String,
        folder: String,
        uid: String,
    ) -> Result<Option<UiMessage>, UiError> {
        if account.is_empty()
            || folder.is_empty()
            || uid.parse::<u32>().ok().filter(|uid| *uid > 0).is_none()
        {
            return Err(UiError::invalid("message_id_invalid", "邮件标识无效。"));
        }
        match self
            .compose_call::<MessageResult>(
                "fetchServerMessage",
                json!({ "account": account, "folder": folder, "uid": uid }),
            )
            .await
        {
            Ok(result) => Ok(Some(result.into())),
            Err(error) if error.code == crate::UiErrorCode::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// 执行 RFC 8058 一键退订或记录手动退订（v0.6 P3）。
    pub async fn unsubscribe_message(
        &self,
        request: UiUnsubscribeRequest,
    ) -> Result<UiUnsubscribeResult, UiError> {
        validate_message_identity(&request.account, &request.folder, &request.uid)?;
        self.guard("unsubscribeMessage")?;
        let mut params = json!({
            "account": request.account,
            "folder": request.folder,
            "uid": request.uid,
        });
        if request.record_manual {
            params["recordManual"] = json!(true);
        }
        let result: UnsubscribeResult = self
            .handle()
            .request_typed("unsubscribeMessage", params)
            .await
            .map_err(unsubscribe_error)?;
        Ok(UiUnsubscribeResult::from(result))
    }

    /// 静音或取消静音一条邮件所属的整条线程（ADR-0052）。
    pub async fn set_thread_muted(
        &self,
        request: UiSetThreadMutedRequest,
    ) -> Result<UiSetThreadMutedResult, UiError> {
        validate_message_identity(&request.account, &request.folder, &request.uid)?;
        self.guard("setThreadMuted")?;
        let mut params = json!({
            "account": request.account,
            "folder": request.folder,
            "uid": request.uid,
            "muted": request.muted,
        });
        if let Some(archive_existing) = request.archive_existing {
            params["archiveExisting"] = json!(archive_existing);
        }
        let result: SetThreadMutedResult = self
            .handle()
            .request_typed("setThreadMuted", params)
            .await
            .map_err(thread_mute_error)?;
        Ok(UiSetThreadMutedResult::from(result))
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UiMailboxSyncOutcome {
    Complete,
    Background { sync_id: u64 },
}

async fn wait_for_mailbox_sync<F>(
    deadline: Instant,
    sync_id: u64,
    mut status: impl FnMut() -> F,
) -> Result<UiMailboxSyncOutcome, UiError>
where
    F: Future<Output = Result<bool, UiError>>,
{
    match tokio::time::timeout_at(deadline, async {
        loop {
            if status().await? {
                return Ok(UiMailboxSyncOutcome::Complete);
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    })
    .await
    {
        Ok(result) => result,
        Err(_) => Ok(UiMailboxSyncOutcome::Background { sync_id }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn expired_sync_wait_returns_background() {
        let outcome = wait_for_mailbox_sync(Instant::now(), 42, || async { Ok(false) })
            .await
            .unwrap();
        assert_eq!(outcome, UiMailboxSyncOutcome::Background { sync_id: 42 });
        assert_eq!(
            serde_json::to_value(outcome).unwrap(),
            json!({ "background": { "sync_id": 42 } })
        );
    }

    #[tokio::test]
    async fn sync_wait_preserves_poll_errors() {
        let error = wait_for_mailbox_sync(Instant::now() + Duration::from_secs(1), 42, || async {
            Err(UiError::failed(
                "syncMessages",
                "LIST rejected",
                "failed",
                "同步失败",
            ))
        })
        .await
        .unwrap_err();
        assert_eq!(error.message, "同步失败");
    }

    #[test]
    fn non_search_list_forwards_has_attachments_and_exclude_trash_spam() {
        let q: MailboxQuery = serde_json::from_value(json!({
            "has_attachments": true,
            "exclude_trash_spam": true,
            "flagged": true,
            "seen": false,
            "limit": 25
        }))
        .expect("MailboxQuery 应反序列化新字段");
        let (method, params) = build_mailbox_query_rpc(q, 0)
            .expect("非搜索列表应允许 has_attachments 与 exclude_trash_spam")
            .expect("非空账户集应生成 RPC 参数");
        assert_eq!(method, "listMessageSummaries");
        assert_eq!(params["hasAttachments"], json!(true));
        assert_eq!(params["excludeTrashSpam"], json!(true));
        assert_eq!(params["flagged"], json!(true));
        assert_eq!(params["seen"], json!(false));
        assert_eq!(params["limit"], json!(25));
    }

    #[test]
    fn non_search_list_omits_unset_optional_flags_for_backward_compat() {
        let (method, params) = build_mailbox_query_rpc(
            MailboxQuery {
                role: Some("inbox".into()),
                ..Default::default()
            },
            0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(method, "listMessageSummaries");
        assert!(params.get("hasAttachments").is_none());
        assert!(params.get("excludeTrashSpam").is_none());
    }

    #[test]
    fn search_rejects_exclude_trash_spam_and_non_search_still_rejects_text_filters() {
        let err = build_mailbox_query_rpc(
            MailboxQuery {
                search: true,
                exclude_trash_spam: Some(true),
                ..Default::default()
            },
            0,
        )
        .unwrap_err();
        assert_eq!(err.code, crate::UiErrorCode::Invalid);
        assert_eq!(err.reason, "search_with_filter");

        let err = build_mailbox_query_rpc(
            MailboxQuery {
                query: Some("hello".into()),
                ..Default::default()
            },
            0,
        )
        .unwrap_err();
        assert_eq!(err.code, crate::UiErrorCode::Invalid);
        assert_eq!(err.reason, "search_query_required");
    }

    #[test]
    fn declutter_mailbox_requests_enforce_strict_fields_and_identity() {
        let req: UiUnsubscribeRequest = serde_json::from_value(json!({
            "account": "acc",
            "folder": "INBOX",
            "uid": "12"
        }))
        .unwrap();
        assert!(!req.record_manual);
        assert!(serde_json::from_value::<UiUnsubscribeRequest>(json!({
            "account": "acc",
            "folder": "INBOX",
            "uid": "12",
            "url": "https://evil.test"
        }))
        .is_err());

        let mute: UiSetThreadMutedRequest = serde_json::from_value(json!({
            "account": "acc",
            "folder": "INBOX",
            "uid": "12",
            "muted": true,
            "archive_existing": false
        }))
        .unwrap();
        assert!(mute.muted);
        assert_eq!(mute.archive_existing, Some(false));
        assert!(serde_json::from_value::<UiSetThreadMutedRequest>(json!({
            "account": "acc",
            "folder": "INBOX",
            "uid": "12",
            "muted": true,
            "extra": 1
        }))
        .is_err());

        assert_eq!(
            validate_message_identity("", "INBOX", "1").unwrap_err().reason,
            "message_identity_required"
        );
        assert_eq!(
            validate_message_identity("acc", "INBOX\n", "1")
                .unwrap_err()
                .reason,
            "message_identity_required"
        );
    }

    #[test]
    fn declutter_mailbox_results_and_errors_map_all_reason_codes() {
        let unsub_fail = UiUnsubscribeResult::from(UnsubscribeResult {
            ok: false,
            mode: "one_click".into(),
            unsubscribed_at: None,
            target_host: None,
            reason: Some("redirect_requires_browser".into()),
            http_status: None,
        });
        assert_eq!(
            serde_json::to_value(&unsub_fail).unwrap(),
            json!({
                "ok": false,
                "mode": "one_click",
                "reason": "redirect_requires_browser"
            })
        );

        let muted = UiSetThreadMutedResult::from(SetThreadMutedResult {
            ok: true,
            muted: true,
            thread_id: Some(7),
            muted_ref_count: Some(2),
            changed: None,
            archived: 0,
            archive_unavailable: true,
        });
        assert_eq!(
            serde_json::to_value(&muted).unwrap(),
            json!({
                "ok": true,
                "muted": true,
                "thread_id": 7,
                "muted_ref_count": 2,
                "archived": 0,
                "archive_unavailable": true
            })
        );

        let rpc = |code: i64, msg: &str, data: Option<Value>| ClientError {
            kind: ErrorKind::Rpc,
            message: msg.into(),
            rpc_code: Some(code),
            rpc_data: data,
        };
        assert_eq!(
            unsubscribe_error(ClientError::connection("down")).reason,
            "offline"
        );
        assert_eq!(
            unsubscribe_error(rpc(-32601, "not found", None)).reason,
            "declutter_unsupported"
        );
        assert_eq!(
            unsubscribe_error(rpc(-32016, "该方法仅限用户主体", None)).reason,
            "declutter_unsupported"
        );
        assert_eq!(
            unsubscribe_error(rpc(-32016, "missing mailbox_write", None)).reason,
            "denied"
        );
        assert_eq!(
            unsubscribe_error(rpc(-32002, "missing", None)).reason,
            "message_not_cached"
        );
        assert_eq!(
            unsubscribe_error(rpc(
                -32602,
                "bad",
                Some(json!({ "reason": "no_unsubscribe_metadata" }))
            ))
            .reason,
            "no_unsubscribe_metadata"
        );
        assert_eq!(
            unsubscribe_error(rpc(
                -32602,
                "bad",
                Some(json!({ "reason": "one_click_unsupported" }))
            ))
            .reason,
            "one_click_unsupported"
        );
        assert_eq!(
            unsubscribe_error(rpc(-32602, "other", None)).reason,
            "invalid_params"
        );
        assert_eq!(
            unsubscribe_error(rpc(-32603, "boom", None)).reason,
            "unsubscribe_failed"
        );

        assert_eq!(
            thread_mute_error(rpc(-32601, "not found", None)).reason,
            "declutter_unsupported"
        );
        assert_eq!(
            thread_mute_error(rpc(-32016, "该方法仅限用户主体", None)).reason,
            "declutter_unsupported"
        );
        assert_eq!(
            thread_mute_error(rpc(-32016, "missing mailbox_write", None)).reason,
            "denied"
        );
        assert_eq!(
            thread_mute_error(rpc(-32002, "missing", None)).reason,
            "message_not_cached"
        );
    }
}
