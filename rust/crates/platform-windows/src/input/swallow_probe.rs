// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Foreground input health and capability selection.

use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Ok,
    Swallowed,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Click,
    Text,
    Key,
    Chord,
    Drag,
    Scroll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    SendInput,
    Pen,
    Message,
    Refuse,
}

pub fn classify(action: Action, modifiers: bool, verdict: Verdict, visible: bool) -> Decision {
    if verdict != Verdict::Swallowed {
        return Decision::SendInput;
    }
    if modifiers {
        return Decision::Refuse;
    }
    match action {
        Action::Click if visible => Decision::Pen,
        Action::Text | Action::Key => Decision::Message,
        _ => Decision::Refuse,
    }
}

fn identity_change(previous: &(u32, String), current: &(u32, String)) -> Option<&'static str> {
    if previous.0 != current.0 {
        Some("session_changed")
    } else if previous.1 != current.1 {
        Some("desktop_changed")
    } else {
        None
    }
}

/// The verdict to report and whether to cache it, given whether the
/// foreground window around the probe was one the Driver may not send input
/// to. A probe key sent to an elevated foreground window is dropped by the
/// system, which looks exactly like swallowed input; caching that would
/// refuse input to every other window for the cache's lifetime.
pub fn settle(probed: Verdict, foreground_refused: bool) -> (Verdict, bool) {
    if foreground_refused && probed == Verdict::Swallowed {
        (Verdict::Unknown, false)
    } else {
        (probed, true)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    pub verdict: Verdict,
    pub age_ms: Option<u64>,
    pub last_invalidation_reason: Option<String>,
}

#[cfg(windows)]
mod platform {
    use super::{identity_change, Snapshot, Verdict};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_CONTROL_FLAGS,
        DESKTOP_READOBJECTS, UOI_NAME,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        KEYEVENTF_KEYUP, VIRTUAL_KEY,
    };

    struct Cache {
        value: Option<(Verdict, Instant)>,
        identity: Option<(u32, String)>,
        last_invalidation_reason: Option<String>,
    }
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    fn cache() -> &'static Mutex<Cache> {
        CACHE.get_or_init(|| {
            Mutex::new(Cache {
                value: None,
                identity: None,
                last_invalidation_reason: None,
            })
        })
    }

    pub fn snapshot() -> Snapshot {
        let cache = cache().lock().unwrap_or_else(|e| e.into_inner());
        let override_value = override_verdict();
        Snapshot {
            verdict: override_value
                .unwrap_or_else(|| cache.value.map_or(Verdict::Unknown, |v| v.0)),
            age_ms: if override_value.is_some() {
                None
            } else {
                cache
                    .value
                    .map(|v| v.1.elapsed().as_millis().min(u128::from(u64::MAX)) as u64)
            },
            last_invalidation_reason: cache.last_invalidation_reason.clone(),
        }
    }

    pub fn verdict() -> Verdict {
        if let Some(value) = override_verdict() {
            return value;
        }
        let mut cache = cache().lock().unwrap_or_else(|e| e.into_inner());
        let identity = match desktop_identity() {
            Some(identity) => identity,
            None => {
                cache.value = None;
                cache.identity = None;
                cache.last_invalidation_reason = Some("desktop_changed".into());
                return Verdict::Unknown;
            }
        };
        if let Some(previous) = &cache.identity {
            if let Some(reason) = identity_change(previous, &identity) {
                cache.last_invalidation_reason = Some(reason.into());
                cache.value = None;
            }
        }
        cache.identity = Some(identity);
        if let Some((value, at)) = cache.value {
            if at.elapsed() < Duration::from_secs(60) {
                return value;
            }
            cache.last_invalidation_reason = Some("expired".into());
        }
        if foreground_refused() {
            // The probe key goes to the foreground window, so it is held to
            // the same checks as any other input; against an elevated window
            // it would also only measure the integrity boundary.
            return Verdict::Unknown;
        }
        let (value, cacheable) = super::settle(probe(), foreground_refused());
        if cacheable {
            cache.value = Some((value, Instant::now()));
        }
        value
    }

    /// Whether the input preflight refuses the current foreground window: a
    /// security prompt or secure desktop, a higher-integrity or elevated
    /// process (or one whose level cannot be read), or a file dialog that
    /// cannot be safely used.
    fn foreground_refused() -> bool {
        let foreground = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
        if foreground.0.is_null() {
            return false;
        }
        let hwnd = foreground.0 as u64;
        crate::security_prompt::refuse_target(
            cua_driver_core::security_prompt::PromptInput::Refuse,
            hwnd,
        )
        .is_err()
            || crate::input::uipi::preflight_target(hwnd).is_err()
            || crate::save_panel::refuse_input(hwnd, &crate::save_panel::DialogInput::Generic)
                .is_err()
    }

    fn override_verdict() -> Option<Verdict> {
        match std::env::var("CUA_DRIVER_SENDINPUT_HEALTH").as_deref() {
            Ok("ok") => Some(Verdict::Ok),
            Ok("swallowed") => Some(Verdict::Swallowed),
            _ => None,
        }
    }

    fn desktop_identity() -> Option<(u32, String)> {
        let mut session = 0;
        unsafe { ProcessIdToSessionId(std::process::id(), &mut session) }.ok()?;
        if session == 0 {
            return None;
        }
        let desktop =
            unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) }
                .ok()?;
        let mut name = [0u16; 256];
        let result = unsafe {
            GetUserObjectInformationW(
                HANDLE(desktop.0),
                UOI_NAME,
                Some(name.as_mut_ptr().cast()),
                (name.len() * 2) as u32,
                None,
            )
        };
        let _ = unsafe { CloseDesktop(desktop) };
        result.ok()?;
        let len = name.iter().position(|v| *v == 0)?;
        Some((session, String::from_utf16(&name[..len]).ok()?))
    }

    fn key(up: bool) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0xfc),
                    dwFlags: if up {
                        KEYEVENTF_KEYUP
                    } else {
                        KEYBD_EVENT_FLAGS(0)
                    },
                    ..Default::default()
                },
            },
        }
    }

    fn probe() -> Verdict {
        let desktop =
            match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) }
            {
                Ok(desktop) => desktop,
                Err(_) => return Verdict::Unknown,
            };
        let _ = unsafe { CloseDesktop(desktop) };
        if unsafe { GetAsyncKeyState(0xfc) } < 0 {
            return Verdict::Unknown;
        }
        // The probe tap is released below, so it bypasses the held-input
        // journal.
        let sent = unsafe { crate::input::delivery::send_input_unjournaled(&[key(false)]) };
        let start = Instant::now();
        let mut down = false;
        if sent != 0 {
            while start.elapsed() < Duration::from_millis(100) {
                if unsafe { GetAsyncKeyState(0xfc) } < 0 {
                    down = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        let up = unsafe { crate::input::delivery::send_input_unjournaled(&[key(true)]) };
        if sent == 0 || up == 0 {
            Verdict::Unknown
        } else if down {
            Verdict::Ok
        } else {
            Verdict::Swallowed
        }
    }
}

#[cfg(windows)]
pub use platform::{snapshot, verdict};

#[cfg(windows)]
pub(crate) async fn health() -> Result<Verdict, cua_driver_core::protocol::ToolResult> {
    tokio::task::spawn_blocking(verdict).await.map_err(|error| {
        cua_driver_core::protocol::ToolResult::error(format!("Input health probe failed: {error}"))
    })
}

#[cfg(windows)]
pub(crate) fn refusal() -> cua_driver_core::protocol::ToolResult {
    cua_driver_core::protocol::ToolResult::error(
        "Foreground input is being swallowed; this action cannot be delivered safely.",
    )
    .with_structured(serde_json::json!({"code":"sendinput_swallowed", "effect":"refused"}))
}

/// Runs a fallback only after the target is confirmed foreground; never restores
/// over a different foreground window selected while the fallback was running.
#[cfg(windows)]
pub(crate) fn with_foreground<T>(
    hwnd: u64,
    focus: impl FnOnce() -> anyhow::Result<()>,
    action: impl FnOnce(u64) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId, SetForegroundWindow,
        GUITHREADINFO,
    };
    let target = HWND(hwnd as *mut _);
    let previous = unsafe { GetForegroundWindow() };
    let identity = crate::win32::capture_foreground_target(hwnd)
        .ok_or_else(|| anyhow::anyhow!("foreground_unavailable: target identity unavailable"))?;
    if !unsafe { crate::input::force_foreground_attached(target) } {
        anyhow::bail!("foreground_unavailable: could not activate target");
    }
    let result = (|| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        loop {
            let current = unsafe { GetForegroundWindow() };
            if current != target {
                anyhow::bail!("foreground_unavailable: target lost foreground before activation");
            }
            let thread = unsafe { GetWindowThreadProcessId(current, None) };
            let mut info = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            if thread != 0
                && unsafe { GetGUIThreadInfo(thread, &mut info) }.is_ok()
                && info.hwndActive == current
            {
                break;
            }
            if std::time::Instant::now() >= deadline {
                anyhow::bail!("foreground_unavailable: target did not process activation");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        focus()?;
        let current = unsafe { GetForegroundWindow() }.0 as usize as u64;
        if !crate::win32::foreground_matches_target_or_owned_window(identity, current) {
            anyhow::bail!("foreground_unavailable: target lost foreground");
        }
        action(current)
    })();
    let current = unsafe { GetForegroundWindow() }.0 as usize as u64;
    if !previous.0.is_null()
        && previous != target
        && crate::win32::foreground_matches_target_or_owned_window(identity, current)
    {
        let _ = unsafe { SetForegroundWindow(previous) };
    }
    result
}

#[cfg(windows)]
pub(crate) async fn pen_fallback(
    hwnd: u64,
    x: i32,
    y: i32,
    count: usize,
    button: &str,
    modifiers: bool,
) -> Option<cua_driver_core::protocol::ToolResult> {
    use cua_driver_core::protocol::ToolResult;
    let verdict = match health().await {
        Ok(v) => v,
        Err(e) => return Some(e),
    };
    if verdict != Verdict::Swallowed {
        return None;
    }
    if modifiers || !matches!(button, "left" | "right") {
        return Some(refusal());
    }
    let button = button.to_owned();
    let result = tokio::task::spawn_blocking(move || {
        with_foreground(
            hwnd,
            || Ok(()),
            |_| crate::input::inject::foreground_pen(hwnd, x, y, count, &button),
        )
    })
    .await;
    Some(match result {
        Ok(Ok(())) => ToolResult::text("Foreground pen input sent; its effect could not be verified.").with_structured(serde_json::json!({"delivery_path":"foreground-pen", "verified":false, "effect":"unverifiable"})),
        Ok(Err(error)) if error.downcast_ref::<crate::input::inject::StrokeInterrupted>().is_some() => ToolResult::error(error.to_string()).with_structured(serde_json::json!({"delivery_path":"foreground-pen", "verified":false, "effect":"unverifiable"})),
        Ok(Err(error)) if error.to_string().contains("sendinput_swallowed") => refusal(),
        Ok(Err(error)) => crate::input_refusal::error_result(&error),
        Err(error) => ToolResult::error(format!("foreground pen task failed: {error}")).with_structured(serde_json::json!({"effect":"uncertain"})),
    })
}

#[cfg(windows)]
pub(crate) async fn message_fallback<F, A>(
    hwnd: u64,
    modifiers: bool,
    focus: F,
    action: A,
) -> Option<cua_driver_core::protocol::ToolResult>
where
    F: FnOnce() -> anyhow::Result<()> + Send + 'static,
    A: FnOnce(u64) -> anyhow::Result<()> + Send + 'static,
{
    use cua_driver_core::protocol::ToolResult;
    let verdict = match health().await {
        Ok(v) => v,
        Err(e) => return Some(e),
    };
    if verdict != Verdict::Swallowed {
        return None;
    }
    if modifiers {
        return Some(refusal());
    }
    let result = tokio::task::spawn_blocking(move || with_foreground(hwnd, focus, action)).await;
    Some(match result {
        Ok(Ok(())) => ToolResult::text("Foreground message input sent; its effect could not be verified.").with_structured(serde_json::json!({"delivery_path":"foreground-message", "verified":false, "effect":"unverifiable"})),
        Ok(Err(error)) => ToolResult::error(error.to_string()).with_structured(serde_json::json!({"effect":"uncertain"})),
        Err(error) => ToolResult::error(format!("foreground message task failed: {error}")).with_structured(serde_json::json!({"effect":"uncertain"})),
    })
}

#[cfg(windows)]
pub async fn refusal_if_swallowed(action: Action) -> Option<cua_driver_core::protocol::ToolResult> {
    let verdict = match tokio::task::spawn_blocking(verdict).await {
        Ok(verdict) => verdict,
        Err(error) => {
            return Some(cua_driver_core::protocol::ToolResult::error(format!(
                "Input health probe failed: {error}"
            )))
        }
    };
    if classify(action, false, verdict, true) == Decision::Refuse {
        Some(
            cua_driver_core::protocol::ToolResult::error(
                "Foreground input is being swallowed; this action cannot be delivered safely.",
            )
            .with_structured(serde_json::json!({"code":"sendinput_swallowed", "effect":"refused"})),
        )
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swallowed_input_uses_only_supported_capabilities() {
        for verdict in [Verdict::Ok, Verdict::Unknown] {
            assert_eq!(
                classify(Action::Drag, true, verdict, false),
                Decision::SendInput
            );
        }
        assert_eq!(
            classify(Action::Click, false, Verdict::Swallowed, true),
            Decision::Pen
        );
        assert_eq!(
            classify(Action::Click, false, Verdict::Swallowed, false),
            Decision::Refuse
        );
        assert_eq!(
            classify(Action::Click, true, Verdict::Swallowed, true),
            Decision::Refuse
        );
        for action in [Action::Text, Action::Key] {
            assert_eq!(
                classify(action, false, Verdict::Swallowed, true),
                Decision::Message
            );
        }
        for action in [Action::Chord, Action::Drag, Action::Scroll] {
            assert_eq!(
                classify(action, false, Verdict::Swallowed, true),
                Decision::Refuse
            );
        }
    }

    #[test]
    fn input_desktop_and_session_changes_invalidate_the_cache() {
        let original = (4, "Default".to_owned());
        assert_eq!(identity_change(&original, &original), None);
        assert_eq!(
            identity_change(&original, &(4, "Locked".into())),
            Some("desktop_changed")
        );
        assert_eq!(
            identity_change(&original, &(5, "Default".into())),
            Some("session_changed")
        );
    }

    #[test]
    fn a_probe_blocked_by_an_elevated_foreground_is_not_cached_as_swallowed() {
        assert_eq!(settle(Verdict::Swallowed, true), (Verdict::Unknown, false));
        assert_eq!(
            settle(Verdict::Swallowed, false),
            (Verdict::Swallowed, true)
        );
        for verdict in [Verdict::Ok, Verdict::Unknown] {
            assert_eq!(settle(verdict, true), (verdict, true));
            assert_eq!(settle(verdict, false), (verdict, true));
        }
    }
}
