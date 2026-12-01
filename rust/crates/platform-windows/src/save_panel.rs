// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Guard destinations in Windows file dialogs.

use crate::input_refusal::InputRefused;

/// The input a tool is about to send, as far as the file-dialog guard needs.
#[derive(Debug, Clone, Copy)]
pub enum DialogInput<'a> {
    /// A click (`double` for a double click). `screen_point` is the physical
    /// screen pixel when known. Only a hit test at that point can show the
    /// click lands on the dialog's own Cancel button; an element's
    /// AutomationId is not proof.
    Click {
        screen_point: Option<(i32, i32)>,
        double: bool,
    },
    /// A key press with its modifiers.
    Key {
        key: &'a str,
        modifiers: &'a [String],
    },
    /// A key chord as the caller listed it, modifiers and keys together.
    Hotkey { keys: &'a [String] },
    /// Text typed into the focused control. In the file-name box it extends
    /// or becomes the destination, and a line break commits it.
    TypeText { text: &'a str },
    /// A value written through UI Automation. In the file-name box it
    /// replaces the destination.
    SetValue { value: &'a str },
    /// Any other input that can change the dialog without naming a
    /// destination: a right click, a drag, a scroll or a menu command.
    Generic,
}

#[derive(Debug)]
pub struct DialogFacts<'a> {
    pub input: &'a DialogInput<'a>,
    pub cancel_hit: bool,
    pub item_list_hit: bool,
}

#[derive(Debug)]
pub struct DialogState {
    pub folder: String,
    pub filename: String,
}

#[derive(Debug)]
pub struct KnownFolders {
    pub windows: String,
    pub startup: String,
    pub common_startup: String,
}

fn refusal(reason: &'static str) -> InputRefused {
    InputRefused::new(
        crate::input_refusal::SAVE_PANEL_RESTRICTED,
        reason,
        "This file dialog destination cannot be safely used. Nothing was sent.",
    )
}

fn is_ctrl(modifier: &str) -> bool {
    modifier.eq_ignore_ascii_case("ctrl") || modifier.eq_ignore_ascii_case("control")
}

fn is_shift(modifier: &str) -> bool {
    modifier.eq_ignore_ascii_case("shift")
}

/// Whether a chord pastes the clipboard. Pasted text cannot be checked
/// before it lands in the file-name box, so a paste into a file dialog is
/// refused.
fn is_paste<'k>(key: &str, mut modifiers: impl Iterator<Item = &'k str> + Clone) -> bool {
    (key.eq_ignore_ascii_case("v") && modifiers.clone().any(is_ctrl))
        || ((key.eq_ignore_ascii_case("insert") || key.eq_ignore_ascii_case("ins"))
            && modifiers.any(is_shift))
}

fn is_modifier(key: &str) -> bool {
    [
        "ctrl", "control", "shift", "alt", "win", "super", "meta", "cmd", "command",
    ]
    .iter()
    .any(|m| key.eq_ignore_ascii_case(m))
}

fn chord_pastes(input: &DialogInput<'_>) -> bool {
    match input {
        DialogInput::Key { key, modifiers } => is_paste(key, modifiers.iter().map(String::as_str)),
        DialogInput::Hotkey { keys } => {
            let modifiers = keys.iter().map(String::as_str).filter(|k| is_modifier(k));
            keys.iter()
                .filter(|k| !is_modifier(k))
                .any(|key| is_paste(key, modifiers.clone()))
        }
        _ => false,
    }
}

/// Whether typed text can commit the dialog itself: Enter commits, and Tab
/// moves focus to a button that a later character can press. The name the
/// box would hold at that moment depends on the caret, the selection and
/// autocomplete, none of which can be checked first, so such text is
/// refused. Typing the name and then pressing Enter works: the key press is
/// checked against the name actually in the box.
fn text_commits(input: &DialogInput<'_>) -> bool {
    matches!(input, DialogInput::TypeText { text } if text.contains(['\r', '\n', '\t']))
}

/// A single click. A double or triple click into a file dialog is refused
/// outright: if its first click closes the dialog (on Save, Open or Cancel,
/// wherever the element has scrolled to), the next lands on whatever window
/// is exposed, which nothing has checked.
fn is_single_click(input: &DialogInput<'_>) -> bool {
    matches!(input, DialogInput::Click { double: false, .. })
}

/// Whether this input can commit the dialog (save or open its destination).
/// Edits that cannot commit stay allowed while the name is still incomplete,
/// so a prefilled or half-typed name without an extension can be finished.
/// `click_misses_commit_targets`: a hit test showed a single click lands on
/// a control that cannot commit ([`click_cannot_commit`]).
pub fn may_commit(input: &DialogInput<'_>, click_misses_commit_targets: bool) -> bool {
    let commits = |key: &str| {
        ["enter", "return", "space", "spacebar"]
            .iter()
            .any(|name| key.eq_ignore_ascii_case(name))
            // Alt chords reach button accelerators such as Save.
            || key.eq_ignore_ascii_case("alt")
    };
    match input {
        DialogInput::Click { double, .. } => *double || !click_misses_commit_targets,
        DialogInput::Key { key, modifiers } => {
            commits(key) || modifiers.iter().any(|modifier| commits(modifier))
        }
        DialogInput::Hotkey { keys } => keys.iter().any(|key| commits(key)),
        DialogInput::TypeText { text } => text.contains(['\r', '\n']),
        DialogInput::SetValue { .. } => false,
        DialogInput::Generic => true,
    }
}

/// The file names a committing input would commit: the current name, or for
/// typed text with a line break, the text before it (appended to the current
/// name or replacing a selection).
pub fn committed_names(input: &DialogInput<'_>, current: &str) -> Vec<String> {
    if let DialogInput::TypeText { text } = input {
        let first = text.split(['\r', '\n']).next().unwrap_or("").trim();
        if !first.is_empty() {
            return vec![format!("{current}{first}"), first.to_owned()];
        }
    }
    vec![current.to_owned()]
}

/// Controls a click cannot commit through: the name and file-type boxes, the
/// navigation tree, toolbars (the address bar), labels and scroll bars. Any
/// button or other control may save or open, whatever its id.
pub fn click_cannot_commit(class: &str) -> bool {
    matches!(
        class,
        "Edit"
            | "ComboBox"
            | "ComboBoxEx32"
            | "SysTreeView32"
            | "ToolbarWindow32"
            | "Static"
            | "ScrollBar"
    )
}

fn is_plain_escape(input: &DialogInput<'_>) -> bool {
    match input {
        DialogInput::Key { key, modifiers } => {
            modifiers.is_empty()
                && (key.eq_ignore_ascii_case("escape") || key.eq_ignore_ascii_case("esc"))
        }
        DialogInput::Hotkey { keys } => {
            keys.len() == 1
                && (keys[0].eq_ignore_ascii_case("escape") || keys[0].eq_ignore_ascii_case("esc"))
        }
        _ => false,
    }
}

/// Every file name the dialog may commit once this input lands: the name
/// already in the box, and for typed or written text the names it produces.
/// Typed text may be appended to the current name or replace a selection;
/// a tab or line break moves on, so each piece is checked on its own too.
pub fn candidate_names(input: &DialogInput<'_>, current: &str) -> Vec<String> {
    let mut candidates = vec![current.to_owned()];
    match input {
        DialogInput::TypeText { text } => {
            let mut pieces = text
                .split(['\r', '\n', '\t'])
                .map(str::trim)
                .filter(|piece| !piece.is_empty());
            if let Some(first) = pieces.next() {
                candidates.push(format!("{current}{first}"));
                candidates.push(first.to_owned());
            }
            candidates.extend(pieces.map(str::to_owned));
        }
        DialogInput::SetValue { value } => {
            let value = value.trim();
            if !value.is_empty() {
                candidates.push(value.to_owned());
            }
        }
        _ => {}
    }
    candidates.dedup();
    candidates
}

/// Whether the deepest window under a click is the dialog's own Cancel
/// button. A container inside the dialog may carry any control id, so only
/// a button that is a direct child of the dialog counts.
pub fn is_dialog_cancel_button(
    hit_is_root: bool,
    control_id: i32,
    class: &str,
    parent_is_root: bool,
) -> bool {
    !hit_is_root && control_id == 2 && class == "Button" && parent_is_root
}

fn normalize(path: &str) -> Result<String, &'static str> {
    let mut p = path.replace('/', "\\");
    if p.contains('%') {
        return Err("environment_variable");
    }
    if p.to_ascii_lowercase().starts_with("\\\\?\\") {
        let rest = &p[4..];
        if rest.len() >= 3
            && rest.as_bytes()[0].is_ascii_alphabetic()
            && rest.as_bytes()[1] == b':'
            && rest.as_bytes()[2] == b'\\'
        {
            p = rest.to_owned();
        } else {
            return Err("network_or_device_path");
        }
    }
    if p.starts_with("\\\\") {
        return Err("network_or_device_path");
    }
    let bytes = p.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
        return Err("invalid_path");
    }
    if p[2..].contains(':') {
        return Err("alternate_stream");
    }
    let mut parts: Vec<&str> = Vec::new();
    for segment in p[3..].split('\\') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            parts.pop();
            continue;
        }
        let segment = segment.trim_end_matches(['.', ' ']);
        if segment.is_empty() {
            return Err("invalid_path");
        }
        if segment
            .as_bytes()
            .windows(2)
            .any(|w| w[0] == b'~' && w[1].is_ascii_digit())
        {
            return Err("short_name");
        }
        parts.push(segment);
    }
    let mut result = format!("{}:\\", (bytes[0] as char).to_ascii_lowercase());
    result.push_str(&parts.join("\\").to_lowercase());
    Ok(result)
}

fn names(text: &str) -> Option<Vec<&str>> {
    let text = text.trim();
    if !text.starts_with('"') {
        return Some(vec![text]);
    }
    let mut rest = text;
    let mut result = Vec::new();
    while !rest.trim_start().is_empty() {
        rest = rest.trim_start().strip_prefix('"')?;
        let end = rest.find('"')?;
        result.push(&rest[..end]);
        rest = &rest[end + 1..];
    }
    Some(result)
}

const RESTRICTED_EXTENSIONS: &[&str] = &[
    "bat", "cmd", "ps1", "psm1", "vbs", "vbe", "wsf", "hta", "lnk", "url", "scf", "exe", "com",
    "scr", "pif", "msi", "reg", "js", "jse", "wsh", "msc", "cpl", "msp", "inf",
];

/// Folders anywhere on a path that hold credentials or run code on their
/// own: SSH, GnuPG, cloud and cluster credentials.
const SENSITIVE_FOLDERS: &[&str] = &[".ssh", ".gnupg", ".aws", ".kube"];

/// Adjacent path segments that run code or change tool behavior when a file
/// lands there: git hooks and config, and PowerShell profiles.
const SENSITIVE_PAIRS: &[(&str, &str)] = &[
    (".git", "hooks"),
    (".git", "config"),
    ("documents", "windowspowershell"),
    ("documents", "powershell"),
];

/// Whether a normalized (lowercase, backslash) path lies in a sensitive
/// user folder.
fn in_sensitive_folder(normalized: &str) -> bool {
    let segments: Vec<&str> = normalized
        .get(3..)
        .unwrap_or("")
        .split('\\')
        .filter(|s| !s.is_empty())
        .collect();
    segments.iter().any(|s| SENSITIVE_FOLDERS.contains(s))
        || segments
            .windows(2)
            .any(|pair| SENSITIVE_PAIRS.contains(&(pair[0], pair[1])))
}

fn final_path(path: &str) -> Result<String, &'static str> {
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    if path
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case("UNC\\"))
    {
        return Err("network_or_device_path");
    }
    normalize(path)
}

fn join_resolved_parent(parent: &str, name: &str) -> Result<String, &'static str> {
    let parent = final_path(parent)?;
    normalize(&format!("{}\\{}", parent.trim_end_matches('\\'), name))
}

fn destination_path(folder: &str, name: &str) -> String {
    let name = name.replace('/', "\\");
    if name.starts_with('\\') || (name.len() >= 2 && name.as_bytes()[1] == b':') {
        name
    } else {
        format!("{folder}\\{name}")
    }
}

fn filter_has_restricted_extension(filter: &str) -> bool {
    filter.split("*.").skip(1).any(|part| {
        let extension: String = part
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        RESTRICTED_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
    })
}

fn check_file_type(filter: Option<&str>, filename: &str) -> Result<(), InputRefused> {
    let names = names(filename).ok_or_else(|| refusal("folder_unreadable"))?;
    for name in names.iter().filter(|name| !name.is_empty()) {
        let last = name
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("")
            .trim_end_matches(['.', ' ']);
        if !last
            .rsplit_once('.')
            .is_some_and(|(_, ext)| !ext.is_empty())
        {
            return Err(refusal("restricted_destination").with("rule", "extension_required"));
        }
    }
    if names.iter().any(|name| !name.is_empty())
        && filter.is_some_and(filter_has_restricted_extension)
    {
        return Err(refusal("restricted_destination").with("rule", "restricted_file_type"));
    }
    Ok(())
}

/// The extension and file-type rules for one committed name. A name that is
/// an existing folder navigates into it instead of saving, so only the folder
/// rules (checked separately) apply to it.
fn check_committed_name(
    filter: Option<&str>,
    name: &str,
    existing_directory: bool,
) -> Result<(), InputRefused> {
    if existing_directory {
        return Ok(());
    }
    check_file_type(filter, name)
}

#[derive(Debug, PartialEq, Eq)]
enum DestinationAttributes {
    Exists,
    Missing,
    Unverifiable,
}

fn classify_destination_attributes(error: Option<u32>) -> DestinationAttributes {
    match error {
        None => DestinationAttributes::Exists,
        Some(2 | 3) => DestinationAttributes::Missing,
        Some(_) => DestinationAttributes::Unverifiable,
    }
}

fn restricted(path: &str, folders: &KnownFolders) -> Result<String, (&'static str, String)> {
    let normalized = normalize(path).map_err(|rule| (rule, path.to_owned()))?;
    for folder in [&folders.windows, &folders.startup, &folders.common_startup] {
        let base = normalize(folder).map_err(|_| ("known_folders_unavailable", path.to_owned()))?;
        if normalized == base
            || normalized
                .strip_prefix(&base)
                .is_some_and(|suffix| suffix.starts_with('\\'))
        {
            return Err(("protected_folder", normalized));
        }
    }
    if in_sensitive_folder(&normalized) {
        return Err(("sensitive_folder", normalized));
    }
    let name = normalized.rsplit('\\').next().unwrap_or("");
    let ext = name.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    if RESTRICTED_EXTENSIONS.contains(&ext) {
        return Err(("restricted_extension", normalized));
    }
    Ok(normalized)
}

pub fn decide(
    input: &DialogFacts<'_>,
    state: Option<&DialogState>,
    folders: Option<&KnownFolders>,
) -> Result<(), InputRefused> {
    // Only a hit test that found the dialog's own Cancel button exempts a
    // click; an element's AutomationId alone is not proof.
    if is_single_click(input.input) && input.cancel_hit {
        return Ok(());
    }
    if is_plain_escape(input.input) {
        return Ok(());
    }
    if matches!(input.input, DialogInput::Click { double: true, .. }) && input.item_list_hit {
        return Err(refusal("item_list_double_click"));
    }
    if matches!(input.input, DialogInput::Click { double: true, .. }) {
        return Err(refusal("multi_click"));
    }
    if chord_pastes(input.input) {
        return Err(refusal("paste_unverified"));
    }
    if text_commits(input.input) {
        return Err(refusal("text_commits"));
    }
    let state = state.ok_or_else(|| refusal("folder_unreadable"))?;
    if state.folder.trim().is_empty() {
        return Err(refusal("folder_unreadable"));
    }
    let folders = folders.ok_or_else(|| refusal("known_folders_unavailable"))?;
    for candidate in candidate_names(input.input, &state.filename) {
        let names = names(&candidate).ok_or_else(|| refusal("folder_unreadable"))?;
        for name in names {
            let path = destination_path(&state.folder, name);
            if let Err((rule, normalized)) = restricted(&path, folders) {
                if rule == "known_folders_unavailable" {
                    return Err(refusal(rule));
                }
                return Err(refusal("restricted_destination")
                    .with("path", normalized)
                    .with("rule", rule));
            }
        }
    }
    Ok(())
}

/// Whether `hwnd`'s top-level window is a file dialog, by the same test as
/// [`refuse_input`]. A window whose class cannot be read counts as one.
#[cfg(target_os = "windows")]
pub fn is_file_dialog(hwnd: u64) -> bool {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, GetAncestor, GetClassNameW, GetDlgCtrlID, GA_ROOT,
    };
    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
        (*(data.0 as *mut Vec<HWND>)).push(hwnd);
        BOOL(1)
    }
    unsafe fn class(hwnd: HWND) -> String {
        let mut buf = [0u16; 256];
        let n = GetClassNameW(hwnd, &mut buf).max(0) as usize;
        String::from_utf16_lossy(&buf[..n])
    }
    unsafe {
        let root = GetAncestor(HWND(hwnd as usize as *mut _), GA_ROOT);
        if root.0.is_null() {
            return true;
        }
        let root_class = class(root);
        if root_class.is_empty() {
            return true;
        }
        if root_class != "#32770" {
            return false;
        }
        let mut children = Vec::new();
        let _ = EnumChildWindows(
            Some(root),
            Some(collect),
            LPARAM(&mut children as *mut _ as isize),
        );
        children.iter().any(|&child| {
            class(child) == "SHELLDLL_DefView" || [1148, 1152, 1120].contains(&GetDlgCtrlID(child))
        })
    }
}

#[cfg(target_os = "windows")]
pub fn refuse_input(hwnd: u64, input: &DialogInput<'_>) -> Result<(), InputRefused> {
    use windows::core::{BOOL, GUID, PCWSTR};
    use windows::Win32::Foundation::{CloseHandle, GetLastError, HWND, LPARAM, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, GetFileAttributesW, GetFinalPathNameByHandleW, FILE_ATTRIBUTE_DIRECTORY,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_NAME_NORMALIZED, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, GETFINALPATHNAMEBYHANDLE_FLAGS, INVALID_FILE_ATTRIBUTES, OPEN_EXISTING,
        VOLUME_NAME_DOS,
    };
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{
        FOLDERID_CommonStartup, FOLDERID_Startup, FOLDERID_Windows, SHGetKnownFolderPath,
        KF_FLAG_DEFAULT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        ChildWindowFromPointEx, EnumChildWindows, GetAncestor, GetClassNameW, GetDlgCtrlID,
        GetParent, SendMessageTimeoutW, CB_GETCOUNT, CB_GETCURSEL, CB_GETLBTEXT, CB_GETLBTEXTLEN,
        CWP_SKIPINVISIBLE, CWP_SKIPTRANSPARENT, GA_ROOT, SMTO_ABORTIFHUNG, WM_GETTEXT,
    };

    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
        (*(data.0 as *mut Vec<HWND>)).push(hwnd);
        BOOL(1)
    }
    unsafe fn class(hwnd: HWND) -> String {
        let mut buf = [0u16; 256];
        let n = GetClassNameW(hwnd, &mut buf).max(0) as usize;
        String::from_utf16_lossy(&buf[..n])
    }
    // The deepest visible, hit-testable window of `root` under a screen
    // point, or None when the point reaches another top-level window first.
    // Invisible and click-through windows are skipped the way the system
    // skips them for mouse input.
    unsafe fn hit_in(root: HWND, x: i32, y: i32) -> Option<HWND> {
        let (top, _, _) = crate::input::uipi::click_recipient(x, y);
        if top != root.0 as u64 {
            return None;
        }
        let mut current = root;
        loop {
            let mut point = POINT { x, y };
            if !ScreenToClient(current, &mut point).as_bool() {
                return Some(current);
            }
            let child =
                ChildWindowFromPointEx(current, point, CWP_SKIPINVISIBLE | CWP_SKIPTRANSPARENT);
            if child.0.is_null() || child == current {
                return Some(current);
            }
            current = child;
        }
    }
    unsafe fn text(hwnd: HWND) -> Option<String> {
        let mut buf = vec![0u16; 32768];
        let mut count = 0usize;
        let result = SendMessageTimeoutW(
            hwnd,
            WM_GETTEXT,
            WPARAM(buf.len()),
            LPARAM(buf.as_mut_ptr() as isize),
            SMTO_ABORTIFHUNG,
            200,
            Some(&mut count),
        );
        if result.0 == 0 || count >= buf.len() - 1 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..count]))
    }
    unsafe fn known(id: &GUID) -> Option<String> {
        let ptr = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let value = ptr.to_string().ok();
        CoTaskMemFree(Some(ptr.0.cast()));
        value
    }
    unsafe fn is_existing_directory(path: &str) -> bool {
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let attributes = GetFileAttributesW(PCWSTR(wide.as_ptr()));
        attributes != INVALID_FILE_ATTRIBUTES && attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0
    }
    unsafe fn resolve_directory(path: &str) -> Option<String> {
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = CreateFileW(
            PCWSTR(wide.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
        .ok()?;
        let mut buf = vec![0u16; 32768];
        let len = GetFinalPathNameByHandleW(
            handle,
            &mut buf,
            GETFINALPATHNAMEBYHANDLE_FLAGS(FILE_NAME_NORMALIZED.0 | VOLUME_NAME_DOS.0),
        ) as usize;
        let _ = CloseHandle(handle);
        if len == 0 || len >= buf.len() {
            return None;
        }
        String::from_utf16(&buf[..len]).ok()
    }
    unsafe fn send(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> Option<isize> {
        let mut result = 0usize;
        let ok = SendMessageTimeoutW(
            hwnd,
            msg,
            WPARAM(wparam),
            LPARAM(lparam),
            SMTO_ABORTIFHUNG,
            200,
            Some(&mut result),
        );
        (ok.0 != 0).then_some(result as isize)
    }
    unsafe fn combo_item(hwnd: HWND, index: usize) -> Option<String> {
        let len = usize::try_from(send(hwnd, CB_GETLBTEXTLEN, index, 0)?).ok()?;
        if len >= 32767 {
            return None;
        }
        let mut buf = vec![0u16; 32768];
        let copied =
            usize::try_from(send(hwnd, CB_GETLBTEXT, index, buf.as_mut_ptr() as isize)?).ok()?;
        if copied > len {
            return None;
        }
        String::from_utf16(&buf[..copied]).ok()
    }
    unsafe fn selected_filter(hwnd: HWND) -> Option<String> {
        let index = usize::try_from(send(hwnd, CB_GETCURSEL, 0, 0)?).ok()?;
        combo_item(hwnd, index)
    }
    unsafe fn looks_like_filter(hwnd: HWND) -> bool {
        let count = send(hwnd, CB_GETCOUNT, 0, 0)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0);
        (0..count.min(100))
            .any(|i| combo_item(hwnd, i).is_some_and(|s| s.contains("(*.") && s.contains(')')))
    }
    unsafe fn path_in_label(label: &str) -> Option<&str> {
        label.char_indices().find_map(|(i, _)| {
            let tail = &label[i..];
            let b = tail.as_bytes();
            (tail.starts_with("\\\\")
                || (b.len() >= 3
                    && b[0].is_ascii_alphabetic()
                    && b[1] == b':'
                    && (b[2] == b'\\' || b[2] == b'/')))
                .then_some(tail)
        })
    }
    unsafe {
        let root = GetAncestor(HWND(hwnd as usize as *mut _), GA_ROOT);
        if root.0.is_null() {
            return Err(refusal("folder_unreadable"));
        }
        let root_class = class(root);
        if root_class.is_empty() {
            return Err(refusal("folder_unreadable"));
        }
        if root_class != "#32770" {
            return Ok(());
        }
        let mut children = Vec::new();
        let _ = EnumChildWindows(
            Some(root),
            Some(collect),
            LPARAM(&mut children as *mut _ as isize),
        );
        if !children.iter().any(|&child| {
            class(child) == "SHELLDLL_DefView" || [1148, 1152, 1120].contains(&GetDlgCtrlID(child))
        }) {
            return Ok(());
        }
        let mut cancel_hit = false;
        let mut item_list_hit = false;
        let mut click_misses_commit_targets = false;
        if let DialogInput::Click {
            screen_point: Some((x, y)),
            ..
        } = input
        {
            if let Some(first) = hit_in(root, *x, *y) {
                let mut hit = first;
                while !hit.0.is_null() && hit != root {
                    item_list_hit |= GetDlgCtrlID(hit) == 1120 || class(hit) == "SHELLDLL_DefView";
                    hit = GetParent(hit).unwrap_or_default();
                }
                cancel_hit = is_dialog_cancel_button(
                    first == root,
                    GetDlgCtrlID(first),
                    &class(first),
                    GetParent(first).ok() == Some(root),
                );
                if item_list_hit && is_single_click(input) {
                    // A click on an item can open it (the shell's single-click
                    // setting, or an accessibility Invoke of the item), which
                    // commits a name the guard has not seen. Typing the name
                    // into the name box works and is checked.
                    return Err(refusal("item_list_click"));
                }
                click_misses_commit_targets = click_cannot_commit(&class(first));
            }
        }
        let facts = DialogFacts {
            input,
            cancel_hit,
            item_list_hit,
        };
        // Check unconditional exits before querying any dialog text.
        if (cancel_hit && is_single_click(input)) || is_plain_escape(input) {
            return Ok(());
        }
        if matches!(input, DialogInput::Click { double: true, .. }) && item_list_hit {
            return Err(refusal("item_list_double_click"));
        }
        if matches!(input, DialogInput::Click { double: true, .. }) {
            return Err(refusal("multi_click"));
        }
        if chord_pastes(input) {
            return Err(refusal("paste_unverified"));
        }
        if text_commits(input) {
            return Err(refusal("text_commits"));
        }
        let folder = children
            .iter()
            .filter(|&&w| class(w) == "ToolbarWindow32")
            .find_map(|&w| {
                let label = text(w)?;
                path_in_label(&label).map(str::to_owned)
            });
        let edit = children
            .iter()
            .copied()
            .find(|&w| GetDlgCtrlID(w) == 1152 && class(w) == "Edit")
            .or_else(|| {
                children.iter().copied().find(|&w| {
                    class(w) == "Edit" && GetParent(w).ok().is_some_and(|p| GetDlgCtrlID(p) == 1148)
                })
            });
        let state = folder
            .zip(edit.and_then(|w| text(w)))
            .map(|(folder, filename)| DialogState { folder, filename });
        let folders = known(&FOLDERID_Windows)
            .zip(known(&FOLDERID_Startup))
            .zip(known(&FOLDERID_CommonStartup))
            .map(|((windows, startup), common_startup)| KnownFolders {
                windows,
                startup,
                common_startup,
            });
        decide(&facts, state.as_ref(), folders.as_ref())?;
        let state = state.as_ref().ok_or_else(|| refusal("folder_unreadable"))?;
        let folders = folders
            .as_ref()
            .ok_or_else(|| refusal("known_folders_unavailable"))?;
        let filter = children
            .iter()
            .copied()
            .find(|&w| class(w) == "ComboBox" && GetDlgCtrlID(w) == 1136)
            .or_else(|| {
                children
                    .iter()
                    .copied()
                    .find(|&w| class(w) == "ComboBox" && looks_like_filter(w))
            });
        let selected = filter.and_then(|w| selected_filter(w));
        let candidates = candidate_names(input, &state.filename);
        // The extension and file-type rules apply to what the input commits.
        if may_commit(input, click_misses_commit_targets) {
            for name in committed_names(input, &state.filename) {
                let directory = normalize(&destination_path(&state.folder, &name))
                    .is_ok_and(|path| is_existing_directory(&path));
                check_committed_name(selected.as_deref(), &name, directory)?;
            }
        }
        let resolve_known = |path: &str| resolve_directory(path).and_then(|p| final_path(&p).ok());
        let resolved_folders = KnownFolders {
            windows: resolve_known(&folders.windows)
                .ok_or_else(|| refusal("known_folders_unavailable"))?,
            startup: resolve_known(&folders.startup)
                .ok_or_else(|| refusal("known_folders_unavailable"))?,
            common_startup: resolve_known(&folders.common_startup)
                .ok_or_else(|| refusal("known_folders_unavailable"))?,
        };
        for candidate in &candidates {
            for name in names(candidate).ok_or_else(|| refusal("folder_unreadable"))? {
                let path = normalize(&destination_path(&state.folder, name))
                    .map_err(|_| refusal("folder_unreadable"))?;
                let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
                let attributes = GetFileAttributesW(PCWSTR(wide.as_ptr()));
                let error = (attributes == INVALID_FILE_ATTRIBUTES).then(|| GetLastError().0);
                let resolved = match classify_destination_attributes(error) {
                    DestinationAttributes::Unverifiable => {
                        return Err(
                            refusal("folder_unreadable").with("rule", "destination_unverifiable")
                        )
                    }
                    DestinationAttributes::Exists => {
                        // Hard links cannot be distinguished from ordinary files and are not covered.
                        let final_name = resolve_directory(&path).ok_or_else(|| {
                            refusal("folder_unreadable").with("rule", "destination_unverifiable")
                        })?;
                        final_path(&final_name).map_err(|rule| {
                            refusal("restricted_destination")
                                .with("path", final_name)
                                .with("rule", rule)
                        })?
                    }
                    DestinationAttributes::Missing => {
                        let (parent, leaf) = path
                            .rsplit_once('\\')
                            .ok_or_else(|| refusal("folder_unreadable"))?;
                        let parent = if parent.len() == 2 && parent.ends_with(':') {
                            format!("{parent}\\")
                        } else {
                            parent.to_owned()
                        };
                        let resolved = resolve_directory(&parent)
                            .ok_or_else(|| refusal("folder_unreadable"))?;
                        let resolved = join_resolved_parent(&resolved, leaf).map_err(|rule| {
                            refusal("restricted_destination")
                                .with("path", path.clone())
                                .with("rule", rule)
                        })?;
                        resolved
                    }
                };
                if let Err((rule, normalized)) = restricted(&resolved, &resolved_folders) {
                    return Err(refusal("restricted_destination")
                        .with("path", normalized)
                        .with("rule", rule));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn folders() -> KnownFolders {
        KnownFolders {
            windows: r"C:\Windows".into(),
            startup: r"C:\Users\u\Startup".into(),
            common_startup: r"C:\ProgramData\Startup".into(),
        }
    }
    fn check(folder: &str, filename: &str) -> Result<(), InputRefused> {
        let input = DialogInput::Key {
            key: "enter",
            modifiers: &[],
        };
        decide(
            &DialogFacts {
                input: &input,
                cancel_hit: false,
                item_list_hit: false,
            },
            Some(&DialogState {
                folder: folder.into(),
                filename: filename.into(),
            }),
            Some(&folders()),
        )
    }
    #[test]
    fn resolved_paths_strip_prefix_and_reject_network() {
        assert_eq!(
            final_path(r"\\?\C:\Users\u\Docs"),
            Ok(r"c:\users\u\docs".into())
        );
        assert_eq!(
            join_resolved_parent(r"\\?\C:\Users\u\Docs", "a.txt"),
            Ok(r"c:\users\u\docs\a.txt".into())
        );
        assert_eq!(
            final_path(r"\\?\UNC\srv\share"),
            Err("network_or_device_path")
        );
        assert_eq!(
            join_resolved_parent(r"\\?\C:\", "a.txt"),
            Ok(r"c:\a.txt".into())
        );
        assert!(restricted(
            &join_resolved_parent(r"\\?\C:\Windows", "a.txt").unwrap(),
            &folders()
        )
        .is_err());
    }
    #[test]
    fn selected_file_type_fails_closed() {
        for filter in [
            None,
            Some("All Files (*.*)"),
            Some("Applications"),
            Some("Programs (*.exe;*.com)"),
        ] {
            for name in ["a", "a.  ", r#""a.txt" "b""#] {
                let err = check_file_type(filter, name).unwrap_err();
                assert_eq!(err.reason, "restricted_destination");
                assert_eq!(err.detail["rule"], "extension_required");
            }
            assert!(check_file_type(filter, "").is_ok());
        }
        let err = check_file_type(Some("Programs (*.exe;*.com)"), "a.txt").unwrap_err();
        assert_eq!(err.detail["rule"], "restricted_file_type");
        assert!(check_file_type(Some("Applications"), "a.txt").is_ok());
        assert!(check_file_type(None, "a.txt").is_ok());
    }
    #[test]
    fn destination_attribute_errors_fail_closed() {
        assert_eq!(
            classify_destination_attributes(None),
            DestinationAttributes::Exists
        );
        for code in [2, 3] {
            assert_eq!(
                classify_destination_attributes(Some(code)),
                DestinationAttributes::Missing
            );
        }
        for code in [0, 5, 32, u32::MAX] {
            assert_eq!(
                classify_destination_attributes(Some(code)),
                DestinationAttributes::Unverifiable
            );
        }
    }
    #[test]
    fn destination_restrictions_cover_evasive_paths() {
        for name in [
            r"C:/Windows/System32/a.txt",
            r"C:\Users\u\Documents\..\Startup\a.txt",
            "x.bat.",
            "X.PS1",
            r#""a.txt" "b.bat""#,
            r"%APPDATA%\x",
            "a.txt:evil",
            r"C:\PROGRA~1\x",
            r"\\?\C:\Windows\x",
            r"\\server\share\x",
            r"\\.\device",
        ] {
            assert!(check(r"C:\Users\u\Documents", name).is_err(), "{name}");
        }
        assert!(check(r"C:\Users\u\Documents", "report.txt").is_ok());
    }
    #[test]
    fn cancel_and_escape_remain_available() {
        let pointed_cancel = DialogInput::Click {
            screen_point: Some((10, 10)),
            double: false,
        };
        assert!(decide(
            &DialogFacts {
                input: &pointed_cancel,
                cancel_hit: true,
                item_list_hit: false
            },
            Some(&DialogState {
                folder: r"C:\Windows".into(),
                filename: "bad.exe".into()
            }),
            Some(&folders())
        )
        .is_ok());
        let esc = DialogInput::Key {
            key: "ESC",
            modifiers: &[],
        };
        assert!(decide(
            &DialogFacts {
                input: &esc,
                cancel_hit: false,
                item_list_hit: false
            },
            None,
            None
        )
        .is_ok());
        let modifiers = vec!["shift".to_string()];
        let modified = DialogInput::Key {
            key: "esc",
            modifiers: &modifiers,
        };
        assert_eq!(
            decide(
                &DialogFacts {
                    input: &modified,
                    cancel_hit: false,
                    item_list_hit: false
                },
                None,
                None
            )
            .unwrap_err()
            .reason,
            "folder_unreadable"
        );
    }
    #[test]
    fn a_multi_click_into_a_file_dialog_is_refused() {
        let double = DialogInput::Click {
            screen_point: Some((10, 10)),
            double: true,
        };
        let on_cancel = DialogFacts {
            input: &double,
            cancel_hit: true,
            item_list_hit: false,
        };
        // Refused even when the destination itself is fine, and wherever the
        // point is: an element can scroll before the click is sent.
        let elsewhere = DialogFacts {
            input: &double,
            cancel_hit: false,
            item_list_hit: false,
        };
        for facts in [&on_cancel, &elsewhere] {
            for state in [None, Some(state("good.txt"))] {
                assert_eq!(
                    decide(facts, state.as_ref(), Some(&folders()))
                        .unwrap_err()
                        .reason,
                    "multi_click"
                );
            }
        }
    }

    #[test]
    fn item_double_click_and_unreadable_state_refuse() {
        let click = DialogInput::Click {
            screen_point: Some((1, 2)),
            double: true,
        };
        assert_eq!(
            decide(
                &DialogFacts {
                    input: &click,
                    cancel_hit: false,
                    item_list_hit: true
                },
                None,
                None
            )
            .unwrap_err()
            .reason,
            "item_list_double_click"
        );
        let single = DialogInput::Click {
            screen_point: Some((1, 2)),
            double: false,
        };
        assert_eq!(
            decide(
                &DialogFacts {
                    input: &single,
                    cancel_hit: false,
                    item_list_hit: false
                },
                None,
                None
            )
            .unwrap_err()
            .reason,
            "folder_unreadable"
        );
    }

    #[test]
    fn only_the_dialogs_own_cancel_button_is_exempt() {
        assert!(is_dialog_cancel_button(false, 2, "Button", true));
        // A container that happens to carry id 2 is not Cancel.
        assert!(!is_dialog_cancel_button(false, 2, "DirectUIHWND", true));
        // A nested button with id 2 belongs to some inner control.
        assert!(!is_dialog_cancel_button(false, 2, "Button", false));
        assert!(!is_dialog_cancel_button(false, 1, "Button", true));
        assert!(!is_dialog_cancel_button(true, 2, "Button", true));
    }

    fn facts<'a>(input: &'a DialogInput<'a>) -> DialogFacts<'a> {
        DialogFacts {
            input,
            cancel_hit: false,
            item_list_hit: false,
        }
    }

    fn state(filename: &str) -> DialogState {
        DialogState {
            folder: r"C:\Users\u\Documents".into(),
            filename: filename.into(),
        }
    }

    #[test]
    fn refusals_use_the_shared_save_panel_code() {
        let refused = check(r"C:\Windows", "a.txt").unwrap_err();
        assert_eq!(refused.code, "save_panel_restricted");
        let structured = refused.tool_result().structured_content.unwrap();
        assert_eq!(structured["code"], "save_panel_restricted");
        assert_eq!(structured["effect_started"], false);
        assert_eq!(structured["nothing_sent"], true);
    }

    #[test]
    fn a_click_is_exempt_only_when_the_hit_test_found_cancel() {
        let unconfirmed = DialogInput::Click {
            screen_point: None,
            double: false,
        };
        assert_eq!(
            decide(&facts(&unconfirmed), None, None).unwrap_err().reason,
            "folder_unreadable"
        );
        assert!(decide(
            &facts(&unconfirmed),
            Some(&DialogState {
                folder: r"C:\Windows".into(),
                filename: "bad.exe".into()
            }),
            Some(&folders())
        )
        .is_err());
    }

    #[test]
    fn script_and_installer_extensions_are_restricted() {
        for name in ["a.js", "a.JSE", "a.wsh", "a.msc", "a.cpl", "a.msp", "a.inf"] {
            assert!(check(r"C:\Users\u\Documents", name).is_err(), "{name}");
        }
        assert!(check_file_type(Some("Scripts (*.js)"), "a.txt").is_err());
        assert!(check(r"C:\Users\u\Documents", "notes.json").is_ok());
    }

    #[test]
    fn sensitive_user_folders_are_restricted() {
        for (folder, name) in [
            (r"C:\Users\u\.ssh", "authorized_keys"),
            (r"C:\Users\u", r".ssh\config"),
            (r"C:\Users\u\.gnupg", "a.txt"),
            (r"C:\Users\u\.aws", "credentials"),
            (r"C:\Users\u\.kube", "config"),
            (r"C:\src\repo\.git\hooks", "pre-commit"),
            (r"C:\src\repo\.git", "config"),
            (r"C:\Users\u\Documents\WindowsPowerShell", "profile.txt"),
            (r"C:\Users\u\OneDrive\Documents\PowerShell", "a.txt"),
            (r"C:\Users\u\.SSH.", "a.txt"),
        ] {
            let refused = check(folder, name).unwrap_err();
            assert_eq!(
                refused.detail["rule"], "sensitive_folder",
                "{folder} {name}"
            );
        }
        for (folder, name) in [
            (r"C:\src\repo", "config"),
            (r"C:\src\repo\hooks", "a.txt"),
            (r"C:\Users\u\Documents", "powershell.txt"),
            (r"C:\Users\u\ssh", "a.txt"),
        ] {
            assert!(check(folder, name).is_ok(), "{folder} {name}");
        }
    }

    #[test]
    fn typed_text_is_checked_as_the_file_name() {
        for text in [
            r"C:\Windows\System32\a.txt",
            r"\\server\share\a.txt",
            "evil.bat\n",
            "ok.txt\tC:\\Windows\\x",
            r"..\.ssh\id_rsa",
            r#""a.txt" "b.lnk""#,
        ] {
            let input = DialogInput::TypeText { text };
            assert!(
                decide(&facts(&input), Some(&state("")), Some(&folders())).is_err(),
                "{text:?}"
            );
        }
        // Appended to the name already in the box.
        let input = DialogInput::TypeText { text: ".exe" };
        assert!(decide(&facts(&input), Some(&state("report")), Some(&folders())).is_err());
        let input = DialogInput::TypeText { text: "report.txt" };
        assert!(decide(&facts(&input), Some(&state("")), Some(&folders())).is_ok());
        assert!(decide(&facts(&input), None, Some(&folders())).is_err());
    }

    #[test]
    fn typed_text_that_can_commit_is_refused() {
        // With "evil.psx" in the box and "x" selected, "1\n" would commit
        // "evil.ps1"; the caret, selection and autocomplete cannot be read
        // first, so any Enter or Tab in typed text is refused.
        for text in ["1\n", "report.txt\n", "report.txt\r", "a\t ", "\t"] {
            let input = DialogInput::TypeText { text };
            assert_eq!(
                decide(&facts(&input), Some(&state("evil.psx")), Some(&folders()))
                    .unwrap_err()
                    .reason,
                "text_commits",
                "{text:?}"
            );
        }
        // Without a commit, the later Enter is checked against the real name.
        let input = DialogInput::TypeText { text: "1" };
        assert!(decide(&facts(&input), Some(&state("evil.psx")), Some(&folders())).is_ok());
        let enter = DialogInput::Key {
            key: "enter",
            modifiers: &[],
        };
        assert!(decide(&facts(&enter), Some(&state("evil.ps1")), Some(&folders())).is_err());
    }

    #[test]
    fn written_values_are_checked_as_the_file_name() {
        let input = DialogInput::SetValue {
            value: r"C:\Users\u\Startup\run.txt",
        };
        assert!(decide(&facts(&input), Some(&state("")), Some(&folders())).is_err());
        let input = DialogInput::SetValue { value: "x.lnk" };
        assert!(decide(&facts(&input), Some(&state("")), Some(&folders())).is_err());
        let input = DialogInput::SetValue {
            value: "report.txt",
        };
        assert!(decide(&facts(&input), Some(&state("")), Some(&folders())).is_ok());
    }

    #[test]
    fn chords_commit_the_current_name_and_paste_is_refused() {
        let paste = ["ctrl".to_string(), "v".to_string()];
        let input = DialogInput::Hotkey { keys: &paste };
        assert_eq!(
            decide(&facts(&input), Some(&state("")), Some(&folders()))
                .unwrap_err()
                .reason,
            "paste_unverified"
        );
        let shift = ["Shift".to_string()];
        let input = DialogInput::Key {
            key: "Insert",
            modifiers: &shift,
        };
        assert_eq!(
            decide(&facts(&input), Some(&state("")), Some(&folders()))
                .unwrap_err()
                .reason,
            "paste_unverified"
        );
        let save = ["alt".to_string(), "s".to_string()];
        let input = DialogInput::Hotkey { keys: &save };
        assert!(decide(&facts(&input), Some(&state("bad.exe")), Some(&folders())).is_err());
        assert!(decide(&facts(&input), Some(&state("good.txt")), Some(&folders())).is_ok());
        assert!(decide(&facts(&input), None, Some(&folders())).is_err());
        let escape = ["escape".to_string()];
        let input = DialogInput::Hotkey { keys: &escape };
        assert!(decide(&facts(&input), None, None).is_ok());
    }

    #[test]
    fn other_input_needs_a_readable_safe_dialog() {
        let input = DialogInput::Generic;
        assert_eq!(
            decide(&facts(&input), None, None).unwrap_err().reason,
            "folder_unreadable"
        );
        assert!(decide(&facts(&input), Some(&state("bad.lnk")), Some(&folders())).is_err());
        assert!(decide(&facts(&input), Some(&state("good.txt")), Some(&folders())).is_ok());
        // An empty name in a protected folder still refuses.
        assert!(decide(
            &facts(&input),
            Some(&DialogState {
                folder: r"C:\Windows".into(),
                filename: String::new()
            }),
            Some(&folders())
        )
        .is_err());
    }

    #[test]
    fn only_committing_input_needs_an_explicit_extension() {
        let none: &[String] = &[];
        let key =
            |key: &'static str, modifiers: &'static [String]| DialogInput::Key { key, modifiers };
        // Typing, Backspace and value writes into a prefilled "Untitled" or a
        // half-typed "report" do not commit, so the name can be finished.
        assert!(!may_commit(
            &DialogInput::TypeText { text: "report" },
            false
        ));
        assert!(!may_commit(&DialogInput::TypeText { text: ".txt" }, false));
        assert!(!may_commit(&key("backspace", none), false));
        assert!(!may_commit(
            &DialogInput::SetValue { value: "report" },
            false
        ));
        // A click known to land off the OK button and the item list.
        assert!(!may_commit(
            &DialogInput::Click {
                screen_point: Some((1, 1)),
                double: false
            },
            true
        ));
        // These can commit.
        assert!(may_commit(&key("enter", none), false));
        assert!(may_commit(&key("space", none), false));
        assert!(may_commit(
            &DialogInput::TypeText { text: "report\n" },
            false
        ));
        assert!(may_commit(
            &DialogInput::Click {
                screen_point: None,
                double: false
            },
            false
        ));
        assert!(may_commit(&DialogInput::Generic, true));
        let alt_s = vec!["alt".to_string(), "s".to_string()];
        assert!(may_commit(&DialogInput::Hotkey { keys: &alt_s }, false));
    }

    #[test]
    fn committed_names_follow_typed_text() {
        assert_eq!(
            committed_names(&DialogInput::TypeText { text: ".txt\n" }, "report"),
            vec!["report.txt".to_string(), ".txt".to_string()]
        );
        assert_eq!(
            committed_names(&DialogInput::TypeText { text: "\n" }, "Untitled"),
            vec!["Untitled".to_string()]
        );
        let none: &[String] = &[];
        assert_eq!(
            committed_names(
                &DialogInput::Key {
                    key: "enter",
                    modifiers: none
                },
                "report.txt"
            ),
            vec!["report.txt".to_string()]
        );
        // Finishing a half-typed name passes the extension rule once committed.
        for name in committed_names(&DialogInput::TypeText { text: ".txt\n" }, "report")
            .iter()
            .take(1)
        {
            assert!(check_file_type(None, name).is_ok());
        }
        assert!(check_file_type(None, "Untitled").is_err());
    }

    #[test]
    fn only_controls_that_cannot_commit_exempt_a_click() {
        for class in [
            "Edit",
            "ComboBox",
            "SysTreeView32",
            "ToolbarWindow32",
            "Static",
        ] {
            assert!(click_cannot_commit(class), "{class}");
        }
        // Any button may save or open, whatever its control id, and so may an
        // unknown control.
        for class in ["Button", "DirectUIHWND", "SHELLDLL_DefView", ""] {
            assert!(!click_cannot_commit(class), "{class}");
        }
    }

    #[test]
    fn typing_a_folder_name_navigates_but_a_file_name_needs_an_extension() {
        assert!(check_committed_name(None, "Documents", true).is_ok());
        assert_eq!(
            check_committed_name(None, "Documents", false)
                .unwrap_err()
                .detail["rule"],
            "extension_required"
        );
        assert!(check_committed_name(Some("Programs (*.exe)"), "Documents", true).is_ok());
        assert!(check_committed_name(None, "report.txt", false).is_ok());
    }
}
