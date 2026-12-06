// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! set_value tool — matches the Swift reference in SetValueTool.swift.
//!
//! Two modes, determined by the element's AXRole:
//!
//! * **AXPopUpButton**: Find the option (a child, or an `AXMenuItem` under the
//!   popup's `AXMenu`) whose AXTitle or AXValue matches `value`
//!   (case-insensitive) and AXPress it. AppKit menu selections use a stable,
//!   unambiguous option list and only dismiss menus this call owns. Safari
//!   `<select>` elements are set through `osascript do JavaScript` instead.
//!
//! * **Native single-line text roles**: Replace the text through the keystroke
//!   rung. An `AXValue` write neither starts nor ends an editing session, so a
//!   control whose value is a binding target keeps its own value while every
//!   read-back the driver can perform returns the written string.
//!
//! * **Everything else**: Write `AXValue` directly (sliders, steppers, search
//!   fields whose `AXConfirm` is the commit, web inputs).

use crate::goat::action_latency as latency;

use async_trait::async_trait;
use cua_driver_contract::ActionCommit;
use cua_driver_core::{
    mutation::{ChainResult, Postcondition, PriorInput, WriteOutcome},
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::Value;
use std::sync::Arc;

use crate::apps;
use crate::ax::bindings::{
    copy_action_names, copy_bool_attr, copy_children, copy_string_attr,
    copy_url_attr, kAXErrorSuccess, perform_action, set_number_attr, set_range_attr,
    set_string_attr, AXUIElementRef,
};
use crate::ax::write_outcome::{
    native_write_outcome, query_settable, read_value_if_allowed, NativeWriteKind, Settable,
    ValueObs, ValueRead,
};
use crate::focus_guard;
use crate::window_change_detector::WindowChangeDetector;
use core_foundation::base::{CFEqual, CFRelease, CFTypeRef};

mod minimized_restore;
mod popup_ownership;
#[cfg(test)]
#[path = "set_value/popup_result_tests.rs"]
mod popup_result_tests;
#[cfg(test)]
#[path = "set_value/popup_ownership_tests.rs"]
mod popup_route_tests;
#[cfg(test)]
#[path = "set_value/u32_outcome_tests.rs"]
mod u32_outcome_tests;
#[cfg(test)]
#[path = "set_value/u32_popup_outcome_tests.rs"]
mod u32_popup_outcome_tests;

use super::ToolState;

pub struct SetValueTool {
    state: Arc<ToolState>,
}

impl SetValueTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { state }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "set_value".into(),
        description: "Set an element's value by `element_token`. Popup button / select: selects the item whose title \
            or value matches `value` (case-insensitive); Safari `<select>` through the DOM, Chromium by \
            type-ahead when available, and otherwise through a menu item. A menu opened for the selection \
            is dismissed only when still owned, and closure may be unconfirmed. An unknown value lists \
            readable option titles. A native app's own non-secure single-line text fields: select the whole \
            value, type its replacement and end editing. Other elements: write AXValue (sliders, \
            steppers, date pickers, search and secure fields, and any browser or web field, sent no keys). \
            `committed` distinguishes an ended typed edit with the value in place from `not_committed` or an \
            AX-only `unproven` readback. Committed does not mean saved to disk. A Finder file name cell (list \
            or icon view, not being edited) is renamed through Finder's scripting interface in the background \
            and read back from disk; `value` is the full new name with its extension (macOS may ask to allow \
            controlling Finder); with serve --no-automation-prompts, ungranted consent refuses with \
            `automation_consent_required`. Refusals: Finder's Get Info `Name` field, `file_name_needs_rename`; \
            Safari's address field, `address_field_not_settable` (the refusal names the route that opens an \
            address); recognized LibreOffice Calc cells and the Name Box, `calc_cell_unavailable`. WebKit \
            ignores AXValue writes to web inputs: use `type_text_chars`.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "required": ["value"],
            "properties": {
                "session": cua_driver_core::tool_schema::session_schema(),
                "pid": { "type": "integer", "description": "Target process ID. Optional with element_token (the token carries the pid)." },
                "window_id": {
                    "type": "integer",
                    "description": "Window ID. Omit with element_token."
                },
                "element_token": cua_driver_core::tool_schema::element_token_schema(),
                "value": {
                    "type": "string",
                    "description": "New value, coerced to the element's type."
                },
                "autosubmit": { "type": "boolean", "description": "For a search field, post Return after setting the value. Default false; submission is not verified." }
            },
            "additionalProperties": false
        }),
        read_only:   false,
        destructive: true,
        idempotent:  true,
        open_world:  true,
    })
}

#[async_trait]
impl Tool for SetValueTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let autosubmit = match super::set_value_autosubmit::enabled(&args) {
            Ok(value) => value,
            Err(reason) => return super::invalid_arguments(reason),
        };
        if let Err(refusal) = crate::lockscreen::refuse_if_locked() {
            return refusal;
        }
        let pid = match super::target_pid(&self.state, &args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let value = match args.require_str("value") {
            Ok(v) => v,
            Err(e) => return e,
        };

        let evidence = crate::process_identity::evidence(&args, pid).await;
        let (element_index, window_id, element_guard) = match latency::resolve(|| {
            self.state
                .snapshots
                .resolve_for_instance(pid, &args, evidence)
        }) {
            Ok(cua_driver_core::element_token::ResolvedElement::None) => {
                return super::invalid_arguments(
                    "set_value requires element_token to address the target element.",
                )
            }
            Ok(cua_driver_core::element_token::ResolvedElement::Element {
                window_id,
                element_index,
                element,
            }) => match u32::try_from(window_id) {
                Ok(window_id) => (element_index, window_id, element),
                Err(_) => return super::invalid_arguments("window_id is out of range for macOS."),
            },
            Err(refusal) => return refusal,
        };

        let element_ptr = element_guard.as_ptr();
        if let Err(refusal) = crate::save_panel::guard_target_action(
            pid,
            Some(window_id),
            crate::save_panel::SavePanelAction::TypeText { text: &value },
        ) {
            return refusal;
        }

        // set_value is an always-background semantic AX mutation. Re-prove
        // that the retained element still belongs to the requested exact
        // window immediately before any cursor or AX work; a cache hit alone
        // is not delivery proof after a window lifecycle or Space change.
        let _mutation_lease = match super::gate_background_window_action(
            pid,
            window_id,
            Some(element_ptr),
            cua_driver_core::background_input::BackgroundAction::AxSemantic,
        )
        .await
        {
            Ok(lease) => lease,
            Err(refusal_result) => return refusal_result,
        };
        if let Some(refusal) =
            super::refuse_if_disabled(pid, window_id, &element_guard, "set_value", false).await
        {
            return refusal;
        }

        // Refuse non-writable rows and cells before rename or any other mutation.
        let editability_guard = element_guard.clone();
        let refusal = latency::spawn_action_blocking(move || unsafe {
            let element = editability_guard.as_ptr() as AXUIElementRef;
            let role = copy_string_attr(element, "AXRole");
            let settable = if matches!(role.as_deref(), Some("AXRow" | "AXCell")) {
                crate::ax::write_outcome::query_settable(element, "AXValue")
            } else {
                crate::ax::write_outcome::Settable::No
            };
            (role, settable)
        })
        .await;
        let (row_role, row_settable) =
            match refusal {
                Ok(facts) => facts,
                Err(_) => return super::not_editable::not_editable_result(
                    "the target's editability could not be classified; no text or keys were sent."
                        .into(),
                    super::not_editable::FocusDispatch::None,
                ),
            };
        if let Some(refusal) = selectable_row_refusal(row_role.as_deref(), row_settable) {
            return refusal;
        }

        // A file's name as Finder lists it takes an AXValue write and reads it
        // back, but the file is never renamed. Refuse before anything moves.
        // Finder's Get Info Name field does the same.
        // In Finder, the file is renamed through Finder's scripting interface
        // instead, with Finder left in the background, and read back from
        // disk.
        let name_guard = element_guard.clone();
        let name_target = latency::spawn_action_blocking(move || unsafe {
            let element = name_guard.as_ptr() as AXUIElementRef;
            if file_name_cell(element) {
                let finder =
                    crate::apps::bundle_id_for_pid(pid).as_deref() == Some("com.apple.finder");
                match copy_url_attr(element)
                    .as_deref()
                    .and_then(crate::apple_events::file_url_to_path)
                {
                    Some(path) if finder => Some(NameTarget::FinderItem(path)),
                    _ => Some(NameTarget::Refuse(LIST_RENAME_ROUTE)),
                }
            } else if get_info_name_field(pid, element) {
                Some(NameTarget::Refuse(GET_INFO_RENAME_ROUTE))
            } else {
                None
            }
        })
        .await
        .ok()
        .flatten();
        match name_target {
            Some(NameTarget::Refuse(reason)) => {
                return file_name_needs_rename(pid, window_id, reason)
            }
            Some(NameTarget::FinderItem(path)) => {
                if autosubmit {
                    return super::set_value_autosubmit::non_search_refusal();
                }
                let new_name = value.clone();
                let rename_path = path.clone();
                let renamed = latency::spawn_action_blocking(move || {
                    crate::apple_events::finder_rename(&rename_path, &new_name)
                })
                .await;
                return finder_rename_result(pid, window_id, &path, &value, renamed);
            }
            None => {}
        }

        // The upstream Calc key sequence lacks per-keystroke instance checks.
        // Refuse before focus, key, or value writes (coordinator E4).
        let calc_guard = element_guard.clone();
        match latency::spawn_action_blocking(move || unsafe {
            super::calc_cell::target_of(pid, calc_guard.as_ptr() as AXUIElementRef)
        }).await {
            Ok(Some(_)) => return super::pre_dispatch_refusal(
                "calc_cell_unavailable",
                "set_value on a LibreOffice Calc cell is unavailable through the background keyboard route; no value or key was sent.",
            ),
            Err(error) => return super::pre_dispatch_refusal(
                "calc_target_unreadable",
                format!("Could not classify the Calc target ({error}); no value or key was sent."),
            ),
            Ok(None) => {}
        }

        let address_guard = element_guard.clone();
        let address_field = latency::spawn_action_blocking(move || unsafe {
            let identifier =
                copy_string_attr(address_guard.as_ptr() as AXUIElementRef, "AXIdentifier");
            is_safari_address_field(
                crate::apps::bundle_id_for_pid(pid).as_deref(),
                identifier.as_deref(),
            )
        })
        .await
        .unwrap_or(false);
        if address_field {
            return address_field_refusal(pid, window_id);
        }

        if autosubmit {
            let guard = element_guard.clone();
            let search = latency::spawn_action_blocking(move || unsafe {
                let element = guard.as_ptr() as AXUIElementRef;
                let role = copy_string_attr(element, "AXRole");
                let subrole = copy_string_attr(element, "AXSubrole");
                super::set_value_autosubmit::search_field(role.as_deref(), subrole.as_deref())
            })
            .await;
            match search {
                Ok(true) => {}
                Ok(false) => return super::set_value_autosubmit::non_search_refusal(),
                Err(error) => return super::pre_dispatch_refusal(
                    "autosubmit_target_unreadable",
                    format!("Could not classify the autosubmit target ({error}); no value or key was sent."),
                ),
            }
        }

        if row_role
            .as_deref()
            .is_some_and(text_value_role_requires_exact_focus)
        {
            if let Err(refusal) = super::key_post_preflight(crate::input::skylight::is_available) {
                return refusal;
            }
        }

        // A text field in a minimized window: restore the window for the
        // write (its key priming and focus need a visible window), then
        // minimize it again, all under this lease.
        let restore_guard = element_guard.clone();
        let restore_needed = latency::spawn_action_blocking(move || {
            let ptr = restore_guard.as_ptr();
            let role =
                unsafe { copy_string_attr(ptr as AXUIElementRef, "AXRole") }.unwrap_or_default();
            let facts = crate::ax::exact_target::gather_background_facts(pid, window_id, Some(ptr));
            text_value_role_requires_exact_focus(&role)
                && super::type_text::restore_decision(facts.target_minimized, facts.app_hidden)
                    == super::type_text::RestoreDecision::Restore
        })
        .await
        .unwrap_or(false);
        if restore_needed {
            // Return would go to a window minimized again right after the
            // write; refuse before anything is written.
            if autosubmit {
                return super::set_value_autosubmit::minimized_refusal(window_id);
            }
            return minimized_set_value(
                _mutation_lease,
                element_guard,
                element_index,
                pid,
                window_id,
                value,
            )
            .await;
        }

        // DF-201: Make the addressed window the app's key window BEFORE
        // `token_not_editable_receipt` writes `AXFocused = true`, so AppKit
        // accepts focus in a non-key window (e.g., an inactive KakaoTalk chat
        // window) instead of rejecting focus and aborting with `not_editable`.
        let needs_token_key_scope = row_role
            .as_deref()
            .is_some_and(text_value_role_requires_exact_focus);
        let token_key_scope = if needs_token_key_scope {
            match super::acquire_key_scope(pid, Some(window_id), false).await {
                Ok(scope) => scope,
                Err(refusal) => return refusal,
            }
        } else {
            None
        };

        // TOKEN rule (handoff 3.7): after the gate and the rename routes,
        // attempt focus and refuse a text-role element with no editing
        // evidence instead of writing into it.
        let token_focus = match super::not_editable::token_not_editable_receipt(
            pid,
            element_ptr,
            window_id,
        )
        .await
        {
            Ok(receipt) => receipt,
            Err(refusal) => return refusal,
        };

        let cursor_key = super::cursor_tools::resolve_cursor_key(&args);
        let center_guard = element_guard.clone();
        if let Ok((Some((screen_x, screen_y)), target_rect)) =
            latency::spawn_action_blocking(move || unsafe {
                let el = center_guard.as_ptr() as AXUIElementRef;
                (
                    crate::ax::bindings::element_screen_center(el),
                    crate::ax::bindings::element_screen_rect(el),
                )
            })
            .await
        {
            crate::cursor::overlay::send_command(
                cursor_key.clone(),
                cursor_overlay::OverlayCommand::PinAbove(window_id as u64),
            );
            crate::cursor::overlay::animate_cursor_to_target(
                cursor_key.clone(),
                screen_x,
                screen_y,
                target_rect,
            )
            .await;
            self.state
                .cursor_registry
                .update_position(&cursor_key, screen_x, screen_y);
        }
        // An AXValue read-back is not ground truth for web content. Chromium,
        // WebKit, and Electron can echo the write through accessibility while
        // the renderer never observes it. Reuse type_text's bounded ancestor
        // check so native browser chrome stays trusted but rendered content is
        // always reported as unverified.
        let web_area = super::type_text::classify_target_web_area(
            pid,
            Some((element_ptr, Some(element_index))),
            Some(window_id),
        );
        let ax_echo_surface = super::type_text::web_readback_is_untrusted(web_area);
        let host = text_field_host(super::type_text::is_browser_pid(pid), web_area);

        let plan = match resolve_write_plan(
            &_mutation_lease,
            window_id,
            element_guard.clone(),
            &value,
            ax_echo_surface,
            host,
        )
        .await
        {
            Ok(planned) => planned,
            Err(refusal) => return refusal,
        };
        // ── Focus-suppression wrap (Swift WindowChangeDetector + FocusGuard) ──
        // AXValue writes on popups / sliders can cause reflex activations
        // in Chromium-based apps; the AXPopUpButton path also AXPresses a
        // child option which can trigger app activation in some setups.
        let prior_front = apps::frontmost_pid();
        let snapshot = WindowChangeDetector::snapshot(prior_front);
        let settle_guard = element_guard.clone();
        // The mutation lease is shared with the worker, which takes and
        // restores the key window: a cancelled call keeps it until the worker
        // is done, and a finished one keeps it through cleanup and the
        // window-change wait below.
        let _mutation_lease = std::sync::Arc::new(_mutation_lease);
        let worker_lease = std::sync::Arc::clone(&_mutation_lease);

        let post_guard = element_guard.clone();
        let document_key = move || unsafe {
            crate::document_edit::ensure_marked_after_ax_write(
                pid,
                element_ptr as AXUIElementRef,
                true,
            )
        };
        dispatch_set_value(
            autosubmit,
            pid,
            move || (row_role, row_settable),
            move |document_key| async move {
                let result = focus_guard::with_focus_suppressed(
                    Some(pid),
                    prior_front,
                    "set_value.AXValue",
                    || async move {
                        latency::spawn_action_blocking(move || {
                            let lease = worker_lease;
                            let mut token_key_scope = token_key_scope;
                            let key_scope = if token_key_scope.is_some() {
                                None
                            } else {
                                take_key_window(pid, window_id, &plan)?
                            };
                            let outcome = set_value_blocking_with_document(
                                element_guard.as_ptr(),
                                element_index,
                                pid,
                                window_id,
                                &value,
                                plan,
                                token_focus,
                                document_key,
                            );
                            if let Some(held) = token_key_scope.take() {
                                if matches!(&outcome, Ok(o) if !o.not_applied) {
                                    let _ = held.complete_ok();
                                }
                            }
                            drop(key_scope);
                            drop(lease);
                            Ok(outcome)
                        })
                        .await
                    },
                )
                .await;
                let result = match result {
                    Ok(Err(refusal)) => {
                        drop(settle_guard);
                        return (refusal, false, false, false);
                    }
                    Ok(Ok(outcome)) => Ok(outcome),
                    Err(error) => Err(error),
                };
                let changes = match &result {
                    Ok(Ok(outcome))
                        if !ax_echo_surface
                            && outcome.verified == Some(true)
                            && !outcome.maybe_landed
                            && !outcome.verification_withheld =>
                    {
                        snapshot
                            .detect_async_until(watch_field_settle(
                                settle_guard,
                                outcome.value.clone(),
                            ))
                            .await
                    }
                    _ => {
                        drop(settle_guard);
                        snapshot.detect_async().await
                    }
                };
                let write_not_applied = matches!(&result, Ok(Ok(outcome)) if outcome.not_applied);
                let maybe_landed = matches!(&result, Ok(Ok(outcome)) if outcome.maybe_landed);
                let verification_withheld =
                    matches!(&result, Ok(Ok(outcome)) if outcome.verification_withheld);
                let result = set_value_tool_result(
                    result.map_err(|error| error.to_string()),
                    ax_echo_surface,
                    changes.result_suffix(),
                    pid,
                    element_index,
                );
                (
                    result,
                    write_not_applied,
                    maybe_landed,
                    verification_withheld,
                )
            },
            document_key,
            |_, key| async move {
                super::set_value_autosubmit::post_return(
                    _mutation_lease,
                    window_id,
                    post_guard,
                    key,
                )
                .await
            },
        )
        .await
    }
}

fn selectable_row_refusal(
    role: Option<&str>,
    settable: crate::ax::write_outcome::Settable,
) -> Option<ToolResult> {
    if matches!(role, Some("AXRow" | "AXCell"))
        && settable != crate::ax::write_outcome::Settable::Yes
    {
        Some(super::not_editable::not_editable_result(
            "the target row or cell does not have a writable AXValue; no text or keys were sent."
                .into(),
            super::not_editable::FocusDispatch::None,
        ))
    } else {
        None
    }
}

async fn dispatch_set_value<W, WF, D, R, RF>(
    autosubmit: bool,
    pid: i32,
    classify: impl FnOnce() -> (Option<String>, crate::ax::write_outcome::Settable),
    write: W,
    document_key: D,
    return_key: R,
) -> ToolResult
where
    W: FnOnce(D) -> WF,
    WF: std::future::Future<Output = (ToolResult, bool, bool, bool)>,
    R: FnOnce(i32, &'static str) -> RF,
    RF: std::future::Future<Output = Result<bool, String>>,
{
    let (role, settable) = classify();
    if let Some(refusal) = selectable_row_refusal(role.as_deref(), settable) {
        return refusal;
    }
    let (result, write_not_applied, maybe_landed, verification_withheld) =
        write(document_key).await;
    super::set_value_autosubmit::finish(
        autosubmit,
        pid,
        result,
        write_not_applied,
        maybe_landed,
        verification_withheld,
        return_key,
    )
    .await
}

/// The tool result for a finished set_value write.
#[derive(Debug, thiserror::Error)]
#[error("{0}", crate::input::skylight::KEY_POST_SPI_UNAVAILABLE)]
struct PostSpiUnavailable;

fn set_value_tool_result(
    result: Result<anyhow::Result<SetValueOutcome>, String>,
    ax_echo_surface: bool,
    suffix: String,
    pid: i32,
    element_index: usize,
) -> ToolResult {
    set_value_tool_result_with_toolkit(result, ax_echo_surface, suffix, element_index, || {
        crate::input::pointer_toolkit::detect(pid)
            == Some(crate::input::pointer_toolkit::PointerReadingToolkit::Vcl)
    })
}

fn set_value_tool_result_with_toolkit(
    result: Result<anyhow::Result<SetValueOutcome>, String>,
    ax_echo_surface: bool,
    suffix: String,
    element_index: usize,
    is_vcl: impl FnOnce() -> bool,
) -> ToolResult {
    match result {
        Ok(Ok(outcome)) if outcome.not_applied && !ax_echo_surface => {
            let mut result = not_applied_result(element_index, is_vcl());
            // The first text block is the published summary.
            if let Some(cua_driver_core::protocol::Content::Text { text, .. }) =
                result.content.first_mut()
            {
                text.push_str(&suffix);
            }
            result
        }
        Ok(Ok(mut outcome)) => {
            apply_surface_trust(&mut outcome, ax_echo_surface);
            apply_verification_label(&mut outcome);
            let committed = outcome.committed;
            let mut msg = outcome.detail;
            msg.push_str(&suffix);
            let verified = outcome.verified.unwrap_or(false);
            let mut structured = serde_json::json!({
                "path": outcome.path,
                "verified": verified,
                "effect": if verified { "confirmed" } else { "unverifiable" },
            });
            if let Some(edited) = outcome.document_edited {
                structured["document_key_edit_sent"] = serde_json::json!(edited);
            }
            if let Some(committed) = committed {
                structured["committed"] = serde_json::json!(committed.as_wire());
            }
            if let Some(delivered) = outcome.delivered {
                structured["delivered_chars"] = serde_json::json!(delivered);
            }
            if ax_echo_surface {
                structured["escalation"] = serde_json::json!({
                    "recommended": "px",
                    "reason": "AXValue read-back is not trusted for web content. Verify \
                               through the renderer; use browser page tools for a tab or \
                               manipulate the control through its pixel action."
                });
            }
            ToolResult::text(msg).with_structured(structured)
        }
        Ok(Err(e)) if e.is::<PostSpiUnavailable>() => {
            super::pre_dispatch_refusal(super::WINDOW_NOT_KEY, format!("{e}.{suffix}"))
        }
        Ok(Err(e)) => {
            if let Some(popup) = e.downcast_ref::<popup_ownership::PopupError>() {
                popup_ownership::tool_result(&popup.0, &suffix, ax_echo_surface)
            } else if let Some(write) = e.downcast_ref::<ValueWriteError>() {
                let effect = if write.chain.no_input() {
                    "refused"
                } else {
                    "unverifiable"
                };
                let mut result = ToolResult::error(format!("set_value failed: {e}.{suffix}"))
                    .with_structured(serde_json::json!({
                        "path": "ax", "effect": effect, "verified": false,
                    }));
                if let Some(disposition) = write
                    .chain
                    .error_disposition(Postcondition::Indeterminate, false)
                {
                    result = result.with_disposition(disposition);
                }
                result
            } else if let Some(scope) = e.downcast_ref::<KeyScopeFailure>() {
                let (effect, disposition) = if scope.prior == PriorInput::None {
                    (
                        "refused",
                        cua_driver_contract::ErrorDisposition::NOT_DELIVERED,
                    )
                } else {
                    (
                        "unverifiable",
                        cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP,
                    )
                };
                ToolResult::error(format!("set_value failed: {e}.{suffix}"))
                    .with_structured(
                        serde_json::json!({ "path": "ax", "effect": effect, "verified": false }),
                    )
                    .with_disposition(disposition)
            } else {
                ToolResult::error(format!("set_value failed: {e}.{suffix}"))
            }
        }
        Err(e) => ToolResult::error(format!("Task error: {e}.{suffix}")),
    }
}

// ── A text field in a minimized window (400-F1 wp2) ─────────────────────────

/// Restore the minimized window, apply the TOKEN rule and the write on the
/// visible window, then minimize it again. Everything runs in one task that
/// owns the lease: a cancelled caller cannot release it, or skip the
/// re-minimize, while the write is still in flight.
async fn minimized_set_value(
    lease: super::BackgroundMutationLease,
    element_guard: crate::ax::snapshot::RetainedElement,
    element_index: usize,
    pid: i32,
    window_id: u32,
    value: String,
) -> ToolResult {
    use minimized_restore::{AxMinimizeOps, MinimizedRestore, RestoreReport};
    let task = crate::input::worker_context::spawn_async(async move {
        let _lease = lease;
        let Some(ops) = latency::spawn_action_blocking(move || AxMinimizeOps::of(pid, window_id))
            .await
            .ok()
            .flatten()
        else {
            return super::pre_dispatch_refusal(
                cua_driver_core::background_input::refusal_codes::MINIMIZED_OR_HIDDEN,
                format!("window {window_id} is minimized and could not be resolved to restore it; AXValue was not written."),
            );
        };
        let begun = latency::spawn_action_blocking(move || {
            let mut restore = MinimizedRestore::new(ops);
            let begun = restore.begin(|| std::thread::sleep(std::time::Duration::from_millis(25)));
            (restore, begun)
        })
        .await;
        let (restore, begun) = match begun {
            Ok(pair) => pair,
            Err(error) => {
                return restore_task_failure(format!(
                    "set_value: restoring the minimized window failed ({error}); it may be left \
                     restored. AXValue was not written."
                ))
            }
        };
        let finish = |restore: MinimizedRestore<AxMinimizeOps>| async move {
            latency::spawn_action_blocking(move || restore.finish_with_input())
                .await
                .unwrap_or((
                    RestoreReport::ReminimizeNotConfirmed(None),
                    PriorInput::MayHaveDelivered,
                ))
        };
        let with_note =
            |result: ToolResult, report: RestoreReport| attach_restore_cleanup(result, report, "");
        if let Err(reason) = begun {
            let (report, prior) = finish(restore).await;
            return with_note(
                account_prior_restore(
                    super::pre_dispatch_refusal(
                        cua_driver_core::background_input::refusal_codes::MINIMIZED_OR_HIDDEN,
                        format!(
                        "window {window_id} is minimized and {reason}; AXValue was not written."
                    ),
                    ),
                    prior,
                ),
                report,
            );
        }
        // The window is visible now: prove it again as an exact, visible
        // keyboard target, and hold it as the app's key window before anything (the TOKEN rule's focus
        // attempt included) touches it.
        let gate_guard = element_guard.clone();
        let regated = latency::spawn_action_blocking(move || {
            use cua_driver_core::background_input::{
                decide_background_input, BackgroundAction, BackgroundInputDecision,
                ExactWindowTarget,
            };
            let facts = crate::ax::exact_target::gather_background_facts(
                pid,
                window_id,
                Some(gate_guard.as_ptr()),
            );
            let refusal = match decide_background_input(
                ExactWindowTarget { pid, window_id },
                &facts,
                BackgroundAction::ExactWindowKeysFocused,
            ) {
                BackgroundInputDecision::Refuse(refusal) => Some((refusal.code, refusal.reason)),
                // The gate accepts any readable visibility for focused keys;
                // a restored window must read visible in a visible app.
                BackgroundInputDecision::Execute { .. }
                    if !(facts.target_minimized == Some(false)
                        && facts.app_hidden == Some(false)) =>
                {
                    Some((
                        cua_driver_core::background_input::refusal_codes::MINIMIZED_OR_HIDDEN,
                        "it does not read as visible in a visible app".to_owned(),
                    ))
                }
                BackgroundInputDecision::Execute { .. } => None,
            };
            if let Some(refusal) = refusal {
                return (restore, Err(refusal));
            }
            let scope = crate::input::skylight::enter_exact_window_key_inline(
                pid as libc::pid_t,
                window_id,
            )
            .map_err(|reason| (super::WINDOW_NOT_KEY, reason));
            (restore, scope)
        })
        .await;
        let (restore, scope) = match regated {
            Ok((restore, Ok(scope))) => (restore, scope),
            Ok((restore, Err((code, reason)))) => {
                let (report, prior) = finish(restore).await;
                return with_note(
                    account_prior_restore(super::pre_dispatch_refusal(
                        code,
                        format!(
                            "window {window_id} was restored, but {reason}; AXValue was not written."
                        ),
                    ), prior),
                    report,
                );
            }
            Err(error) => {
                return restore_task_failure(format!(
                    "set_value: re-checking the restored window failed ({error}); it may be left \
                     restored. AXValue was not written."
                ))
            }
        };
        let element_ptr = element_guard.as_ptr();
        // Focus the field here, then judge its editability read-only (this
        // route does not call the TOKEN helper, which may write focus again).
        let focus_guard = element_guard.clone();
        let focused = latency::spawn_action_blocking(move || {
            let ptr = focus_guard.as_ptr();
            let already =
                unsafe { crate::ax::bindings::copy_bool_attr(ptr as AXUIElementRef, "AXFocused") }
                    == Some(true);
            if !already {
                let settable = unsafe { query_settable(ptr as AXUIElementRef, "AXFocused") };
                let error = crate::input::ax_actions::focus_element_raw(ptr);
                let outcome =
                    native_write_outcome(NativeWriteKind::SetAttribute, true, &settable, error);
                if outcome != WriteOutcome::Delivered {
                    return RestoredFocus::WriteFailed { error, outcome };
                }
            }
            let holds_focus =
                unsafe { crate::ax::bindings::copy_bool_attr(ptr as AXUIElementRef, "AXFocused") }
                    == Some(true)
                    && crate::input::ax_actions::is_element_focused(pid, ptr);
            if !holds_focus {
                return RestoredFocus::NotFocused {
                    focus_written: !already,
                };
            }
            if unsafe { super::not_editable::sync_focused_cell_allows(pid, Some(window_id)) } {
                RestoredFocus::Editable
            } else {
                RestoredFocus::NotEditable {
                    focus_written: !already,
                }
            }
        })
        .await
        .unwrap_or(RestoredFocus::NotFocused {
            focus_written: true,
        });
        let token_refusal = match focused {
            RestoredFocus::Editable => None,
            RestoredFocus::WriteFailed { error, outcome } => {
                Some(super::not_editable::focus_write_refusal(
                    outcome,
                    error,
                    PriorInput::MayHaveDelivered,
                ))
            }
            // A focus write was sent: the receipts say so.
            RestoredFocus::NotFocused { focus_written } => {
                Some(super::not_editable::not_editable_result(
                    format!(
                    "the field in restored window {window_id} did not read back as focused after \
                     the focus attempt; AXValue was not written."
                ),
                    if focus_written {
                        super::not_editable::FocusDispatch::Indeterminate
                    } else {
                        super::not_editable::FocusDispatch::None
                    },
                ))
            }
            // focus_element hides AX errors: a write this route made is
            // possibly delivered, never proven.
            RestoredFocus::NotEditable { focus_written } => {
                Some(super::not_editable::not_editable_result(
                    "the target element is not being edited; AXValue was not written.".to_owned(),
                    if focus_written {
                        super::not_editable::FocusDispatch::Indeterminate
                    } else {
                        super::not_editable::FocusDispatch::None
                    },
                ))
            }
        };
        if let Some(refusal) = token_refusal {
            let entry = scope.entry();
            let hand_back = latency::spawn_action_blocking(move || scope.finish())
                .await
                .unwrap_or(crate::input::skylight::HandBack::NotConfirmed);
            let (report, prior) = finish(restore).await;
            let disclosure = crate::input::skylight::scope_disclosure(entry, Some(hand_back));
            return attach_restore_cleanup(
                account_prior_restore(refusal, prior),
                report,
                &disclosure,
            );
        }
        let ax_echo_surface = super::type_text::target_in_web_area(
            pid,
            Some((element_ptr, Some(element_index))),
            Some(window_id),
        );
        let write_guard = element_guard.clone();
        let written = latency::spawn_action_blocking(move || {
            // The scope moved in after the restore guard, so a panic hands
            // key back before the window is minimized again.
            let scope = scope;
            let result = set_value_blocking_with(
                write_guard.as_ptr(),
                element_index,
                pid,
                window_id,
                &value,
                true,
            );
            let entry = scope.entry();
            let hand_back = scope.finish();
            let disclosure = crate::input::skylight::scope_disclosure(entry, Some(hand_back));
            (restore, result, disclosure)
        })
        .await;
        let (restore, result, disclosure) = match written {
            Ok(pair) => pair,
            Err(error) => {
                return restore_task_failure(format!(
                    "set_value: the write task failed ({error}); it may have written, and the \
                     window may be left restored. Read the field before repeating it."
                ))
            }
        };
        if let Some(changed) = result
            .as_ref()
            .err()
            .and_then(|error| error.downcast_ref::<RestoredRoleChanged>())
        {
            let refusal = super::not_editable::not_editable_result(
                format!("{changed}; AXValue was not written."),
                super::not_editable::FocusDispatch::Indeterminate,
            );
            let (report, prior) = finish(restore).await;
            return attach_restore_cleanup(
                account_prior_restore(refusal, prior),
                report,
                &disclosure,
            );
        }
        let (report, prior) = finish(restore).await;
        let suffix = [disclosure.clone(), report.describe()]
            .into_iter()
            .filter(|note| !note.is_empty())
            .map(|note| format!(" {note}"))
            .collect::<String>();
        let result = set_value_tool_result(Ok(result), ax_echo_surface, suffix, pid, element_index);
        attach_restore_cleanup(account_prior_restore(result, prior), report, &disclosure)
    });
    task.await.unwrap_or_else(|error| {
        restore_task_failure(format!(
            "set_value: the minimized-window task failed ({error}); it may have written, and the \
             window may be left restored. Read the field before repeating it."
        ))
    })
}

/// A restored-window task that failed: the window may be left restored and
/// the write may have happened; the whole text is structured too.
fn restore_task_failure(message: String) -> ToolResult {
    ToolResult::error(message.clone())
        .with_structured(serde_json::json!({
            "effect": "unverifiable",
            "restore_cleanup": "unknown",
            "message": message,
        }))
        .with_disposition(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP)
}

fn account_prior_restore(mut result: ToolResult, prior: PriorInput) -> ToolResult {
    if prior != PriorInput::MayHaveDelivered || result.is_error != Some(true) {
        return result;
    }
    let Some(serde_json::Value::Object(fields)) = result.structured_content.as_mut() else {
        return result;
    };
    if fields.get("effect").and_then(serde_json::Value::as_str) == Some("refused")
        || result.disposition == Some(cua_driver_contract::ErrorDisposition::NOT_DELIVERED)
    {
        fields.insert("effect".into(), serde_json::json!("unverifiable"));
        fields.remove("dispatched");
        result.disposition = Some(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP);
        if let Some(cua_driver_core::protocol::Content::Text { text, .. }) =
            result.content.first_mut()
        {
            text.push_str(" The window restore or cleanup may have changed state; inspect it before retrying.");
        }
    }
    result
}

/// Every result of a temporary restore says what became of the window: in
/// text (once) and as structured `restore_cleanup`.
fn attach_restore_cleanup(
    mut result: ToolResult,
    report: minimized_restore::RestoreReport,
    disclosure: &str,
) -> ToolResult {
    let note = [disclosure.to_owned(), report.describe()]
        .into_iter()
        .filter(|note| !note.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let already = result.content.iter().any(|content| {
        matches!(content, cua_driver_core::protocol::Content::Text { text, .. } if text.contains(&report.describe()))
    });
    if !note.is_empty() && !already {
        // The first text block is the published summary.
        match result.content.iter_mut().find_map(|content| match content {
            cua_driver_core::protocol::Content::Text { text, .. } => Some(text),
            _ => None,
        }) {
            Some(text) => {
                text.push(' ');
                text.push_str(&note);
            }
            None => result
                .content
                .push(cua_driver_core::protocol::Content::text(note.clone())),
        }
    }
    if !matches!(
        result.structured_content,
        Some(serde_json::Value::Object(_))
    ) {
        result.structured_content = Some(serde_json::json!({}));
    }
    if let Some(serde_json::Value::Object(fields)) = result.structured_content.as_mut() {
        fields.insert("restore_cleanup".into(), serde_json::json!(report.code()));
        // Error results are not projected into a summary: carry the
        // disclosure as a structured field too.
        if !note.is_empty() {
            fields.insert("restore_note".into(), serde_json::json!(note));
        }
    }
    carry_message(result)
}

/// Error results are not projected into a summary: put their whole text
/// (the cause, partial-write warnings, scope disclosure) in a structured
/// `message` when none is there yet.
fn carry_message(mut result: ToolResult) -> ToolResult {
    let text: Vec<&str> = result
        .content
        .iter()
        .filter_map(|content| match content {
            cua_driver_core::protocol::Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let text = text.join(" ");
    if let Some(serde_json::Value::Object(fields)) = result.structured_content.as_mut() {
        if !text.is_empty() && !fields.contains_key("message") {
            fields.insert("message".into(), serde_json::json!(text));
        }
    }
    result
}

/// Whether the element's window is a document (has an AXDocument).
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef`.
/// `false` only when the window reads back without one; unreadable counts
/// as a document (the save warning is the safe report).
unsafe fn window_has_document(element: AXUIElementRef) -> bool {
    let Some(window) = crate::ax::bindings::copy_element_attr(element, "AXWindow") else {
        return true;
    };
    let attr = core_foundation::string::CFString::new("AXDocument");
    let mut value: core_foundation::base::CFTypeRef = std::ptr::null();
    let err = crate::ax::bindings::AXUIElementCopyAttributeValue(
        window,
        core_foundation::base::TCFType::as_concrete_TypeRef(&attr),
        &mut value,
    );
    if !value.is_null() {
        CFRelease(value);
    }
    CFRelease(window as _);
    // kAXErrorNoValue / kAXErrorAttributeUnsupported: read back without one.
    !matches!(err, -25212 | -25205)
}

/// The restored-window route's own focus step.
enum RestoredFocus {
    Editable,
    WriteFailed { error: i32, outcome: WriteOutcome },
    NotFocused { focus_written: bool },
    NotEditable { focus_written: bool },
}

// ── LibreOffice Calc cells ───────────────────────────────────────────────────

#[cfg(test)]
fn calc_cell_record(verified: bool) -> cua_driver_core::action_record::ActionExecutionRecord {
    use cua_driver_core::action_record::{
        ActionEffect, ActionEvidence, ActionExecutionRecord, ActionTransport, ActualDelivery,
        EvidenceKind, RequestedDelivery,
    };
    let effect = if verified {
        ActionEffect::Confirmed
    } else {
        ActionEffect::Unverifiable
    };
    let mut record = ActionExecutionRecord::builder(
        effect,
        ActionTransport::MacosCgEventPid,
        RequestedDelivery::Background,
    )
    .actual_delivery(ActualDelivery::Background);
    if verified {
        record = record.evidence(ActionEvidence {
            kind: EvidenceKind::AccessibilityReadback,
            detail: "the Name Box shows the address and the cell reads the value".into(),
        });
    }
    record.build().expect("calc cell record is valid")
}

// ── File name cells ──────────────────────────────────────────────────────────

const FILE_NAME_NEEDS_RENAME: &str = "file_name_needs_rename";

/// Whether `element` is a file's name as a list shows it (Finder's list and
/// icon views): a text field that names a file and is not being edited.
/// Finder's inline rename editor is focused, so it stays writable.
pub(super) unsafe fn file_name_cell(element: AXUIElementRef) -> bool {
    copy_string_attr(element, "AXRole").as_deref() == Some("AXTextField")
        && is_file_name_cell(
            copy_string_attr(element, "AXFilename").as_deref(),
            copy_url_attr(element).as_deref(),
            copy_bool_attr(element, "AXFocused"),
        )
}

fn is_file_name_cell(filename: Option<&str>, url: Option<&str>, focused: Option<bool>) -> bool {
    filename.is_some_and(|name| !name.is_empty())
        && url.is_some_and(|url| url.starts_with("file://"))
        && focused != Some(true)
}

/// Whether `element` is the Name & Extension field of Finder's Get Info
/// window. It names no file through AXFilename or AXURL, so `file_name_cell`
/// misses it, yet an AXValue write there renames nothing either.
unsafe fn get_info_name_field(pid: i32, element: AXUIElementRef) -> bool {
    is_get_info_name_field(
        crate::apps::bundle_id_for_pid(pid).as_deref(),
        copy_string_attr(element, "AXRole").as_deref(),
        copy_string_attr(element, "AXIdentifier").as_deref(),
        copy_bool_attr(element, "AXFocused"),
    )
}

fn is_get_info_name_field(
    bundle_id: Option<&str>,
    role: Option<&str>,
    identifier: Option<&str>,
    focused: Option<bool>,
) -> bool {
    bundle_id == Some("com.apple.finder")
        && role == Some("AXTextField")
        && identifier == Some("Name")
        && focused != Some(true)
}

/// What a write to a file-name element turns into.
enum NameTarget {
    /// A Finder item at this path: rename it through Finder.
    FinderItem(std::path::PathBuf),
    /// Refuse with this route.
    Refuse(&'static str),
}

/// A rename read back from disk: the new name is listed, the old one gone.
fn rename_record() -> cua_driver_core::action_record::ActionExecutionRecord {
    use cua_driver_core::action_record::{
        ActionEffect, ActionEvidence, ActionExecutionRecord, ActionTransport, ActualDelivery,
        EvidenceKind, RequestedDelivery,
    };
    ActionExecutionRecord::builder(
        ActionEffect::Confirmed,
        ActionTransport::MacosAppleEvent,
        RequestedDelivery::Background,
    )
    .actual_delivery(ActualDelivery::Background)
    .evidence(ActionEvidence {
        kind: EvidenceKind::ValueReadback,
        detail: "The folder on disk lists the new name and not the old one".into(),
    })
    .build()
    .expect("rename record is valid")
}

fn finder_rename_result(
    pid: i32,
    window_id: u32,
    path: &std::path::Path,
    new_name: &str,
    renamed: Result<
        Result<std::path::PathBuf, crate::apple_events::ScriptRefusal>,
        tokio::task::JoinError,
    >,
) -> ToolResult {
    let old_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    match renamed {
        Ok(Ok(new_path)) => ToolResult::text(format!(
            "✅ Renamed \"{old_name}\" to \"{new_name}\" through Finder's scripting interface, \
             with Finder left in the background (not activated). Verified on disk: {} exists \
             and the old name is gone. Take a fresh get_window_state before addressing the \
             item again.",
            new_path.display()
        ))
        .with_structured(serde_json::json!({
            "path": "apple_events",
            "verified": true,
            "effect": "confirmed",
            "renamed_from": path.display().to_string(),
            "renamed_to": new_path.display().to_string(),
        }))
        .with_action_record(rename_record()),
        Ok(Err(refusal)) => {
            let code = if refusal.code == "automation_consent_required" {
                refusal.code
            } else {
                FILE_NAME_NEEDS_RENAME
            };
            ToolResult::error(format!(
                "set_value refused ({code}): renaming \"{old_name}\" through \
             Finder did not complete ({}: {}). The file keeps its name; nothing else was sent.",
                refusal.code, refusal.reason
            ))
            .with_structured(serde_json::json!({
                "code": code,
                "effect": "refused",
                "path": "apple_events",
                "pid": pid,
                "window_id": window_id,
                "reason": refusal.reason,
                "cause": refusal.code,
            }))
        }
        Err(error) => ToolResult::error(format!("set_value rename task failed: {error}")),
    }
}

const LIST_RENAME_ROUTE: &str = "This is a file's name as the list shows it. Writing its AXValue \
    changes only what the list shows, never the file, so nothing was written. To rename the \
    file: click this element to select the item, then with Finder frontmost send press_key \
    return, hotkey cmd+a (Finder selects the name without its extension), type_text the full \
    new name, and press_key return, each with scope:\"desktop\". Then check the new name in a \
    fresh get_window_state.";

const GET_INFO_RENAME_ROUTE: &str = "This is the Name & Extension field of Finder's Get Info \
    window. Writing its AXValue changes only what the field shows, never the file, so nothing \
    was written. To rename the file in the background, call set_value with the new name on the \
    file's name cell in a Finder window that lists it. Otherwise take a fresh get_window_state \
    of this window and click the field's centre in its screenshot pixels (pass its capture_id), then hotkey cmd+a, type_text \
    the full new name with its extension, and press_key return, each with \
    delivery_mode:\"foreground\" on this window. A changed extension makes Finder ask for \
    confirmation in a dialog first. Then check the new name in a fresh listing of the folder; \
    this window's title changes with it.";

const ADDRESS_FIELD_NOT_SETTABLE: &str = "address_field_not_settable";

const ADDRESS_FIELD_ROUTE: &str = "This is Safari's address and search field. Safari takes an \
    AXValue write and reads it back, but the field keeps showing the page's address and nothing \
    is opened, so nothing was written. To open an address with Safari left in the background: \
    invoke_menu [\"File\", \"Open Location...\"] on this window (the field starts editing), \
    then type_text the address into the field's element_token from a fresh get_window_state, \
    then press_key return on this window. Check the window title or the field in a fresh \
    get_window_state. To read the page itself use the page tool (get_text, query_dom); act on \
    it through element actions from get_window_state.";

/// Safari's address and search field: an `AXValue` write is read back while
/// the field shows and keeps the page's address, and it never navigates.
fn is_safari_address_field(bundle_id: Option<&str>, identifier: Option<&str>) -> bool {
    bundle_id.is_some_and(|bundle| bundle.starts_with("com.apple.Safari"))
        && identifier == Some("WEB_BROWSER_ADDRESS_AND_SEARCH_FIELD")
}

fn address_field_refusal(pid: i32, window_id: u32) -> ToolResult {
    ToolResult::error(format!(
        "set_value refused ({ADDRESS_FIELD_NOT_SETTABLE}): {ADDRESS_FIELD_ROUTE}"
    ))
    .with_structured(serde_json::json!({
        "code": ADDRESS_FIELD_NOT_SETTABLE,
        "effect": "refused",
        "path": "ax",
        "pid": pid,
        "window_id": window_id,
        "reason": ADDRESS_FIELD_ROUTE,
    }))
}

fn file_name_needs_rename(pid: i32, window_id: u32, reason: &str) -> ToolResult {
    ToolResult::error(format!(
        "set_value refused ({FILE_NAME_NEEDS_RENAME}): {reason}"
    ))
    .with_structured(serde_json::json!({
        "code": FILE_NAME_NEEDS_RENAME,
        "effect": "refused",
        "path": "ax",
        "pid": pid,
        "window_id": window_id,
        "reason": reason,
    }))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum WritePlan {
    ValueOnly,
    ValueThenConfirm,
    ValueThenKey(&'static str),
    Retype(&'static str),
    Blocked(String),
    Unprovable(String),
}

/// Where a field lives, for the keystroke commit plans. Only a native app's
/// own field (AppKit, including SwiftUI's AppKit-backed fields) is retyped or
/// sent an end-of-edit key; this is the one commit path for text fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextFieldHost {
    /// Proven outside any web content: the ancestor walk reached the window
    /// without passing an `AXWebArea`.
    NativeApp,
    /// Any field of a web browser, its address bar included. The address bar
    /// sits outside the web area, so the walk alone would call it native, and
    /// typing there opens the suggestion list that Tab or Return can accept.
    Browser,
    /// Web content, or a field whose walk did not prove it is outside it.
    NotProvenNative,
}

fn text_field_host(
    browser: bool,
    web_area: super::type_text::WebAreaClassification,
) -> TextFieldHost {
    if browser {
        TextFieldHost::Browser
    } else if web_area == super::type_text::WebAreaClassification::NonWebContent {
        TextFieldHost::NativeApp
    } else {
        TextFieldHost::NotProvenNative
    }
}

/// Keep keystroke plans to a native app's own fields. Anywhere else the
/// value is written through `AXValue` alone, no key is sent, and the commit
/// is reported unproven.
fn keystrokes_for_host(plan: WritePlan, host: TextFieldHost) -> WritePlan {
    if !matches!(plan, WritePlan::ValueThenKey(_) | WritePlan::Retype(_)) {
        return plan;
    }
    match host {
        TextFieldHost::NativeApp => plan,
        TextFieldHost::Browser => WritePlan::Unprovable(
            "a browser's own field is written through AXValue alone, because typed keys or an \
             end-of-edit key there can open and accept a suggestion"
                .to_owned(),
        ),
        TextFieldHost::NotProvenNative => WritePlan::Unprovable(
            "the field was not proven to sit outside web content, so it is written through \
             AXValue alone"
                .to_owned(),
        ),
    }
}

const COMMIT_SETTLE: std::time::Duration = std::time::Duration::from_millis(120);

const FOCUS_SETTLE: std::time::Duration = std::time::Duration::from_millis(60);

pub(super) fn is_binding_target_role(role: &str, subrole: &str) -> bool {
    role == "AXTextField" && !matches!(subrole, "AXSearchField" | "AXSecureTextField")
}

fn is_typeable(value: &str) -> bool {
    !value.chars().any(char::is_control)
}

fn write_plan(role: &str, subrole: &str, advertised: &[String], value: &str) -> WritePlan {
    if role == "AXSecureTextField" || subrole == "AXSecureTextField" {
        return WritePlan::ValueOnly;
    }
    match role {
        "AXTextArea" => WritePlan::Blocked(
            "a multi-line AXTextArea has no end-of-edit gesture, so the app may never \
             register the write"
                .to_owned(),
        ),
        _ if is_binding_target_role(role, subrole) && is_typeable(value) => {
            WritePlan::Retype("tab")
        }
        "AXTextField" | "AXSecureTextField" | "AXSearchField" | "AXComboBox" | "AXDateField"
        | "AXTimeField" => {
            if advertised.iter().any(|action| action == "AXConfirm") {
                WritePlan::ValueThenConfirm
            } else if role == "AXSearchField" || subrole == "AXSearchField" {
                WritePlan::ValueThenKey("return")
            } else {
                WritePlan::ValueThenKey("tab")
            }
        }
        _ => WritePlan::ValueOnly,
    }
}

async fn resolve_write_plan(
    lease: &super::BackgroundMutationLease,
    window_id: u32,
    element_guard: crate::ax::snapshot::RetainedElement,
    value: &str,
    ax_echo_surface: bool,
    host: TextFieldHost,
) -> Result<WritePlan, ToolResult> {
    let element_ptr = element_guard.as_ptr();
    if ax_echo_surface {
        return Ok(WritePlan::Unprovable(
            "web content echoes an AXValue write through accessibility whether or not the page \
             took it"
                .to_owned(),
        ));
    }
    let Ok((role, subrole, advertised)) = latency::spawn_action_blocking(move || unsafe {
        let element = element_guard.as_ptr() as AXUIElementRef;
        (
            copy_string_attr(element, "AXRole").unwrap_or_default(),
            copy_string_attr(element, "AXSubrole").unwrap_or_default(),
            copy_action_names(element),
        )
    })
    .await
    else {
        return Ok(WritePlan::Blocked(
            "the element stopped answering AX reads before the write".to_owned(),
        ));
    };
    let plan = keystrokes_for_host(write_plan(&role, &subrole, &advertised, value), host);
    if !matches!(plan, WritePlan::ValueThenKey(_) | WritePlan::Retype(_)) {
        return Ok(plan);
    }
    let Err(refusal) = lease
        .gate_again(
            window_id,
            Some(element_ptr),
            super::window_keyboard_action(
                cua_driver_core::background_input::BackgroundAction::GenericKey,
            ),
        )
        .await
    else {
        return Ok(plan);
    };
    let Some(fallback) = refused_keystroke_plan(&plan, &advertised) else {
        return Err(refusal);
    };
    // The fallback is an AX action, gated last as its own route: a refusal
    // that holds for both routes (target lost, screen locked) stands.
    lease
        .gate_again(
            window_id,
            Some(element_ptr),
            cua_driver_core::background_input::BackgroundAction::AxSemantic,
        )
        .await?;
    Ok(fallback)
}

/// Make `window_id` the app's key window for a keystroke plan, held until the
/// returned scope drops; a window that cannot be made key refuses the write.
fn take_key_window(
    pid: i32,
    window_id: u32,
    plan: &WritePlan,
) -> Result<Option<crate::input::skylight::WindowKeyScope>, ToolResult> {
    if !matches!(plan, WritePlan::ValueThenKey(_) | WritePlan::Retype(_)) {
        return Ok(None);
    }
    super::key_scope_or_refusal(pid, window_id)
}

/// The write to make when the keystroke gate refused `plan`, or `None` when
/// the refusal stands and nothing may be written.
fn refused_keystroke_plan(plan: &WritePlan, advertised: &[String]) -> Option<WritePlan> {
    let confirms = advertised.iter().any(|action| action == "AXConfirm");
    (matches!(plan, WritePlan::Retype(_)) && confirms).then_some(WritePlan::ValueThenConfirm)
}

/// Focus `element_ptr` and confirm it holds keyboard focus, re-applying once:
/// AppKit can clobber an accepted `AXFocused` write with the window's
/// remembered first responder.
fn take_keyboard_focus(pid: i32, element_ptr: usize) -> bool {
    for _ in 0..2 {
        let _ = crate::input::ax_actions::focus_element(element_ptr);
        std::thread::sleep(FOCUS_SETTLE);
        if crate::input::ax_actions::is_element_focused(pid, element_ptr) {
            return true;
        }
    }
    false
}

/// True only when the app's focused element is readable and is another
/// element, so the edit session on `element_ptr` is known to have ended.
fn focus_moved_off(pid: i32, element_ptr: usize) -> bool {
    unsafe {
        let Some(focused) = crate::ax::bindings::focused_element_of_pid(pid) else {
            return false;
        };
        let same = CFEqual(focused as CFTypeRef, element_ptr as CFTypeRef) != 0;
        CFRelease(focused as CFTypeRef);
        !same
    }
}

/// How long one typed character may take to show in the field.
const KEY_CONFIRM_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

/// Whether the old text must be deleted before `value` is typed over it:
/// when the new value is empty, or when the field already reads as the first
/// character to be typed, so its read-back could not show that key landing.
fn needs_clear_first(current: &str, value: &str) -> bool {
    if current.is_empty() {
        return false;
    }
    let mut chars = value.chars();
    match chars.next() {
        None => true,
        Some(first) => current.chars().eq(std::iter::once(first)),
    }
}

/// Whether the field shows `expected` within [`KEY_CONFIRM_TIMEOUT`].
fn await_value(element: AXUIElementRef, expected: &str) -> bool {
    let deadline = std::time::Instant::now() + KEY_CONFIRM_TIMEOUT;
    loop {
        if unsafe { copy_string_attr(element, "AXValue") }.as_deref() == Some(expected) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// The first typed key never showed in the field, which still reads as it
/// did before typing: nothing went in. A field hosted out of the app's process
/// (an NSSavePanel's name field) never sees keys posted to the app's pid.
#[derive(Debug)]
struct NoKeyLanded;

impl std::fmt::Display for NoKeyLanded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "typed keys did not reach the field, so its value was written through AXValue alone",
        )
    }
}

impl std::error::Error for NoKeyLanded {}

/// Whether a first key that did not show left the field as it was before
/// typing, read again after one more confirmation window so a late key is
/// not mistaken for none.
fn first_key_never_landed(element: AXUIElementRef, baseline: &str) -> bool {
    std::thread::sleep(KEY_CONFIRM_TIMEOUT);
    unsafe { copy_string_attr(element, "AXValue") }.as_deref() == Some(baseline)
}

/// Type `value` into the focused, empty field one character at a time. Each
/// character goes out only while the field still takes the keys (checked
/// without refocusing) and only after the field shows everything typed before
/// it. Starting empty, each key changes the value, so a key the app has not
/// handled yet is never taken as delivered, and neither a field that
/// auto-advances nor a slow app can pass text to another control. Stops with
/// an error naming how much went out.
fn type_confirmed(
    pid: i32,
    element: AXUIElementRef,
    element_ptr: usize,
    window_id: u32,
    value: &str,
    baseline: &str,
) -> anyhow::Result<(bool, Option<usize>)> {
    let total = value.chars().count();
    let mut typed = String::with_capacity(value.len());
    for (sent, ch) in value.chars().enumerate() {
        if !keys_reach(pid, element_ptr, window_id) {
            anyhow::bail!(
                "the field stopped holding keyboard focus after {sent} of {total} character(s), \
                 so typing stopped; it may hold part of the text"
            );
        }
        let mut key = [0u8; 4];
        crate::input::keyboard::type_text_with_delay(pid, ch.encode_utf8(&mut key), 0)?;
        typed.push(ch);
        if !await_value(element, &typed) {
            if sent == 0 && first_key_never_landed(element, baseline) {
                return Err(NoKeyLanded.into());
            }
            anyhow::bail!(
                "the field did not show character {} of {total} in time, so typing stopped; it \
                 may hold part of the text",
                sent + 1
            );
        }
    }
    Ok((true, Some(total)))
}

/// Whether pid-routed keys would reach `element_ptr` now: it holds keyboard
/// focus and no sibling window of the app has taken it. Never refocuses.
fn keys_reach(pid: i32, element_ptr: usize, window_id: u32) -> bool {
    crate::input::ax_actions::element_has_keyboard_focus(pid, element_ptr)
        && !crate::input::skylight::sibling_window_focused(pid, window_id)
}

/// After a dispatched gesture and a settle, whether the field still holds
/// `requested`; `None` when its value could not be read.
fn settled_value_survived(
    element: AXUIElementRef,
    requested: &str,
    numeric: bool,
    dispatched: bool,
) -> Option<bool> {
    if !dispatched {
        return Some(false);
    }
    std::thread::sleep(COMMIT_SETTLE);
    let after = unsafe { copy_string_attr(element, "AXValue") }?;
    Some(value_equal(&after, requested, numeric))
}

fn commit_written_value(
    element: AXUIElementRef,
    pid: i32,
    window_id: u32,
    requested: &str,
    numeric: bool,
    plan: WritePlan,
) -> (Option<ActionCommit>, String) {
    match plan {
        WritePlan::ValueOnly => (None, String::new()),
        WritePlan::Blocked(reason) => (
            Some(ActionCommit::NotCommitted),
            format!(" Not committed: {reason}."),
        ),
        WritePlan::Unprovable(reason) => (
            Some(ActionCommit::Unproven),
            format!(" Commit unproven: {reason}."),
        ),
        WritePlan::Retype(_) => unreachable!("the retype route does not write AXValue"),
        WritePlan::ValueThenConfirm => {
            let dispatched = unsafe { perform_action(element, "AXConfirm") } == kAXErrorSuccess;
            let survived = settled_value_survived(element, requested, numeric, dispatched);
            judge_commit(dispatched, survived, false, "AXConfirm")
        }
        WritePlan::ValueThenKey(key) => {
            let focused = take_keyboard_focus(pid, element as usize)
                && keys_reach(pid, element as usize, window_id);
            let dispatched = focused && crate::input::keyboard::press_key(pid, key, &[]).is_ok();
            let survived = settled_value_survived(element, requested, numeric, dispatched);
            judge_commit(dispatched, survived, false, key)
        }
    }
}

fn judge_commit(
    dispatched: bool,
    survived: Option<bool>,
    typed_edit_ended: bool,
    gesture: &str,
) -> (Option<ActionCommit>, String) {
    if !dispatched {
        return (
            Some(ActionCommit::NotCommitted),
            format!(" Not committed: the {gesture} commit gesture could not be dispatched."),
        );
    }
    let Some(survived) = survived else {
        return (
            Some(ActionCommit::Unproven),
            format!(
                " Commit unproven: the field's value could not be read after {gesture}, so \
                 whether it kept the value is unknown."
            ),
        );
    };
    if !survived {
        return (
            Some(ActionCommit::NotCommitted),
            " Not committed: the value did not survive the app's end-of-edit, so the app \
             still holds its own value."
                .to_owned(),
        );
    }
    if typed_edit_ended {
        return (
            Some(ActionCommit::Committed),
            format!(
                " Committed via {gesture}: the typed edit session ended with this value in \
                 place."
            ),
        );
    }
    (
        Some(ActionCommit::Unproven),
        format!(
            " Commit unproven: the value survived {gesture}, but the app's own model was not \
             observed — an accessibility read-back is echoed by a bound control whether or not \
             the app took the value. Check the app's own output."
        ),
    )
}

// ── Blocking implementation (runs on spawn_blocking thread) ─────────────────

/// Outcome of a `set_value` write.
///
/// `verified` is `None` for paths that do not perform a value read-back (the
/// AXPopUpButton path drives menu items rather than writing AXValue), and
/// `Some(false)` when a read-back ran but could not confirm the write. A
/// successful `AXUIElementSetAttributeValue` return code is not by itself
/// evidence that the value landed: web content behind an AXWebArea accepts the
/// write and echoes it back through AXValue while the renderer never observes
/// it — the same trap `type_text` already documents.
struct SetValueOutcome {
    detail: String,
    /// The field's value as read back after the write, when readable.
    value: Option<String>,
    verified: Option<bool>,
    /// `Some(false)` when the element already held the requested value, so the
    /// write was a no-op. Lets callers distinguish "idempotent" from "applied".
    changed: Option<bool>,
    /// The read-back still showed the old value after a short settle: the app
    /// took the accessibility write but did not apply it.
    not_applied: bool,
    /// The document's edited mark after the write; `None` outside a
    /// document or when the value did not move.
    document_edited: Option<bool>,
    maybe_landed: bool,
    verification_withheld: bool,
    committed: Option<ActionCommit>,
    path: &'static str,
    delivered: Option<usize>,
}

fn apply_surface_trust(outcome: &mut SetValueOutcome, ax_echo_surface: bool) {
    if ax_echo_surface && outcome.verified == Some(true) {
        outcome.verified = Some(false);
        outcome.changed = None;
        outcome.detail.push_str(
            " AXValue read-back is not trusted for web content; verify the \
             renderer via screenshot or use the browser page tools.",
        );
    }
}

fn apply_verification_label(outcome: &mut SetValueOutcome) {
    if outcome.verified != Some(true) {
        for prefix in ["✅ Set", "✅ Typed", "✅ Cleared"] {
            if let Some(rest) = outcome.detail.strip_prefix(prefix) {
                outcome.detail = format!("📨 Sent (unverified){rest}");
                return;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn set_value_blocking_with_document(
    element_ptr: usize,
    element_index: usize,
    pid: i32,
    window_id: u32,
    value: &str,
    plan: WritePlan,
    token_focus: super::not_editable::FocusDispatch,
    mark: impl FnOnce() -> crate::document_edit::DocumentEdited,
) -> anyhow::Result<SetValueOutcome> {
    set_value_blocking_inner(
        element_ptr,
        element_index,
        pid,
        window_id,
        value,
        plan,
        WritePrologue {
            restored_window: false,
            prior: prior_for_focus(token_focus),
        },
        mark,
    )
}

fn set_value_blocking_with(
    element_ptr: usize,
    element_index: usize,
    pid: i32,
    window_id: u32,
    value: &str,
    restored_window: bool,
) -> anyhow::Result<SetValueOutcome> {
    set_value_blocking_inner(
        element_ptr,
        element_index,
        pid,
        window_id,
        value,
        WritePlan::ValueOnly,
        WritePrologue {
            restored_window,
            prior: PriorInput::MayHaveDelivered,
        },
        || unsafe {
            crate::document_edit::ensure_marked_after_ax_write(
                pid,
                element_ptr as AXUIElementRef,
                true,
            )
        },
    )
}

/// `restored_window`: the window was restored from the Dock for this write.
/// The caller holds the key scope and the temporary restore; the restore
/// waits for the scope's hand-back before minimizing the window again, and
/// only a text field is written on this route.
struct WritePrologue {
    restored_window: bool,
    prior: PriorInput,
}

#[allow(clippy::too_many_arguments)]
fn set_value_blocking_inner(
    element_ptr: usize,
    element_index: usize,
    pid: i32,
    window_id: u32,
    value: &str,
    plan: WritePlan,
    prologue: WritePrologue,
    mark: impl FnOnce() -> crate::document_edit::DocumentEdited,
) -> anyhow::Result<SetValueOutcome> {
    let WritePrologue {
        restored_window,
        mut prior,
    } = prologue;
    let element = element_ptr as AXUIElementRef;

    let role = unsafe { copy_string_attr(element, "AXRole") }.unwrap_or_default();

    // The restored-window route was chosen for a text field. Any other role
    // now (the popup branch below can post typeahead and dismiss keys) is
    // refused before anything is written: a key may not reach a window that
    // is minimized again after it (goat-si/cua-driver#125).
    if let Some(changed) = restored_role_refusal(restored_window, &role) {
        return Err(changed.into());
    }

    if role == "AXPopUpButton" {
        let element_title = unsafe { copy_string_attr(element, "AXTitle") }.unwrap_or_default();
        // Menu-item selection, not an AXValue write — no read-back to report.
        select_popup_option(
            element,
            element_index,
            pid,
            window_id,
            value,
            &element_title,
        )
        .map(|detail| SetValueOutcome {
            detail,
            value: None,
            verified: None,
            changed: None,
            not_applied: false,
            document_edited: None,
            maybe_landed: false,
            verification_withheld: false,
            committed: None,
            path: "ax",
            delivered: None,
        })
    } else if let WritePlan::Retype(end) = plan {
        match retype_blocking(
            element,
            element_ptr,
            element_index,
            pid,
            window_id,
            value,
            end,
            &role,
        ) {
            // Nothing was typed: write AXValue as for any other field.
            Err(error) if error.is::<NoKeyLanded>() => set_value_blocking_inner(
                element_ptr,
                element_index,
                pid,
                window_id,
                value,
                WritePlan::Unprovable(error.to_string()),
                WritePrologue {
                    restored_window,
                    prior,
                },
                mark,
            ),
            result => result,
        }
    } else {
        // A restored window's caller already holds an inline key scope for
        // the whole write and reports its hand-back.
        let _key_scope = if text_value_role_requires_exact_focus(&role) && restored_window {
            None
        } else if text_value_role_requires_exact_focus(&role) {
            Some(set_value_key_scope(pid, window_id, prior)?)
        } else {
            None
        };
        if let Some(scope) = &_key_scope {
            prior = prior_for_key_entry(prior, scope.entry());
        }
        if text_value_role_requires_exact_focus(&role) {
            // A restored window needs no focus write when the field already
            // holds focus.
            let needs_focus =
                !restored_window || unsafe { copy_bool_attr(element, "AXFocused") } != Some(true);
            let focus_chain = if needs_focus {
                let settable = unsafe { query_settable(element, "AXFocused") };
                let error = crate::input::ax_actions::focus_element_raw(element_ptr);
                let outcome =
                    native_write_outcome(NativeWriteKind::SetAttribute, true, &settable, error);
                let chain = ChainResult::from_recorded(vec![outcome], prior)
                    .expect("one focus write is a valid recorded chain");
                if outcome != WriteOutcome::Delivered {
                    return Err(ValueWriteError {
                        message: format!(
                            "AXFocused returned error {error}; AXValue was not written"
                        ),
                        chain,
                    }
                    .into());
                }
                prior = PriorInput::MayHaveDelivered;
                Some(chain)
            } else {
                None
            };
            let own_focus = unsafe { copy_bool_attr(element, "AXFocused") } == Some(true);
            let exact_window =
                super::type_text::element_in_requested_window(pid, window_id, element_ptr);
            let app_focus = crate::input::ax_actions::is_element_focused(pid, element_ptr);
            let key_window =
                super::type_text::focused_window_matches_element(pid, window_id, element_ptr);
            let focused = own_focus && exact_window && app_focus && key_window;
            if !focused {
                let chain = focus_chain.unwrap_or_else(|| {
                    ChainResult::from_recorded(
                        vec![native_write_outcome(
                            NativeWriteKind::SetAttribute,
                            false,
                            &Settable::Yes,
                            kAXErrorSuccess,
                        )],
                        prior,
                    )
                    .expect("uncalled focus is a valid recorded chain")
                });
                return Err(ValueWriteError {
                    message: format!("set_value target did not become the application's focused text element in the requested window (AXFocused={own_focus}, exact_window={exact_window}, app_focus={app_focus}, key_window={key_window}); AXValue was not written"),
                    chain,
                }.into());
            }
        }
        let subrole = unsafe { copy_string_attr(element, "AXSubrole") };
        let secure = is_secure_field(&role, subrole.as_deref());
        let actions = unsafe { copy_action_names(element) };
        let ctx = LadderContext {
            secure,
            role: &role,
            can_step: actions
                .iter()
                .any(|a| a == "AXIncrement" || a == "AXDecrement"),
        };
        let mut ops = LiveAxValueOps { element, pid };
        let mut outcome = write_value_ladder_with_prior(&mut ops, value, &ctx, prior);
        let blank_terminal = outcome.reached
            && !outcome.stepped
            && !secure
            && !outcome.verification_withheld
            && blank_ax_value_terminal(
                &crate::apps::bundle_id_for_pid(pid).unwrap_or_default(),
                outcome.before_value.as_deref(),
                outcome.value.as_deref(),
            );
        if blank_terminal {
            (outcome.verified, outcome.changed) =
                honest_verdict(outcome.verified, outcome.changed, true);
            outcome.not_applied = false;
        }
        let mut result = finish_ladder_with_mark(
            outcome,
            element,
            pid,
            element_index,
            &role,
            restored_window,
            mark,
        )?;
        if blank_terminal {
            result.detail = result.detail.replace(
                " Value is not readable through AX; could not confirm.",
                " The terminal shows no text through AX here; could not confirm.",
            );
        }
        if !result.not_applied
            && !result.verification_withheld
            && !matches!(plan, WritePlan::ValueOnly)
        {
            let numeric = value.trim().parse::<f64>().is_ok()
                && !secure
                && !text_value_role_requires_exact_focus(&role)
                && !crate::ax::editable::is_text_role(&role);
            let (committed, commit_detail) =
                commit_written_value(element, pid, window_id, value, numeric, plan);
            result.committed = committed;
            result.detail.push_str(&commit_detail);
        }
        Ok(result)
    }
}

fn prior_for_focus(focus: super::not_editable::FocusDispatch) -> PriorInput {
    match focus {
        super::not_editable::FocusDispatch::None => PriorInput::None,
        _ => PriorInput::MayHaveDelivered,
    }
}

fn prior_for_key_entry(prior: PriorInput, entry: crate::input::skylight::KeyEntry) -> PriorInput {
    if entry.records_posted > 0 || entry.records_uncertain || entry.ax_write {
        PriorInput::MayHaveDelivered
    } else {
        prior
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct KeyScopeFailure {
    message: String,
    prior: PriorInput,
}

fn set_value_key_scope(
    pid: i32,
    window_id: u32,
    prior: PriorInput,
) -> anyhow::Result<crate::input::skylight::WindowKeyScope> {
    use crate::input::skylight;
    if !skylight::is_available() || !skylight::is_focus_without_raise_available() {
        return Err(KeyScopeFailure {
            message: "set_value requires exact-window key priming before an editable text AXValue write, but that transport is unavailable".into(),
            prior,
        }.into());
    }
    skylight::enter_exact_window_key_inline_detailed(pid, window_id).map_err(|error| {
        let disclosure = skylight::scope_disclosure(error.entry, error.hand_back);
        KeyScopeFailure {
            message: format!("{} {disclosure}", error.reason),
            prior: prior_for_key_entry(prior, error.entry),
        }
        .into()
    })
}

trait AxValueOps {
    fn read_typed(&mut self) -> ValueRead;
    fn query_settable(&mut self) -> Settable;
    fn set_number(&mut self, value: f64) -> i32;
    fn set_string(&mut self, value: &str) -> i32;
    fn perform_step(&mut self, action: &str) -> i32;
    fn settle_pause(&mut self);
}

/// A terminal that commits `AXValue` writes to its pty (kitty) reads blank
/// while unfocused, so a blank read-back there proves nothing. Terminal.app
/// and iTerm2 drop such writes: their blank read-back stays not applied.
fn blank_ax_value_terminal(bundle_id: &str, before: Option<&str>, after: Option<&str>) -> bool {
    crate::terminal::commits_ax_value(bundle_id)
        && crate::terminal::read_back_is_blank(before, after)
}

/// A blank terminal read-back neither confirms nor denies the write.
fn honest_verdict(
    verified: Option<bool>,
    changed: Option<bool>,
    blank_terminal: bool,
) -> (Option<bool>, Option<bool>) {
    if blank_terminal {
        (None, None)
    } else {
        (verified, changed)
    }
}

struct LiveAxValueOps {
    element: AXUIElementRef,
    pid: i32,
}
impl AxValueOps for LiveAxValueOps {
    fn read_typed(&mut self) -> ValueRead {
        unsafe {
            crate::ax::enablement::flush_pending_web_updates_for_element(self.pid, self.element)
        };
        read_value_if_allowed(
            &mut crate::ax::label_reader::NativeLabelReader,
            self.element,
        )
    }
    fn query_settable(&mut self) -> Settable {
        unsafe { query_settable(self.element, "AXValue") }
    }
    fn set_number(&mut self, value: f64) -> i32 {
        unsafe { set_number_attr(self.element, "AXValue", value) }
    }
    fn set_string(&mut self, value: &str) -> i32 {
        unsafe { set_string_attr(self.element, "AXValue", value) }
    }
    fn perform_step(&mut self, action: &str) -> i32 {
        unsafe { perform_action(self.element, action) }
    }
    fn settle_pause(&mut self) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

struct LadderContext<'a> {
    secure: bool,
    can_step: bool,
    role: &'a str,
}
#[derive(Debug)]
struct LadderOutcome {
    value: Option<String>,
    verified: Option<bool>,
    changed: Option<bool>,
    not_applied: bool,
    maybe_landed: bool,
    steps_sent: u32,
    steps_maybe_landed: u32,
    stepped: bool,
    error: Option<i32>,
    reached: bool,
    verification_withheld: bool,
    chain: Option<ChainResult>,
    before_value: Option<String>,
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct ValueWriteError {
    message: String,
    chain: ChainResult,
}
impl LadderOutcome {
    fn new() -> Self {
        Self {
            value: None,
            verified: None,
            changed: None,
            not_applied: false,
            maybe_landed: false,
            steps_sent: 0,
            steps_maybe_landed: 0,
            stepped: false,
            error: None,
            reached: false,
            verification_withheld: false,
            chain: None,
            before_value: None,
        }
    }
}
fn obs_string(obs: &ValueObs) -> Option<String> {
    match obs {
        ValueObs::Number(n) => Some(n.to_string()),
        ValueObs::Text(s) => Some(s.clone()),
        _ => None,
    }
}
fn ladder_read(ops: &mut impl AxValueOps, out: &mut LadderOutcome) -> ValueObs {
    match ops.read_typed() {
        ValueRead::Allowed(value) => value,
        ValueRead::Withheld => {
            out.verification_withheld = true;
            ValueObs::Missing
        }
    }
}
#[cfg(test)]
fn write_value_ladder(
    ops: &mut impl AxValueOps,
    value: &str,
    ctx: &LadderContext,
) -> LadderOutcome {
    write_value_ladder_with_prior(ops, value, ctx, PriorInput::None)
}

fn write_value_ladder_with_prior(
    ops: &mut impl AxValueOps,
    value: &str,
    ctx: &LadderContext,
    prior: PriorInput,
) -> LadderOutcome {
    let mut out = LadderOutcome::new();
    let target = value.trim().parse::<f64>().ok();
    let text_role = ctx.secure
        || text_value_role_requires_exact_focus(ctx.role)
        || crate::ax::editable::is_text_role(ctx.role);
    let numeric_role = matches!(
        ctx.role,
        "AXSlider" | "AXIncrementor" | "AXStepper" | "AXScrollBar"
    );
    if numeric_role && target.is_none() {
        out.error = Some(crate::ax::bindings::kAXErrorIllegalArgument);
        return out;
    }
    let before = ladder_read(ops, &mut out);
    out.before_value = obs_string(&before);
    let settable = ops.query_settable();
    if let (Settable::No, ValueObs::Number(mut current), Some(target), true) =
        (settable, &before, target, ctx.can_step && !text_role)
    {
        out.stepped = true;
        let mut radius = f64::EPSILON;
        for _ in 0..500 {
            if (current - target).abs() <= radius {
                out.reached = true;
                break;
            }
            let action = if current < target {
                "AXIncrement"
            } else {
                "AXDecrement"
            };
            out.steps_sent += 1;
            let err = ops.perform_step(action);
            let outcome = native_write_outcome(NativeWriteKind::Perform, true, &settable, err);
            let step_prior = if out.steps_maybe_landed > 0 {
                PriorInput::MayHaveDelivered
            } else {
                prior
            };
            let skipped_setter = native_write_outcome(
                NativeWriteKind::SetAttribute,
                false,
                &settable,
                kAXErrorSuccess,
            );
            out.chain = Some(
                ChainResult::from_recorded(vec![skipped_setter, outcome], step_prior)
                    .expect("skipped setter and one step form a valid chain"),
            );
            match outcome {
                WriteOutcome::Delivered => out.steps_maybe_landed += 1,
                WriteOutcome::StopUncertain(_) => {
                    out.steps_maybe_landed += 1;
                    out.maybe_landed = true;
                    out.error = Some(err);
                    break;
                }
                WriteOutcome::StopNotDelivered(_) | WriteOutcome::FallThrough(_) => {
                    out.maybe_landed = step_prior == PriorInput::MayHaveDelivered;
                    out.error = Some(err);
                    break;
                }
                WriteOutcome::RetryAfterUncertain(_) => unreachable!("native step never retries"),
            }
            let next = ladder_read(ops, &mut out);
            if out.verification_withheld {
                out.reached = true;
                return out;
            }
            let ValueObs::Number(next) = next else {
                break;
            };
            if next == current {
                break;
            }
            radius = (next - current).abs() / 2.0;
            current = next;
        }
        if !out.maybe_landed && out.error.is_none() && (current - target).abs() <= radius {
            out.reached = true;
        }
        if out.reached && !ctx.secure {
            let after = ladder_read(ops, &mut out);
            let before_s = obs_string(&before);
            let after_s = obs_string(&after);
            out.value = after_s.clone();
            if !out.verification_withheld {
                (out.verified, out.changed) =
                    classify_write(before_s.as_deref(), after_s.as_deref(), value, true);
            }
        }
        return out;
    }
    let first_number = if text_role {
        false
    } else if numeric_role {
        true
    } else {
        target.is_some() && !matches!(before, ValueObs::Text(_))
    };
    let first = if first_number {
        ops.set_number(target.expect("numeric representation"))
    } else {
        ops.set_string(value)
    };
    let first_outcome = native_write_outcome(NativeWriteKind::SetAttribute, true, &settable, first);
    let (err, terminal, outcomes) = if first_number
        && !text_role
        && !out.verification_withheld
        && first == crate::ax::bindings::kAXErrorIllegalArgument
    {
        let WriteOutcome::StopUncertain(reason) = first_outcome else {
            unreachable!("illegal argument is an uncertain native write")
        };
        let alternate = ops.set_string(value);
        let terminal =
            native_write_outcome(NativeWriteKind::SetAttribute, true, &settable, alternate);
        (
            alternate,
            terminal,
            vec![WriteOutcome::RetryAfterUncertain(reason), terminal],
        )
    } else {
        (first, first_outcome, vec![first_outcome])
    };
    out.chain = Some(
        ChainResult::from_recorded(outcomes, prior)
            .expect("single setter or one representation retry forms a valid chain"),
    );
    match terminal {
        WriteOutcome::Delivered => {}
        WriteOutcome::StopNotDelivered(_) | WriteOutcome::FallThrough(_) => {
            out.maybe_landed = !out.chain.as_ref().expect("recorded").no_input();
            out.error = Some(err);
            return out;
        }
        WriteOutcome::StopUncertain(_) => {
            out.maybe_landed = true;
            if err == crate::ax::bindings::kAXErrorIllegalArgument {
                out.error = Some(err);
                return out;
            }
        }
        WriteOutcome::RetryAfterUncertain(_) => unreachable!("native setter never retries"),
    }
    out.error = (err != kAXErrorSuccess).then_some(err);
    if !ctx.secure && !out.verification_withheld {
        let before_s = obs_string(&before);
        let numeric = !text_role
            && (numeric_role || (!matches!(before, ValueObs::Text(_)) && target.is_some()));
        let after = ladder_read(ops, &mut out);
        let after_s = obs_string(&after);
        out.value = after_s.clone();
        if !out.verification_withheld {
            (out.verified, out.changed) =
                classify_write(before_s.as_deref(), after_s.as_deref(), value, numeric);
        }
        for _ in 0..NOT_APPLIED_REREADS {
            if !write_not_applied(out.verified, out.changed) {
                break;
            }
            ops.settle_pause();
            let after = ladder_read(ops, &mut out);
            let after_s = obs_string(&after);
            out.value = after_s.clone();
            if out.verification_withheld {
                (out.verified, out.changed) = (None, None);
                break;
            }
            (out.verified, out.changed) =
                classify_write(before_s.as_deref(), after_s.as_deref(), value, numeric);
        }
        // A numeric control may clamp to the original value; this cannot prove
        // that an accepted write had no effect.
        out.not_applied =
            !out.maybe_landed && !numeric && write_not_applied(out.verified, out.changed);
        if numeric && write_not_applied(out.verified, out.changed) {
            out.maybe_landed = true;
        }
        if out.chain.as_ref().is_some_and(|chain| {
            matches!(
                chain.outcomes().first(),
                Some(WriteOutcome::RetryAfterUncertain(_))
            ) && out.verified != Some(true)
        }) {
            out.maybe_landed = true;
        }
    }
    out.reached = true;
    out
}

#[cfg(test)]
fn finish_ladder(
    out: LadderOutcome,
    element: AXUIElementRef,
    pid: i32,
    element_index: usize,
    role: &str,
    restored_window: bool,
) -> anyhow::Result<SetValueOutcome> {
    finish_ladder_with_mark(
        out,
        element,
        pid,
        element_index,
        role,
        restored_window,
        || unsafe { crate::document_edit::ensure_marked_after_ax_write(pid, element, true) },
    )
}

fn finish_ladder_with_mark(
    out: LadderOutcome,
    element: AXUIElementRef,
    _pid: i32,
    element_index: usize,
    role: &str,
    restored_window: bool,
    mark: impl FnOnce() -> crate::document_edit::DocumentEdited,
) -> anyhow::Result<SetValueOutcome> {
    finish_ladder_with_document_readers(
        out,
        element_index,
        role,
        restored_window,
        mark,
        || unsafe { window_has_document(element) },
        || unsafe { crate::document_edit::document_status_without_value(element) },
    )
}

fn finish_ladder_with_document_readers(
    mut out: LadderOutcome,
    element_index: usize,
    role: &str,
    restored_window: bool,
    mark: impl FnOnce() -> crate::document_edit::DocumentEdited,
    has_document: impl FnOnce() -> bool,
    status_without_value: impl FnOnce() -> crate::document_edit::DocumentEdited,
) -> anyhow::Result<SetValueOutcome> {
    if !out.reached {
        let err = out.error.unwrap_or(kAXErrorSuccess);
        let message = if out.maybe_landed || out.steps_sent > 0 {
            format!("AX value operation failed with error {err}; {} step action(s) sent ({} may have landed); the value may have changed. Read it before repeating", out.steps_sent, out.steps_maybe_landed)
        } else {
            format!("AXUIElementSetAttributeValue(AXValue) failed with error {err}")
        };
        if let Some(chain) = out.chain {
            return Err(ValueWriteError { message, chain }.into());
        }
        anyhow::bail!(message);
    }
    if out.verified == Some(true)
        && out.chain.as_ref().is_some_and(|chain| {
            chain.effect(Postcondition::Confirmed, true)
                != cua_driver_contract::ActionEffect::Confirmed
        })
    {
        out.verified = Some(false);
    }
    if out.stepped {
        let document = if out.verification_withheld {
            status_without_value()
        } else {
            crate::document_edit::DocumentEdited::NotADocument
        };
        return Ok(SetValueOutcome {
            value: out.value.clone(),
            detail: format!(
                "✅ Set AXValue on [{element_index}] {role} via AXIncrement/AXDecrement stepping.{}", document.note()
            ),
            verified: out.verified,
            changed: out.changed,
            committed: None,
            path: "ax",
            delivered: None,
            not_applied: false,
            document_edited: document.structured(),
            maybe_landed: out.maybe_landed,
            verification_withheld: out.verification_withheld,
        });
    }
    let suffix = match (out.verified, out.changed) {
        (Some(true), Some(false)) => " Value already matched; write was idempotent.",
        (Some(true), _) => "",
        (Some(false), _) => " Read-back did not confirm the value; verify via screenshot.",
        (None, _) => " Value is not readable through AX; could not confirm.",
    };
    let document = document_after_ladder(
        &out,
        restored_window,
        mark,
        has_document,
        status_without_value,
    );
    let warning = if out.maybe_landed {
        " The value may have changed; read it before deciding what to do next."
    } else {
        ""
    };
    Ok(SetValueOutcome {
        value: out.value.clone(),
        detail: format!(
            "✅ Set AXValue on [{element_index}] {role}.{suffix}{}{warning}",
            document.note()
        ),
        verified: out.verified,
        changed: out.changed,
        committed: None,
        path: "ax",
        delivered: None,
        not_applied: out.not_applied,
        document_edited: document.structured(),
        maybe_landed: out.maybe_landed
            || document == crate::document_edit::DocumentEdited::NotMarked,
        verification_withheld: out.verification_withheld,
    })
}

fn document_after_ladder(
    out: &LadderOutcome,
    restored_window: bool,
    mark: impl FnOnce() -> crate::document_edit::DocumentEdited,
    has_document: impl FnOnce() -> bool,
    status_without_value: impl FnOnce() -> crate::document_edit::DocumentEdited,
) -> crate::document_edit::DocumentEdited {
    if out.verification_withheld || (out.changed == Some(true) && out.verified != Some(true)) {
        status_without_value()
    } else if !out.maybe_landed
        && out.verified == Some(true)
        && out.changed == Some(true)
        && !restored_window
    {
        mark()
    } else if restored_window && out.changed != Some(false) && has_document() {
        crate::document_edit::DocumentEdited::NotMarked
    } else {
        crate::document_edit::DocumentEdited::NotADocument
    }
}

fn is_secure_field(role: &str, subrole: Option<&str>) -> bool {
    role == "AXSecureTextField" || subrole == Some("AXSecureTextField")
}

/// The element of a restored-window write no longer reads as a text field.
#[derive(Debug)]
struct RestoredRoleChanged {
    role: String,
}

impl std::fmt::Display for RestoredRoleChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the element in the restored window now reads as {:?}, not a text field",
            self.role
        )
    }
}

impl std::error::Error for RestoredRoleChanged {}

fn restored_role_refusal(restored_window: bool, role: &str) -> Option<RestoredRoleChanged> {
    (restored_window && !text_value_role_requires_exact_focus(role)).then(|| RestoredRoleChanged {
        role: role.to_owned(),
    })
}

fn text_value_role_requires_exact_focus(role: &str) -> bool {
    matches!(
        role,
        "AXTextField" | "AXTextArea" | "AXSearchField" | "AXSecureTextField" | "AXComboBox"
    )
}

/// How long a written field must keep its read-back value before the result
/// returns without waiting out the window-change report window.
const FIELD_QUIET: std::time::Duration = std::time::Duration::from_millis(150);

/// Whether a written field has settled: it has held the value its read-back
/// confirmed for [`FIELD_QUIET`] since the write. A field that reads anything
/// else even once (a later change, a rejection, an unreadable or lost element)
/// never settles, and the result waits the usual report window instead.
struct FieldSettle {
    expected: Option<String>,
    written_at: std::time::Instant,
}

impl FieldSettle {
    fn new(expected: Option<String>, written_at: std::time::Instant) -> Self {
        Self {
            expected,
            written_at,
        }
    }

    /// False once a read has ruled settling out.
    fn can_settle(&self) -> bool {
        self.expected.is_some()
    }

    /// Record one read of the field at `now`; true once it has settled.
    fn observe(&mut self, now: std::time::Instant, current: Option<&str>) -> bool {
        if self.expected.is_none() || current != self.expected.as_deref() {
            self.expected = None;
            return false;
        }
        now.duration_since(self.written_at) >= FIELD_QUIET
    }
}

/// Watch a written field on its own thread and return a check that is true
/// once it has settled. The detector's poll loop only reads the flag, so an
/// app that stops answering accessibility calls stalls this thread, never the
/// window-change watch or its focus-steal lease. The thread ends when the
/// field settles or reads anything else, or when the detector drops the check.
fn watch_field_settle(
    element: crate::ax::snapshot::RetainedElement,
    expected: Option<String>,
) -> impl FnMut() -> bool + Send + 'static {
    use std::sync::atomic::{AtomicBool, Ordering};
    let settled = Arc::new(AtomicBool::new(false));
    let flag = Arc::downgrade(&settled);
    let mut settle = FieldSettle::new(expected, std::time::Instant::now());
    let _ = std::thread::Builder::new()
        .name("cua-field-settle".into())
        .spawn(move || loop {
            std::thread::sleep(FIELD_POLL);
            if flag.strong_count() == 0 {
                return;
            }
            let current =
                unsafe { copy_string_attr(element.as_ptr() as AXUIElementRef, "AXValue") };
            let done = settle.observe(std::time::Instant::now(), current.as_deref());
            match flag.upgrade() {
                Some(flag) if done => return flag.store(true, Ordering::Release),
                Some(_) if settle.can_settle() => {}
                _ => return,
            }
        });
    move || settled.load(Ordering::Acquire)
}

/// How often [`watch_field_settle`] re-reads the field.
const FIELD_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// Re-reads (100 ms apart) before an unchanged value counts as not applied.
const NOT_APPLIED_REREADS: usize = 3;

/// The read-back did not match and the value did not move: the app accepted
/// the accessibility write (LibreOffice Calc cells do) but did not apply it.
fn write_not_applied(verified: Option<bool>, changed: Option<bool>) -> bool {
    verified == Some(false) && changed == Some(false)
}

/// The refusal for a write the app did not apply. Nothing changed, so a
/// script must stop here instead of carrying on as if it had.
fn not_applied_result(element_index: usize, vcl: bool) -> ToolResult {
    let route = if vcl {
        "LibreOffice ignores accessibility value writes and background pointer input, \
         but takes keys posted to its window: pass window_id, go to the cell with the \
         Name Box (hotkey cmd+shift+f5, then the address and return), then type_text the \
         value and return."
    } else {
        "Try the control's own input route instead: click it, then type_text, or use a \
         keyboard shortcut. If that needs the window in front, bring_to_front only if the \
         user allows it."
    };
    ToolResult::error(format!(
        "set_value did not take: element [{element_index}] still shows its old value after \
         the write. The app accepted the accessibility write but did not apply it, so nothing \
         changed. {route}"
    ))
    .with_structured(serde_json::json!({
        "code": "write_not_applied",
        "path": "ax",
        "verified": false,
        "effect": "not_applied",
    }))
    .with_disposition(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP)
}

#[allow(clippy::too_many_arguments)]
fn retype_blocking(
    element: AXUIElementRef,
    element_ptr: usize,
    element_index: usize,
    pid: i32,
    window_id: u32,
    value: &str,
    end: &'static str,
    role: &str,
) -> anyhow::Result<SetValueOutcome> {
    let Some(before) = (unsafe { copy_string_attr(element, "AXValue") }) else {
        anyhow::bail!(
            "[{element_index}] {role} does not expose a readable AXValue, so its current text \
             cannot be selected and typing could append to it"
        );
    };

    if !take_keyboard_focus(pid, element_ptr) {
        anyhow::bail!(
            "[{element_index}] {role} did not take keyboard focus, so typed keystrokes cannot \
             be proven to reach it; click the control, then type_text the value and press_key \
             tab with delivery_mode \"foreground\""
        );
    }

    let existing = before.encode_utf16().count();
    if existing > 0 && !select_all_text(element, existing) {
        anyhow::bail!(
            "[{element_index}] {role} refused both an AXSelectedTextRange selection and an \
             AXValue clear, so typing would append to its current value"
        );
    }
    // Typing over the selection, each key's read-back differs from the state
    // before it except when the old text already reads as the first typed
    // character (old "a", new "ab"): then a key still queued in the app would
    // pass as handled. Only that case, and an empty new value, delete the old
    // text first; a formatter may reject an empty intermediate value.
    let Some(current) = (unsafe { copy_string_attr(element, "AXValue") }) else {
        anyhow::bail!(
            "[{element_index}] {role} stopped exposing a readable AXValue after its text was \
             selected, so no key could be confirmed; nothing was typed"
        );
    };
    let mut baseline = current.as_str();
    if needs_clear_first(&current, value) {
        if !keys_reach(pid, element_ptr, window_id) {
            anyhow::bail!(
                "[{element_index}] {role} lost keyboard focus before its text was deleted, so \
                 nothing was sent"
            );
        }
        crate::input::keyboard::press_key(pid, "delete", &[])?;
        if !await_value(element, "") {
            anyhow::bail!(
                "[{element_index}] {role} did not clear its old text after Delete, so nothing \
                 was typed"
            );
        }
        baseline = "";
    }

    let (delivered_all, delivered) = if value.is_empty() {
        (true, Some(0))
    } else {
        type_confirmed(pid, element, element_ptr, window_id, value, baseline)?
    };

    // A field that auto-advanced or lost focus while typing would pass the
    // end key to another control, so the key goes only to this field.
    let dispatched = keys_reach(pid, element_ptr, window_id)
        && crate::input::keyboard::press_key(pid, end, &[]).is_ok();
    let survived = settled_value_survived(element, value, false, dispatched);
    let edit_ended = dispatched && focus_moved_off(pid, element_ptr);
    let (committed, commit_detail) = judge_commit(dispatched, survived, edit_ended, end);

    let after = unsafe { copy_string_attr(element, "AXValue") };
    let (verified, changed) = classify_write(Some(&before), after.as_deref(), value, false);
    let delivery = match (delivered_all, delivered) {
        (true, _) => String::new(),
        (false, Some(count)) => format!(
            " Only {count} of {} character(s) were observed in the control.",
            value.chars().count()
        ),
        (false, None) => " Delivery is not readable through AX.".to_owned(),
    };
    let gesture = if value.is_empty() {
        format!("✅ Cleared [{element_index}] {role}")
    } else {
        format!(
            "✅ Typed {} character(s) into [{element_index}] {role}",
            value.chars().count()
        )
    };
    Ok(SetValueOutcome {
        detail: format!(
            "{gesture} through the app's own editing pipeline.{delivery}{commit_detail}"
        ),
        value: after,
        verified,
        changed,
        committed,
        path: "key_events",
        delivered,
        not_applied: false,
        document_edited: None,
        maybe_landed: false,
        verification_withheld: false,
    })
}

fn select_all_text(element: AXUIElementRef, utf16_length: usize) -> bool {
    if unsafe { set_range_attr(element, "AXSelectedTextRange", 0, utf16_length as isize) }
        == kAXErrorSuccess
    {
        return true;
    }
    (unsafe { set_string_attr(element, "AXValue", "") }) == kAXErrorSuccess
        && unsafe { copy_string_attr(element, "AXValue") }.as_deref() == Some("")
}

fn value_equal(observed: &str, expected: &str, numeric: bool) -> bool {
    if observed == expected {
        return true;
    }
    if !numeric {
        return false;
    }
    match (
        observed.trim().parse::<f64>(),
        expected.trim().parse::<f64>(),
    ) {
        (Ok(a), Ok(b)) => {
            let scale = a.abs().max(b.abs()).max(1.0);
            (a - b).abs() <= 1e-9 * scale
        }
        _ => false,
    }
}

/// Decide what a post-write AXValue read proves.
///
/// Returns `(verified, changed)`:
/// - `verified = None` when AXValue is not readable at all, so the write can be
///   neither confirmed nor denied.
/// - `verified = Some(true)` when the read-back equals the requested value.
///   Numeric controls are compared numerically so `"25"` matches a slider that
///   reports `"25.0"`.
/// - `changed = Some(false)` when the read-back equals what was there before,
///   i.e. the element's value did not move. Combined with `verified` this
///   separates "already had the requested value" (verified + unchanged) from
///   "the write did not take" (unverified + unchanged).
fn classify_write(
    before: Option<&str>,
    after: Option<&str>,
    requested: &str,
    numeric: bool,
) -> (Option<bool>, Option<bool>) {
    let Some(after) = after else {
        return (None, None);
    };
    let verified = value_equal(after, requested, numeric);
    let changed = before.map(|before| !value_equal(after, before, numeric));
    (Some(verified), changed)
}

// ── AXPopUpButton path ───────────────────────────────────────────────────────

const POPUP_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);
/// AX messaging timeout while opening the menu. The target app enters its
/// menu-tracking loop inside the AXPress, so the call would otherwise block
/// for the full default timeout (~1.5 s) with the menu already open.
const POPUP_PRESS_TIMEOUT_SECONDS: f32 = 0.5;

/// One selectable entry of a popup: the retained AX element plus the title
/// and value it reports.
struct PopupOption {
    element: AXUIElementRef,
    title: String,
    value: String,
}

/// Release every retained option.
fn release_options(options: &[PopupOption]) {
    for option in options {
        unsafe { CFRelease(option.element as _) };
    }
}

/// The popup's options as AX exposes them: its direct children, or, when a
/// child is an `AXMenu` (AppKit `NSPopUpButton`, Chromium `<select>`), that
/// menu's `AXMenuItem` children. Menus without items yield nothing, so an
/// unopened popup reads as empty instead of as one untitled option.
fn popup_options(popup: AXUIElementRef) -> Vec<PopupOption> {
    let mut options = Vec::new();
    for child in unsafe { copy_children(popup) } {
        let role = unsafe { copy_string_attr(child, "AXRole") }.unwrap_or_default();
        if role == "AXMenu" {
            for item in unsafe { copy_children(child) } {
                options.push(describe_option(item));
            }
            unsafe { CFRelease(child as _) };
        } else {
            options.push(describe_option(child));
        }
    }
    options.retain(|option| !(option.title.is_empty() && option.value.is_empty()));
    options
}

fn describe_option(element: AXUIElementRef) -> PopupOption {
    PopupOption {
        element,
        title: unsafe { copy_string_attr(element, "AXTitle") }.unwrap_or_default(),
        value: unsafe { crate::ax::write_outcome::read_text_value(element) }.unwrap_or_default(),
    }
}

/// Whether the popup's menu is open right now: an `AXMenu` child that already
/// lists items. A closed AppKit popup has an empty `AXMenu` (or none), and a
/// closed Chromium popup lists only its selected item directly.
fn popup_menu_is_open(popup: AXUIElementRef) -> bool {
    let mut open = false;
    for child in unsafe { copy_children(popup) } {
        if unsafe { copy_string_attr(child, "AXRole") }.as_deref() == Some("AXMenu") {
            let items = unsafe { copy_children(child) };
            open |= !items.is_empty();
            for item in items {
                unsafe { CFRelease(item as _) };
            }
        }
        unsafe { CFRelease(child as _) };
    }
    open
}

/// Whether a popup belongs to a Chromium renderer (Chrome-family browsers and
/// Electron apps), whose `<select>` menu is a native popup.
fn is_chromium_popup_owner(pid: i32) -> bool {
    let bundle_id = crate::apps::bundle_id_for_pid(pid).unwrap_or_default();
    super::type_text::is_chromium_identity(&bundle_id)
        || crate::browser::electron_js::ElectronJs::is_electron(pid)
}

/// Whether pressing `element` would open a Chromium or Electron `<select>`
/// menu: an `AXPopUpButton` inside web content of a Chromium renderer. The
/// browser's own toolbar popups have no web-area ancestor and do not match.
pub(super) fn is_chromium_web_select(pid: i32, window_id: u32, element: AXUIElementRef) -> bool {
    unsafe { copy_string_attr(element, "AXRole") }.as_deref() == Some("AXPopUpButton")
        && is_chromium_popup_owner(pid)
        && super::type_text::target_in_web_area(
            pid,
            Some((element as usize, None)),
            Some(window_id),
        )
}

/// Refusal for a background press that would open a Chromium `<select>` menu
/// (CUA-1795). Opening it orders the browser window above the user's window
/// for at least a frame, which undoing afterwards cannot hide; `set_value`
/// selects through the page's type-ahead and never opens the menu.
pub(super) fn chromium_select_open_refusal(
    pid: i32,
    window_id: u32,
    element_index: Option<usize>,
    element: AXUIElementRef,
) -> cua_driver_core::protocol::ToolResult {
    let title = unsafe { copy_string_attr(element, "AXTitle") }.unwrap_or_default();
    let current_read =
        read_value_if_allowed(&mut crate::ax::label_reader::NativeLabelReader, element);
    let (current, current_detail) = popup_current_detail(current_read);
    let target = match element_index {
        Some(index) => format!("[{index}] AXPopUpButton \"{title}\""),
        None => format!("the AXPopUpButton \"{title}\" at that point"),
    };
    cua_driver_core::protocol::ToolResult::error(format!(
        "Not opened: {target} is a web dropdown (<select>). In the background, opening its \
         menu brings the browser window above the user's window, so nothing was sent.{current_detail} \
         Choose an option in one call with \
         set_value(element_token, \"<option text>\"): it types the option's text into the \
         closed control and the menu never opens. Open the menu with \
         delivery_mode:\"foreground\" only if the user agreed to the browser coming forward."
    ))
    .with_structured(serde_json::json!({
        "code": "select_menu_would_raise_window",
        "effect": "refused",
        "pid": pid,
        "window_id": window_id,
        "current_value": current,
        "escalation": {
            "recommended": "set_value",
            "reason": "a background <select> is chosen with set_value; opening its menu would raise the browser window",
        },
    }))
}

fn popup_current_detail(read: ValueRead) -> (String, String) {
    let withheld = read == ValueRead::Withheld;
    let current = read.text().unwrap_or_default();
    let detail = if withheld {
        String::new()
    } else {
        format!(" Its current value is \"{current}\".")
    };
    (current, detail)
}

/// How long the page may take to apply a type-ahead selection.
const TYPEAHEAD_SETTLE: std::time::Duration = std::time::Duration::from_millis(800);

#[derive(Debug, PartialEq)]
enum TypeaheadConfirmation {
    Selected(String),
    NotSelected,
    SentUnverified,
}

fn wait_typeahead_confirmation(
    wanted: &str,
    mut read: impl FnMut() -> ValueRead,
    mut expired: impl FnMut() -> bool,
    mut pause: impl FnMut(),
) -> TypeaheadConfirmation {
    loop {
        let current = match read() {
            ValueRead::Withheld => return TypeaheadConfirmation::SentUnverified,
            value => value.text().unwrap_or_default(),
        };
        if current.trim().to_lowercase() == wanted.to_lowercase() {
            return TypeaheadConfirmation::Selected(current);
        }
        if expired() {
            return TypeaheadConfirmation::NotSelected;
        }
        pause();
    }
}

/// Select a background Chromium `<select>` without opening its menu.
///
/// Chromium shows a `<select>` menu as a native popup. Opening it orders the
/// whole browser window above the user's window, and the window stays there
/// after the menu closes; re-activating the user's app does not reorder it
/// (Bench v2: WF-02 to WF-08, IR-05, IR-06, MA-02, CDB-G04). A focused closed
/// `<select>` takes the page's own type-ahead instead: typing an option's
/// label selects it and fires `input` and `change`, and the menu never opens.
///
/// Distinguishes a route that did not select from a sent, unverified one.
enum TypeaheadResult {
    NotAttempted,
    PostUnavailable,
    FallbackAfterInput,
    Selected(String),
    SentUnverified,
}

fn popup_typeahead_input(
    settable: Settable,
    focus: impl FnOnce() -> i32,
    focused: impl FnOnce() -> bool,
    keys: impl FnOnce() -> bool,
) -> Option<TypeaheadResult> {
    let outcome = native_write_outcome(NativeWriteKind::SetAttribute, true, &settable, focus());
    let chain = ChainResult::from_recorded(vec![outcome], PriorInput::None)
        .expect("one focus write is a valid recorded chain");
    if outcome != WriteOutcome::Delivered {
        return Some(if chain.no_input() {
            TypeaheadResult::NotAttempted
        } else {
            TypeaheadResult::SentUnverified
        });
    }
    if !focused() || !keys() {
        return Some(TypeaheadResult::SentUnverified);
    }
    None
}

fn select_chromium_popup_by_typeahead(
    popup: AXUIElementRef,
    element_index: usize,
    pid: i32,
    window_id: u32,
    value: &str,
    element_title: &str,
) -> TypeaheadResult {
    let wanted = value.trim();
    if wanted.is_empty()
        || crate::apps::frontmost_pid() == Some(pid)
        || popup_menu_is_open(popup)
        || !is_chromium_popup_owner(pid)
    {
        return TypeaheadResult::NotAttempted;
    }
    let selected =
        || unsafe { crate::ax::write_outcome::read_text_value(popup) }.unwrap_or_default();
    let matches = |current: &str| current.trim().to_lowercase() == wanted.to_lowercase();
    if matches(&selected()) {
        return TypeaheadResult::Selected(format!(
            "✅ '{wanted}' is already selected in AXPopUpButton [{element_index}] \
             \"{element_title}\"; nothing was changed."
        ));
    }
    if !crate::input::skylight::is_available() {
        return TypeaheadResult::PostUnavailable;
    }
    // Focus moves inside the page only: no activation, no window order change.
    let settable = unsafe { query_settable(popup, "AXFocused") };
    if let Some(result) = popup_typeahead_input(
        settable,
        || crate::input::ax_actions::focus_element_raw(popup as usize),
        || {
            std::thread::sleep(POPUP_POLL_INTERVAL);
            (unsafe { copy_bool_attr(popup, "AXFocused") }) == Some(true)
        },
        || {
            // The key scope stays alive through the entire key operation.
            let Ok(_scope) = super::key_scope(pid, Some(window_id)) else {
                return false;
            };
            crate::input::keyboard::type_text(pid, wanted).is_ok()
        },
    ) {
        return result;
    }
    let deadline = std::time::Instant::now() + TYPEAHEAD_SETTLE;
    let confirmation = wait_typeahead_confirmation(
        wanted,
        || read_value_if_allowed(&mut crate::ax::label_reader::NativeLabelReader, popup),
        || std::time::Instant::now() >= deadline,
        || std::thread::sleep(POPUP_POLL_INTERVAL),
    );
    match confirmation {
        TypeaheadConfirmation::Selected(current) => TypeaheadResult::Selected(format!(
            "✅ Selected '{current}' in AXPopUpButton [{element_index}] \
                 \"{element_title}\" by typing its label into the focused control \
                 (the menu was not opened, so the window order did not change)."
        )),
        TypeaheadConfirmation::NotSelected => {
            tracing::debug!(
                pid,
                wanted,
                "type-ahead did not select the option; opening the menu"
            );
            TypeaheadResult::FallbackAfterInput
        }
        TypeaheadConfirmation::SentUnverified => TypeaheadResult::SentUnverified,
    }
}

#[cfg(test)]
mod popup_secure_tests {
    use super::*;

    #[test]
    fn popup_typeahead_withheld_confirmation_sends_nothing_more() {
        let mut reads = 0;
        let confirmation = wait_typeahead_confirmation(
            "choice",
            || {
                reads += 1;
                ValueRead::Withheld
            },
            || true,
            || panic!("no further wait"),
        );
        assert_eq!(reads, 1);
        assert_eq!(confirmation, TypeaheadConfirmation::SentUnverified);
        let result = popup_route(TypeaheadResult::SentUnverified, |_| {
            panic!("menu, JavaScript or option press after type-ahead")
        })
        .unwrap();
        assert!(result.contains("verify before repeating"));
    }

    #[test]
    fn popup_option_and_refusal_text_omit_withheld_values() {
        let mut reader = crate::ax::label_reader::fake::FakeReader::default();
        reader.set(0, "AXRole", "AXSecureTextField");
        reader.set(0, "AXValue", "private");
        let value = read_value_if_allowed(&mut reader, 0);
        assert_eq!(value, ValueRead::Withheld);
        assert_eq!(
            popup_current_detail(value.clone()),
            (String::new(), String::new())
        );
        assert_eq!(value.text(), None);
        assert!(!reader.trace.iter().any(|(_, name)| name == "AXValue"));
    }

    #[test]
    fn fallback_tracks_prior_focus_or_typeahead_input() {
        let result = popup_route(TypeaheadResult::FallbackAfterInput, |prior| {
            assert!(prior);
            Ok("fallback".into())
        })
        .unwrap();
        assert_eq!(result, "fallback");
    }

    #[test]
    fn non_text_allowed_option_values_cannot_prove_list_completeness() {
        use super::popup_ownership::option_value;
        assert_eq!(
            option_value(ValueRead::Allowed(ValueObs::Number(2.0))),
            None
        );
        assert_eq!(option_value(ValueRead::Allowed(ValueObs::OtherType)), None);
        assert_eq!(
            option_value(ValueRead::Allowed(ValueObs::Missing)),
            Some(String::new())
        );
        assert_eq!(option_value(ValueRead::Withheld), Some(String::new()));
    }
}

fn popup_route(
    result: TypeaheadResult,
    fallback: impl FnOnce(bool) -> anyhow::Result<String>,
) -> anyhow::Result<String> {
    match result {
        TypeaheadResult::NotAttempted => fallback(false),
        TypeaheadResult::FallbackAfterInput => fallback(true),
        TypeaheadResult::PostUnavailable => Err(PostSpiUnavailable.into()),
        TypeaheadResult::Selected(detail) => Ok(detail),
        TypeaheadResult::SentUnverified => Ok("📨 Type-ahead was sent, but the selected value could not be safely read; verify before repeating.".to_owned()),
    }
}

#[cfg(test)]
mod hand_back_order_tests {
    use super::*;

    #[test]
    fn unavailable_post_refuses_without_running_popup_fallback() {
        let error = popup_route(TypeaheadResult::PostUnavailable, |_| {
            panic!("popup fallback must not run")
        })
        .unwrap_err();
        let result = set_value_tool_result(Ok(Err(error)), false, String::new(), 1, 0);
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
    }
}

fn select_popup_option(
    element: AXUIElementRef,
    element_index: usize,
    pid: i32,
    window_id: u32,
    value: &str,
    element_title: &str,
) -> anyhow::Result<String> {
    let result = select_chromium_popup_by_typeahead(
        element,
        element_index,
        pid,
        window_id,
        value,
        element_title,
    );
    popup_route(result, |prior_input| {
        // Preserve the existing Safari fallback decision. U27/U28 own the web
        // route classification; the ownership rules apply to the menu route.
        let options = popup_options(element);
        let empty = options.is_empty();
        release_options(&options);
        if empty && crate::apps::get_app_name_for_pid(pid).as_deref() == Some("Safari") {
            return set_select_via_js(element_index, element_title, value);
        }
        let mut env = unsafe { popup_ownership::NativePopupEnv::new(element) };
        let prior = if prior_input {
            PriorInput::MayHaveDelivered
        } else {
            PriorInput::None
        };
        let outcome = popup_ownership::select_with_prior(&mut env, value, prior);
        let outcome = popup_after_prior(outcome, prior_input);
        Err(popup_ownership::PopupError(outcome).into())
    })
}

fn popup_after_prior(
    outcome: popup_ownership::PopupOutcome,
    prior_input: bool,
) -> popup_ownership::PopupOutcome {
    match outcome {
        popup_ownership::PopupOutcome::Refused {
            reason,
            preexisting,
        } if prior_input => popup_ownership::PopupOutcome::SentUnverified {
            reason,
            preexisting,
            close: None,
            disposition: cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP,
        },
        other => other,
    }
}

#[cfg(test)]
mod popup_match_tests {
    use super::popup_ownership::{match_option, OptionEntry, OptionMatch};

    fn entries(values: &[(&str, &str)]) -> Vec<OptionEntry<usize>> {
        values
            .iter()
            .enumerate()
            .map(|(id, (title, value))| OptionEntry {
                id,
                title: (*title).into(),
                value: (*value).into(),
            })
            .collect()
    }

    #[test]
    fn duplicate_titles_are_ambiguous() {
        assert_eq!(
            match_option(&entries(&[("One", "a"), ("One", "b")]), "one"),
            OptionMatch::Ambiguous(vec![0, 1])
        );
    }
    #[test]
    fn title_value_cross_match_is_ambiguous() {
        assert_eq!(
            match_option(&entries(&[("Choice", "a"), ("Other", "choice")]), "choice"),
            OptionMatch::Ambiguous(vec![0, 1])
        );
    }
    #[test]
    fn duplicate_values_are_ambiguous() {
        assert_eq!(
            match_option(
                &entries(&[("First", " shared "), ("Second", "SHARED")]),
                "shared"
            ),
            OptionMatch::Ambiguous(vec![0, 1])
        );
    }
    #[test]
    fn one_option_matching_title_and_value_is_unique() {
        assert_eq!(
            match_option(&entries(&[(" Choice ", "choice")]), "CHOICE"),
            OptionMatch::Unique(0)
        );
    }
    #[test]
    fn matching_ignores_case_and_space() {
        assert_eq!(
            match_option(&entries(&[("Other", "a"), (" Choice ", "b")]), " CHOICE "),
            OptionMatch::Unique(1)
        );
    }
    #[test]
    fn unmatched_value_has_no_match() {
        assert_eq!(
            match_option(&entries(&[("Other", "a")]), "missing"),
            OptionMatch::None
        );
    }
    #[test]
    fn unique_value_matches() {
        assert_eq!(
            match_option(&entries(&[("Other", "token")]), "TOKEN"),
            OptionMatch::Unique(0)
        );
    }
    #[test]
    fn empty_list_has_no_match() {
        assert_eq!(match_option(&entries(&[]), "anything"), OptionMatch::None);
    }
}

#[cfg(test)]
mod popup_option_tests {
    use super::popup_ownership::{match_option, option_role, OptionEntry, OptionMatch};

    #[test]
    fn unknown_item_roles_do_not_prove_a_complete_list() {
        assert_eq!(option_role("AXMenuItem"), Some(true));
        assert_eq!(option_role("AXSeparator"), Some(false));
        assert_eq!(option_role("AXGroup"), None);
    }

    fn pairs(titles: &[&str]) -> Vec<OptionEntry<usize>> {
        titles
            .iter()
            .enumerate()
            .map(|(id, title)| OptionEntry {
                id,
                title: (*title).to_owned(),
                value: String::new(),
            })
            .collect()
    }

    #[test]
    fn matches_title_ignoring_case_and_whitespace() {
        let options = pairs(&["Open", "Duplicate", "Closed"]);
        assert_eq!(match_option(&options, "duplicate"), OptionMatch::Unique(1));
        assert_eq!(match_option(&options, "  Closed "), OptionMatch::Unique(2));
        assert_eq!(match_option(&options, "Pending"), OptionMatch::None);
    }

    #[test]
    fn matches_value_when_title_differs() {
        let options = vec![OptionEntry {
            id: 0,
            title: "Duplicate of".into(),
            value: "dup".into(),
        }];
        assert_eq!(match_option(&options, "DUP"), OptionMatch::Unique(0));
    }

    #[test]
    fn option_title_and_value_both_address_the_same_item() {
        let options = vec![OptionEntry {
            id: 7,
            title: "Visible".into(),
            value: "token".into(),
        }];
        assert_eq!(match_option(&options, "VISIBLE"), OptionMatch::Unique(0));
        assert_eq!(match_option(&options, "token"), OptionMatch::Unique(0));
    }
}

// ── Safari JavaScript fallback ───────────────────────────────────────────────

/// Set an HTML `<select>` value in Safari via `osascript do JavaScript`.
/// Searches all `<select>` elements for an `<option>` whose text or value matches
/// `value` (case-insensitive), then sets it and dispatches a `change` event.
fn set_select_via_js(
    element_index: usize,
    element_title: &str,
    value: &str,
) -> anyhow::Result<String> {
    crate::apple_events::ensure_permitted("com.apple.Safari", "Safari")
        .map_err(|r| anyhow::anyhow!("{}: {}", r.code, r.reason))?;
    // Percent-encode the lowercased value using only unreserved URL characters
    // as the allowed set, matching the Swift reference's percent-encoding approach.
    // This makes the string safe to embed in both a JS single-quoted string
    // (via decodeURIComponent) and an AppleScript double-quoted string.
    let v_low = value.to_lowercase();
    let v_encoded = percent_encode_unreserved(&v_low);

    // JavaScript that matches the Swift reference verbatim.
    let js = format!(
        "(function(){{\
         var v=decodeURIComponent('{v_encoded}');\
         var ss=document.querySelectorAll('select'),opts=[];\
         for(var i=0;i<ss.length;i++){{\
         for(var j=0;j<ss[i].options.length;j++){{\
         var t=ss[i].options[j].text.toLowerCase(),\
         u=ss[i].options[j].value.toLowerCase();\
         opts.push(t+'|'+u);\
         if(t===v||u===v){{\
         ss[i].value=ss[i].options[j].value;\
         ss[i].dispatchEvent(new Event('change',{{bubbles:true}}));\
         return 'SET:'+ss[i].value;}}}}\
         }}return 'NOTFOUND:'+opts.join(',');\
         }})()"
    );

    let apple_script =
        format!("tell application \"Safari\" to do JavaScript \"{js}\" in front document");

    // Spawn osascript with a 10-second deadline. A stuck Safari permission
    // prompt or unresponsive renderer can cause wait() to block indefinitely,
    // which would stall the MCP tool handler permanently.
    let mut child = std::process::Command::new("osascript")
        .arg("-e")
        .arg(&apple_script)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("osascript launch failed: {e}"))?;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    anyhow::bail!("osascript timed out after 10 seconds");
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => anyhow::bail!("osascript wait error: {e}"),
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|e| anyhow::anyhow!("osascript output error: {e}"))?;

    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();

    if let Some(dom_val) = raw.strip_prefix("SET:") {
        Ok(format!(
            "✅ Set select [{element_index}] '{element_title}' to '{value}' via \
             Safari JavaScript (DOM value: \"{dom_val}\")."
        ))
    } else if let Some(available) = raw.strip_prefix("NOTFOUND:") {
        anyhow::bail!(
            "No <option> matching '{value}' found in any <select>. \
             Available (text|value): {available}"
        )
    } else if raw.is_empty() && !out.status.success() {
        let err_text = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("osascript failed: {}", err_text.trim())
    } else {
        anyhow::bail!(
            "JavaScript returned unexpected output: {}",
            &raw[..raw.len().min(200)]
        )
    }
}

// ── Percent-encoding helper ──────────────────────────────────────────────────

/// Percent-encode a string, leaving only unreserved URL characters (`-._~` +
/// alphanumerics) unencoded.  Matches the Swift reference's approach.
fn percent_encode_unreserved(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'.' || b == b'_' || b == b'~' {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(hex_digit(b >> 4));
            out.push(hex_digit(b & 0xF));
        }
    }
    out
}

fn hex_digit(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        10..=15 => (b'A' + n - 10) as char,
        _ => '0',
    }
}

#[cfg(test)]
mod tests {
    use super::{
        address_field_refusal, apply_surface_trust, apply_verification_label,
        blank_ax_value_terminal, calc_cell_record, classify_write, commit_written_value,
        file_name_needs_rename, honest_verdict, is_file_name_cell, is_get_info_name_field,
        is_safari_address_field, judge_commit, keystrokes_for_host, needs_clear_first,
        not_applied_result, refused_keystroke_plan, text_field_host,
        text_value_role_requires_exact_focus, write_not_applied, write_plan, FieldSettle,
        SetValueOutcome, TextFieldHost, WritePlan, FIELD_QUIET, GET_INFO_RENAME_ROUTE,
        LIST_RENAME_ROUTE,
    };
    use cua_driver_contract::ActionCommit;
    use std::time::Duration;

    #[test]
    fn autosubmit_schema_matches_shared_contract() {
        let schema = &super::def().input_schema;
        assert_eq!(schema["properties"]["autosubmit"]["type"], "boolean");
        assert!(
            cua_driver_core::tool_schema::shared_schema_violations("set_value", schema).is_empty()
        );
        if let Some(contract) = cua_driver_contract::tool_contract("set_value") {
            assert!(
                cua_driver_contract::compatibility::schema_subset_violations(
                    &contract.input_schema,
                    schema
                )
                .is_empty()
            );
        }
    }

    #[test]
    fn only_safaris_address_field_is_an_address_field() {
        let id = Some("WEB_BROWSER_ADDRESS_AND_SEARCH_FIELD");
        assert!(is_safari_address_field(Some("com.apple.Safari"), id));
        assert!(is_safari_address_field(
            Some("com.apple.SafariTechnologyPreview"),
            id
        ));
        assert!(!is_safari_address_field(
            Some("com.apple.Safari"),
            Some("SearchField")
        ));
        assert!(!is_safari_address_field(Some("com.apple.Safari"), None));
        assert!(!is_safari_address_field(Some("com.apple.TextEdit"), id));
        assert!(!is_safari_address_field(None, id));
    }

    #[test]
    fn the_address_field_is_refused_with_the_route_that_navigates() {
        // Safari reads the written AXValue back while the field still shows
        // and keeps the page's URL; that read-back was reported as confirmed.
        let result = address_field_refusal(7, 9);
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.expect("structured refusal");
        assert_eq!(data["code"], "address_field_not_settable");
        assert_eq!(data["effect"], "refused");
        assert_eq!(data["pid"], 7);
        assert_eq!(data["window_id"], 9);
        let text = data["reason"].as_str().unwrap();
        assert!(text.contains("Open Location"), "{text}");
        assert!(text.contains("type_text"), "{text}");
        assert!(text.contains("press_key return"), "{text}");
        // `page` only reads since the wp1i sync; acting on a Safari page goes
        // through element actions, which the typed browser tools do not cover.
        assert!(
            !text.contains("act on the page itself use the page tool"),
            "{text}"
        );
        // Any mention of the page tool is its read form, and acting names
        // element actions.
        assert_eq!(
            text.matches("page tool").count(),
            text.matches("page tool (get_text, query_dom)").count(),
            "{text}"
        );
        assert!(text.contains("through element actions"), "{text}");
    }

    #[test]
    fn a_listed_file_name_is_a_file_name_cell() {
        let url = Some("file:///Users/me/lab/charlie.bin");
        assert!(is_file_name_cell(Some("charlie.bin"), url, Some(false)));
        assert!(is_file_name_cell(Some("charlie.bin"), url, None));
    }

    #[test]
    fn a_finder_rename_publishes_a_confirmed_system_api_record() {
        let record = super::rename_record();
        assert!(record.validate().is_ok());
        let path = std::path::Path::new("/tmp/a.txt");
        let ok = super::finder_rename_result(7, 42, path, "b.txt", Ok(Ok("/tmp/b.txt".into())));
        assert_eq!(ok.is_error, None);
        assert!(ok.action_record.is_some());
        let refused = super::finder_rename_result(
            7,
            42,
            path,
            "b.txt",
            Ok(Err(crate::apple_events::ScriptRefusal {
                code: "automation_denied",
                reason: "off".into(),
            })),
        );
        assert_eq!(refused.is_error, Some(true));
        let data = refused.structured_content.unwrap();
        assert_eq!(data["code"], "file_name_needs_rename");
        assert_eq!(data["cause"], "automation_denied");
        let refused = super::finder_rename_result(
            7,
            42,
            path,
            "b.txt",
            Ok(Err(crate::apple_events::ScriptRefusal {
                code: "automation_consent_required",
                reason: "Grant Finder access in System Settings > Privacy & Security > Automation"
                    .into(),
            })),
        );
        assert_eq!(refused.is_error, Some(true));
        let data = refused.structured_content.unwrap();
        assert_eq!(data["code"], "automation_consent_required");
        assert_eq!(data["cause"], "automation_consent_required");
        assert_eq!(data["effect"], "refused");
        assert_eq!(
            data["reason"],
            "Grant Finder access in System Settings > Privacy & Security > Automation"
        );
    }

    #[test]
    fn rename_editor_and_ordinary_fields_stay_writable() {
        let url = Some("file:///Users/me/lab/charlie.bin");
        // Finder's inline rename editor is focused while editing.
        assert!(!is_file_name_cell(Some("charlie.bin"), url, Some(true)));
        // A plain text field names no file.
        assert!(!is_file_name_cell(None, None, Some(false)));
        assert!(!is_file_name_cell(Some(""), url, Some(false)));
        assert!(!is_file_name_cell(Some("charlie.bin"), None, Some(false)));
        assert!(!is_file_name_cell(
            Some("page"),
            Some("https://example.com/page"),
            None
        ));
    }

    #[test]
    fn get_info_name_field_is_refused_and_its_neighbours_are_not() {
        const FINDER: Option<&str> = Some("com.apple.finder");
        // (bundle id, role, AXIdentifier, AXFocused, refused). Identifiers are
        // the ones Finder reported on macOS 26.4.
        let cases = [
            (FINDER, "AXTextField", Some("Name"), Some(false), true),
            (FINDER, "AXTextField", Some("Name"), None, true),
            // A real click starts an edit session; Return then commits an
            // AXValue write, so the focused field stays writable.
            (FINDER, "AXTextField", Some("Name"), Some(true), false),
            // The "Name & Extension" disclosure triangle shares the identifier.
            (FINDER, "AXDisclosureTriangle", Some("Name"), None, false),
            // Tags field, list inline rename editor, list name cell.
            (FINDER, "AXTextField", Some("_NS:34"), None, false),
            (
                FINDER,
                "AXTextField",
                Some("ShrinkToFit Text Field"),
                Some(true),
                false,
            ),
            (FINDER, "AXTextField", None, Some(false), false),
            (FINDER, "AXTextArea", Some("Comments"), None, false),
            // The same field shape in another app.
            (
                Some("com.example.notes"),
                "AXTextField",
                Some("Name"),
                None,
                false,
            ),
            (None, "AXTextField", Some("Name"), None, false),
        ];
        for (bundle, role, identifier, focused, refused) in cases {
            assert_eq!(
                is_get_info_name_field(bundle, Some(role), identifier, focused),
                refused,
                "{bundle:?} {role} {identifier:?} {focused:?}"
            );
        }
    }

    #[test]
    fn get_info_refusal_names_the_foreground_route() {
        let result = file_name_needs_rename(7, 42, GET_INFO_RENAME_ROUTE);
        let data = result.structured_content.unwrap();
        assert_eq!(data["code"], "file_name_needs_rename");
        let reason = data["reason"].as_str().unwrap();
        for needed in [
            "Get Info",
            "nothing was written",
            "screenshot pixels",
            "capture_id",
            "cmd+a",
            "type_text",
            "return",
            "delivery_mode:\"foreground\"",
        ] {
            assert!(reason.contains(needed), "missing {needed:?}: {reason}");
        }
    }

    #[test]
    fn an_unchanged_read_back_is_not_applied_but_an_idempotent_one_is_fine() {
        // Read-back still shows the old value: not applied.
        let (verified, changed) =
            classify_write(Some("pending"), Some("pending"), "matched", false);
        assert!(write_not_applied(verified, changed));
        // Already held the requested value: idempotent, applied.
        let (verified, changed) =
            classify_write(Some("matched"), Some("matched"), "matched", false);
        assert!(!write_not_applied(verified, changed));
        // The app reformatted the value: it moved, so it is not "not applied".
        let (verified, changed) = classify_write(Some(""), Some("1,248.60"), "1248.6", false);
        assert!(!write_not_applied(verified, changed));
        // Unreadable before or after: cannot tell.
        let (verified, changed) = classify_write(None, Some("x"), "y", false);
        assert!(!write_not_applied(verified, changed));
        let refusal = not_applied_result(4, true);
        assert_eq!(refusal.is_error, Some(true));
        let data = refusal.structured_content.unwrap();
        assert_eq!(data["code"], "write_not_applied");
        assert_eq!(data["effect"], "not_applied");
    }

    #[test]
    fn file_name_refusal_names_the_rename_route() {
        let result = file_name_needs_rename(7, 42, LIST_RENAME_ROUTE);
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.unwrap();
        assert_eq!(data["code"], "file_name_needs_rename");
        assert_eq!(data["effect"], "refused");
        assert_eq!(
            (data["pid"].as_i64(), data["window_id"].as_u64()),
            (Some(7), Some(42))
        );
        let reason = data["reason"].as_str().unwrap();
        for needed in [
            "never the file",
            "nothing was written",
            "return",
            "cmd+a",
            "type_text",
            "desktop",
        ] {
            assert!(reason.contains(needed), "missing {needed:?}: {reason}");
        }
    }

    #[test]
    fn a_calc_cell_write_publishes_a_background_key_record() {
        use cua_driver_core::action_record::ActionEffect;
        assert_eq!(calc_cell_record(true).effect, ActionEffect::Confirmed);
        assert_eq!(calc_cell_record(false).effect, ActionEffect::Unverifiable);
    }

    #[test]
    fn unreadable_value_reports_neither_verified_nor_changed() {
        // AXValue is not exposed: the write can be neither confirmed nor denied,
        // so the tool must not claim success on the return code alone.
        assert_eq!(
            classify_write(Some("old"), None, "new", false),
            (None, None)
        );
    }

    #[test]
    fn matching_read_back_verifies_the_write() {
        assert_eq!(
            classify_write(Some("old"), Some("new"), "new", false),
            (Some(true), Some(true))
        );
    }

    #[test]
    fn echoed_but_wrong_value_fails_verification() {
        // Web content behind an AXWebArea accepts the write and echoes a value
        // the renderer never took. A success return code must not be reported
        // as a verified write.
        assert_eq!(
            classify_write(Some("old"), Some("old"), "new", false),
            (Some(false), Some(false))
        );
    }

    #[test]
    fn idempotent_write_is_verified_but_unchanged() {
        assert_eq!(
            classify_write(Some("same"), Some("same"), "same", false),
            (Some(true), Some(false))
        );
    }

    #[test]
    fn numeric_controls_compare_numerically() {
        // AXSlider reports "25.0" for a requested "25".
        assert_eq!(
            classify_write(Some("10"), Some("25.000000001"), "25", true),
            (Some(true), Some(true))
        );
    }

    #[test]
    fn numeric_text_is_not_normalised_on_a_text_target() {
        assert_eq!(
            classify_write(Some("old"), Some("7"), "007", false),
            (Some(false), Some(true))
        );
    }

    #[test]
    fn missing_before_still_verifies_numeric_after() {
        assert_eq!(
            classify_write(None, Some("25.0"), "25", true),
            (Some(true), None)
        );
    }

    #[test]
    fn a_field_that_keeps_its_value_settles_after_the_quiet_period() {
        let t0 = std::time::Instant::now();
        let mut settle = FieldSettle::new(Some("hello".into()), t0);
        assert!(!settle.observe(t0 + Duration::from_millis(25), Some("hello")));
        assert!(!settle.observe(t0 + Duration::from_millis(125), Some("hello")));
        assert!(settle.can_settle());
        assert!(settle.observe(t0 + FIELD_QUIET, Some("hello")));
    }

    #[test]
    fn a_field_that_changes_after_the_write_never_settles() {
        let t0 = std::time::Instant::now();
        let mut settle = FieldSettle::new(Some("hello".into()), t0);
        assert!(!settle.observe(t0 + Duration::from_millis(50), Some("HELLO")));
        // Changing back does not restart the clock: the field is not quiet.
        assert!(!settle.observe(t0 + Duration::from_millis(400), Some("hello")));
    }

    #[test]
    fn an_unreadable_or_unknown_field_never_settles() {
        let t0 = std::time::Instant::now();
        let mut lost = FieldSettle::new(Some("hello".into()), t0);
        assert!(!lost.observe(t0 + Duration::from_millis(50), None));
        assert!(!lost.observe(t0 + Duration::from_millis(400), Some("hello")));
        assert!(!lost.can_settle());
        let mut unknown = FieldSettle::new(None, t0);
        assert!(!unknown.observe(t0 + Duration::from_millis(400), None));
    }

    fn outcome(
        detail: &str,
        verified: Option<bool>,
        committed: Option<ActionCommit>,
    ) -> SetValueOutcome {
        SetValueOutcome {
            detail: detail.to_owned(),
            value: None,
            verified,
            changed: Some(true),
            committed,
            path: "ax",
            delivered: None,
            not_applied: false,
            document_edited: None,
            maybe_landed: false,
            verification_withheld: false,
        }
    }

    #[test]
    fn web_content_ax_echo_is_never_reported_as_verified() {
        let mut outcome = outcome("Set value.", Some(true), Some(ActionCommit::Committed));
        apply_surface_trust(&mut outcome, true);
        assert_eq!(outcome.verified, Some(false));
        assert_eq!(outcome.changed, None);
        assert!(outcome.detail.contains("not trusted for web content"));
    }

    /// On web content an unchanged read-back is reported as unverifiable, so
    /// autosubmit must use the outcome itself: Return would submit the old text.
    #[tokio::test]
    async fn autosubmit_skips_return_after_a_web_write_that_did_not_apply() {
        let write_not_applied = true;
        let result = super::set_value_tool_result(
            Ok(Ok(SetValueOutcome {
                detail: "✅ Set value.".to_owned(),
                value: None,
                verified: Some(false),
                changed: Some(false),
                committed: None,
                path: "ax",
                delivered: None,
                not_applied: write_not_applied,
                document_edited: None,
                maybe_landed: false,
                verification_withheld: false,
            })),
            true,
            String::new(),
            42,
            3,
        );
        assert_eq!(
            result.structured_content.as_ref().unwrap()["effect"],
            "unverifiable"
        );
        let result = super::super::set_value_autosubmit::finish(
            true,
            42,
            result,
            write_not_applied,
            false,
            false,
            |_, _| async { panic!("Return after a write that did not apply") },
        )
        .await;
        let note = result.structured_content.unwrap()["note"].clone();
        assert!(
            note.as_str().unwrap().contains("Return was not posted"),
            "{note}"
        );
    }

    #[tokio::test]
    async fn autosubmit_preserves_native_not_applied_error() {
        let result = not_applied_result(3, false);
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content.as_ref().unwrap()["code"],
            "write_not_applied"
        );
        let before = serde_json::to_value(&result).unwrap();
        let after = super::super::set_value_autosubmit::finish(
            true,
            42,
            result,
            true,
            false,
            false,
            |_, _| async { panic!("Return after a native write that did not apply") },
        )
        .await;
        assert_eq!(serde_json::to_value(&after).unwrap(), before);
    }

    #[test]
    fn native_read_back_remains_trusted() {
        let mut outcome = outcome("Set value.", Some(true), Some(ActionCommit::Committed));
        apply_surface_trust(&mut outcome, false);
        assert_eq!(outcome.verified, Some(true));
        assert_eq!(outcome.changed, Some(true));
        assert_eq!(outcome.detail, "Set value.");
    }

    #[test]
    fn editable_text_roles_require_exact_focus_before_value_writes() {
        for role in [
            "AXTextField",
            "AXTextArea",
            "AXSearchField",
            "AXSecureTextField",
            "AXComboBox",
        ] {
            assert!(text_value_role_requires_exact_focus(role), "{role}");
        }
        for role in ["AXSlider", "AXStepper", "AXPopUpButton", "AXButton"] {
            assert!(!text_value_role_requires_exact_focus(role), "{role}");
        }
    }

    #[test]
    fn unverified_result_does_not_keep_a_success_checkmark() {
        let mut result = outcome(
            "✅ Set AXValue on [4] AXTextField.",
            Some(false),
            Some(ActionCommit::NotCommitted),
        );
        apply_verification_label(&mut result);
        assert_eq!(
            result.detail,
            "📨 Sent (unverified) AXValue on [4] AXTextField."
        );

        let mut typed = outcome(
            "✅ Typed 4 character(s) into [4] AXTextField.",
            Some(false),
            Some(ActionCommit::Unproven),
        );
        apply_verification_label(&mut typed);
        assert_eq!(
            typed.detail,
            "📨 Sent (unverified) 4 character(s) into [4] AXTextField."
        );
    }

    /// kitty applied the write but shows no text while unfocused: the blank
    /// read-back is unverifiable, not a write the app refused.
    #[test]
    fn a_blank_terminal_read_back_is_unverifiable_not_unapplied() {
        let (verified, changed) = classify_write(Some(""), Some(""), "ax-test", false);
        assert!(write_not_applied(verified, changed));
        let (verified, changed) = honest_verdict(verified, changed, true);
        assert_eq!((verified, changed), (None, None));
        assert!(!write_not_applied(verified, changed));
        let (verified, changed) = classify_write(Some(""), Some(""), "x", false);
        assert_eq!(
            honest_verdict(verified, changed, false),
            (verified, changed)
        );
    }

    /// Only a terminal that commits AXValue writes gets the blank pass:
    /// Terminal.app and iTerm2 drop the write, so theirs stays not applied.
    #[test]
    fn a_blank_read_back_stays_not_applied_outside_kitty() {
        assert!(blank_ax_value_terminal(
            "net.kovidgoyal.kitty",
            Some(""),
            Some("")
        ));
        for bundle in [
            "com.apple.Terminal",
            "com.googlecode.iterm2",
            "com.apple.TextEdit",
        ] {
            let blank = blank_ax_value_terminal(bundle, Some(""), Some(""));
            assert!(!blank, "{bundle}");
            let (verified, changed) = classify_write(Some(""), Some(""), "ls", false);
            let (verified, changed) = honest_verdict(verified, changed, blank);
            assert!(write_not_applied(verified, changed), "{bundle}");
        }
    }

    #[test]
    fn a_binding_target_field_is_written_by_typing() {
        assert_eq!(
            write_plan("AXTextField", "", &["AXConfirm".to_owned()], "name.txt"),
            WritePlan::Retype("tab")
        );
        assert_eq!(
            write_plan("AXTextField", "", &[], "name.txt"),
            WritePlan::Retype("tab")
        );
        assert_eq!(
            write_plan("AXSecureTextField", "", &[], "name.txt"),
            WritePlan::ValueOnly
        );
        assert_eq!(
            write_plan("AXTextField", "AXSecureTextField", &[], "secret"),
            WritePlan::ValueOnly
        );
    }

    #[test]
    fn a_value_keystrokes_cannot_carry_keeps_the_ax_value_route() {
        for value in ["\n", " \tΩ café\n", "a\rb"] {
            assert_eq!(
                write_plan("AXTextField", "", &["AXConfirm".to_owned()], value),
                WritePlan::ValueThenConfirm,
                "{value:?}"
            );
        }
        assert_eq!(
            write_plan("AXTextField", "", &[], ""),
            WritePlan::Retype("tab"),
            "an empty value is delivered as a deletion, which is typeable"
        );
    }

    #[test]
    fn a_search_field_keeps_the_ax_value_route() {
        assert_eq!(
            write_plan(
                "AXTextField",
                "AXSearchField",
                &["AXConfirm".to_owned()],
                "name.txt"
            ),
            WritePlan::ValueThenConfirm
        );
        assert_eq!(
            write_plan("AXSearchField", "", &[], "name.txt"),
            WritePlan::ValueThenKey("return")
        );
        assert_eq!(
            write_plan("AXComboBox", "", &[], "name.txt"),
            WritePlan::ValueThenKey("tab")
        );
    }

    #[test]
    fn controls_without_an_editing_pipeline_report_no_commit() {
        assert_eq!(
            write_plan("AXSlider", "", &[], "name.txt"),
            WritePlan::ValueOnly
        );
        assert_eq!(
            write_plan("AXCheckBox", "", &[], "name.txt"),
            WritePlan::ValueOnly
        );
        let (committed, detail) = commit_written_value(
            std::ptr::null_mut(),
            0,
            0,
            "value",
            false,
            WritePlan::ValueOnly,
        );
        assert_eq!(committed, None, "a slider write has nothing to commit");
        assert!(detail.is_empty());
    }

    #[test]
    fn a_text_area_write_is_reported_as_uncommitted() {
        let plan = write_plan("AXTextArea", "", &[], "name.txt");
        assert!(matches!(plan, WritePlan::Blocked(_)), "{plan:?}");
        let (committed, detail) =
            commit_written_value(std::ptr::null_mut(), 0, 0, "value", false, plan);
        assert_eq!(committed, Some(ActionCommit::NotCommitted));
        assert!(detail.contains("Not committed"), "{detail}");
    }

    #[test]
    fn only_a_native_app_field_gets_keystroke_plans() {
        use super::super::type_text::WebAreaClassification as Area;
        assert_eq!(
            text_field_host(false, Area::NonWebContent),
            TextFieldHost::NativeApp
        );
        assert_eq!(
            text_field_host(true, Area::NonWebContent),
            TextFieldHost::Browser,
            "a browser's address bar sits outside its web area"
        );
        for area in [
            Area::WebContent,
            Area::Incomplete,
            Area::WindowFocusUnavailable,
        ] {
            assert_eq!(
                text_field_host(false, area),
                TextFieldHost::NotProvenNative,
                "{area:?}"
            );
        }

        for plan in [WritePlan::Retype("tab"), WritePlan::ValueThenKey("return")] {
            assert_eq!(
                keystrokes_for_host(plan.clone(), TextFieldHost::NativeApp),
                plan
            );
            for host in [TextFieldHost::Browser, TextFieldHost::NotProvenNative] {
                let kept = keystrokes_for_host(plan.clone(), host);
                assert!(
                    matches!(kept, WritePlan::Unprovable(_)),
                    "{host:?} must not be sent keys: {kept:?}"
                );
            }
        }
        for host in [TextFieldHost::Browser, TextFieldHost::NotProvenNative] {
            assert_eq!(
                keystrokes_for_host(WritePlan::ValueThenConfirm, host),
                WritePlan::ValueThenConfirm
            );
            assert_eq!(
                keystrokes_for_host(WritePlan::ValueOnly, host),
                WritePlan::ValueOnly
            );
        }
    }

    #[test]
    fn a_web_content_write_is_unproven_not_uncommitted() {
        let (committed, detail) = commit_written_value(
            std::ptr::null_mut(),
            0,
            0,
            "value",
            false,
            WritePlan::Unprovable("the page echoes the write".to_owned()),
        );
        assert_eq!(committed, Some(ActionCommit::Unproven));
        assert!(detail.contains("Commit unproven"), "{detail}");
    }

    #[test]
    fn the_old_text_is_deleted_first_only_when_a_key_could_not_be_seen() {
        assert!(
            needs_clear_first("a", "ab"),
            "old text reads as the first key"
        );
        assert!(needs_clear_first("old", ""), "an empty value is a deletion");
        assert!(!needs_clear_first("a", "b"), "a formatter may reject empty");
        assert!(!needs_clear_first("ab", "a"));
        assert!(!needs_clear_first("", "a"));
        assert!(!needs_clear_first("", ""));
    }

    #[test]
    fn only_a_typed_ended_edit_is_a_commit() {
        let (committed, detail) = judge_commit(true, Some(true), false, "AXConfirm");
        assert_eq!(committed, Some(ActionCommit::Unproven));
        assert!(detail.contains("Commit unproven"), "{detail}");

        assert_eq!(
            judge_commit(true, Some(true), false, "tab").0,
            Some(ActionCommit::Unproven)
        );
        assert_eq!(
            judge_commit(true, Some(true), true, "tab").0,
            Some(ActionCommit::Committed)
        );
        assert_eq!(
            judge_commit(true, Some(false), true, "tab").0,
            Some(ActionCommit::NotCommitted)
        );
        assert_eq!(
            judge_commit(false, Some(false), false, "tab").0,
            Some(ActionCommit::NotCommitted)
        );
        assert_eq!(
            judge_commit(true, None, true, "tab").0,
            Some(ActionCommit::Unproven),
            "an unreadable value after the gesture is not a failed commit"
        );
    }

    #[test]
    fn a_refused_retype_falls_back_to_an_advertised_confirm() {
        assert_eq!(
            refused_keystroke_plan(
                &WritePlan::Retype("tab"),
                &["AXShowMenu".to_owned(), "AXConfirm".to_owned()],
            ),
            Some(WritePlan::ValueThenConfirm)
        );
        assert_eq!(refused_keystroke_plan(&WritePlan::Retype("tab"), &[]), None);
        assert_eq!(
            refused_keystroke_plan(&WritePlan::ValueThenKey("tab"), &["AXConfirm".to_owned()]),
            None
        );
    }
}

#[cfg(test)]
mod restore_cleanup_tests {
    use super::attach_restore_cleanup;
    use super::minimized_restore::RestoreReport;
    use cua_driver_core::protocol::ToolResult;

    #[test]
    fn every_restore_result_carries_its_cleanup() {
        let error = attach_restore_cleanup(
            ToolResult::error("set_value failed: x"),
            RestoreReport::ReminimizeNotConfirmed(Some(false)),
            "",
        );
        assert_eq!(
            error.structured_content.as_ref().expect("structured")["restore_cleanup"],
            "reminimize_not_confirmed"
        );
        // The error's own text reaches structured-only clients too.
        assert!(
            error.structured_content.as_ref().expect("structured")["message"]
                .as_str()
                .is_some_and(|m| m.contains("set_value failed: x"))
        );
        let refusal = attach_restore_cleanup(
            ToolResult::error("refused").with_structured(serde_json::json!({"code": "c"})),
            RestoreReport::ReminimizeNotConfirmed(Some(false)),
            "Key focus went back to the app's previous window.",
        );
        let structured = refusal.structured_content.as_ref().expect("structured");
        assert_eq!(structured["code"], "c");
        assert_eq!(structured["restore_cleanup"], "reminimize_not_confirmed");
        let note = structured["restore_note"]
            .as_str()
            .expect("structured note");
        assert!(note.contains("minimizing it again") && note.contains("went back"));
        let texts: Vec<String> = refusal
            .content
            .iter()
            .filter_map(|c| match c {
                cua_driver_core::protocol::Content::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(texts
            .iter()
            .any(|t| t.contains("minimizing it again") && t.contains("went back")));
        // Already described in the text: not repeated.
        let once = attach_restore_cleanup(
            ToolResult::text(format!("ok. {}", RestoreReport::Reminimized.describe())),
            RestoreReport::Reminimized,
            "",
        );
        assert_eq!(once.content.len(), 1);
        for prior in [
            cua_driver_core::mutation::PriorInput::None,
            cua_driver_core::mutation::PriorInput::MayHaveDelivered,
        ] {
            let refusal = super::account_prior_restore(
                super::super::pre_dispatch_refusal("window_not_key", "AXValue was not written"),
                prior,
            );
            let fields = refusal.structured_content.as_ref().unwrap();
            if prior == cua_driver_core::mutation::PriorInput::None {
                assert_eq!(fields["effect"], "refused");
                assert_eq!(fields["dispatched"], false);
            } else {
                assert_eq!(fields["effect"], "unverifiable");
                assert!(fields.get("dispatched").is_none());
                assert_eq!(
                    refusal.disposition,
                    Some(cua_driver_contract::ErrorDisposition::SUSPECTED_NOOP)
                );
            }
        }
    }
}

#[cfg(test)]
mod ladder_tests {
    use super::*;
    use crate::ax::bindings::{kAXErrorCannotComplete, kAXErrorIllegalArgument};
    use std::collections::VecDeque;

    struct Fake {
        reads: VecDeque<ValueObs>,
        last: ValueObs,
        settable: Settable,
        writes: Vec<&'static str>,
        payloads: Vec<String>,
        results: VecDeque<i32>,
        steps: VecDeque<i32>,
        pauses: usize,
    }
    impl Fake {
        fn new(before: ValueObs) -> Self {
            Self {
                reads: VecDeque::from([before.clone()]),
                last: before,
                settable: Settable::Yes,
                writes: vec![],
                payloads: vec![],
                results: VecDeque::new(),
                steps: VecDeque::new(),
                pauses: 0,
            }
        }
        fn read(mut self, value: ValueObs) -> Self {
            self.reads.push_back(value);
            self
        }
        fn result(mut self, code: i32) -> Self {
            self.results.push_back(code);
            self
        }
        fn step_result(mut self, code: i32) -> Self {
            self.steps.push_back(code);
            self
        }
        fn unsettable(mut self) -> Self {
            self.settable = Settable::No;
            self
        }
    }
    impl AxValueOps for Fake {
        fn read_typed(&mut self) -> ValueRead {
            if let Some(v) = self.reads.pop_front() {
                self.last = v;
            }
            ValueRead::Allowed(self.last.clone())
        }
        fn query_settable(&mut self) -> Settable {
            self.settable
        }
        fn set_number(&mut self, value: f64) -> i32 {
            self.writes.push("number");
            self.payloads.push(value.to_string());
            self.results.pop_front().unwrap_or(kAXErrorSuccess)
        }
        fn set_string(&mut self, value: &str) -> i32 {
            self.writes.push("string");
            self.payloads.push(value.to_owned());
            self.results.pop_front().unwrap_or(kAXErrorSuccess)
        }
        fn perform_step(&mut self, _: &str) -> i32 {
            self.writes.push("step");
            self.steps.pop_front().unwrap_or(kAXErrorSuccess)
        }
        fn settle_pause(&mut self) {
            self.pauses += 1;
        }
    }
    fn run(f: &mut Fake, request: &str, can_step: bool, secure: bool) -> LadderOutcome {
        write_value_ladder(
            f,
            request,
            &LadderContext {
                secure,
                can_step,
                role: "AXUnknown",
            },
        )
    }
    fn num(n: f64) -> ValueObs {
        ValueObs::Number(n)
    }
    fn text(s: &str) -> ValueObs {
        ValueObs::Text(s.into())
    }

    #[test]
    fn an_uncertain_write_is_never_followed_by_another_mutation() {
        let mut f = Fake::new(num(0.)).result(kAXErrorCannotComplete);
        let out = run(&mut f, "5", true, false);
        assert_eq!(f.writes, ["number"]);
        assert!(out.maybe_landed);
        assert!(!out.not_applied);
    }
    #[test]
    fn a_delayed_apply_after_an_uncertain_write_gets_no_second_write() {
        let mut f = Fake::new(num(0.))
            .read(num(0.))
            .read(num(5.))
            .result(kAXErrorCannotComplete);
        let out = run(&mut f, "5", true, false);
        assert_eq!(f.writes, ["number"]);
        assert!(out.maybe_landed);
        assert_eq!(out.verified, Some(true));
    }
    #[test]
    fn unsettable_numeric_with_step_actions_steps_only() {
        let mut f = Fake::new(num(0.))
            .unsettable()
            .read(num(1.))
            .read(num(2.))
            .read(num(2.));
        let out = run(&mut f, "2", true, false);
        assert_eq!(f.writes, ["step", "step"]);
        assert!(out.reached);
        assert_eq!(out.steps_maybe_landed, 2);
    }
    #[test]
    fn an_unsettable_numeric_without_step_actions_never_steps() {
        let mut f = Fake::new(num(0.)).unsettable().read(num(2.));
        let out = run(&mut f, "2", false, false);
        assert_eq!(f.writes, ["number"]);
        assert!(!out.stepped);
        assert_eq!(out.steps_sent, 0);
    }
    #[test]
    fn a_failed_settable_query_never_steps() {
        let mut f = Fake::new(num(0.)).result(kAXErrorCannotComplete);
        f.settable = Settable::Unknown(kAXErrorCannotComplete);
        let out = run(&mut f, "2", true, false);
        assert_eq!(f.writes, ["number"]);
        assert!(out.maybe_landed);
    }
    #[test]
    fn settable_slider_gets_one_absolute_write() {
        let mut f = Fake::new(num(0.)).read(num(2.));
        let out = run(&mut f, "2", true, false);
        assert_eq!(f.writes, ["number"]);
        assert_eq!(out.verified, Some(true));
    }
    #[test]
    fn a_failure_on_a_settable_slider_stops_without_stepping() {
        let mut f = Fake::new(num(0.))
            .result(kAXErrorIllegalArgument)
            .result(kAXErrorIllegalArgument);
        let out = run(&mut f, "2", true, false);
        assert_eq!(f.writes, ["number", "string"]);
        assert!(!out.reached);
    }
    #[test]
    fn a_pending_write_cannot_combine_with_steps() {
        let mut f = Fake::new(num(0.))
            .unsettable()
            .step_result(kAXErrorCannotComplete);
        let out = run(&mut f, "2", true, false);
        assert_eq!(f.writes, ["step"]);
        assert!(out.maybe_landed);
    }
    #[test]
    fn a_known_numeric_value_gets_a_numeric_write() {
        let mut f = Fake::new(num(0.));
        run(&mut f, "5", false, false);
        assert_eq!(f.writes, ["number"]);
    }
    #[test]
    fn a_known_text_value_gets_a_string_write() {
        let mut f = Fake::new(text("0"));
        run(&mut f, "5", false, false);
        assert_eq!(f.writes, ["string"]);
    }
    #[test]
    fn text_zero_value_rejecting_string_never_retries_as_number() {
        let mut f = Fake::new(text("0"))
            .read(text("5"))
            .result(kAXErrorIllegalArgument);
        let out = run(&mut f, "5", false, false);
        assert_eq!(f.writes, ["string"]);
        assert!(!out.reached);
        assert!(out.maybe_landed);
    }
    #[test]
    fn text_role_payload_stays_the_exact_string() {
        let mut f = Fake::new(num(0.)).read(num(1234.));
        write_value_ladder(
            &mut f,
            "001234",
            &LadderContext {
                secure: false,
                can_step: false,
                role: "AXTextField",
            },
        );
        assert_eq!(f.writes, ["string"]);
        assert_eq!(f.payloads, ["001234"]);
    }
    #[test]
    fn text_role_verification_does_not_accept_a_normalised_number() {
        let mut f = Fake::new(num(0.)).read(num(1234.));
        let out = write_value_ladder(
            &mut f,
            "001234",
            &LadderContext {
                secure: false,
                can_step: false,
                role: "AXTextField",
            },
        );
        assert_eq!(out.verified, Some(false));
    }
    #[test]
    fn text_role_rejected_gets_no_numeric_alternate() {
        let mut f = Fake::new(num(0.)).result(kAXErrorIllegalArgument);
        let out = write_value_ladder(
            &mut f,
            "001234",
            &LadderContext {
                secure: false,
                can_step: false,
                role: "AXTextField",
            },
        );
        assert_eq!(f.writes, ["string"]);
        assert_eq!(f.payloads, ["001234"]);
        assert!(!out.reached);
    }
    #[test]
    fn numeric_role_non_numeric_request_is_refused_before_write() {
        for role in ["AXSlider", "AXIncrementor", "AXStepper", "AXScrollBar"] {
            let mut f = Fake::new(text("old"));
            let out = write_value_ladder(
                &mut f,
                "not numeric",
                &LadderContext {
                    secure: false,
                    can_step: true,
                    role,
                },
            );
            assert!(f.writes.is_empty(), "{role}");
            assert!(!out.reached, "{role}");
        }
    }
    #[test]
    fn numeric_role_rejected_gets_one_string_alternate() {
        let mut f = Fake::new(text("old")).result(kAXErrorIllegalArgument);
        let _ = write_value_ladder(
            &mut f,
            "001234",
            &LadderContext {
                secure: false,
                can_step: false,
                role: "AXSlider",
            },
        );
        assert_eq!(f.writes, ["number", "string"]);
        assert_eq!(f.payloads, ["1234", "001234"]);
    }
    #[test]
    fn uncertain_still_stops_every_mutation_for_text_and_numeric_roles() {
        for role in ["AXTextField", "AXSlider"] {
            let mut f = Fake::new(text("old")).result(kAXErrorCannotComplete);
            let out = write_value_ladder(
                &mut f,
                "12",
                &LadderContext {
                    secure: false,
                    can_step: false,
                    role,
                },
            );
            assert_eq!(f.writes.len(), 1, "{role}");
            assert!(out.maybe_landed, "{role}");
        }
    }
    #[test]
    fn number_before_with_non_numeric_request_writes_string_once() {
        let mut f = Fake::new(num(0.));
        run(&mut f, "x", false, false);
        assert_eq!(f.writes, ["string"]);
    }
    #[test]
    fn an_unknown_type_rejected_number_retries_as_string_once() {
        let mut f = Fake::new(ValueObs::OtherType).result(kAXErrorIllegalArgument);
        run(&mut f, "5", false, false);
        assert_eq!(f.writes, ["number", "string"]);
    }
    #[test]
    fn a_rejected_step_stops_and_reports_steps_sent() {
        let mut f = Fake::new(num(0.))
            .unsettable()
            .step_result(kAXErrorIllegalArgument);
        let out = run(&mut f, "5", true, false);
        assert_eq!(f.writes, ["step"]);
        assert_eq!(out.steps_sent, 1);
        assert_eq!(out.steps_maybe_landed, 1);
        assert!(out.maybe_landed);
        assert!(!out.reached);
    }
    #[test]
    fn an_uncertain_step_stops_further_steps() {
        let mut f = Fake::new(num(0.))
            .unsettable()
            .step_result(kAXErrorCannotComplete);
        let out = run(&mut f, "5", true, false);
        assert_eq!(f.writes, ["step"]);
        assert_eq!(out.steps_maybe_landed, 1);
        assert!(out.maybe_landed);
        assert!(!out.reached);
    }
    #[test]
    fn step_size_learns_only_from_applied_steps() {
        let mut f = Fake::new(num(0.))
            .unsettable()
            .read(num(2.))
            .read(num(100.))
            .step_result(kAXErrorSuccess)
            .step_result(kAXErrorCannotComplete);
        let out = run(&mut f, "5", true, false);
        assert_eq!(f.writes, ["step", "step"]);
        assert!(!out.reached);
        assert_eq!(f.reads.len(), 1);
    }
    #[test]
    fn uncertain_then_rejected_keeps_the_warning() {
        let mut f = Fake::new(num(0.))
            .result(kAXErrorCannotComplete)
            .result(kAXErrorIllegalArgument);
        let out = run(&mut f, "5", true, false);
        assert!(out.maybe_landed);
        assert_eq!(f.results.len(), 1);
        assert_eq!(f.writes, ["number"]);
    }
    #[test]
    fn clamp_to_before_stays_unverified() {
        let mut f = Fake::new(num(10.));
        let out = run(&mut f, "20", false, false);
        assert_eq!(out.verified, Some(false));
        assert!(!out.not_applied);
    }
    #[test]
    fn masked_secure_value_is_not_judged_and_not_rewritten() {
        assert!(is_secure_field("AXSecureTextField", None));
        assert!(is_secure_field("AXTextField", Some("AXSecureTextField")));
        assert!(!is_secure_field("AXTextField", None));
        let mut f = Fake::new(text("***"));
        let out = run(&mut f, "5", false, true);
        assert_eq!(f.writes, ["string"]);
        assert_eq!(out.verified, None);
        assert_eq!(f.pauses, 0);
    }
    #[test]
    fn before_equals_target_is_written_once_and_judged_idempotent() {
        let mut f = Fake::new(num(5.));
        let out = run(&mut f, "5", false, false);
        assert_eq!(f.writes, ["number"]);
        assert_eq!((out.verified, out.changed), (Some(true), Some(false)));
    }
    #[test]
    fn applied_write_rereads_three_times_before_not_applied() {
        let mut f = Fake::new(text("old"));
        let out = run(&mut f, "new", false, false);
        assert_eq!(f.pauses, 3);
        assert!(out.not_applied);
    }
    #[test]
    fn secure_fields_skip_rereads() {
        let mut f = Fake::new(text("old"));
        let out = run(&mut f, "new", false, true);
        assert_eq!(f.pauses, 0);
        assert_eq!(out.verified, None);
    }
    #[test]
    fn stepping_success_message_and_half_step_tolerance_unchanged() {
        let mut f = Fake::new(num(0.)).unsettable().read(num(2.)).read(num(2.));
        let out = run(&mut f, "2.9", true, false);
        assert!(out.reached);
        assert_eq!(out.steps_sent, 1);
        let result = finish_ladder(out, std::ptr::null_mut(), 0, 1, "AXSlider", false).unwrap();
        assert!(result
            .detail
            .contains("via AXIncrement/AXDecrement stepping."));
    }
    #[test]
    fn after_uncertain_no_document_keys_are_sent() {
        let mut f = Fake::new(text("old"))
            .read(text("new"))
            .result(kAXErrorCannotComplete);
        let out = run(&mut f, "new", false, false);
        let doc = document_after_ladder(
            &out,
            false,
            || panic!("document keys after uncertain write"),
            || panic!("unexpected document query"),
            || panic!("unexpected document status query"),
        );
        assert_eq!(doc, crate::document_edit::DocumentEdited::NotADocument);
        assert!(out.maybe_landed);
    }

    #[test]
    fn applied_path_still_marks_documents_and_preserves_result_fields() {
        let mut f = Fake::new(text("old")).read(text("new"));
        let out = run(&mut f, "new", false, false);
        let doc = document_after_ladder(
            &out,
            false,
            || crate::document_edit::DocumentEdited::Marked,
            || panic!("unexpected document query"),
            || panic!("unexpected document status query"),
        );
        assert_eq!(doc.structured(), Some(true));
        let value = SetValueOutcome {
            detail: "set".into(),
            value: None,
            verified: out.verified,
            changed: out.changed,
            committed: None,
            path: "ax",
            delivered: None,
            not_applied: out.not_applied,
            document_edited: doc.structured(),
            maybe_landed: out.maybe_landed,
            verification_withheld: out.verification_withheld,
        };
        let result = set_value_tool_result(Ok(Ok(value)), false, String::new(), 0, 1);
        let data = result.structured_content.unwrap();
        assert_eq!(data["effect"], "confirmed");
        assert_eq!(data["verified"], true);
        assert_eq!(data["document_key_edit_sent"], true);
        let refused = not_applied_result(1, false);
        let data = refused.structured_content.unwrap();
        assert_eq!(data["code"], "write_not_applied");
        assert_eq!(data["effect"], "not_applied");
        assert_eq!(data["verified"], false);
    }
    #[test]
    fn uncertain_value_result_remains_unverifiable_and_warns() {
        let mut f = Fake::new(num(0.)).result(kAXErrorCannotComplete);
        let out = run(&mut f, "5", false, false);
        let value = finish_ladder(out, std::ptr::null_mut(), 0, 1, "AXSlider", false).unwrap();
        assert!(value.detail.contains("may have changed"));
        let result = set_value_tool_result(Ok(Ok(value)), false, String::new(), 0, 1);
        let data = result.structured_content.unwrap();
        assert_eq!(data["effect"], "unverifiable");
        assert_eq!(data["verified"], false);
        assert!(data.get("document_key_edit_sent").is_none());
    }
}

#[cfg(test)]
mod secure_read_tests {
    use super::*;
    use crate::ax::label_reader::fake::FakeReader;
    use std::collections::VecDeque;

    struct FakeLadder {
        reader: FakeReader,
    }

    impl AxValueOps for FakeLadder {
        fn read_typed(&mut self) -> ValueRead {
            read_value_if_allowed(&mut self.reader, 0)
        }
        fn query_settable(&mut self) -> Settable {
            Settable::Yes
        }
        fn set_number(&mut self, _: f64) -> i32 {
            kAXErrorSuccess
        }
        fn set_string(&mut self, _: &str) -> i32 {
            kAXErrorSuccess
        }
        fn perform_step(&mut self, _: &str) -> i32 {
            kAXErrorSuccess
        }
        fn settle_pause(&mut self) {}
    }

    struct ScriptedLadder {
        reads: VecDeque<ValueRead>,
        writes: usize,
    }

    struct WithheldStep {
        reads: VecDeque<ValueRead>,
        steps: usize,
    }

    struct ChangingSecurityLadder {
        reader: FakeReader,
        blocked_at: usize,
        calls: usize,
        secure_role: bool,
        step: bool,
        writes: usize,
    }
    impl AxValueOps for ChangingSecurityLadder {
        fn read_typed(&mut self) -> ValueRead {
            self.calls += 1;
            if self.calls >= self.blocked_at {
                if self.secure_role {
                    self.reader.set(0, "AXRole", "AXSecureTextField");
                } else {
                    self.reader.strings.remove(&(0, "AXRole".into()));
                }
            }
            if self.step {
                self.reader
                    .set(0, "AXValue", if self.calls == 1 { "0" } else { "1" });
            }
            match read_value_if_allowed(&mut self.reader, 0) {
                ValueRead::Allowed(ValueObs::Text(text)) if self.step => {
                    ValueRead::Allowed(ValueObs::Number(text.parse().unwrap()))
                }
                value => value,
            }
        }
        fn query_settable(&mut self) -> Settable {
            if self.step {
                Settable::No
            } else {
                Settable::Yes
            }
        }
        fn set_number(&mut self, _: f64) -> i32 {
            self.writes += 1;
            kAXErrorSuccess
        }
        fn set_string(&mut self, _: &str) -> i32 {
            self.writes += 1;
            kAXErrorSuccess
        }
        fn perform_step(&mut self, _: &str) -> i32 {
            self.writes += 1;
            kAXErrorSuccess
        }
        fn settle_pause(&mut self) {}
    }

    #[test]
    fn each_ladder_read_point_classifies_before_requesting_value() {
        for secure_role in [true, false] {
            // Before, post-write, reread, post-step, and reached confirmation.
            for (step, blocked_at) in [(false, 1), (false, 2), (false, 3), (true, 2), (true, 3)] {
                let mut reader = FakeReader::default();
                reader.set(0, "AXRole", if step { "AXSlider" } else { "AXTextField" });
                reader.set(0, "AXValue", "old");
                let mut ops = ChangingSecurityLadder {
                    reader,
                    blocked_at,
                    calls: 0,
                    secure_role,
                    step,
                    writes: 0,
                };
                let _ = write_value_ladder(
                    &mut ops,
                    if step { "1" } else { "new" },
                    &LadderContext {
                        secure: false,
                        can_step: step,
                        role: if step { "AXSlider" } else { "AXTextField" },
                    },
                );
                assert_eq!(
                    ops.calls, blocked_at,
                    "step={step} at={blocked_at} secure={secure_role}"
                );
                assert_eq!(
                    ops.reader
                        .trace
                        .iter()
                        .filter(|(_, name)| name == "AXValue")
                        .count(),
                    blocked_at - 1,
                    "step={step} at={blocked_at} secure={secure_role}"
                );
            }
        }
    }
    impl AxValueOps for WithheldStep {
        fn read_typed(&mut self) -> ValueRead {
            self.reads.pop_front().unwrap_or(ValueRead::Withheld)
        }
        fn query_settable(&mut self) -> Settable {
            Settable::No
        }
        fn set_number(&mut self, _: f64) -> i32 {
            panic!("unexpected absolute write")
        }
        fn set_string(&mut self, _: &str) -> i32 {
            panic!("unexpected absolute write")
        }
        fn perform_step(&mut self, _: &str) -> i32 {
            self.steps += 1;
            kAXErrorSuccess
        }
        fn settle_pause(&mut self) {}
    }

    #[test]
    fn withheld_after_a_step_is_sent_unverifiable_without_further_steps() {
        let mut ops = WithheldStep {
            reads: vec![
                ValueRead::Allowed(ValueObs::Number(0.0)),
                ValueRead::Withheld,
            ]
            .into(),
            steps: 0,
        };
        let out = write_value_ladder(
            &mut ops,
            "2",
            &LadderContext {
                secure: false,
                can_step: true,
                role: "AXSlider",
            },
        );
        assert_eq!(ops.steps, 1);
        assert!(out.verification_withheld);
        assert!(
            out.reached,
            "a sent step must produce an unverifiable outcome"
        );
        assert_eq!(out.verified, None);
    }

    impl AxValueOps for ScriptedLadder {
        fn read_typed(&mut self) -> ValueRead {
            self.reads.pop_front().unwrap_or(ValueRead::Withheld)
        }
        fn query_settable(&mut self) -> Settable {
            Settable::Yes
        }
        fn set_number(&mut self, _: f64) -> i32 {
            self.writes += 1;
            kAXErrorSuccess
        }
        fn set_string(&mut self, _: &str) -> i32 {
            self.writes += 1;
            kAXErrorSuccess
        }
        fn perform_step(&mut self, _: &str) -> i32 {
            panic!("unexpected step")
        }
        fn settle_pause(&mut self) {}
    }

    fn value(s: &str) -> ValueRead {
        ValueRead::Allowed(ValueObs::Text(s.to_owned()))
    }

    #[test]
    fn withheld_verification_is_unverifiable_not_write_not_applied() {
        for reads in [
            vec![ValueRead::Withheld, value("new")],
            vec![value("old"), ValueRead::Withheld],
            vec![value("old"), value("old"), ValueRead::Withheld],
        ] {
            let mut ops = ScriptedLadder {
                reads: reads.into(),
                writes: 0,
            };
            let out = write_value_ladder(
                &mut ops,
                "new",
                &LadderContext {
                    secure: false,
                    can_step: false,
                    role: "AXTextField",
                },
            );
            assert_eq!(ops.writes, 1);
            assert!(out.verification_withheld);
            assert_eq!((out.verified, out.changed), (None, None));
            assert!(!out.not_applied);
        }
    }

    #[test]
    fn ordinary_fields_keep_verification() {
        let mut ops = ScriptedLadder {
            reads: vec![value("old"), value("new")].into(),
            writes: 0,
        };
        let out = write_value_ladder(
            &mut ops,
            "new",
            &LadderContext {
                secure: false,
                can_step: false,
                role: "AXTextField",
            },
        );
        assert_eq!(out.verified, Some(true));
        assert_eq!(out.changed, Some(true));
        assert!(!out.verification_withheld);
    }

    #[test]
    fn set_value_withheld_in_a_document_keeps_the_save_warning() {
        let mut ops = ScriptedLadder {
            reads: vec![ValueRead::Withheld, ValueRead::Withheld].into(),
            writes: 0,
        };
        let out = write_value_ladder(
            &mut ops,
            "new",
            &LadderContext {
                secure: false,
                can_step: false,
                role: "AXTextField",
            },
        );
        let doc = document_after_ladder(
            &out,
            false,
            || panic!("document keys"),
            || panic!("unexpected query"),
            || crate::document_edit::DocumentEdited::NotMarked,
        );
        let outcome = SetValueOutcome {
            detail: format!("set{}", doc.note()),
            value: None,
            verified: out.verified,
            changed: out.changed,
            committed: None,
            path: "ax",
            delivered: None,
            not_applied: out.not_applied,
            document_edited: doc.structured(),
            maybe_landed: out.maybe_landed,
            verification_withheld: out.verification_withheld,
        };
        let result = set_value_tool_result(Ok(Ok(outcome)), false, String::new(), 0, 1);
        let data = result.structured_content.unwrap();
        assert_eq!(data["effect"], "unverifiable");
        assert_eq!(data["verified"], false);
        assert_eq!(data["document_key_edit_sent"], false);
        assert!(result.content.iter().any(|content| matches!(content, cua_driver_core::protocol::Content::Text { text, .. } if text.contains("may keep the old content"))));
    }

    #[test]
    fn set_value_on_a_secure_or_unknown_field_requests_no_value() {
        for role in [Some("AXSecureTextField"), None] {
            let mut reader = FakeReader::default();
            if let Some(role) = role {
                reader.set(0, "AXRole", role);
            }
            reader.set(0, "AXValue", "secret");
            let mut ops = FakeLadder { reader };
            let _ = write_value_ladder(
                &mut ops,
                "replacement",
                &LadderContext {
                    secure: false,
                    can_step: false,
                    role: role.unwrap_or("AXUnknown"),
                },
            );
            assert!(
                !ops.reader.trace.iter().any(|(_, name)| name == "AXValue"),
                "role={role:?}; trace={:?}",
                ops.reader.trace
            );
        }
    }
}

#[cfg(test)]
mod restored_role_tests {
    use super::restored_role_refusal;

    /// A restored-window write reaches only a text field: the popup branch
    /// can post keys, which may not precede the re-minimize (#125).
    #[test]
    fn a_restored_window_write_is_refused_unless_the_role_is_a_text_field() {
        for role in ["AXPopUpButton", "AXCheckBox", "AXSlider", ""] {
            let refusal = restored_role_refusal(true, role).expect("refused");
            assert!(refusal.to_string().contains("not a text field"), "{role}");
        }
        for role in [
            "AXTextField",
            "AXTextArea",
            "AXSearchField",
            "AXSecureTextField",
            "AXComboBox",
        ] {
            assert!(restored_role_refusal(true, role).is_none(), "{role}");
        }
        // A visible window keeps every role's own route.
        assert!(restored_role_refusal(false, "AXPopUpButton").is_none());
    }
}

#[cfg(test)]
mod selectable_row_tests {
    use super::*;
    #[tokio::test]
    async fn dispatch_withheld_verification_does_not_submit() {
        let result = dispatch_set_value(
            true,
            42,
            || {
                (
                    Some("AXTextField".into()),
                    crate::ax::write_outcome::Settable::Yes,
                )
            },
            |_: ()| async {
                (
                    ToolResult::text("set")
                        .with_structured(serde_json::json!({"effect":"unverifiable"})),
                    false,
                    false,
                    true,
                )
            },
            (),
            |_, _| async { panic!("Return after withheld verification") },
        )
        .await;
        let data = result.structured_content.unwrap();
        assert_eq!(data["effect"], "unverifiable");
        assert!(data["note"]
            .as_str()
            .unwrap()
            .contains("Return was not posted"));
    }

    #[tokio::test]
    async fn set_value_refuses_a_selectable_row_before_any_write() {
        use crate::ax::write_outcome::Settable;
        let calls = std::cell::Cell::new(0);
        let document: Box<dyn FnOnce()> = Box::new(|| calls.set(calls.get() + 1));
        let result = dispatch_set_value(
            true,
            0,
            || (Some("AXRow".into()), Settable::No),
            |document: Box<dyn FnOnce()>| async {
                calls.set(calls.get() + 1);
                document();
                (ToolResult::text("ok"), false, false, false)
            },
            document,
            |_, _| async {
                calls.set(calls.get() + 1);
                Ok(true)
            },
        )
        .await;
        assert_eq!(calls.get(), 0);
        assert_eq!(result.is_error, Some(true));
    }

    #[tokio::test]
    async fn baseline_dispatch_calls_write_document_and_return() {
        let calls = std::cell::RefCell::new(Vec::new());
        let document: Box<dyn FnOnce()> = Box::new(|| calls.borrow_mut().push("document"));
        let result = dispatch_set_value(
            true,
            0,
            || {
                (
                    Some("AXButton".into()),
                    crate::ax::write_outcome::Settable::No,
                )
            },
            |document: Box<dyn FnOnce()>| async {
                calls.borrow_mut().push("write");
                document();
                (ToolResult::text("ok"), false, false, false)
            },
            document,
            |_, _| async {
                calls.borrow_mut().push("return");
                Ok(true)
            },
        )
        .await;
        assert_ne!(result.is_error, Some(true));
        assert_eq!(*calls.borrow(), ["write", "document", "return"]);
    }
}
