// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use std::cell::RefCell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{MapVirtualKeyW, MAPVK_VK_TO_VSC, VK_F1};
use windows::Win32::UI::WindowsAndMessaging::*;

pub(crate) static SERIAL: Mutex<()> = Mutex::new(());
static NEXT_CLASS: AtomicUsize = AtomicUsize::new(0);
const TIMEOUT: Duration = Duration::from_secs(2);
const BARRIER: u32 = WM_APP + 1;

type Event = (u32, usize, isize);
thread_local! {
    static EVENTS: RefCell<Option<mpsc::Sender<Event>>> = const { RefCell::new(None) };
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if matches!(
        msg,
        WM_LBUTTONDOWN
            | WM_LBUTTONUP
            | WM_RBUTTONDOWN
            | WM_RBUTTONUP
            | WM_KEYDOWN
            | WM_KEYUP
            | WM_CHAR
            | BARRIER
    ) || (msg == WM_COMMAND && wp.0 == 2001)
    {
        EVENTS.with(|events| {
            if let Some(tx) = events.borrow().as_ref() {
                let _ = tx.send((msg, wp.0, lp.0));
            }
        });
    }
    match msg {
        BARRIER => LRESULT(0),
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

pub(crate) struct Fixture {
    pub(crate) hwnd: usize,
    button: usize,
    pub(crate) edit: usize,
    events: mpsc::Receiver<Event>,
    stopped: mpsc::Receiver<()>,
    thread: Option<JoinHandle<()>>,
    recorded: Vec<Event>,
}

impl Fixture {
    pub(crate) fn new() -> Self {
        let (events_tx, events) = mpsc::channel();
        let (ready_tx, ready) = mpsc::channel();
        let (stopped_tx, stopped) = mpsc::channel();
        let thread = thread::spawn(move || unsafe {
            EVENTS.with(|slot| *slot.borrow_mut() = Some(events_tx));
            let instance = GetModuleHandleW(None).expect("module handle");
            let class_name = HSTRING::from(format!(
                "Fixture_{}_{}",
                std::process::id(),
                NEXT_CLASS.fetch_add(1, Ordering::Relaxed)
            ));
            let class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(window_proc),
                hInstance: instance.into(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            assert_ne!(RegisterClassExW(&class), 0, "register fixture class");
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class.lpszClassName,
                // Titled: window lookups by pid list only titled windows.
                w!("Input fixture"),
                WS_OVERLAPPEDWINDOW,
                // On screen: the shell treats a window parked at -32000 like a
                // minimized one and may not place it on the current desktop.
                120,
                120,
                400,
                300,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .expect("create fixture window");
            // Show without taking foreground from whatever owns it.
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = windows::Win32::Graphics::Gdi::UpdateWindow(hwnd);
            let button = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("Click"),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                30,
                30,
                100,
                30,
                Some(hwnd),
                Some(HMENU(2001usize as *mut _)),
                Some(instance.into()),
                None,
            )
            .expect("create button");
            let edit = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                w!(""),
                WS_CHILD | WS_VISIBLE | WS_BORDER,
                30,
                90,
                150,
                30,
                Some(hwnd),
                None,
                Some(instance.into()),
                None,
            )
            .expect("create edit");
            ready_tx
                .send((hwnd.0 as usize, button.0 as usize, edit.0 as usize))
                .expect("send handles");
            let mut msg = MSG::default();
            loop {
                let result = GetMessageW(&mut msg, None, 0, 0).0;
                assert!(result >= 0, "GetMessageW failed");
                if result == 0 {
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            UnregisterClassW(class.lpszClassName, Some(instance.into()))
                .expect("unregister fixture class");
            let _ = stopped_tx.send(());
        });
        let (hwnd, button, edit) = ready.recv_timeout(TIMEOUT).expect("fixture startup");
        Self {
            hwnd,
            button,
            edit,
            events,
            stopped,
            thread: Some(thread),
            recorded: Vec::new(),
        }
    }

    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut _)
    }

    /// Post a click at client `(x, y)` and check the messages it produced.
    ///
    /// Some posted clicks arm the no-activate guard, which refuses unless the
    /// shell confirms the window is on the current Task View desktop. Hosted
    /// sessions may never register a test window with the shell; the driver
    /// must then refuse with nothing sent, which is checked instead.
    fn click(&mut self, x: i32, y: i32, button: &str, expected: &[Event]) {
        match crate::input::post_click(self.hwnd as u64, x, y, 1, button) {
            Ok(()) => self.expect(expected),
            Err(error) => {
                let text = error.to_string();
                assert!(
                    text.contains("Task View desktop") && text.contains("no input was sent"),
                    "{button} click at ({x},{y}): unexpected refusal: {text}; recorded: {:?}",
                    self.recorded
                );
                eprintln!(
                    "{button} click at ({x},{y}): shell did not confirm the desktop; checked the refusal"
                );
                self.expect(&[]);
            }
        }
    }

    /// The edit box's current text.
    pub(crate) fn edit_text(&self) -> String {
        let mut text = [0u16; 256];
        let mut result = 0usize;
        let ok = unsafe {
            SendMessageTimeoutW(
                HWND(self.edit as *mut _),
                WM_GETTEXT,
                WPARAM(text.len()),
                LPARAM(text.as_mut_ptr() as isize),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                2000,
                Some(&mut result),
            )
        };
        assert_ne!(ok.0, 0, "read edit text");
        String::from_utf16_lossy(&text[..result])
    }

    pub(crate) fn expect(&mut self, expected: &[Event]) {
        unsafe {
            PostMessageW(Some(self.hwnd()), BARRIER, WPARAM(0), LPARAM(0)).expect("post barrier")
        };
        let mut actual = Vec::new();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let event = self
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| {
                    panic!(
                        "message wait failed: {error}; recorded: {:?}; current: {actual:?}",
                        self.recorded
                    )
                });
            if event.0 == BARRIER {
                break;
            }
            actual.push(event);
        }
        self.recorded.extend_from_slice(&actual);
        assert_eq!(actual, expected, "recorded sequence: {:?}", self.recorded);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let posted = unsafe { PostMessageW(Some(self.hwnd()), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        if posted.is_ok() && self.stopped.recv_timeout(TIMEOUT).is_ok() {
            if let Some(thread) = self.thread.take() {
                if let Err(error) = thread.join() {
                    if !thread::panicking() {
                        std::panic::resume_unwind(error);
                    }
                }
            }
        } else if !thread::panicking() {
            panic!("fixture shutdown timed out; recorded: {:?}", self.recorded);
        }
    }
}

#[test]
fn posted_messages_reach_window_and_controls() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut fixture = Fixture::new();
    let packed = ((15isize) << 16) | 15;
    // Give the shell time to register the new window before the first click.
    let _ = on_current_desktop_within(fixture.hwnd(), TIMEOUT);
    fixture.click(
        15,
        15,
        "left",
        &[(WM_LBUTTONDOWN, 1, packed), (WM_LBUTTONUP, 0, packed)],
    );
    fixture.click(
        15,
        15,
        "right",
        &[(WM_RBUTTONDOWN, 2, packed), (WM_RBUTTONUP, 0, packed)],
    );

    crate::input::post_key(fixture.hwnd as u64, "f1", &[]).expect("post key");
    let down = (1 | (unsafe { MapVirtualKeyW(VK_F1.0 as u32, MAPVK_VK_TO_VSC) } << 16)) as isize;
    fixture.expect(&[
        (WM_KEYDOWN, VK_F1.0 as usize, down),
        (WM_KEYUP, VK_F1.0 as usize, down | 0xc000_0000),
    ]);
    crate::input::post_type_text(fixture.hwnd as u64, "Hi!😀").expect("post text");
    fixture.expect(&[
        (WM_CHAR, 'H' as usize, 1),
        (WM_CHAR, 'i' as usize, 1),
        (WM_CHAR, '!' as usize, 1),
        (WM_CHAR, 0xd83d, 1),
        (WM_CHAR, 0xde00, 1),
    ]);

    let clicked = [(WM_COMMAND, 2001, fixture.button as isize)];
    fixture.click(50, 45, "left", &clicked);
    crate::input::post_type_text(fixture.edit as u64, "Hi!").expect("edit text");
    fixture.expect(&[]);
    let mut text = [0u16; 16];
    let mut result = 0usize;
    let ok = unsafe {
        SendMessageTimeoutW(
            HWND(fixture.edit as *mut _),
            WM_GETTEXT,
            WPARAM(text.len()),
            LPARAM(text.as_mut_ptr() as isize),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            2000,
            Some(&mut result),
        )
    };
    assert_ne!(ok.0, 0, "read edit; recorded: {:?}", fixture.recorded);
    assert_eq!(String::from_utf16_lossy(&text[..result]), "Hi!");
}

/// Whether the shell reports `hwnd` on the current Task View desktop within
/// `timeout`. The shell registers a new top-level window asynchronously.
fn on_current_desktop_within(hwnd: HWND, timeout: Duration) -> bool {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::Shell::{IVirtualDesktopManager, VirtualDesktopManager};
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let Ok(manager) = (unsafe {
        CoCreateInstance::<_, IVirtualDesktopManager>(&VirtualDesktopManager, None, CLSCTX_ALL)
    }) else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    loop {
        if unsafe { manager.IsWindowOnCurrentVirtualDesktop(hwnd) }.is_ok_and(|on| on.as_bool()) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

pub(crate) fn input_desktop_unavailable() -> Option<String> {
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, OpenInputDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS,
    };
    use windows::Win32::System::Threading::GetCurrentProcessId;
    let mut session = u32::MAX;
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }.is_ok() && session == 0
    {
        return Some("session 0 has no interactive input desktop".into());
    }
    match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) } {
        Ok(desktop) => {
            let _ = unsafe { CloseDesktop(desktop) };
            None
        }
        Err(error) => Some(format!("OpenInputDesktop failed: {error}")),
    }
}

#[test]
fn synthesized_key_reaches_foreground_window() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(reason) = input_desktop_unavailable() {
        eprintln!("skipped: {reason}");
        return;
    }
    let mut fixture = Fixture::new();
    unsafe {
        let _ = SetForegroundWindow(fixture.hwnd());
    }
    crate::input::send_key_synthesized(fixture.hwnd as u64, "f1", &[]).expect("send key");
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let event = fixture
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|error| {
                panic!(
                    "wait for synthesized key: {error}; recorded: {:?}",
                    fixture.recorded
                )
            });
        fixture.recorded.push(event);
        if event.0 == WM_KEYDOWN && event.1 == VK_F1.0 as usize {
            break;
        }
    }
}
