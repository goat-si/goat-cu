// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background input synthesis for Windows.
//!
//! Strategy:
//! - Mouse: PostMessageW(WM_LBUTTONDOWN/UP) with packed LPARAM(x,y).
//!   PostMessage is async and does NOT activate the target window.
//! - Keyboard text: PostMessageW(WM_CHAR) per character.
//! - Key press: PostMessageW(WM_KEYDOWN) + PostMessageW(WM_KEYUP).
//!
//! For clicks, coordinates are window-client-relative (ScreenToClient applied
//! if screen coords are given). We pack with MAKELPARAM(x,y).

pub mod delivery;
pub(crate) mod escape_abort;
pub mod guarded_dispatch;
pub(crate) mod held_journal;
pub mod inject;
pub mod keyboard;
pub mod mouse;
pub mod observed_drops;
pub mod swallow_probe;
pub mod uipi;
pub mod window_state_journal;

pub(crate) use inject::{force_foreground_assisted, force_foreground_attached};
pub use inject::{
    inject_click_screen, point_in_window_bounds, point_on_virtual_desktop, window_is_iconic,
    ForegroundLockGuard, NoActivateGuard,
};
pub use keyboard::{
    exe_path_routes_as_xaml, has_xaml_descendant_window, is_packaged_exe_path, is_xaml_host_class,
    is_xaml_host_hwnd, post_char, post_key, post_type_text, post_type_text_with_delay,
    send_key_synthesized, send_key_synthesized_after_focus, send_text_synthesized,
    send_text_synthesized_after_focus, send_text_synthesized_paced_after_focus,
    wait_for_focused_descendant,
};
pub use mouse::{
    has_chromium_descendant, is_chromium_target_window, post_click, post_click_guarded,
    post_click_screen, send_click_guarded, send_click_synthesized,
    send_click_synthesized_active_mods, send_click_synthesized_desktop_mods,
    send_click_synthesized_mods, send_wheel_synthesized,
};

use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
