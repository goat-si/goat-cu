// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Physical Escape cancellation for a foreground input sequence.

fn allows(aborted: bool, release_only: bool) -> bool {
    !aborted || release_only
}

fn physical_escape(key: u32, key_down: bool, injected: bool) -> bool {
    key == 0x1b && key_down && !injected
}

fn epoch_aborted(start: u64, current: u64) -> bool {
    start != current
}

#[cfg(windows)]
mod windows_impl {
    use super::{allows, epoch_aborted, physical_escape};
    use std::cell::RefCell;
    use std::marker::PhantomData;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{mpsc, Mutex};
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_KEYBOARD, INPUT_MOUSE, KEYEVENTF_KEYUP, MOUSEEVENTF_ABSOLUTE,
        MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
        MOUSEEVENTF_XUP,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetMessageW, PeekMessageW, PostThreadMessageW, SetWindowsHookExW,
        UnhookWindowsHookEx, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, PM_NOREMOVE, WH_KEYBOARD_LL,
        WM_KEYDOWN, WM_QUIT, WM_SYSKEYDOWN,
    };

    static EPOCH: AtomicU64 = AtomicU64::new(0);
    static HOOK: Mutex<Option<HookThread>> = Mutex::new(None);
    thread_local! {
        static RUNS: RefCell<Vec<Option<u64>>> = const { RefCell::new(Vec::new()) };
        static UNAVAILABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    struct HookThread {
        id: u32,
        users: usize,
        thread: std::thread::JoinHandle<()>,
    }

    unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 && (wparam.0 == WM_KEYDOWN as usize || wparam.0 == WM_SYSKEYDOWN as usize) {
            let event = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            if physical_escape(event.vkCode, true, event.flags.0 & LLKHF_INJECTED.0 != 0) {
                EPOCH.fetch_add(1, Ordering::SeqCst);
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }

    fn start_hook() -> Option<HookThread> {
        let (tx, rx) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("escape-hook".into())
            .spawn(move || unsafe {
                let mut msg = MSG::default();
                // Create the queue before another thread can post WM_QUIT.
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                let hook = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), None, 0) {
                    Ok(hook) => hook,
                    Err(_) => {
                        let _ = tx.send(None);
                        return;
                    }
                };
                if tx.send(Some(GetCurrentThreadId())).is_ok() {
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {}
                }
                let _ = UnhookWindowsHookEx(hook);
            })
            .ok()?;
        match rx.recv() {
            Ok(Some(id)) => Some(HookThread {
                id,
                users: 1,
                thread,
            }),
            _ => {
                let _ = thread.join();
                None
            }
        }
    }

    /// The guard and its input calls must stay on the same thread.
    pub(crate) struct ForegroundRun {
        epoch: Option<u64>,
        _same_thread: PhantomData<Rc<()>>,
    }

    impl ForegroundRun {
        pub(crate) fn new() -> Self {
            crate::input::held_journal::sweep_if_pending();
            let epoch = EPOCH.load(Ordering::SeqCst);
            let mut hook = HOOK.lock().unwrap_or_else(|e| e.into_inner());
            let armed = if let Some(thread) = hook.as_mut() {
                thread.users += 1;
                true
            } else {
                *hook = start_hook();
                hook.is_some()
            };
            let epoch = armed.then_some(epoch);
            if !armed {
                UNAVAILABLE.with(|value| value.set(true));
            }
            RUNS.with(|runs| runs.borrow_mut().push(epoch));
            Self {
                epoch,
                _same_thread: PhantomData,
            }
        }

        pub(crate) fn available(&self) -> bool {
            self.epoch.is_some()
        }
        pub(crate) fn aborted(&self) -> bool {
            self.epoch
                .is_some_and(|epoch| epoch_aborted(epoch, EPOCH.load(Ordering::SeqCst)))
        }

        /// Returns false on cancellation. Polling avoids doing synchronization in the hook.
        pub(crate) fn sleep(&self, duration: Duration) -> bool {
            let start = Instant::now();
            loop {
                if self.aborted() {
                    return false;
                }
                let remaining = duration.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    return true;
                }
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
        }
    }

    impl Drop for ForegroundRun {
        fn drop(&mut self) {
            RUNS.with(|runs| {
                runs.borrow_mut().pop();
            });
            if !self.available() {
                return;
            }
            let mut hook = HOOK.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(thread) = hook.as_mut() {
                thread.users -= 1;
                if thread.users == 0 {
                    let thread = hook.take().unwrap();
                    let _ = unsafe { PostThreadMessageW(thread.id, WM_QUIT, WPARAM(0), LPARAM(0)) };
                    let _ = thread.thread.join();
                }
            }
        }
    }

    /// Used by the SendInput choke point on the same thread as the guard.
    pub(crate) fn allows_batch(inputs: &[INPUT]) -> bool {
        allows(current_aborted(), inputs.iter().all(is_release))
    }

    pub(crate) fn current_aborted() -> bool {
        RUNS.with(|runs| {
            runs.borrow()
                .iter()
                .flatten()
                .any(|epoch| epoch_aborted(*epoch, EPOCH.load(Ordering::SeqCst)))
        })
    }

    /// Consume the unavailable marker at the enclosing tool-result boundary.
    pub(crate) fn take_unavailable() -> bool {
        UNAVAILABLE.with(|value| value.replace(false))
    }

    /// Capture hook availability on the worker that executes the input run.
    pub(crate) fn capture<T>(f: impl FnOnce() -> T) -> (T, bool) {
        take_unavailable();
        let result = f();
        (result, take_unavailable())
    }

    pub(crate) fn annotate(
        result: cua_driver_core::protocol::ToolResult,
        unavailable: bool,
    ) -> cua_driver_core::protocol::ToolResult {
        if !unavailable {
            return result;
        }
        let mut structured = result
            .structured_content
            .clone()
            .unwrap_or_else(|| serde_json::json!({}));
        structured["escape_abort"] = serde_json::json!("unavailable");
        result.with_structured(structured)
    }

    pub(crate) fn sleep(duration: Duration) -> bool {
        let start = Instant::now();
        loop {
            if current_aborted() {
                return false;
            }
            let remaining = duration.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return true;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    }

    fn is_release(input: &INPUT) -> bool {
        unsafe {
            if input.r#type == INPUT_KEYBOARD {
                input.Anonymous.ki.dwFlags.0 & KEYEVENTF_KEYUP.0 != 0
            } else if input.r#type == INPUT_MOUSE {
                let flags = input.Anonymous.mi.dwFlags.0;
                let ups = MOUSEEVENTF_LEFTUP.0
                    | MOUSEEVENTF_RIGHTUP.0
                    | MOUSEEVENTF_MIDDLEUP.0
                    | MOUSEEVENTF_XUP.0;
                let allowed = ups | MOUSEEVENTF_ABSOLUTE.0 | MOUSEEVENTF_VIRTUALDESK.0;
                flags & ups != 0 && flags & !allowed == 0
            } else {
                false
            }
        }
    }

    #[derive(Debug, thiserror::Error)]
    #[error("foreground input aborted by user after {inserted} inserted events")]
    pub(crate) struct StrokeAborted {
        pub(crate) inserted: usize,
        pub(crate) released: Vec<String>,
    }
}

#[cfg(windows)]
pub(crate) use windows_impl::*;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decision_allows_only_releases_after_abort() {
        assert!(allows(false, false));
        assert!(!allows(true, false));
        assert!(allows(true, true));
    }

    #[test]
    fn only_physical_escape_down_aborts() {
        assert!(physical_escape(0x1b, true, false));
        assert!(!physical_escape(0x1b, true, true));
        assert!(!physical_escape(0x1b, false, false));
        assert!(!physical_escape(0x41, true, false));
    }

    #[test]
    fn epochs_keep_old_and_new_runs_independent() {
        assert!(epoch_aborted(3, 4));
        assert!(!epoch_aborted(4, 4));
        assert!(epoch_aborted(4, 5));
    }
}
