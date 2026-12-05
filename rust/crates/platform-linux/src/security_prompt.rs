// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Who owns the window input would reach, for
//! `cua_driver_core::security_prompt` on Linux.
//!
//! A prompt is any window of a process in
//! [`security_prompt::LINUX_PROMPT_OWNERS`]: polkit authentication agents,
//! the GCR prompter, pinentry and the KDE wallet daemon. The process is
//! identified from `/proc` (executable, `argv[0]` and kernel name), and its
//! windows from the session's window list (X11 client list or the Wayland
//! compositor's), which carries each window's pid and frame.
//!
//! Each input route is checked before its first effect (cursor glide,
//! activation, accessibility action or event):
//!
//! - A call addressed to a pid is refused when that pid owns prompts
//!   ([`guard_target`]). Because foreground delivery reaches whatever is on
//!   top, it is also refused when a prompt window overlaps the target's
//!   windows (pointer input) or holds the keyboard focus (keys).
//! - A screen-absolute (`scope:"desktop"`) pointer call is refused when a
//!   prompt window covers one of its points ([`guard_points`]); a keyboard
//!   call when the focused window is a prompt ([`guard_focused_keys`]). When
//!   the focused window cannot be read (Wayland has no common way to ask), an
//!   on-screen prompt anywhere counts: prompts take the keyboard when they
//!   appear.
//!
//! The call's [`PromptInput`] decision comes from the dispatch boundary
//! (`unrestricted` mode lifts the refusal). Reading the prompt stays allowed.
//!
//! Desktop shells that draw authentication modals inside the compositor
//! process (`gnome-shell`, `.gnome-shell-wrapped`, `cinnamon`) are classified
//! as [`PromptOwner::ConsentAlertsOnly`] (never [`PromptOwner::Always`]). When
//! one is running and `PromptInput != Allow`, a bounded (`<= 250 ms`) AT-SPI2
//! modal check with a short (`50 ms`) probe cache inspects it for an active
//! showing `Dialog` or `Alert` containing a `PasswordText` node or
//! authentication action buttons.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use cua_driver_core::{
    protocol::ToolResult,
    security_prompt::{self, AlertContent, PromptInput, PromptOwner},
};
use serde_json::Value;

/// Maximum wall-clock budget for the in-compositor AT-SPI2 modal probe.
#[cfg(target_os = "linux")]
const SHELL_MODAL_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// Short TTL for per-PID shell compositor modal probe results.
const SHELL_MODAL_PROBE_TTL: Duration = Duration::from_millis(50);

/// Button labels that identify an authentication or consent modal drawn by a
/// Linux shell compositor.
const LINUX_SHELL_AUTH_BUTTON_LABELS: &[&str] = &[
    "Authenticate",
    "Unlock",
    "Allow",
    "Grant Access",
    "Authorize",
];

/// Input refused because it would reach a security prompt.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{owner} is showing a system security prompt there; nothing was sent")]
pub struct PromptProtected {
    pub owner: String,
}

impl PromptProtected {
    pub fn result(&self) -> ToolResult {
        security_prompt::refusal(&self.owner)
    }
}

/// The refusal carried by an error, if that is why it failed.
pub fn tool_result(error: &anyhow::Error) -> Option<ToolResult> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<PromptProtected>())
        .map(PromptProtected::result)
}

/// The names a process is recognized by.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ProcessNames {
    /// File name of `/proc/<pid>/exe`.
    pub exe: Option<String>,
    /// File name of the first `/proc/<pid>/cmdline` argument.
    pub argv0: Option<String>,
    /// `/proc/<pid>/comm`, at most 15 bytes.
    pub comm: Option<String>,
}

impl ProcessNames {
    pub(crate) fn read(pid: u32) -> Self {
        let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .and_then(|path| exe_file_name(&path.to_string_lossy()));
        let argv0 = std::fs::read(format!("/proc/{pid}/cmdline"))
            .ok()
            .and_then(|cmdline| argv0_file_name(&cmdline));
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .ok()
            .map(|comm| comm.trim_end_matches('\n').to_owned())
            .filter(|comm| !comm.is_empty());
        Self { exe, argv0, comm }
    }

    /// Classification and display name for this process.
    pub(crate) fn prompt_owner_kind(&self) -> (PromptOwner, Option<String>) {
        let kind = security_prompt::linux_prompt_owner(
            self.exe.as_deref(),
            self.argv0.as_deref(),
            self.comm.as_deref(),
        );
        let name = if kind == PromptOwner::None {
            None
        } else {
            self.exe
                .clone()
                .or_else(|| self.argv0.clone())
                .or_else(|| self.comm.clone())
        };
        (kind, name)
    }

    /// The owner's name when this process is an unconditional prompt owner
    /// (`PromptOwner::Always`). Shell compositors (`ConsentAlertsOnly`) return
    /// `None` here so an idle compositor is never treated as a prompt.
    pub(crate) fn prompt_owner(&self) -> Option<String> {
        match self.prompt_owner_kind() {
            (PromptOwner::Always, name) => name,
            _ => None,
        }
    }

    /// The owner's name when this process is a shell compositor that may draw
    /// in-compositor authentication modals (`PromptOwner::ConsentAlertsOnly`).
    pub(crate) fn shell_prompt_owner(&self) -> Option<String> {
        match self.prompt_owner_kind() {
            (PromptOwner::ConsentAlertsOnly, name) => name,
            _ => None,
        }
    }
}

/// The file name of an `exe` link target. The kernel appends " (deleted)"
/// when the file was replaced, as by a package upgrade while it runs.
fn exe_file_name(target: &str) -> Option<String> {
    let target = target.strip_suffix(" (deleted)").unwrap_or(target);
    file_name(target)
}

/// The file name of the first NUL-separated argument.
fn argv0_file_name(cmdline: &[u8]) -> Option<String> {
    let first = cmdline.split(|byte| *byte == 0).next()?;
    file_name(&String::from_utf8_lossy(first))
}

fn file_name(path: &str) -> Option<String> {
    let name = path.rsplit('/').next()?;
    (!name.is_empty()).then(|| name.to_owned())
}

/// A top-level window, as the decisions need it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SeenWindow {
    pub id: u64,
    pub pid: Option<u32>,
    pub on_screen: bool,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl SeenWindow {
    fn covers(&self, x: f64, y: f64) -> bool {
        let (left, top) = (f64::from(self.x), f64::from(self.y));
        x >= left
            && x < left + f64::from(self.width)
            && y >= top
            && y < top + f64::from(self.height)
    }

    fn overlaps(&self, other: &SeenWindow) -> bool {
        let (ax, ay) = (i64::from(self.x), i64::from(self.y));
        let (bx, by) = (i64::from(other.x), i64::from(other.y));
        ax < bx + i64::from(other.width)
            && bx < ax + i64::from(self.width)
            && ay < by + i64::from(other.height)
            && by < ay + i64::from(self.height)
    }
}

/// The on-screen prompt windows, with their owner's name.
fn prompt_windows<'w>(
    windows: &'w [SeenWindow],
    owner_of: &mut impl FnMut(u32) -> Option<String>,
) -> Vec<(&'w SeenWindow, String)> {
    windows
        .iter()
        .filter(|window| window.on_screen)
        .filter_map(|window| Some((window, owner_of(window.pid?)?)))
        .collect()
}

/// The owner of a prompt window covering screen point `(x, y)`. Every
/// prompt counts, in any stacking order: a transparent window in front of
/// one must not hide it.
pub(crate) fn prompt_covering(
    windows: &[SeenWindow],
    mut owner_of: impl FnMut(u32) -> Option<String>,
    x: f64,
    y: f64,
) -> Option<String> {
    prompt_windows(windows, &mut owner_of)
        .into_iter()
        .find(|(window, _)| window.covers(x, y))
        .map(|(_, owner)| owner)
}

/// The owner of a prompt that keyboard input would reach. `focused` is the
/// focused window's id, when the session reports one. A focused window that
/// is listed with a pid decides alone; otherwise any on-screen prompt counts.
pub(crate) fn prompt_taking_keys(
    focused: Option<u64>,
    windows: &[SeenWindow],
    mut owner_of: impl FnMut(u32) -> Option<String>,
) -> Option<String> {
    if let Some(pid) = focused
        .and_then(|id| windows.iter().find(|window| window.id == id))
        .and_then(|window| window.pid)
    {
        return owner_of(pid);
    }
    prompt_windows(windows, &mut owner_of)
        .into_iter()
        .next()
        .map(|(_, owner)| owner)
}

/// The owner of a prompt that overlaps one of `pid`'s on-screen windows (or
/// only `window_id`, when the call names it), where foreground pointer input
/// aimed at the target could land on the prompt instead.
pub(crate) fn prompt_over_target(
    pid: u32,
    window_id: Option<u64>,
    windows: &[SeenWindow],
    mut owner_of: impl FnMut(u32) -> Option<String>,
) -> Option<String> {
    let targets: Vec<&SeenWindow> = windows
        .iter()
        .filter(|window| window.on_screen && window.pid == Some(pid))
        .filter(|window| window_id.is_none_or(|id| window.id == id))
        .collect();
    prompt_windows(windows, &mut owner_of)
        .into_iter()
        .find(|(prompt, _)| targets.iter().any(|target| target.overlaps(prompt)))
        .map(|(_, owner)| owner)
}

/// Owner lookups for one decision, each pid read from `/proc` once.
fn cached_owner() -> impl FnMut(u32) -> Option<String> {
    let mut seen: HashMap<u32, Option<String>> = HashMap::new();
    move |pid| {
        seen.entry(pid)
            .or_insert_with(|| ProcessNames::read(pid).prompt_owner())
            .clone()
    }
}

/// The owner of a prompt that input to window `window_id` could reach: the
/// window belongs to a prompt owner, or a prompt overlaps it.
pub(crate) fn prompt_at_window(
    window_id: u64,
    windows: &[SeenWindow],
    mut owner_of: impl FnMut(u32) -> Option<String>,
) -> Option<String> {
    let target = windows.iter().find(|window| window.id == window_id)?;
    if let Some(owner) = target.pid.and_then(&mut owner_of) {
        return Some(owner);
    }
    if !target.on_screen {
        return None;
    }
    prompt_windows(windows, &mut owner_of)
        .into_iter()
        .find(|(prompt, _)| prompt.overlaps(target))
        .map(|(_, owner)| owner)
}

#[cfg(target_os = "linux")]
fn live_windows() -> Vec<SeenWindow> {
    crate::wayland::list_windows_dispatch(None)
        .into_iter()
        .map(|window| SeenWindow {
            id: window.xid,
            pid: window.pid,
            on_screen: window.is_on_screen,
            x: window.x,
            y: window.y,
            width: window.width,
            height: window.height,
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn live_focused() -> Option<u64> {
    if crate::wayland::is_wayland() {
        None
    } else {
        crate::x11::active_window()
    }
}

#[cfg(not(target_os = "linux"))]
fn live_windows() -> Vec<SeenWindow> {
    Vec::new()
}

#[cfg(not(target_os = "linux"))]
fn live_focused() -> Option<u64> {
    None
}

fn linux_shell_auth_labels() -> Vec<String> {
    LINUX_SHELL_AUTH_BUTTON_LABELS
        .iter()
        .map(|label| (*label).to_owned())
        .collect()
}

/// Whether any active showing `Dialog` or `Alert` in a shell compositor is an
/// authentication or consent prompt. An empty slice (idle compositor) returns
/// `false` so idle shells never trigger false positives.
pub(crate) fn shell_modal_is_auth_prompt(dialogs: &[AlertContent]) -> bool {
    if dialogs.is_empty() {
        return false;
    }
    let labels = linux_shell_auth_labels();
    dialogs
        .iter()
        .any(|dialog| security_prompt::is_consent_alert(Some(dialog), &labels))
}

#[derive(Default)]
struct ShellModalCache {
    entries: HashMap<u32, (Instant, bool)>,
}

impl ShellModalCache {
    fn get_fresh(&self, pid: u32, now: Instant) -> Option<bool> {
        let &(recorded_at, active) = self.entries.get(&pid)?;
        (now.saturating_duration_since(recorded_at) < SHELL_MODAL_PROBE_TTL).then_some(active)
    }

    fn insert(&mut self, pid: u32, now: Instant, active: bool) {
        self.entries
            .retain(|_, (ts, _)| now.saturating_duration_since(*ts) < SHELL_MODAL_PROBE_TTL * 4);
        self.entries.insert(pid, (now, active));
    }
}

static SHELL_MODAL_CACHE: LazyLock<Mutex<ShellModalCache>> =
    LazyLock::new(|| Mutex::new(ShellModalCache::default()));

fn probe_shell_modal_cached(
    cache: &Mutex<ShellModalCache>,
    pid: u32,
    now: Instant,
    probe: impl FnOnce(u32) -> bool,
) -> bool {
    if let Some(cached) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_fresh(pid, now)
    {
        return cached;
    }
    let active = probe(pid);
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(pid, now, active);
    active
}

#[cfg(target_os = "linux")]
mod shell_atspi {
    use super::{shell_modal_is_auth_prompt, SHELL_MODAL_PROBE_TIMEOUT};
    use atspi::proxy::accessible::AccessibleProxy;
    use atspi_connection::AccessibilityConnection;
    use cua_driver_core::security_prompt::AlertContent;
    use std::sync::OnceLock;

    const SHELL_MODAL_MAX_NODES: usize = 200;
    const SHELL_MODAL_MAX_DEPTH: usize = 6;

    fn runtime() -> &'static tokio::runtime::Runtime {
        static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
        RT.get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("build shell modal probe runtime")
        })
    }

    static CONN: tokio::sync::OnceCell<AccessibilityConnection> =
        tokio::sync::OnceCell::const_new();

    async fn connect() -> Option<&'static AccessibilityConnection> {
        CONN.get_or_try_init(|| async {
            if let Some(address) = std::env::var("AT_SPI_BUS_ADDRESS")
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
            {
                if let Ok(parsed) = address.parse() {
                    if let Ok(conn) = AccessibilityConnection::from_address(parsed).await {
                        return Ok(conn);
                    }
                }
            }
            AccessibilityConnection::new().await
        })
        .await
        .ok()
    }

    async fn build_proxy<'a>(
        conn: &'a AccessibilityConnection,
        oref: &atspi::ObjectRefOwned,
    ) -> Option<AccessibleProxy<'a>> {
        let name = oref.name_as_str()?.to_owned();
        let path = oref.path_as_str().to_owned();
        AccessibleProxy::builder(conn.connection())
            .cache_properties(atspi::zbus::proxy::CacheProperties::No)
            .destination(name)
            .ok()?
            .path(path)
            .ok()?
            .build()
            .await
            .ok()
    }

    async fn inspect_modal_subtree(
        conn: &AccessibilityConnection,
        root: AccessibleProxy<'_>,
        root_active_or_modal: bool,
        remaining_budget: &mut usize,
    ) -> Option<AlertContent> {
        let mut alert = AlertContent::default();
        let mut is_active = root_active_or_modal;
        let mut stack: Vec<(AccessibleProxy<'_>, usize)> = vec![(root, 0)];
        while let Some((node, depth)) = stack.pop() {
            if *remaining_budget == 0 {
                break;
            }
            *remaining_budget -= 1;
            if depth > 0 {
                if let Ok(role) = node.get_role().await {
                    match role {
                        atspi::Role::PasswordText => {
                            alert.has_secure_field = true;
                        }
                        atspi::Role::Button | atspi::Role::ToggleButton => {
                            let label = node.name().await.unwrap_or_default();
                            alert.button_titles.push(label);
                        }
                        _ => {}
                    }
                }
                if !is_active {
                    if let Ok(state) = node.get_state().await {
                        if state.contains(atspi::State::Focused)
                            || state.contains(atspi::State::Active)
                        {
                            is_active = true;
                        }
                    }
                }
            }
            if depth >= SHELL_MODAL_MAX_DEPTH {
                continue;
            }
            if let Ok(children) = node.get_children().await {
                for child in children.into_iter().rev() {
                    if let Some(proxy) = build_proxy(conn, &child).await {
                        stack.push((proxy, depth + 1));
                    }
                }
            }
        }
        is_active.then_some(alert)
    }

    async fn probe_pid_async(pid: u32) -> bool {
        let Some(conn) = connect().await else {
            return false;
        };
        let Ok(root) = conn.root_accessible_on_registry().await else {
            return false;
        };
        let Ok(dbus) = atspi::zbus::fdo::DBusProxy::new(conn.connection()).await else {
            return false;
        };
        let Ok(apps) = root.get_children().await else {
            return false;
        };

        let mut dialogs = Vec::new();
        let mut budget = SHELL_MODAL_MAX_NODES;
        for app_ref in apps {
            if budget == 0 {
                break;
            }
            let Some(bus_name) = app_ref.name_as_str() else {
                continue;
            };
            let Ok(bus) = atspi::zbus::names::BusName::try_from(bus_name.to_owned()) else {
                continue;
            };
            if dbus.get_connection_unix_process_id(bus).await.ok() != Some(pid) {
                continue;
            }
            let Some(app) = build_proxy(conn, &app_ref).await else {
                continue;
            };
            let Ok(top_levels) = app.get_children().await else {
                continue;
            };
            let mut queue: Vec<(AccessibleProxy<'_>, usize)> = Vec::new();
            for child in top_levels.into_iter().rev() {
                if let Some(proxy) = build_proxy(conn, &child).await {
                    queue.push((proxy, 1));
                }
            }
            while let Some((node, depth)) = queue.pop() {
                if budget == 0 {
                    break;
                }
                budget -= 1;
                let role = match node.get_role().await {
                    Ok(role) => role,
                    Err(_) => continue,
                };
                let state = match node.get_state().await {
                    Ok(state) => state,
                    Err(_) => continue,
                };
                if !state.contains(atspi::State::Showing) {
                    continue;
                }
                if matches!(role, atspi::Role::Dialog | atspi::Role::Alert) {
                    let active_or_modal = state.contains(atspi::State::Active)
                        || state.contains(atspi::State::Modal);
                    if let Some(alert) =
                        inspect_modal_subtree(conn, node, active_or_modal, &mut budget).await
                    {
                        dialogs.push(alert);
                        if shell_modal_is_auth_prompt(&dialogs) {
                            return true;
                        }
                    }
                    continue;
                }
                if depth < 3 {
                    if let Ok(children) = node.get_children().await {
                        for child in children.into_iter().rev() {
                            if let Some(proxy) = build_proxy(conn, &child).await {
                                queue.push((proxy, depth + 1));
                            }
                        }
                    }
                }
            }
        }
        shell_modal_is_auth_prompt(&dialogs)
    }

    pub(super) fn probe_shell_auth_modal(pid: u32) -> bool {
        runtime()
            .block_on(async {
                tokio::time::timeout(SHELL_MODAL_PROBE_TIMEOUT, probe_pid_async(pid))
                    .await
                    .unwrap_or(false)
            })
    }
}

#[cfg(target_os = "linux")]
fn live_probe_shell_auth_modal(pid: u32) -> bool {
    shell_atspi::probe_shell_auth_modal(pid)
}

#[cfg(not(target_os = "linux"))]
fn live_probe_shell_auth_modal(_pid: u32) -> bool {
    false
}

#[cfg(target_os = "linux")]
fn live_shell_compositors() -> Vec<(u32, String)> {
    let mut compositors = Vec::new();
    for proc in crate::proc_fs::list_processes() {
        let names = ProcessNames::read(proc.pid);
        if let Some(owner) = names.shell_prompt_owner() {
            compositors.push((proc.pid, owner));
        }
    }
    compositors
}

#[cfg(not(target_os = "linux"))]
fn live_shell_compositors() -> Vec<(u32, String)> {
    Vec::new()
}

fn shell_compositor_has_active_auth_modal(pid: u32) -> bool {
    #[cfg(test)]
    if let Some(active) = fixture::shell_modal_active_for_pid(pid) {
        return active;
    }
    probe_shell_modal_cached(
        &SHELL_MODAL_CACHE,
        pid,
        Instant::now(),
        live_probe_shell_auth_modal,
    )
}

fn active_shell_auth_modal_from(
    compositors: impl IntoIterator<Item = (u32, String)>,
    mut has_modal: impl FnMut(u32) -> bool,
) -> Option<String> {
    let mut seen = HashSet::new();
    for (pid, owner) in compositors {
        if seen.insert(pid) && has_modal(pid) {
            return Some(owner);
        }
    }
    None
}

fn active_shell_auth_modal(windows: &[SeenWindow]) -> Option<String> {
    #[cfg(test)]
    if let Some(shell) = fixture::shell_modal() {
        return shell.active_owner();
    }
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    for window in windows {
        let Some(pid) = window.pid else {
            continue;
        };
        if !seen.insert(pid) {
            continue;
        }
        if let Some(owner) = ProcessNames::read(pid).shell_prompt_owner() {
            candidates.push((pid, owner));
        }
    }
    for (pid, owner) in live_shell_compositors() {
        if seen.insert(pid) {
            candidates.push((pid, owner));
        }
    }
    active_shell_auth_modal_from(candidates, shell_compositor_has_active_auth_modal)
}

/// Whether any OS security or consent prompt (either a dedicated prompt-owner
/// window or an active in-compositor shell authentication modal) is currently
/// on screen.
pub fn security_prompt_on_screen() -> bool {
    #[cfg(test)]
    if fixture::shown().is_some() {
        return true;
    }
    #[cfg(test)]
    if let Some(shell) = fixture::shell_modal() {
        return shell.active_owner().is_some();
    }
    let windows = live_windows();
    let mut owner_of = cached_owner();
    if !prompt_windows(&windows, &mut owner_of).is_empty() {
        return true;
    }
    active_shell_auth_modal(&windows).is_some()
}

/// Refuse input addressed to `pid` when `pid` draws prompts.
pub fn refuse_pid(input: PromptInput, pid: u32) -> Result<(), PromptProtected> {
    if input == PromptInput::Allow {
        return Ok(());
    }
    #[cfg(test)]
    if let Some(shell) = fixture::shell_modal() {
        if shell.pid == pid {
            return match shell.active_owner() {
                Some(owner) => Err(PromptProtected { owner }),
                None => Ok(()),
            };
        }
    }
    match ProcessNames::read(pid).prompt_owner_kind() {
        (PromptOwner::Always, Some(owner)) => Err(PromptProtected { owner }),
        (PromptOwner::ConsentAlertsOnly, Some(owner)) => {
            if shell_compositor_has_active_auth_modal(pid) {
                Err(PromptProtected { owner })
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    }
}

/// Refuse screen-absolute pointer input at any of `points` that a prompt
/// window covers, or while an in-compositor shell auth modal is active.
pub fn refuse_points(input: PromptInput, points: &[(f64, f64)]) -> Result<(), PromptProtected> {
    if input == PromptInput::Allow || points.is_empty() {
        return Ok(());
    }
    let windows = live_windows();
    if let Some(owner) = active_shell_auth_modal(&windows) {
        return Err(PromptProtected { owner });
    }
    let mut owner_of = cached_owner();
    for &(x, y) in points {
        if let Some(owner) = prompt_covering(&windows, &mut owner_of, x, y) {
            return Err(PromptProtected { owner });
        }
    }
    Ok(())
}

/// Refuse keyboard input that the focused window would receive when that
/// window is a prompt, or while an in-compositor shell auth modal is active.
pub fn refuse_focused_keys(input: PromptInput) -> Result<(), PromptProtected> {
    if input == PromptInput::Allow {
        return Ok(());
    }
    let windows = live_windows();
    if let Some(owner) = active_shell_auth_modal(&windows) {
        return Err(PromptProtected { owner });
    }
    match prompt_taking_keys(live_focused(), &windows, cached_owner()) {
        Some(owner) => Err(PromptProtected { owner }),
        None => Ok(()),
    }
}

/// Refuse input addressed to `pid` (and `window_id`, when named): the pid
/// draws prompts, an in-compositor shell auth modal is active, or a prompt
/// would take the input instead: the keyboard focus for `keys`, a window over
/// the target for pointer input.
pub fn refuse_target(
    input: PromptInput,
    pid: u32,
    window_id: Option<u64>,
    keys: bool,
) -> Result<(), PromptProtected> {
    refuse_pid(input, pid)?;
    if input == PromptInput::Allow {
        return Ok(());
    }
    if keys {
        return refuse_focused_keys(input);
    }
    let windows = live_windows();
    if let Some(owner) = active_shell_auth_modal(&windows) {
        return Err(PromptProtected { owner });
    }
    match prompt_over_target(pid, window_id, &windows, cached_owner()) {
        Some(owner) => Err(PromptProtected { owner }),
        None => Ok(()),
    }
}

/// What a tool asks the guard to check.
#[derive(Debug, Clone)]
enum Check {
    Target {
        pid: u32,
        window_id: Option<u64>,
        keys: bool,
    },
    Points(Vec<(f64, f64)>),
    FocusedKeys,
    Window(u64),
}

impl Check {
    #[cfg(test)]
    fn shown_refusal(&self, shown: fixture::PromptShown) -> Option<PromptProtected> {
        let refused = match self {
            Check::Target { pid, .. } => shown.owned_by(*pid) || shown.is_full_screen(),
            Check::Points(points) => points.iter().any(|&(x, y)| shown.covers(x, y)),
            Check::FocusedKeys => true,
            Check::Window(_) => shown.is_full_screen(),
        };
        refused.then(|| shown.refusal())
    }

    fn run(self, input: PromptInput) -> Result<(), PromptProtected> {
        match self {
            Check::Target {
                pid,
                window_id,
                keys,
            } => refuse_target(input, pid, window_id, keys),
            Check::Points(points) => refuse_points(input, &points),
            Check::FocusedKeys => refuse_focused_keys(input),
            Check::Window(window_id) => {
                let windows = live_windows();
                if let Some(owner) = active_shell_auth_modal(&windows) {
                    return Err(PromptProtected { owner });
                }
                match prompt_at_window(window_id, &windows, cached_owner()) {
                    Some(owner) => Err(PromptProtected { owner }),
                    None => Ok(()),
                }
            }
        }
    }
}

async fn guard(args: &Value, check: Check) -> Result<(), ToolResult> {
    let input = PromptInput::from_args(args);
    if input == PromptInput::Allow {
        return Ok(());
    }
    #[cfg(test)]
    if let Some(shown) = fixture::shown() {
        return match check.shown_refusal(shown) {
            Some(refusal) => Err(refusal.result()),
            None => Ok(()),
        };
    }
    #[cfg(test)]
    if let Some(shell) = fixture::shell_modal() {
        return match shell.active_owner() {
            Some(owner) => Err(PromptProtected { owner }.result()),
            None => Ok(()),
        };
    }
    match tokio::task::spawn_blocking(move || check.run(input)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(refusal)) => Err(refusal.result()),
        // The check itself panicked: nothing is known about the target, so
        // nothing is sent.
        Err(error) => Err(ToolResult::error(format!(
            "security prompt check failed ({error}); nothing was sent"
        ))),
    }
}

/// Tool-level guard for a call addressed to `pid`; see [`refuse_target`].
pub(crate) async fn guard_target(
    args: &Value,
    pid: u32,
    window_id: Option<u64>,
    keys: bool,
) -> Result<(), ToolResult> {
    guard(
        args,
        Check::Target {
            pid,
            window_id,
            keys,
        },
    )
    .await
}

/// Tool-level guard for screen-absolute pointer input at `points`.
pub(crate) async fn guard_points(args: &Value, points: Vec<(f64, f64)>) -> Result<(), ToolResult> {
    guard(args, Check::Points(points)).await
}

/// Tool-level guard for keyboard input to the focused window.
pub(crate) async fn guard_focused_keys(args: &Value) -> Result<(), ToolResult> {
    guard(args, Check::FocusedKeys).await
}

/// Tool-level guard for pointer input to window `window_id` when the call
/// names no pid; see [`prompt_at_window`].
pub(crate) async fn guard_window(args: &Value, window_id: u64) -> Result<(), ToolResult> {
    guard(args, Check::Window(window_id)).await
}

/// A prompt shown to the guard in tests, on the test's own thread. Tool
/// invocations under `#[tokio::test]` run their guard on that thread.
#[cfg(test)]
pub(crate) mod fixture {
    use super::{shell_modal_is_auth_prompt, PromptProtected};
    use cua_driver_core::security_prompt::AlertContent;
    use std::cell::{Cell, RefCell};

    /// The prompt's screen rectangle `(x, y, width, height)` and its pid.
    #[derive(Clone, Copy)]
    pub(crate) struct PromptShown((f64, f64, f64, f64), u32);

    /// Simulated in-compositor shell state for unit tests.
    #[derive(Clone)]
    pub(crate) struct ShellModalState {
        pub(crate) pid: u32,
        pub(crate) owner: String,
        pub(crate) dialogs: Vec<AlertContent>,
    }

    impl ShellModalState {
        pub(super) fn active_owner(&self) -> Option<String> {
            shell_modal_is_auth_prompt(&self.dialogs).then(|| self.owner.clone())
        }
    }

    /// The pid the fixture's prompt belongs to: a value no real process has.
    pub(crate) const PROMPT_PID: u32 = u32::MAX;

    thread_local! {
        static SHOWN: Cell<Option<PromptShown>> = const { Cell::new(None) };
        static SHELL_MODAL: RefCell<Option<ShellModalState>> = const { RefCell::new(None) };
    }

    impl PromptShown {
        /// A prompt covering the whole screen and holding the focus.
        pub(crate) fn start() -> Guard {
            Self::over((f64::MIN / 2.0, f64::MIN / 2.0, f64::MAX, f64::MAX))
        }

        pub(crate) fn over(rect: (f64, f64, f64, f64)) -> Guard {
            SHOWN.with(|shown| shown.set(Some(Self(rect, PROMPT_PID))));
            Guard
        }

        pub(super) fn owned_by(self, pid: u32) -> bool {
            self.1 == pid
        }

        pub(super) fn is_full_screen(self) -> bool {
            self.0 .2 == f64::MAX
        }

        pub(super) fn covers(self, x: f64, y: f64) -> bool {
            let (left, top, width, height) = self.0;
            x >= left && x < left + width && y >= top && y < top + height
        }

        pub(super) fn refusal(self) -> PromptProtected {
            PromptProtected {
                owner: "polkit-gnome-authentication-agent-1".to_owned(),
            }
        }
    }

    pub(crate) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            SHOWN.with(|shown| shown.set(None));
        }
    }

    pub(crate) struct ShellModalGuard;

    impl Drop for ShellModalGuard {
        fn drop(&mut self) {
            SHELL_MODAL.with(|state| *state.borrow_mut() = None);
        }
    }

    pub(crate) fn set_shell_modal(
        pid: u32,
        owner: &str,
        dialogs: Vec<AlertContent>,
    ) -> ShellModalGuard {
        SHELL_MODAL.with(|state| {
            *state.borrow_mut() = Some(ShellModalState {
                pid,
                owner: owner.to_owned(),
                dialogs,
            });
        });
        ShellModalGuard
    }

    pub(super) fn shown() -> Option<PromptShown> {
        SHOWN.with(Cell::get)
    }

    pub(super) fn shell_modal() -> Option<ShellModalState> {
        SHELL_MODAL.with(|state| state.borrow().clone())
    }

    pub(super) fn shell_modal_active_for_pid(pid: u32) -> Option<bool> {
        SHELL_MODAL.with(|state| {
            state
                .borrow()
                .as_ref()
                .filter(|shell| shell.pid == pid)
                .map(|shell| shell.active_owner().is_some())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::security_prompt::{ALLOW_ARG, SECURITY_PROMPT_PROTECTED};
    use serde_json::json;

    const AGENT: u32 = 700;
    const APP: u32 = 800;

    fn window(id: u64, pid: Option<u32>, rect: (i32, i32, u32, u32)) -> SeenWindow {
        SeenWindow {
            id,
            pid,
            on_screen: true,
            x: rect.0,
            y: rect.1,
            width: rect.2,
            height: rect.3,
        }
    }

    fn owner_of(pid: u32) -> Option<String> {
        (pid == AGENT).then(|| "hyprpolkitagent".to_owned())
    }

    fn desktop() -> Vec<SeenWindow> {
        vec![
            window(1, Some(APP), (0, 0, 800, 600)),
            window(2, Some(AGENT), (300, 200, 400, 200)),
            window(3, Some(APP), (1000, 0, 400, 400)),
        ]
    }

    #[test]
    fn a_point_on_a_prompt_window_is_refused_in_any_stacking_order() {
        let mut windows = desktop();
        assert_eq!(
            prompt_covering(&windows, owner_of, 350.0, 250.0).as_deref(),
            Some("hyprpolkitagent")
        );
        windows.reverse();
        assert!(prompt_covering(&windows, owner_of, 350.0, 250.0).is_some());
        assert_eq!(prompt_covering(&windows, owner_of, 100.0, 100.0), None);
        // The right and bottom edges are outside the frame.
        assert_eq!(prompt_covering(&windows, owner_of, 700.0, 250.0), None);
        assert_eq!(prompt_covering(&windows, owner_of, 350.0, 400.0), None);
    }

    #[test]
    fn hidden_and_unattributed_windows_are_not_prompts() {
        let mut windows = desktop();
        windows[1].on_screen = false;
        assert_eq!(prompt_covering(&windows, owner_of, 350.0, 250.0), None);
        windows[1].on_screen = true;
        windows[1].pid = None;
        assert_eq!(prompt_covering(&windows, owner_of, 350.0, 250.0), None);
    }

    #[test]
    fn keys_are_refused_when_the_focused_window_is_a_prompt() {
        let windows = desktop();
        assert!(prompt_taking_keys(Some(2), &windows, owner_of).is_some());
        assert_eq!(prompt_taking_keys(Some(1), &windows, owner_of), None);
    }

    #[test]
    fn with_the_focus_unknown_any_on_screen_prompt_takes_the_keys() {
        let mut windows = desktop();
        assert!(prompt_taking_keys(None, &windows, owner_of).is_some());
        // A focused window missing from the list, or listed without a pid,
        // decides nothing.
        assert!(prompt_taking_keys(Some(99), &windows, owner_of).is_some());
        windows[0].pid = None;
        assert!(prompt_taking_keys(Some(1), &windows, owner_of).is_some());
        windows[1].on_screen = false;
        assert_eq!(prompt_taking_keys(None, &windows, owner_of), None);
    }

    #[test]
    fn pointer_input_to_a_window_under_a_prompt_is_refused() {
        let windows = desktop();
        assert!(prompt_over_target(APP, None, &windows, owner_of).is_some());
        assert!(prompt_over_target(APP, Some(1), &windows, owner_of).is_some());
        assert_eq!(prompt_over_target(APP, Some(3), &windows, owner_of), None);
        assert_eq!(prompt_over_target(12345, None, &windows, owner_of), None);
    }

    #[test]
    fn a_named_window_is_refused_when_it_is_or_lies_under_a_prompt() {
        let mut windows = desktop();
        assert!(prompt_at_window(2, &windows, owner_of).is_some());
        assert!(prompt_at_window(1, &windows, owner_of).is_some());
        assert_eq!(prompt_at_window(3, &windows, owner_of), None);
        assert_eq!(prompt_at_window(99, &windows, owner_of), None);
        windows[1].on_screen = false;
        assert_eq!(prompt_at_window(1, &windows, owner_of), None);
    }

    #[test]
    fn process_names_come_from_exe_argv0_and_comm() {
        assert_eq!(
            exe_file_name("/usr/libexec/polkit-gnome-authentication-agent-1").as_deref(),
            Some("polkit-gnome-authentication-agent-1")
        );
        assert_eq!(
            exe_file_name("/usr/bin/gcr-prompter (deleted)").as_deref(),
            Some("gcr-prompter")
        );
        assert_eq!(
            argv0_file_name(b"/usr/lib/xfce-polkit\0--flag\0").as_deref(),
            Some("xfce-polkit")
        );
        assert_eq!(argv0_file_name(b"lxpolkit").as_deref(), Some("lxpolkit"));
        assert_eq!(argv0_file_name(b"").as_deref(), None);
        assert_eq!(exe_file_name("/usr/bin/").as_deref(), None);
        let names = ProcessNames {
            exe: None,
            argv0: None,
            comm: Some("polkit-kde-auth".to_owned()),
        };
        assert_eq!(names.prompt_owner().as_deref(), Some("polkit-kde-auth"));
    }

    #[test]
    fn this_test_process_is_not_a_prompt_owner() {
        let names = ProcessNames::read(std::process::id());
        assert!(names.comm.is_some(), "comm is readable for ourselves");
        assert_eq!(names.prompt_owner(), None);
        assert_eq!(refuse_pid(PromptInput::Refuse, std::process::id()), Ok(()));
    }

    #[test]
    fn the_refusal_is_typed_and_says_nothing_was_sent() {
        let refusal = PromptProtected {
            owner: "gcr-prompter".to_owned(),
        };
        let result = refusal.result();
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["status"], "refused");
        assert_eq!(structured["effect_started"], false);
        assert_eq!(structured["refusal"]["code"], SECURITY_PROMPT_PROTECTED);
        assert_eq!(structured["refusal"]["owner"], "gcr-prompter");
        let error = anyhow::Error::new(refusal).context("sending keys");
        assert!(tool_result(&error).is_some());
    }

    #[tokio::test]
    async fn the_guard_refuses_only_without_the_boundary_allowance() {
        let _shown = fixture::PromptShown::start();
        let refused = guard_focused_keys(&json!({})).await.unwrap_err();
        assert_eq!(
            refused.structured_content.unwrap()["refusal"]["code"],
            SECURITY_PROMPT_PROTECTED
        );
        assert!(guard_focused_keys(&json!({ ALLOW_ARG: true }))
            .await
            .is_ok());
        assert!(guard_target(
            &json!({ ALLOW_ARG: true }),
            fixture::PROMPT_PID,
            None,
            false
        )
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn the_guard_checks_each_point_of_a_desktop_gesture() {
        let _shown = fixture::PromptShown::over((100.0, 100.0, 50.0, 50.0));
        assert!(guard_points(&json!({}), vec![(10.0, 10.0)]).await.is_ok());
        assert!(guard_points(&json!({}), vec![(10.0, 10.0), (120.0, 120.0)])
            .await
            .is_err());
        assert!(guard_target(&json!({}), fixture::PROMPT_PID, None, false)
            .await
            .is_err());
    }

    #[test]
    fn shell_compositors_classify_as_consent_alerts_only_not_always() {
        for (exe, comm, expected) in [
            (Some("gnome-shell"), None, "gnome-shell"),
            (Some(".gnome-shell-wrapped"), None, ".gnome-shell-wrapped"),
            (None, Some(".gnome-shell-wr"), ".gnome-shell-wr"),
            (Some("cinnamon"), None, "cinnamon"),
        ] {
            let names = ProcessNames {
                exe: exe.map(str::to_owned),
                argv0: None,
                comm: comm.map(str::to_owned),
            };
            assert_eq!(names.prompt_owner(), None);
            assert_eq!(names.shell_prompt_owner().as_deref(), Some(expected));
        }
    }

    #[test]
    fn shell_modal_probe_cache_respects_50ms_ttl() {
        let cache = Mutex::new(ShellModalCache::default());
        let t0 = Instant::now();
        let mut calls = 0usize;
        assert!(probe_shell_modal_cached(&cache, 42, t0, |_| {
            calls += 1;
            true
        }));
        // Within 50 ms TTL: cached result returned without invoking probe again.
        assert!(probe_shell_modal_cached(
            &cache,
            42,
            t0 + Duration::from_millis(49),
            |_| {
                calls += 1;
                false
            }
        ));
        assert_eq!(calls, 1);
        // At/after 50 ms TTL: probe runs again and refreshes cache.
        assert!(!probe_shell_modal_cached(
            &cache,
            42,
            t0 + Duration::from_millis(50),
            |_| {
                calls += 1;
                false
            }
        ));
        assert_eq!(calls, 2);
    }

    #[test]
    fn idle_shell_and_non_auth_dialogs_have_zero_false_positives() {
        // Idle shell: no dialogs -> not a prompt.
        assert!(!shell_modal_is_auth_prompt(&[]));
        // Non-auth power dialog -> not a prompt.
        assert!(!shell_modal_is_auth_prompt(&[AlertContent {
            has_secure_field: false,
            button_titles: vec!["Cancel".into(), "Power Off".into()],
        }]));
        // Password field modal -> auth prompt regardless of button labels.
        assert!(shell_modal_is_auth_prompt(&[AlertContent {
            has_secure_field: true,
            button_titles: vec!["Cancel".into(), "OK".into()],
        }]));
        // Auth action button modal -> auth prompt.
        assert!(shell_modal_is_auth_prompt(&[AlertContent {
            has_secure_field: false,
            button_titles: vec!["Cancel".into(), "Authenticate".into()],
        }]));
    }

    #[tokio::test]
    async fn idle_shell_compositor_allows_all_guards_and_active_modal_refuses_all_guards() {
        const SHELL_PID: u32 = 9001;

        // 1. Idle gnome-shell: zero false positives across all guards and browser parity.
        {
            let _idle = fixture::set_shell_modal(SHELL_PID, "gnome-shell", vec![]);
            assert!(!security_prompt_on_screen());
            assert_eq!(refuse_pid(PromptInput::Refuse, SHELL_PID), Ok(()));
            assert_eq!(
                refuse_target(PromptInput::Refuse, APP, Some(1), false),
                Ok(())
            );
            assert_eq!(
                refuse_points(PromptInput::Refuse, &[(100.0, 100.0)]),
                Ok(())
            );
            assert_eq!(refuse_focused_keys(PromptInput::Refuse), Ok(()));
            assert!(guard_target(&json!({}), APP, Some(1), false).await.is_ok());
            assert!(guard_points(&json!({}), vec![(100.0, 100.0)]).await.is_ok());
            assert!(guard_focused_keys(&json!({})).await.is_ok());
            assert!(guard_window(&json!({}), 1).await.is_ok());
        }

        // 2. Active gnome-shell polkit modal with PasswordText: refuses all guards with
        // SECURITY_PROMPT_PROTECTED and effect_started: false, and reports prompt on screen.
        {
            let _active = fixture::set_shell_modal(
                SHELL_PID,
                "gnome-shell",
                vec![AlertContent {
                    has_secure_field: true,
                    button_titles: vec!["Cancel".into(), "Authenticate".into()],
                }],
            );
            assert!(security_prompt_on_screen());
            assert_eq!(
                refuse_pid(PromptInput::Refuse, SHELL_PID),
                Err(PromptProtected {
                    owner: "gnome-shell".into()
                })
            );
            assert!(refuse_target(PromptInput::Refuse, APP, Some(1), false).is_err());
            assert!(refuse_points(PromptInput::Refuse, &[(100.0, 100.0)]).is_err());
            assert!(refuse_focused_keys(PromptInput::Refuse).is_err());

            for refused in [
                guard_target(&json!({}), APP, Some(1), false)
                    .await
                    .unwrap_err(),
                guard_target(&json!({}), APP, Some(1), true)
                    .await
                    .unwrap_err(),
                guard_points(&json!({}), vec![(100.0, 100.0)])
                    .await
                    .unwrap_err(),
                guard_focused_keys(&json!({})).await.unwrap_err(),
                guard_window(&json!({}), 1).await.unwrap_err(),
            ] {
                let structured = refused.structured_content.unwrap();
                assert_eq!(structured["status"], "refused");
                assert_eq!(structured["effect_started"], false);
                assert_eq!(structured["refusal"]["code"], SECURITY_PROMPT_PROTECTED);
                assert_eq!(structured["refusal"]["owner"], "gnome-shell");
            }

            // PromptInput::Allow bypasses shell modal refusal.
            assert_eq!(refuse_pid(PromptInput::Allow, SHELL_PID), Ok(()));
            assert!(guard_target(&json!({ ALLOW_ARG: true }), APP, Some(1), false)
                .await
                .is_ok());
            assert!(guard_points(&json!({ ALLOW_ARG: true }), vec![(100.0, 100.0)])
                .await
                .is_ok());
            assert!(guard_focused_keys(&json!({ ALLOW_ARG: true }))
                .await
                .is_ok());
        }
    }
}

/// Each gated tool, through the registry's dispatch boundary, refuses before
/// any effect while a prompt is shown.
#[cfg(all(test, target_os = "linux"))]
mod tool_tests {
    use super::fixture::{PromptShown, PROMPT_PID};
    use cua_driver_core::security_prompt::SECURITY_PROMPT_PROTECTED;
    use serde_json::{json, Value};

    fn refusal_code(result: &ToolResult) -> Option<String> {
        let structured = result.structured_content.as_ref()?;
        assert_eq!(structured["effect_started"], false, "{structured}");
        structured["refusal"]["code"].as_str().map(str::to_owned)
    }

    use cua_driver_core::protocol::ToolResult;

    fn calls() -> Vec<(&'static str, Value)> {
        let target = |extra: Value| {
            let mut args = json!({"pid": PROMPT_PID, "window_id": 1});
            for (key, value) in extra.as_object().unwrap() {
                args[key] = value.clone();
            }
            args
        };
        vec![
            ("click", target(json!({"x": 5, "y": 5}))),
            ("click", json!({"scope": "desktop", "x": 5, "y": 5})),
            ("double_click", target(json!({"x": 5, "y": 5}))),
            ("right_click", target(json!({"x": 5, "y": 5}))),
            (
                "drag",
                target(json!({"from_x": 1, "from_y": 1, "to_x": 9, "to_y": 9})),
            ),
            (
                "drag",
                json!({"scope": "desktop", "from_x": 1, "from_y": 1, "to_x": 9, "to_y": 9}),
            ),
            (
                "scroll",
                target(json!({"direction": "down", "x": 5, "y": 5})),
            ),
            (
                "scroll",
                json!({"scope": "desktop", "direction": "down", "x": 5, "y": 5}),
            ),
            ("mouse_button_down", target(json!({"x": 5, "y": 5}))),
            ("type_text", target(json!({"text": "hunter2"}))),
            ("type_text", json!({"scope": "desktop", "text": "hunter2"})),
            ("type_text_chars", target(json!({"text": "hunter2"}))),
            ("press_key", target(json!({"key": "Return"}))),
            ("press_key", json!({"scope": "desktop", "key": "Return"})),
            ("hotkey", target(json!({"keys": ["ctrl", "a"]}))),
            ("hotkey", json!({"scope": "desktop", "keys": ["ctrl", "a"]})),
            ("set_value", target(json!({"value": "x"}))),
        ]
    }

    #[tokio::test]
    async fn every_gated_tool_refuses_input_aimed_at_a_shown_prompt() {
        let registry = crate::tools::build_registry(false);
        let _shown = PromptShown::start();
        for (tool, args) in calls() {
            let result = registry.invoke(tool, args.clone()).await;
            assert_eq!(
                refusal_code(&result).as_deref(),
                Some(SECURITY_PROMPT_PROTECTED),
                "{tool} {args}: {result:?}"
            );
        }
    }
}
