// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Crash-safe record of the keys and mouse buttons this driver holds down.
//!
//! A key or button pressed through XTest or libei stays down in the display
//! server until something releases it. When the driver dies between a press
//! and its release (killed, crashed, aborted), the user is left with a stuck
//! modifier or a dragging pointer. Each press is therefore written to
//! `$XDG_RUNTIME_DIR/goat-cu/held-journal.json` before the next one, and each
//! release removes it; the next driver start releases what processes that
//! are gone left behind ([`sweep_at_startup`]).
//!
//! - The directory is the user's own (`0700`, not a symlink, owned by the
//!   effective uid); the files are `0600` and never followed through
//!   symlinks. Without `XDG_RUNTIME_DIR` there is no journal.
//! - Writers serialize on `flock` of a separate lock file, and replace the
//!   journal atomically (temporary file, `fsync`, rename, directory `fsync`).
//!   A file that does not parse is set aside and the journal starts empty.
//! - An entry names its process by pid and kernel start time, so a reused
//!   pid is never mistaken for the process that pressed.

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// How long recording one press may wait for another writer: input never
/// waits longer than this on the journal, and a record that cannot get the
/// lock in time is skipped.
const NOTE_LOCK_BUDGET: Duration = Duration::from_millis(50);
/// How long the startup sweep and tests wait for the lock.
const SWEEP_LOCK_BUDGET: Duration = Duration::from_secs(2);

/// Take `flock(LOCK_EX)` on `lock` without blocking, retrying until `budget`
/// runs out.
fn lock_within(lock: &File, budget: Duration) -> Result<()> {
    let deadline = std::time::Instant::now() + budget;
    loop {
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EWOULDBLOCK) {
            return Err(error.into());
        }
        if std::time::Instant::now() >= deadline {
            bail!("the held-input journal stayed locked for {budget:?}");
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

const JOURNAL_FILE: &str = "held-journal.json";
const LOCK_FILE: &str = "held-journal.lock";

#[derive(Clone, Debug)]
pub struct Journal {
    dir: PathBuf,
    /// How long to wait for another writer's lock before giving up.
    lock_budget: Duration,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub version: u32,
    pub entries: Vec<Entry>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            version: 1,
            entries: Vec::new(),
        }
    }
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub pid: u32,
    pub start_ticks: u64,
    pub backend: Backend,
    pub display: Option<String>,
    pub keys: Vec<u32>,
    pub buttons: Vec<u32>,
}
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    Xtest,
    Libei,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    Key(u32),
    Button(u32),
}
pub trait Releaser {
    fn release(&mut self, entry: &Entry) -> Result<()>;
}
#[derive(Debug, PartialEq, Default)]
pub struct SweepReport {
    pub released: usize,
    pub failed: usize,
    pub kept_live: usize,
}

/// The kernel start time (field 22) in the contents of `/proc/<pid>/stat`.
pub fn parse_start_ticks(stat: &str) -> Option<u64> {
    crate::proc_fs::process_start_time_from_stat(stat)
}
pub fn process_start_ticks(pid: u32) -> Option<u64> {
    parse_start_ticks(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}
pub fn is_alive(pid: u32, start_ticks: u64) -> bool {
    process_start_ticks(pid) == Some(start_ticks)
}

impl Journal {
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            lock_budget: SWEEP_LOCK_BUDGET,
        }
    }

    /// The same journal, waiting at most `budget` for another writer's lock.
    pub fn with_lock_budget(self, budget: Duration) -> Self {
        Self {
            lock_budget: budget,
            ..self
        }
    }
    pub fn from_env() -> Option<Self> {
        let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
        dir.is_absolute().then(|| Self::at(dir.join("goat-cu")))
    }
    pub fn ensure_dir(&self) -> Result<()> {
        match fs::DirBuilder::new().mode(0o700).create(&self.dir) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
        let meta = fs::symlink_metadata(&self.dir)?;
        if !meta.is_dir()
            || meta.file_type().is_symlink()
            || meta.uid() != unsafe { libc::geteuid() }
        {
            bail!("unsafe journal directory");
        }
        if meta.mode() & 0o7777 != 0o700 {
            fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
    pub fn with_locked<R>(&self, f: impl FnOnce(&mut State) -> R) -> Result<R> {
        self.ensure_dir()?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.dir.join(LOCK_FILE))?;
        lock_within(&lock, self.lock_budget)?;
        let path = self.dir.join(JOURNAL_FILE);
        let mut state = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(mut file) => {
                let mut data = Vec::new();
                file.read_to_end(&mut data)?;
                match serde_json::from_slice::<State>(&data) {
                    Ok(s) if s.version == 1 => s,
                    _ => {
                        let secs = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
                        fs::rename(
                            &path,
                            self.dir.join(format!("held-journal.json.corrupt-{secs}")),
                        )?;
                        tracing::warn!("quarantined corrupt held-input journal");
                        State::default()
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(e) => return Err(e.into()),
        };
        let before = state.clone();
        let result = f(&mut state);
        if state != before {
            let tmp = self.dir.join(format!(
                "held-journal.json.tmp-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let write_result = (|| -> Result<()> {
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&tmp)?;
                file.write_all(&serde_json::to_vec(&state)?)?;
                file.sync_all()?;
                fs::rename(&tmp, &path)?;
                File::open(&self.dir)?.sync_all()?;
                Ok(())
            })();
            if write_result.is_err() {
                let _ = fs::remove_file(&tmp);
            }
            write_result?;
        }
        Ok(result)
    }
    fn identity() -> Result<(u32, u64)> {
        let pid = std::process::id();
        Ok((
            pid,
            process_start_ticks(pid).ok_or_else(|| anyhow!("cannot read process start time"))?,
        ))
    }
    pub fn record_press(&self, backend: Backend, display: Option<&str>, held: Held) -> Result<()> {
        let (pid, start_ticks) = Self::identity()?;
        self.with_locked(|s| {
            let entry = if let Some(i) = s.entries.iter().position(|e| {
                e.pid == pid
                    && e.start_ticks == start_ticks
                    && e.backend == backend
                    && e.display.as_deref() == display
            }) {
                &mut s.entries[i]
            } else {
                s.entries.push(Entry {
                    pid,
                    start_ticks,
                    backend,
                    display: display.map(str::to_owned),
                    keys: vec![],
                    buttons: vec![],
                });
                s.entries.last_mut().unwrap()
            };
            let (list, code) = match held {
                Held::Key(c) => (&mut entry.keys, c),
                Held::Button(c) => (&mut entry.buttons, c),
            };
            if !list.contains(&code) {
                list.push(code);
            }
        })
    }
    pub fn record_release(
        &self,
        backend: Backend,
        display: Option<&str>,
        held: Held,
    ) -> Result<()> {
        self.record_releases(backend, display, &[held])
    }
    /// Forget every key and button in `held` in one journal write.
    pub fn record_releases(
        &self,
        backend: Backend,
        display: Option<&str>,
        held: &[Held],
    ) -> Result<()> {
        if held.is_empty() {
            return Ok(());
        }
        let (pid, start_ticks) = Self::identity()?;
        self.with_locked(|s| {
            for e in &mut s.entries {
                if e.pid == pid
                    && e.start_ticks == start_ticks
                    && e.backend == backend
                    && e.display.as_deref() == display
                {
                    for held in held {
                        let (list, code) = match *held {
                            Held::Key(c) => (&mut e.keys, c),
                            Held::Button(c) => (&mut e.buttons, c),
                        };
                        list.retain(|&c| c != code);
                    }
                }
            }
            s.entries.retain(|e| {
                !(e.pid == pid
                    && e.start_ticks == start_ticks
                    && e.backend == backend
                    && e.display.as_deref() == display
                    && e.keys.is_empty()
                    && e.buttons.is_empty())
            });
        })
    }
    pub fn clear_own(&self, backend: Backend) -> Result<()> {
        let (pid, ticks) = Self::identity()?;
        self.with_locked(|s| {
            s.entries
                .retain(|e| !(e.pid == pid && e.start_ticks == ticks && e.backend == backend))
        })
    }
    /// Release, then forget, what processes that are gone left held. A key or
    /// button that a live entry also holds on the same display is not
    /// released: X11 key and button state is one per display, so that
    /// release would end the live hold. (A key the user happens to hold down
    /// physically at that moment cannot be told apart in that state; the
    /// sweep runs once, at startup.)
    pub fn sweep_abandoned(&self, releaser: &mut impl Releaser) -> Result<SweepReport> {
        self.with_locked(|s| {
            let alive: Vec<bool> = s
                .entries
                .iter()
                .map(|e| is_alive(e.pid, e.start_ticks))
                .collect();
            let held_live: std::collections::HashSet<(Backend, Option<String>, bool, u32)> = s
                .entries
                .iter()
                .zip(&alive)
                .filter(|(_, alive)| **alive)
                .flat_map(|(e, _)| {
                    let keys = e
                        .keys
                        .iter()
                        .map(|&c| (e.backend, e.display.clone(), true, c));
                    let buttons = e
                        .buttons
                        .iter()
                        .map(|&c| (e.backend, e.display.clone(), false, c));
                    keys.chain(buttons).collect::<Vec<_>>()
                })
                .collect();
            let mut report = SweepReport::default();
            let mut alive = alive.into_iter();
            s.entries.retain(|e| {
                if alive.next().unwrap_or(true) {
                    report.kept_live += 1;
                    return true;
                }
                let not_live = |key: bool| {
                    let held_live = &held_live;
                    move |code: &u32| {
                        !held_live.contains(&(e.backend, e.display.clone(), key, *code))
                    }
                };
                let abandoned = Entry {
                    keys: e.keys.iter().copied().filter(not_live(true)).collect(),
                    buttons: e.buttons.iter().copied().filter(not_live(false)).collect(),
                    ..e.clone()
                };
                if abandoned.keys.is_empty() && abandoned.buttons.is_empty() {
                    report.released += 1;
                    return false;
                }
                match releaser.release(&abandoned) {
                    Ok(()) => {
                        report.released += 1;
                        false
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to release abandoned input");
                        report.failed += 1;
                        true
                    }
                }
            });
            report
        })
    }
}

/// The journal this process writes, under `$XDG_RUNTIME_DIR/goat-cu`; none
/// when the runtime directory is unset. Unit tests never touch the user's
/// journal.
fn global() -> Option<&'static Journal> {
    static GLOBAL: std::sync::OnceLock<Option<Journal>> = std::sync::OnceLock::new();
    GLOBAL
        .get_or_init(|| {
            if cfg!(test) {
                None
            } else {
                Journal::from_env().map(|journal| journal.with_lock_budget(NOTE_LOCK_BUDGET))
            }
        })
        .as_ref()
}

/// Record one press, or the release of everything in `held` at once. Best
/// effort: input never waits on or fails because of the journal, which only
/// helps a later start recover from a crash. The first failure is logged.
fn note(backend: Backend, press: bool, held: &[Held]) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if held.is_empty() {
        return;
    }
    let Some(journal) = global() else {
        return;
    };
    let display = match backend {
        Backend::Xtest => std::env::var("DISPLAY").ok(),
        Backend::Libei => None,
    };
    let result = if press {
        held.iter()
            .try_for_each(|&held| journal.record_press(backend, display.as_deref(), held))
    } else {
        journal.record_releases(backend, display.as_deref(), held)
    };
    if let Err(error) = result {
        if !WARNED.swap(true, Ordering::Relaxed) {
            tracing::warn!("held-input journal unavailable: {error:#}");
        }
    }
}

/// What the journal records for an XTest key (`key`) or button. Wheel and
/// side buttons (4 and up) are released in the same breath as they are
/// pressed, so only keys and buttons 1 to 3 are recorded.
pub(crate) fn xtest_held(key: bool, code: u8) -> Option<Held> {
    let code = u32::from(code);
    if key {
        Some(Held::Key(code))
    } else {
        (1..=3).contains(&code).then_some(Held::Button(code))
    }
}

/// A released XTest key (`true`) or button, with the press generation of its
/// code when the release went out (see [`release_ticket`]).
pub(crate) type XtestRelease = (bool, u8, u64);

/// One XTest key's or button's presses in this process, on any route,
/// connection or thread: how many have begun, and how many of those are
/// not yet sent.
#[derive(Clone, Copy, Debug, Default)]
struct Presses {
    generation: u64,
    unsent: u32,
}

type PressTable = std::collections::HashMap<(bool, u8), Presses>;

/// Beginning and recording a press, taking a release ticket and confirming
/// a release all happen under this lock, so a confirmation can tell that a
/// press of the same code began after its ticket was taken.
fn presses() -> std::sync::MutexGuard<'static, PressTable> {
    static PRESSES: std::sync::OnceLock<std::sync::Mutex<PressTable>> = std::sync::OnceLock::new();
    PRESSES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// An XTest press begun with [`begin_xtest_press`] and not yet sent. Until
/// [`PendingPress::sent`], every release ticket of its code is stale; if it
/// is dropped unsent, its reservation is given up.
pub(crate) struct PendingPress {
    key: bool,
    code: u8,
    settled: bool,
}

impl PendingPress {
    /// The press went to the X server: record it in the journal. Sending
    /// also advances the code's generation, so a release ticket taken before
    /// this press went out is stale even if the press began earlier. Returns
    /// the generation now: the ticket for this press's own release.
    pub(crate) fn sent(mut self) -> u64 {
        let mut presses = presses();
        let state = presses.entry((self.key, self.code)).or_default();
        state.unsent = state.unsent.saturating_sub(1);
        state.generation += 1;
        let generation = state.generation;
        if let Some(held) = xtest_held(self.key, self.code) {
            note(Backend::Xtest, true, &[held]);
        }
        self.settled = true;
        generation
    }
}

impl Drop for PendingPress {
    fn drop(&mut self) {
        if !self.settled {
            if let Some(state) = presses().get_mut(&(self.key, self.code)) {
                state.unsent = state.unsent.saturating_sub(1);
            }
        }
    }
}

/// An XTest key (`key`) or button press is about to go to the X server.
/// Call before sending it: from here on, every older release ticket of the
/// code is stale, and so is any ticket taken before it is sent, whatever
/// order the server takes connections in.
pub(crate) fn begin_xtest_press(key: bool, code: u8) -> PendingPress {
    let mut presses = presses();
    let state = presses.entry((key, code)).or_default();
    state.generation += 1;
    state.unsent += 1;
    PendingPress {
        key,
        code,
        settled: false,
    }
}

/// The release of an XTest key (`key`) or button is about to go out: it
/// carries the code's current press generation until it is confirmed. Take
/// it before sending, so a press that begins after it makes it stale. Taken
/// while a press of the code is begun but unsent, it is stale already (no
/// generation is 0 once a press has begun).
pub(crate) fn release_ticket(key: bool, code: u8) -> XtestRelease {
    let state = presses().get(&(key, code)).copied().unwrap_or_default();
    let generation = if state.unsent > 0 {
        0
    } else {
        state.generation
    };
    (key, code, generation)
}

/// A round trip showed the X server processed these releases: they leave
/// the journal in one write, except a code pressed again since its release
/// went out, which is held anew.
pub(crate) fn note_xtest_releases(released: impl IntoIterator<Item = XtestRelease>) {
    let presses = presses();
    let held = current_releases(&presses, released);
    note(Backend::Xtest, false, &held);
}

/// What `released` still clears from the journal given the press
/// `table`.
fn current_releases(
    table: &PressTable,
    released: impl IntoIterator<Item = XtestRelease>,
) -> Vec<Held> {
    released
        .into_iter()
        .filter(|&(key, code, ticket)| {
            // Not pressed since the ticket, and no press begun but unsent,
            // which may yet reach the server after this release.
            let state = table.get(&(key, code)).copied().unwrap_or_default();
            state.generation == ticket && state.unsent == 0
        })
        .filter_map(|(key, code, _)| xtest_held(key, code))
        .collect()
}

/// A libei key or button press or release went to the EIS server.
#[cfg(feature = "portal-input")]
pub(crate) fn note_libei(press: bool, key: bool, code: u32) {
    note(
        Backend::Libei,
        press,
        &[if key {
            Held::Key(code)
        } else {
            Held::Button(code)
        }],
    );
}

/// Releases what dead drivers left held.
///
/// - XTest: on the entry's X display, only the journaled keys and buttons
///   that are down right now are released ([`x11_releases`]), so nothing
///   the server already let go of gets a stray release.
/// - libei: an EIS server releases a client's devices when the client
///   disconnects, which a dead process always has, so nothing is left to
///   send and no portal session is opened for it.
pub struct SystemReleaser;

impl Releaser for SystemReleaser {
    fn release(&mut self, entry: &Entry) -> Result<()> {
        match entry.backend {
            Backend::Libei => Ok(()),
            Backend::Xtest => release_xtest(entry),
        }
    }
}

fn release_xtest(entry: &Entry) -> Result<()> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{ConnectionExt as _, BUTTON_RELEASE_EVENT, KEY_RELEASE_EVENT};
    use x11rb::protocol::xtest::ConnectionExt as _;
    let (conn, screen) = x11rb::rust_connection::RustConnection::connect(entry.display.as_deref())?;
    let root = conn.setup().roots[screen].root;
    let keymap = conn.query_keymap()?.reply()?;
    let pointer = conn.query_pointer(root)?.reply()?;
    let (keys, buttons) = x11_releases(
        &entry.keys,
        &entry.buttons,
        &keymap.keys,
        u16::from(pointer.mask),
    );
    for code in keys {
        conn.xtest_fake_input(KEY_RELEASE_EVENT, code as u8, 0, x11rb::NONE, 0, 0, 0)?;
    }
    for button in buttons {
        conn.xtest_fake_input(BUTTON_RELEASE_EVENT, button as u8, 0, x11rb::NONE, 0, 0, 0)?;
    }
    conn.get_input_focus()?.reply()?;
    Ok(())
}

static STARTUP_SWEEP: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// Run [`sweep_at_startup`] once per process. Every route that sends input
/// calls this before its first event, so a process that never started the
/// standalone daemon (an embedded or in-process registry) still recovers
/// what a driver that died left held. It must run before this process
/// presses anything: the sweep keeps only keys a live entry holds, and a
/// press this process sent but has not journaled yet would be released.
/// Commands that only list or describe tools send no input and never get here.
pub fn ensure_startup_sweep() {
    STARTUP_SWEEP.get_or_init(|| {
        sweep_at_startup();
    });
}

#[cfg(test)]
pub(crate) fn startup_sweep_ran() -> bool {
    STARTUP_SWEEP.get().is_some()
}

/// Startup recovery: release what drivers that died left held, and forget
/// them. Cheap when there is no journal. Entries whose release failed stay
/// for the next start. Prefer [`ensure_startup_sweep`], which runs it once.
pub fn sweep_at_startup() -> Option<SweepReport> {
    let journal = global()?.clone().with_lock_budget(SWEEP_LOCK_BUDGET);
    if !journal.dir.join(JOURNAL_FILE).exists() {
        return None;
    }
    match journal.sweep_abandoned(&mut SystemReleaser) {
        Ok(report) => {
            if report.released + report.failed > 0 {
                tracing::info!(
                    released = report.released,
                    failed = report.failed,
                    kept_live = report.kept_live,
                    "released input left held by a driver that exited"
                );
            }
            Some(report)
        }
        Err(error) => {
            tracing::warn!("held-input journal sweep failed: {error:#}");
            None
        }
    }
}

pub fn x11_releases(
    held_keys: &[u32],
    held_buttons: &[u32],
    keys_down: &[u8; 32],
    button_mask: u16,
) -> (Vec<u32>, Vec<u32>) {
    (
        held_keys
            .iter()
            .copied()
            .filter(|&c| c < 256 && keys_down[(c / 8) as usize] & (1 << (c % 8)) != 0)
            .collect(),
        held_buttons
            .iter()
            .copied()
            .filter(|&c| (1..=5).contains(&c) && button_mask & (1 << (c + 7)) != 0)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::process::Command;

    #[test]
    fn parsing_and_liveness() {
        let stat = format!(
            "123 (a) b) S {} 987 0",
            (1..=18)
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join(" ")
        );
        assert_eq!(parse_start_ticks(&stat), Some(987));
        let pid = std::process::id();
        let ticks = process_start_ticks(pid).unwrap();
        assert!(is_alive(pid, ticks));
        assert!(!is_alive(pid, ticks + 1));
        let mut child = Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        assert!(!is_alive(dead, 0));
    }
    #[test]
    fn permissions_symlinks_and_roundtrip() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("journal");
        let j = Journal::at(&dir);
        j.ensure_dir().unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        j.ensure_dir().unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        j.record_press(Backend::Xtest, Some(":0"), Held::Key(12))
            .unwrap();
        j.record_press(Backend::Xtest, Some(":0"), Held::Key(12))
            .unwrap();
        j.record_press(Backend::Xtest, Some(":0"), Held::Button(1))
            .unwrap();
        let state = j.with_locked(|s| s.clone()).unwrap();
        assert_eq!(state.entries[0].keys, vec![12]);
        for name in ["held-journal.lock", "held-journal.json"] {
            assert_eq!(fs::metadata(dir.join(name)).unwrap().mode() & 0o777, 0o600);
        }
        j.record_release(Backend::Xtest, Some(":0"), Held::Key(12))
            .unwrap();
        j.record_release(Backend::Xtest, Some(":0"), Held::Button(1))
            .unwrap();
        assert!(j.with_locked(|s| s.entries.is_empty()).unwrap());
        assert!(!fs::read_dir(&dir).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".tmp-")));
        let link = temp.path().join("link");
        symlink(&dir, &link).unwrap();
        assert!(Journal::at(link).ensure_dir().is_err());
        fs::remove_file(dir.join("held-journal.json")).unwrap();
        let target = temp.path().join("target");
        fs::write(&target, "untouched").unwrap();
        symlink(&target, dir.join("held-journal.json")).unwrap();
        assert!(j.record_press(Backend::Xtest, None, Held::Key(1)).is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "untouched");
    }
    #[test]
    fn concurrent_writes_and_corruption() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("journal");
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    let j = Journal::at(dir);
                    for k in 0..50 {
                        j.record_press(Backend::Libei, None, Held::Key(i * 50 + k))
                            .unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let j = Journal::at(&dir);
        assert_eq!(j.with_locked(|s| s.entries[0].keys.len()).unwrap(), 400);
        fs::write(dir.join("held-journal.json"), "bad").unwrap();
        assert!(j.with_locked(|s| s.entries.is_empty()).unwrap());
        assert!(fs::read_dir(dir).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".corrupt-")));
    }
    #[test]
    fn sweep_and_x11() {
        struct Mock(Vec<u32>);
        impl Releaser for Mock {
            fn release(&mut self, e: &Entry) -> Result<()> {
                self.0.push(e.keys[0]);
                if e.keys[0] == 2 {
                    bail!("failure")
                } else {
                    Ok(())
                }
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let j = Journal::at(temp.path().join("journal"));
        let mut child = Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let pid = std::process::id();
        let ticks = process_start_ticks(pid).unwrap();
        j.with_locked(|s| {
            for (p, t, key) in [(dead, 0, 1), (dead, 0, 2), (pid, ticks, 3)] {
                s.entries.push(Entry {
                    pid: p,
                    start_ticks: t,
                    backend: Backend::Xtest,
                    display: None,
                    keys: vec![key],
                    buttons: vec![],
                });
            }
        })
        .unwrap();
        let mut mock = Mock(vec![]);
        assert_eq!(
            j.sweep_abandoned(&mut mock).unwrap(),
            SweepReport {
                released: 1,
                failed: 1,
                kept_live: 1
            }
        );
        assert_eq!(mock.0, vec![1, 2]);
        assert_eq!(j.with_locked(|s| s.entries.len()).unwrap(), 2);
        let mut keys = [0; 32];
        keys[1] = 2;
        keys[31] = 128;
        assert_eq!(
            x11_releases(
                &[9, 8, 255, 256],
                &[0, 1, 2, 5, 6],
                &keys,
                (1 << 8) | (1 << 12)
            ),
            (vec![9, 255], vec![1, 5])
        );
    }
}

#[cfg(test)]
mod system_releaser_tests {
    use super::*;

    #[test]
    fn a_dead_libei_client_is_forgotten_without_sending_anything() {
        let temp = tempfile::tempdir().unwrap();
        let journal = Journal::at(temp.path().join("journal"));
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        journal
            .with_locked(|state| {
                state.entries.push(Entry {
                    pid: dead,
                    start_ticks: 0,
                    backend: Backend::Libei,
                    display: None,
                    keys: vec![42],
                    buttons: vec![272],
                })
            })
            .unwrap();
        let report = journal.sweep_abandoned(&mut SystemReleaser).unwrap();
        assert_eq!(
            report,
            SweepReport {
                released: 1,
                failed: 0,
                kept_live: 0
            }
        );
        assert!(journal
            .with_locked(|state| state.entries.is_empty())
            .unwrap());
    }

    #[test]
    fn unit_tests_never_write_the_users_journal() {
        assert!(global().is_none());
        begin_xtest_press(true, 50).sent();
    }

    #[test]
    fn a_release_confirmed_after_a_newer_press_clears_nothing() {
        // Codes no other test presses.
        let key = release_ticket(true, 201);
        let button = release_ticket(false, 3);
        // The key is pressed again, on any route, before the round trip.
        begin_xtest_press(true, 201).sent();
        // A press's own release ticket comes from its send; a press begun or
        // sent later elsewhere makes it stale, and the latest stays current.
        let mine = begin_xtest_press(true, 202);
        // Another press begins (even before either press is recorded).
        let other = begin_xtest_press(true, 202);
        let mine_ticket = mine.sent();
        other.sent();
        let latest_ticket = begin_xtest_press(true, 203).sent();
        // A release ticket taken while a press is begun but unsent is stale:
        // that press may reach the server after the release.
        let racing = begin_xtest_press(true, 204);
        let early = release_ticket(true, 204);
        racing.sent();
        let late = release_ticket(true, 204);
        // A press whose send failed gives up its reservation.
        drop(begin_xtest_press(true, 209));
        let after_failure = release_ticket(true, 209);
        let table = presses();
        assert_eq!(
            current_releases(&table, [key, button]),
            vec![Held::Button(3)]
        );
        assert!(current_releases(&table, [(true, 202, mine_ticket)]).is_empty());
        assert_eq!(
            current_releases(&table, [(true, 203, latest_ticket)]),
            vec![Held::Key(203)]
        );
        assert!(current_releases(&table, [early]).is_empty());
        assert_eq!(current_releases(&table, [late]), vec![Held::Key(204)]);
        assert_eq!(
            current_releases(&table, [after_failure]),
            vec![Held::Key(209)]
        );
        drop(table);

        // Press A begins and stalls unsent; press B of the same key goes out
        // and is released with its own ticket. B's confirmation must not
        // clear the key while A may still reach the server.
        let stalled = begin_xtest_press(true, 214);
        let pressed = begin_xtest_press(true, 214);
        let own = (true, 214, pressed.sent());
        assert!(current_releases(&presses(), [own]).is_empty());
        // A then goes out after B's release: still not cleared, as the
        // server may take A's press after B's release.
        stalled.sent();
        assert!(current_releases(&presses(), [own]).is_empty());
    }
}

#[cfg(test)]
mod review_round_two_tests {
    use super::*;

    struct Recorder(Vec<Entry>);
    impl Releaser for Recorder {
        fn release(&mut self, entry: &Entry) -> Result<()> {
            self.0.push(entry.clone());
            Ok(())
        }
    }

    fn reaped_pid() -> u32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[test]
    fn the_sweep_never_releases_what_a_live_driver_holds_on_the_same_display() {
        let temp = tempfile::tempdir().unwrap();
        let journal = Journal::at(temp.path().join("journal"));
        let dead = reaped_pid();
        let me = std::process::id();
        let ticks = process_start_ticks(me).unwrap();
        let entry = |pid, start_ticks, display: &str, keys: Vec<u32>, buttons: Vec<u32>| Entry {
            pid,
            start_ticks,
            backend: Backend::Xtest,
            display: Some(display.to_owned()),
            keys,
            buttons,
        };
        journal
            .with_locked(|state| {
                state
                    .entries
                    .push(entry(dead, 0, ":0", vec![37, 50], vec![1]));
                state
                    .entries
                    .push(entry(me, ticks, ":0", vec![37], vec![1]));
                // Only the same display shares key state.
                state.entries.push(entry(dead, 0, ":1", vec![37], vec![]));
                // A dead entry whose every key is held live sends nothing.
                state.entries.push(entry(dead, 0, ":0", vec![37], vec![]));
            })
            .unwrap();
        let mut recorder = Recorder(Vec::new());
        let report = journal.sweep_abandoned(&mut recorder).unwrap();
        assert_eq!(
            report,
            SweepReport {
                released: 3,
                failed: 0,
                kept_live: 1
            }
        );
        assert_eq!(recorder.0.len(), 2, "{:?}", recorder.0);
        assert_eq!(recorder.0[0].keys, vec![50]);
        assert!(recorder.0[0].buttons.is_empty());
        assert_eq!(recorder.0[1].display.as_deref(), Some(":1"));
        assert_eq!(recorder.0[1].keys, vec![37]);
    }

    #[test]
    fn recording_gives_up_quickly_when_another_writer_holds_the_lock() {
        assert!(
            NOTE_LOCK_BUDGET <= Duration::from_millis(100),
            "input waits at most this"
        );
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("journal");
        let journal = Journal::at(&dir).with_lock_budget(NOTE_LOCK_BUDGET);
        journal.ensure_dir().unwrap();
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(dir.join(LOCK_FILE))
            .unwrap();
        assert_eq!(unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_EX) }, 0);
        let started = std::time::Instant::now();
        let result = journal.record_press(Backend::Xtest, None, Held::Key(9));
        assert!(result.is_err(), "the record is skipped");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "waited {:?}",
            started.elapsed()
        );
        drop(holder);
        journal
            .record_press(Backend::Xtest, None, Held::Key(9))
            .unwrap();
    }

    #[test]
    fn left_and_right_evdev_modifiers_are_tracked_and_recovered_independently() {
        use cua_driver_core::modifiers::{
            EVDEV_KEY_LEFTALT, EVDEV_KEY_LEFTCTRL, EVDEV_KEY_LEFTMETA, EVDEV_KEY_LEFTSHIFT,
            EVDEV_KEY_RIGHTALT, EVDEV_KEY_RIGHTCTRL, EVDEV_KEY_RIGHTMETA, EVDEV_KEY_RIGHTSHIFT,
        };

        let temp = tempfile::tempdir().unwrap();
        let journal = Journal::at(temp.path().join("journal"));
        let all = [
            EVDEV_KEY_LEFTSHIFT,
            EVDEV_KEY_RIGHTSHIFT,
            EVDEV_KEY_LEFTCTRL,
            EVDEV_KEY_RIGHTCTRL,
            EVDEV_KEY_LEFTALT,
            EVDEV_KEY_RIGHTALT,
            EVDEV_KEY_LEFTMETA,
            EVDEV_KEY_RIGHTMETA,
        ];
        for code in all {
            journal
                .record_press(Backend::Libei, None, Held::Key(code))
                .unwrap();
        }
        // Release right shift; left shift and the remaining 6 side-specific modifiers remain held.
        journal
            .record_release(Backend::Libei, None, Held::Key(EVDEV_KEY_RIGHTSHIFT))
            .unwrap();
        let state = journal.with_locked(|s| s.clone()).unwrap();
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.entries[0].keys.len(), 7);
        assert!(state.entries[0].keys.contains(&EVDEV_KEY_LEFTSHIFT));
        assert!(!state.entries[0].keys.contains(&EVDEV_KEY_RIGHTSHIFT));
        assert!(state.entries[0].keys.contains(&EVDEV_KEY_RIGHTCTRL));
        assert!(state.entries[0].keys.contains(&EVDEV_KEY_RIGHTALT));
        assert!(state.entries[0].keys.contains(&EVDEV_KEY_RIGHTMETA));
    }
}
