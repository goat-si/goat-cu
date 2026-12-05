// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Per-call input delivery mode and the shared `background_unavailable`
//! refusal envelope.
//!
//! Every platform accepts the same two `delivery_mode` rungs, parsed the same
//! way, and refuses an impossible background delivery with the same
//! foreground-escalation contract. Platform adapters keep only the
//! platform-specific reason text and fields.

use serde_json::{json, Value};

use crate::protocol::ToolResult;

/// Input delivery modality: the agent-selected rung of the
/// best-effort-background ladder, passed per call (never a stored or
/// configured setting).
///
/// - `BackgroundPreferred` (default, `delivery_mode` omitted): inject without
///   activating or raising the target. When the platform cannot do that, the
///   tool refuses with [`background_unavailable_result`] instead of fronting,
///   unless the operator allowed a brief foreground step or `run_steps` was
///   given `foreground_fallback`.
/// - `BackgroundStrict` (explicit `"background"`): the same injection, and the
///   call opts out of every escalation: no brief foreground step and no
///   `run_steps` foreground fallback.
/// - `Foreground`: activate the target for the action. This is the agent's
///   explicit last resort.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub enum DeliveryMode {
    #[default]
    BackgroundPreferred,
    BackgroundStrict,
    Foreground,
}

impl DeliveryMode {
    /// Parse the per-call `delivery_mode` argument. Only an explicit
    /// case-insensitive `"foreground"` fronts. An explicit `"background"` is
    /// strict; anything else, omitted, garbage or a removed legacy value
    /// (`"auto"`), is preferred background, so it never silently fronts.
    pub fn parse(arg: Option<&str>) -> Self {
        match arg {
            Some(s) if s.eq_ignore_ascii_case("foreground") => Self::Foreground,
            Some(s) if s.eq_ignore_ascii_case("background") => Self::BackgroundStrict,
            _ => Self::BackgroundPreferred,
        }
    }

    /// Parse from a tool's JSON args, reading the `delivery_mode` field.
    pub fn from_args(args: &Value) -> Self {
        Self::parse(args.get("delivery_mode").and_then(Value::as_str))
    }

    pub fn is_foreground(self) -> bool {
        matches!(self, Self::Foreground)
    }

    pub fn is_background(self) -> bool {
        !self.is_foreground()
    }

    /// Whether a background refusal may escalate to the foreground on the
    /// call's behalf: the operator's brief foreground step, or `run_steps`
    /// `foreground_fallback`. Only a call that left `delivery_mode` out may.
    pub fn allows_escalation(self) -> bool {
        matches!(self, Self::BackgroundPreferred)
    }
}

/// Environment variable an operator sets when starting the daemon to allow a
/// brief foreground step (trycua/cua#5478). Off by default.
pub const BRIEF_FOREGROUND_ENV: &str = "CUA_DRIVER_ALLOW_BRIEF_FOREGROUND";

/// Whether the operator allowed a brief foreground step for actions that
/// cannot finish in the background.
///
/// When it is on, a tool whose background attempt hits a known platform limit
/// (today: a macOS drag-and-drop session in a native window) repeats only that
/// step in the foreground, then hands the frontmost app and the pointer back,
/// and says so in its result. It is read from the daemon's environment, which
/// the agent can't change, and a call that passes `delivery_mode:"background"`
/// explicitly is never escalated ([`DeliveryMode::allows_escalation`]).
pub fn brief_foreground_allowed() -> bool {
    brief_foreground_flag(std::env::var(BRIEF_FOREGROUND_ENV).ok().as_deref())
}

/// Parse [`BRIEF_FOREGROUND_ENV`]: only `1`, `true`, `yes` or `on`
/// (case-insensitive) turn it on.
pub fn brief_foreground_flag(value: Option<&str>) -> bool {
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

/// The `suggestion` every background refusal carries.
pub const FOREGROUND_RETRY_SUGGESTION: &str =
    "Retry this action with delivery_mode:\"foreground\".";

/// Build a structured background-delivery refusal.
///
/// The result is an error with `message` as its text. Its structured content
/// holds `code`, the shared [`FOREGROUND_RETRY_SUGGESTION`], and an
/// `escalation` that recommends `foreground` for `escalation_reason`, plus
/// every field of the `fields` object. `fields` cannot override those
/// contract keys. `effect` is `refused` unless `fields` names the effect of
/// input that was already sent.
pub fn background_unavailable_result(
    message: impl Into<String>,
    code: &str,
    escalation_reason: impl Into<String>,
    fields: Value,
) -> ToolResult {
    background_unavailable_result_with_suggestion(
        message,
        code,
        escalation_reason,
        fields,
        FOREGROUND_RETRY_SUGGESTION,
    )
}

/// Like [`background_unavailable_result`], but `suggestion` replaces the
/// foreground retry text. Use it when a working background route exists, so the
/// refusal leads the caller to that route instead of implying the task is
/// blocked. The foreground `escalation` is still included.
pub fn background_unavailable_result_with_suggestion(
    message: impl Into<String>,
    code: &str,
    escalation_reason: impl Into<String>,
    fields: Value,
    suggestion: &str,
) -> ToolResult {
    let mut structured = match fields {
        Value::Object(fields) => fields,
        _ => serde_json::Map::new(),
    };
    structured
        .entry("effect")
        .or_insert_with(|| json!("refused"));
    let effect = match structured.get("effect").and_then(Value::as_str) {
        Some("confirmed") => crate::action_record::ActionEffect::Confirmed,
        Some("partial") => crate::action_record::ActionEffect::Partial,
        Some("unverifiable") => crate::action_record::ActionEffect::Unverifiable,
        Some("suspected_noop") => crate::action_record::ActionEffect::SuspectedNoop,
        _ => crate::action_record::ActionEffect::Refused,
    };
    structured.insert("code".to_owned(), json!(code));
    structured.insert("suggestion".to_owned(), json!(suggestion));
    structured.insert(
        "escalation".to_owned(),
        json!({
            "recommended": "foreground",
            "reason": escalation_reason.into(),
        }),
    );
    let mut value = Value::Object(structured);
    crate::action_record::attach_recovery_action(&mut value, effect, Some(code));
    ToolResult::error(message).with_structured(value)
}

/// Default minimum physical-input idle window (in milliseconds) required
/// before an explicit `delivery_mode:"foreground"` action may front a window
/// or inject into the global HID/SendInput stream.
pub const DEFAULT_FOREGROUND_IDLE_THRESHOLD_MS: u64 = 1_000;

/// Optional daemon environment override for `DEFAULT_FOREGROUND_IDLE_THRESHOLD_MS`.
/// Setting this to `0` disables the foreground physical-idle preflight gate.
pub const FOREGROUND_IDLE_THRESHOLD_ENV: &str = "CUA_DRIVER_FOREGROUND_IDLE_MS";

/// Stable error code returned when `delivery_mode:"foreground"` is refused
/// because physical keyboard/mouse input occurred within the idle threshold.
pub const FOREGROUND_USER_ACTIVE_CODE: &str = "foreground_user_active";

/// Outcome of checking whether physical user input is idle before a foreground
/// delivery step.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PhysicalInputIdleGate {
    /// Physical input has been idle for at least `threshold_ms` (or the
    /// threshold is disabled / no contradicting sensor reading exists).
    Idle {
        idle_ms: Option<u64>,
        threshold_ms: u64,
    },
    /// The user interacted with physical input hardware within `threshold_ms`.
    UserActive { idle_ms: u64, threshold_ms: u64 },
}

/// Parse `FOREGROUND_IDLE_THRESHOLD_ENV` or fall back to
/// `DEFAULT_FOREGROUND_IDLE_THRESHOLD_MS`. Invalid strings keep the default.
pub fn resolve_foreground_idle_threshold_ms(env_val: Option<&str>) -> u64 {
    env_val
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(DEFAULT_FOREGROUND_IDLE_THRESHOLD_MS)
}

/// Read the active foreground idle threshold from the daemon environment.
pub fn foreground_idle_threshold_ms() -> u64 {
    resolve_foreground_idle_threshold_ms(
        std::env::var(FOREGROUND_IDLE_THRESHOLD_ENV).ok().as_deref(),
    )
}

/// Compute elapsed milliseconds between two 32-bit OS tick counters
/// (such as Windows `GetTickCount()` and `LASTINPUTINFO::dwTime`), handling
/// 49.7-day `u32` wraparound via wrapping subtraction.
pub fn elapsed_idle_ms_from_ticks(now_ticks: u32, last_input_ticks: u32) -> u64 {
    u64::from(now_ticks.wrapping_sub(last_input_ticks))
}

/// Longest injection section, from the clock read before the input sample to
/// the end of the injection, that the tracker vouches for. Input that lands
/// inside a section is not told apart from the driver's own, so a longer
/// section counts as possible physical input. Tick counters advance in steps
/// of about 16 ms, so a prompt section reads as 0 to about 32 ms.
pub const OWN_INPUT_SECTION_MAX_MS: u64 = 50;

/// Idle time since physical input, from the OS's last-input tick, with the
/// driver's own injected input set aside. Windows `GetLastInputInfo` also
/// counts `SendInput`, so the driver's last foreground action would otherwise
/// look like the person typing and refuse the next one.
///
/// The OS keeps only the latest input tick, so a later injection overwrites
/// the evidence of a person's input between two injections. The tracker
/// therefore samples the OS tick before every injection and on every idle
/// read, and keeps the latest tick that fell outside the driver's own spans.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OwnInputTracker {
    /// Tick span (start, end) of the driver's latest injection.
    own: Option<(u32, u32)>,
    /// Latest OS last-input tick seen outside the driver's own spans.
    last_physical: Option<u32>,
}

impl OwnInputTracker {
    pub const fn new() -> Self {
        Self {
            own: None,
            last_physical: None,
        }
    }

    /// Whether the OS's last-input tick falls inside the driver's latest
    /// injection span. The span starts after the input sample and ends after
    /// the injection returned, both read from the same tick counter the OS
    /// stamps input with, so the driver's own input always falls inside it.
    pub fn is_own_input(&self, last_input_ticks: u32) -> bool {
        let Some((start, end)) = self.own else {
            return false;
        };
        last_input_ticks.wrapping_sub(start) <= end.wrapping_sub(start)
    }

    /// Note the OS's last-input tick. Call it right before each injection, so
    /// a person's input since the previous injection is kept before the
    /// injection overwrites it.
    pub fn observe(&mut self, last_input_ticks: u32) {
        if !self.is_own_input(last_input_ticks) {
            self.last_physical = Some(last_input_ticks);
        }
    }

    /// Record the tick span of an injection that inserted events.
    pub fn record_injection(&mut self, start_ticks: u32, end_ticks: u32) {
        self.own = Some((start_ticks, end_ticks));
    }

    /// Run one injection: sample the person's last input, then start the
    /// injection span, inject, and record the span when `send` reports
    /// that it inserted events. Sampling first matters: the span then starts
    /// after every tick the sample could have seen, so a person's input kept
    /// here always predates the span it is compared with.
    ///
    /// Input that arrives after the sample and before the injection lands is
    /// overwritten by it and cannot be seen. Normally the whole section, from
    /// the clock read before the sample to the end of the injection, takes
    /// well under `OWN_INPUT_SECTION_MAX_MS`. When it took longer (the thread was held up, or
    /// the injection itself was slow), the tracker assumes the person may have
    /// typed just before the injection ended, so the gate fails closed for one
    /// idle interval.
    pub fn inject<T>(
        &mut self,
        mut now_ticks: impl FnMut() -> u32,
        last_input_ticks: impl FnOnce() -> Option<u32>,
        send: impl FnOnce() -> (T, bool),
    ) -> T {
        let before_sample = now_ticks();
        let last_input = last_input_ticks();
        let start = now_ticks();
        if let Some(last_input) = last_input {
            self.observe(last_input);
        }
        let (sent, inserted) = send();
        if inserted {
            let end = now_ticks();
            self.record_injection(start, end);
            if elapsed_idle_ms_from_ticks(end, before_sample) > OWN_INPUT_SECTION_MAX_MS {
                self.last_physical = Some(end);
            }
        }
        sent
    }

    /// Tick span (start, end) of the driver's latest injection.
    pub fn own_span(&self) -> Option<(u32, u32)> {
        self.own
    }

    /// Milliseconds since the person's latest input. When the OS's latest
    /// input is the driver's own, this falls back to the person's input seen
    /// before that injection, and returns `None` when there is none.
    pub fn idle_ms(&mut self, now_ticks: u32, last_input_ticks: u32) -> Option<u64> {
        if !self.is_own_input(last_input_ticks) {
            self.last_physical = Some(last_input_ticks);
            return Some(elapsed_idle_ms_from_ticks(now_ticks, last_input_ticks));
        }
        let physical = elapsed_idle_ms_from_ticks(now_ticks, self.last_physical?);
        // The person's input on record is never later than the end of the
        // driver's latest span. A shorter elapsed time means the tick counter
        // wrapped since then.
        let (_, end) = self.own?;
        if physical < elapsed_idle_ms_from_ticks(now_ticks, end) {
            return None;
        }
        Some(physical)
    }
}

/// Pure decision for whether a foreground action may proceed given an observed
/// physical-input idle duration in milliseconds.
pub fn evaluate_physical_input_idle(
    observed_idle_ms: Option<u64>,
    threshold_ms: u64,
) -> PhysicalInputIdleGate {
    if threshold_ms == 0 {
        return PhysicalInputIdleGate::Idle {
            idle_ms: observed_idle_ms,
            threshold_ms,
        };
    }
    match observed_idle_ms {
        Some(idle_ms) if idle_ms < threshold_ms => PhysicalInputIdleGate::UserActive {
            idle_ms,
            threshold_ms,
        },
        idle_ms => PhysicalInputIdleGate::Idle {
            idle_ms,
            threshold_ms,
        },
    }
}

/// Build the structured refusal returned when `delivery_mode:"foreground"`
/// is blocked by recent physical user input.
pub fn foreground_user_active_result(idle_ms: u64, threshold_ms: u64, fields: Value) -> ToolResult {
    let mut structured = match fields {
        Value::Object(fields) => fields,
        _ => serde_json::Map::new(),
    };
    let suggestion = "Wait until physical keyboard/mouse input is idle before retrying delivery_mode:\"foreground\", or use a background-compatible route.";
    structured.insert("code".to_owned(), json!(FOREGROUND_USER_ACTIVE_CODE));
    structured.insert("effect".to_owned(), json!("refused"));
    structured.insert("dispatched".to_owned(), json!(false));
    structured.insert("idle_ms".to_owned(), json!(idle_ms));
    structured.insert("required_idle_ms".to_owned(), json!(threshold_ms));
    structured.insert("suggestion".to_owned(), json!(suggestion));
    let mut value = Value::Object(structured);
    crate::action_record::attach_recovery_action(
        &mut value,
        crate::action_record::ActionEffect::Refused,
        Some(FOREGROUND_USER_ACTIVE_CODE),
    );
    ToolResult::error(format!(
        "Foreground delivery refused ({FOREGROUND_USER_ACTIVE_CODE}): physical user input was detected {idle_ms} ms ago (requires at least {threshold_ms} ms of idle time). {suggestion}"
    ))
    .with_structured(value)
}

/// The code of the refusal returned when the person is working in the app an
/// agent action targets.
pub const USER_INTERACTING_CODE: &str = "user_interacting";

/// How long after the person's last physical input an action on the app they
/// are working in is refused (`CUA_DRIVER_USER_TAKEOVER_IDLE_MS`, default
/// 750 ms; 0 turns the refusal off).
pub fn user_takeover_threshold_ms() -> u64 {
    std::env::var("CUA_DRIVER_USER_TAKEOVER_IDLE_MS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(750)
}

/// The refusal for an action sent while the person is using the target app:
/// nothing was sent, and the caller is told how long to wait.
pub fn user_interacting_result(idle_ms: u64, threshold_ms: u64, fields: Value) -> ToolResult {
    let mut structured = match fields {
        Value::Object(fields) => fields,
        _ => serde_json::Map::new(),
    };
    let retry_after_ms = threshold_ms.saturating_sub(idle_ms).max(1);
    structured.insert("code".to_owned(), json!(USER_INTERACTING_CODE));
    structured.insert("effect".to_owned(), json!("refused"));
    structured.insert("dispatched".to_owned(), json!(false));
    structured.insert("idle_ms".to_owned(), json!(idle_ms));
    structured.insert("retry_after_ms".to_owned(), json!(retry_after_ms));
    let mut value = Value::Object(structured);
    crate::action_record::attach_recovery_action(
        &mut value,
        crate::action_record::ActionEffect::Refused,
        Some(USER_INTERACTING_CODE),
    );
    ToolResult::error(format!(
        "The user is interacting with this app (physical input {idle_ms} ms ago); nothing was \
         sent. Retry in {retry_after_ms} ms, or observe the window before more actions if the \
         user may have changed it."
    ))
    .with_structured(value)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_user_interacting_refusal_says_nothing_was_sent_and_when_to_retry() {
        let result = super::user_interacting_result(
            200,
            750,
            serde_json::json!({"pid": 42, "window_id": 7}),
        );
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.expect("structured");
        assert_eq!(data["code"], "user_interacting");
        assert_eq!(data["effect"], "refused");
        assert_eq!(data["dispatched"], false);
        assert_eq!(data["retry_after_ms"], 550);
        assert_eq!(data["recovery_action"], "retry");
        assert_eq!(data["pid"], 42);
        // Never zero: a retry is always a moment later.
        let data = super::user_interacting_result(749, 750, serde_json::json!({}))
            .structured_content
            .unwrap();
        assert_eq!(data["retry_after_ms"], 1);
    }

    #[test]
    fn brief_foreground_is_off_unless_explicitly_enabled() {
        for off in [
            None,
            Some(""),
            Some("0"),
            Some("false"),
            Some("no"),
            Some("maybe"),
        ] {
            assert!(!super::brief_foreground_flag(off), "{off:?}");
        }
        for on in ["1", "true", "TRUE", " yes ", "on"] {
            assert!(super::brief_foreground_flag(Some(on)), "{on:?}");
        }
    }

    use super::*;

    #[test]
    fn explicit_background_opts_out_of_the_brief_foreground_step() {
        assert!(
            !DeliveryMode::from_args(&json!({"delivery_mode": "Background"})).allows_escalation()
        );
        assert!(DeliveryMode::from_args(&json!({})).allows_escalation());
        assert!(
            !DeliveryMode::from_args(&json!({"delivery_mode": "foreground"})).allows_escalation()
        );
    }

    #[test]
    fn delivery_mode_parse_fronts_only_on_explicit_foreground() {
        use DeliveryMode::{BackgroundPreferred, BackgroundStrict, Foreground};
        for (args, expected) in [
            (json!({"delivery_mode": "background"}), BackgroundStrict),
            (json!({"delivery_mode": "Background"}), BackgroundStrict),
            (json!({"delivery_mode": "foreground"}), Foreground),
            (json!({"delivery_mode": "Foreground"}), Foreground),
            (json!({"delivery_mode": "FOREGROUND"}), Foreground),
            (json!({}), BackgroundPreferred),
            (json!({"delivery_mode": "garbage"}), BackgroundPreferred),
            (json!({"delivery_mode": "auto"}), BackgroundPreferred),
            (json!({"delivery_mode": null}), BackgroundPreferred),
            (json!({"delivery_mode": 1}), BackgroundPreferred),
        ] {
            let mode = DeliveryMode::from_args(&args);
            assert_eq!(mode, expected, "{args}");
            assert_eq!(mode.is_foreground(), expected == Foreground, "{args}");
            assert_eq!(mode.is_background(), expected != Foreground, "{args}");
        }
    }

    #[test]
    fn only_an_omitted_delivery_mode_allows_escalation() {
        // Omitted: the brief foreground step and run_steps foreground_fallback
        // may escalate a background refusal.
        assert!(DeliveryMode::from_args(&json!({})).allows_escalation());
        assert_eq!(DeliveryMode::default(), DeliveryMode::BackgroundPreferred);
        // Explicit background opts out of both; explicit foreground has
        // nothing to escalate to.
        assert!(
            !DeliveryMode::from_args(&json!({"delivery_mode": "background"})).allows_escalation()
        );
        assert!(
            !DeliveryMode::from_args(&json!({"delivery_mode": "foreground"})).allows_escalation()
        );
    }

    #[test]
    fn a_custom_suggestion_replaces_only_the_foreground_retry_text() {
        let result = background_unavailable_result_with_suggestion(
            "refused",
            "background_unavailable",
            "why",
            json!({}),
            "use get_window_state",
        );
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["suggestion"], "use get_window_state");
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(structured["escalation"]["recommended"], "foreground");
    }

    #[test]
    fn background_unavailable_result_is_recorded_as_a_refusal() {
        let result = background_unavailable_result(
            "Background delivery is not available.",
            "background_unavailable",
            "background input is dropped by this surface",
            json!({"event_kind": "keystroke"}),
        );
        let record = crate::action_record::ActionExecutionRecord::from_legacy(
            "press_key",
            &json!({"pid": 1, "window_id": 2, "key": "f5", "delivery_mode": "background"}),
            result.structured_content.as_ref().unwrap(),
        )
        .expect("a background refusal normalizes");
        let public = record.public_result().expect("a refusal projects");
        assert_eq!(public.effect, cua_driver_contract::ActionEffect::Refused);
        assert_eq!(
            public.error.map(|error| error.code),
            Some("background_unavailable".to_owned())
        );
    }

    #[test]
    fn background_unavailable_result_carries_the_foreground_escalation() {
        let result = background_unavailable_result(
            "Background delivery is not available.",
            "background_occluded",
            "the target is occluded",
            json!({
                "event_kind": "mouse_click",
                "code": "forged",
                "suggestion": "forged",
            }),
        );
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content,
            Some(json!({
                "effect": "refused",
                "code": "background_occluded",
                "event_kind": "mouse_click",
                "suggestion": "Retry this action with delivery_mode:\"foreground\".",
                "escalation": {
                    "recommended": "foreground",
                    "reason": "the target is occluded",
                },
                "recovery_action": "use_different_tool",
            }))
        );
        match &result.content[0] {
            crate::protocol::Content::Text { text, .. } => {
                assert_eq!(text, "Background delivery is not available.")
            }
            _ => panic!("expected text content"),
        }
    }

    #[test]
    fn physical_input_idle_gate_refuses_when_user_was_recently_active() {
        assert_eq!(
            evaluate_physical_input_idle(Some(250), 1_000),
            PhysicalInputIdleGate::UserActive {
                idle_ms: 250,
                threshold_ms: 1_000,
            }
        );
        assert_eq!(
            evaluate_physical_input_idle(Some(1_000), 1_000),
            PhysicalInputIdleGate::Idle {
                idle_ms: Some(1_000),
                threshold_ms: 1_000,
            }
        );
        assert_eq!(
            evaluate_physical_input_idle(None, 1_000),
            PhysicalInputIdleGate::Idle {
                idle_ms: None,
                threshold_ms: 1_000,
            }
        );
        assert_eq!(
            evaluate_physical_input_idle(Some(10), 0),
            PhysicalInputIdleGate::Idle {
                idle_ms: Some(10),
                threshold_ms: 0,
            }
        );
    }

    #[test]
    fn foreground_idle_threshold_env_parser_handles_defaults_and_zero() {
        assert_eq!(
            resolve_foreground_idle_threshold_ms(None),
            DEFAULT_FOREGROUND_IDLE_THRESHOLD_MS
        );
        assert_eq!(
            resolve_foreground_idle_threshold_ms(Some("invalid")),
            DEFAULT_FOREGROUND_IDLE_THRESHOLD_MS
        );
        assert_eq!(resolve_foreground_idle_threshold_ms(Some("0")), 0);
        assert_eq!(resolve_foreground_idle_threshold_ms(Some(" 2500 ")), 2_500);
    }

    #[test]
    fn tick_wraparound_computes_exact_elapsed_idle_ms() {
        assert_eq!(elapsed_idle_ms_from_ticks(5_000, 4_200), 800);
        assert_eq!(elapsed_idle_ms_from_ticks(100, u32::MAX - 49), 150);
    }

    #[test]
    fn the_drivers_own_injected_input_is_not_physical_input() {
        let mut gate = OwnInputTracker::new();
        // Nothing injected yet: the plain elapsed time.
        assert_eq!(gate.idle_ms(10_200, 10_016), Some(184));

        let mut gate = OwnInputTracker::new();
        // The person last typed at 5_000; the driver injected 10_000..10_016.
        gate.observe(5_000);
        gate.record_injection(10_000, 10_016);
        // Last input inside that span is the driver's: the idle time is the
        // person's, from 5_000.
        assert_eq!(gate.idle_ms(10_200, 10_016), Some(5_200));
        assert_eq!(gate.idle_ms(10_200, 10_008), Some(5_200));
        // Input after the driver's injection is the person's, however soon.
        assert_eq!(gate.idle_ms(10_200, 10_017), Some(183));
        assert_eq!(gate.idle_ms(10_200, 10_150), Some(50));

        // No physical input seen at all: no evidence.
        let mut gate = OwnInputTracker::new();
        gate.record_injection(10_000, 10_016);
        assert_eq!(gate.idle_ms(10_200, 10_016), None);

        // Tick wraparound between injection and now.
        let mut gate = OwnInputTracker::new();
        gate.record_injection(u32::MAX - 20, u32::MAX - 4);
        assert_eq!(gate.idle_ms(100, u32::MAX - 4), None);
        assert_eq!(gate.idle_ms(100, 90), Some(10));
    }

    #[test]
    fn a_persons_input_between_two_injections_is_not_lost() {
        let mut gate = OwnInputTracker::new();
        // First batch, with no earlier physical input on record.
        gate.observe(0);
        gate.record_injection(1_000, 1_016);
        // The person types at 1_200. The next batch at 1_300 overwrites the
        // OS's last-input tick with its own.
        gate.observe(1_200);
        gate.record_injection(1_300, 1_316);
        // At 1_400 the OS reports only the driver's 1_316, but the person
        // typed 200 ms ago.
        assert_eq!(gate.idle_ms(1_400, 1_316), Some(200));
        assert!(matches!(
            evaluate_physical_input_idle(gate.idle_ms(1_400, 1_316), 1_000),
            PhysicalInputIdleGate::UserActive { idle_ms: 200, .. }
        ));
    }

    /// An injection section with the clock at each step: before the
    /// sample, after the sample, and when the injection has landed.
    fn held_up_injection(gate: &mut OwnInputTracker, steps: [u32; 3], sample: Option<u32>) {
        use std::cell::Cell;
        let clock = Cell::new(steps[0]);
        gate.inject(
            || clock.get(),
            || {
                clock.set(steps[1]);
                sample
            },
            || {
                clock.set(steps[2]);
                ((), true)
            },
        );
    }

    #[test]
    fn an_injection_starts_its_span_after_sampling_the_persons_input() {
        let mut gate = OwnInputTracker::new();
        // Held up around the sample, which saw the person's input at 1_200.
        held_up_injection(&mut gate, [1_000, 1_210, 1_250], Some(1_200));
        // The OS now reports only the driver's own input at 1_250. The
        // section took 250 ms, so unseen input may have landed until 1_250.
        assert_eq!(gate.idle_ms(1_300, 1_250), Some(50));
        assert!(matches!(
            evaluate_physical_input_idle(gate.idle_ms(1_300, 1_250), 1_000),
            PhysicalInputIdleGate::UserActive { idle_ms: 50, .. }
        ));
    }

    #[test]
    fn input_hidden_by_a_held_up_injection_still_counts() {
        // Held up after the sample: the person types at 1_200, unseen, and
        // the injection at 1_350 overwrites it.
        let mut gate = OwnInputTracker::new();
        held_up_injection(&mut gate, [1_000, 1_300, 1_350], Some(0));
        assert_eq!(gate.idle_ms(1_400, 1_350), Some(50));
        // Held up after the span start, before the injection lands.
        let mut gate = OwnInputTracker::new();
        held_up_injection(&mut gate, [1_000, 1_000, 1_350], Some(0));
        assert_eq!(gate.idle_ms(1_400, 1_350), Some(50));
        assert!(matches!(
            evaluate_physical_input_idle(gate.idle_ms(1_400, 1_350), 1_000),
            PhysicalInputIdleGate::UserActive { idle_ms: 50, .. }
        ));
    }

    #[test]
    fn input_just_after_an_injection_counts() {
        let mut gate = OwnInputTracker::new();
        held_up_injection(&mut gate, [10_000, 10_000, 10_016], Some(5_000));
        // The person types 44 ms after the injection ended.
        assert_eq!(gate.idle_ms(10_200, 10_060), Some(140));
        assert!(matches!(
            evaluate_physical_input_idle(gate.idle_ms(10_200, 10_060), 1_000),
            PhysicalInputIdleGate::UserActive { idle_ms: 140, .. }
        ));
    }

    #[test]
    fn input_in_the_injections_last_tick_is_the_documented_ambiguity() {
        // Ticks advance in steps of 10 to 16 ms. A person's input right after
        // the injection can carry the same tick as the span's end, and is
        // then set aside with the driver's own input: the documented limit.
        let mut gate = OwnInputTracker::new();
        held_up_injection(&mut gate, [10_000, 10_000, 10_016], Some(5_000));
        assert_eq!(gate.idle_ms(10_200, 10_016), Some(5_200));
        // One tick later it counts.
        assert_eq!(gate.idle_ms(10_200, 10_031), Some(169));
    }

    #[test]
    fn a_prompt_injection_does_not_lock_the_driver_out() {
        use std::cell::Cell;
        let clock = Cell::new(1_000_u32);
        let mut gate = OwnInputTracker::new();
        gate.inject(
            || clock.get(),
            || Some(0),
            || {
                clock.set(1_016);
                ((), true)
            },
        );
        // Only the driver's own injection since the person's input at 0.
        assert_eq!(gate.idle_ms(1_200, 1_016), Some(1_200));
        assert!(matches!(
            evaluate_physical_input_idle(gate.idle_ms(1_200, 1_016), 1_000),
            PhysicalInputIdleGate::Idle { .. }
        ));
    }

    #[test]
    fn an_injection_that_inserts_nothing_records_no_span() {
        let mut gate = OwnInputTracker::new();
        gate.inject(|| 1_000, || Some(500), || ((), false));
        // Nothing was injected, so the OS's latest input is the person's.
        assert_eq!(gate.idle_ms(1_100, 1_000), Some(100));
    }

    #[test]
    fn foreground_user_active_result_carries_refusal_contract() {
        let res = foreground_user_active_result(180, 1_000, json!({"pid": 42, "window_id": 7}));
        assert_eq!(res.is_error, Some(true));
        let structured = res.structured_content.unwrap();
        assert_eq!(structured["code"], FOREGROUND_USER_ACTIVE_CODE);
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
        assert_eq!(structured["idle_ms"], 180);
        assert_eq!(structured["required_idle_ms"], 1_000);
        assert_eq!(structured["recovery_action"], "retry");
        assert_eq!(structured["pid"], 42);
        assert_eq!(structured["window_id"], 7);
    }

    #[test]
    fn partial_and_unverifiable_delivery_failures_never_map_to_retry() {
        for effect in ["partial", "unverifiable"] {
            let res = background_unavailable_result(
                "Delivery could not be verified.",
                "desktop_busy",
                "effect already started",
                json!({"effect": effect}),
            );
            let structured = res.structured_content.unwrap();
            assert_eq!(structured["effect"], effect);
            assert_eq!(structured["recovery_action"], "use_different_tool");
        }
    }
}
