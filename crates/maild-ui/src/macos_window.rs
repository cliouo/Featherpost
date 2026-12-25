//! macOS 前台激活、原生启动封面防白屏与退出收敛（ADR-0045，ADR-0046）。
//!
//! 黄灯 `–` 与 `⌘M` 走 100% 系统原生最小化（Dock 保留图标与废纸篓旁的窗口缩略图），这里不碰标题栏
//! 按钮与应用菜单。只提供几件小事：窗口回到前台时激活应用，撤下窗口
//! 后把前台还给上一个应用，把 `[NSApp terminate:]`（Dock 右键「退出」、`⌘Q`）拦进与红灯 `×`
//! 同一条「刷盘草稿 → 降级 `Accessory` → `app.exit(0)`」流水线，以及在 `WKWebView` 拉起
//! `WebContent` 进程完成首帧前用纯 AppKit 矢量骨架层覆盖并平滑淡出（零 `define_class!`）。
use std::cell::RefCell;
use std::ffi::{c_char, c_void};
use std::ptr::NonNull;
use std::sync::atomic::Ordering;
use std::sync::OnceLock;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{class, msg_send, sel, MainThreadMarker};
use objc2_app_kit::{
    NSAnimatablePropertyContainer as _, NSAnimationContext, NSApplication,
    NSApplicationActivationPolicy, NSAutoresizingMaskOptions, NSBox, NSBoxType, NSColor,
    NSTitlePosition, NSView, NSWindow, NSWorkspace,
};
use objc2_core_foundation::{
    kCFPreferencesAnyApplication, kCFPreferencesAnyHost, kCFPreferencesCurrentApplication,
    kCFPreferencesCurrentUser, CFPreferencesCopyValue, CFPreferencesSetValue,
    CFPreferencesSynchronize, CFString,
};
use objc2_foundation::{NSNumber, NSPoint, NSRect, NSSize, NSString};

/// 本 app 偏好域中镜像的用户手选主题键（`"light"` / `"dark"`；`"system"` 时删除键）。
const MIRRORED_THEME_KEY: &str = "MaildStudioTheme";

/// 读取 macOS 全局外观偏好（`AppleInterfaceStyle == "Dark"`），用于在建窗前为原生 `NSWindow`
/// 匹配与画布一致的 `background_color`，避免深色模式下首帧白屏闪烁。
pub(crate) fn system_prefers_dark() -> bool {
    // SAFETY: CoreFoundation 导出的全局常量字符串，进程内只读且永久有效。
    let (application, user, host) = unsafe {
        (
            kCFPreferencesAnyApplication,
            kCFPreferencesCurrentUser,
            kCFPreferencesAnyHost,
        )
    };
    let Some(value) = CFPreferencesCopyValue(
        &CFString::from_str("AppleInterfaceStyle"),
        application,
        user,
        host,
    ) else {
        return false;
    };
    value
        .downcast_ref::<CFString>()
        .is_some_and(|style| style.to_string().eq_ignore_ascii_case("Dark"))
}

/// 读取本 app 偏好域中镜像的用户显式主题（仅 `"dark"` / `"light"`；其余视为跟随系统）。
pub(crate) fn mirrored_theme_preference() -> Option<String> {
    // SAFETY: CoreFoundation 导出的全局常量字符串，进程内只读且永久有效。
    let (application, user, host) = unsafe {
        (
            kCFPreferencesCurrentApplication,
            kCFPreferencesCurrentUser,
            kCFPreferencesAnyHost,
        )
    };
    let value = CFPreferencesCopyValue(
        &CFString::from_str(MIRRORED_THEME_KEY),
        application,
        user,
        host,
    )?;
    let text = value.downcast_ref::<CFString>()?.to_string();
    match text.as_str() {
        "dark" | "light" => Some(text),
        _ => None,
    }
}

/// 按本 app 镜像主题与系统外观计算冷启动首帧是否为深色。
pub(crate) fn resolve_initial_dark(mirrored: Option<&str>, system_dark: bool) -> bool {
    match mirrored {
        Some("dark") => true,
        Some("light") => false,
        _ => system_dark,
    }
}

/// 启动时读取的权威初始深浅色：优先用户镜像的显式主题，未设置时跟随 macOS 系统外观。
pub(crate) fn initial_prefers_dark() -> bool {
    let mirrored = mirrored_theme_preference();
    resolve_initial_dark(mirrored.as_deref(), system_prefers_dark())
}

/// 将 Studio 的主题偏好（`"system"` / `"light"` / `"dark"`）镜像到本 app 偏好域，
/// 仅在值变化时落盘；未知值忽略。
pub(crate) fn sync_theme_preference(theme: &str) {
    let target = match theme {
        "dark" => Some("dark"),
        "light" => Some("light"),
        "system" => None,
        _ => return,
    };
    let current = mirrored_theme_preference();
    if current.as_deref() == target {
        return;
    }
    // SAFETY: CoreFoundation 导出的全局常量字符串，进程内只读且永久有效。
    let (application, user, host) = unsafe {
        (
            kCFPreferencesCurrentApplication,
            kCFPreferencesCurrentUser,
            kCFPreferencesAnyHost,
        )
    };
    let key = CFString::from_str(MIRRORED_THEME_KEY);
    match target {
        Some(value) => {
            let cf_val = CFString::from_str(value);
            // SAFETY: CFString 是合法属性列表值。
            unsafe {
                CFPreferencesSetValue(&key, Some(cf_val.as_ref()), application, user, host);
            }
        }
        None => {
            // SAFETY: NULL 删除本 app 偏好域的键。
            unsafe {
                CFPreferencesSetValue(&key, None, application, user, host);
            }
        }
    }
    let _ = CFPreferencesSynchronize(application, user, host);
}

fn srgb(r: u8, g: u8, b: u8) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(
        f64::from(r) / 255.0,
        f64::from(g) / 255.0,
        f64::from(b) / 255.0,
        1.0,
    )
}

/// 窄路径关闭 `WKWebView` 默认纯白底板（`drawsBackground = NO`）并同步 `underPageBackgroundColor`，
/// 覆盖冷启动与 `WebContent` 崩溃重载场景，无需开启全局 `tauri/macos-private-api`。
pub(crate) fn configure_webview_background(webview_ptr: *mut c_void, dark: bool) {
    if webview_ptr.is_null() {
        return;
    }
    let Some(_mtm) = MainThreadMarker::new() else {
        return;
    };
    let (r, g, b) = if dark {
        (0x16u8, 0x17u8, 0x1du8)
    } else {
        (0xf6u8, 0xf7u8, 0xf9u8)
    };
    // SAFETY: `webview_ptr` 来自 Tauri `with_webview` 回调的主线程 `WKWebView*`，且仅调用
    // KVC 与经 `respondsToSelector:` 护航的公开 `underPageBackgroundColor` 属性。
    unsafe {
        let webview = &*(webview_ptr as *const AnyObject);
        let key = NSString::from_str("drawsBackground");
        let no = NSNumber::numberWithBool(false);
        let responds_kvc: bool = msg_send![webview, respondsToSelector: sel!(setValue:forKey:)];
        if responds_kvc {
            let _: () = msg_send![webview, setValue: &*no, forKey: &*key];
        }
        let responds_under: bool =
            msg_send![webview, respondsToSelector: sel!(setUnderPageBackgroundColor:)];
        if responds_under {
            let color = srgb(r, g, b);
            let _: () = msg_send![webview, setUnderPageBackgroundColor: &*color];
        }
    }
}

thread_local! {
    /// 主线程持有的纯 AppKit 启动封面视图；淡出或撤窗后立即释放（幂等）。
    static STARTUP_COVER: RefCell<Option<Retained<NSView>>> = const { RefCell::new(None) };
}

fn rect_top_left(parent_h: f64, x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, (parent_h - y - h).max(0.0)), NSSize::new(w.max(0.0), h.max(0.0)))
}

fn make_box(
    mtm: MainThreadMarker,
    frame: NSRect,
    fill: &NSColor,
    radius: f64,
    mask: NSAutoresizingMaskOptions,
) -> Retained<NSBox> {
    let bx = NSBox::initWithFrame(mtm.alloc::<NSBox>(), frame);
    bx.setBoxType(NSBoxType::Custom);
    bx.setTitlePosition(NSTitlePosition::NoTitle);
    bx.setBorderWidth(0.0);
    bx.setContentViewMargins(NSSize::new(0.0, 0.0));
    bx.setFillColor(fill);
    if radius > 0.0 {
        bx.setCornerRadius(radius);
    }
    bx.setAutoresizingMask(mask);
    bx
}

/// 在 `NSWindow.contentView` 最顶层安装极轻纯 AppKit 三栏骨架启动封面（零 `define_class!`、
/// 零位图、原生 Retina 锐利渲染），完全盖住 `WKWebView` 启动 `WebContent` XPC 期间的空白帧。
/// 必须在主线程（`.setup()`）调用。
pub(crate) fn install_startup_cover(window: &tauri::WebviewWindow, dark: bool) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Ok(ns_win_ptr) = window.ns_window() else {
        return;
    };
    if ns_win_ptr.is_null() {
        return;
    }
    // SAFETY: `ns_win_ptr` 来自当前主线程存活的 Tauri `WebviewWindow`。
    let ns_window: &NSWindow = unsafe { &*(ns_win_ptr as *const NSWindow) };
    let Some(content_view) = ns_window.contentView() else {
        return;
    };
    let bounds = content_view.bounds();
    let w = bounds.size.width.max(900.0);
    let h = bounds.size.height.max(640.0);

    let (canvas, sidebar, surface, border, pill, pill_soft) = if dark {
        (
            srgb(0x16, 0x17, 0x1d),
            srgb(0x1c, 0x1e, 0x25),
            srgb(0x22, 0x24, 0x2c),
            srgb(0x3b, 0x3e, 0x4a),
            srgb(0x2c, 0x30, 0x3a),
            srgb(0x25, 0x28, 0x31),
        )
    } else {
        (
            srgb(0xf6, 0xf7, 0xf9),
            srgb(0xf0, 0xf1, 0xf4),
            srgb(0xff, 0xff, 0xff),
            srgb(0xd6, 0xd9, 0xe0),
            srgb(0xdc, 0xdf, 0xe8),
            srgb(0xe6, 0xe9, 0xf0),
        )
    };

    let fill_all =
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable;
    let pin_top_width =
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMinYMargin;
    let pin_top_left =
        NSAutoresizingMaskOptions::ViewMaxXMargin | NSAutoresizingMaskOptions::ViewMinYMargin;
    let pin_left_height =
        NSAutoresizingMaskOptions::ViewMaxXMargin | NSAutoresizingMaskOptions::ViewHeightSizable;

    let root = make_box(
        mtm,
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h)),
        &canvas,
        0.0,
        fill_all,
    );
    root.setWantsLayer(true);

    // 与 `studio.css` 1280×820 断点（`<= 1350px`）严格一致的三栏几何：顶栏 62、侧栏 240、列表 370。
    let top_h = 62.0;
    let nav_w = if w <= 1120.0 {
        215.0
    } else if w <= 1350.0 {
        240.0
    } else {
        260.0
    };
    let list_w = if w <= 1120.0 {
        325.0
    } else if w <= 1350.0 {
        370.0
    } else {
        420.0
    };

    // 1. 顶栏
    let topbar = make_box(mtm, rect_top_left(h, 0.0, 0.0, w, top_h), &sidebar, 0.0, pin_top_width);
    root.addSubview(&topbar);
    let top_line = make_box(mtm, rect_top_left(h, 0.0, top_h - 1.0, w, 1.0), &border, 0.0, pin_top_width);
    root.addSubview(&top_line);
    let brand_pill = make_box(mtm, rect_top_left(h, 88.0, 23.0, 112.0, 16.0), &pill, 6.0, pin_top_left);
    root.addSubview(&brand_pill);
    let search_w = (w - nav_w - 40.0).clamp(230.0, 460.0);
    let search_box = make_box(
        mtm,
        rect_top_left(h, nav_w + 20.0, 13.0, search_w, 36.0),
        &surface,
        8.0,
        pin_top_left,
    );
    search_box.setBorderWidth(1.0);
    search_box.setBorderColor(&border);
    root.addSubview(&search_box);

    // 2. 左侧导航栏
    let nav_box = make_box(
        mtm,
        rect_top_left(h, 0.0, top_h, nav_w, h - top_h),
        &sidebar,
        0.0,
        pin_left_height,
    );
    root.addSubview(&nav_box);
    let nav_line = make_box(
        mtm,
        rect_top_left(h, nav_w - 1.0, top_h, 1.0, h - top_h),
        &border,
        0.0,
        pin_left_height,
    );
    root.addSubview(&nav_line);
    let nav_cta = make_box(
        mtm,
        rect_top_left(h, 14.0, top_h + 16.0, nav_w - 28.0, 34.0),
        &pill,
        8.0,
        pin_top_left,
    );
    root.addSubview(&nav_cta);
    for (idx, ratio) in [0.74, 0.62, 0.68, 0.56].iter().enumerate() {
        let item_y = top_h + 68.0 + (idx as f64) * 24.0;
        let item = make_box(
            mtm,
            rect_top_left(h, 14.0, item_y, (nav_w - 28.0) * ratio, 14.0),
            &pill_soft,
            6.0,
            pin_top_left,
        );
        root.addSubview(&item);
    }

    // 3. 中间邮件列表栏
    let list_line = make_box(
        mtm,
        rect_top_left(h, nav_w + list_w - 1.0, top_h, 1.0, h - top_h),
        &border,
        0.0,
        pin_left_height,
    );
    root.addSubview(&list_line);
    let head_h = 130.0;
    let head_line = make_box(
        mtm,
        rect_top_left(h, nav_w, top_h + head_h - 1.0, list_w - 1.0, 1.0),
        &border,
        0.0,
        pin_top_left,
    );
    root.addSubview(&head_line);
    root.addSubview(&make_box(
        mtm,
        rect_top_left(h, nav_w + 20.0, top_h + 22.0, 96.0, 10.0),
        &pill_soft,
        5.0,
        pin_top_left,
    ));
    root.addSubview(&make_box(
        mtm,
        rect_top_left(h, nav_w + 20.0, top_h + 58.0, 140.0, 22.0),
        &pill,
        6.0,
        pin_top_left,
    ));
    root.addSubview(&make_box(
        mtm,
        rect_top_left(h, nav_w + 20.0, top_h + 104.0, 128.0, 12.0),
        &pill_soft,
        5.0,
        pin_top_left,
    ));

    let row_inner_w = list_w - 40.0;
    for (idx, (top_ratio, bot_ratio)) in [
        (0.48, 0.82),
        (0.42, 0.76),
        (0.54, 0.88),
        (0.38, 0.70),
        (0.46, 0.80),
        (0.50, 0.78),
    ]
    .iter()
    .enumerate()
    {
        let row_y = top_h + head_h + (idx as f64) * 60.0;
        if row_y + 60.0 > h {
            break;
        }
        root.addSubview(&make_box(
            mtm,
            rect_top_left(h, nav_w + 20.0, row_y + 15.0, row_inner_w * top_ratio, 12.0),
            &pill,
            5.0,
            pin_top_left,
        ));
        root.addSubview(&make_box(
            mtm,
            rect_top_left(h, nav_w + 20.0, row_y + 35.0, row_inner_w * bot_ratio, 11.0),
            &pill_soft,
            5.0,
            pin_top_left,
        ));
        root.addSubview(&make_box(
            mtm,
            rect_top_left(h, nav_w, row_y + 59.0, list_w - 1.0, 1.0),
            &border,
            0.0,
            pin_top_left,
        ));
    }

    let root_view: Retained<NSView> = Retained::into_super(root);
    content_view.addSubview(&root_view);

    STARTUP_COVER.with(|slot| {
        if let Some(prev) = slot.borrow_mut().replace(root_view) {
            prev.removeFromSuperview();
        }
    });
}

/// 撤掉原生启动封面（幂等，仅主线程执行）：常规模式 140ms 平滑淡出并移除；
/// 开启「减弱动态效果」或进程退出时瞬撤。
pub(crate) fn dismiss_startup_cover_on_main_thread(instant: bool) {
    let Some(_mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some(cover) = STARTUP_COVER.with(|slot| slot.borrow_mut().take()) else {
        return;
    };
    let reduce_motion = NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion();
    if instant || reduce_motion {
        cover.removeFromSuperview();
        return;
    }
    let cover_anim = cover.clone();
    let cover_done = cover;
    let changes = RcBlock::new(move |ctx: NonNull<NSAnimationContext>| {
        // SAFETY: AppKit 传入当前有效的 `NSAnimationContext`。
        let ctx_ref = unsafe { ctx.as_ref() };
        ctx_ref.setDuration(0.14);
        cover_anim.animator().setAlphaValue(0.0);
    });
    let completion = RcBlock::new(move || {
        cover_done.removeFromSuperview();
    });
    NSAnimationContext::runAnimationGroup_completionHandler(&changes, Some(&completion));
}

/// 让本进程成为前台应用（`Accessory → Regular` 之后需要显式激活，窗口才会拿到键盘焦点）。
pub(crate) fn activate_app() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    // `activate` 只在 macOS 14+ 存在；旧 API 在所有受支持版本上都可用。
    #[allow(deprecated)]
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
}

/// ADR-0046：同步撤下主窗口（`orderOut:` 同时收走普通窗口与原生最小化在 Dock 的缩略图）并把进程
/// 降为 `Accessory`（`launchservicesd` 视角 `type="UIElement"`），再交还前台。必须在主线程调用；
/// 不在主线程时什么也不做。幂等：退出流水线与 `RunEvent::Exit` 兜底都会调。
pub(crate) fn demote_to_accessory_on_main_thread(window: Option<&tauri::WebviewWindow>) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    dismiss_startup_cover_on_main_thread(true);
    if let Some(window) = window {
        let _ = window.hide();
    }
    let ns_app = NSApplication::sharedApplication(mtm);
    ns_app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    ns_app.deactivate();
}

/// `applicationShouldTerminate:` 回调要找回的应用句柄。
static TERMINATE_APP: OnceLock<tauri::AppHandle> = OnceLock::new();

/// `NSApplicationTerminateReply`。
const NS_TERMINATE_CANCEL: usize = 0;
const NS_TERMINATE_NOW: usize = 1;

/// AppleEvent 属性 `keyAEQuitReason`（`'why?'`）：只有注销、重启、关机发出的退出事件才带它。
const KEY_AE_QUIT_REASON: u32 = u32::from_be_bytes(*b"why?");

/// ADR-0046：给 tao 的 app delegate（`TaoAppDelegateParent`，它没有实现
/// `applicationShouldTerminate:`）运行时补上这个方法。必须在主线程（`.setup()`）调用；
/// 重复调用无副作用。
///
/// 没有它时，Dock 右键「退出」/ `⌘Q` 走 `[NSApp terminate:]` → AppKit 默认 `NSTerminateNow`
/// → 直接 `applicationWillTerminate:` 结束进程，既绕过 `RunEvent::ExitRequested`（草稿不刷盘），
/// 也来不及切回 `Accessory`——进程以 `type="Foreground"` 死去，而 Agent 的 `parentASN` 指向它，
/// `launchservicesd` 于是把它记成 `exited-with-subordinates`，Dock 留下「正在后台运行」的幽灵图标。
pub(crate) fn install_terminate_handler(app: tauri::AppHandle) {
    let Some(mtm) = MainThreadMarker::new() else {
        eprintln!("[maild-ui] 退出拦截必须在主线程安装");
        return;
    };
    if TERMINATE_APP.set(app).is_err() {
        return;
    }
    let ns_app = NSApplication::sharedApplication(mtm);
    let Some(delegate) = ns_app.delegate() else {
        eprintln!("[maild-ui] NSApp 没有 delegate，Dock「退出」/ ⌘Q 不经过退出流水线");
        return;
    };
    let object: &AnyObject = delegate.as_ref();
    let cls = object.class() as *const AnyClass as *mut AnyClass;
    // SAFETY: `application_should_terminate` 的签名与类型编码 `Q@:@` 一致
    // （`NSApplicationTerminateReply` 是 `NSUInteger`）；`Imp` 只是擦除了签名的函数指针。
    let added = unsafe {
        let imp: Imp = std::mem::transmute::<
            extern "C-unwind" fn(&AnyObject, Sel, *mut AnyObject) -> usize,
            Imp,
        >(application_should_terminate);
        objc2::ffi::class_addMethod(
            cls,
            sel!(applicationShouldTerminate:),
            imp,
            c"Q@:@".as_ptr() as *const c_char,
        )
    };
    if !added.as_bool() {
        eprintln!("[maild-ui] delegate 已实现 applicationShouldTerminate:，保留原实现");
        return;
    }
    // NSApplication 在 `setDelegate:` 时缓存 delegate 的 `respondsToSelector:` 结果；运行时补上的
    // 方法要重设一次才会被看见。tao 自己持有 delegate 的强引用，这里的 `delegate` 也保证交换期间存活。
    ns_app.setDelegate(None);
    ns_app.setDelegate(Some(&delegate));
}

/// `-[NSApplicationDelegate applicationShouldTerminate:]`。
///
/// 常规退出（Dock「退出」、`⌘Q`、AppleScript `quit`）一律返回 `NSTerminateCancel`，改走
/// `request_close_and_exit`（用户发起，前端可否决）：tao 的 `app.exit(0)` 用的是 `[NSApp stop:]`
/// 而不是 `terminate:`，取消这次 terminate 既不弹「强制退出」也不妨碍随后的退出。
///
/// 注销 / 重启 / 关机例外：在那种场合返回 Cancel 会让系统提示「<产品名> 中断了注销」。此时同步降级
/// `Accessory` 后放行 `NSTerminateNow`（与 ADR-0046 之前一样来不及刷盘草稿，但不再留幽灵图标）。
extern "C-unwind" fn application_should_terminate(
    _this: &AnyObject,
    _cmd: Sel,
    _sender: *mut AnyObject,
) -> usize {
    let Some(app) = TERMINATE_APP.get() else {
        return NS_TERMINATE_NOW;
    };
    if system_session_ending() {
        use tauri::Manager as _;
        let state = app.state::<crate::AppState>();
        state.close_allowed.store(true, Ordering::SeqCst);
        state.exiting.store(true, Ordering::SeqCst);
        demote_to_accessory_on_main_thread(app.get_webview_window("main").as_ref());
        return NS_TERMINATE_NOW;
    }
    crate::request_close_and_exit(app, crate::CloseTrigger::User);
    NS_TERMINATE_CANCEL
}

/// 当前正在处理的 AppleEvent 是否带 `keyAEQuitReason`（系统注销、重启、关机）。菜单 `⌘Q`
/// 没有当前 AppleEvent；Dock「退出」的 `kAEQuitApplication` 不带退出原因。
fn system_session_ending() -> bool {
    // SAFETY: 只在主线程（AppKit 调用 delegate 时）进入；两个消息都是公开 Foundation API，
    // 返回值按可空对象指针处理。
    unsafe {
        let manager: *mut AnyObject =
            msg_send![class!(NSAppleEventManager), sharedAppleEventManager];
        let Some(manager) = manager.as_ref() else {
            return false;
        };
        let event: *mut AnyObject = msg_send![manager, currentAppleEvent];
        let Some(event) = event.as_ref() else {
            return false;
        };
        let reason: *mut AnyObject =
            msg_send![event, attributeDescriptorForKeyword: KEY_AE_QUIT_REASON];
        !reason.is_null()
    }
}

#[cfg(test)]
mod tests {
    use super::{rect_top_left, resolve_initial_dark};

    #[test]
    fn resolve_initial_dark_respects_explicit_override_over_system_theme() {
        assert!(resolve_initial_dark(Some("dark"), false));
        assert!(!resolve_initial_dark(Some("light"), true));
        assert!(resolve_initial_dark(None, true));
        assert!(!resolve_initial_dark(None, false));
        assert!(resolve_initial_dark(Some("system"), true));
        assert!(!resolve_initial_dark(Some("unknown"), false));
    }

    #[test]
    fn rect_top_left_converts_top_origin_to_appkit_bottom_left_coordinates() {
        let r = rect_top_left(820.0, 20.0, 62.0, 240.0, 100.0);
        assert_eq!(r.origin.x, 20.0);
        assert_eq!(r.origin.y, 658.0);
        assert_eq!(r.size.width, 240.0);
        assert_eq!(r.size.height, 100.0);
    }
}
