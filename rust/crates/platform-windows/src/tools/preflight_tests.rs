// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Every mutating Windows tool runs the shared input preflight before it
//! sends, focuses or changes anything. With the preflight forced to refuse,
//! each tool must return the typed refusal and the target window must
//! receive no input.

use super::click::ClickTool;
use super::double_click::DoubleClickTool;
use super::drag::DragTool;
use super::get_window_state::GetWindowStateTool;
use super::hotkey::HotkeyTool;
use super::impl_::ToolState;
use super::invoke_menu::InvokeMenuTool;
use super::press_key::PressKeyTool;
use super::right_click::RightClickTool;
use super::scroll::ScrollTool;
use super::set_value::SetValueTool;
use super::type_text::TypeTextTool;
use crate::input_preflight::forced;
use crate::w32_fixture_tests::{input_desktop_unavailable, Fixture, SERIAL};
use cua_driver_core::protocol::ToolResult;
use cua_driver_core::tool::Tool;
use serde_json::{json, Value};

fn assert_refused(tool: &str, result: &ToolResult) {
    assert_eq!(result.is_error, Some(true), "{tool} was not refused");
    let structured = result
        .structured_content
        .as_ref()
        .unwrap_or_else(|| panic!("{tool}: no structured refusal"));
    assert_eq!(
        structured["code"], "security_prompt_protected",
        "{tool}: {structured}"
    );
    assert_eq!(structured["effect_started"], false, "{tool}");
    assert_eq!(structured["nothing_sent"], true, "{tool}");
}

/// The element token of the snapshot row for the fixture's edit box: rows
/// read `- [N] Edit ...` and tokens are `<snapshot_id>:<N>`.
fn edit_token(state: &Value) -> Option<String> {
    let snapshot = state["snapshot_id"].as_str()?;
    state["tree_markdown"].as_str()?.lines().find_map(|line| {
        let row = line.trim_start().strip_prefix("- [")?;
        let (index, rest) = row.split_once("] ")?;
        if rest != "Edit" && !rest.starts_with("Edit ") {
            return None;
        }
        let index: usize = index.parse().ok()?;
        Some(format!("{snapshot}:{index}"))
    })
}

#[tokio::test]
async fn every_mutating_tool_refuses_before_any_input() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut fixture = Fixture::new();
    let pid = std::process::id();
    let window_id = fixture.hwnd as u64;
    let state = ToolState::new(None);

    // set_value acts on an element from a snapshot: take one of the
    // fixture's edit box before any check is forced.
    let snapshot = GetWindowStateTool {
        state: state.clone(),
    }
    .invoke(json!({"pid": pid, "window_id": window_id, "include_screenshot": false}))
    .await;
    let token = edit_token(snapshot.structured_content.as_ref().unwrap_or(&Value::Null))
        .unwrap_or_else(|| panic!("no edit element in the fixture snapshot: {snapshot:?}"));

    let window = json!({"pid": pid, "window_id": window_id});
    let with = |extra: Value| {
        let mut args = window.clone();
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        args
    };
    let cases: Vec<(&str, Box<dyn Tool>, Value, &str)> = vec![
        (
            "click",
            Box::new(ClickTool {
                state: state.clone(),
            }),
            with(
                json!({"x": 15, "y": 15, "_native_coordinates": true, "_native_window_pixels": true}),
            ),
            "click",
        ),
        (
            "double_click",
            Box::new(DoubleClickTool {
                state: state.clone(),
            }),
            with(
                json!({"x": 15, "y": 15, "_native_coordinates": true, "_native_window_pixels": true}),
            ),
            "click",
        ),
        (
            "right_click",
            Box::new(RightClickTool {
                state: state.clone(),
            }),
            with(
                json!({"x": 15, "y": 15, "_native_coordinates": true, "_native_window_pixels": true}),
            ),
            "target",
        ),
        (
            "drag",
            Box::new(DragTool {
                state: state.clone(),
            }),
            with(json!({
                "from_x": 15, "from_y": 15, "to_x": 60, "to_y": 15,
                "_native_coordinates": true, "_native_window_pixels": true
            })),
            "target",
        ),
        (
            "press_key",
            Box::new(PressKeyTool {
                state: state.clone(),
            }),
            with(json!({"key": "f1"})),
            "key",
        ),
        // The px forms check their own input before the focus click, so a
        // refusal sends nothing, not even the click.
        (
            "press_key (px)",
            Box::new(PressKeyTool {
                state: state.clone(),
            }),
            with(json!({"key": "f1", "x": 15, "y": 15})),
            "key",
        ),
        (
            "hotkey (px)",
            Box::new(HotkeyTool {
                state: state.clone(),
            }),
            with(json!({"keys": ["ctrl", "a"], "x": 15, "y": 15})),
            "hotkey",
        ),
        (
            "type_text (px)",
            Box::new(TypeTextTool {
                state: state.clone(),
            }),
            with(json!({"text": "Hi", "x": 15, "y": 15})),
            "type_text",
        ),
        (
            "hotkey",
            Box::new(HotkeyTool {
                state: state.clone(),
            }),
            with(json!({"keys": ["ctrl", "a"]})),
            "hotkey",
        ),
        (
            "type_text",
            Box::new(TypeTextTool {
                state: state.clone(),
            }),
            with(json!({"text": "Hi"})),
            "type_text",
        ),
        (
            "set_value",
            Box::new(SetValueTool {
                state: state.clone(),
            }),
            json!({"pid": pid, "element_token": token, "value": "Hi"}),
            "set_value",
        ),
        (
            "scroll",
            Box::new(ScrollTool {
                state: state.clone(),
            }),
            with(json!({"direction": "down"})),
            "target",
        ),
        (
            "invoke_menu",
            Box::new(InvokeMenuTool),
            with(json!({"path": ["File"]})),
            "target",
        ),
    ];

    let forced = forced::refuse_all();
    for (name, tool, args, kind) in &cases {
        let result = tool.invoke(args.clone()).await;
        assert_refused(name, &result);
        assert_eq!(forced.take().first().copied(), Some(*kind), "{name}");
        fixture.expect(&[]);
    }
    drop(forced);
    assert_eq!(
        fixture.edit_text(),
        "",
        "set_value changed the edit box after a refusal"
    );

    // The screen-absolute forms check the foreground window, or the window
    // under the point, before anything is sent.
    if let Some(reason) = input_desktop_unavailable() {
        eprintln!("desktop scope skipped: {reason}");
        return;
    }
    if crate::input::mouse::foreground_window().is_err() {
        eprintln!("desktop scope skipped: no foreground window");
        return;
    }
    let desktop: Vec<(&str, Box<dyn Tool>, Value, &str)> = vec![
        (
            "click",
            Box::new(ClickTool {
                state: state.clone(),
            }),
            json!({"scope": "desktop", "x": 140, "y": 140}),
            "click",
        ),
        (
            "press_key",
            Box::new(PressKeyTool {
                state: state.clone(),
            }),
            json!({"scope": "desktop", "key": "f1"}),
            "key",
        ),
        (
            "hotkey",
            Box::new(HotkeyTool {
                state: state.clone(),
            }),
            json!({"scope": "desktop", "keys": ["ctrl", "a"]}),
            "hotkey",
        ),
        (
            "type_text",
            Box::new(TypeTextTool {
                state: state.clone(),
            }),
            json!({"scope": "desktop", "text": "Hi"}),
            "type_text",
        ),
        (
            "drag",
            Box::new(DragTool {
                state: state.clone(),
            }),
            json!({"scope": "desktop", "from_x": 140, "from_y": 140, "to_x": 200, "to_y": 140}),
            "target",
        ),
        (
            "scroll",
            Box::new(ScrollTool {
                state: state.clone(),
            }),
            json!({"scope": "desktop", "x": 140, "y": 140, "direction": "down"}),
            "target",
        ),
    ];
    let forced = forced::refuse_all();
    for (name, tool, args, kind) in &desktop {
        let result = tool.invoke(args.clone()).await;
        assert_refused(&format!("{name} (desktop)"), &result);
        assert_eq!(
            forced.take().first().copied(),
            Some(*kind),
            "{name} (desktop)"
        );
        fixture.expect(&[]);
    }
}
