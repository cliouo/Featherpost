//! `maild-ui`：默认前端（`maild_brand::UI_BIN`）。端点发现与控制 CLI（`maild_brand::CLI_CTL`）/ 旧桌面壳共用同一套参数与环境变量。

use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use maild_client::{discover_endpoint, DiscoveryOptions};

#[derive(Parser)]
#[command(version, about = format!("{} default frontend (Tauri shell)", maild_brand::PRODUCT_NAME))]
struct Cli {
    /// maild TOML config used to discover the local API transport.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Override the loopback HTTP JSON-RPC endpoint (refused: the shell must bind a frontend
    /// principal, which only same-user IPC can carry).
    #[arg(long, value_name = "URL", conflicts_with_all = ["socket", "pipe"])]
    url: Option<String>,
    /// Connect through a Unix domain socket.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["url", "pipe"])]
    socket: Option<PathBuf>,
    /// Connect through a Windows named pipe.
    #[arg(long, value_name = "NAME", conflicts_with_all = ["url", "socket"])]
    pipe: Option<String>,
}

fn main() {
    maild_ui::trace::record("main");
    let cli = Cli::parse();
    let custom = cli.config.is_some() || cli.url.is_some() || cli.socket.is_some() || cli.pipe.is_some();
    let app_paths = match maild_paths::AppPaths::discover() {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("maild-ui: {error}");
            std::process::exit(2);
        }
    };
    let storage_paths = match maild_ui::translation::TranslationStoragePaths::resolve_with_app_paths(
        cli.config.as_deref(),
        cli.socket.as_deref(),
        cli.pipe.as_deref(),
        cli.url.as_deref(),
        &app_paths,
    ) {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("maild-ui: {error}");
            std::process::exit(2);
        }
    };
    let options = DiscoveryOptions {
        config_path: cli.config,
        url: cli.url,
        socket: cli.socket,
        pipe: cli.pipe,
    };
    let endpoint = match discover_endpoint(&options) {
        Ok(endpoint) => endpoint,
        Err(error) => {
            eprintln!("maild-ui: {}", error.message);
            std::process::exit(2);
        }
    };
    // Angle 2A：用户直接打开独立前端包（如曾固定在 Dock 的 Featherpost Studio.app）且后台离线时，
    // 在获取单实例锁之前移交顶层 Featherpost.app（由启动器拉起后台并单 Dock 承载），避免锁竞态与假离线空窗。
    if maild_ui::standalone_handoff::maybe_handoff_to_host_app_with_paths(
        custom,
        &endpoint,
        &app_paths,
    ) {
        std::process::exit(0);
    }
    // ADR-0044：同一平台 runtime 只有一个主邮件窗口。后到者把已有窗口带到前台后退出；
    // 锁守卫活到 `main` 结束（进程退出即释放）。
    let _instance = match maild_ui::instance_lock::claim_with_paths(custom, &app_paths) {
        maild_ui::instance_lock::InstanceClaim::Owner(lock) => lock,
        maild_ui::instance_lock::InstanceClaim::Focused => std::process::exit(0),
    };

    // 连接 actor 与 Tauri 共用一个 tokio runtime；runtime 活到进程结束。
    // 将 worker 线程限制在 2..=4（而非默认等于全部逻辑核，例如 M4 上的 10 个），
    // 在保持 Tauri 命令、连接 actor 与远程图片抓取并发余量的同时减少空闲线程与内存开销。
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_thread_count())
        .enable_all()
        .build()
        .expect("tokio runtime");
    tauri::async_runtime::set(runtime.handle().clone());
    let bridge = match runtime.block_on(async { maild_ui::Bridge::spawn(endpoint) }) {
        Ok(bridge) => Arc::new(bridge),
        Err(error) => {
            eprintln!("maild-ui: {}", error.message);
            std::process::exit(2);
        }
    };
    maild_ui::trace::record("bridge_spawned");
    let launch = maild_ui::LaunchOptions {
        custom_connection: custom,
        translation_paths: storage_paths,
    };
    if let Err(error) = maild_ui::run_with_launch_options(bridge, launch) {
        eprintln!("maild-ui: {error}");
        std::process::exit(1);
    }
}

fn worker_thread_count() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(2)
        .clamp(2, 4)
}

#[cfg(test)]
mod tests {
    use super::worker_thread_count;

    #[test]
    fn worker_thread_count_is_bounded_between_two_and_four() {
        let count = worker_thread_count();
        assert!((2..=4).contains(&count), "expected 2..=4, got {count}");
    }
}
