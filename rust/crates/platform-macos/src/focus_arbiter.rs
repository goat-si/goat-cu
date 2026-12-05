// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One rule for whether the driver may undo an app's activation.
//!
//! Several watchers put the user's app back in front: the activation
//! observer ([`crate::focus_steal`]), the key-focus guard's revert and order
//! watch ([`crate::key_focus_guard`]), launch_app's late-activation watchdog
//! and the browser attach watcher. Each action arms one [`UndoWatch`] and
//! asks [`UndoWatch::decide`] before it undoes anything. It must leave the change
//! alone when the driver itself has made an app frontmost since then
//! ([`note_intentional`]), or when the user just pressed a mouse button or
//! a modifier key and may have switched apps themselves. A watch that left a
//! change alone stays that way, so a later check does not undo the user's
//! switch once the input is a second old.
//!
//! The arbiter also holds the one lease an action leaves armed after its
//! result returns (the window-change detector's detached watch). A driver
//! activation ends it, and so does the next action ([`end_detached`]).
//!
//! Every driver activation (bring_to_front, launch_app, foreground delivery,
//! `apps::activate_pid`, `skylight::make_exact_window_key`) calls
//! [`note_intentional`]. Putting the user's app back (`apps::reactivate_app`,
//! `skylight::return_key_to`) does not, so an undo never cancels the watcher
//! that made it, or another watcher armed for the same action.
//!
//! It also owns the human-yield rule ([`human_yield`]): a run that delivers
//! in the foreground pauses when the person used the hardware a moment ago,
//! because its input would land where they are working. A background run
//! never pauses for that reason; its input does not reach the person's front
//! app.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::focus_steal::SuppressionLease;

/// How a run delivers its input, for the human-yield rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunDelivery {
    /// Input goes through the HID stream to the front app.
    Foreground,
    /// Input is addressed to a background process.
    Background,
}

/// What a paused foreground run shows the person.
pub const HUMAN_YIELD_NOTICE: &str = "Paused, you used the screen \u{b7} Resume";

/// A foreground run that must wait for the person, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HumanYield {
    /// Milliseconds since the person's last physical input.
    pub idle_ms: u64,
}

impl HumanYield {
    pub fn notice(self) -> &'static str {
        HUMAN_YIELD_NOTICE
    }
}

/// Whether a run should pause for the person. Only foreground delivery
/// pauses, and only when their last physical input is younger than
/// `threshold_ms`. An unreadable idle clock never pauses: the separate
/// foreground idle gate decides what to do with it.
pub fn human_yield(
    delivery: RunDelivery,
    physical_idle_ms: Option<u64>,
    threshold_ms: u64,
) -> Option<HumanYield> {
    match (delivery, physical_idle_ms) {
        (RunDelivery::Foreground, Some(idle_ms)) if idle_ms < threshold_ms => {
            Some(HumanYield { idle_ms })
        }
        _ => None,
    }
}

static EPOCH: AtomicU64 = AtomicU64::new(0);

/// The count of driver activations when a watcher was armed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Epoch(u64);

impl Epoch {
    pub fn now() -> Self {
        Self(EPOCH.load(Ordering::SeqCst))
    }

    /// No driver activation since this epoch was taken.
    pub fn is_current(self) -> bool {
        self == Self::now()
    }

    #[cfg(test)]
    pub(crate) fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

/// Record an activation the driver asked for. Watchers armed before it no
/// longer undo anything, and the detached lease is released.
pub fn note_intentional() {
    EPOCH.fetch_add(1, Ordering::SeqCst);
    end_detached();
}

/// The lease an action keeps after its result returned, and its id.
static DETACHED: Mutex<Option<(u64, Option<SuppressionLease>)>> = Mutex::new(None);
static NEXT_DETACHED: AtomicU64 = AtomicU64::new(1);

fn detached() -> std::sync::MutexGuard<'static, Option<(u64, Option<SuppressionLease>)>> {
    DETACHED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Keep `lease` armed after its action returned, replacing any earlier one.
/// Returns the id [`holds_detached`] and [`release_detached`] take.
pub fn detach(lease: Option<SuppressionLease>) -> u64 {
    let id = NEXT_DETACHED.fetch_add(1, Ordering::Relaxed);
    let previous = detached().replace((id, lease));
    drop(previous);
    id
}

/// Whether the lease detached as `id` is still held.
pub fn holds_detached(id: u64) -> bool {
    detached().as_ref().is_some_and(|(held, _)| *held == id)
}

/// Release the lease detached as `id`, if it is still the one held.
pub fn release_detached(id: u64) {
    let mut slot = detached();
    let released = slot.take_if(|(held, _)| *held == id);
    drop(slot);
    drop(released);
}

/// Release the detached lease. The driver's next action supersedes the
/// previous one's watch.
pub fn end_detached() {
    let released = detached().take();
    drop(released);
}

#[cfg(test)]
pub(crate) fn has_detached() -> bool {
    detached().is_some()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Undo,
    Leave,
}

/// One action's right to undo activations, shared by all its leases and
/// loops.
#[derive(Clone, Debug)]
pub struct UndoWatch(Arc<WatchState>);

#[derive(Debug)]
struct WatchState {
    armed: Epoch,
    /// Set by the first Leave. A lock, so two watchers of one action that
    /// decide at once cannot see Undo after the other saw Leave.
    left: Mutex<bool>,
}

impl UndoWatch {
    pub fn arm() -> Self {
        Self::armed_at(Epoch::now())
    }

    fn armed_at(armed: Epoch) -> Self {
        Self(Arc::new(WatchState {
            armed,
            left: Mutex::new(false),
        }))
    }

    pub fn epoch(&self) -> Epoch {
        self.0.armed
    }

    /// Whether this watch may still undo: it has left nothing alone and the
    /// driver activated no app since it was armed.
    pub fn is_armed(&self) -> bool {
        !self.has_left() && self.0.armed.is_current()
    }

    /// Leave every change alone from now on, as after a `Leave`.
    pub fn leave(&self) {
        *self.left() = true;
    }

    /// Whether this watch has left a change alone.
    pub fn has_left(&self) -> bool {
        *self.left()
    }

    fn left(&self) -> std::sync::MutexGuard<'_, bool> {
        self.0
            .left
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the activation just observed may be undone. Call it only when
    /// there is one to undo: a `Leave` is final for this watch.
    pub fn decide(&self) -> Decision {
        self.decide_with(Epoch::now, user_switched_recently)
    }

    fn decide_with(
        &self,
        now: impl FnOnce() -> Epoch,
        user_switched: impl FnOnce() -> bool,
    ) -> Decision {
        let mut left = self.left();
        if !*left && self.0.armed == now() && !user_switched() {
            Decision::Undo
        } else {
            *left = true;
            Decision::Leave
        }
    }
}

/// A hardware mouse-down or modifier change within this long before an
/// activation means the user may have caused it.
const USER_SWITCH_WINDOW_S: f64 = 1.0;

/// CoreGraphics `kCGEventKeyDown` numeric event type.
pub const KEY_DOWN_EVENT_TYPE: u32 = 10;

/// CoreGraphics `kCGEventSourceStateHIDSystemState`.
const HID_SYSTEM_STATE: i32 = 1;

/// Default physical keydown collision guard window in milliseconds.
///
/// Background foreground-assist and key-window-spoof dispatches refuse when
/// a hardware keydown occurred more recently than this threshold so synthetic
/// focus transitions never steal live user typing.
pub const USER_TYPING_GUARD_DEFAULT_MS: u64 = 1_000;

/// Structured refusal when a recent physical keydown indicates the user is
/// actively typing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "refused: user is actively typing (last physical keydown {idle_ms} ms ago; retry after {retry_after_ms} ms)"
)]
pub struct UserActivelyTyping {
    pub idle_ms: u64,
    pub threshold_ms: u64,
    pub retry_after_ms: u64,
}

impl UserActivelyTyping {
    pub const CODE: &'static str = "user_actively_typing";

    pub fn to_tool_result(&self) -> cua_driver_core::protocol::ToolResult {
        cua_driver_core::protocol::ToolResult::error(self.to_string())
            .with_structured(serde_json::json!({
                "code": Self::CODE,
                "effect": "refused",
                "dispatched": false,
                "idle_ms": self.idle_ms,
                "threshold_ms": self.threshold_ms,
                "retry_after_ms": self.retry_after_ms,
            }))
            .with_disposition(cua_driver_contract::ErrorDisposition::NOT_DELIVERED)
    }
}

/// Convert a [`UserActivelyTyping`] error buried in an [`anyhow::Error`] chain
/// into its canonical structured refusal.
pub fn user_typing_tool_result(
    error: &anyhow::Error,
) -> Option<cua_driver_core::protocol::ToolResult> {
    error
        .downcast_ref::<UserActivelyTyping>()
        .map(UserActivelyTyping::to_tool_result)
}

/// Pure physical-keydown collision decision.
///
/// Refuses whenever `seconds_since_keydown` is finite, non-negative, and
/// strictly younger than `threshold_ms`, computing `retry_after_ms` as
/// `max(1, threshold_ms - idle_ms)`.
pub fn check_physical_keydown_collision_with(
    seconds_since_keydown: Option<f64>,
    threshold_ms: u64,
) -> Result<(), UserActivelyTyping> {
    if threshold_ms == 0 {
        return Ok(());
    }
    let Some(secs) = seconds_since_keydown else {
        return Ok(());
    };
    if !secs.is_finite() || secs < 0.0 {
        return Ok(());
    }
    let idle_ms = (secs * 1_000.0).floor() as u64;
    if idle_ms < threshold_ms {
        return Err(UserActivelyTyping {
            idle_ms,
            threshold_ms,
            retry_after_ms: threshold_ms.saturating_sub(idle_ms).max(1),
        });
    }
    Ok(())
}

#[cfg(test)]
type KeydownSecondsProbe = Box<dyn FnMut() -> Option<f64>>;

#[cfg(test)]
std::thread_local! {
    static TEST_KEYDOWN_SECONDS: std::cell::RefCell<Option<KeydownSecondsProbe>> =
        std::cell::RefCell::new(None);
}

/// Install a thread-local physical-keydown clock probe for tests without
/// calling CoreGraphics.
#[cfg(test)]
pub(crate) fn with_test_keydown_probe<R>(
    probe: impl FnMut() -> Option<f64> + 'static,
    f: impl FnOnce() -> R,
) -> R {
    struct Reset(Option<KeydownSecondsProbe>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_KEYDOWN_SECONDS.with(|slot| {
                *slot.borrow_mut() = self.0.take();
            });
        }
    }
    let prev = TEST_KEYDOWN_SECONDS.with(|slot| slot.borrow_mut().replace(Box::new(probe)));
    let _reset = Reset(prev);
    f()
}

/// Seconds elapsed since the last physical hardware keydown (`kCGEventKeyDown`).
///
/// Under `#[cfg(test)]`, never invokes CoreGraphics so live-call probes stay at
/// zero OS calls; tests inject a deterministic probe via [`with_test_keydown_probe`].
pub fn physical_keydown_seconds_ago() -> Option<f64> {
    #[cfg(test)]
    {
        TEST_KEYDOWN_SECONDS.with(|slot| slot.borrow_mut().as_mut().and_then(|probe| probe()))
    }
    #[cfg(not(test))]
    {
        let since = unsafe {
            CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, KEY_DOWN_EVENT_TYPE)
        };
        (since.is_finite() && since >= 0.0).then_some(since)
    }
}

/// Refuse if a physical hardware keydown occurred within `threshold_ms`.
pub fn check_physical_keydown_collision(threshold_ms: u64) -> Result<(), UserActivelyTyping> {
    check_physical_keydown_collision_with(physical_keydown_seconds_ago(), threshold_ms)
}

/// Refuse if a physical hardware keydown occurred within [`USER_TYPING_GUARD_DEFAULT_MS`].
pub fn check_user_actively_typing() -> Result<(), UserActivelyTyping> {
    check_physical_keydown_collision(USER_TYPING_GUARD_DEFAULT_MS)
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
}

/// Whether the user pressed a mouse button or a modifier key on the real
/// hardware just now. Events the driver posts to a pid do not count.
fn user_switched_recently() -> bool {
    const LEFT_MOUSE_DOWN: u32 = 1;
    const RIGHT_MOUSE_DOWN: u32 = 3;
    const FLAGS_CHANGED: u32 = 12;
    [LEFT_MOUSE_DOWN, RIGHT_MOUSE_DOWN, FLAGS_CHANGED]
        .into_iter()
        .any(|kind| {
            let since = unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, kind) };
            since.is_finite() && since < USER_SWITCH_WINDOW_S
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_foreground_runs_yield_to_recent_physical_input() {
        assert_eq!(
            human_yield(RunDelivery::Foreground, Some(999), 1000),
            Some(HumanYield { idle_ms: 999 })
        );
        assert_eq!(human_yield(RunDelivery::Foreground, Some(1000), 1000), None);
        assert_eq!(human_yield(RunDelivery::Foreground, None, 1000), None);
        // An approved background run is never paused, however recent the input.
        assert_eq!(human_yield(RunDelivery::Background, Some(0), 1000), None);
        assert_eq!(
            HumanYield { idle_ms: 0 }.notice(),
            "Paused, you used the screen \u{b7} Resume"
        );
    }

    #[test]
    fn a_watch_is_disarmed_once_it_leaves_a_change() {
        let armed = Epoch::now();
        let watch = UndoWatch::armed_at(armed);
        assert_eq!(watch.decide_with(|| armed, || true), Decision::Leave);
        assert!(!watch.is_armed());
        let watch = UndoWatch::armed_at(armed);
        watch.leave();
        assert!(!watch.is_armed());
        assert_eq!(watch.decide_with(|| armed, || false), Decision::Leave);
    }

    #[test]
    fn an_undo_needs_its_own_epoch_and_no_user_input() {
        let armed = Epoch::now();
        let watch = UndoWatch::armed_at(armed);
        assert_eq!(watch.decide_with(|| armed, || false), Decision::Undo);
        assert_eq!(watch.decide_with(|| armed, || false), Decision::Undo);
        // The driver activated an app since the watcher was armed.
        let watch = UndoWatch::armed_at(armed);
        assert_eq!(
            watch.decide_with(|| armed.next(), || false),
            Decision::Leave
        );
        // The user clicked or held a modifier just now.
        let watch = UndoWatch::armed_at(armed);
        assert_eq!(watch.decide_with(|| armed, || true), Decision::Leave);
    }

    /// The user switched to the target while one lease watched; a later check
    /// by another lease or loop of the same action, after the input is old,
    /// must not undo that switch.
    #[test]
    fn a_left_change_stays_left_for_the_whole_action() {
        let armed = Epoch::now();
        let watch = UndoWatch::armed_at(armed);
        let loop_after = watch.clone();
        assert_eq!(watch.decide_with(|| armed, || true), Decision::Leave);
        assert_eq!(loop_after.decide_with(|| armed, || false), Decision::Leave);
    }

    #[test]
    fn physical_keydown_collision_guard_refuses_within_threshold_with_retry_after() {
        let err = check_physical_keydown_collision_with(Some(0.25), USER_TYPING_GUARD_DEFAULT_MS)
            .expect_err("recent physical keydown must refuse");
        assert_eq!(err.idle_ms, 250);
        assert_eq!(err.threshold_ms, 1_000);
        assert_eq!(err.retry_after_ms, 750);

        let result = err.to_tool_result();
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "user_actively_typing");
        assert_eq!(structured["dispatched"], false);
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["retry_after_ms"], 750);

        // Exact edge: 999.9ms -> idle_ms = 999 -> retry_after_ms = max(1, 1) = 1.
        let edge = check_physical_keydown_collision_with(Some(0.9999), 1_000)
            .expect_err("999ms is inside 1000ms window");
        assert_eq!(edge.idle_ms, 999);
        assert_eq!(edge.retry_after_ms, 1);

        // At/past threshold, unreadable, negative, or non-finite -> allowed.
        assert!(check_physical_keydown_collision_with(Some(1.0), 1_000).is_ok());
        assert!(check_physical_keydown_collision_with(Some(5.0), 1_000).is_ok());
        assert!(check_physical_keydown_collision_with(None, 1_000).is_ok());
        assert!(check_physical_keydown_collision_with(Some(f64::NAN), 1_000).is_ok());
        assert!(check_physical_keydown_collision_with(Some(-0.5), 1_000).is_ok());
        assert!(check_physical_keydown_collision_with(Some(0.0), 0).is_ok());
    }

    #[test]
    fn test_keydown_probe_seam_drives_guard_without_live_os_calls() {
        // Default test state has no live OS call and returns Ok.
        assert!(check_user_actively_typing().is_ok());

        let mut readings = vec![Some(0.1), Some(2.5)].into_iter();
        with_test_keydown_probe(move || readings.next().flatten(), || {
            let err = check_user_actively_typing().expect_err("first reading is 100ms");
            assert_eq!(err.idle_ms, 100);
            assert_eq!(err.retry_after_ms, 900);
            assert!(check_user_actively_typing().is_ok());
        });
        assert!(check_user_actively_typing().is_ok());
    }
}
