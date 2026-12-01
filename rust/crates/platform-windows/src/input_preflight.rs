// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The checks every Windows input tool runs on its resolved target window
//! before it focuses, fronts or sends anything.
//!
//! Order matters only for which refusal an agent sees first: a security
//! prompt, then an integrity or elevation block, then a file dialog whose
//! destination is restricted. Each check fails closed.

use cua_driver_core::protocol::ToolResult;
use cua_driver_core::security_prompt::PromptInput;
use serde_json::Value;

use crate::save_panel::DialogInput;

/// Refuse input to `hwnd` that Windows would drop, that would answer a
/// security prompt, or that would commit a restricted file-dialog choice.
pub fn check(args: &Value, hwnd: u64, input: &DialogInput<'_>) -> Result<(), ToolResult> {
    #[cfg(test)]
    if let Some(refusal) = forced::refusal(input) {
        return Err(refusal);
    }
    check_target(args, hwnd)?;
    crate::save_panel::refuse_input(hwnd, input).map_err(|r| r.tool_result())?;
    // Foreground keyboard input accepts a window the target owns as its
    // recipient, so an owned dialog or prompt in front gets the same checks.
    if matches!(
        input,
        DialogInput::Key { .. } | DialogInput::Hotkey { .. } | DialogInput::TypeText { .. }
    ) {
        if let Some(owned) = owned_foreground(hwnd) {
            check_target(args, owned)?;
            crate::save_panel::refuse_input(owned, input).map_err(|r| r.tool_result())?;
        }
    }
    Ok(())
}

/// The foreground window when the target owns it, else None.
fn owned_foreground(hwnd: u64) -> Option<u64> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetForegroundWindow, GetWindow, GA_ROOT, GW_OWNER,
    };
    unsafe {
        let target_root = GetAncestor(HWND(hwnd as *mut _), GA_ROOT);
        let foreground = GetForegroundWindow();
        if foreground.0.is_null() {
            return None;
        }
        let foreground_root = GetAncestor(foreground, GA_ROOT);
        let mut owners = Vec::new();
        let mut current = foreground_root;
        // Owner chains are short; the bound guards against a cycle.
        for _ in 0..16 {
            match GetWindow(current, GW_OWNER) {
                Ok(owner) if !owner.0.is_null() => {
                    owners.push(owner.0 as u64);
                    current = owner;
                }
                _ => break,
            }
        }
        crate::input::uipi::owned_recipient(target_root.0 as u64, foreground_root.0 as u64, &owners)
    }
}

/// The checks that need only the target window: a security prompt, then an
/// integrity or elevation block.
fn check_target(args: &Value, hwnd: u64) -> Result<(), ToolResult> {
    let prompt = PromptInput::from_args(args);
    crate::security_prompt::refuse_target(prompt, hwnd).map_err(|r| r.tool_result())?;
    crate::input::uipi::preflight_target(hwnd).map_err(|r| r.tool_result())?;
    Ok(())
}

/// The top-level window a screen-absolute action reaches: the window a real
/// click at the point would hit, else the foreground window.
pub fn desktop_target(point: Option<(i32, i32)>) -> u64 {
    let hit = point.map_or(0, |(x, y)| crate::input::uipi::click_recipient(x, y).0);
    if hit != 0 {
        return hit;
    }
    crate::input::mouse::foreground_window().unwrap_or(0)
}

/// Test control: make every check on the calling thread refuse, as a
/// security prompt in the foreground would, and record the input each tool
/// declared. Tool tests run on a current-thread runtime, so the checks a
/// tool makes run on the test's thread.
#[cfg(test)]
pub(crate) mod forced {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        static SEEN: RefCell<Option<Vec<&'static str>>> = const { RefCell::new(None) };
    }

    /// Start refusing; returns a guard that stops on drop.
    pub fn refuse_all() -> Guard {
        SEEN.with(|seen| *seen.borrow_mut() = Some(Vec::new()));
        Guard
    }

    pub struct Guard;
    impl Guard {
        /// The inputs checked so far, cleared.
        pub fn take(&self) -> Vec<&'static str> {
            SEEN.with(|seen| {
                seen.borrow_mut()
                    .as_mut()
                    .map(std::mem::take)
                    .unwrap_or_default()
            })
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            SEEN.with(|seen| *seen.borrow_mut() = None);
        }
    }

    pub(super) fn refusal(input: &DialogInput<'_>) -> Option<ToolResult> {
        let kind = match input {
            DialogInput::Click { .. } => "click",
            DialogInput::Key { .. } => "key",
            DialogInput::Hotkey { .. } => "hotkey",
            DialogInput::TypeText { .. } => "type_text",
            DialogInput::SetValue { .. } => "set_value",
            DialogInput::Generic => "target",
        };
        SEEN.with(|seen| {
            let mut seen = seen.borrow_mut();
            let seen = seen.as_mut()?;
            seen.push(kind);
            Some(
                crate::input_refusal::InputRefused::new(
                    cua_driver_core::security_prompt::SECURITY_PROMPT_PROTECTED,
                    "target_is_security_prompt",
                    "forced refusal",
                )
                .tool_result(),
            )
        })
    }
}
