// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background mouse injection via PostMessage.
//!
//! All clicks target the **deepest child** HWND at the click point
//! (via ChildWindowFromPointEx), so the message never reaches the top-level
//! chrome that would call SetForegroundWindow in response to WM_LBUTTONDOWN.

use anyhow::{bail, Result};
use std::thread::sleep;
use std::time::Duration;
use windows::core::{Error, Owned};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows::Win32::System::Diagnostics::Debug::{self, GetThreadContext, CONTEXT};
use windows::Win32::System::Threading;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ChildWindowFromPointEx, GetAncestor, GetClassLongPtrW, GetCursorPos, GetForegroundWindow,
    GetSystemMetrics, GetWindowLongPtrW, PostMessageW, SetCursorPos, SetWindowPos, WindowFromPoint,
    CS_DBLCLKS, CWP_SKIPDISABLED, CWP_SKIPINVISIBLE, CWP_SKIPTRANSPARENT, GA_ROOT, GCL_STYLE,
    GWL_EXSTYLE, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDBLCLK, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE,
    WM_RBUTTONDBLCLK, WM_RBUTTONDOWN, WM_RBUTTONUP, WS_EX_TOPMOST,
};

const MK_LBUTTON: u32 = 0x0001;
const MK_MBUTTON: u32 = 0x0010;
const MK_RBUTTON: u32 = 0x0002;

const CLICK_DELAY_MS: u64 = 35;

#[repr(C, align(16))]
struct AlignedContext(CONTEXT);

struct SuspendedThread(Owned<HANDLE>);

impl SuspendedThread {
    fn suspend(hwnd: HWND) -> windows::core::Result<Option<Self>> {
        let thread_id = unsafe { crate::input::GetWindowThreadProcessId(hwnd, None) };
        if thread_id == 0 || thread_id == unsafe { Threading::GetCurrentThreadId() } {
            return Ok(None);
        }
        let access = Threading::THREAD_SUSPEND_RESUME | Threading::THREAD_GET_CONTEXT;
        let Ok(handle) = (unsafe { Threading::OpenThread(access, false, thread_id) }) else {
            return Ok(None);
        };
        let handle = unsafe { Owned::new(handle) };
        if unsafe { Threading::SuspendThread(*handle) } == u32::MAX {
            return Ok(None);
        }
        let suspended = Self(handle);
        let mut context = AlignedContext(CONTEXT::default());
        #[cfg(target_arch = "x86_64")]
        {
            context.0.ContextFlags = Debug::CONTEXT_CONTROL_AMD64;
        }
        #[cfg(target_arch = "aarch64")]
        {
            context.0.ContextFlags = Debug::CONTEXT_CONTROL_ARM64;
        }
        if unsafe { GetThreadContext(*suspended.0, &mut context.0) }.is_err() {
            suspended.resume()?;
            return Ok(None);
        }
        Ok(Some(suspended))
    }

    fn resume(self) -> windows::core::Result<()> {
        if unsafe { Threading::ResumeThread(*self.0) } == u32::MAX {
            return Err(Error::from_win32());
        }
        drop(unsafe { std::ptr::read(&std::mem::ManuallyDrop::new(self).0) });
        Ok(())
    }
}

impl Drop for SuspendedThread {
    fn drop(&mut self) {
        unsafe { Threading::ResumeThread(*self.0) };
    }
}

fn posted_press_message(down: u32, double: u32, click_index: usize, wants_double: bool) -> u32 {
    if wants_double && click_index % 2 == 1 {
        double
    } else {
        down
    }
}

/// Walk from `root` down to the deepest visible child that contains
/// `screen_pt`.
///
/// Posting to the deepest child avoids the top-level window responding to
/// WM_LBUTTONDOWN by activating itself (focus-steal).
fn deepest_child(root: HWND, screen_pt: POINT) -> (HWND, POINT) {
    let mut current = root;
    for _ in 0..16 {
        let mut client = screen_pt;
        unsafe {
            let _ = ScreenToClient(current, &mut client);
        }
        let child = unsafe {
            ChildWindowFromPointEx(
                current,
                client,
                CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT,
            )
        };
        // No deeper child, or same window, or outside root's subtree.
        if child.is_invalid() || child == current {
            break;
        }
        // Verify the child is actually a descendant of root.
        let is_child = unsafe { windows::Win32::UI::WindowsAndMessaging::IsChild(root, child) };
        if !is_child.as_bool() && child != root {
            break;
        }
        current = child;
    }
    // Return child-local client coordinates for `current`.
    let mut client = screen_pt;
    unsafe {
        let _ = ScreenToClient(current, &mut client);
    }
    (current, client)
}

/// Post a click at **client-area** coordinates of `root_hwnd`.
///
/// Resolves to the deepest child HWND at the click point before posting,
/// so top-level browser/chrome windows don't activate in response.
pub fn post_click(root: u64, x: i32, y: i32, count: usize, button: &str) -> Result<()> {
    let mut point = POINT { x, y };
    unsafe {
        let _ = ClientToScreen(HWND(root as *mut _), &mut point);
    }
    legacy_guarded_result(post_click_guarded(
        root,
        point.x,
        point.y,
        count,
        button,
        || Ok(()),
    )?)
}

/// Post a click at screen coordinates.
pub fn post_click_screen(root: u64, sx: i32, sy: i32, count: usize, button: &str) -> Result<()> {
    legacy_guarded_result(post_click_guarded(root, sx, sy, count, button, || Ok(()))?)
}

use crate::input::guarded_dispatch::{run_guarded, GuardedResult, InputSink};
use cua_driver_core::window_basis::{BasisRefusal, DispatchEffect};
use serde_json::{json, Value};

fn legacy_guarded_result(result: GuardedResult) -> Result<()> {
    match result {
        GuardedResult::Refused { refusal, .. } => bail!("{}: {}", refusal.code, refusal.reason),
        GuardedResult::Sent { outcome } if outcome.effect != DispatchEffect::Unverifiable => {
            // run_guarded appends the failing send's own error after the
            // cleanup results, so the last error is the original cause.
            let error = outcome
                .cleanup_results
                .iter()
                .rev()
                .find_map(|v| v.get("error").and_then(Value::as_str))
                .unwrap_or("input dispatch failed");
            bail!("{error}")
        }
        GuardedResult::Sent { .. } => Ok(()),
    }
}

struct PostedClick<'a> {
    root: HWND,
    screen: POINT,
    button: &'a str,
    target: HWND,
    client: POINT,
    prev_fg: HWND,
    target_root: HWND,
    down: u32,
    double: u32,
    up: u32,
    flag: u32,
    wants_double: bool,
    noact: Option<crate::input::NoActivateGuard>,
    suspended: Option<SuspendedThread>,
    error: Option<String>,
    refusal: Option<crate::input_refusal::InputRefused>,
    /// Post to `target` at `client` as given instead of resolving the
    /// deepest child of `root` at `screen`.
    exact: bool,
}
impl InputSink for PostedClick<'_> {
    fn prepare(&mut self) -> Vec<&'static str> {
        if !self.exact {
            (self.target, self.client) = deepest_child(self.root, self.screen);
        }
        if let Err(error) = crate::input::uipi::preflight_target(self.target.0 as u64) {
            self.refusal = Some(error);
            return vec![];
        }
        (self.down, self.double, self.up, self.flag) = match self.button {
            "right" => (WM_RBUTTONDOWN, WM_RBUTTONDBLCLK, WM_RBUTTONUP, MK_RBUTTON),
            "middle" => (WM_MBUTTONDOWN, WM_MBUTTONDBLCLK, WM_MBUTTONUP, MK_MBUTTON),
            _ => (WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONUP, MK_LBUTTON),
        };
        self.wants_double =
            unsafe { (GetClassLongPtrW(self.target, GCL_STYLE) as u32 & CS_DBLCLKS.0) != 0 };
        self.prev_fg = unsafe { GetForegroundWindow() };
        self.target_root = unsafe {
            let root = GetAncestor(self.target, GA_ROOT);
            if root.0.is_null() {
                self.target
            } else {
                root
            }
        };
        match crate::input::NoActivateGuard::arm(self.target) {
            Ok(guard) => self.noact = Some(guard),
            Err(error) => {
                self.error = Some(error.to_string());
                return vec![];
            }
        }
        match SuspendedThread::suspend(self.target) {
            Ok(thread) => self.suspended = thread,
            Err(error) => {
                self.error = Some(format!("target thread: {error}"));
            }
        }
        let mut effects = vec!["no_activate"];
        if self.suspended.is_some() {
            effects.push("thread_suspended");
        }
        effects
    }
    fn send(
        &mut self,
        index: usize,
    ) -> std::result::Result<(), crate::input::guarded_dispatch::SendFailure> {
        (|| -> std::result::Result<(), String> {
            if let Some(refusal) = &self.refusal {
                return Err(refusal.to_string());
            }
            if let Some(error) = self.error.take() {
                return Err(error);
            }
            let part = index % 3;
            if index > 0 && part == 0 {
                if let Some(thread) = self.suspended.take() {
                    thread.resume().map_err(|e| format!("target thread: {e}"))?;
                }
                sleep(Duration::from_millis(80));
                self.suspended = SuspendedThread::suspend(self.target)
                    .map_err(|e| format!("target thread: {e}"))?;
            }
            let (message, wparam) = match part {
                0 => (WM_MOUSEMOVE, WPARAM(0)),
                1 => (
                    posted_press_message(self.down, self.double, index / 3, self.wants_double),
                    WPARAM(self.flag as usize),
                ),
                _ => (self.up, WPARAM(0)),
            };
            unsafe {
                PostMessageW(
                    Some(self.target),
                    message,
                    wparam,
                    make_lparam(self.client.x, self.client.y),
                )
            }
            .map_err(|e| e.to_string())?;
            Ok(())
        })()
        .map_err(Into::into)
    }
    fn cleanup(&mut self, sent: usize) -> Vec<Value> {
        let mut results = vec![];
        if sent % 3 == 2 {
            let result = unsafe {
                PostMessageW(
                    Some(self.target),
                    self.up,
                    WPARAM(0),
                    make_lparam(self.client.x, self.client.y),
                )
            };
            results.push(json!({"release_button": result.is_ok(), "error": result.err().map(|e| e.to_string())}));
        }
        if let Some(thread) = self.suspended.take() {
            let result = thread.resume();
            results.push(json!({"resume_thread": result.is_ok(), "error": result.err().map(|e| e.to_string())}));
        }
        self.restore();
        results
    }
}
impl PostedClick<'_> {
    fn restore(&mut self) {
        if self.noact.is_some() {
            sleep(Duration::from_millis(50));
            unsafe {
                if !self.prev_fg.0.is_null()
                    && self.prev_fg != self.target_root
                    && GetForegroundWindow() == self.target_root
                {
                    crate::input::force_foreground_attached(self.prev_fg);
                    sleep(Duration::from_millis(12));
                    crate::input::force_foreground_attached(self.prev_fg);
                }
            }
        }
        self.noact.take();
    }
}

/// Post guarded mouse messages at screen coordinates.
pub fn post_click_guarded(
    root: u64,
    sx: i32,
    sy: i32,
    count: usize,
    button: &str,
    guard: impl FnOnce() -> std::result::Result<(), BasisRefusal>,
) -> Result<GuardedResult> {
    let sink = PostedClick {
        root: HWND(root as *mut _),
        screen: POINT { x: sx, y: sy },
        button,
        target: HWND::default(),
        client: POINT::default(),
        prev_fg: HWND::default(),
        target_root: HWND::default(),
        down: 0,
        double: 0,
        up: 0,
        flag: 0,
        wants_double: false,
        noact: None,
        suspended: None,
        error: None,
        refusal: None,
        exact: false,
    };
    post_click_with(sink, count, guard)
}

/// Post click messages to `hwnd` at its own client coordinates, without
/// resolving a child window.
#[cfg(test)]
fn post_click_on(hwnd: HWND, x: i32, y: i32, count: usize, button: &str) -> Result<()> {
    let sink = PostedClick {
        root: hwnd,
        screen: POINT::default(),
        button,
        target: hwnd,
        client: POINT { x, y },
        prev_fg: HWND::default(),
        target_root: HWND::default(),
        down: 0,
        double: 0,
        up: 0,
        flag: 0,
        wants_double: false,
        noact: None,
        suspended: None,
        error: None,
        refusal: None,
        exact: true,
    };
    legacy_guarded_result(post_click_with(sink, count, || Ok(()))?)
}

fn post_click_with(
    mut sink: PostedClick<'_>,
    count: usize,
    guard: impl FnOnce() -> std::result::Result<(), BasisRefusal>,
) -> Result<GuardedResult> {
    let mut result = run_guarded(&mut sink, count.saturating_mul(3), guard);
    if let GuardedResult::Sent { outcome } = &result {
        if outcome.events_sent == 0 {
            if let Some(mut refusal) = sink.refusal.take() {
                if outcome.cleanup_results.iter().any(|entry| {
                    entry
                        .get("error")
                        .is_some_and(|error| error.as_str() != Some(refusal.message.as_str()))
                }) {
                    refusal = refusal.with("cleanup_results", json!(outcome.cleanup_results));
                }
                return Err(anyhow::Error::new(refusal));
            }
        }
    }
    if let GuardedResult::Sent { outcome } = &mut result {
        if outcome.effect == DispatchEffect::Unverifiable {
            if let Some(error) = sink.error.take() {
                outcome.effect = DispatchEffect::Refused;
                outcome.cleanup_results.push(json!({"error": error}));
            }
            if let Some(thread) = sink.suspended.take() {
                if let Err(error) = thread.resume() {
                    outcome.effect = DispatchEffect::Uncertain;
                    outcome
                        .cleanup_results
                        .push(json!({"error": format!("target thread: {error}")}));
                }
            }
            sink.restore();
        }
    }
    Ok(result)
}

/// Post a press-drag-release gesture via PostMessage.
///
/// Coordinates are root-hwnd client-area relative.
#[allow(clippy::too_many_arguments)]
pub fn post_drag(
    hwnd: u64,
    from_x: i32,
    from_y: i32,
    to_x: i32,
    to_y: i32,
    duration_ms: u64,
    steps: usize,
    button: &str,
) -> Result<()> {
    let root = HWND(hwnd as *mut _);
    let (down_msg, up_msg, mk_flag) = match button {
        "right" => (WM_RBUTTONDOWN, WM_RBUTTONUP, MK_RBUTTON),
        "middle" => (WM_MBUTTONDOWN, WM_MBUTTONUP, MK_MBUTTON),
        _ => (WM_LBUTTONDOWN, WM_LBUTTONUP, MK_LBUTTON),
    };
    let wparam = WPARAM(mk_flag as usize);
    let steps = steps.max(1);
    let step_delay_ms = if steps > 1 {
        duration_ms / steps as u64
    } else {
        duration_ms
    };

    unsafe {
        PostMessageW(Some(root), down_msg, wparam, make_lparam(from_x, from_y))?;
    }
    sleep(Duration::from_millis(CLICK_DELAY_MS));

    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let ix = from_x + ((to_x - from_x) as f64 * t).round() as i32;
        let iy = from_y + ((to_y - from_y) as f64 * t).round() as i32;
        unsafe {
            PostMessageW(Some(root), WM_MOUSEMOVE, wparam, make_lparam(ix, iy))?;
        }
        if step_delay_ms > 0 {
            sleep(Duration::from_millis(step_delay_ms));
        }
    }

    unsafe {
        PostMessageW(Some(root), up_msg, WPARAM(0), make_lparam(to_x, to_y))?;
    }
    Ok(())
}

/// Press-drag-release via PostMessage, resolving the **deepest child** at the
/// drag-start screen point and posting in that child's client coordinates.
///
/// `post_drag` (above) posts to the top-level frame, so a child-windowed
/// control (a WinForms `Panel`, a Win32 child canvas, …) never sees the drag —
/// the frame gets messages over a region it doesn't own and ignores them. This
/// variant mirrors `post_click`: it hit-tests down to the deepest descendant
/// under the start point and targets that HWND for the whole gesture (a drag
/// stays within one control), with each point converted to the child's own
/// client space. Endpoints are given in **screen** coordinates.
#[allow(clippy::too_many_arguments)]
pub fn post_drag_screen(
    root: u64,
    sx_from: i32,
    sy_from: i32,
    sx_to: i32,
    sy_to: i32,
    duration_ms: u64,
    steps: usize,
    button: &str,
) -> Result<()> {
    let root_hwnd = HWND(root as *mut _);
    let (target, c_from) = deepest_child(
        root_hwnd,
        POINT {
            x: sx_from,
            y: sy_from,
        },
    );
    let mut c_to = POINT { x: sx_to, y: sy_to };
    unsafe {
        let _ = ScreenToClient(target, &mut c_to);
    }
    crate::input::uipi::preflight_target(target.0 as u64)?;
    let (down_msg, up_msg, mk_flag) = match button {
        "right" => (WM_RBUTTONDOWN, WM_RBUTTONUP, MK_RBUTTON),
        "middle" => (WM_MBUTTONDOWN, WM_MBUTTONUP, MK_MBUTTON),
        _ => (WM_LBUTTONDOWN, WM_LBUTTONUP, MK_LBUTTON),
    };
    let wparam = WPARAM(mk_flag as usize);
    let steps = steps.max(1);
    let step_delay_ms = if steps > 1 {
        duration_ms / steps as u64
    } else {
        duration_ms
    };
    unsafe {
        // Pre-drag MOUSEMOVE (wParam=0, no buttons down yet) then DOWN at from.
        PostMessageW(
            Some(target),
            WM_MOUSEMOVE,
            WPARAM(0),
            make_lparam(c_from.x, c_from.y),
        )?;
        PostMessageW(
            Some(target),
            down_msg,
            wparam,
            make_lparam(c_from.x, c_from.y),
        )?;
    }
    sleep(Duration::from_millis(CLICK_DELAY_MS));
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let ix = c_from.x + ((c_to.x - c_from.x) as f64 * t).round() as i32;
        let iy = c_from.y + ((c_to.y - c_from.y) as f64 * t).round() as i32;
        unsafe {
            PostMessageW(Some(target), WM_MOUSEMOVE, wparam, make_lparam(ix, iy))?;
        }
        if step_delay_ms > 0 {
            sleep(Duration::from_millis(step_delay_ms));
        }
    }
    unsafe {
        PostMessageW(Some(target), up_msg, WPARAM(0), make_lparam(c_to.x, c_to.y))?;
    }
    Ok(())
}

/// Pack two 16-bit integers into a LPARAM (low word = x, high word = y).
///
/// Delegates the bit-math to [`crate::lparam::pack_xy`] so the
/// receiver-side `GET_X_LPARAM` / `GET_Y_LPARAM` sign-extension contract is
/// covered by cross-platform unit tests (see #1979's audit: the PostMessage
/// path packing was a suspect for the multi-monitor wrong-screen symptom,
/// turned out to be correct, and now has regression coverage).
///
/// On the (currently unreachable) out-of-range path we log + clamp rather
/// than panic — every existing call site passes post-`ScreenToClient`
/// window-local coords that fit in `i16` by construction, but if a future
/// caller passes a raw screen coord on a >32k-px virtual desktop, clamping
/// is at least visible in the log instead of silently wrapping.
fn make_lparam(x: i32, y: i32) -> LPARAM {
    match crate::lparam::pack_xy(x, y) {
        Ok(packed) => LPARAM(packed as isize),
        Err(err) => {
            tracing::warn!(
                target: "click",
                "make_lparam: {err}; clamping to i16 range. \
                 If you see this, the caller is passing non-window-local coords."
            );
            let clamp = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32);
            let cx = clamp(x);
            let cy = clamp(y);
            let packed =
                crate::lparam::pack_xy(cx, cy).expect("clamped values always fit in i16 range");
            LPARAM(packed as isize)
        }
    }
}

/// Returns `true` when `hwnd` is a top-level frame of a Chromium-based browser
/// — Edge, Chrome, Brave, Vivaldi, Opera, Chromium, Arc, Thorium, Iridium,
/// Yandex, or any other Chromium-derivative. Matches by window class name,
/// which is stable across versions and consistent across Chromium forks.
///
/// Chromium uses the window class `Chrome_WidgetWin_1` (or `Chrome_WidgetWin_0`
/// for in-process child frames; both should be treated the same way). Electron
/// apps that embed Chromium also use this class, so Electron app coord clicks
/// will route through the SendInput path too — that's intentional, same root
/// cause (#1623).
///
/// Cheap call: one `GetClassNameW` to a 32-char buffer + a `matches!` against
/// the known prefixes. Suitable to call inline in the click dispatch hot path.
pub fn is_chromium_target_window(hwnd: u64) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
    if hwnd == 0 {
        tracing::debug!(target: "click", "is_chromium_target_window: hwnd=0 short-circuit");
        return false;
    }
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(HWND(hwnd as *mut _), &mut buf) };
    if n <= 0 {
        tracing::debug!(
            target: "click",
            "is_chromium_target_window: GetClassNameW returned {n} for hwnd=0x{hwnd:x}"
        );
        return false;
    }
    let class_name = String::from_utf16_lossy(&buf[..n as usize]);
    // Chromium-family classes. Match by prefix because Chromium suffixes a
    // 0/1 digit; future Chromium forks may use other suffixes.
    let is_chromium = class_name.starts_with("Chrome_WidgetWin_")
        // Electron sometimes uses CefBrowserWindow or similar — be permissive.
        || class_name.starts_with("CefBrowser");
    tracing::debug!(
        target: "click",
        "is_chromium_target_window: hwnd=0x{hwnd:x} class={class_name:?} → {is_chromium}"
    );
    is_chromium
}

/// Return true when `hwnd` hosts a Chromium/WebView2 renderer child even if
/// its own top-level class is framework-specific (for example a Tauri host).
/// Keep this separate from [`is_chromium_target_window`]: embedded WebView2
/// surfaces support some UIA/top-level background routes that direct Chromium
/// frames do not, so delivery policy needs to distinguish the two shapes.
pub fn has_chromium_descendant(hwnd: u64) -> bool {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{FALSE, LPARAM, TRUE};
    use windows::Win32::UI::WindowsAndMessaging::{EnumChildWindows, GetClassNameW};

    if hwnd == 0 {
        return false;
    }
    struct Scan {
        found: bool,
    }
    unsafe extern "system" fn child_cb(child: HWND, lparam: LPARAM) -> BOOL {
        let scan = &mut *(lparam.0 as *mut Scan);
        let mut buf = [0u16; 64];
        let n = GetClassNameW(child, &mut buf);
        if n > 0 {
            let class = String::from_utf16_lossy(&buf[..n as usize]);
            if class.starts_with("Chrome_WidgetWin_") || class.starts_with("CefBrowser") {
                scan.found = true;
                return FALSE;
            }
        }
        TRUE
    }

    let mut scan = Scan { found: false };
    unsafe {
        let _ = EnumChildWindows(
            Some(HWND(hwnd as *mut _)),
            Some(child_cb),
            LPARAM(&mut scan as *mut Scan as isize),
        );
    }
    scan.found
}

/// Click at **screen** coordinates `(sx, sy)` via `SendInput` against the
/// system input queue, briefly focusing `target` so the click lands there.
///
/// Why this exists alongside `post_click_screen`: PostMessage(WM_LBUTTONDOWN)
/// to Chromium-based browsers' top-level frame HWND (or Chrome_RenderWidgetHostHWND
/// descendant) doesn't fire DOM `onclick` / `mousedown` handlers. Chromium's
/// input thread architecture requires events with `SendInput`-queue origin —
/// the same constraint that broke modifier-state hotkey delivery (#1614/#1618)
/// applies to coord clicks on Chromium content (#1623).
///
/// `SendInput` puts the synthetic mouse events on the **system input queue**,
/// where Chromium's input filter accepts them. The trade-off is a brief
/// foreground swap + visible cursor jump (mitigated by saving/restoring the
/// previous foreground HWND and previous cursor position after the click).
///
/// UIAccess constraint: `SetForegroundWindow` is restricted from non-UIAccess
/// processes when not driven by user input. The `cua-driver-uia` worker runs
/// at UIAccess integrity precisely so this restriction is lifted; outside the
/// worker, the foreground swap may silently fail and SendInput land on the
/// wrong window. Callers should funnel Chromium coord clicks through the
/// uia worker (the MCP proxy already prefers the uia pipe over the regular
/// pipe when both are running).
pub fn send_click_synthesized(
    target: u64,
    sx: i32,
    sy: i32,
    count: usize,
    button: &str,
) -> Result<()> {
    send_click_synthesized_mods(target, sx, sy, count, button, &[])
}

/// Like [`send_click_synthesized`] but HOLDS the named modifier keys
/// (cmd/shift/option/ctrl) for the duration of the click: modifier-down via
/// SendInput before the click sequence, modifier-up after. Mirrors the macOS
/// click `modifier` surface. Only this SendInput (foreground / desktop-scope)
/// path can carry modifiers — the background UIA-Invoke and PostMessage paths
/// have no keyboard state to hold them, so a `modifier` passed to a background
/// pixel/element click is necessarily ignored on those rungs.
pub fn send_click_synthesized_mods(
    target: u64,
    sx: i32,
    sy: i32,
    count: usize,
    button: &str,
    modifiers: &[&str],
) -> Result<()> {
    send_click_synthesized_mods_impl(
        target,
        sx,
        sy,
        count,
        button,
        modifiers,
        ClickMode::NonActivating,
    )
}

/// SendInput click for an explicit foreground request. Unlike the historical
/// z-order-assisted path, this activates the target and does not add
/// `WS_EX_NOACTIVATE`, so retained-mode frameworks such as WPF process the
/// system-queue pointer event. The caller owns any later foreground restore.
pub fn send_click_synthesized_active_mods(
    target: u64,
    sx: i32,
    sy: i32,
    count: usize,
    button: &str,
    modifiers: &[&str],
) -> Result<()> {
    legacy_guarded_result(send_click_guarded_impl(
        target,
        sx,
        sy,
        count,
        button,
        modifiers,
        ClickMode::Window,
        true,
        || Ok(()),
    )?)
}

/// Escape during a focus click: the events it sent belong to the click, not
/// to the requested input. Record the click and report a cancellation that
/// inserted none of the requested input.
fn focus_click_aborted(error: anyhow::Error) -> anyhow::Error {
    match error.downcast::<crate::input::escape_abort::StrokeAborted>() {
        Ok(aborted) => {
            if aborted.inserted > 0 {
                crate::input_refusal::note_prepared_input(crate::input_refusal::FOCUS_CLICK);
            }
            anyhow::Error::new(crate::input::escape_abort::StrokeAborted {
                inserted: 0,
                released: aborted.released,
            })
        }
        Err(error) => error,
    }
}

/// A foreground SendInput left click for a step inside another foreground
/// transaction (an element's fallback focus click). The target is already in
/// front, so activation never falls back to an assist key press: a click
/// that cannot activate exactly fails instead of sending input the
/// transaction would not report.
pub fn send_click_synthesized_no_assist(target: u64, sx: i32, sy: i32) -> Result<()> {
    let result = send_click_guarded_impl(
        target,
        sx,
        sy,
        1,
        "left",
        &[],
        ClickMode::Window,
        false,
        || Ok(()),
    )
    .map_err(focus_click_aborted)?;
    // Any event out (even a press whose release failed) is a sent click the
    // enclosing keyboard transaction must report.
    if matches!(&result, GuardedResult::Sent { outcome } if outcome.events_sent > 0) {
        crate::input_refusal::note_prepared_input(crate::input_refusal::FOCUS_CLICK);
    }
    legacy_guarded_result(result)
}

/// Explicit desktop clicks leave the hardware cursor at the requested point.
pub fn send_click_synthesized_desktop_mods(
    target: u64,
    sx: i32,
    sy: i32,
    count: usize,
    button: &str,
    modifiers: &[&str],
) -> Result<()> {
    send_click_synthesized_mods_impl(target, sx, sy, count, button, modifiers, ClickMode::Desktop)
}

#[derive(Clone, Copy, PartialEq)]
enum ClickMode {
    NonActivating,
    Window,
    Desktop,
}

fn send_click_synthesized_mods_impl(
    target: u64,
    sx: i32,
    sy: i32,
    count: usize,
    button: &str,
    modifiers: &[&str],
    mode: ClickMode,
) -> Result<()> {
    legacy_guarded_result(send_click_guarded_impl(
        target,
        sx,
        sy,
        count,
        button,
        modifiers,
        mode,
        true,
        || Ok(()),
    )?)
}

/// Send a foreground click after a caller-provided basis check.
pub fn send_click_guarded(
    target: u64,
    sx: i32,
    sy: i32,
    count: usize,
    button: &str,
    modifiers: &[&str],
    guard: impl FnOnce() -> std::result::Result<(), BasisRefusal>,
) -> Result<GuardedResult> {
    send_click_guarded_impl(
        target,
        sx,
        sy,
        count,
        button,
        modifiers,
        ClickMode::Window,
        false,
        guard,
    )
}

fn send_click_guarded_impl(
    target: u64,
    sx: i32,
    sy: i32,
    count: usize,
    button: &str,
    modifiers: &[&str],
    mode: ClickMode,
    allow_input_assist: bool,
    guard: impl FnOnce() -> std::result::Result<(), BasisRefusal>,
) -> Result<GuardedResult> {
    let run = crate::input::escape_abort::ForegroundRun::new();
    let target = HWND(target as *mut _);
    if target.0.is_null() {
        bail!("invalid target hwnd");
    }
    crate::input::uipi::preflight_target(target.0 as u64)?;

    let (down_flag, up_flag) = match button {
        "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
    };

    // Convert screen pixel coords to normalized absolute coords spanning the
    // virtual desktop (0..65535 across the union of all monitors). This is
    // what `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` expects.
    //
    // Without VIRTUALDESK the coords are relative to the primary monitor only;
    // multi-monitor setups would misroute. Better to always use VIRTUALDESK.
    //
    // Math lives in `crate::virtualdesk` so it can be unit-tested cross-platform
    // (no Win32 runtime required) — see issue #1979 for the negative-offset
    // multi-monitor case the tests there pin down.
    // A point outside every monitor would be clamped onto the desktop edge,
    // i.e. clicked somewhere else: refuse it instead.
    let (norm_x, norm_y) = virtual_desktop_point(sx, sy)?;

    let move_input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: norm_x,
                dy: norm_y,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let down_input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: down_flag,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let up_input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: up_flag,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };

    let (downs, ups) = crate::input::keyboard::modifier_hold_inputs(modifiers);
    let mut sink = ForegroundClick {
        target,
        sx,
        sy,
        mode,
        count: count.max(1),
        downs,
        ups,
        move_input,
        down_input,
        up_input,
        prev_fg: HWND::default(),
        prev_cursor: POINT::default(),
        prev_cursor_valid: false,
        was_topmost: false,
        noactivate: None,
        foreground_target: None,
        error: None,
        refusal: None,
        batch_remaining: 0,
        batch_failed: false,
        activated: false,
        allow_input_assist,
        cursor_moved: false,
    };
    // One pointer move, then the modifier downs, then move/down/up per click.
    let planned = 1 + sink.downs.len() + sink.count * 3;
    let mut result = run_guarded(&mut sink, planned, guard);
    if run.aborted() {
        if let GuardedResult::Sent { outcome } = &mut result {
            if outcome.effect == DispatchEffect::Unverifiable {
                outcome.cleanup_results = sink.finish(outcome.events_sent as usize);
            }
            let mut released = Vec::new();
            if outcome
                .cleanup_results
                .iter()
                .any(|v| v.get("release_button").is_some())
            {
                released.push(format!("{button} mouse button"));
            }
            if outcome
                .cleanup_results
                .iter()
                .any(|v| v.get("release_modifiers").is_some())
            {
                released.extend(modifiers.iter().map(|m| (*m).to_owned()));
            }
            return Err(crate::input::escape_abort::StrokeAborted {
                inserted: outcome.events_sent as usize,
                released,
            }
            .into());
        }
    }
    if let GuardedResult::Sent { outcome } = &result {
        if outcome.events_sent == 0 {
            if let Some(mut refusal) = sink.refusal.take() {
                if outcome.cleanup_results.iter().any(|entry| {
                    entry
                        .get("error")
                        .is_some_and(|error| error.as_str() != Some(refusal.message.as_str()))
                }) {
                    refusal = refusal.with("cleanup_results", json!(outcome.cleanup_results));
                }
                // Activation may have emitted assist input before the hit
                // test; the click itself was never sent, but say so.
                if !outcome.prepared_side_effects.is_empty() {
                    // Correct the message first (it lists the assist itself),
                    // then record every prepared effect once.
                    if outcome
                        .prepared_side_effects
                        .iter()
                        .any(|effect| effect == crate::input_refusal::ACTIVATION_ASSIST)
                    {
                        refusal = refusal.after_activation_assist("click");
                    }
                    let mut effects = match refusal.detail.remove("prepared_side_effects") {
                        Some(serde_json::Value::Array(effects)) => effects,
                        _ => Vec::new(),
                    };
                    for effect in &outcome.prepared_side_effects {
                        if !effects.iter().any(|listed| listed == effect) {
                            effects.push(json!(effect));
                        }
                    }
                    refusal =
                        refusal.with("prepared_side_effects", serde_json::Value::Array(effects));
                }
                return Err(anyhow::Error::new(refusal));
            }
        }
    }
    if let GuardedResult::Sent { outcome } = &mut result {
        crate::input::guarded_dispatch::discount_unmoved_pointer(outcome, sink.cursor_moved);
    }
    if let GuardedResult::Sent { outcome } = &mut result {
        if outcome.effect == DispatchEffect::Unverifiable {
            let errors = sink.finish(planned);
            if errors.iter().any(|entry| entry.get("error").is_some()) {
                outcome.effect = DispatchEffect::Uncertain;
                outcome.cleanup_results = errors;
            }
        }
    }
    Ok(result)
}

struct ForegroundClick {
    target: HWND,
    sx: i32,
    sy: i32,
    mode: ClickMode,
    count: usize,
    downs: Vec<INPUT>,
    ups: Vec<INPUT>,
    move_input: INPUT,
    down_input: INPUT,
    up_input: INPUT,
    prev_fg: HWND,
    prev_cursor: POINT,
    prev_cursor_valid: bool,
    was_topmost: bool,
    noactivate: Option<crate::input::NoActivateGuard>,
    foreground_target: Option<crate::win32::windows::ForegroundTarget>,
    error: Option<String>,
    refusal: Option<crate::input_refusal::InputRefused>,
    batch_remaining: usize,
    batch_failed: bool,
    /// Preparation activated the target (only then is the previous
    /// foreground restored after a click that sent nothing).
    activated: bool,
    /// Whether activation may emit synthetic input before the guard runs.
    /// Only legacy callers, whose guard always accepts, allow it.
    allow_input_assist: bool,
    /// Event 0 moved the pointer (restored in cleanup only when it did).
    cursor_moved: bool,
}
impl InputSink for ForegroundClick {
    fn prepare(&mut self) -> Vec<&'static str> {
        let mut effects = vec![];
        unsafe {
            self.prev_fg = GetForegroundWindow();
            self.prev_cursor_valid = GetCursorPos(&mut self.prev_cursor).is_ok();
            self.was_topmost =
                (GetWindowLongPtrW(self.target, GWL_EXSTYLE) as u32) & WS_EX_TOPMOST.0 != 0;
            if self.mode != ClickMode::NonActivating {
                let target = self.target;
                let (active, activation_effects) =
                    crate::input::guarded_dispatch::prepare_activation(
                        self.allow_input_assist,
                        || crate::input::force_foreground_attached(target),
                        || crate::input::force_foreground_assisted(target),
                    );
                effects.extend(activation_effects);
                if !active {
                    self.error = Some(format!("foreground_unavailable: Windows did not activate exact target HWND {:?} (actual foreground HWND {:?}); no mouse input was sent", self.target.0, GetForegroundWindow().0));
                    return effects;
                }
                self.activated = true;
                self.foreground_target =
                    crate::win32::capture_foreground_target(self.target.0 as usize as u64);
                if self.foreground_target.is_none() {
                    self.error = Some(format!(
                        "foreground_unavailable: exact target HWND {:?} disappeared before mouse \
                         input could be sent",
                        self.target.0
                    ));
                    return effects;
                }
            } else {
                match crate::input::NoActivateGuard::arm(self.target) {
                    Ok(guard) => self.noactivate = Some(guard),
                    Err(error) => {
                        self.error = Some(error.to_string());
                        return effects;
                    }
                }
                effects.push("no_activate");
                if SetWindowPos(
                    self.target,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                )
                .is_ok()
                {
                    effects.push("z_order");
                }
            }
        }
        // Last check before the first event: the window a real click reaches
        // at the point must still be the target. A desktop-scope target was
        // resolved before the cursor glide, so this also catches a window or
        // prompt that appeared under the point meanwhile.
        unsafe {
            let target_root = GetAncestor(self.target, GA_ROOT);
            let mut target_pid = 0;
            crate::input::GetWindowThreadProcessId(self.target, Some(&mut target_pid));
            let (hit_root, hit_pid, hit_is_dialog) =
                crate::input::uipi::click_recipient(self.sx, self.sy);
            // A desktop-scope target was checked as the exact window under
            // the point before the glide; any other window now, even one of
            // the same process, was never checked.
            let reaches_target = if self.mode == ClickMode::Desktop {
                crate::input::uipi::same_recipient(target_root.0 as u64, hit_root)
            } else {
                crate::input::uipi::point_hits_target(
                    target_root.0 as u64,
                    target_pid,
                    hit_root,
                    hit_pid,
                    hit_is_dialog,
                )
            };
            if !reaches_target {
                let (reason, message) = if self.mode == ClickMode::Desktop {
                    (
                        "point_recipient_changed",
                        "The window under the click point changed before the click. Nothing was sent. Take a fresh screenshot and click again.",
                    )
                } else {
                    (
                        "point_covered_by_other_window",
                        "Another window covers the click point. Nothing was sent. Move the covering window or choose a visible point.",
                    )
                };
                self.refusal = Some(
                    crate::input_refusal::InputRefused::new(
                        crate::input_refusal::WINDOW_OCCLUDED,
                        reason,
                        message,
                    )
                    .with("covering_pid", hit_pid),
                );
            }
        }
        effects
    }
    fn send(
        &mut self,
        index: usize,
    ) -> std::result::Result<(), crate::input::guarded_dispatch::SendFailure> {
        (|| -> std::result::Result<(), String> {
        if let Some(refusal) = &self.refusal { return Err(refusal.to_string()); }
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        if crate::input::escape_abort::current_aborted() {
            return Err("foreground input aborted".into());
        }
        // Event 0 positions the pointer: moving it can deliver WM_MOUSEMOVE
        // to the window beneath it, so it runs only after the guard accepted
        // and counts as a sent event.
        if index == 0 {
            self.cursor_moved = unsafe { SetCursorPos(self.sx, self.sy) }.is_ok();
            return Ok(());
        }
        let index = index - 1;
        if self.batch_remaining > 0 {
            self.batch_remaining -= 1;
            return Ok(());
        }
        if self.batch_failed {
            return Err("SendInput inserted fewer modifier or mouse events than expected for the foreground click.".into());
        }
        let n = self.downs.len();
        let events = if index < n {
            self.downs.clone()
        } else {
            if index == n && n > 0 {
                if !crate::input::escape_abort::sleep(Duration::from_millis(5)) { return Err("foreground input aborted".into()); }
            }
            if index > n {
                if !crate::input::escape_abort::sleep(Duration::from_millis(80)) { return Err("foreground input aborted".into()); }
            }
            vec![self.move_input, self.down_input, self.up_input]
        };
        // SAFETY: `events` is a fully initialised slice of INPUT records, as
        // SendInput requires.
        let sent = unsafe { crate::input::delivery::send_input(&events) } as usize;
        self.batch_failed = sent < events.len();
        if sent == 0 {
            return Err("SendInput inserted fewer modifier or mouse events than expected for the foreground click.".into());
        }
        self.batch_remaining = sent - 1;
        Ok(())
        })().map_err(Into::into)
    }
    fn cleanup(&mut self, sent: usize) -> Vec<Value> {
        self.finish(sent)
    }
}
impl ForegroundClick {
    fn finish(&mut self, sent: usize) -> Vec<Value> {
        let mut errors = vec![];
        // Event 0 is the pointer move; the rest are modifier and mouse input.
        let input_sent = sent.saturating_sub(1);
        let mods = input_sent.min(self.downs.len());
        let mouse_sent = input_sent.saturating_sub(self.downs.len());
        // The pointer may have moved through event 0 or through the absolute
        // move record of any mouse batch that was inserted.
        let pointer_moved = self.cursor_moved || mouse_sent > 0;
        if mouse_sent % 3 == 2 {
            // SAFETY: one initialised INPUT record.
            if unsafe { crate::input::delivery::send_input(&[self.up_input]) } != 1 {
                errors.push(json!({"error":"failed to release mouse button"}));
            } else {
                errors.push(json!({"release_button": true}));
            }
        }
        if mods > 0 {
            let ups = &self.ups[self.ups.len() - mods..];
            // SAFETY: `ups` is a sub-slice of initialised INPUT records.
            if unsafe { crate::input::delivery::send_input(ups) } as usize != ups.len() {
                // SAFETY: as above.
                let _ = unsafe { crate::input::delivery::send_input(ups) };
                errors.push(json!({"error":"failed to release modifiers"}));
            } else {
                errors.push(json!({"release_modifiers": mods}));
            }
        }
        unsafe {
            if input_sent > 0 {
                crate::input::escape_abort::sleep(Duration::from_millis(
                    if self.mode == ClickMode::Window {
                        120
                    } else {
                        40
                    },
                ));
            }
            if self.noactivate.is_some() && !self.was_topmost {
                let _ = SetWindowPos(
                    self.target,
                    Some(HWND_NOTOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                );
            }
            // Only undo what was done: without an armed no-activate guard
            // nothing was promoted, and the cursor is restored only if it moved.
            if self.mode == ClickMode::NonActivating && self.noactivate.is_some() {
                if !self.prev_fg.0.is_null() && self.prev_fg != self.target {
                    let _ = SetWindowPos(
                        self.prev_fg,
                        Some(HWND_TOP),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                    );
                }
                if self.prev_cursor_valid && pointer_moved {
                    let _ = SetCursorPos(self.prev_cursor.x, self.prev_cursor.y);
                }
            } else if self.prev_cursor_valid
                && pointer_moved
                && (self.mode == ClickMode::Window || input_sent == 0)
            {
                let mut current = POINT::default();
                if GetCursorPos(&mut current).is_ok()
                    && cursor_still_at_injected_click(current.x, current.y, self.sx, self.sy)
                {
                    let _ = SetCursorPos(self.prev_cursor.x, self.prev_cursor.y);
                }
            }
            if input_sent == 0
                && self.activated
                && !self.prev_fg.0.is_null()
                && self.prev_fg != self.target
                && !crate::input::force_foreground_attached(self.prev_fg)
            {
                // No input was sent, but the activation done in preparation
                // could not be undone: report it next to that side effect.
                errors.push(json!({
                    "error": format!(
                        "foreground_restore_failed: previous foreground HWND {:?} was not \
                         restored (actual foreground HWND {:?})",
                        self.prev_fg.0,
                        GetForegroundWindow().0
                    ),
                    "warning": format!(
                        "foreground could not be restored: target window left in front \
                         (prior hwnd {:?})",
                        self.prev_fg.0
                    ),
                }));
            }
            self.noactivate.take();
            if input_sent > 0 && self.mode != ClickMode::NonActivating {
                if let Some(target) = self.foreground_target {
                    if !crate::win32::foreground_matches_target_or_owned_window(
                        target,
                        GetForegroundWindow().0 as usize as u64,
                    ) {
                        errors.push(json!({"error": format!(
                            "foreground_unavailable: exact target HWND {:?} or a verified \
                             same-process post-action window was not foreground after the \
                             click (actual foreground HWND {:?})",
                            self.target.0,
                            GetForegroundWindow().0
                        )}));
                    }
                }
            }
        }
        errors
    }
}

fn cursor_still_at_injected_click(x: i32, y: i32, click_x: i32, click_y: i32) -> bool {
    x.abs_diff(click_x) <= 2 && y.abs_diff(click_y) <= 2
}

/// Press-hold-move-release drag via `SendInput`, used by the `drag` tool's
/// `scope:"desktop"` path, which intentionally acts on whatever is visible at
/// the screen coordinates.
///
/// Why a SendInput drag is needed at all: the PostMessage drag path posts
/// `WM_LBUTTONDOWN` + `WM_MOUSEMOVE`s + `WM_LBUTTONUP` to the target HWND.
/// PostMessage does NOT update the per-thread keyboard state that
/// `GetKeyState(VK_LBUTTON)` reads, so frameworks that poll the button-held
/// state during their drag handler (WPF's Thumb.IsDragging logic does this
/// via Mouse.LeftButton, which polls GetKeyState) never observe the button
/// as down and the drag is a no-op. SendInput goes through the system
/// input queue and DOES update GetKeyState, so a WPF Slider thumb actually
/// tracks the drag.
///
/// `modifiers` (ctrl/shift/alt/win) are held through the system input queue
/// from before the press until after the release, so targets that read live
/// key state (WPF `Keyboard.Modifiers`, Excel's Ctrl-drag copy) see a
/// modified drag.
///
/// Same UIAccess constraints as [`send_click_synthesized`] — the
/// `SetForegroundWindow` swap is rejected from non-UIAccess processes
/// when foreground-lock is active; route through `cua-driver-uia.exe`
/// for reliable operation.
#[allow(clippy::too_many_arguments)]
pub fn send_drag_synthesized(
    target: u64,
    sx_from: i32,
    sy_from: i32,
    sx_to: i32,
    sy_to: i32,
    duration_ms: u64,
    steps: usize,
    button: &str,
    modifiers: &[&str],
) -> Result<()> {
    send_drag_synthesized_impl(
        target,
        sx_from,
        sy_from,
        sx_to,
        sy_to,
        duration_ms,
        steps,
        button,
        modifiers,
        false,
    )
}

/// SendInput drag for an explicit window-targeted foreground request.
///
/// The drag is coordinate-routed: Windows delivers it to whatever window is
/// under the pointer. The z-order-only raise used by the desktop path can
/// silently fail to expose the target, and the whole stroke then lands in the
/// window covering it. Like [`send_click_synthesized_active_mods`], this path
/// activates the target instead, and it hit-tests the start point before the
/// button goes down. When Windows refuses the activation, or another window
/// still owns the start point, it returns `foreground_unavailable` without
/// sending any mouse input. The caller owns any later foreground restore.
/// `modifiers` are held as in [`send_drag_synthesized`].
#[allow(clippy::too_many_arguments)]
pub fn send_drag_synthesized_active(
    target: u64,
    sx_from: i32,
    sy_from: i32,
    sx_to: i32,
    sy_to: i32,
    duration_ms: u64,
    steps: usize,
    button: &str,
    modifiers: &[&str],
) -> Result<()> {
    send_drag_synthesized_impl(
        target,
        sx_from,
        sy_from,
        sx_to,
        sy_to,
        duration_ms,
        steps,
        button,
        modifiers,
        true,
    )
}

/// How long the active drag waits for the activated target to own its start
/// point. Activation reorders windows synchronously in the common case; the
/// short poll covers targets whose activation is still settling.
const DRAG_START_HIT_TEST_TIMEOUT: Duration = Duration::from_millis(150);

#[cfg(test)]
fn send_modifier_downs(
    inputs: &[INPUT],
    edges: &[crate::input::keyboard::KeyEdge],
    send: impl FnMut(&[INPUT]) -> u32,
) -> std::result::Result<(), String> {
    let outcome = crate::input::keyboard::send_input_releasing(inputs, edges, send);
    if outcome.sent == inputs.len() {
        Ok(())
    } else {
        Err(format!(
            "SendInput inserted {}/{} modifier key presses; no mouse input was sent; {}",
            outcome.sent,
            inputs.len(),
            outcome.cleanup
        ))
    }
}

#[cfg(test)]
mod modifier_release_guard_tests {
    use super::*;

    #[test]
    fn partial_modifier_down_reports_failed_corrective_send() {
        let (downs, _, edges) =
            crate::input::keyboard::modifier_hold_inputs_with_edges(&["ctrl", "shift"]);
        let mut calls = 0;
        let error = send_modifier_downs(&downs, &edges, |events| {
            calls += 1;
            if calls == 1 {
                1
            } else {
                assert_eq!(events.len(), 1);
                0
            }
        })
        .unwrap_err();
        assert_eq!(calls, 2);
        assert!(error.contains("corrective key-ups were not all inserted (0 of 1)"));
        assert!(error.contains("Ctrl"));
        assert!(error.contains("no mouse input was sent"));
    }
}

/// The SendInput absolute coordinate for a physical screen point, refusing
/// points that lie on no monitor.
fn virtual_desktop_point(sx: i32, sy: i32) -> Result<(i32, i32)> {
    use crate::input_refusal::{InputRefused, POINT_OUTSIDE_DESKTOP};
    let desk = crate::virtualdesk::current().ok_or_else(|| {
        anyhow::Error::new(InputRefused::new(
            POINT_OUTSIDE_DESKTOP,
            "virtual_desktop_unreadable",
            "Windows reported no virtual desktop size. Nothing was sent.",
        ))
    })?;
    crate::virtualdesk::physical_to_virtual_desktop_abs(sx, sy, desk).ok_or_else(|| {
        anyhow::Error::new(
            InputRefused::new(
                POINT_OUTSIDE_DESKTOP,
                "point_outside_virtual_desktop",
                format!(
                    "Screen point ({sx},{sy}) is outside every monitor. Nothing was sent; take a fresh screenshot and choose a visible point."
                ),
            )
            .with("x", sx)
            .with("y", sy),
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn send_drag_synthesized_impl(
    target: u64,
    sx_from: i32,
    sy_from: i32,
    sx_to: i32,
    sy_to: i32,
    duration_ms: u64,
    steps: usize,
    button: &str,
    modifiers: &[&str],
    activate: bool,
) -> Result<()> {
    let run = crate::input::escape_abort::ForegroundRun::new();
    let target = HWND(target as *mut _);
    if target.0.is_null() {
        bail!("invalid target hwnd");
    }
    crate::input::uipi::preflight_target(target.0 as u64)?;

    let (down_flag, up_flag) = match button {
        "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
    };
    let (mod_downs, mod_ups, mod_edges) =
        crate::input::keyboard::modifier_hold_inputs_with_edges(modifiers);

    let (vd_x, vd_y, vd_w, vd_h) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        )
    };
    // Both ends on the desktop means every interpolated point is too.
    virtual_desktop_point(sx_from, sy_from)?;
    virtual_desktop_point(sx_to, sy_to)?;
    // Same VIRTUALDESK normalization as `send_click_synthesized`; see
    // `crate::virtualdesk` for the math + the cross-platform unit tests.
    let norm = |sx: i32, sy: i32| -> (i32, i32) {
        crate::virtualdesk::to_virtualdesk_absolute(sx, sy, vd_x, vd_y, vd_w, vd_h)
    };
    let make_input = |dx: i32, dy: i32, flags| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: flags | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };

    let steps = steps.max(1);
    let step_delay_ms = if steps > 1 {
        duration_ms / steps as u64
    } else {
        0
    };

    unsafe {
        let prev_fg = GetForegroundWindow();
        let mut prev_cursor = POINT::default();
        let _ = GetCursorPos(&mut prev_cursor);
        // Capture whether the target was ALREADY always-on-top so we only demote
        // below if WE promoted it (else we'd strip a legitimate topmost window).
        let was_topmost = (GetWindowLongPtrW(target, GWL_EXSTYLE) as u32) & WS_EX_TOPMOST.0 != 0;

        // Undo the desktop path's z-order raise and put the user's cursor back.
        // The active path leaves z-order alone; its caller restores foreground.
        // The cursor stays put when the release is unconfirmed: moving a cursor
        // whose button may still be held would continue the drag.
        let restore = |move_cursor: bool| {
            if !activate {
                if !was_topmost {
                    let _ = SetWindowPos(
                        target,
                        Some(HWND_NOTOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                    );
                }
                if !prev_fg.0.is_null() && prev_fg != target {
                    let _ = SetWindowPos(
                        prev_fg,
                        Some(HWND_TOP),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                    );
                }
            }
            if move_cursor {
                let _ = SetCursorPos(prev_cursor.x, prev_cursor.y);
            }
        };

        let noactivate = if activate {
            if !crate::input::force_foreground_assisted(target).0 {
                let actual = GetForegroundWindow();
                bail!(
                    "foreground_unavailable: Windows did not activate exact target HWND {:?} \
                     (actual foreground HWND {:?}); no mouse input was sent",
                    target.0,
                    actual.0
                );
            }
            None
        } else {
            // Lock-free z-order raise (no focus steal) so the coordinate-routed
            // drag lands on the target — same technique as send_click_synthesized.
            // SetForegroundWindow is lock-denied without UIAccess and isn't needed
            // for pointer input; NoActivateGuard keeps the press from activating it.
            let guard = crate::input::NoActivateGuard::arm(target)?;
            let _ = SetWindowPos(
                target,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            );
            Some(guard)
        };

        // A coordinate-routed press goes to whichever window owns the start
        // point. Refuse before the button goes down unless that is the target.
        if activate {
            let deadline = std::time::Instant::now() + DRAG_START_HIT_TEST_TIMEOUT;
            while !crate::input::inject::target_visible_at_point(target, sx_from, sy_from) {
                if std::time::Instant::now() >= deadline {
                    let owner = WindowFromPoint(POINT {
                        x: sx_from,
                        y: sy_from,
                    });
                    bail!(
                        "foreground_unavailable: the drag start ({sx_from},{sy_from}) is covered \
                         by HWND {:?}, not target HWND {:?}; no mouse input was sent",
                        GetAncestor(owner, GA_ROOT).0,
                        target.0
                    );
                }
                if !run.sleep(Duration::from_millis(15)) {
                    return Err(crate::input::escape_abort::StrokeAborted {
                        inserted: 0,
                        released: Vec::new(),
                    }
                    .into());
                }
            }
        }

        // Release the held modifiers, retrying once like the click path so a
        // partially inserted release does not leave system key state held.
        let release_modifiers = || -> Option<String> {
            if mod_ups.is_empty() {
                return None;
            }
            let first = (crate::input::delivery::send_input(&mod_ups) as usize).min(mod_ups.len());
            let second = if first < mod_ups.len() {
                (crate::input::delivery::send_input(&mod_ups[first..]) as usize)
                    .min(mod_ups.len() - first)
            } else {
                0
            };
            let inserted = first + second;
            if inserted == mod_ups.len() {
                return None;
            }
            let names: Vec<_> = mod_edges
                .iter()
                .rev()
                .map(|edge| crate::input::keyboard::key_name(*edge))
                .collect();
            Some(format!("corrective key-ups were not all inserted ({inserted} of {}); keys that may still be held: {}; whether the target processed inserted key-ups is not observable; press and release them to clear", mod_ups.len(), names.join(", ")))
        };

        // 0. Hold the modifiers before the press.
        if !mod_downs.is_empty() {
            let outcome =
                crate::input::keyboard::send_input_releasing(&mod_downs, &mod_edges, |inputs| {
                    crate::input::delivery::send_input(inputs)
                });
            if outcome.sent != mod_downs.len() {
                restore(true);
                drop(noactivate);
                if run.aborted() {
                    return Err(crate::input::escape_abort::StrokeAborted {
                        inserted: outcome.sent,
                        released: outcome.cleanup.names[..outcome.cleanup.inserted].to_vec(),
                    }
                    .into());
                }
                bail!(
                    "SendInput inserted {}/{} modifier key presses; no mouse input was sent; {}",
                    outcome.sent,
                    mod_downs.len(),
                    outcome.cleanup
                );
            }
            if !run.sleep(Duration::from_millis(5)) {
                let error = release_modifiers();
                restore(true);
                drop(noactivate);
                let released = if error.is_none() {
                    modifiers.iter().map(|m| (*m).to_owned()).collect()
                } else {
                    Vec::new()
                };
                return Err(crate::input::escape_abort::StrokeAborted {
                    inserted: mod_downs.len(),
                    released,
                }
                .into());
            }
        }

        // 1. Move + press at the start of the drag.
        if run.aborted() {
            let error = release_modifiers();
            restore(true);
            drop(noactivate);
            let released = if error.is_none() {
                modifiers.iter().map(|m| (*m).to_owned()).collect()
            } else {
                Vec::new()
            };
            return Err(crate::input::escape_abort::StrokeAborted {
                inserted: mod_downs.len(),
                released,
            }
            .into());
        }
        let (nfx, nfy) = norm(sx_from, sy_from);
        let _ = SetCursorPos(sx_from, sy_from);
        let prelude = [
            make_input(nfx, nfy, MOUSEEVENTF_MOVE),
            make_input(nfx, nfy, down_flag),
        ];
        let sent = crate::input::delivery::send_input(&prelude);
        if sent as usize != prelude.len() {
            // Records insert in order, so a short prelude never pressed the button.
            let modifier_error = release_modifiers();
            restore(true);
            drop(noactivate);
            if run.aborted() {
                let released = if modifier_error.is_none() {
                    modifiers.iter().map(|m| (*m).to_owned()).collect()
                } else {
                    Vec::new()
                };
                return Err(crate::input::escape_abort::StrokeAborted {
                    inserted: mod_downs.len() + sent as usize,
                    released,
                }
                .into());
            }
            bail!(
                "SendInput drag-prelude inserted {sent}/{} events{}",
                prelude.len(),
                modifier_error
                    .map(|error| format!("; {error}"))
                    .unwrap_or_default()
            );
        }

        // 2. Interpolate the path. SetCursorPos + MOUSEEVENTF_MOVE in lockstep
        //    so both the visible cursor and the system input queue track the
        //    same path — WPF's drag-handler watches GetKeyState during each
        //    move event.
        let mut moves_ok = true;
        let mut inserted = mod_downs.len() + prelude.len();
        let mut cursor_at = (sx_from, sy_from);
        for i in 1..=steps {
            if run.aborted() {
                moves_ok = false;
                break;
            }
            let t = i as f64 / steps as f64;
            let x = sx_from + ((sx_to - sx_from) as f64 * t).round() as i32;
            let y = sy_from + ((sy_to - sy_from) as f64 * t).round() as i32;
            let (nx, ny) = norm(x, y);
            let _ = SetCursorPos(x, y);
            cursor_at = (x, y);
            let mv = [make_input(nx, ny, MOUSEEVENTF_MOVE)];
            if crate::input::delivery::send_input(&mv) != 1 {
                moves_ok = false;
                break;
            }
            inserted += 1;
            if step_delay_ms > 0 {
                if !run.sleep(Duration::from_millis(step_delay_ms)) {
                    moves_ok = false;
                    break;
                }
            }
        }

        // 3. Release at the end. The button is held at this point, so always
        //    attempt the release. A second attempt is a best-effort recovery;
        //    when it lands, the drag completed normally.
        let (ntx, nty) = norm(sx_to, sy_to);
        let release = [make_input(ntx, nty, up_flag)];
        let released = crate::input::delivery::send_input(&release) == 1
            || crate::input::delivery::send_input(&release) == 1;

        // Brief settle, so a target that samples live key state while handling
        // the button release still sees the modifiers held. Then release them
        // and restore z-order (demote target, restack user's window — no
        // activation) and the cursor.
        run.sleep(Duration::from_millis(40));
        let modifier_error = release_modifiers();
        restore(released);
        drop(noactivate);

        if run.aborted() {
            let mut released_inputs = Vec::new();
            if released {
                released_inputs.push(format!("{button} mouse button"));
            }
            if modifier_error.is_none() {
                released_inputs.extend(modifiers.iter().map(|m| (*m).to_owned()));
            }
            return Err(crate::input::escape_abort::StrokeAborted {
                inserted,
                released: released_inputs,
            }
            .into());
        }

        if !released {
            let (cx, cy) = cursor_at;
            bail!(
                "SendInput did not insert the drag's button release after a retry; the \
                 button may still be held at screen ({cx},{cy}), so the cursor was left there.{}",
                modifier_error
                    .as_ref()
                    .map(|error| format!(" {error}"))
                    .unwrap_or_default()
            );
        }
        if let Some(error) = modifier_error {
            bail!("SendInput drag modifier release failed after a retry; {error}");
        }
        if !moves_ok {
            bail!("SendInput inserted fewer drag moves than expected; the button was released.");
        }
    }

    Ok(())
}

/// Standard wheel notch delta. A `mouseData` value of `±WHEEL_DELTA` is one
/// detent of the physical mouse wheel.
const WHEEL_DELTA: i32 = 120;

/// Compute the `MOUSEINPUT::mouseData` value for a wheel event of `ticks`
/// detents. Positive ticks = wheel forward/up (vertical) or right (horizontal);
/// negative = down / left. `mouseData` is a `u32` field carrying a signed
/// 32-bit delta, so we compute as `i32` then bit-cast to `u32` (this is what
/// the Win32 docs mean by "the value is a multiple of WHEEL_DELTA").
///
/// Factored out of [`send_wheel_synthesized`] so the sign/magnitude encoding is
/// unit-testable without a live display / `SendInput`.
fn wheel_mouse_data(ticks: i32) -> u32 {
    (WHEEL_DELTA * ticks) as u32
}

/// Synthesize a single mouse-wheel event at screen coordinates `(sx, sy)` via
/// `SendInput`.
///
/// The OS routes wheel input to the window **under the cursor**, not the
/// foreground window, so we `SetCursorPos(sx, sy)` first to place the wheel
/// over the intended target. `ticks` encodes both magnitude and direction:
/// positive scrolls up (vertical) / right (horizontal), negative scrolls down /
/// left — matching the `MOUSEEVENTF_WHEEL` / `MOUSEEVENTF_HWHEEL` convention
/// where `mouseData = WHEEL_DELTA * ticks`.
///
/// Unlike [`send_click_synthesized`] this does NOT do a foreground swap: wheel
/// delivery follows the cursor, so positioning the cursor is sufficient. The
/// cursor is restored to its previous position afterward.
pub fn send_wheel_synthesized(sx: i32, sy: i32, ticks: i32, horizontal: bool) -> Result<()> {
    let flag = if horizontal {
        MOUSEEVENTF_HWHEEL
    } else {
        MOUSEEVENTF_WHEEL
    };
    let mouse_data = wheel_mouse_data(ticks);

    let wheel_input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: mouse_data,
                dwFlags: flag,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };

    unsafe {
        let mut prev_cursor = POINT::default();
        let _ = GetCursorPos(&mut prev_cursor);

        // Wheel routes to the window under the cursor — place it on the target.
        let _ = SetCursorPos(sx, sy);

        let events = [wheel_input];
        let sent = crate::input::delivery::send_input(&events);
        if sent as usize != events.len() {
            let _ = SetCursorPos(prev_cursor.x, prev_cursor.y);
            bail!("SendInput inserted {sent}/{} wheel events", events.len());
        }

        // Brief settle, then restore the cursor.
        sleep(Duration::from_millis(20));
        let _ = SetCursorPos(prev_cursor.x, prev_cursor.y);
    }

    Ok(())
}

/// Return the current foreground window for desktop-scope keyboard and drag
/// operations, which intentionally target whatever the user can currently see.
pub fn foreground_window() -> Result<u64> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        bail!("no foreground window is available");
    }
    Ok(hwnd.0 as u64)
}

/// Return the root window that owns the screen point `(x, y)`.
///
/// A desktop-scope drag is coordinate-routed: the pointer press is delivered
/// to whatever window sits under the start point, not to the foreground
/// window. Resolving the target from the point keeps the drag and the
/// window it actually moves in agreement. This matters for
/// `WS_EX_NOACTIVATE` overlays (floating balls, HUDs) — they can never become
/// the foreground window, so a foreground-based target would always be a
/// different window and the drag would move the wrong thing.
pub fn window_root_at_point(x: i32, y: i32) -> Result<u64> {
    unsafe {
        let target = WindowFromPoint(POINT { x, y });
        if target.0.is_null() {
            bail!("no window under screen point ({x},{y})");
        }
        let root = GetAncestor(target, GA_ROOT);
        let hwnd = if root.0.is_null() { target } else { root };
        Ok(hwnd.0 as u64)
    }
}

/// Move the real OS pointer to a desktop coordinate.
pub fn move_cursor_desktop(x: i32, y: i32) -> Result<()> {
    unsafe { SetCursorPos(x, y) }
        .map_err(|error| anyhow::anyhow!("SetCursorPos({x}, {y}) failed: {error}"))
}

/// Classify a `WM_NCHITTEST` result into the non-client regions where a
/// posted-message drag can NEVER work: the OS handles caption and border
/// drags with its interactive move/resize modal loop
/// (`WM_NCLBUTTONDOWN` → `DefWindowProc` → `WM_SYSCOMMAND SC_MOVE/SC_SIZE`),
/// which only real pointer input off the system input queue can drive.
/// Posted `WM_MOUSEMOVE` streams are simply discarded, so background
/// delivery must refuse with `background_unavailable` instead of reporting
/// a success that moved nothing.
pub fn classify_nc_move_resize_hit(hit: isize) -> Option<&'static str> {
    // Constant values per winuser.h; kept as literals because the windows
    // crate exposes hit-test codes as u32 while SendMessage returns LRESULT.
    match hit {
        2 => Some("caption / title bar"), // HTCAPTION
        4 => Some("size box"),            // HTGROWBOX / HTSIZE
        10..=17 => Some("resize border"), // HTLEFT..HTBOTTOMRIGHT
        _ => None,
    }
}

/// Screen-coordinate `WM_NCHITTEST` against the drag target's top-level
/// window. Returns the human-readable region name when the point falls on a
/// caption / resize border (the regions a posted drag cannot actuate), else
/// `None`. Uses `SendMessageTimeoutW(SMTO_ABORTIFHUNG)` so a hung target
/// cannot wedge the daemon; timeouts fail open (`None`) — the posted drag
/// then proceeds exactly as before this check existed.
pub fn non_client_move_resize_hit(root: u64, sx: i32, sy: i32) -> Option<&'static str> {
    use windows::Win32::UI::WindowsAndMessaging::{
        SendMessageTimeoutW, SMTO_ABORTIFHUNG, WM_NCHITTEST,
    };
    if root == 0 {
        return None;
    }
    let hwnd = HWND(root as *mut _);
    // Hit-test the top-level frame: the caption belongs to the root window
    // even when the caller resolved a child HWND as the drag target.
    let top = unsafe { GetAncestor(hwnd, GA_ROOT) };
    let top = if top.0.is_null() { hwnd } else { top };
    // WM_NCHITTEST takes SCREEN coordinates packed in LPARAM (signed 16-bit
    // each — correct for any virtual-desktop position within ±32767).
    let lp = LPARAM((((sy as i16 as u16 as u32) << 16) | (sx as i16 as u16 as u32)) as isize);
    let mut result: usize = 0;
    let ok = unsafe {
        SendMessageTimeoutW(
            top,
            WM_NCHITTEST,
            WPARAM(0),
            lp,
            SMTO_ABORTIFHUNG,
            200, // ms — a live window answers this in microseconds
            Some(&mut result),
        )
    };
    if ok.0 == 0 {
        return None; // timed out / hung target: fail open, post as before
    }
    classify_nc_move_resize_hit(result as isize)
}

#[cfg(test)]
mod nc_hit_tests {
    use super::classify_nc_move_resize_hit;

    #[test]
    fn caption_and_borders_refuse_posted_drags_client_area_does_not() {
        assert_eq!(
            classify_nc_move_resize_hit(2), // HTCAPTION
            Some("caption / title bar")
        );
        assert_eq!(classify_nc_move_resize_hit(4), Some("size box")); // HTGROWBOX
        for border in 10..=17 {
            // HTLEFT..HTBOTTOMRIGHT
            assert_eq!(classify_nc_move_resize_hit(border), Some("resize border"));
        }
        assert_eq!(classify_nc_move_resize_hit(1), None); // HTCLIENT
        assert_eq!(classify_nc_move_resize_hit(0), None); // HTNOWHERE
        assert_eq!(classify_nc_move_resize_hit(3), None); // HTSYSMENU (click, not drag-move)
        assert_eq!(classify_nc_move_resize_hit(-1), None); // HTERROR
        assert_eq!(classify_nc_move_resize_hit(18), None); // HTBORDER (non-resizable edge)
    }
}

#[cfg(test)]
mod cursor_restore_tests {
    use super::cursor_still_at_injected_click;

    #[test]
    fn restore_only_while_the_cursor_remains_at_the_injected_point() {
        assert!(cursor_still_at_injected_click(-100, 200, -100, 200));
        assert!(cursor_still_at_injected_click(-98, 198, -100, 200));
        assert!(!cursor_still_at_injected_click(-97, 200, -100, 200));
        assert!(!cursor_still_at_injected_click(-100, 203, -100, 200));
        assert!(!cursor_still_at_injected_click(i32::MIN, 0, i32::MAX, 0));
    }
}

#[cfg(test)]
mod wheel_tests {
    use super::{post_click_on, posted_press_message, wheel_mouse_data};
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};
    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Controls::WM_MOUSELEAVE;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
        GetWindowLongPtrW, PeekMessageW, RegisterClassW, SetWindowLongPtrW, UnregisterClassW,
        CS_DBLCLKS, GWLP_USERDATA, MSG, PM_REMOVE, WINDOW_EX_STYLE, WM_LBUTTONDBLCLK,
        WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WNDCLASSW, WS_POPUP,
    };

    const TRACE_CAPACITY: usize = 1024;
    const PUMP_TIMEOUT: Duration = Duration::from_secs(10);
    // The receiver is a hidden 100x100 window far off every monitor, so the
    // real cursor is never over it. Its button is the centre square.
    const ORIGIN: i32 = -32000;
    const SIZE: i32 = 100;
    const BUTTON: std::ops::Range<i32> = 40..60;
    const ON_BUTTON: i32 = 50;

    /// Receiver state shaped after SDL 2's Win32 window procedure (#5071):
    /// the pointer position comes only from `WM_MOUSEMOVE` and
    /// `WM_MOUSELEAVE`, and a click completes on a release over the button
    /// that a press over the button started. Atomics only, so the window
    /// procedure neither allocates nor locks while its thread is suspended.
    struct MouseTrace {
        len: AtomicUsize,
        messages: [AtomicU32; TRACE_CAPACITY],
        x: AtomicI32,
        y: AtomicI32,
        tracked: AtomicBool,
        pressed: AtomicBool,
        clicks: AtomicUsize,
    }

    impl MouseTrace {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                len: AtomicUsize::new(0),
                messages: std::array::from_fn(|_| AtomicU32::new(0)),
                x: AtomicI32::new(-1),
                y: AtomicI32::new(-1),
                tracked: AtomicBool::new(false),
                pressed: AtomicBool::new(false),
                clicks: AtomicUsize::new(0),
            })
        }

        fn on_button(&self) -> bool {
            BUTTON.contains(&self.x.load(Ordering::Acquire))
                && BUTTON.contains(&self.y.load(Ordering::Acquire))
        }

        fn move_to(&self, x: i32, y: i32) {
            self.x.store(x, Ordering::Release);
            self.y.store(y, Ordering::Release);
            if !self.on_button() {
                self.pressed.store(false, Ordering::Release);
            }
        }

        fn press(&self) {
            self.pressed.store(self.on_button(), Ordering::Release);
        }

        fn release(&self) {
            if self.pressed.swap(false, Ordering::AcqRel) && self.on_button() {
                self.clicks.fetch_add(1, Ordering::AcqRel);
            }
        }

        fn record(&self, msg: u32) {
            let index = self.len.fetch_add(1, Ordering::AcqRel);
            if let Some(slot) = self.messages.get(index) {
                slot.store(msg, Ordering::Release);
            }
        }

        fn snapshot(&self) -> Vec<u32> {
            let len = self.len.load(Ordering::Acquire);
            assert!(
                len <= TRACE_CAPACITY,
                "trace overflowed with {len} messages"
            );
            self.messages[..len]
                .iter()
                .map(|msg| msg.load(Ordering::Acquire))
                .collect()
        }
    }

    /// Like SDL, the first move while untracked asks Windows for a leave.
    /// The cursor is not over the window, so Windows posts `WM_MOUSELEAVE`
    /// at once. The leave moves the pointer to the real cursor clamped to the
    /// window, which is off the button and cancels a pending press.
    unsafe extern "system" fn sdl_like_window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let trace = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const MouseTrace;
        let Some(trace) = trace.as_ref() else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };
        match msg {
            WM_MOUSEMOVE => {
                if !trace.tracked.load(Ordering::Acquire) {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let tracked = TrackMouseEvent(&mut track).is_ok();
                    trace.tracked.store(tracked, Ordering::Release);
                }
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                trace.move_to(x, y);
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => trace.press(),
            WM_LBUTTONUP => trace.release(),
            WM_MOUSELEAVE => {
                let mut cursor = POINT::default();
                let _ = GetCursorPos(&mut cursor);
                let _ = ScreenToClient(hwnd, &mut cursor);
                trace.move_to(cursor.x.clamp(0, SIZE - 1), cursor.y.clamp(0, SIZE - 1));
                trace.tracked.store(false, Ordering::Release);
            }
            _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
        }
        trace.record(msg);
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    struct PumpedWindow {
        hwnd: HWND,
        trace: Arc<MouseTrace>,
        stop: Arc<AtomicBool>,
        stopped: mpsc::Receiver<()>,
        pump: Option<JoinHandle<()>>,
    }

    impl PumpedWindow {
        fn spawn(class_name: &'static str) -> Self {
            let trace = MouseTrace::new();
            let pump_trace = Arc::clone(&trace);
            let stop = Arc::new(AtomicBool::new(false));
            let pump_stop = Arc::clone(&stop);
            let (hwnd_tx, hwnd_rx) = mpsc::channel();
            let (stopped_tx, stopped) = mpsc::channel();
            let pump = std::thread::spawn(move || unsafe {
                let instance = GetModuleHandleW(None).expect("module handle");
                let class_name = HSTRING::from(class_name);
                let class = WNDCLASSW {
                    style: CS_DBLCLKS,
                    lpfnWndProc: Some(sdl_like_window_proc),
                    hInstance: instance.into(),
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                assert_ne!(RegisterClassW(&class), 0, "register window class");
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class.lpszClassName,
                    w!(""),
                    WS_POPUP,
                    ORIGIN,
                    ORIGIN,
                    SIZE,
                    SIZE,
                    None,
                    None,
                    Some(instance.into()),
                    None,
                )
                .expect("create SDL-like window");
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, Arc::as_ptr(&pump_trace) as isize);
                hwnd_tx.send(hwnd.0 as isize).expect("send window handle");
                let mut msg = MSG::default();
                while !pump_stop.load(Ordering::Acquire) {
                    if PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&msg);
                    } else {
                        std::thread::yield_now();
                    }
                }
                let _ = DestroyWindow(hwnd);
                let _ = UnregisterClassW(class.lpszClassName, Some(instance.into()));
                drop(pump_trace);
                let _ = stopped_tx.send(());
            });
            let hwnd = hwnd_rx.recv_timeout(PUMP_TIMEOUT).expect("SDL-like window");
            Self {
                hwnd: HWND(hwnd as *mut _),
                trace,
                stop,
                stopped,
                pump: Some(pump),
            }
        }

        fn finish(mut self, expected: usize) -> (Vec<u32>, usize) {
            let deadline = Instant::now() + PUMP_TIMEOUT;
            while self.trace.len.load(Ordering::Acquire) < expected {
                assert!(
                    Instant::now() < deadline,
                    "pump recorded {expected} messages in time"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            self.stop.store(true, Ordering::Release);
            self.stopped
                .recv_timeout(PUMP_TIMEOUT)
                .expect("pump thread stopped in time");
            let pump = self.pump.take().expect("pump thread");
            pump.join().expect("pump thread panicked");
            (
                self.trace.snapshot(),
                self.trace.clicks.load(Ordering::Acquire),
            )
        }
    }

    impl Drop for PumpedWindow {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if self.stopped.recv_timeout(PUMP_TIMEOUT).is_ok() {
                if let Some(pump) = self.pump.take() {
                    let _ = pump.join();
                }
            }
        }
    }

    #[test]
    fn posted_click_is_delivered_when_calling_thread_cannot_be_paused() {
        unsafe {
            let instance = GetModuleHandleW(None).expect("module handle");
            let class = WNDCLASSW {
                lpfnWndProc: Some(sdl_like_window_proc),
                hInstance: instance.into(),
                lpszClassName: w!("CuaPostedClickCallingThread"),
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class.lpszClassName,
                w!(""),
                WS_POPUP,
                ORIGIN,
                ORIGIN,
                SIZE,
                SIZE,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .expect("create window");
            let trace = MouseTrace::new();
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Arc::as_ptr(&trace) as isize);
            assert!(super::SuspendedThread::suspend(hwnd).unwrap().is_none());
            post_click_on(hwnd, ON_BUTTON, ON_BUTTON, 1, "left").expect("post without pause");
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, Some(hwnd), 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
            assert_eq!(
                trace.snapshot(),
                [WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSELEAVE]
            );
            assert_eq!(trace.clicks.load(Ordering::Acquire), 1);
            DestroyWindow(hwnd).expect("destroy window");
            UnregisterClassW(class.lpszClassName, Some(instance.into())).expect("unregister class");
        }
    }

    #[test]
    fn posted_click_completes_before_the_leave_its_move_triggers() {
        let window = PumpedWindow::spawn("CuaPostedClickSdlLeave");
        for _ in 0..200 {
            post_click_on(window.hwnd, ON_BUTTON, ON_BUTTON, 1, "left").expect("post click");
        }
        let (trace, clicks) = window.finish(200 * 4);

        for (click, messages) in trace.chunks(4).enumerate() {
            assert_eq!(
                messages,
                [WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSELEAVE],
                "click {click}"
            );
        }
        assert_eq!(trace.len(), 200 * 4);
        assert_eq!(clicks, 200);
    }

    #[test]
    fn posted_double_click_queues_move_press_release_per_click() {
        let window = PumpedWindow::spawn("CuaPostedClickSdlDouble");
        post_click_on(window.hwnd, ON_BUTTON, ON_BUTTON, 2, "left").expect("post double click");
        let (trace, clicks) = window.finish(2 * 4);
        let messages: Vec<u32> = trace
            .into_iter()
            .filter(|&msg| msg != WM_MOUSELEAVE)
            .collect();

        assert_eq!(
            messages,
            [
                WM_MOUSEMOVE,
                WM_LBUTTONDOWN,
                WM_LBUTTONUP,
                WM_MOUSEMOVE,
                WM_LBUTTONDBLCLK,
                WM_LBUTTONUP
            ]
        );
        assert_eq!(clicks, 2);
    }

    #[test]
    fn posted_double_click_uses_the_win32_double_click_message() {
        assert_eq!(
            posted_press_message(WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, 0, true),
            WM_LBUTTONDOWN
        );
        assert_eq!(
            posted_press_message(WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, 1, true),
            WM_LBUTTONDBLCLK
        );
        assert_eq!(
            posted_press_message(WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, 2, true),
            WM_LBUTTONDOWN
        );
        assert_eq!(
            posted_press_message(WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, 1, false),
            WM_LBUTTONDOWN
        );
    }

    #[test]
    fn wheel_data_is_signed_wheel_delta_per_tick_bit_cast_to_u32() {
        // +ticks scroll up / right; -ticks down / left. The signed notch count
        // is carried as a two's-complement u32 in `mouseData`.
        for (ticks, expected) in [
            (0, 0u32),
            (1, 120),
            (3, 360),
            (-1, 0xFFFF_FF88),
            (-3, 0xFFFF_FE98),
        ] {
            assert_eq!(wheel_mouse_data(ticks), expected, "ticks={ticks}");
        }
    }
}

#[cfg(test)]
mod guarded_prefix_tests {
    use super::*;
    use crate::input::guarded_dispatch::SendFailure;

    struct Harness<S> {
        sink: S,
        fail_at: Option<usize>,
        cleaned: Option<usize>,
    }

    impl<S: InputSink> InputSink for Harness<S> {
        fn prepare(&mut self) -> Vec<&'static str> {
            vec![]
        }
        fn send(&mut self, index: usize) -> std::result::Result<(), SendFailure> {
            if self.fail_at.is_some_and(|at| index < at) {
                return Ok(());
            }
            // Foreground's pointer slot is already confirmed in this harness.
            self.sink.send(if self.fail_at.is_none() {
                index + 1
            } else {
                index
            })
        }
        fn cleanup(&mut self, sent: usize) -> Vec<Value> {
            self.cleaned = Some(sent);
            vec![]
        }
    }

    #[test]
    fn posted_errors_preserve_the_confirmed_prefix() {
        for prefix in [0, 2] {
            let sink = PostedClick {
                root: HWND::default(),
                screen: POINT::default(),
                button: "left",
                target: HWND::default(),
                client: POINT::default(),
                prev_fg: HWND::default(),
                target_root: HWND::default(),
                down: 0,
                double: 0,
                up: 0,
                flag: 0,
                wants_double: false,
                noact: None,
                suspended: None,
                error: Some("post failed".into()),
                refusal: None,
                exact: true,
            };
            let mut sink = Harness {
                sink,
                fail_at: Some(prefix),
                cleaned: None,
            };
            let GuardedResult::Sent { outcome } = run_guarded(&mut sink, 3, || Ok(())) else {
                panic!()
            };
            assert_eq!(outcome.events_sent, prefix as u32);
            assert_eq!(
                outcome.effect,
                if prefix == 0 {
                    DispatchEffect::Refused
                } else {
                    DispatchEffect::Partial
                }
            );
            assert_eq!(sink.cleaned, Some(prefix));
            assert_eq!(outcome.cleanup_results, [json!({"error":"post failed"})]);
        }
    }

    #[test]
    fn foreground_positive_partial_batch_is_counted_before_failure() {
        let sink = ForegroundClick {
            target: HWND::default(),
            sx: 0,
            sy: 0,
            mode: ClickMode::NonActivating,
            count: 1,
            downs: vec![],
            ups: vec![],
            move_input: INPUT::default(),
            down_input: INPUT::default(),
            up_input: INPUT::default(),
            prev_fg: HWND::default(),
            prev_cursor: POINT::default(),
            prev_cursor_valid: false,
            was_topmost: false,
            noactivate: None,
            foreground_target: None,
            error: None,
            refusal: None,
            batch_remaining: 2,
            batch_failed: true,
            activated: false,
            allow_input_assist: false,
            cursor_moved: false,
        };
        let mut sink = Harness {
            sink,
            fail_at: None,
            cleaned: None,
        };
        let GuardedResult::Sent { outcome } = run_guarded(&mut sink, 3, || Ok(())) else {
            panic!()
        };
        assert_eq!(outcome.events_sent, 2);
        assert_eq!(outcome.effect, DispatchEffect::Partial);
        assert_eq!(sink.cleaned, Some(2));
        assert!(outcome.cleanup_results[0]["error"]
            .as_str()
            .unwrap()
            .contains("SendInput inserted fewer"));
    }
}

#[cfg(test)]
mod focus_click_abort_tests {
    use super::*;

    #[test]
    fn escape_during_a_focus_click_records_the_click_and_no_requested_input() {
        let _ = crate::input_refusal::take_prepared_inputs();
        let error = focus_click_aborted(anyhow::Error::new(
            crate::input::escape_abort::StrokeAborted {
                inserted: 1,
                released: vec!["LButton".into()],
            },
        ));
        let aborted = error
            .downcast_ref::<crate::input::escape_abort::StrokeAborted>()
            .unwrap();
        assert_eq!(aborted.inserted, 0);
        assert_eq!(aborted.released, vec!["LButton".to_string()]);
        assert_eq!(
            crate::input_refusal::take_prepared_inputs(),
            vec![crate::input_refusal::FOCUS_CLICK]
        );
        // Nothing sent yet: nothing recorded.
        let _ = focus_click_aborted(anyhow::Error::new(
            crate::input::escape_abort::StrokeAborted {
                inserted: 0,
                released: Vec::new(),
            },
        ));
        assert!(crate::input_refusal::take_prepared_inputs().is_empty());
    }
}
