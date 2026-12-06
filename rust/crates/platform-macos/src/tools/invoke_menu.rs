// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::goat::action_latency as latency;

use async_trait::async_trait;
use core_foundation::base::{CFRelease, CFTypeRef};
use cua_driver_contract::InvokeMenuInput;
use cua_driver_core::{
    action_record::{
        ActionEffect, ActionEvidence, ActionExecutionRecord, ActionTransport, ActualDelivery,
        EvidenceKind, RequestedDelivery,
    },
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::Value;
use std::time::Duration;

use crate::ax::bindings::{
    ax_get_window_id, copy_action_names, copy_ax_windows, copy_ax_windows_including,
    copy_bool_attr, copy_children, copy_element_attr, copy_string_attr, kAXErrorSuccess,
    perform_action, set_bool_attr_true, AXError, AXUIElementCreateApplication, AXUIElementRef,
    AXUIElementSetMessagingTimeout,
};

pub struct InvokeMenuTool;

const AX_MESSAGING_TIMEOUT_SECONDS: f32 = 2.0;
const MAIN_QUEUE_TIMEOUT: Duration = Duration::from_secs(5);

unsafe fn set_messaging_timeout(element: AXUIElementRef) {
    let _ = AXUIElementSetMessagingTimeout(element, AX_MESSAGING_TIMEOUT_SECONDS);
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| {
        let contract =
            cua_driver_contract::tool_contract("invoke_menu").expect("invoke_menu contract");
        ToolDef {
            name: contract.name,
            description: contract.description,
            input_schema: contract.input_schema,
            read_only: contract.annotations.read_only,
            destructive: contract.annotations.destructive,
            idempotent: contract.annotations.idempotent,
            open_world: contract.annotations.open_world,
        }
    })
}

fn normalized_path(path: Vec<String>) -> Result<Vec<String>, String> {
    if path.is_empty() || path.len() > 16 {
        return Err("invoke_menu: path must contain between 1 and 16 segments".into());
    }
    path.into_iter()
        .enumerate()
        .map(|(index, segment)| {
            let segment = segment.trim();
            if segment.is_empty() {
                Err(format!("invoke_menu: path segment {index} is empty"))
            } else {
                Ok(segment.to_owned())
            }
        })
        .collect()
}

/// Return the semantic menu children of an AX node. AppKit inserts an
/// untitled `AXMenu` container between a menu-bar/submenu item and its items;
/// callers express paths in visible labels, so that container is transparent.
unsafe fn semantic_children(parent: AXUIElementRef) -> Vec<AXUIElementRef> {
    let mut out = Vec::new();
    for child in copy_children(parent) {
        if copy_string_attr(child, "AXRole").as_deref() == Some("AXMenu") {
            out.extend(copy_children(child));
            CFRelease(child as CFTypeRef);
        } else {
            out.push(child);
        }
    }
    out
}

/// A menu title as paths compare it: trimmed, with three periods read as
/// the ellipsis character macOS menu titles use ("Save As..." finds
/// "Save As…").
fn menu_title_key(title: &str) -> String {
    title.trim().replace("...", "\u{2026}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TitleMatch {
    One(usize),
    Ambiguous,
    None,
}

/// Find a path segment among the titles of one menu level: an exact title
/// first, then a title that differs only in letter case. Anything looser
/// (word overlap, prefixes) is left to the caller, who sees the titles in
/// the error, because a wrong guess would run a different command.
fn pick_title(titles: &[String], segment: &str) -> TitleMatch {
    let wanted = menu_title_key(segment);
    let pick = |same: &dyn Fn(&str) -> bool| {
        let mut hits = titles
            .iter()
            .enumerate()
            .filter(|(_, title)| same(&menu_title_key(title)))
            .map(|(index, _)| index);
        match (hits.next(), hits.next()) {
            (Some(index), None) => TitleMatch::One(index),
            (Some(_), Some(_)) => TitleMatch::Ambiguous,
            _ => TitleMatch::None,
        }
    };
    match pick(&|title| title == wanted) {
        TitleMatch::None => {
            let wanted = wanted.to_lowercase();
            pick(&|title| title.to_lowercase() == wanted)
        }
        found => found,
    }
}

/// Most items a missed segment lists, so a long menu cannot flood the reply.
const MAX_LISTED_TITLES: usize = 40;

/// A missed segment names what was asked for, where, and the items that are
/// there, so the next call can use the real title instead of a full tree
/// read (LibreOffice calls it "To Next Sheet", not "Next Sheet").
fn missing_segment_error(depth: usize, prefix: &[String], titles: &[String]) -> String {
    let wanted = &prefix[depth];
    let location = if depth == 0 {
        "in the menu bar".to_owned()
    } else {
        format!("under \"{}\"", prefix[..depth].join(" > "))
    };
    let mut items: Vec<&str> = titles
        .iter()
        .map(|title| title.trim())
        .filter(|title| !title.is_empty())
        .collect();
    items.dedup();
    if items.is_empty() {
        return format!(
            "invoke_menu: path segment {depth} \"{wanted}\" was not found {location}, which lists no titled items (the app may fill this menu only while it is open)"
        );
    }
    let more = items.len().saturating_sub(MAX_LISTED_TITLES);
    let listed = items
        .iter()
        .take(MAX_LISTED_TITLES)
        .map(|title| format!("\"{title}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let more = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    format!(
        "invoke_menu: path segment {depth} \"{wanted}\" was not found {location}. Items there: {listed}{more}"
    )
}

unsafe fn resolve_exact_prefix(
    menu_bar: AXUIElementRef,
    prefix: &[String],
) -> Result<AXUIElementRef, String> {
    let mut current = menu_bar;
    let mut owns_current = false;

    for (depth, segment) in prefix.iter().enumerate() {
        let children = semantic_children(current);
        if owns_current {
            CFRelease(current as CFTypeRef);
        }

        let titles: Vec<String> = children
            .iter()
            .map(|&child| copy_string_attr(child, "AXTitle").unwrap_or_default())
            .collect();
        let picked = pick_title(&titles, segment);
        let mut chosen = None;
        for (index, child) in children.into_iter().enumerate() {
            if matches!(picked, TitleMatch::One(i) if i == index) {
                chosen = Some(child);
            } else {
                CFRelease(child as CFTypeRef);
            }
        }

        match (picked, chosen) {
            (TitleMatch::One(_), Some(child)) => current = child,
            (TitleMatch::Ambiguous, _) => {
                return Err(format!("invoke_menu: path segment {depth} is ambiguous"));
            }
            _ => return Err(missing_segment_error(depth, prefix, &titles)),
        }
        owns_current = true;
    }

    if owns_current {
        Ok(current)
    } else {
        Err("invoke_menu: path is empty".into())
    }
}

/// Close the menu a failed path opened from the menu bar item `top` with
/// AXCancel on that item's menu (which also ends its submenus), and read the
/// result back from WindowServer's window list. Menu windows in
/// `menus_before` were on screen before this call and do not count.
unsafe fn close_opened_menu(
    app: AXUIElementRef,
    pid: i32,
    top: &str,
    menus_before: &[u32],
) -> Option<bool> {
    // An action that reported an error can still open its menu a moment
    // later; give it the same settle time as a hop before looking.
    std::thread::sleep(Duration::from_millis(80));
    if crate::windows::new_menu_windows(pid, menus_before)? == 0 {
        return Some(true);
    }
    let item = copy_element_attr(app, "AXMenuBar").and_then(|bar| {
        set_messaging_timeout(bar);
        let item = resolve_exact_prefix(bar, std::slice::from_ref(&top.to_owned())).ok();
        CFRelease(bar as CFTypeRef);
        item
    });
    let Some(item) = item else {
        return Some(false);
    };
    set_messaging_timeout(item);
    for child in copy_children(item) {
        set_messaging_timeout(child);
        if copy_string_attr(child, "AXRole").as_deref() == Some("AXMenu") {
            let _ = perform_action(child, "AXCancel");
        }
        CFRelease(child as CFTypeRef);
    }
    CFRelease(item as CFTypeRef);
    crate::windows::wait_for_new_menus_closed(pid, menus_before)
}

/// The refusal for a path that failed after pressing a menu item, saying
/// whether the menu it opened was seen to close.
fn failure_after_press(error: String, top: &str, closed: Option<bool>) -> String {
    match closed {
        Some(true) => format!("{error}. No menu window this call opened is still on screen."),
        Some(false) | None => format!(
            "{error}. The {top} menu this call opened may still be open: press escape on the window before other input."
        ),
    }
}

fn choose_action(actions: &[String], final_segment: bool) -> Option<&'static str> {
    let supports = |name: &str| actions.iter().any(|action| action == name);
    let order: &[&str] = if final_segment {
        &["AXPress", "AXPick", "AXConfirm"]
    } else {
        &["AXPress", "AXPick", "AXShowMenu", "AXOpen"]
    };
    order.iter().copied().find(|action| supports(action))
}

unsafe fn invoke_path(pid: i32, path: &[String]) -> Result<(), String> {
    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return Err("invoke_menu: target application is unavailable".into());
    }
    set_messaging_timeout(app);

    // Whether this call pressed a menu item (a press that reports an error
    // can still open its menu), so a failure must close what it opened.
    let mut pressed = false;
    // Unreadable now counts every menu window later as this call's, which can
    // only make the closed claim more cautious.
    let menus_before = crate::windows::menu_window_ids(pid).unwrap_or_default();
    let result = (|| {
        for depth in 0..path.len() {
            // Resolve from the live app root for every hop. Opening a menu can
            // replace its AX objects and reorder unrelated snapshot indices.
            let menu_bar = copy_element_attr(app, "AXMenuBar")
                .ok_or_else(|| "invoke_menu: target exposes no AXMenuBar".to_owned())?;
            set_messaging_timeout(menu_bar);
            let target = resolve_exact_prefix(menu_bar, &path[..=depth]);
            CFRelease(menu_bar as CFTypeRef);
            let target = target?;
            set_messaging_timeout(target);

            if copy_bool_attr(target, "AXEnabled") == Some(false) {
                CFRelease(target as CFTypeRef);
                return Err(format!("invoke_menu: path segment {depth} is disabled"));
            }
            let actions = copy_action_names(target);
            let action = choose_action(&actions, depth + 1 == path.len()).ok_or_else(|| {
                format!("invoke_menu: path segment {depth} has no usable native menu action")
            });
            let action = match action {
                Ok(action) => action,
                Err(error) => {
                    CFRelease(target as CFTypeRef);
                    return Err(error);
                }
            };
            pressed = true;
            let error = perform_action(target, action);
            CFRelease(target as CFTypeRef);
            if error != kAXErrorSuccess {
                return Err(format!(
                    "invoke_menu: native action for path segment {depth} failed with AX error {error}"
                ));
            }
            if depth + 1 != path.len() {
                std::thread::sleep(Duration::from_millis(80));
            }
        }
        Ok(())
    })();

    // A failure after a hop opened a menu: close it, so the app is not left
    // tracking a menu (where the next menu command reports success and does
    // nothing).
    let result = result.map_err(|error| {
        if !pressed {
            return error;
        }
        let closed = close_opened_menu(app, pid, &path[0], &menus_before);
        failure_after_press(error, &path[0], closed)
    });

    CFRelease(app as CFTypeRef);
    result
}

fn select_frontmost_pid(
    front_process_matches: Option<bool>,
    workspace_fallback: impl FnOnce() -> Option<i32>,
    pid: i32,
) -> Option<i32> {
    match front_process_matches {
        Some(true) => Some(pid),
        Some(false) => None,
        None => workspace_fallback(),
    }
}

pub(super) fn live_frontmost_pid(pid: i32, window_id: u32) -> Option<i32> {
    select_frontmost_pid(
        crate::input::skylight::front_process_matches(pid, window_id),
        crate::apps::frontmost_pid,
        pid,
    )
}

fn live_frontmost_app() -> Option<i32> {
    crate::windows::visible_windows()
        .into_iter()
        .find(|window| {
            crate::input::skylight::front_process_matches(window.pid, window.window_id)
                == Some(true)
        })
        .map(|window| window.pid)
}

/// Make one exact application window key before resolving focus-sensitive
/// native menu state.
///
/// `SLPSSetFrontProcessWithOptions(..., kCPSNoWindows)` makes the application
/// active without broadly raising its windows. That is the right default for
/// input delivery, but it can leave the requested window non-key. macOS then
/// exposes contextual Window-menu commands (including Move & Resize) as
/// disabled even though the application itself is frontmost. Raise and mark
/// only the requested AX window, then require an exact focused-window readback
/// before menu resolution proceeds.
fn focus_ax_window(pid: i32, window_id: u32) -> Result<(), String> {
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return Err("invoke_menu: target application is unavailable".into());
        }
        set_messaging_timeout(app);

        let mut target = None;
        for window in copy_ax_windows(app) {
            if target.is_none() && ax_get_window_id(window) == Some(window_id) {
                target = Some(window);
            } else {
                CFRelease(window as CFTypeRef);
            }
        }
        CFRelease(app as CFTypeRef);

        let Some(target) = target else {
            return Err("invoke_menu: target accessibility window is unavailable".into());
        };
        set_messaging_timeout(target);

        // SkyLight has requested native key status for this exact window. AX
        // raise/main/focus completes the corresponding visible and semantic
        // state; these writes remain best-effort for applications that expose
        // only a subset of the attributes.
        let _ = perform_action(target, "AXRaise");
        let _ = set_bool_attr_true(target, "AXMain");
        let _ = set_bool_attr_true(target, "AXFocused");
        CFRelease(target as CFTypeRef);
    }
    Ok(())
}

fn focus_ax_window_with_thread_affinity(pid: i32, window_id: u32) -> Result<(), String> {
    // An embedded driver targeting its own window must raise it on AppKit's
    // main queue; see `ax::main_thread`. Only the AX mutation moves there; the
    // blocking worker keeps readiness polling and menu traversal.
    crate::ax::main_thread::run_ax_mutation(pid, MAIN_QUEUE_TIMEOUT, move || {
        focus_ax_window(pid, window_id)
    })
    .unwrap_or_else(|error| {
        Err(format!(
            "invoke_menu: failed waiting for the embedded host window on the AppKit main queue: {error}"
        ))
    })
}

fn focus_exact_window(pid: i32, window_id: u32) -> Result<(), String> {
    let native_key_requested = crate::input::skylight::make_exact_window_key(pid, window_id);
    if !native_key_requested
        && live_frontmost_pid(pid, window_id) != Some(pid)
        && !crate::apps::activate_pid(pid)
    {
        return Err("invoke_menu: target application could not be activated".into());
    }
    if !native_key_requested {
        std::thread::sleep(Duration::from_millis(120));
    }

    focus_ax_window_with_thread_affinity(pid, window_id)?;

    // AXFocusedWindow can lead AppKit's native `isKeyWindow` state while the
    // WindowServer activation is still settling. Menu validation observes the
    // latter. Require the exact app/window pair to remain stable briefly so a
    // loaded desktop cannot expose a transiently disabled contextual item.
    let deadline = std::time::Instant::now() + Duration::from_millis(800);
    let mut stable_since = None;
    loop {
        let now = std::time::Instant::now();
        if exact_window_is_ready(
            live_frontmost_pid(pid, window_id),
            pid,
            crate::ax::bindings::focused_window_id_of_pid(pid),
            window_id,
        ) {
            let since = stable_since.get_or_insert(now);
            if now.duration_since(*since) >= Duration::from_millis(120) {
                return Ok(());
            }
        } else {
            stable_since = None;
        }
        if now >= deadline {
            return Err(format!(
                "invoke_menu: target window {window_id} did not become stably key and frontmost"
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// How `invoke_menu` reaches the menu of its target window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuRoute {
    /// Make the window key, raise it, and open each menu level.
    Foreground,
    /// Resolve the path without opening a menu or raising the window.
    Background,
}

/// The foreground route raises the target window, which for a window on
/// another Space switches the user's Space (issue #4635). That window takes
/// the background route even when its app is frontmost.
fn menu_route(app_in_front: bool, window_on_current_space: Option<bool>) -> MenuRoute {
    if app_in_front && window_on_current_space != Some(false) {
        MenuRoute::Foreground
    } else {
        MenuRoute::Background
    }
}

fn exact_window_is_ready(
    frontmost_pid: Option<i32>,
    target_pid: i32,
    focused_window_id: Option<u32>,
    target_window_id: u32,
) -> bool {
    frontmost_pid == Some(target_pid) && focused_window_id == Some(target_window_id)
}

/// Whether invoke_menu puts the previously key window back after the call.
/// Another application's window always comes back. Within the target app the
/// requested window stays key once the command was dispatched: AppKit runs
/// some menu actions after the press returns, against the key window then
/// (TextEdit's File > Save), so re-keying a sibling would retarget them.
fn restores_prior_window(
    prior_pid: i32,
    prior_window_id: Option<u32>,
    target_pid: i32,
    target_window_id: u32,
    dispatched: bool,
) -> bool {
    prior_pid != target_pid || (!dispatched && prior_window_id != Some(target_window_id))
}

/// The item could not be invoked with its app in the background. Activating
/// the app would take the user's front window, so refuse and name the route.
/// `inputs_posted`: the route's key hold or menu validation posted focus
/// records or keys before the refusal, so "nothing was sent" would be false.
fn background_unavailable(reason: String, inputs_posted: bool) -> ToolResult {
    let lead = if inputs_posted {
        "No menu action was sent (the focus or validation input this route posted is listed \
         below)"
    } else {
        "Nothing was sent"
    };
    let message = format!(
        "{reason}. {lead}: macOS disables this menu item while the app is behind the \
         user's window, and invoke_menu does not activate a background app. Use the window's \
         own control instead when it has one, by its element_token from get_window_state (the \
         window's close button for Close Window, the toolbar's view buttons for a view change). \
         A background hotkey does not help: the disabled item ignores its shortcut too. If the \
         user allows taking the screen, call bring_to_front for this window first, then \
         invoke_menu, or send the app's keyboard shortcut with hotkey and \
         delivery_mode:\"foreground\"."
    );
    structured_refusal("background_unavailable", message)
}

fn structured_refusal(code: &str, message: String) -> ToolResult {
    ToolResult::error(message.clone()).with_structured(serde_json::json!({
        "status": "refused",
        "code": code,
        "effect": "refused",
        "dispatched": false,
        "refusal": { "code": code, "message": message }
    }))
}

/// Why a background menu item could not be pressed.
#[derive(Debug)]
enum BackgroundPressError {
    /// macOS keeps the item disabled while the app is in the background.
    Disabled {
        message: String,
        is_save: bool,
    },
    /// Background menu validation was attempted, but the item still could
    /// not be confirmed enabled. This never enters the legacy Save fallback.
    ValidationFailed {
        message: String,
        dispatch: Dispatch,
    },
    Other(String),
    /// The final item's action was sent and AX reported an error. An AX
    /// error or timeout does not prove the app did not run the command, so
    /// this is never reported as nothing sent.
    SentWithError(String),
    UnboundWindow {
        requested: u32,
        focused: Option<u32>,
        main: Option<u32>,
    },
    /// The window could not be held as the app's key window (Direct).
    KeyNotHeld(String),
    /// The item's enablement could not be read; it was not dispatched.
    EnablementUnknown(String),
}

/// What the background route knows about the pressed item.
#[derive(Debug, Clone, Copy)]
struct PressedItem {
    is_save: bool,
    /// The item was pressed from its opened menu, not resolved without one.
    opened_menus: bool,
}

/// Whether a menu item's key equivalent is plain Command-S, the Save
/// shortcut in every language.
unsafe fn item_is_save(item: AXUIElementRef) -> bool {
    copy_string_attr(item, "AXMenuItemCmdChar").is_some_and(|ch| ch.eq_ignore_ascii_case("s"))
        && crate::ax::bindings::copy_number_attr(item, "AXMenuItemCmdModifiers").unwrap_or(0.0)
            == 0.0
}

/// The item-404 AppKit validation trigger: how long a validated item gets to
/// read enabled, and how often it is re-read.
const MENU_VALIDATION_WAIT: Duration = Duration::from_millis(40);
const MENU_VALIDATION_POLL: Duration = Duration::from_millis(10);

/// Validate an initially disabled item once, then require an actual enabled
/// readback before dispatch. `None` is not enabled. The budget counts sleep
/// durations only; a blocking AX read cannot turn it into a wall-clock SLA.
fn validate_menu_enablement(
    initial: Option<bool>,
    prime: impl FnOnce() -> bool,
    mut enabled: impl FnMut() -> Option<bool>,
    mut sleep: impl FnMut(Duration),
) -> Result<(), Dispatch> {
    if initial != Some(false) {
        return Ok(());
    }
    if !prime() {
        // The public bool cannot identify a partial priming failure, so the
        // result must leave validation delivery unknown rather than claim
        // that no events were sent.
        return Err(Dispatch::Possible);
    }
    let mut waited = Duration::ZERO;
    let mut current = enabled();
    while current != Some(true) && waited < MENU_VALIDATION_WAIT {
        sleep(MENU_VALIDATION_POLL);
        waited += MENU_VALIDATION_POLL;
        current = enabled();
    }
    if current == Some(true) {
        Ok(())
    } else {
        Err(Dispatch::Sent)
    }
}

/// Map a fresh disabled read after validation without losing whether the new
/// priming path ran. Keeping this decision in one helper lets tests drive the
/// false → true → false race and prove an initially disabled Save cannot
/// enter the legacy Apple Event fallback.
fn disabled_menu_error(
    initial: Option<bool>,
    current: Option<bool>,
    message: String,
    is_save: bool,
) -> Option<BackgroundPressError> {
    if current != Some(false) {
        return None;
    }
    if initial == Some(false) {
        Some(BackgroundPressError::ValidationFailed {
            message,
            dispatch: Dispatch::Sent,
        })
    } else {
        Some(BackgroundPressError::Disabled { message, is_save })
    }
}

/// Classify the final item's AX action. Every error after the action was
/// sent is SentWithError (the command may still run), never Other, which
/// callers report as a nothing-sent refusal.
fn dispatch_final_item(
    perform: impl FnOnce() -> AXError,
    is_save: bool,
) -> Result<PressedItem, BackgroundPressError> {
    let error = perform();
    if error == kAXErrorSuccess {
        Ok(PressedItem {
            is_save,
            opened_menus: false,
        })
    } else {
        Err(BackgroundPressError::SentWithError(format!(
            "the native action for the final menu item returned AX error {error}"
        )))
    }
}

/// Whether `(focused, main)` proves `requested` is a valid background menu
/// context without risking sibling-window misdelivery.
///
/// `WindowKeyScope` updates `AXFocusedWindow` (key window) without mutating
/// `AXMainWindow`, and inactive, newly-launched, single-window, or off-Space
/// windows routinely expose `AXMainWindow == None` (or a sibling main window
/// while `requested` is explicitly held as `AXFocusedWindow`), or both `None`
/// when `requested` is the app's sole window.
pub(super) fn menu_window_context_ok(
    requested: u32,
    focused: Option<u32>,
    main: Option<u32>,
    single_window: bool,
) -> bool {
    match (focused, main) {
        (Some(f), _) if f == requested => true,
        (None, Some(m)) if m == requested => true,
        (None, None) if single_window => true,
        _ => false,
    }
}

/// True when `requested` is the sole standard (layer-0, non-degenerate) window
/// belonging to `pid` across all Spaces.
pub(super) fn is_single_app_window(pid: i32, requested: u32) -> bool {
    let mut ids: Vec<u32> = crate::windows::all_windows()
        .into_iter()
        .filter(|w| w.pid == pid && w.layer == 0 && w.bounds.width > 1.0 && w.bounds.height > 1.0)
        .map(|w| w.window_id)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids.as_slice() == [requested]
}

/// AppKit resolves document menus against its key/main window, not the ID
/// supplied by a caller. Unknown or sibling context must fail before lookup,
/// while a confirmed key window (via `WindowKeyScope`), confirmed main window
/// with no competing key window, or sole app window is accepted.
#[cfg(test)]
fn require_menu_window(
    requested: u32,
    focused: Option<u32>,
    main: Option<u32>,
) -> Result<(), BackgroundPressError> {
    require_menu_window_with_scope(requested, focused, main, false)
}

fn require_menu_window_with_scope(
    requested: u32,
    focused: Option<u32>,
    main: Option<u32>,
    single_window: bool,
) -> Result<(), BackgroundPressError> {
    if menu_window_context_ok(requested, focused, main, single_window) {
        Ok(())
    } else {
        Err(BackgroundPressError::UnboundWindow {
            requested,
            focused,
            main,
        })
    }
}

unsafe fn require_live_menu_window(
    app: AXUIElementRef,
    pid: i32,
    requested: u32,
) -> Result<(), BackgroundPressError> {
    let read = |name| {
        let window = copy_element_attr(app, name)?;
        let id = ax_get_window_id(window);
        CFRelease(window as CFTypeRef);
        id
    };
    let focused = read("AXFocusedWindow");
    if focused == Some(requested) {
        return Ok(());
    }
    let main = read("AXMainWindow");
    let single_window = focused.is_none() && main.is_none() && is_single_app_window(pid, requested);
    require_menu_window_with_scope(requested, focused, main, single_window)
}

/// Who holds the requested window as its app's key window while a
/// background menu route runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KeyOwner {
    /// invoke_menu itself: the route holds the window as key (no
    /// activation, no raise) from before the menu is read until after its
    /// command, then hands key back.
    Direct,
    /// hotkey / press_key already hold their own key state; the route never
    /// moves key focus and refuses when the window is not the menu context.
    Caller,
}

/// The live reads and the key hold of the background menu route. Tests
/// drive the decisions below with fakes; nothing here can activate the app,
/// raise a window or change which app is in front.
trait MenuKeyOps {
    type Scope;
    /// The app's focused and main windows are the requested window.
    fn bound(&mut self) -> Result<(), BackgroundPressError>;
    /// Hold the requested window as the app's key window inside the app
    /// only, whichever app is in front.
    fn hold_key(&mut self) -> Result<Self::Scope, crate::input::skylight::ScopeEntryError>;
}

/// Why the route could not hold the requested window as the menu context.
enum HoldFailure<S> {
    /// The key hold could not be entered (what entering did is kept).
    Entry(crate::input::skylight::ScopeEntryError),
    /// The window is not the menu context; a held scope comes back so its
    /// hand-back runs and is reported.
    Unbound(BackgroundPressError, Option<S>),
}

/// Hold the requested window for `owner`: Direct enters exactly one key
/// scope (a window that already is key enters without posting anything);
/// Caller never moves key focus.
fn hold_menu_window<O: MenuKeyOps>(
    owner: KeyOwner,
    ops: &mut O,
) -> Result<Option<O::Scope>, HoldFailure<O::Scope>> {
    let scope = match owner {
        KeyOwner::Direct => Some(ops.hold_key().map_err(HoldFailure::Entry)?),
        KeyOwner::Caller => None,
    };
    match ops.bound() {
        Ok(()) => Ok(scope),
        Err(error) => Err(HoldFailure::Unbound(error, scope)),
    }
}

/// The check immediately before the route's one dispatch (an AX press or
/// the scripted Save): the window is still the menu context.
fn gate_before_dispatch<O: MenuKeyOps>(ops: &mut O) -> Result<(), BackgroundPressError> {
    ops.bound()
}

struct LiveMenuKey {
    pid: i32,
    window_id: u32,
}

impl MenuKeyOps for LiveMenuKey {
    type Scope = crate::input::skylight::WindowKeyScope;

    fn bound(&mut self) -> Result<(), BackgroundPressError> {
        unsafe {
            let app = AXUIElementCreateApplication(self.pid);
            if app.is_null() {
                return Err(BackgroundPressError::Other(
                    "invoke_menu: target application is unavailable".into(),
                ));
            }
            set_messaging_timeout(app);
            let bound = require_live_menu_window(app, self.pid, self.window_id);
            CFRelease(app as CFTypeRef);
            bound
        }
    }

    fn hold_key(&mut self) -> Result<Self::Scope, crate::input::skylight::ScopeEntryError> {
        crate::input::skylight::enter_exact_window_key_inline_detailed(
            self.pid as libc::pid_t,
            self.window_id,
        )
    }
}

/// A Direct route's enablement: an item that does not read enabled gets one
/// guarded validation (its window is held as key), then must read enabled.
/// `Err` carries the last read: `Some(false)` disabled, `None` unreadable.
fn held_window_enablement(
    initial: Option<bool>,
    validate: impl FnOnce(),
    mut enabled: impl FnMut() -> Option<bool>,
    mut sleep: impl FnMut(Duration),
) -> Result<(), Option<bool>> {
    if initial == Some(true) {
        return Ok(());
    }
    validate();
    let mut waited = Duration::ZERO;
    let mut current = enabled();
    while current != Some(true) && waited < MENU_VALIDATION_WAIT {
        sleep(MENU_VALIDATION_POLL);
        waited += MENU_VALIDATION_POLL;
        current = enabled();
    }
    if current == Some(true) {
        Ok(())
    } else {
        Err(current)
    }
}

/// The error for a Direct item that did not read enabled after validation:
/// a refusal that sent nothing when validation posted nothing, otherwise a
/// validation receipt (never the scripted Save fallback, never "nothing sent").
fn held_window_enablement_error(
    last: Option<bool>,
    segment: usize,
    is_save: bool,
) -> BackgroundPressError {
    let message = match last {
        Some(false) => format!(
            "invoke_menu: path segment {segment} reads disabled for this window after menu validation"
        ),
        _ => format!(
            "invoke_menu: path segment {segment}'s enablement could not be read after menu validation"
        ),
    };
    // The requested menu action is known not to have been dispatched, so
    // this is a refusal (background_unavailable). What validation and the
    // key hold posted is added to the receipt by annotate_route, and the
    // refusal then says "no menu action was sent" instead of "nothing". A
    // disabled Save still has the scripted Save, gated like any dispatch.
    if last == Some(false) {
        BackgroundPressError::Disabled { message, is_save }
    } else {
        BackgroundPressError::EnablementUnknown(message)
    }
}

/// `off_space`: WindowServer places the requested window on another Space.
/// Foreground delivery takes the same route for that window (see
/// [`menu_route`]), so the refusal names the Space and `bring_to_front`
/// instead of advising `foreground`.
fn unbound_menu_window(
    pid: i32,
    requested: u32,
    focused: Option<u32>,
    main: Option<u32>,
    off_space: bool,
) -> ToolResult {
    let mut reason = format!(
        "invoke_menu: requested window {requested} is not the confirmed document menu context \
         (focused={focused:?}, main={main:?}); no menu action was dispatched"
    );
    if off_space {
        reason.push_str(&format!(
            ". Window {requested} is on another Space, and making it the menu context would \
             switch the user's Space. If the user allows it, call bring_to_front for this \
             window first, then invoke_menu"
        ));
    }
    let mut result = super::background_refusal_result(
        pid,
        requested,
        &cua_driver_core::background_input::BackgroundRefusal {
            code: super::WINDOW_NOT_KEY,
            reason,
            advice: (!off_space).then_some("foreground"),
        },
    );
    if let Some(structured) = result.structured_content.as_mut() {
        structured["hint"] = serde_json::Value::String(UNBOUND_MENU_HINT.to_owned());
    }
    add_key_window(&mut result, focused.filter(|_| focused == main));
    result
}

const UNBOUND_MENU_HINT: &str = "The app runs its menu commands against its key window, and the \
    requested window could not be made the app's key window from the background, so the command \
    could have gone to another of its windows. Act on the window's own control instead, by its \
    element_token from get_window_state (its close button, a toolbar button). If the user allows \
    taking the screen, call bring_to_front for this window first, then invoke_menu.";

/// Name the app's key window in a `window_not_key` refusal. An app-wide
/// command (View, Window, Help) runs the same from any of the app's windows,
/// so binding the call to this window works in the background; foreground is
/// only needed for a command about the requested window's own document.
fn add_key_window(result: &mut ToolResult, key: Option<u32>) {
    let Some(key) = key else {
        return;
    };
    let Some(data) = result.structured_content.as_mut() else {
        return;
    };
    if data["code"] != super::WINDOW_NOT_KEY || data["window_id"] == key {
        return;
    }
    data["key_window_id"] = serde_json::json!(key);
    result
        .content
        .push(cua_driver_core::protocol::Content::text(format!(
            "The app's key window is {key}. For an app-wide command, retry in the background with \
         window_id {key}; use delivery_mode:\"foreground\" only for a command about the \
         requested window's own document."
        )));
}

/// What one background press did: its result, what menu validation posted,
/// the key hold still to hand back, and a failed hold's side effects.
struct PressRoute {
    result: Result<PressedItem, BackgroundPressError>,
    validation: Option<RouteValidation>,
    scope: Option<crate::input::skylight::WindowKeyScope>,
    entry_error: Option<crate::input::skylight::ScopeEntryError>,
}

/// What a route's menu validation posted.
#[derive(Clone, Copy, Debug)]
enum RouteValidation {
    /// The guarded sequence under a Direct hold, post by post.
    Guarded(crate::input::skylight::ValidationPost),
    /// A Caller's validation: `true` when every post succeeded, `false`
    /// when one failed (it may still have been delivered).
    Legacy(bool),
}

impl RouteValidation {
    fn posted_anything(self) -> bool {
        match self {
            RouteValidation::Guarded(post) => post.called,
            RouteValidation::Legacy(_) => true,
        }
    }

    fn disclosure(self) -> String {
        match self {
            RouteValidation::Guarded(post) => post.disclosure(),
            RouteValidation::Legacy(true) => "Menu validation posted a key-window record and \
                a Cmd+F20 pair to the target window."
                .to_owned(),
            RouteValidation::Legacy(false) => "Menu validation may have posted a key-window \
                record or Cmd+F20 to the target window."
                .to_owned(),
        }
    }

    /// Whether validation keys were sent: `None` when that is not known.
    fn keys_sent(self) -> Option<bool> {
        match self {
            RouteValidation::Guarded(post) => Some(post.key_attempts > 0),
            RouteValidation::Legacy(true) => Some(true),
            RouteValidation::Legacy(false) => None,
        }
    }
}

/// Resolve the whole path from the app's live menu bar without opening any
/// level, then perform the final item's action. Used for a background app:
/// opening a menu-bar menu would take key focus and draw over the user's
/// front app. A Direct route holds the window as key first.
unsafe fn invoke_path_in_background(
    pid: i32,
    window_id: u32,
    path: &[String],
    owner: KeyOwner,
) -> PressRoute {
    let mut ops = LiveMenuKey { pid, window_id };
    let mut route = PressRoute {
        result: Err(BackgroundPressError::Other(String::new())),
        validation: None,
        scope: None,
        entry_error: None,
    };
    match hold_menu_window(owner, &mut ops) {
        Ok(scope) => route.scope = scope,
        Err(HoldFailure::Entry(error)) => {
            route.result = Err(BackgroundPressError::KeyNotHeld(error.reason.clone()));
            route.entry_error = Some(error);
            return route;
        }
        Err(HoldFailure::Unbound(error, scope)) => {
            route.scope = scope;
            route.result = Err(error);
            return route;
        }
    }
    route.result = press_bound_path(pid, window_id, path, owner, &mut ops, &mut route.validation);
    route
}

unsafe fn press_bound_path(
    pid: i32,
    window_id: u32,
    path: &[String],
    owner: KeyOwner,
    ops: &mut LiveMenuKey,
    validation_post: &mut Option<RouteValidation>,
) -> Result<PressedItem, BackgroundPressError> {
    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return Err(BackgroundPressError::Other(
            "invoke_menu: target application is unavailable".into(),
        ));
    }
    set_messaging_timeout(app);
    let menu_bar = copy_element_attr(app, "AXMenuBar");
    CFRelease(app as CFTypeRef);
    let menu_bar = menu_bar.ok_or_else(|| {
        BackgroundPressError::Other("invoke_menu: target exposes no AXMenuBar".to_owned())
    })?;
    set_messaging_timeout(menu_bar);
    let target = resolve_exact_prefix(menu_bar, path);
    CFRelease(menu_bar as CFTypeRef);
    let target = target.map_err(BackgroundPressError::Other)?;
    set_messaging_timeout(target);
    let is_save = item_is_save(target);
    let result = (|| {
        let segment = path.len().saturating_sub(1);
        if owner == KeyOwner::Direct {
            // The window is held as key: validate only under that hold.
            let initial = copy_bool_attr(target, "AXEnabled");
            if let Err(last) = held_window_enablement(
                initial,
                || {
                    *validation_post = Some(RouteValidation::Guarded(
                        crate::input::skylight::prime_menu_validation(
                            pid as libc::pid_t,
                            window_id,
                        ),
                    ));
                },
                || copy_bool_attr(target, "AXEnabled"),
                std::thread::sleep,
            ) {
                return Err(held_window_enablement_error(last, segment, is_save));
            }
            let actions = copy_action_names(target);
            let action = choose_action(&actions, true).ok_or_else(|| {
                BackgroundPressError::Other(
                    "invoke_menu: the final menu item has no usable native menu action".to_owned(),
                )
            })?;
            gate_before_dispatch(ops)?;
            // The last read before the one press: an item that went back to
            // disabled, or cannot be read now, is not pressed.
            let last = copy_bool_attr(target, "AXEnabled");
            if last != Some(true) {
                return Err(held_window_enablement_error(last, segment, is_save));
            }
            return dispatch_final_item(|| perform_action(target, action), is_save);
        }
        // Preserve the initial state through validation so a later race back
        // to disabled cannot enter the legacy Save fallback or produce a
        // nothing-sent receipt after Cmd+F20 was posted.
        let initial_enablement = copy_bool_attr(target, "AXEnabled");
        if let Err(dispatch) = validate_menu_enablement(
            initial_enablement,
            || {
                let posted =
                    crate::input::skylight::prime_background_menu_validation(pid, window_id);
                *validation_post = Some(RouteValidation::Legacy(posted));
                posted
            },
            || copy_bool_attr(target, "AXEnabled"),
            std::thread::sleep,
        ) {
            return Err(BackgroundPressError::ValidationFailed {
                message: format!(
                    "invoke_menu: path segment {} could not be enabled after background menu validation",
                    path.len().saturating_sub(1)
                ),
                dispatch,
            });
        }
        if let Some(error) = disabled_menu_error(
            initial_enablement,
            copy_bool_attr(target, "AXEnabled"),
            format!(
                "invoke_menu: path segment {} is disabled",
                path.len().saturating_sub(1)
            ),
            is_save,
        ) {
            return Err(error);
        }
        let actions = copy_action_names(target);
        let action = choose_action(&actions, true).ok_or_else(|| {
            BackgroundPressError::Other(
                "invoke_menu: the final menu item has no usable native menu action".to_owned(),
            )
        })?;
        // Revalidate after path resolution, immediately before the only
        // dispatch. Never fix a mismatch by silently switching documents.
        gate_before_dispatch(ops)?;
        dispatch_final_item(|| perform_action(target, action), is_save)
    })();
    CFRelease(target as CFTypeRef);
    result
}

/// The file behind a document window (its `AXDocument` URL), if any.
fn document_path_of_window(pid: i32, window_id: u32) -> Option<std::path::PathBuf> {
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        set_messaging_timeout(app);
        let mut url = None;
        // `AXWindows` omits a window on another Space; the probe recovers it.
        for window in copy_ax_windows_including(app, pid, window_id) {
            if url.is_none() && ax_get_window_id(window) == Some(window_id) {
                url = copy_string_attr(window, "AXDocument");
            }
            CFRelease(window as CFTypeRef);
        }
        CFRelease(app as CFTypeRef);
        url.as_deref()
            .and_then(crate::apple_events::file_url_to_path)
    }
}

/// Window-scoped native AX chrome fallback for standard window lifecycle menu
/// commands (`File > Close`, `Window > Minimize`, `Cmd+W`, `Cmd+M`) when macOS
/// disables the menu bar item in a background app or an `NSPanel` cannot hold
/// `AXMainWindow` (KT-BUG-04 / P-D02).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowControlFallback {
    Close,
    Minimize,
}

fn is_plain_cmd_key_equivalent(combo: &str, key: char) -> bool {
    let parts: Vec<String> = combo
        .split('+')
        .map(|part| part.trim().to_ascii_lowercase())
        .filter(|part| !part.is_empty())
        .collect();
    if parts.len() != 2 {
        return false;
    }
    let has_cmd = matches!(parts[0].as_str(), "cmd" | "command" | "super" | "super_l" | "meta");
    has_cmd && parts[1].len() == 1 && parts[1].starts_with(key)
}

fn window_control_fallback_for_menu(
    path: &[String],
    request: &MenuRequest,
) -> Option<WindowControlFallback> {
    if let MenuRequest::KeyEquivalent(combo) = request {
        if is_plain_cmd_key_equivalent(combo, 'w') {
            return Some(WindowControlFallback::Close);
        }
        if is_plain_cmd_key_equivalent(combo, 'm') {
            return Some(WindowControlFallback::Minimize);
        }
    }
    if path.len() != 2 {
        return None;
    }
    let top = path[0].trim().to_ascii_lowercase();
    let item = path[1].trim().to_ascii_lowercase();
    let is_file_or_window = matches!(
        top.as_str(),
        "file" | "window" | "파일" | "윈도우" | "창"
    );
    if is_file_or_window
        && matches!(
            item.as_str(),
            "close" | "close window" | "닫기" | "윈도우 닫기" | "창 닫기"
        )
    {
        return Some(WindowControlFallback::Close);
    }
    let is_window_menu = matches!(top.as_str(), "window" | "윈도우" | "창");
    if is_window_menu
        && matches!(item.as_str(), "minimize" | "minimize window" | "최소화")
    {
        return Some(WindowControlFallback::Minimize);
    }
    None
}

/// Three-way result of a background AX window-control fallback so callers
/// never report `dispatched: false` / `effect: "refused"` after an AX press
/// or `AXMinimized=true` write has already been sent.
#[derive(Debug)]
enum WindowControlFallbackOutcome {
    /// No AX mutation was posted (window/button unavailable, button disabled,
    /// off-Space, or checked key-scope entry refused before posting).
    NotAttempted,
    /// Mutation was posted and confirmed by readback.
    Confirmed(Box<ToolResult>),
    /// An AX mutation was posted, but readback did not confirm completion
    /// within the bounded wait (e.g. an unsaved-changes sheet opened on Close).
    DispatchedUnconfirmed { detail: String },
}

fn should_attempt_window_control_fallback(
    fallback: Option<WindowControlFallback>,
    off_space: bool,
) -> Option<WindowControlFallback> {
    if off_space {
        None
    } else {
        fallback
    }
}

fn resolve_window_control_fallback_outcome(
    outcome: Result<WindowControlFallbackOutcome, String>,
    preface: &str,
    path: &[String],
    refusal_result: impl FnOnce() -> ToolResult,
) -> ToolResult {
    match outcome {
        Ok(WindowControlFallbackOutcome::Confirmed(result)) => *result,
        Ok(WindowControlFallbackOutcome::NotAttempted) => refusal_result(),
        Ok(WindowControlFallbackOutcome::DispatchedUnconfirmed { detail }) => uncertain_dispatch(
            preface,
            path,
            &detail,
            Dispatch::Sent,
            ActionTransport::MacosAxAction,
        ),
        Err(join_error) => uncertain_dispatch(
            preface,
            path,
            &format!("the window-control fallback task ended without a result ({join_error})"),
            Dispatch::Possible,
            ActionTransport::MacosAxAction,
        ),
    }
}

/// Execute a window-scoped Close or Minimize fallback strictly against the
/// exact `AXWindow` matching `window_id` without activating the app.
///
/// Never nests a second `WindowKeyScope` when `outer_scope_held` is already
/// `true`; when acquiring a fresh scope for `Close`, uses
/// `enter_exact_window_key_checked` so `UserTyping` / `OffSpaceWouldFront`
/// abort cleanly as `NotAttempted` before posting `AXPress`.
unsafe fn run_background_window_control_fallback(
    pid: i32,
    window_id: u32,
    kind: WindowControlFallback,
    outer_scope_held: bool,
    preface: &str,
    path: &[String],
) -> WindowControlFallbackOutcome {
    if crate::windows::window_on_current_space_by_id(window_id) == Some(false) {
        return WindowControlFallbackOutcome::NotAttempted;
    }
    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return WindowControlFallbackOutcome::NotAttempted;
    }
    set_messaging_timeout(app);
    let mut target_window: Option<AXUIElementRef> = None;
    for window in copy_ax_windows_including(app, pid, window_id) {
        if target_window.is_none() && ax_get_window_id(window) == Some(window_id) {
            target_window = Some(window);
        } else {
            CFRelease(window as CFTypeRef);
        }
    }
    CFRelease(app as CFTypeRef);
    let Some(window) = target_window else {
        return WindowControlFallbackOutcome::NotAttempted;
    };
    set_messaging_timeout(window);

    let result = match kind {
        WindowControlFallback::Close => {
            let Some(btn) = copy_element_attr(window, "AXCloseButton") else {
                CFRelease(window as CFTypeRef);
                return WindowControlFallbackOutcome::NotAttempted;
            };
            set_messaging_timeout(btn);
            if copy_bool_attr(btn, "AXEnabled") == Some(false) {
                CFRelease(btn as CFTypeRef);
                CFRelease(window as CFTypeRef);
                return WindowControlFallbackOutcome::NotAttempted;
            }
            let local_scope = if outer_scope_held {
                None
            } else {
                match crate::input::skylight::enter_exact_window_key_checked(
                    pid as libc::pid_t,
                    window_id,
                ) {
                    Ok(scope) => Some(scope),
                    Err(_) => {
                        CFRelease(btn as CFTypeRef);
                        CFRelease(window as CFTypeRef);
                        return WindowControlFallbackOutcome::NotAttempted;
                    }
                }
            };
            let ax_err = perform_action(btn, "AXPress");
            let deadline = std::time::Instant::now() + Duration::from_millis(400);
            let mut gone = false;
            while std::time::Instant::now() < deadline {
                if crate::windows::describe_window(window_id).is_none() {
                    gone = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            if let Some(scope) = local_scope {
                let _ = scope.finish();
            }
            CFRelease(btn as CFTypeRef);
            if gone {
                WindowControlFallbackOutcome::Confirmed(Box::new(background_success(
                    format!(
                        "{preface}{} was unavailable in the background, so window {window_id} \
                         was closed directly via its native AXCloseButton without activating \
                         the app. Verified: window {window_id} is closed.",
                        path.join(" > ")
                    ),
                    ActionEffect::Confirmed,
                    ActionTransport::MacosAxAction,
                    "Window disappeared from WindowServer after pressing its exact AXCloseButton",
                )))
            } else {
                WindowControlFallbackOutcome::DispatchedUnconfirmed {
                    detail: format!(
                        "AXPress was sent to AXCloseButton on window {window_id} (AX status \
                         {ax_err}), but the window remained open after 400 ms (for example, an \
                         unsaved-changes sheet may have opened)"
                    ),
                }
            }
        }
        WindowControlFallback::Minimize => {
            let mut posted = false;
            if let Some(btn) = copy_element_attr(window, "AXMinimizeButton") {
                set_messaging_timeout(btn);
                if copy_bool_attr(btn, "AXEnabled") != Some(false) {
                    let _ = perform_action(btn, "AXPress");
                    posted = true;
                }
                CFRelease(btn as CFTypeRef);
            }
            if copy_bool_attr(window, "AXMinimized") != Some(true) {
                let _ = set_bool_attr_true(window, "AXMinimized");
                posted = true;
            }
            if !posted {
                CFRelease(window as CFTypeRef);
                return WindowControlFallbackOutcome::NotAttempted;
            }
            let deadline = std::time::Instant::now() + Duration::from_millis(400);
            let mut minimized = false;
            while std::time::Instant::now() < deadline {
                if copy_bool_attr(window, "AXMinimized") == Some(true) {
                    minimized = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            if minimized {
                WindowControlFallbackOutcome::Confirmed(Box::new(background_success(
                    format!(
                        "{preface}{} was unavailable in the background, so window {window_id} \
                         was minimized directly via accessibility (AXMinimized=true) without \
                         activating the app. Verified: AXMinimized is true.",
                        path.join(" > ")
                    ),
                    ActionEffect::Confirmed,
                    ActionTransport::MacosAxAction,
                    "AXMinimized read back true on the exact target window",
                )))
            } else {
                WindowControlFallbackOutcome::DispatchedUnconfirmed {
                    detail: format!(
                        "AXMinimizeButton / AXMinimized=true was sent to window {window_id}, \
                         but AXMinimized did not read back true within 400 ms"
                    ),
                }
            }
        }
    };
    CFRelease(window as CFTypeRef);
    result
}

/// How a background menu command was asked for, so the result can say it.
#[derive(Debug, Clone)]
pub(super) enum MenuRequest {
    /// `invoke_menu` with a path.
    Path,
    /// `hotkey` with this combo, which is the item's key equivalent.
    KeyEquivalent(String),
}

impl MenuRequest {
    fn preface(&self, path: &[String]) -> String {
        match self {
            MenuRequest::Path => String::new(),
            MenuRequest::KeyEquivalent(combo) => format!(
                "{combo} is the key equivalent of {}. The requested chord is not sent on the \
                 native menu route. ",
                path.join(" > ")
            ),
        }
    }
}

/// Run a menu command in a background app without activating it. Presses
/// the item through accessibility when macOS keeps it enabled; a disabled
/// Save of a document window goes through the app's scripting interface
/// instead (TextEdit disables Save while it is behind the user's window).
/// A Save is verified on disk. Anything else that is disabled is refused
/// with `background_unavailable`.
///
/// `make_key`: first make `window_id` the app's key window inside the app
/// (no activation, no raise), as `hotkey` does (CUA-1767), and leave it key,
/// as a click on it would. Done in the admitted worker, under the pid's
/// mutation lease, and skipped when the app has come to the front since the
/// route was chosen or the window already is the menu context.
pub(super) async fn run_in_background(
    pid: i32,
    window_id: u32,
    path: Vec<String>,
    request: MenuRequest,
    owner: KeyOwner,
) -> ToolResult {
    if owner == KeyOwner::Caller {
        let mutation = super::acquire_background_mutation(pid).await;
        return run_in_background_with_lease(&mutation, window_id, path, request, owner).await;
    }
    // One task owns the lease and the key hold from before the menu is read
    // until key is handed back, so a caller that stops waiting cannot cut
    // the route short or release the lease before the hand-back.
    let shown = path.clone();
    let preface = request.preface(&path);
    crate::input::worker_context::spawn_async(async move {
        let mutation = super::acquire_background_mutation(pid).await;
        run_in_background_with_lease(&mutation, window_id, path, request, KeyOwner::Direct).await
    })
    .await
    .unwrap_or_else(|error| {
        uncertain_dispatch(
            &preface,
            &shown,
            &format!("the background menu task ended without a result ({error})"),
            Dispatch::Possible,
            ActionTransport::MacosAxAction,
        )
    })
}

/// run_in_background for a caller that already holds the app's per-PID
/// background mutation lease (it is not reentrant).
pub(super) async fn run_in_background_with_lease(
    lease: &super::BackgroundMutationLease,
    window_id: u32,
    path: Vec<String>,
    request: MenuRequest,
    owner: KeyOwner,
) -> ToolResult {
    let pid = lease.pid();
    let document = latency::spawn_action_blocking(move || document_path_of_window(pid, window_id))
        .await
        .ok()
        .flatten();
    let before = document
        .as_deref()
        .and_then(crate::apple_events::modified_time);
    let press_path = path.clone();
    let outcome = latency::spawn_blocking(move || {
        let _key_focus = crate::key_focus_guard::protect(pid);
        let _action = latency::span(latency::Stage::ActionBlocking);
        unsafe { invoke_path_in_background(pid, window_id, &press_path, owner) }
    })
    .await;
    let (outcome, validation, scope, entry_error) = match outcome {
        Ok(route) => (
            Ok(route.result),
            route.validation,
            route.scope,
            route.entry_error,
        ),
        Err(error) => (Err(error), None, None, None),
    };
    let preface = request.preface(&path);
    // Whether the key hold or validation posted anything before the result.
    let inputs_posted = scope.as_ref().is_some_and(|scope| {
        let entry = scope.entry();
        entry.records_posted > 0 || entry.records_uncertain || entry.ax_write
    }) || validation.is_some_and(RouteValidation::posted_anything);
    let fallback_control = window_control_fallback_for_menu(&path, &request);
    let mut result = match outcome {
        Ok(Ok(PressedItem { is_save: true, .. })) if document.is_some() => {
            let file = document.clone().expect("checked");
            let written = latency::spawn_action_blocking(move || {
                crate::apple_events::wait_for_new_mtime(&file, before, Duration::from_secs(2))
            })
            .await
            .unwrap_or(false);
            let file = document.expect("checked");
            if written {
                background_success(
                    format!(
                        "{preface}Pressed {} through accessibility without activating the app. Verified: {} was written to disk.",
                        path.join(" > "),
                        file.display()
                    ),
                    ActionEffect::Confirmed,
                    ActionTransport::MacosAxAction,
                    "The document's file modification time moved after the press",
                )
            } else {
                background_success(
                    format!(
                        "{preface}Pressed {} through accessibility without activating the app, but {} did not change on disk within 2 s. \
                         The document may have had no unsaved changes, or the save did not run; \
                         verify from fresh state.",
                        path.join(" > "),
                        file.display()
                    ),
                    ActionEffect::Unverifiable,
                    ActionTransport::MacosAxAction,
                    "AX accepted the press; the file modification time did not move",
                )
            }
        }
        Ok(Ok(PressedItem { opened_menus, .. })) => background_success(
            format!(
                "{preface}Invoked {} through accessibility without activating the app; verify the command's semantic effect from fresh state.",
                path.join(" > ")
            ),
            ActionEffect::Unverifiable,
            ActionTransport::MacosAxAction,
            if opened_menus {
                "The menu levels above the item were opened so AppKit re-validated it, and AX \
                 accepted the final action"
            } else {
                "Every menu hop resolved uniquely without opening it and AX accepted the final \
                 action"
            },
        ),
        Ok(Err(BackgroundPressError::Disabled {
            is_save: true,
            message,
        })) if document.is_some() => {
            let file = document.expect("checked");
            let bundle_id = crate::apps::bundle_id_for_pid(pid).unwrap_or_default();
            let app_name =
                crate::apps::get_app_name_for_pid(pid).unwrap_or_else(|| "the app".into());
            let save_file = file.clone();
            let save_app = app_name.clone();
            // The scripted Save is a dispatch too: the same window check, in
            // the same step as the Apple Event.
            let saved = latency::spawn_action_blocking(move || {
                gate_before_dispatch(&mut LiveMenuKey { pid, window_id })
                    .map(|()| crate::apple_events::save_document(&bundle_id, &save_app, &save_file))
            })
            .await;
            match saved {
                Ok(Err(gate)) => gate_refusal(pid, window_id, gate),
                Ok(Ok(Ok(saved))) => background_success(
                    format!(
                        "{preface}{} is disabled, so the document was saved through {app_name}'s scripting interface instead \
                         (not activated). Verified: {app_name} reports no unsaved changes{}.",
                        path.join(" > "),
                        if saved.file_written {
                            format!(" and {} was written to disk", file.display())
                        } else {
                            format!(
                                "; {} did not change on disk because it already held the \
                                 document's content",
                                file.display()
                            )
                        }
                    ),
                    ActionEffect::Confirmed,
                    ActionTransport::MacosAppleEvent,
                    "The app's scripting interface reported the document saved",
                ),
                Ok(Ok(Err(failure))) => save_failure_result(
                    &preface,
                    &path,
                    &message,
                    &app_name,
                    failure,
                    inputs_posted,
                ),
                Err(error) => uncertain_dispatch(
                    &preface,
                    &path,
                    &format!("the background save task ended without a result ({error})"),
                    Dispatch::Possible,
                    ActionTransport::MacosAppleEvent,
                ),
            }
        }
        Ok(Err(BackgroundPressError::ValidationFailed { message, dispatch })) => {
            menu_validation_failure(&preface, &path, &message, dispatch)
        }
        Ok(Err(BackgroundPressError::Disabled { message, .. })) => {
            let outer_scope_held = scope.is_some();
            if let Some(kind) = fallback_control {
                let fb_preface = preface.clone();
                let fb_path = path.clone();
                let outcome = latency::spawn_action_blocking(move || unsafe {
                    run_background_window_control_fallback(
                        pid,
                        window_id,
                        kind,
                        outer_scope_held,
                        &fb_preface,
                        &fb_path,
                    )
                })
                .await
                .map_err(|e| e.to_string());
                resolve_window_control_fallback_outcome(outcome, &preface, &path, || {
                    background_unavailable(format!("{preface}{message}"), inputs_posted)
                })
            } else {
                background_unavailable(format!("{preface}{message}"), inputs_posted)
            }
        }
        Ok(Err(BackgroundPressError::UnboundWindow {
            requested,
            focused,
            main,
        })) => {
            let off_space = latency::spawn_action_blocking(move || {
                crate::windows::window_on_current_space_by_id(requested) == Some(false)
            })
            .await
            .unwrap_or(false);
            let outer_scope_held = scope.is_some();
            if let Some(kind) = should_attempt_window_control_fallback(fallback_control, off_space)
            {
                let fb_preface = preface.clone();
                let fb_path = path.clone();
                let outcome = latency::spawn_action_blocking(move || unsafe {
                    run_background_window_control_fallback(
                        pid,
                        window_id,
                        kind,
                        outer_scope_held,
                        &fb_preface,
                        &fb_path,
                    )
                })
                .await
                .map_err(|e| e.to_string());
                resolve_window_control_fallback_outcome(outcome, &preface, &path, || {
                    unbound_menu_window(pid, requested, focused, main, off_space)
                })
            } else {
                unbound_menu_window(pid, requested, focused, main, off_space)
            }
        }
        Ok(Err(BackgroundPressError::Other(error))) => refusal(error),
        Ok(Err(BackgroundPressError::SentWithError(error))) => uncertain_dispatch(
            &preface,
            &path,
            &error,
            Dispatch::Sent,
            ActionTransport::MacosAxAction,
        ),
        // The press task ended without a result; it may have stopped before
        // or after the action was sent, so this is not a nothing-sent
        // refusal either.
        Err(error) => uncertain_dispatch(
            &preface,
            &path,
            &format!("the background press task ended without a result ({error})"),
            Dispatch::Possible,
            ActionTransport::MacosAxAction,
        ),
        Ok(Err(BackgroundPressError::KeyNotHeld(reason))) => {
            let off_space = latency::spawn_action_blocking(move || {
                crate::windows::window_on_current_space_by_id(window_id) == Some(false)
            })
            .await
            .unwrap_or(false);
            let outer_scope_held = scope.is_some();
            let make_key_refusal = || {
                let mut refused = super::background_refusal_result(
                    pid,
                    window_id,
                    &cua_driver_core::background_input::BackgroundRefusal {
                        code: super::WINDOW_NOT_KEY,
                        reason: format!(
                            "invoke_menu: window {window_id} could not be held as the app's key \
                             window ({reason}); no menu action was dispatched"
                        ),
                        advice: (!off_space).then_some("foreground"),
                    },
                );
                if let Some(structured) = refused.structured_content.as_mut() {
                    structured["hint"] = serde_json::Value::String(UNBOUND_MENU_HINT.to_owned());
                }
                refused
            };
            if let Some(kind) = should_attempt_window_control_fallback(fallback_control, off_space)
            {
                let fb_preface = preface.clone();
                let fb_path = path.clone();
                let outcome = latency::spawn_action_blocking(move || unsafe {
                    run_background_window_control_fallback(
                        pid,
                        window_id,
                        kind,
                        outer_scope_held,
                        &fb_preface,
                        &fb_path,
                    )
                })
                .await
                .map_err(|e| e.to_string());
                resolve_window_control_fallback_outcome(outcome, &preface, &path, make_key_refusal)
            } else {
                make_key_refusal()
            }
        }
        Ok(Err(BackgroundPressError::EnablementUnknown(message))) => {
            let message = format!("{preface}{message}. The menu action was not dispatched.");
            ToolResult::error(message.clone()).with_structured(serde_json::json!({
                "status": "refused",
                "code": "background_unavailable",
                "effect": "refused",
                "dispatched": false,
                "refusal": { "code": "background_unavailable", "message": message }
            }))
        }
    };
    // Hand key back (Direct) before the caller releases the lease, then say
    // what validation and the key hold posted on every exit.
    let hand_back_note = match scope {
        Some(scope) => {
            let entry = scope.entry();
            let hand_back = latency::spawn_action_blocking(move || scope.finish())
                .await
                .unwrap_or(crate::input::skylight::HandBack::NotConfirmed);
            crate::input::skylight::scope_disclosure(entry, Some(hand_back))
        }
        None => String::new(),
    };
    annotate_route(
        &mut result,
        validation,
        &hand_back_note,
        entry_error.as_ref(),
    );
    result
}

/// The refusal for a dispatch gate that failed: nothing was dispatched.
fn gate_refusal(pid: i32, _window_id: u32, error: BackgroundPressError) -> ToolResult {
    gate_refusal_with(pid, error, |requested| {
        crate::windows::window_on_current_space_by_id(requested) == Some(false)
    })
}

fn gate_refusal_with(
    pid: i32,
    error: BackgroundPressError,
    off_space: impl FnOnce(u32) -> bool,
) -> ToolResult {
    match error {
        BackgroundPressError::UnboundWindow {
            requested,
            focused,
            main,
        } => unbound_menu_window(pid, requested, focused, main, off_space(requested)),
        BackgroundPressError::Other(message) => refusal(message),
        _ => refusal("invoke_menu: the dispatch check refused; no menu action was sent".to_owned()),
    }
}

/// Add what the route posted besides its menu action: menu validation's
/// records and Cmd+F20 pair, the key hold's records and its hand-back, a
/// failed hold's side effects. Never turns a posted input into "nothing sent".
fn annotate_route(
    result: &mut ToolResult,
    validation: Option<RouteValidation>,
    hand_back_note: &str,
    entry_error: Option<&crate::input::skylight::ScopeEntryError>,
) {
    let posted = validation.filter(|validation| validation.posted_anything());
    let notes: Vec<String> = [
        posted.map(|post| post.disclosure()).unwrap_or_default(),
        hand_back_note.to_owned(),
    ]
    .into_iter()
    .filter(|note| !note.is_empty())
    .collect();
    super::press_key::append_to_summary(result, &notes.join(" "));
    if posted.is_none() && hand_back_note.is_empty() && entry_error.is_none() {
        return;
    }
    let structured = result
        .structured_content
        .get_or_insert_with(|| serde_json::json!({}));
    let Value::Object(fields) = structured else {
        return;
    };
    if let Some(post) = posted {
        fields
            .entry("dispatch")
            .or_insert(serde_json::json!("validation_posted"));
        match post.keys_sent() {
            Some(sent) => {
                fields.insert("keys_sent".into(), serde_json::json!(sent));
            }
            None => {
                fields.remove("keys_sent");
                fields.insert("validation_delivery".into(), serde_json::json!("possible"));
            }
        }
        fields.insert(
            "validation_note".into(),
            serde_json::json!(post.disclosure()),
        );
    }
    if !hand_back_note.is_empty() {
        fields.insert("hand_back_note".into(), serde_json::json!(hand_back_note));
    }
    if let Some(error) = entry_error {
        fields.insert(
            "focus_records_posted".into(),
            serde_json::json!(error.entry.records_posted),
        );
        fields.insert(
            "focus_record_uncertain".into(),
            serde_json::json!(error.entry.records_uncertain),
        );
        fields.insert(
            "ax_focus_written".into(),
            serde_json::json!(error.entry.ax_write),
        );
        if let Some(hand_back) = error.hand_back {
            fields.insert(
                "hand_back_note".into(),
                serde_json::json!(hand_back.describe()),
            );
        }
    }
}

/// Whether a command whose outcome is unknown reached the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dispatch {
    /// It was sent and reported an error.
    Sent,
    /// It may or may not have been sent.
    Possible,
}

/// A disabled background Save whose scripting-interface save did not
/// confirm. Only a save that never ran is a nothing-sent refusal.
fn save_failure_result(
    preface: &str,
    path: &[String],
    message: &str,
    app_name: &str,
    failure: crate::apple_events::SaveFailure,
    inputs_posted: bool,
) -> ToolResult {
    use crate::apple_events::SaveStage;
    let detail = format!("{}: {}", failure.refusal.code, failure.refusal.reason);
    let dispatch = match failure.stage {
        // Without Automation consent nothing was scripted; say why instead of
        // calling the item unavailable, and never fall back to keys.
        SaveStage::NotSent if failure.refusal.code == "automation_consent_required" => {
            return structured_refusal(
                failure.refusal.code,
                format!("{preface}{}", failure.refusal.reason),
            );
        }
        SaveStage::NotSent => {
            return background_unavailable(
                format!(
                "{preface}{message}, and saving through {app_name}'s scripting interface did not \
                 run ({detail}). Nothing was saved"
            ),
                inputs_posted,
            );
        }
        SaveStage::MaybeSent => Dispatch::Possible,
        SaveStage::Sent => Dispatch::Sent,
    };
    uncertain_dispatch(
        preface,
        path,
        &format!(
            "it is disabled, and saving through {app_name}'s scripting \
             interface did not confirm ({detail})"
        ),
        dispatch,
        ActionTransport::MacosAppleEvent,
    )
}

/// A validation pair and a requested menu action are different dispatches.
/// Keep this as an error so run_steps stops, and outside
/// `background_unavailable` so its producer fields survive direct MCP and
/// the hotkey/press_key wrapper cannot claim that no keys were sent.
fn menu_validation_failure(
    preface: &str,
    path: &[String],
    error: &str,
    dispatch: Dispatch,
) -> ToolResult {
    let (lead, actual_delivery, validation_events_sent) = match dispatch {
        Dispatch::Sent => (
            "Posted Cmd+F20 menu-validation events (accepted for posting)",
            ActualDelivery::Background,
            Some(true),
        ),
        Dispatch::Possible => (
            "Menu-validation events may have been posted",
            ActualDelivery::Unknown,
            None,
        ),
    };
    let text = format!(
        "{preface}{lead} for {}, but {error}. The requested menu action was not dispatched. \
         Read fresh state before retrying.",
        path.join(" > ")
    );
    let mut record = ActionExecutionRecord::builder(
        ActionEffect::Unverifiable,
        ActionTransport::MacosCgEventPid,
        RequestedDelivery::Background,
    )
    .actual_delivery(actual_delivery);
    if dispatch == Dispatch::Sent {
        record = record.evidence(ActionEvidence {
            kind: EvidenceKind::NativeApiResult,
            detail: "Cmd+F20 keyDown/keyUp were accepted for SkyLight posting; AppKit consumption and AXEnabled enablement were not confirmed".into(),
        });
    }
    ToolResult::error(text)
        .with_action_record(record.build().expect("menu validation record is valid"))
        .with_structured(serde_json::json!({
            "status": "unverifiable",
            "effect": "unverifiable",
            "code": "menu_validation_unconfirmed",
            "error": error,
            "menu_action_dispatched": false,
            "validation_events_sent": validation_events_sent,
        }))
}

/// Mark `result` of a call whose opened menu could not be confirmed closed,
/// whatever it reports otherwise: the menu may still take the next input.
#[cfg(test)]
fn warn_menu_may_be_open(result: &mut ToolResult, top: &str) {
    let warning = format!(
        "The {top} menu this call opened may still be open: press escape on the window before \
         other input."
    );
    match result.content.first_mut() {
        Some(cua_driver_core::protocol::Content::Text { text, .. }) => {
            *text = format!("{warning} {text}");
        }
        _ => result
            .content
            .insert(0, cua_driver_core::protocol::Content::text(warning)),
    }
    if result.action_record.is_none() {
        let data = result
            .structured_content
            .get_or_insert_with(|| serde_json::json!({}));
        if data.is_object() {
            data["menu_may_be_open"] = serde_json::json!(true);
        }
    }
}

/// The command was, or may have been, sent and its outcome is not known.
/// Retrying could run it twice, so the result says to read fresh state
/// first.
fn uncertain_dispatch(
    preface: &str,
    path: &[String],
    error: &str,
    dispatch: Dispatch,
    transport: ActionTransport,
) -> ToolResult {
    let (lead, detail, dispatched) = match dispatch {
        Dispatch::Sent => (
            "Sent",
            "The command was sent and reported an error, which does not show it did not run",
            serde_json::json!(true),
        ),
        Dispatch::Possible => (
            "May have sent",
            "The command may have been sent before the failure; its outcome is unknown",
            serde_json::Value::Null,
        ),
    };
    let mut result = background_success(
        format!(
            "{preface}{lead} {} without activating the app, but {error}. The \
             command may have run: read fresh state before retrying it.",
            path.join(" > ")
        ),
        ActionEffect::Unverifiable,
        transport,
        detail,
    );
    if dispatch == Dispatch::Possible {
        // Nothing shows the app received the command: no delivery mode and
        // no native-API evidence is claimed.
        result.action_record = Some(
            ActionExecutionRecord::builder(
                ActionEffect::Unverifiable,
                transport,
                RequestedDelivery::Background,
            )
            .actual_delivery(ActualDelivery::Unknown)
            .build()
            .expect("invoke_menu record is valid"),
        );
    }
    let mut structured = serde_json::json!({
        "status": "unverifiable",
        "effect": "unverifiable",
        "error": error,
    });
    // dispatched stays a boolean: it is left out when it is not known.
    if !dispatched.is_null() {
        structured["dispatched"] = dispatched;
    }
    result.structured_content = Some(structured);
    result
}

fn background_success(
    text: String,
    effect: ActionEffect,
    transport: ActionTransport,
    detail: &str,
) -> ToolResult {
    // A confirmed result rests on a readback of the effect (the file on disk
    // or the app's own saved state), not on the AX return code.
    let kind = if matches!(effect, ActionEffect::Confirmed) {
        EvidenceKind::ValueReadback
    } else {
        EvidenceKind::NativeApiResult
    };
    ToolResult::text(text).with_action_record(
        ActionExecutionRecord::builder(effect, transport, RequestedDelivery::Background)
            .actual_delivery(ActualDelivery::Background)
            .evidence(ActionEvidence {
                kind,
                detail: detail.into(),
            })
            .build()
            .expect("invoke_menu record is valid"),
    )
}

fn refusal(message: String) -> ToolResult {
    ToolResult::error(message.clone()).with_structured(serde_json::json!({
        "status": "refused",
        "refusal": { "code": "menu_path_unavailable", "message": message }
    }))
}

#[async_trait]
impl Tool for InvokeMenuTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        if let Err(refusal) = crate::lockscreen::refuse_if_locked() {
            return refusal;
        }
        // The menu bar belongs to the app: with only a pid, use its focused
        // window.
        let mut args = args;
        super::default_window_for_pid(&mut args);
        let prompt = cua_driver_core::security_prompt::PromptInput::from_args(&args);
        let input: InvokeMenuInput =
            match cua_driver_core::tool_args::parse_typed_input("invoke_menu", args) {
                Ok(input) => input,
                Err(result) => return result,
            };
        let path = match normalized_path(input.path) {
            Ok(path) => path,
            Err(error) => return refusal(error),
        };
        let pid = match i32::try_from(input.pid) {
            Ok(pid) => pid,
            Err(_) => return refusal("invoke_menu: pid is out of range".into()),
        };
        if let Err(refusal) = crate::security_prompt::refuse_pid(prompt, pid) {
            return refusal;
        }
        let window_id = match u32::try_from(input.window_id) {
            Ok(window_id) => window_id,
            Err(_) => return refusal("invoke_menu: window_id is out of range".into()),
        };
        if !crate::windows::all_windows()
            .iter()
            .any(|window| window.pid == pid && window.window_id == window_id)
        {
            return refusal("invoke_menu: window_id does not belong to pid".into());
        }

        // A background target: invoke the item without activating the app or
        // raising its window. When macOS keeps the item unavailable to a
        // background app, refuse and say so instead of activating it.
        let (_app_in_front, route) = latency::spawn_action_blocking(move || {
            let app_in_front =
                live_frontmost_app().or_else(crate::apps::frontmost_pid) == Some(pid);
            let route = menu_route(
                app_in_front,
                crate::windows::window_on_current_space_by_id(window_id),
            );
            (app_in_front, route)
        })
        .await
        .unwrap_or((false, MenuRoute::Background));
        if route == MenuRoute::Background {
            return run_in_background(pid, window_id, path, MenuRequest::Path, KeyOwner::Direct)
                .await;
        }

        let outcome = latency::spawn_action_blocking(move || {
            let prior_frontmost = live_frontmost_app().or_else(crate::apps::frontmost_pid);
            let prior_frontmost_window =
                prior_frontmost.and_then(crate::ax::bindings::focused_window_id_of_pid);
            let needs_activation = prior_frontmost != Some(pid);

            let result = focus_exact_window(pid, window_id)
                .and_then(|()| unsafe { invoke_path(pid, &path) });

            // Restore the exact prior key window when one was observable,
            // including across applications. Falling back to app activation
            // preserves the previous behavior for apps without an AX window.
            if let Some(prior_pid) = prior_frontmost {
                if restores_prior_window(
                    prior_pid,
                    prior_frontmost_window,
                    pid,
                    window_id,
                    result.is_ok(),
                ) {
                    let restored_exact = prior_frontmost_window.is_some_and(|prior_window_id| {
                        focus_exact_window(prior_pid, prior_window_id).is_ok()
                    });
                    if needs_activation && !restored_exact {
                        let _ = crate::apps::activate_pid(prior_pid);
                    }
                }
            }
            result
        })
        .await;

        match outcome {
            Ok(Ok(())) => ToolResult::text(
                "Resolved the live native menu path and dispatched its final accessibility action; verify the command's semantic effect from fresh state.",
            )
            .with_action_record(
                ActionExecutionRecord::builder(
                    ActionEffect::Unverifiable,
                    ActionTransport::MacosAxAction,
                    RequestedDelivery::Foreground,
                )
                .actual_delivery(ActualDelivery::Foreground)
                .evidence(ActionEvidence {
                    kind: EvidenceKind::NativeApiResult,
                    detail: "Every menu hop resolved uniquely and AX accepted the final action".into(),
                })
                .build()
                .expect("invoke_menu record is valid"),
            ),
            Ok(Err(error)) => refusal(error),
            Err(error) => refusal(format!("invoke_menu: blocking task failed: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake app: which window is its menu context and whether the key hold
    /// works. It has no way to activate the app or change the front app, so no
    /// route decision can do either.
    struct FakeApp {
        bound: bool,
        hold_binds: bool,
        hold_fails: bool,
        holds: usize,
    }

    impl FakeApp {
        /// A document window that is not its app's key window.
        fn non_key_window() -> Self {
            FakeApp {
                bound: false,
                hold_binds: true,
                hold_fails: false,
                holds: 0,
            }
        }
    }

    impl MenuKeyOps for FakeApp {
        type Scope = &'static str;
        fn bound(&mut self) -> Result<(), BackgroundPressError> {
            if self.bound {
                Ok(())
            } else {
                Err(BackgroundPressError::UnboundWindow {
                    requested: 7,
                    focused: Some(8),
                    main: Some(8),
                })
            }
        }
        fn hold_key(&mut self) -> Result<Self::Scope, crate::input::skylight::ScopeEntryError> {
            self.holds += 1;
            if self.hold_fails {
                return Err(crate::input::skylight::ScopeEntryError {
                    reason: "window 7 could not be confirmed".into(),
                    entry: crate::input::skylight::KeyEntry {
                        records_posted: 2,
                        ..Default::default()
                    },
                    hand_back: Some(crate::input::skylight::HandBack::Restored),
                });
            }
            if self.hold_binds {
                self.bound = true;
            }
            Ok("scope")
        }
    }

    #[test]
    fn a_non_key_window_is_held_as_key_and_its_menu_dispatches() {
        let mut app = FakeApp::non_key_window();
        let held = hold_menu_window(KeyOwner::Direct, &mut app);
        assert!(matches!(held, Ok(Some("scope"))));
        assert_eq!(app.holds, 1);
        assert!(gate_before_dispatch(&mut app).is_ok());
    }

    #[test]
    fn a_window_that_already_is_key_still_gets_one_explicit_hold() {
        let mut app = FakeApp {
            bound: true,
            ..FakeApp::non_key_window()
        };
        assert!(matches!(
            hold_menu_window(KeyOwner::Direct, &mut app),
            Ok(Some("scope"))
        ));
        assert_eq!(app.holds, 1);
    }

    #[test]
    fn a_caller_owned_route_never_moves_key_focus() {
        let mut app = FakeApp::non_key_window();
        assert!(matches!(
            hold_menu_window(KeyOwner::Caller, &mut app),
            Err(HoldFailure::Unbound(
                BackgroundPressError::UnboundWindow { .. },
                None
            ))
        ));
        assert_eq!(app.holds, 0);
        let mut bound = FakeApp {
            bound: true,
            ..FakeApp::non_key_window()
        };
        assert!(matches!(
            hold_menu_window(KeyOwner::Caller, &mut bound),
            Ok(None)
        ));
        assert_eq!(bound.holds, 0);
    }

    #[test]
    fn a_failed_hold_keeps_what_entering_posted_and_dispatches_nothing() {
        let mut app = FakeApp {
            hold_fails: true,
            ..FakeApp::non_key_window()
        };
        let Err(HoldFailure::Entry(error)) = hold_menu_window(KeyOwner::Direct, &mut app) else {
            panic!("a failed hold is an entry failure");
        };
        assert_eq!(error.entry.records_posted, 2);
        let mut result = ToolResult::error("refused");
        annotate_route(&mut result, None, "", Some(&error));
        let structured = result.structured_content.expect("structured");
        assert_eq!(structured["focus_records_posted"], 2);
        assert_eq!(
            structured["hand_back_note"],
            crate::input::skylight::HandBack::Restored.describe()
        );
    }

    #[test]
    fn a_hold_that_does_not_bind_comes_back_for_its_hand_back() {
        let mut app = FakeApp {
            hold_binds: false,
            ..FakeApp::non_key_window()
        };
        assert!(matches!(
            hold_menu_window(KeyOwner::Direct, &mut app),
            Err(HoldFailure::Unbound(_, Some("scope")))
        ));
    }

    /// Which app is in front does not gate the dispatch; the window being the
    /// app's menu context does.
    #[test]
    fn the_dispatch_waits_for_the_window_only() {
        let mut app = FakeApp {
            bound: true,
            ..FakeApp::non_key_window()
        };
        assert!(gate_before_dispatch(&mut app).is_ok());
        let mut lost = FakeApp::non_key_window();
        assert!(matches!(
            gate_before_dispatch(&mut lost),
            Err(BackgroundPressError::UnboundWindow { .. })
        ));
    }

    #[test]
    fn a_refusal_after_posted_focus_input_never_says_nothing_was_sent() {
        let posted =
            background_unavailable("invoke_menu: path segment 1 reads disabled".into(), true);
        let text = text_of(&posted);
        assert!(text.contains("No menu action was sent"), "{text}");
        assert!(!text.contains("Nothing was sent"), "{text}");
        let untouched =
            background_unavailable("invoke_menu: path segment 1 is disabled".into(), false);
        assert!(text_of(&untouched).contains("Nothing was sent"));
    }

    #[test]
    fn a_caller_validation_is_reported_on_a_later_refusal() {
        let mut refused = unbound_menu_window(1, 7, Some(8), Some(8), false);
        annotate_route(&mut refused, Some(RouteValidation::Legacy(true)), "", None);
        let structured = refused.structured_content.clone().expect("structured");
        assert_eq!(structured["keys_sent"], true);
        assert_eq!(structured["dispatch"], "validation_posted");
        assert!(text_of(&refused).contains("Cmd+F20"));

        let mut uncertain = unbound_menu_window(1, 7, Some(8), Some(8), false);
        annotate_route(
            &mut uncertain,
            Some(RouteValidation::Legacy(false)),
            "",
            None,
        );
        let structured = uncertain.structured_content.expect("structured");
        assert!(structured.get("keys_sent").is_none(), "{structured}");
        assert_eq!(structured["validation_delivery"], "possible");
    }

    #[test]
    fn a_failed_scripted_save_gate_is_a_refusal_naming_why() {
        let unbound = gate_refusal_with(
            1,
            BackgroundPressError::UnboundWindow {
                requested: 7,
                focused: Some(8),
                main: Some(8),
            },
            |requested| {
                assert_eq!(requested, 7);
                false
            },
        );
        assert_eq!(
            unbound.structured_content.unwrap()["code"],
            "window_not_key"
        );
    }

    #[test]
    fn a_held_window_item_is_validated_unless_it_reads_enabled() {
        let validated = std::cell::Cell::new(0);
        assert_eq!(
            held_window_enablement(Some(true), || validated.set(1), || unreachable!(), |_| {}),
            Ok(())
        );
        assert_eq!(validated.get(), 0);
        // Disabled while the window was not key, enabled once it is held.
        let reads = std::cell::RefCell::new(vec![Some(true), Some(false)]);
        assert_eq!(
            held_window_enablement(
                Some(false),
                || validated.set(1),
                || reads.borrow_mut().pop().unwrap(),
                |_| {}
            ),
            Ok(())
        );
        assert_eq!(validated.get(), 1);
        for last in [Some(false), None] {
            assert_eq!(
                held_window_enablement(None, || {}, || last, |_| {}),
                Err(last)
            );
        }
    }

    #[test]
    fn a_held_window_refusal_says_what_validation_posted() {
        use crate::input::skylight::ValidationPost;
        let sent = ValidationPost {
            records: 2,
            keys: 2,
            key_attempts: 2,
            uncertain: false,
            called: true,
        };
        for validated in [false, true] {
            assert!(matches!(
                held_window_enablement_error(Some(false), 2, validated),
                BackgroundPressError::Disabled { is_save, .. } if is_save == validated
            ));
            assert!(matches!(
                held_window_enablement_error(None, 2, validated),
                BackgroundPressError::EnablementUnknown(_)
            ));
        }
        // A refusal after posted validation: unavailable, with the validation
        // input listed and no "nothing was sent".
        let mut unavailable = background_unavailable(
            "invoke_menu: path segment 2 reads disabled for this window after menu validation"
                .into(),
            true,
        );
        annotate_route(
            &mut unavailable,
            Some(RouteValidation::Guarded(sent)),
            "",
            None,
        );
        let structured = unavailable.structured_content.clone().expect("structured");
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
        assert_eq!(structured["keys_sent"], true);
        assert_eq!(structured["dispatch"], "validation_posted");
        let text = text_of(&unavailable);
        assert!(
            text.contains("Cmd+F20") && !text.contains("Nothing was sent"),
            "{text}"
        );

        let mut refused = unbound_menu_window(1, 7, Some(8), Some(8), false);
        annotate_route(
            &mut refused,
            Some(RouteValidation::Guarded(sent)),
            "Key focus went back.",
            None,
        );
        let structured = refused.structured_content.clone().expect("structured");
        assert_eq!(structured["code"], "window_not_key");
        assert_eq!(structured["keys_sent"], true);
        assert_eq!(structured["dispatch"], "validation_posted");
        assert_eq!(structured["hand_back_note"], "Key focus went back.");
        let text = text_of(&refused);
        assert!(text.contains("no menu action was dispatched"), "{text}");
        assert!(text.contains("Cmd+F20"), "{text}");
    }

    #[test]
    fn menu_validation_bypasses_items_that_were_not_initially_disabled() {
        for initial in [Some(true), None] {
            let result = validate_menu_enablement(
                initial,
                || panic!("prime must not run"),
                || panic!("enablement read must not run"),
                |_| panic!("sleep must not run"),
            );
            assert_eq!(result, Ok(()));
        }
    }

    #[test]
    fn menu_validation_accepts_immediate_and_delayed_enablement() {
        let immediate = validate_menu_enablement(
            Some(false),
            || true,
            || Some(true),
            |_| panic!("an enabled item must not sleep"),
        );
        assert_eq!(immediate, Ok(()));

        let reads = std::cell::Cell::new(0usize);
        let mut sleeps = Vec::new();
        let delayed = validate_menu_enablement(
            Some(false),
            || true,
            || {
                reads.set(reads.get() + 1);
                (reads.get() > 1).then_some(true)
            },
            |duration| sleeps.push(duration),
        );
        assert_eq!(delayed, Ok(()));
        assert_eq!(sleeps, [MENU_VALIDATION_POLL]);
    }

    #[test]
    fn menu_validation_bounds_disabled_and_unreadable_polls() {
        for value in [Some(false), None] {
            let mut sleeps = Vec::new();
            let result = validate_menu_enablement(
                Some(false),
                || true,
                || value,
                |duration| sleeps.push(duration),
            );
            assert_eq!(result, Err(Dispatch::Sent));
            assert_eq!(sleeps, [MENU_VALIDATION_POLL; 4]);
            assert_eq!(
                sleeps.iter().sum::<Duration>(),
                MENU_VALIDATION_WAIT,
                "four polling sleeps are the whole budget"
            );
        }
    }

    #[test]
    fn menu_validation_prime_failure_does_not_poll() {
        let result = validate_menu_enablement(
            Some(false),
            || false,
            || panic!("enablement must not be read after prime failure"),
            |_| panic!("sleep must not run after prime failure"),
        );
        assert_eq!(result, Err(Dispatch::Possible));
    }

    #[test]
    fn initially_disabled_save_race_cannot_enter_the_legacy_fallback() {
        // Drive the production sequence: initial false, validated true, then
        // a fresh race read of false. Even with is_save=true, this must be a
        // validation failure, not Disabled's Apple Event Save path.
        let validated = validate_menu_enablement(
            Some(false),
            || true,
            || Some(true),
            |_| panic!("already-enabled item must not sleep"),
        );
        assert_eq!(validated, Ok(()));
        let error = disabled_menu_error(Some(false), Some(false), "raced disabled".into(), true)
            .expect("race must reject before AX action selection");
        match error {
            BackgroundPressError::ValidationFailed { dispatch, .. } => {
                assert_eq!(dispatch, Dispatch::Sent);
            }
            BackgroundPressError::Disabled { .. } => {
                panic!("initially disabled Save entered the Apple Event fallback variant")
            }
            _ => panic!("race produced an unrelated error"),
        }

        // Without the new priming path, the same disabled read keeps the
        // legacy behavior and its Save fallback variant.
        let legacy = disabled_menu_error(Some(true), Some(false), "disabled".into(), true)
            .expect("unprimed race");
        assert!(matches!(
            legacy,
            BackgroundPressError::Disabled { is_save: true, .. }
        ));
        assert!(disabled_menu_error(Some(false), Some(true), "enabled".into(), true).is_none());
        assert!(disabled_menu_error(Some(true), None, "unreadable".into(), true).is_none());
    }

    #[test]
    fn validation_failure_is_a_truthful_error_receipt() {
        let path = vec!["Edit".into(), "Select All".into()];
        let sent = menu_validation_failure("", &path, "still disabled", Dispatch::Sent);
        assert_eq!(sent.is_error, Some(true));
        let text = text_of(&sent);
        assert!(text.contains("accepted for posting"), "{text}");
        assert!(text.contains("The requested menu action was not dispatched"));
        assert!(!text.contains("Nothing was sent"));
        assert!(!text.contains("command may have run"));
        let structured = sent.structured_content.clone().expect("structured");
        assert_eq!(structured["status"], "unverifiable");
        assert_eq!(structured["effect"], "unverifiable");
        assert_eq!(structured["code"], "menu_validation_unconfirmed");
        assert_eq!(structured["menu_action_dispatched"], false);
        assert_eq!(structured["validation_events_sent"], true);
        assert!(structured.get("dispatched").is_none());
        assert!(structured.get("escalation").is_none());
        let record = sent.action_record.expect("record");
        assert_eq!(record.actual_delivery, Some(ActualDelivery::Background));
        assert_eq!(record.transport, ActionTransport::MacosCgEventPid);

        let possible = menu_validation_failure("", &path, "prime failed", Dispatch::Possible);
        let structured = possible.structured_content.clone().expect("structured");
        assert!(structured["validation_events_sent"].is_null());
        assert_eq!(
            possible
                .action_record
                .as_ref()
                .expect("record")
                .actual_delivery,
            Some(ActualDelivery::Unknown)
        );
        let passed = super::super::hotkey::menu_refusal_without_keys(possible);
        let structured = passed.structured_content.expect("structured");
        assert_eq!(structured["code"], "menu_validation_unconfirmed");
        assert!(structured.get("keys_sent").is_none());
    }

    #[test]
    fn key_equivalent_preface_promises_only_the_requested_chord_unsent() {
        let preface = MenuRequest::KeyEquivalent("cmd+a".into())
            .preface(&["Edit".into(), "Select All".into()]);
        assert!(preface.contains("The requested chord is not sent"));
        assert!(!preface.contains("no keys were sent"));
    }

    /// Issue #4635: a frontmost app's window on another Space must not be
    /// raised (that switches the user's Space), so its menu goes through the
    /// background route. Only a window known to be on another Space is
    /// diverted; an unreadable Space view keeps the app-in-front route.
    #[test]
    fn a_window_on_another_space_takes_the_background_route() {
        assert_eq!(menu_route(true, Some(false)), MenuRoute::Background);
        assert_eq!(menu_route(true, Some(true)), MenuRoute::Foreground);
        assert_eq!(menu_route(true, None), MenuRoute::Foreground);
        for space in [Some(true), Some(false), None] {
            assert_eq!(menu_route(false, space), MenuRoute::Background);
        }
    }

    #[test]
    fn background_menu_accepts_confirmed_key_main_or_single_window_and_refuses_sibling() {
        // Confirmed key window (with matching, absent, or sibling main) and
        // confirmed main window with no competing key window are all valid.
        for (focused, main) in [
            (Some(7), Some(7)),
            (Some(7), None),
            (Some(7), Some(8)),
            (None, Some(7)),
        ] {
            assert!(
                require_menu_window(7, focused, main).is_ok(),
                "expected Ok for focused={focused:?}, main={main:?}"
            );
        }
        // Sole app window (e.g. inactive single-window app or off-Space sole
        // window reporting neither focused nor main) is accepted.
        assert!(require_menu_window_with_scope(7, None, None, true).is_ok());

        // Competing sibling key/main window or multi-window unknown context
        // must remain refused as UnboundWindow.
        for (focused, main, single_window) in [
            (Some(8), Some(8), false),
            (Some(8), Some(7), false),
            (Some(8), None, false),
            (Some(8), None, true),
            (None, Some(8), false),
            (None, Some(8), true),
            (None, None, false),
        ] {
            assert!(
                matches!(
                    require_menu_window_with_scope(7, focused, main, single_window),
                    Err(BackgroundPressError::UnboundWindow { requested: 7, focused: f, main: m })
                        if f == focused && m == main
                ),
                "expected UnboundWindow for focused={focused:?}, main={main:?}, single={single_window}"
            );
        }
    }

    #[test]
    fn unbound_menu_refuses_before_dispatch_with_the_exact_target() {
        let result = unbound_menu_window(42, 7, Some(8), None, false);
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.unwrap();
        assert_eq!(data["code"], "window_not_key");
        assert_eq!(data["effect"], "refused");
        assert_eq!(data["pid"], 42);
        assert_eq!(data["window_id"], 7);
        assert_eq!(data["escalation"]["recommended"], "foreground");
        assert!(data["reason"]
            .as_str()
            .unwrap()
            .contains("no menu action was dispatched"));
        // The cause and the routes that work without the menu.
        let hint = data["hint"].as_str().unwrap();
        assert!(
            hint.contains("could not be made the app's key window"),
            "{hint}"
        );
        assert!(hint.contains("element_token"), "{hint}");
        assert!(hint.contains("bring_to_front"), "{hint}");
        // Focused and main disagree: no single key window to name.
        assert!(data.get("key_window_id").is_none());
    }

    #[test]
    fn unbound_menu_names_the_key_window_for_a_background_retry() {
        let result = unbound_menu_window(42, 7, Some(8), Some(8), false);
        let data = result.structured_content.as_ref().unwrap();
        assert_eq!(data["code"], "window_not_key");
        assert_eq!(data["key_window_id"], 8);
        let text: String = result
            .content
            .iter()
            .filter_map(|content| serde_json::to_value(content).ok())
            .filter_map(|value| value["text"].as_str().map(str::to_owned))
            .collect();
        assert!(text.contains("retry in the background with window_id 8"));
    }

    #[test]
    fn a_menu_left_open_is_flagged_on_every_result() {
        let leads_with_warning = |result: &ToolResult, rest: &str| {
            let first = serde_json::to_value(&result.content[0]).unwrap();
            let text = first["text"].as_str().unwrap();
            assert!(text.starts_with("The Window menu this call opened may still be open"));
            assert!(text.contains(rest), "{text}");
        };
        for mut result in [
            background_unavailable("invoke_menu: path segment 2 is disabled".into(), false),
            refusal("invoke_menu: failed".into()),
        ] {
            warn_menu_may_be_open(&mut result, "Window");
            assert_eq!(
                result.structured_content.as_ref().unwrap()["menu_may_be_open"],
                true
            );
            leads_with_warning(&result, "invoke_menu:");
        }
        // A success: the public result is rebuilt from the action record and
        // carries only the first text block, so the outcome and the warning
        // share it.
        let mut saved = background_success(
            "Saved the document.".into(),
            ActionEffect::Confirmed,
            ActionTransport::MacosAppleEvent,
            "The app's scripting interface reported the document saved",
        );
        warn_menu_may_be_open(&mut saved, "Window");
        assert_eq!(saved.content.len(), 1);
        leads_with_warning(&saved, "Saved the document.");
    }

    #[test]
    fn a_key_window_is_named_only_on_window_not_key_for_another_window() {
        // The requested window is the focused one but was not confirmed key:
        // retrying with the same id would not help.
        let result = unbound_menu_window(42, 8, Some(8), Some(8), false);
        assert!(result
            .structured_content
            .unwrap()
            .get("key_window_id")
            .is_none());
        // Another refusal code gets no retry advice.
        let mut other = refusal("invoke_menu: unrelated".into());
        add_key_window(&mut other, Some(8));
        assert!(other
            .structured_content
            .unwrap()
            .get("key_window_id")
            .is_none());
        assert_eq!(other.content.len(), 1);
    }

    /// Issue #4635: an off-Space window whose sibling holds the menu context
    /// is refused with the Space named. Foreground takes the same route for
    /// that window, so the refusal must not recommend it.
    #[test]
    fn an_unbound_off_space_window_is_refused_with_the_space_named() {
        let result = unbound_menu_window(42, 7, Some(8), Some(8), true);
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.unwrap();
        assert_eq!(data["code"], "window_not_key");
        assert_eq!(data["window_id"], 7);
        assert!(data.get("escalation").is_none());
        let reason = data["reason"].as_str().unwrap();
        assert!(reason.contains("no menu action was dispatched"));
        assert!(reason.contains("on another Space"));
        assert!(reason.contains("bring_to_front"));
    }

    #[test]
    fn a_background_menu_refusal_names_the_code_and_the_route() {
        let result =
            background_unavailable("invoke_menu: path segment 1 is disabled".into(), false);
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "background_unavailable");
        // Nothing was sent: the effect says so, not only the code.
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
        let message = structured["refusal"]["message"].as_str().unwrap();
        assert!(message.contains("macOS disables"), "{message}");
        // The window's own control (its close button for Close Window).
        assert!(message.contains("close button"), "{message}");
        assert!(message.contains("does not activate a background app"));
        assert!(message.contains("bring_to_front"));
        assert!(message.contains("delivery_mode:\"foreground\""));
        assert!(message.contains("A background hotkey does not help"));
        let reason = "hotkey cmd+s: Grant TextEdit access in System Settings > Privacy & Security > Automation";
        let result = structured_refusal("automation_consent_required", reason.into());
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.unwrap();
        assert_eq!(data["code"], "automation_consent_required");
        assert_eq!(data["effect"], "refused");
        assert_eq!(data["refusal"]["code"], "automation_consent_required");
        assert_eq!(data["refusal"]["message"], reason);
    }

    #[test]
    fn path_normalization_rejects_empty_segments() {
        assert_eq!(
            normalized_path(vec![" Window ".into(), " Left ".into()]).unwrap(),
            vec!["Window", "Left"]
        );
        assert!(normalized_path(vec!["Window".into(), "  ".into()]).is_err());
    }

    fn text_of(result: &ToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|c| match c {
                cua_driver_core::protocol::Content::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_save_is_refused_only_when_it_never_ran() {
        use crate::apple_events::{SaveFailure, SaveStage, ScriptRefusal};
        let path = vec!["File".to_owned(), "Save".to_owned()];
        let failure = |code, stage| SaveFailure {
            refusal: ScriptRefusal {
                code,
                reason: "reason".into(),
            },
            stage,
        };
        // Automation denied before any event: nothing sent.
        let refused = save_failure_result(
            "",
            &path,
            "Save is disabled",
            "TextEdit",
            failure("automation_denied", SaveStage::NotSent),
            false,
        );
        let structured = refused.structured_content.expect("structured");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
        // A script-level denial can be the modified-flag readback after the
        // save was accepted: the save may have run.
        let maybe = save_failure_result(
            "",
            &path,
            "Save is disabled",
            "TextEdit",
            failure("automation_denied", SaveStage::MaybeSent),
            false,
        );
        let text = text_of(&maybe);
        let structured = maybe.structured_content.expect("structured");
        assert_eq!(structured["effect"], "unverifiable");
        assert!(structured.get("dispatched").is_none(), "{structured}");
        assert!(text.contains("May have sent File > Save"), "{text}");
        assert!(!text.contains("Nothing was saved"), "{text}");
        // Accepted but still dirty: sent, outcome unknown.
        let sent = save_failure_result(
            "",
            &path,
            "Save is disabled",
            "TextEdit",
            failure("save_unconfirmed", SaveStage::Sent),
            false,
        );
        let structured = sent.structured_content.expect("structured");
        assert_eq!(structured["effect"], "unverifiable");
        assert_eq!(structured["dispatched"], true);
        // Missing Automation consent: nothing was scripted, and the refusal
        // names consent instead of a disabled background item.
        let consent = save_failure_result(
            "",
            &path,
            "Save is disabled",
            "TextEdit",
            failure("automation_consent_required", SaveStage::NotSent),
            false,
        );
        assert_eq!(consent.is_error, Some(true));
        let structured = consent.structured_content.expect("structured");
        assert_eq!(structured["code"], "automation_consent_required");
        assert_eq!(structured["refusal"]["code"], "automation_consent_required");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
    }

    #[test]
    fn a_task_that_ended_without_a_result_may_or_may_not_have_sent() {
        let path = vec!["Edit".to_owned(), "Select All".to_owned()];
        let result = uncertain_dispatch(
            "",
            &path,
            "the background press task ended without a result (panic)",
            Dispatch::Possible,
            ActionTransport::MacosAxAction,
        );
        let text = text_of(&result);
        assert!(
            text.starts_with("May have sent Edit > Select All"),
            "{text}"
        );
        let record = result.action_record.clone();
        let structured = result.structured_content.expect("structured");
        assert_eq!(structured["effect"], "unverifiable");
        assert!(structured.get("dispatched").is_none(), "{structured}");
        // The public result claims neither a delivery mode nor evidence.
        let public = serde_json::to_value(
            record
                .as_ref()
                .expect("record")
                .public_result()
                .expect("valid record"),
        )
        .unwrap();
        assert_eq!(public["effect"], "unverifiable", "{public}");
        assert_eq!(public["delivery"]["mode"], "unknown", "{public}");
        assert!(
            public.get("evidence").is_none_or(|e| e.is_null()),
            "{public}"
        );
    }

    #[test]
    fn an_ax_error_after_the_final_action_is_sent_is_not_a_refusal() {
        // A fake dispatch: the action reports an error but may have run.
        let mut sent = 0;
        let outcome = dispatch_final_item(
            || {
                sent += 1;
                -25204 // kAXErrorCannotComplete (a messaging timeout)
            },
            false,
        );
        assert_eq!(sent, 1);
        let Err(BackgroundPressError::SentWithError(error)) = outcome else {
            panic!("expected SentWithError, got {outcome:?}");
        };
        assert!(error.contains("-25204"), "{error}");
        assert!(matches!(
            dispatch_final_item(|| kAXErrorSuccess, true),
            Ok(PressedItem { is_save: true, .. })
        ));

        let path = vec!["Edit".to_owned(), "Select All".to_owned()];
        let result = uncertain_dispatch(
            &MenuRequest::KeyEquivalent("cmd+a".into()).preface(&path),
            &path,
            &error,
            Dispatch::Sent,
            ActionTransport::MacosAxAction,
        );
        assert_ne!(result.is_error, Some(true));
        let structured = result.structured_content.clone().expect("structured");
        assert_eq!(structured["effect"], "unverifiable");
        assert_eq!(structured["dispatched"], true);
        assert_ne!(structured["status"], "refused");
        assert_eq!(
            result.action_record.as_ref().expect("record").effect,
            ActionEffect::Unverifiable
        );
        // press_key and hotkey pass it through unchanged: it is not a
        // background_unavailable refusal.
        let passed = super::super::hotkey::menu_refusal_without_keys(result);
        let text = text_of(&passed);
        let structured = passed.structured_content.expect("structured");
        assert_eq!(structured["effect"], "unverifiable");
        assert!(structured.get("keys_sent").is_none());
        assert!(text.contains("may have run"), "{text}");
        assert!(text.contains("Edit > Select All"), "{text}");
    }

    #[test]
    fn action_selection_is_explicit_and_ordered() {
        let actions = vec!["AXShowMenu".into(), "AXPress".into()];
        assert_eq!(choose_action(&actions, false), Some("AXPress"));
        assert_eq!(choose_action(&actions, true), Some("AXPress"));
        assert_eq!(choose_action(&["AXShowMenu".into()], true), None);
    }

    #[test]
    fn a_failed_path_says_whether_its_menu_was_closed() {
        let error = || "invoke_menu: path segment 1 was not found".to_owned();
        assert_eq!(
            failure_after_press(error(), "File", Some(true)),
            "invoke_menu: path segment 1 was not found. No menu window this call opened is still on screen."
        );
        for unconfirmed in [Some(false), None] {
            assert!(failure_after_press(error(), "File", unconfirmed)
                .ends_with("The File menu this call opened may still be open: press escape on the window before other input."));
        }
    }

    #[test]
    fn segments_match_exactly_then_ignoring_case() {
        let titles: Vec<String> = ["To Next Sheet", "To Previous Sheet", "", "Go to Sheet..."]
            .map(String::from)
            .to_vec();
        assert_eq!(pick_title(&titles, "To Next Sheet"), TitleMatch::One(0));
        assert_eq!(pick_title(&titles, "to next sheet"), TitleMatch::One(0));
        assert_eq!(pick_title(&titles, "Go to Sheet…"), TitleMatch::One(3));
        assert_eq!(pick_title(&titles, "Next Sheet"), TitleMatch::None);
        let twins: Vec<String> = ["Copy", "copy"].map(String::from).to_vec();
        assert_eq!(pick_title(&twins, "Copy"), TitleMatch::One(0));
        assert_eq!(pick_title(&twins, "COPY"), TitleMatch::Ambiguous);
    }

    #[test]
    fn a_missed_segment_lists_the_items_at_its_level() {
        let path: Vec<String> = ["Sheet", "Navigate", "Next Sheet"]
            .map(String::from)
            .to_vec();
        let titles: Vec<String> = ["To Next Sheet", "", "To Previous Sheet"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            missing_segment_error(2, &path, &titles),
            "invoke_menu: path segment 2 \"Next Sheet\" was not found under \"Sheet > Navigate\". Items there: \"To Next Sheet\", \"To Previous Sheet\""
        );
        assert!(missing_segment_error(0, &path, &["File".into()]).contains("in the menu bar"));
        assert!(missing_segment_error(1, &path, &[]).contains("lists no titled items"));
        let many: Vec<String> = (0..45).map(|i| format!("Item {i}")).collect();
        assert!(missing_segment_error(1, &path, &many).ends_with("and 5 more"));
    }

    #[test]
    fn three_periods_match_the_ellipsis_in_menu_titles() {
        assert_eq!(
            menu_title_key(" Save As... "),
            menu_title_key("Save As\u{2026}")
        );
        assert_eq!(menu_title_key("Save As..."), menu_title_key("Save As..."));
        assert_ne!(menu_title_key("Save As"), menu_title_key("Save As\u{2026}"));
        assert_ne!(
            menu_title_key("save as..."),
            menu_title_key("Save As\u{2026}")
        );
    }

    #[test]
    fn menu_focus_requires_the_exact_frontmost_app_and_window() {
        assert!(exact_window_is_ready(Some(7), 7, Some(42), 42));
        assert!(!exact_window_is_ready(Some(8), 7, Some(42), 42));
        assert!(!exact_window_is_ready(Some(7), 7, Some(41), 42));
        assert!(!exact_window_is_ready(Some(7), 7, None, 42));
    }

    #[test]
    fn a_dispatched_command_keeps_its_window_key_within_the_app() {
        // Another app was in front: it comes back, dispatched or not.
        assert!(restores_prior_window(8, Some(5), 7, 42, true));
        assert!(restores_prior_window(8, None, 7, 42, false));
        // A sibling window of the target app was key: it stays behind once
        // the command was dispatched, and comes back after a refusal.
        assert!(!restores_prior_window(7, Some(41), 7, 42, true));
        assert!(restores_prior_window(7, Some(41), 7, 42, false));
        // The requested window was already key: nothing to put back.
        assert!(!restores_prior_window(7, Some(42), 7, 42, false));
    }

    fn workspace_frontmost_must_not_be_read() -> Option<i32> {
        panic!("stale workspace state must not be consulted");
    }

    #[test]
    fn windowserver_mismatch_never_falls_back_to_stale_workspace_state() {
        assert_eq!(
            select_frontmost_pid(Some(true), workspace_frontmost_must_not_be_read, 7),
            Some(7)
        );
        assert_eq!(
            select_frontmost_pid(Some(false), workspace_frontmost_must_not_be_read, 7),
            None
        );
        assert_eq!(select_frontmost_pid(None, || Some(8), 7), Some(8));
        assert_eq!(select_frontmost_pid(None, || None, 7), None);
    }

    struct ValidationResultProbe {
        def: ToolDef,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        fail_validation: bool,
    }

    #[async_trait]
    impl Tool for ValidationResultProbe {
        fn def(&self) -> &ToolDef {
            &self.def
        }

        async fn invoke(&self, _args: Value) -> ToolResult {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail_validation {
                menu_validation_failure(
                    "",
                    &["Edit".into(), "Select All".into()],
                    "still disabled",
                    Dispatch::Sent,
                )
            } else {
                ToolResult::text("dependent action ran")
            }
        }
    }

    #[tokio::test]
    async fn validation_error_survives_direct_dispatch_and_stops_batch_steps() {
        use cua_driver_core::{
            authorization::PermissionMode,
            session_authorization::{SessionAuthorizationRegistry, SessionModeCeiling},
            tool::ToolRegistry,
        };
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let calls = std::collections::HashMap::from([
            ("invoke_menu", Arc::new(AtomicUsize::new(0))),
            ("press_key", Arc::new(AtomicUsize::new(0))),
            ("type_text", Arc::new(AtomicUsize::new(0))),
        ]);
        let mut registry = ToolRegistry::new();
        for (name, fail_validation) in [
            ("invoke_menu", true),
            ("press_key", true),
            ("type_text", false),
        ] {
            registry.register(Box::new(ValidationResultProbe {
                def: ToolDef {
                    name: name.into(),
                    description: "validation result probe".into(),
                    input_schema: serde_json::json!({
                        "type": "object",
                        "additionalProperties": true
                    }),
                    read_only: false,
                    destructive: false,
                    idempotent: false,
                    open_world: false,
                },
                calls: calls[name].clone(),
                fail_validation,
            }));
        }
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

        let direct = registry
            .invoke_with_context(
                "invoke_menu",
                serde_json::json!({
                    "pid": 42,
                    "window_id": 7,
                    "path": ["Edit", "Select All"]
                }),
                context.clone(),
            )
            .await;
        assert_eq!(direct.is_error, Some(true));
        let structured = direct.structured_content.expect("direct structured");
        assert_eq!(structured["code"], "menu_validation_unconfirmed");
        assert_eq!(structured["menu_action_dispatched"], false);
        assert_eq!(structured["validation_events_sent"], true);

        let batch = registry
            .invoke_with_context(
                "run_steps",
                serde_json::json!({"steps": [
                    {"tool": "press_key", "args": {"pid": 42, "key": "a", "modifiers": ["cmd"]}},
                    {"tool": "type_text", "args": {"pid": 42, "text": "must not run"}}
                ]}),
                context,
            )
            .await;
        let structured = batch.structured_content.expect("batch structured");
        assert_eq!(structured["ok"], false);
        assert_eq!(structured["executed"], 1);
        assert_eq!(structured["failed_step"], 0);
        assert_eq!(calls["invoke_menu"].load(Ordering::SeqCst), 1);
        assert_eq!(calls["press_key"].load(Ordering::SeqCst), 1);
        assert_eq!(calls["type_text"].load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn invoke_menu_refuses_when_screen_is_locked() {
        let _locked = crate::lockscreen::fixture::ScreenLocked::start();
        let result = InvokeMenuTool
            .invoke(serde_json::json!({
                "pid": 12345,
                "window_id": 1,
                "path": ["File", "Save"]
            }))
            .await;
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], crate::lockscreen::SCREEN_LOCKED_CODE);
        assert_eq!(structured["effect_started"], false);
    }

    #[test]
    fn window_control_fallback_matches_only_exact_close_and_minimize_commands() {
        let path = |a: &str, b: &str| vec![a.to_owned(), b.to_owned()];
        for (p, expected) in [
            (path("File", "Close"), Some(WindowControlFallback::Close)),
            (
                path("File", "Close Window"),
                Some(WindowControlFallback::Close),
            ),
            (path("Window", "Close"), Some(WindowControlFallback::Close)),
            (path("파일", "닫기"), Some(WindowControlFallback::Close)),
            (
                path("Window", "Minimize"),
                Some(WindowControlFallback::Minimize),
            ),
            (
                path("Window", "Minimize Window"),
                Some(WindowControlFallback::Minimize),
            ),
            (path("윈도우", "최소화"), Some(WindowControlFallback::Minimize)),
            (path("File", "Save"), None),
            (path("Edit", "Copy"), None),
            (path("Window", "Zoom"), None),
            (path("File", "Close All"), None),
        ] {
            assert_eq!(
                window_control_fallback_for_menu(&p, &MenuRequest::Path),
                expected,
                "path={p:?}"
            );
        }
        assert_eq!(
            window_control_fallback_for_menu(
                &path("File", "Close"),
                &MenuRequest::KeyEquivalent("cmd+w".into())
            ),
            Some(WindowControlFallback::Close)
        );
        assert_eq!(
            window_control_fallback_for_menu(
                &path("Window", "Minimize"),
                &MenuRequest::KeyEquivalent("Super_L+m".into())
            ),
            Some(WindowControlFallback::Minimize)
        );
        assert_eq!(
            window_control_fallback_for_menu(
                &path("File", "Close All"),
                &MenuRequest::KeyEquivalent("cmd+shift+w".into())
            ),
            None
        );
        assert_eq!(
            window_control_fallback_for_menu(
                &path("KakaoTalk", "Quit"),
                &MenuRequest::KeyEquivalent("cmd+q".into())
            ),
            None
        );

        // Off-Space windows must skip window-control fallback completely.
        assert_eq!(
            should_attempt_window_control_fallback(Some(WindowControlFallback::Close), true),
            None
        );
        assert_eq!(
            should_attempt_window_control_fallback(Some(WindowControlFallback::Minimize), true),
            None
        );
        assert_eq!(
            should_attempt_window_control_fallback(Some(WindowControlFallback::Close), false),
            Some(WindowControlFallback::Close)
        );

        // Dispatch honesty: `NotAttempted` preserves the original refusal
        // (`dispatched: false`, `effect: "refused"`), whereas
        // `DispatchedUnconfirmed` MUST emit `unverifiable` (`dispatched: true`),
        // never `dispatched: false` / `effect: "refused"`.
        let close_path = path("File", "Close");
        let not_attempted = resolve_window_control_fallback_outcome(
            Ok(WindowControlFallbackOutcome::NotAttempted),
            "",
            &close_path,
            || background_unavailable("menu disabled".into(), false),
        );
        let na_data = not_attempted.structured_content.expect("structured");
        assert_eq!(na_data["effect"], "refused");
        assert_eq!(na_data["dispatched"], false);

        let unconfirmed = resolve_window_control_fallback_outcome(
            Ok(WindowControlFallbackOutcome::DispatchedUnconfirmed {
                detail: "unsaved-changes sheet opened".into(),
            }),
            "",
            &close_path,
            || background_unavailable("menu disabled".into(), false),
        );
        let unc_data = unconfirmed.structured_content.expect("structured");
        assert_eq!(unc_data["status"], "unverifiable");
        assert_eq!(unc_data["effect"], "unverifiable");
        assert_eq!(unc_data["dispatched"], true);
        assert_ne!(unc_data["effect"], "refused");

        let join_err = resolve_window_control_fallback_outcome(
            Err("worker cancelled".into()),
            "",
            &close_path,
            || background_unavailable("menu disabled".into(), false),
        );
        let join_data = join_err.structured_content.expect("structured");
        assert_eq!(join_data["status"], "unverifiable");
        assert_eq!(join_data["effect"], "unverifiable");
        assert!(join_data.get("dispatched").is_none());
    }
}
