// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Physical Escape cancellation for macOS foreground input sequences.
//!
//! Installs a ref-counted, listen-only `CGEventTapCreate` (`kCGHIDEventTap`,
//! `kCGEventTapOptionListenOnly`, `kCGEventKeyDown`) on a dedicated run-loop
//! thread while any foreground HID input sequence is active. Background
//! PID-routed delivery never arms this guard and is never aborted by it.
//!
//! Physical Escape presses (`keycode == 53` without the driver's synthetic
//! user-data marker and outside the 100 ms suppression window for intentional
//! synthetic Escape posts) atomically advance a global abort epoch and wake
//! any waiting foreground sequence via a condvar within `<= 100 ms`.

use std::cell::{Cell, RefCell};
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use core_graphics::event::{CGEvent, EventField};
use cua_driver_core::protocol::ToolResult;

/// macOS virtual keycode for the Escape key (`kVK_Escape`).
pub(crate) const ESCAPE_KEYCODE: u16 = 53;

/// Suppression window recorded immediately before the driver intentionally
/// posts a synthetic Escape key-down event.
const SYNTHETIC_ESCAPE_SUPPRESSION_MS: u64 = 100;

/// Maximum condvar wait slice so even a contended callback `try_lock` wakes
/// strictly within `<= 100 ms`.
const WAKE_SLICE: Duration = Duration::from_millis(25);

const K_CG_EVENT_KEY_DOWN: u32 = 10;
#[cfg(not(test))]
const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
#[cfg(not(test))]
const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;
#[cfg(not(test))]
const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
#[cfg(not(test))]
const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;
#[cfg(not(test))]
const K_CG_HID_EVENT_TAP: u32 = 0;
#[cfg(not(test))]
const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
#[cfg(not(test))]
const K_CG_EVENT_TAP_OPTION_LISTEN_ONLY: u32 = 1;

static CLOCK_ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);
static EPOCH: AtomicU64 = AtomicU64::new(0);
static SUPPRESS_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
static WAKE: LazyLock<(Mutex<u64>, Condvar)> = LazyLock::new(|| (Mutex::new(0), Condvar::new()));
static HOOK: Mutex<Option<HookThread>> = Mutex::new(None);

thread_local! {
    static RUNS: RefCell<Vec<Option<u64>>> = const { RefCell::new(Vec::new()) };
    static UNAVAILABLE: Cell<bool> = const { Cell::new(false) };
}

fn now_ms() -> u64 {
    let elapsed = CLOCK_ORIGIN.elapsed().as_millis();
    u64::try_from(elapsed).unwrap_or(u64::MAX).max(1)
}

fn suppression_active(until_ms: u64, current_ms: u64) -> bool {
    until_ms != 0 && current_ms <= until_ms
}

fn in_suppression_window() -> bool {
    suppression_active(SUPPRESS_UNTIL_MS.load(Ordering::SeqCst), now_ms())
}

/// Pure predicate deciding whether an observed keyboard event is a physical
/// Escape key-down that should abort active foreground sequences.
fn is_physical_escape(
    event_type: u32,
    keycode: i64,
    user_data: i64,
    in_suppression: bool,
) -> bool {
    event_type == K_CG_EVENT_KEY_DOWN
        && keycode == i64::from(ESCAPE_KEYCODE)
        && user_data != super::GOAT_CUA_EVENT_USER_DATA
        && !in_suppression
}

fn epoch_aborted(start: u64, current: u64) -> bool {
    start != current
}

/// Record that the driver is about to post an intentional synthetic Escape
/// event so the listen-only tap ignores it even if the OS strips user-data.
pub(crate) fn note_synthetic_escape() {
    let until = now_ms().saturating_add(SYNTHETIC_ESCAPE_SUPPRESSION_MS);
    SUPPRESS_UNTIL_MS.fetch_max(until, Ordering::SeqCst);
}

/// Record the synthetic Escape suppression window whenever `event` carries
/// the Escape virtual keycode.
pub(crate) fn note_synthetic_event_if_escape(event: &CGEvent) {
    if event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE)
        == i64::from(ESCAPE_KEYCODE)
    {
        note_synthetic_escape();
    }
}

fn trigger_abort() {
    let next = EPOCH.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
    if let Ok(mut guard) = WAKE.0.try_lock() {
        *guard = next;
        WAKE.1.notify_all();
    } else {
        WAKE.1.notify_all();
    }
}

#[cfg(not(test))]
mod live_tap {
    use super::{
        in_suppression_window, is_physical_escape, trigger_abort, K_CG_EVENT_KEY_DOWN,
        K_CG_EVENT_SOURCE_USER_DATA, K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT,
        K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT, K_CG_EVENT_TAP_OPTION_LISTEN_ONLY,
        K_CG_HEAD_INSERT_EVENT_TAP, K_CG_HID_EVENT_TAP, K_CG_KEYBOARD_EVENT_KEYCODE,
    };
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    static ACTIVE_TAP_PORT: AtomicUsize = AtomicUsize::new(0);

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventTapCreate(
            tap: u32,
            place: u32,
            options: u32,
            events_of_interest: u64,
            callback: extern "C" fn(*mut c_void, u32, *mut c_void, *mut c_void) -> *mut c_void,
            user_info: *mut c_void,
        ) -> *mut c_void;
        fn CGEventTapEnable(tap: *mut c_void, enable: bool);
        fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFMachPortCreateRunLoopSource(
            allocator: *const c_void,
            port: *mut c_void,
            order: isize,
        ) -> *mut c_void;
        fn CFMachPortInvalidate(port: *mut c_void);
        fn CFRunLoopGetCurrent() -> *mut c_void;
        fn CFRunLoopAddSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
        fn CFRunLoopRun();
        fn CFRunLoopStop(rl: *mut c_void);
        fn CFRelease(cf: *const c_void);
        static kCFRunLoopCommonModes: *const c_void;
    }

    extern "C" fn tap_callback(
        _proxy: *mut c_void,
        event_type: u32,
        event: *mut c_void,
        _user_info: *mut c_void,
    ) -> *mut c_void {
        if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
            || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
        {
            let port = ACTIVE_TAP_PORT.load(Ordering::Acquire);
            if port != 0 {
                // SAFETY: `port` is live while `ACTIVE_TAP_PORT` is non-zero and
                // cleared before invalidation on shutdown.
                unsafe { CGEventTapEnable(port as *mut c_void, true) };
            }
            return event;
        }
        if event_type == K_CG_EVENT_KEY_DOWN && !event.is_null() {
            // SAFETY: `event` is a valid non-null CGEventRef supplied by CoreGraphics.
            let keycode = unsafe { CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) };
            // SAFETY: `event` is a valid non-null CGEventRef supplied by CoreGraphics.
            let user_data =
                unsafe { CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_USER_DATA) };
            if is_physical_escape(event_type, keycode, user_data, in_suppression_window()) {
                trigger_abort();
            }
        }
        event
    }

    pub(super) struct HookThread {
        port: usize,
        run_loop: usize,
        pub(super) users: usize,
        thread: std::thread::JoinHandle<()>,
    }

    pub(super) fn start_hook() -> Option<HookThread> {
        let (tx, rx) = mpsc::sync_channel::<Option<(usize, usize)>>(1);
        let thread = std::thread::Builder::new()
            .name("cua-escape-abort".into())
            .spawn(move || unsafe {
                let mask = 1u64 << K_CG_EVENT_KEY_DOWN;
                let port = CGEventTapCreate(
                    K_CG_HID_EVENT_TAP,
                    K_CG_HEAD_INSERT_EVENT_TAP,
                    K_CG_EVENT_TAP_OPTION_LISTEN_ONLY,
                    mask,
                    tap_callback,
                    std::ptr::null_mut(),
                );
                if port.is_null() {
                    let _ = tx.send(None);
                    return;
                }
                let source = CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0);
                if source.is_null() {
                    CFMachPortInvalidate(port);
                    CFRelease(port);
                    let _ = tx.send(None);
                    return;
                }
                let run_loop = CFRunLoopGetCurrent();
                CFRunLoopAddSource(run_loop, source, kCFRunLoopCommonModes);
                ACTIVE_TAP_PORT.store(port as usize, Ordering::Release);
                CGEventTapEnable(port, true);
                if tx.send(Some((port as usize, run_loop as usize))).is_ok() {
                    CFRunLoopRun();
                }
                ACTIVE_TAP_PORT.store(0, Ordering::Release);
                CGEventTapEnable(port, false);
                CFMachPortInvalidate(port);
                CFRelease(source);
                CFRelease(port);
            })
            .ok()?;
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Some((port, run_loop))) => Some(HookThread {
                port,
                run_loop,
                users: 1,
                thread,
            }),
            _ => {
                let _ = thread.join();
                None
            }
        }
    }

    pub(super) fn stop_hook(hook: HookThread) {
        ACTIVE_TAP_PORT.store(0, Ordering::Release);
        // SAFETY: `port` and `run_loop` remain valid until `CFRunLoopRun` exits
        // and the thread releases them.
        unsafe {
            CGEventTapEnable(hook.port as *mut c_void, false);
            CFRunLoopStop(hook.run_loop as *mut c_void);
        }
        let _ = hook.thread.join();
    }
}

#[cfg(test)]
mod live_tap {
    use std::cell::Cell;

    thread_local! {
        static SIMULATE_UNAVAILABLE: Cell<bool> = const { Cell::new(false) };
    }

    pub(super) struct HookThread {
        pub(super) users: usize,
    }

    pub(super) fn start_hook() -> Option<HookThread> {
        if SIMULATE_UNAVAILABLE.with(Cell::get) {
            return None;
        }
        Some(HookThread { users: 1 })
    }

    pub(super) fn stop_hook(_hook: HookThread) {}

    pub(super) fn set_simulated_unavailable(unavailable: bool) {
        SIMULATE_UNAVAILABLE.with(|flag| flag.set(unavailable));
    }
}

use live_tap::{start_hook, stop_hook, HookThread};

/// RAII guard for one foreground HID input run. Must stay on the thread that
/// posts the sequence's events.
pub(crate) struct ForegroundRun {
    epoch: Option<u64>,
    _same_thread: PhantomData<Rc<()>>,
}

impl ForegroundRun {
    pub(crate) fn new() -> Self {
        super::held_journal::sweep_if_pending();
        let epoch = EPOCH.load(Ordering::SeqCst);
        let armed = {
            let mut hook = HOOK.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(thread) = hook.as_mut() {
                thread.users += 1;
                true
            } else {
                *hook = start_hook();
                hook.is_some()
            }
        };
        let epoch = armed.then_some(epoch);
        if !armed {
            UNAVAILABLE.with(|value| value.set(true));
        }
        RUNS.with(|runs| runs.borrow_mut().push(epoch));
        Self {
            epoch,
            _same_thread: PhantomData,
        }
    }

    pub(crate) fn available(&self) -> bool {
        self.epoch.is_some()
    }

    pub(crate) fn aborted(&self) -> bool {
        self.epoch
            .is_some_and(|epoch| epoch_aborted(epoch, EPOCH.load(Ordering::SeqCst)))
    }

    /// Sleep for `duration`, waking immediately on physical Escape. Returns
    /// `false` when cancelled and `true` when the full duration elapsed.
    pub(crate) fn sleep(&self, duration: Duration) -> bool {
        let Some(start_epoch) = self.epoch else {
            if !duration.is_zero() {
                std::thread::sleep(duration);
            }
            return true;
        };
        wait_epoch(start_epoch, duration)
    }
}

impl Drop for ForegroundRun {
    fn drop(&mut self) {
        RUNS.with(|runs| {
            runs.borrow_mut().pop();
        });
        if !self.available() {
            return;
        }
        let stopped = {
            let mut hook = HOOK.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(thread) = hook.as_mut() {
                thread.users -= 1;
                if thread.users == 0 {
                    hook.take()
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(thread) = stopped {
            stop_hook(thread);
        }
    }
}

fn wait_epoch(start_epoch: u64, duration: Duration) -> bool {
    if epoch_aborted(start_epoch, EPOCH.load(Ordering::SeqCst)) {
        return false;
    }
    if duration.is_zero() {
        return true;
    }
    let deadline = Instant::now() + duration;
    let mut guard = WAKE.0.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if epoch_aborted(start_epoch, EPOCH.load(Ordering::SeqCst)) {
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return true;
        }
        let slice = remaining.min(WAKE_SLICE);
        let (next_guard, _) = WAKE
            .1
            .wait_timeout(guard, slice)
            .unwrap_or_else(|e| e.into_inner());
        guard = next_guard;
    }
}

/// Whether any active `ForegroundRun` on the current thread has been aborted.
/// Returns `false` when no `ForegroundRun` is armed (e.g. background delivery).
pub(crate) fn current_aborted() -> bool {
    RUNS.with(|runs| {
        runs.borrow()
            .iter()
            .flatten()
            .any(|epoch| epoch_aborted(*epoch, EPOCH.load(Ordering::SeqCst)))
    })
}

/// Sleep on the current thread, waking immediately if an enclosing
/// `ForegroundRun` is aborted by physical Escape. When no `ForegroundRun` is
/// armed, sleeps normally and always returns `true`.
pub(crate) fn sleep(duration: Duration) -> bool {
    let active_epoch = RUNS.with(|runs| runs.borrow().iter().flatten().copied().next());
    let Some(start_epoch) = active_epoch else {
        if !duration.is_zero() {
            std::thread::sleep(duration);
        }
        return true;
    };
    wait_epoch(start_epoch, duration)
}

/// Consume the unavailable marker at the enclosing tool-result boundary.
pub(crate) fn take_unavailable() -> bool {
    UNAVAILABLE.with(|value| value.replace(false))
}

/// Capture tap availability on the worker that executes a foreground run.
pub(crate) fn capture<T>(f: impl FnOnce() -> T) -> (T, bool) {
    take_unavailable();
    let result = f();
    (result, take_unavailable())
}

/// Annotate a tool result when the global Escape event tap could not be
/// installed (for example, missing Input Monitoring permission).
pub(crate) fn annotate(result: ToolResult, unavailable: bool) -> ToolResult {
    if !unavailable {
        return result;
    }
    let mut structured = result
        .structured_content
        .clone()
        .unwrap_or_else(|| serde_json::json!({}));
    structured["escape_abort"] = serde_json::json!("unavailable");
    result.with_structured(structured)
}

/// Foreground input aborted by a physical Escape press.
#[derive(Debug, Clone, thiserror::Error)]
#[error("foreground input aborted by user after {inserted} inserted events")]
pub(crate) struct StrokeAborted {
    pub(crate) inserted: usize,
    pub(crate) released: Vec<String>,
}

/// Convert a `StrokeAborted` carried anywhere in `error`'s chain into the
/// canonical structured refusal, releasing any remaining journaled inputs.
pub(crate) fn tool_result(error: &anyhow::Error) -> Option<ToolResult> {
    let aborted = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<StrokeAborted>())?;
    let effect = if aborted.inserted == 0 {
        "refused"
    } else {
        "partial"
    };
    let mut released = aborted.released.clone();
    released.extend(
        super::held_journal::release_own()
            .into_iter()
            .map(|input| format!("{input:?}")),
    );
    Some(
        ToolResult::error(aborted.to_string()).with_structured(serde_json::json!({
            "status": "refused",
            "code": "aborted_by_user",
            "effect": effect,
            "effect_started": aborted.inserted != 0,
            "inserted": aborted.inserted,
            "released_inputs": released,
            "refusal": {
                "code": "aborted_by_user",
                "released_inputs": released,
            },
        })),
    )
}

#[cfg(test)]
pub(crate) fn simulate_key_event_for_test(event_type: u32, keycode: i64, user_data: i64) {
    if is_physical_escape(event_type, keycode, user_data, in_suppression_window()) {
        trigger_abort();
    }
}

#[cfg(test)]
pub(crate) fn clear_suppression_for_test() {
    SUPPRESS_UNTIL_MS.store(0, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_GUARD: Mutex<()> = Mutex::new(());

    #[test]
    fn only_physical_escape_down_outside_suppression_aborts() {
        // Physical Escape key-down with zero user-data and no suppression window.
        assert!(is_physical_escape(
            K_CG_EVENT_KEY_DOWN,
            i64::from(ESCAPE_KEYCODE),
            0,
            false
        ));
        // Synthetic Escape stamped with driver user-data is ignored.
        assert!(!is_physical_escape(
            K_CG_EVENT_KEY_DOWN,
            i64::from(ESCAPE_KEYCODE),
            super::super::GOAT_CUA_EVENT_USER_DATA,
            false
        ));
        // Escape inside the 100 ms suppression window is ignored even without user-data.
        assert!(!is_physical_escape(
            K_CG_EVENT_KEY_DOWN,
            i64::from(ESCAPE_KEYCODE),
            0,
            true
        ));
        // Key-up (type 11) and non-Escape keys are ignored.
        assert!(!is_physical_escape(11, i64::from(ESCAPE_KEYCODE), 0, false));
        assert!(!is_physical_escape(K_CG_EVENT_KEY_DOWN, 0, 0, false));
    }

    #[test]
    fn suppression_window_bounds_check() {
        assert!(!suppression_active(0, 50));
        assert!(suppression_active(200, 100));
        assert!(suppression_active(200, 200));
        assert!(!suppression_active(200, 201));
    }

    #[test]
    fn epochs_keep_runs_independent_and_background_never_aborts() {
        let _lock = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        clear_suppression_for_test();
        // Outside a ForegroundRun, current_aborted() is always false and sleep returns true.
        assert!(!current_aborted());
        assert!(sleep(Duration::from_millis(1)));

        let run1 = ForegroundRun::new();
        assert!(run1.available());
        assert!(!run1.aborted());
        // Synthetic Escape with driver marker does not abort.
        simulate_key_event_for_test(
            K_CG_EVENT_KEY_DOWN,
            i64::from(ESCAPE_KEYCODE),
            super::super::GOAT_CUA_EVENT_USER_DATA,
        );
        assert!(!run1.aborted());

        // Physical Escape aborts run1.
        simulate_key_event_for_test(K_CG_EVENT_KEY_DOWN, i64::from(ESCAPE_KEYCODE), 0);
        assert!(run1.aborted());
        assert!(current_aborted());
        drop(run1);

        // Background / subsequent run is clean.
        assert!(!current_aborted());
        let run2 = ForegroundRun::new();
        assert!(!run2.aborted());
        drop(run2);
    }

    #[test]
    fn synthetic_escape_suppression_window_blocks_untapped_echo() {
        let _lock = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        clear_suppression_for_test();
        let run = ForegroundRun::new();
        note_synthetic_escape();
        // Even with user_data == 0, an Escape arriving inside 100 ms does not abort.
        simulate_key_event_for_test(K_CG_EVENT_KEY_DOWN, i64::from(ESCAPE_KEYCODE), 0);
        assert!(!run.aborted());
        clear_suppression_for_test();
    }

    #[test]
    fn condvar_sleep_wakes_promptly_on_physical_escape() {
        let _lock = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        clear_suppression_for_test();
        let run = ForegroundRun::new();
        let started = Instant::now();
        let trigger = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(15));
            simulate_key_event_for_test(K_CG_EVENT_KEY_DOWN, i64::from(ESCAPE_KEYCODE), 0);
        });
        let completed = run.sleep(Duration::from_secs(2));
        let elapsed = started.elapsed();
        trigger.join().unwrap();
        assert!(!completed, "sleep must return false on physical Escape");
        assert!(
            elapsed < Duration::from_millis(350),
            "expected prompt wake well below 2 s sleep, took {elapsed:?}"
        );
    }

    #[test]
    fn unavailable_tap_degrades_gracefully_and_annotates_result() {
        let _lock = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        live_tap::set_simulated_unavailable(true);
        let (available, unavailable) = capture(|| {
            let run = ForegroundRun::new();
            let avail = run.available();
            assert!(!run.aborted());
            assert!(run.sleep(Duration::from_millis(1)));
            avail
        });
        live_tap::set_simulated_unavailable(false);
        assert!(!available);
        assert!(unavailable);

        let annotated = annotate(ToolResult::text("ok"), unavailable);
        assert_eq!(
            annotated.structured_content.unwrap()["escape_abort"],
            "unavailable"
        );
    }

    #[test]
    fn stroke_aborted_formats_structured_refusal_matching_windows() {
        let partial = anyhow::Error::new(StrokeAborted {
            inserted: 3,
            released: vec!["Button(Left)".into(), "Shift".into()],
        })
        .context("desktop drag failed");
        let structured = tool_result(&partial)
            .expect("must convert StrokeAborted")
            .structured_content
            .unwrap();
        assert_eq!(structured["status"], "refused");
        assert_eq!(structured["code"], "aborted_by_user");
        assert_eq!(structured["effect"], "partial");
        assert_eq!(structured["effect_started"], true);
        assert_eq!(structured["inserted"], 3);
        assert_eq!(
            structured["released_inputs"],
            serde_json::json!(["Button(Left)", "Shift"])
        );
        assert_eq!(structured["refusal"]["code"], "aborted_by_user");
        assert_eq!(
            structured["refusal"]["released_inputs"],
            serde_json::json!(["Button(Left)", "Shift"])
        );

        let before_start = anyhow::Error::new(StrokeAborted {
            inserted: 0,
            released: vec![],
        });
        let structured = tool_result(&before_start)
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["effect_started"], false);
        assert!(tool_result(&anyhow::anyhow!("plain error")).is_none());
    }
}
