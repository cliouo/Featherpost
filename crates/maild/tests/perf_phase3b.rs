//! Phase 3'B (PR 7) 强制验收门禁测试套件：
//! - 门禁 1：10,000 封邮件（含同秒 `sort_at` 并列）双向 keyset 游标分页（`before` / `after`），
//!   验证精确 `(sort_at DESC, id DESC)` 排序、零重复、零漏行，并校验 `EXPLAIN QUERY PLAN` 命中
//!   v11 覆盖索引且无 `OFFSET` 扫描 / 无 `USE TEMP B-TREE`；
//! - 门禁 2：单次多账户 `accounts: Vec<String>` 查询（`listMessageSummaries` 与 `searchMessages`）
//!   及空集合 `accounts: []` 防退化；
//! - 门禁 3：提交后 `{scope, account, folder, rev}` 失效提示合并（含同文件夹突发合并与 >16 范围折叠为 `"all"`）、
//!   `message/received` 正文上限收紧至 ≤ 2 KiB，以及写操作提交后自动广播 `mailbox/changed`。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use cordis::Context;
use maild::api::{serve_with_origin, RequestOrigin};
use maild::events::{
    MailFiltered, MailMessage, MailboxChanged, MailboxChangedEvent, SummaryCursor,
};
use maild::folders::FolderRole;
use maild::frontend::{FrontendBroker, FrontendConfig};
use maild::plugin_identity::{IdentitySeam, PluginKind};
use maild::store::{Store, SummaryFilter};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

fn make_msg(account: &str, folder: &str, uid: usize, sort_at: u64, subject: &str) -> MailMessage {
    MailMessage {
        account: account.into(),
        folder: folder.into(),
        uid: uid.to_string(),
        sender: format!("sender{uid}@example.test"),
        recipient: "me@example.test".into(),
        subject: subject.into(),
        body: format!("body text {uid} {subject}"),
        snippet: format!("snippet {uid}"),
        received_at: sort_at,
        date_at: Some(sort_at),
        sort_at,
        seen: uid.is_multiple_of(2),
        flagged: uid.is_multiple_of(7),
        ..Default::default()
    }
}

async fn rpc(
    read: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    write: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
    method: &str,
    params: Value,
    id: u64,
) -> Value {
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
    .to_string();
    write.write_all(req.as_bytes()).await.unwrap();
    write.write_all(b"\n").await.unwrap();
    write.flush().await.unwrap();
    loop {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), read.read_line(&mut line))
            .await
            .expect("RPC 超时")
            .expect("读取 RPC 响应失败");
        let v: Value = serde_json::from_str(line.trim()).expect("响应 JSON");
        if v.get("id").and_then(Value::as_u64) == Some(id) {
            return v;
        }
    }
}

#[test]
fn keyset_cursor_pagination_10k_rows_with_ties_has_zero_dups_zero_skips_and_uses_covering_index() {
    let store = Store::open("").unwrap();
    store
        .upsert_folder("acc1", "INBOX", "INBOX", Some(FolderRole::Inbox))
        .unwrap();
    store
        .upsert_folder("acc2", "INBOX", "INBOX", Some(FolderRole::Inbox))
        .unwrap();

    // 插入 10,000 封邮件，每 10 封共享完全相同的 `sort_at` 以严格考验 `(sort_at, id)` 打破平局。
    const TOTAL: usize = 10_000;
    let mut batch = Vec::with_capacity(500);
    for i in 1..=TOTAL {
        let account = if i.is_multiple_of(2) { "acc1" } else { "acc2" };
        let sort_at = 1_700_000_000 + ((i - 1) / 10) as u64;
        batch.push(make_msg(account, "INBOX", i, sort_at, &format!("msg-{i}")));
        if batch.len() == 500 {
            store.insert_messages_batch(&batch).unwrap();
            batch.clear();
        }
    }
    if !batch.is_empty() {
        store.insert_messages_batch(&batch).unwrap();
    }

    // 1. EXPLAIN QUERY PLAN 门禁：单文件夹 / 单账户 / 全库 keyset 必须命中覆盖索引且无 TEMP B-TREE。
    let cursor = Some(SummaryCursor {
        sort_at: 1_700_000_500,
        id: 5000,
    });
    for (label, filter, expected_idx) in [
        (
            "single-folder",
            SummaryFilter {
                account: Some("acc1".into()),
                folder: Some("INBOX".into()),
                ..Default::default()
            },
            "idx_messages_account_folder_sort",
        ),
        (
            "single-account",
            SummaryFilter {
                account: Some("acc1".into()),
                ..Default::default()
            },
            "idx_messages_account_sort",
        ),
        (
            "all-accounts",
            SummaryFilter::default(),
            "idx_messages_sort",
        ),
    ] {
        for (dir, before, after) in [("before", cursor, None), ("after", None, cursor)] {
            let plan = store
                .explain_summary_keyset_plan(&filter, 50, before, after)
                .unwrap();
            let joined = plan.join(" | ");
            assert!(
                joined.contains(expected_idx),
                "{label} ({dir}) must use {expected_idx}, got: {joined}"
            );
            assert!(
                !joined.contains("USE TEMP B-TREE"),
                "{label} ({dir}) must not use TEMP B-TREE, got: {joined}"
            );
            assert!(
                !joined.contains("SCAN m"),
                "{label} ({dir}) must not full-scan messages, got: {joined}"
            );
        }
    }

    // 2. 正向（`before`）遍历全部 10,000 行：200 页 × 50 行，零重复、零遗漏、严格非递增 `sort_at`。
    let filter = SummaryFilter::default();
    let mut forward_keys: Vec<(String, String)> = Vec::with_capacity(TOTAL);
    let mut forward_seen: HashSet<(String, String)> = HashSet::with_capacity(TOTAL);
    let mut before = None;
    let last_cursor_of_all;
    let mut prev_sort_at = u64::MAX;
    let mut pages = 0;

    loop {
        let page = store
            .summary_page_keyset(&filter, 50, before, None)
            .unwrap();
        assert_eq!(page.total, TOTAL as i64);
        pages += 1;
        for msg in &page.messages {
            assert!(
                msg.sort_at <= prev_sort_at,
                "descending sort_at violated: {} > {}",
                msg.sort_at,
                prev_sort_at
            );
            prev_sort_at = msg.sort_at;
            let key = (msg.account.clone(), msg.uid.clone());
            assert!(forward_seen.insert(key.clone()), "duplicate row: {key:?}");
            forward_keys.push(key);
        }
        if !page.has_more {
            last_cursor_of_all = page.next_cursor;
            break;
        }
        assert!(page.next_cursor.is_some());
        before = page.next_cursor;
    }
    assert_eq!(pages, 200);
    assert_eq!(forward_keys.len(), TOTAL);

    // 3. 反向（`after`）从最后一条游标一路翻回顶部：与正向序列逐行完全一致！
    let mut backward_chunks: Vec<Vec<(String, String)>> = Vec::new();
    let mut after = last_cursor_of_all;
    // 先把最后一条自身计入（after 严格大于游标，不包含游标本身）。
    let tail_key = forward_keys.last().unwrap().clone();
    loop {
        let page = store.summary_page_keyset(&filter, 50, None, after).unwrap();
        assert_eq!(page.total, TOTAL as i64);
        if page.messages.is_empty() {
            break;
        }
        backward_chunks.push(
            page.messages
                .iter()
                .map(|m| (m.account.clone(), m.uid.clone()))
                .collect(),
        );
        if !page.has_more {
            break;
        }
        after = page.prev_cursor;
    }
    let mut reconstructed: Vec<(String, String)> = Vec::with_capacity(TOTAL);
    for chunk in backward_chunks.into_iter().rev() {
        reconstructed.extend(chunk);
    }
    reconstructed.push(tail_key);
    assert_eq!(reconstructed, forward_keys);
}

#[tokio::test(flavor = "current_thread")]
async fn multi_account_single_rpc_filters_lists_and_search_and_never_expands_empty_accounts() {
    let ctx = Context::new();
    let store = Arc::new(Store::open("").unwrap());
    for acc in ["a", "b", "c"] {
        store
            .upsert_folder(acc, "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
    }
    store
        .insert_message(&make_msg("a", "INBOX", 1, 300, "invoice alpha"))
        .unwrap();
    store
        .insert_message(&make_msg("b", "INBOX", 2, 200, "invoice beta"))
        .unwrap();
    store
        .insert_message(&make_msg("c", "INBOX", 3, 400, "invoice gamma"))
        .unwrap();
    ctx.provide::<Store>(store);

    let (client, server) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server);
    let server_task = tokio::spawn(serve_with_origin(
        ctx.clone(),
        RequestOrigin::UnixSocket,
        BufReader::new(srv_r),
        srv_w,
    ));
    let (cli_r, mut cli_w) = tokio::io::split(client);
    let mut cli_r = BufReader::new(cli_r);

    // 单次 `listMessageSummaries` 多账户查询仅返回 a + b，不包含 c。
    let list_res = rpc(
        &mut cli_r,
        &mut cli_w,
        "listMessageSummaries",
        json!({ "accounts": ["a", "b"], "role": "inbox", "limit": 50 }),
        1,
    )
    .await;
    assert_eq!(list_res["result"]["total"], 2);
    let list_accounts: Vec<&str> = list_res["result"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["account"].as_str().unwrap())
        .collect();
    assert_eq!(list_accounts, vec!["a", "b"]);
    assert!(list_res["result"]["next_cursor"].is_object());
    assert!(list_res["result"]["prev_cursor"].is_object());

    // 空 `accounts: []` 必须返回空结果，绝不能退化为全库查询。
    let empty_res = rpc(
        &mut cli_r,
        &mut cli_w,
        "listMessageSummaries",
        json!({ "accounts": [], "role": "inbox" }),
        2,
    )
    .await;
    assert_eq!(empty_res["result"]["total"], 0);
    assert!(empty_res["result"]["messages"]
        .as_array()
        .unwrap()
        .is_empty());

    // 单次 `searchMessages` 多账户查询仅命中 a + b，不包含 c。
    let search_res = rpc(
        &mut cli_r,
        &mut cli_w,
        "searchMessages",
        json!({ "accounts": ["a", "b"], "subject": "invoice", "limit": 50 }),
        3,
    )
    .await;
    assert_eq!(search_res["result"]["total"], 2);
    let search_accounts: Vec<&str> = search_res["result"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["account"].as_str().unwrap())
        .collect();
    assert_eq!(search_accounts, vec!["a", "b"]);

    drop(cli_w);
    drop(cli_r);
    let _ = server_task.await;
}

#[tokio::test(flavor = "current_thread")]
async fn frontend_receives_coalesced_mailbox_changed_without_body_and_writes_emit_invalidation() {
    let ctx = Context::new();
    let store = Arc::new(Store::open("").unwrap());
    store
        .upsert_folder("acc1", "INBOX", "INBOX", Some(FolderRole::Inbox))
        .unwrap();
    store
        .insert_message(&make_msg("acc1", "INBOX", 1, 100, "hello"))
        .unwrap();
    ctx.provide::<Store>(store);

    let tmp = tempfile::tempdir().unwrap();
    let frontends_root = tmp.path().join("frontends");
    let pkg_dir = frontends_root.join("org.test.studio");
    std::fs::create_dir_all(&pkg_dir).unwrap();
    std::fs::write(
        pkg_dir.join("frontend.toml"),
        "schema_version = 2\nprotocol_version = 1\nid = \"org.test.studio\"\nname = \"Test Studio\"\nversion = \"1.0.0\"\nlifecycle = \"independent\"\ncapabilities = [\"inbox\"]\npermissions = [\"mailbox_write\"]\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&frontends_root, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&pkg_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(
            pkg_dir.join("frontend.toml"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    let broker = Arc::new(
        FrontendBroker::with_install_root(
            &FrontendConfig {
                default: "org.test.studio".into(),
            },
            Some(&frontends_root),
        )
        .unwrap(),
    );
    ctx.provide::<FrontendBroker>(broker);

    let seam = IdentitySeam::open(tmp.path().join("plugin_auth.toml"));
    seam.reconcile(PluginKind::Frontend, &["org.test.studio"])
        .unwrap();
    let token = seam
        .reveal(PluginKind::Frontend, "org.test.studio")
        .unwrap();
    ctx.provide::<IdentitySeam>(seam);

    let (client, server) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server);
    let server_task = tokio::spawn(serve_with_origin(
        ctx.clone(),
        RequestOrigin::UnixSocket,
        BufReader::new(srv_r),
        srv_w,
    ));
    let (cli_r, mut cli_w) = tokio::io::split(client);
    let mut cli_r = BufReader::new(cli_r);

    // 绑定为 Frontend 主体。
    let auth = rpc(
        &mut cli_r,
        &mut cli_w,
        "authenticate",
        json!({ "token": token }),
        1,
    )
    .await;
    assert!(auth.get("result").is_some(), "auth failed: {auth}");

    // 1. 突发 30 封携带 64 KiB 大正文的 `MailFiltered`：
    //    Frontend 仅收到轻量合并后的 `mailbox/changed`（不含 body，不发送 30 条 64 KiB 帧）。
    for uid in 10..40 {
        let mut msg = make_msg("acc1", "INBOX", uid, 1000 + uid as u64, "burst");
        msg.body = "Z".repeat(64 * 1024);
        ctx.emit::<MailFiltered>(msg);
    }

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), cli_r.read_line(&mut line))
        .await
        .expect("等待 mailbox/changed 超时")
        .expect("读取通知失败");
    let pushed: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(pushed["method"], "mailbox/changed");
    assert_eq!(pushed["params"]["scope"], "folder");
    assert_eq!(pushed["params"]["account"], "acc1");
    assert_eq!(pushed["params"]["folder"], "INBOX");
    assert!(pushed["params"]["rev"].as_u64().unwrap() > 0);
    assert!(pushed["params"].get("body").is_none());
    assert!(
        line.len() < 256,
        "invalidation frame must be tiny, got {} bytes",
        line.len()
    );

    // 2. 超过 16 个不同范围同时失效时自动折叠为 `scope = "all"`，保证控制道 O(1) 内存。
    for i in 0..24 {
        ctx.emit::<MailboxChanged>(MailboxChangedEvent {
            scope: "folder".into(),
            account: Some(format!("acc-{i}")),
            folder: Some("INBOX".into()),
            rev: 1000 + i as u64,
        });
    }
    let mut collapsed = false;
    for _ in 0..24 {
        let mut next = String::new();
        let read =
            tokio::time::timeout(Duration::from_millis(200), cli_r.read_line(&mut next)).await;
        let Ok(Ok(n)) = read else { break };
        if n == 0 {
            break;
        }
        let v: Value = serde_json::from_str(next.trim()).unwrap();
        if v["method"] == "mailbox/changed" && v["params"]["scope"] == "all" {
            collapsed = true;
            assert!(v["params"]["rev"].as_u64().unwrap() >= 1023);
            break;
        }
    }
    assert!(
        collapsed,
        "24 distinct invalidation scopes must collapse to scope='all'"
    );

    // 3. `markMessages` 提交后必须发射 `mailbox/changed`（控制道优先级高于 RPC 响应，可能在应答之前或之后到达）。
    let req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "markMessages",
        "params": {
            "account": "acc1",
            "folder": "INBOX",
            "uids": ["1"],
            "flag": "seen",
            "value": true,
        },
    })
    .to_string();
    cli_w.write_all(req.as_bytes()).await.unwrap();
    cli_w.write_all(b"\n").await.unwrap();
    cli_w.flush().await.unwrap();

    let mut mark_resp: Option<Value> = None;
    let mut write_invalidation: Option<Value> = None;
    for _ in 0..8 {
        if mark_resp.is_some() && write_invalidation.is_some() {
            break;
        }
        let mut raw = String::new();
        tokio::time::timeout(Duration::from_secs(5), cli_r.read_line(&mut raw))
            .await
            .expect("等待 markMessages 响应与 mailbox/changed 超时")
            .expect("读取帧失败");
        let v: Value = serde_json::from_str(raw.trim()).unwrap();
        if v.get("id").and_then(Value::as_u64) == Some(2) {
            mark_resp = Some(v);
        } else if v["method"] == "mailbox/changed"
            && v["params"]["account"] == "acc1"
            && v["params"]["folder"] == "INBOX"
        {
            write_invalidation = Some(v);
        }
    }
    let mark = mark_resp.expect("未收到 markMessages 响应");
    assert_eq!(mark["result"]["queued"], 1);
    let inv = write_invalidation.expect("未收到写后 mailbox/changed");
    assert_eq!(inv["params"]["scope"], "folder");
    assert!(inv["params"]["rev"].as_u64().unwrap() > 0);

    drop(cli_w);
    drop(cli_r);
    let _ = server_task.await;
}

#[test]
fn keyset_cursor_pagination_has_attachments_and_exclude_trash_spam_zero_dups_zero_skips_zero_temp_btree(
) {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("keyset-v06.sqlite3");
    let mut expected_att_visible = 0usize;
    let mut expected_att_all = 0usize;
    {
        let store = Store::open(db_path.to_str().unwrap()).unwrap();
        for acc in ["acc1", "acc2"] {
            store
                .upsert_folder(acc, "INBOX", "INBOX", Some(FolderRole::Inbox))
                .unwrap();
            store
                .upsert_folder(acc, "Sent", "Sent", Some(FolderRole::Sent))
                .unwrap();
            store
                .upsert_folder(acc, "Trash", "Trash", Some(FolderRole::Trash))
                .unwrap();
            store
                .upsert_folder(acc, "Spam", "Spam", Some(FolderRole::Spam))
                .unwrap();
        }

        // 写入 2,000 封邮件（每 8 封同秒 `sort_at` 并列），覆盖普通文件夹 + Trash + Spam。
        let mut batch = Vec::with_capacity(500);
        for i in 1..=2_000usize {
            let acc = if i.is_multiple_of(2) { "acc1" } else { "acc2" };
            let folder = match i % 10 {
                0 => "Trash",
                1 => "Spam",
                2 | 3 => "Sent",
                _ => "INBOX",
            };
            let sort_at = 1_700_000_000 + ((i - 1) / 8) as u64;
            let mut msg = make_msg(acc, folder, i, sort_at, &format!("att-{i}"));
            msg.has_attachments = i.is_multiple_of(7);
            msg.flagged = i.is_multiple_of(13);
            if msg.has_attachments {
                expected_att_all += 1;
                if folder != "Trash" && folder != "Spam" {
                    expected_att_visible += 1;
                }
            }
            batch.push(msg);
            if batch.len() == 500 {
                store.insert_messages_batch(&batch).unwrap();
                batch.clear();
            }
        }
        if !batch.is_empty() {
            store.insert_messages_batch(&batch).unwrap();
        }
    }
    // 重新打开后显式触发启动期后台 `PRAGMA optimize(0x10002)` 刷新 `sqlite_stat1`（冷启动热路径已异步延后）。
    let store = Store::open(db_path.to_str().unwrap()).unwrap();
    assert!(store.run_startup_optimize());
    assert!(expected_att_all > expected_att_visible && expected_att_visible > 100);

    // 1. EXPLAIN QUERY PLAN：全局/单账户 `has_attachments=true + exclude_trash_spam=true` 与 `flagged=true + exclude_trash_spam=true`
    //    在 before/after 双向 keyset 均必须命中部分索引且零 TEMP B-TREE。
    let cursor = Some(SummaryCursor {
        sort_at: 1_700_000_120,
        id: 1000,
    });
    for (label, filter, expected_count_plan, expected_keyset_idx) in [
        (
            "global-attachments-excl",
            SummaryFilter {
                has_attachments: Some(true),
                exclude_trash_spam: true,
                ..Default::default()
            },
            "COVERING INDEX idx_messages_attachments_sort",
            "idx_messages_attachments_sort",
        ),
        (
            "single-account-attachments-excl",
            SummaryFilter {
                account: Some("acc1".into()),
                has_attachments: Some(true),
                exclude_trash_spam: true,
                ..Default::default()
            },
            "COVERING INDEX idx_messages_attachments_sort",
            "idx_messages_attachments_sort",
        ),
        (
            "global-flagged-excl",
            SummaryFilter {
                flagged: Some(true),
                exclude_trash_spam: true,
                ..Default::default()
            },
            "folder_stats",
            "idx_messages_flagged_sort",
        ),
        (
            "single-account-flagged-excl",
            SummaryFilter {
                account: Some("acc1".into()),
                flagged: Some(true),
                exclude_trash_spam: true,
                ..Default::default()
            },
            "folder_stats",
            "idx_messages_flagged_sort",
        ),
    ] {
        let count_plan = store.explain_summary_count_plan(&filter).unwrap().join(" | ");
        assert!(
            count_plan.contains(expected_count_plan),
            "{label} COUNT(*) must use {expected_count_plan}, got: {count_plan}"
        );
        for (dir, before, after) in [("before", cursor, None), ("after", None, cursor)] {
            let plan = store
                .explain_summary_keyset_plan(&filter, 25, before, after)
                .unwrap()
                .join(" | ");
            assert!(
                plan.contains(expected_keyset_idx),
                "{label} ({dir}) must use {expected_keyset_idx}, got: {plan}"
            );
            assert!(
                !plan.contains("USE TEMP B-TREE"),
                "{label} ({dir}) must not use TEMP B-TREE, got: {plan}"
            );
            assert!(
                !plan.contains("SCAN m"),
                "{label} ({dir}) must not full-scan messages, got: {plan}"
            );
        }
    }

    // 2. 正向（`before`）完整遍历 `has_attachments=true, exclude_trash_spam=true`：零重复、零漏行、零 Trash/Spam。
    let filter = SummaryFilter {
        has_attachments: Some(true),
        exclude_trash_spam: true,
        ..Default::default()
    };
    let mut forward_keys: Vec<(String, String)> = Vec::with_capacity(expected_att_visible);
    let mut forward_seen: HashSet<(String, String)> = HashSet::with_capacity(expected_att_visible);
    let mut before = None;
    let last_cursor_of_all;
    let mut prev_sort_at = u64::MAX;

    loop {
        let page = store
            .summary_page_keyset(&filter, 25, before, None)
            .unwrap();
        assert_eq!(page.total, expected_att_visible as i64);
        for msg in &page.messages {
            assert!(msg.has_attachments, "非附件邮件不得出现");
            assert_ne!(msg.folder_role, "trash", "Trash 邮件必须被排除");
            assert_ne!(msg.folder_role, "spam", "Spam 邮件必须被排除");
            assert!(msg.sort_at <= prev_sort_at);
            prev_sort_at = msg.sort_at;
            let key = (msg.account.clone(), msg.uid.clone());
            assert!(forward_seen.insert(key.clone()), "duplicate row: {key:?}");
            forward_keys.push(key);
        }
        if !page.has_more {
            last_cursor_of_all = page.next_cursor;
            break;
        }
        before = page.next_cursor;
    }
    assert_eq!(forward_keys.len(), expected_att_visible);

    // 3. 反向（`after`）从末尾翻回顶部：与正向序列逐行一致。
    let mut backward_chunks: Vec<Vec<(String, String)>> = Vec::new();
    let mut after = last_cursor_of_all;
    let tail_key = forward_keys.last().unwrap().clone();
    loop {
        let page = store.summary_page_keyset(&filter, 25, None, after).unwrap();
        assert_eq!(page.total, expected_att_visible as i64);
        if page.messages.is_empty() {
            break;
        }
        backward_chunks.push(
            page.messages
                .iter()
                .map(|m| (m.account.clone(), m.uid.clone()))
                .collect(),
        );
        if !page.has_more {
            break;
        }
        after = page.prev_cursor;
    }
    let mut reconstructed: Vec<(String, String)> = Vec::with_capacity(expected_att_visible);
    for chunk in backward_chunks.into_iter().rev() {
        reconstructed.extend(chunk);
    }
    reconstructed.push(tail_key);
    assert_eq!(reconstructed, forward_keys);
}

#[tokio::test(flavor = "current_thread")]
async fn list_message_summaries_rpc_accepts_has_attachments_and_exclude_trash_spam() {
    let ctx = Context::new();
    let store = Arc::new(Store::open("").unwrap());
    store
        .upsert_folder("a", "INBOX", "INBOX", Some(FolderRole::Inbox))
        .unwrap();
    store
        .upsert_folder("a", "Trash", "Trash", Some(FolderRole::Trash))
        .unwrap();
    store
        .upsert_folder("a", "Spam", "Spam", Some(FolderRole::Spam))
        .unwrap();
    let mut inbox_att = make_msg("a", "INBOX", 1, 300, "with-att");
    inbox_att.has_attachments = true;
    let inbox_plain = make_msg("a", "INBOX", 2, 250, "plain");
    let mut trash_att = make_msg("a", "Trash", 3, 400, "trash-att");
    trash_att.has_attachments = true;
    let mut spam_att = make_msg("a", "Spam", 4, 350, "spam-att");
    spam_att.has_attachments = true;
    for msg in [inbox_att, inbox_plain, trash_att, spam_att] {
        store.insert_message(&msg).unwrap();
    }
    ctx.provide::<Store>(store);

    let (client, server) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server);
    let server_task = tokio::spawn(serve_with_origin(
        ctx.clone(),
        RequestOrigin::UnixSocket,
        BufReader::new(srv_r),
        srv_w,
    ));
    let (cli_r, mut cli_w) = tokio::io::split(client);
    let mut cli_r = BufReader::new(cli_r);

    let all_att = rpc(
        &mut cli_r,
        &mut cli_w,
        "listMessageSummaries",
        json!({ "hasAttachments": true }),
        1,
    )
    .await;
    assert_eq!(all_att["result"]["total"], 3);

    let clean_att = rpc(
        &mut cli_r,
        &mut cli_w,
        "listMessageSummaries",
        json!({ "hasAttachments": true, "excludeTrashSpam": true }),
        2,
    )
    .await;
    assert_eq!(clean_att["result"]["total"], 1);
    assert_eq!(clean_att["result"]["messages"][0]["uid"], "1");

    let bad_type = rpc(
        &mut cli_r,
        &mut cli_w,
        "listMessageSummaries",
        json!({ "excludeTrashSpam": "yes" }),
        3,
    )
    .await;
    assert!(bad_type.get("error").is_some(), "非布尔 excludeTrashSpam 必须被拒");

    let bad_att = rpc(
        &mut cli_r,
        &mut cli_w,
        "listMessageSummaries",
        json!({ "hasAttachments": 1 }),
        4,
    )
    .await;
    assert!(bad_att.get("error").is_some(), "非布尔 hasAttachments 必须被拒");

    drop(cli_w);
    drop(cli_r);
    let _ = server_task.await;
}
