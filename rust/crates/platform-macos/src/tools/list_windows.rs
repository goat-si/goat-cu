// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::Value;

pub struct ListWindowsTool;

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "list_windows".into(),
        description: "List top-level windows known to WindowServer, including off-screen ones (minimized, other Space, hidden): without `pid`, normal windows (layer 0) and modal panels (visible, panel-sized layer-8 windows: alerts, open and save panels, app-modal dialogs); with `pid`, every layer. Use it to find a `pid` and `window_id` for get_window_state; filter with `app` or `pid`, because an unfiltered call lists every window on the host. AppKit-internal helper windows and the driver's own overlay are omitted. The window-sharing indicator macOS attaches to an app while something captures it is listed with kind \"window_sharing_indicator\"; it is not one of the app's windows, so skip it when picking one.\n\
            \n\
            Per record: window_id, pid, app_name, title, bounds, layer, z_index, is_on_screen, space_ids, current_space_id, on_current_space, and kind on a window-sharing indicator. For the frontmost window take the maximum integer z_index; null means stacking is unavailable, so do not infer it from array order.\n\
            \n\
            To check whether a window closed, call with its `pid`: when enumeration_complete is true, authoritative_window_ids lists every window id WindowServer reported for that pid at that moment, hidden and helper windows included. A window_id missing from it was no longer a window of that pid then: the window closed or the process exited, so check the process too. When enumeration_complete is false, a missing window proves nothing.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "pid": {
                    "type": "integer",
                    "description": "Only this pid's windows, on every layer."
                },
                "app": {
                    "type": "string",
                    "description": cua_driver_core::tool_args::LIST_WINDOWS_APP_FILTER_DESCRIPTION
                },
                "on_screen_only": {
                    "type": "boolean",
                    "description": "Drop windows not on the current Space."
                }
            },
            "additionalProperties": false
        }),
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    })
}

#[async_trait]
impl Tool for ListWindowsTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let pid_filter = match parse_pid_filter(&args) {
            Ok(pid) => pid,
            Err(message) => return ToolResult::error(message),
        };
        let on_screen_only = args.bool_or("on_screen_only", false);
        let app_filter = args.opt_str("app");

        // The listing reads WindowServer, AX and process state: off the
        // async runtime (#299 review).
        let listing = tokio::task::spawn_blocking(move || {
            // P-D04: when binding/listing a specific Electron app by pid,
            // enable `AXManualAccessibility = true` up front so the first
            // `get_window_state` walk sees its populated web tree.
            if let Some(pid) = pid_filter {
                crate::ax::enablement::warm_electron_accessibility(pid);
            }
            // #299: a pid is labelled only when it names the same process
            // start before and after the listing.
            let before = crate::process_identity::labels_before(&match pid_filter {
                Some(pid) => vec![pid],
                None => crate::apps::all_pids(),
            });
            let enumeration = match pid_filter {
                Some(pid) => crate::windows::pid_windows_with_space_snapshot(pid, on_screen_only),
                None => crate::windows::listed_windows_with_space_snapshot(on_screen_only),
            };
            // The pid's full window-id set, read independently of on_screen_only
            // and of every filter the listing applies.
            let identity = pid_filter.map(crate::windows::pid_window_id_snapshot);
            let indicators = crate::windows::window_sharing_indicator_ids();
            let (windows, mut structured) = compose_listing_with_indicators(
                enumeration,
                identity,
                &indicators,
                app_filter.as_deref(),
                std::process::id() as i32,
                crate::apps::bundle_id_for_pid,
                crate::apps::bundle_names_for_pid,
                crate::ax::bindings::ax_window_ids_of_pid,
            );
            label_window_records(&mut structured, |pid| {
                crate::process_identity::bracketed_label(
                    &before,
                    pid,
                    crate::process_identity::instance_label,
                )
            });
            (windows, indicators, structured)
        })
        .await;
        let (windows, indicators, structured) = match listing {
            Ok(listing) => listing,
            Err(error) => return ToolResult::error(format!("window listing task failed: {error}")),
        };
        ToolResult::text(format_window_list(&windows, &indicators)).with_structured(structured)
    }
}

/// #299: each record names its pid's process instance, read once per pid
/// after the listing (`label_of` checks it against the read before);
/// omitted when it could not be read or changed.
fn label_window_records(structured: &mut Value, mut label_of: impl FnMut(i32) -> Option<String>) {
    let mut labels: std::collections::HashMap<i32, Option<String>> =
        std::collections::HashMap::new();
    let Some(windows) = structured["windows"].as_array_mut() else {
        return;
    };
    for window in windows {
        let Some(pid) = window["pid"]
            .as_i64()
            .and_then(|pid| i32::try_from(pid).ok())
        else {
            continue;
        };
        if let Some(label) = labels.entry(pid).or_insert_with(|| label_of(pid)) {
            window["process_instance"] = serde_json::json!(label);
        }
    }
}

/// Filter the listing and attach the closure fields. The identity snapshot
/// is never filtered: a window this listing leaves out (the driver's overlay,
/// an app-filtered or AX-less helper window) is still a live window, so its
/// id stays in authoritative_window_ids.
#[cfg(test)]
fn compose_listing(
    enumeration: crate::windows::WindowEnumeration,
    identity: Option<crate::windows::WindowIdSnapshot>,
    app_filter: Option<&str>,
    own_pid: i32,
    bundle_id_of: impl FnMut(i32) -> Option<String>,
    bundle_names_of: impl FnMut(i32) -> Vec<String>,
    ax_window_ids_of: impl FnMut(i32) -> Option<std::collections::HashSet<u32>>,
) -> (Vec<crate::windows::WindowInfo>, Value) {
    compose_listing_with_indicators(
        enumeration,
        identity,
        &std::collections::HashSet::new(),
        app_filter,
        own_pid,
        bundle_id_of,
        bundle_names_of,
        ax_window_ids_of,
    )
}

#[allow(clippy::too_many_arguments)]
fn compose_listing_with_indicators(
    enumeration: crate::windows::WindowEnumeration,
    identity: Option<crate::windows::WindowIdSnapshot>,
    indicators: &std::collections::HashSet<u32>,
    app_filter: Option<&str>,
    own_pid: i32,
    mut bundle_id_of: impl FnMut(i32) -> Option<String>,
    mut bundle_names_of: impl FnMut(i32) -> Vec<String>,
    ax_window_ids_of: impl FnMut(i32) -> Option<std::collections::HashSet<u32>>,
) -> (Vec<crate::windows::WindowInfo>, Value) {
    let current_space_id = enumeration.current_space_id;
    let (enumeration_complete, authoritative_window_ids) =
        closure_fields(enumeration.complete, identity);
    let mut windows = enumeration.windows;

    // The driver's own windows (the agent cursor overlay) are not targets.
    windows.retain(|w| w.pid != own_pid);
    if let Some(filter) = app_filter {
        let mut bundle_ids = std::collections::HashMap::new();
        windows.retain(|w| {
            let bundle_id = bundle_ids
                .entry(w.pid)
                .or_insert_with(|| bundle_id_of(w.pid));
            let extra = bundle_names_of(w.pid);
            let names: Vec<&str> = std::iter::once(w.app_name.as_str())
                .chain(extra.iter().map(String::as_str))
                .collect();
            cua_driver_core::tool_args::app_filter_matches(filter, &names, bundle_id.as_deref())
        });
    }
    crate::windows::retain_ax_reachable_using(&mut windows, current_space_id, ax_window_ids_of);
    crate::windows::normalize_z_indices(&mut windows);

    let structured = list_windows_structured_with_indicators(
        &windows,
        indicators,
        current_space_id,
        enumeration_complete,
        authoritative_window_ids,
    );
    (windows, structured)
}

/// The optional pid filter: absent or null lists every app; anything else must
/// be a positive pid that fits macOS's pid_t, never a wrapped or unscoped query.
fn parse_pid_filter(args: &Value) -> Result<Option<i32>, String> {
    match args.get("pid") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|pid| *pid > 0)
            .map(Some)
            .ok_or_else(|| {
                "pid must be a positive process ID no greater than 2147483647".to_owned()
            }),
    }
}

/// enumeration_complete and, with a pid, the authoritative id set. Both
/// snapshots must be complete; an incomplete one publishes no id set, so a
/// caller never reads an unreadable window as a closed one.
fn closure_fields(
    listing_complete: bool,
    identity: Option<crate::windows::WindowIdSnapshot>,
) -> (bool, Option<Vec<u32>>) {
    match identity {
        None => (listing_complete, None),
        Some(identity) if listing_complete && identity.complete => {
            (true, Some(identity.window_ids))
        }
        Some(_) => (false, None),
    }
}

#[cfg(test)]
fn list_windows_structured(
    windows: &[crate::windows::WindowInfo],
    current_space_id: Option<u64>,
    enumeration_complete: bool,
    authoritative_window_ids: Option<Vec<u32>>,
) -> Value {
    list_windows_structured_with_indicators(
        windows,
        &std::collections::HashSet::new(),
        current_space_id,
        enumeration_complete,
        authoritative_window_ids,
    )
}

fn list_windows_structured_with_indicators(
    windows: &[crate::windows::WindowInfo],
    indicators: &std::collections::HashSet<u32>,
    current_space_id: Option<u64>,
    enumeration_complete: bool,
    authoritative_window_ids: Option<Vec<u32>>,
) -> Value {
    let mut structured = serde_json::json!({
        "windows": windows
            .iter()
            .map(|w| classified_window_record_json(w, indicators))
            .collect::<Vec<_>>(),
        "current_space_id": current_space_id,
        "enumeration_complete": enumeration_complete,
    });
    if let Some(ids) = authoritative_window_ids {
        structured["authoritative_window_ids"] = serde_json::json!(ids);
    }
    structured
}

fn format_window_list(
    windows: &[crate::windows::WindowInfo],
    indicators: &std::collections::HashSet<u32>,
) -> String {
    let mut lines = vec![format!("Found {} window(s).", windows.len())];
    for w in windows {
        let title = if w.title.is_empty() {
            "(no title)".to_owned()
        } else {
            format!("\"{}\"", w.title)
        };
        let tag = if w.is_on_screen { "" } else { " [off-screen]" };
        let kind = if indicators.contains(&w.window_id) {
            " [window-sharing indicator]"
        } else {
            ""
        };
        lines.push(format!(
            "- {} (pid {}) {} [window_id: {}]{tag}{kind}",
            w.app_name, w.pid, title, w.window_id
        ));
    }
    lines.join("\n")
}

pub(super) fn window_record_json(w: &crate::windows::WindowInfo) -> Value {
    serde_json::json!({
        "window_id": w.window_id,
        "pid": w.pid,
        "app_name": w.app_name,
        "title": w.title,
        "bounds": {
            "x": w.bounds.x,
            "y": w.bounds.y,
            "width": w.bounds.width,
            "height": w.bounds.height
        },
        "layer": w.layer,
        "z_index": w.z_index,
        "is_on_screen": w.is_on_screen,
        "current_space_id": w.current_space_id,
        "on_current_space": w.on_current_space,
        "space_ids": w.space_ids,
    })
}

/// [`window_record_json`] plus `kind` when `w` is a window-sharing indicator.
fn classified_window_record_json(
    w: &crate::windows::WindowInfo,
    indicators: &std::collections::HashSet<u32>,
) -> Value {
    let mut record = window_record_json(w);
    if indicators.contains(&w.window_id) {
        record["kind"] = cua_driver_contract::WINDOW_KIND_SHARING_INDICATOR.into();
    }
    record
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtered_windows_receive_contiguous_zero_based_z_indices() {
        let mut windows = vec![
            window(1, 100, "A", "front", true),
            window(2, 200, "B", "middle", true),
            window(3, 100, "A", "back", true),
        ];
        windows.retain(|window| window.pid == 100);

        crate::windows::normalize_z_indices(&mut windows);

        let z: Vec<_> = windows.iter().map(|window| window.z_index).collect();
        assert_eq!(z, [Some(1), Some(0)]);
    }

    #[test]
    fn window_record_includes_observed_z_index() {
        let window = crate::windows::WindowInfo {
            window_id: 42,
            pid: 123,
            app_name: "Example".into(),
            title: "Document".into(),
            bounds: crate::windows::WindowBounds {
                x: 1.0,
                y: 2.0,
                width: 300.0,
                height: 200.0,
            },
            layer: 0,
            z_index: Some(7),
            is_on_screen: true,
            current_space_id: Some(1),
            on_current_space: Some(true),
            space_ids: Some(vec![1]),
        };

        assert_eq!(window_record_json(&window)["z_index"], serde_json::json!(7));
        assert_eq!(
            window_record_json(&window)["current_space_id"],
            serde_json::json!(1)
        );
        assert_eq!(
            window_record_json(&window)["on_current_space"],
            serde_json::json!(true)
        );
    }

    /// #299: every record names its pid's process instance, read once per pid.
    #[test]
    fn window_records_name_their_process_instance() {
        let mut structured = serde_json::json!({
            "windows": [
                {"window_id": 1, "pid": 17},
                {"window_id": 2, "pid": 17},
                {"window_id": 3, "pid": 18},
            ],
        });
        let mut reads = Vec::new();
        label_window_records(&mut structured, |pid| {
            reads.push(pid);
            (pid == 17).then(|| "start-17".to_owned())
        });
        assert_eq!(reads, [17, 18], "one read per pid");
        let windows = structured["windows"].as_array().unwrap();
        assert_eq!(windows[0]["process_instance"], "start-17");
        assert_eq!(windows[1]["process_instance"], "start-17");
        assert!(
            windows[2].get("process_instance").is_none(),
            "an unreadable instance is omitted"
        );
    }

    fn window(
        window_id: u32,
        pid: i32,
        app: &str,
        title: &str,
        on_screen: bool,
    ) -> crate::windows::WindowInfo {
        crate::windows::WindowInfo {
            window_id,
            pid,
            app_name: app.into(),
            title: title.into(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            },
            layer: 0,
            z_index: Some(1),
            is_on_screen: on_screen,
            current_space_id: Some(1),
            on_current_space: Some(true),
            space_ids: Some(vec![1]),
        }
    }

    #[test]
    fn off_screen_window_record_has_null_z_index() {
        let window = crate::windows::WindowInfo {
            z_index: None,
            ..window(10701, 65305, "Calculator", "", false)
        };
        assert_eq!(
            window_record_json(&window)["z_index"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn empty_list_keeps_the_count_only_header() {
        assert_eq!(
            format_window_list(&[], &Default::default()),
            "Found 0 window(s)."
        );
    }

    #[test]
    fn pid_filter_accepts_only_a_positive_i32_pid() {
        assert_eq!(parse_pid_filter(&serde_json::json!({})), Ok(None));
        assert_eq!(
            parse_pid_filter(&serde_json::json!({"pid": null})),
            Ok(None)
        );
        assert_eq!(
            parse_pid_filter(&serde_json::json!({"pid": 42})),
            Ok(Some(42))
        );
        assert_eq!(
            parse_pid_filter(&serde_json::json!({"pid": i32::MAX})),
            Ok(Some(i32::MAX))
        );
        for pid in [
            serde_json::json!(0),
            serde_json::json!(-1),
            serde_json::json!(3_000_000_000_u64),
            serde_json::json!(u64::MAX),
            serde_json::json!("7"),
            serde_json::json!(1.5),
            serde_json::json!(true),
        ] {
            assert!(
                parse_pid_filter(&serde_json::json!({ "pid": pid.clone() })).is_err(),
                "{pid} must not become an unscoped or wrapped query"
            );
        }
    }

    /// Live WindowServer check of the real adapter, run by hand:
    /// cargo test -p platform-macos --lib live_listing -- --ignored
    #[tokio::test]
    #[ignore = "reads the live WindowServer of the current user session"]
    async fn live_listing_is_covered_by_the_authoritative_ids() {
        let mut pids: Vec<i32> = crate::windows::all_windows_any_layer()
            .iter()
            .map(|window| window.pid)
            .filter(|pid| *pid > 0)
            .collect();
        pids.sort_unstable();
        pids.dedup();
        assert!(
            !pids.is_empty(),
            "the session has at least one window to observe"
        );
        for pid in pids {
            assert_listing_is_covered(pid).await;
        }
    }

    async fn assert_listing_is_covered(pid: i32) {
        let result = ListWindowsTool
            .invoke(serde_json::json!({ "pid": pid }))
            .await;
        let structured = result.structured_content.expect("structured listing");
        assert_eq!(structured["enumeration_complete"], true, "{structured}");
        let ids: Vec<u64> = structured["authoritative_window_ids"]
            .as_array()
            .expect("ids with pid and a complete enumeration")
            .iter()
            .map(|id| id.as_u64().expect("integer id"))
            .collect();
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]), "{ids:?}");
        for window in structured["windows"].as_array().expect("windows") {
            let id = window["window_id"].as_u64().expect("window_id");
            assert!(ids.contains(&id), "listed window {id} missing from {ids:?}");
        }
        // Off-screen, other-Space and non-zero-layer windows (which the
        // listing may drop as helpers) are all in the id set.
        for window in crate::windows::all_windows_any_layer() {
            if window.pid == pid {
                let id = u64::from(window.window_id);
                assert!(
                    ids.contains(&id),
                    "any-layer window {id} missing from {ids:?}"
                );
            }
        }
        // on_screen_only narrows the listing, never the id set.
        let on_screen = ListWindowsTool
            .invoke(serde_json::json!({ "pid": pid, "on_screen_only": true }))
            .await
            .structured_content
            .expect("structured on-screen listing");
        assert_eq!(
            on_screen["authoritative_window_ids"], structured["authoritative_window_ids"],
            "pid {pid}"
        );
        eprintln!(
            "pid {pid}: {} listed, {} authoritative ids",
            structured["windows"].as_array().map_or(0, Vec::len),
            ids.len()
        );
        assert!(cua_driver_contract::validate_success_output("list_windows", structured).unwrap());
    }

    #[tokio::test]
    async fn an_out_of_range_pid_is_refused_before_enumeration() {
        let result = ListWindowsTool
            .invoke(serde_json::json!({"pid": 3_000_000_000_u64}))
            .await;
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn closure_ids_need_a_complete_listing_and_a_complete_identity_snapshot() {
        let snapshot = |complete: bool, window_ids: Vec<u32>| crate::windows::WindowIdSnapshot {
            complete,
            window_ids,
        };
        assert_eq!(closure_fields(true, None), (true, None));
        assert_eq!(closure_fields(false, None), (false, None));
        assert_eq!(
            closure_fields(true, Some(snapshot(true, vec![41, 42]))),
            (true, Some(vec![41, 42]))
        );
        assert_eq!(
            closure_fields(true, Some(snapshot(true, vec![]))),
            (true, Some(vec![]))
        );
        assert_eq!(
            closure_fields(false, Some(snapshot(true, vec![41]))),
            (false, None)
        );
        assert_eq!(
            closure_fields(true, Some(snapshot(false, vec![]))),
            (false, None)
        );
    }

    fn composition_fixture() -> Vec<crate::windows::WindowInfo> {
        let mut minimized = window(43, 7, "Example", "Hidden draft", false);
        minimized.on_current_space = Some(false);
        let mut popover = window(44, 7, "Example", "", true);
        popover.layer = 25;
        // AppKit helper shape: off screen, untitled, in no Space, not in AXWindows.
        let mut helper = window(45, 7, "Example", "", false);
        helper.space_ids = None;
        helper.on_current_space = None;
        vec![
            window(42, 7, "Example", "Document", true),
            minimized,
            popover,
            helper,
        ]
    }

    fn identity_of(
        windows: &[crate::windows::WindowInfo],
        pid: i32,
    ) -> crate::windows::WindowIdSnapshot {
        crate::windows::window_ids_for_pid(
            Some(
                windows
                    .iter()
                    .map(|w| crate::windows::RawWindowIdentity::Entry {
                        window_id: Some(i64::from(w.window_id)),
                        pid: Some(i64::from(w.pid)),
                    })
                    .collect(),
            ),
            pid,
        )
    }

    fn compose(
        listed: Vec<crate::windows::WindowInfo>,
        raw: &[crate::windows::WindowInfo],
        pid: i32,
        app: Option<&str>,
        own_pid: i32,
    ) -> (Vec<u32>, serde_json::Value) {
        let enumeration = crate::windows::WindowEnumeration {
            windows: listed,
            current_space_id: Some(1),
            complete: true,
        };
        let (windows, structured) = compose_listing(
            enumeration,
            Some(identity_of(raw, pid)),
            app,
            own_pid,
            |_| Some("com.example.app".to_owned()),
            |_| Vec::new(),
            |pid| (pid == 7).then(|| [42, 43, 44].into_iter().collect()),
        );
        assert!(
            cua_driver_contract::validate_success_output("list_windows", structured.clone())
                .unwrap()
        );
        (windows.iter().map(|w| w.window_id).collect(), structured)
    }

    #[test]
    fn authoritative_ids_survive_every_listing_filter() {
        let raw = composition_fixture();

        // The AX-less helper leaves the listing; its id stays authoritative,
        // as do the off-screen and non-zero-layer windows.
        let (listed, structured) = compose(raw.clone(), &raw, 7, None, 999);
        assert_eq!(listed, [42, 43, 44]);
        assert_eq!(structured["enumeration_complete"], true);
        assert_eq!(
            structured["authoritative_window_ids"],
            serde_json::json!([42, 43, 44, 45])
        );

        // An app filter that matches nothing empties the listing only.
        let (listed, structured) = compose(raw.clone(), &raw, 7, Some("Other"), 999);
        assert!(listed.is_empty());
        assert_eq!(
            structured["authoritative_window_ids"],
            serde_json::json!([42, 43, 44, 45])
        );
        let (listed, _) = compose(raw.clone(), &raw, 7, Some("com.example.app"), 999);
        assert_eq!(listed, [42, 43, 44]);

        // on_screen_only shrinks the listing; the identity snapshot is a
        // separate full read, so the off-screen ids remain.
        let on_screen: Vec<_> = raw.iter().filter(|w| w.is_on_screen).cloned().collect();
        let (listed, structured) = compose(on_screen, &raw, 7, None, 999);
        assert_eq!(listed, [42, 44]);
        assert_eq!(
            structured["authoritative_window_ids"],
            serde_json::json!([42, 43, 44, 45])
        );

        // The driver's own overlay is never listed but is still a live window.
        let overlay = vec![window(50, 999, "cua-driver", "", true)];
        let (listed, structured) = compose(overlay.clone(), &overlay, 999, None, 999);
        assert!(listed.is_empty());
        assert_eq!(
            structured["authoritative_window_ids"],
            serde_json::json!([50])
        );

        // An incomplete listing publishes no id set.
        let (windows, structured) = compose_listing(
            crate::windows::WindowEnumeration {
                windows: Vec::new(),
                current_space_id: None,
                complete: false,
            },
            Some(identity_of(&raw, 7)),
            None,
            999,
            |_| None,
            |_| Vec::new(),
            |_| None,
        );
        assert!(windows.is_empty());
        assert_eq!(structured["enumeration_complete"], false);
        assert!(structured.get("authoritative_window_ids").is_none());
    }
    #[test]
    fn unscoped_listing_reports_completeness_without_ids() {
        let listed = [window(42, 7, "Example", "Document", true)];
        let unscoped = list_windows_structured(&listed, None, false, None);
        assert_eq!(unscoped["enumeration_complete"], false);
        assert!(unscoped.get("authoritative_window_ids").is_none());
        assert!(cua_driver_contract::validate_success_output("list_windows", unscoped).unwrap());
    }

    #[test]
    fn text_lists_one_row_per_window_with_ids_and_screen_state() {
        let text = format_window_list(
            &[
                window(10700, 65305, "Calculator", "Calculator", true),
                window(10701, 65305, "Calculator", "", false),
                window(10871, 65305, "Calculator", "Window", true),
            ],
            &std::collections::HashSet::from([10871]),
        );
        assert_eq!(
            text,
            "Found 3 window(s).\n\
             - Calculator (pid 65305) \"Calculator\" [window_id: 10700]\n\
             - Calculator (pid 65305) (no title) [window_id: 10701] [off-screen]\n\
             - Calculator (pid 65305) \"Window\" [window_id: 10871] [window-sharing indicator]"
        );
    }

    /// Issue #3909: the indicator row stays listed, tagged so callers can
    /// skip it; ordinary rows carry no kind.
    #[test]
    fn only_the_sharing_indicator_record_carries_a_kind() {
        let indicators = std::collections::HashSet::from([10871]);
        let indicator = window(10871, 758, "TextEdit", "Window", true);
        let document = window(10870, 758, "TextEdit", "Untitled", true);
        let tagged = classified_window_record_json(&indicator, &indicators);
        let plain = classified_window_record_json(&document, &indicators);
        assert_eq!(
            tagged["kind"],
            serde_json::json!("window_sharing_indicator")
        );
        assert_eq!(plain.get("kind"), None);
        let record: cua_driver_contract::WindowInfo =
            serde_json::from_value(tagged).expect("record matches the contract");
        assert_eq!(record.kind.as_deref(), Some("window_sharing_indicator"));
    }
}
