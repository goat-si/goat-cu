// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_contract::PressKeyInput;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use serde_json::{json, Value};
use std::sync::Arc;

use super::impl_::{
    bitmap_to_screen, focus_by_pixel, focus_cached_element_for_foreground,
    position_keyboard_cursor, resolve_onscreen_point_with_scroll, ToolState,
};
use super::impl_::{keyboard_dispatch_error, keyboard_join_error, FocusUncertain};

fn screen_to_bitmap(hwnd: u64, sx: i32, sy: i32) -> (i32, i32) {
    let (origin_x, origin_y) = bitmap_to_screen(hwnd, 0, 0);
    (sx - origin_x, sy - origin_y)
}

// ── press_key ─────────────────────────────────────────────────────────────────

pub struct PressKeyTool {
    pub(crate) state: Arc<ToolState>,
}
static PRESS_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for PressKeyTool {
    fn def(&self) -> &ToolDef {
        PRESS_DEF.get_or_init(|| ToolDef {
            name: "press_key".into(),
            // Description ported from Swift `PressKeyTool.swift` with
            // Windows-specific transport note (PostMessage WM_KEYDOWN/UP).
            description: "Press and release a single key, delivered directly to the target pid's \
                top-level window via PostMessage(WM_KEYDOWN/WM_KEYUP). The target does NOT need \
                to be frontmost — no focus steal.\n\n\
                Optional `window_id` selects a specific HWND when the pid owns more than one; \
                without it the first visible top-level window for the pid is used.\n\n\
                Key vocabulary: return, tab, escape, up/down/left/right, space, delete, home, \
                end, pageup, pagedown, f1-f12, plus any letter or digit. Optional `modifiers` \
                array takes ctrl/shift/alt/win. For true combinations (ctrl+c), `hotkey` is a \
                cleaner surface.\n\n\
                `element_token` focuses the cached UIA element before sending the key; the \
                top-level window remains backgrounded when delivery_mode is background.".into(),
            input_schema: json!({
                "type":"object","required":["key"],"properties":{
                    "session": cua_driver_core::tool_schema::session_schema(),
                    "scope":{"type":"string","enum":["window","desktop"],"description":"Use desktop with no pid/window_id to send the key to the current foreground application."},
                    "pid":{"type":"integer","description":"Target process ID."},
                    "key":{"type":"string","description":"Key name (return, tab, escape, up, down, left, right, space, delete, home, end, pageup, pagedown, f1-f12, letter, digit)."},
                    "modifiers":{"type":"array","items":{"type":"string"},"description":"Optional modifier names held while the key is pressed (ctrl/shift/alt/win)."},
                    "element_token": cua_driver_core::tool_schema::element_token_schema(),
                    "x":{"type":"number","description":"Window-local screenshot-pixel X — the element px action form: pixel-click there to focus, then send the key. Use when the key must go to a Chromium/Electron surface the UIA path can't focus. Pass with y, no element_token."},
                    "y":{"type":"number","description":"Window-local screenshot-pixel Y (see x)."},
                    "window_id":{"type":"integer","description":"HWND for the target window. Omit when element_token is supplied; otherwise auto-resolves the pid's first visible window."},
                    "delivery_mode": crate::input::delivery::delivery_mode_schema()
                },"additionalProperties":false
            }),
            read_only: false, destructive: true, idempotent: false, open_world: true,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use crate::input::delivery::{DeliveryMode, EventKind};
        use cua_driver_core::tool_args::ArgsExt;
        if args.get("scope").and_then(Value::as_str) == Some("desktop")
            && args.get("pid").is_none()
            && args.get("window_id").is_none()
        {
            let input = match parse_typed_projection::<PressKeyInput>("press_key", &args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            let key = input.key;
            let mods = input.modifiers.unwrap_or_default();
            let hwnd = match crate::input::mouse::foreground_window() {
                Ok(hwnd) => hwnd,
                Err(error) => return ToolResult::error(error.to_string()),
            };
            // Check the current foreground before the cursor moves, then
            // follow the user's foreground after the cursor wait and check
            // that window again below.
            if let Err(refusal) = crate::input_preflight::check(
                &args,
                hwnd,
                &crate::save_panel::DialogInput::Key {
                    key: &key,
                    modifiers: &mods,
                },
            ) {
                return refusal;
            }
            let hwnd = match crate::desktop_target::after_cursor(
                position_keyboard_cursor(&self.state, &args, hwnd, None),
                crate::input::mouse::foreground_window,
            )
            .await
            {
                Ok(hwnd) => hwnd,
                Err(error) => return ToolResult::error(error.to_string()),
            };
            let key_display = key.clone();
            if let Err(refusal) = crate::input_preflight::check(
                &args,
                hwnd,
                &crate::save_panel::DialogInput::Key {
                    key: &key,
                    modifiers: &mods,
                },
            ) {
                return refusal;
            }
            let fallback_key = key.clone();
            if let Some(result) = crate::input::swallow_probe::message_fallback(
                hwnd,
                !mods.is_empty(),
                || Ok(()),
                move |target| crate::input::post_key(target, &fallback_key, &[]),
            )
            .await
            {
                return result;
            }
            let worker = tokio::task::spawn_blocking(move || {
                crate::input::escape_abort::capture(|| {
                    let modifiers: Vec<&str> = mods.iter().map(String::as_str).collect();
                    crate::input::send_key_synthesized(hwnd, &key, &modifiers)
                })
            })
            .await;
            let (worker, unavailable) = match worker {
                Ok((result, unavailable)) => (Ok(result), unavailable),
                Err(error) => (Err(error), false),
            };
            return crate::input::escape_abort::annotate(
                match worker {
                    Ok(Ok(())) => ToolResult::text(format!(
                        "Sent {key_display} to the foreground application (scope:desktop)."
                    ))
                    .with_structured(json!({
                        "scope": "desktop", "path": "SendInput", "key": key_display,
                        "effect": "unverifiable"
                    })),
                    Ok(Err(error)) if crate::input::keyboard::is_foreground_envelope(&error) => {
                        crate::input::keyboard::foreground_input_error(error)
                    }
                    Ok(Err(error)) => keyboard_dispatch_error(error),
                    Err(error) => ToolResult::error(format!("desktop key task failed: {error}")),
                },
                unavailable,
            );
        }
        let key = match args.require_str("key") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let mods: Vec<String> = args.str_array("modifiers");
        let raw_pid = match args.require_i64("pid") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let pid = raw_pid as u32;
        let resolved =
            match crate::process_instance::resolve_live(&self.state.snapshots, pid as i32, &args)
                .await
            {
                Ok(r) => r,
                Err(e) => return e,
            };
        let (elem_idx, hwnd_opt, admitted) = resolved.into_parts(args.opt_u64("window_id"));
        let delivery = DeliveryMode::from_args(&args);
        // Swift requires window_id when element_index is supplied — ports the
        // same validation.

        let hwnd = match hwnd_opt {
            Some(h) => h,
            None => {
                let windows = tokio::task::spawn_blocking({
                    let admitted = admitted.clone();
                    move || {
                        let _admission = &admitted;
                        crate::win32::list_windows(Some(pid))
                    }
                })
                .await
                .unwrap_or_default();
                match windows.first() {
                    Some(w) => w.hwnd,
                    None => {
                        return ToolResult::error(format!(
                            "No windows found for pid {pid}. Provide window_id."
                        ))
                    }
                }
            }
        };

        // Before any focus click or key: the target must be reachable and not
        // a security prompt, and a file dialog's destination must be allowed.
        let px_point = match (
            args.get("x").and_then(|v| v.as_f64()),
            args.get("y").and_then(|v| v.as_f64()),
        ) {
            (Some(cx), Some(cy)) => Some((cx, cy)),
            _ => None,
        };
        if px_point.is_some() && elem_idx.is_some() {
            return ToolResult::error(
                "Pass either element_token (ax) or x,y (px) to press_key, not both.",
            );
        }
        if px_point.is_some() {
            // The focus click's final point is computed later; without it the
            // dialog guard treats the click as one that may commit.
            if let Err(refusal) = crate::input_preflight::check(
                &args,
                hwnd,
                &crate::save_panel::DialogInput::Click {
                    screen_point: None,
                    double: false,
                },
            ) {
                return refusal;
            }
        }
        if let Err(refusal) = crate::input_preflight::check(
            &args,
            hwnd,
            &crate::save_panel::DialogInput::Key {
                key: &key,
                modifiers: &mods,
            },
        ) {
            return refusal;
        }

        if delivery.is_background() && px_point.is_some() {
            let kind = if mods.is_empty() {
                EventKind::Keystroke
            } else {
                EventKind::KeyCombo
            };
            if let Some(result) = crate::input::observed_drops::observed_drop_refusal(hwnd, kind) {
                return result;
            }
        }

        // px form: pixel-click to focus, then the key goes to the focused element.
        // Reuses click's translation + delivery_mode; after it, deliver via the
        // plain background post path (the focus-click already handled fronting if
        // foreground), so skip the background_unavailable check + foreground swap
        // below. Mirrors macOS press_key.
        let px_focus = match px_point {
            Some((cx, cy)) => {
                if delivery.is_foreground() && !mods.is_empty() {
                    if let Some(result) = crate::input::swallow_probe::refusal_if_swallowed(
                        crate::input::swallow_probe::Action::Chord,
                    )
                    .await
                    {
                        return result;
                    }
                }
                let from_zoom = args
                    .get("from_zoom")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if let Err(e) = focus_by_pixel(
                    &self.state,
                    pid,
                    hwnd_opt,
                    cx,
                    cy,
                    delivery.is_foreground(),
                    args.opt_str("session"),
                    args.opt_str("_session_id"),
                    from_zoom,
                    false,
                )
                .await
                {
                    return e;
                }
                true
            }
            None => false,
        };

        // Classify known background drops before touching UIA focus. Focusing
        // first made an honest Chromium refusal transiently activate the target.
        let event_kind = if mods.is_empty() {
            EventKind::Keystroke
        } else {
            EventKind::KeyCombo
        };
        if delivery.is_background() {
            if let Some(result) =
                crate::input::observed_drops::observed_drop_refusal(hwnd, event_kind)
            {
                return result;
            }
        }
        if delivery.is_background()
            && crate::input::delivery::would_be_silently_dropped(hwnd, event_kind)
        {
            return crate::input::delivery::background_unavailable_error(hwnd, event_kind);
        }

        // The px form's focus click already moved the cursor. Otherwise place
        // a named session's cursor so a keyboard-first session stays visible.
        if !px_focus {
            let element_center = admitted
                .as_ref()
                .map(|element| (element.center.0 as f64, element.center.1 as f64));
            position_keyboard_cursor(&self.state, &args, hwnd, element_center).await;
        }

        // W1: an element-addressed key needs the control's actual focus
        // target, not merely its owning top-level HWND. Embedded WebView hosts
        // can activate their frame from UIA SetFocus even under
        // WS_EX_NOACTIVATE. Their proven-safe pixel route establishes renderer
        // focus with a posted click, so reuse that route at the AX element's
        // cached center.
        let background_webview_focus = elem_idx.is_some()
            && delivery.is_background()
            && crate::input::has_chromium_descendant(hwnd);
        let mut noact = if elem_idx.is_some() && delivery.is_background() {
            match crate::input::NoActivateGuard::arm(windows::Win32::Foundation::HWND(
                hwnd as *mut _,
            )) {
                Ok(guard) => Some(guard),
                Err(error) => return ToolResult::error(error.to_string()),
            }
        } else {
            None
        };
        if let Some(idx) = elem_idx.filter(|_| background_webview_focus) {
            let Some((cx, cy)) = admitted.as_ref().map(|element| element.center) else {
                return ToolResult::error(format!(
                    "Element {idx} not in cache for hwnd={hwnd}. Call get_window_state first."
                ));
            };
            let (cx, cy) = match resolve_onscreen_point_with_scroll(
                &admitted,
                hwnd,
                idx,
                cx,
                cy,
                "focusing for key delivery",
            ) {
                Ok(point) => point,
                Err(result) => return crate::uia_mutation::after_prologue(result),
            };
            let (px, py) = screen_to_bitmap(hwnd, cx, cy);
            // Release the outer guard before the shared pixel helper. ClickTool
            // owns a guard around the click itself, then releases it before its
            // renderer settle period. This is the exact route already proven by
            // the PX background cell, including targeted injection fallback.
            drop(noact.take());
            if let Err(error) = focus_by_pixel(
                &self.state,
                pid,
                Some(hwnd),
                px as f64,
                py as f64,
                false,
                args.opt_str("session"),
                args.opt_str("_session_id"),
                false,
                true,
            )
            .await
            {
                return error;
            }
        } else if elem_idx.is_some() && delivery != DeliveryMode::Foreground {
            let focused = tokio::task::spawn_blocking({
                let admitted = admitted.clone();
                move || {
                    let _admission = &admitted;
                    // None: no admitted element; Some(None): not a UIA element.
                    // Both are known before anything is sent.
                    crate::uia::fg_bypass::run_with_uwp_bypass(hwnd as isize, || {
                        admitted.as_ref().map(|element| element.focus_hresult())
                    })
                }
            })
            .await;
            match focused {
                Ok(Some(Some(0))) => {
                    if delivery.is_background() {
                        let _ = crate::input::wait_for_focused_descendant(
                            hwnd,
                            std::time::Duration::from_millis(500),
                        );
                    }
                }
                Ok(Some(Some(hr))) => {
                    return crate::uia_mutation::foreground_focus_uncertain_result(format!(
                        "UIA SetFocus returned HRESULT 0x{:08X}; focus may have changed; no key was sent",
                        hr as u32
                    ))
                }
                Ok(Some(None)) => {
                    return ToolResult::error("element is an MSAA element, not a UIA element")
                }
                Ok(None) => return ToolResult::error("missing admitted element"),
                Err(e) => {
                    return crate::uia_mutation::foreground_focus_uncertain_result(format!(
                        "UIA focus task failed: {e}; focus may have changed; no key was sent"
                    ))
                }
            }
        }
        let key_display = key.clone();
        // Foreground: send_key_synthesized takes the SetForegroundWindow path.
        // Skipped when px-focus already fronted/clicked the target — the key then
        // goes via the plain background post path below.
        if !px_focus && delivery == DeliveryMode::Foreground {
            if let Err(refusal) = crate::input::delivery::gate_foreground_physical_idle(
                hwnd,
                crate::input::delivery::EventKind::Keystroke,
            ) {
                return refusal;
            }
            let focus_target = elem_idx.map(|idx| {
                let point = admitted.as_ref().map(|element| element.center);
                (idx, point)
            });
            let fallback_key = key.clone();
            let fallback_admitted = admitted.clone();
            if let Some(result) = crate::input::swallow_probe::message_fallback(
                hwnd,
                !mods.is_empty(),
                move || {
                    if let Some((idx, _)) = focus_target {
                        focus_cached_element_for_foreground(&fallback_admitted, hwnd, idx, None)?;
                    }
                    Ok(())
                },
                move |target| crate::input::post_key(target, &fallback_key, &[]),
            )
            .await
            {
                return result;
            }
            let send_result = tokio::task::spawn_blocking({
                let admitted = admitted.clone();
                move || {
                    let _admission = &admitted;
                    let m: Vec<&str> = mods.iter().map(String::as_str).collect();
                    crate::input::escape_abort::capture(|| {
                        crate::input::send_key_synthesized_after_focus(hwnd, &key, &m, || {
                            if let Some((idx, point)) = focus_target {
                                focus_cached_element_for_foreground(&admitted, hwnd, idx, point)?;
                            }
                            Ok(())
                        })
                    })
                }
            })
            .await;
            let (send_result, unavailable) = match send_result {
                Ok((result, unavailable)) => (Ok(result), unavailable),
                Err(error) => (Err(error), false),
            };
            return crate::input::escape_abort::annotate(match send_result {
                Ok(Ok(())) => ToolResult::text(format!(
                    "✅ Sent {key_display} via SendInput on pid {raw_pid} (delivery_mode:foreground)."
                )),
                Ok(Err(e)) if e.downcast_ref::<FocusUncertain>().is_some() => crate::uia_mutation::foreground_focus_uncertain_result(e.to_string()),
                Ok(Err(e)) if crate::input::keyboard::is_foreground_envelope(&e) => crate::input::keyboard::foreground_input_error(e),
                Ok(Err(e)) => keyboard_dispatch_error(e),
                Err(e)     => keyboard_join_error(e),
            }, unavailable);
        }
        if px_focus && delivery == DeliveryMode::Foreground {
            let fallback_key = key.clone();
            if let Some(result) = crate::input::swallow_probe::message_fallback(
                hwnd,
                !mods.is_empty(),
                || Ok(()),
                move |target| crate::input::post_key(target, &fallback_key, &[]),
            )
            .await
            {
                return result;
            }
        }
        let result = tokio::task::spawn_blocking({
            let admitted = admitted.clone();
            move || {
                let _admission = &admitted;
                let m: Vec<&str> = mods.iter().map(String::as_str).collect();
                crate::input::post_key(hwnd, &key, &m)
            }
        })
        .await;
        match result {
            Ok(Ok(())) => ToolResult::text(format!(
                "📨 Sent {key_display} to pid {raw_pid} via PostMessage (not verified). \
                 If it didn't land, retry with delivery_mode:\"foreground\"."
            ))
            .with_structured(serde_json::json!({
                "path": "key_events",
                "key": key_display,
                "verified": false,
                "verify": "unreadable",
                "effect": "unverifiable",
                "escalation": {
                    "recommended": "foreground",
                    "reason": "background key delivery could not be confirmed — re-call \
                               with delivery_mode:\"foreground\" if a screenshot shows the key didn't land."
                },
            })),
            Ok(Err(e)) => keyboard_dispatch_error(e),
            Err(e) => keyboard_join_error(e),
        }
    }
}
