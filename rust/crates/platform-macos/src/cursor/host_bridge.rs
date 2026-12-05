// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Host-driven cursor bridge adapter for the macOS overlay.
//!
//! All monotonic `(epoch, generation)` gating, partial-drop retry idempotency,
//! coordinate validation, 64-key bounding, and 30 s heartbeat TTL expiry live
//! in [`cua_driver_core::cursor_bridge`]. This module binds that shared bridge
//! to the macOS [`cursor_overlay::OverlayCommand`] sink while preserving the
//! macOS `OverlayCommand`-typed [`CursorCommandSink`] trait for existing tests
//! and benchmarks.

use std::sync::OnceLock;
use std::time::Duration;

use cursor_overlay::OverlayCommand;

pub use cua_driver_core::cursor_bridge::{
    CursorBridgeCommand, CursorBridgeError, FrameOutcome, HostCursorFrame, MonotonicCursorGate,
    CURSOR_LIMIT_REACHED_CODE, HOST_CURSOR_TTL, INVALID_CURSOR_FRAME_CODE, MAX_HOST_CURSORS,
};

/// Convert a shared [`CursorBridgeCommand`] into a macOS [`OverlayCommand`]
/// with zero local interpolation.
pub fn to_overlay_command(cmd: CursorBridgeCommand) -> OverlayCommand {
    match cmd {
        CursorBridgeCommand::SetEnabled(enabled) => OverlayCommand::SetEnabled(enabled),
        CursorBridgeCommand::SnapTo { x, y } => OverlayCommand::SnapTo {
            x,
            y,
            heading_radians: None,
        },
        CursorBridgeCommand::SetPressed(pressed) => OverlayCommand::SetPressed(pressed),
    }
}

/// Sink abstraction allowing tests and benchmarks to substitute a mock
/// [`OverlayCommand`] sink without spawning the AppKit overlay window.
pub trait CursorCommandSink: Send + Sync {
    /// Deliver `cmd` for `key`. Returns `true` if queued to the overlay,
    /// `false` if dropped or unavailable.
    fn send(&self, key: &str, cmd: OverlayCommand) -> bool;

    /// Tear down the overlay cursor for `key` on forget or TTL expiry.
    fn remove(&self, key: &str) {
        let _ = self.send(key, OverlayCommand::SetPressed(false));
        let _ = self.send(key, OverlayCommand::SetEnabled(false));
    }
}

/// Production sink writing directly to the macOS overlay command channel.
pub struct OverlaySink;

impl CursorCommandSink for OverlaySink {
    fn send(&self, key: &str, cmd: OverlayCommand) -> bool {
        super::overlay::send_required(key.to_owned(), cmd)
    }

    fn remove(&self, key: &str) {
        super::overlay::send_command(key.to_owned(), OverlayCommand::SetPressed(false));
        super::overlay::remove_cursor(key.to_owned());
    }
}

struct OverlaySinkAdapter<S>(S);

impl<S: CursorCommandSink> cua_driver_core::cursor_bridge::CursorCommandSink
    for OverlaySinkAdapter<S>
{
    fn send(&self, key: &str, cmd: CursorBridgeCommand) -> bool {
        self.0.send(key, to_overlay_command(cmd))
    }

    fn remove(&self, key: &str) {
        self.0.remove(key);
    }
}

/// macOS wrapper around [`cua_driver_core::cursor_bridge::HostCursorBridge`]
/// backed by an [`OverlayCommand`] sink.
pub struct HostCursorBridge<S: CursorCommandSink> {
    inner: cua_driver_core::cursor_bridge::HostCursorBridge<OverlaySinkAdapter<S>>,
}

impl<S: CursorCommandSink> HostCursorBridge<S> {
    pub fn new(sink: S) -> Self {
        Self {
            inner: cua_driver_core::cursor_bridge::HostCursorBridge::new(OverlaySinkAdapter(sink)),
        }
    }

    pub fn with_limits(sink: S, max_keys: usize, ttl: Duration) -> Self {
        Self {
            inner: cua_driver_core::cursor_bridge::HostCursorBridge::with_limits(
                OverlaySinkAdapter(sink),
                max_keys,
                ttl,
            ),
        }
    }

    /// Validate and apply `frame`, returning structured validation or capacity errors.
    pub fn apply_checked(&self, frame: HostCursorFrame) -> Result<FrameOutcome, CursorBridgeError> {
        self.inner.apply_checked(frame)
    }

    /// Apply `frame`, collapsing validation/capacity errors to [`FrameOutcome::NotDelivered`].
    pub fn apply(&self, frame: HostCursorFrame) -> FrameOutcome {
        self.inner.apply(frame)
    }

    /// Forget a host-driven cursor key and tear down its overlay cursor.
    pub fn forget(&self, key: &str) -> bool {
        self.inner.forget(key)
    }

    /// Evict expired host cursor keys whose heartbeat TTL has elapsed.
    pub fn evict_expired(&self) -> Vec<String> {
        self.inner.evict_expired()
    }

    /// Whether `key` is currently driven by a live host frame.
    pub fn is_host_driven(&self, key: &str) -> bool {
        self.inner.is_host_driven(key)
    }

    /// Count of currently tracked host cursor keys.
    pub fn active_count(&self) -> usize {
        self.inner.active_count()
    }

    /// Total frames delivered to the sink and committed to the gate.
    pub fn applied(&self) -> u64 {
        self.inner.applied()
    }

    /// Total stale or duplicate frames dropped by the monotonic gate.
    pub fn dropped(&self) -> u64 {
        self.inner.dropped()
    }
}

/// Process-global bridge feeding the macOS cursor overlay.
pub fn global() -> &'static HostCursorBridge<OverlaySink> {
    static BRIDGE: OnceLock<HostCursorBridge<OverlaySink>> = OnceLock::new();
    BRIDGE.get_or_init(|| HostCursorBridge::new(OverlaySink))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct MockSink {
        commands: Mutex<Vec<(String, OverlayCommand)>>,
        removed: Mutex<Vec<String>>,
        fail_after: Mutex<Option<usize>>,
    }

    impl MockSink {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn fail_after(n: usize) -> Arc<Self> {
            Arc::new(Self {
                commands: Mutex::new(Vec::new()),
                removed: Mutex::new(Vec::new()),
                fail_after: Mutex::new(Some(n)),
            })
        }

        fn commands(&self) -> Vec<(String, OverlayCommand)> {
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

    impl CursorCommandSink for Arc<MockSink> {
        fn send(&self, key: &str, cmd: OverlayCommand) -> bool {
            let mut limit = self.fail_after.lock().unwrap();
            if let Some(remaining) = limit.as_mut() {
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
    fn monotonic_gate_orders_by_epoch_then_generation() {
        let mut gate = MonotonicCursorGate::new();
        assert!(gate.accept("a", 1, 1));
        assert!(!gate.accept("a", 1, 1));
        assert!(!gate.accept("a", 1, 0));
        assert!(!gate.accept("a", 0, 999));
        assert!(gate.accept("a", 1, 2));
        assert!(gate.accept("a", 2, 0));
        assert!(gate.accept("b", 0, 0));
    }

    #[test]
    fn bridge_forwards_strictly_newer_frames_as_snap_to_without_interpolation() {
        let sink = MockSink::new();
        let bridge = HostCursorBridge::new(Arc::clone(&sink));

        assert_eq!(bridge.apply(frame(1, 10, "s1", 120.5, 340.0)), FrameOutcome::Applied);
        assert!(bridge.is_host_driven("s1"));
        let cmds = sink.commands();
        assert_eq!(cmds.len(), 3);
        assert_eq!(cmds[0].0, "s1");
        assert!(matches!(cmds[0].1, OverlayCommand::SetEnabled(true)));
        assert!(matches!(
            cmds[1].1,
            OverlayCommand::SnapTo {
                x,
                y,
                heading_radians: None
            } if (x - 120.5).abs() < 1e-9 && (y - 340.0).abs() < 1e-9
        ));
        assert!(matches!(cmds[2].1, OverlayCommand::SetPressed(false)));

        sink.clear();
        assert_eq!(bridge.apply(frame(1, 10, "s1", 999.0, 999.0)), FrameOutcome::Stale);
        assert_eq!(bridge.apply(frame(1, 9, "s1", 999.0, 999.0)), FrameOutcome::Stale);
        assert!(sink.commands().is_empty());
    }

    #[test]
    fn partial_drop_does_not_commit_gate_so_retry_succeeds() {
        let sink = MockSink::fail_after(1);
        let bridge = HostCursorBridge::new(Arc::clone(&sink));

        let f = frame(1, 5, "s1", 40.0, 80.0);
        assert_eq!(bridge.apply(f.clone()), FrameOutcome::NotDelivered);
        assert!(!bridge.is_host_driven("s1"));

        *sink.fail_after.lock().unwrap() = None;
        sink.clear();
        assert_eq!(bridge.apply(f), FrameOutcome::Applied);
        assert!(bridge.is_host_driven("s1"));
    }

    #[test]
    fn forget_removes_cursor_and_releases_host_driven_ownership() {
        let sink = MockSink::new();
        let bridge = HostCursorBridge::new(Arc::clone(&sink));

        assert_eq!(bridge.apply(frame(1, 1, "a", 10.0, 20.0)), FrameOutcome::Applied);
        assert!(bridge.is_host_driven("a"));
        assert!(bridge.forget("a"));
        assert!(!bridge.is_host_driven("a"));
        assert_eq!(sink.removed(), vec!["a".to_owned()]);
    }
}
