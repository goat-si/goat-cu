// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared monotonic host-cursor bridge used by all platform overlay renderers
//! and the daemon host-cursor IPC boundary.
//!
//! When an embedding host drives the visible cursor directly, it streams
//! [`HostCursorFrame`] updates over the authenticated local daemon socket.
//! Every platform (macOS, Windows, Linux) routes those frames through the same
//! [`MonotonicCursorGate`] and [`HostCursorBridge`]:
//!
//! - `(epoch, generation)` ordering is strictly monotonic per cursor key.
//!   Duplicate or out-of-order frames are dropped (`FrameOutcome::Stale`)
//!   before touching the renderer.
//! - Delivery is atomic with respect to the gate: if the renderer sink drops
//!   any command for a frame, the gate does NOT advance, so retrying the same
//!   frame succeeds cleanly.
//! - Frames translate to zero-interpolation [`CursorBridgeCommand::SnapTo`]
//!   commands; the host owns the motion curve.
//! - Non-finite coordinates (`NaN`/`Inf`) and blank keys are rejected before
//!   reaching the gate or sink.
//! - Concurrent active cursor keys are capped at [`MAX_HOST_CURSORS`] (64),
//!   and keys without a fresh accepted frame for [`HOST_CURSOR_TTL`] (30 s)
//!   are evicted so a hung or crashed host cannot leave a frozen cursor on
//!   screen.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Maximum number of concurrent host-driven cursor keys accepted by a bridge.
pub const MAX_HOST_CURSORS: usize = 64;

/// Heartbeat expiry for a host-driven cursor key without a newly accepted frame.
pub const HOST_CURSOR_TTL: Duration = Duration::from_secs(30);

/// Stable error code returned when a new host cursor key exceeds [`MAX_HOST_CURSORS`].
pub const CURSOR_LIMIT_REACHED_CODE: &str = "cursor_limit_reached";

/// Stable error code returned when a host cursor frame carries invalid coordinates or key.
pub const INVALID_CURSOR_FRAME_CODE: &str = "invalid_cursor_frame";

/// A single authoritative cursor pose published by an embedding host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostCursorFrame {
    /// Monotonically increasing host session epoch. Bumping `epoch` resets
    /// `generation` ordering for `key` (e.g. after a host reconnect).
    pub epoch: u64,
    /// Strictly increasing frame counter within `epoch`.
    pub generation: u64,
    /// Cursor session key (e.g. `"default"` or a per-session identifier).
    pub key: String,
    /// Authoritative logical X coordinate (zero local interpolation).
    pub x: f64,
    /// Authoritative logical Y coordinate (zero local interpolation).
    pub y: f64,
    /// Whether the overlay cursor is visible.
    pub visible: bool,
    /// Whether the pointer button is visually pressed.
    pub pressed: bool,
}

impl HostCursorFrame {
    /// Validate that the frame carries a non-empty key and finite coordinates.
    pub fn validate(&self) -> Result<(), CursorBridgeError> {
        if self.key.trim().is_empty() {
            return Err(CursorBridgeError::InvalidKey);
        }
        if !self.x.is_finite() || !self.y.is_finite() {
            return Err(CursorBridgeError::InvalidCoordinates);
        }
        Ok(())
    }
}

/// Platform-neutral overlay command emitted by [`HostCursorBridge`].
///
/// Platform overlay sinks map this 1:1 onto their renderer's command channel
/// without introducing any local glide or spring interpolation.
#[derive(Debug, Clone, PartialEq)]
pub enum CursorBridgeCommand {
    SetEnabled(bool),
    SnapTo { x: f64, y: f64 },
    SetPressed(bool),
}

/// Outcome of applying one [`HostCursorFrame`] through [`HostCursorBridge`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameOutcome {
    /// Strictly newer `(epoch, generation)` was accepted and delivered to the sink.
    Applied,
    /// Older or duplicate `(epoch, generation)` was dropped without touching the sink.
    Stale,
    /// Sink rejected one or more commands; the gate did not advance so retrying
    /// the same frame remains valid.
    NotDelivered,
}

/// Rejection reasons enforced before or during frame admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorBridgeError {
    InvalidKey,
    InvalidCoordinates,
    CursorLimitReached { limit: usize },
}

impl CursorBridgeError {
    /// Machine-readable error code for daemon IPC responses.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidKey | Self::InvalidCoordinates => INVALID_CURSOR_FRAME_CODE,
            Self::CursorLimitReached { .. } => CURSOR_LIMIT_REACHED_CODE,
        }
    }
}

impl fmt::Display for CursorBridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKey => write!(f, "{INVALID_CURSOR_FRAME_CODE}: key must not be empty"),
            Self::InvalidCoordinates => {
                write!(f, "{INVALID_CURSOR_FRAME_CODE}: x and y must be finite")
            }
            Self::CursorLimitReached { limit } => write!(
                f,
                "{CURSOR_LIMIT_REACHED_CODE}: active host cursor limit ({limit}) reached"
            ),
        }
    }
}

impl std::error::Error for CursorBridgeError {}

#[derive(Debug, Clone, Copy)]
struct GateEntry {
    version: (u64, u64),
    last_seen: Instant,
}

/// Per-key monotonic `(epoch, generation)` gate with bounded capacity and
/// heartbeat TTL tracking.
#[derive(Debug)]
pub struct MonotonicCursorGate {
    entries: HashMap<String, GateEntry>,
    max_keys: usize,
    ttl: Duration,
}

impl Default for MonotonicCursorGate {
    fn default() -> Self {
        Self::new()
    }
}

impl MonotonicCursorGate {
    /// Create a gate enforcing [`MAX_HOST_CURSORS`] and [`HOST_CURSOR_TTL`].
    pub fn new() -> Self {
        Self::with_limits(MAX_HOST_CURSORS, HOST_CURSOR_TTL)
    }

    /// Create a gate with custom key capacity and heartbeat TTL (primarily for tests).
    pub fn with_limits(max_keys: usize, ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            max_keys,
            ttl,
        }
    }

    /// Configured maximum number of concurrent cursor keys.
    pub fn max_keys(&self) -> usize {
        self.max_keys
    }

    /// Configured heartbeat TTL.
    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Check whether `(epoch, generation)` is admissible for `key` without
    /// mutating gate state.
    pub fn check_admissible(
        &self,
        key: &str,
        epoch: u64,
        generation: u64,
    ) -> Result<bool, CursorBridgeError> {
        let candidate = (epoch, generation);
        if let Some(entry) = self.entries.get(key) {
            return Ok(candidate > entry.version);
        }
        if self.entries.len() >= self.max_keys {
            return Err(CursorBridgeError::CursorLimitReached {
                limit: self.max_keys,
            });
        }
        Ok(true)
    }

    /// Pure admissibility predicate without mutating state. Returns `false` if
    /// stale or if admitting a brand-new key would exceed `max_keys`.
    pub fn would_accept(&self, key: &str, epoch: u64, generation: u64) -> bool {
        matches!(self.check_admissible(key, epoch, generation), Ok(true))
    }

    /// Commit `(epoch, generation)` for `key` at timestamp `now` after sink
    /// delivery succeeded.
    pub fn commit_at(&mut self, key: String, epoch: u64, generation: u64, now: Instant) {
        self.entries.insert(
            key,
            GateEntry {
                version: (epoch, generation),
                last_seen: now,
            },
        );
    }

    /// Commit `(epoch, generation)` at [`Instant::now`].
    pub fn commit(&mut self, key: String, epoch: u64, generation: u64) {
        self.commit_at(key, epoch, generation, Instant::now());
    }

    /// Check and immediately commit `(epoch, generation)` for `key`.
    /// Returns `true` if strictly newer and within capacity, `false` otherwise.
    pub fn accept(&mut self, key: &str, epoch: u64, generation: u64) -> bool {
        self.accept_at(key, epoch, generation, Instant::now())
    }

    /// Timestamped variant of [`Self::accept`].
    pub fn accept_at(&mut self, key: &str, epoch: u64, generation: u64, now: Instant) -> bool {
        if !self.would_accept(key, epoch, generation) {
            return false;
        }
        self.commit_at(key.to_owned(), epoch, generation, now);
        true
    }

    /// Remove `key` from the gate. Returns `true` if `key` was present.
    pub fn forget(&mut self, key: &str) -> bool {
        self.entries.remove(key).is_some()
    }

    /// Evict every key whose heartbeat age at `now` is at least `ttl`.
    pub fn evict_expired(&mut self, now: Instant) -> Vec<String> {
        let mut evicted = Vec::new();
        self.entries.retain(|key, entry| {
            let expired = now.saturating_duration_since(entry.last_seen) >= self.ttl;
            if expired {
                evicted.push(key.clone());
            }
            !expired
        });
        evicted.sort();
        evicted
    }

    /// Whether `key` is currently tracked and not expired at `now`.
    pub fn is_tracked_at(&self, key: &str, now: Instant) -> bool {
        self.entries
            .get(key)
            .is_some_and(|entry| now.saturating_duration_since(entry.last_seen) < self.ttl)
    }

    /// Whether `key` is currently tracked and fresh at [`Instant::now`].
    pub fn is_tracked(&self, key: &str) -> bool {
        self.is_tracked_at(key, Instant::now())
    }

    /// Number of currently stored entries (before any unrun expiry sweep).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no cursor keys are currently tracked.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Sorted list of currently tracked keys.
    pub fn keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.entries.keys().cloned().collect();
        keys.sort();
        keys
    }
}

/// Sink abstraction implemented by each platform overlay renderer and by test
/// mocks.
pub trait CursorCommandSink: Send + Sync {
    /// Deliver one overlay command for `key`. Returns `true` if queued to the
    /// renderer and `false` if dropped or unavailable.
    fn send(&self, key: &str, cmd: CursorBridgeCommand) -> bool;

    /// Remove/park the cursor for `key` on explicit forget, peer disconnect, or
    /// heartbeat TTL expiry.
    fn remove(&self, key: &str) {
        let _ = self.send(key, CursorBridgeCommand::SetPressed(false));
        let _ = self.send(key, CursorBridgeCommand::SetEnabled(false));
    }
}

impl<S: CursorCommandSink + ?Sized> CursorCommandSink for std::sync::Arc<S> {
    fn send(&self, key: &str, cmd: CursorBridgeCommand) -> bool {
        (**self).send(key, cmd)
    }

    fn remove(&self, key: &str) {
        (**self).remove(key)
    }
}

/// Bridges incoming [`HostCursorFrame`] updates to a [`CursorCommandSink`]
/// behind a [`MonotonicCursorGate`].
pub struct HostCursorBridge<S: CursorCommandSink> {
    gate: Mutex<MonotonicCursorGate>,
    sink: S,
    applied: AtomicU64,
    dropped: AtomicU64,
}

impl<S: CursorCommandSink> HostCursorBridge<S> {
    /// Construct a bridge using the standard [`MAX_HOST_CURSORS`] and
    /// [`HOST_CURSOR_TTL`] limits.
    pub fn new(sink: S) -> Self {
        Self::with_limits(sink, MAX_HOST_CURSORS, HOST_CURSOR_TTL)
    }

    /// Construct a bridge with custom capacity and heartbeat TTL.
    pub fn with_limits(sink: S, max_keys: usize, ttl: Duration) -> Self {
        Self {
            gate: Mutex::new(MonotonicCursorGate::with_limits(max_keys, ttl)),
            sink,
            applied: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    /// Total frames delivered to the sink and committed to the gate.
    pub fn applied(&self) -> u64 {
        self.applied.load(Ordering::Relaxed)
    }

    /// Total stale or duplicate frames dropped by the monotonic gate.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Access the underlying sink.
    pub fn sink(&self) -> &S {
        &self.sink
    }

    /// Validate and apply a [`HostCursorFrame`] at [`Instant::now`], returning
    /// structured validation or capacity errors.
    pub fn apply_checked(&self, frame: HostCursorFrame) -> Result<FrameOutcome, CursorBridgeError> {
        self.apply_checked_at(frame, Instant::now())
    }

    /// Timestamped variant of [`Self::apply_checked`] for deterministic testing.
    pub fn apply_checked_at(
        &self,
        frame: HostCursorFrame,
        now: Instant,
    ) -> Result<FrameOutcome, CursorBridgeError> {
        frame.validate()?;

        // Evict expired keys first so dead hosts never block active hosts
        // against the 64-key ceiling.
        let _ = self.evict_expired_at(now);

        let mut gate = self.gate.lock().unwrap();
        if !gate.check_admissible(&frame.key, frame.epoch, frame.generation)? {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return Ok(FrameOutcome::Stale);
        }

        // Order matters: reveal/hide first, snap directly to authoritative pose
        // (zero local interpolation), then update press state. Only commit the
        // version if all three commands reach the sink so retries remain valid.
        let delivered = self
            .sink
            .send(&frame.key, CursorBridgeCommand::SetEnabled(frame.visible))
            && self.sink.send(
                &frame.key,
                CursorBridgeCommand::SnapTo {
                    x: frame.x,
                    y: frame.y,
                },
            )
            && self
                .sink
                .send(&frame.key, CursorBridgeCommand::SetPressed(frame.pressed));

        if delivered {
            gate.commit_at(frame.key, frame.epoch, frame.generation, now);
            self.applied.fetch_add(1, Ordering::Relaxed);
            Ok(FrameOutcome::Applied)
        } else {
            Ok(FrameOutcome::NotDelivered)
        }
    }

    /// Apply a frame, collapsing validation/capacity errors to
    /// [`FrameOutcome::NotDelivered`]. Prefer [`Self::apply_checked`] at IPC
    /// boundaries so callers receive exact error codes.
    pub fn apply(&self, frame: HostCursorFrame) -> FrameOutcome {
        self.apply_checked(frame)
            .unwrap_or(FrameOutcome::NotDelivered)
    }

    /// Forget a host-driven cursor key and tear down its overlay cursor if it
    /// was active. Returns `true` if the key was tracked.
    pub fn forget(&self, key: &str) -> bool {
        let removed = self.gate.lock().unwrap().forget(key);
        if removed {
            self.sink.remove(key);
        }
        removed
    }

    /// Evict all keys whose heartbeat TTL has elapsed at [`Instant::now`] and
    /// tear down their overlay cursors.
    pub fn evict_expired(&self) -> Vec<String> {
        self.evict_expired_at(Instant::now())
    }

    /// Timestamped variant of [`Self::evict_expired`].
    pub fn evict_expired_at(&self, now: Instant) -> Vec<String> {
        let evicted = self.gate.lock().unwrap().evict_expired(now);
        for key in &evicted {
            self.sink.remove(key);
        }
        evicted
    }

    /// Whether `key` is currently driven by a live, non-expired host frame.
    /// Platform overlays check this to suppress local `MoveTo` glides.
    pub fn is_host_driven(&self, key: &str) -> bool {
        self.gate.lock().unwrap().is_tracked(key)
    }

    /// Timestamped variant of [`Self::is_host_driven`].
    pub fn is_host_driven_at(&self, key: &str, now: Instant) -> bool {
        self.gate.lock().unwrap().is_tracked_at(key, now)
    }

    /// Count of currently tracked host cursor keys.
    pub fn active_count(&self) -> usize {
        self.gate.lock().unwrap().len()
    }

    /// Sorted list of currently tracked host cursor keys.
    pub fn active_keys(&self) -> Vec<String> {
        self.gate.lock().unwrap().keys()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[derive(Default)]
    struct MockSink {
        commands: Mutex<Vec<(String, CursorBridgeCommand)>>,
        removed: Mutex<Vec<String>>,
        accept_all: AtomicBool,
        drop_after: Mutex<Option<usize>>,
    }

    impl MockSink {
        fn accepting() -> Arc<Self> {
            Arc::new(Self {
                commands: Mutex::new(Vec::new()),
                removed: Mutex::new(Vec::new()),
                accept_all: AtomicBool::new(true),
                drop_after: Mutex::new(None),
            })
        }

        fn drop_after_n(n: usize) -> Arc<Self> {
            Arc::new(Self {
                commands: Mutex::new(Vec::new()),
                removed: Mutex::new(Vec::new()),
                accept_all: AtomicBool::new(true),
                drop_after: Mutex::new(Some(n)),
            })
        }

        fn commands(&self) -> Vec<(String, CursorBridgeCommand)> {
            self.commands.lock().unwrap().clone()
        }

        fn removed(&self) -> Vec<String> {
            self.removed.lock().unwrap().clone()
        }

        fn clear(&self) {
            self.commands.lock().unwrap().clear();
            self.removed.lock().unwrap().clear();
        }
    }

    impl CursorCommandSink for MockSink {
        fn send(&self, key: &str, cmd: CursorBridgeCommand) -> bool {
            if !self.accept_all.load(Ordering::SeqCst) {
                return false;
            }
            let mut drop_after = self.drop_after.lock().unwrap();
            if let Some(remaining) = drop_after.as_mut() {
                if *remaining == 0 {
                    return false;
                }
                *remaining -= 1;
            }
            self.commands.lock().unwrap().push((key.to_owned(), cmd));
            true
        }

        fn remove(&self, key: &str) {
            self.removed.lock().unwrap().push(key.to_owned());
        }
    }

    fn frame(epoch: u64, generation: u64, key: &str, x: f64, y: f64) -> HostCursorFrame {
        HostCursorFrame {
            epoch,
            generation,
            key: key.to_owned(),
            x,
            y,
            visible: true,
            pressed: false,
        }
    }

    #[test]
    fn monotonic_gate_orders_by_epoch_then_generation_per_key() {
        let mut gate = MonotonicCursorGate::new();
        assert!(gate.accept("a", 1, 1));
        assert!(!gate.accept("a", 1, 1)); // duplicate
        assert!(!gate.accept("a", 1, 0)); // older generation
        assert!(!gate.accept("a", 0, 999)); // older epoch
        assert!(gate.accept("a", 1, 2)); // newer generation
        assert!(gate.accept("a", 2, 0)); // higher epoch resets generation
        assert!(gate.accept("b", 0, 0)); // independent key
        assert!(gate.is_tracked("a"));
        assert!(gate.is_tracked("b"));
    }

    #[test]
    fn bridge_emits_zero_interpolation_snap_to_and_drops_stale() {
        let sink = MockSink::accepting();
        let bridge = HostCursorBridge::new(Arc::clone(&sink));

        assert_eq!(
            bridge.apply_checked(frame(1, 5, "s1", 100.5, 220.25)),
            Ok(FrameOutcome::Applied)
        );
        assert!(bridge.is_host_driven("s1"));
        assert_eq!(
            sink.commands(),
            vec![
                ("s1".into(), CursorBridgeCommand::SetEnabled(true)),
                (
                    "s1".into(),
                    CursorBridgeCommand::SnapTo {
                        x: 100.5,
                        y: 220.25
                    }
                ),
                ("s1".into(), CursorBridgeCommand::SetPressed(false)),
            ]
        );

        sink.clear();
        assert_eq!(
            bridge.apply_checked(frame(1, 5, "s1", 999.0, 999.0)),
            Ok(FrameOutcome::Stale)
        );
        assert_eq!(
            bridge.apply_checked(frame(1, 4, "s1", 999.0, 999.0)),
            Ok(FrameOutcome::Stale)
        );
        assert!(sink.commands().is_empty());
    }

    #[test]
    fn partial_sink_drop_does_not_advance_gate_so_retry_succeeds() {
        let sink = MockSink::drop_after_n(1);
        let bridge = HostCursorBridge::new(Arc::clone(&sink));

        let f = frame(1, 1, "s1", 50.0, 60.0);
        assert_eq!(bridge.apply_checked(f.clone()), Ok(FrameOutcome::NotDelivered));
        assert!(!bridge.is_host_driven("s1"));

        *sink.drop_after.lock().unwrap() = None;
        sink.clear();
        assert_eq!(bridge.apply_checked(f), Ok(FrameOutcome::Applied));
        assert!(bridge.is_host_driven("s1"));
        assert_eq!(sink.commands().len(), 3);
    }

    #[test]
    fn rejects_non_finite_coordinates_and_empty_keys() {
        let sink = MockSink::accepting();
        let bridge = HostCursorBridge::new(Arc::clone(&sink));

        for bad in [
            frame(1, 1, "k", f64::NAN, 10.0),
            frame(1, 1, "k", 10.0, f64::INFINITY),
            frame(1, 1, "k", f64::NEG_INFINITY, 10.0),
        ] {
            let err = bridge.apply_checked(bad).unwrap_err();
            assert_eq!(err, CursorBridgeError::InvalidCoordinates);
            assert_eq!(err.code(), INVALID_CURSOR_FRAME_CODE);
        }

        let err = bridge
            .apply_checked(frame(1, 1, "   ", 10.0, 20.0))
            .unwrap_err();
        assert_eq!(err, CursorBridgeError::InvalidKey);
        assert_eq!(err.code(), INVALID_CURSOR_FRAME_CODE);
        assert!(sink.commands().is_empty());
        assert_eq!(bridge.active_count(), 0);
    }

    #[test]
    fn enforces_max_64_cursor_keys_and_allows_updates_and_reuse_after_forget() {
        let sink = MockSink::accepting();
        let bridge = HostCursorBridge::new(Arc::clone(&sink));

        for i in 0..MAX_HOST_CURSORS {
            let key = format!("cursor-{i}");
            assert_eq!(
                bridge.apply_checked(frame(1, 1, &key, i as f64, 0.0)),
                Ok(FrameOutcome::Applied)
            );
        }
        assert_eq!(bridge.active_count(), MAX_HOST_CURSORS);

        // Updating an existing key still succeeds at the cap.
        assert_eq!(
            bridge.apply_checked(frame(1, 2, "cursor-0", 10.0, 20.0)),
            Ok(FrameOutcome::Applied)
        );

        // 65th distinct key fails closed with cursor_limit_reached.
        let err = bridge
            .apply_checked(frame(1, 1, "cursor-overflow", 0.0, 0.0))
            .unwrap_err();
        assert_eq!(
            err,
            CursorBridgeError::CursorLimitReached {
                limit: MAX_HOST_CURSORS
            }
        );
        assert_eq!(err.code(), CURSOR_LIMIT_REACHED_CODE);

        // Forgetting a key invokes sink.remove and frees a slot.
        assert!(bridge.forget("cursor-0"));
        assert!(!bridge.forget("cursor-0"));
        assert_eq!(sink.removed(), vec!["cursor-0".to_owned()]);
        assert_eq!(
            bridge.apply_checked(frame(1, 1, "cursor-overflow", 5.0, 5.0)),
            Ok(FrameOutcome::Applied)
        );
    }

    #[test]
    fn evicts_expired_keys_after_30s_ttl_and_frees_capacity() {
        let sink = MockSink::accepting();
        let bridge = HostCursorBridge::with_limits(Arc::clone(&sink), 2, HOST_CURSOR_TTL);
        let t0 = Instant::now();

        assert_eq!(
            bridge.apply_checked_at(frame(1, 1, "a", 1.0, 2.0), t0),
            Ok(FrameOutcome::Applied)
        );
        assert_eq!(
            bridge.apply_checked_at(frame(1, 1, "b", 3.0, 4.0), t0 + Duration::from_secs(10)),
            Ok(FrameOutcome::Applied)
        );
        assert!(bridge.is_host_driven_at("a", t0 + Duration::from_secs(29)));
        assert!(!bridge.is_host_driven_at("a", t0 + Duration::from_secs(30)));

        // At t0 + 30s, key "a" expires (age 30s) while "b" is still live (age 20s).
        // Admitting "c" succeeds because "a" is evicted first.
        assert_eq!(
            bridge.apply_checked_at(frame(1, 1, "c", 5.0, 6.0), t0 + Duration::from_secs(30)),
            Ok(FrameOutcome::Applied)
        );
        assert_eq!(sink.removed(), vec!["a".to_owned()]);
        assert_eq!(bridge.active_keys(), vec!["b".to_owned(), "c".to_owned()]);
    }
}
