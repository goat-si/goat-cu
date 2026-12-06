// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::goat::action_latency as latency;

use async_trait::async_trait;
use core_foundation::base::CFRelease;
use cua_driver_contract::PressKeyInput;
use cua_driver_core::{
    action_record::{
        ActionEffect, ActionEvidence, ActionExecutionRecord, ActionTransport, ActualDelivery,
        EvidenceKind, RequestedDelivery,
    },
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use libc;
use serde_json::Value;
use std::sync::Arc;

use crate::apps;
use crate::ax::bindings::{copy_bool_attr, copy_string_attr, AXUIElementRef};
use crate::focus_guard;
use crate::window_change_detector::{Changes, WindowChangeDetector};
use cua_driver_core::security_prompt::PromptInput;

use super::ToolState;

pub struct PressKeyTool {
    state: Arc<ToolState>,
}

impl PressKeyTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { state }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[derive(Debug)]
enum PressKeyDeliveryOutcome {
    Confirmed,
    Unverifiable,
    Failed(anyhow::Error),
}

fn map_delivery_outcome(result: anyhow::Result<bool>) -> PressKeyDeliveryOutcome {
    match result {
        Ok(true) => PressKeyDeliveryOutcome::Confirmed,
        Ok(false) => PressKeyDeliveryOutcome::Unverifiable,
        Err(error) => PressKeyDeliveryOutcome::Failed(error),
    }
}

fn semantic_action_for_request(key: &str, modifiers: &[String]) -> Option<&'static str> {
    if !modifiers.is_empty() {
        return None;
    }
    match key {
        "return" | "enter" => Some("AXConfirm"),
        "escape" => Some("AXCancel"),
        _ => None,
    }
}

fn advertised_semantic_action(
    key: &str,
    modifiers: &[String],
    advertised: &[String],
) -> Option<&'static str> {
    let action = semantic_action_for_request(key, modifiers)?;
    advertised
        .iter()
        .any(|candidate| candidate == action)
        .then_some(action)
}

fn semantic_press_result(display_key: &str, action: &str, pid: i32, confirmed: bool) -> ToolResult {
    let effect = if confirmed {
        ActionEffect::Confirmed
    } else {
        ActionEffect::Unverifiable
    };
    let mut record = ActionExecutionRecord::builder(
        effect,
        ActionTransport::MacosAxAction,
        RequestedDelivery::Background,
    )
    .actual_delivery(ActualDelivery::Background);
    if confirmed {
        record = record.evidence(ActionEvidence {
            kind: EvidenceKind::AccessibilityReadback,
            detail: "the same native AX element changed value or selection after the semantic key action".into(),
        });
    }
    ToolResult::text(format!(
        "✅ Performed {action} for {display_key} on pid {pid}."
    ))
    .with_structured(serde_json::json!({
        "path": "ax_semantic",
        "verified": confirmed,
        "effect": if confirmed { "confirmed" } else { "unverifiable" },
    }))
    .with_action_record(record.build().expect("semantic key record is valid"))
}

/// A Return/Escape whose addressed sheet window is gone afterwards: the
/// sheet's dismissal is the key's read-back.
fn sheet_closed_result(
    summary: String,
    path: &str,
    sheet_window_id: u32,
    transport: ActionTransport,
    changes: Option<&Changes>,
) -> ToolResult {
    let (status, surfaces) = changes.map_or((None, None), Changes::opened_surfaces);
    let record = ActionExecutionRecord::builder(
        ActionEffect::Confirmed,
        transport,
        RequestedDelivery::Background,
    )
    .actual_delivery(ActualDelivery::Background)
    .opened_surfaces(status, surfaces)
    .evidence(ActionEvidence {
        kind: EvidenceKind::WindowChange,
        detail: format!(
            "sheet window {sheet_window_id} is no longer listed by WindowServer after the key"
        ),
    })
    .build()
    .expect("a sheet-closed key record carries evidence");
    ToolResult::text(format!(
        "{summary} The sheet window {sheet_window_id} closed."
    ))
    .with_structured(serde_json::json!({
        "path": path,
        "verified": true,
        "effect": "confirmed",
        "sheet_closed": sheet_window_id,
    }))
    .with_action_record(record)
}

fn validate_post_target(pid: i32) -> anyhow::Result<()> {
    if pid <= 0 {
        anyhow::bail!("target pid {pid} is invalid");
    }
    // Both SLEventPostToPid and CGEventPostToPid are void APIs. A successful
    // call proves only that the request was accepted for posting, not that the
    // target consumed it. Reject the one positive pre-post failure oracle macOS
    // exposes: a process that no longer exists. EPERM still proves liveness.
    let status = unsafe { libc::kill(pid, 0) };
    if status == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EPERM) {
        Ok(())
    } else {
        anyhow::bail!("target pid {pid} is not available for event posting: {error}")
    }
}

/// Post the key (or action) once. Nothing is read before or after it: whether
/// the key changed anything is not checked here, so the result is always
/// unverifiable, and a caller that needs the effect observes the window.
fn dispatch_with_ax_oracle(
    _pid: i32,
    _window_id: Option<u32>,
    _explicit_element_ptr: Option<usize>,
    dispatch: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<bool> {
    dispatch()?;
    Ok(false)
}

/// A sent key has an unknown effect and never offers an automatic retry.
fn delivered_structured(confirmed: bool, foreground: bool, _chromium_embedder: bool) -> Value {
    serde_json::json!({
        "path": if foreground { "key_events_fg" } else { "key_events" },
        "verified": confirmed,
        "effect": if confirmed { "confirmed" } else { "unverifiable" },
    })
}

fn action_record(
    confirmed: bool,
    foreground: bool,
    changes: Option<&Changes>,
    _chromium_embedder: bool,
) -> ActionExecutionRecord {
    let effect = if confirmed {
        ActionEffect::Confirmed
    } else {
        ActionEffect::Unverifiable
    };
    let transport = if foreground {
        ActionTransport::MacosCgEventHid
    } else {
        ActionTransport::MacosCgEventPid
    };
    let requested = if foreground {
        RequestedDelivery::Foreground
    } else {
        RequestedDelivery::Background
    };
    let actual = if foreground {
        ActualDelivery::Foreground
    } else {
        ActualDelivery::Background
    };
    let mut record =
        ActionExecutionRecord::builder(effect, transport, requested).actual_delivery(actual);
    if confirmed {
        record = record.evidence(ActionEvidence {
            kind: EvidenceKind::AccessibilityReadback,
            detail: "the same native AX element changed value or selection after the key post"
                .into(),
        });
    } else {
        record = record.evidence(ActionEvidence {
            kind: EvidenceKind::NativeApiResult,
            detail: if foreground {
                "the key events were constructed and the foreground HID post was attempted".into()
            } else {
                "the key events were constructed and the PID-routed post was attempted".into()
            },
        });
    }
    let (status, surfaces) = changes.map_or((None, None), Changes::opened_surfaces);
    record
        .opened_surfaces(status, surfaces)
        .build()
        .expect("press_key record is valid")
}

#[derive(Debug, thiserror::Error)]
#[error("the addressed element did not acquire keyboard focus; no key was dispatched")]
struct KeyFocusUnconfirmed;

/// The pointer focus fallback clicked the element, and focus still did not
/// stick. No key was sent, but the click was, and it may have acted.
#[derive(Debug, thiserror::Error)]
#[error(
    "clicked the addressed element to focus it, but it did not acquire keyboard focus; \
     no key was dispatched, and the click may have acted"
)]
struct KeyFocusUnconfirmedAfterClick;

#[derive(Debug, thiserror::Error)]
pub(super) enum WindowFocusConflictError {
    #[error("addressed element does not belong to target window {target_window_id}")]
    AddressedElementOutsideWindow {
        pid: i32,
        target_window_id: u32,
        actual_window_id: Option<u32>,
    },
    #[error("target window {target_window_id} cannot receive process-scoped keys safely because sibling window {sibling_window_id} currently holds focus")]
    SiblingWindowFocused {
        pid: i32,
        target_window_id: u32,
        sibling_window_id: u32,
    },
    #[error("sheet window {sheet_window_id} cannot receive process-scoped keys safely: the app's focused element could not be proven to be inside that sheet")]
    SheetFocusUnproven { pid: i32, sheet_window_id: u32 },
}

fn map_focus_conflict_to_refusal(
    pid: i32,
    conflict: crate::ax::exact_target::WindowFocusConflict,
) -> Option<WindowFocusConflictError> {
    match conflict {
        crate::ax::exact_target::WindowFocusConflict::Clear => None,
        crate::ax::exact_target::WindowFocusConflict::AddressedElementOutsideWindow {
            target_window_id,
            actual_window_id,
        } => Some(WindowFocusConflictError::AddressedElementOutsideWindow {
            pid,
            target_window_id,
            actual_window_id,
        }),
        crate::ax::exact_target::WindowFocusConflict::SiblingWindowFocused {
            target_window_id,
            sibling_window_id,
        } => Some(WindowFocusConflictError::SiblingWindowFocused {
            pid,
            target_window_id,
            sibling_window_id,
        }),
        crate::ax::exact_target::WindowFocusConflict::SheetFocusUnproven { sheet_window_id } => {
            Some(WindowFocusConflictError::SheetFocusUnproven {
                pid,
                sheet_window_id,
            })
        }
    }
}

#[cfg(test)]
fn with_confirmed_key_focus<T>(
    target: Option<usize>,
    mut focus: impl FnMut(usize) -> anyhow::Result<()>,
    mut is_focused: impl FnMut(usize) -> bool,
    dispatch: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    with_confirmed_key_focus_or_fallback(
        target,
        &mut focus,
        &mut is_focused,
        |_| Ok(false),
        dispatch,
    )
}

fn with_confirmed_key_focus_or_fallback<T>(
    target: Option<usize>,
    focus: impl FnMut(usize) -> anyhow::Result<()>,
    is_focused: impl FnMut(usize) -> bool,
    fallback_focus: impl FnMut(usize) -> anyhow::Result<bool>,
    dispatch: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
    with_confirmed_key_focus_with_clock(
        target,
        focus,
        is_focused,
        fallback_focus,
        dispatch,
        || std::time::Instant::now() >= deadline,
        || std::thread::sleep(std::time::Duration::from_millis(10)),
    )
}

fn with_confirmed_key_focus_with_clock<T>(
    target: Option<usize>,
    mut focus: impl FnMut(usize) -> anyhow::Result<()>,
    mut is_focused: impl FnMut(usize) -> bool,
    _fallback_focus: impl FnMut(usize) -> anyhow::Result<bool>,
    dispatch: impl FnOnce() -> anyhow::Result<T>,
    mut expired: impl FnMut() -> bool,
    mut wait: impl FnMut(),
) -> anyhow::Result<T> {
    if let Some(target) = target {
        focus(target)?;
        loop {
            if is_focused(target) {
                break;
            }
            if expired() {
                return Err(KeyFocusUnconfirmed.into());
            }
            wait();
        }
    }
    dispatch()
}

/// Late CELL recheck inside the delivery context: activation may have
/// replaced the first responder since the early guard, so the actual focused
/// element is re-read immediately before the key is posted.
fn late_cell_refusal(
    pid: i32,
    window_id: Option<u32>,
    printable: bool,
    element_targeted: bool,
) -> anyhow::Result<()> {
    if printable && !element_targeted {
        // Fail closed at the final check: the earlier classification cannot
        // establish the focus that activation or a focus change produced.
        if !unsafe { super::not_editable::sync_focused_cell_allows(pid, window_id) } {
            anyhow::bail!(
                "not_editable: the focused element at delivery is a non-editing cell or is                  unreadable; no keys were sent"
            );
        }
    }
    Ok(())
}

pub(super) fn verify_raw_key_target(
    pid: i32,
    window_id: Option<u32>,
    pre_focus_ptr: Option<usize>,
    focused_key_route: bool,
) -> anyhow::Result<()> {
    let Some(wid) = window_id else {
        return Ok(());
    };
    if pre_focus_ptr.is_none() {
        return verify_untargeted_key_with(
            pid,
            wid,
            focused_key_route,
            || crate::ax::bindings::focused_window_id_of_pid(pid),
            |sample| match sample {
                Some(window) => crate::ax::exact_target::check_window_focus_conflict_with_sample(
                    pid, wid, None, window,
                ),
                None => crate::ax::exact_target::check_window_focus_conflict(pid, wid, None),
            },
        );
    }
    if focused_key_route {
        if let Some(ptr) = pre_focus_ptr {
            let exact_focus = super::type_text::element_in_requested_window(pid, wid, ptr)
                && crate::input::ax_actions::is_element_focused(pid, ptr);
            if !exact_focus {
                anyhow::bail!(
                    "the addressed element is not the application's focused element in window {wid}; no key was sent"
                )
            }
            if !super::type_text::focused_window_matches_element(pid, wid, ptr) {
                anyhow::bail!(
                    "the addressed element remains focused, but the application's key window is not the requested window or its proven sheet parent; no key was sent"
                )
            }
            return Ok(());
        } else if crate::ax::bindings::focused_window_id_of_pid(pid) != Some(wid) {
            anyhow::bail!(
                "window {wid} is not the application's positively confirmed key window; no key was sent"
            )
        }
    }
    let conflict = crate::ax::exact_target::check_window_focus_conflict(pid, wid, pre_focus_ptr);
    if let Some(err) = map_focus_conflict_to_refusal(pid, conflict) {
        return Err(err.into());
    }
    Ok(())
}

pub(crate) fn verify_untargeted_key_with(
    pid: i32,
    wid: u32,
    focused_key_route: bool,
    read_window: impl FnOnce() -> Option<u32>,
    conflict: impl FnOnce(Option<Option<u32>>) -> crate::ax::exact_target::WindowFocusConflict,
) -> anyhow::Result<()> {
    let sample = if focused_key_route {
        let window = read_window();
        if window != Some(wid) {
            anyhow::bail!(
                "window {wid} is not the application's positively confirmed key window; no key was sent"
            );
        }
        Some(window)
    } else {
        None
    };
    if let Some(err) = map_focus_conflict_to_refusal(pid, conflict(sample)) {
        return Err(err.into());
    }
    Ok(())
}

pub(super) fn should_check_belief_conflict(used_belief: bool) -> bool {
    used_belief
}

pub(super) fn verify_final_key_sample_with(
    pid: i32,
    wid: u32,
    focused_key_route: bool,
    cached: bool,
    sample: Option<u32>,
    conflict: impl FnOnce(Option<Option<u32>>) -> crate::ax::exact_target::WindowFocusConflict,
) -> anyhow::Result<()> {
    let require_match = focused_key_route || cached;
    if require_match && sample != Some(wid) {
        anyhow::bail!("window {wid} is not the application's positively confirmed key window; no key was sent");
    }
    if let Some(error) = map_focus_conflict_to_refusal(pid, conflict(Some(sample))) {
        return Err(error.into());
    }
    Ok(())
}

/// Whether the resolved key+modifiers is a printable insertion (a single
/// non-control character with no modifiers, or Shift only). Guard
/// eligibility is decided here, independent of the keycode/unicode
/// transport: printable names and shift chords count, named keys do not.
pub(super) fn printable_request(key: &str, modifiers: &[String]) -> bool {
    // The resolver keeps named space as "space"; it inserts a character.
    if key == "space" {
        return modifiers.iter().all(|m| m == "shift");
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) if !ch.is_control() => modifiers.iter().all(|m| m == "shift"),
        _ => false,
    }
}

/// The key a call names, as typed and resolved with its modifiers, or the
/// refusal for a missing or unknown one. Pure: it reads only the arguments.
pub(super) fn requested_key(args: &Value) -> Result<(String, String, Vec<String>), ToolResult> {
    use cua_driver_core::tool_args::ArgsExt;
    let key_raw = args.require_str("key")?;
    let (key, modifiers) =
        crate::input::keyboard::resolve_key_press(&key_raw, &args.str_array("modifiers"))
            .map_err(invalid_key)?;
    Ok((key_raw, key, modifiers))
}

/// The key as the result names it: the chord actually sent (`shift+8`), with
/// the requested name after it when that differs (`shift+8 (*)`).
pub(super) fn pressed_key_display(key_raw: &str, key: &str, modifiers: &[String]) -> String {
    let chord = modifiers
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(key))
        .collect::<Vec<_>>()
        .join("+");
    let raw = key_raw.trim();
    let named = match raw.rsplit_once('+') {
        Some((_, last)) if !last.is_empty() => last,
        _ => raw,
    };
    if named.eq_ignore_ascii_case(key) {
        chord
    } else {
        format!("{chord} ({raw})")
    }
}

/// A key or modifier this driver cannot press, refused before anything is sent.
pub(super) fn invalid_key(error: anyhow::Error) -> ToolResult {
    let message = error.to_string();
    ToolResult::error(&message).with_structured(serde_json::json!({
        "code": "invalid_arguments",
        "effect": "refused",
        "dispatched": false,
        "message": message,
    }))
}

/// The result of a semantic key action (AXConfirm, AXCancel …) whose perform
/// did not return success, by the core write-outcome rule (#279, wp3c
/// review): a coded refusal when nothing reached the app, an unverifiable
/// answer when it may have acted, otherwise the delivery failure.
fn semantic_perform_error(error: anyhow::Error) -> ToolResult {
    if let Some(refusal) = super::not_delivered_refusal(&error) {
        return refusal;
    }
    if let Some(uncertain) = error.downcast_ref::<crate::input::ax_actions::ActionMayHaveActed>() {
        return ToolResult::text(format!("⚠️ {uncertain}")).with_structured(serde_json::json!({
            "path": "ax_semantic",
            "verified": false,
            "effect": "unverifiable",
            "keys_sent": false,
            "code": "ax_action_unverified",
        }));
    }
    delivery_failed(error)
}

pub(super) fn delivery_failed(error: anyhow::Error) -> ToolResult {
    if let Some(refusal) = crate::focus_arbiter::user_typing_tool_result(&error) {
        return refusal;
    }
    if let Some(refusal) = crate::input::escape_abort::tool_result(&error) {
        return refusal;
    }
    if let Some(refusal) = crate::security_prompt::tool_result(&error) {
        return refusal;
    }
    if let Some(refusal) = super::key_focus_unconfirmed_error(&error) {
        return refusal;
    }
    if let Some(conflict) = error.downcast_ref::<WindowFocusConflictError>() {
        return match *conflict {
            WindowFocusConflictError::AddressedElementOutsideWindow {
                pid,
                target_window_id,
                actual_window_id,
            } => ToolResult::error(conflict.to_string()).with_structured(serde_json::json!({
                "code": cua_driver_core::background_input::refusal_codes::ELEMENT_OUTSIDE_TARGET_WINDOW,
                "effect": "refused",
                "dispatched": false,
                "pid": pid,
                "window_id": target_window_id,
                "actual_window_id": actual_window_id,
                "message": conflict.to_string(),
            })),
            WindowFocusConflictError::SiblingWindowFocused {
                pid,
                target_window_id,
                sibling_window_id,
            } => ToolResult::error(conflict.to_string()).with_structured(serde_json::json!({
                "code": cua_driver_core::background_input::refusal_codes::SAME_PID_KEYBOARD_AMBIGUITY,
                "effect": "refused",
                "dispatched": false,
                "pid": pid,
                "window_id": target_window_id,
                "sibling_window_id": sibling_window_id,
                "message": conflict.to_string(),
            })),
            WindowFocusConflictError::SheetFocusUnproven {
                pid,
                sheet_window_id,
            } => ToolResult::error(conflict.to_string()).with_structured(serde_json::json!({
                "code": cua_driver_core::background_input::refusal_codes::SAME_PID_KEYBOARD_AMBIGUITY,
                "effect": "refused",
                "dispatched": false,
                "pid": pid,
                "window_id": sheet_window_id,
                "message": conflict.to_string(),
            })),
        };
    }
    if error.is::<KeyFocusUnconfirmed>() {
        return ToolResult::text(error.to_string()).with_structured(serde_json::json!({
            "code": "target_focus_unconfirmed", "effect": "unverifiable", "keys_sent": false,
            "retryable": false,
            "message": error.to_string(),
        }));
    }
    if error.is::<KeyFocusUnconfirmedAfterClick>() {
        // Not an error: the click was sent and may have acted. The caller
        // reads the window before sending anything again.
        return ToolResult::text(format!("⚠️ {error}")).with_structured(serde_json::json!({
            "code": "target_focus_unconfirmed_after_click",
            "path": "cgevent",
            "effect": "unverifiable",
            "keys_sent": false,
            "message": error.to_string(),
        }));
    }
    let message = format!("press_key delivery failed: {error}");
    ToolResult::error(&message).with_structured(serde_json::json!({
        "code": "delivery_failed",
        "message": message,
    }))
}

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "press_key".into(),
        description: "Press and release one key. `delivery_mode` as in click/type_text.\n\
            - `background` (default): posts to the pid without raising the window; with `element_token` it focuses that element first.\n\
            - `foreground`: fronts the exact window (needs `window_id`), sends a real HID key transition (Chromium content, inline editors, menu equivalents), then restores the prior app.\n\
            \n\
            An element target whose focus cannot be confirmed is refused with `target_focus_unconfirmed`, effect \"refused\", and no key dispatched.\n\
            Confirmed only when a native AX value/selection read-back changes; otherwise `effect:\"unverifiable\"` (not a delivery failure). Keys: return, tab, escape, up/down/left/right, space, delete, home, end, pageup, pagedown, f1-f12, any letter or digit.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "required": ["key"],
            "properties": {
                "session": cua_driver_core::tool_schema::session_schema(),
                "pid": { "type": "integer", "description": "Target process ID." },
                "key": { "type": "string", "description": "Key name." },
                "duration_ms": { "type": "integer", "minimum": 0, "maximum": 30000, "description": "Key-down hold in milliseconds; omitted uses the configured key gap." },
                "modifiers": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "cmd, shift, option/alt, ctrl, fn."
                },
                "window_id": { "type": "integer", "description": "Target window; required for foreground. Does not raise by itself." },
                "element_token": cua_driver_core::tool_schema::element_token_schema(),
                "x": { "type": "number", "description": "Screenshot-pixel X: pixel-click to focus, then send the key. With y, no element_token." },
                "y": { "type": "number", "description": "Screenshot-pixel Y (see x)." },
                "scope": { "type": "string", "enum": ["window", "desktop"], "default": "window", "description": "\"desktop\" with no pid/window_id sends to the frontmost app." },
                "delivery_mode": cua_driver_core::tool_schema::delivery_mode_schema_with("Default \"background\": no fronting or focus steal. \"foreground\": briefly front the window, act, restore the prior app; last resort when background did not land."),
                "locked_input": super::locked_input_schema(),
                "guard_affirmative_submit": {
                    "type": "boolean",
                    "description": "When true, refuse Return/Enter on an active modal sheet's default/affirmative button or a host-designated messaging composer (code:\"confirmation_required\", recovery_action:\"ask_user\"). Escape remains permitted. Default false."
                }
            },
            "additionalProperties": false
        }),
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    })
}

#[async_trait]
impl Tool for PressKeyTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let duration = match super::key_delivery_guard::duration_from_args(&args) {
            Ok(duration) => duration,
            Err(refusal) => return refusal,
        };
        if let Err(refusal) = crate::lockscreen::refuse_if_locked() {
            return refusal;
        }
        let guard_affirmative_submit = match parse_guard_affirmative_submit(&args) {
            Ok(flag) => flag,
            Err(refusal) => return refusal,
        };
        if args.opt_str("scope").as_deref() == Some("desktop")
            && args.get("pid").is_none()
            && args.get("window_id").is_none()
        {
            let input = match parse_typed_projection::<PressKeyInput>("press_key", &args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            if let Some(refusal) = cua_driver_core::browser::protection::frontmost_app_refusal(
                "press_key",
                crate::apps::frontmost_pid().map(i64::from),
            ) {
                return refusal;
            }
            let (key, modifiers) = match crate::input::keyboard::resolve_key_press(
                &input.key,
                &input.modifiers.unwrap_or_default(),
            ) {
                Ok(resolved) => resolved,
                Err(error) => return invalid_key(error),
            };
            {
                let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                if let Err(refusal) = crate::save_panel::guard_frontmost_action(
                    crate::save_panel::SavePanelAction::PressKey {
                        key: &key,
                        modifiers: &modifier_refs,
                    },
                ) {
                    return refusal;
                }
            }
            if guard_affirmative_submit {
                if let Err(refusal) = guard_affirmative_submit_key(
                    "press_key",
                    &key,
                    crate::apps::frontmost_pid(),
                    None,
                ) {
                    return refusal;
                }
            }
            let key_for_input = key.clone();
            let display_key = pressed_key_display(&input.key, &key, &modifiers);
            let early_front_pid = crate::apps::frontmost_pid();
            let checked_start = early_front_pid.and_then(|pid| {
                crate::process_identity::process_fingerprint(i64::from(pid))
                    .and_then(|f| f.start_time)
            });
            if printable_request(&key, &modifiers) {
                // Desktop scope dispatches globally: check the frontmost
                // app's focused element and fail closed before any key.
                match early_front_pid {
                    Some(front_pid) => {
                        if let Some(refusal) =
                            super::not_editable::guard_untargeted(front_pid, None).await
                        {
                            return refusal;
                        }
                    }
                    None => {
                        return super::not_editable::not_editable_result(
                            "the frontmost application could not be determined, so editability                              is unknown; no keys were sent."
                                .into(),
                            super::not_editable::FocusDispatch::None,
                        )
                    }
                }
            }
            let (Some(checked_pid), Some(checked_start)) = (early_front_pid, checked_start) else {
                return ToolResult::error(
                    "the frontmost process instance could not be proven; no keys were sent",
                );
            };
            let printable_desktop = printable_request(&key, &modifiers);
            if let Some(refusal) = super::hotkey::browser_refusal_after_cursor(
                super::cursor_tools::position_desktop_keyboard_cursor(&self.state, &args),
                || {
                    cua_driver_core::browser::protection::frontmost_app_refusal(
                        "press_key",
                        early_front_pid.map(i64::from),
                    )
                },
            )
            .await
            {
                return refusal;
            }
            let prompt = PromptInput::from_args(&args);
            let control = Arc::new(crate::input::key_hold::HoldControl::default());
            let result =
                super::key_delivery_guard::run_owned((), (), control, move |control, _scope| {
                    if control.is_cancelled() {
                        anyhow::bail!("key delivery cancelled");
                    }
                    super::not_editable::desktop_dispatch_guard(checked_pid, printable_desktop)?;
                    crate::security_prompt::refuse_frontmost_keys(prompt)?;
                    let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                    crate::input::key_hold::deliver(
                        crate::input::key_hold::KeyRoute::GuardedGlobal(checked_pid, checked_start),
                        &key_for_input,
                        &modifier_refs,
                        duration,
                        &control,
                    )
                })
                .await;
            return match result {
                Ok(Ok(())) => ToolResult::text(format!("Pressed {display_key} on the desktop."))
                    .with_structured(serde_json::json!({
                        "scope": "desktop",
                        "path": "hid",
                        "effect": "unverifiable"
                    })),
                Ok(Err(error)) => match crate::input::escape_abort::tool_result(&error)
                    .or_else(|| crate::security_prompt::tool_result(&error))
                {
                    Some(refusal) => refusal,
                    None => super::not_editable::account_focus_receipt(
                        ToolResult::error(format!("desktop press_key failed: {error}")),
                        None,
                    ),
                },
                Err(error) => super::not_editable::account_focus_receipt(
                    ToolResult::error(format!("desktop press_key task failed: {error}")),
                    None,
                ),
            };
        }
        // Resolve the key first: an unknown name is refused before any
        // target work, so nothing is focused or sent for it.
        let (key_raw, key, modifiers) = match requested_key(&args) {
            Ok(requested) => requested,
            Err(refusal) => return refusal,
        };
        let pid = match super::target_pid(&self.state, &args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let window_id_arg = args.opt_u64("window_id");
        let evidence = crate::process_identity::evidence(&args, pid).await;
        let resolved = match latency::resolve(|| {
            self.state
                .snapshots
                .resolve_for_instance(pid, &args, evidence)
        }) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let (element_index, window_id, pre_focus_guard) = resolved.into_parts(window_id_arg);
        let window_id = match super::native_window_id(window_id) {
            Ok(window_id) => window_id,
            Err(error) => return error,
        };
        if guard_affirmative_submit {
            if let Err(refusal) =
                guard_affirmative_submit_key("press_key", &key, Some(pid), window_id)
            {
                return refusal;
            }
        }
        {
            let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            if let Err(refusal) = crate::save_panel::guard_target_action(
                pid,
                window_id,
                crate::save_panel::SavePanelAction::PressKey {
                    key: &key,
                    modifiers: &modifier_refs,
                },
            ) {
                return refusal;
            }
        }

        if let Err(error) = validate_post_target(pid) {
            return delivery_failed(error);
        }
        let display_key = pressed_key_display(&key_raw, &key, &modifiers);
        // delivery_mode gates the raise: background (default) never fronts the
        // window (auth-envelope post, even with window_id); foreground is the
        // explicit NSMenu-activation rung. Matches click/type_text/hotkey.
        let delivery_mode = super::DeliveryMode::parse(args.opt_str("delivery_mode").as_deref());
        let fg = delivery_mode.is_foreground();
        // The person is working in this app: nothing is sent.
        if !fg {
            if let Err(refusal) = super::gate_user_takeover(pid, window_id) {
                return refusal;
            }
        }

        // Argument-shape errors are reported before any gating or retained
        // lookups: a malformed call must fail the same way regardless of
        // background-target state.
        let px = args.get("x").and_then(|v| v.as_f64());
        let py = args.get("y").and_then(|v| v.as_f64());
        if px.is_some() && py.is_some() && element_index.is_some() {
            return ToolResult::error(
                "Pass either element_token (ax) or x,y (px) to press_key, not both.",
            );
        }

        let pre_focus_ptr: Option<usize> = pre_focus_guard.as_ref().map(|g| g.as_ptr());

        if fg {
            if let Err(refusal) = super::gate_foreground_physical_idle(pid, window_id) {
                return refusal;
            }
        }

        let locked_input = args.get("locked_input").and_then(Value::as_bool) == Some(true);
        let mut _mutation_lease = if !fg && window_id.is_some() {
            Some(
                latency::timed(
                    latency::Stage::KeyLease,
                    super::acquire_background_mutation(pid),
                )
                .await,
            )
        } else {
            None
        };

        // Return/Escape first use an advertised semantic action on the exact
        // element. Pixel requests skip this branch: their requested point has
        // not been focused yet, so the old focused element must not confirm.
        if !fg && px.is_none() && semantic_action_for_request(&key, &modifiers).is_some() {
            let semantic_guard = if let Some(guard) = pre_focus_guard.clone() {
                Some(guard)
            } else if let Some(wid) = window_id {
                latency::spawn_action_blocking(move || unsafe {
                    crate::ax::exact_target::focused_element_in_window(pid, wid).map(|ptr| {
                        let owned = crate::ax::snapshot::RetainedElement::retain(ptr as usize);
                        CFRelease(ptr as _);
                        owned
                    })
                })
                .await
                .ok()
                .flatten()
            } else {
                None
            };
            if let (Some(wid), Some(lease), Some(guard)) =
                (window_id, _mutation_lease.as_ref(), semantic_guard)
            {
                let ptr = guard.as_ptr();
                let advertised = latency::spawn_action_blocking(move || unsafe {
                    crate::ax::bindings::copy_action_names(ptr as AXUIElementRef)
                })
                .await
                .unwrap_or_default();
                if let Some(action) = advertised_semantic_action(&key, &modifiers, &advertised) {
                    if let Err(refusal) = lease
                        .gate_again(
                            wid,
                            Some(ptr),
                            cua_driver_core::background_input::BackgroundAction::AxSemantic,
                        )
                        .await
                    {
                        return super::key_delivery_guard::semantic_duration(refusal, duration);
                    }
                    let result = latency::spawn_action_blocking(move || {
                        let sheet = super::sheet_close::SheetWatch::for_window(pid, wid);
                        // The observation counts from the action itself, not
                        // from the end of the oracle's own read-back.
                        let posted = std::cell::Cell::new(None);
                        let confirmed = dispatch_with_ax_oracle(pid, Some(wid), Some(ptr), || {
                            let result = crate::input::ax_actions::perform_ax_action(ptr, action);
                            posted.set(Some(std::time::Instant::now()));
                            result
                        })?;
                        Ok::<_, anyhow::Error>((
                            confirmed,
                            sheet
                                .filter(|sheet| {
                                    !confirmed
                                        && posted.get().is_some_and(|at| sheet.closed_after(at))
                                })
                                .map(|sheet| sheet.sheet_window_id()),
                        ))
                    })
                    .await;
                    return super::key_delivery_guard::semantic_duration(
                        match result {
                            Ok(Ok((_, Some(sheet)))) => sheet_closed_result(
                                format!("✅ Performed {action} for {display_key} on pid {pid}."),
                                "ax_semantic",
                                sheet,
                                ActionTransport::MacosAxAction,
                                None,
                            ),
                            Ok(Ok((confirmed, None))) => {
                                semantic_press_result(&display_key, action, pid, confirmed)
                            }
                            Ok(Err(error)) => semantic_perform_error(error),
                            Err(error) => delivery_failed(anyhow::anyhow!(
                                "semantic key task failed: {error}"
                            )),
                        },
                        duration,
                    );
                }
            }
        }

        let native_background_menu_app = !super::type_text::is_browser_pid(pid)
            && !crate::browser::electron_js::ElectronJs::is_electron(pid);
        if !fg
            && px.is_none()
            && pre_focus_ptr.is_some()
            && native_background_menu_app
            && super::menu_equivalent::Combo::parse(&modifiers, &key).is_some()
        {
            return super::pre_dispatch_refusal(
                "background_unavailable",
                "press_key: an explicit native element Command chord cannot be rebound safely after menu priming, and raw native menu keys can no-op. Use the window-only shortcut or a direct element action; no key or menu action was sent.".to_owned(),
            );
        }

        // ── Menu key equivalents in a native app ──
        // Background key events reach a window's views but never its app's
        // menu key equivalents: a background cmd+a to TextEdit was reported
        // "Pressed" and selected nothing. After the exact-target gate, the key
        // scope and the focus-conflict check above, and under the same
        // per-PID lease, a Command combo that is a menu item's key equivalent
        // runs that item through accessibility, or is refused with no keys
        // sent, as hotkey does. Browsers, Electron and the
        // px form keep the key route.
        if !fg && px.is_none() && pre_focus_ptr.is_none() {
            if let (Some(wid), Some(lease), Some(combo)) = (
                window_id,
                _mutation_lease.as_ref(),
                super::menu_equivalent::Combo::parse(&modifiers, &key),
            ) {
                let lookup = combo.clone();
                let lookup_result = super::menu_equivalent::spawn_lookup(move || {
                    let native = !super::type_text::is_browser_pid(pid)
                        && !crate::browser::electron_js::ElectronJs::is_electron(pid);
                    super::menu_equivalent::lookup_native_menu(native, || {
                        super::menu_equivalent::find(pid, &lookup)
                    })
                })
                .await;
                let menu_item = match super::menu_equivalent::lookup_worker_result(lookup_result) {
                    super::menu_equivalent::InitialLookup::Lookup(
                        super::menu_equivalent::MenuLookup::Found(item),
                    ) => Some(item),
                    super::menu_equivalent::InitialLookup::Lookup(
                        super::menu_equivalent::MenuLookup::Incomplete(_),
                    ) => {
                        return super::menu_equivalent::lookup_refusal("press_key");
                    }
                    super::menu_equivalent::InitialLookup::Skipped
                    | super::menu_equivalent::InitialLookup::Lookup(
                        super::menu_equivalent::MenuLookup::Absent,
                    ) => None,
                };
                if let Some(item) = menu_item {
                    if let Err(refusal) = lease
                        .gate_again(
                            wid,
                            None,
                            cua_driver_core::background_input::BackgroundAction::AxSemantic,
                        )
                        .await
                    {
                        return refusal;
                    }
                    // The item found above only decides that this chord is a
                    // menu command; it is looked up again once the window is
                    // the app's key window, since enablement and even the item
                    // can differ per window.
                    let _ = item;
                    let lease = _mutation_lease
                        .take()
                        .expect("background window actions hold the per-pid lease");
                    let result = native_menu_chord(
                        lease,
                        wid,
                        combo,
                        display_key.clone(),
                        (key.clone(), modifiers.clone()),
                        duration,
                    )
                    .await;
                    let physical = result
                        .structured_content
                        .as_ref()
                        .is_some_and(|value| value["path"] == "keys_under_scope");
                    return if physical {
                        result
                    } else {
                        super::key_delivery_guard::semantic_duration(result, duration)
                    };
                }
            }
        }

        let focused_key_route = !fg && crate::input::skylight::is_focus_without_raise_available();

        // A minimized target takes the exact-window route below like any other:
        // press_key never restores a window for a key and minimizes it again,
        // because the re-minimize cannot be ordered after the app consumed the
        // posted key (goat-si/cua-driver#125).

        // Exact-window key gate reads (all are currently retained):
        // WindowServer owner | kept | stale/foreign-window refusal.
        // Session lock | kept | lock-screen refusal.
        // AXWindows and sheet ancestry | kept | target existence and sheets.
        // AXMinimized and AXHidden | kept | visibility refusal.
        // Addressed element ancestry | kept | element-target refusal.
        // AXFocusedWindow and competing WindowServer rows | kept | generic-key
        // ambiguity; exact-window keys do not use the competing count.
        // The final focused-window sample and conflict check are separate and
        // still run immediately before key delivery.
        let under_lock = if !fg {
            if let (Some(wid), Some(lease)) = (window_id, _mutation_lease.as_ref()) {
                if pre_focus_ptr.is_some_and(|ptr| {
                    !super::type_text::element_in_requested_window(pid, wid, ptr)
                }) {
                    return super::pre_dispatch_refusal(
                        "element_outside_target_window",
                        "press_key: the addressed element is not in the requested window or its exact sheet ancestry; no key was sent.",
                    );
                }
                let action = if focused_key_route {
                    cua_driver_core::background_input::BackgroundAction::ExactWindowKeysFocused
                } else {
                    super::window_keyboard_action(
                        cua_driver_core::background_input::BackgroundAction::GenericKey,
                    )
                };
                let gate_window_id = pre_focus_ptr
                    .filter(|ptr| super::type_text::element_in_requested_window(pid, wid, *ptr))
                    .map(|ptr| super::type_text::gate_window_id_for_element(ptr, wid))
                    .unwrap_or(wid);
                match latency::timed(
                    latency::Stage::KeyGateAgain,
                    lease.gate_again_under_lock(gate_window_id, pre_focus_ptr, action, locked_input),
                )
                .await
                {
                    Ok(under_lock) => under_lock,
                    Err(refusal) => return refusal,
                }
            } else {
                false
            }
        } else {
            false
        };

        // The addressed window must be the app's confirmed key window before
        // any key (or focus click) goes out; otherwise refuse (window_not_key).
        // Under a lock it cannot be confirmed, and the caller accepted that.
        let _key_scope = match latency::timed(
            latency::Stage::KeyEntry,
            super::acquire_key_scope_with_eligibility(
                pid,
                window_id,
                fg || under_lock,
                pre_focus_ptr.is_none() && px.is_none() && py.is_none(),
            ),
        )
        .await
        {
            Ok(scope) => scope,
            Err(refusal) => return refusal,
        };

        if let (true, Some(wid), Some(_), Some(_)) = (under_lock, window_id, px, py) {
            return super::locked_pixel_refusal(pid, wid);
        }

        let printable = printable_request(&key, &modifiers);
        // CELL rule for untargeted printable keys: a non-editing cell (or an
        // unreadable focused element) refuses the call before any key.
        if !under_lock && printable && pre_focus_guard.is_none() && px.is_none() {
            if let Some(refusal) = latency::timed(
                latency::Stage::KeyGuardUntargeted,
                super::not_editable::guard_untargeted(pid, window_id),
            )
            .await
            {
                return refusal;
            }
        }

        // px form: pixel-click to focus, then the key goes to the focused element.
        // Reuses click's translation + delivery_mode; after it, deliver via the
        // plain background path (the focus-click already handled fronting if fg).
        let mut px_receipt = None;
        let px_focus = {
            if let (Some(cx), Some(cy)) = (px, py) {
                let from_zoom = args
                    .get("from_zoom")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let focus_receipt = match super::focus_by_pixel(
                    &self.state,
                    pid,
                    window_id,
                    cx,
                    cy,
                    fg,
                    args.opt_str("session"),
                    args.opt_str("_session_id"),
                    from_zoom,
                    _mutation_lease.as_ref(),
                    super::prior_from_key_scope(_key_scope.as_deref()),
                    printable,
                )
                .await
                {
                    Ok(receipt) => receipt,
                    Err(e) => return e,
                };
                px_receipt = Some(focus_receipt);
                if printable
                    && !super::not_editable::focused_cell_allows_typing(pid, window_id).await
                {
                    return super::not_editable::not_editable_result(
                        "the element focused by the click is not being edited; no keys were sent."
                            .into(),
                        focus_receipt,
                    );
                }
                true
            } else {
                false
            }
        };

        // The px form's focus click already moved the cursor. Otherwise place
        // a named session's cursor on the element, or its remembered position,
        // or the window centre, so a keyboard-first session stays visible.
        if !px_focus {
            let _cursor_span = latency::span(latency::Stage::CursorWork);
            let element_center = match pre_focus_guard.clone() {
                Some(guard) => latency::spawn_action_blocking(move || unsafe {
                    crate::ax::bindings::element_screen_center(
                        guard.as_ptr() as crate::ax::bindings::AXUIElementRef
                    )
                })
                .await
                .ok()
                .flatten(),
                None => None,
            };
            super::cursor_tools::position_keyboard_cursor(
                &self.state,
                &args,
                window_id,
                element_center,
            )
            .await;
        }

        // ── Focus-suppression wrap (Swift WindowChangeDetector + FocusGuard) ──
        // Single-key presses can fire autocomplete (Return on a search
        // box opens a results popover) or trigger menu shortcuts that
        // open windows. Wrapping mirrors the hotkey path.
        //
        // The AX focus_element() pre-write also runs inside the closure
        // so any reflex activations it triggers are caught by both the
        // wildcard snapshot suppressor and the targeted FocusGuard lease.
        let (prior_front, snapshot) = latency::section(latency::Stage::WindowSetup, || {
            let prior_front = apps::frontmost_pid();
            (prior_front, WindowChangeDetector::snapshot(prior_front))
        });
        // Return/Escape to a sheet: its window closing is the key's
        // read-back. The baseline is read before the post.
        let sheet_watch = match window_id {
            Some(wid)
                if !fg && !px_focus && semantic_action_for_request(&key, &modifiers).is_some() =>
            {
                latency::spawn_action_blocking(move || {
                    super::sheet_close::SheetWatch::for_window(pid, wid)
                })
                .await
                .ok()
                .flatten()
            }
            _ => None,
        };
        let prompt = PromptInput::from_args(&args);

        // When the background key post returned: the sheet watch counts from it.
        let posted_at = std::sync::Arc::new(std::sync::Mutex::new(None::<std::time::Instant>));
        let posted_in = posted_at.clone();
        let focus_sample = Arc::new(std::sync::Mutex::new(None));
        let focus_sample_in = focus_sample.clone();
        let control = Arc::new(crate::input::key_hold::HoldControl::default());
        let result = focus_guard::with_focus_suppressed(
            Some(pid),
            prior_front,
            "press_key.CGEvent",
            || async move {
                super::key_delivery_guard::run_owned(_mutation_lease, _key_scope, control, move |control, key_scope| {
                    if control.is_cancelled() { anyhow::bail!("key delivery cancelled"); }
                    let pre_focus_ptr = pre_focus_guard.as_ref().map(|guard| guard.as_ptr());
                    let m: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                    // Foreground rung: keep the exact target frontmost through a genuine
                    // physical HID key down/up pair, then restore. PID-routed events without the
                    // authentication envelope reach NSMenu, but Chromium/Electron may
                    // silently discard them even while frontmost; the guarded HID route
                    // is accepted by both. Skipped when px-focus already handled the
                    // target-specific foreground transition.
                    if fg && !px_focus {
                        let wid = window_id.ok_or_else(|| {
                            anyhow::anyhow!(
                                "delivery_mode=foreground requires window_id for press_key"
                            )
                        })?;
                        return dispatch_with_ax_oracle(pid, window_id, pre_focus_ptr, || {
                            crate::input::skylight::with_foreground_hid_activation(
                                pid as libc::pid_t,
                                wid,
                                || {
                                    // Activation may replace the first responder; confirm inside the HID guard.
                                    with_confirmed_key_focus_or_fallback(
                                        pre_focus_ptr,
                                        crate::input::ax_actions::focus_element,
                                        |target| {
                                            crate::input::ax_actions::element_has_keyboard_focus_in_window(
                                                pid,
                                                Some(wid),
                                                target,
                                            )
                                        },
                                        |target| {
                                            if crate::input::ax_actions::element_supports_pointer_focus_fallback(
                                                pid,
                                                target,
                                                Some(wid),
                                            ) {
                                                super::type_text::click_element_center_for_focus_checked(
                                                    pid, wid, target, true,
                                                )?;
                                                Ok(true)
                                            } else {
                                                Ok(false)
                                            }
                                        },
                                        || {
                                verify_raw_key_target(pid, Some(wid), pre_focus_ptr, false)?;
                                late_cell_refusal(pid, Some(wid), printable, pre_focus_ptr.is_some())?;
                                // Upstream #7338: global HID keys reach the frontmost process.
                                crate::security_prompt::refuse_frontmost_keys(prompt)?;
                                super::key_delivery_guard::capture_post_focus(crate::input::key_hold::deliver(crate::input::key_hold::KeyRoute::BareGlobal(pid), &key, &m, duration, &control), pid, window_id, true, &focus_sample_in)
                            },
                                    )
                                },
                            )
                        });
                    }
                    // locked_input under a lock: the key alone, only while the
                    // gate still holds, with nothing read back.
                    if let Some(wid) = window_id.filter(|_| under_lock) {
                        if !crate::input::keyboard::press_key_while(pid, &key, &m, || {
                            super::locked_keys_may_send(pid, wid)
                        })? {
                            anyhow::bail!("{}", super::LOCKED_KEYS_STOPPED);
                        }
                        return Ok(false);
                    }
                    // background (default): auth-envelope post, no raise.
                    dispatch_with_ax_oracle(pid, window_id, pre_focus_ptr, || {
                        with_confirmed_key_focus_or_fallback(
                            pre_focus_ptr,
                            crate::input::ax_actions::focus_element,
                            |target| {
                                crate::input::ax_actions::element_has_keyboard_focus_in_window(
                                    pid, window_id, target,
                                )
                            },
                            |target| {
                                if let Some(wid) = window_id {
                                    if crate::input::ax_actions::element_supports_pointer_focus_fallback(
                                        pid,
                                        target,
                                        Some(wid),
                                    ) {
                                        super::type_text::click_element_center_for_focus_checked(
                                            pid, wid, target, false,
                                        )?;
                                        return Ok(true);
                                    }
                                }
                                Ok(false)
                            },
                            || {
                            if let (Some(wid), None) = (window_id, pre_focus_ptr) {
                                let cached = key_scope.as_ref().is_some_and(|scope| scope.used_belief());
                                let sample = latency::section(latency::Stage::KeyFinalSample, || super::final_window_sample_scoped(pid, wid, key_scope))?;
                                let mut final_conflict = None;
                                latency::section(latency::Stage::KeyConflict, || verify_final_key_sample_with(pid, wid, focused_key_route, cached, sample, |sample| { let conflict = match sample {
                                    Some(window) => crate::ax::exact_target::check_window_focus_conflict_with_sample(pid, wid, None, window),
                                    None => crate::ax::exact_target::check_window_focus_conflict(pid, wid, None),
                                }; final_conflict = Some(conflict); conflict }))?;
                                if let (Some(scope), Some(conflict)) = (key_scope.as_mut(), final_conflict) {
                                    scope.complete_belief(sample, conflict);
                                }
                            } else {
                                verify_raw_key_target(pid, window_id, pre_focus_ptr, focused_key_route)?;
                            }
                            late_cell_refusal(pid, window_id, printable, pre_focus_ptr.is_some())?;
                            let posted = super::key_delivery_guard::capture_post_focus(latency::section(latency::Stage::KeyPost, || latency::section(latency::Stage::KeyHold, || crate::input::key_hold::deliver(crate::input::key_hold::KeyRoute::Pid(pid), &key, &m, duration, &control))), pid, window_id, false, &focus_sample_in);
                            if posted.is_ok() {
                                let now = std::time::Instant::now();
                                *posted_in.lock().unwrap_or_else(|e| e.into_inner()) = Some(now);
                                if let Some(mut scope) = key_scope.take() {
                                    scope.note_key_post_at(now);
                                    let _ = scope.complete_ok();
                                }
                            }
                            posted
                        },
                        )
                    })
                })
                .await
            },
        ).await;

        let posted = *posted_at.lock().unwrap_or_else(|e| e.into_inner());
        let sheet_closed = match (&result, sheet_watch, posted) {
            (Ok(Ok(false)), Some(watch), Some(posted)) => {
                latency::spawn_action_blocking(move || {
                    watch.closed_after(posted).then(|| watch.sheet_window_id())
                })
                .await
                .ok()
                .flatten()
            }
            _ => None,
        };
        let changes = super::finish_window_observation(snapshot).await;

        let _result_span = latency::span(latency::Stage::ResultBuild);
        let delivery_outcome = match result {
            Ok(result) => map_delivery_outcome(result),
            Err(error) => {
                PressKeyDeliveryOutcome::Failed(anyhow::anyhow!("posting task failed: {error}"))
            }
        };

        let result = match delivery_outcome {
            PressKeyDeliveryOutcome::Unverifiable if sheet_closed.is_some() => sheet_closed_result(
                format!(
                    "✅ Pressed {display_key} on pid {pid}.{}",
                    changes.result_suffix()
                ),
                "key_events",
                sheet_closed.expect("checked above"),
                ActionTransport::MacosCgEventPid,
                Some(&changes),
            ),
            outcome @ (PressKeyDeliveryOutcome::Confirmed
            | PressKeyDeliveryOutcome::Unverifiable) => {
                let confirmed = matches!(outcome, PressKeyDeliveryOutcome::Confirmed);
                let label = if fg {
                    " (delivery_mode:foreground)"
                } else {
                    ""
                };
                let chromium_embedder = !fg
                    && !confirmed
                    && !under_lock
                    && tokio::task::spawn_blocking(move || {
                        super::type_text::is_chromium_embedder(pid)
                    })
                    .await
                    .unwrap_or(false);
                let mut structured = delivered_structured(confirmed, fg, chromium_embedder);
                changes.add_window_identity(&mut structured);
                let note = if under_lock {
                    structured["locked_input"] = true.into();
                    super::UNDER_LOCK_NOTE.to_owned()
                } else if chromium_embedder {
                    format!(" {}", super::CHROMIUM_BACKGROUND_KEY_NOTE)
                } else {
                    String::new()
                };
                ToolResult::text(format!(
                    "✅ Pressed {display_key} on pid {pid}{label}.{note}{}",
                    changes.result_suffix()
                ))
                .with_structured(structured)
                .with_action_record(action_record(
                    confirmed,
                    fg,
                    Some(&changes),
                    chromium_embedder,
                ))
            }
            PressKeyDeliveryOutcome::Failed(error) => delivery_failed(error),
        };
        let mut result = result;
        if let Some(structured) = result.structured_content.as_mut() {
            super::key_delivery_guard::add_focus_confirmation(
                structured,
                *focus_sample.lock().unwrap_or_else(|e| e.into_inner()),
            );
        }
        // Any refusal after a delivered focus action carries its receipt.
        super::not_editable::account_focus_receipt(result, px_receipt)
    }
}

/// Append to the result's first text block: the published summary is that
/// block, so a later block would not reach structured-only clients.
pub(super) fn append_to_summary(result: &mut ToolResult, extra: &str) {
    let extra = extra.trim();
    if extra.is_empty() {
        return;
    }
    for content in result.content.iter_mut() {
        if let cua_driver_core::protocol::Content::Text { text, .. } = content {
            text.push(' ');
            text.push_str(extra);
            return;
        }
    }
    result
        .content
        .push(cua_driver_core::protocol::Content::text(extra.to_owned()));
}

// ── Window-only native menu chord (key scope + own menu dispatch) ───────────

/// A task failure after which input may have gone out: unverifiable, with
/// its whole text structured (error results get no summary).
fn task_failure(message: String) -> ToolResult {
    ToolResult::error(message.clone()).with_structured(serde_json::json!({
        "effect": "unverifiable",
        "code": "ax_action_unverified",
        "message": message,
    }))
}

/// Run `work`, which owns the per-process mutation lease, in its own task.
/// Dropping the caller's future does not abort it (a `JoinHandle` drop
/// detaches), so the lease is released only after `work` finished: its
/// blocking menu press and its key hand-back never outlive the lease.
async fn run_detached<T, F>(work: F) -> Result<T, tokio::task::JoinError>
where
    T: Send + 'static,
    F: std::future::Future<Output = T> + Send + 'static,
{
    crate::input::worker_context::spawn_async(work).await
}

/// The target app is frontmost now. WindowServer's answer is used when it
/// has one: AppKit's frontmost app lags behind it for an app that was just
/// opened or activated.
fn app_is_frontmost(pid: i32, wid: u32) -> bool {
    super::invoke_menu::live_frontmost_pid(pid, wid) == Some(pid)
}

/// Whether `wid` is the app's confirmed menu context for a background Command
/// chord: confirmed `AXFocusedWindow`, confirmed `AXMainWindow` with no
/// competing key window, or the app's sole window when neither attribute is
/// reported while inactive/off-Space.
fn menu_bound_to(pid: i32, wid: u32) -> bool {
    menu_bound_to_with_sample(pid, wid, crate::ax::bindings::focused_window_id_of_pid(pid))
}

fn menu_bound_to_with_reads(
    wid: u32,
    focused: Option<u32>,
    main: Option<u32>,
    single_window: bool,
) -> bool {
    super::invoke_menu::menu_window_context_ok(wid, focused, main, single_window)
}

fn menu_bound_to_with_sample(pid: i32, wid: u32, sample: Option<u32>) -> bool {
    use crate::ax::bindings::{ax_get_window_id, copy_element_attr, AXUIElementCreateApplication};
    if sample == Some(wid) {
        return true;
    }
    if sample.is_some() {
        return false;
    }
    let main = unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return false;
        }
        let main = copy_element_attr(app, "AXMainWindow");
        CFRelease(app as _);
        main.and_then(|window| {
            let id = ax_get_window_id(window);
            CFRelease(window as _);
            id
        })
    };
    let single_window = main.is_none() && super::invoke_menu::is_single_app_window(pid, wid);
    menu_bound_to_with_reads(wid, sample, main, single_window)
}

/// The menu item at `path` (titles from the menu bar down), retained.
fn resolve_menu_item(pid: i32, path: &[String]) -> Option<crate::ax::snapshot::RetainedElement> {
    use crate::ax::bindings::{copy_children, copy_element_attr, AXUIElementCreateApplication};
    unsafe fn items_of(parent: AXUIElementRef) -> Vec<AXUIElementRef> {
        let mut out = Vec::new();
        for child in copy_children(parent) {
            if copy_string_attr(child, "AXRole").as_deref() == Some("AXMenu") {
                out.extend(copy_children(child));
                CFRelease(child as _);
            } else {
                out.push(child);
            }
        }
        out
    }
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        let bar = copy_element_attr(app, "AXMenuBar");
        CFRelease(app as _);
        let mut current = bar?;
        for title in path {
            let mut next = None;
            for item in items_of(current) {
                if next.is_none() && copy_string_attr(item, "AXTitle").as_deref() == Some(title) {
                    next = Some(item);
                } else {
                    CFRelease(item as _);
                }
            }
            CFRelease(current as _);
            current = next?;
        }
        let owned = crate::ax::snapshot::RetainedElement::retain(current as usize);
        CFRelease(current as _);
        Some(owned)
    }
}

/// A Save item (Command-S): it keeps invoke_menu's route, which verifies
/// the write on disk and has a scripting fallback.
fn menu_item_is_save(item: AXUIElementRef) -> bool {
    unsafe {
        copy_string_attr(item, "AXMenuItemCmdChar").is_some_and(|ch| ch.eq_ignore_ascii_case("s"))
            && crate::ax::bindings::copy_number_attr(item, "AXMenuItemCmdModifiers").unwrap_or(0.0)
                == 0.0
    }
}

pub(crate) const DISABLED_PRESS_WARNING: &str =
    "menu item read disabled before the press; effect unverified";
pub(crate) const DISABLED_KEYS_WARNING: &str = "menu item read disabled; keys sent; likely no-op";

/// What the chord route did, decided on its blocking thread.
enum ChordStep {
    /// The item was pressed (or may have been).
    Pressed {
        text: String,
        may_have_run: bool,
        disabled: bool,
        validation: crate::input::skylight::ValidationPost,
    },
    /// Nothing from the menu was sent.
    Refused {
        code: &'static str,
        text: String,
        /// What menu validation posted before the refusal, if anything.
        validation: crate::input::skylight::ValidationPost,
    },
    /// A Save item: continue on invoke_menu's route under the same scope.
    Save {
        scope: crate::input::skylight::WindowKeyScope,
        path: Vec<String>,
    },
    /// The item still reads disabled with the window held as key and after
    /// validation: the chord goes to that window as keys, once the keyboard
    /// gate passes (coordinator decision keys_under_scope).
    NeedsKeys {
        scope: crate::input::skylight::WindowKeyScope,
        validation: crate::input::skylight::ValidationPost,
        path: String,
        note: String,
    },
    /// The chord was posted as keys to the held key window.
    KeysPosted {
        text: String,
        validation: crate::input::skylight::ValidationPost,
    },
    KeysUncertain {
        text: String,
        validation: crate::input::skylight::ValidationPost,
    },
}

/// What a chord whose item does not read enabled after validation does:
/// only a confirmed disabled read sends the chord as keys; an unreadable
/// one is refused with no key or menu action.
#[derive(Debug, PartialEq, Eq)]
enum NotEnabledRoute {
    Keys,
    Unreadable,
    /// A fresh read shows it enabled after all: press it as an enabled item.
    NowEnabled,
}

fn not_enabled_route(last: Option<bool>) -> NotEnabledRoute {
    match last {
        Some(false) => NotEnabledRoute::Keys,
        Some(true) => NotEnabledRoute::NowEnabled,
        None => NotEnabledRoute::Unreadable,
    }
}

/// The step after the chord's key post, with the hand-back notes.
fn keys_posted_step(
    post: crate::input::keyboard::ChordPost,
    path: &str,
    wid: u32,
    validation: crate::input::skylight::ValidationPost,
    notes: &str,
) -> ChordStep {
    match post {
        crate::input::keyboard::ChordPost::Posted => ChordStep::KeysPosted {
            text: format!(
                "{path} reads disabled for window {wid}, so with the window \
                 held as the app's key window the chord was sent to it as keys. This is \
                 likely a no-op; check the window.{notes}"
            ),
            validation,
        },
        crate::input::keyboard::ChordPost::NotPosted(reason) => ChordStep::Refused {
            code: "background_unavailable",
            text: format!(
                "press_key: {path} reads disabled for this window and the chord could not be \
                 built ({reason}), so it was not sent as keys and no menu action was sent.{notes}"
            ),
            validation,
        },
        crate::input::keyboard::ChordPost::Uncertain(reason) => ChordStep::KeysUncertain {
            text: format!("{path}: key delivery or release was not confirmed ({reason}); keys may have been sent. Check the window.{notes}"),
            validation,
        },
    }
}

/// Post the chord to the held key window: only while it is still the app's
/// focused and main window, then hand key back.
/// Why the chord fallback did not post: the keyboard gate refused, or right
/// before the post the window stopped being the app's focused and main window.
#[derive(Debug, PartialEq, Eq)]
enum KeysHeld {
    GateRefused(String),
    NoLongerTargeted,
}

/// The chord fallback over its side effects (tests drive it with fakes):
/// post only when the gate passed and `still_targeted` holds right before,
/// and hand key back exactly once on every path. Returns the post (or why
/// none was made) and the hand-back's disclosure.
fn run_keys_under_scope<S>(
    scope: S,
    gate: Result<(), String>,
    still_targeted: impl FnOnce() -> bool,
    post: impl FnOnce() -> crate::input::keyboard::ChordPost,
    hand_back: impl FnOnce(S) -> String,
) -> (Result<crate::input::keyboard::ChordPost, KeysHeld>, String) {
    let outcome = match gate {
        Err(reason) => Err(KeysHeld::GateRefused(reason)),
        Ok(()) if !still_targeted() => Err(KeysHeld::NoLongerTargeted),
        Ok(()) => Ok(post()),
    };
    (outcome, hand_back(scope))
}

#[allow(clippy::too_many_arguments)]
fn keys_under_scope(
    pid: i32,
    wid: u32,
    scope: crate::input::skylight::WindowKeyScope,
    gate: Result<(), String>,
    validation: crate::input::skylight::ValidationPost,
    path: String,
    key: &str,
    modifiers: &[String],
    duration: Option<std::time::Duration>,
    control: &crate::input::key_hold::HoldControl,
) -> ChordStep {
    let mods: Vec<&str> = modifiers.iter().map(String::as_str).collect();
    let check_conflict = should_check_belief_conflict(scope.used_belief());
    let (outcome, hand_back_note) = run_keys_under_scope(
        scope,
        gate,
        || {
            let sample = crate::ax::bindings::focused_window_id_of_pid(pid);
            menu_bound_to_with_sample(pid, wid, sample)
                && (!check_conflict
                    || matches!(
                        crate::ax::exact_target::check_window_focus_conflict_with_sample(
                            pid, wid, None, sample
                        ),
                        crate::ax::exact_target::WindowFocusConflict::Clear
                    ))
        },
        || crate::input::key_hold::deliver_menu(pid, key, &mods, duration, control),
        |scope| {
            let entry = scope.entry();
            let hand_back = scope.finish();
            crate::input::skylight::scope_disclosure(entry, Some(hand_back))
        },
    );
    keys_step(outcome, &path, wid, validation, &hand_back_note)
}

/// The chord fallback's step from its outcome and notes.
fn keys_step(
    outcome: Result<crate::input::keyboard::ChordPost, KeysHeld>,
    path: &str,
    wid: u32,
    validation: crate::input::skylight::ValidationPost,
    hand_back_note: &str,
) -> ChordStep {
    let mut notes = vec![validation.disclosure(), hand_back_note.to_owned()];
    notes.retain(|note| !note.is_empty());
    let notes = if notes.is_empty() {
        String::new()
    } else {
        format!(" {}", notes.join(" "))
    };
    match outcome {
        Ok(post) => keys_posted_step(post, path, wid, validation, &notes),
        Err(KeysHeld::GateRefused(reason)) => ChordStep::Refused {
            code: "background_unavailable",
            text: format!(
                "press_key: {path}: {reason} The requested chord was not sent and no menu action was \
                 sent.{notes}"
            ),
            validation,
        },
        Err(KeysHeld::NoLongerTargeted) => ChordStep::Refused {
            code: "window_not_key",
            text: format!(
                "press_key: {path}: before the keys, the window stopped being the app's focused and \
                 main window. The requested chord was not sent and no menu action was sent.{notes}"
            ),
            validation,
        },
    }
}

fn chord_refusal(
    code: &'static str,
    reason: &str,
    scope: crate::input::skylight::WindowKeyScope,
    validation: crate::input::skylight::ValidationPost,
) -> ChordStep {
    let entry = scope.entry();
    let hand_back = scope.finish();
    let mut text = format!("press_key: {reason} No menu action was sent.");
    for extra in [
        validation.disclosure(),
        crate::input::skylight::scope_disclosure(entry, Some(hand_back)),
    ] {
        if !extra.is_empty() {
            text.push(' ');
            text.push_str(&extra);
        }
    }
    ChordStep::Refused {
        code,
        text,
        validation,
    }
}

/// A chord task that ended without a result, with what validation had
/// already posted kept apart from the requested chord.
fn chord_task_failure(
    message: String,
    validation: crate::input::skylight::ValidationPost,
    chord_may_have_been_sent: bool,
) -> ToolResult {
    let disclosure = validation.disclosure();
    let message = if disclosure.is_empty() {
        message
    } else {
        format!("{message} {disclosure}")
    };
    let mut result = task_failure(message);
    if let Some(serde_json::Value::Object(fields)) = result.structured_content.as_mut() {
        fields.insert(
            "validation_keys_sent".into(),
            serde_json::json!(validation.key_attempts > 0),
        );
        if validation.called {
            fields.insert("dispatch".into(), serde_json::json!("validation_posted"));
        }
        if chord_may_have_been_sent {
            fields.insert("chord_delivery".into(), serde_json::json!("possible"));
        } else {
            fields.insert("chord_sent".into(), serde_json::json!(false));
            fields.insert(
                "keys_sent".into(),
                serde_json::json!(validation.key_attempts > 0),
            );
        }
    }
    result
}

/// The text of a gate refusal, for the chord's own refusal receipt.
fn refusal_text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .find_map(|content| match content {
            cua_driver_core::protocol::Content::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "the keyboard gate refused the window.".to_owned())
}

fn scoped_menu_result(
    lookup: super::menu_equivalent::MenuLookup,
) -> Result<super::menu_equivalent::MenuMatch, &'static str> {
    match lookup {
        super::menu_equivalent::MenuLookup::Found(found) => Ok(found),
        super::menu_equivalent::MenuLookup::Absent => {
            Err("the app has no menu item for this key equivalent now.")
        }
        super::menu_equivalent::MenuLookup::Incomplete(_) => {
            Err("the app's menu could not be fully read. Retry, or use invoke_menu.")
        }
    }
}

fn scoped_lookup_or_refuse<S, T>(
    lookup: super::menu_equivalent::MenuLookup,
    scope: S,
    refuse: impl FnOnce(&'static str, S) -> T,
) -> Result<(super::menu_equivalent::MenuMatch, S), T> {
    match scoped_menu_result(lookup) {
        Ok(found) => Ok((found, scope)),
        Err(reason) => Err(refuse(reason, scope)),
    }
}

/// The chord's menu route on one blocking thread: hold the target window as
/// the app's key window, find and validate the item for that window, and
/// press it only while the window is still the app's focused and main
/// window.
fn chord_in_scope(pid: i32, wid: u32, combo: super::menu_equivalent::Combo) -> ChordStep {
    use crate::input::skylight::ValidationPost;
    let scope = match crate::input::skylight::enter_exact_window_key_inline(pid as libc::pid_t, wid)
    {
        Ok(scope) => scope,
        Err(reason) => {
            return ChordStep::Refused {
                code: "window_not_key",
                text: format!("press_key: {reason}. No menu action was sent."),
                validation: crate::input::skylight::ValidationPost::default(),
            }
        }
    };
    if !menu_bound_to(pid, wid) {
        return chord_refusal(
            "window_not_key",
            "the window is not the app's focused and main window, so its menu command could \
             apply to another window.",
            scope,
            ValidationPost::default(),
        );
    }
    let (found, scope) = match scoped_lookup_or_refuse(
        super::menu_equivalent::find(pid, &combo),
        scope,
        |reason, scope| {
            chord_refusal(
                "background_unavailable",
                reason,
                scope,
                ValidationPost::default(),
            )
        },
    ) {
        Ok(found) => found,
        Err(refusal) => return refusal,
    };
    let Some(item) = resolve_menu_item(pid, &found.path) else {
        return chord_refusal(
            "background_unavailable",
            "the menu item could not be resolved.",
            scope,
            ValidationPost::default(),
        );
    };
    let element = item.as_ptr() as AXUIElementRef;
    let mut env = LiveChordEnv {
        pid,
        wid,
        element,
        validation: ValidationPost::default(),
        action: None,
        disabled_note: None,
        evidence: None,
    };
    let decision = decide_chord(&mut env);
    let note = env.disabled_note.as_deref().unwrap_or("");
    match decision {
        ChordDecision::Save => ChordStep::Save {
            scope,
            path: found.path,
        },
        ChordDecision::Unbound => chord_refusal(
            "window_not_key",
            &format!("before the press, the window stopped being the app's focused and main window. {note}"),
            scope,
            env.validation,
        ),
        ChordDecision::NoAction => chord_refusal(
            "background_unavailable",
            &format!("the menu item has no advertised press action. {note}"),
            scope,
            env.validation,
        ),
        ChordDecision::Unreadable => chord_refusal(
            "background_unavailable",
            &format!("the menu item's enablement could not be read for this window. {note}"),
            scope,
            env.validation,
        ),
        ChordDecision::Keys(initial_error) => ChordStep::NeedsKeys {
            scope,
            validation: env.validation,
            path: found.path.join(" > "),
            note: format!("{} {}", initial_error.map(|err| format!("An earlier AX action returned error {err}; no menu action was sent.")).unwrap_or_default(), note).trim().to_owned(),
        },
        ChordDecision::Pressed { err, initial_error } => chord_press_outcome(
            scope,
            found.path.join(" > "),
            wid,
            env.action.expect("press has action"),
            err,
            env.validation,
            (initial_error, env.disabled_note),
        ),
        // The app never received the press: the step reports the refusal
        // after handing the window back, and nothing else is sent.
        ChordDecision::NotDelivered { err } => chord_press_outcome(
            scope,
            found.path.join(" > "),
            wid,
            env.action.expect("press has action"),
            err,
            env.validation,
            (None, env.disabled_note),
        ),
    }
}

trait ChordEnv {
    fn is_save(&mut self) -> bool;
    fn enabled(&mut self) -> Option<bool>;
    fn frontmost(&mut self) -> bool;
    fn bound(&mut self) -> bool;
    fn validate(&mut self) -> Option<bool>;
    fn prepare_press(&mut self, disabled: bool) -> bool;
    fn press(&mut self, disabled: bool) -> crate::ax::bindings::AXError;
}

#[derive(Debug, PartialEq, Eq)]
enum ChordDecision {
    Save,
    Unbound,
    NoAction,
    Unreadable,
    Keys(Option<crate::ax::bindings::AXError>),
    Pressed {
        err: crate::ax::bindings::AXError,
        initial_error: Option<crate::ax::bindings::AXError>,
    },
    /// A press the app never received (accessibility disabled): nothing was
    /// sent, so nothing follows it — no second press, no key chord.
    NotDelivered {
        err: crate::ax::bindings::AXError,
    },
}

fn decide_chord(env: &mut impl ChordEnv) -> ChordDecision {
    if env.is_save() {
        return ChordDecision::Save;
    }
    let initial = env.enabled();
    let frontmost = initial != Some(true) && env.frontmost();
    if initial.is_none() && frontmost {
        return ChordDecision::Unreadable;
    }
    let mut initial_error = None;
    let early = initial == Some(true) || frontmost;
    if early {
        if !env.prepare_press(initial == Some(false)) {
            return ChordDecision::NoAction;
        }
        if !env.bound() {
            return ChordDecision::Unbound;
        }
        let err = env.press(initial == Some(false));
        // One meaning per perform error (#277, #279). Only a fall-through
        // proves nothing was sent, so only it may press again or post keys;
        // an error that may have acted stops here, and a proved non-delivery
        // sends nothing else either.
        match super::click::perform_outcome(err) {
            cua_driver_core::mutation::WriteOutcome::FallThrough(_) => {}
            cua_driver_core::mutation::WriteOutcome::StopNotDelivered(_) => {
                return ChordDecision::NotDelivered { err }
            }
            _ => {
                return ChordDecision::Pressed {
                    err,
                    initial_error: None,
                }
            }
        }
        initial_error = Some(err);
    }
    if !early || env.enabled() != Some(true) {
        match not_enabled_route(env.validate()) {
            NotEnabledRoute::Keys => return ChordDecision::Keys(initial_error),
            NotEnabledRoute::Unreadable => return ChordDecision::Unreadable,
            NotEnabledRoute::NowEnabled => {}
        }
    }
    if !env.prepare_press(false) {
        return ChordDecision::NoAction;
    }
    if !env.bound() {
        return ChordDecision::Unbound;
    }
    let err = env.press(false);
    ChordDecision::Pressed { err, initial_error }
}

struct LiveChordEnv {
    pid: i32,
    wid: u32,
    element: AXUIElementRef,
    validation: crate::input::skylight::ValidationPost,
    action: Option<&'static str>,
    disabled_note: Option<String>,
    evidence: Option<PressEvidence>,
}

struct PressEvidence {
    is_close: bool,
    title: Option<String>,
    sheet: Option<bool>,
    windows: Option<std::collections::HashSet<u32>>,
}

/// Returns None when the target window or its children could not be read.
fn window_has_sheet(pid: i32, wid: u32) -> Option<bool> {
    use crate::ax::bindings::{
        ax_get_window_id, copy_ax_windows, copy_children_checked, AXUIElementCreateApplication,
        AXUIElementSetMessagingTimeout,
    };
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(150);
        AXUIElementSetMessagingTimeout(app, 0.05);
        let windows = copy_ax_windows(app);
        CFRelease(app as _);
        let mut result = None;
        for window in windows {
            AXUIElementSetMessagingTimeout(window, 0.05);
            if std::time::Instant::now() < deadline && ax_get_window_id(window) == Some(wid) {
                if let Some(children) = copy_children_checked(window) {
                    let mut found = false;
                    let mut unknown = false;
                    for child in children {
                        AXUIElementSetMessagingTimeout(child, 0.05);
                        match (std::time::Instant::now() < deadline)
                            .then(|| copy_string_attr(child, "AXRole"))
                            .flatten()
                        {
                            Some(role) if role == "AXSheet" => found = true,
                            Some(_) => {}
                            None => unknown = true,
                        }
                        CFRelease(child as _);
                    }
                    result = if found {
                        Some(true)
                    } else if unknown {
                        None
                    } else {
                        Some(false)
                    };
                }
            }
            CFRelease(window as _);
        }
        result
    }
}

impl LiveChordEnv {
    fn record_disabled(
        &mut self,
        evidence: PressEvidence,
        after_title: Option<String>,
        after_windows: Option<std::collections::HashSet<u32>>,
        after_sheet: Option<bool>,
        after_enabled: Option<bool>,
    ) {
        self.disabled_note = Some(disabled_observation(
            self.wid,
            (evidence.title, after_title),
            (
                evidence
                    .windows
                    .as_ref()
                    .map(|windows| windows.contains(&self.wid)),
                after_windows
                    .as_ref()
                    .map(|windows| windows.contains(&self.wid)),
            ),
            (evidence.sheet, after_sheet),
            after_enabled,
        ));
    }
}

impl ChordEnv for LiveChordEnv {
    fn is_save(&mut self) -> bool {
        menu_item_is_save(self.element)
    }
    fn enabled(&mut self) -> Option<bool> {
        unsafe { copy_bool_attr(self.element, "AXEnabled") }
    }
    fn frontmost(&mut self) -> bool {
        app_is_frontmost(self.pid, self.wid)
    }
    fn bound(&mut self) -> bool {
        menu_bound_to(self.pid, self.wid)
    }
    fn validate(&mut self) -> Option<bool> {
        self.validation =
            crate::input::skylight::prime_menu_validation(self.pid as libc::pid_t, self.wid);
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
        let mut last = self.enabled();
        while last != Some(true) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
            last = self.enabled();
        }
        last
    }
    fn prepare_press(&mut self, disabled: bool) -> bool {
        let actions = unsafe { crate::ax::bindings::copy_action_names(self.element) };
        let Some(action) = ["AXPress", "AXPick"]
            .into_iter()
            .find(|name| actions.iter().any(|candidate| candidate == name))
        else {
            return false;
        };
        self.action = Some(action);
        let is_close = disabled
            && unsafe {
                copy_string_attr(self.element, "AXMenuItemCmdChar")
                    .is_some_and(|ch| ch.eq_ignore_ascii_case("w"))
                    && crate::ax::bindings::copy_number_attr(self.element, "AXMenuItemCmdModifiers")
                        .unwrap_or(0.0)
                        == 0.0
            };
        self.evidence = Some(PressEvidence {
            is_close,
            title: disabled
                .then(|| unsafe { copy_string_attr(self.element, "AXTitle") })
                .flatten(),
            sheet: if is_close {
                window_has_sheet(self.pid, self.wid)
            } else {
                None
            },
            windows: if is_close {
                crate::ax::bindings::ax_window_ids_of_pid(self.pid)
            } else {
                None
            },
        });
        true
    }
    fn press(&mut self, disabled: bool) -> crate::ax::bindings::AXError {
        if !disabled {
            self.disabled_note = None;
        }
        let action = self.action.expect("prepared action");
        let err = unsafe { crate::ax::bindings::perform_action(self.element, action) };
        if disabled {
            let evidence = self.evidence.take().expect("prepared evidence");
            let after_enabled = self.enabled();
            let after_title = unsafe { copy_string_attr(self.element, "AXTitle") };
            let after_windows = if evidence.is_close {
                crate::ax::bindings::ax_window_ids_of_pid(self.pid)
            } else {
                None
            };
            let after_sheet = if evidence.is_close {
                window_has_sheet(self.pid, self.wid)
            } else {
                None
            };
            self.record_disabled(
                evidence,
                after_title,
                after_windows,
                after_sheet,
                after_enabled,
            );
        }
        err
    }
}

fn disabled_observation(
    wid: u32,
    titles: (Option<String>, Option<String>),
    windows: (Option<bool>, Option<bool>),
    sheets: (Option<bool>, Option<bool>),
    after_enabled: Option<bool>,
) -> String {
    let (before_title, after_title) = titles;
    let (before_window, after_window) = windows;
    let (before_sheet, after_sheet) = sheets;
    let mut observations = Vec::new();
    if let (Some(before), Some(after)) = (before_title, after_title) {
        if before != after {
            observations.push(format!(
                "The item title changed from ‘{before}’ to ‘{after}’."
            ));
        }
    }
    if before_window == Some(true) && after_window == Some(false) {
        observations.push(format!(
            "Window {wid} is no longer in the app's AX window list."
        ));
    }
    if before_sheet == Some(false) && after_sheet == Some(true) {
        observations.push("A sheet appeared on the target window.".to_owned());
    }
    let enabled = match after_enabled {
        Some(true) => "enabled",
        Some(false) => "disabled",
        None => "unreadable",
    };
    observations.push(format!(
        "The item read disabled before the press; afterwards enablement was {enabled}."
    ));
    observations.join(" ")
}

fn chord_press_outcome(
    scope: crate::input::skylight::WindowKeyScope,
    path: String,
    wid: u32,
    action: &str,
    err: crate::ax::bindings::AXError,
    validation: crate::input::skylight::ValidationPost,
    details: (Option<crate::ax::bindings::AXError>, Option<String>),
) -> ChordStep {
    let entry = scope.entry();
    let hand_back = scope.finish();
    let scope_note = crate::input::skylight::scope_disclosure(entry, Some(hand_back));
    chord_press_step(path, wid, action, err, validation, details, scope_note)
}

fn chord_press_step(
    path: String,
    wid: u32,
    action: &str,
    err: crate::ax::bindings::AXError,
    validation: crate::input::skylight::ValidationPost,
    details: (Option<crate::ax::bindings::AXError>, Option<String>),
    scope_note: String,
) -> ChordStep {
    let (initial_error, disabled_note) = details;
    let disabled = disabled_note.is_some();
    let mut notes = vec![
        initial_error
            .map(|err| {
                format!("An earlier {action} returned AX error {err}; no menu action was sent.")
            })
            .unwrap_or_default(),
        validation.disclosure(),
        disabled_note.clone().unwrap_or_default(),
        scope_note,
    ];
    notes.retain(|note| !note.is_empty());
    let notes = if notes.is_empty() {
        String::new()
    } else {
        format!(" {}", notes.join(" "))
    };
    if err == crate::ax::bindings::kAXErrorSuccess && disabled_note.is_some() {
        ChordStep::Pressed {
            text: format!(
                "Sent {action} to {path} for window {wid}; the requested chord was not sent as keys. Its effect is unverified.{notes}"
            ),
            may_have_run: false,
            disabled,
            validation,
        }
    } else if err == crate::ax::bindings::kAXErrorSuccess {
        ChordStep::Pressed {
            text: format!(
                "Pressed {path} through accessibility for window {wid}; the requested chord was \
                 not sent as keys. Its effect is not read back: check the window.{notes}"
            ),
            may_have_run: false,
            disabled,
            validation,
        }
    } else if super::click::perform_sent_nothing(err) {
        chord_refusal_after_hand_back(path, err, validation, notes)
    } else {
        ChordStep::Pressed {
            text: format!(
                "Sent {action} to {path} for window {wid}; the app returned AX error {err}, so \
                 the menu action may have run. Read the window before repeating it.{notes}"
            ),
            may_have_run: true,
            disabled,
            validation,
        }
    }
}

fn chord_refusal_after_hand_back(
    path: String,
    err: crate::ax::bindings::AXError,
    validation: crate::input::skylight::ValidationPost,
    notes: String,
) -> ChordStep {
    ChordStep::Refused {
        code: "background_unavailable",
        text: format!(
            "press_key: accessibility refused {path} (AX error {err}); no menu action was \
             sent.{notes}"
        ),
        validation,
    }
}

/// The tool result for a chord step other than Save.
fn chord_result(step: ChordStep) -> ToolResult {
    let warning = match &step {
        ChordStep::Pressed { disabled: true, .. } => Some(DISABLED_PRESS_WARNING),
        ChordStep::KeysPosted { .. } => Some(DISABLED_KEYS_WARNING),
        _ => None,
    };
    let mut result = match step {
        ChordStep::Pressed {
            text,
            may_have_run,
            validation,
            ..
        } => ToolResult::text(text)
            .with_structured(serde_json::json!({
                "path": "menu_ax",
                "verified": false,
                "effect": "unverifiable",
                // Only menu validation's Cmd+F20 can have been sent as keys.
                "keys_sent": validation.key_attempts > 0,
                "code": if may_have_run { Some("ax_action_unverified") } else { None },
            }))
            .with_action_record(
                ActionExecutionRecord::builder(
                    ActionEffect::Unverifiable,
                    ActionTransport::MacosAxAction,
                    RequestedDelivery::Background,
                )
                .actual_delivery(ActualDelivery::Background)
                .build()
                .expect("an unverifiable menu record is valid"),
            ),
        ChordStep::Refused {
            code,
            text,
            validation,
        } => {
            let mut structured = serde_json::json!({
                "code": code,
                "effect": "refused",
                "dispatched": false,
                "keys_sent": validation.key_attempts > 0,
                // Error results get no summary: the validation and key
                // focus disclosure travels in the structured message.
                "message": text.clone(),
            });
            if validation.called {
                structured["dispatch"] = serde_json::json!("validation_posted");
            }
            if code == "background_unavailable" {
                structured["escalation"] =
                    serde_json::json!({ "recommended": "foreground", "requires": ["window_id"] });
            }
            ToolResult::error(text).with_structured(structured)
        }
        ChordStep::Save { .. } => unreachable!("Save continues on invoke_menu's route"),
        ChordStep::NeedsKeys { .. } => unreachable!("keys go through the keyboard gate first"),
        ChordStep::KeysPosted { text, validation } => ToolResult::text(text)
            .with_structured(serde_json::json!({
                "path": "keys_under_scope",
                "verified": false,
                "effect": "suspected_noop",
                "keys_sent": true,
                "validation_keys_sent": validation.key_attempts > 0,
            }))
            .with_action_record(
                ActionExecutionRecord::builder(
                    ActionEffect::SuspectedNoop,
                    ActionTransport::MacosCgEventPid,
                    RequestedDelivery::Background,
                )
                .actual_delivery(ActualDelivery::Background)
                .build()
                .expect("a suspected no-op key record is valid"),
            ),
        ChordStep::KeysUncertain { text, validation } => ToolResult::error(text.clone())
            .with_structured(serde_json::json!({
                "path": "keys_under_scope", "effect": "unverifiable", "message": text,
                "keys_may_have_been_sent": true, "key_release": "released",
                "validation_keys_sent": validation.key_attempts > 0,
            })),
    };
    if let Some(warning) = warning {
        append_warning(&mut result, warning);
    }
    result
}

fn append_warning(result: &mut ToolResult, warning: &str) {
    if let Some(serde_json::Value::Object(fields)) = result.structured_content.as_mut() {
        let combined = match fields.get("warning").and_then(serde_json::Value::as_str) {
            Some(previous) if !previous.is_empty() => format!("{previous}; {warning}"),
            _ => warning.to_owned(),
        };
        fields.insert("warning".into(), serde_json::Value::String(combined));
    }
}

/// The window-only native chord: everything from the key scope to the
/// hand-back runs in a task that owns the lease.
pub(super) async fn native_menu_chord(
    lease: super::BackgroundMutationLease,
    wid: u32,
    combo: super::menu_equivalent::Combo,
    display_key: String,
    chord: (String, Vec<String>),
    duration: Option<std::time::Duration>,
) -> ToolResult {
    let pid = lease.pid();
    let control = Arc::new(crate::input::key_hold::HoldControl::default());
    let worker_control = control.clone();
    let outcome = super::key_delivery_guard::with_disconnect_control(
        control,
        run_detached(async move {
            let control = worker_control;
            let lease = lease;
            let step = match latency::spawn_action_blocking(move || chord_in_scope(pid, wid, combo))
                .await
            {
                Ok(step) => step,
                Err(error) => {
                    return task_failure(format!(
                    "press_key: the menu task failed ({error}); it may have run. Read the window \
                     before repeating it."
                ))
                }
            };
            match step {
                ChordStep::Save { scope, path } => {
                    let entry = scope.entry();
                    let result = super::invoke_menu::run_in_background_with_lease(
                        &lease,
                        wid,
                        path,
                        super::invoke_menu::MenuRequest::KeyEquivalent(display_key),
                        super::invoke_menu::KeyOwner::Caller,
                    )
                    .await;
                    let hand_back = latency::spawn_action_blocking(move || scope.finish())
                        .await
                        .unwrap_or(crate::input::skylight::HandBack::NotConfirmed);
                    let mut result = super::hotkey::menu_refusal_without_keys(result);
                    let disclosure =
                        crate::input::skylight::scope_disclosure(entry, Some(hand_back));
                    append_to_summary(&mut result, &disclosure);
                    if let Some(serde_json::Value::Object(fields)) =
                        result.structured_content.as_mut()
                    {
                        if !disclosure.is_empty() {
                            fields.insert("hand_back_note".into(), serde_json::json!(disclosure));
                        }
                    }
                    result
                }
                ChordStep::NeedsKeys {
                    scope,
                    validation,
                    path,
                    note,
                } => {
                    // Raw keys need the keyboard class's facts (a visible, not
                    // minimized window of a visible app), on the same lease.
                    let gate = lease
                        .gate_again(
                            wid,
                            None,
                            cua_driver_core::background_input::BackgroundAction::ExactWindowKeys,
                        )
                        .await
                        .map_err(|refusal| refusal_text(&refusal));
                    let gate_refused = gate.is_err();
                    let (key, modifiers) = chord;
                    let step = latency::spawn_action_blocking(move || {
                        let _lease = lease;
                        let mut step = keys_under_scope(
                            pid, wid, scope, gate, validation, path, &key, &modifiers, duration,
                            &control,
                        );
                        if !note.is_empty() {
                            match &mut step {
                                ChordStep::KeysPosted { text, .. }
                                | ChordStep::KeysUncertain { text, .. }
                                | ChordStep::Refused { text, .. } => {
                                    text.push(' ');
                                    text.push_str(&note);
                                }
                                _ => {}
                            }
                        }
                        step
                    })
                    .await;
                    match step {
                        Ok(step) => chord_result(step),
                        Err(error) if gate_refused => chord_task_failure(
                            format!(
                            "press_key: the key hand-back task failed ({error}); the requested \
                             chord and its menu action were not sent, and key focus inside the \
                             app may remain on the target window."
                        ),
                            validation,
                            false,
                        ),
                        Err(error) => chord_task_failure(
                            format!(
                            "press_key: the key task failed ({error}); the requested chord may \
                             have been sent. Read the window before repeating it."
                        ),
                            validation,
                            true,
                        ),
                    }
                }
                step => chord_result(step),
            }
        }),
    )
    .await;
    outcome.unwrap_or_else(|error| {
        task_failure(format!(
            "press_key: the menu task failed ({error}); it may have run. Read the window before \
             repeating it."
        ))
    })
}

#[cfg(test)]
pub(super) mod tests {
    struct FakeChord {
        save: bool,
        initial: Option<bool>,
        after: Option<bool>,
        front: bool,
        bound: bool,
        flip_after_first: bool,
        bound_reads: usize,
        error: crate::ax::bindings::AXError,
        presses: usize,
        validations: usize,
        reads: usize,
        disabled_presses: usize,
    }
    impl super::ChordEnv for FakeChord {
        fn is_save(&mut self) -> bool {
            self.save
        }
        fn enabled(&mut self) -> Option<bool> {
            self.reads += 1;
            if self.reads == 1 {
                self.initial
            } else {
                self.after
            }
        }
        fn frontmost(&mut self) -> bool {
            self.front
        }
        fn bound(&mut self) -> bool {
            self.bound_reads += 1;
            self.bound && !(self.flip_after_first && self.bound_reads > 1)
        }
        fn validate(&mut self) -> Option<bool> {
            self.validations += 1;
            self.after
        }
        fn prepare_press(&mut self, _: bool) -> bool {
            true
        }
        fn press(&mut self, disabled: bool) -> crate::ax::bindings::AXError {
            self.presses += 1;
            self.disabled_presses += usize::from(disabled);
            self.error
        }
    }

    pub(crate) fn frontmost_disabled_result() -> ToolResult {
        let mut env = FakeChord {
            save: false,
            initial: Some(false),
            after: Some(false),
            front: true,
            bound: true,
            flip_after_first: false,
            bound_reads: 0,
            error: crate::ax::bindings::kAXErrorSuccess,
            presses: 0,
            validations: 0,
            reads: 0,
            disabled_presses: 0,
        };
        let decision = super::decide_chord(&mut env);
        assert_eq!(
            (env.presses, env.disabled_presses, env.validations),
            (1, 1, 0)
        );
        let super::ChordDecision::Pressed { err, initial_error } = decision else {
            panic!("expected press");
        };
        super::chord_result(super::chord_press_step(
            "Edit > Undo".into(),
            42,
            "AXPress",
            err,
            crate::input::skylight::ValidationPost::default(),
            (initial_error, Some("disabled observation".into())),
            String::new(),
        ))
    }

    #[test]
    fn menu_chord_window_binding_relaxes_main_window_double_requirement() {
        // WindowKeyScope sets AXFocusedWindow without changing AXMainWindow:
        // matching focused window succeeds whether main matches, is absent, or
        // still names a sibling window.
        assert!(super::menu_bound_to_with_reads(7, Some(7), Some(7), false));
        assert!(super::menu_bound_to_with_reads(7, Some(7), None, false));
        assert!(super::menu_bound_to_with_reads(7, Some(7), Some(8), false));
        // Confirmed main window with no competing focused window succeeds.
        assert!(super::menu_bound_to_with_reads(7, None, Some(7), false));
        // Single-window inactive / off-Space app with neither attribute succeeds.
        assert!(super::menu_bound_to_with_reads(7, None, None, true));

        // Sibling key/main window or multi-window unknown context is refused.
        assert!(!super::menu_bound_to_with_reads(7, Some(8), Some(8), false));
        assert!(!super::menu_bound_to_with_reads(7, Some(8), Some(7), false));
        assert!(!super::menu_bound_to_with_reads(7, Some(8), None, true));
        assert!(!super::menu_bound_to_with_reads(7, None, Some(8), false));
        assert!(!super::menu_bound_to_with_reads(7, None, None, false));
    }

    #[test]
    fn warning_preserves_existing_warning() {
        let mut result =
            ToolResult::text("sent").with_structured(serde_json::json!({"warning": "earlier"}));
        super::append_warning(&mut result, super::DISABLED_PRESS_WARNING);
        assert_eq!(
            result.structured_content.unwrap()["warning"],
            "earlier; menu item read disabled before the press; effect unverified"
        );
    }

    #[test]
    fn disabled_ax_actions_warn_only_when_sent_or_uncertain() {
        for action in ["AXPress", "AXPick"] {
            for (error, warned) in [
                (crate::ax::bindings::kAXErrorSuccess, true),
                (crate::ax::bindings::kAXErrorCannotComplete, true),
                // #279: an error after a sent press may have acted.
                (crate::ax::bindings::kAXErrorInvalidUIElement, true),
                (crate::ax::bindings::kAXErrorIllegalArgument, true),
                // Nothing was sent, or it was proved not delivered.
                (crate::ax::bindings::kAXErrorActionUnsupported, false),
                (crate::ax::bindings::kAXErrorAPIDisabled, false),
            ] {
                let step = super::chord_press_step(
                    "Edit > Item".into(),
                    42,
                    action,
                    error,
                    crate::input::skylight::ValidationPost::default(),
                    (None, Some("disabled observation".into())),
                    String::new(),
                );
                let fields = super::chord_result(step).structured_content.unwrap();
                assert_eq!(
                    fields.get("warning").and_then(serde_json::Value::as_str),
                    warned.then_some(super::DISABLED_PRESS_WARNING)
                );
            }
        }
    }

    #[test]
    fn binding_flip_during_evidence_refuses_without_press() {
        struct Flip {
            bound: bool,
            presses: usize,
        }
        impl super::ChordEnv for Flip {
            fn is_save(&mut self) -> bool {
                false
            }
            fn enabled(&mut self) -> Option<bool> {
                Some(true)
            }
            fn frontmost(&mut self) -> bool {
                true
            }
            fn bound(&mut self) -> bool {
                self.bound
            }
            fn validate(&mut self) -> Option<bool> {
                Some(true)
            }
            fn prepare_press(&mut self, _: bool) -> bool {
                self.bound = false; // Evidence gathering changes the binding.
                true
            }
            fn press(&mut self, _: bool) -> crate::ax::bindings::AXError {
                self.presses += 1;
                crate::ax::bindings::kAXErrorSuccess
            }
        }
        let mut env = Flip {
            bound: true,
            presses: 0,
        };
        assert_eq!(super::decide_chord(&mut env), super::ChordDecision::Unbound);
        assert_eq!(env.presses, 0);
    }

    #[test]
    fn unreadable_frontmost_enablement_is_refused_without_press() {
        let mut env = FakeChord {
            save: false,
            initial: None,
            after: None,
            front: true,
            bound: true,
            flip_after_first: false,
            bound_reads: 0,
            error: crate::ax::bindings::kAXErrorSuccess,
            presses: 0,
            validations: 0,
            reads: 0,
            disabled_presses: 0,
        };
        assert_eq!(
            super::decide_chord(&mut env),
            super::ChordDecision::Unreadable
        );
        assert_eq!(env.presses, 0);
    }

    #[test]
    fn live_disabled_note_flows_into_unverified_chord_result() {
        let mut env = super::LiveChordEnv {
            pid: 1,
            wid: 42,
            element: std::ptr::null_mut(),
            validation: crate::input::skylight::ValidationPost::default(),
            action: Some("AXPress"),
            disabled_note: None,
            evidence: None,
        };
        env.record_disabled(
            super::PressEvidence {
                is_close: false,
                title: Some("Undo".into()),
                sheet: None,
                windows: None,
            },
            Some("Redo".into()),
            None,
            None,
            Some(false),
        );
        let step = super::chord_press_step(
            "Edit > Undo".into(),
            42,
            "AXPress",
            crate::ax::bindings::kAXErrorSuccess,
            env.validation,
            (None, env.disabled_note.take()),
            String::new(),
        );
        match &step {
            super::ChordStep::Pressed { text, .. } => {
                assert!(text.contains("item read disabled before the press"));
                assert!(text.contains("requested chord was not sent as keys"));
                assert!(!text.starts_with("Pressed"));
                assert!(!text.contains("Some("));
            }
            _ => panic!("expected unverified press"),
        }
        let fields = super::chord_result(step).structured_content.unwrap();
        assert_eq!(fields["effect"], "unverifiable");
        assert_eq!(
            fields["warning"],
            "menu item read disabled before the press; effect unverified"
        );
    }

    #[test]
    fn disabled_frontmost_success_reports_observation_without_confirming() {
        for changed in [false, true] {
            let mut env = FakeChord {
                save: false,
                initial: Some(false),
                after: Some(false),
                front: true,
                bound: true,
                flip_after_first: false,
                bound_reads: 0,
                error: crate::ax::bindings::kAXErrorSuccess,
                presses: 0,
                validations: 0,
                reads: 0,
                disabled_presses: 0,
            };
            assert!(matches!(
                super::decide_chord(&mut env),
                super::ChordDecision::Pressed { .. }
            ));
            assert_eq!(
                (env.presses, env.validations, env.disabled_presses),
                (1, 0, 1)
            );
            let note = super::disabled_observation(
                42,
                (
                    Some("Undo".into()),
                    Some(if changed { "Redo" } else { "Undo" }.into()),
                ),
                (None, None),
                (None, None),
                Some(false),
            );
            assert!(note.contains("item read disabled before the press"));
            assert_eq!(note.contains("title changed"), changed);
            let step = super::chord_press_step(
                "Edit > Undo".into(),
                42,
                "AXPress",
                crate::ax::bindings::kAXErrorSuccess,
                crate::input::skylight::ValidationPost::default(),
                (None, Some(note)),
                String::new(),
            );
            if let super::ChordStep::Pressed { text, .. } = &step {
                assert!(text.contains("item read disabled before the press"));
                assert_eq!(text.contains("title changed"), changed);
                assert!(!text.starts_with("Pressed"));
            } else {
                panic!("expected unverified action");
            }
            let result = super::chord_result(step);
            let fields = result.structured_content.expect("structured result");
            assert_eq!(fields["effect"], "unverifiable");
            assert_eq!(fields["code"], serde_json::Value::Null);
            assert_eq!(fields["keys_sent"], false);
        }
    }

    #[test]
    fn chord_rechecks_binding_after_a_proven_no_dispatch_error() {
        // ActionUnsupported proves nothing was sent (a fall-through), so the
        // route may press again, after re-reading the binding.
        let mut env = FakeChord {
            save: false,
            initial: Some(true),
            after: Some(true),
            front: false,
            bound: true,
            flip_after_first: true,
            bound_reads: 0,
            error: crate::ax::bindings::kAXErrorActionUnsupported,
            presses: 0,
            validations: 0,
            reads: 0,
            disabled_presses: 0,
        };
        assert_eq!(super::decide_chord(&mut env), super::ChordDecision::Unbound);
        assert_eq!((env.presses, env.validations, env.bound_reads), (1, 0, 2));
    }

    fn assert_chord_projection(
        decision: &super::ChordDecision,
        bound: bool,
        disabled: bool,
        label: &str,
    ) {
        use super::{ChordDecision, ChordStep};
        let validation = crate::input::skylight::ValidationPost::default();
        let keys = std::cell::Cell::new(0);
        let step = match *decision {
            ChordDecision::Save => return,
            ChordDecision::Pressed { err, initial_error } => super::chord_press_step(
                "Edit > Item".into(),
                42,
                "AXPress",
                err,
                validation,
                (
                    initial_error,
                    disabled.then(|| "disabled observation".to_owned()),
                ),
                String::new(),
            ),
            ChordDecision::NotDelivered { err } => super::chord_press_step(
                "Edit > Item".into(),
                42,
                "AXPress",
                err,
                validation,
                (None, disabled.then(|| "disabled observation".to_owned())),
                String::new(),
            ),
            ChordDecision::Keys(_) => {
                let (outcome, note) = super::run_keys_under_scope(
                    (),
                    Ok(()),
                    || bound,
                    || {
                        keys.set(keys.get() + 1);
                        crate::input::keyboard::ChordPost::Posted
                    },
                    |_| String::new(),
                );
                super::keys_step(outcome, "Edit > Item", 42, validation, &note)
            }
            ChordDecision::Unbound => ChordStep::Refused {
                code: "window_not_key",
                text: "unbound".into(),
                validation,
            },
            ChordDecision::NoAction | ChordDecision::Unreadable => ChordStep::Refused {
                code: "background_unavailable",
                text: "unavailable".into(),
                validation,
            },
        };
        let fields = super::chord_result(step)
            .structured_content
            .expect("structured result");
        let (effect, code, sent) = match *decision {
            ChordDecision::Pressed { err, .. } | ChordDecision::NotDelivered { err }
                if super::super::click::perform_sent_nothing(err) =>
            {
                ("refused", Some("background_unavailable"), false)
            }
            ChordDecision::Pressed { err, .. } if err == crate::ax::bindings::kAXErrorSuccess => {
                ("unverifiable", None, false)
            }
            ChordDecision::Pressed { .. } => ("unverifiable", Some("ax_action_unverified"), false),
            ChordDecision::NotDelivered { .. } => unreachable!("a non-delivery sent nothing"),
            ChordDecision::Keys(_) if bound => ("suspected_noop", None, true),
            ChordDecision::Keys(_) | ChordDecision::Unbound => {
                ("refused", Some("window_not_key"), false)
            }
            ChordDecision::NoAction | ChordDecision::Unreadable => {
                ("refused", Some("background_unavailable"), false)
            }
            ChordDecision::Save => unreachable!(),
        };
        let warning = match (effect, disabled) {
            ("unverifiable", true) => Some(super::DISABLED_PRESS_WARNING),
            ("suspected_noop", _) => Some(super::DISABLED_KEYS_WARNING),
            _ => None,
        };
        assert_eq!(
            fields.get("warning").and_then(serde_json::Value::as_str),
            warning,
            "{label}"
        );
        assert_eq!(fields["effect"], effect, "{label}");
        assert_eq!(
            fields.get("code").and_then(serde_json::Value::as_str),
            code,
            "{label}"
        );
        assert_eq!(fields["keys_sent"], sent, "{label}");
        assert_eq!(keys.get(), usize::from(sent), "{label}");
    }

    #[test]
    fn chord_decisions_cover_ax_results_enabled_save_front_and_binding() {
        use super::ChordDecision as D;
        use crate::ax::bindings::{
            kAXErrorAPIDisabled as disabled_api, kAXErrorActionUnsupported as unsupported,
            kAXErrorCannotComplete as ambiguous, kAXErrorIllegalArgument as illegal,
            kAXErrorInvalidUIElement as invalid, kAXErrorSuccess as ok,
        };
        let cases = [
            (
                true,
                Some(false),
                Some(false),
                false,
                true,
                ok,
                D::Save,
                0,
                0,
            ),
            (false, None, None, true, true, ok, D::Unreadable, 0, 0),
            (
                false,
                None,
                Some(true),
                false,
                true,
                ok,
                D::Pressed {
                    err: ok,
                    initial_error: None,
                },
                1,
                1,
            ),
            (
                false,
                Some(true),
                Some(true),
                false,
                true,
                ok,
                D::Pressed {
                    err: ok,
                    initial_error: None,
                },
                1,
                0,
            ),
            (
                false,
                Some(false),
                Some(false),
                true,
                true,
                ok,
                D::Pressed {
                    err: ok,
                    initial_error: None,
                },
                1,
                0,
            ),
            (
                false,
                Some(false),
                Some(false),
                false,
                true,
                ok,
                D::Keys(None),
                0,
                1,
            ),
            (
                false,
                Some(false),
                None,
                false,
                true,
                ok,
                D::Unreadable,
                0,
                1,
            ),
            (
                false,
                Some(false),
                Some(true),
                false,
                true,
                ok,
                D::Pressed {
                    err: ok,
                    initial_error: None,
                },
                1,
                1,
            ),
            (
                false,
                Some(true),
                Some(true),
                true,
                false,
                ok,
                D::Unbound,
                0,
                0,
            ),
            (
                false,
                Some(false),
                Some(true),
                false,
                false,
                ok,
                D::Unbound,
                0,
                1,
            ),
            (
                false,
                Some(true),
                Some(true),
                true,
                true,
                ambiguous,
                D::Pressed {
                    err: ambiguous,
                    initial_error: None,
                },
                1,
                0,
            ),
            // #279: only a fall-through proves nothing was sent, so only it
            // validates and posts keys, or presses again.
            (
                false,
                Some(true),
                Some(false),
                true,
                true,
                unsupported,
                D::Keys(Some(unsupported)),
                1,
                1,
            ),
            (
                false,
                Some(true),
                Some(true),
                true,
                true,
                unsupported,
                D::Pressed {
                    err: unsupported,
                    initial_error: Some(unsupported),
                },
                2,
                0,
            ),
            // An error after a sent press may have acted: one press, no
            // validation, no keys, no second press, whatever enablement reads.
            (
                false,
                Some(true),
                Some(false),
                true,
                true,
                invalid,
                D::Pressed {
                    err: invalid,
                    initial_error: None,
                },
                1,
                0,
            ),
            (
                false,
                Some(true),
                Some(true),
                true,
                true,
                illegal,
                D::Pressed {
                    err: illegal,
                    initial_error: None,
                },
                1,
                0,
            ),
            // A press the app never received stops the chord: nothing else
            // is sent.
            (
                false,
                Some(true),
                Some(false),
                true,
                true,
                disabled_api,
                D::NotDelivered { err: disabled_api },
                1,
                0,
            ),
        ];
        for (save, initial, after, front, bound, error, expected, presses, validations) in cases {
            let mut env = FakeChord {
                save,
                initial,
                after,
                front,
                bound,
                flip_after_first: false,
                bound_reads: 0,
                error,
                presses: 0,
                validations: 0,
                reads: 0,
                disabled_presses: 0,
            };
            let decision = super::decide_chord(&mut env);
            assert_eq!(decision, expected);
            assert_eq!((env.presses, env.validations), (presses, validations));
            assert_chord_projection(
                &decision,
                bound,
                env.disabled_presses > 0 && env.presses == 1,
                "explicit case",
            );
        }
    }
    use super::*;

    #[test]
    fn uncertain_menu_chord_reports_key_up_completed() {
        let result = chord_result(ChordStep::KeysUncertain {
            text: "cancelled after posting".into(),
            validation: crate::input::skylight::ValidationPost::default(),
        });
        assert_eq!(
            result.structured_content.unwrap()["key_release"],
            "released"
        );
    }

    #[test]
    fn new_conflict_checks_only_apply_to_belief_scopes() {
        assert!(
            !should_check_belief_conflict(false),
            "normal hotkey and menu scopes keep existing behaviour"
        );
        assert!(
            should_check_belief_conflict(true),
            "belief scopes must retain the conflict guard"
        );
    }

    #[test]
    fn final_sample_is_reused_without_required_match() {
        let samples = std::cell::Cell::new(0);
        verify_final_key_sample_with(123, 700, false, false, Some(700), |sample| {
            assert_eq!(sample, Some(Some(700)));
            samples.set(samples.get() + 1);
            crate::ax::exact_target::WindowFocusConflict::Clear
        })
        .unwrap();
        assert_eq!(samples.get(), 1);
    }

    #[test]
    fn focused_route_mismatch_precedes_sibling_conflict() {
        let error = verify_final_key_sample_with(123, 700, true, false, Some(888), |_| {
            crate::ax::exact_target::WindowFocusConflict::SiblingWindowFocused {
                target_window_id: 700,
                sibling_window_id: 888,
            }
        })
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "window 700 is not the application's positively confirmed key window; no key was sent"
        );
        let receipt = delivery_failed(error);
        assert_eq!(
            receipt.structured_content.unwrap()["code"],
            "delivery_failed"
        );
    }

    #[test]
    fn uncached_unfocused_route_preserves_typed_sibling_refusal() {
        let result = verify_final_key_sample_with(123, 700, false, false, Some(888), |_| {
            crate::ax::exact_target::WindowFocusConflict::SiblingWindowFocused {
                target_window_id: 700,
                sibling_window_id: 888,
            }
        })
        .unwrap_err();
        assert!(result.is::<WindowFocusConflictError>(), "{result}");
        let receipt = delivery_failed(result);
        assert_eq!(
            receipt.structured_content.unwrap()["code"],
            cua_driver_core::background_input::refusal_codes::SAME_PID_KEYBOARD_AMBIGUITY
        );
    }

    #[test]
    fn duration_schema_accepts_only_bounded_integer_holds() {
        let duration = &def().input_schema["properties"]["duration_ms"];
        assert_eq!(duration["type"], "integer");
        assert_eq!(duration["minimum"], 0);
        assert_eq!(duration["maximum"], 30_000);
    }

    #[test]
    fn final_window_match_still_refuses_a_focused_sibling_element() {
        use crate::ax::exact_target::decide_window_focus_conflict;
        let reads = std::cell::Cell::new(0);
        let result = verify_untargeted_key_with(
            123,
            700,
            true,
            || {
                reads.set(reads.get() + 1);
                Some(700)
            },
            |sample| {
                if sample.is_none() {
                    reads.set(reads.get() + 1);
                }
                decide_window_focus_conflict(700, None, false, Some(888), sample.flatten(), false)
            },
        );
        assert!(
            result.is_err(),
            "a matching window does not excuse a sibling focused element"
        );
        assert_eq!(reads.get(), 1);
    }

    #[test]
    fn final_window_mismatch_refuses_before_any_key_post() {
        let posts = std::cell::Cell::new(0);
        let conflict_reads = std::cell::Cell::new(0);
        let result = verify_untargeted_key_with(
            123,
            700,
            true,
            || Some(888),
            |_| {
                conflict_reads.set(conflict_reads.get() + 1);
                crate::ax::exact_target::WindowFocusConflict::Clear
            },
        )
        .map(|()| posts.set(posts.get() + 1));
        assert!(result.is_err());
        assert_eq!(posts.get(), 0);
        assert_eq!(conflict_reads.get(), 0);
    }

    #[tokio::test]
    async fn invalid_duration_is_refused_before_target_resolution() {
        let tool = PressKeyTool::new(std::sync::Arc::new(ToolState::new(false, false, None)));
        let mut receipts = Vec::new();
        for duration in [
            serde_json::json!(-1),
            serde_json::json!(30001),
            serde_json::json!(1.5),
        ] {
            let result = tool
                .invoke(serde_json::json!({
                    "key": "a", "element_token": "s7fffffff:0", "duration_ms": duration
                }))
                .await;
            let structured = result.structured_content.expect("structured refusal");
            receipts.push(structured);
        }
        assert!(
            receipts.iter().all(|r| r["code"] == "invalid_arguments"
                && r["effect"] == "refused"
                && r["dispatched"] == false),
            "{receipts:?}"
        );
    }

    #[tokio::test]
    async fn valid_duration_bounds_reach_target_resolution_without_dispatch() {
        let tool = PressKeyTool::new(std::sync::Arc::new(ToolState::new(false, false, None)));
        for duration in [0, 30_000] {
            let result = tool
                .invoke(serde_json::json!({
                    "key": "a", "element_token": "s7fffffff:0", "duration_ms": duration
                }))
                .await;
            let structured = result.structured_content.expect("structured refusal");
            assert_eq!(
                structured["refusal"]["code"], "stale_element_token",
                "{duration}: {structured}"
            );
        }
    }

    /// A key is posted once and returns: no read before it, no wait after it
    /// (the old oracle slept 60 ms to read the focused element back), and the
    /// result is unverifiable.
    #[test]
    fn a_key_is_posted_once_without_a_read_back_wait() {
        let posts = std::cell::Cell::new(0);
        let started = std::time::Instant::now();
        let confirmed = dispatch_with_ax_oracle(1, Some(2), Some(3), || {
            posts.set(posts.get() + 1);
            Ok(())
        })
        .expect("posted");
        assert!(!confirmed, "nothing is read back, so nothing is confirmed");
        assert_eq!(posts.get(), 1);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(30),
            "returned after {:?}",
            started.elapsed()
        );
        let failed = dispatch_with_ax_oracle(1, None, None, || anyhow::bail!("not posted"));
        assert!(failed.is_err());
    }

    /// Coordinator decision keys_under_scope: only a confirmed disabled read
    /// sends the chord as keys; an unreadable one sends nothing.
    #[test]
    fn only_a_confirmed_disabled_item_sends_the_chord_as_keys() {
        assert_eq!(not_enabled_route(Some(false)), NotEnabledRoute::Keys);
        assert_eq!(not_enabled_route(None), NotEnabledRoute::Unreadable);
        assert_eq!(not_enabled_route(Some(true)), NotEnabledRoute::NowEnabled);
    }

    #[test]
    fn a_disabled_chord_sent_as_keys_is_a_suspected_noop() {
        let validation = crate::input::skylight::ValidationPost {
            records: 2,
            keys: 2,
            key_attempts: 2,
            uncertain: false,
            called: true,
        };
        let step = keys_posted_step(
            crate::input::keyboard::ChordPost::Posted,
            "Edit > Clear to Start",
            7,
            validation,
            " Key focus went back to the app's previous window.",
        );
        let result = chord_result(step);
        assert_ne!(result.is_error, Some(true));
        let structured = result.structured_content.clone().expect("structured");
        assert_eq!(structured["effect"], "suspected_noop");
        assert_eq!(
            structured["warning"],
            "menu item read disabled; keys sent; likely no-op"
        );
        assert_eq!(structured["keys_sent"], true);
        let message = result
            .content
            .iter()
            .map(|v| format!("{v:?}"))
            .collect::<String>();
        assert!(message.contains("likely a no-op"), "{message}");
        assert_eq!(structured["path"], "keys_under_scope");
        let record = result.action_record.expect("record");
        assert!(matches!(record.effect, ActionEffect::SuspectedNoop));
    }

    /// The chord fallback posts only when the keyboard gate passed and the
    /// window and front app still hold right before; key is handed back
    /// exactly once on every path.
    #[test]
    fn the_chord_fallback_posts_only_through_the_gate_and_always_hands_back_once() {
        use crate::input::keyboard::ChordPost;
        let run = |gate: Result<(), String>, targeted: bool| {
            let posts = std::cell::Cell::new(0);
            let hand_backs = std::cell::Cell::new(0);
            let (outcome, note) = run_keys_under_scope(
                "scope",
                gate,
                || targeted,
                || {
                    posts.set(posts.get() + 1);
                    ChordPost::Posted
                },
                |scope| {
                    assert_eq!(scope, "scope");
                    hand_backs.set(hand_backs.get() + 1);
                    "Key focus went back to the app's previous window.".to_owned()
                },
            );
            assert_eq!(hand_backs.get(), 1);
            assert!(!note.is_empty());
            (outcome, posts.get())
        };
        // Hidden, minimized or unknown visibility: the gate refuses.
        let (outcome, posts) = run(Err("window 7 is minimized.".into()), true);
        assert_eq!(posts, 0);
        assert_eq!(
            outcome,
            Err(KeysHeld::GateRefused("window 7 is minimized.".into()))
        );
        // Binding lost.
        let (outcome, posts) = run(Ok(()), false);
        assert_eq!(posts, 0);
        assert_eq!(outcome, Err(KeysHeld::NoLongerTargeted));
        let (outcome, posts) = run(Ok(()), true);
        assert_eq!(posts, 1);
        assert_eq!(outcome, Ok(ChordPost::Posted));

        for (outcome, code) in [
            (
                Err(KeysHeld::GateRefused("hidden.".into())),
                "background_unavailable",
            ),
            (Err(KeysHeld::NoLongerTargeted), "window_not_key"),
        ] {
            let result = chord_result(keys_step(
                outcome,
                "Edit > Clear to Start",
                7,
                crate::input::skylight::ValidationPost::default(),
                "Key focus went back.",
            ));
            let structured = result.structured_content.expect("structured");
            assert_eq!(structured["code"], code);
            assert_eq!(structured["keys_sent"], false);
            assert!(structured["message"]
                .as_str()
                .unwrap()
                .contains("requested chord was not sent"));
        }
    }

    #[test]
    fn a_failed_chord_task_keeps_the_validation_keys_apart_from_the_chord() {
        let validation = crate::input::skylight::ValidationPost {
            records: 2,
            keys: 2,
            key_attempts: 2,
            uncertain: false,
            called: true,
        };
        let not_sent = chord_task_failure("hand-back failed.".into(), validation, false);
        let structured = not_sent.structured_content.clone().expect("structured");
        assert_eq!(structured["chord_sent"], false);
        assert_eq!(structured["keys_sent"], true);
        assert_eq!(structured["validation_keys_sent"], true);
        assert_eq!(structured["dispatch"], "validation_posted");
        assert!(structured["message"].as_str().unwrap().contains("Cmd+F20"));

        let maybe = chord_task_failure("key task failed.".into(), validation, true);
        let structured = maybe.structured_content.expect("structured");
        assert_eq!(structured["chord_delivery"], "possible");
        assert_eq!(structured["effect"], "unverifiable");
        assert!(structured.get("warning").is_none());
        assert!(structured.get("chord_sent").is_none());
    }

    #[test]
    fn a_chord_that_could_not_be_built_is_refused_with_only_validation_keys() {
        let step = keys_posted_step(
            crate::input::keyboard::ChordPost::NotPosted("unknown key".into()),
            "File > Close",
            7,
            crate::input::skylight::ValidationPost::default(),
            "",
        );
        let result = chord_result(step);
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["keys_sent"], false);
        assert!(structured["message"]
            .as_str()
            .unwrap()
            .contains("not sent as keys and no menu action was sent"));
    }
    #[test]
    fn semantic_actions_require_unmodified_return_or_escape_and_live_advertising() {
        let confirm = vec!["AXConfirm".to_owned()];
        let cancel = vec!["AXCancel".to_owned()];
        assert_eq!(
            advertised_semantic_action("return", &[], &confirm),
            Some("AXConfirm")
        );
        assert_eq!(
            advertised_semantic_action("enter", &[], &confirm),
            Some("AXConfirm")
        );
        assert_eq!(
            advertised_semantic_action("escape", &[], &cancel),
            Some("AXCancel")
        );
        assert_eq!(advertised_semantic_action("return", &[], &cancel), None);
        assert_eq!(advertised_semantic_action("escape", &[], &confirm), None);
        assert_eq!(
            advertised_semantic_action("return", &["command".to_owned()], &confirm),
            None
        );
        assert_eq!(advertised_semantic_action("a", &[], &confirm), None);
    }

    #[test]
    fn printable_guard_eligibility_covers_names_and_chords() {
        let shift = |m: &[&str]| m.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // A plain character and a Shift chord are printable.
        assert!(printable_request("x", &[]));
        assert!(printable_request("x", &shift(&["shift"])));
        assert!(printable_request(" ", &[]), "space is printable");
        assert!(
            printable_request("8", &shift(&["shift"])),
            "asterisk resolves to shift+8"
        );
        // Named non-printable keys and other combos are not guarded.
        assert!(!printable_request("\n", &[]), "return is not printable");
        assert!(!printable_request("x", &shift(&["cmd"])));
        assert!(!printable_request("return", &[]));
        // The resolved shape of real requests.
        let (key, mods) = crate::input::keyboard::resolve_key_press("shift+x", &[]).unwrap();
        assert!(printable_request(&key, &mods));
        let (key, mods) = crate::input::keyboard::resolve_key_press("space", &[]).unwrap();
        assert!(printable_request(&key, &mods));
        let (key, mods) = crate::input::keyboard::resolve_key_press("asterisk", &[]).unwrap();
        assert!(printable_request(&key, &mods));
        let (key, mods) = crate::input::keyboard::resolve_key_press("return", &[]).unwrap();
        assert!(!printable_request(&key, &mods));
        let (key, mods) = crate::input::keyboard::resolve_key_press("escape", &[]).unwrap();
        assert!(!printable_request(&key, &mods));
    }

    #[test]
    fn the_summary_names_the_chord_that_was_sent() {
        let shown = |key: &str, modifiers: &[&str]| {
            let modifiers: Vec<String> = modifiers.iter().map(|m| (*m).to_owned()).collect();
            let (key_raw, key, modifiers) =
                requested_key(&serde_json::json!({ "key": key, "modifiers": modifiers }))
                    .expect("a pressable key");
            pressed_key_display(&key_raw, &key, &modifiers)
        };
        assert_eq!(shown("*", &[]), "shift+8 (*)");
        // GOAT's proxy resolves `*` before the driver sees it.
        assert_eq!(shown("8", &["shift"]), "shift+8");
        assert_eq!(shown("return", &[]), "return");
        assert_eq!(shown("a", &["cmd"]), "cmd+a");
    }

    #[tokio::test]
    async fn an_unknown_key_is_refused_before_the_target_is_resolved() {
        let tool = PressKeyTool::new(std::sync::Arc::new(ToolState::new(false, false, None)));
        for args in [
            serde_json::json!({"key": "notakey", "element_token": "s7fffffff:0"}),
            serde_json::json!({"key": "notakey"}),
        ] {
            let result = tool.invoke(args.clone()).await;
            let structured = result.structured_content.expect("structured refusal");
            assert_eq!(
                structured["code"], "invalid_arguments",
                "{args}: {structured}"
            );
            assert!(
                structured["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("notakey")),
                "{args}: {structured}"
            );
        }
    }

    #[test]
    fn the_oracle_returns_unverified_after_one_dispatch() {
        let sends = std::cell::Cell::new(0);
        let confirmed = dispatch_with_ax_oracle(1, Some(2), Some(3), || {
            sends.set(sends.get() + 1);
            Ok(())
        })
        .unwrap();
        assert!(!confirmed);
        assert_eq!(sends.get(), 1);
    }

    #[test]
    fn the_oracle_propagates_a_dispatch_failure_without_retry() {
        let sends = std::cell::Cell::new(0);
        let result = dispatch_with_ax_oracle(1, Some(2), Some(3), || {
            sends.set(sends.get() + 1);
            anyhow::bail!("not delivered")
        });
        assert!(result.is_err());
        assert_eq!(sends.get(), 1);
    }

    #[test]
    fn locked_input_is_an_advertised_boolean() {
        assert_eq!(
            def().input_schema["properties"]["locked_input"]["type"],
            "boolean"
        );
    }

    #[test]
    fn targeted_key_requires_focus_readback_before_dispatch() {
        use std::cell::RefCell;
        let events = RefCell::new(Vec::new());
        let result = with_confirmed_key_focus(
            Some(42),
            |target| {
                events.borrow_mut().push(("focus", target));
                Ok(())
            },
            |target| {
                events.borrow_mut().push(("verify", target));
                false
            },
            || {
                events.borrow_mut().push(("dispatch", 0));
                Ok(())
            },
        );
        let failure = delivery_failed(result.unwrap_err());
        assert_eq!(
            failure.structured_content.as_ref().unwrap()["code"],
            "target_focus_unconfirmed"
        );
        assert_eq!(
            failure.structured_content.as_ref().unwrap()["effect"],
            "unverifiable"
        );
        let events = events.borrow();
        assert!(events.len() >= 4);
        assert_eq!(events[0], ("focus", 42));
        assert!(events[1..].iter().all(|event| *event == ("verify", 42)));
    }

    #[test]
    fn targeted_key_retries_focus_before_dispatch() {
        use std::cell::RefCell;
        let events = RefCell::new(Vec::new());
        let mut checks = 0;
        crate::input::ax_actions::with_confirmed_key_focus(
            Some(42),
            |target| {
                events.borrow_mut().push(("focus", target));
                Ok(())
            },
            |target| {
                events.borrow_mut().push(("verify", target));
                checks += 1;
                checks == 2
            },
            || {
                events.borrow_mut().push(("dispatch", 0));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            *events.borrow(),
            vec![
                ("focus", 42),
                ("verify", 42),
                ("focus", 42),
                ("verify", 42),
                ("dispatch", 0)
            ]
        );
    }

    #[test]
    fn confirmed_target_dispatches_once_and_window_keys_do_not_focus() {
        use std::cell::Cell;
        let sent = Cell::new(0);
        for target in [Some(42), None] {
            crate::input::ax_actions::with_confirmed_key_focus(
                target,
                |_| Ok(()),
                |_| true,
                || {
                    sent.set(sent.get() + 1);
                    Ok(())
                },
            )
            .unwrap();
        }
        assert_eq!(sent.get(), 2);
        let failed = crate::input::ax_actions::with_confirmed_key_focus(
            Some(42),
            |_| anyhow::bail!("focus unavailable"),
            |_| panic!("must not confirm failed focus"),
            || -> anyhow::Result<()> { panic!("must not dispatch") },
        );
        assert_eq!(failed.unwrap_err().to_string(), "focus unavailable");
        crate::input::ax_actions::with_confirmed_key_focus(
            None,
            |_| panic!("window key has no element"),
            |_| panic!("window key has no element"),
            || Ok(()),
        )
        .unwrap();
    }

    #[test]
    fn delivery_outcome_mapper_distinguishes_confirmed_unverifiable_and_failed() {
        assert!(matches!(
            map_delivery_outcome(Ok(true)),
            PressKeyDeliveryOutcome::Confirmed
        ));
        assert!(matches!(
            map_delivery_outcome(Ok(false)),
            PressKeyDeliveryOutcome::Unverifiable
        ));
        let failed = map_delivery_outcome(Err(anyhow::anyhow!("post rejected")));
        assert!(matches!(failed, PressKeyDeliveryOutcome::Failed(_)));
    }

    #[test]
    fn accepted_without_oracle_has_no_escalation_but_ax_change_confirms() {
        let unverifiable = action_record(false, false, None, false)
            .public_result()
            .unwrap();
        assert_eq!(
            unverifiable.effect,
            cua_driver_contract::ActionEffect::Unverifiable
        );
        assert_eq!(
            unverifiable.delivery.unwrap().mode,
            cua_driver_contract::ActionDeliveryMode::Background
        );
        assert!(unverifiable.escalation.is_none());

        let confirmed = action_record(true, false, None, false)
            .public_result()
            .unwrap();
        assert_eq!(
            confirmed.effect,
            cua_driver_contract::ActionEffect::Confirmed
        );
        assert_eq!(confirmed.evidence.unwrap().len(), 1);
        assert!(confirmed.escalation.is_none());
    }

    struct OpenedWindowResultProbe {
        result: std::sync::Mutex<Option<ToolResult>>,
    }

    #[async_trait::async_trait]
    impl Tool for OpenedWindowResultProbe {
        fn def(&self) -> &ToolDef {
            def()
        }

        async fn invoke(&self, _args: Value) -> ToolResult {
            self.result
                .lock()
                .unwrap()
                .take()
                .expect("one probe result")
        }
    }

    fn changes_with_opened_windows() -> Changes {
        use crate::window_change_detector::WindowEvent;
        Changes {
            earlier_new_windows: vec![WindowEvent {
                window_id: 101,
                pid: 1001,
                app_name: "Earlier".into(),
                title: "Detached tail".into(),
            }],
            new_windows: vec![WindowEvent {
                window_id: 202,
                pid: 1002,
                app_name: "Immediate".into(),
                title: "Immediate window".into(),
            }],
            ..Changes::no_change()
        }
    }

    async fn dispatch_press_key_wire(result: ToolResult) -> Value {
        use cua_driver_core::{
            authorization::PermissionMode,
            session_authorization::{SessionAuthorizationRegistry, SessionModeCeiling},
            tool::ToolRegistry,
        };
        let ceiling = SessionModeCeiling::for_trusted_sessions(
            [PermissionMode::Unrestricted],
            true,
            std::time::Duration::from_secs(60),
            std::time::Duration::from_secs(30),
        )
        .unwrap();
        let context = SessionAuthorizationRegistry::with_ceiling(ceiling)
            .compatibility_context(PermissionMode::Unrestricted, None)
            .unwrap();
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(OpenedWindowResultProbe {
            result: std::sync::Mutex::new(Some(result)),
        }));
        let result = registry
            .invoke_with_context(
                "press_key",
                serde_json::json!({"pid": 42, "window_id": 7, "key": "return"}),
                context,
            )
            .await;
        cua_driver_core::mcp_result::conforming_tool_result(
            "press_key",
            serde_json::to_value(result).unwrap(),
        )
    }

    fn assert_opened_window_wire(wire: &Value) {
        let structured = &wire["structuredContent"];
        assert_eq!(structured["opened_surfaces_status"], "partial", "{wire}");
        assert_eq!(
            structured["opened_surfaces"],
            serde_json::json!([
                {
                    "kind": "unknown",
                    "owner_pid": 1001,
                    "window_id": 101,
                    "target": {"pid": 1001, "window_id": 101},
                    "title": "Detached tail"
                },
                {
                    "kind": "unknown",
                    "owner_pid": 1002,
                    "window_id": 202,
                    "target": {"pid": 1002, "window_id": 202},
                    "title": "Immediate window"
                }
            ]),
            "{wire}"
        );
        let summary = structured["summary"].as_str().unwrap_or_default();
        assert!(
            summary.contains("After the previous action returned"),
            "{wire}"
        );
        assert!(summary.contains("Action opened new window(s)"), "{wire}");
    }

    #[tokio::test]
    async fn press_key_opened_windows_reach_the_conforming_registry_result() {
        for confirmed in [false, true] {
            let changes = changes_with_opened_windows();
            let result = ToolResult::text(format!("pressed{}", changes.result_suffix()))
                .with_structured(serde_json::json!({
                    "path": "key_events",
                    "verified": confirmed,
                    "effect": if confirmed { "confirmed" } else { "unverifiable" }
                }))
                .with_action_record(action_record(confirmed, false, Some(&changes), false));
            let wire = dispatch_press_key_wire(result).await;
            assert_ne!(wire["isError"], true, "{wire}");
            assert_eq!(
                wire["structuredContent"]["effect"],
                if confirmed {
                    "confirmed"
                } else {
                    "unverifiable"
                }
            );
            assert_opened_window_wire(&wire);
        }
    }

    #[tokio::test]
    async fn sheet_closed_result_carries_opened_windows_through_the_registry() {
        let changes = changes_with_opened_windows();
        let result = sheet_closed_result(
            format!("pressed{}", changes.result_suffix()),
            "key_events",
            77,
            ActionTransport::MacosCgEventPid,
            Some(&changes),
        );
        let wire = dispatch_press_key_wire(result).await;
        assert_ne!(wire["isError"], true, "{wire}");
        assert_eq!(wire["structuredContent"]["effect"], "confirmed");
        assert_eq!(
            wire["structuredContent"]["evidence"][0]["kind"],
            "window_change"
        );
        assert_opened_window_wire(&wire);
    }

    #[test]
    fn a_background_key_to_a_chromium_app_never_recommends_resending() {
        let structured = delivered_structured(false, false, true);
        assert_eq!(structured["effect"], "unverifiable");
        assert!(structured.get("escalation").is_none());
        let public = action_record(false, false, None, true)
            .public_result()
            .unwrap();
        assert_eq!(
            public.effect,
            cua_driver_contract::ActionEffect::Unverifiable
        );
        assert!(public.escalation.is_none());
        assert!(!super::super::CHROMIUM_BACKGROUND_KEY_NOTE.contains("retry"));
    }

    #[test]
    fn other_key_results_carry_no_escalation() {
        for (confirmed, foreground, chromium_embedder, expected) in [
            (
                false,
                false,
                false,
                serde_json::json!({"path": "key_events", "verified": false, "effect": "unverifiable"}),
            ),
            (
                false,
                true,
                true,
                serde_json::json!({"path": "key_events_fg", "verified": false, "effect": "unverifiable"}),
            ),
            (
                true,
                false,
                true,
                serde_json::json!({"path": "key_events", "verified": true, "effect": "confirmed"}),
            ),
        ] {
            assert_eq!(
                delivered_structured(confirmed, foreground, chromium_embedder),
                expected
            );
            let public = action_record(confirmed, foreground, None, chromium_embedder)
                .public_result()
                .unwrap();
            assert!(public.escalation.is_none());
        }
    }

    #[test]
    fn definitely_dead_pid_is_a_typed_delivery_failure() {
        let child = std::process::Command::new("/usr/bin/true")
            .spawn()
            .expect("spawn short-lived child");
        let pid = child.id() as i32;
        let mut child = child;
        child.wait().expect("wait for child exit");
        let failure = delivery_failed(validate_post_target(pid).unwrap_err());
        assert_eq!(failure.is_error, Some(true));
        assert_eq!(
            failure.structured_content.unwrap()["code"],
            "delivery_failed"
        );
    }

    #[test]
    fn focus_write_timeout_never_repeats_or_sends_pointer_or_key() {
        use std::cell::Cell;
        let writes = Cell::new(0);
        let clicks = Cell::new(0);
        let keys = Cell::new(0);
        let reads = Cell::new(0);
        let result = with_confirmed_key_focus_with_clock(
            Some(99),
            |_| {
                writes.set(writes.get() + 1);
                Ok(())
            },
            |_| {
                reads.set(reads.get() + 1);
                false
            },
            |_| {
                clicks.set(clicks.get() + 1);
                Ok(true)
            },
            || {
                keys.set(keys.get() + 1);
                Ok(())
            },
            || reads.get() >= 3,
            || {},
        );
        assert!(result.is_err());
        assert_eq!((writes.get(), clicks.get(), keys.get()), (1, 0, 0));
        assert_eq!(reads.get(), 3);
        let result = delivery_failed(result.unwrap_err());
        assert_eq!(result.structured_content.unwrap()["effect"], "unverifiable");
    }

    #[test]
    fn web_or_safari_fallback_does_not_run_when_ax_focus_fails_to_stick() {
        use std::cell::Cell;
        let fallback_calls = Cell::new(0usize);
        let focused = Cell::new(false);
        let dispatched = Cell::new(0usize);
        let result = with_confirmed_key_focus_or_fallback(
            Some(99),
            |_| Ok(()),
            |_| focused.get(),
            |target| {
                assert_eq!(target, 99);
                fallback_calls.set(fallback_calls.get() + 1);
                focused.set(true);
                Ok(true)
            },
            || {
                dispatched.set(dispatched.get() + 1);
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(fallback_calls.get(), 0);
        assert_eq!(dispatched.get(), 0);
    }

    /// Projects a previously delivered focus click through the registry.
    struct ClickedButUnfocusedProbe;

    #[async_trait::async_trait]
    impl Tool for ClickedButUnfocusedProbe {
        fn def(&self) -> &ToolDef {
            def()
        }

        async fn invoke(&self, _args: serde_json::Value) -> ToolResult {
            delivery_failed(KeyFocusUnconfirmedAfterClick.into())
        }
    }

    #[tokio::test]
    async fn a_fallback_click_without_focus_is_not_reported_as_nothing_sent() {
        let mut registry = cua_driver_core::tool::ToolRegistry::new();
        registry.register(Box::new(ClickedButUnfocusedProbe));
        let result = registry
            .invoke(
                "press_key",
                serde_json::json!({"pid": 123, "window_id": 7, "key": "return"}),
            )
            .await;
        let structured = result.structured_content.expect("published action result");
        assert_ne!(result.is_error, Some(true), "{structured}");
        assert_eq!(structured["effect"], "unverifiable", "{structured}");
        assert_eq!(structured["route"], "synthetic_events", "{structured}");
        assert!(structured.get("dispatched").is_none(), "{structured}");
        let summary = structured["summary"].as_str().unwrap_or_default();
        assert!(
            summary.contains("no key was dispatched") && summary.contains("click may have acted"),
            "{structured}"
        );
        let hint = structured["hint"]
            .as_str()
            .expect("a read-before-repeat hint");
        assert!(
            hint.contains("Read what changed") && !hint.contains("The key was sent"),
            "{structured}"
        );
        assert_eq!(
            structured["next_call"]["tool"], "get_window_state",
            "{structured}"
        );
    }

    #[test]
    fn window_focus_conflict_maps_to_refused_structured_result() {
        let sibling_err = map_focus_conflict_to_refusal(
            42,
            crate::ax::exact_target::WindowFocusConflict::SiblingWindowFocused {
                target_window_id: 700,
                sibling_window_id: 701,
            },
        )
        .unwrap();
        let result = delivery_failed(sibling_err.into());
        let structured = result.structured_content.unwrap();
        assert_eq!(
            structured["code"],
            cua_driver_core::background_input::refusal_codes::SAME_PID_KEYBOARD_AMBIGUITY
        );
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
        assert_eq!(structured["window_id"], 700);
        assert_eq!(structured["sibling_window_id"], 701);
    }

    #[test]
    fn macos_foreground_idle_gate_refuses_active_user_and_allows_idle() {
        let err = super::super::gate_foreground_physical_idle_with_sample(
            42,
            Some(700),
            Some(120),
            1_000,
        )
        .unwrap_err();
        let structured = err.structured_content.unwrap();
        assert_eq!(structured["code"], "foreground_user_active");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
        assert_eq!(structured["pid"], 42);
        assert_eq!(structured["window_id"], 700);

        assert!(super::super::gate_foreground_physical_idle_with_sample(
            42,
            Some(700),
            Some(1_500),
            1_000,
        )
        .is_ok());
    }
}

#[cfg(test)]
mod menu_chord_tests {
    use super::*;

    #[tokio::test]
    async fn a_detached_menu_task_keeps_the_lease_after_the_caller_is_dropped() {
        let pid = -91_777;
        let lease = crate::background_mutation::acquire(pid).await;
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let caller = tokio::spawn(run_detached(async move {
            let _lease = lease;
            let _ = started_tx.send(());
            let _ = release_rx.await;
            let _ = done_tx.send(());
        }));
        started_rx.await.expect("the menu task started");
        caller.abort();
        assert!(caller.await.is_err(), "the caller was cancelled");
        assert!(
            crate::background_mutation::try_acquire(pid).is_none(),
            "the lease stays with the detached task"
        );
        release_tx.send(()).expect("the menu task is still running");
        done_rx.await.expect("the menu task finished");
        // Released once the task ends.
        drop(crate::background_mutation::acquire(pid).await);
    }

    #[test]
    fn a_refused_chord_says_no_menu_action_and_flags_posted_validation() {
        let refused = chord_result(ChordStep::Refused {
            code: "background_unavailable",
            text: "press_key: Format > Bold is disabled for this window. No menu action was sent."
                .into(),
            validation: crate::input::skylight::ValidationPost {
                records: 2,
                keys: 2,
                key_attempts: 2,
                uncertain: false,
                called: true,
            },
        });
        assert_eq!(refused.is_error, Some(true));
        let structured = refused.structured_content.as_ref().expect("structured");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
        assert_eq!(structured["dispatch"], "validation_posted");
        assert_eq!(structured["keys_sent"], true, "the Cmd+F20 pair went out");
        assert_eq!(structured["escalation"]["recommended"], "foreground");

        let not_key = chord_result(ChordStep::Refused {
            code: "window_not_key",
            text: "press_key: x. No menu action was sent.".into(),
            validation: crate::input::skylight::ValidationPost::default(),
        });
        let structured = not_key.structured_content.as_ref().expect("structured");
        assert!(structured.get("dispatch").is_none());
        assert!(structured.get("escalation").is_none());
    }

    #[test]
    fn a_pressed_chord_is_unverifiable_and_an_ax_error_may_have_run() {
        let pressed = chord_result(ChordStep::Pressed {
            text: "Pressed Format > Font > Bold".into(),
            validation: crate::input::skylight::ValidationPost::default(),
            may_have_run: false,
            disabled: false,
        });
        assert_ne!(pressed.is_error, Some(true));
        let structured = pressed.structured_content.as_ref().expect("structured");
        assert_eq!(structured["effect"], "unverifiable");
        assert_eq!(structured["keys_sent"], false);
        assert!(structured["code"].is_null());
        let maybe = chord_result(ChordStep::Pressed {
            text: "Sent AXPress".into(),
            validation: crate::input::skylight::ValidationPost::default(),
            may_have_run: true,
            disabled: false,
        });
        let structured = maybe.structured_content.as_ref().expect("structured");
        assert_eq!(structured["code"], "ax_action_unverified");
    }
}

#[cfg(test)]
mod menu_lookup_tests {
    use super::super::menu_equivalent::{self, InitialLookup, MenuLookup};
    #[tokio::test]
    async fn worker_failure_is_not_absent() {
        let worker =
            menu_equivalent::spawn_lookup(|| -> InitialLookup { panic!("fake lookup failure") });
        let lookup = menu_equivalent::lookup_worker_result(worker.await);
        assert!(matches!(
            lookup,
            InitialLookup::Lookup(MenuLookup::Incomplete(_))
        ));
        let result = menu_equivalent::lookup_refusal("press_key");
        let fields = result.structured_content.unwrap();
        assert_eq!(fields["effect"], "refused");
        assert_eq!(fields["dispatched"], false);
        assert_eq!(fields["keys_sent"], false);
    }
    #[test]
    fn skipped_lookup_keeps_todays_route() {
        assert!(matches!(
            menu_equivalent::lookup_native_menu(false, || panic!("must skip")),
            InitialLookup::Skipped
        ));
    }
    #[test]
    fn scoped_incomplete_is_refused_before_menu_action() {
        let hand_backs = std::cell::Cell::new(0);
        let actions = std::cell::Cell::new(0);
        let result = super::scoped_lookup_or_refuse(
            MenuLookup::Incomplete("read failed"),
            (),
            |reason, ()| {
                hand_backs.set(hand_backs.get() + 1);
                reason
            },
        );
        if result.is_ok() {
            actions.set(actions.get() + 1);
        }
        assert!(result.is_err());
        assert_eq!(hand_backs.get(), 1);
        assert_eq!(actions.get(), 0);
    }
    #[test]
    fn scoped_absent_is_not_a_key_fallback() {
        assert!(super::scoped_menu_result(MenuLookup::Absent).is_err());
    }
    #[test]
    fn confirmed_disabled_lookup_keeps_key_fallback_and_warning() {
        let found = super::scoped_menu_result(MenuLookup::Found(menu_equivalent::MenuMatch {
            path: vec!["Edit".into(), "Clear".into()],
            enabled: false,
        }))
        .unwrap();
        assert!(!found.enabled);
        assert_eq!(
            super::not_enabled_route(Some(false)),
            super::NotEnabledRoute::Keys
        );
        let validation = crate::input::skylight::ValidationPost {
            records: 2,
            keys: 2,
            key_attempts: 2,
            uncertain: false,
            called: true,
        };
        let result = super::chord_result(super::keys_posted_step(
            crate::input::keyboard::ChordPost::Posted,
            "Edit > Clear",
            7,
            validation,
            " Key focus went back to the app's previous window.",
        ));
        let fields = result.structured_content.unwrap();
        assert_eq!(fields["effect"], "suspected_noop");
        assert_eq!(fields["keys_sent"], true);
        assert_eq!(fields["path"], "keys_under_scope");
        assert_eq!(fields["warning"], super::DISABLED_KEYS_WARNING);
        assert!(format!("{:?}", result.content).contains("Key focus went back"));
    }
    #[test]
    fn scoped_worker_failure_remains_unverifiable() {
        let result = super::task_failure("the menu task failed; it may have run".to_owned());
        let fields = result.structured_content.unwrap();
        assert_eq!(fields["effect"], "unverifiable");
    }
}

#[cfg(test)]
mod wp3c_review_tests {
    use crate::ax::bindings::{
        kAXErrorAPIDisabled, kAXErrorActionUnsupported, kAXErrorCannotComplete,
        kAXErrorIllegalArgument, kAXErrorSuccess,
    };
    use crate::input::ax_actions::classify_perform_return;

    /// wp3c review: press_key's semantic AXConfirm / AXCancel perform follows
    /// the core rule: a refusal when nothing reached the app, an unverifiable
    /// answer (not a delivery failure) when it may have acted.
    #[test]
    fn a_semantic_key_perform_error_is_classified() {
        assert!(classify_perform_return("AXConfirm", kAXErrorSuccess).is_ok());
        for err in [kAXErrorAPIDisabled, kAXErrorActionUnsupported] {
            let result = super::semantic_perform_error(
                classify_perform_return("AXConfirm", err).expect_err("not sent"),
            );
            assert_eq!(result.is_error, Some(true), "{err}");
            let fields = result.structured_content.expect("structured refusal");
            assert_eq!(fields["code"], "action_unavailable", "{err}");
            assert_eq!(fields["effect"], "refused");
            assert_eq!(fields["dispatched"], false);
        }
        for err in [kAXErrorIllegalArgument, kAXErrorCannotComplete] {
            let result = super::semantic_perform_error(
                classify_perform_return("AXCancel", err).expect_err("may have acted"),
            );
            assert_ne!(result.is_error, Some(true), "{err}");
            let fields = result.structured_content.expect("structured result");
            assert_eq!(fields["effect"], "unverifiable", "{err}");
            assert_eq!(fields["code"], "ax_action_unverified");
        }
    }

    #[tokio::test]
    async fn press_key_refuses_when_screen_is_locked() {
        use super::{PressKeyTool, ToolState};
        use cua_driver_core::tool::Tool;
        use std::sync::Arc;

        let _locked = crate::lockscreen::fixture::ScreenLocked::start();
        let state = Arc::new(ToolState::new(false, false, None));
        let tool = PressKeyTool::new(state);
        let result = tool
            .invoke(serde_json::json!({"pid": 12345, "window_id": 1, "key": "return"}))
            .await;
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], crate::lockscreen::SCREEN_LOCKED_CODE);
        assert_eq!(structured["effect_started"], false);
    }

    #[tokio::test]
    async fn press_key_blocks_cmd_shift_g_in_save_panel_and_allows_escape() {
        use super::{PressKeyTool, ToolState};
        use cua_driver_core::tool::Tool;
        use std::sync::Arc;

        let _unlocked = crate::lockscreen::fixture::ScreenLocked::unlocked();
        let _panel = crate::save_panel::fixture::PanelShown::unreadable_folder().install();
        let state = Arc::new(ToolState::new(false, false, None));
        let tool = PressKeyTool::new(state);

        let blocked = tool
            .invoke(serde_json::json!({
                "pid": crate::save_panel::fixture::PANEL_PID,
                "window_id": 1,
                "key": "g",
                "modifiers": ["cmd", "shift"]
            }))
            .await;
        assert_eq!(blocked.is_error, Some(true));
        let structured = blocked.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], crate::save_panel::SAVE_PANEL_RESTRICTED);
        assert_eq!(structured["refusal"]["category"], "go_to_folder_shortcut");
        assert_eq!(structured["effect_started"], false);

        // Bare Escape passes the save-panel guard (and only fails later on synthetic pid liveness).
        let escape = tool
            .invoke(serde_json::json!({
                "pid": crate::save_panel::fixture::PANEL_PID,
                "window_id": 1,
                "key": "escape"
            }))
            .await;
        let escape_code = escape
            .structured_content
            .as_ref()
            .and_then(|v| v.get("code"))
            .and_then(serde_json::Value::as_str);
        assert_ne!(escape_code, Some(crate::save_panel::SAVE_PANEL_RESTRICTED));
    }

    #[tokio::test]
    async fn guard_affirmative_submit_refuses_sheet_return_allows_escape_and_default_off() {
        use super::{
            guard_affirmative_submit_key, parse_guard_affirmative_submit,
            with_test_affirmative_submit_context, AffirmativeSubmitContext, PressKeyTool, ToolState,
        };
        use cua_driver_core::tool::Tool;
        use std::sync::Arc;

        let _unlocked = crate::lockscreen::fixture::ScreenLocked::unlocked();
        let _panel = crate::save_panel::fixture::PanelShown::unreadable_folder().install();
        let state = Arc::new(ToolState::new(false, false, None));
        let tool = PressKeyTool::new(state);

        let sheet_ctx = AffirmativeSubmitContext {
            active_modal_sheet_default_button: Some("Delete".into()),
            messaging_composer: None,
        };

        // Opt-in guard_affirmative_submit: true refuses Return on an active modal sheet.
        let refused = with_test_affirmative_submit_context(sheet_ctx.clone(), || {
            tool.invoke(serde_json::json!({
                "pid": crate::save_panel::fixture::PANEL_PID,
                "window_id": 1,
                "key": "return",
                "guard_affirmative_submit": true
            }))
        })
        .await;
        assert_eq!(refused.is_error, Some(true));
        let structured = refused.structured_content.expect("structured refusal");
        assert_eq!(structured["dispatched"], false);
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["code"], "confirmation_required");
        assert_eq!(structured["recovery_action"], "ask_user");
        assert_eq!(
            refused.disposition,
            Some(cua_driver_contract::ErrorDisposition::NOT_DELIVERED)
        );

        // Escape stays permitted even when guard_affirmative_submit is true.
        with_test_affirmative_submit_context(sheet_ctx.clone(), || async {
            assert!(
                guard_affirmative_submit_key("press_key", "escape", Some(1), Some(1)).is_ok()
            );
            assert!(guard_affirmative_submit_key("press_key", "esc", Some(1), Some(1)).is_ok());
            assert!(guard_affirmative_submit_key("press_key", "a", Some(1), Some(1)).is_ok());
        })
        .await;

        // Default behavior (omitted / false) does not opt into the affirmative-submit guard.
        assert!(!parse_guard_affirmative_submit(&serde_json::json!({"key": "return"})).unwrap());
        assert!(
            !parse_guard_affirmative_submit(
                &serde_json::json!({"key": "return", "guard_affirmative_submit": false})
            )
            .unwrap()
        );

        // Host-designated messaging composer refuses Return/Enter under opt-in guard.
        let composer_ctx = AffirmativeSubmitContext {
            active_modal_sheet_default_button: None,
            messaging_composer: Some("com.example.messaging".into()),
        };
        let composer_refused = with_test_affirmative_submit_context(composer_ctx, || {
            tool.invoke(serde_json::json!({
                "pid": crate::save_panel::fixture::PANEL_PID,
                "window_id": 1,
                "key": "enter",
                "guard_affirmative_submit": true
            }))
        })
        .await;
        assert_eq!(composer_refused.is_error, Some(true));
        let composer_structured = composer_refused
            .structured_content
            .expect("composer structured refusal");
        assert_eq!(composer_structured["dispatched"], false);
        assert_eq!(composer_structured["code"], "confirmation_required");
        assert_eq!(composer_structured["recovery_action"], "ask_user");
    }

    #[test]
    fn host_designated_messaging_composer_list_matches_case_insensitively() {
        assert!(super::matches_designated_composer_bundle(
            "com.example.ChatApp",
            "com.example.mail, com.example.chatapp"
        ));
        assert!(!super::matches_designated_composer_bundle(
            "com.apple.TextEdit",
            "com.example.mail, com.example.chatapp"
        ));
        assert!(!super::matches_designated_composer_bundle("com.apple.TextEdit", ""));
    }
}

/// Target surface facts evaluated when `guard_affirmative_submit: true` is set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct AffirmativeSubmitContext {
    pub active_modal_sheet_default_button: Option<String>,
    pub messaging_composer: Option<String>,
}

/// Environment variable listing comma-separated bundle IDs designated by the
/// host as messaging composers for `guard_affirmative_submit`.
#[cfg(not(test))]
const HOST_MESSAGING_COMPOSER_BUNDLES_ENV: &str = "CUA_MESSAGING_COMPOSER_BUNDLES";

pub(super) fn parse_guard_affirmative_submit(args: &Value) -> Result<bool, ToolResult> {
    match args.get("guard_affirmative_submit") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(super::invalid_arguments(
            "`guard_affirmative_submit` must be a boolean (true or false).",
        )),
    }
}

pub(super) fn is_return_submit_key(key: &str) -> bool {
    matches!(
        key.trim().to_ascii_lowercase().as_str(),
        "return" | "enter" | "kp_enter" | "keypad_enter"
    )
}

pub(super) fn is_escape_key(key: &str) -> bool {
    matches!(key.trim().to_ascii_lowercase().as_str(), "escape" | "esc")
}

pub(super) fn text_triggers_submit(text: &str) -> bool {
    text.contains('\n') || text.contains('\r')
}

pub(super) fn matches_designated_composer_bundle(bundle_id: &str, configured_csv: &str) -> bool {
    let needle = bundle_id.trim();
    if needle.is_empty() {
        return false;
    }
    configured_csv
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .any(|entry| entry.eq_ignore_ascii_case(needle))
}

pub(super) fn evaluate_affirmative_submit_guard(
    tool_name: &str,
    submit_trigger: bool,
    escape_key: bool,
    ctx: &AffirmativeSubmitContext,
) -> Result<(), ToolResult> {
    if escape_key || !submit_trigger {
        return Ok(());
    }
    if let Some(button) = ctx.active_modal_sheet_default_button.as_deref() {
        return Err(ToolResult::error(format!(
            "{tool_name}: refused affirmative submission targeting active modal sheet default button ({button}); ask the user for confirmation."
        ))
        .with_structured(serde_json::json!({
            "dispatched": false,
            "effect": "refused",
            "code": "confirmation_required",
            "recovery_action": "ask_user",
            "reason": "modal_sheet_affirmative_default",
            "button": button,
        }))
        .with_disposition(cua_driver_contract::ErrorDisposition::NOT_DELIVERED));
    }
    if let Some(composer) = ctx.messaging_composer.as_deref() {
        return Err(ToolResult::error(format!(
            "{tool_name}: refused submission targeting host-designated messaging composer ({composer}); ask the user for confirmation."
        ))
        .with_structured(serde_json::json!({
            "dispatched": false,
            "effect": "refused",
            "code": "confirmation_required",
            "recovery_action": "ask_user",
            "reason": "messaging_composer_submit",
            "composer": composer,
        }))
        .with_disposition(cua_driver_contract::ErrorDisposition::NOT_DELIVERED));
    }
    Ok(())
}

pub(super) fn guard_affirmative_submit_key(
    tool_name: &str,
    key: &str,
    pid: Option<i32>,
    window_id: Option<u32>,
) -> Result<(), ToolResult> {
    if is_escape_key(key) || !is_return_submit_key(key) {
        return Ok(());
    }
    let ctx = probe_affirmative_submit_context(pid, window_id);
    evaluate_affirmative_submit_guard(tool_name, true, false, &ctx)
}

pub(super) fn guard_affirmative_submit_text(
    tool_name: &str,
    text: &str,
    pid: Option<i32>,
    window_id: Option<u32>,
) -> Result<(), ToolResult> {
    if !text_triggers_submit(text) {
        return Ok(());
    }
    let ctx = probe_affirmative_submit_context(pid, window_id);
    evaluate_affirmative_submit_guard(tool_name, true, false, &ctx)
}

#[cfg(test)]
tokio::task_local! {
    static TEST_AFFIRMATIVE_SUBMIT_CTX: AffirmativeSubmitContext;
}

#[cfg(test)]
pub(super) async fn with_test_affirmative_submit_context<F: std::future::Future>(
    ctx: AffirmativeSubmitContext,
    f: impl FnOnce() -> F,
) -> F::Output {
    TEST_AFFIRMATIVE_SUBMIT_CTX.scope(ctx, f()).await
}

#[cfg(test)]
fn probe_affirmative_submit_context(
    _pid: Option<i32>,
    _window_id: Option<u32>,
) -> AffirmativeSubmitContext {
    TEST_AFFIRMATIVE_SUBMIT_CTX
        .try_with(Clone::clone)
        .unwrap_or_default()
}

#[cfg(not(test))]
fn probe_affirmative_submit_context(
    pid: Option<i32>,
    window_id: Option<u32>,
) -> AffirmativeSubmitContext {
    let Some(pid) = pid else {
        return AffirmativeSubmitContext::default();
    };
    let active_modal_sheet_default_button =
        unsafe { active_modal_sheet_default_button_for_target(pid, window_id) };
    let messaging_composer = probe_host_designated_messaging_composer(pid);
    AffirmativeSubmitContext {
        active_modal_sheet_default_button,
        messaging_composer,
    }
}

#[cfg(not(test))]
fn probe_host_designated_messaging_composer(pid: i32) -> Option<String> {
    let configured = std::env::var(HOST_MESSAGING_COMPOSER_BUNDLES_ENV).ok()?;
    let bundle_id = crate::apps::bundle_id_for_pid(pid)?;
    matches_designated_composer_bundle(&bundle_id, &configured).then_some(bundle_id)
}

#[cfg(not(test))]
unsafe fn active_modal_sheet_default_button_for_target(
    pid: i32,
    window_id: Option<u32>,
) -> Option<String> {
    use crate::ax::bindings::{
        ax_get_window_id, copy_ax_windows_or_error, copy_string_attr, kAXErrorSuccess,
        AXUIElementCopyAttributeValue, AXUIElementCreateApplication, AXUIElementGetTypeID,
        AXUIElementRef, AXUIElementSetMessagingTimeout,
    };
    use core_foundation::{
        array::CFArray,
        base::{CFGetTypeID, CFRelease, CFTypeRef, TCFType},
        string::CFString,
    };

    const PROBE_TIMEOUT_SECS: f32 = 0.15;
    if pid <= 0 {
        return None;
    }

    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return None;
    }
    AXUIElementSetMessagingTimeout(app, PROBE_TIMEOUT_SECS);
    let Ok(windows) = copy_ax_windows_or_error(app) else {
        CFRelease(app as CFTypeRef);
        return None;
    };
    CFRelease(app as CFTypeRef);

    let elem_type = AXUIElementGetTypeID();
    let sheets_attr = CFString::from_static_string("AXSheets");
    let default_btn_attr = CFString::from_static_string("AXDefaultButton");
    let mut found_button: Option<String> = None;

    for win in windows {
        AXUIElementSetMessagingTimeout(win, PROBE_TIMEOUT_SECS);
        let matches_wid = window_id.is_none_or(|wid| ax_get_window_id(win) == Some(wid));
        if found_button.is_none() {
            let mut sheets_val: CFTypeRef = std::ptr::null();
            if AXUIElementCopyAttributeValue(win, sheets_attr.as_concrete_TypeRef(), &mut sheets_val)
                == kAXErrorSuccess
                && !sheets_val.is_null()
            {
                if CFGetTypeID(sheets_val) == CFArray::<CFTypeRef>::type_id() {
                    let sheets = CFArray::<CFTypeRef>::wrap_under_create_rule(sheets_val as _);
                    for i in 0..sheets.len() {
                        let Some(item) = sheets.get(i) else {
                            continue;
                        };
                        let sheet_ptr = *item;
                        if sheet_ptr.is_null() || CFGetTypeID(sheet_ptr) != elem_type {
                            continue;
                        }
                        let sheet = sheet_ptr as AXUIElementRef;
                        AXUIElementSetMessagingTimeout(sheet, PROBE_TIMEOUT_SECS);
                        let sheet_matches = window_id
                            .is_none_or(|wid| ax_get_window_id(sheet) == Some(wid) || matches_wid);
                        if !sheet_matches {
                            continue;
                        }
                        let mut btn_val: CFTypeRef = std::ptr::null();
                        if AXUIElementCopyAttributeValue(
                            sheet,
                            default_btn_attr.as_concrete_TypeRef(),
                            &mut btn_val,
                        ) == kAXErrorSuccess
                            && !btn_val.is_null()
                        {
                            if CFGetTypeID(btn_val) == elem_type {
                                let label =
                                    copy_string_attr(btn_val as AXUIElementRef, "AXTitle")
                                        .or_else(|| {
                                            copy_string_attr(
                                                btn_val as AXUIElementRef,
                                                "AXDescription",
                                            )
                                        })
                                        .filter(|s| !s.trim().is_empty())
                                        .unwrap_or_else(|| "default".to_owned());
                                found_button = Some(label);
                            }
                            CFRelease(btn_val);
                            if found_button.is_some() {
                                break;
                            }
                        }
                    }
                } else {
                    CFRelease(sheets_val);
                }
            }
        }
        CFRelease(win as CFTypeRef);
    }

    found_button
}
