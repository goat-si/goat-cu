// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Structured refusals for Windows input that is stopped before any event is
//! sent.
//!
//! Windows drops some input without telling the sender: a message posted to
//! a higher-integrity window returns success and never arrives, and a
//! synthesized click lands on whatever window covers the point. The checks
//! that catch these cases, and the ones that keep input away from security
//! prompts and restricted file-dialog destinations, return an
//! [`InputRefused`]. It travels through `anyhow` from the input layer, and
//! [`refusal_from_error`] turns it back into the tool result, so an agent
//! always sees a typed refusal with `effect_started: false` instead of an
//! untyped error string or a silent no-op.

use cua_driver_core::protocol::ToolResult;
use serde_json::{json, Map, Value};

/// The target window's process runs at a higher integrity level, or is
/// elevated, and the Driver cannot reach it.
pub const TARGET_ELEVATED: &str = "target_elevated";
/// The integrity preflight could not read a token, so it refused.
pub const INPUT_PREFLIGHT_FAILED: &str = "input_preflight_failed";
/// Another window covers the point a synthesized pointer event would hit.
pub const WINDOW_OCCLUDED: &str = "window_occluded";
/// A synthesized pointer event would land outside every monitor.
pub const POINT_OUTSIDE_DESKTOP: &str = "point_outside_desktop";
/// The target window asks Windows to keep it out of screen captures.
pub const CAPTURE_EXCLUDED: &str = "capture_excluded";
/// A file dialog's destination is one the Driver does not save to or open
/// from. The same code as on the other platforms.
pub const SAVE_PANEL_RESTRICTED: &str = "save_panel_restricted";

/// Input refused before anything was sent.
#[derive(Debug, Clone, PartialEq)]
pub struct InputRefused {
    /// Stable refusal code (one of the constants above, or a shared code
    /// such as `security_prompt_protected`).
    pub code: &'static str,
    /// Machine-readable cause within the code, such as `integrity_higher`.
    pub reason: &'static str,
    /// Sentence for the agent.
    pub message: String,
    /// Extra fields merged into the `refusal` object.
    pub detail: Map<String, Value>,
}

impl InputRefused {
    pub fn new(code: &'static str, reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            reason,
            message: message.into(),
            detail: Map::new(),
        }
    }

    /// Add one field to the `refusal` object.
    pub fn with(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.detail.insert(key.to_owned(), value.into());
        self
    }

    /// Record that window activation sent an assist key press before this
    /// refusal: `what` (the click, the input) was not sent, but that key
    /// press was, so the result no longer says nothing was sent.
    pub fn after_activation_assist(mut self, what: &str) -> Self {
        if self.lists(ACTIVATION_ASSIST) {
            return self;
        }
        let note = "activating the window first sent an assist key press";
        self.message = replace_nothing_sent_claims(&self.message, |article| {
            format!("{article} {what} was not sent, but {note}")
        })
        .unwrap_or_else(|| format!("{} Note: {note}.", self.message));
        let mut effects = match self.detail.remove("prepared_side_effects") {
            Some(Value::Array(effects)) => effects,
            _ => Vec::new(),
        };
        if !effects
            .iter()
            .any(|effect| effect == "activation_input_assist")
        {
            effects.push(json!("activation_input_assist"));
        }
        self.with("prepared_side_effects", Value::Array(effects))
    }

    /// The tool result: an error whose structured content says nothing was
    /// sent, in the shape shared with the other refusals.
    pub fn tool_result(&self) -> ToolResult {
        let mut refusal = self.detail.clone();
        refusal.insert("code".into(), json!(self.code));
        refusal.insert("reason".into(), json!(self.reason));
        refusal.insert("message".into(), json!(self.message));
        // Activation can emit assist input, and a focus step can click,
        // before a late check refuses: the action never started, but
        // something was sent.
        let input_sent = self
            .detail
            .get("prepared_side_effects")
            .and_then(Value::as_array)
            .is_some_and(|effects| {
                effects
                    .iter()
                    .any(|effect| INPUT_SIDE_EFFECTS.iter().any(|input| effect == *input))
            });
        ToolResult::error(self.message.clone()).with_structured(json!({
            "status": "refused",
            "code": self.code,
            "effect": "refused",
            "effect_started": false,
            "nothing_sent": !input_sent,
            "refusal": Value::Object(refusal),
        }))
    }
}

impl InputRefused {
    /// Record that \`effect\` (a focus click, say) was already sent before this
    /// refusal: the message no longer says nothing was sent, and the effect
    /// joins \`prepared_side_effects\`. An effect already listed changes nothing.
    pub fn after_prior_input(mut self, effect: &'static str) -> Self {
        if effect == ACTIVATION_ASSIST {
            return self.after_activation_assist("input");
        }
        if self.lists(effect) {
            return self;
        }
        self.message = sent_before_refusal(&self.message, effect_label(effect));
        let mut effects = match self.detail.remove("prepared_side_effects") {
            Some(Value::Array(effects)) => effects,
            _ => Vec::new(),
        };
        effects.push(json!(effect));
        self.with("prepared_side_effects", Value::Array(effects))
    }

    fn lists(&self, effect: &str) -> bool {
        self.detail
            .get("prepared_side_effects")
            .and_then(Value::as_array)
            .is_some_and(|effects| effects.iter().any(|listed| listed == effect))
    }
}

/// A click a keyboard tool sent to focus its target before the input.
pub const FOCUS_CLICK: &str = "focus_click";
/// The key press window activation sends when the system refuses a plain
/// foreground change.
pub const ACTIVATION_ASSIST: &str = "activation_input_assist";

/// Prepared side effects that are input: a refusal listing one did send
/// something.
const INPUT_SIDE_EFFECTS: &[&str] = &[ACTIVATION_ASSIST, FOCUS_CLICK];

/// How a prepared input is named in a corrected message.
pub fn effect_label(effect: &str) -> &'static str {
    match effect {
        FOCUS_CLICK => "focus click",
        ACTIVATION_ASSIST => "assist key press of window activation",
        _ => "earlier input",
    }
}

thread_local! {
    static PREPARED: std::cell::RefCell<Vec<&'static str>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Record that this thread sent \`effect\` while preparing input (an
/// activation assist, a focus click). A foreground keyboard transaction runs
/// on one thread and reports everything recorded during it on its result.
pub fn note_prepared_input(effect: &'static str) {
    PREPARED.with(|prepared| {
        let mut prepared = prepared.borrow_mut();
        if !prepared.contains(&effect) {
            prepared.push(effect);
        }
    });
}

/// The prepared inputs this thread recorded since the last call, clearing
/// the record.
pub fn take_prepared_inputs() -> Vec<&'static str> {
    PREPARED.with(|prepared| std::mem::take(&mut *prepared.borrow_mut()))
}

/// Marker on a failure after input was already sent: the inputs, and the
/// failure's text corrected to say so. It stays retrievable by type through
/// the error's other wrappers, so every final tool result (a cancellation
/// included) can report the inputs.
#[derive(Debug, Clone)]
pub struct PriorInputs {
    pub effects: Vec<&'static str>,
    pub message: String,
}

impl std::fmt::Display for PriorInputs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PriorInputs {}

/// The inputs an error's PriorInputs marker lists.
pub fn prior_inputs(error: &anyhow::Error) -> Vec<&'static str> {
    error
        .downcast_ref::<PriorInputs>()
        .map(|prior| prior.effects.clone())
        .unwrap_or_default()
}

/// Mark \`error\` with inputs already sent before it, adding to any it already
/// lists. A typed refusal records them itself (message and
/// prepared_side_effects); any other error keeps its type and gains the
/// corrected text. Inputs already reported are not reported twice.
pub fn mark_prior_inputs(error: anyhow::Error, effects: &[&'static str]) -> anyhow::Error {
    let existing = prior_inputs(&error);
    let added: Vec<&'static str> = effects
        .iter()
        .copied()
        .filter(|effect| !existing.contains(effect))
        .collect();
    if added.is_empty() {
        return error;
    }
    let mut all = existing;
    all.extend(added.iter().copied());
    if error.downcast_ref::<InputRefused>().is_some() {
        let mut refusal = error
            .downcast::<InputRefused>()
            .expect("checked above: the error carries a refusal");
        for effect in &all {
            refusal = refusal.after_prior_input(effect);
        }
        let message = refusal.message.clone();
        return anyhow::Error::new(refusal).context(PriorInputs {
            effects: all,
            message,
        });
    }
    let mut message = error.to_string();
    for effect in &added {
        message = sent_before_refusal(&message, effect_label(effect));
    }
    error.context(PriorInputs {
        effects: all,
        message,
    })
}

/// A tool result corrected for every input an error's marker lists.
pub fn with_prior_inputs(result: ToolResult, effects: &[&'static str]) -> ToolResult {
    effects
        .iter()
        .fold(result, |result, effect| after_sent_input(result, effect))
}

impl std::fmt::Display for InputRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for InputRefused {}

/// The refusal carried anywhere in `error`'s chain, as a tool result.
pub fn refusal_from_error(error: &anyhow::Error) -> Option<ToolResult> {
    #[cfg(target_os = "windows")]
    if let Some(aborted) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<crate::input::escape_abort::StrokeAborted>())
    {
        let effect = if aborted.inserted == 0 {
            "refused"
        } else {
            "partial"
        };
        let mut released = aborted.released.clone();
        released.extend(
            crate::input::held_journal::release_own()
                .into_iter()
                .map(|input| format!("{input:?}")),
        );
        // Input sent before the run (a focus click, an activation assist) is
        // reported too.
        let prepared = prior_inputs(error);
        let mut text = aborted.to_string();
        for effect in &prepared {
            text.push_str(&format!(
                ". The {} was already sent before it",
                effect_label(effect)
            ));
        }
        if !prepared.is_empty() {
            text.push('.');
        }
        return Some(ToolResult::error(text).with_structured(json!({
            "status": "refused",
            "code": "aborted_by_user",
            "effect": effect,
            "effect_started": aborted.inserted != 0,
            "nothing_sent": aborted.inserted == 0 && prepared.is_empty(),
            "inserted": aborted.inserted,
            "released_inputs": released,
            "prepared_side_effects": prepared,
            "refusal": {"code": "aborted_by_user", "released_inputs": released},
        })));
    }
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<InputRefused>())
        .map(InputRefused::tool_result)
}

/// The tool result for a failed input call: the typed refusal when the
/// error carries one, else the plain error text.
pub fn error_result(error: &anyhow::Error) -> ToolResult {
    let result = refusal_from_error(error).unwrap_or_else(|| ToolResult::error(error.to_string()));
    with_prior_inputs(result, &prior_inputs(error))
}

/// Correct a result produced after the tool already sent `effect` (a focus
/// click, say): a refusal that says nothing was sent no longer holds, so it
/// says what was. Other results pass through unchanged.
pub fn after_sent_input(mut result: ToolResult, effect: &str) -> ToolResult {
    // Any refusal or failure: an explicit "nothing sent", a refused effect or
    // status that implies it (background_unavailable carries only the
    // effect), or a plain error whose text may claim no input was sent.
    let refused = result.is_error == Some(true)
        || result
            .structured_content
            .as_ref()
            .is_some_and(|structured| {
                structured.get("nothing_sent") == Some(&Value::Bool(true))
                    || structured.get("effect").and_then(Value::as_str) == Some("refused")
                    || structured.get("status").and_then(Value::as_str) == Some("refused")
            });
    if !refused {
        return result;
    }
    let listed = |value: Option<&Value>| {
        value
            .and_then(|value| value.get("prepared_side_effects"))
            .and_then(Value::as_array)
            .is_some_and(|effects| effects.iter().any(|listed| listed == effect))
    };
    let (has_refusal, refusal_listed, top_array, top_listed) =
        match result.structured_content.as_ref() {
            Some(structured) => (
                structured.get("refusal").is_some_and(Value::is_object),
                listed(structured.get("refusal")),
                structured
                    .get("prepared_side_effects")
                    .is_some_and(Value::is_array),
                listed(Some(structured)),
            ),
            None => (false, false, false, false),
        };
    // Each place that lists side effects is reconciled on its own; text is
    // corrected only when no place reported the input yet.
    let complete = if has_refusal {
        refusal_listed && (!top_array || top_listed)
    } else {
        top_listed
    };
    if complete {
        return result;
    }
    if !(refusal_listed || top_listed) {
        let label = effect_label(effect);
        let corrected = |text: &str| sent_before_refusal(text, label);
        for content in &mut result.content {
            if let cua_driver_core::protocol::Content::Text { text, .. } = content {
                *text = corrected(text);
            }
        }
        if let Some(structured) = result.structured_content.as_mut() {
            if let Some(Value::String(message)) = structured
                .get_mut("refusal")
                .and_then(|refusal| refusal.get_mut("message"))
            {
                *message = corrected(message);
            }
            if let Some(Value::String(message)) = structured.get_mut("message") {
                *message = corrected(message);
            }
        }
    }
    let structured = result.structured_content.get_or_insert_with(|| json!({}));
    if !structured.is_object() {
        return result;
    }
    structured["nothing_sent"] = Value::Bool(false);
    let push = |holder: &mut Value| match holder.get_mut("prepared_side_effects") {
        Some(Value::Array(effects)) => effects.push(json!(effect)),
        _ => holder["prepared_side_effects"] = json!([effect]),
    };
    if has_refusal {
        if !refusal_listed {
            push(&mut structured["refusal"]);
        }
        if top_array && !top_listed {
            push(structured);
        }
    } else if !top_listed {
        push(structured);
    }
    result
}

/// The ways input layers say nothing went out, each corrected below.
const NOTHING_SENT_CLAIMS: &[&str] = &[
    "no keyboard input was sent",
    "no mouse input was sent",
    "no input was sent",
    "no key was sent",
    "nothing was sent",
];

/// Replace every claim that nothing went out ([\`NOTHING_SENT_CLAIMS\`], in
/// any case and followed by any punctuation) with \`replacement\`, which gets
/// "The" or "the" to match the claim's capitalization. None when the text
/// makes no such claim.
fn replace_nothing_sent_claims(text: &str, replacement: impl Fn(&str) -> String) -> Option<String> {
    let mut corrected = String::with_capacity(text.len() + 64);
    let mut rest = text;
    let mut found = false;
    loop {
        // Lowercasing keeps byte offsets: the claims are ASCII.
        let lower = rest.to_ascii_lowercase();
        let earliest = NOTHING_SENT_CLAIMS
            .iter()
            .filter_map(|claim| lower.find(claim).map(|at| (at, claim.len())))
            .min();
        let Some((at, len)) = earliest else {
            break;
        };
        found = true;
        let article = if rest[at..].starts_with(|c: char| c.is_ascii_uppercase()) {
            "The"
        } else {
            "the"
        };
        corrected.push_str(&rest[..at]);
        corrected.push_str(&replacement(article));
        rest = &rest[at + len..];
    }
    corrected.push_str(rest);
    found.then_some(corrected)
}

/// Error text corrected for input (\`label\`, such as "focus click") that was
/// already sent before the failure.
pub fn note_prior_input_in_text(text: &str, label: &str) -> String {
    sent_before_refusal(text, label)
}

/// A refusal sentence corrected for input that was already sent: every claim
/// that nothing, no input or no key went out becomes "the {label} was
/// already sent, but the requested input was not". That stays true whatever
/// else went out, such as an assist key press that window activation sent,
/// which is never the requested input. Text without a claim gains a note.
fn sent_before_refusal(text: &str, label: &str) -> String {
    replace_nothing_sent_claims(text, |article| {
        format!("{article} {label} was already sent, but the requested input was not")
    })
    .unwrap_or_else(|| format!("{text} The {label} was already sent before this refusal."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_says_nothing_was_sent() {
        let refused = InputRefused::new(TARGET_ELEVATED, "integrity_higher", "blocked")
            .with("target_integrity", "High");
        let result = refused.tool_result();
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["status"], "refused");
        assert_eq!(structured["code"], TARGET_ELEVATED);
        assert_eq!(structured["effect_started"], false);
        assert_eq!(structured["nothing_sent"], true);
        assert_eq!(structured["refusal"]["code"], TARGET_ELEVATED);
        assert_eq!(structured["refusal"]["reason"], "integrity_higher");
        assert_eq!(structured["refusal"]["target_integrity"], "High");
    }

    #[test]
    fn the_refusal_survives_anyhow_context() {
        let error = anyhow::Error::new(InputRefused::new(WINDOW_OCCLUDED, "covered", "covered"))
            .context("click failed");
        let structured = refusal_from_error(&error)
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(structured["code"], WINDOW_OCCLUDED);
        assert!(refusal_from_error(&anyhow::anyhow!("plain")).is_none());
    }

    #[test]
    fn assist_input_before_a_refusal_is_reported() {
        let refused = InputRefused::new(WINDOW_OCCLUDED, "covered", "covered").with(
            "prepared_side_effects",
            json!(["activation_input_assist", "activation"]),
        );
        let structured = refused.tool_result().structured_content.unwrap();
        assert_eq!(structured["effect_started"], false);
        assert_eq!(structured["nothing_sent"], false);
        let activation_only = InputRefused::new(WINDOW_OCCLUDED, "covered", "covered")
            .with("prepared_side_effects", json!(["activation"]));
        let structured = activation_only.tool_result().structured_content.unwrap();
        assert_eq!(structured["nothing_sent"], true);
    }

    #[cfg(windows)]
    #[test]
    fn aborted_input_preserves_partial_effect_and_releases() {
        let error = anyhow::Error::new(crate::input::escape_abort::StrokeAborted {
            inserted: 2,
            released: vec!["Shift".into()],
        });
        let structured = refusal_from_error(&error)
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(structured["code"], "aborted_by_user");
        assert_eq!(structured["effect"], "partial");
        assert_eq!(structured["inserted"], 2);
        assert_eq!(structured["released_inputs"][0], "Shift");
    }

    #[cfg(windows)]
    #[test]
    fn a_cancellation_after_a_focus_click_reports_the_click() {
        let error = anyhow::Error::new(crate::input::escape_abort::StrokeAborted {
            inserted: 0,
            released: Vec::new(),
        })
        .context(PriorInputs {
            effects: vec![FOCUS_CLICK],
            message: "foreground input aborted by user".into(),
        });
        let result = refusal_from_error(&error).unwrap();
        match &result.content[0] {
            cua_driver_core::protocol::Content::Text { text, .. } => {
                assert!(text.contains("focus click was already sent"), "{text}")
            }
            other => panic!("unexpected content {other:?}"),
        }
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["code"], "aborted_by_user");
        assert_eq!(structured["nothing_sent"], false);
        assert_eq!(structured["prepared_side_effects"][0], "focus_click");
    }

    #[test]
    fn a_refusal_after_a_focus_click_says_the_click_was_sent() {
        let refused = InputRefused::new(
            SAVE_PANEL_RESTRICTED,
            "restricted",
            "This destination is restricted. Nothing was sent.",
        )
        .tool_result();
        let corrected = after_sent_input(refused, "focus_click");
        let expected =
            "This destination is restricted. The focus click was already sent, but the requested input was not.";
        match &corrected.content[0] {
            cua_driver_core::protocol::Content::Text { text, .. } => assert_eq!(text, expected),
            other => panic!("unexpected content {other:?}"),
        }
        let structured = corrected.structured_content.unwrap();
        assert_eq!(structured["refusal"]["message"], expected);
        // Text without the claim gains a note instead.
        assert_eq!(
            sent_before_refusal("Refused.", "focus click"),
            "Refused. The focus click was already sent before this refusal."
        );

        let refused = InputRefused::new(SAVE_PANEL_RESTRICTED, "restricted", "no").tool_result();
        let structured = after_sent_input(refused, "focus_click")
            .structured_content
            .unwrap();
        assert_eq!(structured["nothing_sent"], false);
        assert_eq!(structured["effect_started"], false);
        assert_eq!(
            structured["refusal"]["prepared_side_effects"][0],
            "focus_click"
        );

        let plain = ToolResult::error("x").with_structured(json!({"nothing_sent": true}));
        let structured = after_sent_input(plain, "focus_click")
            .structured_content
            .unwrap();
        assert_eq!(structured["prepared_side_effects"][0], "focus_click");

        let sent = ToolResult::text("ok").with_structured(json!({"effect": "unverifiable"}));
        let structured = after_sent_input(sent, "focus_click")
            .structured_content
            .unwrap();
        assert!(structured.get("nothing_sent").is_none());
    }

    #[test]
    fn a_refused_effect_without_nothing_sent_also_reports_the_click() {
        let refused = ToolResult::error("background delivery is unavailable; nothing was sent")
            .with_structured(json!({"code": "background_unavailable", "effect": "refused"}));
        let corrected = after_sent_input(refused, "focus_click");
        match &corrected.content[0] {
            cua_driver_core::protocol::Content::Text { text, .. } => assert_eq!(
                text,
                "background delivery is unavailable; the focus click was already sent, but the requested input was not"
            ),
            other => panic!("unexpected content {other:?}"),
        }
        let structured = corrected.structured_content.unwrap();
        assert_eq!(structured["nothing_sent"], false);
        assert_eq!(structured["prepared_side_effects"][0], "focus_click");
    }

    #[test]
    fn a_plain_foreground_error_after_a_focus_click_reports_it() {
        let error = ToolResult::error(
            "foreground_unavailable: Windows refused the foreground change; no input was sent. Retry.",
        );
        let corrected = after_sent_input(error, "focus_click");
        match &corrected.content[0] {
            cua_driver_core::protocol::Content::Text { text, .. } => assert_eq!(
                text,
                "foreground_unavailable: Windows refused the foreground change; the focus click was already sent, but the requested input was not. Retry."
            ),
            other => panic!("unexpected content {other:?}"),
        }
        let structured = corrected.structured_content.unwrap();
        assert_eq!(structured["nothing_sent"], false);
        assert_eq!(structured["prepared_side_effects"][0], "focus_click");
        // Every phrasing of the claim is corrected, including repeats.
        assert_eq!(
            sent_before_refusal("No key was sent; no keyboard input was sent.", "focus click"),
            "The focus click was already sent, but the requested input was not; the focus click was already sent, but the requested input was not."
        );
        // A successful result is left alone.
        let ok = ToolResult::text("sent");
        assert!(after_sent_input(ok, "focus_click")
            .structured_content
            .is_none());
    }

    #[test]
    fn a_late_refusal_after_assisted_activation_says_the_assist_was_sent() {
        let refused = InputRefused::new(
            SAVE_PANEL_RESTRICTED,
            "owned_file_dialog_unchecked",
            "A file dialog came to the front. Nothing was sent. Target the dialog.",
        )
        .after_activation_assist("input");
        assert_eq!(
            refused.message,
            "A file dialog came to the front. The input was not sent, but activating the window first sent an assist key press. Target the dialog."
        );
        let structured = refused.tool_result().structured_content.unwrap();
        assert_eq!(structured["nothing_sent"], false);
        assert_eq!(structured["effect_started"], false);
        assert_eq!(
            structured["refusal"]["prepared_side_effects"],
            json!(["activation_input_assist"])
        );
        // Applied twice, the effect is recorded once.
        let twice = InputRefused::new(WINDOW_OCCLUDED, "covered", "x")
            .after_activation_assist("click")
            .after_activation_assist("click");
        assert_eq!(
            twice.detail["prepared_side_effects"],
            json!(["activation_input_assist"])
        );
    }

    #[test]
    fn the_assist_correction_handles_the_security_prompt_wording() {
        use cua_driver_core::security_prompt::PromptInput;
        let refused = crate::security_prompt::decide(
            PromptInput::Refuse,
            Some("Default"),
            Some("consent.exe"),
            None,
        )
        .unwrap_err()
        .after_activation_assist("input");
        assert!(
            !refused
                .message
                .to_ascii_lowercase()
                .contains("nothing was sent"),
            "{}",
            refused.message
        );
        assert!(
            refused.message.contains("The input was not sent"),
            "{}",
            refused.message
        );
        let result = refused.tool_result();
        match &result.content[0] {
            cua_driver_core::protocol::Content::Text { text, .. } => {
                assert!(
                    !text.to_ascii_lowercase().contains("nothing was sent"),
                    "{text}"
                )
            }
            other => panic!("unexpected content {other:?}"),
        }
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["nothing_sent"], false);
        assert!(!structured["refusal"]["message"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("nothing was sent"));
        // A message without the claim gains a note.
        let plain = InputRefused::new(WINDOW_OCCLUDED, "covered", "Covered.")
            .after_activation_assist("click");
        assert_eq!(
            plain.message,
            "Covered. Note: activating the window first sent an assist key press."
        );
    }

    #[test]
    fn a_focus_click_then_an_assist_then_a_failure_claims_neither_alone() {
        // The pixel form sent its focus click; activation then sent an assist
        // key press and the foreground path failed with its own wording.
        let error = ToolResult::error(
            "foreground_unavailable: the foreground changed while waiting for activation; no key was sent and the foreign foreground was left unchanged",
        );
        let corrected = after_sent_input(error, "focus_click");
        let text = match &corrected.content[0] {
            cua_driver_core::protocol::Content::Text { text, .. } => text.clone(),
            other => panic!("unexpected content {other:?}"),
        };
        assert_eq!(
            text,
            "foreground_unavailable: the foreground changed while waiting for activation; the focus click was already sent, but the requested input was not and the foreign foreground was left unchanged"
        );
        for claim in NOTHING_SENT_CLAIMS {
            assert!(!text.to_ascii_lowercase().contains(claim), "{text}");
        }
        let structured = corrected.structured_content.unwrap();
        assert_eq!(structured["nothing_sent"], false);
    }

    #[test]
    fn a_late_refusal_after_a_focus_step_click_reports_it() {
        assert!(take_prepared_inputs().is_empty());
        note_prepared_input(FOCUS_CLICK);
        note_prepared_input(FOCUS_CLICK);
        assert_eq!(take_prepared_inputs(), vec![FOCUS_CLICK], "recorded once");
        assert!(
            take_prepared_inputs().is_empty(),
            "taking clears the record"
        );

        let base = || {
            InputRefused::new(
                SAVE_PANEL_RESTRICTED,
                "owned_file_dialog_unchecked",
                "A file dialog came to the front. Nothing was sent. Target the dialog.",
            )
        };
        // The click alone.
        let clicked = base().after_prior_input("focus_click");
        assert_eq!(
            clicked.message,
            "A file dialog came to the front. The focus click was already sent, but the requested input was not. Target the dialog."
        );
        let structured = clicked.tool_result().structured_content.unwrap();
        assert_eq!(structured["nothing_sent"], false);
        assert_eq!(
            structured["refusal"]["prepared_side_effects"],
            json!(["focus_click"])
        );
        // An activation assist, then the click.
        let both = base()
            .after_activation_assist("input")
            .after_prior_input("focus_click");
        for claim in NOTHING_SENT_CLAIMS {
            assert!(
                !both.message.to_ascii_lowercase().contains(claim),
                "{}",
                both.message
            );
        }
        assert!(
            both.message.contains("assist key press"),
            "{}",
            both.message
        );
        assert!(
            both.message.contains("focus click was already sent"),
            "{}",
            both.message
        );
        let structured = both.tool_result().structured_content.unwrap();
        assert_eq!(structured["nothing_sent"], false);
        assert_eq!(
            structured["refusal"]["prepared_side_effects"],
            json!(["activation_input_assist", "focus_click"])
        );
    }

    #[test]
    fn a_typed_failure_after_a_focus_click_keeps_its_type_and_reports_the_click() {
        #[derive(Debug)]
        struct Partial;
        impl std::fmt::Display for Partial {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("typed 2 of 5 units; no key was sent after the foreground changed")
            }
        }
        impl std::error::Error for Partial {}
        let error = anyhow::Error::new(Partial);
        let message = note_prior_input_in_text(&error.to_string(), "focus click");
        let error = error.context(message);
        assert!(
            error.downcast_ref::<Partial>().is_some(),
            "the type survives"
        );
        assert_eq!(
            error.to_string(),
            "typed 2 of 5 units; the focus click was already sent, but the requested input was not after the foreground changed"
        );
    }

    #[test]
    fn reporting_a_sent_input_twice_changes_nothing() {
        let refused = InputRefused::new(WINDOW_OCCLUDED, "covered", "Covered. Nothing was sent.")
            .after_prior_input("focus_click")
            .tool_result();
        let before = refused.structured_content.clone();
        let again = after_sent_input(refused, "focus_click");
        assert_eq!(again.structured_content, before);
        match &again.content[0] {
            cua_driver_core::protocol::Content::Text { text, .. } => assert_eq!(
                text,
                "Covered. The focus click was already sent, but the requested input was not."
            ),
            other => panic!("unexpected content {other:?}"),
        }
    }

    #[test]
    fn each_place_listing_side_effects_is_reconciled_on_its_own() {
        // A cancellation result that already names the click at the top
        // level gains it in its refusal object, once, with its text intact.
        let result = ToolResult::error("aborted. The focus click was already sent before it.")
            .with_structured(json!({
                "status": "refused",
                "code": "aborted_by_user",
                "prepared_side_effects": ["focus_click"],
                "refusal": {"code": "aborted_by_user"},
            }));
        let corrected = after_sent_input(result, FOCUS_CLICK);
        let structured = corrected.structured_content.clone().unwrap();
        assert_eq!(structured["prepared_side_effects"], json!(["focus_click"]));
        assert_eq!(
            structured["refusal"]["prepared_side_effects"],
            json!(["focus_click"])
        );
        match &corrected.content[0] {
            cua_driver_core::protocol::Content::Text { text, .. } => {
                assert_eq!(text, "aborted. The focus click was already sent before it.")
            }
            other => panic!("unexpected content {other:?}"),
        }
        // Applied again, nothing changes.
        let again = after_sent_input(corrected, FOCUS_CLICK);
        assert_eq!(again.structured_content.unwrap(), structured);
    }
}
