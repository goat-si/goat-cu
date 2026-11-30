// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Fast fail-closed macOS lockscreen precheck.
//!
//! Reads `CGSSessionScreenIsLocked` from `CGSessionCopyCurrentDictionary()`
//! (< 2 ms) so input tools refuse immediately with `screen_locked` and
//! `effect_started: false` instead of stalling against empty accessibility
//! trees while the login session is locked.

#[cfg(not(test))]
use core_foundation::base::{CFType, TCFType};
#[cfg(not(test))]
use core_foundation::boolean::CFBoolean;
#[cfg(not(test))]
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
#[cfg(not(test))]
use core_foundation::number::CFNumber;
#[cfg(not(test))]
use core_foundation::string::CFString;
use cua_driver_contract::ErrorDisposition;
use cua_driver_core::protocol::ToolResult;

/// Machine-readable refusal code when the macOS session screen is locked.
pub const SCREEN_LOCKED_CODE: &str = "screen_locked";

#[cfg(not(test))]
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
}

/// Pure decoder for the `CGSSessionScreenIsLocked` dictionary value.
pub(crate) fn parse_lock_flag(boolean: Option<bool>, number: Option<i64>) -> bool {
    if let Some(flag) = boolean {
        return flag;
    }
    number.is_some_and(|n| n != 0)
}

/// Returns `true` when the active macOS login session reports
/// `CGSSessionScreenIsLocked`.
///
/// Returns `false` when the session dictionary is unavailable (headless or
/// non-GUI session) or when the key is absent/false.
pub fn is_screen_locked() -> bool {
    #[cfg(test)]
    {
        fixture::locked().unwrap_or(false)
    }
    #[cfg(not(test))]
    unsafe {
        let raw = CGSessionCopyCurrentDictionary();
        if raw.is_null() {
            return false;
        }
        // SAFETY: `CGSessionCopyCurrentDictionary` follows the Core Foundation
        // Create/Copy rule and returns a +1 owned reference.
        let dict: CFDictionary = CFDictionary::wrap_under_create_rule(raw);
        let key = CFString::from_static_string("CGSSessionScreenIsLocked");
        let Some(ptr) = dict.find(key.as_CFTypeRef() as *const _) else {
            return false;
        };
        if (*ptr).is_null() {
            return false;
        }
        let value = CFType::wrap_under_get_rule(*ptr as _);
        let boolean = value.downcast::<CFBoolean>().map(bool::from);
        let number = value.downcast::<CFNumber>().and_then(|n| n.to_i64());
        parse_lock_flag(boolean, number)
    }
}

/// Build the structured fail-closed refusal returned when the screen is locked.
pub fn screen_locked_refusal() -> ToolResult {
    let message =
        "The macOS login session screen is locked (`CGSSessionScreenIsLocked`), so nothing was sent.";
    ToolResult::error(message)
        .with_disposition(ErrorDisposition::NOT_DELIVERED)
        .with_structured(serde_json::json!({
            "status": "refused",
            "effect": "refused",
            "effect_started": false,
            "dispatched": false,
            "code": SCREEN_LOCKED_CODE,
            "refusal": {
                "code": SCREEN_LOCKED_CODE,
                "effect_started": false,
                "message": message,
                "next_step": "Unlock the macOS session before sending desktop input.",
            }
        }))
}

/// Fail closed before sending any input when the macOS screen is locked.
pub fn refuse_if_locked() -> Result<(), ToolResult> {
    if is_screen_locked() {
        Err(screen_locked_refusal())
    } else {
        Ok(())
    }
}

/// Thread-local test fixture to simulate a locked or unlocked macOS session
/// without touching the host's real screen lock.
#[cfg(test)]
pub(crate) mod fixture {
    use std::cell::Cell;

    thread_local! {
        static LOCKED: Cell<Option<bool>> = const { Cell::new(None) };
    }

    pub(crate) struct Guard {
        previous: Option<bool>,
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            LOCKED.with(|slot| slot.set(self.previous));
        }
    }

    pub(crate) struct ScreenLocked;

    impl ScreenLocked {
        pub(crate) fn start() -> Guard {
            let previous = LOCKED.with(|slot| slot.replace(Some(true)));
            Guard { previous }
        }

        pub(crate) fn unlocked() -> Guard {
            let previous = LOCKED.with(|slot| slot.replace(Some(false)));
            Guard { previous }
        }
    }

    pub(super) fn locked() -> Option<bool> {
        LOCKED.with(Cell::get)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_flag_decodes_boolean_and_numeric_values() {
        assert!(parse_lock_flag(Some(true), None));
        assert!(!parse_lock_flag(Some(false), None));
        assert!(parse_lock_flag(None, Some(1)));
        assert!(!parse_lock_flag(None, Some(0)));
        assert!(!parse_lock_flag(None, None));
    }

    #[test]
    fn locked_session_refuses_fail_closed_with_effect_started_false() {
        let _guard = fixture::ScreenLocked::start();
        assert!(is_screen_locked());
        let refusal = refuse_if_locked().expect_err("locked session must refuse");
        assert_eq!(refusal.is_error, Some(true));
        assert_eq!(refusal.disposition, Some(ErrorDisposition::NOT_DELIVERED));
        let structured = refusal.structured_content.expect("structured refusal");
        assert_eq!(structured["status"], "refused");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["effect_started"], false);
        assert_eq!(structured["dispatched"], false);
        assert_eq!(structured["code"], SCREEN_LOCKED_CODE);
        assert_eq!(structured["refusal"]["code"], SCREEN_LOCKED_CODE);
        assert_eq!(structured["refusal"]["effect_started"], false);
    }

    #[test]
    fn unlocked_session_allows_dispatch() {
        let _guard = fixture::ScreenLocked::unlocked();
        assert!(!is_screen_locked());
        assert!(refuse_if_locked().is_ok());
    }
}
