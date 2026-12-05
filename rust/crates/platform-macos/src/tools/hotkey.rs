// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::goat::action_latency as latency;

use async_trait::async_trait;
use cua_driver_contract::HotkeyInput;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use libc;
use serde_json::Value;
use std::sync::Arc;

use crate::apps;
use crate::focus_guard;
use crate::window_change_detector::WindowChangeDetector;
use cua_driver_core::security_prompt::PromptInput;

use super::ToolState;

pub struct HotkeyTool {
    state: Arc<ToolState>,
    #[cfg(test)]
    test_delivery: Option<Arc<TestDelivery>>,
}

#[cfg(test)]
type TestDelivery = dyn Fn(
        &str,
        &[&str],
        Option<std::time::Duration>,
        &crate::input::key_hold::HoldControl,
    ) -> anyhow::Result<()>
    + Send
    + Sync;

impl HotkeyTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self {
            state,
            #[cfg(test)]
            test_delivery: None,
        }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "hotkey".into(),
        description:
            "Press a key combination, e.g. `[\"cmd\", \"c\"]`: modifiers (cmd/command, shift, option/alt, \
                ctrl/control, fn) first, then one non-modifier key from the `press_key` vocabulary. It does not \
                raise the window.\n\
                • `background` (default): posts the combo to the target pid as trusted input (Chromium/Electron \
                may drop it; use foreground for future actions when needed); with an AX target, that element \
                is focused first. When the combo is a menu item's \
                key equivalent (cmd+s, cmd+w, ...) in a native app, a window-only request uses the same \
                menu chord route as press_key, including frontmost apps. Disabled Save uses the scripting \
                route for a document window using Apple Events and per-app Automation consent; macOS may show \
                its first-use consent prompt, and denied permission refuses the save. With --no-automation-prompts, \
                missing consent refuses with `automation_consent_required`. Another disabled item can fall back to keys after validation; \
                an element-targeted menu request can instead be refused.\n\
                • `foreground`: briefly fronts the window so native menu key equivalents dispatch, then restores \
                the prior frontmost app; with an AX target or x,y the focused field receives the chord (native \
                Chromium fields such as the omnibox need this). Requires window_id.\n\
                The result is `effect:\"unverifiable\"` (no read-back). A combo does not focus a text field: for \
                a backgrounded Electron input, pixel-click it first. Paste: `clipboard_write`, then \
                `clipboard_read` to check its types (and text) before selecting or replacing editor content; \
                send cmd+v only after that check succeeds."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "required": ["keys"],
            "properties": {
                "session": cua_driver_core::tool_schema::session_schema(),
                "pid": { "type": "integer", "description": "Target process ID. Required with x, y; optional with element_token (the token carries the pid)." },
                "duration_ms": { "type": "integer", "minimum": 0, "maximum": 30000, "description": "Key-down hold in milliseconds; omitted uses the configured key gap." },
                "keys": {
                    "type": "array",
                    "items": { "type": "string" },
                    "minItems": 2,
                    "description": "Modifier(s) and one non-modifier key, e.g. [\"cmd\", \"c\"]."
                },
                "x": { "type": "number", "description": "Screenshot-pixel X — the element px action form: pixel-click there to focus, then send the combo (so e.g. Cmd+V pastes into that field). Pass with y. Use for Chromium/Electron surfaces the background combo can't reach." },
                "y": { "type": "number", "description": "Screenshot-pixel Y (see x)." },
                "window_id": {
                    "type": "integer",
                    "description": "Target window. Required for delivery_mode:\"foreground\" (the NSMenu activation needs a window). Does NOT itself raise the window — raising is gated on delivery_mode."
                },
                "element_token": cua_driver_core::tool_schema::element_token_schema(),
                "scope": { "type": "string", "enum": ["window", "desktop"], "default": "window", "description": "Use desktop with no pid/window_id to send the chord to the frontmost application." },
                "delivery_mode": cua_driver_core::tool_schema::delivery_mode_schema()
            },
            "additionalProperties": false
        }),
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    })
}

/// Cmd+V and its paste variants (Cmd+Shift+V, Cmd+Opt+Shift+V).
fn is_paste_combo(modifiers: &[String], key: &str) -> bool {
    key.eq_ignore_ascii_case("v")
        && modifiers.iter().any(|m| {
            matches!(
                m.to_ascii_lowercase().as_str(),
                "cmd" | "command" | "meta" | "super"
            )
        })
}

/// Modifier key names — split the keys array into modifiers + base key.
fn is_modifier(k: &str) -> bool {
    matches!(
        k.to_lowercase().as_str(),
        "cmd"
            | "command"
            | "super"
            | "meta"
            | "win"
            | "shift"
            | "option"
            | "alt"
            | "ctrl"
            | "control"
            | "fn"
    )
}

const HOTKEY_FOCUS_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);
const HOTKEY_FOCUS_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

pub(super) async fn run_hotkey_owned<L, S, F, R>(
    lease: L,
    scope: S,
    control: Arc<crate::input::key_hold::HoldControl>,
    work: F,
) -> Result<R, tokio::task::JoinError>
where
    L: Send + 'static,
    S: Send + 'static,
    F: FnOnce(Arc<crate::input::key_hold::HoldControl>, &mut S) -> R + Send + 'static,
    R: Send + 'static,
{
    super::key_delivery_guard::run_owned(lease, scope, control, work).await
}

fn focus_hotkey_element(pid: i32, element_ptr: usize) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + HOTKEY_FOCUS_TIMEOUT;
    focus_with_retry(
        || crate::input::ax_actions::focus_element(element_ptr),
        || crate::input::ax_actions::is_element_focused(pid, element_ptr),
        || std::time::Instant::now() >= deadline,
        || std::thread::sleep(HOTKEY_FOCUS_POLL_INTERVAL),
    )
}

/// #279.1: a focus write that came back with an error the app may clear on
/// its own (busy, a transient failure) is retried until the deadline, like a
/// write that did not stick. Rewriting AXFocused=true is idempotent, and the
/// hotkey is sent only after the focus read confirms it. A dead element,
/// accessibility turned off and a bad argument repeat on every write, so
/// they stop at once.
fn focus_retry_allowed(error: &anyhow::Error) -> bool {
    use crate::ax::bindings::{
        kAXErrorAPIDisabled, kAXErrorIllegalArgument, kAXErrorInvalidUIElement,
    };
    error
        .downcast_ref::<crate::input::ax_actions::FocusWriteError>()
        .is_some_and(|failure| {
            ![
                kAXErrorInvalidUIElement,
                kAXErrorAPIDisabled,
                kAXErrorIllegalArgument,
            ]
            .contains(&failure.error)
        })
}

fn focus_with_retry(
    mut focus: impl FnMut() -> anyhow::Result<()>,
    mut focused: impl FnMut() -> bool,
    mut expired: impl FnMut() -> bool,
    mut pause: impl FnMut(),
) -> anyhow::Result<()> {
    loop {
        let write = focus();
        if let Err(error) = &write {
            if !focus_retry_allowed(error) {
                return write;
            }
        }
        if focused() {
            return Ok(());
        }
        if expired() {
            return write.and_then(|()| {
                Err(anyhow::anyhow!(
                    "requested hotkey element did not become focused"
                ))
            });
        }
        pause();
    }
}

/// The screenshot-pixel centre of a snapshot element in web content, so the
/// pixel focus click can move the page's focus to it. `None` for an element
/// outside a web area.
async fn web_ax_focus_point(
    pid: i32,
    window_id: u32,
    element: Option<crate::ax::snapshot::RetainedElement>,
    element_index: Option<usize>,
) -> Option<(f64, f64)> {
    let (Some(element), Some(index)) = (element, element_index) else {
        return None;
    };
    let web_element = element.clone();
    let is_web = latency::spawn_action_blocking(move || {
        super::type_text::target_in_web_area(
            pid,
            Some((web_element.as_ptr(), Some(index))),
            Some(window_id),
        )
    })
    .await
    .unwrap_or(true);
    if !is_web {
        return None;
    }
    latency::spawn_action_blocking(move || unsafe {
        let (screen_x, screen_y) = crate::ax::bindings::element_screen_center(
            element.as_ptr() as crate::ax::bindings::AXUIElementRef
        )?;
        let frame = super::px_frame::resolve_window_px_frame(window_id).ok()?;
        Some((
            (screen_x - frame.bounds.x) * frame.scale,
            (screen_y - frame.bounds.y) * frame.scale,
        ))
    })
    .await
    .unwrap_or(None)
}

fn screen_sharing_modifier_delivery_error(
    is_screen_sharing: bool,
    has_modifiers: bool,
    foreground: bool,
    window_id: Option<u32>,
) -> Option<ToolResult> {
    if !is_screen_sharing || !has_modifiers || (foreground && window_id.is_some()) {
        return None;
    }
    Some(
        ToolResult::error(
            "Screen Sharing modifier hotkeys require delivery_mode:\"foreground\" and window_id \
             so Cua Driver can deliver physical modifier transitions safely.",
        )
        .with_structured(serde_json::json!({
            "code": "SCREEN_SHARING_REQUIRES_FOREGROUND_HID",
            "effect": "refused",
            "escalation": {
                "recommended": "foreground",
                "reason": "Screen Sharing does not forward modifier state from background \
                           PID-routed base-key events.",
                "requires": ["window_id"]
            }
        })),
    )
}

/// The keys a call names, as typed, with the resolved key and modifiers, or
/// the refusal for missing or unknown ones. Pure: it reads only the arguments.
pub(super) fn requested_hotkey(
    args: &Value,
) -> Result<(Vec<String>, String, Vec<String>), ToolResult> {
    use cua_driver_core::tool_args::ArgsExt;
    if args.get("keys").and_then(|v| v.as_array()).is_none() {
        return Err(super::invalid_arguments("Missing required parameter: keys"));
    }
    let raw_keys = args.str_array("keys");

    if raw_keys.is_empty() {
        return Err(super::invalid_arguments(
            "keys must be a non-empty array of strings.",
        ));
    }

    // Split: modifiers are all entries that are modifier names; base key is everything else.
    // Typically: last non-modifier is the key; all others are modifiers.
    let modifiers: Vec<String> = raw_keys
        .iter()
        .filter(|k| is_modifier(k))
        .cloned()
        .collect();
    let non_modifiers: Vec<String> = raw_keys
        .iter()
        .filter(|k| !is_modifier(k))
        .cloned()
        .collect();

    if non_modifiers.is_empty() {
        return Err(super::invalid_arguments(
            "keys must include at least one non-modifier key (e.g. \"c\" in [\"cmd\", \"c\"]).",
        ));
    }

    // Use the last non-modifier key; if there are multiple, treat earlier ones as extra keys.
    // A symbol typed with Shift becomes its key plus shift, and an unknown key or modifier
    // is refused here, before any menu, focus or key work.
    let (key, modifiers) = match crate::input::keyboard::resolve_key_press(
        non_modifiers.last().unwrap(),
        &modifiers,
    ) {
        Ok(resolved) => resolved,
        Err(error) => return Err(super::press_key::invalid_key(error)),
    };
    Ok((raw_keys, key, modifiers))
}

pub(crate) async fn browser_refusal_after_cursor<T>(
    position: impl std::future::Future<Output = ()>,
    check: impl FnOnce() -> Option<T>,
) -> Option<T> {
    position.await;
    check()
}

#[async_trait]
impl Tool for HotkeyTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let duration = match super::key_delivery_guard::duration_from_args(&args) {
            Ok(duration) => duration,
            Err(refusal) => return refusal,
        };
        if let Err(refusal) = crate::lockscreen::refuse_if_locked() {
            return refusal;
        }
        if args.opt_str("scope").as_deref() == Some("desktop")
            && args.get("pid").is_none()
            && args.get("window_id").is_none()
        {
            let input = match parse_typed_projection::<HotkeyInput>("hotkey", &args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            if let Some(refusal) = cua_driver_core::browser::protection::frontmost_app_refusal(
                "hotkey",
                crate::apps::frontmost_pid().map(i64::from),
            ) {
                return refusal;
            }
            let raw_keys = input.keys;
            if raw_keys.len() < 2 {
                return super::invalid_arguments("hotkey.keys must contain at least two keys.");
            }
            let modifiers: Vec<String> = raw_keys
                .iter()
                .filter(|key| is_modifier(key))
                .cloned()
                .collect();
            let Some(raw_key) = raw_keys.iter().rev().find(|key| !is_modifier(key)).cloned()
            else {
                return super::invalid_arguments(
                    "keys must include at least one non-modifier key for desktop hotkey",
                );
            };
            let (key, modifiers) = match crate::input::keyboard::resolve_key_press(&raw_key, &modifiers) {
                Ok(resolved) => resolved,
                Err(error) => return super::press_key::invalid_key(error),
            };
            {
                let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                if let Err(refusal) = crate::save_panel::guard_frontmost_action(
                    crate::save_panel::SavePanelAction::PressKey {
                        key: &key,
                        modifiers: &modifier_refs,
                    },
                ) {
                    return refusal;
                }
            }
            let display = raw_keys.join("+");
            let mut checked_pid = None;
            let mut checked_start = None;
            if let Some(refusal) = browser_refusal_after_cursor(
                super::cursor_tools::position_desktop_keyboard_cursor(&self.state, &args),
                || {
                    checked_pid = crate::apps::frontmost_pid();
                    checked_start = checked_pid.and_then(|pid| {
                        crate::process_identity::process_fingerprint(i64::from(pid))
                            .and_then(|f| f.start_time)
                    });
                    cua_driver_core::browser::protection::frontmost_app_refusal(
                        "hotkey",
                        checked_pid.map(i64::from),
                    )
                },
            )
            .await
            {
                return refusal;
            }
            let (Some(checked_pid), Some(checked_start)) = (checked_pid, checked_start) else {
                return ToolResult::error(
                    "the frontmost process instance could not be proven; no keys were sent",
                );
            };
            let prompt = PromptInput::from_args(&args);
            let control = Arc::new(crate::input::key_hold::HoldControl::default());
            #[cfg(test)]
            let test_delivery = self.test_delivery.clone();
            let result = run_hotkey_owned((), (), control, move |control, _scope| {
                if control.is_cancelled() {
                    anyhow::bail!("key delivery cancelled");
                }
                super::not_editable::desktop_dispatch_guard(checked_pid, false)?;
                let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                #[cfg(test)]
                if let Some(delivery) = test_delivery {
                    return delivery(&key, &modifier_refs, duration, &control);
                }
                crate::security_prompt::refuse_frontmost_keys(prompt)?;
                crate::input::key_hold::deliver(
                    crate::input::key_hold::KeyRoute::GuardedGlobal(checked_pid, checked_start),
                    &key,
                    &modifier_refs,
                    duration,
                    &control,
                )
            })
            .await;
            return match result {
                Ok(Ok(())) => ToolResult::text(format!("Pressed desktop hotkey {display}."))
                    .with_structured(serde_json::json!({
                        "scope": "desktop",
                        "path": "hid",
                        "effect": "unverifiable"
                    })),
                Ok(Err(error)) => crate::input::escape_abort::tool_result(&error)
                    .or_else(|| crate::security_prompt::tool_result(&error))
                    .unwrap_or_else(|| {
                        ToolResult::error(format!("desktop hotkey failed: {error}"))
                    }),
                Err(error) => ToolResult::error(format!("desktop hotkey task failed: {error}")),
            };
        }

        // Validate the keys first: an unknown key is refused before any
        // menu, focus, target or key work.
        let (raw_keys, key, modifiers) = match requested_hotkey(&args) {
            Ok(requested) => requested,
            Err(refusal) => return refusal,
        };
        let pid = match super::target_pid(&self.state, &args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let key_display = raw_keys.join("+");
        let window_id_arg = args.opt_u64("window_id");
        let evidence = crate::process_identity::evidence(&args, pid).await;
        let resolved = match latency::resolve(|| {
            self.state
                .snapshots
                .resolve_for_instance(pid, &args, evidence)
        }) {
            Ok(resolved) => resolved,
            Err(error) => return error,
        };
        let (element_index, window_id, element_guard) = resolved.into_parts(window_id_arg);
        let window_id = match super::native_window_id(window_id) {
            Ok(window_id) => window_id,
            Err(error) => return error,
        };
        {
            let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            if let Err(refusal) = crate::save_panel::guard_target_action(
                pid,
                window_id,
                crate::save_panel::SavePanelAction::PressKey {
                    key: &key,
                    modifiers: &modifier_refs,
                },
            ) {
                return refusal;
            }
        }
        // delivery_mode gates whether we raise: background (default) never fronts
        // the window — passing window_id only targets the combo. foreground is the
        // explicit NSMenu-activation rung for menu shortcuts that ignore a
        // background combo (matches click/type_text).
        let delivery_mode = super::DeliveryMode::parse(args.opt_str("delivery_mode").as_deref());
        let fg = delivery_mode.is_foreground();
        // The person is working in this app: nothing is sent.
        if !fg {
            if let Err(refusal) = super::gate_user_takeover(pid, window_id) {
                return refusal;
            }
        }
        let px = args.get("x").and_then(|value| value.as_f64());
        let py = args.get("y").and_then(|value| value.as_f64());
        if px.is_some() && py.is_some() && element_index.is_some() {
            return super::invalid_arguments(
                "Pass either element_token (ax) or x,y (px) to hotkey, not both.",
            );
        }

        let element_ptr = element_guard.as_ref().map(|guard| guard.as_ptr());

        let screen_sharing_target = crate::input::keyboard::is_screen_sharing_pid(pid);
        if let Some(error) = screen_sharing_modifier_delivery_error(
            screen_sharing_target,
            !modifiers.is_empty(),
            fg,
            window_id,
        ) {
            return error;
        }

        // Window-only native Command equivalents use the app's menu route
        // whether or not the app is frontmost. That route checks the held
        // target window and returns its own result without posting the chord.
        let mut key_scope: Option<crate::input::skylight::ScopedKeyLease> = None;
        if !fg {
            if let (Some(wid), Some(combo)) = (
                window_id,
                super::menu_equivalent::Combo::parse(&modifiers, &key),
            ) {
                let lookup = combo.clone();
                let lookup_result = super::menu_equivalent::spawn_lookup(move || {
                    let native = !super::type_text::is_browser_pid(pid)
                        && !crate::browser::electron_js::ElectronJs::is_electron(pid);
                    super::menu_equivalent::lookup_native_menu(native, || {
                        super::menu_equivalent::find(pid, &lookup)
                    })
                })
                .await;
                let menu_item = match super::menu_equivalent::lookup_worker_result(lookup_result) {
                    super::menu_equivalent::InitialLookup::Lookup(
                        super::menu_equivalent::MenuLookup::Found(item),
                    ) => Some(item),
                    super::menu_equivalent::InitialLookup::Lookup(
                        super::menu_equivalent::MenuLookup::Incomplete(_),
                    ) => {
                        return super::menu_equivalent::lookup_refusal("hotkey");
                    }
                    super::menu_equivalent::InitialLookup::Skipped
                    | super::menu_equivalent::InitialLookup::Lookup(
                        super::menu_equivalent::MenuLookup::Absent,
                    ) => None,
                };
                if let Some(item) = menu_item {
                    let shared_combo = combo.clone();
                    let shared_display = key_display.clone();
                    let shared_key = key.clone();
                    let shared_modifiers = modifiers.clone();
                    if let Some(route) = window_menu_route(
                        element_ptr.is_none() && px.is_none() && py.is_none(),
                        || async move {
                            let lease = super::acquire_background_mutation(pid).await;
                            if let Err(refusal) = lease
                                .gate_again(
                                    wid,
                                    None,
                                    cua_driver_core::background_input::BackgroundAction::AxSemantic,
                                )
                                .await
                            {
                                return refusal;
                            }
                            let result = super::press_key::native_menu_chord(
                                lease,
                                wid,
                                shared_combo,
                                shared_display,
                                (shared_key, shared_modifiers),
                                duration,
                            )
                            .await;
                            let physical = result
                                .structured_content
                                .as_ref()
                                .is_some_and(|value| value["path"] == "keys_under_scope");
                            if physical {
                                result
                            } else {
                                super::key_delivery_guard::semantic_duration(result, duration)
                            }
                        },
                    ) {
                        return route.await;
                    }
                    let Some(target_stamp) = crate::ax::enablement::process_start_stamp(pid) else {
                        return super::pre_dispatch_refusal("process_instance_unverified", "The target process instance could not be verified; no menu action was sent.");
                    };
                    let lease = match super::gate_background_window_action(
                        pid,
                        wid,
                        element_ptr,
                        super::window_keyboard_action(
                            cua_driver_core::background_input::BackgroundAction::GenericKey,
                        ),
                    )
                    .await
                    {
                        Ok(lease) => lease,
                        Err(refusal) => return refusal,
                    };
                    // The menu command acts on the app's key window. Make the
                    // addressed window key first, confirmed, or refuse: never
                    // act on another window (CUA-1767).
                    // Held until the menu route answers.
                    let _menu_key_scope =
                        match super::acquire_key_scope(pid, Some(wid), false).await {
                            Ok(scope) => scope,
                            Err(refusal) => return refusal,
                        };
                    // The menu command acts on the focused element. A pixel
                    // target, or an element in web content (where AXFocused
                    // can be acknowledged without moving the page's focus),
                    // is focused with the pixel focus click (#5355).
                    let focus_xy = match (px, py) {
                        (Some(x), Some(y)) => Some((x, y)),
                        (None, None) => {
                            web_ax_focus_point(pid, wid, element_guard.clone(), element_index).await
                        }
                        _ => None,
                    };
                    if let Some((x, y)) = focus_xy {
                        let focus = match super::focus_by_pixel(
                            &self.state,
                            pid,
                            Some(wid),
                            x,
                            y,
                            false,
                            args.opt_str("session"),
                            args.opt_str("_session_id"),
                            args.get("from_zoom")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false),
                            Some(&lease),
                            super::prior_from_key_scope(_menu_key_scope.as_deref()),
                            false,
                        )
                        .await
                        {
                            Ok(focus) => focus,
                            Err(error) => return error,
                        };
                        if !menu_can_follow_focus(focus) {
                            return ToolResult::text("The focus action may have run; the menu shortcut was not sent. Read fresh state before trying again.")
                                .with_structured(serde_json::json!({"effect":"unverifiable", "code":"focus_delivery_unverified"}));
                        }
                    } else if let Some(ptr) = element_ptr {
                        let focused =
                            latency::spawn_action_blocking(move || focus_hotkey_element(pid, ptr))
                                .await;
                        if !matches!(focused, Ok(Ok(()))) {
                            return ToolResult::error(
                                "hotkey: the requested element did not take focus, so its menu \
                                 command was not run.",
                            );
                        }
                    }
                    if crate::ax::enablement::process_start_stamp(pid) != Some(target_stamp) {
                        return super::click::project_hit_focus_refusal(
                            super::pre_dispatch_refusal(
                                "process_instance_mismatch",
                                "The target process changed before the menu action.",
                            ),
                            cua_driver_core::mutation::PriorInput::MayHaveDelivered,
                        );
                    }
                    if let Err(refusal) = lease
                        .gate_again(
                            wid,
                            element_ptr,
                            cua_driver_core::background_input::BackgroundAction::AxSemantic,
                        )
                        .await
                    {
                        return super::click::project_hit_focus_refusal(
                            refusal,
                            cua_driver_core::mutation::PriorInput::MayHaveDelivered,
                        );
                    }
                    let menu_result = super::invoke_menu::run_in_background_with_lease(
                        &lease,
                        wid,
                        item.path,
                        super::invoke_menu::MenuRequest::KeyEquivalent(key_display.clone()),
                        super::invoke_menu::KeyOwner::Caller,
                    )
                    .await;
                    // Background key events never reach a native app's menus, so a menu
                    // that cannot run in the background is refused without sending keys
                    // that would only look delivered.
                    return super::key_delivery_guard::semantic_duration(
                        menu_refusal_without_keys(menu_result),
                        duration,
                    );
                }
            }
        }

        // ── Paste must not land in browser chrome ──
        // A background Cmd+V goes to the window's first responder. In a
        // browser that can be the omnibox rather than the page field the
        // caller meant, which pastes (possibly secret) clipboard content into
        // the address bar. With no element/pixel target, refuse when the
        // window's focused field is positively browser chrome.
        if !fg && px.is_none() && element_index.is_none() && is_paste_combo(&modifiers, &key) {
            if let Some(wid) = window_id {
                let chrome = latency::spawn_action_blocking(move || {
                    super::type_text::is_browser_pid(pid)
                        && super::type_text::window_focus_is_browser_chrome_field(pid, wid)
                })
                .await
                .unwrap_or(false);
                if chrome {
                    return ToolResult::error(
                        "hotkey: the browser's focused field is its own address/search bar, \
                         not a page field, so the paste was not sent. Focus the page field \
                         first (type_text with x,y, or a snapshot element_token), or use \
                         browser_type for page text.",
                    )
                    .with_structured(serde_json::json!({
                        "code": "paste_target_is_browser_chrome",
                        "delivered": false
                    }));
                }
            }
        }

        // ── Exact-target background gate (macOS background input v1) ──
        // A window-addressed background combo is process-scoped transport: it
        // must prove exact delivery to the requested window (fresh AXWindows
        // membership, not minimized/hidden, no competing same-pid keyboard
        // destination) BEFORE anything is sent — including the px focus
        // click. delivery_mode:"foreground" stays the caller's explicit last
        // resort and is not gated here.
        let _mutation_lease = if !fg {
            if let Some(wid) = window_id {
                match super::gate_background_window_action(
                    pid,
                    wid,
                    element_ptr,
                    super::window_keyboard_action(
                        cua_driver_core::background_input::BackgroundAction::GenericKey,
                    ),
                )
                .await
                {
                    Ok(lease) => Some(lease),
                    Err(refusal_result) => return refusal_result,
                }
            } else {
                None
            }
        } else {
            None
        };

        // Key post: the addressed window must be the confirmed key window.
        if key_scope.is_none() {
            match super::acquire_key_scope_with_eligibility(
                pid,
                window_id,
                fg,
                element_ptr.is_none() && px.is_none() && py.is_none(),
            )
            .await
            {
                Ok(scope) => key_scope = scope,
                Err(refusal) => return refusal,
            }
        }

        // Web-content AX nodes can acknowledge AXFocused without moving the
        // renderer's real first responder. That makes a direct focus write an
        // unsafe oracle for Chromium/WebKit hotkeys: the following PID/HID
        // chord can still land on the renderer's remembered control. Resolve
        // the requested AX node's exact center and reuse the proven PX focus
        // ladder for web areas. The request remains snapshot-bound AX
        // targeting; only the focus transport falls back through a hit-test
        // and, on the explicit foreground rung, a real click when required.
        let web_ax_focus_xy = if let (Some(guard), Some(wid), Some(index)) =
            (element_guard.clone(), window_id, element_index)
        {
            let web_guard = guard.clone();
            let is_web = latency::spawn_action_blocking(move || {
                super::type_text::target_in_web_area(
                    pid,
                    Some((web_guard.as_ptr(), Some(index))),
                    Some(wid),
                )
            })
            .await
            .unwrap_or(true);
            if is_web {
                latency::spawn_action_blocking(move || unsafe {
                    let (screen_x, screen_y) = crate::ax::bindings::element_screen_center(
                        guard.as_ptr() as crate::ax::bindings::AXUIElementRef,
                    )?;
                    let frame = super::px_frame::resolve_window_px_frame(wid).ok()?;
                    Some((
                        (screen_x - frame.bounds.x) * frame.scale,
                        (screen_y - frame.bounds.y) * frame.scale,
                    ))
                })
                .await
                .unwrap_or(None)
            } else {
                None
            }
        } else {
            None
        };

        // PX form, plus the web-content AX fallback above: focus the field
        // before sending the combo. Foreground delivery still needs to front
        // the target for the chord itself because the focus helper restores
        // the previous app before returning.
        let coordinate_focus = {
            let focus_xy = match ((px, py), web_ax_focus_xy) {
                ((Some(cx), Some(cy)), _) => Some((cx, cy)),
                ((None, None), Some(center)) => Some(center),
                _ => None,
            };
            if let Some((cx, cy)) = focus_xy {
                let from_zoom = args
                    .get("from_zoom")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if let Err(e) = super::focus_by_pixel(
                    &self.state,
                    pid,
                    window_id,
                    cx,
                    cy,
                    fg,
                    args.opt_str("session"),
                    args.opt_str("_session_id"),
                    from_zoom,
                    _mutation_lease.as_ref(),
                    super::prior_from_key_scope(key_scope.as_deref()),
                    // A hotkey combo (e.g. Cmd+C on a selected cell) is
                    // not a printable insertion: no cell guard here.
                    false,
                )
                .await
                {
                    return e;
                }
                true
            } else {
                false
            }
        };

        // A focus click already moved the cursor. Otherwise place a named
        // session's cursor on the element, its remembered position, or the
        // window centre, so a keyboard-first session stays visible.
        if !coordinate_focus {
            let element_center = match element_guard.clone() {
                Some(guard) => latency::spawn_action_blocking(move || unsafe {
                    crate::ax::bindings::element_screen_center(
                        guard.as_ptr() as crate::ax::bindings::AXUIElementRef
                    )
                })
                .await
                .ok()
                .flatten(),
                None => None,
            };
            super::cursor_tools::position_keyboard_cursor(
                &self.state,
                &args,
                window_id,
                element_center,
            )
            .await;
        }

        // ── Focus-suppression wrap (Swift WindowChangeDetector + FocusGuard) ──
        // Hotkeys like Cmd+N, Cmd+W, Cmd+T explicitly open/close
        // windows. The NSMenu path also briefly activates the target via
        // SLPSSetFrontProcessWithOptions which can race the wildcard
        // suppressor — wrapping ensures both side-effects are observed
        // and the prior frontmost is restored if the activation lingers.
        let prior_front = apps::frontmost_pid();
        let snapshot = WindowChangeDetector::snapshot(prior_front);
        let prompt = PromptInput::from_args(&args);

        let control = Arc::new(crate::input::key_hold::HoldControl::default());
        let focus_sample = Arc::new(std::sync::Mutex::new(None));
        let focus_sample_in = focus_sample.clone();
        let result = focus_guard::with_focus_suppressed(
            Some(pid),
            prior_front,
            "hotkey.CGEvent",
            || async move {
                run_hotkey_owned(_mutation_lease, key_scope, control, move |control, key_scope| {
                    if control.is_cancelled() { anyhow::bail!("key delivery cancelled"); }
                    let element_ptr = element_guard.as_ref().map(|guard| guard.as_ptr());
                    let m: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                    if !fg && element_ptr.is_none() {
                        if let Some(wid) = window_id {
                            let cached = key_scope.as_ref().is_some_and(|scope| scope.used_belief());
                            let sample = super::final_window_sample_scoped(pid, wid, key_scope)?;
                            let pending = key_scope.as_ref().is_some_and(|scope| scope.has_pending_belief());
                            if super::press_key::should_check_belief_conflict(cached) {
                                super::press_key::verify_final_key_sample_with(pid, wid, false, cached, sample, |sample| match sample {
                                    Some(window) => crate::ax::exact_target::check_window_focus_conflict_with_sample(pid, wid, None, window),
                                    None => crate::ax::exact_target::check_window_focus_conflict(pid, wid, None),
                                })?;
                            } else if pending {
                                let conflict = crate::ax::exact_target::check_window_focus_conflict_with_sample(pid, wid, None, sample);
                                if let Some(scope) = key_scope.as_mut() {
                                    scope.complete_belief(sample, conflict);
                                }
                            }
                        }
                    }
                    let outcome = match (fg, coordinate_focus, window_id, element_ptr) {
                        // Chrome's native omnibox and Chromium/Electron inputs
                        // require a genuine foreground HID chord. Keep the exact
                        // target frontmost until both key events are consumed;
                        // otherwise Cmd+A/Cmd+V can be silently ignored.
                        (true, true, Some(wid), _) => {
                            crate::input::skylight::with_foreground_hid_activation(
                                pid as libc::pid_t,
                                wid,
                                || {
                                    if screen_sharing_target {
                                        { crate::security_prompt::refuse_frontmost_keys(prompt)?; super::key_delivery_guard::capture_post_focus(crate::input::key_hold::deliver(crate::input::key_hold::KeyRoute::BareGlobal(pid), &key, &m, duration, &control), pid, window_id, true, &focus_sample_in) }
                                    } else {
                                        { crate::security_prompt::refuse_frontmost_keys(prompt)?; super::key_delivery_guard::capture_post_focus(crate::input::key_hold::deliver(crate::input::key_hold::KeyRoute::Global(Some(pid)), &key, &m, duration, &control), pid, window_id, true, &focus_sample_in) }
                                    }
                                },
                            )?;
                            Ok(())
                        }
                        // An AX-addressed chord has the same renderer-focus
                        // requirement as the px form. Activate the exact window,
                        // establish and confirm the requested child focus after
                        // activation, then use the guarded global HID queue.
                        (true, false, Some(wid), Some(ptr)) => {
                            crate::input::skylight::with_foreground_hid_activation(
                                pid as libc::pid_t,
                                wid,
                                || {
                                    focus_hotkey_element(pid, ptr)?;
                                    { crate::security_prompt::refuse_frontmost_keys(prompt)?; super::key_delivery_guard::capture_post_focus(crate::input::key_hold::deliver(crate::input::key_hold::KeyRoute::BareGlobal(pid), &key, &m, duration, &control), pid, window_id, true, &focus_sample_in) }
                                },
                            )?;
                            Ok(())
                        }
                        (true, false, Some(wid), None) => {
                            crate::input::skylight::with_foreground_hid_activation(
                                pid as libc::pid_t,
                                wid,
                                || {
                                    { crate::security_prompt::refuse_frontmost_keys(prompt)?; super::key_delivery_guard::capture_post_focus(crate::input::key_hold::deliver(crate::input::key_hold::KeyRoute::BareGlobal(pid), &key, &m, duration, &control), pid, window_id, true, &focus_sample_in) }
                                },
                            )?;
                            Ok(())
                        }
                        // background (default): auth-envelope post to the pid, no
                        // raise — even when window_id was supplied for targeting.
                        (false, false, _, Some(ptr)) => {
                            focus_hotkey_element(pid, ptr)?;
                            super::key_delivery_guard::capture_post_focus(crate::input::key_hold::deliver(crate::input::key_hold::KeyRoute::Pid(pid), &key, &m, duration, &control), pid, window_id, false, &focus_sample_in)
                        }
                        _ => super::key_delivery_guard::capture_post_focus(crate::input::key_hold::deliver(crate::input::key_hold::KeyRoute::Pid(pid), &key, &m, duration, &control), pid, window_id, false, &focus_sample_in),
                    };
                    if !fg && outcome.is_ok() {
                        if let Some(mut scope) = key_scope.take() {
                            scope.note_key_post_at(std::time::Instant::now());
                            let _ = scope.complete_ok();
                        }
                    }
                    outcome
                })
                .await
            },
        ).await;

        let changes = super::finish_window_observation(snapshot).await;

        match result {
            Ok(Ok(())) => {
                let label = if fg {
                    " (delivery_mode:foreground)"
                } else {
                    ""
                };
                let chromium_embedder = !fg
                    && tokio::task::spawn_blocking(move || {
                        super::type_text::is_chromium_embedder(pid)
                    })
                    .await
                    .unwrap_or(false);
                let mut structured = delivered_structured(fg, chromium_embedder);
                super::key_delivery_guard::add_focus_confirmation(
                    &mut structured,
                    *focus_sample.lock().unwrap_or_else(|e| e.into_inner()),
                );
                let note = if chromium_embedder {
                    format!(" {}", super::CHROMIUM_BACKGROUND_KEY_NOTE)
                } else {
                    String::new()
                };
                ToolResult::text(format!(
                    "Pressed {key_display} on pid {pid}{label}. Read the window before \
                     sending it again.{note}{}",
                    changes.result_suffix()
                ))
                .with_structured(structured)
            }
            Ok(Err(e)) if e.is::<super::press_key::WindowFocusConflictError>() => {
                super::press_key::delivery_failed(e)
            }
            Ok(Err(e)) => crate::input::escape_abort::tool_result(&e)
                .or_else(|| crate::security_prompt::tool_result(&e))
                .unwrap_or_else(|| ToolResult::error(format!("hotkey failed: {e}"))),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

fn menu_can_follow_focus(focus: super::not_editable::FocusDispatch) -> bool {
    matches!(
        focus,
        super::not_editable::FocusDispatch::None | super::not_editable::FocusDispatch::SentAx
    )
}

fn window_menu_route<T>(window_only: bool, route: impl FnOnce() -> T) -> Option<T> {
    window_only.then(route)
}

/// Only native applications use this menu lookup.
#[cfg(test)]
fn lookup_native_menu<T>(native: bool, find: impl FnOnce() -> Option<T>) -> Option<T> {
    if native {
        find()
    } else {
        None
    }
}

/// Mark an unavailable background menu, or a scripted Save refused for
/// missing Automation consent, as a refusal without trying keys. Only the
/// background case suggests fronting: fronting does not grant consent.
pub(super) fn menu_refusal_without_keys(mut result: ToolResult) -> ToolResult {
    let code = result
        .structured_content
        .as_ref()
        .and_then(|v| v["code"].as_str())
        .map(str::to_owned);
    let refused = result.is_error == Some(true)
        && matches!(
            code.as_deref(),
            Some("background_unavailable" | "automation_consent_required")
        );
    if !refused {
        return result;
    }
    if let Some(serde_json::Value::Object(fields)) = result.structured_content.as_mut() {
        fields.insert("effect".into(), serde_json::json!("refused"));
        fields.insert("dispatched".into(), serde_json::json!(false));
        fields
            .entry("keys_sent")
            .or_insert(serde_json::json!(false));
        if code.as_deref() == Some("background_unavailable") {
            fields.entry("escalation").or_insert(
                serde_json::json!({ "recommended": "foreground", "requires": ["window_id"] }),
            );
        }
    }
    result
}

fn delivered_structured(foreground: bool, _chromium_embedder: bool) -> Value {
    serde_json::json!({
        "path": if foreground { "key_events_fg" } else { "key_events" },
        "verified": false,
        "effect": "unverifiable",
    })
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn browser_protection_is_checked_after_cursor_positioning() {
        let frontmost = std::cell::Cell::new(false);
        let refusal = super::browser_refusal_after_cursor(async { frontmost.set(true) }, || {
            frontmost.get().then_some("protected")
        })
        .await;
        assert_eq!(refusal, Some("protected"));
    }
    /// #279.1: an AXFocused write the app could not finish (busy, a transient
    /// failure) is retried until the deadline like a write that did not
    /// stick; the hotkey still goes only after the focus read confirms it.
    /// Errors that repeat (a dead element, accessibility off, a bad
    /// argument) stop at once.
    #[test]
    fn a_transient_focus_write_error_keeps_polling_until_the_deadline() {
        use crate::ax::bindings::{
            kAXErrorAPIDisabled, kAXErrorCannotComplete, kAXErrorFailure, kAXErrorIllegalArgument,
            kAXErrorInvalidUIElement,
        };
        use crate::input::ax_actions::FocusWriteError;
        use cua_driver_core::mutation::{Reason, WriteOutcome};
        use std::cell::Cell;
        let refused = |code| -> anyhow::Result<()> {
            Err(FocusWriteError {
                error: code,
                outcome: WriteOutcome::StopUncertain(Reason::Unknown),
            }
            .into())
        };

        for busy in [kAXErrorCannotComplete, kAXErrorFailure] {
            let writes = Cell::new(0);
            let result = super::focus_with_retry(
                || {
                    writes.set(writes.get() + 1);
                    if writes.get() < 3 {
                        refused(busy)
                    } else {
                        Ok(())
                    }
                },
                || writes.get() >= 3,
                || false,
                || {},
            );
            assert!(result.is_ok(), "{busy}: {result:?}");
            assert_eq!(writes.get(), 3, "{busy}");

            let polls = Cell::new(0);
            let error = super::focus_with_retry(
                || refused(busy),
                || false,
                || {
                    polls.set(polls.get() + 1);
                    polls.get() > 4
                },
                || {},
            )
            .expect_err("a busy app until the deadline stops");
            assert_eq!(polls.get(), 5, "{busy}");
            assert_eq!(
                error.downcast_ref::<FocusWriteError>().map(|e| e.error),
                Some(busy),
                "the last write error is reported"
            );
        }

        for repeats in [
            kAXErrorInvalidUIElement,
            kAXErrorAPIDisabled,
            kAXErrorIllegalArgument,
        ] {
            let writes = Cell::new(0);
            let result = super::focus_with_retry(
                || {
                    writes.set(writes.get() + 1);
                    refused(repeats)
                },
                || panic!("{repeats}: no focus read after a write that will repeat"),
                || false,
                || {},
            );
            assert!(result.is_err(), "{repeats}");
            assert_eq!(writes.get(), 1, "{repeats}");
        }
    }

    #[test]
    fn hotkey_discloses_background_save_automation_consent() {
        let description = &def().description;
        for phrase in [
            "Apple Events",
            "per-app Automation consent",
            "first-use consent prompt",
            "denied permission refuses the save",
            "automation_consent_required",
        ] {
            assert!(description.contains(phrase), "missing disclosure: {phrase}");
        }
    }

    #[test]
    fn uncertain_pixel_focus_never_falls_through_to_a_menu_command() {
        use super::super::not_editable::FocusDispatch;
        assert!(super::menu_can_follow_focus(FocusDispatch::None));
        assert!(!super::menu_can_follow_focus(FocusDispatch::Indeterminate));
        assert!(super::menu_can_follow_focus(FocusDispatch::SentAx));
        assert!(!super::menu_can_follow_focus(FocusDispatch::SentClick));
    }

    #[test]
    fn window_hotkey_reaches_frontmost_disabled_chord_decision() {
        let result = super::lookup_native_menu(true, || Some(())).and_then(|()| {
            super::window_menu_route(true, || {
                super::super::press_key::tests::frontmost_disabled_result()
            })
        });
        let fields = result
            .expect("window chord route")
            .structured_content
            .unwrap();
        assert_eq!(
            fields["warning"],
            "menu item read disabled before the press; effect unverified"
        );
        assert!(super::window_menu_route::<()>(false, || panic!(
            "element route must stay separate"
        ))
        .is_none());
        assert!(
            super::lookup_native_menu::<()>(false, || panic!("non-native menu lookup")).is_none()
        );
    }

    use super::*;

    async fn cancel_real_desktop_hotkey(base_down: bool) {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let ready = std::sync::Mutex::new(Some(ready_tx));
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let resume = std::sync::Mutex::new(resume_rx);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let done = std::sync::Mutex::new(Some(done_tx));
        let worker_events = events.clone();
        let delivery: Arc<TestDelivery> = Arc::new(move |key, modifiers, duration, control| {
            let result = crate::input::key_hold::deliver_with(
                key,
                modifiers,
                duration.unwrap(),
                |code, down, _| {
                    worker_events.lock().unwrap().push((code, down));
                    if down && ((code == 55 && !base_down) || (code != 55 && base_down)) {
                        ready.lock().unwrap().take().unwrap().send(()).unwrap();
                        resume.lock().unwrap().recv().unwrap();
                    }
                    Ok(())
                },
                || control.is_cancelled(),
                |_| control.is_cancelled(),
            );
            done.lock().unwrap().take().unwrap().send(()).unwrap();
            result
        });
        let mut tool = HotkeyTool::new(Arc::new(ToolState::new(false, false, None)));
        tool.test_delivery = Some(delivery);
        let invoking = tokio::spawn(async move {
            tool.invoke(
                serde_json::json!({"scope":"desktop", "keys":["cmd", "a"], "duration_ms":30000}),
            )
            .await
        });
        ready_rx.await.unwrap();
        invoking.abort();
        assert!(matches!(invoking.await, Err(error) if error.is_cancelled()));
        resume_tx.send(()).unwrap();
        done_rx.await.unwrap();
        let expected = if base_down {
            vec![(55, true), (0, true), (0, false), (55, false)]
        } else {
            vec![(55, true), (55, false)]
        };
        assert_eq!(*events.lock().unwrap(), expected);
    }

    #[tokio::test]
    #[ignore = "live: reads NSWorkspace; runs alone in the macOS live lane"]
    async fn desktop_hotkey_cancellation_releases_real_dispatch_transitions() {
        cancel_real_desktop_hotkey(false).await;
        cancel_real_desktop_hotkey(true).await;
    }

    #[test]
    fn duration_schema_accepts_only_bounded_integer_holds() {
        let duration = &def().input_schema["properties"]["duration_ms"];
        assert_eq!(duration["type"], "integer");
        assert_eq!(duration["minimum"], 0);
        assert_eq!(duration["maximum"], 30_000);
    }

    #[tokio::test]
    async fn invalid_duration_is_refused_before_target_resolution() {
        let tool = HotkeyTool::new(Arc::new(ToolState::new(false, false, None)));
        let mut receipts = Vec::new();
        for duration in [
            serde_json::json!(-1),
            serde_json::json!(30001),
            serde_json::json!(1.5),
        ] {
            let result = tool
                .invoke(serde_json::json!({
                    "keys": ["cmd", "a"], "element_token": "s7fffffff:0", "duration_ms": duration
                }))
                .await;
            let structured = result.structured_content.expect("structured refusal");
            receipts.push(structured);
        }
        assert!(
            receipts.iter().all(|r| r["code"] == "invalid_arguments"
                && r["effect"] == "refused"
                && r["dispatched"] == false),
            "{receipts:?}"
        );
    }

    #[tokio::test]
    async fn valid_duration_bounds_reach_target_resolution_without_dispatch() {
        let tool = HotkeyTool::new(Arc::new(ToolState::new(false, false, None)));
        for duration in [0, 30_000] {
            let result = tool
                .invoke(serde_json::json!({
                    "keys": ["cmd", "a"], "element_token": "s7fffffff:0", "duration_ms": duration
                }))
                .await;
            let structured = result.structured_content.expect("structured refusal");
            assert_eq!(
                structured["refusal"]["code"], "stale_element_token",
                "{duration}: {structured}"
            );
        }
    }

    /// A refusal after menu validation posted Cmd+F20 keeps saying so.
    #[test]
    fn a_menu_refusal_keeps_the_validation_keys_it_sent() {
        let posted = menu_refusal_without_keys(ToolResult::error("disabled").with_structured(
            serde_json::json!({
                "code": "background_unavailable",
                "keys_sent": true,
                "dispatch": "validation_posted",
            }),
        ));
        let structured = posted.structured_content.expect("structured");
        assert_eq!(structured["keys_sent"], true);
        assert_eq!(structured["dispatch"], "validation_posted");
        assert_eq!(structured["dispatched"], false);
    }

    #[test]
    fn an_unavailable_background_menu_is_refused_without_keys() {
        let unavailable = menu_refusal_without_keys(
            ToolResult::error("menu disabled in the background")
                .with_structured(serde_json::json!({ "code": "background_unavailable" })),
        );
        let structured = unavailable.structured_content.expect("structured");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
        assert_eq!(structured["keys_sent"], false);
        assert_eq!(structured["escalation"]["recommended"], "foreground");
        // Missing Automation consent is refused without keys; fronting the
        // app would not grant consent, so no foreground escalation.
        let consent = menu_refusal_without_keys(
            ToolResult::error("consent")
                .with_structured(serde_json::json!({ "code": "automation_consent_required" })),
        );
        let structured = consent.structured_content.expect("structured");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
        assert_eq!(structured["keys_sent"], false);
        assert!(structured.get("escalation").is_none(), "{structured}");
        // Other menu answers pass through as they are.
        let other = menu_refusal_without_keys(
            ToolResult::error("refused")
                .with_structured(serde_json::json!({ "code": "window_not_key" })),
        );
        assert!(other.structured_content.unwrap().get("keys_sent").is_none());
        let done = menu_refusal_without_keys(ToolResult::text("done"));
        assert_ne!(done.is_error, Some(true));
    }

    #[test]
    fn a_delivered_combo_suggests_no_resend() {
        for (foreground, path) in [(false, "key_events"), (true, "key_events_fg")] {
            assert_eq!(
                delivered_structured(foreground, false),
                serde_json::json!({
                    "path": path,
                    "verified": false,
                    "effect": "unverifiable",
                })
            );
        }
    }

    #[test]
    fn a_background_combo_to_a_chromium_app_never_recommends_resending() {
        let structured = delivered_structured(false, true);
        assert_eq!(structured["effect"], "unverifiable");
        assert!(structured.get("escalation").is_none());
        assert!(!super::super::CHROMIUM_BACKGROUND_KEY_NOTE.contains("retry"));
    }

    #[test]
    fn a_foreground_combo_to_a_chromium_app_suggests_no_resend() {
        assert_eq!(
            delivered_structured(true, true),
            serde_json::json!({
                "path": "key_events_fg",
                "verified": false,
                "effect": "unverifiable",
            })
        );
    }

    #[tokio::test]
    async fn a_token_only_hotkey_takes_its_pid_from_the_token() {
        let tool = HotkeyTool::new(Arc::new(ToolState::new(false, false, None)));
        let result = tool
            .invoke(serde_json::json!({
                "keys": ["cmd", "c"],
                "element_token": "s7fffffff:0",
            }))
            .await;
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["refusal"]["code"], "stale_element_token");
    }

    #[tokio::test]
    async fn an_unknown_key_is_refused_before_the_target_is_resolved() {
        let tool = HotkeyTool::new(Arc::new(ToolState::new(false, false, None)));
        for args in [
            serde_json::json!({"keys": ["cmd", "notakey"], "element_token": "s7fffffff:0"}),
            serde_json::json!({"keys": ["cmd", "notakey"]}),
        ] {
            let result = tool.invoke(args.clone()).await;
            let structured = result.structured_content.expect("structured refusal");
            assert_eq!(
                structured["code"], "invalid_arguments",
                "{args}: {structured}"
            );
            assert!(
                structured["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("notakey")),
                "{args}: {structured}"
            );
        }
    }

    #[tokio::test]
    async fn malformed_keys_are_refused_before_target_lookup_or_dispatch() {
        let tool = HotkeyTool::new(Arc::new(ToolState::new(false, false, None)));
        let result = tool.invoke(serde_json::json!({"pid": 123})).await;
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "invalid_arguments");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
    }

    #[test]
    fn paste_combo_detection() {
        let m = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_paste_combo(&m(&["cmd"]), "v"));
        assert!(is_paste_combo(&m(&["Command", "shift"]), "V"));
        assert!(!is_paste_combo(&m(&["ctrl"]), "v"));
        assert!(!is_paste_combo(&m(&["cmd"]), "c"));
    }

    #[test]
    fn hotkey_contract_accepts_snapshot_bound_ax_targets() {
        let properties = def().input_schema["properties"]
            .as_object()
            .expect("hotkey properties");
        assert!(properties.contains_key("element_token"));
    }

    #[test]
    fn screen_sharing_modifier_hotkeys_fail_closed_without_foreground_window() {
        for (foreground, window_id) in [(false, None), (false, Some(7)), (true, None)] {
            let result = screen_sharing_modifier_delivery_error(true, true, foreground, window_id)
                .expect("unsafe Screen Sharing modifier route must be refused");
            assert_eq!(result.is_error, Some(true));
            let structured = result.structured_content.unwrap();
            assert_eq!(structured["code"], "SCREEN_SHARING_REQUIRES_FOREGROUND_HID");
            assert_eq!(structured["effect"], "refused");
            assert_eq!(structured["escalation"]["recommended"], "foreground");
            assert_eq!(structured["escalation"]["requires"][0], "window_id");
        }
        assert!(screen_sharing_modifier_delivery_error(true, true, true, Some(7)).is_none());
        assert!(screen_sharing_modifier_delivery_error(true, false, false, None).is_none());
        assert!(screen_sharing_modifier_delivery_error(false, true, false, None).is_none());
    }
}

#[cfg(test)]
mod menu_lookup_tests {
    use super::super::menu_equivalent::{self, InitialLookup, MenuLookup};
    #[tokio::test]
    async fn worker_failure_is_not_absent() {
        let worker =
            menu_equivalent::spawn_lookup(|| -> InitialLookup { panic!("fake lookup failure") });
        let lookup = menu_equivalent::lookup_worker_result(worker.await);
        assert!(matches!(
            lookup,
            InitialLookup::Lookup(MenuLookup::Incomplete(_))
        ));
        let result = menu_equivalent::lookup_refusal("hotkey");
        let fields = result.structured_content.unwrap();
        assert_eq!(fields["effect"], "refused");
        assert_eq!(fields["dispatched"], false);
        assert_eq!(fields["keys_sent"], false);
    }
    #[test]
    fn skipped_lookup_keeps_todays_route() {
        assert!(matches!(
            menu_equivalent::lookup_native_menu(false, || panic!("must skip")),
            InitialLookup::Skipped
        ));
    }

    #[tokio::test]
    async fn hotkey_blocks_cmd_shift_g_in_save_panel_and_locked_screen() {
        use super::{HotkeyTool, ToolState};
        use cua_driver_core::tool::Tool;
        use std::sync::Arc;

        let _locked = crate::lockscreen::fixture::ScreenLocked::start();
        let state = Arc::new(ToolState::new(false, false, None));
        let tool = HotkeyTool::new(state.clone());
        let locked_res = tool
            .invoke(serde_json::json!({
                "pid": crate::save_panel::fixture::PANEL_PID,
                "window_id": 1,
                "keys": ["cmd", "shift", "g"]
            }))
            .await;
        assert_eq!(locked_res.is_error, Some(true));
        let locked_json = locked_res.structured_content.expect("structured refusal");
        assert_eq!(locked_json["code"], crate::lockscreen::SCREEN_LOCKED_CODE);
        assert_eq!(locked_json["effect_started"], false);
        drop(_locked);

        let _unlocked = crate::lockscreen::fixture::ScreenLocked::unlocked();
        let _panel = crate::save_panel::fixture::PanelShown::unreadable_folder().install();
        let res = tool
            .invoke(serde_json::json!({
                "pid": crate::save_panel::fixture::PANEL_PID,
                "window_id": 1,
                "keys": ["cmd", "shift", "g"]
            }))
            .await;
        assert_eq!(res.is_error, Some(true));
        let structured = res.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], crate::save_panel::SAVE_PANEL_RESTRICTED);
        assert_eq!(structured["refusal"]["category"], "go_to_folder_shortcut");
        assert_eq!(structured["effect_started"], false);
    }
}
