// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS window enumeration via CGWindowList APIs.
//!
//! Uses the C-level CGWindowListCopyWindowInfo API which returns a CFArray
//! of CFDictionary objects describing each window.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// The area two window bounds share; zero when they only touch or are apart.
pub(crate) fn overlap_area(left: &WindowBounds, right: &WindowBounds) -> f64 {
    let width = (left.x + left.width).min(right.x + right.width) - left.x.max(right.x);
    let height = (left.y + left.height).min(right.y + right.height) - left.y.max(right.y);
    if width > 0.0 && height > 0.0 {
        width * height
    } else {
        0.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    pub window_id: u32,
    pub pid: i32,
    pub app_name: String,
    pub title: String,
    pub bounds: WindowBounds,
    pub layer: i32,
    pub z_index: Option<usize>,
    pub is_on_screen: bool,
    /// Active Space on the display WindowServer associates with this window.
    /// This can differ between windows when displays use independent Spaces.
    pub current_space_id: Option<u64>,
    pub on_current_space: Option<bool>,
    pub space_ids: Option<Vec<u64>>,
}

pub(crate) struct WindowEnumeration {
    pub(crate) windows: Vec<WindowInfo>,
    pub(crate) current_space_id: Option<u64>,
    /// WindowServer returned a list and every entry carried a readable window
    /// number and owner pid. False means a window can be missing only because
    /// it was unreadable.
    pub(crate) complete: bool,
}

// ── CGWindow option flags ─────────────────────────────────────────────────────
// Apple-canonical kCG* naming preserved to match the public Apple headers — the
// upper-case-globals lint would rename them to KCG_..., which would silently
// shadow the Apple-namespaced constant references in any future code that
// re-introduces them. Mirrors platform-windows::uia/windows_enum.rs which uses
// the same allow for UIA_* constants.
#[allow(non_upper_case_globals)]
const kCGWindowListExcludeDesktopElements: u32 = 16;
#[allow(non_upper_case_globals)]
const kCGWindowListOptionOnScreenOnly: u32 = 1;
#[allow(non_upper_case_globals)]
const kCGNullWindowID: u32 = 0;

// ── Internal CGWindowInfo parsing ─────────────────────────────────────────────
//
// We use `system_profiler` workaround via `CGWindowListCopyWindowInfo` which
// returns a plist-like structure. The simplest cross-compile-safe approach
// is to dump via `osascript` or use the Objective-C runtime.
//
// For the initial version we use the `core-foundation` crate + direct C linkage.

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGWindowListCopyWindowInfo(
        option: u32,
        relativeToWindow: u32,
    ) -> core_foundation::array::CFArrayRef;
    fn CGWindowListCreateDescriptionFromArray(
        windowArray: core_foundation::array::CFArrayRef,
    ) -> core_foundation::array::CFArrayRef;
}

/// `window_id` as an enumeration with `kCGWindowListExcludeDesktopElements`
/// would list it, read without describing every window in the session.
///
/// Every enumeration describes all windows (over a thousand on a busy
/// desktop, several milliseconds each time); a lookup by id asks WindowServer
/// for the one window. Desktop elements (wallpaper, desktop icons and the
/// layers around them) all sit far below the normal window level, so a window
/// below it is checked against the enumeration to apply exactly the same
/// exclusion.
pub(crate) fn describe_window(window_id: u32) -> Option<WindowDescription> {
    use core_foundation::{
        array::{CFArray, CFArrayCreate},
        base::{kCFAllocatorDefault, CFTypeRef, TCFType},
    };
    use std::os::raw::c_void;

    if window_id == kCGNullWindowID {
        return None;
    }
    // A CGWindowID array holds the ids themselves, not CFNumbers.
    let mut ids = [window_id as usize as *const c_void];
    let request =
        unsafe { CFArrayCreate(kCFAllocatorDefault, ids.as_mut_ptr(), 1, std::ptr::null()) };
    if request.is_null() {
        return None;
    }
    let request: CFArray<*const c_void> = unsafe { CFArray::wrap_under_create_rule(request) };
    let raw_ref = unsafe { CGWindowListCreateDescriptionFromArray(request.as_concrete_TypeRef()) };
    if raw_ref.is_null() {
        return None;
    }
    let raw: CFArray<CFTypeRef> = unsafe { CFArray::wrap_under_create_rule(raw_ref as _) };
    let window = raw
        .iter()
        .filter_map(|item| parse_description(*item))
        .find(|window| window.window_id == window_id)?;
    if window.layer >= 0 {
        return Some(window);
    }
    enumerate_windows(
        kCGWindowListExcludeDesktopElements,
        LayerFilter::AnyLayer,
        Some(window.pid),
        false,
    )
    .windows
    .iter()
    .any(|listed| listed.window_id == window_id)
    .then_some(window)
}

/// Enumerate all windows (including off-screen).
pub fn all_windows() -> Vec<WindowInfo> {
    all_windows_with_space_snapshot().windows
}

pub(crate) fn all_windows_with_space_snapshot() -> WindowEnumeration {
    all_layer0(true)
}

/// [`all_windows`] without the Space snapshot, for callers that read only
/// window ids, owners, titles, and bounds.
pub(crate) fn all_windows_without_spaces() -> Vec<WindowInfo> {
    all_layer0(false).windows
}

fn all_layer0(spaces: bool) -> WindowEnumeration {
    enumerate_windows(
        kCGWindowListExcludeDesktopElements,
        LayerFilter::ZeroOnly,
        None,
        spaces,
    )
}

/// Enumerate only on-screen windows.
pub fn visible_windows() -> Vec<WindowInfo> {
    visible_windows_with_space_snapshot().windows
}

pub(crate) fn visible_windows_with_space_snapshot() -> WindowEnumeration {
    visible_layer0(true)
}

/// [`visible_windows`] without the Space snapshot, for callers that read only
/// window ids, owners, titles, and bounds.
pub(crate) fn visible_windows_without_spaces() -> Vec<WindowInfo> {
    visible_layer0(false).windows
}

fn visible_layer0(spaces: bool) -> WindowEnumeration {
    enumerate_windows(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
        LayerFilter::ZeroOnly,
        None,
        spaces,
    )
}

pub(crate) fn pid_windows_with_space_snapshot(pid: i32, on_screen_only: bool) -> WindowEnumeration {
    let on_screen = if on_screen_only {
        kCGWindowListOptionOnScreenOnly
    } else {
        0
    };
    enumerate_windows(
        on_screen | kCGWindowListExcludeDesktopElements,
        LayerFilter::AnyLayer,
        Some(pid),
        true,
    )
}

/// On-screen windows of `pid` on every layer, with read completeness: an
/// empty list from a failed WindowServer read is not "no windows".
pub(crate) fn pid_on_screen_windows_any_layer_enumeration(pid: i32) -> WindowEnumeration {
    enumerate_windows(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
        LayerFilter::AnyLayer,
        Some(pid),
        false,
    )
}

pub(crate) fn pid_on_screen_windows_any_layer(pid: i32) -> Vec<WindowInfo> {
    enumerate_windows(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
        LayerFilter::AnyLayer,
        Some(pid),
        false,
    )
    .windows
}

/// On-screen windows of every app on every layer, front to back, without the
/// Space snapshot. Use this, not [`all_windows_any_layer`], to compare two
/// apps' window order: the all-windows list (off-screen windows included) did
/// not follow a raise in Bench v2 (a Chromium window raised over the user's
/// window still read as behind it), while the on-screen list does.
pub(crate) fn on_screen_windows_any_layer() -> Vec<WindowInfo> {
    enumerate_windows(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
        LayerFilter::AnyLayer,
        None,
        false,
    )
    .windows
}

/// The popup or menu of `pid` drawn over `target` at screen point `(x, y)`,
/// if one is.
///
/// A background pointer event is routed to `target` by window number, so it
/// lands on `target` even where another window covers the point. For another
/// app's window, or a titled sibling window, that is the point of background
/// input. A popup or menu of the same app is different: the user sees it on
/// top (Chrome's omnibox dropdown, a context menu), and the click goes to the
/// window underneath it instead (issue #4242). Such a surface is untitled or
/// above the normal window layer.
pub(crate) fn same_app_surface_over(
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
) -> Option<Option<WindowDescription>> {
    checked_surface_over(on_screen_descriptions(), pid, target, x, y)
}

fn checked_surface_over(
    windows: Option<Vec<WindowDescription>>,
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
) -> Option<Option<WindowDescription>> {
    let windows = windows?;
    windows
        .iter()
        .find(|window| window.window_id == target && window.pid == pid)?;
    Some(surface_over_in(windows, pid, target, x, y))
}

/// Every on-screen window, front to back, as WindowServer describes it.
fn on_screen_descriptions() -> Option<Vec<WindowDescription>> {
    descriptions(kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements)
}

/// Every window `options` selects, as WindowServer describes it.
fn descriptions(options: u32) -> Option<Vec<WindowDescription>> {
    use core_foundation::{
        array::CFArray,
        base::{CFTypeRef, TCFType},
    };
    let raw_ref = unsafe { CGWindowListCopyWindowInfo(options, kCGNullWindowID) };
    if raw_ref.is_null() {
        return None;
    }
    let raw: CFArray<CFTypeRef> = unsafe { CFArray::wrap_under_create_rule(raw_ref as _) };
    Some(
        raw.iter()
            .filter_map(|item| parse_description(*item))
            .collect(),
    )
}

/// [`same_app_surface_over`] over a front-to-back on-screen window list.
fn surface_over_in(
    windows: Vec<WindowDescription>,
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
) -> Option<WindowDescription> {
    let above = windows
        .iter()
        .position(|window| window.window_id == target)?;
    windows
        .into_iter()
        .take(above)
        .filter(|window| window.pid == pid && window.is_on_screen && window.alpha > 0.0)
        .filter(|window| window.layer != 0 || window.title.trim().is_empty())
        .find(|window| {
            let b = &window.bounds;
            b.width >= 2.0
                && b.height >= 2.0
                && x >= b.x
                && x < b.x + b.width
                && y >= b.y
                && y < b.y + b.height
        })
}

/// Bounds of on-screen window `target` when no other visible window in front
/// of it overlaps them; `None` when one does or the window is not on screen.
/// Windows of `own_pid` (the driver's overlays) do not count.
pub(crate) fn uncovered_bounds(target: u32) -> Option<WindowBounds> {
    let windows = complete_occlusion_descriptions()?;
    uncovered_if_complete(&windows, target, std::process::id() as i32, true)
}

/// [`uncovered_bounds`] over a front-to-back on-screen window list.
fn uncovered_in(windows: &[WindowDescription], target: u32, own_pid: i32) -> Option<WindowBounds> {
    let at = windows
        .iter()
        .position(|window| window.window_id == target)?;
    let bounds = windows[at].bounds.clone();
    windows[..at]
        .iter()
        .filter(|window| window.pid != own_pid && window.is_on_screen && window.alpha > 0.0)
        .all(|window| overlap_area(&window.bounds, &bounds) <= 0.0)
        .then_some(bounds)
}

fn uncovered_if_complete(
    windows: &[WindowDescription],
    target: u32,
    own_pid: i32,
    complete: bool,
) -> Option<WindowBounds> {
    complete
        .then(|| uncovered_in(windows, target, own_pid))
        .flatten()
}

/// An omitted or malformed WindowServer entry can hide an occluder.
fn complete_occlusion_descriptions() -> Option<Vec<WindowDescription>> {
    use core_foundation::{
        array::CFArray,
        base::{CFTypeRef, TCFType},
    };
    let raw = unsafe {
        CGWindowListCopyWindowInfo(
            kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
            kCGNullWindowID,
        )
    };
    if raw.is_null() {
        return None;
    }
    let raw: CFArray<CFTypeRef> = unsafe { CFArray::wrap_under_create_rule(raw as _) };
    raw.iter()
        .map(|item| {
            let item = *item;
            if !occlusion_fields_readable(item) {
                return None;
            }
            let description = parse_description(item)?;
            (description.window_id != 0 && description.pid > 0).then_some(description)
        })
        .collect()
}

fn occlusion_fields_readable(item: core_foundation::base::CFTypeRef) -> bool {
    use core_foundation::{
        base::{CFGetTypeID, TCFType},
        boolean::CFBoolean,
        dictionary::CFDictionary,
        number::CFNumber,
        string::CFString,
    };
    use std::os::raw::c_void;
    type Dict = CFDictionary<*const c_void, *const c_void>;
    if item.is_null() || unsafe { CFGetTypeID(item) } != Dict::type_id() {
        return false;
    }
    let dict: Dict = unsafe { Dict::wrap_under_get_rule(item as _) };
    let number = |dict: &Dict, name: &str| -> Option<f64> {
        let key = CFString::new(name);
        let value = *dict.find(key.as_concrete_TypeRef() as *const c_void)?;
        if value.is_null() || unsafe { CFGetTypeID(value) } != CFNumber::type_id() {
            return None;
        }
        let number = unsafe { CFNumber::wrap_under_get_rule(value as _) }.to_f64()?;
        number.is_finite().then_some(number)
    };
    if number(&dict, "kCGWindowNumber").is_none_or(|v| v <= 0.0)
        || number(&dict, "kCGWindowOwnerPID").is_none_or(|v| v <= 0.0)
        || number(&dict, "kCGWindowAlpha").is_none_or(|v| !(0.0..=1.0).contains(&v))
    {
        return false;
    }
    let onscreen = CFString::new("kCGWindowIsOnscreen");
    if !dict
        .find(onscreen.as_concrete_TypeRef() as *const c_void)
        .is_some_and(|v| !(*v).is_null() && unsafe { CFGetTypeID(*v) } == CFBoolean::type_id())
    {
        return false;
    }
    let key = CFString::new("kCGWindowBounds");
    let Some(value) = dict.find(key.as_concrete_TypeRef() as *const c_void) else {
        return false;
    };
    let value = *value;
    if value.is_null() || unsafe { CFGetTypeID(value) } != Dict::type_id() {
        return false;
    }
    let bounds: Dict = unsafe { Dict::wrap_under_get_rule(value as _) };
    number(&bounds, "X").is_some()
        && number(&bounds, "Y").is_some()
        && number(&bounds, "Width").is_some_and(|v| v >= 0.0)
        && number(&bounds, "Height").is_some_and(|v| v >= 0.0)
}

/// AppKit's theme-widget XPC service. While something holds a window-sharing
/// capture on an app, macOS attaches a small indicator window to that app,
/// and this service draws the indicator's only control in its own window on
/// top of it.
const THEME_WIDGET_SERVICE_PATH: &str = "/System/Library/Frameworks/AppKit.framework/Versions/C/XPCServices/ThemeWidgetControlViewService.xpc/Contents/MacOS/ThemeWidgetControlViewService";

/// The size class of the window-sharing indicator, in points (66 x 20
/// measured on macOS 26). The theme-widget service also hosts controls
/// inside full-size app windows, which this keeps unclassified.
const INDICATOR_WIDTH: std::ops::RangeInclusive<f64> = 32.0..=200.0;
const INDICATOR_HEIGHT: std::ops::RangeInclusive<f64> = 12.0..=40.0;

/// Ids of the window-sharing indicators, on screen or retained off screen
/// (issue #3909).
///
/// WindowServer describes an indicator exactly like an ordinary layer-0
/// window owned by the captured app. What sets it apart: it is
/// indicator-sized, and a window of AppKit's theme-widget service lies inside
/// its bounds. Every window is described, whatever `list_windows` was asked
/// to filter, because the service's window belongs to another process.
pub(crate) fn window_sharing_indicator_ids() -> std::collections::HashSet<u32> {
    let windows = descriptions(kCGWindowListExcludeDesktopElements).unwrap_or_default();
    sharing_indicators_in(&windows, |pid| {
        executable_for_pid(pid).as_deref() == Some(THEME_WIDGET_SERVICE_PATH)
    })
}

/// [`window_sharing_indicator_ids`] over a window list in any order: an
/// indicator-sized layer-0 window enclosing a window of the theme-widget
/// service, owned by another process. Only the owners of enclosed windows
/// are asked about.
fn sharing_indicators_in(
    windows: &[WindowDescription],
    mut is_theme_widget_service: impl FnMut(i32) -> bool,
) -> std::collections::HashSet<u32> {
    let mut service_pids = std::collections::HashMap::new();
    windows
        .iter()
        .filter(|host| is_indicator_shaped(host))
        .filter(|host| {
            windows.iter().any(|widget| {
                widget.pid != host.pid
                    && widget.window_id != host.window_id
                    && contains(&host.bounds, &widget.bounds)
                    && *service_pids
                        .entry(widget.pid)
                        .or_insert_with(|| is_theme_widget_service(widget.pid))
            })
        })
        .map(|host| host.window_id)
        .collect()
}

fn is_indicator_shaped(window: &WindowDescription) -> bool {
    window.layer == 0
        && INDICATOR_WIDTH.contains(&window.bounds.width)
        && INDICATOR_HEIGHT.contains(&window.bounds.height)
}

fn contains(outer: &WindowBounds, inner: &WindowBounds) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && inner.x + inner.width <= outer.x + outer.width
        && inner.y + inner.height <= outer.y + outer.height
}

/// The executable path of `pid`, as `proc_pidpath` reports it.
pub(crate) fn executable_for_pid(pid: i32) -> Option<String> {
    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let len = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    if len <= 0 {
        return None;
    }
    buffer.truncate(len as usize);
    String::from_utf8(buffer).ok()
}
pub(crate) fn prefer_layer0(windows: &mut Vec<WindowInfo>) {
    if windows.iter().any(|w| w.layer == 0) {
        windows.retain(|w| w.layer == 0);
    }
}

/// Enumerate windows on every CGWindow layer, including the accessory layers
/// (`layer != 0`) that [`all_windows`] hides.
///
/// Only used to answer "does this CGWindowID exist, and who owns it?" — the
/// question `list_windows` must NOT answer, because surfacing tooltips,
/// popovers, the Dock and every NSMenu window would swamp callers. Keeping the
/// layer filter on enumeration and off identity lookup is what lets
/// `get_window_state` tell "no such window" apart from "exists, but is not a
/// layer-0 window" (issue #2237).
pub(crate) fn all_windows_any_layer() -> Vec<WindowInfo> {
    enumerate_windows(
        kCGWindowListExcludeDesktopElements,
        LayerFilter::AnyLayer,
        None,
        false,
    )
    .windows
}

/// `kCGModalPanelWindowLevel`: the layer of an app's alerts, open and save
/// panels and other app-modal dialogs.
const MODAL_PANEL_LAYER: i32 = 8;

/// Smallest edge, in points, of a layer-8 window that counts as a modal panel.
/// The system keeps invisible helpers on that layer too (UserNotificationCenter
/// holds an untitled 4×4 pt window at alpha 0 that WindowServer reports on
/// screen and frontmost); a real alert or open/save panel is far larger.
const MIN_MODAL_PANEL_EDGE_PT: f64 = 40.0;

/// Which CGWindow layers an enumeration admits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayerFilter {
    /// Normal application windows only.
    ZeroOnly,
    /// Normal windows and modal panels — what `list_windows` reports without
    /// a pid. A modal panel holds its app's key focus, so a caller that
    /// cannot see it cannot answer it. A layer-8 window counts only when it
    /// is visible (alpha above 0) and panel-sized; titles are not required,
    /// since alerts are often untitled.
    ZeroAndModalPanels,
    /// Every layer, accessory windows included.
    AnyLayer,
}

/// Whether one WindowServer entry was read well enough for the enumeration
/// to stay complete. An unreadable id or owner could be any window. For an
/// every-layer read, an unreadable layer of a wanted window could hide a
/// window the caller filters by layer (a menu window at layer 101), so it
/// counts too; a layer-0 read keeps its old behaviour.
fn entry_readable(
    has_window_number: bool,
    has_owner_pid: bool,
    has_layer: bool,
    layer_matters: bool,
) -> bool {
    has_window_number && has_owner_pid && (has_layer || !layer_matters)
}

impl LayerFilter {
    fn admits(self, window: &WindowDescription) -> bool {
        match self {
            LayerFilter::ZeroOnly => window.layer == 0,
            LayerFilter::ZeroAndModalPanels => {
                window.layer == 0
                    || (window.layer == MODAL_PANEL_LAYER
                        && window.alpha > 0.0
                        && window.bounds.width >= MIN_MODAL_PANEL_EDGE_PT
                        && window.bounds.height >= MIN_MODAL_PANEL_EDGE_PT)
            }
            LayerFilter::AnyLayer => true,
        }
    }
}

/// The windows `list_windows` reports without a pid: normal windows and
/// modal panels, with the Space snapshot.
pub(crate) fn listed_windows_with_space_snapshot(on_screen_only: bool) -> WindowEnumeration {
    let on_screen = if on_screen_only {
        kCGWindowListOptionOnScreenOnly
    } else {
        0
    };
    enumerate_windows(
        on_screen | kCGWindowListExcludeDesktopElements,
        LayerFilter::ZeroAndModalPanels,
        None,
        true,
    )
}
/// One window as WindowServer describes it, before Space membership and
/// stacking order are attached.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WindowDescription {
    pub(crate) window_id: u32,
    pub(crate) pid: i32,
    pub(crate) app_name: String,
    pub(crate) title: String,
    pub(crate) bounds: WindowBounds,
    pub(crate) layer: i32,
    pub(crate) is_on_screen: bool,
    /// `kCGWindowAlpha`: 0 is fully transparent.
    pub(crate) alpha: f64,
}

/// Parse one CGWindowList description dictionary.
fn parse_description(item: core_foundation::base::CFTypeRef) -> Option<WindowDescription> {
    use core_foundation::{
        base::{CFGetTypeID, TCFType},
        boolean::CFBoolean,
        dictionary::CFDictionary,
        number::CFNumber,
        string::CFString,
    };
    use std::os::raw::c_void;

    // Each item should be a CFDictionary.
    let dict_type = CFDictionary::<*const c_void, *const c_void>::type_id();
    if unsafe { CFGetTypeID(item) } != dict_type {
        return None;
    }

    let dict: CFDictionary<*const c_void, *const c_void> =
        unsafe { CFDictionary::wrap_under_get_rule(item as _) };

    // Helper: get number from dict by key string.
    let get_num = |key: &str| -> i64 {
        let k = CFString::new(key);
        dict.find(k.as_concrete_TypeRef() as *const c_void)
            .and_then(|v| unsafe {
                let v = *v;
                if CFGetTypeID(v) == CFNumber::type_id() {
                    CFNumber::wrap_under_get_rule(v as _).to_i64()
                } else {
                    None
                }
            })
            .unwrap_or(0)
    };

    let get_str = |key: &str| -> String {
        let k = CFString::new(key);
        dict.find(k.as_concrete_TypeRef() as *const c_void)
            .and_then(|v| unsafe {
                let v = *v;
                if CFGetTypeID(v) == CFString::type_id() {
                    Some(CFString::wrap_under_get_rule(v as _).to_string())
                } else {
                    None
                }
            })
            .unwrap_or_default()
    };

    let get_bool = |key: &str| -> bool {
        let k = CFString::new(key);
        dict.find(k.as_concrete_TypeRef() as *const c_void)
            .map(|v| unsafe {
                let v = *v;
                if CFGetTypeID(v) == CFBoolean::type_id() {
                    bool::from(CFBoolean::wrap_under_get_rule(v as _))
                } else {
                    false
                }
            })
            .unwrap_or(false)
    };

    let window_id = get_num("kCGWindowNumber") as u32;
    let pid = get_num("kCGWindowOwnerPID") as i32;
    let app_name = get_str("kCGWindowOwnerName");
    let title = get_str("kCGWindowName");
    let layer = get_num("kCGWindowLayer") as i32;
    let is_on_screen = get_bool("kCGWindowIsOnscreen");
    let alpha = get_bounds_num(&dict, "kCGWindowAlpha");

    // Parse bounds dict.
    let bounds = {
        let bk = CFString::new("kCGWindowBounds");
        dict.find(bk.as_concrete_TypeRef() as *const c_void)
            .and_then(|v| unsafe {
                let v = *v;
                if CFGetTypeID(v) == CFDictionary::<*const c_void, *const c_void>::type_id() {
                    let bd: CFDictionary<*const c_void, *const c_void> =
                        CFDictionary::wrap_under_get_rule(v as _);
                    let x = get_bounds_num(&bd, "X");
                    let y = get_bounds_num(&bd, "Y");
                    let w = get_bounds_num(&bd, "Width");
                    let h = get_bounds_num(&bd, "Height");
                    Some(WindowBounds {
                        x,
                        y,
                        width: w,
                        height: h,
                    })
                } else {
                    None
                }
            })
            .unwrap_or(WindowBounds {
                x: 0.,
                y: 0.,
                width: 0.,
                height: 0.,
            })
    };

    Some(WindowDescription {
        window_id,
        pid,
        app_name,
        title,
        bounds,
        layer,
        is_on_screen,
        alpha,
    })
}

fn enumerate_windows(
    options: u32,
    layers: LayerFilter,
    pid_filter: Option<i32>,
    spaces: bool,
) -> WindowEnumeration {
    use core_foundation::{
        array::CFArray,
        base::{CFGetTypeID, CFTypeRef, TCFType},
        dictionary::CFDictionary,
        number::CFNumber,
        string::CFString,
    };
    use std::os::raw::c_void;

    let space_query = spaces
        .then(crate::input::skylight::SpaceQuery::new)
        .flatten();
    let current_space_id = space_query
        .as_ref()
        .and_then(|query| query.current_space_id());

    let raw_ref = unsafe { CGWindowListCopyWindowInfo(options, kCGNullWindowID) };
    if raw_ref.is_null() {
        return WindowEnumeration {
            windows: vec![],
            current_space_id,
            complete: false,
        };
    }

    let raw: CFArray<CFTypeRef> = unsafe { CFArray::wrap_under_create_rule(raw_ref as _) };
    let mut results = Vec::new();
    let mut complete = true;

    for item in raw.iter() {
        let item = *item;
        // Each item should be a CFDictionary.
        let dict_type = CFDictionary::<*const c_void, *const c_void>::type_id();
        if unsafe { CFGetTypeID(item) } != dict_type {
            complete = false;
            continue;
        }

        let dict: CFDictionary<*const c_void, *const c_void> =
            unsafe { CFDictionary::wrap_under_get_rule(item as _) };

        // Helper: get number from dict by key string.
        let find_num = |key: &str| -> Option<i64> {
            let k = CFString::new(key);
            dict.find(k.as_concrete_TypeRef() as *const c_void)
                .and_then(|v| unsafe {
                    let v = *v;
                    if CFGetTypeID(v) == CFNumber::type_id() {
                        CFNumber::wrap_under_get_rule(v as _).to_i64()
                    } else {
                        None
                    }
                })
        };
        let window_number = find_num("kCGWindowNumber");
        let owner_pid = find_num("kCGWindowOwnerPID");
        let layer_number = find_num("kCGWindowLayer");
        let wanted_pid = owner_pid
            .is_some_and(|owner| pid_filter.is_none_or(|wanted| i64::from(wanted) == owner));
        if !entry_readable(
            window_number.is_some(),
            owner_pid.is_some(),
            layer_number.is_some(),
            layers == LayerFilter::AnyLayer && wanted_pid,
        ) {
            complete = false;
        }
        let Some(description) = parse_description(item) else {
            complete = false;
            continue;
        };
        if !layers.admits(&description) {
            continue;
        }
        let WindowDescription {
            window_id,
            pid,
            app_name,
            title,
            bounds,
            layer,
            is_on_screen,
            ..
        } = description;

        if pid_filter.is_some_and(|wanted| wanted != pid) {
            continue;
        }

        results.push(WindowInfo {
            window_id,
            pid,
            app_name,
            title,
            bounds,
            layer,
            z_index: None,
            is_on_screen,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
        });
    }

    let live_front_to_back = if options & kCGWindowListOptionOnScreenOnly == 0 {
        on_screen_window_ids(options)
    } else {
        results.iter().map(|w| w.window_id).collect()
    };
    apply_live_z_order(&mut results, &live_front_to_back);
    normalize_z_indices(&mut results);

    if let Some(query) = &space_query {
        fill_window_spaces(query, &mut results);
    }

    WindowEnumeration {
        windows: results,
        current_space_id,
        complete,
    }
}

/// The two per-window Space reads an enumeration makes, behind a trait so the
/// single-window lookup can be checked against the full enumeration.
trait WindowSpaceSource {
    fn window_space_ids(&self, window_id: u32) -> Option<Vec<u64>>;
    fn current_space_for_window(&self, window_id: u32) -> Option<u64>;
}

impl WindowSpaceSource for crate::input::skylight::SpaceQuery {
    fn window_space_ids(&self, window_id: u32) -> Option<Vec<u64>> {
        crate::input::skylight::SpaceQuery::window_space_ids(self, window_id)
    }
    fn current_space_for_window(&self, window_id: u32) -> Option<u64> {
        crate::input::skylight::SpaceQuery::current_space_for_window(self, window_id)
    }
}

fn fill_window_spaces(source: &impl WindowSpaceSource, windows: &mut [WindowInfo]) {
    for window in windows {
        let space_ids = source.window_space_ids(window.window_id);
        let display_space_id = space_ids
            .as_ref()
            .and_then(|_| source.current_space_for_window(window.window_id));
        apply_window_space_metadata(window, space_ids, display_space_id);
    }
}

/// `window_id`'s row from `windows` with its Space metadata read for that
/// window alone: the values [`all_windows`] reports for it, without two Space
/// round trips for every other window on the system.
fn layer0_window_with_spaces_in(
    windows: Vec<WindowInfo>,
    source: Option<&impl WindowSpaceSource>,
    window_id: u32,
) -> Option<WindowInfo> {
    let mut window = windows.into_iter().find(|w| w.window_id == window_id)?;
    if let Some(source) = source {
        fill_window_spaces(source, std::slice::from_mut(&mut window));
    }
    Some(window)
}

fn layer0_window_with_spaces(window_id: u32) -> Option<WindowInfo> {
    // Same order as the full enumeration: the Space query first, then the list.
    let space_query = crate::input::skylight::SpaceQuery::new();
    layer0_window_with_spaces_in(
        all_windows_without_spaces(),
        space_query.as_ref(),
        window_id,
    )
}

/// One CGWindowList entry, reduced to the identity fields closure needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RawWindowIdentity {
    NotADictionary,
    Entry {
        window_id: Option<i64>,
        pid: Option<i64>,
    },
}

/// Every window id WindowServer reported for one pid at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowIdSnapshot {
    /// The list was returned and every entry that could belong to the pid was
    /// readable. Only then does a missing id mean the window is gone.
    pub(crate) complete: bool,
    /// Ascending, deduplicated. Empty when incomplete.
    pub(crate) window_ids: Vec<u32>,
}

/// The pid's window ids from raw WindowServer entries. Any entry whose owner
/// is unreadable could be the pid's, and any of the pid's entries without a
/// valid id could be the window being asked about, so either makes the
/// snapshot incomplete rather than silently short.
pub(crate) fn window_ids_for_pid(
    entries: Option<Vec<RawWindowIdentity>>,
    pid: i32,
) -> WindowIdSnapshot {
    let incomplete = || WindowIdSnapshot {
        complete: false,
        window_ids: Vec::new(),
    };
    let Some(entries) = entries else {
        return incomplete();
    };
    let mut window_ids = Vec::new();
    for entry in entries {
        let RawWindowIdentity::Entry {
            window_id,
            pid: owner,
        } = entry
        else {
            return incomplete();
        };
        let Some(owner) = owner.and_then(|owner| i32::try_from(owner).ok()) else {
            return incomplete();
        };
        if owner != pid {
            continue;
        }
        match window_id
            .and_then(|id| u32::try_from(id).ok())
            .filter(|id| *id > 0)
        {
            Some(id) => window_ids.push(id),
            None => return incomplete(),
        }
    }
    window_ids.sort_unstable();
    window_ids.dedup();
    WindowIdSnapshot {
        complete: true,
        window_ids,
    }
}

/// Every window id the current user session's WindowServer lists for 'pid'
/// right now: every layer and Space, on or off screen, desktop elements
/// included, before any of list_windows' filtering. A window the app closed
/// is no longer listed; a hidden, minimized or other-Space window still is.
pub(crate) fn pid_window_id_snapshot(pid: i32) -> WindowIdSnapshot {
    use core_foundation::{
        array::CFArray,
        base::{CFGetTypeID, CFTypeRef, TCFType},
        dictionary::CFDictionary,
        number::CFNumber,
        string::CFString,
    };
    use std::os::raw::c_void;

    // kCGWindowListOptionAll: no on-screen or desktop-element restriction.
    let raw_ref = unsafe { CGWindowListCopyWindowInfo(0, kCGNullWindowID) };
    if raw_ref.is_null() {
        return window_ids_for_pid(None, pid);
    }
    let raw: CFArray<CFTypeRef> = unsafe { CFArray::wrap_under_create_rule(raw_ref as _) };
    let dict_type = CFDictionary::<*const c_void, *const c_void>::type_id();
    let window_number_key = CFString::new("kCGWindowNumber");
    let owner_pid_key = CFString::new("kCGWindowOwnerPID");
    let entries = raw
        .iter()
        .map(|item| {
            let item = *item;
            if unsafe { CFGetTypeID(item) } != dict_type {
                return RawWindowIdentity::NotADictionary;
            }
            let dict: CFDictionary<*const c_void, *const c_void> =
                unsafe { CFDictionary::wrap_under_get_rule(item as _) };
            let number = |key: &CFString| {
                dict.find(key.as_concrete_TypeRef() as *const c_void)
                    .and_then(|value| unsafe {
                        let value = *value;
                        if CFGetTypeID(value) == CFNumber::type_id() {
                            CFNumber::wrap_under_get_rule(value as _).to_i64()
                        } else {
                            None
                        }
                    })
            };
            RawWindowIdentity::Entry {
                window_id: number(&window_number_key),
                pid: number(&owner_pid_key),
            }
        })
        .collect();
    window_ids_for_pid(Some(entries), pid)
}

/// Window ids from one on-screen pass, front to back. Unlike the all-windows
/// list, this order follows a raise (#3471).
fn on_screen_window_ids(options: u32) -> Vec<u32> {
    enumerate_windows(
        options | kCGWindowListOptionOnScreenOnly,
        LayerFilter::AnyLayer,
        None,
        false,
    )
    .windows
    .into_iter()
    .map(|window| window.window_id)
    .collect()
}

/// Rank windows by their place in the live on-screen order. A window missing
/// from it is off-screen, so its stacking is unknown and `z_index` is null.
fn apply_live_z_order(windows: &mut [WindowInfo], on_screen_front_to_back: &[u32]) {
    let total = on_screen_front_to_back.len();
    let positions: std::collections::HashMap<u32, usize> = on_screen_front_to_back
        .iter()
        .enumerate()
        .map(|(position, &window_id)| (window_id, position))
        .collect();
    for window in windows {
        window.z_index = positions.get(&window.window_id).map(|&position| {
            cua_driver_core::window_target::z_index_from_front_to_back(total, position)
        });
    }
}

/// Renumber the windows with a known `z_index` to the shared contract:
/// zero-based and contiguous, highest in front, relative order kept. Null
/// stays null. Run it after every filter so the returned values stay
/// contiguous.
pub(crate) fn normalize_z_indices(windows: &mut [WindowInfo]) {
    let mut ranked: Vec<(usize, usize)> = windows
        .iter()
        .enumerate()
        .filter_map(|(slot, window)| Some((window.z_index?, slot)))
        .collect();
    // Highest first; equal values keep array order, which is front to back.
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let total = ranked.len();
    for (position, (_, slot)) in ranked.into_iter().enumerate() {
        windows[slot].z_index = Some(cua_driver_core::window_target::z_index_from_front_to_back(
            total, position,
        ));
    }
}

fn apply_window_space_metadata(
    window: &mut WindowInfo,
    space_ids: Option<Vec<u64>>,
    current_space_id: Option<u64>,
) {
    window.on_current_space = window_on_current_space(space_ids.as_deref(), current_space_id);
    window.current_space_id = current_space_id;
    window.space_ids = space_ids;
}

fn window_on_current_space(
    space_ids: Option<&[u64]>,
    current_space_id: Option<u64>,
) -> Option<bool> {
    Some(space_ids?.contains(&current_space_id?))
}

fn get_bounds_num(
    dict: &core_foundation::dictionary::CFDictionary<
        *const std::os::raw::c_void,
        *const std::os::raw::c_void,
    >,
    key: &str,
) -> f64 {
    use core_foundation::{
        base::{CFGetTypeID, TCFType},
        number::CFNumber,
        string::CFString,
    };
    use std::os::raw::c_void;

    let k = CFString::new(key);
    dict.find(k.as_concrete_TypeRef() as *const c_void)
        .and_then(|v| unsafe {
            let v = *v;
            if CFGetTypeID(v) == CFNumber::type_id() {
                CFNumber::wrap_under_get_rule(v as _).to_f64()
            } else {
                None
            }
        })
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
}

/// Look up a window by its CGWindowID across every layer.
///
/// Returns `None` only when WindowServer has no record of the id at all —
/// which is precisely the "closed or fabricated window_id" signal callers need.
/// Whether `window` has the shape of an AppKit-internal helper window:
/// WindowServer reports it off screen, untitled, and in no Space. Real
/// windows that are minimized, hidden, or on another Space keep a Space or
/// stay listed in `AXWindows`; these helpers have neither, so no AX tool can
/// read, move, or focus them (issue #4525).
fn may_be_ax_less_helper(window: &WindowInfo) -> bool {
    !window.is_on_screen
        && window.title.trim().is_empty()
        && window.space_ids.as_ref().is_none_or(Vec::is_empty)
}

/// Drop helper-shaped windows that `pid`'s `AXWindows` does not list.
///
/// `ax_window_ids` is asked once per pid that owns a helper-shaped window.
/// When it returns `None` (no Accessibility trust, unresponsive app) every
/// window of that pid is kept: an unreadable AX list proves nothing.
pub(crate) fn retain_ax_reachable_with(
    windows: &mut Vec<WindowInfo>,
    mut ax_window_ids: impl FnMut(i32) -> Option<std::collections::HashSet<u32>>,
) {
    let mut by_pid: std::collections::HashMap<i32, Option<std::collections::HashSet<u32>>> =
        std::collections::HashMap::new();
    windows.retain(|window| {
        if !may_be_ax_less_helper(window) {
            return true;
        }
        by_pid
            .entry(window.pid)
            .or_insert_with(|| ax_window_ids(window.pid))
            .as_ref()
            .is_none_or(|ids| ids.contains(&window.window_id))
    });
}

/// [`retain_ax_reachable_with`] against the live `AXWindows` of each app.
///
/// Only applies to an enumeration whose Space query worked
/// (`current_space_id` is known): without it every window lacks Space
/// membership, and an off-Space window, which `AXWindows` also omits, would be
/// indistinguishable from a helper.
pub(crate) fn retain_ax_reachable(windows: &mut Vec<WindowInfo>, current_space_id: Option<u64>) {
    retain_ax_reachable_using(
        windows,
        current_space_id,
        crate::ax::bindings::ax_window_ids_of_pid,
    );
}

/// [`retain_ax_reachable`] with the AXWindows lookup supplied by the caller.
pub(crate) fn retain_ax_reachable_using(
    windows: &mut Vec<WindowInfo>,
    current_space_id: Option<u64>,
    ax_window_ids: impl FnMut(i32) -> Option<std::collections::HashSet<u32>>,
) {
    if current_space_id.is_some() {
        retain_ax_reachable_with(windows, ax_window_ids);
    }
}

pub fn window_info_by_id(window_id: u32) -> Option<WindowInfo> {
    all_windows_any_layer()
        .into_iter()
        .find(|w| w.window_id == window_id)
}

/// Whether `window_id` is on the current Space of its display. `None` when
/// WindowServer does not know the window or Space membership is unreadable.
pub fn window_on_current_space_by_id(window_id: u32) -> Option<bool> {
    layer0_window_with_spaces(window_id)?.on_current_space
}

/// WindowServer's Space and on-screen view of one layer-0 window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WindowSpaceView {
    /// See [`WindowInfo::on_current_space`].
    pub(crate) on_current_space: Option<bool>,
    /// `kCGWindowIsOnscreen`.
    pub(crate) is_on_screen: bool,
}

/// [`WindowSpaceView`] of `window_id`, or `None` when WindowServer does not
/// list it as a layer-0 window.
pub(crate) fn window_space_view_by_id(window_id: u32) -> Option<WindowSpaceView> {
    layer0_window_with_spaces(window_id).map(|w| WindowSpaceView {
        on_current_space: w.on_current_space,
        is_on_screen: w.is_on_screen,
    })
}

/// `kCGDraggingWindowLevel`: macOS WindowServer level for active OS drag-and-drop
/// drag images across all applications.
pub const DRAGGING_WINDOW_LEVEL: i32 = 500;

/// Whether any visible on-screen window represents an active macOS system drag session.
pub(crate) fn has_active_drag_window(windows: &[WindowInfo]) -> bool {
    windows.iter().any(|window| {
        window.is_on_screen
            && window.layer == DRAGGING_WINDOW_LEVEL
            && window.bounds.width >= 2.0
            && window.bounds.height >= 2.0
    })
}

#[cfg(test)]
std::thread_local! {
    static TEST_SYSTEM_DRAG_ACTIVE: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

/// Install a thread-local system-drag probe for tests without calling WindowServer.
#[cfg(test)]
pub(crate) fn with_test_system_drag_session<R>(active: bool, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_SYSTEM_DRAG_ACTIVE.with(|slot| slot.set(self.0));
        }
    }
    let prev = TEST_SYSTEM_DRAG_ACTIVE.with(|slot| slot.replace(Some(active)));
    let _reset = Reset(prev);
    f()
}

/// Whether a macOS OS-level drag session is currently active on screen.
///
/// Under `#[cfg(test)]`, never invokes WindowServer unless explicitly overridden
/// via [`with_test_system_drag_session`].
pub(crate) fn system_drag_session_active() -> bool {
    #[cfg(test)]
    {
        TEST_SYSTEM_DRAG_ACTIVE.with(|slot| slot.get().unwrap_or(false))
    }
    #[cfg(not(test))]
    {
        let enumeration = enumerate_windows(
            kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
            LayerFilter::AnyLayer,
            None,
            false,
        );
        enumeration.complete && has_active_drag_window(&enumeration.windows)
    }
}

/// Occlusion geometry of one target window against frontmost on-screen layer-0
/// windows on its display.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct WindowOcclusionReport {
    pub occluded: bool,
    pub occluder_fills_screen: bool,
    pub occluder_window_id: Option<u32>,
    pub occluder_pid: Option<i32>,
}

/// Pure occlusion geometry analyzer for `target_window_id`.
///
/// Ignores the driver's own overlay windows (`own_pid`) and zero-alpha windows.
/// `occluder_fills_screen` is true when a frontmost occluder covers at least 98%
/// of the display holding `target_window_id` (e.g. a fullscreen or maximized app),
/// meaning a pre-click compositor wake cannot safely uncover the target without
/// mutating window geometry.
pub(crate) fn analyze_window_occlusion(
    windows: &[WindowInfo],
    target_window_id: u32,
    display_bounds: &[WindowBounds],
    own_pid: i32,
) -> WindowOcclusionReport {
    let Some(target) = windows
        .iter()
        .find(|w| w.window_id == target_window_id && w.layer == 0)
    else {
        return WindowOcclusionReport::default();
    };
    let target_display = display_bounds
        .iter()
        .map(|display| (display, overlap_area(&target.bounds, display)))
        .filter(|(_, area)| *area > 0.0)
        .max_by(|(_, left), (_, right)| left.total_cmp(right))
        .map(|(display, _)| display);

    let mut frontmost_occluder: Option<&WindowInfo> = None;
    let mut fills_screen = false;
    for candidate in windows {
        if candidate.window_id == target_window_id
            || candidate.pid == own_pid
            || candidate.layer != 0
            || !candidate.is_on_screen
            || candidate.z_index <= target.z_index
        {
            continue;
        }
        if overlap_area(&candidate.bounds, &target.bounds) <= 0.0 {
            continue;
        }
        if frontmost_occluder.is_none_or(|prev| candidate.z_index > prev.z_index) {
            frontmost_occluder = Some(candidate);
        }
        if let Some(display) = target_display {
            let display_area = (display.width.max(0.0)) * (display.height.max(0.0));
            if display_area > 0.0
                && overlap_area(&candidate.bounds, display) >= display_area * 0.98
            {
                fills_screen = true;
            }
        }
    }

    match frontmost_occluder {
        Some(occluder) => WindowOcclusionReport {
            occluded: true,
            occluder_fills_screen: fills_screen,
            occluder_window_id: Some(occluder.window_id),
            occluder_pid: Some(occluder.pid),
        },
        None => WindowOcclusionReport::default(),
    }
}

/// Inspect live occlusion geometry for `target_window_id`.
#[cfg(not(test))]
pub(crate) fn inspect_window_occlusion(target_window_id: u32) -> WindowOcclusionReport {
    use core_graphics::display::CGDisplay;
    let windows = visible_windows_without_spaces();
    let displays = CGDisplay::active_displays()
        .unwrap_or_default()
        .into_iter()
        .map(|id| {
            let bounds = CGDisplay::new(id).bounds();
            WindowBounds {
                x: bounds.origin.x,
                y: bounds.origin.y,
                width: bounds.size.width,
                height: bounds.size.height,
            }
        })
        .collect::<Vec<_>>();
    analyze_window_occlusion(
        &windows,
        target_window_id,
        &displays,
        std::process::id() as i32,
    )
}

/// Look up a window's bounds by its CGWindowID.
///
/// Returns `None` if the window is not currently known to WindowServer
/// (e.g. it was closed or the window_id is stale).
pub fn window_bounds_by_id(window_id: u32) -> Option<WindowBounds> {
    describe_window(window_id).map(|w| w.bounds)
}

/// Who owns a requested CGWindowID, as seen by a caller that asked about `pid`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowOwner {
    /// The window exists and `pid` owns it.
    SamePid,
    /// The window exists, but a different process owns it. macOS hosts a
    /// sandboxed app's Open/Save panel in
    /// `com.apple.appkit.xpc.openAndSavePanelService`, so the panel's
    /// CGWindowID belongs to that service and not to the app that opened it
    /// (issue #2237).
    ForeignPid {
        owner_pid: i32,
        owner_app_name: String,
    },
    /// WindowServer has no record of the id — closed, stale, or fabricated.
    Unknown,
}

/// Whether `app_name` identifies macOS's out-of-process Open/Save panel service.
pub fn is_open_or_save_panel_app_name(app_name: &str) -> bool {
    app_name.eq_ignore_ascii_case("Open and Save Panel Service")
        || app_name == crate::save_panel::SAVE_PANEL_SERVICE_BUNDLE
}

/// Whether a [`WindowOwner`] points to the out-of-process Open/Save panel host.
pub fn is_open_or_save_panel_owner(owner: &WindowOwner) -> bool {
    matches!(
        owner,
        WindowOwner::ForeignPid { owner_app_name, .. }
            if is_open_or_save_panel_app_name(owner_app_name)
    )
}

/// Pure form of [`is_open_or_save_panel_window`] with an injectable bundle-id lookup.
pub(crate) fn is_open_or_save_panel_window_with<F>(
    window: &WindowInfo,
    bundle_id_for_pid: F,
) -> bool
where
    F: FnOnce(i32) -> Option<String>,
{
    is_open_or_save_panel_app_name(&window.app_name)
        || bundle_id_for_pid(window.pid).as_deref()
            == Some(crate::save_panel::SAVE_PANEL_SERVICE_BUNDLE)
}

/// Whether `window` is owned by macOS's out-of-process Open/Save panel service.
pub fn is_open_or_save_panel_window(window: &WindowInfo) -> bool {
    is_open_or_save_panel_window_with(window, crate::apps::bundle_id_for_pid)
}

/// Pure form of [`resolve_window_owner`] over an already-enumerated window
/// list, so the ownership decision is testable without a WindowServer.
pub fn resolve_window_owner_in(windows: &[WindowInfo], pid: i32, window_id: u32) -> WindowOwner {
    match windows.iter().find(|w| w.window_id == window_id) {
        None => WindowOwner::Unknown,
        Some(w) if w.pid == pid => WindowOwner::SamePid,
        Some(w) => WindowOwner::ForeignPid {
            owner_pid: w.pid,
            owner_app_name: w.app_name.clone(),
        },
    }
}

/// Resolve whether `pid` really owns `window_id`. Blocking (one WindowServer
/// lookup of that window).
pub fn resolve_window_owner(pid: i32, window_id: u32) -> WindowOwner {
    match describe_window(window_id) {
        None => WindowOwner::Unknown,
        Some(w) if w.pid == pid => WindowOwner::SamePid,
        Some(w) => WindowOwner::ForeignPid {
            owner_pid: w.pid,
            owner_app_name: w.app_name,
        },
    }
}

/// Select the best window_id for a pid.
pub fn resolve_main_window_id(pid: i32) -> anyhow::Result<u32> {
    let mut pid_windows = enumerate_windows(
        kCGWindowListExcludeDesktopElements,
        LayerFilter::AnyLayer,
        Some(pid),
        false,
    )
    .windows;
    prefer_layer0(&mut pid_windows);
    if pid_windows.is_empty() {
        anyhow::bail!("pid {pid} has no windows");
    }
    let mut on_screen: Vec<&WindowInfo> = pid_windows.iter().filter(|w| w.is_on_screen).collect();
    if !on_screen.is_empty() {
        on_screen.sort_by_key(|window| std::cmp::Reverse(window.z_index));
        return Ok(on_screen[0].window_id);
    }
    let largest = pid_windows.iter().max_by(|a, b| {
        let area_a = a.bounds.width * a.bounds.height;
        let area_b = b.bounds.width * b.bounds.height;
        area_a
            .partial_cmp(&area_b)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(largest.unwrap().window_id)
}

/// kCGPopUpMenuWindowLevel: the WindowServer layer of an open menu's window.
const MENU_WINDOW_LAYER: i32 = 101;

/// The ids of the menu windows `pid` has on screen; `None` when
/// WindowServer's window list could not be read (unknown, never "no menu").
pub(crate) fn menu_window_ids(pid: i32) -> Option<Vec<u32>> {
    let windows = all_windows_any_layer();
    (!windows.is_empty()).then(|| {
        windows
            .iter()
            .filter(|w| w.pid == pid && w.is_on_screen && w.layer == MENU_WINDOW_LAYER)
            .map(|w| w.window_id)
            .collect()
    })
}

/// How many menu windows of `pid` are on screen that were not in `before`;
/// `None` when unknown.
pub(crate) fn new_menu_windows(pid: i32, before: &[u32]) -> Option<usize> {
    menu_window_ids(pid).map(|ids| ids.iter().filter(|id| !before.contains(id)).count())
}

/// `Some(true)` once no menu window of `pid` outside `before` is on screen
/// (polled for up to 400 ms), `Some(false)` when one still is, `None` when
/// that could not be read.
pub(crate) fn wait_for_new_menus_closed(pid: i32, before: &[u32]) -> Option<bool> {
    poll_until_no_menu(
        || new_menu_windows(pid, before),
        std::time::Duration::from_millis(400),
    )
}

fn poll_until_no_menu(
    mut open_menus: impl FnMut() -> Option<usize>,
    timeout: std::time::Duration,
) -> Option<bool> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if open_menus()? == 0 {
            return Some(true);
        }
        if std::time::Instant::now() >= deadline {
            return Some(false);
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_list_admits_modal_panels_and_no_other_accessory_layer() {
        let window =
            |layer: i32, alpha: f64, width: f64, height: f64, title: &str| WindowDescription {
                window_id: 1,
                pid: 1,
                app_name: "App".into(),
                title: title.into(),
                bounds: WindowBounds {
                    x: 0.0,
                    y: 0.0,
                    width,
                    height,
                },
                layer,
                is_on_screen: true,
                alpha,
            };
        let panel = |layer| window(layer, 1.0, 420.0, 180.0, "");
        // Floating panels, the Dock, the menu bar, status items, pop-up menus.
        for accessory in [-1, 3, 20, 24, 25, 101] {
            assert!(!LayerFilter::ZeroAndModalPanels.admits(&panel(accessory)));
        }
        assert!(LayerFilter::ZeroAndModalPanels.admits(&panel(0)));
        // An untitled alert is still a modal panel.
        assert!(LayerFilter::ZeroAndModalPanels.admits(&panel(MODAL_PANEL_LAYER)));
        // UserNotificationCenter's invisible helper: layer 8, alpha 0, 4×4, untitled.
        let helper = window(MODAL_PANEL_LAYER, 0.0, 4.0, 4.0, "");
        assert!(!LayerFilter::ZeroAndModalPanels.admits(&helper));
        // Each condition alone excludes a layer-8 window.
        assert!(!LayerFilter::ZeroAndModalPanels.admits(&window(
            MODAL_PANEL_LAYER,
            0.0,
            420.0,
            180.0,
            ""
        )));
        assert!(!LayerFilter::ZeroAndModalPanels.admits(&window(
            MODAL_PANEL_LAYER,
            1.0,
            4.0,
            180.0,
            ""
        )));
        assert!(!LayerFilter::ZeroAndModalPanels.admits(&window(
            MODAL_PANEL_LAYER,
            1.0,
            420.0,
            4.0,
            ""
        )));
        // Normal windows are not size- or alpha-filtered here.
        assert!(LayerFilter::ZeroAndModalPanels.admits(&window(0, 0.0, 4.0, 4.0, "")));
        assert!(!LayerFilter::ZeroOnly.admits(&panel(MODAL_PANEL_LAYER)));
        assert!(LayerFilter::AnyLayer.admits(&panel(101)));
    }

    /// Every per-window lookup must agree with the enumeration it replaced,
    /// for every window in the live session (desktop elements included).
    #[test]
    #[ignore = "reads the live WindowServer; run with --ignored on a macOS desktop"]
    fn single_window_lookups_match_the_enumerations() {
        let listed = all_windows_any_layer();
        let with_spaces = all_windows();
        let every = enumerate_windows(0, LayerFilter::AnyLayer, None, false).windows;
        assert!(!every.is_empty());
        let mut desktop_elements = 0;
        for window in &every {
            let enumerated = listed.iter().find(|w| w.window_id == window.window_id);
            let described = describe_window(window.window_id);
            match (enumerated, described.as_ref()) {
                (None, None) => desktop_elements += 1,
                (Some(enumerated), Some(described)) => {
                    assert_eq!(described.pid, enumerated.pid);
                    assert_eq!(described.app_name, enumerated.app_name);
                    assert_eq!(described.title, enumerated.title);
                    assert_eq!(described.bounds, enumerated.bounds);
                    assert_eq!(described.layer, enumerated.layer);
                    assert_eq!(described.is_on_screen, enumerated.is_on_screen);
                }
                (enumerated, described) => panic!(
                    "window {} (layer {}) enumerated={} described={}",
                    window.window_id,
                    window.layer,
                    enumerated.is_some(),
                    described.is_some(),
                ),
            }
            let layer0 = with_spaces.iter().find(|w| w.window_id == window.window_id);
            assert_eq!(
                window_space_view_by_id(window.window_id),
                layer0.map(|w| WindowSpaceView {
                    on_current_space: w.on_current_space,
                    is_on_screen: w.is_on_screen,
                }),
                "window {}",
                window.window_id
            );
            assert_eq!(
                resolve_window_owner(window.pid, window.window_id),
                resolve_window_owner_in(&listed, window.pid, window.window_id)
            );
        }
        assert_eq!(describe_window(u32::MAX), None);
        eprintln!(
            "{} windows, {} desktop elements",
            every.len(),
            desktop_elements
        );
    }

    /// Median of 50 lookups, enumeration against single-window description.
    #[test]
    #[ignore = "timing; reads the live WindowServer"]
    fn single_window_lookup_timing() {
        fn median_us(mut f: impl FnMut()) -> u128 {
            let mut runs: Vec<u128> = (0..50)
                .map(|_| {
                    let start = std::time::Instant::now();
                    f();
                    start.elapsed().as_micros()
                })
                .collect();
            runs.sort_unstable();
            runs[runs.len() / 2]
        }
        let windows = all_windows();
        let target = windows
            .iter()
            .find(|w| w.is_on_screen)
            .expect("a visible window")
            .window_id;
        let old_info = median_us(|| {
            let _ = all_windows_any_layer()
                .into_iter()
                .find(|w| w.window_id == target);
        });
        let new_info = median_us(|| {
            let _ = describe_window(target);
        });
        let old_space = median_us(|| {
            let _ = all_windows()
                .into_iter()
                .find(|w| w.window_id == target)
                .map(|w| w.on_current_space);
        });
        let new_space = median_us(|| {
            let _ = window_on_current_space_by_id(target);
        });
        eprintln!(
            "windows={} window_info_by_id old={}us new(describe_window)={}us; window_on_current_space_by_id old={}us new={}us",
            windows.len(), old_info, new_info, old_space, new_space
        );
    }

    #[test]
    fn pid_window_id_snapshot_lists_every_id_of_the_pid_and_flags_unreadable_entries() {
        use RawWindowIdentity::{Entry, NotADictionary};
        let entry = |window_id: i64, pid: i64| Entry {
            window_id: Some(window_id),
            pid: Some(pid),
        };

        // Every layer, Space and on/off-screen state arrives as an entry; the
        // snapshot keeps every id of the pid, ascending and deduplicated.
        let listed = window_ids_for_pid(
            Some(vec![entry(12, 7), entry(5, 7), entry(9, 8), entry(12, 7)]),
            7,
        );
        assert!(listed.complete);
        assert_eq!(listed.window_ids, [5, 12]);

        // A complete snapshot without the pid's windows is meaningful.
        let none_left = window_ids_for_pid(Some(vec![entry(9, 8)]), 7);
        assert!(none_left.complete);
        assert!(none_left.window_ids.is_empty());

        // An id with an unreadable owner elsewhere does not matter only when
        // the owner is readable.
        let other_owner = window_ids_for_pid(
            Some(vec![
                entry(5, 7),
                Entry {
                    window_id: None,
                    pid: Some(8),
                },
            ]),
            7,
        );
        assert!(other_owner.complete);
        assert_eq!(other_owner.window_ids, [5]);

        for (case, entries) in [
            ("WindowServer returned no list", None),
            (
                "an entry is not a dictionary",
                Some(vec![entry(5, 7), NotADictionary]),
            ),
            (
                "an owner pid is missing",
                Some(vec![
                    entry(5, 7),
                    Entry {
                        window_id: Some(6),
                        pid: None,
                    },
                ]),
            ),
            (
                "an owner pid is out of range",
                Some(vec![entry(6, i64::from(i32::MAX) + 1)]),
            ),
            (
                "the pid's window id is missing",
                Some(vec![Entry {
                    window_id: None,
                    pid: Some(7),
                }]),
            ),
            ("the pid's window id is zero", Some(vec![entry(0, 7)])),
            ("the pid's window id is negative", Some(vec![entry(-1, 7)])),
            (
                "the pid's window id is out of range",
                Some(vec![entry(i64::from(u32::MAX) + 1, 7)]),
            ),
        ] {
            let snapshot = window_ids_for_pid(entries, 7);
            assert!(!snapshot.complete, "{case}");
            assert!(snapshot.window_ids.is_empty(), "{case}: no partial id set");
        }
    }

    #[test]
    fn an_unreadable_layer_makes_an_every_layer_read_incomplete() {
        assert!(entry_readable(true, true, true, true));
        assert!(!entry_readable(true, true, false, true));
        // A layer-0 read, or another app's window, keeps its behaviour.
        assert!(entry_readable(true, true, false, false));
        assert!(!entry_readable(false, true, true, false));
        assert!(!entry_readable(true, false, true, false));
    }

    #[test]
    #[ignore = "reads the live WindowServer; window_ids_for_pid covers the logic with fake entries"]
    fn live_pid_window_id_snapshot_reads_window_server() {
        // The test process owns no windows. A complete live snapshot therefore
        // lists none for it; an unavailable WindowServer reports incomplete.
        let snapshot = pid_window_id_snapshot(std::process::id() as i32);
        assert!(snapshot.window_ids.is_empty(), "{snapshot:?}");
    }

    #[test]
    fn bounds_numbers_preserve_finite_values_and_default_non_finite_or_missing_values() {
        use core_foundation::{
            base::TCFType, dictionary::CFDictionary, number::CFNumber, string::CFString,
        };

        let bounds = CFDictionary::from_CFType_pairs(&[
            (
                CFString::new("X").as_CFType(),
                CFNumber::from(12.5).as_CFType(),
            ),
            (
                CFString::new("Y").as_CFType(),
                CFNumber::from(f64::INFINITY).as_CFType(),
            ),
            (
                CFString::new("Width").as_CFType(),
                CFNumber::from(f64::NAN).as_CFType(),
            ),
            (
                CFString::new("Height").as_CFType(),
                CFNumber::from(f64::NEG_INFINITY).as_CFType(),
            ),
        ]);
        let bounds = unsafe { CFDictionary::wrap_under_get_rule(bounds.as_concrete_TypeRef()) };

        assert_eq!(get_bounds_num(&bounds, "X"), 12.5);
        assert_eq!(get_bounds_num(&bounds, "Y"), 0.0);
        assert_eq!(get_bounds_num(&bounds, "Width"), 0.0);
        assert_eq!(get_bounds_num(&bounds, "Height"), 0.0);
        assert_eq!(get_bounds_num(&bounds, "Missing"), 0.0);
    }

    #[test]
    fn space_membership_checks_all_spaces_for_a_window() {
        assert_eq!(window_on_current_space(Some(&[2, 4]), Some(4)), Some(true));
        assert_eq!(window_on_current_space(Some(&[2, 4]), Some(3)), Some(false));
    }

    #[test]
    fn space_membership_stays_unknown_without_either_side() {
        assert_eq!(window_on_current_space(None, Some(4)), None);
        assert_eq!(window_on_current_space(Some(&[4]), None), None);
    }

    #[test]
    fn per_window_current_space_is_the_one_used_for_membership() {
        let mut secondary_display_window = window(42, 800, "TextEdit");
        apply_window_space_metadata(&mut secondary_display_window, Some(vec![2, 4]), Some(4));

        assert_eq!(secondary_display_window.current_space_id, Some(4));
        assert_eq!(secondary_display_window.space_ids, Some(vec![2, 4]));
        assert_eq!(secondary_display_window.on_current_space, Some(true));
        assert!(secondary_display_window
            .space_ids
            .as_deref()
            .is_some_and(|spaces| spaces.contains(
                &secondary_display_window
                    .current_space_id
                    .expect("display Space must be present")
            )));
    }

    fn window(window_id: u32, pid: i32, app_name: &str) -> WindowInfo {
        WindowInfo {
            window_id,
            pid,
            app_name: app_name.into(),
            title: String::new(),
            bounds: WindowBounds {
                x: 0.,
                y: 580.,
                width: 500.,
                height: 500.,
            },
            layer: 0,
            z_index: Some(1),
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
        }
    }

    /// Spaces per window, with every window whose Spaces were asked for.
    struct FakeSpaces {
        spaces: std::collections::HashMap<u32, Vec<u64>>,
        display_space: std::collections::HashMap<u32, u64>,
        asked: std::cell::RefCell<Vec<u32>>,
    }

    impl WindowSpaceSource for FakeSpaces {
        fn window_space_ids(&self, window_id: u32) -> Option<Vec<u64>> {
            self.asked.borrow_mut().push(window_id);
            self.spaces.get(&window_id).cloned()
        }
        fn current_space_for_window(&self, window_id: u32) -> Option<u64> {
            self.display_space.get(&window_id).copied()
        }
    }

    #[test]
    fn one_window_space_lookup_matches_the_full_enumeration_and_asks_only_for_it() {
        let fake = FakeSpaces {
            // 1 is on the current Space, 2 on another one, 3 has no Space
            // answer, 4 is on a second display with its own current Space.
            spaces: [(1, vec![7]), (2, vec![9]), (4, vec![11, 12])].into(),
            display_space: [(1, 7), (2, 7), (3, 7), (4, 12)].into(),
            asked: Default::default(),
        };
        let listed: Vec<WindowInfo> = (1..=4).map(|id| window(id, 50, "App")).collect();
        let mut enumerated = listed.clone();
        fill_window_spaces(&fake, &mut enumerated);
        for target in 1..=4 {
            fake.asked.borrow_mut().clear();
            let one = layer0_window_with_spaces_in(listed.clone(), Some(&fake), target)
                .expect("listed window");
            assert_eq!(*fake.asked.borrow(), [target]);
            let full = &enumerated[target as usize - 1];
            assert_eq!(one.on_current_space, full.on_current_space);
            assert_eq!(one.current_space_id, full.current_space_id);
            assert_eq!(one.space_ids, full.space_ids);
            assert_eq!(one.is_on_screen, full.is_on_screen);
        }
        assert_eq!(enumerated[0].on_current_space, Some(true));
        assert_eq!(enumerated[1].on_current_space, Some(false));
        assert_eq!(enumerated[2].on_current_space, None);
        assert_eq!(enumerated[3].on_current_space, Some(true));

        // An unlisted window is unknown, and nothing is asked for it.
        fake.asked.borrow_mut().clear();
        assert!(layer0_window_with_spaces_in(listed.clone(), Some(&fake), 99).is_none());
        assert!(fake.asked.borrow().is_empty());
        // Without a Space query the row keeps no Space metadata, as before.
        let bare = layer0_window_with_spaces_in(listed, None::<&FakeSpaces>, 2).unwrap();
        assert_eq!(bare.on_current_space, None);
    }

    fn surface(
        window_id: u32,
        pid: i32,
        title: &str,
        layer: i32,
        x: f64,
        y: f64,
    ) -> WindowDescription {
        WindowDescription {
            window_id,
            pid,
            app_name: "Google Chrome".into(),
            title: title.into(),
            bounds: WindowBounds {
                x,
                y,
                width: 200.,
                height: 100.,
            },
            layer,
            is_on_screen: true,
            alpha: 1.0,
        }
    }

    /// Chrome's main window at (0, 0), 1200 x 900.
    fn chrome_main() -> WindowDescription {
        WindowDescription {
            bounds: WindowBounds {
                x: 0.,
                y: 0.,
                width: 1200.,
                height: 900.,
            },
            ..surface(10, 42, "Issue 4242", 0, 0., 0.)
        }
    }

    #[test]
    fn popup_check_requires_window_list_and_target() {
        assert!(checked_surface_over(None, 42, 10, 150., 80.).is_none());
        assert!(checked_surface_over(Some(vec![chrome_main()]), 42, 99, 150., 80.).is_none());
        assert_eq!(
            checked_surface_over(Some(vec![chrome_main()]), 42, 10, 150., 80.),
            Some(None)
        );
    }

    #[test]
    fn an_untitled_same_app_popup_covers_the_point_under_it() {
        // The omnibox dropdown: an untitled layer-0 window of Chrome's pid.
        let popup = surface(11, 42, "", 0, 100., 50.);
        let windows = vec![popup.clone(), chrome_main()];
        assert_eq!(
            surface_over_in(windows.clone(), 42, 10, 150., 80.),
            Some(popup)
        );
        // Outside the popup the main window is on top.
        assert_eq!(surface_over_in(windows, 42, 10, 150., 400.), None);
    }

    #[test]
    fn a_same_app_menu_window_covers_the_point_under_it() {
        // A context menu sits at kCGPopUpMenuWindowLevel and keeps its title empty.
        let menu = surface(12, 42, "", MENU_WINDOW_LAYER, 300., 60.);
        let windows = vec![menu.clone(), chrome_main()];
        assert_eq!(surface_over_in(windows, 42, 10, 310., 70.), Some(menu));
    }

    #[test]
    fn only_surfaces_in_front_of_the_target_and_of_its_app_count() {
        let behind = surface(11, 42, "", 0, 100., 50.);
        assert_eq!(
            surface_over_in(vec![chrome_main(), behind], 42, 10, 150., 80.),
            None,
            "a popup behind the target does not cover it"
        );
        let other_app = surface(20, 99, "", MENU_WINDOW_LAYER, 100., 50.);
        assert_eq!(
            surface_over_in(vec![other_app, chrome_main()], 42, 10, 150., 80.),
            None,
            "another app's window is what background input routes past"
        );
        let sibling = surface(13, 42, "Second document", 0, 100., 50.);
        assert_eq!(
            surface_over_in(vec![sibling, chrome_main()], 42, 10, 150., 80.),
            None,
            "a titled sibling window is a target of its own, not a popup"
        );
        assert_eq!(
            surface_over_in(vec![chrome_main()], 42, 99, 150., 80.),
            None,
            "a target that is not on screen has nothing over it"
        );
    }

    #[test]
    fn a_window_in_front_that_overlaps_covers_the_target() {
        let target = surface(10, 42, "Target", 0, 0., 0.);
        let apart = surface(20, 99, "Elsewhere", 0, 500., 500.);
        let over = surface(21, 99, "In front", 0, 100., 50.);
        let overlay = surface(30, 7, "", 25, 50., 20.);
        let transparent = WindowDescription {
            alpha: 0.0,
            ..surface(22, 99, "", 0, 50., 20.)
        };
        assert_eq!(
            uncovered_in(
                &[apart.clone(), overlay, transparent, target.clone()],
                10,
                7
            ),
            Some(target.bounds.clone())
        );
        assert_eq!(uncovered_in(&[over.clone(), target.clone()], 10, 7), None);
        assert_eq!(
            uncovered_in(&[target.clone(), over], 10, 7),
            Some(target.bounds.clone()),
            "a window behind the target does not cover it"
        );
        assert_eq!(uncovered_in(&[apart], 10, 7), None, "not on screen");
    }

    #[test]
    fn incomplete_window_enumeration_never_proves_uncovered() {
        let target = surface(10, 42, "Target", 0, 0., 0.);
        assert_eq!(uncovered_if_complete(&[target], 10, 7, false), None);
    }

    #[test]
    fn occlusion_rejects_missing_or_malformed_window_metadata() {
        use core_foundation::{
            base::TCFType, boolean::CFBoolean, dictionary::CFDictionary, number::CFNumber,
            string::CFString,
        };
        let bounds = CFDictionary::from_CFType_pairs(&[
            (
                CFString::new("X").as_CFType(),
                CFNumber::from(0).as_CFType(),
            ),
            (
                CFString::new("Y").as_CFType(),
                CFNumber::from(0).as_CFType(),
            ),
            (
                CFString::new("Width").as_CFType(),
                CFNumber::from(100).as_CFType(),
            ),
            (
                CFString::new("Height").as_CFType(),
                CFNumber::from(100).as_CFType(),
            ),
        ]);
        let entries = vec![
            (
                CFString::new("kCGWindowNumber").as_CFType(),
                CFNumber::from(10).as_CFType(),
            ),
            (
                CFString::new("kCGWindowOwnerPID").as_CFType(),
                CFNumber::from(42).as_CFType(),
            ),
            (
                CFString::new("kCGWindowAlpha").as_CFType(),
                CFNumber::from(1.0).as_CFType(),
            ),
            (
                CFString::new("kCGWindowIsOnscreen").as_CFType(),
                CFBoolean::true_value().as_CFType(),
            ),
            (
                CFString::new("kCGWindowBounds").as_CFType(),
                bounds.as_CFType(),
            ),
        ];
        let valid = CFDictionary::from_CFType_pairs(&entries);
        assert!(occlusion_fields_readable(valid.as_CFTypeRef()));
        for omitted in 0..entries.len() {
            let partial: Vec<_> = entries
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != omitted)
                .map(|(_, entry)| entry.clone())
                .collect();
            let partial = CFDictionary::from_CFType_pairs(&partial);
            assert!(
                !occlusion_fields_readable(partial.as_CFTypeRef()),
                "missing field {omitted}"
            );
        }
    }

    #[test]
    fn invisible_or_degenerate_surfaces_do_not_cover_the_point() {
        let transparent = WindowDescription {
            alpha: 0.0,
            ..surface(11, 42, "", 0, 100., 50.)
        };
        let helper = WindowDescription {
            bounds: WindowBounds {
                x: 150.,
                y: 80.,
                width: 1.,
                height: 1.,
            },
            ..surface(12, 42, "", 0, 0., 0.)
        };
        assert_eq!(
            surface_over_in(vec![transparent, helper, chrome_main()], 42, 10, 150., 80.),
            None
        );
    }

    fn sized(window_id: u32, pid: i32, x: f64, y: f64, side: (f64, f64)) -> WindowDescription {
        WindowDescription {
            bounds: WindowBounds {
                x,
                y,
                width: side.0,
                height: side.1,
            },
            ..surface(window_id, pid, "Window", 0, 0., 0.)
        }
    }

    /// The roster measured in issue #3909: TextEdit's real window, the 66x20
    /// indicator in front of it, and the theme-widget service's 14x14 control
    /// on the indicator. Only the indicator is classified.
    #[test]
    fn the_window_hosting_a_theme_widget_is_the_sharing_indicator() {
        const TEXTEDIT: i32 = 758;
        const SERVICE: i32 = 900;
        let windows = [
            sized(20, SERVICE, 103., 203., (14., 14.)),
            sized(10871, TEXTEDIT, 100., 200., (66., 20.)),
            sized(10870, TEXTEDIT, 0., 0., (800., 600.)),
        ];
        let ids = sharing_indicators_in(&windows, |pid| pid == SERVICE);
        assert_eq!(ids, std::collections::HashSet::from([10871]));

        // Without the service no window is an indicator, and a widget no
        // window contains marks none.
        assert!(sharing_indicators_in(&windows, |_| false).is_empty());
        let stray = [
            sized(20, SERVICE, 2000., 2000., (14., 14.)),
            windows[2].clone(),
        ];
        assert!(sharing_indicators_in(&stray, |pid| pid == SERVICE).is_empty());
    }

    /// The service also hosts controls inside ordinary app windows (four on
    /// the roster measured in #3910). A full-size host, or one off layer 0,
    /// is not an indicator.
    /// #3910 measured the indicator while macOS retained it off screen; it
    /// is classified the same way, whatever order the windows come in.
    #[test]
    fn an_off_screen_indicator_is_still_the_sharing_indicator() {
        const TEXTEDIT: i32 = 758;
        const SERVICE: i32 = 900;
        let off = |window: WindowDescription| WindowDescription {
            is_on_screen: false,
            ..window
        };
        let windows = [
            off(sized(10870, TEXTEDIT, 0., 0., (800., 600.))),
            off(sized(10871, TEXTEDIT, 100., 200., (66., 20.))),
            off(sized(20, SERVICE, 103., 203., (14., 14.))),
        ];
        let ids = sharing_indicators_in(&windows, |pid| pid == SERVICE);
        assert_eq!(ids, std::collections::HashSet::from([10871]));
    }

    #[test]
    fn a_full_size_or_accessory_host_is_not_a_sharing_indicator() {
        const APP: i32 = 758;
        const SERVICE: i32 = 900;
        let full_size = [
            sized(20, SERVICE, 103., 203., (14., 14.)),
            sized(10870, APP, 0., 0., (800., 600.)),
        ];
        assert!(sharing_indicators_in(&full_size, |pid| pid == SERVICE).is_empty());
        let accessory = [
            sized(20, SERVICE, 103., 203., (14., 14.)),
            WindowDescription {
                layer: 3,
                ..sized(10871, APP, 100., 200., (66., 20.))
            },
        ];
        assert!(sharing_indicators_in(&accessory, |pid| pid == SERVICE).is_empty());
    }

    #[test]
    fn z_index_follows_on_screen_order_when_all_windows_order_disagrees() {
        let mut windows = [30, 20, 40, 10].map(|id| window(id, 800, "TextEdit"));
        apply_live_z_order(&mut windows, &[10, 20]);
        let z: Vec<_> = windows.iter().map(|w| (w.window_id, w.z_index)).collect();
        assert_eq!(z, [(30, None), (20, Some(0)), (40, None), (10, Some(1))]);
    }

    #[test]
    fn normalizing_keeps_null_and_renumbers_the_rest_contiguously() {
        let mut windows = [1, 2, 3, 4].map(|id| window(id, 800, "TextEdit"));
        for (window, z) in windows.iter_mut().zip([Some(5), None, Some(2), Some(9)]) {
            window.z_index = z;
        }
        normalize_z_indices(&mut windows);
        assert_eq!(
            windows.map(|w| w.z_index),
            [Some(1), None, Some(0), Some(2)]
        );
    }

    #[test]
    fn app_with_no_on_screen_windows_has_no_z_index() {
        let mut windows = [5, 6].map(|id| window(id, 900, "TextEdit"));
        apply_live_z_order(&mut windows, &[1, 2]);
        assert!(windows.iter().all(|w| w.z_index.is_none()));
    }

    #[test]
    fn on_screen_enumeration_keeps_its_own_order() {
        let mut windows = [7, 3, 5].map(|id| window(id, 800, "TextEdit"));
        apply_live_z_order(&mut windows, &[7, 3, 5]);
        assert_eq!(windows.map(|w| w.z_index), [Some(2), Some(1), Some(0)]);
    }

    #[test]
    fn layer0_windows_win_over_accessory_windows() {
        let accessory = WindowInfo {
            layer: 3,
            ..window(41, 800, "TextEdit")
        };
        let mut windows = vec![accessory, window(42, 800, "TextEdit")];
        prefer_layer0(&mut windows);
        assert_eq!(
            windows.iter().map(|w| w.window_id).collect::<Vec<_>>(),
            [42]
        );
    }

    #[test]
    fn accessory_only_app_keeps_its_accessory_windows() {
        let mut windows = vec![WindowInfo {
            layer: 3,
            ..window(194, 800, "OnboardingApp")
        }];
        prefer_layer0(&mut windows);
        assert_eq!(
            windows.iter().map(|w| w.window_id).collect::<Vec<_>>(),
            [194]
        );
    }

    #[test]
    fn menu_close_polling_keeps_an_unreadable_window_list_unknown() {
        let timeout = std::time::Duration::from_millis(100);
        assert_eq!(poll_until_no_menu(|| Some(0), timeout), Some(true));
        assert_eq!(poll_until_no_menu(|| None, timeout), None);
        assert_eq!(poll_until_no_menu(|| Some(1), timeout), Some(false));
        let mut reads = [Some(1), Some(0)].into_iter();
        assert_eq!(
            poll_until_no_menu(|| reads.next().flatten(), timeout),
            Some(true)
        );
    }

    fn helper(window_id: u32, pid: i32) -> WindowInfo {
        WindowInfo {
            title: String::new(),
            is_on_screen: false,
            space_ids: None,
            ..window(window_id, pid, "TextEdit")
        }
    }

    #[test]
    fn ax_less_helper_windows_are_dropped() {
        // #4525: TextEdit's off-screen, untitled, Space-less AppKit helpers.
        let mut visible = window(58, 3018, "TextEdit");
        visible.title = "Untitled".into();
        let mut windows = vec![visible, helper(57, 3018), helper(55, 3018)];
        let mut asked = Vec::new();
        retain_ax_reachable_with(&mut windows, |pid| {
            asked.push(pid);
            Some([58].into_iter().collect())
        });
        assert_eq!(
            windows.iter().map(|w| w.window_id).collect::<Vec<_>>(),
            [58]
        );
        assert_eq!(asked, [3018], "AXWindows is read once per pid");
    }

    #[test]
    fn helper_shaped_windows_listed_in_ax_or_unreadable_are_kept() {
        let mut windows = vec![helper(57, 1), helper(70, 2)];
        retain_ax_reachable_with(&mut windows, |pid| match pid {
            1 => Some([57].into_iter().collect()),
            _ => None,
        });
        assert_eq!(windows.len(), 2);
    }

    #[test]
    fn off_space_titled_and_on_screen_windows_never_query_ax() {
        let mut off_space = helper(1, 9);
        off_space.space_ids = Some(vec![4]);
        let mut titled = helper(2, 9);
        titled.title = "Notes".into();
        let on_screen = WindowInfo {
            is_on_screen: true,
            ..helper(3, 9)
        };
        let mut windows = vec![off_space, titled, on_screen];
        retain_ax_reachable_with(&mut windows, |_| panic!("AX must not be read"));
        assert_eq!(windows.len(), 3);
    }

    #[test]
    fn owner_resolves_same_pid() {
        let windows = vec![window(42, 800, "TextEdit")];
        assert_eq!(
            resolve_window_owner_in(&windows, 800, 42),
            WindowOwner::SamePid
        );
    }

    /// Issue #2237: TextEdit's Open panel is a layer-0 CGWindow owned by
    /// `com.apple.appkit.xpc.openAndSavePanelService`, not by TextEdit. The
    /// caller must be told the real owner pid, not handed TextEdit's menu bar.
    #[test]
    fn owner_detects_out_of_process_panel_host() {
        let windows = vec![
            window(41, 800, "TextEdit"),
            window(42, 900, "Open and Save Panel Service"),
        ];
        let owner = resolve_window_owner_in(&windows, 800, 42);
        assert_eq!(
            owner,
            WindowOwner::ForeignPid {
                owner_pid: 900,
                owner_app_name: "Open and Save Panel Service".into(),
            }
        );
        assert!(is_open_or_save_panel_owner(&owner));
        assert!(!is_open_or_save_panel_owner(&WindowOwner::SamePid));
        assert!(is_open_or_save_panel_app_name("Open and Save Panel Service"));
        assert!(is_open_or_save_panel_app_name(
            crate::save_panel::SAVE_PANEL_SERVICE_BUNDLE
        ));
        assert!(!is_open_or_save_panel_app_name("TextEdit"));
    }

    #[test]
    fn owner_is_unknown_for_fabricated_id() {
        let windows = vec![window(42, 800, "TextEdit")];
        assert_eq!(
            resolve_window_owner_in(&windows, 800, 0xFFFF_FFF0),
            WindowOwner::Unknown
        );
    }

    #[test]
    fn owner_is_unknown_for_zero_id() {
        // kCGNullWindowID is never a real window number.
        let windows = vec![window(42, 800, "TextEdit")];
        assert_eq!(
            resolve_window_owner_in(&windows, 800, 0),
            WindowOwner::Unknown
        );
    }

    #[test]
    fn owner_is_unknown_after_the_window_closes() {
        // Stale id: it was enumerated once, then the panel was dismissed.
        let before = vec![window(42, 900, "Open and Save Panel Service")];
        assert_eq!(
            resolve_window_owner_in(&before, 900, 42),
            WindowOwner::SamePid
        );
        assert_eq!(resolve_window_owner_in(&[], 900, 42), WindowOwner::Unknown);
    }

    #[test]
    fn active_drag_window_detection_matches_dragging_level_only() {
        let normal = WindowInfo {
            window_id: 10,
            pid: 100,
            app_name: "Finder".into(),
            title: "Desktop".into(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
            },
            layer: 0,
            z_index: Some(1),
            is_on_screen: true,
            space_ids: None,
            current_space_id: Some(1),
            on_current_space: Some(true),
        };
        assert!(!has_active_drag_window(std::slice::from_ref(&normal)));

        let drag_win = WindowInfo {
            window_id: 11,
            layer: DRAGGING_WINDOW_LEVEL,
            bounds: WindowBounds {
                x: 100.0,
                y: 100.0,
                width: 64.0,
                height: 64.0,
            },
            ..normal.clone()
        };
        assert!(has_active_drag_window(&[normal.clone(), drag_win.clone()]));

        let hidden_drag = WindowInfo {
            is_on_screen: false,
            ..drag_win
        };
        assert!(!has_active_drag_window(&[normal, hidden_drag]));
    }

    #[test]
    fn window_occlusion_analysis_distinguishes_partial_and_fullscreen_occluders() {
        let display = WindowBounds {
            x: 0.0,
            y: 0.0,
            width: 1440.0,
            height: 900.0,
        };
        let target = WindowInfo {
            window_id: 1,
            pid: 100,
            app_name: "Browser".into(),
            title: "Page".into(),
            bounds: WindowBounds {
                x: 100.0,
                y: 100.0,
                width: 900.0,
                height: 700.0,
            },
            layer: 0,
            z_index: Some(1),
            is_on_screen: true,
            space_ids: None,
            current_space_id: Some(1),
            on_current_space: Some(true),
        };
        let own_overlay = WindowInfo {
            window_id: 2,
            pid: 999,
            z_index: Some(99),
            bounds: display.clone(),
            ..target.clone()
        };
        // Own overlay does not occlude.
        let clear = analyze_window_occlusion(
            &[target.clone(), own_overlay.clone()],
            1,
            std::slice::from_ref(&display),
            999,
        );
        assert!(!clear.occluded);
        assert!(!clear.occluder_fills_screen);

        // Partial occluder.
        let partial_occ = WindowInfo {
            window_id: 3,
            pid: 200,
            z_index: Some(5),
            bounds: WindowBounds {
                x: 200.0,
                y: 200.0,
                width: 400.0,
                height: 400.0,
            },
            ..target.clone()
        };
        let partial = analyze_window_occlusion(
            &[target.clone(), partial_occ],
            1,
            std::slice::from_ref(&display),
            999,
        );
        assert!(partial.occluded);
        assert!(!partial.occluder_fills_screen);
        assert_eq!(partial.occluder_window_id, Some(3));
        assert_eq!(partial.occluder_pid, Some(200));

        // Fullscreen occluder.
        let fullscreen_occ = WindowInfo {
            window_id: 4,
            pid: 300,
            z_index: Some(10),
            bounds: display.clone(),
            ..target.clone()
        };
        let full = analyze_window_occlusion(
            &[target, fullscreen_occ],
            1,
            std::slice::from_ref(&display),
            999,
        );
        assert!(full.occluded);
        assert!(full.occluder_fills_screen);
        assert_eq!(full.occluder_window_id, Some(4));
    }

    /// Per-call cost of the WindowServer reads the tools make around an
    /// input (goat.15 added one of them to every window walk). Reads the live
    /// WindowServer only; operates no app. Run with:
    /// cargo test -p platform-macos --release --lib bench_window_enumeration -- --ignored --nocapture
    #[test]
    #[ignore = "timing benchmark over the live WindowServer"]
    fn bench_window_enumeration_cost() {
        fn median_ms(mut f: impl FnMut()) -> (f64, f64) {
            for _ in 0..5 {
                f();
            }
            let mut samples: Vec<f64> = (0..40)
                .map(|_| {
                    let start = std::time::Instant::now();
                    f();
                    start.elapsed().as_secs_f64() * 1000.0
                })
                .collect();
            samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
            (samples[samples.len() / 2], samples[samples.len() * 9 / 10])
        }
        let pid = std::process::id() as i32;
        let total = all_windows_without_spaces().len();
        let raw = median_ms(|| {
            let raw = unsafe {
                CGWindowListCopyWindowInfo(
                    kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
                    kCGNullWindowID,
                )
            };
            assert!(!raw.is_null());
            unsafe { core_foundation::base::CFRelease(raw as _) };
        });
        let any_layer = median_ms(|| {
            let _ = pid_on_screen_windows_any_layer_enumeration(pid);
        });
        let visible = median_ms(|| {
            let _ = visible_windows_without_spaces();
        });
        let visible_spaces = median_ms(|| {
            let _ = visible_windows_with_space_snapshot();
        });
        let all_spaces = median_ms(|| {
            let _ = all_windows_with_space_snapshot();
        });
        println!("layer-0 windows listed: {total}");
        println!(
            "CGWindowListCopyWindowInfo alone (on-screen): median {:.2} ms, p90 {:.2} ms",
            raw.0, raw.1
        );
        println!("pid_on_screen_windows_any_layer_enumeration (goat.15 per-walk read): median {:.2} ms, p90 {:.2} ms", any_layer.0, any_layer.1);
        println!(
            "visible_windows_without_spaces: median {:.2} ms, p90 {:.2} ms",
            visible.0, visible.1
        );
        println!("visible_windows_with_space_snapshot (app_window_order before): median {:.2} ms, p90 {:.2} ms", visible_spaces.0, visible_spaces.1);
        println!(
            "all_windows_with_space_snapshot (list_windows, no pid): median {:.2} ms, p90 {:.2} ms",
            all_spaces.0, all_spaces.1
        );
    }
}
