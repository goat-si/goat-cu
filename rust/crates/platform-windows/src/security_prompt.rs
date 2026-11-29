// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Refuse input to system security prompts.

use crate::input_refusal::InputRefused;
use cua_driver_core::security_prompt::{
    windows_input_desktop_is_secure, windows_prompt_owner, PromptInput, SECURITY_PROMPT_PROTECTED,
};

fn refusal(reason: &'static str) -> InputRefused {
    InputRefused::new(
        SECURITY_PROMPT_PROTECTED,
        reason,
        "This may be a system security or consent prompt. Nothing was sent; leave it to the user.",
    )
}

pub fn decide(
    prompt: PromptInput,
    input_desktop: Option<&str>,
    target_image: Option<&str>,
    foreground_image: Option<Option<&str>>,
) -> Result<(), InputRefused> {
    if prompt == PromptInput::Allow {
        return Ok(());
    }
    if windows_input_desktop_is_secure(input_desktop) {
        return Err(refusal("secure_input_desktop").with("input_desktop", input_desktop));
    }
    let target = target_image.ok_or_else(|| refusal("prompt_owner_unreadable"))?;
    if let Some(owner) = windows_prompt_owner(target) {
        return Err(refusal("target_is_security_prompt").with("owner", owner));
    }
    if let Some(image) = foreground_image {
        let image = image.ok_or_else(|| refusal("prompt_owner_unreadable"))?;
        if let Some(owner) = windows_prompt_owner(image) {
            return Err(refusal("security_prompt_in_foreground").with("owner", owner));
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
pub fn refuse_target(prompt: PromptInput, hwnd: u64) -> Result<(), InputRefused> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetForegroundWindow, GetWindowThreadProcessId, GA_ROOT,
    };
    unsafe fn image(hwnd: HWND) -> Option<String> {
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        crate::history::process_executable_path(pid).map(|p| p.to_string_lossy().into_owned())
    }
    if prompt == PromptInput::Allow {
        return Ok(());
    }
    unsafe {
        let desktop = crate::diagnostics::desktop_state().input_desktop_name;
        let target = image(GetAncestor(HWND(hwnd as usize as *mut _), GA_ROOT));
        let foreground = GetForegroundWindow();
        let foreground_image = if foreground.0.is_null() {
            None
        } else {
            Some(image(foreground))
        };
        decide(
            prompt,
            desktop.as_deref(),
            target.as_deref(),
            foreground_image.as_ref().map(|v| v.as_deref()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn secure_desktop_and_unreadable_owners_refuse() {
        assert_eq!(
            decide(PromptInput::Refuse, None, Some("app.exe"), None)
                .unwrap_err()
                .reason,
            "secure_input_desktop"
        );
        assert_eq!(
            decide(PromptInput::Refuse, Some("Default"), None, None)
                .unwrap_err()
                .reason,
            "prompt_owner_unreadable"
        );
        assert_eq!(
            decide(
                PromptInput::Refuse,
                Some("Default"),
                Some("app.exe"),
                Some(None)
            )
            .unwrap_err()
            .reason,
            "prompt_owner_unreadable"
        );
        assert!(decide(PromptInput::Allow, None, None, Some(None)).is_ok());
    }
    #[test]
    fn target_and_foreground_prompts_refuse() {
        assert_eq!(
            decide(
                PromptInput::Refuse,
                Some("Default"),
                Some("CONSENT.EXE"),
                None
            )
            .unwrap_err()
            .reason,
            "target_is_security_prompt"
        );
        assert_eq!(
            decide(
                PromptInput::Refuse,
                Some("Default"),
                Some("app.exe"),
                Some(Some("LockApp.exe"))
            )
            .unwrap_err()
            .reason,
            "security_prompt_in_foreground"
        );
        assert!(decide(PromptInput::Refuse, Some("Default"), Some("app.exe"), None).is_ok());
    }
}
