// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Cross-platform side-specific (`Left` / `Right`) modifier key parsing and
//! hardware keycode tables.
//!
//! Generic modifier names (`shift`, `ctrl`, `alt`, `cmd`, `meta`, `super`,
//! `win`) keep 100% backwards-compatible left-side default behavior, while
//! explicit side-specific tokens (`lshift`/`rshift`, `lctrl`/`rctrl`,
//! `lalt`/`ralt`, `lcmd`/`rcmd` and `left_*`/`right_*`/`*_l`/`*_r` aliases)
//! resolve to exact hardware keycodes on macOS, Linux (X11 keysyms + evdev),
//! and Windows (Win32 virtual keys + `KEYEVENTF_EXTENDEDKEY`).

use serde::{Deserialize, Serialize};

/// Which side of the keyboard a modifier key belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModifierSide {
    Left,
    Right,
}

/// Logical modifier family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModifierKind {
    Shift,
    Control,
    Alt,
    Meta,
}

/// Parsed modifier token with exact family, side, and whether the caller
/// explicitly named a side (`true`) or used a generic alias (`false`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModifierKey {
    pub kind: ModifierKind,
    pub side: ModifierSide,
    pub explicit_side: bool,
}

// macOS virtual keycodes (`<Carbon/HIToolbox/Events.h>`).
pub const MACOS_VK_LEFT_COMMAND: u16 = 0x37;
pub const MACOS_VK_RIGHT_COMMAND: u16 = 0x36;
pub const MACOS_VK_LEFT_SHIFT: u16 = 0x38;
pub const MACOS_VK_RIGHT_SHIFT: u16 = 0x3C;
pub const MACOS_VK_LEFT_OPTION: u16 = 0x3A;
pub const MACOS_VK_RIGHT_OPTION: u16 = 0x3D;
pub const MACOS_VK_LEFT_CONTROL: u16 = 0x3B;
pub const MACOS_VK_RIGHT_CONTROL: u16 = 0x3E;

// Linux X11 keysyms (`<X11/keysymdef.h>`).
pub const XK_SHIFT_L: u32 = 0xFFE1;
pub const XK_SHIFT_R: u32 = 0xFFE2;
pub const XK_CONTROL_L: u32 = 0xFFE3;
pub const XK_CONTROL_R: u32 = 0xFFE4;
pub const XK_ALT_L: u32 = 0xFFE9;
pub const XK_ALT_R: u32 = 0xFFEA;
pub const XK_SUPER_L: u32 = 0xFFEB;
pub const XK_SUPER_R: u32 = 0xFFEC;

// Linux evdev keycodes (`<linux/input-event-codes.h>`).
pub const EVDEV_KEY_LEFTSHIFT: u32 = 42;
pub const EVDEV_KEY_RIGHTSHIFT: u32 = 54;
pub const EVDEV_KEY_LEFTCTRL: u32 = 29;
pub const EVDEV_KEY_RIGHTCTRL: u32 = 97;
pub const EVDEV_KEY_LEFTALT: u32 = 56;
pub const EVDEV_KEY_RIGHTALT: u32 = 100;
pub const EVDEV_KEY_LEFTMETA: u32 = 125;
pub const EVDEV_KEY_RIGHTMETA: u32 = 126;

// Windows Virtual-Key codes (`WinUser.h`).
pub const WIN_VK_SHIFT: u16 = 0x10;
pub const WIN_VK_CONTROL: u16 = 0x11;
pub const WIN_VK_MENU: u16 = 0x12;
pub const WIN_VK_LWIN: u16 = 0x5B;
pub const WIN_VK_RWIN: u16 = 0x5C;
pub const WIN_VK_LSHIFT: u16 = 0xA0;
pub const WIN_VK_RSHIFT: u16 = 0xA1;
pub const WIN_VK_LCONTROL: u16 = 0xA2;
pub const WIN_VK_RCONTROL: u16 = 0xA3;
pub const WIN_VK_LMENU: u16 = 0xA4;
pub const WIN_VK_RMENU: u16 = 0xA5;

impl ModifierKey {
    pub const fn new(kind: ModifierKind, side: ModifierSide, explicit_side: bool) -> Self {
        Self {
            kind,
            side,
            explicit_side,
        }
    }

    /// Canonical side-specific token name (`lshift`/`rshift`, `lctrl`/`rctrl`,
    /// `lalt`/`ralt`, `lcmd`/`rcmd`).
    pub const fn canonical_side_name(self) -> &'static str {
        match (self.kind, self.side) {
            (ModifierKind::Shift, ModifierSide::Left) => "lshift",
            (ModifierKind::Shift, ModifierSide::Right) => "rshift",
            (ModifierKind::Control, ModifierSide::Left) => "lctrl",
            (ModifierKind::Control, ModifierSide::Right) => "rctrl",
            (ModifierKind::Alt, ModifierSide::Left) => "lalt",
            (ModifierKind::Alt, ModifierSide::Right) => "ralt",
            (ModifierKind::Meta, ModifierSide::Left) => "lcmd",
            (ModifierKind::Meta, ModifierSide::Right) => "rcmd",
        }
    }

    /// Exact macOS virtual keycode (`HIToolbox/Events.h`).
    pub const fn macos_keycode(self) -> u16 {
        match (self.kind, self.side) {
            (ModifierKind::Shift, ModifierSide::Left) => MACOS_VK_LEFT_SHIFT,
            (ModifierKind::Shift, ModifierSide::Right) => MACOS_VK_RIGHT_SHIFT,
            (ModifierKind::Control, ModifierSide::Left) => MACOS_VK_LEFT_CONTROL,
            (ModifierKind::Control, ModifierSide::Right) => MACOS_VK_RIGHT_CONTROL,
            (ModifierKind::Alt, ModifierSide::Left) => MACOS_VK_LEFT_OPTION,
            (ModifierKind::Alt, ModifierSide::Right) => MACOS_VK_RIGHT_OPTION,
            (ModifierKind::Meta, ModifierSide::Left) => MACOS_VK_LEFT_COMMAND,
            (ModifierKind::Meta, ModifierSide::Right) => MACOS_VK_RIGHT_COMMAND,
        }
    }

    /// Exact X11 keysym (`XK_*_L` / `XK_*_R`).
    pub const fn x11_keysym(self) -> u32 {
        match (self.kind, self.side) {
            (ModifierKind::Shift, ModifierSide::Left) => XK_SHIFT_L,
            (ModifierKind::Shift, ModifierSide::Right) => XK_SHIFT_R,
            (ModifierKind::Control, ModifierSide::Left) => XK_CONTROL_L,
            (ModifierKind::Control, ModifierSide::Right) => XK_CONTROL_R,
            (ModifierKind::Alt, ModifierSide::Left) => XK_ALT_L,
            (ModifierKind::Alt, ModifierSide::Right) => XK_ALT_R,
            (ModifierKind::Meta, ModifierSide::Left) => XK_SUPER_L,
            (ModifierKind::Meta, ModifierSide::Right) => XK_SUPER_R,
        }
    }

    /// Exact X11 keysym spelling understood by `wtype` and XKB (`Shift_L`, `Shift_R`, ...).
    pub const fn x11_keysym_name(self) -> &'static str {
        match (self.kind, self.side) {
            (ModifierKind::Shift, ModifierSide::Left) => "Shift_L",
            (ModifierKind::Shift, ModifierSide::Right) => "Shift_R",
            (ModifierKind::Control, ModifierSide::Left) => "Control_L",
            (ModifierKind::Control, ModifierSide::Right) => "Control_R",
            (ModifierKind::Alt, ModifierSide::Left) => "Alt_L",
            (ModifierKind::Alt, ModifierSide::Right) => "Alt_R",
            (ModifierKind::Meta, ModifierSide::Left) => "Super_L",
            (ModifierKind::Meta, ModifierSide::Right) => "Super_R",
        }
    }

    /// Exact Linux evdev keycode (`KEY_LEFT*` / `KEY_RIGHT*`).
    pub const fn linux_evdev_code(self) -> u32 {
        match (self.kind, self.side) {
            (ModifierKind::Shift, ModifierSide::Left) => EVDEV_KEY_LEFTSHIFT,
            (ModifierKind::Shift, ModifierSide::Right) => EVDEV_KEY_RIGHTSHIFT,
            (ModifierKind::Control, ModifierSide::Left) => EVDEV_KEY_LEFTCTRL,
            (ModifierKind::Control, ModifierSide::Right) => EVDEV_KEY_RIGHTCTRL,
            (ModifierKind::Alt, ModifierSide::Left) => EVDEV_KEY_LEFTALT,
            (ModifierKind::Alt, ModifierSide::Right) => EVDEV_KEY_RIGHTALT,
            (ModifierKind::Meta, ModifierSide::Left) => EVDEV_KEY_LEFTMETA,
            (ModifierKind::Meta, ModifierSide::Right) => EVDEV_KEY_RIGHTMETA,
        }
    }

    /// Exact Windows Virtual-Key code and whether Win32 `SendInput` requires
    /// `KEYEVENTF_EXTENDEDKEY`.
    ///
    /// Generic tokens (`shift`, `ctrl`, `alt`) keep their historical generic
    /// virtual keys (`VK_SHIFT`, `VK_CONTROL`, `VK_MENU`) for backwards
    /// compatibility; explicit side-specific tokens resolve to the exact
    /// `VK_L*`/`VK_R*` virtual key.
    pub const fn windows_vk_and_extended(self) -> (u16, bool) {
        if !self.explicit_side {
            return match self.kind {
                ModifierKind::Shift => (WIN_VK_SHIFT, false),
                ModifierKind::Control => (WIN_VK_CONTROL, false),
                ModifierKind::Alt => (WIN_VK_MENU, false),
                ModifierKind::Meta => (WIN_VK_LWIN, true),
            };
        }
        match (self.kind, self.side) {
            (ModifierKind::Shift, ModifierSide::Left) => (WIN_VK_LSHIFT, false),
            (ModifierKind::Shift, ModifierSide::Right) => (WIN_VK_RSHIFT, false),
            (ModifierKind::Control, ModifierSide::Left) => (WIN_VK_LCONTROL, false),
            (ModifierKind::Control, ModifierSide::Right) => (WIN_VK_RCONTROL, true),
            (ModifierKind::Alt, ModifierSide::Left) => (WIN_VK_LMENU, false),
            (ModifierKind::Alt, ModifierSide::Right) => (WIN_VK_RMENU, true),
            (ModifierKind::Meta, ModifierSide::Left) => (WIN_VK_LWIN, true),
            (ModifierKind::Meta, ModifierSide::Right) => (WIN_VK_RWIN, true),
        }
    }
}

/// Parse a generic or side-specific modifier token (case-insensitive).
///
/// Generic tokens (`shift`, `ctrl`/`control`, `alt`/`option`/`menu`/`mod1`,
/// `cmd`/`command`/`meta`/`super`/`win`/`windows`/`mod4`/`logo`) map to
/// [`ModifierSide::Left`] with `explicit_side: false`.
///
/// Explicit side-specific tokens (`lshift`/`rshift`, `lctrl`/`rctrl`,
/// `lalt`/`ralt`, `lcmd`/`rcmd`, plus `left_*`/`right_*` and `*_l`/`*_r`
/// aliases with `_`, `-`, or space separators) map to the requested side with
/// `explicit_side: true`.
pub fn parse_modifier_token(raw: &str) -> Option<ModifierKey> {
    let normalized = raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    let (kind, side, explicit) = match normalized.as_str() {
        // Generic (left-side default, 100% backwards-compatible)
        "shift" => (ModifierKind::Shift, ModifierSide::Left, false),
        "ctrl" | "control" => (ModifierKind::Control, ModifierSide::Left, false),
        "alt" | "option" | "opt" | "menu" | "mod1" => {
            (ModifierKind::Alt, ModifierSide::Left, false)
        }
        "cmd" | "command" | "meta" | "super" | "win" | "windows" | "mod4" | "logo" => {
            (ModifierKind::Meta, ModifierSide::Left, false)
        }

        // Explicit Left Shift
        "lshift" | "l_shift" | "leftshift" | "left_shift" | "shift_l" => {
            (ModifierKind::Shift, ModifierSide::Left, true)
        }
        // Explicit Right Shift
        "rshift" | "r_shift" | "rightshift" | "right_shift" | "shift_r" => {
            (ModifierKind::Shift, ModifierSide::Right, true)
        }

        // Explicit Left Control
        "lctrl" | "l_ctrl" | "lcontrol" | "l_control" | "leftctrl" | "left_ctrl"
        | "leftcontrol" | "left_control" | "ctrl_l" | "control_l" => {
            (ModifierKind::Control, ModifierSide::Left, true)
        }
        // Explicit Right Control
        "rctrl" | "r_ctrl" | "rcontrol" | "r_control" | "rightctrl" | "right_ctrl"
        | "rightcontrol" | "right_control" | "ctrl_r" | "control_r" => {
            (ModifierKind::Control, ModifierSide::Right, true)
        }

        // Explicit Left Alt / Option / Menu
        "lalt" | "l_alt" | "lopt" | "l_opt" | "loption" | "l_option" | "lmenu" | "l_menu"
        | "leftalt" | "left_alt" | "leftopt" | "left_opt" | "leftoption" | "left_option"
        | "leftmenu" | "left_menu" | "alt_l" | "opt_l" | "option_l" | "menu_l" => {
            (ModifierKind::Alt, ModifierSide::Left, true)
        }
        // Explicit Right Alt / Option / Menu
        "ralt" | "r_alt" | "ropt" | "r_opt" | "roption" | "r_option" | "rmenu" | "r_menu"
        | "rightalt" | "right_alt" | "rightopt" | "right_opt" | "rightoption"
        | "right_option" | "rightmenu" | "right_menu" | "alt_r" | "opt_r" | "option_r"
        | "menu_r" => (ModifierKind::Alt, ModifierSide::Right, true),

        // Explicit Left Command / Meta / Super / Win
        "lcmd" | "l_cmd" | "lcommand" | "l_command" | "lmeta" | "l_meta" | "lsuper"
        | "l_super" | "lwin" | "l_win" | "lwindows" | "l_windows" | "leftcmd" | "left_cmd"
        | "leftcommand" | "left_command" | "leftmeta" | "left_meta" | "leftsuper"
        | "left_super" | "leftwin" | "left_win" | "leftwindows" | "left_windows" | "cmd_l"
        | "command_l" | "meta_l" | "super_l" | "win_l" | "windows_l" => {
            (ModifierKind::Meta, ModifierSide::Left, true)
        }
        // Explicit Right Command / Meta / Super / Win
        "rcmd" | "r_cmd" | "rcommand" | "r_command" | "rmeta" | "r_meta" | "rsuper"
        | "r_super" | "rwin" | "r_win" | "rwindows" | "r_windows" | "rightcmd" | "right_cmd"
        | "rightcommand" | "right_command" | "rightmeta" | "right_meta" | "rightsuper"
        | "right_super" | "rightwin" | "right_win" | "rightwindows" | "right_windows"
        | "cmd_r" | "command_r" | "meta_r" | "super_r" | "win_r" | "windows_r" => {
            (ModifierKind::Meta, ModifierSide::Right, true)
        }

        _ => return None,
    };
    Some(ModifierKey::new(kind, side, explicit))
}

/// Parse a CLI `--modifiers` comma-separated list ahead of permission checks.
///
/// Rejects empty strings, whitespace-only values, comma-only values, empty
/// segments (e.g. `"shift,"` or `"shift,,ctrl"`), and unknown modifier tokens.
pub fn parse_cli_modifiers_csv(raw: &str) -> Result<Vec<String>, String> {
    if raw.trim().is_empty() {
        return Err("--modifiers must not be empty".to_owned());
    }
    let mut parsed = Vec::new();
    for segment in raw.split(',') {
        let token = segment.trim();
        if token.is_empty() {
            return Err(format!(
                "--modifiers contains an empty entry in '{raw}'; pass comma-separated modifier names"
            ));
        }
        if let Some(modifier) = parse_modifier_token(token) {
            if modifier.explicit_side {
                parsed.push(modifier.canonical_side_name().to_owned());
            } else {
                parsed.push(token.to_ascii_lowercase());
            }
        } else if token.eq_ignore_ascii_case("fn") {
            parsed.push("fn".to_owned());
        } else {
            return Err(format!(
                "unknown modifier '{token}' in --modifiers; expected shift, ctrl, alt, cmd/meta, or side-specific l*/r* / left_*/right_* variants"
            ));
        }
    }
    if parsed.is_empty() {
        return Err("--modifiers must not be empty".to_owned());
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_modifiers_remain_left_side_defaults() {
        assert_eq!(
            parse_modifier_token("shift"),
            Some(ModifierKey::new(ModifierKind::Shift, ModifierSide::Left, false))
        );
        assert_eq!(
            parse_modifier_token("ctrl"),
            Some(ModifierKey::new(ModifierKind::Control, ModifierSide::Left, false))
        );
        assert_eq!(
            parse_modifier_token("alt"),
            Some(ModifierKey::new(ModifierKind::Alt, ModifierSide::Left, false))
        );
        assert_eq!(
            parse_modifier_token("cmd"),
            Some(ModifierKey::new(ModifierKind::Meta, ModifierSide::Left, false))
        );
        assert_eq!(
            parse_modifier_token("meta"),
            Some(ModifierKey::new(ModifierKind::Meta, ModifierSide::Left, false))
        );
        // Arrow keys must never parse as modifiers.
        assert_eq!(parse_modifier_token("left"), None);
        assert_eq!(parse_modifier_token("right"), None);
    }

    #[test]
    fn all_eight_side_specific_modifiers_map_to_exact_os_hardware_codes() {
        type ModifierCase = (&'static [&'static str], u16, u32, &'static str, u32, u16, bool);
        let cases: &[ModifierCase] = &[
            (
                &["lshift", "left_shift", "left-shift", "Shift_L"],
                MACOS_VK_LEFT_SHIFT,
                XK_SHIFT_L,
                "Shift_L",
                EVDEV_KEY_LEFTSHIFT,
                WIN_VK_LSHIFT,
                false,
            ),
            (
                &["rshift", "right_shift", "right-shift", "Shift_R"],
                MACOS_VK_RIGHT_SHIFT,
                XK_SHIFT_R,
                "Shift_R",
                EVDEV_KEY_RIGHTSHIFT,
                WIN_VK_RSHIFT,
                false,
            ),
            (
                &["lctrl", "left_ctrl", "left_control", "Control_L"],
                MACOS_VK_LEFT_CONTROL,
                XK_CONTROL_L,
                "Control_L",
                EVDEV_KEY_LEFTCTRL,
                WIN_VK_LCONTROL,
                false,
            ),
            (
                &["rctrl", "right_ctrl", "right_control", "Control_R"],
                MACOS_VK_RIGHT_CONTROL,
                XK_CONTROL_R,
                "Control_R",
                EVDEV_KEY_RIGHTCTRL,
                WIN_VK_RCONTROL,
                true,
            ),
            (
                &["lalt", "left_alt", "left_option", "Alt_L"],
                MACOS_VK_LEFT_OPTION,
                XK_ALT_L,
                "Alt_L",
                EVDEV_KEY_LEFTALT,
                WIN_VK_LMENU,
                false,
            ),
            (
                &["ralt", "right_alt", "right_option", "Alt_R"],
                MACOS_VK_RIGHT_OPTION,
                XK_ALT_R,
                "Alt_R",
                EVDEV_KEY_RIGHTALT,
                WIN_VK_RMENU,
                true,
            ),
            (
                &["lcmd", "left_cmd", "left_meta", "left_super", "lwin", "Super_L"],
                MACOS_VK_LEFT_COMMAND,
                XK_SUPER_L,
                "Super_L",
                EVDEV_KEY_LEFTMETA,
                WIN_VK_LWIN,
                true,
            ),
            (
                &["rcmd", "right_cmd", "right_meta", "right_super", "rwin", "Super_R"],
                MACOS_VK_RIGHT_COMMAND,
                XK_SUPER_R,
                "Super_R",
                EVDEV_KEY_RIGHTMETA,
                WIN_VK_RWIN,
                true,
            ),
        ];

        for &(aliases, macos_vk, x11_sym, x11_name, evdev_code, win_vk, win_ext) in cases {
            for alias in aliases {
                let parsed = parse_modifier_token(alias)
                    .unwrap_or_else(|| panic!("expected modifier alias '{alias}' to parse"));
                assert!(parsed.explicit_side, "alias '{alias}' must mark explicit_side");
                assert_eq!(parsed.macos_keycode(), macos_vk, "macOS keycode for {alias}");
                assert_eq!(parsed.x11_keysym(), x11_sym, "X11 keysym for {alias}");
                assert_eq!(parsed.x11_keysym_name(), x11_name, "X11 name for {alias}");
                assert_eq!(parsed.linux_evdev_code(), evdev_code, "evdev for {alias}");
                assert_eq!(
                    parsed.windows_vk_and_extended(),
                    (win_vk, win_ext),
                    "Win32 VK/extended for {alias}"
                );
            }
        }
    }

    #[test]
    fn cli_modifiers_csv_rejects_empty_whitespace_comma_only_and_unknown_values() {
        for bad in ["", "   ", ",", " , , ", "shift,", ",shift", "shift,,ctrl", "bogus"] {
            assert!(
                parse_cli_modifiers_csv(bad).is_err(),
                "expected '{bad}' to be refused"
            );
        }
        assert_eq!(
            parse_cli_modifiers_csv("lshift, right_ctrl, ralt, right_cmd").unwrap(),
            vec!["lshift", "rctrl", "ralt", "rcmd"]
        );
        assert_eq!(
            parse_cli_modifiers_csv("shift, ctrl, fn").unwrap(),
            vec!["shift", "ctrl", "fn"]
        );
    }
}
