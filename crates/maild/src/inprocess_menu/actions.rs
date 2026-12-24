//! Direct in-process triage action dispatcher for the macOS menu bar host (ADR-0051 M2).
//!
//! Runs exclusively on the daemon's existing single-threaded Tokio runtime (`maild-agent-daemon`):
//! - ZERO extra OS threads
//! - ZERO UDS sockets or JSON serialization
//! - ZERO timers or polling loops
//! - Preserves ADR-0051 `InflightGuard` double-click dedup and pointer-only OTP lookup
//!   (recomputed on demand via SQLite RO pool and immediately wrapped in `SecretCode`).

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use cordis::Context;
use maild_client::{MenuSnapshot, OpenIntent};
use tokio::sync::mpsc;

use crate::accounts::Accounts;
use crate::agent_control::ManagedAgentControl;
use crate::events::{emit_mailbox_changed, AgentLifecycleEvents as _};
use crate::frontend::FrontendBroker;
use crate::menu_summary::MenuSummaryHub;
use crate::pending::MessageFlag;
use crate::store::Store;

use super::state::{normalize_folder, SecretCode};

/// Commands dispatched non-blockingly from the AppKit main thread to the daemon Tokio reactor.
#[derive(Debug)]
pub enum InProcessMenuCmd {
    MarkRead {
        account: String,
        folder: String,
        uid: String,
    },
    Archive {
        account: String,
        folder: String,
        uid: String,
        archive_folder: String,
    },
    CopyOtp {
        account: String,
        folder: String,
        uid: String,
    },
    OpenMessage {
        account: String,
        folder: String,
        uid: String,
    },
    OpenFrontend {
        intent: OpenIntent,
    },
    SyncNow,
    OpenBuiltinInbox,
    Quit,
}

/// Immutable updates pushed from the daemon reactor to the AppKit main thread via `dispatch2`.
#[derive(Debug)]
pub enum UiUpdate {
    Snapshot(MenuSnapshot),
    LocalePreference(Vec<String>),
    OtpCode(SecretCode),
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum InflightAction {
    MarkRead,
    Archive,
    CopyOtp,
    OpenMessage,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct InflightKey {
    action: InflightAction,
    account: String,
    folder: String,
    uid: String,
}

struct InflightGuard {
    set: Arc<Mutex<HashSet<InflightKey>>>,
    key: InflightKey,
}

impl InflightGuard {
    fn acquire(set: &Arc<Mutex<HashSet<InflightKey>>>, key: InflightKey) -> Option<Self> {
        let mut guard = set.lock().unwrap_or_else(|e| e.into_inner());
        if guard.insert(key.clone()) {
            Some(Self {
                set: Arc::clone(set),
                key,
            })
        } else {
            None
        }
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        let mut guard = self.set.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.key);
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn wake_account_writes(ctx: &Context, account: &str) {
    let Some(accounts) = ctx.get::<Accounts>() else {
        return;
    };
    for (name, _, receive) in accounts.snapshot() {
        if name == account {
            receive.wake_writes();
        }
    }
}

/// Zero-polling command loop running on the daemon's existing Tokio reactor.
/// Awaits ONLY `cmd_rx.recv()` and `stop.changed()` — zero timers, zero intervals, zero idle CPU.
pub async fn run_command_loop<F>(
    ctx: Context,
    hub: Arc<MenuSummaryHub>,
    mut cmd_rx: mpsc::UnboundedReceiver<InProcessMenuCmd>,
    mut stop: tokio::sync::watch::Receiver<bool>,
    on_update: Arc<F>,
) where
    F: Fn(UiUpdate) + Send + Sync + 'static,
{
    let inflight: Arc<Mutex<HashSet<InflightKey>>> = Arc::new(Mutex::new(HashSet::new()));
    loop {
        tokio::select! {
            _ = stop.changed() => {
                if *stop.borrow() {
                    return;
                }
            }
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    return;
                };
                dispatch_cmd(&ctx, &hub, cmd, &inflight, &on_update);
            }
        }
    }
}

fn dispatch_cmd<F>(
    ctx: &Context,
    hub: &Arc<MenuSummaryHub>,
    cmd: InProcessMenuCmd,
    inflight: &Arc<Mutex<HashSet<InflightKey>>>,
    on_update: &Arc<F>,
) where
    F: Fn(UiUpdate) + Send + Sync + 'static,
{
    match cmd {
        InProcessMenuCmd::MarkRead {
            account,
            folder,
            uid,
        } => {
            let folder = normalize_folder(&folder);
            let key = InflightKey {
                action: InflightAction::MarkRead,
                account: account.clone(),
                folder: folder.clone(),
                uid: uid.clone(),
            };
            let Some(guard) = InflightGuard::acquire(inflight, key) else {
                return;
            };
            let ctx = ctx.clone();
            tokio::spawn(async move {
                let _guard = guard;
                if execute_mark_read(&ctx, account, folder, uid).await.is_err() {
                    crate::diag_log::emit_line("[maild/menu] markRead failed");
                }
            });
        }
        InProcessMenuCmd::Archive {
            account,
            folder,
            uid,
            archive_folder,
        } => {
            if archive_folder.is_empty() {
                return;
            }
            let folder = normalize_folder(&folder);
            let key = InflightKey {
                action: InflightAction::Archive,
                account: account.clone(),
                folder: folder.clone(),
                uid: uid.clone(),
            };
            let Some(guard) = InflightGuard::acquire(inflight, key) else {
                return;
            };
            let ctx = ctx.clone();
            tokio::spawn(async move {
                let _guard = guard;
                if execute_archive(&ctx, account, folder, uid, archive_folder)
                    .await
                    .is_err()
                {
                    crate::diag_log::emit_line("[maild/menu] archive failed");
                }
            });
        }
        InProcessMenuCmd::CopyOtp {
            account,
            folder,
            uid,
        } => {
            let folder = normalize_folder(&folder);
            let key = InflightKey {
                action: InflightAction::CopyOtp,
                account: account.clone(),
                folder: folder.clone(),
                uid: uid.clone(),
            };
            let Some(guard) = InflightGuard::acquire(inflight, key) else {
                return;
            };
            let hub = Arc::clone(hub);
            let on_update = Arc::clone(on_update);
            tokio::spawn(async move {
                let _guard = guard;
                match hub.lookup_otp_code(account, folder, uid).await {
                    Ok(otp) => {
                        if let Some(code) = otp.code.filter(|c| !c.is_empty()) {
                            on_update(UiUpdate::OtpCode(SecretCode::new(code)));
                        }
                    }
                    Err(_) => {
                        crate::diag_log::emit_line("[maild/menu] lookupOtpCode failed");
                    }
                }
            });
        }
        InProcessMenuCmd::OpenMessage {
            account,
            folder,
            uid,
        } => {
            let folder = normalize_folder(&folder);
            let key = InflightKey {
                action: InflightAction::OpenMessage,
                account: account.clone(),
                folder: folder.clone(),
                uid: uid.clone(),
            };
            let Some(guard) = InflightGuard::acquire(inflight, key) else {
                return;
            };
            let ctx = ctx.clone();
            tokio::spawn(async move {
                let _guard = guard;
                let intent = OpenIntent::Message {
                    account,
                    uid,
                    folder: Some(folder),
                };
                if let Some(broker) = ctx.get::<FrontendBroker>() {
                    if broker.open(intent).is_err() {
                        crate::diag_log::emit_line("[maild/menu] openFrontend message failed");
                    }
                }
            });
        }
        InProcessMenuCmd::OpenFrontend { intent } => {
            let ctx = ctx.clone();
            tokio::spawn(async move {
                if let Some(broker) = ctx.get::<FrontendBroker>() {
                    if broker.open(intent).is_err() {
                        crate::diag_log::emit_line("[maild/menu] openFrontend failed");
                    }
                }
            });
        }
        InProcessMenuCmd::SyncNow => {
            if let Some(manager) = ctx.get::<crate::accounts::AccountManager>() {
                manager.user_retry();
            }
            if let Some(accounts) = ctx.get::<Accounts>() {
                for (_, _, receive) in accounts.snapshot() {
                    receive.trigger_sync();
                }
            }
        }
        InProcessMenuCmd::OpenBuiltinInbox => {
            tokio::task::spawn_blocking(|| {
                if maild_client::open_native_recovery().is_err() {
                    crate::diag_log::emit_line("[maild/menu] native recovery entry unavailable");
                }
            });
        }
        InProcessMenuCmd::Quit => {
            if let Some(control) = ctx.get::<ManagedAgentControl>() {
                ctx.emit_agent_stopping();
                control.request_stop();
            }
        }
    }
}

async fn execute_mark_read(
    ctx: &Context,
    account: String,
    folder: String,
    uid: String,
) -> Result<(), String> {
    let store = ctx
        .get::<Store>()
        .ok_or_else(|| "store service unavailable".to_string())?;
    let now = unix_now_secs();
    let acc_q = account.clone();
    let folder_q = folder.clone();
    let uids = vec![uid];
    let queued = tokio::task::spawn_blocking(move || {
        store.queue_flag_receipt(&acc_q, &folder_q, &uids, MessageFlag::Seen, true, now)
    })
    .await
    .map_err(|error| format!("markRead task join error: {error}"))?
    .map_err(|error| format!("markRead queue error: {error}"))?;

    wake_account_writes(ctx, &account);
    if !queued.queued_uids.is_empty() {
        emit_mailbox_changed(
            ctx,
            "folder",
            Some(account),
            (!folder.is_empty()).then_some(folder),
        );
    }
    Ok(())
}

async fn execute_archive(
    ctx: &Context,
    account: String,
    folder: String,
    uid: String,
    archive_folder: String,
) -> Result<(), String> {
    if archive_folder == folder {
        return Err("archive target equals source folder".into());
    }
    let store = ctx
        .get::<Store>()
        .ok_or_else(|| "store service unavailable".to_string())?;
    let now = unix_now_secs();
    let acc_q = account.clone();
    let folder_q = folder.clone();
    let uids = vec![uid];
    let queued = tokio::task::spawn_blocking(move || {
        store.queue_move_receipt(&acc_q, &folder_q, &uids, &archive_folder, now)
    })
    .await
    .map_err(|error| format!("archive task join error: {error}"))?
    .map_err(|error| format!("archive queue error: {error}"))?;

    wake_account_writes(ctx, &account);
    if !queued.queued_uids.is_empty() {
        emit_mailbox_changed(ctx, "account", Some(account), None);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use tokio::sync::oneshot;

    use super::*;
    use crate::events::{MailMessage, OtpDetected, OtpHit};
    use crate::folders::FolderRole;
    use crate::receive::Receive;

    #[tokio::test]
    async fn inprocess_mark_read_archive_copy_otp_and_quit_execute_directly() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("inprocess_menu_test.sqlite3");
        let ctx = Context::new();
        let store = Arc::new(Store::open(db_path.to_str().unwrap()).unwrap());
        ctx.provide::<Store>(store.clone());

        let control = Arc::new(ManagedAgentControl::default());
        ctx.provide::<ManagedAgentControl>(Arc::clone(&control));
        let stopping_seen = Arc::new(AtomicBool::new(false));
        let stopping_flag = Arc::clone(&stopping_seen);
        let _stopping_sub = ctx.on_agent_stopping(move |_| {
            stopping_flag.store(true, Ordering::Release);
        });

        let entries = vec![("main".to_string(), ctx.alloc_realm(), Receive::new("main"))];
        ctx.provide::<Accounts>(Arc::new(Accounts::with_entries(entries)));

        store
            .upsert_folder("main", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        store
            .upsert_folder("main", "Archive", "Archive", Some(FolderRole::Archive))
            .unwrap();

        let now = unix_now_secs();
        for (uid, body) in [
            ("10", "Your verification code is 739104 for login"),
            ("11", "Hello world body"),
        ] {
            store
                .insert_message(&MailMessage {
                    account: "main".into(),
                    uid: uid.into(),
                    folder: "INBOX".into(),
                    folder_role: "inbox".into(),
                    sender: "sender@example.test".into(),
                    subject: format!("Subject {uid}"),
                    body: body.into(),
                    received_at: now,
                    sort_at: now,
                    seen: false,
                    ..Default::default()
                })
                .unwrap();
        }

        let hub = MenuSummaryHub::mount(&ctx);
        let _sub = hub.subscribe_guard();
        // Record OTP pointer only (zero plaintext retained in OtpCache).
        ctx.emit::<OtpDetected>(OtpHit {
            account: "main".into(),
            folder: "INBOX".into(),
            uid: "10".into(),
            code: "739104".into(),
            from: "sender@example.test".into(),
            subject: "Subject 10".into(),
            detected_at: now,
        });

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let (otp_tx, otp_rx) = oneshot::channel::<String>();
        let otp_slot = Arc::new(Mutex::new(Some(otp_tx)));
        let otp_slot_clone = Arc::clone(&otp_slot);

        let task = tokio::spawn(run_command_loop(
            ctx.clone(),
            Arc::clone(&hub),
            cmd_rx,
            stop_rx,
            Arc::new(move |update| {
                if let UiUpdate::OtpCode(code) = update {
                    if let Some(tx) = otp_slot_clone.lock().unwrap().take() {
                        let _ = tx.send(code.as_str().to_string());
                    }
                }
            }),
        ));

        // 1. CopyOtp recomputes on demand via SQLite RO pool and delivers SecretCode.
        cmd_tx
            .send(InProcessMenuCmd::CopyOtp {
                account: "main".into(),
                folder: "INBOX".into(),
                uid: "10".into(),
            })
            .unwrap();
        let code = tokio::time::timeout(Duration::from_secs(5), otp_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(code, "739104");

        // 2. MarkRead updates SQLite locally and queues pending op.
        cmd_tx
            .send(InProcessMenuCmd::MarkRead {
                account: "main".into(),
                folder: "INBOX".into(),
                uid: "10".into(),
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if store
                    .get_message("main", Some("INBOX"), "10")
                    .unwrap()
                    .unwrap()
                    .seen
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        // 3. Archive moves message out of INBOX locally and queues move op.
        cmd_tx
            .send(InProcessMenuCmd::Archive {
                account: "main".into(),
                folder: "INBOX".into(),
                uid: "11".into(),
                archive_folder: "Archive".into(),
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snap = hub.snapshot_for_subscribe().await.unwrap();
                if snap.unread_count == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        // 4. Quit pushes agent/stopping and triggers ManagedAgentControl graceful stop.
        cmd_tx.send(InProcessMenuCmd::Quit).unwrap();
        tokio::time::timeout(Duration::from_secs(5), control.wait())
            .await
            .unwrap();
        assert!(stopping_seen.load(Ordering::Acquire));

        let _ = stop_tx.send(true);
        task.await.unwrap();
    }

    #[test]
    fn inflight_guard_suppresses_concurrent_duplicate_triage_clicks() {
        let set = Arc::new(Mutex::new(HashSet::new()));
        let key = InflightKey {
            action: InflightAction::MarkRead,
            account: "main".into(),
            folder: "INBOX".into(),
            uid: "42".into(),
        };
        let first = InflightGuard::acquire(&set, key.clone()).expect("first acquires");
        assert!(
            InflightGuard::acquire(&set, key.clone()).is_none(),
            "duplicate inflight click must be suppressed"
        );
        drop(first);
        assert!(
            InflightGuard::acquire(&set, key).is_some(),
            "key is released after first completes"
        );
    }
}
