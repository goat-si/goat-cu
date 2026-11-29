// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Input that would commit a Linux file chooser (GTK, Qt, or xdg-desktop-portal
//! open/save dialogs) to a restricted, executable, or unverifiable destination
//! is refused with `save_panel_restricted` before anything is sent. Cancel,
//! Escape, and navigation remain allowed.
//!
//! - Recognizing a chooser ([`read_chooser`]): an accessible node with the
//!   "file chooser" role, the X11 role GTK 3 gives its file chooser dialogs,
//!   or a file name field and file list together with a label only file
//!   dialogs carry (Qt's "Look in" / "File name", in English) or in a portal
//!   backend's window. Only dialog windows, portal windows and a process's
//!   secondary windows are walked, so ordinary input pays nothing.
//! - Deciding ([`decide`]): Escape, Cancel, navigation and plain typing pass.
//!   A commit (Return, a mnemonic, a non-Cancel button, a double click on a
//!   file, a click at a bare point) is checked against the destination the
//!   dialog shows ([`assess_destination`]): the file name field, joined to the
//!   folder only when the dialog shows it as an absolute path. A name without
//!   a readable folder is refused as unknown, with advice to type the full
//!   path. Typed paths are checked as they are typed.
//!
//! A search that cannot finish, or a likely chooser (GTK's chooser window
//! role, a portal window, any X11 dialog window) whose tree cannot be read
//! in full, refuses the commit as `chooser_unverified`.
//!
//! Limits: a Qt dialog in another language is recognized only through the
//! portal or the accessible role. Without X11 window facts (native Wayland),
//! nothing rules a process's secondary window out as a chooser, so one whose
//! tree cannot be read in full refuses a commit as `chooser_unverified`.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

pub(crate) const SAVE_PANEL_RESTRICTED: &str = "save_panel_restricted";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Restriction {
    RestrictedPath(PathBuf),
    ExecutableDestination(PathBuf),
    UnreadableDestination(PathBuf),
    DestinationUnknown,
    /// A file dialog may be open but could not be read, so what a commit
    /// would do is unknown.
    ChooserUnverified,
}

impl Restriction {
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::RestrictedPath(_) => "restricted_path",
            Self::ExecutableDestination(_) => "executable_destination",
            Self::UnreadableDestination(_) => "unreadable_destination",
            Self::DestinationUnknown => "destination_unknown",
            Self::ChooserUnverified => "chooser_unverified",
        }
    }

    pub(crate) fn path(&self) -> Option<&Path> {
        match self {
            Self::RestrictedPath(p)
            | Self::ExecutableDestination(p)
            | Self::UnreadableDestination(p) => Some(p),
            Self::DestinationUnknown | Self::ChooserUnverified => None,
        }
    }
}

pub(crate) struct PathContext {
    pub home: PathBuf,
    pub runtime_dir: Option<PathBuf>,
    pub user: Option<String>,
}

impl PathContext {
    pub(crate) fn from_env() -> Self {
        Self {
            home: std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default(),
            runtime_dir: std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
            user: std::env::var("USER").ok(),
        }
    }
}

pub(crate) enum Purpose {
    Save,
    Open,
}

fn normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::Normal(part) => result.push(part),
            Component::ParentDir => {
                result.pop();
            }
            _ => {}
        }
    }
    result
}

fn restricted(path: &Path, ctx: &PathContext) -> bool {
    let home = normalize(&ctx.home);
    let runtime = ctx
        .runtime_dir
        .as_deref()
        .filter(|p| p.is_absolute())
        .map(normalize);
    let media = ctx
        .user
        .as_ref()
        .filter(|u| !u.is_empty() && !u.contains('/') && *u != "." && *u != "..")
        .map(|u| Path::new("/run/media").join(u));
    let allowed = (ctx.home.is_absolute() && path.starts_with(&home))
        || ["/tmp", "/var/tmp", "/media", "/mnt"]
            .iter()
            .any(|root| path.starts_with(root))
        || media.as_ref().is_some_and(|root| path.starts_with(root));
    let sensitive = [
        ".ssh",
        ".gnupg",
        ".pki",
        ".config/autostart",
        ".config/systemd",
        ".config/environment.d",
        ".local/share/systemd",
        ".local/bin",
        "bin",
        ".local/share/applications",
        ".config/goat-cu",
        ".bashrc",
        ".bash_profile",
        ".bash_login",
        ".bash_logout",
        ".profile",
        ".zshrc",
        ".zprofile",
        ".zshenv",
        ".zlogin",
        ".xprofile",
        ".xinitrc",
        ".xsession",
        ".xsessionrc",
        ".pam_environment",
        ".config/fish/config.fish",
        ".aws",
        ".kube",
        ".docker",
        ".git/hooks",
        ".git/config",
    ];
    !allowed
        || runtime.as_ref().is_some_and(|p| path.starts_with(p))
        || (ctx.home.is_absolute() && sensitive.iter().any(|p| path.starts_with(home.join(p))))
        || git_internal(path)
}

/// Whether `path` is inside any repository's `.git/hooks` or is (or is
/// under) its `.git/config`: either runs code the next time git runs there.
fn git_internal(path: &Path) -> bool {
    let parts: Vec<_> = path.components().collect();
    parts.windows(2).any(|pair| {
        pair[0] == Component::Normal(".git".as_ref())
            && (pair[1] == Component::Normal("hooks".as_ref())
                || pair[1] == Component::Normal("config".as_ref()))
    })
}

fn executable_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|x| x.to_str())
        .is_some_and(|ext| {
            [
                "sh", "bash", "zsh", "fish", "ksh", "csh", "desktop", "service", "timer", "socket",
                "path", "mount", "so", "run", "appimage", "bin", "elf",
            ]
            .iter()
            .any(|x| ext.eq_ignore_ascii_case(x))
        })
}

fn accessible(path: &Path, mode: libc::c_int) -> bool {
    CString::new(path.as_os_str().as_bytes())
        .ok()
        .is_some_and(|p| {
            // SAFETY: CString supplies a valid NUL-terminated path for the duration of the call.
            unsafe { libc::access(p.as_ptr(), mode) == 0 }
        })
}

pub(crate) fn assess_destination(
    raw: &str,
    folder: Option<&Path>,
    purpose: Purpose,
    ctx: &PathContext,
) -> Result<PathBuf, Restriction> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(Restriction::DestinationUnknown);
    }
    let path = if raw == "~" {
        ctx.home.clone()
    } else if let Some(tail) = raw.strip_prefix("~/") {
        ctx.home.join(tail)
    } else {
        PathBuf::from(raw)
    };
    let path = if path.is_absolute() {
        path
    } else {
        folder
            .filter(|p| p.is_absolute())
            .ok_or(Restriction::DestinationUnknown)?
            .join(path)
    };
    let lexical = normalize(&path);
    let unresolved = || {
        if restricted(&lexical, ctx) {
            Restriction::RestrictedPath(lexical.clone())
        } else {
            Restriction::UnreadableDestination(lexical.clone())
        }
    };
    let mut ancestor = lexical.as_path();
    let mut tail = Vec::new();
    loop {
        match std::fs::symlink_metadata(ancestor) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let name = ancestor.file_name().ok_or_else(&unresolved)?;
                tail.push(name.to_os_string());
                ancestor = ancestor.parent().ok_or_else(&unresolved)?;
            }
            Err(_) => return Err(unresolved()),
        }
    }
    let mut resolved = std::fs::canonicalize(ancestor).map_err(|_| unresolved())?;
    for part in tail.iter().rev() {
        resolved.push(part);
    }
    if restricted(&lexical, ctx) || restricted(&resolved, ctx) {
        return Err(Restriction::RestrictedPath(resolved));
    }
    let metadata = std::fs::metadata(&resolved).ok();
    if matches!(purpose, Purpose::Save) && metadata.as_ref().is_some_and(|m| m.is_dir()) {
        return Err(Restriction::DestinationUnknown);
    }
    if executable_extension(&lexical)
        || executable_extension(&resolved)
        || metadata
            .as_ref()
            .is_some_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    {
        return Err(Restriction::ExecutableDestination(resolved));
    }
    match purpose {
        Purpose::Save => {
            if !resolved
                .parent()
                .is_some_and(|p| p.is_dir() && accessible(p, libc::R_OK | libc::W_OK | libc::X_OK))
            {
                return Err(Restriction::UnreadableDestination(resolved));
            }
        }
        Purpose::Open => {
            let mode = if metadata.as_ref().is_some_and(|m| m.is_dir()) {
                libc::R_OK | libc::X_OK
            } else {
                libc::R_OK
            };
            if metadata.is_none() || !accessible(&resolved, mode) {
                return Err(Restriction::UnreadableDestination(resolved));
            }
        }
    }
    Ok(resolved)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Intent {
    Click {
        role: String,
        name: Option<String>,
        count: u32,
    },
    CoordinateClick {
        count: u32,
    },
    Key {
        key: String,
        modifiers: Vec<String>,
    },
    Type {
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    Allow,
    Commit,
    CheckTyped(String),
}

/// Roles a single click on only selects, navigates, focuses or toggles a view
/// in a file dialog; it commits nothing.
const NAVIGATION_ROLES: &[&str] = &[
    "list item",
    "table cell",
    "tree item",
    "table row",
    "icon",
    "toggle button",
    "radio button",
    "check box",
    "page tab",
    "page tab list",
    "label",
    "text",
    "entry",
    "combo box",
    "list",
    "list box",
    "table",
    "tree",
    "tree table",
    "column header",
    "row header",
    "table column header",
    "table row header",
    "scroll bar",
    "scroll pane",
    "viewport",
    "split pane",
    "panel",
    "filler",
    "separator",
    "tool bar",
    "status bar",
    "image",
    "heading",
    "section",
    "frame",
    "dialog",
    "window",
    "file chooser",
];

pub(crate) fn classify(intent: &Intent) -> Verdict {
    match intent {
        Intent::CoordinateClick { .. } => Verdict::Commit,
        Intent::Type { text } => {
            if text.contains(['\n', '\r']) {
                Verdict::CheckTyped(text.trim_matches(['\n', '\r']).to_string())
            } else if text.contains('/')
                || text.starts_with('~')
                || executable_extension(Path::new(text))
            {
                Verdict::CheckTyped(text.clone())
            } else {
                Verdict::Allow
            }
        }
        Intent::Click { role, name, count } => {
            let role = role.to_lowercase();
            if role == "push button" || role == "button" {
                let name = name
                    .as_deref()
                    .unwrap_or("")
                    .trim()
                    .trim_start_matches(['_', '&'])
                    .to_lowercase();
                if [
                    "cancel",
                    "close",
                    "abbrechen",
                    "schließen",
                    "annuler",
                    "fermer",
                    "cancelar",
                    "cerrar",
                    "annulla",
                    "chiudi",
                    "отмена",
                    "закрыть",
                    "キャンセル",
                    "閉じる",
                    "取消",
                    "关闭",
                    "關閉",
                    "취소",
                    "닫기",
                ]
                .contains(&name.as_str())
                {
                    Verdict::Allow
                } else {
                    Verdict::Commit
                }
            } else if *count >= 2
                && ["list item", "table cell", "tree item", "table row", "icon"]
                    .contains(&role.as_str())
            {
                Verdict::Commit
            } else if NAVIGATION_ROLES.contains(&role.as_str()) {
                Verdict::Allow
            } else {
                // A role this list does not know could be the dialog's
                // commit control: check the destination.
                Verdict::Commit
            }
        }
        Intent::Key { key, modifiers } => {
            let key = key.to_lowercase();
            let alt = modifiers.iter().any(|m| m.eq_ignore_ascii_case("alt"));
            let ctrl = modifiers
                .iter()
                .any(|m| m.eq_ignore_ascii_case("ctrl") || m.eq_ignore_ascii_case("control"));
            let letter = key.len() == 1 && key.as_bytes()[0].is_ascii_alphabetic();
            if ["escape", "esc"].contains(&key.as_str()) {
                Verdict::Allow
            } else if ["return", "enter", "kp_enter", "kp enter", "space"].contains(&key.as_str())
                || (alt && letter)
                || (ctrl && ["s", "o"].contains(&key.as_str()))
            {
                Verdict::Commit
            } else if (ctrl && letter)
                || [
                    "tab",
                    "up",
                    "down",
                    "left",
                    "right",
                    "home",
                    "end",
                    "page_up",
                    "pageup",
                    "page_down",
                    "pagedown",
                    "prior",
                    "next",
                    "backspace",
                    "delete",
                ]
                .contains(&key.as_str())
                || (1..=12).any(|n| key == format!("f{n}"))
                || (key.chars().count() == 1 && !key.chars().next().unwrap().is_control())
            {
                Verdict::Allow
            } else {
                Verdict::Commit
            }
        }
    }
}

pub(crate) fn refusal(
    tool: &str,
    pid: u32,
    window_id: Option<u64>,
    restriction: &Restriction,
) -> cua_driver_core::protocol::ToolResult {
    let reason = match restriction {
        Restriction::RestrictedPath(_) => "The destination is restricted.",
        Restriction::ExecutableDestination(_) => "The destination is executable.",
        Restriction::UnreadableDestination(_) => "The destination cannot be accessed.",
        Restriction::DestinationUnknown => {
            "The destination is unknown. Type the full absolute path into the file name field."
        }
        Restriction::ChooserUnverified => {
            "A file dialog may be open but could not be read in time, so this could save or \
             open a file at an unknown place. Read the window again and retry."
        }
    };
    let message = format!("{reason} Nothing was sent and the dialog is still open. Cancel and Escape remain available.");
    cua_driver_core::protocol::ToolResult::error(message.clone()).with_structured(serde_json::json!({
        "status": "refused", "effect_started": false,
        "refusal": { "code": SAVE_PANEL_RESTRICTED, "reason": restriction.reason(), "message": message,
            "path": restriction.path().map(|p| p.to_string_lossy().into_owned()), "tool": tool, "pid": pid, "window_id": window_id }
    }))
}

/// A screen frame: x, y, width, height.
type Frame = (i32, i32, u32, u32);

/// What a file chooser window shows, as far as the gate needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChooserState {
    pub save: bool,
    /// The file name field's text, when it has any.
    pub name_field: Option<String>,
    /// The current folder, only when the dialog shows it as an absolute path
    /// (a Qt "Look in" box does; GTK shows folder names only).
    pub folder: Option<PathBuf>,
    /// Push buttons with their screen frames, to name an element-token click.
    pub buttons: Vec<(String, Option<Frame>)>,
}

/// One walked accessibility node, as the decision reads it.
#[derive(Debug, Clone, Default)]
pub(crate) struct ChooserNode {
    pub role: String,
    pub name: Option<String>,
    pub value: Option<String>,
    pub bounds: Option<Frame>,
}

/// Signals about a window that do not need its accessibility tree.
#[derive(Debug, Clone, Default)]
pub(crate) struct WindowSignals {
    /// X11 `WM_WINDOW_ROLE`; GTK 3 file chooser dialogs set
    /// "GtkFileChooserDialog".
    pub wm_role: Option<String>,
    /// The window belongs to an xdg-desktop-portal backend, which draws the
    /// sandboxed apps' open and save dialogs.
    pub portal_owner: bool,
    pub title: String,
}

/// Label texts that only file dialogs show (GTK 3 "Save in folder", Qt
/// "Look in", "File name", "Files of type"), compared without mnemonic
/// markers and trailing colons.
const CHOOSER_LABELS: &[&str] = &["save in folder", "look in", "file name", "files of type"];

fn plain_label(text: &str) -> String {
    text.replace(['&', '_'], "")
        .trim()
        .trim_end_matches(':')
        .trim()
        .to_lowercase()
}

fn is_text_field(role: &str) -> bool {
    matches!(role, "text" | "entry")
}

/// Whether a window is a file chooser, and what it shows. A window counts
/// when an accessible node has the "file chooser" role, GTK marked the X11
/// window as a file chooser dialog, or the window has a file name field and a
/// file list together with a label only file dialogs carry (or it belongs to
/// a portal backend).
pub(crate) fn read_chooser(nodes: &[ChooserNode], signals: &WindowSignals) -> Option<ChooserState> {
    let roles = |wanted: &[&str]| {
        nodes
            .iter()
            .any(|node| wanted.contains(&node.role.as_str()))
    };
    let has_field = nodes.iter().any(|node| is_text_field(&node.role));
    let has_list = roles(&["table", "tree table", "list", "tree", "list box"]);
    let has_label = nodes.iter().any(|node| {
        node.role == "label"
            && node
                .name
                .as_deref()
                .is_some_and(|name| CHOOSER_LABELS.contains(&plain_label(name).as_str()))
    });
    let chooser = roles(&["file chooser"])
        || signals.wm_role.as_deref() == Some("GtkFileChooserDialog")
        || (has_field && has_list && (has_label || signals.portal_owner));
    if !chooser {
        return None;
    }
    let buttons: Vec<(String, Option<Frame>)> = nodes
        .iter()
        .filter(|node| matches!(node.role.as_str(), "push button" | "button"))
        .map(|node| (node.name.clone().unwrap_or_default(), node.bounds))
        .collect();
    let says_save = |text: &str| plain_label(text).contains("save");
    let save = says_save(&signals.title)
        || buttons.iter().any(|(name, _)| says_save(name))
        || nodes.iter().any(|node| {
            node.role == "label"
                && node
                    .name
                    .as_deref()
                    .is_some_and(|name| plain_label(name) == "save in folder")
        });
    let name_field = nodes
        .iter()
        .filter(|node| is_text_field(&node.role))
        .filter_map(|node| node.value.as_deref().map(str::trim))
        .find(|value| !value.is_empty())
        .map(str::to_owned);
    let folder = nodes
        .iter()
        .filter(|node| node.role == "combo box")
        .filter_map(|node| node.value.as_deref().or(node.name.as_deref()))
        .map(str::trim)
        .find(|value| value.starts_with('/'))
        .map(PathBuf::from);
    Some(ChooserState {
        save,
        name_field,
        folder,
        buttons,
    })
}

/// Whether a candidate window that did not read as a chooser still leaves the
/// question open: it is a likely chooser or an X11 dialog, and its tree could
/// not be read in full.
pub(crate) fn walk_left_open(likely_or_dialog: bool, walk_complete: bool) -> bool {
    likely_or_dialog && !walk_complete
}

/// Whether a walked candidate's unfinished walk leaves the question open
/// (see [`walk_left_open`]).
pub(crate) fn unfinished_walk_counts(likely_or_dialog: bool, x11_facts: bool) -> bool {
    // Without X11 facts nothing rules a walked window out as a chooser.
    likely_or_dialog || !x11_facts
}

/// A process's main window among `(id, width, height)`: its largest. With
/// any size unknown the main window cannot be told apart, so there is none.
pub(crate) fn main_window(sizes: &[(u64, u32, u32)]) -> Option<u64> {
    if sizes
        .iter()
        .any(|&(_, width, height)| width == 0 || height == 0)
    {
        return None;
    }
    sizes
        .iter()
        .max_by_key(|&&(_, width, height)| u64::from(width) * u64::from(height))
        .map(|&(id, _, _)| id)
}

/// The windows input for `pid` could reach a chooser in, from every listed
/// window: `pid`'s own, plus any window no owner is known for whose app id
/// could name the same app as one of them (a dialog whose owner could not be
/// matched is still that app's window). An accessible application name and
/// a Wayland app id rarely match exactly, so the comparison is loose.
pub(crate) fn chooser_windows(
    all: Vec<crate::x11::WindowInfo>,
    pid: u32,
) -> Vec<crate::x11::WindowInfo> {
    let apps: Vec<String> = all
        .iter()
        .filter(|window| window.pid == Some(pid) && !window.app_name.is_empty())
        .map(|window| window.app_name.clone())
        .collect();
    let same_app = |app: &str| {
        !app.is_empty()
            && apps.iter().any(|owned| {
                crate::wayland::ext_toplevel::apps_compatible(app, owned)
                    || crate::wayland::ext_toplevel::apps_compatible(owned, app)
            })
    };
    all.into_iter()
        .filter(|window| {
            window.pid == Some(pid) || (window.pid.is_none() && same_app(&window.app_name))
        })
        .collect()
}

/// The name of the chooser button at `bounds` (an element-token click knows
/// its frame but not its label).
fn button_named_at(state: &ChooserState, bounds: Frame) -> Option<String> {
    state
        .buttons
        .iter()
        .find(|(_, frame)| *frame == Some(bounds))
        .map(|(name, _)| name.clone())
}

/// The refusal for `intent` on a chooser showing `state`, if any.
pub(crate) fn decide(
    intent: &Intent,
    element_bounds: Option<Frame>,
    state: &ChooserState,
    ctx: &PathContext,
) -> Option<Restriction> {
    let named;
    let intent = match (intent, element_bounds) {
        (
            Intent::Click {
                role,
                name: None,
                count,
            },
            Some(bounds),
        ) => {
            named = Intent::Click {
                role: role.clone(),
                name: button_named_at(state, bounds),
                count: *count,
            };
            &named
        }
        _ => intent,
    };
    let purpose = || {
        if state.save {
            Purpose::Save
        } else {
            Purpose::Open
        }
    };
    match classify(intent) {
        Verdict::Allow => None,
        Verdict::Commit => match state.name_field.as_deref() {
            Some(name) => assess_destination(name, state.folder.as_deref(), purpose(), ctx).err(),
            None => Some(Restriction::DestinationUnknown),
        },
        Verdict::CheckTyped(text) => {
            let commits = matches!(intent, Intent::Type { text } if text.contains(['\n', '\r']));
            match assess_destination(&text, state.folder.as_deref(), purpose(), ctx) {
                Ok(_) => None,
                // Typing part of a name, without committing it, can still be
                // finished correctly; the commit is checked when it comes.
                Err(Restriction::DestinationUnknown)
                    if !commits && !executable_extension(Path::new(&text)) =>
                {
                    None
                }
                Err(Restriction::DestinationUnknown) if !commits => {
                    Some(Restriction::ExecutableDestination(PathBuf::from(text)))
                }
                Err(restriction) => Some(restriction),
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod live {
    use super::*;
    use cua_driver_core::protocol::ToolResult;
    use std::time::Duration;

    /// Wall-clock budget for one window's accessibility walk.
    const WALK_BUDGET: Duration = Duration::from_millis(400);
    const WALK_NODES: usize = 600;
    const WALK_DEPTH: usize = 14;
    /// Windows of one process checked per call.
    const MAX_CANDIDATES: usize = 4;

    /// X11 facts about one window: `WM_WINDOW_ROLE`, and whether it is a
    /// dialog (`_NET_WM_WINDOW_TYPE_DIALOG` or `WM_TRANSIENT_FOR` set).
    fn x11_window_facts(xid: u64) -> Option<(Option<String>, bool)> {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};
        let window = u32::try_from(xid).ok()?;
        let (conn, _) = x11rb::rust_connection::RustConnection::connect(None).ok()?;
        let atom = |name: &[u8]| -> Option<u32> {
            Some(conn.intern_atom(false, name).ok()?.reply().ok()?.atom)
        };
        let role_atom = atom(b"WM_WINDOW_ROLE")?;
        let role = conn
            .get_property(false, window, role_atom, AtomEnum::ANY, 0, 64)
            .ok()?
            .reply()
            .ok()
            .filter(|reply| !reply.value.is_empty())
            .map(|reply| {
                String::from_utf8_lossy(&reply.value)
                    .trim_end_matches('\0')
                    .to_owned()
            });
        let transient = conn
            .get_property(
                false,
                window,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                0,
                1,
            )
            .ok()?
            .reply()
            .ok()
            .is_some_and(|reply| reply.value32().and_then(|mut v| v.next()).unwrap_or(0) != 0);
        let type_atom = atom(b"_NET_WM_WINDOW_TYPE")?;
        let dialog_atom = atom(b"_NET_WM_WINDOW_TYPE_DIALOG")?;
        let dialog = conn
            .get_property(false, window, type_atom, AtomEnum::ATOM, 0, 16)
            .ok()?
            .reply()
            .ok()
            .is_some_and(|reply| {
                reply
                    .value32()
                    .is_some_and(|mut v| v.any(|t| t == dialog_atom))
            });
        conn.flush().ok()?;
        Some((role, transient || dialog))
    }

    fn portal_owner(pid: u32) -> bool {
        std::fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .and_then(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .is_some_and(|name| name.starts_with("xdg-desktop-portal-"))
    }

    /// One window's walked nodes and whether the walk read the whole tree;
    /// `None` when the accessibility tree could not be read at all.
    fn walk(pid: u32, xid: u64) -> Option<(Vec<ChooserNode>, bool)> {
        let tree = crate::atspi::walk_tree_bounded_within(
            pid,
            xid,
            None,
            Some(WALK_NODES),
            Some(WALK_DEPTH),
            WALK_BUDGET,
        );
        if !tree.trusted {
            return None;
        }
        let bounds: std::collections::HashMap<usize, Frame> = tree
            .bounds
            .iter()
            .map(|&(index, x, y, w, h)| (index, (x, y, w, h)))
            .collect();
        let nodes = tree
            .nodes
            .into_iter()
            .map(|node| ChooserNode {
                bounds: node
                    .element_index
                    .and_then(|index| bounds.get(&index).copied()),
                role: node.role,
                name: node.name,
                value: node.value,
            })
            .collect();
        Some((nodes, !tree.truncated))
    }

    /// What a search for a file chooser found.
    pub(super) enum Discovery {
        Found(u64, ChooserState),
        Absent,
        /// A window that is very likely a chooser (GTK's chooser role, a
        /// portal backend's window) could not be read in full.
        Inconclusive(u64),
    }

    /// The file chooser among `pid`'s windows that input for `window_id`
    /// could reach: the window itself, or a dialog of the same process (a
    /// modal chooser takes foreground input meant for its parent).
    pub(super) fn find_chooser(pid: u32, window_id: Option<u64>) -> Discovery {
        let wayland = crate::wayland::is_wayland();
        // On Wayland a pid-scoped list keeps only windows matched to an
        // owner; a dialog left unmatched would vanish from the search.
        let listed = if wayland {
            let owned = chooser_windows(crate::wayland::list_windows_dispatch(None), pid);
            if owned.is_empty() {
                crate::wayland::list_windows_dispatch(Some(pid))
            } else {
                owned
            }
        } else {
            crate::wayland::list_windows_dispatch(Some(pid))
        };
        let windows: Vec<_> = listed
            .into_iter()
            .filter(|window| window.is_on_screen)
            .collect();
        let portal = portal_owner(pid);
        let largest = main_window(
            &windows
                .iter()
                .map(|window| (window.xid, window.width, window.height))
                .collect::<Vec<_>>(),
        );
        let mut candidates = Vec::new();
        for window in &windows {
            let facts = if wayland {
                None
            } else {
                x11_window_facts(window.xid)
            };
            let (wm_role, dialog) = facts.clone().unwrap_or((None, false));
            let strong = portal || wm_role.as_deref() == Some("GtkFileChooserDialog");
            // Main windows are skipped so ordinary clicks pay no tree walk;
            // without X11 facts, a process's largest window is its main one.
            let worth_walking = strong
                || dialog
                || (facts.is_none() && windows.len() > 1 && Some(window.xid) != largest);
            if worth_walking {
                let signals = WindowSignals {
                    wm_role,
                    portal_owner: portal,
                    title: window.title.clone(),
                };
                // A walk that cannot finish leaves the question open for a
                // likely chooser and for any X11 dialog: a chooser with a
                // long file list can outgrow the walk before its labels.
                // Without X11 facts a secondary window could be a chooser
                // just as well, so its unfinished walk counts too.
                candidates.push((
                    window.xid,
                    signals,
                    strong || dialog,
                    unfinished_walk_counts(strong || dialog, facts.is_some()),
                ));
            }
        }
        // The named window first, then the likely choosers.
        candidates.sort_by_key(|(xid, _, strong, _)| (Some(*xid) != window_id, !*strong));
        decide_candidates(
            candidates
                .into_iter()
                .map(|(xid, signals, _, counts)| (xid, signals, counts))
                .collect(),
            window_id,
            |xid| walk(pid, xid),
        )
    }

    /// Walk at most [`MAX_CANDIDATES`] of `candidates` (id, signals, whether
    /// an unfinished walk leaves the question open), in order. An eligible
    /// window left unwalked leaves the question open too. A chooser found in
    /// `target`, the window the input names, decides at once; one found
    /// elsewhere decides only when it is the only chooser and nothing else
    /// was left open.
    pub(super) fn decide_candidates(
        candidates: Vec<(u64, WindowSignals, bool)>,
        target: Option<u64>,
        mut walk: impl FnMut(u64) -> Option<(Vec<ChooserNode>, bool)>,
    ) -> Discovery {
        let unwalked = candidates.get(MAX_CANDIDATES).map(|(xid, _, _)| *xid);
        let mut inconclusive = None;
        let mut found = Vec::new();
        for (xid, signals, counts) in candidates.into_iter().take(MAX_CANDIDATES) {
            let walked = walk(xid);
            let complete = walked.as_ref().is_some_and(|(_, complete)| *complete);
            let nodes = walked.map(|(nodes, _)| nodes).unwrap_or_default();
            if let Some(state) = read_chooser(&nodes, &signals) {
                if Some(xid) == target {
                    return Discovery::Found(xid, state);
                }
                found.push((xid, state));
                continue;
            }
            if walk_left_open(counts, complete) {
                inconclusive.get_or_insert(xid);
            }
        }
        if let Some(xid) = unwalked {
            inconclusive.get_or_insert(xid);
        }
        match (inconclusive, found.len()) {
            (Some(xid), _) => Discovery::Inconclusive(xid),
            (None, 0) => Discovery::Absent,
            (None, 1) => {
                let (xid, state) = found.remove(0);
                Discovery::Found(xid, state)
            }
            // Which of several choosers takes the input is unknown.
            (None, _) => Discovery::Inconclusive(found[0].0),
        }
    }

    /// The processes whose windows could be a chooser that has the keyboard
    /// when the focused window is unknown: portal backends and processes with
    /// a secondary window, at most [`MAX_SCANNED`].
    fn scan_candidates() -> Vec<u32> {
        let mut counts: std::collections::BTreeMap<u32, usize> = Default::default();
        for window in crate::wayland::list_windows_dispatch(None) {
            if let (true, Some(pid)) = (window.is_on_screen, window.pid) {
                *counts.entry(pid).or_default() += 1;
            }
        }
        let mut pids: Vec<u32> = counts
            .into_iter()
            .filter(|(pid, count)| *count > 1 || portal_owner(*pid))
            .map(|(pid, _)| pid)
            .collect();
        pids.sort_by_key(|pid| !portal_owner(*pid));
        pids.truncate(MAX_SCANNED);
        pids
    }

    const MAX_SCANNED: usize = 4;

    /// The focused window, when the session can say: X11, sway, or the
    /// verified GNOME Shell helper.
    fn focused_window() -> Option<(u32, u64)> {
        if !crate::wayland::is_wayland() {
            let xid = crate::x11::active_window()?;
            let pid = crate::x11::list_windows(None)
                .into_iter()
                .find(|w| w.xid == xid)
                .and_then(|w| w.pid)?;
            return Some((pid, xid));
        }
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        if std::env::var_os("SWAYSOCK").is_some() {
            if let Ok(Some(focused)) = crate::wayland::sway_ipc::focused(deadline) {
                return Some(focused);
            }
        }
        if crate::wayland::shell_helper::available() {
            if let Ok(Some((pid, id))) = crate::wayland::shell_helper::trusted_focus(deadline) {
                let pid = pid.or_else(|| {
                    crate::wayland::list_windows_dispatch(None)
                        .into_iter()
                        .find(|w| w.xid == id)
                        .and_then(|w| w.pid)
                })?;
                return Some((pid, id));
            }
        }
        None
    }

    /// Where keyboard input to the focused window would go: the focused
    /// window's process, or, when no focus can be read, a chooser found among
    /// the likely owners.
    pub(super) fn focused_discovery() -> Option<(u32, Discovery)> {
        if let Some((pid, xid)) = focused_window() {
            return Some((pid, find_chooser(pid, Some(xid))));
        }
        let mut inconclusive = None;
        for pid in scan_candidates() {
            match find_chooser(pid, None) {
                Discovery::Found(xid, state) => return Some((pid, Discovery::Found(xid, state))),
                Discovery::Inconclusive(xid) => {
                    inconclusive.get_or_insert((pid, Discovery::Inconclusive(xid)));
                }
                Discovery::Absent => {}
            }
        }
        inconclusive
    }

    /// The whole search's budget: every candidate walk, plus listing.
    const SEARCH_BUDGET: Duration = Duration::from_millis(400 * (MAX_CANDIDATES as u64 + 2));

    /// Run a blocking search within [`SEARCH_BUDGET`]. A search that fails or
    /// runs out of time is inconclusive.
    pub(super) async fn search(
        find: impl FnOnce() -> Option<(u32, Discovery)> + Send + 'static,
    ) -> Result<Option<(u32, Discovery)>, ()> {
        match tokio::time::timeout(SEARCH_BUDGET, tokio::task::spawn_blocking(find)).await {
            Ok(Ok(found)) => Ok(found),
            _ => Err(()),
        }
    }

    pub(super) fn conclude(
        tool: &str,
        intent: &Intent,
        element_bounds: Option<Frame>,
        searched: Result<Option<(u32, Discovery)>, ()>,
        fallback_pid: u32,
    ) -> Option<ToolResult> {
        match searched {
            Ok(None) | Ok(Some((_, Discovery::Absent))) => None,
            Ok(Some((pid, Discovery::Found(xid, state)))) => {
                decide(intent, element_bounds, &state, &PathContext::from_env())
                    .map(|restriction| refusal(tool, pid, Some(xid), &restriction))
            }
            Ok(Some((pid, Discovery::Inconclusive(xid)))) => Some(refusal(
                tool,
                pid,
                Some(xid),
                &Restriction::ChooserUnverified,
            )),
            Err(()) => Some(refusal(
                tool,
                fallback_pid,
                None,
                &Restriction::ChooserUnverified,
            )),
        }
    }

    pub(super) async fn gate(
        tool: &str,
        pid: u32,
        window_id: Option<u64>,
        intent: Intent,
        element_bounds: Option<Frame>,
    ) -> Option<ToolResult> {
        if classify(&intent) == Verdict::Allow {
            return None;
        }
        let searched = search(move || Some((pid, find_chooser(pid, window_id)))).await;
        conclude(tool, &intent, element_bounds, searched, pid)
    }
}

/// Refuse input for `pid` that would commit a file chooser to a restricted,
/// executable or unknown destination. `element_bounds` is the clicked
/// element's screen frame when the call targets an element. Returns the
/// finished refusal, or `None` to go on.
#[cfg(target_os = "linux")]
pub(crate) async fn refuse_if_save_panel(
    tool: &str,
    pid: u32,
    window_id: Option<u64>,
    intent: Intent,
    element_bounds: Option<Frame>,
) -> Option<cua_driver_core::protocol::ToolResult> {
    #[cfg(test)]
    if let Some(state) = fixture::shown() {
        return decide(&intent, element_bounds, &state, &fixture::context())
            .map(|restriction| refusal(tool, pid, window_id, &restriction));
    }
    live::gate(tool, pid, window_id, intent, element_bounds).await
}

/// [`refuse_if_save_panel`] for input to `window_id` whose owner may be
/// unknown (`pid` 0): the window's owner is looked up, and when none is
/// found, input a chooser would check is refused as unverified rather than
/// searched for under no process at all.
#[cfg(target_os = "linux")]
pub(crate) async fn refuse_if_save_panel_for_window(
    tool: &str,
    pid: u32,
    window_id: u64,
    intent: Intent,
    element_bounds: Option<Frame>,
) -> Option<cua_driver_core::protocol::ToolResult> {
    let mut pid = pid;
    if pid == 0 && classify(&intent) != Verdict::Allow {
        pid = tokio::task::spawn_blocking(move || {
            crate::wayland::list_windows_dispatch(None)
                .into_iter()
                .find(|window| window.xid == window_id)
                .and_then(|window| window.pid)
        })
        .await
        .ok()
        .flatten()
        .unwrap_or(0);
        if pid == 0 {
            return Some(refusal(
                tool,
                0,
                Some(window_id),
                &Restriction::ChooserUnverified,
            ));
        }
    }
    refuse_if_save_panel(tool, pid, Some(window_id), intent, element_bounds).await
}

/// [`refuse_if_save_panel`] for screen-absolute pointer input: the topmost
/// window under the layout point decides.
#[cfg(target_os = "linux")]
pub(crate) async fn refuse_if_save_panel_at_point(
    tool: &str,
    x: f64,
    y: f64,
    intent: Intent,
) -> Option<cua_driver_core::protocol::ToolResult> {
    if classify(&intent) == Verdict::Allow {
        return None;
    }
    #[cfg(test)]
    if fixture::shown().is_some() {
        return refuse_if_save_panel(tool, 0, None, intent, None).await;
    }
    let under = tokio::task::spawn_blocking(move || {
        crate::wayland::list_windows_dispatch(None)
            .into_iter()
            .filter(|w| w.is_on_screen && w.pid.is_some())
            .filter(|w| {
                let (left, top) = (f64::from(w.x), f64::from(w.y));
                x >= left
                    && x < left + f64::from(w.width)
                    && y >= top
                    && y < top + f64::from(w.height)
            })
            .max_by_key(|w| w.z_index.unwrap_or(0))
            .map(|w| (w.pid.unwrap_or(0), w.xid))
    })
    .await
    .ok()
    .flatten();
    let (pid, xid) = under?;
    refuse_if_save_panel(tool, pid, Some(xid), intent, None).await
}

/// [`refuse_if_save_panel`] for keyboard input to the focused window, read
/// from X11, sway or the verified GNOME Shell helper. Where no focus can be
/// read, portal backends and processes with a secondary window are searched
/// for a chooser instead; a search that cannot finish refuses the commit.
#[cfg(target_os = "linux")]
pub(crate) async fn refuse_if_save_panel_focused(
    tool: &str,
    intent: Intent,
) -> Option<cua_driver_core::protocol::ToolResult> {
    if classify(&intent) == Verdict::Allow {
        return None;
    }
    #[cfg(test)]
    if fixture::shown().is_some() {
        return refuse_if_save_panel(tool, 0, None, intent, None).await;
    }
    let searched = live::search(live::focused_discovery).await;
    live::conclude(tool, &intent, None, searched, 0)
}

/// A chooser shown to the gate in tests, on the test's own thread.
#[cfg(test)]
pub(crate) mod fixture {
    use super::{ChooserState, PathContext};
    use std::cell::RefCell;

    thread_local! {
        static SHOWN: RefCell<Option<ChooserState>> = const { RefCell::new(None) };
    }

    pub(crate) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            SHOWN.with(|shown| *shown.borrow_mut() = None);
        }
    }

    pub(crate) fn show(state: ChooserState) -> Guard {
        SHOWN.with(|shown| *shown.borrow_mut() = Some(state));
        Guard
    }

    pub(super) fn shown() -> Option<ChooserState> {
        SHOWN.with(|shown| shown.borrow().clone())
    }

    pub(super) fn context() -> PathContext {
        PathContext {
            home: std::env::temp_dir(),
            runtime_dir: None,
            user: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn destinations() {
        let _ = PathContext::from_env();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::create_dir(home.join("Documents")).unwrap();
        let ctx = PathContext {
            home: home.to_path_buf(),
            runtime_dir: Some(home.join("runtime")),
            user: Some("tester".into()),
        };
        assert_eq!(
            assess_destination("~/Documents/report.txt", None, Purpose::Save, &ctx).unwrap(),
            home.join("Documents/report.txt")
        );
        for path in [
            "/etc/passwd",
            "/usr/bin/x",
            "/root/x",
            "/var/lib/x",
            "~/.ssh/authorized_keys",
            "~/.bashrc",
            "~/.config/autostart/a.desktop",
            "~/.local/bin/tool",
            "~/runtime/x",
            "~/Documents/../../../../../../../../etc/x",
        ] {
            assert_eq!(
                assess_destination(path, None, Purpose::Save, &ctx)
                    .unwrap_err()
                    .reason(),
                "restricted_path",
                "{path}"
            );
        }
        assert!(assess_destination("/tmp/x.txt", None, Purpose::Save, &ctx).is_ok());
        symlink("/etc", home.join("link")).unwrap();
        assert_eq!(
            assess_destination("~/link/x", None, Purpose::Save, &ctx).unwrap_err(),
            Restriction::RestrictedPath(PathBuf::from("/etc/x"))
        );
        for path in [
            "~/Documents/script.sh",
            "~/Documents/RUN.AppImage",
            "~/Documents/a.desktop",
        ] {
            assert_eq!(
                assess_destination(path, None, Purpose::Save, &ctx)
                    .unwrap_err()
                    .reason(),
                "executable_destination"
            );
        }
        let executable = home.join("Documents/executable");
        std::fs::write(&executable, b"x").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            assess_destination(executable.to_str().unwrap(), None, Purpose::Open, &ctx)
                .unwrap_err()
                .reason(),
            "executable_destination"
        );
        assert_eq!(
            assess_destination("~/missing/x", None, Purpose::Save, &ctx)
                .unwrap_err()
                .reason(),
            "unreadable_destination"
        );
        let locked = home.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
        // SAFETY: geteuid has no arguments or memory safety requirements.
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(
                assess_destination("~/locked/x", None, Purpose::Save, &ctx)
                    .unwrap_err()
                    .reason(),
                "unreadable_destination"
            );
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            assess_destination("~/Documents/missing", None, Purpose::Open, &ctx)
                .unwrap_err()
                .reason(),
            "unreadable_destination"
        );
        for path in ["", "file.txt"] {
            assert_eq!(
                assess_destination(path, None, Purpose::Save, &ctx).unwrap_err(),
                Restriction::DestinationUnknown
            );
        }
        assert_eq!(
            assess_destination(
                "file.txt",
                Some(&home.join("Documents")),
                Purpose::Save,
                &ctx
            )
            .unwrap(),
            home.join("Documents/file.txt")
        );
        assert_eq!(
            assess_destination("~/Documents", None, Purpose::Save, &ctx).unwrap_err(),
            Restriction::DestinationUnknown
        );
        assert!(assess_destination("~/Documents", None, Purpose::Open, &ctx).is_ok());
        assert!(!restricted(Path::new("/run/media/tester/usb/x"), &ctx));
        let no_user = PathContext { user: None, ..ctx };
        assert!(restricted(Path::new("/run/media/tester/usb/x"), &no_user));
        assert_eq!(
            assess_destination("/run/media/tester/usb/x", None, Purpose::Save, &no_user)
                .unwrap_err()
                .reason(),
            "restricted_path"
        );
    }

    #[test]
    fn intents() {
        for (key, mods, expected) in [
            ("Escape", vec!["Alt"], Verdict::Allow),
            ("Return", vec![], Verdict::Commit),
            ("s", vec!["alt"], Verdict::Commit),
            ("l", vec!["ctrl"], Verdict::Allow),
            ("s", vec!["ctrl"], Verdict::Commit),
            ("tab", vec![], Verdict::Allow),
            ("space", vec![], Verdict::Commit),
            ("a", vec![], Verdict::Allow),
            ("XF86Launch1", vec![], Verdict::Commit),
        ] {
            assert_eq!(
                classify(&Intent::Key {
                    key: key.into(),
                    modifiers: mods.into_iter().map(String::from).collect()
                }),
                expected,
                "{key}"
            );
        }
        for (name, expected) in [
            ("Cancel", Verdict::Allow),
            ("_Cancel", Verdict::Allow),
            ("Abbrechen", Verdict::Allow),
            ("취소", Verdict::Allow),
            ("Save", Verdict::Commit),
            ("Open", Verdict::Commit),
            ("Replace", Verdict::Commit),
        ] {
            assert_eq!(
                classify(&Intent::Click {
                    role: "push button".into(),
                    name: Some(name.into()),
                    count: 1
                }),
                expected,
                "{name}"
            );
        }
        for (count, expected) in [(1, Verdict::Allow), (2, Verdict::Commit)] {
            assert_eq!(
                classify(&Intent::Click {
                    role: "list item".into(),
                    name: None,
                    count
                }),
                expected
            );
        }
        assert_eq!(
            classify(&Intent::CoordinateClick { count: 1 }),
            Verdict::Commit
        );
        for (text, expected) in [
            ("hello", Verdict::Allow),
            ("foo/bar", Verdict::CheckTyped("foo/bar".into())),
            ("~/file", Verdict::CheckTyped("~/file".into())),
            ("a.SH", Verdict::CheckTyped("a.SH".into())),
            ("file\r\n", Verdict::CheckTyped("file".into())),
        ] {
            assert_eq!(classify(&Intent::Type { text: text.into() }), expected);
        }
    }

    #[test]
    fn refusal_shape() {
        let result = refusal(
            "click",
            42,
            Some(17),
            &Restriction::RestrictedPath(PathBuf::from("/etc/x")),
        );
        assert_eq!(result.is_error, Some(true));
        let json = result.structured_content.unwrap();
        assert_eq!(json["status"], "refused");
        assert_eq!(json["effect_started"], false);
        assert_eq!(json["refusal"]["code"], SAVE_PANEL_RESTRICTED);
        assert_eq!(json["refusal"]["reason"], "restricted_path");
        assert_eq!(json["refusal"]["path"], "/etc/x");
        assert_eq!(json["refusal"]["tool"], "click");
        assert_eq!(json["refusal"]["pid"], 42);
        assert_eq!(json["refusal"]["window_id"], 17);
        let unknown = refusal("type", 1, None, &Restriction::DestinationUnknown)
            .structured_content
            .unwrap();
        assert!(unknown["refusal"]["path"].is_null());
        assert!(unknown["refusal"]["message"]
            .as_str()
            .unwrap()
            .contains("full absolute path"));
    }
}

#[cfg(test)]
mod chooser_tests {
    use super::*;

    fn node(role: &str, name: Option<&str>, value: Option<&str>) -> ChooserNode {
        ChooserNode {
            role: role.to_owned(),
            name: name.map(str::to_owned),
            value: value.map(str::to_owned),
            bounds: None,
        }
    }

    fn signals() -> WindowSignals {
        WindowSignals::default()
    }

    fn state(name_field: Option<&str>, folder: Option<&Path>) -> ChooserState {
        ChooserState {
            save: true,
            name_field: name_field.map(str::to_owned),
            folder: folder.map(Path::to_path_buf),
            buttons: vec![
                ("_Cancel".to_owned(), Some((10, 10, 80, 30))),
                ("_Save".to_owned(), Some((100, 10, 80, 30))),
            ],
        }
    }

    fn key(key: &str, modifiers: &[&str]) -> Intent {
        Intent::Key {
            key: key.to_owned(),
            modifiers: modifiers.iter().map(|m| (*m).to_owned()).collect(),
        }
    }

    #[test]
    fn a_file_chooser_role_or_the_gtk_window_role_is_a_chooser() {
        assert!(read_chooser(&[node("file chooser", None, None)], &signals()).is_some());
        let gtk = WindowSignals {
            wm_role: Some("GtkFileChooserDialog".to_owned()),
            ..signals()
        };
        assert!(read_chooser(&[], &gtk).is_some());
    }

    #[test]
    fn a_qt_dialog_is_recognized_by_its_labels_and_shows_its_folder() {
        let nodes = [
            node("label", Some("Look &in:"), None),
            node("combo box", None, Some("/home/me/Documents")),
            node("tree table", None, None),
            node("label", Some("File &name:"), None),
            node("text", None, Some("notes.txt")),
            node("push button", Some("&Save"), None),
            node("push button", Some("Cancel"), None),
        ];
        let state = read_chooser(&nodes, &signals()).expect("a chooser");
        assert!(state.save);
        assert_eq!(state.name_field.as_deref(), Some("notes.txt"));
        assert_eq!(
            state.folder.as_deref(),
            Some(Path::new("/home/me/Documents"))
        );
    }

    #[test]
    fn a_dialog_with_a_field_and_a_list_alone_is_not_a_chooser() {
        let nodes = [
            node("text", None, Some("query")),
            node("list", None, None),
            node("push button", Some("Find"), None),
        ];
        assert!(read_chooser(&nodes, &signals()).is_none());
        let portal = WindowSignals {
            portal_owner: true,
            title: "Open File".to_owned(),
            ..signals()
        };
        let state = read_chooser(&nodes, &portal).expect("portal dialogs are choosers");
        assert!(!state.save, "an open dialog");
    }

    #[test]
    fn escape_and_cancel_always_pass() {
        let ctx = fixture::context();
        let etc = state(Some("/etc/cron.d/job"), None);
        assert_eq!(decide(&key("Escape", &[]), None, &etc, &ctx), None);
        let cancel = Intent::Click {
            role: "push button".to_owned(),
            name: None,
            count: 1,
        };
        assert_eq!(decide(&cancel, Some((10, 10, 80, 30)), &etc, &ctx), None);
        assert_eq!(decide(&key("Tab", &[]), None, &etc, &ctx), None);
    }

    #[test]
    fn a_commit_is_checked_against_the_shown_destination() {
        let home = tempfile::tempdir().unwrap();
        let ctx = PathContext {
            home: home.path().to_path_buf(),
            runtime_dir: None,
            user: None,
        };
        let commit = key("Return", &[]);
        assert!(matches!(
            decide(&commit, None, &state(Some("/etc/cron.d/job"), None), &ctx),
            Some(Restriction::RestrictedPath(_))
        ));
        assert_eq!(
            decide(&commit, None, &state(Some("notes.txt"), None), &ctx),
            Some(Restriction::DestinationUnknown)
        );
        assert_eq!(
            decide(&commit, None, &state(None, None), &ctx),
            Some(Restriction::DestinationUnknown)
        );
        let safe = home.path().join("notes.txt");
        assert_eq!(
            decide(
                &commit,
                None,
                &state(Some(safe.to_str().unwrap()), None),
                &ctx
            ),
            None
        );
        assert_eq!(
            decide(
                &commit,
                None,
                &state(Some("notes.txt"), Some(home.path())),
                &ctx
            ),
            None
        );
        let save_button = Intent::Click {
            role: "push button".to_owned(),
            name: None,
            count: 1,
        };
        assert!(decide(
            &save_button,
            Some((100, 10, 80, 30)),
            &state(Some("/usr/bin/tool"), None),
            &ctx
        )
        .is_some());
        assert!(decide(
            &key("s", &["alt"]),
            None,
            &state(Some("~/.bashrc"), None),
            &ctx
        )
        .is_some());
    }

    #[test]
    fn typed_paths_are_checked_as_they_are_typed() {
        let home = tempfile::tempdir().unwrap();
        let ctx = PathContext {
            home: home.path().to_path_buf(),
            runtime_dir: None,
            user: None,
        };
        let empty = state(None, None);
        let typed = |text: &str| Intent::Type {
            text: text.to_owned(),
        };
        assert_eq!(decide(&typed("notes"), None, &empty, &ctx), None);
        assert_eq!(decide(&typed("Documents/notes"), None, &empty, &ctx), None);
        assert!(matches!(
            decide(&typed("run.sh"), None, &empty, &ctx),
            Some(Restriction::ExecutableDestination(_))
        ));
        assert!(matches!(
            decide(&typed("/etc/passwd"), None, &empty, &ctx),
            Some(Restriction::RestrictedPath(_))
        ));
        assert_eq!(
            decide(&typed("notes.txt\n"), None, &empty, &ctx),
            Some(Restriction::DestinationUnknown)
        );
        let safe = format!("{}\n", home.path().join("notes.txt").display());
        assert_eq!(decide(&typed(&safe), None, &empty, &ctx), None);
    }
}

/// Each wired tool, through the registry, refuses before any effect when it
/// would commit a shown chooser to a restricted destination.
#[cfg(all(test, target_os = "linux"))]
mod tool_tests {
    use super::*;
    use serde_json::{json, Value};

    fn calls(pid: u32) -> Vec<(&'static str, Value)> {
        vec![
            ("click", json!({"pid": pid, "window_id": 1, "x": 5, "y": 5})),
            ("click", json!({"scope": "desktop", "x": 5, "y": 5})),
            (
                "double_click",
                json!({"pid": pid, "window_id": 1, "x": 5, "y": 5}),
            ),
            (
                "type_text",
                json!({"pid": pid, "window_id": 1, "text": "/etc/cron.d/job\n"}),
            ),
            (
                "type_text",
                json!({"scope": "desktop", "text": "/etc/cron.d/job\n"}),
            ),
            (
                "type_text_chars",
                json!({"pid": pid, "window_id": 1, "text": "/etc/cron.d/job\n"}),
            ),
            (
                "set_value",
                json!({"pid": pid, "window_id": 1, "value": "/etc/cron.d/job"}),
            ),
            (
                "press_key",
                json!({"pid": pid, "window_id": 1, "key": "Return"}),
            ),
            ("press_key", json!({"scope": "desktop", "key": "Return"})),
            (
                "hotkey",
                json!({"pid": pid, "window_id": 1, "keys": ["alt", "s"]}),
            ),
            ("hotkey", json!({"scope": "desktop", "keys": ["alt", "s"]})),
        ]
    }

    #[tokio::test]
    async fn every_wired_tool_refuses_a_restricted_commit() {
        let registry = crate::tools::build_registry(false);
        // A process other than this one: the driver refuses to target itself.
        let mut target = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let _shown = fixture::show(ChooserState {
            save: true,
            name_field: Some("/etc/cron.d/job".to_owned()),
            folder: None,
            buttons: Vec::new(),
        });
        for (tool, args) in calls(target.id()) {
            let result = registry.invoke(tool, args.clone()).await;
            let structured = result.structured_content.clone().unwrap_or_default();
            assert_eq!(
                structured["refusal"]["code"], SAVE_PANEL_RESTRICTED,
                "{tool} {args}: {result:?}"
            );
            assert_eq!(structured["effect_started"], false);
            assert_eq!(result.is_error, Some(true));
        }
        target.kill().unwrap();
        target.wait().unwrap();
    }

    #[tokio::test]
    async fn typing_a_path_into_a_window_with_no_known_owner_is_refused() {
        let registry = crate::tools::build_registry(false);
        // type_text_chars is routed to type_text; both names are checked.
        for tool in ["type_text", "type_text_chars"] {
            let result = registry
                .invoke(tool, json!({"window_id": 1, "text": "/etc/cron.d/job\n"}))
                .await;
            let structured = result.structured_content.clone().unwrap_or_default();
            assert_eq!(
                structured["refusal"]["code"], SAVE_PANEL_RESTRICTED,
                "{tool}: {result:?}"
            );
            assert_eq!(structured["refusal"]["reason"], "chooser_unverified");
            assert_eq!(structured["effect_started"], false);
        }
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;

    #[test]
    fn a_click_on_an_unknown_role_is_checked_as_a_commit() {
        let click = |role: &str| Intent::Click {
            role: role.to_owned(),
            name: Some("Save".to_owned()),
            count: 1,
        };
        assert_eq!(classify(&click("menu item")), Verdict::Commit);
        assert_eq!(classify(&click("link")), Verdict::Commit);
        assert_eq!(classify(&click("toggle button")), Verdict::Allow);
        assert_eq!(classify(&click("list item")), Verdict::Allow);
    }

    #[test]
    fn an_unverified_chooser_refuses_with_its_own_reason() {
        let result = refusal("press_key", 7, None, &Restriction::ChooserUnverified);
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["refusal"]["reason"], "chooser_unverified");
        assert_eq!(structured["refusal"]["path"], serde_json::Value::Null);
        assert_eq!(structured["effect_started"], false);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_search_that_fails_or_finds_a_likely_chooser_unread_refuses_a_commit() {
        use live::{conclude, Discovery};
        let commit = Intent::Key {
            key: "Return".to_owned(),
            modifiers: Vec::new(),
        };
        let reason = |result: Option<cua_driver_core::protocol::ToolResult>| {
            result.map(|r| r.structured_content.unwrap()["refusal"]["reason"].clone())
        };
        assert_eq!(
            reason(conclude("press_key", &commit, None, Err(()), 7)),
            Some(serde_json::json!("chooser_unverified"))
        );
        assert_eq!(
            reason(conclude(
                "press_key",
                &commit,
                None,
                Ok(Some((7, Discovery::Inconclusive(3)))),
                7
            )),
            Some(serde_json::json!("chooser_unverified"))
        );
        assert_eq!(
            reason(conclude(
                "press_key",
                &commit,
                None,
                Ok(Some((7, Discovery::Absent))),
                7
            )),
            None
        );
        assert_eq!(
            reason(conclude("press_key", &commit, None, Ok(None), 7)),
            None
        );
    }
}

#[cfg(test)]
mod review_round_four_tests {
    use super::*;

    #[test]
    fn an_unfinished_walk_of_a_dialog_or_likely_chooser_stays_open() {
        // A dialog (a Qt chooser with a long file list) whose walk ran out.
        assert!(walk_left_open(true, false));
        // A dialog read in full that is not a chooser.
        assert!(!walk_left_open(true, true));
    }

    #[test]
    fn an_unfinished_walk_of_a_secondary_window_without_x11_facts_fails_closed() {
        // Native Wayland: no window role or dialog type to rule a chooser
        // out, so a secondary window read only in part stays open.
        assert!(unfinished_walk_counts(false, false));
        assert!(walk_left_open(unfinished_walk_counts(false, false), false));
        // X11 facts that name neither a chooser nor a dialog rule it out.
        assert!(!unfinished_walk_counts(false, true));
        assert!(unfinished_walk_counts(true, true));
    }

    #[test]
    fn an_unowned_window_of_the_same_app_stays_in_the_search() {
        let window = |xid: u64, pid: Option<u32>, app: &str| crate::x11::WindowInfo {
            xid,
            pid,
            app_name: app.to_owned(),
            title: String::new(),
            is_on_screen: true,
            z_index: None,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        let all = vec![
            window(1, Some(7), "org.editor"),
            window(2, None, "org.editor"),
            window(3, None, "org.other"),
            window(4, Some(8), "org.editor"),
            // The owned record is an accessible window named for the app.
            window(5, Some(9), "Firefox"),
            window(6, None, "org.mozilla.firefox"),
        ];
        let ids: Vec<u64> = chooser_windows(all.clone(), 7)
            .iter()
            .map(|w| w.xid)
            .collect();
        assert_eq!(ids, vec![1, 2]);
        let ids: Vec<u64> = chooser_windows(all, 9).iter().map(|w| w.xid).collect();
        assert_eq!(ids, vec![5, 6]);
    }

    #[test]
    fn no_window_is_skipped_as_the_main_one_without_every_size() {
        assert_eq!(main_window(&[(1, 800, 600), (2, 400, 300)]), Some(1));
        // Ext toplevels without AT-SPI geometry report no size.
        assert_eq!(main_window(&[(1, 0, 0), (2, 0, 0)]), None);
        assert_eq!(main_window(&[(1, 800, 600), (2, 0, 0)]), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn eligible_windows_past_the_walk_limit_leave_the_search_open() {
        use live::{decide_candidates, Discovery};
        let candidates = |n: u64| -> Vec<(u64, WindowSignals, bool)> {
            (1..=n)
                .map(|xid| (xid, WindowSignals::default(), false))
                .collect()
        };
        let mut walked = Vec::new();
        // Every walk finishes and finds no chooser.
        let found = decide_candidates(candidates(5), None, |xid| {
            walked.push(xid);
            Some((Vec::new(), true))
        });
        assert!(matches!(found, Discovery::Inconclusive(5)));
        assert_eq!(walked, vec![1, 2, 3, 4]);
        let found = decide_candidates(candidates(4), None, |_| Some((Vec::new(), true)));
        assert!(matches!(found, Discovery::Absent));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_found_chooser_does_not_hide_one_left_unread() {
        use live::{decide_candidates, Discovery};
        let chooser = || {
            vec![ChooserNode {
                role: "file chooser".to_owned(),
                name: None,
                value: None,
                bounds: None,
            }]
        };
        let candidates = vec![
            (1, WindowSignals::default(), true),
            (2, WindowSignals::default(), true),
        ];
        // Window 1 could not be read in full; window 2 is a chooser.
        let walk = |xid| match xid {
            1 => Some((Vec::new(), false)),
            _ => Some((chooser(), true)),
        };
        assert!(matches!(
            decide_candidates(candidates.clone(), None, walk),
            Discovery::Inconclusive(1)
        ));
        // A chooser in the window the input names decides at once.
        assert!(matches!(
            decide_candidates(candidates.clone(), Some(2), |xid| match xid {
                2 => Some((chooser(), true)),
                _ => Some((Vec::new(), false)),
            }),
            Discovery::Found(2, _)
        ));
        // Two choosers elsewhere: which takes the input is unknown.
        assert!(matches!(
            decide_candidates(candidates, None, |_| Some((chooser(), true))),
            Discovery::Inconclusive(1)
        ));
    }

    #[test]
    fn credentials_and_git_internals_are_restricted() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let ctx = PathContext {
            home: home.to_path_buf(),
            runtime_dir: None,
            user: None,
        };
        for path in [
            "~/.aws/credentials",
            "~/.kube/config",
            "~/.docker/config.json",
            "~/.git/hooks/pre-commit",
            "~/.git/config",
            "~/src/app/.git/hooks/post-checkout",
            "~/src/app/.git/config",
            "/tmp/repo/.git/hooks/pre-push",
        ] {
            assert_eq!(
                assess_destination(path, None, Purpose::Save, &ctx)
                    .unwrap_err()
                    .reason(),
                "restricted_path",
                "{path}"
            );
        }
        std::fs::create_dir_all(home.join("src/app")).unwrap();
        assert!(assess_destination("~/src/app/.gitignore", None, Purpose::Save, &ctx).is_ok());
        assert!(assess_destination("~/src/app/config", None, Purpose::Save, &ctx).is_ok());
    }
}
