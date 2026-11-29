// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Guard destinations in Windows file dialogs.

use crate::input_refusal::InputRefused;

/// The input a tool is about to send, as far as the file-dialog guard needs.
#[derive(Debug, Clone, Copy)]
pub enum DialogInput<'a> {
    /// A click (`double` for a double click). `screen_point` is the physical
    /// screen pixel when known; `automation_id` is the target element's UIA
    /// AutomationId when the click goes to a cached element.
    Click {
        screen_point: Option<(i32, i32)>,
        automation_id: Option<&'a str>,
        double: bool,
    },
    /// A key press with its modifiers.
    Key {
        key: &'a str,
        modifiers: &'a [String],
    },
}

#[derive(Debug)]
pub struct DialogFacts<'a> {
    pub input: &'a DialogInput<'a>,
    pub cancel_hit: bool,
    pub item_list_hit: bool,
}

#[derive(Debug)]
pub struct DialogState {
    pub folder: String,
    pub filename: String,
}

#[derive(Debug)]
pub struct KnownFolders {
    pub windows: String,
    pub startup: String,
    pub common_startup: String,
}

fn refusal(reason: &'static str) -> InputRefused {
    InputRefused::new(
        crate::input_refusal::SAVE_DESTINATION_RESTRICTED,
        reason,
        "This file dialog destination cannot be safely used. Nothing was sent.",
    )
}

/// Whether the deepest window under a click is the dialog's own Cancel
/// button. A container inside the dialog may carry any control id, so only
/// a button that is a direct child of the dialog counts.
pub fn is_dialog_cancel_button(
    hit_is_root: bool,
    control_id: i32,
    class: &str,
    parent_is_root: bool,
) -> bool {
    !hit_is_root && control_id == 2 && class == "Button" && parent_is_root
}

fn normalize(path: &str) -> Result<String, &'static str> {
    let mut p = path.replace('/', "\\");
    if p.contains('%') {
        return Err("environment_variable");
    }
    if p.to_ascii_lowercase().starts_with("\\\\?\\") {
        let rest = &p[4..];
        if rest.len() >= 3
            && rest.as_bytes()[0].is_ascii_alphabetic()
            && rest.as_bytes()[1] == b':'
            && rest.as_bytes()[2] == b'\\'
        {
            p = rest.to_owned();
        } else {
            return Err("network_or_device_path");
        }
    }
    if p.starts_with("\\\\") {
        return Err("network_or_device_path");
    }
    let bytes = p.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
        return Err("invalid_path");
    }
    if p[2..].contains(':') {
        return Err("alternate_stream");
    }
    let mut parts: Vec<&str> = Vec::new();
    for segment in p[3..].split('\\') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            parts.pop();
            continue;
        }
        let segment = segment.trim_end_matches(['.', ' ']);
        if segment.is_empty() {
            return Err("invalid_path");
        }
        if segment
            .as_bytes()
            .windows(2)
            .any(|w| w[0] == b'~' && w[1].is_ascii_digit())
        {
            return Err("short_name");
        }
        parts.push(segment);
    }
    let mut result = format!("{}:\\", (bytes[0] as char).to_ascii_lowercase());
    result.push_str(&parts.join("\\").to_lowercase());
    Ok(result)
}

fn names(text: &str) -> Option<Vec<&str>> {
    let text = text.trim();
    if !text.starts_with('"') {
        return Some(vec![text]);
    }
    let mut rest = text;
    let mut result = Vec::new();
    while !rest.trim_start().is_empty() {
        rest = rest.trim_start().strip_prefix('"')?;
        let end = rest.find('"')?;
        result.push(&rest[..end]);
        rest = &rest[end + 1..];
    }
    Some(result)
}

fn restricted(path: &str, folders: &KnownFolders) -> Result<String, (&'static str, String)> {
    let normalized = normalize(path).map_err(|rule| (rule, path.to_owned()))?;
    for folder in [&folders.windows, &folders.startup, &folders.common_startup] {
        let base = normalize(folder).map_err(|_| ("known_folders_unavailable", path.to_owned()))?;
        if normalized == base
            || normalized
                .strip_prefix(&base)
                .is_some_and(|suffix| suffix.starts_with('\\'))
        {
            return Err(("protected_folder", normalized));
        }
    }
    let name = normalized.rsplit('\\').next().unwrap_or("");
    let ext = name.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    if [
        "bat", "cmd", "ps1", "psm1", "vbs", "vbe", "wsf", "hta", "lnk", "url", "scf", "exe", "com",
        "scr", "pif", "msi", "reg",
    ]
    .contains(&ext)
    {
        return Err(("restricted_extension", normalized));
    }
    Ok(normalized)
}

pub fn decide(
    input: &DialogFacts<'_>,
    state: Option<&DialogState>,
    folders: Option<&KnownFolders>,
) -> Result<(), InputRefused> {
    match input.input {
        DialogInput::Click { automation_id, .. }
            if input.cancel_hit || *automation_id == Some("2") =>
        {
            return Ok(())
        }
        DialogInput::Key { key, modifiers }
            if modifiers.is_empty()
                && (key.eq_ignore_ascii_case("escape") || key.eq_ignore_ascii_case("esc")) =>
        {
            return Ok(())
        }
        DialogInput::Click { double: true, .. } if input.item_list_hit => {
            return Err(refusal("item_list_double_click"))
        }
        _ => {}
    }
    let state = state.ok_or_else(|| refusal("folder_unreadable"))?;
    if state.folder.trim().is_empty() {
        return Err(refusal("folder_unreadable"));
    }
    let folders = folders.ok_or_else(|| refusal("known_folders_unavailable"))?;
    let names = names(&state.filename).ok_or_else(|| refusal("folder_unreadable"))?;
    // A file-type filter can append an extension after this check.
    for name in names {
        let n = name.replace('/', "\\");
        let absolute = n.starts_with('\\') || (n.len() >= 2 && n.as_bytes()[1] == b':');
        let path = if absolute {
            n
        } else {
            format!("{}\\{}", state.folder, n)
        };
        if let Err((rule, normalized)) = restricted(&path, folders) {
            if rule == "known_folders_unavailable" {
                return Err(refusal(rule));
            }
            return Err(refusal("restricted_destination")
                .with("path", normalized)
                .with("rule", rule));
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
pub fn refuse_input(hwnd: u64, input: &DialogInput<'_>) -> Result<(), InputRefused> {
    use windows::core::{BOOL, GUID};
    use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{
        FOLDERID_CommonStartup, FOLDERID_Startup, FOLDERID_Windows, SHGetKnownFolderPath,
        KF_FLAG_DEFAULT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, GetAncestor, GetClassNameW, GetDlgCtrlID, GetParent, GetWindowTextW,
        SendMessageTimeoutW, WindowFromPoint, GA_ROOT, SMTO_ABORTIFHUNG, WM_GETTEXT,
    };

    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
        (*(data.0 as *mut Vec<HWND>)).push(hwnd);
        BOOL(1)
    }
    unsafe fn class(hwnd: HWND) -> String {
        let mut buf = [0u16; 256];
        let n = GetClassNameW(hwnd, &mut buf).max(0) as usize;
        String::from_utf16_lossy(&buf[..n])
    }
    unsafe fn text(hwnd: HWND) -> Option<String> {
        let mut buf = vec![0u16; 32768];
        let mut count = 0usize;
        let result = SendMessageTimeoutW(
            hwnd,
            WM_GETTEXT,
            WPARAM(buf.len()),
            LPARAM(buf.as_mut_ptr() as isize),
            SMTO_ABORTIFHUNG,
            200,
            Some(&mut count),
        );
        if result.0 == 0 || count >= buf.len() - 1 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..count]))
    }
    unsafe fn known(id: &GUID) -> Option<String> {
        let ptr = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let value = ptr.to_string().ok();
        CoTaskMemFree(Some(ptr.0.cast()));
        value
    }
    unsafe fn path_in_label(label: &str) -> Option<&str> {
        label.char_indices().find_map(|(i, _)| {
            let tail = &label[i..];
            let b = tail.as_bytes();
            (tail.starts_with("\\\\")
                || (b.len() >= 3
                    && b[0].is_ascii_alphabetic()
                    && b[1] == b':'
                    && (b[2] == b'\\' || b[2] == b'/')))
                .then_some(tail)
        })
    }
    unsafe {
        let root = GetAncestor(HWND(hwnd as usize as *mut _), GA_ROOT);
        if root.0.is_null() {
            return Err(refusal("folder_unreadable"));
        }
        let root_class = class(root);
        if root_class.is_empty() {
            return Err(refusal("folder_unreadable"));
        }
        if root_class != "#32770" {
            return Ok(());
        }
        let mut children = Vec::new();
        let _ = EnumChildWindows(
            Some(root),
            Some(collect),
            LPARAM(&mut children as *mut _ as isize),
        );
        if !children.iter().any(|&child| {
            class(child) == "SHELLDLL_DefView" || [1148, 1152, 1120].contains(&GetDlgCtrlID(child))
        }) {
            return Ok(());
        }
        let mut cancel_hit = false;
        let mut item_list_hit = false;
        if let DialogInput::Click {
            screen_point: Some((x, y)),
            ..
        } = input
        {
            let first = WindowFromPoint(POINT { x: *x, y: *y });
            let mut hit = first;
            while !hit.0.is_null() && hit != root {
                item_list_hit |= GetDlgCtrlID(hit) == 1120 || class(hit) == "SHELLDLL_DefView";
                hit = GetParent(hit).unwrap_or_default();
            }
            if hit == root {
                cancel_hit = is_dialog_cancel_button(
                    first == root,
                    GetDlgCtrlID(first),
                    &class(first),
                    GetParent(first).ok() == Some(root),
                );
            } else {
                item_list_hit = false;
            }
        }
        let facts = DialogFacts {
            input,
            cancel_hit,
            item_list_hit,
        };
        // Check unconditional exits before querying any dialog text.
        if cancel_hit
            || matches!(
                input,
                DialogInput::Click {
                    automation_id: Some("2"),
                    ..
                }
            )
            || matches!(input, DialogInput::Key { key, modifiers } if modifiers.is_empty() && (key.eq_ignore_ascii_case("esc") || key.eq_ignore_ascii_case("escape")))
        {
            return Ok(());
        }
        if matches!(input, DialogInput::Click { double: true, .. }) && item_list_hit {
            return Err(refusal("item_list_double_click"));
        }
        let folder = children
            .iter()
            .filter(|&&w| class(w) == "ToolbarWindow32")
            .find_map(|&w| {
                let mut buf = [0u16; 32768];
                let n = GetWindowTextW(w, &mut buf).max(0) as usize;
                if n == buf.len() - 1 {
                    return None;
                }
                let label = String::from_utf16_lossy(&buf[..n]);
                path_in_label(&label).map(str::to_owned)
            });
        let edit = children
            .iter()
            .copied()
            .find(|&w| GetDlgCtrlID(w) == 1152 && class(w) == "Edit")
            .or_else(|| {
                children.iter().copied().find(|&w| {
                    class(w) == "Edit" && GetParent(w).ok().is_some_and(|p| GetDlgCtrlID(p) == 1148)
                })
            });
        let state = folder
            .zip(edit.and_then(|w| text(w)))
            .map(|(folder, filename)| DialogState { folder, filename });
        let folders = known(&FOLDERID_Windows)
            .zip(known(&FOLDERID_Startup))
            .zip(known(&FOLDERID_CommonStartup))
            .map(|((windows, startup), common_startup)| KnownFolders {
                windows,
                startup,
                common_startup,
            });
        decide(&facts, state.as_ref(), folders.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn folders() -> KnownFolders {
        KnownFolders {
            windows: r"C:\Windows".into(),
            startup: r"C:\Users\u\Startup".into(),
            common_startup: r"C:\ProgramData\Startup".into(),
        }
    }
    fn check(folder: &str, filename: &str) -> Result<(), InputRefused> {
        let input = DialogInput::Key {
            key: "enter",
            modifiers: &[],
        };
        decide(
            &DialogFacts {
                input: &input,
                cancel_hit: false,
                item_list_hit: false,
            },
            Some(&DialogState {
                folder: folder.into(),
                filename: filename.into(),
            }),
            Some(&folders()),
        )
    }
    #[test]
    fn destination_restrictions_cover_evasive_paths() {
        for name in [
            r"C:/Windows/System32/a.txt",
            r"C:\Users\u\Documents\..\Startup\a.txt",
            "x.bat.",
            "X.PS1",
            r#""a.txt" "b.bat""#,
            r"%APPDATA%\x",
            "a.txt:evil",
            r"C:\PROGRA~1\x",
            r"\\?\C:\Windows\x",
            r"\\server\share\x",
            r"\\.\device",
        ] {
            assert!(check(r"C:\Users\u\Documents", name).is_err(), "{name}");
        }
        assert!(check(r"C:\Users\u\Documents", "report.txt").is_ok());
    }
    #[test]
    fn cancel_and_escape_remain_available() {
        let cancel = DialogInput::Click {
            screen_point: None,
            automation_id: Some("2"),
            double: false,
        };
        assert!(decide(
            &DialogFacts {
                input: &cancel,
                cancel_hit: false,
                item_list_hit: false
            },
            None,
            None
        )
        .is_ok());
        let pointed_cancel = DialogInput::Click {
            screen_point: Some((10, 10)),
            automation_id: None,
            double: false,
        };
        assert!(decide(
            &DialogFacts {
                input: &pointed_cancel,
                cancel_hit: true,
                item_list_hit: false
            },
            Some(&DialogState {
                folder: r"C:\Windows".into(),
                filename: "bad.exe".into()
            }),
            Some(&folders())
        )
        .is_ok());
        let esc = DialogInput::Key {
            key: "ESC",
            modifiers: &[],
        };
        assert!(decide(
            &DialogFacts {
                input: &esc,
                cancel_hit: false,
                item_list_hit: false
            },
            None,
            None
        )
        .is_ok());
        let modifiers = vec!["shift".to_string()];
        let modified = DialogInput::Key {
            key: "esc",
            modifiers: &modifiers,
        };
        assert_eq!(
            decide(
                &DialogFacts {
                    input: &modified,
                    cancel_hit: false,
                    item_list_hit: false
                },
                None,
                None
            )
            .unwrap_err()
            .reason,
            "folder_unreadable"
        );
    }
    #[test]
    fn item_double_click_and_unreadable_state_refuse() {
        let click = DialogInput::Click {
            screen_point: Some((1, 2)),
            automation_id: None,
            double: true,
        };
        assert_eq!(
            decide(
                &DialogFacts {
                    input: &click,
                    cancel_hit: false,
                    item_list_hit: true
                },
                None,
                None
            )
            .unwrap_err()
            .reason,
            "item_list_double_click"
        );
        assert_eq!(
            decide(
                &DialogFacts {
                    input: &click,
                    cancel_hit: false,
                    item_list_hit: false
                },
                None,
                None
            )
            .unwrap_err()
            .reason,
            "folder_unreadable"
        );
    }

    #[test]
    fn only_the_dialogs_own_cancel_button_is_exempt() {
        assert!(is_dialog_cancel_button(false, 2, "Button", true));
        // A container that happens to carry id 2 is not Cancel.
        assert!(!is_dialog_cancel_button(false, 2, "DirectUIHWND", true));
        // A nested button with id 2 belongs to some inner control.
        assert!(!is_dialog_cancel_button(false, 2, "Button", false));
        assert!(!is_dialog_cancel_button(false, 1, "Button", true));
        assert!(!is_dialog_cancel_button(true, 2, "Button", true));
    }
}
