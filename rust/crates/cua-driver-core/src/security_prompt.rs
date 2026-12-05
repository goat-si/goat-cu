// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Operating-system security and consent prompts are the user's to answer.
//!
//! "HoloWork would like to access data from other apps", a password or
//! Touch ID sheet, an accessibility-control request and a Gatekeeper warning
//! each grant or refuse access on the user's behalf. An agent clicked Allow
//! on the first one. Input whose target window, or whose screen point,
//! belongs to such a prompt is refused with [`SECURITY_PROMPT_PROTECTED`]
//! before any event is sent. Reading the prompt (window state, screenshots)
//! stays allowed.
//!
//! The refusal is the `os_security_prompt` enforcement adapter in
//! [`crate::authorization`]. It holds in every permission mode except
//! `unrestricted`, which a trusted host enables at launch for a disposable
//! machine; there input may answer the prompt (an unattended VM seed, say).
//! The dispatch boundary decides once per call ([`PromptInput::for_mode`])
//! and hands the platform the decision as a reserved argument that callers
//! cannot set.
//!
//! The platform supplies the owner's identity; this module decides.
//!
//! - macOS: the bundle ids and process names in [`MACOS_PROMPT_OWNERS`].
//!   UserNotificationCenter also draws daemon alerts that grant nothing
//!   ("… quit unexpectedly"), so its windows count only when
//!   [`is_consent_alert`] says so.
//! - Windows: input is refused while the input desktop is not the user's
//!   `Default` desktop (the UAC secure desktop, the lock screen), and when the
//!   target or the foreground window belongs to the UAC consent, credential or
//!   lock-screen process ([`WINDOWS_PROMPT_OWNERS`]).
//! - Linux: the executables in [`LINUX_PROMPT_OWNERS`]: polkit
//!   authentication agents of each desktop, the GCR system prompter, GnuPG
//!   pinentry dialogs and the KDE wallet daemon. Every window they draw is a
//!   prompt ([`linux_prompt_owner`]).

use serde_json::{json, Value};

use crate::authorization::{ModeBehavior, PermissionMode};
use crate::protocol::ToolResult;

/// The enforcement adapter that owns this refusal.
pub const ADAPTER_ID: &str = "os_security_prompt";

/// The refusal code for input aimed at a security or consent prompt.
pub const SECURITY_PROMPT_PROTECTED: &str = "security_prompt_protected";

/// Reserved argument the dispatch boundary sets when the call's permission
/// mode lets input reach a prompt. Reserved (`_`) arguments are stripped from
/// caller input before dispatch, so only the boundary can set it.
pub const ALLOW_ARG: &str = "_security_prompt_input_allowed";

/// Whether this call may send input to a security or consent prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptInput {
    Refuse,
    Allow,
}

impl PromptInput {
    /// The `os_security_prompt` adapter's decision for `mode`.
    pub fn for_mode(mode: PermissionMode) -> Self {
        let adapter = crate::authorization::ENFORCEMENT_ADAPTERS
            .iter()
            .find(|adapter| adapter.id == ADAPTER_ID)
            .expect("the os_security_prompt adapter is declared");
        match adapter.profile_behavior.for_mode(mode) {
            ModeBehavior::Allow => Self::Allow,
            ModeBehavior::Deny | ModeBehavior::RequireGrant | ModeBehavior::AllowWithoutGrant => {
                Self::Refuse
            }
        }
    }

    /// The decision the dispatch boundary left on a call's arguments. A call
    /// that did not pass through the boundary is refused.
    pub fn from_args(args: &Value) -> Self {
        if args.get(ALLOW_ARG).and_then(Value::as_bool) == Some(true) {
            Self::Allow
        } else {
            Self::Refuse
        }
    }

    /// Record the decision on the dispatched arguments.
    pub fn stamp(self, args: &mut Value) {
        if let (Self::Allow, Some(object)) = (self, args.as_object_mut()) {
            object.insert(ALLOW_ARG.to_owned(), Value::Bool(true));
        }
    }
}

/// Process images that own Windows security prompts.
pub const WINDOWS_PROMPT_OWNERS: &[&str] =
    &["consent.exe", "CredentialUIBroker.exe", "LockApp.exe"];

/// Return the canonical prompt owner for an image path or name.
pub fn windows_prompt_owner(image: &str) -> Option<&'static str> {
    let basename = image.rsplit(['\\', '/']).next().unwrap_or(image);
    WINDOWS_PROMPT_OWNERS
        .iter()
        .copied()
        .find(|owner| owner.eq_ignore_ascii_case(basename))
}

/// An unreadable or non-default input desktop is treated as secure.
pub fn windows_input_desktop_is_secure(name: Option<&str>) -> bool {
    !name.is_some_and(|name| name.eq_ignore_ascii_case("Default"))
}

/// The macOS processes that draw security and consent prompts: bundle id and
/// executable name. Either one matches.
pub const MACOS_PROMPT_OWNERS: &[(&str, &str)] = &[
    // Privacy (TCC) consent alerts such as "would like to access data from
    // other apps". Its other alerts are filtered by `is_consent_alert`.
    (MACOS_NOTIFICATION_CENTER.0, MACOS_NOTIFICATION_CENTER.1),
    // Administrator password, keychain and authorization sheets.
    ("com.apple.SecurityAgent", "SecurityAgent"),
    // "… would like to control this computer using accessibility features".
    (
        "com.apple.accessibility.universalAccessAuthWarn",
        "universalAccessAuthWarn",
    ),
    // Touch ID and password prompts of LocalAuthentication.
    ("com.apple.LocalAuthentication.UIAgent", "coreautha"),
    (
        "com.apple.LocalAuthenticationRemoteService",
        "LocalAuthenticationRemoteService",
    ),
    // Gatekeeper and quarantine warnings ("… downloaded from the Internet").
    ("com.apple.coreservices.uiagent", "CoreServicesUIAgent"),
    // Location access requests.
    ("com.apple.CoreLocationAgent", "CoreLocationAgent"),
];

/// UserNotificationCenter: it draws privacy consent alerts and also daemon
/// alerts that grant nothing.
pub const MACOS_NOTIFICATION_CENTER: (&str, &str) =
    ("com.apple.UserNotificationCenter", "UserNotificationCenter");

/// How a process's windows are treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptOwner {
    /// Not a prompt owner.
    None,
    /// Every window it draws is a prompt.
    Always,
    /// A window is a prompt only if [`is_consent_alert`] says so.
    ConsentAlertsOnly,
    /// System Settings windows require a verified non-privacy pane.
    SystemSettings,
}

/// How a window owned by a process with this bundle id or executable name
/// is treated.
pub fn macos_prompt_owner(bundle_id: Option<&str>, process_name: Option<&str>) -> PromptOwner {
    let matches =
        |(bundle, name): (&str, &str)| bundle_id == Some(bundle) || process_name == Some(name);
    if bundle_id == Some("com.apple.systempreferences")
        || bundle_id == Some("com.apple.Settings")
        || process_name == Some("System Settings")
    {
        PromptOwner::SystemSettings
    } else if matches(MACOS_NOTIFICATION_CENTER) {
        PromptOwner::ConsentAlertsOnly
    } else if MACOS_PROMPT_OWNERS.iter().any(|owner| matches(*owner)) {
        PromptOwner::Always
    } else {
        PromptOwner::None
    }
}

/// The Linux executables that draw security prompts, by file name. Each one
/// exists only to ask for a password or an authorization, so every window it
/// draws is a prompt.
pub const LINUX_PROMPT_OWNERS: &[&str] = &[
    // polkit authentication agents ("Authentication is required to …").
    "polkit-gnome-authentication-agent-1",
    "polkit-kde-authentication-agent-1",
    "polkit-mate-authentication-agent-1",
    "hyprpolkitagent",
    "xfce-polkit",
    "lxqt-policykit-agent",
    "lxpolkit",
    "mate-polkit",
    "polkit-efl-authentication-agent-1",
    // GCR's system prompter: keyring unlock and other credential prompts.
    "gcr-prompter",
    // KDE wallet: "… is requesting to open the wallet".
    "kwalletd5",
    "kwalletd6",
    "ksecretd",
];

/// Linux desktop-shell compositors that draw authentication modals inside the
/// compositor process alongside ordinary desktop UI. Never treated as
/// [`PromptOwner::Always`]; only an active showing authentication modal counts
/// as a prompt.
pub const LINUX_SHELL_PROMPT_OWNERS: &[&str] = &[
    "gnome-shell",
    ".gnome-shell-wrapped",
    "cinnamon",
];

/// File names starting with this draw GnuPG passphrase prompts
/// (pinentry-gtk-2, pinentry-gnome3, pinentry-qt, …).
const LINUX_PINENTRY_PREFIX: &str = "pinentry-";

/// The kernel keeps at most this many bytes of a process name in
/// `/proc/<pid>/comm`.
const LINUX_COMM_LEN: usize = 15;

/// How a window of a Linux process is treated, from its executable's file
/// name (`/proc/<pid>/exe`), the file name of its `argv[0]` and its kernel
/// process name (`/proc/<pid>/comm`). Any one of them matches. File names
/// match exactly; `comm` matches the 15-byte truncation the kernel stores,
/// so a long agent name is still recognized when its executable cannot be
/// read. Matching is case sensitive, as file names are.
pub fn linux_prompt_owner(
    exe_name: Option<&str>,
    argv0_name: Option<&str>,
    comm: Option<&str>,
) -> PromptOwner {
    let pinentry = |name: &str| {
        name.len() > LINUX_PINENTRY_PREFIX.len() && name.starts_with(LINUX_PINENTRY_PREFIX)
    };
    let owns_file_name = |name: &str| LINUX_PROMPT_OWNERS.contains(&name) || pinentry(name);
    let owns_comm = |comm: &str| {
        !comm.is_empty()
            && (LINUX_PROMPT_OWNERS
                .iter()
                .any(|owner| truncate_comm(owner) == comm)
                || pinentry(comm))
    };
    if exe_name.is_some_and(owns_file_name)
        || argv0_name.is_some_and(owns_file_name)
        || comm.is_some_and(owns_comm)
    {
        return PromptOwner::Always;
    }
    let owns_shell_file_name = |name: &str| LINUX_SHELL_PROMPT_OWNERS.contains(&name);
    let owns_shell_comm = |comm: &str| {
        !comm.is_empty()
            && LINUX_SHELL_PROMPT_OWNERS
                .iter()
                .any(|owner| truncate_comm(owner) == comm)
    };
    if exe_name.is_some_and(owns_shell_file_name)
        || argv0_name.is_some_and(owns_shell_file_name)
        || comm.is_some_and(owns_shell_comm)
    {
        PromptOwner::ConsentAlertsOnly
    } else {
        PromptOwner::None
    }
}

/// `name` as the kernel stores it in `/proc/<pid>/comm`.
fn truncate_comm(name: &str) -> &str {
    let mut end = name.len().min(LINUX_COMM_LEN);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

/// What a UserNotificationCenter alert shows, as far as the decision needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AlertContent {
    /// Whether the alert has a secure (password) text field.
    pub has_secure_field: bool,
    /// Each button's label (its title, else its description); empty for a
    /// button whose label could not be read.
    pub button_titles: Vec<String>,
}

/// Whether an alert asks for consent: it takes a password, or one of its
/// buttons carries a label the system uses for its consent prompts (in the
/// user's language, from the system's own strings). Only an alert read in
/// full, whose buttons all have labels and none of them a consent label, is
/// not a consent alert: unreadable content, no buttons, a button without a
/// label, or no known labels at all count as consent.
pub fn is_consent_alert(content: Option<&AlertContent>, consent_labels: &[String]) -> bool {
    let Some(content) = content else {
        return true;
    };
    let titles: Vec<&str> = content
        .button_titles
        .iter()
        .map(|title| title.trim())
        .collect();
    content.has_secure_field
        || titles.is_empty()
        || titles.iter().any(|title| title.is_empty())
        || consent_labels.is_empty()
        || titles
            .iter()
            .any(|title| consent_labels.iter().any(|label| same_label(label, title)))
}

/// Whether two button labels read the same, taking the typographic and the
/// ASCII apostrophe as one: the system's tables may hold either form of
/// "Don’t Allow" while the prompt draws the other.
fn same_label(label: &str, title: &str) -> bool {
    let fold = |c: char| if c == '\u{2019}' { '\'' } else { c };
    label.chars().map(fold).eq(title.chars().map(fold))
}

/// The refusal for input aimed at a prompt of `owner` (its process name), in
/// the authorization refusal shape.
pub fn refusal(owner: &str) -> ToolResult {
    let message = format!(
        "That window is a system security or consent prompt ({owner}), so nothing was sent. \
         Answering it grants or refuses access on the user's behalf: leave it to the user."
    );
    ToolResult::error(&message).with_structured(json!({
        "status": "refused",
        "effect_started": false,
        "refusal": {
            "code": SECURITY_PROMPT_PROTECTED,
            "message": message,
            "owner": owner,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_owners_and_desktop_fail_closed() {
        assert_eq!(
            windows_prompt_owner(r"C:\Windows\CONSENT.EXE"),
            Some("consent.exe")
        );
        assert_eq!(
            windows_prompt_owner("credentialuibroker.exe"),
            Some("CredentialUIBroker.exe")
        );
        assert_eq!(windows_prompt_owner("LockApp.exe"), Some("LockApp.exe"));
        assert_eq!(windows_prompt_owner("notconsent.exe"), None);
        assert!(windows_input_desktop_is_secure(None));
        assert!(windows_input_desktop_is_secure(Some("Winlogon")));
        assert!(!windows_input_desktop_is_secure(Some("dEFAULT")));
    }

    #[test]
    fn system_settings_is_a_conditionally_protected_owner() {
        for (bundle, name) in [
            (Some("com.apple.systempreferences"), None),
            (Some("com.apple.Settings"), None),
            (None, Some("System Settings")),
        ] {
            assert_ne!(macos_prompt_owner(bundle, name), PromptOwner::None);
        }
    }

    #[test]
    fn prompt_owners_match_by_bundle_id_or_process_name() {
        assert_eq!(
            macos_prompt_owner(None, Some("SecurityAgent")),
            PromptOwner::Always
        );
        assert_eq!(
            macos_prompt_owner(Some(""), Some("coreautha")),
            PromptOwner::Always
        );
        assert_eq!(
            macos_prompt_owner(Some("com.apple.LocalAuthenticationRemoteService"), None),
            PromptOwner::Always
        );
        assert_eq!(
            macos_prompt_owner(Some("com.apple.coreservices.uiagent"), None),
            PromptOwner::Always
        );
        assert_eq!(
            macos_prompt_owner(Some("com.apple.UserNotificationCenter"), None),
            PromptOwner::ConsentAlertsOnly
        );
        for (bundle, name) in [
            (Some("com.apple.finder"), Some("Finder")),
            (
                Some("com.apple.usernotificationcenter"),
                Some("securityagent"),
            ),
            (None, None),
        ] {
            assert_eq!(
                macos_prompt_owner(bundle, name),
                PromptOwner::None,
                "{bundle:?} {name:?}"
            );
        }
    }

    #[test]
    fn only_consent_alerts_of_the_notification_center_are_prompts() {
        let labels = vec!["Allow".to_owned(), "Don’t Allow".to_owned()];
        let alert = |buttons: &[&str], secure: bool| AlertContent {
            has_secure_field: secure,
            button_titles: buttons.iter().map(|title| (*title).to_owned()).collect(),
        };
        // "Allow “Lume” to find devices on local networks?"
        assert!(is_consent_alert(
            Some(&alert(&["Don’t Allow", "Allow"], false)),
            &labels
        ));
        // "CuaSpacesMac quit unexpectedly.": its icon button reads as "Help".
        assert!(!is_consent_alert(
            Some(&alert(&["Help", "Ignore", "Report…"], false)),
            &labels
        ));
        assert!(
            is_consent_alert(Some(&alert(&["", "Ignore"], false)), &labels),
            "a button without a label could be the consent button"
        );
        assert!(is_consent_alert(Some(&alert(&["OK"], true)), &labels));
        assert!(
            is_consent_alert(None, &labels),
            "unreadable content fails closed"
        );
        assert!(
            is_consent_alert(Some(&alert(&[], false)), &labels),
            "an alert with no buttons read fails closed"
        );
        assert!(
            is_consent_alert(Some(&alert(&["Ignore"], false)), &[]),
            "without the system's labels nothing can be ruled out"
        );
    }

    #[test]
    fn a_consent_label_matches_whichever_apostrophe_the_prompt_draws() {
        // macOS 27's tables hold only the typographic form; an alert drawn
        // with the ASCII form is still the same consent button, and so is
        // the reverse.
        let alert = |title: &str| AlertContent {
            has_secure_field: false,
            button_titles: vec![title.to_owned()],
        };
        let curly_only = vec!["Don\u{2019}t Allow".to_owned()];
        assert!(is_consent_alert(Some(&alert("Don't Allow")), &curly_only));
        let ascii_only = vec!["Don't Allow".to_owned()];
        assert!(is_consent_alert(
            Some(&alert("Don\u{2019}t Allow")),
            &ascii_only
        ));
        assert!(
            !is_consent_alert(Some(&alert("Dont Allow")), &curly_only),
            "only the apostrophe is folded"
        );
    }

    #[test]
    fn only_unrestricted_mode_lets_input_reach_a_prompt() {
        assert_eq!(
            PromptInput::for_mode(PermissionMode::Standard),
            PromptInput::Refuse
        );
        assert_eq!(
            PromptInput::for_mode(PermissionMode::Bounded),
            PromptInput::Refuse
        );
        assert_eq!(
            PromptInput::for_mode(PermissionMode::Unrestricted),
            PromptInput::Allow
        );
    }

    #[test]
    fn the_decision_round_trips_through_the_reserved_argument() {
        let mut args = json!({"x": 1});
        PromptInput::Refuse.stamp(&mut args);
        assert_eq!(PromptInput::from_args(&args), PromptInput::Refuse);
        PromptInput::Allow.stamp(&mut args);
        assert_eq!(PromptInput::from_args(&args), PromptInput::Allow);
        assert_eq!(PromptInput::from_args(&json!({})), PromptInput::Refuse);
        assert!(
            ALLOW_ARG.starts_with('_'),
            "callers must not be able to set it"
        );
    }

    #[test]
    fn the_refusal_uses_the_authorization_shape() {
        let result = refusal("SecurityAgent");
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["status"], "refused");
        assert_eq!(structured["effect_started"], false);
        assert_eq!(structured["refusal"]["code"], SECURITY_PROMPT_PROTECTED);
        assert_eq!(structured["refusal"]["owner"], "SecurityAgent");
    }

    #[test]
    fn linux_prompt_owners_match_by_file_name_argv0_or_truncated_comm() {
        assert_eq!(
            linux_prompt_owner(Some("polkit-gnome-authentication-agent-1"), None, None),
            PromptOwner::Always
        );
        assert_eq!(
            linux_prompt_owner(None, Some("hyprpolkitagent"), None),
            PromptOwner::Always
        );
        // The kernel keeps 15 bytes of the name: "polkit-kde-auth".
        assert_eq!(
            linux_prompt_owner(None, None, Some("polkit-kde-auth")),
            PromptOwner::Always
        );
        assert_eq!(
            linux_prompt_owner(None, None, Some("gcr-prompter")),
            PromptOwner::Always
        );
        assert_eq!(
            linux_prompt_owner(Some("pinentry-gnome3"), None, None),
            PromptOwner::Always
        );
        assert_eq!(
            linux_prompt_owner(None, None, Some("pinentry-qt")),
            PromptOwner::Always
        );
    }

    #[test]
    fn linux_shell_compositors_are_consent_alerts_only_never_always() {
        for (exe, argv0, comm) in [
            (Some("gnome-shell"), None, None),
            (None, Some("gnome-shell"), None),
            (None, None, Some("gnome-shell")),
            (Some(".gnome-shell-wrapped"), None, None),
            (None, Some(".gnome-shell-wrapped"), None),
            // 15-byte /proc/<pid>/comm truncation of ".gnome-shell-wrapped".
            (None, None, Some(".gnome-shell-wr")),
            (Some("cinnamon"), None, None),
            (None, Some("cinnamon"), None),
            (None, None, Some("cinnamon")),
        ] {
            assert_eq!(
                linux_prompt_owner(exe, argv0, comm),
                PromptOwner::ConsentAlertsOnly,
                "{exe:?} {argv0:?} {comm:?}"
            );
        }
        for (exe, argv0, comm) in [
            (Some("gnome-shell-calendar-server"), None, None),
            (Some("cinnamon-settings"), None, None),
            (None, None, Some(".gnome-shell-w")),
        ] {
            assert_eq!(
                linux_prompt_owner(exe, argv0, comm),
                PromptOwner::None,
                "{exe:?} {argv0:?} {comm:?}"
            );
        }
    }

    #[test]
    fn other_linux_processes_are_not_prompt_owners() {
        for (exe, argv0, comm) in [
            // The polkit daemon draws nothing; its agents do.
            (Some("polkitd"), Some("polkitd"), Some("polkitd")),
            (Some("bash"), Some("bash"), Some("bash")),
            (Some("pinentry"), None, Some("pinentry")),
            (Some("pinentry-"), None, None),
            (Some("Hyprpolkitagent"), None, None),
            (Some("polkit-kde-auth"), None, None),
            (None, None, Some("polkit-kde-aut")),
            (None, None, Some("")),
            (None, None, None),
        ] {
            assert_eq!(
                linux_prompt_owner(exe, argv0, comm),
                PromptOwner::None,
                "{exe:?} {argv0:?} {comm:?}"
            );
        }
    }
}
