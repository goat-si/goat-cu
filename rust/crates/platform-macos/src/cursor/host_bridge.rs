//! Host-driven agent cursor.
//!
//! When the host draws the agent cursor's motion itself, it sends one frame
//! per change: where the cursor is, whether it shows, whether a button is
//! held. The overlay applies only the newest frame and never animates between
//! frames, so the cursor the person sees never wanders from what the host
//! decided. State flows one way, host to overlay; nothing here reports back
//! or plans motion.
//!
//! Frames carry an `epoch` (bumped when the host restarts its stream) and a
//! `generation` (bumped per frame). [`MonotonicCursorGate`] drops a frame that
//! is not newer than the last applied one for its cursor, so a late or
//! repeated frame cannot move the cursor backwards.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use cursor_overlay::OverlayCommand;

/// One host frame for one cursor.
#[derive(Clone, Debug, PartialEq)]
pub struct HostCursorFrame {
    /// Bumped when the host restarts its frame stream.
    pub epoch: u64,
    /// Bumped for every frame within an epoch.
    pub generation: u64,
    /// The cursor instance the frame drives.
    pub key: String,
    /// Screen position in global points.
    pub x: f64,
    pub y: f64,
    pub visible: bool,
    pub pressed: bool,
}

/// Admits only frames newer than the last admitted one, per cursor.
#[derive(Debug, Default)]
pub struct MonotonicCursorGate {
    last: HashMap<String, (u64, u64)>,
    dropped: u64,
}

impl MonotonicCursorGate {
    /// Whether `frame` is newer than the last admitted frame for its cursor:
    /// a later epoch, or the same epoch and a later generation. A frame that
    /// is not newer is dropped and counted.
    pub fn admit(&mut self, frame: &HostCursorFrame) -> bool {
        let next = (frame.epoch, frame.generation);
        if self.last.get(&frame.key).is_some_and(|last| next <= *last) {
            self.dropped += 1;
            return false;
        }
        self.last.insert(frame.key.clone(), next);
        true
    }

    /// Frames dropped as stale or repeated.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Forget a cursor, so its next frame is admitted whatever its numbers.
    pub fn forget(&mut self, key: &str) {
        self.last.remove(key);
    }
}

/// Where the bridge sends overlay commands. `send` returns whether the
/// command was delivered; a lossy queue may drop it.
pub trait CursorCommandSink {
    fn send(&self, key: &str, cmd: OverlayCommand) -> bool;
}

/// The macOS overlay.
pub struct OverlaySink;

impl CursorCommandSink for OverlaySink {
    fn send(&self, key: &str, cmd: OverlayCommand) -> bool {
        crate::cursor::overlay::send_required(key.to_owned(), cmd)
    }
}

#[derive(Debug, Default)]
struct BridgeState {
    gate: MonotonicCursorGate,
    /// Last delivered visibility and button state per host-driven cursor;
    /// `None` for a field whose command has not been delivered yet.
    applied: HashMap<String, (Option<bool>, Option<bool>)>,
}

/// Applies admitted host frames to the overlay.
pub struct HostCursorBridge<S> {
    state: Mutex<BridgeState>,
    sink: S,
}

impl<S: CursorCommandSink> HostCursorBridge<S> {
    pub fn new(sink: S) -> Self {
        Self {
            state: Mutex::new(BridgeState::default()),
            sink,
        }
    }

    fn state(&self) -> MutexGuard<'_, BridgeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Apply `frame` if it is the newest for its cursor. The cursor snaps to
    /// the frame's position; visibility and the held button are sent when
    /// they differ from what was last delivered, so a dropped command is sent
    /// again with the next frame. Returns whether the frame was admitted.
    pub fn apply(&self, frame: HostCursorFrame) -> bool {
        // One lock across admission and sending keeps frames of one cursor
        // in order even when two threads apply at once.
        let mut state = self.state();
        if !state.gate.admit(&frame) {
            return false;
        }
        let (mut visible, mut pressed) = state
            .applied
            .get(&frame.key)
            .copied()
            .unwrap_or((None, None));
        if visible != Some(frame.visible)
            && self
                .sink
                .send(&frame.key, OverlayCommand::SetEnabled(frame.visible))
        {
            visible = Some(frame.visible);
        }
        if frame.visible {
            self.sink.send(
                &frame.key,
                OverlayCommand::SnapTo {
                    x: frame.x,
                    y: frame.y,
                    heading_radians: None,
                },
            );
        }
        if pressed != Some(frame.pressed)
            && self
                .sink
                .send(&frame.key, OverlayCommand::SetPressed(frame.pressed))
        {
            pressed = Some(frame.pressed);
        }
        state.applied.insert(frame.key.clone(), (visible, pressed));
        true
    }

    /// Whether the host drives this cursor.
    pub fn is_host_driven(&self, key: &str) -> bool {
        self.state().applied.contains_key(key)
    }

    /// Stop host driving for a cursor and forget its frame numbers.
    pub fn release(&self, key: &str) {
        let mut state = self.state();
        state.gate.forget(key);
        state.applied.remove(key);
    }

    /// Frames dropped as stale or repeated.
    pub fn dropped(&self) -> u64 {
        self.state().gate.dropped()
    }
}

/// The process's bridge to the macOS overlay.
pub fn global() -> &'static HostCursorBridge<OverlaySink> {
    static BRIDGE: OnceLock<HostCursorBridge<OverlaySink>> = OnceLock::new();
    BRIDGE.get_or_init(|| HostCursorBridge::new(OverlaySink))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Recorded {
        sent: Mutex<Vec<(String, OverlayCommand)>>,
        /// Commands to drop before delivering again.
        drop_next: Mutex<usize>,
    }

    impl CursorCommandSink for Recorded {
        fn send(&self, key: &str, cmd: OverlayCommand) -> bool {
            let mut drop_next = self.drop_next.lock().unwrap();
            if *drop_next > 0 {
                *drop_next -= 1;
                return false;
            }
            self.sent.lock().unwrap().push((key.to_owned(), cmd));
            true
        }
    }

    fn frame(epoch: u64, generation: u64, visible: bool, pressed: bool) -> HostCursorFrame {
        HostCursorFrame {
            epoch,
            generation,
            key: "a".into(),
            x: 1.0,
            y: 2.0,
            visible,
            pressed,
        }
    }

    fn take(bridge: &HostCursorBridge<Recorded>) -> Vec<OverlayCommand> {
        std::mem::take(&mut *bridge.sink.sent.lock().unwrap())
            .into_iter()
            .map(|(_, cmd)| cmd)
            .collect()
    }

    #[test]
    fn the_gate_admits_only_newer_frames_per_cursor() {
        let mut gate = MonotonicCursorGate::default();
        assert!(gate.admit(&frame(1, 1, true, false)));
        assert!(gate.admit(&frame(1, 2, true, false)));
        assert!(!gate.admit(&frame(1, 1, true, false)), "stale");
        assert!(!gate.admit(&frame(1, 2, true, false)), "repeated");
        assert_eq!(gate.dropped(), 2);
        // A restarted stream starts its generations again.
        assert!(gate.admit(&frame(2, 0, true, false)));
        // Another cursor has its own numbers.
        let other = HostCursorFrame {
            key: "b".into(),
            ..frame(1, 1, true, false)
        };
        assert!(gate.admit(&other));
        gate.forget("a");
        assert!(gate.admit(&frame(1, 1, true, false)));
    }

    #[test]
    fn frames_snap_and_change_only_what_changed() {
        let bridge = HostCursorBridge::new(Recorded::default());
        assert!(bridge.apply(frame(1, 1, true, false)));
        assert!(bridge.is_host_driven("a"));
        let first = take(&bridge);
        assert!(matches!(
            first.as_slice(),
            [
                OverlayCommand::SetEnabled(true),
                OverlayCommand::SnapTo { x, y, heading_radians: None },
                OverlayCommand::SetPressed(false),
            ] if *x == 1.0 && *y == 2.0
        ));

        assert!(bridge.apply(frame(1, 2, true, false)));
        assert!(matches!(
            take(&bridge).as_slice(),
            [OverlayCommand::SnapTo { .. }]
        ));

        assert!(bridge.apply(frame(1, 3, true, true)));
        assert!(matches!(
            take(&bridge).as_slice(),
            [
                OverlayCommand::SnapTo { .. },
                OverlayCommand::SetPressed(true)
            ]
        ));

        assert!(bridge.apply(frame(1, 4, false, true)));
        assert!(matches!(
            take(&bridge).as_slice(),
            [OverlayCommand::SetEnabled(false)]
        ));

        // A stale frame changes nothing.
        assert!(!bridge.apply(frame(1, 2, true, false)));
        assert!(take(&bridge).is_empty());
        assert_eq!(bridge.dropped(), 1);

        bridge.release("a");
        assert!(!bridge.is_host_driven("a"));
    }

    #[test]
    fn the_bridge_never_animates() {
        let bridge = HostCursorBridge::new(Recorded::default());
        for generation in 1..20 {
            bridge.apply(HostCursorFrame {
                x: generation as f64,
                ..frame(1, generation, generation % 3 != 0, generation % 2 == 0)
            });
        }
        assert!(take(&bridge)
            .iter()
            .all(|cmd| !matches!(cmd, OverlayCommand::MoveTo { .. })));
    }
}
