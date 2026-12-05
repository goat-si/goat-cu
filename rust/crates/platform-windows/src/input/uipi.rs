// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::input_refusal::{InputRefused, INPUT_PREFLIGHT_FAILED, TARGET_ELEVATED};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenFacts {
    pub integrity_rid: u32,
    pub elevated: bool,
    pub ui_access: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeError {
    AccessDenied { step: &'static str },
    ProcessUnknown,
    Failed { step: &'static str, detail: String },
}

fn il_name(rid: u32) -> &'static str {
    match rid {
        0 => "Untrusted",
        0x1000 => "Low",
        0x2000 => "Medium",
        0x2100 => "Medium+",
        0x3000 => "High",
        0x4000 => "System",
        _ => "unknown",
    }
}

pub fn decide(
    own: &Result<TokenFacts, ProbeError>,
    target: &Result<TokenFacts, ProbeError>,
    target_pid: u32,
) -> Result<(), InputRefused> {
    let reason = match (own, target) {
        (Err(_), _) => Some((INPUT_PREFLIGHT_FAILED, "own_token_unreadable")),
        (_, Err(ProbeError::AccessDenied { .. })) => {
            Some((TARGET_ELEVATED, "target_token_access_denied"))
        }
        (_, Err(ProbeError::ProcessUnknown)) => {
            Some((INPUT_PREFLIGHT_FAILED, "target_process_unknown"))
        }
        (_, Err(_)) => Some((INPUT_PREFLIGHT_FAILED, "target_token_unreadable")),
        (Ok(own), Ok(_target)) if own.ui_access => None,
        (Ok(own), Ok(target)) if target.integrity_rid > own.integrity_rid => {
            Some((TARGET_ELEVATED, "integrity_higher"))
        }
        (Ok(own), Ok(target)) if target.elevated && !own.elevated => {
            Some((TARGET_ELEVATED, "target_elevated"))
        }
        _ => None,
    };
    if let Some((code, reason)) = reason {
        let mut refusal = InputRefused::new(code, reason, "Windows could drop this input without an error. Nothing was sent. Run the Driver at the same level as the target or use a non-elevated copy of the app.").with("target_pid", target_pid);
        if let Ok(own) = own {
            refusal = refusal
                .with("own_integrity", il_name(own.integrity_rid))
                .with("own_ui_access", own.ui_access);
        }
        if let Ok(target) = target {
            refusal = refusal
                .with("target_integrity", il_name(target.integrity_rid))
                .with("target_elevated", target.elevated);
        }
        return Err(refusal);
    }
    Ok(())
}

/// Whether a synthesized click at a point reaches the intended window. The
/// hit is the top-level window a real click would reach there. Another
/// top-level window of the same process (its menus, popups, tooltips) counts
/// as the target, except a dialog: a file dialog or message box covering the
/// point has its own checks, which ran for the target and not for it.
pub fn point_hits_target(
    target_root: u64,
    target_pid: u32,
    hit_root: u64,
    hit_pid: u32,
    hit_is_dialog: bool,
) -> bool {
    if target_root != 0 && target_root == hit_root {
        return true;
    }
    target_pid != 0 && target_pid == hit_pid && !hit_is_dialog
}

/// The foreground window that keyboard input aimed at \`target_root\` may
/// reach instead: a window the target owns (its dialogs and prompts), which
/// the foreground keyboard path accepts as a recipient. \`owners\` is the
/// foreground window's owner chain, nearest first.
pub fn owned_recipient(target_root: u64, foreground_root: u64, owners: &[u64]) -> Option<u64> {
    (target_root != 0
        && foreground_root != 0
        && foreground_root != target_root
        && owners.contains(&target_root))
    .then_some(foreground_root)
}

/// Whether a desktop-scope click still reaches the exact window that was
/// checked for it.
pub fn same_recipient(checked_root: u64, hit_root: u64) -> bool {
    checked_root != 0 && checked_root == hit_root
}

/// The top-level window a real click at a screen point reaches: hidden and
/// click-through windows (the Driver's own cursor overlay among them) are
/// skipped the way the system skips them for mouse input, and so are cloaked
/// windows (on another virtual desktop, or suspended), which DWM does not
/// show and which receive no clicks.
#[cfg(target_os = "windows")]
pub fn click_recipient(x: i32, y: i32) -> (u64, u32, bool) {
    use windows::Win32::Foundation::{HWND, POINT, RECT};
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows::Win32::UI::WindowsAndMessaging::{
        ChildWindowFromPointEx, GetClassNameW, GetDesktopWindow, GetWindow, GetWindowLongPtrW,
        GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, CWP_SKIPINVISIBLE,
        CWP_SKIPTRANSPARENT, GWL_EXSTYLE, GW_HWNDNEXT, WS_EX_TRANSPARENT,
    };
    unsafe fn cloaked(hwnd: HWND) -> bool {
        let mut value = 0u32;
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut value as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && value != 0
    }
    // The next top-level window below `above` in z-order that a click at
    // the point could reach.
    unsafe fn next_below(above: HWND, x: i32, y: i32) -> HWND {
        let mut next = GetWindow(above, GW_HWNDNEXT).unwrap_or_default();
        while !next.0.is_null() {
            let mut rect = RECT::default();
            let contains = GetWindowRect(next, &mut rect).is_ok()
                && x >= rect.left
                && x < rect.right
                && y >= rect.top
                && y < rect.bottom;
            let transparent =
                GetWindowLongPtrW(next, GWL_EXSTYLE) & WS_EX_TRANSPARENT.0 as isize != 0;
            if receives_clicks(
                IsWindowVisible(next).as_bool(),
                transparent,
                false,
                contains,
            ) {
                return next;
            }
            next = GetWindow(next, GW_HWNDNEXT).unwrap_or_default();
        }
        HWND::default()
    }
    unsafe {
        let mut root = ChildWindowFromPointEx(
            GetDesktopWindow(),
            POINT { x, y },
            CWP_SKIPINVISIBLE | CWP_SKIPTRANSPARENT,
        );
        while !root.0.is_null() && cloaked(root) {
            root = next_below(root, x, y);
        }
        if root.0.is_null() {
            return (0, 0, false);
        }
        let mut pid = 0;
        GetWindowThreadProcessId(root, Some(&mut pid));
        let mut class = [0u16; 16];
        let n = GetClassNameW(root, &mut class).max(0) as usize;
        let is_dialog = String::from_utf16_lossy(&class[..n]) == "#32770";
        (root.0 as u64, pid, is_dialog)
    }
}

/// Whether a top-level window can be the one a click at a point reaches.
pub fn receives_clicks(visible: bool, transparent: bool, cloaked: bool, contains: bool) -> bool {
    visible && !transparent && !cloaked && contains
}

#[cfg(target_os = "windows")]
mod probe {
    use super::*;
    use std::sync::OnceLock;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
    use windows::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenElevation,
        TokenIntegrityLevel, TokenUIAccess, TOKEN_ELEVATION, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

    struct OwnedHandle(HANDLE);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    fn failure(step: &'static str, error: windows::core::Error) -> ProbeError {
        if error.code().0 as u32 == 0x80070005 {
            ProbeError::AccessDenied { step }
        } else {
            ProbeError::Failed {
                step,
                detail: error.to_string(),
            }
        }
    }
    unsafe fn facts(process: HANDLE) -> Result<TokenFacts, ProbeError> {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token)
            .map_err(|e| failure("OpenProcessToken", e))?;
        let token = OwnedHandle(token);
        let mut needed = 0;
        match GetTokenInformation(token.0, TokenIntegrityLevel, None, 0, &mut needed) {
            Err(error)
                if error.code().0 as u32 == 0x8007007a
                    && needed as usize >= std::mem::size_of::<TOKEN_MANDATORY_LABEL>() => {}
            Err(error) => return Err(failure("TokenIntegrityLevel", error)),
            Ok(()) => {
                return Err(ProbeError::Failed {
                    step: "TokenIntegrityLevel",
                    detail: "unexpected empty integrity label".into(),
                })
            }
        }
        // u64 alignment is sufficient for TOKEN_MANDATORY_LABEL and its SID.
        let mut buffer = vec![0u64; (needed as usize + 7) / 8];
        GetTokenInformation(
            token.0,
            TokenIntegrityLevel,
            Some(buffer.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
        .map_err(|e| failure("TokenIntegrityLevel", e))?;
        let label = &*(buffer.as_ptr() as *const TOKEN_MANDATORY_LABEL);
        let count = GetSidSubAuthorityCount(label.Label.Sid);
        if count.is_null() || *count == 0 {
            return Err(ProbeError::Failed {
                step: "TokenIntegrityLevel",
                detail: "invalid integrity SID".into(),
            });
        }
        let rid = GetSidSubAuthority(label.Label.Sid, (*count - 1) as u32);
        if rid.is_null() {
            return Err(ProbeError::Failed {
                step: "TokenIntegrityLevel",
                detail: "invalid integrity RID".into(),
            });
        }
        let mut elevation = TOKEN_ELEVATION::default();
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut needed,
        )
        .map_err(|e| failure("TokenElevation", e))?;
        let mut ui_access = 0u32;
        GetTokenInformation(
            token.0,
            TokenUIAccess,
            Some((&mut ui_access as *mut u32).cast()),
            4,
            &mut needed,
        )
        .map_err(|e| failure("TokenUIAccess", e))?;
        Ok(TokenFacts {
            integrity_rid: *rid,
            elevated: elevation.TokenIsElevated != 0,
            ui_access: ui_access != 0,
        })
    }
    pub fn own_token_facts() -> Result<TokenFacts, ProbeError> {
        static CACHE: OnceLock<TokenFacts> = OnceLock::new();
        if let Some(facts) = CACHE.get() {
            return Ok(*facts);
        }
        let facts = unsafe { facts(GetCurrentProcess()) }?;
        let _ = CACHE.set(facts);
        Ok(facts)
    }
    pub fn process_token_facts(pid: u32) -> Result<TokenFacts, ProbeError> {
        if pid == 0 {
            return Err(ProbeError::ProcessUnknown);
        }
        let process = OwnedHandle(
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
                .map_err(|e| failure("OpenProcess", e))?,
        );
        unsafe { facts(process.0) }
    }
    pub fn preflight_target(hwnd: u64) -> Result<(), InputRefused> {
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(HWND(hwnd as *mut _), Some(&mut pid));
        }
        decide(&own_token_facts(), &process_token_facts(pid), pid)
    }
}
#[cfg(target_os = "windows")]
pub use probe::{own_token_facts, preflight_target, process_token_facts};

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_shown_solid_uncloaked_windows_under_the_point_receive_clicks() {
        assert!(receives_clicks(true, false, false, true));
        assert!(!receives_clicks(false, false, false, true));
        assert!(!receives_clicks(true, true, false, true));
        assert!(!receives_clicks(true, false, true, true));
        assert!(!receives_clicks(true, false, false, false));
    }
    #[cfg(windows)]
    #[test]
    fn a_cloaked_window_does_not_receive_clicks() {
        use windows::core::{w, BOOL};
        use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CLOAK};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
            WS_POPUP, WS_VISIBLE,
        };
        if let Some(reason) = crate::w32_fixture_tests::input_desktop_unavailable() {
            eprintln!("skipped: {reason}");
            return;
        }
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!(""),
                WS_POPUP | WS_VISIBLE,
                300,
                300,
                80,
                80,
                None,
                None,
                None,
                None,
            )
            .expect("create window");
            assert_eq!(click_recipient(340, 340).0, hwnd.0 as u64);
            let on = BOOL(1);
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_CLOAK,
                (&on as *const BOOL).cast(),
                std::mem::size_of::<BOOL>() as u32,
            )
            .expect("cloak window");
            let hit = click_recipient(340, 340).0;
            let _ = DestroyWindow(hwnd);
            assert_ne!(hit, hwnd.0 as u64, "a cloaked window received the click");
        }
    }
    fn token(rid: u32, elevated: bool, ui_access: bool) -> Result<TokenFacts, ProbeError> {
        Ok(TokenFacts {
            integrity_rid: rid,
            elevated,
            ui_access,
        })
    }
    #[test]
    fn probe_failures_fail_closed_with_fields() {
        let own = token(0x2000, false, false);
        let cases = [
            (
                Err(ProbeError::AccessDenied { step: "open" }),
                TARGET_ELEVATED,
                "target_token_access_denied",
            ),
            (
                Err(ProbeError::ProcessUnknown),
                INPUT_PREFLIGHT_FAILED,
                "target_process_unknown",
            ),
            (
                Err(ProbeError::Failed {
                    step: "query",
                    detail: "failure".into(),
                }),
                INPUT_PREFLIGHT_FAILED,
                "target_token_unreadable",
            ),
        ];
        for (target, code, reason) in cases {
            let r = decide(&own, &target, 42).unwrap_err();
            assert_eq!((r.code, r.reason), (code, reason));
            assert_eq!(r.detail["target_pid"], 42);
            assert_eq!(r.detail["own_integrity"], "Medium");
            assert_eq!(r.detail["own_ui_access"], false);
        }
        let r = decide(&Err(ProbeError::ProcessUnknown), &own, 42).unwrap_err();
        assert_eq!(
            (r.code, r.reason),
            (INPUT_PREFLIGHT_FAILED, "own_token_unreadable")
        );
        assert_eq!(r.detail["target_pid"], 42);
        assert_eq!(r.detail["target_integrity"], "Medium");
        assert_eq!(r.detail["target_elevated"], false);
    }
    #[test]
    fn integrity_and_elevation_are_independent() {
        let own = token(0x2000, false, false);
        let r = decide(&own, &token(0x3000, true, false), 7).unwrap_err();
        assert_eq!((r.code, r.reason), (TARGET_ELEVATED, "integrity_higher"));
        assert_eq!(r.detail["target_integrity"], "High");
        assert_eq!(r.detail["target_elevated"], true);
        assert_eq!(r.detail["own_integrity"], "Medium");
        assert_eq!(r.detail["own_ui_access"], false);
        assert_eq!(r.detail["target_pid"], 7);
        assert_eq!(
            decide(&own, &token(0x2000, true, false), 7)
                .unwrap_err()
                .reason,
            "target_elevated"
        );
        assert!(decide(&own, &token(0x1000, false, false), 7).is_ok());
        assert!(decide(&own, &own, 7).is_ok());
        assert!(decide(&token(0x2000, true, false), &token(0x2000, true, false), 7).is_ok());
        assert!(decide(&token(0x2000, false, true), &token(0x3000, true, false), 7).is_ok());
    }
    #[test]
    fn hit_test_accepts_only_target_root_or_process() {
        assert!(point_hits_target(1, 2, 1, 3, false));
        // Desktop scope accepts only the exact window that was checked, not
        // a popup of the same process that appeared meanwhile.
        assert!(same_recipient(1, 1));
        assert!(!same_recipient(1, 4));
        assert!(!same_recipient(0, 0));
        assert!(
            point_hits_target(1, 2, 1, 2, true),
            "the target itself may be a dialog"
        );
        assert!(
            point_hits_target(1, 2, 4, 2, false),
            "a popup of the target's process"
        );
        assert!(
            !point_hits_target(1, 2, 4, 2, true),
            "a dialog of the same process covering the point"
        );
        assert!(!point_hits_target(1, 2, 4, 3, false));
        assert!(!point_hits_target(0, 0, 0, 0, false));
    }

    #[test]
    fn an_owned_foreground_window_is_a_keyboard_recipient() {
        assert_eq!(owned_recipient(1, 7, &[3, 1]), Some(7));
        assert_eq!(owned_recipient(1, 7, &[3]), None, "not owned by the target");
        assert_eq!(owned_recipient(1, 1, &[1]), None, "the target itself");
        assert_eq!(owned_recipient(0, 7, &[0]), None);
    }
}
