// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#[cfg(target_os = "windows")]
use async_trait::async_trait;
use cua_driver_core::protocol::ToolResult;
#[cfg(target_os = "windows")]
use cua_driver_core::tool::{Tool, ToolDef};
use serde_json::json;
#[cfg(target_os = "windows")]
use serde_json::Value;

// ── check_permissions ─────────────────────────────────────────────────────────

/// Minimum Windows mandatory integrity RID that grants High integrity
/// (elevated) access (`SECURITY_MANDATORY_HIGH_RID`).
pub(crate) const HIGH_IL_RID: u32 = 0x3000;

/// Raw facts read from the current process's primary access token via Win32.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SelfTokenIntegrity {
    pub integrity_level_rid: u32,
    /// Informational `TokenElevation.TokenIsElevated` flag, if queried.
    /// Not used to override `integrity_level_rid >= HIGH_IL_RID` because
    /// RID-500 Administrator and Task-Scheduler RunLevel=Highest processes run
    /// at High IL (`0x3000`) while `TokenIsElevated` can be `false`.
    pub token_is_elevated: Option<bool>,
}

pub(crate) fn integrity_level_name(rid: u32) -> &'static str {
    match rid {
        0x0000 => "Untrusted",
        0x1000 => "Low",
        0x2000 => "Medium",
        0x2100 => "Medium+",
        0x3000 => "High",
        0x4000 => "System",
        _ => "Unknown",
    }
}

/// Format the `check_permissions` tool result from a native Win32 token query.
///
/// Errors **never** fail open as `"elevated": false`: when the token query
/// fails, `"elevated"` is `null`, `"elevation_known"` is `false`, and
/// `"query_error"` carries the failure detail.
pub(crate) fn build_check_permissions_result(
    probe: Result<SelfTokenIntegrity, String>,
) -> ToolResult {
    match probe {
        Ok(info) => {
            let rid = info.integrity_level_rid;
            let is_elevated = rid >= HIGH_IL_RID;
            let il_name = integrity_level_name(rid);
            let status_text = format!(
                "Process integrity level: {il_name} (RID 0x{rid:04X}, {})\n\
                 UIA accessibility: available (no special permission needed)\n\
                 PostMessage injection: available",
                if is_elevated {
                    "elevated"
                } else {
                    "non-elevated"
                }
            );
            ToolResult::text(status_text).with_structured(json!({
                "elevated": is_elevated,
                "elevation_known": true,
                "integrity_level": il_name,
                "integrity_level_rid": rid,
                "token_is_elevated": info.token_is_elevated,
                "source": "win32_token",
                "uia": true,
                "post_message": true
            }))
        }
        Err(error) => {
            let status_text = format!(
                "Process integrity level: Unavailable (native Win32 token query failed: {error}; elevation unknown)\n\
                 UIA accessibility: available (no special permission needed)\n\
                 PostMessage injection: available"
            );
            ToolResult::text(status_text).with_structured(json!({
                "elevated": null,
                "elevation_known": false,
                "integrity_level": "Unavailable",
                "integrity_level_rid": null,
                "token_is_elevated": null,
                "source": "win32_token_error",
                "query_error": error,
                "uia": true,
                "post_message": true
            }))
        }
    }
}

#[cfg(target_os = "windows")]
pub struct CheckPermissionsTool;
#[cfg(target_os = "windows")]
static PERMS_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[cfg(target_os = "windows")]
#[async_trait]
impl Tool for CheckPermissionsTool {
    fn def(&self) -> &ToolDef {
        PERMS_DEF.get_or_init(|| ToolDef {
            name: "check_permissions".into(),
            description: "Check required permissions for cua-driver-rs on Windows.".into(),
            input_schema: json!({"type":"object","properties":{"prompt":{"type":"boolean","description":"Accepted and ignored: Windows has no permission prompts, so the call only reports state."}},"additionalProperties":false}),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        })
    }

    async fn invoke(&self, _args: Value) -> ToolResult {
        // `elevated` reports the daemon's actual token integrity level, NOT the
        // legacy `TokenIsElevated` UAC-elevation flag. The two diverge in two
        // important cases that matter to cua-driver:
        //
        //   1. RID-500 built-in Administrator — runs at High IL all the time
        //      because RID 500 has no UAC split token (FilterAdministratorToken=0
        //      default). `TokenIsElevated` returns false (never UAC-prompted)
        //      but the IL is High and admin-level access works fine.
        //
        //   2. Task-Scheduler-spawned processes registered at RunLevel=Highest
        //      and triggered by AtLogon — Task Scheduler hands out the user's
        //      full admin token without going through the UAC prompt path, so
        //      `TokenIsElevated` returns false while IL is High.
        //
        // Query the current process's primary token directly via native Win32
        // APIs (`OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY)` +
        // `GetTokenInformation(TokenIntegrityLevel)` into an 8-byte-aligned
        // `Vec<u64>` buffer). Unlike shelling out to `powershell.exe` +
        // `Add-Type`, this has zero subprocess/CLM/WDAC failure modes, cannot
        // be confused by named-pipe thread impersonation, and never fails open
        // as `elevated: false`.
        build_check_permissions_result(query_self_token_integrity())
    }
}

/// Query the current process's primary token integrity level (and best-effort
/// `TokenElevation` flag) directly via Win32 APIs.
#[cfg(target_os = "windows")]
fn query_self_token_integrity() -> Result<SelfTokenIntegrity, String> {
    use windows::Win32::Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE};
    use windows::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsValidSid,
        TokenElevation, TokenIntegrityLevel, TOKEN_ELEVATION, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    struct OwnedHandle(HANDLE);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    unsafe {
        let mut raw_token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token)
            .map_err(|error| format!("OpenProcessToken(GetCurrentProcess): {error}"))?;
        let token = OwnedHandle(raw_token);

        let mut needed = 0u32;
        match GetTokenInformation(token.0, TokenIntegrityLevel, None, 0, &mut needed) {
            Err(error)
                if error.code().0 as u32 == (0x8007_0000 | ERROR_INSUFFICIENT_BUFFER.0)
                    && (needed as usize) >= std::mem::size_of::<TOKEN_MANDATORY_LABEL>() => {}
            Err(error) => {
                return Err(format!(
                    "GetTokenInformation(TokenIntegrityLevel, size probe): {error}"
                ));
            }
            Ok(()) => {
                return Err(
                    "GetTokenInformation(TokenIntegrityLevel, size probe): unexpected empty buffer"
                        .to_owned(),
                );
            }
        }

        // `Vec<u64>` guarantees 8-byte alignment for `TOKEN_MANDATORY_LABEL`
        // and its embedded `PSID` pointer.
        let mut buffer = vec![0u64; (needed as usize).div_ceil(std::mem::size_of::<u64>())];
        GetTokenInformation(
            token.0,
            TokenIntegrityLevel,
            Some(buffer.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
        .map_err(|error| format!("GetTokenInformation(TokenIntegrityLevel): {error}"))?;

        let label = &*(buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>());
        let sid = label.Label.Sid;
        if sid.is_invalid() || !IsValidSid(sid).as_bool() {
            return Err("TokenIntegrityLevel returned an invalid SID".to_owned());
        }
        let count_ptr = GetSidSubAuthorityCount(sid);
        if count_ptr.is_null() || *count_ptr == 0 {
            return Err("TokenIntegrityLevel SID has zero sub-authorities".to_owned());
        }
        let rid_ptr = GetSidSubAuthority(sid, u32::from(*count_ptr) - 1);
        if rid_ptr.is_null() {
            return Err("TokenIntegrityLevel SID missing final RID sub-authority".to_owned());
        }
        let integrity_level_rid = *rid_ptr;

        // Best-effort informational read of `TokenElevation`; failure here must
        // not discard a valid integrity level measurement.
        let mut elevation = TOKEN_ELEVATION::default();
        let mut elev_needed = 0u32;
        let token_is_elevated = GetTokenInformation(
            token.0,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut elev_needed,
        )
        .ok()
        .map(|()| elevation.TokenIsElevated != 0);

        Ok(SelfTokenIntegrity {
            integrity_level_rid,
            token_is_elevated,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_and_system_integrity_levels_report_elevated_true() {
        // RID-500 Administrator / Task Scheduler RunLevel=Highest: High IL
        // even when TokenIsElevated is false.
        let high = build_check_permissions_result(Ok(SelfTokenIntegrity {
            integrity_level_rid: 0x3000,
            token_is_elevated: Some(false),
        }));
        let sc = high.structured_content.expect("structured content");
        assert_eq!(sc["elevated"], json!(true));
        assert_eq!(sc["elevation_known"], json!(true));
        assert_eq!(sc["integrity_level"], json!("High"));
        assert_eq!(sc["integrity_level_rid"], json!(0x3000));
        assert_eq!(sc["token_is_elevated"], json!(false));
        assert_eq!(sc["source"], json!("win32_token"));
        assert_eq!(sc["uia"], json!(true));
        assert_eq!(sc["post_message"], json!(true));

        let system = build_check_permissions_result(Ok(SelfTokenIntegrity {
            integrity_level_rid: 0x4000,
            token_is_elevated: Some(true),
        }));
        let sc = system.structured_content.expect("structured content");
        assert_eq!(sc["elevated"], json!(true));
        assert_eq!(sc["integrity_level"], json!("System"));
        assert_eq!(sc["integrity_level_rid"], json!(0x4000));
    }

    #[test]
    fn medium_and_lower_integrity_levels_report_elevated_false() {
        for (rid, expected_name) in [
            (0x0000, "Untrusted"),
            (0x1000, "Low"),
            (0x2000, "Medium"),
            (0x2100, "Medium+"),
        ] {
            let result = build_check_permissions_result(Ok(SelfTokenIntegrity {
                integrity_level_rid: rid,
                token_is_elevated: Some(false),
            }));
            let sc = result.structured_content.expect("structured content");
            assert_eq!(sc["elevated"], json!(false), "rid 0x{rid:04x}");
            assert_eq!(sc["elevation_known"], json!(true), "rid 0x{rid:04x}");
            assert_eq!(sc["integrity_level"], json!(expected_name));
            assert_eq!(sc["integrity_level_rid"], json!(rid));
            assert_eq!(sc["source"], json!("win32_token"));
        }
    }

    #[test]
    fn token_query_error_never_fails_open_as_elevated_false() {
        let result = build_check_permissions_result(Err(
            "OpenProcessToken(GetCurrentProcess): Access is denied".to_owned(),
        ));
        let sc = result.structured_content.expect("structured content");
        assert!(
            sc["elevated"].is_null(),
            "failed token query must not claim elevated: false; got {sc:?}"
        );
        assert_ne!(sc["elevated"], json!(false));
        assert_eq!(sc["elevation_known"], json!(false));
        assert_eq!(sc["integrity_level"], json!("Unavailable"));
        assert!(sc["integrity_level_rid"].is_null());
        assert!(sc["token_is_elevated"].is_null());
        assert_eq!(sc["source"], json!("win32_token_error"));
        assert!(sc["query_error"]
            .as_str()
            .expect("query_error string")
            .contains("Access is denied"));
        assert_eq!(sc["uia"], json!(true));
        assert_eq!(sc["post_message"], json!(true));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn native_win32_token_integrity_query_succeeds_for_current_process() {
        let info = query_self_token_integrity().expect("current process token query must succeed");
        assert!(
            info.integrity_level_rid >= 0x1000,
            "unexpected integrity RID: 0x{:04x}",
            info.integrity_level_rid
        );
        let result = build_check_permissions_result(Ok(info));
        let sc = result.structured_content.expect("structured content");
        assert!(sc["elevated"].is_boolean());
        assert_eq!(sc["source"], json!("win32_token"));
    }
}
