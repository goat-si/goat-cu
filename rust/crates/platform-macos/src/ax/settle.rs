// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `AXObserver`-backed quiet-window settle for macOS accessibility trees.
//!
//! Subscribes to key UI mutation notifications on a target process's
//! `AXUIElementRef` and pumps the current thread's `CFRunLoop` in bounded
//! slices until a quiet window elapses with no meaningful changes, a hard
//! deadline expires, or the target process exits.
//!
//! No background threads are spawned; the observer is registered and torn down
//! deterministically on the calling thread via RAII.

use std::cell::RefCell;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::time::{Duration, Instant};

use core_foundation::{
    base::{CFRelease, CFTypeRef, TCFType},
    runloop::{
        kCFRunLoopDefaultMode, CFRunLoopAddSource, CFRunLoopGetCurrent, CFRunLoopRemoveSource,
        CFRunLoopRunInMode,
    },
    string::CFString,
};

use super::bindings::{
    copy_string_attr, kAXErrorNotificationAlreadyRegistered, kAXErrorNotificationUnsupported,
    kAXErrorSuccess, AXObserverAddNotification, AXObserverCreate, AXObserverGetRunLoopSource,
    AXObserverRef, AXObserverRemoveNotification, AXUIElementCreateApplication, AXUIElementRef,
    AXUIElementSetMessagingTimeout,
};

/// Polling slice for native AppKit applications.
pub const SETTLE_POLL_NATIVE: Duration = Duration::from_millis(100);
/// Polling slice for web-like (browser / Electron) applications.
pub const SETTLE_POLL_WEB_LIKE: Duration = Duration::from_millis(250);
/// Required quiet interval after the last meaningful AX notification.
pub const SETTLE_QUIET_WINDOW: Duration = Duration::from_millis(250);
/// Hard upper bound so a perpetually animating app cannot stall callers.
pub const SETTLE_HARD_LIMIT: Duration = Duration::from_millis(5_000);
/// Hard cap for caller-requested `settle_before_read_ms` on `get_window_state`.
pub const MAX_SETTLE_BEFORE_READ_MS: u64 = 500;

/// Build a bounded [`SettleConfig`] for a pre-read settle request (`0..=500 ms`).
pub fn settle_config_for_budget(max_ms: u64, web_like: bool) -> SettleConfig {
    let capped = max_ms.min(MAX_SETTLE_BEFORE_READ_MS);
    let hard_limit = Duration::from_millis(capped);
    let quiet_window = Duration::from_millis(capped.min(250));
    let poll_interval = if web_like {
        Duration::from_millis(capped.clamp(5, 100))
    } else {
        Duration::from_millis(capped.clamp(5, 50))
    };
    SettleConfig {
        quiet_window,
        hard_limit,
        poll_interval,
    }
}

/// Wait up to `max_ms` (capped at [`MAX_SETTLE_BEFORE_READ_MS`]) for `pid`'s
/// accessibility tree to quiet before reading. Returns immediately without
/// invoking CoreFoundation when `max_ms == 0`.
pub fn settle_target_ax(pid: i32, max_ms: u64, web_like: bool) -> SettleOutcome {
    if max_ms == 0 {
        return SettleOutcome::Quiet {
            elapsed_ms: 0,
            events_seen: 0,
        };
    }
    let config = settle_config_for_budget(max_ms, web_like);
    wait_for_ax_settle(pid, config)
}

/// Ten UI stabilization notifications watched by `AXObserver`.
///
/// Repeated `AXTitleChanged` events carrying the exact same title string are
/// filtered out so clock/status spinners do not starve the quiet window.
pub const SETTLE_NOTIFICATIONS: [&str; 10] = [
    "AXTitleChanged",
    "AXLayoutChanged",
    "AXFocusedWindowChanged",
    "AXFocusedUIElementChanged",
    "AXElementBusyChanged",
    "AXMenuOpened",
    "AXSheetCreated",
    "AXWindowCreated",
    "AXCreated",
    "AXUIElementDestroyed",
];

/// Timing parameters for [`SettleTracker`] and [`wait_for_ax_settle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettleConfig {
    pub quiet_window: Duration,
    pub hard_limit: Duration,
    pub poll_interval: Duration,
}

impl SettleConfig {
    pub fn native() -> Self {
        Self {
            quiet_window: SETTLE_QUIET_WINDOW,
            hard_limit: SETTLE_HARD_LIMIT,
            poll_interval: SETTLE_POLL_NATIVE,
        }
    }

    pub fn web_like() -> Self {
        Self {
            quiet_window: SETTLE_QUIET_WINDOW,
            hard_limit: SETTLE_HARD_LIMIT,
            poll_interval: SETTLE_POLL_WEB_LIKE,
        }
    }
}

impl Default for SettleConfig {
    fn default() -> Self {
        Self::native()
    }
}

/// Terminal outcome of an `AXObserver` settle wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleOutcome {
    Quiet { elapsed_ms: u64, events_seen: u32 },
    TimedOut { elapsed_ms: u64, events_seen: u32 },
    Abandoned,
}

/// Pure, deterministic state machine for quiet-window settlement.
#[derive(Debug, Clone)]
pub struct SettleTracker {
    config: SettleConfig,
    started_at: Instant,
    last_activity_at: Instant,
    events_seen: u32,
    last_title: Option<String>,
    abandoned: bool,
}

impl SettleTracker {
    pub fn new(config: SettleConfig, now: Instant) -> Self {
        Self {
            config,
            started_at: now,
            last_activity_at: now,
            events_seen: 0,
            last_title: None,
            abandoned: false,
        }
    }

    /// Record an observed AX notification.
    ///
    /// Returns `true` if the notification counted as meaningful UI activity
    /// (resetting the quiet timer), or `false` if it was suppressed as a
    /// duplicate `AXTitleChanged` spam event.
    pub fn record_event(&mut self, notification: &str, title: Option<&str>, now: Instant) -> bool {
        if notification == "AXTitleChanged" {
            if let Some(current) = title {
                if self.last_title.as_deref() == Some(current) {
                    return false;
                }
                self.last_title = Some(current.to_owned());
            }
        }
        self.events_seen = self.events_seen.saturating_add(1);
        if now > self.last_activity_at {
            self.last_activity_at = now;
        }
        true
    }

    pub fn mark_abandoned(&mut self) {
        self.abandoned = true;
    }

    pub fn events_seen(&self) -> u32 {
        self.events_seen
    }

    /// Check whether the settle wait has reached a terminal state at `now`.
    pub fn poll(&self, now: Instant) -> Option<SettleOutcome> {
        if self.abandoned {
            return Some(SettleOutcome::Abandoned);
        }
        let elapsed_ms = now
            .saturating_duration_since(self.started_at)
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        if now.saturating_duration_since(self.last_activity_at) >= self.config.quiet_window {
            return Some(SettleOutcome::Quiet {
                elapsed_ms,
                events_seen: self.events_seen,
            });
        }
        if now.saturating_duration_since(self.started_at) >= self.config.hard_limit {
            return Some(SettleOutcome::TimedOut {
                elapsed_ms,
                events_seen: self.events_seen,
            });
        }
        None
    }

    /// Bounded run-loop slice duration to sleep/pump before the next poll.
    pub fn next_slice(&self, now: Instant) -> Duration {
        let quiet_rem = self
            .config
            .quiet_window
            .saturating_sub(now.saturating_duration_since(self.last_activity_at));
        let hard_rem = self
            .config
            .hard_limit
            .saturating_sub(now.saturating_duration_since(self.started_at));
        self.config
            .poll_interval
            .min(quiet_rem)
            .min(hard_rem)
            .max(Duration::from_millis(5))
    }
}

struct ObserverContext {
    tracker: RefCell<SettleTracker>,
}

unsafe extern "C" fn ax_settle_callback(
    _observer: AXObserverRef,
    element: AXUIElementRef,
    notification: core_foundation::string::CFStringRef,
    refcon: *mut c_void,
) {
    if refcon.is_null() || notification.is_null() {
        return;
    }
    let ctx = &*(refcon as *const ObserverContext);
    let notif = CFString::wrap_under_get_rule(notification).to_string();
    let title = if notif == "AXTitleChanged" && !element.is_null() {
        let _ = AXUIElementSetMessagingTimeout(element, 0.25);
        copy_string_attr(element, "AXTitle")
    } else {
        None
    };
    if let Ok(mut tracker) = ctx.tracker.try_borrow_mut() {
        tracker.record_event(&notif, title.as_deref(), Instant::now());
    }
}

fn process_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: kill(pid, 0) checks process existence without delivering a signal.
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

struct ObserverGuard<'a> {
    observer: AXObserverRef,
    app: AXUIElementRef,
    registered: Vec<CFString>,
    run_loop: core_foundation::runloop::CFRunLoopRef,
    source: core_foundation::runloop::CFRunLoopSourceRef,
    _ctx: PhantomData<&'a ObserverContext>,
}

impl Drop for ObserverGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            // Detach the run-loop source before removing notifications so no
            // callback can fire during teardown IPC.
            if !self.source.is_null() && !self.run_loop.is_null() {
                CFRunLoopRemoveSource(self.run_loop, self.source, kCFRunLoopDefaultMode);
            }
            for notif in &self.registered {
                let _ = AXObserverRemoveNotification(
                    self.observer,
                    self.app,
                    notif.as_concrete_TypeRef(),
                );
            }
            if !self.observer.is_null() {
                CFRelease(self.observer as CFTypeRef);
            }
            if !self.app.is_null() {
                CFRelease(self.app as CFTypeRef);
            }
        }
    }
}

/// Wait for `pid`'s accessibility tree to become quiet using an `AXObserver`
/// attached to the calling thread's `CFRunLoop`.
///
/// Returns [`SettleOutcome::Abandoned`] immediately if `pid` is invalid, gone,
/// or `AXObserverCreate` cannot attach.
pub fn wait_for_ax_settle(pid: i32, config: SettleConfig) -> SettleOutcome {
    if !process_alive(pid) {
        return SettleOutcome::Abandoned;
    }

    let mut observer: AXObserverRef = std::ptr::null_mut();
    let create_err = unsafe { AXObserverCreate(pid, ax_settle_callback, &mut observer) };
    if create_err != kAXErrorSuccess || observer.is_null() {
        return SettleOutcome::Abandoned;
    }

    let app = unsafe { AXUIElementCreateApplication(pid) };
    if app.is_null() {
        unsafe { CFRelease(observer as CFTypeRef) };
        return SettleOutcome::Abandoned;
    }
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(app, 0.25);
    }

    let ctx = Box::new(ObserverContext {
        tracker: RefCell::new(SettleTracker::new(config, Instant::now())),
    });
    let refcon = (&*ctx as *const ObserverContext) as *mut c_void;

    let mut registered = Vec::with_capacity(SETTLE_NOTIFICATIONS.len());
    for name in SETTLE_NOTIFICATIONS {
        let cf_name = CFString::new(name);
        let err = unsafe {
            AXObserverAddNotification(observer, app, cf_name.as_concrete_TypeRef(), refcon)
        };
        if err == kAXErrorSuccess || err == kAXErrorNotificationAlreadyRegistered {
            registered.push(cf_name);
        } else if err != kAXErrorNotificationUnsupported {
            // Non-fatal per-notification failure; continue registering the rest.
            continue;
        }
    }

    if registered.is_empty() {
        unsafe {
            CFRelease(observer as CFTypeRef);
            CFRelease(app as CFTypeRef);
        }
        return SettleOutcome::Abandoned;
    }

    let run_loop = unsafe { CFRunLoopGetCurrent() };
    let source = unsafe { AXObserverGetRunLoopSource(observer) };
    if run_loop.is_null() || source.is_null() {
        let _guard = ObserverGuard {
            observer,
            app,
            registered,
            run_loop: std::ptr::null_mut(),
            source: std::ptr::null_mut(),
            _ctx: PhantomData::<&ObserverContext>,
        };
        return SettleOutcome::Abandoned;
    }

    unsafe {
        CFRunLoopAddSource(run_loop, source, kCFRunLoopDefaultMode);
    }

    // `_guard` borrows `ctx` via PhantomData so the compiler guarantees it
    // drops before `ctx` is freed.
    let _guard = ObserverGuard {
        observer,
        app,
        registered,
        run_loop,
        source,
        _ctx: PhantomData::<&ObserverContext>,
    };

    loop {
        if !process_alive(pid) {
            ctx.tracker.borrow_mut().mark_abandoned();
        }
        let now = Instant::now();
        if let Some(outcome) = ctx.tracker.borrow().poll(now) {
            return outcome;
        }
        let slice = ctx.tracker.borrow().next_slice(now);
        unsafe {
            CFRunLoopRunInMode(kCFRunLoopDefaultMode, slice.as_secs_f64(), 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_identical_title_changed_spam_still_reaches_quiet_window() {
        let t0 = Instant::now();
        let mut tracker = SettleTracker::new(SettleConfig::native(), t0);

        // First title change counts as real activity.
        assert!(tracker.record_event(
            "AXTitleChanged",
            Some("Inbox - Mail"),
            t0 + Duration::from_millis(50)
        ));
        assert_eq!(tracker.events_seen(), 1);

        // Identical title spam at 120ms, 200ms, 280ms must not reset quiet timer.
        assert!(!tracker.record_event(
            "AXTitleChanged",
            Some("Inbox - Mail"),
            t0 + Duration::from_millis(120)
        ));
        assert!(!tracker.record_event(
            "AXTitleChanged",
            Some("Inbox - Mail"),
            t0 + Duration::from_millis(200)
        ));
        assert!(!tracker.record_event(
            "AXTitleChanged",
            Some("Inbox - Mail"),
            t0 + Duration::from_millis(280)
        ));
        assert_eq!(tracker.events_seen(), 1);

        // Not yet 250ms past t0 + 50ms at t0 + 290ms.
        assert_eq!(tracker.poll(t0 + Duration::from_millis(290)), None);

        // Quiet reached at t0 + 300ms (250ms after the single genuine event).
        assert_eq!(
            tracker.poll(t0 + Duration::from_millis(300)),
            Some(SettleOutcome::Quiet {
                elapsed_ms: 300,
                events_seen: 1,
            })
        );
    }

    #[test]
    fn genuine_title_and_layout_changes_extend_quiet_window() {
        let t0 = Instant::now();
        let mut tracker = SettleTracker::new(SettleConfig::web_like(), t0);

        assert!(tracker.record_event(
            "AXTitleChanged",
            Some("Loading..."),
            t0 + Duration::from_millis(100)
        ));
        assert!(tracker.record_event(
            "AXTitleChanged",
            Some("Dashboard"),
            t0 + Duration::from_millis(250)
        ));
        assert!(tracker.record_event("AXLayoutChanged", None, t0 + Duration::from_millis(400)));
        assert_eq!(tracker.events_seen(), 3);

        assert_eq!(tracker.poll(t0 + Duration::from_millis(600)), None);
        assert_eq!(
            tracker.poll(t0 + Duration::from_millis(650)),
            Some(SettleOutcome::Quiet {
                elapsed_ms: 650,
                events_seen: 3,
            })
        );
    }

    #[test]
    fn continuous_events_hit_hard_limit_timeout() {
        let t0 = Instant::now();
        let mut tracker = SettleTracker::new(SettleConfig::native(), t0);

        for step in 1..=50 {
            let at = t0 + Duration::from_millis(step * 100);
            assert!(tracker.record_event("AXLayoutChanged", None, at));
        }

        assert_eq!(
            tracker.poll(t0 + Duration::from_millis(5_000)),
            Some(SettleOutcome::TimedOut {
                elapsed_ms: 5_000,
                events_seen: 50,
            })
        );
    }

    #[test]
    fn abandoned_tracker_and_invalid_pid_return_abandoned() {
        let t0 = Instant::now();
        let mut tracker = SettleTracker::new(SettleConfig::native(), t0);
        tracker.mark_abandoned();
        assert_eq!(tracker.poll(t0), Some(SettleOutcome::Abandoned));
        assert_eq!(
            wait_for_ax_settle(0, SettleConfig::native()),
            SettleOutcome::Abandoned
        );
        assert_eq!(
            wait_for_ax_settle(-1, SettleConfig::native()),
            SettleOutcome::Abandoned
        );
    }
}
