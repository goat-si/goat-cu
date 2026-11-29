# 261129 Windows background-first delivery hardening, swallow probe, held journal, deterministic Win32 fixture (platform-windows lib tests)

Lane: cu-win-w3-swallow-e2e. Base: origin/main 7cee5dfd (#322 to #328 included).
Work class: C3 (input safety, crash recovery, delivery semantics). Write scope:
rust/crates/platform-windows/ and rust/crates/cua-driver-e2e/ only.
Provenance: the observed-drop record, the cloak/window-state crash journal, the SendInput health
probe and the pure Win32 message-target fixture follow the patterns of an MIT-licensed Windows
harness (itself a port of this crate's delivery matrix). Behavior is reimplemented from the
description below; no code is copied. No third-party product names appear in code or comments.

## W6-1 Crash-safe held-input journal (key_release.rs, input/held_journal.rs new, input/delivery.rs)

Problem: keyboard.rs releases keys a partial SendInput left down (send_input_releasing), and
drags release on return, but a process killed between a down and its up leaves the key or button
down for the whole session.

Contract (mirrors platform-macos input/held_journal.rs from #324):
- HeldInput = Key { vk, scan, extended } | Button { Left | Right | Middle | X1 | X2 }.
- Choke point: delivery::send_input (every driver SendInput) classifies each INPUT. Before the
  call it notes every down it will insert; after the call it notes the up for every up that was
  inserted (prefix of length sent). Downs beyond the inserted prefix are un-noted. VK_PACKET
  (Unicode) packets are not held state and are not journaled.
- One file per owner process: %LOCALAPPDATA%\cua-driver\held-input\held-<pid>-<start>.json with
  owner pid and process start time (process_instance::instance_start_time). Atomic write
  (temp file in the same directory, rename); no fsync. A directory lock file (LockFileEx shared for
  writers, exclusive for the sweep) prevents a sweep racing a live writer.
- Reference counted per input. Failed up keeps the entry.
- sweep_orphans(dir, alive, key_down, release): for each journal whose owner is dead or whose start
  time differs, release each entry GetAsyncKeyState still reports down (key-up / button-up via
  send_input), keep entries a live journal holds, keep entries whose release failed, delete the
  file when empty. Defers (journals kept) unless physical input has been idle >= 1 s; retried at
  most every 2 s before foreground input.
- Startup sweep once per process (OnceLock) on a background thread from tool registration; never
  under cfg(test). Abort path and process-exit Drop release this process's entries.
- Pure core over a trait (journal dir, liveness, key-state reader, releaser) so unit tests run on
  macOS and Windows with a temp dir and fakes.

## W6-2 Physical Escape abort <= 100 ms (input/escape_abort.rs new, delivery.rs)

- ForegroundRun RAII guard (refcounted) arms a WH_KEYBOARD_LL hook on a dedicated message-loop
  thread while any foreground multi-event sequence runs (paced typing, foreground drag, chords).
- Hook: VK_ESCAPE key-down with (flags & LLKHF_INJECTED) == 0 bumps an abort epoch. Injected
  Escape (including the driver's own) never aborts. The hook always calls CallNextHookEx.
- send_input refuses (returns 0, nothing inserted) any batch containing a down while the current
  run's epoch was bumped; release-only batches still pass so existing cleanup and the journal
  release held keys. Paced sleeps wait on the abort signal, so a pending sequence stops within
  100 ms of the physical press.
- The tool returns a structured refusal code "aborted_by_user", effect "partial" or "refused",
  with the list of keys released. Pure seam: epoch + decision function tested without hooks.

## W6-3 Foreground-only human yield (delivery.rs)

- RunDelivery { Foreground, Background }, HUMAN_YIELD_NOTICE = "Paused, you used the screen · Resume".
- human_yield(delivery, idle_ms, threshold_ms) -> Option<HumanYield>: a pause only for Foreground
  delivery with recent physical input. Background always None: approved background runs never pause.
- gate_foreground_physical_idle adds human_yield { paused: true, notice } to its refusal. Background
  paths never call the gate (asserted by test).

## W6-4 Observed background drops (input/observed_drops.rs new, delivery.rs, tools)

- ObservedDropCache keyed by (window class, owning exe basename lowercased) -> per EventKind
  { observations, first_seen, last_seen }. Persisted atomically at
  %LOCALAPPDATA%\cua-driver\observed-drops.json with schema_version.
- Evidence: a background dispatch that reported success, followed within 30 s by the same action
  kind on the same top-level window with delivery_mode "foreground" (the agent's escalation after a
  verified no-op). One observation per (window, kind) per background success.
- Active once observations >= 2. would_be_silently_dropped consults the cache first; the refusal
  carries cause "observed_drop", observations count and the key, so it is never silent.
- Invalidation (CacheInvalidationReason): Expired (last_seen older than 14 days), SchemaMismatch,
  Corrupt (unparseable file is set aside as .corrupt and treated as empty), Cleared (explicit).
- Pure core (keying, threshold, expiry, serde) unit tested cross-platform.

## W6-5 SendInput swallow probe and foreground fallback (input/swallow_probe.rs new, inject.rs, tools)

- Probe: create a hidden 1x1 top-level window of our own off-screen (message-only windows cannot take focus) on the calling thread,
  attach to the foreground thread's input queue, SetFocus it, SendInput one VK_NONAME (0xFC) tap
  through delivery::send_input, pump PeekMessage for up to 400 ms, verdict Ok if WM_KEYDOWN 0xFC
  arrived, Swallowed if not, Unknown when it cannot run (no foreground, attach refused by UIPI,
  focus refused, no input desktop). Always restores focus, detaches, destroys the window.
- Verdict cached for 60 s per input desktop; invalidated on desktop or session change.
  CUA_DRIVER_SENDINPUT_HEALTH=ok|swallowed overrides for tests.
- Foreground fallback classification when the verdict is Swallowed:
  click/right-click -> "foreground-pen" (synthetic pen tap on the now-foreground target);
  text/plain key -> "foreground-message" (PostMessage to the now-foreground focus window);
  key combos, drags with modifiers -> structured refusal "sendinput_swallowed".
  The success result reports delivery_path and verified:false for fallbacks. Unknown keeps SendInput.
- Pure classification function tested cross-platform.

## W6-6 Window-state crash journal (input/window_state_journal.rs new, inject.rs)

- The driver no longer cloaks windows; the persistent change it makes to a user's window is the
  WS_EX_NOACTIVATE bit NoActivateGuard adds. A crash while armed leaves the window unable to
  activate. Journal { hwnd, pid, thread id, process start time, change: NoActivate } per owner
  (same file scheme as W6-1, %LOCALAPPDATA%\cua-driver\window-state\), written before the style
  write, removed after the restore. Startup sweep restores the bit only when the window still
  exists and pid, thread id and start time match, and the bit is still set; dead-owner journals
  are then deleted. Stale comments that claim the target is cloaked are corrected.

## W7-1 CacheDiagnostics (diagnostics.rs, health_report.rs)

- CacheDiagnostics { observed_drops: { entries, active, last_invalidation }, sendinput_health:
  { verdict, age_ms, last_invalidation }, held_journal: { own_entries, orphan_journals, pending_sweep },
  window_state_journal: { own_entries, orphan_journals } } with CacheInvalidationReason
  { Expired, SchemaMismatch, Corrupt, Cleared, DesktopChanged, SessionChanged }; serde snake_case.
- health_report adds a Windows-only check "input_delivery_caches": pass with a one-line summary;
  warn-free; fail only when a journal directory is unreadable (degrades, never fails the core set).
- cua-driver doctor is not changed (out of scope).

## W7-2 Deterministic pure Win32 fixture (platform-windows lib tests; cua-driver-e2e ignored twin)

- src/w32_fixture_tests.rs (cfg(all(test, windows))): registers a private window class, creates a
  top-level window plus a BUTTON child (id 2001) on a dedicated thread with its own message loop,
  records WM_LBUTTONDOWN/UP, WM_RBUTTONDOWN/UP, WM_KEYDOWN/UP, WM_CHAR and WM_COMMAND BN_CLICKED
  into a channel, and closes via WM_CLOSE. Tests drive it through the crate's own post_click,
  post_key, post_char/post_type_text paths and assert exact message sequences and lparam/wparam.
  These run in any session (PostMessage needs no input desktop), so they run on the PR Windows job
  (cargo test -p platform-windows --lib).
- A SendInput leg (swallow probe verdict Ok on the fixture, held journal empty after a chord) runs
  only when an input desktop is available, otherwise prints skipped (same rule as delivery.rs).
- cua-driver-e2e/tests/w32_deterministic_fixture_test.rs: the same fixture against a built driver
  is out of reach without a window the driver can address by pid; left out. (Recorded here so the
  lane does not claim it.)

## Verification

- CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 for every cargo command; worktree target/ only.
- macOS host: cargo test -p platform-windows --lib (pure cores), cargo clippy -p platform-windows --tests.
- Cross check: cargo check --target x86_64-pc-windows-msvc -p platform-windows -p cua-driver-core,
  and cargo clippy --target x86_64-pc-windows-msvc -p platform-windows --tests.
- PR CI on the exact head: windows-x86_64 build, pr-unit-windows (runs the fixture and the
  Windows-only unit tests), clippy, plus the other PR jobs green.


## A-phase amendments (terra audit round 1: FAIL, 7 amendments; dispositions)

1. Held journal sweep vs a person's hold. Accepted with a Windows-specific rule: a physically held
   keyboard key auto-repeats (repeat delay is at most about 1 s), and every repeat refreshes
   GetLastInputInfo, while an injected down from a dead process never repeats. The sweep therefore
   releases a journaled key only when physical input has been idle >= 1.5 s, re-read immediately
   before each release. Mouse buttons do not repeat: a person holding a journaled button motionless
   for 1.5 s at driver start is an accepted residual (same as macOS #324). Unknown owner start time
   counts as alive (kept). Unreadable journals are kept and reported. Lock order: in-process mutex,
   then the directory lock; the sweep releases through a raw sender that never re-enters the journal.
   keybd_event(VK_NONAME) is a tap (down and up in one call site) and synthetic pointer strokes are
   created and destroyed per stroke, so neither is journaled; documented in the module.
   A failed journal write logs at warn and does not block input (same disposition as macOS).
2. Escape abort is a per-run token (ForegroundRun guard). While the token is aborted, every further
   batch of that run is refused except release-only batches (key-ups, button-ups); movement and wheel
   are refused too. The refusal is a typed StrokeAborted error carrying the inserted prefix and the
   released inputs, never a bare 0. Paced and settle sleeps inside a run wait on the token. The hook
   callback only bumps an atomic epoch and always calls CallNextHookEx. Hook install failure leaves
   the run unarmed and reports escape_abort: "unavailable" in the result; it does not refuse input.
   Scope: synthesized keys and chords, paced typing, foreground clicks and multi-clicks, foreground
   drag. Background pen strokes are out of scope (no held state, no foreground).
3. Human yield is a refusal that carries a notice; it is not a running pause. Unknown idle keeps the
   existing gate policy and yields nothing. Tests cover the press_key foreground entry and assert the
   background paths never reach the gate.
4. Observed drops need correlated evidence: one observation is a background success whose reported
   route was a posted-message or pen route, followed within 30 s by the same tool, same top-level
   window (same pid and process start time), same action identity (element index, or the same point
   within 4 px) with delivery_mode foreground, with no other action on that window in between. The
   pending background attempt is consumed by the first follow-up. Two observations from distinct
   background attempts activate a refusal. Key: window class + exe basename + event kind; '<unknown>'
   identities are never recorded. Expiry 14 days from the last new evidence; refusals never refresh
   it. CUA_DRIVER_OBSERVED_DROPS=off disables the cache; diagnostics report I/O failures. Refusal
   cause "observed_drop" with the observation count.
5. Swallow probe redesigned without any focus change or window: inject one VK_NONAME down through
   send_input, then read GetAsyncKeyState(VK_NONAME) for up to 100 ms (low-level hooks run before the
   async key state is updated, so a swallowed down never sets it), then always inject the up.
   Verdicts Ok / Swallowed / Unknown (no input desktop, SendInput inserted 0). Runs only at the entry
   of a foreground delivery that is about to use SendInput anyway; cached 60 s. Fallbacks are
   reported as different capabilities, never equivalent success: click -> synthetic pen only when the
   target is visible at the point, result delivery_path "foreground-pen", verified false, effect
   "unverifiable"; plain text and single keys -> posted messages, delivery_path "foreground-message",
   verified false; chords, modifier clicks, drags and scrolls -> refusal "sendinput_swallowed".
6. Window-state journal records only bits this process added: entry written as pending before the
   style write and marked applied after the confirmed write; removed after confirmed restore.
   Startup sweep (dead owners only) restores pending or applied entries whose window still matches
   pid, thread id and process start time and still has the bit, using the existing WM_NULL liveness
   probe; failures stay journaled. Overlapping owners: a guard that found the bit already set does
   not own it and does not journal.
7. Diagnostics: diagnostics::cache_diagnostics() returns the serde CacheDiagnostics (read-only; never
   runs the probe or mutates caches). Health check "input_delivery_caches" is registered in
   WINDOWS_CHECK_NAMES with tests; it fails (degraded rollup) when a journal or cache file is
   unreadable or orphan entries are pending, and reports unknown probe state as such.
   Fixture: window creation failure in a session without a desktop skips with a reason; any other
   failure fails. The cua-driver-e2e twin is out of this lane's scope (the title no longer claims it).
