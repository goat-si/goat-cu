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
    let prompt = PromptInput::from_args(args);
    crate::security_prompt::refuse_target(prompt, hwnd).map_err(|r| r.tool_result())?;
    crate::input::uipi::preflight_target(hwnd).map_err(|r| r.tool_result())?;
    crate::save_panel::refuse_input(hwnd, input).map_err(|r| r.tool_result())?;
    Ok(())
}
