// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window-change detector — Rust port of Swift's
//! `WindowChangeDetector` (`libs/cua-driver/Sources/CuaDriverServer/Tools/WindowChangeDetector.swift`).
//!
//! ## What this does
//!
//! Action tools (click, type_text, hotkey, …) on a backgrounded app can
//! trigger window/foreground side-effects: a "Sign In" button opens a
//! modal sheet, a Safari link spawns a new tab, an autocomplete dropdown
//! pops a helper window. The Rust port mirrors Swift's
//! snapshot → action → detect cycle so tool results can:
//!
//! 1. Surface the side-effect to the agent (one-line suffix on the
//!    tool result, matching Swift verbatim).
//! 2. Arm a **wildcard** focus-steal suppression entry that covers the
//!    full snapshot→detect window. Wildcards (`target_pid = None`)
//!    catch any activation other than the prior frontmost — so even an
//!    app we didn't know about (Safari activating because a UTM Gallery
//!    link routed to it) is suppressed before the first compositor
//!    frame.
//!
//! ## Usage
//!
//! ```ignore
//! // Callers capture frontmost BEFORE the snapshot so the wildcard
//! // suppressor and the snapshot's recorded frontmost agree on the
//! // pid to restore to — avoids a race where another app activates
//! // between the caller's `frontmost_pid()` and the detector's own.
//! let prior_front = apps::frontmost_pid();
//! let snapshot = WindowChangeDetector::snapshot(prior_front);
//! // … perform action …
//! let changes = snapshot.detect();
//! // changes.result_suffix() — append to ToolResult text.
//! ```
//!
//! Dropping the `Snapshot` ends the suppression lease (RAII). `detect()`
//! also drops the lease before returning — the lease's `Drop` is
//! idempotent so explicit-detect + later-drop is safe.

use crate::goat::action_latency as latency;

use std::collections::HashSet;
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use cua_driver_core::window_observation::WindowObservationBounds;

use crate::apps;
use crate::focus_arbiter;
use crate::focus_steal::{self, SuppressionLease};
use crate::windows::{self, WindowInfo};

/// One window that appeared between `snapshot()` and `detect()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowEvent {
    pub window_id: u32,
    pub pid: i32,
    pub app_name: String,
    pub title: String,
}

/// State captured immediately before the action fires.
///
/// Holds:
/// - `window_ids` — the set of visible layer-0 window IDs at snapshot
///   time. `detect()` diffs against this.
/// - `front_pid` — the OS frontmost pid at snapshot time. `detect()`
///   reports whether a *different* pid became frontmost. The wildcard
///   suppressor in `focus_steal` will normally restore the original
///   front before `detect()`'s poll loop observes the change, so this
///   field is best-effort.
/// - `_lease` — the wildcard suppression lease. Dropping the snapshot
///   ends suppression. Held inside `Option` so `detect()` can take it
///   and drop early.
pub struct Snapshot {
    window_ids: HashSet<u32>,
    front_pid: Option<i32>,
    _lease: Option<SuppressionLease>,
    /// A change the previous action's detached tail saw after that action
    /// had returned; reported on this action's result.
    earlier: Option<Late>,
}

/// Result of `detect()` — what changed during the action window.
#[derive(Debug, Clone)]
pub struct Changes {
    pub new_windows: Vec<WindowEvent>,
    pub foreground_changed: bool,
    /// Windows the previous action opened after its result had returned.
    pub earlier_new_windows: Vec<WindowEvent>,
    /// The previous action made another app frontmost after it returned.
    pub earlier_foreground_changed: bool,
    /// Whether the post-action window poll ran. `false` when the host bound
    /// skipped it or the poll task was lost: an empty `new_windows` then means
    /// nothing was watched, not that nothing opened.
    pub polled: bool,
    /// The caller passed `post_action_wait: "none"`: the result did not wait
    /// for a change, and the watch runs detached (see
    /// [`cua_driver_core::post_action_wait`]). The result says so instead of
    /// reporting "no change".
    pub deferred: bool,
}

impl Changes {
    pub fn no_change() -> Self {
        Self {
            new_windows: Vec::new(),
            foreground_changed: false,
            earlier_new_windows: Vec::new(),
            earlier_foreground_changed: false,
            polled: true,
            deferred: false,
        }
    }

    fn with_earlier(mut self, earlier: Option<Late>) -> Self {
        if let Some(late) = earlier {
            self.earlier_new_windows = late.new_windows;
            self.earlier_foreground_changed = late.foreground_changed;
        }
        self
    }

    pub fn not_polled() -> Self {
        Self {
            polled: false,
            ..Self::no_change()
        }
    }

    /// The result returned without waiting for a change; the watch went on
    /// detached.
    pub fn deferred() -> Self {
        Self {
            deferred: true,
            ..Self::not_polled()
        }
    }

    /// Window identity from the sampled result and the previous action's
    /// detached tail. The layer-0 diff cannot prove that nothing else opened.
    pub fn opened_surfaces(
        &self,
    ) -> (
        Option<cua_driver_contract::OpenedSurfacesStatus>,
        Option<Vec<cua_driver_contract::OpenedSurface>>,
    ) {
        let surfaces: Vec<_> = self
            .earlier_new_windows
            .iter()
            .chain(&self.new_windows)
            .map(|window| {
                let owner_pid = u32::try_from(window.pid).ok().filter(|pid| *pid > 0);
                let window_id = (window.window_id > 0).then_some(u64::from(window.window_id));
                let target = owner_pid.zip(window_id).map(|(pid, window_id)| {
                    cua_driver_contract::OpenedSurfaceTarget { pid, window_id }
                });
                cua_driver_contract::OpenedSurface {
                    kind: cua_driver_contract::OpenedSurfaceKind::Unknown,
                    owner_pid,
                    window_id,
                    target,
                    bounds: None,
                    title: Some(window.title.clone()),
                }
            })
            .collect();
        if surfaces.is_empty() {
            (None, None)
        } else {
            (
                Some(cua_driver_contract::OpenedSurfacesStatus::Partial),
                Some(surfaces),
            )
        }
    }

    /// Add opened-window identity to an action's structured result:
    /// `new_windows` for windows this action opened (the Linux result's
    /// shape) and `earlier_new_windows` for those the previous action's
    /// detached tail saw. Empty lists are omitted.
    pub fn add_window_identity(&self, structured: &mut serde_json::Value) {
        for (key, windows) in [
            ("new_windows", &self.new_windows),
            ("earlier_new_windows", &self.earlier_new_windows),
        ] {
            if !windows.is_empty() {
                structured[key] = windows
                    .iter()
                    .map(|w| {
                        serde_json::json!({
                            "window_id": w.window_id,
                            "pid": w.pid,
                            "title": w.title,
                        })
                    })
                    .collect();
            }
        }
    }

    /// True when we found evidence that the action triggered a cross-app
    /// side-effect that required (or would have required) a foreground
    /// restore. Matches Swift's `Changes.needsRestore`.
    pub fn needs_restore(&self) -> bool {
        self.foreground_changed || !self.new_windows.is_empty()
    }

    /// One-liner summary to append to a tool result, or empty string
    /// when nothing interesting happened.
    ///
    /// Format mirrors Swift `WindowChangeDetector.Changes.resultSuffix`
    /// **verbatim** so MCP callers that key off the suffix wording
    /// don't need a per-binary special case.
    pub fn result_suffix(&self) -> String {
        let mut suffix = String::new();
        if !self.earlier_new_windows.is_empty() {
            suffix.push_str(&format!(
                "\n\n🪟 After the previous action returned, it opened new window(s): {}.",
                window_summaries(&self.earlier_new_windows)
            ));
        } else if self.earlier_foreground_changed {
            suffix.push_str(
                "\n\n🔀 After the previous action returned, a different app became frontmost.",
            );
        }
        if self.deferred {
            suffix.push_str(DEFERRED_NOTE);
            return suffix;
        }
        if !self.needs_restore() {
            return suffix;
        }

        if !self.new_windows.is_empty() {
            suffix.push_str(&format!(
                "\n\n🪟 Action opened new window(s): {}.",
                window_summaries(&self.new_windows)
            ));
        } else {
            suffix.push_str("\n\n🔀 Action caused a different app to become frontmost.");
        }
        suffix
    }
}

/// Result suffix for an action whose caller skipped the window-change wait.
pub(crate) const DEFERRED_NOTE: &str =
    "\n\n⏭️ Window changes not observed: post_action_wait \"none\" \
     returned without waiting. A new window or foreground change seen afterwards is reported \
     on the next action's result.";

/// `App ("Title", …); Other` for a result suffix, grouped by app name.
fn window_summaries(windows: &[WindowEvent]) -> String {
    let mut by_app: std::collections::BTreeMap<&str, Vec<&str>> = std::collections::BTreeMap::new();
    for w in windows {
        by_app.entry(&w.app_name).or_default().push(&w.title);
    }
    by_app
        .into_iter()
        .map(|(app, titles)| {
            let titles: Vec<String> = titles
                .into_iter()
                .filter(|t| !t.is_empty())
                .map(|t| format!("\"{t}\""))
                .collect();
            if titles.is_empty() {
                app.to_string()
            } else {
                format!("{app} ({})", titles.join(", "))
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Returns true when a window belongs to this cua-driver process, including
/// transient UI such as the agent cursor overlay. Those windows are internal
/// implementation details rather than action-triggered application windows.
fn is_daemon_window(window: &WindowInfo) -> bool {
    window.pid == std::process::id() as i32
}

/// Default observation deadline. New windows triggered by a click
/// typically appear within ~200ms on macOS; 1.0s gives the wildcard
/// suppressor time to fire and settle.
const DEFAULT_TIMEOUT: Duration = Duration::from_millis(1000);

/// Default inter-poll interval.
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// How long the action result itself waits for a window change. Menus,
/// popovers and sheets map well inside this. When nothing has changed by
/// then the result returns, and the rest of the observation deadline runs
/// detached (see [`Tail`]): the focus-steal lease stays armed and a late
/// window is reported on the next action's result. Before this, every
/// action that opened nothing paid the whole deadline. It was 300 ms until
/// measurement showed it was most of a direct click (the AX press itself
/// takes 3-5 ms on Calculator); a menu, popover or sheet that an AX press
/// opens is listed well inside 120 ms.
const REPORT_WINDOW: Duration = Duration::from_millis(120);

/// A late change older than this is not reported on a later result.
const LATE_REPORT_MAX_AGE: Duration = Duration::from_secs(10);

/// GOAT: the before-state of the last quiet observation's detached
/// remainder, keyed by its [`focus_arbiter::detach`] id. The arbiter owns the
/// remainder's focus-steal lease; this keeps what the next action needs to
/// report a window the remainder had not read yet (see [`superseded_change`]).
struct Tail {
    id: u64,
    window_ids: HashSet<u32>,
    front_pid: Option<i32>,
    /// The end of the previous action's observation: a tail still present
    /// after it reports nothing more.
    deadline: Instant,
}

static TAIL: Mutex<Option<Tail>> = Mutex::new(None);

/// A change a detached tail saw after its action had returned.
#[derive(Debug, Clone)]
struct Late {
    at: Instant,
    new_windows: Vec<WindowEvent>,
    foreground_changed: bool,
}

static LATE: Mutex<Option<Late>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// End the detached observation of the previous action now: forget its
/// before-state, release its focus-steal lease ([`focus_arbiter::end_detached`])
/// and the previous action's post-action focus hold. Called before the driver's
/// next action and before any intentional activation
/// ([`focus_arbiter::note_intentional`]).
pub fn end_tail() {
    drop(lock(&TAIL).take());
    focus_arbiter::end_detached();
    // The previous action's post-action focus hold ends with its watch.
    crate::focus_guard::release_detached_holds();
}

/// What a superseded tail had not read yet: windows open now that were not
/// in its before-state, and a frontmost app other than its own. The next
/// action reports it as the previous action's late change.
fn superseded_change(
    tail_windows: &HashSet<u32>,
    tail_front: Option<i32>,
    current: &[WindowInfo],
    current_front: Option<i32>,
) -> Option<Late> {
    let (new_windows, _closed) = Snapshot::diff(tail_windows, current);
    let foreground_changed = matches!(
        (tail_front, current_front),
        (Some(before), Some(now)) if before != now
    );
    (!new_windows.is_empty() || foreground_changed).then(|| Late {
        at: Instant::now(),
        new_windows,
        foreground_changed,
    })
}

/// The before-state of a tail ended at `now` by the next action, when it
/// was still inside its deadline; an expired tail reports nothing more.
fn unread_by_tail(tail: Option<Tail>, now: Instant) -> Option<(HashSet<u32>, Option<i32>)> {
    tail.filter(|tail| now <= tail.deadline)
        .map(|tail| (tail.window_ids, tail.front_pid))
}

/// Take a late change recorded by a detached tail, if it is recent.
fn take_late() -> Option<Late> {
    lock(&LATE)
        .take()
        .filter(|late| late.at.elapsed() <= LATE_REPORT_MAX_AGE)
}

/// Resolve the post-action observation bounds from raw host values against
/// the macOS defaults. Pure; `cua_driver_core::window_observation` owns the
/// parsing and clamping rules shared with the Linux adapter.
#[cfg(test)]
fn observation_bounds_from(
    timeout_raw: Option<&str>,
    poll_raw: Option<&str>,
) -> WindowObservationBounds {
    WindowObservationBounds::from_raw(
        timeout_raw,
        poll_raw,
        DEFAULT_TIMEOUT,
        DEFAULT_POLL_INTERVAL,
    )
}

/// Post-action observation bounds chosen by the embedding host through
/// `CUA_DRIVER_WINDOW_CHANGE_TIMEOUT_MS` / `CUA_DRIVER_WINDOW_CHANGE_POLL_MS`
/// on the daemon environment; `DEFAULT_TIMEOUT` / `DEFAULT_POLL_INTERVAL`
/// when unset or unparsable.
pub(crate) fn host_observation_bounds() -> WindowObservationBounds {
    WindowObservationBounds::from_env(DEFAULT_TIMEOUT, DEFAULT_POLL_INTERVAL)
}

/// Public API. Mirrors Swift `enum WindowChangeDetector` — no state of
/// its own; all state lives inside the returned `Snapshot`.
pub struct WindowChangeDetector;

impl WindowChangeDetector {
    /// Capture the current window set + frontmost pid and arm the
    /// wildcard focus-steal suppressor. Call immediately before
    /// dispatching the action.
    ///
    /// `prior_front` is the frontmost pid the **caller** already
    /// observed — typically captured one line earlier via
    /// `apps::frontmost_pid()` for the surrounding `focus_guard`
    /// lease. We use the caller's value (not a fresh re-read) so the
    /// wildcard suppressor's `restore_to` matches what the focus-guard
    /// lease saw; a race where another app became frontmost between
    /// the caller's read and this method would otherwise leave the
    /// two leases targeting different pids.
    ///
    /// Returns `Snapshot`. Drop ends suppression (via the held
    /// `SuppressionLease`); call `Snapshot::detect()` to consume the
    /// snapshot and get a `Changes` summary.
    ///
    /// Safe to call from any thread — `CGWindowListCopyWindowInfo` is
    /// documented as thread-safe.
    pub fn snapshot(prior_front: Option<i32>) -> Snapshot {
        Self::capture(prior_front, true, None)
    }

    /// Capture the same before-state without arming reactive focus suppression.
    /// Foreground delivery owns its temporary activation and restoration, so a
    /// wildcard lease would race the target while the action is settling.
    pub fn snapshot_without_suppression(prior_front: Option<i32>) -> Snapshot {
        Self::capture(prior_front, false, None)
    }

    /// Capture the before-state and suppress cross-app activations while
    /// allowing one intentional target activation.
    ///
    /// The raw background pixel-click path needs this middle ground:
    /// focus-without-raise makes `allowed_pid` AppKit-active so its event queue
    /// accepts the click, but a link or hand-off that activates a different app
    /// must still restore the user's original foreground.
    pub fn snapshot_allowing_activation(prior_front: Option<i32>, allowed_pid: i32) -> Snapshot {
        Self::capture(prior_front, true, Some(allowed_pid))
    }

    /// Select the [`crate::ax::settle::SettleConfig`] for a native vs. web-like
    /// target application.
    pub fn settle_config_for(web_like: bool) -> crate::ax::settle::SettleConfig {
        if web_like {
            crate::ax::settle::SettleConfig::web_like()
        } else {
            crate::ax::settle::SettleConfig::native()
        }
    }

    /// Wait for `pid`'s accessibility tree to quiet down after an action using
    /// an `AXObserver` on the calling thread's run loop.
    pub fn settle_target_ax(pid: i32, web_like: bool) -> crate::ax::settle::SettleOutcome {
        crate::ax::settle::wait_for_ax_settle(pid, Self::settle_config_for(web_like))
    }

    fn capture(
        prior_front: Option<i32>,
        suppress_focus: bool,
        allowed_pid: Option<i32>,
    ) -> Snapshot {
        let _latency = latency::span(latency::Stage::Snapshot);
        // A new action supersedes the previous action's detached observation.
        // Taken in one step, so the tail cannot record a change after this.
        // A tail whose lease the arbiter already released (an intentional
        // activation ended it) hands nothing on, as when end_tail took it.
        let superseded = unread_by_tail(
            lock(&TAIL)
                .take()
                .filter(|tail| focus_arbiter::holds_detached(tail.id)),
            Instant::now(),
        );
        end_tail();
        let current = host_windows();
        let window_ids: HashSet<u32> = current.iter().map(|w| w.window_id).collect();
        let mut snapshot = Self::capture_from(window_ids, prior_front, suppress_focus, allowed_pid);
        // A change the tail recorded, else one it had not read yet.
        snapshot.earlier = take_late().or_else(|| {
            superseded.and_then(|(tail_windows, tail_front)| {
                superseded_change(&tail_windows, tail_front, &current, prior_front)
            })
        });
        snapshot
    }

    /// `capture` over an already-read window set.
    fn capture_from(
        window_ids: HashSet<u32>,
        prior_front: Option<i32>,
        suppress_focus: bool,
        allowed_pid: Option<i32>,
    ) -> Snapshot {
        // Arm wildcard suppression — covers snapshot → detect window.
        // restore_to = caller-captured frontmost; target = wildcard
        // (any other pid). If there's no frontmost (rare — screensaver,
        // login window), we skip the lease; foreground-change tracking
        // still runs.
        let lease = prior_front
            .filter(|_| suppress_focus)
            .map(|restore_to| match allowed_pid {
                Some(pid) => focus_steal::begin_suppression_allowing(
                    pid,
                    restore_to,
                    "WindowChangeDetector.snapshot_allowing_activation",
                ),
                None => focus_steal::begin_suppression(
                    None, // wildcard
                    restore_to,
                    "WindowChangeDetector.snapshot",
                ),
            });

        Snapshot {
            window_ids,
            front_pid: prior_front,
            _lease: lease,
            earlier: None,
        }
    }
}

impl Snapshot {
    /// Frontmost pid at snapshot time, if any.
    pub fn front_pid(&self) -> Option<i32> {
        self.front_pid
    }

    /// Poll for up to `DEFAULT_TIMEOUT` for new windows or a
    /// foreground-app change. Returns as soon as a change is detected
    /// or the timeout elapses.
    ///
    /// An embedding host that already observes the target continuously
    /// can bound this window through `CUA_DRIVER_WINDOW_CHANGE_TIMEOUT_MS` /
    /// `CUA_DRIVER_WINDOW_CHANGE_POLL_MS` on the daemon's environment.
    /// Unset or unparsable values keep the defaults, so public callers see
    /// no behavior change.
    ///
    /// The result waits at most [`REPORT_WINDOW`] when nothing changes; the
    /// rest of the deadline runs detached with the wildcard suppression lease
    /// still held, until the driver's next action or intentional activation
    /// ends it ([`focus_arbiter::end_detached`]). A window that shows during
    /// that remainder is reported on the next action's result. A shorter
    /// timeout therefore also shortens the wildcard focus-steal protection,
    /// and a zero timeout releases it as soon as the action returns and
    /// reports no change.
    pub fn detect(self) -> Changes {
        self.detect_bounded(host_observation_bounds())
    }

    /// Detect layer-0 window changes and then wait for the target process's
    /// accessibility tree to reach a quiet window via `AXObserver`.
    pub fn detect_and_settle_ax(
        self,
        target_pid: i32,
        web_like: bool,
    ) -> (Changes, crate::ax::settle::SettleOutcome) {
        let changes = self.detect();
        let outcome = WindowChangeDetector::settle_target_ax(target_pid, web_like);
        (changes, outcome)
    }

    /// `detect()` with explicit bounds. A zero timeout drops the snapshot
    /// (and its wildcard suppression lease) immediately without reading
    /// the window list again.
    pub(crate) fn detect_bounded(self, bounds: WindowObservationBounds) -> Changes {
        self.detect_bounded_with(bounds, observe_host)
    }

    /// `detect_bounded` over an explicit observer of the current layer-0
    /// windows and frontmost pid.
    fn detect_bounded_with(
        self,
        bounds: WindowObservationBounds,
        observe: impl FnMut() -> (Vec<WindowInfo>, Option<i32>) + Send + 'static,
    ) -> Changes {
        self.detect_bounded_reporting(bounds, REPORT_WINDOW, observe)
    }

    /// [`detect_bounded_with`](Self::detect_bounded_with) with an explicit
    /// report window: how long the result waits for a change before the rest
    /// of the deadline runs detached.
    fn detect_bounded_reporting(
        self,
        bounds: WindowObservationBounds,
        report_window: Duration,
        observe: impl FnMut() -> (Vec<WindowInfo>, Option<i32>) + Send + 'static,
    ) -> Changes {
        self.detect_bounded_until(bounds, report_window, observe, || false)
    }

    /// [`detect_bounded_reporting`](Self::detect_bounded_reporting) that also
    /// ends the report window when the action's own effect has settled.
    ///
    /// `settled` lets the action end the report window early: once it returns
    /// true with no window or foreground change seen, the result returns and
    /// the rest of the deadline runs detached exactly as after a quiet report
    /// window. It never extends the wait, and it is not consulted by the
    /// detached tail, so the focus-steal lease's lifetime is unchanged.
    fn detect_bounded_until(
        mut self,
        bounds: WindowObservationBounds,
        report_window: Duration,
        observe: impl FnMut() -> (Vec<WindowInfo>, Option<i32>) + Send + 'static,
        mut settled: impl FnMut() -> bool,
    ) -> Changes {
        let _latency = latency::span(latency::Stage::Detector);
        let earlier = self.earlier.take();
        if bounds.skips_observation() {
            latency::detector_exit("skipped");
            drop(self);
            return Changes::not_polled().with_earlier(earlier);
        }
        let started = Instant::now();
        if report_window.is_zero() {
            // The caller skipped the wait: the whole deadline runs detached,
            // lease held, exactly as the remainder of a quiet poll does.
            self.continue_detached(started + bounds.timeout, bounds.poll, observe);
            return Changes::deferred().with_earlier(earlier);
        }
        let report = report_window.min(bounds.timeout);
        let mut observe = observe;
        let changes =
            match self.poll_until(started + report, bounds.poll, &mut observe, &mut settled) {
                Ok(changes) => {
                    latency::detector_exit("change");
                    changes
                }
                Err(quiet) => {
                    latency::detector_exit(if report < bounds.timeout {
                        "report_window"
                    } else {
                        "timeout"
                    });
                    quiet.continue_detached(started + bounds.timeout, bounds.poll, observe);
                    Changes::no_change()
                }
            };
        changes.with_earlier(earlier)
    }

    /// Async wrapper around `detect()` — runs the synchronous poll
    /// loop on a `spawn_blocking` thread so it doesn't stall the
    /// tokio runtime. Most action-tool call sites should prefer this
    /// over the blocking `detect()`.
    pub async fn detect_async(self) -> Changes {
        self.detect_async_until(|| false).await
    }

    /// [`detect_async`](Self::detect_async) whose result returns as soon as
    /// `settled` reports the action's own effect complete, instead of waiting
    /// out the report window. A window or foreground change seen first is
    /// still reported, and the detached remainder (and its lease) runs to the
    /// same deadline. `settled` runs on the blocking poll thread.
    pub async fn detect_async_until(
        self,
        settled: impl FnMut() -> bool + Send + 'static,
    ) -> Changes {
        // A step of a batch returns after a shorter report window, because
        // the next step follows at once. The pacing is read here: a blocking
        // thread does not inherit the task's batch marker.
        // `post_action_wait: "none"` skips the wait altogether.
        let report_window = match cua_driver_core::post_action_wait::current() {
            cua_driver_core::post_action_wait::PostActionWait::None => Duration::ZERO,
            cua_driver_core::post_action_wait::PostActionWait::Default => {
                cua_driver_core::step_pacing::report_window(REPORT_WINDOW)
            }
        };
        // Move the Snapshot (and its embedded lease) onto the blocking
        // thread; the lease's Drop runs there when detect_with returns.
        latency::spawn_blocking(move || {
            self.detect_bounded_until(
                host_observation_bounds(),
                report_window,
                observe_host,
                settled,
            )
        })
        .await
        .unwrap_or_else(|_| {
            latency::detector_exit("join_error");
            Changes::not_polled()
        })
    }

    /// [`detect_async`](Self::detect_async) for an action whose result must
    /// not wait for a window it did not open (a click): one sample right
    /// away, a change in it reported; otherwise the result returns at once
    /// and the whole deadline runs detached, so a window that shows later is
    /// reported on the next action's result. `post_action_wait: "none"`
    /// skips even the sample.
    pub async fn detect_sampled_async(self) -> Changes {
        let skip = matches!(
            cua_driver_core::post_action_wait::current(),
            cua_driver_core::post_action_wait::PostActionWait::None
        );
        latency::spawn_blocking(move || {
            if skip {
                self.detect_bounded_reporting(
                    host_observation_bounds(),
                    Duration::ZERO,
                    observe_host,
                )
            } else {
                self.detect_bounded_sampled(host_observation_bounds(), observe_host)
            }
        })
        .await
        .unwrap_or_else(|_| {
            latency::detector_exit("join_error");
            Changes::not_polled()
        })
    }

    /// One immediate sample against the snapshot, with no sleep: its change,
    /// or no change with the deadline handed to the detached watch.
    fn detect_bounded_sampled(
        mut self,
        bounds: WindowObservationBounds,
        mut observe: impl FnMut() -> (Vec<WindowInfo>, Option<i32>) + Send + 'static,
    ) -> Changes {
        let _latency = latency::span(latency::Stage::Detector);
        let earlier = self.earlier.take();
        if bounds.skips_observation() {
            latency::detector_exit("skipped");
            drop(self);
            return Changes::not_polled().with_earlier(earlier);
        }
        let started = Instant::now();
        let changes = match self.observe_once(&mut observe) {
            Some(changes) => {
                latency::detector_exit("change");
                drop(self);
                changes
            }
            None => {
                latency::detector_exit("report_window");
                self.continue_detached(started + bounds.timeout, bounds.poll, observe);
                Changes::no_change()
            }
        };
        changes.with_earlier(earlier)
    }

    /// One observation against the snapshot: the change it shows, if any.
    fn observe_once(
        &self,
        observe: &mut impl FnMut() -> (Vec<WindowInfo>, Option<i32>),
    ) -> Option<Changes> {
        let (current, current_front) = observe();
        // Keep the live detector and the pure regression tests on the same
        // diff path so daemon-window filtering cannot drift between them.
        let (new_windows, _closed) = Self::diff(&self.window_ids, &current);
        let foreground_changed = match (self.front_pid, current_front) {
            (Some(orig), Some(cur)) => orig != cur,
            _ => false,
        };
        (!new_windows.is_empty() || foreground_changed).then(|| Changes {
            new_windows,
            foreground_changed,
            ..Changes::no_change()
        })
    }

    /// Poll until a change shows (`Ok`, the lease is dropped) or `deadline`
    /// passes, or `settled` holds, with none (`Err`, the snapshot and its
    /// lease handed back).
    fn poll_until(
        self,
        deadline: Instant,
        poll_interval: Duration,
        observe: &mut impl FnMut() -> (Vec<WindowInfo>, Option<i32>),
        settled: &mut impl FnMut() -> bool,
    ) -> Result<Changes, Self> {
        loop {
            latency::detector_sleep(poll_interval);
            if let Some(changes) = self.observe_once(observe) {
                return Ok(changes);
            }
            if Instant::now() >= deadline || settled() {
                return Err(self);
            }
        }
    }

    /// Keep observing on a background thread until `deadline`, holding the
    /// focus-steal lease, after the action's result has returned. A change
    /// seen here is recorded for the next action's result. The next action, or
    /// an intentional activation, ends it early
    /// ([`focus_arbiter::end_detached`]).
    fn continue_detached(
        mut self,
        deadline: Instant,
        poll_interval: Duration,
        mut observe: impl FnMut() -> (Vec<WindowInfo>, Option<i32>) + Send + 'static,
    ) {
        if Instant::now() >= deadline {
            return;
        }
        let id = focus_arbiter::detach(self._lease.take());
        *lock(&TAIL) = Some(Tail {
            id,
            window_ids: self.window_ids.clone(),
            front_pid: self.front_pid,
            deadline,
        });
        let still_mine = move || focus_arbiter::holds_detached(id);
        let spawned = std::thread::Builder::new()
            .name("cua-window-watch".into())
            .spawn(crate::input::worker_context::wrap_blocking(move || {
                loop {
                    std::thread::sleep(poll_interval);
                    if !still_mine() {
                        return;
                    }
                    if let Some(changes) = self.observe_once(&mut observe) {
                        // Recorded under the tail lock: a next action that
                        // ended this tail (and reported the change itself)
                        // never sees a stale record written after it.
                        let tail = lock(&TAIL);
                        // A later action ended this tail and owns the lease.
                        if tail.as_ref().is_none_or(|tail| tail.id != id) {
                            return;
                        }
                        // A read that returned after the deadline may show a
                        // later change: it is not the action's. The deadline
                        // has passed, so release the lease now.
                        if Instant::now() > deadline {
                            drop(tail);
                            break;
                        }
                        *lock(&LATE) = Some(Late {
                            at: Instant::now(),
                            new_windows: changes.new_windows,
                            foreground_changed: changes.foreground_changed,
                        });
                        drop(tail);
                        // Keep the lease until the deadline: the change may be
                        // an activation it is still reverting.
                        break;
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if !remaining.is_zero() {
                    std::thread::sleep(remaining);
                }
                focus_arbiter::release_detached(id);
                let mut tail = lock(&TAIL);
                if tail.as_ref().is_some_and(|tail| tail.id == id) {
                    tail.take();
                }
            }));
        latency::tail_spawned(spawned.is_ok());
        if spawned.is_err() {
            // No thread: release the lease now rather than holding it forever.
            focus_arbiter::release_detached(id);
        }
    }

    // ── Internal helpers — also used by unit tests so the diff logic can be
    // exercised without driving the live window enumerator. ──────────────

    /// Pure-function diff: given the snapshot's window-id set + a
    /// list of currently-visible windows, return the (opened, closed)
    /// classification. Opened windows owned by this daemon are excluded so
    /// transient UI such as the cursor overlay is not reported as an action
    /// side effect.
    pub(crate) fn diff(
        snapshot_ids: &HashSet<u32>,
        current: &[WindowInfo],
    ) -> (Vec<WindowEvent>, Vec<u32>) {
        let current_ids: HashSet<u32> = current.iter().map(|w| w.window_id).collect();
        let opened: Vec<WindowEvent> = current
            .iter()
            .filter(|w| !snapshot_ids.contains(&w.window_id))
            .filter(|w| !is_daemon_window(w))
            .map(|w| WindowEvent {
                window_id: w.window_id,
                pid: w.pid,
                app_name: w.app_name.clone(),
                title: w.title.clone(),
            })
            .collect();
        let closed: Vec<u32> = snapshot_ids
            .iter()
            .copied()
            .filter(|id| !current_ids.contains(id))
            .collect();
        (opened, closed)
    }
}

/// The host's visible layer-0 windows.
fn host_windows() -> Vec<WindowInfo> {
    windows::visible_windows_without_spaces()
}

/// One live observation for the poll loop: layer-0 windows and the frontmost pid.
fn observe_host() -> (Vec<WindowInfo>, Option<i32>) {
    (latency::enumerate(host_windows), apps::frontmost_pid())
}

// ── Tests ────────────────────────────────────────────────────────────────────

/// Time-boxed observation of a window list that never changes, as for an
/// action that opens nothing. Support for the step-latency benchmark.
#[cfg(test)]
pub(crate) fn observe_quiet_window_list(bounds: WindowObservationBounds, report_window: Duration) {
    let snap = WindowChangeDetector::capture_from(HashSet::new(), Some(7), false, None);
    let _ = snap.detect_bounded_reporting(bounds, report_window, || (Vec::new(), Some(7)));
    focus_arbiter::end_detached();
}

/// The report window of a direct call. Support for the step-latency benchmark.
#[cfg(test)]
pub(crate) const DIRECT_REPORT_WINDOW: Duration = REPORT_WINDOW;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::WindowBounds;

    fn win(window_id: u32, pid: i32, app_name: &str, title: &str) -> WindowInfo {
        WindowInfo {
            window_id,
            pid,
            app_name: app_name.to_owned(),
            title: title.to_owned(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            },
            layer: 0,
            z_index: Some(0),
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
        }
    }

    /// Regression for trycua/cua#1592 Bug 2. This exercises the same `diff`
    /// path used by `detect_with`, rather than separately testing a predicate
    /// that production could accidentally stop applying.
    #[test]
    fn diff_excludes_new_windows_owned_by_the_daemon() {
        let snap: HashSet<u32> = [1].into_iter().collect();
        let daemon_pid = std::process::id() as i32;
        let cur = vec![
            win(1, daemon_pid + 1, "Safari", "Home"),
            win(2, daemon_pid, "Cua Driver", ""),
            win(3, daemon_pid + 2, "Mail", "Inbox"),
        ];

        let (opened, closed) = Snapshot::diff(&snap, &cur);

        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].window_id, 3);
        assert_eq!(opened[0].app_name, "Mail");
        assert!(closed.is_empty());
    }

    #[test]
    fn changes_result_suffix_no_change_is_empty() {
        let c = Changes::no_change();
        assert_eq!(c.result_suffix(), "");
        assert!(!c.needs_restore());
    }

    #[test]
    fn opened_surfaces_maps_detached_and_immediate_window_identity() {
        let changes = Changes {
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
        };
        let (status, surfaces) = changes.opened_surfaces();
        assert_eq!(
            status,
            Some(cua_driver_contract::OpenedSurfacesStatus::Partial)
        );
        assert_eq!(
            serde_json::to_value(surfaces).unwrap(),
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
            ])
        );
    }

    #[test]
    fn opened_surfaces_omits_empty_or_incomplete_observations() {
        let foreground_only = Changes {
            foreground_changed: true,
            ..Changes::no_change()
        };
        for changes in [
            Changes::no_change(),
            Changes::not_polled(),
            Changes::deferred(),
            foreground_only,
        ] {
            assert_eq!(changes.opened_surfaces(), (None, None));
        }
    }

    #[test]
    fn window_identity_keeps_earlier_and_current_windows_apart() {
        let changes = Changes {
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
        };
        let mut structured = serde_json::json!({ "effect": "unverifiable" });
        changes.add_window_identity(&mut structured);
        assert_eq!(
            structured,
            serde_json::json!({
                "effect": "unverifiable",
                "new_windows": [
                    {"window_id": 202, "pid": 1002, "title": "Immediate window"}
                ],
                "earlier_new_windows": [
                    {"window_id": 101, "pid": 1001, "title": "Detached tail"}
                ]
            })
        );

        let earlier_only = Changes {
            new_windows: Vec::new(),
            ..changes
        };
        let mut structured = serde_json::json!({});
        earlier_only.add_window_identity(&mut structured);
        assert!(structured.get("new_windows").is_none());
        assert_eq!(structured["earlier_new_windows"][0]["window_id"], 101);

        for empty in [
            Changes::no_change(),
            Changes::not_polled(),
            Changes::deferred(),
        ] {
            let mut structured = serde_json::json!({});
            empty.add_window_identity(&mut structured);
            assert_eq!(structured, serde_json::json!({}));
        }
    }

    #[test]
    fn changes_result_suffix_single_new_window_with_title() {
        let c = Changes {
            polled: true,
            new_windows: vec![WindowEvent {
                window_id: 99,
                pid: 100,
                app_name: "Chrome".into(),
                title: "New Tab".into(),
            }],
            foreground_changed: false,
            ..Changes::no_change()
        };
        assert!(c.needs_restore());
        assert_eq!(
            c.result_suffix(),
            "\n\n🪟 Action opened new window(s): Chrome (\"New Tab\")."
        );
    }

    #[test]
    fn changes_result_suffix_groups_windows_by_app() {
        let c = Changes {
            polled: true,
            new_windows: vec![
                WindowEvent {
                    window_id: 1,
                    pid: 100,
                    app_name: "Chrome".into(),
                    title: "Tab A".into(),
                },
                WindowEvent {
                    window_id: 2,
                    pid: 100,
                    app_name: "Chrome".into(),
                    title: "Tab B".into(),
                },
                WindowEvent {
                    window_id: 3,
                    pid: 101,
                    app_name: "Mail".into(),
                    title: "".into(),
                },
            ],
            foreground_changed: true,
            ..Changes::no_change()
        };
        let suffix = c.result_suffix();
        // BTreeMap sort order is alphabetical by app name → Chrome before Mail.
        assert_eq!(
            suffix,
            "\n\n🪟 Action opened new window(s): Chrome (\"Tab A\", \"Tab B\"); Mail."
        );
    }

    #[test]
    fn changes_result_suffix_foreground_change_only() {
        let c = Changes {
            polled: true,
            new_windows: vec![],
            foreground_changed: true,
            ..Changes::no_change()
        };
        assert!(c.needs_restore());
        assert_eq!(
            c.result_suffix(),
            "\n\n🔀 Action caused a different app to become frontmost."
        );
    }

    #[test]
    fn changes_result_suffix_empty_title_is_dropped() {
        let c = Changes {
            polled: true,
            new_windows: vec![WindowEvent {
                window_id: 1,
                pid: 100,
                app_name: "Finder".into(),
                title: "".into(),
            }],
            foreground_changed: false,
            ..Changes::no_change()
        };
        // No title → just the app name, no parentheses.
        assert_eq!(
            c.result_suffix(),
            "\n\n🪟 Action opened new window(s): Finder."
        );
    }

    #[test]
    fn host_bounds_unset_keep_macos_defaults() {
        let b = observation_bounds_from(None, None);
        assert_eq!(b.timeout, DEFAULT_TIMEOUT);
        assert_eq!(b.poll, DEFAULT_POLL_INTERVAL);
        assert!(!b.skips_observation());
    }

    #[test]
    fn host_bounds_valid_values_are_honored() {
        let b = observation_bounds_from(Some("200"), Some("20"));
        assert_eq!(b.timeout, Duration::from_millis(200));
        assert_eq!(b.poll, Duration::from_millis(20));
    }

    #[test]
    fn host_bounds_zero_timeout_skips_observation() {
        let b = observation_bounds_from(Some("0"), None);
        assert!(b.skips_observation());
        assert!(!b.poll.is_zero());
    }

    #[test]
    fn host_bounds_invalid_values_keep_macos_defaults() {
        for raw in ["", "abc", "-5", "2.5", "99999999999999999999"] {
            let b = observation_bounds_from(Some(raw), Some(raw));
            assert_eq!(b.timeout, DEFAULT_TIMEOUT, "timeout for {raw:?}");
            assert_eq!(b.poll, DEFAULT_POLL_INTERVAL, "poll for {raw:?}");
        }
    }

    #[test]
    fn host_bounds_too_large_values_are_clamped() {
        use cua_driver_core::window_observation::{
            MAX_WINDOW_CHANGE_POLL, MAX_WINDOW_CHANGE_TIMEOUT,
        };
        let b = observation_bounds_from(Some("3600000"), Some("60000"));
        assert_eq!(b.timeout, MAX_WINDOW_CHANGE_TIMEOUT);
        assert_eq!(b.poll, MAX_WINDOW_CHANGE_POLL);
    }

    /// A zero timeout returns immediately with no change instead of
    /// sleeping a poll interval, and never observes the host again.
    #[test]
    fn zero_timeout_detect_returns_without_polling() {
        let snap = WindowChangeDetector::capture_from(HashSet::new(), None, false, None);
        let started = Instant::now();
        let changes = snap.detect_bounded_with(observation_bounds_from(Some("0"), None), || {
            panic!("a zero timeout must not observe the host")
        });
        assert!(started.elapsed() < DEFAULT_POLL_INTERVAL);
        assert!(!changes.polled);
        assert!(!changes.needs_restore());
        assert_eq!(changes.result_suffix(), "");
    }

    /// The other half of the pair above: a poll that ran is `polled` whether
    /// or not anything opened before its deadline, so a skipped poll never
    /// reads as a quiet one.
    #[test]
    fn a_poll_that_ran_is_polled_even_when_it_times_out() {
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let observations = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = observations.clone();
        let changes =
            snap.detect_bounded_with(observation_bounds_from(Some("30"), Some("10")), move || {
                counter.fetch_add(1, Ordering::SeqCst);
                (vec![win(1, 7, "App", "Main")], Some(7))
            });
        assert!(changes.polled);
        assert!(observations.load(Ordering::SeqCst) >= 1);
        assert!(changes.new_windows.is_empty());
        assert!(!changes.foreground_changed);
    }

    /// A poll reports a newly opened window and a foreground change as soon
    /// as it observes them.
    #[test]
    fn a_poll_reports_new_windows_and_foreground_changes() {
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let changes =
            snap.detect_bounded_with(observation_bounds_from(Some("1000"), Some("1")), || {
                (
                    vec![win(1, 7, "App", "Main"), win(2, 8, "Other", "Popup")],
                    Some(8),
                )
            });
        assert!(changes.polled);
        assert!(changes.foreground_changed);
        assert_eq!(
            changes
                .new_windows
                .iter()
                .map(|w| w.window_id)
                .collect::<Vec<_>>(),
            vec![2]
        );
    }

    /// Regression: the snapshot must store the caller's captured front pid
    /// verbatim (rather than re-reading it inside the function and racing
    /// with concurrent activations).
    #[test]
    fn snapshot_stores_caller_prior_front() {
        // Use an obviously bogus pid so we'd notice if the impl silently
        // fell back to a live frontmost read.
        let bogus_prior = Some(424242_i32);
        let snap = WindowChangeDetector::capture_from(HashSet::new(), bogus_prior, false, None);
        assert_eq!(snap.front_pid(), bogus_prior);

        let snap_none = WindowChangeDetector::capture_from(HashSet::new(), None, true, None);
        assert_eq!(snap_none.front_pid(), None);
        assert!(
            snap_none._lease.is_none(),
            "no frontmost pid means no lease"
        );
    }

    /// The tail state is process-wide; tests that touch it run one at a time.
    static TAIL_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// A quiet action returns after the report window, not the whole
    /// deadline, and the remainder keeps running detached.
    #[test]
    fn a_quiet_poll_returns_after_the_report_window_and_detaches_the_rest() {
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let started = Instant::now();
        let changes = snap
            .detect_bounded_with(observation_bounds_from(Some("3000"), Some("10")), || {
                (vec![win(1, 7, "App", "Main")], Some(7))
            });
        let elapsed = started.elapsed();
        assert!(changes.polled);
        assert!(!changes.needs_restore());
        assert!(elapsed >= REPORT_WINDOW, "returned after {elapsed:?}");
        assert!(
            elapsed < Duration::from_millis(1500),
            "returned after {elapsed:?}"
        );
        assert!(focus_arbiter::has_detached(), "the remainder runs detached");
        focus_arbiter::end_detached();
        assert!(!focus_arbiter::has_detached());
    }

    /// A step of a batch returns after the batch report window, not the
    /// 3 s deadline, and the rest of the deadline still runs detached with
    /// the lease held. Which window a step gets (batch against direct) is
    /// `step_pacing`'s, tested there without a clock; the direct window is
    /// now only 20 ms longer, too close for a wall-clock comparison.
    ///
    /// The upper bound is a wall-clock comparison, so a loaded runner can
    /// overshoot it once; a few attempts keep the test from flaking.
    #[test]
    fn a_batched_quiet_poll_returns_after_the_batch_report_window() {
        use cua_driver_core::step_pacing::BATCH_REPORT_WINDOW;
        let _serial = lock(&TAIL_TEST_LOCK);
        let mut elapsed = Duration::ZERO;
        for _ in 0..5 {
            focus_arbiter::end_detached();
            let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
            let started = Instant::now();
            let changes = snap.detect_bounded_reporting(
                observation_bounds_from(Some("3000"), Some("10")),
                BATCH_REPORT_WINDOW,
                || (vec![win(1, 7, "App", "Main")], Some(7)),
            );
            elapsed = started.elapsed();
            assert!(changes.polled);
            assert!(!changes.needs_restore());
            assert!(elapsed >= BATCH_REPORT_WINDOW, "returned after {elapsed:?}");
            assert!(focus_arbiter::has_detached(), "the remainder runs detached");
            if elapsed < BATCH_REPORT_WINDOW * 3 {
                break;
            }
        }
        focus_arbiter::end_detached();
        assert!(
            elapsed < BATCH_REPORT_WINDOW * 3,
            "a batched step waited for the observation deadline: {elapsed:?}"
        );
    }

    /// An action whose own effect has settled returns before the report
    /// window ends, and the remainder still runs detached with its lease, so
    /// focus protection lasts as long as before (trycua/cua#4792).
    #[test]
    fn a_settled_action_returns_early_and_keeps_the_detached_watch() {
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let started = Instant::now();
        let changes = snap.detect_bounded_until(
            observation_bounds_from(Some("3000"), Some("10")),
            REPORT_WINDOW,
            || (vec![win(1, 7, "App", "Main")], Some(7)),
            move || started.elapsed() >= Duration::from_millis(30),
        );
        let elapsed = started.elapsed();
        assert!(changes.polled && !changes.needs_restore());
        assert!(
            elapsed < REPORT_WINDOW,
            "a settled action waited out the report window: {elapsed:?}"
        );
        assert!(focus_arbiter::has_detached(), "the remainder runs detached");
        focus_arbiter::end_detached();
    }

    /// A window that opens before the action settles is still reported.
    #[test]
    fn a_window_seen_before_settling_is_still_reported() {
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let changes = snap.detect_bounded_until(
            observation_bounds_from(Some("3000"), Some("10")),
            REPORT_WINDOW,
            || {
                (
                    vec![win(1, 7, "App", "Main"), win(2, 7, "App", "Sheet")],
                    Some(7),
                )
            },
            || true,
        );
        assert_eq!(changes.new_windows.len(), 1);
        assert!(!focus_arbiter::has_detached());
    }

    /// The shorter window still reports a window that opens inside it.
    #[test]
    fn a_batched_poll_still_reports_a_window_that_opens_quickly() {
        use cua_driver_core::step_pacing::BATCH_REPORT_WINDOW;
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
        let started = Instant::now();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let changes = snap.detect_bounded_reporting(
            observation_bounds_from(Some("3000"), Some("10")),
            BATCH_REPORT_WINDOW,
            move || {
                if started.elapsed() > Duration::from_millis(40) {
                    (
                        vec![win(1, 7, "App", "Main"), win(2, 7, "App", "Menu")],
                        Some(7),
                    )
                } else {
                    (vec![win(1, 7, "App", "Main")], Some(7))
                }
            },
        );
        assert_eq!(changes.new_windows.len(), 1);
    }

    /// `post_action_wait: "none"` (a zero report window) returns at once
    /// without observing, says so, and hands the whole deadline to the
    /// detached watch, which still records a late window.
    #[test]
    fn a_skipped_wait_returns_at_once_and_watches_detached() {
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
        lock(&LATE).take();
        let opened = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed_opened = opened.clone();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let started = Instant::now();
        let changes = snap.detect_bounded_reporting(
            observation_bounds_from(Some("2000"), Some("10")),
            Duration::ZERO,
            move || {
                if observed_opened.load(Ordering::SeqCst) {
                    (
                        vec![win(1, 7, "App", "Main"), win(2, 7, "App", "Save")],
                        Some(7),
                    )
                } else {
                    (vec![win(1, 7, "App", "Main")], Some(7))
                }
            },
        );
        let elapsed = started.elapsed();
        assert!(changes.deferred && !changes.polled);
        assert!(!changes.needs_restore());
        assert!(
            elapsed < Duration::from_millis(100),
            "returned after {elapsed:?}"
        );
        assert_eq!(changes.result_suffix(), DEFERRED_NOTE);
        assert!(focus_arbiter::has_detached(), "the deadline runs detached");
        opened.store(true, Ordering::SeqCst);
        let wait_until = Instant::now() + Duration::from_secs(2);
        while lock(&LATE).is_none() && Instant::now() < wait_until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            take_late().is_some_and(|late| late.new_windows.len() == 1),
            "the detached watch records the late window"
        );
        focus_arbiter::end_detached();
    }

    /// The desktop lane is held through the action and its report window,
    /// never through the detached supervision: once the action's call ends,
    /// the next desktop action is admitted while the first action's watch and
    /// focus-steal lease are still running (trycua/cua#4771).
    #[test]
    fn the_desktop_lane_is_free_while_the_detached_watch_runs() {
        use cua_driver_core::tool::DesktopCall;
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let call = DesktopCall::acquire().await.expect("desktop lane");
            let started = Instant::now();
            let changes = call
                .scope(async {
                    // Captured inside the action, as an adapter captures it.
                    let snap = WindowChangeDetector::capture_from(
                        HashSet::from([1]),
                        Some(7),
                        false,
                        None,
                    );
                    snap.detect_bounded_with(
                        observation_bounds_from(Some("10000"), Some("10")),
                        || (vec![win(1, 7, "App", "Main")], Some(7)),
                    )
                })
                .await;
            drop(call);
            assert!(changes.polled && !changes.needs_restore());
            assert!(focus_arbiter::has_detached(), "the remainder runs detached");
            let next = tokio::time::timeout(Duration::from_secs(5), DesktopCall::acquire())
                .await
                .expect("the next desktop action waited for the detached watch")
                .expect("desktop lane");
            assert!(
                focus_arbiter::has_detached(),
                "the next action was admitted only after the detached watch ended"
            );
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "admitted after {:?}",
                started.elapsed()
            );
            drop(next);
        });
        focus_arbiter::end_detached();
    }

    /// A deadline inside the report window behaves as before: no tail.
    #[test]
    fn a_short_deadline_leaves_no_detached_tail() {
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let changes = snap
            .detect_bounded_with(observation_bounds_from(Some("40"), Some("10")), || {
                (vec![win(1, 7, "App", "Main")], Some(7))
            });
        assert!(!changes.needs_restore());
        assert!(!focus_arbiter::has_detached());
    }

    /// A next action that supersedes a tail before its next read still
    /// reports what the tail had not read: a window that opened, and another
    /// frontmost app.
    #[test]
    fn a_superseded_tail_still_reports_what_it_had_not_read() {
        let tail_windows = HashSet::from([1]);
        let opened = superseded_change(
            &tail_windows,
            Some(7),
            &[win(1, 7, "App", "Main"), win(2, 7, "App", "Save")],
            Some(7),
        )
        .expect("the new window is reported");
        assert_eq!(opened.new_windows.len(), 1);
        assert!(!opened.foreground_changed);
        let fronted =
            superseded_change(&tail_windows, Some(7), &[win(1, 7, "App", "Main")], Some(8))
                .expect("the foreground change is reported");
        assert!(fronted.foreground_changed && fronted.new_windows.is_empty());
        assert!(
            superseded_change(&tail_windows, Some(7), &[win(1, 7, "App", "Main")], Some(7))
                .is_none()
        );
    }

    /// A tail superseded after its deadline hands nothing to the next action.
    #[test]
    fn only_a_tail_inside_its_deadline_hands_its_before_state_on() {
        let start = Instant::now();
        let tail = || Tail {
            id: 0,
            window_ids: HashSet::from([1]),
            front_pid: Some(7),
            deadline: start + Duration::from_millis(100),
        };
        assert_eq!(
            unread_by_tail(Some(tail()), start + Duration::from_millis(100)),
            Some((HashSet::from([1]), Some(7)))
        );
        assert_eq!(
            unread_by_tail(Some(tail()), start + Duration::from_millis(101)),
            None
        );
        assert_eq!(unread_by_tail(None, start), None);
    }

    /// A click's sampled observation reads once, without sleeping first, and
    /// returns a quiet result at once with the deadline running detached.
    #[test]
    fn a_sampled_quiet_observation_reads_once_and_returns_with_a_detached_tail() {
        let _serial = lock(&TAIL_TEST_LOCK);
        end_tail();
        let observations = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = observations.clone();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        // The detached watch sleeps a whole poll (1 s) before its first read,
        // so every read counted at return is the result's own.
        let changes = snap.detect_bounded_sampled(
            observation_bounds_from(Some("2000"), Some("1000")),
            move || {
                counter.fetch_add(1, Ordering::SeqCst);
                (vec![win(1, 7, "App", "Main")], Some(7))
            },
        );
        assert_eq!(observations.load(Ordering::SeqCst), 1);
        assert!(changes.polled && !changes.deferred);
        assert!(changes.new_windows.is_empty() && !changes.foreground_changed);
        assert_eq!(changes.result_suffix(), "");
        assert!(lock(&TAIL).is_some(), "the deadline runs detached");
        end_tail();
    }

    /// A window already listed at the sample is reported on this result,
    /// with no tail left behind.
    #[test]
    fn a_sampled_observation_reports_a_window_seen_in_its_sample() {
        let _serial = lock(&TAIL_TEST_LOCK);
        end_tail();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let changes = snap.detect_bounded_sampled(
            observation_bounds_from(Some("2000"), Some("1000")),
            || {
                (
                    vec![win(1, 7, "App", "Main"), win(2, 7, "App", "Save")],
                    Some(7),
                )
            },
        );
        assert_eq!(changes.new_windows.len(), 1);
        assert!(lock(&TAIL).is_none());
    }

    /// A window that opens after the result returned is reported on the next
    /// action's result, then not again.
    #[test]
    fn a_late_window_is_reported_on_the_next_result() {
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
        lock(&LATE).take();
        let opened = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed_opened = opened.clone();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let first = snap.detect_bounded_with(
            observation_bounds_from(Some("2000"), Some("10")),
            move || {
                if observed_opened.load(Ordering::SeqCst) {
                    (
                        vec![win(1, 7, "App", "Main"), win(2, 7, "App", "Save")],
                        Some(7),
                    )
                } else {
                    (vec![win(1, 7, "App", "Main")], Some(7))
                }
            },
        );
        assert!(!first.needs_restore());
        opened.store(true, Ordering::SeqCst);
        let wait_until = Instant::now() + Duration::from_secs(2);
        while lock(&LATE).is_none() && Instant::now() < wait_until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut next =
            WindowChangeDetector::capture_from(HashSet::from([1, 2]), Some(7), false, None);
        focus_arbiter::end_detached();
        next.earlier = take_late();
        let second = next.detect_bounded_with(observation_bounds_from(Some("0"), None), || {
            panic!("a zero timeout must not observe the host")
        });
        assert_eq!(
            second.result_suffix(),
            "\n\n🪟 After the previous action returned, it opened new window(s): App (\"Save\")."
        );
        assert!(take_late().is_none(), "reported once");
    }

    /// The next action ends the previous tail before it acts, so a lingering
    /// wildcard lease cannot revert an activation the driver asked for.
    #[test]
    fn end_detached_stops_the_detached_observation() {
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
        lock(&LATE).take();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let observations = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = observations.clone();
        let _ = snap.detect_bounded_with(
            observation_bounds_from(Some("3000"), Some("10")),
            move || {
                counter.fetch_add(1, Ordering::SeqCst);
                (vec![win(1, 7, "App", "Main")], Some(7))
            },
        );
        focus_arbiter::end_detached();
        std::thread::sleep(Duration::from_millis(40));
        let after_end = observations.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(observations.load(Ordering::SeqCst), after_end);
        assert!(lock(&LATE).is_none());
    }

    #[test]
    fn a_change_read_after_the_deadline_still_releases_the_lease() {
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
        lock(&LATE).take();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let started = Instant::now();
        let deadline = started + Duration::from_millis(400);
        let _ = snap.detect_bounded_with(
            observation_bounds_from(Some("400"), Some("10")),
            move || {
                if std::thread::current().name() == Some("cua-window-watch") {
                    // The detached read straddles the deadline and sees a
                    // window that is not the action's.
                    let late = deadline + Duration::from_millis(60);
                    std::thread::sleep(late.saturating_duration_since(Instant::now()));
                    return (
                        vec![win(1, 7, "App", "Main"), win(2, 7, "App", "Late")],
                        Some(7),
                    );
                }
                (vec![win(1, 7, "App", "Main")], Some(7))
            },
        );
        assert!(
            focus_arbiter::has_detached(),
            "the tail holds the lease until its deadline"
        );
        std::thread::sleep(Duration::from_millis(400 + 60 + 200).saturating_sub(started.elapsed()));
        assert!(
            !focus_arbiter::has_detached(),
            "a read that returns after the deadline still releases the lease"
        );
        assert!(lock(&TAIL).is_none());
        assert!(
            lock(&LATE).is_none(),
            "a change read after the deadline is not the action's"
        );
    }

    #[test]
    fn settle_config_selects_native_and_web_like_poll_intervals() {
        let native = WindowChangeDetector::settle_config_for(false);
        let web = WindowChangeDetector::settle_config_for(true);
        assert_eq!(native.poll_interval, crate::ax::settle::SETTLE_POLL_NATIVE);
        assert_eq!(web.poll_interval, crate::ax::settle::SETTLE_POLL_WEB_LIKE);
        assert_eq!(native.quiet_window, crate::ax::settle::SETTLE_QUIET_WINDOW);
        assert_eq!(web.hard_limit, crate::ax::settle::SETTLE_HARD_LIMIT);
        assert_eq!(
            WindowChangeDetector::settle_target_ax(0, false),
            crate::ax::settle::SettleOutcome::Abandoned
        );
    }
}
