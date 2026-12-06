// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! type_text tool — matches the Swift reference TypeTextTool.swift.
//!
//! Inserts text via `AXSelectedText` attribute write — an atomic single-call
//! insertion at the current cursor position. This is the preferred path for
//! all standard Cocoa text views (NSTextField, NSTextView, WKWebView text
//! inputs in Safari, etc.) and is significantly faster than per-keystroke
//! CGEvent synthesis.
//!
//! For Chromium / Electron inputs that don't implement `kAXSelectedText`,
//! the tool falls back to character-by-character CGEvent keystrokes so the
//! caller doesn't need to detect the app type themselves.
//!
//! When the target pid belongs to a terminal emulator (Ghostty,
//! Terminal.app, iTerm2, Alacritty, kitty, WezTerm, Hyper, Warp — see
//! [`crate::terminal::TERMINAL_BUNDLE_IDS`]), the AX path is skipped
//! entirely: terminals expose `AXTextArea` for their grid but the
//! `AXSelectedText` write never reaches the pty, so the tool would
//! report success while the shell sees nothing. We go straight to
//! CGEvent key-event synthesis (`path: "key_events"`). kitty is the
//! exception in the background: it drops key events while it has no key
//! window but commits an `AXValue` write to the pty, so plain text goes
//! there (`path: "ax"`, see [`crate::terminal::AX_VALUE_INPUT_BUNDLE_IDS`]).
//!
//! Pass `delay_ms` when you explicitly need per-character pacing
//! (e.g., to trigger live-search debounce handlers).

use crate::goat::action_latency as latency;

use async_trait::async_trait;
use cua_driver_contract::TypeTextInput;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use serde_json::Value;
use std::sync::Arc;

use crate::apps;
use crate::ax::bindings::{
    copy_string_attr, focused_element_of_pid, kAXErrorSuccess, set_string_attr, AXUIElementRef,
};
use crate::focus_guard;
use crate::input::keyboard::KeyForwarder;
use crate::window_change_detector::WindowChangeDetector;
use core_foundation::base::CFRelease;
use cua_driver_core::background_input::BackgroundRefusal;
use cua_driver_core::security_prompt::PromptInput;

use super::ToolState;

pub struct TypeTextTool {
    pub state: Arc<ToolState>,
}

impl TypeTextTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { state }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn key_route_requires_exact_focus(has_element: bool, prior: bool) -> bool {
    has_element || prior
}

#[cfg(test)]
#[test]
fn an_explicit_key_target_requires_focus_even_without_background_focus_support() {
    assert!(key_route_requires_exact_focus(true, false));
}

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "type_text".into(),
        description: "Insert text via `AXSetAttribute(kAXSelectedText)` into the `element_token` element or the pid's \
            focused element. Uses AX insertion where trusted and PID key events otherwise; use `press_key` / `hotkey` for standalone Return, Escape and arrows. \
            Where AX insertion is unsupported (Chromium/Electron) or unsafe (LibreOffice) it falls back to CGEvent typing when the \
            route fits the transport budget; longer text is refused with a safe chunk size. In web content \
            (browser tabs, Slack, VS Code) AXValue does not prove the DOM saw the text, so the result is \
            `effect:\"unverifiable\"`; exact web targets use pointer focus and PID key delivery. For a Chromium \
            tab use get_browser_state and browser_type (`page` only reads); for Safari, Firefox or an embedded web view pass `x, y` (no element_token) to pixel-click \
            the field and type in one call (AX-press a closed control open first).".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "required": ["text"],
            "properties": {
                "session": cua_driver_core::tool_schema::session_schema(),
                "pid":  { "type": "integer", "description": "Target process ID." },
                "text": { "type": "string",  "description": "Text to insert." },
                "replace": { "type": "boolean", "default": false, "description": "Replace the exact editable field's entire value after verified full selection and focus. Window/element targets only; control characters are refused." },
                "literal": { "type": "boolean", "description": "Type text exactly as given; by default a trailing run of unbalanced agent-protocol closing tags is dropped." },
                "window_id": {
                    "type": "integer",
                    "description": "Window ID. Omit with element_token."
                },
                "element_token": cua_driver_core::tool_schema::element_token_schema(),
                "x": { "type": "number", "description": "Screenshot-pixel X of the field (get_window_state PNG, as in click). With y and no element_token, pixel-clicks to focus, then types." },
                "y": { "type": "number", "description": "Screenshot-pixel Y (see x)." },
                "delay_ms": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 200,
                    "description": "Ms between characters in the CGEvent fallback. Default 30 (0 for a terminal): one paced key per character. 0 sends characters in batched key events, fast, which some native fields take only the first character of."
                },
                "type_budget_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional wall-clock typing budget in milliseconds. When exhausted mid-string, typing halts immediately and returns a partial result with the exact delivered character count."
                },
                "scope": { "type": "string", "enum": ["window", "desktop"], "default": "window", "description": "\"desktop\" with no pid/window_id types into the frontmost app." },
                "delivery_mode": {
                    "type": "string",
                    "enum": ["background", "foreground"],
                    "description": "Default \"background\": AX insert, then CGEvent keys, no focus steal. \"foreground\": front the window, type, restore; last resort for surfaces (WhatsApp/Catalyst) where background keys do not land."
                },
                "locked_input": super::locked_input_schema(),
                "guard_affirmative_submit": {
                    "type": "boolean",
                    "description": "When true, refuse text containing newline/carriage-return on an active modal sheet's default/affirmative button or a host-designated messaging composer (code:\"confirmation_required\", recovery_action:\"ask_user\"). Default false."
                }
            },
            "additionalProperties": false
        }),
        read_only:   false,
        destructive: true,
        idempotent:  false,
        open_world:  true,
    })
}

fn key_forwarder_delivery_error(
    forwarder: Option<KeyForwarder>,
    foreground: bool,
    window_id: Option<u32>,
) -> Option<ToolResult> {
    let forwarder = forwarder?;
    if foreground && window_id.is_some() {
        return None;
    }
    let (message, code, reason) = match forwarder {
        KeyForwarder::ScreenSharing => (
            "Screen Sharing text input requires delivery_mode:\"foreground\" and window_id \
             so Cua Driver can deliver physical HID key transitions safely.",
            "SCREEN_SHARING_REQUIRES_FOREGROUND_HID",
            "Screen Sharing forwards physical keycodes; background PID-routed \
             Unicode events can corrupt guest text.",
        ),
        KeyForwarder::IosSimulator => (
            "iOS Simulator text input requires delivery_mode:\"foreground\" and window_id \
             so Cua Driver can deliver physical HID key transitions safely. In the \
             background, use set_value on the field's element_token, or press_key.",
            "IOS_SIMULATOR_REQUIRES_FOREGROUND_HID",
            "The iOS Simulator forwards physical keycodes; background PID-routed \
             Unicode events arrive as the A key.",
        ),
    };
    Some(
        ToolResult::error(message).with_structured(serde_json::json!({
            "code": code,
            "effect": "refused",
            "escalation": {
                "recommended": "foreground",
                "reason": reason,
                "requires": ["window_id"]
            }
        })),
    )
}

#[async_trait]
impl Tool for TypeTextTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        if let Err(refusal) = crate::lockscreen::refuse_if_locked() {
            return refusal;
        }
        let guard_affirmative_submit = match super::press_key::parse_guard_affirmative_submit(&args)
        {
            Ok(flag) => flag,
            Err(refusal) => return refusal,
        };
        let replace = args.bool_or("replace", false);
        if args.opt_str("scope").as_deref() == Some("desktop")
            && args.get("pid").is_none()
            && args.get("window_id").is_none()
        {
            if replace {
                return super::invalid_arguments(
                    "type_text replace:true requires an exact window/element target, not desktop scope.",
                );
            }
            let input = match parse_typed_projection::<TypeTextInput>("type_text", &args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            let type_budget_ms = input.type_budget_ms;
            if type_budget_ms == Some(0) {
                return super::invalid_arguments("type_text.type_budget_ms must be at least 1.");
            }
            let text = cua_driver_core::text_sanitize::strip_unless_literal(&input.text, &args)
                .into_owned();
            if let Err(refusal) = crate::save_panel::guard_frontmost_action(
                crate::save_panel::SavePanelAction::TypeText { text: &text },
            ) {
                return refusal;
            }
            if guard_affirmative_submit {
                if let Err(refusal) = super::press_key::guard_affirmative_submit_text(
                    "type_text",
                    &text,
                    crate::apps::frontmost_pid(),
                    None,
                ) {
                    return refusal;
                }
            }
            let delay_ms = args.u64_or("delay_ms", DEFAULT_DELAY_MS).min(200);
            if let Some(refusal) = synthesis_preflight(
                TextDeliveryRoute::UnicodeSynthesis,
                text.chars().count(),
                delay_ms,
            ) {
                return synthesis_refusal_result("hid", &refusal, AxAttempt::NotAttempted);
            }
            // Desktop scope dispatches globally: check the frontmost app's
            // focused element and fail closed before any key is sent.
            let early_front_pid = crate::apps::frontmost_pid();
            let initial_focus = early_front_pid
                .and_then(|pid| unsafe { crate::ax::bindings::focused_element_of_pid(pid) })
                .map(|ptr| unsafe {
                    // focused_element_of_pid already returned +1: adopt it
                    // into the wrapper and balance with one CFRelease, so
                    // exactly one release happens on drop.
                    let owned = crate::ax::snapshot::RetainedElement::retain(ptr as usize);
                    core_foundation::base::CFRelease(ptr as core_foundation::base::CFTypeRef);
                    owned
                });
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
                        "the frontmost application could not be determined, so editability is                          unknown; nothing was sent."
                            .into(),
                        super::not_editable::FocusDispatch::None,
                    )
                }
            }
            let checked_pid = early_front_pid.unwrap_or_default();
            let posted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let posted_ref = posted.clone();

            super::cursor_tools::position_desktop_keyboard_cursor(&self.state, &args).await;
            let prompt = PromptInput::from_args(&args);
            let result = latency::spawn_action_blocking(move || {
                crate::input::escape_abort::capture(|| {
                    crate::input::keyboard::with_type_budget(type_budget_ms, || {
                        super::not_editable::desktop_dispatch_guard(checked_pid, true)?;
                        crate::input::keyboard::type_text_global_with_guard(
                            prompt,
                            &text,
                            delay_ms,
                            || {
                                // The focused-element read can be slow: the pid is
                                // checked again AFTER it, so a switch during that read
                                // cannot redirect the next character.
                                crate::apps::frontmost_pid() == Some(checked_pid)
                                    && unsafe {
                                        super::not_editable::sync_focused_cell_allows(
                                            checked_pid,
                                            None,
                                        )
                                    }
                                    && crate::apps::frontmost_pid() == Some(checked_pid)
                                    && initial_focus
                                        .as_ref()
                                        .map(|el| {
                                            crate::input::ax_actions::is_element_focused(
                                                checked_pid,
                                                el.as_ptr(),
                                            )
                                        })
                                        .unwrap_or(false)
                                    && crate::apps::frontmost_pid() == Some(checked_pid)
                            },
                            posted_ref.as_ref(),
                        )
                    })
                })
            })
            .await;
            let (result, escape_unavailable) = match result {
                Ok((inner, unavailable)) => (Ok(inner), unavailable),
                Err(err) => (Err(err), false),
            };
            if let Ok(Err(error)) = &result {
                if let Some(exhausted) =
                    error.downcast_ref::<crate::input::keyboard::TypeBudgetExhausted>()
                {
                    return crate::input::escape_abort::annotate(
                        type_budget_exhausted_result(*exhausted, true, true),
                        escape_unavailable,
                    );
                }
                if let Some(refusal) = crate::input::escape_abort::tool_result(error) {
                    return crate::input::escape_abort::annotate(refusal, escape_unavailable);
                }
                if let Some(abort) =
                    error.downcast_ref::<crate::input::keyboard::PasteSequenceAbort>()
                {
                    let restored = match abort.clipboard_restored {
                        crate::input::keyboard::PasteRestoration::Unknown => "unknown",
                        crate::input::keyboard::PasteRestoration::Restored => "restored",
                        crate::input::keyboard::PasteRestoration::SkippedConcurrentChange => {
                            "restoration skipped (concurrent change)"
                        }
                        crate::input::keyboard::PasteRestoration::Failed => "restoration failed",
                    };
                    let count = abort.posted;
                    return crate::input::escape_abort::annotate(
                        ToolResult::text(format!(
                            "Desktop typing stopped before the paste went out: {}. At least {}                          character(s) were sent earlier (clipboard_restored={}). Read fresh                          state before retrying.",
                            abort.reason, count, restored
                        ))
                        .with_structured(serde_json::json!({
                            "code": "not_editable",
                            "effect": "unverifiable",
                            "clipboard_restored": restored,
                        })),
                        escape_unavailable,
                    );
                }
            }
            if result.is_err() || matches!(result, Ok(Err(_))) {
                let count = posted.load(std::sync::atomic::Ordering::SeqCst);
                if count > 0 {
                    // Every failure after some characters were posted keeps
                    // that count, including event-construction and task
                    // failures.
                    return crate::input::escape_abort::annotate(
                        ToolResult::text(format!(
                            "Desktop typing stopped after at least {count} character(s) were sent.                          Any event or paste in flight is unverifiable; read fresh state before                          retrying."
                        ))
                        .with_structured(serde_json::json!({
                            "code": "not_editable",
                            "effect": "partial",
                            "dispatched": true,
                            "delivered_count": count,
                        }))
                        .with_action_record(
                            cua_driver_core::action_record::ActionExecutionRecord::builder(
                                cua_driver_core::action_record::ActionEffect::Partial,
                                cua_driver_core::action_record::ActionTransport::MacosCgEventHid,
                                cua_driver_core::action_record::RequestedDelivery::Foreground,
                            )
                            .actual_delivery(cua_driver_core::action_record::ActualDelivery::Foreground)
                            .delivered_count(count as u32)
                            .build()
                            .expect("desktop partial record is valid"),
                        ),
                        escape_unavailable,
                    );
                }
            }
            return crate::input::escape_abort::annotate(
                match result {
                    Ok(Ok(_)) => ToolResult::text("Typed text into the frontmost desktop application.")
                        .with_structured(serde_json::json!({
                            "scope": "desktop",
                            "path": "hid",
                            "effect": "unverifiable"
                        })),
                    Ok(Err(error)) => match crate::security_prompt::tool_result(&error) {
                        Some(refusal) => refusal,
                        None => super::not_editable::account_focus_receipt(
                            text_delivery_failure("desktop type_text failed", &error),
                            None,
                        ),
                    },
                    Err(error) => ToolResult::text(format!(
                        "The desktop typing task failed ({error}); it may have posted input before                      failing. Read fresh state before retrying."
                    ))
                    .with_structured(serde_json::json!({
                        "code": "desktop_sequence_unverified",
                        "effect": "unverifiable",
                    })),
                },
                escape_unavailable,
            );
        }
        let pid = match super::target_pid(&self.state, &args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let text_raw = match args.require_str("text") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let type_budget_ms = match args.get("type_budget_ms") {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_u64() {
                Some(ms) if ms >= 1 => Some(ms),
                _ => {
                    return super::invalid_arguments(
                        "type_text.type_budget_ms must be a positive integer (>= 1).",
                    );
                }
            },
        };
        // Validate coordinate arguments BEFORE any focus or key-window spoofing.
        let has_x_arg = args.get("x").is_some_and(|v| !v.is_null());
        let has_y_arg = args.get("y").is_some_and(|v| !v.is_null());
        if has_x_arg != has_y_arg {
            return super::invalid_arguments("type_text requires both x and y when specifying coordinates.");
        }
        if has_x_arg {
            let x_ok = args.get("x").and_then(Value::as_f64).is_some_and(f64::is_finite);
            let y_ok = args.get("y").and_then(Value::as_f64).is_some_and(f64::is_finite);
            if !x_ok || !y_ok {
                return super::invalid_arguments("type_text coordinates x and y must be finite numbers.");
            }
        }
        // Strip trailing agent-protocol closing tags — see
        // cua_driver_core::text_sanitize docs for rationale.
        let text =
            cua_driver_core::text_sanitize::strip_unless_literal(&text_raw, &args).into_owned();
        if replace && text.contains(['\n', '\r', '\t']) {
            return super::invalid_arguments(
                "type_text replace:true refuses newline, carriage return and tab; use replace:false for submission or multiline insertion.",
            );
        }
        if replace && crate::terminal::is_terminal_pid(pid) {
            return super::invalid_arguments(
                "type_text replace:true is not supported for terminal surfaces.",
            );
        }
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
        let (element_index, window_id, element_guard) = resolved.into_parts(window_id_arg);
        let window_id = match super::native_window_id(window_id) {
            Ok(window_id) => window_id,
            Err(error) => return error,
        };
        if replace && window_id.is_none() {
            return super::invalid_arguments(
                "type_text replace:true requires window_id and an exact editable element.",
            );
        }
        if guard_affirmative_submit {
            if let Err(refusal) = super::press_key::guard_affirmative_submit_text(
                "type_text",
                &text,
                Some(pid),
                window_id,
            ) {
                return refusal;
            }
        }
        if let Err(refusal) = crate::save_panel::guard_target_action(
            pid,
            window_id,
            crate::save_panel::SavePanelAction::TypeText { text: &text },
        ) {
            return refusal;
        }
        // A terminal reads keys from its pty: all 13 characters of a test
        // string arrived and read back with no extra delay (Terminal.app),
        // and the 30 ms default cost 0.4 s of a 0.8 s insert. The 8 ms key
        // gap still separates every key.
        let delay_ms = args.opt_u64("delay_ms").unwrap_or_else(|| {
            if crate::terminal::is_terminal_pid(pid) {
                0
            } else {
                DEFAULT_DELAY_MS
            }
        });
        let delivery_mode = super::DeliveryMode::parse(args.opt_str("delivery_mode").as_deref());
        // The person is working in this app: nothing is sent.
        if !delivery_mode.is_foreground() {
            if let Err(refusal) = super::gate_user_takeover(pid, window_id) {
                return refusal;
            }
        }
        if replace && crate::input::keyboard::is_screen_sharing_pid(pid) {
            return super::invalid_arguments(
                "type_text replace:true is not supported for Screen Sharing because whole-field replacement cannot be verified.",
            );
        }
        if let Some(error) = key_forwarder_delivery_error(
            crate::input::keyboard::key_forwarder_for_pid(pid),
            delivery_mode.is_foreground(),
            window_id,
        ) {
            return error;
        }

        // Argument-shape errors are reported before any gating or retained
        // lookups: a malformed call must fail the same way regardless of
        // background-target state.
        let px = args.get("x").and_then(|v| v.as_f64());
        let py = args.get("y").and_then(|v| v.as_f64());
        if px.is_some() && py.is_some() && element_index.is_some() {
            return super::invalid_arguments(
                "Pass either element_token (ax) or x,y (px) to type_text, not both.",
            );
        }

        let element_guard = element_guard.zip(element_index);

        // ── Exact-target background gate (macOS background input v1) ──
        // A window-addressed background insert must prove exact delivery
        // before any input — including the px focus click — is sent. The pure
        // core decides once from fresh facts: full keyboard ladder, semantic
        // AX write only (exact element, no CGEvent fallback), or a structured
        // refusal. delivery_mode:"foreground" stays the caller's explicit
        // last resort and is not gated here.
        let locked_input = args.get("locked_input").and_then(Value::as_bool) == Some(true);
        let (mut _mutation_lease, keyboard_policy, under_lock) = match window_id {
            Some(wid) if !delivery_mode.is_foreground() => {
                let gate_element_ptr = element_guard.as_ref().map(|(g, _)| g.as_ptr());
                match background_keyboard_policy(pid, wid, gate_element_ptr, locked_input).await {
                    Ok((lease, policy, under_lock)) => (Some(lease), policy, under_lock),
                    Err(refusal_result) => return refusal_result,
                }
            }
            _ => (None, BackgroundKeyboardPolicy::Allowed, false),
        };
        if let (Some((element, _)), Some(wid)) = (element_guard.as_ref(), window_id) {
            if let Some(refusal) = super::refuse_if_disabled(
                pid,
                wid,
                element,
                "type_text",
                delivery_mode.is_foreground(),
            )
            .await
            {
                return refusal;
            }
        }

        // The exact-window keyboard route must refuse before the TOKEN guard
        // can write AX focus, even when focus-record SPIs are unavailable.
        if !under_lock
            && window_id.is_some()
            && !delivery_mode.is_foreground()
            && matches!(keyboard_policy, BackgroundKeyboardPolicy::Allowed)
        {
            if let Err(refusal) = super::key_post_preflight(crate::input::skylight::is_available) {
                return refusal;
            }
        }

        // CELL rule for untargeted typing: a non-editing cell of a
        // row/outline/table (or an unreadable focused element) refuses the
        // call before any key.
        //
        // A bound window that is not its app's key window has no focused
        // element to judge yet: hold it as key (whichever app is in front)
        // and insert there in one detached worker (type_text_hold).
        if let Some(wid) = window_id {
            let untargeted = element_guard.is_none() && px.is_none() && !replace;
            let background_allowed = !delivery_mode.is_foreground()
                && !under_lock
                && matches!(keyboard_policy, BackgroundKeyboardPolicy::Allowed);
            let spi = crate::input::skylight::is_focus_without_raise_available();
            // Terminals take text from their pty (an AX write never reaches
            // it) and Chromium native fields have their own submission
            // route: both keep the ordinary path.
            let ax_insert_route = super::type_text_hold::ax_insert_route(
                crate::terminal::is_terminal_pid(pid),
                &apps::bundle_id_for_pid(pid).unwrap_or_default(),
            );
            if untargeted && background_allowed && spi && ax_insert_route {
                let routes = latency::spawn_action_blocking(move || {
                    crate::input::skylight::window_routes_keys(pid as libc::pid_t, wid)
                })
                .await
                .unwrap_or(true);
                if super::type_text_hold::hold_needed(untargeted, background_allowed, spi, routes) {
                    super::cursor_tools::position_keyboard_cursor(
                        &self.state,
                        &args,
                        window_id,
                        None,
                    )
                    .await;
                    return super::type_text_hold::held_window_insert(
                        _mutation_lease.take(),
                        pid,
                        wid,
                        text.clone(),
                    )
                    .await;
                }
            }
        }
        if !under_lock && element_guard.is_none() && px.is_none() && !replace {
            if let Some(refusal) = super::not_editable::guard_untargeted(pid, window_id).await {
                return refusal;
            }
        }

        let element_ptr = element_guard
            .as_ref()
            .map(|(g, idx)| (g.as_ptr(), Some(*idx)));
        let used_pixel_focus = px.is_some() && py.is_some();
        let mut px_receipt = None;
        let mut px_sensitive_hit: Option<
            cua_driver_core::snapshot_compaction::SensitiveHitObservation,
        > = None;

        let batch_key_lease = cua_driver_core::batch_tools::current_batch_key_lease();
        let keep_for_next_step = cua_driver_core::step_pacing::current()
            == cua_driver_core::step_pacing::StepPacing::Batched;
        let chromium_native_candidate = !delivery_mode.is_foreground()
            && !used_pixel_focus
            && is_chromium_identity(&apps::bundle_id_for_pid(pid).unwrap_or_default());
        // DF-201: Enter WindowKeyScope BEFORE `token_not_editable_receipt`
        // attempts `AXFocused = true` on an element_token target so AppKit
        // accepts focus in a non-key window (e.g. inactive KakaoTalk chat).
        let token_key_scope = if element_guard.is_some()
            && !delivery_mode.is_foreground()
            && !under_lock
            && matches!(keyboard_policy, BackgroundKeyboardPolicy::Allowed)
        {
            match acquire_scoped_key_lease_with_evidence(
                pid,
                window_id,
                batch_key_lease.clone(),
                keep_for_next_step,
            )
            .await
            {
                Ok(scope) => scope,
                Err(refusal) => return refusal,
            }
        } else {
            None
        };
        // TOKEN rule: after the gate, attempt focus and refuse a text-role
        // element that shows no editing evidence (handoff 3.7).
        let token_receipt = if let (Some((guard, _)), Some(wid)) = (&element_guard, window_id) {
            match super::not_editable::token_not_editable_receipt(pid, guard.as_ptr(), wid).await {
                Ok(receipt) => Some(receipt),
                Err(refusal) => return refusal,
            }
        } else {
            None
        };

        // ── px form: focus by pixel-click, then type into the focused element ──
        // Pass x,y (no element_token) for an *element px action*: pixel-click the
        // field to give the Chromium/Electron renderer the real keyboard focus the
        // AX path can't, then fall through to the focused-element type path (which
        // escalates AX → CGEvent and lands once focused). Reuses ClickTool's exact
        // coordinate translation + delivery_mode, so it lands on the same pixel a
        // px-click would.
        if let (true, Some(wid), true) = (under_lock, window_id, used_pixel_focus) {
            return super::locked_pixel_refusal(pid, wid);
        }
        // A background px insert makes the window key before the focus click
        // and keeps it so through delivery, as press_key and hotkey do: the
        // focus read-back then reads this window's focused element, and the
        // keys reach the field it confirmed. The delivery's own key scope
        // finds the window already key.
        let _px_key_scope = if used_pixel_focus
            && !delivery_mode.is_foreground()
            && !under_lock
            && matches!(keyboard_policy, BackgroundKeyboardPolicy::Allowed)
        {
            match acquire_key_scope_with_evidence(pid, window_id).await {
                Ok(scope) => scope,
                Err(refusal) => {
                    return super::not_editable::account_focus_receipt(refusal, token_receipt)
                }
            }
        } else {
            None
        };
        if let (Some(cx), Some(cy)) = (px, py) {
            // The px form has no exact element for a semantic-only write; when
            // the keyboard rung is refused, refuse before the focus click too.
            if let BackgroundKeyboardPolicy::SemanticOnly(ref refusal) = keyboard_policy {
                let wid = window_id.expect("gate ran only with window_id");
                return super::background_refusal_result(pid, wid, refusal);
            }
            let from_zoom = args
                .get("from_zoom")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let sensitive_before_px =
                cua_driver_core::snapshot_compaction::current_global_sensitive_field();
            let focus_receipt = match super::focus_by_pixel(
                &self.state,
                pid,
                window_id,
                cx,
                cy,
                delivery_mode.is_foreground(),
                args.opt_str("session"),
                args.opt_str("_session_id"),
                from_zoom,
                _mutation_lease.as_ref(),
                super::prior_from_key_scope(_px_key_scope.as_ref()),
                true,
            )
            .await
            {
                Ok(receipt) => receipt,
                Err(e) => return e,
            };
            px_sensitive_hit = cua_driver_core::snapshot_compaction::sensitive_hit_from_transition(
                sensitive_before_px.as_ref(),
                cua_driver_core::snapshot_compaction::current_global_sensitive_field(),
            );
            px_receipt = Some(focus_receipt);
            // Verify the focus the click produced before typing: if it
            // landed on a non-editing cell, no text is sent and the result
            // reports the focus action truthfully.
            if !super::not_editable::focused_cell_allows_typing(pid, window_id).await {
                return super::not_editable::not_editable_result(
                    "the element focused by the click is not being edited; no text was sent."
                        .into(),
                    focus_receipt,
                );
            }
            // element_index stays None → the type path below writes to the now-
            // focused element via the CGEvent (key_events) rung.
        }

        if let (Some((element, _)), Some(wid)) = (element_guard.as_ref(), window_id) {
            let center_guard = element.clone();
            if let Ok((Some((screen_x, screen_y)), target_rect)) =
                latency::spawn_action_blocking(move || unsafe {
                    let el = center_guard.as_ptr() as AXUIElementRef;
                    (
                        crate::ax::bindings::element_screen_center(el),
                        crate::ax::bindings::element_screen_rect(el),
                    )
                })
                .await
            {
                let cursor_key = super::cursor_tools::resolve_cursor_key(&args);
                crate::cursor::overlay::send_command(
                    cursor_key.clone(),
                    cursor_overlay::OverlayCommand::PinAbove(wid as u64),
                );
                crate::cursor::overlay::animate_cursor_to_target(
                    cursor_key.clone(),
                    screen_x,
                    screen_y,
                    target_rect,
                )
                .await;
                self.state
                    .cursor_registry
                    .update_position(&cursor_key, screen_x, screen_y);
            }
        }
        // Untargeted text still gives a named session visible feedback: its
        // remembered position, or the window centre on the first action.
        if element_guard.is_none() && !used_pixel_focus {
            super::cursor_tools::position_keyboard_cursor(&self.state, &args, window_id, None)
                .await;
        }
        let text_clone = text.clone();
        let char_count = text.chars().count();
        let mut prior = prior_for_receipt(token_receipt);
        prior = combine_prior(prior, prior_for_receipt(px_receipt));
        if let Some(scope) = &token_key_scope {
            prior = prior_for_key_entry(prior, scope.entry());
        }
        if let Some(scope) = &_px_key_scope {
            prior = prior_for_key_entry(prior, scope.entry());
        }

        // ── Focus-suppression wrap (Swift WindowChangeDetector + FocusGuard) ──
        // Typing into a field can trigger autocomplete popovers or
        // Chrome/Safari's "Save Password?" prompt, both of which open
        // helper windows. Wrap so callers see them in the result suffix
        // and the wildcard suppressor catches reflex activations.
        let prior_front = apps::frontmost_pid();
        let snapshot = WindowChangeDetector::snapshot(prior_front);

        // Terminal-emulator short-circuit: when the target pid belongs
        // to a known terminal (Ghostty / Terminal.app / iTerm2 / …), the
        // AX value-set is silently dropped — see crate::terminal docs.
        // Skip the AX path entirely so the caller never sees the
        // "success but nothing typed" symptom.
        let is_terminal_target = crate::terminal::is_terminal_pid(pid);

        let blocking_policy = keyboard_policy.clone();
        let prompt = PromptInput::from_args(&args);
        let native_guard = element_guard.clone();
        let result = focus_guard::with_focus_suppressed(
            Some(pid),
            prior_front,
            "type_text.AXSelectedText",
            || async move {
                latency::spawn_action_blocking(move || {
                    let _native_guard = native_guard;
                    let focused_sensitive_hit = if !used_pixel_focus {
                        probe_sensitive_typing_target(pid, window_id, element_ptr)
                    } else {
                        None
                    };
                    let delivery = crate::input::keyboard::with_type_budget(type_budget_ms, || {
                        type_text_blocking_with_batch(
                            pid,
                            &text_clone,
                            element_ptr,
                            delay_ms,
                            is_terminal_target,
                            KeyboardRoute {
                                delivery_mode,
                                window_id,
                                keyboard_policy: blocking_policy,
                                explicit_target: element_ptr.is_some() || used_pixel_focus,
                                key_window_confirmed: false,
                                replace,
                                force_key_events: replace,
                                chromium_native_candidate,
                                prior,
                                focused_key_route: !delivery_mode.is_foreground()
                                    && element_ptr.is_some()
                                    && crate::input::skylight::is_focus_without_raise_available(),
                                focus_just_acquired: token_receipt
                                    == Some(super::not_editable::FocusDispatch::SentAx),
                                prompt,
                                under_lock,
                            },
                            batch_key_lease,
                            keep_for_next_step,
                            token_key_scope,
                        )
                    });
                    (delivery, focused_sensitive_hit)
                })
                .await
            },
        )
        .await;

        let changes = super::finish_window_observation(snapshot).await;

        let (result, focused_sensitive_hit) = match result {
            Ok((delivery, sensitive_hit)) => (Ok(delivery), sensitive_hit),
            Err(error) => (Err(error), None),
        };
        let sensitive_hit = px_sensitive_hit.or(focused_sensitive_hit);

        // Unwrap the delivery envelope: a structured refusal means no
        // actuator ran and the caller gets the exact reason.
        let result = match result {
            Ok(Ok(TypeTextDelivery::Refused(refusal))) => {
                let wid = window_id.expect("background refusals require a window target");
                let result = super::not_editable::account_focus_receipt(
                    super::background_refusal_result(pid, wid, &refusal),
                    token_receipt,
                );
                return super::not_editable::account_focus_receipt(result, px_receipt);
            }
            Ok(Ok(TypeTextDelivery::SynthesisRefused {
                path,
                refusal,
                ax_attempt,
            })) => {
                let result = super::not_editable::account_focus_receipt(
                    synthesis_refusal_result(path, &refusal, ax_attempt),
                    token_receipt,
                );
                return super::not_editable::account_focus_receipt(result, px_receipt);
            }
            Ok(Ok(
                delivery @ (TypeTextDelivery::Typed(_) | TypeTextDelivery::LineWithoutReturn(_)),
            )) => Ok(Ok(completed_delivery(delivery)
                .expect("a typed or line-without-return delivery is completed"))),
            Ok(Ok(TypeTextDelivery::InvalidArguments(reason))) => {
                return super::invalid_arguments(reason)
            }
            Ok(Err(error)) => Ok(Err(error)),
            Err(error) => Err(error),
        };

        let result = match result {
            Ok(Ok((outcome, line_without_return))) => completed_text_result_full(
                outcome,
                line_without_return,
                char_count,
                used_pixel_focus,
                crate::browser::electron_js::ElectronJs::is_electron(pid),
                is_terminal_target,
                under_lock,
                element_ptr,
                &changes.result_suffix(),
            ),
            Ok(Err(e)) => {
                if let Some(exhausted) =
                    e.downcast_ref::<crate::input::keyboard::TypeBudgetExhausted>()
                {
                    type_budget_exhausted_result(*exhausted, delivery_mode.is_foreground(), false)
                } else {
                    text_delivery_failure("type_text failed", &e)
                }
            }
            Err(e) => ToolResult::error(format!(
                "Text worker failed: {e}; delivery is unknown. Read fresh state before retrying."
            ))
            .with_structured(serde_json::json!({"effect": "unverifiable", "verified": false}))
            .with_disposition(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP),
        };
        // Any refusal after a delivered focus action carries its receipt.
        let result = super::not_editable::account_focus_receipt(result, token_receipt);
        let mut result = super::not_editable::account_focus_receipt(result, px_receipt);
        attach_type_text_sensitive_observation(&mut result, sensitive_hit.as_ref());
        result
    }
}

/// Probe the target or currently focused AX element using value-free metadata
/// (`AXRole`, `AXSubrole`, `AXIdentifier`; never `AXValue`) to classify secure
/// text fields before typing.
fn probe_sensitive_typing_target(
    pid: i32,
    window_id: Option<u32>,
    element_ptr: Option<(usize, Option<usize>)>,
) -> Option<cua_driver_core::snapshot_compaction::SensitiveHitObservation> {
    if let Some((ptr, _)) = element_ptr {
        return unsafe {
            super::click::observe_ax_sensitive_element(ptr as AXUIElementRef, window_id)
        };
    }
    let focused = match window_id {
        Some(wid) => unsafe { crate::ax::exact_target::focused_element_in_window(pid, wid) },
        None => unsafe { focused_element_of_pid(pid) },
    };
    let Some(el) = focused else {
        cua_driver_core::snapshot_compaction::observe_global_sensitive_hit(None);
        return None;
    };
    let observation = unsafe { super::click::observe_ax_sensitive_element(el, window_id) };
    unsafe { CFRelease(el as _) };
    observation
}

fn attach_type_text_sensitive_observation(
    result: &mut ToolResult,
    observation: Option<&cua_driver_core::snapshot_compaction::SensitiveHitObservation>,
) {
    if let Some(structured) = result.structured_content.as_mut() {
        cua_driver_core::snapshot_compaction::attach_sensitive_field_event(structured, observation);
    }
}

/// The outcome of a delivery an actuator completed, and whether it is a
/// single-line submit's line that landed without its Return (never a
/// retryable partial); `None` for invalid arguments or a refusal.
fn completed_delivery(delivery: TypeTextDelivery) -> Option<(TypeTextOutcome, bool)> {
    match delivery {
        TypeTextDelivery::Typed(outcome) => Some((outcome, false)),
        TypeTextDelivery::LineWithoutReturn(outcome) => Some((outcome, true)),
        TypeTextDelivery::InvalidArguments(_)
        | TypeTextDelivery::Refused(_)
        | TypeTextDelivery::SynthesisRefused { .. } => None,
    }
}

/// The next step a browser-tab result names when its AXValue read-back is not
/// proof that the DOM saw the text. The typed browser tools attach to Chromium
/// only; Safari and Firefox refuse `get_browser_state`, so they take the px form.
const BROWSER_TAB_NEXT_STEP: &str = "In a Chromium tab check it with get_browser_state, then type \
     with browser_type if it did not land; in Safari, Firefox or an embedded web view use the px \
     form (x,y) once the screenshot shows it missing.";

/// The reason the `page` escalation gives for browser web content: `page` only
/// reads, so acting on a Chromium tab goes through the typed browser tools and
/// Safari or Firefox through the px form.
const BROWSER_TAB_ESCALATION_REASON: &str = "Browser web content — AXValue read-back cannot prove \
     that the DOM observed the input (and AX type_text on a contenteditable is racy). Confirm via \
     the screenshot or, in Chromium, get_browser_state first; if the text did not land, type it \
     with browser_type (mode insert_text first; keystrokes if a rich-text editor such as Draft.js, \
     Lexical or Slate discards the insert), or in Safari and Firefox with the px form (x,y).";

/// The hint for a line that landed without its Return. The dispatch seam keeps
/// a hint the tool set, so its generic "read before typing again" never applies.
/// A Return whose post failed may still have been sent, so pressing it waits on
/// a read of the field.
const LINE_WITHOUT_RETURN_HINT: &str = "The line is in the field; do not type it again. To submit \
     it, read the field first: if it still holds the line unsubmitted and has focus, press Return \
     with press_key.";

/// The result of a delivered text outcome. A shortfall is a retryable partial,
/// except a single-line submit whose line landed without its Return: repeating
/// the call would insert the line again (wp1c review).
#[cfg(test)]
fn completed_text_result(
    outcome: TypeTextOutcome,
    line_without_return: bool,
    char_count: usize,
    used_pixel_focus: bool,
    electron: bool,
    suffix: &str,
) -> ToolResult {
    completed_text_result_full(
        outcome,
        line_without_return,
        char_count,
        used_pixel_focus,
        electron,
        false,
        false,
        None,
        suffix,
    )
}

#[allow(clippy::too_many_arguments)]
fn completed_text_result_full(
    outcome: TypeTextOutcome,
    line_without_return: bool,
    char_count: usize,
    used_pixel_focus: bool,
    electron: bool,
    is_terminal_target: bool,
    under_lock: bool,
    element_ptr: Option<(usize, Option<usize>)>,
    suffix: &str,
) -> ToolResult {
    if !line_without_return
        && outcome
            .delivered_chars
            .is_some_and(|n| n > 0 && n < char_count)
    {
        let delivered_chars = outcome.delivered_chars.unwrap_or_default();
        let mut result = ToolResult::error(format!(
            "type_text incomplete: delivered {delivered_chars} of {char_count} character(s){}; retry only the remaining suffix",
            outcome.detail
        ))
        .with_structured(serde_json::json!({
            "code": "type_text_incomplete",
            "path": outcome.path,
            "effect": "partial",
            "requested_chars": char_count,
            "delivered_chars": delivered_chars,
            "retryable": true,
            "retry_from_character": delivered_chars,
        }));
        if outcome.path == PATH_AX {
            result = result.with_disposition(cua_driver_contract::ErrorDisposition::DELIVERED);
        }
        return result;
    }
    type_text_outcome_result_full(
        outcome,
        char_count,
        used_pixel_focus,
        electron,
        is_terminal_target,
        under_lock,
        element_ptr,
        suffix,
        line_without_return,
    )
}

#[cfg(test)]
fn type_text_outcome_result(
    outcome: TypeTextOutcome,
    char_count: usize,
    used_pixel_focus: bool,
    electron: bool,
    suffix: &str,
    line_without_return: bool,
) -> ToolResult {
    type_text_outcome_result_full(
        outcome,
        char_count,
        used_pixel_focus,
        electron,
        false,
        false,
        None,
        suffix,
        line_without_return,
    )
}

#[allow(clippy::too_many_arguments)]
fn type_text_outcome_result_full(
    outcome: TypeTextOutcome,
    char_count: usize,
    used_pixel_focus: bool,
    electron: bool,
    is_terminal_target: bool,
    under_lock: bool,
    element_ptr: Option<(usize, Option<usize>)>,
    suffix: &str,
    line_without_return: bool,
) -> ToolResult {
    let TypeTextOutcome {
        detail,
        path,
        verified,
        delivered_chars,
        web_area,
    } = outcome;
    // SURFACE-AWARE VERIFICATION. On any web-content surface —
    // Chromium/WebKit/Electron — AXValue is not independent renderer
    // evidence. It can report a changed value after either an AX write
    // or synthesized keystrokes while the renderer/DOM still observes
    // no edit (the Slack-search AND Chrome-on-X false-confirms). Detect
    // this at the ELEMENT level (an `AXWebArea` ancestor) so it covers
    // every browser + Electron uniformly, yet a browser's OWN native
    // chrome (address bar, toolbar) stays trusted. Probe ONLY when a
    // path with AXValue-only verification would otherwise confirm, so
    // native types and already-unverified deliveries pay nothing.
    let web_area = ((verified || path == PATH_AX) && path_has_untrusted_web_readback(path))
        .then_some(web_area);
    let target_is_web_content = web_area
        .is_some_and(|classification| target_readback_is_untrusted(classification, electron));
    let verification = surface_verification(path, verified, target_is_web_content);
    let verified = verification.verified;
    let untrusted_web_readback =
        verification.untrusted_web_readback || (path == PATH_AX && target_is_web_content);
    let web_rung = advises_web_rung(untrusted_web_readback, is_terminal_target);
    let electron_web_content = web_rung && electron;
    let (unconfirmed_note, foreground_next) = unconfirmed_advice(path, is_terminal_target);

    let suspected_noop =
        !verified && !line_without_return && char_count > 0 && delivered_chars == Some(0);

    // `verified:false` means the driver could not confirm the text
    // landed (Electron AX echo, unreadable AXValue on Catalyst, or a
    // CGEvent rung the app may have dropped). Don't dress that as a
    // confirmed insert — tell the agent to look, and point at the
    // right next rung.
    let (mark, note): (std::borrow::Cow<'static, str>, String) = if verified {
        ("✅ Inserted".into(), String::new())
    } else if suspected_noop {
        (
            format!("⚠️ Suspected no-op (0/{char_count} char(s) landed)").into(),
            if web_rung || target_is_web_content {
                " The field value remained unchanged after typing. Retry with delivery_mode:\"foreground\" only if the user allows the window to come forward, or verify via screenshot.".to_owned()
            } else {
                format!(" The field value remained unchanged after typing.{unconfirmed_note}")
            },
        )
    } else if line_without_return {
        // Both instructions lead, ahead of the char count and the variable
        // detail (field title, document note, error text), so a run_steps step
        // message capped at 300 characters keeps them; the Return advice
        // matches LINE_WITHOUT_RETURN_HINT.
        (
            "📨 Inserted the line, Return not confirmed — do not repeat type_text, which would insert \
             it again; to submit, read the field first: if it still holds the line unsubmitted and \
             has focus, press Return with press_key. Inserted"
                .into(),
            String::new(),
        )
    } else if web_rung {
        let web = web_area == Some(WebAreaClassification::WebContent);
        let next_step = if electron_web_content && used_pixel_focus {
            "The pixel-focus rung already ran, so do not repeat it; verify the \
             result via the screenshot."
        } else if web {
            BROWSER_TAB_NEXT_STEP
        } else {
            "Check the text in a fresh read of the window."
        };
        let surface = if web {
            "Web content (Chromium / WebKit / Electron): its AXValue read-back is not \
             independent proof that the renderer/DOM observed the input."
        } else {
            "The window's focused element could not be read, so the AXValue read-back \
             cannot be tied to the target window."
        };
        // The read-first rule, its condition and the next step lead, ahead of
        // the char count and the variable detail (field title, document note),
        // so run_steps' 300-character step message keeps them whole (the
        // browser step is the only place a Safari or Firefox caller learns the
        // px route) and never a write without its condition.
        (
            format!(
                "📨 Sent (unverified): read the field, and type again only if the text is missing. \
                 {next_step}"
            )
            .into(),
            format!(" {surface}"),
        )
    } else {
        ("📨 Sent (unverified)".into(), unconfirmed_note.to_owned())
    };
    let note = if under_lock {
        super::UNDER_LOCK_NOTE.to_owned()
    } else {
        note
    };
    let commit_unproven = uncommitted_binding_target(element_ptr, target_is_web_content);
    let commit_note = if commit_unproven {
        " The app takes this field's value at end-of-edit, which type_text does not deliver: press Tab or Return, or use set_value."
    } else {
        ""
    };
    ToolResult::text(format!(
        "{mark} {char_count} char(s){detail}.{note}{commit_note}{}",
        suffix
    ))
    .with_structured({
        // `effect` mirrors `verified`'s read-back tri-state: a TRUSTED
        // positive read-back is "confirmed"; an observed unchanged value
        // (0 characters landed) is "suspected_noop"; an unreadable AXValue
        // or untrusted web echo is "unverifiable".
        let mut s = serde_json::json!({
            "path": path,
            "characters": char_count,
            "requested_chars": char_count,
            "verified": verified,
            "effect": if verified {
                "confirmed"
            } else if suspected_noop {
                "suspected_noop"
            } else {
                "unverifiable"
            },
        });
        if commit_unproven {
            s["committed"] =
                serde_json::json!(cua_driver_contract::ActionCommit::Unproven.as_wire());
        }
        if !untrusted_web_readback || suspected_noop {
            if let Some(delivered_chars) = delivered_chars {
                s["delivered_chars"] = serde_json::json!(delivered_chars);
            }
        }
        if line_without_return {
            // The line is in the field: any escalation would send it again.
            // The next step is a Return via press_key (see the note above).
            s["hint"] = serde_json::json!(LINE_WITHOUT_RETURN_HINT);
        } else if web_rung {
            // Web-content AXValue read-back. A real browser TAB → read it
            // with get_browser_state, then browser_type if the text did not
            // land (`page` only reads); an embedded web view (Electron, no
            // CDP) → the element px action. It's a renderer/DOM-focus
            // problem, never a foreground one.
            let escalation = match web_readback_next_rung(electron_web_content, used_pixel_focus) {
                Some("px") => Some((
                    "px",
                    "Electron web view — AXValue read-back cannot prove \
                     that the renderer observed the input. Confirm via the \
                     screenshot; if it didn't land, re-type with the \
                     element px action (x,y to pixel-focus the field, then \
                     type).",
                )),
                Some("page") => Some(("page", BROWSER_TAB_ESCALATION_REASON)),
                _ => None,
            };
            if let Some((recommended, reason)) = escalation {
                s["escalation"] = serde_json::json!({
                    "recommended": recommended,
                    "reason": reason,
                });
            }
        } else if !verified && foreground_next && !under_lock {
            s["escalation"] = serde_json::json!({
                "recommended": "foreground",
                "reason": "background insert could not be confirmed — \
                           re-call with delivery_mode:\"foreground\" if a \
                           screenshot shows the text didn't land."
            });
        }
        if under_lock {
            s["locked_input"] = true.into();
        }
        s
    })
}

/// The error result for a failed text delivery. A paste that failed after its
/// Cmd+V went out may already be in the field: it says so as
/// Structured partial result when `type_budget_ms` expires mid-string.
pub(crate) fn type_budget_exhausted_result(
    exhausted: crate::input::keyboard::TypeBudgetExhausted,
    foreground: bool,
    desktop: bool,
) -> ToolResult {
    use cua_driver_core::action_record::{
        ActionEffect, ActionEvidence, ActionExecutionRecord, ActionTransport, ActualDelivery,
        EvidenceKind, RequestedDelivery,
    };
    let transport = if desktop || foreground {
        ActionTransport::MacosCgEventHid
    } else {
        ActionTransport::MacosCgEventPid
    };
    let requested = if desktop || foreground {
        RequestedDelivery::Foreground
    } else {
        RequestedDelivery::Background
    };
    let actual = if desktop || foreground {
        ActualDelivery::Foreground
    } else {
        ActualDelivery::Background
    };
    let record = ActionExecutionRecord::builder(ActionEffect::Partial, transport, requested)
        .actual_delivery(actual)
        .delivered_count(exhausted.chars_delivered as u32)
        .evidence(ActionEvidence {
            kind: EvidenceKind::NativeApiResult,
            detail: format!(
                "typing budget of {} ms expired after {} character(s) were delivered",
                exhausted.budget_ms, exhausted.chars_delivered
            ),
        })
        .build()
        .expect("type_budget_exhausted partial record is valid");
    ToolResult::error(format!(
        "type_text halted: typing budget of {} ms exhausted after delivering {} character(s). \
         Read fresh state before typing the remainder.",
        exhausted.budget_ms, exhausted.chars_delivered
    ))
    .with_structured(serde_json::json!({
        "code": "type_budget_exhausted",
        "effect": "partial",
        "dispatched": exhausted.chars_delivered > 0,
        "chars_delivered": exhausted.chars_delivered,
        "delivered_count": exhausted.chars_delivered,
        "type_budget_ms": exhausted.budget_ms,
    }))
    .with_action_record(record)
}

/// `effect:"unverifiable"`, so the caller reads the field before typing again.
pub(crate) fn text_delivery_failure(prefix: &str, error: &anyhow::Error) -> ToolResult {
    if let Some(refusal) = crate::focus_arbiter::user_typing_tool_result(error) {
        return refusal;
    }
    if let Some(exhausted) = error.downcast_ref::<crate::input::keyboard::TypeBudgetExhausted>() {
        return type_budget_exhausted_result(*exhausted, false, false);
    }
    if let Some(refusal) = crate::input::escape_abort::tool_result(error) {
        return refusal;
    }
    if let Some(refusal) = crate::security_prompt::tool_result(error) {
        return refusal;
    }
    let message = format!("{prefix}: {error:#}");
    if let Some(abort) = error.downcast_ref::<TextFocusAbort>() {
        return ToolResult::error(message).with_structured(serde_json::json!({
            "code": "key_delivery_uncertain", "effect": "unverifiable", "retryable": false,
            "characters_sent": abort.sent, "focus_confirmed": false,
        }));
    }
    if let Some(write) = error.downcast_ref::<TextWriteError>() {
        let effect = if write.chain.no_input() {
            "refused"
        } else {
            "unverifiable"
        };
        let mut result = ToolResult::error(message).with_structured(serde_json::json!({
            "path": "ax", "effect": effect, "verified": false,
        }));
        if let Some(disposition) = write.chain.error_disposition(
            cua_driver_core::mutation::Postcondition::Indeterminate,
            false,
        ) {
            result = result.with_disposition(disposition);
        }
        return result;
    }
    if let Some(scope) = error.downcast_ref::<TextScopeError>() {
        let effect = if scope.chain.no_input() {
            "refused"
        } else {
            "unverifiable"
        };
        let mut result = ToolResult::error(message).with_structured(serde_json::json!({
            "code": super::WINDOW_NOT_KEY, "effect": effect, "keys_sent": false,
        }));
        if let Some(disposition) = scope.chain.error_disposition(
            cua_driver_core::mutation::Postcondition::Indeterminate,
            false,
        ) {
            result = result.with_disposition(disposition);
        }
        return result;
    }
    if let Some(abort) = error.downcast_ref::<crate::input::keyboard::PasteSequenceAbort>() {
        let restored = match abort.clipboard_restored {
            crate::input::keyboard::PasteRestoration::Unknown => "unknown",
            crate::input::keyboard::PasteRestoration::Restored => "restored",
            crate::input::keyboard::PasteRestoration::SkippedConcurrentChange => {
                "skipped_concurrent_change"
            }
            crate::input::keyboard::PasteRestoration::Failed => "failed",
        };
        return ToolResult::error(message).with_structured(serde_json::json!({
            "code": "paste_focus_changed", "paste_sent": false,
            "characters_sent": abort.posted, "clipboard_restored": restored,
            "effect": "unverifiable",
            "retryable": false,
        }));
    }
    if let Some(uncertain) = error.downcast_ref::<crate::input::keyboard::KeyDeliveryUncertain>() {
        return ToolResult::error(format!(
            "{message}. Read the field before typing or submitting again."
        ))
        .with_structured(serde_json::json!({
            "code": "key_delivery_uncertain", "effect": "unverifiable", "retryable": false,
            "characters_sent": uncertain.posted(),
        }));
    }
    match error.downcast_ref::<crate::input::keyboard::PasteMayHaveLanded>() {
        Some(paste) => ToolResult::error(format!(
            "{message}. Read the field before typing the text again."
        ))
        .with_structured(serde_json::json!({
            "code": "paste_may_have_landed",
            "effect": "unverifiable",
            "clipboard_restored": paste.clipboard_restored(),
            "retryable": false,
        })),
        None => ToolResult::error(message),
    }
}

const BOUNDARY_SETTLE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);
const BOUNDARY_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(15);

#[derive(Debug, thiserror::Error)]
#[error("focus could not be confirmed after text delivery")]
struct TextFocusAbort {
    sent: usize,
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct TextWriteError {
    message: String,
    chain: cua_driver_core::mutation::ChainResult,
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct TextScopeError {
    message: String,
    chain: cua_driver_core::mutation::ChainResult,
}

// ── Blocking implementation ───────────────────────────────────────────────────

/// Which delivery path was taken. Surfaced as `structuredContent.path`
/// on success.
const PATH_AX: &str = "ax";
const PATH_KEY_EVENTS: &str = "key_events";
const PATH_KEY_EVENTS_FG: &str = "key_events_fg";

// The daemon transport has a 150-second reply deadline. Character synthesis
// is synchronous and costs at least one 8ms key-down gap plus either the
// requested delay or an 8ms key-up gap per character. Keep the complete
// scheduled synthesis sleeps + read-back estimate within 100 seconds, reserving
// 20 seconds for event construction/posting, routing, focus assistance,
// queueing, response serialization, and transport.
// Atomic AX writes are deliberately excluded: their cost does not scale per
// character and a single write remains the preferred route for large text.
const SYNTHESIS_BUDGET_MS: u64 = 100_000;
const KEY_DOWN_GAP_MS: u64 = crate::input::keyboard::DEFAULT_KEY_GAP.as_millis() as u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextDeliveryRoute {
    AtomicAx,
    UnicodeSynthesis,
    PhysicalSynthesis,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SynthesisRefusal {
    requested_chars: usize,
    estimated_duration_ms: u64,
    per_character_ms: u64,
    max_chunk_chars: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AxAttempt {
    NotAttempted,
    #[cfg(test)]
    Rejected,
    Unverifiable,
}

impl AxAttempt {
    fn as_str(self) -> &'static str {
        match self {
            Self::NotAttempted => "not_attempted",
            #[cfg(test)]
            Self::Rejected => "rejected",
            Self::Unverifiable => "unverifiable",
        }
    }
}

fn synthesis_preflight(
    route: TextDeliveryRoute,
    requested_chars: usize,
    delay_ms: u64,
) -> Option<SynthesisRefusal> {
    if route == TextDeliveryRoute::AtomicAx {
        return None;
    }
    let per_character_ms = match route {
        TextDeliveryRoute::AtomicAx => unreachable!(),
        // PID-routed and desktop Unicode paths post one key-down and one
        // key-up, sleeping 8ms after the down and max(delay, 8) after the up.
        TextDeliveryRoute::UnicodeSynthesis => {
            KEY_DOWN_GAP_MS.saturating_add(delay_ms.max(KEY_DOWN_GAP_MS))
        }
        // Physical HID may need Shift down/up around each printable key. Use
        // that four-event worst case for a payload-independent safe bound.
        TextDeliveryRoute::PhysicalSynthesis => 24u64.saturating_add(delay_ms.max(8)),
    };
    let drain_ms = DELIVERY_DRAIN_TIMEOUT.as_millis() as u64;
    let estimated_duration_ms = (requested_chars as u64)
        .saturating_mul(per_character_ms)
        .saturating_add(drain_ms);
    if estimated_duration_ms <= SYNTHESIS_BUDGET_MS {
        return None;
    }
    let max_chunk_chars = SYNTHESIS_BUDGET_MS
        .saturating_sub(drain_ms)
        .checked_div(per_character_ms)
        .unwrap_or_default() as usize;
    Some(SynthesisRefusal {
        requested_chars,
        estimated_duration_ms,
        per_character_ms,
        max_chunk_chars,
    })
}

fn synthesis_refusal_result(
    path: &'static str,
    refusal: &SynthesisRefusal,
    ax_attempt: AxAttempt,
) -> ToolResult {
    let effect = if ax_attempt == AxAttempt::Unverifiable {
        "indeterminate"
    } else {
        "refused"
    };
    let retryable = ax_attempt != AxAttempt::Unverifiable;
    let escalation = if retryable {
        serde_json::json!({
            "recommended": "chunk",
            "reason": format!(
                "Character synthesis would exceed the bounded transport-safe budget. Retry in chunks of at most {} characters at this delay.",
                refusal.max_chunk_chars
            )
        })
    } else {
        serde_json::json!({
            "recommended": "verify_state",
            "reason": "The atomic AX attempt could not be observed. Re-read the target before deciding whether any suffix remains; do not retry blindly."
        })
    };
    let mut structured = serde_json::json!({
        "code": "type_text_synthesis_budget_exceeded",
        "path": path,
        "effect": effect,
        "requested_chars": refusal.requested_chars,
        "estimated_duration_ms": refusal.estimated_duration_ms,
        "synthesis_budget_ms": SYNTHESIS_BUDGET_MS,
        "per_character_ms": refusal.per_character_ms,
        "max_chunk_chars": refusal.max_chunk_chars,
        "synthesized_chars": 0,
        "atomic_ax_effect": ax_attempt.as_str(),
        "retryable": retryable,
        "escalation": escalation,
    });
    if ax_attempt != AxAttempt::Unverifiable {
        structured["delivered_chars"] = serde_json::json!(0);
        structured["retry_from_character"] = serde_json::json!(0);
    }
    let message = if retryable {
        format!(
            "type_text refused character synthesis before emitting character events: {} characters require an estimated {}ms at {}ms per character, exceeding the {}ms budget; retry in chunks of at most {} characters",
            refusal.requested_chars,
            refusal.estimated_duration_ms,
            refusal.per_character_ms,
            SYNTHESIS_BUDGET_MS,
            refusal.max_chunk_chars,
        )
    } else {
        format!(
            "type_text did not synthesize character events because {} characters require an estimated {}ms, exceeding the {}ms budget; the preceding atomic AX attempt was unverifiable, so re-read the target before retrying",
            refusal.requested_chars, refusal.estimated_duration_ms, SYNTHESIS_BUDGET_MS,
        )
    };
    ToolResult::error(message).with_structured(structured)
}

fn uncommitted_binding_target(
    element_ptr: Option<(usize, Option<usize>)>,
    web_content: bool,
) -> bool {
    if web_content {
        return false;
    }
    let Some((ptr, _)) = element_ptr else {
        return false;
    };
    let element = ptr as AXUIElementRef;
    let role = unsafe { copy_string_attr(element, "AXRole") }.unwrap_or_default();
    let subrole = unsafe { copy_string_attr(element, "AXSubrole") }.unwrap_or_default();
    super::set_value::is_binding_target_role(&role, &subrole)
}

fn path_has_untrusted_web_readback(path: &str) -> bool {
    path == PATH_AX || path == PATH_KEY_EVENTS || path == PATH_KEY_EVENTS_FG
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SurfaceVerification {
    verified: bool,
    untrusted_web_readback: bool,
}

fn surface_verification(
    path: &str,
    verified: bool,
    target_is_web_content: bool,
) -> SurfaceVerification {
    let untrusted_web_readback =
        verified && target_is_web_content && path_has_untrusted_web_readback(path);
    SurfaceVerification {
        verified: verified && !untrusted_web_readback,
        untrusted_web_readback,
    }
}

/// A terminal never gets a web rung's retype advice, even when its read-back is web content.
fn advises_web_rung(untrusted_web_readback: bool, is_terminal_target: bool) -> bool {
    untrusted_web_readback && !is_terminal_target
}

fn unconfirmed_advice(path: &str, is_terminal_target: bool) -> (&'static str, bool) {
    if is_terminal_target {
        (
            " — a terminal may not echo what it reads (a password prompt), so neither the \
             screen nor a screenshot can confirm it; do not type the text again.",
            false,
        )
    } else if path == PATH_KEY_EVENTS_FG {
        (" — driver could not confirm; verify via screenshot.", false)
    } else {
        (
            " — driver could not confirm the text landed; verify via screenshot, and re-call \
             with delivery_mode:\"foreground\" if it didn't.",
            true,
        )
    }
}

fn web_readback_next_rung(is_electron: bool, used_pixel_focus: bool) -> Option<&'static str> {
    match (is_electron, used_pixel_focus) {
        (true, true) => None,
        (true, false) => Some("px"),
        (false, _) => Some("page"),
    }
}

fn valid_chromium_native_submission(text: &str) -> bool {
    let body = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .or_else(|| text.strip_suffix('\r'));
    body.is_some_and(|body| !body.contains(['\n', '\r', '\t']))
}

/// Default `delay_ms`: per-character pacing. Zero selects batched key events
/// (see `keyboard::type_text_batched`), which a native field can take only
/// the first character of; upstream (#6884) pairs its zero default with a
/// retype of the undelivered tail, which GOAT does not adopt (it would resend
/// after an unconfirmed delivery), so the default stays paced.
const DEFAULT_DELAY_MS: u64 = 30;

const DELIVERY_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
const DELIVERY_DRAIN_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(5);
/// How long kitty's echo of an AXValue insert is awaited. Only a focused
/// kitty shows it, so the wait is short.
const AX_VALUE_ECHO_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(300);

/// Keyboard-rung policy for one window-addressed background insert, decided
/// once by the pure exact-target core before any input is posted.
#[derive(Clone, Debug)]
enum BackgroundKeyboardPolicy {
    /// The full ladder may run: foreground requests, pid-only targets, and
    /// window targets whose exact keyboard delivery is proven (singleton
    /// same-pid destination).
    Allowed,
    /// Only the semantic AX write on the proven exact element may run. The
    /// process-scoped CGEvent rung is refused with this refusal — carried so
    /// the exact reason is returned if the AX write does not land.
    SemanticOnly(BackgroundRefusal),
}

/// Delivery envelope for `type_text_blocking`: either an actuator ran
/// (`Typed`), or the exact-target decision refused before any event was
/// posted (`Refused`) and the caller must return the structured refusal.
enum TypeTextDelivery {
    Typed(TypeTextOutcome),
    /// A single-line submit whose line was proven inserted but whose Return
    /// was not pressed (see [`SubmitStep::LineWithoutReturn`]).
    LineWithoutReturn(TypeTextOutcome),
    InvalidArguments(String),
    Refused(BackgroundRefusal),
    SynthesisRefused {
        path: &'static str,
        refusal: SynthesisRefusal,
        ax_attempt: AxAttempt,
    },
}

/// Decide the keyboard policy for a window-addressed background `type_text`.
///
/// Gathers fresh exact-target facts once and asks the pure core:
/// - `InsertText` executes → the full ladder is `Allowed`;
/// - `InsertText` refused but the caller addressed an exact element whose
///   ancestry is proven and semantic AX executes → `SemanticOnly`;
/// - otherwise the structured refusal result is returned and no input of any
///   kind (including a px focus click) may be sent.
async fn background_keyboard_policy(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    locked_input: bool,
) -> Result<
    (
        super::BackgroundMutationLease,
        BackgroundKeyboardPolicy,
        bool,
    ),
    ToolResult,
> {
    use cua_driver_core::background_input::{
        decide_background_input, decide_background_input_under_lock, BackgroundAction,
        BackgroundInputDecision, ExactWindowTarget,
    };
    let lease = super::acquire_background_mutation(pid).await;
    if element_ptr.is_some_and(|ptr| !element_in_requested_window(pid, window_id, ptr)) {
        return Err(super::background_refusal_result(
            pid,
            window_id,
            &BackgroundRefusal {
                code: "element_outside_target_window",
                reason: "the addressed text element is not in the requested window or its exact sheet ancestry; no text was sent".to_owned(),
                advice: Some("get_window_state"),
            },
        ));
    }
    let element_guard =
        element_ptr.map(|ptr| unsafe { crate::ax::snapshot::RetainedElement::retain(ptr) });
    let facts_window_id = element_ptr
        .filter(|ptr| element_in_requested_window(pid, window_id, *ptr))
        .map(|ptr| gate_window_id_for_element(ptr, window_id))
        .unwrap_or(window_id);
    let facts = match latency::spawn_action_blocking(move || {
        let element_ptr = element_guard.as_ref().map(|guard| guard.as_ptr());
        crate::ax::exact_target::gather_background_facts(pid, facts_window_id, element_ptr)
    })
    .await
    {
        Ok(facts) => facts,
        Err(error) => {
            return Err(ToolResult::error(format!(
                "Could not gather exact-target facts for pid {pid} window {window_id}: {error}"
            )));
        }
    };
    let target = ExactWindowTarget {
        pid,
        window_id: facts_window_id,
    };
    // The exact window is made key for the key post (see
    // `super::post_keys_to_window`), so a sibling window is not ambiguous.
    let action =
        if element_ptr.is_some() && crate::input::skylight::is_focus_without_raise_available() {
            BackgroundAction::ExactWindowKeysFocused
        } else {
            super::window_keyboard_action(BackgroundAction::InsertText)
        };
    let decision = if locked_input {
        decide_background_input_under_lock(target, &facts, action)
    } else {
        decide_background_input(target, &facts, action)
    };
    match decision {
        BackgroundInputDecision::Execute { .. } => Ok((
            lease,
            BackgroundKeyboardPolicy::Allowed,
            locked_input && facts.screen_locked,
        )),
        BackgroundInputDecision::Refuse(refusal) => {
            let semantic_available = element_ptr.is_some()
                && decide_background_input(target, &facts, BackgroundAction::AxSemantic)
                    .is_execute();
            if semantic_available {
                Ok((
                    lease,
                    BackgroundKeyboardPolicy::SemanticOnly(refusal),
                    false,
                ))
            } else {
                Err(super::background_refusal_result(pid, window_id, &refusal))
            }
        }
    }
}

struct TypeTextOutcome {
    detail: String,
    path: &'static str,
    verified: bool,
    /// Exact when AX exposed the target value. `None` means delivery could not
    /// be observed, so the existing unverifiable contract remains in force.
    delivered_chars: Option<usize>,
    /// Surface classification of the retained receiver, captured for the
    /// outer result projection so a later focus move cannot change trust.
    web_area: WebAreaClassification,
}

fn withheld_ax_insert_outcome(
    role: &str,
    title: &str,
    document: crate::document_edit::DocumentEdited,
    web_area: WebAreaClassification,
) -> TypeTextOutcome {
    TypeTextOutcome {
        detail: format!(
            " via AX write into {role} \"{title}\"; the value could not be safely read{}",
            document.note()
        ),
        path: PATH_AX,
        verified: false,
        delivered_chars: None,
        web_area,
    }
}

fn reported(outcome: (bool, Option<usize>), count_untrusted: bool) -> (bool, Option<usize>) {
    let (verified, delivered) = outcome;
    (verified, delivered.filter(|_| verified || !count_untrusted))
}

fn replacement_readable(
    replace: bool,
    before: &crate::ax::write_outcome::ValueRead,
) -> anyhow::Result<()> {
    if replace && *before == crate::ax::write_outcome::ValueRead::Withheld {
        anyhow::bail!("replace:true requires a readable AXValue before mutation; no replacement payload was sent");
    }
    Ok(())
}

// Preserve the replacement sequence in one place so the native route and
// deterministic tests observe the same write, readback and document mark.
struct TextWriteContext {
    settable: crate::ax::write_outcome::Settable,
    prior: cua_driver_core::mutation::PriorInput,
}

fn replace_ax_with(
    attribute: &str,
    before: &str,
    text: &str,
    context: TextWriteContext,
    send: impl FnOnce() -> i32,
    mark: impl FnOnce() -> crate::document_edit::DocumentEdited,
    verify: impl FnOnce() -> (bool, Option<usize>),
) -> anyhow::Result<(bool, Option<usize>, crate::document_edit::DocumentEdited)> {
    use crate::ax::write_outcome::{native_write_outcome, NativeWriteKind, Settable};
    use cua_driver_core::mutation::{ChainResult, WriteOutcome};
    let call_ran = context.settable != Settable::No;
    let err = if call_ran { send() } else { kAXErrorSuccess };
    let outcome = native_write_outcome(
        NativeWriteKind::SetAttribute,
        call_ran,
        &context.settable,
        err,
    );
    let chain =
        ChainResult::from_recorded(vec![outcome], context.prior).expect("one replacement setter");
    if outcome != WriteOutcome::Delivered {
        return Err(TextWriteError { message: format!("AXUIElementSetAttributeValue({attribute}) was not confirmed (native error {err}, called={call_ran}); no retry was sent"), chain }.into());
    }
    let (verified, delivered) = verify();
    let document = if before != text && verified {
        mark()
    } else {
        crate::document_edit::DocumentEdited::NotADocument
    };
    Ok((verified, delivered, document))
}

fn replacement_document_after_verification(
    verified: bool,
    before: &str,
    text: &str,
    document: crate::document_edit::DocumentEdited,
    status: impl FnOnce() -> crate::document_edit::DocumentEdited,
) -> crate::document_edit::DocumentEdited {
    if !verified && before != text {
        status()
    } else {
        document
    }
}

enum InsertRead {
    Unsupported,
    Withheld { error: i32 },
    Readable { error: i32, value: Option<String> },
}

fn send_ax_insert_and_read(
    before_withheld: bool,
    send: impl FnOnce() -> i32,
    read: impl FnOnce() -> crate::ax::write_outcome::ValueRead,
) -> InsertRead {
    let error = send();
    let value = read();
    if before_withheld || value == crate::ax::write_outcome::ValueRead::Withheld {
        InsertRead::Withheld { error }
    } else {
        InsertRead::Readable {
            error,
            value: value.text(),
        }
    }
}

fn insert_ax_write(
    before_withheld: bool,
    context: TextWriteContext,
    send: impl FnOnce() -> i32,
    read: impl FnOnce() -> crate::ax::write_outcome::ValueRead,
) -> Result<InsertRead, TextWriteError> {
    use crate::ax::write_outcome::{native_write_outcome, NativeWriteKind, Settable};
    use cua_driver_core::mutation::{ChainResult, WriteOutcome};
    if context.settable == Settable::No {
        let outcome = native_write_outcome(
            NativeWriteKind::SetAttribute,
            false,
            &context.settable,
            kAXErrorSuccess,
        );
        let _chain =
            ChainResult::from_recorded(vec![outcome], context.prior).expect("one insert setter");
        return Ok(InsertRead::Unsupported);
    }
    let observation = send_ax_insert_and_read(before_withheld, send, read);
    let error = match &observation {
        InsertRead::Withheld { error } | InsertRead::Readable { error, .. } => *error,
        InsertRead::Unsupported => unreachable!("the setter was called"),
    };
    let outcome = native_write_outcome(
        NativeWriteKind::SetAttribute,
        true,
        &context.settable,
        error,
    );
    let chain =
        ChainResult::from_recorded(vec![outcome], context.prior).expect("one insert setter");
    if outcome != WriteOutcome::Delivered {
        return Err(TextWriteError { message: format!("AXSelectedText returned error {error}; insertion was not confirmed and no retry was sent"), chain });
    }
    Ok(observation)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TypedProgress {
    Complete,
    Partial(usize),
    Unchanged,
    Unverifiable,
}

fn foreground_settle_ms(pid: i32, frontmost_pid: Option<i32>) -> u64 {
    if frontmost_pid == Some(pid) {
        20
    } else {
        200
    }
}

/// Read-back verification for a keystroke rung: did the typed text actually land?
///
/// `before`/`after` are `AXValue` read from the target field before and after
/// the keystrokes. Only `Complete` positively confirms the text landed:
/// - unreadable `after` (`None`) → `Unverifiable` (Catalyst case; the agent
///   must confirm via screenshot).
/// - `after` contains the complete text → `Complete`; a terminal needs a copy
///   beyond those in `before`.
/// - empty input text → trivially `Complete`.
///
/// Otherwise classify an observable insertion without mistaking a prefix for
/// complete delivery. A positive length delta is an exact delivered-character
/// count for insert-at-cursor typing; it is capped at the request size
/// defensively. Apps that normalize input (smart quotes, autocomplete) may fail
/// the substring/length test even though something landed — we report it as
/// unverified rather than erroring, so the agent can still confirm.
fn typed_progress(
    before: Option<&str>,
    after: Option<&str>,
    text: &str,
    terminal_copies: Option<usize>,
) -> TypedProgress {
    if text.is_empty() {
        return TypedProgress::Complete;
    }
    let Some(after) = after else {
        return TypedProgress::Unverifiable;
    };
    let shown = match terminal_copies {
        Some(copies) => Some(after) != before && after.matches(text).count() > copies,
        None => after.contains(text),
    };
    if shown {
        return TypedProgress::Complete;
    }
    // Enter, Tab and Return are not characters a field keeps: they submit,
    // move focus, or reset the field (a spreadsheet Name Box jumps and
    // rewrites itself). A read-back after them says nothing about how many
    // characters landed, so a shortfall must not be reported as partial
    // delivery that the caller then retries.
    if text.contains(['\n', '\r', '\t']) {
        return TypedProgress::Unverifiable;
    }
    let Some(before) = before else {
        return TypedProgress::Unverifiable;
    };
    let delivered = after
        .chars()
        .count()
        .saturating_sub(before.chars().count())
        .min(text.chars().count());
    if delivered == 0 {
        TypedProgress::Unchanged
    } else {
        TypedProgress::Partial(delivered)
    }
}

fn ax_insert_progress(
    before: Option<&str>,
    after: Option<&str>,
    text: &str,
    selection: Option<(usize, usize)>,
    bound: bool,
) -> TypedProgress {
    use cua_driver_core::mutation::{
        compare, expected_after, Action, Before, Observed, Postcondition,
    };
    if !bound {
        return TypedProgress::Unverifiable;
    }
    let range = match selection {
        Some((start, len)) => match start.checked_add(len) {
            Some(end) => Some(start..end),
            None => return TypedProgress::Unverifiable,
        },
        None => None,
    };
    if let Some(value) = before {
        let units: Vec<u16> = value.encode_utf16().collect();
        match &range {
            Some(range)
                if range.start <= range.end
                    && range.end <= units.len()
                    && String::from_utf16(&units[..range.start]).is_ok()
                    && String::from_utf16(&units[range.end..]).is_ok() => {}
            None if value.is_empty() => {}
            _ => return TypedProgress::Unverifiable,
        }
    }
    if before.is_some() && before == after {
        return TypedProgress::Unchanged;
    }
    let expected = expected_after(
        Action::TypeText(text),
        Before::Value {
            value: before,
            selection: range.clone(),
        },
    );
    match compare(&expected, Observed::Value(after), false) {
        Postcondition::Confirmed => TypedProgress::Complete,
        Postcondition::Unchanged => TypedProgress::Unchanged,
        Postcondition::Subset => {
            let Some((original, current)) = before.zip(after) else {
                return TypedProgress::Unverifiable;
            };
            let range = range.unwrap_or(0..0);
            let units: Vec<u16> = original.encode_utf16().collect();
            let Some(prefix_units) = units.get(..range.start) else {
                return TypedProgress::Unverifiable;
            };
            let Some(suffix_units) = units.get(range.end..) else {
                return TypedProgress::Unverifiable;
            };
            let (Ok(prefix), Ok(suffix)) = (
                String::from_utf16(prefix_units),
                String::from_utf16(suffix_units),
            ) else {
                return TypedProgress::Unverifiable;
            };
            let Some(inserted) = current
                .strip_prefix(&prefix)
                .and_then(|s| s.strip_suffix(&suffix))
            else {
                return TypedProgress::Unverifiable;
            };
            TypedProgress::Partial(inserted.chars().count())
        }
        Postcondition::Indeterminate | Postcondition::Unavailable(_) => TypedProgress::Unverifiable,
    }
}

fn document_after_ax_insert(
    progress: TypedProgress,
    mark: impl FnOnce() -> crate::document_edit::DocumentEdited,
) -> crate::document_edit::DocumentEdited {
    if progress == TypedProgress::Complete {
        mark()
    } else {
        crate::document_edit::DocumentEdited::NotADocument
    }
}

/// The text before a final Return, when the text is one line plus that Return
/// and the role is a single-line field. Such a field cannot hold a newline, so
/// the Return can only mean submit.
fn single_line_submit_body<'a>(role: &str, text: &'a str) -> Option<&'a str> {
    if !matches!(role, "AXTextField" | "AXSearchField" | "AXComboBox") {
        return None;
    }
    let body = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix(['\n', '\r']))?;
    (!body.is_empty() && !body.contains(['\n', '\r', '\t'])).then_some(body)
}

/// Why the insert of a single-line submit was not proven, so its Return was
/// not sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubmitWithhold {
    /// The field read back unchanged.
    FieldUnchanged,
    /// Only part of the line read back.
    PartialInsert,
    /// The read-back cannot prove the line landed in this field: unreadable,
    /// web content, or a target not bound to the requested window.
    InsertNotProven,
}

impl SubmitWithhold {
    fn of(progress: TypedProgress) -> Self {
        match progress {
            TypedProgress::Unchanged => Self::FieldUnchanged,
            TypedProgress::Partial(_) => Self::PartialInsert,
            TypedProgress::Complete | TypedProgress::Unverifiable => Self::InsertNotProven,
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::FieldUnchanged => "the field did not change",
            Self::PartialInsert => "only part of the line read back",
            Self::InsertNotProven => "the insert could not be proven for this field",
        }
    }
}

/// What the background AX rung reports for a single-line submit (#7352 port).
#[derive(Debug, PartialEq, Eq)]
enum SubmitStep {
    /// Not a single-line submit: the rung's ordinary outcomes apply.
    NotASubmit,
    /// The line was proven inserted and its Return was pressed.
    Submitted {
        /// The field did not hold focus and a focus write was sent first.
        focused_first: bool,
    },
    /// The line was proven inserted but its Return was not pressed: the field
    /// did not hold focus, or the key post failed. Not an error a caller would
    /// retry, since that would insert the line again.
    LineWithoutReturn { suffix: String },
    /// The insert itself was not proven, so no Return was sent; the ordinary
    /// partial or unconfirmed outcome applies.
    InsertNotProven(SubmitWithhold),
}

/// Decide and run the Return of a single-line submit. The Return is a
/// pid-routed key that reaches whichever field holds focus, so it goes out only
/// after the insert is proven (`Complete`, which needs a bound target) and
/// `focus` confirms the written field holds keyboard focus. `focus` answers
/// `(confirmed, focus_write_sent)`; neither closure runs for a text that is
/// not a submit or whose insert was not proven.
fn submit_step(
    submit_body: Option<&str>,
    progress: TypedProgress,
    focus: impl FnOnce() -> (bool, bool),
    press_return: impl FnOnce() -> anyhow::Result<()>,
) -> SubmitStep {
    if submit_body.is_none() {
        return SubmitStep::NotASubmit;
    }
    if progress != TypedProgress::Complete {
        return SubmitStep::InsertNotProven(SubmitWithhold::of(progress));
    }
    let (confirmed, focus_sent) = focus();
    if !confirmed {
        let sent = if focus_sent {
            " (a focus write was sent)"
        } else {
            ""
        };
        return SubmitStep::LineWithoutReturn {
            suffix: format!(
                "; Return was not sent because the field does not hold keyboard focus{sent}"
            ),
        };
    }
    match press_return() {
        Ok(()) => SubmitStep::Submitted {
            focused_first: focus_sent,
        },
        Err(error) => SubmitStep::LineWithoutReturn {
            suffix: format!("; pressing Return failed ({error}), so it may not have been sent"),
        },
    }
}

/// Read the focused/target field's `AXValue`, for before/after read-back.
/// Re-fetches the focused element each call when no explicit element is given
/// (cheap, and focus is stable across our own keystrokes).
fn read_axvalue(
    pid: i32,
    element_ptr_and_idx: Option<(usize, Option<usize>)>,
) -> crate::ax::write_outcome::ValueRead {
    use crate::ax::write_outcome::{read_value_if_allowed, ValueObs, ValueRead};
    if let Some((ptr, _)) = element_ptr_and_idx {
        read_value_if_allowed(
            &mut crate::ax::label_reader::NativeLabelReader,
            ptr as AXUIElementRef,
        )
    } else if let Some(el) = unsafe { focused_element_of_pid(pid) } {
        let v = read_value_if_allowed(&mut crate::ax::label_reader::NativeLabelReader, el);
        unsafe {
            CFRelease(el as _);
        }
        v
    } else {
        ValueRead::Allowed(ValueObs::Missing)
    }
}

/// Window-bound variant of [`read_axvalue`]: when no explicit element is
/// addressed and a `window_id` is known, the focused element is used ONLY when
/// its ancestry provably resolves to that exact window. A sibling window's
/// focused field must never supply before/after evidence for the requested
/// target — an unprovable focus reads as `None` (unverifiable), never as
/// sibling data. Without a window the legacy pid-global read applies.
fn read_axvalue_bound(
    pid: i32,
    element_ptr_and_idx: Option<(usize, Option<usize>)>,
    window_id: Option<u32>,
) -> Option<String> {
    read_axvalue_bound_classified(pid, element_ptr_and_idx, window_id).text()
}

fn read_axvalue_bound_classified(
    pid: i32,
    element_ptr_and_idx: Option<(usize, Option<usize>)>,
    window_id: Option<u32>,
) -> crate::ax::write_outcome::ValueRead {
    use crate::ax::write_outcome::{read_value_if_allowed, ValueObs, ValueRead};
    if element_ptr_and_idx.is_some() {
        return read_axvalue(pid, element_ptr_and_idx);
    }
    match window_id {
        Some(wid) => unsafe {
            let Some(el) = crate::ax::exact_target::focused_element_in_window(pid, wid) else {
                return ValueRead::Allowed(ValueObs::Missing);
            };
            let v = read_value_if_allowed(&mut crate::ax::label_reader::NativeLabelReader, el);
            CFRelease(el as _);
            v
        },
        None => read_axvalue(pid, None),
    }
}

/// True when the addressed (or focused) AX element sits inside a web-content
/// subtree — an `AXWebArea` ancestor. That covers every Chromium / WebKit /
/// Electron rendered surface (Chrome, Safari, Slack, VS Code, X's compose box…),
/// where an AX write is echoed back through `AXValue` while the renderer/DOM
/// never observes it — so an AX read-back "confirm" there is a shim echo. A
/// browser's OWN native chrome (address bar, toolbar) has no `AXWebArea`
/// ancestor, so it stays trusted. Walks a bounded ancestor chain; each
/// `AXParent` copy is released, and it stops at the window/app boundary.
/// The element's ancestry was read to its window and has no web area: only
/// then is an AXValue read-back evidence of the insert.
pub(super) fn target_is_proven_native(pid: i32, element_ptr: usize, window_id: u32) -> bool {
    classify_target_web_area(pid, Some((element_ptr, None)), Some(window_id))
        == WebAreaClassification::NonWebContent
}

pub(super) fn target_in_web_area(
    pid: i32,
    element_ptr_and_idx: Option<(usize, Option<usize>)>,
    window_id: Option<u32>,
) -> bool {
    web_readback_is_untrusted(classify_target_web_area(
        pid,
        element_ptr_and_idx,
        window_id,
    ))
}

/// Native AX focus is sufficient only when the complete ancestry proves that
/// the target is outside web content. An incomplete walk must use the checked
/// pointer route (or refuse) rather than promoting an AX focus echo to proof.
pub(super) fn target_requires_pointer_focus(
    pid: i32,
    element_ptr_and_idx: Option<(usize, Option<usize>)>,
    window_id: Option<u32>,
) -> bool {
    classify_target_web_area(pid, element_ptr_and_idx, window_id)
        != WebAreaClassification::NonWebContent
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WebAreaClassification {
    WebContent,
    NonWebContent,
    Incomplete,
    WindowFocusUnavailable,
}

pub(super) fn web_readback_is_untrusted(classification: WebAreaClassification) -> bool {
    matches!(
        classification,
        WebAreaClassification::WebContent | WebAreaClassification::WindowFocusUnavailable
    )
}

fn target_readback_is_untrusted(classification: WebAreaClassification, _is_electron: bool) -> bool {
    classification != WebAreaClassification::NonWebContent
}

pub(super) fn classify_target_web_area(
    pid: i32,
    element_ptr_and_idx: Option<(usize, Option<usize>)>,
    window_id: Option<u32>,
) -> WebAreaClassification {
    use crate::ax::bindings::AXUIElementCopyAttributeValue;
    use core_foundation::base::{CFTypeRef, TCFType};
    use core_foundation::string::CFString;
    unsafe {
        // Start element: the addressed one (borrowed — do NOT release) or the
        // focused element (owned — must release when done). A window-addressed
        // request may only classify from the window's OWN focused element; a
        // pid-global focused element can belong to a same-process sibling and
        // sibling state must never vouch for the target. When window-bound
        // reacquisition fails, fail closed: report web content (untrusted
        // read-back) rather than trusting an unproven surface.
        let (start, start_owned) = match element_ptr_and_idx {
            Some((ptr, _)) => (ptr as AXUIElementRef, false),
            None => match window_id {
                Some(wid) => match crate::ax::exact_target::focused_element_in_window(pid, wid) {
                    Some(el) => (el, true),
                    None => return WebAreaClassification::WindowFocusUnavailable,
                },
                None => match focused_element_of_pid(pid) {
                    Some(el) => (el, true),
                    None => return WebAreaClassification::NonWebContent,
                },
            },
        };
        let parent_attr = CFString::new("AXParent");
        let mut cur = start;
        let mut cur_owned = start_owned;
        let mut classification = WebAreaClassification::Incomplete;
        for _ in 0..40 {
            match copy_string_attr(cur, "AXRole").as_deref() {
                Some("AXWebArea") => {
                    classification = WebAreaClassification::WebContent;
                    break;
                }
                // No web area lives above the window/app root — stop.
                Some("AXWindow") | Some("AXApplication") => {
                    classification = WebAreaClassification::NonWebContent;
                    break;
                }
                None => break,
                _ => {}
            }
            let mut parent: CFTypeRef = std::ptr::null_mut();
            let err =
                AXUIElementCopyAttributeValue(cur, parent_attr.as_concrete_TypeRef(), &mut parent);
            if cur_owned {
                CFRelease(cur as CFTypeRef);
            }
            if err != kAXErrorSuccess || parent.is_null() {
                cur = std::ptr::null_mut();
                cur_owned = false;
                break;
            }
            cur = parent as AXUIElementRef;
            cur_owned = true;
        }
        if cur_owned && !cur.is_null() {
            CFRelease(cur as CFTypeRef);
        }
        classification
    }
}

/// True when the window's own focused element is an editable field that sits
/// OUTSIDE the page's `AXWebArea` — the browser's native chrome (omnibox,
/// find bar). A paste or typed chord aimed at "the page" would land there.
/// Conservative: unknown focus, a non-editable role, or any AX failure is
/// `false`, so an unprobeable browser is never refused.
pub(super) fn window_focus_is_browser_chrome_field(pid: i32, window_id: u32) -> bool {
    unsafe {
        let Some(el) = crate::ax::exact_target::focused_element_in_window(pid, window_id) else {
            return false;
        };
        let role = copy_string_attr(el, "AXRole");
        CFRelease(el as _);
        if !matches!(
            role.as_deref(),
            Some("AXTextField") | Some("AXComboBox") | Some("AXSearchField")
        ) {
            return false;
        }
    }
    matches!(
        classify_target_web_area(pid, None, Some(window_id)),
        WebAreaClassification::NonWebContent
    )
}

/// Whether `pid` is a web browser whose omnibox and pages the foreground
/// typing rung must activate fully (see the browser branch of the rung).
pub(super) fn is_browser_pid(pid: i32) -> bool {
    let bundle_id = apps::bundle_id_for_pid(pid).unwrap_or_default();
    crate::browser::browser_js::BrowserJs::supports(&bundle_id) || is_chromium_identity(&bundle_id)
}

/// Whether `pid` runs a Chromium renderer: a Chrome-family browser or an
/// Electron app.
pub(super) fn is_chromium_embedder(pid: i32) -> bool {
    let bundle_id = apps::bundle_id_for_pid(pid).unwrap_or_default();
    is_chromium_identity(&bundle_id) || crate::browser::electron_js::ElectronJs::is_electron(pid)
}

pub(crate) fn is_chromium_identity(bundle_id: &str) -> bool {
    bundle_id
        .to_ascii_lowercase()
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|token| {
            matches!(
                token,
                "chrome" | "chromium" | "brave" | "edgemac" | "vivaldi" | "opera" | "thorium"
            )
        })
}

const SELECTED_RANGE: &str = "AXSelectedTextRange";

/// Copy an attribute's raw value (+1 retained), whatever its type.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef`; the caller releases the
/// returned value.
unsafe fn copy_raw_attr(
    element: AXUIElementRef,
    name: &str,
) -> Option<core_foundation::base::CFTypeRef> {
    use core_foundation::{base::TCFType, string::CFString};
    let attr = CFString::new(name);
    let mut value: core_foundation::base::CFTypeRef = std::ptr::null();
    let err = crate::ax::bindings::AXUIElementCopyAttributeValue(
        element,
        attr.as_concrete_TypeRef(),
        &mut value,
    );
    (err == kAXErrorSuccess && !value.is_null()).then_some(value)
}

/// Set an attribute to a raw value previously read with [`copy_raw_attr`].
///
/// # Safety
///
/// `element` and `value` must be valid for the duration of the call.
unsafe fn set_raw_attr(
    element: AXUIElementRef,
    name: &str,
    value: core_foundation::base::CFTypeRef,
) -> i32 {
    use core_foundation::{base::TCFType, string::CFString};
    let attr = CFString::new(name);
    crate::ax::bindings::AXUIElementSetAttributeValue(element, attr.as_concrete_TypeRef(), value)
}

fn restore_range_with(
    settable: crate::ax::write_outcome::Settable,
    prior: cua_driver_core::mutation::PriorInput,
    send: impl FnOnce() -> i32,
) -> Result<(), TextWriteError> {
    use crate::ax::write_outcome::{native_write_outcome, NativeWriteKind};
    use cua_driver_core::mutation::{ChainResult, WriteOutcome};
    let error = send();
    let outcome = native_write_outcome(NativeWriteKind::SetAttribute, true, &settable, error);
    let chain =
        ChainResult::from_recorded(vec![outcome], prior).expect("one restored range setter");
    if outcome == WriteOutcome::Delivered {
        Ok(())
    } else {
        Err(TextWriteError {
            message: format!(
                "restoring AXSelectedTextRange returned error {error}; no text was sent"
            ),
            chain,
        })
    }
}

/// After an activation, wait until WindowServer has kept `window_id`'s
/// process front for [`FRONT_SETTLE_STABLE`], bounded by
/// [`FRONT_SETTLE_TIMEOUT`]. Returns whether it settled.
fn await_front_settled(pid: i32, window_id: u32) -> bool {
    let deadline = std::time::Instant::now() + FRONT_SETTLE_TIMEOUT;
    let mut since: Option<std::time::Instant> = None;
    loop {
        let now = std::time::Instant::now();
        if crate::input::skylight::front_process_matches(pid, window_id) == Some(true) {
            if now.duration_since(*since.get_or_insert(now)) >= FRONT_SETTLE_STABLE {
                return true;
            }
        } else {
            since = None;
        }
        if now >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

const FRONT_SETTLE_STABLE: std::time::Duration = std::time::Duration::from_millis(250);
const FRONT_SETTLE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);

/// The receiver a keystroke rung types into: the process, its requested
/// window, and the retained element (with its snapshot index) when known.
#[derive(Clone, Copy)]
struct KeyReceiver {
    pid: i32,
    window_id: Option<u32>,
    element: Option<(usize, Option<usize>)>,
}

/// What the keystroke rung sends and how it paces the first key.
#[derive(Clone, Copy)]
struct KeyTextRequest<'a> {
    text: &'a str,
    delay_ms: u64,
    /// First-keystroke settle; the foreground rung passes a positive value.
    settle_ms: u64,
    replace: bool,
    /// A Chromium native field submission: type the body, then one Return.
    single_terminal_return: bool,
    /// Terminal targets confirm only a new copy of `text` not already in scrollback.
    is_terminal_target: bool,
}

/// Proofs required immediately before the first key is posted.
#[derive(Clone, Copy)]
struct KeyFocusChecks {
    /// Require CFEqual app focus plus the matching key window on the receiver.
    exact_focus: bool,
    /// A window-only or pixel receiver: re-run the editing-cell check after
    /// the first-key settle, because activation can end an editing session.
    recheck_editability_after_settle: bool,
    prior: cua_driver_core::mutation::PriorInput,
    focus_already_written: bool,
    exact_keys_window: Option<u32>,
}

fn key_delivery_allowed(sibling_focused: bool, exact_target_focused: bool) -> bool {
    !sibling_focused && exact_target_focused
}

fn focus_write_with(
    settable: crate::ax::write_outcome::Settable,
    prior: cua_driver_core::mutation::PriorInput,
    send: impl FnOnce() -> i32,
) -> Result<(), TextWriteError> {
    use crate::ax::write_outcome::{native_write_outcome, NativeWriteKind};
    use cua_driver_core::mutation::{ChainResult, WriteOutcome};
    let error = send();
    let outcome = native_write_outcome(NativeWriteKind::SetAttribute, true, &settable, error);
    let chain = ChainResult::from_recorded(vec![outcome], prior).expect("one focus setter");
    if outcome == WriteOutcome::Delivered {
        Ok(())
    } else {
        Err(TextWriteError {
            message: format!("AXFocused returned error {error}; no text was sent"),
            chain,
        })
    }
}

/// Type via CGEvent keystrokes at the current insertion point, then verify by
/// read-back against `before`. `type_text` is deliberately non-idempotent:
/// it must never clear an existing value merely because AX cannot read that
/// value back.
fn cgevent_type_verified(
    receiver: KeyReceiver,
    request: KeyTextRequest<'_>,
    before: Option<&str>,
    checks: KeyFocusChecks,
) -> anyhow::Result<(
    bool,
    Option<usize>,
    bool,
    crate::document_edit::DocumentEdited,
)> {
    cgevent_type_verified_with(
        receiver,
        request,
        before,
        checks,
        &crate::input::keyboard::type_text_with_delay,
        &|pid| crate::input::keyboard::press_key(pid, "return", &[]),
    )
}

fn cgevent_type_verified_with(
    receiver: KeyReceiver,
    request: KeyTextRequest<'_>,
    before: Option<&str>,
    checks: KeyFocusChecks,
    send_text: &dyn Fn(i32, &str, u64) -> anyhow::Result<()>,
    send_return: &dyn Fn(i32) -> anyhow::Result<()>,
) -> anyhow::Result<(
    bool,
    Option<usize>,
    bool,
    crate::document_edit::DocumentEdited,
)> {
    let KeyReceiver {
        pid,
        window_id,
        element: element_ptr_and_idx,
    } = receiver;
    let KeyTextRequest {
        text,
        delay_ms,
        settle_ms,
        replace,
        single_terminal_return,
        is_terminal_target,
    } = request;
    let KeyFocusChecks {
        exact_focus: focused_key_route,
        recheck_editability_after_settle,
        mut prior,
        focus_already_written,
        exact_keys_window,
    } = checks;
    if replace {
        let (ptr, _) = element_ptr_and_idx.ok_or_else(|| {
            anyhow::anyhow!("replace:true requires an exact window-bound text element")
        })?;
        let element = ptr as AXUIElementRef;
        let role = unsafe { copy_string_attr(element, "AXRole") }.unwrap_or_default();
        let subrole = unsafe { copy_string_attr(element, "AXSubrole") }.unwrap_or_default();
        if !replacement_text_role_allowed(&role, &subrole) {
            anyhow::bail!(
                "replace:true requires an editable non-secure text role, not {role}/{subrole}"
            )
        }
    }
    // A sent focus write is a separate mutation; never repeat it after an
    // uncertain return or merely because a subsequent focus read is stale.
    if let Some((ptr, _)) = element_ptr_and_idx.filter(|_| !focus_already_written) {
        let settable =
            unsafe { crate::ax::write_outcome::query_settable(ptr as AXUIElementRef, "AXFocused") };
        focus_write_with(settable, prior, || {
            crate::input::ax_actions::focus_element_raw(ptr)
        })?;
        prior = cua_driver_core::mutation::PriorInput::MayHaveDelivered;
    }
    let web_delivery = element_ptr_and_idx.is_some()
        && classify_target_web_area(pid, element_ptr_and_idx, window_id)
            != WebAreaClassification::NonWebContent;
    if web_delivery {
        let (ptr, _) = element_ptr_and_idx.expect("web delivery requires an exact element");
        let wid = window_id.ok_or_else(|| {
            anyhow::anyhow!("web text delivery requires an exact window and element")
        })?;
        click_element_center_for_focus_checked(pid, wid, ptr, settle_ms > 0)?;
        if !element_has_exact_app_focus(pid, wid, ptr) {
            anyhow::bail!(
                "the web target did not become the application's focused element after its verified pointer click; no text was sent"
            )
        }
    }
    if focused_key_route && !web_delivery {
        let (ptr, _) = element_ptr_and_idx.expect("focused key route requires an element");
        let wid = window_id.ok_or_else(|| {
            anyhow::anyhow!("an addressed key target requires an exact window; no text was sent")
        })?;
        if !element_has_exact_app_focus(pid, wid, ptr) {
            anyhow::bail!(
                "the addressed element is not the application's focused element in window {wid}; no text was sent"
            )
        }
    }
    let secure_latch = super::key_delivery_guard::SecureInputLatch::new(
        crate::input::keyboard::secure_event_input_active(),
    );
    let boundary_probe = || {
        let probe = super::key_delivery_guard::BoundaryProbe::sample(
            pid,
            read_axvalue_bound_classified(pid, element_ptr_and_idx, window_id).text(),
        );
        secure_latch.observe(probe.secure_input());
        probe
    };
    let confirm_text_focus =
        |wid: Option<u32>, before: super::key_delivery_guard::BoundaryProbe| {
            let deadline = std::time::Instant::now() + BOUNDARY_SETTLE_TIMEOUT;
            let processed = super::key_delivery_guard::await_boundary(
                &before,
                &boundary_probe,
                super::key_delivery_guard::BoundaryProbe::shows_boundary_since,
                || {
                    if std::time::Instant::now() >= deadline {
                        return false;
                    }
                    std::thread::sleep(BOUNDARY_POLL_INTERVAL);
                    true
                },
            );
            if !processed {
                return super::key_delivery_guard::FocusConfirmation::Unprocessed;
            }
            let window_matches = match wid {
                Some(wid) => !crate::input::skylight::sibling_window_focused(pid, wid),
                None => boundary_probe().keeps_window_of(&before),
            };
            secure_latch.observe(crate::input::keyboard::secure_event_input_active());
            super::key_delivery_guard::classify_focus_confirmation(
                pid,
                Some(pid),
                window_matches,
                secure_latch.turned_on(),
            )
        };
    let send_guarded_text = |payload: &str, more_follows: bool| -> anyhow::Result<()> {
        if let Some(wid) = exact_keys_window.or_else(|| element_ptr_and_idx.and(window_id)) {
            let prior_sent = std::cell::Cell::new(0usize);
            let crossed_boundary = std::cell::Cell::new(false);
            let (sent, abort) = super::key_delivery_guard::drive_key_segments(
                payload,
                more_follows,
                &boundary_probe,
                |before| {
                    let focus = confirm_text_focus(Some(wid), before);
                    if focus == super::key_delivery_guard::FocusConfirmation::Confirmed {
                        crossed_boundary.set(true);
                    }
                    focus
                },
                |segment, first| {
                    let may_send = || {
                        key_delivery_allowed(
                            crate::input::skylight::sibling_window_focused(pid, wid),
                            crossed_boundary.get()
                                || element_ptr_and_idx.is_none_or(|(ptr, _)| {
                                    element_has_exact_app_focus(pid, wid, ptr)
                                }),
                        )
                    };
                    let result = if web_delivery {
                        crate::input::keyboard::type_text_web_while_with_paste(
                            pid, segment, delay_ms, may_send, first,
                        )
                    } else if first {
                        crate::input::keyboard::type_text_while(pid, segment, delay_ms, may_send)
                    } else {
                        crate::input::keyboard::type_text_while_with_paste(
                            pid, segment, delay_ms, may_send, false,
                        )
                    };
                    let sent = result.map_err(|error| {
                        crate::input::keyboard::offset_posted(error, prior_sent.get())
                    })?;
                    prior_sent.set(prior_sent.get() + sent);
                    Ok::<usize, anyhow::Error>(sent)
                },
            )?;
            if abort.is_some() {
                return Err(TextFocusAbort { sent }.into());
            }
            if sent < payload.chars().count() {
                if !crossed_boundary.get()
                    && element_ptr_and_idx
                        .is_some_and(|(ptr, _)| !element_has_exact_app_focus(pid, wid, ptr))
                {
                    return Err(crate::input::keyboard::key_construction_error(
                        anyhow::anyhow!("the exact target lost focus; no further text was sent"),
                        sent,
                    ));
                }
                return Err(crate::input::keyboard::key_construction_error(
                    crate::input::skylight::sibling_focus_refusal(pid, wid, sent > 0),
                    sent,
                ));
            }
            Ok(())
        } else if super::key_delivery_guard::has_checked_boundary(payload, more_follows) {
            let prior_sent = std::cell::Cell::new(0usize);
            let anchor = std::cell::Cell::new(None::<Option<(u32, u32)>>);
            let (sent, abort) = super::key_delivery_guard::drive_key_segments(
                payload,
                more_follows,
                &boundary_probe,
                |before| {
                    let window = before.window();
                    let focus = confirm_text_focus(window_id, before);
                    if focus == super::key_delivery_guard::FocusConfirmation::Confirmed {
                        anchor.set(Some(window));
                    }
                    focus
                },
                |unit, _| {
                    let sent = match anchor.get() {
                        None => send_text(pid, unit, delay_ms).map(|()| unit.chars().count()),
                        Some(window) => crate::input::keyboard::type_text_while_with_paste(
                            pid,
                            unit,
                            delay_ms,
                            || match window_id {
                                Some(wid) => {
                                    !crate::input::skylight::sibling_window_focused(pid, wid)
                                }
                                None => super::key_delivery_guard::same_observed_window(
                                    window,
                                    crate::ax::bindings::focused_window_ids_of_pid(pid)
                                        .map(|focused| (focused.own, focused.root)),
                                ),
                            },
                            false,
                        ),
                    }
                    .map_err(|error| {
                        crate::input::keyboard::offset_posted(error, prior_sent.get())
                    })?;
                    prior_sent.set(prior_sent.get() + sent);
                    Ok::<usize, anyhow::Error>(sent)
                },
            )?;
            if abort.is_some() {
                return Err(TextFocusAbort { sent }.into());
            }
            if sent < payload.chars().count() {
                return Err(crate::input::keyboard::key_construction_error(
                    anyhow::anyhow!(
                        "the focused window changed after a confirmed tab or return; no further text was sent"
                    ),
                    sent,
                ));
            }
            Ok(())
        } else {
            send_text(pid, payload, delay_ms)
        }
    };
    if replace {
        let (ptr, _) = element_ptr_and_idx.ok_or_else(|| {
            anyhow::anyhow!("replace:true requires an exact window-bound text element")
        })?;
        let wid = window_id.ok_or_else(|| anyhow::anyhow!("replace:true requires window_id"))?;
        let before = before.ok_or_else(|| {
            anyhow::anyhow!("replace:true requires a readable AXValue before mutation")
        })?;
        if !element_has_exact_app_focus(pid, wid, ptr) {
            anyhow::bail!(
                "replace:true target is not the application's focused element in the requested window; no selection or text was sent"
            )
        }
        let element = ptr as AXUIElementRef;
        let selected = if web_delivery {
            guarded_replacement_key(
                exact_keys_window
                    .is_some_and(|wid| crate::input::skylight::sibling_window_focused(pid, wid)),
                || crate::input::skylight::sibling_focus_refusal(pid, wid, false),
                || crate::input::keyboard::press_key(pid, "a", &["command"]),
            )?;
            wait_for_full_selection(pid, wid, ptr, before)
        } else {
            // The element focus write above has already run, independently of
            // the following selected-range setter.
            match select_entire_native_value(pid, wid, ptr, before, prior) {
                FullSelection::Selected => true,
                FullSelection::Unsupported => false,
                FullSelection::AllocationFailed(chain) => return Err(TextWriteError { message: "Could not allocate the full-selection range; no replacement payload was sent".into(), chain }.into()),
                FullSelection::NativeFailed(error, chain) => return Err(TextWriteError { message: format!("AXSelectedTextRange returned error {error}; no replacement payload was sent"), chain }.into()),
                FullSelection::Unconfirmed(chain) => return Err(TextWriteError { message: "Full selection was not confirmed; no replacement payload was sent".into(), chain }.into()),
            }
        };
        if !selected {
            if web_delivery {
                anyhow::bail!(
                    "replace:true could not prove the web target's full selection; no replacement payload was sent"
                )
            }
            // A native whole-value write does not depend on the selection. It
            // is safe only while focus and the original value still hold.
            if unsafe { crate::ax::write_outcome::read_text_value(element) }.as_deref()
                != Some(before)
                || !element_has_exact_app_focus(pid, wid, ptr)
            {
                anyhow::bail!(
                    "replace:true selection outcome was uncertain and the target changed; no AXValue fallback was sent"
                )
            }
            let (verified, delivered, document) = replace_ax_with(
                "AXValue",
                before,
                text,
                TextWriteContext {
                    settable: unsafe {
                        crate::ax::write_outcome::query_settable(element, "AXValue")
                    },
                    prior,
                },
                || unsafe { set_string_attr(element, "AXValue", text) },
                || unsafe {
                    crate::document_edit::ensure_marked_after_ax_write(pid, element, false)
                },
                || {
                    await_replacement_delivery(
                        text,
                        std::time::Instant::now() + DELIVERY_DRAIN_TIMEOUT,
                        || read_axvalue_bound(pid, element_ptr_and_idx, window_id),
                    )
                },
            )?;
            let document = replacement_document_after_verification(
                verified,
                before,
                text,
                document,
                || unsafe { crate::document_edit::document_status_without_value(element) },
            );
            return Ok((verified, delivered, true, document));
        }
        if web_delivery {
            if text.is_empty() {
                guarded_replacement_key(
                    exact_keys_window.is_some_and(|wid| {
                        crate::input::skylight::sibling_window_focused(pid, wid)
                    }),
                    || crate::input::skylight::sibling_focus_refusal(pid, wid, false),
                    || crate::input::keyboard::press_key(pid, "delete", &[]),
                )?;
            } else {
                send_guarded_text(text, false)?;
            }
        } else {
            let (verified, delivered, document) = replace_ax_with(
                "AXSelectedText",
                before,
                text,
                TextWriteContext {
                    settable: unsafe {
                        crate::ax::write_outcome::query_settable(element, "AXSelectedText")
                    },
                    prior,
                },
                || unsafe { set_string_attr(element, "AXSelectedText", text) },
                || unsafe {
                    crate::document_edit::ensure_marked_after_ax_write(pid, element, false)
                },
                || {
                    await_replacement_delivery(
                        text,
                        std::time::Instant::now() + DELIVERY_DRAIN_TIMEOUT,
                        || read_axvalue_bound(pid, element_ptr_and_idx, window_id),
                    )
                },
            )?;
            let document = replacement_document_after_verification(
                verified,
                before,
                text,
                document,
                || unsafe { crate::document_edit::document_status_without_value(element) },
            );
            return Ok((verified, delivered, true, document));
        }
        let deadline = std::time::Instant::now() + DELIVERY_DRAIN_TIMEOUT;
        let (verified, delivered) = await_replacement_delivery(text, deadline, || {
            read_axvalue_bound(pid, element_ptr_and_idx, window_id)
        });
        return Ok((
            verified,
            delivered,
            !web_delivery,
            crate::document_edit::DocumentEdited::NotADocument,
        ));
    }
    // First-keystroke settle (foreground rung only — caller passes `settle_ms > 0`).
    // Even once the window is front and the element focused, the surface isn't
    // ready to accept input for a few tens of ms, so the FIRST synthesized
    // character gets eaten: typing "i love u" rendered "love u" (the leading
    // "i " was dropped). A short sleep here covers that. Background/terminal call
    // sites pass 0 — they have no front transition and must not pay this latency.
    if settle_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(settle_ms));
        if recheck_editability_after_settle {
            late_fg_cell_check(pid, window_id, false)?;
        }
        if focused_key_route || web_delivery {
            let (ptr, _) = element_ptr_and_idx.expect("exact key focus requires an element");
            let wid = window_id.ok_or_else(|| {
                anyhow::anyhow!(
                    "an addressed key target requires an exact window; no text was sent"
                )
            })?;
            if !element_has_exact_app_focus(pid, wid, ptr) {
                anyhow::bail!(
                    "the receiver lost exact application focus during the first-key settle; no text was sent"
                )
            }
        }
    }
    let withheld = std::cell::Cell::new(false);
    let (verified, delivered) = single_dispatch_and_observe(
        || {
            if single_terminal_return {
                let body = text
                    .strip_suffix("\r\n")
                    .or_else(|| text.strip_suffix('\n'))
                    .or_else(|| text.strip_suffix('\r'))
                    .unwrap_or(text);
                send_guarded_text(body, true)?;
                if let Some(wid) = exact_keys_window {
                    if crate::input::skylight::sibling_window_focused(pid, wid) {
                        return Err(crate::input::keyboard::key_construction_error(
                            crate::input::skylight::sibling_focus_refusal(
                                pid,
                                wid,
                                !body.is_empty(),
                            ),
                            body.chars().count(),
                        ));
                    }
                }
                send_return(pid).map_err(|error| {
                    crate::input::keyboard::key_construction_error(error, body.chars().count())
                })?;
            } else {
                send_guarded_text(text, false)?;
            }

            Ok(())
        },
        || {
            // CGEvent posting is asynchronous with respect to the renderer. In
            // particular, Chromium can acknowledge the posting process while a long
            // tail remains queued. Poll the AX value until the complete payload is
            // visible instead of treating any growth as success. If the deadline
            // expires after observable growth, surface the exact partial count.
            let deadline = std::time::Instant::now() + DELIVERY_DRAIN_TIMEOUT;
            await_typed_delivery(
                before,
                text,
                is_terminal_target,
                deadline,
                || {
                    let value = read_axvalue_bound_classified(pid, element_ptr_and_idx, window_id);
                    if value == crate::ax::write_outcome::ValueRead::Withheld {
                        withheld.set(true);
                    }
                    value.text()
                },
                || {
                    target_readback_is_untrusted(
                        classify_target_web_area(pid, element_ptr_and_idx, window_id),
                        crate::browser::electron_js::ElectronJs::is_electron(pid),
                    )
                },
            )
        },
    )?;
    if withheld.get() {
        Ok((
            false,
            None,
            false,
            crate::document_edit::DocumentEdited::NotADocument,
        ))
    } else {
        Ok((
            verified,
            delivered,
            false,
            crate::document_edit::DocumentEdited::NotADocument,
        ))
    }
}

fn guarded_replacement_key(
    blocked: bool,
    refusal: impl FnOnce() -> anyhow::Error,
    send: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    if blocked {
        Err(refusal())
    } else {
        send()
    }
}

fn single_dispatch_and_observe(
    dispatch: impl FnOnce() -> anyhow::Result<()>,
    observe: impl FnOnce() -> (bool, Option<usize>),
) -> anyhow::Result<(bool, Option<usize>)> {
    dispatch()?;
    Ok(observe())
}

fn element_has_exact_app_focus(pid: i32, window_id: u32, element_ptr: usize) -> bool {
    element_in_requested_window(pid, window_id, element_ptr)
        && crate::input::ax_actions::is_element_focused(pid, element_ptr)
        && focused_window_matches_element(pid, window_id, element_ptr)
}

/// Confirm the actual key window as well as the focused element. A retained
/// focused element can outlive a key-window transition, and PID-routed keys
/// follow the latter.
pub(super) fn focused_window_matches_element(pid: i32, window_id: u32, element_ptr: usize) -> bool {
    let focused = crate::ax::bindings::focused_window_id_of_pid(pid);
    key_window_matches(
        focused,
        window_id,
        || gate_window_id_for_element(element_ptr, window_id),
        || crate::ax::exact_target::sheet_parent_of(pid, window_id).is_some(),
    )
}

/// A sheet's element maps to the sheet's parent. That parent stands in for
/// the requested window only when the request named the parent (a sheet
/// token from the parent's snapshot); a request that names the sheet itself
/// needs the sheet as the key window.
fn key_window_matches(
    focused: Option<u32>,
    window_id: u32,
    element_window: impl FnOnce() -> u32,
    requested_is_sheet: impl FnOnce() -> bool,
) -> bool {
    match focused {
        Some(focused) if focused == window_id => true,
        Some(focused) => focused == element_window() && !requested_is_sheet(),
        None => false,
    }
}

/// Prove actual window/sheet ancestry, including #104's sheet token contract.
/// A mapped parent id alone is insufficient because menu and unrelated parent
/// elements must not pass. The bounded parent walk accepts only the requested
/// CGWindowID itself.
pub(super) fn element_in_requested_window(pid: i32, window_id: u32, element_ptr: usize) -> bool {
    let _ = pid;
    let element = element_ptr as AXUIElementRef;
    unsafe {
        if crate::ax::exact_target::element_window_id(element) == Some(window_id) {
            return true;
        }
        let mut current = element;
        let mut owned = false;
        for _ in 0..40 {
            if crate::ax::bindings::ax_get_window_id(current) == Some(window_id) {
                if owned {
                    CFRelease(current as _);
                }
                return true;
            }
            let parent = crate::ax::bindings::copy_element_attr(current, "AXParent");
            if owned {
                CFRelease(current as _);
            }
            match parent {
                Some(parent) => {
                    current = parent;
                    owned = true;
                }
                None => return false,
            }
        }
        if owned {
            CFRelease(current as _);
        }
    }
    false
}

/// The top-level window used for visibility/ownership gating. A sheet's raw
/// key scope still uses its own id; its parent proves the modal surface facts.
pub(super) fn gate_window_id_for_element(element_ptr: usize, fallback: u32) -> u32 {
    unsafe { crate::ax::exact_target::element_window_id(element_ptr as AXUIElementRef) }
        .unwrap_or(fallback)
}

#[repr(C)]
struct CfRange {
    location: isize,
    length: isize,
}

/// AppKit's `NSTextField` / `NSSearchField` automatically selects its entire
/// existing text `(0, utf16_len)` when focused via `AXFocused = true`. When the
/// caller asked to insert (`replace == false`) and this call itself just
/// focused the previously unfocused field, return the trailing UTF-16 offset so
/// we collapse the auto-selection to an end caret instead of overwriting the
/// existing text (DF-803).
fn should_collapse_focus_select_all(
    replace: bool,
    focus_just_acquired: bool,
    role: &str,
    subrole: Option<&str>,
    before: Option<&str>,
    selection: Option<(usize, usize)>,
) -> Option<usize> {
    if replace || !focus_just_acquired {
        return None;
    }
    let is_single_line_field = role == "AXSearchField"
        || (role == "AXTextField" && matches!(subrole, None | Some("AXSearchField") | Some("")));
    if !is_single_line_field {
        return None;
    }
    let before = before?;
    let utf16_len = before.encode_utf16().count();
    if utf16_len == 0 {
        return None;
    }
    (selection == Some((0, utf16_len))).then_some(utf16_len)
}

/// Collapse an AppKit auto-select-all selection on a newly focused search/text
/// field to a trailing caret at `end_utf16`, returning the new range on success.
unsafe fn collapse_selection_to_end(
    element: AXUIElementRef,
    end_utf16: usize,
) -> Option<(usize, usize)> {
    let Ok(location) = isize::try_from(end_utf16) else {
        return None;
    };
    let range = CfRange {
        location,
        length: 0,
    };
    let value = crate::ax::bindings::AXValueCreate(
        crate::ax::bindings::kAXValueCFRangeType,
        &range as *const CfRange as *const _,
    );
    if value.is_null() {
        return None;
    }
    let err = set_raw_attr(
        element,
        SELECTED_RANGE,
        value as core_foundation::base::CFTypeRef,
    );
    CFRelease(value as core_foundation::base::CFTypeRef);
    (err == crate::ax::bindings::kAXErrorSuccess).then_some((end_utf16, 0))
}

unsafe fn selected_range(element: AXUIElementRef) -> Option<(usize, usize)> {
    let value = copy_raw_attr(element, SELECTED_RANGE)?;
    let mut range = CfRange {
        location: 0,
        length: 0,
    };
    let ok = crate::ax::bindings::AXValueGetValue(
        value as _,
        crate::ax::bindings::kAXValueCFRangeType,
        &mut range as *mut CfRange as *mut _,
    );
    CFRelease(value);
    (ok && range.location >= 0 && range.length >= 0)
        .then_some((range.location as usize, range.length as usize))
}

fn full_selection_matches(element: AXUIElementRef, before: &str) -> bool {
    unsafe {
        crate::ax::write_outcome::read_text_value(element).as_deref() == Some(before)
            && copy_string_attr(element, "AXSelectedText").as_deref() == Some(before)
            && selected_range(element) == Some((0, before.encode_utf16().count()))
    }
}

fn replacement_text_role_allowed(role: &str, subrole: &str) -> bool {
    if role == "AXSecureTextField" || subrole == "AXSecureTextField" {
        return false;
    }
    matches!(
        role,
        "AXTextField" | "AXTextArea" | "AXSearchField" | "AXComboBox"
    )
}

enum FullSelection {
    Selected,
    Unsupported,
    AllocationFailed(cua_driver_core::mutation::ChainResult),
    NativeFailed(i32, cua_driver_core::mutation::ChainResult),
    Unconfirmed(cua_driver_core::mutation::ChainResult),
}

fn select_entire_with(
    settable: crate::ax::write_outcome::Settable,
    prior: cua_driver_core::mutation::PriorInput,
    allocate: impl FnOnce() -> bool,
    send: impl FnOnce() -> i32,
    confirm: impl FnOnce() -> bool,
) -> FullSelection {
    use crate::ax::write_outcome::{native_write_outcome, NativeWriteKind, Settable};
    use cua_driver_core::mutation::{ChainResult, WriteOutcome};
    if settable == Settable::No {
        let outcome = native_write_outcome(
            NativeWriteKind::SetAttribute,
            false,
            &settable,
            kAXErrorSuccess,
        );
        let _chain = ChainResult::from_recorded(vec![outcome], prior).expect("one selection rung");
        return FullSelection::Unsupported;
    }
    if !allocate() {
        let outcome = native_write_outcome(
            NativeWriteKind::SetAttribute,
            false,
            &settable,
            kAXErrorSuccess,
        );
        return FullSelection::AllocationFailed(
            ChainResult::from_recorded(vec![outcome], prior).expect("one selection rung"),
        );
    }
    let error = send();
    let outcome = native_write_outcome(NativeWriteKind::SetAttribute, true, &settable, error);
    let chain = ChainResult::from_recorded(vec![outcome], prior).expect("one selection rung");
    if outcome != WriteOutcome::Delivered {
        return FullSelection::NativeFailed(error, chain);
    }
    if confirm() {
        FullSelection::Selected
    } else {
        FullSelection::Unconfirmed(chain)
    }
}

fn select_entire_native_value(
    pid: i32,
    window_id: u32,
    element_ptr: usize,
    before: &str,
    prior: cua_driver_core::mutation::PriorInput,
) -> FullSelection {
    use core_foundation::{base::TCFType, string::CFString};
    let element = element_ptr as AXUIElementRef;
    let range = CfRange {
        location: 0,
        length: before.encode_utf16().count() as isize,
    };
    let value = std::cell::Cell::new(std::ptr::null());
    let settable = unsafe { crate::ax::write_outcome::query_settable(element, SELECTED_RANGE) };
    select_entire_with(
        settable,
        prior,
        || {
            let allocated = unsafe {
                crate::ax::bindings::AXValueCreate(
                    crate::ax::bindings::kAXValueCFRangeType,
                    &range as *const CfRange as *const _,
                )
            };
            value.set(allocated);
            !allocated.is_null()
        },
        || {
            let attr = CFString::new(SELECTED_RANGE);
            let error = unsafe {
                crate::ax::bindings::AXUIElementSetAttributeValue(
                    element,
                    attr.as_concrete_TypeRef(),
                    value.get() as _,
                )
            };
            unsafe { CFRelease(value.get() as _) };
            error
        },
        || wait_for_full_selection(pid, window_id, element_ptr, before),
    )
}

fn wait_for_full_selection(pid: i32, window_id: u32, element_ptr: usize, before: &str) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
    loop {
        if full_selection_matches(element_ptr as AXUIElementRef, before)
            && element_has_exact_app_focus(pid, window_id, element_ptr)
        {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(DELIVERY_DRAIN_POLL_INTERVAL);
    }
}

fn await_replacement_delivery(
    text: &str,
    deadline: std::time::Instant,
    read_value: impl FnMut() -> Option<String>,
) -> (bool, Option<usize>) {
    await_replacement_delivery_with(
        text,
        read_value,
        || std::time::Instant::now() >= deadline,
        || std::thread::sleep(DELIVERY_DRAIN_POLL_INTERVAL),
    )
}

fn await_replacement_delivery_with(
    text: &str,
    mut read_value: impl FnMut() -> Option<String>,
    mut expired: impl FnMut() -> bool,
    mut pause: impl FnMut(),
) -> (bool, Option<usize>) {
    loop {
        if read_value().as_deref() == Some(text) {
            return (true, Some(text.chars().count()));
        }
        if expired() {
            return (false, None);
        }
        pause();
    }
}

/// Click an exact element only while pointer delivery, the actual hit target,
/// and both coordinate frames still prove the requested destination.
pub(super) fn click_element_center_for_focus_checked(
    pid: i32,
    window_id: u32,
    element_ptr: usize,
    foreground: bool,
) -> anyhow::Result<()> {
    use cua_driver_core::background_input::{
        decide_background_input, BackgroundAction, BackgroundInputDecision, ExactWindowTarget,
    };
    let facts = crate::ax::exact_target::gather_background_facts(pid, window_id, Some(element_ptr));
    if !matches!(
        decide_background_input(
            ExactWindowTarget { pid, window_id },
            &facts,
            BackgroundAction::WindowPointer,
        ),
        BackgroundInputDecision::Execute { .. }
    ) {
        anyhow::bail!(
            "window-local pointer focus is not permitted for the exact target; no click was sent"
        )
    }
    let element = element_ptr as AXUIElementRef;
    let before_rect = unsafe { crate::ax::bindings::element_screen_rect(element) }
        .ok_or_else(|| anyhow::anyhow!("focus target has no readable frame"))?;
    let before_bounds = crate::windows::window_bounds_by_id(window_id)
        .ok_or_else(|| anyhow::anyhow!("window {window_id} has no readable bounds"))?;
    let (screen_x, screen_y) = (
        before_rect[0] + before_rect[2] / 2.0,
        before_rect[1] + before_rect[3] / 2.0,
    );
    let hit = unsafe {
        crate::ax::bindings::element_at_screen_position_bounded(pid, screen_x, screen_y, 0.5)
    }
    .ok_or_else(|| anyhow::anyhow!("no accessibility hit target at the requested field center"))?;
    let hit_matches = element_in_requested_window(pid, window_id, hit as usize)
        && unsafe { element_or_bounded_descendant(hit, element) };
    if !hit_matches {
        let hit_role = unsafe { copy_string_attr(hit, "AXRole") };
        let hit_rect = unsafe { crate::ax::bindings::element_screen_rect(hit) };
        unsafe { CFRelease(hit as _) };
        anyhow::bail!(
            "the requested field center hit another element (hit_role={hit_role:?}, hit_rect={hit_rect:?}, target_rect={before_rect:?}); no pointer click was sent"
        )
    }
    unsafe { CFRelease(hit as _) };
    let after_rect = unsafe { crate::ax::bindings::element_screen_rect(element) };
    let after_bounds = crate::windows::window_bounds_by_id(window_id);
    let frames_match = after_rect == Some(before_rect)
        && after_bounds.as_ref().is_some_and(|after| {
            after.x == before_bounds.x
                && after.y == before_bounds.y
                && after.width == before_bounds.width
                && after.height == before_bounds.height
        });
    if !frames_match {
        anyhow::bail!("the target or window frame moved before pointer focus; no click was sent")
    }
    let wx = screen_x - before_bounds.x;
    let wy = screen_y - before_bounds.y;
    if wx < 0.0 || wx >= before_bounds.width || wy < 0.0 || wy >= before_bounds.height {
        anyhow::bail!("the requested field center lies outside the exact window")
    }
    crate::input::mouse::click_at_xy_with_window_local(
        pid,
        screen_x,
        screen_y,
        wx,
        wy,
        window_id,
        1,
        &[],
        crate::input::mouse::WindowClickDelivery::from_foreground(foreground),
    )
}

pub(super) unsafe fn element_or_bounded_descendant(
    mut current: AXUIElementRef,
    target: AXUIElementRef,
) -> bool {
    use core_foundation::base::{CFEqual, CFTypeRef};
    let mut owns_current = false;
    for _ in 0..40 {
        if CFEqual(current as CFTypeRef, target as CFTypeRef) != 0 {
            if owns_current {
                CFRelease(current as CFTypeRef);
            }
            return true;
        }
        let role = copy_string_attr(current, "AXRole");
        if matches!(role.as_deref(), Some("AXWindow" | "AXApplication")) {
            if owns_current {
                CFRelease(current as CFTypeRef);
            }
            return false;
        }
        let Some(parent) = crate::ax::bindings::copy_element_attr(current, "AXParent") else {
            if owns_current {
                CFRelease(current as CFTypeRef);
            }
            return false;
        };
        if owns_current {
            CFRelease(current as CFTypeRef);
        }
        current = parent;
        owns_current = true;
    }
    if owns_current {
        CFRelease(current as CFTypeRef);
    }
    false
}

fn await_typed_delivery(
    before: Option<&str>,
    text: &str,
    terminal: bool,
    deadline: std::time::Instant,
    mut read_value: impl FnMut() -> Option<String>,
    is_web: impl FnOnce() -> bool,
) -> (bool, Option<usize>) {
    let terminal_copies =
        terminal.then(|| before.map_or(usize::MAX, |before| before.matches(text).count()));
    let mut best_partial = None;
    loop {
        let after = read_value();
        match typed_progress(before, after.as_deref(), text, terminal_copies) {
            TypedProgress::Complete => return (true, Some(text.chars().count())),
            TypedProgress::Partial(delivered) => {
                best_partial =
                    Some(best_partial.map_or(delivered, |best: usize| best.max(delivered)));
            }
            TypedProgress::Unverifiable => return (false, None),
            TypedProgress::Unchanged => {
                // A readable unchanged value is an observed zero-character
                // delivery, not an unverifiable success.
                best_partial.get_or_insert(0);
            }
        }
        if std::time::Instant::now() >= deadline {
            // Preserve observed 0-character no-ops (`Some(0)`) even on web
            // surfaces so total drops report `suspected_noop` rather than
            // masquerading as `unverifiable` (DF-301). Only clear non-zero
            // partial counts on web surfaces where AXValue echoes cannot prove
            // a safe suffix retry offset.
            if best_partial.is_some_and(|n| n > 0) && is_web() {
                best_partial = None;
            }
            return (false, best_partial);
        }
        std::thread::sleep(DELIVERY_DRAIN_POLL_INTERVAL);
    }
}

/// How `type_text_blocking` may deliver: the requested mode, the addressed
/// window, and the background keyboard policy decided for it.
struct KeyboardRoute {
    delivery_mode: super::DeliveryMode,
    window_id: Option<u32>,
    keyboard_policy: BackgroundKeyboardPolicy,
    /// The caller chose where the text goes: an `element_token`, or `x,y`
    /// that pixel-focused a field first.
    explicit_target: bool,
    /// The addressed window was confirmed as the app's key window before this
    /// call. An app that is not active reports no focused element even then
    /// (LibreOffice), so a missing focus is not a reason to refuse.
    key_window_confirmed: bool,
    replace: bool,
    force_key_events: bool,
    chromium_native_candidate: bool,
    focused_key_route: bool,
    /// True when this call's own `token_not_editable_receipt` moved focus onto
    /// a previously unfocused element (used to avoid AppKit `NSSearchField`
    /// auto-select-all overwrite on insert, DF-803).
    focus_just_acquired: bool,
    prior: cua_driver_core::mutation::PriorInput,
    /// Whether keys may reach an OS security or consent prompt (upstream #7338).
    prompt: PromptInput,
    /// The session is locked and the caller passed `locked_input`: the keys go
    /// to the app's key window as it was, with no key-window records and no
    /// focused element to read.
    under_lock: bool,
}

/// `locked_input` under a lock: pid-routed keys only, with no AX write or
/// read-back, each chunk sent only while [`super::locked_keys_may_send`] holds.
/// The keys reach the app's key window as it was before the lock.
fn type_text_under_lock(
    pid: i32,
    window_id: u32,
    text: &str,
    delay_ms: u64,
) -> anyhow::Result<TypeTextDelivery> {
    let total = text.chars().count();
    if let Some(refusal) = synthesis_preflight(TextDeliveryRoute::UnicodeSynthesis, total, delay_ms)
    {
        return Ok(TypeTextDelivery::SynthesisRefused {
            path: PATH_KEY_EVENTS,
            refusal,
            ax_attempt: AxAttempt::NotAttempted,
        });
    }
    let sent = crate::input::keyboard::type_text_while(pid, text, delay_ms, || {
        super::locked_keys_may_send(pid, window_id)
    })?;
    if sent < total {
        anyhow::bail!(
            "sent {sent} of {total} characters: {}",
            super::LOCKED_KEYS_STOPPED
        );
    }
    Ok(TypeTextDelivery::Typed(TypeTextOutcome {
        detail: " via CGEvent".to_owned(),
        path: PATH_KEY_EVENTS,
        verified: false,
        delivered_chars: None,
        web_area: WebAreaClassification::NonWebContent,
    }))
}

/// The text view an `AXValue` insert writes to.
trait AxTextView {
    fn value(&self) -> Option<String>;
    fn set_value(&self, text: &str) -> crate::ax::bindings::AXError;
}

/// A retained (or borrowed) AX element, released on drop when owned.
struct AxElement {
    element: AXUIElementRef,
    owns: bool,
}

impl AxTextView for AxElement {
    fn value(&self) -> Option<String> {
        unsafe { copy_string_attr(self.element, "AXValue") }
    }

    fn set_value(&self, text: &str) -> crate::ax::bindings::AXError {
        unsafe { set_string_attr(self.element, "AXValue", text) }
    }
}

impl Drop for AxElement {
    fn drop(&mut self) {
        if self.owns {
            unsafe { CFRelease(self.element as _) };
        }
    }
}

/// How background text for kitty goes in.
enum KittyDelivery {
    /// The `AXValue` write was sent, or may have been: never follow it with
    /// keys, which would type the text twice.
    Ax(TypeTextOutcome),
    /// No text view, or AX refused the write before kitty could apply it.
    Keys,
}

/// Background text for kitty: an `AXValue` write on its text view, which
/// kitty commits to the pty as typed text with no key window. Only a write
/// AX refused outright falls back to keys; an error that could follow an
/// applied write (a messaging timeout) reports the text as unverified.
fn kitty_delivery(view: Option<&impl AxTextView>, text: &str) -> KittyDelivery {
    let Some(view) = view else {
        return KittyDelivery::Keys;
    };
    let before = view.value();
    let err = view.set_value(text);
    if ax_value_write_refused(err) {
        return KittyDelivery::Keys;
    }
    // Only a completed write over a readable line can be confirmed: after an
    // indeterminate error, or from a blank line, kitty gaining focus can
    // expose a line that already held the text, so no read-back is awaited.
    let confirmable = err == crate::ax::bindings::kAXErrorSuccess
        && before.as_deref().is_some_and(|before| !before.is_empty());
    let deadline = std::time::Instant::now() + AX_VALUE_ECHO_TIMEOUT;
    let landed = confirmable
        && loop {
            let after = view.value();
            if ax_value_insert_landed(before.as_deref(), after.as_deref(), text) {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(DELIVERY_DRAIN_POLL_INTERVAL);
        };
    KittyDelivery::Ax(TypeTextOutcome {
        detail: " via AXValue (kitty commits it to the terminal as typed text)".to_string(),
        path: PATH_AX,
        verified: landed,
        delivered_chars: landed.then(|| text.chars().count()),
        web_area: WebAreaClassification::NonWebContent,
    })
}

/// Whether AX refused an attribute write before the app could apply it.
fn ax_value_write_refused(err: crate::ax::bindings::AXError) -> bool {
    use crate::ax::bindings::{
        kAXErrorAPIDisabled, kAXErrorAttributeUnsupported, kAXErrorIllegalArgument,
        kAXErrorInvalidUIElement,
    };
    [
        kAXErrorAttributeUnsupported,
        kAXErrorIllegalArgument,
        kAXErrorInvalidUIElement,
        kAXErrorAPIDisabled,
    ]
    .contains(&err)
}

/// kitty's `AXValue` is the text around its cursor, and only while kitty is
/// focused: the insert landed when that text, readable before the write, now
/// holds one more copy of it. A blank value before proves nothing, since
/// kitty gaining focus can expose a line that already held the text.
fn ax_value_insert_landed(before: Option<&str>, after: Option<&str>, text: &str) -> bool {
    let (Some(before), Some(after)) = (before, after) else {
        return false;
    };
    !before.is_empty() && after.matches(text).count() > before.matches(text).count()
}

/// kitty's text view in `window_id`: the addressed element, the window's
/// focused element, else the window's first `AXTextArea`, since kitty reports
/// no focused element while it is not active.
unsafe fn kitty_text_view(
    pid: i32,
    element_ptr_and_idx: Option<(usize, Option<usize>)>,
    window_id: Option<u32>,
) -> Option<AxElement> {
    use crate::ax::bindings::{
        ax_get_window_id, copy_ax_windows_including, copy_children, AXUIElementCreateApplication,
    };

    let owned = |element| AxElement {
        element,
        owns: true,
    };
    if let Some((ptr, _)) = element_ptr_and_idx {
        return Some(AxElement {
            element: ptr as AXUIElementRef,
            owns: false,
        });
    }
    if window_id.is_none() {
        if let Some(element) = focused_element_of_pid(pid) {
            return Some(owned(element));
        }
    }
    let window_id = window_id.or_else(|| app_window_id(pid))?;
    let is_text_area = |element: AXUIElementRef| {
        copy_string_attr(element, "AXRole").as_deref() == Some("AXTextArea")
    };
    if let Some(element) = crate::ax::exact_target::focused_element_in_window(pid, window_id) {
        if is_text_area(element) {
            return Some(owned(element));
        }
        CFRelease(element as _);
    }
    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return None;
    }
    let windows = copy_ax_windows_including(app, pid, window_id);
    CFRelease(app as _);
    let mut found = None;
    for window in windows {
        if found.is_none() && ax_get_window_id(window) == Some(window_id) {
            for child in copy_children(window) {
                if found.is_none() && is_text_area(child) {
                    found = Some(child);
                } else {
                    CFRelease(child as _);
                }
            }
        }
        CFRelease(window as _);
    }
    found.map(owned)
}

/// `pid`'s focused window, else its main window: an app that is not active
/// reports no focused element but still names these windows.
unsafe fn app_window_id(pid: i32) -> Option<u32> {
    use crate::ax::bindings::{ax_get_window_id, copy_element_attr, AXUIElementCreateApplication};

    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return None;
    }
    let window = copy_element_attr(app, "AXFocusedWindow")
        .or_else(|| copy_element_attr(app, "AXMainWindow"));
    CFRelease(app as _);
    let window = window?;
    let window_id = ax_get_window_id(window);
    CFRelease(window as _);
    window_id
}

/// Whether an `AXSelectedText` write is safe for an app built on `toolkit`.
/// LibreOffice's VCL aborts in `ImpEditEngine::ImpInsertText` on such a write
/// (#7552), so it takes typed keys instead.
fn ax_selected_text_insert_is_safe(
    toolkit: Option<crate::input::pointer_toolkit::PointerReadingToolkit>,
) -> bool {
    toolkit != Some(crate::input::pointer_toolkit::PointerReadingToolkit::Vcl)
}

fn combine_prior(
    a: cua_driver_core::mutation::PriorInput,
    b: cua_driver_core::mutation::PriorInput,
) -> cua_driver_core::mutation::PriorInput {
    use cua_driver_core::mutation::PriorInput;
    if a == PriorInput::MayHaveDelivered || b == PriorInput::MayHaveDelivered {
        PriorInput::MayHaveDelivered
    } else {
        PriorInput::None
    }
}

fn prior_for_receipt(
    receipt: Option<super::not_editable::FocusDispatch>,
) -> cua_driver_core::mutation::PriorInput {
    use cua_driver_core::mutation::PriorInput;
    match receipt {
        None | Some(super::not_editable::FocusDispatch::None) => PriorInput::None,
        Some(_) => PriorInput::MayHaveDelivered,
    }
}

fn prior_for_key_entry(
    prior: cua_driver_core::mutation::PriorInput,
    entry: crate::input::skylight::KeyEntry,
) -> cua_driver_core::mutation::PriorInput {
    use cua_driver_core::mutation::PriorInput;
    if entry.records_posted > 0 || entry.records_uncertain || entry.ax_write {
        PriorInput::MayHaveDelivered
    } else {
        prior
    }
}

fn scope_entry_failure(
    error: crate::input::skylight::ScopeEntryError,
    previous: cua_driver_core::mutation::PriorInput,
) -> TextScopeError {
    use crate::input::skylight::{scope_disclosure, HandBack};
    use cua_driver_core::mutation::{ChainResult, PriorInput, Reason, WriteOutcome};
    let mut prior = prior_for_key_entry(previous, error.entry);
    if error
        .hand_back
        .is_some_and(|hand_back| hand_back != HandBack::NotMoved)
    {
        prior = PriorInput::MayHaveDelivered;
    }
    let chain = ChainResult::from_recorded(
        vec![WriteOutcome::StopNotDelivered(Reason::UnconfirmedAlive)],
        prior,
    )
    .expect("one scope entry stop");
    let disclosure = scope_disclosure(error.entry, error.hand_back);
    TextScopeError {
        message: format!("{}; no text was sent. {disclosure}", error.reason),
        chain,
    }
}

fn text_key_scope(
    pid: i32,
    window_id: Option<u32>,
    prior: cua_driver_core::mutation::PriorInput,
) -> Result<Option<crate::input::skylight::WindowKeyScope>, TextScopeError> {
    use crate::input::skylight;
    let Some(wid) = window_id else {
        return Ok(None);
    };
    if !skylight::is_available() {
        return Err(scope_entry_failure(
            skylight::ScopeEntryError {
                reason: skylight::KEY_POST_SPI_UNAVAILABLE.into(),
                entry: Default::default(),
                hand_back: None,
            },
            prior,
        ));
    }
    if !skylight::is_focus_without_raise_available() {
        return Ok(None);
    }
    skylight::enter_exact_window_key_inline_detailed(pid, wid)
        .map(Some)
        .map_err(|error| scope_entry_failure(error, prior))
}

/// Best-effort-background ladder for `type_text`.
///
/// - `delivery_mode == Background` (default): AX insert → read-back; on a
///   silent/unreadable accept, CGEvent keystrokes → read-back. Never fronts.
/// - `delivery_mode == Foreground`: the agent's explicit last resort — briefly
///   front `window_id`, insert at the current cursor, restore, then read-back.
///
/// Returns `(detail, path, verified)`. `verified` is `true` only when a
/// read-back positively confirmed the text; `false` means the agent must
/// confirm via screenshot (and, for background, can escalate to foreground).
#[cfg(test)]
fn type_text_blocking(
    pid: i32,
    text: &str,
    element_ptr_and_idx: Option<(usize, Option<usize>)>,
    delay_ms: u64,
    is_terminal_target: bool,
    route: KeyboardRoute,
) -> anyhow::Result<TypeTextDelivery> {
    type_text_blocking_with_batch(
        pid,
        text,
        element_ptr_and_idx,
        delay_ms,
        is_terminal_target,
        route,
        None,
        false,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn type_text_blocking_with_batch(
    pid: i32,
    text: &str,
    element_ptr_and_idx: Option<(usize, Option<usize>)>,
    delay_ms: u64,
    is_terminal_target: bool,
    route: KeyboardRoute,
    batch_key_lease: Option<Arc<cua_driver_core::batch_tools::BatchKeyLeaseSession>>,
    keep_for_next_step: bool,
    pre_acquired_scope: Option<crate::input::skylight::ScopedKeyLease>,
) -> anyhow::Result<TypeTextDelivery> {
    if let Some(wid) = route.window_id.filter(|_| route.under_lock) {
        return type_text_under_lock(pid, wid, text, delay_ms);
    }
    // kitty takes background plain text as an AXValue write, which needs no
    // key window, so it goes before the key-window scope below. Only a write
    // AX refused outright continues to the key route.
    if pid > 0
        && is_terminal_target
        && !route.delivery_mode.is_foreground()
        && crate::terminal::takes_ax_value_input(&bundle_id_of(pid), text)
    {
        let view = unsafe { kitty_text_view(pid, element_ptr_and_idx, route.window_id) };
        if let KittyDelivery::Ax(outcome) = kitty_delivery(view.as_ref(), text) {
            return Ok(TypeTextDelivery::Typed(outcome));
        }
    }
    // A window-addressed background insert first makes that window the app's
    // key window, proven by re-reading the app's focused window, BEFORE the
    // focused element is read or any key is posted. Unconfirmed: refuse
    // (CUA-1767: with Find & Replace open the keys went into its Find field).
    let mut scope: Option<crate::input::skylight::ScopedKeyLease> =
        if let Some(existing) = pre_acquired_scope {
            Some(existing)
        } else if !route.delivery_mode.is_foreground()
            && matches!(route.keyboard_policy, BackgroundKeyboardPolicy::Allowed)
        {
            if let Some(wid) = route.window_id {
                if let Some((reused, guard)) = crate::input::skylight::checkout_batch_key_scope(
                    batch_key_lease.as_ref(),
                    pid as libc::pid_t,
                    wid,
                ) {
                    Some(crate::input::skylight::ScopedKeyLease::new(
                        pid as libc::pid_t,
                        wid,
                        reused,
                        Some(guard),
                        batch_key_lease,
                        keep_for_next_step,
                    ))
                } else {
                    text_key_scope(pid, route.window_id, route.prior)?.map(|entered| {
                        crate::input::skylight::ScopedKeyLease::new(
                            pid as libc::pid_t,
                            wid,
                            entered,
                            None,
                            batch_key_lease,
                            keep_for_next_step,
                        )
                    })
                }
            } else {
                None
            }
        } else {
            None
        };
    let route = KeyboardRoute {
        key_window_confirmed: scope.is_some(),
        prior: scope
            .as_ref()
            .map(|scope| prior_for_key_entry(route.prior, scope.entry()))
            .unwrap_or(route.prior),
        ..route
    };
    let delivery = type_text_in_key_window(
        pid,
        text,
        element_ptr_and_idx,
        delay_ms,
        is_terminal_target,
        route,
    );
    if matches!(delivery, Ok(TypeTextDelivery::Typed(_))) {
        if let Some(mut lease) = scope.take() {
            lease.note_key_post_at(std::time::Instant::now());
            let _ = lease.complete_ok();
        }
    }
    delivery
}

fn type_text_in_key_window(
    pid: i32,
    text: &str,
    element_ptr_and_idx: Option<(usize, Option<usize>)>,
    delay_ms: u64,
    is_terminal_target: bool,
    route: KeyboardRoute,
) -> anyhow::Result<TypeTextDelivery> {
    let KeyboardRoute {
        delivery_mode,
        window_id,
        keyboard_policy,
        explicit_target,
        key_window_confirmed,
        replace,
        force_key_events,
        chromium_native_candidate,
        focused_key_route,
        focus_just_acquired,
        prior,
        prompt,
        under_lock: _,
    } = route;
    // Original field value before any rung drives read-back verification only.
    // An unreadable value is not evidence that the field is empty — and for a
    // window-addressed request it must come from the exact target window,
    // never a same-process sibling.
    // A background terminal insert has no semantic AX rung: when the
    // exact-target decision restricted this request to semantic-only, there is
    // nothing safe to run, and an over-budget synthesis cannot start. Both
    // refusals need no read of the target, so they come before any AX call.
    if is_terminal_target && !delivery_mode.is_foreground() {
        if let BackgroundKeyboardPolicy::SemanticOnly(refusal) = &keyboard_policy {
            return Ok(TypeTextDelivery::Refused(refusal.clone()));
        }
        if let Some(refusal) = synthesis_preflight(
            TextDeliveryRoute::UnicodeSynthesis,
            text.chars().count(),
            delay_ms,
        ) {
            return Ok(TypeTextDelivery::SynthesisRefused {
                path: PATH_KEY_EVENTS,
                refusal,
                ax_attempt: AxAttempt::NotAttempted,
            });
        }
    }
    // Late CELL recheck inside the delivery context: key-window/foreground
    // activation may have replaced the first responder since the early
    // guard, so the actual focused element is re-read before any rung types.
    // Unreadable fails closed through the existing no_focused_text_input
    // refusal; a PID-only target uses an error instead of the window-bound
    // structured refusal (which would panic on window_id.expect).
    if element_ptr_and_idx.is_none() && !replace {
        match unsafe { super::not_editable::classify_untargeted(pid, window_id) } {
            crate::ax::editable::CellVerdict::NotEditing => {
                if window_id.is_none() {
                    anyhow::bail!(
                        "not_editable: the focused element at delivery is a non-editing cell;                          no text was sent"
                    );
                }
                return Ok(TypeTextDelivery::Refused(BackgroundRefusal {
                    code: "not_editable",
                    reason: "the focused element at delivery is a non-editing cell; no text                              was sent."
                        .into(),
                    advice: None,
                }));
            }
            crate::ax::editable::CellVerdict::Unreadable => {
                if window_id.is_none() {
                    anyhow::bail!(
                        "no_focused_text_input: the focused element at delivery could not be                          read; no text was sent"
                    );
                }
                return Ok(TypeTextDelivery::Refused(no_focused_text_input_refusal(
                    false,
                )));
            }
            _ => {}
        }
    }
    // Retain the actual background receiver once. Classification, AX writes,
    // key delivery and readback must all refer to this same element: focus can
    // move between separate lookups, including from native chrome into a web
    // field where AXSelectedText is only an echo.
    let delivery_guard = if element_ptr_and_idx.is_none() {
        window_id.and_then(|wid| unsafe {
            crate::ax::exact_target::focused_element_in_window(pid, wid).map(|ptr| {
                let owned = crate::ax::snapshot::RetainedElement::retain(ptr as usize);
                CFRelease(ptr as _);
                owned
            })
        })
    } else {
        None
    };
    let retained_window_receiver = element_ptr_and_idx.is_none() && delivery_guard.is_some();
    let element_ptr_and_idx = delivery_guard
        .as_ref()
        .map(|guard| (guard.as_ptr(), None))
        .or(element_ptr_and_idx);
    let before_read = read_axvalue_bound_classified(pid, element_ptr_and_idx, window_id);
    let before_withheld = before_read == crate::ax::write_outcome::ValueRead::Withheld;
    replacement_readable(replace, &before_read)?;
    let before = before_read.text();
    let actual_web_classification = classify_target_web_area(pid, element_ptr_and_idx, window_id);
    let actual_web_delivery = actual_web_classification != WebAreaClassification::NonWebContent;
    let chromium_native_field = chromium_native_candidate && !actual_web_delivery;
    if chromium_native_field
        && text.contains(['\n', '\r', '\t'])
        && !valid_chromium_native_submission(text)
    {
        return Ok(TypeTextDelivery::InvalidArguments(
            "Chromium native fields accept only one terminal newline for submission, with no embedded newline, carriage return or tab.".to_owned(),
        ));
    }
    let chromium_native_submission = chromium_native_field && text.contains(['\n', '\r']);
    let force_key_events = force_key_events || actual_web_delivery || chromium_native_submission;
    let focused_key_route =
        key_route_requires_exact_focus(element_ptr_and_idx.is_some(), focused_key_route);
    let late_fg_targeted = element_ptr_and_idx.is_some() && !retained_window_receiver;

    // --- Foreground rung: explicit agent request (skip AX/background ladder). ---
    if delivery_mode.is_foreground() {
        let key_forwarder_target = crate::input::keyboard::key_forwarder_for_pid(pid).is_some();
        if let Some(refusal) = synthesis_preflight(
            if key_forwarder_target {
                TextDeliveryRoute::PhysicalSynthesis
            } else {
                TextDeliveryRoute::UnicodeSynthesis
            },
            text.chars().count(),
            delay_ms,
        ) {
            return Ok(TypeTextDelivery::SynthesisRefused {
                path: if window_id.is_some() {
                    PATH_KEY_EVENTS_FG
                } else {
                    PATH_KEY_EVENTS
                },
                refusal,
                ax_attempt: AxAttempt::NotAttempted,
            });
        }
        // Settle between front+focus and the first keystroke — see the
        // "i love u" -> "love u" first-char-drop note in cgevent_type_verified.
        // A target that was already frontmost pays only 20ms for element-focus
        // settling. Focus-proxy clients that were just activated need longer:
        // an RDP client (Microsoft Windows App) re-arms its keyboard grab with
        // the remote host over hundreds of ms, so at 60ms every keystroke was
        // dropped. 200ms covers that re-grab without penalizing an already
        // armed interactive stream on every text chunk.
        let foreground_settle_ms = foreground_settle_ms(pid, apps::frontmost_pid());
        // The caller's early AXEnabled read skips a foreground call into a
        // background app; read it here, after activation, before any key.
        let ensure_enabled = || match element_ptr_and_idx {
            Some((ptr, _)) => crate::input::ax_actions::ensure_ax_action_enabled_after_activation(
                ptr,
                "type_text",
            ),
            None => Ok(()),
        };
        let do_type = |element: Option<(usize, Option<usize>)>,
                       focus_already_written: bool,
                       exact_keys_window: Option<u32>| {
            ensure_enabled()?;
            cgevent_type_verified(
                KeyReceiver {
                    pid,
                    window_id,
                    element,
                },
                KeyTextRequest {
                    text,
                    delay_ms,
                    settle_ms: foreground_settle_ms,
                    replace,
                    single_terminal_return: chromium_native_submission,
                    is_terminal_target,
                },
                before.as_deref(),
                KeyFocusChecks {
                    exact_focus: focused_key_route,
                    recheck_editability_after_settle: !late_fg_targeted,
                    focus_already_written,
                    exact_keys_window,
                    prior: if window_id.is_some() {
                        cua_driver_core::mutation::PriorInput::MayHaveDelivered
                    } else {
                        prior
                    },
                },
            )
        };
        let ((verified, delivered_chars, ax_replacement, document), fronted) = match window_id {
            Some(wid) if key_forwarder_target => {
                // Screen Sharing forwards physical HID transitions to the
                // guest. PID-routed Unicode events all carry keycode 0 (the A
                // key), so a guest sees "aaaa"; modifier flags alone likewise
                // turn Cmd+V into plain "v". The explicit foreground rung may
                // safely use the global HID queue while the exact target is
                // guarded and restored.
                crate::input::skylight::with_foreground_hid_activation(
                    pid as libc::pid_t,
                    wid,
                    || {
                        late_fg_cell_check(pid, Some(wid), late_fg_targeted)?;
                        ensure_enabled()?;
                        if let Some((ptr, _)) = element_ptr_and_idx {
                            let settable = unsafe {
                                crate::ax::write_outcome::query_settable(
                                    ptr as AXUIElementRef,
                                    "AXFocused",
                                )
                            };
                            focus_write_with(
                                settable,
                                cua_driver_core::mutation::PriorInput::MayHaveDelivered,
                                || crate::input::ax_actions::focus_element_raw(ptr),
                            )?;
                        }
                        if foreground_settle_ms > 0 {
                            std::thread::sleep(std::time::Duration::from_millis(
                                foreground_settle_ms,
                            ));
                        }
                        late_fg_cell_check(pid, Some(wid), late_fg_targeted)?;
                        if let Some((ptr, _)) = element_ptr_and_idx {
                            if !element_has_exact_app_focus(pid, wid, ptr) {
                                anyhow::bail!(
                                    "the retained receiver is not the application's focused element after Screen Sharing activation; no physical key was sent"
                                )
                            }
                        }
                        crate::input::keyboard::type_text_physical_global(prompt, text, delay_ms)
                    },
                )?;
                (
                    (
                        false,
                        None,
                        false,
                        crate::document_edit::DocumentEdited::NotADocument,
                    ),
                    true,
                )
            }
            Some(wid) if is_browser_pid(pid) => {
                // A browser needs a real activation, and its text focus kept.
                // A SkyLight front alone is not a Cocoa activation: the
                // omnibox suggestion window hands the front back to the
                // previous app and the rest of the string is lost. A Cocoa
                // activation re-installs the window's remembered first
                // responder (the page), so keys typed after it miss the
                // omnibox. "file:///…/archive-access.log" arrived as
                // "file://g" (bench CDB-G04, CUA-1223). So: remember the
                // focused field, activate exactly as bring_to_front does, wait
                // until the front holds, put focus back on the field, type,
                // then ask the previous app to take activation back. macOS may
                // refuse that from a background process and leave the browser
                // front, as it already did after a foreground omnibox Return.
                let previous_pid = apps::frontmost_pid().filter(|previous| *previous != pid);
                let remembered_guard = if retained_window_receiver {
                    element_ptr_and_idx.map(|(ptr, _)| unsafe {
                        crate::ax::snapshot::RetainedElement::retain(ptr)
                    })
                } else {
                    None
                };
                let remembered = match (&remembered_guard, element_ptr_and_idx) {
                    (Some(guard), _) => Some(guard.as_ptr() as AXUIElementRef),
                    (None, Some(_)) => None,
                    (None, None) => unsafe {
                        crate::ax::exact_target::focused_element_in_window(pid, wid)
                    },
                };
                // The caret or selection (cmd+L selects the whole URL) is
                // part of what activation resets: keep it too.
                let selection = remembered
                    .and_then(|element| unsafe { copy_raw_attr(element, SELECTED_RANGE) });
                super::bring_to_front::activate_exact_window_blocking(pid, wid);
                await_front_settled(pid, wid);
                let mut typed_delivery = (
                    false,
                    None,
                    false,
                    crate::document_edit::DocumentEdited::NotADocument,
                );
                let fronted =
                    crate::input::skylight::with_foreground_assist(pid as libc::pid_t, wid, || {
                        if let Some(element) = remembered {
                            let settable = unsafe {
                                crate::ax::write_outcome::query_settable(element, "AXFocused")
                            };
                            focus_write_with(
                                settable,
                                cua_driver_core::mutation::PriorInput::MayHaveDelivered,
                                || crate::input::ax_actions::focus_element_raw(element as usize),
                            )?;
                            if let Some(selection) = selection {
                                let settable = unsafe {
                                    crate::ax::write_outcome::query_settable(
                                        element,
                                        SELECTED_RANGE,
                                    )
                                };
                                restore_range_with(
                                    settable,
                                    cua_driver_core::mutation::PriorInput::MayHaveDelivered,
                                    || unsafe { set_raw_attr(element, SELECTED_RANGE, selection) },
                                )?;
                            }
                        }
                        late_fg_cell_check(pid, Some(wid), late_fg_targeted)?;
                        // The remembered field is focused again; the read-back
                        // follows the focused element.
                        typed_delivery =
                            do_type(element_ptr_and_idx, remembered.is_some(), Some(wid))?;
                        Ok(())
                    });
                unsafe {
                    if let Some(selection) = selection {
                        CFRelease(selection);
                    }
                    if remembered_guard.is_none() {
                        if let Some(element) = remembered {
                            CFRelease(element as core_foundation::base::CFTypeRef);
                        }
                    }
                }
                if let Some(previous_pid) = previous_pid {
                    super::bring_to_front::reactivate_application(previous_pid);
                }
                (typed_delivery, fronted?)
            }
            Some(wid) => {
                // Front → type → restore. The closure returns the read-back
                // result; with_foreground_assist returns whether it actually
                // fronted (Ok(false) when the fronting SPIs are unavailable —
                // the keystrokes still ran, just as background input).
                let mut typed_delivery = (
                    false,
                    None,
                    false,
                    crate::document_edit::DocumentEdited::NotADocument,
                );
                let fronted = crate::input::skylight::with_foreground_assist(
                    pid as libc::pid_t,
                    wid,
                    || {
                        late_fg_cell_check(pid, Some(wid), late_fg_targeted)?;
                        typed_delivery = do_type(element_ptr_and_idx, false, Some(wid))?;
                        Ok(())
                    },
                )?;
                (typed_delivery, fronted)
            }
            // No window to front — best-effort background keystrokes instead.
            None => (do_type(element_ptr_and_idx, false, None)?, false),
        };
        // Only claim the `_fg` path when a front actually happened; when no
        // foregrounding occurred (no window, or SPIs unavailable) these were
        // background keystrokes and `path` must say so honestly.
        return Ok(TypeTextDelivery::Typed(TypeTextOutcome {
            detail: if ax_replacement {
                format!(" via native whole-field replacement{}", document.note())
            } else {
                format!(" via foreground keystrokes ({delay_ms}ms delay)")
            },
            path: if ax_replacement {
                PATH_AX
            } else if fronted {
                PATH_KEY_EVENTS_FG
            } else {
                PATH_KEY_EVENTS
            },
            delivered_chars: if before_withheld {
                None
            } else {
                reported(
                    (verified, delivered_chars),
                    is_terminal_target || delay_ms == 0,
                )
                .1
            },
            verified: verified && !before_withheld,
            web_area: classify_target_web_area(pid, element_ptr_and_idx, window_id),
        }));
    }

    // --- Background rung 0: terminal emulator → CGEvent only (AX is dropped). ---
    if is_terminal_target {
        // The semantic-only and synthesis-budget refusals already ran before
        // the read-back above.
        tracing::debug!(
            "type_text: pid {pid} is a terminal emulator; skipping AX value-set, \
             using CGEvent key-event synthesis"
        );
        let (verified, delivered_chars, _, _) = cgevent_type_verified(
            KeyReceiver {
                pid,
                window_id,
                element: element_ptr_and_idx,
            },
            KeyTextRequest {
                text,
                delay_ms,
                settle_ms: 0,
                replace,
                single_terminal_return: chromium_native_submission,
                is_terminal_target: true,
            },
            before.as_deref(),
            KeyFocusChecks {
                exact_focus: focused_key_route,
                recheck_editability_after_settle: false,
                prior,
                focus_already_written: false,
                exact_keys_window: None,
            },
        )?;
        return Ok(TypeTextDelivery::Typed(TypeTextOutcome {
            detail: format!(" via CGEvent (terminal emulator, {delay_ms}ms delay)"),
            path: PATH_KEY_EVENTS,
            verified: verified && !before_withheld,
            delivered_chars: if before_withheld {
                None
            } else {
                reported((verified, delivered_chars), true).1
            },
            web_area: classify_target_web_area(pid, element_ptr_and_idx, window_id),
        }));
    }

    // --- Background rung 1: AX SelectedText write (element or focused). ---
    // Without an explicit element, a window-addressed request may only write
    // to the focused element when it provably belongs to the exact target
    // window — a sibling window's focused field is not the requested target.
    let ax_target: Option<(AXUIElementRef, bool, Option<usize>)> = match element_ptr_and_idx {
        Some((ptr, idx)) => Some((ptr as AXUIElementRef, /*owns=*/ false, idx)),
        None => match window_id {
            Some(wid) => unsafe { crate::ax::exact_target::focused_element_in_window(pid, wid) }
                .map(|el| (el, /*owns=*/ true, None)),
            None => {
                unsafe { focused_element_of_pid(pid) }.map(|el| (el, /*owns=*/ true, None))
            }
        },
    };
    // Untargeted background text goes to whatever the window has focused.
    // When that is not a text input (a Finder list, say), key events do not
    // type: they drive the view instead (Finder's type-to-select moved the
    // selection to another file, and the next Return renamed the wrong
    // item). Refuse before anything is sent.
    if !explicit_target && window_id.is_some() {
        let accepts_text = match ax_target {
            Some((element, _, _)) => unsafe {
                focused_accepts_text(element)
                    || focused_is_editor_surface(pid, element)
                    || target_in_web_area(pid, Some((element as usize, None)), window_id)
            },
            // No focused element, but the window is the confirmed key window:
            // post the keys to it, as press_key does.
            None => unfocused_window_accepts_keys(key_window_confirmed, &bundle_id_of(pid)),
        };
        if !accepts_text {
            if let Some((element, true, _)) = ax_target {
                unsafe { CFRelease(element as _) };
            }
            return Ok(TypeTextDelivery::Refused(no_focused_text_input_refusal(
                ax_target.is_some(),
            )));
        }
    }

    // LibreOffice aborts inside its own accessibility insert
    // (`ImpEditEngine::ImpInsertText`) when an `AXSelectedText` write replaces
    // a selection in an edit field such as Calc's formula-bar input line, and
    // now and then on a plain insert (#7552). Keys posted to its window edit
    // the same field safely (#7186), so the AX write is skipped there.
    let ax_insert_safe = ax_target.is_none()
        || ax_selected_text_insert_is_safe(crate::input::pointer_toolkit::detect(pid));
    let ax_target = match ax_target {
        Some((element, owns, _)) if !ax_insert_safe => {
            if owns {
                unsafe { CFRelease(element as _) };
            }
            tracing::debug!(
                "type_text: pid {pid} is LibreOffice (VCL); skipping the AXSelectedText \
                 insert, which aborts it (#7552)"
            );
            None
        }
        target => target,
    };

    let ax_attempt = AxAttempt::NotAttempted;
    if force_key_events {
        if let Some((element, true, _)) = ax_target {
            unsafe { CFRelease(element as _) };
        }
    } else if let Some((element, owns, idx_opt)) = ax_target {
        let role = unsafe { copy_string_attr(element, "AXRole") }.unwrap_or_default();
        let subrole = unsafe { copy_string_attr(element, "AXSubrole") };
        let title = unsafe { copy_string_attr(element, "AXTitle") }.unwrap_or_default();
        let mut selection = if before_withheld {
            None
        } else {
            unsafe { selected_range(element) }
        };
        if let Some(end_utf16) = should_collapse_focus_select_all(
            replace,
            focus_just_acquired,
            &role,
            subrole.as_deref(),
            before.as_deref(),
            selection,
        ) {
            if let Some(collapsed) = unsafe { collapse_selection_to_end(element, end_utf16) } {
                selection = Some(collapsed);
            }
        }
        // A single-line field drops an inserted newline and never submits, and
        // typing the line again after it doubled the text (Safari's address bar
        // searched for "netflix.com netflix.com"). Insert the line alone, then
        // send its Return once the insert and the field's focus are proven. The
        // Return is a pid-routed key, so a semantic-only request never splits.
        let keyboard_allowed = matches!(keyboard_policy, BackgroundKeyboardPolicy::Allowed);
        let submit_body = keyboard_allowed
            .then(|| single_line_submit_body(&role, text))
            .flatten();
        let ax_text = submit_body.unwrap_or(text);
        let bound = element_ptr_and_idx.is_some_and(|(ptr, _)| ptr == element as usize)
            && window_id.is_some_and(|wid| element_in_requested_window(pid, wid, element as usize));
        let settable =
            unsafe { crate::ax::write_outcome::query_settable(element, "AXSelectedText") };
        let insertion = insert_ax_write(
            before_withheld,
            TextWriteContext { settable, prior },
            || unsafe { set_string_attr(element, "AXSelectedText", ax_text) },
            || {
                crate::ax::write_outcome::read_value_if_allowed(
                    &mut crate::ax::label_reader::NativeLabelReader,
                    element,
                )
            },
        );
        let insertion = match insertion {
            Ok(insertion) => insertion,
            Err(error) => {
                if owns {
                    unsafe { CFRelease(element as _) };
                }
                return Err(error.into());
            }
        };
        match insertion {
            InsertRead::Unsupported => {
                if owns {
                    unsafe { CFRelease(element as _) };
                }
            }
            InsertRead::Withheld { .. } => {
                let document =
                    unsafe { crate::document_edit::document_status_without_value(element) };
                let outcome_web_area =
                    classify_target_web_area(pid, Some((element as usize, idx_opt)), window_id);
                if owns {
                    unsafe { CFRelease(element as _) };
                }
                return Ok(TypeTextDelivery::Typed(withheld_ax_insert_outcome(
                    &role,
                    &title,
                    document,
                    outcome_web_area,
                )));
            }
            InsertRead::Readable {
                error: _,
                value: after,
            } => {
                let outcome_web_area =
                    classify_target_web_area(pid, Some((element as usize, idx_opt)), window_id);
                let web_untrusted = target_readback_is_untrusted(
                    outcome_web_area,
                    crate::browser::electron_js::ElectronJs::is_electron(pid),
                );
                let ax_progress = if web_untrusted {
                    TypedProgress::Unverifiable
                } else {
                    ax_insert_progress(
                        before.as_deref(),
                        after.as_deref(),
                        ax_text,
                        selection,
                        bound,
                    )
                };
                // An AX insert bypasses NSTextView's edit model, so a document is
                // not marked edited and would never save the new text (DS-07).
                let document = document_after_ax_insert(ax_progress, || unsafe {
                    crate::document_edit::ensure_marked_after_ax_write(pid, element, false)
                });
                // A single-line submit: the Return goes out only after the
                // insert is proven and the written field holds keyboard focus,
                // checked while the element is still live. `Complete` needs a
                // bound target, so the window is known whenever focus is asked.
                let step = submit_step(
                    submit_body,
                    ax_progress,
                    || {
                        let Some(wid) = window_id else {
                            return (false, false);
                        };
                        let ptr = element as usize;
                        if element_has_exact_app_focus(pid, wid, ptr) {
                            return (true, false);
                        }
                        let _ = crate::input::ax_actions::focus_element(ptr);
                        (element_has_exact_app_focus(pid, wid, ptr), true)
                    },
                    || crate::input::keyboard::press_key(pid, "return", &[]),
                );
                if owns {
                    unsafe {
                        CFRelease(element as _);
                    }
                }
                let idx_str = || idx_opt.map(|i| format!(" [{i}]")).unwrap_or_default();
                match step {
                    SubmitStep::NotASubmit => {}
                    SubmitStep::Submitted { focused_first } => {
                        let focused = if focused_first {
                            ", focused the field"
                        } else {
                            ""
                        };
                        return Ok(TypeTextDelivery::Typed(TypeTextOutcome {
                            detail: format!(
                                " into{} {role} \"{title}\"{}{focused}, then pressed Return",
                                idx_str(),
                                document.note().trim_end_matches('.')
                            ),
                            path: PATH_AX,
                            verified: true,
                            delivered_chars: Some(text.chars().count()),
                            web_area: outcome_web_area,
                        }));
                    }
                    SubmitStep::LineWithoutReturn { suffix } => {
                        return Ok(TypeTextDelivery::LineWithoutReturn(TypeTextOutcome {
                            detail: format!(
                                " into{} {role} \"{title}\"{}{suffix}",
                                idx_str(),
                                document.note().trim_end_matches('.')
                            ),
                            path: PATH_AX,
                            verified: false,
                            delivered_chars: submit_body.map(|body| body.chars().count()),
                            web_area: outcome_web_area,
                        }));
                    }
                    SubmitStep::InsertNotProven(reason) => {
                        let reason = reason.reason();
                        let (detail, delivered_chars) = match ax_progress {
                            TypedProgress::Partial(delivered) => (
                                format!(
                                    " via partial AX write into{} {role} \"{title}\"; delivered \
                                     {delivered} char(s), and Return was not sent because {reason}",
                                    idx_str()
                                ),
                                Some(delivered),
                            ),
                            _ => (
                                format!(
                                    " via AX write into{} {role} \"{title}\"; Return was not sent \
                                     because {reason}",
                                    idx_str()
                                ),
                                None,
                            ),
                        };
                        return Ok(TypeTextDelivery::Typed(TypeTextOutcome {
                            detail,
                            path: PATH_AX,
                            verified: false,
                            delivered_chars,
                            web_area: outcome_web_area,
                        }));
                    }
                }
                if ax_progress == TypedProgress::Complete {
                    let idx_str = idx_opt.map(|i| format!(" [{i}]")).unwrap_or_default();
                    return Ok(TypeTextDelivery::Typed(TypeTextOutcome {
                        detail: format!(
                            " into{idx_str} {role} \"{title}\"{}",
                            document.note().trim_end_matches('.')
                        ),
                        path: PATH_AX,
                        verified: true,
                        delivered_chars: Some(text.chars().count()),
                        web_area: outcome_web_area,
                    }));
                }
                if let TypedProgress::Partial(delivered_chars) = ax_progress {
                    let idx_str = idx_opt.map(|i| format!(" [{i}]")).unwrap_or_default();
                    return Ok(TypeTextDelivery::Typed(TypeTextOutcome {
                        detail: format!(" via partial AX write into{idx_str} {role} \"{title}\""),
                        path: PATH_AX,
                        verified: false,
                        delivered_chars: Some(delivered_chars),
                        web_area: outcome_web_area,
                    }));
                }
                return Ok(TypeTextDelivery::Typed(TypeTextOutcome {
                    detail: format!(
                        " via AX write into {role} \"{title}\"; delivery could not be confirmed"
                    ),
                    path: PATH_AX,
                    verified: false,
                    delivered_chars: None,
                    web_area: outcome_web_area,
                }));
            }
        }
    } else {
        tracing::debug!("No focused element for pid {pid}; using CGEvent keystrokes");
    }

    // The semantic AX rung did not land and this request is restricted to it:
    // the process-scoped CGEvent rung could reach a sibling window, so return
    // the structured refusal instead of escalating.
    if let BackgroundKeyboardPolicy::SemanticOnly(refusal) = keyboard_policy {
        return Ok(TypeTextDelivery::Refused(refusal));
    }

    if let Some(refusal) = synthesis_preflight(
        TextDeliveryRoute::UnicodeSynthesis,
        text.chars().count(),
        delay_ms,
    ) {
        return Ok(TypeTextDelivery::SynthesisRefused {
            path: PATH_KEY_EVENTS,
            refusal,
            ax_attempt,
        });
    }

    // --- Background rung 2: CGEvent keystrokes with read-back. ---
    // Never clear here: a partial AX write is rare, and clearing would violate
    // insert-at-cursor semantics.
    if !replace && focus_just_acquired && !before_withheld {
        if let Some((ptr, _)) = element_ptr_and_idx {
            let el = ptr as AXUIElementRef;
            let role = unsafe { copy_string_attr(el, "AXRole") }.unwrap_or_default();
            let subrole = unsafe { copy_string_attr(el, "AXSubrole") };
            let selection = unsafe { selected_range(el) };
            if let Some(end_utf16) = should_collapse_focus_select_all(
                replace,
                focus_just_acquired,
                &role,
                subrole.as_deref(),
                before.as_deref(),
                selection,
            ) {
                let _ = unsafe { collapse_selection_to_end(el, end_utf16) };
            }
        }
    }
    let (verified, delivered_chars, ax_replacement, document) = cgevent_type_verified(
        KeyReceiver {
            pid,
            window_id,
            element: element_ptr_and_idx,
        },
        KeyTextRequest {
            text,
            delay_ms,
            settle_ms: 0,
            replace,
            single_terminal_return: chromium_native_submission,
            is_terminal_target: false,
        },
        before.as_deref(),
        KeyFocusChecks {
            exact_focus: focused_key_route,
            recheck_editability_after_settle: false,
            prior,
            focus_already_written: false,
            exact_keys_window: None,
        },
    )?;
    Ok(TypeTextDelivery::Typed(TypeTextOutcome {
        detail: if ax_replacement {
            format!(" via native whole-field replacement{}", document.note())
        } else {
            format!(" via CGEvent ({delay_ms}ms delay)")
        },
        path: if ax_replacement {
            PATH_AX
        } else {
            PATH_KEY_EVENTS
        },
        verified: verified && !before_withheld,
        delivered_chars: if before_withheld {
            None
        } else if !verified && delay_ms == 0 && delivered_chars != Some(0) {
            None
        } else {
            delivered_chars
        },
        web_area: classify_target_web_area(pid, element_ptr_and_idx, window_id),
    }))
}

/// Whether a focused element takes typed text: a text role, or any element
/// that exposes a text selection (custom text views do).
///
/// # Safety
/// `element` must be a live `AXUIElementRef`.
pub(super) unsafe fn focused_accepts_text(element: AXUIElementRef) -> bool {
    let role = copy_string_attr(element, "AXRole").unwrap_or_default();
    is_text_input_role(&role)
        || copy_raw_attr(element, SELECTED_RANGE).is_some_and(|range| {
            CFRelease(range);
            true
        })
}

pub(super) fn is_text_input_role(role: &str) -> bool {
    matches!(
        role,
        "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField"
    )
}

/// Roles of a focused element that is an editing surface without being a text
/// field: a spreadsheet grid or cell, a document canvas, the scroll view that
/// hosts one (LibreOffice Calc and Writer, Numbers, Pages). Keys typed into
/// them edit the document, so a pid-routed key post is the right route.
/// Lists and outlines stay out: there typed keys move the selection.
fn is_editor_surface_role(role: &str) -> bool {
    matches!(
        role,
        "AXLayoutArea" | "AXLayoutItem" | "AXScrollArea" | "AXTable" | "AXCell" | "AXGroup"
    )
}

/// Apps whose focused views of those roles are file or item browsers, where
/// typed keys drive type-to-select rather than edit.
/// A window with no focused element takes keys only when it is the confirmed
/// key window and the app is not an item browser.
fn unfocused_window_accepts_keys(key_window_confirmed: bool, bundle_id: &str) -> bool {
    key_window_confirmed && !is_item_browser_app(bundle_id)
}

fn bundle_id_of(pid: i32) -> String {
    crate::apps::bundle_id_for_pid(pid).unwrap_or_default()
}

fn is_item_browser_app(bundle_id: &str) -> bool {
    matches!(bundle_id, "com.apple.finder" | "com.apple.dock")
}

fn editor_surface_accepts_keys(role: &str, bundle_id: &str) -> bool {
    is_editor_surface_role(role) && !is_item_browser_app(bundle_id)
}

/// Whether the focused element is an editing surface that takes typed keys
/// even though it is not a text field (CUA-1767).
///
/// # Safety
/// `element` must be a live `AXUIElementRef`.
unsafe fn focused_is_editor_surface(pid: i32, element: AXUIElementRef) -> bool {
    let role = copy_string_attr(element, "AXRole").unwrap_or_default();
    if !is_editor_surface_role(&role) {
        return false;
    }
    let bundle_id = crate::apps::bundle_id_for_pid(pid).unwrap_or_default();
    editor_surface_accepts_keys(&role, &bundle_id)
}

const NO_FOCUSED_TEXT_INPUT: &str = "no_focused_text_input";

/// Recheck the focused element inside an activated foreground delivery
/// closure, before typing. Fails closed on a non-editing cell or an
/// unreadable focus.
fn late_fg_cell_check(pid: i32, window_id: Option<u32>, targeted: bool) -> anyhow::Result<()> {
    if targeted {
        return Ok(());
    }
    match unsafe { super::not_editable::classify_untargeted(pid, window_id) } {
        crate::ax::editable::CellVerdict::NotCell | crate::ax::editable::CellVerdict::Editing => {
            Ok(())
        }
        crate::ax::editable::CellVerdict::NotEditing => anyhow::bail!(
            "not_editable: the focused element after activation is a non-editing cell; no text              was sent"
        ),
        crate::ax::editable::CellVerdict::Unreadable => anyhow::bail!(
            "no_focused_text_input: the focused element after activation could not be read; no              text was sent"
        ),
    }
}

fn no_focused_text_input_refusal(
    something_focused: bool,
) -> cua_driver_core::background_input::BackgroundRefusal {
    let what = if something_focused {
        "the focused element in this window is not a text input"
    } else {
        "no element in this window has keyboard focus"
    };
    cua_driver_core::background_input::BackgroundRefusal {
        code: NO_FOCUSED_TEXT_INPUT,
        reason: format!(
            "{what}, so typed keys would act on the window instead (in Finder they move the \
             selection by type-to-select). Nothing was sent. Pass the field's element_token, or \
             x,y to focus it by pixel first. To rename a file in Finder, use set_value on its \
             name cell."
        ),
        advice: Some("px"),
    }
}

// ── Temporary restore of a minimized window (400-F1 wp2) ────────────────────

/// Whether a minimized window may be restored for one action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RestoreDecision {
    /// The window is visible: nothing to restore.
    NotNeeded,
    /// Proven minimized in a visible app: restore it for the action.
    Restore,
    /// The app is hidden, or a state is unknown: keep the existing refusal.
    Refuse,
}

pub(super) fn restore_decision(
    minimized: Option<bool>,
    app_hidden: Option<bool>,
) -> RestoreDecision {
    if app_hidden != Some(false) {
        return RestoreDecision::Refuse;
    }
    match minimized {
        Some(true) => RestoreDecision::Restore,
        Some(false) => RestoreDecision::NotNeeded,
        None => RestoreDecision::Refuse,
    }
}

#[cfg(test)]
mod selection_outcome_tests {
    use super::*;
    use crate::ax::bindings::{kAXErrorAPIDisabled, kAXErrorCannotComplete};
    use crate::ax::write_outcome::Settable;
    use cua_driver_core::mutation::{Postcondition, PriorInput};
    use std::cell::Cell;

    #[test]
    fn focus_error_stops_before_range_and_preserves_prior() {
        let calls = Cell::new(0);
        let error = focus_write_with(Settable::Yes, PriorInput::None, || {
            calls.set(calls.get() + 1);
            kAXErrorCannotComplete
        })
        .unwrap_err();
        assert_eq!(calls.get(), 1);
        assert_eq!(
            error
                .chain
                .error_disposition(Postcondition::Indeterminate, false),
            Some(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP)
        );
        let denied = focus_write_with(Settable::Yes, PriorInput::MayHaveDelivered, || {
            kAXErrorAPIDisabled
        })
        .unwrap_err();
        assert!(!denied.chain.no_input());
        assert_eq!(
            denied
                .chain
                .error_disposition(Postcondition::Indeterminate, false),
            Some(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP)
        );
        assert!(focus_write_with(Settable::Yes, PriorInput::None, || kAXErrorSuccess).is_ok());
        let range_error = restore_range_with(Settable::Yes, PriorInput::MayHaveDelivered, || {
            kAXErrorCannotComplete
        })
        .unwrap_err();
        assert_eq!(
            range_error
                .chain
                .error_disposition(Postcondition::Indeterminate, false),
            Some(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP)
        );
        assert_eq!(
            prior_for_receipt(Some(super::super::not_editable::FocusDispatch::SentAx)),
            PriorInput::MayHaveDelivered
        );
        assert_eq!(
            prior_for_key_entry(
                PriorInput::None,
                crate::input::skylight::KeyEntry {
                    records_uncertain: true,
                    ..Default::default()
                }
            ),
            PriorInput::MayHaveDelivered
        );
        let scope = scope_entry_failure(
            crate::input::skylight::ScopeEntryError {
                reason: "unconfirmed".into(),
                entry: crate::input::skylight::KeyEntry {
                    records_uncertain: true,
                    ..Default::default()
                },
                hand_back: Some(crate::input::skylight::HandBack::Deferred),
            },
            PriorInput::None,
        );
        let result = text_delivery_failure("type_text", &scope.into());
        assert_eq!(result.structured_content.unwrap()["effect"], "unverifiable");
        assert_eq!(
            result.disposition,
            Some(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP)
        );
        let scope = scope_entry_failure(
            crate::input::skylight::ScopeEntryError {
                reason: "unconfirmed".into(),
                entry: Default::default(),
                hand_back: None,
            },
            PriorInput::None,
        );
        let result = text_delivery_failure("type_text", &scope.into());
        assert_eq!(result.structured_content.unwrap()["effect"], "refused");
        assert_eq!(
            result.disposition,
            Some(cua_driver_contract::ErrorDisposition::NOT_DELIVERED)
        );
    }

    #[test]
    fn select_all_keeps_preflight_allocation_write_and_confirmation_distinct() {
        let calls = Cell::new(0);
        let absent = select_entire_with(
            Settable::No,
            PriorInput::None,
            || panic!("unsupported must not allocate"),
            || panic!("unsupported must not write"),
            || panic!("unsupported must not confirm"),
        );
        assert!(matches!(absent, FullSelection::Unsupported));
        let alloc = select_entire_with(
            Settable::Yes,
            PriorInput::None,
            || false,
            || panic!("allocation failed"),
            || panic!("allocation failed"),
        );
        let FullSelection::AllocationFailed(chain) = alloc else {
            panic!("allocation failure was lost");
        };
        assert!(chain.no_input());
        for error in [kAXErrorCannotComplete, kAXErrorAPIDisabled] {
            let result = select_entire_with(
                Settable::Yes,
                PriorInput::MayHaveDelivered,
                || true,
                || {
                    calls.set(calls.get() + 1);
                    error
                },
                || panic!("failed write must not be confirmed"),
            );
            let FullSelection::NativeFailed(raw, chain) = result else {
                panic!("native error was lost");
            };
            assert_eq!(raw, error);
            assert_eq!(
                chain.error_disposition(Postcondition::Indeterminate, false),
                Some(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP)
            );
        }
        assert_eq!(calls.get(), 2);
        let result = select_entire_with(
            Settable::Yes,
            PriorInput::None,
            || true,
            || kAXErrorSuccess,
            || false,
        );
        let FullSelection::Unconfirmed(chain) = result else {
            panic!("confirmation failure was lost");
        };
        assert_eq!(
            chain.error_disposition(Postcondition::Indeterminate, false),
            Some(cua_driver_contract::ErrorDisposition::DELIVERED)
        );
        assert!(matches!(
            select_entire_with(
                Settable::Yes,
                PriorInput::None,
                || true,
                || kAXErrorSuccess,
                || true
            ),
            FullSelection::Selected
        ));
    }
}

#[cfg(test)]
mod u32_outcome_tests {
    use super::*;
    use crate::ax::bindings::{kAXErrorCannotComplete, kAXErrorIllegalArgument};
    use crate::ax::write_outcome::Settable;
    use crate::ax::write_outcome::{ValueObs, ValueRead};
    use crate::document_edit::DocumentEdited;
    use cua_driver_core::mutation::PriorInput;
    use std::cell::Cell;

    fn replacement_unconfirmed_sends_no_document_keys(attribute: &str) {
        use cua_driver_core::mutation::{ChainResult, Postcondition, WriteOutcome};
        for after in [Some("old"), None, Some("unexpected")] {
            let keys = Cell::new(0);
            let (verified, delivered, document) = replace_ax_with(
                attribute,
                "old",
                "new",
                TextWriteContext {
                    settable: Settable::Yes,
                    prior: PriorInput::MayHaveDelivered,
                },
                || kAXErrorSuccess,
                || {
                    keys.set(keys.get() + 2);
                    DocumentEdited::Marked
                },
                || {
                    await_replacement_delivery_with(
                        "new",
                        || after.map(str::to_owned),
                        || true,
                        || panic!("deadline has expired"),
                    )
                },
            )
            .unwrap();
            assert_eq!(
                keys.get(),
                0,
                "{attribute}: unconfirmed readback {after:?} must not send document keys"
            );
            assert!(!verified);
            assert_eq!(delivered, None);
            let document =
                replacement_document_after_verification(verified, "old", "new", document, || {
                    DocumentEdited::NotMarked
                });
            let result = type_text_outcome_result(
                TypeTextOutcome {
                    detail: format!(" via native whole-field replacement{}", document.note()),
                    path: PATH_AX,
                    verified,
                    delivered_chars: delivered,
                    web_area: WebAreaClassification::NonWebContent,
                },
                3,
                false,
                false,
                "",
                false,
            );
            assert_eq!(
                result.structured_content.as_ref().unwrap()["effect"],
                "unverifiable"
            );
            assert_ne!(result.is_error, Some(true));
            assert!(result.content.iter().any(|item| matches!(item, cua_driver_core::protocol::Content::Text { text, .. } if text.contains("may keep the old content"))));
            let native = crate::ax::write_outcome::native_write_outcome(
                crate::ax::write_outcome::NativeWriteKind::SetAttribute,
                true,
                &Settable::Yes,
                kAXErrorSuccess,
            );
            assert_eq!(native, WriteOutcome::Delivered);
            let chain =
                ChainResult::from_recorded(vec![native], PriorInput::MayHaveDelivered).unwrap();
            assert_eq!(
                chain.error_disposition(Postcondition::Indeterminate, false),
                Some(cua_driver_contract::ErrorDisposition::DELIVERED)
            );
        }
        let events = std::cell::RefCell::new(Vec::new());
        let (verified, delivered, document) = replace_ax_with(
            attribute,
            "old",
            "new",
            TextWriteContext {
                settable: Settable::Yes,
                prior: PriorInput::MayHaveDelivered,
            },
            || {
                events.borrow_mut().push("write");
                kAXErrorSuccess
            },
            || {
                events.borrow_mut().push("mark");
                DocumentEdited::Marked
            },
            || {
                events.borrow_mut().push("read");
                (true, Some(3))
            },
        )
        .unwrap();
        assert_eq!(*events.borrow(), ["write", "read", "mark"]);
        assert!(verified);
        assert_eq!(delivered, Some(3));
        assert_eq!(document, DocumentEdited::Marked);
    }

    #[test]
    fn replace_axvalue_unconfirmed_readback_never_marks_document() {
        replacement_unconfirmed_sends_no_document_keys("AXValue");
    }

    #[test]
    fn replace_selected_text_unconfirmed_readback_never_marks_document() {
        replacement_unconfirmed_sends_no_document_keys("AXSelectedText");
    }

    #[test]
    fn replace_axvalue_timeout_with_matching_readback_sends_no_document_keys() {
        let marks = Cell::new(0);
        let result = replace_ax_with(
            "AXValue",
            "old",
            "new",
            TextWriteContext {
                settable: Settable::Yes,
                prior: PriorInput::MayHaveDelivered,
            },
            || kAXErrorCannotComplete,
            || {
                marks.set(marks.get() + 1);
                DocumentEdited::NotMarked
            },
            || panic!("late matching readback must not run after timeout"),
        );
        assert_eq!(marks.get(), 0, "uncertain write must not mark the document");
        let error = result.unwrap_err();
        let projected = text_delivery_failure("type_text failed", &error);
        assert_eq!(
            projected.structured_content.unwrap()["effect"],
            "unverifiable"
        );
        assert_eq!(
            projected.disposition,
            Some(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP)
        );
    }

    #[test]
    fn replace_selected_text_illegal_argument_is_sent_unconfirmed() {
        let marks = Cell::new(0);
        let result = replace_ax_with(
            "AXSelectedText",
            "old",
            "new",
            TextWriteContext {
                settable: Settable::Yes,
                prior: PriorInput::MayHaveDelivered,
            },
            || kAXErrorIllegalArgument,
            || {
                marks.set(marks.get() + 1);
                DocumentEdited::NotMarked
            },
            || panic!("illegal argument must not be promoted by readback"),
        );
        let error = result.unwrap_err();
        assert!(error
            .to_string()
            .contains(&kAXErrorIllegalArgument.to_string()));
        let projected = text_delivery_failure("type_text failed", &error);
        assert_eq!(
            projected.structured_content.unwrap()["effect"],
            "unverifiable"
        );
        assert_eq!(
            projected.disposition,
            Some(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP)
        );
        assert_eq!(marks.get(), 0);
        let (_, _, document) = replace_ax_with(
            "AXSelectedText",
            "old",
            "new",
            TextWriteContext {
                settable: Settable::Yes,
                prior: PriorInput::MayHaveDelivered,
            },
            || kAXErrorSuccess,
            || DocumentEdited::NotMarked,
            || (true, Some(3)),
        )
        .unwrap();
        assert!(document.note().contains("may keep the old content"));
        let projected = type_text_outcome_result(
            TypeTextOutcome {
                detail: format!(" via native whole-field replacement{}", document.note()),
                path: PATH_AX,
                verified: true,
                delivered_chars: Some(3),
                web_area: WebAreaClassification::NonWebContent,
            },
            3,
            false,
            false,
            "",
            false,
        );
        assert!(projected.content.iter().any(|item| matches!(item, cua_driver_core::protocol::Content::Text { text, .. } if text.contains("may keep the old content"))));
    }

    #[test]
    fn insert_timeout_never_falls_through_to_keys() {
        let insertion = insert_ax_write(
            false,
            TextWriteContext {
                settable: Settable::Yes,
                prior: PriorInput::MayHaveDelivered,
            },
            || kAXErrorCannotComplete,
            || ValueRead::Allowed(ValueObs::Text("old".into())),
        );
        let keys = Cell::new(0);
        if matches!(&insertion, Ok(InsertRead::Unsupported)) {
            keys.set(keys.get() + 1);
        }
        assert_eq!(keys.get(), 0, "a timed-out insertion must not post keys");
        let error = insertion.err().expect("timeout must remain an error");
        let projected = text_delivery_failure("type_text failed", &error.into());
        assert_eq!(
            projected.structured_content.unwrap()["effect"],
            "unverifiable"
        );
        assert_eq!(
            projected.disposition,
            Some(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP)
        );
        let withheld =
            send_ax_insert_and_read(false, || kAXErrorCannotComplete, || ValueRead::Withheld);
        assert!(
            matches!(withheld, InsertRead::Withheld { error } if error == kAXErrorCannotComplete)
        );
        for observation in [
            ValueRead::Withheld,
            ValueRead::Allowed(ValueObs::Text("old".into())),
            ValueRead::Allowed(ValueObs::Failed(crate::ax::bindings::kAXErrorFailure)),
        ] {
            let writes = Cell::new(0);
            let result = insert_ax_write(
                false,
                TextWriteContext {
                    settable: Settable::Yes,
                    prior: PriorInput::None,
                },
                || {
                    writes.set(writes.get() + 1);
                    kAXErrorSuccess
                },
                || observation,
            );
            assert!(matches!(
                result,
                Ok(InsertRead::Withheld { .. } | InsertRead::Readable { .. })
            ));
            assert_eq!(writes.get(), 1, "a delivered write must never be resent");
        }
        let withheld_error = insert_ax_write(
            false,
            TextWriteContext {
                settable: Settable::Yes,
                prior: PriorInput::None,
            },
            || kAXErrorCannotComplete,
            || ValueRead::Withheld,
        )
        .err()
        .expect("withheld timeout must remain an error");
        assert!(withheld_error
            .message
            .contains(&kAXErrorCannotComplete.to_string()));
        let unsupported = insert_ax_write(
            false,
            TextWriteContext {
                settable: Settable::No,
                prior: PriorInput::None,
            },
            || panic!("unsupported setter must not run"),
            || panic!("unsupported setter must not read"),
        );
        assert!(matches!(unsupported, Ok(InsertRead::Unsupported)));
    }

    #[test]
    fn utf16_selected_splice_requires_exact_bound_target() {
        let progress = ax_insert_progress(Some("😀old"), Some("😀oldx"), "😀", Some((2, 0)), false);
        assert_eq!(
            progress,
            TypedProgress::Unverifiable,
            "a pre-existing substring is not an inserted splice"
        );
        assert_eq!(
            ax_insert_progress(Some("😀old"), Some("😀new"), "new", Some((2, 3)), true),
            TypedProgress::Complete
        );
        assert_eq!(
            ax_insert_progress(Some("😀old"), Some("😀ne"), "new", Some((2, 3)), true),
            TypedProgress::Partial(2)
        );
        assert_eq!(
            ax_insert_progress(Some("😀old"), Some("😀new"), "new", Some((1, 1)), true),
            TypedProgress::Unverifiable
        );
        assert_eq!(
            ax_insert_progress(
                Some("😀old"),
                Some("😀new"),
                "new",
                Some((usize::MAX, 2)),
                true
            ),
            TypedProgress::Unverifiable
        );
        assert_eq!(
            ax_insert_progress(Some("😀old"), Some("😀new"), "new", None, true),
            TypedProgress::Unverifiable
        );
        let progress = ax_insert_progress(Some("a😀"), Some("a😀"), "😀", Some((1, 2)), true);
        let keys = Cell::new(0);
        let _document = document_after_ax_insert(progress, || {
            keys.set(keys.get() + 2);
            DocumentEdited::Marked
        });
        assert_eq!(
            keys.get(),
            0,
            "an unchanged selected splice must not send document keys"
        );
        assert_eq!(progress, TypedProgress::Unchanged);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn focus_abort_payload_contains_delivered_count() {
        let error = anyhow::Error::new(super::TextFocusAbort { sent: 3 });
        let result = super::text_delivery_failure("typing failed", &error);
        let payload = result.structured_content.unwrap();
        assert_eq!(payload["characters_sent"], 3);
        assert_eq!(payload["focus_confirmed"], false);
        assert_eq!(payload["effect"], "unverifiable");
    }
    #[test]
    fn focus_change_during_clipboard_preparation_sends_no_paste() {
        use crate::input::keyboard::{
            run_pasteboard_transaction, PasteRestoration, PasteSequenceAbort, PasteboardBackend,
            PasteboardItemSnapshot,
        };
        use std::cell::Cell;
        struct Clipboard<'a> {
            count: isize,
            items: Vec<PasteboardItemSnapshot>,
            focus: &'a Cell<bool>,
        }
        impl PasteboardBackend for Clipboard<'_> {
            fn change_count(&self) -> isize {
                self.count
            }
            fn snapshot_items(&self) -> anyhow::Result<Vec<PasteboardItemSnapshot>> {
                Ok(self.items.clone())
            }
            fn write_items(&mut self, items: &[PasteboardItemSnapshot]) -> anyhow::Result<isize> {
                self.count += 1;
                self.items = items.to_vec();
                self.focus.set(false);
                Ok(self.count)
            }
            fn clear(&mut self) -> anyhow::Result<isize> {
                self.count += 1;
                self.items.clear();
                Ok(self.count)
            }
        }
        let focused = Cell::new(true);
        let original = vec![PasteboardItemSnapshot {
            representations: vec![("public.utf8-plain-text".into(), b"old".to_vec())],
        }];
        let mut clipboard = Clipboard {
            count: 0,
            items: original.clone(),
            focus: &focused,
        };
        let sent = Cell::new(false);
        let result = run_pasteboard_transaction(
            &mut clipboard,
            "long sentinel secret",
            || {
                if !super::key_delivery_allowed(false, focused.get()) {
                    return Err(PasteSequenceAbort {
                        posted: 0,
                        reason: "focus changed".into(),
                        clipboard_restored: PasteRestoration::Unknown,
                    }
                    .into());
                }
                sent.set(true);
                Ok(())
            },
            std::time::Duration::ZERO,
        );
        assert!(!sent.get());
        let error = result.unwrap_err();
        assert!(error.downcast_ref::<PasteSequenceAbort>().is_some());
        let projected = super::text_delivery_failure("type_text", &error)
            .structured_content
            .unwrap();
        assert_eq!(projected["paste_sent"], false);
        assert_eq!(projected["clipboard_restored"], "restored");
        assert_eq!(
            clipboard.items[0].representations[0],
            original[0].representations[0]
        );
    }
    #[test]
    fn chromium_submission_return_failure_after_body_is_nonretryable() {
        use super::*;
        use std::cell::RefCell;
        let calls = RefCell::new(Vec::new());
        let error = cgevent_type_verified_with(
            KeyReceiver {
                pid: 42,
                window_id: None,
                element: None,
            },
            KeyTextRequest {
                text: "hello\n",
                delay_ms: 0,
                settle_ms: 0,
                replace: false,
                single_terminal_return: true,
                is_terminal_target: false,
            },
            None,
            KeyFocusChecks {
                exact_focus: false,
                recheck_editability_after_settle: false,
                prior: cua_driver_core::mutation::PriorInput::None,
                focus_already_written: false,
                exact_keys_window: None,
            },
            &|_, text, _| {
                calls.borrow_mut().push(text.to_owned());
                Ok(())
            },
            &|_| {
                calls.borrow_mut().push("return".to_owned());
                Err(anyhow::anyhow!("return failed"))
            },
        )
        .unwrap_err();
        assert_eq!(*calls.borrow(), ["hello", "return"]);
        let result = text_delivery_failure("type_text failed", &error);
        let data = result.structured_content.expect("structured uncertainty");
        assert_eq!(data["code"], "key_delivery_uncertain");
        assert_eq!(data["effect"], "unverifiable");
        assert_eq!(data["retryable"], false);
        assert!(result
            .content
            .iter()
            .any(|item| format!("{item:?}").contains("Read the field")));
    }
    #[test]
    fn replacement_guard_refuses_before_selection_or_delete_key() {
        let sends = std::cell::Cell::new(0);
        let result = super::guarded_replacement_key(
            true,
            || anyhow::anyhow!("window focus unavailable"),
            || {
                sends.set(sends.get() + 1);
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(sends.get(), 0);
    }
    #[test]
    fn a_request_naming_a_sheet_needs_the_sheet_as_key_window() {
        use super::key_window_matches;
        // Sheet 900 attached to window 700; its elements map to 700.
        assert!(key_window_matches(Some(900), 900, || 700, || true));
        assert!(!key_window_matches(Some(700), 900, || 700, || true));
        assert!(!key_window_matches(None, 900, || 700, || true));
        // A sheet token addressed through the parent keeps working.
        assert!(key_window_matches(Some(700), 700, || 700, || false));
        assert!(key_window_matches(Some(700), 701, || 700, || false));
        assert!(!key_window_matches(Some(888), 701, || 700, || false));
    }

    /// DSH-03: a paste that may have landed is not reported as a plain
    /// failure an agent would answer by typing the text again.
    #[test]
    fn a_paste_that_may_have_landed_is_reported_unverifiable() {
        let mut pb_error = None;
        let _ = crate::input::keyboard::run_pasteboard_transaction(
            &mut FailingRestore::default(),
            "text",
            || Ok(()),
            std::time::Duration::ZERO,
        )
        .map_err(|error| pb_error = Some(error));
        let error = pb_error.expect("the restore failed");
        let result = super::text_delivery_failure("type_text failed", &error);
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.expect("structured failure");
        assert_eq!(data["code"], "paste_may_have_landed");
        assert_eq!(data["effect"], "unverifiable");
        assert_eq!(data["clipboard_restored"], false);

        let plain = super::text_delivery_failure("type_text failed", &anyhow::anyhow!("no source"));
        assert_eq!(plain.is_error, Some(true));
        assert!(plain.structured_content.is_none());
    }

    #[test]
    fn key_construction_failure_after_posting_is_unverifiable() {
        let error =
            crate::input::keyboard::key_construction_error(anyhow::anyhow!("key construction"), 1);
        let result = super::text_delivery_failure("type_text failed", &error);
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.expect("structured failure");
        assert_eq!(data["effect"], "unverifiable");
        assert_eq!(data["retryable"], false);
        assert_eq!(data["code"], "key_delivery_uncertain");
    }

    #[derive(Default)]
    struct FailingRestore {
        count: isize,
    }

    impl crate::input::keyboard::PasteboardBackend for FailingRestore {
        fn change_count(&self) -> isize {
            self.count
        }
        fn snapshot_items(
            &self,
        ) -> anyhow::Result<Vec<crate::input::keyboard::PasteboardItemSnapshot>> {
            Ok(Vec::new())
        }
        fn write_items(
            &mut self,
            _: &[crate::input::keyboard::PasteboardItemSnapshot],
        ) -> anyhow::Result<isize> {
            self.count += 1;
            Ok(self.count)
        }
        fn clear(&mut self) -> anyhow::Result<isize> {
            anyhow::bail!("clear failed")
        }
    }

    /// A kitty text view whose `AXValue` writes return `err`. It reads
    /// `before` (blank, as an unfocused kitty reads) until written to, then
    /// `after`.
    struct FakeView {
        err: crate::ax::bindings::AXError,
        before: &'static str,
        after: &'static str,
        writes: std::cell::Cell<usize>,
        reads: std::cell::Cell<usize>,
    }

    impl super::AxTextView for FakeView {
        fn value(&self) -> Option<String> {
            self.reads.set(self.reads.get() + 1);
            let written = self.writes.get() > 0;
            Some(if written { self.after } else { self.before }.to_string())
        }

        fn set_value(&self, _: &str) -> crate::ax::bindings::AXError {
            self.writes.set(self.writes.get() + 1);
            self.err
        }
    }

    fn fake(err: crate::ax::bindings::AXError) -> FakeView {
        FakeView {
            err,
            before: "",
            after: "",
            writes: Default::default(),
            reads: Default::default(),
        }
    }

    /// A completed write is verified once kitty's readable line gains the
    /// text. A line that only became readable proves nothing, and after an
    /// indeterminate error no read-back counts: kitty gaining focus can expose
    /// a line that already held the text.
    #[test]
    fn only_a_completed_kitty_write_is_verified_from_its_read_back() {
        use super::{kitty_delivery, KittyDelivery};
        use crate::ax::bindings::{kAXErrorFailure, kAXErrorSuccess};
        const CANNOT_COMPLETE: crate::ax::bindings::AXError = -25204;
        let shown = |err, before| FakeView {
            before,
            after: "❯ git status",
            ..fake(err)
        };
        let view = shown(kAXErrorSuccess, "❯ ");
        let KittyDelivery::Ax(outcome) = kitty_delivery(Some(&view), "git status") else {
            panic!("a completed write fell back to keys");
        };
        assert!(outcome.verified);
        assert_eq!(outcome.delivered_chars, Some(10));
        let view = shown(kAXErrorSuccess, "");
        let KittyDelivery::Ax(outcome) = kitty_delivery(Some(&view), "git status") else {
            panic!("a completed write fell back to keys");
        };
        assert!(!outcome.verified);
        assert_eq!(outcome.delivered_chars, None);
        assert_eq!(view.reads.get(), 1, "a blank line awaits no read-back");
        for err in [CANNOT_COMPLETE, kAXErrorFailure] {
            let view = shown(err, "❯ ");
            let KittyDelivery::Ax(outcome) = kitty_delivery(Some(&view), "git status") else {
                panic!("error {err} fell back to keys");
            };
            assert!(!outcome.verified, "error {err}");
            assert_eq!(outcome.delivered_chars, None, "error {err}");
            assert_eq!(view.reads.get(), 1, "error {err} awaits no read-back");
        }
    }

    /// Keys follow the AXValue write only when AX refused it outright: after
    /// an indeterminate error, or a write kitty took while unfocused, keys
    /// could type the text a second time.
    #[test]
    fn kitty_text_falls_back_to_keys_only_after_a_refused_ax_write() {
        use super::{kitty_delivery, KittyDelivery};
        use crate::ax::bindings::{
            kAXErrorAPIDisabled, kAXErrorAttributeUnsupported, kAXErrorFailure,
            kAXErrorIllegalArgument, kAXErrorInvalidUIElement, kAXErrorSuccess,
        };
        const CANNOT_COMPLETE: crate::ax::bindings::AXError = -25204;
        for err in [kAXErrorSuccess, CANNOT_COMPLETE, kAXErrorFailure] {
            let view = fake(err);
            let KittyDelivery::Ax(outcome) = kitty_delivery(Some(&view), "git status") else {
                panic!("error {err} fell back to keys");
            };
            assert_eq!(view.writes.get(), 1);
            assert!(!outcome.verified);
            assert_eq!(outcome.delivered_chars, None);
        }
        for err in [
            kAXErrorAttributeUnsupported,
            kAXErrorIllegalArgument,
            kAXErrorInvalidUIElement,
            kAXErrorAPIDisabled,
        ] {
            let view = fake(err);
            assert!(matches!(
                kitty_delivery(Some(&view), "git status"),
                KittyDelivery::Keys
            ));
        }
        assert!(matches!(
            kitty_delivery(None::<&FakeView>, "git status"),
            KittyDelivery::Keys
        ));
    }

    #[test]
    fn a_kitty_insert_lands_only_when_its_line_changed_to_hold_the_text() {
        use super::ax_value_insert_landed;
        assert!(ax_value_insert_landed(
            Some("❯ "),
            Some("❯ git status"),
            "git status"
        ));
        assert!(!ax_value_insert_landed(Some(""), Some(""), "git status"));
        assert!(!ax_value_insert_landed(
            Some("❯ git status"),
            Some("❯ git status"),
            "git status"
        ));
        assert!(!ax_value_insert_landed(None, None, "git status"));
        assert!(!ax_value_insert_landed(
            Some(""),
            Some("❯ git status"),
            "git status"
        ));
        assert!(!ax_value_insert_landed(
            Some("❯ git status\n❯ "),
            Some("❯ git status\n❯ ls"),
            "git status"
        ));
        assert!(ax_value_insert_landed(
            Some("❯ git status\n❯ "),
            Some("❯ git status\n❯ git status"),
            "git status"
        ));
    }

    #[test]
    fn libreoffice_never_takes_an_ax_selected_text_insert() {
        use super::ax_selected_text_insert_is_safe as safe;
        use crate::input::pointer_toolkit::PointerReadingToolkit;
        assert!(!safe(Some(PointerReadingToolkit::Vcl)));
        assert!(safe(None));
        assert!(safe(Some(PointerReadingToolkit::Tk)));
        assert!(safe(Some(PointerReadingToolkit::GdkQuartz)));
    }
    #[test]
    fn unfocused_window_needs_a_confirmed_key_window() {
        assert!(super::unfocused_window_accepts_keys(
            true,
            "org.libreoffice.script"
        ));
        assert!(!super::unfocused_window_accepts_keys(
            false,
            "org.libreoffice.script"
        ));
        assert!(!super::unfocused_window_accepts_keys(
            true,
            "com.apple.finder"
        ));
    }

    #[test]
    fn editor_surfaces_take_keys_but_item_browsers_do_not() {
        for role in ["AXLayoutArea", "AXScrollArea", "AXTable", "AXCell"] {
            assert!(super::editor_surface_accepts_keys(
                role,
                "org.libreoffice.script"
            ));
            assert!(super::editor_surface_accepts_keys(
                role,
                "com.apple.iWork.Numbers"
            ));
            assert!(!super::editor_surface_accepts_keys(
                role,
                "com.apple.finder"
            ));
        }
        for role in ["AXOutline", "AXList", "AXRow", "AXButton", "AXMenuItem", ""] {
            assert!(!super::editor_surface_accepts_keys(
                role,
                "org.libreoffice.script"
            ));
        }
    }

    #[test]
    fn chromium_native_submission_allows_only_one_terminal_newline() {
        assert!(valid_chromium_native_submission("example.com\n"));
        assert!(valid_chromium_native_submission("example.com\r"));
        assert!(valid_chromium_native_submission("example.com\r\n"));
        assert!(valid_chromium_native_submission("\n"));
        assert!(!valid_chromium_native_submission("example.com\nnext"));
        assert!(!valid_chromium_native_submission("example.com\n\n"));
        assert!(!valid_chromium_native_submission("example.com\t"));
        assert!(!valid_chromium_native_submission("example.com"));
    }

    #[test]
    fn browser_identities_take_the_activating_rung() {
        for id in [
            "com.google.Chrome",
            "com.google.Chrome.canary",
            "org.chromium.Chromium",
            "com.brave.Browser",
            "com.microsoft.edgemac",
            "com.vivaldi.Vivaldi",
        ] {
            assert!(super::is_chromium_identity(id), "{id}");
        }
        for id in [
            "org.libreoffice.script",
            "com.apple.TextEdit",
            "com.tinyspeck.slackmacgap",
            "",
        ] {
            assert!(!super::is_chromium_identity(id), "{id}");
        }
    }

    use super::*;

    #[test]
    fn locked_input_is_an_advertised_boolean() {
        assert_eq!(
            def().input_schema["properties"]["locked_input"]["type"],
            "boolean"
        );
    }

    /// A semantic-only policy must refuse the terminal short-circuit before
    /// any CGEvent is posted: terminals have no semantic AX rung, so nothing
    /// safe remains and the carried refusal comes back unchanged.
    #[test]
    fn semantic_only_policy_refuses_terminal_cgevent_rung() {
        let refusal = BackgroundRefusal {
            code: cua_driver_core::background_input::refusal_codes::SAME_PID_KEYBOARD_AMBIGUITY,
            reason: "test".into(),
            advice: None,
        };
        let r = type_text_blocking(
            -1,
            "x",
            None,
            0,
            /*is_terminal_target=*/ true,
            KeyboardRoute {
                delivery_mode: super::super::DeliveryMode::BackgroundPreferred,
                window_id: Some(7),
                keyboard_policy: BackgroundKeyboardPolicy::SemanticOnly(refusal.clone()),
                explicit_target: false,
                key_window_confirmed: false,
                replace: false,
                force_key_events: false,
                chromium_native_candidate: false,
                focused_key_route: false,
                focus_just_acquired: false,
                prior: cua_driver_core::mutation::PriorInput::None,
                prompt: PromptInput::Refuse,
                under_lock: false,
            },
        );
        match r {
            Ok(TypeTextDelivery::Refused(returned)) => assert_eq!(returned, refusal),
            other => panic!("expected a structured refusal, got {:?}", other.is_ok()),
        }
    }

    /// Untargeted background text with nothing text-like focused in the
    /// window is refused before any key event (Finder type-to-select).
    #[test]
    #[ignore = "live: reads accessibility IPC; runs alone in the macOS live lane"]
    fn untargeted_text_without_a_focused_text_input_is_refused() {
        let result = type_text_in_key_window(
            -1,
            "renamed.txt",
            None,
            0,
            /*is_terminal_target=*/ false,
            KeyboardRoute {
                delivery_mode: super::super::DeliveryMode::BackgroundPreferred,
                window_id: Some(7),
                keyboard_policy: BackgroundKeyboardPolicy::Allowed,
                explicit_target: false,
                key_window_confirmed: false,
                replace: false,
                force_key_events: false,
                chromium_native_candidate: false,
                focused_key_route: false,
                focus_just_acquired: false,
                prior: cua_driver_core::mutation::PriorInput::None,
                prompt: PromptInput::Refuse,
                under_lock: false,
            },
        )
        .expect("the refusal is a delivery outcome");
        match result {
            TypeTextDelivery::Refused(refusal) => {
                assert_eq!(refusal.code, NO_FOCUSED_TEXT_INPUT);
                assert!(refusal.reason.contains("Nothing was sent"));
                assert_eq!(refusal.advice, Some("px"));
            }
            _ => panic!("expected the no_focused_text_input refusal"),
        }
    }

    #[test]
    fn text_roles_take_typed_text() {
        for role in ["AXTextField", "AXTextArea", "AXComboBox", "AXSearchField"] {
            assert!(is_text_input_role(role), "{role}");
        }
        for role in ["AXOutline", "AXList", "AXRow", "AXWindow", "AXGroup", ""] {
            assert!(!is_text_input_role(role), "{role}");
        }
        assert!(no_focused_text_input_refusal(true)
            .reason
            .starts_with("the focused element in this window is not a text input"));
        assert!(no_focused_text_input_refusal(false)
            .reason
            .starts_with("no element in this window has keyboard focus"));
    }

    #[test]
    fn oversized_synthesis_is_refused_before_the_terminal_event_path() {
        let text = "x".repeat(6_500);
        let result = type_text_blocking(
            -1,
            &text,
            None,
            0,
            /*is_terminal_target=*/ true,
            KeyboardRoute {
                delivery_mode: super::super::DeliveryMode::BackgroundPreferred,
                window_id: None,
                keyboard_policy: BackgroundKeyboardPolicy::Allowed,
                explicit_target: false,
                key_window_confirmed: false,
                replace: false,
                force_key_events: false,
                chromium_native_candidate: false,
                focused_key_route: false,
                focus_just_acquired: false,
                prior: cua_driver_core::mutation::PriorInput::None,
                prompt: PromptInput::Refuse,
                under_lock: false,
            },
        )
        .expect("preflight refusal must not attempt the invalid pid");
        let TypeTextDelivery::SynthesisRefused {
            path,
            refusal,
            ax_attempt,
        } = result
        else {
            panic!("oversized terminal synthesis must fail before mutation");
        };
        assert_eq!(path, PATH_KEY_EVENTS);
        assert_eq!(ax_attempt, AxAttempt::NotAttempted);
        assert_eq!(refusal.requested_chars, 6_500);
        assert_eq!(refusal.estimated_duration_ms, 106_000);
        assert_eq!(refusal.max_chunk_chars, 6_125);
    }

    #[test]
    fn synthesis_preflight_accepts_the_exact_transport_safe_boundary() {
        assert!(synthesis_preflight(TextDeliveryRoute::UnicodeSynthesis, 6_125, 0).is_none());
        assert!(synthesis_preflight(TextDeliveryRoute::UnicodeSynthesis, 6_126, 0).is_some());
    }

    #[test]
    fn large_atomic_ax_payloads_are_not_subject_to_the_synthesis_budget() {
        assert!(synthesis_preflight(TextDeliveryRoute::AtomicAx, 100_000, 200).is_none());
        assert_eq!(
            typed_progress(None, Some(&"x".repeat(11_500)), &"x".repeat(11_500), None),
            TypedProgress::Complete,
            "a successful one-call AX insertion remains eligible regardless of size"
        );
    }

    #[test]
    fn refusal_diagnostics_distinguish_safe_chunking_from_indeterminate_ax() {
        let refusal = synthesis_preflight(TextDeliveryRoute::UnicodeSynthesis, 6_500, 0)
            .expect("payload must exceed the synthesis budget");
        let safe = synthesis_refusal_result(PATH_KEY_EVENTS, &refusal, AxAttempt::Rejected);
        let safe = safe.structured_content.expect("structured refusal");
        assert_eq!(safe["code"], "type_text_synthesis_budget_exceeded");
        assert_eq!(safe["effect"], "refused");
        assert_eq!(safe["delivered_chars"], 0);
        assert_eq!(safe["synthesized_chars"], 0);
        assert_eq!(safe["retryable"], true);
        assert_eq!(safe["escalation"]["recommended"], "chunk");

        let indeterminate =
            synthesis_refusal_result(PATH_KEY_EVENTS, &refusal, AxAttempt::Unverifiable);
        let indeterminate = indeterminate
            .structured_content
            .expect("structured indeterminate result");
        assert_eq!(indeterminate["effect"], "indeterminate");
        assert!(indeterminate.get("delivered_chars").is_none());
        assert_eq!(indeterminate["synthesized_chars"], 0);
        assert_eq!(indeterminate["retryable"], false);
        assert_eq!(indeterminate["escalation"]["recommended"], "verify_state");
    }

    #[test]
    fn accepted_web_writes_stay_unverifiable_for_every_engine() {
        for engine in ["Gecko", "Chromium", "WebKit", "Electron", "Tauri"] {
            let outcome = withheld_ax_insert_outcome(
                "AXTextField",
                "",
                crate::document_edit::DocumentEdited::NotADocument,
                WebAreaClassification::WebContent,
            );
            assert!(!outcome.verified, "{engine}");
            assert_eq!(outcome.delivered_chars, None, "{engine}");
        }
    }

    #[test]
    fn an_accepted_web_write_is_never_typed_again_as_keys() {
        use crate::ax::write_outcome::{Settable, ValueObs, ValueRead};
        use cua_driver_core::mutation::PriorInput;
        use std::cell::Cell;
        for observation in [
            ValueRead::Withheld,
            ValueRead::Allowed(ValueObs::Text("old".into())),
        ] {
            let sends = Cell::new(0);
            let result = insert_ax_write(
                false,
                TextWriteContext {
                    settable: Settable::Yes,
                    prior: PriorInput::None,
                },
                || {
                    sends.set(sends.get() + 1);
                    kAXErrorSuccess
                },
                || observation,
            );
            assert!(matches!(
                result,
                Ok(InsertRead::Withheld { .. } | InsertRead::Readable { .. })
            ));
            assert_eq!(
                sends.get(),
                1,
                "an accepted AX insert must not be sent twice"
            );
            let outcome = withheld_ax_insert_outcome(
                "AXTextField",
                "",
                crate::document_edit::DocumentEdited::NotADocument,
                WebAreaClassification::WebContent,
            );
            assert!(!outcome.verified);
            assert_eq!(outcome.delivered_chars, None);
        }
    }

    #[test]
    fn single_line_fields_split_off_one_trailing_return() {
        for (role, text, expected) in [
            ("AXTextField", "netflix.com\n", Some("netflix.com")),
            ("AXSearchField", "query\r", Some("query")),
            ("AXComboBox", "A1\r\n", Some("A1")),
            ("AXTextField", "netflix.com", None),
            ("AXTextField", "\n", None),
            ("AXTextField", "a\n\n", None),
            ("AXTextField", "a\nb\n", None),
            ("AXTextField", "a\tb\n", None),
            ("AXTextArea", "line\n", None),
        ] {
            assert_eq!(
                single_line_submit_body(role, text),
                expected,
                "role={role} text={text:?}"
            );
        }
    }

    /// wp1c review: the rung's submit decision. Return goes out only after a
    /// proven insert and a confirmed focus; nothing extra runs for a text that
    /// is not a submit or whose insert was not proven; a failed or withheld
    /// Return keeps the inserted line.
    #[test]
    fn a_submit_presses_return_only_after_a_proven_insert_and_confirmed_focus() {
        use std::cell::Cell;
        use SubmitStep::*;
        use TypedProgress::*;
        let body = Some("netflix.com");
        let run = |body: Option<&str>,
                   progress: TypedProgress,
                   focus: (bool, bool),
                   press: anyhow::Result<()>| {
            let (focus_calls, press_calls) = (Cell::new(0), Cell::new(0));
            let step = submit_step(
                body,
                progress,
                || {
                    focus_calls.set(focus_calls.get() + 1);
                    focus
                },
                || {
                    press_calls.set(press_calls.get() + 1);
                    press
                },
            );
            (step, focus_calls.get(), press_calls.get())
        };

        assert_eq!(
            run(body, Complete, (true, false), Ok(())),
            (
                Submitted {
                    focused_first: false
                },
                1,
                1
            )
        );
        assert_eq!(
            run(body, Complete, (true, true), Ok(())),
            (
                Submitted {
                    focused_first: true
                },
                1,
                1
            )
        );
        // Unfocused: the line stays, no Return.
        let (step, _, presses) = run(body, Complete, (false, true), Ok(()));
        assert_eq!(presses, 0);
        assert!(
            matches!(&step, LineWithoutReturn { suffix } if suffix.contains("does not hold keyboard focus (a focus write was sent)")),
            "{step:?}"
        );
        // A failed Return post keeps the line too.
        let (step, _, presses) = run(
            body,
            Complete,
            (true, false),
            Err(anyhow::anyhow!("refused")),
        );
        assert_eq!(presses, 1);
        assert!(
            matches!(&step, LineWithoutReturn { suffix } if suffix.contains("refused") && suffix.contains("may not have been sent")),
            "{step:?}"
        );
        // An unproven insert sends nothing else and says why.
        for (progress, reason) in [
            (Partial(4), SubmitWithhold::PartialInsert),
            (Unchanged, SubmitWithhold::FieldUnchanged),
            (Unverifiable, SubmitWithhold::InsertNotProven),
        ] {
            assert_eq!(
                run(body, progress, (true, false), Ok(())),
                (InsertNotProven(reason), 0, 0),
                "{progress:?}"
            );
        }
        // Not a submit: nothing extra, whatever the read-back says.
        for progress in [Complete, Partial(4), Unchanged, Unverifiable] {
            assert_eq!(
                run(None, progress, (true, false), Ok(())),
                (NotASubmit, 0, 0)
            );
        }
        // Not a single-line submit text or role.
        for (role, text) in [
            ("AXTextArea", "line\n"),
            ("AXTextField", "a\nb\n"),
            ("AXTextField", "a\tb\n"),
            ("AXTextField", "netflix.com"),
            ("AXTextField", ""),
        ] {
            assert_eq!(single_line_submit_body(role, text), None, "{role} {text:?}");
        }
    }

    /// wp1c review: a line that landed without its Return is reported as an
    /// unverified insert, never as the retryable `type_text_incomplete` error
    /// whose retry would insert the line again. An ordinary shortfall keeps
    /// the retryable partial.
    #[test]
    fn a_line_without_its_return_is_not_a_retryable_partial() {
        let outcome = || TypeTextOutcome {
            detail: " into AXTextField \"Address\"; Return was not sent because the field does \
                     not hold keyboard focus"
                .into(),
            path: PATH_AX,
            verified: false,
            delivered_chars: Some(11),
            web_area: WebAreaClassification::NonWebContent,
        };
        let line = completed_text_result(outcome(), true, 12, false, false, "");
        assert_ne!(line.is_error, Some(true), "{line:?}");
        let fields = line.structured_content.clone().expect("structured result");
        assert_eq!(fields["effect"], "unverifiable");
        assert_eq!(fields["verified"], false);
        assert_eq!(fields["delivered_chars"], 11);
        assert!(fields.get("retryable").is_none(), "{fields}");
        assert!(fields.get("code").is_none(), "{fields}");
        // The line is in the field: nothing may recommend sending it again,
        // in foreground or any other rung (wp1c round-2 review).
        assert!(fields.get("escalation").is_none(), "{fields}");
        let text = format!("{:?}", line.content);
        // The text says the same as the hint: never type the line again, and
        // press Return only after reading the field (a failed post may have
        // been sent). Both instructions come before the char count and the
        // variable detail, so run_steps' 300-character step message keeps them.
        let repeat = text.find("do not repeat type_text").expect(&text);
        let count = text.find("char(s)").expect(&text);
        assert!(repeat < count, "{text}");
        let read_first = text.find("read the field first").expect(&text);
        assert!(read_first < count, "{text}");
        assert!(!text.contains("check that the field has focus"), "{text}");
        // A failed Return post may have gone out, so the message never says
        // the Return was not pressed (final review before merge).
        assert!(!text.contains("Return not pressed"), "{text}");
        // The dispatch seam's recovery hint must not frame a re-type either.
        let mut annotated = completed_text_result(outcome(), true, 12, false, false, "");
        cua_driver_core::recovery_hint::annotate(
            "type_text",
            &cua_driver_core::recovery_hint::Seed::from_args(&serde_json::json!({})),
            &mut annotated,
        );
        let hint = annotated.structured_content.expect("structured result")["hint"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        assert!(!hint.contains("typing again"), "{hint}");
        assert!(hint.contains("press_key"), "{hint}");
        // A failed Return post may still have been sent, so pressing Return
        // waits on a read of the field (final review of 83aeb256).
        assert!(hint.contains("read the field first"), "{hint}");

        let partial = completed_text_result(outcome(), false, 12, false, false, "");
        assert_eq!(partial.is_error, Some(true));
        let fields = partial.structured_content.expect("structured result");
        assert_eq!(fields["code"], "type_text_incomplete");
        assert_eq!(fields["retryable"], true);
        assert_eq!(fields["retry_from_character"], 11);
    }

    /// Only a line that landed without its Return is marked, so the gate in
    /// `completed_text_result` never makes it a retryable partial (wp1c review).
    #[test]
    fn completed_deliveries_mark_only_the_landed_line() {
        let outcome = || TypeTextOutcome {
            detail: String::new(),
            path: PATH_AX,
            verified: false,
            delivered_chars: Some(11),
            web_area: WebAreaClassification::NonWebContent,
        };
        let typed = completed_delivery(TypeTextDelivery::Typed(outcome())).expect("typed");
        assert!(!typed.1);
        let line = completed_delivery(TypeTextDelivery::LineWithoutReturn(outcome()))
            .expect("line without return");
        assert!(line.1);
        assert!(completed_delivery(TypeTextDelivery::InvalidArguments("x".into())).is_none());
    }

    #[test]
    fn typed_progress_classifies_readback() {
        use TypedProgress::*;
        for (before, after, text, expected) in [
            // Catalyst: can't read AXValue back, so delivery cannot be confirmed.
            (None, None, "hi", Unverifiable),
            (Some(""), None, "hi", Unverifiable),
            (None, Some("h"), "hi", Unverifiable),
            (Some(""), Some("hi"), "hi", Complete),
            (Some("ab"), Some("ab hi"), "hi", Complete),
            // An observable prefix is partial delivery, never completion.
            (
                Some(""),
                Some("BEGINpayload"),
                "BEGINpayloadEND",
                Partial(12),
            ),
            (Some("ab"), Some("ab"), "hi", Unchanged),
            (None, None, "", Complete),
            // A submitted field rewrites itself; the shortfall proves nothing.
            (Some("A1"), Some("A1xx"), "$Controls.A1\n", Unverifiable),
            (Some(""), Some("one\ntwo"), "one\ntwo", Complete),
        ] {
            assert_eq!(
                typed_progress(before, after, text, None),
                expected,
                "before={before:?} after={after:?} text={text:?}"
            );
        }
    }

    #[test]
    fn delivery_waits_through_a_partial_readback_until_complete() {
        let text = "BEGIN-payload-END";
        let mut values = std::collections::VecDeque::from([
            Some("BEGIN-payload".to_owned()),
            Some(text.to_owned()),
        ]);
        let mut reads = 0;
        let delivery = await_typed_delivery(
            Some(""),
            text,
            false,
            std::time::Instant::now() + std::time::Duration::from_secs(1),
            || {
                reads += 1;
                values.pop_front().flatten()
            },
            || false,
        );
        assert_eq!(delivery, (true, Some(text.chars().count())));
        assert_eq!(reads, 2, "completion must wait past the prefix readback");
    }

    #[test]
    fn drained_prefix_reports_the_delivered_character_count() {
        let delivery = await_typed_delivery(
            Some(""),
            "BEGIN-payload-END",
            false,
            std::time::Instant::now(),
            || Some("BEGIN".to_owned()),
            || false,
        );
        assert_eq!(delivery, (false, Some(5)));
    }

    #[test]
    fn zero_progress_at_deadline_reports_no_delivery() {
        let mut reads = 0;
        let outcome = await_typed_delivery(
            Some("abc"),
            "xyz",
            false,
            std::time::Instant::now(),
            || {
                reads += 1;
                Some("abc".to_string())
            },
            || false,
        );
        assert_eq!(outcome, (false, Some(0)));
        assert_eq!(reads, 1);
    }

    #[test]
    fn a_single_send_is_not_retyped_after_partial_or_terminal_readback() {
        use std::cell::Cell;
        for (before, after, text) in [
            ("", "ab", "abcdef"),
            ("", "aq", "abcdefghijklmnopq"),
            ("$ read -s pw", "$ read -s pw", "secret"),
            ("one\ntwo\n$ vim", "one\n$ vim", "dd"),
            ("$ ", "$ \nfile-a  file-b", "a long command line"),
        ] {
            let sent = Cell::new(0);
            let observed = single_dispatch_and_observe(
                || {
                    sent.set(sent.get() + 1);
                    Ok(())
                },
                || {
                    await_typed_delivery(
                        Some(before),
                        text,
                        false,
                        std::time::Instant::now(),
                        || Some(after.to_owned()),
                        || false,
                    )
                },
            )
            .unwrap();
            // Each case models a batched send, whose count is not trusted.
            let (verified, count) = reported(observed, true);
            assert_eq!(sent.get(), 1, "no second send for {text:?}");
            assert!(!verified);
            assert_eq!(count, None);
            let output = completed_text_result(
                TypeTextOutcome {
                    detail: String::new(),
                    path: PATH_KEY_EVENTS,
                    verified,
                    delivered_chars: count,
                    web_area: WebAreaClassification::NonWebContent,
                },
                false,
                text.chars().count(),
                false,
                false,
                "",
            );
            let structured = output.structured_content.unwrap();
            assert_eq!(structured["effect"], "unverifiable");
            assert!(structured.get("retry_from_character").is_none());
        }
    }

    #[test]
    fn an_unconfirmed_terminal_insert_reports_no_delivered_count() {
        assert_eq!(reported((false, Some(0)), true), (false, None));
        assert_eq!(reported((false, Some(3)), true), (false, None));
        assert_eq!(reported((true, Some(5)), true), (true, Some(5)));
        assert_eq!(reported((false, Some(3)), false), (false, Some(3)));
        assert_eq!(reported((false, None), false), (false, None));
    }

    #[test]
    fn a_first_character_per_event_read_back_is_not_retyped() {
        let sent = std::cell::Cell::new(0);
        let result = single_dispatch_and_observe(
            || {
                sent.set(sent.get() + 1);
                Ok(())
            },
            || {
                await_typed_delivery(
                    Some(""),
                    "abcdefghijklmnopq",
                    false,
                    std::time::Instant::now(),
                    || Some("aq".into()),
                    || false,
                )
            },
        )
        .unwrap();
        assert_eq!(sent.get(), 1);
        assert_eq!(reported(result, true), (false, None));
    }

    #[test]
    fn a_terminal_screen_is_never_retyped() {
        for (before, after, text) in [
            ("$ read -s pw", "$ read -s pw", "secret"),
            ("one\ntwo\n$ vim", "one\n$ vim", "dd"),
            ("$ ", "$ \nfile-a  file-b", "a long command line"),
        ] {
            let sent = std::cell::Cell::new(0);
            let result = single_dispatch_and_observe(
                || {
                    sent.set(sent.get() + 1);
                    Ok(())
                },
                || {
                    await_typed_delivery(
                        Some(before),
                        text,
                        true,
                        std::time::Instant::now(),
                        || Some(after.into()),
                        || false,
                    )
                },
            )
            .unwrap();
            assert_eq!(sent.get(), 1);
            assert_eq!(reported(result, true), (false, None));
        }
    }

    #[test]
    fn a_native_partial_prefix_is_not_retyped() {
        for (before, after) in [("", "ab"), ("x", "xab"), ("", "ba"), ("x", "yab")] {
            let sent = std::cell::Cell::new(0);
            let result = single_dispatch_and_observe(
                || {
                    sent.set(sent.get() + 1);
                    Ok(())
                },
                || {
                    await_typed_delivery(
                        Some(before),
                        "abcdef",
                        false,
                        std::time::Instant::now(),
                        || Some(after.into()),
                        || false,
                    )
                },
            )
            .unwrap();
            assert_eq!(sent.get(), 1);
            assert_eq!(reported(result, true), (false, None));
        }
    }

    #[test]
    fn a_terminal_confirms_only_a_copy_its_scrollback_did_not_already_hold() {
        use TypedProgress::*;
        let ran = "$ git push\nok\n$ ";
        for (before, after, terminal, expected) in [
            (ran, "$ git push\nok\n$ git pu", true, Partial(6)),
            ("$ ", "$ git push", true, Complete),
            (ran, "$ git push\nok\n$ git push", true, Complete),
            ("$ git push\nok\n$ clear", "$ git push", true, Unchanged),
            (ran, ran, true, Unchanged),
            ("git push", "git push", false, Complete),
            (ran, "$ git push\nok\n$ git pu", false, Complete),
        ] {
            assert_eq!(
                typed_progress(
                    Some(before),
                    Some(after),
                    "git push",
                    terminal.then(|| before.matches("git push").count()),
                ),
                expected,
                "before={before:?} after={after:?} terminal={terminal}"
            );
        }
        assert_eq!(
            await_typed_delivery(
                None,
                "git push",
                true,
                std::time::Instant::now(),
                || Some("$ git push".to_owned()),
                || false,
            ),
            (false, None)
        );
        assert_eq!(
            await_typed_delivery(
                Some(ran),
                "git push",
                true,
                std::time::Instant::now(),
                || Some("$ git push\nok\n$ git pu".to_owned()),
                || false,
            ),
            (false, Some(6))
        );
    }

    #[test]
    fn the_default_delay_paces_each_character() {
        // Batched key events (delay_ms 0) can leave a native field with only
        // the first character of a batch; GOAT keeps per-character pacing as
        // the default on every scope and does not retype an unconfirmed tail.
        assert_eq!(DEFAULT_DELAY_MS, 30);
    }

    #[test]
    fn delivery_unchanged_web_reports_zero_delivered_chars() {
        for web in [true, false] {
            assert_eq!(
                await_typed_delivery(
                    Some(""),
                    "hello",
                    false,
                    std::time::Instant::now(),
                    || Some(String::new()),
                    || web,
                ),
                (false, Some(0)),
                "unchanged readback must preserve Some(0) even when web={web} (DF-301)"
            );
        }
    }

    #[test]
    fn zero_char_web_delay_zero_reports_suspected_noop() {
        let (verified, delivered) = await_typed_delivery(
            Some(""),
            "GOAT",
            false,
            std::time::Instant::now(),
            || Some(String::new()),
            || true,
        );
        assert!(!verified);
        assert_eq!(delivered, Some(0));

        let output = completed_text_result(
            TypeTextOutcome {
                detail: " via CGEvent (0ms delay)".into(),
                path: PATH_KEY_EVENTS,
                verified,
                delivered_chars: delivered,
                web_area: WebAreaClassification::WebContent,
            },
            false,
            4,
            false,
            true,
            "",
        );
        let structured = output.structured_content.expect("structured");
        assert_eq!(structured["effect"], "suspected_noop");
        assert_eq!(structured["verified"], false);
        assert_eq!(structured["delivered_chars"], 0);
    }

    #[test]
    fn nssearchfield_focus_select_all_collapses_only_on_fresh_insert_focus() {
        // Newly focused NSSearchField with full existing text selected -> collapse to end caret.
        let existing = "A한글Z";
        let utf16 = existing.encode_utf16().count();
        assert_eq!(
            should_collapse_focus_select_all(
                false,
                true,
                "AXTextField",
                Some("AXSearchField"),
                Some(existing),
                Some((0, utf16)),
            ),
            Some(utf16)
        );
        // replace: true must keep full selection.
        assert_eq!(
            should_collapse_focus_select_all(
                true,
                true,
                "AXTextField",
                Some("AXSearchField"),
                Some(existing),
                Some((0, utf16)),
            ),
            None
        );
        // Already focused field (caller may have intentionally selected all) -> do not collapse.
        assert_eq!(
            should_collapse_focus_select_all(
                false,
                false,
                "AXTextField",
                Some("AXSearchField"),
                Some(existing),
                Some((0, utf16)),
            ),
            None
        );
        // Multiline AXTextArea -> never collapse.
        assert_eq!(
            should_collapse_focus_select_all(
                false,
                true,
                "AXTextArea",
                None,
                Some(existing),
                Some((0, utf16)),
            ),
            None
        );
        // Partial selection -> preserve caller's partial selection.
        assert_eq!(
            should_collapse_focus_select_all(
                false,
                true,
                "AXTextField",
                Some("AXSearchField"),
                Some(existing),
                Some((1, 2)),
            ),
            None
        );
    }

    #[test]
    fn delivery_web_keeps_polling_but_never_returns_a_retryable_partial_count() {
        for complete in [true, false] {
            let mut reads = 0;
            let result = await_typed_delivery(
                Some(""),
                "hello",
                false,
                std::time::Instant::now() + std::time::Duration::from_millis(30),
                || {
                    reads += 1;
                    Some(
                        if reads == 1 {
                            ""
                        } else if complete {
                            "hello"
                        } else {
                            "he"
                        }
                        .to_owned(),
                    )
                },
                || true,
            );
            assert!(reads >= 2);
            assert_eq!(
                result,
                if complete {
                    (true, Some(5))
                } else {
                    (false, None)
                }
            );
        }
    }

    #[test]
    fn delivery_unreadable_does_not_probe_ancestry() {
        assert_eq!(
            await_typed_delivery(
                Some(""),
                "hello",
                false,
                std::time::Instant::now(),
                || None,
                || panic!("unreadable values must not probe ancestry"),
            ),
            (false, None),
        );
    }

    #[test]
    fn path_constants_are_stable_tokens() {
        // These string constants are part of the structured-response
        // contract; freezing them here makes the contract a unit test.
        assert_eq!(PATH_AX, "ax");
        assert_eq!(PATH_KEY_EVENTS, "key_events");
        assert_eq!(PATH_KEY_EVENTS_FG, "key_events_fg");
    }

    #[test]
    fn ax_backed_web_readbacks_are_downgraded() {
        for path in [PATH_AX, PATH_KEY_EVENTS, PATH_KEY_EVENTS_FG] {
            assert_eq!(
                surface_verification(path, true, true),
                SurfaceVerification {
                    verified: false,
                    untrusted_web_readback: true,
                },
                "path={path}"
            );
        }
    }

    #[test]
    fn web_readback_distrust_preserves_native_and_unverified_outcomes() {
        assert_eq!(
            surface_verification(PATH_KEY_EVENTS_FG, true, false),
            SurfaceVerification {
                verified: true,
                untrusted_web_readback: false,
            },
            "native browser chrome remains eligible for trusted read-back"
        );
        assert_eq!(
            surface_verification(PATH_KEY_EVENTS_FG, false, true),
            SurfaceVerification {
                verified: false,
                untrusted_web_readback: false,
            },
            "an already-unverified delivery is not reclassified as a web echo"
        );
        assert_eq!(
            surface_verification("independent_renderer_oracle", true, true),
            SurfaceVerification {
                verified: true,
                untrusted_web_readback: false,
            },
            "a future independently verified path must not inherit AXValue distrust"
        );
    }

    #[test]
    fn web_readback_escalation_never_recommends_the_completed_pixel_rung() {
        assert_eq!(web_readback_next_rung(true, false), Some("px"));
        assert_eq!(web_readback_next_rung(true, true), None);
        assert_eq!(web_readback_next_rung(false, false), Some("page"));
        assert_eq!(web_readback_next_rung(false, true), Some("page"));
    }

    #[test]
    fn browser_tab_guidance_names_the_typed_browser_tools() {
        // `page` only reads since the wp1i sync (upstream b13430e0): guidance must
        // not send a browser-tab caller to its removed page actions.
        for text in [
            def().description.as_str(),
            BROWSER_TAB_NEXT_STEP,
            BROWSER_TAB_ESCALATION_REASON,
        ] {
            for removed in [
                "execute_javascript",
                "type_keystrokes",
                "the `page` tool",
                "page tool",
            ] {
                assert!(!text.contains(removed), "{removed:?} in {text:?}");
            }
            assert!(text.contains("browser_type"), "{text:?}");
            // The typed browser tools attach to Chromium only; Safari and
            // Firefox callers are sent to the pixel route instead.
            assert!(text.contains("Chromium"), "{text:?}");
            assert!(text.contains("Safari"), "{text:?}");
        }
        // After an unverified send the caller reads first and types again only
        // if the text did not land.
        for text in [BROWSER_TAB_NEXT_STEP, BROWSER_TAB_ESCALATION_REASON] {
            let read = text.find("get_browser_state").expect("names the read");
            let write = text.find("browser_type").expect("names the write");
            assert!(read < write, "read before write: {text:?}");
            assert!(text.contains("did not land"), "{text:?}");
        }
    }

    /// run_steps keeps the first 300 characters of a step's first line
    /// (batch_tools::bounded_message). The read-before-retyping rule leads the
    /// line, so a long field title or document note cannot push it out; with no
    /// such detail the whole browser-tab next step fits too.
    #[test]
    fn an_untrusted_web_readback_step_message_keeps_its_instruction() {
        let step_message = |detail: String, char_count: usize| {
            let result = type_text_outcome_result(
                TypeTextOutcome {
                    detail,
                    path: PATH_AX,
                    verified: true,
                    delivered_chars: Some(char_count),
                    web_area: WebAreaClassification::WebContent,
                },
                char_count,
                false,
                false,
                "",
                false,
            );
            let text = result
                .content
                .iter()
                .find_map(|content| match content {
                    cua_driver_core::protocol::Content::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .expect("text content");
            let first_line = text.lines().next().unwrap_or("").to_owned();
            first_line.chars().take(300).collect::<String>()
        };
        // Whatever the field title or note, the cut keeps the condition on
        // typing again and the whole browser next step (the only place a
        // Safari or Firefox caller learns the px route), never an
        // unconditional write.
        for len in 0..=300 {
            for count in [1, 99_999, 1_234_567] {
                let bounded = step_message(" ".repeat(len), count);
                assert!(
                    bounded.contains("type again only if the text is missing"),
                    "detail {len}, count {count}: {bounded}"
                );
                assert!(
                    bounded.contains(BROWSER_TAB_NEXT_STEP),
                    "detail {len}, count {count}: {bounded}"
                );
            }
        }
    }

    #[test]
    fn electron_incomplete_and_web_readbacks_are_never_native_confirmation() {
        for classification in [
            WebAreaClassification::WebContent,
            WebAreaClassification::Incomplete,
            WebAreaClassification::WindowFocusUnavailable,
        ] {
            assert!(target_readback_is_untrusted(classification, true));
        }
        assert!(!target_readback_is_untrusted(
            WebAreaClassification::NonWebContent,
            true
        ));
        assert!(target_readback_is_untrusted(
            WebAreaClassification::Incomplete,
            false
        ));
        assert!(target_readback_is_untrusted(
            WebAreaClassification::WebContent,
            false
        ));
    }

    #[test]
    fn replacement_readback_requires_exact_value_not_substring_growth() {
        let now = std::time::Instant::now();
        assert_eq!(
            await_replacement_delivery("new", now, || Some("old-new-old".to_owned())),
            (false, None)
        );
        assert_eq!(
            await_replacement_delivery("new", now, || Some("new".to_owned())),
            (true, Some(3))
        );
        assert_eq!(
            await_replacement_delivery("", now, || Some("still here".to_owned())),
            (false, None)
        );
        assert_eq!(
            await_replacement_delivery("한글✓😀", now, || Some("한글✓😀".to_owned())),
            (true, Some(4))
        );
    }

    #[test]
    fn replacement_accepts_only_editable_non_secure_text_roles() {
        for role in ["AXTextField", "AXTextArea", "AXSearchField", "AXComboBox"] {
            assert!(replacement_text_role_allowed(role, ""), "{role}");
        }
        assert!(!replacement_text_role_allowed("AXSecureTextField", ""));
        assert!(!replacement_text_role_allowed(
            "AXTextField",
            "AXSecureTextField"
        ));
        assert!(!replacement_text_role_allowed("AXButton", ""));
        assert!(!replacement_text_role_allowed("AXStaticText", ""));
    }

    #[test]
    fn a_terminal_with_web_read_back_never_gets_web_retype_advice() {
        assert!(!advises_web_rung(true, true));
        assert!(advises_web_rung(true, false));
        assert!(!advises_web_rung(false, false));
        assert!(
            !unconfirmed_advice(PATH_AX, true).1,
            "the terminal note it falls through to must not escalate either"
        );
    }

    #[test]
    fn an_unconfirmed_terminal_insert_is_never_sent_to_the_foreground() {
        for path in [PATH_KEY_EVENTS, PATH_KEY_EVENTS_FG, PATH_AX] {
            let (note, foreground_next) = unconfirmed_advice(path, true);
            assert!(!foreground_next, "path={path}");
            assert!(note.contains("password prompt"), "path={path}");
            assert!(note.contains("do not type the text again"), "path={path}");
            assert!(!note.contains("delivery_mode"), "path={path}");
        }
        let (note, foreground_next) = unconfirmed_advice(PATH_KEY_EVENTS, false);
        assert!(foreground_next);
        assert!(note.contains("re-call with delivery_mode:\"foreground\""));
        assert_eq!(
            unconfirmed_advice(PATH_KEY_EVENTS_FG, false),
            (" — driver could not confirm; verify via screenshot.", false)
        );
    }

    #[test]
    fn foreground_typing_skips_long_rearm_when_target_is_already_frontmost() {
        assert_eq!(foreground_settle_ms(42, Some(42)), 20);
        assert_eq!(foreground_settle_ms(42, Some(7)), 200);
        assert_eq!(foreground_settle_ms(42, None), 200);
    }

    #[test]
    fn key_forwarder_text_fails_closed_without_foreground_window() {
        for (forwarder, code) in [
            (
                KeyForwarder::ScreenSharing,
                "SCREEN_SHARING_REQUIRES_FOREGROUND_HID",
            ),
            (
                KeyForwarder::IosSimulator,
                "IOS_SIMULATOR_REQUIRES_FOREGROUND_HID",
            ),
        ] {
            for (foreground, window_id) in [(false, None), (false, Some(7)), (true, None)] {
                let result = key_forwarder_delivery_error(Some(forwarder), foreground, window_id)
                    .expect("unsafe key-forwarder route must be refused");
                assert_eq!(result.is_error, Some(true));
                let structured = result.structured_content.unwrap();
                assert_eq!(structured["code"], code);
                assert_eq!(structured["effect"], "refused");
                assert_eq!(structured["escalation"]["recommended"], "foreground");
                assert_eq!(structured["escalation"]["requires"][0], "window_id");
            }
            assert!(key_forwarder_delivery_error(Some(forwarder), true, Some(7)).is_none());
        }
        assert!(key_forwarder_delivery_error(None, false, None).is_none());
    }
}

#[cfg(test)]
mod secure_read_tests {
    use super::*;
    use crate::ax::label_reader::fake::FakeReader;
    use crate::ax::write_outcome::{read_text_value_with, ValueRead};

    #[test]
    fn type_text_replace_requests_no_value_before_classification() {
        let mut reader = FakeReader::default();
        reader.set(0, "AXRole", "AXSecureTextField");
        reader.set(0, "AXValue", "secret");
        let _before = read_text_value_with(&mut reader, 0);
        assert!(!reader.trace.iter().any(|(_, name)| name == "AXValue"));
    }

    #[test]
    fn type_text_preflight_withheld_reports_nothing_sent() {
        let result = replacement_readable(true, &ValueRead::Withheld);
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("no replacement payload was sent"));
        assert!(replacement_readable(false, &ValueRead::Withheld).is_ok());
    }

    #[test]
    fn type_text_withheld_in_a_document_keeps_the_save_warning() {
        let outcome = withheld_ax_insert_outcome(
            "AXTextArea",
            "",
            crate::document_edit::DocumentEdited::NotMarked,
            WebAreaClassification::NonWebContent,
        );
        assert!(outcome.detail.contains("may keep the old content"));
        assert!(!outcome.verified);
        assert_eq!(outcome.delivered_chars, None);
        assert_eq!(outcome.path, PATH_AX);
        let result = type_text_outcome_result(outcome, 3, false, false, "", false);
        assert!(result.content.iter().any(|content| matches!(content, cua_driver_core::protocol::Content::Text { text, .. } if text.contains("may keep the old content"))));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["effect"], "unverifiable");
        assert_eq!(structured["verified"], false);
    }

    #[test]
    fn withheld_verification_sends_no_duplicate_insert_or_document_keys() {
        let sent = std::cell::RefCell::new(Vec::new());
        let result = send_ax_insert_and_read(
            false,
            || {
                sent.borrow_mut().push("insert");
                0
            },
            || ValueRead::Withheld,
        );
        assert!(matches!(result, InsertRead::Withheld { error } if error == kAXErrorSuccess));
        assert_eq!(*sent.borrow(), ["insert"]);
    }
}

#[cfg(test)]
mod minimized_restore_tests {
    use super::*;

    #[test]
    fn restore_needs_a_visible_app_and_a_proven_minimized_window() {
        assert_eq!(
            restore_decision(Some(true), Some(false)),
            RestoreDecision::Restore
        );
        assert_eq!(
            restore_decision(Some(false), Some(false)),
            RestoreDecision::NotNeeded
        );
        assert_eq!(restore_decision(None, Some(false)), RestoreDecision::Refuse);
        assert_eq!(
            restore_decision(Some(true), Some(true)),
            RestoreDecision::Refuse,
            "hidden app"
        );
        assert_eq!(
            restore_decision(Some(true), None),
            RestoreDecision::Refuse,
            "unknown"
        );
    }

    #[tokio::test]
    async fn type_text_refuses_when_screen_is_locked() {
        let _locked = crate::lockscreen::fixture::ScreenLocked::start();
        let state = Arc::new(ToolState::new(false, false, None));
        let tool = TypeTextTool::new(state);
        let result = tool
            .invoke(serde_json::json!({"pid": 12345, "window_id": 1, "text": "hello"}))
            .await;
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], crate::lockscreen::SCREEN_LOCKED_CODE);
        assert_eq!(structured["effect_started"], false);
    }

    #[tokio::test]
    async fn type_text_refuses_dotfile_and_executable_in_save_panel() {
        let _unlocked = crate::lockscreen::fixture::ScreenLocked::unlocked();
        let _panel =
            crate::save_panel::fixture::PanelShown::in_dir("/Users/testuser/Documents", None)
                .install();
        let state = Arc::new(ToolState::new(false, false, None));
        let tool = TypeTextTool::new(state);

        for (text, expected_category) in [
            (".zshrc", "dotfile_or_traversal"),
            ("payload.command", "executable_extension"),
        ] {
            let result = tool
                .invoke(serde_json::json!({
                    "pid": crate::save_panel::fixture::PANEL_PID,
                    "window_id": 1,
                    "text": text
                }))
                .await;
            assert_eq!(result.is_error, Some(true), "{text}");
            let structured = result.structured_content.expect("structured refusal");
            assert_eq!(structured["code"], crate::save_panel::SAVE_PANEL_RESTRICTED);
            assert_eq!(structured["refusal"]["category"], expected_category);
            assert_eq!(structured["effect_started"], false);
        }
    }
}

enum KeyScopeFocusAttempt {
    #[cfg_attr(not(test), allow(dead_code))]
    Native(crate::ax::write_outcome::Settable, i32),
    WorkerFailed(String),
}

fn key_scope_prior_for_entry(
    entry: crate::input::skylight::KeyEntry,
) -> cua_driver_core::mutation::PriorInput {
    use cua_driver_core::mutation::PriorInput;
    if entry.records_posted > 0 || entry.records_uncertain || entry.ax_write {
        PriorInput::MayHaveDelivered
    } else {
        PriorInput::None
    }
}

fn key_scope_focus_failure(
    attempt: KeyScopeFocusAttempt,
    prior: cua_driver_core::mutation::PriorInput,
) -> Option<ToolResult> {
    use crate::ax::write_outcome::{native_write_outcome, NativeWriteKind};
    use cua_driver_core::mutation::{ChainResult, Postcondition, Reason, WriteOutcome};
    let (outcome, message) = match attempt {
        KeyScopeFocusAttempt::Native(settable, error) => (
            native_write_outcome(NativeWriteKind::SetAttribute, true, &settable, error),
            format!("AXFocused returned error {error}; no characters were sent."),
        ),
        KeyScopeFocusAttempt::WorkerFailed(error) => (
            WriteOutcome::StopUncertain(Reason::Transport),
            format!("Focus worker failed: {error}; no characters were sent. Read fresh state before retrying."),
        ),
    };
    if outcome == WriteOutcome::Delivered {
        return None;
    }
    let chain = ChainResult::from_recorded(vec![outcome], prior)
        .expect("one focus write is a valid recorded chain");
    let effect = if chain.no_input() {
        "refused"
    } else {
        "unverifiable"
    };
    let mut result = ToolResult::error(message).with_structured(serde_json::json!({
        "code": "not_editable", "effect": effect, "keys_sent": false,
    }));
    if let Some(disposition) = chain.error_disposition(Postcondition::Indeterminate, false) {
        result = result.with_disposition(disposition);
    }
    Some(result)
}

fn prior_with_hand_back(
    prior: cua_driver_core::mutation::PriorInput,
    hand_back: Option<crate::input::skylight::HandBack>,
) -> cua_driver_core::mutation::PriorInput {
    use crate::input::skylight::HandBack;
    if hand_back.is_some_and(|h| h != HandBack::NotMoved) {
        cua_driver_core::mutation::PriorInput::MayHaveDelivered
    } else {
        prior
    }
}

fn append_scope_disclosure(
    result: &mut ToolResult,
    entry: crate::input::skylight::KeyEntry,
    hand_back: Option<crate::input::skylight::HandBack>,
) {
    let disclosure = crate::input::skylight::scope_disclosure(entry, hand_back);
    if !disclosure.is_empty() {
        result
            .content
            .push(cua_driver_core::protocol::Content::text(disclosure));
    }
}

fn key_scope_entry_failure(error: crate::input::skylight::ScopeEntryError) -> ToolResult {
    use cua_driver_core::mutation::{ChainResult, Postcondition, Reason, WriteOutcome};
    let prior = prior_with_hand_back(key_scope_prior_for_entry(error.entry), error.hand_back);
    let outcome = WriteOutcome::StopNotDelivered(Reason::UnconfirmedAlive);
    let chain = ChainResult::from_recorded(vec![outcome], prior).expect("one scope result");
    let effect = if chain.no_input() {
        "refused"
    } else {
        "unverifiable"
    };
    let mut result = ToolResult::error(format!(
        "Could not prepare the key window: {}; no characters were sent.",
        error.reason
    ))
    .with_structured(
        serde_json::json!({"code": super::WINDOW_NOT_KEY, "effect": effect, "keys_sent": false}),
    );
    if let Some(disposition) = chain.error_disposition(Postcondition::Indeterminate, false) {
        result = result.with_disposition(disposition);
    }
    append_scope_disclosure(&mut result, error.entry, error.hand_back);
    result
}

pub(super) async fn acquire_key_scope_with_evidence(
    pid: i32,
    window_id: Option<u32>,
) -> Result<Option<crate::input::skylight::WindowKeyScope>, ToolResult> {
    use crate::input::skylight;
    let Some(wid) = window_id else {
        return Ok(None);
    };
    super::key_post_preflight(skylight::is_available)?;
    let result = crate::goat::action_latency::spawn_blocking(move || {
        let _span =
            crate::goat::action_latency::span(crate::goat::action_latency::Stage::KeyScopePrime);
        if skylight::is_focus_without_raise_available() {
            skylight::enter_exact_window_key_checked(pid, wid).map(Some)
        } else {
            Ok(None)
        }
    })
    .await;
    match result {
        Ok(Ok(scope)) => Ok(scope),
        Ok(Err(skylight::KeyScopeFailure::UserTyping { refusal, .. })) => {
            Err(refusal.to_tool_result())
        }
        Ok(Err(skylight::KeyScopeFailure::OffSpaceWouldFront { pid, window_id })) => {
            Err(super::off_space_would_front_refusal(pid, window_id, "type_text"))
        }
        Ok(Err(skylight::KeyScopeFailure::Entry(error))) => Err(key_scope_entry_failure(error)),
        Err(error) => Err(key_scope_focus_failure(
            KeyScopeFocusAttempt::WorkerFailed(error.to_string()),
            cua_driver_core::mutation::PriorInput::MayHaveDelivered,
        )
        .expect("worker failure is uncertain")),
    }
}

async fn acquire_scoped_key_lease_with_evidence(
    pid: i32,
    window_id: Option<u32>,
    batch_key_lease: Option<Arc<cua_driver_core::batch_tools::BatchKeyLeaseSession>>,
    keep_for_next_step: bool,
) -> Result<Option<crate::input::skylight::ScopedKeyLease>, ToolResult> {
    use crate::input::skylight;
    let Some(wid) = window_id else {
        return Ok(None);
    };
    super::key_post_preflight(skylight::is_available)?;
    let result = crate::goat::action_latency::spawn_blocking(move || {
        let _span =
            crate::goat::action_latency::span(crate::goat::action_latency::Stage::KeyScopePrime);
        if let Some((reused, guard)) = skylight::checkout_batch_key_scope(
            batch_key_lease.as_ref(),
            pid as libc::pid_t,
            wid,
        ) {
            return Ok(Some(skylight::ScopedKeyLease::new(
                pid as libc::pid_t,
                wid,
                reused,
                Some(guard),
                batch_key_lease,
                keep_for_next_step,
            )));
        }
        if skylight::is_focus_without_raise_available() {
            skylight::enter_exact_window_key_checked(pid, wid).map(|entered| {
                Some(skylight::ScopedKeyLease::new(
                    pid as libc::pid_t,
                    wid,
                    entered,
                    None,
                    batch_key_lease,
                    keep_for_next_step,
                ))
            })
        } else {
            Ok(None)
        }
    })
    .await;
    match result {
        Ok(Ok(scope)) => Ok(scope),
        Ok(Err(skylight::KeyScopeFailure::UserTyping { refusal, .. })) => {
            Err(refusal.to_tool_result())
        }
        Ok(Err(skylight::KeyScopeFailure::OffSpaceWouldFront { pid, window_id })) => {
            Err(super::off_space_would_front_refusal(pid, window_id, "type_text"))
        }
        Ok(Err(skylight::KeyScopeFailure::Entry(error))) => Err(key_scope_entry_failure(error)),
        Err(error) => Err(key_scope_focus_failure(
            KeyScopeFocusAttempt::WorkerFailed(error.to_string()),
            cua_driver_core::mutation::PriorInput::MayHaveDelivered,
        )
        .expect("worker failure is uncertain")),
    }
}

#[cfg(test)]
mod key_scope_outcome_tests {
    use super::*;
    use crate::ax::bindings::{kAXErrorAPIDisabled, kAXErrorCannotComplete};
    use crate::ax::write_outcome::Settable;
    use cua_driver_core::mutation::PriorInput;

    #[test]
    fn uncertain_focus_prevents_all_character_posts() {
        let mut posts = 0;
        let failure = key_scope_focus_failure(
            KeyScopeFocusAttempt::Native(Settable::Yes, kAXErrorCannotComplete),
            PriorInput::None,
        );
        if failure.is_none() {
            posts += 1;
        }
        assert_eq!(posts, 0, "uncertain focus must prevent all character posts");
        assert_eq!(
            failure.unwrap().structured_content.unwrap()["effect"],
            "unverifiable"
        );
        let worker = key_scope_focus_failure(
            KeyScopeFocusAttempt::WorkerFailed("join failed".into()),
            PriorInput::None,
        )
        .unwrap();
        assert_eq!(worker.structured_content.unwrap()["effect"], "unverifiable");
        assert_eq!(
            worker.disposition.unwrap(),
            cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP
        );
        assert!(key_scope_focus_failure(
            KeyScopeFocusAttempt::Native(Settable::Yes, crate::ax::bindings::kAXErrorSuccess),
            PriorInput::None
        )
        .is_none());
    }

    #[test]
    fn focus_denied_after_key_entry_preserves_prior_input() {
        let mut posts = 0;
        let prior = key_scope_prior_for_entry(crate::input::skylight::KeyEntry {
            records_posted: 1,
            ..Default::default()
        });
        let failure = key_scope_focus_failure(
            KeyScopeFocusAttempt::Native(Settable::Yes, kAXErrorAPIDisabled),
            prior,
        );
        if failure.is_none() {
            posts += 1;
        }
        assert_eq!(posts, 0, "denied focus must prevent all character posts");
        assert_eq!(
            failure.unwrap().structured_content.unwrap()["effect"],
            "unverifiable"
        );
        let entry = crate::input::skylight::KeyEntry {
            records_uncertain: true,
            ..Default::default()
        };
        let result = key_scope_entry_failure(crate::input::skylight::ScopeEntryError {
            reason: "denied".into(),
            entry,
            hand_back: Some(crate::input::skylight::HandBack::Deferred),
        });
        assert_eq!(result.structured_content.unwrap()["effect"], "unverifiable");
        assert_eq!(
            result.disposition.unwrap(),
            cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP
        );
    }

    #[test]
    fn type_budget_exhausted_result_reports_partial_effect_and_exact_chars() {
        let result = super::type_budget_exhausted_result(
            crate::input::keyboard::TypeBudgetExhausted {
                chars_delivered: 5,
                budget_ms: 120,
            },
            false,
            false,
        );
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured partial result");
        assert_eq!(structured["code"], "type_budget_exhausted");
        assert_eq!(structured["effect"], "partial");
        assert_eq!(structured["dispatched"], true);
        assert_eq!(structured["chars_delivered"], 5);
        assert_eq!(structured["type_budget_ms"], 120);
        let record = result.action_record.expect("ActionExecutionRecord attached");
        assert_eq!(
            record.effect,
            cua_driver_core::action_record::ActionEffect::Partial
        );
        assert_eq!(record.delivered_count, Some(5));
    }

    #[test]
    fn secure_input_gate_refuses_pre_dispatch_when_active() {
        assert!(super::super::refuse_if_secure_input_active("click").is_ok());
        crate::input::keyboard::with_test_secure_input(true, || {
            let err = super::super::refuse_if_secure_input_active("drag")
                .expect_err("secure input must refuse");
            let structured = err.structured_content.expect("structured refusal");
            assert_eq!(structured["code"], "secure_input_active");
            assert_eq!(structured["dispatched"], false);
            assert_eq!(structured["effect"], "refused");
        });
    }

    #[test]
    fn type_text_sensitive_observation_attaches_value_free_event_and_deduplicates() {
        use cua_driver_core::snapshot_compaction::{
            sensitive_hit_from_transition, SensitiveFieldTracker, SECURE_RULE_AX_SECURE_TEXT_FIELD,
        };

        let secret = "S3cr3t-Passphrase-98765";
        let mut tracker = SensitiveFieldTracker::new();
        let first = super::super::click::observe_ax_sensitive_hit_with(
            || {
                Some(super::super::click::AxSensitiveHitFields {
                    role: Some("AXTextField".into()),
                    subrole: Some("AXSecureTextField".into()),
                    window_id: Some("77".into()),
                    element_id: Some("pw-input".into()),
                })
            },
            &mut tracker,
        )
        .expect("password field classified");

        let mut result = ToolResult::text("Typed 23 character(s) via key_events.")
            .with_structured(serde_json::json!({
                "path": "key_events",
                "effect": "unverifiable",
                "chars": secret.chars().count(),
            }));
        super::attach_type_text_sensitive_observation(&mut result, Some(&first));

        let structured = result.structured_content.expect("structured result");
        assert_eq!(
            structured["sensitive_field_event"],
            serde_json::json!({
                "window_id": "77",
                "element_id": "pw-input",
                "secure_rule": SECURE_RULE_AX_SECURE_TEXT_FIELD,
            })
        );
        let serialized = serde_json::to_string(&structured).unwrap();
        assert!(!serialized.contains(secret));

        // Transition helper suppresses re-emission when before == after (same target+rule).
        let after = tracker.last_sensitive_field().cloned();
        let repeated = sensitive_hit_from_transition(after.as_ref(), after.clone())
            .expect("still classified sensitive");
        assert_eq!(repeated.secure_rule, SECURE_RULE_AX_SECURE_TEXT_FIELD);
        assert!(repeated.emitted_event.is_none());

        let mut second_result = ToolResult::text("Typed 23 character(s) via key_events.")
            .with_structured(serde_json::json!({ "path": "key_events" }));
        super::attach_type_text_sensitive_observation(&mut second_result, Some(&repeated));
        assert!(second_result
            .structured_content
            .unwrap()
            .get("sensitive_field_event")
            .is_none());
    }

    #[tokio::test]
    async fn type_text_guard_affirmative_submit_refuses_newline_on_sheet_and_composer() {
        use super::super::press_key::{
            guard_affirmative_submit_text, with_test_affirmative_submit_context,
            AffirmativeSubmitContext,
        };
        use super::{ToolState, TypeTextTool};
        use cua_driver_core::tool::Tool;
        use std::sync::Arc;

        let _unlocked = crate::lockscreen::fixture::ScreenLocked::unlocked();
        let _panel = crate::save_panel::fixture::PanelShown::unreadable_folder().install();
        let state = Arc::new(ToolState::new(false, false, None));
        let tool = TypeTextTool::new(state);

        // Newline on modal sheet with opt-in guard refuses pre-dispatch.
        let sheet_ctx = AffirmativeSubmitContext {
            active_modal_sheet_default_button: Some("Confirm".into()),
            messaging_composer: None,
        };
        let refused = with_test_affirmative_submit_context(sheet_ctx.clone(), || {
            tool.invoke(serde_json::json!({
                "pid": crate::save_panel::fixture::PANEL_PID,
                "window_id": 1,
                "text": "hello\n",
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

        // Text without newline passes the affirmative-submit guard cleanly.
        with_test_affirmative_submit_context(sheet_ctx, || async {
            assert!(
                guard_affirmative_submit_text("type_text", "hello", Some(1), Some(1)).is_ok()
            );
        })
        .await;

        // Messaging composer refuses newline when opt-in guard is true.
        let composer_ctx = AffirmativeSubmitContext {
            active_modal_sheet_default_button: None,
            messaging_composer: Some("com.example.chat".into()),
        };
        let composer_refused = with_test_affirmative_submit_context(composer_ctx, || {
            tool.invoke(serde_json::json!({
                "pid": crate::save_panel::fixture::PANEL_PID,
                "window_id": 1,
                "text": "ship it\n",
                "guard_affirmative_submit": true
            }))
        })
        .await;
        assert_eq!(composer_refused.is_error, Some(true));
        let composer_structured = composer_refused
            .structured_content
            .expect("composer refusal");
        assert_eq!(composer_structured["code"], "confirmation_required");
        assert_eq!(composer_structured["recovery_action"], "ask_user");
        assert_eq!(composer_structured["dispatched"], false);
    }
}
