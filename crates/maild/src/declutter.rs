//! declutter：收件箱落库后统一自动整理编排（ADR-0052）。
//!
//! 被 `receive.rs` 全部 3 条主收件箱投递路径（大邮件选择性抓取、常规 IMAP 抓取、外部 provider 投递）
//! 在 `store.insert_message_returning` 之后、`MailFiltered` 广播之前统一调用。
//!
//! 铁律：
//! 1. 仅在 `is_live_arrival && outcome.inserted && !message.deleted` 时触发（绝不在冷启动、
//!    `UIDVALIDITY` 重建、重复 UID 或次级文件夹同步时误触发）；
//! 2. 静音线程（`outcome.thread_muted`）严格短路扁平规则，且无论是否存在归档文件夹都置
//!    `message.declutter_silent = true`；
//! 3. 任何移出收件箱的动作（静音自动归档、`Archive`、`MoveToFolder`）都必须：
//!    - 置 `message.declutter_silent = true` 静默全部通知（含 OTP）；
//!    - 经 `store.queue_move_receipt` 落盘 `pending_ops` 并唤醒 IMAP 写队列；
//!    - 显式广播 `MailboxChanged(scope = "account")` 刷新 Studio 与 MenuCompanion；
//!    - 返回 `auto_moved = true`，由调用方跳过 `MailFiltered` 避免收件箱 UI 闪烁。

use cordis::Context;

use crate::events::{emit_mailbox_changed, MailMessage};
use crate::inbox_rules::{InboxRulesService, RuleAction};
use crate::pending::MessageFlag;
use crate::receive::Receive;
use crate::store::{InsertOutcome, Store};

/// 落库后整理动作类型（用于诊断与测试断言）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeclutterAction {
    #[default]
    None,
    MutedThreadArchived,
    MutedThreadSilencedNoArchive,
    RuleMarkRead,
    RuleArchived,
    RuleArchiveUnavailable,
    RuleMovedToFolder,
    RuleMoveFolderUnavailable,
    RuleMuteNotify,
}

/// [`apply_post_store`] 的编排结果。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeclutterResult {
    /// 为 `true` 表示邮件已入队移出收件箱且已显式发出 `MailboxChanged(scope="account")`，
    /// 调用方应跳过 `MailFiltered` 广播。
    pub auto_moved: bool,
    pub action: DeclutterAction,
}

/// 敲醒指定账户的 IMAP 写队列（兼容直接持有 `Receive` 与根上下文 `Accounts` 两种路径）。
pub(crate) fn wake_account_writes(ctx: &Context, account: &str, receive: Option<&Receive>) {
    if let Some(receive) = receive {
        receive.wake_writes();
        return;
    }
    if let Some(accounts) = ctx.get::<crate::Accounts>() {
        for (name, _, handle) in accounts.snapshot() {
            if name == account {
                handle.wake_writes();
            }
        }
    }
}

/// 统一 3 路径落库后整理入口：严格在 `insert_message_returning` 之后、`MailFiltered` 之前调用。
pub(crate) fn apply_post_store(
    ctx: &Context,
    store: &Store,
    message: &mut MailMessage,
    outcome: InsertOutcome,
    is_live_arrival: bool,
    now: u64,
    receive: Option<&Receive>,
) -> DeclutterResult {
    if !is_live_arrival || !outcome.inserted || message.deleted {
        return DeclutterResult::default();
    }

    let src_folder = if message.folder.is_empty() {
        "INBOX"
    } else {
        message.folder.as_str()
    };

    // 1. 静音线程优先级最高：严格短路所有扁平规则，且无论有无归档文件夹都必须静默通知。
    if outcome.thread_muted {
        message.declutter_silent = true;
        match store.find_present_archive_folder(&message.account) {
            Ok(Some(archive)) if archive != src_folder => {
                match store.queue_move_receipt(
                    &message.account,
                    src_folder,
                    std::slice::from_ref(&message.uid),
                    &archive,
                    now,
                ) {
                    Ok(receipt) if !receipt.queued_uids.is_empty() => {
                        wake_account_writes(ctx, &message.account, receive);
                        emit_mailbox_changed(ctx, "account", Some(message.account.clone()), None);
                        return DeclutterResult {
                            auto_moved: true,
                            action: DeclutterAction::MutedThreadArchived,
                        };
                    }
                    Ok(_) => {}
                    Err(error) => {
                        crate::diag_log::emit_line(&format!(
                            "[maild/declutter] 账户 {}: 静音线程自动归档入队失败: {error}",
                            message.account
                        ));
                    }
                }
            }
            Ok(_) => {}
            Err(error) => {
                crate::diag_log::emit_line(&format!(
                    "[maild/declutter] 账户 {}: 查询归档文件夹失败: {error}",
                    message.account
                ));
            }
        }
        return DeclutterResult {
            auto_moved: false,
            action: DeclutterAction::MutedThreadSilencedNoArchive,
        };
    }

    // 2. 扁平规则（First-Match-Wins，内存 RwLock 零 SQLite 锁）。
    let Some(rules) = ctx.get::<InboxRulesService>() else {
        return DeclutterResult::default();
    };
    let Some(action) = rules.match_first(&message.account, &message.sender, &message.subject)
    else {
        return DeclutterResult::default();
    };

    match action {
        RuleAction::MarkRead => {
            message.declutter_silent = true;
            if !message.seen {
                match store.queue_flag_receipt(
                    &message.account,
                    src_folder,
                    std::slice::from_ref(&message.uid),
                    MessageFlag::Seen,
                    true,
                    now,
                ) {
                    Ok(receipt) if !receipt.queued_uids.is_empty() => {
                        message.seen = true;
                        wake_account_writes(ctx, &message.account, receive);
                        emit_mailbox_changed(
                            ctx,
                            "folder",
                            Some(message.account.clone()),
                            Some(src_folder.to_string()),
                        );
                    }
                    Ok(_) => {
                        message.seen = true;
                    }
                    Err(error) => {
                        crate::diag_log::emit_line(&format!(
                            "[maild/declutter] 账户 {}: 规则标记已读入队失败: {error}",
                            message.account
                        ));
                    }
                }
            }
            DeclutterResult {
                auto_moved: false,
                action: DeclutterAction::RuleMarkRead,
            }
        }
        RuleAction::Archive => {
            message.declutter_silent = true;
            match store.find_present_archive_folder(&message.account) {
                Ok(Some(archive)) if archive != src_folder => {
                    match store.queue_move_receipt(
                        &message.account,
                        src_folder,
                        std::slice::from_ref(&message.uid),
                        &archive,
                        now,
                    ) {
                        Ok(receipt) if !receipt.queued_uids.is_empty() => {
                            wake_account_writes(ctx, &message.account, receive);
                            emit_mailbox_changed(
                                ctx,
                                "account",
                                Some(message.account.clone()),
                                None,
                            );
                            return DeclutterResult {
                                auto_moved: true,
                                action: DeclutterAction::RuleArchived,
                            };
                        }
                        Ok(_) => {}
                        Err(error) => {
                            crate::diag_log::emit_line(&format!(
                                "[maild/declutter] 账户 {}: 规则自动归档入队失败: {error}",
                                message.account
                            ));
                        }
                    }
                }
                Ok(_) => {
                    crate::diag_log::emit_line(&format!(
                        "[maild/declutter] 账户 {}: 缺少归档文件夹，跳过规则自动归档（保留在收件箱并静默通知）",
                        message.account
                    ));
                }
                Err(error) => {
                    crate::diag_log::emit_line(&format!(
                        "[maild/declutter] 账户 {}: 查询归档文件夹失败: {error}",
                        message.account
                    ));
                }
            }
            DeclutterResult {
                auto_moved: false,
                action: DeclutterAction::RuleArchiveUnavailable,
            }
        }
        RuleAction::MoveToFolder { folder } => {
            message.declutter_silent = true;
            if folder != src_folder {
                match store.is_folder_present(&message.account, &folder) {
                    Ok(true) => {
                        match store.queue_move_receipt(
                            &message.account,
                            src_folder,
                            std::slice::from_ref(&message.uid),
                            &folder,
                            now,
                        ) {
                            Ok(receipt) if !receipt.queued_uids.is_empty() => {
                                wake_account_writes(ctx, &message.account, receive);
                                emit_mailbox_changed(
                                    ctx,
                                    "account",
                                    Some(message.account.clone()),
                                    None,
                                );
                                return DeclutterResult {
                                    auto_moved: true,
                                    action: DeclutterAction::RuleMovedToFolder,
                                };
                            }
                            Ok(_) => {}
                            Err(error) => {
                                crate::diag_log::emit_line(&format!(
                                    "[maild/declutter] 账户 {}: 规则自动移动入队失败: {error}",
                                    message.account
                                ));
                            }
                        }
                    }
                    Ok(false) => {
                        crate::diag_log::emit_line(&format!(
                            "[maild/declutter] 账户 {}: 规则目标文件夹不存在或已删除，跳过自动移动",
                            message.account
                        ));
                    }
                    Err(error) => {
                        crate::diag_log::emit_line(&format!(
                            "[maild/declutter] 账户 {}: 校验目标文件夹失败: {error}",
                            message.account
                        ));
                    }
                }
            }
            DeclutterResult {
                auto_moved: false,
                action: DeclutterAction::RuleMoveFolderUnavailable,
            }
        }
        RuleAction::MuteNotify => {
            message.declutter_silent = true;
            DeclutterResult {
                auto_moved: false,
                action: DeclutterAction::RuleMuteNotify,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use cordis::Plugin as _;

    use super::*;
    use crate::events::{MailFiltered, MailboxChanged, MailboxChangedEvent};
    use crate::folders::FolderRole;
    use crate::inbox_rules::{InboxRule, RuleMatchKind};
    use crate::notify::Notifier;
    use crate::otp::{OtpConfig, OtpPlugin};
    use crate::pending::OpKind;
    use crate::rules::{RulesConfig, RulesPlugin};

    fn setup_notify_stack(ctx: &Context, store: Arc<Store>) -> Arc<Notifier> {
        let notifier = Arc::new(Notifier::new("dev-log").unwrap());
        ctx.provide::<Store>(store);
        ctx.provide::<Notifier>(Arc::clone(&notifier));
        ctx.provide::<RulesConfig>(Arc::new(RulesConfig {
            show_sensitive: true,
            notify_new_mail: true,
            ..RulesConfig::default()
        }));
        RulesPlugin::new(&RulesConfig::default()).apply(ctx).unwrap();
        ctx.provide::<OtpConfig>(Arc::new(OtpConfig::default()));
        OtpPlugin.apply(ctx).unwrap();
        notifier
    }

    fn fresh_msg(account: &str, uid: &str, sender: &str, subject: &str, body: &str) -> MailMessage {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        MailMessage {
            account: account.into(),
            folder: "INBOX".into(),
            folder_role: "inbox".into(),
            uid: uid.into(),
            sender: sender.into(),
            subject: subject.into(),
            body: body.into(),
            received_at: now,
            date_at: Some(now),
            sort_at: now,
            ..Default::default()
        }
    }

    #[test]
    fn guards_skip_cold_start_duplicates_and_deleted() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        store
            .upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        store
            .upsert_folder("acc", "Archive", "Archive", Some(FolderRole::Archive))
            .unwrap();
        let rules = Arc::new(InboxRulesService::ephemeral());
        rules
            .set_rules(
                vec![InboxRule {
                    id: "r1".into(),
                    enabled: true,
                    account: None,
                    match_kind: RuleMatchKind::Domain,
                    pattern: "news.test".into(),
                    action: RuleAction::Archive,
                }],
                None,
            )
            .unwrap();
        ctx.provide::<InboxRulesService>(rules);

        let mut m1 = fresh_msg("acc", "1", "a@news.test", "Hi", "body");
        let o1 = store.insert_message_returning(&m1).unwrap();
        // 冷启动（is_live_arrival = false）绝不触发。
        let r1 = apply_post_store(&ctx, &store, &mut m1, o1, false, 1000, None);
        assert_eq!(r1, DeclutterResult::default());
        assert!(!m1.declutter_silent);

        // 重复落库（inserted = false）绝不触发。
        let o_dup = store.insert_message_returning(&m1).unwrap();
        assert!(!o_dup.inserted);
        let r2 = apply_post_store(&ctx, &store, &mut m1, o_dup, true, 1001, None);
        assert_eq!(r2, DeclutterResult::default());

        // 已删除消息（deleted = true）绝不触发。
        let mut m3 = fresh_msg("acc", "3", "a@news.test", "Del", "body");
        m3.deleted = true;
        let o3 = store.insert_message_returning(&m3).unwrap();
        let r3 = apply_post_store(&ctx, &store, &mut m3, o3, true, 1002, None);
        assert_eq!(r3, DeclutterResult::default());
        assert!(store.list_pending_ops(Some("acc"), false, 100).unwrap().is_empty());
    }

    #[test]
    fn muted_thread_short_circuits_rules_and_silences_otp_and_mail_notify() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        store
            .upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        store
            .upsert_folder("acc", "Archive", "Archive", Some(FolderRole::Archive))
            .unwrap();
        store
            .upsert_folder("acc", "Custom", "Custom", None)
            .unwrap();
        let notifier = setup_notify_stack(&ctx, Arc::clone(&store));

        // 挂一条会把所有信移到 Custom 的扁平规则，验证静音线程短路它。
        let rules = Arc::new(InboxRulesService::ephemeral());
        rules
            .set_rules(
                vec![InboxRule {
                    id: "move_custom".into(),
                    enabled: true,
                    account: Some("acc".into()),
                    match_kind: RuleMatchKind::Domain,
                    pattern: "example.test".into(),
                    action: RuleAction::MoveToFolder {
                        folder: "Custom".into(),
                    },
                }],
                None,
            )
            .unwrap();
        ctx.provide::<InboxRulesService>(rules);

        let changed = Arc::new(Mutex::new(Vec::<MailboxChangedEvent>::new()));
        let changed_c = Arc::clone(&changed);
        let _chg = ctx.on_emit::<MailboxChanged>(move |ev| changed_c.lock().unwrap().push(ev));

        // 根消息入库并静音线程。
        let mut root = fresh_msg("acc", "1", "a@example.test", "Thread", "hello");
        root.message_id = "root@example.test".into();
        store.insert_message_returning(&root).unwrap();
        assert!(store.mute_thread("acc", "INBOX", "1", 1000).unwrap().found);

        // 静音线程的新回复（内含验证码）：应走静音自动归档到 Archive（非 Custom），显式发 MailboxChanged，静默通知。
        let mut reply = fresh_msg(
            "acc",
            "2",
            "b@example.test",
            "Re: Thread",
            "Your verification code is 654321",
        );
        reply.message_id = "reply@example.test".into();
        reply.in_reply_to = "root@example.test".into();
        let outcome = store.insert_message_returning(&reply).unwrap();
        assert!(outcome.thread_muted);
        let res = apply_post_store(&ctx, &store, &mut reply, outcome, true, 1001, None);
        assert_eq!(res.action, DeclutterAction::MutedThreadArchived);
        assert!(res.auto_moved);
        assert!(reply.declutter_silent);

        let ops = store.list_pending_ops(Some("acc"), false, 100).unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].kind, OpKind::Move);
        assert!(ops[0].payload.contains("Archive"), "{}", ops[0].payload);
        assert!(
            changed
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.scope == "account" && e.account.as_deref() == Some("acc")),
            "auto_moved 必须显式广播 MailboxChanged(scope=account)"
        );
        assert!(notifier.sent().is_empty(), "auto_moved 跳过 MailFiltered，无通知");
    }

    #[test]
    fn muted_thread_without_archive_still_silences_both_general_and_otp_notifications() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        store
            .upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        let notifier = setup_notify_stack(&ctx, Arc::clone(&store));

        let mut root = fresh_msg("acc", "1", "a@example.test", "Thread", "hello");
        root.message_id = "root2@example.test".into();
        store.insert_message_returning(&root).unwrap();
        assert!(store.mute_thread("acc", "INBOX", "1", 1000).unwrap().found);

        // 1. 含验证码的静音线程回复：无 Archive 文件夹，留在收件箱并照常发 MailFiltered，但 OTP 通知必须静默！
        let mut otp_reply = fresh_msg(
            "acc",
            "2",
            "b@example.test",
            "Re: Thread",
            "Your verification code is 889900",
        );
        otp_reply.message_id = "reply2@example.test".into();
        otp_reply.in_reply_to = "root2@example.test".into();
        let o1 = store.insert_message_returning(&otp_reply).unwrap();
        let r1 = apply_post_store(&ctx, &store, &mut otp_reply, o1, true, 1001, None);
        assert_eq!(r1.action, DeclutterAction::MutedThreadSilencedNoArchive);
        assert!(!r1.auto_moved);
        assert!(otp_reply.declutter_silent);
        ctx.emit::<MailFiltered>(otp_reply);
        assert!(notifier.sent().is_empty(), "OTP 通知必须被 declutter_silent 静默");

        // 2. 普通邮件静音线程回复：普适新邮件通知也必须静默！
        let mut normal_reply = fresh_msg(
            "acc",
            "3",
            "c@example.test",
            "Re: Thread",
            "Just checking in on this thread",
        );
        normal_reply.message_id = "reply3@example.test".into();
        normal_reply.in_reply_to = "root2@example.test".into();
        let o2 = store.insert_message_returning(&normal_reply).unwrap();
        let r2 = apply_post_store(&ctx, &store, &mut normal_reply, o2, true, 1002, None);
        assert!(!r2.auto_moved);
        assert!(normal_reply.declutter_silent);
        ctx.emit::<MailFiltered>(normal_reply);
        assert!(notifier.sent().is_empty(), "普适新邮件通知必须被 declutter_silent 静默");

        // 3. 取消静音后，新回复恢复正常通知！
        assert!(store.unmute_thread("acc", "INBOX", "1").unwrap());
        let mut unmuted_reply = fresh_msg(
            "acc",
            "4",
            "d@example.test",
            "Re: Thread",
            "Unmuted normal message",
        );
        unmuted_reply.message_id = "reply4@example.test".into();
        unmuted_reply.in_reply_to = "root2@example.test".into();
        let o3 = store.insert_message_returning(&unmuted_reply).unwrap();
        assert!(!o3.thread_muted);
        let r3 = apply_post_store(&ctx, &store, &mut unmuted_reply, o3, true, 1003, None);
        assert_eq!(r3, DeclutterResult::default());
        assert!(!unmuted_reply.declutter_silent);
        ctx.emit::<MailFiltered>(unmuted_reply);
        assert_eq!(notifier.sent().len(), 1, "取消静音后应恢复正常通知");
    }

    #[test]
    fn all_flat_rule_actions_and_missing_folder_degradation() {
        let ctx = Context::new();
        let store = Arc::new(Store::open("").unwrap());
        store
            .upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        store
            .upsert_folder("acc", "Receipts", "Receipts", None)
            .unwrap();
        // 创建一个已从服务器移除（present = 0）的文件夹。
        store
            .upsert_folder("acc", "Gone", "Gone", None)
            .unwrap();
        store
            .mark_absent_folders("acc", &["INBOX".to_string(), "Receipts".to_string()])
            .unwrap();

        let notifier = setup_notify_stack(&ctx, Arc::clone(&store));
        let rules = Arc::new(InboxRulesService::ephemeral());
        rules
            .set_rules(
                vec![
                    InboxRule {
                        id: "mr".into(),
                        enabled: true,
                        account: None,
                        match_kind: RuleMatchKind::Sender,
                        pattern: "read@t.test".into(),
                        action: RuleAction::MarkRead,
                    },
                    InboxRule {
                        id: "mv_ok".into(),
                        enabled: true,
                        account: Some("acc".into()),
                        match_kind: RuleMatchKind::Sender,
                        pattern: "bill@t.test".into(),
                        action: RuleAction::MoveToFolder {
                            folder: "Receipts".into(),
                        },
                    },
                    InboxRule {
                        id: "mv_gone".into(),
                        enabled: true,
                        account: Some("acc".into()),
                        match_kind: RuleMatchKind::Sender,
                        pattern: "gone@t.test".into(),
                        action: RuleAction::MoveToFolder {
                            folder: "Gone".into(),
                        },
                    },
                    InboxRule {
                        id: "arch_missing".into(),
                        enabled: true,
                        account: None,
                        match_kind: RuleMatchKind::Sender,
                        pattern: "arch@t.test".into(),
                        action: RuleAction::Archive,
                    },
                    InboxRule {
                        id: "mute".into(),
                        enabled: true,
                        account: None,
                        match_kind: RuleMatchKind::Sender,
                        pattern: "quiet@t.test".into(),
                        action: RuleAction::MuteNotify,
                    },
                ],
                None,
            )
            .unwrap();
        ctx.provide::<InboxRulesService>(rules);

        let changed = Arc::new(Mutex::new(Vec::<MailboxChangedEvent>::new()));
        let changed_c = Arc::clone(&changed);
        let _chg = ctx.on_emit::<MailboxChanged>(move |ev| changed_c.lock().unwrap().push(ev));

        // 1. MarkRead：入队 Seen 标记 + 更新 message.seen + 静默 OTP/普适通知。
        let mut m1 = fresh_msg("acc", "1", "read@t.test", "Notice", "Verification code 112233");
        let o1 = store.insert_message_returning(&m1).unwrap();
        let r1 = apply_post_store(&ctx, &store, &mut m1, o1, true, 2000, None);
        assert_eq!(r1.action, DeclutterAction::RuleMarkRead);
        assert!(!r1.auto_moved);
        assert!(m1.seen);
        assert!(m1.declutter_silent);
        ctx.emit::<MailFiltered>(m1);
        assert!(notifier.sent().is_empty());

        // 2. MoveToFolder（存在）：入队 Move + auto_moved = true + 显式 MailboxChanged(account)。
        let mut m2 = fresh_msg("acc", "2", "bill@t.test", "Invoice", "Paid");
        let o2 = store.insert_message_returning(&m2).unwrap();
        let r2 = apply_post_store(&ctx, &store, &mut m2, o2, true, 2001, None);
        assert_eq!(r2.action, DeclutterAction::RuleMovedToFolder);
        assert!(r2.auto_moved);
        assert!(m2.declutter_silent);
        assert!(changed
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.scope == "account" && e.account.as_deref() == Some("acc")));

        // 3. MoveToFolder（目标已删除 present = 0）：安全跳过、不入队 doomed op、仍静默通知。
        let ops_before = store.list_pending_ops(Some("acc"), false, 100).unwrap().len();
        let mut m3 = fresh_msg("acc", "3", "gone@t.test", "Old folder", "Code 445566 verify");
        let o3 = store.insert_message_returning(&m3).unwrap();
        let r3 = apply_post_store(&ctx, &store, &mut m3, o3, true, 2002, None);
        assert_eq!(r3.action, DeclutterAction::RuleMoveFolderUnavailable);
        assert!(!r3.auto_moved);
        assert!(m3.declutter_silent);
        assert_eq!(store.list_pending_ops(Some("acc"), false, 100).unwrap().len(), ops_before);
        ctx.emit::<MailFiltered>(m3);
        assert!(notifier.sent().is_empty());

        // 4. Archive（无 Archive 文件夹）：安全跳过、不入队、仍静默通知。
        let mut m4 = fresh_msg("acc", "4", "arch@t.test", "Newsletter", "Deals");
        let o4 = store.insert_message_returning(&m4).unwrap();
        let r4 = apply_post_store(&ctx, &store, &mut m4, o4, true, 2003, None);
        assert_eq!(r4.action, DeclutterAction::RuleArchiveUnavailable);
        assert!(!r4.auto_moved);
        assert!(m4.declutter_silent);
        assert_eq!(store.list_pending_ops(Some("acc"), false, 100).unwrap().len(), ops_before);
        ctx.emit::<MailFiltered>(m4);
        assert!(notifier.sent().is_empty());

        // 5. MuteNotify：留在收件箱且未读、0 新增 op、静默 OTP 与普适通知。
        let mut m5 = fresh_msg("acc", "5", "quiet@t.test", "Quiet", "Your OTP code is 778899");
        let o5 = store.insert_message_returning(&m5).unwrap();
        let r5 = apply_post_store(&ctx, &store, &mut m5, o5, true, 2004, None);
        assert_eq!(r5.action, DeclutterAction::RuleMuteNotify);
        assert!(!r5.auto_moved);
        assert!(!m5.seen);
        assert!(m5.declutter_silent);
        assert_eq!(store.list_pending_ops(Some("acc"), false, 100).unwrap().len(), ops_before);
        ctx.emit::<MailFiltered>(m5);
        assert!(notifier.sent().is_empty());
    }
}
