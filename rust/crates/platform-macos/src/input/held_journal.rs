//! A crash-safe record of keys and buttons the driver holds down.
//!
//! Key and pointer delivery release what they pressed when they return or
//! unwind. A process killed between a HID down and its up cannot, and the
//! key or button would stay down for the whole system. Every HID down is
//! journaled before it is posted and cleared after its up posted, in a file
//! per process that survives the process. The next driver start releases
//! whatever a dead process left journaled and the system still reports down.
//!
//! Only HID-stream input is journaled: input posted to one process does not
//! change what the system considers held. Writes replace the file atomically
//! (temporary file, then rename) without syncing it, since the case covered is
//! the process dying, not the machine.

use core_graphics::{
    event::{CGEvent, CGEventTapLocation, CGEventType, CGMouseButton},
    event_source::{CGEventSource, CGEventSourceStateID},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) enum HeldInput {
    Key { code: u16 },
    Button { button: HeldButton },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) enum HeldButton {
    Left,
    Right,
    Other,
}

/// The process a journal belongs to. The start time tells a reused pid apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Owner {
    pub(crate) pid: i32,
    pub(crate) start_time: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    owner: Owner,
    held: Vec<HeldInput>,
}

/// One process's journal: a hold count per input, persisted on every change.
pub(crate) struct Journal {
    path: PathBuf,
    owner: Owner,
    counts: BTreeMap<HeldInput, u32>,
}
impl Journal {
    pub(crate) fn new(path: PathBuf, owner: Owner) -> Self {
        Self {
            path,
            owner,
            counts: BTreeMap::new(),
        }
    }
    /// Persist under a shared lock on the journal directory, so a sweep in
    /// another driver process never reads live journals between this write
    /// and its own releases.
    fn persist(&self) -> io::Result<()> {
        let dir = self.path.parent().unwrap_or(Path::new("."));
        with_dir_lock(dir, false, || self.persist_unlocked())
    }

    fn persist_unlocked(&self) -> io::Result<()> {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;

        if self.counts.is_empty() {
            return match fs::remove_file(&self.path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                result => result,
            };
        }
        if let Some(parent) = self.path.parent() {
            ensure_private_dir(parent)?;
        }
        let mut tmp = self.path.as_os_str().to_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let bytes = serde_json::to_vec(&Record {
            owner: self.owner,
            held: self.held(),
        })
        .map_err(io::Error::other)?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        // SAFETY: `file` holds an open descriptor to the verified non-symlink temp file.
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
            return Err(io::Error::last_os_error());
        }
        file.write_all(&bytes)?;
        drop(file);
        fs::rename(tmp, &self.path)
    }
    pub(crate) fn note_down(&mut self, input: HeldInput) -> io::Result<()> {
        let n = self.counts.entry(input).or_default();
        *n = n
            .checked_add(1)
            .ok_or_else(|| io::Error::other("held count overflow"))?;
        self.persist()
    }
    pub(crate) fn note_up(&mut self, input: HeldInput) -> io::Result<()> {
        if let Some(n) = self.counts.get_mut(&input) {
            *n -= 1;
            if *n == 0 {
                self.counts.remove(&input);
            }
            self.persist()?;
        }
        Ok(())
    }
    pub(crate) fn held(&self) -> Vec<HeldInput> {
        self.counts.keys().copied().collect()
    }

    /// Release every currently held input recorded in this journal using
    /// `release_fn`, removing each released input and persisting the update.
    pub(crate) fn release_all(&mut self, mut release_fn: impl FnMut(HeldInput) -> bool) -> Vec<HeldInput> {
        let mut released = Vec::new();
        for input in self.counts.keys().copied().collect::<Vec<_>>() {
            if release_fn(input) {
                self.counts.remove(&input);
                released.push(input);
            }
        }
        if !released.is_empty() {
            if let Err(e) = self.persist() {
                tracing::warn!(%e, "held input journal persist after release_all failed");
            }
        }
        released
    }

    /// Replace `path` with a journal holding exactly `inputs`, in one write.
    fn replace_with(path: PathBuf, owner: Owner, inputs: &[HeldInput]) -> io::Result<()> {
        let mut journal = Self::new(path, owner);
        for &input in inputs {
            journal.counts.insert(input, 1);
        }
        // The sweep that calls this already holds the directory lock.
        journal.persist_unlocked()
    }
}

/// Ensure `dir` exists as a real (non-symlink) directory with `0o700` mode.
fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    match fs::DirBuilder::new().recursive(true).mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let dir_fd = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(dir)?;
    // SAFETY: `dir_fd` is an open descriptor to a verified non-symlink directory.
    if unsafe { libc::fchmod(dir_fd.as_raw_fd(), 0o700) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Read a journal file without following symlinks.
fn read_no_follow(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    Ok(buf)
}

/// Run `f` holding an advisory lock on `dir`: exclusive for a sweep, shared
/// for a journal write. Writers in several processes do not block each
/// other; a sweep waits for them and they wait for it.
fn with_dir_lock<T>(
    dir: &Path,
    exclusive: bool,
    f: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    ensure_private_dir(dir)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(".lock"))?;
    // SAFETY: `lock` holds an open descriptor to the verified non-symlink lock file.
    if unsafe { libc::fchmod(lock.as_raw_fd(), 0o600) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let operation = if exclusive {
        libc::LOCK_EX
    } else {
        libc::LOCK_SH
    };
    // SAFETY: the descriptor is open for the call; closing it releases the lock.
    if unsafe { libc::flock(lock.as_raw_fd(), operation) } != 0 {
        return Err(io::Error::last_os_error());
    }
    f()
}

/// What a sweep did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SweepOutcome {
    pub(crate) released: usize,
    /// Inputs whose release could not be posted; they stay journaled.
    pub(crate) unreleased: usize,
}

/// Release what dead processes left journaled in `dir` and remove their
/// journals. A live owner's journal is left alone; an unreadable one is
/// removed. Only inputs `still_down` reports as held are released, so a key
/// that came up since is not released again. An input whose release could
/// not be posted stays in the journal for the next sweep.
pub(crate) fn sweep_orphans(
    dir: &Path,
    is_live: &dyn Fn(&Owner) -> bool,
    still_down: &dyn Fn(HeldInput) -> bool,
    release: &mut dyn FnMut(HeldInput) -> bool,
) -> SweepOutcome {
    match with_dir_lock(dir, true, || {
        Ok(sweep_locked(dir, is_live, still_down, release))
    }) {
        Ok(outcome) => outcome,
        Err(e) => {
            tracing::warn!(%e, "held input sweep could not lock the journal directory");
            SweepOutcome::default()
        }
    }
}

fn sweep_locked(
    dir: &Path,
    is_live: &dyn Fn(&Owner) -> bool,
    still_down: &dyn Fn(HeldInput) -> bool,
    release: &mut dyn FnMut(HeldInput) -> bool,
) -> SweepOutcome {
    let mut outcome = SweepOutcome::default();
    let Ok(entries) = fs::read_dir(dir) else {
        return outcome;
    };
    let journals: Vec<(PathBuf, Option<Record>)> = entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("held-") && name.ends_with(".json")
        })
        .map(|entry| {
            let path = entry.path();
            let record = read_no_follow(&path)
                .ok()
                .and_then(|b| serde_json::from_slice::<Record>(&b).ok());
            (path, record)
        })
        .collect();
    // A live driver may hold the same input a dead one left journaled; it
    // stays down for the live one and is retried once that hold ends.
    let (live, dead): (Vec<_>, Vec<_>) = journals
        .into_iter()
        .partition(|(_, record)| record.as_ref().is_some_and(|record| is_live(&record.owner)));
    let held_by_live: Vec<HeldInput> = live
        .into_iter()
        .filter_map(|(_, record)| record)
        .flat_map(|record| record.held)
        .collect();
    for (path, record) in dead {
        let mut unreleased = Vec::new();
        let owner = record.as_ref().map(|record| record.owner);
        if let Some(record) = record {
            for input in record.held {
                if held_by_live.contains(&input) {
                    unreleased.push(input);
                } else if still_down(input) {
                    if release(input) {
                        outcome.released += 1;
                    } else {
                        unreleased.push(input);
                    }
                }
            }
        }
        outcome.unreleased += unreleased.len();
        if let (Some(owner), false) = (owner, unreleased.is_empty()) {
            if let Err(e) = Journal::replace_with(path, owner, &unreleased) {
                tracing::warn!(%e, "failed to keep an unreleased held input journal");
            }
        } else if let Err(e) = fs::remove_file(path) {
            tracing::debug!(%e, "failed to remove held input journal");
        }
    }
    outcome
}
/// Unit tests never write the per-user journal.
#[cfg(not(test))]
fn directory() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join("Library/Caches/goat-cu/held-input"))
}

#[cfg(test)]
fn directory() -> Option<PathBuf> {
    None
}

static JOURNAL: LazyLock<Mutex<Option<Journal>>> = LazyLock::new(|| {
    let pid = std::process::id() as i32;
    let owner = Owner {
        pid,
        start_time: crate::process_identity::process_fingerprint(i64::from(pid))
            .and_then(|f| f.start_time),
    };
    // The start time keeps a reused pid from writing over a dead owner's file.
    let start = owner.start_time.unwrap_or_default();
    Mutex::new(
        directory().map(|dir| Journal::new(dir.join(format!("held-{pid}-{start}.json")), owner)),
    )
});
fn with_journal(f: impl FnOnce(&mut Journal) -> io::Result<()>) {
    let mut guard = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(j) = guard.as_mut() {
        if let Err(e) = f(j) {
            // Delivery goes on: its own release on return and unwind still
            // holds, only recovery after a killed process is lost.
            tracing::warn!(%e, "held input journal write failed; a crash could leave this input down");
        }
    }
}
/// Journal a HID down. Call it before posting the down: a failed post may
/// still have sent it.
pub(crate) fn note_down(input: HeldInput) {
    with_journal(|j| j.note_down(input));
}

/// Clear one hold of `input` after its up posted.
pub(crate) fn note_up(input: HeldInput) {
    with_journal(|j| j.note_up(input));
}

/// Release every input this process currently has journaled as held (used on
/// user-initiated abort cleanup). Returns the inputs whose release was posted.
pub(crate) fn release_own() -> Vec<HeldInput> {
    let mut guard = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(journal) = guard.as_mut() else {
        return Vec::new();
    };
    journal.release_all(release)
}

/// Post a HID up for `input`. False when the event could not be built.
fn release(input: HeldInput) -> bool {
    let Ok(source) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
        return false;
    };
    let event = match input {
        HeldInput::Key { code } => CGEvent::new_keyboard_event(source, code, false),
        HeldInput::Button { button } => {
            let Ok(pointer) = CGEvent::new(source.clone()) else {
                return false;
            };
            let (ty, button) = match button {
                HeldButton::Left => (CGEventType::LeftMouseUp, CGMouseButton::Left),
                HeldButton::Right => (CGEventType::RightMouseUp, CGMouseButton::Right),
                HeldButton::Other => (CGEventType::OtherMouseUp, CGMouseButton::Center),
            };
            CGEvent::new_mouse_event(source, ty, pointer.location(), button)
        }
    };
    let Ok(event) = event else {
        return false;
    };
    super::tag_synthetic_event(&event);
    super::hid_history::post(|| event.post(CGEventTapLocation::HID));
    true
}
#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventSourceKeyState(state: i32, key: u16) -> bool;
    fn CGEventSourceButtonState(state: i32, button: u32) -> bool;
}
/// How long the hardware must be untouched before the sweep releases
/// anything. The held state does not say who holds a key, so a person who
/// is typing or holding a key right now could have it released under them.
const SWEEP_IDLE_MS: u64 = 1_000;

/// Whether the sweep may release now, given the time since the last
/// physical input. An unreadable clock defers too.
fn sweep_allowed(physical_idle_ms: Option<u64>) -> bool {
    physical_idle_ms.is_some_and(|idle| idle >= SWEEP_IDLE_MS)
}

/// How often a deferred sweep is tried again.
const SWEEP_RETRY_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Default)]
struct SweepState {
    done: bool,
    last_attempt: Option<Instant>,
}

impl SweepState {
    /// Whether to try a sweep at `now`: not after one ran, and at most once
    /// per [`SWEEP_RETRY_INTERVAL`] while it keeps being deferred.
    fn due(&self, now: Instant) -> bool {
        !self.done
            && self
                .last_attempt
                .is_none_or(|last| now.duration_since(last) >= SWEEP_RETRY_INTERVAL)
    }
}

static SWEEP: Mutex<SweepState> = Mutex::new(SweepState {
    done: false,
    last_attempt: None,
});

/// Whether a journal `owner` is verified live against the current process's
/// start time. An absent `start_time` on either side cannot prove process
/// identity (PID reuse), so `(None, None)` never evaluates to `true`.
fn owner_matches_live_start_time(owner: &Owner, live_start_time: Option<u64>) -> bool {
    match (owner.start_time, live_start_time) {
        (Some(recorded), Some(live)) => recorded == live,
        (None, _) | (_, None) => false,
    }
}

/// Release what dead driver processes left held, once per process. Called at
/// tool registration and again before pointer and key actions until it has
/// run: while the person is using the hardware it is deferred, because the
/// held state does not say who holds an input. An input they press and
/// release meanwhile reads up again and is not released. A no-op in unit
/// tests, which have no journal directory.
pub(crate) fn sweep_if_pending() {
    let mut state = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if !state.due(now) {
        return;
    }
    state.last_attempt = Some(now);
    let Some(dir) = directory() else {
        state.done = true;
        return;
    };
    if !sweep_allowed(crate::tools::physical_input_idle_ms()) {
        tracing::debug!("held input sweep deferred: physical input is recent");
        return;
    }
    {
        let outcome = sweep_orphans(
            &dir,
            // A reused pid, this process's included, is live only with the
            // recorded start time.
            &|owner| {
                crate::process_identity::process_fingerprint(i64::from(owner.pid))
                    .is_some_and(|f| owner_matches_live_start_time(owner, f.start_time))
            },
            &|input| unsafe {
                match input {
                    HeldInput::Key { code } => CGEventSourceKeyState(1, code),
                    HeldInput::Button { button } => CGEventSourceButtonState(
                        1,
                        match button {
                            HeldButton::Left => 0,
                            HeldButton::Right => 1,
                            HeldButton::Other => 2,
                        },
                    ),
                }
            },
            &mut release,
        );
        // Inputs whose release could not be posted are tried again later.
        state.done = outcome.unreleased == 0;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn setup() -> (PathBuf, Owner) {
        (
            std::env::temp_dir().join(format!("held-journal-{}", uuid::Uuid::new_v4())),
            Owner {
                pid: 123,
                start_time: Some(4),
            },
        )
    }
    fn key(code: u16) -> HeldInput {
        HeldInput::Key { code }
    }
    #[test]
    fn refcount_and_roundtrip_and_empty() {
        let (dir, owner) = setup();
        let path = dir.join("held-123.json");
        let mut j = Journal::new(path.clone(), owner);
        j.note_down(key(1)).unwrap();
        j.note_down(key(1)).unwrap();
        let record: Record = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(record.owner, owner);
        assert_eq!(record.held, vec![key(1)]);
        j.note_up(key(2)).unwrap();
        j.note_up(key(1)).unwrap();
        assert_eq!(j.held(), vec![key(1)]);
        j.note_up(key(1)).unwrap();
        assert!(!path.exists());
        fs::remove_dir_all(dir).unwrap();
    }
    /// A person using the hardware right now could be holding a journaled
    /// key; the sweep waits for a quiet moment.
    #[test]
    fn the_sweep_waits_while_the_person_uses_the_hardware() {
        assert!(!sweep_allowed(Some(999)));
        assert!(!sweep_allowed(None));
        assert!(sweep_allowed(Some(1_000)));
    }

    /// A deferred sweep is tried again later in the same process, never more
    /// often than the retry interval and never after it ran.
    #[test]
    fn a_deferred_sweep_is_retried_until_it_runs() {
        let start = Instant::now();
        let mut state = SweepState::default();
        assert!(state.due(start));
        state.last_attempt = Some(start);
        assert!(!state.due(start + Duration::from_millis(1_999)));
        assert!(state.due(start + SWEEP_RETRY_INTERVAL));
        state.done = true;
        assert!(!state.due(start + Duration::from_secs(60)));
    }

    #[test]
    fn sweep_dead_live_and_corrupt() {
        let (dir, owner) = setup();
        let dead = dir.join("held-123.json");
        let live = dir.join("held-456.json");
        let corrupt = dir.join("held-789.json");
        let mut j = Journal::new(dead.clone(), owner);
        j.note_down(key(1)).unwrap();
        j.note_down(key(2)).unwrap();
        let mut l = Journal::new(live.clone(), Owner { pid: 456, ..owner });
        l.note_down(key(3)).unwrap();
        fs::write(&corrupt, b"bad").unwrap();
        let mut released = Vec::new();
        assert_eq!(
            sweep_orphans(&dir, &|o| o.pid == 456, &|i| i == key(1), &mut |i| {
                released.push(i);
                true
            }),
            SweepOutcome {
                released: 1,
                unreleased: 0
            }
        );
        assert_eq!(released, vec![key(1)]);
        assert!(!dead.exists());
        assert!(!corrupt.exists());
        assert!(live.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    /// An input whose release could not be posted stays journaled for the
    /// next sweep; the ones released are dropped from it.
    #[test]
    fn an_input_that_could_not_be_released_stays_journaled() {
        let (dir, owner) = setup();
        let dead = dir.join("held-123.json");
        let mut j = Journal::new(dead.clone(), owner);
        j.note_down(key(1)).unwrap();
        j.note_down(key(2)).unwrap();
        j.note_down(key(3)).unwrap();
        assert_eq!(
            sweep_orphans(&dir, &|_| false, &|_| true, &mut |i| i == key(1)),
            SweepOutcome {
                released: 1,
                unreleased: 2
            }
        );
        let record: Record = serde_json::from_slice(&fs::read(&dead).unwrap()).unwrap();
        assert_eq!(record.owner, owner);
        assert_eq!(record.held, vec![key(2), key(3)]);
        fs::remove_dir_all(dir).unwrap();
    }

    /// An input a live driver holds is not released for a dead driver that
    /// journaled the same input; it is kept and retried later.
    #[test]
    fn an_input_a_live_driver_holds_is_kept_for_later() {
        let (dir, owner) = setup();
        let dead = dir.join("held-123.json");
        let live = dir.join("held-456.json");
        let mut j = Journal::new(dead.clone(), owner);
        j.note_down(key(1)).unwrap();
        j.note_down(key(2)).unwrap();
        let mut l = Journal::new(live.clone(), Owner { pid: 456, ..owner });
        l.note_down(key(1)).unwrap();
        let mut released = Vec::new();
        assert_eq!(
            sweep_orphans(&dir, &|o| o.pid == 456, &|_| true, &mut |i| {
                released.push(i);
                true
            }),
            SweepOutcome {
                released: 1,
                unreleased: 1
            }
        );
        assert_eq!(released, vec![key(2)]);
        let record: Record = serde_json::from_slice(&fs::read(&dead).unwrap()).unwrap();
        assert_eq!(record.held, vec![key(1)]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn journal_enforces_private_modes_and_refuses_symlinks() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let (dir, owner) = setup();
        // Pre-create with permissive mode to verify existing dirs are tightened.
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();

        let path = dir.join("held-123-4.json");
        let mut j = Journal::new(path.clone(), owner);
        j.note_down(key(1)).unwrap();

        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(dir.join(".lock")).unwrap().mode() & 0o777,
            0o600
        );

        // A symlink at .tmp must be refused via O_NOFOLLOW instead of writing through it.
        let decoy = dir.join("decoy.txt");
        fs::write(&decoy, b"untouched").unwrap();
        let mut tmp = path.as_os_str().to_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        std::os::unix::fs::symlink(&decoy, &tmp).unwrap();
        assert!(j.note_down(key(2)).is_err());
        assert_eq!(fs::read(&decoy).unwrap(), b"untouched");
        fs::remove_file(&tmp).unwrap();

        // A symlink at .lock must be refused via O_NOFOLLOW.
        let lock = dir.join(".lock");
        fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink(&decoy, &lock).unwrap();
        assert!(j.note_down(key(3)).is_err());
        fs::remove_file(&lock).unwrap();

        // A symlinked journal directory itself must be refused via O_NOFOLLOW.
        let real_dir = std::env::temp_dir().join(format!("held-journal-real-{}", uuid::Uuid::new_v4()));
        let link_dir = std::env::temp_dir().join(format!("held-journal-link-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&real_dir).unwrap();
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        let mut linked_journal = Journal::new(link_dir.join("held-999-1.json"), owner);
        assert!(linked_journal.note_down(key(1)).is_err());
        fs::remove_file(&link_dir).unwrap();
        fs::remove_dir_all(&real_dir).unwrap();

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn owner_live_check_never_treats_missing_start_time_as_matching() {
        let missing = Owner {
            pid: 123,
            start_time: None,
        };
        let recorded = Owner {
            pid: 123,
            start_time: Some(42),
        };
        assert!(!owner_matches_live_start_time(&missing, None));
        assert!(!owner_matches_live_start_time(&missing, Some(42)));
        assert!(!owner_matches_live_start_time(&recorded, None));
        assert!(!owner_matches_live_start_time(&recorded, Some(43)));
        assert!(owner_matches_live_start_time(&recorded, Some(42)));
    }

    #[test]
    fn release_all_clears_released_inputs_and_keeps_failed_ones() {
        let (dir, owner) = setup();
        let path = dir.join("held-123-4.json");
        let mut j = Journal::new(path.clone(), owner);
        let btn = HeldInput::Button {
            button: HeldButton::Left,
        };
        j.note_down(btn).unwrap();
        j.note_down(key(56)).unwrap();

        let released = j.release_all(|input| input == btn);
        assert_eq!(released, vec![btn]);
        assert_eq!(j.held(), vec![key(56)]);
        assert!(path.exists());

        let released2 = j.release_all(|_| true);
        assert_eq!(released2, vec![key(56)]);
        assert!(j.held().is_empty());
        assert!(!path.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn left_and_right_modifiers_are_tracked_and_recovered_independently() {
        use cua_driver_core::modifiers::{
            MACOS_VK_LEFT_COMMAND, MACOS_VK_LEFT_CONTROL, MACOS_VK_LEFT_OPTION,
            MACOS_VK_LEFT_SHIFT, MACOS_VK_RIGHT_COMMAND, MACOS_VK_RIGHT_CONTROL,
            MACOS_VK_RIGHT_OPTION, MACOS_VK_RIGHT_SHIFT,
        };

        let (dir, owner) = setup();
        let path = dir.join("held-900-7.json");
        let mut j = Journal::new(path.clone(), owner);
        for code in [
            MACOS_VK_LEFT_SHIFT,
            MACOS_VK_RIGHT_SHIFT,
            MACOS_VK_LEFT_OPTION,
            MACOS_VK_RIGHT_OPTION,
            MACOS_VK_LEFT_CONTROL,
            MACOS_VK_RIGHT_CONTROL,
            MACOS_VK_LEFT_COMMAND,
            MACOS_VK_RIGHT_COMMAND,
        ] {
            j.note_down(key(code)).unwrap();
        }
        assert_eq!(j.held().len(), 8);

        // Releasing right shift leaves left shift still held.
        j.note_up(key(MACOS_VK_RIGHT_SHIFT)).unwrap();
        assert!(j.held().contains(&key(MACOS_VK_LEFT_SHIFT)));
        assert!(!j.held().contains(&key(MACOS_VK_RIGHT_SHIFT)));

        // Crash recovery releases all remaining 7 left/right modifier codes independently.
        let mut recovered = Vec::new();
        let outcome = sweep_orphans(
            &dir,
            &|_| false,
            &|_| true,
            &mut |input| {
                recovered.push(input);
                true
            },
        );
        assert_eq!(outcome.released, 7);
        assert_eq!(outcome.unreleased, 0);
        assert!(recovered.contains(&key(MACOS_VK_LEFT_SHIFT)));
        assert!(recovered.contains(&key(MACOS_VK_RIGHT_OPTION)));
        assert!(recovered.contains(&key(MACOS_VK_RIGHT_CONTROL)));
        assert!(recovered.contains(&key(MACOS_VK_RIGHT_COMMAND)));
        assert!(!path.exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
