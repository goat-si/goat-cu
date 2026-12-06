// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! MCP tool implementations for macOS.

use crate::goat::action_latency as latency;

#[allow(dead_code)]
mod actionability;
mod bring_to_front;
mod calc_cell;
mod capture_binding;
mod click;
mod clipboard;
mod double_click;
mod drag;
mod element_pointer;
mod element_simulate;
mod get_window_state;
#[cfg(test)]
pub(crate) use get_window_state::build_elements_array_with_token as test_build_elements_array;
#[cfg(test)]
pub(crate) use get_window_state::build_observation_elements_array as test_build_observation_array;
#[cfg(test)]
pub(crate) use get_window_state::element_entry as test_element_entry;
mod hotkey;
mod invoke_menu;
mod key_delivery_guard;
mod kill_app;
mod launch_app;
#[cfg(test)]
mod lease_wiring_tests;
mod list_apps;
mod list_windows;
mod menu_bar_extras;
mod menu_equivalent;
pub(crate) mod not_editable;
pub(crate) mod press_key;
mod right_click;
mod scroll;
mod select_text;
#[cfg(test)]
pub(crate) use select_text::selection_exposure_allowed as selection_exposure_for_test;
mod set_value;
mod set_value_autosubmit;
mod set_window_frame;
mod sheet_close;
mod type_text;
mod type_text_hold;
// `screenshot` / `screenshot_compat` modules removed in PR #1692 —
// `get_window_state` capture_mode:"vision" is the canonical screenshot
// path. The capture functions they wrapped (ScreenCaptureKit, CGWindow,
// etc.) live elsewhere under CuaDriverCore::Capture and are reached
// through GetWindowStateTool.
mod check_permissions;
mod cursor_tools;
mod desktop_pointer_guard;
mod get_accessibility_tree;
mod get_config;
mod get_cursor_position;
mod get_desktop_state;
pub(crate) mod get_screen_size;
pub(crate) mod health_report;
mod move_cursor;
mod page;
mod pixel_focus;
pub(crate) mod pixel_restore;
mod pixel_route;
pub(crate) mod px_frame;
pub use px_frame::verify_retina_roundtrip;
mod set_config;
mod stray_popup;
pub(crate) mod window_points;
mod zoom;

use cua_driver_core::{
    protocol::ToolResult,
    tool::{ProtectedResourceOwnership, Tool, ToolDef, ToolRegistry},
    window_target::{PidOnlyWindowTargetGuard, WindowTargetCandidate, WindowTargetCandidates},
};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

use crate::{ax::snapshot::Snapshots, cursor::state::CursorRegistry};

/// An error raised before this tool dispatched any input or AX mutation.
/// Keep post-dispatch failures on their existing outcome path: they may have acted.
pub(super) fn pre_dispatch_refusal(
    code: &str,
    message: impl Into<String>,
) -> cua_driver_core::protocol::ToolResult {
    cua_driver_core::protocol::ToolResult::error(message).with_structured(serde_json::json!({
        "code": code,
        "effect": "refused",
        "dispatched": false,
    }))
}

pub(super) fn invalid_arguments(
    message: impl Into<String>,
) -> cua_driver_core::protocol::ToolResult {
    pre_dispatch_refusal("invalid_arguments", message)
}

/// The coded refusal for an [`ActionNotDelivered`] error, if `error` is one.
/// It is typed `NOT_DELIVERED` as well, which is what
/// `ToolResult::proves_no_input` reads, so a `run_steps` step that sent
/// nothing is not counted as possibly delivered.
///
/// [`ActionNotDelivered`]: crate::input::ax_actions::ActionNotDelivered
pub(super) fn not_delivered_refusal(
    error: &anyhow::Error,
) -> Option<cua_driver_core::protocol::ToolResult> {
    let not_delivered = error.downcast_ref::<crate::input::ax_actions::ActionNotDelivered>()?;
    Some(
        pre_dispatch_refusal(not_delivered.code, not_delivered.message.clone())
            .with_disposition(cua_driver_contract::ErrorDisposition::NOT_DELIVERED),
    )
}

fn native_window_id(
    window_id: Option<u64>,
) -> Result<Option<u32>, cua_driver_core::protocol::ToolResult> {
    window_id
        .map(u32::try_from)
        .transpose()
        .map_err(|_| invalid_arguments("window_id is out of range for macOS."))
}

#[cfg(test)]
mod snapshot_window_id_tests {
    #[test]
    fn pre_dispatch_refusals_have_an_explicit_no_send_outcome() {
        let result = super::invalid_arguments("bad arguments");
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "invalid_arguments");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
    }

    /// A proven non-delivery is typed NOT_DELIVERED, so a batch step that sent
    /// nothing is not counted as possibly delivered (wp3c delta review).
    #[test]
    fn an_action_that_was_not_delivered_is_typed_not_delivered() {
        let error = anyhow::Error::new(crate::input::ax_actions::ActionNotDelivered {
            code: "action_unavailable",
            message: "the AX API is disabled".into(),
        });
        let refusal = super::not_delivered_refusal(&error).expect("coded refusal");
        assert_eq!(
            refusal.disposition,
            Some(cua_driver_contract::ErrorDisposition::NOT_DELIVERED)
        );
        let structured = refusal.structured_content.expect("structured refusal");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
    }

    #[test]
    fn native_window_conversion_never_discards_high_bits() {
        assert_eq!(super::native_window_id(None).unwrap(), None);
        assert_eq!(
            super::native_window_id(Some(u32::MAX as u64)).unwrap(),
            Some(u32::MAX)
        );
        assert!(super::native_window_id(Some((1_u64 << 32) | 7)).is_err());
    }
}

fn pid_window_target_candidates(pid: i64) -> Vec<WindowTargetCandidate> {
    let Ok(pid) = i32::try_from(pid) else {
        return Vec::new();
    };
    let enumeration = crate::windows::all_windows_with_space_snapshot();
    let mut windows = enumeration.windows;
    windows.retain(|window| window.pid == pid);
    crate::windows::retain_ax_reachable(&mut windows, enumeration.current_space_id);
    window_target_candidates_for_pid(windows, pid)
}

/// Smallest edge, in points, of a window a pid-only action may mean. Below it
/// the window is a 0x0 or 1x1 helper surface, never a document or dialog.
const MIN_TARGET_EDGE_PT: f64 = 2.0;

/// Whether `window` is a window a pid-only action could mean: on screen and
/// of real size. LibreOffice's off-screen `VCL ImplGetDefaultWindow`, its
/// untitled off-screen helpers, and Chrome's closed omnibox popup are layer-0
/// windows WindowServer lists but no user can see, type into, or click.
fn is_visible_target(window: &crate::windows::WindowInfo) -> bool {
    window.is_on_screen
        && window.bounds.width >= MIN_TARGET_EDGE_PT
        && window.bounds.height >= MIN_TARGET_EDGE_PT
}

fn window_target_candidates_for_pid(
    windows: impl IntoIterator<Item = crate::windows::WindowInfo>,
    pid: i32,
) -> Vec<WindowTargetCandidate> {
    let mut windows: Vec<_> = windows
        .into_iter()
        .filter(|window| window.pid == pid)
        .collect();
    // Only visible windows compete. When none is visible (the app is hidden,
    // its only window is minimized or on another Space) keep them all, so a
    // single real window still resolves and several still refuse.
    if windows.iter().any(is_visible_target) {
        windows.retain(is_visible_target);
    }
    windows
        .into_iter()
        .map(|window| WindowTargetCandidate {
            window_id: u64::from(window.window_id),
            transient_for: None,
            title: window.title,
            app_name: Some(window.app_name),
            is_on_screen: window.is_on_screen,
        })
        .collect()
}

#[cfg(test)]
mod pid_window_target_tests {
    use super::*;
    use cua_driver_core::window_target::{resolve_pid_window_target, PidWindowTargetResolution};

    fn window(window_id: u32, pid: i32) -> crate::windows::WindowInfo {
        crate::windows::WindowInfo {
            window_id,
            pid,
            app_name: "Editor".into(),
            title: format!("Document {window_id}"),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 640.0,
                height: 480.0,
            },
            layer: 0,
            z_index: Some(1),
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
        }
    }

    #[test]
    fn same_pid_sibling_windows_are_ambiguous() {
        let candidates =
            window_target_candidates_for_pid([window(7, 42), window(8, 42), window(9, 99)], 42);
        assert!(matches!(
            resolve_pid_window_target(candidates),
            PidWindowTargetResolution::Ambiguous(windows)
                if windows.iter().map(|window| window.window_id).collect::<Vec<_>>() == [7, 8]
        ));
    }

    fn off_screen(
        mut window: crate::windows::WindowInfo,
        title: &str,
    ) -> crate::windows::WindowInfo {
        window.is_on_screen = false;
        window.title = title.into();
        window
    }

    #[test]
    fn off_screen_helpers_do_not_make_a_document_ambiguous() {
        // LibreOffice: the document plus `VCL ImplGetDefaultWindow` and an
        // untitled helper, both off screen (bench CDB-G03, CDB-S02).
        let candidates = window_target_candidates_for_pid(
            [
                window(1680, 42),
                off_screen(window(1679, 42), "VCL ImplGetDefaultWindow"),
                off_screen(window(1678, 42), ""),
            ],
            42,
        );
        assert!(matches!(
            resolve_pid_window_target(candidates),
            PidWindowTargetResolution::Resolved(window) if window.window_id == 1680
        ));
    }

    #[test]
    fn zero_size_windows_do_not_compete() {
        let mut helper = window(9, 42);
        helper.bounds.width = 0.0;
        helper.bounds.height = 0.0;
        let candidates = window_target_candidates_for_pid([window(7, 42), helper], 42);
        assert!(matches!(
            resolve_pid_window_target(candidates),
            PidWindowTargetResolution::Resolved(window) if window.window_id == 7
        ));
    }

    #[test]
    fn two_visible_documents_stay_ambiguous_despite_helpers() {
        let candidates = window_target_candidates_for_pid(
            [
                window(7, 42),
                window(8, 42),
                off_screen(window(9, 42), "VCL ImplGetDefaultWindow"),
            ],
            42,
        );
        assert!(matches!(
            resolve_pid_window_target(candidates),
            PidWindowTargetResolution::Ambiguous(windows)
                if windows.iter().map(|window| window.window_id).collect::<Vec<_>>() == [7, 8]
        ));
    }

    #[test]
    fn an_app_with_no_visible_window_keeps_its_windows() {
        // A hidden app or a minimized single window still resolves.
        let candidates = window_target_candidates_for_pid([off_screen(window(7, 42), "Doc")], 42);
        assert!(matches!(
            resolve_pid_window_target(candidates),
            PidWindowTargetResolution::Resolved(window) if window.window_id == 7
        ));
    }
}

/// The window a pid-only keyboard action means when several visible windows
/// remain: the app's key window (`AXFocusedWindow`), which is where AppKit
/// sends process-scoped key events anyway. `None` leaves the call refused.
fn pid_focused_window(pid: i64) -> Option<u64> {
    let pid = i32::try_from(pid).ok()?;
    crate::ax::bindings::focused_window_ids_of_pid(pid).map(|window| u64::from(window.root))
}

fn pid_window_guarded<T: Tool + 'static>(
    tool: T,
    candidates: &WindowTargetCandidates,
) -> Box<dyn Tool> {
    Box::new(PidOnlyWindowTargetGuard::new(
        Box::new(stray_popup::StrayPopupSweep::new(Box::new(tool))),
        candidates.clone(),
    ))
}

/// [`pid_window_guarded`] for keyboard tools: when several visible windows
/// remain, a pid-only key goes to the app's key window, as AppKit would route
/// it, and the result names that window. Without a key window it still refuses.
fn pid_keyboard_guarded<T: Tool + 'static>(
    tool: T,
    candidates: &WindowTargetCandidates,
) -> Box<dyn Tool> {
    Box::new(
        PidOnlyWindowTargetGuard::new(
            Box::new(stray_popup::StrayPopupSweep::new(Box::new(tool))),
            candidates.clone(),
        )
        .with_fallback_resolver(Arc::new(pid_focused_window)),
    )
}

/// Runs a tool's pure argument check before `inner` (a window guard), so a
/// malformed call is refused for its arguments before any window lookup.
struct ArgumentsFirst {
    inner: Box<dyn Tool>,
    refuse: fn(&Value) -> Option<ToolResult>,
}

#[async_trait::async_trait]
impl Tool for ArgumentsFirst {
    fn def(&self) -> &ToolDef {
        self.inner.def()
    }

    fn has_independent_input_lane(&self, args: &Value) -> bool {
        self.inner.has_independent_input_lane(args)
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> ProtectedResourceOwnership {
        self.inner
            .protected_resource_ownership(adapter_id, args)
            .await
    }

    async fn protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, cua_driver_core::tool::ProtectedResourceScopeError> {
        self.inner.protected_resource_scope(adapter_id, args).await
    }

    async fn validate_protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
        approved_scope: &Value,
    ) -> Result<(), cua_driver_core::tool::ProtectedResourceScopeError> {
        self.inner
            .validate_protected_resource_scope(adapter_id, args, approved_scope)
            .await
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        // A desktop-scope call without a pid has its own key handling and
        // no window lookup to precede.
        let desktop_without_pid = args.get("scope").and_then(Value::as_str) == Some("desktop")
            && args.get("pid").is_none_or(Value::is_null);
        if !desktop_without_pid {
            if let Some(refusal) = (self.refuse)(&args) {
                return refusal;
            }
        }
        self.inner.invoke(args).await
    }
}

/// [`pid_keyboard_guarded`] behind the tool's own argument check.
fn keyboard_tool<T: Tool + 'static>(
    tool: T,
    candidates: &WindowTargetCandidates,
    refuse: fn(&Value) -> Option<ToolResult>,
) -> Box<dyn Tool> {
    Box::new(ArgumentsFirst {
        inner: pid_keyboard_guarded(tool, candidates),
        refuse,
    })
}

pub use check_permissions::{
    request_from_launchservices_host as request_permissions_from_launchservices_host,
    PERMISSIONS_HOST_REQUEST_ARG,
};

#[cfg(test)]
pub(crate) use check_permissions::consent_evidence_store_for_identity;
pub use cua_driver_core::snapshot_store::ZoomContext;
pub(crate) use health_report::current_bundle_identifier as main_bundle_identifier;
pub(crate) use health_report::sw_vers_product_version as macos_product_version;

/// The shared per-call delivery mode; see [`cua_driver_core::delivery`].
///
/// On macOS, `Foreground` briefly fronts the target window, acts, then
/// restores the prior frontmost (see
/// [`crate::input::skylight::with_foreground_assist`]). It is the only way
/// `click` reaches a foreground rung and is orthogonal to addressing
/// (`element_index` vs `x/y`, which selects AX vs pixel).
pub use cua_driver_core::delivery::DeliveryMode;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
}

/// Query `kCGEventSourceStateHIDSystemState` across physical mouse, keyboard,
/// modifier, and scroll-wheel event types and return the minimum elapsed time
/// in milliseconds since the user last touched physical hardware.
pub(crate) fn physical_input_idle_ms() -> Option<u64> {
    const HID_SYSTEM_STATE: i32 = 1;
    const PHYSICAL_EVENT_TYPES: [u32; 11] = [
        1,  // kCGEventLeftMouseDown
        2,  // kCGEventLeftMouseUp
        3,  // kCGEventRightMouseDown
        4,  // kCGEventRightMouseUp
        5,  // kCGEventMouseMoved
        6,  // kCGEventLeftMouseDragged
        7,  // kCGEventRightMouseDragged
        10, // kCGEventKeyDown
        11, // kCGEventKeyUp
        12, // kCGEventFlagsChanged
        22, // kCGEventScrollWheel
    ];
    PHYSICAL_EVENT_TYPES
        .into_iter()
        .filter_map(|kind| {
            let secs = unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, kind) };
            (secs.is_finite() && secs >= 0.0).then_some((secs * 1_000.0) as u64)
        })
        .min()
}

/// Milliseconds since the last physical mouse-button press (left, right or
/// other), or `None` when unreadable. A context menu opens only from a
/// press, so typing or moving the mouse elsewhere cannot open one.
pub(crate) fn physical_mouse_down_idle_ms() -> Option<u64> {
    idle_ms_of(&[
        1,  // kCGEventLeftMouseDown (control-click)
        3,  // kCGEventRightMouseDown
        25, // kCGEventOtherMouseDown
    ])
}

/// Milliseconds since the last physical key press, or `None` when unreadable.
pub(crate) fn physical_key_down_idle_ms() -> Option<u64> {
    idle_ms_of(&[10]) // kCGEventKeyDown
}

/// Milliseconds since the last physical keyboard event (key down/up/modifier).
pub(crate) fn physical_keyboard_idle_ms() -> Option<u64> {
    min_readable_idle_ms(&[
        10, // kCGEventKeyDown
        11, // kCGEventKeyUp
        12, // kCGEventFlagsChanged
    ])
}

/// Milliseconds since the last physical pointer/scroll event.
pub(crate) fn physical_pointer_idle_ms() -> Option<u64> {
    min_readable_idle_ms(&[
        1,  // kCGEventLeftMouseDown
        2,  // kCGEventLeftMouseUp
        3,  // kCGEventRightMouseDown
        4,  // kCGEventRightMouseUp
        5,  // kCGEventMouseMoved
        6,  // kCGEventLeftMouseDragged
        7,  // kCGEventRightMouseDragged
        22, // kCGEventScrollWheel
    ])
}

fn min_readable_idle_ms(kinds: &[u32]) -> Option<u64> {
    const HID_SYSTEM_STATE: i32 = 1;
    kinds
        .iter()
        .filter_map(|&kind| {
            let secs = unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, kind) };
            (secs.is_finite() && secs >= 0.0).then_some((secs * 1_000.0) as u64)
        })
        .min()
}

fn cursor_inside_window(window_id: u32) -> Option<bool> {
    use core_graphics::{
        event::CGEvent,
        event_source::{CGEventSource, CGEventSourceStateID},
    };
    let bounds = crate::windows::window_bounds_by_id(window_id)?;
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState).ok()?;
    let event = CGEvent::new(source).ok()?;
    let loc = event.location();
    Some(
        loc.x >= bounds.x
            && loc.x < bounds.x + bounds.width
            && loc.y >= bounds.y
            && loc.y < bounds.y + bounds.height,
    )
}

/// The shortest time since any of `kinds` arrived from hardware, `None`
/// when any of them is unreadable.
fn idle_ms_of(kinds: &[u32]) -> Option<u64> {
    const HID_SYSTEM_STATE: i32 = 1;
    let mut idle = None;
    for &kind in kinds {
        let secs = unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, kind) };
        if !(secs.is_finite() && secs >= 0.0) {
            return None;
        }
        let ms = (secs * 1_000.0) as u64;
        idle = Some(idle.map_or(ms, |current: u64| current.min(ms)));
    }
    idle
}

/// Pure preflight evaluation for a macOS foreground delivery request.
pub(crate) fn gate_foreground_physical_idle_with_sample(
    pid: i32,
    window_id: Option<u32>,
    observed_idle_ms: Option<u64>,
    threshold_ms: u64,
) -> Result<(), cua_driver_core::protocol::ToolResult> {
    use cua_driver_core::delivery::{
        evaluate_physical_input_idle, foreground_user_active_result, PhysicalInputIdleGate,
    };
    match evaluate_physical_input_idle(observed_idle_ms, threshold_ms) {
        PhysicalInputIdleGate::Idle { .. } => Ok(()),
        PhysicalInputIdleGate::UserActive {
            idle_ms,
            threshold_ms,
        } => {
            let mut fields = serde_json::json!({
                "pid": pid,
                "window_id": window_id,
            });
            // The person's input is what refused this foreground action, so
            // the run pauses for them. Background gates never carry this.
            if let Some(pause) = crate::focus_arbiter::human_yield(
                crate::focus_arbiter::RunDelivery::Foreground,
                Some(idle_ms),
                threshold_ms,
            ) {
                fields["human_yield"] = serde_json::json!({
                    "paused": true,
                    "notice": pause.notice(),
                    "idle_ms": pause.idle_ms,
                });
            }
            Err(foreground_user_active_result(idle_ms, threshold_ms, fields))
        }
    }
}

/// Refuse `delivery_mode:"foreground"` when the user has generated physical
/// hardware input within `CUA_DRIVER_FOREGROUND_IDLE_MS` (default 1000 ms).
pub(crate) fn gate_foreground_physical_idle(
    pid: i32,
    window_id: Option<u32>,
) -> Result<(), cua_driver_core::protocol::ToolResult> {
    gate_foreground_physical_idle_with_sample(
        pid,
        window_id,
        physical_input_idle_ms(),
        cua_driver_core::delivery::foreground_idle_threshold_ms(),
    )
}

/// Whether the person is working in the app an action targets: its app is
/// frontmost and their last physical input is within `threshold_ms`. Pure, so
/// the rule is tested without a desktop. `Some(idle_ms)` means refuse.
#[cfg(test)]
pub(crate) fn user_takeover_idle(
    target_is_front: Option<bool>,
    observed_idle_ms: Option<u64>,
    threshold_ms: u64,
) -> Option<u64> {
    if threshold_ms == 0 || target_is_front != Some(true) {
        return None;
    }
    observed_idle_ms.filter(|idle| *idle < threshold_ms)
}

/// Inputs for window-level background collaboration gating (`DF-405`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WindowCollaborationSample {
    pub(crate) scope: crate::input::skylight::FrontWindowScope,
    pub(crate) keyboard_idle_ms: Option<u64>,
    pub(crate) pointer_idle_ms: Option<u64>,
    pub(crate) pointer_in_target_window: Option<bool>,
    pub(crate) threshold_ms: u64,
}

/// Decision of the window-level collaboration gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowCollaborationDecision {
    /// Background AX action may proceed without yielding.
    Continue,
    /// User is actively interacting with the same target window/focused control;
    /// yield without dispatching the mutation.
    Yield {
        idle_ms: u64,
        window_scope: &'static str,
    },
}

/// Pure window-level collaboration evaluator (`DF-405`):
/// - Another app frontmost or unknown state → `Continue`.
/// - Same app, different focused window → `Continue` unless the pointer is
///   actively inside the target window itself.
/// - Same target window (or frontmost app with unknown focused window):
///   - Recent keyboard input → `Yield`.
///   - Recent pointer input strictly outside the target window bounds (e.g.
///     hovering/clicking the Dock while Calculator is frontmost) with no recent
///     keyboard input → `Continue`.
///   - Recent pointer input inside the target window (or unreadable bounds) →
///     `Yield`.
pub(crate) fn evaluate_window_collaboration(
    sample: WindowCollaborationSample,
) -> WindowCollaborationDecision {
    use crate::input::skylight::FrontWindowScope;

    if sample.threshold_ms == 0 {
        return WindowCollaborationDecision::Continue;
    }
    let key_active = sample
        .keyboard_idle_ms
        .filter(|idle| *idle < sample.threshold_ms);
    let pointer_active = sample
        .pointer_idle_ms
        .filter(|idle| *idle < sample.threshold_ms);

    match sample.scope {
        FrontWindowScope::DifferentApp | FrontWindowScope::Unknown => {
            WindowCollaborationDecision::Continue
        }
        FrontWindowScope::DifferentWindow { .. } => {
            if sample.pointer_in_target_window == Some(true) {
                if let Some(idle_ms) = pointer_active {
                    return WindowCollaborationDecision::Yield {
                        idle_ms,
                        window_scope: "same_window_pointer",
                    };
                }
            }
            WindowCollaborationDecision::Continue
        }
        FrontWindowScope::SameWindow | FrontWindowScope::AppFrontWindowUnknown => {
            let window_scope = match sample.scope {
                FrontWindowScope::SameWindow => "same_window",
                _ => "app_focused",
            };
            if let Some(idle_ms) = key_active {
                let earliest = pointer_active
                    .filter(|_| sample.pointer_in_target_window != Some(false))
                    .map_or(idle_ms, |p| idle_ms.min(p));
                return WindowCollaborationDecision::Yield {
                    idle_ms: earliest,
                    window_scope,
                };
            }
            if let Some(idle_ms) = pointer_active {
                if sample.pointer_in_target_window == Some(false) {
                    return WindowCollaborationDecision::Continue;
                }
                return WindowCollaborationDecision::Yield {
                    idle_ms,
                    window_scope,
                };
            }
            WindowCollaborationDecision::Continue
        }
    }
}

/// Build the structured `user_interacting` / `human_yield` refusal payload
/// preserving `driverCode`, `frontmost`, `window_scope`, `idle_ms`, and
/// `retry_after_ms` without dispatching any mutation (`DF-405`).
pub(crate) fn build_user_interacting_yield(
    pid: i32,
    window_id: Option<u32>,
    idle_ms: u64,
    threshold_ms: u64,
    window_scope: &'static str,
) -> cua_driver_core::protocol::ToolResult {
    let retry_after_ms = threshold_ms.saturating_sub(idle_ms).max(1);
    let fields = serde_json::json!({
        "pid": pid,
        "window_id": window_id,
        "driverCode": cua_driver_core::delivery::USER_INTERACTING_CODE,
        "frontmost": true,
        "window_scope": window_scope,
        "human_yield": {
            "paused": true,
            "notice": crate::focus_arbiter::HUMAN_YIELD_NOTICE,
            "driverCode": cua_driver_core::delivery::USER_INTERACTING_CODE,
            "frontmost": true,
            "window_scope": window_scope,
            "idle_ms": idle_ms,
            "retry_after_ms": retry_after_ms,
        }
    });
    cua_driver_core::delivery::user_interacting_result(idle_ms, threshold_ms, fields)
}

/// Refuse a background action only while the person is actively interacting
/// with the same target window (or focused control): different apps, sibling
/// windows of the same app, and unrelated pointer movement outside the target
/// window continue cleanly (`DF-405`). Nothing is sent on yield.
pub(crate) fn gate_user_takeover(
    pid: i32,
    window_id: Option<u32>,
) -> Result<(), cua_driver_core::protocol::ToolResult> {
    let threshold = cua_driver_core::delivery::user_takeover_threshold_ms();
    if threshold == 0 {
        return Ok(());
    }
    let idle = physical_input_idle_ms();
    // Read front window and pointer location only when there was recent input.
    if idle.is_none_or(|idle| idle >= threshold) {
        return Ok(());
    }
    let scope = match window_id {
        Some(wid) => crate::input::skylight::front_window_scope(pid as libc::pid_t, wid),
        None => match crate::apps::frontmost_pid() {
            Some(front_pid) if front_pid == pid => {
                crate::input::skylight::FrontWindowScope::AppFrontWindowUnknown
            }
            Some(_) => crate::input::skylight::FrontWindowScope::DifferentApp,
            None => crate::input::skylight::FrontWindowScope::Unknown,
        },
    };
    if matches!(
        scope,
        crate::input::skylight::FrontWindowScope::DifferentApp
            | crate::input::skylight::FrontWindowScope::Unknown
    ) {
        return Ok(());
    }
    let keyboard_idle_ms = physical_keyboard_idle_ms();
    let pointer_idle_ms = physical_pointer_idle_ms();
    let pointer_in_target_window = if pointer_idle_ms.is_some_and(|p| p < threshold) {
        window_id.and_then(cursor_inside_window)
    } else {
        None
    };
    match evaluate_window_collaboration(WindowCollaborationSample {
        scope,
        keyboard_idle_ms,
        pointer_idle_ms,
        pointer_in_target_window,
        threshold_ms: threshold,
    }) {
        WindowCollaborationDecision::Continue => Ok(()),
        WindowCollaborationDecision::Yield {
            idle_ms,
            window_scope,
        } => Err(build_user_interacting_yield(
            pid,
            window_id,
            idle_ms,
            threshold,
            window_scope,
        )),
    }
}

/// Convert a pure background-input refusal into the structured refusal result
/// shape shared by exact-target tools: `code`, `effect: "refused"`, the
/// requested target, and the safe next route when one exists. No actuator ran.
pub(crate) fn background_refusal_result(
    pid: i32,
    window_id: u32,
    refusal: &cua_driver_core::background_input::BackgroundRefusal,
) -> cua_driver_core::protocol::ToolResult {
    let mut structured = serde_json::json!({
        "code": refusal.code,
        "effect": "refused",
        "pid": pid,
        "window_id": window_id,
        "reason": refusal.reason,
    });
    if let Some(advice) = refusal.advice {
        structured["escalation"] = serde_json::json!({
            "recommended": advice,
            "reason": refusal.reason,
        });
    }
    cua_driver_core::protocol::ToolResult::error(format!(
        "Background input refused ({}): {}",
        refusal.code, refusal.reason
    ))
    .with_structured(structured)
}

/// Structured `element_disabled` refusal: the control reported
/// `AXEnabled=false` immediately before dispatch and nothing was sent.
///
/// Some controls (menu and toolbar items) are disabled only while their app is
/// in the background, so a background call into an app that is not frontmost
/// gets a foreground escalation. Otherwise fronting cannot help.
pub(crate) fn element_disabled_result(
    pid: i32,
    window_id: u32,
    disabled: &crate::input::ax_actions::ElementDisabled,
    foreground: bool,
) -> cua_driver_core::protocol::ToolResult {
    let suggest_foreground = !foreground && crate::apps::frontmost_pid() != Some(pid);
    disabled_refusal(pid, window_id, disabled, suggest_foreground)
}

/// The `element_disabled` refusal for a dispatch error that is an
/// [`crate::input::ax_actions::ElementDisabled`], or `None` for any other error.
pub(crate) fn element_disabled_error(
    pid: i32,
    window_id: u32,
    error: &anyhow::Error,
    foreground: bool,
) -> Option<cua_driver_core::protocol::ToolResult> {
    let disabled = error.downcast_ref::<crate::input::ax_actions::ElementDisabled>()?;
    Some(element_disabled_result(
        pid, window_id, disabled, foreground,
    ))
}

/// The `target_focus_unconfirmed` refusal for a dispatch error that is a
/// [`crate::input::ax_actions::KeyFocusUnconfirmed`], or `None` for any other
/// error.
pub(crate) fn key_focus_unconfirmed_error(
    error: &anyhow::Error,
) -> Option<cua_driver_core::protocol::ToolResult> {
    error.downcast_ref::<crate::input::ax_actions::KeyFocusUnconfirmed>()?;
    Some(
        cua_driver_core::protocol::ToolResult::error(error.to_string()).with_structured(
            serde_json::json!({
                "code": "target_focus_unconfirmed", "effect": "refused", "dispatched": false,
                "message": error.to_string(),
            }),
        ),
    )
}

fn disabled_refusal(
    pid: i32,
    window_id: u32,
    disabled: &crate::input::ax_actions::ElementDisabled,
    suggest_foreground: bool,
) -> cua_driver_core::protocol::ToolResult {
    let mut text = disabled.to_string();
    let mut structured = serde_json::json!({
        "code": crate::input::ax_actions::ElementDisabled::CODE,
        "effect": "refused",
        "pid": pid,
        "window_id": window_id,
        "action": disabled.action,
    });
    if suggest_foreground {
        let reason = "the app is in the background, which disables some controls";
        text.push_str(&format!(
            ". If {reason}, retry with delivery_mode:\"foreground\""
        ));
        structured["escalation"] =
            serde_json::json!({ "recommended": "foreground", "reason": reason });
    }
    cua_driver_core::protocol::ToolResult::error(text).with_structured(structured)
}

/// Chromium and Electron renderers often discard a background PID-routed key
/// event without any sign. No oracle tells that drop apart from a key that
/// landed, so an unverifiable background key result for such an app names the
/// foreground rung instead of leaving the caller to find the miss on screen.
pub(super) const CHROMIUM_BACKGROUND_KEY_NOTE: &str =
    "Chromium and Electron apps may drop background key events. The outcome is unknown; \
     observe the window before deciding what to do. Future actions can use \
     delivery_mode:\"foreground\" with window_id.";

/// Re-read `AXEnabled` on a token target and refuse a disabled one before any
/// cursor or input work. The snapshot's `enabled` can be stale. A foreground
/// call into an app that is not frontmost skips the read: activation can
/// enable the control, so a read before activation would refuse a live target.
/// Such a caller must read it again after activation, immediately before input.
pub(crate) async fn refuse_if_disabled(
    pid: i32,
    window_id: u32,
    element: &crate::ax::snapshot::RetainedElement,
    action: &'static str,
    foreground: bool,
) -> Option<cua_driver_core::protocol::ToolResult> {
    if foreground && crate::apps::frontmost_pid() != Some(pid) {
        return None;
    }
    let element = element.clone();
    // Read AXEnabled directly: the dispatch-time helper in ax_actions keeps
    // GOAT's foreground-aware background refusal, while this pre-dispatch
    // check always answers with the typed element_disabled refusal.
    let enabled = tokio::task::spawn_blocking(move || unsafe {
        crate::ax::bindings::copy_bool_attr(
            element.as_ptr() as crate::ax::bindings::AXUIElementRef,
            "AXEnabled",
        )
    })
    .await
    .ok()?;
    if enabled != Some(false) {
        return None;
    }
    let disabled = crate::input::ax_actions::ElementDisabled {
        action: action.to_owned(),
    };
    Some(element_disabled_result(
        pid, window_id, &disabled, foreground,
    ))
}

/// Hint shown with every `windowserver_connection_invalid` refusal.
pub(crate) const WINDOWSERVER_INVALID_HINT: &str = "This daemon runs without its own app-bundle identity (a bare `cua-driver serve`), so macOS gives it no valid WindowServer connection and every no-raise focus step fails. Run the app-bundle daemon: `cua-driver permissions grant`.";

/// Structured refusal for a background action whose no-raise focus step got
/// `SLPSPostEventRecordTo` status 1002 (invalid connection). Nothing was sent
/// to the target.
pub(crate) fn windowserver_connection_refusal(
    pid: i32,
    window_id: Option<u32>,
) -> cua_driver_core::protocol::ToolResult {
    cua_driver_core::delivery::background_unavailable_result(
        format!(
            "Background input is not available for pid {pid}: the WindowServer connection is \
             invalid (SLPSPostEventRecordTo returned 1002). {WINDOWSERVER_INVALID_HINT}"
        ),
        "background_unavailable",
        "the daemon has no valid WindowServer connection, so no-raise focus cannot work; \
         run the app-bundle daemon, or retry with delivery_mode:\"foreground\".",
        serde_json::json!({
            "reason": "windowserver_connection_invalid",
            "status": crate::input::skylight::WINDOWSERVER_INVALID_CONNECTION,
            "effect": "refused",
            "pid": pid,
            "window_id": window_id,
            "hint": WINDOWSERVER_INVALID_HINT,
        }),
    )
}

/// A background key hand-back (`skylight::WindowKeyScope`) still running
/// after its 2 s wait: fronting the app or priming a window now could move
/// key focus under it, so `tool` sends nothing. Retrying is safe.
pub(crate) fn key_restore_pending_refusal(
    tool: &str,
    pid: Option<i32>,
    window_id: Option<u32>,
) -> cua_driver_core::protocol::ToolResult {
    let message = format!(
        "{tool} sent nothing: the driver's previous key hand-back in a background app did not \
         finish within 2 s. Retry the call; if this repeats, read the window first."
    );
    cua_driver_core::protocol::ToolResult::error(message.clone()).with_structured(
        serde_json::json!({
            "code": "key_restore_pending",
            "effect": "refused",
            "retryable": true,
            "pid": pid,
            "window_id": window_id,
            "message": message,
        }),
    )
}

/// Exclusive per-process ownership of one background mutation. Callers must
/// keep this value alive through actuator dispatch, focus restoration, and
/// target-bound verification.
/// The window a pid-only call means: the app's focused window, else its
/// frontmost on-screen window. Fills `window_id` for tools that need one
/// when the caller named only the app's pid.
pub(crate) fn default_window_for_pid(args: &mut serde_json::Value) {
    let Some(object) = args.as_object_mut() else {
        return;
    };
    if object
        .get("window_id")
        .is_some_and(|value| !value.is_null())
    {
        return;
    }
    let Some(pid) = object
        .get("pid")
        .and_then(serde_json::Value::as_i64)
        .and_then(|pid| i32::try_from(pid).ok())
    else {
        return;
    };
    let focused = crate::ax::bindings::focused_window_ids_of_pid(pid).map(|window| window.root);
    let window_id = focused.or_else(|| {
        crate::windows::all_windows()
            .into_iter()
            .filter(|window| window.pid == pid && window.is_on_screen && window.layer == 0)
            .filter(|window| window.bounds.width >= 2.0 && window.bounds.height >= 2.0)
            .max_by_key(|window| window.z_index)
            .map(|window| window.window_id)
    });
    if let Some(window_id) = window_id {
        object.insert("window_id".into(), serde_json::json!(window_id));
    }
}

#[derive(Clone)]
pub(crate) struct BackgroundMutationLease {
    pid: i32,
    _guard: std::sync::Arc<tokio::sync::OwnedMutexGuard<()>>,
}

impl BackgroundMutationLease {
    /// The app this lease serializes.
    pub(crate) fn pid(&self) -> i32 {
        self.pid
    }

    /// Revalidate another actuator class while retaining the same per-PID
    /// lease. This supports explicit ladders without deadlocking by attempting
    /// to reacquire the coordinator recursively.
    pub(crate) async fn gate_again(
        &self,
        window_id: u32,
        element_ptr: Option<usize>,
        action: cua_driver_core::background_input::BackgroundAction,
    ) -> Result<(), cua_driver_core::protocol::ToolResult> {
        decide_background_window_action(self.pid, window_id, element_ptr, action, false)
            .await
            .map(|_| ())
    }

    pub(crate) async fn gate_again_under_lock(
        &self,
        window_id: u32,
        element_ptr: Option<usize>,
        action: cua_driver_core::background_input::BackgroundAction,
        locked_input: bool,
    ) -> Result<bool, cua_driver_core::protocol::ToolResult> {
        decide_background_window_action(self.pid, window_id, element_ptr, action, locked_input)
            .await
    }
}

/// Decides one background action; `Ok(true)` when it runs under a lock because
/// the caller passed `locked_input`.
async fn decide_background_window_action(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    action: cua_driver_core::background_input::BackgroundAction,
    locked_input: bool,
) -> Result<bool, cua_driver_core::protocol::ToolResult> {
    use cua_driver_core::background_input::{
        decide_background_input_under_lock, BackgroundInputDecision, ElementAncestry,
        ExactWindowTarget,
    };
    let element_guard =
        element_ptr.map(|ptr| unsafe { crate::ax::snapshot::RetainedElement::retain(ptr) });
    let (facts, menu_open) = match crate::goat::action_latency::spawn_blocking(move || {
        let element_ptr = element_guard.as_ref().map(|guard| guard.as_ptr());
        let facts = crate::ax::exact_target::gather_background_facts(pid, window_id, element_ptr);
        // An unproven item of a Catalyst-style menu: is a menu of the app
        // still on screen (so a refusal does not leave it open silently)?
        let menu_open = facts.element == ElementAncestry::Unproven
            && element_ptr.is_some_and(|ptr| unsafe {
                crate::ax::exact_target::in_parentless_menu(
                    ptr as crate::ax::bindings::AXUIElementRef,
                )
            })
            && crate::windows::menu_window_ids(pid).is_some_and(|ids| !ids.is_empty());
        (facts, menu_open)
    })
    .await
    {
        Ok(gathered) => gathered,
        Err(error) => {
            return Err(cua_driver_core::protocol::ToolResult::error(format!(
                "Could not gather exact-target facts for pid {pid} window {window_id}: {error}"
            )));
        }
    };
    let target = ExactWindowTarget { pid, window_id };
    let under_lock = locked_input && facts.screen_locked;
    let decision = if under_lock {
        decide_background_input_under_lock(target, &facts, action)
    } else {
        decide_with_open_menu(target, &facts, action, menu_open)
    };
    match decision {
        BackgroundInputDecision::Execute { .. } => Ok(under_lock),
        BackgroundInputDecision::Refuse(refusal) => {
            Err(background_refusal_result(pid, window_id, &refusal))
        }
    }
}

/// [`decide_background_input`], plus a note when `menu_open` (the addressed
/// item belongs to a menu that names no window, and a menu of the app is on
/// screen): an `element_outside_target_window` refusal then says the menu is
/// still open and recommends the foreground route that picks the item.
/// Admission is unchanged.
///
/// [`decide_background_input`]: cua_driver_core::background_input::decide_background_input
fn decide_with_open_menu(
    target: cua_driver_core::background_input::ExactWindowTarget,
    facts: &cua_driver_core::background_input::BackgroundTargetFacts,
    action: cua_driver_core::background_input::BackgroundAction,
    menu_open: bool,
) -> cua_driver_core::background_input::BackgroundInputDecision {
    use cua_driver_core::background_input::{
        decide_background_input, refusal_codes, BackgroundInputDecision,
    };
    match decide_background_input(target, facts, action) {
        BackgroundInputDecision::Refuse(mut refusal)
            if menu_open && refusal.code == refusal_codes::ELEMENT_OUTSIDE_TARGET_WINDOW =>
        {
            refusal.reason.push_str(
                ". It is an item of a menu that names no window, and a menu of this app is \
                 still on screen; click this item with delivery_mode \"foreground\" to pick it",
            );
            refusal.advice = Some("foreground");
            BackgroundInputDecision::Refuse(refusal)
        }
        decision => decision,
    }
}

/// The keyboard action class for a window-addressed background key or text
/// request. When the focus-record transport exists the exact window is made
/// the app's key window for the duration of the post (see
/// [`post_keys_to_window`]), so a second same-pid window is not ambiguous.
/// Without it the caller's fail-closed `generic` class applies.
pub(crate) fn window_keyboard_action(
    generic: cua_driver_core::background_input::BackgroundAction,
) -> cua_driver_core::background_input::BackgroundAction {
    if crate::input::skylight::is_focus_without_raise_available() {
        cua_driver_core::background_input::BackgroundAction::ExactWindowKeys
    } else {
        generic
    }
}

/// Make `window_id` the app's key window, confirmed, for pid-routed keys.
/// `Ok(None)` when no window is addressed or the SPIs are missing (keys go
/// where they always did). `Err` carries the refusal text: no key may be
/// posted, it could reach a sibling window.
pub(crate) fn key_scope(
    pid: i32,
    window_id: Option<u32>,
) -> Result<Option<crate::input::skylight::WindowKeyScope>, String> {
    key_scope_with(
        pid,
        window_id,
        crate::input::skylight::is_focus_without_raise_available,
        crate::input::skylight::is_available,
        crate::input::skylight::enter_exact_window_key,
    )
}

fn key_scope_with<T>(
    pid: i32,
    window_id: Option<u32>,
    focus_available: impl FnOnce() -> bool,
    post_available: impl FnOnce() -> bool,
    enter: impl FnOnce(i32, u32) -> Result<T, String>,
) -> Result<Option<T>, String> {
    let Some(wid) = window_id else {
        return Ok(None);
    };
    if !post_available() {
        return Err(crate::input::skylight::KEY_POST_SPI_UNAVAILABLE.to_owned());
    }
    if focus_available() {
        enter(pid, wid).map(Some)
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod hand_back_order_outer_tests {
    use super::{key_post_preflight, key_scope_with};
    use std::cell::Cell;

    #[test]
    fn missing_post_spi_refuses_with_and_without_focus_spis() {
        for focus_available in [false, true] {
            let records = Cell::new(0);
            let key_posts = Cell::new(0);
            let ax_writes = Cell::new(0);
            let result = key_scope_with(
                7,
                Some(9),
                || focus_available,
                || false,
                |_, _| {
                    records.set(records.get() + 1);
                    ax_writes.set(ax_writes.get() + 1);
                    Ok(())
                },
            );
            if result.is_ok() {
                key_posts.set(key_posts.get() + 1);
            }
            assert!(result.is_err(), "focus_available={focus_available}");
            assert_eq!((key_posts.get(), records.get(), ax_writes.get()), (0, 0, 0));
        }
    }

    #[test]
    fn available_post_spi_preserves_scope_selection() {
        assert_eq!(
            key_scope_with(7, Some(9), || false, || true, |_, _| Ok(())).unwrap(),
            None
        );
        assert_eq!(
            key_scope_with(7, Some(9), || true, || true, |_, _| Ok(())).unwrap(),
            Some(())
        );
        assert_eq!(
            key_scope_with(7, None, || panic!(), || panic!(), |_, _| Ok(())).unwrap(),
            None
        );
    }

    #[test]
    fn preflight_refusal_has_pre_dispatch_shape() {
        let result = key_post_preflight(|| false).unwrap_err();
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
        assert!(key_post_preflight(|| true).is_ok());
    }

    #[test]
    fn system_drag_session_guard_refuses_synthetic_pointer_dispatch() {
        assert!(super::refuse_if_system_drag_session("click").is_ok());
        crate::windows::with_test_system_drag_session(true, || {
            let err = super::refuse_if_system_drag_session("click")
                .expect_err("active OS drag must refuse click");
            let structured = err.structured_content.expect("structured refusal");
            assert_eq!(structured["code"], "system_drag_session");
            assert_eq!(structured["dispatched"], false);
            assert_eq!(structured["effect"], "refused");
        });
        assert!(super::refuse_if_system_drag_session("drag").is_ok());
    }

    #[test]
    fn background_off_space_guard_refuses_only_background_off_space() {
        assert!(super::check_background_off_space(false, Some(true), 42, 7, "click").is_ok());
        assert!(super::check_background_off_space(false, None, 42, 7, "click").is_ok());
        assert!(super::check_background_off_space(true, Some(false), 42, 7, "click").is_ok());

        let err = super::check_background_off_space(false, Some(false), 42, 7, "click")
            .expect_err("background off-Space must refuse");
        let structured = err.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "off_space_would_front_refused");
        assert_eq!(structured["dispatched"], false);
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["pid"], 42);
        assert_eq!(structured["window_id"], 7);
    }
}

/// [`key_scope`] for an async tool: runs the blocking prime off the runtime and
/// turns an unconfirmed key window into the structured `window_not_key`
/// refusal. Foreground requests and pid-only calls hold no scope.
///
/// Inside `run_steps`, consecutive same-`(pid, window_id)` background key steps
/// reuse an active [`crate::input::skylight::BatchKeyLeaseGuard`] within the
/// 2,000 ms / 16-step cap; calling [`ScopedKeyLease::complete_ok`] keeps the
/// lease parked across intermediate steps, while any error, abort, timeout,
/// target change, non-key step, or `Drop` unconditionally drains and restores
/// the prior key window.
pub(crate) async fn acquire_key_scope(
    pid: i32,
    window_id: Option<u32>,
    foreground: bool,
) -> Result<Option<crate::input::skylight::ScopedKeyLease>, cua_driver_core::protocol::ToolResult> {
    acquire_key_scope_with_eligibility(pid, window_id, foreground, false).await
}

pub(crate) async fn acquire_key_scope_with_eligibility(
    pid: i32,
    window_id: Option<u32>,
    foreground: bool,
    eligible: bool,
) -> Result<Option<crate::input::skylight::ScopedKeyLease>, cua_driver_core::protocol::ToolResult> {
    let Some(wid) = window_id.filter(|_| !foreground) else {
        return Ok(None);
    };
    key_post_preflight(crate::input::skylight::is_available)?;
    let batch_session = cua_driver_core::batch_tools::current_batch_key_lease();
    let keep_for_next_step =
        cua_driver_core::step_pacing::current() == cua_driver_core::step_pacing::StepPacing::Batched;
    // The latency trace's key_belief/scope fields are recorded inside the
    // scope entry, so the blocking prime must carry the trace with it.
    match crate::goat::action_latency::spawn_blocking(move || {
        let _span =
            crate::goat::action_latency::span(crate::goat::action_latency::Stage::KeyScopePrime);
        if let Some((scope, guard)) = crate::input::skylight::checkout_batch_key_scope(
            batch_session.as_ref(),
            pid as libc::pid_t,
            wid,
        ) {
            return Ok(Some(crate::input::skylight::ScopedKeyLease::new(
                pid as libc::pid_t,
                wid,
                scope,
                Some(guard),
                batch_session,
                keep_for_next_step,
            )));
        }
        key_scope_or_refusal_with_eligibility(pid, wid, eligible).map(|opt| {
            opt.map(|scope| {
                crate::input::skylight::ScopedKeyLease::new(
                    pid as libc::pid_t,
                    wid,
                    scope,
                    None,
                    batch_session,
                    keep_for_next_step,
                )
            })
        })
    })
    .await
    {
        Ok(scope) => scope,
        Err(error) => Err(cua_driver_core::protocol::ToolResult::error(format!(
            "Could not prepare the key window for pid {pid}: {error}"
        ))),
    }
}

/// Wrapper around [`key_delivery_guard::final_window_sample`] for tools that
/// hold an optional [`crate::input::skylight::ScopedKeyLease`].
pub(crate) fn final_window_sample_scoped(
    pid: i32,
    wid: u32,
    scope: &mut Option<crate::input::skylight::ScopedKeyLease>,
) -> anyhow::Result<Option<u32>> {
    match scope.as_mut() {
        Some(lease) => key_delivery_guard::final_window_sample(pid, wid, lease.scope_slot_mut()),
        None => {
            let mut slot = None;
            let sample = key_delivery_guard::final_window_sample(pid, wid, &mut slot)?;
            *scope = slot.map(crate::input::skylight::ScopedKeyLease::from_plain);
            Ok(sample)
        }
    }
}

/// Blocking [`acquire_key_scope`] for a background window, for callers that
/// already run off the runtime.
pub(crate) fn key_scope_or_refusal(
    pid: i32,
    wid: u32,
) -> Result<Option<crate::input::skylight::WindowKeyScope>, cua_driver_core::protocol::ToolResult> {
    key_scope_or_refusal_with_eligibility(pid, wid, false)
}

/// Refusal code when macOS Secure Event Input (`IsSecureEventInputEnabled()`)
/// is active and an action would front a window or enter a system drag session.
pub(crate) const SECURE_INPUT_ACTIVE: &str = "secure_input_active";

/// Refusal code when an OS drag session is active and a synthetic pointer
/// click or drag is requested.
pub(crate) const SYSTEM_DRAG_SESSION: &str = "system_drag_session";

/// Refusal code when a background action targets an off-Space window and would
/// involuntarily front or switch macOS Spaces.
pub(crate) const OFF_SPACE_WOULD_FRONT_REFUSED: &str = "off_space_would_front_refused";

/// Refuse before fronting a target or entering a system drag session when
/// macOS Secure Event Input is active.
pub(crate) fn refuse_if_secure_input_active(action: &str) -> Result<(), ToolResult> {
    if crate::input::keyboard::secure_event_input_active() {
        return Err(
            ToolResult::error(format!(
                "{action} refused: macOS Secure Event Input is active (password or protected \
                 input session in progress); nothing was dispatched."
            ))
            .with_structured(serde_json::json!({
                "code": SECURE_INPUT_ACTIVE,
                "effect": "refused",
                "dispatched": false,
                "action": action,
            }))
            .with_disposition(cua_driver_contract::ErrorDisposition::NOT_DELIVERED),
        );
    }
    Ok(())
}

/// Refuse synthetic pointer clicks/drags while a macOS OS drag session is active.
pub(crate) fn refuse_if_system_drag_session(action: &str) -> Result<(), ToolResult> {
    if crate::windows::system_drag_session_active() {
        return Err(
            ToolResult::error(format!(
                "{action} refused: a system drag-and-drop session is currently active; \
                 synthetic pointer input was not dispatched."
            ))
            .with_structured(serde_json::json!({
                "code": SYSTEM_DRAG_SESSION,
                "effect": "refused",
                "dispatched": false,
                "action": action,
            }))
            .with_disposition(cua_driver_contract::ErrorDisposition::NOT_DELIVERED),
        );
    }
    Ok(())
}

/// Pure background off-Space guard: refuses when `!foreground` and the window is
/// proven to sit on another Space (`on_current_space == Some(false)`).
pub(crate) fn check_background_off_space(
    foreground: bool,
    on_current_space: Option<bool>,
    pid: i32,
    window_id: u32,
    action: &str,
) -> Result<(), ToolResult> {
    if !foreground && on_current_space == Some(false) {
        return Err(off_space_would_front_refusal(pid, window_id, action));
    }
    Ok(())
}

/// Live background off-Space guard for window-addressed pointer/drag actions.
/// Under `#[cfg(test)]`, skips live WindowServer queries (tests exercise
/// [`check_background_off_space`] directly).
pub(crate) fn refuse_if_background_off_space(
    foreground: bool,
    pid: i32,
    window_id: u32,
    action: &str,
) -> Result<(), ToolResult> {
    if foreground {
        return Ok(());
    }
    #[cfg(test)]
    {
        let _ = (pid, window_id, action);
        Ok(())
    }
    #[cfg(not(test))]
    {
        let on_space = crate::windows::window_on_current_space_by_id(window_id);
        check_background_off_space(false, on_space, pid, window_id, action)
    }
}

/// Structured refusal when a background action would involuntarily front or
/// switch Spaces for an off-Space target window.
pub(crate) fn off_space_would_front_refusal(
    pid: i32,
    window_id: u32,
    action: &str,
) -> ToolResult {
    ToolResult::error(format!(
        "{action} refused: window {window_id} of pid {pid} is on another Space; background \
         delivery cannot run without involuntarily fronting or switching Spaces. Switch to that \
         Space or pass delivery_mode:\"foreground\" if the user allows it."
    ))
    .with_structured(serde_json::json!({
        "code": OFF_SPACE_WOULD_FRONT_REFUSED,
        "effect": "refused",
        "dispatched": false,
        "pid": pid,
        "window_id": window_id,
        "action": action,
    }))
    .with_disposition(cua_driver_contract::ErrorDisposition::NOT_DELIVERED)
}

fn key_scope_or_refusal_with_eligibility(
    pid: i32,
    wid: u32,
    eligible: bool,
) -> Result<Option<crate::input::skylight::WindowKeyScope>, cua_driver_core::protocol::ToolResult> {
    use crate::input::skylight::{
        enter_exact_window_key_checked, enter_untargeted_key_scope_checked, KeyScopeFailure,
    };
    if !crate::input::skylight::is_available() {
        return Err(pre_dispatch_refusal(
            WINDOW_NOT_KEY,
            crate::input::skylight::KEY_POST_SPI_UNAVAILABLE.to_owned(),
        ));
    }
    if !crate::input::skylight::is_focus_without_raise_available() {
        return Ok(None);
    }
    let result = if eligible {
        enter_untargeted_key_scope_checked(pid, wid)
    } else {
        enter_exact_window_key_checked(pid, wid)
    };
    match result {
        Ok(scope) => Ok(Some(scope)),
        Err(KeyScopeFailure::UserTyping { refusal, .. }) => Err(refusal.to_tool_result()),
        Err(KeyScopeFailure::OffSpaceWouldFront { pid, window_id }) => {
            Err(off_space_would_front_refusal(pid, window_id, "key_scope"))
        }
        Err(KeyScopeFailure::Entry(_))
            if crate::input::skylight::windowserver_connection_invalid() =>
        {
            Err(windowserver_connection_refusal(pid, Some(wid)))
        }
        Err(KeyScopeFailure::Entry(error)) => Err(background_refusal_result(
            pid,
            wid,
            &cua_driver_core::background_input::BackgroundRefusal {
                code: WINDOW_NOT_KEY,
                reason: error.reason,
                advice: Some("foreground"),
            },
        )),
    }
}

fn key_post_preflight(available: impl FnOnce() -> bool) -> Result<(), ToolResult> {
    if available() {
        Ok(())
    } else {
        Err(pre_dispatch_refusal(
            WINDOW_NOT_KEY,
            crate::input::skylight::KEY_POST_SPI_UNAVAILABLE,
        ))
    }
}

/// Refuse a background pointer press at screen point `(x, y)` of `window_id`
/// when a popup or menu of the same app covers that point (issue #4242). The
/// press is routed to `window_id` by number, so it would land on the window
/// under the popup the caller sees. Foreground delivery is not checked: it
/// goes through the HID tap and hits the surface on top.
pub(crate) async fn refuse_point_under_own_popup(
    pid: i32,
    window_id: u32,
    x: f64,
    y: f64,
) -> Result<(), cua_driver_core::protocol::ToolResult> {
    let cover = tokio::task::spawn_blocking(move || {
        crate::windows::same_app_surface_over(pid, window_id, x, y)
    })
    .await
    .map_err(|_| ());
    popup_check_result(cover, pid, window_id, x, y)
}

fn popup_check_result(
    cover: Result<Option<Option<crate::windows::WindowDescription>>, ()>,
    pid: i32,
    window_id: u32,
    x: f64,
    y: f64,
) -> Result<(), cua_driver_core::protocol::ToolResult> {
    let cover = cover.ok().flatten().ok_or_else(|| {
        cua_driver_core::protocol::ToolResult::error(
            "Background pointer press refused: popup occlusion could not be checked.",
        )
        .with_structured(serde_json::json!({
            "code": "target_occlusion_unknown", "effect": "refused"
        }))
    })?;
    match cover {
        Some(cover) => Err(own_popup_refusal(pid, window_id, x, y, &cover)),
        None => Ok(()),
    }
}

#[cfg(test)]
#[test]
fn failed_popup_check_refuses_input() {
    assert!(popup_check_result(Err(()), 42, 10, 0.0, 0.0).is_err());
}

fn own_popup_refusal(
    pid: i32,
    window_id: u32,
    x: f64,
    y: f64,
    cover: &crate::windows::WindowDescription,
) -> cua_driver_core::protocol::ToolResult {
    let hint = format!(
        "A popup or menu of this app (window {}) covers that point, so a background click \
         would land on window {window_id} under it. Click its item by element_token from \
         get_window_state, dismiss it, or use delivery_mode:\"foreground\".",
        cover.window_id
    );
    cua_driver_core::protocol::ToolResult::error(format!(
        "Background pointer press refused at screen ({x:.1}, {y:.1}): window {} of pid {pid} \
         is drawn over window {window_id} there. {hint}",
        cover.window_id
    ))
    .with_structured(serde_json::json!({
        "code": "target_occluded",
        "effect": "refused",
        "pid": pid,
        "target_window": window_id,
        "covering_window": cover.window_id,
        "covering_pid": cover.pid,
        "covering_layer": cover.layer,
        "covering_bounds": {
            "x": cover.bounds.x,
            "y": cover.bounds.y,
            "width": cover.bounds.width,
            "height": cover.bounds.height,
        },
        "screen_point": [x, y],
        "hint": hint,
    }))
}

/// Refusal code when the addressed window cannot be confirmed as the app's
/// key window: no key is sent, none could be proven to reach it.
pub(crate) const WINDOW_NOT_KEY: &str = "window_not_key";

/// Acquire the per-PID mutation coordinator, gather fresh exact-target facts,
/// and ask the pure core for one background decision. `element_ptr` must stay
/// retained by the caller until the returned lease is dropped.
pub(crate) async fn gate_background_window_action(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    action: cua_driver_core::background_input::BackgroundAction,
) -> Result<BackgroundMutationLease, cua_driver_core::protocol::ToolResult> {
    let lease = acquire_background_mutation(pid).await;
    lease.gate_again(window_id, element_ptr, action).await?;
    Ok(lease)
}

/// Schema of the `locked_input` argument of the keyboard tools.
pub(crate) fn locked_input_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "boolean",
        "description": "Send the keys even while the screen is locked, when window_id is its app's only on-screen window and neither an element nor x,y is addressed. The lock hides the window from accessibility, so the keys go unverified. Default false: a locked screen refuses."
    })
}

/// Under `locked_input`: the session is still locked and `window_id` is still
/// its pid's sole on-screen window, as the gate found it. Checked before every
/// key goes out, since a window can open or the Mac unlock mid-call.
pub(crate) fn locked_keys_may_send(pid: i32, window_id: u32) -> bool {
    crate::session::screen_locked()
        && crate::ax::exact_target::locked_on_screen_siblings(
            window_id,
            crate::windows::pid_on_screen_windows_any_layer(pid),
        ) == Some(0)
}

/// Stops `locked_input` keys that [`locked_keys_may_send`] no longer allows.
pub(crate) const LOCKED_KEYS_STOPPED: &str = "the screen unlocked, or another window of the app \
     came on screen, so no more keys were sent. Check a window screenshot, then retry \
     (without locked_input once unlocked)";

/// Refuses an `x`,`y` target under `locked_input`: the focus click is pointer
/// input, which the lock leaves blind.
pub(crate) fn locked_pixel_refusal(
    pid: i32,
    window_id: u32,
) -> cua_driver_core::protocol::ToolResult {
    background_refusal_result(
        pid,
        window_id,
        &cua_driver_core::background_input::BackgroundRefusal {
            code: cua_driver_core::background_input::refusal_codes::SCREEN_LOCKED,
            reason: "locked_input cannot focus by x,y: the focus click is pointer input, \
                     which the lock leaves blind. Address the window alone"
                .to_owned(),
            advice: None,
        },
    )
}

/// Marks a keyboard result sent under a lock: unverified, nothing could be read.
pub(crate) const UNDER_LOCK_NOTE: &str = " Sent while the screen is locked: the keys went to the app's key window as it was before the lock, and nothing could confirm them; check a window screenshot.";

pub(crate) async fn acquire_background_mutation(pid: i32) -> BackgroundMutationLease {
    BackgroundMutationLease {
        pid,
        _guard: std::sync::Arc::new(crate::background_mutation::acquire(pid).await),
    }
}

/// Finish the post-action observation window and release the wildcard
/// focus-steal lease. The observation bound is a daemon-launch setting
/// (`CUA_DRIVER_WINDOW_CHANGE_TIMEOUT_MS` / `CUA_DRIVER_WINDOW_CHANGE_POLL_MS`),
/// never a per-call argument: every ingress strips `_`-prefixed arguments, so
/// a tool call cannot shorten focus protection for itself.
pub(crate) async fn finish_window_observation(
    snapshot: crate::window_change_detector::Snapshot,
) -> crate::window_change_detector::Changes {
    snapshot.detect_async().await
}

/// px-focus for the keyboard family (type_text / press_key / hotkey): focus the
/// element at (x,y) before a keystroke — the *element px action* form of a
/// keyboard tool. When the exact window's focused element already covers the
/// point, nothing is clicked, so a Cmd+A selection survives a follow-up
/// type_text or Cmd+V. Otherwise prefer non-destructive AX focus; the
/// foreground rung falls back to a real pixel click when needed.
/// Reuses ClickTool's exact coordinate translation and delivery mode.
/// Whether an AX-focus error permits the real-click fallback: only an
/// explicit proof of non-dispatch (a refused effect or background_unavailable).
fn focus_error_allows_fallback(effect: Option<&str>, code: Option<&str>) -> bool {
    // An explicit uncertain effect wins over any non-dispatch code.
    if effect == Some("unverifiable")
        || code.is_some_and(|code| {
            matches!(
                code,
                "element_not_actionable" | "window_geometry_changed" | "window_points_unresolved"
            ) || code.starts_with("hit_focus_")
        })
    {
        return false;
    }
    effect == Some("refused") || code == Some("background_unavailable")
}

fn prior_from_key_entry(
    entry: Option<crate::input::skylight::KeyEntry>,
) -> cua_driver_core::mutation::PriorInput {
    if entry
        .is_some_and(|entry| entry.records_posted > 0 || entry.records_uncertain || entry.ax_write)
    {
        cua_driver_core::mutation::PriorInput::MayHaveDelivered
    } else {
        cua_driver_core::mutation::PriorInput::None
    }
}

#[cfg(test)]
mod hit_focus_safety_tests {
    use super::{decide_focus_next, prior_from_key_entry, FocusDecision};
    use crate::input::skylight::KeyEntry;
    use cua_driver_core::mutation::PriorInput;

    #[test]
    fn terminal_hit_focus_refusals_never_trigger_foreground_pixel_fallback() {
        for code in [
            "element_not_actionable",
            "hit_focus_target_changed",
            "hit_focus_unknown",
            "hit_focus_write_failed",
            "window_geometry_changed",
        ] {
            assert_eq!(
                decide_focus_next(None, true, Some("refused"), Some(code)),
                FocusDecision::StopOriginalError,
                "{code}"
            );
        }
    }

    #[test]
    fn sheet_block_stops_the_focus_ladder_and_preserves_prior_input() {
        for prior in [PriorInput::None, PriorInput::MayHaveDelivered] {
            let result = super::click::sheet_hit_focus_refusal(prior);
            let value = result.structured_content.unwrap();
            assert_eq!(
                decide_focus_next(None, true, value["effect"].as_str(), value["code"].as_str()),
                FocusDecision::StopOriginalError,
            );
            if prior == PriorInput::MayHaveDelivered {
                assert_eq!(value["effect"], "unverifiable");
            }
        }
    }

    #[test]
    fn key_scope_receipt_drives_hit_focus_prior() {
        assert_eq!(prior_from_key_entry(None), PriorInput::None);
        assert_eq!(
            prior_from_key_entry(Some(KeyEntry::default())),
            PriorInput::None
        );
        for entry in [
            KeyEntry {
                records_posted: 1,
                ..Default::default()
            },
            KeyEntry {
                records_uncertain: true,
                ..Default::default()
            },
            KeyEntry {
                ax_write: true,
                ..Default::default()
            },
        ] {
            assert_eq!(
                prior_from_key_entry(Some(entry)),
                PriorInput::MayHaveDelivered
            );
        }
    }
}

pub(crate) fn prior_from_key_scope(
    scope: Option<&crate::input::skylight::WindowKeyScope>,
) -> cua_driver_core::mutation::PriorInput {
    prior_from_key_entry(scope.map(|scope| scope.entry()))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn focus_by_pixel(
    state: &Arc<ToolState>,
    pid: i32,
    window_id: Option<u32>,
    x: f64,
    y: f64,
    foreground: bool,
    session: Option<String>,
    session_id: Option<String>,
    from_zoom: bool,
    mutation_lease: Option<&BackgroundMutationLease>,
    prior: cua_driver_core::mutation::PriorInput,
    guard_editable: bool,
) -> Result<not_editable::FocusDispatch, cua_driver_core::protocol::ToolResult> {
    use cua_driver_core::tool::Tool;
    let mut click_args = serde_json::json!({
        "pid": pid, "x": x, "y": y,
        "delivery_mode": "background",
        "action": "focus",
    });
    if let Some(wid) = window_id {
        click_args["window_id"] = serde_json::json!(wid);
        if let Some(lease) = mutation_lease {
            lease
                .gate_again(
                    wid,
                    None,
                    cua_driver_core::background_input::BackgroundAction::WindowPointer,
                )
                .await
                .map_err(|refusal| click::project_hit_focus_refusal(refusal, prior))?;
        }
    }
    if let Some(ref s) = session {
        click_args["session"] = serde_json::json!(s);
    }
    if let Some(ref s) = session_id {
        click_args["_session_id"] = serde_json::json!(s);
    }
    if from_zoom {
        click_args["from_zoom"] = serde_json::json!(true);
    }
    // The focus checks look at the same window point the click lands on:
    // (x, y) are pixels of the session's (possibly downsized or zoomed)
    // image, scaled back exactly as ClickTool does.
    let (native_x, native_y) =
        window_click_point(state, &click_args, pid, window_id, x, y, from_zoom)
            .map_err(|refusal| click::project_hit_focus_refusal(refusal, prior))?;
    // The not_editable cell guard runs before ANY focus action: a
    // non-editing cell (or an unclassifiable hit) refuses the whole call, so
    // no focus action or key can reach it (handoff 3.7 point route). The
    // classified frame becomes the click's window_points basis, so the
    // actuator itself refuses if the geometry changes before posting — the
    // classification and the dispatch are bound to the same frame.
    let mut guarded_click_args: Option<serde_json::Value> = None;
    if guard_editable {
        let Some(wid) = window_id else {
            return Err(click::project_hit_focus_refusal(
                not_editable::unresolved_point_refusal(),
                prior,
            ));
        };
        let frame = match px_frame::resolve_or_refuse(wid).await {
            Ok(frame) => frame,
            Err(_) => {
                return Err(click::project_hit_focus_refusal(
                    not_editable::unresolved_point_refusal(),
                    prior,
                ))
            }
        };
        if let Some(refusal) =
            not_editable::guard_point_with_frame(pid, wid, &frame, native_x, native_y).await
        {
            return Err(click::project_hit_focus_refusal(refusal, prior));
        }
        click_args["coordinate_space"] = serde_json::json!("window_points");
        click_args["x"] = serde_json::json!(native_x / frame.scale);
        click_args["y"] = serde_json::json!(native_y / frame.scale);
        click_args["window_basis"] = serde_json::json!({
            "x": frame.bounds.x,
            "y": frame.bounds.y,
            "w": frame.bounds.width,
            "h": frame.bounds.height,
            // The guard classified the element against this exact frame:
            // a sub-point drift must refuse, not re-translate.
            "exact": true,
        });
        // The zoom point was already converted to the native point above;
        // window_points does not combine with from_zoom.
        click_args.as_object_mut().map(|o| o.remove("from_zoom"));
        guarded_click_args = Some(click_args.clone());
    }
    // The requested field may already hold keyboard focus, for example after
    // a pixel hotkey Cmd+A. Any focus action is then redundant, and the real
    // click fallback would be destructive: Chromium's omnibox hit-tests to an
    // enclosing AXGroup that rejects AXFocused, so the fallback click moved
    // the caret and dropped the selection (#4125).
    if focused_element_holds_point(pid, window_id, native_x, native_y).await {
        return Ok(not_editable::FocusDispatch::None);
    }
    let click_tool = click::ClickTool::new(state.clone());
    let click = click_tool.invoke(click_args);
    let focus = if let Some(lease) = mutation_lease {
        crate::background_mutation::with_held_lease(lease.clone(), prior, click).await
    } else {
        crate::background_mutation::with_input_prior(pid, prior, click).await
    };
    let ax_focus_sent = focus.is_error != Some(true);
    let (error_effect, error_code) = if focus.is_error == Some(true) {
        (
            Some(
                focus
                    .structured_content
                    .as_ref()
                    .and_then(|v| v["effect"].as_str())
                    .unwrap_or(""),
            ),
            Some(
                focus
                    .structured_content
                    .as_ref()
                    .and_then(|v| v["code"].as_str())
                    .unwrap_or(""),
            ),
        )
    } else {
        (None, None)
    };
    let landed = if ax_focus_sent {
        // AXFocused is non-destructive: unlike a second real click, it keeps a
        // Cmd+A selection intact before a follow-up type_text or Cmd+V.
        Some(await_pixel_focus(pid, window_id, native_x, native_y).await)
    } else {
        None
    };
    match decide_focus_next(landed, foreground, error_effect, error_code) {
        FocusDecision::StopOriginalError => return Err(focus),
        FocusDecision::StopUnconfirmed => {
            return Err(not_editable::account_focus_receipt(
                pixel_focus_unconfirmed(pid, window_id, x, y),
                if ax_focus_sent {
                    Some(not_editable::FocusDispatch::SentAx)
                } else {
                    None
                },
            ))
        }
        FocusDecision::Proceed(step) => match step {
            PixelFocusStep::Focused => return Ok(not_editable::FocusDispatch::SentAx),
            PixelFocusStep::RealClick => {}
            PixelFocusStep::ClickFailed => {
                return Err(not_editable::account_focus_receipt(
                    cua_driver_core::protocol::ToolResult::error(format!(
                        "focus pixel-click at ({x:.0},{y:.0}) failed."
                    )),
                    if ax_focus_sent {
                        Some(not_editable::FocusDispatch::SentAx)
                    } else {
                        None
                    },
                ))
            }
            PixelFocusStep::Unconfirmed => {
                return Err(not_editable::account_focus_receipt(
                    pixel_focus_unconfirmed(pid, window_id, x, y),
                    if ax_focus_sent {
                        Some(not_editable::FocusDispatch::SentAx)
                    } else {
                        None
                    },
                ))
            }
        },
    }

    // Some renderer surfaces do not expose a usable AX focus action. The
    // explicit foreground rung retains its real-click fallback for them.
    if let Err(result) = gate_foreground_physical_idle(pid, window_id) {
        return Err(not_editable::account_focus_receipt(
            result,
            if ax_focus_sent {
                Some(not_editable::FocusDispatch::SentAx)
            } else {
                None
            },
        ));
    }
    let mut click_args = guarded_click_args.unwrap_or_else(|| {
        serde_json::json!({
            "pid": pid, "x": x, "y": y,
            "delivery_mode": "foreground",
            "action": "press",
        })
    });
    click_args["delivery_mode"] = serde_json::json!("foreground");
    click_args["action"] = serde_json::json!("press");
    if let Some(wid) = window_id {
        click_args["window_id"] = serde_json::json!(wid);
    }
    if let Some(ref s) = session {
        click_args["session"] = serde_json::json!(s);
    }
    if let Some(ref s) = session_id {
        click_args["_session_id"] = serde_json::json!(s);
    }
    if from_zoom && !guard_editable {
        click_args["from_zoom"] = serde_json::json!(true);
    }
    let focus = click::ClickTool::new(state.clone())
        .invoke(click_args)
        .await;
    if focus.is_error == Some(true) {
        // Same accounting as the AX rung: an error does not prove nothing
        // was sent, so a non-refusal error is an indeterminate mutation.
        // The earlier AX focus was already sent: its receipt is carried.
        let refused = focus
            .structured_content
            .as_ref()
            .and_then(|v| v["effect"].as_str())
            == Some("refused");
        let result = if !refused {
            focus_dispatch_unverified(pid, window_id, x, y)
        } else {
            cua_driver_core::protocol::ToolResult::error(format!(
                "focus pixel-click at ({x:.0},{y:.0}) failed."
            ))
        };
        return Err(not_editable::account_focus_receipt(
            result,
            if ax_focus_sent {
                Some(not_editable::FocusDispatch::SentAx)
            } else {
                None
            },
        ));
    }
    if !await_pixel_focus(pid, window_id, native_x, native_y).await {
        return Err(not_editable::account_focus_receipt(
            pixel_focus_unconfirmed(pid, window_id, x, y),
            Some(not_editable::FocusDispatch::SentClick),
        ));
    }
    Ok(not_editable::FocusDispatch::SentClick)
}

/// A negative focus readback stops the ladder: only an unreadable readback
/// (None) can reach the real-click fallback, and only in the foreground.
fn focus_readback_is_negative(landed: Option<bool>) -> bool {
    matches!(landed, Some(false))
}

/// The outer focus-ladder decision, as data: whether the caller proceeds
/// (and with what step) or stops with the original indeterminate error or a
/// focus-unconfirmed result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusDecision {
    Proceed(PixelFocusStep),
    StopOriginalError,
    StopUnconfirmed,
}

fn decide_focus_next(
    landed: Option<bool>,
    foreground: bool,
    error_effect: Option<&str>,
    error_code: Option<&str>,
) -> FocusDecision {
    if (error_effect.is_some() || error_code.is_some())
        && !focus_error_allows_fallback(error_effect, error_code)
    {
        return FocusDecision::StopOriginalError;
    }
    if focus_readback_is_negative(landed) {
        return FocusDecision::StopUnconfirmed;
    }
    FocusDecision::Proceed(pixel_focus_step(landed, foreground))
}

/// The focus action may have been sent but its outcome is unknown: no keys
/// are sent, and no further focus fallback runs after the indeterminate
/// mutation.
fn focus_dispatch_unverified(
    pid: i32,
    window_id: Option<u32>,
    x: f64,
    y: f64,
) -> cua_driver_core::protocol::ToolResult {
    let message = format!(
        "The focus action at ({x:.0},{y:.0}) may have been sent, but its outcome is unknown, so          no key or text was sent. Read fresh state before retrying."
    );
    cua_driver_core::protocol::ToolResult::error(message.clone()).with_structured(
        serde_json::json!({
            "code": "focus_dispatch_unverified",
            "effect": "unverifiable",
            "keys_sent": false,
            "retryable": false,
            "pid": pid,
            "window_id": window_id,
            "message": message,
        }),
    )
}

/// What [`focus_by_pixel`] does after its non-destructive focus click.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PixelFocusStep {
    /// The focused element now covers the point: send the keys.
    Focused,
    /// Foreground only: fall back to a real click on the point.
    RealClick,
    /// Background: the focus click itself failed. Nothing was sent.
    ClickFailed,
    /// Background: the focus click went out but the focused element does not
    /// cover the point. The keys are not sent.
    Unconfirmed,
}

/// `landed` is the focus read-back after a focus click that did not error,
/// `None` when the click failed. A background focus click is
/// `effect:"unverifiable"` by construction, so only the read-back can show
/// that the keys will reach the point.
fn pixel_focus_step(landed: Option<bool>, foreground: bool) -> PixelFocusStep {
    match (landed, foreground) {
        (Some(true), _) => PixelFocusStep::Focused,
        (_, true) => PixelFocusStep::RealClick,
        (Some(false), false) => PixelFocusStep::Unconfirmed,
        (None, false) => PixelFocusStep::ClickFailed,
    }
}

/// The refusal for [`PixelFocusStep::Unconfirmed`]: the focus click was sent,
/// so focus may have moved, but no key or text was sent.
fn pixel_focus_unconfirmed(
    pid: i32,
    window_id: Option<u32>,
    x: f64,
    y: f64,
) -> cua_driver_core::protocol::ToolResult {
    let message = format!(
        "The focus click at ({x:.0},{y:.0}) was sent, but the focused element does not cover \
         that point, so no key or text was sent. Read the window, then target the field by \
         element_token, or retry with delivery_mode:\"foreground\"."
    );
    cua_driver_core::protocol::ToolResult::error(message.clone()).with_structured(
        serde_json::json!({
            "code": "pixel_focus_unconfirmed",
            "effect": "unverifiable",
            "keys_sent": false,
            "retryable": false,
            "pid": pid,
            "window_id": window_id,
            "message": message,
        }),
    )
}

/// Longest a pixel focus-click waits for the focused element to cover its
/// point before the keystrokes go out.
const PX_FOCUS_SETTLE: std::time::Duration = std::time::Duration::from_millis(120);
const PX_FOCUS_POLL: std::time::Duration = std::time::Duration::from_millis(10);

/// Wait up to [`PX_FOCUS_SETTLE`] for the focus-click to land on the point;
/// whether it did.
async fn await_pixel_focus(pid: i32, window_id: Option<u32>, x: f64, y: f64) -> bool {
    let deadline = std::time::Instant::now() + PX_FOCUS_SETTLE;
    loop {
        tokio::time::sleep(PX_FOCUS_POLL).await;
        if pixel_focus_landed(pid, window_id, x, y).await {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
    }
}

/// Confirm that a focus pixel-click actually moved the application's focused
/// element onto the clicked point.
///
/// The background focus-click reports `effect:"unverifiable"`, so this is the
/// read-back that lets [`focus_by_pixel`] decide whether the cheap rung worked
/// or the real-click fallback is still required. It reuses the same
/// window-local-pixels → screen translation the click itself used, so the
/// comparison is in one coordinate space.
///
/// Returns `false` whenever the answer cannot be established (no window id,
/// untranslatable frame, unreadable focused element or rect). That is the
/// conservative direction: an unprovable focus escalates to the stronger rung
/// rather than being reported as success.
async fn pixel_focus_landed(pid: i32, window_id: Option<u32>, x: f64, y: f64) -> bool {
    // The focused element must belong to the requested window: a sibling
    // window's focused field can overlap the same point.
    focused_element_holds_point(pid, window_id, x, y).await
}

/// Whether the application's focused element covers the window-local pixel
/// `(x, y)` of `window_id`. With `require_window`, the focused element must
/// also belong to that exact window, so focus held by a same-process sibling
/// window that overlaps the point never counts as the requested target.
/// Unprovable answers are `false`.
async fn focused_element_holds_point(pid: i32, window_id: Option<u32>, x: f64, y: f64) -> bool {
    use core_foundation::base::{CFRelease, CFTypeRef};
    let Some(wid) = window_id else {
        return false;
    };
    tokio::task::spawn_blocking(move || {
        let Ok(frame) = px_frame::resolve_window_px_frame(wid) else {
            return false;
        };
        let (screen_x, screen_y, _, _) = frame.to_screen(x, y);
        unsafe {
            let in_window =
                |element| crate::ax::exact_target::element_window_id(element) == Some(wid);
            let Some(focused) = crate::ax::bindings::focused_element_of_pid(pid) else {
                return false;
            };
            if !in_window(focused) {
                CFRelease(focused as CFTypeRef);
                return false;
            }
            let hit = crate::ax::bindings::element_at_screen_position(pid, screen_x, screen_y);
            let hit_in_window = hit.is_some_and(in_window);
            let evidence = PixelFocusEvidence {
                focused_covers_point: crate::ax::bindings::element_screen_rect(focused)
                    .is_some_and(|rect| point_within_rect(rect, screen_x, screen_y)),
                focused_within_hit: hit_in_window
                    && hit.is_some_and(|hit| {
                        crate::fast_path_guard::is_self_or_ancestor(focused, hit)
                    }),
                focused_is_text_input: crate::ax::bindings::copy_string_attr(focused, "AXRole")
                    .is_some_and(|role| type_text::is_text_input_role(&role)),
                hit_reports_focus: hit_in_window
                    && hit.is_some_and(|hit| {
                        crate::ax::bindings::copy_bool_attr(hit, "AXFocused") == Some(true)
                    }),
            };
            if let Some(hit) = hit {
                CFRelease(hit as CFTypeRef);
            }
            CFRelease(focused as CFTypeRef);
            focus_holds_pixel(evidence)
        }
    })
    .await
    .unwrap_or(false)
}

#[cfg(test)]
/// Whether the focused element, in window `focused_window` with screen rect
/// `rect`, covers the point in window `wid`. A focused element of another
/// window never does, even where the two windows overlap.
fn focus_holds_point(
    focused_window: Option<u32>,
    wid: u32,
    rect: Option<[f64; 4]>,
    x: f64,
    y: f64,
) -> bool {
    focused_window == Some(wid) && rect.is_some_and(|rect| point_within_rect(rect, x, y))
}

/// What the accessibility tree says about keyboard focus at a pixel.
#[derive(Clone, Copy, Debug)]
struct PixelFocusEvidence {
    /// The application's focused element's rect contains the point.
    focused_covers_point: bool,
    /// The focused element is the element hit-tested at the point, or inside
    /// it (Chromium's omnibox hit-tests to an enclosing `AXGroup`).
    focused_within_hit: bool,
    /// The focused element has a text input role.
    focused_is_text_input: bool,
    /// The element hit-tested at the point reports `AXFocused` itself.
    hit_reports_focus: bool,
}

/// Keyboard focus holds a pixel when the field there has it. A focused element
/// whose rect merely encloses the point is not enough: Firefox reports its page
/// document as focused while an input inside it is not, and keys sent then
/// reach the document instead of the input (#5384). So the focused element must
/// also be the hit-tested element (or inside it), or itself be a text input
/// (whose hit-test can return one of its own text runs). The hit-tested
/// element reporting `AXFocused` is enough on its own.
fn focus_holds_pixel(evidence: PixelFocusEvidence) -> bool {
    evidence.hit_reports_focus
        || (evidence.focused_covers_point
            && (evidence.focused_within_hit || evidence.focused_is_text_input))
}

/// Whether `[x, y, width, height]` (screen coordinates, top-left origin)
/// contains the point. A degenerate rect never contains anything, so an app
/// reporting a zero-sized focused element escalates rather than false-confirms.
fn point_within_rect([rx, ry, rw, rh]: [f64; 4], x: f64, y: f64) -> bool {
    rw > 0.0 && rh > 0.0 && x >= rx && x < rx + rw && y >= ry && y < ry + rh
}

/// Default long-edge cap for screenshots; see [`DriverConfig::max_image_dimension`].
pub const DEFAULT_MAX_IMAGE_DIMENSION: u32 = 1366;

/// Runtime-mutable driver configuration persisted across calls within a session.
pub struct DriverConfig {
    /// Max screenshot dimension (0 = no limit). Applied during screenshot/zoom:
    /// the long edge is downscaled to this before encoding.
    ///
    /// Default 1366. High-resolution Claude models read images up to 2576 px
    /// at ~w*h/750 tokens each, so a 1568x882 capture costs ~1.8k tokens and a
    /// 1366x768 one ~1.4k; Anthropic's computer-use guidance names 1366x768 as
    /// a lower-cost size with strong performance. Callers that need more
    /// detail use `zoom` or a per-call/session `max_image_dimension`.
    pub max_image_dimension: u32,
}

impl Default for DriverConfig {
    fn default() -> Self {
        Self {
            max_image_dimension: DEFAULT_MAX_IMAGE_DIMENSION,
        }
    }
}

/// Path to the persistent JSON config file shared by the CLI and MCP session.
pub fn config_file_path() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    std::path::PathBuf::from(format!("{home}/.cua-driver/config.json"))
}

/// Load `DriverConfig` from `~/.cua-driver/config.json`, falling back to
/// defaults for any missing or unrecognised keys.  Called at MCP startup so
/// that `cua-driver config set capture_mode vision` (CLI) carries over into
/// the next MCP session without requiring a per-call `set_config`.
pub fn load_driver_config() -> DriverConfig {
    let mut cfg = DriverConfig::default();
    let path = config_file_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(_) => return cfg, // no file yet — use defaults
    };
    let json: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return cfg, // malformed file — use defaults
    };
    // `capture_mode` is per-call now; old on-disk `capture_mode` and
    // `capture_scope` keys are intentionally inert.
    if let Some(v) = json.get("max_image_dimension").and_then(|v| v.as_u64()) {
        if let Ok(v32) = u32::try_from(v) {
            cfg.max_image_dimension = v32;
        }
    }
    cua_driver_core::walk_defaults::load_active(get_window_state::WALK_LIMITS);
    cfg
}

/// Convert native pixels from `get_desktop_state` into logical points.
pub fn desktop_screenshot_point(x: f64, y: f64) -> Option<(f64, f64)> {
    let (_, _, ratio) = get_screen_size::main_screen_size()?;
    Some((x / ratio, y / ratio))
}

fn desktop_click_point<C, B>(
    capture_id: Option<&str>,
    convert: C,
    bound: B,
) -> Result<Option<(f64, f64)>, ToolResult>
where
    C: FnOnce() -> Option<(f64, f64)>,
    B: FnOnce(&str) -> Result<(f64, f64), ToolResult>,
{
    match capture_id {
        Some(id) => bound(id).map(Some),
        None => Ok(convert()),
    }
}

async fn dispatch_desktop_points<const N: usize, F, Fut>(
    tool: &str,
    converted: [Option<(f64, f64)>; N],
    dispatch: F,
) -> ToolResult
where
    F: FnOnce([(f64, f64); N]) -> Fut,
    Fut: std::future::Future<Output = ToolResult>,
{
    let mut points = [(0.0, 0.0); N];
    for (point, converted) in points.iter_mut().zip(converted) {
        let Some(converted) = converted else {
            return pre_dispatch_refusal(
                "desktop_scale_unavailable",
                format!("{tool}: desktop backing scale unavailable; no input was sent."),
            );
        };
        *point = converted;
    }
    dispatch(points).await
}

/// Persist a single key/value pair to `~/.cua-driver/config.json`.
/// Merges with any existing file contents so other keys are preserved.
/// Returns `Err` if the directory cannot be created or the file cannot be written.
pub fn write_driver_config_key(key: &str, value: &serde_json::Value) -> Result<(), String> {
    let path = config_file_path();
    let mut json: serde_json::Value = path
        .exists()
        .then(|| std::fs::read_to_string(&path).ok())
        .flatten()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    json[key] = value.clone();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let body = serde_json::to_string_pretty(&json).map_err(|e| e.to_string())?;
    std::fs::write(&path, body).map_err(|e| e.to_string())?;
    Ok(())
}

/// Per-session config overrides layered over the global persisted `DriverConfig`.
///
/// The cua-driver daemon is one shared process: every `cua-driver mcp` proxy
/// connects to it and shares its `ToolState`. `DriverConfig` is therefore
/// multi-tenant AND persisted to disk — so without session scoping, session A's
/// `set_config capture_mode=vision` clobbers session B's value and flips the
/// on-disk default under everyone. These overrides fix that: a named MCP session
/// gets an in-memory, non-persisted override keyed by its `_session_id`; the
/// anonymous session (CLI / one-shot `call`) still writes the shared global +
/// disk. `None` fields mean "fall through to the global layer".
#[derive(Clone, Default)]
pub struct ConfigOverrides {
    pub max_image_dimension: Option<u32>,
}

/// Thread-safe map of `session_id` → `ConfigOverrides`, mirroring
/// `CursorRegistry`'s registry shape. Cleared per session on `session_end`.
pub struct SessionConfigRegistry {
    inner: std::sync::Mutex<HashMap<String, ConfigOverrides>>,
}

impl SessionConfigRegistry {
    pub fn new() -> Self {
        Self {
            inner: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Merge `delta` into `session`'s overrides (only the `Some` fields of
    /// `delta` overwrite; existing overrides for unset fields are preserved).
    pub fn set(&self, session: &str, delta: ConfigOverrides) {
        // Write-boundary resurrection guard: keyed by session_id, so an
        // in-flight set_config that lands AFTER session_end (passed the dispatch
        // gate, then the proxy died and the reaper cleared this session's
        // overrides) must NOT re-create the entry — it would be invisible and
        // never reaped again. `fire_session_end` marks ENDED_SESSIONS *before*
        // running the config-clear hook, so this check is authoritative.
        if cua_driver_core::session::is_session_ended(session) {
            return;
        }
        let mut map = self.inner.lock().unwrap();
        let entry = map.entry(session.to_owned()).or_default();
        if delta.max_image_dimension.is_some() {
            entry.max_image_dimension = delta.max_image_dimension;
        }
    }

    /// Resolve the effective `max_image_dimension` for `session`, layering its
    /// override over the global `DriverConfig`. `session = None` (anonymous)
    /// returns the global value verbatim.
    pub fn effective_max_image_dimension(
        &self,
        session: Option<&str>,
        global: &DriverConfig,
    ) -> u32 {
        let ov = session.and_then(|s| self.inner.lock().unwrap().get(s).cloned());
        match ov {
            Some(ov) => ov.max_image_dimension.unwrap_or(global.max_image_dimension),
            None => global.max_image_dimension,
        }
    }

    /// Drop `session`'s overrides. No-op for an unknown id (so `session_end`
    /// for an anonymous / never-set session is harmless).
    pub fn clear(&self, session: &str) {
        self.inner.lock().unwrap().remove(session);
    }
}

impl Default for SessionConfigRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Shared state passed to all tools.
pub struct ToolState {
    pub snapshots: Arc<Snapshots>,
    pub cursor_registry: Arc<CursorRegistry>,
    pub(crate) capture_bindings: Arc<capture_binding::MacCaptureBindings>,
    /// The runtime registry's fast-path guard store.
    pub(crate) guard_store: Arc<cua_driver_core::fast_path::store::GuardStore>,
    /// Global, disk-persisted config — the base layer and the only one the
    /// anonymous session / CLI writes.
    pub config: Arc<std::sync::RwLock<DriverConfig>>,
    /// Per-MCP-session in-memory config overrides layered over `config`.
    pub session_config: Arc<SessionConfigRegistry>,
    /// Open CDP connections, one per port, reused across `insert_text` /
    /// `type_keystrokes` calls instead of reconnecting fresh every time —
    /// see `CdpSessionCache` for why (Chrome's "allow remote debugging"
    /// popup fires on every new connection, not once per session).
    pub cdp_sessions: Arc<crate::browser::CdpSessionCache>,
    /// Whether the runtime owner installed the AppKit main-thread cursor
    /// overlay facility. Imported SDK runtimes deliberately leave this false;
    /// explicit cursor-overlay methods must refuse instead of reporting a
    /// successful no-op.
    pub cursor_overlay_available: bool,
    /// Direct and embedded hosts own TCC request UX. Their runtime may inspect
    /// permission state but must not raise Cua-owned prompts.
    pub host_owns_permission_ux: bool,
    /// Advisory host identity for permission diagnostics only.
    pub host_bundle_id: Option<String>,
}

impl Default for ToolState {
    fn default() -> Self {
        Self::new(false, false, None)
    }
}

impl ToolState {
    fn new(
        cursor_overlay_available: bool,
        host_owns_permission_ux: bool,
        host_bundle_id: Option<String>,
    ) -> Self {
        Self::new_with_runtime_services(
            Arc::new(cua_driver_core::capture_runtime::CaptureService::default()),
            Arc::new(cua_driver_core::fast_path::store::GuardStore::new()),
            cursor_overlay_available,
            host_owns_permission_ux,
            host_bundle_id,
        )
    }

    fn new_with_runtime_services(
        capture_service: Arc<cua_driver_core::capture_runtime::CaptureService>,
        guard_store: Arc<cua_driver_core::fast_path::store::GuardStore>,
        cursor_overlay_available: bool,
        host_owns_permission_ux: bool,
        host_bundle_id: Option<String>,
    ) -> Self {
        Self {
            snapshots: Arc::new(Snapshots::new()),
            cursor_registry: Arc::new(CursorRegistry::new()),
            capture_bindings: Arc::new(capture_binding::MacCaptureBindings::new(capture_service)),
            guard_store,
            // Load persisted config from ~/.cua-driver/config.json so that
            // `cua-driver config set` changes carry over into MCP sessions.
            config: Arc::new(std::sync::RwLock::new(load_driver_config())),
            session_config: Arc::new(SessionConfigRegistry::new()),
            cdp_sessions: Arc::new(crate::browser::CdpSessionCache::new()),
            cursor_overlay_available,
            host_owns_permission_ux,
            host_bundle_id,
        }
    }
}

/// The target pid of an element-addressable call. An explicit `pid` wins; a
/// call that carries only an `element_token` takes the pid the token was
/// minted for, as the schemas promise ("the token carries it"). A pid that
/// draws a system security or consent prompt is refused: its windows are the
/// user's to answer.
pub(super) fn target_pid(
    state: &ToolState,
    args: &serde_json::Value,
) -> Result<i32, cua_driver_core::protocol::ToolResult> {
    use cua_driver_core::tool_args::ArgsExt;
    let pid = if args.get("pid").is_some_and(|pid| !pid.is_null()) {
        Some(args.require_i32("pid")?)
    } else {
        state.snapshots.pid_for_token(args)
    };
    if let Some(pid) = pid {
        crate::security_prompt::refuse_pid(
            cua_driver_core::security_prompt::PromptInput::from_args(args),
            pid,
        )?;
        return Ok(pid);
    }
    if args
        .get("element_token")
        .is_some_and(|token| !token.is_null())
    {
        // The token is gone, but a recently retired snapshot still says whose
        // it was, so the refusal can name what is current for that process.
        return Err(cua_driver_core::element_token::stale_token_without_pid(
            state.snapshots.token_owner(args),
        ));
    }
    Err(invalid_arguments(
        "Missing required integer field: pid. Pass pid, or pass an element_token from the \
         current get_window_state (a token names its own pid).",
    ))
}

pub(super) fn screenshot_scale(
    state: &ToolState,
    args: &serde_json::Value,
    pid: i32,
    window_id: Option<u32>,
) -> Result<f64, cua_driver_core::protocol::ToolResult> {
    state
        .snapshots
        .screenshot_scale(pid, window_id.map(u64::from), args)
}

/// The window-local native-pixel point a pixel action at (x, y) lands on:
/// (x, y) are pixels of the session's latest screenshot of the window, which
/// may be downsized, or of a zoom crop with `from_zoom`. ClickTool and the
/// pixel-focus checks share this so they look at one point.
pub(super) fn window_click_point(
    state: &ToolState,
    args: &serde_json::Value,
    pid: i32,
    window_id: Option<u32>,
    x: f64,
    y: f64,
    from_zoom: bool,
) -> Result<(f64, f64), cua_driver_core::protocol::ToolResult> {
    if from_zoom {
        let zoom = zoom_context(state, args, pid, window_id)?;
        return Ok(zoom.zoom_to_window(x, y));
    }
    let ratio = screenshot_scale(state, args, pid, window_id)?;
    Ok((x * ratio, y * ratio))
}

pub(super) fn zoom_context(
    state: &ToolState,
    args: &serde_json::Value,
    pid: i32,
    window_id: Option<u32>,
) -> Result<ZoomContext, cua_driver_core::protocol::ToolResult> {
    state.snapshots.zoom(
        pid,
        window_id.map(u64::from),
        args.get("_session_id").and_then(serde_json::Value::as_str),
    )
}

pub(crate) fn cursor_overlay_unavailable() -> cua_driver_core::protocol::ToolResult {
    let message = "macOS agent cursor overlay is unavailable: this runtime owner has no certified \
                   AppKit main-thread host adapter or no Window Server graphic-session access; \
                   use a GUI private worker or standalone service for cursor-overlay controls";
    cua_driver_core::protocol::ToolResult::error(message).with_structured(serde_json::json!({
        "status": "refused",
        "refusal": {
            "code": "facility_unavailable",
            "facility": "macos_cursor_overlay",
            "message": message,
        }
    }))
}

fn register_platform_browser_tools(
    registry: &mut latency::Registry<'_>,
    engine: &Arc<cua_driver_core::browser::BrowserEngine>,
) {
    // Register through the platform facade so browser input enters the same
    // admission fence as native input.
    use cua_driver_core::browser::{
        download::BrowserDownloadTool,
        pointer::BrowserPointerTool,
        secret_fill::BrowserFillSecretTool,
        tools::{
            BrowserClickTool, BrowserDialogTool, BrowserKeyTool, BrowserMotionPolicyTool,
            BrowserNavigateTool, BrowserPrepareTool, BrowserSelectTool, BrowserSetInputFilesTool,
            BrowserTypeTool, GetBrowserStateTool,
        },
    };
    registry.register(Box::new(GetBrowserStateTool::new(engine.clone())));
    registry.register(Box::new(BrowserPrepareTool::new(engine.clone())));
    registry.register(Box::new(BrowserNavigateTool::new(engine.clone())));
    registry.register(Box::new(BrowserMotionPolicyTool::new(engine.clone())));
    registry.register(Box::new(BrowserClickTool::new(engine.clone())));
    registry.register(Box::new(BrowserTypeTool::new(engine.clone())));
    registry.register(Box::new(BrowserKeyTool::new(engine.clone())));
    registry.register(Box::new(BrowserSelectTool::new(engine.clone())));
    registry.register(Box::new(BrowserDialogTool::new(engine.clone())));
    registry.register(Box::new(BrowserSetInputFilesTool::new(engine.clone())));
    registry.register(Box::new(BrowserDownloadTool::new(engine.clone())));
    registry.register(Box::new(BrowserPointerTool::new(engine.clone())));
    registry.register(Box::new(BrowserFillSecretTool::new(engine.clone())));
    // Desktop observation of a window whose tab holds a filled secret is
    // refused while it holds; see `cua_driver_core::browser::secret_fence`.
    registry.attach_browser_engine(engine);
}

#[cfg(test)]
mod browser_registration_tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn platform_browser_registration_matches_core_tool_set() {
        let mut core = ToolRegistry::new();
        let engine = cua_driver_core::browser::BrowserEngine::new_with_runtime_services(
            Arc::new(crate::browser::MacOsBrowserPlatform::new(Arc::new(
                CursorRegistry::new(),
            ))),
            core.approval_broker(),
            core.protected_resource_ownership(),
        );
        cua_driver_core::browser::register_browser_tools(&engine, &mut core);
        let mut platform = ToolRegistry::new();
        register_platform_browser_tools(&mut latency::Registry::new(&mut platform), &engine);
        let expected: BTreeSet<_> = core.tool_names().collect();
        let actual: BTreeSet<_> = platform.tool_names().collect();
        assert_eq!(actual, expected);
        let missing_admission: Vec<_> = core
            .iter_defs()
            .filter(|(name, def)| !def.read_only && !pixel_restore::requires_admission(name))
            .map(|(name, _)| name)
            .collect();
        assert!(
            missing_admission.is_empty(),
            "mutating browser tools lack admission: {missing_admission:?}"
        );
    }
}

/// Register all macOS tools into the registry. `compat=true` swaps the
/// regular `screenshot` tool for the Claude Code computer-use compat
/// variant — same name, stricter args, window-scoped JPEG @ 85% + a text
/// note telling the caller to use pixel-addressed tools.
pub fn register_all(
    registry: &mut ToolRegistry,
    compat: bool,
    cursor_overlay_available: bool,
    host_owns_permission_ux: bool,
    host_bundle_id: Option<String>,
) {
    let registry = &mut latency::Registry::new(registry);
    // Keys or buttons a killed driver left down are released before tools
    // run, or before a later pointer or key action when the person is busy
    // now. The journal directory is normally empty.
    crate::input::held_journal::sweep_if_pending();
    // Desktop-scope pointer tools check where every point lands
    // (desktop_pointer_guard) and desktop-scope keys check the frontmost app.
    cua_driver_core::browser::protection::declare_desktop_point_guard();
    let state = Arc::new(ToolState::new_with_runtime_services(
        registry.capture_service(),
        registry.guard_store(),
        cursor_overlay_available,
        host_owns_permission_ux,
        host_bundle_id,
    ));
    {
        let state = state.clone();
        registry.set_token_window_resolver(Arc::new(move |args| {
            state.snapshots.window_for_token(args)
        }));
    }
    let cursor_outcome_reader = {
        let cursor_registry = state.cursor_registry.clone();
        cua_driver_core::session::register_scoped_cursor_outcome_reader(std::sync::Arc::new(
            move |session_id| {
                let state = cursor_registry.get(session_id);
                let motion_customized = state.is_some()
                    && crate::cursor::overlay::current_motion(session_id)
                        != cursor_overlay::MotionConfig::default();
                let active_cursor_count = cursor_registry
                    .all_states()
                    .iter()
                    .filter(|state| state.config.cursor_id != "default")
                    .count()
                    .max(1);
                match state {
                    Some(state) => cua_driver_core::session::bounded_cursor_outcome(
                        true,
                        state.config.enabled,
                        crate::cursor::overlay::is_visible_for_session(session_id),
                        Some(state.config.theme_id.as_str()),
                        motion_customized,
                        active_cursor_count,
                    ),
                    None => cua_driver_core::session::bounded_cursor_outcome(
                        false,
                        false,
                        false,
                        None,
                        false,
                        active_cursor_count,
                    ),
                }
            },
        ))
    };
    registry.retain_cursor_outcome_reader(cursor_outcome_reader);
    if let Some(runtime_scope) = cua_driver_core::tool::current_dispatch_runtime_scope() {
        let prefix = format!("__cua_runtime_{runtime_scope}:");
        let cursor_registry = state.cursor_registry.clone();
        let capture_bindings = state.capture_bindings.clone();
        registry.retain_runtime_cleanup(move || {
            capture_bindings.retire_runtime();
            for cursor in cursor_registry
                .all_states()
                .into_iter()
                .filter(|cursor| cursor.config.cursor_id.starts_with(&prefix))
            {
                cursor_registry.remove(&cursor.config.cursor_id);
                crate::cursor::overlay::remove_cursor(cursor.config.cursor_id);
            }
        });
    }
    // Share the element cache with the recording-hook layer so it can
    // resolve element_index → window-local screenshot coords for click.png.
    cua_driver_core::snapshot_store::register_runtime_store(&state.snapshots);
    crate::recording_hooks::install();

    // Drop a disconnecting session's config overrides + owned cursor on
    // `session_end`. The daemon fans the session id out to this hook;
    // recording ownership is handled separately on the core RecordingSession.
    {
        let session_config = state.session_config.clone();
        let snapshots = state.snapshots.clone();
        let cursor_registry = state.cursor_registry.clone();
        let capture_bindings = state.capture_bindings.clone();
        let registration =
            cua_driver_core::session::register_scoped_session_end_hook(move |session_id| {
                session_config.clear(session_id);
                snapshots.retire_session_screenshots(session_id);
                capture_bindings.retire_session(session_id);
                menu_bar_extras::end_session(session_id);
                crate::ax::exact_target::end_context_menu_session(session_id);
                // Per-session agent cursor: the session_id is the cursor key when
                // the caller gave no explicit cursor_id, so dropping it here both
                // prunes the metadata registry and stops the overlay painting that
                // session's cursor. Both paths guard "default" so the anonymous /
                // one-shot cursor survives. Anonymous sessions that never created a
                // cursor are a harmless no-op.
                cursor_registry.remove(session_id);
                crate::cursor::overlay::remove_cursor(session_id.to_owned());
                // A window the session left key inside a background app is
                // let go with it (end_session or a closed transport).
                crate::input::skylight::release_primed_keys_on_session_end(
                    cua_driver_core::session::active_session_count(),
                );
            });
        registry.retain_session_end_hook(registration);
        let revive_registration =
            cua_driver_core::session::register_scoped_session_revive_hook(move |session_id| {
                menu_bar_extras::revive_session(session_id);
                crate::ax::exact_target::revive_context_menu_session(session_id);
                crate::cursor::overlay::revive_cursor(session_id.to_owned());
            });
        registry.retain_session_revive_hook(revive_registration);
    }

    registry.register(Box::new(list_apps::ListAppsTool));
    registry.register(Box::new(list_windows::ListWindowsTool));
    registry.register(Box::new(get_window_state::GetWindowStateTool::new(
        state.clone(),
    )));
    registry.register(Box::new(
        cua_driver_core::expectation::VerifyStateTool::new(Arc::new(
            cua_driver_core::expectation::ToolObservationProvider::new(
                Arc::new(list_windows::ListWindowsTool),
                Arc::new(get_window_state::GetWindowStateTool::new(state.clone())),
            ),
        )),
    ));
    registry.register(Box::new(launch_app::LaunchAppTool));
    registry.register(Box::new(kill_app::KillAppTool));
    let pid_window_candidates: WindowTargetCandidates = Arc::new(pid_window_target_candidates);
    registry.register(pid_window_guarded(
        bring_to_front::BringToFrontTool,
        &pid_window_candidates,
    ));
    registry.register(Box::new(set_window_frame::SetWindowFrameTool));
    registry.register(Box::new(invoke_menu::InvokeMenuTool));
    registry.register(Box::new(menu_bar_extras::MenuBarExtrasTool));
    registry.register(pid_window_guarded(
        click::ClickTool::new(state.clone()),
        &pid_window_candidates,
    ));
    registry.register(pid_window_guarded(
        double_click::DoubleClickTool::new(state.clone()),
        &pid_window_candidates,
    ));
    registry.register(pid_window_guarded(
        right_click::RightClickTool::new(state.clone()),
        &pid_window_candidates,
    ));
    registry.register(pid_window_guarded(
        drag::DragTool::new(state.clone()),
        &pid_window_candidates,
    ));
    registry.register(pid_keyboard_guarded(
        type_text::TypeTextTool::new(state.clone()),
        &pid_window_candidates,
    ));
    registry.register(keyboard_tool(
        press_key::PressKeyTool::new(state.clone()),
        &pid_window_candidates,
        |args| press_key::requested_key(args).err(),
    ));
    registry.register(keyboard_tool(
        hotkey::HotkeyTool::new(state.clone()),
        &pid_window_candidates,
        |args| hotkey::requested_hotkey(args).err(),
    ));
    registry.register(pid_window_guarded(
        set_value::SetValueTool::new(state.clone()),
        &pid_window_candidates,
    ));
    registry.register(pid_window_guarded(
        select_text::SelectTextTool::new(state.clone()),
        &pid_window_candidates,
    ));
    registry.register(pid_window_guarded(
        scroll::ScrollTool::new(state.clone()),
        &pid_window_candidates,
    ));
    cua_driver_core::clipboard::register_clipboard_tools(
        registry,
        Arc::new(clipboard::MacosClipboard::new()),
    );
    // The standalone `screenshot` tool was removed in #1692. Window capture
    // now comes from `get_window_state` (tree plus screenshot by default), while
    // `get_desktop_state` handles explicit full-display capture. `capture_mode`
    // is deprecated and ignored. `compat` no longer gates a tool swap here.
    let _ = compat;
    registry.register(Box::new(get_screen_size::GetScreenSizeTool));
    registry.register(Box::new(get_desktop_state::GetDesktopStateTool::new(
        state.clone(),
    )));
    registry.register(Box::new(get_cursor_position::GetCursorPositionTool));
    registry.register(Box::new(move_cursor::MoveCursorTool::new(state.clone())));
    registry.register(Box::new(cursor_tools::SetAgentCursorEnabledTool::new(
        state.clone(),
    )));
    registry.register(Box::new(cursor_tools::SetAgentCursorMotionTool::new(
        state.clone(),
    )));
    registry.register(Box::new(cursor_tools::SetAgentCursorThemeTool::new(
        state.clone(),
    )));
    registry.register(Box::new(cursor_tools::SetAgentCursorBadgeTool::new(
        state.clone(),
    )));
    registry.register(Box::new(cursor_tools::GetAgentCursorStateTool::new(
        state.clone(),
    )));
    registry.register(Box::new(check_permissions::CheckPermissionsTool::new(
        state.clone(),
    )));
    // `health_report` — single-call end-to-end diagnostics. Stable
    // schema_version="1" contract aimed at downstream consumers who must
    // not have to know cua-driver internals. Provider is platform-specific; tool plumbing is in
    // `cua_driver_core::health_report`.
    registry.register(Box::new(
        cua_driver_core::health_report::HealthReportTool::new(Arc::new(
            health_report::MacosHealthProvider,
        )),
    ));
    registry.register(Box::new(get_config::GetConfigTool::new(state.clone())));
    registry.register(Box::new(set_config::SetConfigTool::new(state.clone())));
    registry.register(Box::new(
        get_accessibility_tree::GetAccessibilityTreeTool::new(state.clone()),
    ));
    registry.register(Box::new(zoom::ZoomTool {
        state: state.clone(),
    }));
    // Cross-platform `page` tool definition lives in mcp-server; macOS plugs in
    // its Apple-Events / CDP / AX-tree backend here.
    registry.register(Box::new(cua_driver_core::page::PageTool::new(Arc::new(
        page::MacOsPageBackend::new(state.clone()),
    ))));
    let browser_engine = cua_driver_core::browser::BrowserEngine::new_with_runtime_services(
        Arc::new(crate::browser::MacOsBrowserPlatform::new(
            state.cursor_registry.clone(),
        )),
        registry.approval_broker(),
        registry.protected_resource_ownership(),
    );
    register_platform_browser_tools(registry, &browser_engine);
    // Recording / replay + session-lifecycle tools are platform-independent.
    registry.register_recording_tools();
    registry.register_session_tools();
}

#[cfg(test)]
mod open_menu_refusal_tests {
    use super::{background_refusal_result, decide_with_open_menu};
    use cua_driver_core::background_input::{
        decide_background_input, BackgroundAction, BackgroundInputDecision, BackgroundTargetFacts,
        ElementAncestry, ExactWindowTarget, WindowServerOwnership,
    };

    const TARGET: ExactWindowTarget = ExactWindowTarget {
        pid: 42,
        window_id: 7,
    };
    const ACTIONS: [BackgroundAction; 4] = [
        BackgroundAction::AxSemantic,
        BackgroundAction::WindowPointer,
        BackgroundAction::InsertText,
        BackgroundAction::GenericKey,
    ];

    fn facts(element: ElementAncestry, screen_locked: bool) -> BackgroundTargetFacts {
        BackgroundTargetFacts {
            window_server: WindowServerOwnership::SamePid,
            ax_window_present: true,
            target_minimized: Some(false),
            app_hidden: Some(false),
            competing_keyboard_destinations: 0,
            element,
            screen_locked,
            locked_on_screen_siblings: None,
        }
    }

    #[test]
    fn an_open_parentless_menu_recommends_foreground() {
        let decision = decide_with_open_menu(
            TARGET,
            &facts(ElementAncestry::Unproven, false),
            BackgroundAction::AxSemantic,
            true,
        );
        let BackgroundInputDecision::Refuse(refusal) = decision else {
            panic!("an unproven element must stay refused, got {decision:?}");
        };
        let result = background_refusal_result(42, 7, &refusal);
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "element_outside_target_window");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["escalation"]["recommended"], "foreground");
        let reason = structured["reason"].as_str().unwrap();
        assert!(reason.contains("take a fresh get_window_state snapshot"));
        assert!(reason.contains("a menu of this app is still on screen"));
        assert!(reason.contains("delivery_mode \"foreground\""));
    }

    #[test]
    fn admission_and_other_refusals_are_unchanged() {
        for element in [
            ElementAncestry::NotAddressed,
            ElementAncestry::ProvenDescendant,
            ElementAncestry::ProvenSemanticOnly,
            ElementAncestry::OutsideTargetWindow,
            ElementAncestry::Unproven,
        ] {
            for screen_locked in [false, true] {
                let facts = facts(element, screen_locked);
                for action in ACTIONS {
                    let plain = decide_background_input(TARGET, &facts, action);
                    let closed = decide_with_open_menu(TARGET, &facts, action, false);
                    assert_eq!(closed, plain, "{element:?} {action:?}");
                    let open = decide_with_open_menu(TARGET, &facts, action, true);
                    assert_eq!(
                        open.is_execute(),
                        plain.is_execute(),
                        "{element:?} {action:?}"
                    );
                    if screen_locked {
                        assert_eq!(open, plain, "screen_locked keeps its refusal");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod registry_surface_tests {
    use super::*;

    fn names(compat: bool) -> Vec<String> {
        let mut registry = ToolRegistry::new();
        register_all(&mut registry, compat, false, false, None);
        registry.tool_names().map(str::to_owned).collect()
    }

    #[test]
    fn default_and_legacy_compat_surfaces_have_no_screenshot_tool() {
        let default = names(false);
        let compat = names(true);
        assert!(!default.iter().any(|name| name == "screenshot"));
        assert!(!compat.iter().any(|name| name == "screenshot"));
        assert_eq!(
            default, compat,
            "legacy compat flag must remain surface-neutral"
        );
    }
}

#[cfg(test)]
mod session_config_guard_tests {
    use super::*;
    use cua_driver_core::session::fire_session_end;

    fn overrides(max_dim: u32) -> ConfigOverrides {
        ConfigOverrides {
            max_image_dimension: Some(max_dim),
        }
    }

    #[test]
    fn ended_session_config_set_is_noop() {
        // THE FIX (config side): an ended session id keys the overrides map, so
        // an in-flight set_config after session_end must not re-create the entry
        // the reaper's clear hook removed. effective then falls back to global.
        let reg = SessionConfigRegistry::new();
        let global = DriverConfig::default();
        let sid = "wb-config-ended-Q9R8S7";
        fire_session_end(sid);
        assert!(cua_driver_core::session::is_session_ended(sid));

        reg.set(sid, overrides(800));
        let dim = reg.effective_max_image_dimension(Some(sid), &global);
        assert_eq!(
            dim, global.max_image_dimension,
            "ended session must not get an override entry"
        );
    }

    #[test]
    fn live_session_config_set_takes_effect() {
        let reg = SessionConfigRegistry::new();
        let global = DriverConfig::default();
        let sid = "wb-config-live-T1U2V3";
        assert!(!cua_driver_core::session::is_session_ended(sid));
        reg.set(sid, overrides(800));
        let dim = reg.effective_max_image_dimension(Some(sid), &global);
        assert_eq!(dim, 800, "live session override must apply");
    }
}

/// Input addressed to a process that draws a security prompt is refused
/// before the tool does anything else, in every mode but unrestricted.
/// Removing the pid guard from any of these routes fails here.
#[cfg(test)]
mod security_prompt_target_tests {
    use super::*;
    use crate::security_prompt::fixture::{PromptShown, PROMPT_PID};
    use cua_driver_core::security_prompt::{ALLOW_ARG, SECURITY_PROMPT_PROTECTED};
    use cua_driver_core::tool::Tool;

    fn tools() -> Vec<(&'static str, Box<dyn Tool>, serde_json::Value)> {
        let state = Arc::new(ToolState::new(false, false, None));
        let pid = PROMPT_PID;
        vec![
            (
                "click",
                Box::new(click::ClickTool::new(state.clone())),
                serde_json::json!({"pid": pid, "window_id": 1, "x": 5, "y": 5}),
            ),
            (
                "double_click",
                Box::new(double_click::DoubleClickTool::new(state.clone())),
                serde_json::json!({"pid": pid, "window_id": 1, "x": 5, "y": 5}),
            ),
            (
                "right_click",
                Box::new(right_click::RightClickTool::new(state.clone())),
                serde_json::json!({"pid": pid, "window_id": 1, "x": 5, "y": 5}),
            ),
            (
                "scroll",
                Box::new(scroll::ScrollTool::new(state.clone())),
                serde_json::json!({"pid": pid, "window_id": 1, "direction": "down"}),
            ),
            (
                "drag",
                Box::new(drag::DragTool::new(state.clone())),
                serde_json::json!({"pid": pid, "window_id": 1, "from_x": 1, "from_y": 1, "to_x": 2, "to_y": 2}),
            ),
            (
                "type_text",
                Box::new(type_text::TypeTextTool::new(state.clone())),
                serde_json::json!({"pid": pid, "window_id": 1, "text": "x"}),
            ),
            (
                "press_key",
                Box::new(press_key::PressKeyTool::new(state.clone())),
                serde_json::json!({"pid": pid, "window_id": 1, "key": "return"}),
            ),
            (
                "hotkey",
                Box::new(hotkey::HotkeyTool::new(state.clone())),
                serde_json::json!({"pid": pid, "window_id": 1, "keys": ["cmd", "a"]}),
            ),
            (
                "set_value",
                Box::new(set_value::SetValueTool::new(state.clone())),
                serde_json::json!({"pid": pid, "window_id": 1, "element_index": 0, "value": "x"}),
            ),
            (
                "invoke_menu",
                Box::new(invoke_menu::InvokeMenuTool),
                serde_json::json!({"pid": pid, "window_id": 1, "path": ["File", "Close"]}),
            ),
        ]
    }

    fn code(result: &cua_driver_core::protocol::ToolResult) -> Option<String> {
        let structured = result.structured_content.as_ref()?;
        structured
            .pointer("/refusal/code")
            .or_else(|| structured.get("code"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    }

    #[tokio::test]
    async fn input_addressed_to_a_prompt_owner_is_refused() {
        let _prompt = PromptShown::start();
        for (name, tool, args) in tools() {
            let result = tool.invoke(args).await;
            assert_eq!(result.is_error, Some(true), "{name}");
            assert_eq!(
                code(&result).as_deref(),
                Some(SECURITY_PROMPT_PROTECTED),
                "{name}: {result:?}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "live: reads HID idle time, accessibility IPC, SkyLight, window list, session state, NSRunningApplication and posts to a dead pid; runs alone in the macOS live lane"]
    async fn unrestricted_mode_lets_the_call_past_the_prompt_guard() {
        let _prompt = PromptShown::start();
        for (name, tool, mut args) in tools() {
            args[ALLOW_ARG] = serde_json::json!(true);
            let result = tool.invoke(args).await;
            // The fixture pid is not a real process, so the call fails later
            // for that reason; it must not fail for the prompt.
            assert_ne!(
                code(&result).as_deref(),
                Some(SECURITY_PROMPT_PROTECTED),
                "{name}: {result:?}"
            );
        }
    }
}

#[cfg(test)]
mod cursor_overlay_facility_tests {
    use super::*;
    use cua_driver_core::tool::Tool;

    fn assert_facility_unavailable(result: cua_driver_core::protocol::ToolResult) {
        assert_eq!(result.is_error, Some(true));
        let refusal = result
            .structured_content
            .and_then(|value| value.get("refusal").cloned())
            .expect("structured refusal");
        assert_eq!(refusal["code"], "facility_unavailable");
        assert_eq!(refusal["facility"], "macos_cursor_overlay");
    }

    #[tokio::test]
    async fn cursor_control_refuses_without_main_thread_host_facility() {
        let state = Arc::new(ToolState::new(false, true, None));
        let result = cursor_tools::SetAgentCursorEnabledTool::new(state)
            .invoke(serde_json::json!({"enabled": true, "session": "test"}))
            .await;
        assert_facility_unavailable(result);
    }

    #[tokio::test]
    async fn window_cursor_move_refuses_without_main_thread_host_facility() {
        let state = Arc::new(ToolState::new(false, true, None));
        let result = move_cursor::MoveCursorTool::new(state)
            .invoke(serde_json::json!({"x": 10, "y": 20, "session": "test"}))
            .await;
        assert_facility_unavailable(result);
    }
}

// RecordingSession lives in cua-driver-core, but its `start()` pulls in the
// macOS cursor sampler (CoreGraphics), so the start-guard test runs here in
// platform-macos where build.rs links the frameworks — the core crate's test
// binary has no CoreGraphics linkage.
#[cfg(test)]
mod pixel_focus_readback_tests {
    use super::{
        focus_holds_pixel, focus_holds_point, pixel_focus_step, pixel_focus_unconfirmed,
        point_within_rect, PixelFocusEvidence, PixelFocusStep,
    };

    /// Review finding: a sibling window's focused field overlapping the point
    /// does not confirm focus in the requested window.
    #[test]
    fn only_the_requested_windows_focus_confirms() {
        let field = Some([100.0, 100.0, 200.0, 30.0]);
        assert!(focus_holds_point(Some(9), 9, field, 150.0, 110.0));
        assert!(!focus_holds_point(Some(8), 9, field, 150.0, 110.0));
        assert!(!focus_holds_point(None, 9, field, 150.0, 110.0));
        assert!(!focus_holds_point(Some(9), 9, None, 150.0, 110.0));
    }

    /// Review round 2: the focus checks use the point the click lands on. A
    /// screenshot delivered at half its native size maps (1000, 300) to
    /// (2000, 600), for the click and the read-back alike.
    #[test]
    fn focus_checks_use_the_clicks_window_point() {
        let state = super::ToolState::new(false, true, None);
        state.snapshots.publish_for_session(
            10,
            20,
            crate::ax::snapshot::AxSnapshot::from_nodes(&[]),
            Some("s"),
            Some(2.0),
        );
        let args = serde_json::json!({ "_session_id": "s" });
        let point = super::window_click_point(&state, &args, 10, Some(20), 1000.0, 300.0, false)
            .expect("the session has a screenshot of the window");
        assert_eq!(point, (2000.0, 600.0));
        assert!(
            super::window_click_point(
                &state,
                &serde_json::json!({}),
                10,
                Some(20),
                1.0,
                1.0,
                false
            )
            .is_err(),
            "another session's screenshot is not this call's frame"
        );
    }

    /// DSH-04: a background focus click whose read-back shows focus elsewhere
    /// must not let the keys go out. There is no real-click fallback in the
    /// background, so the call stops there.
    #[test]
    fn background_keys_wait_for_a_confirmed_focus() {
        assert_eq!(pixel_focus_step(Some(true), false), PixelFocusStep::Focused);
        assert_eq!(
            pixel_focus_step(Some(false), false),
            PixelFocusStep::Unconfirmed
        );
        assert_eq!(pixel_focus_step(None, false), PixelFocusStep::ClickFailed);
        assert_eq!(pixel_focus_step(Some(true), true), PixelFocusStep::Focused);
        assert_eq!(
            pixel_focus_step(Some(false), true),
            PixelFocusStep::RealClick
        );
        assert_eq!(pixel_focus_step(None, true), PixelFocusStep::RealClick);
    }

    #[test]
    fn an_unconfirmed_focus_says_no_key_was_sent() {
        let result = pixel_focus_unconfirmed(7, Some(9), 10.0, 20.0);
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.expect("structured refusal");
        assert_eq!(data["code"], "pixel_focus_unconfirmed");
        assert_eq!(data["effect"], "unverifiable");
        assert_eq!(data["keys_sent"], false);
    }

    #[test]
    fn a_focused_container_around_the_point_does_not_hold_it() {
        // Firefox (#5384): the page document has focus and its rect encloses
        // the input at the point, but the input itself is not focused. Typing
        // there would reach the document, not the field.
        assert!(!focus_holds_pixel(PixelFocusEvidence {
            focused_covers_point: true,
            focused_within_hit: false,
            focused_is_text_input: false,
            hit_reports_focus: false,
        }));
    }

    #[test]
    fn the_field_at_the_point_holds_it() {
        let field = PixelFocusEvidence {
            focused_covers_point: true,
            focused_within_hit: true,
            focused_is_text_input: true,
            hit_reports_focus: false,
        };
        assert!(focus_holds_pixel(field));
        // Chromium's omnibox: the hit-test returns an enclosing group.
        assert!(focus_holds_pixel(PixelFocusEvidence {
            focused_is_text_input: false,
            ..field
        }));
        // A text field whose hit-test returns one of its own text runs.
        assert!(focus_holds_pixel(PixelFocusEvidence {
            focused_within_hit: false,
            ..field
        }));
        // Background web content (Tauri): AXFocusedUIElement does not name
        // the DOM control, but the control reports AXFocused.
        assert!(focus_holds_pixel(PixelFocusEvidence {
            focused_covers_point: false,
            focused_within_hit: false,
            focused_is_text_input: false,
            hit_reports_focus: true,
        }));
    }

    #[test]
    fn focus_elsewhere_does_not_hold_the_point() {
        // WhatsApp: focus stayed on the transcript above the clicked composer.
        assert!(!focus_holds_pixel(PixelFocusEvidence {
            focused_covers_point: false,
            focused_within_hit: false,
            focused_is_text_input: true,
            hit_reports_focus: false,
        }));
    }

    #[test]
    fn confirms_a_point_inside_the_focused_element() {
        let composer = [100.0, 800.0, 250.0, 24.0];
        assert!(point_within_rect(composer, 220.0, 812.0));
        assert!(
            point_within_rect(composer, 100.0, 800.0),
            "top-left is inside"
        );
    }

    #[test]
    fn rejects_a_point_outside_the_focused_element() {
        // The WhatsApp case: the click targeted the composer but focus stayed on
        // the transcript above it, so the clicked point is not inside the
        // focused element's rect and the caller must escalate.
        let transcript = [100.0, 100.0, 640.0, 690.0];
        assert!(!point_within_rect(transcript, 220.0, 812.0));
    }

    #[test]
    fn excludes_the_far_edges() {
        let rect = [0.0, 0.0, 10.0, 10.0];
        assert!(!point_within_rect(rect, 10.0, 5.0));
        assert!(!point_within_rect(rect, 5.0, 10.0));
    }

    #[test]
    fn a_degenerate_rect_never_confirms() {
        assert!(!point_within_rect([5.0, 5.0, 0.0, 0.0], 5.0, 5.0));
        assert!(!point_within_rect([5.0, 5.0, -3.0, 10.0], 5.0, 6.0));
    }
}

#[cfg(test)]
mod recording_start_guard_tests {
    use cua_driver_core::recording::{RecordingSession, StopBy};
    use cua_driver_core::session::fire_session_end;

    #[test]
    fn start_refuses_for_ended_session_owner() {
        // THE FIX (recording side): an in-flight start_recording owned by a
        // session that already ended would leak an ffmpeg/SCStream process owned
        // by a dead session that is never reaped. start() must refuse.
        let rec = RecordingSession::new();
        let sid = "wb-recording-ended-W4X5Y6";
        fire_session_end(sid);
        assert!(cua_driver_core::session::is_session_ended(sid));

        let dir = std::env::temp_dir().join("wb-rec-ended");
        let err = rec.start(dir.to_str().unwrap(), false, Some(sid));
        assert!(err.is_err(), "start for an ended session owner must error");
        assert!(
            !rec.current_state().enabled,
            "no recording may start for a dead session"
        );
    }

    #[test]
    #[ignore = "live: reads pointer location; runs alone in the macOS live lane"]
    fn start_succeeds_for_live_session_owner() {
        let rec = RecordingSession::new();
        let sid = "wb-recording-live-Z7A8B9";
        assert!(!cua_driver_core::session::is_session_ended(sid));
        let dir = std::env::temp_dir().join("wb-rec-live");
        // record_video=false avoids spawning ffmpeg in the test.
        let ok = rec.start(dir.to_str().unwrap(), false, Some(sid));
        assert!(ok.is_ok(), "start for a live session owner must succeed");
        assert!(rec.current_state().enabled);
        let _ = rec.stop(StopBy::Owner(sid));
    }

    #[test]
    #[ignore = "live: reads pointer location; runs alone in the macOS live lane"]
    fn start_succeeds_for_anonymous_owner() {
        // owner = None (CLI one-shot / legacy shim) is never gated.
        let rec = RecordingSession::new();
        let dir = std::env::temp_dir().join("wb-rec-anon");
        let ok = rec.start(dir.to_str().unwrap(), false, None);
        assert!(ok.is_ok(), "anonymous start must never be gated");
        assert!(rec.current_state().enabled);
        let _ = rec.stop(StopBy::Anyone);
    }
}

#[cfg(test)]
mod windowserver_refusal_tests {
    use super::*;

    #[test]
    fn refusal_names_the_reason_and_the_app_bundle_daemon() {
        let result = windowserver_connection_refusal(42, Some(7));
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured");
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(structured["reason"], "windowserver_connection_invalid");
        assert_eq!(structured["status"], 1002);
        assert_eq!(structured["window_id"], 7);
        assert!(structured["hint"]
            .as_str()
            .unwrap()
            .contains("cua-driver permissions grant"));
    }
}

#[cfg(test)]
mod arguments_first_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// press_key and hotkey are registered behind a guard that looks up the
    /// pid's windows. An unknown key must be refused for the key before that
    /// lookup, not as a window error that hides it.
    #[tokio::test]
    async fn an_unknown_key_is_refused_before_the_registered_window_lookup() {
        let lookups = Arc::new(AtomicUsize::new(0));
        let counted = lookups.clone();
        let candidates: WindowTargetCandidates = Arc::new(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            Vec::new()
        });
        let state = Arc::new(ToolState::new(false, false, None));
        let tools = [
            (
                keyboard_tool(
                    press_key::PressKeyTool::new(state.clone()),
                    &candidates,
                    |args| press_key::requested_key(args).err(),
                ),
                serde_json::json!({"pid": 123, "key": "notakey"}),
            ),
            (
                keyboard_tool(
                    hotkey::HotkeyTool::new(state.clone()),
                    &candidates,
                    |args| hotkey::requested_hotkey(args).err(),
                ),
                serde_json::json!({"pid": 123, "keys": ["cmd", "notakey"]}),
            ),
        ];
        for (tool, args) in tools {
            let result = tool.invoke(args.clone()).await;
            let structured = result.structured_content.expect("structured refusal");
            assert_eq!(
                structured["code"], "invalid_arguments",
                "{args}: {structured}"
            );
            assert_eq!(lookups.load(Ordering::SeqCst), 0, "{args}");
        }
        // A valid key still goes through the window lookup.
        let press = keyboard_tool(press_key::PressKeyTool::new(state), &candidates, |args| {
            press_key::requested_key(args).err()
        });
        let _ = press
            .invoke(serde_json::json!({"pid": 123, "key": "return"}))
            .await;
        assert_eq!(lookups.load(Ordering::SeqCst), 1);
    }
}

#[cfg(test)]
mod key_restore_tests {
    use super::key_restore_pending_refusal;

    /// A key hand-back still running after 2 s: the action is refused with
    /// nothing sent, instead of fronting or clicking under the hand-back.
    #[test]
    fn a_pending_key_hand_back_refuses_with_nothing_sent() {
        let result = key_restore_pending_refusal("bring_to_front", Some(5), Some(9));
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.expect("structured refusal");
        assert_eq!(data["code"], "key_restore_pending");
        assert_eq!(data["effect"], "refused");
        assert_eq!(data["retryable"], true);
        assert_eq!(data["pid"], 5);
        assert_eq!(data["window_id"], 9);
    }
}

#[cfg(test)]
mod wave400f2_registry_tests {
    use super::*;

    #[test]
    fn new_tools_are_discoverable_with_exact_schemas() {
        let state = Arc::new(ToolState::new(false, true, None));
        let mut registry = cua_driver_core::tool::ToolRegistry::new();
        registry.register(Box::new(select_text::SelectTextTool::new(state)));
        registry.register(Box::new(menu_bar_extras::MenuBarExtrasTool));
        let list = registry.tools_list();
        let tools = list["tools"].as_array().expect("tools array");
        let select = tools
            .iter()
            .find(|tool| tool["name"] == "select_text")
            .expect("select_text");
        for field in ["pid", "window_id", "element_token", "text"] {
            assert!(select["inputSchema"]["required"]
                .as_array()
                .expect("required")
                .contains(&serde_json::json!(field)));
        }
        let extras = tools
            .iter()
            .find(|tool| tool["name"] == "menu_bar_extras")
            .expect("menu_bar_extras");
        assert!(extras["inputSchema"]["properties"]["pid"].is_object());
        assert!(extras["inputSchema"]["properties"]["window_id"].is_null());
    }
}

#[cfg(test)]
mod user_takeover_tests {
    use super::{physical_input_idle_ms, user_takeover_idle};

    /// A foreground refusal for the person's recent input pauses the run with
    /// the notice they see.
    #[test]
    fn a_foreground_refusal_carries_the_human_yield_notice() {
        let refusal =
            super::gate_foreground_physical_idle_with_sample(42, Some(700), Some(120), 1_000)
                .unwrap_err();
        let structured = refusal.structured_content.unwrap();
        assert_eq!(structured["human_yield"]["paused"], true);
        assert_eq!(
            structured["human_yield"]["notice"],
            crate::focus_arbiter::HUMAN_YIELD_NOTICE
        );
        assert_eq!(structured["human_yield"]["idle_ms"], 120);
    }

    /// The gate reads the HID system-state idle clock, which the driver's own
    /// events must not reset: a key it posts to a pid leaves the clock
    /// running. Run by hand on a machine whose user is not typing:
    /// cargo test -p platform-macos --lib driver_input_does_not_reset -- --ignored --nocapture
    #[test]
    #[ignore = "reads the live HID idle clock and posts a key to this process"]
    fn driver_input_does_not_reset_the_physical_idle_clock() {
        let before = physical_input_idle_ms().expect("the idle clock is readable");
        for _ in 0..5 {
            // F12 to this test process: no window, nothing to receive it.
            crate::input::keyboard::press_key(std::process::id() as i32, "f12", &[])
                .expect("the key posts");
        }
        let after = physical_input_idle_ms().expect("the idle clock is readable");
        println!("idle before {before} ms, after five driver keys {after} ms");
        assert!(
            after >= before,
            "the driver's own keys reset the physical idle clock ({before} -> {after} ms)"
        );
    }

    /// Refuse only when the person is in the target app and typed or moved a
    /// moment ago.
    #[test]
    fn the_person_using_the_target_app_is_refused_and_nobody_else() {
        // In the app, input 200 ms ago, threshold 750: refuse.
        assert_eq!(user_takeover_idle(Some(true), Some(200), 750), Some(200));
        // Input long ago: the person is not at the keyboard.
        assert_eq!(user_takeover_idle(Some(true), Some(750), 750), None);
        assert_eq!(user_takeover_idle(Some(true), Some(60_000), 750), None);
        // Another app is in front (the person is elsewhere): never refused,
        // whatever their input.
        assert_eq!(user_takeover_idle(Some(false), Some(10), 750), None);
        // Unreadable front or idle time: nothing is refused on a guess.
        assert_eq!(user_takeover_idle(None, Some(10), 750), None);
        assert_eq!(user_takeover_idle(Some(true), None, 750), None);
        // A zero threshold turns the refusal off.
        assert_eq!(user_takeover_idle(Some(true), Some(0), 0), None);
    }

    #[test]
    fn window_level_collaboration_continues_for_sibling_windows_and_outside_pointer() {
        use super::{
            build_user_interacting_yield, evaluate_window_collaboration,
            WindowCollaborationDecision, WindowCollaborationSample,
        };
        use crate::input::skylight::FrontWindowScope;

        // 1. Different app: always CONTINUE.
        assert_eq!(
            evaluate_window_collaboration(WindowCollaborationSample {
                scope: FrontWindowScope::DifferentApp,
                keyboard_idle_ms: Some(10),
                pointer_idle_ms: Some(10),
                pointer_in_target_window: Some(true),
                threshold_ms: 750,
            }),
            WindowCollaborationDecision::Continue
        );

        // 2. Same app, DIFFERENT focused window, pointer outside target: CONTINUE!
        assert_eq!(
            evaluate_window_collaboration(WindowCollaborationSample {
                scope: FrontWindowScope::DifferentWindow {
                    focused_window_id: 99,
                },
                keyboard_idle_ms: Some(50),
                pointer_idle_ms: Some(40),
                pointer_in_target_window: Some(false),
                threshold_ms: 750,
            }),
            WindowCollaborationDecision::Continue
        );

        // 3. Same app, DIFFERENT focused window, pointer directly INSIDE target window: YIELD!
        assert_eq!(
            evaluate_window_collaboration(WindowCollaborationSample {
                scope: FrontWindowScope::DifferentWindow {
                    focused_window_id: 99,
                },
                keyboard_idle_ms: Some(2_000),
                pointer_idle_ms: Some(80),
                pointer_in_target_window: Some(true),
                threshold_ms: 750,
            }),
            WindowCollaborationDecision::Yield {
                idle_ms: 80,
                window_scope: "same_window_pointer",
            }
        );

        // 4. Same target window frontmost, but recent input is ONLY unrelated mouse
        //    movement outside the target window (e.g. hovering Dock — DF-405): CONTINUE!
        assert_eq!(
            evaluate_window_collaboration(WindowCollaborationSample {
                scope: FrontWindowScope::SameWindow,
                keyboard_idle_ms: Some(5_000),
                pointer_idle_ms: Some(30),
                pointer_in_target_window: Some(false),
                threshold_ms: 750,
            }),
            WindowCollaborationDecision::Continue
        );

        // 5. Same target window frontmost, user actively typing (even if pointer is
        //    outside the window): YIELD!
        assert_eq!(
            evaluate_window_collaboration(WindowCollaborationSample {
                scope: FrontWindowScope::SameWindow,
                keyboard_idle_ms: Some(120),
                pointer_idle_ms: Some(30),
                pointer_in_target_window: Some(false),
                threshold_ms: 750,
            }),
            WindowCollaborationDecision::Yield {
                idle_ms: 120,
                window_scope: "same_window",
            }
        );

        // 6. Same target window frontmost, pointer inside target window: YIELD!
        assert_eq!(
            evaluate_window_collaboration(WindowCollaborationSample {
                scope: FrontWindowScope::SameWindow,
                keyboard_idle_ms: Some(5_000),
                pointer_idle_ms: Some(150),
                pointer_in_target_window: Some(true),
                threshold_ms: 750,
            }),
            WindowCollaborationDecision::Yield {
                idle_ms: 150,
                window_scope: "same_window",
            }
        );

        // 7. Structured human_yield refusal preserves driverCode, frontmost,
        //    window_scope, idle_ms, retry_after_ms without sending mutation.
        let result = build_user_interacting_yield(42, Some(700), 200, 750, "same_window");
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured");
        assert_eq!(structured["code"], "user_interacting");
        assert_eq!(structured["driverCode"], "user_interacting");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
        assert_eq!(structured["frontmost"], true);
        assert_eq!(structured["window_scope"], "same_window");
        assert_eq!(structured["idle_ms"], 200);
        assert_eq!(structured["retry_after_ms"], 550);
        assert_eq!(structured["human_yield"]["paused"], true);
        assert_eq!(structured["human_yield"]["driverCode"], "user_interacting");
        assert_eq!(structured["human_yield"]["frontmost"], true);
        assert_eq!(structured["human_yield"]["window_scope"], "same_window");
        assert_eq!(structured["human_yield"]["idle_ms"], 200);
        assert_eq!(structured["human_yield"]["retry_after_ms"], 550);
    }
}
#[cfg(test)]
mod coordinate_scale_tests {
    use super::*;
    use std::cell::Cell;

    #[tokio::test]
    async fn unknown_scale_refuses_before_dispatch() {
        for tool in ["click", "move_cursor", "drag", "scroll"] {
            let sent = Cell::new(0);
            let counter = &sent;
            let result = dispatch_desktop_points(tool, [None], |_| async move {
                counter.set(counter.get() + 1);
                ToolResult::text("sent")
            })
            .await;
            assert_eq!(sent.get(), 0, "{tool}");
            assert_eq!(result.is_error, Some(true), "{tool}");
            let value = result.structured_content.unwrap();
            assert_eq!(value["effect"], "refused", "{tool}");
            assert_eq!(value["dispatched"], false, "{tool}");
        }
        for converted in [[None, Some((3.0, 4.0))], [Some((1.0, 2.0)), None]] {
            let sent = Cell::new(0);
            let counter = &sent;
            let result = dispatch_desktop_points("drag", converted, |_| async move {
                counter.set(counter.get() + 1);
                ToolResult::text("sent")
            })
            .await;
            assert_eq!(sent.get(), 0);
            let value = result.structured_content.unwrap();
            assert_eq!(value["effect"], "refused");
            assert_eq!(value["dispatched"], false);
        }
    }

    #[tokio::test]
    async fn known_scale_dispatches_and_capture_id_keeps_its_bound_point() {
        for tool in ["click", "move_cursor", "drag", "scroll"] {
            let sent = Cell::new(0);
            let counter = &sent;
            let result = dispatch_desktop_points(tool, [Some((2.0, 3.0))], |points| async move {
                assert_eq!(points, [(2.0, 3.0)]);
                counter.set(counter.get() + 1);
                ToolResult::text("sent")
            })
            .await;
            assert_eq!(sent.get(), 1, "{tool}");
            assert_ne!(result.is_error, Some(true), "{tool}");
        }
        let point = desktop_click_point(
            Some("capture"),
            || panic!("must not query scale"),
            |id| {
                assert_eq!(id, "capture");
                Ok((7.0, 9.0))
            },
        )
        .unwrap();
        let sent = Cell::new(0);
        let counter = &sent;
        let result = dispatch_desktop_points("click", [point], |points| async move {
            assert_eq!(points, [(7.0, 9.0)]);
            counter.set(counter.get() + 1);
            ToolResult::text("sent")
        })
        .await;
        assert_eq!(sent.get(), 1);
        assert_ne!(result.is_error, Some(true));
    }
}

#[cfg(test)]
mod element_disabled_tests {
    use super::*;
    use crate::input::ax_actions::ElementDisabled;

    fn disabled() -> ElementDisabled {
        ElementDisabled {
            action: "set_value".into(),
        }
    }

    #[test]
    fn background_app_refusal_is_coded_and_escalates_to_foreground() {
        let result = disabled_refusal(42, 7, &disabled(), true);
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured");
        assert_eq!(structured["code"], "element_disabled");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["action"], "set_value");
        assert_eq!(structured["window_id"], 7);
        // run_steps' foreground_fallback keys off this field.
        assert_eq!(structured["escalation"]["recommended"], "foreground");
    }

    #[test]
    fn frontmost_app_refusal_does_not_suggest_fronting() {
        let result = disabled_refusal(42, 7, &disabled(), false);
        let structured = result.structured_content.expect("structured");
        assert_eq!(structured["code"], "element_disabled");
        assert!(structured.get("escalation").is_none(), "{structured}");
    }
}

#[cfg(test)]
mod not_delivered_batch_tests {
    use async_trait::async_trait;
    use cua_driver_core::{
        authorization::PermissionMode,
        protocol::ToolResult,
        session_authorization::{SessionAuthorizationRegistry, SessionModeCeiling},
        tool::{Tool, ToolDef, ToolRegistry},
    };
    use serde_json::Value;
    use std::sync::Arc;
    use std::time::Duration;

    /// An action whose AX route provably sent nothing.
    struct UndeliveredAction(ToolDef);

    #[async_trait]
    impl Tool for UndeliveredAction {
        fn def(&self) -> &ToolDef {
            &self.0
        }

        async fn invoke(&self, _args: Value) -> ToolResult {
            let error = anyhow::Error::new(crate::input::ax_actions::ActionNotDelivered {
                code: "action_unavailable",
                message: "AXShowMenu was not delivered; nothing was sent.".into(),
            });
            super::not_delivered_refusal(&error).expect("coded refusal")
        }
    }

    /// wp3c delta review: a `run_steps` step answered by
    /// `not_delivered_refusal` reports `delivery: "not_delivered"`, and the
    /// batch that sent nothing is typed NOT_DELIVERED rather than DELIVERED.
    #[tokio::test]
    async fn a_batch_step_refused_as_not_delivered_counts_as_not_delivered() {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(UndeliveredAction(ToolDef {
            name: "right_click".into(),
            description: "undelivered action".into(),
            input_schema: serde_json::json!({"type": "object", "additionalProperties": true}),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: false,
        })));
        registry.register_session_tools();
        let registry = Arc::new(registry);
        registry.init_self_weak();
        let ceiling = SessionModeCeiling::for_trusted_sessions(
            [PermissionMode::Unrestricted],
            true,
            Duration::from_secs(60),
            Duration::from_secs(30),
        )
        .expect("ceiling");
        let context = SessionAuthorizationRegistry::with_ceiling(ceiling)
            .compatibility_context(PermissionMode::Unrestricted, None)
            .expect("context");

        let batch = registry
            .invoke_with_context(
                "run_steps",
                serde_json::json!({"steps": [
                    {"tool": "right_click", "args": {"pid": 42, "window_id": 7}}
                ]}),
                context,
            )
            .await;
        assert_eq!(batch.is_error, Some(true));
        assert_eq!(
            batch.disposition,
            Some(cua_driver_contract::ErrorDisposition::NOT_DELIVERED),
            "a batch whose only step sent nothing delivered nothing"
        );
        let structured = batch.structured_content.expect("batch structured");
        let step = &structured["steps"][0];
        assert_eq!(step["delivery"], "not_delivered", "{structured}");
        assert_eq!(step["code"], "action_unavailable", "{structured}");
        assert_eq!(step["effect"], "refused", "{structured}");
    }
}
