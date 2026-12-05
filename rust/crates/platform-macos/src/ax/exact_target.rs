// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Fresh exact-target acquisition for background input decisions.
//!
//! Gathers the facts [`cua_driver_core::background_input`] needs about one
//! requested `(pid, CGWindowID)` immediately before a background mutation:
//! WindowServer ownership, fresh `AXWindows` membership (mapped through
//! `_AXUIElementGetWindow`), minimized/hidden state, competing same-pid AX
//! top-level keyboard destinations, and addressed-element ancestry. All reads are
//! bounded and fail closed — an unreadable fact never unlocks a route.

use core_foundation::base::{CFEqual, CFRelease, CFRetain, CFTypeRef};
use cua_driver_core::background_input::{
    BackgroundTargetFacts, ElementAncestry, WindowServerOwnership,
};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use super::bindings::{
    attr_is_absent, ax_get_window_id, copy_ax_windows, copy_ax_windows_including, copy_bool_attr,
    copy_children, copy_children_checked, copy_children_limited, copy_element_attr,
    copy_string_attr, focused_element_of_pid, AXUIElementCreateApplication, AXUIElementRef,
    AXUIElementSetMessagingTimeout,
};
use super::snapshot::RetainedElement;
use crate::windows::{describe_window, resolve_window_owner, WindowOwner};

/// Bounded `AXParent` ascent used when an element does not expose `AXWindow`.
const MAX_ANCESTRY_DEPTH: usize = 40;

/// Bounded sheet chain followed when mapping a sheet to its parent window.
const MAX_SHEET_NESTING: usize = 8;

#[derive(Debug)]
pub(crate) struct ContextMenuElement(pub(crate) usize);
impl Drop for ContextMenuElement {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0 as CFTypeRef) }
    }
}
impl Clone for ContextMenuElement {
    fn clone(&self) -> Self {
        unsafe { CFRetain(self.0 as CFTypeRef) };
        Self(self.0)
    }
}

struct ContextMenuRecord {
    session: String,
    generation: u64,
    pid: i32,
    window_id: u32,
    target: Option<ContextMenuElement>,
    menu: ContextMenuElement,
}

#[derive(Default)]
struct ContextMenuRegistry {
    next_id: u64,
    records: HashMap<u64, ContextMenuRecord>,
    generations: HashMap<String, u64>,
}

static CONTEXT_MENUS: LazyLock<Mutex<ContextMenuRegistry>> =
    LazyLock::new(|| Mutex::new(ContextMenuRegistry::default()));

fn generation(registry: &ContextMenuRegistry, session: &str) -> u64 {
    registry.generations.get(session).copied().unwrap_or(0)
}

pub(crate) fn context_menu_generation(session: &str) -> u64 {
    let registry = CONTEXT_MENUS.lock().unwrap();
    generation(&registry, session)
}

pub(crate) fn register_context_menu(
    session: &str,
    expected_generation: u64,
    pid: i32,
    window_id: u32,
    target: Option<ContextMenuElement>,
    menu: usize,
) -> Option<u64> {
    let mut registry = CONTEXT_MENUS.lock().unwrap();
    if generation(&registry, session) != expected_generation {
        return None;
    }
    registry.next_id += 1;
    let id = registry.next_id;
    registry.records.insert(
        id,
        ContextMenuRecord {
            session: session.to_owned(),
            generation: expected_generation,
            pid,
            window_id,
            target,
            menu: ContextMenuElement(menu),
        },
    );
    Some(id)
}

pub(crate) fn context_menu_for_close(
    session: &str,
    pid: i32,
    window_id: u32,
    opener_id: u64,
) -> Option<(ContextMenuElement, Option<ContextMenuElement>)> {
    let registry = CONTEXT_MENUS.lock().unwrap();
    let record = registry.records.get(&opener_id)?;
    (record.session == session
        && record.generation == generation(&registry, session)
        && record.pid == pid
        && record.window_id == window_id)
        .then(|| (record.menu.clone(), record.target.clone()))
}

pub(crate) fn finish_context_menu_close(opener_id: u64) {
    CONTEXT_MENUS.lock().unwrap().records.remove(&opener_id);
}

pub(crate) fn end_context_menu_session(session: &str) {
    let mut registry = CONTEXT_MENUS.lock().unwrap();
    *registry.generations.entry(session.to_owned()).or_default() += 1;
    registry
        .records
        .retain(|_, record| record.session != session);
}

pub(crate) fn revive_context_menu_session(session: &str) {
    let mut registry = CONTEXT_MENUS.lock().unwrap();
    *registry.generations.entry(session.to_owned()).or_default() += 1;
}

unsafe fn menu_has_opener_record(pid: i32, window_id: u32, menu: AXUIElementRef) -> bool {
    let registry = CONTEXT_MENUS.lock().unwrap();
    registry.records.values().any(|record| {
        record.pid == pid
            && record.window_id == window_id
            && CFEqual(record.menu.0 as CFTypeRef, menu as CFTypeRef) != 0
    })
}

/// Elements a search of the target window's subtree for a detached menu may
/// visit (see [`in_menu_listed_by_window`]).
const MAX_MENU_SEARCH_NODES: usize = 4096;

/// Resolve the CGWindowID of the top-level AX window that owns `element`.
///
/// Prefers the element's `AXWindow` attribute and falls back to a bounded
/// `AXParent` walk. `None` means ancestry could not be proven — callers must
/// treat that as "not the requested window", never as a wildcard.
///
/// A sheet is its own WindowServer window (and a remote Open/Save panel's
/// content lives in yet another, service-owned one), but it is modal to the
/// window it is attached to and is observed inside that window's snapshot.
/// An element under an `AXSheet` therefore answers to the sheet and to the
/// sheet's parent window when AX proves that parent (issue #4392). AppKit
/// reports such an element's `AXWindow` as the parent window, so while that
/// window has a sheet the `AXParent` chain decides.
///
/// # Safety
///
/// `element` must be a valid `AXUIElementRef` for the duration of the call.
pub unsafe fn element_window_ids(element: AXUIElementRef) -> Option<AxWindowId> {
    if let Some(window) = copy_element_attr(element, "AXWindow") {
        let mut window_id = owning_window_ids(window);
        if has_sheet(window) {
            window_id = nearest_window_ancestor(element).or(window_id);
        }
        CFRelease(window as CFTypeRef);
        if window_id.is_some() {
            return window_id;
        }
    }
    nearest_window_ancestor(element)
}

/// GOAT: the top-level window an element counts toward (`root` of
/// [`element_window_ids`]): an `AXWindow` maps to itself and anything inside
/// an `AXSheet` to the window the sheet is attached to. GOAT's sheet gates
/// prove sheet membership separately (`element_in_requested_sheet`).
///
/// # Safety
///
/// `element` must be a valid `AXUIElementRef` for the duration of the call.
pub unsafe fn element_window_id(element: AXUIElementRef) -> Option<u32> {
    element_window_ids(element).map(|window| window.root)
}

/// Whether one of `window`'s children is an `AXSheet`.
///
/// # Safety
///
/// `window` must be a valid `AXUIElementRef`.
unsafe fn has_sheet(window: AXUIElementRef) -> bool {
    let mut found = false;
    for child in copy_children(window) {
        found = found || copy_string_attr(child, "AXRole").as_deref() == Some("AXSheet");
        CFRelease(child as CFTypeRef);
    }
    found
}

/// Ascend `AXParent` from `element` to the nearest window or sheet and map it.
///
/// # Safety
///
/// `element` must be a valid `AXUIElementRef`.
unsafe fn nearest_window_ancestor(element: AXUIElementRef) -> Option<AxWindowId> {
    let mut current: AXUIElementRef = element;
    let mut owned = false;
    let mut resolved = None;
    for _ in 0..MAX_ANCESTRY_DEPTH {
        match copy_string_attr(current, "AXRole").as_deref() {
            Some("AXWindow") | Some("AXSheet") => {
                resolved = owning_window_ids(current);
                break;
            }
            Some("AXApplication") | None => break,
            _ => {}
        }
        let parent = copy_element_attr(current, "AXParent");
        if owned {
            CFRelease(current as CFTypeRef);
        }
        {
            let parent = parent?;
            current = parent;
            owned = true;
        }
    }
    if owned {
        CFRelease(current as CFTypeRef);
    }
    resolved
}

/// Decide an addressed element's ancestry from what was read about it.
fn element_ancestry(
    window: Option<u32>,
    in_app_menu_bar: bool,
    in_listed_menu: bool,
    requested: u32,
) -> ElementAncestry {
    match window {
        Some(id) if id == requested => ElementAncestry::ProvenDescendant,
        Some(_) => ElementAncestry::OutsideTargetWindow,
        None if in_app_menu_bar => ElementAncestry::ProvenDescendant,
        None if in_listed_menu => ElementAncestry::ProvenSemanticOnly,
        None => ElementAncestry::Unproven,
    }
}

/// Whether `element` sits under the application's own `AXMenuBar`: a bounded
/// `AXParent` ascent that must end at the same menu bar element the
/// application reports.
///
/// # Safety
///
/// `app` and `element` must be valid `AXUIElementRef`s.
unsafe fn element_in_app_menu_bar(app: AXUIElementRef, element: AXUIElementRef) -> bool {
    let Some(menu_bar) = copy_element_attr(app, "AXMenuBar") else {
        return false;
    };
    let mut current = element;
    let mut owned = false;
    let mut found = false;
    for _ in 0..MAX_ANCESTRY_DEPTH {
        if core_foundation::base::CFEqual(current as CFTypeRef, menu_bar as CFTypeRef) != 0 {
            found = true;
            break;
        }
        if matches!(
            copy_string_attr(current, "AXRole").as_deref(),
            Some("AXWindow") | Some("AXSheet") | Some("AXApplication") | None
        ) {
            break;
        }
        let parent = copy_element_attr(current, "AXParent");
        if owned {
            CFRelease(current as CFTypeRef);
        }
        match parent {
            Some(parent) => {
                current = parent;
                owned = true;
            }
            None => {
                owned = false;
                break;
            }
        }
    }
    if owned {
        CFRelease(current as CFTypeRef);
    }
    CFRelease(menu_bar as CFTypeRef);
    found
}

unsafe fn element_in_recorded_top_level_menu(
    _app: AXUIElementRef,
    element: AXUIElementRef,
    pid: i32,
    window_id: u32,
) -> bool {
    let mut current = element;
    let mut owned = false;
    let mut found = false;
    for _ in 0..MAX_ANCESTRY_DEPTH {
        if copy_string_attr(current, "AXRole").as_deref() == Some("AXMenu") {
            if let Some(parent) = copy_element_attr(current, "AXParent") {
                found = menu_has_opener_record(pid, window_id, current);
                CFRelease(parent as CFTypeRef);
            }
            break;
        }
        if matches!(
            copy_string_attr(current, "AXRole").as_deref(),
            Some("AXWindow") | Some("AXSheet") | Some("AXApplication") | None
        ) {
            break;
        }
        let parent = copy_element_attr(current, "AXParent");
        if owned {
            CFRelease(current as CFTypeRef);
        }
        match parent {
            Some(parent) => {
                current = parent;
                owned = true;
            }
            None => {
                owned = false;
                break;
            }
        }
    }
    if owned {
        CFRelease(current as CFTypeRef);
    }
    found
}

/// The window ids an AX window or sheet answers to: its own CGWindowID and
/// the top-level window it is attached to. A window is both. A sheet is its
/// own WindowServer window but is modal to its parent, so input addressed to
/// the parent reaches it, while input addressed to the sheet must not reach
/// the parent (issue #4392).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AxWindowId {
    pub own: u32,
    pub root: u32,
}

impl AxWindowId {
    pub fn window(id: u32) -> Self {
        Self { own: id, root: id }
    }

    /// Whether a request addressed to `window_id` covers this window.
    pub fn is(self, window_id: u32) -> bool {
        self.own == window_id || self.root == window_id
    }
}

/// Map a window-role AX element to the ids it answers to: an `AXWindow` to
/// itself, an `AXSheet` to itself and the window it is attached to (see
/// [`element_window_id`]).
///
/// # Safety
///
/// `window` must be a valid `AXUIElementRef` for the duration of the call.
pub(crate) unsafe fn owning_window_ids(window: AXUIElementRef) -> Option<AxWindowId> {
    resolve_owning_window(
        RetainedElement::retain(window as usize),
        MAX_SHEET_NESTING,
        role_of,
        parent_of,
        |element| ax_get_window_id(element.as_ptr() as AXUIElementRef),
    )
}

fn role_of(element: &RetainedElement) -> Option<String> {
    // SAFETY: a RetainedElement holds a +1 reference on a live element.
    unsafe { copy_string_attr(element.as_ptr() as AXUIElementRef, "AXRole") }
}

fn parent_of(element: &RetainedElement) -> Option<RetainedElement> {
    // SAFETY: as above; copy_element_attr returned +1, handed over here.
    unsafe {
        copy_element_attr(element.as_ptr() as AXUIElementRef, "AXParent").map(|parent| {
            let retained = RetainedElement::retain(parent as usize);
            CFRelease(parent as CFTypeRef);
            retained
        })
    }
}

/// The menu of a menu item whose `AXMenu` parent has no readable `AXParent`.
/// A Mac Catalyst pop-up's menu has this shape: it is its own WindowServer
/// window and names no window upward. Anything else, including an unreadable
/// role, is `None`.
fn parentless_menu<E>(
    item: E,
    role: impl Fn(&E) -> Option<String>,
    parent: impl Fn(&E) -> Option<E>,
) -> Option<E> {
    if role(&item)? != "AXMenuItem" {
        return None;
    }
    let menu = parent(&item)?;
    (role(&menu)? == "AXMenu" && parent(&menu).is_none()).then_some(menu)
}

/// Whether `element` is an item of a menu that names no window (see
/// [`parentless_menu`]).
///
/// # Safety
///
/// `element` must be a valid `AXUIElementRef` for the duration of the call.
pub unsafe fn in_parentless_menu(element: AXUIElementRef) -> bool {
    parentless_menu(
        RetainedElement::retain(element as usize),
        role_of,
        parent_of,
    )
    .is_some()
}

/// [`parentless_menu`], kept only when the menu answers both `AXParent` and
/// `AXWindow` as absent. A failed read of either is not proof the menu names
/// no window.
fn detached_menu<E>(
    item: E,
    role: impl Fn(&E) -> Option<String>,
    parent: impl Fn(&E) -> Option<E>,
    absent: impl Fn(&E, &str) -> bool,
) -> Option<E> {
    parentless_menu(item, role, parent)
        .filter(|menu| absent(menu, "AXParent") && absent(menu, "AXWindow"))
}

fn is_absent(element: &RetainedElement, attr: &str) -> bool {
    // SAFETY: a RetainedElement holds a +1 reference on a live element.
    unsafe { attr_is_absent(element.as_ptr() as AXUIElementRef, attr) }
}

/// Whether `element` is an item of a menu that names no window (see
/// [`detached_menu`]) and that window `window_id`'s own AX subtree lists.
/// A Mac Catalyst pop-up's menu is reachable only downward: the window's root
/// group lists it among its children (issue #4619). The search is breadth
/// first and reads at most [`MAX_MENU_SEARCH_NODES`] elements; a menu not
/// found within that budget stays unproven.
///
/// # Safety
///
/// `app` and `element` must be valid `AXUIElementRef`s.
unsafe fn in_menu_listed_by_window(
    app: AXUIElementRef,
    window_id: u32,
    element: AXUIElementRef,
) -> bool {
    let Some(menu) = detached_menu(
        RetainedElement::retain(element as usize),
        role_of,
        parent_of,
        is_absent,
    ) else {
        return false;
    };
    let mut listed = false;
    for window in copy_ax_windows(app) {
        if !listed && ax_get_window_id(window) == Some(window_id) {
            listed = subtree_contains(
                RetainedElement::retain(window as usize),
                &menu,
                children_of,
                |a, b| {
                    core_foundation::base::CFEqual(a.as_ptr() as CFTypeRef, b.as_ptr() as CFTypeRef)
                        != 0
                },
                MAX_MENU_SEARCH_NODES,
            );
        }
        CFRelease(window as CFTypeRef);
    }
    listed
}

fn children_of(element: &RetainedElement, max: usize) -> Vec<RetainedElement> {
    // SAFETY: as in parent_of; copy_children_limited returns +1 references.
    unsafe {
        copy_children_limited(element.as_ptr() as AXUIElementRef, max)
            .into_iter()
            .map(|child| {
                let retained = RetainedElement::retain(child as usize);
                CFRelease(child as CFTypeRef);
                retained
            })
            .collect()
    }
}

/// Whether `target` is `root` or one of its descendants, searched breadth
/// first. At most `max_nodes` elements are taken in, and `children` is asked
/// for no more than the room left; past that the answer is `false`, never a
/// guess.
fn subtree_contains<E>(
    root: E,
    target: &E,
    children: impl Fn(&E, usize) -> Vec<E>,
    same: impl Fn(&E, &E) -> bool,
    max_nodes: usize,
) -> bool {
    let mut queue = std::collections::VecDeque::from([root]);
    let mut taken = 1;
    while let Some(node) = queue.pop_front() {
        if same(&node, target) {
            return true;
        }
        let room = max_nodes.saturating_sub(taken);
        if room == 0 {
            continue;
        }
        let next = children(&node, room).into_iter().take(room);
        let before = queue.len();
        queue.extend(next);
        taken += queue.len() - before;
    }
    false
}

/// Pure sheet-to-parent resolution behind [`owning_window_id`].
///
/// A sheet whose parent is not a window (or a sheet attached to another
/// sheet) is followed up to `max_nesting` levels. When no parent window is
/// proven, the sheet is its own root: that never names a different window
/// than before, so it can only stay refused, never widen.
fn resolve_owning_window<E>(
    start: E,
    max_nesting: usize,
    role: impl Fn(&E) -> Option<String>,
    parent: impl Fn(&E) -> Option<E>,
    window_id: impl Fn(&E) -> Option<u32>,
) -> Option<AxWindowId> {
    let own = window_id(&start);
    let mut current = start;
    let mut root = None;
    for _ in 0..=max_nesting {
        match role(&current).as_deref() {
            Some("AXSheet") => {}
            Some("AXWindow") => {
                root = window_id(&current);
                break;
            }
            _ => break,
        }
        match parent(&current) {
            Some(next) => current = next,
            None => break,
        }
    }
    match (own, root) {
        (Some(own), Some(root)) => Some(AxWindowId { own, root }),
        (Some(id), None) | (None, Some(id)) => Some(AxWindowId::window(id)),
        (None, None) => None,
    }
}

/// Whether an attached sheet blocks `element` from input.
///
/// Element ownership maps a sheet's controls to the window it is attached to
/// (issue #4392), so a token taken from that window before a sheet opened
/// still passes the ownership checks while the sheet is modal over it (issue
/// #4697). This walks `AXParent` from the element and reports a block when a
/// window or sheet on the way has an `AXSheet` child the element is not
/// inside. An `AXMenu` that answers `AXParent` as absent ends the walk clear;
/// a failed read of it does not. Which window the element belongs to is the
/// exact-target gate's question, not this one. `None` means a role, parent or
/// child list could not be read; callers refuse.
///
/// # Safety
///
/// `element` must be a valid `AXUIElementRef` for the duration of the call.
pub unsafe fn element_blocked_by_sheet(element: AXUIElementRef) -> Option<bool> {
    blocked_by_sheet(
        RetainedElement::retain(element as usize),
        role_of,
        parent_of,
        is_absent,
        |element| unsafe {
            let children =
                super::bindings::copy_children_for_sheet_check(element.as_ptr() as AXUIElementRef)?;
            Some(
                children
                    .into_iter()
                    .map(|child| {
                        let retained = RetainedElement::retain(child as usize);
                        CFRelease(child as CFTypeRef);
                        retained
                    })
                    .collect(),
            )
        },
        |a, b| unsafe {
            core_foundation::base::CFEqual(a.as_ptr() as CFTypeRef, b.as_ptr() as CFTypeRef) != 0
        },
    )
}

/// The ancestry walk behind [`element_blocked_by_sheet`], over any element
/// type so tests can drive it with a fake tree.
fn blocked_by_sheet<E>(
    start: E,
    role: impl Fn(&E) -> Option<String>,
    parent: impl Fn(&E) -> Option<E>,
    absent: impl Fn(&E, &str) -> bool,
    children: impl Fn(&E) -> Option<Vec<E>>,
    same: impl Fn(&E, &E) -> bool,
) -> Option<bool> {
    let mut ancestry = vec![start];
    for _ in 0..MAX_ANCESTRY_DEPTH {
        let current = ancestry.last()?;
        let current_role = role(current)?;
        if matches!(current_role.as_str(), "AXWindow" | "AXSheet") {
            for child in children(current)? {
                if role(&child)? == "AXSheet" && !ancestry.iter().any(|a| same(a, &child)) {
                    return Some(true);
                }
            }
        }
        if matches!(current_role.as_str(), "AXWindow" | "AXApplication") {
            return Some(false);
        }
        let Some(next) = parent(current) else {
            // A context or Catalyst menu has no parent and draws above every
            // window, so no sheet can cover it.
            return (current_role == "AXMenu" && absent(current, "AXParent")).then_some(false);
        };
        if ancestry.iter().any(|a| same(a, &next)) {
            return None;
        }
        ancestry.push(next);
    }
    None
}

/// The process's focused AX element, but only when it provably belongs to the
/// requested window. Returns a retained element the caller must release.
///
/// This is the only focused-element reader background window-scoped keyboard
/// paths may use: a PID-global focused element can belong to a sibling window,
/// and sibling state must never address or confirm the requested target.
///
/// # Safety
///
/// Caller must `CFRelease` the returned element.
pub unsafe fn focused_element_in_window(pid: i32, window_id: u32) -> Option<AXUIElementRef> {
    let element = focused_element_of_pid(pid)?;
    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        CFRelease(element as CFTypeRef);
        return None;
    }
    let requested = sheet_parent_window_id(app, pid, window_id).unwrap_or(window_id);
    CFRelease(app as CFTypeRef);
    if requested != window_id && !element_in_requested_sheet(element, window_id) {
        CFRelease(element as CFTypeRef);
        return None;
    }
    if element_window_id(element) == Some(requested) {
        Some(element)
    } else {
        CFRelease(element as CFTypeRef);
        None
    }
}

unsafe fn sheet_parent_window_id(
    app: AXUIElementRef,
    pid: i32,
    sheet_window_id: u32,
) -> Option<u32> {
    let windows = copy_ax_windows_including(app, pid, sheet_window_id);
    // A window AX lists with the role AXWindow is a plain window and never a
    // sheet (a sheet is an AXSheet child of its window): there is no parent to
    // find, so skip reading the children of every window. This runs before
    // every key and in every background gate.
    let plain_window = windows.iter().any(|&window| {
        ax_get_window_id(window) == Some(sheet_window_id)
            && copy_string_attr(window, "AXRole").as_deref() == Some("AXWindow")
    });
    if plain_window {
        for window in windows {
            CFRelease(window as CFTypeRef);
        }
        return None;
    }
    let mut found = None;
    for window in windows {
        if found.is_none() {
            if let Some(children) = copy_children_checked(window) {
                for child in children {
                    if copy_string_attr(child, "AXRole").as_deref() == Some("AXSheet")
                        && ax_get_window_id(child) == Some(sheet_window_id)
                    {
                        found = ax_get_window_id(window);
                    }
                    CFRelease(child as CFTypeRef);
                }
            }
        }
        CFRelease(window as CFTypeRef);
    }
    found
}

/// The window `sheet_window_id` is attached to as an `AXSheet`, or `None`
/// when it is not a sheet of one of `pid`'s windows.
pub fn sheet_parent_of(pid: i32, sheet_window_id: u32) -> Option<u32> {
    // SAFETY: the application element is created and released here.
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        let parent = sheet_parent_window_id(app, pid, sheet_window_id);
        CFRelease(app as CFTypeRef);
        parent
    }
}

unsafe fn element_in_requested_sheet(element: AXUIElementRef, sheet_window_id: u32) -> bool {
    let mut current = element;
    let mut owned = false;
    for _ in 0..MAX_ANCESTRY_DEPTH {
        if copy_string_attr(current, "AXRole").as_deref() == Some("AXSheet") {
            let found = ax_get_window_id(current) == Some(sheet_window_id);
            if owned {
                CFRelease(current as CFTypeRef);
            }
            return found;
        }
        let parent = copy_element_attr(current, "AXParent");
        if owned {
            CFRelease(current as CFTypeRef);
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
        CFRelease(current as CFTypeRef);
    }
    false
}

/// Classification of whether a window-scoped keyboard action conflicts with
/// the addressed element's window or a competing sibling window's focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowFocusConflict {
    /// Neither the addressed element nor the process's focused element/window
    /// belongs to a different window of the same PID.
    Clear,
    /// An explicitly addressed element resolved outside `target_window_id`
    /// (or its window ancestry could not be proven).
    AddressedElementOutsideWindow {
        target_window_id: u32,
        actual_window_id: Option<u32>,
    },
    /// The process's focused element or `AXFocusedWindow` belongs to a
    /// sibling window (`sibling_window_id != target_window_id`), so a
    /// process-scoped key event risks landing in that sibling window.
    SiblingWindowFocused {
        target_window_id: u32,
        sibling_window_id: u32,
    },
    /// The target is a sheet and the process's focused element could not be
    /// proven to sit inside it (unreadable, or in the sheet's parent outside
    /// the sheet): a key could reach the parent's content.
    SheetFocusUnproven { sheet_window_id: u32 },
}

/// Pure decision for [`check_window_focus_conflict`].
///
/// `target_is_sheet`: the target is an `AXSheet` with its own CGWindowID.
/// AX maps every element of a sheet to the window it is attached to, so the
/// caller reports an element proven inside the requested sheet as
/// `target_window_id`. For a sheet target that proof is required: an
/// unreadable focused element refuses instead of passing as "no conflict".
/// `AXFocusedWindow` must still name the sheet itself.
pub fn decide_window_focus_conflict(
    target_window_id: u32,
    addressed_element_window: Option<Option<u32>>,
    addressed_in_menu_bar: bool,
    focused_element_window: Option<u32>,
    focused_window_id: Option<u32>,
    target_is_sheet: bool,
) -> WindowFocusConflict {
    if let Some(actual) = addressed_element_window {
        match actual {
            Some(wid) if wid == target_window_id => {}
            None if addressed_in_menu_bar => {}
            other => {
                return WindowFocusConflict::AddressedElementOutsideWindow {
                    target_window_id,
                    actual_window_id: other,
                };
            }
        }
    }
    if let Some(sibling_window_id) = focused_element_window.filter(|&w| w != target_window_id) {
        if target_is_sheet {
            return WindowFocusConflict::SheetFocusUnproven {
                sheet_window_id: target_window_id,
            };
        }
        return WindowFocusConflict::SiblingWindowFocused {
            target_window_id,
            sibling_window_id,
        };
    }
    if target_is_sheet && focused_element_window.is_none() {
        return WindowFocusConflict::SheetFocusUnproven {
            sheet_window_id: target_window_id,
        };
    }
    // A sheet's key window must be read as the sheet itself.
    if target_is_sheet && focused_window_id.is_none() {
        return WindowFocusConflict::SheetFocusUnproven {
            sheet_window_id: target_window_id,
        };
    }
    if let Some(sibling_window_id) = focused_window_id.filter(|&w| w != target_window_id) {
        return WindowFocusConflict::SiblingWindowFocused {
            target_window_id,
            sibling_window_id,
        };
    }
    WindowFocusConflict::Clear
}

/// The window an element counts toward for a keyboard target: the requested
/// sheet itself when the element is proven inside it, else its owning window
/// (which for any sheet element is the sheet's parent).
unsafe fn keyboard_element_window(
    element: AXUIElementRef,
    target_window_id: u32,
    sheet_parent: Option<u32>,
) -> Option<u32> {
    let window = element_window_id(element);
    if sheet_parent.is_some()
        && window == sheet_parent
        && element_in_requested_sheet(element, target_window_id)
    {
        return Some(target_window_id);
    }
    window
}

/// Inspect live AX state immediately before a window-scoped keyboard dispatch
/// to verify that neither the addressed element nor the process's current
/// focus belongs to a sibling window of `pid`.
pub fn check_window_focus_conflict(
    pid: i32,
    target_window_id: u32,
    addressed_element_ptr: Option<usize>,
) -> WindowFocusConflict {
    check_window_focus_conflict_impl(pid, target_window_id, addressed_element_ptr, None)
}

pub(crate) fn check_window_focus_conflict_with_sample(
    pid: i32,
    target_window_id: u32,
    addressed_element_ptr: Option<usize>,
    focused_window_id: Option<u32>,
) -> WindowFocusConflict {
    check_window_focus_conflict_impl(
        pid,
        target_window_id,
        addressed_element_ptr,
        Some(focused_window_id),
    )
}

fn check_window_focus_conflict_impl(
    pid: i32,
    target_window_id: u32,
    addressed_element_ptr: Option<usize>,
    focused_window_sample: Option<Option<u32>>,
) -> WindowFocusConflict {
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return match addressed_element_ptr {
                Some(_) => WindowFocusConflict::AddressedElementOutsideWindow {
                    target_window_id,
                    actual_window_id: None,
                },
                None => WindowFocusConflict::Clear,
            };
        }
        let sheet_parent = sheet_parent_window_id(app, pid, target_window_id);
        let (addressed_window, in_menu_bar) = match addressed_element_ptr {
            Some(ptr) => {
                let el = ptr as AXUIElementRef;
                let win = keyboard_element_window(el, target_window_id, sheet_parent);
                let menu = win.is_none() && element_in_app_menu_bar(app, el);
                (Some(win), menu)
            }
            None => (None, false),
        };
        let focused_element_window = focused_element_of_pid(pid).and_then(|focused| {
            let win = keyboard_element_window(focused, target_window_id, sheet_parent);
            CFRelease(focused as CFTypeRef);
            win
        });
        let focused_window_id = focused_window_sample.unwrap_or_else(|| {
            copy_element_attr(app, "AXFocusedWindow").and_then(|window| {
                let wid = ax_get_window_id(window);
                CFRelease(window as CFTypeRef);
                wid
            })
        });
        CFRelease(app as CFTypeRef);
        decide_window_focus_conflict(
            target_window_id,
            addressed_window,
            in_menu_bar,
            focused_element_window,
            focused_window_id,
            sheet_parent.is_some(),
        )
    }
}

/// One fresh `AXWindows` row: the mapped CGWindowID plus its minimized state.
/// `minimized: None` means the attribute could not be read — unknown, not
/// "not minimized".
struct AxWindowRecord {
    window_id: u32,
    minimized: Option<bool>,
}

/// Map the application's fresh `AXWindows` — plus the requested window when it
/// is on another Space — through `_AXUIElementGetWindow`. Windows whose id the
/// SPI cannot resolve are omitted: an unmappable window can never satisfy an
/// exact-target requirement.
unsafe fn ax_window_records(app: AXUIElementRef, pid: i32, window_id: u32) -> Vec<AxWindowRecord> {
    copy_ax_windows_including(app, pid, window_id)
        .into_iter()
        .filter_map(|window| {
            let record = ax_get_window_id(window).map(|window_id| AxWindowRecord {
                window_id,
                minimized: copy_bool_attr(window, "AXMinimized"),
            });
            CFRelease(window as CFTypeRef);
            record
        })
        .collect()
}

/// One same-session WindowServer row as the keyboard-ambiguity count sees it.
struct WindowServerRow {
    pid: i32,
    window_id: u32,
    /// On screen and of real size. An ordered-out window (LibreOffice's
    /// `VCL ImplGetDefaultWindow`, a closed Chrome omnibox popup) cannot be
    /// the key window, so process-scoped keys can never reach it.
    visible: bool,
}

/// Count independently AX-mapped, visible, non-minimized sibling top-level
/// windows that could receive process-scoped key events instead of the target.
///
/// WindowServer may expose several layer-0 compositor surfaces for one native
/// Electron, Tauri, or WebKit window. A raw same-pid CGWindow row is therefore
/// not enough to prove another process-scoped keyboard destination. Requiring a
/// fresh `AXWindows` mapping preserves the fail-closed two-window guard while
/// ignoring render surfaces that cannot independently become the AX key window.
///
/// AppKit sends a process's key events to its key window. When AX proves the
/// target is that window (`target_is_key`), no sibling can receive them, so a
/// sibling such as an open omnibox popup does not make the target ambiguous.
fn count_competing_keyboard_destinations(
    pid: i32,
    target_window_id: u32,
    window_server_rows: impl IntoIterator<Item = WindowServerRow>,
    ax_records: &[AxWindowRecord],
    target_is_key: bool,
) -> usize {
    if target_is_key {
        return 0;
    }
    window_server_rows
        .into_iter()
        .filter(|row| {
            row.pid == pid
                && row.window_id != target_window_id
                && row.visible
                && ax_records.iter().any(|record| {
                    record.window_id == row.window_id && record.minimized != Some(true)
                })
        })
        .count()
}

struct SheetParentOnce<F> {
    lookup: F,
    sample: Option<Option<u32>>,
}

/// The layer-0 WindowServer rows the keyboard-ambiguity count can match: only
/// windows `AXWindows` maps can count, so describe those few by id rather than
/// enumerating every window in the session. Lazy, so a key target, which
/// counts nothing, reads no row at all.
fn ax_mapped_window_rows(
    records: &[AxWindowRecord],
    target_window_id: u32,
) -> impl Iterator<Item = WindowServerRow> + '_ {
    let mut seen = std::collections::HashSet::new();
    records
        .iter()
        .map(|record| record.window_id)
        .filter(move |id| *id != target_window_id && seen.insert(*id))
        .filter_map(describe_window)
        .filter(|window| window.layer == 0)
        .map(|window| WindowServerRow {
            pid: window.pid,
            window_id: window.window_id,
            visible: window.is_on_screen
                && window.bounds.width >= 2.0
                && window.bounds.height >= 2.0,
        })
}

impl<F: FnMut() -> Option<u32>> SheetParentOnce<F> {
    fn new(lookup: F) -> Self {
        Self {
            lookup,
            sample: None,
        }
    }

    fn get(&mut self) -> Option<u32> {
        *self.sample.get_or_insert_with(&mut self.lookup)
    }
}

#[cfg(test)]
mod sheet_enumeration_tests {
    use super::SheetParentOnce;
    use std::cell::{Cell, RefCell};

    #[test]
    fn the_gate_looks_up_the_sheet_parent_once() {
        let calls = Cell::new(0);
        let mut parent = SheetParentOnce::new(|| {
            calls.set(calls.get() + 1);
            Some(700)
        });
        assert_eq!(parent.get(), Some(700));
        assert_eq!(parent.get(), Some(700));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn a_missing_parent_is_remembered_as_missing() {
        let calls = Cell::new(0);
        let mut parent = SheetParentOnce::new(|| {
            calls.set(calls.get() + 1);
            None
        });
        assert_eq!(parent.get(), None);
        assert_eq!(parent.get(), None);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn a_changing_relationship_uses_the_first_sample() {
        let calls = Cell::new(0);
        let mut samples = [Some(700), None].into_iter();
        let mut parent = SheetParentOnce::new(|| {
            calls.set(calls.get() + 1);
            samples.next().unwrap()
        });
        let requested_parent = parent.get();
        let facts_parent = parent.get();
        assert_eq!((requested_parent, facts_parent), (Some(700), Some(700)));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn a_failed_first_lookup_is_used_for_both() {
        let calls = Cell::new(0);
        let mut samples = [None, Some(700)].into_iter();
        let mut parent = SheetParentOnce::new(|| {
            calls.set(calls.get() + 1);
            samples.next().unwrap()
        });
        let requested_parent = parent.get();
        let facts_parent = parent.get();
        assert_eq!((requested_parent, facts_parent), (None, None));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn the_first_lookup_happens_where_it_did() {
        for has_element in [false, true] {
            let events = RefCell::new(Vec::new());
            let mut parent = SheetParentOnce::new(|| {
                events.borrow_mut().push("lookup");
                Some(700)
            });
            events.borrow_mut().push("constructed");
            if has_element {
                events.borrow_mut().push("element");
                assert_eq!(parent.get(), Some(700));
            }
            events.borrow_mut().push("focused-window");
            assert_eq!(parent.get(), Some(700));
            let expected = if has_element {
                vec!["constructed", "element", "lookup", "focused-window"]
            } else {
                vec!["constructed", "focused-window", "lookup"]
            };
            assert_eq!(*events.borrow(), expected);
        }
    }
}

/// Gather fresh background-input facts for one `(pid, window_id)` target.
///
/// `element_ptr` is an optional retained `AXUIElementRef` (as `usize`) for an
/// explicitly addressed element; the caller must keep it retained for the
/// duration of this call. Blocking: performs WindowServer lookups of the
/// target and its AX-mapped sibling windows (no enumeration, no Space query)
/// and bounded AX reads. Call from a blocking context immediately before
/// deciding.
pub fn gather_background_facts(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
) -> BackgroundTargetFacts {
    let window_server = match resolve_window_owner(pid, window_id) {
        WindowOwner::SamePid => WindowServerOwnership::SamePid,
        WindowOwner::Unknown => WindowServerOwnership::NotFound,
        WindowOwner::ForeignPid { owner_pid, .. } => {
            WindowServerOwnership::ForeignPid { owner_pid }
        }
    };

    // SAFETY: the application element is created and released here; window
    // elements are released inside ax_window_records; the caller guarantees
    // element_ptr stays retained.
    let (records, app_hidden, element, focused_window_id, sheet_parent) = unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            (
                Vec::new(),
                None,
                element_ptr.map(|_| ElementAncestry::Unproven),
                None,
                None,
            )
        } else {
            // Electron/Chromium apps may need per-process-lifetime enablement
            // before their AX windows and subtrees are materialized.
            super::enablement::ensure_chromium_ax_enabled(pid, app);
            let records = ax_window_records(app, pid, window_id);
            let app_hidden = copy_bool_attr(app, "AXHidden");
            let mut sheet_parent =
                SheetParentOnce::new(|| sheet_parent_window_id(app, pid, window_id));
            let element = element_ptr.map(|ptr| {
                let element = ptr as AXUIElementRef;
                let window = element_window_id(element);
                // A menu-bar item has no window ancestor: the menu bar hangs
                // off the application. It still belongs to this app.
                let in_menu_bar = window.is_none() && element_in_app_menu_bar(app, element);
                let in_recorded_menu = window.is_none()
                    && element_in_recorded_top_level_menu(app, element, pid, window_id);
                let requested = match sheet_parent.get() {
                    Some(parent) if element_in_requested_sheet(element, window_id) => parent,
                    _ => window_id,
                };
                // An item of an open context menu reports the menu's own
                // window; the menu itself hangs off a view of the requested
                // window (Finder's list view), proven through AXParent.
                let window = if window != Some(requested)
                    && super::context_menus::element_in_context_menu_of(element, requested)
                {
                    Some(requested)
                } else {
                    window
                };
                let in_listed_menu = window.is_none()
                    && !in_menu_bar
                    && !in_recorded_menu
                    && in_menu_listed_by_window(app, window_id, element);
                element_ancestry(
                    window,
                    in_menu_bar || in_recorded_menu,
                    in_listed_menu,
                    requested,
                )
            });
            let focused_window_id = copy_element_attr(app, "AXFocusedWindow").and_then(|window| {
                let window_id = ax_get_window_id(window);
                CFRelease(window as CFTypeRef);
                window_id
            });
            let sheet_parent = sheet_parent.get();
            CFRelease(app as CFTypeRef);
            (
                records,
                app_hidden,
                element,
                focused_window_id,
                sheet_parent,
            )
        }
    };

    let target = records.iter().find(|record| record.window_id == window_id);
    // A sheet is not in AXWindows; its minimized state is the minimized
    // state of the window it is attached to.
    let target_minimized = target_minimized_state(&records, window_id, sheet_parent);
    // The window a sheet hangs off is not a competing destination.
    let competing_rows = ax_mapped_window_rows(&records, window_id)
        .filter(|row| Some(row.window_id) != sheet_parent);
    let competing_keyboard_destinations = count_competing_keyboard_destinations(
        pid,
        window_id,
        competing_rows,
        &records,
        target.is_some() && focused_window_id == Some(window_id),
    );

    let screen_locked = crate::session::screen_locked();
    let locked_on_screen_siblings = if screen_locked {
        locked_on_screen_siblings(
            window_id,
            crate::windows::pid_on_screen_windows_any_layer(pid),
        )
    } else {
        None
    };

    BackgroundTargetFacts {
        window_server,
        ax_window_present: target.is_some() || sheet_parent.is_some(),
        target_minimized,
        app_hidden,
        competing_keyboard_destinations,
        element: element.unwrap_or(ElementAncestry::NotAddressed),
        screen_locked,
        locked_on_screen_siblings,
    }
}

/// The pid's on-screen windows other than the target, on every layer and of
/// any size, from
/// WindowServer alone; `None` when the target itself is not among them. A
/// floating panel or other raised surface can be the key window, and under a
/// lock nothing tells which surfaces can take keys, so each one counts.
pub(crate) fn locked_on_screen_siblings(
    window_id: u32,
    on_screen: impl IntoIterator<Item = crate::windows::WindowInfo>,
) -> Option<usize> {
    let mut target_on_screen = false;
    let mut siblings = 0;
    for window in on_screen {
        if window.window_id == window_id {
            target_on_screen = true;
        } else {
            siblings += 1;
        }
    }
    target_on_screen.then_some(siblings)
}

/// `AXMinimized` of the requested window. A sheet has no `AXMinimized` and
/// is not listed in `AXWindows`: it is shown exactly when the window it is
/// attached to is, so it takes that window's state. Unknown stays unknown.
fn target_minimized_state(
    records: &[AxWindowRecord],
    window_id: u32,
    sheet_parent: Option<u32>,
) -> Option<bool> {
    let minimized_of = |id: u32| {
        records
            .iter()
            .find(|record| record.window_id == id)
            .and_then(|record| record.minimized)
    };
    match records.iter().any(|record| record.window_id == window_id) {
        true => minimized_of(window_id),
        false => sheet_parent.and_then(minimized_of),
    }
}

/// owning_window_id under the caller's deadline: the role, parent and
/// window-id reads stop when the shared budget expires.
unsafe fn owning_window_id_with_deadline(
    window: AXUIElementRef,
    deadline: std::time::Instant,
) -> Option<u32> {
    resolve_owning_window(
        RetainedElement::retain(window as usize),
        MAX_SHEET_NESTING,
        |element| {
            if std::time::Instant::now() >= deadline {
                None
            } else {
                let _ = AXUIElementSetMessagingTimeout(element.as_ptr() as AXUIElementRef, 0.5);
                copy_string_attr(element.as_ptr() as AXUIElementRef, "AXRole")
            }
        },
        |element| {
            if std::time::Instant::now() >= deadline {
                None
            } else {
                copy_element_attr(element.as_ptr() as AXUIElementRef, "AXParent").map(|parent| {
                    let retained = RetainedElement::retain(parent as usize);
                    CFRelease(parent as CFTypeRef);
                    retained
                })
            }
        },
        |element| {
            if std::time::Instant::now() >= deadline {
                None
            } else {
                let _ = AXUIElementSetMessagingTimeout(element.as_ptr() as AXUIElementRef, 0.5);
                ax_get_window_id(element.as_ptr() as AXUIElementRef)
            }
        },
    )
    .map(|window| window.root)
}

/// focused_element_in_window under the caller's deadline: each acquisition
/// and ownership read is checked so a stalled app cannot outrun the guard's
/// budget.
///
/// # Safety
///
/// Caller must release the returned element exactly once with CFRelease.
pub unsafe fn focused_element_in_window_with_deadline(
    pid: i32,
    window_id: u32,
    deadline: std::time::Instant,
) -> Option<AXUIElementRef> {
    if std::time::Instant::now() >= deadline {
        return None;
    }
    let element = focused_element_of_pid(pid)?;
    if std::time::Instant::now() >= deadline {
        CFRelease(element as CFTypeRef);
        return None;
    }
    if element_window_id_with_deadline(element, deadline) == Some(window_id) {
        Some(element)
    } else {
        CFRelease(element as CFTypeRef);
        None
    }
}

/// element_window_id under the caller's deadline: every read in the
/// ownership walk is checked so a stalled app cannot outrun the guard.
///
/// # Safety
///
/// Caller must release the returned element exactly once with CFRelease.
pub unsafe fn element_window_id_with_deadline(
    element: AXUIElementRef,
    deadline: std::time::Instant,
) -> Option<u32> {
    if std::time::Instant::now() >= deadline {
        return None;
    }
    let _ = AXUIElementSetMessagingTimeout(element, 0.5);
    if let Some(window) = copy_element_attr(element, "AXWindow") {
        let window_id = owning_window_id_with_deadline(window, deadline);
        CFRelease(window as CFTypeRef);
        if window_id.is_some() {
            return window_id;
        }
    }
    let mut current: AXUIElementRef = element;
    let mut owned = false;
    let mut resolved = None;
    for _ in 0..MAX_ANCESTRY_DEPTH {
        if std::time::Instant::now() >= deadline {
            if owned {
                CFRelease(current as CFTypeRef);
            }
            return None;
        }
        match copy_string_attr(current, "AXRole").as_deref() {
            Some("AXWindow") | Some("AXSheet") => {
                resolved = owning_window_id_with_deadline(current, deadline);
                break;
            }
            Some("AXApplication") | None => break,
            _ => {}
        }
        if std::time::Instant::now() >= deadline {
            if owned {
                CFRelease(current as CFTypeRef);
            }
            return None;
        }
        let parent = copy_element_attr(current, "AXParent");
        if owned {
            CFRelease(current as CFTypeRef);
        }
        {
            let parent = parent?;
            let _ = AXUIElementSetMessagingTimeout(parent, 0.5);
            current = parent;
            owned = true;
        }
    }
    if owned {
        CFRelease(current as CFTypeRef);
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::{
        count_competing_keyboard_destinations, detached_menu, parentless_menu,
        resolve_owning_window, subtree_contains, AxWindowId, AxWindowRecord, WindowServerRow,
    };

    /// A fake AX node: (role, AXParent index, CGWindowID).
    type FakeNode = (&'static str, Option<usize>, Option<u32>);

    fn ids(tree: &[FakeNode], start: usize) -> Option<AxWindowId> {
        resolve_owning_window(
            start,
            8,
            |&index| Some(tree[index].0.to_owned()),
            |&index| tree[index].1,
            |&index| tree[index].2,
        )
    }

    fn resolve(tree: &[FakeNode], start: usize) -> Option<u32> {
        ids(tree, start).map(|window| window.root)
    }

    #[test]
    fn locked_siblings_count_every_window_beside_an_on_screen_target() {
        use crate::windows::{WindowBounds, WindowInfo};
        let window = |window_id, layer, size| WindowInfo {
            window_id,
            pid: 42,
            app_name: String::new(),
            title: String::new(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: size,
                height: size,
            },
            layer,
            z_index: None,
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
        };
        let sole = [window(7, 0, 400.0)];
        assert_eq!(super::locked_on_screen_siblings(7, sole.clone()), Some(0));
        let mut tiny = sole.to_vec();
        tiny.push(window(9, 0, 1.0));
        assert_eq!(super::locked_on_screen_siblings(7, tiny), Some(1));
        let mut panel = sole.to_vec();
        panel.push(window(8, 3, 400.0));
        assert_eq!(super::locked_on_screen_siblings(7, panel), Some(1));
        let mut two = sole.to_vec();
        two.push(window(10, 0, 400.0));
        assert_eq!(super::locked_on_screen_siblings(7, two), Some(1));
        assert_eq!(super::locked_on_screen_siblings(11, sole), None);
    }

    #[test]
    fn menu_bar_item_is_proven_only_through_the_app_menu_bar() {
        use super::element_ancestry;
        use cua_driver_core::background_input::ElementAncestry::*;
        assert_eq!(element_ancestry(None, true, false, 7), ProvenDescendant);
        assert_eq!(element_ancestry(None, false, false, 7), Unproven);
        let window = |id| Some(id);
        assert_eq!(
            element_ancestry(window(7), false, false, 7),
            ProvenDescendant
        );
        assert_eq!(
            element_ancestry(window(8), true, false, 7),
            OutsideTargetWindow
        );
    }

    #[test]
    fn a_listed_detached_menu_item_is_proven_for_semantic_actions_only() {
        use super::element_ancestry;
        use cua_driver_core::background_input::ElementAncestry::*;
        assert_eq!(element_ancestry(None, false, true, 7), ProvenSemanticOnly);
        let window = |id| Some(id);
        assert_eq!(
            element_ancestry(window(7), false, true, 7),
            ProvenDescendant
        );
        assert_eq!(
            element_ancestry(window(8), false, true, 7),
            OutsideTargetWindow
        );
    }

    /// A fake AX tree for the subtree search: each node's children. Panics if
    /// the search asks for children with no room left for them.
    fn listed(tree: &[&[usize]], target: usize, max_nodes: usize) -> bool {
        subtree_contains(
            0,
            &target,
            |&i, max| {
                assert!(max > 0, "children read after the budget is full");
                tree[i].iter().copied().take(max).collect()
            },
            |a, b| a == b,
            max_nodes,
        )
    }

    #[test]
    fn a_menu_is_found_only_under_the_window_within_the_budget() {
        // CatalystProfile as measured: window 0 > root group 1 > the menu 3,
        // beside the form 2 and its button 4. Node 5 is another window's menu.
        let tree: &[&[usize]] = &[&[1], &[2, 3], &[4], &[], &[], &[]];
        assert!(listed(tree, 3, 4096));
        assert!(!listed(tree, 5, 4096), "a menu the window does not list");
        assert!(
            listed(tree, 3, 4),
            "the budget counts every element taken in"
        );
        assert!(!listed(tree, 3, 3), "an exhausted budget is not a proof");
        let cycle: &[&[usize]] = &[&[1], &[0]];
        assert!(!listed(cycle, 2, 16), "a cycle ends at the budget");
        let wide: &[&[usize]] = &[&[1, 2, 3, 4, 5]];
        let asked = std::cell::Cell::new(0);
        let found = subtree_contains(
            0,
            &5,
            |&i: &usize, max| {
                asked.set(asked.get().max(max));
                wide.get(i)
                    .map_or(vec![], |c| c.iter().copied().take(max).collect())
            },
            |a, b| a == b,
            3,
        );
        assert!(!found, "a child past the budget is never read");
        assert_eq!(asked.get(), 2, "children are read only up to the room left");
    }

    #[test]
    fn a_menu_is_detached_only_when_it_answers_no_parent_and_no_window() {
        // (role, AXParent, AXParent absent, AXWindow absent)
        let nodes = [
            ("AXMenuItem", Some(1), false, false),
            ("AXMenu", None, true, true),
            ("AXMenuItem", Some(3), false, false),
            ("AXMenu", None, true, false),
            ("AXMenuItem", Some(5), false, false),
            ("AXMenu", None, false, true),
        ];
        let detached = |item: usize| {
            detached_menu(
                item,
                |&i| Some(nodes[i].0.to_owned()),
                |&i| nodes[i].1,
                |&i, attr| match attr {
                    "AXParent" => nodes[i].2,
                    "AXWindow" => nodes[i].3,
                    _ => false,
                },
            )
        };
        assert_eq!(detached(0), Some(1));
        assert_eq!(detached(2), None, "a menu whose AXWindow read failed");
        assert_eq!(detached(4), None, "a menu whose AXParent read failed");
    }

    /// A fake AX node for the sheet-block checks: (role, AXParent index).
    type SheetNode = (&'static str, Option<usize>);

    fn blocked(tree: &[SheetNode], start: usize) -> Option<bool> {
        blocked_with_absent_parent(tree, start, |&i| tree[i].1.is_none())
    }

    fn blocked_with_absent_parent(
        tree: &[SheetNode],
        start: usize,
        parent_absent: impl Fn(&usize) -> bool,
    ) -> Option<bool> {
        super::blocked_by_sheet(
            start,
            |&i| (tree[i].0 != "?").then(|| tree[i].0.to_owned()),
            |&i| tree[i].1,
            |i, attr| attr == "AXParent" && parent_absent(i),
            |&i| Some((0..tree.len()).filter(|&c| tree[c].1 == Some(i)).collect()),
            |a, b| a == b,
        )
    }

    #[test]
    fn a_sheet_blocks_the_parent_windows_controls_but_not_its_own() {
        let tree = [
            ("AXWindow", None),
            ("AXButton", Some(0)),
            ("AXSheet", Some(0)),
            ("AXButton", Some(2)),
        ];
        assert_eq!(blocked(&tree, 1), Some(true));
        assert_eq!(blocked(&tree, 3), Some(false));
    }

    #[test]
    fn a_window_without_a_sheet_blocks_nothing() {
        let tree = [
            ("AXWindow", None),
            ("AXGroup", Some(0)),
            ("AXButton", Some(1)),
        ];
        assert_eq!(blocked(&tree, 2), Some(false));
    }

    #[test]
    fn a_nested_sheet_blocks_the_sheet_under_it() {
        let tree = [
            ("AXWindow", None),
            ("AXSheet", Some(0)),
            ("AXButton", Some(1)),
            ("AXSheet", Some(1)),
            ("AXButton", Some(3)),
        ];
        assert_eq!(blocked(&tree, 2), Some(true));
        assert_eq!(blocked(&tree, 4), Some(false));
    }

    #[test]
    fn app_menu_items_are_not_behind_a_window_sheet() {
        let tree = [
            ("AXApplication", None),
            ("AXMenuBar", Some(0)),
            ("AXMenuBarItem", Some(1)),
            ("AXMenu", Some(2)),
            ("AXMenuItem", Some(3)),
            ("AXWindow", Some(0)),
            ("AXSheet", Some(5)),
        ];
        assert_eq!(blocked(&tree, 4), Some(false));
        let context_menu = [("AXMenu", None), ("AXMenuItem", Some(0))];
        assert_eq!(blocked(&context_menu, 1), Some(false));
    }

    #[test]
    fn unreadable_or_cyclic_ancestry_is_not_proven_clear() {
        let unreadable = [("AXWindow", None), ("?", Some(0)), ("AXButton", Some(1))];
        assert_eq!(blocked(&unreadable, 2), None);
        let orphan = [("AXButton", None)];
        assert_eq!(blocked(&orphan, 0), None);
        let cycle = [("AXGroup", Some(1)), ("AXGroup", Some(0))];
        assert_eq!(blocked(&cycle, 0), None);
        // A menu whose AXParent read failed may belong to the blocked window.
        let menu = [("AXMenu", None), ("AXMenuItem", Some(0))];
        assert_eq!(blocked_with_absent_parent(&menu, 1, |_| false), None);
    }

    #[test]
    fn window_maps_to_itself() {
        assert_eq!(resolve(&[("AXWindow", None, Some(167))], 0), Some(167));
    }

    #[test]
    fn sheet_maps_to_the_window_it_is_attached_to() {
        // Open panel sheet 172 attached to window 167 (issue #4392).
        let tree = [
            ("AXWindow", None, Some(167)),
            ("AXSheet", Some(0), Some(172)),
        ];
        assert_eq!(resolve(&tree, 1), Some(167));
    }

    #[test]
    fn nested_sheets_map_to_the_root_window() {
        let tree = [
            ("AXWindow", None, Some(167)),
            ("AXSheet", Some(0), Some(172)),
            ("AXSheet", Some(1), Some(180)),
        ];
        assert_eq!(resolve(&tree, 2), Some(167));
        assert_eq!(ids(&tree, 2).map(|window| window.own), Some(180));
    }

    #[test]
    fn sheet_without_a_proven_parent_window_keeps_its_own_id() {
        // A top-level consent sheet whose parent is the application, and a
        // sheet whose parent cannot be read, never resolve to another window.
        let tree = [
            ("AXApplication", None, None),
            ("AXSheet", Some(0), Some(172)),
        ];
        assert_eq!(resolve(&tree, 1), Some(172));
        assert_eq!(resolve(&[("AXSheet", None, Some(172))], 0), Some(172));
    }

    #[test]
    fn sheet_chain_is_bounded() {
        let tree = [
            ("AXSheet", Some(1), Some(172)),
            ("AXSheet", Some(0), Some(173)),
        ];
        assert_eq!(resolve(&tree, 0), Some(172));
    }

    /// A fake AX node for the menu checks: (role, AXParent index).
    type MenuNode = (&'static str, Option<usize>);

    fn menu_of(tree: &[MenuNode], item: usize) -> Option<usize> {
        parentless_menu(item, |&i| Some(tree[i].0.to_owned()), |&i| tree[i].1)
    }

    #[test]
    fn only_items_of_a_menu_with_no_parent_qualify() {
        let tree: &[MenuNode] = &[
            // CatalystProfile as measured: the menu has no AXParent.
            ("AXMenu", None),
            ("AXMenuItem", Some(0)),
            // An AppKit pop-up: the menu's parent is the button.
            ("AXPopUpButton", None),
            ("AXMenu", Some(2)),
            ("AXMenuItem", Some(3)),
            // A menu under the application.
            ("AXApplication", None),
            ("AXMenu", Some(5)),
            ("AXMenuItem", Some(6)),
            ("AXButton", Some(0)),
        ];
        assert_eq!(menu_of(tree, 1), Some(0));
        assert_eq!(menu_of(tree, 4), None, "AppKit pop-up");
        assert_eq!(menu_of(tree, 7), None, "a menu under the application");
        assert_eq!(menu_of(tree, 0), None, "the menu itself is not an item");
        assert_eq!(menu_of(tree, 8), None, "not a menu item");
        assert_eq!(
            parentless_menu(1, |_| None, |&i| tree[i].1),
            None,
            "unreadable role"
        );
    }

    fn ax_window(window_id: u32, minimized: Option<bool>) -> AxWindowRecord {
        AxWindowRecord {
            window_id,
            minimized,
        }
    }

    fn rows<const N: usize>(rows: [(i32, u32); N]) -> Vec<WindowServerRow> {
        rows.into_iter()
            .map(|(pid, window_id)| WindowServerRow {
                pid,
                window_id,
                visible: true,
            })
            .collect()
    }

    #[test]
    fn compositor_surfaces_do_not_create_keyboard_ambiguity() {
        let rows = rows([(42, 10), (42, 11), (42, 12), (42, 13), (42, 14), (42, 15)]);
        let records = [ax_window(10, Some(false))];

        assert_eq!(
            count_competing_keyboard_destinations(42, 10, rows, &records, false),
            0
        );
    }

    #[test]
    fn independently_mapped_sibling_remains_ambiguous() {
        let rows = rows([(42, 10), (42, 11)]);
        let records = [ax_window(10, Some(false)), ax_window(11, Some(false))];

        assert_eq!(
            count_competing_keyboard_destinations(42, 10, rows, &records, false),
            1
        );
    }

    #[test]
    fn minimized_mapped_sibling_is_not_a_keyboard_destination() {
        let rows = rows([(42, 10), (42, 11)]);
        let records = [ax_window(10, Some(false)), ax_window(11, Some(true))];

        assert_eq!(
            count_competing_keyboard_destinations(42, 10, rows, &records, false),
            0
        );
    }

    #[test]
    fn unmapped_window_server_sibling_is_not_a_keyboard_destination() {
        let rows = rows([(42, 10), (42, 99), (7, 11)]);
        let records = [ax_window(10, Some(false)), ax_window(11, Some(false))];

        assert_eq!(
            count_competing_keyboard_destinations(42, 10, rows, &records, false),
            0
        );
    }

    #[test]
    fn off_screen_mapped_sibling_is_not_a_keyboard_destination() {
        // LibreOffice lists `VCL ImplGetDefaultWindow` in AXWindows, but it is
        // ordered out and can never be the key window (bench CDB-S02).
        let mut rows = rows([(42, 10), (42, 11)]);
        rows[1].visible = false;
        let records = [ax_window(10, Some(false)), ax_window(11, Some(false))];

        assert_eq!(
            count_competing_keyboard_destinations(42, 10, rows, &records, false),
            0
        );
    }

    #[test]
    fn a_proven_key_target_has_no_competing_destination() {
        // Chrome with its omnibox popup open: the popup is visible and
        // AX-mapped, but the browser window stays key (bench CDB-G04).
        let rows = rows([(42, 10), (42, 11)]);
        let records = [ax_window(10, Some(false)), ax_window(11, Some(false))];

        assert_eq!(
            count_competing_keyboard_destinations(42, 10, rows, &records, true),
            0
        );
    }

    #[test]
    fn window_focus_conflict_detects_sibling_focus_and_foreign_elements() {
        use super::{decide_window_focus_conflict, WindowFocusConflict};

        assert_eq!(
            decide_window_focus_conflict(700, Some(Some(700)), false, Some(700), Some(700), false),
            WindowFocusConflict::Clear
        );
        assert_eq!(
            decide_window_focus_conflict(700, Some(None), true, None, Some(700), false),
            WindowFocusConflict::Clear
        );
        assert_eq!(
            decide_window_focus_conflict(700, Some(Some(888)), false, Some(700), Some(700), false),
            WindowFocusConflict::AddressedElementOutsideWindow {
                target_window_id: 700,
                actual_window_id: Some(888),
            }
        );
        assert_eq!(
            decide_window_focus_conflict(700, None, false, Some(888), Some(700), false),
            WindowFocusConflict::SiblingWindowFocused {
                target_window_id: 700,
                sibling_window_id: 888,
            }
        );
        assert_eq!(
            decide_window_focus_conflict(700, None, false, None, Some(888), false),
            WindowFocusConflict::SiblingWindowFocused {
                target_window_id: 700,
                sibling_window_id: 888,
            }
        );
    }

    #[test]
    fn a_sheet_target_needs_its_focused_element_proven_inside_it() {
        use super::{decide_window_focus_conflict, WindowFocusConflict};
        // Sheet 900 is attached to window 700. The caller reports an element
        // proven inside the sheet as 900; any other element of the parent
        // keeps the parent's id.
        assert_eq!(
            decide_window_focus_conflict(900, None, false, Some(900), Some(900), true),
            WindowFocusConflict::Clear
        );
        let unproven = WindowFocusConflict::SheetFocusUnproven {
            sheet_window_id: 900,
        };
        // The sheet's element focused, the key window unreadable.
        assert_eq!(
            decide_window_focus_conflict(900, None, false, Some(900), None, true),
            unproven
        );
        // Unreadable focus: refused, where a plain window passes.
        assert_eq!(
            decide_window_focus_conflict(900, None, false, None, Some(900), true),
            unproven
        );
        assert_eq!(
            decide_window_focus_conflict(900, None, false, None, Some(900), false),
            WindowFocusConflict::Clear
        );
        // A parent control outside the sheet, or another sheet's window.
        assert_eq!(
            decide_window_focus_conflict(900, None, false, Some(700), Some(900), true),
            unproven
        );
        assert_eq!(
            decide_window_focus_conflict(900, None, false, Some(901), Some(900), true),
            unproven
        );
        // The sheet's element focused while the parent (or a sibling) is
        // the app's focused window: keys would follow that window.
        for focused_window in [700, 888] {
            assert_eq!(
                decide_window_focus_conflict(
                    900,
                    None,
                    false,
                    Some(900),
                    Some(focused_window),
                    true
                ),
                WindowFocusConflict::SiblingWindowFocused {
                    target_window_id: 900,
                    sibling_window_id: focused_window,
                }
            );
        }
    }

    #[test]
    fn a_sheet_takes_the_minimized_state_of_the_window_it_is_attached_to() {
        let records = [
            ax_window(700, Some(false)),
            ax_window(701, Some(true)),
            ax_window(702, None),
        ];
        // A listed window keeps its own state.
        assert_eq!(
            super::target_minimized_state(&records, 701, None),
            Some(true)
        );
        // A sheet (not in AXWindows) reads its parent; unknown stays unknown.
        assert_eq!(
            super::target_minimized_state(&records, 900, Some(700)),
            Some(false)
        );
        assert_eq!(
            super::target_minimized_state(&records, 900, Some(701)),
            Some(true)
        );
        assert_eq!(
            super::target_minimized_state(&records, 900, Some(702)),
            None
        );
        assert_eq!(super::target_minimized_state(&records, 900, None), None);
        assert_eq!(
            super::target_minimized_state(&records, 900, Some(999)),
            None
        );
    }
}
