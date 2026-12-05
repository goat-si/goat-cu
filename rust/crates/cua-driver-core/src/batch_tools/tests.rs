// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::{
    authorization::PermissionMode,
    protocol::ToolResult,
    session_authorization::{
        EffectiveAuthorizationContext, SessionAuthorizationRegistry, SessionModeCeiling,
    },
    tool::{Tool, ToolDef, ToolRegistry},
};

/// A stand-in platform tool that records every call it receives and fails
/// when asked to (`{"fail": true}`, or `fail_message` with optional
/// `fail_structured` content).
struct Probe {
    def: ToolDef,
    calls: Arc<Mutex<Vec<Value>>>,
    pacings: Arc<Mutex<Vec<(String, crate::step_pacing::StepPacing)>>>,
    responses: Arc<Mutex<std::collections::HashMap<String, Value>>>,
    conditional: Arc<Mutex<Vec<(String, Value, Value)>>>,
    events: Arc<Mutex<Vec<super::PaceEvent>>>,
}

#[async_trait]
impl Tool for Probe {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        self.events.lock().unwrap().push(super::PaceEvent::Step {
            tool: self.def.name.clone(),
        });
        self.calls.lock().unwrap().push(args.clone());
        self.pacings
            .lock()
            .unwrap()
            .push((self.def.name.clone(), crate::step_pacing::current()));
        let response = self
            .conditional
            .lock()
            .unwrap()
            .iter()
            .find(|(name, expected, _)| {
                name == &self.def.name
                    && expected.as_object().is_some_and(|fields| {
                        fields
                            .iter()
                            .all(|(key, value)| args.get(key) == Some(value))
                    })
            })
            .map(|(_, _, value)| value.clone())
            .or_else(|| self.responses.lock().unwrap().get(&self.def.name).cloned());
        if let Some(response) = response {
            return if let Some(error) = response.get("error").and_then(Value::as_str) {
                ToolResult::error(error.to_owned())
            } else {
                ToolResult::text("probe response").with_structured(response.clone())
            };
        }
        if let Some(message) = args["fail_message"].as_str() {
            let mut result = ToolResult::error(message.to_owned());
            if args["fail_not_delivered"] == true {
                result =
                    result.with_disposition(cua_driver_contract::ErrorDisposition::NOT_DELIVERED);
            }
            return match args.get("fail_structured") {
                Some(structured) => result.with_structured(structured.clone()),
                None => result,
            };
        }
        if args["refuse"] == true {
            return ToolResult::error(format!("{} refused: nothing sent", self.def.name))
                .with_structured(json!({"code": "background_unavailable", "effect": "refused"}));
        }
        if args["fail"] == true {
            ToolResult::error(format!("{} refused: probe asked to fail", self.def.name))
        } else if self.def.name == "move_cursor" {
            // Its producers attach their own record; nothing guesses one.
            ToolResult::text("move_cursor done").with_action_record(
                crate::action_record::ActionExecutionRecord::cursor_move(
                    crate::action_record::ActionTransport::AgentCursorOverlay,
                    &args,
                ),
            )
        } else {
            ToolResult::text(format!("{} done", self.def.name))
        }
    }
}

struct Harness {
    registry: Arc<ToolRegistry>,
    calls: std::collections::HashMap<&'static str, Arc<Mutex<Vec<Value>>>>,
    pacings: Arc<Mutex<Vec<(String, crate::step_pacing::StepPacing)>>>,
    responses: Arc<Mutex<std::collections::HashMap<String, Value>>>,
    conditional: Arc<Mutex<Vec<(String, Value, Value)>>>,
    events: Arc<Mutex<Vec<super::PaceEvent>>>,
}

impl Harness {
    fn new() -> Self {
        Self::build(false)
    }

    /// A harness whose registry has its own desktop coordinator and lane, for
    /// tests on a paused clock (see `ToolRegistry::isolate_desktop`).
    fn isolated() -> Self {
        Self::build(true)
    }

    fn build(isolate_desktop: bool) -> Self {
        Self::build_with_resolver(isolate_desktop, None)
    }

    fn build_with_resolver(
        isolate_desktop: bool,
        resolver: Option<crate::tool::TokenWindowResolver>,
    ) -> Self {
        let mut registry = ToolRegistry::new();
        let mut calls = std::collections::HashMap::new();
        let pacings: Arc<Mutex<Vec<(String, crate::step_pacing::StepPacing)>>> = Arc::default();
        let responses = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let conditional = Arc::new(Mutex::new(Vec::new()));
        let events: Arc<Mutex<Vec<super::PaceEvent>>> = Arc::default();
        for name in super::BATCHABLE_TOOLS.iter().copied().chain([
            "get_window_state",
            "zoom",
            "invoke_menu",
            "list_windows",
            "list_apps",
        ]) {
            let log = Arc::new(Mutex::new(Vec::new()));
            calls.insert(name, log.clone());
            registry.register(Box::new(Probe {
                def: ToolDef {
                    name: name.into(),
                    description: "probe".into(),
                    input_schema: json!({
                        "type": "object",
                        "properties": {
                            "pid": {"type": "integer"},
                            "window_id": {"type": "integer"},
                            "text": {"type": "string"},
                            "fail": {"type": "boolean"},
                            "fail_message": {"type": "string"},
                            "refuse": {"type": "boolean"},
                            "fail_structured": {"type": "object"},
                            "fail_not_delivered": {"type": "boolean"},
                            "element_token": {"type": "string"},
                            "value": {"type": "string"},
                            "key": {"type": "string"},
                            "keys": {"type": "array", "items": {"type": "string"}, "minItems": 2},
                            "modifiers": {"type": "array", "items": {"type": "string"}},
                            "count": {"type": "integer", "minimum": 1},
                            "query": {"type": "string"},
                            "delivery_mode": {"type": "string"},
                            "path": {"type": "array", "items": {"type": "string"}},
                            "x1": {"type": "number"}, "y1": {"type": "number"},
                            "x2": {"type": "number"}, "y2": {"type": "number"},
                            "include_screenshot": {"type": "boolean"},
                            "on_screen_only": {"type": "boolean"},
                            "since": {"type": "string"},
                            "direction": {"type": "string", "enum": ["up", "down", "left", "right"]},
                            "amount": {"type": "integer", "minimum": 1, "maximum": 50},
                            "x": {"type": "number"},
                            "y": {"type": "number"},
                            "button": {"type": "string", "enum": ["left", "right", "middle"]},
                            "target": {"type": "object"},
                            "full_output": {"type": "boolean"},
                            "tree_format": {"type": "string"},
                            "max_elements": {"type": "integer", "minimum": 1}
                        },
                        "additionalProperties": false
                    }),
                    read_only: matches!(name, "get_window_state" | "zoom"),
                    destructive: false,
                    idempotent: false,
                    open_world: false,
                },
                calls: log,
                pacings: pacings.clone(),
                responses: responses.clone(),
                conditional: conditional.clone(),
                events: events.clone(),
            }));
        }
        // Snapshot 1 is live and was taken of window 9 of pid 42; any other
        // token is stale.
        registry.set_token_window_resolver(resolver.unwrap_or_else(|| {
            Arc::new(|args| {
                args["element_token"]
                    .as_str()
                    .filter(|token| token.starts_with("s00000001:"))
                    .map(|_| (42, 9))
            })
        }));
        registry.register_session_tools();
        if isolate_desktop {
            registry.isolate_desktop();
        }
        let registry = Arc::new(registry);
        registry.init_self_weak();
        Self {
            registry,
            calls,
            pacings,
            responses,
            conditional,
            events,
        }
    }

    fn respond(&self, tool: &str, value: Value) {
        self.responses
            .lock()
            .unwrap()
            .insert(tool.to_owned(), value);
    }

    fn respond_when(&self, tool: &str, args: Value, value: Value) {
        self.conditional
            .lock()
            .unwrap()
            .push((tool.to_owned(), args, value));
    }

    fn hits(&self, tool: &str) -> usize {
        self.calls[tool].lock().unwrap().len()
    }

    fn last(&self, tool: &str) -> Value {
        self.calls[tool]
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("tool was called")
    }

    async fn run(&self, args: Value) -> ToolResult {
        self.registry
            .invoke_with_context(super::RUN_STEPS_TOOL, args, context(None))
            .await
    }
}

fn context(manifest: Option<&str>) -> Arc<EffectiveAuthorizationContext> {
    let mode = if manifest.is_some() {
        PermissionMode::Bounded
    } else {
        PermissionMode::Unrestricted
    };
    let ceiling = SessionModeCeiling::for_trusted_sessions(
        [mode],
        mode == PermissionMode::Unrestricted,
        Duration::from_secs(60),
        Duration::from_secs(30),
    )
    .unwrap();
    let manifest = manifest.map(|source| {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(source.as_bytes()).unwrap();
        Arc::new(crate::session_manifest::load_manifest(file.path()).expect("manifest loads"))
    });
    SessionAuthorizationRegistry::with_ceiling(ceiling)
        .compatibility_context(mode, manifest)
        .unwrap()
}

fn text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|content| match content {
            crate::protocol::Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn panel_listing() -> Value {
    json!({"windows": [{"pid": 42, "window_id": 9, "app_name": "Demo", "title": "Panel", "bounds": {"x": 0, "y": 0, "width": 10, "height": 10}, "is_on_screen": true, "z_index": 1}], "enumeration_complete": true, "authoritative_window_ids": [9]})
}

fn save_state() -> Value {
    json!({"pid": 42, "window_id": 9, "snapshot_id": "s00000001", "elements": [{"element_index": 1, "element_token": "s00000001:1", "role": "AXButton", "label": "Save", "depth": 1, "frame": {"x": 0, "y": 0, "w": 10, "h": 10}}], "tree_markdown": "- AXButton \"Save\""})
}

fn test_window(id: u64, on_screen: bool) -> Value {
    json!({"pid": 42, "window_id": id, "app_name": "Demo", "title": "Main", "bounds": {"x": 0, "y": 0, "width": 10, "height": 10}, "is_on_screen": on_screen, "z_index": 1})
}

fn empty_state() -> Value {
    let mut state = save_state();
    state["elements"] = json!([]);
    state["tree_markdown"] = json!("");
    state
}

#[tokio::test]
async fn check_results_do_not_echo_expected_values_on_success_or_failure() {
    for phase in ["expect", "wait_for"] {
        for success in [true, false] {
            for field in ["value", "value_contains"] {
                let harness = Harness::new();
                let mut state = save_state();
                state["elements"][0]["value"] = json!("sentinel-private-value");
                state["elements"][0]["enabled"] = json!(true);
                harness.respond("get_window_state", state);
                let mut check =
                    json!({"pid":42,"window_id":9,"name":"Save","enabled":success,"timeout_ms":0});
                check[field] = json!("sentinel-private-value");
                let mut step = json!({});
                step[phase] = check;
                let result = harness.run(json!({"steps":[step]})).await;
                assert_eq!(result.is_error == Some(true), !success, "{result:?}");
                assert!(
                    !text(&result).contains("sentinel-private-value"),
                    "{}",
                    text(&result)
                );
                assert!(!result
                    .structured_content
                    .unwrap()
                    .to_string()
                    .contains("sentinel-private-value"));
            }
        }
    }
}

#[tokio::test]
async fn incomplete_observation_never_proves_gone_and_preserves_result_shape() {
    let harness = Harness::new();
    let mut state = empty_state();
    state["observation_complete"] = json!(false);
    state["observation_incomplete_reasons"] = json!([
        {"kind":"unknown","detail":"not_asserted"},
        {"kind":"budget","detail":"node_budget"}
    ]);
    harness.respond("get_window_state", state);
    let result = harness.run(json!({"steps":[{"expect":{"pid":42,"window_id":9,"name":"Save","gone":true,"timeout_ms":0}}]})).await.structured_content.unwrap();
    assert_eq!(
        result["steps"][0]["code"], "incomplete_observation",
        "{result}"
    );
    assert!(result["steps"][0]["message"]
        .as_str()
        .unwrap()
        .contains("node_budget"));
    for key in ["total", "executed", "failed_step", "steps"] {
        assert!(result.get(key).is_some(), "{result}");
    }
    assert_eq!(harness.hits("get_window_state"), 1);
}

#[tokio::test]
async fn incomplete_observation_never_proves_a_unique_target() {
    let harness = Harness::new();
    let mut state = save_state();
    state["observation_complete"] = json!(false);
    state["observation_incomplete_reasons"] = json!([{"kind":"budget","detail":"node_budget"}]);
    harness.respond("get_window_state", state);
    let result = harness.run(json!({"steps":[{"click":{"pid":42,"window_id":9,"role":"button","name":"Save"},"timeout_ms":0}]})).await.structured_content.unwrap();
    assert_eq!(
        result["steps"][0]["code"], "incomplete_observation",
        "{result}"
    );
    assert_eq!(harness.hits("click"), 0);
}

#[tokio::test]
async fn incomplete_failure_keeps_the_existing_batch_result_shape() {
    let mut results = Vec::new();
    for incomplete in [false, true] {
        let harness = Harness::new();
        let mut state = empty_state();
        if incomplete {
            state["observation_complete"] = json!(false);
            state["observation_incomplete_reasons"] =
                json!([{"kind":"budget","detail":"node_budget"}]);
        }
        harness.respond("get_window_state", state);
        results.push(harness.run(json!({"steps":[{"click":{"pid":42,"window_id":9,"name":"Save"},"timeout_ms":0}]})).await.structured_content.unwrap());
    }
    assert_eq!(results[0]["steps"][0]["code"], "not_found");
    assert_eq!(results[1]["steps"][0]["code"], "incomplete_observation");
    for key in ["total", "executed", "failed_step", "effect"] {
        assert_eq!(results[0].get(key), results[1].get(key), "key {key}");
    }
    for key in ["index", "tool", "ok", "phase", "effect"] {
        assert_eq!(
            results[0]["steps"][0].get(key),
            results[1]["steps"][0].get(key),
            "key {key}"
        );
    }
    for key in ["code", "message"] {
        assert!(
            results
                .iter()
                .all(|result| result[key].is_string() && result["steps"][0][key].is_string()),
            "key {key}"
        );
    }
}

#[tokio::test]
async fn observed_presence_does_not_require_a_complete_tree() {
    let harness = Harness::new();
    let mut state = save_state();
    state["observation_complete"] = json!(false);
    state["observation_incomplete_reasons"] = json!([{"kind":"budget","detail":"node_budget"}]);
    harness.respond("get_window_state", state);
    let result = harness
        .run(json!({"steps":[{"expect":{"pid":42,"window_id":9,"name":"Save","timeout_ms":0}}]}))
        .await
        .structured_content
        .unwrap();
    assert_eq!(result["steps"][0]["ok"], true, "{result}");
}

#[tokio::test]
async fn unique_pick_accepts_complete_and_unasserted_but_not_incomplete_reads() {
    for (metadata, allowed) in [
        (json!({"observation_complete":true}), true),
        (json!({}), true),
        (
            json!({"observation_complete":false,"observation_incomplete_reasons":[{"kind":"budget","detail":"node_budget"}]}),
            false,
        ),
    ] {
        let harness = Harness::new();
        let mut state = save_state();
        state
            .as_object_mut()
            .unwrap()
            .extend(metadata.as_object().unwrap().clone());
        harness.respond("get_window_state", state);
        let result = harness
            .run(json!({"steps":[{"click":{"pid":42,"window_id":9,"name":"Save"},"timeout_ms":0}]}))
            .await
            .structured_content
            .unwrap();
        assert_eq!(
            result["steps"][0]["ok"] == true,
            allowed,
            "{metadata} {result}"
        );
        assert_eq!(harness.hits("click"), usize::from(allowed));
    }
}

#[tokio::test]
async fn excluded_menu_scope_never_proves_absence() {
    let harness = Harness::new();
    let mut state = empty_state();
    state["observation_complete"] = json!(true);
    state["observation_scope_exclusions"] =
        json!([{"kind":"closed_menus_not_expanded","element_indices":null}]);
    harness.respond("get_window_state", state);
    let result = harness.run(json!({"steps":[{"expect":{"pid":42,"window_id":9,"role":"menu_item","name":"Save","gone":true,"timeout_ms":0}}]})).await.structured_content.unwrap();
    assert_eq!(
        result["steps"][0]["code"], "incomplete_observation",
        "{result}"
    );
    assert!(result["steps"][0]["message"]
        .as_str()
        .unwrap()
        .contains("closed_menus_not_expanded"));
}

#[tokio::test]
async fn collapsed_list_scope_never_proves_gone_unique_or_nth() {
    for role in [
        "listitem",
        "option",
        "row",
        "cell",
        "DataItem",
        "AXRow",
        "AXCell",
        "table cell",
    ] {
        for mode in ["gone", "unique", "nth"] {
            let harness = Harness::new();
            let mut state = if mode == "gone" {
                empty_state()
            } else {
                save_state()
            };
            if mode != "gone" {
                state["elements"][0]["role"] = json!(role);
            }
            state["observation_complete"] = json!(true);
            state["observation_scope_exclusions"] =
                json!([{"kind":"collapsed_lists_not_expanded"}]);
            harness.respond("get_window_state", state);
            let mut target = json!({"pid":42,"window_id":9,"role":role,"name":"Save"});
            let step = if mode == "gone" {
                target["gone"] = json!(true);
                target["timeout_ms"] = json!(0);
                json!({"expect":target})
            } else {
                if mode == "nth" {
                    target["nth"] = json!(0);
                }
                json!({"click":target,"timeout_ms":0})
            };
            let result = harness
                .run(json!({"steps":[step]}))
                .await
                .structured_content
                .unwrap();
            assert_eq!(
                result["steps"][0]["code"], "incomplete_observation",
                "{role} {mode}: {result}"
            );
            assert_eq!(harness.hits("click"), 0);
        }
    }
}

#[tokio::test]
async fn exclusion_content_roles_and_unverified_content_are_guarded() {
    for kind in ["closed_menus_not_expanded", "collapsed_lists_not_expanded"] {
        for role in [
            "statictext",
            "static_text",
            "AXStaticText",
            "label",
            "text",
            "heading",
            "paragraph",
            "image",
            "hyperlink",
        ] {
            let harness = Harness::new();
            let mut state = empty_state();
            state["observation_complete"] = json!(true);
            state["observation_scope_exclusions"] = json!([{"kind":kind}]);
            harness.respond("get_window_state", state);
            let result = harness.run(json!({"steps":[{"expect":{"pid":42,"window_id":9,"role":role,"name":"Save","gone":true,"timeout_ms":0}}]})).await.structured_content.unwrap();
            assert_eq!(
                result["steps"][0]["code"], "incomplete_observation",
                "{kind} {role}: {result}"
            );
        }
        for role in ["button", "checkbox", "textfield", "slider"] {
            for verified in [true, false] {
                let harness = Harness::new();
                let mut state = empty_state();
                let mut budget = crate::walk_budget::WalkBudget::nodes_only(10);
                budget.assert_exhaustive();
                let kind_value = if kind == "closed_menus_not_expanded" {
                    cua_driver_contract::ScopeExclusionKind::ClosedMenusNotExpanded
                } else {
                    cua_driver_contract::ScopeExclusionKind::CollapsedListsNotExpanded
                };
                if verified {
                    budget.record_verified_scope_exclusion(kind_value, None);
                } else {
                    budget.record_scope_exclusion(kind_value, None);
                }
                budget.outcome().apply(&mut state);
                harness.respond("get_window_state", state);
                let result = harness.run(json!({"steps":[{"expect":{"pid":42,"window_id":9,"role":role,"name":"Save","gone":true,"timeout_ms":0}}]})).await.structured_content.unwrap();
                assert_eq!(
                    result["steps"][0]["code"] == "incomplete_observation",
                    !verified,
                    "{kind} {role} verified={verified}: {result}"
                );
                if verified {
                    assert_eq!(result["steps"][0]["ok"], true, "{result}");
                }
            }
        }
    }
}

#[tokio::test]
async fn unknown_scope_exclusion_fails_closed_for_all_selectors() {
    for role in ["button", "menu", "row", "statictext"] {
        for mode in ["gone", "unique", "nth"] {
            let harness = Harness::new();
            let mut state = if mode == "gone" {
                empty_state()
            } else {
                save_state()
            };
            state["elements"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .for_each(|item| item["role"] = json!(role));
            state["observation_complete"] = json!(true);
            state["observation_scope_exclusions"] = json!([{"kind":"future_kind"}]);
            harness.respond("get_window_state", state);
            let mut target = json!({"pid":42,"window_id":9,"role":role,"name":"Save"});
            let step = if mode == "gone" {
                target["gone"] = json!(true);
                target["timeout_ms"] = json!(0);
                json!({"expect":target})
            } else {
                if mode == "nth" {
                    target["nth"] = json!(0);
                }
                json!({"click":target,"timeout_ms":0})
            };
            let result = harness
                .run(json!({"steps":[step]}))
                .await
                .structured_content
                .unwrap();
            assert_eq!(
                result["steps"][0]["code"], "incomplete_observation",
                "{role} {mode}: {result}"
            );
            assert_eq!(harness.hits("click"), 0);
            assert!(!result.to_string().contains("future_kind"));
        }
    }
}

#[tokio::test]
async fn completeness_metadata_truth_table_for_gone() {
    let cases = [
        (json!({"observation_complete":true}), false),
        (
            json!({"observation_complete":true,"observation_incomplete_reasons":[]}),
            false,
        ),
        (json!({}), false),
        (
            json!({"observation_incomplete_reasons":[{"kind":"unknown","detail":"not_asserted"}]}),
            false,
        ),
        (
            json!({"observation_complete":false,"observation_incomplete_reasons":[{"kind":"unknown","detail":"not_asserted"}]}),
            false,
        ),
        (
            json!({"observation_incomplete_reasons":[{"kind":"budget","detail":"time_budget"}]}),
            true,
        ),
        (
            json!({"observation_complete":true,"observation_incomplete_reasons":[{"kind":"budget","detail":"node_budget"}]}),
            true,
        ),
        (
            json!({"observation_complete":true,"observation_incomplete_reasons":[{"kind":"unknown","detail":"not_asserted"}]}),
            true,
        ),
        (
            json!({"observation_complete":false,"observation_incomplete_reasons":[]}),
            true,
        ),
        (json!({"observation_complete":false}), true),
        (json!({"observation_complete":"yes"}), true),
        (
            json!({"observation_incomplete_reasons":[{"kind":"arbitrary","detail":"secret"}]}),
            true,
        ),
    ];
    for (metadata, incomplete) in cases {
        let harness = Harness::new();
        let mut state = empty_state();
        state
            .as_object_mut()
            .unwrap()
            .extend(metadata.as_object().unwrap().clone());
        harness.respond("get_window_state", state);
        let result = harness.run(json!({"steps":[{"expect":{"pid":42,"window_id":9,"name":"Save","gone":true,"timeout_ms":0}}]})).await.structured_content.unwrap();
        assert_eq!(
            result["steps"][0]["code"] == "incomplete_observation",
            incomplete,
            "metadata={metadata} result={result}"
        );
        if metadata.to_string().contains("secret") {
            assert!(!result.to_string().contains("secret"), "{result}");
        }
    }
}

#[tokio::test]
async fn incomplete_nth_cannot_prove_field_state() {
    let harness = Harness::new();
    let mut state = save_state();
    state["elements"][0]["enabled"] = json!(true);
    state["observation_complete"] = json!(false);
    state["observation_incomplete_reasons"] = json!([{"kind":"budget","detail":"node_budget"}]);
    harness.respond("get_window_state", state);
    let result = harness.run(json!({"steps":[{"expect":{"pid":42,"window_id":9,"name":"Save","nth":0,"enabled":true,"timeout_ms":0}}]})).await.structured_content.unwrap();
    assert_eq!(
        result["steps"][0]["code"], "incomplete_observation",
        "{result}"
    );
}

#[tokio::test]
async fn incomplete_miss_is_not_lost_to_a_larger_complete_window() {
    let harness = Harness::new();
    harness.respond(
        "list_windows",
        json!({"windows":[test_window(7,true),test_window(8,true)]}),
    );
    let mut incomplete = empty_state();
    incomplete["window_id"] = json!(7);
    incomplete["observation_complete"] = json!(false);
    incomplete["observation_incomplete_reasons"] =
        json!([{"kind":"budget","detail":"node_budget"}]);
    let mut complete = save_state();
    complete["window_id"] = json!(8);
    complete["observation_complete"] = json!(true);
    complete["elements"][0]["label"] = json!("Other");
    complete["tree_markdown"] = json!("");
    harness.respond_when("get_window_state", json!({"window_id":7}), incomplete);
    harness.respond_when("get_window_state", json!({"window_id":8}), complete);
    let result = harness
        .run(json!({"steps":[{"expect":{"pid":42,"name":"Save","timeout_ms":0}}]}))
        .await
        .structured_content
        .unwrap();
    assert_eq!(
        result["steps"][0]["code"], "incomplete_observation",
        "{result}"
    );
}

#[tokio::test]
async fn observed_ambiguity_wins_except_for_positional_targets() {
    for (nth, expected) in [(None, "ambiguous"), (Some(0), "incomplete_observation")] {
        let harness = Harness::new();
        let mut state = save_state();
        let mut second = state["elements"][0].clone();
        second["element_index"] = json!(2);
        second["element_token"] = json!("s00000001:2");
        state["elements"].as_array_mut().unwrap().push(second);
        state["observation_complete"] = json!(false);
        state["observation_incomplete_reasons"] = json!([{"kind":"budget","detail":"node_budget"}]);
        harness.respond("get_window_state", state);
        let mut target = json!({"pid":42,"window_id":9,"name":"Save"});
        if let Some(nth) = nth {
            target["nth"] = json!(nth);
        }
        let result = harness
            .run(json!({"steps":[{"click":target,"timeout_ms":0}]}))
            .await
            .structured_content
            .unwrap();
        assert_eq!(result["steps"][0]["code"], expected, "{result}");
        assert_eq!(harness.hits("click"), 0);
    }
}

#[tokio::test]
async fn incomplete_visible_exact_match_does_not_hide_full_read() {
    let harness = Harness::new();
    let mut visible = save_state();
    visible["observation_complete"] = json!(false);
    visible["observation_incomplete_reasons"] = json!([{"kind":"budget","detail":"node_budget"}]);
    let mut full = save_state();
    full["observation_complete"] = json!(true);
    full["elements"][0]["element_token"] = json!("s00000002:1");
    harness.respond("get_window_state", full);
    harness.respond_when("get_window_state", json!({"tree_format":"both"}), visible);
    let result = harness.run(json!({"steps":[{"click":{"pid":42,"window_id":9,"role":"button","name":"Save"},"timeout_ms":0}]})).await.structured_content.unwrap();
    assert_eq!(
        harness.last("click")["element_token"],
        "s00000002:1",
        "{result}"
    );
}

#[tokio::test]
async fn complete_and_unasserted_visible_exact_matches_remain_usable() {
    for complete in [false, true] {
        let harness = Harness::new();
        let mut state = save_state();
        if complete {
            state["observation_complete"] = json!(true);
        }
        harness.respond("get_window_state", state);
        let result = harness.run(json!({"steps":[{"click":{"pid":42,"window_id":9,"role":"button","name":"Save"},"timeout_ms":0}]})).await.structured_content.unwrap();
        assert_eq!(result["steps"][0]["ok"], true, "{result}");
        assert_eq!(harness.hits("get_window_state"), 1);
    }
}

#[tokio::test]
async fn exclusion_scope_applies_only_to_menu_or_roleless_selectors() {
    for (role, blocked) in [
        (None, true),
        (Some("AXMenuItem"), true),
        (Some("check menu item"), true),
        (Some("menuitemcheckbox"), true),
        (Some("menuitemradio"), true),
        (Some("button"), false),
        (Some("push button"), false),
        (Some("menu_button"), false),
        (Some("menu_bar"), false),
        (Some("menu_bar_item"), false),
    ] {
        let harness = Harness::new();
        let mut state = empty_state();
        state["observation_complete"] = json!(true);
        state["observation_scope_exclusions"] = json!([{"kind":"closed_menus_not_expanded"}]);
        harness.respond("get_window_state", state);
        let mut check = json!({"pid":42,"window_id":9,"name":"Save","gone":true,"timeout_ms":0});
        if let Some(role) = role {
            check["role"] = json!(role);
        }
        let result = harness
            .run(json!({"steps":[{"expect":check}]}))
            .await
            .structured_content
            .unwrap();
        assert_eq!(
            result["steps"][0]["code"] == "incomplete_observation",
            blocked,
            "role={role:?} result={result}"
        );
    }
    for role in ["menuitemcheckbox", "menuitemradio"] {
        let harness = Harness::new();
        let mut state = save_state();
        state["elements"][0]["role"] = json!("AXMenuItem");
        state["observation_complete"] = json!(true);
        state["observation_scope_exclusions"] = json!([{"kind":"closed_menus_not_expanded"}]);
        harness.respond("get_window_state", state);
        let result = harness.run(json!({"steps":[{"click":{"pid":42,"window_id":9,"role":role,"name":"Save"},"timeout_ms":0}]})).await.structured_content.unwrap();
        assert_eq!(
            result["steps"][0]["code"], "incomplete_observation",
            "{role}: {result}"
        );
        assert_eq!(harness.hits("click"), 0);
    }
}

#[tokio::test]
async fn malformed_registry_output_reaches_locator_as_incomplete_for_gone_and_unique() {
    for has_candidate in [false, true] {
        let harness = Harness::new();
        let mut state = if has_candidate {
            save_state()
        } else {
            empty_state()
        };
        state["observation_complete"] = json!("untrusted secret");
        state["observation_incomplete_reasons"] = json!([{"kind":"budget","detail":"node_budget"}]);
        harness.respond("get_window_state", state);
        let direct = harness
            .registry
            .invoke(
                "get_window_state",
                json!({"pid":42,"window_id":9,"full_output":true}),
            )
            .await;
        assert_eq!(direct.is_error, Some(true));
        assert_eq!(
            direct.structured_content.as_ref().unwrap()["code"],
            "typed_output_mismatch"
        );
        let details =
            &direct.structured_content.as_ref().unwrap()["malformed_completeness_details"];
        assert!(
            details
                .as_array()
                .unwrap()
                .contains(&json!("malformed_completeness")),
            "{details}"
        );
        assert!(
            details
                .as_array()
                .unwrap()
                .contains(&json!("budget/node_budget")),
            "{details}"
        );
        let step = if has_candidate {
            json!({"click":{"pid":42,"window_id":9,"name":"Save"},"timeout_ms":0})
        } else {
            json!({"expect":{"pid":42,"window_id":9,"name":"Save","gone":true,"timeout_ms":0}})
        };
        let result = harness
            .run(json!({"steps":[step]}))
            .await
            .structured_content
            .unwrap();
        assert_eq!(
            result["steps"][0]["code"], "incomplete_observation",
            "{result}"
        );
        assert!(!result.to_string().contains("untrusted secret"));
        assert_eq!(harness.hits("click"), 0);
    }
}

#[tokio::test]
async fn provider_error_cannot_spoof_the_locator_deadline_sentinel() {
    let harness = Harness::new();
    harness.respond(
        "get_window_state",
        json!({"error":"locator_deadline_expired"}),
    );
    let result = harness
        .run(json!({"steps":[{"expect":{"pid":42,"window_id":9,"name":"Save","timeout_ms":0}}]}))
        .await
        .structured_content
        .unwrap();
    assert_eq!(result["steps"][0]["code"], "read_failed", "{result}");
}

#[tokio::test]
async fn a_partial_global_listing_never_proves_gone_across_an_app() {
    let harness = Harness::new();
    harness.respond(
        "list_apps",
        json!({"apps": [{"pid": 42, "name": "Demo", "running": true, "active": false}]}),
    );
    harness.respond(
        "list_windows",
        json!({"windows": [test_window(7, true)], "enumeration_complete": false}),
    );
    harness.respond_when(
        "list_windows",
        json!({"pid": 42}),
        json!({"windows": [test_window(7, true)], "enumeration_complete": false}),
    );
    harness.respond("get_window_state", empty_state());
    let result = harness.run(json!({"steps": [{"expect": {"app": "Demo", "name": "Save", "gone": true, "timeout_ms": 0}}]})).await.structured_content.unwrap();
    assert_eq!(result["steps"][0]["code"], "gone_unconfirmed", "{result}");
}

#[tokio::test]
async fn a_hidden_authoritative_window_keeps_gone_unproven_even_with_known_candidates() {
    let harness = Harness::new();
    harness.respond("list_windows", json!({"windows": [test_window(7, true)], "enumeration_complete": true, "authoritative_window_ids": [7, 9]}));
    harness.respond("get_window_state", empty_state());
    let result = harness.run(json!({"steps": [{"expect": {"pid": 42, "name": "Save", "gone": true, "timeout_ms": 0}}]})).await.structured_content.unwrap();
    assert_eq!(result["steps"][0]["code"], "gone_unconfirmed", "{result}");
}

#[tokio::test]
async fn gone_reads_every_matching_window_not_only_the_first_four_or_on_screen() {
    let harness = Harness::new();
    let windows: Vec<Value> = (1..=5).map(|id| test_window(id, id != 5)).collect();
    harness.respond("list_windows", json!({"windows": windows, "enumeration_complete": true, "authoritative_window_ids": [1, 2, 3, 4, 5]}));
    harness.respond("get_window_state", empty_state());
    harness.respond_when("get_window_state", json!({"window_id": 5}), save_state());
    let result = harness.run(json!({"steps": [{"expect": {"pid": 42, "name": "Save", "gone": true, "timeout_ms": 0}}]})).await.structured_content.unwrap();
    assert_eq!(result["steps"][0]["code"], "still_present", "{result}");
    assert_eq!(harness.hits("get_window_state"), 5);
}

#[tokio::test]
async fn a_window_only_in_the_complete_pid_listing_is_not_gone() {
    let harness = Harness::new();
    harness.respond(
        "list_apps",
        json!({"apps": [{"pid": 42, "name": "Demo", "running": true, "active": false}]}),
    );
    harness.respond_when("list_windows", json!({"pid": 42}), panel_listing());
    harness.respond("get_window_state", save_state());
    let result = harness.run(json!({"steps": [{"expect": {"app": "Demo", "window": "Panel", "name": "Save", "gone": true, "timeout_ms": 0}}]})).await.structured_content.unwrap();
    assert_eq!(result["steps"][0]["code"], "still_present", "{result}");
    assert_eq!(harness.last("get_window_state")["window_id"], 9);
    assert_eq!(harness.last("list_windows")["pid"], 42);
}

#[tokio::test]
async fn a_window_in_the_complete_pid_listing_is_read() {
    let harness = Harness::new();
    harness.respond("list_windows", panel_listing());
    harness.respond("get_window_state", save_state());
    let result = harness.run(json!({"steps": [{"expect": {"pid": 42, "window": "Panel", "name": "Save", "gone": true, "timeout_ms": 0}}]})).await.structured_content.unwrap();
    assert_eq!(result["steps"][0]["code"], "still_present", "{result}");
    assert_eq!(harness.last("get_window_state")["window_id"], 9);
}

#[tokio::test]
async fn a_hidden_window_still_in_the_authoritative_ids_is_not_gone() {
    let harness = Harness::new();
    harness.respond(
        "list_windows",
        json!({"windows": [], "enumeration_complete": true, "authoritative_window_ids": [9]}),
    );
    let result = harness.run(json!({"steps": [{"expect": {"pid": 42, "window_id": 9, "window": "Panel", "name": "Save", "gone": true, "timeout_ms": 0}}]})).await.structured_content.unwrap();
    assert_eq!(result["steps"][0]["code"], "gone_unconfirmed", "{result}");
    assert_eq!(harness.hits("get_window_state"), 0);
}

#[tokio::test]
async fn closure_listing_matches_all_resolved_app_pids() {
    let harness = Harness::new();
    harness.respond(
        "list_apps",
        json!({"apps": [
            {"pid": 42, "name": "Demo", "running": true, "active": false},
            {"pid": 43, "name": "Demo", "running": true, "active": false}
        ]}),
    );
    let mut first = panel_listing();
    first["windows"][0]["title"] = json!("Other");
    let mut second = panel_listing();
    second["windows"][0]["pid"] = json!(43);
    second["windows"][0]["app_name"] = json!("Helper");
    harness.respond_when("list_windows", json!({"pid": 42}), first);
    harness.respond_when("list_windows", json!({"pid": 43}), second);
    harness.respond("get_window_state", save_state());
    let result = harness.run(json!({"steps": [{"expect": {"app": "Demo", "window": "Panel", "name": "Save", "gone": true, "timeout_ms": 0}}]})).await.structured_content.unwrap();
    assert_eq!(result["steps"][0]["code"], "still_present", "{result}");
    assert_eq!(harness.last("get_window_state")["pid"], 43);
}

#[tokio::test]
async fn gone_is_not_satisfied_by_a_read_error_on_a_listed_window() {
    let harness = Harness::new();
    harness.respond(
        "get_window_state",
        json!({"error": "accessibility unavailable"}),
    );
    harness.respond(
        "list_windows",
        json!({"windows": [{"pid": 42, "window_id": 7, "app_name": "Demo", "title": "Main", "bounds": {"x": 0, "y": 0, "width": 10, "height": 10}, "is_on_screen": false, "z_index": 1}]}),
    );
    let result = harness.run(json!({"steps": [{"expect": {"pid": 42, "window_id": 7, "name": "Save", "gone": true, "timeout_ms": 0}}]})).await;
    let result = result.structured_content.unwrap();
    assert_eq!(result["steps"][0]["code"], "gone_unconfirmed", "{result}");
    assert!(result["steps"][0]["message"]
        .as_str()
        .unwrap()
        .contains("accessibility unavailable"));
    assert_eq!(harness.hits("get_window_state"), 1);
    assert_eq!(harness.hits("list_windows"), 1);
    let args = harness.last("list_windows");
    assert_eq!(args["pid"], 42);
    assert_eq!(args["on_screen_only"], false);
    assert!(args.get("limit").is_none());
}

#[tokio::test]
async fn gone_is_satisfied_when_the_authoritative_ids_lack_the_window() {
    let harness = Harness::new();
    harness.respond("get_window_state", json!({"error": "window closed"}));
    harness.respond(
        "list_windows",
        json!({"windows": [], "enumeration_complete": true, "authoritative_window_ids": [5]}),
    );
    let result = harness.run(json!({"steps": [{"expect": {"pid": 42, "window_id": 7, "name": "Save", "gone": true, "timeout_ms": 0}}]})).await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.hits("get_window_state"), 1);
    assert_eq!(harness.hits("list_windows"), 1);
}

#[tokio::test]
async fn a_window_left_out_of_the_list_but_still_authoritative_is_not_gone() {
    let harness = Harness::new();
    harness.respond(
        "get_window_state",
        json!({"error": "no accessibility window"}),
    );
    harness.respond(
        "list_windows",
        json!({"windows": [], "enumeration_complete": true, "authoritative_window_ids": [7]}),
    );
    let result = harness.run(json!({"steps": [{"expect": {"pid": 42, "window_id": 7, "name": "Save", "gone": true, "timeout_ms": 0}}]})).await;
    let result = result.structured_content.unwrap();
    assert_eq!(result["steps"][0]["code"], "gone_unconfirmed", "{result}");
}

#[tokio::test]
async fn a_listing_without_closure_evidence_never_proves_gone() {
    for listing in [
        json!({"windows": []}),
        json!({"windows": [], "enumeration_complete": false}),
    ] {
        let harness = Harness::new();
        harness.respond("get_window_state", json!({"error": "window closed"}));
        harness.respond("list_windows", listing.clone());
        let result = harness.run(json!({"steps": [{"expect": {"pid": 42, "window_id": 7, "name": "Save", "gone": true, "timeout_ms": 0}}]})).await;
        let result = result.structured_content.unwrap();
        assert_eq!(
            result["steps"][0]["code"], "gone_unconfirmed",
            "{listing} {result}"
        );
    }
}

#[tokio::test]
async fn a_window_missing_from_the_list_is_gone_only_when_the_listing_is_complete() {
    for (listing, closed) in [
        (json!({"windows": []}), false),
        (json!({"windows": [], "enumeration_complete": false}), false),
        (json!({"windows": [], "enumeration_complete": true}), false),
        (
            json!({"windows": [], "enumeration_complete": true, "authoritative_window_ids": ["7"]}),
            false,
        ),
        (
            json!({"windows": [], "enumeration_complete": true, "authoritative_window_ids": [7]}),
            false,
        ),
        (
            json!({"windows": [], "enumeration_complete": true, "authoritative_window_ids": []}),
            true,
        ),
    ] {
        let harness = Harness::new();
        harness.respond("list_windows", listing.clone());
        let result = harness
            .run(json!({"steps": [{"expect": {"pid": 42, "name": "Save", "gone": true, "timeout_ms": 0}}]}))
            .await;
        if closed {
            assert_ne!(result.is_error, Some(true), "{listing} {}", text(&result));
        } else {
            let result = result.structured_content.unwrap();
            assert_eq!(
                result["steps"][0]["code"], "gone_unconfirmed",
                "{listing} {result}"
            );
        }
        assert_eq!(harness.hits("get_window_state"), 0, "{listing}");
    }
}

#[tokio::test]
async fn a_pidless_gone_check_is_never_proven_by_a_global_listing() {
    let harness = Harness::new();
    harness.respond(
        "list_windows",
        json!({"windows": [], "enumeration_complete": true}),
    );
    let result = harness
        .run(json!({"steps": [{"expect": {"window": "Panel", "name": "Save", "gone": true, "timeout_ms": 0}}]}))
        .await;
    let result = result.structured_content.unwrap();
    assert_eq!(result["steps"][0]["code"], "gone_unconfirmed", "{result}");
}

#[tokio::test]
async fn a_hidden_window_leaves_a_title_closure_unproven() {
    let main = json!({"pid": 42, "window_id": 7, "app_name": "Demo", "title": "Main", "bounds": {"x": 0, "y": 0, "width": 10, "height": 10}, "is_on_screen": true, "z_index": 1});
    for (ids, closed) in [(json!([7, 9]), false), (json!([7]), true)] {
        let harness = Harness::new();
        harness.respond(
            "list_windows",
            json!({"windows": [main.clone()], "enumeration_complete": true, "authoritative_window_ids": ids.clone()}),
        );
        let result = harness
            .run(json!({"steps": [{"expect": {"pid": 42, "window": "Panel", "name": "Save", "gone": true, "timeout_ms": 0}}]}))
            .await;
        if closed {
            assert_ne!(result.is_error, Some(true), "{ids} {}", text(&result));
        } else {
            let result = result.structured_content.unwrap();
            assert_eq!(
                result["steps"][0]["code"], "gone_unconfirmed",
                "{ids} {result}"
            );
        }
    }
}

#[tokio::test]
async fn an_app_that_is_not_running_is_gone() {
    let harness = Harness::new();
    harness.respond("list_windows", json!({"windows": []}));
    harness.respond("list_apps", json!({"apps": []}));
    let result = harness
        .run(json!({"steps": [{"expect": {"app": "Demo", "name": "Save", "gone": true, "timeout_ms": 0}}]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
}

#[tokio::test]
async fn a_listing_without_a_window_list_never_proves_gone() {
    let harness = Harness::new();
    harness.respond("get_window_state", json!({"error": "window closed"}));
    harness.respond("list_windows", json!({"note": "no windows key"}));
    let result = harness.run(json!({"steps": [{"expect": {"pid": 42, "window_id": 7, "name": "Save", "gone": true, "timeout_ms": 0}}]})).await;
    let result = result.structured_content.unwrap();
    assert_eq!(result["steps"][0]["code"], "lookup_failed", "{result}");
    assert_eq!(harness.hits("list_windows"), 1);
}

#[tokio::test]
async fn list_apps_error_never_proves_gone() {
    let harness = Harness::new();
    harness.respond("list_windows", json!({"windows": []}));
    harness.respond("list_apps", json!({"error": "app enumeration failed"}));
    let result = harness.run(json!({"steps": [{"expect": {"app": "Demo", "name": "Save", "gone": true, "timeout_ms": 0}}]})).await;
    let result = result.structured_content.unwrap();
    assert_eq!(result["steps"][0]["code"], "lookup_failed", "{result}");
    assert!(result["steps"][0]["message"]
        .as_str()
        .unwrap()
        .contains("app enumeration failed"));
    assert_eq!(harness.hits("list_windows"), 0);
    assert_eq!(harness.hits("list_apps"), 1);
    assert_eq!(harness.hits("get_window_state"), 0);
}

#[tokio::test]
async fn gone_listing_error_does_not_prove_absence() {
    let harness = Harness::new();
    harness.respond("get_window_state", json!({"error": "read failed"}));
    harness.respond(
        "list_windows",
        json!({"error": "window enumeration failed"}),
    );
    let result = harness.run(json!({"steps": [{"expect": {"pid": 42, "window_id": 7, "name": "Save", "gone": true, "timeout_ms": 0}}]})).await;
    let result = result.structured_content.unwrap();
    assert_eq!(result["steps"][0]["code"], "lookup_failed", "{result}");
    assert!(result["steps"][0]["message"]
        .as_str()
        .unwrap()
        .contains("window enumeration failed"));
    assert_eq!(harness.hits("get_window_state"), 1);
    assert_eq!(harness.hits("list_windows"), 1);
}

#[tokio::test]
async fn run_steps_partial_promotion_unchanged() {
    let harness = Harness::new();
    harness.respond("get_window_state", json!({"error": "read failed"}));
    harness.respond(
        "list_windows",
        json!({"windows": [{"pid": 42, "window_id": 7, "app_name": "Demo", "title": "Main", "bounds": {"x": 0, "y": 0, "width": 10, "height": 10}, "is_on_screen": true, "z_index": 1}]}),
    );
    let result = harness
        .run(json!({"pid": 42, "window_id": 7, "steps": [
            {"tool": "click", "args": {"x": 1, "y": 1}},
            {"expect": {"name": "Save", "gone": true, "timeout_ms": 0}}
        ]}))
        .await;
    let result = result.structured_content.unwrap();
    assert_eq!(result["code"], "gone_unconfirmed", "{result}");
    assert_eq!(result["effect"], "partial", "{result}");
    assert_eq!(harness.hits("click"), 1);
}

#[tokio::test]
async fn every_step_but_the_last_is_paced_as_a_batched_step() {
    use crate::step_pacing::StepPacing::{Batched, Single};
    // Each batch that types uses its own pid: text input admission is a
    // process-wide per-pid lock, so parallel tests sharing one pid refuse
    // each other with `input_busy`.
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"tool": "click", "args": {"pid": 43, "window_id": 7}},
            {"tool": "type_text", "args": {"pid": 43, "text": "b"}},
            {"tool": "press_key", "args": {"pid": 43}},
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let pacings: Vec<_> = harness
        .pacings
        .lock()
        .unwrap()
        .iter()
        .map(|(tool, pacing)| (tool.clone(), *pacing))
        .collect();
    assert_eq!(
        pacings,
        vec![
            ("click".to_owned(), Batched),
            ("type_text".to_owned(), Batched),
            ("press_key".to_owned(), Single),
        ]
    );
}

#[tokio::test]
async fn a_one_step_batch_keeps_the_full_waits() {
    use crate::step_pacing::StepPacing::Single;
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"tool": "click", "args": {"pid": 42, "window_id": 7}},
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let pacings = harness.pacings.lock().unwrap().clone();
    assert_eq!(pacings, vec![("click".to_owned(), Single)]);
}

/// #5617: a step names a window id above 2^53 - 1 by the decimal string the
/// MCP boundary emitted for it; the step and the end observation of that
/// window both run against the exact `u64`.
#[tokio::test]
async fn a_decimal_string_window_id_in_a_step_addresses_the_exact_window() {
    const ID: u64 = 8_150_598_731_930_175_945;
    let harness = Harness::new();
    let result = harness
        .run(json!({
            "steps": [{"tool": "click", "args": {"pid": 46, "window_id": ID.to_string()}}],
            "observe": {},
        }))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.last("click")["window_id"].as_u64(), Some(ID));
    assert_eq!(
        harness.last("get_window_state")["window_id"].as_u64(),
        Some(ID)
    );
}

#[tokio::test]
async fn runs_steps_in_order_and_reports_each() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"tool": "set_value", "args": {"pid": 44, "window_id": 7, "text": "a"}},
            {"tool": "type_text", "args": {"pid": 44, "text": "b"}},
            {"tool": "press_key", "args": {"pid": 44}},
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let structured = result.structured_content.unwrap();
    assert_eq!(structured["ok"], true);
    assert_eq!(structured["executed"], 3);
    let tools: Vec<_> = structured["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["tool"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(tools, ["set_value", "type_text", "press_key"]);
    assert_eq!(structured.get("observation"), None);
    assert_eq!(harness.hits("get_window_state"), 0, "no observe, no read");
}

#[tokio::test]
async fn stops_at_the_first_failure_and_still_observes() {
    let harness = Harness::new();
    let result = harness
        .run(json!({
            "steps": [
                {"tool": "click", "args": {"pid": 42, "window_id": 7}},
                {"tool": "set_value", "args": {"pid": 42, "window_id": 7, "fail": true}},
                {"tool": "press_key", "args": {"pid": 42}},
            ],
            "observe": {}
        }))
        .await;
    assert_eq!(result.is_error, Some(true));
    let structured = result.structured_content.clone().unwrap();
    assert_eq!(structured["failed_step"], 1);
    assert_eq!(structured["executed"], 2);
    assert_eq!(structured["steps"][1]["ok"], false);
    assert!(structured["steps"][1]["message"]
        .as_str()
        .unwrap()
        .contains("probe asked to fail"));
    assert_eq!(
        harness.hits("press_key"),
        0,
        "steps after the failure must not run"
    );
    assert!(text(&result).contains("step 2 of 3 failed"));
    assert_eq!(harness.hits("get_window_state"), 1);
    assert_eq!(structured["observation"]["ok"], true);
}

#[tokio::test]
async fn validates_every_step_before_running_any() {
    let harness = Harness::new();
    let cases = [
        (
            json!({"tool": "run_steps", "args": {}}),
            "cannot run in a batch",
        ),
        (
            json!({"tool": "click", "args": {"pid": "forty-two"}}),
            "invalid arguments",
        ),
        (
            json!({"tool": "click", "args": {"bogus": 1}}),
            "invalid arguments",
        ),
        (
            json!({"tool": "click", "args": {"_session_id": "x"}}),
            "reserved",
        ),
        (
            json!({"tool": "click", "args": {"session": "other"}}),
            "differs from the batch",
        ),
        (json!({"tool": "click", "extra": 1}), "invalid arguments"),
        (json!({"tool": "click", "args": 5}), "must be an object"),
    ];
    for (bad, expected) in cases {
        let result = harness
            .run(json!({"steps": [
                {"tool": "click", "args": {"pid": 42}},
                {"tool": "press_key", "args": {"pid": 42}},
                bad.clone(),
            ]}))
            .await;
        assert_eq!(result.is_error, Some(true), "{bad}");
        let message = text(&result);
        assert!(message.contains("step 3"), "{bad}: {message}");
        assert!(message.contains(expected), "{bad}: {message}");
        assert_eq!(result.structured_content.unwrap()["code"], "invalid_batch");
    }
    assert_eq!(
        harness.hits("click"),
        0,
        "a rejected batch must execute nothing"
    );
    assert_eq!(harness.hits("press_key"), 0);
}

#[tokio::test]
async fn rejects_bad_batch_shapes() {
    let harness = Harness::new();
    for args in [
        json!({"steps": []}),
        json!({"steps": "click"}),
        json!({"steps": [{"tool": "click"}], "delay_ms": 5000}),
        json!({"steps": vec![json!({"tool": "click"}); super::MAX_STEPS + 1]}),
        json!({"steps": [{"tool": "click"}], "observe": {"pid": 1}}),
        json!({"steps": [{"tool": "click"}], "observe": {}}),
        json!({"steps": [{"tool": "click", "args": {"pid": 1, "window_id": 2}}], "observe": {"max_elements": 0}}),
    ] {
        let result = harness.run(args.clone()).await;
        assert_eq!(result.is_error, Some(true), "{args}");
    }
    assert_eq!(harness.hits("click"), 0);
}

#[tokio::test]
async fn observation_inherits_the_window_and_stays_bounded() {
    let harness = Harness::new();
    let result = harness
        .run(json!({
            "steps": [
                {"tool": "click", "args": {"pid": 45, "window_id": 7}},
                {"tool": "type_text", "args": {"pid": 45, "text": "x"}},
            ],
            "observe": {}
        }))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let observed = harness.last("get_window_state");
    assert_eq!(observed["pid"], 45);
    assert_eq!(observed["window_id"], 7);
    assert_eq!(observed["include_screenshot"], false);
    assert_eq!(
        observed["max_elements"], 250,
        "the plain-read budget, so `latest` finds it"
    );
    assert_eq!(
        observed["since"], "latest",
        "the observation is a diff by default"
    );

    harness
        .run(json!({
            "steps": [{"tool": "click", "args": {"pid": 42, "window_id": 7}}],
            "observe": {"pid": 1, "window_id": 2, "include_screenshot": true, "max_elements": 10}
        }))
        .await;
    let observed = harness.last("get_window_state");
    assert_eq!(observed["pid"], 1);
    assert_eq!(observed["include_screenshot"], true);
    assert_eq!(observed["max_elements"], 10);
    assert_eq!(
        harness.hits("get_window_state"),
        2,
        "exactly one read per batch"
    );
}

#[tokio::test(start_paused = true)]
async fn pauses_between_steps_but_not_after_the_last() {
    // Only the first step's deadline is the trigger below; the second has a
    // real budget, which this paused clock would reach at once while the step
    // waited for a desktop lane another test holds.
    let harness = Harness::isolated();
    let mut plan = super::Plan::parse(
        &harness.registry,
        &json!({"delay_ms": 120, "steps": [
            {"tool": "click", "args": {"pid": 42}},
            {"tool": "click", "args": {"pid": 42}},
        ]}),
    )
    .unwrap_or_else(|error| panic!("invalid plan: {}", error.message));
    plan.pause = super::StepPause::Recorded(harness.events.clone());
    let (_deadline_tx, deadline_rx) = tokio::sync::oneshot::channel();
    plan.step_deadline = Some(super::StepDeadline::Trigger(deadline_rx));
    let result = plan.run(harness.registry.clone(), None).await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(
        *harness.events.lock().unwrap(),
        vec![
            super::PaceEvent::Step {
                tool: "click".into()
            },
            super::PaceEvent::Pause {
                before_step: 1,
                delay: Duration::from_millis(120)
            },
            super::PaceEvent::Step {
                tool: "click".into()
            },
        ]
    );
}

#[tokio::test]
async fn zero_delay_does_not_pause_between_steps() {
    let harness = Harness::new();
    let mut plan = super::Plan::parse(
        &harness.registry,
        &json!({"delay_ms": 0, "steps": [
            {"tool": "click", "args": {"pid": 42}},
            {"tool": "click", "args": {"pid": 42}},
        ]}),
    )
    .unwrap_or_else(|error| panic!("invalid plan: {}", error.message));
    plan.pause = super::StepPause::Recorded(harness.events.clone());
    let result = plan.run(harness.registry.clone(), None).await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(
        *harness.events.lock().unwrap(),
        vec![
            super::PaceEvent::Step {
                tool: "click".into()
            },
            super::PaceEvent::Step {
                tool: "click".into()
            },
        ]
    );
}

#[tokio::test]
async fn every_step_runs_in_the_batch_session() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"session": "batch-s1", "steps": [
            {"tool": "click", "args": {"pid": 42}},
            {"tool": "press_key", "args": {"pid": 42, "session": "batch-s1"}},
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    for tool in ["click", "press_key"] {
        let session = harness.last(tool)["session"].as_str().unwrap().to_owned();
        assert!(session.ends_with("batch-s1"), "{tool}: {session}");
    }
}

#[cfg(feature = "yaml")]
#[tokio::test]
async fn later_denied_action_refuses_before_any_step_runs() {
    let harness = Harness::new();
    let manifest = "version: 1\nmode: bounded\nexpires_after: 1h\nidle_timeout: 30m\nresources:\n  desktop:\n    applications: [42]\nallow:\n  tools: [run_steps, click, press_key]\ndeny:\n  tools: [set_value]\n";
    let result = harness
        .registry
        .invoke_with_context(
            super::RUN_STEPS_TOOL,
            json!({"steps": [
                {"click": {"pid": 42}},
                {"press_key": {"pid": 42, "key": "Tab"}},
                {"set_value": {"pid": 42, "value": "secret"}}
            ]}),
            context(Some(manifest)),
        )
        .await;
    assert_eq!(
        result.disposition,
        Some(cua_driver_contract::ErrorDisposition::NOT_DELIVERED),
        "a batch refused before step 1 sent nothing"
    );
    let structured = result.structured_content.unwrap();
    assert_eq!(
        harness.hits("click"),
        0,
        "first action must not execute: {structured}"
    );
    assert_eq!(harness.hits("press_key"), 0);
    assert_eq!(harness.hits("set_value"), 0);
    assert_eq!(structured["status"], "refused");
    assert_eq!(structured["failed_step"], 2);
    assert_eq!(structured["executed"], 0);
    assert_eq!(structured["code"], "permission_denied");
    assert_eq!(structured["refusal"]["code"], "permission_denied");
    assert_eq!(structured["total"], 3);
    assert_eq!(structured["steps"], json!([]));
    assert_eq!(
        structured["preflight"],
        json!({"step": 2, "tool": "set_value"})
    );
}

fn batch_manifest(extra: &str) -> String {
    format!(
        "version: 1\nmode: bounded\nexpires_after: 1h\nidle_timeout: 30m\nresources:\n  desktop:\n    applications: [42]\nallow:\n  tools: [run_steps, click]\n{extra}"
    )
}

#[tokio::test]
async fn ask_and_undeclared_refuse() {
    for extra in ["ask:\n  tools: [set_value]\n", ""] {
        let harness = Harness::new();
        let result = harness.registry.invoke_with_context(super::RUN_STEPS_TOOL,
            json!({"steps": [{"click": {"pid": 42}}, {"set_value": {"pid": 42, "value": "x"}}]}),
            context(Some(&batch_manifest(extra)))).await.structured_content.unwrap();
        assert_eq!(
            result["preflight"],
            json!({"step": 1, "tool": "set_value"}),
            "{result}"
        );
        assert_eq!(harness.hits("click"), 0);
    }
}

#[tokio::test]
async fn selector_action_preflights_get_window_state() {
    let harness = Harness::new();
    let result = harness.registry.invoke_with_context(super::RUN_STEPS_TOOL,
        json!({"steps": [{"click": {"pid": 42}}, {"click": {"pid": 42, "window_id": 9, "role": "button", "name": "Save"}}]}),
        context(Some(&batch_manifest("")))).await.structured_content.unwrap();
    assert_eq!(
        result["preflight"],
        json!({"step": 1, "tool": "get_window_state"}),
        "{result}"
    );
    assert_eq!(harness.hits("click"), 0);
}

#[tokio::test]
async fn exact_token_and_click_do_not_require_conditional_tools() {
    let harness = Harness::new();
    let result = harness
        .registry
        .invoke_with_context(
            super::RUN_STEPS_TOOL,
            json!({"steps": [{"click": {"pid": 42, "element_token": "s00000001:1"}}]}),
            context(Some(&batch_manifest(""))),
        )
        .await
        .structured_content
        .unwrap();
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(harness.hits("click"), 1);
    assert_eq!(harness.hits("get_window_state"), 0);
    assert_eq!(harness.hits("invoke_menu"), 0);
}

#[tokio::test]
async fn observe_read_denied_does_not_preflight_refuse() {
    let harness = Harness::new();
    let result = harness
        .registry
        .invoke_with_context(
            super::RUN_STEPS_TOOL,
            json!({"steps": [{"click": {"pid": 42}}], "observe": {"pid": 42, "window_id": 9}}),
            context(Some(&batch_manifest(""))),
        )
        .await
        .structured_content
        .unwrap();
    assert!(result.get("preflight").is_none(), "{result}");
    assert_eq!(harness.hits("click"), 1);
}

#[tokio::test]
async fn gone_check_with_denied_list_windows_is_not_preflight_refused() {
    let harness = Harness::new();
    let result = harness.registry.invoke_with_context(super::RUN_STEPS_TOOL,
        json!({"steps": [{"click": {"pid": 42}}, {"expect": {"pid": 42, "window_id": 9, "name": "Save", "gone": true, "timeout_ms": 0}}]}),
        context(Some(&batch_manifest("")))).await.structured_content.unwrap();
    assert!(result.get("preflight").is_none(), "{result}");
    assert_eq!(harness.hits("click"), 1);
}

#[tokio::test]
async fn no_dispatch_context_skips_preflight() {
    let harness = Harness::new();
    let slot = Arc::new(Mutex::new(Arc::downgrade(&harness.registry)));
    let tool = super::RunStepsTool::new(slot);
    let result = tool
        .invoke(json!({"steps": [{"click": {"pid": 42}}]}))
        .await
        .structured_content
        .unwrap();
    assert!(result.get("preflight").is_none(), "{result}");
}

#[tokio::test]
async fn preflight_uses_the_parsed_action_after_rewrites() {
    for (step, expected) in [
        (
            json!({"press": {"pid": 42, "element_token": "s00000001:1"}}),
            "click",
        ),
        (json!({"hotkey": {"pid": 42, "keys": ["Tab"]}}), "press_key"),
        (
            json!({"press_key": {"pid": 42, "key": "asterisk"}}),
            "type_text",
        ),
    ] {
        let harness = Harness::new();
        let manifest = "version: 1\nmode: bounded\nexpires_after: 1h\nidle_timeout: 30m\nallow:\n  tools: [run_steps]\n";
        let result = harness
            .registry
            .invoke_with_context(
                super::RUN_STEPS_TOOL,
                json!({"steps": [step]}),
                context(Some(manifest)),
            )
            .await
            .structured_content
            .unwrap();
        assert_eq!(
            result["preflight"],
            json!({"step": 0, "tool": expected}),
            "{result}"
        );
        assert!(harness
            .calls
            .values()
            .all(|calls| calls.lock().unwrap().is_empty()));
    }
}

#[test]
fn suspended_scope_refuses() {
    let ctx = context(None);
    let scope = ctx.runtime_scope_key();
    assert!(crate::session::suspend_runtime_scope(&scope));
    let result = crate::authorization::preflight_tool("click", &ctx);
    assert!(crate::session::forget_suspended_runtime_scope(&scope));
    assert!(result.unwrap_err().to_string().contains("suspended"));
}

#[tokio::test]
async fn each_step_is_held_to_the_capability_manifest() {
    let harness = Harness::new();
    // Keep both action tools statically allowed so this test continues to
    // exercise the first action's argument-dependent application restriction.
    let manifest = "version: 2\nmode: bounded\nexpires_after: 1h\nidle_timeout: 30m\nallow:\n  tools: [run_steps, click, set_value]\n";
    let result = harness
        .registry
        .invoke_with_context(
            super::RUN_STEPS_TOOL,
            json!({"steps": [
                {"tool": "click", "args": {"pid": 42}},
                {"tool": "set_value", "args": {"pid": 42, "text": "secret"}},
                {"tool": "click", "args": {"pid": 42}},
            ]}),
            context(Some(manifest)),
        )
        .await;
    assert_eq!(result.is_error, Some(true));
    let message = text(&result);
    let structured = result.structured_content.unwrap();
    // The manifest scopes pid-targeted input to declared applications, and
    // none is declared: the very first step is refused by the same gate a
    // direct call meets, so nothing reaches any tool.
    assert_eq!(structured["failed_step"], 0, "{message}");
    assert!(message.contains("capability manifest"), "{message}");
    assert_eq!(harness.hits("click"), 0);
    assert_eq!(harness.hits("set_value"), 0, "later steps never run");
}

#[cfg(feature = "yaml")]
#[tokio::test]
async fn the_batch_itself_needs_the_manifest_to_allow_it() {
    let harness = Harness::new();
    let manifest = "version: 2\nmode: bounded\nexpires_after: 1h\nidle_timeout: 30m\nallow:\n  tools: [click]\n";
    let result = harness
        .registry
        .invoke_with_context(
            super::RUN_STEPS_TOOL,
            json!({"steps": [{"tool": "click", "args": {"pid": 42}}]}),
            context(Some(manifest)),
        )
        .await;
    assert_eq!(result.is_error, Some(true));
    assert_eq!(harness.hits("click"), 0);
}

#[tokio::test]
async fn the_batch_is_advertised_with_its_schema() {
    let harness = Harness::new();
    let def = harness
        .registry
        .get_def(super::RUN_STEPS_TOOL)
        .expect("registered");
    assert_eq!(def.input_schema["required"], json!(["steps"]));
    let listed: Vec<_> = def.input_schema["properties"]["steps"]["items"]["properties"]["tool"]
        ["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert_eq!(listed, super::BATCHABLE_TOOLS);
}

#[tokio::test]
async fn the_old_name_run_actions_still_runs_but_is_not_listed() {
    let harness = Harness::new();
    assert!(harness.registry.get_def("run_actions").is_none());
    assert!(!harness
        .registry
        .tool_names()
        .any(|name| name == "run_actions"));

    let result = harness
        .registry
        .invoke_with_context(
            "run_actions",
            json!({"steps": [{"tool": "click", "args": {"pid": 42, "window_id": 7}}]}),
            context(None),
        )
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.hits("click"), 1);
    let crate::protocol::Content::Text { text: note, .. } = result.content.last().unwrap() else {
        panic!("last content block is not text");
    };
    assert!(
        note.contains("`run_actions` is deprecated") && note.contains("`run_steps`"),
        "{note}"
    );
    assert_eq!(note.lines().count(), 1);

    // The new name carries no note.
    let current = harness
        .run(json!({"steps": [{"tool": "click", "args": {"pid": 42, "window_id": 7}}]}))
        .await;
    assert!(!text(&current).contains("deprecated"), "{}", text(&current));
}

#[cfg(feature = "yaml")]
#[tokio::test]
async fn a_manifest_that_allows_run_actions_allows_run_steps() {
    let harness = Harness::new();
    let manifest = "version: 2\nmode: bounded\nexpires_after: 1h\nidle_timeout: 30m\nallow:\n  tools: [run_actions, click]\n";
    let result = harness
        .registry
        .invoke_with_context(
            super::RUN_STEPS_TOOL,
            json!({"steps": [{"tool": "click", "args": {"pid": 42, "window_id": 7}}]}),
            context(Some(manifest)),
        )
        .await;
    // The batch itself is allowed: the refusal comes from its first step,
    // whose pid the manifest does not declare.
    let message = text(&result);
    assert_eq!(
        result.structured_content.unwrap()["failed_step"],
        0,
        "{message}"
    );
}

#[tokio::test]
async fn observe_true_reads_a_diff_and_since_null_reads_in_full() {
    let harness = Harness::new();
    let step = json!([{"tool": "click", "args": {"pid": 42, "window_id": 7}}]);

    let result = harness.run(json!({"steps": step, "observe": true})).await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let observed = harness.last("get_window_state");
    assert_eq!(observed["window_id"], 7);
    assert_eq!(observed["since"], "latest");

    harness
        .run(json!({"steps": step, "observe": {"since": null}}))
        .await;
    assert!(harness.last("get_window_state").get("since").is_none());

    harness
        .run(json!({"steps": step, "observe": {"full_output": true}}))
        .await;
    assert!(harness.last("get_window_state").get("since").is_none());

    harness
        .run(json!({"steps": step, "observe": {"since": "s0000002a"}}))
        .await;
    assert_eq!(harness.last("get_window_state")["since"], "s0000002a");

    harness.run(json!({"steps": step, "observe": false})).await;
    assert_eq!(
        harness.hits("get_window_state"),
        4,
        "observe:false reads nothing"
    );
}

#[tokio::test]
async fn common_tool_name_slips_map_to_the_batchable_tool() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"tool": "press", "args": {"pid": 1}},
            {"tool": "type", "args": {"pid": 1, "text": "x"}},
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.hits("press_key"), 1);
    assert_eq!(harness.hits("type_text"), 1);

    let refused = harness
        .run(json!({"steps": [{"tool": "get_window_state", "args": {"pid": 1}}]}))
        .await;
    assert_eq!(refused.is_error, Some(true));
}

#[tokio::test]
async fn scroll_steps_accept_dx_dy_like_a_direct_call() {
    let harness = Harness::new();
    // The live-check shape: {"dy": 500} in a batch step.
    let result = harness
        .run(json!({"steps": [
            {"tool": "scroll", "args": {"pid": 1, "window_id": 2, "x": 600, "y": 500, "dy": 500}},
            {"tool": "scroll", "args": {"pid": 1, "window_id": 2, "x": 600, "y": 500, "dx": "-4"}},
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let calls = harness.calls["scroll"].lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        (calls[0]["direction"].clone(), calls[0]["amount"].clone()),
        (json!("down"), json!(5))
    );
    assert_eq!(
        (calls[1]["direction"].clone(), calls[1]["amount"].clone()),
        (json!("left"), json!(4))
    );
    assert!(calls
        .iter()
        .all(|c| c.get("dy").is_none() && c.get("dx").is_none()));

    let refused = harness
        .run(json!({"steps": [{"tool": "scroll", "args": {"pid": 1, "dx": 1, "dy": 1}}]}))
        .await;
    assert_eq!(refused.is_error, Some(true));
    assert!(
        text(&refused).contains("one axis per call"),
        "{}",
        text(&refused)
    );
    assert_eq!(harness.hits("scroll"), 2, "a refused batch runs nothing");
}

#[tokio::test]
async fn a_trailing_read_becomes_the_observation_and_a_middle_one_points_to_observe() {
    let harness = Harness::new();
    // The v035 / live-check shape: act, act, then get_window_state as a step.
    let result = harness
        .run(json!({"steps": [
            {"tool": "click", "args": {"pid": 7, "window_id": 3}},
            {"tool": "click", "args": {"pid": 7, "window_id": 3, "text": "x"}},
            {"tool": "get_window_state", "args": {"pid": 7, "window_id": 3, "max_elements": 70}},
        ]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    let structured = result.structured_content.unwrap();
    assert_eq!(structured["total"], 2, "the read is not counted as a step");
    assert_eq!(structured["observation"]["ok"], true);
    let observed = harness.last("get_window_state");
    assert_eq!(observed["max_elements"], 70);
    assert_eq!(observed["since"], "latest");
    assert_eq!(harness.hits("click"), 2);

    // v036: a read between actions (act, read, act, read) is skipped with a
    // note instead of rejecting the whole batch; the last read is `observe`.
    let skipped = harness
        .run(json!({"steps": [
            {"tool": "click", "args": {"pid": 7, "window_id": 3}},
            {"tool": "get_window_state", "args": {"pid": 7, "window_id": 3, "query": "AXTextField"}},
            {"tool": "click", "args": {"pid": 7, "window_id": 3}},
            {"tool": "get_window_state", "args": {"pid": 7, "window_id": 3, "max_elements": 90}},
        ]}))
        .await;
    assert_ne!(skipped.is_error, Some(true), "{}", text(&skipped));
    let message = text(&skipped);
    assert!(message.contains("2. get_window_state skipped"), "{message}");
    assert_eq!(harness.hits("click"), 4);
    assert_eq!(harness.hits("get_window_state"), 2, "only the end read ran");
    assert_eq!(harness.last("get_window_state")["max_elements"], 90);

    // With no read at the end, the last skipped read is the end read.
    let looked = harness
        .run(json!({"steps": [
            {"tool": "click", "args": {"pid": 7, "window_id": 3}},
            {"tool": "get_window_state", "args": {"pid": 7, "window_id": 3, "query": "Wiki"}},
            {"tool": "click", "args": {"pid": 7, "window_id": 3}},
        ]}))
        .await;
    assert_ne!(looked.is_error, Some(true), "{}", text(&looked));
    assert_eq!(harness.hits("get_window_state"), 3);
    assert_eq!(harness.last("get_window_state")["query"], "Wiki");

    // v036: a trailing read plus an explicit observe merge; observe wins.
    let both = harness
        .run(json!({"steps": [
            {"tool": "click", "args": {"pid": 7, "window_id": 3}},
            {"tool": "get_window_state", "args": {"pid": 7, "window_id": 3, "max_elements": 40}},
        ], "observe": {"include_screenshot": true, "max_elements": 60}}))
        .await;
    assert_ne!(both.is_error, Some(true), "{}", text(&both));
    assert_eq!(harness.hits("get_window_state"), 4);
    let observed = harness.last("get_window_state");
    assert_eq!(observed["max_elements"], 60);
    assert_eq!(observed["include_screenshot"], true);

    // A batch of reads only still points at the direct call.
    let refused = harness
        .run(json!({"steps": [{"tool": "get_window_state", "args": {"pid": 7, "window_id": 3}}]}))
        .await;
    assert_eq!(refused.is_error, Some(true));
    assert!(
        text(&refused).contains("reads state and a batch only acts"),
        "{}",
        text(&refused)
    );
}

#[tokio::test]
async fn click_step_refuses_null_target_and_button_five() {
    let harness = Harness::new();
    let target = harness
        .run(json!({"steps": [{"click": {"x": 1, "y": 2, "target": null}}]}))
        .await;
    assert_eq!(target.is_error, Some(true));
    assert!(text(&target).contains("/target"), "{}", text(&target));
    let refused = harness
        .run(json!({"steps": [{"click": {"x": 1, "y": 2, "button": 5}}]}))
        .await;
    assert_eq!(refused.is_error, Some(true));
    assert!(text(&refused).contains("/button"), "{}", text(&refused));
}

#[cfg(test)]
#[path = "reliability_tests.rs"]
mod reliability_tests;

// The Linux runtime historically accepts JSON numbers for set_value. The
// provider-facing string schema must not narrow direct or batched calls.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn numeric_set_value_matches_direct_and_batched_string_arguments() {
    for value in [
        json!(0),
        json!(-12),
        json!(4.5),
        json!(18446744073709551615u64),
    ] {
        let expected = Value::String(value.to_string());
        let harness = Harness::new();
        harness
            .registry
            .invoke_with_context(
                "set_value",
                json!({"pid": 42, "value": value}),
                context(None),
            )
            .await;
        assert_eq!(harness.last("set_value")["value"], expected);
        let result = harness
            .run(json!({"steps": [{
                "tool": "set_value", "args": {"pid": 42, "value": value}
            }]}))
            .await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
        assert_eq!(harness.hits("set_value"), 2);
        assert_eq!(harness.last("set_value")["value"], expected);
    }
    // A numeric field with the same name on another tool is not rewritten.
    let unrelated = Harness::new();
    unrelated
        .registry
        .invoke_with_context("type_text", json!({"value": 4.5}), context(None))
        .await;
    assert_eq!(unrelated.last("type_text")["value"], json!(4.5));
    // Text must remain byte-for-byte unchanged, even when it looks numeric.
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [{
            "tool": "set_value", "args": {"pid": 42, "value": " 004.50 "}
        }]}))
        .await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert_eq!(harness.last("set_value")["value"], " 004.50 ");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn non_scalar_set_value_is_rejected_before_any_batch_action() {
    for value in [Value::Null, json!(true), json!([]), json!({})] {
        let harness = Harness::new();
        let result = harness
            .run(json!({"steps": [
                {"tool": "set_value", "args": {"pid": 42, "value": "valid"}},
                {"tool": "set_value", "args": {"pid": 42, "value": value}}
            ]}))
            .await;
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(structured["code"], "invalid_batch");
        assert_eq!(structured["executed"], 0);
        assert_eq!(structured["failed_step"], 1);
        assert!(structured["detail"]
            .as_str()
            .unwrap()
            .starts_with("set_value: invalid arguments at /value:"));
        assert_eq!(harness.hits("set_value"), 0);
    }
}

#[tokio::test]
async fn a_failed_batch_names_the_failed_steps_code_and_message_at_the_top() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"pid": 1, "window_id": 2, "steps": [
            {"tool": "click", "args": {"x": 1, "y": 1}},
            {"tool": "click", "args": {"x": 2, "y": 2, "fail_message": "click failed: event tap gone"}}
        ]}))
        .await;
    assert_eq!(result.is_error, Some(true));
    let structured = result.structured_content.unwrap();
    assert_eq!(structured["failed_step"], 1);
    assert_eq!(structured["code"], "step_failed");
    assert!(
        structured["message"]
            .as_str()
            .unwrap()
            .contains("event tap gone"),
        "{structured}"
    );
}

#[tokio::test]
async fn a_refused_step_after_a_sent_action_makes_the_batch_partial() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"pid": 1, "window_id": 2, "steps": [
            {"tool": "click", "args": {"x": 1, "y": 1}},
            {"tool": "click", "args": {"x": 2, "y": 2, "refuse": true}}
        ]}))
        .await;
    let structured = result.structured_content.unwrap();
    assert_eq!(structured["steps"][1]["effect"], "refused");
    assert_eq!(structured["code"], "background_unavailable");
    assert_eq!(
        structured["effect"], "partial",
        "step 1 was sent: {structured}"
    );

    let harness = Harness::new();
    let result = harness
        .run(json!({"pid": 1, "window_id": 2, "steps": [
            {"tool": "click", "args": {"x": 2, "y": 2, "refuse": true}}
        ]}))
        .await;
    let structured = result.structured_content.unwrap();
    assert_eq!(
        structured["effect"], "refused",
        "nothing was sent: {structured}"
    );
}

#[tokio::test]
async fn a_token_only_batch_observes_the_tokens_window() {
    let harness = Harness::new();
    for observe in [json!({}), json!(true)] {
        let result = harness
            .run(json!({"steps": [
                {"tool": "click", "args": {"element_token": "s00000001:38"}},
                {"tool": "press_key", "args": {"key": "return"}},
            ], "observe": observe}))
            .await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
        let read = harness.last("get_window_state");
        assert_eq!(read["pid"], 42);
        assert_eq!(read["window_id"], 9);
    }
    // The next step inherits the token's window as well.
    assert_eq!(harness.last("press_key")["pid"], 42);
}

#[tokio::test]
async fn run_steps_token_window_is_owned_by_the_calling_session() {
    struct Payload;
    impl crate::snapshot_store::SnapshotPayload for Payload {
        type Element = ();
        fn len(&self) -> usize {
            1
        }
        fn retain(&self, index: usize) -> Option<()> {
            (index == 0).then_some(())
        }
    }
    let auth = context(None);
    let owner = format!("__cua_runtime_{}:session-a", auth.runtime_scope_key());
    let store = Arc::new(crate::snapshot_store::SnapshotStore::new());
    let (id, _) = store
        .publish_for_session(42, 9, Payload, Some(&owner), None)
        .unwrap();
    let token = format!("{}:0", crate::element_token::format_snapshot_id(id));
    let harness = Harness::build_with_resolver(
        false,
        Some(Arc::new(move |args| store.window_for_token(args))),
    );
    for (session, succeeds) in [("session-a", true), ("session-b", false)] {
        let result = harness.registry.invoke_with_context(super::RUN_STEPS_TOOL,
            json!({"session":session, "steps":[{"tool":"click", "args":{"element_token":token}}], "observe":{}}), auth.clone()).await;
        assert_eq!(
            result.is_error != Some(true),
            succeeds,
            "session {session}: {}",
            text(&result)
        );
    }
    assert_eq!(harness.hits("click"), 1);
}

#[tokio::test]
async fn a_stale_token_still_gives_observe_no_window() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"tool": "click", "args": {"element_token": "s000000ff:3"}},
        ], "observe": {}}))
        .await;
    assert_eq!(result.is_error, Some(true));
    assert!(
        text(&result).contains("`pid` and `window_id` are required"),
        "{}",
        text(&result)
    );
    assert_eq!(
        harness.hits("click"),
        0,
        "a rejected batch executes nothing"
    );
}

#[tokio::test]
async fn a_flat_step_means_the_same_as_the_nested_form() {
    let nested = Harness::new();
    let flat = Harness::new();
    let nested_result = nested
        .run(json!({"steps": [
            {"tool": "hotkey", "args": {"pid": 42, "keys": ["cmd", "s"]}},
            {"tool": "press_key", "args": {"pid": 42, "key": "return"}, "timeout_ms": 500},
        ]}))
        .await;
    let flat_result = flat
        .run(json!({"steps": [
            {"tool": "hotkey", "pid": 42, "keys": ["cmd", "s"]},
            {"tool": "press_key", "pid": 42, "key": "return", "timeout_ms": 500},
        ]}))
        .await;
    assert_ne!(
        nested_result.is_error,
        Some(true),
        "{}",
        text(&nested_result)
    );
    assert_ne!(flat_result.is_error, Some(true), "{}", text(&flat_result));
    let args_of = |harness: &Harness, tool: &str| {
        let mut args = harness.last(tool);
        let object = args.as_object_mut().unwrap();
        object.retain(|key, _| !key.starts_with('_'));
        args
    };
    assert_eq!(args_of(&flat, "hotkey"), args_of(&nested, "hotkey"));
    assert_eq!(args_of(&flat, "press_key"), args_of(&nested, "press_key"));
}

#[tokio::test]
async fn args_mixed_with_a_stray_field_is_still_refused() {
    let harness = Harness::new();
    let result = harness
        .run(json!({"steps": [
            {"tool": "press_key", "args": {"pid": 42}, "key": "return"},
        ]}))
        .await;
    assert_eq!(result.is_error, Some(true));
    assert!(
        text(&result).contains("unknown field `key`"),
        "{}",
        text(&result)
    );
    assert_eq!(harness.hits("press_key"), 0);
}

#[tokio::test]
async fn f4a_token_window_wins_over_batch_and_prior_window() {
    for preceding in [false, true] {
        let harness = Harness::new();
        let mut steps = vec![];
        if preceding {
            steps.push(json!({"tool":"click","args":{"pid":42,"window_id":8,"x":1,"y":1}}));
        }
        steps.push(json!({"tool":"click","args":{"element_token":"s00000001:38"}}));
        steps.push(json!({"tool":"press_key","args":{"key":"return"}}));
        let result = harness
            .run(json!({"pid":42,"window_id":8,"steps":steps,"observe":{}}))
            .await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
        assert_eq!(harness.last("click")["window_id"], 9);
        assert_eq!(harness.last("press_key")["window_id"], 9);
        assert_eq!(harness.last("get_window_state")["window_id"], 9);
    }
}

#[tokio::test]
async fn f4a_rooted_token_resolves_window_only_for_its_publisher() {
    use crate::snapshot_store::{
        InstanceCapture, InstanceEvidence, ScopedWalk, SnapshotPayload, SnapshotStore,
    };
    struct Payload;
    impl SnapshotPayload for Payload {
        type Element = ();
        fn len(&self) -> usize {
            1
        }
        fn retain(&self, i: usize) -> Option<()> {
            (i == 0).then_some(())
        }
        fn structural_path(&self, i: usize) -> Option<Vec<usize>> {
            (i == 0).then_some(vec![0])
        }
    }
    let auth = context(None);
    let owner = format!("__cua_runtime_{}:session-a", auth.runtime_scope_key());
    let fp = crate::browser::types::ProcessFingerprint {
        pid: 42,
        start_time: Some(1),
        executable: Some("/app".into()),
    };
    let store = Arc::new(SnapshotStore::new());
    let parent = store
        .publish_for_session_with_instance(
            42,
            9,
            Payload,
            Some(&owner),
            None,
            InstanceCapture::Captured(fp.clone()),
        )
        .unwrap()
        .0;
    let root = store
        .begin_scoped_capture(
            42,
            9,
            &crate::element_token::token_for(parent, 0),
            Some(&owner),
            InstanceEvidence::Live(fp.clone()),
        )
        .unwrap()
        .validate_root(|_, _, _, _| Ok(()))
        .unwrap();
    let scoped = store
        .commit_scoped_capture(root, ScopedWalk::Complete(Payload))
        .unwrap();
    let token = crate::element_token::token_for(scoped, 0);
    let foreign_args = json!({"element_token":token, "_session_id":"other", "window_id":99});
    let unknown_args =
        json!({"element_token":"sdeadbeef:0", "_session_id":"other", "window_id":99});
    let foreign = store.resolve(42, &foreign_args).unwrap_err();
    let unknown = store.resolve(42, &unknown_args).unwrap_err();
    assert_eq!(foreign.structured_content, unknown.structured_content);
    assert_eq!(
        format!("{:?}", foreign.content),
        format!("{:?}", unknown.content)
    );
    let foreign_root = store
        .begin_scoped_capture(
            42,
            99,
            &token,
            Some("other"),
            InstanceEvidence::Live(fp.clone()),
        )
        .unwrap_err();
    let unknown_root = store
        .begin_scoped_capture(
            42,
            99,
            "sdeadbeef:0",
            Some("other"),
            InstanceEvidence::Live(fp),
        )
        .unwrap_err();
    assert_eq!(
        foreign_root.structured_content,
        unknown_root.structured_content
    );
    let harness = Harness::build_with_resolver(
        false,
        Some(Arc::new(move |args| store.window_for_token(args))),
    );
    for (session, succeeds) in [("session-a", true), ("session-b", false)] {
        let result = harness.registry.invoke_with_context(super::RUN_STEPS_TOOL, json!({"session":session,"steps":[{"tool":"click","args":{"element_token":token}}],"observe":{}}), auth.clone()).await;
        assert_eq!(result.is_error != Some(true), succeeds, "{}", text(&result));
    }
    assert_eq!(harness.hits("click"), 1);
}
