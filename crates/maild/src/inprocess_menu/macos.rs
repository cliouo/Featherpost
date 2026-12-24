//! Pure AppKit `NSStatusItem` + `NSMenu` controller running directly on `featherpost-agent`'s
//! main thread (ADR-0051 M2).
//!
//! ADR-0051 invariants preserved:
//! - 0 `NSWindow`, 0 `NSPopover`, 0 custom `NSMenuItem.view`, 0 WebKit/JSC/SwiftUI, 0 `NSTimer`
//! - Pure `NSMenu` / `NSMenuItem` / `submenu` + VoiceOver accessibility + Retina/dark template PDF
//! - 0ms `menuNeedsUpdate:` rebuild from main-thread cached state; never mutates open `NSMenu`
//! - Non-blocking action selectors: only send `InProcessMenuCmd` to daemon Tokio reactor
//! - Transient `Zeroizing` OTP written atomically with `TransientType` + `ConcealedType` and dropped
//! - Clean teardown removes `NSStatusItem` on main queue before `StopApplicationOnDrop` stops run loop

use std::cell::{Cell, OnceCell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dispatch2::DispatchQueue;
use maild_client::OpenIntent;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSCellImagePosition, NSFont, NSFontWeightMedium, NSImage, NSMenu, NSMenuDelegate, NSMenuItem,
    NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
};
use objc2_foundation::{MainThreadMarker, NSData, NSLocale, NSObject, NSObjectProtocol, NSString};
use tokio::sync::{mpsc, oneshot};

use super::actions::{InProcessMenuCmd, UiUpdate};
use super::pasteboard;
use super::state::{resolve_locale, InProcessMenuState, MenuAction, MenuTopSection};

/// Status item glyph: the brand envelope-and-feather as a vector template PDF (18 pt tall).
/// Regenerate with `swift scripts/render-menu-bar-icon.swift assets/brand/menubar-template.pdf`.
static STATUS_ICON_PDF: &[u8] = include_bytes!("../../../../assets/brand/menubar-template.pdf");

/// Tracks whether an in-process `NSStatusItem` is currently mounted on the main thread.
static STATUS_ITEM_MOUNTED: AtomicBool = AtomicBool::new(false);

pub fn is_status_item_mounted() -> bool {
    STATUS_ITEM_MOUNTED.load(Ordering::Acquire)
}

thread_local! {
    /// Main-thread-only handle to the live `InProcessMenuDelegate`, read by
    /// `DispatchQueue::main().exec_async` callbacks pushed from the daemon reactor.
    static MAIN_CONTROLLER: RefCell<Option<Retained<InProcessMenuDelegate>>> = const { RefCell::new(None) };
}

struct InProcessMenuIvars {
    cmd_tx: mpsc::UnboundedSender<InProcessMenuCmd>,
    status_item: OnceCell<Retained<NSStatusItem>>,
    menu: OnceCell<Retained<NSMenu>>,
    quitting: Cell<bool>,
    menu_is_open: Cell<bool>,
    state: RefCell<InProcessMenuState>,
    actions: RefCell<Vec<MenuAction>>,
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = InProcessMenuIvars]
    struct InProcessMenuDelegate;

    unsafe impl NSObjectProtocol for InProcessMenuDelegate {}

    unsafe impl NSMenuDelegate for InProcessMenuDelegate {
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

    impl InProcessMenuDelegate {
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
            let _ = self.ivars().cmd_tx.send(InProcessMenuCmd::OpenFrontend {
                intent: OpenIntent::Inbox { account: None },
            });
        }

        #[unsafe(method(syncMail:))]
        fn sync_mail(&self, _sender: Option<&AnyObject>) {
            let _ = self.ivars().cmd_tx.send(InProcessMenuCmd::SyncNow);
        }

        #[unsafe(method(openCompose:))]
        fn open_compose(&self, _sender: Option<&AnyObject>) {
            let _ = self.ivars().cmd_tx.send(InProcessMenuCmd::OpenFrontend {
                intent: OpenIntent::Compose,
            });
        }

        #[unsafe(method(openSettings:))]
        fn open_settings(&self, _sender: Option<&AnyObject>) {
            let _ = self.ivars().cmd_tx.send(InProcessMenuCmd::OpenFrontend {
                intent: OpenIntent::Settings,
            });
        }

        #[unsafe(method(openBackground:))]
        fn open_background(&self, _sender: Option<&AnyObject>) {
            let _ = self.ivars().cmd_tx.send(InProcessMenuCmd::OpenFrontend {
                intent: OpenIntent::Background,
            });
        }

        #[unsafe(method(openBuiltinInbox:))]
        fn open_builtin_inbox(&self, _sender: Option<&AnyObject>) {
            let _ = self.ivars().cmd_tx.send(InProcessMenuCmd::OpenBuiltinInbox);
        }

        #[unsafe(method(quitApp:))]
        fn quit_app(&self, _sender: Option<&AnyObject>) {
            if self.ivars().quitting.replace(true) {
                return;
            }
            let _ = self.ivars().cmd_tx.send(InProcessMenuCmd::Quit);
        }
    }
);

impl InProcessMenuDelegate {
    fn new(
        mtm: MainThreadMarker,
        cmd_tx: mpsc::UnboundedSender<InProcessMenuCmd>,
    ) -> Retained<Self> {
        let initial_locale = resolve_locale(None, system_languages);
        let this = Self::alloc(mtm).set_ivars(InProcessMenuIvars {
            cmd_tx,
            status_item: OnceCell::new(),
            menu: OnceCell::new(),
            quitting: Cell::new(false),
            menu_is_open: Cell::new(false),
            state: RefCell::new(InProcessMenuState::new(initial_locale)),
            actions: RefCell::new(Vec::new()),
        });
        // SAFETY: NSObject's init signature is correct and all ivars are initialized above.
        unsafe { msg_send![super(this), init] }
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
        menu.setDelegate(Some(ProtocolObject::from_ref(self)));
        status_item.setMenu(Some(&menu));
        let _ = self.ivars().menu.set(menu);
        let _ = self.ivars().status_item.set(status_item);
        self.sync_status_button();
        STATUS_ITEM_MOUNTED.store(true, Ordering::Release);
    }

    fn uninstall_menu(&self) {
        if let Some(menu) = self.ivars().menu.get() {
            menu.setDelegate(None);
        }
        if let Some(status_item) = self.ivars().status_item.get() {
            status_item.setMenu(None);
            NSStatusBar::systemStatusBar().removeStatusItem(status_item);
        }
        STATUS_ITEM_MOUNTED.store(false, Ordering::Release);
        eprintln!("[maild/menu] status item removed");
    }

    fn apply_ui_update(&self, update: UiUpdate) {
        match update {
            UiUpdate::OtpCode(code) => {
                if !pasteboard::copy_transient_concealed(code.as_str()) {
                    crate::diag_log::emit_line("[maild/menu] pasteboard write failed");
                }
                // `code` drops right here, immediately zeroizing its heap UTF-8 buffer.
                drop(code);
            }
            UiUpdate::Snapshot(snapshot) => {
                let applied = self
                    .ivars()
                    .state
                    .borrow_mut()
                    .apply_snapshot(snapshot, system_languages);
                if applied {
                    self.sync_status_button();
                }
            }
            UiUpdate::LocalePreference(effective) => {
                self.ivars()
                    .state
                    .borrow_mut()
                    .apply_locale(&effective, system_languages);
                self.sync_status_button();
            }
        }
    }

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

    fn populate(&self, menu: &NSMenu) {
        let mtm = self.mtm();
        let state = self.ivars().state.borrow();
        let m = &state.locale().messages().menu;
        let model = state.build_menu_model(now_unix_secs());

        let mut actions = self.ivars().actions.borrow_mut();
        actions.clear();

        if let Some(pinned) = model.pinned_otp {
            self.add_dynamic_item(menu, &pinned.title, pinned.action, &mut actions);
            menu.addItem(&NSMenuItem::separatorItem(mtm));
        }

        match model.section {
            MenuTopSection::Loading { label } => {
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
            } => InProcessMenuCmd::OpenMessage {
                account,
                folder,
                uid,
            },
            MenuAction::MarkRead {
                account,
                folder,
                uid,
            } => InProcessMenuCmd::MarkRead {
                account,
                folder,
                uid,
            },
            MenuAction::Archive {
                account,
                folder,
                uid,
                archive_folder,
            } => InProcessMenuCmd::Archive {
                account,
                folder,
                uid,
                archive_folder,
            },
            MenuAction::CopyOtp {
                account,
                folder,
                uid,
            } => InProcessMenuCmd::CopyOtp {
                account,
                folder,
                uid,
            },
        };
        let _ = self.ivars().cmd_tx.send(cmd);
    }
}

/// Install the in-process `NSStatusItem` + `NSMenu` on the AppKit main queue.
pub fn install_on_main_thread(cmd_tx: mpsc::UnboundedSender<InProcessMenuCmd>) {
    DispatchQueue::main().exec_async(move || {
        let mtm = MainThreadMarker::new().expect("main queue runs on the main thread");
        MAIN_CONTROLLER.with(|slot| {
            let mut slot = slot.borrow_mut();
            if let Some(prev) = slot.take() {
                prev.uninstall_menu();
            }
            let delegate = InProcessMenuDelegate::new(mtm, cmd_tx);
            delegate.install_menu();
            *slot = Some(delegate);
        });
    });
}

/// Push an immutable `UiUpdate` to the AppKit main queue (non-blocking).
pub fn dispatch_update_to_main(update: UiUpdate) {
    DispatchQueue::main().exec_async(move || {
        let _mtm = MainThreadMarker::new().expect("main queue runs on the main thread");
        MAIN_CONTROLLER.with(|slot| {
            if let Some(delegate) = slot.borrow().as_ref() {
                delegate.apply_ui_update(update);
            }
        });
    });
}

/// Cleanly remove `NSStatusItem` and drop the main-thread delegate before `StopApplicationOnDrop`.
pub async fn uninstall_on_main_thread() {
    let (tx, rx) = oneshot::channel::<()>();
    DispatchQueue::main().exec_async(move || {
        let _mtm = MainThreadMarker::new().expect("main queue runs on the main thread");
        MAIN_CONTROLLER.with(|slot| {
            if let Some(delegate) = slot.borrow_mut().take() {
                delegate.uninstall_menu();
            }
        });
        let _ = tx.send(());
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), rx).await;
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn system_languages() -> Vec<String> {
    objc2::rc::autoreleasepool(|_| {
        let languages = NSLocale::preferredLanguages();
        (0..languages.count())
            .map(|index| languages.objectAtIndex(index).to_string())
            .collect()
    })
}

fn status_icon() -> Option<Retained<NSImage>> {
    let data = NSData::with_bytes(STATUS_ICON_PDF);
    let icon = NSImage::initWithData(NSImage::alloc(), &data)?;
    icon.setTemplate(true);
    icon.setAccessibilityDescription(Some(&NSString::from_str(maild_brand::PRODUCT_NAME)));
    Some(icon)
}
