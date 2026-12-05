// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window / display screenshot capture for macOS.
//!
//! ## Window capture (primary: ScreenCaptureKit)
//!
//! Single-frame window capture prefers native ScreenCaptureKit via
//! `SCScreenshotManager::capture_image` with a desktop-independent window
//! filter, then encodes PNG in memory. No subprocess, temp file, or base64
//! on the native success path.
//!
//! A process-local bounded warm cache (TTL 2s, capacity 32) reuses
//! `SCContentFilter` + `SCStreamConfiguration` plans across rapid captures of
//! the same window id so warm hits skip `SCShareableContent::get` and plan
//! construction. This is not a persistent `SCStream` or frame cache.
//!
//! Sources:
//! - https://developer.apple.com/documentation/screencapturekit/scscreenshotmanager
//! - https://developer.apple.com/documentation/screencapturekit/sccontentfilter/init(desktopindependentwindow:)
//! - https://docs.rs/screencapturekit/6.0.1/screencapturekit/
//!
//! Compatibility fallback: `screencapture -l <windowID> -x -o <file>` when
//! the native path errors or returns empty bytes.
//!
//! `screencapture` always runs from `/usr/sbin`, never through `PATH`. It
//! is a separate Apple tool entitled to record audio whose privacy access
//! macOS judges against the host app, so it can raise prompts the in-process
//! path never does, and it writes the window to a temporary PNG the host's
//! user can read (#5938). `CUA_DRIVER_DISABLE_SCREENCAPTURE=1` keeps the
//! driver from starting it at all; an embedded driver (`--embedded`) keeps it
//! off unless the host sets the variable to `0`.
//!
//! Window captures require a readable process start stamp. Windows owned by
//! other users or sandboxed processes may be refused when inspection fails;
//! the scope of this compatibility limit has not been established. The shell
//! deadline reserves cleanup time, but a failed kill or blocking wait can
//! exceed it, so it is not a strict wall-clock bound.
//!
//! ## Windows on another Space (CUA-1351)
//!
//! ScreenCaptureKit and `screencapture -l` return no content for a window
//! that sits on a Space the user is not looking at (another desktop or a
//! full-screen Space). For those windows the private SkyLight call
//! `SLSHWCaptureWindowList` reads the window's backing store directly, without
//! switching Spaces, ordering windows or activating anything. It is used first
//! only when WindowServer says the window is off the current Space, and last
//! when every public path failed. A missing symbol or a fully transparent
//! image counts as a failure.
//!
//! ## Display capture
//!
//! `screencapture -x <file>` captures the full main display. The agent-facing
//! desktop capture instead uses a ScreenCaptureKit display filter that leaves
//! the Driver's cursor overlay window out
//! ([`screenshot_display_bytes_excluding_overlay`]); `screencapture` remains
//! its fallback and reports that it could not exclude the overlay. With
//! `screencapture` disabled, every display capture, recording snapshots
//! included, goes through ScreenCaptureKit with nothing excluded, the same
//! image `screencapture -x` takes.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
pub use cua_driver_core::image_utils::{CapturedImage, RgbaFrame};
use objc2::rc::autoreleasepool;
use std::collections::HashMap;
use std::hash::Hash;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Bounded TTL map keyed by insertion time. Std-only; used for the warm SCK
/// window filter/config cache and unit-tested independently of ScreenCaptureKit.
trait CacheTime: Copy {
    fn age_since(self, earlier: Self) -> Duration;
}

impl CacheTime for Instant {
    fn age_since(self, earlier: Self) -> Duration {
        self.checked_duration_since(earlier)
            .unwrap_or(Duration::ZERO)
    }
}

#[cfg(test)]
impl CacheTime for Duration {
    fn age_since(self, earlier: Self) -> Duration {
        self.saturating_sub(earlier)
    }
}

struct TimedCache<K, V, T = Instant> {
    ttl: Duration,
    capacity: usize,
    next_seq: u64,
    map: HashMap<K, TimedCacheEntry<V, T>>,
}

struct TimedCacheEntry<V, T> {
    value: V,
    inserted_at: T,
    /// Monotonic insertion sequence for oldest-first eviction (stable ties).
    seq: u64,
}

impl<K, V, T> TimedCache<K, V, T>
where
    K: Eq + Hash + Clone,
    T: CacheTime,
{
    fn new(ttl: Duration, capacity: usize) -> Self {
        Self {
            ttl,
            capacity,
            next_seq: 0,
            map: HashMap::new(),
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }

    /// Insert or replace `key`. Capacity 0 stores nothing. At capacity, a new
    /// key evicts the oldest insertion. Replacing an existing key refreshes
    /// its timestamp and insertion order.
    fn insert_at(&mut self, key: K, value: V, now: T) {
        if self.capacity == 0 {
            return;
        }

        // Do not let expired entries occupy capacity merely because their
        // individual keys have not been queried again.
        self.map
            .retain(|_, entry| now.age_since(entry.inserted_at) < self.ttl);

        if self.map.contains_key(&key) {
            let seq = self.alloc_seq();
            // Key present: refresh value, timestamp, and insertion order.
            let entry = self.map.get_mut(&key).expect("contains_key just true");
            entry.value = value;
            entry.inserted_at = now;
            entry.seq = seq;
            return;
        }

        while self.map.len() >= self.capacity {
            let oldest_key = self
                .map
                .iter()
                .min_by_key(|(_, entry)| entry.seq)
                .map(|(k, _)| k.clone());
            match oldest_key {
                Some(k) => {
                    self.map.remove(&k);
                }
                None => break,
            }
        }

        let seq = self.alloc_seq();
        self.map.insert(
            key,
            TimedCacheEntry {
                value,
                inserted_at: now,
                seq,
            },
        );
    }

    fn insert_if_absent_at(&mut self, key: K, value: V, now: T) -> bool {
        if self
            .map
            .get(&key)
            .is_some_and(|entry| now.age_since(entry.inserted_at) < self.ttl)
        {
            return false;
        }
        self.insert_at(key, value, now);
        true
    }

    /// Clone a fresh value for `key`. Removes the entry when its age is
    /// greater than or equal to TTL. If `now` is earlier than insertion, age is
    /// treated as zero (still fresh).
    fn get_cloned_at(&mut self, key: &K, now: T) -> Option<V>
    where
        V: Clone,
    {
        let expired = {
            let entry = self.map.get(key)?;
            let age = now.age_since(entry.inserted_at);
            age >= self.ttl
        };

        if expired {
            self.map.remove(key);
            None
        } else {
            self.map.get(key).map(|entry| entry.value.clone())
        }
    }

    /// Remove `key` only when `pred` accepts the stored value. Used to drop a
    /// stale plan without clobbering a concurrently refreshed entry.
    fn remove_if<F>(&mut self, key: &K, pred: F) -> bool
    where
        F: FnOnce(&V) -> bool,
    {
        let should_remove = match self.map.get(key) {
            Some(entry) => pred(&entry.value),
            None => return false,
        };
        if should_remove {
            self.map.remove(key);
            true
        } else {
            false
        }
    }

    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        seq
    }
}

struct SecureCapturePath {
    directory: std::path::PathBuf,
    file: std::path::PathBuf,
}

impl SecureCapturePath {
    fn new(file_name: &str) -> anyhow::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;

        let directory = std::env::temp_dir().join(format!(
            "cua-driver-rs-capture-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
        let file = directory.join(file_name);
        Ok(Self { directory, file })
    }
}

impl Drop for SecureCapturePath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
        let _ = std::fs::remove_file(self.directory.join("stderr"));
        let _ = std::fs::remove_dir(&self.directory);
    }
}

/// Prefer `native`; on native error or empty bytes, call `fallback`.
///
/// On non-empty native success, returns those bytes without invoking
/// fallback. When both paths fail, the error message preserves both
/// contexts. Closures are not required to be `Send`/`Sync`.
fn capture_window_with_backends<N, F>(
    window_id: u32,
    native: N,
    fallback: F,
) -> anyhow::Result<CapturedImage>
where
    N: FnOnce(u32) -> anyhow::Result<CapturedImage>,
    F: FnOnce(u32) -> anyhow::Result<CapturedImage>,
{
    // A blank native frame is a failure like an empty one: the fallback answers.
    let native_note = match native(window_id) {
        Ok(image) => match capture_problem(&image) {
            None => return Ok(image),
            Some(problem) => format!("native produced {problem}"),
        },
        Err(native_err) if is_generation_error(&native_err) => return Err(native_err),
        Err(native_err) => format!("native: {native_err:#}"),
    };
    match fallback(window_id) {
        Ok(image) => match capture_problem(&image) {
            None => Ok(image),
            Some(problem) => Err(anyhow::anyhow!(
                "window {window_id} capture failed: {native_note}; shell fallback produced \
                 {problem}"
            )),
        },
        Err(fallback_err) => Err(anyhow::anyhow!(
            "window {window_id} capture failed: {native_note}; shell fallback: {fallback_err:#}"
        )),
    }
}

/// Shell compatibility path: `screencapture -l <id> -x -o <tmp.png>`.
trait ShellChildOps {
    type Child;
    fn spawn(&mut self, command: &mut Command) -> std::io::Result<Self::Child>;
    fn try_wait(
        &mut self,
        child: &mut Self::Child,
    ) -> std::io::Result<Option<std::process::ExitStatus>>;
    fn kill(&mut self, child: &mut Self::Child) -> std::io::Result<()>;
    fn wait(&mut self, child: &mut Self::Child) -> std::io::Result<std::process::ExitStatus>;
}

struct SystemShellChildOps;

impl ShellChildOps for SystemShellChildOps {
    type Child = std::process::Child;
    fn spawn(&mut self, command: &mut Command) -> std::io::Result<Self::Child> {
        command.spawn()
    }
    fn try_wait(
        &mut self,
        child: &mut Self::Child,
    ) -> std::io::Result<Option<std::process::ExitStatus>> {
        child.try_wait()
    }
    fn kill(&mut self, child: &mut Self::Child) -> std::io::Result<()> {
        child.kill()
    }
    fn wait(&mut self, child: &mut Self::Child) -> std::io::Result<std::process::ExitStatus> {
        child.wait()
    }
}

fn screenshot_window_bytes_shell(window_id: u32, budget: Duration) -> anyhow::Result<Vec<u8>> {
    let start = Instant::now();
    screenshot_window_bytes_shell_with(
        window_id,
        budget,
        &mut SystemShellChildOps,
        || start.elapsed(),
        std::thread::sleep,
        || screencapture_command(screencapture_disabled()),
    )
}

fn screenshot_window_bytes_shell_with<O: ShellChildOps>(
    window_id: u32,
    budget: Duration,
    ops: &mut O,
    now: impl Fn() -> Duration,
    pause: impl Fn(Duration),
    command: impl FnOnce() -> anyhow::Result<Command>,
) -> anyhow::Result<Vec<u8>> {
    const SHELL_CLEANUP_RESERVE: Duration = Duration::from_millis(200);
    const MIN_SHELL_BUDGET: Duration = Duration::from_millis(100);
    let deadline = budget.saturating_sub(SHELL_CLEANUP_RESERVE);
    if deadline < MIN_SHELL_BUDGET {
        anyhow::bail!("screencapture budget exhausted");
    }
    let capture = SecureCapturePath::new("window.png")?;
    let tmp_path = capture.file.to_string_lossy().into_owned();

    let mut command = command()?;
    let stderr = std::fs::File::create(capture.directory.join("stderr"))?;
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(stderr);
    command.args([
        "-l",
        &window_id.to_string(),
        "-x", // no sound
        "-o", // no shadow
        &tmp_path,
    ]);
    if now() >= deadline {
        anyhow::bail!("screencapture budget exhausted before spawn");
    }
    let mut child = ops.spawn(&mut command)?;
    let status = loop {
        if now() >= deadline {
            let kill = ops.kill(&mut child);
            let wait = ops.wait(&mut child);
            if let Err(error) = wait {
                anyhow::bail!(
                    "screencapture timed out; failed to reap child: {error}; kill: {kill:?}"
                );
            }
            anyhow::bail!("screencapture timed out; kill: {kill:?}");
        }
        match ops.try_wait(&mut child) {
            Ok(Some(_)) => {
                break ops
                    .wait(&mut child)
                    .map_err(|e| anyhow::anyhow!("failed to reap child: {e}"))?
            }
            Ok(None) => pause(Duration::from_millis(10).min(deadline.saturating_sub(now()))),
            Err(error) => {
                let kill = ops.kill(&mut child);
                let wait = ops.wait(&mut child);
                if let Err(reap) = wait {
                    anyhow::bail!("screencapture status: {error}; failed to reap child: {reap}; kill: {kill:?}");
                }
                return Err(error.into());
            }
        }
    };

    if !status.success() {
        use std::io::Read;
        let mut stderr_bytes = Vec::new();
        std::fs::File::open(capture.directory.join("stderr"))?
            .take(4096)
            .read_to_end(&mut stderr_bytes)?;
        let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();
        if stderr.is_empty() {
            anyhow::bail!(
                "screencapture failed for window {window_id} with status {}",
                status
            );
        }
        anyhow::bail!(
            "screencapture failed for window {window_id} with status {}: {stderr}",
            status
        );
    }

    if now() >= deadline {
        anyhow::bail!("screencapture timed out before output could be read");
    }
    let bytes = std::fs::read(&capture.file)?;

    if now() >= deadline {
        anyhow::bail!("screencapture timed out before output could be accepted");
    }

    if bytes.is_empty() {
        anyhow::bail!("screencapture produced empty output for window {window_id}");
    }
    Ok(bytes)
}

/// Hard ceiling on capture dimensions to avoid unbounded allocations.
const MAX_CAPTURE_DIM: u32 = 16384;

fn content_rect_usable(rect: screencapturekit::cg::CGRect) -> bool {
    let w = rect.size.width;
    let h = rect.size.height;
    w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0
}

/// Round a positive finite pixel extent into `1..=MAX_CAPTURE_DIM` as `u32`.
fn rounded_pixel_dim(value: f64, label: &str) -> anyhow::Result<u32> {
    if !value.is_finite() || value <= 0.0 {
        anyhow::bail!("invalid capture {label}: {value}");
    }
    let rounded = value.round();
    if !(rounded.is_finite()) || rounded < 1.0 || rounded > f64::from(MAX_CAPTURE_DIM) {
        anyhow::bail!("capture {label} {rounded} out of allowed range 1..={MAX_CAPTURE_DIM}");
    }
    // After the range check the value fits in u32.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let dim = rounded as u32;
    if dim == 0 || dim > MAX_CAPTURE_DIM {
        anyhow::bail!("capture {label} {dim} out of allowed range 1..={MAX_CAPTURE_DIM}");
    }
    Ok(dim)
}

fn checked_image_dim(value: usize, label: &str) -> anyhow::Result<u32> {
    if value == 0 || value > MAX_CAPTURE_DIM as usize {
        anyhow::bail!("{label} {value} out of allowed range 1..={MAX_CAPTURE_DIM}");
    }
    u32::try_from(value).map_err(|_| anyhow::anyhow!("{label} {value} does not fit u32"))
}

/// Owned ScreenCaptureKit filter + stream config for one window id.
struct WindowCapturePlan {
    filter: screencapturekit::prelude::SCContentFilter,
    config: screencapturekit::prelude::SCStreamConfiguration,
    identity: WindowCaptureIdentity,
}

/// Cheap WindowServer fingerprint used to reject a cached filter after a
/// resize/move, owner change, layer change, or CGWindowID reuse. Float fields
/// are kept as their exact bit patterns because both CGWindowList and
/// ScreenCaptureKit report the same WindowServer frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WindowCaptureIdentity {
    pid: i32,
    start_stamp: crate::ax::enablement::ProcessStartStamp,
    layer: i32,
    x: u64,
    y: u64,
    width: u64,
    height: u64,
}

type ProcessGeneration = (i32, crate::ax::enablement::ProcessStartStamp);

impl WindowCaptureIdentity {
    #[cfg(test)]
    fn new(pid: i32, layer: i32, x: f64, y: f64, width: f64, height: f64) -> Self {
        Self::with_stamp(pid, (1, 0), layer, x, y, width, height)
    }

    fn with_stamp(
        pid: i32,
        start_stamp: crate::ax::enablement::ProcessStartStamp,
        layer: i32,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    ) -> Self {
        Self {
            pid,
            start_stamp,
            layer,
            x: x.to_bits(),
            y: y.to_bits(),
            width: width.to_bits(),
            height: height.to_bits(),
        }
    }
}

fn current_window_capture_identity(window_id: u32) -> anyhow::Result<WindowCaptureIdentity> {
    let info = crate::windows::describe_window(window_id)
        .ok_or_else(|| anyhow::anyhow!("WindowServer no longer lists window id {window_id}"))?;
    let stamp = crate::ax::enablement::process_start_stamp(info.pid)
        .ok_or_else(|| generation_error(window_id))?;
    Ok(WindowCaptureIdentity::with_stamp(
        info.pid,
        stamp,
        info.layer,
        info.bounds.x,
        info.bounds.y,
        info.bounds.width,
        info.bounds.height,
    ))
}

pub(crate) const CAPTURE_GENERATION_MARKER: &str = "capture_generation_changed";

fn generation_error(window_id: u32) -> anyhow::Error {
    anyhow::anyhow!("{CAPTURE_GENERATION_MARKER}: window {window_id} process generation changed or is unreadable")
}

fn is_generation_error(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains(CAPTURE_GENERATION_MARKER)
}

fn check_generation(
    pinned: ProcessGeneration,
    identity: WindowCaptureIdentity,
    window_id: u32,
) -> anyhow::Result<()> {
    if (identity.pid, identity.start_stamp) != pinned {
        return Err(generation_error(window_id));
    }
    Ok(())
}

fn owner_generation(
    window_id: u32,
    pid: i32,
    lookup: impl FnOnce(i32) -> Option<crate::ax::enablement::ProcessStartStamp>,
) -> anyhow::Result<ProcessGeneration> {
    let stamp = lookup(pid).ok_or_else(|| generation_error(window_id))?;
    Ok((pid, stamp))
}

const WINDOW_PLAN_CACHE_TTL: Duration = Duration::from_secs(2);
const WINDOW_PLAN_CACHE_CAPACITY: usize = 32;
/// Keep native capture below the public observation deadline after the AX
/// walk's own 20-second bound. The shell fallback retains its prior behavior.
const WINDOW_CAPTURE_NATIVE_TIMEOUT: Duration = Duration::from_secs(3);

/// Permit at most one live ScreenCaptureKit worker. An Apple completion
/// callback can fail to fire; the worker that waits on it is then abandoned
/// when its caller times out, and keeps its thread until the callback comes.
/// Up to [`MAX_ABANDONED_CAPTURES`] abandoned workers are tolerated so one
/// stuck callback does not disable native capture for the life of the
/// driver (every later screenshot then failed while the AX tree still read).
/// Past that, captures are refused at once with [`CAPTURE_STALLED_MARKER`]
/// instead of leaking more blocked threads, so the host can restart the
/// driver.
struct NativeCaptureGate {
    state: Mutex<GateState>,
}

struct GateState {
    /// Workers whose thread has not returned, abandoned ones included.
    active: usize,
    /// Workers whose caller timed out and stopped waiting.
    abandoned: usize,
    /// Times a caller stopped waiting; never decremented.
    abandon_events: u64,
}

/// Abandoned capture workers tolerated before native capture is refused.
const MAX_ABANDONED_CAPTURES: usize = 2;

/// Text every refusal from a stalled native capture backend carries.
pub const CAPTURE_STALLED_MARKER: &str = "capture_backend_stalled";

/// Text every native capture that its caller stopped waiting for carries.
const CAPTURE_TIMED_OUT_MARKER: &str = "capture timed out after";

/// Whether a capture error means a native worker was left behind or capture
/// is already off. Capturing again at once would leave another worker, and
/// [`MAX_ABANDONED_CAPTURES`] of them turn native capture off for the process.
pub fn capture_left_a_worker_behind(reason: &str) -> bool {
    reason.contains(CAPTURE_TIMED_OUT_MARKER) || reason.contains(CAPTURE_STALLED_MARKER)
}

/// How many native capture workers have ever been abandoned, across the
/// ScreenCaptureKit and SkyLight gates. It only grows: a read that sees it
/// grow while its own capture ran may have left a worker behind, even when a
/// fallback then succeeded and an older abandoned worker finished meanwhile.
pub fn native_capture_abandon_events() -> u64 {
    native_capture_gate().abandon_events() + skylight_capture_gate().abandon_events()
}

const SLOT_RUNNING: u8 = 0;
const SLOT_FINISHED: u8 = 1;
const SLOT_ABANDONED: u8 = 2;

impl NativeCaptureGate {
    const fn new() -> Self {
        Self {
            state: Mutex::new(GateState {
                active: 0,
                abandoned: 0,
                abandon_events: 0,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn try_acquire(&'static self) -> Result<NativeCapturePermit, GateRefusal> {
        let mut state = self.lock();
        if state.abandoned >= MAX_ABANDONED_CAPTURES {
            return Err(GateRefusal::Stalled(state.abandoned));
        }
        if state.active > state.abandoned {
            return Err(GateRefusal::InFlight);
        }
        state.active += 1;
        Ok(NativeCapturePermit {
            gate: self,
            slot: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(SLOT_RUNNING)),
        })
    }

    /// The caller stopped waiting for the worker holding `slot`. A worker
    /// that already returned is not counted.
    fn abandon(&self, slot: &std::sync::atomic::AtomicU8) {
        let mut state = self.lock();
        if slot
            .compare_exchange(
                SLOT_RUNNING,
                SLOT_ABANDONED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            state.abandoned += 1;
            state.abandon_events += 1;
        }
    }

    #[cfg(test)]
    fn counts(&self) -> (usize, usize) {
        let state = self.lock();
        (state.active, state.abandoned)
    }

    fn abandon_events(&self) -> u64 {
        self.lock().abandon_events
    }
}

#[derive(Debug, PartialEq)]
enum GateRefusal {
    InFlight,
    Stalled(usize),
}

struct NativeCapturePermit {
    gate: &'static NativeCaptureGate,
    slot: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

impl Drop for NativeCapturePermit {
    fn drop(&mut self) {
        let mut state = self.gate.lock();
        let previous = self.slot.swap(SLOT_FINISHED, Ordering::AcqRel);
        state.active = state.active.saturating_sub(1);
        if previous == SLOT_ABANDONED {
            state.abandoned = state.abandoned.saturating_sub(1);
        }
    }
}

fn native_capture_gate() -> &'static NativeCaptureGate {
    static GATE: NativeCaptureGate = NativeCaptureGate::new();
    &GATE
}

fn run_native_capture_worker<T, F>(
    gate: &'static NativeCaptureGate,
    timeout: Duration,
    work: F,
) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
{
    let permit = gate.try_acquire().map_err(|refusal| match refusal {
        GateRefusal::InFlight => anyhow::anyhow!("ScreenCaptureKit capture already in flight"),
        GateRefusal::Stalled(count) => anyhow::anyhow!(
            "{CAPTURE_STALLED_MARKER}: {count} earlier native captures never completed, so \
             native capture is off for this driver process; restart the driver"
        ),
    })?;
    let slot = std::sync::Arc::clone(&permit.slot);
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("cua-sck-window-capture".into())
        .spawn(move || {
            let result = autoreleasepool(|_| work());
            drop(permit);
            let _ = sender.send(result);
        })
        .map_err(|error| anyhow::anyhow!("failed to start ScreenCaptureKit worker: {error}"))?;

    match receiver.recv_timeout(timeout) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            gate.abandon(&slot);
            anyhow::bail!(
                "ScreenCaptureKit {CAPTURE_TIMED_OUT_MARKER} {} ms",
                timeout.as_millis()
            )
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            anyhow::bail!("ScreenCaptureKit worker ended without a result")
        }
    }
}

fn window_plan_cache() -> &'static Mutex<TimedCache<u32, std::sync::Arc<WindowCapturePlan>>> {
    static CACHE: OnceLock<Mutex<TimedCache<u32, std::sync::Arc<WindowCapturePlan>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(TimedCache::new(
            WINDOW_PLAN_CACHE_TTL,
            WINDOW_PLAN_CACHE_CAPACITY,
        ))
    })
}

fn lock_window_plan_cache(
) -> std::sync::MutexGuard<'static, TimedCache<u32, std::sync::Arc<WindowCapturePlan>>> {
    window_plan_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Look up shareable content, build desktop-independent filter + pixel config.
/// Runs outside the cache lock.
fn build_window_capture_plan(
    window_id: u32,
    expected_identity: WindowCaptureIdentity,
) -> anyhow::Result<std::sync::Arc<WindowCapturePlan>> {
    use screencapturekit::prelude::{SCContentFilter, SCShareableContent};

    let content = SCShareableContent::get()
        .map_err(|e| anyhow::anyhow!("SCShareableContent::get failed: {e}"))?;

    let window = content
        .windows()
        .into_iter()
        .find(|w| w.window_id() == window_id)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "ScreenCaptureKit: window id {window_id} not found in shareable content \
                 (closed, not capturable, or no longer listed)"
            )
        })?;

    let frame = window.frame();
    let owner_pid = window
        .owning_application()
        .map(|application| application.process_id())
        .ok_or_else(|| {
            anyhow::anyhow!("ScreenCaptureKit: window id {window_id} has no owning application")
        })?;
    let (_, stamp) = owner_generation(
        window_id,
        owner_pid,
        crate::ax::enablement::process_start_stamp,
    )?;
    let actual_identity = WindowCaptureIdentity::with_stamp(
        owner_pid,
        stamp,
        window.window_layer(),
        frame.origin.x,
        frame.origin.y,
        frame.size.width,
        frame.size.height,
    );
    check_generation(
        (expected_identity.pid, expected_identity.start_stamp),
        actual_identity,
        window_id,
    )?;
    if actual_identity != expected_identity {
        anyhow::bail!(
            "ScreenCaptureKit: window id {window_id} changed identity while capture was prepared"
        );
    }

    // Desktop-independent window filter (captures only the specified window):
    // https://developer.apple.com/documentation/screencapturekit/sccontentfilter/init(desktopindependentwindow:)
    let filter = SCContentFilter::create().with_window(&window).build();

    // Pixel output size = content_rect * point_pixel_scale (macOS 14+ filter info).
    // https://docs.rs/screencapturekit/6.0.1/screencapturekit/
    let scale = f64::from(filter.point_pixel_scale());
    let (width_pts, height_pts) = {
        let rect = filter.content_rect();
        if content_rect_usable(rect) {
            (rect.size.width, rect.size.height)
        } else {
            (frame.size.width, frame.size.height)
        }
    };

    let out_w = rounded_pixel_dim(width_pts * scale, "width")?;
    let out_h = rounded_pixel_dim(height_pts * scale, "height")?;

    let config = window_capture_config(out_w, out_h);

    Ok(std::sync::Arc::new(WindowCapturePlan {
        filter,
        config,
        identity: expected_identity,
    }))
}

/// Output configuration for a single-window capture.
///
/// The hardware pointer stays out. ScreenCaptureKit draws it by default, and
/// with a desktop-independent window filter it grows the captured area to
/// take in a pointer that sits outside the window, then shrinks that larger
/// area into the configured `width`x`height`. The window then shows up scaled
/// (for example to 96.5%) and offset inside an image whose size still matches
/// its bounds, so the frame check passes with scale 1 and every pixel
/// coordinate read off it lands off target. `screencapture -l` and the
/// SkyLight path never include the pointer either.
fn window_capture_config(
    out_w: u32,
    out_h: u32,
) -> screencapturekit::prelude::SCStreamConfiguration {
    screencapturekit::prelude::SCStreamConfiguration::new()
        .with_width(out_w)
        .with_height(out_h)
        .with_shows_cursor(false)
}

/// Single-frame capture from an existing plan, kept as raw RGBA pixels.
///
/// https://developer.apple.com/documentation/screencapturekit/scscreenshotmanager
fn capture_window_from_plan(
    window_id: u32,
    plan: &WindowCapturePlan,
) -> anyhow::Result<CapturedImage> {
    use screencapturekit::screenshot_manager::SCScreenshotManager;

    let image = SCScreenshotManager::capture_image(&plan.filter, &plan.config).map_err(|e| {
        anyhow::anyhow!("SCScreenshotManager::capture_image failed for window {window_id}: {e}")
    })?;

    cgimage_to_rgba(&image, &format!("window {window_id}")).map(CapturedImage::Rgba)
}

/// Encode a ScreenCaptureKit `CGImage` as PNG after checking its geometry.
fn cgimage_to_png(
    image: &screencapturekit::screenshot_manager::CGImage,
    label: &str,
) -> anyhow::Result<Vec<u8>> {
    let frame = cgimage_to_rgba(image, label)?;
    cua_driver_core::image_utils::encode_rgba_to_png(&frame.rgba, frame.width, frame.height)
}

/// Read a ScreenCaptureKit `CGImage`'s RGBA pixels after checking its geometry.
fn cgimage_to_rgba(
    image: &screencapturekit::screenshot_manager::CGImage,
    label: &str,
) -> anyhow::Result<RgbaFrame> {
    let width = checked_image_dim(image.width(), "CGImage width")?;
    let height = checked_image_dim(image.height(), "CGImage height")?;
    let rgba = cgimage_premultiplied_rgba(image.as_ptr(), width, height, label)?;
    Ok(RgbaFrame {
        width,
        height,
        rgba,
    })
}

#[repr(C)]
struct VImageBuffer {
    data: *mut std::ffi::c_void,
    height: std::ffi::c_ulong,
    width: std::ffi::c_ulong,
    row_bytes: usize,
}

#[repr(C)]
struct VImageCgImageFormat {
    bits_per_component: u32,
    bits_per_pixel: u32,
    color_space: *const std::ffi::c_void,
    bitmap_info: u32,
    version: u32,
    decode: *const f64,
    rendering_intent: i32,
}

const KV_IMAGE_NO_ALLOCATE: u32 = 512;

#[link(name = "Accelerate", kind = "framework")]
extern "C" {
    fn vImageBuffer_InitWithCGImage(
        buffer: *mut VImageBuffer,
        format: *mut VImageCgImageFormat,
        background_color: *const f64,
        image: *const std::ffi::c_void,
        flags: u32,
    ) -> isize;
}

/// Convert a `CGImageRef` of any pixel layout to tightly packed premultiplied
/// RGBA8 in device RGB, through vImage.
///
/// Drawing the image into a bitmap context yields the same bytes, but
/// CoreGraphics then keeps its own copy of the pixels in a cache it expects
/// to be purgeable. On Apple silicon the allocator can place that copy in a
/// block the process freed earlier, which cannot be made purgeable, so every
/// large capture stays resident until the system runs short of memory.
fn cgimage_premultiplied_rgba(
    image: *const std::ffi::c_void,
    width: u32,
    height: u32,
    label: &str,
) -> anyhow::Result<Vec<u8>> {
    use core_graphics::base::kCGImageAlphaPremultipliedLast;
    use core_graphics::color_space::CGColorSpace;
    use foreign_types::ForeignType;

    let row_bytes = width as usize * 4;
    let mut rgba = vec![0u8; row_bytes * height as usize];
    let color_space = CGColorSpace::create_device_rgb();
    let mut format = VImageCgImageFormat {
        bits_per_component: 8,
        bits_per_pixel: 32,
        color_space: color_space.as_ptr().cast::<std::ffi::c_void>(),
        bitmap_info: kCGImageAlphaPremultipliedLast,
        version: 0,
        decode: std::ptr::null(),
        rendering_intent: 0,
    };
    let mut buffer = VImageBuffer {
        data: rgba.as_mut_ptr().cast::<std::ffi::c_void>(),
        height: std::ffi::c_ulong::from(height),
        width: std::ffi::c_ulong::from(width),
        row_bytes,
    };
    // SAFETY: `image` is a live CGImageRef of `width`x`height`, `buffer`
    // describes `rgba` exactly, and `KV_IMAGE_NO_ALLOCATE` makes vImage write
    // into it. `color_space` outlives the call.
    let status = unsafe {
        vImageBuffer_InitWithCGImage(
            &mut buffer,
            &mut format,
            std::ptr::null(),
            image,
            KV_IMAGE_NO_ALLOCATE,
        )
    };
    if status != 0 {
        anyhow::bail!("vImageBuffer_InitWithCGImage failed for {label} with status {status}");
    }
    Ok(rgba)
}

enum CaptureIdentityValidation {
    Matched(CapturedImage),
    Changed(WindowCaptureIdentity),
}

/// Do not release bytes until WindowServer confirms that the window still has
/// the identity the plan was built for. The injected form keeps the TOCTOU
/// contract deterministic and independently testable.
fn capture_then_validate_identity<C, I>(
    expected_identity: WindowCaptureIdentity,
    capture: C,
    current_identity: I,
) -> anyhow::Result<CaptureIdentityValidation>
where
    C: FnOnce() -> anyhow::Result<CapturedImage>,
    I: FnOnce() -> anyhow::Result<WindowCaptureIdentity>,
{
    let bytes = capture()?;
    let actual_identity = current_identity()?;
    if actual_identity == expected_identity {
        Ok(CaptureIdentityValidation::Matched(bytes))
    } else {
        Ok(CaptureIdentityValidation::Changed(actual_identity))
    }
}

fn capture_window_from_plan_validated(
    window_id: u32,
    plan: &WindowCapturePlan,
) -> anyhow::Result<CaptureIdentityValidation> {
    capture_then_validate_identity(
        plan.identity,
        || capture_window_from_plan(window_id, plan),
        || current_window_capture_identity(window_id),
    )
}

fn evict_window_capture_plan(window_id: u32, plan: &std::sync::Arc<WindowCapturePlan>) {
    let mut cache = lock_window_plan_cache();
    cache.remove_if(&window_id, |stored| same_cached_plan(stored, plan));
}

fn same_cached_plan<T>(stored: &std::sync::Arc<T>, plan: &std::sync::Arc<T>) -> bool {
    std::sync::Arc::ptr_eq(stored, plan)
}

fn retry_identity_generation<T>(
    window_id: u32,
    pinned: ProcessGeneration,
    actual: WindowCaptureIdentity,
    retry: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    check_generation(pinned, actual, window_id)?;
    retry()
}

fn should_rebuild_after_cached_error(error: &anyhow::Error) -> bool {
    !is_generation_error(error)
}

/// A successful capture discovered that the window mutated. Rebuild once for
/// the observed identity; a second mutation fails closed so stale bytes can
/// never escape and the shell compatibility path can take over.
fn retry_after_identity_change(
    window_id: u32,
    stale_plan: &std::sync::Arc<WindowCapturePlan>,
    actual_identity: WindowCaptureIdentity,
    pinned: ProcessGeneration,
) -> anyhow::Result<CapturedImage> {
    retry_identity_generation(window_id, pinned, actual_identity, || {
        evict_window_capture_plan(window_id, stale_plan);
        let rebuilt = build_window_capture_plan(window_id, actual_identity)?;
        {
            let mut cache = lock_window_plan_cache();
            cache.insert_if_absent_at(window_id, std::sync::Arc::clone(&rebuilt), Instant::now());
        }
        match capture_window_from_plan_validated(window_id, &rebuilt) {
            Ok(CaptureIdentityValidation::Matched(bytes)) => Ok(bytes),
            Ok(CaptureIdentityValidation::Changed(actual)) => {
                evict_window_capture_plan(window_id, &rebuilt);
                check_generation(pinned, actual, window_id)?;
                anyhow::bail!(
                    "ScreenCaptureKit: window id {window_id} changed identity again during retry"
                )
            }
            Err(error) => {
                evict_window_capture_plan(window_id, &rebuilt);
                Err(error)
            }
        }
    })
}

/// Native ScreenCaptureKit single-frame window capture (in-process PNG).
///
/// Uses a desktop-independent window filter and `SCScreenshotManager` —
/// see module docs for Apple + crate source URLs. No subprocess/temp/base64.
/// Warm hits reuse a bounded two-second filter/config plan cache.
fn screenshot_window_bytes_sck_inner(
    window_id: u32,
    pinned: ProcessGeneration,
) -> anyhow::Result<CapturedImage> {
    let identity = current_window_capture_identity(window_id)?;
    check_generation(pinned, identity, window_id)?;
    let cached = {
        let mut cache = lock_window_plan_cache();
        cache.get_cloned_at(&window_id, Instant::now())
    };

    if let Some(plan) = cached {
        if plan.identity != identity {
            let mut cache = lock_window_plan_cache();
            cache.remove_if(&window_id, |stored| same_cached_plan(stored, &plan));
        } else {
            match capture_window_from_plan_validated(window_id, &plan) {
                Ok(CaptureIdentityValidation::Matched(bytes)) => return Ok(bytes),
                Ok(CaptureIdentityValidation::Changed(actual_identity)) => {
                    return retry_after_identity_change(window_id, &plan, actual_identity, pinned);
                }
                Err(first_err) => {
                    // Drop only this Arc if it is still the cached value.
                    evict_window_capture_plan(window_id, &plan);

                    if !should_rebuild_after_cached_error(&first_err) {
                        return Err(first_err);
                    }
                    check_generation(
                        pinned,
                        current_window_capture_identity(window_id)?,
                        window_id,
                    )?;

                    let rebuilt = match build_window_capture_plan(window_id, identity) {
                        Ok(plan) => plan,
                        Err(build_err) => {
                            return Err(anyhow::anyhow!(
                                "ScreenCaptureKit window {window_id}: cached plan capture failed: \
                             {first_err:#}; rebuild failed: {build_err:#}"
                            ));
                        }
                    };

                    {
                        let mut cache = lock_window_plan_cache();
                        cache.insert_if_absent_at(
                            window_id,
                            std::sync::Arc::clone(&rebuilt),
                            Instant::now(),
                        );
                    }

                    match capture_window_from_plan_validated(window_id, &rebuilt) {
                        Ok(CaptureIdentityValidation::Matched(bytes)) => return Ok(bytes),
                        Ok(CaptureIdentityValidation::Changed(actual)) => {
                            evict_window_capture_plan(window_id, &rebuilt);
                            check_generation(pinned, actual, window_id)?;
                            return Err(anyhow::anyhow!(
                                "ScreenCaptureKit window {window_id}: cached plan capture failed: \
                             {first_err:#}; window changed identity during retry"
                            ));
                        }
                        Err(retry_err) => {
                            evict_window_capture_plan(window_id, &rebuilt);
                            return Err(anyhow::anyhow!(
                                "ScreenCaptureKit window {window_id}: cached plan capture failed: \
                             {first_err:#}; retry after rebuild failed: {retry_err:#}"
                            ));
                        }
                    }
                }
            }
        }
    }

    // Cache miss: build outside the lock, then insert, then capture.
    // Failed builds are never inserted. Capture failure returns as-is (no
    // pointless second rebuild) so the shell fallback can run.
    let plan = build_window_capture_plan(window_id, identity)?;
    {
        let mut cache = lock_window_plan_cache();
        cache.insert_if_absent_at(window_id, std::sync::Arc::clone(&plan), Instant::now());
    }
    match capture_window_from_plan_validated(window_id, &plan) {
        Ok(CaptureIdentityValidation::Matched(bytes)) => Ok(bytes),
        Ok(CaptureIdentityValidation::Changed(actual_identity)) => {
            retry_after_identity_change(window_id, &plan, actual_identity, pinned)
        }
        Err(error) => {
            evict_window_capture_plan(window_id, &plan);
            Err(error)
        }
    }
}

/// Bound the dependency's synchronous callback wrappers without permitting an
/// unbounded number of detached workers. Ownership of the gate permit and all
/// ScreenCaptureKit/CF objects stays on the worker until it really returns.
fn screenshot_window_bytes_sck(
    window_id: u32,
    budget: Duration,
    pinned: ProcessGeneration,
) -> anyhow::Result<CapturedImage> {
    run_native_capture_worker(native_capture_gate(), budget, move || {
        let result = screenshot_window_bytes_sck_inner(window_id, pinned);
        check_generation(
            pinned,
            current_window_capture_identity(window_id)?,
            window_id,
        )?;
        result
    })
    .map_err(|error| {
        anyhow::anyhow!(
            "ScreenCaptureKit capture failed for window {window_id}: {error:#}; \
             using shell fallback"
        )
    })
}

/// Capture a window by its `window_id` (CGWindowID).
/// Returns raw PNG bytes or an error.
///
/// Tries ScreenCaptureKit first; falls back to the `screencapture` CLI on
/// native error or empty output.
pub fn screenshot_window_bytes(window_id: u32) -> anyhow::Result<Vec<u8>> {
    screenshot_window_image(window_id)?.into_png()
}

/// Capture a window by its `window_id` (CGWindowID), keeping the raw pixels
/// when the backend has them so the caller resizes and encodes only once
/// ([`CapturedImage::encode`]). Same backends and fallbacks as
/// [`screenshot_window_bytes`].
pub fn screenshot_window_image(window_id: u32) -> anyhow::Result<CapturedImage> {
    refuse_without_direct_capture_consent()?;
    let identity = current_window_capture_identity(window_id)?;
    let pinned = (identity.pid, identity.start_stamp);
    let off_space = crate::windows::window_on_current_space_by_id(window_id) == Some(false);
    // One budget for the whole read: a backend that stalls spends it, and the
    // next one gets only what is left instead of a fresh timeout of its own.
    let deadline = Instant::now() + WINDOW_CAPTURE_NATIVE_TIMEOUT;
    let remaining = move || deadline.saturating_duration_since(Instant::now());
    capture_window_routed(
        (window_id, off_space, skylight_first_on_space()),
        Some(pinned),
        crate::ax::enablement::process_start_stamp,
        || current_window_capture_identity(window_id),
        |id| {
            capture_window_with_backends(
                id,
                |id| screenshot_window_bytes_sck(id, remaining(), pinned),
                |id| screenshot_window_bytes_shell(id, remaining()).map(CapturedImage::Png),
            )
        },
        |id| screenshot_window_bytes_skylight(id, remaining()),
        remaining,
    )
}

/// Whether a window on the current Space is captured with SkyLight first. It
/// is about twice as fast as ScreenCaptureKit (16.7 ms against 33 ms median on
/// a 760x584 window, the same pixels) and falls back to the public chain when
/// it fails or returns a blank image. `CUA_DRIVER_WINDOW_CAPTURE=public` keeps
/// the public chain first.
fn skylight_first_on_space() -> bool {
    std::env::var("CUA_DRIVER_WINDOW_CAPTURE").map_or(true, |value| value != "public")
}

/// What is wrong with a capture that nothing should accept: it has no data, or
/// every pixel is one value (a backend that returned a blank frame is worse
/// than one that failed). A PNG is decoded to tell; bytes that do not decode
/// are left to the frame validation that follows every capture.
fn capture_problem(image: &CapturedImage) -> Option<&'static str> {
    if image.is_empty() {
        return Some("empty bytes");
    }
    capture_is_blank(image).then_some("a blank frame")
}

/// Every pixel equal to the first, or every pixel fully transparent.
fn capture_is_blank(image: &CapturedImage) -> bool {
    fn uniform(rgba: &[u8]) -> bool {
        let mut pixels = rgba.chunks_exact(4);
        pixels.next().is_some_and(|first| {
            (first[3] == 0 && rgba.chunks_exact(4).all(|p| p[3] == 0))
                || pixels.all(|pixel| pixel == first)
        })
    }
    match image {
        CapturedImage::Rgba(frame) => uniform(&frame.rgba),
        CapturedImage::Png(bytes) => {
            image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
                .map(|decoded| uniform(decoded.to_rgba8().as_raw()))
                .unwrap_or(false)
        }
    }
}

/// Prefix of the error returned when every backend produced a blank frame or
/// a frame of a window that changed while it was captured, so a caller can
/// tell it from a backend that was unavailable.
pub const CAPTURE_REJECTED_MARKER: &str = "capture_rejected";

/// Whether `error` is a [`CAPTURE_REJECTED_MARKER`] failure.
pub fn capture_was_rejected(error: &str) -> bool {
    error.contains(CAPTURE_REJECTED_MARKER)
}

/// [`capture_window_with_space_route_within`] with an unlimited budget.
#[cfg(test)]
fn capture_window_with_space_route<P, S>(
    window_id: u32,
    off_space: bool,
    public: P,
    skylight: S,
) -> anyhow::Result<CapturedImage>
where
    P: FnOnce(u32) -> anyhow::Result<CapturedImage>,
    S: FnOnce(u32) -> anyhow::Result<CapturedImage>,
{
    capture_window_with_space_route_within(window_id, off_space, public, skylight, || Duration::MAX)
}

/// Route a window capture by Space.
///
/// Off the current Space, the public backends return nothing useful, so the
/// SkyLight capture goes first and the public chain is the fallback. On the
/// current Space the public chain goes first and SkyLight is the last resort.
/// When everything fails the error keeps every backend's context.
#[cfg(test)]
fn capture_window_with_space_route_within<P, S, R>(
    window_id: u32,
    off_space: bool,
    public: P,
    skylight: S,
    remaining: R,
) -> anyhow::Result<CapturedImage>
where
    P: FnOnce(u32) -> anyhow::Result<CapturedImage>,
    S: FnOnce(u32) -> anyhow::Result<CapturedImage>,
    R: Fn() -> Duration,
{
    capture_window_routed(
        (window_id, off_space, false),
        None,
        |_| None,
        || Ok(WindowCaptureIdentity::new(10, 0, 1.0, 2.0, 800.0, 600.0)),
        public,
        skylight,
        remaining,
    )
}

/// The routed capture. On the current Space with `skylight_first`, SkyLight is
/// tried first and its answer is used unless it failed or is blank.
fn capture_window_routed<P, S, R, I, G>(
    route: (u32, bool, bool),
    pinned_generation: Option<ProcessGeneration>,
    generation: G,
    identity: I,
    public: P,
    skylight: S,
    remaining: R,
) -> anyhow::Result<CapturedImage>
where
    P: FnOnce(u32) -> anyhow::Result<CapturedImage>,
    S: FnOnce(u32) -> anyhow::Result<CapturedImage>,
    R: Fn() -> Duration,
    I: Fn() -> anyhow::Result<WindowCaptureIdentity>,
    G: Fn(i32) -> Option<crate::ax::enablement::ProcessStartStamp>,
{
    let (window_id, off_space, skylight_first) = route;
    // A second backend needs at least this much time to be worth starting.
    const MIN_BACKEND_BUDGET: Duration = Duration::from_millis(100);
    let spent = |next: &str| {
        format!(
            "{next} capture not tried: the {} ms capture budget was spent",
            WINDOW_CAPTURE_NATIVE_TIMEOUT.as_millis()
        )
    };
    // Every capture, whatever backend made it, must be of the window the
    // caller named (its owner, layer and bounds did not change while it was
    // captured) and must not be empty or blank.
    fn accepted<I, F, G>(
        window_id: u32,
        label: &str,
        pinned: Option<ProcessGeneration>,
        generation: &G,
        identity: &I,
        capture: F,
    ) -> anyhow::Result<CapturedImage>
    where
        I: Fn() -> anyhow::Result<WindowCaptureIdentity>,
        F: FnOnce(u32) -> anyhow::Result<CapturedImage>,
        G: Fn(i32) -> Option<crate::ax::enablement::ProcessStartStamp>,
    {
        let read = || -> anyhow::Result<WindowCaptureIdentity> {
            // An unreadable start stamp already arrives as a generation
            // error; a window that left the list keeps its own message.
            let observed = identity()?;
            if let Some(pinned) = pinned {
                check_generation(pinned, observed, window_id)?;
                if generation(observed.pid) != Some(pinned.1) {
                    return Err(generation_error(window_id));
                }
            }
            Ok(observed)
        };
        let before = read()?;
        let image = capture(window_id);
        let after = read()?;
        let image = image?;
        if before != after {
            anyhow::bail!(
                "{CAPTURE_REJECTED_MARKER}: window {window_id} changed identity (owner, layer or                  bounds) while {label} captured it"
            );
        }
        match capture_problem(&image) {
            None => Ok(image),
            Some(problem) => anyhow::bail!(
                "{CAPTURE_REJECTED_MARKER}: {label} capture of window {window_id} was {problem}"
            ),
        }
    }
    let mut skylight = Some(skylight);
    let mut public = Some(public);
    let mut skylight_capture = || {
        let capture = skylight.take().expect("SkyLight is asked once");
        accepted(
            window_id,
            "SkyLight",
            pinned_generation,
            &generation,
            &identity,
            capture,
        )
    };
    let mut public_capture = || {
        let capture = public.take().expect("the public chain is asked once");
        accepted(
            window_id,
            "the public chain",
            pinned_generation,
            &generation,
            &identity,
            capture,
        )
    };
    if off_space {
        let skylight_err = match skylight_capture() {
            Ok(image) => return Ok(image),
            Err(error) if is_generation_error(&error) => return Err(error),
            Err(error) => error,
        };
        if remaining() < MIN_BACKEND_BUDGET {
            return Err(anyhow::anyhow!(
                "window {window_id} is on another Space; SkyLight capture: {skylight_err:#}; {}",
                spent("public")
            ));
        }
        return public_capture().map_err(|public_err| {
            anyhow::anyhow!(
                "window {window_id} is on another Space; SkyLight capture: {skylight_err:#}; \
                 {public_err:#}"
            )
        });
    }
    if skylight_first {
        let skylight_err = match skylight_capture() {
            Ok(image) => return Ok(image),
            Err(error) if is_generation_error(&error) => return Err(error),
            Err(error) => error,
        };
        // Failed, empty, blank or of another window: the public chain answers,
        // and SkyLight is not asked again.
        return public_capture()
            .map_err(|public_err| anyhow::anyhow!("{skylight_err:#}; {public_err:#}"));
    }
    match public_capture() {
        Ok(image) => Ok(image),
        Err(public_err) if is_generation_error(&public_err) => Err(public_err),
        Err(public_err) if remaining() < MIN_BACKEND_BUDGET => {
            Err(anyhow::anyhow!("{public_err:#}; {}", spent("SkyLight")))
        }
        Err(public_err) => skylight_capture()
            .map_err(|skylight_err| anyhow::anyhow!("{public_err:#}; {skylight_err:#}")),
    }
}

/// Off-Space capture through `SLSHWCaptureWindowList` (see module docs).
fn screenshot_window_bytes_skylight(
    window_id: u32,
    budget: Duration,
) -> anyhow::Result<CapturedImage> {
    // Bounded like the ScreenCaptureKit path: a WindowServer call that does
    // not return must not hold a screenshot past the observation deadline.
    run_native_capture_worker(skylight_capture_gate(), budget, move || {
        let image = crate::input::skylight::hw_capture_window(window_id).ok_or_else(|| {
            anyhow::anyhow!("SLSHWCaptureWindowList returned no image for window {window_id}")
        })?;
        core_cgimage_to_rgba(&image, &format!("window {window_id}")).map(CapturedImage::Rgba)
    })
}

fn skylight_capture_gate() -> &'static NativeCaptureGate {
    static GATE: NativeCaptureGate = NativeCaptureGate::new();
    &GATE
}

/// Read a CoreGraphics image of any pixel layout as straight-alpha RGBA8.
/// Fails on a fully transparent image, which is what WindowServer hands back
/// for a window with no backing store.
fn core_cgimage_to_rgba(
    image: &core_graphics::image::CGImage,
    label: &str,
) -> anyhow::Result<RgbaFrame> {
    use foreign_types::ForeignType;

    let width = checked_image_dim(image.width(), "CGImage width")?;
    let height = checked_image_dim(image.height(), "CGImage height")?;
    let mut rgba = cgimage_premultiplied_rgba(
        image.as_ptr().cast::<std::ffi::c_void>(),
        width,
        height,
        label,
    )?;
    if !unpremultiply_rgba(&mut rgba) {
        anyhow::bail!("capture of {label} is fully transparent (no window content)");
    }
    Ok(RgbaFrame {
        width,
        height,
        rgba,
    })
}

/// Convert premultiplied RGBA8 to straight alpha in place. Returns whether
/// any pixel is visible (alpha > 0).
fn unpremultiply_rgba(rgba: &mut [u8]) -> bool {
    let mut visible = false;
    for pixel in rgba.chunks_exact_mut(4) {
        let alpha = u16::from(pixel[3]);
        if alpha == 0 {
            continue;
        }
        visible = true;
        if alpha < 255 {
            for channel in &mut pixel[..3] {
                *channel = ((u16::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
    visible
}

/// The system screenshot tool, by absolute path so an inherited `PATH` cannot
/// pick another program.
const SCREENCAPTURE: &str = "/usr/sbin/screencapture";

/// `1` keeps the driver from starting `screencapture`, `0` allows it. Unset, an
/// embedded driver keeps it off and a standalone one allows it.
pub const DISABLE_SCREENCAPTURE_ENV: &str = "CUA_DRIVER_DISABLE_SCREENCAPTURE";

/// An embedded host cannot always pass the variable (an SDK whose environment
/// allowlist predates it drops it), and the tool's privacy prompts and
/// temporary capture files land under the host's identity, so embedded
/// drivers keep it off unless the host explicitly allows it.
fn screencapture_disabled_by(value: Option<&std::ffi::OsStr>, embedded: bool) -> bool {
    match value.and_then(std::ffi::OsStr::to_str) {
        Some("1") => true,
        Some("0") => false,
        _ => embedded,
    }
}

fn screencapture_disabled() -> bool {
    screencapture_disabled_by(
        std::env::var_os(DISABLE_SCREENCAPTURE_ENV).as_deref(),
        host_owned_runtime(),
    )
}

/// Set once for the life of a runtime a host app owns without `--embedded`:
/// the SDK's private worker, whose cleared environment has no embedded marker.
static HOST_OWNED_RUNTIME: AtomicBool = AtomicBool::new(false);

/// Gives this process the embedded default for `screencapture` (off unless the
/// host sets `CUA_DRIVER_DISABLE_SCREENCAPTURE=0`), without the rest of
/// embedded mode.
pub fn treat_as_host_owned() {
    HOST_OWNED_RUNTIME.store(true, Ordering::Relaxed);
}

fn host_owned_runtime() -> bool {
    cua_driver_core::embedded_mode() || HOST_OWNED_RUNTIME.load(Ordering::Relaxed)
}

/// The command for `screencapture`, or an error when it is off.
fn screencapture_command(disabled: bool) -> anyhow::Result<Command> {
    if disabled {
        anyhow::bail!(
            "screencapture is off for this driver (embedded hosts by default, or \
             {DISABLE_SCREENCAPTURE_ENV}=1)"
        );
    }
    Ok(Command::new(SCREENCAPTURE))
}
/// Capture a window by its `window_id` (CGWindowID).
/// Returns (base64-encoded PNG, width, height) or an error.
pub fn screenshot_window(window_id: u32) -> anyhow::Result<(String, u32, u32)> {
    let bytes = screenshot_window_bytes(window_id)?;
    let (w, h) = png_dimensions(&bytes)?;
    let b64 = BASE64.encode(&bytes);
    Ok((b64, w, h))
}

/// Capture the full main display.
/// Returns raw PNG bytes or an error.
pub fn screenshot_display_bytes() -> anyhow::Result<Vec<u8>> {
    refuse_without_direct_capture_consent()?;
    display_capture_with(
        screencapture_disabled(),
        screenshot_display_bytes_tool,
        || {
            run_native_capture_worker(
                display_capture_gate(),
                DISPLAY_CAPTURE_NATIVE_TIMEOUT,
                || screenshot_main_display_sck(None),
            )
        },
    )
}

/// Picks how to capture the whole display: `screencapture`, or ScreenCaptureKit
/// when the host turned the tool off.
fn display_capture_with<T, N>(disabled: bool, tool: T, native: N) -> anyhow::Result<Vec<u8>>
where
    T: FnOnce() -> anyhow::Result<Vec<u8>>,
    N: FnOnce() -> anyhow::Result<Vec<u8>>,
{
    if disabled {
        native()
    } else {
        tool()
    }
}

fn screenshot_display_bytes_tool() -> anyhow::Result<Vec<u8>> {
    let capture = SecureCapturePath::new("display.png")?;
    let tmp_path = capture.file.to_string_lossy().into_owned();

    let output = screencapture_command(false)?
        .args(["-x", &tmp_path])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if stderr.is_empty() {
            anyhow::bail!(
                "screencapture failed for main display with status {}",
                output.status
            );
        }
        anyhow::bail!(
            "screencapture failed for main display with status {}: {stderr}",
            output.status
        );
    }

    let bytes = std::fs::read(&capture.file)?;

    if bytes.is_empty() {
        anyhow::bail!("screencapture produced empty output for main display");
    }
    Ok(bytes)
}

/// Name reported in `agent_overlay_capture.method` for the macOS mechanism.
pub const OVERLAY_EXCLUSION_METHOD: &str = "screencapturekit_excluding_windows";

/// Reported when the overlay window is also marked as not shared, so the
/// window server leaves it out of captures on its own.
pub const OVERLAY_SHARING_NONE_EXCLUSION_METHOD: &str =
    "window_sharing_none+screencapturekit_excluding_windows";

fn overlay_exclusion_method(mode: crate::cursor::overlay::OverlaySharingMode) -> &'static str {
    match mode {
        crate::cursor::overlay::OverlaySharingMode::None => OVERLAY_SHARING_NONE_EXCLUSION_METHOD,
        crate::cursor::overlay::OverlaySharingMode::ReadOnly => OVERLAY_EXCLUSION_METHOD,
    }
}

/// Whether an overlay window that ScreenCaptureKit does not list is out of the
/// capture anyway: true for a window marked as not shared, which capture
/// lists may omit. A shared window missing from the list is an error.
pub(crate) fn unlisted_overlay_is_excluded(
    mode: crate::cursor::overlay::OverlaySharingMode,
) -> bool {
    mode == crate::cursor::overlay::OverlaySharingMode::None
}

/// Display captures run on their own single ScreenCaptureKit worker so a
/// window capture in flight never forces the agent's desktop capture onto the
/// fallback that cannot exclude the overlay.
const DISPLAY_CAPTURE_NATIVE_TIMEOUT: Duration = Duration::from_secs(5);

fn display_capture_gate() -> &'static NativeCaptureGate {
    static GATE: NativeCaptureGate = NativeCaptureGate::new();
    &GATE
}

/// macOS adapter of `cursor_overlay::capture_exclusion`: nothing is hidden on
/// screen; the capture itself leaves the overlay window out through a
/// ScreenCaptureKit display filter, so the cursor never flickers for the user
/// and external recorders keep seeing it.
struct OverlayExcluder;

impl cursor_overlay::capture_exclusion::OverlayCaptureExcluder for OverlayExcluder {
    type Hidden = u32;

    fn exclude(&self) -> cursor_overlay::capture_exclusion::ExclusionStart<u32> {
        use cursor_overlay::capture_exclusion::ExclusionStart;
        match crate::cursor::overlay::overlay_window_id() {
            Some(window_id) if crate::cursor::overlay::overlay_may_show_pixels() => {
                ExclusionStart::Excluded {
                    method: overlay_exclusion_method(crate::cursor::overlay::sharing_mode()),
                    hidden: window_id,
                }
            }
            // No overlay window, or nothing painted in it: the plain display
            // capture has no overlay pixels to leave out.
            _ => ExclusionStart::NotPresent,
        }
    }

    fn restore(&self, _window_id: u32) {}
}

/// Typed refusal code emitted when ScreenCaptureKit fails while compositor
/// masking (`allowed_pids`, security-vault exclusions, or overlay exclusion)
/// is active and unmasked fallback is refused.
pub const CAPTURE_MASKING_UNAVAILABLE: &str = "capture_masking_unavailable";

/// ScreenCaptureKit display capture failed while compositor masking is
/// required; falling back to unmasked `/usr/sbin/screencapture` is refused.
#[derive(Debug, thiserror::Error)]
#[error("{CAPTURE_MASKING_UNAVAILABLE}: {detail}")]
pub struct CaptureMaskingUnavailable {
    pub detail: String,
}

fn wrap_masking_unavailable(error: anyhow::Error) -> anyhow::Error {
    if error.is::<crate::display_awake::DisplayAsleep>()
        || error
            .chain()
            .any(|cause| cause.is::<CaptureMaskingUnavailable>())
    {
        return error;
    }
    anyhow::Error::new(CaptureMaskingUnavailable {
        detail: format!(
            "ScreenCaptureKit display capture failed while compositor masking is required; \
             refusing unmasked screencapture fallback: {error:#}"
        ),
    })
}

fn capture_display_with_policy_and_fallback<S, F>(
    policy: &DisplayMaskPolicy,
    sck_capture: S,
    unmasked_fallback: F,
) -> anyhow::Result<(Vec<u8>, cursor_overlay::capture_exclusion::ResidualCheck)>
where
    S: FnOnce(&DisplayMaskPolicy) -> anyhow::Result<Vec<u8>>,
    F: FnOnce() -> anyhow::Result<Vec<u8>>,
{
    use cursor_overlay::capture_exclusion::ResidualCheck;
    match sck_capture(policy) {
        Ok(bytes) => Ok((bytes, ResidualCheck::Clean)),
        Err(error) => {
            if policy.requires_compositor_masking() {
                tracing::warn!(
                    "ScreenCaptureKit display capture failed while compositor masking is required; \
                     refusing unmasked screencapture fallback: {error:#}"
                );
                return Err(wrap_masking_unavailable(error));
            }
            tracing::warn!("ScreenCaptureKit display capture failed: {error:#}");
            Ok((unmasked_fallback()?, ResidualCheck::Clean))
        }
    }
}

/// Capture the main display for the agent with the Driver's cursor overlay and
/// default security/vault windows left out at the compositor level, and report
/// how that went.
///
/// Fails closed (`capture_masking_unavailable`) if ScreenCaptureKit cannot
/// capture while security, session-PID, or overlay masking is required, rather
/// than falling back to unmasked `/usr/sbin/screencapture`.
pub fn screenshot_display_bytes_excluding_overlay() -> anyhow::Result<(
    Vec<u8>,
    cursor_overlay::capture_exclusion::AgentOverlayCapture,
)> {
    screenshot_display_bytes_excluding_overlay_with_allowed_pids(None)
}

/// Capture the main display excluding the Driver's cursor overlay, default
/// security/vault bundles, and (when `allowed_pids` is `Some`) any window
/// owned by a PID outside `allowed_pids`.
///
/// Security-vault bundle exclusions remain unconditionally active even if a
/// vault PID is present in `allowed_pids`. Fails closed with
/// [`CaptureMaskingUnavailable`] if ScreenCaptureKit fails.
pub fn screenshot_display_bytes_excluding_overlay_with_allowed_pids(
    allowed_pids: Option<std::collections::HashSet<i32>>,
) -> anyhow::Result<(
    Vec<u8>,
    cursor_overlay::capture_exclusion::AgentOverlayCapture,
)> {
    use cursor_overlay::capture_exclusion::capture_excluding_overlays;
    refuse_without_direct_capture_consent()?;
    crate::display_awake::wake_for_capture()?;
    capture_excluding_overlays(&OverlayExcluder, |overlay| {
        let mut policy = DisplayMaskPolicy::default_security();
        if let Some(pids) = allowed_pids.clone() {
            policy = policy.with_allowed_pids(pids);
        }
        if let Some(&overlay_window_id) = overlay {
            policy = policy.with_overlay_window_id(overlay_window_id);
        }
        capture_display_with_policy_and_fallback(
            &policy,
            screenshot_display_bytes_with_policy,
            screenshot_display_bytes,
        )
    })
}

/// Default macOS security, credential-prompt, and password-vault bundle IDs
/// excluded from display captures at the OS compositor level via
/// `SCContentFilter(display:excludingWindows:)`.
pub const DEFAULT_EXCLUDED_SECURITY_BUNDLE_IDS: &[&str] = &[
    "com.apple.Passwords",
    "com.apple.keychainaccess",
    "com.apple.SecurityAgent",
    "com.apple.LocalAuthentication.UIAgent",
    "com.apple.LocalAuthenticationRemoteService",
    "com.1password.1password",
    "com.agilebits.onepassword7",
    "com.bitwarden.desktop",
    "org.keepassxc.keepassxc",
];

/// Compositor-level exclusion policy applied when building a ScreenCaptureKit
/// display filter (`SCContentFilter::with_excluding_windows`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DisplayMaskPolicy {
    pub overlay_window_ids: Vec<u32>,
    /// When `None`, only overlay and denied security/vault bundles are excluded.
    /// When `Some(set)`, windows owned by PIDs outside `set` are also excluded
    /// at the compositor level.
    pub allowed_pids: Option<std::collections::HashSet<i32>>,
    pub excluded_bundle_ids: Vec<String>,
}

impl DisplayMaskPolicy {
    /// Policy that excludes standard macOS security prompts and password vaults.
    pub fn default_security() -> Self {
        Self {
            overlay_window_ids: Vec::new(),
            allowed_pids: None,
            excluded_bundle_ids: DEFAULT_EXCLUDED_SECURITY_BUNDLE_IDS
                .iter()
                .map(|id| (*id).to_owned())
                .collect(),
        }
    }

    pub fn with_overlay_window_id(mut self, window_id: u32) -> Self {
        if !self.overlay_window_ids.contains(&window_id) {
            self.overlay_window_ids.push(window_id);
        }
        self
    }

    pub fn with_allowed_pids(mut self, pids: impl IntoIterator<Item = i32>) -> Self {
        self.allowed_pids = Some(pids.into_iter().collect());
        self
    }

    /// Whether this policy excludes any overlay, security/vault bundle, or
    /// unapproved PID at the compositor level and therefore cannot safely fall
    /// back to unmasked `/usr/sbin/screencapture`.
    pub fn requires_compositor_masking(&self) -> bool {
        !self.overlay_window_ids.is_empty()
            || !self.excluded_bundle_ids.is_empty()
            || self.allowed_pids.is_some()
    }
}

/// Pure selector: given `(window_id, pid, bundle_id)` entries from
/// `SCShareableContent`, returns the deduplicated list of window IDs to mask
/// out in `SCContentFilter(display:excludingWindows:)`.
pub fn select_compositor_excluded_window_ids<'a, I>(
    windows: I,
    policy: &DisplayMaskPolicy,
) -> Vec<u32>
where
    I: IntoIterator<Item = (u32, i32, Option<&'a str>)>,
{
    let mut seen = std::collections::HashSet::new();
    let mut excluded = Vec::new();
    for (wid, pid, bundle_id) in windows {
        let is_overlay = policy.overlay_window_ids.contains(&wid);
        let is_denied_bundle = bundle_id.is_some_and(|b| {
            policy
                .excluded_bundle_ids
                .iter()
                .any(|deny| deny.eq_ignore_ascii_case(b))
        });
        let is_unapproved_pid = policy
            .allowed_pids
            .as_ref()
            .is_some_and(|allow| !allow.contains(&pid));
        if (is_overlay || is_denied_bundle || is_unapproved_pid) && seen.insert(wid) {
            excluded.push(wid);
        }
    }
    excluded
}

/// Capture the main display through ScreenCaptureKit using an explicit
/// [`DisplayMaskPolicy`] to exclude overlay, security-vault, and unapproved
/// windows at the compositor level.
pub fn screenshot_display_bytes_with_policy(policy: &DisplayMaskPolicy) -> anyhow::Result<Vec<u8>> {
    refuse_without_direct_capture_consent()?;
    let requires_masking = policy.requires_compositor_masking();
    let policy = policy.clone();
    let result = run_native_capture_worker(
        display_capture_gate(),
        DISPLAY_CAPTURE_NATIVE_TIMEOUT,
        move || screenshot_main_display_sck_with_policy(&policy),
    );
    match result {
        Ok(bytes) => Ok(bytes),
        Err(error) if requires_masking => Err(wrap_masking_unavailable(error)),
        Err(error) => Err(error),
    }
}

/// Main display at native pixel size through a ScreenCaptureKit display
/// filter, excluding `excluded_window_id` (if any) plus default security/vault
/// bundles. Requires macOS 14 for `SCScreenshotManager`.
///
/// `SCScreenshotManager.captureImage(in:)` would skip the shareable-content
/// query, but macOS keeps the `CGImage` and `IOSurface` of every call alive
/// for the life of the process.
fn screenshot_main_display_sck(excluded_window_id: Option<u32>) -> anyhow::Result<Vec<u8>> {
    let mut policy = DisplayMaskPolicy::default_security();
    if let Some(wid) = excluded_window_id {
        policy = policy.with_overlay_window_id(wid);
    }
    screenshot_main_display_sck_with_policy(&policy)
}

fn screenshot_main_display_sck_with_policy(policy: &DisplayMaskPolicy) -> anyhow::Result<Vec<u8>> {
    use core_graphics::display::CGMainDisplayID;
    use screencapturekit::prelude::{SCContentFilter, SCShareableContent, SCStreamConfiguration};
    use screencapturekit::screenshot_manager::SCScreenshotManager;

    let content = SCShareableContent::get()
        .map_err(|e| anyhow::anyhow!("SCShareableContent::get failed: {e}"))?;
    // SAFETY: CGMainDisplayID takes no arguments and only reads WindowServer state.
    let main_display_id = unsafe { CGMainDisplayID() };
    let display = content
        .displays()
        .into_iter()
        .find(|display| display.display_id() == main_display_id)
        .ok_or_else(|| {
            anyhow::anyhow!("ScreenCaptureKit does not list the main display {main_display_id}")
        })?;
    let windows = content.windows();
    let window_meta: Vec<(u32, i32, Option<String>)> = windows
        .iter()
        .map(|window| {
            let app = window.owning_application();
            let pid = app.as_ref().map(|a| a.process_id()).unwrap_or(0);
            let bundle = app.map(|a| a.bundle_identifier()).filter(|b| !b.is_empty());
            (window.window_id(), pid, bundle)
        })
        .collect();

    for &overlay_wid in &policy.overlay_window_ids {
        let listed = window_meta.iter().any(|(wid, _, _)| *wid == overlay_wid);
        if !listed && !unlisted_overlay_is_excluded(crate::cursor::overlay::sharing_mode()) {
            anyhow::bail!("ScreenCaptureKit does not list the overlay window {overlay_wid}");
        }
    }

    let excluded_ids: std::collections::HashSet<u32> = select_compositor_excluded_window_ids(
        window_meta
            .iter()
            .map(|(wid, pid, bundle)| (*wid, *pid, bundle.as_deref())),
        policy,
    )
    .into_iter()
    .collect();
    let excluded: Vec<_> = windows
        .iter()
        .filter(|window| excluded_ids.contains(&window.window_id()))
        .collect();

    let mut filter = SCContentFilter::create()
        .with_display(&display)
        .with_excluding_windows(&excluded)
        .build();
    // `screencapture` includes the menu bar; keep the same image.
    filter.set_include_menu_bar(true);

    let scale = f64::from(filter.point_pixel_scale());
    let rect = filter.content_rect();
    let (width_pts, height_pts) = if content_rect_usable(rect) {
        (rect.size.width, rect.size.height)
    } else {
        let frame = display.frame();
        (frame.size.width, frame.size.height)
    };
    let config = SCStreamConfiguration::new()
        .with_width(rounded_pixel_dim(width_pts * scale, "width")?)
        .with_height(rounded_pixel_dim(height_pts * scale, "height")?)
        // `screencapture -x` leaves the hardware pointer out too.
        .with_shows_cursor(false);

    let image = SCScreenshotManager::capture_image(&filter, &config)
        .map_err(|e| anyhow::anyhow!("SCScreenshotManager::capture_image failed: {e}"))?;
    cgimage_to_png(&image, "main display")
}

/// Skip an implicit capture that would make macOS show its one-time
/// direct-capture consent over the user's window (CUA-1792).
fn refuse_without_direct_capture_consent() -> anyhow::Result<()> {
    match crate::capture_consent::capture_blocked_reason() {
        Some(reason) => Err(anyhow::anyhow!(reason)),
        None => Ok(()),
    }
}

/// Take one tiny frame of the main display through ScreenCaptureKit.
///
/// Listing shareable content does not make macOS ask for its direct-capture
/// consent; the first real capture does. The explicit grant flow calls this so
/// the consent appears there, while the user expects system prompts, and not
/// later over their window. Returns whether the frame came back.
pub fn capture_probe_frame() -> bool {
    use screencapturekit::prelude::{SCContentFilter, SCShareableContent, SCStreamConfiguration};
    use screencapturekit::screenshot_manager::SCScreenshotManager;

    if crate::display_awake::wake_for_capture().is_err() {
        return false;
    }
    let Ok(content) = SCShareableContent::get() else {
        return false;
    };
    let Some(display) = content.displays().into_iter().next() else {
        return false;
    };
    let filter = SCContentFilter::create()
        .with_display(&display)
        .with_excluding_windows(&[])
        .build();
    let config = SCStreamConfiguration::new()
        .with_width(16)
        .with_height(16)
        .with_shows_cursor(false);
    SCScreenshotManager::capture_image(&filter, &config).is_ok()
}

/// Capture the main display and return (base64-encoded PNG, width, height).
pub fn screenshot_display() -> anyhow::Result<(String, u32, u32)> {
    let bytes = screenshot_display_bytes()?;
    let (w, h) = png_dimensions(&bytes)?;
    let b64 = BASE64.encode(&bytes);
    Ok((b64, w, h))
}

// PNG/JPEG/resize/crosshair helpers — re-exports of the shared
// `cua_driver_core::image_utils` module. The previous file-local copies were
// near-identical to the Windows and Linux versions; the dedup-audit
// (2026-05) moved them all to one place. See
// `CUA_DRIVER_RS_DEDUP_AUDIT.md` for the audit trail.

/// Convert raw PNG bytes to JPEG at the given quality (1-95).
pub fn png_bytes_to_jpeg(png_bytes: &[u8], quality: u8) -> anyhow::Result<Vec<u8>> {
    cua_driver_core::image_utils::png_bytes_to_jpeg(png_bytes, quality)
}

/// Downscale `png_bytes` so neither dimension exceeds `max_dim`.
/// If `max_dim == 0` or the image already fits, returns the original
/// bytes unchanged.
pub fn resize_png_if_needed(png_bytes: &[u8], max_dim: u32) -> anyhow::Result<Vec<u8>> {
    cua_driver_core::image_utils::resize_png_if_needed(png_bytes, max_dim)
}

/// Draw a red crosshair at pixel (cx, cy) on a PNG image and write to
/// `path`. Used by `click`'s `debug_image_out` param to verify
/// coordinate spaces. The crosshair uses top-left-origin coords
/// matching the click tool's convention.
pub fn write_crosshair_png(png_bytes: &[u8], cx: f64, cy: f64, path: &str) -> anyhow::Result<()> {
    cua_driver_core::image_utils::write_crosshair_png(png_bytes, cx, cy, path)
}

/// Draw a red crosshair at pixel (cx, cy) on a PNG image and return the
/// modified PNG bytes. Used by recording's click-marker callback to
/// produce click.png.
pub fn crosshair_png_bytes(png_bytes: &[u8], cx: f64, cy: f64) -> anyhow::Result<Vec<u8>> {
    cua_driver_core::image_utils::crosshair_png_bytes(png_bytes, cx, cy)
}

/// Parse width and height from a PNG file's IHDR chunk.
pub fn png_dimensions(data: &[u8]) -> anyhow::Result<(u32, u32)> {
    cua_driver_core::image_utils::png_dimensions(data)
}

#[cfg(test)]
mod process_identity_tests {
    use super::*;
    use std::cell::Cell;

    const MARKER: &str = "capture_generation_changed";

    fn identity(pid: i32) -> WindowCaptureIdentity {
        WindowCaptureIdentity::new(pid, 0, 1.0, 2.0, 8.0, 6.0)
    }

    fn image() -> CapturedImage {
        CapturedImage::Png(vec![1, 2, 3])
    }

    #[test]
    fn a_replacement_between_backends_is_terminal() {
        let reads = Cell::new(0);
        let public_calls = Cell::new(0);
        let error = capture_window_routed(
            (7, false, true),
            Some((10, (1, 0))),
            |_| Some((1, 0)),
            || {
                reads.set(reads.get() + 1);
                Ok(identity(if reads.get() == 1 { 10 } else { 11 }))
            },
            |_| {
                public_calls.set(public_calls.get() + 1);
                Ok(image())
            },
            |_| Ok(image()),
            || Duration::MAX,
        )
        .expect_err("replacement must be terminal");
        assert!(format!("{error:#}").contains(MARKER));
        assert_eq!(public_calls.get(), 0);
    }

    #[test]
    fn a_recycled_pid_with_the_same_frame_discards_the_image() {
        let reads = Cell::new(0);
        let error = capture_window_routed(
            (7, false, true),
            Some((10, (1, 0))),
            |_| {
                reads.set(reads.get() + 1);
                Some((if reads.get() == 1 { 1 } else { 2 }, 0))
            },
            || Ok(identity(10)),
            |_| Ok(image()),
            |_| Ok(image()),
            || Duration::MAX,
        )
        .expect_err("a recycled pid must not return its pixels");
        assert!(format!("{error:#}").contains(MARKER));
    }

    #[test]
    fn an_unreadable_stamp_before_or_after_capture_is_terminal() {
        for missing in [1, 2] {
            let reads = Cell::new(0);
            let error = capture_window_routed(
                (7, false, true),
                Some((10, (1, 0))),
                |_| {
                    reads.set(reads.get() + 1);
                    (reads.get() != missing).then_some((1, 0))
                },
                || Ok(identity(10)),
                |_| Ok(image()),
                |_| Ok(image()),
                || Duration::MAX,
            )
            .expect_err("unreadable process stamp must be terminal");
            assert!(format!("{error:#}").contains(MARKER));
        }
    }

    #[test]
    fn an_sck_rebuild_for_another_generation_is_refused() {
        let calls = Cell::new(0);
        let error = retry_identity_generation(7, (10, (1, 0)), identity(11), || {
            calls.set(calls.get() + 1);
            Ok(image())
        })
        .expect_err("replacement must not be rebuilt");
        assert!(format!("{error:#}").contains(MARKER));
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn same_generation_geometry_change_still_tries_the_next_backend() {
        let reads = Cell::new(0);
        let identity = || {
            reads.set(reads.get() + 1);
            let x = if reads.get() == 1 { 1.0 } else { 2.0 };
            Ok(WindowCaptureIdentity::new(10, 0, x, 2.0, 8.0, 6.0))
        };
        let image = CapturedImage::Png(vec![1, 2, 3]);
        let got = capture_window_routed(
            (7, false, true),
            Some((10, (1, 0))),
            |_| Some((1, 0)),
            identity,
            |_| Ok(image.clone()),
            |_| Ok(image.clone()),
            || Duration::MAX,
        )
        .unwrap();
        assert_eq!(got, image);
        assert_eq!(reads.get(), 4);
    }

    #[test]
    fn a_warm_cache_plan_for_another_generation_is_rebuilt_or_refused() {
        let old = std::sync::Arc::new(identity(10));
        let mut replacement = *old;
        replacement.start_stamp = (2, 0);
        let mut cache: TimedCache<u32, _, Duration> = TimedCache::new(Duration::from_secs(2), 1);
        cache.insert_at(7, old.clone(), Duration::ZERO);
        let cached = cache.get_cloned_at(&7, Duration::ZERO).unwrap();
        assert_ne!(*cached, replacement);
        assert!(check_generation((10, (2, 0)), *cached, 7).is_err());
        assert!(cache.remove_if(&7, |stored| same_cached_plan(stored, &cached)));
        cache.insert_at(7, std::sync::Arc::new(replacement), Duration::ZERO);
        assert_eq!(
            *cache.get_cloned_at(&7, Duration::ZERO).unwrap(),
            replacement
        );
    }

    #[test]
    fn concurrent_replacement_keeps_the_newer_cache_entry() {
        let old = std::sync::Arc::new(1);
        let newer = std::sync::Arc::new(2);
        let mut cache: TimedCache<u32, _, Duration> = TimedCache::new(Duration::from_secs(2), 1);
        cache.insert_at(7, old.clone(), Duration::ZERO);
        cache.insert_at(7, newer.clone(), Duration::ZERO);
        assert!(!cache.remove_if(&7, |stored| same_cached_plan(stored, &old)));
        assert!(!cache.insert_if_absent_at(7, old, Duration::ZERO));
        assert!(same_cached_plan(
            &cache.get_cloned_at(&7, Duration::ZERO).unwrap(),
            &newer
        ));
    }

    #[test]
    fn an_sck_generation_error_calls_no_shell_and_no_rebuild() {
        let shell_calls = Cell::new(0);
        let error = capture_window_with_backends(
            7,
            |_| Err(generation_error(7)),
            |_| {
                shell_calls.set(shell_calls.get() + 1);
                Ok(image())
            },
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains(MARKER));
        assert_eq!(shell_calls.get(), 0);
        assert!(!should_rebuild_after_cached_error(&error));
    }

    #[test]
    fn an_unchanged_process_still_captures() {
        let got = capture_window_routed(
            (7, false, true),
            Some((10, (1, 0))),
            |_| Some((1, 0)),
            || Ok(identity(10)),
            |_| panic!("no fallback"),
            |_| Ok(image()),
            || Duration::MAX,
        )
        .unwrap();
        assert_eq!(got, image());
    }

    #[test]
    fn build_plan_reads_owner_stamp_itself() {
        let observed_pid = Cell::new(0);
        let actual = owner_generation(7, 11, |pid| {
            observed_pid.set(pid);
            Some((2, 0))
        })
        .unwrap();
        assert_eq!(observed_pid.get(), 11);
        assert_eq!(actual, (11, (2, 0)));
        assert!(owner_generation(7, 11, |_| None)
            .unwrap_err()
            .to_string()
            .contains(MARKER));
    }
}

#[cfg(test)]
mod shell_deadline_tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[derive(Default)]
    struct FakeOps {
        events: Vec<&'static str>,
        path: Option<std::path::PathBuf>,
        complete: bool,
        status_error: bool,
        kill_error: bool,
        wait_error: bool,
        missing_image: bool,
        exit_code: i32,
        stderr: Vec<u8>,
        late_write: bool,
        spawn_advance: Option<std::rc::Rc<std::cell::Cell<Duration>>>,
    }
    impl ShellChildOps for FakeOps {
        type Child = ();
        fn spawn(&mut self, command: &mut Command) -> std::io::Result<()> {
            self.events.push("spawn");
            let path = std::path::PathBuf::from(command.get_args().last().unwrap());
            if !self.missing_image {
                std::fs::write(&path, [1, 2, 3])?;
            }
            std::fs::write(path.parent().unwrap().join("stderr"), &self.stderr)?;
            self.path = Some(path);
            if let Some(ticks) = &self.spawn_advance {
                ticks.set(Duration::from_millis(100));
            }
            Ok(())
        }
        fn try_wait(&mut self, _: &mut ()) -> std::io::Result<Option<std::process::ExitStatus>> {
            self.events.push("try_wait");
            if self.status_error {
                return Err(std::io::Error::other("status failed"));
            }
            Ok(self
                .complete
                .then(|| std::process::ExitStatus::from_raw(self.exit_code << 8)))
        }
        fn kill(&mut self, _: &mut ()) -> std::io::Result<()> {
            self.events.push("kill");
            if self.late_write {
                std::fs::write(self.path.as_ref().unwrap(), [9, 9, 9])?;
                self.events.push("late_output");
            }
            if self.kill_error {
                Err(std::io::Error::other("kill failed"))
            } else {
                Ok(())
            }
        }
        fn wait(&mut self, _: &mut ()) -> std::io::Result<std::process::ExitStatus> {
            self.events.push("wait");
            if self.wait_error {
                Err(std::io::Error::other("wait failed"))
            } else {
                Ok(std::process::ExitStatus::from_raw(self.exit_code << 8))
            }
        }
    }
    fn run(
        ops: &mut FakeOps,
        budget: Duration,
        ticks: &std::cell::Cell<Duration>,
    ) -> anyhow::Result<Vec<u8>> {
        screenshot_window_bytes_shell_with(
            7,
            budget,
            ops,
            || ticks.get(),
            |_| ticks.set(Duration::from_millis(100)),
            || screencapture_command(false),
        )
    }
    fn cleaned(ops: &FakeOps) {
        if let Some(path) = &ops.path {
            assert!(!path.parent().unwrap().exists());
        }
    }
    #[test]
    fn a_hung_screencapture_is_killed_and_reaped_at_the_deadline() {
        let mut ops = FakeOps::default();
        let result = run(
            &mut ops,
            Duration::from_millis(300),
            &std::cell::Cell::new(Duration::ZERO),
        );
        assert!(result.is_err());
        assert_eq!(ops.events, ["spawn", "try_wait", "kill", "wait"]);
        cleaned(&ops);
    }
    #[test]
    fn an_exhausted_budget_never_spawns() {
        let mut ops = FakeOps::default();
        assert!(run(
            &mut ops,
            Duration::from_millis(299),
            &std::cell::Cell::new(Duration::ZERO)
        )
        .is_err());
        assert!(ops.events.is_empty());
    }
    #[test]
    fn a_shell_status_or_read_error_still_reaps_and_cleans() {
        for status_error in [true, false] {
            let mut ops = FakeOps {
                status_error,
                complete: !status_error,
                missing_image: true,
                ..Default::default()
            };
            assert!(run(
                &mut ops,
                Duration::from_millis(300),
                &std::cell::Cell::new(Duration::ZERO)
            )
            .is_err());
            assert!(ops.events.contains(&"wait"));
            cleaned(&ops);
        }
    }
    #[test]
    fn late_output_after_timeout_is_ignored() {
        let mut ops = FakeOps {
            missing_image: true,
            late_write: true,
            ..Default::default()
        };
        assert!(run(
            &mut ops,
            Duration::from_millis(300),
            &std::cell::Cell::new(Duration::ZERO)
        )
        .is_err());
        assert_eq!(
            ops.events,
            ["spawn", "try_wait", "kill", "late_output", "wait"]
        );
        cleaned(&ops);
    }
    #[test]
    fn a_kill_or_wait_failure_still_cleans_and_reports() {
        for wait_error in [false, true] {
            let mut ops = FakeOps {
                kill_error: true,
                wait_error,
                ..Default::default()
            };
            let error = run(
                &mut ops,
                Duration::from_millis(300),
                &std::cell::Cell::new(Duration::ZERO),
            )
            .unwrap_err();
            let text = format!("{error:#}");
            assert!(text.contains("kill failed"));
            if wait_error {
                assert!(text.contains("failed to reap child"));
            }
            assert_eq!(ops.events.last(), Some(&"wait"));
            cleaned(&ops);
        }
    }
    #[test]
    fn spawn_time_is_charged_to_the_original_deadline() {
        let ticks = std::rc::Rc::new(std::cell::Cell::new(Duration::ZERO));
        let mut ops = FakeOps {
            spawn_advance: Some(ticks.clone()),
            ..Default::default()
        };
        assert!(run(&mut ops, Duration::from_millis(300), &ticks).is_err());
        assert_eq!(ops.events, ["spawn", "kill", "wait"]);
        cleaned(&ops);
    }
    #[test]
    fn stderr_is_bounded() {
        let mut ops = FakeOps {
            complete: true,
            exit_code: 1,
            stderr: vec![b'x'; 8192],
            ..Default::default()
        };
        let error = run(
            &mut ops,
            Duration::from_millis(300),
            &std::cell::Cell::new(Duration::ZERO),
        )
        .unwrap_err();
        let text = format!("{error:#}");
        assert_eq!(text.rsplit(':').next().unwrap().trim().len(), 4096);
        cleaned(&ops);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window marked as not shared may be missing from the capture list and
    /// is out of the capture; a shared one missing from it is an error.
    #[test]
    fn an_unshared_overlay_missing_from_the_capture_list_is_excluded() {
        use crate::cursor::overlay::OverlaySharingMode;
        assert!(unlisted_overlay_is_excluded(OverlaySharingMode::None));
        assert!(!unlisted_overlay_is_excluded(OverlaySharingMode::ReadOnly));
        assert_eq!(
            overlay_exclusion_method(OverlaySharingMode::None),
            OVERLAY_SHARING_NONE_EXCLUSION_METHOD
        );
        assert_eq!(
            overlay_exclusion_method(OverlaySharingMode::ReadOnly),
            OVERLAY_EXCLUSION_METHOD
        );
    }

    #[test]
    fn display_mask_policy_excludes_vaults_unapproved_pids_and_overlays() {
        let policy = DisplayMaskPolicy::default_security()
            .with_overlay_window_id(900)
            .with_allowed_pids([100, 101]);

        let windows = [
            (10, 100, Some("com.apple.TextEdit")),
            (11, 101, Some("com.apple.Passwords")),
            (12, 101, Some("com.1password.1password")),
            (13, 101, Some("com.bitwarden.desktop")),
            (14, 200, Some("com.apple.Safari")),
            (900, 100, Some("com.example.overlay")),
            (15, 101, Some("com.apple.Notes")),
        ];

        let excluded = select_compositor_excluded_window_ids(windows, &policy);
        assert_eq!(excluded, vec![11, 12, 13, 14, 900]);
    }

    #[test]
    fn display_mask_policy_without_pid_allowlist_masks_only_overlays_and_denied_bundles() {
        let policy = DisplayMaskPolicy::default_security().with_overlay_window_id(77);
        let windows = [
            (1, 50, Some("com.apple.SecurityAgent")),
            (2, 51, Some("com.apple.LocalAuthenticationRemoteService")),
            (3, 52, Some("com.apple.TextEdit")),
            (77, 53, None),
            (77, 53, None), // duplicate window ID must appear once
        ];
        assert_eq!(
            select_compositor_excluded_window_ids(windows, &policy),
            vec![1, 2, 77]
        );
    }

    #[test]
    fn display_capture_fails_closed_when_sck_fails_and_security_masking_is_required() {
        let fallback_called = std::cell::Cell::new(false);
        let policy = DisplayMaskPolicy::default_security();
        let res = capture_display_with_policy_and_fallback(
            &policy,
            |_| anyhow::bail!("SCK unavailable"),
            || {
                fallback_called.set(true);
                Ok(b"unmasked-png".to_vec())
            },
        );
        assert!(
            res.is_err(),
            "must fail closed instead of falling back to unmasked screencapture"
        );
        assert!(
            res.unwrap_err().is::<CaptureMaskingUnavailable>(),
            "fail-closed error must carry typed CaptureMaskingUnavailable"
        );
        assert!(
            !fallback_called.get(),
            "unmasked screencapture fallback must never run when security masking is active"
        );

        // Session-scoped allowed_pids policy (even with empty security list) must also fail closed.
        let pid_only_policy = DisplayMaskPolicy::default().with_allowed_pids([100]);
        let pid_only_res = capture_display_with_policy_and_fallback(
            &pid_only_policy,
            |_| anyhow::bail!("SCK unavailable"),
            || {
                fallback_called.set(true);
                Ok(b"unmasked-png".to_vec())
            },
        );
        assert!(pid_only_res
            .unwrap_err()
            .is::<CaptureMaskingUnavailable>());
        assert!(!fallback_called.get());

        // With an active overlay window, fail-closed also prevents unmasked fallback.
        let overlay_policy = DisplayMaskPolicy::default_security().with_overlay_window_id(42);
        let overlay_res = capture_display_with_policy_and_fallback(
            &overlay_policy,
            |_| anyhow::bail!("SCK unavailable"),
            || {
                fallback_called.set(true);
                Ok(b"unmasked-png".to_vec())
            },
        );
        assert!(overlay_res.is_err());
        assert!(!fallback_called.get());

        // When SCK succeeds under default_security(), it reports ResidualCheck::Clean.
        let (ok_bytes, check) = capture_display_with_policy_and_fallback(
            &policy,
            |_| Ok(b"masked-png".to_vec()),
            || unreachable!("fallback must not run when SCK succeeds"),
        )
        .expect("SCK success");
        assert_eq!(ok_bytes, b"masked-png");
        assert_eq!(
            check,
            cursor_overlay::capture_exclusion::ResidualCheck::Clean
        );

        // An explicitly empty policy (no security/overlay/PID exclusions) may fall back.
        let empty_policy = DisplayMaskPolicy::default();
        assert!(!empty_policy.requires_compositor_masking());
        let (fallback_bytes, _) = capture_display_with_policy_and_fallback(
            &empty_policy,
            |_| anyhow::bail!("SCK unavailable"),
            || {
                fallback_called.set(true);
                Ok(b"fallback-png".to_vec())
            },
        )
        .expect("empty policy may fall back");
        assert!(fallback_called.get());
        assert_eq!(fallback_bytes, b"fallback-png");
    }
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::Arc;

    /// #5938: a person's `PATH` must not decide which program runs as `screencapture`.
    #[test]
    fn screencapture_runs_only_from_its_absolute_path() {
        let command = screencapture_command(false).expect("enabled by default");
        assert_eq!(command.get_program(), "/usr/sbin/screencapture");
    }

    /// #5938: a host that turns `screencapture` off gets an error, never the tool.
    #[test]
    fn a_host_can_turn_screencapture_off() {
        let error = screencapture_command(true).expect_err("turned off");
        assert!(error.to_string().contains(DISABLE_SCREENCAPTURE_ENV));
        assert!(screencapture_disabled_by(
            Some(std::ffi::OsStr::new("1")),
            false
        ));
        for value in [None, Some(""), Some("0"), Some("true")] {
            assert!(
                !screencapture_disabled_by(value.map(std::ffi::OsStr::new), false),
                "{value:?} keeps screencapture on"
            );
        }
    }

    /// #5938: an embedded host cannot always pass the variable (an SDK whose
    /// environment allowlist predates it drops it), and the tool's privacy
    /// prompts and temporary files land under the host's identity. Embedded
    /// drivers therefore keep `screencapture` off unless the host sets `0`.
    #[test]
    fn an_embedded_driver_keeps_screencapture_off_unless_the_host_allows_it() {
        let os = |value: &'static str| Some(std::ffi::OsStr::new(value));
        assert!(screencapture_disabled_by(None, true), "embedded default");
        assert!(
            screencapture_disabled_by(os(""), true),
            "empty value keeps the default"
        );
        assert!(screencapture_disabled_by(os("1"), true));
        assert!(
            !screencapture_disabled_by(os("0"), true),
            "explicit opt back in"
        );
        assert!(
            !screencapture_disabled_by(None, false),
            "standalone default unchanged"
        );
    }

    /// The SDK's private worker is host-owned but runs without `--embedded`;
    /// once marked, it gets the embedded default too.
    #[test]
    fn a_host_owned_runtime_gets_the_embedded_default() {
        treat_as_host_owned();
        assert!(host_owned_runtime());
    }

    /// #5938: with the tool off, whole-display captures (recording snapshots,
    /// picture-in-picture) still get an image, through ScreenCaptureKit.
    #[test]
    fn display_capture_without_the_tool_uses_screencapturekit() {
        let native = display_capture_with(
            true,
            || panic!("screencapture must not run when the host turned it off"),
            || Ok(vec![1]),
        );
        assert_eq!(native.expect("native capture"), vec![1]);
        let tool = display_capture_with(false, || Ok(vec![2]), || panic!("tool path expected"));
        assert_eq!(tool.expect("tool capture"), vec![2]);
    }

    fn png(bytes: Vec<u8>) -> CapturedImage {
        CapturedImage::Png(bytes)
    }

    /// Regression for trycua/cua#5476: with the pointer outside the window,
    /// a pointer-showing window capture came back scaled and offset while
    /// still sized like the window, so clicks aimed from it missed by ~37 px.
    #[test]
    fn window_capture_config_leaves_the_pointer_out_at_the_planned_size() {
        let config = window_capture_config(1240, 900);
        assert!(!config.shows_cursor());
        assert_eq!((config.width(), config.height()), (1240, 900));
    }

    #[test]
    fn off_space_window_uses_skylight_before_public_backends() {
        let public_calls = Cell::new(0u32);
        let got = capture_window_with_space_route(
            7,
            true,
            |_| {
                public_calls.set(public_calls.get() + 1);
                anyhow::bail!("public backends must not run when SkyLight succeeds off-Space")
            },
            |window_id| Ok(png(format!("sky-{window_id}").into_bytes())),
        )
        .expect("off-Space SkyLight capture should succeed");
        assert_eq!(got, png(b"sky-7".to_vec()));
        assert_eq!(public_calls.get(), 0);
    }

    #[test]
    fn off_space_skylight_failure_falls_back_to_public_backends() {
        let got = capture_window_with_space_route(
            7,
            true,
            |_| Ok(png(b"public".to_vec())),
            |_| anyhow::bail!("SPI missing"),
        )
        .expect("public fallback should run");
        assert_eq!(got, png(b"public".to_vec()));

        let got = capture_window_with_space_route(
            7,
            true,
            |_| Ok(png(b"public".to_vec())),
            |_| Ok(png(Vec::new())),
        )
        .expect("empty SkyLight bytes fall back");
        assert_eq!(got, png(b"public".to_vec()));
    }

    #[test]
    fn on_space_window_uses_public_backends_and_skylight_last() {
        let sky_calls = Cell::new(0u32);
        let got = capture_window_with_space_route(
            7,
            false,
            |_| Ok(png(b"public".to_vec())),
            |_| {
                sky_calls.set(sky_calls.get() + 1);
                Ok(png(b"sky".to_vec()))
            },
        )
        .expect("public capture should succeed");
        assert_eq!(got, png(b"public".to_vec()));
        assert_eq!(
            sky_calls.get(),
            0,
            "SkyLight must not run when public capture works"
        );

        let got = capture_window_with_space_route(
            7,
            false,
            |_| anyhow::bail!("sck and shell failed"),
            |_| Ok(png(b"sky".to_vec())),
        )
        .expect("SkyLight is the last resort");
        assert_eq!(got, png(b"sky".to_vec()));
    }

    #[test]
    fn space_route_errors_keep_every_backend_context() {
        let off = capture_window_with_space_route(
            7,
            true,
            |_| anyhow::bail!("public denied"),
            |_| anyhow::bail!("sky denied"),
        )
        .expect_err("all backends fail")
        .to_string();
        assert!(
            off.contains("another Space")
                && off.contains("sky denied")
                && off.contains("public denied"),
            "{off}"
        );

        let on = capture_window_with_space_route(
            7,
            false,
            |_| anyhow::bail!("public denied"),
            |_| anyhow::bail!("sky denied"),
        )
        .expect_err("all backends fail")
        .to_string();
        assert!(
            on.contains("public denied") && on.contains("sky denied"),
            "{on}"
        );
    }

    /// DSH-31: a backend that used the whole capture budget leaves none for
    /// the next one. The read fails at once instead of waiting a second
    /// timeout, and says why the next backend was not tried.
    #[test]
    fn a_spent_capture_budget_skips_the_next_backend() {
        let left = Cell::new(Duration::from_secs(3));
        let sky_calls = Cell::new(0u32);
        let error = capture_window_with_space_route_within(
            7,
            false,
            |_| {
                left.set(Duration::ZERO);
                anyhow::bail!("ScreenCaptureKit capture timed out after 3000 ms")
            },
            |_| {
                sky_calls.set(sky_calls.get() + 1);
                anyhow::bail!("SkyLight capture timed out after 3000 ms")
            },
            || left.get(),
        )
        .expect_err("no backend produced an image")
        .to_string();
        assert_eq!(sky_calls.get(), 0, "SkyLight ran with no budget left");
        assert!(error.contains("SkyLight capture not tried"), "{error}");
        assert!(error.contains("ScreenCaptureKit"), "{error}");

        // Off the current Space SkyLight goes first; the public chain is
        // skipped the same way when SkyLight used the budget.
        let left = Cell::new(Duration::from_secs(3));
        let public_calls = Cell::new(0u32);
        let error = capture_window_with_space_route_within(
            7,
            true,
            |_| {
                public_calls.set(public_calls.get() + 1);
                anyhow::bail!("public failed")
            },
            |_| {
                left.set(Duration::ZERO);
                anyhow::bail!("SkyLight capture timed out after 3000 ms")
            },
            || left.get(),
        )
        .expect_err("no backend produced an image")
        .to_string();
        assert_eq!(
            public_calls.get(),
            0,
            "public capture ran with no budget left"
        );
        assert!(error.contains("public capture not tried"), "{error}");

        // With budget left, the next backend still runs.
        let got = capture_window_with_space_route_within(
            7,
            false,
            |_| anyhow::bail!("ScreenCaptureKit window not found"),
            |_| Ok(png(b"sky".to_vec())),
            || Duration::from_millis(2900),
        )
        .expect("SkyLight runs within the remaining budget");
        assert_eq!(got, png(b"sky".to_vec()));
    }

    #[test]
    fn unpremultiply_restores_straight_alpha_and_detects_blank() {
        let mut blank = vec![0u8; 16];
        assert!(
            !unpremultiply_rgba(&mut blank),
            "all-transparent image is blank"
        );

        // Opaque pixel unchanged; half-alpha premultiplied grey -> straight.
        let mut px = vec![10, 20, 30, 255, 64, 32, 0, 128];
        assert!(unpremultiply_rgba(&mut px));
        assert_eq!(&px[..4], &[10, 20, 30, 255]);
        assert_eq!(&px[4..], &[128, 64, 0, 128]);
    }

    #[test]
    fn core_cgimage_to_rgba_reads_pixels() {
        use core_graphics::base::{kCGBitmapByteOrder32Big, kCGImageAlphaPremultipliedLast};
        use core_graphics::color_space::CGColorSpace;
        use core_graphics::context::CGContext;

        let mut ctx = CGContext::create_bitmap_context(
            None,
            3,
            2,
            8,
            12,
            &CGColorSpace::create_device_rgb(),
            kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big,
        );
        ctx.data().copy_from_slice(&[255u8, 0, 0, 255].repeat(6));
        let image = ctx.create_image().expect("image from bitmap");
        let frame = core_cgimage_to_rgba(&image, "test").expect("read");
        assert_eq!((frame.width, frame.height), (3, 2));
        assert_eq!(frame.rgba, [255u8, 0, 0, 255].repeat(6));

        let mut clear = CGContext::create_bitmap_context(
            None,
            2,
            2,
            8,
            8,
            &CGColorSpace::create_device_rgb(),
            kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big,
        );
        clear.data().fill(0);
        let image = clear.create_image().expect("image from bitmap");
        let err = core_cgimage_to_rgba(&image, "test").expect_err("blank image fails");
        assert!(err.to_string().contains("fully transparent"), "{err}");
    }

    #[test]
    fn native_window_capture_short_circuits_shell_fallback() {
        let png = cua_driver_core::image_utils::encode_rgba_to_png(
            &[0, 0, 0, 255, 12, 34, 56, 255],
            2,
            1,
        )
        .expect("encode 2x1 PNG");
        assert!(!png.is_empty(), "PNG bytes must be non-empty");

        let native_calls = Rc::new(Cell::new(0u32));
        let fallback_calls = Rc::new(Cell::new(0u32));
        let native_window_id = Rc::new(Cell::new(None::<u32>));

        let native_calls_n = Rc::clone(&native_calls);
        let native_window_id_n = Rc::clone(&native_window_id);
        let png_n = png.clone();
        let fallback_calls_f = Rc::clone(&fallback_calls);

        let got = capture_window_with_backends(
            42,
            move |window_id| {
                native_calls_n.set(native_calls_n.get() + 1);
                native_window_id_n.set(Some(window_id));
                Ok(CapturedImage::Png(png_n))
            },
            move |_window_id| {
                fallback_calls_f.set(fallback_calls_f.get() + 1);
                anyhow::bail!("shell fallback must not run when native succeeds");
            },
        )
        .expect("native capture should succeed");

        assert_eq!(native_calls.get(), 1, "native backend called once");
        assert_eq!(
            native_window_id.get(),
            Some(42),
            "native backend receives window id 42"
        );
        assert_eq!(fallback_calls.get(), 0, "shell fallback must not run");
        assert_eq!(
            got,
            CapturedImage::Png(png),
            "helper returns native PNG bytes verbatim"
        );
    }

    #[test]
    fn empty_native_capture_uses_shell_fallback() {
        let got = capture_window_with_backends(
            42,
            |_| Ok(png(Vec::new())),
            |window_id| Ok(png(format!("fallback-{window_id}").into_bytes())),
        )
        .expect("empty native capture should fall back");

        assert_eq!(got, png(b"fallback-42".to_vec()));
    }

    #[test]
    fn capture_error_preserves_native_and_fallback_contexts() {
        let error = capture_window_with_backends(
            42,
            |_| anyhow::bail!("native denied"),
            |_| anyhow::bail!("fallback denied"),
        )
        .expect_err("both capture backends should fail")
        .to_string();

        assert!(error.contains("native denied"), "{error}");
        assert!(error.contains("fallback denied"), "{error}");
    }

    #[test]
    fn native_window_capture_cache_reuses_fresh_and_expires_stale_entries() {
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let mut cache: TimedCache<u32, Arc<&'static str>> =
            TimedCache::new(Duration::from_secs(2), 4);

        let descriptor = Arc::new("descriptor");
        cache.insert_at(42, Arc::clone(&descriptor), t0);
        assert_eq!(cache.len(), 1);

        let fresh = cache
            .get_cloned_at(&42, t0 + Duration::from_millis(1500))
            .expect("fresh cache hit within TTL");
        assert!(
            Arc::ptr_eq(&fresh, &descriptor),
            "fresh hit must return the same Arc"
        );
        assert_eq!(cache.len(), 1);

        let stale = cache.get_cloned_at(&42, t0 + Duration::from_secs(2));
        assert!(stale.is_none(), "entry must expire at TTL");
        assert_eq!(cache.len(), 0, "stale entry must be removed on get");
    }

    #[test]
    fn native_window_capture_cache_purges_expired_before_capacity_eviction() {
        let t0 = Instant::now();
        let mut cache = TimedCache::new(Duration::from_secs(2), 2);
        cache.insert_at(1, "expired", t0);
        cache.insert_at(2, "fresh", t0 + Duration::from_millis(1500));

        cache.insert_at(3, "new", t0 + Duration::from_secs(2));

        assert_eq!(cache.len(), 2);
        assert!(cache
            .get_cloned_at(&1, t0 + Duration::from_secs(2))
            .is_none());
        assert_eq!(
            cache.get_cloned_at(&2, t0 + Duration::from_secs(2)),
            Some("fresh")
        );
        assert_eq!(
            cache.get_cloned_at(&3, t0 + Duration::from_secs(2)),
            Some("new")
        );
    }

    #[test]
    fn native_window_capture_cache_remove_if_does_not_remove_replacement() {
        let t0 = Instant::now();
        let mut cache = TimedCache::new(Duration::from_secs(2), 2);
        let old = Arc::new("old");
        let replacement = Arc::new("replacement");
        cache.insert_at(42, Arc::clone(&old), t0);
        cache.insert_at(42, Arc::clone(&replacement), t0);

        assert!(!cache.remove_if(&42, |stored| Arc::ptr_eq(stored, &old)));
        let stored = cache
            .get_cloned_at(&42, t0)
            .expect("replacement remains cached");
        assert!(Arc::ptr_eq(&stored, &replacement));
    }

    #[test]
    fn window_capture_identity_changes_with_owner_layer_or_frame() {
        let original = WindowCaptureIdentity::new(10, 0, 1.0, 2.0, 800.0, 600.0);
        assert_ne!(
            original,
            WindowCaptureIdentity::new(11, 0, 1.0, 2.0, 800.0, 600.0)
        );
        assert_ne!(
            original,
            WindowCaptureIdentity::new(10, 1, 1.0, 2.0, 800.0, 600.0)
        );
        assert_ne!(
            original,
            WindowCaptureIdentity::new(10, 0, 1.0, 2.0, 801.0, 600.0)
        );
    }

    #[test]
    fn post_capture_identity_change_never_returns_stale_bytes() {
        let before = WindowCaptureIdentity::new(10, 0, 1.0, 2.0, 800.0, 600.0);
        let after = WindowCaptureIdentity::new(10, 0, 5.0, 2.0, 800.0, 600.0);

        let outcome =
            capture_then_validate_identity(before, || Ok(png(vec![1, 2, 3])), || Ok(after))
                .expect("capture and identity read succeed");

        assert!(matches!(
            outcome,
            CaptureIdentityValidation::Changed(identity) if identity == after
        ));
    }

    #[test]
    fn second_identity_change_during_retry_also_fails_closed() {
        let first = WindowCaptureIdentity::new(10, 0, 1.0, 2.0, 800.0, 600.0);
        let second = WindowCaptureIdentity::new(10, 0, 5.0, 2.0, 800.0, 600.0);
        let third = WindowCaptureIdentity::new(10, 0, 5.0, 2.0, 900.0, 600.0);

        let first_attempt =
            capture_then_validate_identity(first, || Ok(png(vec![1])), || Ok(second))
                .expect("first attempt completes");
        assert!(matches!(
            first_attempt,
            CaptureIdentityValidation::Changed(identity) if identity == second
        ));

        let retry = capture_then_validate_identity(second, || Ok(png(vec![2])), || Ok(third))
            .expect("retry completes");
        assert!(matches!(
            retry,
            CaptureIdentityValidation::Changed(identity) if identity == third
        ));
    }

    #[test]
    fn identity_mismatch_eviction_does_not_clobber_replacement_cache_entry() {
        let now = Instant::now();
        let mut cache = TimedCache::new(Duration::from_secs(2), 1);
        let stale = std::sync::Arc::new(1u8);
        let replacement = std::sync::Arc::new(2u8);
        cache.insert_at(42, std::sync::Arc::clone(&stale), now);

        // Model another capture refreshing the same key before this stale
        // attempt handles its post-capture identity mismatch.
        cache.insert_at(42, std::sync::Arc::clone(&replacement), now);
        assert!(!cache.remove_if(&42, |stored| { std::sync::Arc::ptr_eq(stored, &stale) }));

        let stored = cache
            .get_cloned_at(&42, now)
            .expect("replacement remains cached");
        assert!(std::sync::Arc::ptr_eq(&stored, &replacement));
    }

    #[test]
    fn native_capture_gate_allows_only_one_worker_until_permit_drops() {
        static GATE: NativeCaptureGate = NativeCaptureGate::new();

        let permit = GATE.try_acquire().expect("first worker acquires gate");
        assert_eq!(
            GATE.try_acquire().err(),
            Some(GateRefusal::InFlight),
            "a second worker must fall back while the first is active"
        );

        drop(permit);
        assert!(
            GATE.try_acquire().is_ok(),
            "gate reopens only when the worker-owned permit drops"
        );
    }

    #[test]
    fn pooled_native_worker_returns_work_result_and_error() {
        static GATE: NativeCaptureGate = NativeCaptureGate::new();

        let ok = run_native_capture_worker(&GATE, Duration::from_secs(5), || Ok(7u8));
        assert_eq!(ok.expect("work result flows through the pooled worker"), 7);

        let err: anyhow::Result<u8> =
            run_native_capture_worker(&GATE, Duration::from_secs(5), || {
                Err(anyhow::anyhow!("boom"))
            });
        assert!(err
            .expect_err("work error flows through")
            .to_string()
            .contains("boom"));
    }

    #[test]
    fn a_stuck_capture_is_abandoned_and_replaced_until_the_stall_limit() {
        static GATE: NativeCaptureGate = NativeCaptureGate::new();
        let mut releases = Vec::new();
        // Each worker blocks until released; its caller gives up after 10 ms.
        for _ in 0..MAX_ABANDONED_CAPTURES {
            let (started_sender, started_receiver) = mpsc::channel();
            let (release_sender, release_receiver) = mpsc::channel::<()>();
            let caller = std::thread::spawn(move || {
                run_native_capture_worker(&GATE, Duration::from_millis(10), move || {
                    started_sender.send(()).expect("worker reports it started");
                    release_receiver
                        .recv()
                        .expect("test releases stalled worker");
                    Ok(1u8)
                })
            });
            started_receiver.recv().expect("worker starts");
            let timed_out = caller.join().expect("caller joins");
            let timed_out = timed_out.expect_err("stalled worker times out").to_string();
            assert!(capture_left_a_worker_behind(&timed_out), "{timed_out}");
            releases.push(release_sender);
        }
        assert_eq!(
            GATE.counts(),
            (MAX_ABANDONED_CAPTURES, MAX_ABANDONED_CAPTURES)
        );
        assert_eq!(GATE.abandon_events(), MAX_ABANDONED_CAPTURES as u64);

        // Past the limit a capture is refused at once, with the stall marker.
        let refused = run_native_capture_worker(&GATE, Duration::from_secs(1), || Ok(2u8))
            .expect_err("refused while too many workers are stuck");
        assert!(
            refused.to_string().contains(CAPTURE_STALLED_MARKER),
            "{refused}"
        );
        assert!(capture_left_a_worker_behind(&refused.to_string()));

        // A stuck worker that returns frees its slot, and capture works again.
        let (done_sender, done_receiver) = mpsc::channel::<()>();
        releases.remove(0).send(()).expect("release one worker");
        // Wait for the released worker's permit to drop: its thread owns it.
        while GATE.counts().1 >= MAX_ABANDONED_CAPTURES {
            let _ = done_receiver.recv_timeout(Duration::from_millis(1));
        }
        drop(done_sender);
        // An abandoned worker that returns frees its slot, but the abandonment
        // stays counted: a read comparing counts still sees that it happened.
        assert_eq!(GATE.abandon_events(), MAX_ABANDONED_CAPTURES as u64);
        assert_eq!(
            run_native_capture_worker(&GATE, Duration::from_secs(1), || Ok(3u8))
                .expect("capture runs again after a stuck worker returns"),
            3
        );
        for release in releases {
            release.send(()).expect("release the rest");
        }
    }

    #[test]
    fn a_worker_that_finished_is_never_counted_as_abandoned() {
        static GATE: NativeCaptureGate = NativeCaptureGate::new();
        let permit = GATE.try_acquire().expect("acquire");
        let slot = std::sync::Arc::clone(&permit.slot);
        drop(permit);
        // A timeout observed after the worker already returned changes nothing.
        GATE.abandon(&slot);
        assert_eq!(GATE.counts(), (0, 0));
    }

    fn frame(rgba: Vec<u8>) -> CapturedImage {
        CapturedImage::Rgba(RgbaFrame {
            width: (rgba.len() / 4) as u32,
            height: 1,
            rgba,
        })
    }

    #[test]
    fn a_frame_of_one_value_is_blank_and_a_frame_with_content_is_not() {
        assert!(capture_is_blank(&frame([10, 20, 30, 255].repeat(8))));
        assert!(capture_is_blank(&frame([0, 0, 0, 0].repeat(8))));
        let mut content = [10, 20, 30, 255].repeat(8);
        content[4 * 5] = 11;
        assert!(!capture_is_blank(&frame(content)));
        assert!(!capture_is_blank(&CapturedImage::Png(vec![1, 2, 3])));
    }

    /// On the current Space SkyLight answers first when it has an image.
    #[test]
    fn skylight_answers_first_on_the_current_space_and_the_public_chain_is_not_asked() {
        let content = frame(vec![1, 2, 3, 255, 9, 9, 9, 255]);
        let got = capture_window_routed(
            (7, false, true),
            None,
            |_| None,
            || Ok(test_identity()),
            |_| panic!("the public chain must not run"),
            |_| Ok(content.clone()),
            || Duration::MAX,
        )
        .expect("skylight answers");
        assert_eq!(got, content);
    }

    /// A blank or failed SkyLight answer falls through to the public chain.
    #[test]
    fn a_blank_or_failed_skylight_capture_falls_back_to_the_public_chain() {
        let public_image = frame(vec![5, 6, 7, 255, 1, 1, 1, 255]);
        let blank = frame([0, 0, 0, 255].repeat(4));
        for first in [Ok(blank), Err(anyhow::anyhow!("no image"))] {
            let got = capture_window_routed(
                (7, false, true),
                None,
                |_| None,
                || Ok(test_identity()),
                |_| Ok(public_image.clone()),
                |_| first,
                || Duration::MAX,
            )
            .expect("the public chain answers");
            assert_eq!(got, public_image);
        }
        // Both fail: the error names SkyLight and the public backend.
        let error = capture_window_routed(
            (7, false, true),
            None,
            |_| None,
            || Ok(test_identity()),
            |_| Err(anyhow::anyhow!("sck down")),
            |_| Err(anyhow::anyhow!("no image")),
            || Duration::MAX,
        )
        .expect_err("nothing captured");
        let text = format!("{error:#}");
        assert!(
            text.contains("no image") && text.contains("sck down"),
            "{text}"
        );
    }

    fn test_identity() -> WindowCaptureIdentity {
        WindowCaptureIdentity::new(10, 0, 1.0, 2.0, 800.0, 600.0)
    }

    fn blank_frame() -> CapturedImage {
        frame([0, 0, 0, 255].repeat(4))
    }

    fn content_frame() -> CapturedImage {
        frame(vec![1, 2, 3, 255, 9, 9, 9, 255])
    }

    fn png_of(rgba: &[u8], width: u32, height: u32) -> CapturedImage {
        let mut bytes = Vec::new();
        image::write_buffer_with_format(
            &mut std::io::Cursor::new(&mut bytes),
            rgba,
            width,
            height,
            image::ExtendedColorType::Rgba8,
            image::ImageFormat::Png,
        )
        .expect("encode png");
        CapturedImage::Png(bytes)
    }

    /// A black screencapture PNG is a failed capture, not a success: the
    /// public chain used to accept any non-empty PNG.
    #[test]
    fn a_blank_png_from_every_public_backend_is_rejected_and_a_real_one_is_not() {
        let blank = png_of(&[0, 0, 0, 255].repeat(6), 3, 2);
        let mut varied = [0, 0, 0, 255].repeat(6);
        varied[8] = 200;
        let real = png_of(&varied, 3, 2);
        assert!(capture_is_blank(&blank));
        assert!(!capture_is_blank(&real));
        // Native fails, the shell fallback hands back a black PNG: typed failure.
        let error =
            capture_window_with_backends(42, |_| anyhow::bail!("sck down"), |_| Ok(blank.clone()))
                .expect_err("a blank PNG is no capture");
        let text = format!("{error:#}");
        assert!(
            text.contains("blank frame") && text.contains("sck down"),
            "{text}"
        );
        // A blank native PNG falls through to the shell fallback's real one.
        let got = capture_window_with_backends(42, |_| Ok(blank.clone()), |_| Ok(real.clone()))
            .expect("the fallback has content");
        assert_eq!(got, real);
    }

    /// On the current Space SkyLight fails and the public chain returns black:
    /// the routed capture fails with the typed marker.
    #[test]
    fn a_blank_public_fallback_after_a_failed_skylight_is_rejected() {
        let error = capture_window_routed(
            (7, false, true),
            None,
            |_| None,
            || Ok(test_identity()),
            |_| Ok(blank_frame()),
            |_| Err(anyhow::anyhow!("skylight down")),
            || Duration::MAX,
        )
        .expect_err("black from every backend");
        let text = format!("{error:#}");
        assert!(capture_was_rejected(&text), "{text}");
        assert!(
            text.contains("skylight down") && text.contains("blank frame"),
            "{text}"
        );
    }

    /// Off the current Space a blank SkyLight frame is not returned: the public
    /// chain is tried, and when that fails too the failure is typed.
    #[test]
    fn a_blank_off_space_skylight_frame_is_not_returned() {
        let got = capture_window_routed(
            (7, true, false),
            None,
            |_| None,
            || Ok(test_identity()),
            |_| Ok(content_frame()),
            |_| Ok(blank_frame()),
            || Duration::MAX,
        )
        .expect("the public chain has content");
        assert_eq!(got, content_frame());
        let error = capture_window_routed(
            (7, true, false),
            None,
            |_| None,
            || Ok(test_identity()),
            |_| Err(anyhow::anyhow!("sck empty")),
            |_| Ok(blank_frame()),
            || Duration::MAX,
        )
        .expect_err("no usable frame");
        let text = format!("{error:#}");
        assert!(capture_was_rejected(&text), "{text}");
    }

    /// A SkyLight frame taken while the window changed owner, layer or bounds
    /// is not accepted; the public chain answers instead.
    #[test]
    fn a_skylight_frame_of_a_window_that_changed_identity_is_rejected() {
        use std::cell::Cell;
        let reads = Cell::new(0u32);
        let identity = || {
            reads.set(reads.get() + 1);
            // Reads 1 and 2 bracket SkyLight (they differ); 3 and 4 bracket the
            // public chain (they agree).
            Ok(match reads.get() {
                1 => test_identity(),
                2 => WindowCaptureIdentity::new(10, 0, 1.0, 2.0, 640.0, 480.0),
                _ => test_identity(),
            })
        };
        let got = capture_window_routed(
            (7, false, true),
            None,
            |_| None,
            identity,
            |_| Ok(content_frame()),
            |_| Ok(frame(vec![7, 7, 7, 255, 8, 8, 8, 255])),
            || Duration::MAX,
        )
        .expect("the public chain answers");
        assert_eq!(got, content_frame());
        // When the identity never settles, no backend's frame is returned.
        let flip = Cell::new(0u32);
        let unstable = || {
            flip.set(flip.get() + 1);
            Ok(WindowCaptureIdentity::new(
                10,
                0,
                f64::from(flip.get()),
                2.0,
                8.0,
                6.0,
            ))
        };
        let error = capture_window_routed(
            (7, false, true),
            None,
            |_| None,
            unstable,
            |_| Ok(content_frame()),
            |_| Ok(content_frame()),
            || Duration::MAX,
        )
        .expect_err("identity changes every read");
        let text = format!("{error:#}");
        assert!(
            capture_was_rejected(&text) && text.contains("changed identity"),
            "{text}"
        );
    }

    /// Capture time of one window per backend, on a window of your own (the
    /// fixture app). Run:
    /// BENCH_WINDOW_ID=<id> cargo test -p platform-macos --release --lib bench_window_capture_backends -- --ignored --nocapture
    #[test]
    #[ignore = "timing benchmark over a live window capture"]
    fn bench_window_capture_backends() {
        let Some(window_id) = std::env::var("BENCH_WINDOW_ID")
            .ok()
            .and_then(|id| id.parse::<u32>().ok())
        else {
            println!("BENCH_WINDOW_ID is not set: NOT MEASURED");
            return;
        };
        fn median_ms(label: &str, mut f: impl FnMut() -> anyhow::Result<(u32, u32)>) {
            let mut dims = (0, 0);
            let mut samples = Vec::new();
            for i in 0..13 {
                let start = Instant::now();
                match f() {
                    Ok(d) => dims = d,
                    Err(error) => {
                        println!("{label}: failed: {error:#}");
                        return;
                    }
                }
                if i >= 3 {
                    samples.push(start.elapsed().as_secs_f64() * 1000.0);
                }
            }
            samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!(
                "{label}: median {:.1} ms, min {:.1}, max {:.1}, {}x{}",
                samples[samples.len() / 2],
                samples[0],
                samples[samples.len() - 1],
                dims.0,
                dims.1
            );
        }
        let budget = Duration::from_secs(3);
        let identity = current_window_capture_identity(window_id).expect("window identity");
        let pinned = (identity.pid, identity.start_stamp);
        // Do the two in-process backends agree on the pixels?
        if let (Ok(CapturedImage::Rgba(a)), Ok(CapturedImage::Rgba(b))) = (
            screenshot_window_bytes_sck(window_id, budget, pinned),
            screenshot_window_bytes_skylight(window_id, budget),
        ) {
            if (a.width, a.height) == (b.width, b.height) {
                let differing = a
                    .rgba
                    .chunks_exact(4)
                    .zip(b.rgba.chunks_exact(4))
                    .filter(|(x, y)| x.iter().zip(y.iter()).any(|(p, q)| p.abs_diff(*q) > 8))
                    .count();
                println!(
                    "pixels differing by more than 8 in a channel: {differing} of {} ({:.3} %)",
                    a.rgba.len() / 4,
                    differing as f64 * 100.0 / (a.rgba.len() / 4) as f64
                );
            } else {
                println!(
                    "backends returned different sizes: {}x{} vs {}x{}",
                    a.width, a.height, b.width, b.height
                );
            }
        }
        median_ms("ScreenCaptureKit window capture", || {
            screenshot_window_bytes_sck(window_id, budget, pinned)?.dimensions()
        });
        median_ms("SkyLight SLSHWCaptureWindowList window capture", || {
            screenshot_window_bytes_skylight(window_id, budget)?.dimensions()
        });
        median_ms("screencapture CLI (PNG file)", || {
            let png = screenshot_window_bytes_shell(window_id, budget)?;
            crate::capture::png_dimensions(&png)
        });
    }
}
