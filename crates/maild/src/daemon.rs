//! Reusable daemon runner shared by the interactive `maild` CLI and platform agents.
//!
//! Callers resolve the configuration source, then pass an absolute path here. The runner owns
//! signal installation, configuration validation, plugin assembly, readiness waiting and LIFO
//! teardown so every host gets the same lifecycle semantics.

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use cordis::{Context, FiberState, Service};
use maild_paths::AppPaths;

use crate::api::{validate_api_config, validate_config_file_security};
use crate::loader::ParsedConfig;
use crate::paths::{
    assemble_plugins_with_paths_parsed, resolve_api_path, resolve_store_path,
};
use crate::store::StoreConfig;
use crate::Accounts;

/// 跨进程统一冷启动 `launch_id` 追踪钩子（环境变量未设置时零开销）。
///
/// 当 `FEATHERPOST_TRACE_FILE` 存在且非空时，以单调时钟（macOS `CLOCK_UPTIME_RAW` /
/// 其他 Unix `CLOCK_MONOTONIC`）向该文件以 `O_APPEND` 追加一行 JSONL：
/// `{"launch_id":"...","proc":"...","stage":"...","mono_ns":<u64>}`。
pub mod launch_trace {
    use std::fs::OpenOptions;
    use std::io::Write as _;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;

    pub const TRACE_FILE_ENV: &str = "FEATHERPOST_TRACE_FILE";
    pub const LAUNCH_ID_ENV: &str = "FEATHERPOST_LAUNCH_ID";

    struct TraceSink {
        path: PathBuf,
        launch_id: String,
    }

    static SINK: OnceLock<Option<TraceSink>> = OnceLock::new();

    fn sink() -> Option<&'static TraceSink> {
        SINK.get_or_init(|| {
            let path = std::env::var_os(TRACE_FILE_ENV).filter(|v| !v.is_empty())?;
            let launch_id = std::env::var(LAUNCH_ID_ENV)
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| format!("launch-{}-{}", std::process::id(), mono_ns()));
            Some(TraceSink {
                path: PathBuf::from(path),
                launch_id,
            })
        })
        .as_ref()
    }

    /// 单调时钟纳秒数（macOS `CLOCK_UPTIME_RAW` / 其他 Unix `CLOCK_MONOTONIC`）。
    pub fn mono_ns() -> u64 {
        #[cfg(target_os = "macos")]
        {
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: valid mutable pointer to `timespec`.
            let rc = unsafe { libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &mut ts) };
            if rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
                return (ts.tv_sec as u64)
                    .saturating_mul(1_000_000_000)
                    .saturating_add(ts.tv_nsec as u64);
            }
            0
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: valid mutable pointer to `timespec`.
            let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
            if rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
                return (ts.tv_sec as u64)
                    .saturating_mul(1_000_000_000)
                    .saturating_add(ts.tv_nsec as u64);
            }
            0
        }
        #[cfg(not(unix))]
        {
            static START: OnceLock<std::time::Instant> = OnceLock::new();
            let start = START.get_or_init(std::time::Instant::now);
            u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX)
        }
    }

    /// 未设置 `FEATHERPOST_TRACE_FILE` 时只做一次 `OnceLock` 指针判断（零分配、零系统调用）。
    #[inline]
    pub fn emit(proc_name: &str, stage: &str) {
        let Some(sink) = sink() else {
            return;
        };
        let _ = write_event_to(&sink.path, &sink.launch_id, proc_name, stage, mono_ns());
    }

    /// 若当前进程启用了追踪，将 `FEATHERPOST_TRACE_FILE` 与（可能自动生成的）`FEATHERPOST_LAUNCH_ID`
    /// 传播到子进程环境变量（绕过 `native_child_command` 的 `env_clear`）。
    pub fn propagate_env(command: &mut Command) {
        let Some(sink) = sink() else {
            return;
        };
        command
            .env(TRACE_FILE_ENV, &sink.path)
            .env(LAUNCH_ID_ENV, &sink.launch_id);
    }

    /// 供单元测试与显式目标路径复用：单次 `write_all` 原子追加一行 JSONL。
    pub fn write_event_to(
        path: &Path,
        launch_id: &str,
        proc_name: &str,
        stage: &str,
        mono_ns: u64,
    ) -> std::io::Result<()> {
        let mut line = serde_json::to_string(&serde_json::json!({
            "launch_id": launch_id,
            "proc": proc_name,
            "stage": stage,
            "mono_ns": mono_ns,
        }))
        .map_err(std::io::Error::other)?;
        line.push('\n');
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        file.write_all(line.as_bytes())
    }
}

/// 标记 macOS GUI 会话（`NSApplicationLoad` + `NSApplication::sharedApplication` +
/// `Accessory` 策略）已就绪的 Cordis 响应式服务。
pub(crate) struct GuiSessionReady;

impl Service for GuiSessionReady {
    fn name(&self) -> &'static str {
        "agent.gui-session-ready"
    }
}

#[derive(Default)]
struct GuiGateInner {
    gui_ready: bool,
    daemon_exited: bool,
}

/// 协调 macOS 主线程 `NSApplicationLoad` 与后台 `maild-agent-daemon` 线程并行启动的门闩：
/// - 防止 daemon 在 `application.run()` 之前提前退出导致 `StopApplicationOnDrop` 丢消息挂死；
/// - 确保触及 AppKit 的插件（`NotifyPlugin` / `NetworkWakeService`）严格在 GUI 会话就绪后初始化，
///   同时允许 TOML 解析、`Store::open`、`FrontendPlugin` SHA-256 与 `ApiPlugin` 绑定先行并行执行。
pub struct GuiSessionGate {
    state: Mutex<GuiGateInner>,
    cvar: Condvar,
}

impl Service for GuiSessionGate {
    fn name(&self) -> &'static str {
        "agent.gui-session-gate"
    }
}

impl GuiSessionGate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(GuiGateInner::default()),
            cvar: Condvar::new(),
        })
    }

    /// 主线程完成 GUI 会话初始化后调用：唤醒等待中的 daemon 线程；
    /// 返回 `true` 表示 daemon 仍在运行，主线程应进入 `application.run()`；
    /// 返回 `false` 表示 daemon 已经提前退出，主线程应跳过 `application.run()` 直接回收线程。
    pub fn mark_gui_ready(&self) -> bool {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.gui_ready = true;
        let should_run_loop = !guard.daemon_exited;
        self.cvar.notify_all();
        should_run_loop
    }

    /// 后台 daemon 线程退出时（`StopApplicationOnDrop::drop`）调用：
    /// 返回 `true` 表示主线程已标记 GUI 就绪（可能正在进入或已处于 `application.run()`），
    /// 调用方应派发停止回调；返回 `false` 表示主线程尚未进入 `application.run()`，它会在
    /// `mark_gui_ready()` 观察到 `daemon_exited == true` 并直接跳过事件循环。
    pub fn mark_daemon_exited(&self) -> bool {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.daemon_exited = true;
        let gui_was_ready = guard.gui_ready;
        self.cvar.notify_all();
        gui_was_ready
    }

    /// 阻塞等待主线程完成 GUI 会话初始化（或 daemon 异常中止）。
    pub fn wait_gui_ready(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !guard.gui_ready && !guard.daemon_exited {
            guard = self
                .cvar
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

// —— 常驻进程的内存与调度姿态（ADR-0041 决策 6）——

#[cfg(target_os = "macos")]
extern "C" {
    /// libmalloc：让分配器把空闲页还给内核。`zone = NULL` 表示所有 zone，`goal = 0` 表示尽量多。
    fn malloc_zone_pressure_relief(zone: *mut libc::c_void, goal: libc::size_t) -> libc::size_t;
}

/// 把分配器手里的空闲堆页立即归还给内核（macOS），降低 Activity Monitor 里的「内存」
/// （`phys_footprint`）。其他平台为 no-op。
///
/// 在一段内存高峰之后调用：账户首次上线、检索索引回填完成、冷启动批量同步完成。
/// 开销是一次遍历各 zone 的空闲表，不要放在热路径上。
pub fn release_unused_memory() {
    #[cfg(target_os = "macos")]
    // SAFETY: libmalloc 公开 API；NULL zone 是文档化的「全部 zone」，无其他前置条件。
    unsafe {
        malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
}

/// 当前进程的常驻内存 `(rss_bytes, phys_footprint_bytes)`。
///
/// - macOS：`proc_pid_rusage(RUSAGE_INFO_V4)` 的 `ri_resident_size` 与 `ri_phys_footprint`
///   （后者就是 Activity Monitor「内存」列的口径）；
/// - Linux：`/proc/self/statm` 的常驻页数，没有 footprint 口径；
/// - 其他平台：`None`。
pub fn current_process_memory_bytes() -> Option<(u64, Option<u64>)> {
    #[cfg(target_os = "macos")]
    {
        let mut info = std::mem::MaybeUninit::<libc::rusage_info_v4>::zeroed();
        // SAFETY: 缓冲是一整个 rusage_info_v4，flavor 与之匹配；内核只写不读。
        let rc = unsafe {
            libc::proc_pid_rusage(
                std::process::id() as libc::c_int,
                libc::RUSAGE_INFO_V4,
                info.as_mut_ptr() as *mut libc::rusage_info_t,
            )
        };
        if rc != 0 {
            return None;
        }
        // SAFETY: rc == 0 表示内核已填充整个结构。
        let info = unsafe { info.assume_init() };
        Some((info.ri_resident_size, Some(info.ri_phys_footprint)))
    }
    #[cfg(target_os = "linux")]
    {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        // SAFETY: sysconf 无前置条件。
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page_size <= 0 {
            return None;
        }
        Some((resident_pages.saturating_mul(page_size as u64), None))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// 把当前线程（及其之后创建的线程）标成 macOS `UTILITY` QoS：常驻收信是后台工作，
/// 让出 CPU / 定时器合并给前台应用，但不像 `BACKGROUND` 那样把 API 应答也节流掉。
/// 其他平台为 no-op。只应由平台托管的后台 Agent 在启动运行时之前调用。
pub fn apply_background_qos() {
    #[cfg(target_os = "macos")]
    // SAFETY: 只修改调用线程自身的 QoS；失败返回非零，忽略即可。
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
}

/// Fully resolved inputs for one daemon run.
#[derive(Clone)]
pub struct DaemonOptions {
    config_path: PathBuf,
    app_paths: AppPaths,
    legacy_cwd: Option<PathBuf>,
    recover_managed_socket: bool,
    managed_agent_control: bool,
    gui_session_gate: Option<Arc<GuiSessionGate>>,
}

impl fmt::Debug for DaemonOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonOptions")
            .field("config_path", &self.config_path)
            .field("app_paths", &self.app_paths)
            .field("legacy_cwd", &self.legacy_cwd)
            .field("recover_managed_socket", &self.recover_managed_socket)
            .field("managed_agent_control", &self.managed_agent_control)
            .field("has_gui_session_gate", &self.gui_session_gate.is_some())
            .finish()
    }
}

impl DaemonOptions {
    /// Build production runner options. All managed roots must be absolute so the runner never
    /// acquires an accidental dependency on its process working directory.
    pub fn new(config_path: PathBuf, app_paths: AppPaths) -> Result<Self, DaemonError> {
        for (name, path) in [
            ("配置", config_path.as_path()),
            ("data", app_paths.data_dir.as_path()),
            ("runtime", app_paths.runtime_dir.as_path()),
        ] {
            if !path.is_absolute() {
                return Err(DaemonError::configuration(format!(
                    "daemon {name} 路径必须是绝对路径: {path:?}"
                )));
            }
        }
        Ok(Self {
            config_path,
            app_paths,
            legacy_cwd: None,
            recover_managed_socket: false,
            managed_agent_control: false,
            gui_session_gate: None,
        })
    }

    /// Enable the interactive CLI's legacy-CWD collision guard. Platform agents leave this unset.
    pub fn with_legacy_cwd(mut self, cwd: Option<PathBuf>) -> Self {
        self.legacy_cwd = cwd;
        self
    }

    /// Let a platform-managed Agent reclaim its own stale Unix socket after the OS terminates a
    /// Login Item without running the daemon teardown path. Recovery remains limited to the
    /// current user's validated managed runtime directory; interactive daemons stay fail-closed.
    pub fn with_managed_socket_recovery(mut self) -> Self {
        self.recover_managed_socket = true;
        self
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// Only the platform Agent host opts into the user-only graceful-stop service.
    pub fn with_managed_agent_control(mut self) -> Self {
        self.managed_agent_control = true;
        self
    }

    /// macOS Agent 并行启动门闩：允许非 AppKit 启动项与主线程 `NSApplicationLoad()` 并行。
    pub fn with_gui_session_gate(mut self, gate: Arc<GuiSessionGate>) -> Self {
        self.gui_session_gate = Some(gate);
        self
    }
}

#[derive(Debug)]
pub struct DaemonError {
    kind: DaemonErrorKind,
    message: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DaemonErrorKind {
    ConfigurationStop,
    Unexpected,
}

impl DaemonError {
    fn configuration(message: impl Into<String>) -> Self {
        Self {
            kind: DaemonErrorKind::ConfigurationStop,
            message: message.into(),
        }
    }

    fn unexpected(message: impl Into<String>) -> Self {
        Self {
            kind: DaemonErrorKind::Unexpected,
            message: message.into(),
        }
    }

    /// Whether a platform host should stop cleanly instead of asking its supervisor to restart.
    pub fn is_configuration_stop(&self) -> bool {
        self.kind == DaemonErrorKind::ConfigurationStop
    }
}

impl fmt::Display for DaemonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DaemonError {}

/// Run the daemon until an OS stop signal arrives.
///
/// Signal receivers are installed synchronously before the configuration is read or any plugin
/// resource is assembled. SIGINT/SIGTERM on Unix and the service-console stop signals on Windows
/// therefore share the same LIFO teardown path.
pub async fn run_daemon(options: DaemonOptions) -> Result<(), DaemonError> {
    let mut signals = ShutdownSignals::install().map_err(|error| {
        DaemonError::unexpected(format!("安装停止信号处理器失败: {}", terminal_text(&error)))
    })?;
    run_daemon_until(options, async move { signals.recv().await }).await
}

/// 与 [`run_daemon`] 相同，但由调用方提供停止 future（测试与宿主复用）。
pub async fn run_daemon_until<F>(options: DaemonOptions, shutdown: F) -> Result<(), DaemonError>
where
    F: Future<Output = ()>,
{
    let path = options.config_path();
    let toml_text = std::fs::read_to_string(path).map_err(|error| {
        DaemonError::configuration(format!("读配置失败 {path:?}: {}", terminal_text(&error)))
    })?;
    // 整份配置文件仅解析一次，复用至 daemon / paths / accounts / loader 全链路。
    let parsed = ParsedConfig::parse(&toml_text).map_err(|error| {
        DaemonError::configuration(format!("配置错误: {}", terminal_text(&error)))
    })?;
    let mut api_config = parsed
        .plugin_config::<crate::api::ApiConfig>("api")
        .map_err(|error| {
            DaemonError::configuration(format!("配置错误: {}", terminal_text(&error)))
        })?;
    let mut store_config = parsed.plugin_config::<StoreConfig>("store").map_err(|error| {
        DaemonError::configuration(format!("配置错误: {}", terminal_text(&error)))
    })?;
    let frontend_config = parsed
        .plugin_config::<crate::frontend::FrontendConfig>("frontend")
        .map_err(|error| {
            DaemonError::configuration(format!("配置错误: {}", terminal_text(&error)))
        })?;
    let external_config = parsed
        .plugin_config::<crate::external::ExternalConfig>("external")
        .map_err(|error| {
            DaemonError::configuration(format!("配置错误: {}", terminal_text(&error)))
        })?;

    let resolved_api_path = api_config
        .as_ref()
        .map(|config| resolve_api_path(config, &options.app_paths))
        .transpose()
        .map_err(|error| {
            DaemonError::configuration(format!("配置错误: {}", terminal_text(&error)))
        })?
        .flatten();
    let api_path_needs_preparation = resolved_api_path.is_some()
        && api_config
            .as_ref()
            .is_some_and(|config| !Path::new(&config.listen).is_absolute());
    if let (Some(config), Some(resolved)) = (&mut api_config, resolved_api_path) {
        config.listen = resolved.to_string_lossy().into_owned();
    }

    #[cfg(unix)]
    if options.recover_managed_socket {
        if let Some(config) = &api_config {
            recover_managed_unix_socket(config, &options.app_paths).map_err(|error| {
                DaemonError::configuration(format!(
                    "配置错误: 无法恢复受管 API socket: {}",
                    terminal_text(&error)
                ))
            })?;
        }
    }

    let resolved_store_path = store_config
        .as_ref()
        .map(|config| resolve_store_path(config, &options.app_paths))
        .transpose()
        .map_err(|error| {
            DaemonError::configuration(format!("配置错误: {}", terminal_text(&error)))
        })?
        .flatten();
    if let (Some(config), Some(resolved)) = (&mut store_config, resolved_store_path) {
        config.db_path = resolved.to_string_lossy().into_owned();
    }

    if let Some(config) = &api_config {
        if config.transport == "http" {
            validate_config_file_security(path, config).map_err(|error| {
                DaemonError::configuration(format!("配置安全错误: {}", terminal_text(&error)))
            })?;
        }
        if !api_path_needs_preparation {
            validate_api_config(config).map_err(|error| {
                DaemonError::configuration(format!("配置错误: {}", terminal_text(&error)))
            })?;
        }
    }

    let ctx = Context::new();
    if let Some(gate) = &options.gui_session_gate {
        ctx.provide(gate.clone());
    }
    let managed_control = options.managed_agent_control.then(|| {
        let control = std::sync::Arc::new(crate::agent_control::ManagedAgentControl::default());
        ctx.provide(control.clone());
        control
    });
    // M4-05（ADR-0021）：provider 注册表与具体插件装配解耦——external 未启用时
    // 委托调用按 -32018 快速失败，而不是服务缺失的内部错误。
    ctx.provide(crate::provider::ProviderRegistry::new());
    // ADR-0050：外部翻译 provider 注册表同样经 Cordis ctx.provide 挂载，与引擎完全解耦。
    ctx.provide(crate::translation_provider::TranslationProviderRegistry::new());
    let (mut assembly, pending_accounts) = assemble_plugins_with_paths_parsed(
        &ctx,
        &parsed,
        &options.app_paths,
        options.legacy_cwd.as_deref(),
        path,
    )
    .map_err(|error| DaemonError::configuration(format!("配置错误: {}", terminal_text(&error))))?;

    if store_config.is_some() && !plugin_is_active(&assembly, "store") {
        let mut message = String::from("配置错误: store 插件未能取得数据库所有权或完成装配");
        for error in &assembly.errors {
            if matches!(error, crate::loader::LoadError::Apply { plugin, .. } if plugin == "store")
            {
                message.push_str("\n  ");
                message.push_str(&terminal_text(error));
            }
        }
        assembly.dispose().await;
        ctx.dispose().await;
        return Err(DaemonError::configuration(message));
    }

    if api_config
        .as_ref()
        .is_some_and(|config| config.transport != "stdio")
        && !plugin_is_active(&assembly, "api")
    {
        let transport = api_config
            .as_ref()
            .map(|config| match config.transport.as_str() {
                "http" => "HTTP",
                "unix" | "unix_socket" | "socket" => "Unix socket",
                "named_pipe" | "pipe" => "named pipe",
                "ipc" => "IPC",
                _ => "listener",
            })
            .unwrap_or("listener");
        assembly.dispose().await;
        ctx.dispose().await;
        return Err(DaemonError::configuration(format!(
            "配置错误: api {transport} 插件未能启动"
        )));
    }

    if frontend_config.is_some() && !plugin_is_active(&assembly, "frontend") {
        let mut message = String::from("配置错误: frontend 插件未能完成受检目录装配");
        for error in &assembly.errors {
            if matches!(error, crate::loader::LoadError::Apply { plugin, .. } if plugin == "frontend")
            {
                message.push_str("\n  ");
                message.push_str(&terminal_text(error));
            }
        }
        assembly.dispose().await;
        ctx.dispose().await;
        return Err(DaemonError::configuration(message));
    }

    if external_config.is_some() && !plugin_is_active(&assembly, "external") {
        let mut message = String::from("配置错误: external 插件未能完成受检目录装配");
        for error in &assembly.errors {
            if matches!(error, crate::loader::LoadError::Apply { plugin, .. } if plugin == "external")
            {
                message.push_str("\n  ");
                message.push_str(&terminal_text(error));
            }
        }
        assembly.dispose().await;
        ctx.dispose().await;
        return Err(DaemonError::configuration(message));
    }

    // 仅在数据库所有权（store）及必需全局插件全部就绪后，再启动 `AccountManager` 与账户收信循环，
    // 防止未持有 store 锁的进程提前抢占 `accounts.toml` 锁或触碰 Keychain 凭据。
    let accounts_ctx = assembly.ctx.clone();
    if let Err(error) =
        crate::accounts::mount_pending_accounts(&accounts_ctx, &mut assembly, pending_accounts)
    {
        assembly.dispose().await;
        ctx.dispose().await;
        return Err(DaemonError::configuration(format!(
            "配置错误: {}",
            terminal_text(&error)
        )));
    }

    for error in &assembly.errors {
        eprintln!("[maild] 装配警告: {}", terminal_text(error));
    }
    if plugin_is_active(&assembly, "api") {
        launch_trace::emit("agent", "socket_ready");
    }
    // stdout is reserved for the stdio JSON-RPC transport.
    eprintln!("[maild] 装配报告:");
    for (name, state) in assembly.report() {
        eprintln!("  {:<12} {state:?}", terminal_text(&name));
    }
    launch_trace::emit("agent", "daemon_ready");

    let mut shutdown = Box::pin(async move {
        if let Some(control) = managed_control {
            tokio::select! { _ = shutdown => {}, _ = control.wait() => {} }
        } else { shutdown.await; }
    });
    let mut shutting_down = false;
    if let Some(accounts) = ctx.get::<Accounts>() {
        for (name, _, receive) in accounts.snapshot() {
            tokio::select! {
                _ = &mut shutdown => {
                    shutting_down = true;
                    break;
                }
                result = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    receive.wait_online(),
                ) => {
                    match result {
                        Ok(()) => eprintln!("[maild] 账户 {} 在线", terminal_text(&name)),
                        Err(_) => eprintln!(
                            "[maild] 账户 {} 30s 内未连上，检查服务器配置",
                            terminal_text(&name)
                        ),
                    }
                }
            }
        }
    }

    if !shutting_down {
        // 装配与首次同步的内存高峰已过：把空闲堆页还给内核，常驻期从低水位开始。
        release_unused_memory();
        eprintln!("[maild] 常驻运行中，Ctrl+C 或服务停止信号退出");
        shutdown.await;
    }
    eprintln!("[maild] 关闭中（LIFO 卸载插件）…");
    // 先按 LIFO 关停 AccountManager（停止受管收信、有界落盘在途 OAuth RT、停用凭据工作器并释放目录锁），
    // 再卸载插件句柄，最后释放根上下文全部 disposer 以消除任何根服务循环引用。
    if let Some(manager) = assembly.ctx.get::<crate::accounts::AccountManager>() {
        manager.shutdown_all().await;
    }
    assembly.dispose().await;
    ctx.dispose().await;
    eprintln!("[maild] 已退出");
    Ok(())
}

fn plugin_is_active(assembly: &crate::loader::Assembly, plugin: &str) -> bool {
    assembly
        .report()
        .iter()
        .any(|(name, state)| name == plugin && *state == FiberState::Active)
}

#[cfg(unix)]
fn recover_managed_unix_socket(
    config: &crate::api::ApiConfig,
    app_paths: &AppPaths,
) -> Result<(), String> {
    use std::io;
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};

    if !matches!(
        config.transport.as_str(),
        "unix" | "unix_socket" | "socket" | "ipc"
    ) {
        return Ok(());
    }

    let path = Path::new(&config.listen);
    if !path.starts_with(&app_paths.runtime_dir) {
        return Ok(());
    }

    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("读取 {path:?} 失败: {error}")),
    };

    let managed_root = std::fs::canonicalize(&app_paths.runtime_dir)
        .map_err(|error| format!("规范化受管 runtime 目录失败: {error}"))?;
    let socket_parent = path
        .parent()
        .ok_or_else(|| format!("受管 socket 路径缺少父目录: {path:?}"))?;
    let canonical_parent = std::fs::canonicalize(socket_parent)
        .map_err(|error| format!("规范化受管 socket 父目录失败: {error}"))?;
    if !canonical_parent.starts_with(&managed_root) {
        return Err(format!(
            "{path:?} 解析后逃出受管 runtime 目录，拒绝自动处理"
        ));
    }
    let current_uid = unsafe { libc::geteuid() };
    if !metadata.file_type().is_socket() || metadata.uid() != current_uid {
        return Err(format!(
            "{path:?} 不是当前用户拥有的 Unix socket，拒绝自动处理"
        ));
    }

    // This repeats the normal API ownership/ancestor checks before any unlink. The managed
    // runtime directory is private to the current uid, which is the local trust boundary frozen
    // by the platform ADRs.
    crate::api::validate_api_config(config)?;

    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => {
            return Err(format!("{path:?} 仍有进程监听，拒绝自动处理"));
        }
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {}
        Err(error) => {
            return Err(format!("探测 {path:?} 失败，拒绝自动处理: {error}"));
        }
    }

    let current = std::fs::symlink_metadata(path)
        .map_err(|error| format!("重新确认 {path:?} 失败: {error}"))?;
    if !current.file_type().is_socket()
        || current.uid() != current_uid
        || current.dev() != metadata.dev()
        || current.ino() != metadata.ino()
    {
        return Err(format!("{path:?} 在探测期间被替换，拒绝自动处理"));
    }

    std::fs::remove_file(path).map_err(|error| format!("删除 stale socket {path:?} 失败: {error}"))
}

#[cfg(unix)]
struct ShutdownSignals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl ShutdownSignals {
    fn install() -> std::io::Result<Self> {
        Ok(Self {
            interrupt: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?,
            terminate: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
    }
}

#[cfg(windows)]
struct ShutdownSignals {
    ctrl_c: tokio::signal::windows::CtrlC,
    ctrl_close: tokio::signal::windows::CtrlClose,
    ctrl_shutdown: tokio::signal::windows::CtrlShutdown,
}

#[cfg(windows)]
impl ShutdownSignals {
    fn install() -> std::io::Result<Self> {
        Ok(Self {
            ctrl_c: tokio::signal::windows::ctrl_c()?,
            ctrl_close: tokio::signal::windows::ctrl_close()?,
            ctrl_shutdown: tokio::signal::windows::ctrl_shutdown()?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.ctrl_c.recv() => {}
            _ = self.ctrl_close.recv() => {}
            _ = self.ctrl_shutdown.recv() => {}
        }
    }
}

fn terminal_text(value: &dyn fmt::Display) -> String {
    const MAX_CHARS: usize = 2_048;

    let mut output = String::with_capacity(MAX_CHARS);
    let mut truncated = false;
    for (count, character) in value.to_string().chars().enumerate() {
        if count == MAX_CHARS {
            truncated = true;
            break;
        }
        output.push(if character.is_control() {
            ' '
        } else {
            character
        });
    }
    if truncated {
        output.push('…');
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_rejects_relative_production_roots() {
        let root = Path::new("relative-root");
        let paths = AppPaths::from_roots(
            &root.join("config"),
            &root.join("data"),
            Some(&root.join("runtime")),
            Some(&root.join("state")),
            root,
        );
        let error = DaemonOptions::new(root.join("config").join(maild_brand::CONFIG_FILE_NAME), paths).unwrap_err();
        assert!(error.to_string().contains("必须是绝对路径"));
        assert!(error.is_configuration_stop());
    }

    #[test]
    fn signal_installation_failures_are_unexpected() {
        let error = DaemonError::unexpected("signal driver unavailable");
        assert!(!error.is_configuration_stop());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn injected_shutdown_disposes_store_and_unix_socket() {
        let directory = tempfile::tempdir().unwrap();
        let paths = AppPaths::from_roots(
            &directory.path().join("config"),
            &directory.path().join("data"),
            Some(&directory.path().join("runtime")),
            Some(&directory.path().join("state")),
            directory.path(),
        );
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        let config = paths.config_file.clone();
        std::fs::write(
            &config,
            r#"
                [plugins.store.config]
                db_path = "mail.sqlite3"
                [plugins.api.config]
                transport = "unix"
                listen = "mail.sock"
            "#,
        )
        .unwrap();
        let socket = paths.runtime_dir.join("mail.sock");
        let database = paths.data_dir.join("mail.sqlite3");
        let shutdown_socket = socket.clone();
        let shutdown = async move {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while !shutdown_socket.exists() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "socket was not created"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };

        let options = DaemonOptions::new(config, paths).unwrap();
        run_daemon_until(options, shutdown).await.unwrap();
        assert!(database.exists());
        assert!(!socket.exists());
        drop(crate::store::Store::open(database.to_str().unwrap()).unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_agent_recovers_its_owned_refused_socket() {
        use std::os::unix::net::UnixListener;

        let directory = tempfile::tempdir().unwrap();
        let paths = AppPaths::from_roots(
            &directory.path().join("config"),
            &directory.path().join("data"),
            Some(&directory.path().join("runtime")),
            Some(&directory.path().join("state")),
            directory.path(),
        );
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::create_dir_all(&paths.runtime_dir).unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&paths.runtime_dir, std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let config = paths.config_file.clone();
        std::fs::write(
            &config,
            r#"
                [plugins.store.config]
                db_path = "mail.sqlite3"
                [plugins.api.config]
                transport = "unix"
                listen = "mail.sock"
            "#,
        )
        .unwrap();
        let socket = paths.runtime_dir.join("mail.sock");
        drop(UnixListener::bind(&socket).unwrap());

        let ready_socket = socket.clone();
        let shutdown = async move {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                if tokio::net::UnixStream::connect(&ready_socket).await.is_ok() {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "managed Agent did not replace the refused socket"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };

        let options = DaemonOptions::new(config, paths)
            .unwrap()
            .with_managed_socket_recovery();
        run_daemon_until(options, shutdown).await.unwrap();
        assert!(!socket.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn invalid_accounts_are_rejected_before_store_or_socket_mounts() {
        let directory = tempfile::tempdir().unwrap();
        let paths = AppPaths::from_roots(
            &directory.path().join("config"),
            &directory.path().join("data"),
            Some(&directory.path().join("runtime")),
            Some(&directory.path().join("state")),
            directory.path(),
        );
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        let config = paths.config_file.clone();
        std::fs::write(
            &config,
            r#"
                [plugins.store.config]
                db_path = "mail.sqlite3"
                [plugins.api.config]
                transport = "unix"
                listen = "mail.sock"
                [accounts]
                account = "not-an-array"
            "#,
        )
        .unwrap();
        let socket = paths.runtime_dir.join("mail.sock");
        let database = paths.data_dir.join("mail.sqlite3");

        let options = DaemonOptions::new(config, paths).unwrap();
        let error = run_daemon_until(options, std::future::pending())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("accounts"));
        assert!(!database.exists());
        assert!(!socket.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn missing_default_frontend_keeps_store_and_api_running() {
        let directory = tempfile::tempdir().unwrap();
        let paths = AppPaths::from_roots(&directory.path().join("config"), &directory.path().join("data"),
            Some(&directory.path().join("runtime")), None, directory.path());
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        let config = paths.config_dir.join("fixture.toml");
        std::fs::write(&config, r#"
            [plugins.store.config]
            db_path = "mail.sqlite3"
            [plugins.api.config]
            transport = "unix"
            listen = "mail.sock"
            [plugins.frontend.config]
            default = "org.example.missing"
        "#).unwrap();
        let socket = paths.runtime_dir.join("mail.sock");
        let db = paths.data_dir.join("mail.sqlite3");
        let task = tokio::spawn(run_daemon_until(DaemonOptions::new(config, paths).unwrap().with_managed_agent_control(), std::future::pending()));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !socket.exists() { tokio::time::sleep(std::time::Duration::from_millis(10)).await; }
        }).await.unwrap();
        let client = maild_client::RpcClient::new(maild_client::Endpoint::Unix { path: socket.clone() }).unwrap();
        let frontends = client.call("listFrontends", serde_json::json!({})).await.unwrap();
        assert_eq!(frontends["default"], crate::frontend::BUILTIN_RECOVERY_FRONTEND);
        assert!(client.call("status", serde_json::json!({})).await.is_ok());
        assert!(db.exists());
        assert_eq!(client.call("stopManagedAgent", serde_json::json!({})).await.unwrap()["stopping"], true);
        tokio::time::timeout(std::time::Duration::from_secs(5), task).await.unwrap().unwrap().unwrap();
        assert!(crate::store::Store::open(db.to_str().unwrap()).is_ok());
        assert!(!socket.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn missing_enabled_external_plugin_is_a_configuration_stop() {
        let directory = tempfile::tempdir().unwrap();
        let paths = AppPaths::from_roots(
            &directory.path().join("config"),
            &directory.path().join("data"),
            Some(&directory.path().join("runtime")),
            Some(&directory.path().join("state")),
            directory.path(),
        );
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        let config = paths.config_file.clone();
        std::fs::write(
            &config,
            r#"
                [plugins.external.config]
                enabled = ["org.example.missing"]
            "#,
        )
        .unwrap();

        let options = DaemonOptions::new(config, paths).unwrap();
        let error = run_daemon_until(options, std::future::pending())
            .await
            .unwrap_err();
        assert!(error.is_configuration_stop());
        assert!(error.to_string().contains("external"));
    }

    #[test]
    fn gui_session_gate_handles_early_exit_normal_exit_and_parallel_wait() {
        // Case 1: Daemon exits BEFORE main thread finishes NSApplicationLoad -> skip run loop!
        let gate = GuiSessionGate::new();
        assert!(
            !gate.mark_daemon_exited(),
            "daemon exiting before gui_ready must not dispatch stop"
        );
        assert!(
            !gate.mark_gui_ready(),
            "main thread must skip application.run() when daemon already exited"
        );

        // Case 2: Normal boot -> main thread finishes NSApplicationLoad first, then daemon exits.
        let gate = GuiSessionGate::new();
        assert!(
            gate.mark_gui_ready(),
            "main thread enters application.run() when daemon is alive"
        );
        assert!(
            gate.mark_daemon_exited(),
            "daemon exiting after gui_ready must dispatch stop"
        );

        // Case 3: Parallel wait unblocks as soon as main thread marks gui_ready.
        let gate = GuiSessionGate::new();
        let waiter_gate = Arc::clone(&gate);
        let handle = std::thread::spawn(move || {
            waiter_gate.wait_gui_ready();
        });
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(gate.mark_gui_ready());
        handle.join().unwrap();
    }

    #[test]
    fn launch_trace_writes_valid_monotonic_jsonl_events() {
        let dir = tempfile::tempdir().unwrap();
        let trace_path = dir.path().join("trace.jsonl");
        let t1 = launch_trace::mono_ns();
        launch_trace::write_event_to(&trace_path, "launch-test-1", "launcher", "main", t1).unwrap();
        let t2 = launch_trace::mono_ns();
        assert!(t2 >= t1, "monotonic clock must not go backwards");
        launch_trace::write_event_to(&trace_path, "launch-test-1", "agent", "socket_ready", t2)
            .unwrap();

        let text = std::fs::read_to_string(&trace_path).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["launch_id"], "launch-test-1");
        assert_eq!(lines[0]["proc"], "launcher");
        assert_eq!(lines[0]["stage"], "main");
        assert_eq!(lines[0]["mono_ns"].as_u64().unwrap(), t1);
        assert_eq!(lines[1]["proc"], "agent");
        assert_eq!(lines[1]["stage"], "socket_ready");
        assert!(lines[1]["mono_ns"].as_u64().unwrap() >= t1);
    }

    /// Deliverable 6: `AccountManager::start` must run strictly AFTER store ownership (`DatabaseLock`)
    /// is established in `daemon.rs`, so a second unowned daemon fails at store ownership WITHOUT
    /// acquiring `accounts.toml`'s lock or touching managed credentials.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn unowned_daemon_fails_before_starting_account_manager_or_touching_catalog_lock() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().unwrap();
        let paths = AppPaths::from_roots(
            &directory.path().join("config"),
            &directory.path().join("data"),
            Some(&directory.path().join("runtime")),
            Some(&directory.path().join("state")),
            directory.path(),
        );
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::set_permissions(&paths.config_dir, std::fs::Permissions::from_mode(0o700))
            .unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        std::fs::set_permissions(&paths.data_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let config = paths.config_file.clone();
        std::fs::write(
            &config,
            r#"
                [plugins.store.config]
                db_path = "mail.sqlite3"
            "#,
        )
        .unwrap();

        // Simulate an already-running owner holding DatabaseLock on mail.sqlite3.
        let db_path = paths.data_dir.join("mail.sqlite3");
        let _owner_lock = crate::store::DatabaseLock::acquire(&db_path).unwrap();

        let catalog_lock_path =
            crate::account_catalog::CatalogLock::lock_path_for(&paths.accounts_file).unwrap();
        assert!(!catalog_lock_path.exists());

        let options = DaemonOptions::new(config, paths).unwrap();
        let error = run_daemon_until(options, std::future::pending())
            .await
            .unwrap_err();
        assert!(error.is_configuration_stop());
        assert!(
            error.to_string().contains("store"),
            "expected store ownership error, got: {error}"
        );
        assert!(
            !catalog_lock_path.exists(),
            "unowned daemon MUST NOT start AccountManager or touch accounts.toml lock before store ownership succeeds"
        );
    }
}
