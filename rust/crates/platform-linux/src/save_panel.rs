// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Input that would commit a Linux file chooser (GTK, Qt, or xdg-desktop-portal
//! open/save dialogs) to a restricted, executable, or unverifiable destination
//! is refused with `save_panel_restricted` before anything is sent. Cancel,
//! Escape, and navigation remain allowed. This is only the pure decision layer;
//! the live accessibility and window-system probe is added separately.

// The live gate will wire these items into input handling.
#![cfg_attr(not(test), allow(dead_code))]

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

pub(crate) const SAVE_PANEL_RESTRICTED: &str = "save_panel_restricted";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Restriction {
    RestrictedPath(PathBuf),
    ExecutableDestination(PathBuf),
    UnreadableDestination(PathBuf),
    DestinationUnknown,
}

impl Restriction {
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::RestrictedPath(_) => "restricted_path",
            Self::ExecutableDestination(_) => "executable_destination",
            Self::UnreadableDestination(_) => "unreadable_destination",
            Self::DestinationUnknown => "destination_unknown",
        }
    }

    pub(crate) fn path(&self) -> Option<&Path> {
        match self {
            Self::RestrictedPath(p)
            | Self::ExecutableDestination(p)
            | Self::UnreadableDestination(p) => Some(p),
            Self::DestinationUnknown => None,
        }
    }
}

pub(crate) struct PathContext {
    pub home: PathBuf,
    pub runtime_dir: Option<PathBuf>,
    pub user: Option<String>,
}

impl PathContext {
    pub(crate) fn from_env() -> Self {
        Self {
            home: std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default(),
            runtime_dir: std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
            user: std::env::var("USER").ok(),
        }
    }
}

pub(crate) enum Purpose {
    Save,
    Open,
}

fn normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::Normal(part) => result.push(part),
            Component::ParentDir => {
                result.pop();
            }
            _ => {}
        }
    }
    result
}

fn restricted(path: &Path, ctx: &PathContext) -> bool {
    let home = normalize(&ctx.home);
    let runtime = ctx
        .runtime_dir
        .as_deref()
        .filter(|p| p.is_absolute())
        .map(normalize);
    let media = ctx
        .user
        .as_ref()
        .filter(|u| !u.is_empty() && !u.contains('/') && *u != "." && *u != "..")
        .map(|u| Path::new("/run/media").join(u));
    let allowed = (ctx.home.is_absolute() && path.starts_with(&home))
        || ["/tmp", "/var/tmp", "/media", "/mnt"]
            .iter()
            .any(|root| path.starts_with(root))
        || media.as_ref().is_some_and(|root| path.starts_with(root));
    let sensitive = [
        ".ssh",
        ".gnupg",
        ".pki",
        ".config/autostart",
        ".config/systemd",
        ".config/environment.d",
        ".local/share/systemd",
        ".local/bin",
        "bin",
        ".local/share/applications",
        ".config/goat-cu",
        ".bashrc",
        ".bash_profile",
        ".bash_login",
        ".bash_logout",
        ".profile",
        ".zshrc",
        ".zprofile",
        ".zshenv",
        ".zlogin",
        ".xprofile",
        ".xinitrc",
        ".xsession",
        ".xsessionrc",
        ".pam_environment",
        ".config/fish/config.fish",
    ];
    !allowed
        || runtime.as_ref().is_some_and(|p| path.starts_with(p))
        || (ctx.home.is_absolute() && sensitive.iter().any(|p| path.starts_with(home.join(p))))
}

fn executable_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|x| x.to_str())
        .is_some_and(|ext| {
            [
                "sh", "bash", "zsh", "fish", "ksh", "csh", "desktop", "service", "timer", "socket",
                "path", "mount", "so", "run", "appimage", "bin", "elf",
            ]
            .iter()
            .any(|x| ext.eq_ignore_ascii_case(x))
        })
}

fn accessible(path: &Path, mode: libc::c_int) -> bool {
    CString::new(path.as_os_str().as_bytes())
        .ok()
        .is_some_and(|p| {
            // SAFETY: CString supplies a valid NUL-terminated path for the duration of the call.
            unsafe { libc::access(p.as_ptr(), mode) == 0 }
        })
}

pub(crate) fn assess_destination(
    raw: &str,
    folder: Option<&Path>,
    purpose: Purpose,
    ctx: &PathContext,
) -> Result<PathBuf, Restriction> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(Restriction::DestinationUnknown);
    }
    let path = if raw == "~" {
        ctx.home.clone()
    } else if let Some(tail) = raw.strip_prefix("~/") {
        ctx.home.join(tail)
    } else {
        PathBuf::from(raw)
    };
    let path = if path.is_absolute() {
        path
    } else {
        folder
            .filter(|p| p.is_absolute())
            .ok_or(Restriction::DestinationUnknown)?
            .join(path)
    };
    let lexical = normalize(&path);
    let unresolved = || {
        if restricted(&lexical, ctx) {
            Restriction::RestrictedPath(lexical.clone())
        } else {
            Restriction::UnreadableDestination(lexical.clone())
        }
    };
    let mut ancestor = lexical.as_path();
    let mut tail = Vec::new();
    loop {
        match std::fs::symlink_metadata(ancestor) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let name = ancestor.file_name().ok_or_else(&unresolved)?;
                tail.push(name.to_os_string());
                ancestor = ancestor.parent().ok_or_else(&unresolved)?;
            }
            Err(_) => return Err(unresolved()),
        }
    }
    let mut resolved = std::fs::canonicalize(ancestor).map_err(|_| unresolved())?;
    for part in tail.iter().rev() {
        resolved.push(part);
    }
    if restricted(&lexical, ctx) || restricted(&resolved, ctx) {
        return Err(Restriction::RestrictedPath(resolved));
    }
    let metadata = std::fs::metadata(&resolved).ok();
    if matches!(purpose, Purpose::Save) && metadata.as_ref().is_some_and(|m| m.is_dir()) {
        return Err(Restriction::DestinationUnknown);
    }
    if executable_extension(&lexical)
        || executable_extension(&resolved)
        || metadata
            .as_ref()
            .is_some_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    {
        return Err(Restriction::ExecutableDestination(resolved));
    }
    match purpose {
        Purpose::Save => {
            if !resolved
                .parent()
                .is_some_and(|p| p.is_dir() && accessible(p, libc::R_OK | libc::W_OK | libc::X_OK))
            {
                return Err(Restriction::UnreadableDestination(resolved));
            }
        }
        Purpose::Open => {
            let mode = if metadata.as_ref().is_some_and(|m| m.is_dir()) {
                libc::R_OK | libc::X_OK
            } else {
                libc::R_OK
            };
            if metadata.is_none() || !accessible(&resolved, mode) {
                return Err(Restriction::UnreadableDestination(resolved));
            }
        }
    }
    Ok(resolved)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Intent {
    Click {
        role: String,
        name: Option<String>,
        count: u32,
    },
    CoordinateClick {
        count: u32,
    },
    Key {
        key: String,
        modifiers: Vec<String>,
    },
    Type {
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    Allow,
    Commit,
    CheckTyped(String),
}

pub(crate) fn classify(intent: &Intent) -> Verdict {
    match intent {
        Intent::CoordinateClick { .. } => Verdict::Commit,
        Intent::Type { text } => {
            if text.contains(['\n', '\r']) {
                Verdict::CheckTyped(text.trim_matches(['\n', '\r']).to_string())
            } else if text.contains('/')
                || text.starts_with('~')
                || executable_extension(Path::new(text))
            {
                Verdict::CheckTyped(text.clone())
            } else {
                Verdict::Allow
            }
        }
        Intent::Click { role, name, count } => {
            let role = role.to_lowercase();
            if role == "push button" || role == "button" {
                let name = name
                    .as_deref()
                    .unwrap_or("")
                    .trim()
                    .trim_start_matches(['_', '&'])
                    .to_lowercase();
                if [
                    "cancel",
                    "close",
                    "abbrechen",
                    "schließen",
                    "annuler",
                    "fermer",
                    "cancelar",
                    "cerrar",
                    "annulla",
                    "chiudi",
                    "отмена",
                    "закрыть",
                    "キャンセル",
                    "閉じる",
                    "取消",
                    "关闭",
                    "關閉",
                    "취소",
                    "닫기",
                ]
                .contains(&name.as_str())
                {
                    Verdict::Allow
                } else {
                    Verdict::Commit
                }
            } else if *count >= 2
                && ["list item", "table cell", "tree item", "table row", "icon"]
                    .contains(&role.as_str())
            {
                Verdict::Commit
            } else {
                Verdict::Allow
            }
        }
        Intent::Key { key, modifiers } => {
            let key = key.to_lowercase();
            let alt = modifiers.iter().any(|m| m.eq_ignore_ascii_case("alt"));
            let ctrl = modifiers
                .iter()
                .any(|m| m.eq_ignore_ascii_case("ctrl") || m.eq_ignore_ascii_case("control"));
            let letter = key.len() == 1 && key.as_bytes()[0].is_ascii_alphabetic();
            if ["escape", "esc"].contains(&key.as_str()) {
                Verdict::Allow
            } else if ["return", "enter", "kp_enter", "kp enter", "space"].contains(&key.as_str())
                || (alt && letter)
                || (ctrl && ["s", "o"].contains(&key.as_str()))
            {
                Verdict::Commit
            } else if (ctrl && letter)
                || [
                    "tab",
                    "up",
                    "down",
                    "left",
                    "right",
                    "home",
                    "end",
                    "page_up",
                    "pageup",
                    "page_down",
                    "pagedown",
                    "prior",
                    "next",
                    "backspace",
                    "delete",
                ]
                .contains(&key.as_str())
                || (1..=12).any(|n| key == format!("f{n}"))
                || (key.chars().count() == 1 && !key.chars().next().unwrap().is_control())
            {
                Verdict::Allow
            } else {
                Verdict::Commit
            }
        }
    }
}

pub(crate) fn refusal(
    tool: &str,
    pid: u32,
    window_id: Option<u64>,
    restriction: &Restriction,
) -> cua_driver_core::protocol::ToolResult {
    let reason = match restriction {
        Restriction::RestrictedPath(_) => "The destination is restricted.",
        Restriction::ExecutableDestination(_) => "The destination is executable.",
        Restriction::UnreadableDestination(_) => "The destination cannot be accessed.",
        Restriction::DestinationUnknown => {
            "The destination is unknown. Type the full absolute path into the file name field."
        }
    };
    let message = format!("{reason} Nothing was sent and the dialog is still open. Cancel and Escape remain available.");
    cua_driver_core::protocol::ToolResult::error(message.clone()).with_structured(serde_json::json!({
        "status": "refused", "effect_started": false,
        "refusal": { "code": SAVE_PANEL_RESTRICTED, "reason": restriction.reason(), "message": message,
            "path": restriction.path().map(|p| p.to_string_lossy().into_owned()), "tool": tool, "pid": pid, "window_id": window_id }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn destinations() {
        let _ = PathContext::from_env();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::create_dir(home.join("Documents")).unwrap();
        let ctx = PathContext {
            home: home.to_path_buf(),
            runtime_dir: Some(home.join("runtime")),
            user: Some("tester".into()),
        };
        assert_eq!(
            assess_destination("~/Documents/report.txt", None, Purpose::Save, &ctx).unwrap(),
            home.join("Documents/report.txt")
        );
        for path in [
            "/etc/passwd",
            "/usr/bin/x",
            "/root/x",
            "/var/lib/x",
            "~/.ssh/authorized_keys",
            "~/.bashrc",
            "~/.config/autostart/a.desktop",
            "~/.local/bin/tool",
            "~/runtime/x",
            "~/Documents/../../../../../../../../etc/x",
        ] {
            assert_eq!(
                assess_destination(path, None, Purpose::Save, &ctx)
                    .unwrap_err()
                    .reason(),
                "restricted_path",
                "{path}"
            );
        }
        assert!(assess_destination("/tmp/x.txt", None, Purpose::Save, &ctx).is_ok());
        symlink("/etc", home.join("link")).unwrap();
        assert_eq!(
            assess_destination("~/link/x", None, Purpose::Save, &ctx).unwrap_err(),
            Restriction::RestrictedPath(PathBuf::from("/etc/x"))
        );
        for path in [
            "~/Documents/script.sh",
            "~/Documents/RUN.AppImage",
            "~/Documents/a.desktop",
        ] {
            assert_eq!(
                assess_destination(path, None, Purpose::Save, &ctx)
                    .unwrap_err()
                    .reason(),
                "executable_destination"
            );
        }
        let executable = home.join("Documents/executable");
        std::fs::write(&executable, b"x").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            assess_destination(executable.to_str().unwrap(), None, Purpose::Open, &ctx)
                .unwrap_err()
                .reason(),
            "executable_destination"
        );
        assert_eq!(
            assess_destination("~/missing/x", None, Purpose::Save, &ctx)
                .unwrap_err()
                .reason(),
            "unreadable_destination"
        );
        let locked = home.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
        // SAFETY: geteuid has no arguments or memory safety requirements.
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(
                assess_destination("~/locked/x", None, Purpose::Save, &ctx)
                    .unwrap_err()
                    .reason(),
                "unreadable_destination"
            );
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            assess_destination("~/Documents/missing", None, Purpose::Open, &ctx)
                .unwrap_err()
                .reason(),
            "unreadable_destination"
        );
        for path in ["", "file.txt"] {
            assert_eq!(
                assess_destination(path, None, Purpose::Save, &ctx).unwrap_err(),
                Restriction::DestinationUnknown
            );
        }
        assert_eq!(
            assess_destination(
                "file.txt",
                Some(&home.join("Documents")),
                Purpose::Save,
                &ctx
            )
            .unwrap(),
            home.join("Documents/file.txt")
        );
        assert_eq!(
            assess_destination("~/Documents", None, Purpose::Save, &ctx).unwrap_err(),
            Restriction::DestinationUnknown
        );
        assert!(assess_destination("~/Documents", None, Purpose::Open, &ctx).is_ok());
        assert!(!restricted(Path::new("/run/media/tester/usb/x"), &ctx));
        let no_user = PathContext { user: None, ..ctx };
        assert!(restricted(Path::new("/run/media/tester/usb/x"), &no_user));
        assert_eq!(
            assess_destination("/run/media/tester/usb/x", None, Purpose::Save, &no_user)
                .unwrap_err()
                .reason(),
            "restricted_path"
        );
    }

    #[test]
    fn intents() {
        for (key, mods, expected) in [
            ("Escape", vec!["Alt"], Verdict::Allow),
            ("Return", vec![], Verdict::Commit),
            ("s", vec!["alt"], Verdict::Commit),
            ("l", vec!["ctrl"], Verdict::Allow),
            ("s", vec!["ctrl"], Verdict::Commit),
            ("tab", vec![], Verdict::Allow),
            ("space", vec![], Verdict::Commit),
            ("a", vec![], Verdict::Allow),
            ("XF86Launch1", vec![], Verdict::Commit),
        ] {
            assert_eq!(
                classify(&Intent::Key {
                    key: key.into(),
                    modifiers: mods.into_iter().map(String::from).collect()
                }),
                expected,
                "{key}"
            );
        }
        for (name, expected) in [
            ("Cancel", Verdict::Allow),
            ("_Cancel", Verdict::Allow),
            ("Abbrechen", Verdict::Allow),
            ("취소", Verdict::Allow),
            ("Save", Verdict::Commit),
            ("Open", Verdict::Commit),
            ("Replace", Verdict::Commit),
        ] {
            assert_eq!(
                classify(&Intent::Click {
                    role: "push button".into(),
                    name: Some(name.into()),
                    count: 1
                }),
                expected,
                "{name}"
            );
        }
        for (count, expected) in [(1, Verdict::Allow), (2, Verdict::Commit)] {
            assert_eq!(
                classify(&Intent::Click {
                    role: "list item".into(),
                    name: None,
                    count
                }),
                expected
            );
        }
        assert_eq!(
            classify(&Intent::CoordinateClick { count: 1 }),
            Verdict::Commit
        );
        for (text, expected) in [
            ("hello", Verdict::Allow),
            ("foo/bar", Verdict::CheckTyped("foo/bar".into())),
            ("~/file", Verdict::CheckTyped("~/file".into())),
            ("a.SH", Verdict::CheckTyped("a.SH".into())),
            ("file\r\n", Verdict::CheckTyped("file".into())),
        ] {
            assert_eq!(classify(&Intent::Type { text: text.into() }), expected);
        }
    }

    #[test]
    fn refusal_shape() {
        let result = refusal(
            "click",
            42,
            Some(17),
            &Restriction::RestrictedPath(PathBuf::from("/etc/x")),
        );
        assert_eq!(result.is_error, Some(true));
        let json = result.structured_content.unwrap();
        assert_eq!(json["status"], "refused");
        assert_eq!(json["effect_started"], false);
        assert_eq!(json["refusal"]["code"], SAVE_PANEL_RESTRICTED);
        assert_eq!(json["refusal"]["reason"], "restricted_path");
        assert_eq!(json["refusal"]["path"], "/etc/x");
        assert_eq!(json["refusal"]["tool"], "click");
        assert_eq!(json["refusal"]["pid"], 42);
        assert_eq!(json["refusal"]["window_id"], 17);
        let unknown = refusal("type", 1, None, &Restriction::DestinationUnknown)
            .structured_content
            .unwrap();
        assert!(unknown["refusal"]["path"].is_null());
        assert!(unknown["refusal"]["message"]
            .as_str()
            .unwrap()
            .contains("full absolute path"));
    }
}
