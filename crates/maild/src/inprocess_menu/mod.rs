//! In-process macOS pure AppKit `NSMenu` host inside `featherpost-agent` (ADR-0051 M2).
//!
//! Runs `NSStatusItem` + `NSMenu` directly on `featherpost-agent`'s existing AppKit main thread
//! and wires snapshots + triage actions directly to `MenuSummaryHub` and `Context` on the
//! daemon's existing single-threaded Tokio runtime (zero second process, zero second Tokio
//! runtime, zero UDS loopback).

pub mod actions;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "macos")]
pub mod pasteboard;
pub mod state;

#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "macos")]
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::time::Duration;

#[cfg(target_os = "macos")]
use cordis::{Context, Disposer};
#[cfg(target_os = "macos")]
use tokio::sync::{mpsc, watch};

#[cfg(target_os = "macos")]
use crate::events::{LocalePreferenceChanged, MenuSnapshotChanged};
#[cfg(target_os = "macos")]
use crate::menu_summary::MenuSummaryHub;

#[cfg(target_os = "macos")]
use self::actions::{run_command_loop, UiUpdate};

/// Mount the in-process macOS `NSStatusItem` + `NSMenu` host onto `ctx`.
///
/// Preconditions (enforced via `MenuPlugin`):
/// - `GuiSessionReady` is provided (main thread has completed `NSApplicationLoad()` + `Accessory`)
/// - `Store` and `MenuSummaryHub` are mounted
/// - Running inside the daemon's Tokio runtime
#[cfg(target_os = "macos")]
pub fn mount_in_process_menu(ctx: &Context) -> Result<Arc<AtomicBool>, String> {
    let runtime = tokio::runtime::Handle::try_current()
        .map_err(|_| "in-process menu requires a Tokio runtime".to_string())?;
    let hub = ctx
        .get::<MenuSummaryHub>()
        .ok_or_else(|| "MenuSummaryHub service not mounted".to_string())?;

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (stop_tx, stop_rx) = watch::channel(false);
    let running = Arc::new(AtomicBool::new(true));

    // 1. Install NSStatusItem + NSMenu on the AppKit main queue.
    macos::install_on_main_thread(cmd_tx);

    // 2. Register Cordis listeners + MenuSubscriberGuard BEFORE snapshot_for_subscribe so no
    //    live update between subscribe and push can be lost; monotonic `rev` prevents reordering.
    let subscriber_guard = hub.subscribe_guard();
    let on_update = Arc::new(macos::dispatch_update_to_main);

    let snap_update = Arc::clone(&on_update);
    let snap_disposer = ctx.on_emit::<MenuSnapshotChanged>(move |snapshot| {
        snap_update(UiUpdate::Snapshot(snapshot));
    });
    let loc_update = Arc::clone(&on_update);
    let loc_disposer = ctx.on_emit::<LocalePreferenceChanged>(move |effective| {
        loc_update(UiUpdate::LocalePreference(effective));
    });

    // 3. Push initial snapshot + run zero-polling command loop on the EXISTING daemon Tokio runtime.
    let initial_hub = Arc::clone(&hub);
    let initial_update = Arc::clone(&on_update);
    let loop_ctx = ctx.clone();
    let loop_hub = Arc::clone(&hub);
    let loop_update = Arc::clone(&on_update);
    let task = runtime.spawn(async move {
        let _guard = subscriber_guard;
        if let Ok(snapshot) = initial_hub.snapshot_for_subscribe().await {
            initial_update(UiUpdate::Snapshot(snapshot));
        }
        run_command_loop(loop_ctx, loop_hub, cmd_rx, stop_rx, loop_update).await;
    });

    // 4. Clean LIFO teardown: dispose Cordis listeners, stop command loop, remove NSStatusItem
    //    on main queue BEFORE StopApplicationOnDrop terminates NSApplication::run().
    let teardown_running = Arc::clone(&running);
    ctx.effect_async(async move {
        for disposer in [snap_disposer, loc_disposer] {
            if let Disposer::Sync(dispose) = disposer {
                dispose();
            }
        }
        let _ = stop_tx.send(true);
        let mut task = task;
        if tokio::time::timeout(Duration::from_secs(2), &mut task)
            .await
            .is_err()
        {
            task.abort();
            let _ = task.await;
        }
        macos::uninstall_on_main_thread().await;
        teardown_running.store(false, Ordering::Release);
    });

    Ok(running)
}
