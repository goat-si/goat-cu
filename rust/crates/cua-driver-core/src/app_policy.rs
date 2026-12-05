// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Three-tier application authorization policy and fail-closed code signing
//! identity verification primitives.
//!
//! Applications are classified case-insensitively by bundle identifier,
//! reverse-DNS prefix, or executable basename into three tiers:
//!
//! - [`AppGrantTier::HardDenied`]: OS authentication, keychain, system policy,
//!   and privilege-elevation surfaces. Refused outside explicit unrestricted
//!   mode.
//! - [`AppGrantTier::SessionOnly`]: High-blast-radius user applications (mail,
//!   messaging, file managers, credential vaults). Permitted for task/session
//!   grants, but persistent (`"always"`) promotion is refused with
//!   [`PERSISTENT_GRANT_FORBIDDEN_CODE`].
//! - [`AppGrantTier::Allowable`]: General applications eligible for task,
//!   session, or persistent grants.
//!
//! Persistent or pinned grants may optionally declare a [`SigningIdentitySpec`]
//! (Team ID + signing ID and/or CDHash). When declared, authorization fails
//! closed with [`APP_IDENTITY_MISMATCH_CODE`] (`effect_started: false`) if the
//! executable path is missing, no platform verifier is installed, the signature
//! cannot be read, or any pinned field mismatches.

use std::fmt;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};

/// Stable refusal code when a `HardDenied` application is requested outside
/// explicit unrestricted mode.
pub const HARD_DENIED_APP_CODE: &str = "hard_denied_app";

/// Stable refusal code when a `SessionOnly` application requests persistent
/// (`"always"`) grant promotion.
pub const PERSISTENT_GRANT_FORBIDDEN_CODE: &str = "persistent_grant_forbidden";

/// Stable refusal code when a grant's pinned code-signing identity fails
/// verification or cannot be read.
pub const APP_IDENTITY_MISMATCH_CODE: &str = "app_identity_mismatch";

/// Three-tier risk classification for desktop application grants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppGrantTier {
    /// General application eligible for task, session, or persistent grants.
    Allowable,
    /// High-blast-radius application (mail, messaging, file manager, vault):
    /// allowed for task/session grants, never persistent/"always" promotion.
    SessionOnly,
    /// OS security, keychain, system settings, or privilege-elevation surface:
    /// refused outside explicit unrestricted mode.
    HardDenied,
}

impl AppGrantTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HardDenied => "hard_denied",
            Self::SessionOnly => "session_only",
            Self::Allowable => "allowable",
        }
    }
}

/// Requested lifetime scope of an application grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppGrantScope {
    Task,
    #[default]
    Session,
    #[serde(alias = "always")]
    Persistent,
}

impl AppGrantScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Session => "session",
            Self::Persistent => "persistent",
        }
    }

    /// Parse a manifest `scope` value (`"task"`, `"session"`, `"persistent"`, or `"always"`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "task" => Ok(Self::Task),
            "session" => Ok(Self::Session),
            "persistent" | "always" => Ok(Self::Persistent),
            other => Err(format!(
                "unsupported application grant scope '{other}'; expected task, session, persistent, or always"
            )),
        }
    }
}

/// Structured pre-execution refusal returned by application policy and signing
/// identity checks. Always reports `effect_started: false`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppPolicyRefusal {
    pub code: String,
    pub message: String,
    pub tier: AppGrantTier,
    pub effect_started: bool,
}

impl AppPolicyRefusal {
    pub fn new(code: &'static str, tier: AppGrantTier, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            tier,
            effect_started: false,
        }
    }
}

impl fmt::Display for AppPolicyRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for AppPolicyRefusal {}

const HARD_DENIED_EXACT_IDS: &[&str] = &[
    "com.apple.keychainaccess",
    "com.apple.securityagent",
    "com.apple.systempreferences",
    "com.apple.systemsettings",
    "com.apple.authorizationhost",
    "com.apple.coreautha",
    "com.apple.usernotificationcenter",
    "com.apple.screenlock",
];

const HARD_DENIED_PREFIXES: &[&str] = &[
    "com.apple.localauthentication.",
    "com.apple.security.",
    "org.freedesktop.policykit.",
];

const HARD_DENIED_EXECUTABLES: &[&str] = &[
    "keychain access",
    "securityagent",
    "coreautha",
    "authorizationhost",
    "consent",
    "credwiz",
    "runas",
    "sudo",
    "su",
    "pkexec",
    "gksudo",
    "kdesudo",
    "polkit-gnome-authentication-agent-1",
    "polkit-kde-authentication-agent-1",
];

const SESSION_ONLY_EXACT_IDS: &[&str] = &[
    // Mail
    "com.apple.mail",
    "com.microsoft.outlook",
    "org.mozilla.thunderbird",
    "com.readdle.smartemail-macos",
    "com.readdle.sparkdesktop",
    "com.superhuman.electron",
    "ch.protonmail.desktop",
    "com.postbox-inc.postbox",
    // Messaging
    "com.apple.mobilesms",
    "com.tinyspeck.slackmacgap",
    "com.hnc.discord",
    "ru.keepcoder.telegram",
    "org.telegram.desktop",
    "net.whatsapp.whatsapp",
    "desktop.whatsapp",
    "org.whispersystems.signal-desktop",
    "com.microsoft.teams",
    "com.microsoft.teams2",
    "im.riot.app",
    "io.element.desktop",
    // File managers
    "com.apple.finder",
    "com.binarynights.forklift",
    "com.panic.transmit",
    "io.cyberduck",
];

const SESSION_ONLY_PREFIXES: &[&str] = &[
    // Credential vaults
    "com.1password.",
    "com.agilebits.",
    "com.bitwarden.",
    "org.keepassxc.",
    "com.lastpass.",
    "com.dashlane.",
    "com.keepersecurity.",
    "com.nordpass.",
    "com.enpass.",
    "com.yubico.",
    // Messaging / mail suite prefixes
    "com.tinyspeck.slack",
    "com.microsoft.teams.",
    "org.mozilla.thunderbird.",
];

const SESSION_ONLY_EXECUTABLES: &[&str] = &[
    // Mail
    "mail",
    "outlook",
    "hxoutlook",
    "olk",
    "thunderbird",
    "geary",
    "evolution",
    "mailspring",
    // Messaging
    "messages",
    "slack",
    "discord",
    "telegram",
    "telegram-desktop",
    "whatsapp",
    "signal",
    "signal-desktop",
    "ms-teams",
    "teams",
    // File managers
    "finder",
    "explorer",
    "nautilus",
    "dolphin",
    "thunar",
    "nemo",
    "pcmanfm",
    "caja",
    // Credential vaults
    "1password",
    "bitwarden",
    "keepass",
    "keepassxc",
    "lastpass",
    "dashlane",
    "keeper",
    "nordpass",
    "enpass",
];

fn normalize_executable_basename(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let last_component = trimmed
        .rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())?;
    let lower = last_component.to_ascii_lowercase();
    let stripped = lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".app"))
        .unwrap_or(&lower);
    (!stripped.is_empty()).then(|| stripped.to_owned())
}

fn app_bundle_name_from_path(raw: &str) -> Option<String> {
    raw.split(['/', '\\']).find_map(|segment| {
        let lower = segment.to_ascii_lowercase();
        lower
            .strip_suffix(".app")
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    })
}

fn matches_bundle_or_prefix(normalized: &str, exact: &[&str], prefixes: &[&str]) -> bool {
    exact.contains(&normalized)
        || prefixes
            .iter()
            .any(|prefix| normalized.starts_with(prefix))
}

fn classify_single_identifier(raw: &str) -> AppGrantTier {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return AppGrantTier::Allowable;
    }

    let is_path = normalized.contains('/') || normalized.contains('\\');
    if !is_path {
        if matches_bundle_or_prefix(&normalized, HARD_DENIED_EXACT_IDS, HARD_DENIED_PREFIXES) {
            return AppGrantTier::HardDenied;
        }
        if matches_bundle_or_prefix(&normalized, SESSION_ONLY_EXACT_IDS, SESSION_ONLY_PREFIXES) {
            return AppGrantTier::SessionOnly;
        }
    }

    let basename = normalize_executable_basename(&normalized);
    let bundle_name = app_bundle_name_from_path(&normalized);
    for candidate in [basename.as_deref(), bundle_name.as_deref()]
        .into_iter()
        .flatten()
    {
        if HARD_DENIED_EXECUTABLES.contains(&candidate) {
            return AppGrantTier::HardDenied;
        }
    }
    for candidate in [basename.as_deref(), bundle_name.as_deref()]
        .into_iter()
        .flatten()
    {
        if SESSION_ONLY_EXECUTABLES.contains(&candidate) {
            return AppGrantTier::SessionOnly;
        }
    }

    AppGrantTier::Allowable
}

/// Classify an application by its optional `bundle_id` and/or `executable`
/// path (case-insensitive). When both are supplied, the stricter tier wins.
pub fn classify_app_tier(bundle_id: Option<&str>, executable: Option<&str>) -> AppGrantTier {
    let by_bundle = bundle_id.map_or(AppGrantTier::Allowable, classify_single_identifier);
    let by_exe = executable.map_or(AppGrantTier::Allowable, classify_single_identifier);
    by_bundle.max(by_exe)
}

/// Evaluate whether an application may be granted under `scope` and
/// `unrestricted_mode`.
///
/// - `HardDenied` is refused unless `unrestricted_mode == true`.
/// - `SessionOnly` refuses [`AppGrantScope::Persistent`] (`"always"`) with
///   [`PERSISTENT_GRANT_FORBIDDEN_CODE`] while permitting task/session grants.
/// - `Allowable` permits task, session, and persistent grants.
pub fn evaluate_app_grant(
    bundle_id: Option<&str>,
    executable: Option<&str>,
    scope: AppGrantScope,
    unrestricted_mode: bool,
) -> Result<AppGrantTier, AppPolicyRefusal> {
    let tier = classify_app_tier(bundle_id, executable);
    let label = bundle_id.or(executable).unwrap_or("<unknown>");
    if tier == AppGrantTier::HardDenied && !unrestricted_mode {
        return Err(AppPolicyRefusal::new(
            HARD_DENIED_APP_CODE,
            tier,
            format!(
                "application '{label}' is hard-denied outside explicit unrestricted mode"
            ),
        ));
    }
    if tier == AppGrantTier::SessionOnly && scope == AppGrantScope::Persistent {
        return Err(AppPolicyRefusal::new(
            PERSISTENT_GRANT_FORBIDDEN_CODE,
            tier,
            format!(
                "application '{label}' is session-only and cannot be promoted to a persistent/always grant"
            ),
        ));
    }
    Ok(tier)
}

/// Optional cryptographic signing identity pin carried on an application grant.
///
/// At least one of `team_id`, `signing_id`, or `cdhash` must be set when the
/// object is declared. Every declared field must match the verified binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SigningIdentitySpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdhash: Option<String>,
}

impl SigningIdentitySpec {
    /// Trim and validate declared signing identity fields.
    pub fn normalized(&self) -> Result<Self, String> {
        let team_id = self
            .team_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        let signing_id = self
            .signing_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        let cdhash = self
            .cdhash
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(|v| {
                let lower = v.to_ascii_lowercase();
                if lower.len() < 40
                    || lower.len() > 64
                    || !lower.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(format!(
                        "signing_identity.cdhash '{v}' must be a 40..=64 character hex digest"
                    ));
                }
                Ok(lower)
            })
            .transpose()?;

        if team_id.is_none() && signing_id.is_none() && cdhash.is_none() {
            return Err(
                "signing_identity must declare at least one of team_id, signing_id, or cdhash"
                    .to_owned(),
            );
        }

        Ok(Self {
            team_id,
            signing_id,
            cdhash,
        })
    }

    /// Return `true` iff every field declared in `self` matches `observed`.
    pub fn matches(&self, observed: &ObservedCodeIdentity) -> bool {
        if let Some(expected_team) = self.team_id.as_deref() {
            if observed.team_id.as_deref() != Some(expected_team) {
                return false;
            }
        }
        if let Some(expected_signing) = self.signing_id.as_deref() {
            if observed.signing_id.as_deref() != Some(expected_signing) {
                return false;
            }
        }
        if let Some(expected_cdhash) = self.cdhash.as_deref() {
            let matches_cdhash = observed
                .cdhash
                .as_deref()
                .is_some_and(|actual| actual.eq_ignore_ascii_case(expected_cdhash));
            if !matches_cdhash {
                return false;
            }
        }
        true
    }
}

/// Code-signing identity read from an executable or running process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedCodeIdentity {
    pub team_id: Option<String>,
    pub signing_id: Option<String>,
    pub cdhash: Option<String>,
}

/// Platform hook for read-only executable code-signing inspection.
pub trait SigningIdentityVerifier: Send + Sync {
    fn inspect_executable(
        &self,
        executable_path: &Path,
        pid: Option<i64>,
    ) -> Result<ObservedCodeIdentity, String>;
}

static SIGNING_IDENTITY_VERIFIER: OnceLock<Arc<dyn SigningIdentityVerifier>> = OnceLock::new();

/// Install the process-wide read-only signing identity verifier (e.g. from
/// `platform-macos`). Returns `false` if one was already installed.
pub fn install_signing_identity_verifier(verifier: Arc<dyn SigningIdentityVerifier>) -> bool {
    SIGNING_IDENTITY_VERIFIER.set(verifier).is_ok()
}

/// Return the installed process-wide signing identity verifier, if any.
pub fn installed_signing_identity_verifier() -> Option<&'static dyn SigningIdentityVerifier> {
    SIGNING_IDENTITY_VERIFIER.get().map(Arc::as_ref)
}

/// Verify an attested executable against a pinned [`SigningIdentitySpec`].
///
/// Fails closed with [`APP_IDENTITY_MISMATCH_CODE`] (`effect_started: false`)
/// if `executable_path` is absent, no verifier is available, signature reading
/// fails, or any declared field mismatches.
pub fn verify_signing_identity(
    spec: &SigningIdentitySpec,
    tier: AppGrantTier,
    executable_path: Option<&Path>,
    pid: Option<i64>,
    verifier: Option<&dyn SigningIdentityVerifier>,
) -> Result<(), AppPolicyRefusal> {
    let Some(path) = executable_path.filter(|p| !p.as_os_str().is_empty()) else {
        return Err(AppPolicyRefusal::new(
            APP_IDENTITY_MISMATCH_CODE,
            tier,
            "pinned signing_identity requires an OS-attested executable path",
        ));
    };
    let verifier: &dyn SigningIdentityVerifier = match verifier {
        Some(v) => v,
        None => match installed_signing_identity_verifier() {
            Some(v) => v,
            None => {
                return Err(AppPolicyRefusal::new(
                    APP_IDENTITY_MISMATCH_CODE,
                    tier,
                    format!(
                        "no signing identity verifier available to verify '{}'",
                        path.display()
                    ),
                ));
            }
        },
    };
    let observed = verifier.inspect_executable(path, pid).map_err(|reason| {
        AppPolicyRefusal::new(
            APP_IDENTITY_MISMATCH_CODE,
            tier,
            format!(
                "unable to verify code signature for '{}': {reason}",
                path.display()
            ),
        )
    })?;
    if !spec.matches(&observed) {
        return Err(AppPolicyRefusal::new(
            APP_IDENTITY_MISMATCH_CODE,
            tier,
            format!(
                "code signature mismatch for '{}' (observed team_id={:?}, signing_id={:?})",
                path.display(),
                observed.team_id,
                observed.signing_id
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StaticVerifier(Result<ObservedCodeIdentity, String>);

    impl SigningIdentityVerifier for StaticVerifier {
        fn inspect_executable(
            &self,
            _executable_path: &Path,
            _pid: Option<i64>,
        ) -> Result<ObservedCodeIdentity, String> {
            self.0.clone()
        }
    }

    #[test]
    fn classifies_hard_denied_session_only_and_allowable_case_insensitively() {
        // HardDenied (bundle, prefix, executable)
        assert_eq!(
            classify_app_tier(Some("COM.APPLE.KEYCHAINACCESS"), None),
            AppGrantTier::HardDenied
        );
        assert_eq!(
            classify_app_tier(Some("com.apple.LocalAuthentication.UIAgent"), None),
            AppGrantTier::HardDenied
        );
        assert_eq!(
            classify_app_tier(None, Some("/usr/bin/SUDO")),
            AppGrantTier::HardDenied
        );
        assert_eq!(
            classify_app_tier(None, Some(r"C:\Windows\System32\Consent.EXE")),
            AppGrantTier::HardDenied
        );

        // SessionOnly (mail, messaging, file manager, credential vault)
        assert_eq!(
            classify_app_tier(Some("COM.APPLE.MAIL"), None),
            AppGrantTier::SessionOnly
        );
        assert_eq!(
            classify_app_tier(Some("com.tinyspeck.slackmacgap"), None),
            AppGrantTier::SessionOnly
        );
        assert_eq!(
            classify_app_tier(Some("com.apple.Finder"), None),
            AppGrantTier::SessionOnly
        );
        assert_eq!(
            classify_app_tier(Some("com.1password.1password"), None),
            AppGrantTier::SessionOnly
        );
        assert_eq!(
            classify_app_tier(None, Some("/Applications/Bitwarden.app/Contents/MacOS/Bitwarden")),
            AppGrantTier::SessionOnly
        );
        assert_eq!(
            classify_app_tier(None, Some(r"C:\Windows\explorer.exe")),
            AppGrantTier::SessionOnly
        );

        // Allowable
        assert_eq!(
            classify_app_tier(Some("com.apple.TextEdit"), None),
            AppGrantTier::Allowable
        );
        assert_eq!(
            classify_app_tier(None, Some("/usr/local/bin/my-editor")),
            AppGrantTier::Allowable
        );

        // Stricter tier wins when bundle_id and executable disagree
        assert_eq!(
            classify_app_tier(
                Some("com.apple.TextEdit"),
                Some("/System/Library/CoreServices/SecurityAgent.app/Contents/MacOS/SecurityAgent")
            ),
            AppGrantTier::HardDenied
        );
    }

    #[test]
    fn enforces_three_tier_scope_and_unrestricted_rules() {
        // HardDenied refused outside unrestricted mode, allowed only when unrestricted.
        let refused = evaluate_app_grant(
            Some("com.apple.keychainaccess"),
            None,
            AppGrantScope::Session,
            false,
        )
        .unwrap_err();
        assert_eq!(refused.code, HARD_DENIED_APP_CODE);
        assert_eq!(refused.tier, AppGrantTier::HardDenied);
        assert!(!refused.effect_started);
        assert_eq!(
            evaluate_app_grant(
                Some("com.apple.keychainaccess"),
                None,
                AppGrantScope::Session,
                true,
            ),
            Ok(AppGrantTier::HardDenied)
        );

        // SessionOnly permits task & session grants, refuses persistent/"always".
        assert_eq!(
            evaluate_app_grant(Some("com.apple.mail"), None, AppGrantScope::Task, false),
            Ok(AppGrantTier::SessionOnly)
        );
        assert_eq!(
            evaluate_app_grant(Some("com.apple.mail"), None, AppGrantScope::Session, false),
            Ok(AppGrantTier::SessionOnly)
        );
        let refused_always = evaluate_app_grant(
            Some("com.apple.mail"),
            None,
            AppGrantScope::parse("always").unwrap(),
            false,
        )
        .unwrap_err();
        assert_eq!(refused_always.code, PERSISTENT_GRANT_FORBIDDEN_CODE);
        assert_eq!(refused_always.tier, AppGrantTier::SessionOnly);
        assert!(!refused_always.effect_started);

        // Allowable permits persistent/"always".
        assert_eq!(
            evaluate_app_grant(
                Some("com.apple.TextEdit"),
                None,
                AppGrantScope::Persistent,
                false,
            ),
            Ok(AppGrantTier::Allowable)
        );
    }

    #[test]
    fn signing_identity_verification_fails_closed_on_mismatch_or_unreadable() {
        let spec = SigningIdentitySpec {
            team_id: Some("TEAM123456".into()),
            signing_id: Some("com.example.editor".into()),
            cdhash: Some("aabbccddeeff00112233445566778899aabbccdd".into()),
        }
        .normalized()
        .unwrap();

        let matching = StaticVerifier(Ok(ObservedCodeIdentity {
            team_id: Some("TEAM123456".into()),
            signing_id: Some("com.example.editor".into()),
            cdhash: Some("AABBCCDDEEFF00112233445566778899AABBCCDD".into()),
        }));
        assert!(verify_signing_identity(
            &spec,
            AppGrantTier::Allowable,
            Some(Path::new("/Applications/Editor.app/Contents/MacOS/Editor")),
            Some(42),
            Some(&matching),
        )
        .is_ok());

        // Mismatched team_id fails closed with app_identity_mismatch & effect_started=false.
        let wrong_team = StaticVerifier(Ok(ObservedCodeIdentity {
            team_id: Some("EVIL999999".into()),
            signing_id: Some("com.example.editor".into()),
            cdhash: Some("aabbccddeeff00112233445566778899aabbccdd".into()),
        }));
        let err = verify_signing_identity(
            &spec,
            AppGrantTier::Allowable,
            Some(Path::new("/Applications/Editor.app/Contents/MacOS/Editor")),
            Some(42),
            Some(&wrong_team),
        )
        .unwrap_err();
        assert_eq!(err.code, APP_IDENTITY_MISMATCH_CODE);
        assert!(!err.effect_started);

        // Unreadable signature fails closed.
        let unreadable = StaticVerifier(Err("codesign missing".into()));
        let err = verify_signing_identity(
            &spec,
            AppGrantTier::Allowable,
            Some(Path::new("/Applications/Editor.app/Contents/MacOS/Editor")),
            None,
            Some(&unreadable),
        )
        .unwrap_err();
        assert_eq!(err.code, APP_IDENTITY_MISMATCH_CODE);
        assert!(!err.effect_started);

        // Missing executable path fails closed.
        let err = verify_signing_identity(
            &spec,
            AppGrantTier::Allowable,
            None,
            None,
            Some(&matching),
        )
        .unwrap_err();
        assert_eq!(err.code, APP_IDENTITY_MISMATCH_CODE);
        assert!(!err.effect_started);
    }
}
