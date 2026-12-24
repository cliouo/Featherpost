//! In-process macOS menu-bar lifecycle (`featherpost-agent`, ADR-0046 / ADR-0051 M2).
//!
//! Mounts a pure AppKit `NSStatusItem` + `NSMenu` directly on `featherpost-agent`'s main thread
//! and wires snapshots + triage actions in-process to [`crate::menu_summary::MenuSummaryHub`] and
//! [`Context`]. Headless daemons (`featherpostd`, without `GuiSessionGate` / `GuiSessionReady`)
//! explicitly decline mounting without calling AppKit or leaking a status item.

use std::any::TypeId;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use cordis::{Context, Plugin, PluginError, Service};
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
pub struct MenuConfig {
    /// Retained for backward-compatible parsing of existing `featherpost.toml` files.
    #[serde(default = "default_restart_delay_secs")]
    pub restart_delay_secs: u64,
}

impl Default for MenuConfig {
    fn default() -> Self {
        Self {
            restart_delay_secs: default_restart_delay_secs(),
        }
    }
}

fn default_restart_delay_secs() -> u64 {
    5
}

impl Service for MenuConfig {
    fn name(&self) -> &'static str {
        "menu.config"
    }
}

pub struct MenuSupervisor {
    running: Arc<AtomicBool>,
}

impl MenuSupervisor {
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }
}

impl Service for MenuSupervisor {
    fn name(&self) -> &'static str {
        "menu.supervisor"
    }
}

pub(crate) fn validate_config(config: &MenuConfig) -> Result<(), String> {
    if !(1..=300).contains(&config.restart_delay_secs) {
        return Err("menu restart_delay_secs 必须为 1..=300".into());
    }
    #[cfg(not(target_os = "macos"))]
    return Err("menu 插件当前只支持 macOS".into());
    #[cfg(target_os = "macos")]
    Ok(())
}

pub struct MenuPlugin {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    has_gui_session: bool,
}

impl MenuPlugin {
    pub fn new(has_gui_session: bool) -> Self {
        Self { has_gui_session }
    }
}

impl Plugin for MenuPlugin {
    fn inject(&self) -> Vec<TypeId> {
        #[cfg(target_os = "macos")]
        if self.has_gui_session {
            return vec![
                TypeId::of::<MenuConfig>(),
                TypeId::of::<crate::daemon::GuiSessionReady>(),
                TypeId::of::<crate::menu_summary::MenuSummaryHub>(),
            ];
        }
        vec![TypeId::of::<MenuConfig>()]
    }

    fn apply(&self, ctx: &Context) -> Result<(), PluginError> {
        let config = ctx.get::<MenuConfig>().expect("inject 就绪");
        validate_config(&config)?;

        #[cfg(target_os = "macos")]
        {
            if !self.has_gui_session || ctx.get::<crate::daemon::GuiSessionReady>().is_none() {
                return Err(
                    "menu 插件需要 macOS Agent GUI 会话（无头守护进程不支持内嵌菜单栏）".into(),
                );
            }
            if ctx.get::<crate::store::Store>().is_none() {
                return Err("menu 插件需要 store 服务".into());
            }
            let running = crate::inprocess_menu::mount_in_process_menu(ctx)?;
            ctx.provide::<MenuSupervisor>(Arc::new(MenuSupervisor { running }));
            Ok(())
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = ctx;
            Err("menu 插件当前只支持 macOS".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_restart_delay_is_bounded() {
        assert!(validate_config(&MenuConfig {
            restart_delay_secs: 0,
        })
        .is_err());
        assert!(validate_config(&MenuConfig {
            restart_delay_secs: 301,
        })
        .is_err());
        #[cfg(target_os = "macos")]
        assert!(validate_config(&MenuConfig::default()).is_ok());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn headless_daemon_guard_declines_menu_without_gui_session_or_status_item() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("headless_menu_guard.sqlite3");
        let toml = format!(
            r#"
            [plugins.store.config]
            db_path = "{}"

            [plugins.menu]
            [plugins.menu.config]
            "#,
            db.display()
        );
        let ctx = Context::new();
        let mut assembly = crate::assemble(&ctx, &toml).unwrap();
        assert!(
            assembly
                .report()
                .iter()
                .any(|(name, state)| name == "store" && *state == cordis::FiberState::Active),
            "store plugin must remain Active when headless menu plugin is skipped"
        );
        assert!(
            assembly
                .report()
                .iter()
                .any(|(name, state)| name == "menu" && *state != cordis::FiberState::Active),
            "menu plugin must not become Active in a headless Context without GuiSessionGate"
        );
        assert!(
            ctx.get::<MenuSupervisor>().is_none(),
            "headless daemon must not provide MenuSupervisor"
        );
        assert!(
            !crate::inprocess_menu::macos::is_status_item_mounted(),
            "headless daemon must never mount an NSStatusItem"
        );
        assembly.dispose().await;
    }
}
