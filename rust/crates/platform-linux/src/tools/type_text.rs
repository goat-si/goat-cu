// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_contract::TypeTextInput;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use serde_json::{json, Value};
use std::{fs, sync::Arc};

use super::impl_::{
    announce_keyboard_target, atspi_up, background_keyboard_refusal, background_virtual_text,
    coordinate_frame_is_desktop, coordinate_frame_schema, focus_by_pixel,
    focus_hyprland_foreground, focus_nested_inject_target, foreground_hyprland_refusal,
    foreground_structured, gated_terminal_input, hyprland_foreground, hyprland_input_result,
    input_error_result, invalid_pointer_arguments, is_chromium_embedder, is_popup_keyboard_grab,
    is_terminal_process, is_webkitgtk_embedder, isolated_hyprland_background,
    isolated_hyprland_refusal, isolated_hyprland_result, isolated_hyprland_task_error,
    named_session_cursor_key, position_named_session_keyboard_cursor, prove_token_element,
    refuse_if_disabled, resolve_cursor_key, spawn_blocking_bounded, spawn_isolated_hyprland,
    spawn_text_write_bounded, stale_observed_element, terminal_pty_number, text_route_error_result,
    text_typing_budget, text_write_stop_result, token_failure_structured, typing_budget,
    unavailable_chromium_background, unavailable_wayland_focused_input_background,
    unavailable_webkit_keyboard_background, values_agree, with_cleanup_warning, KeyRoute,
    ToolState,
};

/// What the Qt5 synthetic-focus workaround did: the AT-SPI write's own
/// outcome, and the error of the FocusOut sent after it, if any.
struct SyntheticFocusWrite {
    write: anyhow::Result<()>,
    focus_out: Option<anyhow::Error>,
}

/// Send FocusIn (Qt5 exposes its widget tree only to a focused window),
/// write, then FocusOut. A failed FocusOut is kept beside the write's
/// outcome instead of replacing it: the write may already have landed.
fn write_with_synthetic_focus(
    focus_in: impl FnOnce() -> anyhow::Result<()>,
    settle: impl FnOnce(),
    write: impl FnOnce() -> anyhow::Result<()>,
    focus_out: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<SyntheticFocusWrite> {
    focus_in()?;
    settle();
    let write = write();
    let focus_out = focus_out().err();
    Ok(SyntheticFocusWrite { write, focus_out })
}

/// Preserve the write outcome and keep a failed FocusOut as a warning when
/// the write succeeded or may have happened.
fn finish_synthetic_focus(written: SyntheticFocusWrite) -> (anyhow::Result<()>, Option<String>) {
    let SyntheticFocusWrite { write, focus_out } = written;
    let warning = if write.is_ok()
        || write
            .as_ref()
            .err()
            .is_some_and(|error| crate::atspi::native::text_write_stop(error).is_some())
    {
        focus_out.as_ref().map(|error| format!("the synthetic FocusOut sent after the write failed ({error:#}), so the window may still act as focused"))
    } else {
        None
    };
    let outcome = crate::token_action_policy::qt5_restore_outcome(
        write,
        focus_out.map_or(Ok(()), Err),
        crate::atspi::native::text_write_stop,
    );
    (outcome, warning)
}

#[cfg(test)]
#[test]
fn a_failed_focus_out_never_hides_a_write_that_was_sent() {
    let failing_focus_out = || Err(anyhow::anyhow!("X11 connection lost"));
    let attempt = |write: anyhow::Result<()>| {
        let written = write_with_synthetic_focus(|| Ok(()), || {}, || write, failing_focus_out)
            .expect("the FocusOut error is kept beside the write, not returned");
        let (outcome, warning) = finish_synthetic_focus(written);
        let result = match outcome {
            Ok(()) => ToolResult::text("Typed 5 character(s) (via AT-SPI with focus workaround).")
                .with_structured(type_text_structured("ax", 5, false)),
            Err(error) if crate::atspi::native::text_write_stop(&error).is_some() => {
                text_route_error_result("type_text", error)
            }
            Err(_) => return None,
        };
        Some(with_cleanup_warning(result, warning))
    };
    let warned = |wire: &Value| {
        let text = wire["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("Warning: the synthetic FocusOut"), "{text}");
        assert!(wire["structuredContent"]["warning"]
            .as_str()
            .is_some_and(|warning| warning.contains("X11 connection lost")));
    };

    // Delivered: still a success, so the caller never writes again.
    let delivered = attempt(Ok(())).expect("a delivered write ends the call");
    assert_ne!(delivered.is_error, Some(true));
    let wire = serde_json::to_value(&delivered).unwrap();
    assert_eq!(wire["structuredContent"]["path"], "ax");
    warned(&wire);

    // Sent and failed: still the unknown outcome, never a plain X11 error.
    let sent = anyhow::Error::new(crate::atspi::InputMayHaveLanded(
        "EditableText.InsertText did not answer in time".into(),
    ));
    let unknown = attempt(Err(sent)).expect("input that may have landed ends the call");
    assert_eq!(unknown.is_error, Some(true));
    let wire = serde_json::to_value(&unknown).unwrap();
    assert_eq!(wire["structuredContent"]["effect"], "unverifiable");
    assert_eq!(
        wire["structuredContent"]["delivery"],
        json!({"mode": "unknown"})
    );
    assert!(wire["structuredContent"].get("escalation").is_none());
    warned(&wire);

    // Nothing written: the next route may run.
    assert!(attempt(Err(anyhow::anyhow!("no editable exposed"))).is_none());
}

/// `wayland::type_text_focused`, one call per character when `pacing` is
/// positive. Wayland backends send a whole string in one request, so the
/// default needs no batching here.
fn wayland_focused_paced(text: &str, pacing: crate::input::TypePacing) -> anyhow::Result<()> {
    if pacing.is_batched() {
        return crate::wayland::type_text_focused(text);
    }
    crate::wayland::type_text_focused_paced(text, std::time::Duration::from_millis(pacing.delay_ms))
}

/// Extra call time a paced `type_text` needs on top of [`text_typing_budget`].
fn paced_extra(chars: usize, pacing: crate::input::TypePacing) -> std::time::Duration {
    std::time::Duration::from_millis(pacing.delay_ms.saturating_mul(chars as u64))
}

/// Structured payload for a `type_text` response. Keeps the legacy
/// `path`/`characters`/`verified` fields for back-compat and adds the cross-tool
/// `effect` tri-state. Linux's AT-SPI `insertText` return value acknowledges
/// the method call but does not read the widget value back, so it and every
/// keystroke / XSendEvent / XTest / Wayland rung are `"unverifiable"` (the
/// caller confirms through a separate observation). No escalation is
/// attached to a successful delivery: the public projection renders one as
/// `delivery_failed`, which is wrong for text that landed but was not read
/// back. Mirrors the macOS `type_text` contract.
fn type_text_structured(path: &str, characters: usize, verified: bool) -> Value {
    let s = json!({
        "path": path,
        "characters": characters,
        "verified": verified,
        "effect": if verified { "confirmed" } else { "unverifiable" },
    });
    // No escalation on a successful-but-unverified delivery: the public
    // projection renders a foreground escalation as `delivery_failed`, which
    // made models re-type text that had already landed. Refusals carry their own.
    let _ = verified;
    s
}

/// Structured payload for the Electron/Chromium AX-echo case: the AT-SPI
/// `insertText` rung returned success on a Chromium embedder, but on those
/// surfaces the a11y bridge can accept and echo the write while the renderer
/// never observes it — so a path=="ax" "confirm" is a shim echo, not ground
/// truth. Mirrors the macOS `type_text` `ax_echo_surface` branch: report
/// effect:"unverifiable" + escalation:{recommended:"px"} (a renderer-focus
/// problem — pixel-focus the field, not foreground-activate it).
fn type_text_structured_electron(text_len: usize) -> Value {
    json!({
        "path": "ax",
        "characters": text_len,
        "verified": false,
        "effect": "unverifiable",
        "escalation": {
            "recommended": "px",
            "reason": "Electron/web surface — the AX write was echoed but the \
                       renderer may not have observed it. Confirm via the screenshot; \
                       if it didn't land, re-type with the element px action (pass x,y \
                       to pixel-focus the field, then type)."
        }
    })
}

/// [`type_text_ax_result`] for an element-addressed insert: the snapshot
/// object is read back (as `set_value` does) and, when the typed text is now
/// part of its value, the result is `effect: confirmed` with a
/// `value_readback` evidence item instead of `unverifiable`.
async fn type_text_ax_result_verified(
    pid: u32,
    token: crate::atspi::TokenElement,
    text: &str,
    route: &str,
) -> ToolResult {
    let text_len = text.chars().count();
    if is_chromium_embedder(pid) {
        return type_text_ax_result(pid, text_len, route);
    }
    let idx = token.index;
    let readback = tokio::task::spawn_blocking(move || crate::atspi::read_value_token(&token))
        .await
        .ok()
        .flatten();
    type_text_readback_result(pid, idx, text, route, readback)
}

/// The typed text is confirmed when the element's fresh value contains it
/// (an insert at the caret) or agrees with it numerically (a spin button
/// that reformats "-40" as "-40.0").
fn type_text_readback_result(
    pid: u32,
    idx: usize,
    text: &str,
    route: &str,
    readback: Option<String>,
) -> ToolResult {
    let text_len = text.chars().count();
    match readback {
        Some(seen)
            if !text.trim().is_empty() && (seen.contains(text) || values_agree(text, &seen)) =>
        {
            let shown: String = seen.chars().take(200).collect();
            ToolResult::text(format!(
                "Typed {text_len} character(s) into element [{idx}] ({route}); it reads back '{shown}'."
            ))
            .with_structured(json!({
                "path": "ax",
                "characters": text_len,
                "verified": true,
                "effect": "confirmed",
                "readback": shown,
                "evidence": [{
                    "kind": "value_readback",
                    "detail": format!("element [{idx}] reads back the typed text"),
                }],
            }))
        }
        Some(seen) => {
            let mut result = type_text_ax_result(pid, text_len, route);
            let shown: String = seen.chars().take(200).collect();
            if let Some(structured) = result.structured_content.as_mut() {
                structured["readback"] = json!(shown);
            }
            result
                .content
                .push(cua_driver_core::protocol::Content::text(format!(
                    "The element reads back '{shown}', which does not contain the typed text; \
                 confirm with get_window_state."
                )));
            result
        }
        None => type_text_ax_result(pid, text_len, route),
    }
}

#[cfg(test)]
mod type_text_readback_tests {
    use super::*;

    #[test]
    fn typed_text_is_confirmed_only_when_read_back() {
        let confirmed =
            type_text_readback_result(1, 3, "-40", "via targeted AT-SPI", Some("-40.0".into()));
        let s = confirmed.structured_content.clone().unwrap();
        assert_eq!(s["effect"], "confirmed");
        assert_eq!(s["verified"], true);
        assert_eq!(s["evidence"][0]["kind"], "value_readback");
        let contained = type_text_readback_result(1, 3, "ab", "r", Some("xxabyy".into()));
        assert_eq!(contained.structured_content.unwrap()["effect"], "confirmed");
        let mismatch = type_text_readback_result(1, 3, "ab", "r", Some("zz".into()));
        let s = mismatch.structured_content.unwrap();
        assert_eq!(s["effect"], "unverifiable");
        assert_eq!(s["readback"], "zz");
        let blind = type_text_readback_result(1, 3, "ab", "r", None);
        assert_eq!(blind.structured_content.unwrap()["effect"], "unverifiable");
    }
}

/// Build the success `ToolResult` for an AT-SPI insert. The EditableText
/// method's boolean is a delivery acknowledgement, not a fresh value readback,
/// so native widgets remain `unverifiable`. Chromium embedders additionally
/// recommend the pixel rung because their accessibility bridge can acknowledge
/// a write the renderer never observes.
fn type_text_ax_result(pid: u32, text_len: usize, route: &str) -> ToolResult {
    if is_chromium_embedder(pid) {
        return ToolResult::text(format!(
            "📨 Sent (unverified) {text_len} character(s) ({route}). — Electron/web \
             surface: the AX layer accepts and echoes the write but the renderer may \
             not have observed it, so the driver cannot confirm via AX. Verify via the \
             screenshot; if it didn't land, re-type with the px form (pass x,y to \
             pixel-focus the field)."
        ))
        .with_structured(type_text_structured_electron(text_len));
    }
    ToolResult::text(format!("Typed {text_len} character(s) ({route})."))
        .with_structured(type_text_structured("ax", text_len, false))
}

/// Qt5 maps its own GUI library; only then is the synthetic-FocusIn bridge
/// workaround in `type_text` worth two extra AT-SPI walks.
fn is_qt5_process(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/maps"))
        .map(|maps| maps.contains("libQt5Gui") || maps.contains("libQt5Widgets"))
        .unwrap_or(false)
}

/// Qt5 workaround: a synthetic FocusIn makes Qt5's AT-SPI bridge expose the
/// widget tree, the write goes through AT-SPI, then FocusOut restores the
/// state. The X11 active window never changes. FocusOut is always attempted;
/// its failure never hides a write that was acknowledged or may have run.
fn qt5_focus_workaround_write(
    pid: u32,
    xid: u64,
    text: &str,
    dispatch: Arc<crate::atspi::native::TextWriteDispatch>,
    warning: Arc<std::sync::Mutex<Option<String>>>,
) -> anyhow::Result<()> {
    if !is_qt5_process(pid) {
        anyhow::bail!("not a Qt5 process; synthetic-FocusIn bridge workaround skipped");
    }
    let attempted = write_with_synthetic_focus(
        || crate::input::send_focus_in(xid),
        || std::thread::sleep(std::time::Duration::from_millis(100)),
        || crate::atspi::native::type_into_editable_with_dispatch(pid, text, dispatch),
        || crate::input::send_focus_out(xid),
    )?;
    let (outcome, cleanup_warning) = finish_synthetic_focus(attempted);
    *warning
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = cleanup_warning;
    outcome
}

/// Stop a token-bound write unless the element proved it has no editable route.
pub(super) fn token_write_failure_result(idx: usize, error: &anyhow::Error) -> Option<ToolResult> {
    use crate::token_action_policy::{write_failure_result, WriteFailure};
    let failure = if crate::atspi::native::is_no_value_route(error) {
        WriteFailure::NoRoute
    } else if error.is::<crate::atspi::native::CachedElementGone>() {
        WriteFailure::Gone
    } else if error.is::<crate::atspi::native::TokenRouteUnavailable>() {
        WriteFailure::BeforeDispatch
    } else if error.is::<crate::atspi::native::WritePartial>() {
        WriteFailure::Partial
    } else {
        WriteFailure::Unknown
    };
    let (code, effect) = write_failure_result(failure)?;
    Some(
        ToolResult::error(format!(
            "type_text: {code}: element [{idx}]: {error:#}; {}",
            if effect == "unverifiable" {
                "the write may have run; re-snapshot before retrying"
            } else {
                "no text was sent"
            }
        ))
        .with_structured(token_failure_structured(
            json!({ "element_index": idx }),
            code,
            effect,
        )),
    )
}

#[cfg(test)]
#[test]
fn type_text_routes_isolated_background_before_generic_wayland_refusal() {
    let source = include_str!("type_text.rs");
    let invoke = source
        .rsplit_once("impl Tool for TypeTextTool {")
        .unwrap()
        .1
        .split_once("async fn invoke")
        .unwrap()
        .1;
    let isolated = invoke
        .find("isolated_hyprland_background(delivery)")
        .expect("type_text must select isolated Hyprland background delivery");
    let generic = invoke
        .find("unavailable_wayland_focused_input_background")
        .expect("type_text must retain the generic Wayland refusal");
    assert!(
        isolated < generic,
        "the plugin route must run before the generic focused-input refusal"
    );
    assert!(invoke.contains("execute_background_text"));
}

// ── type_text ─────────────────────────────────────────────────────────────────

pub struct TypeTextTool {
    pub(crate) state: Arc<ToolState>,
    #[cfg(test)]
    pub(crate) test_hooks: Option<Arc<TypeTextTestHooks>>,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TypeTextBranch {
    HyprlandForeground,
    Inject,
    Targeted,
}

#[cfg(test)]
#[derive(Clone, Copy)]
enum TypeTextTestOutcome {
    Unavailable,
    Gone,
    Unknown,
    Partial,
    Panic,
    Ok,
    NoRoute,
}

#[cfg(test)]
pub(crate) struct TypeTextTestHooks {
    hyprland_foreground: bool,
    inject_mode: bool,
    chromium_or_webkit: bool,
    outcome: TypeTextTestOutcome,
    fallthroughs: std::sync::Mutex<Vec<TypeTextBranch>>,
}

#[cfg(test)]
impl TypeTextTool {
    fn hyprland_foreground(&self, delivery: crate::input::delivery::DeliveryMode) -> bool {
        if let Some(hooks) = &self.test_hooks {
            return hooks.hyprland_foreground;
        }
        hyprland_foreground(delivery)
    }

    fn inject_mode(&self) -> bool {
        if let Some(hooks) = &self.test_hooks {
            return hooks.inject_mode;
        }
        crate::wayland::is_inject_mode()
    }

    fn chromium_or_webkit(&self, pid: u32) -> bool {
        if let Some(hooks) = &self.test_hooks {
            return hooks.chromium_or_webkit;
        }
        is_chromium_embedder(pid) || is_webkitgtk_embedder(pid)
    }

    async fn type_into_token(
        &self,
        pid: u32,
        target: crate::atspi::TokenElement,
        text: String,
    ) -> Result<anyhow::Result<()>, tokio::task::JoinError> {
        if let Some(hooks) = &self.test_hooks {
            let outcome = hooks.outcome;
            return tokio::task::spawn_blocking(move || match outcome {
                TypeTextTestOutcome::Unavailable => {
                    Err(crate::atspi::native::TokenRouteUnavailable("test".into()).into())
                }
                TypeTextTestOutcome::Gone => {
                    Err(crate::atspi::native::CachedElementGone("test".into()).into())
                }
                TypeTextTestOutcome::Unknown => Err(anyhow::anyhow!("test write error")),
                TypeTextTestOutcome::Partial => Err(crate::atspi::native::WritePartial {
                    step: crate::text_write_policy::WriteStep {
                        step: crate::text_write_policy::Step::InsertText,
                        bytes: text.len(),
                        units: None,
                    },
                }
                .into()),
                TypeTextTestOutcome::Panic => panic!("test task panic"),
                TypeTextTestOutcome::Ok => Ok(()),
                TypeTextTestOutcome::NoRoute => Err(anyhow::anyhow!("no_value_route: test")),
            })
            .await;
        }
        tokio::task::spawn_blocking(move || crate::atspi::type_into_token(pid, &target, &text))
            .await
    }

    fn fallthrough(&self, branch: TypeTextBranch) -> Option<ToolResult> {
        let hooks = self.test_hooks.as_ref()?;
        hooks.fallthroughs.lock().unwrap().push(branch);
        Some(
            ToolResult::text("test fallthrough").with_structured(json!({"test_fallthrough": true})),
        )
    }
}
#[cfg(test)]
macro_rules! type_text_hyprland {
    ($tool:expr, $delivery:expr) => {
        $tool.hyprland_foreground($delivery)
    };
}
#[cfg(not(test))]
macro_rules! type_text_hyprland {
    ($tool:expr, $delivery:expr) => {
        hyprland_foreground($delivery)
    };
}
#[cfg(test)]
macro_rules! type_text_inject {
    ($tool:expr) => {
        $tool.inject_mode()
    };
}
#[cfg(not(test))]
macro_rules! type_text_inject {
    ($tool:expr) => {
        crate::wayland::is_inject_mode()
    };
}
#[cfg(test)]
macro_rules! type_text_web {
    ($tool:expr, $pid:expr) => {
        $tool.chromium_or_webkit($pid)
    };
}
#[cfg(not(test))]
macro_rules! type_text_web {
    ($tool:expr, $pid:expr) => {
        is_chromium_embedder($pid) || is_webkitgtk_embedder($pid)
    };
}
#[cfg(test)]
macro_rules! type_text_token {
    ($tool:expr, $pid:expr, $target:expr, $text:expr) => {
        $tool.type_into_token($pid, $target, $text).await
    };
}
#[cfg(not(test))]
macro_rules! type_text_token {
    ($tool:expr, $pid:expr, $target:expr, $text:expr) => {
        tokio::task::spawn_blocking(move || crate::atspi::type_into_token($pid, &$target, &$text))
            .await
    };
}

#[cfg(test)]
#[path = "impl_/type_text_token_routing_tests.rs"]
mod type_text_token_routing_tests;

static TYPE_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for TypeTextTool {
    fn def(&self) -> &ToolDef {
        TYPE_DEF.get_or_init(|| ToolDef {
            name: "type_text".into(),
            description: "Type text to a window via XSendEvent (KeyPress/KeyRelease). No focus steal.".into(),
            input_schema: json!({
                "type":"object","required":["text"],"properties":{
                    "session": cua_driver_core::tool_schema::session_schema(),
                    "pid":{"type":"integer","description":"Target process ID. Omit with scope \"desktop\" to type into the focused application."},
                    "window_id":{"type":"integer","description":"Window id from list_windows. Required with x/y; optional with element_token (the token carries it)."},
                    "text":{"type":"string","description":"Text to type."},
                    "delay_ms":{"type":"integer","minimum":0,"maximum":200,"description":"Milliseconds between characters. Default 0 sends batched key events (up to 16 per batch; Return and Tab stay real key presses). A positive value sends one key per character with this pause, for debounced search boxes and autocomplete."},
                    "type_budget_ms":{"type":"integer","minimum":1,"description":"Optional wall-clock typing budget in milliseconds. When exhausted mid-string, typing halts immediately and returns a partial result with the exact delivered character count."},
                    "literal":{"type":"boolean","description":"Type text exactly as given; by default a trailing run of unbalanced agent-protocol closing tags is dropped."},
                    "element_token": cua_driver_core::tool_schema::element_token_schema(),
                    "x":{"type":"number","description":"Pixel X of the field to type into — the element px action form. Pass x,y (no element_token) and the tool pixel-clicks there to establish real renderer focus, then types. Use for Chromium/Electron inputs the AX path can't reach. Window-local pixels of the target window's own get_window_state screenshot by default (same convention as click); for get_desktop_state pixels pass scope:\"desktop\" (or coordinate_frame:\"desktop\") — a bare pid+x/y is otherwise misinterpreted as window-local and can focus the wrong widget."},
                    "y":{"type":"number","description":"Pixel Y of the field (see x)."},
                    "scope":{"type":"string","enum":["window","desktop"],"default":"window","description":"Use \"desktop\" with no pid to type into the focused application. Default \"window\"."},
                    "coordinate_frame": coordinate_frame_schema(),
                    "delivery_mode": crate::input::delivery::delivery_mode_schema()
                },"additionalProperties":false
            }),
            read_only: false, destructive: true, idempotent: false, open_world: true,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let pacing = crate::input::TypePacing::from_args(&args);
        if (args.opt_str("scope").as_deref() == Some("desktop")
            || coordinate_frame_is_desktop(&args))
            && args.get("pid").is_none()
        {
            let input = match parse_typed_projection::<TypeTextInput>("type_text", &args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            let text = cua_driver_core::text_sanitize::strip_unless_literal(&input.text, &args)
                .into_owned();
            if let Err(refusal) = crate::security_prompt::guard_focused_keys(&args).await {
                return refusal;
            }
            if let Some(refusal) = crate::save_panel::refuse_if_save_panel_focused(
                "type_text",
                crate::save_panel::Intent::Type { text: text.clone() },
            )
            .await
            {
                return refusal;
            }
            position_named_session_keyboard_cursor(&self.state, &args, 0, 0, None, None, false)
                .await;
            let wayland = crate::wayland::is_wayland();
            let path = if wayland { "wayland_focused" } else { "xtest" };
            let result = spawn_blocking_bounded(
                "desktop type_text",
                text_typing_budget(&text) + paced_extra(text.chars().count(), pacing),
                move || {
                    if wayland {
                        wayland_focused_paced(&text, pacing)
                    } else {
                        crate::input::send_type_text_xtest_paced(&text, pacing)
                    }
                },
            )
            .await;
            return match result {
                Ok(Ok(())) => ToolResult::text("Typed text into the focused desktop application.")
                    .with_structured(
                        json!({"scope":"desktop","path":path,"effect":"unverifiable"}),
                    ),
                Ok(Err(error)) => input_error_result(error),
                Err(error) => ToolResult::error(format!("Task error: {error}")),
            };
        }
        let mut pid = args.u64_or("pid", 0) as u32;
        let text_raw = match args.require_str("text") {
            Ok(v) => v,
            Err(e) => return e,
        };
        // Strip trailing agent-protocol closing tags — see
        // cua_driver_core::text_sanitize docs for rationale.
        let text =
            cua_driver_core::text_sanitize::strip_unless_literal(&text_raw, &args).into_owned();
        let resolved = match self.state.snapshots.resolve(pid as i32, &args) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let token = match prove_token_element(pid, &resolved, "type_text").await {
            Ok(token) => token,
            Err(refusal) => return refusal,
        };
        if let Some(refusal) = refuse_if_disabled(pid, &resolved, "type_text").await {
            return refusal;
        }
        // Characters a keymap cannot type are named in the result, unless the
        // target is a password field or unknown (no element_token).
        let secret = match token.clone() {
            Some(target) => {
                tokio::task::spawn_blocking(move || crate::atspi::is_password_token(&target))
                    .await
                    .unwrap_or(true)
            }
            None => true,
        };
        let (resolved_elem_idx, resolved_window_id) = match &resolved {
            cua_driver_core::element_token::ResolvedElement::Element {
                element_index,
                window_id,
                ..
            } => (Some(*element_index), Some(*window_id)),
            cua_driver_core::element_token::ResolvedElement::None => (None, None),
        };
        let xid_opt = resolved_window_id.or(args.opt_u64("window_id"));

        // Resolve XID: use window_id if given, else first window for pid.
        let xid = match xid_opt {
            Some(x) => x,
            None => {
                let windows = tokio::task::spawn_blocking(move || {
                    crate::x11::list_windows(if pid == 0 { None } else { Some(pid) })
                })
                .await
                .unwrap_or_default();
                // pid omitted: the keys go to the active window, like a
                // physical keyboard would, and the action adopts its pid.
                let chosen = if pid == 0 {
                    let active = crate::x11::active_window();
                    windows
                        .iter()
                        .find(|w| Some(w.xid) == active && w.pid.is_some())
                        .or_else(|| windows.iter().find(|w| w.is_on_screen && w.pid.is_some()))
                } else {
                    // The pid's active window, else its largest on-screen
                    // toplevel: LibreOffice and GIMP own hidden/utility
                    // toplevels that a plain `first()` could pick, and an
                    // unmapped window cannot take the virtual keyboard focus.
                    let active = crate::x11::active_window();
                    windows
                        .iter()
                        .find(|w| Some(w.xid) == active)
                        .or_else(|| {
                            windows
                                .iter()
                                .filter(|w| w.is_on_screen)
                                .max_by_key(|w| u64::from(w.width) * u64::from(w.height))
                        })
                        .or_else(|| windows.first())
                };
                match chosen {
                    Some(w) => {
                        if pid == 0 {
                            pid = w.pid.unwrap_or(0);
                        }
                        w.xid
                    }
                    None => {
                        return ToolResult::error(format!(
                            "No windows found for pid {pid}. Provide window_id."
                        ))
                    }
                }
            }
        };
        if let Err(refusal) =
            crate::security_prompt::guard_target(&args, pid, Some(xid), true).await
        {
            return refusal;
        }
        // The pixel form clicks the field before its keys.
        if args.get("x").is_some() {
            if let Err(refusal) =
                crate::security_prompt::guard_target(&args, pid, Some(xid), false).await
            {
                return refusal;
            }
        }
        if let Some(refusal) = crate::save_panel::refuse_if_save_panel_for_window(
            "type_text",
            pid,
            xid,
            crate::save_panel::Intent::Type { text: text.clone() },
            None,
        )
        .await
        {
            return refusal;
        }
        let delivery = crate::input::delivery::DeliveryMode::from_args(&args);
        if isolated_hyprland_background(delivery)
            && resolved_elem_idx.is_none()
            && args.get("x").is_none()
            && args.get("y").is_none()
        {
            if xid_opt.is_none() {
                return isolated_hyprland_refusal(
                    "an exact window_id is required for isolated text",
                );
            }
            match crate::wayland::hyprland_input::text_actions(&text) {
                Ok(actions) if !actions.is_empty() => {}
                Ok(_) => return isolated_hyprland_refusal("background text must not be empty"),
                Err(error) => return isolated_hyprland_refusal(error.to_string()),
            }
            position_named_session_keyboard_cursor(&self.state, &args, pid, xid, None, None, true)
                .await;
            let owner = named_session_cursor_key(&args);
            let (_cancellation, dispatch) =
                match spawn_isolated_hyprland(&args, move |cancellation| {
                    crate::wayland::hyprland_input::execute_background_text(
                        owner,
                        pid,
                        xid,
                        &text,
                        cancellation,
                    )
                }) {
                    Ok(dispatch) => dispatch,
                    Err(refusal) => return refusal,
                };
            return match dispatch.await {
                Ok(result) => isolated_hyprland_result(result),
                Err(error) => isolated_hyprland_task_error(error, false),
            };
        }
        if let Some(refusal) = unavailable_chromium_background(pid, delivery) {
            return refusal;
        }
        if resolved_elem_idx.is_none() {
            if let Some(refusal) = unavailable_wayland_focused_input_background(delivery, true) {
                return refusal;
            }
        }

        let px = args.get("x").and_then(|value| value.as_f64());
        let py = args.get("y").and_then(|value| value.as_f64());
        if px.is_some() != py.is_some() {
            return invalid_pointer_arguments(
                "type_text",
                "x and y must be passed together (a pixel focus point), or neither",
            );
        }
        if px.is_some() && resolved_elem_idx.is_some() {
            return ToolResult::error(
                "Pass either element_token (ax) or x,y (px) to type_text, not both.",
            );
        }

        if type_text_hyprland!(self, delivery) {
            if xid_opt.is_none() {
                return foreground_hyprland_refusal("an exact window_id is required");
            }
            // Native editables retain their verifiable, addressed AT-SPI route; an
            // explicit token must establish it before any key fallback. Chromium/WebKit
            // stay on key events: their bridges can echo a write the renderer never sees.
            if let Some(element) = token.clone().filter(|_| !type_text_web!(self, pid)) {
                let text_ax = text.clone();
                let target = element.clone();
                let result = type_text_token!(self, pid, target, text_ax);
                match result {
                    Ok(Ok(())) => {
                        position_named_session_keyboard_cursor(
                            &self.state,
                            &args,
                            pid,
                            xid,
                            token.clone(),
                            None,
                            true,
                        )
                        .await;
                        return type_text_ax_result(
                            pid,
                            text.chars().count(),
                            "via targeted AT-SPI",
                        );
                    }
                    Ok(Err(error)) => {
                        if let Some(refusal) = token_write_failure_result(element.index, &error) {
                            return refusal;
                        }
                    }
                    Err(error) => {
                        return token_write_failure_result(
                            element.index,
                            &anyhow::anyhow!("task failed: {error}"),
                        )
                        .expect("unknown write outcome must refuse")
                    }
                }
            }
            #[cfg(test)]
            if let Some(result) = self.fallthrough(TypeTextBranch::HyprlandForeground) {
                return result;
            }
            match crate::wayland::hyprland_input::text_actions(&text) {
                Ok(actions) if !actions.is_empty() => {}
                Ok(_) => return foreground_hyprland_refusal("foreground text must not be empty"),
                Err(error) => return foreground_hyprland_refusal(error.to_string()),
            }
            if let Err(error) =
                focus_hyprland_foreground(&self.state, &args, pid, xid, token.clone(), px.zip(py))
                    .await
            {
                return error;
            }
            if named_session_cursor_key(&args).is_some() {
                if px.is_none() {
                    position_named_session_keyboard_cursor(
                        &self.state,
                        &args,
                        pid,
                        xid,
                        token.clone(),
                        None,
                        true,
                    )
                    .await;
                }
            } else {
                announce_keyboard_target(&args, pid, xid, token.clone(), px.zip(py)).await;
            }
            let owner = named_session_cursor_key(&args);
            let (_cancellation, dispatch) =
                match spawn_isolated_hyprland(&args, move |cancellation| {
                    crate::wayland::hyprland_input::execute_foreground_text(
                        owner,
                        pid,
                        xid,
                        &text,
                        cancellation,
                    )
                }) {
                    Ok(dispatch) => dispatch,
                    Err(_) => {
                        return foreground_hyprland_refusal(
                            "authenticated admitted lifecycle required",
                        )
                    }
                };
            return hyprland_input_result(
                match dispatch.await {
                    Ok(result) => result,
                    Err(error) => Err(crate::wayland::hyprland_input::unknown_dispatch(
                        error.into(),
                        0,
                    )),
                },
                true,
            );
        }

        position_named_session_keyboard_cursor(
            &self.state,
            &args,
            pid,
            xid,
            token.clone(),
            px.zip(py),
            true,
        )
        .await;

        let text_len = text.chars().count();
        // Native toolkit editables have a stronger focus-free route than raw
        // compositor keyboard injection; a token-bound route must be proven absent
        // before key fallback. Keep Chromium/WebKit on real key events because their
        // accessibility bridges may echo a write that never reaches renderer state.
        if let Some(element) = token
            .clone()
            .filter(|_| type_text_inject!(self) && !type_text_web!(self, pid))
        {
            let text_at = text.clone();
            let target = element.clone();
            match type_text_token!(self, pid, target, text_at) {
                Ok(Ok(())) => {
                    return type_text_ax_result_verified(pid, element, &text, "via targeted AT-SPI")
                        .await
                }
                Ok(Err(error)) => {
                    if let Some(refusal) = token_write_failure_result(element.index, &error) {
                        return refusal;
                    }
                }
                Err(error) => {
                    return token_write_failure_result(
                        element.index,
                        &anyhow::anyhow!("task failed: {error}"),
                    )
                    .expect("unknown write outcome must refuse")
                }
            }
        }
        // The private nested compositor can target the owning Wayland client
        // directly. Establish widget-local focus first, without changing the
        // compositor's focused toplevel, so keys reach the addressed control.
        if type_text_inject!(self) {
            #[cfg(test)]
            if let Some(result) = self.fallthrough(TypeTextBranch::Inject) {
                return result;
            }
            if let Err(error) =
                focus_nested_inject_target(&self.state, &args, pid, xid, token.clone(), px.zip(py))
                    .await
            {
                return error;
            }
            let text_w = text.clone();
            let result = tokio::task::spawn_blocking(move || {
                crate::wayland::inject_type_text(pid, xid, &text_w)
            })
            .await;
            return match result {
                Ok(Ok(())) => ToolResult::text(format!(
                    "Typed {text_len} character(s) (focus-free via cua-compositor)."
                ))
                .with_structured(type_text_structured(
                    "key_events",
                    text_len,
                    false,
                )),
                Ok(Err(e)) => ToolResult::error(e.to_string()),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        // ── px form: focus by pixel-click, then type into the now-focused element ──
        // Pass x,y (no element_token) for an *element px action*: pixel-click
        // the field to give the renderer the real keyboard focus the AT-SPI path
        // can't, then fall through to the focused-element type path below (it
        // escalates AT-SPI → key events and lands once focused). Reuses ClickTool's
        // exact coordinate translation + delivery_mode.
        let mut sensitive_hit: Option<
            cua_driver_core::snapshot_compaction::SensitiveHitObservation,
        > = None;
        if let (Some(cx), Some(cy)) = (px, py) {
            if let Some(refusal) = unavailable_webkit_keyboard_background(pid, delivery) {
                return refusal;
            }
            let from_zoom = args.bool_or("from_zoom", false);
            let sensitive_before_px =
                cua_driver_core::snapshot_compaction::current_global_sensitive_field();
            if let Err(e) = focus_by_pixel(
                &self.state,
                pid,
                Some(xid),
                (cx, cy),
                delivery.is_foreground(),
                &args,
                from_zoom,
            )
            .await
            {
                return e;
            }
            sensitive_hit = cua_driver_core::snapshot_compaction::sensitive_hit_from_transition(
                sensitive_before_px.as_ref(),
                cua_driver_core::snapshot_compaction::current_global_sensitive_field(),
            );
            // resolved_elem_idx stays None → the type path below writes to the now-
            // focused element via the background key / AT-SPI rung.
        }
        if sensitive_hit.is_none() && resolved_elem_idx.is_none() {
            sensitive_hit = probe_atspi_sensitive_focused(pid, xid);
        }
        let secret = secret || sensitive_hit.is_some();

        if resolved_elem_idx.is_some() {
            if let Some(refusal) = unavailable_webkit_keyboard_background(pid, delivery) {
                return refusal;
            }
        }

        // Renderer EditableText writes can update the accessible value without
        // emitting the DOM input event. For an explicit foreground request on
        // native Wayland, focus the named field and send real keyboard input so
        // Chromium/WebKit observe the same event sequence as a user.
        if delivery.is_foreground()
            && crate::wayland::is_wayland()
            && (is_chromium_embedder(pid) || is_webkitgtk_embedder(pid))
        {
            if let Some(element) = token.clone() {
                let idx = element.index;
                let text_w = text.clone();
                let result = spawn_blocking_bounded(
                    "type_text",
                    text_typing_budget(&text_w) + paced_extra(text_w.chars().count(), pacing),
                    move || {
                        crate::interaction::with_target_foreground(
                            pid,
                            xid,
                            crate::interaction::session_policy().typing,
                            || {
                                if !crate::atspi::focus_token(pid, &element)? {
                                    anyhow::bail!(
                                    "AT-SPI Component.GrabFocus returned false for element {idx}"
                                );
                                }
                                crate::wayland::keyboard_route::tracked(|| {
                                    wayland_focused_paced(&text_w, pacing)
                                })
                            },
                        )
                    },
                )
                .await;
                return match result {
                    Ok(Ok(((), route))) => ToolResult::text(format!(
                        "Typed {text_len} character(s){}.",
                        crate::wayland::keyboard_route::via(route)
                    ))
                    .with_structured(type_text_structured("key_events", text_len, false)),
                    Ok(Err(error)) => stale_observed_element("type_text", idx, &error)
                        .unwrap_or_else(|| ToolResult::error(error.to_string())),
                    Err(error) => ToolResult::error(format!("Task error: {error}")),
                };
            }
        }

        // AX addressing names one exact editable. Try this focus-free route
        // before native Wayland keyboard injection, which can only target the
        // compositor's globally focused surface.
        if let Some(element) = token.clone() {
            let text_at = text.clone();
            let target = element.clone();
            let targeted = type_text_token!(self, pid, target, text_at);
            match targeted {
                Ok(Ok(())) => {
                    return type_text_ax_result_verified(pid, element, &text, "via targeted AT-SPI")
                        .await
                }
                // Any outcome other than "this element proved it has no
                // editable route" ends the call: the write may have run, the
                // object is gone, or the route failed before dispatch.
                Ok(Err(error)) => {
                    if let Some(refusal) = token_write_failure_result(element.index, &error) {
                        return refusal;
                    }
                    // Nothing was written, and only the focused surface takes
                    // keys on native Wayland: a background call stops here.
                    if !delivery.is_foreground() && crate::wayland::is_wayland() {
                        return crate::input::delivery::background_unavailable_error(
                            crate::input::delivery::BackgroundUnavailable::FocusedInputOnly,
                        );
                    }
                }
                Err(error) => {
                    return token_write_failure_result(
                        element.index,
                        &anyhow::anyhow!("task failed: {error}"),
                    )
                    .expect("unknown write outcome must refuse")
                }
            }
        }

        #[cfg(test)]
        if let Some(result) = self.fallthrough(TypeTextBranch::Targeted) {
            return result;
        }

        // Native Wayland: keys go to the *focused* surface (no pid/window
        // targeting in the protocol). Type via the virtual-keyboard tool; pair
        // with a prior `click`/`activate` to focus the intended window.
        if crate::wayland::is_wayland() {
            if !delivery.is_foreground() {
                return crate::input::delivery::background_unavailable_error(
                    crate::input::delivery::BackgroundUnavailable::FocusedInputOnly,
                );
            }
            let text_w = text.clone();
            let element = token.clone();
            let result = spawn_blocking_bounded(
                "type_text",
                text_typing_budget(&text_w) + paced_extra(text_w.chars().count(), pacing),
                move || {
                    crate::interaction::with_target_foreground(
                        pid,
                        xid,
                        crate::interaction::session_policy().typing,
                        || {
                            if let Some(element) = &element {
                                if !crate::atspi::focus_token(pid, element)? {
                                    anyhow::bail!(
                                        "AT-SPI Component.GrabFocus returned false for element {}",
                                        element.index
                                    );
                                }
                            }
                            crate::wayland::keyboard_route::tracked(|| {
                                wayland_focused_paced(&text_w, pacing)
                            })
                        },
                    )
                },
            )
            .await;
            return match result {
                Ok(Ok(((), route))) => ToolResult::text(format!(
                    "Typed {text_len} character(s){}.",
                    crate::wayland::keyboard_route::via(route)
                ))
                .with_structured(type_text_structured(
                    "key_events",
                    text_len,
                    false,
                )),
                Ok(Err(e)) => resolved_elem_idx
                    .and_then(|idx| stale_observed_element("type_text", idx, &e))
                    .unwrap_or_else(|| ToolResult::error(e.to_string())),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        // Terminal short-circuit: when the target window's WM_CLASS marks it
        // as a terminal emulator (Ghostty / Alacritty / kitty / …), skip the
        // AT-SPI path entirely. Terminals expose an editable text area that
        // AT-SPI `insertText` would aim at, but the write never reaches the
        // pty, so the user sees "type acknowledged but nothing appeared".
        // Try pty-master injection first (most reliable), then XTest key
        // synthesis. Either way the structured response reports
        // `path: "key_events"` so callers can verify the route taken.
        let pid_is_terminal = is_terminal_process(pid);
        let wm_class_is_terminal =
            tokio::task::spawn_blocking(move || crate::terminal::is_terminal_window(xid))
                .await
                .unwrap_or(false);
        if pid_is_terminal || wm_class_is_terminal {
            let text_len = text.chars().count();
            let text_t = text.clone();
            let foreground = delivery.is_foreground();
            let cursor_id = resolve_cursor_key(&args);
            let key_dispatch = Arc::new(crate::atspi::native::TextWriteDispatch::default());
            let key_gate = key_dispatch.clone();
            let result = spawn_text_write_bounded(
                "type_text terminal",
                text_typing_budget(&text) + paced_extra(text_len, pacing),
                &[key_dispatch],
                text.len(),
                move || -> anyhow::Result<(&'static str, Option<crate::input::KeyboardDeliveryReport>)> {
                use crate::atspi::native::gated_route;
                // pty-master injection is preferred — it skips the X event
                // queue entirely. Falls through to key events if the terminal
                // isn't reachable that way (descendant pty unresolvable).
                if gated_terminal_input(&key_gate, pid, xid, &text_t)? {
                    return Ok(("pty", None));
                }
                if foreground {
                    gated_route(&key_gate, || {
                        crate::interaction::with_x11_foreground(
                            xid,
                            crate::input::ForegroundOptions::pointer(),
                            crate::interaction::session_policy().typing,
                            || crate::input::send_type_text_xtest_paced(&text_t, pacing),
                        )
                        .map(|(value, _report)| value)
                    })?;
                    return Ok(("key_events_fg", None));
                }
                // Background: real key events through the XI2 virtual master
                // keyboard (xterm/gnome-terminal accept them like physical input).
                match gated_route(&key_gate, || {
                    background_text_route(&cursor_id, pid, xid, &text_t, pacing)
                })? {
                    Some(KeyRoute::Mpx(report)) => Ok((crate::input::MPX_UINPUT_PATH, Some(*report))),
                    _ => Ok(("background_unavailable", None)),
                }
            })
            .await;
            return match result {
                Ok(Ok(("background_unavailable", _))) => background_keyboard_refusal(atspi_up()),
                Ok(Ok((_, Some(report)))) => type_text_mpx_result(text_len, report, secret),
                Ok(Ok((path, None))) => ToolResult::text(format!(
                    "Typed {text_len} character(s) (terminal emulator: pty/XTest key events)."
                ))
                .with_structured(type_text_structured(path, text_len, false)),
                Ok(Err(e)) => text_route_error_result("type_text", e),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }
        // Foreground means the caller explicitly permits activation: behave like
        // a user. Activate the window and confirm it holds the input focus,
        // GrabFocus the indexed element when one was given, then type REAL key
        // events via XTest. The AT-SPI EditableText probes below are skipped on
        // purpose: on large trees (LibreOffice) they stall for the full bus
        // timeout, Chromium/WebKitGTK echo them without the renderer seeing the
        // input, and for a spreadsheet cell / canvas they would target the
        // wrong widget anyway. The whole transaction is deadline-bounded.
        if delivery.is_foreground() {
            let text_f = text.clone();
            let element = token.clone();
            let key_dispatch = Arc::new(crate::atspi::native::TextWriteDispatch::default());
            let key_gate = key_dispatch.clone();
            let result = spawn_text_write_bounded(
                "foreground type_text",
                text_typing_budget(&text) + paced_extra(text_len, pacing),
                &[key_dispatch],
                text.len(),
                move || {
                    crate::interaction::with_x11_foreground(
                        xid,
                        crate::input::ForegroundOptions::keyboard(),
                        crate::interaction::session_policy().typing,
                        || {
                            if let Some(element) = &element {
                                if !crate::atspi::focus_token(pid, element)? {
                                    anyhow::bail!(
                                        "AT-SPI Component.GrabFocus returned false for element {}",
                                        element.index
                                    );
                                }
                            }
                            crate::atspi::native::gated_route(&key_gate, || {
                                crate::input::send_type_text_xtest_paced(&text_f, pacing)
                            })
                        },
                    )
                },
            )
            .await;
            return match result {
                Ok(Ok(((), report))) => {
                    let msg = format!(
                        "Typed {text_len} character(s) as real key events \
                         (delivery_mode=foreground, focus_after={}); not verified — \
                         confirm with a screenshot.{}",
                        report.focus_after.as_str(),
                        report.focus_note()
                    );
                    let mut extra = serde_json::Map::new();
                    extra.insert("characters".into(), json!(text_len));
                    let mut structured = foreground_structured("key_events_fg", report, extra);
                    cua_driver_core::snapshot_compaction::attach_sensitive_field_event(
                        &mut structured,
                        sensitive_hit.as_ref(),
                    );
                    ToolResult::text(msg).with_structured(structured)
                }
                Ok(Err(e)) => text_route_error_result("type_text", e),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        // With a focus-free real keyboard available, type where the widget
        // focus is — exactly what a physical keyboard does after the click that
        // focused the field. The blind AT-SPI editable search below can pick a
        // different editable of the app (it "succeeded" into GIMP's wrong entry
        // and VS Code's search box); it stays as the fallback for hosts without
        // the MPX route and for explicit element targets.
        if !delivery.is_foreground()
            && resolved_elem_idx.is_none()
            && crate::input::real_keyboard_input_available()
        {
            let text_b = text.clone();
            let cursor_id = resolve_cursor_key(&args);
            let key_dispatch = Arc::new(crate::atspi::native::TextWriteDispatch::default());
            let key_gate = key_dispatch.clone();
            let result = spawn_text_write_bounded(
                "background type_text",
                text_typing_budget(&text) + paced_extra(text_len, pacing),
                &[key_dispatch],
                text.len(),
                move || {
                    crate::atspi::native::gated_route(&key_gate, || {
                        background_text_route(&cursor_id, pid, xid, &text_b, pacing)
                    })
                },
            )
            .await;
            match result {
                Ok(Ok(Some(KeyRoute::Mpx(report)))) => {
                    return type_text_mpx_result(text_len, *report, secret)
                }
                Ok(Err(e)) => return text_route_error_result("type_text", e),
                Err(e) => return ToolResult::error(format!("Task error: {e}")),
                Ok(Ok(_)) => {}
            }
        }

        // Prefer the focused widget — the element the user just clicked. If a
        // NON-editable input holds keyboard focus (a spreadsheet cell, a
        // terminal, a canvas), the focus-free AT-SPI editable search below would
        // grab the wrong field (e.g. gnumeric's name box instead of the selected
        // cell, or skip a terminal entirely), so synth-type into the focused
        // widget instead: terminals via pty injection, everything else via
        // XSendEvent to the focused window. A focused *editable* (Some(true)) or
        // nothing focused (None) falls through to the existing AT-SPI-first flow.
        let focus_kind = tokio::task::spawn_blocking(move || {
            crate::atspi::focused_is_editable(pid).ok().flatten()
        })
        .await
        .ok()
        .flatten();
        if focus_kind == Some(false) {
            if !delivery.is_foreground() {
                // A spreadsheet cell / canvas / terminal holds the widget focus:
                // real key events aimed at this window are the only thing that
                // types there. The XI2 virtual master keyboard delivers them
                // without touching the user's focus; terminals take the pty.
                let text_b = text.clone();
                let cursor_id = resolve_cursor_key(&args);
                let key_dispatch = Arc::new(crate::atspi::native::TextWriteDispatch::default());
                let key_gate = key_dispatch.clone();
                let result = spawn_text_write_bounded(
                    "background type_text",
                    text_typing_budget(&text) + paced_extra(text_len, pacing),
                    &[key_dispatch],
                    text.len(),
                    move || -> anyhow::Result<Option<KeyRoute>> {
                        if gated_terminal_input(&key_gate, pid, xid, &text_b)? {
                            return Ok(Some(KeyRoute::Terminal));
                        }
                        crate::atspi::native::gated_route(&key_gate, || {
                            background_text_route(&cursor_id, pid, xid, &text_b, pacing)
                        })
                    },
                )
                .await;
                return match result {
                    Ok(Ok(Some(KeyRoute::Terminal))) => ToolResult::text(format!(
                        "Typed {text_len} character(s) into the focused terminal (pty)."
                    ))
                    .with_structured(type_text_structured("key_events", text_len, false)),
                    Ok(Ok(Some(KeyRoute::Mpx(report)))) => {
                        type_text_mpx_result(text_len, *report, secret)
                    }
                    Ok(Ok(_)) => background_keyboard_refusal(atspi_up()),
                    Ok(Err(e)) => text_route_error_result("type_text", e),
                    Err(e) => ToolResult::error(format!("Task error: {e}")),
                };
            }
            let text_f = text.clone();
            let key_dispatch = Arc::new(crate::atspi::native::TextWriteDispatch::default());
            let key_gate = key_dispatch.clone();
            let result = spawn_text_write_bounded(
                "foreground type_text",
                text_typing_budget(&text) + paced_extra(text_len, pacing),
                &[key_dispatch],
                text.len(),
                move || {
                    if gated_terminal_input(&key_gate, pid, xid, &text_f)? {
                        return Ok(());
                    }
                    // XTest (real input to the focused window), NOT XSendEvent: GTK/Qt
                    // drop synthetic key events, so a spreadsheet cell / canvas would
                    // stay empty. The click that gave this widget focus already put it
                    // under the X input focus, so XTest-to-focus lands correctly.
                    crate::interaction::with_x11_foreground(
                        xid,
                        crate::input::ForegroundOptions::pointer(),
                        crate::interaction::session_policy().typing,
                        || {
                            crate::atspi::native::gated_route(&key_gate, || {
                                crate::input::send_type_text_xtest_paced(&text_f, pacing)
                            })
                        },
                    )
                    .map(|(value, _report)| value)
                },
            )
            .await;
            return match result {
                Ok(Ok(())) => {
                    let mut structured = type_text_structured("key_events", text_len, false);
                    cua_driver_core::snapshot_compaction::attach_sensitive_field_event(
                        &mut structured,
                        sensitive_hit.as_ref(),
                    );
                    ToolResult::text(format!(
                        "Typed {text_len} character(s) into the focused widget."
                    ))
                    .with_structured(structured)
                }
                Ok(Err(e)) => text_route_error_result("type_text", e),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        // Focus-free AT-SPI EditableText first (Qt6, GTK4), then the Qt5
        // synthetic-FocusIn workaround (Qt5 exposes no widgets while
        // unfocused). A stage that may have changed the field ends the call;
        // only a stage that changed nothing lets the next route run. Each
        // stage has its own dispatch: a native lookup timeout closes its
        // stage's gate even when nothing was sent. Both stages run under one
        // bounded worker, so the call's deadline and input admission cover
        // the Qt5 FocusIn/FocusOut too.
        let first_dispatch = Arc::new(crate::atspi::native::TextWriteDispatch::default());
        let qt5_dispatch = Arc::new(crate::atspi::native::TextWriteDispatch::default());
        let qt5_warning = Arc::new(std::sync::Mutex::new(None));
        let stages = {
            let worker_warning = qt5_warning.clone();
            let (first_gate, qt5_gate) = (first_dispatch.clone(), qt5_dispatch.clone());
            let text = text.clone();
            spawn_text_write_bounded(
                "type_text",
                typing_budget(text_len, crate::wayland::niri::is_session()),
                &[first_dispatch, qt5_dispatch],
                text.len(),
                move || {
                    Ok(crate::token_action_policy::untargeted_ax_stages(
                        crate::atspi::native::text_write_stop,
                        || {
                            crate::atspi::native::type_into_editable_with_dispatch(
                                pid, &text, first_gate,
                            )
                        },
                        || qt5_focus_workaround_write(pid, xid, &text, qt5_gate, worker_warning),
                    ))
                },
            )
            .await
        };
        match stages {
            // Electron/Chromium can echo this write without the renderer
            // observing it, so the confirm is suppressed there (mirrors macOS).
            Ok(Ok(crate::token_action_policy::UntargetedAx::Written(route))) => {
                let warning = qt5_warning
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                return with_cleanup_warning(type_text_ax_result(pid, text_len, route), warning);
            }
            Ok(Ok(crate::token_action_policy::UntargetedAx::Stopped(error))) => {
                let warning = qt5_warning
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                return with_cleanup_warning(text_route_error_result("type_text", error), warning);
            }
            Ok(Ok(crate::token_action_policy::UntargetedAx::NotWritten)) => {}
            // The deadline passed or a stage panicked after a write began: it
            // may have run, so no later route may write again.
            Ok(Err(error)) if crate::atspi::native::text_write_stop(&error).is_some() => {
                return text_route_error_result("type_text", error);
            }
            // Timed out (or panicked) before any write began: the closed gates
            // refuse a late write, so the key routes below may run (as upstream
            // falls back after a stalled Qt5 stage).
            Ok(Err(_)) | Err(_) => {}
        }

        // Track which path the final fallback chain took, so the
        // structured response stays honest. The closure can't borrow
        // a local mutably across `spawn_blocking`, so funnel the
        // decision through the success type instead.
        // delivery_mode: background (default) = focus-free AT-SPI / XSendEvent;
        // foreground = activate the window (EWMH), then synthesize REAL key
        // events to it via XTest — the escalation when background didn't land
        // (e.g. a GTK dialog whose widget ignores synthetic XSendEvent keys).
        let cursor_id = resolve_cursor_key(&args);
        // The AT-SPI insert and the key routes each run behind a dispatch gate
        // the caller closes on timeout, so a late worker never writes after
        // the call has returned.
        let ax_dispatch = Arc::new(crate::atspi::native::TextWriteDispatch::default());
        let key_dispatch = Arc::new(crate::atspi::native::TextWriteDispatch::default());
        let text_bytes = text.len();
        let (ax_gate, key_gate) = (ax_dispatch.clone(), key_dispatch.clone());
        let result = spawn_text_write_bounded(
            "type_text",
            text_typing_budget(&text) + paced_extra(text_len, pacing),
            &[ax_dispatch, key_dispatch],
            text_bytes,
            move || -> anyhow::Result<(&'static str, Option<crate::input::KeyboardDeliveryReport>)> {
            use crate::atspi::native::gated_route;
            // Terminals: write to the pty master (focus-free, below the toolkit).
            // Detection reads only, so only the pty write enters the gate.
            if let Some(ptn) = terminal_pty_number(pid, xid) {
                if gated_route(&key_gate, || crate::tty::inject_via_master(pid, ptn, &text))? {
                    return Ok(("key_events", None));
                }
            }
            // GUI apps: X11 only routes keystrokes to the *focused* toplevel's
            // focused widget, so background XSendEvent typing doesn't land. Fill
            // the editable field via AT-SPI instead — focus-free and toolkit-
            // agnostic. Fall back to Tk send or XSendEvent when no a11y field is exposed.
            // An insert that may have run ends here; one that changed nothing
            // lets the key routes below run.
            if crate::token_action_policy::final_insert_step(
                crate::atspi::native::insert_text_with_dispatch(pid, &text, ax_gate),
                crate::atspi::native::text_write_stop,
            )? {
                return Ok(("ax", None));
            }
            // Tk apps: use Tk's `send` command (no AT-SPI bridge, so AT-SPI above
            // returned false). This is the Tk-specific override, like CDP for Chromium.
            // A send queued before wish failed may have inserted: stop there.
            match gated_route(&key_gate, || Ok(crate::input::tk_send_text(&text)))? {
                crate::input::TkSend::Sent => return Ok(("key_events", None)),
                crate::input::TkSend::NotSent => {}
                crate::input::TkSend::MaybeSent => {
                    return Err(crate::atspi::native::key_write_uncertain(text.len()))
                }
            }
            if delivery.is_foreground() {
                gated_route(&key_gate, || {
                    crate::interaction::with_x11_foreground(
                        xid,
                        crate::input::ForegroundOptions::pointer(),
                        crate::interaction::session_policy().typing,
                        || crate::input::send_type_text_xtest_paced(&text, pacing),
                    )
                    .map(|(value, _report)| value)
                })?;
                return Ok(("key_events_fg", None));
            }
            // No a11y editable, no pty: real key events through the XI2 virtual
            // master keyboard are the last focus-free route.
            match gated_route(&key_gate, || {
                background_text_route(&cursor_id, pid, xid, &text, pacing)
            })? {
                Some(KeyRoute::Mpx(report)) => Ok((crate::input::MPX_UINPUT_PATH, Some(*report))),
                _ => Ok(("background_unavailable", None)),
            }
        })
        .await;
        let mode_label = if delivery.is_foreground() {
            "foreground"
        } else {
            "background"
        };
        let mut final_result = match result {
            // AT-SPI's boolean acknowledges the EditableText call; it is not a
            // fresh value readback. Keep the result unverifiable and apply the
            // stricter Chromium escalation where appropriate.
            Ok(Ok(("ax", _))) => type_text_ax_result(
                pid,
                text_len,
                &format!("via X11, delivery_mode={mode_label}"),
            ),
            Ok(Ok(("background_unavailable", _))) => background_keyboard_refusal(atspi_up()),
            Ok(Ok((_, Some(report)))) => type_text_mpx_result(text_len, report, secret),
            Ok(Ok((path, None))) => ToolResult::text(format!(
                "Typed {text_len} character(s) (via X11, delivery_mode={mode_label})."
            ))
            .with_structured(type_text_structured(path, text_len, false)),
            Ok(Err(e)) => text_write_stop_result("type_text", None, &e)
                .unwrap_or_else(|| input_error_result(e)),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        };
        if let Some(structured) = final_result.structured_content.as_mut() {
            cua_driver_core::snapshot_compaction::attach_sensitive_field_event(
                structured,
                sensitive_hit.as_ref(),
            );
        }
        final_result
    }
}

/// Probe the in-memory AT-SPI focus log for `pid` using strictly value-free
/// role metadata (`PasswordText`) and record into the global deduplicator.
fn probe_atspi_sensitive_focused(
    pid: u32,
    xid: u64,
) -> Option<cua_driver_core::snapshot_compaction::SensitiveHitObservation> {
    let Some((role, _)) = crate::atspi::focused_control(pid) else {
        cua_driver_core::snapshot_compaction::observe_global_sensitive_hit(None);
        return None;
    };
    let probe = cua_driver_core::snapshot_compaction::SensitiveHitProbe {
        role: Some(role.as_str()),
        subrole: None,
        is_password_flag: false,
        dom_input_type: None,
        window_id: Some(format!("0x{xid:x}")),
        element_id: Some(format!("atspi-focused-0x{xid:x}")),
    };
    cua_driver_core::snapshot_compaction::observe_global_sensitive_hit(Some(&probe))
}

/// Background text delivery through the XI2 virtual master keyboard. `None`
/// when the host has no such route (Xvfb, no `/dev/uinput`); a uinput
/// permission error propagates so the tool can attach the operator hint.
fn background_text_route(
    cursor_id: &str,
    pid: u32,
    xid: u64,
    text: &str,
    pacing: crate::input::TypePacing,
) -> anyhow::Result<Option<KeyRoute>> {
    if !crate::input::real_keyboard_input_available() {
        return Ok(None);
    }
    match crate::input::focus_guard::guarded(Some(pid), || {
        background_virtual_text(cursor_id, pid, xid, text, pacing)
    }) {
        Ok((mut report, guard)) => {
            report.focus_guard = guard;
            Ok(Some(KeyRoute::Mpx(Box::new(report))))
        }
        Err(error) if crate::input::is_uinput_unavailable(&error) => Err(error),
        Err(error) if is_popup_keyboard_grab(&error) => Err(error),
        Err(error) => {
            tracing::warn!(pid, "MPX keyboard text delivery failed: {error}");
            Err(error.context("virtual master keyboard delivery failed"))
        }
    }
}

/// `type_text` result for a delivery through the virtual master keyboard.
fn type_text_mpx_result(
    text_len: usize,
    report: crate::input::KeyboardDeliveryReport,
    secret: bool,
) -> ToolResult {
    let mut structured = type_text_structured(report.path, text_len, false);
    for (key, value) in report.to_json().as_object().into_iter().flatten() {
        structured[key] = value.clone();
    }
    if secret && !report.skipped_characters.is_empty() {
        structured["skipped_characters"] = json!(crate::atspi_text::REDACTED);
    }
    structured["delivery_mode"] = json!("background");
    let outcome = if report.skipped_characters.is_empty() {
        format!("Typed {text_len} character(s)")
    } else {
        "Partial typing result".to_owned()
    };
    let mut text = format!(
        "{outcome} as real key events {} (delivery_mode=background); \
         not verified — confirm with a screenshot.",
        report.route_phrase()
    );
    if !report.skipped_characters.is_empty() {
        let skipped: String = report.skipped_characters.iter().collect();
        text.push_str(&format!(
            " {} character(s) had no keycode in the current keymap and were skipped: {:?}.",
            report.skipped_characters.len(),
            crate::atspi_text::echoed_value(&skipped, secret)
        ));
    }
    if !report.virtual_focus_held || !report.delivery_confirmed {
        structured["effect"] = json!("suspected_noop");
        text.push_str(
            " Warning: the target lost the virtual keyboard's focus or the server did \
             not confirm the last key; the text may not have landed.",
        );
    }
    text.push_str(&report.delivery_notes());
    let result = if report.skipped_characters.is_empty() {
        ToolResult::text(text)
    } else {
        ToolResult::error(text)
    };
    result.with_structured(structured)
}

#[cfg(test)]
#[test]
fn mpx_type_text_with_skipped_characters_is_an_error() {
    let report = |skipped_characters: Vec<char>| crate::input::KeyboardDeliveryReport {
        virtual_focus_held: true,
        core_focus_unchanged: true,
        delivery_confirmed: true,
        key_events: 2,
        skipped_characters,
        focus_guard: None,
        released_stuck: Vec::new(),
        path: crate::input::MPX_UINPUT_PATH,
        grab_popup: None,
    };
    assert_eq!(
        type_text_mpx_result(2, report(Vec::new()), false).is_error,
        None
    );
    let skipped = type_text_mpx_result(2, report(vec!['約']), false);
    assert_eq!(skipped.is_error, Some(true));
    assert!(!format!("{:?}", skipped.content).contains("Typed 2 character(s)"));
    assert_eq!(
        skipped.structured_content.unwrap()["skipped_characters"],
        "約"
    );
    let secret = type_text_mpx_result(2, report(vec!['約']), true);
    assert!(!format!("{:?}", secret.content).contains('約'));
    assert_eq!(
        secret.structured_content.unwrap()["skipped_characters"],
        "[REDACTED]"
    );
}
