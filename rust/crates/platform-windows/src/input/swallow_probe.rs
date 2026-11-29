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

#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    pub verdict: Verdict,
    pub age_ms: Option<u64>,
    pub last_invalidation_reason: Option<String>,
}

#[cfg(windows)]
mod platform {
    use super::{Snapshot, Verdict};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, OpenInputDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        KEYEVENTF_KEYUP, VIRTUAL_KEY,
    };

    struct Cache {
        value: Option<(Verdict, Instant)>,
        last_invalidation_reason: Option<String>,
    }
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    fn cache() -> &'static Mutex<Cache> {
        CACHE.get_or_init(|| {
            Mutex::new(Cache {
                value: None,
                last_invalidation_reason: None,
            })
        })
    }

    pub fn snapshot() -> Snapshot {
        let cache = cache().lock().unwrap_or_else(|e| e.into_inner());
        Snapshot {
            verdict: cache.value.map_or(Verdict::Unknown, |v| v.0),
            age_ms: cache
                .value
                .map(|v| v.1.elapsed().as_millis().min(u128::from(u64::MAX)) as u64),
            last_invalidation_reason: cache.last_invalidation_reason.clone(),
        }
    }

    pub fn verdict() -> Verdict {
        match std::env::var("CUA_DRIVER_SENDINPUT_HEALTH").as_deref() {
            Ok("ok") => return Verdict::Ok,
            Ok("swallowed") => return Verdict::Swallowed,
            _ => {}
        }
        let mut cache = cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((value, at)) = cache.value {
            if at.elapsed() < Duration::from_secs(60) {
                return value;
            }
            cache.last_invalidation_reason = Some("expired".into());
        }
        let value = probe();
        cache.value = Some((value, Instant::now()));
        value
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
        let sent = unsafe { crate::input::delivery::send_input(&[key(false)]) };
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
        let up = unsafe { crate::input::delivery::send_input(&[key(true)]) };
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
}
