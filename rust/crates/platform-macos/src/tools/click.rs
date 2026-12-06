// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! click tool — matches the Swift reference ClickTool.swift.
//!
//! Two addressing modes:
//!
//! * **AX path** (`element_token`): performs AXAction on the cached
//!   element. Fires via AX RPC — the target app never needs to be frontmost.
//!   Extra behaviors vs. the naive dispatch:
//!   - AXTextField / AXTextArea inside web content (AXWebArea): wait for DOM focus
//!     (event driven, capped at 800 ms by `CUA_DRIVER_WEBKIT_SETTLE_MS`). Native text inputs return without it.
//!   - AXPopUpButton: appends the list of available options and redirects to set_value.
//!   - AXMenuButton / AXPopUpButton with no menu in the tree: waits (up to 1 s)
//!     until the menu the press opens is, so the next snapshot sees it.
//!   - Advertised-action warning if the element didn't list the requested action.
//!
//! * **Pixel path** (`x`, `y`): synthesises CGEvent mouse clicks and posts them to
//!   the target pid.  `from_zoom=true` translates zoom-crop pixel coordinates back
//!   to full-window space using the most recent `zoom` context stored per-pid.

use crate::goat::action_latency as latency;

use async_trait::async_trait;
use cua_driver_contract::ClickButton;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_legacy_click_input,
};
use serde_json::Value;
use std::sync::Arc;

use crate::apps;
use crate::ax::bindings::{
    copy_action_names, copy_bool_attr, copy_children, copy_element_attr, copy_string_attr,
    element_at_screen_position, element_screen_rect, kAXErrorFailure, AXUIElementPerformAction,
    AXUIElementRef,
};
use crate::focus_guard;
use crate::window_change_detector::{Changes, WindowChangeDetector};
use core_foundation::base::{CFEqual, CFRelease, CFTypeRef, TCFType};
use cua_driver_core::security_prompt::PromptInput;

use super::pixel_route::PixelClickRoute;
use super::ToolState;

pub(super) fn effective_click_action(action: &str, button: &str) -> String {
    if button == "right" && action == "press" {
        "show_menu".to_owned()
    } else {
        action.to_owned()
    }
}

pub(super) fn click_semantic_intent(
    action: &str,
) -> super::actionability::semantic::SemanticIntent {
    use super::actionability::semantic::SemanticIntent;
    match action {
        "AXPress" => SemanticIntent::Click,
        "AXShowMenu" => SemanticIntent::RightClick,
        "AXOpen" => SemanticIntent::Open,
        _ => SemanticIntent::PerformAction(action.to_owned()),
    }
}

pub(super) async fn dispatch_custom_action<C, P, A, F, T>(
    clock: &(impl cua_driver_core::actionability::Clock + Sync),
    budget: std::time::Duration,
    context: C,
    probe: P,
    perform: A,
) -> Result<T, ToolResult>
where
    C: Sync,
    P: for<'a> FnMut(
            &'a C,
            std::time::Duration,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = cua_driver_core::actionability::ActionabilityReport,
                    > + Send
                    + 'a,
            >,
        > + Send,
    A: FnOnce(C) -> F,
    F: std::future::Future<Output = T>,
{
    super::actionability::dispatch_semantic(clock, budget, context, probe, perform).await
}

/// The completed dispatch path, not proof of focus or the click's effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MiddleClickDelivery {
    BackgroundCgEvent,
    ForegroundAssistedCgEvent,
    ForegroundHid,
}

fn middle_click_result(pid: i32, idx: usize, delivery: MiddleClickDelivery) -> ToolResult {
    let (label, path) = match delivery {
        MiddleClickDelivery::BackgroundCgEvent => ("background CGEvent", "cgevent"),
        MiddleClickDelivery::ForegroundAssistedCgEvent => (
            "CGEvent with foreground assist; activation not verified",
            "cgevent_fg",
        ),
        MiddleClickDelivery::ForegroundHid => ("foreground HID", "cgevent_fg"),
    };
    ToolResult::text(format!(
        "✅ Posted middle-click to pid {pid} at element [{idx}] center \
         ({label}; not driver-verified — confirm via screenshot)."
    ))
    .with_structured(serde_json::json!({
        "path": path, "verified": false, "effect": "unverifiable"
    }))
}
#[derive(Debug)]
struct SheetBlockedTarget;
impl std::fmt::Display for SheetBlockedTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("An attached sheet blocks this element, or its ancestry could not be read. Call get_window_state and target the sheet.")
    }
}
impl std::error::Error for SheetBlockedTarget {}

fn ensure_sheet_target(element: &crate::ax::snapshot::RetainedElement) -> anyhow::Result<()> {
    #[cfg(test)]
    if let Some(blocked) = sheet_test_evidence::get(element.as_ptr()) {
        return dispatch_with_sheet_evidence(blocked, || Ok(()));
    }
    // SAFETY: a RetainedElement holds a +1 reference on a live element.
    unsafe { ensure_sheet_clear(element.as_ptr() as AXUIElementRef) }
}

#[cfg(test)]
pub(super) mod sheet_test_evidence {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    fn entries() -> &'static Mutex<HashMap<usize, Option<bool>>> {
        static ENTRIES: OnceLock<Mutex<HashMap<usize, Option<bool>>>> = OnceLock::new();
        ENTRIES.get_or_init(Default::default)
    }

    pub(super) fn get(element: usize) -> Option<Option<bool>> {
        entries().lock().unwrap().get(&element).copied()
    }

    pub(in crate::tools) struct Registered(usize);

    pub(in crate::tools) fn register(element: usize, blocked: Option<bool>) -> Registered {
        assert!(entries().lock().unwrap().insert(element, blocked).is_none());
        Registered(element)
    }

    impl Drop for Registered {
        fn drop(&mut self) {
            entries().lock().unwrap().remove(&self.0);
        }
    }
}

/// # Safety
/// `element` must be a live AXUIElementRef.
unsafe fn ensure_sheet_clear(element: AXUIElementRef) -> anyhow::Result<()> {
    if crate::ax::exact_target::element_blocked_by_sheet(element) != Some(false) {
        anyhow::bail!(SheetBlockedTarget);
    }
    Ok(())
}

fn dispatch_with_sheet_evidence<T>(
    blocked: Option<bool>,
    dispatch: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    if blocked != Some(false) {
        anyhow::bail!(SheetBlockedTarget);
    }
    dispatch()
}

fn pixel_target_check_failure(error: &crate::input::mouse::TargetCheckFailed) -> ToolResult {
    click_task_failure(format!("{error}; the target click was not sent, but preparation may have sent input. Read fresh state before retrying."))
}

#[cfg(test)]
mod sheet_dispatch_tests {
    #[test]
    fn sheet_appearing_after_admission_blocks_point_ax_dispatch() {
        use super::*;
        use std::cell::Cell;
        let sends = Cell::new(0);
        unsafe {
            // Every operation on this opaque handle is injected below.
            let element = std::ptr::null_mut();
            let admission = Some(false);
            assert_eq!(admission, Some(false));
            for sheet in [Some(true), None] {
                let outcome = ax_press_with_ancestors_with(
                    element,
                    &None,
                    std::process::id() as i32,
                    ClickReads::for_click(false),
                    &|_| vec!["AXPress".into()],
                    &|_, _| {
                        sends.set(sends.get() + 1);
                        crate::ax::bindings::kAXErrorSuccess
                    },
                    &|_| sheet,
                    &|_, _, _| ClickProbe {
                        title: None,
                        toggle: None,
                        selection: None,
                        sheet: None,
                        sheet_press_at: None,
                        scope: ObservationScope::Nothing,
                        hit: None,
                        sensitive_hit: None,
                        idle_before: None,
                        input_from: std::time::Instant::now(),
                        started: std::time::Instant::now(),
                        own_post: None,
                    },
                    &|_| String::new(),
                )
                .unwrap();
                assert!(matches!(outcome, AxPressOutcome::SheetBlocked));
            }
        }
        assert_eq!(sends.get(), 0);
    }

    #[test]
    fn a_blocked_or_unreadable_sheet_never_dispatches_a_point() {
        use std::cell::Cell;
        for blocked in [Some(true), None] {
            let sends = Cell::new(0);
            let result = super::dispatch_with_sheet_evidence(blocked, || {
                sends.set(sends.get() + 1);
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(sends.get(), 0);
        }
        let sends = Cell::new(0);
        super::dispatch_with_sheet_evidence(Some(false), || {
            sends.set(sends.get() + 1);
            Ok(())
        })
        .unwrap();
        assert_eq!(sends.get(), 1);
    }

    #[test]
    fn a_sheet_refusal_after_pointer_preparation_is_unverifiable() {
        let error = crate::input::mouse::TargetCheckFailed {
            events_sent: 2,
            source: anyhow::anyhow!("sheet appeared"),
        };
        let result = super::pixel_target_check_failure(&error);
        assert_eq!(result.structured_content.unwrap()["effect"], "unverifiable");
    }
}

#[derive(Debug)]
struct ObservedIdentityChanged;
impl std::fmt::Display for ObservedIdentityChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(cua_driver_core::element_token::STALE_TOKEN_ERROR)
    }
}
impl std::error::Error for ObservedIdentityChanged {}

fn ensure_observed_identity(element: &crate::ax::snapshot::RetainedElement) -> anyhow::Result<()> {
    if !element.observed_identity_is_current() {
        anyhow::bail!(ObservedIdentityChanged);
    }
    Ok(())
}

fn sheet_refusal() -> ToolResult {
    let message = SheetBlockedTarget.to_string();
    ToolResult::error(&message).with_structured(serde_json::json!({
        "status": "refused", "refusal": { "code": "stale_element_token", "message": message }
    }))
}

fn identity_refusal(foreground: bool) -> ToolResult {
    if foreground {
        return click_task_failure("The target identity changed after foreground activation was attempted; no click was sent, but focus may have changed. Read fresh state before acting again.".into());
    }
    let message = cua_driver_core::element_token::STALE_TOKEN_ERROR;
    ToolResult::error(message).with_structured(serde_json::json!({
        "status": "refused", "refusal": { "code": "stale_element_token", "message": message }
    }))
}

pub struct ClickTool {
    state: Arc<ToolState>,
}

impl ClickTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { state }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

/// Focus posture for the raw pixel transport after AX hit-testing has failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PixelActivationPolicy {
    /// Standard background delivery: suppress activation of the target.
    SuppressTarget,
    /// Left-click with a concrete window: intentionally make the target
    /// AppKit-active without raising it, while suppressing every other app.
    AllowTargetWithoutRaise,
    /// Explicit foreground rung owns its brief activation and restoration.
    ForegroundAssist,
}

#[derive(Clone, Copy, Debug)]
struct SelectionPixelTarget {
    screen_x: f64,
    screen_y: f64,
    window_x: f64,
    window_y: f64,
}

fn selection_pixel_target(
    screen_center: (f64, f64),
    window_origin: (f64, f64),
) -> SelectionPixelTarget {
    SelectionPixelTarget {
        screen_x: screen_center.0,
        screen_y: screen_center.1,
        window_x: screen_center.0 - window_origin.0,
        window_y: screen_center.1 - window_origin.1,
    }
}

/// Resolve the selectable row/item rather than an actionable child such as a
/// selectable NSTextField. A modified click on the child can be consumed as a
/// text interaction without ever reaching the collection's selection model.
fn nearest_selectable_container_center(element_ptr: usize) -> Option<(f64, f64)> {
    use crate::input::ax_actions::{selection_center_with, LiveSelectionOps, SelectionElement};
    let start = unsafe { SelectionElement::retain(element_ptr as AXUIElementRef) };
    selection_center_with(&mut LiveSelectionOps, start)
}

/// A plain click on a row already selected can show no change: nothing is
/// watched. A modified click can toggle the row either way.
fn selection_fallback_scope(before: bool, has_modifiers: bool) -> ObservationScope {
    if has_modifiers || !before {
        ObservationScope::Watch
    } else {
        ObservationScope::Nothing
    }
}

fn selection_readback_confirms(
    before: bool,
    after: bool,
    has_modifiers: bool,
    prior_selected_peers_preserved: bool,
) -> bool {
    if has_modifiers {
        after != before && prior_selected_peers_preserved
    } else {
        // A plain click on a row that was already selected changes nothing
        // the driver can read: it may not have landed at all.
        !before && after
    }
}

const SELECTION_READBACK_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);
const SELECTION_READBACK_POLL: std::time::Duration = std::time::Duration::from_millis(25);
/// How long a menu-opening press waits for its menu to reach the AX tree.
const MENU_OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1000);
/// The longest one AX read of the menu wait may block an unresponsive app.
const MENU_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);

/// Whether `ax_action` on `role` opens a menu that belongs to the element: a
/// SwiftUI `Menu` (AXMenuButton) or an AppKit popup button publishes it beside
/// or under the control. A menu bar item keeps its menu in the tree while
/// closed, and a context menu (AXShowMenu on any other role) belongs to no
/// element, so neither is waited for.
fn opens_menu(ax_action: &str, role: &str) -> bool {
    matches!(ax_action, "AXPress" | "AXShowMenu")
        && matches!(role, "AXMenuButton" | "AXPopUpButton")
}

/// Whether `shows_menu` reports a menu before `timeout` (#6082). Returns as
/// soon as it does; a press that opens nothing costs the full timeout.
/// `shows_menu` gets the deadline and must not read past it.
fn menu_appeared(
    mut shows_menu: impl FnMut(std::time::Instant) -> bool,
    timeout: std::time::Duration,
    poll: std::time::Duration,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if shows_menu(deadline) {
            return true;
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return false;
        }
        std::thread::sleep(poll.min(left));
    }
}

/// Whether an AXMenu holding at least one item is among `element`'s children
/// or its siblings. SwiftUI publishes a `Menu`'s open menu in both places;
/// AppKit puts it under the popup button or menu bar item. Each read is
/// capped at `MENU_READ_TIMEOUT` and none starts after `deadline`, so an app
/// that stops answering cannot hold the caller past it.
unsafe fn menu_beside(element: AXUIElementRef, deadline: std::time::Instant) -> bool {
    use crate::ax::bindings::AXUIElementSetMessagingTimeout;
    let left = || deadline.saturating_duration_since(std::time::Instant::now());
    // Caps `node`'s next read at what is left of the budget; false, and no
    // read, once none is.
    let bound = |node: AXUIElementRef| {
        let budget = left();
        !budget.is_zero()
            && unsafe {
                AXUIElementSetMessagingTimeout(node, budget.min(MENU_READ_TIMEOUT).as_secs_f32())
            } == crate::ax::bindings::kAXErrorSuccess
            && !left().is_zero()
    };
    let mut nodes = Vec::new();
    if bound(element) {
        nodes = copy_children(element);
        if bound(element) {
            if let Some(parent) = copy_element_attr(element, "AXParent") {
                if bound(parent) {
                    nodes.extend(copy_children(parent));
                }
                CFRelease(parent as CFTypeRef);
            }
        }
    }
    // The element is the snapshot's; give it the walker's bound back.
    let _ = AXUIElementSetMessagingTimeout(element, crate::ax::tree::AX_MESSAGING_TIMEOUT_SECONDS);
    let mut found = false;
    for node in nodes {
        if !found
            && bound(node)
            && copy_string_attr(node, "AXRole").as_deref() == Some("AXMenu")
            && bound(node)
        {
            let items = copy_children(node);
            found = !items.is_empty();
            for item in items {
                CFRelease(item as CFTypeRef);
            }
        }
        CFRelease(node as CFTypeRef);
    }
    found
}

/// Whether an element-token AXPress would be a silent no-op that a routed
/// pixel click should replace. AX returns success for a press the element
/// never advertised; on web content that press is hollow, because Chromium
/// advertises and performs AXPress only in screen-reader mode, which an
/// embedder such as Dia never enters. `in_web_content` is only evaluated for
/// an unadvertised press.
fn press_is_hollow(advertised: &[String], in_web_content: impl FnOnce() -> bool) -> bool {
    !advertised.iter().any(|action| action == "AXPress") && in_web_content()
}

/// AXPress on a radio button or checkbox that advertises it: a press whose
/// effect the control's own AXValue shows.
fn is_toggle_press(ax_action: &str, role: &str, advertised: &[String]) -> bool {
    ax_action == "AXPress"
        && matches!(role, "AXRadioButton" | "AXCheckBox")
        && advertised.iter().any(|action| action == "AXPress")
}

/// Whether the background pixel hit-test acts on the element under the point
/// itself instead of falling through to the routed pixel click. An element
/// that does not advertise AXPress can still accept it as a no-op: an Excel
/// toolbar group, a Finder list cell or a LibreOffice Calc cell returns
/// success and nothing changes, which used to come back as a pressed click
/// (#7086, #4864). Web content (`in_web_content`: the element is or sits
/// inside an `AXWebArea`) is never pressed, advertised or not: an `AXPress`
/// drops the coordinates, so a canvas, a caret placement or a pointer handler
/// never sees the click (#5484). The routed pixel click reaches what is drawn
/// there, or refuses on a toolkit that cannot take it.
fn hit_test_acts_on(
    focus_only: bool,
    in_web_content: impl FnOnce() -> bool,
    advertised: impl FnOnce() -> Vec<String>,
) -> bool {
    focus_only || (!in_web_content() && advertised().iter().any(|action| action == "AXPress"))
}

/// The window an element is in, its title before the action, and the
/// element's own name. Only a title that changed TO that name is evidence:
/// any other change could be the app's own doing.
struct WindowTitleProbe {
    window: AXUIElementRef,
    before: String,
    target: String,
}

/// Whether WindowServer's description of a pressed window says it closed.
///
/// Only a missing record is a close. A window that is merely hidden (an
/// ordered-out panel, a minimized window, one made fully transparent) still
/// has a record, off screen or at alpha 0, and can come back, so it counts as
/// open: reporting it closed would hide a dialog that is still there.
fn window_closed(description: Option<&crate::windows::WindowDescription>) -> bool {
    description.is_none()
}

/// Whether the press closed its own window: the window existed just before
/// the press and is gone after it. A window that was already gone when the
/// press ran (closed between the snapshot and the press) did not close because
/// of it, so a dead element's error is not reported as a press that landed.
fn press_closed_its_window(open_before_press: bool, closes_after: impl FnOnce() -> bool) -> bool {
    open_before_press && closes_after()
}

/// Whether a window `exists` no longer within `timeout`, polled every `poll`.
fn window_closes_within(
    mut exists: impl FnMut() -> bool,
    timeout: std::time::Duration,
    poll: std::time::Duration,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if !exists() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(poll);
    }
}

impl WindowTitleProbe {
    /// `None` when the element has no name to match.
    ///
    /// # Safety
    ///
    /// `element` must be a valid, live `AXUIElementRef`.
    unsafe fn of(element: AXUIElementRef) -> Option<Self> {
        let target = element_name(element)?;
        let window = copy_element_attr(element, "AXWindow")?;
        let Some(before) = copy_string_attr(window, "AXTitle") else {
            CFRelease(window as CFTypeRef);
            return None;
        };
        // A title that already names the item cannot change to name it.
        if !title_can_come_to_name(&before, &target) {
            CFRelease(window as CFTypeRef);
            return None;
        }
        Some(Self {
            window,
            before,
            target,
        })
    }

    fn read(&self) -> Option<String> {
        unsafe { copy_string_attr(self.window, "AXTitle") }
    }

    /// Whether `now` is a new title naming the pressed element.
    fn names_target(&self, now: &str) -> bool {
        title_names_target(&self.before, now, &self.target)
    }
}

/// Whether a window titled `before` can still come to name `target`
/// ([`title_names_target`] needs a change to it).
fn title_can_come_to_name(before: &str, target: &str) -> bool {
    window_title_name(before) != window_title_name(target)
}

fn title_names_target(before: &str, now: &str, target: &str) -> bool {
    let same = |a: &str, b: &str| window_title_name(a) == window_title_name(b);
    !same(now, before) && same(now, target)
}

/// A window title as the name it shows: without the bidi isolation marks
/// Finder wraps a location in, and without the " — <volume>" suffix it adds
/// for some locations (Finder titles the Desktop "Desktop — Local", the
/// name wrapped in U+2068/U+2069).
fn window_title_name(title: &str) -> String {
    let plain: String = title
        .chars()
        .filter(|c| !matches!(c, '\u{2066}'..='\u{2069}'))
        .collect();
    plain
        .split(" — ")
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase()
}

/// An element's visible name: its title or description, else the text of
/// the first static text inside it (a Finder sidebar cell holds its label as
/// a child), at most three levels down. A text field that is not being
/// edited counts as such a label too (Finder shows a file's name in one).
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef`.
unsafe fn element_name(element: AXUIElementRef) -> Option<String> {
    element_name_with(&mut crate::ax::label_reader::NativeLabelReader, element)
}

fn element_name_with<R: crate::ax::label_reader::LabelReader>(
    reader: &mut R,
    element: R::Element,
) -> Option<String> {
    fn text_inside<R: crate::ax::label_reader::LabelReader>(
        reader: &mut R,
        element: R::Element,
        depth: usize,
    ) -> Option<String> {
        let role = reader.string(element, "AXRole");
        let label_like = role.as_deref() == Some("AXStaticText")
            || (role.as_deref() == Some("AXTextField")
                && reader.boolean(element, "AXFocused") != Some(true));
        if label_like {
            if crate::ax::content_attrs::classify_value_read(reader, element) {
                if let Some(value) = reader
                    .string(element, "AXValue")
                    .filter(|v| !v.trim().is_empty())
                {
                    return Some(value);
                }
            } else {
                for name in ["AXTitle", "AXDescription"] {
                    if let Some(value) = reader
                        .string(element, name)
                        .filter(|v| !v.trim().is_empty())
                    {
                        return Some(value);
                    }
                }
            }
        }
        if depth == 0 {
            return None;
        }
        let children = reader.children(element);
        let found = children
            .iter()
            .find_map(|&child| text_inside(reader, child, depth - 1));
        for &child in &children {
            reader.release(child);
        }
        found
    }
    ["AXTitle", "AXDescription"]
        .iter()
        .find_map(|attr| {
            reader
                .string(element, attr)
                .filter(|text| !text.trim().is_empty())
        })
        .or_else(|| text_inside(reader, element, 3))
}

fn popup_option_with<R: crate::ax::label_reader::LabelReader>(
    reader: &mut R,
    child: R::Element,
) -> Option<String> {
    let t = reader.string(child, "AXTitle").unwrap_or_default();
    let v = if crate::ax::content_attrs::classify_value_read(reader, child) {
        reader.string(child, "AXValue").unwrap_or_default()
    } else {
        String::new()
    };
    if t.is_empty() && v.is_empty() {
        None
    } else if v.is_empty() || v == t {
        Some(format!("\"{t}\""))
    } else {
        Some(format!("\"{t}\" (value: {v})"))
    }
}

#[cfg(test)]
mod label_reader_seam_tests {
    use super::*;
    use crate::ax::label_reader::fake::FakeReader;

    #[test]
    fn existing_hit_and_popup_value_precedence_is_preserved() {
        let mut reader = FakeReader::default();
        reader.set(0, "AXRole", "AXStaticText");
        reader.set(0, "AXValue", "ordinary");
        assert_eq!(
            element_name_with(&mut reader, 0).as_deref(),
            Some("ordinary")
        );
        assert_eq!(
            popup_option_with(&mut reader, 0).as_deref(),
            Some("\"\" (value: ordinary)")
        );
        assert!(reader.trace.iter().any(|(_, name)| name == "AXValue"));
    }
}

#[cfg(test)]
mod hit_label_tests {
    use super::*;
    use crate::ax::label_reader::fake::FakeReader;

    fn assert_value_not_requested(depth: usize, failed: Option<&str>) {
        let mut reader = FakeReader::default();
        let target = depth;
        if depth > 0 {
            reader.children.insert(0, vec![1]);
        }
        if depth > 1 {
            reader.children.insert(1, vec![2]);
        }
        reader.set(target, "AXRole", "AXTextField");
        reader.set(target, "AXValue", "secret");
        if let Some(name) = failed {
            reader.failures.insert((target, name.into()));
        } else {
            reader.set(target, "AXSubrole", "AXSecureTextField");
        }
        element_name_with(&mut reader, 0);
        assert!(
            !reader
                .trace
                .iter()
                .any(|(id, name)| *id == target && name == "AXValue"),
            "{:?}",
            reader.trace
        );
    }

    #[test]
    fn a_click_hit_label_never_requests_a_secure_value() {
        for failed in [None, Some("AXRole"), Some("AXHelp")] {
            assert_value_not_requested(0, failed);
        }
    }
    #[test]
    fn a_click_nested_text_never_requests_a_secure_value() {
        for depth in [1, 2] {
            for failed in [None, Some("AXRole"), Some("AXHelp")] {
                assert_value_not_requested(depth, failed);
            }
        }
    }
}

#[cfg(test)]
mod popup_summary_tests {
    use super::*;
    use crate::ax::label_reader::fake::FakeReader;
    #[test]
    fn popup_option_summary_omits_secure_and_unknown_values() {
        for failed in [None, Some("AXRole"), Some("AXHelp")] {
            let mut reader = FakeReader::default();
            reader.set(0, "AXRole", "AXTextField");
            reader.set(0, "AXValue", "secret");
            if let Some(name) = failed {
                reader.failures.insert((0, name.into()));
            } else {
                reader.set(0, "AXSubrole", "AXSecureTextField");
            }
            assert_eq!(popup_option_with(&mut reader, 0), None);
            assert!(!reader.trace.iter().any(|(_, name)| name == "AXValue"));
        }
    }
}

#[cfg(test)]
mod title_probe_tests {
    use super::*;
    use crate::ax::label_reader::fake::FakeReader;

    #[test]
    fn title_probe_without_a_value_keeps_field_shapes() {
        let mut reader = FakeReader::default();
        reader.set(0, "AXRole", "AXTextField");
        reader.set(0, "AXSubrole", "AXSecureTextField");
        reader.set(0, "AXValue", "secret");
        let name = element_name_with(&mut reader, 0);
        assert_eq!(name, None);
        assert!(!reader.trace.iter().any(|(_, name)| name == "AXValue"));
        let hit = pointer_hit_record(Some("AXTextField".into()), name, None);
        let result = px_ax_press_result("pressed", None, hit);
        let fields = result.structured_content.unwrap();
        assert_eq!(fields["effect"], "unverifiable");
        assert_eq!(fields["verified"], false);
        assert_eq!(fields["hit"], serde_json::json!({"role":"AXTextField"}));
        for key in [
            "write_not_applied",
            "document_key_edit_sent",
            "note",
            "warning",
        ] {
            assert!(fields.get(key).is_none(), "{key}");
        }
    }
}

impl Drop for WindowTitleProbe {
    fn drop(&mut self) {
        unsafe { CFRelease(self.window as CFTypeRef) };
    }
}

/// AX errors that AppKit apps return from a press they performed (#3835), so
/// a toggle's value read-back may confirm the press. Illegal argument,
/// invalid element and API disabled mean the request never reached the app;
/// cannot complete means the app did not answer in time, so a short read-back
/// proves nothing. Neither qualifies; an unresolved error after dispatch is
/// reported as unverifiable by `unresolved_perform_error`.
#[cfg(test)]
fn press_error_may_have_acted(err: crate::ax::bindings::AXError) -> bool {
    use crate::ax::bindings::{
        kAXErrorActionUnsupported, kAXErrorAttributeUnsupported, kAXErrorFailure,
    };
    [
        kAXErrorFailure,
        kAXErrorAttributeUnsupported,
        kAXErrorActionUnsupported,
    ]
    .contains(&err)
}

/// Whether a toggle's value moving from `before` to `now` is what pressing it
/// does: a checkbox changes state; a radio button becomes selected (a radio
/// turning off was another radio's press).
fn toggle_press_shows(role: &str, before: &str, now: &str) -> bool {
    now != before && (role != "AXRadioButton" || now == "1")
}

// ── Click evidence ───────────────────────────────────────────────────────────

/// A state change read after a click that ties the click to an effect.
/// Details never carry a title or a value from the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClickEvidence {
    /// A text input reads back as the focused element.
    Focused,
    /// A row or item changed from unselected to selected.
    Selected,
    /// A modified click changed a selected row to unselected.
    Deselected,
    /// The window title changed to the clicked item's name (a sidebar
    /// location, a folder that opened in place).
    TitleNamesTarget,
    /// A checkbox or radio button changed value on two reads.
    ToggleChanged,
    /// The sheet holding the pressed button closed: its window, listed
    /// before the press, is gone from a complete snapshot that still lists
    /// the window it was attached to.
    SheetClosed,
}

impl ClickEvidence {
    fn detail(self) -> &'static str {
        match self {
            ClickEvidence::Focused => "the text input reads back as the focused element",
            ClickEvidence::Selected => "row changed from unselected to selected",
            ClickEvidence::Deselected => "row changed from selected to unselected",
            ClickEvidence::TitleNamesTarget => "window title changed to the pressed item's name",
            ClickEvidence::ToggleChanged => "control value changed on two reads",
            ClickEvidence::SheetClosed => "the sheet holding the pressed button closed",
        }
    }

    fn kind(self) -> cua_driver_core::action_record::EvidenceKind {
        match self {
            ClickEvidence::SheetClosed => {
                cua_driver_core::action_record::EvidenceKind::WindowChange
            }
            _ => cua_driver_core::action_record::EvidenceKind::AccessibilityReadback,
        }
    }

    fn kind_name(self) -> &'static str {
        match self.kind() {
            cua_driver_core::action_record::EvidenceKind::WindowChange => "window_change",
            _ => "accessibility_readback",
        }
    }

    fn structured(self) -> serde_json::Value {
        serde_json::json!({ "kind": self.kind_name(), "detail": self.detail() })
    }

    fn record(
        self,
        transport: cua_driver_core::action_record::ActionTransport,
        requested: cua_driver_core::action_record::RequestedDelivery,
        actual: cua_driver_core::action_record::ActualDelivery,
        changes: Option<&Changes>,
    ) -> cua_driver_core::action_record::ActionExecutionRecord {
        use cua_driver_core::action_record::{ActionEffect, ActionEvidence, ActionExecutionRecord};
        let (status, surfaces) = changes.map_or((None, None), Changes::opened_surfaces);
        ActionExecutionRecord::builder(ActionEffect::Confirmed, transport, requested)
            .actual_delivery(actual)
            .opened_surfaces(status, surfaces)
            .evidence(ActionEvidence {
                kind: self.kind(),
                detail: self.detail().to_owned(),
            })
            .build()
            .expect("a confirmed click record carries evidence")
    }
}

/// A click task that failed after the action may have run: never a plain
/// error the caller retries blindly.
fn click_task_failure(message: String) -> ToolResult {
    ToolResult::error(message.clone()).with_structured(serde_json::json!({
        "effect": "unverifiable",
        "code": "ax_action_unverified",
        "message": message,
    }))
}

/// The typed record for a click that was delivered and shows no readable
/// change.
fn unverifiable_click_record(
    transport: cua_driver_core::action_record::ActionTransport,
    requested: cua_driver_core::action_record::RequestedDelivery,
    actual: cua_driver_core::action_record::ActualDelivery,
    changes: Option<&Changes>,
) -> cua_driver_core::action_record::ActionExecutionRecord {
    use cua_driver_core::action_record::{ActionEffect, ActionExecutionRecord};
    let (status, surfaces) = changes.map_or((None, None), Changes::opened_surfaces);
    ActionExecutionRecord::builder(ActionEffect::Unverifiable, transport, requested)
        .actual_delivery(actual)
        .opened_surfaces(status, surfaces)
        .build()
        .expect("an unverifiable click record is valid")
}

fn pixel_click_action_record(
    route: PixelClickRoute,
    foreground: bool,
    evidence: Option<ClickEvidence>,
    changes: &Changes,
) -> cua_driver_core::action_record::ActionExecutionRecord {
    use cua_driver_core::action_record::{ActionTransport, ActualDelivery, RequestedDelivery};
    let foreground_hid = route == PixelClickRoute::ForegroundHid;
    let transport = if foreground_hid {
        ActionTransport::MacosCgEventHid
    } else {
        ActionTransport::MacosCgEventPid
    };
    let requested = if foreground {
        RequestedDelivery::Foreground
    } else {
        RequestedDelivery::Background
    };
    let actual = if foreground_hid {
        ActualDelivery::Foreground
    } else {
        ActualDelivery::Background
    };
    match evidence {
        Some(evidence) => evidence.record(transport, requested, actual, Some(changes)),
        None => unverifiable_click_record(transport, requested, actual, Some(changes)),
    }
}

/// No physical input happened between dispatch and the last read, so the
/// change cannot be the person's. `idle_after` is the time since the last
/// physical input at the end of the observation, `elapsed_ms` the time since
/// dispatch started. An unknown read at either end never confirms.
fn input_quiet(idle_before: Option<u64>, idle_after: Option<u64>, elapsed_ms: u64) -> bool {
    idle_before.is_some() && idle_after.is_some_and(|after| after >= elapsed_ms)
}

/// One retained AX element, released on drop.
struct Retained(AXUIElementRef);

impl Retained {
    /// # Safety
    ///
    /// `element` must be a valid, live `AXUIElementRef`.
    unsafe fn retain(element: AXUIElementRef) -> Self {
        core_foundation::base::CFRetain(element as CFTypeRef);
        Retained(element)
    }
}

impl Drop for Retained {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0 as CFTypeRef) };
    }
}

/// Every selectable item at or above an element (the same roles and depth
/// the selection fallback walks), each with its AXSelected before the click.
/// Read back on the SAME retained elements, a selection write that landed on
/// another row cannot pass as this one.
struct SelectionSnapshot {
    items: Vec<(Retained, bool)>,
    /// The element is, or sits in, a selectable item role.
    in_item: bool,
}

impl SelectionSnapshot {
    /// # Safety
    ///
    /// `element` must be a valid, live `AXUIElementRef`.
    unsafe fn capture(element: AXUIElementRef) -> Self {
        use crate::input::ax_actions::{
            selection_snapshot_with, LiveSelectionOps, SelectionElement,
        };
        let start = SelectionElement::retain(element);
        let (items, in_item) = selection_snapshot_with(&mut LiveSelectionOps, start);
        let items = items
            .into_iter()
            .map(|(item, selected)| (Retained(item.into_raw()), selected))
            .collect();
        Self { items, in_item }
    }

    fn before(&self) -> Vec<bool> {
        self.items.iter().map(|(_, selected)| *selected).collect()
    }

    fn after(&self) -> Vec<Option<bool>> {
        self.items
            .iter()
            .map(|(item, _)| unsafe { copy_bool_attr(item.0, "AXSelected") })
            .collect()
    }

    fn transitioned_target(&self, target: AXUIElementRef) -> bool {
        self.items.iter().any(|(item, before)| {
            (unsafe { CFEqual(item.0 as CFTypeRef, target as CFTypeRef) != 0 })
                && !*before
                && unsafe { copy_bool_attr(item.0, "AXSelected") } == Some(true)
        })
    }

    fn transitioned(&self) -> bool {
        selection_transition_confirms(&self.before(), &self.after())
    }
}

/// Some retained item read unselected before and selected now.
fn selection_transition_confirms(before: &[bool], after: &[Option<bool>]) -> bool {
    before
        .iter()
        .zip(after)
        .any(|(before, after)| !*before && *after == Some(true))
}

/// The longest a click's effect is polled for after delivery. A click
/// spends at most this on its read-back, inside the click budget (200 ms
/// for an element click, 100 ms for a point click); an effect that appears
/// later leaves the click unverifiable.
const CLICK_OBSERVATION: std::time::Duration = std::time::Duration::from_millis(60);
const CLICK_OBSERVATION_POLL: std::time::Duration = std::time::Duration::from_millis(10);

/// What a click reads around its input to find an effect to report: the
/// selection of the pressed item, a toggle's value, the window title, and
/// the sheet a pressed button sits in. Each read costs accessibility round
/// trips, and the watch that follows costs time, to turn an unverifiable
/// click into a confirmed one. A click reads them only when the caller asks
/// (`read_back`); otherwise it is one action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ClickReads {
    selection: bool,
    toggle: bool,
    title: bool,
    sheet: bool,
}

impl ClickReads {
    const ALL: Self = Self {
        selection: true,
        toggle: true,
        title: true,
        sheet: true,
    };
    const NONE: Self = Self {
        selection: false,
        toggle: false,
        title: false,
        sheet: false,
    };

    /// The reads a click makes for the caller's `read_back` argument.
    pub(super) fn for_click(read_back: bool) -> Self {
        if read_back {
            Self::ALL
        } else {
            Self::NONE
        }
    }
}

/// How long a click's effects are watched for after delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObservationScope {
    /// Something the click targets can still change (an unselected item,
    /// a toggle, a window title that may come to name the item): poll only
    /// those properties, returning as soon as one changes, for at most
    /// [`CLICK_OBSERVATION`].
    Watch,
    /// Nothing the click targets holds state (a plain button): the click is
    /// unverifiable at once, with no read and no wait.
    Nothing,
    /// A button inside a sheet: as [`Watch`](Self::Watch), for up to
    /// [`super::sheet_close::SHEET_CLOSE_OBSERVATION`], since the sheet's
    /// window takes longer to go than a property takes to change.
    WatchSheet,
}

/// Which scope a click's probe needs. `selection_before` is each retained
/// selectable item's AXSelected before the click, `toggle` whether a toggle
/// value is watched, `title_candidate` whether a window title probe was
/// taken.
fn observation_scope(
    selection_before: &[bool],
    toggle: bool,
    title_candidate: bool,
) -> ObservationScope {
    // Only an item read unselected can turn selected (a modified click's
    // deselection is judged by its own snapshot, not by this probe).
    let can_select = selection_before.iter().any(|selected| !selected);
    if can_select || toggle || title_candidate {
        ObservationScope::Watch
    } else {
        ObservationScope::Nothing
    }
}

/// Where a click's observation window starts: the end of its own pointer
/// post when it made one; for a watched sheet, when its `AXPress` returned
/// (the sheet's window takes a while to go, and the preparation reads must
/// not eat the window); otherwise dispatch.
fn observation_start(
    scope: ObservationScope,
    started: std::time::Instant,
    own_post_finished: Option<std::time::Instant>,
    sheet_press_at: Option<std::time::Instant>,
) -> std::time::Instant {
    match (own_post_finished, scope, sheet_press_at) {
        (Some(finished), _, _) => finished,
        (None, ObservationScope::WatchSheet, Some(pressed)) => pressed,
        _ => started,
    }
}

/// Poll `read` from `delivered` until it shows evidence, then return it at
/// once if an immediate second read agrees (no settle wait); give up after
/// [`CLICK_OBSERVATION`]. A change first seen after the deadline, or read by
/// a call that returned after it, is not the click's. `Nothing` reads
/// nothing.
fn watch_for_change<C: crate::ax::scroll_area::Clock>(
    scope: ObservationScope,
    delivered: std::time::Instant,
    clock: &C,
    mut read: impl FnMut() -> Option<ClickEvidence>,
) -> Option<ClickEvidence> {
    if scope == ObservationScope::Nothing {
        return None;
    }
    let deadline = delivered
        + match scope {
            ObservationScope::WatchSheet => super::sheet_close::SHEET_CLOSE_OBSERVATION,
            _ => CLICK_OBSERVATION,
        };
    loop {
        if clock.now() > deadline {
            return None;
        }
        // Both reads must return by the deadline: a read that returned after
        // it may show a later change.
        let seen = read();
        if clock.now() > deadline {
            return None;
        }
        if let Some(evidence) = seen {
            if read() == Some(evidence) && clock.now() <= deadline {
                return Some(evidence);
            }
        }
        // The last sleep ends at the deadline, for one last read there.
        let left = deadline.saturating_duration_since(clock.now());
        if left.is_zero() {
            return None;
        }
        clock.sleep(left.min(CLICK_OBSERVATION_POLL));
    }
}

/// What a click may change, read immediately before it is dispatched: the
/// target's own properties only (its selection, toggle value and window
/// title), never the window's tree.
pub(super) struct ClickProbe {
    title: Option<WindowTitleProbe>,
    toggle: Option<(Retained, String, String)>,
    selection: Option<SelectionSnapshot>,
    /// The sheet a pressed button sits in, listed before the click.
    sheet: Option<super::sheet_close::SheetWatch>,
    /// When the `AXPress` a sheet watch observes returned: the sheet's
    /// window is watched from there, not from before the preparation reads.
    sheet_press_at: Option<std::time::Instant>,
    scope: ObservationScope,
    /// The element under the point for a pixel click, as the public `hit`.
    hit: Option<serde_json::Value>,
    /// Value-free sensitive-field classification for the hit element (if secure).
    sensitive_hit: Option<cua_driver_core::snapshot_compaction::SensitiveHitObservation>,
    /// The physical-input clock, read before any baseline: input during the
    /// baseline reads also disqualifies evidence.
    idle_before: Option<u64>,
    input_from: std::time::Instant,
    /// Dispatch time: the observation deadline counts from here.
    started: std::time::Instant,
    /// For a click that posts its own events: when that post finished
    /// (`None` while it runs); the observation deadline counts from it.
    own_post: Option<Option<std::time::Instant>>,
}

// SAFETY: the probe holds retained AX element references and plain data.
// AXUIElement references are CoreFoundation objects that may be retained,
// released and queried from any thread, and the probe is used by one thread
// at a time (captured on one blocking task, observed on another).
unsafe impl Send for ClickProbe {}

/// The element under a screen point, and whether it is proven inside the
/// exact window (its window id read back as `window_id`). An element whose
/// window id cannot be read is kept, unproven; one read back in another
/// window is dropped.
///
/// # Safety
///
/// Calls into Accessibility for `pid`.
unsafe fn element_in_window_at(
    pid: i32,
    window_id: u32,
    x: f64,
    y: f64,
) -> Option<(Retained, bool)> {
    let element = Retained(element_at_screen_position(pid, x, y)?);
    match crate::ax::exact_target::element_window_id(element.0) {
        Some(id) if id == window_id => Some((element, true)),
        Some(_) => None,
        None => Some((element, false)),
    }
}

/// Sheet state of the point's exact-window AX hit. Unknown is refused.
unsafe fn sheet_blocked_at_point(pid: i32, window_id: u32, x: f64, y: f64) -> Option<bool> {
    let element = Retained(element_at_screen_position(pid, x, y)?);
    if !crate::ax::exact_target::element_window_ids(element.0)?.is(window_id) {
        return None;
    }
    crate::ax::exact_target::element_blocked_by_sheet(element.0)
}

fn background_titlebar_pixel_click(
    mode: super::DeliveryMode,
    is_raw_pixel: bool,
    role: Option<&str>,
    subrole: Option<&str>,
) -> bool {
    mode.is_background()
        && is_raw_pixel
        && (role == Some("AXTitleBar")
            || matches!(
                subrole,
                Some("AXCloseButton" | "AXMinimizeButton" | "AXFullScreenButton" | "AXZoomButton")
            ))
}

unsafe fn titlebar_pixel_hit(
    pid: i32,
    window_id: Option<u32>,
    x: f64,
    y: f64,
    mode: super::DeliveryMode,
) -> bool {
    let Some(element) = element_at_screen_position(pid, x, y).map(Retained) else {
        return false;
    };
    if let Some(window_id) = window_id {
        if !crate::ax::exact_target::element_window_ids(element.0)
            .is_some_and(|window| window.is(window_id))
        {
            return false;
        }
    }
    let role = copy_string_attr(element.0, "AXRole");
    let subrole = copy_string_attr(element.0, "AXSubrole");
    background_titlebar_pixel_click(mode, true, role.as_deref(), subrole.as_deref())
}

#[cfg(test)]
mod titlebar_pixel_guard_tests {
    use super::super::DeliveryMode;
    use super::background_titlebar_pixel_click;

    #[test]
    fn background_titlebar_role_and_chrome_subroles_are_refused() {
        for mode in [
            DeliveryMode::BackgroundPreferred,
            DeliveryMode::BackgroundStrict,
        ] {
            assert!(background_titlebar_pixel_click(
                mode,
                true,
                Some("AXTitleBar"),
                None
            ));
            for subrole in [
                "AXCloseButton",
                "AXMinimizeButton",
                "AXFullScreenButton",
                "AXZoomButton",
            ] {
                assert!(background_titlebar_pixel_click(
                    mode,
                    true,
                    Some("AXButton"),
                    Some(subrole)
                ));
            }
        }
    }

    #[test]
    fn background_toolbar_and_client_area_are_allowed() {
        for role in ["AXButton", "AXTextArea"] {
            assert!(!background_titlebar_pixel_click(
                DeliveryMode::BackgroundStrict,
                true,
                Some(role),
                None
            ));
        }
    }

    #[test]
    fn foreground_and_element_token_bypass_titlebar_guard() {
        assert!(!background_titlebar_pixel_click(
            DeliveryMode::Foreground,
            true,
            Some("AXTitleBar"),
            None
        ));
        assert!(!background_titlebar_pixel_click(
            DeliveryMode::BackgroundStrict,
            false,
            Some("AXButton"),
            Some("AXCloseButton")
        ));
    }

    #[test]
    fn traffic_light_semantic_helpers_verify_exact_window_and_close_readback() {
        // Mismatched owning window ID must refuse to write AXMinimized.
        let mut wrote = false;
        assert!(!super::minimize_owning_window_with(
            Some(999),
            100,
            || {
                wrote = true;
                true
            },
            || Some(false),
        ));
        assert!(!wrote);

        // Matching window ID sets AXMinimized and confirms via readback.
        let minimized = std::cell::Cell::new(false);
        assert!(super::minimize_owning_window_with(
            Some(100),
            100,
            || {
                minimized.set(true);
                true
            },
            || Some(minimized.get()),
        ));
        assert!(minimized.get());

        // Matching window ID where readback stays false does not claim success.
        assert!(!super::minimize_owning_window_with(
            Some(100),
            100,
            || true,
            || Some(false),
        ));

        // Close-button AX error resolves cleanly only when the window was open
        // before press and closed afterward.
        assert!(super::close_button_error_resolved_by_close(true, true, || true));
        assert!(!super::close_button_error_resolved_by_close(true, true, || false));
        assert!(!super::close_button_error_resolved_by_close(false, true, || true));
        assert!(!super::close_button_error_resolved_by_close(true, false, || true));
    }
}

/// The public `hit` record of an element a pointer route hit: its role,
/// name and identifier, each omitted when unreadable; `None` when none is.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef`.
unsafe fn pointer_hit(element: AXUIElementRef) -> Option<serde_json::Value> {
    pointer_hit_record(
        copy_string_attr(element, "AXRole"),
        element_name(element),
        copy_string_attr(element, "AXIdentifier"),
    )
}

fn pointer_hit_record(
    role: Option<String>,
    label: Option<String>,
    identifier: Option<String>,
) -> Option<serde_json::Value> {
    let mut hit = serde_json::Map::new();
    for (key, value) in [("role", role), ("label", label), ("identifier", identifier)] {
        if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
            hit.insert(key.into(), serde_json::Value::String(value));
        }
    }
    (!hit.is_empty()).then_some(serde_json::Value::Object(hit))
}

/// Owned value-free accessibility fields read during a point or focus hit-test.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct AxSensitiveHitFields {
    pub role: Option<String>,
    pub subrole: Option<String>,
    pub window_id: Option<String>,
    pub element_id: Option<String>,
}

/// Pure testable sensitive-hit evaluation seam for macOS AX point/focus probes.
/// Never reads or logs element plaintext values.
pub(super) fn observe_ax_sensitive_hit_with<F>(
    probe_fn: F,
    tracker: &mut cua_driver_core::snapshot_compaction::SensitiveFieldTracker,
) -> Option<cua_driver_core::snapshot_compaction::SensitiveHitObservation>
where
    F: FnOnce() -> Option<AxSensitiveHitFields>,
{
    let Some(fields) = probe_fn() else {
        tracker.observe_non_sensitive();
        return None;
    };
    let probe = cua_driver_core::snapshot_compaction::SensitiveHitProbe {
        role: fields.role.as_deref(),
        subrole: fields.subrole.as_deref(),
        is_password_flag: false,
        dom_input_type: None,
        window_id: fields.window_id,
        element_id: fields.element_id,
    };
    match tracker.observe_hit(&probe) {
        Some(observation) => Some(observation),
        None => {
            tracker.observe_non_sensitive();
            None
        }
    }
}

/// Inspect an `AXUIElementRef` using strictly value-free attributes (`AXRole`,
/// `AXSubrole`, `AXIdentifier`) and record any sensitive-field hit against the
/// global deduplicating tracker.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef`.
pub(super) unsafe fn observe_ax_sensitive_element(
    element: AXUIElementRef,
    window_id: Option<u32>,
) -> Option<cua_driver_core::snapshot_compaction::SensitiveHitObservation> {
    let role = copy_string_attr(element, "AXRole");
    let subrole = copy_string_attr(element, "AXSubrole");
    let identifier = copy_string_attr(element, "AXIdentifier")
        .or_else(|| copy_string_attr(element, "AXDOMIdentifier"))
        .filter(|value| !value.trim().is_empty())
        .or_else(|| Some(format!("ax-ptr:{:x}", element as usize)));
    let fields = AxSensitiveHitFields {
        role,
        subrole,
        window_id: window_id.map(|wid| wid.to_string()),
        element_id: identifier,
    };
    cua_driver_core::snapshot_compaction::with_global_sensitive_field_tracker(|tracker| {
        observe_ax_sensitive_hit_with(|| Some(fields), tracker)
    })
}

impl ClickProbe {
    /// Read what the click may change. `element` is the element the click is
    /// dispatched to (`None`: nothing is watched); `toggle` when it is a
    /// checkbox or radio button whose value shows the press.
    ///
    /// # Safety
    ///
    /// `element`, when given, must be a valid, live `AXUIElementRef`.
    pub(super) unsafe fn capture(
        element: Option<AXUIElementRef>,
        toggle: bool,
        reads: ClickReads,
    ) -> Self {
        let idle_before = super::physical_input_idle_ms();
        let input_from = std::time::Instant::now();
        let selection = element
            .filter(|_| reads.selection)
            .map(|element| SelectionSnapshot::capture(element));
        let toggle = element
            .filter(|_| toggle && reads.toggle)
            .and_then(|element| {
                let role = copy_string_attr(element, "AXRole")?;
                let value =
                    crate::ax::bindings::copy_stringish_attr(element, "AXValue")?.state_value;
                Some((Retained::retain(element), role, value))
            });
        // A window retitles to an item's name when the item navigates (a
        // sidebar location, a folder opened in place): only an element that
        // is or sits in a selectable item gets a title probe.
        let title = element
            .filter(|_| reads.title && selection.as_ref().is_some_and(|s| s.in_item))
            .and_then(|element| WindowTitleProbe::of(element));
        let scope = observation_scope(
            &selection
                .as_ref()
                .map(SelectionSnapshot::before)
                .unwrap_or_default(),
            toggle.is_some(),
            title.is_some(),
        );
        Self {
            title,
            toggle,
            selection,
            sheet: None,
            sheet_press_at: None,
            scope,
            hit: None,
            idle_before,
            input_from,
            started: std::time::Instant::now(),
            own_post: None,
            sensitive_hit: None,
        }
    }

    /// Right before the click posts its own pointer events.
    pub(super) fn own_post_starts(&mut self) {
        self.own_post = Some(None);
    }

    /// Also watch the sheet a button sits in, for an `AXPress` sent to that
    /// button through accessibility (the only route its closing may confirm).
    ///
    /// # Safety
    ///
    /// `element` must be a valid, live `AXUIElementRef`.
    unsafe fn watching_sheet_for_press(mut self, element: AXUIElementRef, ax_action: &str) -> Self {
        if ax_action == "AXPress"
            && copy_string_attr(element, "AXRole").as_deref() == Some("AXButton")
        {
            self.sheet = super::sheet_close::SheetWatch::for_element(element);
            if self.sheet.is_some() {
                self.scope = ObservationScope::WatchSheet;
            }
        }
        self
    }

    /// Right after the `AXPress` returned, for a watched sheet.
    fn press_returned(&mut self) {
        if self.sheet.is_some() {
            self.sheet_press_at = Some(std::time::Instant::now());
        }
    }

    /// Right after the click's own pointer events were posted.
    pub(super) fn own_post_finished(&mut self) {
        if let Some(finished) = self.own_post.as_mut() {
            *finished = Some(std::time::Instant::now());
        }
    }

    /// [`capture`](Self::capture) for a pixel click at a screen point: the
    /// element there counts only when it is inside the exact window, and is
    /// reported as the click's `hit`.
    ///
    /// # Safety
    ///
    /// Calls into Accessibility for `pid`.
    pub(super) unsafe fn at_point(
        pid: i32,
        window_id: u32,
        x: f64,
        y: f64,
        reads: ClickReads,
    ) -> Self {
        let hit = element_in_window_at(pid, window_id, x, y);
        // The hit is reported either way; only a proven element is probed
        // for evidence.
        let element = hit
            .as_ref()
            .filter(|(_, proven)| *proven)
            .map(|(hit, _)| hit.0);
        let toggle = reads.toggle
            && element.is_some_and(|element| {
                matches!(
                    copy_string_attr(element, "AXRole").as_deref(),
                    Some("AXCheckBox" | "AXRadioButton")
                )
            });
        let mut probe = Self::capture(element, toggle, reads);
        if let Some((hit_el, _)) = hit {
            probe.sensitive_hit = observe_ax_sensitive_element(hit_el.0, Some(window_id));
            probe.hit = pointer_hit(hit_el.0);
        } else {
            cua_driver_core::snapshot_compaction::observe_global_sensitive_hit(None);
        }
        probe
    }

    /// The element under the point of a pixel click, as the public `hit`.
    pub(super) fn hit(&self) -> Option<serde_json::Value> {
        self.hit.clone()
    }

    /// Value-free sensitive-field observation from the pre-click point hit-test.
    pub(super) fn sensitive_hit(
        &self,
    ) -> Option<cua_driver_core::snapshot_compaction::SensitiveHitObservation> {
        self.sensitive_hit.clone()
    }

    fn read_once(&self) -> Option<ClickEvidence> {
        if self
            .selection
            .as_ref()
            .is_some_and(SelectionSnapshot::transitioned)
        {
            return Some(ClickEvidence::Selected);
        }
        if let Some((element, role, before)) = &self.toggle {
            let now = unsafe { crate::ax::bindings::copy_stringish_attr(element.0, "AXValue") }
                .map(|value| value.state_value);
            if now.is_some_and(|now| toggle_press_shows(role, before, &now)) {
                return Some(ClickEvidence::ToggleChanged);
            }
        }
        if let Some(title) = &self.title {
            if title.read().is_some_and(|now| title.names_target(&now)) {
                return Some(ClickEvidence::TitleNamesTarget);
            }
        }
        if self
            .sheet
            .as_ref()
            .is_some_and(|sheet| sheet.presence_now() == super::sheet_close::SheetPresence::Gone)
        {
            return Some(ClickEvidence::SheetClosed);
        }
        None
    }

    /// Watch for an effect (see [`watch_for_change`]); a change counts when
    /// no physical input happened from the baseline reads on.
    pub(super) fn observe(self) -> Option<ClickEvidence> {
        // A click that posts its own events observes from the end of that
        // post; a post whose end was not recorded never confirms.
        if self.own_post.is_some_and(|finished| finished.is_none()) {
            return None;
        }
        let sheet_front = self
            .sheet
            .as_ref()
            .map(super::sheet_close::SheetWatch::front);
        let (evidence, window) = self.observe_change()?;
        let quiet = window.quiet();
        match (evidence, sheet_front) {
            (ClickEvidence::SheetClosed, Some(front)) => {
                super::sheet_close::no_person_could_act(quiet, &front).then_some(evidence)
            }
            _ => quiet.then_some(evidence),
        }
    }

    /// The change read within the deadline, with the input window still to
    /// be checked.
    pub(super) fn observe_change(self) -> Option<(ClickEvidence, InputWindow)> {
        // From delivery: the end of the click's own post when it made one
        // (a double click's two clicks take a while), else dispatch.
        let delivered = observation_start(
            self.scope,
            self.started,
            self.own_post.flatten(),
            self.sheet_press_at,
        );
        let found = watch_for_change(
            self.scope,
            delivered,
            &crate::ax::scroll_area::SystemClock,
            || self.read_once(),
        );
        tracing::debug!(
            ?found,
            scope = ?self.scope,
            title_probe = self.title.is_some(),
            since_delivery_ms = elapsed_ms(delivered),
            "click observation"
        );
        let found = found?;
        Some((
            found,
            InputWindow {
                idle_before: self.idle_before,
                input_from: self.input_from,
            },
        ))
    }
}

/// When physical input would disqualify a click's evidence.
pub(super) struct InputWindow {
    idle_before: Option<u64>,
    input_from: std::time::Instant,
}

impl InputWindow {
    /// No physical input from the baseline reads on, the click's own post
    /// included: input during the post cannot be told apart from the
    /// click's effect. (The per-event-type clock this reads is not advanced
    /// by the driver's own pid-routed events; a route that advances it
    /// fails closed.)
    pub(super) fn quiet(&self) -> bool {
        let idle_now = super::physical_input_idle_ms();
        tracing::debug!(
            idle_before = ?self.idle_before,
            ?idle_now,
            since_baseline_ms = elapsed_ms(self.input_from),
            "click evidence input window"
        );
        input_quiet(self.idle_before, idle_now, elapsed_ms(self.input_from))
    }
}

fn pixel_activation_policy(
    button: &str,
    effective_foreground: bool,
    has_window: bool,
) -> PixelActivationPolicy {
    if effective_foreground {
        PixelActivationPolicy::ForegroundAssist
    } else if button == "left" && has_window {
        PixelActivationPolicy::AllowTargetWithoutRaise
    } else {
        PixelActivationPolicy::SuppressTarget
    }
}

async fn capture_before_pixel_prelude<B, P, Fut, T>(
    front: impl FnOnce() -> Option<i32>,
    baseline: impl FnOnce() -> B,
    prelude: P,
) -> (Option<i32>, B, T)
where
    P: FnOnce(Option<i32>) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let prior = front();
    let captured = baseline();
    let prepared = prelude(prior).await;
    (prior, captured, prepared)
}

#[cfg(test)]
use super::pixel_focus::{
    background_pixel_restore_pid, restore_user_focus_with, user_focus_needs_restore,
    PixelRestoreOps,
};

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "click".into(),
        description: "Click a target pid. Prefer `element_token` (from get_window_state): it addresses one snapshot \
            element, works on backgrounded, minimized or off-Space windows, and with count 1 moves no cursor or focus \
            (count 2-3, and a press on a button that lists no AXPress, may click the element's center and report \
            unverifiable; see `count`); \
            tokens are scoped to (pid, window_id) and go stale when that window is snapshotted again. `x, y` \
            are window-local pixels of the get_window_state screenshot, sent as CGEvent mouse events to a \
            visible window, for surfaces missing from the tree; `modifier` takes cmd/shift/option/ctrl, and \
            `from_zoom:true` takes zoom-image pixels.\n\
            \n\
            `button` defaults to left; on the AX path \"right\" maps to AXShowMenu and \"middle\" falls back \
            to a pixel click at the element center. `action`: press (default), show_menu, pick, confirm, \
            cancel, open, show_alternate_ui, show_default_ui, or any action the element lists (increment, \
            decrement, custom actions). AXRaise requires foreground delivery. show_alternate_ui reveals an \
            element's hover-only controls in the background. A pressed popup button stays open until an item \
            is chosen or it is dismissed; to choose in one call use `set_value`. A web `<select>` (Chrome, \
            Electron) is not opened in the background: refused with `select_menu_would_raise_window`; use \
            `set_value`.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            // `pid` is conditionally required — needed for window/element clicks
            // but omitted for windowless `scope:"desktop"` clicks — so it is NOT
            // in `required`; the code validates it with a clear error when needed.
            // (Keeps the contract consistent across platforms; see
            // cua_driver_core::tool_schema.)
            "required": [],
            "properties": {
                "session": cua_driver_core::tool_schema::session_schema(),
                "pid":           { "type": "integer", "description": "Target process ID. Optional with element_token (it carries the pid)." },
                "window_id":     { "type": "integer", "description": "Target window ID. Omit with element_token." },
                "element_token": cua_driver_core::tool_schema::element_token_schema(),
                "simulate": { "type": "boolean", "description": "With element_token, use a pointer click at the element center instead of an AX action. Default false." },
                "capture_id": { "type": "string", "description": "Optional capture ID from get_window_state or get_desktop_state. With x,y it is consumed atomically; stale or mismatched captures are refused." },
                "x":             { "type": "number",  "description": "X in screenshot pixels (get_window_state PNG, or get_desktop_state PNG for a desktop target)." },
                "y":             { "type": "number",  "description": "Y in screenshot pixels from the image selected by target." },
                "action":        { "type": "string",  "description": "AX action: press (default), show_menu, pick, confirm, cancel, open, show_alternate_ui, show_default_ui; or an element's published custom_actions name or raw envelope. show_alternate_ui reveals hover-only controls on an element that lists it, without the pointer." },
                "button":        {
                    "type": "string",
                    "enum": ["left", "right", "middle"],
                    "description": "Mouse button. Default left."
                },
                // The 1-3 range is enforced before dispatch (element_pointer::
                // click_count) and stated in the description; bounds in the
                // schema would narrow the protocol GOAT's pinned release speaks.
                "count":         {
                    "type": "integer",
                    "description": "Left clicks in one gesture, 1-3. Default 1. With element_token, count 2 sends AXOpen when the element lists it (no mouse clicks; works wherever AX actions work); otherwise, and for count 3, it hands that many left clicks (clickCount 1..N) to the element's center. On the pointer route the point is checked to be on the element in its window (the window must be on screen) before the window is activated; if that check fails with nothing sent yet, the call is refused. The window is then made active (without raising it in the background, where an activation that cannot be confirmed still goes on and is reported as uncertain; fronted in the foreground) and the point is checked again, and once more right before the first click, after the pointer move. A foreground count 2 whose AXOpen provably did nothing falls back to this pointer route after the window was fronted, so its first point check already counts as a later one. A failure after activation, or of the activation itself, sends no click on the element but returns an unverifiable result whose activation field (and events_sent, code element_changed_before_click for the last check) says what had already gone out. Needs action press, the left button and no modifier. Nothing reads back what the clicks opened."
                },
                "read_back": {
                    "type": "boolean",
                    "description": "Default false: the click is one action. It reads nothing before it and watches nothing after it, and a click that was sent returns unverifiable (observe the window to see its effect). true reads the pressed item's selection, a toggle's value, the window title and the sheet holding a pressed button around the input, and watches them for up to 60 ms (600 ms for a sheet), so a click that shows its effect returns confirmed. It costs accessibility reads and that wait."
                },
                "modifier": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Modifier keys: cmd, shift, option/alt, ctrl."
                },
                "from_zoom": {
                    "type": "boolean",
                    "description": "x and y are in the last zoom image for this pid."
                },
                "debug_image_out": {
                    "type": "string",
                    "description": "Write a screenshot with a crosshair at (x, y) to this path. Needs window_id; not with from_zoom."
                },
                "coordinate_space": super::window_points::coordinate_space_schema(),
                "window_basis": super::window_points::window_basis_schema(),
                "delivery_mode": {
                    "type": "string",
                    "enum": ["background", "foreground"],
                    "description": "Default \"background\" (no fronting). \"foreground\" briefly fronts the window, acts, then restores the prior app; needs window_id and is required for modified clicks. Escalate in order, checking state between rungs: AX element_token, the keyboard (press_key Return, arrows, Tab), background pixel, then delivery_mode:\"foreground\" last and only if the user allows it, because it brings the window to the front and, for pixels, moves the user's pointer. A click has no read-back except list-row selection."
                },
                "scope": {
                    "type": "string",
                    "enum": ["window", "desktop"],
                    "description": "Default \"window\". \"desktop\": x,y with no pid/window_id are true screen pixels from get_desktop_state."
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

#[async_trait]
impl Tool for ClickTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        match super::element_simulate::validate(&args) {
            Ok(_) => {}
            Err(refusal) => return refusal,
        }
        if !super::pixel_restore::current_is("click") {
            return super::pixel_restore::invoke(self, args).await;
        }
        let space = match super::window_points::point_space(&args) {
            Ok(space) => space,
            Err(refusal) => return refusal,
        };
        let point = args
            .get("x")
            .and_then(Value::as_f64)
            .zip(args.get("y").and_then(Value::as_f64));
        let result =
            super::window_points::annotate(self.invoke_in(args, space, None).await, space, point);
        with_screenshot_point(result, space, point)
    }
}

/// A pixel click addressed in screenshot pixels reports the point it aimed
/// at in that space (window-points calls get theirs from
/// `window_points::annotate`); refusals and element clicks carry none.
fn with_screenshot_point(
    mut result: ToolResult,
    space: super::window_points::PointSpace,
    point: Option<(f64, f64)>,
) -> ToolResult {
    let (super::window_points::PointSpace::Screenshot, Some((x, y))) = (space, point) else {
        return result;
    };
    if result.is_error == Some(true) {
        return result;
    }
    if let Some(object) = result
        .structured_content
        .as_mut()
        .and_then(serde_json::Value::as_object_mut)
    {
        object
            .entry("point")
            .or_insert_with(|| serde_json::json!({"x": x, "y": y, "unit": "screenshot"}));
    }
    result
}

impl ClickTool {
    async fn invoke_in(
        &self,
        args: Value,
        space: super::window_points::PointSpace,
        simulated_target: Option<&crate::ax::snapshot::RetainedElement>,
    ) -> ToolResult {
        let mut fast_path = None;
        let mut result = self
            .invoke_in_guarded(args, space, simulated_target, &mut fast_path)
            .await;
        crate::fast_path_guard::annotate(&mut result, fast_path);
        result
    }

    async fn invoke_in_guarded(
        &self,
        args: Value,
        space: super::window_points::PointSpace,
        simulated_target: Option<&crate::ax::snapshot::RetainedElement>,
        fast_path: &mut Option<Value>,
    ) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;

        let simulated = simulated_target.is_some();

        if let Err(refusal) = super::element_simulate::validate(&args) {
            return refusal;
        }

        // Every route reads one validated count; nothing is sent for a bad one.
        let count = match super::element_pointer::click_count(&args) {
            Ok(count) => count,
            Err(refusal) => return refusal,
        };
        if let Err(refusal) = crate::lockscreen::refuse_if_locked() {
            return refusal;
        }
        // What the click reads around its input: nothing unless asked.
        let read_back = args.bool_or("read_back", false);
        let reads = ClickReads::for_click(read_back);

        // ── Window-less screen-absolute branch (scope="desktop") ──────
        // x,y given with NO pid and NO window_id → the coordinates are TRUE
        // SCREEN pixels. This is the foreground, vision-driven desktop-scope
        // path, the macOS peer of the Windows WindowFromPoint click. Gate on the
        // effective scope: under "window" return a structured
        // `desktop_scope_disabled` error (same contract as Windows) rather than
        // silently treating window-local pixels as screen pixels.
        let has_pid = args.get("pid").map(|v| !v.is_null()).unwrap_or(false);
        let has_window_id = args.get("window_id").map(|v| !v.is_null()).unwrap_or(false);
        let has_xy = args.get("x").map(|v| v.is_number()).unwrap_or(false)
            && args.get("y").map(|v| v.is_number()).unwrap_or(false);
        let capture_id = args.opt_str("capture_id");
        if capture_id.is_some() && !has_xy {
            return super::invalid_arguments(
                "click.capture_id requires pixel coordinates x and y.",
            );
        }
        if has_xy && !has_pid && !has_window_id {
            // `scope` is a per-call param now (default "window"); pass
            // scope="desktop" to enable screen-absolute clicks.
            let scope = args.str_or("scope", "window");
            if scope != "desktop" {
                return super::pre_dispatch_refusal(
                    "desktop_scope_disabled",
                    "click: x,y given with no pid/window_id, but scope is \"window\". \
                     Screen-absolute clicks require desktop scope. Pass scope=\"desktop\" \
                     (and use get_desktop_state with scope=\"desktop\" to read true \
                     screen pixels) first."
                        .to_string(),
                );
            }
            let input = match parse_legacy_click_input(&args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            let sx_shot = input.x;
            let sy_shot = input.y;
            if !sx_shot.is_finite() || !sy_shot.is_finite() {
                return super::invalid_arguments(
                    "click coordinates x and y must be finite numbers.",
                );
            }
            if let Err(refusal) = super::refuse_if_secure_input_active("click") {
                return refusal;
            }
            if let Err(refusal) = super::refuse_if_system_drag_session("click") {
                return refusal;
            }
            // ── Desktop-screenshot pixels → logical screen points ──────────────
            // The vision invariant: the pixel an agent reads off the screenshot it
            // was handed is the pixel that gets clicked. `get_desktop_state`
            // returns the display at NATIVE pixels (e.g. 3024×1964 on a 2× Retina
            // display whose logical size is 1512×982), but everything below — the
            // window-under-point hit test (logical CGWindow bounds), the cursor
            // warp, and the CGEvent post — operates in LOGICAL screen points. So
            // x,y arrive in desktop-SCREENSHOT space (what the agent reads off the
            // PNG) and must be divided by the screenshot↔logical ratio, or a
            // center-pixel pick warps to the corner (off by the backing scale).
            let converted = match super::desktop_click_point(
                capture_id.as_deref(),
                || super::desktop_screenshot_point(sx_shot, sy_shot),
                |id| {
                    self.state
                        .capture_bindings
                        .admit_desktop_click(id, &args, sx_shot, sy_shot)
                },
            ) {
                Ok(point) => point,
                Err(refusal) => return refusal,
            };
            return super::dispatch_desktop_points(
                "click", [converted], |[(sx, sy)]| async move {
            let button = match input.button.unwrap_or(ClickButton::Left) {
                ClickButton::Left => "left",
                ClickButton::Right => "right",
                ClickButton::Middle => "middle",
            }
            .to_owned();
            let count = input.count.unwrap_or(1) as usize;
            if count == 0 {
                return super::invalid_arguments("click.count must be at least 1.");
            }
            if let Some(refusal) =
                super::desktop_pointer_guard::check("click", &args, vec![(sx, sy)]).await
            {
                return refusal;
            }
            if let Err(refusal) = crate::save_panel::guard_desktop_point_click(sx, sy, count >= 2) {
                return refusal;
            }
            // Glide the session's agent cursor to the screen point for visibility.
            let cursor_key = super::cursor_tools::resolve_cursor_key(&args);
            crate::cursor::overlay::animate_cursor_to(cursor_key.clone(), sx, sy).await;
            self.state
                .cursor_registry
                .update_position(&cursor_key, sx, sy);
            // Press edge for the agent-cursor overlay (renders a click pulse on
            // viewers via the cursor hook).
            self.state.cursor_registry.note_press(&cursor_key, sx, sy);

            let btn = button.clone();
            let desktop_modifiers: Vec<String> = args.str_array("modifier");
            let prompt = PromptInput::from_args(&args);
            let result = latency::spawn_action_blocking(
                move || -> anyhow::Result<(
                    Option<Value>,
                    Option<cua_driver_core::snapshot_compaction::SensitiveHitObservation>,
                )> {
                    // The element under the point in the window there, read
                    // before the post, as the public hit.
                    let mut sensitive_hit = None;
                    let hit = super::desktop_pointer_guard::window_under_point(sx, sy).and_then(
                        |window| unsafe {
                            element_in_window_at(window.pid, window.window_id, sx, sy).and_then(
                                |(element, _)| {
                                    sensitive_hit = observe_ax_sensitive_element(
                                        element.0,
                                        Some(window.window_id),
                                    );
                                    pointer_hit(element.0)
                                },
                            )
                        },
                    );
                    if hit.is_none() {
                        cua_driver_core::snapshot_compaction::observe_global_sensitive_hit(None);
                    }
                    // Desktop scope is explicitly foreground and vision-driven: post
                    // at the global HID tap so WindowServer delivers to the window
                    // actually visible at this point. PID-posting here would silently
                    // turn the foreground contract back into background delivery.
                    let modifier_refs: Vec<&str> =
                        desktop_modifiers.iter().map(String::as_str).collect();
                    crate::input::mouse::click_at_xy_desktop_with_modifiers(
                        prompt,
                        sx,
                        sy,
                        count,
                        &btn,
                        &modifier_refs,
                    )?;
                    Ok((hit, sensitive_hit))
                },
            )
            .await;
            let button_label = match button.as_str() {
                "right" => "right-click",
                "middle" => "middle-click",
                _ => "click",
            };
            match result {
                Ok(Ok((hit, sensitive_hit))) => {
                    let mut structured = serde_json::json!({ "path": "cgevent_hid", "verified": false, "effect": "unverifiable" });
                    if let Some(hit) = hit {
                        structured["hit"] = hit;
                    }
                    cua_driver_core::snapshot_compaction::attach_sensitive_field_event(
                        &mut structured,
                        sensitive_hit.as_ref(),
                    );
                    ToolResult::text(format!(
                        "✅ Sent screen-absolute {button_label} at desktop-pixel \
                         ({sx_shot:.0},{sy_shot:.0}) → screen-point ({sx:.0},{sy:.0}) \
                         (desktop scope; not driver-verified)."
                    ))
                    .with_structured(structured)
                }
                Ok(Err(e)) => crate::security_prompt::tool_result(&e).unwrap_or_else(|| {
                    ToolResult::error(format!("desktop-scope click failed: {e}"))
                }),
                Err(e) => ToolResult::error(format!("task error: {e}")),
            }
                },
            ).await;
        }

        let pid = match super::target_pid(&self.state, &args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        // Resolve this action's cursor key so its click-pulse / glide land on
        // the calling session's cursor, not the shared "default" one.
        let cursor_key = super::cursor_tools::resolve_cursor_key(&args);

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
        if capture_id.is_some() && element_guard.is_some() {
            return super::invalid_arguments(
                "click.capture_id is valid only for the pixel x,y path, not element actions.",
            );
        }
        let window_id = match super::native_window_id(window_id) {
            Ok(window_id) => window_id,
            Err(error) => return error,
        };
        let x = args
            .opt_f64("x")
            .or_else(|| args.opt_i64("x").map(|i| i as f64));
        let y = args
            .opt_f64("y")
            .or_else(|| args.opt_i64("y").map(|i| i as f64));
        if x.is_some_and(|v| !v.is_finite()) || y.is_some_and(|v| !v.is_finite()) {
            return super::invalid_arguments("click coordinates x and y must be finite numbers.");
        }
        let action = args.str_or("action", "press");
        if let Err(error) = validate_click_action(&action, element_guard.is_some()) {
            return super::invalid_arguments(format!("click: {error}"));
        }
        // Surface 5: optional `button` arg, default "left" preserves legacy behaviour.
        // Pixel path: routes to left/right/middle CGEvent primitives.
        // AX path: "right" delegates to AXShowMenu (same surface as right_click);
        // "middle" has no AX equivalent and falls back to a pixel middle-click
        // at the element's screen-space center.
        let button_str = args.str_or("button", "left").to_lowercase();
        // delivery_mode: per-call ladder rung. Foreground briefly activates the
        // target for both AX and pixel paths, then restores the prior app.
        let delivery_mode = super::DeliveryMode::parse(args.opt_str("delivery_mode").as_deref());
        // Reject unknown buttons explicitly so silent left-click fall-through can't
        // mask a typo. Keep "" → default left for old clients that never sent the field.
        if !matches!(button_str.as_str(), "" | "left" | "right" | "middle") {
            return super::invalid_arguments(format!(
                "click: unknown button \"{button_str}\" — expected one of left, right, middle."
            ));
        }
        let button_str = if button_str.is_empty() {
            "left".to_string()
        } else {
            button_str
        };
        // The window-addressed right and middle primitives post one pair.
        if count > 1 && button_str != "left" {
            return super::invalid_arguments(format!(
                "click: count {count} needs the left button; right and middle clicks send one \
                 click. Nothing was sent."
            ));
        }
        let from_zoom = args.bool_or("from_zoom", false);
        let debug_image_out = args.opt_str("debug_image_out");
        let modifiers: Vec<String> = args.str_array("modifier");

        {
            let ax_identifier = element_guard
                .as_ref()
                .and_then(|g| crate::save_panel::element_ax_identifier(g.as_ptr()));
            let guard_res = if button_str == "right" {
                crate::save_panel::guard_target_action(
                    pid,
                    window_id,
                    crate::save_panel::SavePanelAction::RightClick,
                )
            } else {
                // For coordinate clicks inside a file panel (DF-306), pass the
                // screen point only when coordinates are already in screen space
                // or convertible from the window's bounds so safe buttons like
                // `NewDocumentButton` / `CancelButton` are recognized lazily
                // only when a panel is actually detected.
                let panel_screen_point = match (element_guard.is_none(), x, y, space) {
                    (true, Some(px), Some(py), super::window_points::PointSpace::WindowPoints(basis)) => {
                        Some((basis.x + px, basis.y + py))
                    }
                    _ => None,
                };
                crate::save_panel::guard_target_click(
                    pid,
                    window_id,
                    ax_identifier.as_deref(),
                    panel_screen_point,
                    count >= 2,
                )
            };
            if let Err(refusal) = guard_res {
                return refusal;
            }
        }

        // Pre-fronting Secure Event Input gate: refuse before any foreground
        // click path that may activate or front its target window.
        if delivery_mode.is_foreground() {
            if let Err(refusal) = super::refuse_if_secure_input_active("click") {
                return refusal;
            }
            if let Err(refusal) = super::refuse_if_system_drag_session("click") {
                return refusal;
            }
        }

        // The person is working in this app: nothing is sent.
        if !delivery_mode.is_foreground() {
            if let Err(refusal) = super::gate_user_takeover(pid, window_id) {
                return refusal;
            }
        }

        // The retained token must still name the observed control before any
        // element route, including simulated and multi-click dispatch.
        if let Some(element) = element_guard.as_ref() {
            let identity_guard = element.clone();
            let identity_current =
                latency::spawn_blocking(move || identity_guard.observed_identity_is_current())
                    .await
                    .unwrap_or(false);
            if !identity_current {
                return identity_refusal(false);
            }
        }

        // Apply the sheet admission to every token route, including the
        // simulated route that recurses with a retained target.
        if let Some(element) = element_guard.as_ref().or(simulated_target) {
            let sheet_guard = element.clone();
            let admitted =
                latency::spawn_action_blocking(move || ensure_sheet_target(&sheet_guard).is_ok())
                    .await
                    .unwrap_or(false);
            if !admitted {
                return project_hit_focus_refusal(
                    sheet_refusal(),
                    crate::background_mutation::prior_for_current_task(pid),
                );
            }
        }

        if !simulated && matches!(super::element_simulate::option(&args), Ok(true)) {
            let (Some(idx), Some(wid), Some(element)) =
                (element_index, window_id, element_guard.as_ref())
            else {
                return super::invalid_arguments(
                    "click.simulate requires element_token; nothing was sent.",
                );
            };
            if x.is_some()
                || y.is_some()
                || action != "press"
                || button_str != "left"
                || !modifiers.is_empty()
                || from_zoom
                || debug_image_out.is_some()
            {
                return super::invalid_arguments("click.simulate requires an unmodified left press on an element; nothing was sent.");
            }
            let target = super::element_pointer::target_for(pid, wid, idx, element.clone());
            let prepared = latency::spawn_action_blocking(move || {
                super::element_simulate::checked_pixel_args(args, pid, wid, &*target)
            })
            .await;
            let prepared = match prepared {
                Ok(value) => value,
                Err(_) => Err(super::pre_dispatch_refusal(
                    "element_frame_unavailable",
                    "click: the element frame could not be read; nothing was sent.",
                )),
            };
            return super::element_simulate::dispatch(
                prepared,
                element.clone(),
                |pixel_args, retained| async move {
                    let pixel_space = match super::window_points::point_space(&pixel_args) {
                        Ok(value) => value,
                        Err(refusal) => return refusal,
                    };
                    let result =
                        Box::pin(self.invoke_in(pixel_args, pixel_space, Some(&retained))).await;
                    drop(retained);
                    result
                },
            )
            .await;
        }

        // PID-routed key transitions can look correct for one AX poll and then
        // collapse to a plain click once AppKit resolves the gesture. Refuse
        // that false-success path. The explicit foreground rung uses physical
        // HID modifier transitions under an exact-window activation guard.
        if !modifiers.is_empty() && (!delivery_mode.is_foreground() || window_id.is_none()) {
            return ToolResult::error(
                "click modifiers require delivery_mode:\"foreground\" and window_id on macOS; \
                 background PID-routed events cannot preserve live modifier-key state",
            )
            .with_structured(serde_json::json!({
                "code": "background_unavailable",
                "effect": "refused",
                "escalation": {
                    "recommended": "foreground",
                    "reason": "macOS modifier clicks require exact-window HID delivery so the target observes live modifier state"
                }
            }));
        }

        if let (Some(idx), Some(wid), Some(element_guard)) =
            (element_index, window_id, element_guard)
        {
            // A double or triple click is one gesture: AXOpen or checked
            // pointer clicks, never a press or selection read back as the
            // effect.
            if count > 1 {
                if action != "press" || !modifiers.is_empty() {
                    return super::invalid_arguments(format!(
                        "click: count {count} on an element needs action press and no \
                         modifier. Nothing was sent."
                    ));
                }
                return super::element_pointer::click_element(
                    &self.state,
                    super::element_pointer::ElementClick {
                        pid,
                        window_id: wid,
                        idx,
                        element: element_guard,
                        count,
                        foreground: delivery_mode.is_foreground(),
                        cursor_key,
                        lease: None,
                    },
                )
                .await;
            }
            let element_ptr = element_guard.as_ptr();

            // ── Exact-target background gate (macOS background input v1) ──
            // The element branch is semantic AX delivery, except button=middle
            // which falls back to a routed pixel click at the element's center
            // and is therefore held to the stricter WindowPointer rung. Gate
            // BEFORE any cursor/dispatch work so a stale or sibling-owned
            // target refuses instead of acting on the wrong window.
            let mut _mutation_lease = if !delivery_mode.is_foreground() {
                let gate_action = if button_str == "middle" {
                    cua_driver_core::background_input::BackgroundAction::WindowPointer
                } else {
                    cua_driver_core::background_input::BackgroundAction::AxSemantic
                };
                match super::gate_background_window_action(pid, wid, Some(element_ptr), gate_action)
                    .await
                {
                    Ok(lease) => Some(lease),
                    Err(refusal_result) => return refusal_result,
                }
            } else {
                None
            };

            // Fast path: check the cached element against what the agent saw.
            match crate::fast_path_guard::guard_element(
                &self.state.guard_store,
                "click",
                pid,
                wid,
                &args,
                element_ptr,
                button_str == "middle",
            )
            .await
            {
                crate::fast_path_guard::Outcome::Refuse(refusal) => return *refusal,
                crate::fast_path_guard::Outcome::Proceed { summary, .. } => *fast_path = summary,
            }

            // Surface 5: button=right on the AX path → AXShowMenu (the same surface
            // the dedicated `right_click` tool dispatches). Threads through the
            // identical perform_ax_click code path with the action remapped.
            let effective_action = effective_click_action(&action, &button_str);

            // Resolve the action against what this element lists right now,
            // before the cursor glides or the window can be fronted, so a name
            // it does not offer is refused with nothing sent.
            let resolved_action = {
                let action_guard = element_guard.clone();
                let requested = effective_action.clone();
                let foreground = delivery_mode.is_foreground();
                let resolved = latency::spawn_action_blocking(move || {
                    let _span = latency::span(latency::Stage::Preflight);
                    resolve_click_action(
                        action_guard.as_ptr(),
                        &requested,
                        foreground,
                        |target| unsafe { copy_action_names(target as AXUIElementRef) },
                        |_, _, _| Ok(()),
                    )
                    .map(|(_, action)| action)
                })
                .await;
                match resolved {
                    Ok(Ok(action)) => action,
                    Ok(Err(error)) => {
                        let code = crate::input::ax_actions::element_action_refusal_code(&error)
                            .unwrap_or("invalid_arguments");
                        return super::pre_dispatch_refusal(code, format!("click: {error}"));
                    }
                    Err(error) => {
                        return super::pre_dispatch_refusal(
                            "action_unavailable",
                            format!("click: action resolution failed ({error}); nothing was sent."),
                        )
                    }
                }
            };

            // A background press or show-menu on a Chromium <select> would
            // open its menu and raise the browser window (CUA-1795): steer to
            // set_value before anything is sent.
            if !delivery_mode.is_foreground()
                && matches!(effective_action.as_str(), "press" | "show_menu")
            {
                let select_guard = element_guard.clone();
                let refusal = latency::spawn_action_blocking(move || {
                    let _span = latency::span(latency::Stage::Preflight);
                    let element = select_guard.as_ptr() as AXUIElementRef;
                    super::set_value::is_chromium_web_select(pid, wid, element).then(|| {
                        super::set_value::chromium_select_open_refusal(pid, wid, Some(idx), element)
                    })
                })
                .await
                .ok()
                .flatten();
                if let Some(refusal) = refusal {
                    return refusal;
                }
            }

            // Animate cursor to element center BEFORE firing AX action,
            // mirroring Swift's `performElementClick` → `animateAndWait(to:)`.
            let center_guard = element_guard.clone();
            // The element's screen rect rides along on the glide so motion
            // styles can time by target size and highlight the target.
            let (center, target_rect) = latency::spawn_action_blocking(move || unsafe {
                let _span = latency::span(latency::Stage::Preflight);
                let el = center_guard.as_ptr() as AXUIElementRef;
                (
                    crate::ax::bindings::element_screen_center(el),
                    element_screen_rect(el),
                )
            })
            .await
            .unwrap_or((None, None));

            // Surface 5: button=middle on the AX path has no AX equivalent.
            // Fall back to a pixel middle-click at the element's screen-space center
            // so the request still produces a real middle-button event (browser tab
            // close, autoscroll, etc.). If we can't resolve a center, error rather
            // than silently degrade to AXPress.
            if button_str == "middle" {
                if let Some(refusal) = super::refuse_if_disabled(
                    pid,
                    wid,
                    &element_guard,
                    "middle_click",
                    delivery_mode.is_foreground(),
                )
                .await
                {
                    return refusal;
                }
                let (cx, cy) = match center {
                    Some(c) => c,
                    None => {
                        return ToolResult::error(
                            "click(button=middle) on element_token: could not resolve element \
                         center for the pixel-middle-click fallback. Pass x, y directly.",
                        )
                    }
                };
                crate::cursor::overlay::send_command(
                    cursor_key.clone(),
                    cursor_overlay::OverlayCommand::PinAbove(wid as u64),
                );
                crate::cursor::overlay::animate_cursor_to_target(
                    cursor_key.clone(),
                    cx,
                    cy,
                    target_rect,
                )
                .await;
                self.state
                    .cursor_registry
                    .update_position(&cursor_key, cx, cy);
                self.state.cursor_registry.note_press(&cursor_key, cx, cy);

                let mods_owned = modifiers.clone();
                let foreground = delivery_mode.is_foreground();
                let middle_guard = element_guard.clone();
                let prompt = PromptInput::from_args(&args);
                let result = latency::spawn_action_blocking(move || {
                    let m: Vec<&str> = mods_owned.iter().map(String::as_str).collect();
                    // AppKit hit-tests the window-local stamp, so an unrouted
                    // post never reaches the control (CUA-3797). Same as the
                    // pixel path.
                    let routed_middle_click = || {
                        let (wx, wy) = crate::windows::window_bounds_by_id(wid)
                            .map(|b| (cx - b.x, cy - b.y))
                            .ok_or_else(|| {
                                anyhow::anyhow!("cannot resolve bounds for window_id {wid}")
                            })?;
                        crate::input::mouse::middle_click_at_xy_with_window_local(
                            pid, cx, cy, wx, wy, wid, &m,
                        )
                    };
                    // Re-read after any activation: the early read skips a
                    // foreground call into a background app.
                    let ensure_enabled = || {
                        ensure_sheet_target(&middle_guard)?;
                        if foreground {
                            crate::input::ax_actions::ensure_ax_action_enabled_after_activation(
                                middle_guard.as_ptr(),
                                "middle_click",
                            )
                        } else {
                            crate::input::ax_actions::ensure_ax_action_enabled(middle_guard.as_ptr(), "middle_click", false)
                        }
                    };
                    if foreground && !m.is_empty() {
                        crate::input::skylight::with_foreground_hid_activation(
                            pid as libc::pid_t,
                            wid,
                            || {
                                ensure_observed_identity(&middle_guard)?;
                                ensure_enabled()?;
                                crate::input::mouse::click_at_xy_desktop_with_modifiers_preserving_cursor(
                                    prompt, cx, cy, 1, "middle", &m,
                                )
                            },
                        )
                        .map(|()| MiddleClickDelivery::ForegroundHid)
                    } else if foreground {
                        crate::input::skylight::with_foreground_assist(
                            pid as libc::pid_t,
                            wid,
                            || {
                                ensure_observed_identity(&middle_guard)?;
                                ensure_enabled()?;
                                routed_middle_click()
                            },
                        )
                        .map(|assisted| {
                            // The helper's bool reports its SPI path, not
                            // whether the target's focus was observed.
                            if assisted {
                                MiddleClickDelivery::ForegroundAssistedCgEvent
                            } else {
                                MiddleClickDelivery::BackgroundCgEvent
                            }
                        })
                    } else {
                        ensure_observed_identity(&middle_guard)?;
                        ensure_enabled()?;
                        routed_middle_click().map(|()| MiddleClickDelivery::BackgroundCgEvent)
                    }
                })
                .await;
                return match result {
                    Ok(Ok(delivery)) => middle_click_result(pid, idx, delivery),
                    Ok(Err(e)) if e.downcast_ref::<SheetBlockedTarget>().is_some() => {
                        if foreground {
                            click_task_failure(format!("{e} Foreground activation may have changed focus; no click was sent."))
                        } else {
                            sheet_refusal()
                        }
                    },
                    Ok(Err(e)) if e.downcast_ref::<ObservedIdentityChanged>().is_some() => identity_refusal(foreground),
                    Ok(Err(e)) => crate::security_prompt::tool_result(&e)
                        .or_else(|| super::element_disabled_error(pid, wid, &e, foreground))
                        .unwrap_or_else(|| ToolResult::error(format!("Middle-click failed: {e}"))),
                    Err(e) => ToolResult::error(format!("Task error: {e}")),
                };
            }

            if let Some((cx, cy)) = center {
                // Pin overlay above target window first.
                crate::cursor::overlay::send_command(
                    cursor_key.clone(),
                    cursor_overlay::OverlayCommand::PinAbove(wid as u64),
                );
                crate::cursor::overlay::animate_cursor_to_target(
                    cursor_key.clone(),
                    cx,
                    cy,
                    target_rect,
                )
                .await;
                // Keep the registry in sync with the overlay so
                // get_agent_cursor_state reports a truthful position even when
                // the click was dispatched via the AX path (no pixel coords).
                self.state
                    .cursor_registry
                    .update_position(&cursor_key, cx, cy);
                self.state.cursor_registry.note_press(&cursor_key, cx, cy);
            }

            // The unadvertised-press selection route discovers without writing;
            // a retained candidate is gated before any selection worker runs.
            // A search that only ran out of ancestors defers its refusal for an
            // ordinary button, which may still take the checked pointer route.
            let mut deferred_selection_refusal: Option<ToolResult> = None;
            if resolved_action == "AXPress" && modifiers.is_empty() {
                let held = _mutation_lease.take();
                let leaf = element_guard.clone();
                let foreground = delivery_mode.is_foreground();
                let prepared = latency::spawn_action_blocking(move || {
                    let run = || prepare_first_selection(&leaf, idx, read_back, foreground);
                    (run(), held)
                })
                .await;
                let (route, held) = match prepared {
                    Ok(value) => value,
                    Err(error) => {
                        return super::pre_dispatch_refusal(
                            "action_unavailable",
                            format!("selection discovery failed: {error}"),
                        )
                    }
                };
                _mutation_lease = held;
                match route {
                    FirstSelectionRoute::Next => {}
                    FirstSelectionRoute::Stop(reason) => {
                        let refusal = super::pre_dispatch_refusal(
                            "action_unavailable",
                            format!("selection target is unknown: {reason}"),
                        );
                        let request = PressRequest {
                            effective_action: effective_action.clone(),
                            resolved_action: resolved_action.clone(),
                            button: button_str.clone(),
                            modifiers: modifiers.clone(),
                            foreground,
                            selection_container: false,
                        };
                        // Only a search that ran out of ancestors reads the
                        // element again; every other reason refuses as before.
                        let allows = if reason == SELECTION_ANCESTOR_LIMIT
                            && press_request_eligible(&request)
                        {
                            let facts_guard = element_guard.clone();
                            latency::spawn_action_blocking(move || {
                                let _span = latency::span(latency::Stage::Preflight);
                                selection_limit_allows_pointer(
                                    &reason,
                                    &request,
                                    &mut NativePressFacts,
                                    facts_guard.as_ptr() as AXUIElementRef,
                                )
                            })
                            .await
                            .unwrap_or(false)
                        } else {
                            false
                        };
                        if !allows {
                            return refusal;
                        }
                        deferred_selection_refusal = Some(refusal);
                    }
                    FirstSelectionRoute::Select((candidate, history)) => {
                        let prior_front = apps::frontmost_pid();
                        let snapshot = if foreground {
                            WindowChangeDetector::snapshot_without_suppression(prior_front)
                        } else {
                            WindowChangeDetector::snapshot(prior_front)
                        };
                        let (held, result) = run_live_selection_candidate(
                            SelectionSite::First,
                            _mutation_lease.take(),
                            candidate,
                            history,
                            pid,
                            wid,
                            foreground,
                        )
                        .await;
                        _mutation_lease = held;
                        let changes = snapshot.detect_sampled_async().await;
                        return match result {
                            Ok((outcome, fronted)) => {
                                finish_ax_click(outcome, fronted, foreground, &changes)
                            }
                            Err(refusal) => refusal,
                        };
                    }
                }
            }

            // A deferred refusal already proved an AXButton: the text-input
            // focus stage has nothing to do and must not act on the element.
            if deferred_selection_refusal.is_none()
                && effective_action == "press"
                && resolved_action == "AXPress"
                && modifiers.is_empty()
            {
                let foreground = delivery_mode.is_foreground();
                let (held, result) = run_live_native_focus_stage(
                    _mutation_lease.take(),
                    element_guard.clone(),
                    (idx, read_back),
                    (pid, wid),
                    foreground,
                    cua_driver_core::mutation::PriorInput::None,
                )
                .await;
                _mutation_lease = held;
                if let Some(result) = result {
                    return result;
                }
            }

            // Finder icon/list items can expose a readable AXSelected state
            // while refusing both AXSelected writes and AXPress. Resolve a
            // verified coordinate frame only for those collection-like
            // elements so perform_ax_click can cross that one failed semantic
            // rung internally and confirm the result by AX read-back.
            let selection_center = if effective_action == "press" {
                let selection_guard = element_guard.clone();
                latency::spawn_action_blocking(move || {
                    let _span = latency::span(latency::Stage::Preflight);
                    crate::input::ax_actions::nearest_container_selection_state(
                        selection_guard.as_ptr(),
                    )
                    .and_then(|_| nearest_selectable_container_center(selection_guard.as_ptr()))
                })
                .await
                .unwrap_or(None)
            } else {
                None
            };

            // A plain background press on an ordinary button that does not
            // advertise AXPress: the semantic battery would refuse it, so take
            // one checked pointer click through the element pointer route. A
            // deferred selection refusal stands for every other outcome.
            if deferred_selection_refusal.is_some()
                || (effective_action == "press" && resolved_action == "AXPress")
            {
                let request = PressRequest {
                    effective_action: effective_action.clone(),
                    resolved_action: resolved_action.clone(),
                    button: button_str.clone(),
                    modifiers: modifiers.clone(),
                    foreground: delivery_mode.is_foreground(),
                    selection_container: selection_center.is_some(),
                };
                // The request alone settles most presses: read the element
                // only when it may still take the pointer route.
                let route = if press_request_eligible(&request) {
                    let facts_guard = element_guard.clone();
                    latency::spawn_action_blocking(move || {
                        let _span = latency::span(latency::Stage::Preflight);
                        unadvertised_press_route(
                            &request,
                            &mut NativePressFacts,
                            facts_guard.as_ptr() as AXUIElementRef,
                        )
                    })
                    .await
                    .unwrap_or(UnadvertisedPressRoute::Existing)
                } else {
                    UnadvertisedPressRoute::Existing
                };
                match press_fallback_step(route, deferred_selection_refusal.take()) {
                    PressFallbackStep::Pointer => {
                        return run_checked_pointer_press(
                            &self.state,
                            _mutation_lease.take(),
                            element_guard,
                            (pid, wid, idx),
                            cursor_key,
                        )
                        .await;
                    }
                    PressFallbackStep::Refuse(refusal) => return *refusal,
                    PressFallbackStep::Continue => {}
                }
            }
            let mut selection_pixel = if let Some(screen_center) = selection_center {
                super::px_frame::resolve_or_refuse(wid)
                    .await
                    .ok()
                    .map(|frame| {
                        selection_pixel_target(screen_center, (frame.bounds.x, frame.bounds.y))
                    })
            } else {
                None
            };
            // The selection fallback delivers a routed window-local pixel
            // click — a stricter (WindowPointer) rung than the semantic gate
            // above. In background, drop the fallback rather than silently
            // escalate when the pointer rung would refuse (e.g. a
            // minimized/hidden target); the semantic path still runs.
            if selection_pixel.is_some()
                && !delivery_mode.is_foreground()
                && _mutation_lease
                    .as_ref()
                    .expect("background element actions hold the per-pid lease")
                    .gate_again(
                        wid,
                        Some(element_ptr),
                        cua_driver_core::background_input::BackgroundAction::WindowPointer,
                    )
                    .await
                    .is_err()
            {
                selection_pixel = None;
            }

            // A hollow web-content press is replaced by a routed pixel click at
            // the element's center, behind the same WindowPointer gate.
            let mut web_pixel = None;
            if effective_action == "press" && modifiers.is_empty() {
                if let Some(screen_center) = center {
                    let web_guard = element_guard.clone();
                    let hollow = latency::spawn_action_blocking(move || {
                        let el = web_guard.as_ptr();
                        press_is_hollow(&unsafe { copy_action_names(el as AXUIElementRef) }, || {
                            super::type_text::target_in_web_area(pid, Some((el, None)), Some(wid))
                        })
                    })
                    .await
                    .unwrap_or(false);
                    if hollow {
                        web_pixel =
                            super::px_frame::resolve_or_refuse(wid)
                                .await
                                .ok()
                                .map(|frame| {
                                    selection_pixel_target(
                                        screen_center,
                                        (frame.bounds.x, frame.bounds.y),
                                    )
                                });
                    }
                }
            }
            if web_pixel.is_some()
                && !delivery_mode.is_foreground()
                && _mutation_lease
                    .as_ref()
                    .expect("background element actions hold the per-pid lease")
                    .gate_again(
                        wid,
                        Some(element_ptr),
                        cua_driver_core::background_input::BackgroundAction::WindowPointer,
                    )
                    .await
                    .is_err()
            {
                web_pixel = None;
            }

            // ── Focus-suppression wrap (Swift WindowChangeDetector + FocusGuard) ──
            // Capture prior frontmost, arm the wildcard suppressor in the
            // snapshot, then arm a targeted suppressor across the AX action
            // itself via FocusGuard. After the action returns, detect any
            // new-window / foreground side-effects and append a one-liner
            // suffix matching Swift's wording.
            let foreground = delivery_mode.is_foreground();

            // Run AX work on a blocking thread (can't block async executor).
            // Use `effective_action` so button=right rewrites press → show_menu.
            let action_clone = effective_action.clone();
            let dispatch_action = resolved_action.clone();
            // Thread the resolved session cursor key into the blocking AX path
            // so its ShowFocusRect + ClickPulse land on THIS session's cursor,
            // not the shared "default" one (which would light the wrong cursor
            // and stomp default for a non-default session).
            let ck = cursor_key.clone();
            let selection_modifiers = modifiers.clone();
            // The lease travels with the blocking action and comes back with
            // its result: a cancelled caller cannot release it while the
            // action (and a text input's key hand-back) still runs.
            let action_lease = _mutation_lease.take();
            let probe_target = element_guard.clone();
            let selection_leaf = element_guard.clone();
            let clock = super::actionability::semantic_clock();
            let use_battery = matches!(
                click_semantic_intent(&resolved_action),
                super::actionability::semantic::SemanticIntent::Click
            );
            let prompt = PromptInput::from_args(&args);
            let watch_page = cua_driver_core::post_action_wait::current()
                != cua_driver_core::post_action_wait::PostActionWait::None;
            let perform = |action_lease| async move {
                let prior_front = apps::frontmost_pid();
                let snapshot = if foreground {
                    WindowChangeDetector::snapshot_without_suppression(prior_front)
                } else {
                    WindowChangeDetector::snapshot(prior_front)
                };
                let result = focus_guard::with_focus_suppressed(
                    if foreground { None } else { Some(pid) },
                    prior_front,
                    "click.AXPress",
                    || async move {
                        latency::spawn_action_blocking(move || {
                            let held = action_lease;
                            let element_ptr = element_guard.as_ptr();
                            let run = || -> anyhow::Result<(AxClickStep, bool)> {
                                if foreground {
                                    let mut outcome = None;
                                    let focus_generation = crate::input::skylight::focus_generation();
                                    let has_modifiers = !selection_modifiers.is_empty();
                                    let action = || {
                                        ensure_sheet_target(&element_guard)?;
                                        ensure_observed_identity(&element_guard)?;
                                        outcome = Some(perform_ax_click(
                                            (element_ptr, idx),
                                            (pid, wid),
                                            &action_clone,
                                            &dispatch_action,
                                            &ck,
                                            selection_pixel,
                                            web_pixel,
                                            &selection_modifiers,
                                            foreground,
                                            read_back,
                                            false,
                                            watch_page,
                                            if crate::input::skylight::focus_generation() != focus_generation {
                                                cua_driver_core::mutation::PriorInput::MayHaveDelivered
                                            } else {
                                                cua_driver_core::mutation::PriorInput::None
                                            },
                                            prompt,
                                        )?);
                                        Ok(())
                                    };
                                    let fronted = if has_modifiers {
                                        crate::input::skylight::with_foreground_hid_activation(
                                            pid as libc::pid_t,
                                            wid,
                                            action,
                                        )?;
                                        true
                                    } else {
                                        crate::input::skylight::with_foreground_assist(
                                            pid as libc::pid_t,
                                            wid,
                                            action,
                                        )?
                                    };
                                    let mut outcome = outcome.ok_or_else(|| {
                                        anyhow::anyhow!("foreground AX click did not execute")
                                    })?;
                                    if fronted || crate::input::skylight::focus_generation() != focus_generation {
                                        if let AxClickStep::NeedSelection(history) = &mut outcome {
                                            history.prior = cua_driver_core::mutation::PriorInput::MayHaveDelivered;
                                            history.press = Some(cua_driver_core::mutation::ChainResult::from_recorded(
                                                history.press.as_ref().expect("post-press history").outcomes().to_vec(), history.prior,
                                            ).expect("recorded press"));
                                        }
                                    }
                                    Ok((outcome, fronted))
                                } else {
                                    ensure_sheet_target(&element_guard)?;
                                    ensure_observed_identity(&element_guard)?;
                                    perform_ax_click(
                                        (element_ptr, idx),
                                        (pid, wid),
                                        &action_clone,
                                        &dispatch_action,
                                        &ck,
                                        selection_pixel,
                                        web_pixel,
                                        &selection_modifiers,
                                        false,
                                        read_back,
                                        watch_page,
                                        watch_page,
                                        cua_driver_core::mutation::PriorInput::None,
                                        prompt,
                                    )
                                    .map(|outcome| (outcome, false))
                                }
                            };
                            (run(), held)
                        })
                        .await
                    },
                )
                .await;
                (snapshot, result)
            };
            let (snapshot, result) = if use_battery {
                match super::actionability::dispatch_semantic(
                    &clock,
                    cua_driver_core::actionability::DEFAULT_BUDGET,
                    action_lease,
                    |lease, _| {
                        super::actionability::click_probe(lease, probe_target.clone(), pid, wid)
                    },
                    perform,
                )
                .await
                {
                    Ok(result) => result,
                    Err(refusal) => return refusal,
                }
            } else {
                match dispatch_custom_action(
                    &clock,
                    cua_driver_core::actionability::DEFAULT_BUDGET,
                    (action_lease, resolved_action),
                    |(lease, action), _| {
                        super::actionability::semantic_probe(
                            lease.as_ref(),
                            probe_target.clone(),
                            pid,
                            wid,
                            click_semantic_intent(action),
                        )
                    },
                    |(lease, _)| perform(lease),
                )
                .await
                {
                    Ok(result) => result,
                    Err(refusal) => return refusal,
                }
            };
            let result = result.map(|(outcome, held)| {
                _mutation_lease = held;
                outcome
            });

            let result = match result {
                Ok(Ok((AxClickStep::Done(outcome), fronted))) => Ok(Ok((outcome, fronted, false))),
                Ok(Ok((AxClickStep::WebUnchanged(outcome), fronted))) => {
                    Ok(Ok((outcome, fronted, true)))
                }
                Ok(Ok((AxClickStep::NeedSelection(history), fronted))) => {
                    let (held, selected) = run_live_post_press_selection(
                        _mutation_lease.take(),
                        selection_leaf,
                        history,
                        pid,
                        wid,
                        foreground,
                    )
                    .await;
                    _mutation_lease = held;
                    match selected {
                        Ok((outcome, selection_fronted)) => {
                            let (outcome, fronted) =
                                post_press_delivery(outcome, fronted, selection_fronted);
                            Ok(Ok((outcome, fronted, false)))
                        }
                        Err(refusal) => {
                            let _ = snapshot.detect_sampled_async().await;
                            return refusal;
                        }
                    }
                }
                Ok(Err(error)) => Ok(Err(error)),
                Err(error) => Err(error),
            };

            // Drop the wildcard lease + detect window/foreground side-effects.
            let changes = snapshot.detect_sampled_async().await;

            match result {
                Ok(Ok((outcome, fronted, web_unchanged))) => finish_ax_click_with_web(
                    outcome,
                    fronted,
                    delivery_mode.is_foreground(),
                    &changes,
                    web_unchanged,
                ),
                Ok(Err(e)) if e.downcast_ref::<SheetBlockedTarget>().is_some() => {
                    click_task_failure(format!(
                        "{e} Focus preparation may have sent input; no further click was sent."
                    ))
                }
                Ok(Err(e)) if e.downcast_ref::<ObservedIdentityChanged>().is_some() => {
                    identity_refusal(delivery_mode.is_foreground())
                }
                Ok(Err(e)) => match e.downcast_ref::<crate::input::ax_actions::ElementDisabled>() {
                    Some(disabled) => super::element_disabled_result(
                        pid,
                        wid,
                        disabled,
                        delivery_mode.is_foreground(),
                    ),
                    None => crate::security_prompt::tool_result(&e)
                        .unwrap_or_else(|| element_click_failure(&e)),
                },
                Err(e) => click_task_failure(format!(
                    "The accessibility click task failed ({e}); the action may have run. Read \
                     fresh state before clicking again."
                )),
            }
        } else if let (Some(mut cx), Some(mut cy)) = (x, y) {
            // ── Pixel path ─────────────────────────────────────────────────

            let mut validated_frame: Option<super::px_frame::WindowPxFrame> = None;
            if matches!(space, super::window_points::PointSpace::WindowPoints(_))
                && (capture_id.is_some() || from_zoom || debug_image_out.is_some())
            {
                return super::invalid_arguments(
                    "coordinate_space window_points cannot be combined with capture_id, from_zoom or \
                     debug_image_out: those name screenshot pixels.",
                );
            }
            if capture_id.is_some() && (from_zoom || debug_image_out.is_some()) {
                return super::invalid_arguments(
                    "click.capture_id is incompatible with from_zoom and debug_image_out; \
                     pass coordinates from the exact source capture directly.",
                );
            }

            // debug_image_out: capture fresh screenshot, overlay crosshair BEFORE
            // any coordinate translation (so it shows received coords in the same
            // space the caller was reasoning in).
            if let Some(ref dbg_path) = debug_image_out {
                if from_zoom {
                    return super::invalid_arguments(
                        "debug_image_out is incompatible with from_zoom — \
                         received (x, y) would be in zoom-crop space, not window-local.",
                    );
                }
                match window_id {
                    None => return super::invalid_arguments("debug_image_out requires window_id."),
                    Some(wid) => {
                        // Session-effective max dimension so debug_image_out
                        // matches the resize the calling session sees in
                        // get_window_state (precedence: session override > global).
                        let max_dim = self.state.session_config.effective_max_image_dimension(
                            args.opt_str("_session_id").as_deref(),
                            &self.state.config.read().unwrap(),
                        );
                        let dbg_path_c = dbg_path.clone();
                        let dbg_result = latency::spawn_action_blocking(move || {
                            let png = crate::capture::screenshot_window_bytes(wid)?;
                            let png = crate::capture::resize_png_if_needed(&png, max_dim)?;
                            crate::capture::write_crosshair_png(&png, cx, cy, &dbg_path_c)
                        })
                        .await;
                        match dbg_result {
                            Err(e) => {
                                return super::pre_dispatch_refusal(
                                    "px_capture_unavailable",
                                    format!(
                                        "debug_image_out task failed: {e}. Not dispatching click."
                                    ),
                                );
                            }
                            Ok(Err(e)) => {
                                return super::pre_dispatch_refusal(
                                    "px_capture_unavailable",
                                    format!(
                                        "debug_image_out write failed: {e}. Not dispatching click."
                                    ),
                                );
                            }
                            Ok(Ok(())) => {}
                        }
                    }
                }
            }

            if let Some(ref capture_id) = capture_id {
                let wid = match window_id {
                    Some(window_id) => window_id,
                    None => {
                        return ToolResult::error(
                            "window capture_id requires the matching pid and window_id.",
                        )
                        .with_structured(serde_json::json!({ "code": "invalid_arguments" }));
                    }
                };
                match self
                    .state
                    .capture_bindings
                    .admit_window_click(capture_id, &args, pid, wid, cx, cy)
                {
                    Ok((action_x, action_y)) => {
                        cx = action_x;
                        cy = action_y;
                    }
                    Err(refusal) => return refusal,
                }
            } else if matches!(space, super::window_points::PointSpace::WindowPoints(_)) {
                match super::window_points::to_window_pixels(
                    &self.state,
                    &args,
                    pid,
                    window_id,
                    space,
                    &[(cx, cy)],
                )
                .await
                {
                    Ok(resolved) => {
                        (cx, cy) = resolved.pixels[0];
                        validated_frame = resolved.frame;
                    }
                    Err(refusal) => return refusal,
                }
            } else {
                match super::window_click_point(
                    &self.state,
                    &args,
                    pid,
                    window_id,
                    cx,
                    cy,
                    from_zoom,
                ) {
                    Ok((wx, wy)) => {
                        cx = wx;
                        cy = wy;
                    }
                    Err(refusal) => return refusal,
                }
            }

            // ── Window-local → screen coordinate translation ──────────────────
            // `click_at_xy` accepts screen-space coordinates (top-left origin).
            // Callers supply window-local screenshot pixels; `px_frame` adds the
            // window's screen-origin (and divides out the Retina backing scale)
            // to produce the final screen position, or refuses when the window
            // has no live frame — see px_frame's module docs for why there is
            // no screen-absolute fallback.
            //
            // win_local_x/y: window-local logical-pixel coords used when the
            // Chromium recipe falls back to public PID posting. Its SkyLight
            // route uses the translated screen coordinates instead.
            let (screen_x, screen_y, win_local_x, win_local_y, frame_size) = if let Some(wid) =
                window_id
            {
                match super::window_points::frame_or_resolve(validated_frame.clone(), wid).await {
                    Ok(frame) => {
                        let (sx, sy, lx, ly) = frame.to_screen(cx, cy);
                        let frame_size = (frame.bounds.width, frame.bounds.height);
                        // A window-local point outside the live frame would
                        // dispatch onto whatever occupies that screen point —
                        // the same wrong-surface misclick class as #2237.
                        // Refuse in background, where the caller cannot see
                        // what is actually under the translated point.
                        if !delivery_mode.is_foreground() && point_outside_frame(lx, ly, frame_size)
                        {
                            return super::invalid_arguments(format!(
                                "click: window-local point ({lx:.1}, {ly:.1}) pt lies outside \
                                 window {wid}'s {:.0}×{:.0} pt frame; background delivery \
                                 refused. Re-read coordinates from a fresh get_window_state \
                                 screenshot.",
                                frame.bounds.width, frame.bounds.height
                            ));
                        }
                        (sx, sy, lx, ly, Some(frame_size))
                    }
                    Err(refusal) => return refusal,
                }
            } else {
                // No window_id → treat x,y as screen coordinates (legacy behaviour).
                (cx, cy, cx, cy, None)
            };

            // ── Exact-target background gate (macOS background input v1) ──
            // A window-addressed background pixel action targets coordinates,
            // which only mean something while the exact window is current and
            // not minimized/hidden: a stale target would let the pid-scoped
            // hit-test or routed events land on a same-process sibling. Gate
            // BEFORE the AX hit-test backend and any cursor/dispatch work.
            // delivery_mode:"foreground" stays the explicit last resort.
            let mutation_lease_held = crate::background_mutation::held_by_current_task(pid);
            let mut _mutation_lease = if !delivery_mode.is_foreground() && !mutation_lease_held {
                if let Some(wid) = window_id {
                    match super::gate_background_window_action(
                        pid,
                        wid,
                        None,
                        cua_driver_core::background_input::BackgroundAction::WindowPointer,
                    )
                    .await
                    {
                        Ok(lease) => Some(lease),
                        Err(refusal_result) => return refusal_result,
                    }
                } else {
                    None
                }
            } else {
                None
            };

            // Fast path: window guards, then the AX or pixel check at the
            // point, before the cursor moves (so hover cannot change the crop).
            let (screen_x, screen_y, win_local_x, win_local_y) = if let Some(wid) = window_id {
                match crate::fast_path_guard::guard_pixel(
                    self.state.guard_store.clone(),
                    args.opt_str("_session_id"),
                    "click",
                    pid,
                    wid,
                    (win_local_x, win_local_y),
                    (screen_x, screen_y),
                    delivery_mode.is_foreground(),
                )
                .await
                {
                    crate::fast_path_guard::Outcome::Refuse(refusal) => return *refusal,
                    crate::fast_path_guard::Outcome::Proceed { summary, relocate } => {
                        *fast_path = summary;
                        // #286: the relocated point gets the same frame check
                        // as the requested one, before anything moves.
                        match relocated_point(
                            (screen_x, screen_y, win_local_x, win_local_y),
                            relocate,
                            frame_size,
                            delivery_mode.is_foreground(),
                        ) {
                            Ok(point) => point,
                            Err((lx, ly)) => {
                                let (width, height) = frame_size.unwrap_or_default();
                                return super::invalid_arguments(format!(
                                    "click: the fast-path check relocated the window-local point \
                                     to ({lx:.1}, {ly:.1}) pt, outside window {wid}'s \
                                     {width:.0}×{height:.0} pt frame; background delivery \
                                     refused. Nothing was sent. Re-read coordinates from a \
                                     fresh get_window_state screenshot."
                                ));
                            }
                        }
                    }
                }
            } else {
                (screen_x, screen_y, win_local_x, win_local_y)
            };

            if let Some(wid) = window_id {
                let clear = latency::spawn_action_blocking(move || unsafe {
                    sheet_blocked_at_point(pid, wid, screen_x, screen_y) == Some(false)
                })
                .await
                .unwrap_or(false);
                if !clear {
                    let prior = crate::background_mutation::prior_for_current_task(pid);
                    return if action == "focus" {
                        sheet_hit_focus_refusal(prior)
                    } else {
                        project_hit_focus_refusal(sheet_refusal(), prior)
                    };
                }
            }

            // Check the relocated point before either AX or pointer delivery.
            if let Some(wid) = window_id.filter(|_| !delivery_mode.is_foreground()) {
                if let Err(refusal) =
                    super::refuse_point_under_own_popup(pid, wid, screen_x, screen_y).await
                {
                    return refusal;
                }
            }

            if !delivery_mode.is_foreground() && !simulated {
                let titlebar_hit = latency::spawn_action_blocking(move || unsafe {
                    titlebar_pixel_hit(pid, window_id, screen_x, screen_y, delivery_mode)
                })
                .await
                .unwrap_or(false);
                if titlebar_hit {
                    return super::pre_dispatch_refusal(
                        "titlebar_would_raise_window",
                        "A background pixel click on the window title bar would raise or disrupt the window. Nothing was sent.",
                    );
                }
            }

            // Pin the overlay above the target window BEFORE animating so
            // the cursor is already sandwiched correctly while it glides in.
            // Both PX deliveries below (AX hit-test and routed events) share
            // this glide, so the cursor shows whichever one lands the click.
            if let Some(wid) = window_id {
                crate::cursor::overlay::send_command(
                    cursor_key.clone(),
                    cursor_overlay::OverlayCommand::PinAbove(wid as u64),
                );
            }
            // Animate the visual cursor to the click point and wait for it to
            // arrive — mirrors Swift's `AgentCursor.shared.animateAndWait(to:)`.
            // A background pixel click on a Chromium <select> would open its
            // menu and raise the browser window (CUA-1795).
            if let Some(select_wid) = window_id.filter(|_| !delivery_mode.is_foreground()) {
                let refusal = latency::spawn_action_blocking(move || unsafe {
                    let element = element_at_screen_position(pid, screen_x, screen_y)?;
                    let refusal = (crate::ax::exact_target::element_window_ids(element)
                        .is_some_and(|window| window.is(select_wid))
                        && super::set_value::is_chromium_web_select(pid, select_wid, element))
                    .then(|| {
                        super::set_value::chromium_select_open_refusal(
                            pid, select_wid, None, element,
                        )
                    });
                    CFRelease(element as _);
                    refusal
                })
                .await
                .ok()
                .flatten();
                if let Some(refusal) = refusal {
                    return refusal;
                }
            }
            crate::cursor::overlay::animate_cursor_to(cursor_key.clone(), screen_x, screen_y).await;
            // Keep the registry in sync with the overlay (see AX path above).
            self.state
                .cursor_registry
                .update_position(&cursor_key, screen_x, screen_y);
            self.state
                .cursor_registry
                .note_press(&cursor_key, screen_x, screen_y);

            // A background PX action can still use an accessibility delivery
            // backend after resolving the requested screen point. This keeps
            // targeting (PX) orthogonal to delivery (AX) and avoids making an
            // AppKit window key merely to satisfy first-mouse rules. Web
            // content takes the routed pixel path instead (see
            // `hit_test_acts_on`).
            if let Some(hit_test_wid) = window_id.filter(|_| {
                // Keep simulated presses on the pointer route if AX eligibility expands.
                !simulated
                    && background_pixel_ax_eligible(
                        delivery_mode.is_foreground(),
                        &button_str,
                        count,
                        modifiers.is_empty(),
                        &action,
                    )
            }) {
                let focus_only = action == "focus";
                if let Err(refusal) =
                    super::window_points::recheck_now(space, window_id, validated_frame.as_ref())
                {
                    return if focus_only {
                        project_hit_focus_refusal(
                            refusal,
                            crate::background_mutation::prior_for_current_task(pid),
                        )
                    } else {
                        refusal
                    };
                }
                let dispatch_guard = match super::window_points::DispatchGuard::new(
                    space,
                    window_id,
                    validated_frame.clone(),
                ) {
                    Ok(guard) => guard,
                    Err(refusal) => {
                        return if focus_only {
                            project_hit_focus_refusal(
                                refusal,
                                crate::background_mutation::prior_for_current_task(pid),
                            )
                        } else {
                            refusal
                        }
                    }
                };
                if focus_only {
                    let prior = crate::background_mutation::prior_for_current_task(pid);
                    if _mutation_lease.is_none() && mutation_lease_held {
                        _mutation_lease = crate::background_mutation::current_lease(pid);
                    }
                    let Some(lease) = _mutation_lease.take() else {
                        return project_hit_focus_refusal(hit_focus_refusal("hit_focus_lease_unavailable", "Hit focus could not retain the process mutation lease; AXFocused was not sent."), prior);
                    };
                    let (held, result) = run_live_hit_focus_stage(
                        Some(lease),
                        dispatch_guard,
                        (pid, hit_test_wid),
                        (screen_x, screen_y),
                        prior,
                    )
                    .await;
                    _mutation_lease = held;
                    return match result {
                        Ok(hit) => {
                            crate::cursor::overlay::send_command(
                                cursor_key.clone(),
                                cursor_overlay::OverlayCommand::ClickPulse {
                                    x: screen_x,
                                    y: screen_y,
                                },
                            );
                            px_ax_press_result("focused", None, hit)
                        }
                        Err(refusal) => refusal,
                    };
                }
                let ax_result = latency::spawn_action_blocking(move || unsafe {
                    let Some(element) = element_at_screen_position(pid, screen_x, screen_y) else {
                        return Ok::<PxAxPress, anyhow::Error>(PxAxPress::FallThrough);
                    };
                    // The pid-scoped hit-test can resolve an element from a
                    // same-process sibling overlapping the requested point.
                    // Require proven ancestry in the requested window before
                    // acting; otherwise fall through to the routed pixel path
                    // (already gated for this exact window).
                    if !crate::ax::exact_target::element_window_ids(element)
                        .is_some_and(|window| window.is(hit_test_wid))
                    {
                        CFRelease(element as _);
                        return Ok(PxAxPress::FallThrough);
                    }
                    if !background_hit_uses_ax(focus_only) {
                        CFRelease(element as _);
                        return Ok(PxAxPress::FallThrough);
                    }
                    let hit = pointer_hit(element);
                    if !hit_test_acts_on(
                        focus_only,
                        || {
                            copy_string_attr(element, "AXRole").as_deref() == Some("AXWebArea")
                                || ancestor_roles(element)
                                    .iter()
                                    .any(|role| role == "AXWebArea")
                        },
                        || crate::ax::bindings::copy_action_names(element),
                    ) {
                        CFRelease(element as _);
                        return Ok(PxAxPress::FallThrough);
                    }
                    // Last, after the hit test and its checks: the window must
                    // still be where the window points were translated.
                    if let Err(moved) = super::window_points::check_guard(&dispatch_guard) {
                        CFRelease(element as _);
                        return Err(moved.into());
                    }
                    let delivered =
                        match ax_press_with_ancestors(element, &dispatch_guard, pid, reads) {
                            Ok(AxPressOutcome::Delivered(evidence)) => {
                                PxAxPress::Delivered(evidence, hit)
                            }
                            Ok(AxPressOutcome::Unavailable) => PxAxPress::FallThrough,
                            Ok(AxPressOutcome::SheetBlocked) => {
                                CFRelease(element as _);
                                return Err(SheetBlockedTarget.into());
                            }
                            Ok(AxPressOutcome::Indeterminate) => {
                                CFRelease(element as _);
                                return Ok(PxAxPress::Indeterminate(hit));
                            }
                            Ok(AxPressOutcome::NotDelivered(error)) => {
                                CFRelease(element as _);
                                return Err(ClickWriteFailure {
                                    message: format!("AX action returned {error}"),
                                    disposition:
                                        cua_driver_contract::ErrorDisposition::NOT_DELIVERED,
                                }
                                .into());
                            }
                            Err(moved) => {
                                CFRelease(element as _);
                                return Err(moved.into());
                            }
                        };
                    CFRelease(element as _);
                    Ok(delivered)
                })
                .await;
                if let Ok(Err(error)) = &ax_result {
                    if let Some(refusal) = super::window_points::moved_refusal(error, space) {
                        return refusal;
                    }
                }
                match ax_result {
                    Ok(Ok(PxAxPress::Delivered(evidence, hit))) => {
                        crate::cursor::overlay::send_command(
                            cursor_key.clone(),
                            cursor_overlay::OverlayCommand::ClickPulse {
                                x: screen_x,
                                y: screen_y,
                            },
                        );
                        let label = if focus_only { "focused" } else { "pressed" };
                        return px_ax_press_result(label, evidence, hit);
                    }
                    Ok(Ok(PxAxPress::FallThrough)) if focus_only => {
                        return ToolResult::error(
                            "Background PX focus is unavailable at the requested point.".to_owned(),
                        )
                        .with_structured(serde_json::json!({
                            "code": "background_unavailable"
                        }));
                    }
                    Ok(Err(error)) if !focus_only => {
                        if error.is::<SheetBlockedTarget>() {
                            return sheet_refusal();
                        }
                        if let Some(failure) = error.downcast_ref::<ClickWriteFailure>() {
                            if failure.disposition
                                == cua_driver_contract::ErrorDisposition::NOT_DELIVERED
                            {
                                return super::pre_dispatch_refusal(
                                    "action_unavailable",
                                    format!("Background PX action failed: {error}"),
                                )
                                .with_disposition(failure.disposition);
                            }
                            return ToolResult::error(format!(
                                "Background PX action failed: {error}"
                            ))
                            .with_disposition(failure.disposition);
                        }
                        // The AX task may have failed after an action: do
                        // not fall through to a second (pixel) click.
                        return ToolResult::text(format!(
                            "The accessibility action for the background click failed ({error});                              it may have run. Read fresh state before clicking again."
                        ))
                        .with_structured(serde_json::json!({
                            "path": "ax",
                            "effect": "unverifiable",
                            "code": "ax_action_unverified",
                        }))
                        .with_action_record(
                            cua_driver_core::action_record::ActionExecutionRecord::builder(
                                cua_driver_core::action_record::ActionEffect::Unverifiable,
                                cua_driver_core::action_record::ActionTransport::MacosAxAction,
                                cua_driver_core::action_record::RequestedDelivery::Background,
                            )
                            .actual_delivery(cua_driver_core::action_record::ActualDelivery::Background)
                            .build()
                            .expect("ax unverifiable record is valid"),
                        );
                    }
                    Ok(Err(error)) if focus_only => {
                        if let Some(failure) = error.downcast_ref::<ClickWriteFailure>() {
                            if failure.disposition
                                == cua_driver_contract::ErrorDisposition::NOT_DELIVERED
                            {
                                return super::pre_dispatch_refusal(
                                    "background_unavailable",
                                    format!("Background PX focus failed: {error}"),
                                )
                                .with_disposition(failure.disposition);
                            }
                        }
                        let mut result =
                            ToolResult::error(format!("Background PX focus failed: {error}"))
                                .with_structured(serde_json::json!({
                                    "code": "background_unavailable"
                                }));
                        if let Some(failure) = error.downcast_ref::<ClickWriteFailure>() {
                            result = result.with_disposition(failure.disposition);
                        }
                        return result;
                    }
                    Ok(Ok(PxAxPress::Indeterminate(hit))) => {
                        // (path and record below)

                        // An AX action may have been delivered: do NOT fall
                        // through to a second (pixel) click.
                        return ToolResult::text(
                            "The accessibility action for the background click may have run,                              but its selection could not be confirmed. Read fresh state before                              clicking again."
                                .to_owned(),
                        )
                        .with_structured({
                            let mut structured = serde_json::json!({
                                "path": "ax",
                                "effect": "unverifiable",
                                "code": "ax_action_unverified",
                            });
                            if let Some(hit) = hit {
                                structured["hit"] = hit;
                            }
                            structured
                        })
                        .with_action_record(
                            cua_driver_core::action_record::ActionExecutionRecord::builder(
                                cua_driver_core::action_record::ActionEffect::Unverifiable,
                                cua_driver_core::action_record::ActionTransport::MacosAxAction,
                                cua_driver_core::action_record::RequestedDelivery::Background,
                            )
                            .actual_delivery(cua_driver_core::action_record::ActualDelivery::Background)
                            .build()
                            .expect("ax unverifiable record is valid"),
                        );
                    }
                    Err(error) if !focus_only => {
                        // The task itself failed: it may have run an AX
                        // action first, so no pixel retry either.
                        return ToolResult::text(format!(
                            "The accessibility click task failed ({error}); it may have run.                              Read fresh state before clicking again."
                        ))
                        .with_structured(serde_json::json!({
                            "path": "ax",
                            "effect": "unverifiable",
                            "code": "ax_action_unverified",
                        }))
                        .with_action_record(
                            cua_driver_core::action_record::ActionExecutionRecord::builder(
                                cua_driver_core::action_record::ActionEffect::Unverifiable,
                                cua_driver_core::action_record::ActionTransport::MacosAxAction,
                                cua_driver_core::action_record::RequestedDelivery::Background,
                            )
                            .actual_delivery(cua_driver_core::action_record::ActualDelivery::Unknown)
                            .build()
                            .expect("ax unverifiable record is valid"),
                        );
                    }
                    Err(error) if focus_only => {
                        // The focus task may have failed after an AX focus:
                        // no pixel fallback, and no success for the caller's
                        // focus ladder.
                        return ToolResult::error(format!(
                            "The accessibility focus task failed ({error}); it may have run.                              Read fresh state before focusing again."
                        ))
                        .with_structured(serde_json::json!({
                            "path": "ax",
                            "effect": "unverifiable",
                            "code": "ax_action_unverified",
                        }))
                        .with_action_record(
                            cua_driver_core::action_record::ActionExecutionRecord::builder(
                                cua_driver_core::action_record::ActionEffect::Unverifiable,
                                cua_driver_core::action_record::ActionTransport::MacosAxAction,
                                cua_driver_core::action_record::RequestedDelivery::Background,
                            )
                            .actual_delivery(cua_driver_core::action_record::ActualDelivery::Unknown)
                            .build()
                            .expect("ax unverifiable record is valid"),
                        );
                    }
                    _ => {}
                }
            }

            // Resolve the effective delivery posture before observation. A
            // requested foreground click without a window id still degrades to
            // background, matching the existing contract and result label.
            let fg = delivery_mode.is_foreground() && window_id.is_some();
            // Background delivery cannot satisfy a toolkit that reads the
            // hardware pointer; refuse before any activation or dispatch.
            if let Err(refusal) =
                super::window_points::recheck_now(space, window_id, validated_frame.as_ref())
            {
                return refusal;
            }
            let gesture = if button_str == "left" && modifiers.is_empty() {
                super::pixel_route::PointerGesture::LeftClick
            } else {
                super::pixel_route::PointerGesture::Other
            };
            let route =
                match super::pixel_route::resolve(pid, fg, window_id, "mouse_click", gesture).await
                {
                    Ok(route) => route,
                    Err(refusal) => return refusal,
                };
            let activation_policy = pixel_activation_policy(&button_str, fg, window_id.is_some());
            if let Err(refusal) = super::refuse_if_system_drag_session("click") {
                return refusal;
            }
            if let Some(wid) = window_id {
                if let Err(refusal) =
                    super::refuse_if_background_off_space(fg, pid, wid, "click")
                {
                    return refusal;
                }
            }
            let compositor_wake = window_id.map(|wid| {
                crate::input::skylight::probe_occluded_web_compositor(pid as libc::pid_t, wid, fg)
            });
            let target_stamp = crate::ax::enablement::process_start_stamp(pid);
            // ── Focus-suppression wrap (Swift WindowChangeDetector + FocusGuard) ──
            // A pixel click can land on a "Sign In" button that opens a sheet
            // or a Safari link that activates a new tab — same side-effect
            // shape as the AX path, so we wrap identically.
            let prelude_cursor = cursor_key.clone();
            let (prior_front, restore_baseline, prepared) = capture_before_pixel_prelude(
                apps::frontmost_pid,
                super::pixel_restore::RestoreBaseline::capture,
                |prior_front| async move {
                    let snapshot = match activation_policy {
                        PixelActivationPolicy::SuppressTarget => {
                            WindowChangeDetector::snapshot(prior_front)
                        }
                        PixelActivationPolicy::AllowTargetWithoutRaise => {
                            WindowChangeDetector::snapshot_allowing_activation(prior_front, pid)
                        }
                        PixelActivationPolicy::ForegroundAssist => {
                            WindowChangeDetector::snapshot_without_suppression(prior_front)
                        }
                    };

                    // A raw click can open a menu (a popup drawn without AX, a canvas
                    // context menu); keep the user's key focus if it does.
                    let _key_focus = if fg {
                        None
                    } else {
                        latency::spawn_blocking(move || crate::key_focus_guard::protect(pid))
                            .await
                            .ok()
                            .flatten()
                    };

                    // The user's key window, read before the click, so the restore
                    // below hands key status back to exactly that window.
                    let prior_key_wid = match prior_front {
                        Some(prior)
                            if activation_policy
                                == PixelActivationPolicy::AllowTargetWithoutRaise
                                && prior != pid =>
                        {
                            latency::spawn_action_blocking(move || {
                                crate::input::skylight::key_window_of_pid(prior)
                            })
                            .await
                            .ok()
                            .flatten()
                        }
                        _ => None,
                    };

                    // Restore the Swift background-click prologue that was left
                    // disconnected in the original Rust port. It makes an opaque
                    // target AppKit-active without raising/restacking its window.
                    // Re-pin after the focus record because changing AppKit
                    // active state can disturb overlay ordering.
                    let focus_without_raise = if activation_policy
                        == PixelActivationPolicy::AllowTargetWithoutRaise
                    {
                        let wid = window_id.expect("activation policy requires window_id");
                        match latency::spawn_action_blocking(move || {
                            // A key hand-back still running would move key focus under
                            // this action's focus record: send nothing instead.
                            crate::input::skylight::await_key_restores().then(|| {
                                crate::input::mouse::prepare_background_pixel_click_fast(pid, wid)
                            })
                        })
                        .await
                        {
                            Ok(None) => {
                                return Err(super::key_restore_pending_refusal(
                                    "click",
                                    Some(pid),
                                    Some(wid),
                                ));
                            }
                            Ok(Some(activated)) => {
                                if !activated
                                    && crate::input::skylight::windowserver_connection_invalid()
                                {
                                    return Err(super::windowserver_connection_refusal(
                                        pid,
                                        Some(wid),
                                    ));
                                }
                                crate::cursor::overlay::send_command(
                                    prelude_cursor.clone(),
                                    cursor_overlay::OverlayCommand::PinAbove(wid as u64),
                                );
                                activated
                            }
                            Err(error) => {
                                return Err(ToolResult::error(format!(
                                    "Background click activation task failed: {error}"
                                )));
                            }
                        }
                    } else {
                        false
                    };

                    Ok::<_, ToolResult>((snapshot, _key_focus, prior_key_wid, focus_without_raise))
                },
            )
            .await;
            let (snapshot, _key_focus, prior_key_wid, focus_without_raise) = match prepared {
                Ok(prepared) => prepared,
                Err(refusal) => return refusal,
            };
            let expected_front = prior_front;

            // Pulse only after the activation settle so it visually coincides
            // with the real target click rather than the private focus prelude.
            crate::cursor::overlay::send_command(
                cursor_key.clone(),
                cursor_overlay::OverlayCommand::ClickPulse {
                    x: screen_x,
                    y: screen_y,
                },
            );

            let mods_owned = modifiers.clone();
            let prompt = PromptInput::from_args(&args);
            // Surface 5: route to the right/middle CGEvent primitives when
            // button != left. Left-button path stays on the existing Chromium-
            // routed `click_at_xy_with_window_local` for back-compat.
            let button_kind = button_str.clone();
            let simulated_sheet_target = simulated_target.cloned();
            let dispatch_guard = match super::window_points::DispatchGuard::new(
                space,
                window_id,
                validated_frame.clone(),
            ) {
                Ok(guard) => guard,
                Err(refusal) => return refusal,
            };
            let result = focus_guard::with_focus_suppressed(
                if activation_policy == PixelActivationPolicy::SuppressTarget {
                    Some(pid)
                } else {
                    None
                },
                prior_front,
                "click.pixel",
                || async move {
                    latency::spawn_action_blocking(move || {
                        // What a background left click may change, read right
                        // before it goes out. A HID click (foreground) resets
                        // the physical-input clock itself, so it never gets
                        // evidence and is not probed.
                        let mut probe = window_id
                            .filter(|_| {
                                // A multi-click's selection read-back would
                                // prove only its first click.
                                route != PixelClickRoute::ForegroundHid
                                    && button_kind == "left"
                                    && count == 1
                            })
                            .map(|wid| unsafe {
                                ClickProbe::at_point(pid, wid, screen_x, screen_y, reads)
                            });
                        // The element under the point, read before the post.
                        let (hit, sensitive_hit) = match probe.as_ref() {
                            Some(probe) => (probe.hit(), probe.sensitive_hit()),
                            None => {
                                let mut observed_sensitive = None;
                                let hit = window_id.and_then(|wid| unsafe {
                                    element_in_window_at(pid, wid, screen_x, screen_y).and_then(
                                        |(element, _)| {
                                            observed_sensitive = observe_ax_sensitive_element(
                                                element.0,
                                                Some(wid),
                                            );
                                            pointer_hit(element.0)
                                        },
                                    )
                                });
                                if hit.is_none() {
                                    cua_driver_core::snapshot_compaction::observe_global_sensitive_hit(
                                        None,
                                    );
                                }
                                (hit, observed_sensitive)
                            }
                        };
                        if let Some(probe) = probe.as_mut() {
                            probe.own_post_starts();
                        }
                        let do_click = move || -> anyhow::Result<()> {
                            if let Some(target) = &simulated_sheet_target {
                                ensure_sheet_target(target)?;
                            }
                            let blocked = match window_id {
                                Some(wid) => unsafe { sheet_blocked_at_point(pid, wid, screen_x, screen_y) },
                                None => Some(false),
                            };
                            dispatch_with_sheet_evidence(blocked, || {
                            super::window_points::check_guard(&dispatch_guard)?;
                            let m: Vec<&str> = mods_owned.iter().map(String::as_str).collect();
                            if route == PixelClickRoute::ForegroundHid {
                                // Warp the hardware pointer to the mapped global
                                // point and post at the HID tap. The pointer stays
                                // at the target, as on Windows and X11, so apps that
                                // read the pointer when handling the event see it.
                                return crate::input::mouse::click_at_xy_desktop_with_modifiers(
                                    prompt,
                                    screen_x,
                                    screen_y,
                                    count,
                                    &button_kind,
                                    &m,
                                );
                            }
                            match button_kind.as_str() {
                                "right" => {
                                    if let Some(wid) = window_id {
                                        return crate::input::mouse::right_click_at_xy_with_window_local(
                                            pid, screen_x, screen_y, win_local_x, win_local_y, wid, &m,
                                        );
                                    }
                                    crate::input::mouse::right_click_at_xy(pid, screen_x, screen_y, &m)
                                }
                                "middle" => {
                                    if let Some(wid) = window_id {
                                        return crate::input::mouse::middle_click_at_xy_with_window_local(
                                            pid, screen_x, screen_y, win_local_x, win_local_y, wid, &m,
                                        );
                                    }
                                    crate::input::mouse::middle_click_at_xy(pid, screen_x, screen_y, &m)
                                }
                                // "left" (default) or anything else — preserve legacy left-click path.
                                _ => {
                                    // When we know the window_id, use the targeted primitive so
                                    // foreground delivery can stamp window-local coordinates and
                                    // background delivery can retain the translated screen point
                                    // while adding Chromium routing fields (f40, f51, f58, f91, f92).
                                    if let Some(wid) = window_id {
                                        if !fg {
                                            return crate::input::mouse::click_background_pixel_fast(
                                                pid, (screen_x, screen_y), (win_local_x, win_local_y),
                                                wid, count, &m,
                                                &mut || dispatch_with_sheet_evidence(
                                                    unsafe { sheet_blocked_at_point(pid, wid, screen_x, screen_y) },
                                                    || super::window_points::check_guard(&dispatch_guard).map_err(Into::into),
                                                ),
                                            );
                                        }
                                        return crate::input::mouse::click_at_xy_with_window_local(
                                            pid, screen_x, screen_y,
                                            win_local_x, win_local_y,
                                            wid, count, &m,
                                            crate::input::mouse::WindowClickDelivery::from_foreground(fg),
                                        );
                                    }
                                    crate::input::mouse::click_at_xy(pid, screen_x, screen_y, count, &m)
                                }
                            }
                            })
                        };
                        // Foreground rung: front the exact window → HID click →
                        // restore the prior front process. The HID tap has no
                        // pid addressing, so activation must be proven (the
                        // window is AX-focused) or no input is sent.
                        match (route, window_id) {
                            (PixelClickRoute::ForegroundHid, Some(wid)) => {
                                crate::input::skylight::with_foreground_hid_activation(
                                    pid as libc::pid_t,
                                    wid,
                                    do_click,
                                )
                            }
                            _ => do_click(),
                        }
                        .map(|()| {
                            if let Some(probe) = probe.as_mut() {
                                probe.own_post_finished();
                            }
                            (probe, hit, sensitive_hit)
                        })
                    })
                    .await
                },
            )
            .await;
            // Watch the click's effect from now, while the focus restore and
            // the window watch below run: the observation has its own
            // deadline from delivery.
            let mut hit = None;
            let mut sensitive_hit = None;
            let (result, observing) = match result {
                Ok(Ok((probe, posted_hit, posted_sensitive))) => {
                    hit = posted_hit;
                    sensitive_hit = posted_sensitive;
                    (
                        Ok(Ok(())),
                        probe.map(|probe| latency::spawn_action_blocking(move || probe.observe())),
                    )
                }
                Ok(Err(error)) => (Ok(Err(error)), None),
                Err(error) => (Err(error), None),
            };

            if activation_policy == PixelActivationPolicy::AllowTargetWithoutRaise
                && prior_front == Some(pid)
            {
                let epoch = super::pixel_restore::current_epoch().expect("input admission");
                super::pixel_restore::global().update_existing_target(
                    pid,
                    window_id,
                    target_stamp,
                    epoch,
                );
            }
            if activation_policy == PixelActivationPolicy::AllowTargetWithoutRaise
                && prior_front != Some(pid)
            {
                let epoch = super::pixel_restore::current_epoch().expect("input admission");
                super::pixel_restore::spawn_restore(
                    super::pixel_restore::global(),
                    super::pixel_restore::SpawnRestore {
                        pid,
                        epoch,
                        expected_front,
                        baseline: restore_baseline,
                        window_id,
                        target_stamp,
                    },
                    Arc::new(super::pixel_restore::SystemRestoreProbe),
                    move |target_pid, target_window| async move {
                        super::pixel_focus::restore_user_focus_after_background_pixel_now(
                            target_pid,
                            prior_front,
                            prior_key_wid,
                            target_window,
                            focus_without_raise,
                            Some((restore_baseline, expected_front)),
                        )
                        .await
                    },
                );
            }

            let changes = snapshot.detect_sampled_async().await;
            if let Ok(Err(error)) = &result {
                if let Some(refusal) = super::window_points::moved_refusal(error, space) {
                    return refusal;
                }
            }

            let button_label = match (button_str.as_str(), count) {
                ("right", _) => "right-click",
                ("middle", _) => "middle-click",
                (_, 2) => "double-click",
                (_, 3) => "triple-click",
                _ => "click",
            };
            match result {
                Ok(Ok(())) => {
                    let evidence = match observing {
                        Some(observing) => observing.await.ok().flatten(),
                        None => None,
                    };
                    let target = if route == PixelClickRoute::ForegroundHid {
                        format!("at screen-point ({screen_x:.0},{screen_y:.0}) for pid {pid}")
                    } else {
                        format!("to pid {pid}")
                    };
                    let read_back = evidence
                        .map(|evidence| format!(" Read back: {}.", evidence.detail()))
                        .unwrap_or_default();
                    let mut structured = serde_json::json!({
                        "path": super::pixel_route::path_label(route),
                        "verified": evidence.is_some(),
                        "effect": if evidence.is_some() { "confirmed" } else { "unverifiable" },
                        "focus_without_raise": focus_without_raise
                    });
                    if let Some(hit) = hit {
                        structured["hit"] = hit;
                    }
                    cua_driver_core::snapshot_compaction::attach_sensitive_field_event(
                        &mut structured,
                        sensitive_hit.as_ref(),
                    );
                    let result = ToolResult::text(format!(
                        "✅ Posted {button_label} {target} ({}).{read_back}{}",
                        super::pixel_route::delivery_note(route),
                        changes.result_suffix()
                    ));
                    if let Some(evidence) = evidence {
                        structured["evidence"] = serde_json::json!([evidence.structured()]);
                    }
                    if let Some(wake) = compositor_wake.filter(|w| w.should_annotate()) {
                        structured["compositor_wake"] = wake.to_json();
                    }
                    result.with_structured(structured).with_action_record(
                        pixel_click_action_record(
                            route,
                            delivery_mode.is_foreground(),
                            evidence,
                            &changes,
                        ),
                    )
                }
                Ok(Err(e)) => match crate::security_prompt::tool_result(&e) {
                    Some(refusal) => refusal,
                    None if e
                        .downcast_ref::<crate::input::mouse::TargetCheckFailed>()
                        .is_some() =>
                    {
                        pixel_target_check_failure(
                            e.downcast_ref::<crate::input::mouse::TargetCheckFailed>()
                                .expect("checked type"),
                        )
                    }
                    None if e.downcast_ref::<SheetBlockedTarget>().is_some() => {
                        click_task_failure(format!(
                            "{e} Focus preparation may have sent input; no further click was sent."
                        ))
                    }
                    None if route == PixelClickRoute::ForegroundHid => {
                        super::pixel_route::foreground_unavailable(
                            button_label,
                            window_id.unwrap_or_default(),
                            &e.to_string(),
                        )
                    }
                    None => ToolResult::error(format!("{button_label} failed: {e}")),
                },
                Err(e) => click_task_failure(format!(
                    "The {button_label} task failed ({e}); the click may have been posted. Read \
                     fresh state before clicking again."
                )),
            }
        } else {
            super::invalid_arguments("Provide either element_token or (x + y). pid is required for x,y clicks; an element_token carries its own pid.")
        }
    }
}

// ── AX click implementation (blocking) ───────────────────────────────────────

/// Structured result of an element click from what `perform_ax_click`
/// reported.
///
/// AX dispatch went through, but AXPerformAction returning success does not
/// confirm the on-screen effect (many elements no-op silently). A click is
/// never driver-verifiable (no read-back) → verified:false stays for
/// back-compat. The tri-state `effect` is the richer signal:
///   * suspected_noop — the element didn't advertise the action, so the press
///     likely did nothing → cross to vision/pixel.
///   * unverifiable — dispatched, the driver just can't confirm; the caller
///     verifies via screenshot.
fn ax_click_structured(
    selection_via_pixel: bool,
    fronted: bool,
    evidence: Option<ClickEvidence>,
    suspected_noop: bool,
) -> serde_json::Value {
    let verified = evidence.is_some();
    let mut structured = serde_json::json!({
        "path": if selection_via_pixel {
            if fronted { "cgevent_fg" } else { "cgevent" }
        } else if fronted {
            "ax_fg"
        } else {
            "ax"
        },
        "verified": verified,
        "effect": if verified {
            "confirmed"
        } else if suspected_noop {
            "suspected_noop"
        } else {
            "unverifiable"
        },
    });
    if let Some(evidence) = evidence {
        structured["evidence"] = serde_json::json!([evidence.structured()]);
    }
    if suspected_noop {
        structured["escalation"] = serde_json::json!({
            "recommended": "px",
            "reason": "element does not advertise this action — the \
                       AX press likely no-op'd. Do an element px \
                       action: click by pixel (x,y) off the \
                       screenshot from get_window_state."
        });
    }
    structured
}

/// `perform_ax_click`'s outcome: `(summary_text, suspected_noop,
/// selection_verified, selection_via_pixel)`.
type AxClickOutcome = (String, bool, Option<ClickEvidence>, bool);

/// A window-local point outside a window's live frame (width, height in
/// points): a background click there would land on whatever occupies that
/// screen point (the #2237 wrong-surface class).
fn point_outside_frame(lx: f64, ly: f64, (width, height): (f64, f64)) -> bool {
    lx < 0.0 || ly < 0.0 || lx > width || ly > height
}

/// #286: where a fast-path relocation moves a click, as
/// `(screen_x, screen_y, local_x, local_y)`. A background click whose
/// relocated window-local point leaves the frame is refused with that point;
/// a foreground click keeps it (the caller can see the screen).
fn relocated_point(
    point: (f64, f64, f64, f64),
    relocate: Option<(f64, f64)>,
    frame_size: Option<(f64, f64)>,
    foreground: bool,
) -> Result<(f64, f64, f64, f64), (f64, f64)> {
    let Some((dx, dy)) = relocate else {
        return Ok(point);
    };
    let (sx, sy, lx, ly) = point;
    let (lx, ly) = (lx + dx, ly + dy);
    if !foreground && frame_size.is_some_and(|frame| point_outside_frame(lx, ly, frame)) {
        return Err((lx, ly));
    }
    Ok((sx + dx, sy + dy, lx, ly))
}

/// Which click write a gated dispatch guards: the first selection, the
/// selection after a press, a native text focus, or a hit-tested focus.
#[derive(Clone, Copy, Debug)]
enum SelectionSite {
    First,
    PostPress,
    NativeFocus,
    HitFocus,
}

/// Wait for the actionability gate on `candidate`, then run `write` once.
/// Shared by every gated click write (selection and focus), named by `site`.
async fn dispatch_gated_write<C, P, A, F, T>(
    site: SelectionSite,
    clock: &(impl cua_driver_core::actionability::Clock + Sync),
    budget: std::time::Duration,
    prior: cua_driver_core::mutation::PriorInput,
    candidate: C,
    mut probe: P,
    write: A,
) -> Result<T, cua_driver_core::actionability::ActionabilityReport>
where
    C: Sync,
    P: for<'a> FnMut(
            &'a C,
            std::time::Duration,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = cua_driver_core::actionability::ActionabilityReport,
                    > + Send
                    + 'a,
            >,
        > + Send,
    A: FnOnce(C) -> F,
    F: std::future::Future<Output = T>,
{
    let report = super::actionability::wait(
        clock,
        budget,
        prior == cua_driver_core::mutation::PriorInput::MayHaveDelivered,
        |remaining| probe(&candidate, remaining),
    )
    .await;
    match report.verdict {
        cua_driver_core::actionability::Verdict::Pass => Ok(write(candidate).await),
        cua_driver_core::actionability::Verdict::Terminal { code, .. } => {
            tracing::debug!(?site, code, "click write refused by its actionability gate");
            Err(report)
        }
        cua_driver_core::actionability::Verdict::Transient { .. } => {
            unreachable!("wait returns a terminal verdict")
        }
    }
}

enum SelectionStageError<E> {
    Discovery(E),
    Refused(Box<cua_driver_core::actionability::ActionabilityReport>),
}

async fn run_selection_candidate<C, P, A, F, T>(
    site: SelectionSite,
    clock: &(impl cua_driver_core::actionability::Clock + Sync),
    budget: std::time::Duration,
    prior: cua_driver_core::mutation::PriorInput,
    context: C,
    probe: P,
    write: A,
) -> Result<T, cua_driver_core::actionability::ActionabilityReport>
where
    C: Sync,
    P: for<'a> FnMut(
            &'a C,
            std::time::Duration,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = cua_driver_core::actionability::ActionabilityReport,
                    > + Send
                    + 'a,
            >,
        > + Send,
    A: FnOnce(C) -> F,
    F: std::future::Future<Output = T>,
{
    dispatch_gated_write(site, clock, budget, prior, context, probe, write).await
}

async fn run_post_press_selection<C, D, E, P, A, F, T>(
    clock: &(impl cua_driver_core::actionability::Clock + Sync),
    budget: std::time::Duration,
    prior: cua_driver_core::mutation::PriorInput,
    discovery: D,
    probe: P,
    write: A,
) -> Result<T, SelectionStageError<E>>
where
    C: Sync,
    D: std::future::Future<Output = Result<C, E>>,
    P: for<'a> FnMut(
            &'a C,
            std::time::Duration,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = cua_driver_core::actionability::ActionabilityReport,
                    > + Send
                    + 'a,
            >,
        > + Send,
    A: FnOnce(C) -> F,
    F: std::future::Future<Output = T>,
{
    let context = discovery.await.map_err(SelectionStageError::Discovery)?;
    run_selection_candidate(
        SelectionSite::PostPress,
        clock,
        budget,
        prior,
        context,
        probe,
        write,
    )
    .await
    .map_err(|report| SelectionStageError::Refused(Box::new(report)))
}

#[derive(Clone)]
struct ClickHistory {
    prior: cua_driver_core::mutation::PriorInput,
    press: Option<cua_driver_core::mutation::ChainResult>,
    press_error: Option<crate::ax::bindings::AXError>,
    idx: usize,
    role: String,
    title: String,
    read_back: bool,
}

enum AxClickStep {
    Done(AxClickOutcome),
    WebUnchanged(AxClickOutcome),
    NeedSelection(ClickHistory),
}

struct SelectionCandidate {
    target: crate::ax::snapshot::RetainedElement,
    role: String,
}

struct NativeFocusCandidate {
    target: crate::ax::snapshot::RetainedElement,
    role: String,
    title: String,
    idx: usize,
    read_back: bool,
}

enum NativeFocusRoute {
    Next,
    Ready(NativeFocusCandidate),
    Refused(String),
}

fn focus_capability(
    evidence: cua_driver_core::actionability::Evidence<bool>,
) -> Result<(), String> {
    use cua_driver_core::actionability::Evidence;
    match evidence {
        Evidence::Known(true) => Ok(()),
        Evidence::Known(false) => Err("AXFocused is not settable".into()),
        Evidence::Absent => Err("AXFocused capability is absent".into()),
        Evidence::Unknown(reason) => Err(format!("AXFocused capability is unknown: {reason}")),
    }
}

fn focus_capability_refusal(
    evidence: cua_driver_core::actionability::Evidence<bool>,
) -> Option<NativeFocusRoute> {
    focus_capability(evidence)
        .err()
        .map(NativeFocusRoute::Refused)
}

fn native_focus_recheck(
    bound: bool,
    role_matches: bool,
    capability: cua_driver_core::actionability::Evidence<bool>,
    proven_native: bool,
) -> bool {
    bound && role_matches && focus_capability(capability).is_ok() && proven_native
}

fn prepare_native_focus(
    leaf: &crate::ax::snapshot::RetainedElement,
    idx: usize,
    pid: i32,
    window_id: u32,
    read_back: bool,
    foreground: bool,
) -> NativeFocusRoute {
    use crate::ax::actionability::{NativeReader, Reader};
    use cua_driver_core::actionability::Evidence;
    let ptr = leaf.as_ptr() as AXUIElementRef;
    let role = match NativeReader.string(ptr, "AXRole") {
        Evidence::Known(role) if !role.is_empty() && role != "AXUnknown" => role,
        _ => return NativeFocusRoute::Refused("AXRole is unknown".into()),
    };
    if !text_input_click_role(&role)
        || unsafe { super::set_value::file_name_cell(ptr) }
        || crate::input::ax_actions::nearest_container_selection_state(leaf.as_ptr()).is_some()
    {
        return NativeFocusRoute::Next;
    }
    use super::type_text::WebAreaClassification;
    match super::type_text::classify_target_web_area(
        pid,
        Some((leaf.as_ptr(), Some(idx))),
        Some(window_id),
    ) {
        WebAreaClassification::WebContent
        | WebAreaClassification::Incomplete
        | WebAreaClassification::WindowFocusUnavailable => return NativeFocusRoute::Next,
        WebAreaClassification::NonWebContent => {}
    }
    if let Err(error) =
        crate::input::ax_actions::ensure_ax_action_enabled(leaf.as_ptr(), "AXPress", foreground)
    {
        return NativeFocusRoute::Refused(error.to_string());
    }
    if let Some(refusal) = focus_capability_refusal(NativeReader.settable(ptr, "AXFocused")) {
        return refusal;
    }
    let title = ["AXTitle", "AXDescription", "AXHelp", "AXIdentifier"]
        .iter()
        .find_map(|attr| {
            unsafe { copy_string_attr(ptr, attr) }.filter(|text| !text.trim().is_empty())
        })
        .unwrap_or_default();
    NativeFocusRoute::Ready(NativeFocusCandidate {
        target: leaf.clone(),
        role,
        title,
        idx,
        read_back,
    })
}

/// Which route a plain press takes on an element that does not advertise
/// AXPress once the selection routes have declined it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnadvertisedPressRoute {
    /// The existing route: the semantic battery and its refusal.
    Existing,
    /// One checked window-local pointer click at the element's center.
    CheckedPointer,
}

/// The request as the element branch resolved it.
#[derive(Clone)]
struct PressRequest {
    effective_action: String,
    resolved_action: String,
    button: String,
    modifiers: Vec<String>,
    foreground: bool,
    /// A selectable container answers for the element: the selection
    /// fallback owns the press.
    selection_container: bool,
}

/// The element at `target`'s screen point, owned, when it is `element` or
/// inside it, so a pixel click there lands on `element` rather than on
/// whatever covers it.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef`.
unsafe fn aimed_hit(
    pid: i32,
    target: &SelectionPixelTarget,
    element: AXUIElementRef,
) -> Option<AXUIElementRef> {
    let hit = element_at_screen_position(pid, target.screen_x, target.screen_y)?;
    if crate::fast_path_guard::is_self_or_ancestor(hit, element) {
        return Some(hit);
    }
    CFRelease(hit as CFTypeRef);
    None
}

/// Whether the element under the click point at mouse-down is the one that was
/// there when the click was aimed. Checking only that it sits inside the
/// target would let a child the hover reveals, such as a card's Delete button,
/// take a click meant for the card.
fn hit_unchanged<T>(aimed: &T, now: Option<T>, same: impl Fn(&T, &T) -> bool) -> bool {
    now.is_some_and(|now| same(aimed, &now))
}

/// The three reads the route makes. The actionability reader reads AXRole
/// only, so the subrole has its own native read.
trait PressFactsReader {
    type Element: Copy;
    fn actions(
        &mut self,
        element: Self::Element,
    ) -> cua_driver_core::actionability::Evidence<Vec<String>>;
    fn role(&mut self, element: Self::Element) -> cua_driver_core::actionability::Evidence<String>;
    fn subrole(
        &mut self,
        element: Self::Element,
    ) -> cua_driver_core::actionability::Evidence<String>;
}

struct NativePressFacts;

impl PressFactsReader for NativePressFacts {
    type Element = AXUIElementRef;
    fn actions(
        &mut self,
        element: AXUIElementRef,
    ) -> cua_driver_core::actionability::Evidence<Vec<String>> {
        use crate::ax::actionability::Reader;
        crate::ax::actionability::NativeReader.actions(element)
    }
    fn role(
        &mut self,
        element: AXUIElementRef,
    ) -> cua_driver_core::actionability::Evidence<String> {
        use crate::ax::actionability::Reader;
        crate::ax::actionability::NativeReader.string(element, "AXRole")
    }
    fn subrole(
        &mut self,
        element: AXUIElementRef,
    ) -> cua_driver_core::actionability::Evidence<String> {
        unsafe { native_subrole(element) }
    }
}

/// AXSubrole, keeping an absent attribute apart from a failed read.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef`.
unsafe fn native_subrole(
    element: AXUIElementRef,
) -> cua_driver_core::actionability::Evidence<String> {
    if cfg!(test) {
        panic!("live AX access is forbidden in tests");
    }
    let attribute = core_foundation::string::CFString::new("AXSubrole");
    let mut value: CFTypeRef = std::ptr::null();
    let code = crate::ax::bindings::AXUIElementCopyAttributeValue(
        element,
        attribute.as_concrete_TypeRef(),
        &mut value,
    );
    let decoded = if code == crate::ax::bindings::kAXErrorSuccess {
        crate::ax::bindings::string_from_cf(value)
    } else {
        None
    };
    let evidence =
        crate::ax::actionability::classify_attribute(code, !value.is_null(), decoded, "AXSubrole");
    if !value.is_null() {
        CFRelease(value);
    }
    evidence
}

/// Window controls keep their semantic press: a pointer click there closes,
/// minimizes or resizes the window.
const WINDOW_CONTROL_SUBROLES: [&str; 4] = [
    "AXCloseButton",
    "AXMinimizeButton",
    "AXZoomButton",
    "AXFullScreenButton",
];

/// Whether the request alone still allows the checked pointer route: an
/// unmodified background left press resolved to AXPress, with no selectable
/// container. Decided before anything is read from the app.
fn press_request_eligible(request: &PressRequest) -> bool {
    request.effective_action == "press"
        && request.resolved_action == "AXPress"
        && request.button == "left"
        && request.modifiers.is_empty()
        && !request.foreground
        && !request.selection_container
}

/// Only an eligible request on an ordinary AXButton whose decoded action
/// list lacks AXPress takes the checked pointer route. Text inputs, secure
/// fields and file-name cells (an AXTextField) fail the role check; anything
/// unproven keeps the existing route. Each read happens only when the
/// decision still needs it.
fn unadvertised_press_route<R: PressFactsReader>(
    request: &PressRequest,
    reader: &mut R,
    element: R::Element,
) -> UnadvertisedPressRoute {
    use cua_driver_core::actionability::Evidence;
    use UnadvertisedPressRoute::{CheckedPointer, Existing};
    if !press_request_eligible(request) {
        return Existing;
    }
    match reader.actions(element) {
        Evidence::Known(actions) if !actions.iter().any(|action| action == "AXPress") => {}
        _ => return Existing,
    }
    match reader.role(element) {
        Evidence::Known(role) if role == "AXButton" => {}
        _ => return Existing,
    }
    match reader.subrole(element) {
        Evidence::Absent => CheckedPointer,
        Evidence::Known(subrole)
            if subrole != "AXSecureTextField"
                && !WINDOW_CONTROL_SUBROLES.contains(&subrole.as_str()) =>
        {
            CheckedPointer
        }
        _ => Existing,
    }
}

/// The reason `discover_selection` gives when it read its 8 roles without
/// reaching a row or cell (input/ax_actions.rs). A test pins it there.
const SELECTION_ANCESTOR_LIMIT: &str = "selection ancestor limit reached";

/// Whether a first-selection stop may continue toward the checked pointer
/// route: only a search that ran out of ancestors, and only for a request
/// and element the route would take with no selectable container. Any other
/// reason reads nothing.
fn selection_limit_allows_pointer<R: PressFactsReader>(
    reason: &str,
    request: &PressRequest,
    reader: &mut R,
    element: R::Element,
) -> bool {
    reason == SELECTION_ANCESTOR_LIMIT
        && unadvertised_press_route(
            &PressRequest {
                selection_container: false,
                ..request.clone()
            },
            reader,
            element,
        ) == UnadvertisedPressRoute::CheckedPointer
}

/// What the element branch does once the route is known.
enum PressFallbackStep {
    /// One checked pointer click.
    Pointer,
    /// The deferred first-selection refusal, unsent.
    Refuse(Box<ToolResult>),
    /// The existing semantic route.
    Continue,
}

/// A deferred selection refusal stands for every route except the checked
/// pointer one, so such a request never reaches the semantic press.
fn press_fallback_step(
    route: UnadvertisedPressRoute,
    deferred: Option<ToolResult>,
) -> PressFallbackStep {
    match (route, deferred) {
        (UnadvertisedPressRoute::CheckedPointer, _) => PressFallbackStep::Pointer,
        (UnadvertisedPressRoute::Existing, Some(refusal)) => {
            PressFallbackStep::Refuse(Box::new(refusal))
        }
        (UnadvertisedPressRoute::Existing, None) => PressFallbackStep::Continue,
    }
}

/// One sample of the actionability battery for a single background pointer
/// click: every fact, with the window's own hit evidence, evaluated for a
/// Click under the background-window policy. `stability` persists across
/// the samples of one wait, which a fresh adapter cannot do. Read-only.
fn sample_background_click<E, R, H, C>(
    target: E,
    window: E,
    reader: &mut R,
    scope: &mut H,
    clock: &C,
    stability: &mut cua_driver_core::actionability::StabilitySampler,
) -> cua_driver_core::actionability::ActionabilityReport
where
    E: Copy,
    R: crate::ax::actionability::Reader<Element = E>,
    H: super::actionability::ScopeReader<E>,
    C: cua_driver_core::actionability::Clock,
{
    let mut facts = super::actionability::Adapter::new(
        target,
        window,
        super::actionability::Scope::WindowInternal,
    )
    .facts(reader, scope, clock);
    facts.stable = stability.observe(clock, facts.bounds.clone());
    super::actionability::evaluate(
        cua_driver_core::actionability::Intent::Click,
        cua_driver_core::actionability::Policy::background_window(),
        &facts,
    )
}

/// Deep ancestry limit for Electron/Chromium `AXWebArea` DOMs, which routinely
/// exceed `NativeScope`'s 32-hop native walk limit.
const WEB_AREA_MAX_ANCESTORS: usize = 128;

trait WebAreaHitInspector {
    type Node: Clone;
    fn same(&mut self, a: &Self::Node, b: &Self::Node) -> bool;
    fn parent(&mut self, node: &Self::Node) -> Option<Self::Node>;
    fn window(&mut self, node: &Self::Node) -> Option<Self::Node>;
    fn role(&mut self, node: &Self::Node) -> Option<String>;
    fn frame(&mut self, node: &Self::Node) -> Option<cua_driver_core::actionability::Rect>;
    fn hit_at(&mut self, point: cua_driver_core::actionability::Point) -> Option<Self::Node>;
}

struct NativeWebAreaInspector {
    pid: i32,
}

impl NativeWebAreaInspector {
    fn ptr(node: &crate::ax::snapshot::RetainedElement) -> AXUIElementRef {
        node.as_ptr() as AXUIElementRef
    }
}

impl WebAreaHitInspector for NativeWebAreaInspector {
    type Node = crate::ax::snapshot::RetainedElement;

    fn same(&mut self, a: &Self::Node, b: &Self::Node) -> bool {
        unsafe { CFEqual(Self::ptr(a) as CFTypeRef, Self::ptr(b) as CFTypeRef) != 0 }
    }

    fn parent(&mut self, node: &Self::Node) -> Option<Self::Node> {
        let ptr = unsafe { copy_element_attr(Self::ptr(node), "AXParent") }?;
        let retained = unsafe { crate::ax::snapshot::RetainedElement::retain(ptr as usize) };
        unsafe { CFRelease(ptr as CFTypeRef) };
        Some(retained)
    }

    fn window(&mut self, node: &Self::Node) -> Option<Self::Node> {
        let ptr = unsafe { copy_element_attr(Self::ptr(node), "AXWindow") }?;
        let retained = unsafe { crate::ax::snapshot::RetainedElement::retain(ptr as usize) };
        unsafe { CFRelease(ptr as CFTypeRef) };
        Some(retained)
    }

    fn role(&mut self, node: &Self::Node) -> Option<String> {
        unsafe { copy_string_attr(Self::ptr(node), "AXRole") }
    }

    fn frame(&mut self, node: &Self::Node) -> Option<cua_driver_core::actionability::Rect> {
        let [x, y, width, height] = unsafe { element_screen_rect(Self::ptr(node)) }?;
        Some(cua_driver_core::actionability::Rect {
            x,
            y,
            width,
            height,
        })
    }

    fn hit_at(&mut self, point: cua_driver_core::actionability::Point) -> Option<Self::Node> {
        let ptr = unsafe { element_at_screen_position(self.pid, point.x, point.y) }?;
        let retained = unsafe { crate::ax::snapshot::RetainedElement::retain(ptr as usize) };
        unsafe { CFRelease(ptr as CFTypeRef) };
        Some(retained)
    }
}

fn is_distinct_interactive_web_descendant(role: Option<&str>) -> bool {
    matches!(
        role,
        Some(
            "AXButton"
                | "AXLink"
                | "AXCheckBox"
                | "AXRadioButton"
                | "AXPopUpButton"
                | "AXMenuButton"
                | "AXMenuItem"
                | "AXTextField"
                | "AXTextArea"
                | "AXSearchField"
                | "AXComboBox"
                | "AXSlider"
                | "AXSwitch"
                | "AXSheet"
                | "AXDialog"
                | "AXPopover"
        )
    )
}

fn is_web_area_enclosing_ancestor_role(role: Option<&str>) -> bool {
    matches!(
        role,
        Some(
            "AXWebArea"
                | "AXGroup"
                | "AXButton"
                | "AXGenericElement"
                | "AXToolbar"
                | "AXCell"
                | "AXRow"
                | "AXList"
                | "AXLayoutArea"
                | "AXSplitGroup"
                | "AXScrollArea"
        )
    )
}

fn is_modal_or_overlay_role(role: Option<&str>) -> bool {
    matches!(role, Some("AXSheet" | "AXDialog" | "AXPopover" | "AXMenu"))
}

fn valid_rect(r: cua_driver_core::actionability::Rect) -> bool {
    r.x.is_finite()
        && r.y.is_finite()
        && r.width.is_finite()
        && r.height.is_finite()
        && r.width > 0.0
        && r.height > 0.0
}

fn intersect_rect(
    a: cua_driver_core::actionability::Rect,
    b: cua_driver_core::actionability::Rect,
) -> Option<cua_driver_core::actionability::Rect> {
    if !valid_rect(a) || !valid_rect(b) {
        return None;
    }
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right = (a.x + a.width).min(b.x + b.width);
    let bottom = (a.y + a.height).min(b.y + b.height);
    Some(cua_driver_core::actionability::Rect {
        x,
        y,
        width: (right - x).max(0.0),
        height: (bottom - y).max(0.0),
    })
}

fn web_area_occluded() -> cua_driver_core::actionability::Hit {
    cua_driver_core::actionability::Hit::Occluded(cua_driver_core::actionability::Occluder {
        role: None,
        name: None,
        bounds: None,
    })
}

type WebAreaAncestry<N> = (
    bool,
    Vec<(N, Option<String>)>,
    Option<cua_driver_core::actionability::Rect>,
);

/// Inspect `target`'s ancestry up to `WEB_AREA_MAX_ANCESTORS` and return
/// `(in_web_area, ancestors_within_web_area, clipped_rect)` when `window` is
/// reached.
fn inspect_web_area_ancestry<I: WebAreaHitInspector>(
    inspector: &mut I,
    target: &I::Node,
    window: &I::Node,
) -> WebAreaAncestry<I::Node> {
    let mut in_web_area = false;
    let mut ancestors_in_web: Vec<(I::Node, Option<String>)> = Vec::new();
    let mut clip = inspector.frame(target).filter(|r| valid_rect(*r));
    let mut reached_window = inspector.same(target, window);
    let mut current = target.clone();
    let mut crossed_web_boundary = false;

    for _ in 0..WEB_AREA_MAX_ANCESTORS {
        if inspector.same(&current, window) {
            reached_window = true;
            break;
        }
        let Some(parent) = inspector.parent(&current) else {
            break;
        };
        if let (Some(c), Some(f)) = (clip, inspector.frame(&parent)) {
            clip = intersect_rect(c, f);
        }
        let role = inspector.role(&parent);
        if role.as_deref() == Some("AXWebArea") {
            in_web_area = true;
        }
        if !crossed_web_boundary {
            ancestors_in_web.push((parent.clone(), role.clone()));
            if role.as_deref() == Some("AXWebArea") {
                crossed_web_boundary = true;
            }
        }
        if inspector.same(&parent, window) {
            reached_window = true;
            break;
        }
        current = parent;
    }

    let clip = if reached_window { clip } else { None };
    (in_web_area, ancestors_in_web, clip)
}

/// Evaluate whether a pointer hit inside an Electron/Chromium `AXWebArea`
/// reaches `target`: accepts `target` itself, non-interactive descendants
/// inside `target` (e.g. `<button><span>⌘K</span></button>` icons/labels even
/// past 32 DOM hops), and enclosing container ancestors up to `AXWebArea` when
/// Chromium returns the container instead of the child button. Rejects sibling
/// controls, nested distinct interactive controls, overlays, and other windows.
fn web_area_pointer_hit<I: WebAreaHitInspector>(
    inspector: &mut I,
    target: &I::Node,
    window: &I::Node,
    point: cua_driver_core::actionability::Point,
) -> cua_driver_core::actionability::Hit {
    use cua_driver_core::actionability::Hit;
    let (in_web_area, ancestors_in_web, _) = inspect_web_area_ancestry(inspector, target, window);
    if !in_web_area {
        return Hit::Unknown;
    }
    let Some(hit) = inspector.hit_at(point) else {
        return Hit::Unknown;
    };
    if !inspector.same(&hit, window) {
        let Some(hit_window) = inspector.window(&hit) else {
            return Hit::Unknown;
        };
        if !inspector.same(&hit_window, window) {
            return web_area_occluded();
        }
    }
    if inspector.same(&hit, target) {
        return Hit::ReachesTarget;
    }

    // 1. Descendant of `target` (e.g. icon/label span inside an AXButton).
    let mut current = hit.clone();
    let mut saw_distinct_interactive = false;
    for _ in 0..WEB_AREA_MAX_ANCESTORS {
        let role = inspector.role(&current);
        if is_distinct_interactive_web_descendant(role.as_deref()) {
            saw_distinct_interactive = true;
        }
        let Some(parent) = inspector.parent(&current) else {
            break;
        };
        if inspector.same(&parent, target) {
            return if saw_distinct_interactive {
                web_area_occluded()
            } else {
                Hit::ReachesTarget
            };
        }
        if inspector.same(&parent, window) {
            break;
        }
        current = parent;
    }

    // 2. Enclosing ancestor of `target` inside the same `AXWebArea` control.
    for (ancestor, role) in &ancestors_in_web {
        if is_modal_or_overlay_role(role.as_deref()) {
            break;
        }
        if inspector.same(ancestor, &hit) {
            return if is_web_area_enclosing_ancestor_role(role.as_deref()) {
                Hit::ReachesTarget
            } else {
                web_area_occluded()
            };
        }
    }

    web_area_occluded()
}

struct CheckedPointerScope<S, I> {
    inner: S,
    inspector: I,
}

impl<S> super::actionability::ScopeReader<AXUIElementRef>
    for CheckedPointerScope<S, NativeWebAreaInspector>
where
    S: super::actionability::ScopeReader<AXUIElementRef>,
{
    fn window_visible(
        &mut self,
        target: AXUIElementRef,
        window: AXUIElementRef,
        scope: super::actionability::Scope,
    ) -> cua_driver_core::actionability::Evidence<bool> {
        self.inner.window_visible(target, window, scope)
    }

    fn visible(
        &mut self,
        target: AXUIElementRef,
        window: AXUIElementRef,
        scope: super::actionability::Scope,
    ) -> cua_driver_core::actionability::Evidence<bool> {
        use cua_driver_core::actionability::Evidence;
        let result = self.inner.visible(target, window, scope);
        if matches!(&result, Evidence::Unknown(msg) if msg.contains("clipping or ancestry"))
            && self.inner.window_visible(target, window, scope) == Evidence::Known(true)
        {
            let target_node =
                unsafe { crate::ax::snapshot::RetainedElement::retain(target as usize) };
            let window_node =
                unsafe { crate::ax::snapshot::RetainedElement::retain(window as usize) };
            let (in_web, _, clip) =
                inspect_web_area_ancestry(&mut self.inspector, &target_node, &window_node);
            if in_web {
                if let Some(rect) = clip {
                    return Evidence::Known(rect.width > 0.0 && rect.height > 0.0);
                }
            }
        }
        result
    }

    fn offscreen(
        &mut self,
        target: AXUIElementRef,
        window: AXUIElementRef,
        scope: super::actionability::Scope,
    ) -> cua_driver_core::actionability::Evidence<bool> {
        use cua_driver_core::actionability::Evidence;
        let result = self.inner.offscreen(target, window, scope);
        if scope == super::actionability::Scope::WindowInternal
            && matches!(&result, Evidence::Unknown(msg) if msg.contains("clipping or ancestry"))
        {
            let target_node =
                unsafe { crate::ax::snapshot::RetainedElement::retain(target as usize) };
            let window_node =
                unsafe { crate::ax::snapshot::RetainedElement::retain(window as usize) };
            let (in_web, _, clip) =
                inspect_web_area_ancestry(&mut self.inspector, &target_node, &window_node);
            if in_web {
                if let Some(rect) = clip {
                    return Evidence::Known(rect.width == 0.0 || rect.height == 0.0);
                }
            }
        }
        result
    }

    fn hit(
        &mut self,
        target: AXUIElementRef,
        window: AXUIElementRef,
        scope: super::actionability::Scope,
        point: cua_driver_core::actionability::Point,
    ) -> cua_driver_core::actionability::Hit {
        use cua_driver_core::actionability::Hit;
        let result = self.inner.hit(target, window, scope, point);
        if result == Hit::ReachesTarget || scope != super::actionability::Scope::WindowInternal {
            return result;
        }
        let target_node = unsafe { crate::ax::snapshot::RetainedElement::retain(target as usize) };
        let window_node = unsafe { crate::ax::snapshot::RetainedElement::retain(window as usize) };
        match web_area_pointer_hit(&mut self.inspector, &target_node, &window_node, point) {
            Hit::ReachesTarget => Hit::ReachesTarget,
            _ => result,
        }
    }
}

/// One live sample: bind the retained element to the admitted pid and exact
/// window again, then sample it. An unproven binding is unknown, never a pass.
fn background_click_sample<C: cua_driver_core::actionability::Clock>(
    element: &crate::ax::snapshot::RetainedElement,
    pid: i32,
    window_id: u32,
    stability: &mut cua_driver_core::actionability::StabilitySampler,
    clock: &C,
) -> cua_driver_core::actionability::ActionabilityReport {
    use super::actionability::semantic;
    use cua_driver_core::actionability::Evidence;
    let (target, window) = match semantic::bind_exact_with(
        &mut semantic::NativeWindowReader,
        element.clone(),
        pid,
        window_id,
    ) {
        Evidence::Known(bound) => bound,
        Evidence::Unknown(reason) => return semantic::unavailable(reason),
        Evidence::Absent => return semantic::unavailable("target binding absent".into()),
    };
    let mut scope = CheckedPointerScope {
        inner: super::actionability::scope::NativeScope::new(pid),
        inspector: NativeWebAreaInspector { pid },
    };
    sample_background_click(
        target.as_ptr() as AXUIElementRef,
        window.as_ptr() as AXUIElementRef,
        &mut crate::ax::actionability::NativeReader,
        &mut scope,
        clock,
        stability,
    )
}

/// The checked pointer press: the background pointer battery first, then
/// `deliver` exactly once. A battery that does not pass, including one that
/// stays transient until `budget`, refuses with nothing sent. Every result
/// states that the element click used the pointer route.
async fn checked_pointer_press<L, C, S, A, F>(
    clock: std::sync::Arc<C>,
    budget: std::time::Duration,
    lease: L,
    sample: S,
    deliver: A,
) -> ToolResult
where
    L: Sync,
    C: cua_driver_core::actionability::Clock + Send + Sync + 'static,
    S: Fn(
            &mut cua_driver_core::actionability::StabilitySampler,
            &C,
        ) -> cua_driver_core::actionability::ActionabilityReport
        + Send
        + Sync
        + 'static,
    A: FnOnce(L) -> F,
    F: std::future::Future<Output = ToolResult>,
{
    let sample = std::sync::Arc::new(sample);
    let stability = std::sync::Arc::new(std::sync::Mutex::new(
        cua_driver_core::actionability::StabilitySampler::default(),
    ));
    let probe_clock = clock.clone();
    let result = super::actionability::dispatch_semantic(
        &*clock,
        budget,
        lease,
        move |_, _| {
            let sample = sample.clone();
            let stability = stability.clone();
            let clock = probe_clock.clone();
            Box::pin(async move {
                let sampled = latency::spawn_blocking(move || {
                    let Ok(mut stability) = stability.lock() else {
                        return super::actionability::semantic::unavailable(
                            "pointer sample state is unavailable".into(),
                        );
                    };
                    sample(&mut stability, &clock)
                })
                .await;
                sampled.unwrap_or_else(|error| {
                    super::actionability::semantic::unavailable(format!(
                        "pointer sample worker failed: {error}"
                    ))
                })
            })
        },
        deliver,
    )
    .await;
    super::element_simulate::note(match result {
        Ok(result) | Err(result) => result,
    })
}

/// A plain background press on an ordinary button that does not advertise
/// AXPress, under the lease the element branch already holds: the stricter
/// WindowPointer gate, the background pointer battery, then one checked
/// click through the element pointer route.
async fn run_checked_pointer_press(
    state: &ToolState,
    lease: Option<super::BackgroundMutationLease>,
    element: crate::ax::snapshot::RetainedElement,
    (pid, wid, idx): (i32, u32, usize),
    cursor_key: String,
) -> ToolResult {
    let Some(lease) = lease else {
        return super::element_simulate::note(super::pre_dispatch_refusal(
            "background_unavailable",
            "click: the element route holds no background lease for the pointer route; \
             nothing was sent.",
        ));
    };
    // The pointer route is a stricter rung than the semantic gate the
    // element branch passed: gate it on the same lease, and refuse rather
    // than fall back when it does not hold.
    if let Err(refusal) = lease
        .gate_again(
            wid,
            Some(element.as_ptr()),
            cua_driver_core::background_input::BackgroundAction::WindowPointer,
        )
        .await
    {
        return super::element_simulate::note(refusal);
    }
    let sampled = element.clone();
    checked_pointer_press(
        std::sync::Arc::new(super::actionability::semantic_clock()),
        cua_driver_core::actionability::DEFAULT_BUDGET,
        lease,
        move |stability, clock| background_click_sample(&sampled, pid, wid, stability, clock),
        |lease| {
            super::element_pointer::click_element(
                state,
                super::element_pointer::ElementClick {
                    pid,
                    window_id: wid,
                    idx,
                    element,
                    count: 1,
                    foreground: false,
                    cursor_key,
                    lease: Some(lease),
                },
            )
        },
    )
    .await
}

enum FirstSelectionRoute<T> {
    Select(T),
    Next,
    Stop(String),
}

fn first_selection_route<T>(
    discovery: crate::input::ax_actions::SelectionDiscovery<T>,
) -> FirstSelectionRoute<T> {
    use crate::input::ax_actions::SelectionDiscovery;
    match discovery {
        SelectionDiscovery::Ready(target) => FirstSelectionRoute::Select(target),
        SelectionDiscovery::Absent => FirstSelectionRoute::Next,
        SelectionDiscovery::Unknown(reason) => FirstSelectionRoute::Stop(reason),
    }
}

fn prepare_first_selection(
    leaf: &crate::ax::snapshot::RetainedElement,
    idx: usize,
    read_back: bool,
    foreground: bool,
) -> FirstSelectionRoute<(SelectionCandidate, ClickHistory)> {
    use crate::input::ax_actions::{discover_selection, SelectionElement};
    use cua_driver_core::actionability::Evidence;
    let ptr = leaf.as_ptr() as AXUIElementRef;
    match super::actionability::action_advertised(ptr, "AXPress") {
        Evidence::Known(true) => return FirstSelectionRoute::Next,
        Evidence::Known(false) => {}
        Evidence::Absent | Evidence::Unknown(_) => {
            return FirstSelectionRoute::Stop("AXPress capability is unknown".into())
        }
    }
    if let Err(error) =
        crate::input::ax_actions::ensure_ax_action_enabled(leaf.as_ptr(), "AXPress", foreground)
    {
        return FirstSelectionRoute::Stop(error.to_string());
    }
    let start = unsafe { SelectionElement::retain(ptr) };
    match first_selection_route(discover_selection(start)) {
        FirstSelectionRoute::Select((selected_role, item)) => {
            let role = unsafe { copy_string_attr(ptr, "AXRole") }.unwrap_or_default();
            let title = ["AXTitle", "AXDescription", "AXHelp", "AXIdentifier"]
                .iter()
                .find_map(|attr| {
                    unsafe { copy_string_attr(ptr, attr) }.filter(|text| !text.trim().is_empty())
                })
                .unwrap_or_default();
            FirstSelectionRoute::Select((
                SelectionCandidate {
                    target: unsafe {
                        crate::ax::snapshot::RetainedElement::retain(item.as_ptr() as usize)
                    },
                    role: selected_role,
                },
                ClickHistory {
                    prior: cua_driver_core::mutation::PriorInput::None,
                    press: None,
                    press_error: None,
                    idx,
                    role,
                    title,
                    read_back,
                },
            ))
        }
        FirstSelectionRoute::Next => FirstSelectionRoute::Next,
        FirstSelectionRoute::Stop(reason) => FirstSelectionRoute::Stop(reason),
    }
}

impl ClickHistory {
    fn no_input(&self) -> bool {
        self.prior == cua_driver_core::mutation::PriorInput::None
            && self.press.as_ref().is_none_or(|press| press.no_input())
    }
}

fn project_gate_refusal(
    report: cua_driver_core::actionability::ActionabilityReport,
    history: &ClickHistory,
) -> ToolResult {
    let mut result = report.refusal_result().expect("terminal report");
    if !history.no_input() {
        let reason = match &report.verdict {
            cua_driver_core::actionability::Verdict::Terminal { reason, .. } => reason,
            _ => unreachable!(),
        };
        result.content = ToolResult::error(format!(
            "{}; prior input may have been delivered; selection was not sent: {reason}",
            history.press_error.map_or_else(
                || "AXPress was not sent".into(),
                |error| format!("AXPress returned {error}")
            )
        ))
        .content;
        if let Some(value) = result.structured_content.as_mut() {
            value["effect"] = serde_json::json!("unverifiable");
            if let Some(object) = value.as_object_mut() {
                object.remove("dispatched");
            }
        }
        result.disposition = Some(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP);
    }
    result
}

fn post_press_failure(history: &ClickHistory, detail: &str) -> ToolResult {
    let disposition = history
        .press
        .as_ref()
        .and_then(|press| {
            press.error_disposition(
                cua_driver_core::mutation::Postcondition::Indeterminate,
                false,
            )
        })
        .unwrap_or(if history.no_input() {
            cua_driver_contract::ErrorDisposition::NOT_DELIVERED
        } else {
            cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP
        });
    let failure = ClickWriteFailure {
        message: format!(
            "{}; selection was not sent: {detail}",
            history.press_error.map_or_else(
                || "AXPress was not sent".into(),
                |error| format!("AXPress returned {error}")
            )
        ),
        disposition,
    };
    let mut result = element_click_failure(&failure.into());
    if !history.no_input() {
        result = result.with_structured(serde_json::json!({"effect": "unverifiable"}));
    }
    result
}

/// Why the AXSelected target failed its re-check right before the write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SelectionUnavailable {
    /// The bound item, its role or its AXSelected value is gone or changed.
    Changed,
    /// AXSelected is readable but the app reports it not settable (#281.2).
    NotSettable,
}

impl SelectionUnavailable {
    fn detail(self) -> &'static str {
        match self {
            Self::Changed => "selection target changed or became unavailable",
            Self::NotSettable => "selection target exposes AXSelected but it is not settable",
        }
    }
}

fn recheck_selection_then_write<T>(
    recheck: impl FnOnce() -> Result<(), SelectionUnavailable>,
    write: impl FnOnce() -> T,
) -> Result<T, SelectionUnavailable> {
    recheck().map(|()| write())
}

async fn run_live_post_press_selection(
    lease: Option<super::BackgroundMutationLease>,
    leaf: crate::ax::snapshot::RetainedElement,
    history: ClickHistory,
    pid: i32,
    window_id: u32,
    foreground: bool,
) -> (
    Option<super::BackgroundMutationLease>,
    Result<(AxClickOutcome, bool), ToolResult>,
) {
    let discovery_history = history.clone();
    let discovery = async move {
        let result = latency::spawn_action_blocking(move || {
            let held = lease;
            let run = || {
                use crate::input::ax_actions::{
                    discover_selection, SelectionDiscovery, SelectionElement,
                };
                let start = unsafe { SelectionElement::retain(leaf.as_ptr() as AXUIElementRef) };
                match discover_selection(start) {
                    SelectionDiscovery::Ready((role, item)) => {
                        SelectionDiscovery::Ready(SelectionCandidate {
                            target: unsafe {
                                crate::ax::snapshot::RetainedElement::retain(item.as_ptr() as usize)
                            },
                            role,
                        })
                    }
                    SelectionDiscovery::Absent => SelectionDiscovery::Absent,
                    SelectionDiscovery::Unknown(reason) => SelectionDiscovery::Unknown(reason),
                }
            };
            (run(), held)
        })
        .await;
        match result {
            Ok((crate::input::ax_actions::SelectionDiscovery::Ready(candidate), lease)) => {
                Ok((lease, candidate))
            }
            Ok((crate::input::ax_actions::SelectionDiscovery::Absent, lease)) => Err((
                lease,
                post_press_failure(&discovery_history, "selection target is unknown"),
            )),
            Ok((crate::input::ax_actions::SelectionDiscovery::Unknown(reason), lease)) => Err((
                lease,
                post_press_failure(
                    &discovery_history,
                    &format!("selection target is unknown: {reason}"),
                ),
            )),
            Err(error) => Err((
                None,
                post_press_failure(
                    &discovery_history,
                    &format!("discovery worker failed: {error}"),
                ),
            )),
        }
    };
    let clock = super::actionability::semantic_clock();
    let history_for_write = history.clone();
    let result = run_post_press_selection(
        &clock,
        cua_driver_core::actionability::DEFAULT_BUDGET,
        history.prior,
        discovery,
        |(lease, candidate), _| {
            super::actionability::semantic_probe(
                lease.as_ref(),
                candidate.target.clone(),
                pid,
                window_id,
                super::actionability::semantic::SemanticIntent::Select,
            )
        },
        |(lease, candidate)| {
            run_live_selection_write(
                SelectionSite::PostPress,
                lease,
                candidate,
                history_for_write,
                pid,
                window_id,
                foreground,
            )
        },
    )
    .await;
    match result {
        Ok(written) => project_live_selection_result(Ok(written), history),
        Err(SelectionStageError::Refused(report)) => {
            project_live_selection_result(Err(*report), history)
        }
        Err(SelectionStageError::Discovery((lease, failure))) => (lease, Err(failure)),
    }
}

fn post_press_delivery(
    outcome: AxClickOutcome,
    _press_fronted: bool,
    selection_fronted: bool,
) -> (AxClickOutcome, bool) {
    (outcome, selection_fronted)
}

async fn run_live_selection_candidate(
    site: SelectionSite,
    lease: Option<super::BackgroundMutationLease>,
    candidate: SelectionCandidate,
    history: ClickHistory,
    pid: i32,
    window_id: u32,
    foreground: bool,
) -> (
    Option<super::BackgroundMutationLease>,
    Result<(AxClickOutcome, bool), ToolResult>,
) {
    let clock = super::actionability::semantic_clock();
    let prior = history.prior;
    let history_for_write = history.clone();
    let result = run_selection_candidate(
        site,
        &clock,
        cua_driver_core::actionability::DEFAULT_BUDGET,
        prior,
        (lease, candidate),
        |(lease, candidate), _| {
            super::actionability::semantic_probe(
                lease.as_ref(),
                candidate.target.clone(),
                pid,
                window_id,
                super::actionability::semantic::SemanticIntent::Select,
            )
        },
        |(lease, candidate)| {
            run_live_selection_write(
                site,
                lease,
                candidate,
                history_for_write,
                pid,
                window_id,
                foreground,
            )
        },
    )
    .await;
    project_live_selection_result(result, history)
}

fn project_live_selection_result(
    result: Result<
        Result<LiveSelectionOutput, tokio::task::JoinError>,
        cua_driver_core::actionability::ActionabilityReport,
    >,
    history: ClickHistory,
) -> (
    Option<super::BackgroundMutationLease>,
    Result<(AxClickOutcome, bool), ToolResult>,
) {
    match result {
        Err(report) => (None, Err(project_gate_refusal(report, &history))),
        Ok(Err(error)) => (
            None,
            Err(post_press_failure(
                &history,
                &format!("selection worker failed; selection may have run: {error}"),
            )
            .with_structured(serde_json::json!({"effect": "unverifiable"}))
            .with_disposition(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP)),
        ),
        Ok(Ok((output, lease, effective_prior, fronted))) => {
            let mut history = history;
            history.prior = effective_prior;
            if let Some(press) = history.press.as_mut() {
                *press = cua_driver_core::mutation::ChainResult::from_recorded(
                    press.outcomes().to_vec(),
                    effective_prior,
                )
                .expect("recorded press");
            }
            match (output, fronted) {
                (Some(Err(unavailable)), _) => (
                    lease,
                    Err(post_press_failure(&history, unavailable.detail())),
                ),
                (Some(Ok(Err(error))), _) => (lease, Err(element_click_failure(&error))),
                (Some(Ok(Ok(None))), _) => (
                    lease,
                    Err(post_press_failure(&history, "selection was not attempted")),
                ),
                (Some(Ok(Ok(Some(outcome)))), Ok(fronted)) => (lease, Ok((outcome, fronted))),
                (_, Err(error)) => (
                    lease,
                    Err(post_press_failure(
                        &history,
                        &format!("foreground assist failed: {error}"),
                    )),
                ),
                (None, Ok(_)) => (
                    lease,
                    Err(post_press_failure(&history, "selection worker did not run")),
                ),
            }
        }
    }
}

type LiveSelectionOutput = (
    Option<Result<anyhow::Result<Option<AxClickOutcome>>, SelectionUnavailable>>,
    Option<super::BackgroundMutationLease>,
    cua_driver_core::mutation::PriorInput,
    anyhow::Result<bool>,
);

async fn run_live_selection_write(
    site: SelectionSite,
    lease: Option<super::BackgroundMutationLease>,
    candidate: SelectionCandidate,
    history_for_write: ClickHistory,
    pid: i32,
    window_id: u32,
    foreground: bool,
) -> Result<LiveSelectionOutput, tokio::task::JoinError> {
    focus_guard::with_focus_suppressed(
                if foreground { None } else { Some(pid) },
                apps::frontmost_pid(),
                "click.AXSelected",
                || async move { latency::spawn_action_blocking(move || {
                let held = lease;
                let run = |effective_prior| {
                    use crate::ax::actionability::{NativeReader, Reader};
                    use crate::input::ax_actions::{select_target_with, LiveSelectionOps, SelectionElement};
                    use cua_driver_core::actionability::Evidence;
                    let target_ptr = candidate.target.as_ptr() as AXUIElementRef;
                    let valid = || {
                        if ensure_sheet_target(&candidate.target).is_err() {
                            return Err(SelectionUnavailable::Changed);
                        }
                        let bound = matches!(super::actionability::semantic::bind_exact_with(
                            &mut super::actionability::semantic::NativeWindowReader,
                            candidate.target.clone(), pid, window_id,
                        ), Evidence::Known(_))
                        && matches!(NativeReader.string(target_ptr, "AXRole"), Evidence::Known(role) if role == candidate.role)
                        && matches!(NativeReader.boolean(target_ptr, "AXSelected"), Evidence::Known(_));
                        if !bound {
                            return Err(SelectionUnavailable::Changed);
                        }
                        match NativeReader.settable(target_ptr, "AXSelected") {
                            Evidence::Known(true) => Ok(()),
                            Evidence::Known(false) => Err(SelectionUnavailable::NotSettable),
                            _ => Err(SelectionUnavailable::Changed),
                        }
                    };
                    recheck_selection_then_write(valid, || {
                        let idle_before = super::physical_input_idle_ms();
                        let started = std::time::Instant::now();
                        let snapshot = history_for_write.read_back.then(|| unsafe { SelectionSnapshot::capture(target_ptr) });
                        let item = unsafe { SelectionElement::retain(target_ptr) };
                        let attempt = select_target_with(&mut LiveSelectionOps, &item, candidate.role.clone());
                        selection_attempt_outcome(attempt, (history_for_write.idx, &history_for_write.role, &history_for_write.title),
                            history_for_write.press_error, effective_prior, || {
                                snapshot.as_ref().is_some_and(|snapshot| snapshot.transitioned_target(target_ptr))
                                    && input_quiet(idle_before, super::physical_input_idle_ms(), elapsed_ms(started))
                            })
                    })
                };
                let before = crate::input::skylight::focus_generation();
                let mut effective_prior = history_for_write.prior;
                let mut output = None;
                let mut action = || {
                    if crate::input::skylight::focus_generation() != before {
                        effective_prior = cua_driver_core::mutation::PriorInput::MayHaveDelivered;
                    }
                    output = Some(run(effective_prior));
                    Ok(())
                };
                let fronted = if foreground && matches!(site, SelectionSite::First) {
                    crate::input::skylight::with_foreground_assist(pid as libc::pid_t, window_id, action)
                } else {
                    action().map(|()| false)
                };
                if crate::input::skylight::focus_generation() != before {
                    effective_prior = cua_driver_core::mutation::PriorInput::MayHaveDelivered;
                }
                (output, held, effective_prior, fronted)
                }).await },
            ).await
}

fn perform_native_text_focus(
    candidate: &NativeFocusCandidate,
    pid: i32,
    window_id: u32,
    foreground: bool,
    mut prior: cua_driver_core::mutation::PriorInput,
) -> anyhow::Result<AxClickOutcome> {
    use crate::ax::actionability::{NativeReader, Reader};
    use cua_driver_core::{actionability::Evidence, mutation::PriorInput};
    let element_ptr = candidate.target.as_ptr();
    let element = element_ptr as AXUIElementRef;
    let bound = super::actionability::semantic::bind_exact_with(
        &mut super::actionability::semantic::NativeWindowReader,
        candidate.target.clone(),
        pid,
        window_id,
    );
    let role_matches = matches!(NativeReader.string(element, "AXRole"), Evidence::Known(role) if role == candidate.role);
    let capability = NativeReader.settable(element, "AXFocused");
    if !native_focus_recheck(
        matches!(bound, Evidence::Known(_)),
        role_matches,
        capability,
        super::type_text::target_is_proven_native(pid, element_ptr, window_id),
    ) {
        return Err(ClickWriteFailure {
            message:
                "native focus target changed or its capability is unknown; AXFocused was not sent"
                    .into(),
            disposition: if prior == PriorInput::None {
                cua_driver_contract::ErrorDisposition::NOT_DELIVERED
            } else {
                cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP
            },
        }
        .into());
    }
    let focus_idle_before = super::physical_input_idle_ms();
    let focus_input_from = std::time::Instant::now();
    let focused_before = candidate
        .read_back
        .then(|| unsafe { copy_bool_attr(element, "AXFocused") })
        .flatten();
    let scope = if !foreground {
        match crate::input::skylight::enter_exact_window_key_inline_detailed(
            pid as libc::pid_t,
            window_id,
        ) {
            Ok(scope) => Some(scope),
            Err(reason) => {
                let entry = reason.entry;
                let had_input =
                    entry.records_posted > 0 || entry.records_uncertain || entry.ax_write;
                return Err(ClickWriteFailure {
                    message: format!(
                        "text input [{}]: {}; AXFocused was not written and AXPress was not sent",
                        candidate.idx, reason.reason
                    ),
                    disposition: if had_input || prior == PriorInput::MayHaveDelivered {
                        cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP
                    } else {
                        cua_driver_contract::ErrorDisposition::NOT_DELIVERED
                    },
                }
                .into());
            }
        }
    } else {
        None
    };
    if let Some(scope) = &scope {
        let entry = scope.entry();
        if entry.records_posted > 0 || entry.records_uncertain || entry.ax_write {
            prior = PriorInput::MayHaveDelivered;
        }
    }
    let focus_step = || -> anyhow::Result<bool> {
        if ensure_sheet_target(&candidate.target).is_err() {
            return Err(ClickWriteFailure {
                message: format!("{} AXFocused was not written.", SheetBlockedTarget),
                disposition: if prior == PriorInput::None {
                    cua_driver_contract::ErrorDisposition::NOT_DELIVERED
                } else {
                    cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP
                },
            }
            .into());
        }
        let err = crate::input::ax_actions::focus_element_raw(element_ptr);
        let outcome = crate::ax::write_outcome::native_write_outcome(
            crate::ax::write_outcome::NativeWriteKind::SetAttribute,
            true,
            &crate::ax::write_outcome::Settable::Unknown(crate::ax::bindings::kAXErrorFailure),
            err,
        );
        let chain = cua_driver_core::mutation::ChainResult::from_recorded(vec![outcome], prior)
            .expect("one write");
        if outcome != cua_driver_core::mutation::WriteOutcome::Delivered {
            return Err(ClickWriteFailure {
                message: format!("AXFocused returned {err}"),
                disposition: chain
                    .error_disposition(
                        cua_driver_core::mutation::Postcondition::Indeterminate,
                        false,
                    )
                    .expect("unconfirmed write"),
            }
            .into());
        }
        let holds = || {
            (unsafe { copy_bool_attr(element, "AXFocused") } == Some(true))
                && super::type_text::element_in_requested_window(pid, window_id, element_ptr)
                && crate::input::ax_actions::is_element_focused(pid, element_ptr)
                && super::type_text::focused_window_matches_element(pid, window_id, element_ptr)
        };
        Ok(watch_for_change(
            ObservationScope::Watch,
            std::time::Instant::now(),
            &crate::ax::scroll_area::SystemClock,
            || holds().then_some(ClickEvidence::Focused),
        )
        .is_some())
    };
    let focused = focus_step();
    let hand_back = scope.map(|scope| {
        let entry = scope.entry();
        crate::input::skylight::scope_disclosure(entry, Some(scope.finish()))
    });
    let focused = match focused {
        Ok(value) => value,
        Err(error) => match hand_back.filter(|text| !text.is_empty()) {
            Some(text) => {
                let message = format!("{error} {text}");
                return Err(error.context(message));
            }
            None => return Err(error),
        },
    };
    let idx = candidate.idx;
    let role = &candidate.role;
    let title = &candidate.title;
    if !focused {
        return Err(ClickWriteFailure {
            message: format!("text input [{idx}] did not become the application's focused element; AXPress was not sent.{}", hand_back.map(|text| format!(" {text}")).unwrap_or_default()),
            disposition: cua_driver_contract::ErrorDisposition::DELIVERED,
        }.into());
    }
    let evidence = text_focus_evidence(
        focused_before,
        input_quiet(
            focus_idle_before,
            super::physical_input_idle_ms(),
            elapsed_ms(focus_input_from),
        ),
    );
    let summary = if evidence.is_some() {
        format!(
            "✅ Focused [{idx}] {role} \"{title}\" with AXFocused=true; focus read-back confirmed."
        )
    } else {
        format!("✅ [{idx}] {role} \"{title}\" holds focus (AXFocused=true), but it was focused before the click or input arrived meanwhile, so nothing confirms the click.")
    };
    Ok((
        format!(
            "{summary}{}",
            hand_back.map(|text| format!(" {text}")).unwrap_or_default()
        ),
        false,
        evidence,
        false,
    ))
}

fn project_focus_gate_refusal(
    report: cua_driver_core::actionability::ActionabilityReport,
    prior: cua_driver_core::mutation::PriorInput,
) -> ToolResult {
    let mut result = report.refusal_result().expect("terminal report");
    if prior == cua_driver_core::mutation::PriorInput::MayHaveDelivered {
        let reason = match &report.verdict {
            cua_driver_core::actionability::Verdict::Terminal { reason, .. } => reason,
            _ => unreachable!(),
        };
        result.content = ToolResult::error(format!(
            "Prior input may have been delivered; AXFocused was not sent: {reason}"
        ))
        .content;
        if let Some(value) = result.structured_content.as_mut() {
            value["effect"] = serde_json::json!("unverifiable");
            if let Some(object) = value.as_object_mut() {
                object.remove("dispatched");
            }
        }
        result.disposition = Some(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP);
    }
    result
}

fn native_focus_failure(error: &anyhow::Error) -> ToolResult {
    let mut result = element_click_failure(error);
    if result.disposition.is_some_and(|disposition| {
        disposition == cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP
            || disposition == cua_driver_contract::ErrorDisposition::DELIVERED
    }) {
        result.structured_content = Some(serde_json::json!({"effect": "unverifiable"}));
    }
    result
}

async fn run_native_focus_stage<C, D, E, P, A, F, T>(
    clock: &(impl cua_driver_core::actionability::Clock + Sync),
    budget: std::time::Duration,
    prior: cua_driver_core::mutation::PriorInput,
    discovery: D,
    probe: P,
    write: A,
) -> Result<T, SelectionStageError<E>>
where
    C: Sync,
    D: std::future::Future<Output = Result<C, E>>,
    P: for<'a> FnMut(
            &'a C,
            std::time::Duration,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = cua_driver_core::actionability::ActionabilityReport,
                    > + Send
                    + 'a,
            >,
        > + Send,
    A: FnOnce(C) -> F,
    F: std::future::Future<Output = T>,
{
    let context = discovery.await.map_err(SelectionStageError::Discovery)?;
    dispatch_gated_write(
        SelectionSite::NativeFocus,
        clock,
        budget,
        prior,
        context,
        probe,
        write,
    )
    .await
    .map_err(|report| SelectionStageError::Refused(Box::new(report)))
}

async fn run_hit_focus_stage<C, D, E, P, A, F, T>(
    clock: &(impl cua_driver_core::actionability::Clock + Sync),
    budget: std::time::Duration,
    prior: cua_driver_core::mutation::PriorInput,
    discovery: D,
    probe: P,
    write: A,
) -> Result<T, SelectionStageError<E>>
where
    C: Sync,
    D: std::future::Future<Output = Result<C, E>>,
    P: for<'a> FnMut(
            &'a C,
            std::time::Duration,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = cua_driver_core::actionability::ActionabilityReport,
                    > + Send
                    + 'a,
            >,
        > + Send,
    A: FnOnce(C) -> F,
    F: std::future::Future<Output = T>,
{
    let context = discovery.await.map_err(SelectionStageError::Discovery)?;
    dispatch_gated_write(
        SelectionSite::HitFocus,
        clock,
        budget,
        prior,
        context,
        probe,
        write,
    )
    .await
    .map_err(|report| SelectionStageError::Refused(Box::new(report)))
}

struct HitFocusCandidate {
    target: crate::ax::snapshot::RetainedElement,
    guard: Option<super::window_points::DispatchGuard>,
    hit: Option<serde_json::Value>,
}

fn hit_focus_can_write(
    guard_valid: bool,
    same_hit: bool,
    bound: bool,
    capability: cua_driver_core::actionability::Evidence<bool>,
) -> bool {
    guard_valid && same_hit && bound && focus_capability(capability).is_ok()
}

fn hit_focus_refusal(code: &str, message: impl Into<String>) -> ToolResult {
    super::pre_dispatch_refusal(code, message)
        .with_disposition(cua_driver_contract::ErrorDisposition::NOT_DELIVERED)
}

pub(super) fn sheet_hit_focus_refusal(prior: cua_driver_core::mutation::PriorInput) -> ToolResult {
    project_hit_focus_refusal(
        hit_focus_refusal("hit_focus_sheet_blocked", "An attached sheet blocks the hit target or its ancestry is unreadable; AXFocused was not sent."),
        prior,
    )
}

pub(super) fn project_hit_focus_refusal(
    mut result: ToolResult,
    prior: cua_driver_core::mutation::PriorInput,
) -> ToolResult {
    if prior == cua_driver_core::mutation::PriorInput::MayHaveDelivered {
        fn qualify(text: &str) -> String {
            text.replace(
                "no focus action and no keys were sent.",
                "the hit-target focus and keys were not sent.",
            )
            .replace("Nothing was sent.", "The hit-target focus was not sent.")
            .replace("nothing was sent.", "the hit-target focus was not sent.")
            .replace("no input was sent.", "the hit-target focus was not sent.")
        }
        for content in &mut result.content {
            if let cua_driver_core::protocol::Content::Text { text, .. } = content {
                *text = qualify(text);
            }
        }
        result.content.extend(ToolResult::error("Earlier key-focus input may have been delivered; read fresh state before retrying.").content);
        let value = result
            .structured_content
            .get_or_insert_with(|| serde_json::json!({}));
        if let Some(object) = value.as_object_mut() {
            object.insert("effect".into(), serde_json::json!("unverifiable"));
            object.remove("dispatched");
            object.remove("nothing_sent");
            object.remove("delivered");
            for key in ["message", "reason"] {
                if let Some(serde_json::Value::String(text)) = object.get_mut(key) {
                    *text = qualify(text);
                }
            }
            if let Some(serde_json::Value::Object(refusal)) = object.get_mut("refusal") {
                if let Some(serde_json::Value::String(text)) = refusal.get_mut("message") {
                    *text = qualify(text);
                }
            }
        }
        result.disposition = Some(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP);
    }
    result
}

async fn run_live_hit_focus_stage(
    lease: Option<super::BackgroundMutationLease>,
    guard: Option<super::window_points::DispatchGuard>,
    window: (i32, u32),
    point: (f64, f64),
    prior: cua_driver_core::mutation::PriorInput,
) -> (
    Option<super::BackgroundMutationLease>,
    Result<Option<serde_json::Value>, ToolResult>,
) {
    let (pid, window_id) = window;
    let (screen_x, screen_y) = point;
    let discovery = async move {
        let task = latency::spawn_action_blocking(move || {
            let held = lease;
            let run = || unsafe {
                use crate::ax::actionability::{NativeReader, Reader};
                super::window_points::check_guard(&guard).map_err(|error| hit_focus_refusal("hit_focus_target_changed", format!("Window geometry changed before hit discovery: {error}; AXFocused was not sent.")))?;
                let element = element_at_screen_position(pid, screen_x, screen_y)
                    .ok_or_else(|| hit_focus_refusal("hit_focus_unknown", "The accessibility hit target could not be read; AXFocused was not sent."))?;
                let result = if crate::ax::exact_target::element_window_id(element) != Some(window_id) {
                    Err(hit_focus_refusal("hit_focus_target_changed", "The hit target is not proven to belong to the requested window; AXFocused was not sent."))
                } else if let Err(reason) = focus_capability(NativeReader.settable(element, "AXFocused")) {
                    Err(hit_focus_refusal("hit_focus_unknown", format!("Hit focus capability is unavailable: {reason}; AXFocused was not sent.")))
                } else {
                    Ok(HitFocusCandidate {
                        target: crate::ax::snapshot::RetainedElement::retain(element as usize),
                        guard,
                        hit: pointer_hit(element),
                    })
                };
                CFRelease(element as _);
                result
            };
            (run(), held)
        }).await;
        match task {
            Ok((Ok(candidate), held)) => Ok((held, candidate)),
            Ok((Err(refusal), held)) => Err((held, refusal)),
            Err(error) => Err((
                None,
                hit_focus_refusal(
                    "hit_focus_unknown",
                    format!("Hit discovery failed: {error}; AXFocused was not sent."),
                ),
            )),
        }
    };
    let clock = super::actionability::semantic_clock();
    let result = run_hit_focus_stage(
        &clock, cua_driver_core::actionability::DEFAULT_BUDGET, prior, discovery,
        |(lease, candidate), _| super::actionability::semantic_probe(
            lease.as_ref(), candidate.target.clone(), pid, window_id,
            super::actionability::semantic::SemanticIntent::Focus,
        ),
        |(lease, candidate)| async move {
            latency::spawn_action_blocking(move || {
                let held = lease;
                let run = || unsafe {
                    use crate::ax::actionability::{NativeReader, Reader};
                    use cua_driver_core::actionability::Evidence;
                    let target = candidate.target.as_ptr() as AXUIElementRef;
                    if ensure_sheet_target(&candidate.target).is_err() {
                        return Err(sheet_hit_focus_refusal(cua_driver_core::mutation::PriorInput::None));
                    }
                    if super::window_points::check_guard(&candidate.guard).is_err() {
                        return Err(hit_focus_refusal("hit_focus_target_changed", "The window geometry changed; AXFocused was not sent."));
                    }
                    let current = element_at_screen_position(pid, screen_x, screen_y);
                    let same_hit = current.is_some_and(|current| {
                        let same = CFEqual(current as CFTypeRef, target as CFTypeRef) != 0;
                        CFRelease(current as _);
                        same
                    });
                    if !same_hit {
                        return Err(hit_focus_refusal("hit_focus_target_changed", "The hit target changed or could not be read; AXFocused was not sent."));
                    }
                    let bound = matches!(super::actionability::semantic::bind_exact_with(
                        &mut super::actionability::semantic::NativeWindowReader,
                        candidate.target.clone(), pid, window_id,
                    ), Evidence::Known(_));
                    let capability = NativeReader.settable(target, "AXFocused");
                    if !hit_focus_can_write(true, same_hit, bound, capability)
                        || super::window_points::check_guard(&candidate.guard).is_err() {
                        return Err(hit_focus_refusal("hit_focus_target_changed", "The hit target, window binding, geometry, or AXFocused capability changed; AXFocused was not sent."));
                    }
                    let error = crate::input::ax_actions::focus_element_raw(candidate.target.as_ptr());
                    let outcome = crate::ax::write_outcome::native_write_outcome(
                        crate::ax::write_outcome::NativeWriteKind::SetAttribute, true,
                        &crate::ax::write_outcome::Settable::Unknown(crate::ax::bindings::kAXErrorFailure), error,
                    );
                    let chain = cua_driver_core::mutation::ChainResult::from_recorded(vec![outcome], prior).expect("one write");
                    if outcome == cua_driver_core::mutation::WriteOutcome::Delivered {
                        Ok(candidate.hit)
                    } else {
                        let disposition = chain.error_disposition(cua_driver_core::mutation::Postcondition::Indeterminate, false).expect("unconfirmed write");
                        let result = if disposition == cua_driver_contract::ErrorDisposition::NOT_DELIVERED {
                            hit_focus_refusal("hit_focus_write_failed", format!("AXFocused returned {error}"))
                        } else {
                            ToolResult::error(format!("AXFocused returned {error}; focus may have been delivered."))
                                .with_structured(serde_json::json!({"code":"hit_focus_write_failed", "effect":"unverifiable"}))
                                .with_disposition(disposition)
                        };
                        Err(result)
                    }
                };
                (run(), held)
            }).await
        },
    ).await;
    match result {
        Err(SelectionStageError::Discovery((held, refusal))) => (held, Err(project_hit_focus_refusal(refusal, prior))),
        Err(SelectionStageError::Refused(report)) => {
            let mut refusal = report.refusal_result().expect("terminal report");
            refusal.content.extend(ToolResult::error("The hit-target AXFocused write was not sent.").content);
            (None, Err(project_hit_focus_refusal(refusal, prior)))
        }
        Ok(Err(error)) => (None, Err(click_task_failure(format!("Hit focus worker failed ({error}); it may have run. Read fresh state before retrying."))
            .with_disposition(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP))),
        Ok(Ok((result, held))) => (held, result.map_err(|error| project_hit_focus_refusal(error, prior))),
    }
}

enum NativeFocusDiscoveryError {
    Next(Option<super::BackgroundMutationLease>),
    Refused(Option<super::BackgroundMutationLease>, Box<ToolResult>),
}

async fn run_live_native_focus_stage(
    lease: Option<super::BackgroundMutationLease>,
    leaf: crate::ax::snapshot::RetainedElement,
    element: (usize, bool),
    window: (i32, u32),
    foreground: bool,
    prior: cua_driver_core::mutation::PriorInput,
) -> (Option<super::BackgroundMutationLease>, Option<ToolResult>) {
    let (idx, read_back) = element;
    let (pid, window_id) = window;
    let mut snapshot = None;
    let discovery = async {
        let prepared = latency::spawn_action_blocking(move || {
            let run = || prepare_native_focus(&leaf, idx, pid, window_id, read_back, foreground);
            (run(), lease)
        })
        .await;
        let (route, held) = match prepared {
            Ok(value) => value,
            Err(error) => {
                return Err(NativeFocusDiscoveryError::Refused(
                    None,
                    Box::new(super::pre_dispatch_refusal(
                        "action_unavailable",
                        format!("native focus discovery failed: {error}"),
                    )),
                ))
            }
        };
        match route {
            NativeFocusRoute::Next => Err(NativeFocusDiscoveryError::Next(held)),
            NativeFocusRoute::Refused(reason) => Err(NativeFocusDiscoveryError::Refused(
                held,
                Box::new(super::pre_dispatch_refusal(
                    "action_unavailable",
                    format!("native focus unavailable: {reason}"),
                )),
            )),
            NativeFocusRoute::Ready(candidate) => {
                let prior_front = apps::frontmost_pid();
                snapshot = Some(if foreground {
                    WindowChangeDetector::snapshot_without_suppression(prior_front)
                } else {
                    WindowChangeDetector::snapshot(prior_front)
                });
                Ok((held, candidate))
            }
        }
    };
    let clock = super::actionability::semantic_clock();
    let result = run_native_focus_stage(
        &clock, cua_driver_core::actionability::DEFAULT_BUDGET, prior, discovery,
        |(lease, candidate), _| super::actionability::semantic_probe(
            lease.as_ref(), candidate.target.clone(), pid, window_id, super::actionability::semantic::SemanticIntent::Focus,
        ),
        |(lease, candidate)| async move {
            focus_guard::with_focus_suppressed(
                if foreground { None } else { Some(pid) }, apps::frontmost_pid(), "click.AXFocused",
                || async move { latency::spawn_action_blocking(move || {
                    let held = lease;
                    let run = || -> anyhow::Result<(AxClickOutcome, bool)> {
                        if foreground {
                            let before = crate::input::skylight::focus_generation();
                            let mut output = None;
                            let fronted = crate::input::skylight::with_foreground_assist(pid as libc::pid_t, window_id, || {
                                let effective_prior = if crate::input::skylight::focus_generation() != before { cua_driver_core::mutation::PriorInput::MayHaveDelivered } else { prior };
                                output = Some(perform_native_text_focus(&candidate, pid, window_id, true, effective_prior));
                                Ok(())
                            })?;
                            Ok((output.ok_or_else(|| anyhow::anyhow!("native focus did not execute"))??, fronted))
                        } else {
                            perform_native_text_focus(&candidate, pid, window_id, false, prior).map(|outcome| (outcome, false))
                        }
                    };
                    (run(), held)
                }).await },
            ).await
        },
    ).await;
    let (held, outcome) = match result {
        Err(SelectionStageError::Discovery(NativeFocusDiscoveryError::Next(held))) => return (held, None),
        Err(SelectionStageError::Discovery(NativeFocusDiscoveryError::Refused(held, refusal))) => return (held, Some(*refusal)),
        Err(SelectionStageError::Refused(report)) => (None, Err(project_focus_gate_refusal(*report, prior))),
        Ok(Err(error)) => (None, Err(click_task_failure(format!("native focus worker failed ({error}); the action may have run. Read fresh state before retrying.")).with_disposition(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP))),
        Ok(Ok((Err(error), held))) => (held, Err(native_focus_failure(&error))),
        Ok(Ok((Ok(outcome), held))) => (held, Ok(outcome)),
    };
    let changes = snapshot
        .expect("ready discovery creates a snapshot")
        .detect_sampled_async()
        .await;
    let result = match outcome {
        Ok((outcome, fronted)) => finish_ax_click(outcome, fronted, foreground, &changes),
        Err(refusal) => refusal,
    };
    (held, Some(result))
}

#[cfg(test)]
mod u32_stage_tests {
    use super::*;
    use cua_driver_core::actionability::{ActionabilityReport, Clock, Verdict};
    use cua_driver_core::mutation::PriorInput;
    use std::{
        future::Future,
        pin::Pin,
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    struct FakeClock;
    impl Clock for FakeClock {
        fn now(&self) -> Duration {
            Duration::ZERO
        }
        fn sleep(&self, _: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hit_focus_gate_refusal_prevents_write() {
        let writes = AtomicUsize::new(0);
        let counter = &writes;
        let queue = std::sync::Mutex::new(std::collections::VecDeque::from([73_u32]));
        let result = run_hit_focus_stage(
            &FakeClock,
            Duration::ZERO,
            PriorInput::None,
            async { Ok::<_, ()>(queue.lock().unwrap().pop_front().unwrap()) },
            |candidate, _| {
                Box::pin(async move {
                    assert_eq!(*candidate, 73);
                    ActionabilityReport {
                        verdict: Verdict::Terminal {
                            code: "disabled",
                            reason: "disabled".into(),
                        },
                        checks: vec![],
                        waited_ms: 0,
                        samples: 0,
                        last_facts: None,
                        disposition: None,
                    }
                })
            },
            |candidate| async move {
                assert_eq!(candidate, 73);
                counter.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "refusal must prevent hit-target AXFocused"
        );
        assert!(matches!(result, Err(SelectionStageError::Refused(_))));
        assert!(queue.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hit_focus_changed_target_after_gate_never_writes() {
        use cua_driver_core::actionability::Evidence;
        let writes = AtomicUsize::new(0);
        let counter = &writes;
        let current = std::sync::Arc::new(AtomicUsize::new(73));
        let probe_current = current.clone();
        let write_current = current.clone();
        let result = run_hit_focus_stage(
            &FakeClock,
            Duration::ZERO,
            PriorInput::None,
            async { Ok::<_, ()>(73_u32) },
            move |candidate, _| {
                let current = probe_current.clone();
                Box::pin(async move {
                    assert_eq!(*candidate, 73);
                    current.store(74, Ordering::SeqCst);
                    ActionabilityReport {
                        verdict: Verdict::Pass,
                        checks: vec![],
                        waited_ms: 0,
                        samples: 0,
                        last_facts: None,
                        disposition: None,
                    }
                })
            },
            |candidate| async move {
                if hit_focus_can_write(
                    true,
                    candidate as usize == write_current.load(Ordering::SeqCst),
                    true,
                    Evidence::Known(true),
                ) {
                    counter.fetch_add(1, Ordering::SeqCst);
                    true
                } else {
                    false
                }
            },
        )
        .await
        .unwrap_or_else(|_| panic!("gate passed"));
        assert!(!result);
        assert_eq!(writes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hit_focus_unknown_capability_never_falls_through() {
        use cua_driver_core::actionability::Evidence;
        let writes = AtomicUsize::new(0);
        let counter = &writes;
        let result = run_hit_focus_stage(
            &FakeClock,
            Duration::ZERO,
            PriorInput::None,
            async { focus_capability(Evidence::Unknown("read failed".into())).map(|()| 73_u32) },
            |_, _| Box::pin(async { panic!("unknown capability must not reach the gate") }),
            |_| async move {
                counter.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        assert!(matches!(result, Err(SelectionStageError::Discovery(_))));
        assert_eq!(writes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hit_focus_gate_receives_prior_key_scope_history() {
        let result = run_hit_focus_stage(
            &FakeClock,
            Duration::ZERO,
            PriorInput::MayHaveDelivered,
            async { Ok::<_, ()>(73_u32) },
            |_, _| {
                Box::pin(async {
                    ActionabilityReport {
                        verdict: Verdict::Terminal {
                            code: "disabled",
                            reason: "disabled".into(),
                        },
                        checks: vec![],
                        waited_ms: 0,
                        samples: 0,
                        last_facts: None,
                        disposition: None,
                    }
                })
            },
            |_| async { panic!("refusal must not write") },
        )
        .await;
        let Err(SelectionStageError::Refused(report)) = result else {
            panic!("gate must refuse")
        };
        assert_eq!(report.disposition, None);
        let projected = project_hit_focus_refusal(
            report.refusal_result().unwrap(),
            PriorInput::MayHaveDelivered,
        );
        assert_eq!(
            projected.disposition,
            Some(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP)
        );
        assert_eq!(
            projected.structured_content.unwrap()["effect"],
            "unverifiable"
        );
    }

    #[test]
    fn hit_focus_prior_projection_and_delivery_are_truthful() {
        use cua_driver_core::action_record::ActualDelivery;
        let mut refusal = hit_focus_refusal(
            "hit_focus_target_changed",
            "target changed. Nothing was sent.",
        );
        refusal.structured_content.as_mut().unwrap()["nothing_sent"] = serde_json::json!(true);
        refusal.structured_content.as_mut().unwrap()["message"] =
            serde_json::json!("no focus action and no keys were sent.");
        let projected = project_hit_focus_refusal(refusal, PriorInput::MayHaveDelivered);
        assert_eq!(
            projected.disposition,
            Some(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP)
        );
        assert!(projected.content.iter().all(|content| match content {
            cua_driver_core::protocol::Content::Text { text, .. } =>
                !text.contains("Nothing was sent."),
            _ => true,
        }));
        let structured = projected.structured_content.unwrap();
        assert_eq!(structured["effect"], "unverifiable");
        assert!(structured.get("dispatched").is_none());
        assert!(structured.get("nothing_sent").is_none());
        assert_eq!(
            structured["message"],
            "the hit-target focus and keys were not sent."
        );
        let delivered = px_ax_press_result("focused", None, None);
        assert_eq!(delivered.structured_content.unwrap()["path"], "ax");
        assert_eq!(
            delivered.action_record.unwrap().actual_delivery,
            Some(ActualDelivery::Background)
        );
    }

    #[test]
    fn post_press_selection_uses_selection_delivery_not_press_delivery() {
        use cua_driver_core::action_record::ActualDelivery;
        let outcome = (
            "selected".into(),
            false,
            Some(ClickEvidence::Selected),
            false,
        );
        let (outcome, actual_fronted) = post_press_delivery(outcome, true, false);
        let result = finish_ax_click(outcome, actual_fronted, true, &Changes::not_polled());
        assert_eq!(result.structured_content.as_ref().unwrap()["path"], "ax");
        assert_eq!(
            result.action_record.unwrap().actual_delivery,
            Some(ActualDelivery::Background)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_focus_gate_refusal_prevents_write() {
        let writes = AtomicUsize::new(0);
        let counter = &writes;
        let queue = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
            73_u32,
        ])));
        let discovery_queue = queue.clone();
        let result = run_native_focus_stage(
            &FakeClock,
            Duration::ZERO,
            PriorInput::None,
            async move { Ok::<_, ()>(discovery_queue.lock().unwrap().pop_front().unwrap()) },
            |candidate, _| {
                Box::pin(async move {
                    assert_eq!(*candidate, 73);
                    ActionabilityReport {
                        verdict: Verdict::Terminal {
                            code: "disabled",
                            reason: "disabled".into(),
                        },
                        checks: vec![],
                        waited_ms: 0,
                        samples: 0,
                        last_facts: None,
                        disposition: None,
                    }
                })
            },
            |candidate| async move {
                assert_eq!(candidate, 73);
                counter.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "refusal must prevent AXFocused"
        );
        assert!(matches!(result, Err(SelectionStageError::Refused(_))));
        assert!(queue.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_focus_changed_target_after_gate_never_writes() {
        use cua_driver_core::actionability::Evidence;
        let writes = AtomicUsize::new(0);
        let target = std::sync::Arc::new(AtomicUsize::new(73));
        let probe_target = target.clone();
        let write_target = target.clone();
        let counter = &writes;
        let result = dispatch_gated_write(
            SelectionSite::NativeFocus,
            &FakeClock,
            Duration::ZERO,
            PriorInput::None,
            73_u32,
            move |candidate, _| {
                let target = probe_target.clone();
                Box::pin(async move {
                    assert_eq!(*candidate, 73);
                    target.store(74, Ordering::SeqCst);
                    ActionabilityReport {
                        verdict: Verdict::Pass,
                        checks: vec![],
                        waited_ms: 0,
                        samples: 0,
                        last_facts: None,
                        disposition: None,
                    }
                })
            },
            |candidate| async move {
                if native_focus_recheck(
                    candidate as usize == write_target.load(Ordering::SeqCst),
                    true,
                    Evidence::Known(true),
                    true,
                ) {
                    counter.fetch_add(1, Ordering::SeqCst);
                    true
                } else {
                    false
                }
            },
        )
        .await
        .unwrap();
        assert!(!result);
        assert_eq!(writes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn native_focus_unknown_capability_never_falls_through() {
        use cua_driver_core::actionability::Evidence;
        let writes = AtomicUsize::new(0);
        let fallbacks = AtomicUsize::new(0);
        let capability = Evidence::Unknown("read failed".into());
        match focus_capability_refusal(capability.clone()) {
            Some(NativeFocusRoute::Refused(_)) => {}
            Some(NativeFocusRoute::Next) => {
                fallbacks.fetch_add(1, Ordering::SeqCst);
            }
            Some(NativeFocusRoute::Ready(_)) | None => {
                writes.fetch_add(1, Ordering::SeqCst);
            }
        }
        assert!(!native_focus_recheck(true, true, capability, true));
        assert_eq!(
            (
                writes.load(Ordering::SeqCst),
                fallbacks.load(Ordering::SeqCst)
            ),
            (0, 0)
        );
    }

    #[test]
    fn native_focus_refusal_preserves_prior_input() {
        let report = ActionabilityReport {
            verdict: Verdict::Terminal {
                code: "disabled",
                reason: "disabled".into(),
            },
            checks: vec![],
            waited_ms: 0,
            samples: 1,
            last_facts: None,
            disposition: None,
        };
        let result = project_focus_gate_refusal(report, PriorInput::MayHaveDelivered);
        assert_eq!(
            result.disposition,
            Some(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP)
        );
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["effect"], "unverifiable");
        assert_eq!(structured["code"], "element_not_actionable");
        assert!(structured.get("dispatched").is_none());
    }

    struct FakeSelectionReader {
        role: &'static str,
        selected: cua_driver_core::actionability::Evidence<bool>,
    }
    impl crate::input::ax_actions::SelectionEvidenceReader for FakeSelectionReader {
        type Element = u32;
        fn role(&mut self, _: &u32) -> cua_driver_core::actionability::Evidence<String> {
            cua_driver_core::actionability::Evidence::Known(self.role.into())
        }
        fn parent(&mut self, _: &u32) -> cua_driver_core::actionability::Evidence<u32> {
            panic!("row boundary must not be crossed")
        }
        fn selected(&mut self, _: &u32) -> cua_driver_core::actionability::Evidence<bool> {
            self.selected.clone()
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn post_press_selection_gate_refusal_blocks_write() {
        let writes = AtomicUsize::new(0);
        let write_count = &writes;
        let result = dispatch_gated_write(
            SelectionSite::PostPress,
            &FakeClock,
            Duration::ZERO,
            PriorInput::None,
            73_u32,
            |candidate, _| {
                Box::pin(async move {
                    assert_eq!(*candidate, 73);
                    ActionabilityReport {
                        verdict: Verdict::Terminal {
                            code: "disabled",
                            reason: "disabled".into(),
                        },
                        checks: vec![],
                        waited_ms: 0,
                        samples: 0,
                        last_facts: None,
                        disposition: None,
                    }
                })
            },
            |candidate| async move {
                assert_eq!(candidate, 73);
                write_count.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "refusal must prevent AXSelected"
        );
        assert!(result.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn post_press_changed_target_after_gate_never_writes() {
        let writes = AtomicUsize::new(0);
        let current_target = std::sync::Arc::new(AtomicUsize::new(73));
        let write_count = &writes;
        let probe_binding = current_target.clone();
        let write_binding = current_target.clone();
        let result = dispatch_gated_write(
            SelectionSite::PostPress,
            &FakeClock,
            Duration::ZERO,
            PriorInput::None,
            73_u32,
            move |candidate, _| {
                let binding = probe_binding.clone();
                Box::pin(async move {
                    assert_eq!(*candidate, 73);
                    binding.store(74, Ordering::SeqCst);
                    ActionabilityReport {
                        verdict: Verdict::Pass,
                        checks: vec![],
                        waited_ms: 0,
                        samples: 0,
                        last_facts: None,
                        disposition: None,
                    }
                })
            },
            |candidate| async move {
                recheck_selection_then_write(
                    || {
                        if candidate as usize == write_binding.load(Ordering::SeqCst) {
                            Ok(())
                        } else {
                            Err(SelectionUnavailable::Changed)
                        }
                    },
                    || write_count.fetch_add(1, Ordering::SeqCst),
                )
            },
        )
        .await
        .unwrap();
        assert_eq!(result, Err(SelectionUnavailable::Changed));
        assert_eq!(writes.load(Ordering::SeqCst), 0);
    }

    /// #281.2: an item whose AXSelected reads fine but is not settable (a
    /// Finder-style list) says so, instead of claiming the target changed or
    /// went away; a changed target keeps its own message. Neither writes.
    #[test]
    fn a_selection_target_that_is_not_settable_says_so() {
        let history = ClickHistory {
            prior: PriorInput::None,
            press: None,
            press_error: None,
            idx: 4,
            role: "AXRow".into(),
            title: "Documents".into(),
            read_back: false,
        };
        let text_of = |unavailable| {
            let (lease, result) = project_live_selection_result(
                Ok(Ok((
                    Some(Err(unavailable)),
                    None,
                    PriorInput::None,
                    Ok(false),
                ))),
                history.clone(),
            );
            assert!(lease.is_none());
            let wire = cua_driver_core::mcp_result::conforming_tool_result(
                "click",
                serde_json::to_value(result.expect_err("the selection was not written"))
                    .expect("a tool result serializes"),
            );
            wire["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        };
        let not_settable = text_of(SelectionUnavailable::NotSettable);
        assert!(
            not_settable.contains("exposes AXSelected but it is not settable"),
            "{not_settable}"
        );
        assert!(
            !not_settable.contains("changed or became unavailable"),
            "{not_settable}"
        );
        let changed = text_of(SelectionUnavailable::Changed);
        assert!(
            changed.contains("changed or became unavailable"),
            "{changed}"
        );
        let mut written = 0;
        assert_eq!(
            recheck_selection_then_write(
                || Err(SelectionUnavailable::NotSettable),
                || written += 1
            ),
            Err(SelectionUnavailable::NotSettable)
        );
        assert_eq!(written, 0);
    }

    /// #286: the fast-path check may move a click to where the element is
    /// now. A background click whose moved window-local point leaves the live
    /// frame is refused with that point, the same rule the requested point
    /// gets; inside the frame, and in the foreground, the moved point is used.
    #[test]
    fn a_relocated_background_point_outside_the_frame_is_refused() {
        let frame = Some((400.0, 300.0));
        assert_eq!(
            relocated_point((110.0, 210.0, 10.0, 10.0), Some((5.0, -4.0)), frame, false),
            Ok((115.0, 206.0, 15.0, 6.0))
        );
        assert_eq!(
            relocated_point((500.0, 210.0, 398.0, 10.0), Some((6.0, 0.0)), frame, false),
            Err((404.0, 10.0))
        );
        assert_eq!(
            relocated_point((110.0, 205.0, 10.0, 2.0), Some((0.0, -3.0)), frame, false),
            Err((10.0, -1.0))
        );
        assert_eq!(
            relocated_point((500.0, 210.0, 398.0, 10.0), Some((6.0, 0.0)), frame, true),
            Ok((506.0, 210.0, 404.0, 10.0))
        );
        assert_eq!(
            relocated_point((1.0, 2.0, 3.0, 4.0), None, frame, false),
            Ok((1.0, 2.0, 3.0, 4.0))
        );
        assert!(point_outside_frame(400.5, 10.0, (400.0, 300.0)));
        assert!(!point_outside_frame(400.0, 300.0, (400.0, 300.0)));
    }

    #[test]
    fn post_press_refusal_preserves_prior_input() {
        use cua_driver_core::mutation::{ChainResult, Reason, WriteOutcome};
        let history = ClickHistory {
            prior: PriorInput::MayHaveDelivered,
            press: Some(
                ChainResult::from_recorded(
                    vec![WriteOutcome::FallThrough(Reason::Unsupported)],
                    PriorInput::MayHaveDelivered,
                )
                .unwrap(),
            ),
            press_error: Some(-25205),
            idx: 1,
            role: "AXRow".into(),
            title: String::new(),
            read_back: false,
        };
        let report = ActionabilityReport {
            verdict: Verdict::Terminal {
                code: "disabled",
                reason: "disabled".into(),
            },
            checks: vec![],
            waited_ms: 0,
            samples: 1,
            last_facts: None,
            disposition: None,
        };
        let result = project_gate_refusal(report, &history);
        assert_eq!(
            result.disposition,
            Some(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP)
        );
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["effect"], "unverifiable");
        assert!(structured.get("dispatched").is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn post_press_gate_wait_receives_prior_input() {
        use cua_driver_core::actionability::DispositionIntent;
        for (prior, expected) in [
            (PriorInput::None, Some(DispositionIntent::NotDeliveredSafe)),
            (PriorInput::MayHaveDelivered, None),
        ] {
            let report = dispatch_gated_write(
                SelectionSite::PostPress,
                &FakeClock,
                Duration::ZERO,
                prior,
                73_u32,
                |_, _| {
                    Box::pin(async {
                        ActionabilityReport {
                            verdict: Verdict::Terminal {
                                code: "disabled",
                                reason: "disabled".into(),
                            },
                            checks: vec![],
                            waited_ms: 0,
                            samples: 0,
                            last_facts: None,
                            disposition: None,
                        }
                    })
                },
                |_| async { panic!("refused selection must not write") },
            )
            .await
            .unwrap_err();
            assert_eq!(report.disposition, expected);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn selection_gate_refusal_blocks_both_selection_sites() {
        let writes = [AtomicUsize::new(0), AtomicUsize::new(0)];
        let discoveries = AtomicUsize::new(0);
        let discovery_queue = std::sync::Mutex::new(std::collections::VecDeque::from([73_u32]));
        let counter = &writes[0];
        let first = run_selection_candidate(
            SelectionSite::First,
            &FakeClock,
            Duration::ZERO,
            PriorInput::None,
            73_u32,
            |candidate, _| {
                Box::pin(async move {
                    assert_eq!(*candidate, 73);
                    ActionabilityReport {
                        verdict: Verdict::Terminal {
                            code: "disabled",
                            reason: "disabled".into(),
                        },
                        checks: vec![],
                        waited_ms: 0,
                        samples: 0,
                        last_facts: None,
                        disposition: None,
                    }
                })
            },
            |candidate| async move {
                assert_eq!(candidate, 73);
                counter.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        let counter = &writes[1];
        let post = run_post_press_selection(
            &FakeClock,
            Duration::ZERO,
            PriorInput::None,
            async {
                discoveries.fetch_add(1, Ordering::SeqCst);
                Ok::<_, ()>(discovery_queue.lock().unwrap().pop_front().unwrap())
            },
            |candidate, _| {
                Box::pin(async move {
                    assert_eq!(*candidate, 73);
                    ActionabilityReport {
                        verdict: Verdict::Terminal {
                            code: "disabled",
                            reason: "disabled".into(),
                        },
                        checks: vec![],
                        waited_ms: 0,
                        samples: 0,
                        last_facts: None,
                        disposition: None,
                    }
                })
            },
            |candidate| async move {
                assert_eq!(candidate, 73);
                counter.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        assert_eq!(
            [
                writes[0].load(Ordering::SeqCst),
                writes[1].load(Ordering::SeqCst)
            ],
            [0, 0],
            "both refusals must prevent AXSelected"
        );
        assert_eq!(discoveries.load(Ordering::SeqCst), 1);
        assert!(discovery_queue.lock().unwrap().is_empty());
        assert!(first.is_err());
        assert!(matches!(post, Err(SelectionStageError::Refused(_))));
    }

    #[test]
    fn first_selection_unknown_discovery_never_presses_or_writes() {
        let presses = AtomicUsize::new(0);
        let writes = AtomicUsize::new(0);
        let discovery = crate::input::ax_actions::discover_selection_with(
            FakeSelectionReader {
                role: "AXRow",
                selected: cua_driver_core::actionability::Evidence::Unknown("read failed".into()),
            },
            73,
        );
        match first_selection_route(discovery) {
            FirstSelectionRoute::Next => {
                presses.fetch_add(1, Ordering::SeqCst);
            }
            FirstSelectionRoute::Select(_) => {
                writes.fetch_add(1, Ordering::SeqCst);
            }
            FirstSelectionRoute::Stop(_) => {}
        }
        assert_eq!(
            (
                presses.load(Ordering::SeqCst),
                writes.load(Ordering::SeqCst)
            ),
            (0, 0)
        );
    }

    #[test]
    fn first_selection_confirmed_absent_keeps_next_route() {
        let presses = AtomicUsize::new(0);
        let writes = AtomicUsize::new(0);
        let discovery = crate::input::ax_actions::discover_selection_with(
            FakeSelectionReader {
                role: "AXRow",
                selected: cua_driver_core::actionability::Evidence::Absent,
            },
            73,
        );
        match first_selection_route(discovery) {
            FirstSelectionRoute::Next => {
                presses.fetch_add(1, Ordering::SeqCst);
            }
            FirstSelectionRoute::Select(_) => {
                writes.fetch_add(1, Ordering::SeqCst);
            }
            FirstSelectionRoute::Stop(_) => {}
        }
        assert_eq!(
            (
                presses.load(Ordering::SeqCst),
                writes.load(Ordering::SeqCst)
            ),
            (1, 0)
        );
    }

    #[test]
    fn first_selection_unchecked_cell_parent_is_unknown() {
        let discovery = crate::input::ax_actions::discover_selection_with(
            FakeSelectionReader {
                role: "AXCell",
                selected: cua_driver_core::actionability::Evidence::Absent,
            },
            73,
        );
        assert!(matches!(
            first_selection_route(discovery),
            FirstSelectionRoute::Stop(_)
        ));
    }
}

fn finish_ax_click(
    (msg, suspected_noop, evidence, selection_via_pixel): AxClickOutcome,
    fronted: bool,
    foreground: bool,
    changes: &Changes,
) -> ToolResult {
    finish_ax_click_with_web(
        (msg, suspected_noop, evidence, selection_via_pixel),
        fronted,
        foreground,
        changes,
        false,
    )
}

fn finish_ax_click_with_web(
    (mut msg, suspected_noop, evidence, selection_via_pixel): AxClickOutcome,
    fronted: bool,
    foreground: bool,
    changes: &Changes,
    web_unchanged: bool,
) -> ToolResult {
    let has_opened_surfaces =
        !changes.earlier_new_windows.is_empty() || !changes.new_windows.is_empty();
    // Opened-window evidence cannot be attached to suspected_noop. The
    // unadvertised AX press remains unconfirmed.
    let suspected_noop = suspected_noop && !has_opened_surfaces;
    let web_unchanged = web_unchanged
        && changes.polled
        && !has_opened_surfaces
        && evidence.is_none()
        && !suspected_noop;
    if web_unchanged {
        msg.push_str("\nThe page did not change after this background press. Check the window before retrying; if it did not react, retry with delivery_mode:\"foreground\" if allowed.");
    }
    msg.push_str(&changes.result_suffix());
    let mut structured =
        ax_click_structured(selection_via_pixel, fronted, evidence, suspected_noop);
    if web_unchanged {
        structured["effect"] = serde_json::json!("suspected_noop");
        structured["escalation"] = serde_json::json!({"recommended":"foreground", "reason":"Check the window first; a press with no visible effect can still have acted. If it did not, retry with delivery_mode:\"foreground\" if allowed."});
    }
    let result = ToolResult::text(msg).with_structured(structured);
    use cua_driver_core::action_record::{ActionTransport, ActualDelivery, RequestedDelivery};
    let transport = match (selection_via_pixel, fronted) {
        (false, _) => ActionTransport::MacosAxAction,
        (true, false) => ActionTransport::MacosCgEventPid,
        (true, true) => ActionTransport::MacosCgEventHid,
    };
    let requested = if foreground {
        RequestedDelivery::Foreground
    } else {
        RequestedDelivery::Background
    };
    let actual = if fronted {
        ActualDelivery::Foreground
    } else {
        ActualDelivery::Background
    };
    match evidence {
        Some(evidence) => {
            result.with_action_record(evidence.record(transport, requested, actual, Some(changes)))
        }
        None if has_opened_surfaces => result.with_action_record(unverifiable_click_record(
            transport,
            requested,
            actual,
            Some(changes),
        )),
        None => result,
    }
}

fn elapsed_ms(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The outcome of an AXSelected write by the selection fallback. `tied`
/// when a retained item read unselected before and selected after, with no
/// physical input in between; otherwise the write is real but cannot be
/// told apart from a row that was already selected.
fn selection_write_outcome(
    tied: bool,
    selected_role: &str,
    element: (usize, &str, &str),
    after_error: Option<crate::ax::bindings::AXError>,
) -> AxClickOutcome {
    let (idx, role, title) = element;
    let after = after_error
        .map(|err| format!(" after AXPress returned {err}"))
        .unwrap_or_default();
    if tied {
        return (
            format!(
                "✅ Selected nearest {selected_role} for [{idx}] {role} \"{title}\"{after}; \
                 confirmed AXSelected=true."
            ),
            false,
            Some(ClickEvidence::Selected),
            false,
        );
    }
    (
        format!(
            "⚠️ Selected nearest {selected_role} for [{idx}] {role} \"{title}\"{after}; \
             AXSelected=true reads back, but the change could not be tied to this click (it \
             may have been selected already, or other input happened). Read the window before \
             repeating it."
        ),
        false,
        None,
        false,
    )
}

fn unconfirmed_selection_write(
    selected_role: &str,
    element: (usize, &str, &str),
) -> AxClickOutcome {
    let (idx, role, title) = element;
    (
        format!("⚠️ Sent an AXSelected write to the nearest {selected_role} for [{idx}] {role} \"{title}\", but could not confirm it. Read the window before repeating it."),
        false,
        None,
        false,
    )
}

fn selection_attempt_outcome(
    attempt: crate::input::ax_actions::SelectAttempt,
    element: (usize, &str, &str),
    after_error: Option<crate::ax::bindings::AXError>,
    prior: cua_driver_core::mutation::PriorInput,
    tied: impl FnOnce() -> bool,
) -> anyhow::Result<Option<AxClickOutcome>> {
    use crate::input::ax_actions::SelectAttempt;
    use cua_driver_core::mutation::{ChainResult, Postcondition, WriteOutcome};
    match attempt {
        SelectAttempt::NotAttempted => Ok(None),
        SelectAttempt::WriteSentUnconfirmed(role, error, outcome) => {
            let chain = ChainResult::from_recorded(vec![outcome], prior).expect("one write");
            if matches!(outcome, WriteOutcome::StopNotDelivered(_)) {
                return Err(ClickWriteFailure {
                    message: format!("AXSelected on {role} returned {error}"),
                    disposition: chain
                        .error_disposition(Postcondition::Indeterminate, false)
                        .expect("unconfirmed write"),
                }
                .into());
            }
            Ok(Some(unconfirmed_selection_write(&role, element)))
        }
        SelectAttempt::Confirmed(role, _, outcome) => {
            let _chain = ChainResult::from_recorded(vec![outcome], prior).expect("one write");
            Ok(Some(selection_write_outcome(
                tied(),
                &role,
                element,
                after_error,
            )))
        }
    }
}

#[derive(Debug)]
struct ClickWriteFailure {
    message: String,
    disposition: cua_driver_contract::ErrorDisposition,
}
impl std::fmt::Display for ClickWriteFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for ClickWriteFailure {}

/// The failure for an AX action whose perform return the core write-outcome
/// rule calls not delivered (accessibility disabled): the app never received
/// it, so the disposition is `NOT_DELIVERED` and only prior input can make it
/// suspected instead.
fn perform_error_failure(
    ax_action: &str,
    err: crate::ax::bindings::AXError,
    chain: &cua_driver_core::mutation::ChainResult,
) -> ClickWriteFailure {
    ClickWriteFailure {
        message: format!("AXUIElementPerformAction({ax_action}) returned {err}"),
        disposition: chain
            .error_disposition(
                cua_driver_core::mutation::Postcondition::Indeterminate,
                false,
            )
            .expect("unconfirmed write"),
    }
}

#[cfg(test)]
mod perform_error_failure_tests {
    use super::{element_click_failure, perform_error_failure, perform_outcome};
    use crate::ax::bindings::{
        kAXErrorAPIDisabled, kAXErrorActionUnsupported, kAXErrorCannotComplete,
        kAXErrorIllegalArgument, kAXErrorInvalidUIElement, kAXErrorNotImplemented,
    };
    use cua_driver_contract::ErrorDisposition;
    use cua_driver_core::mutation::{ChainResult, PriorInput, Reason, WriteOutcome};

    #[test]
    fn uncertain_selection_preparation_is_publicly_unverifiable() {
        let failure = super::ClickWriteFailure {
            message: "Selection click was not sent; preparation may have sent input.".into(),
            disposition: ErrorDisposition::SUSPECTED_NOOP,
        };
        let result = element_click_failure(&failure.into());
        let value = result
            .structured_content
            .expect("uncertainty must be visible");
        assert_eq!(value["effect"], "unverifiable");
        assert_eq!(value["retryable"], false);
    }

    /// The click's APIDisabled rule (#279): an accessibility-disabled perform
    /// proves nothing was sent, so it reaches the caller as the
    /// `action_unavailable` refusal with `dispatched: false`, never as an
    /// unverifiable action the caller would read the window for.
    #[test]
    fn accessibility_disabled_press_is_refused_as_not_delivered() {
        let outcome = perform_outcome(kAXErrorAPIDisabled);
        assert_eq!(
            outcome,
            WriteOutcome::StopNotDelivered(Reason::PermissionDenied)
        );
        let chain = ChainResult::from_recorded(vec![outcome], PriorInput::None).expect("one write");
        assert!(chain.no_input());
        let failure = perform_error_failure("AXPress", kAXErrorAPIDisabled, &chain);
        let result = element_click_failure(&failure.into());
        assert_eq!(result.is_error, Some(true));
        assert_eq!(result.disposition, Some(ErrorDisposition::NOT_DELIVERED));
        let structured = result.structured_content.expect("a coded refusal");
        assert_eq!(structured["code"], "action_unavailable");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
    }

    /// The same perform after input that may have been delivered is not a
    /// refusal: the click cannot claim nothing was sent.
    #[test]
    fn accessibility_disabled_press_after_prior_input_is_not_a_refusal() {
        let chain = ChainResult::from_recorded(
            vec![perform_outcome(kAXErrorAPIDisabled)],
            PriorInput::MayHaveDelivered,
        )
        .expect("one write");
        assert!(!chain.no_input());
        let result = element_click_failure(
            &perform_error_failure("AXPress", kAXErrorAPIDisabled, &chain).into(),
        );
        assert_eq!(result.is_error, Some(true));
        assert_ne!(
            result
                .structured_content
                .as_ref()
                .and_then(|value| value.get("dispatched")),
            Some(&serde_json::json!(false))
        );
    }

    /// One meaning per perform error (#277, #279). Only a fall-through proves
    /// nothing was sent; every other non-success that is not a proved refusal
    /// may have acted.
    #[test]
    fn perform_outcome_keeps_one_meaning_per_error() {
        assert_eq!(perform_outcome(0), WriteOutcome::Delivered);
        assert_eq!(
            perform_outcome(kAXErrorActionUnsupported),
            WriteOutcome::FallThrough(Reason::Unsupported)
        );
        assert_eq!(
            perform_outcome(kAXErrorNotImplemented),
            WriteOutcome::FallThrough(Reason::NotImplemented)
        );
        assert_eq!(
            perform_outcome(kAXErrorAPIDisabled),
            WriteOutcome::StopNotDelivered(Reason::PermissionDenied)
        );
        assert_eq!(
            perform_outcome(kAXErrorCannotComplete),
            WriteOutcome::StopUncertain(Reason::CannotComplete)
        );
        for uncertain in [kAXErrorIllegalArgument, kAXErrorInvalidUIElement] {
            assert!(
                matches!(perform_outcome(uncertain), WriteOutcome::StopUncertain(_)),
                "{uncertain} after a sent press may have acted"
            );
        }
    }
}

/// The core write-outcome rule for a sent AX Perform that returned `err`.
///
/// Every route that sends an AX action classifies its return through this
/// function (#277, #279): `Delivered` acted, `FallThrough` proves nothing was
/// sent so another rung may run, `StopNotDelivered` proves the app never got
/// it, and everything else — `IllegalArgument` and `InvalidUIElement`
/// included, since a press can tear its element down before the reply — may
/// have acted and must never be resent.
pub(super) fn perform_outcome(
    err: crate::ax::bindings::AXError,
) -> cua_driver_core::mutation::WriteOutcome {
    crate::ax::write_outcome::native_write_outcome(
        crate::ax::write_outcome::NativeWriteKind::Perform,
        true,
        &crate::ax::write_outcome::Settable::Unknown(crate::ax::bindings::kAXErrorFailure),
        err,
    )
}

/// Whether a non-success perform return proves the app did not act on it:
/// nothing was sent (`FallThrough`) or it was proved not delivered
/// (`StopNotDelivered`). Every other return may have acted, so no route may
/// follow it with another actuation.
pub(super) fn perform_sent_nothing(err: crate::ax::bindings::AXError) -> bool {
    use cua_driver_core::mutation::WriteOutcome;
    matches!(
        perform_outcome(err),
        WriteOutcome::FallThrough(_) | WriteOutcome::StopNotDelivered(_)
    )
}

fn post_press_should_select(err: crate::ax::bindings::AXError) -> bool {
    matches!(
        perform_outcome(err),
        cua_driver_core::mutation::WriteOutcome::FallThrough(_)
    )
}

fn direct_perform_evidence(
    reason: cua_driver_core::mutation::Reason,
    observe: impl FnOnce() -> Option<ClickEvidence>,
) -> (
    cua_driver_core::mutation::WriteOutcome,
    Option<ClickEvidence>,
) {
    classify_perform_evidence(
        cua_driver_core::mutation::WriteOutcome::StopUncertain(reason),
        observe,
    )
}

fn ancestor_perform_evidence(
    outcome: cua_driver_core::mutation::WriteOutcome,
    observe: impl FnOnce() -> Option<ClickEvidence>,
) -> (
    cua_driver_core::mutation::WriteOutcome,
    Option<ClickEvidence>,
) {
    classify_perform_evidence(outcome, observe)
}

/// Resolve only uninformative Perform errors from fresh target-tied evidence.
fn classify_perform_evidence(
    outcome: cua_driver_core::mutation::WriteOutcome,
    observe: impl FnOnce() -> Option<ClickEvidence>,
) -> (
    cua_driver_core::mutation::WriteOutcome,
    Option<ClickEvidence>,
) {
    use cua_driver_core::mutation::{Reason, WriteOutcome};
    match outcome {
        WriteOutcome::Delivered => (outcome, observe()),
        WriteOutcome::StopUncertain(reason @ (Reason::AttributeUnsupported | Reason::NoValue)) => {
            let evidence = observe().filter(|evidence| {
                matches!(
                    evidence,
                    ClickEvidence::Selected
                        | ClickEvidence::TitleNamesTarget
                        | ClickEvidence::ToggleChanged
                )
            });
            (
                reason.classify_perform_with_observed_effect(evidence.is_some()),
                evidence,
            )
        }
        _ => (outcome, None),
    }
}

#[cfg(test)]
mod u32_fresh_perform_tests {
    use super::{
        ancestor_action_kind, ancestor_perform_evidence, classify_perform_evidence,
        direct_perform_evidence, ClickEvidence,
    };
    use cua_driver_core::mutation::{Reason, WriteOutcome};

    macro_rules! fresh_case {
        ($name:ident, $path:ident, $reason:ident, $evidence:ident) => {
            #[test]
            fn $name() {
                let reason = Reason::$reason;
                let evidence = ClickEvidence::$evidence;
                let (outcome, observed) = $path(reason, evidence);
                assert_eq!(outcome, WriteOutcome::Delivered);
                assert_eq!(observed, Some(evidence));
            }
        };
    }
    fn direct(reason: Reason, evidence: ClickEvidence) -> (WriteOutcome, Option<ClickEvidence>) {
        direct_perform_evidence(reason, || Some(evidence))
    }
    fn ancestor(reason: Reason, evidence: ClickEvidence) -> (WriteOutcome, Option<ClickEvidence>) {
        let chain = vec![
            (Some("AXCell".into()), vec!["AXOpen".into()], false),
            (Some("AXOutline".into()), vec![], true),
        ];
        assert_eq!(ancestor_action_kind(&chain, true), Some((0, "AXOpen")));
        ancestor_perform_evidence(WriteOutcome::StopUncertain(reason), || Some(evidence))
    }
    fresh_case!(
        direct_unsupported_selected,
        direct,
        AttributeUnsupported,
        Selected
    );
    fresh_case!(
        direct_unsupported_title,
        direct,
        AttributeUnsupported,
        TitleNamesTarget
    );
    fresh_case!(direct_no_value_selected, direct, NoValue, Selected);
    fresh_case!(direct_no_value_title, direct, NoValue, TitleNamesTarget);
    fresh_case!(
        ancestor_unsupported_selected,
        ancestor,
        AttributeUnsupported,
        Selected
    );
    fresh_case!(
        ancestor_unsupported_title,
        ancestor,
        AttributeUnsupported,
        TitleNamesTarget
    );
    fresh_case!(ancestor_no_value_selected, ancestor, NoValue, Selected);
    fresh_case!(ancestor_no_value_title, ancestor, NoValue, TitleNamesTarget);

    #[test]
    fn sheet_close_and_missing_effect_remain_uncertain() {
        for reason in [Reason::AttributeUnsupported, Reason::NoValue] {
            for evidence in [None, Some(ClickEvidence::SheetClosed)] {
                let expected = (WriteOutcome::StopUncertain(reason), None);
                assert_eq!(direct_perform_evidence(reason, || evidence), expected);
                assert_eq!(
                    ancestor_perform_evidence(WriteOutcome::StopUncertain(reason), || evidence),
                    expected
                );
            }
        }
    }

    #[test]
    fn shared_leaf_classifier_preserves_other_outcomes_and_success_evidence() {
        for outcome in [
            WriteOutcome::StopUncertain(Reason::Failure),
            WriteOutcome::StopNotDelivered(Reason::PermissionDenied),
            WriteOutcome::FallThrough(Reason::Unsupported),
        ] {
            let (classified, evidence) =
                classify_perform_evidence(outcome, || panic!("must not observe this outcome"));
            assert_eq!((classified, evidence), (outcome, None));
        }
        assert_eq!(
            classify_perform_evidence(WriteOutcome::Delivered, || Some(ClickEvidence::SheetClosed)),
            (WriteOutcome::Delivered, Some(ClickEvidence::SheetClosed))
        );
        assert_eq!(
            classify_perform_evidence(WriteOutcome::StopUncertain(Reason::NoValue), || Some(
                ClickEvidence::Selected
            )),
            (WriteOutcome::Delivered, Some(ClickEvidence::Selected))
        );
    }
}

#[cfg(test)]
mod u32_outcome_tests {
    use super::{ax_click_structured, post_press_should_select, selection_attempt_outcome};
    use crate::ax::bindings::{kAXErrorAttributeUnsupported, kAXErrorIllegalArgument, AXError};
    use crate::input::ax_actions::{select_with, SelectionOps};
    use cua_driver_core::mutation::PriorInput;

    struct FakeSelection {
        selected: bool,
        writes: usize,
        error: AXError,
    }

    impl SelectionOps for FakeSelection {
        type Element = usize;
        fn role(&mut self, _: &usize) -> Option<String> {
            Some("AXCell".into())
        }
        fn parent(&mut self, _: &usize) -> Option<usize> {
            None
        }
        fn selected(&mut self, _: &usize) -> Option<bool> {
            Some(self.selected)
        }
        fn select(&mut self, _: &usize) -> Result<(), AXError> {
            self.writes += 1;
            self.selected = true;
            Err(self.error)
        }
        fn center(&mut self, _: &usize) -> Option<(f64, f64)> {
            None
        }
    }

    #[test]
    fn perform_attribute_unsupported_requires_fresh_tied_effect() {
        use cua_driver_core::mutation::{Reason, WriteOutcome};
        assert_eq!(
            Reason::AttributeUnsupported.classify_perform_with_observed_effect(false),
            WriteOutcome::StopUncertain(Reason::AttributeUnsupported)
        );
        assert_eq!(
            Reason::AttributeUnsupported.classify_perform_with_observed_effect(true),
            WriteOutcome::Delivered
        );
        let mut ops = FakeSelection {
            selected: false,
            writes: 0,
            error: kAXErrorIllegalArgument,
        };
        let mut pixels = 0;
        if post_press_should_select(kAXErrorAttributeUnsupported) {
            let attempt = select_with(&mut ops, 0);
            if selection_attempt_outcome(
                attempt,
                (1, "AXCell", "label"),
                None,
                PriorInput::None,
                || false,
            )
            .unwrap()
            .is_none()
            {
                pixels += 1;
            }
        }
        assert_eq!(
            ops.writes + pixels,
            0,
            "no second AXSelected or pixel write without a fresh tied effect"
        );
    }

    #[test]
    fn selection_illegal_argument_never_falls_back_or_claims_safe_retry() {
        let mut ops = FakeSelection {
            selected: false,
            writes: 0,
            error: kAXErrorIllegalArgument,
        };
        let attempt = select_with(&mut ops, 0);
        assert!(matches!(
            &attempt,
            crate::input::ax_actions::SelectAttempt::WriteSentUnconfirmed(
                _,
                error,
                cua_driver_core::mutation::WriteOutcome::StopUncertain(_)
            ) if *error == kAXErrorIllegalArgument
        ));
        let outcome = selection_attempt_outcome(
            attempt,
            (1, "AXCell", "label"),
            None,
            PriorInput::None,
            || panic!("must not confirm a failed setter"),
        )
        .unwrap();
        assert_eq!(ops.writes, 1);
        assert!(ops.selected);
        let (_, suspected_noop, evidence, via_pixel) = outcome.expect("must stop after setter");
        assert_eq!(
            ax_click_structured(via_pixel, false, evidence, suspected_noop),
            serde_json::json!({"path":"ax", "verified":false, "effect":"unverifiable"})
        );
        for (prior, expected) in [
            (
                PriorInput::None,
                cua_driver_contract::ErrorDisposition::NOT_DELIVERED,
            ),
            (
                PriorInput::MayHaveDelivered,
                cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP,
            ),
        ] {
            let attempt = crate::input::ax_actions::SelectAttempt::WriteSentUnconfirmed(
                "AXCell".into(),
                crate::ax::bindings::kAXErrorAPIDisabled,
                cua_driver_core::mutation::WriteOutcome::StopNotDelivered(
                    cua_driver_core::mutation::Reason::PermissionDenied,
                ),
            );
            let failure =
                selection_attempt_outcome(attempt, (1, "AXCell", "label"), None, prior, || false)
                    .expect_err("disabled setter must stop");
            let result = super::element_click_failure(&failure);
            assert_eq!(result.disposition, Some(expected));
            if prior == PriorInput::MayHaveDelivered {
                assert_ne!(
                    result
                        .structured_content
                        .as_ref()
                        .and_then(|v| v.get("dispatched")),
                    Some(&serde_json::json!(false))
                );
            }
        }
    }
}

#[cfg(test)]
mod selection_write_outcome_tests {
    use super::{ax_click_structured, selection_attempt_outcome, unconfirmed_selection_write};
    use crate::ax::bindings::{kAXErrorIllegalArgument, AXError};
    use crate::input::ax_actions::{select_with, SelectionOps};
    use cua_driver_core::mutation::PriorInput;

    #[test]
    fn a_sent_unconfirmed_write_has_existing_unverifiable_fields() {
        let (_, suspected_noop, evidence, via_pixel) =
            unconfirmed_selection_write("AXCell", (1, "AXStaticText", "label"));
        let fields = ax_click_structured(via_pixel, false, evidence, suspected_noop);
        assert_eq!(
            fields,
            serde_json::json!({"path": "ax", "verified": false, "effect": "unverifiable"})
        );
    }

    #[test]
    fn illegal_argument_after_change_has_no_fallback_and_keeps_result_fields() {
        struct Fake {
            selected: [bool; 3],
            writes: Vec<usize>,
        }
        impl SelectionOps for Fake {
            type Element = usize;
            fn role(&mut self, n: &usize) -> Option<String> {
                Some(
                    match *n {
                        0 => "AXStaticText",
                        1 => "AXCell",
                        _ => "AXRow",
                    }
                    .into(),
                )
            }
            fn parent(&mut self, n: &usize) -> Option<usize> {
                (*n < 2).then_some(*n + 1)
            }
            fn selected(&mut self, n: &usize) -> Option<bool> {
                Some(self.selected[*n])
            }
            fn select(&mut self, n: &usize) -> Result<(), AXError> {
                self.writes.push(*n);
                self.selected[*n] = true;
                Err(kAXErrorIllegalArgument)
            }
            fn center(&mut self, _: &usize) -> Option<(f64, f64)> {
                None
            }
        }
        for error in [None, Some(kAXErrorIllegalArgument)] {
            let mut ops = Fake {
                selected: [false; 3],
                writes: vec![],
            };
            let attempt = select_with(&mut ops, 0);
            let mut pixels = 0;
            let outcome = selection_attempt_outcome(
                attempt,
                (1, "AXCell", "label"),
                error,
                PriorInput::None,
                || panic!("no readback after error"),
            )
            .unwrap();
            if outcome.is_none() {
                pixels += 1;
            }
            assert_eq!(pixels, 0);
            assert_eq!(ops.writes, [1]);
            assert!(ops.selected[1]);
            let (_, suspected_noop, evidence, via_pixel) = outcome.unwrap();
            assert_eq!(
                ax_click_structured(via_pixel, false, evidence, suspected_noop),
                serde_json::json!({"path": "ax", "verified": false, "effect": "unverifiable"})
            );
        }
    }
}

/// The outcome of a coordinate selection click that was delivered but whose
/// AXSelected read-back did not settle. The click reached the app and may
/// have selected or acted, so this is an unconfirmed click, not a failure.
fn unconfirmed_selection_click(
    selected_role: &str,
    element: (usize, &str, &str),
    modified: bool,
    readback: &str,
) -> AxClickOutcome {
    let (idx, role, title) = element;
    let expected = if modified {
        "a stable AXSelected change that kept the prior selection"
    } else {
        "a stable AXSelected change"
    };
    (
        format!(
            "⚠️ Sent a coordinate click to the nearest {selected_role} for [{idx}] {role} \
             \"{title}\", but did not read back {expected} ({readback}). It may have selected \
             or acted: read the window before repeating it."
        ),
        false,
        None,
        true,
    )
}

/// The result of an element click whose AX task returned `error`. A typed
/// refusal is raised before the click sends its action or any selection
/// write (an unsupported or ambiguous action, a background-only action, a
/// background target that reads AXEnabled=false) and reaches the caller as a
/// coded refusal with `dispatched: false`. Any other error stays a plain error
/// that claims nothing about delivery: some follow an AX write or a posted
/// pointer event (the selection fallback, a text input's focus), so the
/// caller reads the window before acting again. An AX action that was sent
/// and came back with an error does not arrive here: it is an unverifiable
/// click (`unresolved_perform_error`) unless a read-back confirms it.
fn element_click_failure(error: &anyhow::Error) -> ToolResult {
    if let Some(refusal) = crate::focus_arbiter::user_typing_tool_result(error) {
        return refusal;
    }
    if let Some(failure) = error.downcast_ref::<ClickWriteFailure>() {
        if failure.disposition == cua_driver_contract::ErrorDisposition::NOT_DELIVERED {
            return super::pre_dispatch_refusal(
                "action_unavailable",
                format!("AX action refused: {error}"),
            )
            .with_disposition(failure.disposition);
        }
        return ToolResult::error(format!("AX action failed: {error}"))
            .with_structured(serde_json::json!({"code":"ax_action_unverified", "effect":"unverifiable", "retryable":false}))
            .with_disposition(failure.disposition);
    }
    match crate::input::ax_actions::element_action_refusal_code(error) {
        Some(code) => super::pre_dispatch_refusal(code, format!("AX action refused: {error}")),
        None => ToolResult::error(format!("AX action failed: {error}")),
    }
}

/// The outcome of an AX action whose perform call returned `err` after it
/// was sent, when no read-back resolved what happened. It follows the core
/// write-outcome rule for a Perform (#277, #279): an error that rule calls
/// not delivered (accessibility disabled) stays a plain failure, never a
/// refusal, because the click's selection fallback may have written
/// AXSelected before or after the action, so the caller reads the window
/// first. Every other error, IllegalArgument and InvalidUIElement included
/// (a press can tear its element down before the reply), is an unconfirmed
/// action (`effect: "unverifiable"`, not an error result), so the caller
/// reads the window before repeating it instead of sending a second click
/// (cua-driver#21).
/// Check whether `element`'s owning `AXWindow` (strictly matching `window_id`)
/// currently reports `AXMinimized == true`.
unsafe fn ax_owning_window_minimized(element: AXUIElementRef, window_id: u32) -> Option<bool> {
    let win = copy_element_attr(element, "AXWindow")?;
    let matches = crate::ax::bindings::ax_get_window_id(win) == Some(window_id);
    let minimized = matches
        .then(|| crate::ax::bindings::copy_bool_attr(win, "AXMinimized"))
        .flatten();
    CFRelease(win as _);
    minimized
}

/// Pure decision for whether a traffic-light `AXMinimizeButton` semantic
/// fallback succeeded: requires the owning window ID to match `expected_wid`
/// and `AXMinimized` to read back `true` after writing.
fn minimize_owning_window_with(
    actual_wid: Option<u32>,
    expected_wid: u32,
    mut set_minimized: impl FnMut() -> bool,
    mut read_minimized: impl FnMut() -> Option<bool>,
) -> bool {
    if actual_wid != Some(expected_wid) {
        return false;
    }
    if read_minimized() == Some(true) {
        return true;
    }
    let _ = set_minimized();
    read_minimized() == Some(true)
}

/// Set `AXMinimized = true` on `element`'s exact owning `AXWindow` (strictly
/// verified against `window_id`) and confirm via readback.
unsafe fn try_minimize_owning_ax_window(element: AXUIElementRef, window_id: u32) -> bool {
    let Some(win) = copy_element_attr(element, "AXWindow") else {
        return false;
    };
    let actual_wid = crate::ax::bindings::ax_get_window_id(win);
    let confirmed = minimize_owning_window_with(
        actual_wid,
        window_id,
        || {
            crate::ax::bindings::set_bool_attr_true(win, "AXMinimized")
                == crate::ax::bindings::kAXErrorSuccess
        },
        || crate::ax::bindings::copy_bool_attr(win, "AXMinimized"),
    );
    CFRelease(win as _);
    confirmed
}

/// Pure decision helper: whether an AX error returned by pressing
/// `AXCloseButton` is resolved because the target window actually closed.
#[cfg(test)]
fn close_button_error_resolved_by_close(
    window_open_before: bool,
    is_close_button: bool,
    window_now_closed: impl FnOnce() -> bool,
) -> bool {
    is_close_button && press_closed_its_window(window_open_before, window_now_closed)
}

fn unresolved_perform_error(
    ax_action: &str,
    err: crate::ax::bindings::AXError,
    element: (usize, &str, &str),
) -> anyhow::Result<AxClickOutcome> {
    if matches!(
        perform_outcome(err),
        cua_driver_core::mutation::WriteOutcome::StopNotDelivered(_)
    ) {
        anyhow::bail!("AXUIElementPerformAction({ax_action}) returned {err}");
    }
    let (idx, role, title) = element;
    Ok((
        format!(
            "⚠️ Sent {ax_action} to [{idx}] {role} \"{title}\", but the app returned AX error \
             {err}, which does not mean the action failed: it may have acted. Read the window \
             before repeating it."
        ),
        false,
        None,
        false,
    ))
}

/// Returns `(summary_text, suspected_noop, selection_verified,
/// selection_via_pixel)`.
///
/// `suspected_noop` is true when the element did not advertise the action we
/// dispatched — AXUIElementPerformAction returns success regardless, so this is
/// the driver's only signal that the press likely did nothing. The caller turns
/// it into `effect: "suspected_noop"` + an escalation hint so the agent crosses
/// to the vision/pixel path instead of trusting a hollow success.
///
/// `element` is the cached AX element pointer and its snapshot index; `window`
/// is the target (pid, window_id).
///
/// `unadvertised` in the outcome is set when the element did not advertise
/// the action we dispatched: AXUIElementPerformAction returns success
/// regardless. A background press on web content also carries a read of its
/// browser window, so the caller can tell whether the page reacted.
/// Whether a background AXPress needs its window to be the app's key window.
///
/// A toolbar or format-bar control in a native app sends its action to the
/// first responder through the key window (TextEdit's Bold checkbox applies
/// the trait to the text view that way). With the app behind the user's
/// window nothing is key, so the press flips the control but the document
/// does not change. Browsers and Electron shells run page content in their own
/// process and take no part in this.
fn press_needs_key_window(action: &str, front_pid: Option<i32>, pid: i32, native: bool) -> bool {
    action == "AXPress" && native && front_pid != Some(pid)
}

/// Make the target window AppKit-key without raising it, activating the app
/// or taking key status from the user's window (the focus record only, as the
/// background pixel click does), then let AppKit settle.
///
/// A press right after another one on the same window reuses that priming
/// (see [`KeyPrime`]): only an app activation (the person switching apps,
/// in either direction), a focus record or focused-window write the driver
/// sent anywhere since, or a change of the target app's focused window can
/// take key status away from it. All three are read again before each press;
/// the focused window must be the app's own `AXFocusedWindow`, never a
/// window-order guess.
fn prime_key_window_for_background_press(pid: i32, window_id: u32, action: &str) {
    // `native` (a browser or Electron lookup) is read last: a reused
    // priming was only ever recorded for a native app.
    if !press_needs_key_window(action, apps::frontmost_pid(), pid, true) {
        return;
    }
    let now = KeyPrime {
        pid,
        window_id,
        activations: crate::focus_steal::activation_count(),
        focus_generation: crate::input::skylight::focus_generation(),
        at: std::time::Instant::now(),
    };
    let mut last = LAST_KEY_PRIME.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|last| last.still_holds(&now))
        && crate::input::skylight::primed_key_still_held(pid, window_id)
        && crate::ax::bindings::focused_window_id_of_pid(pid) == Some(window_id)
    {
        return;
    }
    *last = None;
    let native = !super::type_text::is_browser_pid(pid)
        && !crate::browser::electron_js::ElectronJs::is_electron(pid);
    if !native {
        return;
    }
    if crate::input::skylight::activate_without_raise_with(pid, window_id, false) {
        crate::input::skylight::note_primed_key(pid, window_id);
        std::thread::sleep(KEY_PRIME_SETTLE);
        // Recorded after this priming's own focus record. An activation or
        // another focus change during the settle may already have undone it.
        let primed = KeyPrime {
            focus_generation: crate::input::skylight::focus_generation(),
            ..now
        };
        *last = (crate::focus_steal::activation_count() == now.activations).then_some(primed);
    }
}

/// How long AppKit gets to take the focus record before the press.
const KEY_PRIME_SETTLE: std::time::Duration = std::time::Duration::from_millis(80);

/// How long a key-window priming is reused for later presses on its window.
const KEY_PRIME_REUSE: std::time::Duration = std::time::Duration::from_secs(10);

static LAST_KEY_PRIME: std::sync::Mutex<Option<KeyPrime>> = std::sync::Mutex::new(None);

/// The last window made key for a background press, and the app-activation
/// count when it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct KeyPrime {
    pid: i32,
    window_id: u32,
    activations: u64,
    /// `skylight::focus_generation` after the priming's own record.
    focus_generation: u64,
    at: std::time::Instant,
}

impl KeyPrime {
    /// Whether this priming still covers a press described by `now`: same
    /// window, no app activated since, and recent.
    fn still_holds(&self, now: &KeyPrime) -> bool {
        self.pid == now.pid
            && self.window_id == now.window_id
            && self.activations == now.activations
            && self.focus_generation == now.focus_generation
            && now.at.saturating_duration_since(self.at) < KEY_PRIME_REUSE
    }
}

/// Focus is the click's evidence only when the field read unfocused before
/// it (an unreadable baseline proves nothing) and no physical input arrived
/// meanwhile.
fn text_focus_evidence(focused_before: Option<bool>, input_quiet: bool) -> Option<ClickEvidence> {
    (focused_before == Some(false) && input_quiet).then_some(ClickEvidence::Focused)
}

/// Whether an AX press on a text input must wait for the page to move DOM
/// focus (watched for up to [`CLICK_OBSERVATION`], returning as soon as it
/// reads focused). Only text inputs inside web content (an `AXWebArea`
/// ancestor) have a DOM focus to settle; waiting on a native field only
/// delays the result. `ancestor_roles` is read only for a text input pressed
/// with `AXPress`.
fn needs_web_focus_settle(
    ax_action: &str,
    role: &str,
    ancestor_roles: impl FnOnce() -> Vec<String>,
) -> bool {
    ax_action == "AXPress"
        && matches!(role, "AXTextField" | "AXTextArea")
        && ancestor_roles().iter().any(|role| role == "AXWebArea")
}

/// Roles of `element`'s ancestors, nearest first, up to the window. Bounded so
/// a cyclic or very deep tree cannot stall the click.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef`.
unsafe fn ancestor_roles(element: AXUIElementRef) -> Vec<String> {
    const MAX_DEPTH: usize = 40;
    let mut roles = Vec::new();
    let mut current = copy_element_attr(element, "AXParent");
    while let Some(parent) = current {
        if roles.len() >= MAX_DEPTH {
            CFRelease(parent as CFTypeRef);
            break;
        }
        let role = copy_string_attr(parent, "AXRole").unwrap_or_default();
        let next = copy_element_attr(parent, "AXParent");
        CFRelease(parent as CFTypeRef);
        let is_window = role == "AXWindow";
        roles.push(role);
        if is_window {
            if let Some(next) = next {
                CFRelease(next as CFTypeRef);
            }
            break;
        }
        current = next;
    }
    roles
}

/// Resolve the exact advertised action without dispatching it. The caller
/// retains this name for the actionability sample and worker; enabled-state
/// validation remains immediately before the action in the worker.
pub(super) fn resolve_click_action<T: Copy>(
    target: T,
    requested: &str,
    foreground: bool,
    read_actions: impl FnOnce(T) -> Vec<String>,
    check_enabled: impl FnOnce(T, &str, bool) -> anyhow::Result<()>,
) -> anyhow::Result<(Vec<String>, String)> {
    let advertised = read_actions(target);
    let action =
        crate::input::ax_actions::resolve_element_action(requested, &advertised, foreground)?
            .to_owned();
    check_enabled(target, &action, foreground)?;
    Ok((advertised, action))
}

fn revalidate_click_action(
    requested: &str,
    advertised: &[String],
    foreground: bool,
    previous: &str,
) -> anyhow::Result<()> {
    let current =
        crate::input::ax_actions::resolve_element_action(requested, advertised, foreground)?;
    anyhow::ensure!(current == previous, "target action changed before dispatch");
    Ok(())
}

#[cfg(test)]
mod u31_click_action_seam_tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn escaped_fronting_action_is_refused_at_admission_and_recheck() {
        let raw = "Name:Focus\tWindow\nTarget:0x0\nSelector:(null)";
        let advertised = vec![raw.to_owned()];
        let sends = std::cell::Cell::new(0);
        let admitted = resolve_click_action(
            73_u32,
            "Focus\\tWindow",
            false,
            |_| advertised.clone(),
            |_, _, _| {
                sends.set(sends.get() + 1);
                Ok(())
            },
        );
        assert!(admitted.is_err());
        assert!(revalidate_click_action("Focus\\tWindow", &advertised, false, raw).is_err());
        assert_eq!(sends.get(), 0);
    }

    #[test]
    fn changed_custom_action_is_refused_before_dispatch() {
        let old = "Name:Move Down\nTarget:0x0\nSelector:(null)";
        let new = "Name:Move Up\nTarget:0x0\nSelector:(null)";
        let sends = std::cell::Cell::new(0);
        let result = revalidate_click_action("Move Down", &[new.to_owned()], false, old);
        if result.is_ok() {
            sends.set(sends.get() + 1);
        }
        assert!(result.is_err());
        assert_eq!(sends.get(), 0);
        assert!(revalidate_click_action("Move Down", &[old.to_owned()], false, old).is_ok());
    }

    #[test]
    fn resolves_exact_action_on_the_same_target_before_enabled_check() {
        for (requested, actual) in [
            ("press", "AXPress"),
            ("open", "AXOpen"),
            ("AXCustomThing", "AXCustomThing"),
        ] {
            let calls = RefCell::new(Vec::new());
            let (advertised, action) = resolve_click_action(
                73_u32,
                requested,
                false,
                |target| {
                    calls.borrow_mut().push(("actions", target));
                    vec![actual.to_owned()]
                },
                |target, action, foreground| {
                    assert_eq!(action, actual);
                    assert!(!foreground);
                    calls.borrow_mut().push(("enabled", target));
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(advertised, [actual]);
            assert_eq!(action, actual);
            assert_eq!(*calls.borrow(), [("actions", 73), ("enabled", 73)]);
        }
    }

    #[test]
    fn resolution_and_enabled_failures_stop_before_later_steps() {
        let checked = std::cell::Cell::new(false);
        let result = resolve_click_action(
            73_u32,
            "unadvertised custom action",
            false,
            |_| Vec::new(),
            |_, _, _| {
                checked.set(true);
                Ok(())
            },
        );
        assert!(result.is_err());
        assert!(!checked.get());
        let result = resolve_click_action(
            73_u32,
            "press",
            false,
            |_| vec!["AXPress".into()],
            |target, action, _| {
                assert_eq!((target, action), (73, "AXPress"));
                Err(anyhow::anyhow!("disabled"))
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "disabled");
    }
}

#[allow(clippy::too_many_arguments)]
fn perform_ax_click(
    element: (usize, usize),
    window: (i32, u32),
    action_str: &str,
    ax_action: &str,
    cursor_key: &str,
    selection_pixel: Option<SelectionPixelTarget>,
    web_pixel: Option<SelectionPixelTarget>,
    modifiers: &[String],
    foreground: bool,
    read_back: bool,
    watch_page: bool,
    wait_for_menu: bool,
    mut prior: cua_driver_core::mutation::PriorInput,
    prompt: PromptInput,
) -> anyhow::Result<AxClickStep> {
    let (element_ptr, idx) = element;
    let (pid, window_id) = window;
    let element = element_ptr as AXUIElementRef;
    let reads = ClickReads::for_click(read_back);

    // Read live capabilities before dispatch: custom actions and
    // AXIncrement/AXDecrement are valid only on elements that expose them.
    let preflight = latency::span(latency::Stage::Preflight);
    // A live enabled-state check follows action resolution, as before. The
    // resolved spelling belongs to this target's advertised actions.
    let advertised = unsafe { copy_action_names(element) };
    revalidate_click_action(action_str, &advertised, foreground, ax_action)?;
    crate::input::ax_actions::ensure_ax_action_enabled(element_ptr, ax_action, foreground)?;

    // Capture advertised actions BEFORE dispatching so we can detect silent no-ops
    // (AX returns success even when the element doesn't advertise the action).
    let role = unsafe { copy_string_attr(element, "AXRole") }.unwrap_or_default();
    let subrole = (role == "AXButton")
        .then(|| unsafe { copy_string_attr(element, "AXSubrole") })
        .flatten();
    let is_close_button = subrole.as_deref() == Some("AXCloseButton");
    let is_minimize_button = subrole.as_deref() == Some("AXMinimizeButton");
    // The name shown in the result: an untitled control (KakaoTalk's tabs)
    // is named by its description, help or identifier instead of "".
    let title = ["AXTitle", "AXDescription", "AXHelp", "AXIdentifier"]
        .iter()
        .find_map(|attr| {
            unsafe { copy_string_attr(element, attr) }.filter(|text| !text.trim().is_empty())
        })
        .unwrap_or_default();

    // A click on an AppKit collection item is frequently represented by a
    // label child or row that does not advertise AXPress. Prefer a bounded,
    // read-back-verified AXSelected write over dispatching a known hollow press
    // or forcing the caller onto a less stable pixel coordinate.
    if ax_action == "AXPress" && !advertised.iter().any(|action| action == ax_action) {
        // The input clock starts before the selection baseline (the selected
        // peers included) is read.
        let selection_idle_before = super::physical_input_idle_ms();
        let selection_input_from = std::time::Instant::now();
        if let (Some(target), Some(selection)) = (
            selection_pixel,
            crate::input::ax_actions::capture_nearest_container_selection(element_ptr),
        ) {
            let selected_role = selection.role().to_owned();
            let idle_before = selection_idle_before;
            let input_from = selection_input_from;
            let Some((before, _)) = selection.observe() else {
                anyhow::bail!("selection target stopped exposing AXSelected before delivery");
            };
            unsafe { ensure_sheet_clear(element) }?;
            let selection_target =
                super::element_pointer::target_for(pid, window_id, idx, unsafe {
                    crate::ax::snapshot::RetainedElement::retain(selection.target_ptr())
                });
            let expected = super::element_pointer::ElementPoint {
                screen: (target.screen_x, target.screen_y),
                window_local: (target.window_x, target.window_y),
            };
            let mut check_selection = || -> anyhow::Result<()> {
                unsafe { ensure_sheet_clear(element) }?;
                super::element_pointer::checked_selection_point(
                    &*selection_target,
                    expected,
                    foreground,
                )?;
                Ok(())
            };
            check_selection().map_err(|_| ClickWriteFailure {
                message: if prior == cua_driver_core::mutation::PriorInput::None {
                    "Selection target or sheet state could not be proven; the selection click was not sent.".into()
                } else {
                    "Selection target or sheet state could not be proven; the selection click was not sent, but earlier input may have been delivered.".into()
                },
                disposition: if prior == cua_driver_core::mutation::PriorInput::None {
                    cua_driver_contract::ErrorDisposition::NOT_DELIVERED
                } else {
                    cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP
                },
            })?;
            let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            let click = if foreground && !modifier_refs.is_empty() {
                crate::input::mouse::click_at_xy_desktop_with_modifiers_preserving_cursor_checked(
                    prompt,
                    target.screen_x,
                    target.screen_y,
                    1,
                    "left",
                    &modifier_refs,
                    &mut check_selection,
                )
            } else {
                crate::input::mouse::click_at_xy_with_window_local_checked(
                    pid,
                    (target.screen_x, target.screen_y),
                    (target.window_x, target.window_y),
                    window_id,
                    1,
                    &modifier_refs,
                    crate::input::mouse::WindowClickDelivery::from_foreground(foreground),
                    &mut check_selection,
                )
            };
            if let Err(error) = click {
                if error
                    .downcast_ref::<crate::input::mouse::TargetCheckFailed>()
                    .is_some()
                {
                    return Err(ClickWriteFailure {
                        message: "Selection target or sheet state changed; the selection click was not sent, but preparation may have sent input.".into(),
                        disposition: cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP,
                    }.into());
                }
                return Err(error);
            }
            if !reads.selection {
                return Ok(AxClickStep::Done(unconfirmed_selection_click(
                    &selected_role,
                    (idx, &role, &title),
                    !modifiers.is_empty(),
                    "no read-back was requested",
                )));
            }
            // Poll the selection from delivery and return on the sample that
            // shows the expected state, held on an immediate second read; a
            // modified selection additionally preserves every peer that was
            // selected before delivery.
            let modified = !modifiers.is_empty();
            let last_observation = std::cell::Cell::new(None);
            let found = watch_for_change(
                selection_fallback_scope(before, modified),
                std::time::Instant::now(),
                &crate::ax::scroll_area::SystemClock,
                || {
                    let (after, peers_preserved) = selection.observe()?;
                    last_observation.set(Some((after, peers_preserved)));
                    selection_readback_confirms(before, after, modified, peers_preserved).then_some(
                        if after {
                            ClickEvidence::Selected
                        } else {
                            ClickEvidence::Deselected
                        },
                    )
                },
            );
            // A person's click on the same row would read the same: no
            // physical input around the post.
            if let Some(evidence) = found.filter(|_| {
                input_quiet(
                    idle_before,
                    super::physical_input_idle_ms(),
                    elapsed_ms(input_from),
                )
            }) {
                return Ok(AxClickStep::Done((
                    format!(
                        "✅ Selected nearest {selected_role} for [{idx}] {role} \
                         \"{title}\"; AX selection write was unavailable, so a \
                         coordinate click was delivered and confirmed by AXSelected \
                         read-back."
                    ),
                    false,
                    Some(evidence),
                    true,
                )));
            }
            let last_observation = last_observation.get();
            return Ok(AxClickStep::Done(unconfirmed_selection_click(
                &selected_role,
                (idx, &role, &title),
                !modifiers.is_empty(),
                &format!("before_selected={before}, last_readback={last_observation:?}"),
            )));
        }

        // An overlay can cover the centre without changing the element's AX
        // identity, before the click or once the cursor primer hovers it. The
        // element under the point is pinned here and must still be there right
        // before mouse-down; on a miss no button event reaches it and the AX
        // press below runs instead.
        if let Some((target, aimed)) = web_pixel
            .and_then(|target| unsafe { aimed_hit(pid, &target, element) }.map(|hit| (target, hit)))
        {
            let still_aimed = || unsafe {
                let now = element_at_screen_position(pid, target.screen_x, target.screen_y);
                let same = hit_unchanged(&aimed, now, |a, b| {
                    CFEqual(*a as CFTypeRef, *b as CFTypeRef) != 0
                });
                if let Some(now) = now {
                    CFRelease(now as CFTypeRef);
                }
                same
            };
            let clicked = crate::input::mouse::click_at_xy_with_window_local_if(
                pid,
                target.screen_x,
                target.screen_y,
                target.window_x,
                target.window_y,
                window_id,
                crate::input::mouse::WindowClickDelivery::from_foreground(foreground),
                &still_aimed,
            );
            unsafe { CFRelease(aimed as CFTypeRef) };
            if clicked? {
                return Ok(AxClickStep::Done((
                    format!(
                        "✅ Posted a click at the center of [{idx}] {role} \"{title}\": this web \
                         content does not advertise AXPress, so the press would be a no-op \
                         (not driver-verified). Check a fresh screenshot; if the page did not \
                         react, click by pixel (x,y) off that screenshot."
                    ),
                    false,
                    None,
                    true,
                )));
            }
        }
    }

    let toggle = is_toggle_press(ax_action, &role, &advertised);
    drop(preflight);
    let text_input_press = action_str == "press"
        && ax_action == "AXPress"
        && modifiers.is_empty()
        && text_input_click_role(&role)
        && !unsafe { super::set_value::file_name_cell(element) }
        && crate::input::ax_actions::nearest_container_selection_state(element_ptr).is_none();
    let text_in_web_area = text_input_press
        && super::type_text::target_requires_pointer_focus(
            pid,
            Some((element_ptr, Some(idx))),
            Some(window_id),
        );
    // Native text focus must have passed through the caller's Focus stage.
    if text_input_press && !text_in_web_area {
        return Err(ClickWriteFailure {
            message: "native text focus changed after route preparation; AXFocused was not sent"
                .into(),
            disposition: if prior == cua_driver_core::mutation::PriorInput::None {
                cua_driver_contract::ErrorDisposition::NOT_DELIVERED
            } else {
                cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP
            },
        }
        .into());
    }
    if !foreground {
        let before = crate::input::skylight::focus_generation();
        latency::section(latency::Stage::KeyPrime, || {
            prime_key_window_for_background_press(pid, window_id, ax_action)
        });
        if crate::input::skylight::focus_generation() != before {
            prior = cua_driver_core::mutation::PriorInput::MayHaveDelivered;
        }
    }
    if text_input_press {
        let in_web_area = text_in_web_area;
        let focus_idle_before = super::physical_input_idle_ms();
        let focus_input_from = std::time::Instant::now();
        // Only evidence reads it; a click that was not asked to read back
        // skips the read.
        let focused_before = reads
            .selection
            .then(|| unsafe { copy_bool_attr(element, "AXFocused") })
            .flatten();
        let focus_step = || -> anyhow::Result<bool> {
            super::type_text::click_element_center_for_focus_checked(
                pid,
                window_id,
                element_ptr,
                foreground,
            )?;
            // Focus can land shortly after delivery (a web field's DOM
            // focus): poll it from delivery and stop on the sample that
            // shows it.
            let holds = || {
                (unsafe { copy_bool_attr(element, "AXFocused") } == Some(true))
                    && super::type_text::element_in_requested_window(pid, window_id, element_ptr)
                    && crate::input::ax_actions::is_element_focused(pid, element_ptr)
                    && super::type_text::focused_window_matches_element(pid, window_id, element_ptr)
            };
            Ok(watch_for_change(
                ObservationScope::Watch,
                std::time::Instant::now(),
                &crate::ax::scroll_area::SystemClock,
                || holds().then_some(ClickEvidence::Focused),
            )
            .is_some())
        };
        // The original error stays downcastable (refusal codes).
        let focused = focus_step()?;
        if !focused {
            if in_web_area {
                return Ok(AxClickStep::Done((
                    format!(
                        "⚠️ Sent a window-local pointer focus to [{idx}] {role} \"{title}\", but focus could not be confirmed."
                    ),
                    false,
                    None,
                    true,
                )));
            }
            return Err(ClickWriteFailure {
                message: format!("text input [{idx}] did not become the application's focused element; AXPress was not sent."),
                disposition: cua_driver_contract::ErrorDisposition::DELIVERED,
            }.into());
        }
        let evidence = text_focus_evidence(
            focused_before,
            input_quiet(
                focus_idle_before,
                super::physical_input_idle_ms(),
                elapsed_ms(focus_input_from),
            ),
        );
        let summary = if evidence.is_some() {
            format!("✅ Focused [{idx}] {role} \"{title}\" with AXFocused=true; focus read-back confirmed.")
        } else {
            format!(
                "✅ [{idx}] {role} \"{title}\" holds focus (AXFocused=true), but it was focused \
                 before the click or input arrived meanwhile, so nothing confirms the click."
            )
        };
        return Ok(AxClickStep::Done((summary, false, evidence, in_web_area)));
    }
    // What the action may change (a selection, a toggle, the window title of
    // a navigation such as Finder's sidebar, a sheet or window it opens),
    // read right before dispatch so nothing earlier (a navigation still
    // finishing during the priming) counts. A row whose press is refused is
    // selected by the fallback below; its own snapshot ties that write.
    let mut probe = unsafe { ClickProbe::capture(Some(element), toggle, reads) };
    if reads.sheet {
        // Reading the ancestors up to a sheet and watching its window for up
        // to 600 ms exist only to turn a pressed sheet button into a
        // confirmed click: they run when the caller asks for the read-back.
        probe = unsafe { probe.watching_sheet_for_press(element, ax_action) };
    }
    let fallback_selection = ax_action == "AXPress" && modifiers.is_empty();
    let page = (watch_page && !foreground && ax_action == "AXPress")
        .then(|| unsafe { crate::ax::web_effect::PageProbe::before_press(pid, element) })
        .flatten();
    // A control that already shows a menu gives the wait nothing to see.
    let menu_wait = wait_for_menu && opens_menu(ax_action, &role) && {
        let deadline = std::time::Instant::now() + MENU_OPEN_TIMEOUT;
        unsafe { !menu_beside(element, deadline) }
    };
    // Making the window key, or the menu wait, can let the app open a sheet.
    unsafe { ensure_sheet_clear(element) }?;
    let current_actions = unsafe { copy_action_names(element) };
    revalidate_click_action(action_str, &current_actions, foreground, ax_action)?;
    let window_open_before_press =
        !window_closed(crate::windows::describe_window(window_id).as_ref());
    let pressed_at = std::time::Instant::now();
    let err = latency::section(latency::Stage::AxPerform, || unsafe {
        crate::ax::bindings::perform_action(element, ax_action)
    });
    probe.press_returned();
    let outcome = crate::ax::write_outcome::native_write_outcome(
        crate::ax::write_outcome::NativeWriteKind::Perform,
        true,
        &crate::ax::write_outcome::Settable::Unknown(crate::ax::bindings::kAXErrorFailure),
        err,
    );
    if err != crate::ax::bindings::kAXErrorSuccess {
        // A close button (or dialog button) that closes its own window
        // synchronously inside AppKit often returns `kAXErrorInvalidUIElement`,
        // `kAXErrorCannotComplete`, or `kAXErrorActionUnsupported` because the
        // window disappears before the AX reply completes. Check this BEFORE
        // failing on `StopNotDelivered` / `FallThrough` (KT-BUG-04).
        if ax_action == "AXPress"
            && is_close_button
            && press_closed_its_window(window_open_before_press, || {
                window_closes_within(
                    || !window_closed(crate::windows::describe_window(window_id).as_ref()),
                    SELECTION_READBACK_TIMEOUT,
                    SELECTION_READBACK_POLL,
                )
            })
        {
            return Ok(AxClickStep::Done((
                format!(
                    "✅ Performed {ax_action} on [{idx}] {role} \"{title}\"; its window {window_id} \
                     closed (app returned AX error {err} as the window tore down)."
                ),
                false,
                None,
                false,
            )));
        }
        // A background AXMinimizeButton whose AXPress fails (e.g. AppKit
        // refusing background traffic-light press) can safely set
        // `AXMinimized = true` on its exact owning `AXWindow` without
        // activating the app or sending a pixel click (KT-BUG-04 / P-D02).
        if ax_action == "AXPress"
            && is_minimize_button
            && unsafe { try_minimize_owning_ax_window(element, window_id) }
        {
            return Ok(AxClickStep::Done((
                format!(
                    "✅ Minimized window {window_id} via AXMinimized=true after [{idx}] {role} \
                     \"{title}\" returned AX error {err}; AXMinimized read-back confirmed."
                ),
                false,
                None,
                false,
            )));
        }
        // Checked before the row-selection fallback, which writes AXSelected
        // on an ancestor: a press that landed (a toggle, a navigation) needs
        // no other write. Same evidence and input rules as a success.
        if ax_action != "AXOpen" {
            if let cua_driver_core::mutation::WriteOutcome::StopUncertain(
                reason @ (cua_driver_core::mutation::Reason::AttributeUnsupported
                | cua_driver_core::mutation::Reason::NoValue),
            ) = outcome
            {
                // A press the app reported as failed never claims the sheet's
                // closing: only a delivered AXPress may.
                let (classified, evidence) = direct_perform_evidence(reason, || probe.observe());
                if classified == cua_driver_core::mutation::WriteOutcome::Delivered {
                    let evidence = evidence.expect("fresh tied effect");
                    let _chain = cua_driver_core::mutation::ChainResult::from_recorded(
                        vec![cua_driver_core::mutation::WriteOutcome::Delivered],
                        prior,
                    )
                    .expect("one write");
                    return Ok(AxClickStep::Done((
                        format!(
                            "✅ Performed {ax_action} on [{idx}] {role} \"{title}\"; {}, although \
                         the app returned AX error {err}.",
                            evidence.detail()
                        ),
                        false,
                        Some(evidence),
                        false,
                    )));
                }
            }
        }
        let chain = cua_driver_core::mutation::ChainResult::from_recorded(vec![outcome], prior)
            .expect("one write");
        if matches!(
            outcome,
            cua_driver_core::mutation::WriteOutcome::StopNotDelivered(_)
        ) {
            return Err(perform_error_failure(ax_action, err, &chain).into());
        }
        // Only the classified fall-through may hand control to the caller.
        if fallback_selection && post_press_should_select(err) {
            return Ok(AxClickStep::NeedSelection(ClickHistory {
                prior,
                press: Some(chain),
                press_error: Some(err),
                idx,
                role,
                title,
                read_back,
            }));
        }
        if matches!(
            outcome,
            cua_driver_core::mutation::WriteOutcome::FallThrough(_)
        ) {
            return Err(ClickWriteFailure {
                message: format!("AXUIElementPerformAction({ax_action}) returned {err}; no fallback was available"),
                disposition: chain.error_disposition(cua_driver_core::mutation::Postcondition::Indeterminate, false).expect("unconfirmed write"),
            }.into());
        }
        // A button that closes its own window (a dialog's OK, an open panel's
        // Open) can return an error because the window is gone before the app
        // answers. The press ran; reporting it as failed invites a retry.
        if press_closed_its_window(window_open_before_press, || {
            window_closes_within(
                || !window_closed(crate::windows::describe_window(window_id).as_ref()),
                SELECTION_READBACK_TIMEOUT,
                SELECTION_READBACK_POLL,
            )
        }) {
            return Ok(AxClickStep::Done((
                format!(
                    "Performed {ax_action} on [{idx}] {role} \"{title}\"; its window {window_id} \
                     closed, although the app returned AX error {err}. Read the app's windows \
                     before acting again."
                ),
                false,
                None,
                false,
            )));
        }
        return unresolved_perform_error(ax_action, err, (idx, &role, &title))
            .map(AxClickStep::Done);
    }

    let _chain = cua_driver_core::mutation::ChainResult::from_recorded(vec![outcome], prior)
        .expect("one write");
    // Background traffic-light buttons (`AXCloseButton` / `AXMinimizeButton`)
    // on AppKit secondary windows/NSPanels (e.g. KakaoTalk Settings) can return
    // `kAXErrorSuccess` from `AXPress` without acting until the exact window
    // holds key focus or `AXMinimized = true` is written directly.
    if ax_action == "AXPress" && is_minimize_button {
        let already_minimized = unsafe { ax_owning_window_minimized(element, window_id) };
        if already_minimized != Some(true)
            && unsafe { try_minimize_owning_ax_window(element, window_id) }
        {
            return Ok(AxClickStep::Done((
                format!(
                    "✅ Performed {ax_action} on [{idx}] {role} \"{title}\" and confirmed \
                     AXMinimized=true on window {window_id}."
                ),
                false,
                None,
                false,
            )));
        }
    }
    if ax_action == "AXPress" && !foreground && is_close_button && window_open_before_press {
        let closed_first_try = window_closes_within(
            || !window_closed(crate::windows::describe_window(window_id).as_ref()),
            std::time::Duration::from_millis(150),
            SELECTION_READBACK_POLL,
        );
        if !closed_first_try
            && unsafe { crate::ax::bindings::copy_bool_attr(element, "AXEnabled") } != Some(false)
        {
            if let Ok(scope) = crate::input::skylight::enter_exact_window_key_checked(
                pid as libc::pid_t,
                window_id,
            ) {
                let _ = unsafe { crate::ax::bindings::perform_action(element, ax_action) };
                let closed_retry = window_closes_within(
                    || !window_closed(crate::windows::describe_window(window_id).as_ref()),
                    SELECTION_READBACK_TIMEOUT,
                    SELECTION_READBACK_POLL,
                );
                let _ = scope.finish();
                if closed_retry {
                    return Ok(AxClickStep::Done((
                        format!(
                            "✅ Performed {ax_action} on [{idx}] {role} \"{title}\" with exact \
                             window key scope; verified window {window_id} closed."
                        ),
                        false,
                        None,
                        false,
                    )));
                }
            }
        }
    }
    let mut summary = format!("✅ Performed {ax_action} on [{idx}] {role} \"{title}\".");
    let evidence = probe.observe();
    if let Some(evidence) = evidence {
        summary.push_str(&format!(" Read back: {}.", evidence.detail()));
    }

    // The app publishes the menu after the press returns; wait so a snapshot
    // taken right after this call finds its items.
    let menu_opened = menu_wait.then(|| {
        menu_appeared(
            |deadline| unsafe { menu_beside(element, deadline) },
            MENU_OPEN_TIMEOUT,
            SELECTION_READBACK_POLL,
        )
    });
    match menu_opened {
        Some(true) => summary.push_str(" A menu appeared near the control in the accessibility tree; take a fresh snapshot before choosing an item."),
        Some(false) => summary.push_str(&format!(
            "\n⚠️ No open menu appeared in the accessibility tree within {} ms; take a fresh \
             snapshot before choosing an item.",
            MENU_OPEN_TIMEOUT.as_millis()
        )),
        None => {}
    }

    // AXPopUpButton: list available options, redirect to set_value.
    if role == "AXPopUpButton" {
        let children = unsafe { copy_children(element) };
        if !children.is_empty() {
            let options: Vec<String> = children
                .iter()
                .filter_map(|&child| {
                    popup_option_with(&mut crate::ax::label_reader::NativeLabelReader, child)
                })
                .collect();
            for &child in &children {
                unsafe {
                    CFRelease(child as _);
                }
            }

            if !options.is_empty() {
                let opt_list = options.join(", ");
                summary.push_str(
                    "\n\nThis is a popup/select button; its menu is open. Choose an item \
                     by clicking its AXMenuItem from a fresh get_window_state, or select \
                     in one call with:\n  set_value(pid, element_token, value)\n\
                     Available options: [",
                );
                summary.push_str(&opt_list);
                summary.push(']');
            }
        }
    }

    // Advertised-action warning: non-fatal but surfaces likely no-ops. Also the
    // machine-readable `suspected_noop` signal returned to the caller.
    let unadvertised = !advertised.contains(&ax_action.to_string());
    if unadvertised {
        let adv_list = if advertised.is_empty() {
            "none".into()
        } else {
            advertised.join(", ")
        };
        summary.push_str(&format!(
            "\n⚠️ Element does not advertise {ax_action} (actions: {adv_list}). \
             Action may have been a no-op."
        ));
    }

    // A text input in web content takes DOM focus after the press: poll its
    // AXFocused and return as soon as it reads focused (no fixed settle). A
    // native text field has no DOM focus to wait for.
    if needs_web_focus_settle(ax_action, &role, || unsafe { ancestor_roles(element) }) {
        watch_for_change(
            ObservationScope::Watch,
            std::time::Instant::now(),
            &crate::ax::scroll_area::SystemClock,
            || {
                (unsafe { copy_bool_attr(element, "AXFocused") } == Some(true))
                    .then_some(ClickEvidence::Focused)
            },
        );
    }

    // Move the cursor to the element center so the glide animation plays.
    if let Some(rect) = unsafe { element_screen_rect(element) } {
        // Drive THIS session's cursor (threaded in via `cursor_key`), matching
        // the keyed glide already played in the invoke body above. The keyed
        // glide already played on the session's cursor in the invoke body.
        // Animate cursor to element center.
        let cx = rect[0] + rect[2] / 2.0;
        let cy = rect[1] + rect[3] / 2.0;
        crate::cursor::overlay::send_command(
            cursor_key.to_owned(),
            cursor_overlay::OverlayCommand::ClickPulse { x: cx, y: cy },
        );
    }
    let _ = pid;
    let _ = window_id; // used by caller context

    let unchanged = evidence.is_none()
        && !unadvertised
        && page.is_some_and(|page| {
            page.settle(pressed_at) == crate::ax::web_effect::PageChange::Unchanged
        });
    let outcome = (summary, unadvertised, evidence, false);
    Ok(if unchanged {
        AxClickStep::WebUnchanged(outcome)
    } else {
        AxClickStep::Done(outcome)
    })
}

fn background_pixel_ax_eligible(
    foreground: bool,
    button: &str,
    count: usize,
    no_modifiers: bool,
    action: &str,
) -> bool {
    // Focus is a distinct request; a pixel press uses the window-addressed
    // event route so its requested click count reaches the target.
    !foreground && button == "left" && count == 1 && no_modifiers && action == "focus"
}

fn background_hit_uses_ax(focus_only: bool) -> bool {
    focus_only
}

fn text_input_click_role(role: &str) -> bool {
    matches!(
        role,
        "AXTextField"
            | "AXTextArea"
            | "AXSearchField"
            | "AXSecureTextField"
            | "AXComboBox"
            | "AXDateField"
            | "AXTimeField"
    )
}

/// An ancestor row's AXPress counts only with evidence read on that row
/// (a selection transition, the window retitled to its name, a sheet or
/// window it opened): an already-selected row that merely activates cannot
/// pass as a delivered click, and the press may still have acted.
fn ancestor_press_outcome(evidence: Option<ClickEvidence>) -> AxPressOutcome {
    match evidence {
        Some(evidence) => AxPressOutcome::Delivered(Some(evidence)),
        None => AxPressOutcome::Indeterminate,
    }
}

/// What the background PX hit-test route did.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PxAxPress {
    /// Delivered through AX, with the evidence read after it, if any, and
    /// the element the point resolved to as the public `hit`.
    Delivered(Option<ClickEvidence>, Option<serde_json::Value>),
    /// Nothing was sent through AX: the routed pixel click goes next.
    FallThrough,
    /// An AX action may have been delivered without evidence: stop. Carries
    /// the element the point resolved to, as the public hit.
    Indeterminate(Option<serde_json::Value>),
}

/// The result of a background PX click delivered through AX: confirmed
/// with its evidence and a typed record, or unverifiable when the press
/// showed no readable change. `hit` is the element under the point.
fn px_ax_press_result(
    label: &str,
    evidence: Option<ClickEvidence>,
    hit: Option<serde_json::Value>,
) -> ToolResult {
    use cua_driver_core::action_record::{ActionTransport, ActualDelivery, RequestedDelivery};
    let (transport, requested, actual) = (
        ActionTransport::MacosAxAction,
        RequestedDelivery::Background,
        ActualDelivery::Background,
    );
    let mut result = match evidence {
        Some(evidence) => ToolResult::text(format!(
            "✅ PX hit-test {label} the background element via AX; {}.",
            evidence.detail()
        ))
        .with_structured(serde_json::json!({
            "path": "ax",
            "verified": true,
            "effect": "confirmed",
            "evidence": [evidence.structured()],
        }))
        .with_action_record(evidence.record(transport, requested, actual, None)),
        None => ToolResult::text(format!(
            "✅ PX hit-test {label} the background element via AX. No change the driver can \
             read followed it: check the window before repeating it."
        ))
        .with_structured(serde_json::json!({
            "path": "ax",
            "verified": false,
            "effect": "unverifiable"
        }))
        .with_action_record(unverifiable_click_record(
            transport, requested, actual, None,
        )),
    };
    if let (Some(hit), Some(structured)) = (hit, result.structured_content.as_mut()) {
        structured["hit"] = hit;
    }
    result
}

/// Outcome of the AX press route for a point click.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AxPressOutcome {
    /// The press was delivered; the evidence read after it, if any.
    Delivered(Option<ClickEvidence>),
    /// No actionable element: fall through to the routed pixel path.
    Unavailable,
    SheetBlocked,
    /// An AX action may have been delivered: stop, do not fall through.
    Indeterminate,
    NotDelivered(crate::ax::bindings::AXError),
}

/// Which ancestor action a click should use, if any. Selection first:
/// AXPress on the nearest ancestor that advertises it. AXOpen only on a
/// Finder sidebar cell (AXCell below AXRow below AXOutline), where open IS
/// the single-click navigation gesture — an outline elsewhere can be a file
/// or document tree, where a click must select, not open.
fn ancestor_action_kind(
    chain: &[(Option<String>, Vec<String>, bool)],
    is_finder: bool,
) -> Option<(usize, &'static str)> {
    if !is_finder {
        return None;
    }
    // Every fallback action requires the Finder sidebar: the FIRST outline
    // above the candidate must be described as "sidebar". A press anywhere
    // else (content outlines, other apps, other controls) is not selection
    // evidence and falls through to the pixel route.
    if chain
        .iter()
        .find(|(role, _, _)| role.as_deref() == Some("AXOutline"))
        .is_some_and(|(_, _, sidebar)| !*sidebar)
    {
        return None;
    }
    let sidebar_above = |index: usize| {
        chain[index + 1..]
            .iter()
            .find(|(role, _, _)| role.as_deref() == Some("AXOutline"))
            .is_some_and(|(_, _, sidebar)| *sidebar)
    };
    // Selection first, across the whole chain.
    for (index, (role, actions, _)) in chain.iter().enumerate() {
        if matches!(role.as_deref(), Some("AXRow" | "AXCell"))
            && actions.iter().any(|a| a == "AXPress")
            && sidebar_above(index)
        {
            return Some((index, "AXPress"));
        }
    }
    for (index, (role, actions, _)) in chain.iter().enumerate() {
        if matches!(role.as_deref(), Some("AXRow" | "AXCell"))
            && actions.iter().any(|a| a == "AXOpen")
            && sidebar_above(index)
        {
            return Some((index, "AXOpen"));
        }
    }
    None
}

/// AXPress the element, or the nearest equivalent actionable ancestor. The
/// window-points guard is rechecked immediately before EVERY action and an
/// AX error that does not prove non-delivery stops as indeterminate.
unsafe fn ax_press_with_ancestors(
    element: crate::ax::bindings::AXUIElementRef,
    dispatch_guard: &Option<super::window_points::DispatchGuard>,
    pid: i32,
    reads: ClickReads,
) -> Result<AxPressOutcome, super::window_points::WindowMoved> {
    ax_press_with_ancestors_with(
        element,
        dispatch_guard,
        pid,
        reads,
        &|el| crate::ax::bindings::copy_action_names(el),
        &|el, action| AXUIElementPerformAction(el, action),
        &|el| crate::ax::exact_target::element_blocked_by_sheet(el),
        &|el, toggle, reads| ClickProbe::capture(Some(el), toggle, reads),
        &|el| copy_string_attr(el, "AXRole").unwrap_or_default(),
    )
}

#[allow(clippy::too_many_arguments)]
unsafe fn ax_press_with_ancestors_with(
    element: crate::ax::bindings::AXUIElementRef,
    dispatch_guard: &Option<super::window_points::DispatchGuard>,
    pid: i32,
    reads: ClickReads,
    read_actions: &dyn Fn(AXUIElementRef) -> Vec<String>,
    perform: &dyn Fn(AXUIElementRef, core_foundation::string::CFStringRef) -> i32,
    sheet: &dyn Fn(AXUIElementRef) -> Option<bool>,
    capture: &dyn Fn(AXUIElementRef, bool, ClickReads) -> ClickProbe,
    role: &dyn Fn(AXUIElementRef) -> String,
) -> Result<AxPressOutcome, super::window_points::WindowMoved> {
    use crate::ax::bindings::{copy_element_attr, copy_string_attr};
    use core_foundation::base::CFRelease;
    use core_foundation::string::CFString;

    let leaf_actions = read_actions(element);
    if leaf_actions.iter().any(|a| a == "AXPress") {
        let role = role(element);
        let probe = capture(
            element,
            is_toggle_press("AXPress", &role, &leaf_actions),
            reads,
        );
        super::window_points::check_guard(dispatch_guard)?;
        if sheet(element) != Some(false) {
            return Ok(AxPressOutcome::SheetBlocked);
        }
        let action = CFString::new("AXPress");
        let err = perform(element, action.as_concrete_TypeRef());
        let outcome = crate::ax::write_outcome::native_write_outcome(
            crate::ax::write_outcome::NativeWriteKind::Perform,
            true,
            &crate::ax::write_outcome::Settable::Unknown(kAXErrorFailure),
            err,
        );
        let (outcome, evidence) = classify_perform_evidence(outcome, || probe.observe());
        let _chain = cua_driver_core::mutation::ChainResult::from_recorded(
            vec![outcome],
            cua_driver_core::mutation::PriorInput::None,
        )
        .expect("one write");
        match outcome {
            cua_driver_core::mutation::WriteOutcome::Delivered => {
                return Ok(AxPressOutcome::Delivered(evidence))
            }
            cua_driver_core::mutation::WriteOutcome::FallThrough(_) => {}
            cua_driver_core::mutation::WriteOutcome::StopNotDelivered(_) => {
                return Ok(AxPressOutcome::NotDelivered(err))
            }
            cua_driver_core::mutation::WriteOutcome::StopUncertain(_) => {
                return Ok(AxPressOutcome::Indeterminate)
            }
            cua_driver_core::mutation::WriteOutcome::RetryAfterUncertain(_) => {
                unreachable!("native classifier does not retry")
            }
        }
    }
    // The hit's OWN outline role counts in the boundary decision (it is
    // not part of the ancestor chain). Returning here retains nothing.
    if copy_string_attr(element, "AXRole").as_deref() == Some("AXOutline")
        && !copy_string_attr(element, "AXDescription")
            .is_some_and(|d| d.eq_ignore_ascii_case("sidebar"))
    {
        return Ok(AxPressOutcome::Unavailable);
    }
    // Collect the ancestor chain first, so an AXOpen decision can see the
    // outline above the cell rather than only the ancestors visited so far.
    let mut chain: Vec<(
        Option<String>,
        Vec<String>,
        crate::ax::bindings::AXUIElementRef,
        bool,
    )> = Vec::new();
    let mut current = element;
    for _ in 0..4 {
        let Some(parent) = copy_element_attr(current, "AXParent") else {
            break;
        };
        // Every parent stays retained in the chain until the single cleanup
        // below: no entry is used after release, and nothing is freed twice.
        current = parent;
        let role = copy_string_attr(current, "AXRole");
        let actions = read_actions(current);
        let sidebar = role.as_deref() == Some("AXOutline")
            && copy_string_attr(current, "AXDescription")
                .is_some_and(|d| d.eq_ignore_ascii_case("sidebar"));
        chain.push((role, actions, current, sidebar));
    }
    let roles_actions: Vec<(Option<String>, Vec<String>, bool)> = chain
        .iter()
        .map(|(role, actions, _, sidebar)| (role.clone(), actions.clone(), *sidebar))
        .collect();
    let is_finder = crate::apps::bundle_id_for_pid(pid).as_deref() == Some("com.apple.finder");
    let chosen = ancestor_action_kind(&roles_actions, is_finder);
    let Some((index, action_name)) = chosen else {
        for (_, _, el, _) in chain {
            CFRelease(el as _);
        }
        return Ok(AxPressOutcome::Unavailable);
    };
    let target = chain[index].2;
    // What the press may change, read on the pressed row or cell itself
    // (its selection, the window retitled to its name: Finder's sidebar).
    let probe = ClickProbe::capture(Some(target), false, reads);
    if let Err(moved) = super::window_points::check_guard(dispatch_guard) {
        for (_, _, el, _) in chain {
            CFRelease(el as _);
        }
        return Err(moved);
    }
    if sheet(target) != Some(false) {
        for (_, _, el, _) in chain {
            CFRelease(el as _);
        }
        return Ok(AxPressOutcome::SheetBlocked);
    }
    let action = CFString::new(action_name);
    let err = perform(target, action.as_concrete_TypeRef());
    // Finder opens a sidebar location and still returns an AX error
    // (kAXErrorAttributeUnsupported): an error that does not prove the
    // action never reached the app is observed like a success.
    let outcome = crate::ax::write_outcome::native_write_outcome(
        crate::ax::write_outcome::NativeWriteKind::Perform,
        true,
        &crate::ax::write_outcome::Settable::Unknown(kAXErrorFailure),
        err,
    );
    let (outcome, evidence) = ancestor_perform_evidence(outcome, || probe.observe());
    let _chain = cua_driver_core::mutation::ChainResult::from_recorded(
        vec![outcome],
        cua_driver_core::mutation::PriorInput::None,
    )
    .expect("one write");
    for (_, _, el, _) in chain {
        CFRelease(el as _);
    }
    if outcome == cua_driver_core::mutation::WriteOutcome::Delivered {
        if action_name == "AXPress" {
            return Ok(ancestor_press_outcome(evidence));
        }
        return Ok(AxPressOutcome::Delivered(evidence));
    }
    match outcome {
        cua_driver_core::mutation::WriteOutcome::FallThrough(_) => Ok(AxPressOutcome::Unavailable),
        cua_driver_core::mutation::WriteOutcome::StopNotDelivered(_) => {
            Ok(AxPressOutcome::NotDelivered(err))
        }
        _ => Ok(AxPressOutcome::Indeterminate),
    }
}

#[cfg(test)]
mod ancestor_action_tests {
    use super::ancestor_action_kind;

    fn chain(items: &[(&str, &[&str], bool)]) -> Vec<(Option<String>, Vec<String>, bool)> {
        items
            .iter()
            .map(|(role, actions, sidebar)| {
                (
                    Some((*role).to_owned()),
                    actions.iter().map(|a| (*a).to_owned()).collect(),
                    *sidebar,
                )
            })
            .collect()
    }

    #[test]
    fn a_finder_sidebar_cell_opens_but_a_file_row_only_selects() {
        let sidebar = chain(&[
            ("AXRow", &[], false),
            ("AXCell", &["AXOpen"], false),
            ("AXRow", &[], false),
            ("AXOutline", &[], true),
        ]);
        assert_eq!(ancestor_action_kind(&sidebar, true), Some((1, "AXOpen")));
        assert_eq!(ancestor_action_kind(&sidebar, false), None);
        let file_row = chain(&[("AXRow", &["AXOpen"], false), ("AXTable", &[], false)]);
        assert_eq!(ancestor_action_kind(&file_row, true), None);
        let row = chain(&[
            ("AXCell", &["AXOpen"], false),
            ("AXRow", &["AXPress"], false),
            ("AXOutline", &[], true),
        ]);
        assert_eq!(ancestor_action_kind(&row, true), Some((1, "AXPress")));
    }

    #[test]
    fn a_content_outline_under_a_sidebar_does_not_open_and_other_controls_do_not_select() {
        let nested = chain(&[
            ("AXCell", &["AXOpen"], false),
            ("AXRow", &[], false),
            ("AXOutline", &[], false),
            ("AXOutline", &[], true),
        ]);
        assert_eq!(ancestor_action_kind(&nested, true), None);
        let button = chain(&[("AXButton", &["AXPress"], false)]);
        assert_eq!(ancestor_action_kind(&button, true), None);
        let row = chain(&[("AXRow", &["AXPress"], false)]);
        assert_eq!(ancestor_action_kind(&row, false), None);
        // A row press without any outline above is not used either.
        let no_outline = chain(&[
            ("AXCell", &["AXOpen"], false),
            ("AXRow", &["AXPress"], false),
        ]);
        assert_eq!(ancestor_action_kind(&no_outline, true), None);
    }

    #[test]
    fn an_ancestor_press_needs_evidence_read_on_the_pressed_row() {
        use super::{ancestor_press_outcome, AxPressOutcome, ClickEvidence};
        for evidence in [
            ClickEvidence::Selected,
            ClickEvidence::TitleNamesTarget,
            ClickEvidence::ToggleChanged,
        ] {
            assert_eq!(
                ancestor_press_outcome(Some(evidence)),
                AxPressOutcome::Delivered(Some(evidence))
            );
        }
        assert_eq!(ancestor_press_outcome(None), AxPressOutcome::Indeterminate);
    }
}

#[cfg(test)]
mod web_focus_settle_tests {
    use super::needs_web_focus_settle;

    fn roles(list: &[&str]) -> impl FnOnce() -> Vec<String> {
        let list: Vec<String> = list.iter().map(|role| (*role).to_owned()).collect();
        move || list
    }

    #[test]
    fn a_text_input_in_web_content_waits_for_dom_focus() {
        assert!(needs_web_focus_settle(
            "AXPress",
            "AXTextField",
            roles(&["AXGroup", "AXWebArea", "AXScrollArea", "AXWindow"])
        ));
        assert!(needs_web_focus_settle(
            "AXPress",
            "AXTextArea",
            roles(&["AXWebArea", "AXWindow"])
        ));
    }

    #[test]
    fn a_native_text_input_does_not_wait() {
        assert!(!needs_web_focus_settle(
            "AXPress",
            "AXTextField",
            roles(&["AXGroup", "AXScrollArea", "AXWindow"])
        ));
        assert!(!needs_web_focus_settle("AXPress", "AXTextArea", roles(&[])));
    }

    #[test]
    fn only_a_press_on_a_text_input_is_considered() {
        for (action, role) in [
            ("AXShowMenu", "AXTextField"),
            ("AXPress", "AXButton"),
            ("AXPress", "AXCheckBox"),
        ] {
            assert!(!needs_web_focus_settle(action, role, || {
                panic!("ancestors are not read for {action} on {role}")
            }));
        }
    }
}

#[cfg(test)]
mod text_and_web_routing_tests {
    use super::{background_hit_uses_ax, background_pixel_ax_eligible, text_input_click_role};

    #[test]
    fn only_unmodified_background_focus_uses_pixel_ax_prelude() {
        assert!(background_pixel_ax_eligible(
            false, "left", 1, true, "focus"
        ));
        assert!(!background_pixel_ax_eligible(
            false, "left", 1, true, "press"
        ));
        assert!(!background_pixel_ax_eligible(
            true, "left", 1, true, "focus"
        ));
        assert!(!background_pixel_ax_eligible(
            false, "left", 2, true, "focus"
        ));
        assert!(!background_pixel_ax_eligible(
            false, "right", 1, true, "focus"
        ));
        assert!(!background_pixel_ax_eligible(
            false, "left", 1, false, "focus"
        ));
    }

    #[test]
    fn pixel_presses_use_events_while_focus_uses_ax() {
        assert!(!background_hit_uses_ax(false));
        assert!(background_hit_uses_ax(true));
    }

    #[test]
    fn every_text_input_role_uses_focus_instead_of_a_hollow_press() {
        for role in [
            "AXTextField",
            "AXTextArea",
            "AXSearchField",
            "AXSecureTextField",
            "AXComboBox",
            "AXDateField",
            "AXTimeField",
        ] {
            assert!(text_input_click_role(role), "{role}");
        }
        for role in ["AXButton", "AXRow", "AXStaticText", "AXPopUpButton"] {
            assert!(!text_input_click_role(role), "{role}");
        }
    }
}

#[cfg(test)]
mod selection_fallback_tests {
    use super::{selection_pixel_target, selection_readback_confirms};

    #[test]
    fn selection_pixel_uses_container_center_in_both_coordinate_spaces() {
        let target = selection_pixel_target((360.0, 240.0), (100.0, 80.0));
        assert_eq!(target.screen_x, 360.0);
        assert_eq!(target.screen_y, 240.0);
        assert_eq!(target.window_x, 260.0);
        assert_eq!(target.window_y, 160.0);
    }

    #[test]
    fn plain_click_requires_selected_readback() {
        assert!(selection_readback_confirms(false, true, false, true));
        assert!(
            !selection_readback_confirms(true, true, false, true),
            "a row that was already selected shows nothing about this click"
        );
        assert!(!selection_readback_confirms(false, false, false, true));
    }

    #[test]
    fn modified_click_requires_a_transition_and_preserves_prior_selection() {
        assert!(selection_readback_confirms(false, true, true, true));
        assert!(selection_readback_confirms(true, false, true, true));
        assert!(!selection_readback_confirms(true, true, true, true));
        assert!(!selection_readback_confirms(false, true, true, false));
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

/// Check `click`'s `action` before any dispatch. An element click takes any
/// name here: whether the element offers it (increment, decrement, a custom
/// action) is checked against the live element before anything moves. A pixel
/// click takes the AX action names `map_action` knows, and also `focus`: the
/// background focus rung that pixel `type_text`, `press_key` and `scroll`
/// use to put the keyboard focus on a point (`focus_by_pixel`). It sets
/// AXFocused on the element under the point instead of pressing it.
fn validate_click_action(action: &str, element_target: bool) -> anyhow::Result<()> {
    if element_target {
        anyhow::ensure!(
            !action.trim().is_empty(),
            "action is empty: use an action the target element lists"
        );
        return Ok(());
    }
    if action == "focus" {
        return Ok(());
    }
    crate::input::ax_actions::map_action(action).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_identity_after_foreground_attempt_does_not_claim_no_input() {
        let foreground = identity_refusal(true);
        assert_eq!(
            foreground.structured_content.unwrap()["effect"],
            "unverifiable"
        );
        let background = identity_refusal(false);
        assert_eq!(
            background.structured_content.unwrap()["refusal"]["code"],
            "stale_element_token"
        );
    }

    #[tokio::test]
    async fn capture_precedes_prelude_front_change() {
        use std::cell::Cell;
        let front = Cell::new(1);
        let (expected, _, ()) =
            capture_before_pixel_prelude(|| Some(front.get()), || (), |_| async { front.set(2) })
                .await;
        assert_eq!(expected, Some(1));
        assert_eq!(front.get(), 2);
    }

    #[tokio::test]
    async fn baseline_capture_precedes_dispatch_reset() {
        use std::cell::Cell;
        let idle = Cell::new(1000);
        let (_, baseline, ()) =
            capture_before_pixel_prelude(|| Some(1), || idle.get(), |_| async { idle.set(0) })
                .await;
        assert_eq!(baseline, 1000);
        assert_eq!(idle.get(), 0);
    }

    struct FakeRestore {
        front: std::sync::atomic::AtomicI32,
        key: std::sync::atomic::AtomicI32,
        focus_posts: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl PixelRestoreOps for FakeRestore {
        fn front(&self) -> Option<i32> {
            Some(self.front.load(std::sync::atomic::Ordering::SeqCst))
        }
        fn key_focus(&self) -> Option<i32> {
            Some(self.key.load(std::sync::atomic::Ordering::SeqCst))
        }
        fn key_window(&self, _: i32) -> Option<u32> {
            Some(7)
        }
        fn allowed(&self, _: Option<i32>) -> bool {
            true
        }
        async fn activate(&self, pid: i32) {
            self.front.store(pid, std::sync::atomic::Ordering::SeqCst);
        }
        async fn focus(&self, previous_pid: i32, _: Option<u32>, _: i32, _: u32) {
            self.key
                .store(previous_pid, std::sync::atomic::Ordering::SeqCst);
            self.focus_posts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn two_background_clicks_restore_original_app_and_window() {
        use std::sync::{atomic::Ordering, Arc};
        let fence = Box::leak(Box::new(super::super::pixel_restore::Fence::default()));
        let ops = Arc::new(FakeRestore {
            front: 2.into(),
            key: 2.into(),
            focus_posts: 0.into(),
        });
        let (epoch, admission) = fence.admit_action(true).await;
        drop(admission);
        let worker = ops.clone();
        super::super::pixel_restore::spawn_restore_with(
            fence,
            2,
            epoch,
            Some(1),
            || super::super::pixel_restore::RestoreCheck::Valid,
            move || async move {
                restore_user_focus_with(
                    worker.as_ref(),
                    2,
                    Some(1),
                    Some(7),
                    Some(9),
                    true,
                    Some(1),
                )
                .await
            },
        );
        tokio::task::yield_now().await;
        let (_, action) = fence.admit_action(true).await;
        drop(action);
        let (_, click_b) = fence.admit_action(true).await;
        assert_eq!(ops.front(), Some(2)); // B observes its target already frontmost.
        drop(click_b);
        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_millis(50)).await;
        tokio::task::yield_now().await;
        assert_eq!(ops.front(), Some(1));
        assert_eq!(ops.key_focus(), Some(1));
        assert_eq!(ops.focus_posts.load(Ordering::SeqCst), 1);
    }

    /// The pixel focus rung keeps working after unknown AX action names
    /// started refusing: background pixel typing into Electron depended on it.
    #[test]
    fn pixel_click_accepts_the_internal_focus_action() {
        assert!(validate_click_action("focus", false).is_ok());
        assert!(validate_click_action("press", false).is_ok());
        assert!(validate_click_action("show_alternate_ui", true).is_ok());
        assert!(validate_click_action("hover", false).is_err());
    }

    /// Increment, decrement and custom actions are valid only when the
    /// element lists them, which the click checks against the live element
    /// before anything moves; the entry check must let their names through.
    #[test]
    fn element_clicks_let_listed_action_names_through_the_entry_check() {
        for action in ["increment", "AXDecrement", "Show Details", "보내기"] {
            assert!(validate_click_action(action, true).is_ok(), "{action}");
        }
        assert!(validate_click_action("", true).is_err());
        assert!(validate_click_action("increment", false).is_err());
    }

    #[tokio::test]
    #[ignore = "live: the prompt guard reads NSRunningApplication; runs alone in the macOS live lane"]
    async fn an_unknown_action_is_refused_before_dispatch() {
        let tool = ClickTool::new(Arc::new(ToolState::new(false, false, None)));
        let result = tool
            .invoke(serde_json::json!({"pid": 123, "action": "hover"}))
            .await;
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "invalid_arguments");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
    }

    /// #4243: a background press on web content that left the page unchanged
    /// is a suspected no-op that points at foreground delivery, the rung that
    /// reaches focus-gated controls. A window it opened lifts the suspicion.
    #[test]
    fn unchanged_background_web_press_escalates_to_foreground() {
        use crate::window_change_detector::{Changes, WindowEvent};
        let outcome = || ("clicked".into(), false, None, false);
        let r = finish_ax_click_with_web(outcome(), false, false, &Changes::no_change(), true)
            .structured_content
            .unwrap();
        assert_eq!(r["effect"], "suspected_noop");
        assert_eq!(r["escalation"]["recommended"], "foreground");
        assert!(r["escalation"]["reason"]
            .as_str()
            .unwrap()
            .contains("delivery_mode:\"foreground\""));
        let opened_now = Changes {
            new_windows: vec![WindowEvent {
                window_id: 9,
                pid: 1,
                app_name: "app".into(),
                title: "window".into(),
            }],
            ..Changes::no_change()
        };
        let r = finish_ax_click_with_web(outcome(), false, false, &opened_now, true)
            .structured_content
            .unwrap();
        assert_eq!(r["effect"], "unverifiable");
        assert!(r.get("escalation").is_none());
    }

    /// #6082: only a press or show-menu on a control that owns its menu waits.
    #[test]
    fn only_menu_owning_controls_wait_for_their_menu() {
        for role in ["AXMenuButton", "AXPopUpButton"] {
            assert!(opens_menu("AXPress", role), "{role}");
            assert!(opens_menu("AXShowMenu", role), "{role}");
            assert!(!opens_menu("AXConfirm", role), "{role}");
        }
        assert!(!opens_menu("AXPress", "AXMenuBarItem"));
        assert!(!opens_menu("AXPress", "AXButton"));
        assert!(!opens_menu("AXShowMenu", "AXButton"));
    }

    /// #6082: the wait ends at the first read that shows a menu, and a press
    /// that opens none gives up at the timeout without failing.
    #[test]
    fn menu_wait_returns_once_a_menu_appears() {
        let poll = std::time::Duration::from_millis(1);
        let mut reads = 0;
        assert!(menu_appeared(
            |_| {
                reads += 1;
                reads >= 3
            },
            std::time::Duration::from_secs(5),
            poll,
        ));
        assert_eq!(reads, 3);

        let started = std::time::Instant::now();
        let timeout = std::time::Duration::from_millis(30);
        assert!(!menu_appeared(|_| false, timeout, poll));
        assert!(started.elapsed() >= timeout);
    }

    /// #6082: the wait hands every read its deadline and never sleeps past
    /// it, so a long poll interval cannot stretch the bound.
    #[test]
    fn menu_wait_stays_within_its_deadline() {
        let timeout = std::time::Duration::from_millis(30);
        let started = std::time::Instant::now();
        let mut deadlines = Vec::new();
        assert!(!menu_appeared(
            |deadline| {
                deadlines.push(deadline);
                false
            },
            timeout,
            std::time::Duration::from_secs(5),
        ));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(deadlines.windows(2).all(|d| d[0] == d[1]));
    }

    /// A press the driver confirmed, or one it has no evidence against, never
    /// reads as a no-op.
    #[test]
    fn noop_suspicion_needs_evidence() {
        let outcome = |unadvertised, evidence| ("clicked".into(), unadvertised, evidence, false);
        let r = finish_ax_click_with_web(
            outcome(false, None),
            false,
            false,
            &Changes::no_change(),
            false,
        )
        .structured_content
        .unwrap();
        assert_eq!(r["effect"], "unverifiable");
        let r = finish_ax_click_with_web(
            outcome(true, None),
            false,
            false,
            &Changes::no_change(),
            false,
        )
        .structured_content
        .unwrap();
        assert_eq!(r["effect"], "suspected_noop");
        let r = finish_ax_click_with_web(
            outcome(true, Some(ClickEvidence::Focused)),
            false,
            false,
            &Changes::no_change(),
            true,
        )
        .structured_content
        .unwrap();
        assert_eq!(r["effect"], "confirmed");
    }

    #[test]
    fn unchanged_web_page_without_window_poll_is_unverifiable() {
        let result = finish_ax_click_with_web(
            ("clicked".into(), false, None, false),
            false,
            false,
            &Changes::not_polled(),
            true,
        );
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["effect"], "unverifiable");
        assert!(structured.get("escalation").is_none());
    }

    /// #3835: Finder's toolbar view switcher applies an AXPress and returns
    /// -25205. Only a radio button or checkbox qualifies for the read-back.
    #[test]
    fn toggle_press_is_an_advertised_press_on_a_radio_or_checkbox() {
        let press = vec!["AXPress".to_owned()];
        assert!(is_toggle_press("AXPress", "AXRadioButton", &press));
        assert!(is_toggle_press("AXPress", "AXCheckBox", &press));
        assert!(
            !is_toggle_press("AXPress", "AXButton", &press),
            "a button has no value that shows the press"
        );
        assert!(!is_toggle_press("AXPick", "AXRadioButton", &press));
        assert!(
            !is_toggle_press("AXPress", "AXRadioButton", &[]),
            "AXPress not advertised"
        );
    }

    /// cua-driver#21: an AX action that was sent and came back with an error
    /// may still have acted (Finder opens a row and returns -25205; Apple
    /// documents that kAXErrorCannotComplete does not mean failure). It must
    /// report `effect: "unverifiable"` so the caller reads before clicking
    /// again. IllegalArgument and InvalidUIElement after the action was sent
    /// stay uncertain too (#277: a press can tear its element down before the
    /// reply); only an error the core write-outcome rule calls not delivered
    /// (accessibility disabled) stays a failure (#279).
    #[test]
    fn perform_error_after_dispatch_is_unverifiable_unless_nothing_was_sent() {
        for modified in [false, true] {
            let (summary, suspected_noop, verified, via_pixel) =
                unconfirmed_selection_click("AXRow", (3, "AXCell", "a"), modified, "last=None");
            assert!(summary.contains("may have selected"), "{summary}");
            assert!(!suspected_noop && verified.is_none() && via_pixel);
            let structured = ax_click_structured(via_pixel, false, verified, suspected_noop);
            assert_eq!(structured["effect"], "unverifiable");
            assert_eq!(structured["path"], "cgevent");
        }
        use crate::ax::bindings::{
            kAXErrorAPIDisabled, kAXErrorActionUnsupported, kAXErrorAttributeUnsupported,
            kAXErrorCannotComplete, kAXErrorFailure, kAXErrorIllegalArgument,
            kAXErrorInvalidUIElement, kAXErrorNotImplemented,
        };
        for may_have_acted in [
            kAXErrorCannotComplete,
            kAXErrorAttributeUnsupported,
            kAXErrorFailure,
            kAXErrorActionUnsupported,
            kAXErrorNotImplemented,
            kAXErrorIllegalArgument,
            kAXErrorInvalidUIElement,
            -25299, // a code this driver does not know
        ] {
            let (summary, suspected_noop, verified, via_pixel) =
                unresolved_perform_error("AXOpen", may_have_acted, (3, "AXRow", "Desktop"))
                    .unwrap_or_else(|error| panic!("{may_have_acted} must not fail: {error}"));
            assert!(
                summary.contains(&may_have_acted.to_string()),
                "the AX error stays visible: {summary}"
            );
            assert!(!summary.starts_with('✅'), "not a success: {summary}");
            assert!(!suspected_noop && verified.is_none() && !via_pixel);
            let structured = ax_click_structured(via_pixel, false, verified, suspected_noop);
            assert_eq!(structured["effect"], "unverifiable", "{may_have_acted}");
            assert_eq!(structured["verified"], false);
            assert_eq!(structured["path"], "ax");
            assert!(structured.get("escalation").is_none());
        }
        let error =
            unresolved_perform_error("AXOpen", kAXErrorAPIDisabled, (3, "AXRow", "Desktop"))
                .expect_err("accessibility disabled: nothing reached the app");
        assert!(error.to_string().contains(&kAXErrorAPIDisabled.to_string()));
    }

    /// The unverifiable outcome survives the dispatch seam: it stays a
    /// non-error, publishes `effect: "unverifiable"` on the accessibility
    /// route with the AX error in its summary, and gains the read-before-
    /// repeating hint instead of a refusal's (cua-driver#21).
    #[test]
    fn perform_error_after_dispatch_reaches_the_wire_as_an_unconfirmed_click() {
        use cua_driver_core::action_record::{ActionEffect, ActionExecutionRecord};
        use cua_driver_core::recovery_hint::{annotate, Seed};

        let args = serde_json::json!({ "pid": 42, "window_id": 7, "element_token": "s1:3" });
        let codes = [
            crate::ax::bindings::kAXErrorCannotComplete,
            crate::ax::bindings::kAXErrorFailure,
            crate::ax::bindings::kAXErrorNotImplemented,
            -25299, // a code this driver does not know
        ];
        for code in codes {
            for fronted in [false, true] {
                let case = format!("code={code} fronted={fronted}");
                let (summary, suspected_noop, verified, via_pixel) =
                    unresolved_perform_error("AXOpen", code, (3, "AXRow", "Desktop"))
                        .unwrap_or_else(|error| panic!("{case}: {error}"));
                let legacy = ax_click_structured(via_pixel, fronted, verified, suspected_noop);
                let record = ActionExecutionRecord::from_legacy("click", &args, &legacy)
                    .unwrap_or_else(|| panic!("{case}: the legacy click payload normalizes"));
                assert_eq!(record.effect, ActionEffect::Unverifiable, "{case}");

                // What the dispatch seam publishes: the projection plus the
                // producer's text as its summary, then the recovery hint.
                let mut public = record.public_result().expect("projects");
                public.summary = Some(summary.clone());
                let public = serde_json::to_value(public).expect("serializes");
                let mut result = ToolResult::text(summary.clone()).with_structured(public);
                annotate("click", &Seed::from_args(&args), &mut result);

                assert_ne!(result.is_error, Some(true), "{case}");
                let wire = result.structured_content.as_ref().expect("structured");
                assert_eq!(wire["effect"], "unverifiable", "{case}");
                assert_eq!(wire["route"], "accessibility", "{case}");
                assert!(wire.get("error").is_none(), "{case}");
                let wire_summary = wire["summary"].as_str().expect("summary");
                assert!(
                    wire_summary.contains(&code.to_string()),
                    "{case}: {wire_summary}"
                );
                let hint = wire["hint"]
                    .as_str()
                    .expect("an unconfirmed click carries a hint");
                assert!(
                    hint.contains("before clicking again"),
                    "{case}: the caller must read before resending: {hint}"
                );
            }
        }
    }

    /// What a strict MCP client receives for `result`: the tool result after
    /// the `tools/call` boundary normalizes it.
    fn click_wire(result: ToolResult) -> serde_json::Value {
        cua_driver_core::mcp_result::conforming_tool_result(
            "click",
            serde_json::to_value(result).expect("a tool result serializes"),
        )
    }

    struct OpenedWindowResultProbe {
        result: std::sync::Mutex<Option<ToolResult>>,
    }

    #[async_trait]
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

    async fn dispatch_click_wire(result: ToolResult) -> serde_json::Value {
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
                "click",
                serde_json::json!({"pid": 42, "window_id": 7, "x": 10, "y": 20}),
                context,
            )
            .await;
        click_wire(result)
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

    fn assert_opened_window_wire(wire: &serde_json::Value) {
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
    async fn ax_click_opened_windows_reach_the_conforming_registry_result() {
        for (suspected_noop, evidence, expected_effect) in [
            (false, Some(ClickEvidence::Selected), "confirmed"),
            (false, None, "unverifiable"),
            (true, None, "unverifiable"),
        ] {
            let result = finish_ax_click(
                ("clicked".into(), suspected_noop, evidence, false),
                false,
                false,
                &changes_with_opened_windows(),
            );
            let wire = dispatch_click_wire(result).await;
            assert_ne!(wire["isError"], true, "{wire}");
            assert_eq!(
                wire["structuredContent"]["effect"], expected_effect,
                "{wire}"
            );
            assert_opened_window_wire(&wire);
        }
    }

    #[tokio::test]
    async fn pixel_click_opened_windows_reach_the_conforming_registry_result() {
        for evidence in [None, Some(ClickEvidence::Selected)] {
            let changes = changes_with_opened_windows();
            let record = pixel_click_action_record(
                PixelClickRoute::BackgroundPid,
                false,
                evidence,
                &changes,
            );
            let result = ToolResult::text(format!("pixel click{}", changes.result_suffix()))
                .with_structured(serde_json::json!({
                    "path": "cgevent",
                    "verified": evidence.is_some(),
                    "effect": if evidence.is_some() { "confirmed" } else { "unverifiable" },
                    "hit": {"role": "AXButton"}
                }))
                .with_action_record(record);
            let wire = dispatch_click_wire(result).await;
            assert_ne!(wire["isError"], true, "{wire}");
            assert_eq!(wire["structuredContent"]["hit"]["role"], "AXButton");
            assert_opened_window_wire(&wire);
        }
    }

    #[tokio::test]
    async fn quiet_suspected_noop_keeps_its_escalation_and_omits_window_observation() {
        let result = finish_ax_click(
            ("clicked".into(), true, None, false),
            false,
            false,
            &Changes::not_polled(),
        );
        let wire = dispatch_click_wire(result).await;
        assert_ne!(wire["isError"], true, "{wire}");
        assert_eq!(wire["structuredContent"]["effect"], "suspected_noop");
        assert_eq!(wire["structuredContent"]["escalation"]["target"], "pixel");
        assert!(wire["structuredContent"].get("opened_surfaces").is_none());
        assert!(wire["structuredContent"]
            .get("opened_surfaces_status")
            .is_none());
    }

    /// What the default click path no longer reads, timed on the Dock's
    /// accessibility tree (read-only; nothing is pressed or focused). Run:
    /// BENCH_AX_PID=<pid> cargo test -p platform-macos --release --lib bench_click_reads -- --ignored --nocapture
    #[test]
    #[ignore = "timing benchmark over a live accessibility tree"]
    fn bench_click_reads() {
        use crate::ax::bindings::{
            copy_children, copy_element_attr, AXIsProcessTrusted, AXUIElementCreateApplication,
        };
        if !unsafe { AXIsProcessTrusted() } {
            println!("accessibility is not granted to this process: NOT MEASURED");
            return;
        }
        // The pid of a process whose accessibility tree is read (the Dock is
        // enough): BENCH_AX_PID. Nothing in it is pressed or focused.
        let Some(dock_pid) = std::env::var("BENCH_AX_PID")
            .ok()
            .and_then(|pid| pid.parse::<i32>().ok())
        else {
            println!("BENCH_AX_PID is not set: NOT MEASURED");
            return;
        };
        fn median_ms(mut f: impl FnMut()) -> f64 {
            for _ in 0..5 {
                f();
            }
            let mut samples: Vec<f64> = (0..60)
                .map(|_| {
                    let start = std::time::Instant::now();
                    f();
                    start.elapsed().as_secs_f64() * 1000.0
                })
                .collect();
            samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
            samples[samples.len() / 2]
        }
        unsafe {
            let app = AXUIElementCreateApplication(dock_pid);
            let Some(list) = copy_children(app).into_iter().next() else {
                println!("the Dock exposes no children: NOT MEASURED");
                return;
            };
            let Some(item) = copy_children(list).into_iter().next() else {
                println!("the Dock list has no items: NOT MEASURED");
                return;
            };
            let role_read = median_ms(|| {
                let _ = copy_string_attr(item, "AXRole");
            });
            let parent_read = median_ms(|| {
                if let Some(parent) = copy_element_attr(item, "AXParent") {
                    CFRelease(parent as _);
                }
            });
            // The old default: probe capture with every read, the sheet
            // ancestor walk, and the fallback selection snapshot.
            let old_reads = median_ms(|| {
                let probe = ClickProbe::capture(Some(item), false, ClickReads::ALL)
                    .watching_sheet_for_press(item, "AXPress");
                let _snapshot = SelectionSnapshot::capture(item);
                drop(probe);
            });
            // The new default: no read at all.
            let new_reads = median_ms(|| {
                let probe = ClickProbe::capture(Some(item), false, ClickReads::NONE);
                drop(probe);
            });
            println!("one AXRole read: median {role_read:.3} ms; one AXParent read: median {parent_read:.3} ms");
            println!("old default click reads (probe + sheet walk + fallback snapshot) on a depth-2 element: median {old_reads:.3} ms");
            println!("new default click reads: median {new_reads:.3} ms");
        }
    }

    #[test]
    fn a_click_that_was_not_asked_to_read_back_reads_nothing() {
        // No selection, toggle, title or sheet read, and so no watch after
        // the input: the click is one action.
        assert_eq!(ClickReads::for_click(false), ClickReads::NONE);
        assert_eq!(ClickReads::for_click(true), ClickReads::ALL);
    }

    #[test]
    fn a_click_reads_nothing_back_unless_the_caller_asks() {
        let read_back = &def().input_schema["properties"]["read_back"];
        assert_eq!(read_back["type"], "boolean");
        assert!(read_back["description"]
            .as_str()
            .is_some_and(|text| text.contains("Default false")));
    }

    /// Calendar's toolbar view switcher reads AXEnabled=false while its window
    /// is in the background. A background click refuses before anything is
    /// sent, and the caller must see that: an uncoded error reached the wire
    /// as `tool_invocation_failed`, which reads as a write that may have
    /// landed and blocks the caller's next input.
    #[test]
    fn a_background_click_on_a_disabled_target_is_a_coded_refusal_on_the_wire() {
        let error = crate::input::ax_actions::disabled_action_refusal("AXPress", false);
        let result = element_click_failure(&error);
        assert_eq!(result.is_error, Some(true));
        let wire = click_wire(result);
        assert_eq!(wire["isError"], true, "{wire}");
        let structured = &wire["structuredContent"];
        assert_eq!(structured["code"], "background_unavailable", "{wire}");
        assert_eq!(structured["effect"], "refused", "{wire}");
        assert_eq!(structured["dispatched"], false, "{wire}");
        let text = wire["content"][0]["text"].as_str().expect("text");
        assert!(text.contains("AXEnabled=false"), "{text}");
        assert!(text.contains("AXPress was not sent"), "{text}");
        assert!(text.contains("delivery_mode:\"foreground\""), "{text}");
    }

    /// An AX error the core write-outcome rule calls not delivered
    /// (accessibility disabled) stays a plain failure, never a refusal: the
    /// click can have written
    /// AXSelected on an ancestor before or after the action (the selection
    /// fallback), so it does not prove that nothing changed. The same holds
    /// for a disabled target in the foreground (the window may already have
    /// been activated and raised) and for an uncoded error from the click's
    /// other steps. This guards against widening the refusal above.
    /// IllegalArgument and InvalidUIElement after a sent press are
    /// unverifiable, not failures (#277, #279; see
    /// `perform_error_after_dispatch_is_unverifiable_unless_nothing_was_sent`).
    #[test]
    fn an_ax_error_that_proves_nothing_was_sent_stays_a_plain_failure() {
        use crate::ax::bindings::kAXErrorAPIDisabled;
        let mut errors: Vec<anyhow::Error> = vec![unresolved_perform_error(
            "AXPress",
            kAXErrorAPIDisabled,
            (3, "AXRadioButton", "Day"),
        )
        .expect_err("accessibility disabled: nothing reached the app")];
        errors.push(anyhow::anyhow!(
            "selection target stopped exposing AXSelected before delivery"
        ));
        errors.push(crate::input::ax_actions::disabled_action_refusal(
            "AXPress", true,
        ));
        for error in errors {
            let result = element_click_failure(&error);
            assert_eq!(result.is_error, Some(true), "{error}");
            assert!(result.structured_content.is_none(), "{error}");
            let wire = click_wire(result);
            assert_eq!(wire["structuredContent"]["code"], "tool_invocation_failed");
            assert!(
                wire["structuredContent"].get("dispatched").is_none(),
                "{wire}"
            );
        }
    }

    /// cua-driver#22: the delivery_mode ladder goes element_token, keyboard,
    /// background pixel, and the foreground last with its pointer takeover.
    #[test]
    fn delivery_mode_ladder_puts_foreground_last() {
        let mode = def().input_schema["properties"]["delivery_mode"]["description"]
            .as_str()
            .expect("delivery_mode description");
        crate::tools::pixel_route::tests::assert_foreground_last(
            mode,
            "Escalate in order",
            &["element_token", "keyboard", "background pixel"],
        );
    }

    /// #7086: a background pixel click on an element that does not advertise
    /// AXPress (an Excel toolbar group, a Finder list cell) reported "pressed
    /// the background element via AX" while nothing changed. Whatever the
    /// toolkit, only an advertised press or a focus is taken by the hit-test.
    #[test]
    fn hit_test_acts_only_on_an_advertised_press_or_a_focus() {
        let press = || vec!["AXPress".to_owned()];
        let no_press = || vec!["AXShowMenu".to_owned()];
        let native = || false;
        assert!(hit_test_acts_on(false, native, press));
        assert!(hit_test_acts_on(true, native, no_press));
        assert!(
            !hit_test_acts_on(false, native, no_press),
            "a press the element does not advertise"
        );
        assert!(!hit_test_acts_on(false, native, Vec::new));
    }

    /// #5484: an AXPress on web content drops the click's coordinates, so a
    /// canvas or a caret placement never sees it. The hit-test leaves web
    /// content to the routed pixel click without reading its actions; a
    /// focus is still taken.
    #[test]
    fn hit_test_leaves_web_content_to_the_pixel_click() {
        assert!(!hit_test_acts_on(
            false,
            || true,
            || panic!("a web element's actions are not read")
        ));
        assert!(hit_test_acts_on(
            true,
            || panic!("a focus reads nothing"),
            Vec::new
        ));
    }

    /// Only errors an app returns after acting qualify; errors that mean the
    /// request never reached the app keep failing (#3835).
    #[test]
    fn only_errors_an_app_returns_after_acting_qualify() {
        assert!(press_error_may_have_acted(-25200));
        assert!(press_error_may_have_acted(-25205));
        assert!(press_error_may_have_acted(-25206));
        for refused in [-25201, -25202, -25204, -25211] {
            assert!(!press_error_may_have_acted(refused), "{refused}");
        }
    }

    /// A checkbox press shows as any state change; a radio press only as the
    /// radio becoming selected.
    #[test]
    fn toggle_press_shows_as_the_value_the_press_produces() {
        assert!(toggle_press_shows("AXCheckBox", "0", "1"));
        assert!(toggle_press_shows("AXCheckBox", "1", "0"));
        assert!(toggle_press_shows("AXCheckBox", "2", "1"), "mixed state");
        assert!(!toggle_press_shows("AXCheckBox", "1", "1"));
        assert!(toggle_press_shows("AXRadioButton", "0", "1"));
        assert!(
            !toggle_press_shows("AXRadioButton", "1", "0"),
            "a radio turning off was another radio's press"
        );
        assert!(!toggle_press_shows("AXRadioButton", "1", "1"));
    }

    /// A stale or erroring AXOpen may have acted; it cannot be upgraded to a
    /// confirmed open or followed by a second route (coordinator E3).
    #[test]
    fn an_erroring_open_counts_only_when_its_element_is_gone_and_the_window_changed() {
        use crate::ax::bindings::{
            kAXErrorAttributeUnsupported, kAXErrorIllegalArgument, kAXErrorInvalidUIElement,
        };
        for err in [
            kAXErrorAttributeUnsupported,
            kAXErrorInvalidUIElement,
            kAXErrorIllegalArgument,
        ] {
            let result = super::super::double_click::double_click_element(
                (),
                1,
                true,
                true,
                |_| err,
                |_| -> anyhow::Result<()> { panic!("uncertain AXOpen must not be resent") },
            )
            .expect("uncertain result");
            assert!(matches!(
                result,
                super::super::double_click::ElementDoubleClick::Ax(_)
            ));
        }
    }

    /// Surface 5: schema must advertise the new `button` field with the three
    /// canonical values and default to "left". Hermes / Codex / Claude Code
    /// consumers branch on this enum being present.
    #[test]
    fn only_a_window_title_that_becomes_the_target_name_confirms() {
        assert!(title_names_target("Recents", "Downloads", "Downloads"));
        assert!(title_names_target("Recents", " downloads ", "Downloads"));
        assert!(
            !title_names_target("Recents", "AirDrop", "Downloads"),
            "another change"
        );
        assert!(
            !title_names_target("Downloads", "Downloads", "Downloads"),
            "no change"
        );
    }

    #[test]
    fn a_key_window_priming_is_reused_only_for_the_same_window_without_activations() {
        let at = std::time::Instant::now();
        let primed = KeyPrime {
            pid: 2,
            window_id: 7,
            activations: 5,
            focus_generation: 9,
            at,
        };
        let later = |pid, window_id, activations, secs| KeyPrime {
            pid,
            window_id,
            activations,
            focus_generation: 9,
            at: at + std::time::Duration::from_secs(secs),
        };
        assert!(primed.still_holds(&later(2, 7, 5, 1)));
        assert!(!primed.still_holds(&later(2, 8, 5, 1)), "other window");
        assert!(!primed.still_holds(&later(3, 7, 5, 1)), "other app");
        assert!(!primed.still_holds(&later(2, 7, 6, 1)), "an app activated");
        assert!(!primed.still_holds(&later(2, 7, 5, 10)), "too old");
        let refocused = KeyPrime {
            focus_generation: 10,
            ..later(2, 7, 5, 1)
        };
        assert!(
            !primed.still_holds(&refocused),
            "the driver moved some app's key focus since"
        );
    }

    #[test]
    fn background_press_needs_the_key_window_only_in_a_native_background_app() {
        assert!(press_needs_key_window("AXPress", Some(1), 2, true));
        assert!(
            !press_needs_key_window("AXPress", Some(2), 2, true),
            "frontmost"
        );
        assert!(
            !press_needs_key_window("AXPress", Some(1), 2, false),
            "browser or Electron"
        );
        assert!(!press_needs_key_window("AXShowMenu", Some(1), 2, true));
    }

    #[test]
    fn schema_advertises_button_enum() {
        let d = def();
        let props = d.input_schema.get("properties").expect("properties");
        let button = props.get("button").expect("button field present");
        let kind = button.get("type").and_then(|v| v.as_str());
        assert_eq!(kind, Some("string"));
        let enum_vals: Vec<&str> = button
            .get("enum")
            .and_then(|v| v.as_array())
            .expect("button.enum present")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(enum_vals.contains(&"left"));
        assert!(enum_vals.contains(&"right"));
        assert!(enum_vals.contains(&"middle"));
        assert_eq!(props["capture_id"]["type"], "string");
    }

    /// Surface 5 hard constraint: the tool description must mention the
    /// `button` argument and the "left" default so MCP introspection (which
    /// pipes description into LLM prompts) carries the back-compat note.
    #[test]
    fn description_mentions_button_default() {
        let d = def();
        let desc = d.description.to_ascii_lowercase();
        assert!(
            desc.contains("button"),
            "description should mention button arg"
        );
        assert!(
            desc.contains("left"),
            "description should mention left default"
        );
        assert!(
            desc.contains("middle"),
            "description should mention middle button"
        );
    }

    /// Regression for the Swift→Rust port gap: only a raw background left
    /// click with an exact window may intentionally activate the target
    /// without raising it. Other background buttons retain strict suppression,
    /// and the explicit foreground rung owns its separate activation.
    #[test]
    fn raw_background_left_click_restores_focus_without_raise_policy() {
        assert_eq!(
            pixel_activation_policy("left", false, true),
            PixelActivationPolicy::AllowTargetWithoutRaise
        );
        assert_eq!(
            pixel_activation_policy("left", false, false),
            PixelActivationPolicy::SuppressTarget
        );
        assert_eq!(
            pixel_activation_policy("right", false, true),
            PixelActivationPolicy::SuppressTarget
        );
        assert_eq!(
            pixel_activation_policy("middle", false, true),
            PixelActivationPolicy::SuppressTarget
        );
        assert_eq!(
            pixel_activation_policy("left", true, true),
            PixelActivationPolicy::ForegroundAssist
        );
    }

    /// Bench v2: re-posting the focus record to a user window that stayed key
    /// re-activated the user's app after every background pixel click.
    #[test]
    fn user_focus_record_only_when_focus_moved() {
        assert!(!user_focus_needs_restore(false, true, Some(7), 7));
        assert!(!user_focus_needs_restore(false, true, None, 7));
        assert!(!user_focus_needs_restore(false, false, Some(42), 7));
        assert!(user_focus_needs_restore(false, true, Some(42), 7));
        assert!(user_focus_needs_restore(true, false, Some(7), 7));
    }

    /// The no-foreground contract must not depend on the private activation
    /// recipe reporting full success. If that recipe is unavailable or only
    /// partially succeeds but the target is nevertheless observed frontmost,
    /// restore the user's prior app.
    #[test]
    fn failed_private_activation_still_restores_observed_target_focus() {
        assert_eq!(
            background_pixel_restore_pid(
                PixelActivationPolicy::AllowTargetWithoutRaise,
                Some(7),
                42,
                Some(42),
            ),
            Some(7)
        );

        assert_eq!(
            background_pixel_restore_pid(
                PixelActivationPolicy::AllowTargetWithoutRaise,
                Some(7),
                42,
                Some(99),
            ),
            None,
            "do not overwrite an unrelated app that became frontmost"
        );
        assert_eq!(
            background_pixel_restore_pid(
                PixelActivationPolicy::SuppressTarget,
                Some(7),
                42,
                Some(42),
            ),
            None,
            "strict-suppression paths retain their existing ownership"
        );
    }
}

#[cfg(test)]
mod click_evidence_tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::time::{Duration, Instant};

    /// A clock that advances only when slept on.
    struct FakeClock {
        now: Cell<Instant>,
        sleeps: RefCell<Vec<Duration>>,
    }
    impl crate::ax::scroll_area::Clock for FakeClock {
        fn now(&self) -> Instant {
            self.now.get()
        }
        fn sleep(&self, duration: Duration) {
            self.sleeps.borrow_mut().push(duration);
            self.now.set(self.now.get() + duration);
        }
    }

    /// Watch with `read(elapsed)`: the result, the reads made, the time the
    /// watch took and its sleeps.
    fn run_watch(
        scope: ObservationScope,
        read: impl Fn(Duration) -> Option<ClickEvidence>,
    ) -> (Option<ClickEvidence>, usize, Duration, Vec<Duration>) {
        let start = Instant::now();
        let clock = FakeClock {
            now: Cell::new(start),
            sleeps: RefCell::new(Vec::new()),
        };
        let reads = Cell::new(0);
        let found = watch_for_change(scope, start, &clock, || {
            reads.set(reads.get() + 1);
            read(clock.now.get() - start)
        });
        let elapsed = clock.now.get() - start;
        (found, reads.get(), elapsed, clock.sleeps.take())
    }

    #[test]
    fn a_click_on_a_plain_button_is_unverifiable_without_a_read_or_a_wait() {
        // Calculator's All Clear: no selectable item, no toggle, no title probe.
        let scope = observation_scope(&[], false, false);
        assert_eq!(scope, ObservationScope::Nothing);
        let (found, reads, elapsed, sleeps) = run_watch(scope, |_| None);
        assert_eq!(found, None);
        assert_eq!(reads, 0);
        assert_eq!(elapsed, Duration::ZERO);
        assert!(sleeps.is_empty(), "{sleeps:?}");
    }

    #[test]
    fn only_a_probe_that_can_still_change_is_watched() {
        assert_eq!(
            observation_scope(&[true], false, false),
            ObservationScope::Nothing,
            "an already selected item cannot turn selected"
        );
        assert_eq!(
            observation_scope(&[true, false], false, false),
            ObservationScope::Watch
        );
        assert_eq!(observation_scope(&[], true, false), ObservationScope::Watch);
        assert_eq!(observation_scope(&[], false, true), ObservationScope::Watch);
    }

    #[test]
    fn a_change_returns_at_once_with_no_settle_wait() {
        // Visible on the first read: two reads, no sleep at all.
        let (found, reads, elapsed, sleeps) = run_watch(ObservationScope::Watch, |_| {
            Some(ClickEvidence::ToggleChanged)
        });
        assert_eq!(found, Some(ClickEvidence::ToggleChanged));
        assert_eq!(reads, 2, "the sighting and its immediate second read");
        assert_eq!(elapsed, Duration::ZERO);
        assert!(sleeps.is_empty(), "{sleeps:?}");
        // Visible from 20 ms: returned at 20 ms, every sleep one poll step.
        let at = Duration::from_millis(20);
        let (found, reads, elapsed, sleeps) = run_watch(ObservationScope::Watch, |elapsed| {
            (elapsed >= at).then_some(ClickEvidence::Selected)
        });
        assert_eq!(found, Some(ClickEvidence::Selected));
        assert_eq!(reads, 4, "reads at 0, 10 and 20 ms, then the second read");
        assert_eq!(elapsed, at);
        assert!(sleeps.iter().all(|sleep| *sleep == CLICK_OBSERVATION_POLL));
    }

    #[test]
    fn a_sighting_the_second_read_does_not_repeat_is_not_evidence() {
        let reads = Cell::new(0);
        let (found, _, elapsed, _) = run_watch(ObservationScope::Watch, |_| {
            reads.set(reads.get() + 1);
            (reads.get() == 1).then_some(ClickEvidence::TitleNamesTarget)
        });
        assert_eq!(found, None);
        assert!(elapsed <= CLICK_OBSERVATION);
    }

    /// Watch where every read takes `cost` on the fake clock.
    fn run_costly_watch(
        cost: Duration,
        read: impl Fn(Duration) -> Option<ClickEvidence>,
    ) -> (Option<ClickEvidence>, Duration) {
        let start = Instant::now();
        let clock = FakeClock {
            now: Cell::new(start),
            sleeps: RefCell::new(Vec::new()),
        };
        let found = watch_for_change(ObservationScope::Watch, start, &clock, || {
            clock.now.set(clock.now.get() + cost);
            read(clock.now.get() - start)
        });
        (found, clock.now.get() - start)
    }

    #[test]
    fn a_confirming_read_that_returns_after_the_deadline_does_not_count() {
        // 7 ms reads: the change is first read at 58 ms, and its second read
        // returns at 65 ms, past the 60 ms deadline.
        let (found, elapsed) = run_costly_watch(Duration::from_millis(7), |elapsed| {
            (elapsed >= Duration::from_millis(50)).then_some(ClickEvidence::Selected)
        });
        assert_eq!(found, None);
        assert!(
            elapsed <= CLICK_OBSERVATION + Duration::from_millis(7),
            "{elapsed:?}"
        );
        // Both reads inside the deadline confirm.
        let (found, _) = run_costly_watch(Duration::from_millis(6), |elapsed| {
            (elapsed >= Duration::from_millis(40)).then_some(ClickEvidence::Selected)
        });
        assert_eq!(found, Some(ClickEvidence::Selected));
    }

    #[test]
    fn focus_confirms_a_text_click_only_as_a_change_with_no_input() {
        assert_eq!(
            text_focus_evidence(Some(false), true),
            Some(ClickEvidence::Focused)
        );
        assert_eq!(
            text_focus_evidence(Some(true), true),
            None,
            "already focused"
        );
        assert_eq!(text_focus_evidence(None, true), None, "unreadable baseline");
        assert_eq!(
            text_focus_evidence(Some(false), false),
            None,
            "input meanwhile"
        );
    }

    #[test]
    fn a_plain_click_on_a_selected_row_is_not_watched() {
        assert_eq!(
            selection_fallback_scope(true, false),
            ObservationScope::Nothing
        );
        assert_eq!(
            selection_fallback_scope(false, false),
            ObservationScope::Watch
        );
        assert_eq!(
            selection_fallback_scope(true, true),
            ObservationScope::Watch
        );
    }

    #[test]
    fn a_first_read_that_returns_after_the_deadline_ends_the_watch() {
        // 27 ms reads: the second read starts at 37 ms and returns at 64 ms,
        // past the deadline, showing a change. No confirming read follows.
        let reads = Cell::new(0);
        let (found, elapsed) = run_costly_watch(Duration::from_millis(27), |elapsed| {
            reads.set(reads.get() + 1);
            (elapsed >= Duration::from_millis(40)).then_some(ClickEvidence::Selected)
        });
        assert_eq!(found, None);
        assert_eq!(reads.get(), 2);
        assert_eq!(elapsed, Duration::from_millis(64));
    }

    #[test]
    fn an_unchanged_watch_stops_inside_the_click_budget_and_late_changes_do_not_count() {
        // Point clicks have 100 ms in all; the read-back takes well under it.
        assert!(CLICK_OBSERVATION < Duration::from_millis(100));
        let (found, _, elapsed, sleeps) = run_watch(ObservationScope::Watch, |_| None);
        assert_eq!(found, None);
        assert_eq!(
            elapsed, CLICK_OBSERVATION,
            "the last read is at the deadline"
        );
        assert!(sleeps.iter().all(|sleep| *sleep <= CLICK_OBSERVATION_POLL));
        let (found, _, _, _) = run_watch(ObservationScope::Watch, |elapsed| {
            (elapsed > CLICK_OBSERVATION).then_some(ClickEvidence::Selected)
        });
        assert_eq!(found, None);
    }

    #[test]
    fn a_sheet_button_watch_waits_for_the_sheet_window_up_to_its_own_bound() {
        let started = std::time::Instant::now();
        let pressed = started + Duration::from_millis(450);
        // Slow preparation: the sheet is watched from the press, not from
        // the reads before it.
        assert_eq!(
            observation_start(ObservationScope::WatchSheet, started, None, Some(pressed)),
            pressed
        );
        // Other probes keep counting from dispatch, and a pointer post's end
        // still wins.
        assert_eq!(
            observation_start(ObservationScope::Watch, started, None, Some(pressed)),
            started
        );
        let posted = started + Duration::from_millis(30);
        assert_eq!(
            observation_start(
                ObservationScope::WatchSheet,
                started,
                Some(posted),
                Some(pressed)
            ),
            posted
        );
        assert_eq!(
            observation_start(ObservationScope::WatchSheet, started, None, None),
            started
        );
        use super::super::sheet_close::SHEET_CLOSE_OBSERVATION;
        let late = CLICK_OBSERVATION + Duration::from_millis(40);
        let (found, _, elapsed, _) = run_watch(ObservationScope::WatchSheet, |elapsed| {
            (elapsed >= late).then_some(ClickEvidence::SheetClosed)
        });
        assert_eq!(found, Some(ClickEvidence::SheetClosed));
        assert!(elapsed < SHEET_CLOSE_OBSERVATION, "{elapsed:?}");
        let (found, _, elapsed, _) = run_watch(ObservationScope::WatchSheet, |_| None);
        assert_eq!(found, None);
        assert_eq!(elapsed, SHEET_CLOSE_OBSERVATION);
        let (found, _, _, _) = run_watch(ObservationScope::WatchSheet, |elapsed| {
            (elapsed > SHEET_CLOSE_OBSERVATION).then_some(ClickEvidence::SheetClosed)
        });
        assert_eq!(found, None);
        assert_eq!(
            ClickEvidence::SheetClosed.kind(),
            cua_driver_core::action_record::EvidenceKind::WindowChange
        );
    }

    #[test]
    fn evidence_needs_known_idle_and_no_input_since_dispatch() {
        assert!(input_quiet(Some(5_000), Some(400), 350));
        assert!(
            !input_quiet(Some(5_000), Some(100), 350),
            "input after dispatch"
        );
        assert!(!input_quiet(None, Some(5_000), 350), "unknown before");
        assert!(!input_quiet(Some(5_000), None, 350), "unknown after");
    }

    #[test]
    fn selection_counts_only_a_retained_item_going_from_unselected_to_selected() {
        assert!(selection_transition_confirms(&[false], &[Some(true)]));
        assert!(
            !selection_transition_confirms(&[true], &[Some(true)]),
            "already selected"
        );
        assert!(!selection_transition_confirms(&[false], &[Some(false)]));
        assert!(
            !selection_transition_confirms(&[false], &[None]),
            "unreadable after"
        );
        // The write landed on an ancestor outside the snapshot: the
        // retained rows show no transition.
        assert!(!selection_transition_confirms(
            &[true, true],
            &[Some(true), Some(true)]
        ));
        assert!(selection_transition_confirms(
            &[true, false],
            &[Some(true), Some(true)]
        ));
        assert!(!selection_transition_confirms(&[], &[]));
    }

    #[test]
    fn a_selection_write_without_a_tied_transition_is_unverifiable() {
        let (text, _, evidence, _) =
            selection_write_outcome(false, "AXRow", (3, "AXCell", "a"), Some(-25204));
        assert!(evidence.is_none());
        assert!(text.contains("could not be tied to this click"), "{text}");
        assert!(text.contains("-25204"));
        let structured = ax_click_structured(false, false, evidence, false);
        assert_eq!(structured["effect"], "unverifiable");
        let (text, _, evidence, _) =
            selection_write_outcome(true, "AXRow", (3, "AXCell", "a"), None);
        assert_eq!(evidence, Some(ClickEvidence::Selected));
        assert!(text.starts_with('✅'));
    }

    #[test]
    fn evidence_maps_to_public_kinds_without_app_text() {
        use cua_driver_core::action_record::{
            ActionEffect, ActionTransport, ActualDelivery, EvidenceKind, RequestedDelivery,
        };
        for (evidence, kind) in [
            (ClickEvidence::Focused, EvidenceKind::AccessibilityReadback),
            (ClickEvidence::Selected, EvidenceKind::AccessibilityReadback),
            (
                ClickEvidence::Deselected,
                EvidenceKind::AccessibilityReadback,
            ),
            (
                ClickEvidence::TitleNamesTarget,
                EvidenceKind::AccessibilityReadback,
            ),
            (
                ClickEvidence::ToggleChanged,
                EvidenceKind::AccessibilityReadback,
            ),
        ] {
            assert_eq!(evidence.kind(), kind);
            let record = evidence.record(
                ActionTransport::MacosAxAction,
                RequestedDelivery::Background,
                ActualDelivery::Background,
                None,
            );
            assert_eq!(record.effect, ActionEffect::Confirmed);
            assert_eq!(record.evidence[0].detail, evidence.detail());
            let structured = ax_click_structured(false, false, Some(evidence), false);
            assert_eq!(structured["effect"], "confirmed");
            assert_eq!(structured["evidence"][0]["kind"], evidence.kind_name());
        }
    }

    #[test]
    fn a_px_ax_press_without_evidence_stays_unverifiable() {
        use cua_driver_core::action_record::ActionEffect;
        let hit = pointer_hit_record(
            Some("AXButton".into()),
            Some("All Clear".into()),
            Some("AllClear".into()),
        );
        let plain = px_ax_press_result("pressed", None, hit);
        let structured = plain.structured_content.as_ref().expect("structured");
        assert_eq!(structured["effect"], "unverifiable");
        assert_eq!(
            structured["hit"],
            serde_json::json!({"role": "AXButton", "label": "All Clear", "identifier": "AllClear"})
        );
        assert_eq!(
            plain.action_record.as_ref().map(|r| r.effect),
            Some(ActionEffect::Unverifiable)
        );
        let sidebar = px_ax_press_result("pressed", Some(ClickEvidence::TitleNamesTarget), None);
        let structured = sidebar.structured_content.as_ref().expect("structured");
        assert_eq!(structured["effect"], "confirmed");
        assert_eq!(structured["verified"], true);
        assert!(
            structured.get("hit").is_none(),
            "no hit reported, none published"
        );
        assert_eq!(
            sidebar.action_record.as_ref().map(|r| r.effect),
            Some(ActionEffect::Confirmed)
        );
    }

    #[test]
    fn a_pointer_hit_names_role_label_and_identifier_and_omits_blanks() {
        assert_eq!(
            pointer_hit_record(Some("AXButton".into()), Some(" ".into()), None),
            Some(serde_json::json!({"role": "AXButton"}))
        );
        assert_eq!(pointer_hit_record(None, Some(String::new()), None), None);
    }
}

#[cfg(test)]
mod finder_title_tests {
    use super::{title_names_target, window_title_name};

    #[test]
    fn a_title_already_naming_the_item_is_not_probed() {
        assert!(!super::title_can_come_to_name("Downloads", "downloads"));
        assert!(!super::title_can_come_to_name(
            "\u{2068}Desktop\u{2069} — Local",
            "Desktop"
        ));
        assert!(super::title_can_come_to_name("Recents", "Downloads"));
    }

    #[test]
    fn finder_location_titles_name_their_sidebar_item() {
        assert_eq!(
            window_title_name("\u{2068}Desktop\u{2069} — Local"),
            "desktop"
        );
        assert!(title_names_target(
            "Recents",
            "\u{2068}Desktop\u{2069} — Local",
            "Desktop"
        ));
        assert!(title_names_target(
            "cua_400f1_wp2_finder",
            "BetaFolder",
            "BetaFolder"
        ));
        assert!(
            !title_names_target(
                "Desktop — Local",
                "\u{2068}Desktop\u{2069} — Local",
                "Desktop"
            ),
            "unchanged"
        );
        assert!(
            !title_names_target("Recents", "Downloads — Local", "Desktop"),
            "another location"
        );
    }
}

#[cfg(test)]
mod checked_pointer_press_tests {
    use super::super::actionability::{Scope, ScopeReader};
    use super::*;
    use cua_driver_core::action_record::ActionEffect;
    use cua_driver_core::actionability::{
        Clock, Evidence, Hit, Intent, Occluder, Point, Policy, Rect, StabilitySampler, Verdict,
    };
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use UnadvertisedPressRoute::{CheckedPointer, Existing};

    /// A plain background left press, as the element branch resolves it.
    fn press(modifiers: &[&str]) -> PressRequest {
        PressRequest {
            effective_action: "press".into(),
            resolved_action: "AXPress".into(),
            button: "left".into(),
            modifiers: modifiers.iter().map(|m| (*m).to_owned()).collect(),
            foreground: false,
            selection_container: false,
        }
    }

    /// The three reads the route makes, as an app answers them, with the
    /// reads it was asked for.
    struct Element {
        actions: Evidence<Vec<String>>,
        role: Evidence<String>,
        subrole: Evidence<String>,
        reads: Vec<&'static str>,
    }
    impl PressFactsReader for Element {
        type Element = u8;
        fn actions(&mut self, _: u8) -> Evidence<Vec<String>> {
            self.reads.push("actions");
            self.actions.clone()
        }
        fn role(&mut self, _: u8) -> Evidence<String> {
            self.reads.push("role");
            self.role.clone()
        }
        fn subrole(&mut self, _: u8) -> Evidence<String> {
            self.reads.push("subrole");
            self.subrole.clone()
        }
    }

    fn element(role: &str, actions: &[&str]) -> Element {
        Element {
            actions: Evidence::Known(actions.iter().map(|a| (*a).to_owned()).collect()),
            role: Evidence::Known(role.to_owned()),
            subrole: Evidence::Absent,
            reads: Vec::new(),
        }
    }

    /// The route through the same function the element branch calls.
    fn route(request: &PressRequest, mut element: Element) -> UnadvertisedPressRoute {
        unadvertised_press_route(request, &mut element, 0)
    }

    #[test]
    fn checked_pointer_press_routes_a_plain_background_button_press() {
        for actions in [
            &[][..],
            &["AXShowMenu"][..],
            &["AXScrollToVisible", "AXShowMenu"][..],
        ] {
            assert_eq!(
                route(&press(&[]), element("AXButton", actions)),
                CheckedPointer,
                "{actions:?}"
            );
        }
        let mut toolbar = element("AXButton", &[]);
        toolbar.subrole = Evidence::Known("AXToolbarButton".into());
        assert_eq!(route(&press(&[]), toolbar), CheckedPointer);
    }

    #[test]
    fn checked_pointer_press_keeps_the_selection_route() {
        let request = PressRequest {
            selection_container: true,
            ..press(&[])
        };
        assert_eq!(route(&request, element("AXButton", &[])), Existing);
    }

    #[test]
    fn checked_pointer_press_keeps_an_advertised_or_unknown_press() {
        for actions in [&["AXPress"][..], &["AXShowMenu", "AXPress"][..]] {
            assert_eq!(
                route(&press(&[]), element("AXButton", actions)),
                Existing,
                "{actions:?}"
            );
        }
        for actions in [
            Evidence::Unknown("AX error -25204".into()),
            Evidence::Absent,
        ] {
            let mut button = element("AXButton", &[]);
            button.actions = actions;
            assert_eq!(route(&press(&[]), button), Existing);
        }
    }

    #[test]
    fn checked_pointer_press_excludes_inputs_modifiers_and_other_roles() {
        // Text inputs (a file-name cell is an AXTextField naming a file),
        // secure fields and every role with its own route keep it.
        for role in [
            "AXTextField",
            "AXTextArea",
            "AXSearchField",
            "AXSecureTextField",
            "AXComboBox",
            "AXRow",
            "AXCell",
            "AXLink",
            "AXMenuItem",
            "AXStaticText",
            "AXPopUpButton",
            "AXMenuButton",
            "AXRadioButton",
            "AXCheckBox",
            "AXDisclosureTriangle",
            "AXGroup",
        ] {
            assert_eq!(route(&press(&[]), element(role, &[])), Existing, "{role}");
        }
        for subrole in [
            "AXSecureTextField",
            "AXCloseButton",
            "AXMinimizeButton",
            "AXZoomButton",
            "AXFullScreenButton",
        ] {
            let mut button = element("AXButton", &[]);
            button.subrole = Evidence::Known(subrole.into());
            assert_eq!(route(&press(&[]), button), Existing, "{subrole}");
        }
        for (role, subrole) in [
            (
                Evidence::Unknown("AX error -25204".into()),
                Evidence::Absent,
            ),
            (Evidence::Absent, Evidence::Absent),
            (
                Evidence::Known("AXButton".into()),
                Evidence::Unknown("AX error -25204".into()),
            ),
        ] {
            let unproven = Element {
                role,
                subrole,
                ..element("AXButton", &[])
            };
            assert_eq!(route(&press(&[]), unproven), Existing);
        }
        for request in [
            press(&["cmd"]),
            PressRequest {
                foreground: true,
                ..press(&[])
            },
            PressRequest {
                button: "right".into(),
                ..press(&[])
            },
            PressRequest {
                button: "middle".into(),
                ..press(&[])
            },
            PressRequest {
                effective_action: "show_menu".into(),
                resolved_action: "AXShowMenu".into(),
                ..press(&[])
            },
            PressRequest {
                effective_action: "open".into(),
                resolved_action: "AXOpen".into(),
                ..press(&[])
            },
            PressRequest {
                resolved_action: "AXOpen".into(),
                ..press(&[])
            },
        ] {
            assert_eq!(route(&request, element("AXButton", &[])), Existing);
        }
    }

    #[test]
    fn checked_pointer_press_reads_only_what_the_decision_needs() {
        let reads = |request: &PressRequest, mut element: Element| {
            unadvertised_press_route(request, &mut element, 0);
            element.reads
        };
        // The request alone settles it: nothing is read from the app.
        for request in [
            press(&["cmd"]),
            PressRequest {
                foreground: true,
                ..press(&[])
            },
            PressRequest {
                selection_container: true,
                ..press(&[])
            },
            PressRequest {
                effective_action: "show_menu".into(),
                resolved_action: "AXShowMenu".into(),
                ..press(&[])
            },
        ] {
            assert!(reads(&request, element("AXButton", &[])).is_empty());
        }
        // A listed AXPress ends it after the action list; another role
        // after the role.
        assert_eq!(
            reads(&press(&[]), element("AXButton", &["AXPress"])),
            ["actions"]
        );
        assert_eq!(
            reads(&press(&[]), element("AXTextField", &[])),
            ["actions", "role"]
        );
        assert_eq!(
            reads(&press(&[]), element("AXButton", &[])),
            ["actions", "role", "subrole"]
        );
        // A selection stop for any other reason reads nothing.
        let mut button = element("AXButton", &[]);
        assert!(!selection_limit_allows_pointer(
            "AXPress capability is unknown",
            &press(&[]),
            &mut button,
            0
        ));
        assert!(button.reads.is_empty());
    }

    // ── The background pointer battery ─────────────────────────────────

    const FRAME: Rect = Rect {
        x: 100.0,
        y: 100.0,
        width: 50.0,
        height: 20.0,
    };

    /// A button as the actionability reader sees it.
    struct Button {
        enabled: Evidence<bool>,
        frame: Evidence<Rect>,
        /// Every frame read finds it somewhere else.
        moving: bool,
        frame_reads: usize,
    }
    impl Button {
        fn plain() -> Self {
            Self {
                enabled: Evidence::Known(true),
                frame: Evidence::Known(FRAME),
                moving: false,
                frame_reads: 0,
            }
        }
    }
    impl crate::ax::actionability::Reader for Button {
        type Element = u8;
        fn boolean(&mut self, _: u8, attribute: &str) -> Evidence<bool> {
            if attribute == "AXEnabled" {
                self.enabled.clone()
            } else {
                Evidence::Absent
            }
        }
        fn string(&mut self, _: u8, attribute: &str) -> Evidence<String> {
            // The native reader reads nothing else.
            assert_eq!(attribute, "AXRole");
            Evidence::Known("AXButton".into())
        }
        fn actions(&mut self, _: u8) -> Evidence<Vec<String>> {
            Evidence::Known(Vec::new())
        }
        fn frame(&mut self, _: u8) -> Evidence<Rect> {
            self.frame_reads += 1;
            match &self.frame {
                Evidence::Known(rect) if self.moving => Evidence::Known(Rect {
                    x: rect.x + self.frame_reads as f64 * 10.0,
                    ..*rect
                }),
                other => other.clone(),
            }
        }
        fn settable(&mut self, _: u8, _: &str) -> Evidence<bool> {
            Evidence::Known(false)
        }
    }

    /// The button's window, answering for its own app-rooted hit test.
    struct Window {
        visible: Evidence<bool>,
        hit: Hit,
    }
    impl Window {
        fn clear() -> Self {
            Self {
                visible: Evidence::Known(true),
                hit: Hit::ReachesTarget,
            }
        }
    }
    impl ScopeReader<u8> for Window {
        fn window_visible(&mut self, _: u8, _: u8, _: Scope) -> Evidence<bool> {
            self.visible.clone()
        }
        fn visible(&mut self, _: u8, _: u8, _: Scope) -> Evidence<bool> {
            self.visible.clone()
        }
        fn offscreen(&mut self, _: u8, _: u8, _: Scope) -> Evidence<bool> {
            Evidence::Known(false)
        }
        fn hit(&mut self, _: u8, _: u8, scope: Scope, _: Point) -> Hit {
            assert_eq!(scope, Scope::WindowInternal, "window-internal hits only");
            self.hit.clone()
        }
    }

    fn other_window() -> Hit {
        Hit::Occluded(Occluder {
            role: Some("AXWindow".into()),
            name: None,
            bounds: None,
        })
    }

    #[derive(Default)]
    struct ManualClock(Mutex<Duration>);
    impl ManualClock {
        fn at(&self, ms: u64) {
            *self.0.lock().unwrap() = Duration::from_millis(ms);
        }
    }
    impl Clock for ManualClock {
        fn now(&self) -> Duration {
            *self.0.lock().unwrap()
        }
        fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            *self.0.lock().unwrap() += duration;
            Box::pin(async {})
        }
    }

    fn verdicts(button: &mut Button, window: &mut Window, at_ms: &[u64]) -> Vec<Verdict> {
        let clock = ManualClock::default();
        let mut stability = StabilitySampler::default();
        at_ms
            .iter()
            .map(|ms| {
                clock.at(*ms);
                sample_background_click(1_u8, 2_u8, button, window, &clock, &mut stability).verdict
            })
            .collect()
    }

    #[test]
    fn web_area_checked_pointer_accepts_non_interactive_descendant_and_enclosing_ancestor() {
        use cua_driver_core::actionability::{Hit, Point, Rect};
        use std::collections::HashMap;

        struct FakeInspector {
            parents: HashMap<u32, u32>,
            windows: HashMap<u32, u32>,
            roles: HashMap<u32, &'static str>,
            frames: HashMap<u32, Rect>,
            hit: Option<u32>,
        }

        impl super::WebAreaHitInspector for FakeInspector {
            type Node = u32;
            fn same(&mut self, a: &u32, b: &u32) -> bool {
                a == b
            }
            fn parent(&mut self, node: &u32) -> Option<u32> {
                self.parents.get(node).copied()
            }
            fn window(&mut self, node: &u32) -> Option<u32> {
                self.windows.get(node).copied()
            }
            fn role(&mut self, node: &u32) -> Option<String> {
                self.roles.get(node).map(|r| (*r).to_owned())
            }
            fn frame(&mut self, node: &u32) -> Option<Rect> {
                self.frames.get(node).copied()
            }
            fn hit_at(&mut self, _: Point) -> Option<u32> {
                self.hit
            }
        }

        let rect = Rect {
            x: 10.0,
            y: 10.0,
            width: 100.0,
            height: 30.0,
        };
        let point = Point { x: 50.0, y: 25.0 };

        // Build a deep Electron DOM (> 32 hops):
        // window(1) <- web_area(2) <- groups(3..=40) <- button(41) <- span(42) / nested_btn(43)
        // plus sibling_btn(50) under group(40) and foreign_btn(60) in window(99).
        let mut parents = HashMap::new();
        let mut windows = HashMap::new();
        let mut roles = HashMap::new();
        let mut frames = HashMap::new();
        roles.insert(1, "AXWindow");
        windows.insert(1, 1);
        frames.insert(1, rect);
        parents.insert(2, 1);
        windows.insert(2, 1);
        roles.insert(2, "AXWebArea");
        frames.insert(2, rect);
        for id in 3..=40 {
            parents.insert(id, id - 1);
            windows.insert(id, 1);
            roles.insert(id, "AXGroup");
            frames.insert(id, rect);
        }
        parents.insert(41, 40);
        windows.insert(41, 1);
        roles.insert(41, "AXButton");
        frames.insert(41, rect);
        parents.insert(42, 41);
        windows.insert(42, 1);
        roles.insert(42, "AXStaticText");
        frames.insert(42, rect);
        parents.insert(43, 41);
        windows.insert(43, 1);
        roles.insert(43, "AXButton");
        frames.insert(43, rect);
        parents.insert(50, 40);
        windows.insert(50, 1);
        roles.insert(50, "AXButton");
        frames.insert(50, rect);
        parents.insert(60, 99);
        windows.insert(60, 99);
        roles.insert(60, "AXButton");
        frames.insert(60, rect);

        let mut inspector = FakeInspector {
            parents,
            windows,
            roles,
            frames,
            hit: Some(42),
        };

        // 1. Non-interactive label child inside deep Electron AXButton passes.
        assert_eq!(
            super::web_area_pointer_hit(&mut inspector, &41, &1, point),
            Hit::ReachesTarget
        );

        // 2. Enclosing wrapper AXGroup or AXWebArea ancestor passes.
        inspector.hit = Some(40);
        assert_eq!(
            super::web_area_pointer_hit(&mut inspector, &41, &1, point),
            Hit::ReachesTarget
        );
        inspector.hit = Some(2);
        assert_eq!(
            super::web_area_pointer_hit(&mut inspector, &41, &1, point),
            Hit::ReachesTarget
        );

        // 3. Deep clipping succeeds past 32 hops inside AXWebArea.
        let (in_web, _, clip) = super::inspect_web_area_ancestry(&mut inspector, &41, &1);
        assert!(in_web);
        assert_eq!(clip, Some(rect));

        // 4. Nested distinct interactive child (e.g. Delete AXButton) is occluded.
        inspector.hit = Some(43);
        assert!(matches!(
            super::web_area_pointer_hit(&mut inspector, &41, &1, point),
            Hit::Occluded(_)
        ));

        // 5. Sibling AXButton in same container is occluded.
        inspector.hit = Some(50);
        assert!(matches!(
            super::web_area_pointer_hit(&mut inspector, &41, &1, point),
            Hit::Occluded(_)
        ));

        // 6. Element in another window is occluded.
        inspector.hit = Some(60);
        assert!(matches!(
            super::web_area_pointer_hit(&mut inspector, &41, &1, point),
            Hit::Occluded(_)
        ));

        // 7. Non-web native button (no AXWebArea ancestor) returns Unknown so
        // native ScopeReader semantics stay unchanged.
        inspector.roles.insert(2, "AXGroup");
        inspector.hit = Some(40);
        assert_eq!(
            super::web_area_pointer_hit(&mut inspector, &41, &1, point),
            Hit::Unknown
        );
    }

    #[test]
    fn a_child_the_hover_reveals_does_not_take_the_click() {
        let (label, delete_button) = ("card label", "delete button");
        let same = |a: &&str, b: &&str| a == b;
        assert!(super::hit_unchanged(&label, Some(label), same));
        assert!(!super::hit_unchanged(&label, Some(delete_button), same));
        assert!(!super::hit_unchanged(&label, None, same));
    }

    #[test]
    fn only_an_unadvertised_press_on_a_hollow_surface_is_replaced() {
        let unadvertised = vec!["AXShowMenu".to_owned(), "AXScrollToVisible".to_owned()];
        let advertised = vec!["AXPress".to_owned(), "AXShowMenu".to_owned()];
        assert!(super::press_is_hollow(&unadvertised, || true));
        assert!(!super::press_is_hollow(&unadvertised, || false));
        assert!(!super::press_is_hollow(&advertised, || panic!(
            "probed an advertised press"
        )));
    }

    #[test]
    fn middle_click_result_reports_dispatch_without_verifying_focus_or_effect() {
        for (delivery, path, label) in [
            (
                super::MiddleClickDelivery::BackgroundCgEvent,
                "cgevent",
                "background CGEvent",
            ),
            (
                super::MiddleClickDelivery::ForegroundAssistedCgEvent,
                "cgevent_fg",
                "CGEvent with foreground assist; activation not verified",
            ),
            (
                super::MiddleClickDelivery::ForegroundHid,
                "cgevent_fg",
                "foreground HID",
            ),
        ] {
            let result = super::middle_click_result(42, 7, delivery);
            let structured = result.structured_content.as_ref().expect("delivery facts");
            assert_eq!(structured["path"], path);
            assert_eq!(structured["verified"], false);
            assert_eq!(structured["effect"], "unverifiable");
            let serialized = serde_json::to_value(&result).expect("serializable tool result");
            let text = serialized["content"][0]["text"]
                .as_str()
                .expect("text result");
            assert!(text.contains("pid 42 at element [7]"));
            assert!(text.contains(label));
            assert!(text.contains("not driver-verified"));
            assert_eq!(result.is_error, None);
        }
    }

    #[test]
    fn only_a_window_open_before_the_press_counts_as_closed_by_it() {
        assert!(super::press_closed_its_window(true, || true));
        assert!(!super::press_closed_its_window(true, || false));
        assert!(!super::press_closed_its_window(false, || panic!(
            "a window missing before the press must not be polled"
        )));
    }

    #[test]
    fn a_hidden_window_is_still_open_and_only_a_missing_one_is_closed() {
        let open = crate::windows::WindowDescription {
            window_id: 7,
            pid: 42,
            app_name: "App".into(),
            title: "Open".into(),
            bounds: crate::windows::WindowBounds {
                x: 0.,
                y: 0.,
                width: 400.,
                height: 300.,
            },
            layer: 8,
            is_on_screen: true,
            alpha: 1.0,
        };
        assert!(!super::window_closed(Some(&open)));
        let ordered_out = crate::windows::WindowDescription {
            is_on_screen: false,
            ..open.clone()
        };
        assert!(!super::window_closed(Some(&ordered_out)));
        let transparent = crate::windows::WindowDescription {
            is_on_screen: false,
            alpha: 0.0,
            ..open
        };
        assert!(!super::window_closed(Some(&transparent)));
        assert!(super::window_closed(None));
    }

    #[test]
    fn a_window_that_closes_late_still_counts_and_one_that_stays_does_not() {
        let tick = std::time::Duration::from_millis(1);
        let mut reads = 0;
        assert!(super::window_closes_within(
            || {
                reads += 1;
                reads < 3
            },
            std::time::Duration::from_millis(200),
            tick,
        ));
        assert!(!super::window_closes_within(
            || true,
            std::time::Duration::from_millis(5),
            tick
        ));
    }
    #[test]
    fn checked_pointer_press_battery_passes_a_stable_visible_button_without_axpress() {
        let verdicts = verdicts(&mut Button::plain(), &mut Window::clear(), &[0, 17, 34]);
        assert!(
            verdicts[..2]
                .iter()
                .all(|verdict| matches!(verdict, Verdict::Transient { .. })),
            "{verdicts:?}"
        );
        assert_eq!(verdicts[2], Verdict::Pass);
        // The semantic battery the base runs refuses the same button.
        let facts = super::super::actionability::Adapter::new(1_u8, 2_u8, Scope::WindowInternal)
            .semantic_facts(
                &mut Button::plain(),
                &mut Window::clear(),
                &ManualClock::default(),
            );
        assert!(matches!(
            super::super::actionability::evaluate(Intent::Click, Policy::headless(), &facts)
                .verdict,
            Verdict::Terminal {
                code: "policy_denied",
                ..
            }
        ));
    }

    #[test]
    fn checked_pointer_press_battery_refuses_unproven_targets() {
        let cases = [
            (
                "missing frame",
                Button {
                    frame: Evidence::Absent,
                    ..Button::plain()
                },
                Window::clear(),
            ),
            (
                "moving frame",
                Button {
                    moving: true,
                    ..Button::plain()
                },
                Window::clear(),
            ),
            (
                "hit in another window or on another element",
                Button::plain(),
                Window {
                    hit: other_window(),
                    ..Window::clear()
                },
            ),
            (
                "unknown hit",
                Button::plain(),
                Window {
                    hit: Hit::Unknown,
                    ..Window::clear()
                },
            ),
            (
                "hidden or minimized window",
                Button::plain(),
                Window {
                    visible: Evidence::Known(false),
                    ..Window::clear()
                },
            ),
            (
                "disabled",
                Button {
                    enabled: Evidence::Known(false),
                    ..Button::plain()
                },
                Window::clear(),
            ),
        ];
        for (case, mut button, mut window) in cases {
            let verdicts = verdicts(&mut button, &mut window, &[0, 17, 34, 51, 68, 1000]);
            assert!(!verdicts.contains(&Verdict::Pass), "{case}: {verdicts:?}");
        }
    }

    // ── Battery, then exactly one delivery ─────────────────────────────

    /// A clock on tokio's paused time: waits advance only when nothing runs.
    struct PausedClock(tokio::time::Instant);
    impl Clock for PausedClock {
        fn now(&self) -> Duration {
            self.0.elapsed()
        }
        fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(tokio::time::sleep(duration))
        }
    }

    fn delivered_click() -> ToolResult {
        use super::super::element_pointer::{ElementPoint, Performed, PointerClicks};
        let point = ElementPoint {
            screen: (125.0, 110.0),
            window_local: (125.0, 110.0),
        };
        super::super::element_pointer::performed_result(
            3,
            7,
            1,
            false,
            &Performed::Clicks(PointerClicks {
                point,
                primer: true,
            }),
            "",
        )
    }

    async fn press_through_battery(button: Button, window: Window) -> (ToolResult, usize) {
        let deliveries = Arc::new(AtomicUsize::new(0));
        let counted = deliveries.clone();
        let readers = Mutex::new((button, window));
        let result = checked_pointer_press(
            Arc::new(PausedClock(tokio::time::Instant::now())),
            cua_driver_core::actionability::DEFAULT_BUDGET,
            (),
            move |stability: &mut StabilitySampler, clock: &PausedClock| {
                let mut readers = readers.lock().unwrap();
                let (button, window) = &mut *readers;
                sample_background_click(1_u8, 2_u8, button, window, clock, stability)
            },
            |()| async move {
                counted.fetch_add(1, Ordering::SeqCst);
                delivered_click()
            },
        )
        .await;
        (result, deliveries.load(Ordering::SeqCst))
    }

    #[tokio::test(start_paused = true)]
    async fn checked_pointer_press_delivers_only_after_the_battery() {
        let (result, deliveries) = press_through_battery(Button::plain(), Window::clear()).await;
        assert_eq!(deliveries, 1);
        let structured = result.structured_content.clone().unwrap();
        assert_eq!(structured["effect"], "unverifiable");
        assert_eq!(structured["verified"], false);
        assert_eq!(structured["clicks_posted"], 1);
        assert_eq!(structured["note"], "Element click used the pointer route.");
        assert_eq!(
            result.action_record.as_ref().map(|record| record.effect),
            Some(ActionEffect::Unverifiable)
        );

        for (case, button, window) in [
            (
                "hit in another window",
                Button::plain(),
                Window {
                    hit: other_window(),
                    ..Window::clear()
                },
            ),
            (
                "frame never settles",
                Button {
                    moving: true,
                    ..Button::plain()
                },
                Window::clear(),
            ),
        ] {
            let (result, deliveries) = press_through_battery(button, window).await;
            assert_eq!(deliveries, 0, "{case}");
            let structured = result.structured_content.clone().unwrap();
            assert_eq!(structured["code"], "element_not_actionable", "{case}");
            assert_eq!(structured["effect"], "refused", "{case}");
            assert_eq!(structured["note"], "Element click used the pointer route.");
            assert_eq!(
                result.disposition,
                Some(cua_driver_contract::ErrorDisposition::NOT_DELIVERED),
                "{case}"
            );
        }
    }

    // ── A selection search that stops at its ancestor limit ────────────

    /// An AX chain for the selection search: element 0 is the target and
    /// each element's parent is the next one.
    struct Chain {
        roles: Vec<&'static str>,
        failing_parent: Option<usize>,
    }
    impl crate::input::ax_actions::SelectionEvidenceReader for Chain {
        type Element = usize;
        fn role(&mut self, element: &usize) -> Evidence<String> {
            self.roles
                .get(*element)
                .map_or(Evidence::Absent, |role| Evidence::Known((*role).into()))
        }
        fn parent(&mut self, element: &usize) -> Evidence<usize> {
            if self.failing_parent == Some(*element) {
                return Evidence::Unknown("AX error -25204".into());
            }
            if element + 1 < self.roles.len() {
                Evidence::Known(element + 1)
            } else {
                Evidence::Absent
            }
        }
        fn selected(&mut self, _: &usize) -> Evidence<bool> {
            Evidence::Absent
        }
    }

    /// A button ten groups below its window.
    fn deep_button(failing_parent: Option<usize>) -> Chain {
        let mut roles = vec!["AXButton"];
        roles.extend(std::iter::repeat_n("AXGroup", 10));
        roles.extend(["AXWindow", "AXApplication"]);
        Chain {
            roles,
            failing_parent,
        }
    }

    fn selection_stop(chain: Chain) -> String {
        match crate::input::ax_actions::discover_selection_with(chain, 0) {
            crate::input::ax_actions::SelectionDiscovery::Unknown(reason) => reason,
            _ => panic!("the selection search settles nothing for a deep chain"),
        }
    }

    #[test]
    fn checked_pointer_press_takes_a_deep_button_past_the_selection_limit() {
        let reason = selection_stop(deep_button(None));
        assert_eq!(reason, SELECTION_ANCESTOR_LIMIT);
        assert!(selection_limit_allows_pointer(
            &reason,
            &press(&[]),
            &mut element("AXButton", &[]),
            0
        ));
    }

    #[test]
    fn checked_pointer_press_keeps_other_selection_uncertainty_refused() {
        let limit = selection_stop(deep_button(None));
        let allows = |reason: &str, request: &PressRequest, mut element: Element| {
            selection_limit_allows_pointer(reason, request, &mut element, 0)
        };
        for role in [
            "AXTextField",
            "AXSecureTextField",
            "AXRow",
            "AXStaticText",
            "AXPopUpButton",
        ] {
            assert!(!allows(&limit, &press(&[]), element(role, &[])), "{role}");
        }
        assert!(!allows(
            &limit,
            &press(&[]),
            element("AXButton", &["AXPress"])
        ));
        let mut unknown_actions = element("AXButton", &[]);
        unknown_actions.actions = Evidence::Unknown("AX error -25204".into());
        assert!(!allows(&limit, &press(&[]), unknown_actions));
        let mut unknown_subrole = element("AXButton", &[]);
        unknown_subrole.subrole = Evidence::Unknown("AX error -25204".into());
        assert!(!allows(&limit, &press(&[]), unknown_subrole));
        assert!(!allows(&limit, &press(&["cmd"]), element("AXButton", &[])));
        let foreground = PressRequest {
            foreground: true,
            ..press(&[])
        };
        assert!(!allows(&limit, &foreground, element("AXButton", &[])));

        let failed_parent = selection_stop(deep_button(Some(2)));
        assert_ne!(failed_parent, SELECTION_ANCESTOR_LIMIT);
        for reason in [
            "AXPress capability is unknown".to_owned(),
            "AXRole unavailable".to_owned(),
            failed_parent,
            crate::input::ax_actions::disabled_action_refusal("AXPress", false).to_string(),
        ] {
            assert!(
                !allows(&reason, &press(&[]), element("AXButton", &[])),
                "{reason}"
            );
        }
    }

    #[test]
    fn checked_pointer_press_returns_the_deferred_refusal_for_any_other_route() {
        let deferred = || {
            super::super::pre_dispatch_refusal(
                "action_unavailable",
                format!("selection target is unknown: {SELECTION_ANCESTOR_LIMIT}"),
            )
        };
        match press_fallback_step(Existing, Some(deferred())) {
            PressFallbackStep::Refuse(result) => {
                let structured = result.structured_content.unwrap();
                assert_eq!(structured["code"], "action_unavailable");
                assert_eq!(structured["dispatched"], false);
            }
            _ => panic!("a deferred selection refusal is returned unchanged"),
        }
        assert!(matches!(
            press_fallback_step(CheckedPointer, Some(deferred())),
            PressFallbackStep::Pointer
        ));
        assert!(matches!(
            press_fallback_step(Existing, None),
            PressFallbackStep::Continue
        ));
        assert!(matches!(
            press_fallback_step(CheckedPointer, None),
            PressFallbackStep::Pointer
        ));
    }

    #[tokio::test]
    async fn click_refuses_when_screen_is_locked() {
        let _locked = crate::lockscreen::fixture::ScreenLocked::start();
        let state = Arc::new(ToolState::new(false, false, None));
        let tool = ClickTool::new(state);
        let result = tool
            .invoke(serde_json::json!({"pid": 12345, "window_id": 1, "x": 10, "y": 10}))
            .await;
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], crate::lockscreen::SCREEN_LOCKED_CODE);
        assert_eq!(structured["effect_started"], false);
    }

    #[tokio::test]
    async fn click_refuses_restricted_save_panel_with_effect_started_false() {
        let _unlocked = crate::lockscreen::fixture::ScreenLocked::unlocked();
        let _panel = crate::save_panel::fixture::PanelShown::unreadable_folder().install();
        let state = Arc::new(ToolState::new(false, false, None));
        let tool = ClickTool::new(state);
        let result = tool
            .invoke(serde_json::json!({
                "pid": crate::save_panel::fixture::PANEL_PID,
                "window_id": 1,
                "x": 10,
                "y": 10,
                "count": 2
            }))
            .await;
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], crate::save_panel::SAVE_PANEL_RESTRICTED);
        assert_eq!(structured["refusal"]["category"], "panel_double_click");
        assert_eq!(structured["effect_started"], false);
    }

    #[test]
    fn macos_point_sensitive_hit_classifies_and_deduplicates_without_plaintext() {
        use cua_driver_core::snapshot_compaction::{
            attach_sensitive_field_event, SensitiveFieldTracker, SECURE_RULE_AX_SECURE_TEXT_FIELD,
        };

        let mut tracker = SensitiveFieldTracker::new();
        let secret_sentinel = "UltraSecretPassword!42";

        // First probe on secure field emits canonical rule.
        let first = observe_ax_sensitive_hit_with(
            || {
                Some(AxSensitiveHitFields {
                    role: Some("AXTextField".into()),
                    subrole: Some("AXSecureTextField".into()),
                    window_id: Some("101".into()),
                    element_id: Some("login-password".into()),
                })
            },
            &mut tracker,
        )
        .expect("secure text field must classify");
        assert_eq!(first.secure_rule, SECURE_RULE_AX_SECURE_TEXT_FIELD);
        assert!(first.emitted_event.is_some());

        let mut structured = serde_json::json!({ "effect": "unverifiable" });
        attach_sensitive_field_event(&mut structured, Some(&first));
        let serialized = serde_json::to_string(&structured).unwrap();
        assert!(!serialized.contains(secret_sentinel));
        assert_eq!(
            structured["sensitive_field_event"]["secure_rule"],
            SECURE_RULE_AX_SECURE_TEXT_FIELD
        );
        assert_eq!(structured["sensitive_field_event"]["window_id"], "101");
        assert_eq!(
            structured["sensitive_field_event"]["element_id"],
            "login-password"
        );

        // Repeat probe on same target deduplicates event emission while keeping classification.
        let repeat = observe_ax_sensitive_hit_with(
            || {
                Some(AxSensitiveHitFields {
                    role: Some("AXTextField".into()),
                    subrole: Some("AXSecureTextField".into()),
                    window_id: Some("101".into()),
                    element_id: Some("login-password".into()),
                })
            },
            &mut tracker,
        )
        .expect("repeat probe remains sensitive");
        assert!(repeat.emitted_event.is_none());

        // Different element emits a fresh event.
        let next_field = observe_ax_sensitive_hit_with(
            || {
                Some(AxSensitiveHitFields {
                    role: Some("AXSecureTextField".into()),
                    subrole: None,
                    window_id: Some("101".into()),
                    element_id: Some("confirm-password".into()),
                })
            },
            &mut tracker,
        )
        .expect("changed element classifies");
        assert_eq!(
            next_field
                .emitted_event
                .as_ref()
                .map(|event| event.element_id.as_str()),
            Some("confirm-password")
        );
    }
}
