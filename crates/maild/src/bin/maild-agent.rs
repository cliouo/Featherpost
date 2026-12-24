//! Platform-managed, non-interactive daemon host (`maild_brand::AGENT_BIN`).
//!
//! Unlike the interactive daemon CLI (`maild_brand::CLI_DAEMON`), this entrypoint intentionally has no configuration
//! override. It always uses the absolute platform config selected by [`maild_paths::AppPaths`].

use clap::{Parser, Subcommand};
use maild::agent_lifecycle::{AgentLifecycleLock, AgentLifecycleStatus};
use maild::{run_daemon, DaemonOptions};
use maild_paths::AppPaths;
use std::ffi::OsString;
use std::io::{Read as _, Write as _};
use std::path::PathBuf;

#[cfg(target_os = "macos")]
use dispatch2::{DispatchQueue, DispatchTime};
#[cfg(target_os = "macos")]
use maild::daemon::GuiSessionGate;
#[cfg(target_os = "macos")]
use objc2::MainThreadMarker;
#[cfg(target_os = "macos")]
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSEvent, NSEventModifierFlags, NSEventType,
};
#[cfg(target_os = "macos")]
use objc2_foundation::NSPoint;
#[cfg(target_os = "macos")]
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::time::Duration;
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;

#[derive(Debug, Parser)]
#[command(
    name = maild_brand::AGENT_BIN,
    about = "platform-managed background agent"
)]
struct AgentArgs {
    #[command(subcommand)]
    command: Option<AgentCommand>,
}

#[derive(Debug, Subcommand)]
enum AgentCommand {
    /// Read-only check used by bundle maintenance after the user unregisters the Agent.
    #[command(name = "maintenance-probe")]
    Probe,
    /// Hold the lifecycle lock until the maintenance command closes stdin.
    #[command(name = "maintenance-lease")]
    Lease,
    /// Acquire the lifecycle lock and replace this process with the maintenance manager.
    #[command(name = "maintenance-exec", hide = true)]
    Exec {
        #[arg(long)]
        manager: PathBuf,
        #[arg(last = true)]
        arguments: Vec<OsString>,
    },
    /// Validate the lifecycle descriptor inherited by the exec'd maintenance manager.
    #[command(name = "maintenance-validate-fd", hide = true)]
    ValidateFd {
        #[arg(long)]
        fd: i32,
    },
}

fn main() {
    let arguments = AgentArgs::parse();

    let app_paths = match AppPaths::discover() {
        Ok(paths) => paths,
        Err(_) => {
            eprintln!("[maild-agent] 配置停止: 无法确定当前用户的平台目录");
            return;
        }
    };
    match arguments.command.as_ref() {
        Some(AgentCommand::Probe) => {
            match AgentLifecycleLock::probe(lifecycle_root(&app_paths), &app_paths.runtime_dir) {
                Ok(AgentLifecycleStatus::Idle) => {
                    println!("maintenance-probe: idle");
                    return;
                }
                Ok(AgentLifecycleStatus::Busy) => {
                    eprintln!("[maild-agent] maintenance-probe: busy");
                    std::process::exit(3);
                }
                Err(_) => {
                    eprintln!("[maild-agent] maintenance-probe: 无法安全确认 Agent 已停止");
                    std::process::exit(1);
                }
            }
        }
        Some(AgentCommand::Lease) => {
            let _lease = match AgentLifecycleLock::acquire(
                lifecycle_root(&app_paths),
                &app_paths.runtime_dir,
            ) {
                Ok(lock) => lock,
                Err(_) => {
                    eprintln!("[maild-agent] maintenance-lease: 无法取得 Agent 生命周期锁");
                    std::process::exit(3);
                }
            };
            println!("maintenance-lease: ready");
            if std::io::stdout().flush().is_err() {
                std::process::exit(1);
            }
            let mut buffer = [0_u8; 1024];
            loop {
                match std::io::stdin().read(&mut buffer) {
                    Ok(0) => return,
                    Ok(_) => {}
                    Err(_) => std::process::exit(1),
                }
            }
        }
        Some(AgentCommand::Exec { manager, arguments }) => {
            #[cfg(unix)]
            {
                if !manager.is_absolute() {
                    eprintln!("[maild-agent] maintenance-exec: manager 路径必须是绝对路径");
                    std::process::exit(1);
                }
                let metadata = std::fs::symlink_metadata(manager).unwrap_or_else(|_| {
                    eprintln!("[maild-agent] maintenance-exec: manager 不可用");
                    std::process::exit(1);
                });
                if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
                    eprintln!("[maild-agent] maintenance-exec: manager 必须是普通文件");
                    std::process::exit(1);
                }
                let lease =
                    AgentLifecycleLock::acquire(lifecycle_root(&app_paths), &app_paths.runtime_dir)
                        .unwrap_or_else(|_| {
                            eprintln!("[maild-agent] maintenance-exec: 无法取得 Agent 生命周期锁");
                            std::process::exit(3);
                        });
                let descriptor = lease.make_inheritable().unwrap_or_else(|_| {
                    eprintln!("[maild-agent] maintenance-exec: 无法继承 Agent 生命周期锁");
                    std::process::exit(1);
                });
                let validator = std::env::current_exe().unwrap_or_else(|_| {
                    eprintln!("[maild-agent] maintenance-exec: 无法确定 Agent 路径");
                    std::process::exit(1);
                });
                let error = std::process::Command::new(manager)
                    .arg("--internal-maintenance")
                    .args(arguments)
                    .env(maild_brand::MAINTENANCE_LOCK_FD_ENV, descriptor.to_string())
                    .env(maild_brand::MAINTENANCE_VALIDATOR_ENV, validator)
                    .exec();
                drop(lease);
                eprintln!("[maild-agent] maintenance-exec: 无法启动维护事务: {error}");
                std::process::exit(1);
            }
            #[cfg(not(unix))]
            {
                let _ = (manager, arguments);
                eprintln!("[maild-agent] maintenance-exec: 当前平台不支持继承生命周期锁");
                std::process::exit(1);
            }
        }
        Some(AgentCommand::ValidateFd { fd }) => {
            #[cfg(unix)]
            {
                if *fd < 0
                    || AgentLifecycleLock::validate_inherited(
                        lifecycle_root(&app_paths),
                        &app_paths.runtime_dir,
                        *fd,
                    )
                    .is_err()
                {
                    eprintln!("[maild-agent] maintenance-validate-fd: 生命周期锁无效");
                    std::process::exit(1);
                }
                return;
            }
            #[cfg(not(unix))]
            {
                let _ = fd;
                eprintln!("[maild-agent] maintenance-validate-fd: 当前平台不支持继承生命周期锁");
                std::process::exit(1);
            }
        }
        None => {}
    }

    clear_interactive_overrides();
    maild::daemon::launch_trace::emit("agent", "main");
    let _ = maild::diag_log::init_process_log(&app_paths.log_dir, "agent.log");
    let lifecycle =
        match AgentLifecycleLock::acquire(lifecycle_root(&app_paths), &app_paths.runtime_dir) {
            Ok(lock) => lock,
            Err(_) => {
                maild::diag_log::emit_line(
                    "[maild-agent] 配置停止: 另一个 Agent 正在运行或生命周期锁不安全",
                );
                return;
            }
        };
    let config_path = app_paths.config_file.clone();
    let options = match DaemonOptions::new(config_path, app_paths) {
        Ok(options) => options
            .with_managed_socket_recovery()
            .with_managed_agent_control(),
        Err(_) => {
            maild::diag_log::emit_line("[maild-agent] 配置停止: 平台路径不是有效的绝对路径");
            return;
        }
    };

    let code = run_agent(options);
    drop(lifecycle);
    std::process::exit(code);
}

#[cfg(not(target_os = "macos"))]
fn run_agent(options: DaemonOptions) -> i32 {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => {
            let code = runtime.block_on(daemon_exit_code(options));
            // 有界回收 Tokio 阻塞线程池，避免卡住的阻塞任务在 `Runtime::drop` 时无限挂起退出。
            runtime.shutdown_timeout(std::time::Duration::from_secs(2));
            code
        }
        Err(_) => {
            maild::diag_log::emit_line("[maild-agent] 意外故障: 无法创建后台运行环境");
            1
        }
    }
}

#[cfg(target_os = "macos")]
fn run_agent(options: DaemonOptions) -> i32 {
    let mtm = MainThreadMarker::new().expect("Agent must start on the main thread");
    let gui_gate = GuiSessionGate::new();
    let options = options.with_gui_session_gate(Arc::clone(&gui_gate));
    let worker_gate = Arc::clone(&gui_gate);

    // 立即拉起后台 daemon 线程与主线程 `NSApplicationLoad()` 并行执行：
    // TOML 解析、`Store::open`、`FrontendPlugin` 硬件 SHA-256 与 `ApiPlugin` socket bind 均不再
    // 串行等待 ~22.5 ms AppKit 启动；触及 AppKit 的 `NotifyPlugin`/`NetworkWakeService` 则通过
    // `GuiSessionGate` 严格等待 GUI 会话就绪后再装配。
    let worker = match std::thread::Builder::new()
        .name("maild-agent-daemon".into())
        .spawn(move || {
            let _stop = StopApplicationOnDrop(worker_gate);
            maild::daemon::apply_background_qos();
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => {
                    let code = runtime.block_on(daemon_exit_code(options));
                    // 限时回收 Tokio 阻塞线程池：若仍有阻塞线程停留在 macOS Keychain 弹窗或系统
                    // 阻塞调用中，避免 `Tokio::BlockingPool::drop` 无限挂死 Quit。
                    runtime.shutdown_timeout(Duration::from_secs(2));
                    code
                }
                Err(_) => {
                    maild::diag_log::emit_line("[maild-agent] 意外故障: 无法创建后台运行环境");
                    1
                }
            }
        }) {
        Ok(worker) => worker,
        Err(_) => {
            maild::diag_log::emit_line("[maild-agent] 意外故障: 无法启动后台线程");
            return 1;
        }
    };

    // Guard ensures even a panic during AppKit bootstrap unblocks `wait_gui_ready()`.
    struct SignalGuiReadyOnDrop(Option<Arc<GuiSessionGate>>);
    impl Drop for SignalGuiReadyOnDrop {
        fn drop(&mut self) {
            if let Some(gate) = self.0.take() {
                let _ = gate.mark_gui_ready();
            }
        }
    }
    let mut gui_guard = SignalGuiReadyOnDrop(Some(Arc::clone(&gui_gate)));

    maild::notify::prepare_macos_gui_session();
    let application = NSApplication::sharedApplication(mtm);
    application.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let should_run_loop = gui_guard
        .0
        .take()
        .is_none_or(|gate| gate.mark_gui_ready());
    if should_run_loop {
        application.run();
    }
    worker
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

#[cfg(target_os = "macos")]
struct StopApplicationOnDrop(Arc<GuiSessionGate>);

#[cfg(target_os = "macos")]
fn dispatch_stop_when_running(remaining_retries: u8) {
    DispatchQueue::main().exec_async(move || {
        let mtm = MainThreadMarker::new().expect("main queue runs on the main thread");
        let application = NSApplication::sharedApplication(mtm);
        if !application.isRunning() && remaining_retries > 0 {
            let when =
                DispatchTime::try_from(Duration::from_millis(1)).unwrap_or(DispatchTime::NOW);
            let _ = DispatchQueue::main().after(when, move || {
                dispatch_stop_when_running(remaining_retries - 1);
            });
            return;
        }
        application.stop(None);
        // stop: alone does not wake AppKit's event fetch.
        let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
            NSEventType::ApplicationDefined,
            NSPoint::new(0.0, 0.0),
            NSEventModifierFlags::empty(),
            0.0,
            0,
            None,
            0,
            0,
            0,
        )
        .expect("application-defined wake event");
        application.postEvent_atStart(&event, true);
    });
}

#[cfg(target_os = "macos")]
impl Drop for StopApplicationOnDrop {
    fn drop(&mut self) {
        if self.0.mark_daemon_exited() {
            dispatch_stop_when_running(100);
        }
    }
}

async fn daemon_exit_code(options: DaemonOptions) -> i32 {
    // Handled configuration/runtime ownership failures are a clean configuration stop. A Login
    // Item must not turn them into an automatic restart loop. Panics and process crashes retain
    // their normal non-zero status.
    if let Err(error) = run_daemon(options).await {
        // Runner errors may embed TOML parser context. Do not copy those details to a background
        // process log because the source line can contain credentials or bearer tokens.
        if error.is_configuration_stop() {
            maild::diag_log::emit_line(&format!(
                "[maild-agent] 配置停止: 无法从平台配置启动 {}",
                maild_brand::CLI_DAEMON
            ));
        } else {
            maild::diag_log::emit_line("[maild-agent] 意外故障: 无法安装后台运行环境");
            return 1;
        }
    }
    0
}

fn lifecycle_root(paths: &AppPaths) -> &std::path::Path {
    if paths.runtime_dir.starts_with(&paths.data_dir) {
        &paths.data_dir
    } else {
        &paths.runtime_dir
    }
}

fn clear_interactive_overrides() {
    for name in [
        maild_paths::CONFIG_ENV,
        maild_client::API_TOKEN_ENV,
        maild_client::API_URL_ENV,
        maild_client::API_SOCKET_ENV,
        maild_client::API_PIPE_ENV,
    ] {
        std::env::remove_var(name);
    }
}
