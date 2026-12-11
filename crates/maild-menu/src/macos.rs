use std::cell::{Cell, OnceCell, RefCell};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dispatch2::DispatchQueue;
use maild_client::{discover_endpoint, DiscoveryOptions, Endpoint, OpenIntent, RpcClient};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, sel, AnyThread, ClassType, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationDelegate, NSCellImagePosition, NSFont, NSFontWeightMedium, NSImage,
    NSMenu, NSMenuDelegate, NSMenuItem, NSRunningApplication, NSStatusBar, NSStatusItem,
    NSVariableStatusItemLength, NSWorkspace, NSWorkspaceDidWakeNotification,
};
use objc2_foundation::{
    MainThreadMarker, NSData, NSLocale, NSNotification, NSObject, NSObjectProtocol, NSString,
};
use tokio::runtime::{Builder, Handle};
use tokio::sync::mpsc;

use crate::locale::resolve;
use crate::pasteboard;
use crate::state::{MenuAction, MenuState, MenuTopSection};
use crate::subscriber::{run_subscriber, SubscriberCmd, UiUpdate};

#[used]
static MENU_ID_CONTRACT: &str = maild_brand::menu_id_contract!();

/// The RPC + subscriber worker runs on a single current-thread runtime pinned to one small
/// background thread (zero extra OS threads, no idle worker pool, no blocking-pool threads).
const RPC_THREAD_STACK_BYTES: usize = 256 * 1024;

/// Upper bound for the `stopManagedAgent` round trip; a wedged daemon must not wedge "Quit".
const STOP_REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
/// After asking the Agent to stop, it reaps this process ~350ms later during teardown. If we are
/// still alive after this grace period (e.g. the Agent was not running), exit ourselves.
const SELF_EXIT_GRACE: Duration = Duration::from_millis(600);

/// Status item glyph: the brand envelope-and-feather as a vector template PDF (18 pt tall).
/// Regenerate with `swift scripts/render-menu-bar-icon.swift assets/brand/menubar-template.pdf`.
static STATUS_ICON_PDF: &[u8] = include_bytes!("../../../assets/brand/menubar-template.pdf");

thread_local! {
    /// Main-thread-only handle to the live `MenuDelegate`, read by `DispatchQueue::main().exec_async`
    /// callbacks pushed from the `"maild-menu-rpc"` background thread.
    static MAIN_DELEGATE: RefCell<Option<Retained<MenuDelegate>>> = const { RefCell::new(None) };
}

struct MenuDelegateIvars {
    runtime: Handle,
    cmd_tx: mpsc::UnboundedSender<SubscriberCmd>,
    status_item: OnceCell<Retained<NSStatusItem>>,
    menu: OnceCell<Retained<NSMenu>>,
    quitting: Cell<bool>,
    /// Tracks whether the status item's NSMenu is currently open; never mutate NSMenu while true.
    menu_is_open: Cell<bool>,
    /// Cached snapshot, connection mode, and negotiated locale updated via `dispatch2` on main thread.
    state: RefCell<MenuState>,
    /// Dynamic item actions indexed by `NSMenuItem::tag()`, rebuilt strictly inside `menuNeedsUpdate:`.
    actions: RefCell<Vec<MenuAction>>,
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = MenuDelegateIvars]
    struct MenuDelegate;

    unsafe impl NSObjectProtocol for MenuDelegate {}

    unsafe impl NSApplicationDelegate for MenuDelegate {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _notification: &NSNotification) {
            self.install_menu();
        }
    }

    unsafe impl NSMenuDelegate for MenuDelegate {
        /// AppKit calls this right before opening the menu: render in 0ms from cached state
        /// (zero synchronous IPC, zero timers — 5-minute OTP expiry is checked on the spot).
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            if self.ivars().menu_is_open.get() {
                return;
            }
            menu.removeAllItems();
            self.populate(menu);
        }

        #[unsafe(method(menuWillOpen:))]
        fn menu_will_open(&self, _menu: &NSMenu) {
            self.ivars().menu_is_open.set(true);
        }

        #[unsafe(method(menuDidClose:))]
        fn menu_did_close(&self, _menu: &NSMenu) {
            self.ivars().menu_is_open.set(false);
        }
    }

    impl MenuDelegate {
        #[unsafe(method(workspaceDidWake:))]
        fn workspace_did_wake(&self, _notification: &NSNotification) {
            let _ = self.ivars().cmd_tx.send(SubscriberCmd::Wake);
        }

        #[unsafe(method(handleDynamicAction:))]
        fn handle_dynamic_action(&self, sender: Option<&AnyObject>) {
            let Some(item) = sender.and_then(|obj| obj.downcast_ref::<NSMenuItem>()) else {
                return;
            };
            let Ok(index) = usize::try_from(item.tag()) else {
                return;
            };
            let action = self.ivars().actions.borrow().get(index).cloned();
            if let Some(action) = action {
                self.dispatch_menu_action(action);
            }
        }

        #[unsafe(method(openInbox:))]
        fn open_inbox(&self, _sender: Option<&AnyObject>) {
            self.submit(OpenIntent::Inbox { account: None });
        }

        #[unsafe(method(syncMail:))]
        fn sync_mail(&self, _sender: Option<&AnyObject>) {
            let _ = self.ivars().cmd_tx.send(SubscriberCmd::SyncNow);
        }

        #[unsafe(method(openCompose:))]
        fn open_compose(&self, _sender: Option<&AnyObject>) {
            self.submit(OpenIntent::Compose);
        }

        #[unsafe(method(openSettings:))]
        fn open_settings(&self, _sender: Option<&AnyObject>) {
            self.submit(OpenIntent::Settings);
        }

        #[unsafe(method(openBackground:))]
        fn open_background(&self, _sender: Option<&AnyObject>) {
            self.submit(OpenIntent::Background);
        }

        #[unsafe(method(openBuiltinInbox:))]
        fn open_builtin_inbox(&self, _sender: Option<&AnyObject>) {
            // Direct fixed-bundle entry works even when the daemon/socket is unavailable.
            if maild_client::open_native_recovery().is_err() {
                maild_client::diag_log::emit_line("[maild-menu] native recovery entry unavailable");
            }
        }

        #[unsafe(method(quitApp:))]
        fn quit_app(&self, _sender: Option<&AnyObject>) {
            self.quit_all();
        }
    }
);

impl MenuDelegate {
    fn new(mtm: MainThreadMarker) -> Result<Retained<Self>, String> {
        let runtime = spawn_rpc_runtime()?;
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let initial_locale = resolve(None, system_languages);

        let this = Self::alloc(mtm).set_ivars(MenuDelegateIvars {
            runtime: runtime.clone(),
            cmd_tx,
            status_item: OnceCell::new(),
            menu: OnceCell::new(),
            quitting: Cell::new(false),
            menu_is_open: Cell::new(false),
            state: RefCell::new(MenuState::new(initial_locale)),
            actions: RefCell::new(Vec::new()),
        });
        // SAFETY: NSObject's init signature is correct and all ivars are initialized.
        let delegate: Retained<Self> = unsafe { msg_send![super(this), init] };

        runtime.spawn(run_subscriber(
            || discover_endpoint(&DiscoveryOptions::default()).ok(),
            cmd_rx,
            dispatch_update_to_main,
        ));

        Ok(delegate)
    }

    fn install_menu(&self) {
        let mtm = self.mtm();
        let status_item =
            NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        if let Some(button) = status_item.button(mtm) {
            // SAFETY: `NSFontWeightMedium` is a valid AppKit static constant.
            let font =
                NSFont::monospacedDigitSystemFontOfSize_weight(12.0, unsafe { NSFontWeightMedium });
            button.setFont(Some(&font));
            match status_icon() {
                Some(icon) => {
                    button.setImage(Some(&icon));
                    button.setImagePosition(NSCellImagePosition::ImageOnly);
                    button.setTitle(&NSString::new());
                }
                None => button.setTitle(&NSString::from_str("✉")),
            }
            button.setToolTip(Some(&NSString::from_str(maild_brand::PRODUCT_NAME)));
        }
        let menu = NSMenu::initWithTitle(
            NSMenu::alloc(mtm),
            &NSString::from_str(maild_brand::PRODUCT_NAME),
        );
        self.populate(&menu);
        // The menu holds its delegate weakly; this delegate lives as long as the application.
        menu.setDelegate(Some(ProtocolObject::from_ref(self)));
        status_item.setMenu(Some(&menu));
        let _ = self.ivars().menu.set(menu);
        let _ = self.ivars().status_item.set(status_item);
        self.sync_status_button();

        // Register for macOS sleep/wake so reconnect backoff is interrupted immediately on wake.
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        // SAFETY: `self` implements `workspaceDidWake:` and is removed from the center on exit.
        unsafe {
            center.addObserver_selector_name_object(
                self,
                sel!(workspaceDidWake:),
                Some(NSWorkspaceDidWakeNotification),
                None,
            );
        }
    }

    /// Apply a pushed `UiUpdate` on the AppKit main thread.
    /// Never mutates `NSMenu` items directly (those rebuild in 0ms inside `menuNeedsUpdate:`),
    /// so open menus and pending action tags are never disturbed.
    fn apply_ui_update(&self, update: UiUpdate) {
        match update {
            UiUpdate::OtpCode(code) => {
                if !pasteboard::copy_transient_concealed(code.as_str()) {
                    maild_client::diag_log::emit_line("[maild-menu] pasteboard write failed");
                }
                // `code` drops here, zeroizing its UTF-8 buffer immediately.
                drop(code);
            }
            UiUpdate::Snapshot(snapshot) => {
                self.ivars()
                    .state
                    .borrow_mut()
                    .apply_snapshot(snapshot, system_languages);
                self.sync_status_button();
            }
            UiUpdate::LocalePreference(effective) => {
                self.ivars()
                    .state
                    .borrow_mut()
                    .apply_locale(&effective, system_languages);
                self.sync_status_button();
            }
            UiUpdate::Disconnected => {
                self.ivars().state.borrow_mut().apply_disconnected();
                self.sync_status_button();
            }
            UiUpdate::LegacyDaemon => {
                self.ivars().state.borrow_mut().apply_legacy_daemon();
                self.sync_status_button();
            }
        }
    }

    /// Update status bar button badge typography (`ImageOnly` when 0/offline, `ImageLeading` +
    /// monospaced digits when 1..=99 / `99+`) and localized tooltip.
    fn sync_status_button(&self) {
        let Some(status_item) = self.ivars().status_item.get() else {
            return;
        };
        let Some(button) = status_item.button(self.mtm()) else {
            return;
        };
        let state = self.ivars().state.borrow();
        let has_icon = button.image().is_some();
        match state.badge_text() {
            Some(badge) => {
                if has_icon {
                    button.setImagePosition(NSCellImagePosition::ImageLeading);
                    button.setTitle(&NSString::from_str(&badge));
                } else {
                    button.setTitle(&NSString::from_str(&format!("✉ {badge}")));
                }
            }
            None => {
                if has_icon {
                    button.setImagePosition(NSCellImagePosition::ImageOnly);
                    button.setTitle(&NSString::new());
                } else {
                    button.setTitle(&NSString::from_str("✉"));
                }
            }
        }
        let tooltip = state.tooltip(maild_brand::PRODUCT_NAME);
        button.setToolTip(Some(&NSString::from_str(&tooltip)));
    }

    /// Populate `menu` with 100% pure standard `NSMenuItem` + `submenu` entries in 0ms.
    fn populate(&self, menu: &NSMenu) {
        let mtm = self.mtm();
        let state = self.ivars().state.borrow();
        let m = &state.locale().messages().menu;
        let model = state.build_menu_model(now_unix_secs());

        let mut actions = self.ivars().actions.borrow_mut();
        actions.clear();

        // 1. Pinned recent OTP item (shown only when present and within 5-minute TTL).
        if let Some(pinned) = model.pinned_otp {
            self.add_dynamic_item(menu, &pinned.title, pinned.action, &mut actions);
            menu.addItem(&NSMenuItem::separatorItem(mtm));
        }

        // 2. Dynamic unread triage section or reconnecting indicator (omitted in LegacyStatic).
        match model.section {
            MenuTopSection::Legacy => {}
            MenuTopSection::Reconnecting { label } => {
                self.add_disabled_item(menu, &label);
                menu.addItem(&NSMenuItem::separatorItem(mtm));
            }
            MenuTopSection::Online {
                header,
                unread_items,
                empty_label,
            } => {
                if unread_items.is_empty() {
                    self.add_disabled_item(menu, empty_label.as_deref().unwrap_or(m.no_unread));
                } else {
                    self.add_disabled_item(menu, &header);
                    for msg_item in unread_items {
                        let parent = unsafe {
                            NSMenuItem::initWithTitle_action_keyEquivalent(
                                NSMenuItem::alloc(mtm),
                                &NSString::from_str(&msg_item.title),
                                None,
                                &NSString::new(),
                            )
                        };
                        let submenu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::new());
                        for entry in msg_item.submenu {
                            self.add_dynamic_item(
                                &submenu,
                                &entry.title,
                                entry.action,
                                &mut actions,
                            );
                        }
                        parent.setSubmenu(Some(&submenu));
                        menu.addItem(&parent);
                    }
                }
                menu.addItem(&NSMenuItem::separatorItem(mtm));
            }
        }

        // 3. Standard static items.
        self.add_item(menu, m.open_inbox, sel!(openInbox:));
        self.add_item(menu, m.sync_now, sel!(syncMail:));
        self.add_item(menu, m.compose, sel!(openCompose:));
        self.add_item(menu, m.settings, sel!(openSettings:));
        self.add_item(menu, m.background_and_notifications, sel!(openBackground:));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        self.add_item(menu, m.repair_and_background, sel!(openBuiltinInbox:));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        self.add_item(menu, &(m.quit)(maild_brand::PRODUCT_NAME), sel!(quitApp:));
    }

    fn add_disabled_item(&self, menu: &NSMenu, title: &str) {
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(self.mtm()),
                &NSString::from_str(title),
                None,
                &NSString::new(),
            )
        };
        item.setEnabled(false);
        menu.addItem(&item);
    }

    fn add_dynamic_item(
        &self,
        menu: &NSMenu,
        title: &str,
        action: MenuAction,
        actions: &mut Vec<MenuAction>,
    ) {
        let tag = actions.len() as isize;
        actions.push(action);
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(self.mtm()),
                &NSString::from_str(title),
                Some(sel!(handleDynamicAction:)),
                &NSString::new(),
            )
        };
        item.setTag(tag);
        // SAFETY: the delegate outlives the menu and implements `handleDynamicAction:`.
        unsafe { item.setTarget(Some(self)) };
        menu.addItem(&item);
    }

    fn add_item(&self, menu: &NSMenu, title: &str, action: objc2::runtime::Sel) {
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(self.mtm()),
                &NSString::from_str(title),
                Some(action),
                &NSString::new(),
            )
        };
        // SAFETY: the delegate outlives the menu and implements every selector installed above.
        unsafe { item.setTarget(Some(self)) };
        menu.addItem(&item);
    }

    fn dispatch_menu_action(&self, action: MenuAction) {
        let cmd = match action {
            MenuAction::OpenMessage {
                account,
                folder,
                uid,
            } => SubscriberCmd::OpenMessage {
                account,
                folder,
                uid,
            },
            MenuAction::MarkRead {
                account,
                folder,
                uid,
            } => SubscriberCmd::MarkRead {
                account,
                folder,
                uid,
            },
            MenuAction::Archive {
                account,
                folder,
                uid,
                archive_folder,
            } => SubscriberCmd::Archive {
                account,
                folder,
                uid,
                archive_folder,
            },
            MenuAction::CopyOtp {
                account,
                folder,
                uid,
            } => SubscriberCmd::CopyOtp {
                account,
                folder,
                uid,
            },
        };
        let _ = self.ivars().cmd_tx.send(cmd);
    }

    fn submit(&self, intent: OpenIntent) {
        let _ = self.ivars().cmd_tx.send(SubscriberCmd::OpenFrontend {
            frontend: None,
            intent,
        });
    }

    /// "Quit <PRODUCT_NAME>": stop the whole managed Agent (plugins, this menu, open frontend windows).
    ///
    /// Online path: `stopManagedAgent` makes the Agent push `agent/stopping` to frontends and
    /// tear everything down, including this process. Offline fallback: terminate a leftover main
    /// UI found through `.main-ui.lock`. Either way this process exits after a short grace period
    /// so the status item can never be left stranded.
    fn quit_all(&self) {
        if self.ivars().quitting.replace(true) {
            return;
        }
        let _ = self.ivars().cmd_tx.send(SubscriberCmd::Quit);
        let endpoint = discover_endpoint(&DiscoveryOptions::default()).ok();
        self.ivars().runtime.spawn(async move {
            let stopped = match endpoint.clone() {
                Some(endpoint) => request_agent_stop(endpoint).await,
                None => false,
            };
            if !stopped {
                maild_client::diag_log::emit_line(
                    "[maild-menu] Agent unreachable; closing leftover windows directly",
                );
                terminate_leftover_main_ui(endpoint.as_ref());
            }
            tokio::time::sleep(SELF_EXIT_GRACE).await;
            std::process::exit(0);
        });
    }
}

fn dispatch_update_to_main(update: UiUpdate) {
    DispatchQueue::main().exec_async(move || {
        let _mtm = MainThreadMarker::new().expect("main queue runs on the main thread");
        MAIN_DELEGATE.with(|slot| {
            if let Some(delegate) = slot.borrow().as_ref() {
                delegate.apply_ui_update(update);
            }
        });
    });
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// This process's OS preferred languages (`+[NSLocale preferredLanguages]`, the same source the
/// daemon reads in `system` mode). Used only when the daemon cannot answer.
fn system_languages() -> Vec<String> {
    objc2::rc::autoreleasepool(|_| {
        let languages = NSLocale::preferredLanguages();
        (0..languages.count())
            .map(|index| languages.objectAtIndex(index).to_string())
            .collect()
    })
}

/// The menu-bar glyph as a template image, so AppKit tints it for light/dark menu bars and the
/// highlighted state. `None` only if the embedded PDF fails to decode; the caller falls back to text.
fn status_icon() -> Option<Retained<NSImage>> {
    let data = NSData::with_bytes(STATUS_ICON_PDF);
    let icon = NSImage::initWithData(NSImage::alloc(), &data)?;
    icon.setTemplate(true);
    icon.setAccessibilityDescription(Some(&NSString::from_str(maild_brand::PRODUCT_NAME)));
    Some(icon)
}

/// Ask the Agent for a managed graceful stop. `true` only when it acknowledged in time.
async fn request_agent_stop(endpoint: Endpoint) -> bool {
    let Ok(client) = RpcClient::new(endpoint) else {
        return false;
    };
    // `{}` params, built without a direct serde_json dependency.
    let call = client.call(
        "stopManagedAgent",
        std::iter::empty::<(String, bool)>().collect(),
    );
    matches!(
        tokio::time::timeout(STOP_REQUEST_TIMEOUT, call).await,
        Ok(Ok(_))
    )
}

/// Offline fallback: the Agent is gone but a main UI may still hold `.main-ui.lock` in the
/// runtime directory (the parent of the local socket), or an older standalone Studio may hold
/// `runtime_dir/studio/.main-ui.lock`. Ask each app to terminate normally so it still gets to
/// flush drafts.
fn terminate_leftover_main_ui(endpoint: Option<&Endpoint>) {
    let Some(Endpoint::Unix { path }) = endpoint else {
        return;
    };
    let Some(runtime_dir) = path.parent() else {
        return;
    };
    for pid in leftover_main_ui_pids(runtime_dir, std::process::id()) {
        objc2::rc::autoreleasepool(|_| {
            // SAFETY: `+[NSRunningApplication runningApplicationWithProcessIdentifier:]` takes a
            // `pid_t` (i32) and returns a nullable instance. Called via `msg_send!` because the typed
            // binding is gated behind objc2-app-kit's `libc` feature.
            let app: Option<Retained<NSRunningApplication>> = unsafe {
                msg_send![
                    NSRunningApplication::class(),
                    runningApplicationWithProcessIdentifier: pid
                ]
            };
            match app {
                Some(app) if app.terminate() => {}
                _ => eprintln!("[maild-menu] leftover main UI did not accept terminate"),
            }
        });
    }
}

fn leftover_main_ui_pids(runtime_dir: &std::path::Path, self_pid: u32) -> Vec<i32> {
    let mut pids = Vec::new();
    for dir in [runtime_dir.to_path_buf(), runtime_dir.join("studio")] {
        if let Some(Some(pid)) = maild_client::running_main_ui(&dir) {
            if pid > 0
                && !u32::try_from(pid).is_ok_and(|pid| pid == self_pid)
                && !pids.contains(&pid)
            {
                pids.push(pid);
            }
        }
    }
    pids
}

/// Build a current-thread runtime and park it on one named background thread for the life of
/// the process; callers only keep the [`Handle`] to spawn tasks onto it.
fn spawn_rpc_runtime() -> Result<Handle, String> {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("menu runtime unavailable: {error}"))?;
    let handle = runtime.handle().clone();
    std::thread::Builder::new()
        .name("maild-menu-rpc".into())
        .stack_size(RPC_THREAD_STACK_BYTES)
        .spawn(move || runtime.block_on(std::future::pending::<()>()))
        .map_err(|error| format!("menu runtime thread unavailable: {error}"))?;
    Ok(handle)
}

pub(super) fn run() {
    let _ = maild_client::diag_log::init_default_process_log("menu.log");
    let Some(mtm) = MainThreadMarker::new() else {
        maild_client::diag_log::emit_line(&format!(
            "{}: must start on the main thread",
            maild_brand::MENU_BIN
        ));
        return;
    };
    let delegate = match MenuDelegate::new(mtm) {
        Ok(delegate) => delegate,
        Err(error) => {
            maild_client::diag_log::emit_line(&format!("{}: {error}", maild_brand::MENU_BIN));
            return;
        }
    };
    MAIN_DELEGATE.with(|slot| {
        *slot.borrow_mut() = Some(delegate.clone());
    });
    let application = NSApplication::sharedApplication(mtm);
    application.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    application.run();
    // Clean up observer & thread-local reference on exit.
    // SAFETY: `delegate` is a valid NSObject previously registered as an observer.
    unsafe {
        NSWorkspace::sharedWorkspace()
            .notificationCenter()
            .removeObserver(&delegate);
    }
    MAIN_DELEGATE.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

#[cfg(test)]
mod tests {
    use super::leftover_main_ui_pids;

    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn leftover_main_ui_pids_covers_unified_and_legacy_studio_locks_and_filters_self() {
        use std::os::unix::fs::PermissionsExt as _;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = TempDir(
            std::env::temp_dir().join(format!("maild-menu-lock-test-{}-{unique}", std::process::id())),
        );
        let runtime = root.0.join("run");
        let legacy_studio = runtime.join("studio");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir(&legacy_studio).unwrap();
        std::fs::set_permissions(&legacy_studio, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert!(leftover_main_ui_pids(&runtime, 99999).is_empty());

        let maild_client::MainUiClaim::Acquired(main_lock) =
            maild_client::claim_main_ui(&runtime).unwrap()
        else {
            panic!("main lock should acquire");
        };
        let maild_client::MainUiClaim::Acquired(studio_lock) =
            maild_client::claim_main_ui(&legacy_studio).unwrap()
        else {
            panic!("legacy studio lock should acquire");
        };
        // Write distinct fake PIDs while keeping the locks held.
        std::fs::write(runtime.join(maild_client::MAIN_UI_LOCK), "1111").unwrap();
        std::fs::write(legacy_studio.join(maild_client::MAIN_UI_LOCK), "2222").unwrap();
        assert_eq!(leftover_main_ui_pids(&runtime, 99999), vec![1111, 2222]);
        assert_eq!(leftover_main_ui_pids(&runtime, 1111), vec![2222]);

        // Duplicate PID across both locks is returned once.
        std::fs::write(legacy_studio.join(maild_client::MAIN_UI_LOCK), "1111").unwrap();
        assert_eq!(leftover_main_ui_pids(&runtime, 99999), vec![1111]);

        drop(main_lock);
        drop(studio_lock);
        assert!(leftover_main_ui_pids(&runtime, 99999).is_empty());
    }
}
