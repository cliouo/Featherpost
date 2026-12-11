//! macOS 原生 `QLPreviewPanel` 控制器与响应者链挂载（P1-PR4）。
//!
//! 仅在 `#[cfg(target_os = "macos")]` 编译：
//! - 零 `WryNavigationDelegate` 修改：把 `FeatherpostQuickLookController`（`NSResponder` 子类）
//!   串入 `main_ns_window.nextResponder()`（保留既有响应者链），并在极少数主窗口链未命中时
//!   提供 `NSApp.delegate` 兜底转发；
//! - 零自定义 `QLPreviewItem` Obj-C 类：每个预览文件落在独立随机子目录中且文件名已清洗为展示名，
//!   直接返回 `NSURL`（`objc2-quick-look-ui` 已声明 `QLPreviewItem for NSURL`）；
//! - `endPreviewPanelControl:` 与 `NSWindowWillCloseNotification` 双方幂等清理活动临时子目录。

use std::cell::{Cell, RefCell};
use std::ffi::c_char;
use std::path::Path;
use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSEvent, NSEventModifierFlags, NSEventType, NSResponder, NSWindow,
    NSWindowDelegate, NSWindowWillCloseNotification,
};
use objc2_foundation::{
    NSInteger, NSNotification, NSNotificationCenter, NSObjectProtocol, NSString, NSURL,
};
use objc2_quick_look_ui::{
    QLPreviewItem, QLPreviewPanel, QLPreviewPanelDataSource, QLPreviewPanelDelegate,
};

use crate::quicklook::QuickLookStore;

const KEYCODE_SPACE: u16 = 49;

struct QuickLookControllerIvars {
    store: Arc<QuickLookStore>,
    current_url: RefCell<Option<Retained<NSURL>>>,
    presented_generation: Cell<u64>,
    close_observer_installed: Cell<bool>,
    attached_window_ptr: Cell<usize>,
}

define_class!(
    #[unsafe(super = NSResponder)]
    #[thread_kind = MainThreadOnly]
    #[ivars = QuickLookControllerIvars]
    struct FeatherpostQuickLookController;

    unsafe impl NSObjectProtocol for FeatherpostQuickLookController {}

    unsafe impl NSWindowDelegate for FeatherpostQuickLookController {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            self.on_panel_closed_or_ended();
        }
    }

    unsafe impl QLPreviewPanelDataSource for FeatherpostQuickLookController {
        #[unsafe(method(numberOfPreviewItemsInPreviewPanel:))]
        fn number_of_preview_items(&self, _panel: Option<&QLPreviewPanel>) -> NSInteger {
            if self.ivars().current_url.borrow().is_some() {
                1
            } else {
                0
            }
        }

        #[unsafe(method_id(previewPanel:previewItemAtIndex:))]
        fn preview_item_at_index(
            &self,
            _panel: Option<&QLPreviewPanel>,
            index: NSInteger,
        ) -> Option<Retained<ProtocolObject<dyn QLPreviewItem>>> {
            if index == 0 {
                self.ivars()
                    .current_url
                    .borrow()
                    .clone()
                    .map(ProtocolObject::from_retained)
            } else {
                None
            }
        }
    }

    unsafe impl QLPreviewPanelDelegate for FeatherpostQuickLookController {
        #[unsafe(method(previewPanel:handleEvent:))]
        fn preview_panel_handle_event(
            &self,
            panel: Option<&QLPreviewPanel>,
            event: Option<&NSEvent>,
        ) -> bool {
            self.handle_panel_event(panel, event)
        }
    }

    impl FeatherpostQuickLookController {
        #[unsafe(method(acceptsPreviewPanelControl:))]
        fn accepts_preview_panel_control(&self, _panel: Option<&QLPreviewPanel>) -> bool {
            true
        }

        #[unsafe(method(beginPreviewPanelControl:))]
        fn begin_preview_panel_control(&self, panel: Option<&QLPreviewPanel>) {
            self.handle_begin_control(panel);
        }

        #[unsafe(method(endPreviewPanelControl:))]
        fn end_preview_panel_control(&self, panel: Option<&QLPreviewPanel>) {
            self.handle_end_control(panel);
        }

        #[unsafe(method(handlePanelWillCloseNotification:))]
        fn handle_panel_will_close_notification(&self, _notification: &NSNotification) {
            self.on_panel_closed_or_ended();
        }
    }
);

impl FeatherpostQuickLookController {
    fn new(mtm: MainThreadMarker, store: Arc<QuickLookStore>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(QuickLookControllerIvars {
            store,
            current_url: RefCell::new(None),
            presented_generation: Cell::new(0),
            close_observer_installed: Cell::new(false),
            attached_window_ptr: Cell::new(0),
        });
        // SAFETY: `NSResponder`'s designated initializer `init`.
        unsafe { msg_send![super(this), init] }
    }

    fn handle_panel_event(
        &self,
        panel: Option<&QLPreviewPanel>,
        event: Option<&NSEvent>,
    ) -> bool {
        let Some(event) = event else {
            return false;
        };
        let modifiers = event.modifierFlags()
            & (NSEventModifierFlags::Command
                | NSEventModifierFlags::Option
                | NSEventModifierFlags::Control);
        if event.r#type() == NSEventType::KeyDown
            && event.keyCode() == KEYCODE_SPACE
            && modifiers.is_empty()
        {
            if let Some(panel) = panel {
                panel.orderOut(None);
            }
            self.on_panel_closed_or_ended();
            return true;
        }
        false
    }

    fn handle_begin_control(&self, panel: Option<&QLPreviewPanel>) {
        let Some(panel) = panel else {
            return;
        };
        // SAFETY: `self` 在主线程单例中长期强引用存活，并在 `endPreviewPanelControl:` 中解绑。
        unsafe {
            panel.setDataSource(Some(ProtocolObject::from_ref(self)));
            panel.setDelegate(Some(self.as_ref()));
        }
        self.ensure_close_observer(panel);
    }

    fn handle_end_control(&self, panel: Option<&QLPreviewPanel>) {
        if let Some(panel) = panel {
            // SAFETY: 释放控制权前清空未持有强引用的 dataSource / delegate。
            unsafe {
                panel.setDataSource(None);
                panel.setDelegate(None);
            }
        }
        self.on_panel_closed_or_ended();
    }

    fn ensure_close_observer(&self, panel: &QLPreviewPanel) {
        if self.ivars().close_observer_installed.replace(true) {
            return;
        }
        let center = NSNotificationCenter::defaultCenter();
        // SAFETY: `self` 是进程存活期主线程单例，selector 签名匹配 `(NSNotification*) -> void`，
        // 仅监听共享 `QLPreviewPanel` 实例的 `NSWindowWillCloseNotification`。
        unsafe {
            center.addObserver_selector_name_object(
                self.as_ref(),
                sel!(handlePanelWillCloseNotification:),
                Some(NSWindowWillCloseNotification),
                Some(panel.as_ref()),
            );
        }
    }

    fn attach_to_window(&self, window: &NSWindow) {
        let window_ptr = window as *const NSWindow as usize;
        if self.ivars().attached_window_ptr.get() == window_ptr {
            return;
        }
        // SAFETY: 主线程操作 `NSWindow.nextResponder`；先读取并串接原 `nextResponder`，
        // 避免破坏既有响应者链，也绝不触碰 `WryNavigationDelegate`。
        unsafe {
            let existing = window.nextResponder();
            let self_ptr = self as *const Self as *const NSResponder;
            if existing
                .as_deref()
                .is_some_and(|next| std::ptr::eq(next as *const NSResponder, self_ptr))
            {
                self.ivars().attached_window_ptr.set(window_ptr);
                return;
            }
            self.setNextResponder(existing.as_deref());
            window.setNextResponder(Some(self));
        }
        self.ivars().attached_window_ptr.set(window_ptr);
    }

    fn set_preview_file(&self, path: &Path, generation: u64) -> Result<(), String> {
        let path_str = path
            .to_str()
            .ok_or_else(|| "preview file path is not valid UTF-8".to_string())?;
        let ns_path = NSString::from_str(path_str);
        let url = NSURL::fileURLWithPath_isDirectory(&ns_path, false);
        *self.ivars().current_url.borrow_mut() = Some(url);
        self.ivars().presented_generation.set(generation);
        Ok(())
    }

    fn clear_preview_state(&self) {
        self.ivars().current_url.borrow_mut().take();
        self.ivars().presented_generation.set(0);
    }

    fn on_panel_closed_or_ended(&self) {
        let presented_gen = self.ivars().presented_generation.get();
        if presented_gen == 0 {
            return;
        }
        self.ivars().current_url.borrow_mut().take();
        self.ivars().presented_generation.set(0);
        self.ivars().store.clear_active_if_generation(presented_gen);
    }
}

thread_local! {
    /// 主线程持有的强引用单例；`NSWindow.nextResponder`、`QLPreviewPanel.dataSource`
    /// 与 `delegate` 均不 retain 控制器，必须由此保持存活。
    static CONTROLLER: RefCell<Option<Retained<FeatherpostQuickLookController>>> =
        const { RefCell::new(None) };
    static APP_DELEGATE_FALLBACK_INSTALLED: Cell<bool> = const { Cell::new(false) };
}

fn get_or_init_controller(
    mtm: MainThreadMarker,
    store: &Arc<QuickLookStore>,
) -> Retained<FeatherpostQuickLookController> {
    CONTROLLER.with(|cell| {
        let mut borrow = cell.borrow_mut();
        if let Some(existing) = borrow.as_ref() {
            return existing.clone();
        }
        let created = FeatherpostQuickLookController::new(mtm, Arc::clone(store));
        *borrow = Some(created.clone());
        created
    })
}

fn current_controller() -> Option<Retained<FeatherpostQuickLookController>> {
    CONTROLLER.with(|cell| cell.borrow().clone())
}

/// 若 `NSWindow.nextResponder()` 在特定窗口状态下未能被 `QLPreviewPanel::updateController` 命中，
/// 为 `NSApp.delegate` 补充三个 `QLPreviewPanelController` 方法并转发给本控制器（幂等）。
fn install_app_delegate_fallback(mtm: MainThreadMarker) {
    let already = APP_DELEGATE_FALLBACK_INSTALLED.with(|flag| flag.replace(true));
    if already {
        return;
    }
    let ns_app = NSApplication::sharedApplication(mtm);
    let Some(delegate) = ns_app.delegate() else {
        return;
    };
    let object: &AnyObject = delegate.as_ref();
    let cls = object.class() as *const AnyClass as *mut AnyClass;
    // SAFETY: 三个函数的参数/返回值类型编码严格对应 Objective-C `QLPreviewPanelController` 协议：
    // - `acceptsPreviewPanelControl:` -> `B@:@` (`Bool` / `BOOL`)
    // - `beginPreviewPanelControl:`   -> `v@:@` (`void`)
    // - `endPreviewPanelControl:`     -> `v@:@` (`void`)
    unsafe {
        let accepts_imp: Imp = std::mem::transmute::<
            extern "C-unwind" fn(&AnyObject, Sel, *mut AnyObject) -> Bool,
            Imp,
        >(delegate_accepts_preview_panel_control);
        let begin_imp: Imp = std::mem::transmute::<
            extern "C-unwind" fn(&AnyObject, Sel, *mut AnyObject),
            Imp,
        >(delegate_begin_preview_panel_control);
        let end_imp: Imp = std::mem::transmute::<
            extern "C-unwind" fn(&AnyObject, Sel, *mut AnyObject),
            Imp,
        >(delegate_end_preview_panel_control);

        let _ = objc2::ffi::class_addMethod(
            cls,
            sel!(acceptsPreviewPanelControl:),
            accepts_imp,
            c"B@:@".as_ptr() as *const c_char,
        );
        let _ = objc2::ffi::class_addMethod(
            cls,
            sel!(beginPreviewPanelControl:),
            begin_imp,
            c"v@:@".as_ptr() as *const c_char,
        );
        let _ = objc2::ffi::class_addMethod(
            cls,
            sel!(endPreviewPanelControl:),
            end_imp,
            c"v@:@".as_ptr() as *const c_char,
        );
    }
}

extern "C-unwind" fn delegate_accepts_preview_panel_control(
    _this: &AnyObject,
    _cmd: Sel,
    _panel: *mut AnyObject,
) -> Bool {
    Bool::new(current_controller().is_some())
}

extern "C-unwind" fn delegate_begin_preview_panel_control(
    _this: &AnyObject,
    _cmd: Sel,
    panel: *mut AnyObject,
) {
    let Some(controller) = current_controller() else {
        return;
    };
    // SAFETY: AppKit 仅在主线程回调 `beginPreviewPanelControl:` 并传入有效的 `QLPreviewPanel*`。
    let panel_ref = unsafe { (panel as *const QLPreviewPanel).as_ref() };
    controller.handle_begin_control(panel_ref);
}

extern "C-unwind" fn delegate_end_preview_panel_control(
    _this: &AnyObject,
    _cmd: Sel,
    panel: *mut AnyObject,
) {
    let Some(controller) = current_controller() else {
        return;
    };
    // SAFETY: AppKit 仅在主线程回调 `endPreviewPanelControl:` 并传入有效的 `QLPreviewPanel*`。
    let panel_ref = unsafe { (panel as *const QLPreviewPanel).as_ref() };
    controller.handle_end_control(panel_ref);
}

/// 若共享 `QLPreviewPanel` 当前可见则隐藏并清理活动预览，返回 `true`（供同附件 toggle 关闭）。
/// 必须在主线程调用。
pub(crate) fn close_if_visible_on_main_thread(store: &Arc<QuickLookStore>) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    // SAFETY: 主线程调用 `QLPreviewPanel` 公开类方法。
    let visible = unsafe {
        if !QLPreviewPanel::sharedPreviewPanelExists(mtm) {
            false
        } else if let Some(panel) = QLPreviewPanel::sharedPreviewPanel(mtm) {
            if panel.isVisible() {
                panel.orderOut(None);
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if visible {
        store.next_generation();
        if let Some(controller) = current_controller() {
            controller.clear_preview_state();
        }
        store.clear_active_preview();
    }
    visible
}

/// 在主线程展示或切换 `QLPreviewPanel` 预览指定文件。
pub(crate) fn present_preview_on_main_thread(
    window: Option<&tauri::WebviewWindow>,
    store: &Arc<QuickLookStore>,
    file_path: &Path,
    generation: u64,
) -> Result<(), String> {
    let mtm = MainThreadMarker::new()
        .ok_or_else(|| "Quick Look presentation must run on the main thread".to_string())?;
    let controller = get_or_init_controller(mtm, store);

    let main_ns_window: Option<&NSWindow> = window.and_then(|win| {
        win.ns_window()
            .ok()
            .and_then(|ptr| unsafe { (ptr as *const NSWindow).as_ref() })
    });
    if let Some(ns_win) = main_ns_window {
        controller.attach_to_window(ns_win);
    }

    controller.set_preview_file(file_path, generation)?;

    // SAFETY: 主线程调用 `QLPreviewPanel` 公开 AppKit/QuickLookUI API。
    unsafe {
        let panel = QLPreviewPanel::sharedPreviewPanel(mtm)
            .ok_or_else(|| "QLPreviewPanel::sharedPreviewPanel returned nil".to_string())?;

        let was_visible = panel.isVisible();
        panel.updateController();

        if panel.currentController().is_none() {
            if let Some(ns_win) = main_ns_window {
                ns_win.makeKeyAndOrderFront(None);
                panel.updateController();
            }
        }
        if panel.currentController().is_none() {
            install_app_delegate_fallback(mtm);
            panel.updateController();
        }
        if panel.currentController().is_none() {
            controller.clear_preview_state();
            return Err("QLPreviewPanel could not resolve preview controller".to_string());
        }

        if was_visible {
            panel.reloadData();
            panel.makeKeyAndOrderFront(None);
        } else {
            panel.makeKeyAndOrderFront(None);
            panel.reloadData();
        }
    }
    Ok(())
}

/// 无条件关闭共享 `QLPreviewPanel`（若已创建且可见）并清空控制器状态。必须在主线程调用。
pub(crate) fn close_panel_on_main_thread(store: &Arc<QuickLookStore>) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    store.next_generation();
    if let Some(controller) = current_controller() {
        controller.clear_preview_state();
    }
    // SAFETY: 主线程检查 `sharedPreviewPanelExists`，避免退出阶段懒创建 panel。
    unsafe {
        if QLPreviewPanel::sharedPreviewPanelExists(mtm) {
            if let Some(panel) = QLPreviewPanel::sharedPreviewPanel(mtm) {
                if panel.isVisible() {
                    panel.orderOut(None);
                }
            }
        }
    }
    store.clear_active_preview();
}
