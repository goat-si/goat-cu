// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background keyboard injection via PostMessage.
//!
//! WM_CHAR — posts a character code; simpler and more reliable for text entry.
//! WM_KEYDOWN/WM_KEYUP — used for non-printable keys (Enter, Tab, arrows, F-keys, etc.)
//!
//! All messages are posted async (PostMessageW), so they do NOT steal focus.
//!
//! Modern XAML / WinUI3 / UWP targets reject PostMessage-based keyboard
//! injection because their CoreInput dispatcher only consumes events from
//! the system input queue, not posted messages. This module exposes
//! [`is_xaml_host_hwnd`] so callers (e.g. the `type_text` tool) can route
//! around the PostMessage path for those targets — see CUA-543 and
//! `tools::type_text::TypeTextTool` for the routing logic. The actual UIA
//! `ValuePattern.SetValue` injection lives in the tools layer alongside
//! the existing `set_value` tool; this module deliberately stays
//! Win32-only so the unit tests don't depend on UIA initialisation.

use anyhow::{bail, Result};
use std::thread::sleep;
use std::time::{Duration, Instant};
use windows::core::BOOL;
use windows::Win32::Foundation::{FALSE, HWND, LPARAM, TRUE, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC,
    VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GetClassNameW, GetGUIThreadInfo, GetParent, GetWindowTextW,
    GetWindowThreadProcessId, IsChild, PostMessageW, GUITHREADINFO, WM_CHAR, WM_KEYDOWN, WM_KEYUP,
    WM_SYSKEYDOWN, WM_SYSKEYUP,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, SetForegroundWindow};

use crate::key_release::{held_after_prefix, KeyId};
use crate::typing_turn::{restores_previous, ForegroundNotRestored, TypingTurn};
use crate::win32::{foreground_matches_target_or_owned_window, windows::ForegroundTarget};
use cua_driver_core::type_pacing;

#[derive(Clone, Copy, Debug)]
pub(crate) struct KeyEdge {
    id: KeyId,
    source_vk: Option<u16>,
    up: bool,
}

fn key_edge(input: &INPUT, source_vk: Option<u16>) -> KeyEdge {
    let key = unsafe { input.Anonymous.ki };
    let flags = key.dwFlags.0;
    let id = if flags & KEYEVENTF_UNICODE.0 != 0 {
        KeyId::Unicode(key.wScan)
    } else if flags & KEYEVENTF_SCANCODE.0 != 0 {
        KeyId::Scan {
            scan: key.wScan,
            extended: flags & KEYEVENTF_EXTENDEDKEY.0 != 0,
        }
    } else {
        KeyId::Vk(key.wVk.0)
    };
    KeyEdge {
        id,
        source_vk,
        up: flags & KEYEVENTF_KEYUP.0 != 0,
    }
}

pub(crate) fn key_name(edge: KeyEdge) -> String {
    match edge.source_vk {
        None => "a Unicode text packet (VK_PACKET)".to_string(),
        Some(vk) => match vk {
            0x10 => "Shift".to_string(),
            0x11 => "Ctrl".to_string(),
            0x12 => "Alt".to_string(),
            0x5b => "Left Windows".to_string(),
            0xe8 => "drain sentinel (VK 0xE8)".to_string(),
            0x30..=0x39 | 0x41..=0x5a => (vk as u8 as char).to_string(),
            _ => format!("VK 0x{vk:02X}"),
        },
    }
}

#[derive(Debug)]
pub(crate) struct CleanupReport {
    pub(crate) names: Vec<String>,
    pub(crate) inserted: usize,
}

impl std::fmt::Display for CleanupReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.names.is_empty() {
            return write!(f, "no corrective key-up events were needed");
        }
        if self.inserted == self.names.len() {
            write!(f, "inserted corrective key-up events for keys this call pressed: {}; whether the target processed them is not observable", self.names.join(", "))
        } else {
            write!(f, "corrective key-ups were not all inserted ({} of {}); keys that may still be held: {}; whether the target processed inserted key-ups is not observable; inspect input state before retrying", self.inserted, self.names.len(), self.names.join(", "))
        }
    }
}

pub(crate) struct SendOutcome {
    pub(crate) sent: usize,
    pub(crate) cleanup: CleanupReport,
}

/// Correct only keys this call inserted. A concurrent physical hold of the
/// same key can be logically released; a later physical press/release restores it.
pub(crate) fn send_input_releasing(
    events: &[INPUT],
    edges: &[KeyEdge],
    mut send: impl FnMut(&[INPUT]) -> u32,
) -> SendOutcome {
    assert_eq!(events.len(), edges.len());
    let sent = send(events) as usize;
    let mut cleanup = CleanupReport {
        names: Vec::new(),
        inserted: 0,
    };
    if sent < events.len() {
        let simple: Vec<_> = edges.iter().map(|edge| (edge.id, edge.up)).collect();
        let held = held_after_prefix(&simple, sent);
        let ups: Vec<_> = held
            .iter()
            .map(|&index| {
                let mut input = events[index];
                unsafe {
                    input.Anonymous.ki.dwFlags |= KEYEVENTF_KEYUP;
                }
                input
            })
            .collect();
        cleanup.names = held.iter().map(|&index| key_name(edges[index])).collect();
        if !ups.is_empty() {
            cleanup.inserted = (send(&ups) as usize).min(ups.len());
        }
    }
    SendOutcome { sent, cleanup }
}

// ── XAML / UWP host detection ────────────────────────────────────────────────
//
// Three routing signals, OR'd:
//   1. Top-level window class name matches a known XAML host class.
//   2. Owning process .exe basename matches an unambiguous XAML-hosted .exe.
//   3. An ambiguous basename (see `AMBIGUOUS_XAML_HOST_EXES`) matches AND
//      independent evidence supports XAML (packaged image path, or a descendant
//      XAML host class).
//
// Cross-session `GetClassNameW` can return nothing, and both Notepads keep the
// legacy `Notepad` class, so the class check alone misses modern Notepad. The
// basename alone is wrong too: Windows 10's `C:\Windows\System32\notepad.exe`
// is classic Win32, while Windows 11 runs a XAML Notepad of the same name from
// `...\WindowsApps\`.

/// Window classes that identify a XAML / WinUI3 / UWP host. Matched against the
/// top-level class first, then (for ambiguous basenames) against descendants.
const XAML_HOST_CLASSES: &[&str] = &[
    "ApplicationFrameWindow",
    "WinUIDesktopWin32WindowClass",
    "Windows.UI.Core.CoreWindow",
    "Microsoft.UI.Content.DesktopChildSiteBridge",
];

/// Exe basenames that are XAML hosts on their own: only a UWP/packaged host
/// process ever owns a window under these names.
const XAML_HOST_EXES: &[&str] = &[
    "calculatorapp.exe",        // UWP Calculator
    "calc.exe",                 // some Win 11 builds expose the stub directly
    "applicationframehost.exe", // generic UWP frame host
    "photos.exe",               // UWP Photos
    "systemsettings.exe",       // modern Settings
];

/// Exe basenames that exist BOTH as a classic Win32 app and as a XAML host
/// depending on the OS version / packaging, so the basename alone must never
/// decide the routing. Corroborated by `exe_path_routes_as_xaml`.
const AMBIGUOUS_XAML_HOST_EXES: &[&str] = &[
    "notepad.exe", // Win 10 classic Win32 Notepad vs Win 11 WinUI3 Notepad (MSIX)
];

fn class_name(hwnd: HWND) -> Option<String> {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    if n <= 0 {
        None
    } else {
        Some(String::from_utf16_lossy(&buf[..n as usize]))
    }
}

/// Full image path of the process owning `hwnd`. `None` when the process can't
/// be queried (protected process, dead window, cross-session refusal).
fn owning_exe_path(hwnd: HWND) -> Option<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let mut pid: u32 = 0;
    let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if tid == 0 || pid == 0 {
        return None;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = [0u16; 1024];
    let mut len: u32 = buf.len() as u32;
    let result = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    };
    let _ = unsafe { CloseHandle(handle) };
    if result.is_err() || len == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

/// Lowercased basename of an image path (`C:\Windows\System32\Notepad.EXE` ->
/// `notepad.exe`).
fn exe_basename_of(path: &str) -> String {
    path.rsplit(['\\', '/'])
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase()
}

fn owning_exe_basename(hwnd: HWND) -> Option<String> {
    owning_exe_path(hwnd).map(|p| exe_basename_of(&p))
}

/// `true` when `path` is a packaged (MSIX / Store) payload. Windows 11's modern
/// Notepad, Calculator, Photos and Settings all run from `...\WindowsApps\...`,
/// while the classic Win32 apps with the same names live in `C:\Windows\System32`.
pub fn is_packaged_exe_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("\\windowsapps\\") || lower.contains("/windowsapps/")
}

/// `true` when `cls` is one of the XAML host window classes.
pub fn is_xaml_host_class(cls: &str) -> bool {
    XAML_HOST_CLASSES.contains(&cls)
}

/// `true` when this exe basename identifies a XAML host on its own. Comparison
/// is case-insensitive so callers can pass a raw image name.
fn exe_basename_is_xaml_host(basename: &str) -> bool {
    XAML_HOST_EXES.contains(&basename.to_ascii_lowercase().as_str())
}

/// `true` when this exe basename is XAML-hosted only on some installs and
/// therefore needs corroboration (`exe_path_routes_as_xaml`).
fn exe_basename_is_ambiguous_xaml_host(basename: &str) -> bool {
    AMBIGUOUS_XAML_HOST_EXES.contains(&basename.to_ascii_lowercase().as_str())
}

/// `true` when a descendant window of `hwnd` carries a XAML host class. WinUI3
/// desktop apps keep a plain Win32 top-level frame and host their XAML tree in a
/// child HWND (`Microsoft.UI.Content.DesktopChildSiteBridge`), so the top-level
/// class check alone cannot see them.
pub fn has_xaml_descendant_window(hwnd: u64) -> bool {
    let parent = HWND(hwnd as *mut _);
    if parent.0.is_null() {
        return false;
    }

    unsafe extern "system" fn find_xaml_class(child: HWND, lparam: LPARAM) -> BOOL {
        let found = &mut *(lparam.0 as *mut bool);
        if let Some(cls) = class_name(child) {
            if is_xaml_host_class(&cls) {
                *found = true;
                return FALSE; // stop the walk: one hit is enough
            }
        }
        TRUE
    }

    let mut found = false;
    unsafe {
        let _ = EnumChildWindows(
            Some(parent),
            Some(find_xaml_class),
            LPARAM(&mut found as *mut bool as isize),
        );
    }
    found
}

/// `true` when a process with image `path` should take the XAML route. An
/// unambiguous basename decides alone; an ambiguous one also needs a packaged
/// (MSIX) image path or a XAML host class below the window, which
/// `has_xaml_descendant` reports and is only asked for when needed.
pub fn exe_path_routes_as_xaml(path: &str, has_xaml_descendant: impl FnOnce() -> bool) -> bool {
    let exe = exe_basename_of(path);
    exe_basename_is_xaml_host(&exe)
        || (exe_basename_is_ambiguous_xaml_host(&exe)
            && (is_packaged_exe_path(path) || has_xaml_descendant()))
}

/// Names a window as `<title> (<process>)` so a refusal says which foreign
/// window, such as a system modal, holds the foreground.
fn window_label(hwnd: HWND) -> String {
    if hwnd.0.is_null() {
        return "no foreground window".to_string();
    }
    let mut title = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd, &mut title) };
    let title = String::from_utf16_lossy(&title[..n.max(0) as usize]);
    let exe = owning_exe_basename(hwnd).unwrap_or_else(|| "unknown process".to_string());
    format!("{title} ({exe})")
}

/// Stall diagnostics avoid titles: an app can put field contents there.
fn window_process_label(hwnd: HWND) -> String {
    if hwnd.0.is_null() {
        return "no foreground window".to_owned();
    }
    let exe = owning_exe_basename(hwnd).unwrap_or_else(|| "unknown process".to_owned());
    format!("HWND {:?} ({exe})", hwnd.0)
}

fn foreign_foreground_error(actual: HWND, detail: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "foreign window holds the foreground: {label}; {detail} Nothing was retried; the \
         foreground owner must be closed or dismissed before the rest can be sent.",
        label = window_label(actual),
    )
}

/// `true` iff the given HWND should bypass the PostMessage keyboard
/// path and route through UIA patterns (or another non-PostMessage
/// mechanism). See module docs + CUA-543 for the routing rationale.
pub fn is_xaml_host_hwnd(hwnd: u64) -> bool {
    let h = HWND(hwnd as *mut _);
    if class_name(h)
        .as_deref()
        .map(is_xaml_host_class)
        .unwrap_or(false)
    {
        return true;
    }
    owning_exe_path(h)
        .map(|path| exe_path_routes_as_xaml(&path, || has_xaml_descendant_window(hwnd)))
        .unwrap_or(false)
}

const KEY_DELAY_MS: u64 = 4;

/// If any UI thread under the target has a focused child window that's a
/// descendant of `parent`, return that child. Otherwise `None`. Used to retarget
/// `PostMessage(WM_CHAR/WM_KEYDOWN)` from the top-level frame to the actual
/// editor control (Scintilla in Notepad++, RichEdit in WordPad, etc.) —
/// top-level WindowProcs don't forward keyboard messages to embedded editors
/// automatically, so without this drill-down `type_text` silently no-ops
/// against any app that puts its text surface in a child HWND.
///
/// Embedded renderers such as WebView2 may put their focused child on a
/// different UI thread from the native top-level frame. Enumerating descendant
/// thread ids is therefore required; checking only the frame thread queues the
/// message successfully but leaves the renderer untouched. More than one of
/// those threads can retain a focused HWND, so choose the deepest focused
/// descendant rather than whichever thread happens to enumerate first.
fn focused_descendant(parent: HWND) -> Option<HWND> {
    if parent.0.is_null() {
        return None;
    }
    let parent_thread = unsafe { GetWindowThreadProcessId(parent, None) };
    if parent_thread == 0 {
        return None;
    }

    unsafe extern "system" fn collect_thread(child: HWND, lparam: LPARAM) -> BOOL {
        let threads = &mut *(lparam.0 as *mut Vec<u32>);
        let thread = GetWindowThreadProcessId(child, None);
        if thread != 0 && !threads.contains(&thread) {
            threads.push(thread);
        }
        TRUE
    }

    let mut target_threads = vec![parent_thread];
    unsafe {
        let _ = EnumChildWindows(
            Some(parent),
            Some(collect_thread),
            LPARAM(&mut target_threads as *mut Vec<u32> as isize),
        );
    }
    let mut best: Option<(usize, HWND)> = None;
    for target_thread in target_threads {
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetGUIThreadInfo(target_thread, &mut info) }.is_err() {
            continue;
        }
        let focused = info.hwndFocus;
        if focused.0.is_null()
            || focused == parent
            || !unsafe { IsChild(parent, focused) }.as_bool()
        {
            continue;
        }

        let mut depth = 0usize;
        let mut current = focused;
        while current != parent && depth < 64 {
            let Ok(next) = (unsafe { GetParent(current) }) else {
                break;
            };
            if next.0.is_null() {
                break;
            }
            depth += 1;
            current = next;
        }
        if current == parent && best.as_ref().is_none_or(|(d, _)| depth > *d) {
            best = Some((depth, focused));
        }
    }
    best.map(|(_, focused)| focused)
}

/// Wait for an element-focused embedded renderer to expose its child HWND.
/// UIA SetFocus can complete before WebView2 updates GUITHREADINFO; polling the
/// observable focus target avoids posting the key to the native frame in that
/// short interval.
pub fn wait_for_focused_descendant(hwnd: u64, timeout: Duration) -> Option<u64> {
    let parent = HWND(hwnd as *mut _);
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(target) = focused_descendant(parent) {
            return Some(target.0 as usize as u64);
        }
        if Instant::now() >= deadline {
            return None;
        }
        sleep(Duration::from_millis(10));
    }
}

/// The tool result for a failed foreground input call.
///
/// [`crate::typing_turn::foreground_input_error`] supplies the envelope, the
/// message and the `foreground_restored: false` marker. GOAT's write-outcome
/// classification is layered on top when the producer reported one: a write
/// that was inserted but not acknowledged reports effect unverifiable, never a
/// refusal, and is never retried here.
///
/// Only errors that carry that envelope belong here; a plain dispatch failure
/// keeps going through `tools::impl_::keyboard_dispatch_error` so the two
/// entry points cannot disagree about classification.
pub(crate) fn foreground_input_error(
    error: anyhow::Error,
) -> cua_driver_core::protocol::ToolResult {
    // Input sent before the transaction failed (a focus click) is marked on
    // the outer error; the envelope's inner error does not carry it.
    let prior = crate::input_refusal::prior_inputs(&error);
    crate::input_refusal::with_prior_inputs(foreground_envelope_result(error), &prior)
}

fn foreground_envelope_result(error: anyhow::Error) -> cua_driver_core::protocol::ToolResult {
    if let Some(inner) = error.downcast_ref::<ForegroundNotRestored>() {
        if let Some(result) = crate::input_refusal::refusal_from_error(&inner.error) {
            let mut structured = result
                .structured_content
                .clone()
                .unwrap_or_else(|| serde_json::json!({}));
            structured["foreground_restored"] = serde_json::json!(false);
            return result.with_structured(structured);
        }
    }
    let dispatch = dispatch_state(&error);
    let message = error.to_string();
    let base = crate::typing_turn::foreground_input_error(error);
    let Some(outcome) = dispatch.and_then(|inserted| {
        crate::keyboard_dispatch::keyboard_failure_outcome(false, Some(inserted))
    }) else {
        return base;
    };
    let result = crate::uia_mutation::chain_error(
        message,
        serde_json::json!({"path":"key_events", "verified":false}),
        [outcome],
        true,
    );
    // Keep the turn's focus marker from the upstream envelope.
    let restored = base
        .structured_content
        .as_ref()
        .and_then(|structured| structured.get("foreground_restored"))
        .cloned();
    match restored {
        Some(marker) => {
            let mut structured = result
                .structured_content
                .clone()
                .unwrap_or_else(|| serde_json::json!({}));
            structured["foreground_restored"] = marker;
            result.with_structured(structured)
        }
        None => result,
    }
}

/// Whether `error` is the upstream foreground envelope (the turn that did not
/// give the previous window back), as opposed to a plain dispatch failure.
pub(crate) fn is_foreground_envelope(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ForegroundNotRestored>().is_some()
}

fn finish_aborted(
    result: Result<()>,
    run: &crate::input::escape_abort::ForegroundRun,
    inserted: usize,
) -> Result<()> {
    if !run.aborted() {
        return result;
    }
    if let Err(error) = &result {
        let inner = error
            .downcast_ref::<ForegroundNotRestored>()
            .map(|e| &e.error)
            .unwrap_or(error);
        if inner
            .downcast_ref::<crate::input::escape_abort::StrokeAborted>()
            .is_some()
        {
            return result;
        }
    }
    let turn = result
        .as_ref()
        .err()
        .and_then(|error| error.downcast_ref::<ForegroundNotRestored>())
        .map(|e| e.turn);
    // Inputs a successful transaction sent before its requested input are
    // still on the thread's record (with_confirmed_foreground puts them back).
    let prepared = crate::input_refusal::take_prepared_inputs();
    Err(aborted_error(
        result.as_ref().err(),
        inserted,
        turn,
        &prepared,
    ))
}

/// The cancellation that replaces a run's result. Input the transaction
/// already reported as sent (a focus click, an activation assist: its
/// PriorInputs marker) stays reported on it.
fn aborted_error(
    previous: Option<&anyhow::Error>,
    inserted: usize,
    turn: Option<TypingTurn>,
    prepared: &[&'static str],
) -> anyhow::Error {
    let mut prior = previous
        .map(crate::input_refusal::prior_inputs)
        .unwrap_or_default();
    for effect in prepared {
        if !prior.contains(effect) {
            prior.push(effect);
        }
    }
    let error = anyhow::Error::new(crate::input::escape_abort::StrokeAborted {
        inserted,
        released: Vec::new(),
    });
    let error: anyhow::Error = match turn {
        Some(turn) => ForegroundNotRestored { error, turn }.into(),
        None => error,
    };
    crate::input_refusal::mark_prior_inputs(error, &prior)
}

/// What the producer reported about inserted input, if it reported anything:
/// a short send, a stalled read or a lost foreground all say some input may
/// still be unread, while a write that never started says none was inserted.
fn dispatch_state(error: &anyhow::Error) -> Option<bool> {
    let inner: &anyhow::Error = match error.downcast_ref::<ForegroundNotRestored>() {
        Some(failure) => &failure.error,
        None => error,
    };
    if let Some(dispatch) = inner.downcast_ref::<crate::keyboard_dispatch::InputDispatchFailure>() {
        return Some(dispatch.inserted_any);
    }
    error
        .downcast_ref::<ForegroundNotRestored>()
        .map(|failure| failure.turn != TypingTurn::NotSent)
}

/// Post a Unicode character as WM_CHAR.
pub fn post_char(hwnd: u64, ch: char) -> Result<()> {
    crate::input::uipi::preflight_target(hwnd)?;
    // Retarget to the focused child if any — top-level WindowProcs typically
    // don't forward WM_CHAR to embedded editor children (Scintilla, RichEdit).
    let h_parent = HWND(hwnd as *mut _);
    let h = focused_descendant(h_parent).unwrap_or(h_parent);
    let code = ch as u32 as usize;
    unsafe {
        PostMessageW(Some(h), WM_CHAR, WPARAM(code), LPARAM(1))?;
    }
    Ok(())
}

/// Post `\n` (or `\r`, or `\r\n`) as a real Enter keystroke pair —
/// WM_KEYDOWN/WM_KEYUP(VK_RETURN) — to the focused child `h`.
///
/// Why a keystroke and not WM_CHAR(0x0A) or WM_CHAR(0x0D): standard Win32
/// edit controls accept `WM_CHAR(0x0D)` (carriage return) and insert a
/// newline; richer controls (LibreOffice's VCL edit, modern WPF/WinForms,
/// Scintilla) ignore `0x0A` outright and only sometimes accept `0x0D`.
/// A real `WM_KEYDOWN(VK_RETURN)` is the universally-honoured "Enter
/// pressed" signal — it produces a paragraph break in word processors,
/// activates the default button in dialogs, and submits forms in browsers.
/// The previous `WM_CHAR(0x0A)`-as-newline path silently joined every
/// line of multi-line `type_text` input into a single run (visible in the
/// LibreOffice Writer ode-to-a-background-cursor screenshot).
unsafe fn post_enter_keystroke(h: HWND) -> Result<()> {
    post_vk_keystroke(h, windows::Win32::UI::Input::KeyboardAndMouse::VK_RETURN)
}

/// Post `vk` as a WM_KEYDOWN/WM_KEYUP pair to `h`, with the hold gap
/// [`post_enter_keystroke`] explains. Used for the keys `type_text` keeps
/// real: Return and Tab.
unsafe fn post_vk_keystroke(h: HWND, vk: VIRTUAL_KEY) -> Result<()> {
    let scan = MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC);
    let lp_down = 1u32 | (scan << 16);
    let lp_up = lp_down | (1u32 << 30) | (1u32 << 31);
    PostMessageW(
        Some(h),
        WM_KEYDOWN,
        WPARAM(vk.0 as usize),
        LPARAM(lp_down as isize),
    )?;
    // Hold time between KEYDOWN and KEYUP — matches `post_key`'s pattern and
    // gives the target's message loop time to TranslateMessage the KEYDOWN
    // (which synthesizes WM_CHAR(0x0D)) and DispatchMessage the paragraph
    // break before the KEYUP arrives. Without this gap, LibreOffice Writer
    // intermittently produced a double paragraph break AND dropped the
    // next character — visible in the "ABC\nDEF\nGHI" repro as "ABC / DEF /
    // (gap) / HI".
    sleep(Duration::from_millis(KEY_DELAY_MS));
    PostMessageW(
        Some(h),
        WM_KEYUP,
        WPARAM(vk.0 as usize),
        LPARAM(lp_up as isize),
    )?;
    Ok(())
}

/// Post all characters in a string as WM_CHAR messages with inter-key delay.
///
/// Line breaks (`\n`, `\r`, or `\r\n`) are emitted as Enter keystrokes
/// (see [`post_enter_keystroke`]) instead of literal `WM_CHAR(0x0A/0x0D)`,
/// which most rich-text Win32 controls drop.
pub fn post_type_text(hwnd: u64, text: &str) -> Result<()> {
    post_type_text_with_delay(hwnd, text, 0)
}

/// Post all characters in `text` as WM_CHAR messages with a configurable
/// inter-character delay (on top of the baseline KEY_DELAY_MS gap).
///
/// Line breaks (`\n`, `\r`, or `\r\n`) are emitted as Enter keystrokes
/// (see [`post_enter_keystroke`]) — see the LibreOffice screenshot in
/// the PR description for the bug this fixes.
pub fn post_type_text_with_delay(hwnd: u64, text: &str, inter_char_ms: u64) -> Result<()> {
    crate::input::uipi::preflight_target(hwnd)?;
    let h_parent = HWND(hwnd as *mut _);
    // Resolve focused-child once at entry — re-querying per-character would
    // race with text-insertion side effects on the focus.
    let h = focused_descendant(h_parent).unwrap_or(h_parent);
    post_text_messages(h, text, inter_char_ms)
}

fn post_text_messages(h: HWND, text: &str, inter_char_ms: u64) -> Result<()> {
    let units = text_units(text);
    let batched = type_pacing::is_batched(inter_char_ms);
    // Batched: up to BATCH_UNITS posts, then one pump barrier, so the target
    // never holds more than a batch and the call returns with a settled field.
    // Paced: one unit per range, each followed by its pause.
    let ranges = if batched {
        type_pacing::plan_chunks(&unit_kinds(&units), type_pacing::BATCH_UNITS)
    } else {
        (0..units.len()).map(|i| i..i + 1).collect()
    };
    let mut since_barrier = 0usize;
    for range in ranges {
        let batch_len = range.len();
        for unit in &units[range] {
            match unit {
                // The Enter keystroke makes the target's TranslateMessage append a
                // WM_CHAR(0x0D) to ITS queue when it dispatches the WM_KEYDOWN.
                // Anything we post before that lands ahead of the Return and the
                // text is reordered. Wait for the target to pump (twice, because a
                // sent message can overtake the posted keydown) before moving on.
                // Tab is the same: a real key press that the target translates.
                TextUnit::Return | TextUnit::Tab => {
                    unsafe {
                        match unit {
                            TextUnit::Tab => post_vk_keystroke(
                                h,
                                windows::Win32::UI::Input::KeyboardAndMouse::VK_TAB,
                            )?,
                            _ => post_enter_keystroke(h)?,
                        }
                    }
                    wait_for_target_pump(h);
                    // Extra settle after Enter: paragraph creation in rich
                    // editors (VCL Writer, Scintilla, RichEdit) is heavier than
                    // a single-character insert.
                    sleep(Duration::from_millis(if batched {
                        KEY_DELAY_MS
                    } else {
                        KEY_DELAY_MS + inter_char_ms + 20
                    }));
                    since_barrier = 0;
                }
                // One UTF-16 unit per WM_CHAR. A supplementary scalar (emoji) is a
                // high then a low surrogate; posting the scalar value in a single
                // WM_CHAR is truncated by the target and shows up as garbage.
                TextUnit::Packet(code) => {
                    unsafe {
                        PostMessageW(Some(h), WM_CHAR, WPARAM(*code as usize), LPARAM(1))?;
                    }
                    since_barrier += 1;
                    if !batched {
                        sleep(Duration::from_millis(KEY_DELAY_MS + inter_char_ms));
                        // Bound the target's backlog so the read-back after the
                        // call sees a settled field, and so a hung target aborts
                        // the call.
                        if since_barrier >= POST_CHUNK_UNITS {
                            wait_for_target_pump(h);
                            since_barrier = 0;
                        }
                    }
                }
            }
        }
        if batched && since_barrier > 0 {
            wait_for_target_pump(h);
            // A pump round trip does not prove the target has dispatched the
            // posted characters: sent messages are serviced ahead of posted
            // ones. Give it time to drain the batch, so the backlog stays
            // bounded to one batch; the caller's read-back repairs the rest.
            sleep(Duration::from_millis(
                BATCH_DRAIN_MS_PER_UNIT * batch_len as u64,
            ));
            since_barrier = 0;
        }
    }
    wait_for_target_pump(h);
    Ok(())
}

/// Drain time per posted unit at the end of a batched `WM_CHAR` batch.
const BATCH_DRAIN_MS_PER_UNIT: u64 = 2;

/// Posted characters between two pump barriers.
const POST_CHUNK_UNITS: usize = 32;

/// Round-trip `WM_NULL` to `h`'s thread twice. Sent messages are serviced
/// whenever the target's message loop next retrieves a message, so this
/// returns once the target has gone around its loop after everything posted
/// so far. Bounded and best effort: a hung target just times out.
fn wait_for_target_pump(h: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::{
        SendMessageTimeoutW, SMTO_ABORTIFHUNG, SMTO_BLOCK, WM_NULL,
    };
    for _ in 0..2 {
        let mut out = 0usize;
        let _ = unsafe {
            SendMessageTimeoutW(
                h,
                WM_NULL,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                250,
                Some(&mut out),
            )
        };
    }
}

/// Press a named key (and optional modifiers) via WM_KEYDOWN/WM_KEYUP.
pub fn post_key(hwnd: u64, key: &str, modifiers: &[&str]) -> Result<()> {
    crate::input::uipi::preflight_target(hwnd)?;
    let hwnd_win = HWND(hwnd as *mut _);
    // WebView2/Tauri keeps the editable renderer in a focused child HWND.
    // Posting only to the top-level frame reports success but never reaches
    // the renderer; mirror the WM_CHAR path and retarget to that child when
    // the target thread exposes one.
    let target = focused_descendant(hwnd_win).unwrap_or(hwnd_win);
    post_key_messages(target, key, modifiers)
}

/// Post to an already admitted native control, without retargeting to a
/// focused descendant. Element-addressed background keys must not fall back
/// to the frame's previously focused (possibly different) control.
pub fn post_key_to_hwnd(hwnd: u64, key: &str, modifiers: &[&str]) -> Result<()> {
    crate::input::uipi::preflight_target(hwnd)?;
    post_key_messages(HWND(hwnd as *mut _), key, modifiers)
}

fn post_key_messages(target: HWND, key: &str, modifiers: &[&str]) -> Result<()> {
    let (vk, scan) = match resolve_press(target, key, modifiers)? {
        Press::Key { vk, scan } => (vk, scan),
        Press::Text(ch) => return post_text_messages(target, &ch.to_string(), 0),
    };
    let has_alt = modifiers.iter().any(|m| *m == "alt" || *m == "menu");

    let repeat_lp = |scan: u32, extended: bool, key_up: bool| {
        let mut lp: u32 = 1; // repeat count
        lp |= scan << 16;
        if extended {
            lp |= 1 << 24;
        }
        if key_up {
            lp |= (1 << 30) | (1 << 31);
        }
        LPARAM(lp as isize)
    };

    let (down_msg, up_msg) = if has_alt {
        (WM_SYSKEYDOWN, WM_SYSKEYUP)
    } else {
        (WM_KEYDOWN, WM_KEYUP)
    };

    let mod_vks: Vec<VIRTUAL_KEY> = modifiers.iter().filter_map(|m| modifier_vk(m)).collect();

    let mut messages = Vec::new();
    for mvk in &mod_vks {
        let ms = unsafe { MapVirtualKeyW(mvk.0 as u32, MAPVK_VK_TO_VSC) };
        messages.push((
            down_msg,
            WPARAM(mvk.0 as usize),
            repeat_lp(ms, false, false),
        ));
    }
    messages.push((
        down_msg,
        WPARAM(vk.0 as usize),
        repeat_lp(scan, is_extended(vk), false),
    ));
    messages.push((
        up_msg,
        WPARAM(vk.0 as usize),
        repeat_lp(scan, is_extended(vk), true),
    ));
    for mvk in mod_vks.iter().rev() {
        let ms = unsafe { MapVirtualKeyW(mvk.0 as u32, MAPVK_VK_TO_VSC) };
        messages.push((up_msg, WPARAM(mvk.0 as usize), repeat_lp(ms, false, true)));
    }
    let mut index = 0;
    crate::keyboard_dispatch::post_sequence(&messages, |(msg, wp, lp)| {
        if index == mod_vks.len() + 1 {
            sleep(Duration::from_millis(KEY_DELAY_MS));
        }
        index += 1;
        unsafe { PostMessageW(Some(target), *msg, *wp, *lp) }.map_err(anyhow::Error::from)
    })?;
    Ok(())
}

/// Press `key` (with optional `modifiers`) via `SendInput` against the system
/// input queue, briefly focusing `hwnd` so the keystrokes land there.
///
/// Why this exists alongside `post_key`: `PostMessage(WM_KEYDOWN, VK_CONTROL)`
/// puts a message in the target's queue but does NOT update the system-wide
/// modifier state that apps poll via `GetKeyState` / `GetAsyncKeyState`. For
/// any Win32 app whose accelerator dispatcher uses `TranslateAccelerator` (which
/// is most native Win32 apps — LibreOffice, FAR, classic Notepad, etc.), the
/// shortcut never fires; the `s` arrives as plain text input.
///
/// `SendInput` puts the synthesized events on the **system input queue** —
/// the same queue `GetKeyState` reads from — so `Ctrl+S` is properly detected
/// as an accelerator. The trade-off is a brief foreground swap (focus theft),
/// which we mitigate by saving the previous foreground HWND and restoring it
/// after the keystrokes are flushed.
///
/// Windows may refuse the foreground swap (`SetForegroundWindow` is
/// restricted when not driven by user input), and UIPI drops input sent to a
/// higher-integrity target. Both are detected and reported as errors; no
/// input is sent to an unconfirmed window.
pub fn send_key_synthesized(hwnd: u64, key: &str, modifiers: &[&str]) -> Result<()> {
    send_key_synthesized_after_focus(hwnd, key, modifiers, || Ok(()))
}

/// Foreground key delivery with a target-specific focus step performed only
/// after Windows has confirmed the exact top-level HWND as foreground.
///
/// Element-addressed callers use this to avoid the activation/focus race:
/// UIA `SetFocus` before `SetForegroundWindow` can be overwritten by the
/// ensuing activation. The callback may establish and verify child focus; no
/// input is inserted when either foreground or child-focus confirmation fails.
pub fn send_key_synthesized_after_focus(
    hwnd: u64,
    key: &str,
    modifiers: &[&str],
    focus: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let target = HWND(hwnd as *mut _);
    if target.0.is_null() {
        bail!("invalid target hwnd");
    }
    crate::input::uipi::preflight_target(hwnd)?;
    let (key_vk, key_scan) = match resolve_press(target, key, modifiers)? {
        Press::Key { vk, scan } => (vk, scan),
        Press::Text(ch) => return send_text_synthesized_after_focus(hwnd, &ch.to_string(), focus),
    };
    let mod_vks: Vec<VIRTUAL_KEY> = modifiers.iter().filter_map(|m| modifier_vk(m)).collect();

    // Build the INPUT sequence: modifiers down, key down, key up, modifiers up
    // (reverse order). Each event sends the scancode + EXTENDEDKEY flag where
    // appropriate so apps that read scancodes (not virtual keys) work too.
    let mut events: Vec<INPUT> = Vec::with_capacity(mod_vks.len() * 2 + 2);
    for mvk in &mod_vks {
        events.push(key_input(*mvk, false));
    }
    events.push(scanned_key_input(key_vk, key_scan, false));
    events.push(scanned_key_input(key_vk, key_scan, true));
    for mvk in mod_vks.iter().rev() {
        events.push(key_input(*mvk, true));
    }
    let sources = mod_vks
        .iter()
        .map(|vk| Some(vk.0))
        .chain([Some(key_vk.0), Some(key_vk.0)])
        .chain(mod_vks.iter().rev().map(|vk| Some(vk.0)));
    let edges: Vec<_> = events
        .iter()
        .zip(sources)
        .map(|(event, vk)| key_edge(event, vk))
        .collect();

    let run = crate::input::escape_abort::ForegroundRun::new();
    let inserted = std::cell::Cell::new(0);
    let result = with_confirmed_foreground(target, "key delivery", focus, |_, _, turn| unsafe {
        let outcome = send_input_releasing(&events, &edges, |inputs| {
            crate::input::delivery::send_input(inputs)
        });
        inserted.set(outcome.sent);
        if outcome.sent > 0 {
            *turn = TypingTurn::Undrained;
        }
        if outcome.sent != events.len() {
            if run.aborted() {
                return Err(crate::input::escape_abort::StrokeAborted {
                    inserted: outcome.sent,
                    released: outcome.cleanup.names[..outcome.cleanup.inserted].to_vec(),
                }
                .into());
            }
            return Err(crate::keyboard_dispatch::key_batch_failure(
                outcome.sent,
                events.len(),
                &outcome.cleanup,
            )
            .into());
        }
        Ok(())
    });
    finish_aborted(result, &run, inserted.get())
}

/// Foreground-delivery text entry: the `delivery_mode:"foreground"` rung for
/// `type_text`. Symmetric with [`send_key_synthesized`] — briefly fronts the
/// target, types `text` as SendInput Unicode (`KEYEVENTF_UNICODE`, so every
/// codepoint lands regardless of keyboard layout), then restores the prior
/// foreground. This is only reached on the explicit `delivery_mode:"foreground"`
/// rung (background never fronts); it does NOT silently fall back to
/// PostMessage: if the foreground swap is rejected
/// or the input is blocked, it bails with the same diagnostic
/// `send_key_synthesized` returns, so the caller gets an honest error instead
/// of a false success. Required for VCL/LibreOffice document grids and other
/// targets where PostMessage WM_CHAR is silently dropped.
/// Attached delivery sends batches of UTF-16 units and keys, each read-confirmed.
pub fn send_text_synthesized(hwnd: u64, text: &str) -> Result<()> {
    send_text_synthesized_after_focus(hwnd, text, || Ok(()))
}

/// Foreground Unicode delivery with child focus established after exact
/// top-level activation and before `SendInput`.
pub fn send_text_synthesized_after_focus(
    hwnd: u64,
    text: &str,
    focus: impl FnOnce() -> Result<()>,
) -> Result<()> {
    send_text_synthesized_paced_after_focus(hwnd, text, type_pacing::DEFAULT_DELAY_MS, focus)
}

/// [`send_text_synthesized_after_focus`] with the `delay_ms` contract: 0 sends
/// batches of up to [`type_pacing::BATCH_UNITS`] units per SendInput (each
/// batch read-confirmed through the drain sentinel), a positive value sends
/// one unit at a time and pauses `delay_ms` after each.
pub fn send_text_synthesized_paced_after_focus(
    hwnd: u64,
    text: &str,
    delay_ms: u64,
    focus: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let target = HWND(hwnd as *mut _);
    if target.0.is_null() {
        bail!("invalid target hwnd");
    }
    crate::input::uipi::preflight_target(hwnd)?;
    // Build the key-event sequence. Printable codepoints go through as Unicode
    // packets (KEYEVENTF_UNICODE, wVk=0, wScan=code unit), but line breaks are
    // mapped to a real VK_RETURN keystroke — mirroring the background path
    // (`post_enter_keystroke`) — because terminals and rich editors honour an
    // Enter key event, not a raw `\r`/`\n` Unicode packet. `\r\n` collapses to
    // a single Return (the `\r` emits the Enter; the following `\n` is silent).
    let units = text_units(text);
    if units.is_empty() {
        return Ok(());
    }
    let n = units.len();

    let run = crate::input::escape_abort::ForegroundRun::new();
    let inserted_total = std::cell::Cell::new(0);
    let result = with_confirmed_foreground(
        target,
        "text delivery",
        focus,
        |att, ft, turn| unsafe {
            if let Some(att) = att {
                let mut inserted = 0;
                let ranges = if type_pacing::is_batched(delay_ms) {
                    type_pacing::plan_chunks(&unit_kinds(&units), type_pacing::BATCH_UNITS)
                } else {
                    (0..n).map(|i| i..i + 1).collect()
                };
                for range in ranges {
                    let k = range.start;
                    let batch = &units[range.clone()];
                    let actual = GetForegroundWindow();
                    // An owned prompt or file dialog that comes to the front
                    // mid-text counts as a lost foreground: the rest is not
                    // sent and the inserted count is reported.
                    if !foreground_matches_target_or_owned_window(ft, actual.0 as usize as u64)
                        || crate::input_preflight::refuse_unchecked_owned_recipient(
                            target.0 as usize as u64,
                            actual.0 as usize as u64,
                        )
                        .is_err()
                    {
                        *turn = TypingTurn::Lost;
                        return Err(crate::keyboard_dispatch::text_unit_failure(
                            k,
                            n,
                            crate::keyboard_dispatch::UnitFailure::ForegroundLost {
                                hwnd: format!("{:?}", actual.0),
                            },
                        )
                        .into());
                    }
                    let events = batch_events(batch);
                    let edges = batch_edges(batch, &events);
                    let read = att.send_and_await_read(&events, &edges, Duration::from_secs(2));
                    let sent = match &read {
                        UnitRead::Short { sent, .. } => *sent,
                        UnitRead::Read | UnitRead::Stalled => events.len(),
                    };
                    inserted_total.set(inserted + sent);
                    if run.aborted() {
                        let (sent, released) = match &read {
                            UnitRead::Short { sent, cleanup } => {
                                (*sent, cleanup.names[..cleanup.inserted].to_vec())
                            }
                            UnitRead::Read | UnitRead::Stalled => (events.len(), Vec::new()),
                        };
                        if inserted + sent > 0 {
                            *turn = TypingTurn::Undrained;
                        }
                        return Err(crate::input::escape_abort::StrokeAborted {
                            inserted: inserted + sent,
                            released,
                        }
                        .into());
                    }
                    match &read {
                        UnitRead::Read => *turn = TypingTurn::Drained,
                        UnitRead::Short { sent: 0, .. } => {}
                        UnitRead::Short { .. } | UnitRead::Stalled => *turn = TypingTurn::Undrained,
                    }
                    let first = k + 1;
                    let last = range.end;
                    match read {
                        UnitRead::Read => {
                            inserted += events.len();
                        }
                        UnitRead::Short { sent, cleanup } => {
                            // GOAT's producer shape keeps the insertion accounting
                            // (a partial SendInput accounts the events it inserted);
                            // a batch wider than one unit only widens the span text.
                            let mut failure = crate::keyboard_dispatch::text_unit_failure(
                                k,
                                n,
                                crate::keyboard_dispatch::UnitFailure::Short {
                                    sent,
                                    cleanup: cleanup.to_string(),
                                },
                            );
                            if last > first {
                                failure.message = format!(
                                "SendInput inserted only {sent} of {total} key events for text units \
                                 {first}..{last} of {n} ({k} earlier units were read). Possible \
                                 causes: UIPI or a locked or secure input desktop. {cleanup}",
                                total = events.len()
                            );
                            }
                            return Err(failure.into());
                        }
                        UnitRead::Stalled => {
                            // Inserted but unread: effect uncertain, never resent.
                            let mut failure = crate::keyboard_dispatch::text_unit_failure(
                                k,
                                n,
                                crate::keyboard_dispatch::UnitFailure::Stalled,
                            );
                            if last > first {
                                failure.message = format!(
                                    "text_delivery_stalled: the target did not read text units \
                                 {first}..{last} of {n} within 2000 ms; {k} earlier units were \
                                 read. Those units were inserted and may still appear, possibly \
                                 in the previously foreground window. Nothing was retried; \
                                 inspect the target before sending the rest."
                                );
                            }
                            return Err(failure.into());
                        }
                    }
                    if delay_ms > 0 && last < n {
                        if !run.sleep(Duration::from_millis(delay_ms)) {
                            return Err(crate::input::escape_abort::StrokeAborted {
                                inserted,
                                released: Vec::new(),
                            }
                            .into());
                        }
                    }
                }
                return Ok(());
            }
            let mut events = Vec::with_capacity(n * 2);
            let mut edges = Vec::with_capacity(n * 2);
            for unit in &units {
                let unit_inputs = unit_events(unit);
                let unit_keys = unit_edges(unit, &unit_inputs);
                events.extend_from_slice(&unit_inputs[..2]);
                edges.extend_from_slice(&unit_keys[..2]);
            }
            let outcome = send_input_releasing(&events, &edges, |inputs| {
                crate::input::delivery::send_input(inputs)
            });
            inserted_total.set(outcome.sent);
            if outcome.sent > 0 {
                *turn = TypingTurn::Undrained;
            }
            if outcome.sent != events.len() {
                if run.aborted() {
                    return Err(crate::input::escape_abort::StrokeAborted {
                        inserted: outcome.sent,
                        released: outcome.cleanup.names[..outcome.cleanup.inserted].to_vec(),
                    }
                    .into());
                }
                let mut failure = crate::keyboard_dispatch::key_batch_failure(
                    outcome.sent,
                    events.len(),
                    &outcome.cleanup,
                );
                failure.message = format!("SendInput inserted only {} of {} key events. Possible causes: UIPI or a locked or secure input desktop. {}", outcome.sent, events.len(), outcome.cleanup);
                return Err(failure.into());
            }
            Ok(())
        },
    );
    finish_aborted(result, &run, inserted_total.get())
}

fn wait_for_exact_foreground(target: HWND, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if crate::input::escape_abort::current_aborted() {
            return false;
        }
        if unsafe { GetForegroundWindow() } == target {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        sleep(Duration::from_millis(10));
    }
}

/// The active and focus HWNDs of `hwnd`'s GUI thread, as that thread's own
/// input queue records them. Read without attaching.
fn gui_thread_active_and_focus(hwnd: HWND) -> Option<(HWND, HWND)> {
    let thread = unsafe { GetWindowThreadProcessId(hwnd, None) };
    if thread == 0 {
        return None;
    }
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetGUIThreadInfo(thread, &mut info) }.ok()?;
    Some((info.hwndActive, info.hwndFocus))
}

/// Whether `foreground`'s thread has processed its own activation.
///
/// `GetForegroundWindow` changes the moment `SetForegroundWindow` succeeds,
/// but the target thread only becomes active when it reads the activation
/// event Windows queued for it; until then its queue has no active or focus
/// window. Attaching to the queue in that interval hands the pending
/// activation, and every key routed by it, to the attached driver thread,
/// which never reads input: the target stays inactive and reads nothing
/// until the attachment is dropped (cua#8543). The queue's own active window
/// is the observable proof that activation was processed.
fn thread_activation_processed(foreground: HWND) -> bool {
    gui_thread_active_and_focus(foreground).is_some_and(|(active, _)| active == foreground)
}

fn wait_for_thread_activation(foreground: HWND, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if crate::input::escape_abort::current_aborted() {
            return false;
        }
        if thread_activation_processed(foreground) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        sleep(Duration::from_millis(10));
    }
}

fn activation_not_processed_error(
    target: HWND,
    foreground: HWND,
    operation: &str,
) -> anyhow::Error {
    let (active, focus) = gui_thread_active_and_focus(foreground).unwrap_or_default();
    anyhow::anyhow!(
        "foreground_unavailable: HWND {:?} is foreground for {operation} but its thread did \
         not process the activation within 500 ms (its queue's active HWND {:?}, focus HWND \
         {:?}); no key was sent. Target HWND {:?}.",
        foreground.0,
        active.0,
        focus.0,
        target.0
    )
}

/// Run one system-queue input transaction while `target`, or a live visible
/// same-process window whose owner chain reaches `target`, is foreground.
/// Foreground and optional child focus are checked against
/// external Win32/UIA state instead of inferred from API return values or a
/// fixed settle delay. The body records in `turn` what it inserted; the prior
/// foreground is restored only as [`restores_previous`] allows, and a failed
/// turn that keeps it returns [`ForegroundNotRestored`].
fn with_confirmed_foreground<T>(
    target: HWND,
    operation: &str,
    focus: impl FnOnce() -> Result<()>,
    body: impl FnOnce(Option<&InputQueueAttachment>, ForegroundTarget, &mut TypingTurn) -> Result<T>,
) -> Result<T> {
    // Every input the transaction sends before the requested input (an
    // activation assist, a focus step's click) is recorded on this thread;
    // clear a stale record, run it, then mark whatever error finally comes
    // out: a refusal, a stalled drain, a cancellation or a lost foreground.
    crate::input_refusal::take_prepared_inputs();
    let result = confirmed_foreground_transaction(target, operation, focus, body);
    let prepared = crate::input_refusal::take_prepared_inputs();
    if prepared.is_empty() {
        return result;
    }
    match result {
        Err(error) => Err(crate::input_refusal::mark_prior_inputs(error, &prepared)),
        // A cancellation can still replace a success (finish_aborted): keep
        // the record on the thread for it.
        Ok(value) => {
            for effect in prepared {
                crate::input_refusal::note_prepared_input(effect);
            }
            Ok(value)
        }
    }
}

fn confirmed_foreground_transaction<T>(
    target: HWND,
    operation: &str,
    focus: impl FnOnce() -> Result<()>,
    body: impl FnOnce(Option<&InputQueueAttachment>, ForegroundTarget, &mut TypingTurn) -> Result<T>,
) -> Result<T> {
    let previous = unsafe { GetForegroundWindow() };
    // Whether activation had to send an assist key press: a later refusal
    // must not claim that nothing was sent.
    let (_, assist_emitted) = unsafe { crate::input::force_foreground_assisted(target) };
    if assist_emitted {
        crate::input_refusal::note_prepared_input(crate::input_refusal::ACTIVATION_ASSIST);
    }
    if !wait_for_exact_foreground(target, Duration::from_millis(500)) {
        let actual = unsafe { GetForegroundWindow() };
        if actual != target {
            return Err(crate::typing_turn::foreign_foreground_failure(anyhow::anyhow!("foreground_unavailable: exact target was not foreground; the foreign foreground was left unchanged")));
        }
        if !previous.0.is_null() && previous != target {
            crate::keyboard_dispatch::restore_if_target_still_foreground(actual == target, || {
                let _ = unsafe { SetForegroundWindow(previous) };
            });
        }
        bail!(
            "foreground_unavailable: Windows did not confirm exact target HWND {:?} for {operation} \
             within 500 ms (actual foreground HWND {:?}). Windows refused the foreground \
             change, usually because another window holds the foreground lock; no input \
             was sent. Retry, or use background delivery where the target accepts it.",
            target.0,
            actual.0
        );
    }
    // Focus and input both need the target's queue to be active, not just
    // the foreground pointer. Confirm it without attaching.
    if !wait_for_thread_activation(target, Duration::from_millis(500)) {
        let error = activation_not_processed_error(target, target, operation);
        let actual = unsafe { GetForegroundWindow() };
        if actual != target {
            return Err(crate::typing_turn::foreign_foreground_failure(
                anyhow::anyhow!("{error}; the foreign foreground was left unchanged"),
            ));
        }
        if !previous.0.is_null() && previous != target {
            crate::keyboard_dispatch::restore_if_target_still_foreground(actual == target, || {
                let _ = unsafe { SetForegroundWindow(previous) };
            });
        }
        return Err(error);
    }

    if unsafe { GetForegroundWindow() } != target {
        return Err(crate::typing_turn::foreign_foreground_failure(anyhow::anyhow!("foreground_unavailable: exact target lost foreground while awaiting activation; the foreign foreground was left unchanged")));
    }

    let Some(foreground_target) = crate::win32::capture_foreground_target(target.0 as usize as u64)
    else {
        let actual = unsafe { GetForegroundWindow() };
        if actual != target {
            return Err(crate::typing_turn::foreign_foreground_failure(anyhow::anyhow!("foreground_unavailable: exact target disappeared before {operation}; the foreign foreground was left unchanged")));
        }
        return Err(ForegroundNotRestored {
            error: anyhow::anyhow!("foreground_unavailable: exact target HWND {:?} could not be proven before {operation}; no key was sent", target.0),
            turn: TypingTurn::BindingLost,
        }.into());
    };

    let mut attachment: Option<InputQueueAttachment> = None;
    let mut turn = TypingTurn::NotSent;
    let result = (|| {
        let current = unsafe { GetForegroundWindow() };
        if !crate::keyboard_dispatch::still_foreground_after_activation_wait(
            target.0 as usize as u64,
            current.0 as usize as u64,
            foreground_matches_target_or_owned_window(foreground_target, current.0 as usize as u64),
        ) {
            turn = crate::typing_turn::unproven_target_foreground(current == target);
            bail!("foreground_unavailable: exact target or its identity was not proven before focus; no key was sent and the current foreground was left unchanged");
        }
        focus()?;
        let deadline = Instant::now() + Duration::from_millis(250);
        let actual = loop {
            let actual = unsafe { GetForegroundWindow() };
            if foreground_matches_target_or_owned_window(
                foreground_target,
                actual.0 as usize as u64,
            ) {
                break actual;
            }
            if Instant::now() >= deadline {
                break actual;
            }
            sleep(Duration::from_millis(10));
        };
        if !foreground_matches_target_or_owned_window(foreground_target, actual.0 as usize as u64) {
            turn = crate::typing_turn::unproven_target_foreground(actual == target);
            return Err(crate::keyboard_dispatch::failure_after_focus(format!(
                "foreground_unavailable: exact target HWND {:?} or a verified same-process owned window was not proven foreground while preparing {operation} (actual foreground HWND {:?}); no key was sent and the current foreground was left unchanged", target.0, actual.0
            )).into());
        }
        // The focus step may have moved the foreground to an owned window;
        // that window's thread must also have processed its activation before
        // the queue is shared (see `thread_activation_processed`).
        if !wait_for_thread_activation(actual, Duration::from_millis(500)) {
            let current = unsafe { GetForegroundWindow() };
            if current != actual {
                turn = crate::typing_turn::after_failed_post_focus_wait(true);
                return Err(crate::keyboard_dispatch::failure_after_focus("foreground_unavailable: foreground changed while waiting for activation; no key was sent and the foreign foreground was left unchanged").into());
            }
            if !foreground_matches_target_or_owned_window(
                foreground_target,
                current.0 as usize as u64,
            ) {
                turn = crate::typing_turn::unproven_target_foreground(true);
                return Err(crate::keyboard_dispatch::failure_after_focus("foreground_unavailable: the foreground window no longer proves the original target; no key was sent and the current foreground was left unchanged").into());
            }
            turn = crate::typing_turn::after_failed_post_focus_wait(false);
            return Err(crate::keyboard_dispatch::failure_after_focus(
                activation_not_processed_error(target, actual, operation),
            )
            .into());
        }
        // Activation can take the whole wait. Reprove foreground after it,
        // before attaching or sending through the system input queue.
        let current = unsafe { GetForegroundWindow() };
        if !crate::keyboard_dispatch::still_foreground_after_activation_wait(
            actual.0 as usize as u64,
            current.0 as usize as u64,
            foreground_matches_target_or_owned_window(foreground_target, current.0 as usize as u64),
        ) {
            turn = crate::typing_turn::unproven_target_foreground(current == actual);
            return Err(crate::keyboard_dispatch::failure_after_focus("foreground_unavailable: the target foreground or its identity changed while waiting for activation; no key was sent and the current foreground was left unchanged").into());
        }
        // Attach before inserting anything: attaching resets the shared key
        // state, which must not race with modifiers the body is about to send.
        // The confirmed recipient may be an owned window that came to the
        // front during activation or focus, after the preflight: refuse it if
        // it is a prompt, unreachable or a file dialog. Nothing was sent yet,
        // so the turn stays NotSent and the previous foreground is restored.
        if let Err(refusal) = crate::input_preflight::refuse_unchecked_owned_recipient(
            target.0 as usize as u64,
            current.0 as usize as u64,
        ) {
            return Err(refusal.into());
        }
        attachment = InputQueueAttachment::attach(actual);
        if crate::input::escape_abort::current_aborted() {
            return Err(crate::input::escape_abort::StrokeAborted {
                inserted: 0,
                released: Vec::new(),
            }
            .into());
        }
        body(attachment.as_ref(), foreground_target, &mut turn)
    })();
    // Input sent before the requested input is reported by the caller,
    // with_confirmed_foreground, on whatever error finally comes out.
    let mut result = result;

    // Keep the target foreground until its thread has read every inserted
    // event; restoring earlier hands the unread tail to another window (#4477).
    // Paced text already saw each unit read, so it skips the final drain.
    if result.is_ok() && turn != TypingTurn::Drained {
        turn = match attachment.as_ref() {
            Some(attachment) if attachment.wait_for_drain(Duration::from_secs(2)) => {
                TypingTurn::Drained
            }
            Some(attachment) => {
                // Same evidence as a stalled text unit: whether the target
                // thread still answers messages (busy in its own handler vs.
                // waiting on input it never gets) and where its focus is.
                let actual = unsafe { GetForegroundWindow() };
                result = if crate::input::escape_abort::current_aborted() {
                    Err(anyhow::anyhow!("foreground input aborted"))
                } else {
                    Err(anyhow::anyhow!(
                        "input_delivery_stalled: Windows did not confirm that the target read the \
                     {operation} input within 2000 ms. It was inserted and may still appear in \
                     the target. Nothing was retried; inspect the target before repeating it. \
                     Foreground window now: {fg}. {detail}",
                        fg = window_process_label(actual),
                        detail = attachment.stall_detail(actual),
                    ))
                };
                TypingTurn::Undrained
            }
            None => {
                if crate::input::escape_abort::sleep(Duration::from_millis(40)) {
                    TypingTurn::Settled
                } else {
                    result = Err(anyhow::anyhow!("foreground input aborted"));
                    TypingTurn::Undrained
                }
            }
        };
    }
    drop(attachment);
    if !restores_previous(turn) {
        // Marked even when the target was already in front: a caller that
        // fronted it (browser setup) must not restore its own prior window.
        return result.map_err(|error| ForegroundNotRestored { error, turn }.into());
    }
    if !previous.0.is_null() && previous != target {
        let actual = unsafe { GetForegroundWindow() };
        crate::keyboard_dispatch::restore_if_target_still_foreground(
            foreground_matches_target_or_owned_window(foreground_target, actual.0 as usize as u64),
            || {
                let _ = unsafe { SetForegroundWindow(previous) };
            },
        );
    }
    result
}

/// Unassigned virtual key used as a harmless input-drain sentinel (the same
/// "mask key" convention AutoHotkey uses): applications do not bind it and it
/// produces no character.
const DRAIN_SENTINEL_VK: VIRTUAL_KEY = VIRTUAL_KEY(0xE8);

enum UnitRead {
    Read,
    Short { sent: usize, cleanup: CleanupReport },
    Stalled,
}

/// The caller's thread attached to the foreground thread's input queue for
/// the duration of one foreground input transaction; detaches on drop.
///
/// Attaching makes this thread part of the target's input processing: the
/// two threads share one input queue, and Windows processes that queue in
/// order. Anything it queues for this thread (a sent message, or an event
/// for this thread in the shared queue) sits ahead of the target's keys
/// until this thread retrieves it. A thread that
/// holds the attachment and only answers sent messages therefore freezes the
/// target it waits on: the target stays responsive to sent messages but
/// reads no input until the attachment is dropped (release gate run
/// 45363565804). Every wait below goes through [`Self::idle`], which pumps
/// this thread's own queue completely, as `AttachThreadInput` requires of
/// every attached thread. Windows only returns this thread's own messages
/// there; input routed to the target's windows stays with the target. Input
/// routed to this thread instead (it owns no window, so it should never get
/// any) is counted in `misrouted_input` and never reported as read.
///
/// Attach only once the target thread has processed its activation
/// ([`thread_activation_processed`]): a pending activation in the shared
/// queue leaves it without a focus window, so keys and the activation itself
/// wait on this thread, which never reads input.
struct InputQueueAttachment {
    own_thread: u32,
    target_thread: u32,
    serviced: std::cell::Cell<u32>,
    /// Messages this thread retrieved from its own queue, from just before
    /// attaching.
    pumped: std::cell::Cell<u32>,
    /// Input messages Windows routed to this thread instead of the target.
    misrouted_input: std::cell::Cell<u32>,
    /// Records the messages other threads send this thread while attached,
    /// so a stall names them.
    sent_log: Option<SentMessageLog>,
    /// This thread's `GetQueueStatus` before and right after attaching.
    queue_before: u32,
    queue_attached: u32,
}

/// The calling thread's queue status (high word: kinds queued now; low word:
/// kinds added since the last check), for stall evidence.
fn own_queue_status() -> u32 {
    use windows::Win32::UI::WindowsAndMessaging::{GetQueueStatus, QS_ALLINPUT};
    unsafe { GetQueueStatus(QS_ALLINPUT) }
}

/// Retrieve and dispatch every message Windows has for the calling thread,
/// bounded per call. `PeekMessage` with no filter also delivers sent
/// messages and processes the events queued for this thread; it never
/// returns input that belongs to another thread's window. Input it does
/// return was routed to this thread, is not dispatched (this thread has no
/// window that wants it), and is counted in `misrouted_input`.
fn pump_own_queue(pumped: &std::cell::Cell<u32>, misrouted_input: &std::cell::Cell<u32>) {
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, MSG, PM_REMOVE, WM_INPUT, WM_KEYFIRST, WM_KEYLAST,
        WM_MOUSEFIRST, WM_MOUSELAST,
    };
    for _ in 0..64 {
        let mut msg = MSG::default();
        if !unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            return;
        }
        pumped.set(pumped.get().saturating_add(1));
        let input = (WM_KEYFIRST..=WM_KEYLAST).contains(&msg.message)
            || (WM_MOUSEFIRST..=WM_MOUSELAST).contains(&msg.message)
            || msg.message == WM_INPUT;
        if input {
            misrouted_input.set(misrouted_input.get().saturating_add(1));
            continue;
        }
        unsafe {
            DispatchMessageW(&msg);
        }
    }
}

thread_local! {
    /// (message, receiving window class) -> count, filled by
    /// [`record_sent_message`] while a [`SentMessageLog`] is installed.
    static SENT_MESSAGES: std::cell::RefCell<std::collections::BTreeMap<(u32, String), u32>> =
        const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
}

unsafe extern "system" fn record_sent_message(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::{CallNextHookEx, CWPSTRUCT};
    // HC_ACTION is 0; wParam is zero when another thread sent the message.
    if code == 0 && wparam.0 == 0 && lparam.0 != 0 {
        let cwp = &*(lparam.0 as *const CWPSTRUCT);
        let class = class_name(cwp.hwnd).unwrap_or_else(|| format!("{:?}", cwp.hwnd.0));
        SENT_MESSAGES.with(|log| {
            *log.borrow_mut().entry((cwp.message, class)).or_default() += 1;
        });
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// A `WH_CALLWNDPROC` hook on the calling thread only (no DLL, no other
/// process): it observes the sent messages this thread dispatches.
struct SentMessageLog(windows::Win32::UI::WindowsAndMessaging::HHOOK);

impl SentMessageLog {
    fn install() -> Option<Self> {
        use windows::Win32::System::Threading::GetCurrentThreadId;
        use windows::Win32::UI::WindowsAndMessaging::{SetWindowsHookExW, WH_CALLWNDPROC};
        SENT_MESSAGES.with(|log| log.borrow_mut().clear());
        unsafe {
            SetWindowsHookExW(
                WH_CALLWNDPROC,
                Some(record_sent_message),
                None,
                GetCurrentThreadId(),
            )
        }
        .ok()
        .map(Self)
    }

    /// The most frequent sent messages, as `0xMSG to Class xN`.
    fn summary() -> String {
        SENT_MESSAGES.with(|log| {
            let log = log.borrow();
            let mut entries: Vec<_> = log.iter().collect();
            entries.sort_by(|a, b| b.1.cmp(a.1));
            entries
                .iter()
                .take(4)
                .map(|((message, class), count)| format!("0x{message:04x} to {class} x{count}"))
                .collect::<Vec<_>>()
                .join(", ")
        })
    }
}

impl Drop for SentMessageLog {
    fn drop(&mut self) {
        let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::UnhookWindowsHookEx(self.0) };
    }
}

/// The calling thread's COM apartment, for stall evidence.
fn own_apartment() -> &'static str {
    use windows::Win32::System::Com::{
        CoGetApartmentType, APTTYPE, APTTYPEQUALIFIER, APTTYPE_MAINSTA, APTTYPE_MTA, APTTYPE_NA,
        APTTYPE_STA,
    };
    let mut kind = APTTYPE(0);
    let mut qualifier = APTTYPEQUALIFIER(0);
    match unsafe { CoGetApartmentType(&mut kind, &mut qualifier) } {
        Err(_) => "none",
        Ok(()) if kind == APTTYPE_STA || kind == APTTYPE_MAINSTA => "STA",
        Ok(()) if kind == APTTYPE_MTA => "MTA",
        Ok(()) if kind == APTTYPE_NA => "NA",
        Ok(()) => "other",
    }
}

impl InputQueueAttachment {
    fn attach(foreground: HWND) -> Option<Self> {
        use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
        let target_thread = unsafe { GetWindowThreadProcessId(foreground, None) };
        let own_thread = unsafe { GetCurrentThreadId() };
        if target_thread == 0 || target_thread == own_thread {
            return None;
        }
        // Retrieve what is already queued for this thread (this thread just
        // shared the previous foreground thread's queue for the handoff in
        // `force_foreground_attached`) before it joins the target's queue.
        let pumped = std::cell::Cell::new(0);
        pump_own_queue(&pumped, &std::cell::Cell::new(0));
        let before = own_queue_status();
        crate::keyboard_dispatch::attachment_if_succeeded(
            unsafe { AttachThreadInput(own_thread, target_thread, true) }.as_bool(),
            || Self {
                own_thread,
                target_thread,
                serviced: std::cell::Cell::new(0),
                pumped,
                misrouted_input: std::cell::Cell::new(0),
                sent_log: SentMessageLog::install(),
                queue_before: before,
                queue_attached: own_queue_status(),
            },
        )
    }

    /// Pump this thread's own share of the attached queue: sent messages,
    /// queued events and posted messages. Counts the steps that found a sent
    /// message waiting.
    fn pump(&self) {
        use windows::Win32::UI::WindowsAndMessaging::{GetQueueStatus, QS_SENDMESSAGE};
        let pending = unsafe { GetQueueStatus(QS_SENDMESSAGE) } >> 16 & QS_SENDMESSAGE.0;
        if pending != 0 {
            self.serviced.set(self.serviced.get().saturating_add(1));
        }
        pump_own_queue(&self.pumped, &self.misrouted_input);
    }

    /// Whether the target read the inserted sentinel: its toggle bit in the
    /// shared key state flipped, and no input went to this thread instead
    /// (this thread reading the sentinel would flip it too).
    fn read_by_target(&self, toggled: bool) -> bool {
        toggled && self.misrouted_input.get() == 0
    }

    /// One bounded wait step while attached: pump this thread's queue first.
    fn idle(&self, step: Duration) {
        self.pump();
        if step.is_zero() {
            std::thread::yield_now();
        } else {
            sleep(step);
        }
    }

    /// Diagnostic for a stall: how many times this thread had to answer a
    /// message sent to it while attached, and whether the target thread
    /// answers a WM_NULL within 200 ms.
    fn stall_detail(&self, target: HWND) -> String {
        use windows::Win32::UI::WindowsAndMessaging::{
            SendMessageTimeoutW, SMTO_ABORTIFHUNG, WM_NULL,
        };
        let responsive = unsafe {
            SendMessageTimeoutW(
                target,
                WM_NULL,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                200,
                None,
            )
        }
        .0 != 0;
        let (active, focus) = gui_thread_active_and_focus(target).unwrap_or_default();
        let sent = if self.sent_log.is_some() {
            SentMessageLog::summary()
        } else {
            "not recorded".to_owned()
        };
        format!(
            "Driver thread ({apartment}) answered {} sent-message batch(es) [{sent}] and \
             retrieved {} message(s) of its own ({} of them input meant for the target) while \
             attached; target thread {} WM_NULL within 200 ms; its queue's active HWND {:?}, \
             focus HWND {:?}, caption {}; driver queue status 0x{:08x} before attach, \
             0x{:08x} attached, 0x{:08x} now.",
            self.serviced.get(),
            self.pumped.get(),
            self.misrouted_input.get(),
            if responsive {
                "answered"
            } else {
                "did not answer"
            },
            active.0,
            focus.0,
            if caption_active(target) {
                "active"
            } else {
                "inactive"
            },
            self.queue_before,
            self.queue_attached,
            own_queue_status(),
            apartment = own_apartment(),
        )
    }

    /// Block until the foreground thread has retrieved all input inserted so
    /// far, bounded by `timeout`. A sentinel key press is appended behind the
    /// caller's events; while attached, `GetKeyState` reflects the shared
    /// queue's synchronous key state, whose toggle bit flips only when the
    /// target thread reads the sentinel key-down.
    fn wait_for_drain(&self, timeout: Duration) -> bool {
        use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
        let toggled = || unsafe { GetKeyState(DRAIN_SENTINEL_VK.0 as i32) } & 1;
        let before = toggled();
        let sentinel = [sentinel_key_input(false), sentinel_key_input(true)];
        let edges = sentinel.map(|input| key_edge(&input, Some(DRAIN_SENTINEL_VK.0)));
        let outcome = send_input_releasing(&sentinel, &edges, |inputs| unsafe {
            crate::input::delivery::send_input(inputs)
        });
        if outcome.sent != sentinel.len() {
            // This reserved no-name VK has no application meaning; a held
            // sentinel affects only its own key state.
            tracing::warn!(
                "foreground input drain: inserted {} of {} sentinel events; {}",
                outcome.sent,
                sentinel.len(),
                outcome.cleanup
            );
            sleep(Duration::from_millis(40));
            return false;
        }
        let deadline = Instant::now() + timeout;
        loop {
            if crate::input::escape_abort::current_aborted() {
                return false;
            }
            if self.read_by_target(toggled() != before) {
                return true;
            }
            if Instant::now() >= deadline {
                tracing::warn!(
                    "foreground input drain: target thread did not consume the sentinel within {} ms",
                    timeout.as_millis()
                );
                return false;
            }
            self.idle(Duration::from_millis(5));
        }
    }

    /// Insert `events`, then yield until the sentinel key-up is read or `timeout`.
    fn send_and_await_read(
        &self,
        events: &[INPUT],
        edges: &[KeyEdge],
        timeout: Duration,
    ) -> UnitRead {
        use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
        let before = unsafe { GetKeyState(DRAIN_SENTINEL_VK.0 as i32) } & 1;
        let outcome = send_input_releasing(events, edges, |inputs| unsafe {
            crate::input::delivery::send_input(inputs)
        });
        if outcome.sent < events.len() {
            return UnitRead::Short {
                sent: outcome.sent,
                cleanup: outcome.cleanup,
            };
        }
        let deadline = Instant::now() + timeout;
        loop {
            if crate::input::escape_abort::current_aborted() {
                return UnitRead::Stalled;
            }
            let state = unsafe { GetKeyState(DRAIN_SENTINEL_VK.0 as i32) };
            if self.read_by_target((state & 1) != before && state >= 0) {
                return UnitRead::Read;
            }
            if Instant::now() >= deadline {
                return UnitRead::Stalled;
            }
            self.idle(Duration::ZERO);
        }
    }
}

/// Whether `hwnd`'s frame is drawn active: set when its thread handles
/// `WM_NCACTIVATE(TRUE)` for a foreground activation.
fn caption_active(hwnd: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowInfo, WINDOWINFO};
    let mut info = WINDOWINFO {
        cbSize: std::mem::size_of::<WINDOWINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetWindowInfo(hwnd, &mut info) }.is_ok() && info.dwWindowStatus & 1 != 0
}

impl Drop for InputQueueAttachment {
    fn drop(&mut self) {
        self.sent_log = None;
        use windows::Win32::System::Threading::AttachThreadInput;
        let _ = unsafe { AttachThreadInput(self.own_thread, self.target_thread, false) };
    }
}

fn sentinel_key_input(up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: DRAIN_SENTINEL_VK,
                wScan: 0,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

enum TextUnit {
    Packet(u16),
    Return,
    Tab,
}

/// The planner's view of `units`: a high surrogate stays with its low one,
/// and Return and Tab are batch boundaries.
fn unit_kinds(units: &[TextUnit]) -> Vec<type_pacing::UnitKind> {
    use type_pacing::UnitKind;
    units
        .iter()
        .map(|unit| match unit {
            TextUnit::Return | TextUnit::Tab => UnitKind::Key,
            TextUnit::Packet(0xD800..=0xDBFF) => UnitKind::Lead,
            TextUnit::Packet(_) => UnitKind::Text,
        })
        .collect()
}

/// One readable VK_PACKET, or one Return. A supplementary scalar is two Packets (high, low).
fn text_units(text: &str) -> Vec<TextUnit> {
    let mut units = Vec::with_capacity(text.len());
    let mut prev_was_cr = false;
    for ch in text.chars() {
        match ch {
            '\n' if prev_was_cr => {
                prev_was_cr = false;
            }
            '\n' | '\r' => {
                units.push(TextUnit::Return);
                prev_was_cr = ch == '\r';
            }
            '\t' => {
                prev_was_cr = false;
                units.push(TextUnit::Tab);
            }
            _ => {
                prev_was_cr = false;
                let mut buf = [0u16; 2];
                for unit in ch.encode_utf16(&mut buf) {
                    units.push(TextUnit::Packet(*unit));
                }
            }
        }
    }
    units
}

/// The unit's key events followed by the drain sentinel, inserted by one SendInput.
fn unit_events(unit: &TextUnit) -> [INPUT; 4] {
    let (d, u) = unit_down_up(unit);
    [d, u, sentinel_key_input(false), sentinel_key_input(true)]
}

fn unit_down_up(unit: &TextUnit) -> (INPUT, INPUT) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_RETURN, VK_TAB};
    match unit {
        TextUnit::Packet(c) => (unicode_key_input(*c, false), unicode_key_input(*c, true)),
        TextUnit::Return => (key_input(VK_RETURN, false), key_input(VK_RETURN, true)),
        TextUnit::Tab => (key_input(VK_TAB, false), key_input(VK_TAB, true)),
    }
}

/// One batch's key events followed by one drain sentinel, for a single SendInput.
fn batch_events(units: &[TextUnit]) -> Vec<INPUT> {
    let mut events = Vec::with_capacity(units.len() * 2 + 2);
    for unit in units {
        let (d, u) = unit_down_up(unit);
        events.push(d);
        events.push(u);
    }
    events.push(sentinel_key_input(false));
    events.push(sentinel_key_input(true));
    events
}

fn unit_edges(unit: &TextUnit, events: &[INPUT; 4]) -> [KeyEdge; 4] {
    let source = unit_source_vk(unit);
    [
        key_edge(&events[0], source),
        key_edge(&events[1], source),
        key_edge(&events[2], Some(DRAIN_SENTINEL_VK.0)),
        key_edge(&events[3], Some(DRAIN_SENTINEL_VK.0)),
    ]
}

/// The source virtual key an event of a unit stands for, for release cleanup.
fn unit_source_vk(unit: &TextUnit) -> Option<u16> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_RETURN, VK_TAB};
    match unit {
        TextUnit::Packet(_) => None,
        TextUnit::Return => Some(VK_RETURN.0),
        TextUnit::Tab => Some(VK_TAB.0),
    }
}

/// One edge per event of the batch sequence, in the same order.
fn batch_edges(units: &[TextUnit], events: &[INPUT]) -> Vec<KeyEdge> {
    let mut edges = Vec::with_capacity(units.len() * 2 + 2);
    for (unit, pair) in units.iter().zip(events.chunks_exact(2)) {
        let source = unit_source_vk(unit);
        edges.push(key_edge(&pair[0], source));
        edges.push(key_edge(&pair[1], source));
    }
    let sentinel = Some(DRAIN_SENTINEL_VK.0);
    let last = events.len();
    edges.push(key_edge(&events[last - 2], sentinel));
    edges.push(key_edge(&events[last - 1], sentinel));
    edges
}

/// Build a single Unicode keyboard INPUT struct for one UTF-16 code unit,
/// either down (`up = false`) or up (`up = true`). Used by
/// [`send_text_synthesized`].
fn unicode_key_input(unit: u16, up: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// Build a single keyboard INPUT struct for `vk`, either down (`up = false`)
/// or up (`up = true`). Uses scancode + EXTENDEDKEY where applicable so the
/// target sees a hardware-like keystroke.
fn key_input(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) };
    scanned_key_input(vk, scan, up)
}

fn scanned_key_input(vk: VIRTUAL_KEY, scan: u32, up: bool) -> INPUT {
    let scan = scan as u16;
    let mut flags: KEYBD_EVENT_FLAGS = KEYBD_EVENT_FLAGS(0);
    // Scancode is more reliable than VK for some apps. EXTENDEDKEY flag
    // makes arrow / nav / right-side modifier keys work correctly.
    if scan != 0 {
        flags |= KEYEVENTF_SCANCODE;
    }
    if is_extended(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: if scan != 0 { VIRTUAL_KEY(0) } else { vk },
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn modifier_vk(name: &str) -> Option<VIRTUAL_KEY> {
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    match name.to_lowercase().as_str() {
        "ctrl" | "control" => Some(VK_CONTROL),
        "shift" => Some(VK_SHIFT),
        "alt" | "menu" | "option" => Some(VK_MENU),
        "win" | "meta" | "windows" | "cmd" | "command" => Some(VK_LWIN),
        _ => None,
    }
}

/// Build the SendInput `INPUT` events that HOLD the named modifier keys around a
/// pointer action: `(downs, ups)` where `downs` presses each modifier (in order)
/// and `ups` releases them (reverse order). A pointer path emits `downs`, does
/// the click, then emits `ups`. Unknown modifier names are skipped. Empty input
/// → two empty vecs (no-op). Lets the mouse SendInput path hold cmd/shift/alt/
/// ctrl exactly like `send_key_synthesized` does for keystrokes.
pub fn modifier_hold_inputs(modifiers: &[&str]) -> (Vec<INPUT>, Vec<INPUT>) {
    let (downs, ups, _) = modifier_hold_inputs_with_edges(modifiers);
    (downs, ups)
}

pub(crate) fn modifier_hold_inputs_with_edges(
    modifiers: &[&str],
) -> (Vec<INPUT>, Vec<INPUT>, Vec<KeyEdge>) {
    let mod_vks: Vec<VIRTUAL_KEY> = modifiers.iter().filter_map(|m| modifier_vk(m)).collect();
    let downs: Vec<INPUT> = mod_vks.iter().map(|v| key_input(*v, false)).collect();
    let ups: Vec<INPUT> = mod_vks.iter().rev().map(|v| key_input(*v, true)).collect();
    let edges = downs
        .iter()
        .zip(&mod_vks)
        .map(|(input, vk)| key_edge(input, Some(vk.0)))
        .collect();
    (downs, ups, edges)
}

fn is_extended(vk: VIRTUAL_KEY) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    matches!(
        vk,
        VK_DELETE
            | VK_INSERT
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_UP
            | VK_DOWN
            | VK_LEFT
            | VK_RIGHT
            | VK_RCONTROL
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
            | VK_NUMLOCK
            | VK_SNAPSHOT
    )
}

/// A key press resolved for one target window.
enum Press {
    /// A virtual key and its scan code on the layout that translates it.
    Key { vk: VIRTUAL_KEY, scan: u32 },
    /// A character the target's layout cannot type with one unshifted key;
    /// it goes through `type_text`'s Unicode path instead.
    Text(char),
}

/// A single printable character with no modifiers must type that character,
/// so it is resolved on the target thread's keyboard layout (#6181): on Thai
/// Kedmanee VK_3 types '-', and on AZERTY '3' needs Shift. Named keys and
/// chords such as ctrl+s stay on their virtual keys.
fn resolve_press(target: HWND, key: &str, modifiers: &[&str]) -> Result<Press> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyboardLayout, MapVirtualKeyExW, VkKeyScanExW,
    };
    let mut chars = key.chars();
    if let (Some(ch), None, true) = (chars.next(), chars.next(), modifiers.is_empty()) {
        if !ch.is_control() {
            // Letter names are case-insensitive, as on the other platforms:
            // "A" types what "a" types and does not add Shift.
            let ch = ch.to_ascii_lowercase();
            let hkl = unsafe { GetKeyboardLayout(GetWindowThreadProcessId(target, None)) };
            let vk = u16::try_from(ch as u32).ok().and_then(|unit| {
                crate::keycodes::unshifted_layout_key(unsafe { VkKeyScanExW(unit, hkl) })
            });
            return Ok(match vk {
                Some(vk) => Press::Key {
                    vk: VIRTUAL_KEY(vk),
                    scan: unsafe { MapVirtualKeyExW(vk as u32, MAPVK_VK_TO_VSC, Some(hkl)) },
                },
                None => Press::Text(ch),
            });
        }
    }
    let vk = key_name_to_vk(key)?;
    let scan = unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) };
    Ok(Press::Key { vk, scan })
}

fn key_name_to_vk(key: &str) -> Result<VIRTUAL_KEY> {
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    // Windows reserves the ASCII values themselves as the virtual-key codes
    // for A-Z and 0-9. Resolve the documented alphanumeric vocabulary
    // directly so it does not depend on the daemon thread having a current
    // keyboard layout, which VkKeyScanW requires.
    if let Some(vk) = crate::keycodes::ascii_alphanumeric_virtual_key_code(key) {
        return Ok(VIRTUAL_KEY(vk));
    }

    let vk = match key.to_lowercase().as_str() {
        "enter" | "return" => VK_RETURN,
        "tab" => VK_TAB,
        "escape" | "esc" => VK_ESCAPE,
        "space" | " " => VK_SPACE,
        "backspace" => VK_BACK,
        "delete" | "del" => VK_DELETE,
        "insert" | "ins" => VK_INSERT,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" | "pgup" => VK_PRIOR,
        "pagedown" | "pgdn" => VK_NEXT,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "f1" => VK_F1,
        "f2" => VK_F2,
        "f3" => VK_F3,
        "f4" => VK_F4,
        "f5" => VK_F5,
        "f6" => VK_F6,
        "f7" => VK_F7,
        "f8" => VK_F8,
        "f9" => VK_F9,
        "f10" => VK_F10,
        "f11" => VK_F11,
        "f12" => VK_F12,
        "ctrl" | "control" => VK_CONTROL,
        "shift" => VK_SHIFT,
        "alt" => VK_MENU,
        "win" | "windows" | "meta" | "command" | "cmd" => VK_LWIN,
        "capslock" => VK_CAPITAL,
        "numlock" => VK_NUMLOCK,
        _ => {
            // Single printable character.
            let ch = key
                .chars()
                .next()
                .ok_or_else(|| anyhow::anyhow!("Empty key name"))?;
            // VkKeyScanW returns VK in low byte.
            let vk_scan =
                unsafe { windows::Win32::UI::Input::KeyboardAndMouse::VkKeyScanW(ch as u16) };
            if vk_scan == -1i16 as u16 as i16 {
                bail!("Unknown key: {key}");
            }
            VIRTUAL_KEY((vk_scan & 0xFF) as u16)
        }
    };
    Ok(vk)
}

#[cfg(test)]
mod release_guard_tests {
    use super::*;
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_RCONTROL, VK_SHIFT};

    #[test]
    fn maps_real_builders_and_preserves_release_flags() {
        let inputs = [
            key_input(VK_RCONTROL, false),
            unicode_key_input(0xd83d, false),
        ];
        let edges = [
            key_edge(&inputs[0], Some(VK_RCONTROL.0)),
            key_edge(&inputs[1], None),
        ];
        assert!(matches!(edges[1].id, KeyId::Unicode(0xd83d)));
        assert!(matches!(
            edges[0].id,
            KeyId::Scan { extended: true, .. } | KeyId::Vk(_)
        ));
        let mut calls = 0;
        let outcome = send_input_releasing(&inputs, &edges, |batch| {
            calls += 1;
            if calls == 1 {
                1
            } else {
                assert_eq!(batch.len(), 1);
                let original = unsafe { inputs[0].Anonymous.ki };
                let release = unsafe { batch[0].Anonymous.ki };
                assert_eq!(release.wScan, original.wScan);
                assert_eq!(release.dwFlags.0, original.dwFlags.0 | KEYEVENTF_KEYUP.0);
                assert_ne!(release.dwFlags.0 & KEYEVENTF_EXTENDEDKEY.0, 0);
                1
            }
        });
        assert_eq!(outcome.cleanup.inserted, 1);
        let failure: anyhow::Error = crate::keyboard_dispatch::key_batch_failure(
            outcome.sent,
            inputs.len(),
            &outcome.cleanup,
        )
        .into();
        assert!(
            failure
                .downcast_ref::<crate::keyboard_dispatch::InputDispatchFailure>()
                .unwrap()
                .inserted_any
        );
        let packet = unit_events(&TextUnit::Packet(0xd83d));
        let packet_edges = unit_edges(&TextUnit::Packet(0xd83d), &packet);
        assert_eq!(packet_edges[0].id, KeyId::Unicode(0xd83d));
        let return_inputs = unit_events(&TextUnit::Return);
        let return_edges = unit_edges(&TextUnit::Return, &return_inputs);
        assert_eq!(
            return_edges[0].source_vk,
            Some(windows::Win32::UI::Input::KeyboardAndMouse::VK_RETURN.0)
        );
        assert_eq!(return_edges[2].id, KeyId::Vk(DRAIN_SENTINEL_VK.0));
        assert!(return_edges[3].up);
        let mut calls = 0;
        send_input_releasing(&packet, &packet_edges, |batch| {
            calls += 1;
            if calls == 1 {
                1
            } else {
                let flags = unsafe { batch[0].Anonymous.ki.dwFlags };
                assert_ne!(flags.0 & KEYEVENTF_UNICODE.0, 0);
                assert_ne!(flags.0 & KEYEVENTF_KEYUP.0, 0);
                1
            }
        });
        let (downs, _, mod_edges) = modifier_hold_inputs_with_edges(&["ctrl", "shift"]);
        assert_eq!(mod_edges[0].source_vk, Some(VK_CONTROL.0));
        assert_eq!(mod_edges[1].source_vk, Some(VK_SHIFT.0));
        assert_eq!(mod_edges[0].id, key_edge(&downs[0], Some(VK_CONTROL.0)).id);
    }

    #[test]
    fn fake_send_full_zero_and_partial_cleanup_outcomes() {
        let (events, _, edges) = modifier_hold_inputs_with_edges(&["ctrl", "shift", "win"]);
        for (first, second, expected_calls, expected_fragment) in [
            (3, 0, 1, "no corrective"),
            (0, 0, 1, "no corrective"),
            (2, 2, 2, "inserted corrective key-up events"),
            (2, 1, 2, "corrective key-ups were not all inserted (1 of 2)"),
        ] {
            let mut calls = 0;
            let outcome = send_input_releasing(&events, &edges, |batch| {
                calls += 1;
                if calls == 1 {
                    first
                } else {
                    assert_eq!(batch.len(), 2);
                    assert_eq!(unsafe { batch[0].Anonymous.ki.wScan }, unsafe {
                        events[1].Anonymous.ki.wScan
                    });
                    second
                }
            });
            assert_eq!(calls, expected_calls);
            if (first as usize) < events.len() {
                let failure: anyhow::Error = crate::keyboard_dispatch::key_batch_failure(
                    outcome.sent,
                    events.len(),
                    &outcome.cleanup,
                )
                .into();
                assert_eq!(
                    failure
                        .downcast_ref::<crate::keyboard_dispatch::InputDispatchFailure>()
                        .unwrap()
                        .inserted_any,
                    first > 0
                );
            }
            assert!(outcome.cleanup.to_string().contains(expected_fragment));
            if first == 2 && second == 1 {
                assert!(outcome.cleanup.to_string().contains("Ctrl"));
            }
        }
    }
}

#[cfg(test)]
mod xaml_host_detection_tests {
    use super::*;

    #[test]
    fn notepad_basename_is_ambiguous_not_sufficient() {
        // Windows 10's System32 notepad.exe is a classic Win32 app; Windows 11's
        // packaged notepad.exe is WinUI3. Same basename, so it must never be a
        // sufficient signal on its own.
        assert!(exe_basename_is_ambiguous_xaml_host("notepad.exe"));
        assert!(exe_basename_is_ambiguous_xaml_host("NOTEPAD.EXE"));
        assert!(!exe_basename_is_xaml_host("notepad.exe"));
    }

    #[test]
    fn unambiguous_uwp_basenames_still_decide_alone() {
        for exe in [
            "calculatorapp.exe",
            "calc.exe",
            "applicationframehost.exe",
            "photos.exe",
            "systemsettings.exe",
        ] {
            assert!(exe_basename_is_xaml_host(exe), "{exe}");
            assert!(!exe_basename_is_ambiguous_xaml_host(exe), "{exe}");
        }
        assert!(!exe_basename_is_xaml_host("mspaint.exe"));
        assert!(!exe_basename_is_ambiguous_xaml_host("mspaint.exe"));
    }

    #[test]
    fn packaged_paths_are_detected_case_insensitively() {
        assert!(is_packaged_exe_path(
            r"C:\Program Files\WindowsApps\Microsoft.WindowsNotepad_11.0_x64__8wekyb3d8bbwe\notepad.exe"
        ));
        assert!(is_packaged_exe_path(
            r"c:\program files\windowsapps\microsoft.windowscalculator_11.0_x64__8wekyb3d8bbwe\calculatorapp.exe"
        ));
        assert!(!is_packaged_exe_path(r"C:\Windows\System32\notepad.exe"));
        assert!(!is_packaged_exe_path(
            r"C:\Program Files\Notepad++\notepad++.exe"
        ));
    }

    #[test]
    fn basename_extraction_handles_both_separators_and_case() {
        assert_eq!(
            exe_basename_of(r"C:\Windows\System32\Notepad.EXE"),
            "notepad.exe"
        );
        assert_eq!(
            exe_basename_of("C:/Windows/System32/notepad.exe"),
            "notepad.exe"
        );
        assert_eq!(exe_basename_of("notepad.exe"), "notepad.exe");
    }

    #[test]
    fn xaml_host_classes_match_the_documented_set() {
        for cls in [
            "ApplicationFrameWindow",
            "WinUIDesktopWin32WindowClass",
            "Windows.UI.Core.CoreWindow",
            "Microsoft.UI.Content.DesktopChildSiteBridge",
        ] {
            assert!(is_xaml_host_class(cls), "{cls}");
        }
        // Classic Win32 top-level classes / child controls must NOT match.
        for cls in [
            "Notepad",
            "Edit",
            "msctls_statusbar32",
            "MSPaintApp",
            "Shell_TrayWnd",
        ] {
            assert!(!is_xaml_host_class(cls), "{cls}");
        }
    }

    #[test]
    fn notepad_routes_as_xaml_only_with_corroboration() {
        let classic = r"C:\Windows\System32\notepad.exe";
        let packaged = r"C:\Program Files\WindowsApps\Microsoft.WindowsNotepad_11.0_x64__8wekyb3d8bbwe\Notepad\Notepad.exe";
        assert!(!exe_path_routes_as_xaml(classic, || false));
        assert!(exe_path_routes_as_xaml(classic, || true));
        assert!(exe_path_routes_as_xaml(packaged, || false));
        assert!(exe_path_routes_as_xaml(
            r"C:\Windows\SystemApps\SystemSettings.exe",
            || false
        ));
        assert!(!exe_path_routes_as_xaml(
            r"C:\Windows\System32\mspaint.exe",
            || true
        ));
    }

    #[test]
    fn null_hwnd_has_no_xaml_descendant() {
        assert!(!has_xaml_descendant_window(0));
    }
}

#[cfg(test)]
mod extended_key_tests {
    use super::*;

    #[test]
    fn windows_key_presses_and_releases_carry_the_extended_key_flag() {
        // The left Windows key's scan code is 0xE05B; without the extended
        // flag, Windows treats it as an unrelated key and shortcuts such as
        // Win+S do nothing.
        let (downs, ups) = modifier_hold_inputs(&["win"]);
        assert_eq!((downs.len(), ups.len()), (1, 1));
        for input in downs.iter().chain(&ups) {
            let flags = unsafe { input.Anonymous.ki.dwFlags };
            assert_ne!(flags.0 & KEYEVENTF_EXTENDEDKEY.0, 0, "{flags:?}");
        }
    }
}

#[cfg(test)]
mod text_unit_tests {
    use super::*;

    #[test]
    fn cjk_issue_fixture_is_three_packets() {
        assert!(matches!(
            text_units("二等座").as_slice(),
            [
                TextUnit::Packet(0x4E8C),
                TextUnit::Packet(0x7B49),
                TextUnit::Packet(0x5EA7)
            ]
        ));
    }

    #[test]
    fn emoji_is_two_surrogate_packets() {
        assert!(matches!(
            text_units("🙂").as_slice(),
            [TextUnit::Packet(0xD83D), TextUnit::Packet(0xDE42)]
        ));
    }

    #[test]
    fn crlf_and_lone_breaks_are_one_return_each() {
        assert!(matches!(
            text_units("a\r\nb\rc\nd").as_slice(),
            [
                TextUnit::Packet(0x61),
                TextUnit::Return,
                TextUnit::Packet(0x62),
                TextUnit::Return,
                TextUnit::Packet(0x63),
                TextUnit::Return,
                TextUnit::Packet(0x64),
            ]
        ));
    }

    #[test]
    fn newline_then_cr_is_two_returns() {
        assert!(matches!(
            text_units("\n\r").as_slice(),
            [TextUnit::Return, TextUnit::Return]
        ));
    }

    #[test]
    fn tab_is_a_key_of_its_own() {
        assert!(matches!(
            text_units("a\tb").as_slice(),
            [
                TextUnit::Packet(0x61),
                TextUnit::Tab,
                TextUnit::Packet(0x62)
            ]
        ));
        for input in &unit_events(&TextUnit::Tab)[..2] {
            let flags = unsafe { input.Anonymous.ki.dwFlags };
            assert_eq!(flags.0 & KEYEVENTF_UNICODE.0, 0);
        }
    }

    #[test]
    fn batches_never_split_a_surrogate_pair_or_cross_a_key() {
        let text = format!(
            "{}\u{1F600}\n{}\t{}",
            "a".repeat(15),
            "b".repeat(40),
            "\u{1F642}".repeat(9)
        );
        let units = text_units(&text);
        let kinds = unit_kinds(&units);
        let mut next = 0;
        for range in type_pacing::plan_chunks(&kinds, type_pacing::BATCH_UNITS) {
            assert_eq!(range.start, next);
            next = range.end;
            let batch = &units[range];
            assert!(batch.len() <= type_pacing::BATCH_UNITS);
            // A batch holds either one key or only packets, and ends on a
            // pair boundary.
            let keys = batch
                .iter()
                .filter(|u| !matches!(u, TextUnit::Packet(_)))
                .count();
            assert!(keys == 0 || batch.len() == 1);
            if let Some(TextUnit::Packet(last)) = batch.last() {
                assert!(!(0xD800..=0xDBFF).contains(last));
            }
            // One SendInput per batch: two events per unit plus the sentinel pair.
            assert_eq!(batch_events(batch).len(), batch.len() * 2 + 2);
        }
        assert_eq!(next, units.len());
    }

    #[test]
    fn empty_text_has_no_units() {
        assert!(text_units("").is_empty());
    }

    #[test]
    fn packet_events_are_unicode_then_sentinel() {
        let events = unit_events(&TextUnit::Packet(0x4E8C));
        let keys: Vec<_> = events
            .iter()
            .map(|input| unsafe { input.Anonymous.ki })
            .collect();
        assert_eq!(keys[0].wVk.0, 0);
        assert_eq!(keys[1].wVk.0, 0);
        assert_ne!(keys[0].dwFlags.0 & KEYEVENTF_UNICODE.0, 0);
        assert_ne!(keys[1].dwFlags.0 & KEYEVENTF_UNICODE.0, 0);
        assert_eq!(keys[0].dwFlags.0 & KEYEVENTF_KEYUP.0, 0);
        assert_ne!(keys[1].dwFlags.0 & KEYEVENTF_KEYUP.0, 0);
        assert_ne!(keys[3].dwFlags.0 & KEYEVENTF_KEYUP.0, 0);
        assert_eq!(keys[2].wVk.0, 0xE8);
        assert_eq!(keys[3].wVk.0, 0xE8);
    }

    #[test]
    fn return_events_are_not_unicode() {
        let events = unit_events(&TextUnit::Return);
        for input in &events[..2] {
            let flags = unsafe { input.Anonymous.ki.dwFlags };
            assert_eq!(flags.0 & KEYEVENTF_UNICODE.0, 0);
        }
    }
}

#[cfg(test)]
mod post_text_unit_tests {
    use super::*;

    fn packets(text: &str) -> Vec<Option<u16>> {
        text_units(text)
            .into_iter()
            .map(|u| match u {
                TextUnit::Packet(c) => Some(c),
                TextUnit::Return | TextUnit::Tab => None,
            })
            .collect()
    }

    #[test]
    fn supplementary_scalar_is_two_surrogate_units() {
        assert_eq!(packets("\u{1F600}"), vec![Some(0xD83D), Some(0xDE00)]);
    }

    #[test]
    fn crlf_is_one_return_and_symbols_survive() {
        assert_eq!(
            packets("a\r\nb\n~é"),
            vec![Some(97), None, Some(98), None, Some(126), Some(0xE9)]
        );
    }
}

/// Micro-benchmark and correctness check for background `WM_CHAR` text
/// delivery into a real EDIT control. Run on a Windows desktop session:
/// `cargo test -p platform-windows --lib bench_post_type_text -- --ignored --nocapture`
#[cfg(test)]
mod type_text_bench {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::time::Instant;
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, GetWindowTextLengthW, GetWindowTextW,
        PeekMessageW, SetWindowTextW, TranslateMessage, MSG, PM_REMOVE, WINDOW_EX_STYLE,
        WINDOW_STYLE, WS_POPUP,
    };

    /// An EDIT control with its own message pump on a worker thread.
    struct Edit {
        hwnd: HWND,
        stop: Arc<AtomicBool>,
        pump: Option<std::thread::JoinHandle<()>>,
    }

    impl Edit {
        fn new() -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let pump_stop = stop.clone();
            let (tx, rx) = mpsc::channel();
            let pump = std::thread::spawn(move || unsafe {
                let instance = GetModuleHandleW(None).expect("module handle");
                // ES_MULTILINE (0x4) so a long text is not clipped to one line.
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("EDIT"),
                    w!(""),
                    WINDOW_STYLE(WS_POPUP.0 | 0x0004),
                    0,
                    0,
                    400,
                    200,
                    None,
                    None,
                    Some(instance.into()),
                    None,
                )
                .expect("create EDIT control");
                tx.send(hwnd.0 as isize).expect("send handle");
                let mut msg = MSG::default();
                while !pump_stop.load(Ordering::Acquire) {
                    if PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        // Like a real application loop: a posted WM_KEYDOWN
                        // becomes the WM_CHAR the control inserts.
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    } else {
                        std::thread::sleep(Duration::from_micros(200));
                    }
                }
                let _ = DestroyWindow(hwnd);
            });
            let hwnd = rx
                .recv_timeout(Duration::from_secs(10))
                .expect("EDIT control created");
            Self {
                hwnd: HWND(hwnd as *mut _),
                stop,
                pump: Some(pump),
            }
        }

        fn text(&self) -> String {
            unsafe {
                let len = GetWindowTextLengthW(self.hwnd);
                let mut buf = vec![0u16; len as usize + 1];
                let got = GetWindowTextW(self.hwnd, &mut buf);
                String::from_utf16_lossy(&buf[..got as usize])
            }
        }

        fn clear(&self) {
            unsafe {
                let _ = SetWindowTextW(self.hwnd, w!(""));
            }
        }
    }

    impl Drop for Edit {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(pump) = self.pump.take() {
                let _ = pump.join();
            }
        }
    }

    #[test]
    #[ignore = "benchmark; needs an interactive Windows desktop session"]
    fn bench_post_type_text() {
        let edit = Edit::new();
        let text = "The quick brown fox jumps over the lazy dog, then types 1234567890 in a field.";
        let n = text.chars().count();
        // 30 is the old default; 0 is the new one.
        for (label, delay_ms) in [
            ("paced (before, delay_ms=30)", 30u64),
            ("batched (after, delay_ms=0)", 0),
        ] {
            let mut runs = Vec::new();
            for _ in 0..9 {
                edit.clear();
                let started = Instant::now();
                post_type_text_with_delay(edit.hwnd.0 as u64, text, delay_ms).expect("post");
                runs.push(started.elapsed().as_secs_f64() * 1000.0);
                assert_eq!(
                    edit.text(),
                    text,
                    "{label}: every character landed in order"
                );
            }
            runs.sort_by(|a, b| a.total_cmp(b));
            eprintln!(
                "BENCH wm_char {label} chars={n} p50_ms={:.1} min_ms={:.1} max_ms={:.1}",
                runs[4], runs[0], runs[8]
            );
        }
    }

    #[test]
    #[ignore = "needs an interactive Windows desktop session"]
    fn batched_post_keeps_order_with_a_tab_between_batches() {
        let edit = Edit::new();
        let text = "alpha beta gamma delta epsilon\tzeta eta theta iota kappa lambda";
        post_type_text_with_delay(edit.hwnd.0 as u64, text, 0).expect("post");
        assert_eq!(edit.text(), text);
    }
}

/// A driver thread attached to the target's input queue must answer messages
/// the target sends it while it waits for the target to read input. Before
/// this, the wait spun without servicing sent messages, so a target that sent
/// one froze until the driver detached, read nothing within 2000 ms and the
/// driver reported `text_delivery_stalled` (WPF harness, run 45020095461: the
/// text appeared right after the stall, with the caret frozen during it).
#[cfg(test)]
mod attached_wait_services_sent_messages {
    use super::*;
    use std::sync::mpsc;
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, PeekMessageW, SendMessageTimeoutW, MSG,
        PM_REMOVE, SMTO_NORMAL, WINDOW_EX_STYLE, WM_NULL, WS_POPUP,
    };

    fn popup() -> HWND {
        unsafe {
            let instance = GetModuleHandleW(None).expect("module handle");
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                10,
                10,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .expect("create popup")
        }
    }

    #[test]
    fn attached_wait_answers_a_message_the_target_sends() {
        // The waiting thread owns a window the target can send to.
        let own = popup();
        let own_addr = own.0 as isize;
        let (target_tx, target_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel();
        let target = std::thread::spawn(move || unsafe {
            let hwnd = popup();
            target_tx.send(hwnd.0 as isize).expect("send target hwnd");
            go_rx.recv().expect("start signal");
            let started = Instant::now();
            let answered = SendMessageTimeoutW(
                HWND(own_addr as *mut _),
                WM_NULL,
                WPARAM(0),
                LPARAM(0),
                SMTO_NORMAL,
                3000,
                None,
            )
            .0 != 0;
            done_tx
                .send((answered, started.elapsed()))
                .expect("send result");
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
            let _ = DestroyWindow(hwnd);
        });
        let target_hwnd = HWND(target_rx.recv().expect("target hwnd") as *mut _);
        let attachment = InputQueueAttachment::attach(target_hwnd).expect("attach input queues");
        go_tx.send(()).expect("start target");

        let deadline = Instant::now() + Duration::from_secs(2);
        let result = loop {
            if let Ok(result) = done_rx.try_recv() {
                break Some(result);
            }
            if Instant::now() >= deadline {
                break None;
            }
            attachment.idle(Duration::from_millis(5));
        };
        drop(attachment);
        let (answered, elapsed) = result.unwrap_or_else(|| {
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("target finished")
        });
        target.join().expect("target thread");
        unsafe {
            let _ = DestroyWindow(own);
        }
        assert!(answered, "the target's sent message was never answered");
        assert!(
            elapsed < Duration::from_secs(1),
            "the attached wait answered the target's sent message only after {elapsed:?}"
        );
    }
}

/// While attached, the driver thread must take everything Windows queues for
/// it, not only sent messages: whatever it leaves sits in the shared queue
/// ahead of the target's input (release gate run 45363565804: the target
/// answered WM_NULL yet read none of the 16 inserted units until the driver
/// detached). Input it is handed instead of the target never counts as read.
#[cfg(test)]
mod attached_wait_pumps_own_queue {
    use super::*;
    use std::sync::mpsc;
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, PeekMessageW, PostThreadMessageW, MSG,
        PM_NOREMOVE, PM_REMOVE, WINDOW_EX_STYLE, WM_APP, WS_POPUP,
    };

    fn popup() -> HWND {
        unsafe {
            let instance = GetModuleHandleW(None).expect("module handle");
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                10,
                10,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .expect("create popup")
        }
    }

    /// A pumping target thread with one window, alive until `stop` is sent.
    fn target_thread() -> (HWND, mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let (hwnd_tx, hwnd_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let join = std::thread::spawn(move || unsafe {
            let hwnd = popup();
            hwnd_tx.send(hwnd.0 as isize).expect("send hwnd");
            while stop_rx.try_recv().is_err() {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                sleep(Duration::from_millis(5));
            }
            let _ = DestroyWindow(hwnd);
        });
        let hwnd = HWND(hwnd_rx.recv().expect("target hwnd") as *mut _);
        (hwnd, stop_tx, join)
    }

    #[test]
    fn attached_wait_retrieves_a_message_posted_to_the_driver_thread() {
        let (target, stop, join) = target_thread();
        let attachment = InputQueueAttachment::attach(target).expect("attach input queues");
        let before = attachment.pumped.get();
        unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_APP + 7, WPARAM(0), LPARAM(0)) }
            .expect("post to the driver thread");
        attachment.idle(Duration::ZERO);
        let mut msg = MSG::default();
        let left =
            unsafe { PeekMessageW(&mut msg, None, WM_APP + 7, WM_APP + 7, PM_NOREMOVE) }.as_bool();
        let pumped = attachment.pumped.get() - before;
        drop(attachment);
        let _ = stop.send(());
        join.join().expect("target thread");
        assert!(
            !left,
            "the attached wait left a message queued for the driver thread"
        );
        assert!(pumped >= 1, "the attached wait retrieved nothing");
    }

    #[test]
    fn input_handed_to_the_driver_thread_is_never_read_by_the_target() {
        let (target, stop, join) = target_thread();
        let own = popup();
        let attachment = InputQueueAttachment::attach(target).expect("attach input queues");
        assert!(attachment.read_by_target(true));
        unsafe { PostMessageW(Some(own), WM_KEYDOWN, WPARAM(0x41), LPARAM(1)) }
            .expect("post a key to the driver thread's window");
        attachment.idle(Duration::ZERO);
        let misrouted = attachment.misrouted_input.get();
        let read = attachment.read_by_target(true);
        drop(attachment);
        unsafe {
            let _ = DestroyWindow(own);
        }
        let _ = stop.send(());
        join.join().expect("target thread");
        assert_eq!(misrouted, 1);
        assert!(
            !read,
            "a sentinel toggle cannot prove the target read input"
        );
    }
}

#[cfg(test)]
mod thread_activation_tests {
    use super::*;
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
    };

    #[test]
    fn a_window_its_thread_has_not_activated_is_not_ready_for_attachment() {
        // GetForegroundWindow can already name a window whose thread has not
        // read its activation; only the thread's own active HWND proves it.
        // A fresh, never-activated window is that state.
        let hwnd = unsafe {
            let instance = GetModuleHandleW(None).expect("module handle");
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                10,
                10,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .expect("create popup")
        };
        let ready = thread_activation_processed(hwnd);
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        assert!(!ready);
        assert!(!thread_activation_processed(HWND(std::ptr::null_mut())));
    }
}

/// A target whose UI thread is busy when the driver brings it to the
/// foreground: the activation stays queued until the thread pumps again.
/// Foreground text must still reach it once it does (WPF harness, release
/// gate run 45363565804: 0 of 32 units read while the title bar stayed
/// inactive, then the window activated the moment the driver detached).
#[cfg(test)]
mod busy_target_activation_tests {
    use super::*;
    use std::sync::{mpsc, Mutex};
    use windows::core::w;
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{SetActiveWindow, SetFocus};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        PostQuitMessage, PostThreadMessageW, RegisterClassW, TranslateMessage, MSG,
        WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_DESTROY, WM_QUIT, WNDCLASSW, WS_OVERLAPPEDWINDOW,
        WS_VISIBLE,
    };

    const WM_BUSY: u32 = WM_APP + 1;
    const WM_SELF_ACTIVATE: u32 = WM_APP + 2;
    static TYPED: Mutex<Vec<u16>> = Mutex::new(Vec::new());

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_CHAR => {
                TYPED.lock().unwrap().push(wparam.0 as u16);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn register() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| unsafe {
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: GetModuleHandleW(None).expect("module handle").into(),
                lpszClassName: w!("CuaBusyTargetActivation"),
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0, "register window class");
        });
    }

    /// A top-level window on its own pumping thread. A posted `WM_BUSY`
    /// makes the thread stop pumping until `release` is signalled.
    struct UiThread {
        hwnd: HWND,
        thread_id: u32,
        busy: mpsc::Receiver<()>,
        release: mpsc::Sender<()>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl UiThread {
        fn spawn(x: i32) -> Self {
            register();
            let (ready_tx, ready_rx) = mpsc::channel();
            let (busy_tx, busy_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let join = std::thread::spawn(move || unsafe {
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("CuaBusyTargetActivation"),
                    w!("cua busy target"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    x,
                    100,
                    300,
                    200,
                    None,
                    None,
                    Some(GetModuleHandleW(None).expect("module handle").into()),
                    None,
                )
                .expect("create window");
                ready_tx
                    .send((hwnd.0 as isize, GetCurrentThreadId()))
                    .expect("send hwnd");
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    if msg.hwnd.0.is_null() && msg.message == WM_SELF_ACTIVATE {
                        // A window its own thread activates while another
                        // app is foreground: active in its queue only.
                        let _ = SetActiveWindow(hwnd);
                        let _ = SetFocus(Some(hwnd));
                        busy_tx.send(()).expect("self-activated");
                        continue;
                    }
                    if msg.hwnd.0.is_null() && msg.message == WM_BUSY {
                        busy_tx.send(()).expect("busy");
                        let _ = release_rx.recv();
                        continue;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            });
            let (hwnd, thread_id) = ready_rx.recv().expect("window ready");
            Self {
                hwnd: HWND(hwnd as *mut _),
                thread_id,
                busy: busy_rx,
                release: release_tx,
                join: Some(join),
            }
        }

        fn block(&self) {
            unsafe { PostThreadMessageW(self.thread_id, WM_BUSY, WPARAM(0), LPARAM(0)) }
                .expect("post busy");
            self.busy
                .recv_timeout(Duration::from_secs(5))
                .expect("ui thread blocked");
        }

        fn activate_itself(&self) {
            unsafe { PostThreadMessageW(self.thread_id, WM_SELF_ACTIVATE, WPARAM(0), LPARAM(0)) }
                .expect("post self-activate");
            self.busy
                .recv_timeout(Duration::from_secs(5))
                .expect("ui thread self-activated");
        }

        fn unblock(&self) {
            let _ = self.release.send(());
        }
    }

    impl Drop for UiThread {
        fn drop(&mut self) {
            self.unblock();
            unsafe {
                let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }

    fn state(label: &str, hwnd: HWND) {
        let (active, focus) = gui_thread_active_and_focus(hwnd).unwrap_or_default();
        let mut fg_info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let _ = unsafe { GetGUIThreadInfo(0, &mut fg_info) };
        eprintln!(
            "[busy-target] {label}: fg={:?} target={:?} queue_active={:?} queue_focus={:?} \
             caption_active={} activation_processed={} fg_thread_active={:?} \
             fg_thread_focus={:?}",
            unsafe { GetForegroundWindow() }.0,
            hwnd.0,
            active.0,
            focus.0,
            caption_active(hwnd),
            thread_activation_processed(hwnd),
            fg_info.hwndActive.0,
            fg_info.hwndFocus.0,
        );
    }

    fn bring_forward(hwnd: HWND) {
        let _ = unsafe { crate::input::force_foreground_assisted(hwnd) };
        assert!(
            wait_for_exact_foreground(hwnd, Duration::from_secs(2)),
            "window did not become foreground"
        );
    }

    fn wait_caption(hwnd: HWND, active: bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if caption_active(hwnd) == active {
                return true;
            }
            sleep(Duration::from_millis(10));
        }
        false
    }

    /// A target that activated itself while in the background (as WPF does
    /// on `Window.Activate`) has an active and focused window in its own
    /// queue before the driver brings it forward, so that queue state does
    /// not prove the foreground activation was processed.
    #[test]
    #[ignore = "activates windows on the interactive desktop; ci-rust-windows.yml selects it"]
    fn foreground_text_reaches_a_target_that_activated_itself_in_the_background() {
        self_activated_case(true);
    }

    #[test]
    #[ignore = "activates windows on the interactive desktop; ci-rust-windows.yml selects it"]
    fn foreground_text_reaches_an_idle_target_that_activated_itself_in_the_background() {
        self_activated_case(false);
    }

    fn self_activated_case(busy: bool) {
        let target = UiThread::spawn(100);
        let other = UiThread::spawn(500);
        bring_forward(target.hwnd);
        assert!(wait_caption(target.hwnd, true), "target never activated");
        bring_forward(other.hwnd);
        assert!(wait_caption(target.hwnd, false), "target never deactivated");
        target.activate_itself();
        state("target self-activated in background", target.hwnd);

        if busy {
            target.block();
        }
        TYPED.lock().unwrap().clear();
        let hwnd = target.hwnd.0 as usize as u64;
        let typing = std::thread::spawn(move || send_text_synthesized(hwnd, "abc"));
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(300) {
            state("self-activated, activation pending", target.hwnd);
            sleep(Duration::from_millis(50));
        }
        target.unblock();
        let result = typing.join().expect("typing thread");
        state("self-activated, after typing", target.hwnd);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && TYPED.lock().unwrap().len() < 3 {
            sleep(Duration::from_millis(10));
        }
        let typed = String::from_utf16_lossy(&TYPED.lock().unwrap());
        eprintln!(
            "[busy-target] self-activated result={:?} typed={typed:?} after {:?}",
            result.as_ref().map_err(|e| e.to_string()),
            started.elapsed()
        );
        drop(other);
        drop(target);
        result.expect("foreground text delivery");
        assert_eq!(typed, "abc");
    }

    /// The window the driver takes the foreground from belongs to a thread
    /// that is busy (not reading its queue) during the switch.
    #[test]
    #[ignore = "activates windows on the interactive desktop; ci-rust-windows.yml selects it"]
    fn foreground_text_reaches_a_target_when_the_previous_foreground_is_busy() {
        let target = UiThread::spawn(100);
        let other = UiThread::spawn(500);
        bring_forward(target.hwnd);
        assert!(wait_caption(target.hwnd, true), "target never activated");
        bring_forward(other.hwnd);
        assert!(wait_caption(target.hwnd, false), "target never deactivated");
        other.block();
        TYPED.lock().unwrap().clear();
        let hwnd = target.hwnd.0 as usize as u64;
        let started = Instant::now();
        let typing = std::thread::spawn(move || send_text_synthesized(hwnd, "abc"));
        while started.elapsed() < Duration::from_millis(300) {
            state("previous busy, typing", target.hwnd);
            sleep(Duration::from_millis(50));
        }
        other.unblock();
        let result = typing.join().expect("typing thread");
        state("previous busy, after typing", target.hwnd);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && TYPED.lock().unwrap().len() < 3 {
            sleep(Duration::from_millis(10));
        }
        let typed = String::from_utf16_lossy(&TYPED.lock().unwrap());
        eprintln!(
            "[busy-target] previous busy result={:?} typed={typed:?} after {:?}",
            result.as_ref().map_err(|e| e.to_string()),
            started.elapsed()
        );
        drop(other);
        drop(target);
        result.expect("foreground text delivery");
        assert_eq!(typed, "abc");
    }

    #[test]
    #[ignore = "activates windows on the interactive desktop; ci-rust-windows.yml selects it"]
    fn foreground_text_reaches_a_target_busy_when_activated() {
        let target = UiThread::spawn(100);
        let other = UiThread::spawn(500);

        // The target has been active before, then lost the foreground: its
        // queue still remembers an active window.
        bring_forward(target.hwnd);
        assert!(wait_caption(target.hwnd, true), "target never activated");
        state("target active", target.hwnd);
        bring_forward(other.hwnd);
        assert!(wait_caption(target.hwnd, false), "target never deactivated");
        state("target in background", target.hwnd);

        // The target's UI thread is busy when the driver activates it.
        target.block();
        TYPED.lock().unwrap().clear();
        let hwnd = target.hwnd.0 as usize as u64;
        let typing = std::thread::spawn(move || send_text_synthesized(hwnd, "abc"));
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(300) {
            state("activation pending", target.hwnd);
            sleep(Duration::from_millis(50));
        }
        target.unblock();
        let result = typing.join().expect("typing thread");
        state("after typing", target.hwnd);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && TYPED.lock().unwrap().len() < 3 {
            sleep(Duration::from_millis(10));
        }
        let typed = String::from_utf16_lossy(&TYPED.lock().unwrap());
        eprintln!(
            "[busy-target] result={:?} typed={typed:?} after {:?}",
            result.as_ref().map_err(|e| e.to_string()),
            started.elapsed()
        );
        drop(other);
        drop(target);
        result.expect("foreground text delivery");
        assert_eq!(typed, "abc");
    }
}

#[cfg(test)]
mod prior_input_tests {
    use super::*;
    use crate::input_refusal::{
        mark_prior_inputs, InputRefused, ACTIVATION_ASSIST, FOCUS_CLICK, SAVE_PANEL_RESTRICTED,
    };

    fn late_refusal() -> anyhow::Error {
        anyhow::Error::new(InputRefused::new(
            SAVE_PANEL_RESTRICTED,
            "owned_file_dialog_unchecked",
            "A file dialog came to the front. Nothing was sent.",
        ))
    }

    fn prepared(structured: &serde_json::Value, place: &str) -> Vec<String> {
        let list = if place == "top" {
            &structured["prepared_side_effects"]
        } else {
            &structured["refusal"]["prepared_side_effects"]
        };
        list.as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn a_cancellation_replacing_a_refusal_keeps_assist_and_click() {
        for effects in [
            vec![ACTIVATION_ASSIST],
            vec![FOCUS_CLICK],
            vec![ACTIVATION_ASSIST, FOCUS_CLICK],
        ] {
            let previous = mark_prior_inputs(late_refusal(), &effects);
            let aborted = aborted_error(Some(&previous), 0, Some(TypingTurn::BindingLost), &[]);
            let result = foreground_input_error(aborted);
            let structured = result.structured_content.clone().unwrap();
            assert_eq!(structured["code"], "aborted_by_user", "{effects:?}");
            assert_eq!(structured["nothing_sent"], false, "{effects:?}");
            assert_eq!(structured["foreground_restored"], false, "{effects:?}");
            for effect in &effects {
                assert!(
                    prepared(&structured, "top").iter().any(|e| e == effect),
                    "{effects:?}"
                );
                assert!(
                    prepared(&structured, "refusal").iter().any(|e| e == effect),
                    "{effects:?}"
                );
            }
        }
    }

    #[test]
    fn the_foreground_envelope_reports_prior_input_with_nothing_inserted() {
        let envelope: anyhow::Error = ForegroundNotRestored {
            error: anyhow::Error::new(crate::input::escape_abort::StrokeAborted {
                inserted: 0,
                released: Vec::new(),
            }),
            turn: TypingTurn::BindingLost,
        }
        .into();
        let error = mark_prior_inputs(envelope, &[FOCUS_CLICK]);
        let result = foreground_input_error(error);
        let structured = result.structured_content.clone().unwrap();
        assert_eq!(structured["nothing_sent"], false);
        assert_eq!(structured["foreground_restored"], false);
        assert_eq!(prepared(&structured, "top"), vec![FOCUS_CLICK.to_string()]);
        assert_eq!(
            prepared(&structured, "refusal"),
            vec![FOCUS_CLICK.to_string()]
        );
    }

    #[test]
    fn a_refusal_is_reported_once_however_often_it_is_marked() {
        let error = mark_prior_inputs(late_refusal(), &[ACTIVATION_ASSIST, FOCUS_CLICK]);
        let marked_twice = mark_prior_inputs(error, &[FOCUS_CLICK]);
        let structured = crate::input_refusal::error_result(&marked_twice)
            .structured_content
            .unwrap();
        assert_eq!(
            prepared(&structured, "refusal"),
            vec![ACTIVATION_ASSIST.to_string(), FOCUS_CLICK.to_string()]
        );
        assert_eq!(structured["nothing_sent"], false);
    }

    #[test]
    fn a_cancellation_after_a_successful_transaction_reports_prepared_input() {
        let aborted = aborted_error(None, 0, None, &[ACTIVATION_ASSIST, FOCUS_CLICK]);
        let structured = crate::input_refusal::error_result(&aborted)
            .structured_content
            .unwrap();
        assert_eq!(structured["code"], "aborted_by_user");
        assert_eq!(structured["nothing_sent"], false);
        assert_eq!(
            prepared(&structured, "top"),
            vec![ACTIVATION_ASSIST.to_string(), FOCUS_CLICK.to_string()]
        );
    }
}
