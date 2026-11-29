// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Crash recovery for no-activate bits added by this process.

#[cfg(not(test))]
use crate::window_state_core::sweep_entries;
use crate::window_state_core::{compare_identity, Entry, Identity, Journal, State};
use serde::Serialize;
use std::path::{Path, PathBuf};
#[cfg(not(test))]
use std::sync::Once;
use std::sync::{Mutex, OnceLock};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, HWND, WAIT_OBJECT_0, WIN32_ERROR,
};
use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING};
use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongPtrW, GetWindowThreadProcessId, IsWindow, SetWindowLongPtrW, GWL_EXSTYLE,
    WS_EX_NOACTIVATE,
};

#[derive(Serialize)]
pub struct Snapshot {
    pub own_entries: usize,
    pub orphan_journals: usize,
    pub last_io_error: Option<String>,
}

#[derive(Default)]
struct Local {
    last_io_error: Option<String>,
}
static LOCAL: OnceLock<Mutex<Local>> = OnceLock::new();
#[cfg(not(test))]
static START: Once = Once::new();
fn local() -> &'static Mutex<Local> {
    LOCAL.get_or_init(|| Mutex::new(Local::default()))
}

fn directory() -> Result<PathBuf, String> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|p| p.join("cua-driver").join("window-state"))
        .ok_or_else(|| "LOCALAPPDATA is unavailable".into())
}

fn own() -> Result<(PathBuf, Journal), String> {
    let pid = std::process::id();
    let start = crate::process_instance::instance_start_time(pid)
        .ok_or_else(|| "cannot identify journal owner".to_owned())?;
    let path = directory()?.join(format!("window-{pid}-{start}.json"));
    let journal = if path.exists() {
        read(&path)?
    } else {
        Journal {
            owner_pid: pid,
            owner_start: start,
            entries: Vec::new(),
        }
    };
    Ok((path, journal))
}

fn read(path: &Path) -> Result<Journal, String> {
    let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_slice(&data).map_err(|e| format!("{}: {e}", path.display()))
}

fn save(path: &Path, journal: &Journal) -> Result<(), String> {
    let dir = path
        .parent()
        .ok_or_else(|| "invalid journal path".to_owned())?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let temp = path.with_extension("tmp");
    let bytes = serde_json::to_vec(journal).map_err(|e| e.to_string())?;
    std::fs::write(&temp, bytes).map_err(|e| format!("{}: {e}", temp.display()))?;
    use std::os::windows::ffi::OsStrExt;
    let from: Vec<u16> = temp.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVEFILE_REPLACE_EXISTING,
        )
    }
    .map_err(|e| format!("{}: {e}", path.display()))
}

fn update(f: impl FnOnce(&mut Journal) -> Result<(), String>) -> Result<(), String> {
    let mut local = local().lock().unwrap_or_else(|e| e.into_inner());
    let result = (|| {
        let (path, mut journal) = own()?;
        f(&mut journal)?;
        save(&path, &journal)
    })();
    if let Err(error) = &result {
        local.last_io_error = Some(error.clone());
    }
    result
}

pub(crate) fn pending(hwnd: HWND, pid: u32, thread_id: u32) -> Result<(), String> {
    let start = crate::process_instance::instance_start_time(pid)
        .ok_or_else(|| "cannot identify target process".to_owned())?;
    update(|journal| {
        let hwnd = hwnd.0 as usize as u64;
        if journal.entries.iter().any(|e| e.hwnd == hwnd) {
            return Err("window already journaled".into());
        }
        journal.entries.push(Entry {
            hwnd,
            pid,
            thread_id,
            process_start: start,
            state: State::Pending,
        });
        Ok(())
    })
}

pub(crate) fn applied(hwnd: HWND) -> Result<(), String> {
    update(|journal| {
        let entry = journal
            .entries
            .iter_mut()
            .find(|e| e.hwnd == hwnd.0 as usize as u64)
            .ok_or_else(|| "pending window entry missing".to_owned())?;
        entry.state = State::Applied;
        Ok(())
    })
}

pub(crate) fn restore_owned(hwnd: HWND) -> Result<(), String> {
    update(|journal| {
        let entry = journal
            .entries
            .iter()
            .find(|e| e.hwnd == hwnd.0 as usize as u64)
            .ok_or_else(|| "window entry missing".to_owned())?;
        if !restore(entry) {
            return Err("could not confirm window-style restoration".into());
        }
        journal.entries.retain(|e| e.hwnd != hwnd.0 as usize as u64);
        Ok(())
    })
}

/// Whether this process's journal holds an entry for `hwnd`.
#[cfg(test)]
pub(crate) fn is_journaled(hwnd: HWND) -> bool {
    own().is_ok_and(|(_, journal)| {
        journal
            .entries
            .iter()
            .any(|e| e.hwnd == hwnd.0 as usize as u64)
    })
}

// Unknown owner state is retained: access denial is not proof of death.
fn owner_dead(journal: &Journal) -> bool {
    if let Some(start) = crate::process_instance::instance_start_time(journal.owner_pid) {
        return start != journal.owner_start;
    }
    match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, journal.owner_pid) } {
        Ok(handle) => {
            let state = unsafe { WaitForSingleObject(handle, 0) };
            let _ = unsafe { CloseHandle(handle) };
            state == WAIT_OBJECT_0
        }
        Err(error) => error.code().0 as u32 == 0x80070057,
    }
}

fn restore(entry: &Entry) -> bool {
    let hwnd = HWND(entry.hwnd as usize as *mut _);
    // A journaled window that no longer exists has nothing left to restore.
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return true;
    }
    match live_identity(entry, hwnd) {
        Identity::Same => {}
        Identity::Different => return true,
        Identity::Unknown => return false,
    }
    if !crate::input::inject::window_thread_responds(hwnd, 250) {
        return false;
    }
    // Recheck after the liveness wait: the handle may have been reused.
    match live_identity(entry, hwnd) {
        Identity::Same => {}
        Identity::Different => return true,
        Identity::Unknown => return false,
    }
    let bit = WS_EX_NOACTIVATE.0 as isize;
    let Some(current) = read_style(hwnd) else {
        return false;
    };
    if current & bit != 0 {
        unsafe {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, current & !bit);
        }
    }
    read_style(hwnd).is_some_and(|style| style & bit == 0)
}

fn live_identity(entry: &Entry, hwnd: HWND) -> Identity {
    let mut pid = 0;
    let thread = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    compare_identity(
        entry,
        pid,
        thread,
        crate::process_instance::instance_start_time(pid),
    )
}

fn read_style(hwnd: HWND) -> Option<isize> {
    unsafe {
        SetLastError(WIN32_ERROR(0));
    }
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    if style == 0 && unsafe { GetLastError() }.0 != 0 {
        None
    } else {
        Some(style)
    }
}

fn journals() -> Result<Vec<PathBuf>, String> {
    let dir = directory()?;
    match std::fs::read_dir(&dir) {
        Ok(iter) => iter
            .map(|entry| entry.map(|e| e.path()).map_err(|e| e.to_string()))
            .filter(|r| {
                r.as_ref()
                    .map_or(true, |p| p.extension().is_some_and(|e| e == "json"))
            })
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("{}: {e}", dir.display())),
    }
}

#[cfg(not(test))]
fn sweep() -> Result<(), String> {
    let mut errors = Vec::new();
    for path in journals()? {
        let mut journal = match read(&path) {
            Ok(journal) => journal,
            Err(error) => {
                errors.push(error);
                continue;
            }
        };
        if !owner_dead(&journal) {
            continue;
        }
        sweep_entries(&mut journal, |_| true, restore);
        let result = if journal.entries.is_empty() {
            std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))
        } else {
            save(&path, &journal)
        };
        if let Err(error) = result {
            errors.push(error);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

#[cfg(not(test))]
pub(crate) fn start_sweep() {
    START.call_once(|| {
        if let Err(error) = std::thread::Builder::new()
            .name("window-state-sweep".into())
            .spawn(|| {
                let mut local = local().lock().unwrap_or_else(|e| e.into_inner());
                if let Err(e) = sweep() {
                    local.last_io_error = Some(e);
                }
            })
        {
            local()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last_io_error = Some(format!("could not start window-state sweep: {error}"));
        }
    });
}

pub fn snapshot() -> Snapshot {
    let local = local().lock().unwrap_or_else(|e| e.into_inner());
    let mut error = local.last_io_error.clone();
    let own_entries = match own() {
        Ok((_, journal)) => journal.entries.len(),
        Err(e) => {
            error = Some(e);
            0
        }
    };
    let mut orphan_journals = 0;
    match journals() {
        Ok(paths) => {
            for path in paths {
                match read(&path) {
                    Ok(journal) if owner_dead(&journal) && !journal.entries.is_empty() => {
                        orphan_journals += 1
                    }
                    Ok(_) => {}
                    Err(e) => error = Some(e),
                }
            }
        }
        Err(e) => error = Some(e),
    }
    Snapshot {
        own_entries,
        orphan_journals,
        last_io_error: error,
    }
}
