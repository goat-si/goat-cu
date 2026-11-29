# 261129 macOS held-input journal, stray popup cleanup, overlay capture exclusion

Lane: cu-mac-p1-held-overlay. Base: origin/main 262e10bc (#319, #320, #321 included).
Work class: C3 (input safety, capture semantics). Sibling lane cu-mac-p0-focus-save owns the
window-server routing, key focus, security prompt, save panel and lock screen files; this lane
does not touch them.

## M5-1 Crash-safe held-input journal (input/held_journal.rs, new)

Problem: key_hold.rs and interactive.rs release held keys and buttons on normal return and on
panic, but a SIGKILL between a HID down and its up leaves the key or button down system-wide.

Contract:
- `HeldInput` = `Key { code: u16 }` | `Button { button: Button }` (Left, Right, Other).
- Only HID-posted holds are journaled. Pid-routed events do not change the system's held state.
- Process-global journal; every change persists atomically (write temp file in the same dir, rename).
  No fsync: the page cache survives process death, which is the failure mode covered.
- One file per owner process: `<dir>/held-<pid>.json` with owner pid, owner start time
  (process_identity fingerprint) and entries. Dir: `$HOME/Library/Caches/<bundle stem or "goat-cu">/held-input/`,
  overridable for tests by passing a dir explicitly (pure core takes a `&Path`).
- `note_down(input)` / `note_up(input)` are reference counted per input.
- `sweep_orphans(dir, alive)`: for each journal whose owner is dead or whose start time differs,
  release each entry the system still reports as down (CGEventSourceKeyState / ButtonState on the
  HID system state), then delete the file. A live owner's journal is never touched.
- `release_all_held()`: releases this process's entries (abort path and Drop).
- `HeldGuard` RAII: releases its input on drop if still journaled.
- Release events are tagged synthetic and posted through hid_history::post.
- Pure core is testable without a desktop: injected poster, injected state reader, temp dir.

Wiring:
- key_hold::deliver: HID routes (Global, GuardedGlobal, BareGlobal) note down before posting a
  down and note up after posting an up. post_if_foreground keeps its cleanup bookkeeping.
- interactive.rs foreground key and pointer down/up note the journal.
- tools::register_all calls the startup sweep once (OnceLock) on a background thread.

## M5-2 Interactive abort with Escape hole-punch (input/interactive.rs)

- `InteractiveInputSession::abort()` bypasses the queue: sets a shared abort flag that the worker
  checks between events, so queued and in-flight batches stop within one event.
- On abort the worker releases every key and button it holds (its own tracked set, plus the
  journal entries it created), then posts one synthetic Escape down/up to the target (HID in
  foreground mode, pid-routed in background mode) to cancel any drag or menu tracking.
- abort() waits at most 100 ms for the worker's acknowledgement and reports whether it arrived.
- After abort, dispatch returns Closed. Worker exit (session drop) also releases anything held.

## M5-3 Stray background popup cleanup (tools/mod.rs)

Definition: a popup menu (window layer 101) owned by pid P, while P is not frontmost, that the
agent's last action on P left open. It is stray once the agent's next action targets a different
pid (or no pid). The next action on P keeps it (a dropdown the agent is about to pick from).

- After a pid-targeted pointer or keyboard tool finishes, record (P, open popup window ids) when P
  is not frontmost and has layer-101 windows.
- Before the next such tool runs with a different target, if the recorded windows are still open
  and P is still not frontmost, close them with AXCancel on P's AXMenu children, and drop the record.
  If P became frontmost (the person switched to it), leave it alone.
- Pure decision function `stray_popup_decision(recorded, next_target, frontmost, open_ids)` tested.
- Wired in the pid_window_guarded / pid_keyboard_guarded wrappers.

## M5-4 Foreground-only human yield (focus_arbiter.rs + tools/mod.rs)

- `RunDelivery { Foreground, Background }`, `HUMAN_YIELD_NOTICE = "Paused, you used the screen · Resume"`.
- `human_yield(delivery, physical_idle_ms, threshold_ms) -> Option<HumanYield>` returns a pause only
  for Foreground delivery with recent physical input; Background always returns None.
- gate_foreground_physical_idle adds `human_yield: { paused: true, notice }` to its refusal; the
  background takeover gate is unchanged and never carries the notice.

## M3-1 Overlay sharing mode (cursor/overlay.rs, capture.rs, video_sckit.rs)

- `OverlaySharingMode { None = 0, ReadOnly = 1 }`, default None; window creation uses
  `sharing_mode().ns_value()`.
- Recording keeps the cursor: `RecordingShareGuard` switches the live window to ReadOnly while any
  recording runs (counted) and back to None after; video_sckit holds it for the recording's life.
- capture.rs: with sharing None the window may be missing from ScreenCaptureKit's list; that is
  clean (the window server already leaves it out). With ReadOnly a missing window stays an error.
  Fallback to screencapture stays Residual. The ScreenCaptureKit filter exclusion stays.
- cursor-overlay capture_exclusion doc updated: external recorders no longer see the overlay.

## M3-2 Host-driven cursor bridge (cursor/host_bridge.rs, new)

- `HostCursorFrame { epoch, generation, key, x, y, visible, pressed }`.
- `MonotonicCursorGate`: per key, accepts a frame iff epoch > last epoch, or same epoch and
  generation > last generation. Stale and duplicate frames are dropped and counted.
- `HostCursorBridge::apply(frame)` maps an accepted frame to SnapTo (no glide), SetPressed and
  SetEnabled overlay commands; it never plans motion. Keys driven by the host are marked so local
  move animation for that key is skipped (`is_host_driven(key)`).

## Verification

## Audit notes (A phase, against 262e10bc)

- setSharingType is an AppKit call: the recording guard must apply it on the main thread through
  the overlay's existing main-queue dispatch, never from the recorder's thread.
- The startup sweep must not run under cfg(test) and must not run without a graphic session; unit
  tests use a temp dir, a fake poster and a fake held-state reader, never real HID.
- key_hold's up path retries a failed up; the journal records an up only after a successful post,
  so a failed up stays journaled and is released by abort, drop or the next startup sweep.
- The popup check reads frontmost first and lists windows only when the target is in the
  background, so the common foreground path pays nothing.
- Abort logic gets a pure seam (abort flag + event loop over an injected dispatcher) so tests
  never post events.
- gate_user_takeover (background) is unchanged: it refuses input into the app the person is typing
  in and is not a run pause; the yield notice is foreground-only.

## Review round 1 dispositions

- Sweep could release a key the person holds: fixed. The sweep defers (keeping the journals)
  unless the hardware has been idle for 1 s. A key the person pressed and released since the crash
  reads up and is never released.
- Popup record could claim a menu that was already open or left by a refused call: fixed. Only
  menus that appeared during a successful action are recorded.
- Refuse a HID down when the journal cannot be written: declined. An unwritable cache would turn
  off foreground typing to protect a recovery feature; return and unwind cleanup still apply. The
  failure is logged at warn. Open for the coordinator to overrule.

## Review round 2 dispositions

- A person holding a journaled button or modifier still for over a second at driver start could
  have it released: accepted residual. The system's held state has no physical-only view, so no
  check can tell their hold from a crashed driver's; the window needs a crash, the same input held
  motionless by the person, and a driver start within that hold.
- Popup record lost on a later action in the same app: fixed, still-open recorded menus are kept.
  AXCancel reaching unrecorded menus: fixed, an app with any popup the agent did not record is left
  alone. Front app re-read right before cancelling.
- Deferred sweep never retried: fixed, retried at most every 2 s before pointer and key actions.
- Host bridge not consulted by local motion: fixed, local glides are skipped for host-driven
  cursors (no arrival wait is armed).
- Sharing mode reported before the window changed: fixed, the guard applies the mode to the live
  windows on the main thread before returning, and a rebuild reapplies it after publishing.

## Final review dispositions

- Main-thread sync while holding the recording lock: fixed, the count is updated under the lock
  and the main thread reads it when it applies; no lock is held across the dispatch.
- Orphan journal removed even when a release could not be posted: fixed, unreleased inputs stay.
- Bridge recorded state for dropped commands: fixed, visibility and button state count only once
  delivered, so a dropped command is resent with the next frame.
- A second recording could start before the first one's switch reached the windows: fixed, every
  start and stop syncs.
- One tracked button hid a second held button: fixed, every held button is tracked to its own up.
- abort() reported success when a release failed: fixed, it returns true only when the worker
  acknowledged and every release posted.
- A reused pid could treat a dead owner's journal as live and later overwrite it: fixed, journal
  files are named by pid and start time and liveness always compares the start time.
- Kept unreleased inputs were not retried in-process, and a multi-entry rewrite could be partial:
  fixed, the sweep stays pending while any remain and the kept record is written once.
- A dropped position advanced the frame gate: fixed, a frame counts as applied only once its
  position is delivered (`FrameOutcome::NotDelivered` lets the host resend it).
- A dropped visibility or button command still committed the frame: fixed, a frame counts as
  applied only when position, visibility and button state were all delivered.
- A dead driver's journaled input could be released while a live driver holds it: fixed, inputs
  held by live journals are kept and retried later.
- A live driver could journal the same input between the sweep's snapshot and its release:
  fixed, journal writes take a shared advisory lock on the directory and the sweep holds it
  exclusively from snapshot to release.

- cargo test -p platform-macos and clippy --tests/--all-targets with CARGO_INCREMENTAL=0
  CARGO_PROFILE_DEV_DEBUG=0, no .dSYM under target/debug/deps.
- Unit tests: journal crash recovery (dead owner swept, live owner kept, refcount, only-held
  released), abort stops queued events and releases, popup decision, human yield both modes,
  sharing mode default and recording guard counting, monotonic gate.
- PR CI on the exact head.

