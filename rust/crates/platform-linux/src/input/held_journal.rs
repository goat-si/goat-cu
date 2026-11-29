// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug)]
pub struct Journal {
    dir: PathBuf,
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
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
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

pub fn parse_start_ticks(stat: &str) -> Option<u64> {
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}
pub fn process_start_ticks(pid: u32) -> Option<u64> {
    parse_start_ticks(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}
pub fn is_alive(pid: u32, start_ticks: u64) -> bool {
    process_start_ticks(pid) == Some(start_ticks)
}

impl Journal {
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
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
            .open(self.dir.join("held-journal.lock"))?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let path = self.dir.join("held-journal.json");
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
        let (pid, start_ticks) = Self::identity()?;
        self.with_locked(|s| {
            for e in &mut s.entries {
                if e.pid == pid
                    && e.start_ticks == start_ticks
                    && e.backend == backend
                    && e.display.as_deref() == display
                {
                    let (list, code) = match held {
                        Held::Key(c) => (&mut e.keys, c),
                        Held::Button(c) => (&mut e.buttons, c),
                    };
                    list.retain(|&c| c != code);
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
    pub fn sweep_abandoned(&self, releaser: &mut impl Releaser) -> Result<SweepReport> {
        self.with_locked(|s| {
            let mut report = SweepReport::default();
            s.entries.retain(|e| {
                if is_alive(e.pid, e.start_ticks) {
                    report.kept_live += 1;
                    true
                } else {
                    match releaser.release(e) {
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
                }
            });
            report
        })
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
