//! 默认前端（产品名见 `maild_brand::PRODUCT_NAME`）的 Tauri 后端（ADR-0024 决策 4，ADR-0031，ADR-0033）。
//!
//! 结构：`bridge`（对 daemon 的唯一出口，无窗口可测）→ `commands`（薄封装）→ 本文件的 `run`
//! （窗口、导航否决、自定义协议、事件泵、退出）。`html` 与 `documents` 是 HTML 原位阅读的
//! 重写器与令牌文档表，同样不依赖事件循环。webview 侧不知道 endpoint、token、协议或 DTO 校验。

pub mod bridge;
mod commands;
pub mod compose;
pub mod compose_files;
pub mod documents;
pub mod html;
pub mod instance_lock;
#[cfg(target_os = "macos")]
mod macos_app_languages;
#[cfg(target_os = "macos")]
mod macos_locale;
#[cfg(target_os = "macos")]
mod macos_quicklook;
#[cfg(target_os = "macos")]
mod macos_window;
pub mod mailbox;
pub mod quicklook;
pub mod remote_image;
pub mod system;
pub mod settings;
pub mod settings_packages;
mod shell_locale;
pub mod standalone_handoff;
pub mod trace;
pub mod translation;

/// Packaging contract (ADR-0039): only the `embedded` form serves its assets from the binary.
/// A default-form build would load `devUrl` from a local port, so `build-bundle.sh` and
/// `verify-bundle.sh` refuse any bundled `maild-ui` whose every slice lacks this marker.
#[cfg(feature = "embedded")]
#[used]
static EMBEDDED_CONTRACT: &str = maild_brand::ui_embedded_contract!();

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::{Emitter as _, Manager as _, Url, WindowEvent};

use bridge::UiLink;
pub use bridge::{
    Bridge, UiAgentInfo, UiBootstrapSnapshot, UiContactSuggestion, UiError, UiErrorCode, UiLocale,
    UiMailboxInvalidation, UiSnapshot, UiSummaryCursor, FRONTEND_ID, INTENT_AVAILABLE_EVENT,
    LINK_EVENT, LOCALE_EVENT, MAILBOX_CHANGED_EVENT, PROXY_EVENT, STATE_EVENT,
};
use documents::{
    document_response_for_query_async, navigation_verdict, not_found, part_response,
    remote_image_response, route, DocumentStore, ProtocolBase, Route, Verdict, SCHEME,
};
pub use translation::{
    TranslationManager, TranslationStoragePaths, TRANSLATION_PROGRESS_EVENT,
    TRANSLATION_PROVIDERS_EVENT,
};

/// 启动参数（由 `main.rs` 解析并透传真实活动配置目录与缓存命名空间）。
#[derive(Clone, Debug)]
pub struct LaunchOptions {
    /// 启动时是否传入了自定义连接参数（`--config/--url/--socket/--pipe`）；为真时禁用平台离线修复入口。
    pub custom_connection: bool,
    /// 真实活动配置父目录与翻译缓存命名空间（绝不静默回退默认 `AppPaths::discover()`）。
    pub translation_paths: TranslationStoragePaths,
}

pub struct AppState {
    pub bridge: Arc<Bridge>,
    pub documents: Arc<DocumentStore>,
    pub remote_images: Arc<remote_image::RemoteImageFetcher>,
    pub translation: Arc<TranslationManager>,
    pub quicklook: Arc<quicklook::QuickLookStore>,
    pub base: ProtocolBase,
    pub files: compose_files::FileSelections,
    pub packages: settings_packages::PackageSelections,
    pub close_allowed: AtomicBool,
    pub guard_ready: AtomicBool,
    /// P1-14：已有一次用户关闭请求发往前端且尚未确认或取消；第二次关闭将直接强退。
    pub close_pending: AtomicBool,
    /// ADR-0046：退出流水线（撤窗 → `Accessory` → `app.exit(0)`）已经启动；防重入。
    pub exiting: AtomicBool,
    /// P1-15：WKWebView WebContent 进程崩溃退避与重试上限状态机。
    pub crash_recovery: WebContentCrashRecovery,
    /// ADR-0048 决策 8（M2）：壳的语言列表，`ui_locale`、`maild://locale` 与原生菜单都读它。
    pub locale: shell_locale::ShellLocale,
    /// 启动时是否传入了自定义连接参数（`--config/--url/--socket/--pipe`）；为真时禁用平台离线修复入口。
    pub custom_connection: bool,
    /// 按需代理配置单次同步的已同步连接 epoch（启动阶段不主动发 `getProxyConfig` RPC）。
    proxy_synced_epoch: AtomicU64,
    proxy_sync_lock: tokio::sync::Mutex<()>,
}

impl AppState {
    /// 首次真正需要远图抓取或受控翻译时，按连接 epoch 单次拉取 `getProxyConfig { include_secret: true }`
    /// 并同步分发给 `RemoteImageFetcher` 与 `TranslationManager`（冷启动阶段 0 RPC）。
    pub(crate) async fn ensure_proxy_synced(&self) {
        let snap = self.bridge.snapshot();
        if snap.phase != "online" {
            return;
        }
        let epoch = snap.connection_epoch;
        if epoch > 0
            && self.proxy_synced_epoch.load(Ordering::Acquire) == epoch
            && self.remote_images.is_proxy_ready()
        {
            return;
        }
        let _guard = self.proxy_sync_lock.lock().await;
        let snap = self.bridge.snapshot();
        if snap.phase != "online" {
            return;
        }
        let epoch = snap.connection_epoch;
        if epoch > 0
            && self.proxy_synced_epoch.load(Ordering::Acquire) == epoch
            && self.remote_images.is_proxy_ready()
        {
            return;
        }
        let _ =
            sync_proxy_config_once(&self.bridge, &self.remote_images, &self.translation, 0).await;
        if self.remote_images.is_proxy_ready() {
            self.proxy_synced_epoch.store(epoch, Ordering::Release);
        }
    }
}

/// 起 Tauri 事件循环。必须在主线程调用；`tauri::async_runtime` 需已由调用方绑定到
/// 持有连接 actor 的 runtime（见 `main.rs`）。
pub fn run(bridge: Arc<Bridge>) -> Result<(), tauri::Error> {
    run_with_options(bridge, false)
}

/// 同 [`run`]，额外记录启动时是否使用了自定义连接参数。
pub fn run_with_options(bridge: Arc<Bridge>, custom_connection: bool) -> Result<(), tauri::Error> {
    let translation_paths = TranslationStoragePaths::resolve(None, None, None, None)
        .map_err(|err| tauri::Error::Io(std::io::Error::other(err)))?;
    run_with_launch_options(
        bridge,
        LaunchOptions {
            custom_connection,
            translation_paths,
        },
    )
}

/// 同 [`run`]，接收由 `main.rs` 从产品配置解析得到的真实 [`LaunchOptions`]。
pub fn run_with_launch_options(
    bridge: Arc<Bridge>,
    launch: LaunchOptions,
) -> Result<(), tauri::Error> {
    let documents = Arc::new(DocumentStore::new());
    let remote_images = Arc::new(remote_image::RemoteImageFetcher::new_lazy());
    let translation = Arc::new(TranslationManager::new_lazy(
        launch.translation_paths,
        bridge.clone(),
    ));
    let quicklook = Arc::new(quicklook::QuickLookStore::new());
    let base = ProtocolBase::for_platform();
    let initial_effective = shell_locale::ShellLocale::default()
        .initial_startup_effective(bridge.locale().effective);
    let initial_menu_locale =
        maild_l10n::negotiate(initial_effective.as_deref().unwrap_or_default());
    let locale = shell_locale::ShellLocale::with_initial_menu_locale(initial_menu_locale);
    let for_setup = bridge.clone();
    let for_proxy = bridge.clone();
    let for_focus = bridge.clone();
    let for_exit = bridge.clone();
    let remote_for_proxy = remote_images.clone();
    let translation_for_proxy = translation.clone();
    let documents_for_window = documents.clone();
    let base_for_window = base.clone();
    let builder = tauri::Builder::default();
    #[cfg(target_os = "macos")]
    let builder = builder.menu(move |app| macos_locale::menu_for(app, initial_menu_locale));
    // P1-15：使用 Tauri 2.11.5 原生 `Builder::on_web_content_process_terminate` 处理
    // WKWebView WebContent 进程异常终止（仅 macOS/iOS WKWebView 支持），不触碰 wry 0.55.1 的 `WryNavigationDelegate`。
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    let builder = builder.on_web_content_process_terminate(|webview| {
        handle_web_content_process_terminate(webview);
    });
    let app = builder
        .manage(AppState {
            bridge,
            documents,
            remote_images,
            translation,
            quicklook,
            base,
            files: compose_files::FileSelections::default(),
            packages: settings_packages::PackageSelections::default(),
            close_allowed: AtomicBool::new(false),
            guard_ready: AtomicBool::new(false),
            close_pending: AtomicBool::new(false),
            exiting: AtomicBool::new(false),
            crash_recovery: WebContentCrashRecovery::new(),
            locale,
            custom_connection: launch.custom_connection,
            proxy_synced_epoch: AtomicU64::new(0),
            proxy_sync_lock: tokio::sync::Mutex::new(()),
        })
        // ADR-0033 决策 4：文档与 part 只经令牌可达。处理器在 tokio 上异步跑——part 要经认证连接
        // 向 daemon 取字节；Phase 3 远程图片经 `RemoteImageFetcher`（走 `maild-proxy`）抓取。
        .register_asynchronous_uri_scheme_protocol(SCHEME, |context, request, responder| {
            let app = context.app_handle().clone();
            let path = request.uri().path().to_string();
            let query = request.uri().query().map(str::to_string);
            // 诊断：只记路由形状与令牌前 8 位，不记 URL 全文。
            eprintln!(
                "[maild-ui] 协议请求 {} {}",
                request.method(),
                path.chars().take(14).collect::<String>()
            );
            tauri::async_runtime::spawn(async move {
                let state = app.state::<AppState>();
                let response = match route(&path) {
                    Route::Doc(token) => match state.documents.get(&token) {
                        Some(document) => {
                            document_response_for_query_async(&document, query.as_deref()).await
                        }
                        None => not_found(),
                    },
                    Route::Part(token, part_index) => {
                        let budget = state.remote_images.budget();
                        match state
                            .bridge
                            .serve_part_bounded(&state.documents, &budget, &token, part_index)
                            .await
                        {
                            Ok((mime, bytes)) => part_response(&mime, bytes),
                            // 原因已在桥里进 stderr；对文档来说只是「图没有」。
                            Err(_) => not_found(),
                        }
                    }
                    Route::Remote(token, index) => {
                        state.ensure_proxy_synced().await;
                        match state
                            .remote_images
                            .serve_remote(&state.documents, &token, index)
                            .await
                        {
                            Ok(image) => remote_image_response(&image.content_type, image.bytes),
                            Err(_) => not_found(),
                        }
                    }
                    Route::Unknown => not_found(),
                };
                responder.respond(response);
            });
        })
        .invoke_handler(tauri::generate_handler![
            commands::ui_settings_profiles,
            commands::ui_oauth_start,
            commands::ui_oauth_status,
            commands::ui_oauth_cancel,
            commands::ui_settings_probe,
            commands::ui_settings_save_account,
            commands::ui_settings_account_action,
            commands::ui_settings_rules,
            commands::ui_settings_notification,
            commands::ui_settings_addresses,
            commands::ui_settings_address_action,
            commands::ui_settings_packages,
            commands::ui_settings_package_action,
            commands::ui_settings_rollback_preview,
            commands::ui_settings_rollback,
            commands::ui_settings_install,
            commands::ui_settings_cancel_package,
            commands::ui_settings_pick_package,
            commands::ui_senders,
            commands::ui_drafts,
            commands::ui_draft,
            commands::ui_new_draft,
            commands::ui_save_draft,
            commands::ui_reply_draft,
            commands::ui_send_draft,
            commands::ui_resolve_send,
            commands::ui_discard_draft,
            commands::ui_pick_files,
            commands::ui_upload_file,
            commands::ui_release_file,
            commands::ui_finish_upload,
            commands::ui_cancel_upload,
            commands::ui_compose_ready,
            commands::ui_cancel_close,
            commands::ui_finish_close,
            commands::ui_snapshot,
            commands::ui_bootstrap,
            commands::ui_mailbox_profiles,
            commands::ui_mailbox_query,
            commands::ui_mailbox_thread,
            commands::ui_mailbox_locate,
            commands::ui_mailbox_index,
            commands::ui_mailbox_write,
            commands::ui_mailbox_activity,
            commands::ui_mailbox_resolve,
            commands::ui_list_folders,
            commands::ui_list_messages,
            commands::ui_get_message,
            commands::ui_search_contacts,
            commands::ui_refresh,
            commands::ui_frontend_info,
            commands::ui_claim_intent,
            commands::ui_prepare_html,
            commands::ui_release_html,
            commands::ui_open_link,
            commands::ui_save_attachment,
            commands::ui_preview_attachment,
            commands::ui_close_attachment_preview,
            commands::ui_reading_policy,
            commands::ui_set_reading_policy,
            commands::ui_locale,
            commands::ui_locale_preference,
            commands::ui_set_locale_preference,
            commands::ui_proxy_config,
            commands::ui_set_proxy_config,
            commands::ui_test_proxy,
            commands::ui_sync_mailbox,
            commands::ui_sync_mailbox_scope,
            commands::ui_mailbox_sync_status,
            commands::ui_server_search,
            commands::ui_fetch_server_message,
            commands::ui_settings_discover_provider,
            commands::ui_discover_provider,
            commands::ui_open_external_url,
            commands::ui_open_native_recovery,
            commands::ui_translation_get_preference,
            commands::ui_translation_save_preference,
            commands::ui_translation_list_providers,
            commands::ui_translation_test_provider,
            commands::ui_translation_detect_language,
            commands::ui_translation_translate_html,
            commands::ui_translation_translate_plain,
            commands::ui_translation_cancel,
            commands::ui_translation_cache_stats,
            commands::ui_translation_clear_cache,
            commands::ui_unsubscribe_message,
            commands::ui_set_thread_muted,
            commands::ui_get_inbox_rules,
            commands::ui_set_inbox_rules,
            commands::ui_preview_inbox_rule_backfill,
            commands::ui_apply_inbox_rule_backfill,
            commands::ui_trace_milestone,
            commands::ui_first_paint_ready,
            commands::ui_sync_theme_preference,
        ])
        .setup(move |app| {
            // ADR-0045：`LSUIElement` 包以 `Accessory` 起步；窗口可见期间是 `Regular`
            // （系统菜单栏 `⌘C/⌘V`、`⌘Tab` 照常）。setup 就在主线程，直接切。
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Regular);
            create_main_window(app, documents_for_window, base_for_window)?;
            #[cfg(target_os = "macos")]
            macos_window::activate_app();
            // ADR-0046：Dock 右键「退出」与 `⌘Q` 走 `[NSApp terminate:]`，tao 的 delegate 不拦它；
            // 补上 `applicationShouldTerminate:`，统一路由进下面的退出流水线。
            #[cfg(target_os = "macos")]
            macos_window::install_terminate_handler(app.handle().clone());
            // P1-PR4 阶段 4：启动后台清扫上次 SIGKILL / 断电残留的 Quick Look 临时目录。
            tauri::async_runtime::spawn_blocking(|| {
                let _ = quicklook::sweep_stale_preview_dirs(&std::env::temp_dir());
            });
            spawn_state_pump(app.handle().clone(), for_setup);
            spawn_proxy_pump(
                app.handle().clone(),
                for_proxy,
                remote_for_proxy,
                translation_for_proxy,
            );
            Ok(())
        })
        .on_window_event(move |window, event| {
            // ADR-0045/0046：关闭 = 退出 UI 进程。窗口从不由系统直接销毁，一律走退出流水线：
            // 先撤下窗口与 Dock 图标再退出，WebView 内存全部释放；后台只剩 Agent 与菜单栏 `✉`。
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                request_close_and_exit(window.app_handle(), CloseTrigger::User);
            }
            if let WindowEvent::DragDrop(tauri::DragDropEvent::Drop { paths, .. }) = event {
                let selected: Vec<_> = paths
                    .iter()
                    .map(|path| window.state::<AppState>().files.select(path))
                    .collect();
                let _ = window.emit("maild://files-picked", selected);
            }
            // 通知点击、Dock 再次打开都落到同一个主窗口（UX-SPEC §11）：聚焦只发无载荷唤醒信号，
            // 由前端通过 `ui_claim_intent` 自主领取，Rust 绝不代为消费一次性意图。
            if matches!(event, WindowEvent::Focused(true)) && window.label() == "main" {
                emit_intent_available(window.app_handle(), &for_focus);
            }
        })
        .build(tauri::generate_context!())?;
    app.run(move |handle, event| {
        // ADR-0046：尚未走完退出流水线的退出请求一律拦下改走流水线；流水线自己的 `app.exit(0)`
        // 到这里时 `close_allowed` 已置位，直接放行。
        if let tauri::RunEvent::ExitRequested { api, .. } = &event {
            if !handle
                .state::<AppState>()
                .close_allowed
                .load(Ordering::SeqCst)
            {
                api.prevent_exit();
                request_close_and_exit(handle, CloseTrigger::User);
            }
        }
        // ADR-0044：Dock 点击、通知点击或菜单栏「写邮件 / 设置」经 NSWorkspace 重新打开已在运行的
        // 主 app bundle 时，窗口可能早已在前台，`Focused(true)` 不会再触发；Reopen 统一带回窗口并
        // 发送无载荷唤醒信号，由前端通过 `ui_claim_intent` 自主领取。
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = &event {
            show_and_activate_main_window(handle);
            let bridge = handle.state::<AppState>().bridge.clone();
            emit_intent_available(handle, &bridge);
        }
        if let tauri::RunEvent::Exit = event {
            // P1-PR4 阶段 3：退出前关闭 Quick Look 面板并清空会话临时目录。
            let ql = handle.state::<AppState>().quicklook.clone();
            #[cfg(target_os = "macos")]
            macos_quicklook::close_panel_on_main_thread(&ql);
            ql.cleanup_session_dir();
            // ADR-0046 最后一道防线：无论经哪条路走到这里，进程死前都已是 `Accessory`，
            // `launchservicesd` 不会把它记成 `exited-with-subordinates`。`Exit` 在主线程派发。
            #[cfg(target_os = "macos")]
            macos_window::demote_to_accessory_on_main_thread(None);
            // 关闭窗口 = 退出 UI 进程；daemon 不受影响——壳没有任何停止后台的调用面（决策 9）。
            let bridge = for_exit.clone();
            tauri::async_runtime::block_on(async move { bridge.shutdown().await });
        }
    });
    Ok(())
}

/// ADR-0045：把主窗口带回前台。macOS 上先切回 `Regular`（Dock 图标与系统菜单栏随窗口回来），
/// 再 `unminimize → show → set_focus` 并显式激活应用——黄灯 / `⌘M` 原生最小化在 Dock 的窗口
/// 也由此还原。任意线程可调：实际动作排到主线程。
pub(crate) fn show_and_activate_main_window(app: &tauri::AppHandle) {
    // ADR-0046：退出流水线已启动就不再把窗口与 Dock 图标请回来。
    if app.state::<AppState>().exiting.load(Ordering::SeqCst) {
        return;
    }
    let handle = app.clone();
    let scheduled = app.run_on_main_thread(move || {
        #[cfg(target_os = "macos")]
        let _ = handle.set_activation_policy(tauri::ActivationPolicy::Regular);
        if let Some(window) = handle.get_webview_window("main") {
            let _ = window.unminimize();
            let _ = window.show();
            let _ = window.set_focus();
        }
        #[cfg(target_os = "macos")]
        macos_window::activate_app();
    });
    if let Err(error) = scheduled {
        eprintln!("[maild-ui] 无法把主窗口带回前台: {error}");
    }
}

/// 后台停机（`agent/stopping`）时，前端收到 `maild://close-request` 后回调 `ui_finish_close` 的
/// 宽限期（P1-21：降为 300ms，使其干净落在 daemon `STOP_DRAIN_WINDOW` 350ms 之内）。
pub(crate) const CLOSE_REQUEST_GRACE: Duration = Duration::from_millis(300);

/// 撤窗并切到 `Accessory` 之后、真正退出之前留给主线程 CFRunLoop 的时间：让 WindowServer 与
/// `launchservicesd` 提交 `type="UIElement"` 并收走 Dock 图标，再让进程消失。
const DOCK_SETTLE: Duration = Duration::from_millis(50);

/// P1-15：WebContent 崩溃恢复的退避序列、最大自动重试次数与健康复位窗口。
#[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
pub(crate) const MAX_WEBCONTENT_CRASH_RETRIES: u32 = 3;
#[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
const WEBCONTENT_RETRY_BACKOFFS: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_millis(1_000),
    Duration::from_millis(3_000),
];
#[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
const WEBCONTENT_HEALTHY_WINDOW: Duration = Duration::from_secs(60);

/// WebContent 崩溃终止后的恢复决策（纯状态机输出，便于单测验证无无限循环）。
#[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CrashRecoveryAction {
    /// 正在退出或已有恢复重载在途，忽略。
    Ignore,
    /// 经过有界退避后导航回干净根页面（绝不自动重开崩信）。
    ReloadAfter { delay: Duration, attempt: u32 },
    /// 超过自动重试上限：一次性展示清晰恢复页，停止继续自动重载。
    ShowRecoveryPage { attempts: u32 },
    /// 恢复页本身也崩溃或已超上限：彻底停止自动重载，杜绝无限循环。
    Halt,
}

#[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
#[derive(Default, Debug)]
struct CrashRecoveryInner {
    consecutive_crashes: u32,
    last_crash: Option<Instant>,
    reload_in_flight: bool,
    recovery_page_shown: bool,
}

/// WKWebView WebContent 进程崩溃恢复状态机（P1-15）。
#[derive(Default, Debug)]
pub struct WebContentCrashRecovery {
    #[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
    inner: Mutex<CrashRecoveryInner>,
}

impl WebContentCrashRecovery {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
    pub(crate) fn on_terminate(&self, now: Instant, exiting: bool) -> CrashRecoveryAction {
        if exiting {
            return CrashRecoveryAction::Ignore;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.reload_in_flight {
            return CrashRecoveryAction::Ignore;
        }
        if inner
            .last_crash
            .is_some_and(|prev| now.saturating_duration_since(prev) >= WEBCONTENT_HEALTHY_WINDOW)
        {
            inner.consecutive_crashes = 0;
            inner.recovery_page_shown = false;
        }
        inner.last_crash = Some(now);
        inner.consecutive_crashes = inner.consecutive_crashes.saturating_add(1);
        if inner.consecutive_crashes <= MAX_WEBCONTENT_CRASH_RETRIES {
            inner.reload_in_flight = true;
            let idx = (inner.consecutive_crashes - 1) as usize;
            return CrashRecoveryAction::ReloadAfter {
                delay: WEBCONTENT_RETRY_BACKOFFS[idx],
                attempt: inner.consecutive_crashes,
            };
        }
        if !inner.recovery_page_shown {
            inner.recovery_page_shown = true;
            return CrashRecoveryAction::ShowRecoveryPage {
                attempts: inner.consecutive_crashes,
            };
        }
        CrashRecoveryAction::Halt
    }

    #[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
    pub(crate) fn finish_reload_attempt(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.reload_in_flight = false;
    }
}

/// 构造崩溃恢复时要导航到的干净应用根 URL：剥离路径/查询/锚点（不自动重开上次邮件）；
/// 若已达重试上限则附加 `?recovery=webcontent` 展示明确恢复页。
#[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
pub(crate) fn clean_recovery_url(
    current: Option<&Url>,
    dev_url: Option<&Url>,
    show_recovery_page: bool,
) -> Url {
    let mut base = if let Some(url) = current.filter(|u| {
        u.scheme() == "tauri"
            || (cfg!(windows) && u.host_str() == Some("tauri.localhost"))
            || dev_url.is_some_and(|dev| {
                u.scheme() == dev.scheme()
                    && u.host_str() == dev.host_str()
                    && u.port_or_known_default() == dev.port_or_known_default()
            })
    }) {
        let mut root = url.clone();
        root.set_path("/");
        root.set_query(None);
        root.set_fragment(None);
        root
    } else if let Some(dev) = dev_url {
        let mut root = dev.clone();
        root.set_path("/");
        root.set_query(None);
        root.set_fragment(None);
        root
    } else if cfg!(windows) {
        Url::parse("http://tauri.localhost/").expect("static fallback url")
    } else {
        Url::parse("tauri://localhost/").expect("static fallback url")
    };
    if show_recovery_page {
        base.set_query(Some("recovery=webcontent"));
    }
    base
}

/// Tauri 2.11.5 原生 `on_web_content_process_terminate` 回调（P1-15）。
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn handle_web_content_process_terminate(webview: &tauri::Webview) {
    let app = webview.app_handle().clone();
    let state = app.state::<AppState>();
    // 1. 立即重置关闭守卫与退出放行标志，防止崩溃后的无响应窗口卡死后续关闭。
    state.guard_ready.store(false, Ordering::SeqCst);
    state.close_allowed.store(false, Ordering::SeqCst);
    state.close_pending.store(false, Ordering::SeqCst);
    // 2. 清空全部打开的文档、交接缓存与启动预取槽，取消在途翻译/远图抓取，关闭 Quick Look 并清理会话目录，
    // 杜绝自动重开引发崩溃的邮件、重放崩溃前快照或残留临时附件。
    let cancelled_jobs = state.documents.clear_all();
    state.bridge.clear_recent_messages();
    state.bridge.invalidate_bootstrap_prefetch();
    {
        let ql = state.quicklook.clone();
        #[cfg(target_os = "macos")]
        {
            let _ = app.run_on_main_thread(move || {
                macos_quicklook::close_panel_on_main_thread(&ql);
                ql.cleanup_session_dir();
            });
        }
        #[cfg(not(target_os = "macos"))]
        ql.cleanup_session_dir();
    }
    if !cancelled_jobs.is_empty() {
        let translation = state.translation.clone();
        tauri::async_runtime::spawn(async move {
            for job_id in cancelled_jobs {
                translation.notify_daemon_cancel_if_external(&job_id).await;
            }
        });
    }
    let exiting = state.exiting.load(Ordering::SeqCst);
    dismiss_startup_cover(&app, true);
    let action = state.crash_recovery.on_terminate(Instant::now(), exiting);
    let current_url = webview.url().ok();
    let dev_url = if cfg!(dev) {
        app.config().build.dev_url.clone()
    } else {
        None
    };
    match action {
        CrashRecoveryAction::Ignore => {}
        CrashRecoveryAction::ReloadAfter { delay, attempt } => {
            eprintln!(
                "[maild-ui] WebContent 进程异常终止，将在 {}ms 后执行第 {attempt}/{MAX_WEBCONTENT_CRASH_RETRIES} 次干净恢复重载（不自动重开上次邮件）",
                delay.as_millis()
            );
            let target_url = clean_recovery_url(current_url.as_ref(), dev_url.as_ref(), false);
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(delay).await;
                let state = app.state::<AppState>();
                state.crash_recovery.finish_reload_attempt();
                if state.exiting.load(Ordering::SeqCst) {
                    return;
                }
                let handle = app.clone();
                let _ = app.run_on_main_thread(move || {
                    if let Some(window) = handle.get_webview_window("main") {
                        if let Err(err) = window.navigate(target_url) {
                            eprintln!("[maild-ui] WebContent 崩溃恢复导航失败: {err}");
                        }
                    }
                });
            });
        }
        CrashRecoveryAction::ShowRecoveryPage { attempts } => {
            eprintln!(
                "[maild-ui] WebContent 进程连续崩溃 {attempts} 次，已达自动恢复上限，停止自动重载并显示恢复页面"
            );
            let target_url = clean_recovery_url(current_url.as_ref(), dev_url.as_ref(), true);
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || {
                if let Some(window) = handle.get_webview_window("main") {
                    if let Err(err) = window.navigate(target_url) {
                        eprintln!("[maild-ui] 无法显示 WebContent 恢复页面: {err}");
                    }
                }
            });
        }
        CrashRecoveryAction::Halt => {
            eprintln!("[maild-ui] WebContent 恢复页面再次崩溃，已彻底停止自动重载循环");
        }
    }
}

/// 谁在请求退出 UI（ADR-0046）。决定前端能否否决这次关闭。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CloseTrigger {
    /// 红灯 `×`、`⌘Q`、Dock 右键「退出」、`ExitRequested`：前端 `closeWindow()` 可以否决
    /// （未保存设置的确认、上传未完成、发送中），首次关闭无短超时（防最小化/JS 节流误杀）；
    /// 若首次关闭仍挂起未响应时用户再次触发关闭，第二次关闭直接干净强退（P1-14）。
    User,
    /// 菜单栏「退出 <产品名>」→ daemon `agent/stopping`：后台正在停机，`CLOSE_REQUEST_GRACE`
    /// 后无论前端是否回应都退出。
    AgentStopping,
}

/// 关闭请求状态机裁决结果（纯函数，便于单测覆盖 ADR-0046 与 P1-14 不变量）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CloseDecision {
    Ignore,
    ExitNow,
    ForceExitSecondClose,
    AskFrontend { grace: Option<Duration> },
}

pub(crate) fn decide_close_request(
    exiting: &AtomicBool,
    guard_ready: &AtomicBool,
    close_allowed: &AtomicBool,
    close_pending: &AtomicBool,
    trigger: CloseTrigger,
) -> CloseDecision {
    if exiting.load(Ordering::SeqCst) {
        return CloseDecision::Ignore;
    }
    if !guard_ready.load(Ordering::SeqCst) || close_allowed.load(Ordering::SeqCst) {
        return CloseDecision::ExitNow;
    }
    match trigger {
        CloseTrigger::User => {
            if close_pending.swap(true, Ordering::SeqCst) {
                CloseDecision::ForceExitSecondClose
            } else {
                CloseDecision::AskFrontend { grace: None }
            }
        }
        CloseTrigger::AgentStopping => {
            close_pending.store(true, Ordering::SeqCst);
            CloseDecision::AskFrontend {
                grace: Some(CLOSE_REQUEST_GRACE),
            }
        }
    }
}

/// ADR-0046 + P1-14：所有「请退出 UI」入口的唯一收口——红灯 `×`、`⌘Q`、Dock 右键「退出」、
/// `RunEvent::ExitRequested` 与菜单栏「退出 <产品名>」触发的 `agent/stopping`。
///
/// 写信页装好关闭守卫（`ui_compose_ready`）时，首次 `CloseTrigger::User` 发 `maild://close-request`
/// 让前端刷盘草稿或弹窗确认（绝不加短计时强退，保护最小化/JS 节流场景）；若前一次关闭仍挂起时
/// 用户再次触发关闭，第二次关闭直接进 `retire_and_exit` 干净退出。`CloseTrigger::AgentStopping`
/// 在 `CLOSE_REQUEST_GRACE`（300ms）后兜底退出。没有守卫时直接退出。任意线程可调，不阻塞调用方。
pub(crate) fn request_close_and_exit(app: &tauri::AppHandle, trigger: CloseTrigger) {
    let state = app.state::<AppState>();
    let decision = decide_close_request(
        &state.exiting,
        &state.guard_ready,
        &state.close_allowed,
        &state.close_pending,
        trigger,
    );
    match decision {
        CloseDecision::Ignore => {}
        CloseDecision::ExitNow => {
            retire_and_exit(app.clone());
        }
        CloseDecision::ForceExitSecondClose => {
            eprintln!("[maild-ui] 收到第二次关闭请求（前次尚未回应），直接干净退出");
            retire_and_exit(app.clone());
        }
        CloseDecision::AskFrontend { grace } => {
            if let Err(error) = app.emit("maild://close-request", ()) {
                eprintln!("[maild-ui] 无法通知前端保存草稿，直接退出: {error}");
                retire_and_exit(app.clone());
                return;
            }
            if let Some(grace) = grace {
                let handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(grace).await;
                    if !handle.state::<AppState>().exiting.load(Ordering::SeqCst) {
                        eprintln!("[maild-ui] 前端未在宽限期内完成关闭，直接退出");
                        retire_and_exit(handle);
                    }
                });
            }
        }
    }
}

/// ADR-0046：退出流水线本体，幂等。主线程上同步撤下主窗口（含原生最小化缩略图）并切到
/// `Accessory`，等它完成后再留 `DOCK_SETTLE` 给 runloop 提交，最后 `app.exit(0)`。
///
/// 次序是零残留的关键：进程若以 `type="Foreground"` 死去，Agent 的 `parentASN` 仍指向它，
/// Dock 就会留下「<产品名> 正在后台运行」的幽灵图标。
pub(crate) fn retire_and_exit(app: tauri::AppHandle) {
    {
        let state = app.state::<AppState>();
        state.close_allowed.store(true, Ordering::SeqCst);
        state.close_pending.store(false, Ordering::SeqCst);
        if state.exiting.swap(true, Ordering::SeqCst) {
            return;
        }
    }
    tauri::async_runtime::spawn(async move {
        let (done, retired) = tokio::sync::oneshot::channel();
        let handle = app.clone();
        let scheduled = app.run_on_main_thread(move || {
            let ql = handle.state::<AppState>().quicklook.clone();
            #[cfg(target_os = "macos")]
            macos_quicklook::close_panel_on_main_thread(&ql);
            ql.cleanup_session_dir();
            let window = handle.get_webview_window("main");
            #[cfg(target_os = "macos")]
            macos_window::demote_to_accessory_on_main_thread(window.as_ref());
            #[cfg(not(target_os = "macos"))]
            if let Some(window) = window {
                let _ = window.hide();
            }
            let _ = done.send(());
        });
        match scheduled {
            Ok(()) => {
                let _ = retired.await;
            }
            Err(error) => eprintln!("[maild-ui] 无法在主线程撤下窗口: {error}"),
        }
        tokio::time::sleep(DOCK_SETTLE).await;
        app.exit(0);
    });
}

/// 与 Studio `--studio-canvas` token 严格一致的原生窗口背景色（避免深/浅色首帧闪烁）。
pub(crate) fn initial_window_background_color(system_dark: bool) -> tauri::utils::config::Color {
    if system_dark {
        tauri::utils::config::Color(0x16, 0x17, 0x1d, 0xff)
    } else {
        tauri::utils::config::Color(0xf6, 0xf7, 0xf9, 0xff)
    }
}

/// 原生 AppKit 启动封面层的最长兜底时间：即便 WebContent 或 JS 异常未上报首帧，到期后也必定撤除。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const STARTUP_COVER_FAILSAFE: Duration = Duration::from_millis(2_500);

/// 撤掉原生 AppKit 启动封面层（幂等，任意线程可调，自动派发至主线程；非 macOS 为无操作）。
pub(crate) fn dismiss_startup_cover(app: &tauri::AppHandle, instant: bool) {
    #[cfg(target_os = "macos")]
    {
        let _ = app.run_on_main_thread(move || {
            macos_window::dismiss_startup_cover_on_main_thread(instant);
        });
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, instant);
    }
}

fn platform_prefers_dark() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos_window::initial_prefers_dark()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// 主窗口参数（原 `tauri.conf.json` 的 `app.windows[0]`）。改成程序化创建是为了挂导航否决与
/// 弹窗拒绝（ADR-0033 决策 10）；始终立即可见（绝不用 `visible: false` 等 `rAF`，杜绝隐藏
/// `WKWebView` 节流死锁与 JS 抛错致永久不可见），并预设匹配画布的原生 `background_color`。
fn main_window_config() -> tauri::utils::config::WindowConfig {
    tauri::utils::config::WindowConfig {
        label: "main".into(),
        title: maild_brand::PRODUCT_NAME.into(),
        width: 1280.0,
        height: 820.0,
        min_width: Some(900.0),
        min_height: Some(640.0),
        center: true,
        visible: true,
        background_color: Some(initial_window_background_color(platform_prefers_dark())),
        title_bar_style: tauri::TitleBarStyle::Overlay,
        hidden_title: true,
        ..Default::default()
    }
}

/// 应用自身的 URL：内嵌形态是 `tauri://localhost`，开发形态是配置里的 `devUrl`（只在 `cfg(dev)` 放行）。
fn app_url_allower(app: &tauri::App) -> impl Fn(&Url) -> bool + Send + Sync + 'static {
    let dev_url = if cfg!(dev) {
        app.config().build.dev_url.clone()
    } else {
        None
    };
    move |url: &Url| {
        if url.scheme() == "tauri" {
            return true;
        }
        match &dev_url {
            Some(dev) => {
                url.scheme() == dev.scheme()
                    && url.host_str() == dev.host_str()
                    && url.port_or_known_default() == dev.port_or_known_default()
            }
            None => false,
        }
    }
}

/// 在 HTML 首帧绘制前同步套用用户保存在 `localStorage` 中的手动主题偏好（`light`/`dark`），
/// 避免静态骨架 `.fp-boot` 与用户手选主题相反时产生亮↔暗闪屏；读取异常或跟随系统时静默回退。
pub(crate) fn startup_theme_init_script() -> &'static str {
    concat!(
        "(function(){try{",
        "var raw=window.localStorage&&window.localStorage.getItem('maild.ui.preferences.v1');",
        "if(!raw)return;",
        "var prefs=JSON.parse(raw);",
        "if(prefs&&(prefs.theme==='dark'||prefs.theme==='light')&&document.documentElement){",
        "document.documentElement.dataset.theme=prefs.theme;",
        "document.documentElement.dataset.studioTheme=prefs.theme;",
        "}",
        "}catch(_){}})();"
    )
}

fn create_main_window(
    app: &tauri::App,
    documents: Arc<DocumentStore>,
    base: ProtocolBase,
) -> tauri::Result<()> {
    let app_allows = app_url_allower(app);
    let handle = app.handle().clone();
    let initial_effective = {
        let state = app.state::<AppState>();
        state
            .locale
            .initial_startup_effective(state.bridge.locale().effective)
    };
    let locale_init_script =
        shell_locale::startup_init_script(initial_effective.as_deref(), trace::is_enabled());
    let initial_dark = platform_prefers_dark();
    let window = tauri::WebviewWindowBuilder::from_config(app, &main_window_config())?
        .initialization_script(&locale_init_script)
        .initialization_script(startup_theme_init_script())
        // ADR-0033 决策 2/6：wry 对每一个导航动作（含 iframe 子框架）回调。除应用自身与 `/doc/`
        // 之外一律取消；邮件链接翻译成事件，文档原地不动。
        .on_navigation(
            move |url| match navigation_verdict(url, &base, &app_allows) {
                Verdict::Allow => {
                    if url.scheme() == SCHEME {
                        eprintln!("[maild-ui] 放行文档导航 {}", url.scheme());
                    }
                    true
                }
                Verdict::Deny => {
                    eprintln!(
                        "[maild-ui] 拒绝导航: {}://{}",
                        url.scheme(),
                        url.host_str().unwrap_or("")
                    );
                    false
                }
                Verdict::Link { token, index } => {
                    eprintln!("[maild-ui] 邮件链接被点击（第 {index} 项），取消导航并交给确认面板");
                    emit_link(&handle, &documents, &token, index);
                    false
                }
            },
        )
        // sandbox 已经挡了弹窗；这是第二道。
        .on_new_window(|_url, _features| tauri::webview::NewWindowResponse::Deny)
        .build()?;
    #[cfg(target_os = "macos")]
    {
        let _ = window.with_webview(move |wv| {
            macos_window::configure_webview_background(wv.inner(), initial_dark);
        });
        macos_window::install_startup_cover(&window, initial_dark);
        let failsafe_handle = app.handle().clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(STARTUP_COVER_FAILSAFE).await;
            dismiss_startup_cover(&failsafe_handle, false);
        });
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (window, initial_dark);
    trace::record("window_created");
    Ok(())
}

fn emit_link(app: &tauri::AppHandle, documents: &DocumentStore, token: &str, index: usize) {
    let Some(document) = documents.get(token) else {
        return;
    };
    let Some(link) = document.links.get(index) else {
        return;
    };
    let payload = UiLink {
        token: token.to_string(),
        index,
        href: link.href.clone(),
        kind: link.kind,
        host: link.host.clone(),
    };
    if let Err(error) = app.emit(LINK_EVENT, &payload) {
        eprintln!("[maild-ui] 推送链接事件失败: {error}");
    }
}

/// 单次拉取 `getProxyConfig { include_secret: true }` 并同步分发给 `RemoteImageFetcher` 与
/// `TranslationManager`，消除启动、代理变更推送与滞后全量同步时的重复 `getProxyConfig` RPC。
async fn sync_proxy_config_once(
    bridge: &Bridge,
    remote_images: &remote_image::RemoteImageFetcher,
    translation: &TranslationManager,
    generation: u64,
) -> Option<maild_client::ProxyConfigResult> {
    match bridge.proxy_config_with_secret().await {
        Ok(result) => {
            let (config, system) = remote_image::convert_client_proxy_result(&result);
            remote_images.apply_proxy_config(config.clone(), system.clone(), generation);
            translation.apply_proxy_snapshot(config, system, generation);
            Some(result)
        }
        Err(error) if error.reason == "proxy_unsupported" => {
            let system = tokio::task::spawn_blocking(maild_proxy::detect_system_proxy)
                .await
                .unwrap_or_default();
            remote_images.apply_proxy_config(
                maild_proxy::ProxyConfig::default(),
                system.clone(),
                generation,
            );
            translation.apply_proxy_snapshot(
                maild_proxy::ProxyConfig::default(),
                system,
                generation,
            );
            None
        }
        Err(error) => {
            translation.record_proxy_fetch_failure();
            eprintln!(
                "[maild-ui] 同步代理配置失败: code={:?}, reason={}",
                error.code, error.reason
            );
            None
        }
    }
}

/// 连接快照单向推送：每次 `ViewState` 变化投影一次发给 webview；上线或收到 `frontend/intent`
/// 推送时仅发无载荷唤醒信号 `maild://intent-available`（绝不在 Rust 侧消费一次性意图）。
/// 代理配置与外部翻译插件清单改为首次远图/翻译需求时按需同步，冷启动零多余 RPC。
fn spawn_state_pump(app: tauri::AppHandle, bridge: Arc<Bridge>) {
    tauri::async_runtime::spawn(async move {
        let mut state = bridge.subscribe();
        let mut was_online = false;
        let mut traced_first_online = false;
        let mut seen_intent_epoch = 0;
        let mut shutdown_seen = false;
        // 与 actor 初值一致：启动时还没有偏好，webview 与菜单都在基础语言。
        let mut seen_locale: Option<Vec<String>> = None;
        loop {
            let (snapshot, intent_epoch, shutdown_requested, locale) = {
                let current = state.borrow_and_update();
                (
                    bridge.project(&current),
                    current.intent_epoch,
                    current.shutdown_requested,
                    current.locale.clone(),
                )
            };
            let online = snapshot.phase == "online";
            if online && !traced_first_online {
                traced_first_online = true;
                trace::record("first_online");
            }
            if let Err(error) = app.emit(STATE_EVENT, &snapshot) {
                eprintln!("[maild-ui] 推送连接快照失败: {error}");
            }
            // ADR-0048：daemon 的偏好列表变了才重新解析壳的列表（M2：跟随系统时按本进程的语言，
            // 含系统设置给本 app 单独设的语言），之后转发给 webview、按同一规则重建原生菜单；
            // macOS 上先把模式镜像到本 app 的 AppleLanguages（M1，系统画的文字下次启动跟随）。
            if locale_changed(&mut seen_locale, locale) {
                shell_locale::spawn_refresh(app.clone(), bridge.clone(), seen_locale.clone());
            }
            // ADR-0045：daemon 推来 `frontend/intent`——菜单栏、通知或再次打开主 app bundle 排了意图。
            // 窗口可能正原生最小化在 Dock，或已被别处藏起（`Accessory` 收不到可靠的 Reopen），
            // 这里直接 unminimize 带回前台再领取。
            // ADR-0046：daemon 推来 `agent/stopping`（菜单栏「退出 <产品名>」）——随后台一起离场。
            // 打开着或原生最小化的窗口都经同一条流水线刷盘草稿、撤下 Dock 图标再退出。
            if shutdown_began(&mut shutdown_seen, shutdown_requested) {
                request_close_and_exit(&app, CloseTrigger::AgentStopping);
            }
            let wakeup =
                decide_intent_wakeup(&mut seen_intent_epoch, intent_epoch, online, was_online);
            if wakeup.show_window {
                show_and_activate_main_window(&app);
            }
            if wakeup.emit_available {
                emit_intent_available_if_online(&app, true);
            }
            if online {
                spawn_compat_check(bridge.clone());
            }
            was_online = online;
            tokio::select! {
                changed = state.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                () = bridge.compat_changed() => {}
            }
        }
    });
}

/// 转发后台的 `preferences/proxy` 与 `translation/providers` 推送事件给 webview，并热刷新
/// [`remote_image::RemoteImageFetcher`] 与 [`TranslationManager`]（含滞后/重连后的全量同步）。
fn spawn_proxy_pump(
    app: tauri::AppHandle,
    bridge: Arc<Bridge>,
    remote_images: Arc<remote_image::RemoteImageFetcher>,
    translation: Arc<TranslationManager>,
) {
    tauri::async_runtime::spawn(async move {
        let mut events = bridge.subscribe_events();
        loop {
            match events.recv().await {
                Ok(maild_app::AppEvent::Notification(
                    maild_client::ServerNotification::ProxyPreference(event),
                )) => {
                    let generation = event.generation;
                    let payload = settings::UiProxyEvent::from(*event);
                    if let Err(error) = app.emit(PROXY_EVENT, &payload) {
                        eprintln!("[maild-ui] 推送代理偏好事件失败: {error}");
                    }
                    let _ =
                        sync_proxy_config_once(&bridge, &remote_images, &translation, generation)
                            .await;
                    if remote_images.is_proxy_ready() {
                        let epoch = bridge.snapshot().connection_epoch;
                        if epoch > 0 {
                            app.state::<AppState>()
                                .proxy_synced_epoch
                                .store(epoch, Ordering::Release);
                        }
                    }
                }
                Ok(maild_app::AppEvent::Notification(
                    maild_client::ServerNotification::TranslationProviders(event),
                )) => {
                    if let Some(merged) = translation.apply_external_providers_snapshot(*event) {
                        if let Err(error) = app.emit(TRANSLATION_PROVIDERS_EVENT, &merged) {
                            eprintln!("[maild-ui] 推送翻译插件事件失败: {error}");
                        }
                    }
                }
                Ok(maild_app::AppEvent::Notification(
                    maild_client::ServerNotification::MailboxChanged(event),
                )) => {
                    let payload = UiMailboxInvalidation {
                        scope: if event.scope.is_empty() {
                            "all".into()
                        } else {
                            event.scope
                        },
                        account: event.account,
                        folder: event.folder,
                        rev: event.rev,
                        lagged: false,
                    };
                    if let Err(error) = app.emit(MAILBOX_CHANGED_EVENT, &payload) {
                        eprintln!("[maild-ui] 推送信箱失效提示失败: {error}");
                    }
                }
                Ok(maild_app::AppEvent::Notification(
                    maild_client::ServerNotification::StreamLagged { .. },
                )) => {
                    let payload = UiMailboxInvalidation {
                        scope: "all".into(),
                        account: None,
                        folder: None,
                        rev: 0,
                        lagged: true,
                    };
                    if let Err(error) = app.emit(MAILBOX_CHANGED_EVENT, &payload) {
                        eprintln!("[maild-ui] 推送流式滞后事件失败: {error}");
                    }
                }
                Ok(maild_app::AppEvent::Notification(
                    maild_client::ServerNotification::MessageReceived(msg),
                )) => {
                    // 兼容旧版 daemon 仍推 `message/received`：投影为轻量失效提示（不传正文）。
                    let payload = UiMailboxInvalidation {
                        scope: if msg.folder.is_empty() {
                            "account".into()
                        } else {
                            "folder".into()
                        },
                        account: (!msg.account.is_empty()).then_some(msg.account),
                        folder: (!msg.folder.is_empty()).then_some(msg.folder),
                        rev: 0,
                        lagged: false,
                    };
                    if let Err(error) = app.emit(MAILBOX_CHANGED_EVENT, &payload) {
                        eprintln!("[maild-ui] 推送兼容信箱失效提示失败: {error}");
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let payload = UiMailboxInvalidation {
                        scope: "all".into(),
                        account: None,
                        folder: None,
                        rev: 0,
                        lagged: true,
                    };
                    let _ = app.emit(MAILBOX_CHANGED_EVENT, &payload);
                    app.state::<AppState>()
                        .proxy_synced_epoch
                        .store(0, Ordering::Release);
                    if remote_images.is_proxy_ready() {
                        if let Some(result) =
                            sync_proxy_config_once(&bridge, &remote_images, &translation, 0).await
                        {
                            let epoch = bridge.snapshot().connection_epoch;
                            if epoch > 0 {
                                app.state::<AppState>()
                                    .proxy_synced_epoch
                                    .store(epoch, Ordering::Release);
                            }
                            let config = settings::UiProxyConfig::from(result);
                            let payload = settings::UiProxyEvent::from_config(config, 0);
                            let _ = app.emit(PROXY_EVENT, &payload);
                        }
                    }
                    if translation.has_synced_external_providers() {
                        if let Ok(providers) = translation.sync_external_providers_from_daemon().await {
                            let _ = app.emit(TRANSLATION_PROVIDERS_EVENT, &providers);
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    });
}

/// `intent_epoch` 是否比上次看到的大（ADR-0045）；是则记下新值。
fn intent_woke(seen: &mut u64, current: u64) -> bool {
    if current > *seen {
        *seen = current;
        true
    } else {
        false
    }
}

/// actor 的 `locale` 是否与上次转发的不同（ADR-0048）；是则记下新值。其他快照字段变化不重复转发。
fn locale_changed(seen: &mut Option<Vec<String>>, current: Option<Vec<String>>) -> bool {
    if *seen == current {
        return false;
    }
    *seen = current;
    true
}

/// `shutdown_requested` 是否第一次变成 `true`（ADR-0046）；是则记下。
fn shutdown_began(seen: &mut bool, current: bool) -> bool {
    let began = current && !*seen;
    *seen |= current;
    began
}

/// 每个新连接 epoch 握手一次（ADR-0016）；结论变化由状态泵补推快照，横幅与写入闸门随之更新。
fn spawn_compat_check(bridge: Arc<Bridge>) {
    tauri::async_runtime::spawn(async move {
        bridge.check_compat().await;
    });
}

/// 状态泵针对意图相关信号的纯裁决结果（不消费一次性意图）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IntentWakeupDecision {
    pub show_window: bool,
    pub emit_available: bool,
}

/// 根据快照状态决定是否拉回主窗口及是否向 webview 发送 `maild://intent-available` 唤醒信号。
/// 关键不变量：本路径绝不调用 `claim_intent()`，所有一次性意图仅由前端经 `ui_claim_intent` 消费。
pub(crate) fn decide_intent_wakeup(
    seen_intent_epoch: &mut u64,
    intent_epoch: u64,
    online: bool,
    was_online: bool,
) -> IntentWakeupDecision {
    if intent_woke(seen_intent_epoch, intent_epoch) {
        IntentWakeupDecision {
            show_window: true,
            emit_available: online,
        }
    } else if online && !was_online {
        IntentWakeupDecision {
            show_window: false,
            emit_available: true,
        }
    } else {
        IntentWakeupDecision {
            show_window: false,
            emit_available: false,
        }
    }
}

/// 在线时发送无载荷唤醒信号 `maild://intent-available`；离线时跳过（上线沿与前端启动首拉会兜底）。
/// 绝不消费 `FrontendBroker` 的一次性意图。
pub(crate) fn notify_intent_available(
    online: bool,
    mut emit_wakeup: impl FnMut(&'static str),
) -> bool {
    if !online {
        return false;
    }
    emit_wakeup(INTENT_AVAILABLE_EVENT);
    true
}

fn emit_intent_available(app: &tauri::AppHandle, bridge: &Bridge) {
    emit_intent_available_if_online(app, bridge.snapshot().phase == "online");
}

fn emit_intent_available_if_online(app: &tauri::AppHandle, online: bool) {
    notify_intent_available(online, |event| {
        if let Err(error) = app.emit(event, ()) {
            eprintln!("[maild-ui] 推送意图唤醒信号失败: {error}");
        }
    });
}

#[cfg(test)]
mod intent_tests {
    use super::*;

    #[test]
    fn wakeup_signals_never_consume_queued_intents_until_frontend_claims() {
        let queue = std::sync::Mutex::new(std::collections::VecDeque::from([
            "intent-1", "intent-2",
        ]));
        let mut emitted_events = Vec::new();
        let mut seen_epoch = 0;

        // Offline startup snapshot does not emit wakeup or consume intents.
        assert_eq!(
            decide_intent_wakeup(&mut seen_epoch, 0, false, false),
            IntentWakeupDecision {
                show_window: false,
                emit_available: false,
            }
        );
        assert!(!notify_intent_available(false, |event| emitted_events.push(event)));
        assert_eq!(queue.lock().unwrap().len(), 2);

        // Online transition emits payload-less wakeup without touching the queue.
        let on_online = decide_intent_wakeup(&mut seen_epoch, 0, true, false);
        assert_eq!(
            on_online,
            IntentWakeupDecision {
                show_window: false,
                emit_available: true,
            }
        );
        assert!(notify_intent_available(on_online.emit_available, |event| {
            emitted_events.push(event)
        }));

        // Steady online tick does not spuriously re-emit.
        assert_eq!(
            decide_intent_wakeup(&mut seen_epoch, 0, true, true),
            IntentWakeupDecision {
                show_window: false,
                emit_available: false,
            }
        );

        // New daemon intent push wakes window + emits wakeup without consuming.
        let on_push = decide_intent_wakeup(&mut seen_epoch, 1, true, true);
        assert_eq!(
            on_push,
            IntentWakeupDecision {
                show_window: true,
                emit_available: true,
            }
        );
        assert!(notify_intent_available(on_push.emit_available, |event| {
            emitted_events.push(event)
        }));

        // Window focus / macOS reopen emit wakeups without consuming.
        assert!(notify_intent_available(true, |event| emitted_events.push(event)));

        assert_eq!(
            emitted_events,
            vec![
                INTENT_AVAILABLE_EVENT,
                INTENT_AVAILABLE_EVENT,
                INTENT_AVAILABLE_EVENT,
            ]
        );
        // Every queued intent remains intact for the JS frontend (`ui_claim_intent`) to drain.
        assert_eq!(
            queue.lock().unwrap().iter().copied().collect::<Vec<_>>(),
            vec!["intent-1", "intent-2"]
        );
    }

    #[test]
    fn each_new_intent_epoch_wakes_the_window_exactly_once() {
        let mut seen = 0;
        assert!(!intent_woke(&mut seen, 0), "初始快照不唤醒");
        assert!(intent_woke(&mut seen, 1));
        assert!(!intent_woke(&mut seen, 1), "同一 epoch 的其他快照变化不重复唤醒");
        assert!(intent_woke(&mut seen, 3), "合并的多次推送只需一次唤醒，claim 会排空队列");
        assert_eq!(seen, 3);
    }

    #[test]
    fn locale_is_forwarded_only_when_the_preference_list_changes() {
        let mut seen = None;
        assert!(!locale_changed(&mut seen, None), "启动时没有偏好，不推送");
        assert!(locale_changed(&mut seen, Some(vec!["en".into()])));
        assert!(
            !locale_changed(&mut seen, Some(vec!["en".into()])),
            "其他快照字段变化不重复推送"
        );
        assert!(locale_changed(&mut seen, Some(vec!["zh-Hans".into(), "en".into()])));
        assert!(locale_changed(&mut seen, None), "daemon 换成老版本：推送 null，webview 回落基础语言");
        assert_eq!(seen, None);
    }

    /// 原生菜单与 webview 用同一条协商规则：繁体中文跳过、空列表回落中文。
    #[test]
    fn native_menu_negotiates_like_the_webview() {
        use maild_l10n::{negotiate, Locale};
        assert_eq!(negotiate::<String>(&[]), Locale::ZhHans);
        assert_eq!(negotiate(&["en-US"]), Locale::En);
        assert_eq!(negotiate(&["zh-Hant-TW", "en"]), Locale::En);
        assert_eq!(negotiate(&["zh-Hans-CN", "en"]), Locale::ZhHans);
        assert_eq!(negotiate(&["fr", "ja"]), Locale::ZhHans);
    }

    #[test]
    fn agent_stopping_triggers_the_exit_pipeline_exactly_once() {
        let mut seen = false;
        assert!(!shutdown_began(&mut seen, false), "未请求停机不退出");
        assert!(shutdown_began(&mut seen, true));
        assert!(!shutdown_began(&mut seen, true), "之后的快照变化不重复触发");
        assert!(seen);
    }

    #[test]
    fn wakeup_emits_again_after_offline_reconnect() {
        let mut seen_epoch = 1;
        assert_eq!(
            decide_intent_wakeup(&mut seen_epoch, 1, false, true),
            IntentWakeupDecision {
                show_window: false,
                emit_available: false,
            }
        );
        assert_eq!(
            decide_intent_wakeup(&mut seen_epoch, 1, true, false),
            IntentWakeupDecision {
                show_window: false,
                emit_available: true,
            }
        );
    }

    #[test]
    fn webcontent_crash_recovery_enforces_backoff_retry_cap_and_clean_root_url() {
        let recovery = WebContentCrashRecovery::new();
        let t0 = Instant::now();

        // Exiting app must ignore WebContent termination.
        assert_eq!(recovery.on_terminate(t0, true), CrashRecoveryAction::Ignore);

        // Attempt 1..=3 follow bounded exponential backoff; duplicate terminates while reload in-flight are coalesced.
        assert_eq!(
            recovery.on_terminate(t0, false),
            CrashRecoveryAction::ReloadAfter {
                delay: Duration::from_millis(250),
                attempt: 1,
            }
        );
        assert_eq!(
            recovery.on_terminate(t0 + Duration::from_millis(50), false),
            CrashRecoveryAction::Ignore,
            "coalesce duplicate terminate while reload timer is in-flight"
        );
        recovery.finish_reload_attempt();

        assert_eq!(
            recovery.on_terminate(t0 + Duration::from_secs(1), false),
            CrashRecoveryAction::ReloadAfter {
                delay: Duration::from_millis(1_000),
                attempt: 2,
            }
        );
        recovery.finish_reload_attempt();

        assert_eq!(
            recovery.on_terminate(t0 + Duration::from_secs(3), false),
            CrashRecoveryAction::ReloadAfter {
                delay: Duration::from_millis(3_000),
                attempt: 3,
            }
        );
        recovery.finish_reload_attempt();

        // Attempt 4 exceeds cap: show recovery banner ONCE, then Halt forever (zero infinite reload loop).
        assert_eq!(
            recovery.on_terminate(t0 + Duration::from_secs(7), false),
            CrashRecoveryAction::ShowRecoveryPage { attempts: 4 }
        );
        assert_eq!(
            recovery.on_terminate(t0 + Duration::from_secs(8), false),
            CrashRecoveryAction::Halt
        );
        assert_eq!(
            recovery.on_terminate(t0 + Duration::from_secs(9), false),
            CrashRecoveryAction::Halt
        );

        // After a sustained healthy window (>= 60s), retry budget resets cleanly.
        assert_eq!(
            recovery.on_terminate(t0 + Duration::from_secs(75), false),
            CrashRecoveryAction::ReloadAfter {
                delay: Duration::from_millis(250),
                attempt: 1,
            }
        );

        // clean_recovery_url strips any path/query/fragment so crashed message is NEVER reopened.
        let dirty = Url::parse("tauri://localhost/mailbox/msg?uid=999#crash").unwrap();
        let clean = clean_recovery_url(Some(&dirty), None, false);
        assert_eq!(clean.as_str(), "tauri://localhost/");
        let banner = clean_recovery_url(Some(&dirty), None, true);
        assert_eq!(banner.as_str(), "tauri://localhost/?recovery=webcontent");
    }

    #[test]
    fn close_guard_waits_safely_on_first_user_close_and_forces_exit_on_second_close() {
        // Shutdown grace aligns cleanly below daemon STOP_DRAIN_WINDOW (350ms).
        assert!(CLOSE_REQUEST_GRACE < Duration::from_millis(350));

        let exiting = AtomicBool::new(false);
        let guard_ready = AtomicBool::new(true);
        let close_allowed = AtomicBool::new(false);
        let close_pending = AtomicBool::new(false);

        // First user close (e.g., Cmd+Q while minimized with unsaved settings): asks frontend with NO short timer.
        assert_eq!(
            decide_close_request(
                &exiting,
                &guard_ready,
                &close_allowed,
                &close_pending,
                CloseTrigger::User
            ),
            CloseDecision::AskFrontend { grace: None }
        );
        assert!(close_pending.load(Ordering::SeqCst));

        // Second user close while first is still pending/unanswered: force-exit cleanly.
        assert_eq!(
            decide_close_request(
                &exiting,
                &guard_ready,
                &close_allowed,
                &close_pending,
                CloseTrigger::User
            ),
            CloseDecision::ForceExitSecondClose
        );

        // If frontend explicitly vetoes close (ui_cancel_close clears close_pending), next close is a fresh first close.
        close_pending.store(false, Ordering::SeqCst);
        assert_eq!(
            decide_close_request(
                &exiting,
                &guard_ready,
                &close_allowed,
                &close_pending,
                CloseTrigger::User
            ),
            CloseDecision::AskFrontend { grace: None }
        );

        // AgentStopping always carries the bounded 300ms grace period.
        close_pending.store(false, Ordering::SeqCst);
        assert_eq!(
            decide_close_request(
                &exiting,
                &guard_ready,
                &close_allowed,
                &close_pending,
                CloseTrigger::AgentStopping
            ),
            CloseDecision::AskFrontend {
                grace: Some(CLOSE_REQUEST_GRACE)
            }
        );

        // After WebContent crash resets guard_ready = false, close exits immediately without wedging.
        guard_ready.store(false, Ordering::SeqCst);
        close_pending.store(false, Ordering::SeqCst);
        assert_eq!(
            decide_close_request(
                &exiting,
                &guard_ready,
                &close_allowed,
                &close_pending,
                CloseTrigger::User
            ),
            CloseDecision::ExitNow
        );
    }

    #[test]
    fn startup_theme_init_script_safely_syncs_explicit_preferences() {
        let script = startup_theme_init_script();
        assert!(script.contains("maild.ui.preferences.v1"));
        assert!(script.contains("document.documentElement.dataset.theme"));
        assert!(script.contains("try{") && script.contains("}catch(_){}"));
    }

    #[test]
    fn main_window_is_immediately_visible_with_canvas_background_color() {
        let cfg = main_window_config();
        assert!(
            cfg.visible,
            "main window MUST remain immediately visible (never visible:false waiting on rAF)"
        );
        assert_eq!(
            initial_window_background_color(false),
            tauri::utils::config::Color(0xf6, 0xf7, 0xf9, 0xff)
        );
        assert_eq!(
            initial_window_background_color(true),
            tauri::utils::config::Color(0x16, 0x17, 0x1d, 0xff)
        );
        assert!(cfg.background_color.is_some());
    }
}
