// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Correlation of unverified background dispatches with foreground retries.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const SCHEMA_VERSION: u32 = 1;
const EXPIRY_SECS: u64 = 14 * 24 * 60 * 60;
const FOLLOW_UP_SECS: u64 = 30;
const THRESHOLD: u32 = 2;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct DropKey {
    pub window_class: String,
    pub executable: String,
    pub event_kind: String,
}

impl DropKey {
    pub fn new(class: &str, executable: &str, kind: &str) -> Option<Self> {
        let class = class.trim();
        let executable = executable.rsplit(['/', '\\']).next()?.trim();
        if [class, executable, kind]
            .iter()
            .any(|v| v.is_empty() || v.eq_ignore_ascii_case("<unknown>"))
        {
            return None;
        }
        Some(Self {
            window_class: class.to_owned(),
            executable: executable.to_lowercase(),
            event_kind: kind.to_owned(),
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DropEntry {
    pub observations: u32,
    pub first_seen: u64,
    pub last_seen: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheInvalidationReason {
    Expired,
    SchemaMismatch,
    Corrupt,
    Cleared,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WindowIdentity {
    pub hwnd: u64,
    pub pid: u32,
    pub start_time: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ActionIdentity {
    Element(u64),
    Point(f64, f64),
}
impl ActionIdentity {
    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Element(a), Self::Element(b)) => a == b,
            (Self::Point(x, y), Self::Point(a, b)) => (x - a).hypot(y - b) <= 4.0,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Attempt {
    pub window: WindowIdentity,
    pub key: DropKey,
    pub tool: String,
    pub action: ActionIdentity,
    pub at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredEntry {
    key: DropKey,
    entry: DropEntry,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ObservedDropCache {
    schema_version: u32,
    entries: Vec<StoredEntry>,
    pending: Vec<Attempt>,
    #[serde(skip)]
    pub last_invalidation: Option<CacheInvalidationReason>,
    #[serde(skip)]
    pub last_io_error: Option<String>,
}
impl Default for ObservedDropCache {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            entries: Vec::new(),
            pending: Vec::new(),
            last_invalidation: None,
            last_io_error: None,
        }
    }
}
impl ObservedDropCache {
    /// Load, update and replace the cache as one cross-process transaction.
    /// The lock lives in a separate file because replacing the data file changes
    /// its identity and would otherwise invalidate the lock.
    pub fn transact<R>(
        path: &Path,
        update: impl FnOnce(&mut Self) -> R,
    ) -> std::io::Result<(R, CacheSnapshot)> {
        static PROCESS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _process_lock = PROCESS_LOCK
            .lock()
            .map_err(|_| std::io::Error::other("observed drop cache mutex poisoned"))?;
        let parent = path.parent().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "cache path has no parent")
        })?;
        std::fs::create_dir_all(parent)?;
        let mut lock_path = path.as_os_str().to_os_string();
        lock_path.push(".lock");
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        lock.lock()?;
        let mut cache = Self::load(path);
        if let Some(error) = cache.last_io_error.as_ref() {
            return Err(std::io::Error::other(error.clone()));
        }
        let result = update(&mut cache);
        cache.save(path);
        if let Some(error) = cache.last_io_error.as_ref() {
            return Err(std::io::Error::other(error.clone()));
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Ok((result, cache.snapshot(now)))
    }
    pub fn load(path: &Path) -> Self {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(error) => {
                return Self {
                    last_io_error: Some(error.to_string()),
                    ..Self::default()
                }
            }
        };
        let value: serde_json::Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(_) => return Self::corrupt(path),
        };
        if value
            .get("schema_version")
            .and_then(serde_json::Value::as_u64)
            != Some(u64::from(SCHEMA_VERSION))
        {
            return Self {
                last_invalidation: Some(CacheInvalidationReason::SchemaMismatch),
                ..Self::default()
            };
        }
        match serde_json::from_value(value) {
            Ok(cache) => cache,
            Err(_) => Self::corrupt(path),
        }
    }

    fn corrupt(path: &Path) -> Self {
        let mut aside = path.as_os_str().to_os_string();
        aside.push(".corrupt");
        let aside = PathBuf::from(aside);
        // Do not overwrite an earlier corrupt file.
        let error = if aside.exists() {
            Some("corrupt backup already exists".to_owned())
        } else {
            std::fs::rename(path, aside).err().map(|e| e.to_string())
        };
        Self {
            last_invalidation: Some(CacheInvalidationReason::Corrupt),
            last_io_error: error,
            ..Self::default()
        }
    }

    pub fn save(&mut self, path: &Path) {
        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let parent = path.parent().ok_or("cache path has no parent")?;
            std::fs::create_dir_all(parent)?;
            let mut name = path.as_os_str().to_os_string();
            name.push(format!(
                ".{}.{}.tmp",
                std::process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            let temp = PathBuf::from(name);
            let data = serde_json::to_vec(self)?;
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            if let Err(error) = file.write_all(&data).and_then(|()| {
                drop(file);
                replace_file(&temp, path)
            }) {
                let _ = std::fs::remove_file(&temp);
                return Err(error.into());
            }
            Ok(())
        })();
        self.last_io_error = result.err().map(|e| e.to_string());
    }
    /// Consume the pending attempt on any action for the same window.
    pub fn follow_up(
        &mut self,
        window: &WindowIdentity,
        tool: &str,
        key: Option<&DropKey>,
        action: Option<&ActionIdentity>,
        foreground: bool,
        now: u64,
    ) {
        let Some(index) = self.pending.iter().position(|p| &p.window == window) else {
            return;
        };
        let pending = self.pending.remove(index);
        if !foreground
            || pending.tool != tool
            || key != Some(&pending.key)
            || !action.is_some_and(|a| pending.action.matches(a))
            || now < pending.at
            || now - pending.at > FOLLOW_UP_SECS
        {
            return;
        }
        self.expire(now);
        if let Some(stored) = self.entries.iter_mut().find(|s| s.key == pending.key) {
            stored.entry.observations = stored.entry.observations.saturating_add(1);
            stored.entry.last_seen = now;
        } else {
            self.entries.push(StoredEntry {
                key: pending.key,
                entry: DropEntry {
                    observations: 1,
                    first_seen: now,
                    last_seen: now,
                },
            });
        }
    }
    pub fn background_success(&mut self, attempt: Attempt) {
        self.pending.retain(|p| p.window != attempt.window);
        self.pending.push(attempt);
    }
    pub fn expire(&mut self, now: u64) {
        let before = self.entries.len();
        self.entries
            .retain(|e| now.saturating_sub(e.entry.last_seen) <= EXPIRY_SECS);
        self.pending
            .retain(|p| now.saturating_sub(p.at) <= FOLLOW_UP_SECS);
        if self.entries.len() != before {
            self.last_invalidation = Some(CacheInvalidationReason::Expired);
        }
    }
    pub fn active(&self, key: &DropKey, now: u64) -> Option<u32> {
        self.entries
            .iter()
            .find(|s| {
                &s.key == key
                    && now.saturating_sub(s.entry.last_seen) <= EXPIRY_SECS
                    && s.entry.observations >= THRESHOLD
            })
            .map(|s| s.entry.observations)
    }
    pub fn clear(&mut self) {
        self.entries.clear();
        self.pending.clear();
        self.last_invalidation = Some(CacheInvalidationReason::Cleared);
    }
    pub fn snapshot(&self, now: u64) -> CacheSnapshot {
        CacheSnapshot {
            entries: self.entries.len(),
            active: self
                .entries
                .iter()
                .filter(|s| {
                    s.entry.observations >= THRESHOLD
                        && now.saturating_sub(s.entry.last_seen) <= EXPIRY_SECS
                })
                .count(),
            last_invalidation: self.last_invalidation.clone(),
            last_io_error: self.last_io_error.clone(),
        }
    }
}

#[cfg(not(windows))]
fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

#[cfg(windows)]
fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING};
    let from: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVEFILE_REPLACE_EXISTING,
        )
    }
    .map_err(std::io::Error::other)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CacheSnapshot {
    pub entries: usize,
    pub active: usize,
    pub last_invalidation: Option<CacheInvalidationReason>,
    pub last_io_error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Attempt {
        Attempt {
            window: WindowIdentity {
                hwnd: 7,
                pid: 4,
                start_time: 9,
            },
            key: DropKey::new("Window", "C:\\Apps\\APP.EXE", "mouse_click").unwrap(),
            tool: "click".into(),
            action: ActionIdentity::Point(10.0, 20.0),
            at: 100,
        }
    }
    #[test]
    fn evidence_is_consumed_and_requires_two_distinct_attempts() {
        let mut cache = ObservedDropCache::default();
        let mut a = sample();
        cache.background_success(a.clone());
        cache.follow_up(
            &a.window,
            "click",
            Some(&a.key),
            Some(&ActionIdentity::Point(13.0, 20.0)),
            true,
            105,
        );
        cache.follow_up(&a.window, "click", Some(&a.key), Some(&a.action), true, 106);
        assert_eq!(cache.active(&a.key, 106), None);
        a.at = 110;
        cache.background_success(a.clone());
        cache.follow_up(&a.window, "click", Some(&a.key), Some(&a.action), true, 111);
        assert_eq!(cache.active(&a.key, 111), Some(2));
        assert_eq!(cache.active(&a.key, 111 + EXPIRY_SECS + 1), None);
    }
    #[test]
    fn mismatches_and_intervening_actions_consume_evidence() {
        let mut cache = ObservedDropCache::default();
        let a = sample();
        for (tool, action, foreground, at) in [
            ("scroll", Some(a.action.clone()), true, 101),
            ("click", Some(ActionIdentity::Point(14.0, 21.0)), true, 101),
            ("click", Some(a.action.clone()), false, 101),
            ("click", Some(a.action.clone()), true, 131),
        ] {
            cache.background_success(a.clone());
            cache.follow_up(
                &a.window,
                tool,
                Some(&a.key),
                action.as_ref(),
                foreground,
                at,
            );
            cache.follow_up(&a.window, "click", Some(&a.key), Some(&a.action), true, 102);
        }
        cache.background_success(a.clone());
        cache.follow_up(
            &a.window,
            "click",
            Some(&DropKey::new("Window", "app.exe", "key_combo").unwrap()),
            Some(&a.action),
            true,
            101,
        );
        cache.follow_up(&a.window, "click", Some(&a.key), Some(&a.action), true, 102);
        assert_eq!(cache.snapshot(102).entries, 0);
        assert!(DropKey::new("<unknown>", "a.exe", "mouse_click").is_none());
        assert_eq!(a.key.executable, "app.exe");
    }
    #[test]
    fn serialization_preserves_evidence_and_schema() {
        let mut cache = ObservedDropCache::default();
        let a = sample();
        cache.background_success(a.clone());
        let bytes = serde_json::to_vec(&cache).unwrap();
        let mut loaded: ObservedDropCache = serde_json::from_slice(&bytes).unwrap();
        loaded.follow_up(&a.window, "click", Some(&a.key), Some(&a.action), true, 101);
        assert_eq!(loaded.snapshot(101).entries, 1);
    }

    #[test]
    fn changed_window_or_process_identity_never_counts_as_retry() {
        let a = sample();
        for window in [
            WindowIdentity {
                hwnd: 8,
                ..a.window.clone()
            },
            WindowIdentity {
                pid: 5,
                ..a.window.clone()
            },
            WindowIdentity {
                start_time: 10,
                ..a.window.clone()
            },
        ] {
            let mut cache = ObservedDropCache::default();
            cache.background_success(a.clone());
            cache.follow_up(&window, &a.tool, Some(&a.key), Some(&a.action), true, 101);
            assert_eq!(cache.snapshot(101).entries, 0);
        }
        for key in [
            DropKey::new("OtherWindow", "app.exe", "mouse_click").unwrap(),
            DropKey::new("Window", "other.exe", "mouse_click").unwrap(),
        ] {
            let mut cache = ObservedDropCache::default();
            cache.background_success(a.clone());
            cache.follow_up(&a.window, &a.tool, Some(&key), Some(&a.action), true, 101);
            cache.follow_up(&a.window, &a.tool, Some(&a.key), Some(&a.action), true, 102);
            assert_eq!(cache.snapshot(102).entries, 0);
        }
    }

    #[test]
    fn disk_round_trip_replaces_old_data_and_quarantines_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("observed.json");
        let mut cache = ObservedDropCache::default();
        let a = sample();
        cache.background_success(a.clone());
        cache.save(&path);
        assert!(cache.last_io_error.is_none());
        cache.follow_up(&a.window, "click", Some(&a.key), Some(&a.action), true, 101);
        cache.save(&path);
        assert_eq!(ObservedDropCache::load(&path).snapshot(101).entries, 1);
        std::fs::write(&path, b"{").unwrap();
        let loaded = ObservedDropCache::load(&path);
        assert_eq!(
            loaded.last_invalidation,
            Some(CacheInvalidationReason::Corrupt)
        );
        assert_eq!(
            std::fs::read(dir.path().join("observed.json.corrupt")).unwrap(),
            b"{"
        );
        assert!(!path.exists());
    }

    #[test]
    fn incompatible_schema_and_io_errors_are_visible() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("observed.json");
        std::fs::write(&path, br#"{"schema_version":99}"#).unwrap();
        let cache = ObservedDropCache::load(&path);
        assert_eq!(
            cache.last_invalidation,
            Some(CacheInvalidationReason::SchemaMismatch)
        );
        let cache = ObservedDropCache::load(dir.path());
        assert!(cache.last_io_error.is_some());
    }

    #[test]
    fn concurrent_transactions_preserve_all_observations() {
        let dir = tempfile::tempdir().unwrap();
        let path = std::sync::Arc::new(dir.path().join("observed.json"));
        let mut workers = Vec::new();
        for index in 0..8 {
            let path = path.clone();
            workers.push(std::thread::spawn(move || {
                ObservedDropCache::transact(&path, |cache| {
                    let mut attempt = sample();
                    attempt.window.hwnd = index + 1;
                    cache.background_success(attempt.clone());
                    cache.follow_up(
                        &attempt.window,
                        &attempt.tool,
                        Some(&attempt.key),
                        Some(&attempt.action),
                        true,
                        101,
                    );
                })
                .unwrap();
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
        let cache = ObservedDropCache::load(&path);
        assert_eq!(cache.active(&sample().key, 101), Some(8));
    }

    #[test]
    fn transaction_child() {
        let Some(path) = std::env::var_os("CUA_TEST_OBSERVED_DROP_CACHE") else {
            return;
        };
        for _ in 0..10 {
            ObservedDropCache::transact(Path::new(&path), |cache| {
                let attempt = sample();
                cache.background_success(attempt.clone());
                cache.follow_up(
                    &attempt.window,
                    &attempt.tool,
                    Some(&attempt.key),
                    Some(&attempt.action),
                    true,
                    101,
                );
            })
            .unwrap();
        }
    }

    #[test]
    fn separate_process_transactions_preserve_all_observations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("observed.json");
        let binary = std::env::current_exe().unwrap();
        let mut children = Vec::new();
        for _ in 0..4 {
            children.push(
                std::process::Command::new(&binary)
                    .args(["--exact", "input::observed_drops::tests::transaction_child"])
                    .env("CUA_TEST_OBSERVED_DROP_CACHE", &path)
                    .spawn()
                    .unwrap(),
            );
        }
        for mut child in children {
            assert!(child.wait().unwrap().success());
        }
        assert_eq!(
            ObservedDropCache::load(&path).active(&sample().key, 101),
            Some(40)
        );
    }
}
