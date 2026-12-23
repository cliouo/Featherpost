use maild_client::{
    discover_endpoint, DiscoveryOptions, Endpoint, NativeAppLayout, RpcClient,
    BUILTIN_RECOVERY_FRONTEND,
};
use maild_l10n::Launcher;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::l10n::text;

/// JSON-RPC "method not found": the running Agent predates the method.
const METHOD_NOT_FOUND: i64 = -32601;
/// `repairBuiltinFrontend` could not fully confirm the repair.
const REPAIR_INCOMPLETE: i64 = -32017;

/// Why a daemon call failed. Callers branch on this, never on the (localized) dialog text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CallError {
    /// No usable local connection (custom connection, HTTP endpoint, discovery failure).
    NoConnection,
    /// No answer within the deadline; the request may still be running.
    Unconfirmed,
    /// The call failed with this JSON-RPC error code (`None`: transport or decoding failure).
    Rpc(Option<i64>),
}

impl CallError {
    /// The dialog text for this failure.
    fn message(self, t: &'static Launcher) -> &'static str {
        match self {
            CallError::NoConnection => t.error_local_connection_unavailable,
            CallError::Unconfirmed => t.error_operation_unconfirmed,
            CallError::Rpc(Some(METHOD_NOT_FOUND)) => t.error_unsupported_by_agent,
            CallError::Rpc(Some(REPAIR_INCOMPLETE)) => t.error_repair_incomplete,
            CallError::Rpc(_) => t.error_agent_unconfirmed,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Status {
    pub online: bool,
    pub mailbox_available: bool,
    pub can_manage: bool,
    pub login: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    OpenMailbox,
    Repair,
    StartOnce,
    Stop,
    RegisterLogin,
    UnregisterLogin,
    SystemSettings,
}

/// A small seam keeps native interaction tests/preview entirely separate from real user data.
pub trait Controller {
    fn status(&mut self) -> Status;
    fn perform(&mut self, operation: Operation) -> Result<&'static str, &'static str>;
    fn mailbox_host(&mut self) -> Result<Option<PathBuf>, &'static str> {
        Ok(None)
    }
}

pub struct NativeController {
    runtime: tokio::runtime::Runtime,
    client: Option<RpcClient>,
    layout: Option<NativeAppLayout>,
    overrides: bool,
}

impl NativeController {
    pub fn discover() -> Result<Self, &'static str> {
        let overrides = NativeAppLayout::has_custom_connection();
        let layout = NativeAppLayout::discover();
        Self::discover_with_layout(overrides, layout)
    }

    pub(crate) fn discover_with_layout(
        overrides: bool,
        discovered_layout: Result<Option<NativeAppLayout>, &'static str>,
    ) -> Result<Self, &'static str> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|_| text().error_connection_setup)?;
        let client = if overrides {
            None
        } else {
            discover_endpoint(&DiscoveryOptions::default())
                .ok()
                .filter(|endpoint| !matches!(endpoint, Endpoint::Http { .. }))
                .and_then(|endpoint| RpcClient::new(endpoint).ok())
        };
        let layout = discovered_layout.map_err(|_| text().error_app_incomplete)?;
        Ok(Self {
            runtime,
            client,
            layout,
            overrides,
        })
    }

    fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, &'static str> {
        self.try_call(method, params, timeout)
            .map_err(|error| error.message(text()))
    }

    fn try_call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, CallError> {
        let client = self.client.as_ref().ok_or(CallError::NoConnection)?;
        self.runtime.block_on(async {
            tokio::time::timeout(timeout + Duration::from_secs(1), async {
                let mut connection = client.connect_stream().await?;
                connection.call_with_timeout(method, params, timeout, |_| {}).await
            }).await
                .map_err(|_| CallError::Unconfirmed)?
                .map_err(|error| CallError::Rpc(error.rpc_code))
        })
    }

    /// Re-negotiate the dialog language: the daemon's `effective` list when it answers,
    /// otherwise the OS preferred languages (ADR-0048 decision 6, open item 2).
    fn refresh_locale(&self, online: bool) {
        let effective = if online { self.daemon_locale() } else { None };
        crate::l10n::apply_daemon_preference(effective.as_deref());
    }

    fn daemon_locale(&self) -> Option<Vec<String>> {
        let client = self.client.as_ref()?;
        // Build the timeout inside the runtime: `tokio::time::timeout` needs a reactor at creation.
        let answer = self.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), client.locale_preference()).await
        });
        Some(answer.ok()?.ok()?.effective)
    }

    fn managed(&self) -> Result<&NativeAppLayout, &'static str> {
        if self.overrides {
            return Err(text().error_custom_connection);
        }
        self.layout
            .as_ref()
            .ok_or(text().error_open_from_full_app)
    }

    fn online(&self) -> bool {
        self.call("getAgentInfo", json!({}), Duration::from_secs(2))
            .is_ok()
    }

    /// Connect once and fetch both `getAgentInfo` and `listFrontends` on the same stream,
    /// avoiding redundant UDS reconnects on every app open.
    fn fetch_agent_and_catalog(&self) -> Option<(Value, Value)> {
        let client = self.client.as_ref()?;
        self.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(3), async {
                let mut connection = client.connect_stream().await.ok()?;
                let info = connection
                    .call_with_timeout("getAgentInfo", json!({}), Duration::from_secs(2), |_| {})
                    .await
                    .ok()?;
                let catalog = connection
                    .call_with_timeout("listFrontends", json!({}), Duration::from_secs(2), |_| {})
                    .await
                    .ok()?;
                Some((info, catalog))
            })
            .await
            .ok()
            .flatten()
        })
    }

    /// Fast bounded polling loop (5→10→15 ms) running concurrently with non-blocking
    /// `NSWorkspace::openApplicationAtURL`. Fails fast if LaunchServices reports `Ok(false)`.
    fn wait_online_and_catalog(
        &self,
        budget: Duration,
        launch_rx: Option<&std::sync::mpsc::Receiver<bool>>,
    ) -> Option<(Value, Value)> {
        let deadline = std::time::Instant::now() + budget;
        let mut attempt = 0usize;
        loop {
            if let Some(rx) = launch_rx {
                if matches!(rx.try_recv(), Ok(false)) {
                    return None;
                }
            }
            if let Some(pair) = self.fetch_agent_and_catalog() {
                return Some(pair);
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return None;
            }
            let step = wait_online_backoff(attempt).min(deadline.saturating_duration_since(now));
            attempt = attempt.saturating_add(1);
            std::thread::sleep(step);
        }
    }

    /// Shared Agent start helper:
    /// - `check_online = false` avoids a redundant 2nd offline UDS probe when `open_on_launch`
    ///   just proved the daemon is down;
    /// - `wait_workspace = false` returns the LaunchServices completion channel immediately so
    ///   `wait_online_and_catalog` polls the socket concurrently with `NSWorkspace`.
    fn start_agent_once(
        &self,
        check_online: bool,
        wait_workspace: bool,
    ) -> Result<(&'static str, Option<std::sync::mpsc::Receiver<bool>>), &'static str> {
        let (exe, agent_app) = {
            let layout = self.managed()?;
            let incomplete = |error: &str| {
                eprintln!("{}: {error}", maild_brand::LAUNCHER_BIN);
                text().error_app_incomplete
            };
            (
                layout.agent_executable().map_err(incomplete)?,
                layout.agent_app_bundle().map_err(incomplete)?,
            )
        };
        if check_online && self.online() {
            return Ok((text().result_background_connected, None));
        }
        let paths = maild_paths::AppPaths::discover()
            .map_err(|_| text().error_platform_dirs_unavailable)?;
        let managed = if paths.runtime_dir.starts_with(&paths.data_dir) {
            &paths.data_dir
        } else {
            &paths.runtime_dir
        };
        match maild::agent_lifecycle::AgentLifecycleLock::probe(managed, &paths.runtime_dir) {
            Ok(maild::agent_lifecycle::AgentLifecycleStatus::Idle) => {}
            _ => return Err(text().error_background_busy),
        }
        if self.client.is_none() {
            return Err(text().error_background_config_unavailable);
        }
        // ADR-0044: in the real user session, LaunchServices owns the Agent as its own
        // `LSUIElement` app, outside this process's coalition, so the product Dock icon
        // goes dark as soon as the window closes. Isolated HOME trials keep a direct,
        // environment-preserving child (LaunchServices would use the real home).
        maild::daemon::launch_trace::emit("launcher", "nsworkspace_launch");
        if super::platform::launches_through_workspace() {
            if wait_workspace {
                super::platform::open_agent_app(&agent_app)?;
                return Ok((text().result_start_requested, None));
            }
            let rx = super::platform::open_agent_app_async(&agent_app)?;
            return Ok((text().result_start_requested, Some(rx)));
        }
        let mut command = maild_client::native_child_command(&exe);
        maild::daemon::launch_trace::propagate_env(&mut command);
        let mut child = command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|_| text().error_start_failed)?;
        // Intentionally independent of the recovery/reader window lifetime (ADR-0039).
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok((text().result_start_requested, None))
    }

    /// Normal app-bundle open: ensure a background exists, then route the mailbox (ADR-0044):
    /// the healthy bundled default is hosted in place by this very process (`InPlace`), a
    /// third-party default is activated by the Agent (`Requested`, this process may exit; a later
    /// asynchronous activation failure is routed back to native recovery by the Agent), and
    /// everything else falls through to the recovery window with its honest status.
    pub fn open_on_launch(&mut self, before_request: impl FnOnce()) -> LaunchOutcome {
        if self.client.is_none() {
            return LaunchOutcome::Recovery;
        }
        let (agent_info, catalog) = match self.fetch_agent_and_catalog() {
            Some(pair) => pair,
            None => {
                if self.layout.is_none() || self.overrides {
                    return LaunchOutcome::Recovery;
                }
                // Signed builds use the user-registered login item; only the unsigned Preview starts
                // its embedded Agent on open (ADR-0039). Neither registers anything implicitly.
                let launch_rx = if super::platform::uses_preview_agent() {
                    match self.start_agent_once(false, false) {
                        Ok((_, rx)) => rx,
                        Err(_) => return LaunchOutcome::Recovery,
                    }
                } else if !super::platform::login_enabled() {
                    return LaunchOutcome::Recovery;
                } else {
                    None
                };
                match self.wait_online_and_catalog(Duration::from_secs(10), launch_rx.as_ref()) {
                    Some(pair) => pair,
                    None => return LaunchOutcome::Recovery,
                }
            }
        };
        let mut in_place = None;
        match resolve_launch_route(
            &catalog,
            super::platform::main_window_pid_for,
            |frontend_id| {
                let (check, exe) = self.in_place_ui(frontend_id, Some(&agent_info));
                in_place = exe;
                check
            },
        ) {
            ResolvedLaunchRoute::FocusExisting(target, pid) => {
                // ADR-0045：窗口已在运行（`.main-ui.lock` 有主），先于 `in_place_ui` 校验聚焦，
                // 避免唤醒已有窗口时重复做 18.86 MiB SHA-256；且仅在确定默认前端为内置前端后执行，
                // 绝不劫持第三方默认前端。
                let _ = self.request_mailbox(&target);
                if let Some(pid) = pid {
                    super::platform::focus(pid);
                }
                LaunchOutcome::Focused
            }
            ResolvedLaunchRoute::InPlace(_target) => {
                in_place.map_or(LaunchOutcome::Recovery, LaunchOutcome::InPlace)
            }
            ResolvedLaunchRoute::Frontend(target) => {
                before_request();
                // No redundant inbox intent for the in-place path: it would supersede a queued
                // notification/menu intent, and the bundled UI shows the inbox when nothing is queued.
                if self
                    .request_mailbox(&target)
                    .is_ok_and(|response| response["activation_requested"] == true)
                {
                    LaunchOutcome::Requested
                } else {
                    LaunchOutcome::Recovery
                }
            }
            ResolvedLaunchRoute::Recovery => LaunchOutcome::Recovery,
        }
    }

    /// Whether this complete app bundle can host the bundled frontend (`BUNDLED_FRONTEND_ID`)
    /// itself. The catalog entry already proves the managed frontend exists, is a valid package
    /// and is protocol compatible; the installed executable must also be intact against the
    /// same-version bundled `recovery.sha256`, so damage keeps routing to native recovery
    /// (ADR-0039/0040). A different installed standalone version falls back to
    /// `InPlace::Unavailable` so the Agent activates that managed bundle instead.
    fn in_place_ui(&self, frontend_id: &str, cached_agent_info: Option<&Value>) -> (InPlace, Option<PathBuf>) {
        if frontend_id != maild::recovery::BUNDLED_FRONTEND_ID {
            return (InPlace::Unavailable, None);
        }
        let Some(layout) = self.layout.as_ref().filter(|_| !self.overrides) else {
            return (InPlace::Unavailable, None);
        };
        let Ok(exe) = layout.ui_executable() else {
            return (InPlace::Unavailable, None);
        };
        let Ok(paths) = maild_paths::AppPaths::discover() else {
            return (InPlace::Unavailable, None);
        };
        let installed = paths.frontend_dir.join(frontend_id);
        let payload = layout.bundled_frontend_payload();
        let mut check =
            maild::frontend::inspect_installed_frontend(frontend_id, &installed, &payload);
        if matches!(check, Ok(maild::frontend::InstalledFrontendMatch::Stale))
            && self.resync_stale_bundled_frontend(layout, frontend_id, cached_agent_info)
        {
            check = maild::frontend::inspect_installed_frontend(frontend_id, &installed, &payload);
        }
        in_place_from_check(check, exe)
    }

    /// Same version, different build: this app was rebuilt or reinstalled while an Agent kept
    /// running, so the installed copy is the previous build. Ask that Agent to rerun its startup
    /// refresh, but only when it runs from this very app bundle, whose payload the check compares.
    /// Agents that predate `resyncBuiltinFrontend` fall back to `repairBuiltinFrontend`, which
    /// also persists the bundled frontend as default (it already is the default on this route).
    fn resync_stale_bundled_frontend(
        &self,
        layout: &NativeAppLayout,
        frontend_id: &str,
        cached_agent_info: Option<&Value>,
    ) -> bool {
        let fetched;
        let info = match cached_agent_info {
            Some(info) => info,
            None => {
                let Ok(value) = self.call("getAgentInfo", json!({}), Duration::from_secs(2)) else {
                    return false;
                };
                fetched = value;
                &fetched
            }
        };
        let same_bundle = info["executable_path"]
            .as_str()
            .is_some_and(|path| Path::new(path).starts_with(layout.app_bundle()));
        if !same_bundle {
            return false;
        }
        let response =
            match self.try_call("resyncBuiltinFrontend", json!({}), Duration::from_secs(60)) {
                Err(CallError::Rpc(Some(METHOD_NOT_FOUND))) => {
                    self.try_call("repairBuiltinFrontend", json!({}), Duration::from_secs(60))
                }
                other => other,
            };
        response.is_ok_and(|response| resync_response_confirmed(&response, frontend_id))
    }

    fn request_mailbox(&self, target: &MailboxTarget) -> Result<Value, &'static str> {
        self.call(
            "openFrontend",
            json!({"frontend":target.id,"intent":{"route":"inbox"}}),
            Duration::from_secs(5),
        )
    }

    fn mailbox_target(&self) -> Result<MailboxTarget, &'static str> {
        let catalog = self.call("listFrontends", json!({}), Duration::from_secs(2))?;
        mailbox_target(&catalog).ok_or(text().error_mailbox_unavailable)
    }
}

/// What a normal (non-repair) open of the app bundle resolved to.
#[derive(Debug, Eq, PartialEq)]
pub enum LaunchOutcome {
    /// The Agent was asked to activate a (third-party) frontend; this process may exit.
    Requested,
    /// Host the bundled frontend in place: `exec` this `Contents/MacOS/<UI_BIN>` (ADR-0044).
    InPlace(PathBuf),
    /// Show the native recovery window.
    Recovery,
    /// A running mail window (possibly hidden in the menu bar) was woken and focused (ADR-0045);
    /// this process exits.
    Focused,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InPlace {
    /// Same-bundle UI executable and the installed package are both healthy.
    Ready,
    /// No in-place executable (older bundle, development binary, overrides): ask the Agent.
    Unavailable,
    /// The installed bundled frontend is damaged: native recovery, never a window.
    Damaged,
}

fn wait_online_backoff(attempt: usize) -> Duration {
    match attempt {
        0 => Duration::from_millis(5),
        1 => Duration::from_millis(10),
        _ => Duration::from_millis(15),
    }
}

#[derive(Debug)]
#[allow(dead_code)]
enum LaunchRoute {
    InPlace(MailboxTarget),
    Frontend(MailboxTarget),
    Recovery,
}

#[derive(Debug)]
enum ResolvedLaunchRoute {
    FocusExisting(MailboxTarget, Option<i32>),
    InPlace(MailboxTarget),
    Frontend(MailboxTarget),
    Recovery,
}

/// Normal-launch routing (ADR-0044/0045/0049):
/// 1. Resolve the catalogued default frontend FIRST (`mailbox_target`).
/// 2. Third-party defaults go straight to `Frontend` without ever touching `main_window_pid`
///    or `in_place` (preventing hijacking of third-party frontends).
/// 3. For the bundled default, check `main_window_pid` BEFORE `in_place` so waking an already
///    running window skips the full-binary SHA-256 check completely.
fn resolve_launch_route(
    catalog: &Value,
    main_window_pid: impl FnOnce(&str) -> Option<Option<i32>>,
    in_place: impl FnOnce(&str) -> InPlace,
) -> ResolvedLaunchRoute {
    let Some(target) = mailbox_target(catalog) else {
        return ResolvedLaunchRoute::Recovery;
    };
    if !is_in_place_candidate(&target.id) {
        return ResolvedLaunchRoute::Frontend(target);
    }
    if let Some(pid) = main_window_pid(&target.id) {
        return ResolvedLaunchRoute::FocusExisting(target, pid);
    }
    match in_place(&target.id) {
        InPlace::Ready => ResolvedLaunchRoute::InPlace(target),
        InPlace::Unavailable => ResolvedLaunchRoute::Frontend(target),
        InPlace::Damaged => ResolvedLaunchRoute::Recovery,
    }
}

fn is_in_place_candidate(id: &str) -> bool {
    id == maild::recovery::BUNDLED_FRONTEND_ID
}

fn in_place_from_check(
    check: Result<maild::frontend::InstalledFrontendMatch, String>,
    exe: PathBuf,
) -> (InPlace, Option<PathBuf>) {
    use maild::frontend::InstalledFrontendMatch;
    match check {
        Ok(InstalledFrontendMatch::MatchesBundled) => (InPlace::Ready, Some(exe)),
        Ok(InstalledFrontendMatch::DifferentVersion | InstalledFrontendMatch::Unreferenced) => {
            (InPlace::Unavailable, None)
        }
        Ok(InstalledFrontendMatch::Stale) => {
            eprintln!(
                "{}: 已装内置前端与同版本打包校验和不一致",
                maild_brand::LAUNCHER_BIN
            );
            (InPlace::Damaged, None)
        }
        Err(error) => {
            eprintln!("{}: {error}", maild_brand::LAUNCHER_BIN);
            (InPlace::Damaged, None)
        }
    }
}

fn resync_response_confirmed(response: &Value, frontend_id: &str) -> bool {
    if let Some(ids) = response["ids"].as_array() {
        return ids.iter().any(|id| id.as_str() == Some(frontend_id));
    }
    response["id"].as_str() == Some(frontend_id)
}

/// Pure routing of a `listFrontends` catalog (ADR-0044 / ADR-0049). `in_place` is only consulted
/// when the catalogued, inbox-capable default is the bundled frontend (`BUNDLED_FRONTEND_ID`).
fn launch_route(catalog: &Value, in_place: impl FnOnce(&str) -> InPlace) -> LaunchRoute {
    let Some(target) = mailbox_target(catalog) else {
        return LaunchRoute::Recovery;
    };
    if !is_in_place_candidate(&target.id) {
        return LaunchRoute::Frontend(target);
    }
    match in_place(&target.id) {
        InPlace::Ready => LaunchRoute::InPlace(target),
        InPlace::Unavailable => LaunchRoute::Frontend(target),
        InPlace::Damaged => LaunchRoute::Recovery,
    }
}

fn recovery_mailbox_host(
    catalog: &Value,
    main_window_running: bool,
    in_place: impl FnOnce(&str) -> (InPlace, Option<PathBuf>),
) -> Result<Option<PathBuf>, &'static str> {
    let mut exe = None;
    match launch_route(catalog, |frontend_id| {
        let (check, path) = in_place(frontend_id);
        exe = path;
        check
    }) {
        LaunchRoute::InPlace(_) if !main_window_running => Ok(exe),
        LaunchRoute::InPlace(_) => Ok(None),
        LaunchRoute::Frontend(_) => Ok(None),
        LaunchRoute::Recovery => Err(text().error_mailbox_unavailable),
    }
}

#[derive(Debug)]
struct MailboxTarget {
    id: String,
    independent: bool,
}

fn mailbox_target(catalog: &Value) -> Option<MailboxTarget> {
    let id = catalog["default"].as_str()?;
    if id == BUILTIN_RECOVERY_FRONTEND {
        return None;
    }
    let frontend = catalog["frontends"]
        .as_array()?
        .iter()
        .find(|f| f["id"] == id)?;
    frontend["capabilities"]
        .as_array()?
        .iter()
        .any(|v| v == "inbox")
        .then(|| MailboxTarget {
            id: id.to_owned(),
            independent: frontend["lifecycle"] == "independent",
        })
}

fn mailbox_response(
    t: &'static Launcher,
    target: &MailboxTarget,
    response: &Value,
) -> Result<&'static str, &'static str> {
    if response["activation_requested"] == true {
        Ok(t.result_mailbox_requested)
    } else if target.independent && response["queued"] == true {
        Ok(t.result_mailbox_queued)
    } else {
        Err(t.error_mailbox_cannot_open)
    }
}

fn repair_response_confirmed(response: &Value) -> bool {
    response["id"].as_str() == Some(maild::recovery::BUNDLED_FRONTEND_ID)
}

impl Controller for NativeController {
    fn mailbox_host(&mut self) -> Result<Option<PathBuf>, &'static str> {
        let catalog = self.call("listFrontends", json!({}), Duration::from_secs(2))?;
        recovery_mailbox_host(&catalog, super::platform::main_window_running(), |frontend_id| {
            self.in_place_ui(frontend_id, None)
        })
    }

    fn status(&mut self) -> Status {
        let online = self.online();
        // Every status refresh is also when the dialogs pick up a changed language preference.
        self.refresh_locale(online);
        let mailbox_available = online && self.mailbox_target().is_ok();
        Status {
            online,
            mailbox_available,
            can_manage: self.layout.is_some() && !self.overrides,
            login: if self.layout.is_some() {
                super::platform::status().into()
            } else {
                (text().login_manage_from_app)(maild_brand::APP_BUNDLE_NAME)
            },
        }
    }

    fn perform(&mut self, operation: Operation) -> Result<&'static str, &'static str> {
        match operation {
            Operation::OpenMailbox => {
                let target = self.mailbox_target()?;
                let response = self.request_mailbox(&target)?;
                mailbox_response(text(), &target, &response)
            }
            Operation::Repair => {
                self.managed()?;
                if self.status().online {
                    let response =
                        self.call("repairBuiltinFrontend", json!({}), Duration::from_secs(60))?;
                    if !repair_response_confirmed(&response) {
                        return Err(text().error_repair_unconfirmed);
                    }
                    Ok(text().result_repaired_online)
                } else {
                    maild::recovery::repair_offline()
                        .map_err(|_| text().error_repair_offline_failed)?;
                    Ok(text().result_repaired_offline)
                }
            }
            Operation::StartOnce => self.start_agent_once(true, true).map(|(msg, _)| msg),
            Operation::Stop => {
                self.managed()?;
                let response = self.call("stopManagedAgent", json!({}), Duration::from_secs(5))?;
                if response["stopping"] != true {
                    return Err(text().error_stop_unconfirmed);
                }
                Ok(text().result_stop_accepted)
            }
            Operation::RegisterLogin => {
                self.managed()?;
                super::platform::register()?;
                Ok(text().result_login_register_requested)
            }
            Operation::UnregisterLogin => {
                self.managed()?;
                super::platform::unregister()?;
                Ok(text().result_login_unregistered)
            }
            Operation::SystemSettings => {
                self.managed()?;
                super::platform::open_settings();
                Ok(text().result_login_settings_requested)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_hands_off_healthy_bundled_ui_without_workspace_activation() {
        let exe = PathBuf::from("/app/Contents/MacOS/featherpost-studio");
        assert_eq!(
            recovery_mailbox_host(&catalog(maild_brand::BUNDLED_FRONTEND_ID), false, |id| {
                assert_eq!(id, maild_brand::BUNDLED_FRONTEND_ID);
                (InPlace::Ready, Some(exe.clone()))
            }),
            Ok(Some(exe))
        );
        assert_eq!(
            recovery_mailbox_host(&catalog("org.example.reader"), false, |_| panic!("third-party")),
            Ok(None)
        );
        assert_eq!(
            recovery_mailbox_host(&catalog(maild_brand::BUNDLED_FRONTEND_ID), false, |_| {
                (InPlace::Unavailable, None)
            }),
            Ok(None)
        );
        assert!(recovery_mailbox_host(&json!({}), false, |_| panic!("no default")).is_err());
        assert!(recovery_mailbox_host(&catalog(maild_brand::BUNDLED_FRONTEND_ID), false, |_| {
            (InPlace::Damaged, None)
        }).is_err());
    }

    #[test]
    fn recovery_uses_inbox_activation_for_an_existing_main_window() {
        assert_eq!(
            recovery_mailbox_host(&catalog(maild_brand::BUNDLED_FRONTEND_ID), true, |_| {
                (
                    InPlace::Ready,
                    Some(PathBuf::from("/app/Contents/MacOS/featherpost-studio")),
                )
            }),
            Ok(None)
        );
    }

    #[test]
    fn independent_delivery_is_queued_and_managed_activation_is_only_a_request() {
        let mut target = MailboxTarget {
            id: "reader".into(),
            independent: true,
        };
        let zh = &maild_l10n::ZH_HANS.launcher;
        let queued = json!({"queued":true,"activation_requested":false});
        let requested = json!({"queued":true,"activation_requested":true});
        assert!(mailbox_response(zh, &target, &queued).unwrap().contains("队列"));
        let en = &maild_l10n::EN.launcher;
        assert_eq!(
            mailbox_response(en, &target, &queued),
            Ok(en.result_mailbox_queued)
        );
        target.independent = false;
        assert!(mailbox_response(zh, &target, &queued).is_err());
        assert_eq!(
            mailbox_response(en, &target, &queued),
            Err(en.error_mailbox_cannot_open)
        );
        assert!(mailbox_response(zh, &target, &requested)
            .unwrap()
            .contains("确认邮件窗口打开后"));
        assert_eq!(
            mailbox_response(en, &target, &requested),
            Ok(en.result_mailbox_requested)
        );
    }

    #[test]
    fn call_errors_branch_on_rpc_codes_not_on_text() {
        for messages in [&maild_l10n::ZH_HANS, &maild_l10n::EN] {
            let t = &messages.launcher;
            assert_eq!(
                CallError::Rpc(Some(METHOD_NOT_FOUND)).message(t),
                t.error_unsupported_by_agent
            );
            assert_eq!(
                CallError::Rpc(Some(REPAIR_INCOMPLETE)).message(t),
                t.error_repair_incomplete
            );
            assert_eq!(CallError::Rpc(Some(-32603)).message(t), t.error_agent_unconfirmed);
            assert_eq!(CallError::Rpc(None).message(t), t.error_agent_unconfirmed);
            assert_eq!(CallError::Unconfirmed.message(t), t.error_operation_unconfirmed);
            assert_eq!(
                CallError::NoConnection.message(t),
                t.error_local_connection_unavailable
            );
        }
        assert_eq!(
            maild_l10n::ZH_HANS.launcher.error_unsupported_by_agent,
            "后台版本不支持此操作，请先退出旧后台并使用完整的新版本应用"
        );
    }
    #[test]
    fn mailbox_target_requires_an_actual_inbox_frontend() {
        for (id, capabilities, expected) in [
            ("builtin-repair", json!(["background"]), None),
            ("settings.only", json!(["settings"]), None),
            ("reader", json!(["inbox", "message"]), Some("reader")),
        ] {
            let catalog = json!({"default":id,"frontends":[{"id":id,"capabilities":capabilities}]});
            assert_eq!(
                mailbox_target(&catalog).map(|target| target.id).as_deref(),
                expected
            );
        }
        assert!(mailbox_target(&json!({"default":"missing","frontends":[]})).is_none());
    }
    fn catalog(default: &str) -> Value {
        json!({"default":default,"frontends":[
            {"id":"builtin-repair","capabilities":["background"]},
            {"id":maild_brand::BUNDLED_FRONTEND_ID,"version":"0.4.0","capabilities":["inbox","message","compose","settings","background"],"lifecycle":"on_demand"},
            {"id":"org.example.reader","capabilities":["inbox"],"lifecycle":"on_demand"},
        ]})
    }
    #[test]
    fn healthy_bundled_default_is_hosted_in_place_with_actual_target() {
        let route = launch_route(&catalog(maild_brand::BUNDLED_FRONTEND_ID), |id| {
            assert_eq!(id, maild_brand::BUNDLED_FRONTEND_ID);
            InPlace::Ready
        });
        assert!(matches!(route, LaunchRoute::InPlace(target) if target.id == maild_brand::BUNDLED_FRONTEND_ID));
    }
    #[test]
    fn bundled_default_without_in_place_ui_still_asks_the_agent() {
        let route = launch_route(&catalog(maild_brand::BUNDLED_FRONTEND_ID), |_| InPlace::Unavailable);
        assert!(matches!(route, LaunchRoute::Frontend(target) if target.id == maild_brand::BUNDLED_FRONTEND_ID));
    }
    #[test]
    fn third_party_default_uses_open_frontend_without_in_place_checks() {
        let route = launch_route(&catalog("org.example.reader"), |_| {
            panic!("third-party frontends are never hosted in place")
        });
        assert!(matches!(route, LaunchRoute::Frontend(target) if target.id == "org.example.reader"));
    }
    #[test]
    fn missing_or_damaged_bundled_frontend_shows_recovery() {
        // Removed/unloadable bundled frontend: the daemon reports the native repair default.
        let route = launch_route(&catalog("builtin-repair"), |_| panic!("no window to host"));
        assert!(matches!(route, LaunchRoute::Recovery));
        // A default that is not in the catalog any more.
        let route = launch_route(
            &json!({"default":maild_brand::BUNDLED_FRONTEND_ID,"frontends":[]}),
            |_| panic!("no window to host"),
        );
        assert!(matches!(route, LaunchRoute::Recovery));
        // Same-version bytes differ from the bundled checksum.
        let route = launch_route(&catalog(maild_brand::BUNDLED_FRONTEND_ID), |_| InPlace::Damaged);
        assert!(matches!(route, LaunchRoute::Recovery));
    }

    #[test]
    fn different_standalone_version_falls_back_to_managed_bundle() {
        use maild::frontend::InstalledFrontendMatch;
        let exe = PathBuf::from("/app/Contents/MacOS/featherpost-studio");
        assert_eq!(
            in_place_from_check(Ok(InstalledFrontendMatch::MatchesBundled), exe.clone()),
            (InPlace::Ready, Some(exe.clone()))
        );
        assert_eq!(
            in_place_from_check(Ok(InstalledFrontendMatch::DifferentVersion), exe.clone()),
            (InPlace::Unavailable, None)
        );
        assert_eq!(
            in_place_from_check(Ok(InstalledFrontendMatch::Unreferenced), exe.clone()),
            (InPlace::Unavailable, None)
        );
        assert_eq!(
            in_place_from_check(Ok(InstalledFrontendMatch::Stale), exe.clone()),
            (InPlace::Damaged, None)
        );
        assert_eq!(
            in_place_from_check(Err("damaged".into()), exe),
            (InPlace::Damaged, None)
        );
    }

    #[test]
    fn resync_confirmation_supports_multi_id_and_single_id_responses() {
        let modern = json!({
            "id": maild::recovery::BUNDLED_FRONTEND_ID,
            "ids": [maild::recovery::BUNDLED_FRONTEND_ID],
            "replaced": true,
            "replaced_ids": [maild::recovery::BUNDLED_FRONTEND_ID],
        });
        assert!(resync_response_confirmed(&modern, maild::recovery::BUNDLED_FRONTEND_ID));
        assert!(!resync_response_confirmed(&modern, "org.example.reader"));

        let single = json!({
            "id": maild::recovery::BUNDLED_FRONTEND_ID,
            "replaced": false,
        });
        assert!(resync_response_confirmed(&single, maild::recovery::BUNDLED_FRONTEND_ID));
        assert!(!resync_response_confirmed(&single, maild_client::LEGACY_UI_FRONTEND));
    }

    #[test]
    fn repair_confirmation_accepts_bundled_frontend_only() {
        assert!(repair_response_confirmed(&json!({
            "id": maild::recovery::BUNDLED_FRONTEND_ID
        })));
        assert!(!repair_response_confirmed(&json!({
            "id": maild_client::LEGACY_UI_FRONTEND
        })));
        assert!(!repair_response_confirmed(&json!({
            "id": "org.example.third-party"
        })));
        assert!(!repair_response_confirmed(&json!({})));
    }

    #[test]
    fn resolve_launch_route_checks_running_window_before_in_place_and_never_hijacks_third_party() {
        // Running bundled main window skips `in_place_ui` (no SHA-256 on focus wakeup).
        let route = resolve_launch_route(
            &catalog(maild_brand::BUNDLED_FRONTEND_ID),
            |id| {
                assert_eq!(id, maild_brand::BUNDLED_FRONTEND_ID);
                Some(Some(4242))
            },
            |_| panic!("in_place_ui must not run when main window is already running"),
        );
        assert!(matches!(
            route,
            ResolvedLaunchRoute::FocusExisting(target, Some(4242))
                if target.id == maild_brand::BUNDLED_FRONTEND_ID
        ));

        // Third-party default frontend NEVER queries `main_window_pid_for` or `in_place_ui`.
        let route = resolve_launch_route(
            &catalog("org.example.reader"),
            |_| panic!("third-party default must never probe bundled main window lock"),
            |_| panic!("third-party default must never run in_place_ui"),
        );
        assert!(matches!(
            route,
            ResolvedLaunchRoute::Frontend(target) if target.id == "org.example.reader"
        ));

        // Bundled default with no running window proceeds to `in_place_ui`.
        let route = resolve_launch_route(
            &catalog(maild_brand::BUNDLED_FRONTEND_ID),
            |_| None,
            |_| InPlace::Ready,
        );
        assert!(matches!(
            route,
            ResolvedLaunchRoute::InPlace(target) if target.id == maild_brand::BUNDLED_FRONTEND_ID
        ));
    }

    #[test]
    fn wait_online_backoff_is_fast_and_bounded() {
        assert_eq!(wait_online_backoff(0), Duration::from_millis(5));
        assert_eq!(wait_online_backoff(1), Duration::from_millis(10));
        assert_eq!(wait_online_backoff(2), Duration::from_millis(15));
        assert_eq!(wait_online_backoff(50), Duration::from_millis(15));
    }
}
