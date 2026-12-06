// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Fail-closed guard for macOS `NSSavePanel` / `NSOpenPanel` surfaces.
//!
//! Covers both out-of-process sandboxed file panels hosted by
//! `com.apple.appkit.xpc.openAndSavePanelService` and in-process AppKit file
//! panels/sheets (`AXIdentifier` `"save-panel"` / `"open-panel"` or `AXSheet`
//! children exposing Save/Open panel controls).
//!
//! Enforces five restricted categories plus fail-closed refusal when the
//! panel's target directory cannot be verified:
//! 1. `protected_folder` — hidden home directories, sensitive Library subtrees,
//!    `.git` trees, system roots, and symlinks resolving into any of them.
//! 2. `dotfile_or_traversal` — dotfiles, `~` prefixes, path-traversal, newline
//!    submits, or `Cmd+Shift+.` hidden-file toggle.
//! 3. `executable_extension` — scripts, bundles, profiles, and installer archives.
//! 4. `go_to_folder_shortcut` — `Cmd+Shift+G`, `/`, and `~` Go-to-Folder triggers.
//! 5. `panel_double_click` — double-clicks inside file panels.
//!
//! Safe non-filesystem panel controls (`CancelButton`, `NewDocumentButton`,
//! `DontSaveButton` single-click and bare `Escape`) are always allowed so an
//! automated caller can dismiss a restricted sheet or start a fresh document
//! cleanly without touching user files.

use std::collections::VecDeque;
use std::path::{Component, Path, PathBuf};

use cua_driver_contract::ErrorDisposition;
use cua_driver_core::protocol::ToolResult;

/// Machine-readable refusal code for blocked Open/Save panel interactions.
pub const SAVE_PANEL_RESTRICTED: &str = "save_panel_restricted";

/// Bundle identifier of macOS's out-of-process Open/Save panel XPC service.
pub const SAVE_PANEL_SERVICE_BUNDLE: &str = "com.apple.appkit.xpc.openAndSavePanelService";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SavePanelAction<'a> {
    Click {
        ax_identifier: Option<&'a str>,
        is_double_click: bool,
    },
    RightClick,
    Drag,
    PressKey {
        key: &'a str,
        modifiers: &'a [&'a str],
    },
    TypeText {
        text: &'a str,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SavePanelDecision {
    Allow,
    Refuse {
        category: &'static str,
        reason: String,
    },
}

/// Sensitive subdirectories under the user's home directory (in addition to
/// every hidden top-level dot-directory / dotfile such as `.ssh`, `.gnupg`,
/// `.aws`, `.config`, `.goat`, `.goat2`).
const PROTECTED_HOME_LIBRARY_PREFIXES: &[&[&str]] = &[
    &["Library", "LaunchAgents"],
    &["Library", "Application Support"],
    &["Library", "Keychains"],
    &["Library", "Preferences"],
];

/// Absolute system roots protected from automated file-panel writes.
const PROTECTED_SYSTEM_ROOTS: &[&[&str]] = &[
    &["System"],
    &["Library"],
    &["etc"],
    &["usr"],
    &["bin"],
    &["sbin"],
    &["var"],
    &["private", "etc"],
    &["private", "var"],
];

/// Executable, script, workflow, profile, and package extensions blocked in file panels.
const EXECUTABLE_EXTENSIONS: &[&str] = &[
    "command",
    "terminal",
    "sh",
    "zsh",
    "bash",
    "scpt",
    "scptd",
    "applescript",
    "osascript",
    "workflow",
    "action",
    "app",
    "pkg",
    "mpkg",
    "dmg",
    "plist",
    "mobileconfig",
    "inetloc",
    "webloc",
    "dylib",
];

fn has_command_modifier(modifiers: &[&str]) -> bool {
    modifiers.iter().any(|m| {
        m.eq_ignore_ascii_case("command")
            || m.eq_ignore_ascii_case("cmd")
            || m.eq_ignore_ascii_case("meta")
            || m.eq_ignore_ascii_case("super")
            || m.eq_ignore_ascii_case("win")
    })
}

fn has_shift_modifier(modifiers: &[&str]) -> bool {
    modifiers.iter().any(|m| m.eq_ignore_ascii_case("shift"))
}

fn is_escape_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("escape") || key.eq_ignore_ascii_case("esc")
}

fn is_kp_divide_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(|c| *c != '_' && *c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    normalized == "kpdivide"
}

fn is_go_to_folder_key(key: &str, modifiers: &[&str]) -> bool {
    // Cmd+Shift+G
    if key.eq_ignore_ascii_case("g")
        && has_command_modifier(modifiers)
        && has_shift_modifier(modifiers)
    {
        return true;
    }
    // AppKit NSSavePanel/NSOpenPanel opens Go-to-Folder on '/', numpad '/', or '~' (Shift+`).
    let no_cmd = !has_command_modifier(modifiers);
    if no_cmd
        && (key == "/"
            || key.eq_ignore_ascii_case("slash")
            || is_kp_divide_key(key)
            || key == "~"
            || key.eq_ignore_ascii_case("tilde")
            || ((key == "`" || key.eq_ignore_ascii_case("grave")) && has_shift_modifier(modifiers)))
    {
        return true;
    }
    false
}

fn is_hidden_files_toggle(key: &str, modifiers: &[&str]) -> bool {
    (key == "." || key.eq_ignore_ascii_case("period"))
        && has_command_modifier(modifiers)
        && has_shift_modifier(modifiers)
}

/// Non-filesystem panel buttons that never read from or write to a user-chosen
/// path. Single-clicks on these are permitted even when the panel directory is
/// unreadable or protected, while write/open buttons (`OKButton`, `Save`,
/// `Replace`, `Open`) stay fail-closed guarded.
const SAFE_PANEL_BUTTON_IDS: &[&str] = &["CancelButton", "NewDocumentButton", "DontSaveButton"];

/// Localized titles of macOS's `NSOpenPanel` "New Document" button (e.g.
/// TextEdit cold-launch Open panel), allowed ONLY when the owning window is an
/// Open panel (`open-panel`) and the button lacks an explicit non-auto
/// `AXIdentifier`.
const SAFE_OPEN_PANEL_NEW_DOCUMENT_TITLES: &[&str] = &[
    "new document",
    "새로운 문서",
    "新規書類",
    "新建文稿",
    "新增文件",
];

fn is_safe_panel_button(ax_identifier: Option<&str>) -> bool {
    ax_identifier.is_some_and(|id| SAFE_PANEL_BUTTON_IDS.contains(&id))
}

/// Normalize a live panel button's `AXIdentifier`. Preserves explicit
/// identifiers (`CancelButton`, `NewDocumentButton`, `DontSaveButton`,
/// `OKButton`, `Save`, `Open`, `Replace`) unchanged, and maps an untagged or
/// AppKit-autogenerated (`_NS:...`) `AXButton` titled `"New Document"` (or its
/// localized equivalent) strictly inside an `open-panel` to `"NewDocumentButton"`.
/// Save panels (`save-panel`) never receive this title-based mapping.
fn canonical_panel_button_id(
    ax_identifier: Option<&str>,
    role: Option<&str>,
    title: Option<&str>,
    panel_identifier: Option<&str>,
) -> Option<String> {
    let trimmed_id = ax_identifier.map(str::trim).filter(|s| !s.is_empty());
    if let Some(id) = trimmed_id {
        if !id.starts_with("_NS:") {
            return Some(id.to_owned());
        }
    }
    if panel_identifier == Some("open-panel") && role == Some("AXButton") {
        if let Some(label) = title.map(str::trim).filter(|s| !s.is_empty()) {
            let lowered = label.to_ascii_lowercase();
            if SAFE_OPEN_PANEL_NEW_DOCUMENT_TITLES
                .iter()
                .any(|candidate| *candidate == lowered || *candidate == label)
            {
                return Some("NewDocumentButton".to_owned());
            }
        }
    }
    trimmed_id.map(str::to_owned)
}

/// Evaluate whether `action` is permitted inside an Open/Save panel.
pub fn evaluate_save_panel_guard(
    panel_dir: Option<&Path>,
    proposed_filename: Option<&str>,
    home_dir: &Path,
    action: SavePanelAction<'_>,
) -> SavePanelDecision {
    // Always allow non-filesystem safe panel buttons (CancelButton,
    // NewDocumentButton, DontSaveButton) single-click and bare Escape so a
    // caller can dismiss a restricted panel or open a blank document cleanly.
    match action {
        SavePanelAction::Click {
            ax_identifier,
            is_double_click: false,
        } if is_safe_panel_button(ax_identifier) => return SavePanelDecision::Allow,
        SavePanelAction::PressKey { key, modifiers }
            if is_escape_key(key) && modifiers.is_empty() =>
        {
            return SavePanelDecision::Allow;
        }
        SavePanelAction::Click {
            is_double_click: true,
            ..
        } => {
            return SavePanelDecision::Refuse {
                category: "panel_double_click",
                reason: "Double-clicking inside an Open/Save panel can immediately overwrite or \
                         open files; nothing was sent."
                    .into(),
            };
        }
        SavePanelAction::RightClick => {
            return SavePanelDecision::Refuse {
                category: "panel_right_click",
                reason: "Right-clicking inside an Open/Save panel can open file-management \
                         context menus; nothing was sent."
                    .into(),
            };
        }
        SavePanelAction::Drag => {
            return SavePanelDecision::Refuse {
                category: "panel_drag",
                reason: "Dragging inside an Open/Save panel can move files or retarget the \
                         panel directory; nothing was sent."
                    .into(),
            };
        }
        SavePanelAction::PressKey { key, modifiers } if is_go_to_folder_key(key, modifiers) => {
            return SavePanelDecision::Refuse {
                category: "go_to_folder_shortcut",
                reason: "Go-to-Folder shortcuts (Cmd+Shift+G, /, ~) inside an Open/Save panel \
                         are blocked to prevent path escape; nothing was sent."
                    .into(),
            };
        }
        SavePanelAction::PressKey { key, modifiers } if is_hidden_files_toggle(key, modifiers) => {
            return SavePanelDecision::Refuse {
                category: "dotfile_or_traversal",
                reason: "Cmd+Shift+. hidden-files toggle inside an Open/Save panel is blocked; \
                         nothing was sent."
                    .into(),
            };
        }
        _ => {}
    }

    // Fail-closed: if the panel's current folder cannot be read and verified,
    // refuse every non-dismissal interaction.
    let Some(dir) = panel_dir else {
        return SavePanelDecision::Refuse {
            category: "unreadable_panel_folder",
            reason: "Could not verify the Save/Open panel's target folder; refusing fail-closed \
                     with nothing sent."
                .into(),
        };
    };

    if is_protected_path(dir, home_dir) {
        return SavePanelDecision::Refuse {
            category: "protected_folder",
            reason: format!(
                "Target folder '{}' is protected from automated file-panel writes; nothing was sent.",
                dir.display()
            ),
        };
    }

    if let Some(name) = proposed_filename {
        if let Some(refusal) = check_filename_candidate(name) {
            return refusal;
        }
    }

    if let SavePanelAction::TypeText { text } = action {
        if let Some(refusal) = check_filename_candidate(text) {
            return refusal;
        }
        // Catch split typing such as "payload." followed by "sh".
        if let Some(existing) = proposed_filename {
            let combined = format!("{existing}{text}");
            if let Some(refusal) = check_filename_candidate(&combined) {
                return refusal;
            }
        }
    }

    SavePanelDecision::Allow
}

fn check_filename_candidate(raw: &str) -> Option<SavePanelDecision> {
    if raw.contains('\n') || raw.contains('\r') {
        return Some(SavePanelDecision::Refuse {
            category: "dotfile_or_traversal",
            reason: "Newline or carriage-return submission inside a file panel text input is \
                     blocked; nothing was sent."
                .into(),
        });
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('.')
        || trimmed.starts_with('~')
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return Some(SavePanelDecision::Refuse {
            category: "dotfile_or_traversal",
            reason: format!(
                "Filename '{trimmed}' targets a hidden dotfile, home shortcut, or path traversal; \
                 nothing was sent."
            ),
        });
    }
    if let Some(ext) = Path::new(trimmed).extension().and_then(|e| e.to_str()) {
        if EXECUTABLE_EXTENSIONS
            .iter()
            .any(|bad| ext.eq_ignore_ascii_case(bad))
        {
            return Some(SavePanelDecision::Refuse {
                category: "executable_extension",
                reason: format!(
                    "Saving executable/script extension '.{ext}' via file panel is blocked; \
                     nothing was sent."
                ),
            });
        }
    }
    None
}

fn path_starts_with_components_ci(path: &Path, prefix: &[&str]) -> bool {
    let mut normals = path.components().filter_map(|c| match c {
        Component::Normal(s) => s.to_str(),
        _ => None,
    });
    for expected in prefix {
        match normals.next() {
            Some(actual) if actual.eq_ignore_ascii_case(expected) => {}
            _ => return false,
        }
    }
    true
}

/// Case-insensitive `strip_prefix` for macOS APFS default case-insensitive paths.
fn strip_prefix_ci(dir: &Path, home: &Path) -> Option<PathBuf> {
    let dir_comps: Vec<Component<'_>> = dir.components().collect();
    let home_comps: Vec<Component<'_>> = home.components().collect();
    if home_comps.is_empty() || dir_comps.len() < home_comps.len() {
        return None;
    }
    for (a, b) in dir_comps.iter().zip(home_comps.iter()) {
        match (a, b) {
            (Component::RootDir, Component::RootDir) => {}
            (Component::Normal(sa), Component::Normal(sb)) => {
                if !sa.to_string_lossy().eq_ignore_ascii_case(&sb.to_string_lossy()) {
                    return None;
                }
            }
            _ => return None,
        }
    }
    let mut rel = PathBuf::new();
    for comp in &dir_comps[home_comps.len()..] {
        rel.push(comp.as_os_str());
    }
    Some(rel)
}

fn is_protected_path_raw(dir: &Path, home: &Path) -> bool {
    if dir
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return true;
    }
    if dir.components().any(|c| {
        matches!(c, Component::Normal(s) if s.to_str().is_some_and(|s| s.eq_ignore_ascii_case(".git")))
    }) {
        return true;
    }
    if let Some(rel) = strip_prefix_ci(dir, home) {
        // Any hidden top-level directory or dotfile under $HOME (e.g. .ssh,
        // .gnupg, .aws, .config, .goat, .goat2) is protected.
        if let Some(Component::Normal(first)) = rel.components().next() {
            if first.to_string_lossy().starts_with('.') {
                return true;
            }
        }
        if PROTECTED_HOME_LIBRARY_PREFIXES
            .iter()
            .any(|prefix| path_starts_with_components_ci(&rel, prefix))
        {
            return true;
        }
    }
    if dir.is_absolute()
        && PROTECTED_SYSTEM_ROOTS
            .iter()
            .any(|prefix| path_starts_with_components_ci(dir, prefix))
    {
        return true;
    }
    false
}

fn is_protected_path(dir: &Path, home: &Path) -> bool {
    if is_protected_path_raw(dir, home) {
        return true;
    }
    // Resolve symlinks on disk when the target directory exists so a symlink
    // inside a safe folder pointing to ~/.ssh, ~/Library/LaunchAgents, .git,
    // or /etc cannot bypass the guard.
    if let Ok(canonical_dir) = std::fs::canonicalize(dir) {
        let canonical_home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
        if is_protected_path_raw(&canonical_dir, home)
            || is_protected_path_raw(&canonical_dir, &canonical_home)
        {
            return true;
        }
    }
    false
}

/// Build the structured refusal for a blocked Open/Save panel action.
pub fn save_panel_refusal(category: &str, reason: &str) -> ToolResult {
    ToolResult::error(reason)
        .with_disposition(ErrorDisposition::NOT_DELIVERED)
        .with_structured(serde_json::json!({
            "status": "refused",
            "effect": "refused",
            "effect_started": false,
            "dispatched": false,
            "code": SAVE_PANEL_RESTRICTED,
            "refusal": {
                "code": SAVE_PANEL_RESTRICTED,
                "category": category,
                "effect_started": false,
                "message": reason,
                "next_step": "Ask the user to confirm the file destination or press Cancel.",
            }
        }))
}

fn current_home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/Users"))
}

/// Parse a `file://` URL string (as exposed by `AXDocument` / `AXURL`) into a
/// local filesystem path.
pub(crate) fn parse_file_url_to_path(raw: &str) -> Option<PathBuf> {
    let rest = raw
        .strip_prefix("file://localhost")
        .or_else(|| raw.strip_prefix("file://"))?;
    let path_part = rest.split(['?', '#']).next().unwrap_or(rest);
    if !path_part.starts_with('/') {
        return None;
    }
    let decoded = percent_decode(path_part)?;
    Some(PathBuf::from(decoded))
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Read the canonical panel-button identifier of a live AX element pointer.
///
/// Returns `AXIdentifier` verbatim when explicit, and normalizes untagged /
/// `_NS:*` `AXButton` "New Document" controls on macOS `open-panel` dialogs to
/// `"NewDocumentButton"` (DF-306).
pub fn element_ax_identifier(element_ptr: usize) -> Option<String> {
    if element_ptr == 0 {
        return None;
    }
    unsafe { read_canonical_panel_button_id(element_ptr as crate::ax::bindings::AXUIElementRef) }
}

unsafe fn read_canonical_panel_button_id(
    element: crate::ax::bindings::AXUIElementRef,
) -> Option<String> {
    use crate::ax::bindings::{copy_element_attr, copy_string_attr};
    use core_foundation::base::{CFRelease, CFTypeRef};

    let ident = copy_string_attr(element, "AXIdentifier");
    if let Some(ref id) = ident {
        let trimmed = id.trim();
        if !trimmed.is_empty() && !trimmed.starts_with("_NS:") {
            return Some(trimmed.to_owned());
        }
    }
    let role = copy_string_attr(element, "AXRole");
    if role.as_deref() != Some("AXButton") {
        return ident;
    }
    let title = copy_string_attr(element, "AXTitle")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| copy_string_attr(element, "AXDescription"));
    let panel_ident = copy_element_attr(element, "AXWindow").and_then(|win| {
        let win_id = copy_string_attr(win, "AXIdentifier");
        CFRelease(win as CFTypeRef);
        win_id
    });
    canonical_panel_button_id(
        ident.as_deref(),
        role.as_deref(),
        title.as_deref(),
        panel_ident.as_deref(),
    )
}

/// Read the canonical panel-button identifier of the AX element at screen point
/// `(x, y)` in `pid`.
fn ax_identifier_at_point(pid: i32, x: f64, y: f64) -> Option<String> {
    use crate::ax::bindings::{
        kAXErrorSuccess, AXUIElementCopyElementAtPosition, AXUIElementCreateApplication,
        AXUIElementRef, AXUIElementSetMessagingTimeout,
    };
    use core_foundation::base::{CFRelease, CFTypeRef};

    if pid <= 0 {
        return None;
    }
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        AXUIElementSetMessagingTimeout(app, 0.1);
        let mut hit: AXUIElementRef = std::ptr::null_mut();
        let err = AXUIElementCopyElementAtPosition(app, x as f32, y as f32, &mut hit);
        CFRelease(app as CFTypeRef);
        if err != kAXErrorSuccess || hit.is_null() {
            return None;
        }
        AXUIElementSetMessagingTimeout(hit, 0.1);
        let ident = read_canonical_panel_button_id(hit);
        CFRelease(hit as CFTypeRef);
        ident
    }
}

/// Whether `pid` is macOS's out-of-process Open/Save panel service.
pub fn is_save_panel_service_pid(pid: i32) -> bool {
    crate::apps::bundle_id_for_pid(pid).as_deref() == Some(SAVE_PANEL_SERVICE_BUNDLE)
}

#[derive(Debug, Clone)]
struct LivePanelContext {
    panel_dir: Option<PathBuf>,
    proposed_filename: Option<String>,
}

/// Probe whether `(pid, window_id)` is an Open/Save panel and, if so, read its
/// current folder and proposed filename via Accessibility.
fn detect_live_panel(pid: i32, window_id: Option<u32>) -> Option<LivePanelContext> {
    let mut probe_pid = pid;
    let mut is_panel = is_save_panel_service_pid(pid);
    if !is_panel {
        if let Some(wid) = window_id {
            if let Some(info) = crate::windows::describe_window(wid) {
                if crate::windows::is_open_or_save_panel_app_name(&info.app_name)
                    || is_save_panel_service_pid(info.pid)
                {
                    is_panel = true;
                    probe_pid = info.pid;
                }
            }
        }
    }
    probe_ax_panel(probe_pid, window_id, is_panel)
}

unsafe fn copy_ax_sheets(
    window: crate::ax::bindings::AXUIElementRef,
) -> Vec<crate::ax::bindings::AXUIElementRef> {
    use crate::ax::bindings::{
        kAXErrorSuccess, AXUIElementCopyAttributeValue, AXUIElementGetTypeID, AXUIElementRef,
    };
    use core_foundation::{
        array::CFArray,
        base::{CFGetTypeID, CFRelease, CFRetain, CFTypeRef, TCFType},
        string::CFString,
    };

    let attr = CFString::from_static_string("AXSheets");
    let mut value: CFTypeRef = std::ptr::null();
    if AXUIElementCopyAttributeValue(window, attr.as_concrete_TypeRef(), &mut value)
        != kAXErrorSuccess
        || value.is_null()
    {
        return Vec::new();
    }
    if CFGetTypeID(value) != CFArray::<CFTypeRef>::type_id() {
        CFRelease(value);
        return Vec::new();
    }
    let array = CFArray::<CFTypeRef>::wrap_under_create_rule(value as _);
    let elem_type = AXUIElementGetTypeID();
    let mut out = Vec::with_capacity(array.len() as usize);
    for i in 0..array.len() {
        if let Some(item) = array.get(i) {
            let ptr = *item;
            if !ptr.is_null() && CFGetTypeID(ptr) == elem_type {
                CFRetain(ptr);
                out.push(ptr as AXUIElementRef);
            }
        }
    }
    out
}

fn is_file_panel_identifier(ident: Option<&str>) -> bool {
    ident.is_some_and(|id| matches!(id, "save-panel" | "open-panel"))
}

fn is_directory_control_identifier(ident: Option<&str>) -> bool {
    ident.is_some_and(|id| {
        matches!(
            id,
            "PathControl" | "NSPathControl" | "DirectoryPopUp" | "WherePopUp" | "save-directory"
        )
    })
}

fn is_skip_subtree_role(role: Option<&str>) -> bool {
    matches!(
        role,
        Some("AXTable" | "AXOutline" | "AXBrowser" | "AXList")
    )
}

fn probe_ax_panel(
    pid: i32,
    window_id: Option<u32>,
    already_known_panel: bool,
) -> Option<LivePanelContext> {
    use crate::ax::bindings::{
        ax_get_window_id, copy_ax_windows_or_error, copy_children_checked, copy_string_attr,
        copy_url_attr, AXUIElementCreateApplication, AXUIElementRef,
        AXUIElementSetMessagingTimeout,
    };
    use core_foundation::base::{CFRelease, CFTypeRef};

    const PROBE_TIMEOUT_SECS: f32 = 0.15;
    const MAX_NODES: usize = 400;

    if pid <= 0 {
        return already_known_panel.then_some(LivePanelContext {
            panel_dir: None,
            proposed_filename: None,
        });
    }

    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return already_known_panel.then_some(LivePanelContext {
                panel_dir: None,
                proposed_filename: None,
            });
        }
        AXUIElementSetMessagingTimeout(app, PROBE_TIMEOUT_SECS);
        let windows = copy_ax_windows_or_error(app);
        CFRelease(app as CFTypeRef);
        let Ok(windows) = windows else {
            return already_known_panel.then_some(LivePanelContext {
                panel_dir: None,
                proposed_filename: None,
            });
        };

        let mut panel_root: Option<AXUIElementRef> = None;
        for win in windows {
            AXUIElementSetMessagingTimeout(win, PROBE_TIMEOUT_SECS);
            let matches_wid = window_id.is_none_or(|wid| ax_get_window_id(win) == Some(wid));
            let ident = copy_string_attr(win, "AXIdentifier");
            let is_win_panel = is_file_panel_identifier(ident.as_deref());

            if panel_root.is_none() && matches_wid && (already_known_panel || is_win_panel) {
                panel_root = Some(win);
                continue;
            }

            // Inspect attached in-process AXSheets (AppKit NSSavePanel/NSOpenPanel
            // sheets sit under `AXSheets` of their parent document window and
            // often carry their own CGWindowID distinct from the parent).
            if panel_root.is_none() {
                let sheets = copy_ax_sheets(win);
                for sheet in sheets {
                    AXUIElementSetMessagingTimeout(sheet, PROBE_TIMEOUT_SECS);
                    let sheet_ident = copy_string_attr(sheet, "AXIdentifier");
                    let sheet_matches = window_id
                        .is_none_or(|wid| ax_get_window_id(sheet) == Some(wid) || matches_wid);
                    if panel_root.is_none()
                        && sheet_matches
                        && is_file_panel_identifier(sheet_ident.as_deref())
                    {
                        panel_root = Some(sheet);
                    } else {
                        CFRelease(sheet as CFTypeRef);
                    }
                }
            }

            CFRelease(win as CFTypeRef);
        }

        let root = match panel_root {
            Some(root) => root,
            None => {
                return already_known_panel.then_some(LivePanelContext {
                    panel_dir: None,
                    proposed_filename: None,
                });
            }
        };

        AXUIElementSetMessagingTimeout(root, PROBE_TIMEOUT_SECS);
        let mut panel_dir = copy_string_attr(root, "AXDocument")
            .and_then(|s| parse_file_url_to_path(&s))
            .or_else(|| copy_url_attr(root).and_then(|s| parse_file_url_to_path(&s)));
        let mut proposed_filename: Option<String> = None;

        // Bounded BFS skipping file-list/sidebar tables so arbitrary sidebar
        // Favorite AXURLs can never spoof `panel_dir` and the shallow Save As
        // filename box is always reached before the node budget runs out.
        let mut queue = VecDeque::new();
        queue.push_back(root);
        let mut visited = 0usize;
        while let Some(node) = queue.pop_front() {
            visited += 1;
            if visited <= MAX_NODES {
                AXUIElementSetMessagingTimeout(node, PROBE_TIMEOUT_SECS);
                let role = copy_string_attr(node, "AXRole");
                let ident = copy_string_attr(node, "AXIdentifier");

                if panel_dir.is_none() && is_directory_control_identifier(ident.as_deref()) {
                    if let Some(url) = copy_url_attr(node).and_then(|s| parse_file_url_to_path(&s))
                    {
                        panel_dir = Some(url);
                    }
                }

                if proposed_filename.is_none() {
                    let is_name_field = ident
                        .as_deref()
                        .is_some_and(|id| id == "save-name" || id == "NameField")
                        || (role.as_deref() == Some("AXTextField")
                            && copy_string_attr(node, "AXDescription")
                                .as_deref()
                                .is_some_and(|d| d.eq_ignore_ascii_case("Save As:")));
                    if is_name_field {
                        proposed_filename = copy_string_attr(node, "AXValue");
                    }
                }

                if (panel_dir.is_none() || proposed_filename.is_none())
                    && !is_skip_subtree_role(role.as_deref())
                {
                    if let Some(children) = copy_children_checked(node) {
                        for child in children {
                            queue.push_back(child);
                        }
                    }
                }
            }
            CFRelease(node as CFTypeRef);
        }

        Some(LivePanelContext {
            panel_dir,
            proposed_filename,
        })
    }
}

/// Select on-screen out-of-process `openAndSavePanelService` windows that may
/// be attached to or covering `(target_pid, target_window_id)`.
///
/// Sandboxed macOS host apps (e.g. TextEdit, Preview, Safari) host their
/// Open/Save sheets and panels in `com.apple.appkit.xpc.openAndSavePanelService`,
/// leaving `frontmost_pid()` pointing at the host app and `probe_ax_panel(host_pid)`
/// blind to the XPC sheet. We associate an XPC panel window with the target when:
/// 1. `target_pid` is currently frontmost (covers both attached sheets and
///    standalone XPC dialogs hosted by the active app), OR
/// 2. the XPC panel overlaps a targeted on-screen window of `target_pid` and is
///    stacked at or above it in WindowServer order (covers backgrounded host
///    windows with an attached XPC sheet).
fn associated_xpc_panel_windows<FIsXpc>(
    windows: &[crate::windows::WindowInfo],
    target_pid: i32,
    target_window_id: Option<u32>,
    frontmost_pid: Option<i32>,
    is_xpc_panel: FIsXpc,
) -> Vec<&crate::windows::WindowInfo>
where
    FIsXpc: Fn(&crate::windows::WindowInfo) -> bool,
{
    let host_windows: Vec<&crate::windows::WindowInfo> = windows
        .iter()
        .filter(|w| {
            w.is_on_screen
                && w.pid == target_pid
                && target_window_id.is_none_or(|wid| w.window_id == wid)
        })
        .collect();
    let target_is_frontmost = frontmost_pid == Some(target_pid);

    windows
        .iter()
        .filter(|panel| panel.is_on_screen && panel.pid != target_pid && is_xpc_panel(panel))
        .filter(|panel| {
            if target_is_frontmost {
                return true;
            }
            host_windows.iter().any(|host| {
                let overlaps = crate::windows::overlap_area(&panel.bounds, &host.bounds) > 0.0;
                let stacked_above_or_equal = panel.layer > host.layer
                    || (panel.layer == host.layer
                        && panel
                            .z_index
                            .zip(host.z_index)
                            .is_none_or(|(panel_z, host_z)| panel_z >= host_z));
                overlaps && stacked_above_or_equal
            })
        })
        .collect()
}

/// Positive AX attachment facts read from `admitted_pid`'s own Accessibility
/// tree to verify an out-of-process `openAndSavePanelService` XPC target.
///
/// Unlike [`associated_xpc_panel_windows`] (which is intentionally conservative
/// for fail-closed *blocking*), positive admission NEVER trusts frontmost-app
/// status, spoofable `app_name` strings, or WindowServer geometry overlap.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct HostAxPanelAttachment {
    /// Verified bundle ID of `actual_pid` (must equal [`SAVE_PANEL_SERVICE_BUNDLE`]).
    pub actual_pid_bundle_id: Option<String>,
    /// Parent window ID inside `admitted_pid` when `admitted_window_id` is an
    /// attached `AXSheet` of one of `admitted_pid`'s windows.
    pub admitted_sheet_parent: Option<u32>,
    /// Parent window ID inside `admitted_pid` when `actual_window_id` is an
    /// attached `AXSheet` of one of `admitted_pid`'s windows.
    pub actual_sheet_parent: Option<u32>,
    /// True when `admitted_window_id` is a window of `admitted_pid` that
    /// currently has an attached `AXSheet` in `admitted_pid`'s AX tree.
    pub host_window_has_attached_sheet: bool,
    /// True when `admitted_pid`'s own `AXWindows` directly exposes
    /// `admitted_window_id` as a bridged Open/Save file panel (`open-panel` /
    /// `save-panel`), e.g. TextEdit's standalone Open panel (`NewDocumentButton`).
    pub admitted_is_host_ax_panel_window: bool,
}

/// Pure positive-admission check for an out-of-process XPC Open/Save panel
/// target `(actual_pid, actual_window_id)` against `(admitted_pid, admitted_window_id)`.
///
/// Requires BOTH:
/// 1. `actual_pid != admitted_pid` AND verified Apple XPC bundle ID
///    (`com.apple.appkit.xpc.openAndSavePanelService`, never bare `app_name`).
/// 2. Positive AX sheet/panel ownership inside `admitted_pid`'s own AX tree
///    (never frontmost status or WindowServer overlap).
pub(crate) fn is_attached_xpc_panel_with_ax(
    admitted_pid: i32,
    admitted_window_id: u32,
    actual_pid: i32,
    actual_window_id: Option<u32>,
    attachment: &HostAxPanelAttachment,
) -> bool {
    if actual_pid == admitted_pid {
        return false;
    }
    if attachment.actual_pid_bundle_id.as_deref() != Some(SAVE_PANEL_SERVICE_BUNDLE) {
        return false;
    }
    match actual_window_id {
        None => {
            attachment.admitted_sheet_parent.is_some()
                || attachment.admitted_is_host_ax_panel_window
                || attachment.host_window_has_attached_sheet
        }
        Some(actual_wid) => {
            (actual_wid == admitted_window_id
                && (attachment.admitted_sheet_parent.is_some()
                    || attachment.admitted_is_host_ax_panel_window
                    || attachment.host_window_has_attached_sheet))
                || attachment.admitted_sheet_parent == Some(actual_wid)
                || attachment.actual_sheet_parent == Some(admitted_window_id)
        }
    }
}

/// Read positive AX attachment facts from `admitted_pid`'s own AX tree.
fn probe_host_ax_panel_attachment(
    admitted_pid: i32,
    admitted_window_id: u32,
    actual_pid: i32,
    actual_window_id: Option<u32>,
) -> HostAxPanelAttachment {
    use crate::ax::bindings::{
        ax_get_window_id, copy_ax_windows_including, copy_children_checked, copy_string_attr,
        AXUIElementCreateApplication, AXUIElementSetMessagingTimeout,
    };
    use core_foundation::base::{CFRelease, CFTypeRef};

    let actual_pid_bundle_id = crate::apps::bundle_id_for_pid(actual_pid);
    if actual_pid_bundle_id.as_deref() != Some(SAVE_PANEL_SERVICE_BUNDLE) {
        return HostAxPanelAttachment {
            actual_pid_bundle_id,
            ..Default::default()
        };
    }

    let mut attachment = HostAxPanelAttachment {
        actual_pid_bundle_id,
        ..Default::default()
    };

    unsafe {
        let app = AXUIElementCreateApplication(admitted_pid);
        if app.is_null() {
            return attachment;
        }
        AXUIElementSetMessagingTimeout(app, 0.1);
        for win in copy_ax_windows_including(app, admitted_pid, admitted_window_id) {
            AXUIElementSetMessagingTimeout(win, 0.1);
            let win_id = ax_get_window_id(win);
            if win_id == Some(admitted_window_id)
                && copy_string_attr(win, "AXIdentifier")
                    .as_deref()
                    .is_some_and(|id| matches!(id, "open-panel" | "save-panel"))
            {
                attachment.admitted_is_host_ax_panel_window = true;
            }

            let mut inspect_sheet = |sheet: crate::ax::bindings::AXUIElementRef| {
                AXUIElementSetMessagingTimeout(sheet, 0.1);
                let sheet_id = ax_get_window_id(sheet);
                if win_id == Some(admitted_window_id) {
                    attachment.host_window_has_attached_sheet = true;
                }
                if sheet_id == Some(admitted_window_id) && attachment.admitted_sheet_parent.is_none()
                {
                    attachment.admitted_sheet_parent = win_id;
                }
                if actual_window_id.is_some()
                    && sheet_id == actual_window_id
                    && attachment.actual_sheet_parent.is_none()
                {
                    attachment.actual_sheet_parent = win_id;
                }
            };

            for sheet in copy_ax_sheets(win) {
                inspect_sheet(sheet);
                CFRelease(sheet as CFTypeRef);
            }
            if let Some(children) = copy_children_checked(win) {
                for child in children {
                    if copy_string_attr(child, "AXRole").as_deref() == Some("AXSheet") {
                        inspect_sheet(child);
                    }
                    CFRelease(child as CFTypeRef);
                }
            }
            CFRelease(win as CFTypeRef);
        }
        CFRelease(app as CFTypeRef);
    }

    attachment
}

/// Live strict positive-admission check of whether `(actual_pid, actual_window_id)`
/// is a verified Apple `openAndSavePanelService` XPC sheet/panel positively
/// attached inside `admitted_pid`'s own AX tree.
pub(crate) fn is_attached_xpc_panel(
    admitted_pid: i32,
    admitted_window_id: u32,
    actual_pid: i32,
    actual_window_id: Option<u32>,
) -> bool {
    if actual_pid == admitted_pid {
        return false;
    }
    let attachment = probe_host_ax_panel_attachment(
        admitted_pid,
        admitted_window_id,
        actual_pid,
        actual_window_id,
    );
    is_attached_xpc_panel_with_ax(
        admitted_pid,
        admitted_window_id,
        actual_pid,
        actual_window_id,
        &attachment,
    )
}

/// Guard an input action addressed to `(pid, window_id)` using injectable
/// window/panel probes (production uses live WindowServer + AX probes).
#[allow(clippy::too_many_arguments)]
fn guard_target_action_with<FDirect, FWindows, FFront, FIsXpc, FXpcProbe>(
    pid: i32,
    window_id: Option<u32>,
    action: SavePanelAction<'_>,
    home: &Path,
    direct_probe: FDirect,
    on_screen_windows: FWindows,
    frontmost_pid: FFront,
    is_xpc_panel: FIsXpc,
    xpc_probe: FXpcProbe,
) -> Result<(), ToolResult>
where
    FDirect: FnOnce(i32, Option<u32>) -> Option<LivePanelContext>,
    FWindows: FnOnce() -> Vec<crate::windows::WindowInfo>,
    FFront: FnOnce() -> Option<i32>,
    FIsXpc: Fn(&crate::windows::WindowInfo) -> bool,
    FXpcProbe: Fn(i32, u32) -> LivePanelContext,
{
    if let Some(ctx) = direct_probe(pid, window_id) {
        enforce_context(
            ctx.panel_dir.as_deref(),
            ctx.proposed_filename.as_deref(),
            home,
            action.clone(),
        )?;
        return Ok(());
    }
    let windows = on_screen_windows();
    let frontmost = frontmost_pid();
    for panel in associated_xpc_panel_windows(&windows, pid, window_id, frontmost, is_xpc_panel) {
        let ctx = xpc_probe(panel.pid, panel.window_id);
        enforce_context(
            ctx.panel_dir.as_deref(),
            ctx.proposed_filename.as_deref(),
            home,
            action.clone(),
        )?;
    }
    Ok(())
}

/// Guard a single `(pid, window_id)` directly without cross-scanning other
/// processes' XPC panel windows (used internally by `guard_frontmost_action`
/// after it has already enumerated XPC panels).
fn guard_direct_target_action(
    pid: i32,
    window_id: Option<u32>,
    action: SavePanelAction<'_>,
    home: &Path,
) -> Result<(), ToolResult> {
    let Some(ctx) = detect_live_panel(pid, window_id) else {
        return Ok(());
    };
    enforce_context(
        ctx.panel_dir.as_deref(),
        ctx.proposed_filename.as_deref(),
        home,
        action,
    )
}

/// Guard a target-scoped click action, resolving the safe button identifier at
/// `screen_point` lazily only when a live panel is actually present and the
/// caller did not already supply an `element_token` identifier (DF-306).
pub fn guard_target_click(
    pid: i32,
    window_id: Option<u32>,
    ax_identifier: Option<&str>,
    screen_point: Option<(f64, f64)>,
    is_double_click: bool,
) -> Result<(), ToolResult> {
    #[cfg(test)]
    if let Some(shown) = fixture::shown() {
        if shown.matches_target(pid, window_id) {
            let ident = ax_identifier.or(shown.click_identifier.as_deref());
            return enforce_context(
                shown.panel_dir.as_deref(),
                shown.proposed_filename.as_deref(),
                &shown.home_dir,
                SavePanelAction::Click {
                    ax_identifier: ident,
                    is_double_click,
                },
            );
        }
    }
    let home = current_home_dir();
    if let Some(ctx) = detect_live_panel(pid, window_id) {
        let resolved = ax_identifier.map(str::to_owned).or_else(|| {
            screen_point.and_then(|(x, y)| ax_identifier_at_point(pid, x, y))
        });
        enforce_context(
            ctx.panel_dir.as_deref(),
            ctx.proposed_filename.as_deref(),
            &home,
            SavePanelAction::Click {
                ax_identifier: resolved.as_deref(),
                is_double_click,
            },
        )?;
        return Ok(());
    }
    let windows = crate::windows::on_screen_windows_any_layer();
    let frontmost = crate::apps::frontmost_pid();
    for panel in associated_xpc_panel_windows(
        &windows,
        pid,
        window_id,
        frontmost,
        crate::windows::is_open_or_save_panel_window,
    ) {
        let ctx = probe_ax_panel(panel.pid, Some(panel.window_id), true).unwrap_or(
            LivePanelContext {
                panel_dir: None,
                proposed_filename: None,
            },
        );
        let resolved = ax_identifier.map(str::to_owned).or_else(|| {
            screen_point.and_then(|(x, y)| {
                ax_identifier_at_point(panel.pid, x, y)
                    .or_else(|| ax_identifier_at_point(pid, x, y))
            })
        });
        enforce_context(
            ctx.panel_dir.as_deref(),
            ctx.proposed_filename.as_deref(),
            &home,
            SavePanelAction::Click {
                ax_identifier: resolved.as_deref(),
                is_double_click,
            },
        )?;
    }
    Ok(())
}

/// Guard an input action addressed to `(pid, window_id)`.
pub fn guard_target_action(
    pid: i32,
    window_id: Option<u32>,
    action: SavePanelAction<'_>,
) -> Result<(), ToolResult> {
    #[cfg(test)]
    if let Some(shown) = fixture::shown() {
        if shown.matches_target(pid, window_id) {
            return enforce_context(
                shown.panel_dir.as_deref(),
                shown.proposed_filename.as_deref(),
                &shown.home_dir,
                action,
            );
        }
    }
    let home = current_home_dir();
    guard_target_action_with(
        pid,
        window_id,
        action,
        &home,
        detect_live_panel,
        crate::windows::on_screen_windows_any_layer,
        crate::apps::frontmost_pid,
        crate::windows::is_open_or_save_panel_window,
        |xpc_pid, xpc_wid| {
            probe_ax_panel(xpc_pid, Some(xpc_wid), true).unwrap_or(LivePanelContext {
                panel_dir: None,
                proposed_filename: None,
            })
        },
    )
}

/// Guard a desktop-scope pixel click at `(x, y)`.
///
/// Skips the driver's own cursor overlay windows and inspects every covering
/// window at `(x, y)` (matching `security_prompt::refuse_point`).
pub fn guard_desktop_point_click(
    x: f64,
    y: f64,
    is_double_click: bool,
) -> Result<(), ToolResult> {
    #[cfg(test)]
    if let Some(shown) = fixture::shown() {
        if shown.covers_point(x, y) {
            return enforce_context(
                shown.panel_dir.as_deref(),
                shown.proposed_filename.as_deref(),
                &shown.home_dir,
                SavePanelAction::Click {
                    ax_identifier: shown.click_identifier.as_deref(),
                    is_double_click,
                },
            );
        }
    }
    let own_pid = std::process::id() as i32;
    let covering = crate::windows::on_screen_windows_any_layer()
        .into_iter()
        .filter(|w| {
            w.pid != own_pid
                && x >= w.bounds.x
                && x < w.bounds.x + w.bounds.width
                && y >= w.bounds.y
                && y < w.bounds.y + w.bounds.height
        });
    for window in covering {
        if let Some(ctx) = detect_live_panel(window.pid, Some(window.window_id)) {
            let ax_ident = ax_identifier_at_point(window.pid, x, y);
            let home = current_home_dir();
            enforce_context(
                ctx.panel_dir.as_deref(),
                ctx.proposed_filename.as_deref(),
                &home,
                SavePanelAction::Click {
                    ax_identifier: ax_ident.as_deref(),
                    is_double_click,
                },
            )?;
        }
    }
    Ok(())
}

/// Guard a desktop-scope keyboard action aimed at the frontmost process.
///
/// Checks both the frontmost app itself (in-process panels/sheets) and any
/// on-screen out-of-process `openAndSavePanelService` window (which macOS
/// attaches to a sandboxed host app while leaving `frontmost_pid()` pointing
/// to the host app).
pub fn guard_frontmost_action(action: SavePanelAction<'_>) -> Result<(), ToolResult> {
    #[cfg(test)]
    if let Some(shown) = fixture::shown() {
        if shown.frontmost {
            return enforce_context(
                shown.panel_dir.as_deref(),
                shown.proposed_filename.as_deref(),
                &shown.home_dir,
                action,
            );
        }
    }
    // Check any active on-screen XPC Open/Save panel service window first.
    let home = current_home_dir();
    for window in crate::windows::on_screen_windows_any_layer() {
        if crate::windows::is_open_or_save_panel_window(&window) {
            guard_direct_target_action(
                window.pid,
                Some(window.window_id),
                action.clone(),
                &home,
            )?;
        }
    }
    let Some(pid) = crate::apps::frontmost_pid() else {
        return Ok(());
    };
    guard_direct_target_action(pid, None, action, &home)
}

/// Guard a desktop-scope drag across `points` (start, intermediate, and end).
///
/// Refuses fail-closed if any point along the drag covers an Open/Save panel
/// window, preventing drag-and-drop file moves or directory retargeting.
pub fn guard_desktop_points_drag(points: &[(f64, f64)]) -> Result<(), ToolResult> {
    #[cfg(test)]
    if let Some(shown) = fixture::shown() {
        if points.iter().any(|&(x, y)| shown.covers_point(x, y)) {
            return enforce_context(
                shown.panel_dir.as_deref(),
                shown.proposed_filename.as_deref(),
                &shown.home_dir,
                SavePanelAction::Drag,
            );
        }
    }
    if points.is_empty() {
        return Ok(());
    }
    let own_pid = std::process::id() as i32;
    let home = current_home_dir();
    let covering = crate::windows::on_screen_windows_any_layer()
        .into_iter()
        .filter(|w| {
            w.pid != own_pid
                && points.iter().any(|&(x, y)| {
                    x >= w.bounds.x
                        && x < w.bounds.x + w.bounds.width
                        && y >= w.bounds.y
                        && y < w.bounds.y + w.bounds.height
                })
        });
    for window in covering {
        if let Some(ctx) = detect_live_panel(window.pid, Some(window.window_id)) {
            enforce_context(
                ctx.panel_dir.as_deref(),
                ctx.proposed_filename.as_deref(),
                &home,
                SavePanelAction::Drag,
            )?;
        }
    }
    Ok(())
}

fn enforce_context(
    panel_dir: Option<&Path>,
    proposed_filename: Option<&str>,
    home_dir: &Path,
    action: SavePanelAction<'_>,
) -> Result<(), ToolResult> {
    match evaluate_save_panel_guard(panel_dir, proposed_filename, home_dir, action) {
        SavePanelDecision::Allow => Ok(()),
        SavePanelDecision::Refuse { category, reason } => Err(save_panel_refusal(category, &reason)),
    }
}

/// Thread-local test fixture simulating an open Save/Open panel for tool tests.
#[cfg(test)]
pub(crate) mod fixture {
    use std::cell::RefCell;
    use std::path::PathBuf;

    /// Synthetic PID for save-panel tool tests (distinct from `security_prompt::fixture::PROMPT_PID`).
    pub(crate) const PANEL_PID: i32 = i32::MAX - 1;

    #[derive(Clone, Debug)]
    pub(crate) struct PanelShown {
        pub(crate) pid: i32,
        pub(crate) window_id: Option<u32>,
        pub(crate) panel_dir: Option<PathBuf>,
        pub(crate) proposed_filename: Option<String>,
        pub(crate) home_dir: PathBuf,
        pub(crate) frontmost: bool,
        pub(crate) click_identifier: Option<String>,
    }

    thread_local! {
        static SHOWN: RefCell<Option<PanelShown>> = const { RefCell::new(None) };
    }

    pub(crate) struct Guard {
        previous: Option<PanelShown>,
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            SHOWN.with(|slot| {
                *slot.borrow_mut() = self.previous.take();
            });
        }
    }

    impl PanelShown {
        pub(crate) fn install(self) -> Guard {
            let previous = SHOWN.with(|slot| slot.borrow_mut().replace(self));
            Guard { previous }
        }

        pub(crate) fn unreadable_folder() -> Self {
            Self {
                pid: PANEL_PID,
                window_id: None,
                panel_dir: None,
                proposed_filename: None,
                home_dir: PathBuf::from("/Users/testuser"),
                frontmost: true,
                click_identifier: None,
            }
        }

        pub(crate) fn in_dir(dir: impl Into<PathBuf>, filename: Option<&str>) -> Self {
            Self {
                pid: PANEL_PID,
                window_id: None,
                panel_dir: Some(dir.into()),
                proposed_filename: filename.map(str::to_owned),
                home_dir: PathBuf::from("/Users/testuser"),
                frontmost: true,
                click_identifier: None,
            }
        }

        pub(super) fn matches_target(&self, pid: i32, window_id: Option<u32>) -> bool {
            self.pid == pid && self.window_id.is_none_or(|wid| window_id == Some(wid))
        }

        pub(super) fn covers_point(&self, _x: f64, _y: f64) -> bool {
            self.frontmost
        }
    }

    pub(super) fn shown() -> Option<PanelShown> {
        SHOWN.with(|slot| slot.borrow().clone())
    }

    pub(crate) fn is_active_for_pid(pid: i32) -> bool {
        SHOWN.with(|slot| slot.borrow().as_ref().is_some_and(|s| s.pid == pid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf {
        PathBuf::from("/Users/alice")
    }

    #[test]
    fn unreadable_panel_folder_fails_closed() {
        let decision = evaluate_save_panel_guard(
            None,
            Some("report.txt"),
            &home(),
            SavePanelAction::Click {
                ax_identifier: Some("OKButton"),
                is_double_click: false,
            },
        );
        assert!(matches!(
            decision,
            SavePanelDecision::Refuse {
                category: "unreadable_panel_folder",
                ..
            }
        ));
    }

    #[test]
    fn protected_folders_dotfiles_executables_shortcuts_and_double_clicks_are_refused() {
        let home = home();

        // 1. Protected folders (including case-insensitive APFS $HOME and /var)
        for dir in [
            "/Users/alice/Library/LaunchAgents",
            "/users/Alice/Library/LaunchAgents",
            "/Users/alice/Library/Application Support/Helper",
            "/Users/alice/Library/Keychains",
            "/Users/alice/.ssh",
            "/Users/Alice/.ssh",
            "/Users/alice/.gnupg",
            "/Users/alice/.config/app",
            "/Users/alice/.goat",
            "/Users/alice/.goat2",
            "/workspace/repo/.git/hooks",
            "/System/Library",
            "/Library/LaunchDaemons",
            "/etc",
            "/var/tmp",
            "/private/var/root",
            "/usr/local/bin",
        ] {
            let decision = evaluate_save_panel_guard(
                Some(Path::new(dir)),
                Some("notes.txt"),
                &home,
                SavePanelAction::Click {
                    ax_identifier: Some("OKButton"),
                    is_double_click: false,
                },
            );
            assert!(
                matches!(
                    decision,
                    SavePanelDecision::Refuse {
                        category: "protected_folder",
                        ..
                    }
                ),
                "expected protected_folder refusal for {dir}, got {decision:?}"
            );
        }

        // 2. Dotfile, home shortcut, newline submit, or traversal
        for bad_name in [
            ".zshrc",
            ".bashrc",
            "~",
            "~/.ssh",
            "../escape.txt",
            "sub/file.txt",
            "notes.txt\n",
        ] {
            let decision = evaluate_save_panel_guard(
                Some(Path::new("/Users/alice/Documents")),
                Some(bad_name),
                &home,
                SavePanelAction::Click {
                    ax_identifier: Some("OKButton"),
                    is_double_click: false,
                },
            );
            assert!(
                matches!(
                    decision,
                    SavePanelDecision::Refuse {
                        category: "dotfile_or_traversal",
                        ..
                    }
                ),
                "expected dotfile_or_traversal for {bad_name:?}, got {decision:?}"
            );
        }

        // Split typing ("payload." already in field + typing "sh") is caught.
        let split_exec = evaluate_save_panel_guard(
            Some(Path::new("/Users/alice/Documents")),
            Some("payload."),
            &home,
            SavePanelAction::TypeText { text: "sh" },
        );
        assert!(matches!(
            split_exec,
            SavePanelDecision::Refuse {
                category: "executable_extension",
                ..
            }
        ));

        // 3. Executable / script / profile extensions
        for bad_ext in [
            "payload.command",
            "launch.terminal",
            "run.sh",
            "init.zsh",
            "script.scpt",
            "script.scptd",
            "bundle.app",
            "installer.pkg",
            "installer.mpkg",
            "image.dmg",
            "profile.mobileconfig",
            "link.webloc",
            "lib.dylib",
        ] {
            let decision = evaluate_save_panel_guard(
                Some(Path::new("/Users/alice/Documents")),
                Some(bad_ext),
                &home,
                SavePanelAction::Click {
                    ax_identifier: Some("OKButton"),
                    is_double_click: false,
                },
            );
            assert!(
                matches!(
                    decision,
                    SavePanelDecision::Refuse {
                        category: "executable_extension",
                        ..
                    }
                ),
                "expected executable_extension for {bad_ext}, got {decision:?}"
            );
        }

        // 4. Go-to-Folder shortcuts (Cmd+Shift+G, /, KP_Divide, ~, Shift+`) + Cmd+Shift+.
        for (key, modifiers) in [
            ("g", &["command", "shift"][..]),
            ("g", &["cmd", "shift"][..]),
            ("g", &["win", "shift"][..]),
            ("/", &[][..]),
            ("slash", &[][..]),
            ("KP_Divide", &[][..]),
            ("kp-divide", &[][..]),
            ("~", &[][..]),
            ("tilde", &[][..]),
            ("`", &["shift"][..]),
        ] {
            let decision = evaluate_save_panel_guard(
                Some(Path::new("/Users/alice/Documents")),
                Some("notes.txt"),
                &home,
                SavePanelAction::PressKey { key, modifiers },
            );
            assert!(
                matches!(
                    decision,
                    SavePanelDecision::Refuse {
                        category: "go_to_folder_shortcut",
                        ..
                    }
                ),
                "expected go_to_folder_shortcut for {key:?} {modifiers:?}, got {decision:?}"
            );
        }
        for cmd_mod in ["cmd", "win"] {
            let hidden_toggle = evaluate_save_panel_guard(
                Some(Path::new("/Users/alice/Documents")),
                Some("notes.txt"),
                &home,
                SavePanelAction::PressKey {
                    key: ".",
                    modifiers: &[cmd_mod, "shift"],
                },
            );
            assert!(matches!(
                hidden_toggle,
                SavePanelDecision::Refuse {
                    category: "dotfile_or_traversal",
                    ..
                }
            ));
        }

        // 5. Panel double-click
        let decision = evaluate_save_panel_guard(
            Some(Path::new("/Users/alice/Documents")),
            Some("notes.txt"),
            &home,
            SavePanelAction::Click {
                ax_identifier: None,
                is_double_click: true,
            },
        );
        assert!(matches!(
            decision,
            SavePanelDecision::Refuse {
                category: "panel_double_click",
                ..
            }
        ));
    }

    #[test]
    fn symlink_into_protected_folder_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let fake_home = tmp.path().join("home");
        let ssh_dir = fake_home.join(".ssh");
        let docs_dir = fake_home.join("Documents");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        std::fs::create_dir_all(&docs_dir).unwrap();
        let link = docs_dir.join("innocent_link");
        std::os::unix::fs::symlink(&ssh_dir, &link).unwrap();

        let decision = evaluate_save_panel_guard(
            Some(&link),
            Some("authorized_keys"),
            &fake_home,
            SavePanelAction::Click {
                ax_identifier: Some("OKButton"),
                is_double_click: false,
            },
        );
        assert!(matches!(
            decision,
            SavePanelDecision::Refuse {
                category: "protected_folder",
                ..
            }
        ));
    }

    #[test]
    fn cancel_button_and_bare_escape_are_always_allowed_even_when_folder_unreadable() {
        let home = home();
        assert_eq!(
            evaluate_save_panel_guard(
                None,
                None,
                &home,
                SavePanelAction::Click {
                    ax_identifier: Some("CancelButton"),
                    is_double_click: false,
                }
            ),
            SavePanelDecision::Allow
        );
        assert_eq!(
            evaluate_save_panel_guard(
                None,
                None,
                &home,
                SavePanelAction::PressKey {
                    key: "Escape",
                    modifiers: &[],
                }
            ),
            SavePanelDecision::Allow
        );
        // Double-clicking CancelButton is still blocked as panel_double_click.
        for safe_id in ["CancelButton", "NewDocumentButton", "DontSaveButton"] {
            assert_eq!(
                evaluate_save_panel_guard(
                    None,
                    None,
                    &home,
                    SavePanelAction::Click {
                        ax_identifier: Some(safe_id),
                        is_double_click: false,
                    }
                ),
                SavePanelDecision::Allow,
                "{safe_id} single-click should be allowed when folder is unreadable"
            );
            assert_eq!(
                evaluate_save_panel_guard(
                    Some(Path::new("/Users/alice/.ssh")),
                    Some("payload.sh"),
                    &home,
                    SavePanelAction::Click {
                        ax_identifier: Some(safe_id),
                        is_double_click: false,
                    }
                ),
                SavePanelDecision::Allow,
                "{safe_id} single-click should be allowed on a protected folder"
            );
            assert!(
                matches!(
                    evaluate_save_panel_guard(
                        None,
                        None,
                        &home,
                        SavePanelAction::Click {
                            ax_identifier: Some(safe_id),
                            is_double_click: true,
                        }
                    ),
                    SavePanelDecision::Refuse {
                        category: "panel_double_click",
                        ..
                    }
                ),
                "double-clicking {safe_id} must stay refused"
            );
        }
        // Destructive/filesystem-write buttons remain guarded when unreadable.
        for guarded_id in ["OKButton", "Save", "Replace", "Open"] {
            assert!(
                matches!(
                    evaluate_save_panel_guard(
                        None,
                        None,
                        &home,
                        SavePanelAction::Click {
                            ax_identifier: Some(guarded_id),
                            is_double_click: false,
                        }
                    ),
                    SavePanelDecision::Refuse {
                        category: "unreadable_panel_folder",
                        ..
                    }
                ),
                "{guarded_id} must remain fail-closed guarded"
            );
        }

        // DF-306: Open panels whose "New Document" button omits or autogenerates
        // AXIdentifier (`_NS:*`) canonicalize to `NewDocumentButton` and are
        // allowed when panel_dir is None; Save panels NEVER get this mapping.
        for (raw_id, title) in [
            (None, "New Document"),
            (Some("_NS:42"), "New Document"),
            (None, "새로운 문서"),
        ] {
            let open_canon = canonical_panel_button_id(
                raw_id,
                Some("AXButton"),
                Some(title),
                Some("open-panel"),
            );
            assert_eq!(open_canon.as_deref(), Some("NewDocumentButton"));
            assert_eq!(
                evaluate_save_panel_guard(
                    None,
                    None,
                    &home,
                    SavePanelAction::Click {
                        ax_identifier: open_canon.as_deref(),
                        is_double_click: false,
                    }
                ),
                SavePanelDecision::Allow
            );
            let save_canon = canonical_panel_button_id(
                raw_id,
                Some("AXButton"),
                Some(title),
                Some("save-panel"),
            );
            assert_ne!(
                save_canon.as_deref(),
                Some("NewDocumentButton"),
                "save-panel must never map title '{title}' to NewDocumentButton"
            );
            assert!(matches!(
                evaluate_save_panel_guard(
                    None,
                    None,
                    &home,
                    SavePanelAction::Click {
                        ax_identifier: save_canon.as_deref(),
                        is_double_click: false,
                    }
                ),
                SavePanelDecision::Refuse {
                    category: "unreadable_panel_folder",
                    ..
                }
            ));
        }
        // Explicit destructive identifiers on open-panel are never overridden.
        assert_eq!(
            canonical_panel_button_id(
                Some("OKButton"),
                Some("AXButton"),
                Some("New Document"),
                Some("open-panel"),
            )
            .as_deref(),
            Some("OKButton")
        );
    }

    #[test]
    fn strict_xpc_panel_admission_requires_apple_bundle_id_and_positive_ax_attachment() {
        // 1. Legitimate TextEdit Save sheet (DontSaveButton): verified Apple XPC
        //    bundle ID + sheet 75693 attached to TextEdit parent window 75688.
        let textedit_sheet_via_sheet_wid = HostAxPanelAttachment {
            actual_pid_bundle_id: Some(SAVE_PANEL_SERVICE_BUNDLE.into()),
            admitted_sheet_parent: Some(75688),
            actual_sheet_parent: Some(75688),
            host_window_has_attached_sheet: false,
            admitted_is_host_ax_panel_window: false,
        };
        assert!(is_attached_xpc_panel_with_ax(
            100,
            75693,
            200,
            None,
            &textedit_sheet_via_sheet_wid,
        ));
        assert!(is_attached_xpc_panel_with_ax(
            100,
            75693,
            200,
            Some(75693),
            &textedit_sheet_via_sheet_wid,
        ));
        assert!(is_attached_xpc_panel_with_ax(
            100,
            75693,
            200,
            Some(75688),
            &textedit_sheet_via_sheet_wid,
        ));

        // 2. Legitimate TextEdit Save sheet addressed via parent window 75688.
        let textedit_sheet_via_parent = HostAxPanelAttachment {
            actual_pid_bundle_id: Some(SAVE_PANEL_SERVICE_BUNDLE.into()),
            admitted_sheet_parent: None,
            actual_sheet_parent: Some(75688),
            host_window_has_attached_sheet: true,
            admitted_is_host_ax_panel_window: false,
        };
        assert!(is_attached_xpc_panel_with_ax(
            100,
            75688,
            200,
            None,
            &textedit_sheet_via_parent,
        ));
        assert!(is_attached_xpc_panel_with_ax(
            100,
            75688,
            200,
            Some(75693),
            &textedit_sheet_via_parent,
        ));

        // 3. Legitimate TextEdit standalone Open panel (NewDocumentButton) exposed
        //    directly in TextEdit's AXWindows with AXIdentifier="open-panel".
        let textedit_open_panel = HostAxPanelAttachment {
            actual_pid_bundle_id: Some(SAVE_PANEL_SERVICE_BUNDLE.into()),
            admitted_sheet_parent: None,
            actual_sheet_parent: None,
            host_window_has_attached_sheet: false,
            admitted_is_host_ax_panel_window: true,
        };
        assert!(is_attached_xpc_panel_with_ax(
            100,
            75690,
            200,
            None,
            &textedit_open_panel,
        ));
        assert!(is_attached_xpc_panel_with_ax(
            100,
            75690,
            200,
            Some(75690),
            &textedit_open_panel,
        ));

        // 4. NEGATIVE: Frontmost admitted_pid (even when it has its OWN sheet
        //    75693) must NEVER admit an unrelated app's XPC sheet 99999!
        let unrelated_xpc_sheet = HostAxPanelAttachment {
            actual_pid_bundle_id: Some(SAVE_PANEL_SERVICE_BUNDLE.into()),
            admitted_sheet_parent: None,
            actual_sheet_parent: None,
            host_window_has_attached_sheet: true,
            admitted_is_host_ax_panel_window: false,
        };
        assert!(!is_attached_xpc_panel_with_ax(
            100,
            75688,
            200,
            Some(99999),
            &unrelated_xpc_sheet,
        ));
        // Trying to admit unrelated sheet 99999 directly under host pid 100 fails
        // even at the PID check because 99999 is not in pid 100's AX tree.
        let unrelated_direct = HostAxPanelAttachment {
            actual_pid_bundle_id: Some(SAVE_PANEL_SERVICE_BUNDLE.into()),
            admitted_sheet_parent: None,
            actual_sheet_parent: None,
            host_window_has_attached_sheet: false,
            admitted_is_host_ax_panel_window: false,
        };
        assert!(!is_attached_xpc_panel_with_ax(
            100,
            99999,
            200,
            None,
            &unrelated_direct,
        ));
        assert!(!is_attached_xpc_panel_with_ax(
            100,
            99999,
            200,
            Some(99999),
            &unrelated_direct,
        ));

        // 5. NEGATIVE: Spoofed app_name ("Open and Save Panel Service") with a
        //    non-Apple or missing bundle ID is ALWAYS rejected, even if AX
        //    sheet fields were populated.
        for bad_bundle in [
            None,
            Some("com.evil.OpenAndSavePanelService".to_owned()),
            Some("Open and Save Panel Service".to_owned()),
        ] {
            let spoofed = HostAxPanelAttachment {
                actual_pid_bundle_id: bad_bundle.clone(),
                admitted_sheet_parent: Some(75688),
                actual_sheet_parent: Some(75688),
                host_window_has_attached_sheet: true,
                admitted_is_host_ax_panel_window: true,
            };
            assert!(
                !is_attached_xpc_panel_with_ax(100, 75693, 200, None, &spoofed),
                "spoofed bundle {bad_bundle:?} must be rejected at PID stage"
            );
            assert!(
                !is_attached_xpc_panel_with_ax(100, 75693, 200, Some(75693), &spoofed),
                "spoofed bundle {bad_bundle:?} must be rejected at window stage"
            );
        }

        // 6. NEGATIVE: Overlapping background XPC sheet owned by another app
        //    (parent in another app's AX tree, or attached to a DIFFERENT window
        //    75600 of pid 100) is rejected.
        let different_host_window = HostAxPanelAttachment {
            actual_pid_bundle_id: Some(SAVE_PANEL_SERVICE_BUNDLE.into()),
            admitted_sheet_parent: None,
            actual_sheet_parent: Some(75600),
            host_window_has_attached_sheet: false,
            admitted_is_host_ax_panel_window: false,
        };
        assert!(!is_attached_xpc_panel_with_ax(
            100,
            75688,
            200,
            Some(75693),
            &different_host_window,
        ));
    }

    #[test]
    fn safe_folder_and_plain_filename_are_allowed() {
        let home = home();
        assert_eq!(
            evaluate_save_panel_guard(
                Some(Path::new("/Users/alice/Documents/Exports")),
                Some("summary.txt"),
                &home,
                SavePanelAction::Click {
                    ax_identifier: Some("OKButton"),
                    is_double_click: false,
                }
            ),
            SavePanelDecision::Allow
        );
    }

    #[test]
    fn refusal_payload_carries_structured_code_and_effect_started_false() {
        let result = save_panel_refusal("protected_folder", "blocked");
        assert_eq!(result.is_error, Some(true));
        assert_eq!(result.disposition, Some(ErrorDisposition::NOT_DELIVERED));
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["status"], "refused");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["effect_started"], false);
        assert_eq!(structured["dispatched"], false);
        assert_eq!(structured["code"], SAVE_PANEL_RESTRICTED);
        assert_eq!(structured["refusal"]["code"], SAVE_PANEL_RESTRICTED);
        assert_eq!(structured["refusal"]["category"], "protected_folder");
        assert_eq!(structured["refusal"]["effect_started"], false);
    }

    #[test]
    fn file_url_decodes_local_paths() {
        assert_eq!(
            parse_file_url_to_path("file:///Users/alice/My%20Documents/"),
            Some(PathBuf::from("/Users/alice/My Documents/"))
        );
        assert_eq!(
            parse_file_url_to_path("file://localhost/Users/alice/Documents"),
            Some(PathBuf::from("/Users/alice/Documents"))
        );
        assert_eq!(parse_file_url_to_path("https://example.com/a"), None);
    }

    fn test_window(
        window_id: u32,
        pid: i32,
        app_name: &str,
        bounds: (f64, f64, f64, f64),
        layer: i32,
        z_index: usize,
    ) -> crate::windows::WindowInfo {
        let (x, y, width, height) = bounds;
        crate::windows::WindowInfo {
            window_id,
            pid,
            app_name: app_name.into(),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x,
                y,
                width,
                height,
            },
            layer,
            z_index: Some(z_index),
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
        }
    }

    #[test]
    fn guard_target_action_cross_scans_xpc_save_panel_attached_to_host_app() {
        let host_pid = 500;
        let host_wid = 10;
        let xpc_pid = 900;
        let xpc_wid = 20;
        let other_pid = 600;
        let other_wid = 30;
        let home = home();

        let windows = vec![
            // XPC sheet sitting over the host document window (higher z_index = in front).
            test_window(
                xpc_wid,
                xpc_pid,
                "Open and Save Panel Service",
                (120.0, 100.0, 500.0, 350.0),
                0,
                10,
            ),
            // Sandboxed host document window behind its sheet.
            test_window(
                host_wid,
                host_pid,
                "TextEdit",
                (100.0, 80.0, 700.0, 500.0),
                0,
                9,
            ),
            // Unrelated background app far away on screen.
            test_window(
                other_wid,
                other_pid,
                "Calculator",
                (950.0, 600.0, 250.0, 300.0),
                0,
                5,
            ),
        ];

        let is_xpc_panel = |w: &crate::windows::WindowInfo| {
            crate::windows::is_open_or_save_panel_window_with(w, |pid| {
                (pid == xpc_pid).then(|| SAVE_PANEL_SERVICE_BUNDLE.to_string())
            })
        };

        // Even when probe_ax_panel(host_pid) misses the out-of-process XPC sheet
        // (direct_probe returns None), targeting (host_pid, host_wid) must cross-scan
        // the XPC panel window and fail closed.
        let err = guard_target_action_with(
            host_pid,
            Some(host_wid),
            SavePanelAction::Click {
                ax_identifier: Some("OKButton"),
                is_double_click: false,
            },
            &home,
            |_, _| None,
            || windows.clone(),
            || Some(other_pid),
            is_xpc_panel,
            |_, _| LivePanelContext {
                panel_dir: None,
                proposed_filename: None,
            },
        )
        .expect_err("attached XPC save panel sheet must refuse fail-closed");
        assert_eq!(err.is_error, Some(true));
        let structured = err.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], SAVE_PANEL_RESTRICTED);
        assert_eq!(structured["refusal"]["category"], "unreadable_panel_folder");
        assert_eq!(structured["effect_started"], false);

        // Standalone non-overlapping XPC save panel while host_pid is frontmost must
        // also refuse fail-closed when targeting host_pid.
        let standalone_windows = vec![
            test_window(
                xpc_wid,
                xpc_pid,
                "Open and Save Panel Service",
                (850.0, 100.0, 500.0, 350.0),
                0,
                10,
            ),
            test_window(
                host_wid,
                host_pid,
                "TextEdit",
                (50.0, 80.0, 400.0, 300.0),
                0,
                9,
            ),
        ];
        let front_err = guard_target_action_with(
            host_pid,
            Some(host_wid),
            SavePanelAction::PressKey {
                key: "Return",
                modifiers: &[],
            },
            &home,
            |_, _| None,
            || standalone_windows,
            || Some(host_pid),
            is_xpc_panel,
            |_, _| LivePanelContext {
                panel_dir: Some(PathBuf::from("/Users/alice/.ssh")),
                proposed_filename: Some("id_rsa".into()),
            },
        )
        .expect_err("frontmost host app with XPC save panel must refuse");
        let front_structured = front_err.structured_content.expect("structured refusal");
        assert_eq!(front_structured["code"], SAVE_PANEL_RESTRICTED);
        assert_eq!(front_structured["refusal"]["category"], "protected_folder");

        // Unrelated non-frontmost, non-overlapping background app is not falsely refused.
        let unrelated = guard_target_action_with(
            other_pid,
            Some(other_wid),
            SavePanelAction::Click {
                ax_identifier: None,
                is_double_click: false,
            },
            &home,
            |_, _| None,
            || windows,
            || Some(host_pid),
            is_xpc_panel,
            |_, _| LivePanelContext {
                panel_dir: None,
                proposed_filename: None,
            },
        );
        assert!(unrelated.is_ok(), "unrelated background app must stay allowed");
    }

    #[test]
    fn right_click_and_drag_inside_save_panel_are_always_refused() {
        let home = home();
        let safe_dir = Some(Path::new("/Users/alice/Documents"));
        assert!(matches!(
            evaluate_save_panel_guard(safe_dir, Some("notes.txt"), &home, SavePanelAction::RightClick),
            SavePanelDecision::Refuse {
                category: "panel_right_click",
                ..
            }
        ));
        assert!(matches!(
            evaluate_save_panel_guard(safe_dir, Some("notes.txt"), &home, SavePanelAction::Drag),
            SavePanelDecision::Refuse {
                category: "panel_drag",
                ..
            }
        ));
    }
}
