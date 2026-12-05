// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background mouse event synthesis via SLEventPostToPid (SkyLight SPI),
//! with fallback to the public CGEvent::post_to_pid for older OS releases.
//!
//! SLEventPostToPid goes through the IOHIDPostEvent path which:
//! - Triggers CGSTickleActivityMonitor (required for Catalyst / Chromium)
//! - Reaches Mac Catalyst windows that CGEventPostToPid misses
//!
//! Mouse events do NOT attach the SLSEventAuthenticationMessage envelope
//! (Swift reference: `attachAuthMessage: false`) — the auth envelope routes
//! events through a direct Mach delivery path that bypasses
//! cgAnnotatedSessionEventTap, which Chromium's window handler subscribes to.

use core_graphics::{
    event::{CGEvent, CGEventFlags, CGEventType, CGMouseButton},
    event_source::{CGEventSource, CGEventSourceStateID},
    geometry::CGPoint,
};
use cua_driver_core::security_prompt::PromptInput;
use foreign_types::ForeignType;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MousePostMode {
    /// Post the same event through SkyLight and again through the public API.
    /// An AppKit target receives both copies, so one logical event arrives
    /// twice. Kept only until the remaining callers move to
    /// [`MousePostMode::SkyLightPreferred`].
    Both,
    /// Post each event exactly once: through SkyLight `SLEventPostToPid`, or
    /// through the public `CGEvent::post_to_pid` only when the SPI is absent.
    SkyLightPreferred,
    PublicOnly,
    HidOnly,
}

/// The transport an event is handed to. [`post_route`] decides it from the
/// post mode, so the "how many times is this event delivered" question has one
/// answer that unit tests can check without a window server.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PostRoute {
    SkyLight,
    PublicPid,
    Hid,
    /// Legacy duplicate delivery: SkyLight, then the public API.
    SkyLightAndPublic,
}

fn post_route(mode: MousePostMode, skylight_available: bool) -> PostRoute {
    match mode {
        MousePostMode::Both => PostRoute::SkyLightAndPublic,
        MousePostMode::SkyLightPreferred if skylight_available => PostRoute::SkyLight,
        MousePostMode::SkyLightPreferred | MousePostMode::PublicOnly => PostRoute::PublicPid,
        MousePostMode::HidOnly => PostRoute::Hid,
    }
}

fn skylight_available() -> bool {
    #[cfg(test)]
    if let Some(available) = post_sink::skylight_override() {
        return available;
    }
    crate::input::skylight::is_available()
}

/// Hand one stamped event to its transport.
fn dispatch_mouse_event(route: PostRoute, pid: i32, event: &CGEvent) {
    super::tag_synthetic_event(event);
    #[cfg(test)]
    if post_sink::record(route, event) {
        return;
    }
    let event_ptr = event.as_ptr() as *mut std::ffi::c_void;
    match route {
        PostRoute::SkyLight => {
            crate::input::skylight::post_to_pid(pid as libc::pid_t, event_ptr, false);
        }
        PostRoute::PublicPid => event.post_to_pid(pid as libc::pid_t),
        PostRoute::Hid => {
            super::hid_history::post(|| event.post(core_graphics::event::CGEventTapLocation::HID))
        }
        PostRoute::SkyLightAndPublic => {
            crate::input::skylight::post_to_pid(pid as libc::pid_t, event_ptr, false);
            event.post_to_pid(pid as libc::pid_t);
        }
    }
}

/// The check a caller runs right before the first target click failed. The
/// events before it (the pointer move, and the off-screen primer pair on the
/// background route) were already handed to the transport; no target click
/// was.
#[derive(Debug)]
pub struct TargetCheckFailed {
    pub events_sent: usize,
    pub source: anyhow::Error,
}

impl std::fmt::Display for TargetCheckFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "target check before the clicks failed after {} event(s): {}",
            self.events_sent, self.source
        )
    }
}

impl std::error::Error for TargetCheckFailed {}

fn no_target_check() -> anyhow::Result<()> {
    Ok(())
}

fn check_before_target(
    before_target: &mut dyn FnMut() -> anyhow::Result<()>,
    events_sent: usize,
) -> anyhow::Result<()> {
    before_target().map_err(|source| {
        TargetCheckFailed {
            events_sent,
            source,
        }
        .into()
    })
}

/// Move the hardware cursor to `point`.
fn warp_cursor(point: CGPoint) -> Result<(), core_graphics::base::CGError> {
    #[cfg(test)]
    if post_sink::record_warp(point) {
        return Ok(());
    }
    core_graphics::display::CGDisplay::warp_mouse_cursor_position(point)
}

#[derive(Clone, Copy)]
pub enum WindowClickDelivery {
    Background,
    Foreground,
}

impl WindowClickDelivery {
    pub fn from_foreground(foreground: bool) -> Self {
        if foreground {
            Self::Foreground
        } else {
            Self::Background
        }
    }
}

/// Write exactly `flags` on a posted mouse event. An event made from the
/// HID-state source otherwise keeps whatever modifiers the HID state holds,
/// so a held or stuck Control would turn a background click into a
/// Control-click (a context menu instead of a click).
fn set_explicit_flags(event: &CGEvent, flags: CGEventFlags) {
    event.set_flags(flags);
    super::tag_synthetic_event(event);
}

/// Left-click at `(x, y)` screen coordinates, posted to `pid`.
///
/// Window-local coordinates for backgrounded targets: if `window_local` is
/// `Some((wx, wy))`, stamps a window-local point via `CGEventSetWindowLocation`
/// SPI so WindowServer's hit-test uses the local point directly.
pub fn click_at_xy(
    pid: i32,
    x: f64,
    y: f64,
    count: usize,
    modifiers: &[&str],
) -> anyhow::Result<()> {
    click_at_xy_inner(
        pid,
        (x, y),
        None,
        None,
        count,
        modifiers,
        MousePostMode::Both,
        &mut no_target_check,
    )
}

/// Screen-absolute click posted to the GLOBAL HID tap (`CGEventTapLocation::HID`),
/// NOT routed to any pid — the OS delivers it to whichever window owns the
/// screen point, the macOS analogue of Windows' `WindowFromPoint` + `SendInput`
/// desktop-scope click. This backs the `capture_scope="desktop"`, window-less
/// (no pid/window_id) branch of the `click` tool: the agent has located the
/// target by vision in `get_desktop_state` and clicks true screen pixels.
///
/// Unlike the pid-routed `click_at_xy`, this honors the real foreground/Z order
/// (it lands on whatever is visually on top at the point) — exactly the
/// foreground, vision-driven model that complements the background contract.
pub fn click_at_xy_desktop(
    prompt: PromptInput,
    x: f64,
    y: f64,
    count: usize,
    button: &str,
) -> anyhow::Result<()> {
    click_at_xy_desktop_inner(
        prompt,
        x,
        y,
        count,
        button,
        &[],
        false,
        &mut no_target_check,
    )
}

/// Global HID click with physical modifier transitions. The caller must guard
/// the exact foreground window because this transport has no pid addressing.
pub fn click_at_xy_desktop_with_modifiers(
    prompt: PromptInput,
    x: f64,
    y: f64,
    count: usize,
    button: &str,
    modifiers: &[&str],
) -> anyhow::Result<()> {
    click_at_xy_desktop_inner(
        prompt,
        x,
        y,
        count,
        button,
        modifiers,
        false,
        &mut no_target_check,
    )
}

/// Global HID modifier click that restores the user's hardware cursor after
/// the event pair has been queued.
pub fn click_at_xy_desktop_with_modifiers_preserving_cursor(
    prompt: PromptInput,
    x: f64,
    y: f64,
    count: usize,
    button: &str,
    modifiers: &[&str],
) -> anyhow::Result<()> {
    click_at_xy_desktop_inner(
        prompt,
        x,
        y,
        count,
        button,
        modifiers,
        true,
        &mut no_target_check,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn click_at_xy_desktop_with_modifiers_preserving_cursor_checked(
    prompt: PromptInput,
    x: f64,
    y: f64,
    count: usize,
    button: &str,
    modifiers: &[&str],
    before_target: &mut dyn FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    click_at_xy_desktop_inner(prompt, x, y, count, button, modifiers, true, before_target)
}

#[allow(clippy::too_many_arguments)]
fn click_at_xy_desktop_inner(
    prompt: PromptInput,
    x: f64,
    y: f64,
    count: usize,
    button: &str,
    modifiers: &[&str],
    preserve_cursor: bool,
    before_target: &mut dyn FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    crate::security_prompt::refuse_point(prompt, x, y)?;
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| anyhow::anyhow!("CGEventSource::new failed"))?;
    let prior = if preserve_cursor {
        Some(
            CGEvent::new(source.clone())
                .map_err(|_| anyhow::anyhow!("CGEvent::new failed"))?
                .location(),
        )
    } else {
        None
    };
    let point = CGPoint::new(x, y);
    let (down_ty, up_ty, btn) = match button {
        "right" => (
            CGEventType::RightMouseDown,
            CGEventType::RightMouseUp,
            CGMouseButton::Right,
        ),
        "middle" => (
            CGEventType::OtherMouseDown,
            CGEventType::OtherMouseUp,
            CGMouseButton::Center,
        ),
        _ => (
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseUp,
            CGMouseButton::Left,
        ),
    };
    // Warp the REAL cursor to the point first (the macOS peer of Linux XTest's
    // pointer warp). A synthetic MouseMoved event does not relocate the hardware
    // cursor, and AppKit hit-tests some clicks against the actual cursor
    // position, so without the warp the down/up can miss the target. Desktop
    // scope is the foreground modality, so moving the visible cursor is expected.
    let _ = warp_cursor(point);
    // Re-couple cursor + mouse-delta so the synthesized click hit-tests at the
    // warped point, not the pre-warp one.
    unsafe { CGAssociateMouseAndMouseCursorPosition(true) };
    std::thread::sleep(std::time::Duration::from_millis(40));
    let result = super::keyboard::with_global_modifier_keys(modifiers, |flags| {
        if !modifiers.is_empty() {
            // Prime AppKit's cursor-tracking state after the physical modifiers
            // are down so the modified mouseDown preserves the existing
            // selection. Leave ordinary clicks on their established event path.
            let moved = CGEvent::new_mouse_event(
                source.clone(),
                CGEventType::MouseMoved,
                point,
                CGMouseButton::Left,
            )
            .map_err(|_| anyhow::anyhow!("CGEvent::new_mouse_event(move) failed"))?;
            moved.set_flags(flags);
            dispatch_mouse_event(PostRoute::Hid, 0, &moved);
            std::thread::sleep(cua_driver_core::input_pacing::mouse_primer_settle());
        }

        // Build every down/up pair before the first is posted, so no failure
        // can follow a delivered mouse-down.
        let event = |ty, click_state: usize| -> anyhow::Result<CGEvent> {
            let event = CGEvent::new_mouse_event(source.clone(), ty, point, btn)
                .map_err(|_| anyhow::anyhow!("CGEvent::new_mouse_event failed"))?;
            event.set_flags(flags);
            super::tag_synthetic_event(&event);
            event.set_integer_value_field(
                core_graphics::event::EventField::MOUSE_EVENT_CLICK_STATE,
                click_state as i64,
            );
            Ok(event)
        };
        let pairs = (1..=count.max(1))
            .map(|state| Ok((event(down_ty, state)?, event(up_ty, state)?)))
            .collect::<anyhow::Result<Vec<_>>>()?;
        // Cursor warp and modifier preparation may already have affected the
        // desktop even when no mouse-down has been posted.
        check_before_target(before_target, 1)?;
        for (down, up) in pairs {
            dispatch_mouse_event(PostRoute::Hid, 0, &down);
            std::thread::sleep(cua_driver_core::input_pacing::click_gap());
            dispatch_mouse_event(PostRoute::Hid, 0, &up);
            if count > 1 {
                std::thread::sleep(cua_driver_core::input_pacing::multi_click_gap());
            }
        }
        Ok(())
    });

    // Let AppKit consume the up event before the pointer is restored. The
    // exact foreground guard remains active around this entire helper.
    std::thread::sleep(std::time::Duration::from_millis(40));
    if let Some(prior) = prior {
        let _ = warp_cursor(prior);
        unsafe { CGAssociateMouseAndMouseCursorPosition(true) };
    }
    result
}

/// Move the real hardware cursor to a logical desktop point.
///
/// A warp alone posts no mouse event. AppKit then only re-evaluates tracking
/// areas when the pointer crosses into a different window, so a second warp
/// inside the same window never fires `mouseEntered`/`mouseMoved`, and
/// hover-revealed controls stay hidden. Follow the warp with a `MouseMoved`
/// at the same point through the HID tap, as a physical mouse would.
pub fn move_cursor_desktop(x: f64, y: f64) -> anyhow::Result<()> {
    let point = CGPoint::new(x, y);
    warp_cursor(point)
        .map_err(|error| anyhow::anyhow!("CGWarpMouseCursorPosition failed: {error:?}"))?;
    unsafe { CGAssociateMouseAndMouseCursorPosition(true) };
    // Let WindowServer settle the warp first: a move posted in the same
    // instant was occasionally dropped (1 of 5 in the VM check). A second
    // move a moment later is harmless when the first one landed.
    for _ in 0..2 {
        std::thread::sleep(std::time::Duration::from_millis(15));
        post_pointer_moved(point)?;
    }
    Ok(())
}

/// Post one `MouseMoved` at `point` through the global HID tap, so AppKit
/// re-evaluates tracking areas under the (already warped) pointer.
fn post_pointer_moved(point: CGPoint) -> anyhow::Result<()> {
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| anyhow::anyhow!("CGEventSource::new failed"))?;
    let moved =
        CGEvent::new_mouse_event(source, CGEventType::MouseMoved, point, CGMouseButton::Left)
            .map_err(|_| anyhow::anyhow!("CGEvent::new_mouse_event(move) failed"))?;
    dispatch_mouse_event(PostRoute::Hid, 0, &moved);
    Ok(())
}

/// Scroll the foreground desktop surface at a logical screen point through the
/// global HID queue. Mirrors computer-server's pynput wheel behavior while
/// preserving cua-driver's explicit direction/amount contract.
pub fn scroll_wheel_desktop(
    prompt: PromptInput,
    x: f64,
    y: f64,
    delta_y_per_tick: i32,
    delta_x_per_tick: i32,
    ticks: usize,
) -> anyhow::Result<()> {
    use core_graphics::event::ScrollEventUnit;

    crate::security_prompt::refuse_point(prompt, x, y)?;
    let run = super::escape_abort::ForegroundRun::new();
    if run.aborted() {
        return Err(anyhow::Error::new(super::escape_abort::StrokeAborted {
            inserted: 0,
            released: Vec::new(),
        }));
    }
    move_cursor_desktop(x, y)?;
    if !run.sleep(std::time::Duration::from_millis(40)) {
        return Err(anyhow::Error::new(super::escape_abort::StrokeAborted {
            inserted: 0,
            released: Vec::new(),
        }));
    }
    for idx in 0..ticks.max(1) {
        if run.aborted() {
            return Err(anyhow::Error::new(super::escape_abort::StrokeAborted {
                inserted: idx,
                released: Vec::new(),
            }));
        }
        // AppKit does not reliably consume synthetic LINE-unit events posted
        // through the global HID queue. pynput's proven macOS desktop path uses
        // PIXEL units, a null source, and scales each logical wheel notch to ten
        // pixels. Keep that exact controller convention instead of attaching
        // synthetic source state unrelated to the physical pointer we warped.
        let wheel_y = (delta_y_per_tick / 12).clamp(-100, 100);
        let wheel_x = (delta_x_per_tick / 12).clamp(-100, 100);
        let event_ref = unsafe {
            CGEventCreateScrollWheelEvent2(
                std::ptr::null_mut(),
                ScrollEventUnit::PIXEL,
                2,
                wheel_y,
                wheel_x,
                0,
            )
        };
        if event_ref.is_null() {
            return Err(anyhow::anyhow!("CGEventCreateScrollWheelEvent2 failed"));
        }
        let event = unsafe { CGEvent::from_ptr(event_ref) };
        dispatch_mouse_event(PostRoute::Hid, 0, &event);
        if !run.sleep(std::time::Duration::from_millis(30)) {
            return Err(anyhow::Error::new(super::escape_abort::StrokeAborted {
                inserted: idx + 1,
                released: Vec::new(),
            }));
        }
    }
    Ok(())
}

/// Click one exact desktop point, then restore the user's cursor position.
///
/// This is intentionally narrower than the public desktop click path. It is
/// used only by approved, bounded setup flows after an accessibility element
/// has proven the exact target point and window.
pub fn click_at_xy_desktop_preserving_cursor(
    prompt: PromptInput,
    x: f64,
    y: f64,
) -> anyhow::Result<()> {
    click_at_xy_desktop_inner(prompt, x, y, 1, "left", &[], true, &mut no_target_check)
}

extern "C" {
    /// Quartz's non-variadic scroll-event constructor. The public desktop
    /// path intentionally passes a null source to match real mouse-controller
    /// libraries such as pynput.
    fn CGEventCreateScrollWheelEvent2(
        source: core_graphics::sys::CGEventSourceRef,
        units: core_graphics::event::CGScrollEventUnit,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> core_graphics::sys::CGEventRef;

    /// Reconnect the mouse-delta stream to the (just-warped) cursor position so a
    /// synthesized click hit-tests at the new location, not the pre-warp one.
    fn CGAssociateMouseAndMouseCursorPosition(connected: bool) -> i32;
}

/// Like `click_at_xy` but also targets a specific window. Foreground delivery
/// uses the supplied window-local point with one public pid post. Background
/// delivery stamps the window-local point through SkyLight, with a public
/// fallback if the symbol is unavailable.
// The flattened arguments mirror the native event fields used by existing callers.
#[allow(clippy::too_many_arguments)]
pub fn click_at_xy_with_window_local(
    pid: i32,
    x: f64,
    y: f64,
    wx: f64,
    wy: f64,
    wid: u32,
    count: usize,
    modifiers: &[&str],
    delivery: WindowClickDelivery,
) -> anyhow::Result<()> {
    click_at_xy_with_window_local_checked(
        pid,
        (x, y),
        (wx, wy),
        wid,
        count,
        modifiers,
        delivery,
        &mut no_target_check,
    )
}

/// [`click_at_xy_with_window_local`] that runs `before_target` right before
/// the first target down, after the pointer move (and the background
/// primer). When it fails, no target click is sent and the error is a
/// [`TargetCheckFailed`] counting the events already handed over.
#[allow(clippy::too_many_arguments)]
pub fn click_at_xy_with_window_local_checked(
    pid: i32,
    (x, y): (f64, f64),
    (wx, wy): (f64, f64),
    wid: u32,
    count: usize,
    modifiers: &[&str],
    delivery: WindowClickDelivery,
    before_target: &mut dyn FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    match delivery {
        WindowClickDelivery::Background => click_at_xy_chromium_checked(
            pid,
            (x, y),
            (wx, wy),
            wid,
            count,
            modifiers,
            before_target,
        ),
        WindowClickDelivery::Foreground => click_at_xy_inner(
            pid,
            (x, y),
            Some((wx, wy)),
            Some(wid),
            count,
            modifiers,
            MousePostMode::PublicOnly,
            before_target,
        ),
    }
}

/// A single left click routed like [`click_at_xy_with_window_local`] that asks
/// `still_target` once more after the cursor primers settle, right before the
/// target mouse-down. Returns `Ok(false)`, with no button event at the target
/// point, when it answers no, so a hover change during priming cannot turn the
/// click onto whatever replaced the target.
#[allow(clippy::too_many_arguments)]
pub fn click_at_xy_with_window_local_if(
    pid: i32,
    x: f64,
    y: f64,
    wx: f64,
    wy: f64,
    wid: u32,
    delivery: WindowClickDelivery,
    still_target: &dyn Fn() -> bool,
) -> anyhow::Result<bool> {
    match delivery {
        WindowClickDelivery::Background => {
            click_at_xy_chromium_if(pid, x, y, wx, wy, wid, 1, &[], still_target)
        }
        WindowClickDelivery::Foreground => click_at_xy_inner_if(
            pid,
            (x, y),
            Some((wx, wy)),
            Some(wid),
            1,
            &[],
            MousePostMode::PublicOnly,
            still_target,
        ),
    }
}

/// `screen` is the click point in screen coordinates.
#[allow(clippy::too_many_arguments)]
fn click_at_xy_inner(
    pid: i32,
    screen: (f64, f64),
    window_local: Option<(f64, f64)>,
    wid: Option<u32>,
    count: usize,
    modifiers: &[&str],
    post_mode: MousePostMode,
    before_target: &mut dyn FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    click_at_xy_inner_checked(
        pid,
        screen,
        window_local,
        wid,
        count,
        modifiers,
        post_mode,
        before_target,
        &|| true,
    )
    .map(drop)
}

#[allow(clippy::too_many_arguments)]
fn click_at_xy_inner_if(
    pid: i32,
    screen: (f64, f64),
    window_local: Option<(f64, f64)>,
    wid: Option<u32>,
    count: usize,
    modifiers: &[&str],
    post_mode: MousePostMode,
    still_target: &dyn Fn() -> bool,
) -> anyhow::Result<bool> {
    click_at_xy_inner_checked(
        pid,
        screen,
        window_local,
        wid,
        count,
        modifiers,
        post_mode,
        &mut no_target_check,
        still_target,
    )
}

#[allow(clippy::too_many_arguments)]
fn click_at_xy_inner_checked(
    pid: i32,
    screen: (f64, f64),
    window_local: Option<(f64, f64)>,
    wid: Option<u32>,
    count: usize,
    modifiers: &[&str],
    post_mode: MousePostMode,
    before_target: &mut dyn FnMut() -> anyhow::Result<()>,
    still_target: &dyn Fn() -> bool,
) -> anyhow::Result<bool> {
    let (x, y) = screen;
    use std::time::{SystemTime, UNIX_EPOCH};

    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| anyhow::anyhow!("CGEventSource::new failed"))?;
    let point = CGPoint::new(x, y);
    let flags = parse_modifier_flags(modifiers);

    // Shared click-group ID (f58) when window_id is known: keeps all pairs
    // in one gesture so WindowServer / Chromium coalesce them correctly.
    let click_group_id: Option<i64> = wid.map(|_| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as i64
    });

    super::keyboard::with_pid_modifier_keys(pid, modifiers, || {
        // Prime the target window's cursor-tracking state with a leading
        // mouseMoved so an AppKit NSButton / NSView hit-tests the down at the
        // right point. Without it the synthetic mouseDown on a backgrounded
        // AppKit control is silently ignored.
        // Build every down/up pair before anything is posted, so no failure
        // can follow a delivered mouse-down.
        let event = |ty| -> anyhow::Result<CGEvent> {
            let event = CGEvent::new_mouse_event(source.clone(), ty, point, CGMouseButton::Left)
                .map_err(|_| anyhow::anyhow!("CGEvent::new_mouse_event failed"))?;
            set_explicit_flags(&event, flags);
            Ok(event)
        };
        let pairs = (0..count)
            .map(|_| {
                Ok((
                    event(CGEventType::LeftMouseDown)?,
                    event(CGEventType::LeftMouseUp)?,
                ))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let moved = post_mouse_moved_primer(
            pid,
            &source,
            point,
            window_local,
            wid,
            click_group_id,
            post_mode,
        );
        std::thread::sleep(cua_driver_core::input_pacing::mouse_primer_settle());
        if let Err(source) = before_target() {
            return Err(TargetCheckFailed {
                events_sent: usize::from(moved),
                source,
            }
            .into());
        }
        if !still_target() {
            return Ok(false);
        }

        for (pair_index, (down, up)) in pairs.into_iter().enumerate() {
            let click_state = (pair_index + 1) as i64;

            post_mouse_event_with_mode(
                pid,
                &down,
                window_local,
                wid,
                click_group_id,
                click_state,
                0,
                3,
                post_mode,
            );
            // 28 ms down→up gap: an NSButton's mouseDown enters a modal
            // tracking loop that polls for the matching mouseUp; too tight a
            // gap can race the loop's first poll and the click is dropped.
            std::thread::sleep(cua_driver_core::input_pacing::click_gap());

            post_mouse_event_with_mode(
                pid,
                &up,
                window_local,
                wid,
                click_group_id,
                click_state,
                0,
                3,
                post_mode,
            );

            if count > 1 {
                std::thread::sleep(cua_driver_core::input_pacing::multi_click_gap());
            }
        }
        Ok(true)
    })
}

/// Prepare a raw background pixel click by making the target window AppKit-key
/// without raising or restacking it and without taking key status from the
/// user's window.
///
/// The Swift implementation ran this immediately before the stamped event
/// stream. The original Rust port retained the SkyLight primitive but omitted
/// this call while cursor-overlay repinning was incomplete. Callers should
/// re-pin their overlay after this returns, then post the click sequence.
///
/// Returns whether the private focus-without-raise recipe succeeded. Event
/// posting remains best-effort when the private APIs are unavailable.
pub fn prepare_background_pixel_click(pid: i32, wid: u32) -> bool {
    prepare_background_pixel_click_with_settle(pid, wid, true)
}

/// Prepare the pixel click tool's background left-click route without a settle delay.
pub fn prepare_background_pixel_click_fast(pid: i32, wid: u32) -> bool {
    prepare_background_pixel_click_with_settle(pid, wid, false)
}

fn prepare_background_pixel_click_with_settle(pid: i32, wid: u32, settle: bool) -> bool {
    // Post only the focus record to the target. The defocus record to the
    // current front process made the user's key window resign key, and
    // re-activating that process afterwards did not make the window key
    // again, so the user's typing was dropped until they clicked it.
    let activated =
        crate::input::skylight::activate_without_raise_with(pid as libc::pid_t, wid, false);
    if activated {
        // No hand-back follows the click: the window stays key in its app
        // until the driver lets it go (see `skylight::note_primed_key`).
        crate::input::skylight::note_primed_key(pid as libc::pid_t, wid);
    }
    // The legacy route waits for AppKit routing; the fast pixel-click route
    // posts immediately after the focus record.
    if settle {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    activated
}

/// Event kinds in the pure route plan for the Chromium-compatible background
/// left-click recipe.
///
/// The sequence stays PID/window-routed throughout. The caller must first run
/// [`prepare_background_pixel_click`] for background delivery, then re-pin any
/// cursor overlay before entering this event stream.
///  1. Stamped `mouseMoved` at target coords (f0=2, cursor-state primer).
///  2. Off-screen primer down/up at (-1, -1) (f0=1/2) — satisfies Chromium's
///     user-activation gate without hitting any DOM element.
///  3. Target down/up pair(s) at real coordinates (f0=3/3), clickState 1→N.
///
/// All events carry:
///  - f0  = gesture phase marker (move=2, primerDown=1, primerUp=2, target=3)
///  - f1  = mouseEventClickState (1 for single, 1→2 for double)
///  - f3  = 0  (left button)
///  - f7  = 3  (NSEventSubtypeTouch)
///  - f40 = target pid   (Chromium synthetic-event filter)
///  - f51 / f91 / f92 = CGWindowID (window routing)
///  - f58 = constant click-group ID across all events (gesture coalescing)
///  - `CGEventSetWindowLocation` per-event: the window-local point, as
///    WindowServer stamps a real click; the off-screen primer keeps (-1, -1)
///
/// Uses the SkyLight route required by Chromium-compatible targets, with the
/// public API only as a fallback when the private symbol is unavailable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChromiumClickEventKind {
    Move,
    Down,
    Up,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ChromiumClickRouteStep {
    kind: ChromiumClickEventKind,
    event_location: (f64, f64),
    skylight_window_location: (f64, f64),
    public_window_location: (f64, f64),
    click_state: i64,
    phase: i64,
    button_number: i64,
    subtype: i64,
    delay_after_ms: u64,
}

/// Whether the background drag stamps the window-local point as its
/// `CGEventSetWindowLocation` (macOS 27+) rather than the screen point. On
/// macOS 27 a screen-point stamp arrives as `locationInWindow == (screen_x,
/// height - screen_y)`, so the drag lands shifted by the window's origin.
///
/// A version that cannot be read stamps the window-local point: that is the
/// current-release behavior.
fn window_location_is_window_local() -> bool {
    static WINDOW_LOCAL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WINDOW_LOCAL.get_or_init(|| {
        crate::tools::macos_product_version()
            .and_then(|version| version.split('.').next()?.parse::<u32>().ok())
            .is_none_or(|major| major >= 27)
    })
}

/// Settle after the route's stamped `mouseMoved`, so the target updates its
/// cursor state before the primer (Swift `MouseInput.swift`, v0.1: "one
/// frame+ after mouseMoved"). Not bisected.
const CHROMIUM_MOVE_SETTLE_MS: u64 = 15;
/// Gap between the off-screen primer and the target pair, so Chromium sees
/// two gestures rather than one run-on (Swift `MouseInput.swift`, v0.1:
/// "≥1 frame"). The bound is one frame; this keeps Swift's margin, since it
/// was never bisected on Chrome, Electron and GPUI.
const CHROMIUM_PRIMER_GAP_MS: u64 = 100;

impl ChromiumClickRouteStep {
    /// The first button event at the target point; everything before it is the
    /// cursor primer and the off-screen activation primer.
    fn is_first_target_down(&self) -> bool {
        self.kind == ChromiumClickEventKind::Down && self.phase == 3 && self.click_state == 1
    }
}

fn chromium_click_route_plan(
    screen_x: f64,
    screen_y: f64,
    win_local_x: f64,
    win_local_y: f64,
    count: usize,
) -> Vec<ChromiumClickRouteStep> {
    let screen_target = (screen_x, screen_y);
    let local_target = (win_local_x, win_local_y);
    let off_screen = (-1.0, -1.0);
    let mut steps = vec![
        ChromiumClickRouteStep {
            kind: ChromiumClickEventKind::Move,
            event_location: screen_target,
            skylight_window_location: local_target,
            public_window_location: local_target,
            click_state: 0,
            phase: 2,
            button_number: 0,
            subtype: 3,
            delay_after_ms: CHROMIUM_MOVE_SETTLE_MS,
        },
        ChromiumClickRouteStep {
            kind: ChromiumClickEventKind::Down,
            event_location: off_screen,
            skylight_window_location: off_screen,
            public_window_location: off_screen,
            click_state: 1,
            phase: 1,
            button_number: 0,
            subtype: 3,
            delay_after_ms: 1,
        },
        ChromiumClickRouteStep {
            kind: ChromiumClickEventKind::Up,
            event_location: off_screen,
            skylight_window_location: off_screen,
            public_window_location: off_screen,
            click_state: 1,
            phase: 2,
            button_number: 0,
            subtype: 3,
            delay_after_ms: CHROMIUM_PRIMER_GAP_MS,
        },
    ];

    let click_pairs = count.clamp(1, 3);
    for pair_index in 1..=click_pairs {
        let click_state = pair_index as i64;
        steps.push(ChromiumClickRouteStep {
            kind: ChromiumClickEventKind::Down,
            event_location: screen_target,
            skylight_window_location: local_target,
            public_window_location: local_target,
            click_state,
            phase: 3,
            button_number: 0,
            subtype: 3,
            delay_after_ms: 1,
        });
        steps.push(ChromiumClickRouteStep {
            kind: ChromiumClickEventKind::Up,
            event_location: screen_target,
            skylight_window_location: local_target,
            public_window_location: local_target,
            click_state,
            phase: 3,
            button_number: 0,
            subtype: 3,
            delay_after_ms: if pair_index < click_pairs { 80 } else { 0 },
        });
    }
    steps
}

fn background_pixel_tool_route_plan(
    screen_x: f64,
    screen_y: f64,
    win_local_x: f64,
    win_local_y: f64,
    count: usize,
) -> Vec<ChromiumClickRouteStep> {
    let mut plan =
        chromium_click_route_plan(screen_x, screen_y, win_local_x, win_local_y, count);
    let pairs = count.clamp(1, 3);
    let mut finished = 0;
    for step in &mut plan {
        step.delay_after_ms = 0;
        if step.phase == 3 && step.kind == ChromiumClickEventKind::Up {
            finished += 1;
            if finished < pairs {
                step.delay_after_ms = 1;
            }
        }
    }
    plan
}

/// Post the route plan for the Chromium-compatible background left-click
/// recipe. `CGEvent::new_mouse_event` starts with the screen-space location,
/// and `CGEventSetWindowLocation` gets the window-local point on both the
/// SkyLight and the public PID route, the values a real click carries.
#[allow(clippy::too_many_arguments)]
pub fn click_at_xy_chromium(
    pid: i32,
    screen_x: f64,
    screen_y: f64,
    win_local_x: f64,
    win_local_y: f64,
    wid: u32,
    count: usize,
    modifiers: &[&str],
) -> anyhow::Result<()> {
    click_at_xy_chromium_checked(
        pid,
        (screen_x, screen_y),
        (win_local_x, win_local_y),
        wid,
        count,
        modifiers,
        &mut no_target_check,
    )
}

#[allow(clippy::too_many_arguments)]
fn click_at_xy_chromium_if(
    pid: i32,
    screen_x: f64,
    screen_y: f64,
    win_local_x: f64,
    win_local_y: f64,
    wid: u32,
    count: usize,
    modifiers: &[&str],
    still_target: &dyn Fn() -> bool,
) -> anyhow::Result<bool> {
    click_at_xy_chromium_plan(
        pid,
        (screen_x, screen_y),
        (win_local_x, win_local_y),
        wid,
        count,
        modifiers,
        &mut no_target_check,
        still_target,
        false,
    )
}

fn click_at_xy_chromium_checked(
    pid: i32,
    screen: (f64, f64),
    window_local: (f64, f64),
    wid: u32,
    count: usize,
    modifiers: &[&str],
    before_target: &mut dyn FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    click_at_xy_chromium_plan(
        pid,
        screen,
        window_local,
        wid,
        count,
        modifiers,
        before_target,
        &|| true,
        false,
    )
    .map(drop)
}

/// The click tool's window-addressed background left-click route.
#[allow(clippy::too_many_arguments)]
pub fn click_background_pixel_fast(
    pid: i32,
    screen: (f64, f64),
    window_local: (f64, f64),
    wid: u32,
    count: usize,
    modifiers: &[&str],
    before_target: &mut dyn FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    click_at_xy_chromium_plan(
        pid,
        screen,
        window_local,
        wid,
        count,
        modifiers,
        before_target,
        &|| true,
        true,
    )
    .map(drop)
}

#[allow(clippy::too_many_arguments)]
fn click_at_xy_chromium_plan(
    pid: i32,
    screen: (f64, f64),
    window_local: (f64, f64),
    wid: u32,
    count: usize,
    modifiers: &[&str],
    before_target: &mut dyn FnMut() -> anyhow::Result<()>,
    still_target: &dyn Fn() -> bool,
    fast: bool,
) -> anyhow::Result<bool> {
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| anyhow::anyhow!("CGEventSource::new failed"))?;
    click_at_xy_chromium_with(
        pid,
        screen,
        window_local,
        wid,
        count,
        modifiers,
        before_target,
        still_target,
        fast,
        &mut std::thread::sleep,
        |event_type, location| {
            CGEvent::new_mouse_event(
                source.clone(),
                event_type,
                CGPoint::new(location.0, location.1),
                CGMouseButton::Left,
            )
            .map_err(|_| ())
        },
    )
}

/// [`click_at_xy_chromium`] with the event factory passed in. Every event of
/// the route plan is created and stamped before the first is posted, so a
/// factory failure hands nothing to the transport (posting itself cannot
/// fail). `before_target` and `still_target` run right before the first
/// target down.
#[allow(clippy::too_many_arguments)]
fn click_at_xy_chromium_with(
    pid: i32,
    (screen_x, screen_y): (f64, f64),
    (win_local_x, win_local_y): (f64, f64),
    wid: u32,
    count: usize,
    modifiers: &[&str],
    before_target: &mut dyn FnMut() -> anyhow::Result<()>,
    still_target: &dyn Fn() -> bool,
    fast: bool,
    sleep: &mut dyn FnMut(std::time::Duration),
    mut make_event: impl FnMut(CGEventType, (f64, f64)) -> Result<CGEvent, ()>,
) -> anyhow::Result<bool> {
    use std::time::{SystemTime, UNIX_EPOCH};

    let route_plan = if fast {
        background_pixel_tool_route_plan(screen_x, screen_y, win_local_x, win_local_y, count)
    } else {
        chromium_click_route_plan(screen_x, screen_y, win_local_x, win_local_y, count)
    };
    let flags = parse_modifier_flags(modifiers);
    let window_id = wid as i64;

    // All events share the same click-group ID so WindowServer / Chromium
    // treat the sequence as one gesture (Swift: field 58).
    let click_group_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as i64;

    // Stamp required fields onto a CGEvent.  All captured values are Copy so
    // this closure is Fn (callable multiple times).
    let stamp = |event: &CGEvent, step: &ChromiumClickRouteStep| {
        let ptr = event.as_ptr() as *mut std::ffi::c_void;
        let set = |f: u32, v: i64| {
            crate::input::skylight::set_integer_field(ptr, f, v);
        };
        set(0, step.phase); // kCGMouseEventNumber (gesture phase)
        set(1, step.click_state); // kCGMouseEventClickState
        set(3, step.button_number); // kCGMouseEventButtonNumber (left)
        set(7, step.subtype); // kCGMouseEventSubtype (NSEventSubtypeTouch)
        set(40, pid as i64); // Chromium synthetic-event filter
        if window_id != 0 {
            set(51, window_id); // windowNumber (NSEvent bridge equivalent)
            set(91, window_id); // kCGMouseEventWindowUnderMousePointer
            set(92, window_id); // kCGMouseEventWindowUnderMousePointerThatCanHandleThisEvent
        }
        set(58, click_group_id); // click-group ID (gesture coalescing)
        crate::input::skylight::set_window_location(
            ptr,
            step.skylight_window_location.0,
            step.skylight_window_location.1,
        );
        set_explicit_flags(event, flags);
    };

    let mut events = Vec::with_capacity(route_plan.len());
    for step in route_plan {
        let (event_type, error_label) = match step.kind {
            ChromiumClickEventKind::Move => (CGEventType::MouseMoved, "mouseMoved"),
            ChromiumClickEventKind::Down if step.phase == 1 => {
                (CGEventType::LeftMouseDown, "primer down")
            }
            ChromiumClickEventKind::Up if step.phase == 2 => {
                (CGEventType::LeftMouseUp, "primer up")
            }
            ChromiumClickEventKind::Down => (CGEventType::LeftMouseDown, "target down"),
            ChromiumClickEventKind::Up => (CGEventType::LeftMouseUp, "target up"),
        };
        let event = make_event(event_type, step.event_location)
            .map_err(|()| anyhow::anyhow!("{error_label} event creation failed"))?;
        stamp(&event, &step);
        events.push((event, step));
    }

    let mut target_checked = false;
    for (sent, (event, step)) in events.into_iter().enumerate() {
        if step.is_first_target_down() && !target_checked {
            target_checked = true;
            if let Err(source) = before_target() {
                return Err(TargetCheckFailed {
                    events_sent: sent,
                    source,
                }
                .into());
            }
            if !still_target() {
                return Ok(false);
            }
        }
        dispatch_mouse_event(
            post_route(MousePostMode::SkyLightPreferred, skylight_available()),
            pid,
            &event,
        );
        if step.delay_after_ms > 0 {
            sleep(std::time::Duration::from_millis(step.delay_after_ms));
        }
    }

    Ok(true)
}

/// Window drag with an observer called for every native pointer position.
///
/// Background delivery keeps the established PID-routed sequence. When
/// `foreground_hid` is true, the same stamped gesture is posted once per event
/// through the global HID queue while the hardware cursor follows the path.
///
/// The cursor overlay uses this for the same reason as
/// [`drag_at_xy_foreground_observed`]: the synthetic cursor should follow the
/// actual dispatched path rather than jumping to the endpoint after release.
#[allow(clippy::too_many_arguments)]
pub fn drag_at_xy_observed<F>(
    prompt: PromptInput,
    pid: i32,
    from_x: f64,
    from_y: f64,
    to_x: f64,
    to_y: f64,
    from_local: Option<(f64, f64)>,
    to_local: Option<(f64, f64)>,
    wid: Option<u32>,
    duration_ms: u64,
    steps: usize,
    modifiers: &[&str],
    button: DragButton,
    foreground_hid: bool,
    observe: F,
) -> anyhow::Result<()>
where
    F: FnMut(f64, f64),
{
    if foreground_hid {
        return drag_at_xy_window_foreground_observed(
            prompt,
            pid,
            from_x,
            from_y,
            to_x,
            to_y,
            from_local,
            to_local,
            wid,
            duration_ms,
            steps,
            modifiers,
            button,
            observe,
        );
    }

    let wid = wid.ok_or_else(|| {
        anyhow::anyhow!("a background drag needs the exact target window (window_id)")
    })?;
    // The caller's validated local endpoints determine the origin, so the
    // stamped window-local points come from the SAME frame the endpoints
    // were translated with — never a second, later frame read.
    if let Some((fx, fy)) = from_local {
        return drag_at_xy_background_with_origin(
            pid,
            (from_x, from_y),
            (to_x, to_y),
            wid,
            duration_ms,
            steps,
            modifiers,
            button,
            observe,
            || true,
            (from_x - fx, from_y - fy),
        )
        .map(|_| ());
    }
    drag_at_xy_background(
        pid,
        (from_x, from_y),
        (to_x, to_y),
        wid,
        duration_ms,
        steps,
        modifiers,
        button,
        observe,
        || true,
    )
    .map(|_| ())
}

/// A HID drag presses at its start and releases at its end; either landing
/// on a prompt would answer it.
fn refuse_drag_points(
    prompt: PromptInput,
    from: (f64, f64),
    to: (f64, f64),
) -> Result<(), crate::security_prompt::PromptProtected> {
    crate::security_prompt::refuse_point(prompt, from.0, from.1)?;
    crate::security_prompt::refuse_point(prompt, to.0, to.1)
}

/// How a background drag gesture ended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BackgroundDragOutcome {
    /// No drag-and-drop session showed; every planned event was posted and
    /// the release landed on the drop point.
    Completed,
    /// A drag-and-drop session started during the path. The gesture went
    /// straight to the drop point and held it there; `ended` says whether the
    /// session closed (and so dropped there) before the hold ran out.
    DragSession { ended: bool },
    /// A GOAT guard stopped the gesture before reaching its target.
    StoppedEarly { at: (f64, f64) },
}

/// How long a background drag holds the drop point waiting for a
/// drag-and-drop session to end, and how often it repeats the drag there.
/// AppKit ends a session started by window-routed events on its own within a
/// few hundred milliseconds, dropping at the last dragged point.
const DRAG_SESSION_HOLD: std::time::Duration = std::time::Duration::from_millis(1500);
const DRAG_SESSION_TICK_MS: u64 = 16;
/// How often a background drag looks for a drag-and-drop session while it
/// waits between path steps.
const DRAG_SESSION_POLL: std::time::Duration = std::time::Duration::from_millis(4);

/// Event kinds in the background drag plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackgroundDragEventKind {
    /// Stamped `mouseMoved` at the start point (cursor-tracking primer).
    Move,
    /// Off-screen left down/up at (-1, -1): the same Chromium user-activation
    /// primer the background click recipe sends before its target pair.
    PrimerDown,
    PrimerUp,
    Down,
    Dragged,
    Up,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct BackgroundDragStep {
    kind: BackgroundDragEventKind,
    /// Screen point: the event location.
    point: (f64, f64),
    /// Field 0 gesture phase: move 2, primer down 1, primer up 2, gesture 3.
    phase: i64,
    click_state: i64,
    delay_after_ms: u64,
}

/// The complete background drag gesture, as data.
///
/// One stamped move primes the target's cursor-tracking state, an off-screen
/// primer click satisfies Chromium's user-activation gate, and then one
/// down, `steps` interpolated drags and one up make the gesture. Every event
/// is posted exactly once.
fn background_drag_plan(
    from: (f64, f64),
    to: (f64, f64),
    steps: usize,
    duration_ms: u64,
) -> Vec<BackgroundDragStep> {
    use BackgroundDragEventKind::*;
    let steps = steps.max(1);
    let step_delay_ms = duration_ms / steps as u64;
    let off_screen = (-1.0, -1.0);
    let step = |kind, point, phase, click_state, delay_after_ms| BackgroundDragStep {
        kind,
        point,
        phase,
        click_state,
        delay_after_ms,
    };
    let mut plan = Vec::with_capacity(steps + 5);
    plan.push(step(Move, from, 2, 0, 15));
    plan.push(step(PrimerDown, off_screen, 1, 1, 1));
    plan.push(step(PrimerUp, off_screen, 2, 1, 100));
    // A short hold before the first drag lets drag sources (NSTableView,
    // Chromium pointer capture) arm their tracking.
    plan.push(step(Down, from, 3, 1, 30));
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let point = (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
        // The last drag lands on the drop point; give the target one
        // run-loop turn to process it before the release.
        let delay = if i == steps {
            step_delay_ms.max(50)
        } else {
            step_delay_ms
        };
        plan.push(step(Dragged, point, 3, 1, delay));
    }
    plan.push(step(Up, to, 3, 1, 100));
    plan
}

impl BackgroundDragStep {}

/// Background press-drag-release addressed to one window of `pid`.
///
/// This is the background click route stretched over a gesture: every event
/// is posted to the process (SkyLight `SLEventPostToPid`, or the public
/// per-pid API only when the SPI is absent), carries the exact window in the
/// routing fields (f51/f91/f92), the target pid (f40) and one gesture ID
/// (f58), and is stamped with its own location: window-local on macOS 27+,
/// using `window_origin` (the window's screen origin), the screen point
/// before. The hardware pointer is never
/// warped and nothing is posted to the global HID tap, so the user's pointer,
/// frontmost app and window order stay as they were. The caller makes the
/// window AppKit-key without raising it first
/// ([`prepare_background_pixel_click`]).
///
/// `keep_going` runs after each drag step; returning false stops the gesture
/// and releases the button at its current position.
#[allow(clippy::too_many_arguments)]
pub fn drag_at_xy_background<F, G>(
    pid: i32,
    from: (f64, f64),
    to: (f64, f64),
    wid: u32,
    duration_ms: u64,
    steps: usize,
    modifiers: &[&str],
    button: DragButton,
    observe: F,
    keep_going: G,
) -> anyhow::Result<BackgroundDragOutcome>
where
    F: FnMut(f64, f64),
    G: FnMut() -> bool,
{
    // The stamped window location is window-local: screen point minus the
    // window's origin, per step. The frame is validated once for the whole
    // gesture; failing to validate refuses the gesture before any post.
    let frame = crate::tools::px_frame::resolve_window_px_frame(wid)
        .map_err(|e| anyhow::anyhow!("background drag frame validation failed: {e:?}"))?;
    drag_at_xy_background_with_origin(
        pid,
        from,
        to,
        wid,
        duration_ms,
        steps,
        modifiers,
        button,
        observe,
        keep_going,
        (frame.bounds.x, frame.bounds.y),
    )
}

pub(super) fn background_gesture_plan(
    from: (f64, f64),
    to: (f64, f64),
    steps: usize,
    duration_ms: u64,
) -> Vec<super::gesture::Step> {
    use BackgroundDragEventKind::*;
    background_drag_plan(from, to, steps, duration_ms)
        .into_iter()
        .map(|step| {
            let kind = match step.kind {
                Move => super::gesture::Kind::Move,
                PrimerDown => super::gesture::Kind::PrimerDown,
                PrimerUp => super::gesture::Kind::PrimerUp,
                Down => super::gesture::Kind::Down,
                Dragged => super::gesture::Kind::Dragged,
                Up => super::gesture::Kind::Up,
            };
            super::gesture::Step {
                kind,
                placement: super::gesture::Placement {
                    screen: step.point,
                    window_local: None,
                },
                delay_ms: step.delay_after_ms,
                phase: step.phase,
                click_state: step.click_state,
            }
        })
        .collect()
}

#[derive(Clone, Copy)]
enum GestureRoute {
    Background {
        pid: i32,
        wid: u32,
        origin: (f64, f64),
        id: i64,
        route: PostRoute,
        /// Whether WindowServer reads the stamp as a window-local point
        /// ([`window_location_is_window_local`]), decided once per gesture.
        window_local: bool,
    },
    Window {
        pid: i32,
        wid: Option<u32>,
        id: Option<i64>,
    },
    Desktop,
}

struct MouseGestureIo<F> {
    route: GestureRoute,
    source: Option<CGEventSource>,
    button: CGMouseButton,
    down: CGEventType,
    dragged: CGEventType,
    up: CGEventType,
    button_number: i64,
    flags: CGEventFlags,
    posted_count: usize,
    observe: F,
}

impl<F> MouseGestureIo<F> {
    fn is_foreground_hid(&self) -> bool {
        matches!(self.route, GestureRoute::Window { .. } | GestureRoute::Desktop)
    }

    fn held_button(&self, step: &super::gesture::Step) -> super::held_journal::HeldInput {
        use super::gesture::Kind;
        use super::held_journal::{HeldButton, HeldInput};
        let button = if matches!(step.kind, Kind::PrimerDown | Kind::PrimerUp) {
            HeldButton::Left
        } else {
            match self.button {
                CGMouseButton::Left => HeldButton::Left,
                CGMouseButton::Right => HeldButton::Right,
                CGMouseButton::Center => HeldButton::Other,
            }
        };
        HeldInput::Button { button }
    }
}

impl<F: FnMut(f64, f64)> super::gesture::GestureIo for MouseGestureIo<F> {
    type Event = CGEvent;

    fn prepare(&mut self, step: &super::gesture::Step) {
        use super::gesture::Preparation;
        let route = match self.route {
            GestureRoute::Background { .. } => super::gesture::RoutePolicy::Background,
            GestureRoute::Window { .. } => super::gesture::RoutePolicy::Window,
            GestureRoute::Desktop => super::gesture::RoutePolicy::Desktop,
        };
        for op in super::gesture::preparation(route, step.kind) {
            match op {
                Preparation::Warp => {
                    let _ = warp_cursor(CGPoint::new(
                        step.placement.screen.0,
                        step.placement.screen.1,
                    ));
                }
                Preparation::Associate => {
                    unsafe { CGAssociateMouseAndMouseCursorPosition(true) };
                }
                Preparation::Wait40 => {
                    super::escape_abort::sleep(std::time::Duration::from_millis(40));
                }
                Preparation::Wait50 => {
                    super::escape_abort::sleep(std::time::Duration::from_millis(50));
                }
            }
        }
    }

    fn create(&mut self, step: &super::gesture::Step) -> anyhow::Result<CGEvent> {
        use super::gesture::Kind;
        let (ty, button) = match step.kind {
            Kind::Move => (
                CGEventType::MouseMoved,
                if matches!(self.route, GestureRoute::Desktop) {
                    self.button
                } else {
                    CGMouseButton::Left
                },
            ),
            Kind::PrimerDown => (CGEventType::LeftMouseDown, CGMouseButton::Left),
            Kind::PrimerUp => (CGEventType::LeftMouseUp, CGMouseButton::Left),
            Kind::Down => (self.down, self.button),
            Kind::Dragged => (self.dragged, self.button),
            Kind::Up => (self.up, self.button),
        };
        let point = CGPoint::new(step.placement.screen.0, step.placement.screen.1);
        match &self.source {
            Some(source) => CGEvent::new_mouse_event(source.clone(), ty, point, button),
            None => new_global_mouse_event(ty, point, button),
        }
        .map_err(|_| match self.route {
            GestureRoute::Background { .. } => {
                anyhow::anyhow!("background drag {:?} event creation failed", step.kind)
            }
            GestureRoute::Window { .. } => anyhow::anyhow!("foreground drag event creation failed"),
            GestureRoute::Desktop => {
                anyhow::anyhow!("foreground drag {:?} event creation failed", step.kind)
            }
        })
    }

    fn stamp(&mut self, event: &mut CGEvent, step: &super::gesture::Step) {
        use super::gesture::Kind;
        unsafe {
            CGEventSetLocation(
                event.as_ptr() as *mut std::ffi::c_void,
                step.placement.screen.0,
                step.placement.screen.1,
            )
        };
        event.set_flags(self.flags);
        let ptr = event.as_ptr() as *mut std::ffi::c_void;
        let set = |field, value| crate::input::skylight::set_integer_field(ptr, field, value);
        let primer = matches!(step.kind, Kind::PrimerDown | Kind::PrimerUp);
        let subtype = if matches!(step.kind, Kind::Move | Kind::PrimerDown | Kind::PrimerUp) {
            3
        } else {
            0
        };
        let button_number = if primer || step.kind == Kind::Move {
            0
        } else {
            self.button_number
        };
        match self.route {
            GestureRoute::Background {
                pid,
                wid,
                origin,
                id,
                window_local,
                ..
            } => {
                set(0, step.phase);
                set(1, step.click_state);
                set(3, button_number);
                set(7, subtype);
                set(40, pid as i64);
                set(51, wid as i64);
                set(91, wid as i64);
                set(92, wid as i64);
                set(58, id);
                let local = background_stamp(step.placement.screen, origin, primer, window_local);
                crate::input::skylight::set_window_location(ptr, local.0, local.1);
                super::tag_synthetic_event(event);
            }
            GestureRoute::Window { pid, wid, id } => {
                if let Some((x, y)) = step.placement.window_local {
                    crate::input::skylight::set_window_location(ptr, x, y);
                }
                if let (Some(wid), Some(id)) = (wid, id) {
                    set(1, step.click_state);
                    set(3, button_number);
                    set(7, subtype);
                    set(51, wid as i64);
                    set(58, id);
                    set(91, wid as i64);
                    set(92, wid as i64);
                }
                set(40, pid as i64);
                super::tag_synthetic_event(event);
            }
            GestureRoute::Desktop => {}
        }
    }

    fn post(&mut self, event: &CGEvent, _step: &super::gesture::Step) {
        match self.route {
            GestureRoute::Background { pid, route, .. } => dispatch_mouse_event(route, pid, event),
            GestureRoute::Window { pid, .. } => dispatch_mouse_event(
                post_route(MousePostMode::HidOnly, skylight_available()),
                pid,
                event,
            ),
            // Through the shared transport: HID history, the synthetic tag
            // and the test seam that keeps unit tests off the real queue.
            GestureRoute::Desktop => dispatch_mouse_event(PostRoute::Hid, 0, event),
        }
        self.posted_count += 1;
    }

    fn settle(&mut self, step: &super::gesture::Step) {
        if step.delay_ms > 0 {
            let duration = std::time::Duration::from_millis(step.delay_ms);
            if self.is_foreground_hid() {
                super::escape_abort::sleep(duration);
            } else {
                std::thread::sleep(duration);
            }
        }
    }

    fn observe(&mut self, step: &super::gesture::Step) {
        let route = match self.route {
            GestureRoute::Background { .. } => super::gesture::RoutePolicy::Background,
            GestureRoute::Window { .. } => super::gesture::RoutePolicy::Window,
            GestureRoute::Desktop => super::gesture::RoutePolicy::Desktop,
        };
        if super::gesture::observes(route, step.kind) {
            (self.observe)(step.placement.screen.0, step.placement.screen.1);
        }
    }

    fn note_button_down(&mut self, step: &super::gesture::Step) {
        if self.is_foreground_hid() {
            super::held_journal::note_down(self.held_button(step));
        }
    }

    fn note_button_up(&mut self, step: &super::gesture::Step) {
        if self.is_foreground_hid() {
            super::held_journal::note_up(self.held_button(step));
        }
    }

    fn check_abort(&mut self) -> anyhow::Result<()> {
        if self.is_foreground_hid() && super::escape_abort::current_aborted() {
            return Err(anyhow::Error::new(super::escape_abort::StrokeAborted {
                inserted: self.posted_count,
                released: Vec::new(),
            }));
        }
        Ok(())
    }

    fn button_label(&self) -> &'static str {
        match self.button {
            CGMouseButton::Left => "Button(Left)",
            CGMouseButton::Right => "Button(Right)",
            CGMouseButton::Center => "Button(Other)",
        }
    }
}

/// The `CGEventSetWindowLocation` stamp of one background gesture event at
/// screen point `screen` in a window whose screen origin is `origin`. The
/// off-screen primers keep their point; every other event is stamped with
/// the window-local point where WindowServer reads it so (macOS 27+), else
/// with the screen point (upstream #7372).
fn background_stamp(
    screen: (f64, f64),
    origin: (f64, f64),
    primer: bool,
    window_local: bool,
) -> (f64, f64) {
    if primer || !window_local {
        screen
    } else {
        (screen.0 - origin.0, screen.1 - origin.1)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn drag_at_xy_background_with_origin<F, G>(
    pid: i32,
    from: (f64, f64),
    to: (f64, f64),
    wid: u32,
    duration_ms: u64,
    steps: usize,
    modifiers: &[&str],
    button: DragButton,
    mut observe: F,
    mut keep_going: G,
    origin: (f64, f64),
) -> anyhow::Result<BackgroundDragOutcome>
where
    F: FnMut(f64, f64),
    G: FnMut() -> bool,
{
    use std::time::{SystemTime, UNIX_EPOCH};
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| anyhow::anyhow!("CGEventSource::new failed"))?;
    let flags = parse_modifier_flags(modifiers);
    let (cg_button, down_type, dragged_type, up_type, button_number) = match button {
        DragButton::Left => (
            CGMouseButton::Left,
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseDragged,
            CGEventType::LeftMouseUp,
            0,
        ),
        DragButton::Right => (
            CGMouseButton::Right,
            CGEventType::RightMouseDown,
            CGEventType::RightMouseDragged,
            CGEventType::RightMouseUp,
            1,
        ),
        DragButton::Middle => (
            CGMouseButton::Center,
            CGEventType::OtherMouseDown,
            CGEventType::OtherMouseDragged,
            CGEventType::OtherMouseUp,
            2,
        ),
    };
    let gesture_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as i64;
    let route = post_route(MousePostMode::SkyLightPreferred, skylight_available());
    let plan = background_gesture_plan(from, to, steps, duration_ms);
    let mut io = MouseGestureIo {
        route: GestureRoute::Background {
            pid,
            wid,
            origin,
            id: gesture_id,
            route,
            window_local: window_location_is_window_local(),
        },
        source: Some(source),
        button: cg_button,
        down: down_type,
        dragged: dragged_type,
        up: up_type,
        button_number,
        flags,
        posted_count: 0,
        observe: &mut observe,
    };
    match super::gesture::run_gesture(&mut io, plan, &mut keep_going)? {
        super::gesture::GestureOutcome::Completed => Ok(BackgroundDragOutcome::Completed),
        super::gesture::GestureOutcome::StoppedEarly { at } => {
            Ok(BackgroundDragOutcome::StoppedEarly { at: at.screen })
        }
    }
}

/// Observe a native drag session after each step. Once one appears, move to
/// the drop point and hold there until it ends or [`DRAG_SESSION_HOLD`] expires.
#[allow(clippy::too_many_arguments)]
pub(crate) fn drag_at_xy_background_session_with_origin<F, G>(
    pid: i32,
    from: (f64, f64),
    to: (f64, f64),
    wid: u32,
    duration_ms: u64,
    steps: usize,
    modifiers: &[&str],
    button: DragButton,
    mut observe: F,
    mut session_open: G,
    origin: (f64, f64),
) -> anyhow::Result<BackgroundDragOutcome>
where
    F: FnMut(f64, f64),
    G: FnMut() -> bool,
{
    use std::time::{SystemTime, UNIX_EPOCH};
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| anyhow::anyhow!("CGEventSource::new failed"))?;
    let flags = parse_modifier_flags(modifiers);
    let (cg_button, down_type, dragged_type, up_type, button_number) = match button {
        DragButton::Left => (
            CGMouseButton::Left,
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseDragged,
            CGEventType::LeftMouseUp,
            0,
        ),
        DragButton::Right => (
            CGMouseButton::Right,
            CGEventType::RightMouseDown,
            CGEventType::RightMouseDragged,
            CGEventType::RightMouseUp,
            1,
        ),
        DragButton::Middle => (
            CGMouseButton::Center,
            CGEventType::OtherMouseDown,
            CGEventType::OtherMouseDragged,
            CGEventType::OtherMouseUp,
            2,
        ),
    };
    let gesture_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as i64;
    let route = post_route(MousePostMode::SkyLightPreferred, skylight_available());
    let plan = background_gesture_plan(from, to, steps, duration_ms);
    let mut io = MouseGestureIo {
        route: GestureRoute::Background {
            pid,
            wid,
            origin,
            id: gesture_id,
            route,
            window_local: window_location_is_window_local(),
        },
        source: Some(source),
        button: cg_button,
        down: down_type,
        dragged: dragged_type,
        up: up_type,
        button_number,
        flags,
        posted_count: 0,
        observe: &mut observe,
    };
    use super::gesture::{GestureIo, GestureOutcome};
    let prepared = super::gesture::prepare_gesture(&mut io, &plan)?;
    let mut session_ended = None;
    let result = super::gesture::run_prepared_with_drag_hook(
        &mut io,
        plan,
        prepared,
        || true,
        |io, step, release_at| {
            let end = std::time::Instant::now() + std::time::Duration::from_millis(step.delay_ms);
            let mut open = session_open();
            while !open && std::time::Instant::now() < end {
                let left = end.saturating_duration_since(std::time::Instant::now());
                std::thread::sleep(left.min(DRAG_SESSION_POLL));
                open = session_open();
            }
            if !open {
                return Ok((true, None));
            }
            let destination = super::gesture::Placement {
                screen: to,
                window_local: None,
            };
            let mut drop_step = *step;
            drop_step.placement = destination;
            drop_step.delay_ms = DRAG_SESSION_TICK_MS;
            let deadline = std::time::Instant::now() + DRAG_SESSION_HOLD;
            let mut ended = false;
            while std::time::Instant::now() < deadline {
                io.prepare(&drop_step);
                let mut event = io.create(&drop_step)?;
                io.stamp(&mut event, &drop_step);
                io.post(&event, &drop_step);
                *release_at = destination;
                io.observe(&drop_step);
                io.settle(&drop_step);
                if !session_open() {
                    ended = true;
                    break;
                }
            }
            session_ended = Some(ended);
            Ok((true, Some(destination)))
        },
    )?;
    Ok(match session_ended {
        Some(ended) => BackgroundDragOutcome::DragSession { ended },
        None => match result {
            GestureOutcome::Completed => BackgroundDragOutcome::Completed,
            GestureOutcome::StoppedEarly { at } => {
                BackgroundDragOutcome::StoppedEarly { at: at.screen }
            }
        },
    })
}

fn foreground_gesture_plan(
    events: Vec<ForegroundDragEvent>,
    from_local: Option<(f64, f64)>,
    to_local: Option<(f64, f64)>,
    step_delay_ms: u64,
    desktop: bool,
) -> Vec<super::gesture::Step> {
    events
        .into_iter()
        .map(|spec| {
            use super::gesture::Kind;
            let kind = match spec.kind {
                ForegroundDragEventKind::Move => Kind::Move,
                ForegroundDragEventKind::Down => Kind::Down,
                ForegroundDragEventKind::Dragged => Kind::Dragged,
                ForegroundDragEventKind::Up => Kind::Up,
            };
            let local = from_local.zip(to_local).map(|((fx, fy), (tx, ty))| {
                (
                    fx + (tx - fx) * spec.progress,
                    fy + (ty - fy) * spec.progress,
                )
            });
            let delay_ms = match kind {
                Kind::Move if desktop => 30,
                Kind::Move => 12,
                Kind::Down => 16,
                Kind::Dragged => step_delay_ms,
                _ => 0,
            };
            super::gesture::Step {
                kind,
                placement: super::gesture::Placement {
                    screen: (spec.point.x, spec.point.y),
                    window_local: local,
                },
                delay_ms,
                phase: 0,
                click_state: if kind == Kind::Move { 0 } else { 1 },
            }
        })
        .collect()
}

#[cfg(test)]
pub(super) fn test_stamped_release_events(
    background: bool,
) -> (CGEvent, CGEvent, super::gesture::Placement) {
    use super::gesture::GestureIo;
    let (route, source, plan) = if background {
        (
            GestureRoute::Background {
                pid: 4321,
                wid: 456,
                origin: (100.0, 200.0),
                id: 789,
                route: PostRoute::PublicPid,
                window_local: true,
            },
            Some(CGEventSource::new(CGEventSourceStateID::HIDSystemState).unwrap()),
            background_gesture_plan((100.0, 200.0), (110.0, 210.0), 2, 20),
        )
    } else {
        (
            GestureRoute::Window {
                pid: 4321,
                wid: Some(456),
                id: Some(789),
            },
            None,
            foreground_gesture_plan(
                foreground_drag_events(100.0, 200.0, 120.0, 240.0, 2),
                Some((1.0, 2.0)),
                Some((11.0, 22.0)),
                20,
                false,
            ),
        )
    };
    let mut io = MouseGestureIo {
        route,
        source,
        button: CGMouseButton::Left,
        down: CGEventType::LeftMouseDown,
        dragged: CGEventType::LeftMouseDragged,
        up: CGEventType::LeftMouseUp,
        button_number: 0,
        flags: CGEventFlags::CGEventFlagShift,
        posted_count: 0,
        observe: |_, _| {},
    };
    let mut up = *plan
        .iter()
        .find(|step| step.kind == super::gesture::Kind::Up)
        .unwrap();
    let mut emergency = io.create(&up).unwrap();
    let last = plan
        .iter()
        .find(|step| step.kind == super::gesture::Kind::Dragged)
        .unwrap()
        .placement;
    up.placement = last;
    let mut planned = io.create(&up).unwrap();
    io.stamp(&mut emergency, &up);
    io.stamp(&mut planned, &up);
    (emergency, planned, last)
}

#[cfg(test)]
pub(super) fn test_foreground_gesture_plan(desktop: bool) -> Vec<super::gesture::Step> {
    foreground_gesture_plan(
        foreground_drag_events(0.0, 0.0, 10.0, 10.0, 1),
        None,
        None,
        20,
        desktop,
    )
}

#[allow(clippy::too_many_arguments)]
fn drag_at_xy_window_foreground_observed<F>(
    prompt: PromptInput,
    pid: i32,
    from_x: f64,
    from_y: f64,
    to_x: f64,
    to_y: f64,
    from_local: Option<(f64, f64)>,
    to_local: Option<(f64, f64)>,
    wid: Option<u32>,
    duration_ms: u64,
    steps: usize,
    modifiers: &[&str],
    button: DragButton,
    mut observe: F,
) -> anyhow::Result<()>
where
    F: FnMut(f64, f64),
{
    use std::time::{SystemTime, UNIX_EPOCH};

    let (cg_button, down_type, dragged_type, up_type, button_number) = match button {
        DragButton::Left => (
            CGMouseButton::Left,
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseDragged,
            CGEventType::LeftMouseUp,
            0,
        ),
        DragButton::Right => (
            CGMouseButton::Right,
            CGEventType::RightMouseDown,
            CGEventType::RightMouseDragged,
            CGEventType::RightMouseUp,
            1,
        ),
        DragButton::Middle => (
            CGMouseButton::Center,
            CGEventType::OtherMouseDown,
            CGEventType::OtherMouseDragged,
            CGEventType::OtherMouseUp,
            2,
        ),
    };
    let click_group_id = wid.map(|_| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as i64
    });
    let steps = steps.max(1);
    let step_delay_ms = if steps > 1 {
        duration_ms / steps as u64
    } else {
        duration_ms
    };
    let events = foreground_drag_events(from_x, from_y, to_x, to_y, steps);
    refuse_drag_points(prompt, (from_x, from_y), (to_x, to_y))?;

    let plan = foreground_gesture_plan(events, from_local, to_local, step_delay_ms, false);
    let run = super::escape_abort::ForegroundRun::new();
    if run.aborted() {
        return Err(anyhow::Error::new(super::escape_abort::StrokeAborted {
            inserted: 0,
            released: Vec::new(),
        }));
    }
    let mut io = MouseGestureIo {
        route: GestureRoute::Window {
            pid,
            wid,
            id: click_group_id,
        },
        source: None,
        button: cg_button,
        down: down_type,
        dragged: dragged_type,
        up: up_type,
        button_number,
        flags: CGEventFlags::CGEventFlagNull,
        posted_count: 0,
        observe: &mut observe,
    };
    let prepared = super::gesture::prepare_gesture(&mut io, &plan)?;
    super::keyboard::with_global_modifier_keys(modifiers, |flags| {
        io.flags = flags;
        super::gesture::run_prepared(&mut io, plan, prepared, || true)
            .map(|_| ())
            .map_err(Into::into)
    })?;

    run.sleep(std::time::Duration::from_millis(100));
    Ok(())
}

/// Foreground drag with an observer called for every native pointer position.
///
/// The cursor overlay uses this to follow the same interpolated path and
/// cadence as the HID gesture instead of gliding only after the real pointer
/// has already completed the drag.
#[allow(clippy::too_many_arguments)]
pub fn drag_at_xy_foreground_observed<F>(
    prompt: PromptInput,
    from_x: f64,
    from_y: f64,
    to_x: f64,
    to_y: f64,
    duration_ms: u64,
    steps: usize,
    modifiers: &[&str],
    button: DragButton,
    mut observe: F,
) -> anyhow::Result<()>
where
    F: FnMut(f64, f64),
{
    let (cg_button, down_type, dragged_type, up_type) = match button {
        DragButton::Left => (
            CGMouseButton::Left,
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseDragged,
            CGEventType::LeftMouseUp,
        ),
        DragButton::Right => (
            CGMouseButton::Right,
            CGEventType::RightMouseDown,
            CGEventType::RightMouseDragged,
            CGEventType::RightMouseUp,
        ),
        DragButton::Middle => (
            CGMouseButton::Center,
            CGEventType::OtherMouseDown,
            CGEventType::OtherMouseDragged,
            CGEventType::OtherMouseUp,
        ),
    };
    refuse_drag_points(prompt, (from_x, from_y), (to_x, to_y))?;
    let events = foreground_drag_events(from_x, from_y, to_x, to_y, steps);
    let steps = steps.max(1);
    let step_delay_ms = if steps > 1 {
        duration_ms / steps as u64
    } else {
        duration_ms
    };

    let run = super::escape_abort::ForegroundRun::new();
    if run.aborted() {
        return Err(anyhow::Error::new(super::escape_abort::StrokeAborted {
            inserted: 0,
            released: Vec::new(),
        }));
    }

    // Keep WindowServer's hardware cursor and event stream coupled. AppKit
    // hit-tests some pointer-capture surfaces against the actual cursor even
    // when the HID event carries an explicit location.
    let _ = warp_cursor(CGPoint::new(from_x, from_y));
    unsafe { CGAssociateMouseAndMouseCursorPosition(true) };
    observe(from_x, from_y);
    if !run.sleep(std::time::Duration::from_millis(40)) {
        return Err(anyhow::Error::new(super::escape_abort::StrokeAborted {
            inserted: 0,
            released: Vec::new(),
        }));
    }

    let plan = foreground_gesture_plan(events, None, None, step_delay_ms, true);
    let mut io = MouseGestureIo {
        route: GestureRoute::Desktop,
        source: None,
        button: cg_button,
        down: down_type,
        dragged: dragged_type,
        up: up_type,
        button_number: 0,
        flags: CGEventFlags::CGEventFlagNull,
        posted_count: 0,
        observe: &mut observe,
    };
    let prepared = super::gesture::prepare_gesture(&mut io, &plan)?;
    super::keyboard::with_global_modifier_keys(modifiers, |flags| {
        io.flags = flags;
        super::gesture::run_prepared(&mut io, plan, prepared, || true)
            .map(|_| ())
            .map_err(Into::into)
    })?;
    // The foreground wrapper restores the previous app immediately after this
    // function returns. Let the target's run loop consume the queued HID
    // gesture, including pointer-capture release, before that restore happens.
    run.sleep(std::time::Duration::from_millis(100));
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ForegroundDragEventKind {
    Move,
    Down,
    Dragged,
    Up,
}

#[derive(Clone, Copy, Debug)]
struct ForegroundDragEvent {
    kind: ForegroundDragEventKind,
    point: CGPoint,
    progress: f64,
}

fn foreground_drag_events(
    from_x: f64,
    from_y: f64,
    to_x: f64,
    to_y: f64,
    steps: usize,
) -> Vec<ForegroundDragEvent> {
    foreground_drag_event_plan(from_x, from_y, to_x, to_y, steps)
}

/// Every screen point a desktop drag of `steps` delivers an event at.
pub(crate) fn foreground_drag_points(
    from_x: f64,
    from_y: f64,
    to_x: f64,
    to_y: f64,
    steps: usize,
) -> Vec<(f64, f64)> {
    foreground_drag_event_plan(from_x, from_y, to_x, to_y, steps)
        .into_iter()
        .map(|event| (event.point.x, event.point.y))
        .collect()
}

fn foreground_drag_event_plan(
    from_x: f64,
    from_y: f64,
    to_x: f64,
    to_y: f64,
    steps: usize,
) -> Vec<ForegroundDragEvent> {
    let steps = steps.max(1);
    let mut events = Vec::with_capacity(steps + 3);
    let from = CGPoint::new(from_x, from_y);
    events.push(ForegroundDragEvent {
        kind: ForegroundDragEventKind::Move,
        point: from,
        progress: 0.0,
    });
    events.push(ForegroundDragEvent {
        kind: ForegroundDragEventKind::Down,
        point: from,
        progress: 0.0,
    });
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        events.push(ForegroundDragEvent {
            kind: ForegroundDragEventKind::Dragged,
            point: CGPoint::new(from_x + (to_x - from_x) * t, from_y + (to_y - from_y) * t),
            progress: t,
        });
    }
    events.push(ForegroundDragEvent {
        kind: ForegroundDragEventKind::Up,
        point: CGPoint::new(to_x, to_y),
        progress: 1.0,
    });
    events
}

fn new_global_mouse_event(
    event_type: CGEventType,
    point: CGPoint,
    button: CGMouseButton,
) -> Result<CGEvent, ()> {
    let event_ref =
        unsafe { CGEventCreateMouseEvent(std::ptr::null_mut(), event_type, point, button) };
    if event_ref.is_null() {
        Err(())
    } else {
        let event = unsafe { CGEvent::from_ptr(event_ref) };
        super::tag_synthetic_event(&event);
        Ok(event)
    }
}

/// Mouse button for drag gestures.
#[derive(Clone, Copy, Debug)]
pub enum DragButton {
    Left,
    Right,
    Middle,
}

/// Middle-click at `(x, y)` with optional modifier keys.
///
/// Posts an `OtherMouseDown` / `OtherMouseUp` pair with `CGMouseButton::Center`
/// to the target pid once through SkyLight, falling back to the public API
/// only when the SPI is absent. Window-local stamping mirrors
/// `right_click_at_xy_with_window_local`.
pub fn middle_click_at_xy(pid: i32, x: f64, y: f64, modifiers: &[&str]) -> anyhow::Result<()> {
    right_click_at_xy_inner(pid, x, y, None, None, modifiers, CGMouseButton::Center)
}

pub fn middle_click_at_xy_with_window_local(
    pid: i32,
    x: f64,
    y: f64,
    wx: f64,
    wy: f64,
    wid: u32,
    modifiers: &[&str],
) -> anyhow::Result<()> {
    right_click_at_xy_inner(
        pid,
        x,
        y,
        Some((wx, wy)),
        Some(wid),
        modifiers,
        CGMouseButton::Center,
    )
}

/// Right-click at `(x, y)` with optional modifier keys (no window routing).
pub fn right_click_at_xy(pid: i32, x: f64, y: f64, modifiers: &[&str]) -> anyhow::Result<()> {
    right_click_at_xy_inner(pid, x, y, None, None, modifiers, CGMouseButton::Right)
}

/// Like `right_click_at_xy` but stamps `CGEventSetWindowLocation` with the
/// window-local `(wx, wy)` point AND the window-routing fields (f51/f91/f92) so
/// the `rightMouseDown` reaches a backgrounded `NSView`.
///
/// `wid` is required for the routing fields: without a window number stamped,
/// WindowServer falls back to a screen-location hit-test that skips non-key
/// (backgrounded) windows, so the right-down never reached the NSView — the
/// reported "right-click does not fire rightMouseDown" bug. The left-click path
/// already threaded `wid`; right-click did not, which is why it broke.
///
/// The `mouseMoved` primer, `rightMouseDown` and `rightMouseUp` are each posted
/// once, through SkyLight (the public API only when the SPI is absent). Posting
/// the same event through both transports delivered it to an AppKit view twice,
/// so one right click arrived as down, down, up, up (#4679).
pub fn right_click_at_xy_with_window_local(
    pid: i32,
    x: f64,
    y: f64,
    wx: f64,
    wy: f64,
    wid: u32,
    modifiers: &[&str],
) -> anyhow::Result<()> {
    right_click_at_xy_inner(
        pid,
        x,
        y,
        Some((wx, wy)),
        Some(wid),
        modifiers,
        CGMouseButton::Right,
    )
}

fn right_click_at_xy_inner(
    pid: i32,
    x: f64,
    y: f64,
    window_local: Option<(f64, f64)>,
    wid: Option<u32>,
    modifiers: &[&str],
    button: CGMouseButton,
) -> anyhow::Result<()> {
    use std::time::{SystemTime, UNIX_EPOCH};

    let (down_type, up_type, button_number) = match button {
        CGMouseButton::Center => (CGEventType::OtherMouseDown, CGEventType::OtherMouseUp, 2),
        _ => (CGEventType::RightMouseDown, CGEventType::RightMouseUp, 1),
    };

    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| anyhow::anyhow!("CGEventSource::new failed"))?;
    let point = CGPoint::new(x, y);
    let flags = parse_modifier_flags(modifiers);

    let click_group_id: Option<i64> = wid.map(|_| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as i64
    });

    // Build both events before anything is posted: a failure after the
    // mouse-down was sent would leave the button held and report a click
    // that reached the app as an ordinary failure.
    let down = CGEvent::new_mouse_event(source.clone(), down_type, point, button)
        .map_err(|_| anyhow::anyhow!("mouse down failed"))?;
    set_explicit_flags(&down, flags);
    let up = CGEvent::new_mouse_event(source.clone(), up_type, point, button)
        .map_err(|_| anyhow::anyhow!("mouse up failed"))?;
    set_explicit_flags(&up, flags);

    post_mouse_moved_primer(
        pid,
        &source,
        point,
        window_local,
        wid,
        click_group_id,
        MousePostMode::SkyLightPreferred,
    );
    std::thread::sleep(cua_driver_core::input_pacing::mouse_primer_settle());

    post_mouse_event_with_mode(
        pid,
        &down,
        window_local,
        wid,
        click_group_id,
        1,
        button_number,
        3,
        MousePostMode::SkyLightPreferred,
    );
    std::thread::sleep(cua_driver_core::input_pacing::click_gap());

    post_mouse_event_with_mode(
        pid,
        &up,
        window_local,
        wid,
        click_group_id,
        1,
        button_number,
        3,
        MousePostMode::SkyLightPreferred,
    );

    Ok(())
}

/// Post a mouse event to `pid`.
///
/// Matches Swift's `MouseInput.postBoth(_:toPid:)`:
/// - Fires `SLEventPostToPid` (SkyLight path — reaches backgrounded Chromium/Catalyst).
/// - Also fires `CGEvent::post_to_pid` (public path — lands on AppKit targets where
///   SkyLight mouse delivery drops).
///
/// Both are always posted in sequence regardless of whether the other succeeded.
///
/// Field stamps applied (always):
/// - f40 = `pid`  (Chromium's synthetic-event filter)
/// - `CGEventSetWindowLocation` = window-local point (if provided)
///
/// Additional stamps when `wid` is provided (Chromium window-routing fields):
/// - f1  = `click_state`    (kCGMouseEventClickState)
/// - f3  = `button_number`  (kCGMouseEventButtonNumber: 0=left, 1=right, 2=middle)
/// - f7  = 3                (kCGMouseEventSubtype = NSEventSubtypeTouch)
/// - f51 = window_id        (windowNumber, NSEvent bridge equivalent)
/// - f58 = click_group_id   (gesture coalescing across pairs)
/// - f91 = window_id        (kCGMouseEventWindowUnderMousePointer)
/// - f92 = window_id        (kCGMouseEventWindowUnderMousePointerThatCanHandleThisEvent)
///
/// `button_number` MUST match the button encoded in the event type (right-down
/// stamped with f3=0 routes as a left-click on the receiving side — this was the
/// right-click-lands-as-nothing bug). Left=0, Right=1, Middle=2.
// These arguments are the individual CGEvent fields stamped by this low-level primitive.
#[allow(clippy::too_many_arguments)]
pub(super) fn post_mouse_event(
    pid: i32,
    event: &CGEvent,
    window_local: Option<(f64, f64)>,
    wid: Option<u32>,
    click_group_id: Option<i64>,
    click_state: i64,
    button_number: i64,
    subtype: i64,
) {
    post_mouse_event_with_mode(
        pid,
        event,
        window_local,
        wid,
        click_group_id,
        click_state,
        button_number,
        subtype,
        MousePostMode::Both,
    );
}

#[allow(clippy::too_many_arguments)]
fn post_mouse_event_with_mode(
    pid: i32,
    event: &CGEvent,
    window_local: Option<(f64, f64)>,
    wid: Option<u32>,
    click_group_id: Option<i64>,
    click_state: i64,
    button_number: i64,
    subtype: i64,
    mode: MousePostMode,
) {
    let event_ptr = event.as_ptr() as *mut std::ffi::c_void;

    // Stamp window-local point for backgrounded window targeting.
    if let Some((wx, wy)) = window_local {
        crate::input::skylight::set_window_location(event_ptr, wx, wy);
    }

    // Chromium / AppKit window-routing fields — stamp when window_id is known.
    if let (Some(wid), Some(cgid)) = (wid, click_group_id) {
        let window_id = wid as i64;
        let set = |f: u32, v: i64| {
            crate::input::skylight::set_integer_field(event_ptr, f, v);
        };
        set(1, click_state); // kCGMouseEventClickState
        set(3, button_number); // kCGMouseEventButtonNumber (0=left, 1=right, 2=middle)
        set(7, subtype); // kCGMouseEventSubtype (touch for clicks, normal for drags)
        set(51, window_id); // windowNumber
        set(58, cgid); // click-group ID (gesture coalescing)
        set(91, window_id); // kCGMouseEventWindowUnderMousePointer
        set(92, window_id); // kCGMouseEventWindowUnderMousePointerThatCanHandleThisEvent
    }

    // Always stamp f40 = target pid (Chromium synthetic-event filter).
    crate::input::skylight::set_integer_field(event_ptr, 40, pid as i64);

    dispatch_mouse_event(post_route(mode, skylight_available()), pid, event);
}

/// Post a stamped `mouseMoved` to `pid` at `point` before a down/up pair.
///
/// AppKit hit-tests a button/`NSView` against the cursor-tracking state the
/// window last saw; a backgrounded window that never received a move event has
/// stale tracking state, so the synthetic `mouseDown` lands "outside" the
/// control and `-mouseDown:` never fires (the synthetic-NSButton-ignored bug).
/// A leading `mouseMoved` at the target primes that state — this is exactly the
/// Step-3 `mouseMoved` of the Swift `clickViaAuthSignedPost` recipe, which the
/// default Rust pixel path had dropped. Click-state 0 / no button (move events
/// carry no button); window-routing fields still stamped so the move reaches the
/// right backgrounded window.
fn post_mouse_moved_primer(
    pid: i32,
    source: &CGEventSource,
    point: CGPoint,
    window_local: Option<(f64, f64)>,
    wid: Option<u32>,
    click_group_id: Option<i64>,
    mode: MousePostMode,
) -> bool {
    let Ok(mv) = CGEvent::new_mouse_event(
        source.clone(),
        CGEventType::MouseMoved,
        point,
        CGMouseButton::Left,
    ) else {
        return false;
    };
    post_mouse_event_with_mode(pid, &mv, window_local, wid, click_group_id, 0, 0, 3, mode);
    true
}

/// Synthesize a targeted mouse-wheel scroll at `(screen_x, screen_y)`,
/// posted to `pid`.
///
/// This is the targeted wheel path. Unlike the keystroke path (PageDown /
/// arrow keys), which only ever drives the *focused* / page scroller, a real
/// wheel event is hit-tested by the renderer at the cursor point: whatever
/// element sits under `(screen_x, screen_y)` receives the scroll. That is the
/// only way to scroll a nested `overflow:auto` div that has no `tabindex` and
/// therefore can never take keyboard focus (verified no-op via keystrokes on
/// WKWebView's inner `scroll-tall` and WebView2).
///
/// `CGEventCreateScrollWheelEvent2` builds a line-unit event; we then anchor it
/// at the target point with `CGEventSetLocation` so the renderer routes it
/// correctly, and stamp the same background-delivery fields the click
/// primitives use (window-local point + f40 pid filter + window-routing fields)
/// so it reaches backgrounded Chromium/Catalyst/WKWebView targets.
///
/// Sign convention (macOS): a POSITIVE `delta_y_per_tick` scrolls the content
/// toward the top (reveals content ABOVE); NEGATIVE reveals content BELOW.
/// POSITIVE `delta_x_per_tick` reveals content to the LEFT; NEGATIVE to the
/// RIGHT. The direction→delta mapping lives in the `scroll` tool; this primitive
/// stays sign-agnostic (if a live target scrolls inverted, flip there).
///
/// `ticks` discrete wheel events are posted (one per notch), mirroring the
/// keystroke path's `amount` repetitions, each separated by a short gap so the
/// renderer animates per-notch instead of coalescing into a single jump.
///
/// `window_local`/`wid`: when known, stamp the window-local point and the
/// Chromium window-routing fields (f51/f91/f92) for backgrounded delivery —
/// identical in spirit to `post_mouse_event`.
// These arguments are the individual wheel-event fields used by existing callers.
#[allow(clippy::too_many_arguments)]
pub fn scroll_wheel_at_xy(
    pid: i32,
    screen_x: f64,
    screen_y: f64,
    window_local: Option<(f64, f64)>,
    wid: Option<u32>,
    delta_y_per_tick: i32,
    delta_x_per_tick: i32,
    ticks: usize,
) -> anyhow::Result<()> {
    use core_graphics::event::ScrollEventUnit;

    // Prime AppKit/WebKit's tracking state at the target before the wheel
    // gesture. Background windows can retain a stale hit-test location; a
    // nested overflow scroller then receives the wheel nowhere even though
    // the event is successfully posted to the target pid.
    let primer_source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| anyhow::anyhow!("CGEventSource::new failed"))?;
    if super::escape_abort::current_aborted() {
        return Err(anyhow::Error::new(super::escape_abort::StrokeAborted {
            inserted: 0,
            released: Vec::new(),
        }));
    }
    post_mouse_moved_primer(
        pid,
        &primer_source,
        CGPoint::new(screen_x, screen_y),
        window_local,
        wid,
        Some(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos() as i64,
        ),
        MousePostMode::Both,
    );
    if !super::escape_abort::sleep(cua_driver_core::input_pacing::mouse_primer_settle()) {
        return Err(anyhow::Error::new(super::escape_abort::StrokeAborted {
            inserted: 0,
            released: Vec::new(),
        }));
    }

    for idx in 0..ticks.max(1) {
        if super::escape_abort::current_aborted() {
            return Err(anyhow::Error::new(super::escape_abort::StrokeAborted {
                inserted: idx,
                released: Vec::new(),
            }));
        }
        // Fresh source per event, matching the click primitives.
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| anyhow::anyhow!("CGEventSource::new failed"))?;
        // wheel_count = 2 → both axes carried (vertical = wheel1/axis-1,
        // horizontal = wheel2/axis-2). Convert the driver's pixel-tuned step
        // into a bounded line delta for the event API.
        let wheel_y = (delta_y_per_tick / 120).clamp(-10, 10);
        let wheel_x = (delta_x_per_tick / 120).clamp(-10, 10);
        let event =
            CGEvent::new_scroll_event(source, ScrollEventUnit::LINE, 2, wheel_y, wheel_x, 0)
                .map_err(|_| anyhow::anyhow!("CGEvent::new_scroll_event failed"))?;
        super::tag_synthetic_event(&event);

        let event_ptr = event.as_ptr() as *mut std::ffi::c_void;

        // Anchor the event at the target screen point so the renderer's wheel
        // hit-test routes the scroll to the element under the cursor.
        unsafe { CGEventSetLocation(event_ptr, screen_x, screen_y) };

        // Background-delivery stamps (mirror post_mouse_event).
        if let Some((wx, wy)) = window_local {
            crate::input::skylight::set_window_location(event_ptr, wx, wy);
        }
        if let Some(wid) = wid {
            let window_id = wid as i64;
            let set = |f: u32, v: i64| {
                crate::input::skylight::set_integer_field(event_ptr, f, v);
            };
            set(51, window_id); // windowNumber
            set(91, window_id); // kCGMouseEventWindowUnderMousePointer
            set(92, window_id); // ...ThatCanHandleThisEvent
        }
        // f40 = target pid (Chromium synthetic-event filter).
        crate::input::skylight::set_integer_field(event_ptr, 40, pid as i64);

        // Belt+suspenders post: SkyLight reaches backgrounded Chromium/Catalyst;
        // the public path lands on AppKit/WKWebView. Mouse-class → no auth envelope.
        crate::input::skylight::post_to_pid(pid as libc::pid_t, event_ptr, false);
        event.post_to_pid(pid as libc::pid_t);

        if !super::escape_abort::sleep(std::time::Duration::from_millis(30)) {
            return Err(anyhow::Error::new(super::escape_abort::StrokeAborted {
                inserted: idx + 1,
                released: Vec::new(),
            }));
        }
    }
    Ok(())
}

extern "C" {
    /// Quartz mouse constructor with a null source, matching established
    /// foreground controller libraries and the global scroll path above.
    fn CGEventCreateMouseEvent(
        source: core_graphics::sys::CGEventSourceRef,
        event_type: core_graphics::event::CGEventType,
        point: CGPoint,
        button: core_graphics::event::CGMouseButton,
    ) -> core_graphics::sys::CGEventRef;

    /// `void CGEventSetLocation(CGEventRef event, CGPoint location)`.
    ///
    /// `CGPoint { double x, double y }` is classified as two FP eightbytes on
    /// arm64 / x86-64, so passing the two doubles as separate args is
    /// ABI-identical to passing the struct by value — the same trick the
    /// SkyLight bridge uses for `CGEventSetWindowLocation`.
    fn CGEventSetLocation(event: *mut std::ffi::c_void, x: f64, y: f64);
}

fn parse_modifier_flags(modifiers: &[&str]) -> CGEventFlags {
    let mut flags = CGEventFlags::CGEventFlagNull;
    for m in modifiers {
        match m.to_lowercase().as_str() {
            "cmd" | "command" | "super" | "meta" | "win" => {
                flags |= CGEventFlags::CGEventFlagCommand
            }
            "shift" => flags |= CGEventFlags::CGEventFlagShift,
            "option" | "alt" => flags |= CGEventFlags::CGEventFlagAlternate,
            "ctrl" | "control" => flags |= CGEventFlags::CGEventFlagControl,
            _ => {}
        }
    }
    flags
}

/// Test seam for [`dispatch_mouse_event`]. A test starts a [`Capture`] on its
/// own thread, runs a real input primitive, and reads back the transport each
/// event would have been handed to. Nothing is posted while a capture is
/// active, so the tests need no window server, target app, or TCC grant.
#[cfg(test)]
pub(crate) mod post_sink {
    use super::PostRoute;
    use core_graphics::event::{CGEvent, EventField};
    use std::cell::RefCell;

    pub(super) const MODIFIER_MASK: u64 = 0x0002_0000 // shift
        | 0x0004_0000 // control
        | 0x0008_0000 // option
        | 0x0010_0000; // command

    /// One event handed to a transport: its type name, the transport, and the
    /// button number stamped on it (0 left, 1 right, 2 middle).
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub(super) struct Posted {
        pub event: String,
        pub route: PostRoute,
        pub button: i64,
    }

    impl Posted {
        pub(super) fn new(event: &str, route: PostRoute, button: i64) -> Self {
            Self {
                event: event.to_owned(),
                route,
                button,
            }
        }
    }

    struct State {
        skylight_available: bool,
        posted: Vec<Posted>,
        /// Hardware cursor warps, which a capture also swallows.
        warps: usize,
        /// Modifier flags carried by each posted event, parallel to `posted`.
        modifiers: Vec<u64>,
        /// Click state (field 1) and event location, parallel to `posted`.
        clicks: Vec<(i64, (f64, f64))>,
        window_routing: Vec<[i64; 4]>,
        locations: Vec<(f64, f64)>,
    }

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    pub(super) struct Capture;

    impl Capture {
        /// Start capturing on this thread, with the SkyLight SPI reported as
        /// present or absent.
        pub(super) fn start(skylight_available: bool) -> Self {
            STATE.with(|state| {
                *state.borrow_mut() = Some(State {
                    skylight_available,
                    posted: Vec::new(),
                    warps: 0,
                    modifiers: Vec::new(),
                    clicks: Vec::new(),
                    window_routing: Vec::new(),
                    locations: Vec::new(),
                });
            });
            Self
        }

        /// Shift/control/option/command flags of each posted event. The rest of
        /// the flag word reflects whatever keys the developer holds while the
        /// tests run, so it is masked out.
        pub(super) fn modifiers(&self) -> Vec<u64> {
            STATE.with(|state| {
                state
                    .borrow()
                    .as_ref()
                    .map(|state| state.modifiers.clone())
                    .unwrap_or_default()
            })
        }

        pub(super) fn posted(&self) -> Vec<Posted> {
            STATE.with(|state| {
                state
                    .borrow()
                    .as_ref()
                    .map(|state| state.posted.clone())
                    .unwrap_or_default()
            })
        }

        pub(super) fn clicks(&self) -> Vec<(i64, (f64, f64))> {
            STATE.with(|state| state.borrow().as_ref().unwrap().clicks.clone())
        }

        pub(super) fn window_routing(&self) -> Vec<[i64; 4]> {
            STATE.with(|state| state.borrow().as_ref().unwrap().window_routing.clone())
        }

        /// Each posted event's screen location.
        pub(super) fn locations(&self) -> Vec<(f64, f64)> {
            STATE.with(|state| state.borrow().as_ref().unwrap().locations.clone())
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            STATE.with(|state| *state.borrow_mut() = None);
        }
    }

    /// Record a cursor warp when a capture is active; returns whether it did.
    pub(super) fn record_warp(_point: core_graphics::geometry::CGPoint) -> bool {
        STATE.with(|state| {
            let mut state = state.borrow_mut();
            let Some(state) = state.as_mut() else {
                return false;
            };
            state.warps += 1;
            true
        })
    }

    impl Capture {
        pub(super) fn warps(&self) -> usize {
            STATE.with(|state| state.borrow().as_ref().map_or(0, |state| state.warps))
        }
    }

    pub(super) fn skylight_override() -> Option<bool> {
        STATE.with(|state| {
            state
                .borrow()
                .as_ref()
                .map(|state| state.skylight_available)
        })
    }

    /// One event a primitive handed to the transport, as other modules' tests
    /// see it: its type name, click state and location.
    #[derive(Clone, Debug, PartialEq)]
    pub(crate) struct CapturedEvent {
        pub(crate) event: String,
        pub(crate) click_state: i64,
        pub(crate) location: (f64, f64),
    }

    /// Run `primitive` on this thread with posting captured (nothing reaches
    /// the window server) and return what it handed over.
    pub(crate) fn capture_events<R>(
        skylight_available: bool,
        primitive: impl FnOnce() -> R,
    ) -> (R, Vec<CapturedEvent>) {
        let capture = Capture::start(skylight_available);
        let result = primitive();
        let events = capture
            .posted()
            .into_iter()
            .zip(capture.clicks())
            .map(|(posted, (click_state, location))| CapturedEvent {
                event: posted.event,
                click_state,
                location,
            })
            .collect();
        (result, events)
    }

    /// Record `event` when a capture is active; returns whether it did.
    pub(super) fn record(route: PostRoute, event: &CGEvent) -> bool {
        STATE.with(|state| {
            let mut state = state.borrow_mut();
            let Some(state) = state.as_mut() else {
                return false;
            };
            state.posted.push(Posted {
                event: format!("{:?}", event.get_type()),
                route,
                button: event.get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER),
            });
            state
                .modifiers
                .push(event.get_flags().bits() & MODIFIER_MASK);
            let location = event.location();
            state.clicks.push((
                event.get_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE),
                (location.x, location.y),
            ));
            state
                .window_routing
                .push([51, 91, 92, 58].map(|field| event.get_integer_value_field(field)));
            let location = event.location();
            state.locations.push((location.x, location.y));
            true
        })
    }
}

#[cfg(test)]
mod tests {
    use super::post_sink::{Capture, Posted};
    use super::*;

    #[test]
    fn background_middle_click_preserves_exact_window_routing() {
        let capture = Capture::start(true);
        middle_click_at_xy_with_window_local(1, 100.0, 100.0, 10.0, 10.0, 7, &[]).unwrap();
        let routing = capture.window_routing();
        assert_eq!(routing.len(), 3);
        for fields in &routing {
            assert_eq!(&fields[..3], &[7, 7, 7]);
            assert_ne!(fields[3], 0, "window stamps require a click-group ID");
        }
        assert_eq!(routing[0][3], routing[1][3]);
        assert_eq!(routing[1][3], routing[2][3]);
        assert_eq!(
            capture.posted(),
            [
                Posted::new("MouseMoved", PostRoute::SkyLight, 0),
                Posted::new("OtherMouseDown", PostRoute::SkyLight, 2),
                Posted::new("OtherMouseUp", PostRoute::SkyLight, 2),
            ]
        );
    }

    #[test]
    fn background_middle_click_uses_public_fallback_once() {
        let capture = Capture::start(false);
        middle_click_at_xy_with_window_local(1, 100.0, 100.0, 10.0, 10.0, 7, &[]).unwrap();
        assert_eq!(
            capture.posted(),
            [
                Posted::new("MouseMoved", PostRoute::PublicPid, 0),
                Posted::new("OtherMouseDown", PostRoute::PublicPid, 2),
                Posted::new("OtherMouseUp", PostRoute::PublicPid, 2),
            ]
        );
    }

    #[test]
    fn window_less_middle_click_keeps_window_routing_unset() {
        let capture = Capture::start(true);
        middle_click_at_xy(1, 100.0, 100.0, &[]).unwrap();
        assert_eq!(capture.window_routing(), [[0; 4]; 3]);
        assert_eq!(
            capture.posted(),
            [
                Posted::new("MouseMoved", PostRoute::SkyLight, 0),
                Posted::new("OtherMouseDown", PostRoute::SkyLight, 2),
                Posted::new("OtherMouseUp", PostRoute::SkyLight, 2),
            ]
        );
    }

    /// The recheck in `click_at_xy_chromium_if` runs once, after both primers
    /// and before any button event at the target point.
    #[test]
    fn background_route_rechecks_the_target_once_before_its_first_down() {
        for count in [1, 2] {
            let plan = chromium_click_route_plan(564.0, 504.0, 394.0, 310.0, count);
            let first: Vec<usize> = plan
                .iter()
                .enumerate()
                .filter(|(_, step)| step.is_first_target_down())
                .map(|(index, _)| index)
                .collect();
            assert_eq!(first, vec![3], "count {count}");
            assert!(plan[..3].iter().all(|step| {
                step.kind == ChromiumClickEventKind::Move || step.event_location == (-1.0, -1.0)
            }));
        }
    }

    #[test]
    fn background_route_stamps_the_window_local_point_a_real_click_carries() {
        let frame = crate::tools::px_frame::WindowPxFrame {
            bounds: crate::windows::WindowBounds {
                x: 170.0,
                y: 194.0,
                width: 760.0,
                height: 460.0,
            },
            scale: 2.0,
        };
        let capture_local = (394.0, 310.0);
        let admitted_native = (capture_local.0 * frame.scale, capture_local.1 * frame.scale);
        let (screen_x, screen_y, local_x, local_y) =
            frame.to_screen(admitted_native.0, admitted_native.1);
        assert_eq!((screen_x, screen_y), (564.0, 504.0));
        assert_eq!((local_x, local_y), capture_local);

        let plan = chromium_click_route_plan(screen_x, screen_y, local_x, local_y, 1);
        assert_eq!(
            plan,
            vec![
                ChromiumClickRouteStep {
                    kind: ChromiumClickEventKind::Move,
                    event_location: (564.0, 504.0),
                    skylight_window_location: (394.0, 310.0),
                    public_window_location: (394.0, 310.0),
                    click_state: 0,
                    phase: 2,
                    button_number: 0,
                    subtype: 3,
                    delay_after_ms: 15,
                },
                ChromiumClickRouteStep {
                    kind: ChromiumClickEventKind::Down,
                    event_location: (-1.0, -1.0),
                    skylight_window_location: (-1.0, -1.0),
                    public_window_location: (-1.0, -1.0),
                    click_state: 1,
                    phase: 1,
                    button_number: 0,
                    subtype: 3,
                    delay_after_ms: 1,
                },
                ChromiumClickRouteStep {
                    kind: ChromiumClickEventKind::Up,
                    event_location: (-1.0, -1.0),
                    skylight_window_location: (-1.0, -1.0),
                    public_window_location: (-1.0, -1.0),
                    click_state: 1,
                    phase: 2,
                    button_number: 0,
                    subtype: 3,
                    delay_after_ms: 100,
                },
                ChromiumClickRouteStep {
                    kind: ChromiumClickEventKind::Down,
                    event_location: (564.0, 504.0),
                    skylight_window_location: (394.0, 310.0),
                    public_window_location: (394.0, 310.0),
                    click_state: 1,
                    phase: 3,
                    button_number: 0,
                    subtype: 3,
                    delay_after_ms: 1,
                },
                ChromiumClickRouteStep {
                    kind: ChromiumClickEventKind::Up,
                    event_location: (564.0, 504.0),
                    skylight_window_location: (394.0, 310.0),
                    public_window_location: (394.0, 310.0),
                    click_state: 1,
                    phase: 3,
                    button_number: 0,
                    subtype: 3,
                    delay_after_ms: 0,
                },
            ]
        );

        let delivered = plan
            .iter()
            .find(|step| step.kind == ChromiumClickEventKind::Down && step.phase == 3)
            .expect("target mouse-down step");
        assert_eq!(delivered.event_location, (564.0, 504.0));
        // The stamped window location is the WINDOW-LOCAL hit, not the
        // screen point: AppKit applies no screen-origin subtraction.
        assert_eq!(delivered.skylight_window_location, capture_local);
        assert_eq!(delivered.public_window_location, capture_local);
        let skylight_journal_point = delivered.skylight_window_location;
        assert_eq!(skylight_journal_point, capture_local);
        assert!((292.0..=496.0).contains(&skylight_journal_point.0));
        assert!((132.0..=310.0).contains(&skylight_journal_point.1));
    }

    #[test]
    fn macos_27_route_stamps_the_window_local_point() {
        // The route stamps the window-local point directly: a screen-point
        // stamp at (564, 504) for a window at (170, 194) would hit (564, 504)
        // inside the window instead of (394, 310).
        let plan = chromium_click_route_plan(564.0, 504.0, 394.0, 310.0, 2);
        let targets: Vec<_> = plan
            .iter()
            .filter(|step| step.phase != 1 && step.event_location != (-1.0, -1.0))
            .collect();
        assert_eq!(targets.len(), 5, "move + two down/up pairs");
        for step in targets {
            assert_eq!(step.event_location, (564.0, 504.0));
            assert_eq!(step.skylight_window_location, (394.0, 310.0));
            assert_eq!(step.public_window_location, (394.0, 310.0));
        }
        let primers: Vec<_> = plan
            .iter()
            .filter(|step| step.event_location == (-1.0, -1.0))
            .collect();
        assert_eq!(primers.len(), 2);
        for step in primers {
            assert_eq!(step.skylight_window_location, (-1.0, -1.0));
        }
    }

    #[test]
    fn foreground_drag_plan_is_one_coherent_gesture() {
        // The protection hit test sees every delivered point, not only the
        // ends: a protected window between them is found.
        let points = foreground_drag_points(0.0, 0.0, 400.0, 0.0, 4);
        assert!(points.contains(&(200.0, 0.0)), "{points:?}");
        assert_eq!(points.first(), Some(&(0.0, 0.0)));
        assert_eq!(points.last(), Some(&(400.0, 0.0)));

        let events = foreground_drag_events(10.0, 20.0, 40.0, 80.0, 3);
        let kinds: Vec<_> = events.iter().map(|event| event.kind).collect();
        assert_eq!(
            kinds,
            [
                ForegroundDragEventKind::Move,
                ForegroundDragEventKind::Down,
                ForegroundDragEventKind::Dragged,
                ForegroundDragEventKind::Dragged,
                ForegroundDragEventKind::Dragged,
                ForegroundDragEventKind::Up,
            ]
        );
        let points: Vec<_> = events
            .iter()
            .map(|event| (event.point.x, event.point.y))
            .collect();
        assert_eq!(
            points,
            [
                (10.0, 20.0),
                (10.0, 20.0),
                (20.0, 40.0),
                (30.0, 60.0),
                (40.0, 80.0),
                (40.0, 80.0),
            ]
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.kind == ForegroundDragEventKind::Up)
                .count(),
            1,
            "the HID gesture must release exactly once"
        );
        let cursor_plan: Vec<_> = events
            .iter()
            .filter(|event| {
                matches!(
                    event.kind,
                    ForegroundDragEventKind::Move | ForegroundDragEventKind::Dragged
                )
            })
            .map(|event| (event.point.x, event.point.y))
            .collect();
        assert_eq!(
            cursor_plan,
            [(10.0, 20.0), (20.0, 40.0), (30.0, 60.0), (40.0, 80.0)]
        );
    }

    #[test]
    fn foreground_drag_plan_keeps_a_drag_sample_for_zero_steps() {
        let events = foreground_drag_events(1.0, 2.0, 3.0, 4.0, 0);
        assert_eq!(events.len(), 4);
        assert_eq!(events[2].kind, ForegroundDragEventKind::Dragged);
        assert_eq!((events[2].point.x, events[2].point.y), (3.0, 4.0));
    }

    #[test]
    fn global_drag_events_use_hardware_like_source_and_button_fields() {
        use core_graphics::event::EventField;

        let point = CGPoint::new(10.0, 20.0);
        let cases = [
            (CGEventType::LeftMouseDown, 1, 1.0),
            (CGEventType::LeftMouseDragged, 1, 1.0),
            (CGEventType::LeftMouseUp, 0, 0.0),
        ];
        for (event_type, click_state, pressure) in cases {
            let event = new_global_mouse_event(event_type, point, CGMouseButton::Left).unwrap();
            assert_eq!(
                event.get_integer_value_field(EventField::EVENT_SOURCE_STATE_ID),
                CGEventSourceStateID::CombinedSessionState as i64
            );
            assert_eq!(
                event.get_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE),
                click_state
            );
            assert_eq!(
                event.get_double_value_field(EventField::MOUSE_EVENT_PRESSURE),
                pressure
            );
        }
    }

    #[test]
    fn skylight_preferred_posts_once_and_never_through_both_transports() {
        use MousePostMode::*;
        use PostRoute::*;
        assert_eq!(post_route(SkyLightPreferred, true), SkyLight);
        assert_eq!(
            post_route(SkyLightPreferred, false),
            PublicPid,
            "the public API is only a fallback for a missing SPI"
        );
        for available in [true, false] {
            assert_eq!(post_route(PublicOnly, available), PublicPid);
            assert_eq!(post_route(HidOnly, available), Hid);
        }
    }

    /// The left background click has posted each event once since the
    /// duplicate-delivery fix. This pins that sequence so the other pointer
    /// primitives can be held to the same shape.
    #[test]
    fn background_left_click_posts_one_move_and_one_down_up_pair_through_skylight() {
        let capture = Capture::start(true);
        click_at_xy_chromium(1, 100.0, 100.0, 10.0, 10.0, 7, 1, &[]).unwrap();
        assert_eq!(
            capture.posted(),
            [
                Posted::new("MouseMoved", PostRoute::SkyLight, 0),
                // Off-screen primer pair that satisfies Chromium's activation gate.
                Posted::new("LeftMouseDown", PostRoute::SkyLight, 0),
                Posted::new("LeftMouseUp", PostRoute::SkyLight, 0),
                Posted::new("LeftMouseDown", PostRoute::SkyLight, 0),
                Posted::new("LeftMouseUp", PostRoute::SkyLight, 0),
            ]
        );
    }

    #[test]
    fn background_left_click_falls_back_to_the_public_api_once_without_the_spi() {
        let capture = Capture::start(false);
        click_at_xy_chromium(1, 100.0, 100.0, 10.0, 10.0, 7, 1, &[]).unwrap();
        let posted = capture.posted();
        assert_eq!(posted.len(), 5);
        assert!(posted.iter().all(|p| p.route == PostRoute::PublicPid));
    }

    /// The check before the first target down sees the move and primer
    /// already sent; when it fails no target down goes out.
    #[test]
    fn pre_target_check_stops_the_target_after_preparation() {
        let mut target_sends = 0;
        let result = check_before_target(&mut || anyhow::bail!("sheet appeared"), 1)
            .map(|()| target_sends += 1);
        assert_eq!(
            result
                .unwrap_err()
                .downcast_ref::<TargetCheckFailed>()
                .unwrap()
                .events_sent,
            1
        );
        assert_eq!(target_sends, 0);
    }

    #[test]
    fn a_failed_target_check_stops_before_the_first_target_click() {
        for (delivery, sent) in [
            (WindowClickDelivery::Background, 3),
            (WindowClickDelivery::Foreground, 1),
        ] {
            let capture = Capture::start(true);
            let mut checks = 0;
            let error = click_at_xy_with_window_local_checked(
                1,
                (100.0, 100.0),
                (10.0, 10.0),
                7,
                2,
                &[],
                delivery,
                &mut || {
                    checks += 1;
                    anyhow::bail!("moved")
                },
            )
            .unwrap_err();
            let failed = error
                .downcast_ref::<TargetCheckFailed>()
                .expect("check failure");
            assert_eq!(failed.events_sent, sent);
            assert_eq!(checks, 1);
            assert_eq!(capture.posted().len(), sent);
            // Only the move (click state 0) reached the target point.
            assert!(capture
                .clicks()
                .iter()
                .all(|(state, location)| *location != (100.0, 100.0) || *state == 0));
        }
    }

    #[test]
    fn a_passing_target_check_runs_once_before_the_target_clicks() {
        let capture = Capture::start(true);
        let mut seen = None;
        click_at_xy_with_window_local_checked(
            1,
            (100.0, 100.0),
            (10.0, 10.0),
            7,
            2,
            &[],
            WindowClickDelivery::Background,
            &mut || {
                seen = Some(capture.posted().len());
                Ok(())
            },
        )
        .unwrap();
        // Checked once, after the move and the primer pair.
        assert_eq!(seen, Some(3));
        let targets: Vec<i64> = capture
            .clicks()
            .iter()
            .filter(|(_, location)| *location == (100.0, 100.0))
            .map(|(state, _)| *state)
            .collect();
        // The move at the target (state 0), then two pairs.
        assert_eq!(targets, [0, 1, 1, 2, 2]);
    }

    /// A background click asks for 1, 2 or 3 target pairs and gets exactly
    /// that many, with click state 1..N, after the one off-screen primer pair.
    #[test]
    fn background_route_plan_has_one_target_pair_per_requested_click() {
        for count in 1..=3 {
            let plan = chromium_click_route_plan(100.0, 100.0, 10.0, 10.0, count);
            let targets: Vec<(ChromiumClickEventKind, i64)> = plan
                .iter()
                .filter(|step| step.phase == 3)
                .map(|step| (step.kind, step.click_state))
                .collect();
            let expected: Vec<(ChromiumClickEventKind, i64)> = (1..=count as i64)
                .flat_map(|state| {
                    [
                        (ChromiumClickEventKind::Down, state),
                        (ChromiumClickEventKind::Up, state),
                    ]
                })
                .collect();
            assert_eq!(targets, expected, "count {count}");
            let primers = plan
                .iter()
                .filter(|step| step.event_location == (-1.0, -1.0));
            assert_eq!(primers.count(), 2, "one primer down/up for count {count}");
        }
    }

    #[test]
    fn background_pixel_tool_route_only_delays_between_target_pairs() {
        for count in 1..=3 {
            let plan = background_pixel_tool_route_plan(100.0, 100.0, 10.0, 10.0, count);
            let delays: Vec<u64> = plan
                .iter()
                .filter_map(|step| (step.delay_after_ms != 0).then_some(step.delay_after_ms))
                .collect();
            assert_eq!(delays, vec![1; count - 1], "count {count}");
        }
    }

    #[test]
    fn background_pixel_tool_posts_target_pairs_with_window_fields() {
        for available in [true, false] {
            for count in [1, 3] {
                let capture = Capture::start(available);
                click_background_pixel_fast(
                    1,
                    (100.0, 100.0),
                    (10.0, 10.0),
                    7,
                    count,
                    &[],
                    &mut no_target_check,
                )
                .unwrap();
                let clicks = capture.clicks();
                let target_states: Vec<_> = clicks
                    .iter()
                    .filter(|(_, location)| *location == (100.0, 100.0))
                    .map(|(state, _)| *state)
                    .collect();
                let expected: Vec<_> = std::iter::once(0)
                    .chain((1..=count as i64).flat_map(|state| [state, state]))
                    .collect();
                assert_eq!(target_states, expected);
                assert!(capture
                    .window_routing()
                    .iter()
                    .all(|fields| fields[..3] == [7, 7, 7]));
                let route = if available {
                    PostRoute::SkyLight
                } else {
                    PostRoute::PublicPid
                };
                assert!(capture.posted().iter().all(|event| event.route == route));
            }
        }
    }

    #[test]
    fn fast_background_pixel_target_check_refuses_before_target_down() {
        let capture = Capture::start(true);
        let mut checks = 0;
        let error =
            click_background_pixel_fast(1, (100.0, 100.0), (10.0, 10.0), 7, 2, &[], &mut || {
                checks += 1;
                anyhow::bail!("moved")
            })
            .unwrap_err();
        assert_eq!(checks, 1);
        assert_eq!(
            error
                .downcast_ref::<TargetCheckFailed>()
                .unwrap()
                .events_sent,
            3
        );
        assert_eq!(capture.posted().len(), 3);
    }

    #[test]
    fn background_pixel_tool_records_only_inter_pair_sleeps() {
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState).unwrap();
        for count in [1, 3] {
            let _capture = Capture::start(true);
            let mut sleeps = Vec::new();
            click_at_xy_chromium_with(
                1,
                (100.0, 100.0),
                (10.0, 10.0),
                7,
                count,
                &[],
                &mut no_target_check,
                &|| true,
                true,
                &mut |duration| sleeps.push(duration),
                |kind, location| {
                    CGEvent::new_mouse_event(
                        source.clone(),
                        kind,
                        CGPoint::new(location.0, location.1),
                        CGMouseButton::Left,
                    )
                    .map_err(|_| ())
                },
            )
            .unwrap();
            assert_eq!(sleeps, vec![std::time::Duration::from_millis(1); count - 1]);
        }
    }

    /// Every event is built before the first is handed over: a factory that
    /// fails at any position leaves the transport untouched.
    #[test]
    fn a_background_click_whose_event_creation_fails_hands_nothing_over() {
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState).unwrap();
        let events = chromium_click_route_plan(100.0, 100.0, 10.0, 10.0, 2).len();
        for failing in 0..events {
            let capture = Capture::start(true);
            let mut made = 0;
            let result = click_at_xy_chromium_with(
                1,
                (100.0, 100.0),
                (10.0, 10.0),
                7,
                2,
                &[],
                &mut no_target_check,
                &|| true,
                false,
                &mut std::thread::sleep,
                |event_type, location| {
                    made += 1;
                    if made == failing + 1 {
                        return Err(());
                    }
                    CGEvent::new_mouse_event(
                        source.clone(),
                        event_type,
                        CGPoint::new(location.0, location.1),
                        CGMouseButton::Left,
                    )
                    .map_err(|_| ())
                },
            );
            assert!(result.is_err(), "failure at event {failing}");
            assert!(capture.posted().is_empty(), "failure at event {failing}");
        }
    }

    #[test]
    fn background_right_click_posts_one_move_and_one_down_up_pair_through_skylight() {
        let capture = Capture::start(true);
        right_click_at_xy_with_window_local(1, 100.0, 100.0, 10.0, 10.0, 7, &[]).unwrap();
        assert_eq!(
            capture.posted(),
            [
                Posted::new("MouseMoved", PostRoute::SkyLight, 0),
                Posted::new("RightMouseDown", PostRoute::SkyLight, 1),
                Posted::new("RightMouseUp", PostRoute::SkyLight, 1),
            ]
        );
    }

    #[test]
    fn background_right_click_falls_back_to_the_public_api_once_without_the_spi() {
        let capture = Capture::start(false);
        right_click_at_xy_with_window_local(1, 100.0, 100.0, 10.0, 10.0, 7, &[]).unwrap();
        assert_eq!(
            capture.posted(),
            [
                Posted::new("MouseMoved", PostRoute::PublicPid, 0),
                Posted::new("RightMouseDown", PostRoute::PublicPid, 1),
                Posted::new("RightMouseUp", PostRoute::PublicPid, 1),
            ]
        );
    }

    #[test]
    fn desktop_pointer_move_posts_one_hid_mouse_moved_at_the_target() {
        // Only the post half: the warp half would move the host's pointer.
        let capture = Capture::start(true);
        post_pointer_moved(CGPoint::new(163.0, 159.0)).unwrap();
        assert_eq!(
            capture.posted(),
            [Posted::new("MouseMoved", PostRoute::Hid, 0)]
        );
    }

    #[test]
    fn window_less_right_click_posts_one_down_up_pair() {
        let capture = Capture::start(true);
        right_click_at_xy(1, 100.0, 100.0, &[]).unwrap();
        let events: Vec<_> = capture
            .posted()
            .into_iter()
            .map(|p| (p.event, p.route))
            .collect();
        assert_eq!(
            events,
            [
                ("MouseMoved".to_owned(), PostRoute::SkyLight),
                ("RightMouseDown".to_owned(), PostRoute::SkyLight),
                ("RightMouseUp".to_owned(), PostRoute::SkyLight),
            ]
        );
    }

    #[test]
    fn right_click_modifiers_ride_on_the_single_down_and_up() {
        let capture = Capture::start(true);
        right_click_at_xy_with_window_local(1, 100.0, 100.0, 10.0, 10.0, 7, &["cmd", "shift"])
            .unwrap();
        let posted = capture.posted();
        let modifiers = capture.modifiers();
        let names: Vec<_> = posted.iter().map(|p| p.event.as_str()).collect();
        assert_eq!(names, ["MouseMoved", "RightMouseDown", "RightMouseUp"]);
        let expected =
            CGEventFlags::CGEventFlagCommand.bits() | CGEventFlags::CGEventFlagShift.bits();
        assert_eq!(&modifiers[1..], [expected, expected]);
    }
    #[test]
    fn background_drag_plan_is_one_gesture_from_start_to_drop() {
        use BackgroundDragEventKind::*;
        let plan = background_drag_plan((100.0, 200.0), (300.0, 100.0), 4, 400);
        let kinds: Vec<_> = plan.iter().map(|step| step.kind).collect();
        assert_eq!(
            kinds,
            [Move, PrimerDown, PrimerUp, Down, Dragged, Dragged, Dragged, Dragged, Up]
        );
        assert_eq!(plan[0].point, (100.0, 200.0));
        assert_eq!(
            plan[1].point,
            (-1.0, -1.0),
            "the primer click stays off-screen"
        );
        assert_eq!(plan[3].point, (100.0, 200.0));
        assert_eq!(plan[4].point, (150.0, 175.0));
        assert_eq!(
            plan[7].point,
            (300.0, 100.0),
            "the last drag lands on the drop point"
        );
        assert_eq!(plan[8].point, (300.0, 100.0));
        for step in &plan[3..] {
            assert_eq!(step.phase, 3, "down, drags and up share one gesture phase");
            assert_eq!(step.click_state, 1);
        }
        assert_eq!(plan[4].delay_after_ms, 100);
        assert!(
            plan[7].delay_after_ms >= 50,
            "the drop point settles before release"
        );
    }

    #[test]
    fn background_drag_plan_keeps_one_drag_for_zero_steps() {
        let plan = background_drag_plan((0.0, 0.0), (10.0, 0.0), 0, 0);
        let drags: Vec<_> = plan
            .iter()
            .filter(|step| step.kind == BackgroundDragEventKind::Dragged)
            .collect();
        assert_eq!(drags.len(), 1);
        assert_eq!(drags[0].point, (10.0, 0.0));
    }

    /// upstream #7372: WindowServer reads a pid-routed event's stamp as a
    /// window-local point only on macOS 27+ (`window_location_is_window_local`,
    /// the click route's gate); before that it reads the screen point, so a
    /// window-local stamp lands offset by the window's origin. The off-screen
    /// primers keep (-1, -1) either way.
    #[test]
    fn background_drag_stamps_window_local_points_only_where_window_server_reads_them() {
        let origin = (170.0, 194.0);
        assert_eq!(
            background_stamp((270.0, 294.0), origin, false, true),
            (100.0, 100.0)
        );
        assert_eq!(
            background_stamp((270.0, 294.0), origin, false, false),
            (270.0, 294.0)
        );
        for window_local in [true, false] {
            assert_eq!(
                background_stamp((-1.0, -1.0), origin, true, window_local),
                (-1.0, -1.0)
            );
        }
    }

    #[test]
    fn background_drag_posts_each_event_once_to_the_pid_with_window_routing() {
        let capture = Capture::start(true);
        let mut observed = Vec::new();
        drag_at_xy_background_with_origin(
            42,
            (100.0, 100.0),
            (200.0, 100.0),
            7,
            0,
            2,
            &["shift"],
            DragButton::Left,
            |x, y| observed.push((x, y)),
            || true,
            (0.0, 0.0),
        )
        .unwrap();
        let posted = capture.posted();
        let events: Vec<_> = posted.iter().map(|posted| posted.event.as_str()).collect();
        assert_eq!(
            events,
            [
                "MouseMoved",
                "LeftMouseDown",
                "LeftMouseUp",
                "LeftMouseDown",
                "LeftMouseDragged",
                "LeftMouseDragged",
                "LeftMouseUp"
            ]
        );
        assert!(
            posted
                .iter()
                .all(|posted| posted.route == PostRoute::SkyLight),
            "a background drag never reaches the HID tap or a second transport"
        );
        let routing = capture.window_routing();
        let gesture = routing[0][3];
        for fields in routing {
            assert_eq!(
                &fields[..3],
                &[7, 7, 7],
                "every event names the exact window"
            );
            assert_eq!(fields[3], gesture, "every event carries one gesture ID");
        }
        assert!(capture
            .modifiers()
            .iter()
            .all(|flags| *flags == 0x0002_0000));
        assert_eq!(observed, [(100.0, 100.0), (150.0, 100.0), (200.0, 100.0)]);
    }

    #[test]
    fn background_right_drag_uses_right_button_events_and_public_fallback() {
        let capture = Capture::start(false);
        drag_at_xy_background_with_origin(
            42,
            (0.0, 0.0),
            (10.0, 10.0),
            7,
            0,
            1,
            &[],
            DragButton::Right,
            |_, _| {},
            || true,
            (0.0, 0.0),
        )
        .unwrap();
        let posted = capture.posted();
        assert!(posted
            .iter()
            .all(|posted| posted.route == PostRoute::PublicPid));
        let gesture: Vec<_> = posted[3..]
            .iter()
            .map(|posted| (posted.event.as_str(), posted.button))
            .collect();
        assert_eq!(
            gesture,
            [
                ("RightMouseDown", 1),
                ("RightMouseDragged", 1),
                ("RightMouseUp", 1)
            ]
        );
    }

    #[test]
    fn background_drag_stopped_early_releases_where_it_stands() {
        let capture = Capture::start(true);
        let mut checks = 0;
        let outcome = drag_at_xy_background_with_origin(
            42,
            (0.0, 0.0),
            (100.0, 0.0),
            7,
            0,
            4,
            &[],
            DragButton::Left,
            |_, _| {},
            || {
                checks += 1;
                checks < 2
            },
            (0.0, 0.0),
        )
        .unwrap();
        assert_eq!(
            outcome,
            BackgroundDragOutcome::StoppedEarly { at: (50.0, 0.0) }
        );
        let events: Vec<_> = capture
            .posted()
            .iter()
            .map(|posted| posted.event.clone())
            .collect();
        assert_eq!(
            events[3..],
            [
                "LeftMouseDown",
                "LeftMouseDragged",
                "LeftMouseDragged",
                "LeftMouseUp"
            ]
        );
    }

    /// A drag-and-drop session that shows after the second step: the path is
    /// cut there, the drag moves straight to the drop point and repeats there
    /// until the session ends, and the release goes out at the drop point.
    #[test]
    fn background_drag_session_holds_the_drop_point_until_it_ends() {
        let capture = Capture::start(true);
        let mut checks = 0;
        let outcome = drag_at_xy_background_session_with_origin(
            42,
            (0.0, 0.0),
            (100.0, 0.0),
            7,
            0,
            4,
            &[],
            DragButton::Left,
            |_, _| {},
            || {
                checks += 1;
                // Not open after step 1; open after step 2 and for two
                // holds at the drop point; closed after the third.
                (2..=4).contains(&checks)
            },
            (0.0, 0.0),
        )
        .unwrap();
        assert_eq!(outcome, BackgroundDragOutcome::DragSession { ended: true });
        let gesture: Vec<_> = capture.posted()[3..]
            .iter()
            .map(|posted| posted.event.clone())
            .zip(capture.locations()[3..].iter().copied())
            .collect();
        let at = |event: &str, x: f64| (event.to_owned(), (x, 0.0));
        assert_eq!(
            gesture,
            [
                at("LeftMouseDown", 0.0),
                at("LeftMouseDragged", 25.0),
                at("LeftMouseDragged", 50.0),
                at("LeftMouseDragged", 100.0),
                at("LeftMouseDragged", 100.0),
                at("LeftMouseDragged", 100.0),
                at("LeftMouseUp", 100.0),
            ],
            "the rest of the path is skipped and every later event is at the drop point"
        );
    }

    #[test]
    fn background_drag_session_that_never_ends_reports_it() {
        let capture = Capture::start(true);
        let outcome = drag_at_xy_background_session_with_origin(
            42,
            (0.0, 0.0),
            (100.0, 0.0),
            7,
            0,
            2,
            &[],
            DragButton::Left,
            |_, _| {},
            || true,
            (0.0, 0.0),
        )
        .unwrap();
        assert_eq!(outcome, BackgroundDragOutcome::DragSession { ended: false });
        assert_eq!(capture.posted().last().unwrap().event, "LeftMouseUp");
        assert_eq!(capture.locations().last(), Some(&(100.0, 0.0)));
    }

    /// Every global-HID pointer primitive checks for a security prompt before
    /// its first warp or event. Removing one of those checks fails here.
    #[test]
    #[ignore = "live: calls CGAssociateMouseAndMouseCursorPosition; runs alone in the macOS live lane"]
    fn hid_pointer_primitives_send_nothing_onto_a_security_prompt() {
        use crate::security_prompt::{fixture::PromptShown, PromptProtected};
        type Primitive = fn(PromptInput) -> anyhow::Result<()>;
        let primitives: [(&str, Primitive); 7] = [
            ("click_at_xy_desktop", |prompt| {
                click_at_xy_desktop(prompt, 5.0, 5.0, 1, "left")
            }),
            ("click_at_xy_desktop_with_modifiers", |prompt| {
                click_at_xy_desktop_with_modifiers(prompt, 5.0, 5.0, 1, "right", &[])
            }),
            (
                "click_at_xy_desktop_with_modifiers_preserving_cursor",
                |prompt| {
                    click_at_xy_desktop_with_modifiers_preserving_cursor(
                        prompt,
                        5.0,
                        5.0,
                        1,
                        "middle",
                        &[],
                    )
                },
            ),
            ("click_at_xy_desktop_preserving_cursor", |prompt| {
                click_at_xy_desktop_preserving_cursor(prompt, 5.0, 5.0)
            }),
            ("scroll_wheel_desktop", |prompt| {
                scroll_wheel_desktop(prompt, 5.0, 5.0, -12, 0, 1)
            }),
            ("drag_at_xy_foreground_observed", |prompt| {
                drag_at_xy_foreground_observed(
                    prompt,
                    5.0,
                    5.0,
                    6.0,
                    6.0,
                    0,
                    1,
                    &[],
                    DragButton::Left,
                    |_, _| {},
                )
            }),
            ("drag_at_xy_observed (foreground HID)", |prompt| {
                drag_at_xy_observed(
                    prompt,
                    1,
                    5.0,
                    5.0,
                    6.0,
                    6.0,
                    None,
                    None,
                    Some(7),
                    0,
                    1,
                    &[],
                    DragButton::Left,
                    true,
                    |_, _| {},
                )
            }),
        ];
        let _prompt = PromptShown::start();
        for (name, primitive) in primitives {
            let capture = Capture::start(true);
            let error = primitive(PromptInput::Refuse).expect_err(name);
            assert_eq!(
                error
                    .downcast_ref::<PromptProtected>()
                    .map(|p| p.owner.as_str()),
                Some("SecurityAgent"),
                "{name}: {error}"
            );
            assert!(capture.posted().is_empty(), "{name} posted onto the prompt");
            assert_eq!(capture.warps(), 0, "{name} moved the cursor");
            drop(capture);

            // Unrestricted mode lifts the refusal: the same call goes out.
            let capture = Capture::start(true);
            primitive(PromptInput::Allow).unwrap_or_else(|error| panic!("{name}: {error}"));
            assert!(
                !capture.posted().is_empty(),
                "{name} sent nothing when allowed"
            );
            assert!(
                capture.posted().iter().all(|p| p.route == PostRoute::Hid),
                "{name} left the HID queue"
            );
        }
    }

    /// A HID drag presses at its start and releases at its end: either one
    /// on a prompt answers it, so each endpoint is checked on its own.
    #[test]
    #[ignore = "live: calls CGAssociateMouseAndMouseCursorPosition; runs alone in the macOS live lane"]
    fn a_hid_drag_is_refused_when_either_end_is_on_a_prompt() {
        use crate::security_prompt::{fixture::PromptShown, PromptProtected};
        // The prompt covers (100..200, 100..200); the other end is off it.
        let _prompt = PromptShown::over((100.0, 100.0, 100.0, 100.0));
        for (from, to) in [
            ((150.0, 150.0), (10.0, 10.0)),
            ((10.0, 10.0), (150.0, 150.0)),
        ] {
            for window_drag in [false, true] {
                let capture = Capture::start(true);
                let result = if window_drag {
                    drag_at_xy_observed(
                        PromptInput::Refuse,
                        1,
                        from.0,
                        from.1,
                        to.0,
                        to.1,
                        None,
                        None,
                        Some(7),
                        0,
                        1,
                        &[],
                        DragButton::Left,
                        true,
                        |_, _| {},
                    )
                } else {
                    drag_at_xy_foreground_observed(
                        PromptInput::Refuse,
                        from.0,
                        from.1,
                        to.0,
                        to.1,
                        0,
                        1,
                        &[],
                        DragButton::Left,
                        |_, _| {},
                    )
                };
                let error = result.expect_err("a drag onto or off a prompt is refused");
                assert!(error.is::<PromptProtected>(), "{error}");
                assert!(capture.posted().is_empty(), "{from:?}->{to:?} posted");
                assert_eq!(capture.warps(), 0);
            }
        }
        // Clear of the prompt at both ends, the drag goes out.
        let capture = Capture::start(true);
        drag_at_xy_foreground_observed(
            PromptInput::Refuse,
            10.0,
            10.0,
            20.0,
            20.0,
            0,
            1,
            &[],
            DragButton::Left,
            |_, _| {},
        )
        .unwrap();
        assert!(!capture.posted().is_empty());
    }

    #[test]
    fn window_less_background_drag_is_refused_before_posting() {
        let capture = Capture::start(true);
        let error = drag_at_xy_observed(
            PromptInput::Refuse,
            42,
            0.0,
            0.0,
            10.0,
            10.0,
            None,
            None,
            None,
            0,
            1,
            &[],
            DragButton::Left,
            false,
            |_, _| {},
        )
        .unwrap_err();
        assert!(error.to_string().contains("window_id"));
        assert!(capture.posted().is_empty());
    }
}

#[cfg(test)]
mod explicit_flags_tests {
    use super::*;

    #[test]
    fn explicit_flags_clear_an_inherited_modifier() {
        let source = CGEventSource::new(CGEventSourceStateID::Private).expect("event source");
        let event = CGEvent::new_mouse_event(
            source,
            CGEventType::LeftMouseDown,
            core_graphics::geometry::CGPoint::new(10.0, 10.0),
            CGMouseButton::Left,
        )
        .expect("mouse event");
        // As if the HID state had Control down when the event was made.
        event.set_flags(CGEventFlags::CGEventFlagControl);
        set_explicit_flags(&event, CGEventFlags::CGEventFlagNull);
        assert_eq!(event.get_flags(), CGEventFlags::CGEventFlagNull);
        set_explicit_flags(&event, CGEventFlags::CGEventFlagCommand);
        assert_eq!(event.get_flags(), CGEventFlags::CGEventFlagCommand);
        assert_eq!(
            event.get_integer_value_field(core_graphics::event::EventField::EVENT_SOURCE_USER_DATA),
            crate::input::GOAT_CUA_EVENT_USER_DATA
        );
        let global = new_global_mouse_event(
            CGEventType::MouseMoved,
            core_graphics::geometry::CGPoint::new(5.0, 5.0),
            CGMouseButton::Left,
        )
        .expect("global mouse event");
        assert_eq!(
            global
                .get_integer_value_field(core_graphics::event::EventField::EVENT_SOURCE_USER_DATA),
            crate::input::GOAT_CUA_EVENT_USER_DATA
        );
    }
}
