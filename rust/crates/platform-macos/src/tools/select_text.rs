use crate::goat::action_latency as latency;
use async_trait::async_trait;
use core_foundation::{
    base::{CFRelease, CFTypeRef, TCFType},
    string::CFString,
};
use cua_driver_core::{
    mutation::{ChainResult, Postcondition, PriorInput, WriteOutcome},
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::Value;
use std::sync::Arc;

use crate::ax::{
    bindings::*,
    tree::{read_selected_text_range, SelectedTextRange},
};

use super::ToolState;

pub struct SelectTextTool {
    state: Arc<ToolState>,
}

impl SelectTextTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { state }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "select_text".into(),
        description: "Select a substring in an editable element without changing its AXValue. Requires the exact pid, window_id and current element_token. The needle must be nonempty and unique unless zero-based occurrence is supplied. Offsets and readback use UTF-16 code units; secure fields and ambiguous or unverified selections are refused.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "required": ["pid", "window_id", "element_token", "text"],
            "properties": {
                "session": { "type": "string", "description": "For multi-call work, prefer a short public session label and repeat it on every call that accepts it." },
                "pid": { "type": "integer", "description": "Target process ID. Required for exact-window authorization." },
                "window_id": { "type": "integer", "description": "Target CGWindowID. Required for exact-window authorization." },
                "element_token": cua_driver_core::tool_schema::element_token_schema(),
                "text": { "type": "string", "minLength": 1, "description": "Nonempty substring to select." },
                "occurrence": { "type": "integer", "minimum": 0, "description": "Zero-based occurrence, including overlapping matches. Omit to require exactly one match." }
                ,"prefix": { "type": "string", "description": "Optional exact text immediately before the match." }
                ,"suffix": { "type": "string", "description": "Optional exact text immediately after the match." }
                ,"selection": { "type": "string", "enum": ["text", "cursor_before", "cursor_after"], "description": "Select text (default) or collapse the caret before/after the match." }
            },
            "additionalProperties": false
        }),
        read_only: false,
        destructive: false,
        idempotent: true,
        open_world: true,
    })
}

pub(crate) fn selection_exposure_allowed<R: crate::ax::label_reader::LabelReader>(
    reader: &mut R,
    element: R::Element,
) -> bool {
    crate::ax::content_attrs::classify_value_read(reader, element)
}

fn find_occurrences(value: &str, needle: &str) -> Vec<(usize, usize)> {
    if needle.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    let mut offset = 0;
    while offset + needle.len() <= value.len() {
        let Some(relative) = value[offset..].find(needle) else {
            break;
        };
        let start = offset + relative;
        matches.push((start, start + needle.len()));
        let Some(step) = value[start..].chars().next().map(char::len_utf8) else {
            break;
        };
        offset = start + step;
    }
    matches
}

fn utf16_range(value: &str, needle: &str, start: usize) -> Option<SelectedTextRange> {
    let prefix = value.get(..start)?;
    let location = isize::try_from(prefix.encode_utf16().count()).ok()?;
    let length = isize::try_from(needle.encode_utf16().count()).ok()?;
    Some(SelectedTextRange { location, length })
}

#[repr(C)]
struct CfRange {
    location: isize,
    length: isize,
}

#[derive(Debug)]
struct SelectError {
    code: Option<&'static str>,
    message: String,
    post_dispatch: bool,
    disposition: Option<cua_driver_contract::ErrorDisposition>,
}

impl SelectError {
    fn pre(message: impl Into<String>) -> Self {
        Self {
            code: None,
            message: message.into(),
            post_dispatch: false,
            disposition: Some(cua_driver_contract::ErrorDisposition::NOT_DELIVERED),
        }
    }

    fn pre_with_code(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code: Some(code),
            message: message.into(),
            post_dispatch: false,
            disposition: Some(cua_driver_contract::ErrorDisposition::NOT_DELIVERED),
        }
    }

    fn post(message: impl Into<String>) -> Self {
        Self {
            code: None,
            message: message.into(),
            post_dispatch: true,
            disposition: Some(cua_driver_contract::ErrorDisposition::DELIVERED),
        }
    }
}

impl From<String> for SelectError {
    fn from(message: String) -> Self {
        Self::pre(message)
    }
}

impl From<&str> for SelectError {
    fn from(message: &str) -> Self {
        Self::pre(message)
    }
}

unsafe fn write_selected_text_range(
    element: AXUIElementRef,
    range: SelectedTextRange,
) -> Result<i32, SelectError> {
    let range = CfRange {
        location: range.location,
        length: range.length,
    };
    let value = AXValueCreate(kAXValueCFRangeType, &range as *const CfRange as *const _);
    if value.is_null() {
        return Err("could not allocate the selected-text CFRange".into());
    }
    let attr = CFString::new("AXSelectedTextRange");
    let error =
        AXUIElementSetAttributeValue(element, attr.as_concrete_TypeRef(), value as CFTypeRef);
    CFRelease(value as CFTypeRef);
    Ok(error)
}

trait SelectTextOps {
    fn exposure_allowed(&mut self) -> bool;
    fn settable(&mut self) -> bool;
    /// Whether this control is a single-line text or search field
    /// (`NSSearchField` / `AXTextField`) whose AppKit field editor only
    /// exposes `AXSelectedTextRange` once focused (DF-803).
    fn is_search_or_single_line_field(&mut self) -> bool {
        false
    }
    /// Focus the control to attach AppKit's field editor when
    /// `AXSelectedTextRange` is initially not settable. Only called after
    /// `exposure_allowed()` has already confirmed the field is non-secure.
    fn try_focus_for_selection(&mut self) -> bool {
        false
    }
    fn value(&mut self) -> Option<String>;
    fn write_range(&mut self, range: SelectedTextRange) -> Result<i32, SelectError>;
    fn selected_range(&mut self) -> Option<SelectedTextRange>;
    fn selected_text(&mut self) -> Option<String>;
}

struct NativeSelectTextOps(AXUIElementRef);

impl SelectTextOps for NativeSelectTextOps {
    fn exposure_allowed(&mut self) -> bool {
        selection_exposure_allowed(&mut crate::ax::label_reader::NativeLabelReader, self.0)
    }
    fn settable(&mut self) -> bool {
        unsafe { is_attribute_settable(self.0, "AXSelectedTextRange") }
    }
    fn is_search_or_single_line_field(&mut self) -> bool {
        unsafe {
            let role = copy_string_attr(self.0, "AXRole");
            let subrole = copy_string_attr(self.0, "AXSubrole");
            matches!(role.as_deref(), Some("AXSearchField" | "AXTextField"))
                || subrole.as_deref() == Some("AXSearchField")
        }
    }
    fn try_focus_for_selection(&mut self) -> bool {
        unsafe {
            if !is_attribute_settable(self.0, "AXFocused") {
                return false;
            }
            if crate::input::ax_actions::focus_element_raw(self.0 as usize) != kAXErrorSuccess {
                return false;
            }
            // Give AppKit one runloop turn to attach the field editor on NSSearchField.
            std::thread::sleep(std::time::Duration::from_millis(15));
            true
        }
    }
    fn value(&mut self) -> Option<String> {
        unsafe { copy_string_attr(self.0, "AXValue") }
    }
    fn write_range(&mut self, range: SelectedTextRange) -> Result<i32, SelectError> {
        unsafe { write_selected_text_range(self.0, range) }
    }
    fn selected_range(&mut self) -> Option<SelectedTextRange> {
        unsafe { read_selected_text_range(self.0) }
    }
    fn selected_text(&mut self) -> Option<String> {
        unsafe { copy_string_attr(self.0, "AXSelectedText") }
    }
}

fn select_text_with(
    ops: &mut impl SelectTextOps,
    needle: &str,
    occurrence: Option<usize>,
    prefix: Option<&str>,
    suffix: Option<&str>,
    selection: &str,
) -> Result<(String, SelectedTextRange, usize, usize), SelectError> {
    if !ops.exposure_allowed() {
        return Err(
            "select_text refuses secure fields, and fields whose security attributes could not be read"
                .into(),
        );
    }
    if !ops.settable() {
        let single_line = ops.is_search_or_single_line_field();
        if !(single_line && ops.try_focus_for_selection() && ops.settable()) {
            return Err(SelectError::pre_with_code(
                "control_unsupported",
                if single_line {
                    "AXSelectedTextRange is not supported on this search/text field; use set_value to replace its text"
                } else {
                    "AXSelectedTextRange is not settable on this element"
                },
            ));
        }
    }
    let before = ops
        .value()
        .ok_or_else(|| "AXValue is unreadable; selection was not attempted".to_owned())?;
    let matches: Vec<(usize, usize)> = find_occurrences(&before, needle)
        .into_iter()
        .filter(|(start, end)| {
            prefix.is_none_or(|prefix| before[..*start].ends_with(prefix))
                && suffix.is_none_or(|suffix| before[*end..].starts_with(suffix))
        })
        .collect();
    let match_count = matches.len();
    let selected = match occurrence {
        Some(index) => matches
            .get(index)
            .copied()
            .map(|range| (index, range))
            .ok_or_else(|| {
                format!("occurrence {index} is out of range; found {match_count} matches")
            })?,
        None if match_count == 1 => (0, matches[0]),
        None => {
            return Err(format!(
                "needle must match exactly once unless occurrence is supplied; found {match_count} matches"
            ).into())
        }
    };
    let (occurrence, (start, _)) = selected;
    let mut range = utf16_range(&before, needle, start)
        .ok_or_else(|| "selected range exceeds the native CFRange representation".to_owned())?;
    match selection {
        "text" => {}
        "cursor_before" => range.length = 0,
        "cursor_after" => {
            range.location = range
                .location
                .checked_add(range.length)
                .ok_or_else(|| "caret offset exceeds CFRange".to_owned())?;
            range.length = 0;
        }
        _ => return Err("selection must be text, cursor_before or cursor_after".into()),
    }
    let code = ops.write_range(range)?;
    let outcome = crate::ax::write_outcome::native_write_outcome(
        crate::ax::write_outcome::NativeWriteKind::SetAttribute,
        true,
        &crate::ax::write_outcome::Settable::Yes,
        code,
    );
    let chain = ChainResult::from_recorded(vec![outcome], PriorInput::None)
        .expect("a single native write is a valid chain");
    if outcome != WriteOutcome::Delivered {
        let explicit_code = (code == kAXErrorAttributeUnsupported || code == kAXErrorNotImplemented)
            .then_some("control_unsupported");
        return Err(SelectError {
            code: explicit_code,
            message: format!("AXSelectedTextRange write failed with AXError {code}"),
            post_dispatch: !chain.no_input(),
            disposition: chain.error_disposition(Postcondition::Indeterminate, false),
        });
    }
    if !ops.exposure_allowed() {
        return Err(SelectError::post(
            "selection readback withheld because the field became secure or its security could not be determined",
        ));
    }
    let after = ops.value().ok_or_else(|| {
        SelectError::post("AXValue is unreadable after selection; outcome is unverifiable")
    })?;
    if after != before {
        return Err(SelectError::post(
            "AXValue changed during selection; refusing to report success",
        ));
    }
    let actual_range = ops
        .selected_range()
        .ok_or_else(|| SelectError::post("AXSelectedTextRange readback is unavailable"))?;
    if actual_range != range {
        return Err(SelectError::post(format!(
            "selection range readback mismatch: expected {range:?}, got {actual_range:?}"
        )));
    }
    let selected_text = ops
        .selected_text()
        .ok_or_else(|| SelectError::post("AXSelectedText readback is unavailable"))?;
    let expected_text = if selection == "text" { needle } else { "" };
    if selected_text != expected_text {
        return Err(SelectError::post(
            "selected-text readback differs from the requested needle",
        ));
    }
    Ok((selected_text, range, occurrence, match_count))
}

fn select_error_result(error: SelectError) -> ToolResult {
    let code = if let Some(explicit) = error.code {
        explicit
    } else if error.message.contains("secure") {
        "cannot_select_text_for_element"
    } else if error.message.contains("not settable") || error.message.contains("not supported") {
        "control_unsupported"
    } else if error.message.contains("occurrence") {
        "text_occurrence_out_of_range"
    } else if error.message.contains("matches") {
        "text_to_select_ambiguous"
    } else if error.message.contains("readback") || error.message.contains("AXValue changed") {
        "selection_readback_mismatch"
    } else {
        "text_to_select_not_found"
    };
    let mut result = ToolResult::error(format!("select_text failed: {}", error.message))
        .with_structured(serde_json::json!({
            "code": code,
            "effect": if error.post_dispatch { "unverifiable" } else { "refused" }
        }));
    if let Some(disposition) = error.disposition {
        result = result.with_disposition(disposition);
    }
    result
}

#[async_trait]
impl Tool for SelectTextTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let pid = match args.require_i32("pid") {
            Ok(value) => value,
            Err(error) => return error,
        };
        let window_id = match args.require_u32("window_id") {
            Ok(value) => value,
            Err(error) => return error,
        };
        let needle = match args.require_str("text") {
            Ok(value) if !value.is_empty() => value,
            Ok(_) => return super::invalid_arguments("select_text text must be nonempty"),
            Err(error) => return error,
        };
        if args.get("element_token").is_none() {
            return super::invalid_arguments("select_text requires element_token");
        }
        let occurrence = args.opt_u64("occurrence").map(|value| value as usize);
        let prefix = args.opt_str("prefix");
        let suffix = args.opt_str("suffix");
        let selection = args.opt_str("selection").unwrap_or_else(|| "text".into());
        if !matches!(
            selection.as_str(),
            "text" | "cursor_before" | "cursor_after"
        ) {
            return super::invalid_arguments(
                "selection must be text, cursor_before or cursor_after",
            );
        }
        if let Err(refusal) = crate::lockscreen::refuse_if_locked() {
            return refusal;
        }
        let evidence = crate::process_identity::evidence(&args, pid).await;
        let resolved =
            match latency::resolve(|| self.state.snapshots.resolve_for_instance(pid, &args, evidence)) {
                Ok(cua_driver_core::element_token::ResolvedElement::Element {
                    window_id: resolved_window,
                    element,
                    ..
                }) if resolved_window == u64::from(window_id) => element,
                Ok(_) => return super::invalid_arguments(
                    "select_text pid/window_id and element_token must identify the same element",
                ),
                Err(error) => return error,
            };
        let _mutation_lease = match super::gate_background_window_action(
            pid,
            window_id,
            Some(resolved.as_ptr()),
            cua_driver_core::background_input::BackgroundAction::AxSemantic,
        )
        .await
        {
            Ok(lease) => lease,
            Err(error) => return error,
        };
        let mut key_scope = match super::acquire_key_scope(pid, Some(window_id), false).await {
            Ok(scope) => scope,
            Err(refusal) => return refusal,
        };
        let element = resolved.clone();
        let result = latency::spawn_action_blocking(move || {
            select_text_with(
                &mut NativeSelectTextOps(element.as_ptr() as AXUIElementRef),
                &needle,
                occurrence,
                prefix.as_deref(),
                suffix.as_deref(),
                &selection,
            )
        })
        .await;
        match result {
            Ok(Ok((selected_text, range, occurrence, match_count))) => {
                if let Some(scope) = key_scope.take() {
                    let _ = scope.complete_ok();
                }
                ToolResult::text(format!(
                    "Selected occurrence {occurrence} in UTF-16 range {}+{} without changing AXValue.",
                    range.location, range.length
                ))
                .with_structured(serde_json::json!({
                    "effect": "confirmed",
                    "verified": true,
                    "selected_text": selected_text,
                    "selected_text_range": {
                        "location": range.location,
                        "length": range.length,
                        "units": "utf16"
                    },
                    "occurrence": occurrence,
                    "match_count": match_count,
                    "value_changed": false
                }))
            }
            Ok(Err(error)) => select_error_result(error),
            Err(error) => ToolResult::error(format!("select_text task failed: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ax::content_attrs::{AttrStatus, AttributeListing};
    use crate::ax::label_reader::fake::FakeReader;

    fn text_area_with_failing_hints() -> FakeReader {
        let mut reader = FakeReader::default();
        reader.set(0, "AXRole", "AXTextArea");
        reader.set(0, "AXRoleDescription", "text entry area");
        for name in ["AXDescription", "AXIdentifier"] {
            reader.statuses.insert(
                (0, name.into()),
                AttrStatus::Failed {
                    error: kAXErrorFailure,
                    listed: AttributeListing::Listed,
                },
            );
        }
        reader
    }

    fn set_status(reader: &mut FakeReader, name: &str, status: AttrStatus) {
        reader.statuses.insert((0, name.into()), status);
    }

    #[test]
    fn selection_reader_requests_the_existing_attribute_order() {
        // The shared classifier batches in its own order, also used for replay.
        let expected = [
            "AXRole",
            "AXTitle",
            "AXPlaceholderValue",
            "AXDescription",
            "AXIdentifier",
            "AXHelp",
            "AXSubrole",
            "AXRoleDescription",
        ];
        for reject_batch in [false, true] {
            let mut reader = text_area_with_failing_hints();
            reader.reject_batch = reject_batch;
            assert!(selection_exposure_allowed(&mut reader, 0));
            let trace: Vec<_> = reader.trace.iter().map(|(_, name)| name.as_str()).collect();
            assert_eq!(trace, expected, "reject_batch={reject_batch}");
        }
    }

    #[test]
    fn secure_and_password_marked_fields_are_refused() {
        for role in ["AXTextField", "AXTextArea"] {
            let mut reader = text_area_with_failing_hints();
            reader.set(0, "AXRole", role);
            set_status(&mut reader, "AXDescription", AttrStatus::Absent);
            set_status(&mut reader, "AXIdentifier", AttrStatus::Absent);
            reader.set(0, "AXSubrole", "AXSecureTextField");
            assert!(!selection_exposure_allowed(&mut reader, 0), "{role}");
        }
        let mut reader = text_area_with_failing_hints();
        reader.set(0, "AXRole", "AXSecureTextField");
        assert!(!selection_exposure_allowed(&mut reader, 0));

        for name in [
            "AXTitle",
            "AXPlaceholderValue",
            "AXDescription",
            "AXIdentifier",
            "AXHelp",
        ] {
            let mut reader = text_area_with_failing_hints();
            set_status(&mut reader, name, AttrStatus::Known("Password".into()));
            assert!(!selection_exposure_allowed(&mut reader, 0), "{name}");
        }
        for marker in [
            "secure text field",
            "password",
            "passcode entry",
            "verification code",
            "one-time code",
            "security code",
            "OTP",
            "totp field",
            "protected text",
        ] {
            let mut reader = text_area_with_failing_hints();
            reader.set(0, "AXRoleDescription", marker);
            assert!(!selection_exposure_allowed(&mut reader, 0), "{marker}");
        }
    }

    #[test]
    fn security_metadata_fails_closed() {
        for name in ["AXRole", "AXSubrole", "AXRoleDescription"] {
            for status in [
                AttrStatus::Failed {
                    error: kAXErrorFailure,
                    listed: AttributeListing::Listed,
                },
                AttrStatus::WrongType,
            ] {
                let mut reader = text_area_with_failing_hints();
                set_status(&mut reader, name, status.clone());
                assert!(
                    !selection_exposure_allowed(&mut reader, 0),
                    "{name}: {status:?}"
                );
            }
        }
        for name in ["AXDescription", "AXIdentifier"] {
            for status in [
                AttrStatus::WrongType,
                AttrStatus::Failed {
                    error: kAXErrorCannotComplete,
                    listed: AttributeListing::Listed,
                },
                AttrStatus::Failed {
                    error: kAXErrorFailure,
                    listed: AttributeListing::ListUnreadable,
                },
            ] {
                for reject_batch in [false, true] {
                    let mut reader = text_area_with_failing_hints();
                    reader.reject_batch = reject_batch;
                    set_status(&mut reader, name, status.clone());
                    assert!(
                        !selection_exposure_allowed(&mut reader, 0),
                        "{name}: {status:?}, reject_batch={reject_batch}"
                    );
                    assert!(!reader.trace.iter().any(|(_, name)| name == "AXValue"));
                }
            }
        }
        for name in ["AXTitle", "AXPlaceholderValue", "AXHelp"] {
            let mut reader = text_area_with_failing_hints();
            set_status(
                &mut reader,
                name,
                AttrStatus::Failed {
                    error: kAXErrorFailure,
                    listed: AttributeListing::Listed,
                },
            );
            assert!(!selection_exposure_allowed(&mut reader, 0), "{name}");
        }
        for name in ["AXRole", "AXRoleDescription"] {
            let mut reader = text_area_with_failing_hints();
            set_status(&mut reader, name, AttrStatus::Absent);
            assert!(!selection_exposure_allowed(&mut reader, 0), "{name}");
        }
    }

    #[test]
    fn a_non_textarea_with_failing_hints_is_refused() {
        for role in ["AXTextField", "AXComboBox", "AXGroup"] {
            for name in ["AXDescription", "AXIdentifier"] {
                let mut reader = text_area_with_failing_hints();
                reader.set(0, "AXRole", role);
                for other in ["AXDescription", "AXIdentifier"] {
                    if other != name {
                        set_status(&mut reader, other, AttrStatus::Absent);
                    }
                }
                assert!(
                    !selection_exposure_allowed(&mut reader, 0),
                    "{role}: {name}"
                );
            }
        }
    }

    #[test]
    fn same_shape_custom_field_is_admitted_by_the_exception() {
        // A custom secure area with its only markers in unreadable hints is
        // indistinguishable from the measured non-secure text area.
        let mut reader = text_area_with_failing_hints();
        assert!(selection_exposure_allowed(&mut reader, 0));
        assert!(!reader.trace.iter().any(|(_, name)| name == "AXValue"));
    }

    #[test]
    fn occurrences_overlap_on_scalar_boundaries() {
        assert_eq!(find_occurrences("aaa", "aa"), vec![(0, 2), (1, 3)]);
        assert_eq!(find_occurrences("a😀a😀", "😀"), vec![(1, 5), (6, 10)]);
        assert!(find_occurrences("abc", "").is_empty());
    }

    #[test]
    fn utf16_offsets_include_surrogates_and_combining_scalars() {
        let value = "가😀e\u{301}가";
        let start = value.find("e\u{301}").unwrap();
        assert_eq!(
            utf16_range(value, "e\u{301}", start),
            Some(SelectedTextRange {
                location: 3,
                length: 2
            })
        );
        let start = value.rfind('가').unwrap();
        assert_eq!(
            utf16_range(value, "가", start),
            Some(SelectedTextRange {
                location: 5,
                length: 1
            })
        );
    }

    #[test]
    fn a_textedit_like_body_is_selectable() {
        use crate::ax::content_attrs::{AttrStatus, AttributeListing};
        use crate::ax::label_reader::fake::FakeReader;
        let mut reader = FakeReader::default();
        reader.set(0, "AXRole", "AXTextArea");
        reader.set(0, "AXRoleDescription", "text entry area");
        for name in ["AXDescription", "AXIdentifier"] {
            reader.statuses.insert(
                (0, name.into()),
                AttrStatus::Failed {
                    error: kAXErrorFailure,
                    listed: AttributeListing::Listed,
                },
            );
        }
        assert!(selection_exposure_allowed(&mut reader, 0));
        assert!(!reader.trace.iter().any(|(_, name)| name == "AXValue"));
    }
}

#[cfg(test)]
mod u32_outcome_tests {
    use super::*;

    struct Fake {
        error: bool,
        secure_after: bool,
        writes: usize,
        values: usize,
        selected: usize,
    }
    impl SelectTextOps for Fake {
        fn exposure_allowed(&mut self) -> bool {
            !(self.secure_after && self.writes > 0)
        }
        fn settable(&mut self) -> bool {
            true
        }
        fn value(&mut self) -> Option<String> {
            self.values += 1;
            Some("hello".into())
        }
        fn write_range(&mut self, _: SelectedTextRange) -> Result<i32, SelectError> {
            self.writes += 1;
            Ok(if self.error {
                kAXErrorCannotComplete
            } else {
                kAXErrorSuccess
            })
        }
        fn selected_range(&mut self) -> Option<SelectedTextRange> {
            Some(SelectedTextRange {
                location: 0,
                length: 5,
            })
        }
        fn selected_text(&mut self) -> Option<String> {
            self.selected += 1;
            Some("hello".into())
        }
    }
    fn fake(error: bool, secure_after: bool) -> Fake {
        Fake {
            error,
            secure_after,
            writes: 0,
            values: 0,
            selected: 0,
        }
    }
    #[test]
    fn range_write_error_keeps_unverifiable_unsafe_disposition() {
        let error = select_text_with(&mut fake(true, false), "hello", None, None, None, "text")
            .unwrap_err();
        assert!(error.post_dispatch);
        assert_eq!(
            error.disposition,
            Some(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP)
        );
        let serialized = serde_json::to_value(select_error_result(error)).unwrap();
        let normalized =
            cua_driver_core::mcp_result::finalize_error_disposition("select_text", serialized);
        assert_eq!(normalized["structuredContent"]["effect"], "unverifiable");
        assert_eq!(
            normalized["structuredContent"]["disposition"]["delivery"],
            "delivery_uncertain"
        );
        assert_eq!(
            normalized["structuredContent"]["disposition"]["retry"],
            "unsafe"
        );
        assert!(normalized["structuredContent"].get("dispatched").is_none());
    }
    #[test]
    fn withheld_after_selection_reads_no_value_or_selected_text() {
        let mut ops = fake(false, true);
        assert!(select_text_with(&mut ops, "hello", None, None, None, "text").is_err());
        assert_eq!(ops.values, 1);
        assert_eq!(ops.selected, 0);
    }

    #[tokio::test]
    async fn select_text_refuses_when_screen_is_locked() {
        let _locked = crate::lockscreen::fixture::ScreenLocked::start();
        let state = Arc::new(ToolState::new(false, false, None));
        let tool = SelectTextTool::new(state);
        let result = tool
            .invoke(serde_json::json!({
                "pid": 12345,
                "window_id": 1,
                "element_token": "tok-1",
                "text": "hello"
            }))
            .await;
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], crate::lockscreen::SCREEN_LOCKED_CODE);
        assert_eq!(structured["effect_started"], false);
    }

    #[test]
    fn nssearchfield_focuses_to_attach_field_editor_or_returns_control_unsupported() {
        struct SearchFieldFake {
            focused: bool,
            supports_after_focus: bool,
            focus_calls: usize,
            secure: bool,
        }
        impl SelectTextOps for SearchFieldFake {
            fn exposure_allowed(&mut self) -> bool {
                !self.secure
            }
            fn settable(&mut self) -> bool {
                self.focused && self.supports_after_focus
            }
            fn is_search_or_single_line_field(&mut self) -> bool {
                true
            }
            fn try_focus_for_selection(&mut self) -> bool {
                self.focus_calls += 1;
                self.focused = true;
                true
            }
            fn value(&mut self) -> Option<String> {
                Some("algorithm".into())
            }
            fn write_range(&mut self, _: SelectedTextRange) -> Result<i32, SelectError> {
                Ok(kAXErrorSuccess)
            }
            fn selected_range(&mut self) -> Option<SelectedTextRange> {
                Some(SelectedTextRange {
                    location: 0,
                    length: 4,
                })
            }
            fn selected_text(&mut self) -> Option<String> {
                Some("algo".into())
            }
        }

        // 1. Unfocused NSSearchField gains AXSelectedTextRange after focus attaches its field editor.
        let mut attachable = SearchFieldFake {
            focused: false,
            supports_after_focus: true,
            focus_calls: 0,
            secure: false,
        };
        let (selected, range, _, _) =
            select_text_with(&mut attachable, "algo", None, None, None, "text")
                .expect("focused NSSearchField should succeed");
        assert_eq!(attachable.focus_calls, 1);
        assert_eq!(selected, "algo");
        assert_eq!(range, SelectedTextRange { location: 0, length: 4 });

        // 2. NSSearchField that still does not support AXSelectedTextRange returns explicit control_unsupported.
        let mut unsupported = SearchFieldFake {
            focused: false,
            supports_after_focus: false,
            focus_calls: 0,
            secure: false,
        };
        let err = select_text_with(&mut unsupported, "algo", None, None, None, "text")
            .unwrap_err();
        let result = select_error_result(err);
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["code"], "control_unsupported");
        assert_eq!(structured["effect"], "refused");

        // 3. Secure field must never attempt focus.
        let mut secure = SearchFieldFake {
            focused: false,
            supports_after_focus: true,
            focus_calls: 0,
            secure: true,
        };
        let err = select_text_with(&mut secure, "algo", None, None, None, "text").unwrap_err();
        assert_eq!(secure.focus_calls, 0);
        assert_eq!(
            select_error_result(err).structured_content.unwrap()["code"],
            "cannot_select_text_for_element"
        );
    }
}
