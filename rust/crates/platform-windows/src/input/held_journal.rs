// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Persistent recovery for SendInput key and button holds.
//!
//! The separate noname tap and synthetic pointer strokes have their own
//! bounded lifetimes and do not pass through this journal.
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub(crate) enum HeldInput {
    Key { vk: u16, scan: u16, extended: bool },
    Button { button: HeldButton },
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub(crate) enum HeldButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Owner {
    pub(crate) pid: u32,
    pub(crate) start_time: Option<u64>,
}
#[derive(Serialize, Deserialize)]
struct Record {
    owner: Owner,
    held: Vec<HeldInput>,
}

struct Journal {
    path: PathBuf,
    owner: Owner,
    counts: BTreeMap<HeldInput, u32>,
}
impl Journal {
    fn new(path: PathBuf, owner: Owner) -> Self {
        Self {
            path,
            owner,
            counts: BTreeMap::new(),
        }
    }
    fn persist(&self) -> io::Result<()> {
        if self.counts.is_empty() {
            return match fs::remove_file(&self.path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                other => other,
            };
        }
        let tmp = self.path.with_extension("json.tmp");
        let data = serde_json::to_vec(&Record {
            owner: self.owner,
            held: self.counts.keys().copied().collect(),
        })
        .map_err(io::Error::other)?;
        fs::write(&tmp, data)?;
        fs::rename(tmp, &self.path)
    }
    fn down(&mut self, input: HeldInput) -> io::Result<()> {
        let n = self.counts.entry(input).or_default();
        *n = n
            .checked_add(1)
            .ok_or_else(|| io::Error::other("held count overflow"))?;
        self.persist()
    }
    fn up(&mut self, input: HeldInput) -> io::Result<()> {
        if let Some(n) = self.counts.get_mut(&input) {
            *n -= 1;
            if *n == 0 {
                self.counts.remove(&input);
            }
            self.persist()?;
        }
        Ok(())
    }
}
fn finish_batch(journal: &mut Journal, edges: &[Vec<(HeldInput, bool)>], sent: usize) {
    let prefix = sent.min(edges.len());
    for (input, up) in edges.iter().skip(prefix).flatten() {
        if !up {
            if let Err(error) = journal.up(*input) {
                tracing::warn!(%error, "held input journal write failed");
            }
        }
    }
    for (input, up) in edges.iter().take(prefix).flatten() {
        if *up {
            if let Err(error) = journal.up(*input) {
                tracing::warn!(%error, "held input journal write failed");
            }
        }
    }
}
fn mouse_edges(flags: u32, data: u32) -> Vec<(HeldInput, bool)> {
    let mut edges = Vec::new();
    for (down, up, button) in [
        (0x0002, 0x0004, HeldButton::Left),
        (0x0008, 0x0010, HeldButton::Right),
        (0x0020, 0x0040, HeldButton::Middle),
    ] {
        if flags & down != 0 {
            edges.push((HeldInput::Button { button }, false));
        }
        if flags & up != 0 {
            edges.push((HeldInput::Button { button }, true));
        }
    }
    if let Some(button) = match data {
        1 => Some(HeldButton::X1),
        2 => Some(HeldButton::X2),
        _ => None,
    } {
        if flags & 0x0080 != 0 {
            edges.push((HeldInput::Button { button }, false));
        }
        if flags & 0x0100 != 0 {
            edges.push((HeldInput::Button { button }, true));
        }
    }
    edges
}
fn dir_lock(dir: &Path, exclusive: bool) -> io::Result<fs::File> {
    fs::create_dir_all(dir)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(".lock"))?;
    if exclusive {
        file.lock()?;
    } else {
        file.lock_shared()?;
    }
    Ok(file)
}
#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct SweepOutcome {
    pub(crate) released: usize,
    pub(crate) pending: usize,
    pub(crate) unreadable: usize,
}
/// Read-only state for diagnostics; collecting it never sweeps or writes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct HeldSnapshot {
    pub(crate) own_entries: usize,
    /// Journals of other driver processes, live or not.
    pub(crate) other_journals: usize,
    pub(crate) pending_sweep: bool,
    pub(crate) last_io_error: Option<String>,
}
/// Unknown liveness must be returned as live. Unknown idle always defers.
pub(crate) trait SweepEnvironment {
    fn alive(&self, owner: Owner) -> bool;
    fn down(&self, input: HeldInput) -> bool;
    fn idle_ms(&self) -> Option<u64>;
    fn release(&mut self, input: HeldInput) -> bool;
}

/// How long a journal whose name names no owner may stay unreadable before
/// it is set aside. A live writer replaces its file atomically, so a file
/// this old is not one being written.
const UNOWNED_CORRUPT_GRACE: Duration = Duration::from_secs(60);

/// The owner a journal's file name records: `held-<pid>-<start>.json`, where
/// a start of 0 means the start time was unknown.
fn owner_from_name(name: &str) -> Option<Owner> {
    let stem = name.strip_prefix("held-")?.strip_suffix(".json")?;
    let (pid, start) = stem.split_once('-')?;
    let pid = pid.parse().ok()?;
    let start: u64 = start.parse().ok()?;
    Some(Owner {
        pid,
        start_time: (start != 0).then_some(start),
    })
}

/// Whether an unreadable journal can be set aside: its owner is gone, or no
/// owner can be read from its name and it has not changed for the grace
/// period. A live or unknown owner may still hold any input, so its file
/// keeps blocking the sweep.
fn corrupt_is_abandoned(
    name: &str,
    modified_age: Option<Duration>,
    env: &impl SweepEnvironment,
) -> bool {
    match owner_from_name(name) {
        Some(owner) => !env.alive(owner),
        None => modified_age.is_some_and(|age| age >= UNOWNED_CORRUPT_GRACE),
    }
}

/// Move an unreadable journal out of the sweep, keeping it for inspection.
fn quarantine(path: &Path) -> io::Result<()> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut aside = path.as_os_str().to_os_string();
    aside.push(format!(".corrupt-{stamp}"));
    fs::rename(path, aside)
}

pub(crate) fn sweep_orphans(
    dir: &Path,
    env: &mut impl SweepEnvironment,
) -> io::Result<SweepOutcome> {
    let _lock = dir_lock(dir, true)?;
    let mut records = Vec::new();
    let mut outcome = SweepOutcome::default();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("held-") || !name.ends_with(".json") {
            continue;
        }
        let path = entry.path();
        match fs::read(&path)
            .and_then(|b| serde_json::from_slice::<Record>(&b).map_err(io::Error::other))
        {
            Ok(record) => records.push((path, record)),
            Err(error) => {
                let age = fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|modified| modified.elapsed().ok());
                if corrupt_is_abandoned(&name, age, env) && quarantine(&path).is_ok() {
                    tracing::warn!(%error, path = %path.display(), "set aside an abandoned unreadable held input journal");
                } else {
                    tracing::warn!(%error, path = %path.display(), "unreadable held input journal");
                    outcome.unreadable += 1;
                }
            }
        }
    }
    // An unreadable record could belong to a live owner holding any input.
    if outcome.unreadable != 0 {
        outcome.pending = records.iter().map(|(_, r)| r.held.len()).sum();
        return Ok(outcome);
    }
    let records: Vec<_> = records
        .into_iter()
        .map(|(path, record)| {
            let alive = env.alive(record.owner);
            (path, record, alive)
        })
        .collect();
    let live: BTreeSet<_> = records
        .iter()
        .filter(|(_, _, alive)| *alive)
        .flat_map(|(_, r, _)| r.held.iter().copied())
        .collect();
    for (path, record, alive) in records {
        if alive {
            continue;
        }
        let mut keep = BTreeSet::new();
        for input in record.held {
            if live.contains(&input) {
                keep.insert(input);
                continue;
            }
            if !env.down(input) {
                continue;
            }
            if !env.idle_ms().is_some_and(|ms| ms >= 1500) || !env.release(input) {
                keep.insert(input);
            } else {
                outcome.released += 1;
            }
        }
        outcome.pending += keep.len();
        let mut journal = Journal::new(path, record.owner);
        journal.counts = keep.into_iter().map(|input| (input, 1)).collect();
        journal.persist()?;
    }
    Ok(outcome)
}
#[derive(Default)]
struct SweepState {
    done: bool,
    last: Option<Instant>,
}
impl SweepState {
    fn due(&self, now: Instant) -> bool {
        !self.done
            && self
                .last
                .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(2))
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    #[cfg(not(test))]
    use std::sync::OnceLock;
    use std::sync::{LazyLock, Mutex};
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    static JOURNAL: LazyLock<Mutex<Option<Journal>>> = LazyLock::new(|| {
        let pid = std::process::id();
        let start_time = crate::process_instance::instance_start_time(pid);
        let journal = directory().map(|dir| {
            Journal::new(
                dir.join(format!("held-{pid}-{}.json", start_time.unwrap_or(0))),
                Owner { pid, start_time },
            )
        });
        Mutex::new(journal)
    });
    #[cfg_attr(test, allow(dead_code))]
    static SWEEP: Mutex<SweepState> = Mutex::new(SweepState {
        done: false,
        last: None,
    });
    #[cfg(not(test))]
    fn directory() -> Option<PathBuf> {
        std::env::var_os("LOCALAPPDATA")
            .map(|p| PathBuf::from(p).join("cua-driver").join("held-input"))
    }
    #[cfg(test)]
    fn directory() -> Option<PathBuf> {
        None
    }
    fn warn(result: io::Result<()>) {
        if let Err(error) = result {
            tracing::warn!(%error, "held input journal write failed");
        }
    }
    fn edge(input: &INPUT) -> Vec<(HeldInput, bool)> {
        unsafe {
            if input.r#type == INPUT_KEYBOARD {
                let k = input.Anonymous.ki;
                if k.wVk == VK_PACKET || k.dwFlags.contains(KEYEVENTF_UNICODE) {
                    return vec![];
                }
                vec![(
                    HeldInput::Key {
                        vk: k.wVk.0,
                        scan: k.wScan,
                        extended: k.dwFlags.contains(KEYEVENTF_EXTENDEDKEY),
                    },
                    k.dwFlags.contains(KEYEVENTF_KEYUP),
                )]
            } else if input.r#type == INPUT_MOUSE {
                let m = input.Anonymous.mi;
                mouse_edges(m.dwFlags.0, m.mouseData)
            } else {
                vec![]
            }
        }
    }
    /// Wrap the raw sender; holds both locks over persistence and injection.
    pub(crate) fn send_with_journal(inputs: &[INPUT], send: impl FnOnce() -> u32) -> u32 {
        let mut guard = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
        let Some(journal) = guard.as_mut() else {
            tracing::warn!("held input journal directory unavailable");
            return send();
        };
        let _lock = match dir_lock(journal.path.parent().unwrap(), false) {
            Ok(lock) => lock,
            Err(error) => {
                tracing::warn!(%error, "held input journal lock failed");
                return send();
            }
        };
        let edges: Vec<_> = inputs.iter().map(edge).collect();
        for (input, up) in edges.iter().flatten() {
            if !up {
                warn(journal.down(*input));
            }
        }
        let sent = send();
        finish_batch(journal, &edges, sent as usize);
        sent
    }
    fn raw_release(input: HeldInput) -> bool {
        let event = match input {
            HeldInput::Key { vk, scan, extended } => INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(vk),
                        wScan: scan,
                        dwFlags: KEYEVENTF_KEYUP
                            | if extended {
                                KEYEVENTF_EXTENDEDKEY
                            } else {
                                KEYBD_EVENT_FLAGS(0)
                            }
                            | if vk == 0 {
                                KEYEVENTF_SCANCODE
                            } else {
                                KEYBD_EVENT_FLAGS(0)
                            },
                        ..Default::default()
                    },
                },
            },
            HeldInput::Button { button } => {
                let (flags, data) = match button {
                    HeldButton::Left => (MOUSEEVENTF_LEFTUP, 0),
                    HeldButton::Right => (MOUSEEVENTF_RIGHTUP, 0),
                    HeldButton::Middle => (MOUSEEVENTF_MIDDLEUP, 0),
                    HeldButton::X1 => (MOUSEEVENTF_XUP, 1),
                    HeldButton::X2 => (MOUSEEVENTF_XUP, 2),
                };
                INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dwFlags: flags,
                            mouseData: data,
                            ..Default::default()
                        },
                    },
                }
            }
        };
        unsafe {
            crate::input::delivery::record_own_input(|| {
                let n = SendInput(&[event], std::mem::size_of::<INPUT>() as i32);
                (n == 1, n != 0)
            })
        }
    }
    #[cfg_attr(test, allow(dead_code))]
    struct Windows;
    impl SweepEnvironment for Windows {
        fn alive(&self, owner: Owner) -> bool {
            use windows::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0};
            use windows::Win32::System::Threading::{
                OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
                PROCESS_SYNCHRONIZE,
            };
            if owner.start_time.is_none() {
                return true;
            }
            let Ok(handle) = (unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    false,
                    owner.pid,
                )
            }) else {
                return unsafe { windows::Win32::Foundation::GetLastError() }
                    != ERROR_INVALID_PARAMETER;
            };
            let exited = unsafe { WaitForSingleObject(handle, 0) == WAIT_OBJECT_0 };
            unsafe {
                let _ = CloseHandle(handle);
            }
            if exited {
                return false;
            }
            match (
                owner.start_time,
                crate::process_instance::instance_start_time(owner.pid),
            ) {
                (Some(old), Some(now)) => old == now,
                _ => true,
            }
        }
        fn down(&self, input: HeldInput) -> bool {
            let vk = match input {
                HeldInput::Key { vk, scan, extended } => {
                    if vk != 0 {
                        u32::from(vk)
                    } else {
                        unsafe {
                            MapVirtualKeyW(
                                u32::from(scan) | if extended { 0xe000 } else { 0 },
                                MAPVK_VSC_TO_VK_EX,
                            )
                        }
                    }
                }
                HeldInput::Button { button } => match button {
                    HeldButton::Left => 1,
                    HeldButton::Right => 2,
                    HeldButton::Middle => 4,
                    HeldButton::X1 => 5,
                    HeldButton::X2 => 6,
                },
            };
            vk == 0 || unsafe { GetAsyncKeyState(vk as i32) } < 0
        }
        fn idle_ms(&self) -> Option<u64> {
            crate::input::delivery::physical_input_idle_ms()
        }
        fn release(&mut self, input: HeldInput) -> bool {
            raw_release(input)
        }
    }
    /// Call before foreground input; deferred or failed sweeps retry at most every two seconds.
    pub(crate) fn sweep_if_pending() {
        #[cfg(not(test))]
        {
            let mut state = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            if !state.due(now) {
                return;
            }
            state.last = Some(now);
            let _journal = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dir) = directory() else {
                tracing::warn!("held input journal directory unavailable");
                return;
            };
            match sweep_orphans(&dir, &mut Windows) {
                Ok(outcome) => state.done = outcome.pending == 0 && outcome.unreadable == 0,
                Err(error) => tracing::warn!(%error, "held input sweep failed"),
            }
        }
    }
    /// Start once from registration, and register best-effort process-exit cleanup.
    /// Never compiled into unit tests, so a test run cannot release real input.
    #[cfg(not(test))]
    pub(crate) fn startup() {
        static START: OnceLock<()> = OnceLock::new();
        START.get_or_init(|| {
            unsafe {
                atexit(exit_cleanup);
            }
            std::thread::spawn(sweep_if_pending);
        });
    }
    #[cfg(not(test))]
    unsafe extern "C" {
        fn atexit(f: extern "C" fn()) -> i32;
    }
    #[cfg(not(test))]
    extern "C" fn exit_cleanup() {
        release_own();
    }
    /// Abort cleanup; failed releases remain journaled.
    pub(crate) fn release_own() -> Vec<HeldInput> {
        let mut guard = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
        let Some(journal) = guard.as_mut() else {
            return vec![];
        };
        let _lock = match dir_lock(journal.path.parent().unwrap(), false) {
            Ok(lock) => lock,
            Err(error) => {
                tracing::warn!(%error, "held input journal lock failed");
                return vec![];
            }
        };
        let mut released = Vec::new();
        for input in journal.counts.keys().copied().collect::<Vec<_>>() {
            if raw_release(input) {
                journal.counts.remove(&input);
                released.push(input);
            }
        }
        warn(journal.persist());
        released
    }
    pub(crate) fn snapshot() -> HeldSnapshot {
        let mut snapshot = HeldSnapshot {
            pending_sweep: !SWEEP.lock().unwrap_or_else(|e| e.into_inner()).done,
            ..Default::default()
        };
        let own_path = {
            let guard = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().map(|journal| {
                snapshot.own_entries = journal.counts.len();
                journal.path.clone()
            })
        };
        let Some(dir) = directory() else {
            snapshot.last_io_error = Some("held input journal directory unavailable".into());
            return snapshot;
        };
        match fs::read_dir(&dir) {
            Ok(entries) => {
                for entry in entries {
                    match entry {
                        Ok(entry) => {
                            let name = entry.file_name();
                            let name = name.to_string_lossy();
                            if name.starts_with("held-")
                                && name.ends_with(".json")
                                && Some(entry.path()) != own_path
                            {
                                snapshot.other_journals += 1;
                            }
                        }
                        Err(error) => snapshot.last_io_error = Some(error.to_string()),
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => snapshot.last_io_error = Some(error.to_string()),
        }
        snapshot
    }
}
#[cfg(all(windows, not(test)))]
pub(crate) use platform::startup;
#[cfg(windows)]
pub(crate) use platform::{release_own, send_with_journal, snapshot, sweep_if_pending};

#[cfg(test)]
mod tests {
    use super::*;
    fn key(vk: u16) -> HeldInput {
        HeldInput::Key {
            vk,
            scan: 0,
            extended: false,
        }
    }
    struct Fake {
        idle: Vec<Option<u64>>,
        calls: usize,
        released: Vec<HeldInput>,
        fail: Option<HeldInput>,
    }
    impl SweepEnvironment for Fake {
        fn alive(&self, owner: Owner) -> bool {
            owner.pid == 2 || owner.start_time.is_none()
        }
        fn down(&self, _: HeldInput) -> bool {
            true
        }
        fn idle_ms(&self) -> Option<u64> {
            self.idle.get(self.calls).copied().flatten()
        }
        fn release(&mut self, input: HeldInput) -> bool {
            self.calls += 1;
            self.released.push(input);
            self.fail != Some(input)
        }
    }
    fn journal(dir: &Path, pid: u32, start_time: Option<u64>, keys: &[HeldInput]) -> Journal {
        let mut j = Journal::new(
            dir.join(format!("held-{pid}-1.json")),
            Owner { pid, start_time },
        );
        for &k in keys {
            j.down(k).unwrap();
        }
        j
    }
    #[test]
    fn refcounts_and_atomic_record() {
        let dir = tempfile::tempdir().unwrap();
        let _lock = dir_lock(dir.path(), false).unwrap();
        let mut j = journal(dir.path(), 1, Some(1), &[key(1), key(1)]);
        j.up(key(1)).unwrap();
        assert_eq!(j.counts[&key(1)], 1);
        let r: Record = serde_json::from_slice(&fs::read(&j.path).unwrap()).unwrap();
        assert_eq!(r.held, [key(1)]);
        j.up(key(1)).unwrap();
        assert!(!j.path.exists());
    }
    #[test]
    fn sweep_preserves_live_unknown_failed_and_rechecks_idle() {
        let dir = tempfile::tempdir().unwrap();
        let dead = journal(dir.path(), 1, Some(1), &[key(1), key(2), key(3), key(4)]);
        journal(dir.path(), 2, Some(1), &[key(1)]);
        journal(dir.path(), 3, None, &[key(5)]);
        let mut env = Fake {
            idle: vec![Some(1500), Some(1499)],
            calls: 0,
            released: vec![],
            fail: Some(key(2)),
        };
        let result = sweep_orphans(dir.path(), &mut env).unwrap();
        assert_eq!(
            result,
            SweepOutcome {
                released: 0,
                pending: 4,
                unreadable: 0
            }
        );
        assert_eq!(env.released, [key(2)]);
        let r: Record = serde_json::from_slice(&fs::read(dead.path).unwrap()).unwrap();
        assert_eq!(r.held, [key(1), key(2), key(3), key(4)]);
    }
    #[test]
    fn unreadable_records_block_release_and_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        journal(dir.path(), 1, Some(1), &[key(1)]);
        let corrupt = dir.path().join("held-bad.json");
        fs::write(&corrupt, b"bad").unwrap();
        let mut env = Fake {
            idle: vec![Some(9000)],
            calls: 0,
            released: vec![],
            fail: None,
        };
        let result = sweep_orphans(dir.path(), &mut env).unwrap();
        assert_eq!(result.unreadable, 1);
        assert!(env.released.is_empty());
        assert!(corrupt.exists());
    }
    fn quarantined(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".corrupt-"))
            .collect()
    }
    #[test]
    fn a_dead_owners_unreadable_journal_is_set_aside_and_the_sweep_finishes() {
        let dir = tempfile::tempdir().unwrap();
        journal(dir.path(), 4, Some(1), &[key(1)]);
        // Pid 1 with a known start time is dead in the fake environment.
        let corrupt = dir.path().join("held-1-7.json");
        fs::write(&corrupt, b"{truncated").unwrap();
        let mut env = Fake {
            idle: vec![Some(9000)],
            calls: 0,
            released: vec![],
            fail: None,
        };
        let result = sweep_orphans(dir.path(), &mut env).unwrap();
        assert_eq!(
            result,
            SweepOutcome {
                released: 1,
                pending: 0,
                unreadable: 0
            }
        );
        assert_eq!(env.released, [key(1)]);
        assert!(!corrupt.exists());
        let aside = quarantined(dir.path());
        assert_eq!(aside.len(), 1);
        assert!(aside[0].starts_with("held-1-7.json.corrupt-"));
        // The next sweep has nothing left to block it.
        let again = sweep_orphans(dir.path(), &mut env).unwrap();
        assert_eq!(again, SweepOutcome::default());
    }
    #[test]
    fn a_live_or_unknown_owners_unreadable_journal_still_blocks() {
        for name in ["held-2-7.json", "held-9-0.json"] {
            let dir = tempfile::tempdir().unwrap();
            let corrupt = dir.path().join(name);
            fs::write(&corrupt, b"bad").unwrap();
            let mut env = Fake {
                idle: vec![Some(9000)],
                calls: 0,
                released: vec![],
                fail: None,
            };
            let result = sweep_orphans(dir.path(), &mut env).unwrap();
            assert_eq!(result.unreadable, 1, "{name}");
            assert!(corrupt.exists(), "{name}");
            assert!(quarantined(dir.path()).is_empty(), "{name}");
        }
    }
    #[test]
    fn an_unowned_unreadable_journal_is_set_aside_after_the_grace_period() {
        let dir = tempfile::tempdir().unwrap();
        let corrupt = dir.path().join("held-bad.json");
        fs::write(&corrupt, b"bad").unwrap();
        fs::File::options()
            .write(true)
            .open(&corrupt)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(120))
            .unwrap();
        let mut env = Fake {
            idle: vec![Some(9000)],
            calls: 0,
            released: vec![],
            fail: None,
        };
        let result = sweep_orphans(dir.path(), &mut env).unwrap();
        assert_eq!(result, SweepOutcome::default());
        assert!(!corrupt.exists());
        assert_eq!(quarantined(dir.path()).len(), 1);
    }
    #[test]
    fn owners_are_read_from_journal_names() {
        assert_eq!(
            owner_from_name("held-12-34.json"),
            Some(Owner {
                pid: 12,
                start_time: Some(34)
            })
        );
        assert_eq!(
            owner_from_name("held-12-0.json"),
            Some(Owner {
                pid: 12,
                start_time: None
            })
        );
        assert_eq!(owner_from_name("held-bad.json"), None);
        assert_eq!(owner_from_name("held-1-2-3.json"), None);
    }
    #[test]
    fn retries_are_rate_limited() {
        let now = Instant::now();
        let mut s = SweepState::default();
        assert!(s.due(now));
        s.last = Some(now);
        assert!(!s.due(now + Duration::from_millis(1999)));
        assert!(s.due(now + Duration::from_secs(2)));
        s.done = true;
        assert!(!s.due(now + Duration::from_secs(4)));
    }
    #[test]
    fn every_inserted_prefix_retains_only_unmatched_downs() {
        let edges = [
            vec![(key(1), false)],
            vec![(key(2), false)],
            vec![(key(2), true)],
            vec![(key(1), true)],
        ];
        for (sent, expected) in [
            (0, vec![]),
            (1, vec![key(1)]),
            (2, vec![key(1), key(2)]),
            (3, vec![key(1)]),
            (4, vec![]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut j = journal(dir.path(), 1, Some(1), &[key(1), key(2)]);
            finish_batch(&mut j, &edges, sent);
            assert_eq!(
                j.counts.keys().copied().collect::<Vec<_>>(),
                expected,
                "prefix {sent}"
            );
        }
    }
    #[test]
    fn combined_mouse_edges_are_reconciled_as_one_input() {
        let dir = tempfile::tempdir().unwrap();
        let edges = [mouse_edges(0x0002 | 0x0008 | 0x0100, 1)];
        let left = HeldInput::Button {
            button: HeldButton::Left,
        };
        let right = HeldInput::Button {
            button: HeldButton::Right,
        };
        let x1 = HeldInput::Button {
            button: HeldButton::X1,
        };
        assert_eq!(edges[0], [(left, false), (right, false), (x1, true)]);
        for sent in 0..=1 {
            let mut j = journal(dir.path(), 9, Some(1), &[left, right, x1]);
            finish_batch(&mut j, &edges, sent);
            assert_eq!(
                j.counts.keys().copied().collect::<Vec<_>>(),
                if sent == 0 {
                    vec![x1]
                } else {
                    vec![left, right]
                }
            );
            fs::remove_file(&j.path).unwrap();
        }
    }

    #[test]
    fn left_and_right_modifiers_are_tracked_and_recovered_independently() {
        use cua_driver_core::modifiers::{
            WIN_VK_LCONTROL, WIN_VK_LMENU, WIN_VK_LSHIFT, WIN_VK_LWIN, WIN_VK_RCONTROL,
            WIN_VK_RMENU, WIN_VK_RSHIFT, WIN_VK_RWIN,
        };

        let dir = tempfile::tempdir().unwrap();
        let lshift = HeldInput::Key {
            vk: WIN_VK_LSHIFT,
            scan: 0x2A,
            extended: false,
        };
        let rshift = HeldInput::Key {
            vk: WIN_VK_RSHIFT,
            scan: 0x36,
            extended: false,
        };
        let lctrl = HeldInput::Key {
            vk: WIN_VK_LCONTROL,
            scan: 0x1D,
            extended: false,
        };
        let rctrl = HeldInput::Key {
            vk: WIN_VK_RCONTROL,
            scan: 0x1D,
            extended: true,
        };
        let lalt = HeldInput::Key {
            vk: WIN_VK_LMENU,
            scan: 0x38,
            extended: false,
        };
        let ralt = HeldInput::Key {
            vk: WIN_VK_RMENU,
            scan: 0x38,
            extended: true,
        };
        let lwin = HeldInput::Key {
            vk: WIN_VK_LWIN,
            scan: 0x5B,
            extended: true,
        };
        let rwin = HeldInput::Key {
            vk: WIN_VK_RWIN,
            scan: 0x5C,
            extended: true,
        };

        // Even when scan codes match (0x1D for Ctrl, 0x38 for Alt), extended distinguishes sides.
        assert_ne!(lctrl, rctrl);
        assert_ne!(lalt, ralt);
        assert_ne!(lshift, rshift);
        assert_ne!(lwin, rwin);

        let all = [lshift, rshift, lctrl, rctrl, lalt, ralt, lwin, rwin];
        let mut j = journal(dir.path(), 42, Some(7), &all);
        assert_eq!(j.counts.len(), 8);

        // Releasing right control leaves left control held.
        j.up(rctrl).unwrap();
        assert!(j.counts.contains_key(&lctrl));
        assert!(!j.counts.contains_key(&rctrl));

        // Crash recovery sweeps the remaining 7 independent modifier entries.
        let mut env = Fake {
            idle: vec![Some(2_000); 8],
            calls: 0,
            released: Vec::new(),
            fail: None,
        };
        let outcome = sweep_orphans(dir.path(), &mut env).unwrap();
        assert_eq!(outcome.released, 7);
        assert_eq!(outcome.pending, 0);
        assert!(env.released.contains(&lctrl));
        assert!(env.released.contains(&rshift));
        assert!(env.released.contains(&ralt));
        assert!(env.released.contains(&rwin));
    }
}
