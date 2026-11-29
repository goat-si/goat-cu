// Temporarily unused until input delivery is wired to the journal.
#![allow(dead_code)]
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
    fn persist(&self) -> io::Result<()> {
        if self.counts.is_empty() {
            return match fs::remove_file(&self.path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                result => result,
            };
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut tmp = self.path.as_os_str().to_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let bytes = serde_json::to_vec(&Record {
            owner: self.owner,
            held: self.held(),
        })
        .map_err(io::Error::other)?;
        fs::write(&tmp, bytes)?;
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
    pub(crate) fn release_all(&mut self, release: &mut dyn FnMut(HeldInput)) -> io::Result<()> {
        for input in self.held() {
            release(input);
        }
        self.counts.clear();
        self.persist()
    }
}
pub(crate) fn sweep_orphans(
    dir: &Path,
    is_live: &dyn Fn(&Owner) -> bool,
    still_down: &dyn Fn(HeldInput) -> bool,
    release: &mut dyn FnMut(HeldInput),
) -> usize {
    let mut count = 0;
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("held-") || !name.ends_with(".json") {
            continue;
        }
        let path = entry.path();
        let record = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Record>(&b).ok());
        if let Some(record) = record {
            if is_live(&record.owner) {
                continue;
            }
            for input in record.held {
                if still_down(input) {
                    release(input);
                    count += 1;
                }
            }
        }
        if let Err(e) = fs::remove_file(path) {
            tracing::debug!(%e, "failed to remove held input journal");
        }
    }
    count
}
fn directory() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join("Library/Caches/goat-cu/held-input"))
}
static JOURNAL: LazyLock<Mutex<Option<Journal>>> = LazyLock::new(|| {
    let pid = std::process::id() as i32;
    let owner = Owner {
        pid,
        start_time: crate::process_identity::process_fingerprint(i64::from(pid))
            .and_then(|f| f.start_time),
    };
    Mutex::new(directory().map(|dir| Journal::new(dir.join(format!("held-{pid}.json")), owner)))
});
fn with_journal(f: impl FnOnce(&mut Journal) -> io::Result<()>) {
    let mut guard = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(j) = guard.as_mut() {
        if let Err(e) = f(j) {
            tracing::debug!(%e, "held input journal failed");
        }
    }
}
pub(crate) fn note_down(input: HeldInput) {
    with_journal(|j| j.note_down(input));
}
pub(crate) fn note_up(input: HeldInput) {
    with_journal(|j| j.note_up(input));
}
pub(crate) fn release_all_held() {
    with_journal(|j| j.release_all(&mut release));
}
pub(crate) struct HeldGuard(pub(crate) HeldInput);
impl Drop for HeldGuard {
    fn drop(&mut self) {
        with_journal(|j| {
            if j.counts.contains_key(&self.0) {
                release(self.0);
                j.note_up(self.0)?;
            }
            Ok(())
        });
    }
}
fn release(input: HeldInput) {
    let Ok(source) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
        return;
    };
    let event = match input {
        HeldInput::Key { code } => CGEvent::new_keyboard_event(source, code, false),
        HeldInput::Button { button } => {
            let Ok(pointer) = CGEvent::new(source.clone()) else {
                return;
            };
            let (ty, button) = match button {
                HeldButton::Left => (CGEventType::LeftMouseUp, CGMouseButton::Left),
                HeldButton::Right => (CGEventType::RightMouseUp, CGMouseButton::Right),
                HeldButton::Other => (CGEventType::OtherMouseUp, CGMouseButton::Center),
            };
            CGEvent::new_mouse_event(source, ty, pointer.location(), button)
        }
    };
    if let Ok(event) = event {
        super::tag_synthetic_event(&event);
        super::hid_history::post(|| event.post(CGEventTapLocation::HID));
    }
}
#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventSourceKeyState(state: i32, key: u16) -> bool;
    fn CGEventSourceButtonState(state: i32, button: u32) -> bool;
}
#[cfg(not(test))]
pub(crate) fn startup_sweep() {
    if let Some(dir) = directory() {
        sweep_orphans(
            &dir,
            &|owner| {
                owner.pid == std::process::id() as i32
                    || crate::process_identity::process_fingerprint(i64::from(owner.pid))
                        .is_some_and(|f| f.start_time == owner.start_time)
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
    }
}
#[cfg(test)]
pub(crate) fn startup_sweep() {}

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
            sweep_orphans(&dir, &|o| o.pid == 456, &|i| i == key(1), &mut |i| released
                .push(i)),
            1
        );
        assert_eq!(released, vec![key(1)]);
        assert!(!dead.exists());
        assert!(!corrupt.exists());
        assert!(live.exists());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn release_all_once() {
        let (dir, owner) = setup();
        let path = dir.join("held-123.json");
        let mut j = Journal::new(path.clone(), owner);
        j.note_down(key(1)).unwrap();
        j.note_down(key(1)).unwrap();
        j.note_down(key(2)).unwrap();
        let mut out = Vec::new();
        j.release_all(&mut |i| out.push(i)).unwrap();
        assert_eq!(out, vec![key(1), key(2)]);
        assert!(j.held().is_empty());
        assert!(!path.exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
