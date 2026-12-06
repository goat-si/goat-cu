// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! AX action dispatch — the preferred click/interaction path for indexed elements.

use crate::ax::bindings::*;
use core_foundation::base::{CFEqual, CFRelease, CFRetain, CFTypeRef};
use cua_driver_core::mutation::WriteOutcome;

const MAX_SELECTION_ANCESTORS: usize = 8;

pub(crate) fn climb_limit(start_role: Option<&str>) -> usize {
    if start_role
        .is_none_or(|role| role.is_empty() || role == "AXUnknown" || is_item_boundary_role(role))
    {
        1
    } else {
        MAX_SELECTION_ANCESTORS
    }
}

fn is_selectable_container_role(role: &str) -> bool {
    matches!(role, "AXRow" | "AXCell" | "AXListItem" | "AXImage")
}

fn is_item_boundary_role(role: &str) -> bool {
    is_selectable_container_role(role) || role == "AXOutlineRow"
}

pub(crate) trait SelectionOps {
    type Element: Clone;
    fn role(&mut self, element: &Self::Element) -> Option<String>;
    fn parent(&mut self, element: &Self::Element) -> Option<Self::Element>;
    fn selected(&mut self, element: &Self::Element) -> Option<bool>;
    fn select(&mut self, element: &Self::Element) -> Result<(), AXError>;
    fn center(&mut self, element: &Self::Element) -> Option<(f64, f64)>;
}

pub(crate) struct SelectionElement(AXUIElementRef);
impl SelectionElement {
    pub(crate) unsafe fn retain(element: AXUIElementRef) -> Self {
        CFRetain(element as CFTypeRef);
        Self(element)
    }
    pub(crate) fn into_raw(self) -> AXUIElementRef {
        let ptr = self.0;
        std::mem::forget(self);
        ptr
    }
    pub(crate) fn as_ptr(&self) -> AXUIElementRef {
        self.0
    }
}
impl Clone for SelectionElement {
    fn clone(&self) -> Self {
        unsafe { Self::retain(self.0) }
    }
}
impl Drop for SelectionElement {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0 as CFTypeRef) }
    }
}

pub(crate) struct LiveSelectionOps;
impl SelectionOps for LiveSelectionOps {
    type Element = SelectionElement;
    fn role(&mut self, element: &Self::Element) -> Option<String> {
        unsafe { copy_string_attr(element.as_ptr(), "AXRole") }
    }
    fn parent(&mut self, element: &Self::Element) -> Option<Self::Element> {
        unsafe { copy_element_attr(element.0, "AXParent").map(SelectionElement) }
    }
    fn selected(&mut self, element: &Self::Element) -> Option<bool> {
        unsafe { copy_bool_attr(element.0, "AXSelected") }
    }
    fn select(&mut self, element: &Self::Element) -> Result<(), AXError> {
        let result = unsafe { set_bool_attr_true(element.0, "AXSelected") };
        if result == kAXErrorSuccess {
            Ok(())
        } else {
            Err(result)
        }
    }
    fn center(&mut self, element: &Self::Element) -> Option<(f64, f64)> {
        unsafe { element_screen_rect(element.0) }
            .map(|rect| (rect[0] + rect[2] / 2.0, rect[1] + rect[3] / 2.0))
    }
}

fn walk_selection<B: SelectionOps, T>(
    ops: &mut B,
    start: B::Element,
    mut visit: impl FnMut(&mut B, &B::Element, Option<&str>) -> std::ops::ControlFlow<T>,
) -> Option<T> {
    let mut current = start;
    let mut role = ops.role(&current);
    let limit = climb_limit(role.as_deref());
    let mut cell_parent_only = false;
    for step in 0..limit {
        if cell_parent_only && role.as_deref() != Some("AXRow") {
            break;
        }
        if let std::ops::ControlFlow::Break(value) = visit(ops, &current, role.as_deref()) {
            return Some(value);
        }
        let unknown = role
            .as_deref()
            .is_none_or(|r| r.is_empty() || r == "AXUnknown");
        let boundary = role.as_deref().is_some_and(is_item_boundary_role);
        if step + 1 == limit || unknown || cell_parent_only {
            break;
        }
        if boundary {
            if role.as_deref() != Some("AXCell") {
                break;
            }
            cell_parent_only = true;
        }
        current = ops.parent(&current)?;
        role = ops.role(&current);
    }
    None
}

fn selectable(role: Option<&str>) -> bool {
    role.is_some_and(is_selectable_container_role)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SelectAttempt {
    NotAttempted,
    WriteSentUnconfirmed(String, AXError, WriteOutcome),
    Confirmed(String, AXError, WriteOutcome),
}

pub(crate) fn select_with<B: SelectionOps>(ops: &mut B, start: B::Element) -> SelectAttempt {
    match selection_target_with(ops, start) {
        Some((role, item)) => select_target_with(ops, &item, role),
        None => SelectAttempt::NotAttempted,
    }
}

/// Write only to the retained item selected by `selection_target_with`.
pub(crate) fn select_target_with<B: SelectionOps>(
    ops: &mut B,
    item: &B::Element,
    role: String,
) -> SelectAttempt {
    let sent = ops.select(item);
    let error = match sent {
        Ok(()) => kAXErrorSuccess,
        Err(error) => error,
    };
    let outcome = crate::ax::write_outcome::native_write_outcome(
        crate::ax::write_outcome::NativeWriteKind::SetAttribute,
        true,
        &crate::ax::write_outcome::Settable::Unknown(kAXErrorFailure),
        error,
    );
    if outcome == WriteOutcome::Delivered && ops.selected(item) == Some(true) {
        SelectAttempt::Confirmed(role, error, outcome)
    } else {
        SelectAttempt::WriteSentUnconfirmed(role, error, outcome)
    }
}

pub(crate) fn selection_state_with<B: SelectionOps>(
    ops: &mut B,
    start: B::Element,
) -> Option<(String, bool)> {
    walk_selection(ops, start, |ops, item, role| {
        if selectable(role) {
            if let Some(selected) = ops.selected(item) {
                return std::ops::ControlFlow::Break((role.unwrap().to_owned(), selected));
            }
        }
        std::ops::ControlFlow::Continue(())
    })
}

pub(crate) fn selection_target_with<B: SelectionOps>(
    ops: &mut B,
    start: B::Element,
) -> Option<(String, B::Element)> {
    walk_selection(ops, start, |ops, item, role| {
        if selectable(role) && ops.selected(item).is_some() {
            std::ops::ControlFlow::Break((role.unwrap().to_owned(), item.clone()))
        } else {
            std::ops::ControlFlow::Continue(())
        }
    })
}

/// Selection traversal whose absence is distinguished from an incomplete AX read.
pub(crate) enum SelectionDiscovery<T> {
    Ready(T),
    Absent,
    Unknown(String),
}

pub(crate) trait SelectionEvidenceReader {
    type Element: Clone;
    fn role(&mut self, element: &Self::Element)
        -> cua_driver_core::actionability::Evidence<String>;
    fn parent(
        &mut self,
        element: &Self::Element,
    ) -> cua_driver_core::actionability::Evidence<Self::Element>;
    fn selected(
        &mut self,
        element: &Self::Element,
    ) -> cua_driver_core::actionability::Evidence<bool>;
}

struct NativeSelectionEvidence;
impl SelectionEvidenceReader for NativeSelectionEvidence {
    type Element = SelectionElement;
    fn role(
        &mut self,
        element: &Self::Element,
    ) -> cua_driver_core::actionability::Evidence<String> {
        use crate::ax::actionability::{NativeReader, Reader};
        NativeReader.string(element.as_ptr(), "AXRole")
    }
    fn parent(
        &mut self,
        element: &Self::Element,
    ) -> cua_driver_core::actionability::Evidence<Self::Element> {
        use core_foundation::{
            base::{CFGetTypeID, TCFType},
            string::CFString,
        };
        let attr = CFString::new("AXParent");
        let mut value: CFTypeRef = std::ptr::null();
        let code = unsafe {
            AXUIElementCopyAttributeValue(element.as_ptr(), attr.as_concrete_TypeRef(), &mut value)
        };
        let valid = !value.is_null() && unsafe { CFGetTypeID(value) == AXUIElementGetTypeID() };
        let evidence = crate::ax::actionability::classify_attribute(
            code,
            !value.is_null(),
            valid.then(|| unsafe { SelectionElement::retain(value as AXUIElementRef) }),
            "AXParent",
        );
        if !value.is_null() {
            unsafe { CFRelease(value) };
        }
        evidence
    }
    fn selected(
        &mut self,
        element: &Self::Element,
    ) -> cua_driver_core::actionability::Evidence<bool> {
        use crate::ax::actionability::{NativeReader, Reader};
        NativeReader.boolean(element.as_ptr(), "AXSelected")
    }
}

struct EvidenceSelectionOps<R> {
    reader: R,
    unknown: Option<String>,
    roles_read: usize,
    last_role: Option<String>,
    parent_read: bool,
}
impl<R> EvidenceSelectionOps<R> {
    fn record<T>(
        &mut self,
        evidence: cua_driver_core::actionability::Evidence<T>,
        name: &str,
    ) -> Option<T> {
        use cua_driver_core::actionability::Evidence;
        match evidence {
            Evidence::Known(value) => Some(value),
            Evidence::Absent => None,
            Evidence::Unknown(reason) => {
                self.unknown
                    .get_or_insert_with(|| format!("{name}: {reason}"));
                None
            }
        }
    }
}
impl<R: SelectionEvidenceReader> SelectionOps for EvidenceSelectionOps<R> {
    type Element = R::Element;
    fn role(&mut self, element: &Self::Element) -> Option<String> {
        let evidence = self.reader.role(element);
        let role = self.record(evidence, "AXRole");
        self.roles_read += 1;
        self.last_role = role.clone();
        self.parent_read = false;
        if role
            .as_deref()
            .is_none_or(|role| role.is_empty() || role == "AXUnknown")
        {
            self.unknown
                .get_or_insert_with(|| "AXRole unavailable".into());
        }
        role
    }
    fn parent(&mut self, element: &Self::Element) -> Option<Self::Element> {
        self.parent_read = true;
        let evidence = self.reader.parent(element);
        self.record(evidence, "AXParent")
    }
    fn selected(&mut self, element: &Self::Element) -> Option<bool> {
        let evidence = self.reader.selected(element);
        self.record(evidence, "AXSelected")
    }
    fn select(&mut self, _: &Self::Element) -> Result<(), AXError> {
        unreachable!("discovery does not write")
    }
    fn center(&mut self, _: &Self::Element) -> Option<(f64, f64)> {
        None
    }
}

pub(crate) fn discover_selection_with<R: SelectionEvidenceReader>(
    reader: R,
    element: R::Element,
) -> SelectionDiscovery<(String, R::Element)> {
    let mut ops = EvidenceSelectionOps {
        reader,
        unknown: None,
        roles_read: 0,
        last_role: None,
        parent_read: false,
    };
    let target = selection_target_with(&mut ops, element);
    if target.is_none() && ops.last_role.as_deref() == Some("AXCell") && !ops.parent_read {
        ops.unknown
            .get_or_insert_with(|| "selection parent was not checked".into());
    }
    if target.is_none()
        && ops.roles_read >= MAX_SELECTION_ANCESTORS
        && ops
            .last_role
            .as_deref()
            .is_none_or(|role| !is_item_boundary_role(role) || role == "AXCell")
    {
        ops.unknown
            .get_or_insert_with(|| "selection ancestor limit reached".into());
    }
    match (ops.unknown, target) {
        (Some(reason), _) => SelectionDiscovery::Unknown(reason),
        (None, Some(target)) => SelectionDiscovery::Ready(target),
        (None, None) => SelectionDiscovery::Absent,
    }
}

pub(crate) fn discover_selection(
    element: SelectionElement,
) -> SelectionDiscovery<(String, SelectionElement)> {
    discover_selection_with(NativeSelectionEvidence, element)
}

pub(crate) fn selection_center_with<B: SelectionOps>(
    ops: &mut B,
    start: B::Element,
) -> Option<(f64, f64)> {
    walk_selection(ops, start, |ops, item, role| {
        if selectable(role) && ops.selected(item).is_some() {
            std::ops::ControlFlow::Break(ops.center(item))
        } else {
            std::ops::ControlFlow::Continue(())
        }
    })
    .flatten()
}

pub(crate) fn selection_snapshot_with<B: SelectionOps>(
    ops: &mut B,
    start: B::Element,
) -> (Vec<(B::Element, bool)>, bool) {
    let mut items = Vec::new();
    let mut in_item = false;
    let _: Option<()> = walk_selection(ops, start, |ops, item, role| {
        if role.is_some_and(is_item_boundary_role) {
            in_item = true;
            if selectable(role) {
                if let Some(selected) = ops.selected(item) {
                    items.push((item.clone(), selected));
                }
            }
        }
        std::ops::ControlFlow::Continue(())
    });
    (items, in_item)
}

/// Select the nearest list-like element at or above `element_ptr` and confirm
/// the write through `AXSelected` read-back.
///
/// Finder and other AppKit collection views commonly expose an item's label as
/// an actionable child (`AXTextField`) while the selectable object is its
/// parent `AXRow`. Neither object necessarily advertises `AXPress`, and Finder
/// can return `kAXErrorCannotComplete` for a press on the row. Selection is
/// an alternative when it is safe to dispatch; an uncertain press remains
/// terminal and does not authorize this write.
///
/// Finder icon views expose each selectable file directly as an `AXImage` with
/// an `AXSelected` attribute, so that role is included alongside the standard
/// row-like containers. The fallback remains bounded and requires a successful
/// `AXSelected=true` read-back, so an arbitrary failed image/button press cannot
/// become a claimed success.
pub(crate) fn select_nearest_container_attempt(element_ptr: usize) -> SelectAttempt {
    let start = unsafe { SelectionElement::retain(element_ptr as AXUIElementRef) };
    select_with(&mut LiveSelectionOps, start)
}

/// Legacy result form. `None` does not prove that no write was sent; callers
/// must not use it to decide whether another input is safe.
pub fn select_nearest_container(element_ptr: usize) -> Option<String> {
    match select_nearest_container_attempt(element_ptr) {
        SelectAttempt::Confirmed(role, _, _) => Some(role),
        SelectAttempt::NotAttempted | SelectAttempt::WriteSentUnconfirmed(_, _, _) => None,
    }
}

/// Read the selection state of the nearest collection-like element without
/// mutating it. This is used to verify a coordinate fallback when AppKit
/// exposes `AXSelected` but refuses to set it directly (notably Finder icon
/// views).
pub fn nearest_container_selection_state(element_ptr: usize) -> Option<(String, bool)> {
    let start = unsafe { SelectionElement::retain(element_ptr as AXUIElementRef) };
    selection_state_with(&mut LiveSelectionOps, start)
}

/// A retained selection context for proving the settled result of a modified
/// pointer click.
///
/// Reading only the target's `AXSelected` bit is insufficient for multi-select:
/// AppKit can expose a transient target transition while it is still resolving
/// the synthetic gesture, and a modifier-less outcome can replace the prior
/// selection with the target. Keep the target and every selected sibling alive
/// across delivery so callers can require both the intended target transition
/// and preservation of the pre-existing selection.
pub struct SelectionReadback {
    role: String,
    target: AXUIElementRef,
    peer_model_observed: bool,
    previously_selected_peers: Vec<AXUIElementRef>,
}

impl SelectionReadback {
    pub(crate) fn target_ptr(&self) -> usize {
        self.target as usize
    }

    pub fn role(&self) -> &str {
        &self.role
    }

    pub fn observe(&self) -> Option<(bool, bool)> {
        let target_selected = unsafe { copy_bool_attr(self.target, "AXSelected") }?;
        let peers_preserved = self.peer_model_observed
            && self
                .previously_selected_peers
                .iter()
                .all(|&peer| unsafe { copy_bool_attr(peer, "AXSelected") } == Some(true));
        Some((target_selected, peers_preserved))
    }
}

impl Drop for SelectionReadback {
    fn drop(&mut self) {
        unsafe {
            CFRelease(self.target as CFTypeRef);
            for peer in self.previously_selected_peers.drain(..) {
                CFRelease(peer as CFTypeRef);
            }
        }
    }
}

/// Capture the nearest selectable container and its currently-selected peers.
/// Returns `None` when the platform does not expose a readable selection model;
/// callers must then leave the action unverifiable instead of inventing proof.
pub fn capture_nearest_container_selection(element_ptr: usize) -> Option<SelectionReadback> {
    let start = unsafe { SelectionElement::retain(element_ptr as AXUIElementRef) };
    let (role, target) = selection_target_with(&mut LiveSelectionOps, start)?;
    let target = target.into_raw();
    let parent = unsafe { copy_element_attr(target, "AXParent") };
    let mut peers = Vec::new();
    let mut peer_model_observed = false;
    if let Some(parent) = parent {
        for child in unsafe { copy_children(parent) } {
            let is_target = unsafe { CFEqual(child as CFTypeRef, target as CFTypeRef) != 0 };
            peer_model_observed |= is_target;
            if !is_target && unsafe { copy_bool_attr(child, "AXSelected") } == Some(true) {
                peers.push(child);
            } else {
                unsafe { CFRelease(child as CFTypeRef) };
            }
        }
        unsafe { CFRelease(parent as CFTypeRef) };
    }
    Some(SelectionReadback {
        role,
        target,
        peer_model_observed,
        previously_selected_peers: peers,
    })
}

/// The live `AXEnabled` read said the target is disabled, so nothing was sent.
/// Tools turn this into a structured `element_disabled` refusal before any
/// cursor or input work (`tools::refuse_if_disabled`); the dispatch-time
/// check below keeps GOAT's foreground-aware refusal.
#[derive(Debug, thiserror::Error)]
#[error(
    "refusing {action}: the target reports AXEnabled=false, so the app would ignore it. \
     Nothing was sent. Snapshot again and act once the element reports enabled"
)]
pub struct ElementDisabled {
    pub action: String,
}

impl ElementDisabled {
    pub const CODE: &'static str = "element_disabled";
}

/// An AX action the app provably did not act on: nothing was sent
/// (ActionUnsupported, NotImplemented) or it was not delivered (APIDisabled),
/// or a route stopped before any input. Tools answer it as a coded refusal
/// with `dispatched: false` (#279, wp3c review).
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ActionNotDelivered {
    pub code: &'static str,
    pub message: String,
}

/// A sent AX action whose error return does not prove it failed: it may have
/// acted, so it is reported as unverifiable and never resent (#277, #279).
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ActionMayHaveActed {
    pub message: String,
}

/// The core write-outcome rule for a sent AX Perform of `action` that
/// returned `err`: `Ok` when delivered, [`ActionNotDelivered`] when nothing
/// reached the app, [`ActionMayHaveActed`] otherwise.
pub fn classify_perform_return(action: &str, err: AXError) -> anyhow::Result<()> {
    use cua_driver_core::mutation::WriteOutcome;
    match crate::ax::write_outcome::native_write_outcome(
        crate::ax::write_outcome::NativeWriteKind::Perform,
        true,
        &crate::ax::write_outcome::Settable::Unknown(crate::ax::bindings::kAXErrorFailure),
        err,
    ) {
        WriteOutcome::Delivered => Ok(()),
        WriteOutcome::FallThrough(_) | WriteOutcome::StopNotDelivered(_) => {
            Err(ActionNotDelivered {
                code: "action_unavailable",
                message: format!("{action} was not delivered (AX error {err}); nothing was sent"),
            }
            .into())
        }
        _ => Err(ActionMayHaveActed {
            message: format!(
                "Sent {action}, but the app returned AX error {err}, which does not mean it \
                 failed: it may have acted. Read the window before repeating it."
            ),
        }
        .into()),
    }
}

/// The error for a target that reads AXEnabled=false; the action is not sent.
/// In the background the check runs before key priming, any selection write
/// and the action, so the click has changed nothing and the error is a coded
/// refusal: an uncoded error reads as a write that may have landed. Apps
/// often disable controls of a window that is not key (Calendar's toolbar
/// view switcher), so the code names the foreground retry. In the foreground
/// the click may already have activated and raised the window, so the error
/// stays uncoded and claims nothing beyond the unsent action.
fn ensure_ax_enabled(enabled: Option<bool>, action: &str, foreground: bool) -> anyhow::Result<()> {
    if enabled == Some(false) {
        return Err(disabled_action_refusal(action, foreground));
    }
    Ok(())
}

/// The error [`ensure_ax_action_enabled`] returns for a disabled target.
pub(crate) fn disabled_action_refusal(action: &str, foreground: bool) -> anyhow::Error {
    if foreground {
        anyhow::anyhow!(
            "refusing {action}: the target reports AXEnabled=false, so {action} was not sent. \
             Read the window again and act on it once it reads enabled"
        )
    } else {
        element_action_refusal(
            "background_unavailable",
            format!(
                "refusing {action}: the target reports AXEnabled=false, so {action} was not sent. \
                 Retry this action with delivery_mode:\"foreground\" or call bring_to_front first"
            ),
        )
    }
}

/// Refuse AX actions that macOS reports as disabled.
///
/// This must be checked immediately before dispatch rather than trusting the
/// cached snapshot value: foreground delivery can make a menu item live after
/// it was resolved, while backgrounding can disable it in the other direction.
pub fn ensure_ax_action_enabled(
    element_ptr: usize,
    action: &str,
    foreground: bool,
) -> anyhow::Result<()> {
    let enabled = unsafe { copy_bool_attr(element_ptr as AXUIElementRef, "AXEnabled") };
    ensure_ax_enabled(enabled, action, foreground)
}

/// How long a read made right after a foreground activation waits for a
/// control that reports disabled to become enabled.
const ACTIVATION_ENABLE_SETTLE: std::time::Duration = std::time::Duration::from_millis(750);
const ACTIVATION_ENABLE_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// Like [`ensure_ax_action_enabled`], for a read made right after a foreground
/// activation. The window reports focus before the app has handled its
/// activation, so a control that is enabled only while the app is active can
/// still read `AXEnabled=false` for a moment. Re-read until it reports enabled
/// or the settle window ends, then refuse. A control that stays disabled costs
/// one settle window before the refusal.
pub fn ensure_ax_action_enabled_after_activation(
    element_ptr: usize,
    action: &str,
) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + ACTIVATION_ENABLE_SETTLE;
    loop {
        let enabled = unsafe { copy_bool_attr(element_ptr as AXUIElementRef, "AXEnabled") };
        if enabled != Some(false) || std::time::Instant::now() >= deadline {
            return ensure_ax_enabled(enabled, action, true);
        }
        std::thread::sleep(ACTIVATION_ENABLE_POLL);
    }
}

/// Perform an AX action on a cached element.
pub fn perform_ax_action(element_ptr: usize, action: &str) -> anyhow::Result<()> {
    let ax_action = map_action(action)?;
    ensure_ax_action_enabled(element_ptr, ax_action, false)?;
    let err = unsafe { perform_action(element_ptr as AXUIElementRef, ax_action) };
    classify_perform_return(ax_action, err)
}

/// The AX action named by a tool's `action` argument. Accepts the short
/// names (`press`, `show_menu`, ...) and the tree's spelling (`showalternateui`,
/// `AXShowAlternateUI`). An unknown name is an error: falling back to AXPress
/// would press a control the caller meant only to reveal.
pub fn map_action(action: &str) -> anyhow::Result<&'static str> {
    let key = action_key(action);
    Ok(match key.as_str() {
        "press" | "click" => "AXPress",
        "showmenu" | "rightclick" => "AXShowMenu",
        "pick" => "AXPick",
        "confirm" => "AXConfirm",
        "cancel" => "AXCancel",
        "open" => "AXOpen",
        "showalternateui" => "AXShowAlternateUI",
        "showdefaultui" => "AXShowDefaultUI",
        _ => anyhow::bail!("unknown action \"{action}\": use an action the target element lists"),
    })
}

fn action_key(action: &str) -> String {
    let key: String = action
        .chars()
        .filter(|c| *c != '_' && *c != '-')
        .collect::<String>()
        .to_lowercase();
    key.strip_prefix("ax").unwrap_or(&key).to_owned()
}

/// Extract the human-readable name from AppKit's NSAccessibilityCustomAction
/// string. The complete raw value is still required when performing the action.
pub fn custom_action_display_name(raw: &str) -> Option<&str> {
    let (name, rest) = raw.split_once('\n')?;
    let name = name.strip_prefix("Name:")?.trim();
    let (target, selector) = rest.split_once('\n')?;
    let target = target.strip_prefix("Target:")?;
    let selector = selector.strip_prefix("Selector:")?;
    if name.is_empty() || target.is_empty() || selector.is_empty() || selector.contains('\n') {
        return None;
    }
    Some(name)
}

/// Whether `requested` names an action the target currently exposes. Tree rows
/// omit `AX` and lowercase names; matching that spelling makes custom and
/// increment/decrement actions callable without guessing their capitalization.
enum AdvertisedActionMatch<'a> {
    Matched(&'a str),
    Ambiguous,
    NotFound,
}

fn match_advertised_action<'a>(
    requested: &str,
    advertised: &'a [String],
) -> AdvertisedActionMatch<'a> {
    let key = action_key(requested);
    let shown = requested.to_lowercase();
    if let Some(action) = advertised.iter().find(|candidate| {
        action_key(candidate) == key || legacy_displayed_action(candidate) == shown
    }) {
        return AdvertisedActionMatch::Matched(action.as_str());
    }

    let mut exact = advertised.iter().filter(|candidate| {
        custom_action_display_name(candidate).is_some_and(|name| name == requested)
    });
    if let Some(first) = exact.next() {
        return if exact.next().is_some() {
            AdvertisedActionMatch::Ambiguous
        } else {
            AdvertisedActionMatch::Matched(first.as_str())
        };
    }

    let mut displayed = advertised.iter().filter(|candidate| {
        custom_action_display_name(candidate).is_some_and(|name| displayed_action(name) == shown)
    });
    if let Some(first) = displayed.next() {
        return if displayed.next().is_some() {
            AdvertisedActionMatch::Ambiguous
        } else {
            AdvertisedActionMatch::Matched(first.as_str())
        };
    }

    let mut normalized = advertised.iter().filter(|candidate| {
        custom_action_display_name(candidate).is_some_and(|name| action_key(name) == key)
    });
    if let Some(first) = normalized.next() {
        return if normalized.next().is_some() {
            AdvertisedActionMatch::Ambiguous
        } else {
            AdvertisedActionMatch::Matched(first.as_str())
        };
    }
    AdvertisedActionMatch::NotFound
}

pub fn advertised_action<'a>(requested: &str, advertised: &'a [String]) -> Option<&'a str> {
    match match_advertised_action(requested, advertised) {
        AdvertisedActionMatch::Matched(action) => Some(action),
        AdvertisedActionMatch::Ambiguous | AdvertisedActionMatch::NotFound => None,
    }
}

/// An action name as a tree row shows it: no `AX` prefix, lower case, with
/// control characters, quotes and backslashes escaped so a custom name cannot
/// split or confuse the row. Other text, Korean included, is shown as is.
/// Agents copy this spelling.
pub fn displayed_action(action: &str) -> String {
    let action = custom_action_display_name(action).unwrap_or(action);
    display_action_name(action)
}

/// The pre-custom-name tree spelling, retained as an input alias so older
/// copied markdown rows still resolve to the original action.
fn legacy_displayed_action(action: &str) -> String {
    display_action_name(action)
}

fn display_action_name(action: &str) -> String {
    let mut shown = String::new();
    for c in action
        .strip_prefix("AX")
        .unwrap_or(action)
        .to_lowercase()
        .chars()
    {
        if c.is_control() || matches!(c, '"' | '\'' | '\\') {
            shown.extend(c.escape_default());
        } else {
            shown.push(c);
        }
    }
    shown
}

/// Partition raw AX action names into `(background_safe, foreground_only)`
/// display names, omitting `unlisted` actions. Fronting actions (`AXRaise`,
/// etc.) are separated out of background `observe()` action lists so agents
/// are not steered into invoking actions that background mode always refuses.
pub fn partition_displayed_actions<'a, I>(
    actions: I,
    unlisted: &[&str],
) -> (Vec<String>, Vec<String>)
where
    I: IntoIterator<Item = &'a str>,
{
    let mut background = Vec::new();
    let mut foreground = Vec::new();
    for action in actions {
        if unlisted.contains(&action) {
            continue;
        }
        let shown = displayed_action(action);
        if background_action_may_front(action) {
            foreground.push(shown);
        } else {
            background.push(shown);
        }
    }
    (background, foreground)
}

pub fn background_action_may_front(action: &str) -> bool {
    let name = custom_action_display_name(action).unwrap_or(action);
    let key: String = action_key(name)
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect();
    [
        "raise",
        "activate",
        "front",
        "focuswindow",
        "focusapp",
        "switchwindow",
    ]
    .iter()
    .any(|part| key.contains(part))
}

#[derive(Debug)]
pub struct ElementActionRefusal {
    pub code: &'static str,
    message: String,
}

impl std::fmt::Display for ElementActionRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ElementActionRefusal {}

fn element_action_refusal(code: &'static str, message: String) -> anyhow::Error {
    anyhow::Error::new(ElementActionRefusal { code, message })
}

pub fn element_action_refusal_code(error: &anyhow::Error) -> Option<&'static str> {
    error
        .downcast_ref::<ElementActionRefusal>()
        .map(|error| error.code)
}

/// Resolve an AX action immediately before dispatch. The eight aliases remain
/// available for AppKit's hollow-press and selection fallbacks; every other
/// action must be live-advertised by the exact target. Background never raises.
pub fn resolve_element_action<'a>(
    requested: &str,
    advertised: &'a [String],
    foreground: bool,
) -> anyhow::Result<&'a str> {
    if !foreground && background_action_may_front(requested) {
        return Err(element_action_refusal(
            "background_unavailable",
            format!(
                "refusing {requested}: it fronts the target window. Retry with \
             delivery_mode:\"foreground\" only if the user allows it"
            ),
        ));
    }
    match match_advertised_action(requested, advertised) {
        AdvertisedActionMatch::Matched(action) => {
            if !foreground && background_action_may_front(action) {
                return Err(element_action_refusal(
                    "background_unavailable",
                    format!("refusing {requested}: the advertised action fronts the target window. Retry with delivery_mode:\"foreground\" only if the user allows it"),
                ));
            }
            return Ok(action);
        }
        AdvertisedActionMatch::Ambiguous => {
            return Err(element_action_refusal(
                "ambiguous",
                format!(
                    "refusing {requested}: multiple custom actions share this name or normalized key"
                ),
            ));
        }
        AdvertisedActionMatch::NotFound => {}
    }
    match map_action(requested)
        .map_err(|error| element_action_refusal("invalid_arguments", error.to_string()))?
    {
        "AXPress" => Ok("AXPress"),
        "AXShowMenu" => Ok("AXShowMenu"),
        "AXPick" => Ok("AXPick"),
        "AXConfirm" => Ok("AXConfirm"),
        "AXCancel" => Ok("AXCancel"),
        "AXOpen" => Ok("AXOpen"),
        "AXShowAlternateUI" => Ok("AXShowAlternateUI"),
        "AXShowDefaultUI" => Ok("AXShowDefaultUI"),
        _ => unreachable!("map_action returns only static aliases"),
    }
}

/// Set AXFocused=true on an element (for pre-focusing before key press).
pub(crate) fn focus_element_raw(element_ptr: usize) -> i32 {
    unsafe { set_bool_attr_true(element_ptr as AXUIElementRef, "AXFocused") }
}

#[derive(Debug, thiserror::Error)]
#[error("AXSetAttribute(AXFocused) returned {error} ({outcome:?})")]
pub struct FocusWriteError {
    pub error: AXError,
    pub outcome: WriteOutcome,
}

pub fn focus_element(element_ptr: usize) -> anyhow::Result<()> {
    let err = focus_element_raw(element_ptr);
    if err == kAXErrorSuccess {
        Ok(())
    } else {
        let outcome = crate::ax::write_outcome::native_write_outcome(
            crate::ax::write_outcome::NativeWriteKind::SetAttribute,
            true,
            &crate::ax::write_outcome::Settable::Unknown(kAXErrorFailure),
            err,
        );
        Err(FocusWriteError {
            error: err,
            outcome,
        }
        .into())
    }
}

/// Report whether `element_ptr` is the application's currently focused element.
///
/// This is a read-only confirmation for the foreground typing rung: an
/// `AXFocused` write can be accepted by the element and then immediately
/// clobbered when AppKit installs the window's remembered first responder, so
/// "the write returned success" is not evidence that focus stuck. Identity is
/// compared with `CFEqual` because the app hands back a fresh `AXUIElementRef`
/// for the same underlying element.
///
/// A `false` return is deliberately conservative: an app whose
/// `AXFocusedUIElement` is unreadable reports not-focused, which at worst costs
/// one extra re-apply.
pub fn is_element_focused(pid: i32, element_ptr: usize) -> bool {
    unsafe {
        let Some(focused) = crate::ax::bindings::focused_element_of_pid(pid) else {
            return false;
        };
        let same = CFEqual(focused as CFTypeRef, element_ptr as CFTypeRef) != 0;
        CFRelease(focused as CFTypeRef);
        same
    }
}

/// Report whether `element_ptr` holds keyboard focus, by either readback.
///
/// The application's `AXFocusedUIElement` is the stronger signal, but for
/// web content (the Tauri fixture) in a background window it does not name
/// the DOM control even after the control took focus, so a targeted
/// background `press_key` was refused although the key would have landed.
/// Accept the control's own `AXFocused = true` too. A write that AppKit
/// clobbered reads back `false` either way.
pub fn element_has_keyboard_focus(pid: i32, element_ptr: usize) -> bool {
    is_element_focused(pid, element_ptr)
        || unsafe { copy_bool_attr(element_ptr as AXUIElementRef, "AXFocused") } == Some(true)
}

const MAX_WEB_ANCESTORS: usize = 40;

/// Pure role/ancestry check: true when a control is a focusable text input
/// inside a web-content subtree (`AXWebArea`) or a Safari window, where
/// `AXFocused = true` alone can be ignored by the renderer until a window-local
/// click places the caret.
pub fn is_web_or_safari_focus_fallback_candidate(
    role: Option<&str>,
    has_web_area_ancestor: bool,
    is_safari_bundle: bool,
) -> bool {
    let is_text_role = matches!(
        role,
        Some("AXTextField" | "AXTextArea" | "AXSearchField" | "AXComboBox")
    );
    is_text_role && (has_web_area_ancestor || is_safari_bundle)
}

fn is_safari_bundle_id(bundle_id: &str) -> bool {
    matches!(
        bundle_id,
        "com.apple.Safari" | "com.apple.SafariTechnologyPreview"
    )
}

unsafe fn element_has_web_area_ancestor(element: AXUIElementRef) -> bool {
    let mut current = element;
    let mut owns_current = false;
    let mut found = false;
    for _ in 0..MAX_WEB_ANCESTORS {
        match copy_string_attr(current, "AXRole").as_deref() {
            Some("AXWebArea") => {
                found = true;
                break;
            }
            Some("AXWindow" | "AXApplication") | None => break,
            _ => {}
        }
        let parent = copy_element_attr(current, "AXParent");
        if owns_current {
            CFRelease(current as CFTypeRef);
        }
        match parent {
            Some(parent) => {
                current = parent;
                owns_current = true;
            }
            None => {
                owns_current = false;
                break;
            }
        }
    }
    if owns_current {
        CFRelease(current as CFTypeRef);
    }
    found
}

/// Whether `element_ptr` is an editable control in a web area or Safari window
/// that is eligible for a single window-local pointer click when `AXFocused`
/// write alone does not stick.
pub fn element_supports_pointer_focus_fallback(
    pid: i32,
    element_ptr: usize,
    window_id: Option<u32>,
) -> bool {
    let Some(wid) = window_id else {
        return false;
    };
    let element = element_ptr as AXUIElementRef;
    if unsafe { crate::ax::exact_target::element_window_id(element) } != Some(wid) {
        return false;
    }
    let role = unsafe { copy_string_attr(element, "AXRole") };
    let in_web_area = unsafe { element_has_web_area_ancestor(element) };
    let is_safari = crate::apps::bundle_id_for_pid(pid)
        .as_deref()
        .is_some_and(is_safari_bundle_id);
    is_web_or_safari_focus_fallback_candidate(role.as_deref(), in_web_area, is_safari)
}

/// Confirm keyboard focus on `element_ptr`, requiring that both the element
/// and any PID-focused element belong to `window_id` when a window is specified.
pub fn element_has_keyboard_focus_in_window(
    pid: i32,
    window_id: Option<u32>,
    element_ptr: usize,
) -> bool {
    let Some(wid) = window_id else {
        return element_has_keyboard_focus(pid, element_ptr);
    };
    let element = element_ptr as AXUIElementRef;
    if unsafe { crate::ax::exact_target::element_window_id(element) } != Some(wid) {
        return false;
    }
    unsafe {
        if let Some(focused) = crate::ax::exact_target::focused_element_in_window(pid, wid) {
            let same = CFEqual(focused as CFTypeRef, element_ptr as CFTypeRef) != 0;
            CFRelease(focused as CFTypeRef);
            if same {
                return true;
            }
        }
        copy_bool_attr(element, "AXFocused") == Some(true)
    }
}

/// Attempt a single bounded window-local pointer click at `element_ptr`'s
/// screen center inside `window_id` to establish DOM focus when `AXFocused=true`
/// is ignored by Safari/WebKit/`AXWebArea` text controls.
pub fn click_element_center_for_focus(
    pid: i32,
    window_id: u32,
    element_ptr: usize,
    foreground: bool,
) -> anyhow::Result<()> {
    let element = element_ptr as AXUIElementRef;
    if unsafe { crate::ax::exact_target::element_window_id(element) } != Some(window_id) {
        anyhow::bail!(
            "refusing pointer focus fallback: element does not belong to window {window_id}"
        );
    }
    let (screen_x, screen_y) = unsafe { element_screen_center(element) }
        .ok_or_else(|| anyhow::anyhow!("element has no readable screen center"))?;
    let bounds = crate::windows::window_bounds_by_id(window_id)
        .ok_or_else(|| anyhow::anyhow!("window {window_id} has no readable bounds"))?;
    if bounds.width <= 0.0 || bounds.height <= 0.0 {
        anyhow::bail!("window {window_id} has empty bounds");
    }
    let wx = screen_x - bounds.x;
    let wy = screen_y - bounds.y;
    if wx < 0.0 || wx >= bounds.width || wy < 0.0 || wy >= bounds.height {
        anyhow::bail!(
            "element center ({screen_x:.1}, {screen_y:.1}) lies outside window {window_id}"
        );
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

#[derive(Debug, thiserror::Error)]
#[error("the addressed element did not acquire keyboard focus; no key was dispatched")]
pub struct KeyFocusUnconfirmed;

/// Focus `target` and confirm it holds keyboard focus before `dispatch` runs.
/// A target whose focus is not confirmed within 200ms fails with
/// [`KeyFocusUnconfirmed`] and nothing is dispatched; `None` dispatches as is.
pub fn with_confirmed_key_focus<T>(
    target: Option<usize>,
    mut focus: impl FnMut(usize) -> anyhow::Result<()>,
    mut is_focused: impl FnMut(usize) -> bool,
    dispatch: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    if let Some(target) = target {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
        loop {
            focus(target)?;
            if is_focused(target) {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err(KeyFocusUnconfirmed.into());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    dispatch()
}

#[cfg(test)]
mod tests {
    #[test]
    fn action_names_accept_the_tree_spelling_and_refuse_unknown_ones() {
        use super::map_action;
        assert_eq!(map_action("press").unwrap(), "AXPress");
        assert_eq!(
            map_action("show_alternate_ui").unwrap(),
            "AXShowAlternateUI"
        );
        assert_eq!(map_action("showalternateui").unwrap(), "AXShowAlternateUI");
        assert_eq!(map_action("AXShowDefaultUI").unwrap(), "AXShowDefaultUI");
        assert_eq!(map_action("right_click").unwrap(), "AXShowMenu");
        // An unknown name must not fall back to pressing the control.
        assert!(map_action("hover").is_err());
    }

    #[test]
    fn live_advertised_actions_accept_custom_and_increment_names() {
        let advertised = vec![
            "AXIncrement".into(),
            "Name:Reveal \"details\"\nTarget:inspector".into(),
        ];
        assert_eq!(
            resolve_element_action("decrement", &["AXDecrement".into()], false).unwrap(),
            "AXDecrement"
        );
        assert_eq!(
            resolve_element_action("AXIncrement", &advertised, false).unwrap(),
            "AXIncrement"
        );
        assert_eq!(
            resolve_element_action(
                "name:reveal \"details\"\ntarget:inspector",
                &advertised,
                false
            )
            .unwrap(),
            advertised[1]
        );
        assert!(resolve_element_action("AXDelete", &advertised, false).is_err());
        // The escaped spelling a tree row shows also names the action.
        let korean = vec!["Name:보관\nTarget:list\nSelector:perform:".to_string()];
        let shown = displayed_action(&korean[0]);
        // Only what could split or confuse a row is escaped: Korean and other
        // non-ASCII text stays readable, so an agent can copy it back.
        assert_eq!(shown, "보관");
        assert_eq!(
            displayed_action("Say \"hi\"\\now\t✓"),
            "say \\\"hi\\\"\\\\now\\t✓"
        );
        let quoted = vec!["Say \"hi\"\\now\t✓".to_string()];
        assert_eq!(
            resolve_element_action(&displayed_action(&quoted[0]), &quoted, false).unwrap(),
            quoted[0]
        );
        assert_eq!(
            resolve_element_action(&shown, &korean, false).unwrap(),
            korean[0]
        );
        assert_eq!(
            resolve_element_action(&displayed_action(&advertised[1]), &advertised, false).unwrap(),
            advertised[1]
        );
        assert!(resolve_element_action("raise", &["AXRaise".into()], false).is_err());
        assert_eq!(
            resolve_element_action("AXRaise", &["AXRaise".into()], true).unwrap(),
            "AXRaise"
        );
        let (bg, fg) = partition_displayed_actions(
            ["AXRaise", "AXPress", "AXShowMenu", "AXActivate"],
            &["AXShowMenu", "AXScrollToVisible"],
        );
        assert_eq!(bg, vec!["press"]);
        assert_eq!(fg, vec!["raise", "activate"]);
        assert_eq!(
            resolve_element_action("press", &[], false).unwrap(),
            "AXPress"
        );
        // `focus` is a pixel-only rung; on an element it is refused before
        // anything is sent, as an argument error.
        let focus = resolve_element_action("focus", &["AXPress".into()], false).unwrap_err();
        assert_eq!(
            element_action_refusal_code(&focus),
            Some("invalid_arguments")
        );
    }

    #[test]
    fn background_custom_window_activation_is_refused() {
        for raw in [
            "AXActivate",
            "Name:Raise Window\nTarget:0x0\nSelector:(null)",
            "Name:Activate App\nTarget:0x0\nSelector:(null)",
        ] {
            let advertised = vec![raw.to_owned()];
            let result = resolve_element_action(raw, &advertised, false);
            assert!(
                result.is_err(),
                "background action must not activate: {raw}"
            );
        }
    }

    #[test]
    fn wave_400b_custom_actions_display_and_match_by_their_clean_name() {
        let raw = "Name:Move Next\nTarget:0x0\nSelector:(null)";
        assert_eq!(custom_action_display_name(raw), Some("Move Next"));
        assert_eq!(displayed_action(raw), "move next");

        let advertised = vec![raw.to_owned()];
        assert_eq!(
            advertised_action("mOvE nExT", &advertised),
            Some(raw),
            "matching must return the raw value AXUIElementPerformAction requires"
        );
        for malformed in [
            "Name:Missing selector\nTarget:0x0",
            "Name:\nTarget:0x0\nSelector:(null)",
            "Move Next\nTarget:0x0\nSelector:(null)",
            "Name:Extra\nTarget:0x0\nSelector:(null)\nTrailing:value",
        ] {
            assert_eq!(custom_action_display_name(malformed), None, "{malformed:?}");
        }
    }

    #[test]
    fn wave_400b_builtin_actions_win_over_a_custom_name_collision() {
        let custom = "Name:Press\nTarget:0x0\nSelector:(null)".to_owned();
        let builtin = "AXPress".to_owned();
        for advertised in [
            vec![custom.clone(), builtin.clone()],
            vec![builtin.clone(), custom.clone()],
        ] {
            assert_eq!(advertised_action("press", &advertised), Some("AXPress"));
            assert_eq!(advertised_action("AXPress", &advertised), Some("AXPress"));
        }
    }

    #[test]
    fn wave_400b_custom_matching_rejects_ambiguity_and_accepts_legacy_alias() {
        let dash = "Name:Move-Next\nTarget:0x1\nSelector:first:";
        let underscore = "Name:Move_Next\nTarget:0x2\nSelector:second:";
        for advertised in [
            vec![dash.to_owned(), underscore.to_owned()],
            vec![underscore.to_owned(), dash.to_owned()],
        ] {
            assert_eq!(advertised_action("movenext", &advertised), None);
            assert_eq!(
                advertised_action("Move_Next", &advertised),
                Some(underscore),
                "an exact displayed spelling wins before normalized matching"
            );
        }

        let same_name = vec![
            "Name:Move Next\nTarget:0x1\nSelector:first:".to_owned(),
            "Name:Move Next\nTarget:0x2\nSelector:second:".to_owned(),
        ];
        assert_eq!(advertised_action("Move Next", &same_name), None);

        let raw = "Name:Move Next\nTarget:0x0\nSelector:(null)";
        let advertised = vec![raw.to_owned()];
        let legacy = "name:move next\\ntarget:0x0\\nselector:(null)";
        assert_eq!(advertised_action(legacy, &advertised), Some(raw));
        assert_eq!(advertised_action(raw, &advertised), Some(raw));
        assert_eq!(advertised_action("Move Next", &advertised), Some(raw));
    }

    #[test]
    fn wave_400b_resolve_refuses_ambiguous_custom_names_before_builtin_fallback() {
        for requested in ["Open", "Press", "Cancel"] {
            let advertised = vec![
                format!("Name:{requested}\nTarget:0x1\nSelector:first:"),
                format!("Name:{requested}\nTarget:0x2\nSelector:second:"),
            ];
            let error = resolve_element_action(requested, &advertised, false).unwrap_err();
            assert_eq!(element_action_refusal_code(&error), Some("ambiguous"));
            assert!(error.to_string().contains("multiple custom actions"));
        }

        let advertised = vec![
            "Name:Press\nTarget:0x1\nSelector:first:".to_owned(),
            "AXPress".to_owned(),
        ];
        assert_eq!(
            resolve_element_action("press", &advertised, false).unwrap(),
            "AXPress",
            "an advertised builtin still wins"
        );
        assert_eq!(
            resolve_element_action("press", &[], false).unwrap(),
            "AXPress",
            "the existing hollow-press fallback remains"
        );
    }

    use super::*;

    #[test]
    fn disabled_elements_are_refused_before_dispatch() {
        let background = ensure_ax_enabled(Some(false), "AXPick", false).unwrap_err();
        let message = background.to_string();
        assert!(message.contains("AXEnabled=false"));
        assert!(message.contains("AXPick was not sent"), "{message}");
        assert!(message.contains("delivery_mode:\"foreground\""));
        assert!(message.contains("bring_to_front"));
        assert_eq!(
            element_action_refusal_code(&background),
            Some("background_unavailable")
        );

        let foreground = ensure_ax_enabled(Some(false), "AXPress", true).unwrap_err();
        let message = foreground.to_string();
        assert!(message.contains("AXEnabled=false"));
        assert!(message.contains("AXPress was not sent"), "{message}");
        assert!(!message.contains("delivery_mode"), "{message}");
        assert_eq!(element_action_refusal_code(&foreground), None);
    }

    #[test]
    fn element_disabled_is_a_typed_refusal_without_a_retry_hint() {
        // The pre-dispatch refusal is typed; the tools layer adds a foreground
        // escalation only when fronting the app could enable the control.
        let error = anyhow::Error::from(ElementDisabled {
            action: "AXPick".to_owned(),
        });
        let disabled = error
            .downcast_ref::<ElementDisabled>()
            .expect("a disabled target is a typed refusal");
        assert_eq!(disabled.action, "AXPick");
        assert_eq!(ElementDisabled::CODE, "element_disabled");
        let message = error.to_string();
        assert!(message.contains("AXEnabled=false"));
        assert!(!message.contains("foreground"));
        assert!(!message.contains("bring_to_front"));
    }

    #[test]
    fn enabled_or_unreported_state_is_allowed() {
        for foreground in [false, true] {
            assert!(ensure_ax_enabled(Some(true), "AXPress", foreground).is_ok());
            assert!(ensure_ax_enabled(None, "AXPress", foreground).is_ok());
        }
    }

    #[test]
    fn selection_fallback_is_limited_to_collection_item_roles() {
        for role in ["AXRow", "AXCell", "AXListItem", "AXImage"] {
            assert!(is_selectable_container_role(role), "{role}");
        }
        for role in ["AXButton", "AXTextField", "AXWindow", "AXOutline"] {
            assert!(!is_selectable_container_role(role), "{role}");
        }
    }

    #[test]
    fn web_or_safari_focus_fallback_requires_text_role_and_web_or_safari_context() {
        for role in ["AXTextField", "AXTextArea", "AXSearchField", "AXComboBox"] {
            assert!(is_web_or_safari_focus_fallback_candidate(
                Some(role),
                true,
                false
            ));
            assert!(is_web_or_safari_focus_fallback_candidate(
                Some(role),
                false,
                true
            ));
            assert!(!is_web_or_safari_focus_fallback_candidate(
                Some(role),
                false,
                false
            ));
        }
        for non_text in [
            Some("AXButton"),
            Some("AXGroup"),
            Some("AXStaticText"),
            None,
        ] {
            assert!(!is_web_or_safari_focus_fallback_candidate(
                non_text, true, true
            ));
        }
    }
}

#[cfg(test)]
mod selection_boundary_tests {
    use super::*;

    struct Fake {
        roles: Vec<Option<&'static str>>,
        selected: Vec<Option<bool>>,
        reads: Vec<usize>,
        parents: Vec<usize>,
        writes: Vec<usize>,
        fail_after_write: bool,
        fail_readback: bool,
    }
    impl SelectionOps for Fake {
        type Element = usize;
        fn role(&mut self, n: &usize) -> Option<String> {
            self.roles[*n].map(str::to_owned)
        }
        fn parent(&mut self, n: &usize) -> Option<usize> {
            self.parents.push(*n);
            (*n + 1 < self.roles.len()).then_some(*n + 1)
        }
        fn selected(&mut self, n: &usize) -> Option<bool> {
            self.reads.push(*n);
            if self.fail_readback && self.writes.contains(n) {
                None
            } else {
                self.selected[*n]
            }
        }
        fn select(&mut self, n: &usize) -> Result<(), AXError> {
            self.writes.push(*n);
            self.selected[*n] = Some(true);
            if self.fail_after_write {
                Err(kAXErrorIllegalArgument)
            } else {
                Ok(())
            }
        }
        fn center(&mut self, n: &usize) -> Option<(f64, f64)> {
            Some((*n as f64, 0.0))
        }
    }
    fn fake(roles: &[Option<&'static str>], selected: &[Option<bool>]) -> Fake {
        Fake {
            roles: roles.to_vec(),
            selected: selected.to_vec(),
            reads: vec![],
            parents: vec![],
            writes: vec![],
            fail_after_write: false,
            fail_readback: false,
        }
    }

    #[test]
    fn a_label_child_never_climbs_past_its_first_item() {
        for boundary in [
            Some("AXRow"),
            Some("AXListItem"),
            Some("AXImage"),
            Some("AXOutlineRow"),
            None,
            Some("AXUnknown"),
        ] {
            let roles = [Some("AXStaticText"), boundary, Some("AXRow")];
            let selected = [None, None, Some(false)];
            let mut ops = fake(&roles, &selected);
            assert_eq!(select_with(&mut ops, 0), SelectAttempt::NotAttempted);
            assert!(ops.writes.is_empty());
            assert!(!ops.parents.contains(&1));
            let mut ops = fake(&roles, &selected);
            assert_eq!(selection_state_with(&mut ops, 0), None);
            assert!(!ops.reads.contains(&2));
            let mut ops = fake(&roles, &selected);
            assert!(selection_target_with(&mut ops, 0).is_none());
            assert!(!ops.reads.contains(&2));
            let mut ops = fake(&roles, &selected);
            assert_eq!(selection_center_with(&mut ops, 0), None);
            assert!(!ops.reads.contains(&2));
            let mut ops = fake(&roles, &selected);
            let (snapshot, _) = selection_snapshot_with(&mut ops, 0);
            ops.selected[2] = Some(true);
            assert!(!snapshot
                .iter()
                .any(|(n, before)| !before && ops.selected[*n] == Some(true)));
            assert!(!ops.reads.contains(&2));
        }
    }

    #[test]
    fn illegal_argument_after_state_change_sends_nothing_more() {
        let mut ops = fake(
            &[Some("AXStaticText"), Some("AXCell"), Some("AXRow")],
            &[None, Some(false), Some(false)],
        );
        ops.fail_after_write = true;
        assert_eq!(
            select_with(&mut ops, 0),
            SelectAttempt::WriteSentUnconfirmed(
                "AXCell".into(),
                kAXErrorIllegalArgument,
                WriteOutcome::StopUncertain(cua_driver_core::mutation::Reason::Unknown)
            )
        );
        assert_eq!(ops.selected[1], Some(true));
        assert_eq!(ops.writes, [1]);
        assert!(!ops.parents.contains(&1));
    }

    #[test]
    fn failed_confirmation_stops_before_any_other_write() {
        let mut ops = fake(
            &[Some("AXStaticText"), Some("AXCell"), Some("AXRow")],
            &[None, Some(false), Some(false)],
        );
        ops.fail_readback = true;
        assert_eq!(
            select_with(&mut ops, 0),
            SelectAttempt::WriteSentUnconfirmed(
                "AXCell".into(),
                kAXErrorSuccess,
                WriteOutcome::Delivered
            )
        );
        assert_eq!(ops.writes, [1]);
        assert!(!ops.parents.contains(&1));
    }

    #[test]
    fn a_cell_does_not_cross_a_non_row_parent() {
        let mut ops = fake(
            &[
                Some("AXStaticText"),
                Some("AXCell"),
                Some("AXGroup"),
                Some("AXRow"),
            ],
            &[None, None, None, Some(false)],
        );
        assert_eq!(select_with(&mut ops, 0), SelectAttempt::NotAttempted);
        assert!(ops.writes.is_empty());
        assert!(!ops.parents.contains(&2));
    }

    #[test]
    fn icon_view_image_and_list_item_select_as_before() {
        for role in ["AXImage", "AXListItem"] {
            let mut ops = fake(&[Some(role)], &[Some(false)]);
            assert_eq!(
                select_with(&mut ops, 0),
                SelectAttempt::Confirmed(role.into(), kAXErrorSuccess, WriteOutcome::Delivered)
            );
        }
    }

    #[test]
    fn label_child_climbs_to_its_row() {
        let mut ops = fake(&[Some("AXStaticText"), Some("AXRow")], &[None, Some(false)]);
        assert_eq!(
            select_with(&mut ops, 0),
            SelectAttempt::Confirmed("AXRow".into(), kAXErrorSuccess, WriteOutcome::Delivered)
        );
        let mut ops = fake(&[Some("AXStaticText"), Some("AXRow")], &[None, Some(false)]);
        let (role, item) = selection_target_with(&mut ops, 0).expect("selection target");
        assert_eq!(item, 1);
        assert!(ops.writes.is_empty());
        assert_eq!(
            select_target_with(&mut ops, &item, role),
            SelectAttempt::Confirmed("AXRow".into(), kAXErrorSuccess, WriteOutcome::Delivered)
        );
        assert_eq!(ops.writes, [1]);
    }

    #[test]
    fn a_cell_label_child_reaches_its_row() {
        let mut ops = fake(
            &[
                Some("AXStaticText"),
                Some("AXCell"),
                Some("AXRow"),
                Some("AXRow"),
            ],
            &[None, None, Some(false), Some(false)],
        );
        assert_eq!(
            select_with(&mut ops, 0),
            SelectAttempt::Confirmed("AXRow".into(), kAXErrorSuccess, WriteOutcome::Delivered)
        );
        assert_eq!(ops.writes, [2]);
    }

    #[test]
    fn eight_level_cap_kept() {
        let mut ops = fake(&[Some("AXGroup"); 9], &[None; 9]);
        assert_eq!(selection_state_with(&mut ops, 0), None);
        assert_eq!(ops.parents, [0, 1, 2, 3, 4, 5, 6]);
    }
}

#[cfg(test)]
mod climb_limit_tests {
    use super::*;

    #[derive(Default)]
    struct FakeSelection {
        roles: Vec<Option<&'static str>>,
        selected: Vec<Option<bool>>,
        reads: Vec<usize>,
        writes: Vec<usize>,
        centers: Vec<usize>,
        parents: Vec<usize>,
        write_succeeds: bool,
    }
    impl SelectionOps for FakeSelection {
        type Element = usize;
        fn role(&mut self, n: &usize) -> Option<String> {
            self.roles[*n].map(str::to_owned)
        }
        fn parent(&mut self, n: &usize) -> Option<usize> {
            self.parents.push(*n);
            (*n + 1 < self.roles.len()).then_some(*n + 1)
        }
        fn selected(&mut self, n: &usize) -> Option<bool> {
            self.reads.push(*n);
            self.selected[*n]
        }
        fn select(&mut self, n: &usize) -> Result<(), AXError> {
            self.writes.push(*n);
            if self.write_succeeds {
                Ok(())
            } else {
                Err(kAXErrorCannotComplete)
            }
        }
        fn center(&mut self, n: &usize) -> Option<(f64, f64)> {
            self.centers.push(*n);
            Some((*n as f64, 0.0))
        }
    }
    fn fake(role: Option<&'static str>, selected: Option<bool>) -> FakeSelection {
        FakeSelection {
            roles: vec![role, Some("AXRow")],
            selected: vec![selected, Some(true)],
            ..Default::default()
        }
    }

    #[test]
    fn five_traversals_never_use_an_outer_item_for_an_item_or_unknown_start() {
        for role in [
            None,
            Some("AXUnknown"),
            Some(""),
            Some("AXRow"),
            Some("AXCell"),
            Some("AXListItem"),
            Some("AXImage"),
        ] {
            // A failed write or unreadable selection cannot fall through to the outer item.
            let mut ops = fake(role, Some(false));
            assert!(matches!(
                select_with(&mut ops, 0),
                SelectAttempt::NotAttempted | SelectAttempt::WriteSentUnconfirmed(_, _, _)
            ));
            assert!(ops.parents.is_empty());
            assert!(ops.writes.iter().all(|n| *n == 0));
            let mut ops = fake(role, None);
            assert_eq!(selection_state_with(&mut ops, 0), None);
            assert!(ops.parents.is_empty());
            let mut ops = fake(role, None);
            assert!(selection_target_with(&mut ops, 0).is_none());
            assert!(ops.parents.is_empty());
            let mut ops = fake(role, None);
            assert_eq!(selection_center_with(&mut ops, 0), None);
            assert!(ops.parents.is_empty());
            assert!(ops.centers.is_empty());
            let mut ops = fake(role, Some(false));
            let (before, _) = selection_snapshot_with(&mut ops, 0);
            assert!(ops.parents.is_empty());
            assert!(before.iter().all(|(n, _)| *n == 0));
            // Only the outer item changes: no captured target transition exists.
            ops.selected[1] = Some(true);
            assert!(!before
                .iter()
                .any(|(n, selected)| !selected && ops.selected[*n] == Some(true)));
        }
    }

    #[test]
    fn selection_element_owns_each_retain_once() {
        use core_foundation::base::{CFGetRetainCount, TCFType};
        use core_foundation::string::CFString;
        let value = CFString::new("selection-element-test");
        let ptr = value.as_concrete_TypeRef() as CFTypeRef;
        let baseline = unsafe { CFGetRetainCount(ptr) };
        let original = unsafe { SelectionElement::retain(ptr as AXUIElementRef) };
        let cloned = original.clone();
        assert_eq!(unsafe { CFGetRetainCount(ptr) }, baseline + 2);
        drop(original);
        assert_eq!(unsafe { CFGetRetainCount(ptr) }, baseline + 1);
        let raw = cloned.into_raw();
        assert_eq!(unsafe { CFGetRetainCount(ptr) }, baseline + 1);
        unsafe { CFRelease(raw as CFTypeRef) };
        assert_eq!(unsafe { CFGetRetainCount(ptr) }, baseline);
    }

    #[test]
    fn a_label_child_still_climbs_to_its_row() {
        let mut ops = fake(Some("AXStaticText"), None);
        assert_eq!(
            selection_state_with(&mut ops, 0),
            Some(("AXRow".into(), true))
        );
        assert_eq!(ops.parents, [0]);
    }

    #[test]
    fn an_item_target_never_climbs() {
        for role in [
            None,
            Some(""),
            Some("AXUnknown"),
            Some("AXRow"),
            Some("AXCell"),
            Some("AXListItem"),
            Some("AXImage"),
        ] {
            assert_eq!(climb_limit(role), 1, "{role:?}");
        }
    }

    #[test]
    fn baseline_label_children_use_eight_steps() {
        for role in [Some("AXStaticText"), Some("AXTextField")] {
            assert_eq!(climb_limit(role), 8);
        }
    }
}
