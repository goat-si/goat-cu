// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::goat::action_latency as latency;
use async_trait::async_trait;
use cua_driver_core::{
    protocol::{Content, ToolResult},
    tool::{Tool, ToolDef},
};
use serde_json::Value;
use std::sync::Arc;

use super::ToolState;

pub struct GetWindowStateTool {
    state: Arc<ToolState>,
}

const OPEN_SAVE_PANEL_SERVICE: &str = "com.apple.appkit.xpc.openAndSavePanelService";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PanelAttestation {
    owner_pid: i32,
    start_time: (u64, u64),
}

fn panel_attestation(pid: i32, window_id: u32) -> Option<PanelAttestation> {
    let owner = crate::windows::resolve_window_owner(pid, window_id);
    let crate::ax::WindowScope::OwnerPidMismatch { owner_pid, .. } =
        crate::ax::window_scope::scope_from_owner(&owner)?
    else {
        return None;
    };
    if crate::apps::bundle_id_for_pid(owner_pid).as_deref() != Some(OPEN_SAVE_PANEL_SERVICE) {
        return None;
    }
    Some(PanelAttestation {
        owner_pid,
        start_time: crate::ax::enablement::process_start_stamp(owner_pid)?,
    })
}

fn start_time_value(attestation: PanelAttestation) -> Option<u64> {
    attestation
        .start_time
        .0
        .checked_mul(1_000_000)
        .and_then(|seconds| seconds.checked_add(attestation.start_time.1))
}

fn panel_admission_allowed(args: &Value, attestation: PanelAttestation) -> bool {
    match args.get("_observation_admission").and_then(Value::as_str) {
        Some("promptless") => true,
        Some("scoped") => {
            let Some(scope) = args.get("_protected_observation_scope") else {
                return false;
            };
            scope.get("external_panel_service").and_then(Value::as_bool) == Some(true)
                && scope.get("pid").and_then(Value::as_i64)
                    == Some(i64::from(attestation.owner_pid))
                && scope
                    .pointer("/process_fingerprint/start_time")
                    .and_then(Value::as_u64)
                    == start_time_value(attestation)
        }
        _ => false,
    }
}

impl GetWindowStateTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { state }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

static HUNG_TARGET_BREAKER: std::sync::LazyLock<
    cua_driver_core::walk_budget::HungTargetCircuitBreaker,
> = std::sync::LazyLock::new(cua_driver_core::walk_budget::HungTargetCircuitBreaker::default);

/// Slack past `timeout_ms` before the walk task is abandoned: one in-flight AX
/// call may still be waiting on its messaging timeout.
const AX_WALK_BACKSTOP_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// The AX walker's own caps, which bound the saved walk defaults.
pub(crate) const WALK_LIMITS: cua_driver_core::walk_defaults::WalkLimits =
    cua_driver_core::walk_defaults::WalkLimits {
        max_elements: crate::ax::tree::DEFAULT_MAX_ELEMENTS,
        max_depth: Some(crate::ax::tree::DEFAULT_MAX_DEPTH),
    };

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "get_window_state".into(),
        description: "Snapshot a window: the accessibility tree plus a screenshot. The tree is one compact Markdown \
            rendering by default (`tree_format:\"markdown\"`): row `[N]` is `element_token` \
            `<snapshot_id>:N`, with `snapshot_id` in the header and structuredContent; \
            `tree_format:\"elements\"` returns the structured `elements` array instead, `\"both\"` both. \
            Actionable links may include their destination `url`, which can contain tokens. A \
            read walks at most 250 nodes by default (or the saved `get_window_state.max_elements` \
            from `set_config`; `get_config` shows it) and says `truncated:true` when cut; raise \
            `max_elements`, or narrow with `query` and `max_depth`. Query accepts `a|b` for either \
            alternative and reports zero matches. Long lists and tables are read last, \
            on-screen rows first; skipped off-screen rows show as one \"(offscreen rows: N ...)\" line \
            unless `query` is set. `verbose:true` adds `_note` and the full `background_input` report; \
            `full_output:true` restores the full response (both forms, all metadata, ≤2 000 nodes).\n\
            \n\
            `since:\"latest\"`, or an earlier snapshot_id of this window, returns only what changed: `+` \
            added, `~` changed, `-` removed rows, a `reindexed:` line, or `no change since …`; use the NEW \
            snapshot_id in tokens. A `since` that is unknown, expired, for another window or a different \
            query/max_elements/max_depth falls back to a full read; `since_status` says why.\n\
            \n\
            A new snapshot of the same (pid, window_id) stales the previous tokens \
            (`invalidated_snapshot_ids`). `include_screenshot:false` returns the tree only and keeps the \
            last screenshot's pixel frame while the window keeps its size; \
            `include_accessibility_tree:false` returns only the screenshot and keeps the current rows and \
            tokens valid (both false is an error); adding `display_only:true` also leaves the pixel frame \
            alone. On Electron, Catalyst or virtualized rows with `h:1` frames the tree can be wrong: check \
            the screenshot.\n\
            \n\
            Refusals: `window_id_not_found`; `window_owner_pid_mismatch` names the real `owner_pid` \
            (sandboxed Open/Save panels belong to a panel service). `degraded_reason` \
            `ax_window_unresolved`, or `ax_app_launching` with `truncation_reason: app_lookup_timeout`: an \
            empty tree; re-snapshot, or act with `delivery_mode:\"foreground\"`. `screen_locked`: the screen \
            saver, display sleep or lock hid every window; foreground input would reach the lock screen. \
            `px_frame_mismatch` / `px_capture_unavailable`: the screenshot is omitted, the tree stays valid.".into(),
        input_schema: cua_driver_core::window_state_view::extend_input_schema(serde_json::json!({
            "type": "object",
            "required": ["pid", "window_id"],
            "properties": {
                "session": cua_driver_core::tool_schema::session_schema(),
                "pid": { "type": "integer", "description": "Target process ID." },
                "window_id": { "type": "integer", "description": "Target window ID from list_windows." },
                "query": { "type": "string", "description": "Case-insensitive substring filter; `a|b` matches rows containing either. Returns matching rows plus ancestors, or says `0 of N elements match` when none does; element_index values are not renumbered. Try this before a full read." },
                "capture_mode": cua_driver_core::capture_mode::capture_mode_schema(),
                "include_accessibility_tree": {
                    "type": "boolean",
                    "description": "Default true. False skips the AX walk and returns the screenshot plus window metadata. Both this and include_screenshot false is an error."
                },
                "include_screenshot": {
                    "type": "boolean",
                    "description": "Default true. False returns the tree only (saves image tokens and latency); screenshot_out_file still forces a capture."
                },
                "screenshot_out_file": {
                    "type": "string",
                    "description": "When set, write the screenshot (PNG, or JPEG with screenshot_format:\"jpeg\") to this file path (~ expanded) instead of embedding base64 in the response. The structured output will contain screenshot_file_path instead."
                },
                "screenshot_format": {
                    "type": "string",
                    "enum": ["png", "jpeg"],
                    "description": "Encoding of the returned screenshot. Default \"png\". \"jpeg\" is smaller, drops alpha, and mints no capture_id (capture_id-bound tools need a PNG read); pixel coordinates are unchanged."
                },
                "screenshot_fit": {
                    "type": "string",
                    "enum": ["native", "model"],
                    "description": "Default \"native\": the capture at its own pixel size, limited only by max_dimension and the configured ceiling. \"model\": point resolution (the window's pixels divided by its backing scale), the long side capped at 2048 and the short side at 768, never enlarged, JPEG at quality 80 unless screenshot_format or screenshot_quality say otherwise. It is the smallest image that keeps a window readable, and the cheapest to encode and send. Pixel coordinates for click map back to the window through the returned size."
                },
                "screenshot_quality": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 95,
                    "description": "JPEG quality, 1-95, with screenshot_format:\"jpeg\" only. Default 85."
                },
                "max_elements": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Cap on AX nodes walked (depth-first; markdown and elements truncate together). Default 250, or the saved get_window_state.max_elements (2 000 with full_output:true); the response states when the tree was cut. With query it caps the rows that match instead (default 2 000): rows that do not match cost nothing, and timeout_ms bounds the search."
                },
                "max_depth": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Cap on walk depth. Default 25, or the saved get_window_state.max_depth (25 with query or full_output:true)."
                },
                "timeout_ms": cua_driver_core::tool_schema::timeout_ms_schema(),
                "max_dimension": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional cap on the returned screenshot's long edge, in pixels (aspect ratio preserved) — the cheap path for a small preview / thumbnail. Applied on top of the session/global max_image_dimension ceiling; the tighter of the two wins. Omit for the configured default."
                },
                "max_image_dimension": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Per-call override for the returned screenshot's long edge in pixels. An explicit value wins over the session/global setting; 0 returns native resolution. Omit to preserve configured behavior."
                },
                "diff_from_snapshot_id": {
                    "type": "string",
                    "description": "Optional earlier snapshot_id for stateful structural tree diffing over post-redaction lines. Returns additive diff and diff_base_snapshot_id when eligible, or falls back to the full tree with diff_fallback_reason."
                },
                "compact_tree": {
                    "type": "boolean",
                    "description": "Default false. When true, applies deterministic compact AX pruning to drop decorative leaves and empty layout wrappers while preserving indexed elements and completeness metadata."
                },
                "settle_before_read_ms": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 500,
                    "description": "Optional bounded AXObserver quiet-window settle duration in milliseconds before walking the accessibility tree (capped at 500 ms). Default 0."
                },
                "caret_query": {
                    "type": "object",
                    "description": "Optional character-box / caret geometry lookup on a target element via AXRangeForPosition, AXBoundsForRange, and AXBoundsForTextMarkerRange. Returns additive `caret_geometry` clamped to visible bounds with HiDPI screenshot coordinates.",
                    "properties": {
                        "element_index": { "type": "integer", "minimum": 0, "description": "Element index in the returned snapshot to inspect." },
                        "element_token": { "type": "string", "description": "Existing snapshot-qualified element_token to inspect." },
                        "char_index": { "type": "integer", "minimum": 0, "description": "Zero-based character offset for AXBoundsForRange." },
                        "char_length": { "type": "integer", "minimum": 0, "description": "Character range length for AXBoundsForRange (default 1)." },
                        "x": { "type": "number", "description": "Screen x coordinate (points) for AXRangeForPosition lookup." },
                        "y": { "type": "number", "description": "Screen y coordinate (points) for AXRangeForPosition lookup." }
                    },
                    "additionalProperties": false
                },
                "child_offset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Optional zero-based sibling offset for paginating truncated children of a dense container identified by root_element_token without invalidating the active snapshot."
                },
                "snapshot_id": {
                    "type": "string",
                    "description": "Optional snapshot_id binding verified during child_offset pagination; stale or mismatched snapshot_ids are refused cleanly."
                }
            },
            "additionalProperties": false
        })),
        read_only: true,
        destructive: false,
        idempotent: false,
        open_world: false,
    })
}

/// Start `capture` on a blocking thread now, so it overlaps the AX walk of a
/// read that wants both. `None` when nothing would overlap: no screenshot is
/// wanted, or no tree is walked (the caller then captures in its own turn).
fn prefetch_capture<T: Send + 'static>(
    should_capture: bool,
    want_tree: bool,
    capture: impl FnOnce() -> T + Send + 'static,
) -> Option<tokio::task::JoinHandle<T>> {
    (should_capture && want_tree).then(|| tokio::task::spawn_blocking(capture))
}

/// The window geometry a published read records for later pixel actions:
/// every published screenshot, whatever its encoding, since the pixels the
/// agent points at are that screenshot's. Nothing without a published
/// snapshot or a screenshot.
fn published_read_frame<B>(
    published: bool,
    screenshot: Option<(B, (u32, u32))>,
) -> Option<(B, (u32, u32))> {
    screenshot.filter(|_| published)
}

/// The screenshot encoding for the call. The model-sized screenshot is JPEG
/// at quality 80 unless the caller chose a format (or only a quality).
fn screenshot_encoding(
    fit_model: bool,
    format: Option<&Value>,
    quality: Option<&Value>,
) -> Result<cua_driver_core::image_utils::ScreenshotEncoding, String> {
    let jpeg = serde_json::json!("jpeg");
    let q80 = serde_json::json!(80);
    let (format, quality) = if fit_model {
        (
            format.or(Some(&jpeg)),
            quality.or_else(|| format.is_none().then_some(&q80)),
        )
    } else {
        (format, quality)
    };
    cua_driver_core::image_utils::ScreenshotEncoding::from_args(
        "screenshot_format",
        format,
        "screenshot_quality",
        quality,
    )
}

fn verified_capture(
    window_id: u32,
    prefetched: Option<anyhow::Result<crate::capture::CapturedImage>>,
    prefetch_left_worker_behind: bool,
    bounds: &crate::windows::WindowBounds,
    capture: impl FnOnce() -> anyhow::Result<crate::capture::CapturedImage>,
) -> Result<(crate::capture::CapturedImage, u32, u32, f64), super::px_frame::PxFrameError> {
    use super::px_frame::{validate_capture_frame, PxFrameError};
    let validate = |raw: anyhow::Result<crate::capture::CapturedImage>| {
        let (raw, w, h) = (|| -> anyhow::Result<_> {
            let raw = raw?;
            let (w, h) = raw.dimensions()?;
            Ok((raw, w, h))
        })()
        .map_err(|e| PxFrameError::CaptureUnavailable {
            window_id,
            reason: e.to_string(),
        })?;
        let scale = validate_capture_frame(window_id, bounds, w, h)?;
        Ok((raw, w, h, scale))
    };
    if let Some(raw) = prefetched {
        match validate(raw) {
            Ok(frame) => return Ok(frame),
            Err(e @ PxFrameError::WindowNotFound { .. }) => return Err(e),
            // The prefetch left a native worker behind (it timed out, even if
            // a fallback then produced bytes), or capture is already off.
            // Capturing again now could leave a second one, which turns
            // native capture off for the process after this single read.
            Err(e) if prefetch_left_worker_behind => return Err(e),
            Err(e @ PxFrameError::CaptureUnavailable { .. })
                if matches!(&e, PxFrameError::CaptureUnavailable { reason, .. }
                    if crate::capture::capture_left_a_worker_behind(reason)
                    || reason.contains(crate::capture::CAPTURE_GENERATION_MARKER)) =>
            {
                return Err(e)
            }
            Err(_) => {}
        }
    }
    validate(capture())
}

/// Chromium stops painting and stops updating its accessibility tree while its
/// window is not visible, which includes sitting on another Space (CUA-1351,
/// cdb-v2-40: a click delivered off-Space only showed once the Space was shown).
/// Other apps that draw with their own renderer stop painting too; their
/// accessibility tree is the better signal but can lag as well (an Electron
/// app throttles it like Chromium). AppKit windows keep drawing, so they get
/// no note.
fn off_space_staleness_note(
    on_current_space: Option<bool>,
    chromium: bool,
    own_renderer: bool,
) -> Option<&'static str> {
    if on_current_space != Some(false) {
        return None;
    }
    if chromium {
        return Some(
            "This browser window is on another Space. Chromium pauses painting and \
             accessibility updates while its window is not visible, so this screenshot \
             and tree can show an older state. Actions are still delivered: confirm \
             their effect after the window is shown, not from this read.",
        );
    }
    own_renderer.then_some(
        "This window is on another Space and its app bundles a renderer that can pause \
         painting while hidden, so this screenshot may show an older state; the \
         accessibility tree is the better \
         signal but can lag too, so confirm an action's effect in a later read or after \
         the window is shown.",
    )
}

/// Bundled frameworks of apps that draw with their own renderer, which can stop
/// painting while the window is not visible: ANGLE (Chromium-based apps,
/// WeChat), Electron, CEF and Qt.
const OWN_RENDERER_FRAMEWORKS: &[&str] = &[
    "Chromium Embedded Framework.framework",
    "Electron Framework.framework",
    "QtGui.framework",
    "libEGL.dylib",
];

fn bundles_own_renderer<'a>(frameworks: impl IntoIterator<Item = &'a str>) -> bool {
    frameworks
        .into_iter()
        .any(|name| OWN_RENDERER_FRAMEWORKS.contains(&name))
}

fn own_renderer_app(pid: i32) -> bool {
    let Some(bundle) = crate::apps::bundle_path_for_pid(pid) else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(bundle.join("Contents/Frameworks")) else {
        return false;
    };
    let names: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    bundles_own_renderer(names.iter().map(String::as_str))
}

fn chromium_browser_window(pid: i32) -> bool {
    chromium_identity(
        &app_executable_name(pid).unwrap_or_default(),
        &crate::apps::bundle_id_for_pid(pid).unwrap_or_default(),
    )
}

/// The executable name of a running app, read from AppKit without spawning a
/// process: the name `ps -o comm=` reports for an app launched from its bundle.
/// A process AppKit does not list falls back to `ps`.
fn app_executable_name(pid: i32) -> Option<String> {
    use objc2_app_kit::NSRunningApplication;
    let from_appkit = unsafe {
        NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
            .and_then(|app| app.executableURL())
            .and_then(|url| url.lastPathComponent())
            .map(|name| name.to_string())
    };
    from_appkit
        .filter(|name| !name.is_empty())
        .or_else(|| crate::apps::get_app_name_for_pid(pid))
}

fn chromium_identity(executable: &str, bundle_id: &str) -> bool {
    let identity = format!("{executable} {bundle_id}").to_ascii_lowercase();
    identity
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|token| {
            matches!(
                token,
                "chrome"
                    | "chromium"
                    | "brave"
                    | "edge"
                    | "vivaldi"
                    | "opera"
                    | "arc"
                    | "thorium"
                    | "iridium"
                    | "yandex"
            )
        })
}

#[async_trait]
impl Tool for GetWindowStateTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn protected_resource_scope(
        &self,
        _adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, cua_driver_core::tool::ProtectedResourceScopeError> {
        let Some(pid) = args.get("pid").and_then(Value::as_i64) else {
            return Ok(None);
        };
        let Some(window_id) = args.get("window_id").and_then(Value::as_u64) else {
            return Ok(None);
        };
        let pid = i32::try_from(pid).map_err(|_| "pid is out of range".to_owned())?;
        let window_id =
            u32::try_from(window_id).map_err(|_| "window_id is out of range".to_owned())?;
        let Some(attestation) = panel_attestation(pid, window_id) else {
            return Ok(None);
        };
        Ok(Some(serde_json::json!({
            "kind": "window",
            "pid": attestation.owner_pid,
            "window_id": window_id,
            "external_panel_service": true,
            "process_fingerprint": {
                "pid": attestation.owner_pid,
                "start_time": start_time_value(attestation)
            }
        })))
    }

    async fn validate_protected_resource_scope(
        &self,
        _adapter_id: &str,
        args: &Value,
        approved_scope: &Value,
    ) -> Result<(), cua_driver_core::tool::ProtectedResourceScopeError> {
        let pid = args
            .get("pid")
            .and_then(Value::as_i64)
            .and_then(|pid| i32::try_from(pid).ok())
            .ok_or_else(|| "pid is unavailable".to_owned())?;
        let window_id = args
            .get("window_id")
            .and_then(Value::as_u64)
            .and_then(|window_id| u32::try_from(window_id).ok())
            .ok_or_else(|| "window_id is unavailable".to_owned())?;
        let attestation = panel_attestation(pid, window_id)
            .ok_or_else(|| "the external panel owner is no longer the exact service".to_owned())?;
        let approved_pid = approved_scope.get("pid").and_then(Value::as_i64);
        let approved_start = approved_scope
            .pointer("/process_fingerprint/start_time")
            .and_then(Value::as_u64);
        if approved_pid == Some(i64::from(attestation.owner_pid))
            && approved_start == start_time_value(attestation)
        {
            Ok(())
        } else {
            Err("the protected external-panel identity changed before dispatch".into())
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let child_offset = match parse_child_offset(args.get("child_offset")) {
            Ok(offset) => offset,
            Err(detail) => {
                return ToolResult::error(format!("get_window_state: {detail}")).with_structured(
                    serde_json::json!({
                        "code": "invalid_arguments",
                        "tool": "get_window_state",
                        "detail": detail,
                    }),
                );
            }
        };
        let requested_pagination_snapshot = match args.get("snapshot_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
            Some(_) => {
                let detail = "snapshot_id must be a non-empty string";
                return ToolResult::error(format!("get_window_state: {detail}")).with_structured(
                    serde_json::json!({
                        "code": "invalid_arguments",
                        "tool": "get_window_state",
                        "detail": detail,
                    }),
                );
            }
        };
        let display_only = if child_offset.is_some() {
            if let Err(refusal) = cua_driver_core::window_state_view::validate_root_args(&args) {
                return refusal;
            }
            false
        } else {
            match cua_driver_core::window_state_view::display_only(&args) {
                Ok(display_only) => display_only,
                Err(refusal) => return refusal,
            }
        };
        use cua_driver_core::tool_args::ArgsExt;
        let mut pid = match args.require_i32("pid") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let requested_pid = pid;
        let window_id = match args.require_u32("window_id") {
            Ok(v) => v,
            Err(e) => return e,
        };
        if let Some(offset) = child_offset {
            return self
                .invoke_child_offset_page(
                    &args,
                    pid,
                    window_id,
                    offset,
                    requested_pagination_snapshot.as_deref(),
                )
                .await;
        }

        // Issue #2237: pre-flight the requested window against WindowServer
        // BEFORE the (timeout_ms-bounded) AX walk. An id that no window carries, or
        // that another process owns, used to fall through the scoped filter and
        // return the app's MENU BAR as a healthy snapshot of the requested
        // window — with a screenshot of the requested window beside it. macOS
        // hosts every sandboxed app's Open/Save panel in
        // `com.apple.appkit.xpc.openAndSavePanelService`, so the owner-mismatch
        // shape is routine, and the caller must be told the real owner pid.
        let mut external_panel = None;
        {
            let owner = match latency::spawn_blocking(move || {
                let _span = latency::span(latency::Stage::ReadOwner);
                crate::windows::resolve_window_owner(pid, window_id)
            })
            .await
            {
                Ok(owner) => owner,
                Err(e) => {
                    return ToolResult::error(format!(
                        "window ownership lookup for window_id {window_id} failed: {e}"
                    ))
                }
            };
            if let Some(scope) = crate::ax::window_scope::scope_from_owner(&owner) {
                if matches!(scope, crate::ax::WindowScope::OwnerPidMismatch { .. }) {
                    if let Some(attestation) = panel_attestation(requested_pid, window_id) {
                        if !panel_admission_allowed(&args, attestation) {
                            return ToolResult::error(
                                "external Open/Save panel observation lacks matching admission or a live owner fingerprint",
                            )
                            .with_structured(serde_json::json!({
                                "code": "external_panel_admission_mismatch",
                                "pid": requested_pid,
                                "window_id": window_id,
                                "owner_pid": attestation.owner_pid
                            }));
                        }
                        pid = attestation.owner_pid;
                        external_panel = Some(attestation);
                    }
                }
                if external_panel.is_none() {
                    if let Some(refusal) = window_scope_refusal(requested_pid, window_id, &scope) {
                        return refusal;
                    }
                }
            }
        }

        let view = match cua_driver_core::window_state_view::ViewOptions::from_args(&args) {
            Ok(view) => view,
            Err(refusal) => return refusal,
        };
        let query = args.opt_str("query");
        let root_element_token = args.opt_str("root_element_token");
        let diff_from_snapshot_id = match args.get("diff_from_snapshot_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
            Some(_) => {
                let detail = "diff_from_snapshot_id must be a string";
                return ToolResult::error(format!("get_window_state: {detail}")).with_structured(
                    serde_json::json!({
                        "code": "invalid_arguments",
                        "tool": "get_window_state",
                        "detail": detail,
                    }),
                );
            }
        };
        let compact_tree = match args.get("compact_tree") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(v)) => *v,
            Some(_) => {
                let detail = "compact_tree must be a boolean";
                return ToolResult::error(format!("get_window_state: {detail}")).with_structured(
                    serde_json::json!({
                        "code": "invalid_arguments",
                        "tool": "get_window_state",
                        "detail": detail,
                    }),
                );
            }
        };
        let settle_before_read_ms =
            match parse_settle_before_read_ms(args.get("settle_before_read_ms")) {
                Ok(ms) => ms,
                Err(detail) => {
                    return ToolResult::error(format!("get_window_state: {detail}"))
                        .with_structured(serde_json::json!({
                            "code": "invalid_arguments",
                            "tool": "get_window_state",
                            "detail": detail,
                        }));
                }
            };
        let caret_query = match parse_caret_query(args.get("caret_query")) {
            Ok(query) => query,
            Err(detail) => {
                return ToolResult::error(format!("get_window_state: {detail}")).with_structured(
                    serde_json::json!({
                        "code": "invalid_arguments",
                        "tool": "get_window_state",
                        "detail": detail,
                    }),
                );
            }
        };
        let screenshot_out_file = args.opt_str("screenshot_out_file").map(|s| {
            // Expand ~ prefix.
            if let Some(relative) = s.strip_prefix("~/") {
                let home = std::env::var("HOME").unwrap_or_default();
                format!("{home}/{relative}")
            } else {
                s
            }
        });
        // Effective config resolves call-arg > session-override > global. The
        // daemon injects `_session_id` for named MCP sessions; absent => global.
        let session_id = args.opt_str("_session_id");
        let effective_max_dim = {
            let cfg = self.state.config.read().unwrap();
            self.state
                .session_config
                .effective_max_image_dimension(session_id.as_deref(), &cfg)
        };
        // `capture_mode` is DEPRECATED and ignored — get_window_state always
        // returns BOTH the tree and a screenshot now, so the agent grounds on
        // both and cross-checks (the AX tree lies often enough that a grounding
        // screenshot should always be present). The modality is chosen at action
        // time: an element ax action (element_index) or element px action (x,y).
        // We don't even read the arg; it stays in the schema only so old callers
        // don't trip additionalProperties:false.
        //
        // `include_screenshot` (default true) is the perf opt-out: set false to
        // skip the grab and return the tree only — the cheap path when you're
        // just re-indexing before an element ax action. `screenshot_out_file`
        // still forces a capture (an explicit "write the frame to disk").
        let include_screenshot = args.get("include_screenshot").and_then(|v| v.as_bool());
        let should_capture = include_screenshot != Some(false) || screenshot_out_file.is_some();
        // Fast path `on`: re-reads skip the screenshot unless asked for one.
        let should_capture = should_capture
            && !cua_driver_core::fast_path::wire::skip_reread_screenshot(
                &self.state.guard_store,
                &args,
                session_id.as_deref(),
                pid,
                u64::from(window_id),
            );
        // `include_accessibility_tree` (default true) is the mirror image of
        // `include_screenshot`: set false to SKIP the AX walk (the expensive
        // part) and return just the screenshot + window metadata — the
        // capture-only / preview path. With BOTH the tree and the screenshot
        // opted out there is nothing to return, so refuse rather than emit an
        // empty payload.
        let want_tree = wants_tree(&args);
        if !want_tree && !should_capture {
            return ToolResult::error(
                "Nothing to return: both include_accessibility_tree:false and \
                 include_screenshot:false. Set at least one to true, or pass \
                 screenshot_out_file to force a capture.",
            );
        }
        // Optional per-call cap on the returned screenshot's long edge, folded
        // with the session/global ceiling below (the tighter wins).
        let max_dimension = args
            .get("max_dimension")
            .and_then(|v| v.as_u64())
            .map(|v| v.max(1) as u32);
        let max_image_dimension = args
            .get("max_image_dimension")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32);
        let fit_model = match args.get("screenshot_fit").and_then(|v| v.as_str()) {
            None | Some("native") => false,
            Some("model") => true,
            Some(other) => {
                let detail =
                    format!("screenshot_fit must be \"native\" or \"model\", got \"{other}\"");
                return ToolResult::error(format!("get_window_state: {detail}")).with_structured(
                    serde_json::json!({
                        "code": "invalid_arguments",
                        "tool": "get_window_state",
                        "detail": detail,
                    }),
                );
            }
        };
        let encoding = match screenshot_encoding(
            fit_model,
            args.get("screenshot_format"),
            args.get("screenshot_quality"),
        ) {
            Ok(encoding) => encoding,
            Err(detail) => {
                return ToolResult::error(format!("get_window_state: {detail}")).with_structured(
                    serde_json::json!({
                        "code": "invalid_arguments",
                        "tool": "get_window_state",
                        "detail": detail,
                    }),
                );
            }
        };
        let jpeg = encoding != cua_driver_core::image_utils::ScreenshotEncoding::Png;
        // Internal direct-tool mode used by verify_state. Registry ingress
        // strips underscore-prefixed arguments before public dispatch; only
        // a trusted direct in-process invocation can enable this mode.
        // `display_only` is the public form of the same mode: pixels for a
        // preview, with no snapshot or capture change.
        let verify_read = args
            .get("_observation_only")
            .and_then(|value| value.as_bool())
            == Some(true);
        let observation_only = display_only || verify_read;
        // Optional caps — when omitted, fall back to the saved defaults or
        // the AX walker's own.
        let walk_defaults = cua_driver_core::walk_defaults::active();
        let max_elements = view.max_elements(&args, WALK_LIMITS, walk_defaults, observation_only);
        let max_depth = view
            .max_depth(&args, WALK_LIMITS, walk_defaults, observation_only)
            .unwrap_or(crate::ax::tree::DEFAULT_MAX_DEPTH);
        let timeout_ms = cua_driver_core::tool_schema::resolve_timeout_ms(args.get("timeout_ms"));

        // A model-facing read lists the menu bar's top-level titles only; a
        // query or full_output walks every menu as before.
        let collapse_menus = crate::ax::tree::collapse_menus_for_request(
            query.as_deref(),
            view.full_output,
            observation_only,
        );
        let assert_exhaustive = crate::ax::tree::verify_assertion_requested(
            verify_read,
            display_only,
            view.full_output,
            query.as_deref(),
        );
        let window_dense_rows = !view.full_output && !observation_only;
        // Start the screenshot grab before the tree walk so the two overlap:
        // ScreenCaptureKit and the accessibility walk use independent system
        // services, and the read otherwise pays for them one after the other.
        // A capture-only read has no walk for its capture to overlap, so its
        // background-input facts are gathered beside the capture the same
        // way. A read that walks gathers them after the walk, as before: they
        // ask the same app over accessibility.
        let mut prefetched_facts: Option<cua_driver_core::background_input::BackgroundTargetFacts> =
            None;
        let abandon_events_before_prefetch = crate::capture::native_capture_abandon_events();
        // AD-G2: the process instance this read names, taken before the walk
        // and again before publication; a read that spans a restart publishes
        // a failed capture, whose tokens refuse.
        let instance_before = latency::spawn_blocking(move || {
            crate::process_identity::process_fingerprint(i64::from(pid))
        })
        .await
        .ok()
        .flatten();
        let prefetched_capture = prefetch_capture(should_capture, want_tree, move || {
            crate::capture::screenshot_window_image(window_id)
        });
        let (tree_result, prepared_snapshot, selection_observation) = if want_tree {
            let q = query.clone();
            // `timeout_ms` bounds the walk itself: it returns the partial tree
            // when the budget runs out. The outer deadline is only a backstop
            // for an AX call that ignores the per-element messaging timeout
            // (dropping a spawn_blocking JoinHandle cannot cancel it).
            let walk_future = latency::spawn_blocking(move || {
                let _span = latency::span(latency::Stage::ReadWalk);
                let shared_deadline =
                    std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
                let target_key = (pid, u64::from(window_id));
                let chromium_target = chromium_browser_window(pid) || crate::apps::bundles_electron(pid);
                if settle_before_read_ms > 0 {
                    let _ = crate::ax::settle::settle_target_ax(
                        pid,
                        settle_before_read_ms,
                        chromium_target,
                    );
                }
                let mut budget =
                    cua_driver_core::walk_budget::WalkBudget::new(timeout_ms, max_elements);
                if !HUNG_TARGET_BREAKER.preflight(target_key, &mut budget) {
                    let walk = budget.outcome();
                    let tree_markdown = walk.note().unwrap_or_default();
                    let tree = crate::ax::tree::TreeWalkResult {
                        offscreen_rows: Vec::new(),
                        tree_markdown,
                        nodes: Vec::new(),
                        truncated: true,
                        nodes_skipped: false,
                        depth_truncated: false,
                        walk,
                        window_scope: Some(crate::ax::window_scope::WindowScope::Matched),
                        ax_enumeration: None,
                    };
                    let payload = crate::ax::snapshot::AxSnapshot::from_nodes(&tree.nodes);
                    return (tree, payload, std::collections::HashMap::new());
                }
                let mut tree = crate::ax::tree::with_menus_collapsed(collapse_menus, || {
                    crate::ax::dense_rows::with_dense_rows_windowed(window_dense_rows, || {
                        crate::ax::tree::with_exhaustive_assertion(assert_exhaustive, || {
                            crate::ax::tree::with_exhaustive_nodes(verify_read, || {
                                crate::ax::tree::walk_tree_budgeted(
                                    pid,
                                    Some(window_id),
                                    q.as_deref(),
                                    max_depth,
                                    budget,
                                )
                            })
                        })
                    })
                });
                if should_retry_chromium_web_wake(&tree, chromium_target)
                    && crate::ax::tree::wake_window_chromium_web_content(pid, window_id)
                {
                    let remaining_ms = shared_deadline
                        .saturating_duration_since(std::time::Instant::now())
                        .as_millis()
                        .clamp(100, u128::from(timeout_ms)) as u64;
                    let retry_budget =
                        cua_driver_core::walk_budget::WalkBudget::new(remaining_ms, max_elements);
                    tree = crate::ax::tree::with_menus_collapsed(collapse_menus, || {
                        crate::ax::dense_rows::with_dense_rows_windowed(window_dense_rows, || {
                            crate::ax::tree::with_exhaustive_assertion(assert_exhaustive, || {
                                crate::ax::tree::with_exhaustive_nodes(verify_read, || {
                                    crate::ax::tree::walk_tree_budgeted(
                                        pid,
                                        Some(window_id),
                                        q.as_deref(),
                                        max_depth,
                                        retry_budget,
                                    )
                                })
                            })
                        })
                    });
                }
                if compact_tree {
                    let _ = crate::ax::tree::apply_compact_tree(&mut tree, q.as_deref());
                }
                HUNG_TARGET_BREAKER.record_outcome(target_key, &tree.walk);
                let payload = crate::ax::snapshot::AxSnapshot::from_nodes(&tree.nodes);
                let selection = selection_observation_for_nodes(pid, &tree.nodes, shared_deadline);
                crate::ax::vocabulary::collect_native_state_evidence(
                    &mut tree.nodes,
                    shared_deadline,
                );
                (tree, payload, selection)
            });
            // A launching app is waited on for up to `timeout_ms` before the
            // walk's own `timeout_ms` starts (see `ax::launch`).
            let backstop =
                std::time::Duration::from_millis(timeout_ms) * 2 + AX_WALK_BACKSTOP_GRACE;
            match tokio::time::timeout(backstop, walk_future).await {
                Ok(Ok((tree, payload, selection))) => (Some(tree), Some(payload), selection),
                Ok(Err(e)) => return ToolResult::error(format!("AX tree walk failed: {e}")),
                Err(_elapsed) => {
                    // The walk never returned: an AX call ignored its
                    // messaging timeout. Only this trips the breaker.
                    HUNG_TARGET_BREAKER.record_unanswered((pid, u64::from(window_id)));
                    return ToolResult::error(format!(
                        "AX tree walk for pid={pid} did not return within {} s: an \
                         accessibility call stopped answering past the {timeout_ms} ms \
                         timeout_ms budget. Retry, or act by pixel (x,y) off a \
                         screenshot-only get_window_state (include_accessibility_tree:false).",
                        backstop.as_secs()
                    ));
                }
            }
        } else {
            (None, None, std::collections::HashMap::new())
        };

        // The window can close, or its CGWindow can be re-parented onto another
        // process, between the pre-flight and the walk. Re-apply the same
        // refusals against what the walk actually observed.
        let window_scope = tree_result.as_ref().and_then(|r| r.window_scope.clone());
        if let Some(ref scope) = window_scope {
            if let Some(refusal) = window_scope_refusal(pid, window_id, scope) {
                return refusal;
            }
        }
        // `window_scope` is None only when no window_id was requested, which
        // this tool never does — so treat that as resolved.
        let scope_matched = window_scope.as_ref().is_none_or(|s| s.is_matched());

        let removed = (!scope_matched && !observation_only)
            .then(|| {
                self.state
                    .snapshots
                    .remove(pid, u64::from(window_id), session_id.as_deref())
            })
            .flatten();

        // Capture the screenshot and deliver it alongside the tree — the
        // grounding frame the agent cross-checks the (sometimes-lying) tree
        // against. Skipped only when `include_screenshot:false` (and no
        // screenshot_out_file). With `screenshot_out_file` set, write to disk and
        // surface the path instead of embedding base64; otherwise embed base64.
        // The portable `max_image_dimension` is an explicit per-call override,
        // including 0 for native resolution. Without it, preserve the existing
        // configured ceiling and legacy `max_dimension` tighter-cap behavior.
        let max_dim = cua_driver_core::image_utils::ImageDimensionLimits {
            configured: effective_max_dim,
            legacy_max_dimension: max_dimension,
            max_image_dimension,
        }
        .resolve();
        // Returns the exact delivered PNG bytes, optional file path, delivered
        // and native dimensions, the WindowServer bounds it was validated
        // against, and the raw capture's backing scale.
        let mut screenshot_frame_error = None;
        let mut screenshot_resize_scale = None;
        let prefetched_raw = match prefetched_capture {
            Some(handle) => Some(handle.await.unwrap_or_else(|e| Err(anyhow::anyhow!(e)))),
            None => None,
        };
        let prefetch_left_worker_behind = prefetched_raw.is_some()
            && crate::capture::native_capture_abandon_events() > abandon_events_before_prefetch;
        let screenshot = if should_capture {
            let out_file = screenshot_out_file.clone();
            let panel_args = args.clone();
            let side_facts = !want_tree && !display_only;
            let res = latency::spawn_blocking(move || {
                std::thread::scope(|scope| {
                let side = side_facts.then(|| {
                    scope.spawn(crate::input::worker_context::wrap_blocking(move || {
                        crate::ax::exact_target::gather_background_facts(pid, window_id, None)
                    }))
                });
                let captured = (move || -> Result<
                (
                    Vec<u8>,
                    Option<String>,
                    u32,
                    u32,
                    u32,
                    u32,
                    crate::windows::WindowBounds,
                    f64,
                    Option<cua_driver_core::fast_path::store::ReadImage>,
                    Option<cua_driver_core::frame_cache::BackingFramePixels>,
                ),
                super::px_frame::PxFrameError,
            > {
                let bounds = crate::windows::window_bounds_by_id(window_id)
                    .filter(|b| b.width > 0.0 && b.height > 0.0)
                    .ok_or(super::px_frame::PxFrameError::WindowNotFound { window_id })?;
                let (raw, orig_w, orig_h, scale) = verified_capture(
                    window_id,
                    prefetched_raw,
                    prefetch_left_worker_behind,
                    &bounds,
                    || crate::capture::screenshot_window_image(window_id),
                )?;
                let backing_pixels = (!display_only).then(|| match &raw {
                    crate::capture::CapturedImage::Rgba(frame) => {
                        cua_driver_core::frame_cache::BackingFramePixels::Rgba(frame.rgba.clone())
                    }
                    crate::capture::CapturedImage::Png(bytes) => {
                        cua_driver_core::frame_cache::BackingFramePixels::Png(bytes.clone())
                    }
                });
                // Published after the join, while this call still holds its
                // session, so a cancelled read cannot outlive session_end.
                let guard_read = crate::fast_path_guard::read_image(pid, window_id, &raw, &bounds);
                // Resize and encode once from the raw pixels; the PNG bytes
                // are identical to the former encode-decode-resize round trip.
                // The model-sized screenshot is capped at point resolution by
                // 2048 x 768 (never enlarged), and the tighter of that and any
                // other ceiling wins.
                let (cap, filter) = if fit_model {
                    let fit = cua_driver_core::image_utils::model_fit_long_edge(
                        orig_w, orig_h, scale,
                    );
                    (
                        if max_dim == 0 { fit } else { fit.min(max_dim) },
                        image::imageops::FilterType::Triangle,
                    )
                } else {
                    (max_dim, image::imageops::FilterType::Lanczos3)
                };
                let (png, w, h) = raw.encode_with(cap, encoding, filter).map_err(|e| {
                    super::px_frame::PxFrameError::CaptureUnavailable {
                        window_id,
                        reason: e.to_string(),
                    }
                })?;
                if let Some(initial) = external_panel {
                    if panel_attestation(requested_pid, window_id) != Some(initial)
                        || !panel_admission_allowed(&panel_args, initial)
                    {
                        return Err(super::px_frame::PxFrameError::CaptureUnavailable {
                            window_id,
                            reason: "external panel owner or process fingerprint changed before file publication".into(),
                        });
                    }
                }
                if let Some(ref path) = out_file {
                    std::fs::write(path, &png).map_err(|e| {
                        super::px_frame::PxFrameError::CaptureUnavailable {
                            window_id,
                            reason: e.to_string(),
                        }
                    })?;
                    Ok((
                        png,
                        Some(path.clone()),
                        w,
                        h,
                        orig_w,
                        orig_h,
                        bounds,
                        scale,
                        guard_read,
                        backing_pixels,
                    ))
                } else {
                    Ok((
                        png,
                        None,
                        w,
                        h,
                        orig_w,
                        orig_h,
                        bounds,
                        scale,
                        guard_read,
                        backing_pixels,
                    ))
                }
            })();
                (captured, side.and_then(|side| side.join().ok()))
                })
            }).await;
            let res = match res {
                Ok((captured, side)) => {
                    prefetched_facts = side;
                    Ok(captured)
                }
                Err(e) => Err(e),
            };
            match res {
                Ok(Ok((
                    png,
                    file_path,
                    w,
                    h,
                    orig_w,
                    orig_h,
                    bounds,
                    scale,
                    guard_read,
                    backing_pixels,
                ))) => {
                    if let Some(read) = guard_read {
                        self.state
                            .guard_store
                            .put_image(session_id.as_deref(), pid, read);
                    }
                    if !observation_only {
                        screenshot_resize_scale = Some(orig_w as f64 / w as f64);
                    }
                    Some((
                        png,
                        file_path,
                        w,
                        h,
                        orig_w,
                        orig_h,
                        bounds,
                        scale,
                        backing_pixels,
                    ))
                }
                Ok(Err(e)) => {
                    tracing::warn!(
                        "Screenshot frame could not be verified for window {window_id}: {e:?}"
                    );
                    screenshot_frame_error = Some(e);
                    None
                }
                Err(e) => {
                    tracing::warn!("Screenshot task error for window {window_id}: {e}");
                    None
                }
            }
        } else {
            None
        };

        // Capture screenshot dimensions before consuming.
        let screenshot_dims = screenshot
            .as_ref()
            .map(|(_, _, w, h, _, _, _, _, _)| (*w, *h));
        let screenshot_file_path = screenshot
            .as_ref()
            .and_then(|(_, fp, _, _, _, _, _, _, _)| fp.clone());
        let screenshot_frame = screenshot
            .as_ref()
            .map(|(_, _, _, _, _, _, bounds, scale, _)| (bounds.clone(), *scale));

        // Build response.
        let mut content = response_content(
            window_id,
            pid,
            tree_result.as_ref(),
            screenshot
                .as_ref()
                .map(|(bytes, file_path, width, height, _, _, _, _, _)| {
                    (bytes.as_slice(), file_path.is_some(), *width, *height)
                }),
            jpeg,
        );

        if content.is_empty() {
            return ToolResult::error(
                "No content produced (neither AX tree nor screenshot succeeded)",
            );
        }

        let element_count = tree_result
            .as_ref()
            .map(|r| r.nodes.iter().filter(|n| n.element_index.is_some()).count())
            .unwrap_or(0);
        let tree_md = tree_result
            .as_ref()
            .map(|r| r.tree_markdown.clone())
            .unwrap_or_default();

        // Window size in points: the captured bounds, or, for a tree-only
        // read, a cheap WindowServer lookup. A tree-only read keeps the last
        // screenshot's pixel frame while the window keeps this size.
        let window_size = screenshot_frame
            .as_ref()
            .map(|(bounds, _)| (bounds.width, bounds.height))
            .or_else(|| {
                (prepared_snapshot.is_some() && !observation_only)
                    .then(|| crate::windows::window_bounds_by_id(window_id))
                    .flatten()
                    .map(|bounds| (bounds.width, bounds.height))
            });
        if let Some(initial) = external_panel {
            if panel_attestation(requested_pid, window_id) != Some(initial)
                || !panel_admission_allowed(&args, initial)
            {
                return ToolResult::error(
                    "external Open/Save panel owner or process fingerprint changed before publication",
                )
                .with_structured(serde_json::json!({
                    "code": "external_panel_owner_changed",
                    "pid": requested_pid,
                    "window_id": window_id,
                    "owner_pid": initial.owner_pid
                }));
            }
        }
        // A screenshot-only read adds an image but no new element rows, so it
        // refreshes the current snapshot's frame and keeps its tokens valid.
        // Additionally, when a window read produces an unchanged window-state
        // signature (same tree hash + bounds + scale), reuse the active
        // snapshot_id so screenshot reads do not churn tokens unnecessarily.
        let current_sig = compute_window_read_signature(
            pid,
            window_id,
            tree_result.as_ref().map(|r| r.tree_markdown.as_str()),
            screenshot_frame.as_ref(),
        );
        let unchanged_signature = !observation_only
            && scope_matched
            && current_sig
                .as_ref()
                .is_some_and(|sig| matches_last_window_signature(session_id.as_deref(), sig));
        let refreshed = match (&prepared_snapshot, screenshot_resize_scale) {
            (None, Some(scale)) if scope_matched && !observation_only => {
                self.state.snapshots.refresh_screenshot_for_session(
                    pid,
                    u64::from(window_id),
                    session_id.as_deref(),
                    scale,
                    window_size,
                )
            }
            (Some(_), Some(scale)) if unchanged_signature => {
                self.state.snapshots.refresh_screenshot_for_session(
                    pid,
                    u64::from(window_id),
                    session_id.as_deref(),
                    scale,
                    window_size,
                )
            }
            _ => None,
        };
        let snapshot_reused = refreshed.is_some();
        let snapshot_payload = prepared_snapshot.or_else(|| {
            (screenshot_resize_scale.is_some() && refreshed.is_none())
                .then(|| crate::ax::snapshot::AxSnapshot::from_nodes(&[]))
        });
        let instance_after = latency::spawn_blocking(move || {
            crate::process_identity::process_fingerprint(i64::from(pid))
        })
        .await
        .ok()
        .flatten();
        let instance =
            crate::process_identity::instance_capture(pid, instance_before, instance_after);
        // #299: report the instance only when the read proved one process
        // start throughout and published the snapshot it describes.
        let process_instance =
            crate::process_identity::reported_label(&instance, refreshed.is_some());
        let (snapshot_id, replaced) = match refreshed {
            Some(id) => (Some(id), None),
            None => snapshot_payload
                .filter(|_| scope_matched && !observation_only)
                .and_then(|payload| {
                    crate::process_identity::publish_read(
                        &self.state.snapshots,
                        pid,
                        u64::from(window_id),
                        payload,
                        session_id.as_deref(),
                        screenshot_resize_scale,
                        window_size,
                        instance,
                    )
                })
                .unzip(),
        };
        if let (Some(sid), Some(tree)) = (snapshot_id, tree_result.as_ref()) {
            if !observation_only {
                crate::fast_path_guard::record_snapshot(
                    &self.state.guard_store,
                    session_id.as_deref(),
                    pid,
                    u64::from(window_id),
                    sid,
                    &tree.nodes,
                );
                if screenshot.is_none() {
                    crate::fast_path_guard::record_window(
                        &self.state.guard_store,
                        session_id.as_deref(),
                        pid,
                        window_id,
                    );
                }
            }
        }
        // The capture registry holds PNG captures only; a JPEG read mints none.
        let capture_id = match (snapshot_id, screenshot.as_ref().filter(|_| !jpeg)) {
            (Some(_), Some((png, _, width, height, native_width, native_height, _, _, _))) => {
                match self.state.capture_bindings.publish_window(
                    &args,
                    pid,
                    window_id,
                    png.clone(),
                    (*width, *height),
                    (*native_width, *native_height),
                ) {
                    Ok(capture_id) => Some(capture_id),
                    Err(error) => return error,
                }
            }
            _ => None,
        };
        // Populate the bounded LRU native backing-scale frame cache so
        // `zoom(cached_zoom: true)` can crop sub-regions with zero OS captures.
        if !display_only {
            if let Some((_, _, w, h, orig_w, orig_h, bounds, scale, Some(pixels))) =
                screenshot.as_ref()
            {
                cua_driver_core::frame_cache::global().insert(
                    cua_driver_core::frame_cache::CachedBackingFrame {
                        session_id: session_id.clone(),
                        pid,
                        window_id: u64::from(window_id),
                        source_snapshot_id: snapshot_id
                            .map(cua_driver_core::element_token::format_snapshot_id),
                        native_width: *orig_w,
                        native_height: *orig_h,
                        delivered_width: *w,
                        delivered_height: *h,
                        window_bounds: [bounds.x, bounds.y, bounds.width, bounds.height],
                        dpi_scale: *scale,
                        pixels: pixels.clone(),
                    },
                );
            }
        }
        // Pixel actions read this window's frame from the last published
        // screenshot, PNG or JPEG: a JPEG read delivered at a new backing
        // scale must not leave an older capture's scale in place.
        if let Some((bounds, native)) = published_read_frame(
            snapshot_id.is_some(),
            screenshot
                .as_ref()
                .map(|(_, _, _, _, native_width, native_height, bounds, _, _)| {
                    (bounds, (*native_width, *native_height))
                }),
        ) {
            super::px_frame::remember_published_frame(window_id, pid, bounds.clone(), native);
        }

        // Build the structured `elements` array — one entry per actionable
        // node, matching the order (and indices) of the markdown rendering.
        // This is the preferred consumption path; `tree_markdown` is kept
        // alongside for back-compat with existing text-parsing callers
        // (Hermes' regex parser, Codex, Claude Code) and is signalled as
        // preferred-for-back-compat-only via the `_note` field below.
        let elements_json: Vec<serde_json::Value> = match (snapshot_id, tree_result.as_ref()) {
            (Some(sid), Some(r)) => build_elements_array_with_token(&r.nodes, Some(sid)),
            (None, Some(r)) if scope_matched && observation_only => {
                build_observation_elements_array(&r.nodes)
            }
            (None, Some(r)) if scope_matched => build_elements_array_with_token(&r.nodes, None),
            _ => Vec::new(),
        };
        let elements_json = cua_driver_core::element_query::project_elements_for_query(
            elements_json,
            query.as_deref(),
            &tree_md,
        );
        // Screenshot pixels of the delivered capture: window origin in screen
        // points, delivered pixels per point (backing scale x downsizing).
        let mut elements_json = match (screenshot_frame.as_ref(), screenshot_dims) {
            (Some((bounds, _)), Some((width, _))) if bounds.width > 0.0 => {
                cua_driver_core::element_frame::with_screenshot_frames(
                    elements_json,
                    (bounds.x, bounds.y),
                    f64::from(width) / bounds.width,
                )
            }
            _ => elements_json,
        };
        if let Some(sig) = current_sig {
            if !observation_only && snapshot_id.is_some() {
                record_window_signature(session_id.as_deref(), sig);
            }
        }
        apply_selection_observation(&mut elements_json, &selection_observation);
        if let Some(tree) = tree_result.as_ref() {
            annotate_truncated_container_pagination(&mut elements_json, &tree.offscreen_rows);
        }
        let filtered_element_count = elements_json.len();
        let elements_complete = elements_complete(tree_result.as_ref(), scope_matched, verify_read);

        let mut structured = tree_output_fields(
            window_id,
            pid,
            element_count,
            filtered_element_count,
            elements_complete,
            tree_md,
            elements_json,
            query.is_some(),
            tree_result.as_ref(),
            snapshot_id,
            requested_pid,
            external_panel,
        );
        if let Some(label) = &process_instance {
            structured["process_instance"] = serde_json::json!(label);
        }
        if scope_matched {
            if let Some(r) = tree_result.as_ref() {
                cua_driver_core::element_query::publish_observations(
                    &mut structured,
                    if observation_only {
                        Vec::new()
                    } else {
                        build_observations(&r.nodes)
                    },
                    query.as_deref(),
                );
            }
        }
        // Surface 6: an opaque snapshot identifier consumers can log
        // alongside the per-element tokens for debug correlation. Same value
        // embedded in every `element_token` emitted in `elements[]` above.
        // Additive — old consumers ignore it. Absent when no snapshot was
        // registered (unresolved window scope).
        let invalidated: Vec<String> = removed
            .into_iter()
            .chain(replaced.into_iter().flatten())
            .map(cua_driver_core::element_token::format_snapshot_id)
            .collect();
        if !invalidated.is_empty() {
            content.push(Content::text(format!(
                "Invalidated snapshots {}: their element_tokens are stale.",
                invalidated.join(", ")
            )));
            structured["invalidated_snapshot_ids"] = serde_json::json!(invalidated);
        }
        if let Some(capture_id) = capture_id {
            structured["capture_id"] = serde_json::json!(capture_id);
        }
        // Set only when the window scope is unresolved (issue #4039).
        if let Some(summary) = tree_result
            .as_ref()
            .and_then(|result| result.ax_enumeration.as_ref())
        {
            structured["ax_enumeration"] = serde_json::json!({
                "children_count": summary.children_count,
                "windows_count": summary.windows_count,
                "union_count": summary.union_count,
                "ax_window_count": summary.ax_window_count,
                "mapped_window_count": summary.mapped_window_count,
            });
        }
        if let Some(id) = refreshed {
            let sid = cua_driver_core::element_token::format_snapshot_id(id);
            if !want_tree {
                content.push(Content::text(format!(
                    "Screenshot only: snapshot {sid} keeps its rows, and its element_tokens \
                     ({sid}:N) stay valid."
                )));
                structured["screenshot_refreshed_snapshot"] = serde_json::json!(true);
            }
            if snapshot_reused {
                structured["snapshot_reused"] = serde_json::json!(true);
            }
        }
        // Best-effort-background ladder, rung (2). Both rungs point the agent at
        // the same next move: an empty AX tree means element_index has nothing
        // to bind to, so the deliberate action is an element px action — read
        // the screenshot already in this response and click by pixel (x,y).
        // macOS can pixel-target in the background, so the recommendation is
        // `px`, not `foreground`.
        let app_lookup_timed_out = tree_result
            .as_ref()
            .is_some_and(|r| r.walk.reason() == Some("app_lookup_timeout"));
        let degradation = degradation_for(
            tree_result.is_some(),
            element_count,
            window_scope.as_ref(),
            app_lookup_timed_out,
        );
        let degradation = explain_locked_screen(
            degradation,
            !matches!(degradation, Degradation::None) && crate::session::screen_locked(),
        );
        match degradation {
            Degradation::None => {}
            Degradation::ScreenLocked => {
                structured["degraded"] = serde_json::json!(true);
                structured["degraded_reason"] = serde_json::json!(format!(
                    "screen_locked: window_id {window_id} has no accessibility tree because {}.",
                    cua_driver_core::background_input::SCREEN_LOCKED_HINT
                ));
                structured["escalation"] = serde_json::json!({
                    "recommended": "wait_for_unlock",
                    "reason": "observation-only while the screen is locked: no delivery \
                               mode can reach the app, and foreground input would go to \
                               the lock screen. Re-snapshot after the Mac is woken and \
                               unlocked."
                });
            }
            Degradation::AxTreeEmpty => {
                structured["degraded"] = serde_json::json!(true);
                structured["degraded_reason"] = serde_json::json!(
                    "ax_tree_empty: the AX walk returned no actionable elements. The \
                     window may be a non-AX surface (canvas/WebGL/custom-drawn) or its \
                     accessibility tree was not ready (Chromium/Electron require an \
                     AX-enable + settle). Do not treat element data as authoritative — \
                     re-snapshot if the app just launched, otherwise switch to the \
                     visual path."
                );
                structured["escalation"] = serde_json::json!({
                    "recommended": "px",
                    "reason": "non-AX surface — act by pixel (x,y) off the screenshot \
                               in this response (an element px action)."
                });
            }
            Degradation::AxAppLaunching => {
                structured["degraded"] = serde_json::json!(true);
                structured["degraded_reason"] = serde_json::json!(format!(
                    "ax_app_launching: window_id {window_id} exists and is owned by pid \
                     {pid}, but that app has not finished launching and did not answer \
                     accessibility within the {timeout_ms} ms timeout_ms budget. The tree is \
                     returned EMPTY because the window's accessibility surface is not \
                     available yet."
                ));
                structured["escalation"] = serde_json::json!({
                    "recommended": "foreground",
                    "reason": "observation-only until the app finishes launching: re-snapshot \
                               in a moment or with a larger timeout_ms. Background input \
                               (including px) is refused while the window's AX surface is \
                               unresolved; act with delivery_mode:\"foreground\" only if \
                               you cannot wait."
                });
            }
            Degradation::AxWindowUnresolved {
                ax_window_count,
                ax_windows_error,
            } => {
                structured["degraded"] = serde_json::json!(true);
                structured["degraded_reason"] = serde_json::json!(ax_window_unresolved_reason(
                    window_id,
                    pid,
                    ax_window_count,
                    ax_windows_error,
                ));
                structured["escalation"] = serde_json::json!({
                    "recommended": "foreground",
                    "reason": "observation-only: the screenshot in this response IS the \
                               requested window, but background input (including px) is \
                               refused while its AX surface is unresolved — events could \
                               reach a same-process sibling window. Re-snapshot after the \
                               app settles, or act with delivery_mode:\"foreground\"."
                });
            }
            Degradation::SheetOfWindow { parent_window_id } => {
                structured["degraded"] = serde_json::json!(true);
                structured["degraded_reason"] = serde_json::json!(format!(
                    "window_is_sheet: window_id {window_id} is a sheet (such as a Save \
                     sheet) attached to window {parent_window_id}. Its controls belong to \
                     that window: read window {parent_window_id}, whose tree includes the \
                     sheet, and act on the sheet's rows with window_id {parent_window_id}."
                ));
                structured["sheet_of_window_id"] = serde_json::json!(parent_window_id);
                structured["next_call"] = serde_json::json!({
                    "tool": "get_window_state",
                    "arguments": {"pid": pid, "window_id": parent_window_id},
                });
            }
        }
        // Additive read-only `background_input` capability section (macOS
        // background input v1): the same fresh facts that gate every
        // background mutation, reported per route so an agent can choose
        // before acting. Every action still revalidates — this is advisory,
        // not a promise. Old consumers ignore the extra field.
        // A display-only frame cannot ground input, so skip the input probe:
        // previews poll several times a second.
        if !display_only {
            let capture_available = screenshot_dims.is_some();
            let prefetched = prefetched_facts;
            let report = latency::spawn_blocking(move || {
                let facts = prefetched.unwrap_or_else(|| {
                    crate::ax::exact_target::gather_background_facts(pid, window_id, None)
                });
                cua_driver_core::background_input::background_input_capability_report(
                    cua_driver_core::background_input::ExactWindowTarget { pid, window_id },
                    &facts,
                    super::window_keyboard_action(
                        cua_driver_core::background_input::BackgroundAction::GenericKey,
                    ),
                    Some(capture_available),
                )
            })
            .await;
            if let Ok(report) = report {
                structured["background_input"] = report;
            }
        }
        if let Some(ref cq) = caret_query {
            let visible_clip = screenshot_frame.as_ref().map(|(bounds, _)| {
                crate::ax::text_geometry::TextRect {
                    x: bounds.x,
                    y: bounds.y,
                    width: bounds.width,
                    height: bounds.height,
                }
            });
            let (win_origin, px_per_pt) = match (screenshot_frame.as_ref(), screenshot_dims) {
                (Some((bounds, _)), Some((width, _))) if bounds.width > 0.0 => {
                    ((bounds.x, bounds.y), f64::from(width) / bounds.width)
                }
                (Some((bounds, scale)), None) if *scale > 0.0 => ((bounds.x, bounds.y), *scale),
                _ => ((0.0, 0.0), 1.0),
            };
            let resolved_element = resolve_caret_target_element(
                &self.state.snapshots,
                pid,
                window_id,
                session_id.as_deref(),
                snapshot_id,
                cq,
            );
            if let Some(retained) = resolved_element {
                let cq_clone = cq.clone();
                let geom = latency::spawn_blocking(move || {
                    let ptr = retained.as_ptr();
                    if ptr == 0 {
                        return Err(crate::ax::text_geometry::TextGeometryError::NoValue);
                    }
                    let source = unsafe {
                        crate::ax::text_geometry::NativeAxTextGeometry::new(
                            ptr as crate::ax::bindings::AXUIElementRef,
                        )
                    };
                    evaluate_caret_query(&source, &cq_clone, visible_clip, win_origin, px_per_pt)
                })
                .await;
                if let Ok(Ok(geometry)) = geom {
                    structured["caret_geometry"] =
                        serde_json::to_value(&geometry).unwrap_or(Value::Null);
                }
            }
        }
        apply_screenshot_dimensions(&mut structured, screenshot_dims, encoding.mime_type());
        if let Some((bounds, scale)) = screenshot_frame {
            structured["window_bounds"] = serde_json::json!({
                "x": bounds.x,
                "y": bounds.y,
                "width": bounds.width,
                "height": bounds.height
            });
            structured["screenshot_scale"] = serde_json::json!(scale);
            structured["screenshot_frame_valid"] = serde_json::json!(true);
        }
        if let Some(error) = screenshot_frame_error {
            structured["screenshot_frame_valid"] = serde_json::json!(false);
            structured["screenshot_error"] = super::px_frame::error_structured(&error);
        }
        if let Some(ref fp) = screenshot_file_path {
            structured["screenshot_file_path"] = serde_json::json!(fp);
        }
        // Window identity metadata (additive): the owning app and the window's
        // title for the requested window_id. A cheap WindowServer lookup that
        // names the surface even on the capture-only path, where no AX tree is
        // present to identify it. Omitted per-field when WindowServer reports an
        // empty string.
        if let Some(info) = crate::windows::describe_window(window_id) {
            if !info.app_name.is_empty() {
                structured["app_name"] = serde_json::json!(info.app_name);
            }
            if !info.title.is_empty() {
                structured["window_title"] = serde_json::json!(info.title);
            }
        }
        let on_current_space = crate::windows::window_on_current_space_by_id(window_id);
        if on_current_space == Some(false) {
            structured["on_current_space"] = serde_json::json!(false);
        }
        let chromium = chromium_browser_window(pid);
        // The framework scan reads the app bundle from disk, which can sit on a
        // slow volume: run it off the async worker, and drop the note when it
        // does not finish within the request's `timeout_ms`.
        let own_renderer = on_current_space == Some(false)
            && !chromium
            && matches!(
                tokio::time::timeout(
                    std::time::Duration::from_millis(timeout_ms),
                    tokio::task::spawn_blocking(move || own_renderer_app(pid)),
                )
                .await,
                Ok(Ok(true))
            );
        if let Some(note) = off_space_staleness_note(on_current_space, chromium, own_renderer) {
            structured["off_space_staleness"] = serde_json::json!(note);
            content.push(Content::text(note));
        }
        cua_driver_core::window_inspection::mark_browser_chrome_capture_coverage(
            &mut structured,
            chromium.then_some(
                cua_driver_core::window_inspection::BrowserChromeCaptureCoverage::MayBeIncomplete,
            ),
        );
        if display_only {
            cua_driver_core::window_state_view::mark_display_only(&mut structured);
        }
        if !observation_only {
            let focus_probe = || focused_element_description(pid, tree_result.as_ref());
            cua_driver_core::window_state_view::apply(
                &view,
                &cua_driver_core::window_state_view::ViewContext {
                    session: session_id.as_deref(),
                    pid: i64::from(pid),
                    window_id: u64::from(window_id),
                    key: cua_driver_core::window_state_view::ViewKey {
                        query: query.clone(),
                        max_elements,
                        max_depth: Some(max_depth),
                    },
                    focus_probe: Some(&focus_probe),
                },
                &mut content,
                &mut structured,
            );
            if want_tree {
                if let (Some(sid), Some(tree)) = (snapshot_id, tree_result.as_ref()) {
                    let snapshot_complete = scope_matched
                        && !tree.truncated
                        && !tree.nodes_skipped
                        && !tree.depth_truncated;
                    let scope_key = cua_driver_core::tree_diff::BaselineScopeKey {
                        session_id: session_id.clone(),
                        pid: i64::from(pid),
                        window_id: u64::from(window_id),
                        root_element_token: root_element_token.clone(),
                        query: query.clone(),
                        compact_tree,
                        generation: 0,
                    };
                    apply_stateful_tree_diff(
                        cua_driver_core::tree_diff::global(),
                        diff_from_snapshot_id.as_deref(),
                        &cua_driver_core::element_token::format_snapshot_id(sid),
                        scope_key,
                        &tree.tree_markdown,
                        snapshot_complete,
                        &mut content,
                        &mut structured,
                    );
                }
            }
        }
        ToolResult {
            content,
            is_error: None,
            structured_content: Some(structured),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct CaretQuerySpec {
    element_index: Option<usize>,
    element_token: Option<String>,
    char_index: Option<usize>,
    char_length: usize,
    point: Option<(f64, f64)>,
}

fn parse_caret_query(value: Option<&Value>) -> Result<Option<CaretQuerySpec>, String> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(obj) = value.as_object() else {
        return Err("caret_query must be an object".to_owned());
    };
    let element_index = match obj.get("element_index") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| "caret_query.element_index must be a non-negative integer".to_owned())?,
        ),
    };
    let element_token = match obj.get("element_token") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Some(_) => return Err("caret_query.element_token must be a non-empty string".to_owned()),
    };
    if element_index.is_none() && element_token.is_none() {
        return Err("caret_query requires element_index or element_token".to_owned());
    }
    let char_index = match obj.get("char_index") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| "caret_query.char_index must be a non-negative integer".to_owned())?,
        ),
    };
    let char_length = match obj.get("char_length") {
        None | Some(Value::Null) => 1,
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| "caret_query.char_length must be a non-negative integer".to_owned())?,
    };
    let point = match (obj.get("x"), obj.get("y")) {
        (None | Some(Value::Null), None | Some(Value::Null)) => None,
        (Some(xv), Some(yv)) => {
            let x = xv
                .as_f64()
                .filter(|v| v.is_finite())
                .ok_or_else(|| "caret_query.x must be a finite number".to_owned())?;
            let y = yv
                .as_f64()
                .filter(|v| v.is_finite())
                .ok_or_else(|| "caret_query.y must be a finite number".to_owned())?;
            Some((x, y))
        }
        _ => return Err("caret_query requires both x and y when querying by position".to_owned()),
    };
    if char_index.is_none() && point.is_none() {
        return Err("caret_query requires char_index or (x, y)".to_owned());
    }
    Ok(Some(CaretQuerySpec {
        element_index,
        element_token,
        char_index,
        char_length,
        point,
    }))
}

fn resolve_caret_target_element(
    snapshots: &crate::ax::Snapshots,
    pid: i32,
    window_id: u32,
    session_id: Option<&str>,
    current_snapshot_id: Option<u32>,
    query: &CaretQuerySpec,
) -> Option<crate::ax::snapshot::RetainedElement> {
    let token = query.element_token.clone().or_else(|| {
        let sid = current_snapshot_id?;
        let idx = query.element_index?;
        Some(cua_driver_core::element_token::token_for(sid, idx))
    })?;
    let mut lookup = serde_json::json!({
        "window_id": u64::from(window_id),
        "element_token": token,
    });
    if let Some(sid) = session_id {
        lookup["_session_id"] = serde_json::json!(sid);
    }
    match snapshots.resolve(pid, &lookup).ok()? {
        cua_driver_core::element_token::ResolvedElement::Element { element, .. } => Some(element),
        cua_driver_core::element_token::ResolvedElement::None => None,
    }
}

fn evaluate_caret_query<S: crate::ax::text_geometry::TextGeometrySource>(
    source: &S,
    query: &CaretQuerySpec,
    visible_clip: Option<crate::ax::text_geometry::TextRect>,
    window_origin: (f64, f64),
    screenshot_scale: f64,
) -> Result<
    crate::ax::text_geometry::CaretGeometryResult,
    crate::ax::text_geometry::TextGeometryError,
> {
    if let Some((x, y)) = query.point {
        crate::ax::text_geometry::resolve_position_geometry(
            source,
            x,
            y,
            visible_clip,
            window_origin,
            screenshot_scale,
        )
    } else {
        crate::ax::text_geometry::resolve_range_geometry(
            source,
            query.char_index.unwrap_or(0),
            query.char_length,
            visible_clip,
            window_origin,
            screenshot_scale,
        )
    }
}

/// Parse and bound `settle_before_read_ms` (`0..=500 ms`).
fn parse_settle_before_read_ms(value: Option<&Value>) -> Result<u64, String> {
    match value {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Number(num)) => match num.as_u64() {
            Some(ms) => Ok(ms.min(crate::ax::settle::MAX_SETTLE_BEFORE_READ_MS)),
            None => Err("settle_before_read_ms must be a non-negative integer (0-500)".to_owned()),
        },
        Some(_) => Err("settle_before_read_ms must be a non-negative integer (0-500)".to_owned()),
    }
}

/// Whether an initial AX walk on a Chromium/Electron window warrants one
/// bounded `wake_chromium_web_content` retry.
fn should_retry_chromium_web_wake(
    tree: &crate::ax::tree::TreeWalkResult,
    chromium_target: bool,
) -> bool {
    chromium_target
        && !tree.truncated
        && tree.window_scope.as_ref().is_none_or(|s| s.is_matched())
        && (tree.nodes.is_empty()
            || crate::ax::tree::has_empty_web_area(&tree.nodes)
            || !tree.nodes.iter().any(|n| n.role == "AXWebArea"))
}

/// Apply stateful post-redaction tree diffing (or record a full baseline) onto
/// `structured` and `content`.
#[allow(clippy::too_many_arguments)]
fn apply_stateful_tree_diff(
    store: &cua_driver_core::tree_diff::SnapshotBaselineStore,
    diff_from_snapshot_id: Option<&str>,
    snapshot_id: &str,
    scope: cua_driver_core::tree_diff::BaselineScopeKey,
    post_redaction_markdown: &str,
    snapshot_complete: bool,
    content: &mut [Content],
    structured: &mut Value,
) {
    use cua_driver_core::tree_diff::TreeDiffOutcome;
    let Some(base_id) = diff_from_snapshot_id else {
        store.record_full_snapshot(snapshot_id, scope, post_redaction_markdown, snapshot_complete);
        return;
    };
    match store.diff_and_advance(
        base_id,
        snapshot_id,
        scope,
        post_redaction_markdown,
        snapshot_complete,
    ) {
        TreeDiffOutcome::Diff(payload) => {
            structured["diff_base_snapshot_id"] = serde_json::json!(payload.base_snapshot_id);
            structured["diff"] = serde_json::to_value(&payload).unwrap_or(Value::Null);
            if let Some(Content::Text { text, .. }) = content.first_mut() {
                if let Some((header, _)) = text.split_once("\n\n") {
                    *text = format!("{header}\n\n{}", payload.rendered);
                }
            }
        }
        TreeDiffOutcome::Fallback {
            base_snapshot_id,
            reason,
        } => {
            structured["diff_base_snapshot_id"] = serde_json::json!(base_snapshot_id);
            structured["diff_fallback_reason"] = serde_json::json!(reason.as_str());
        }
    }
}

/// Describe the app's focused UI element as `[N] Role "title"` when it is one
/// of the indexed rows of this walk. Called only for a `since` read that found
/// no change.
fn focused_element_description(
    pid: i32,
    tree: Option<&crate::ax::tree::TreeWalkResult>,
) -> Option<String> {
    use crate::ax::bindings::{copy_element_attr, AXUIElementCreateApplication};
    use core_foundation::base::{CFEqual, CFRelease, CFTypeRef};
    let tree = tree?;
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        let focused = copy_element_attr(app, "AXFocusedUIElement");
        CFRelease(app as CFTypeRef);
        let focused = focused?;
        let found = tree.nodes.iter().find(|node| {
            node.element_index.is_some()
                && node.element_ptr != 0
                && CFEqual(node.element_ptr as CFTypeRef, focused as CFTypeRef) != 0
        });
        let described = found.map(|node| {
            let label = node
                .title
                .as_deref()
                .or(node.description.as_deref())
                .or(node.identifier.as_deref());
            match label {
                Some(label) => format!(
                    "[{}] {} \"{label}\"",
                    node.element_index.unwrap_or_default(),
                    node.role
                ),
                None => format!("[{}] {}", node.element_index.unwrap_or_default(), node.role),
            }
        });
        CFRelease(focused as CFTypeRef);
        described
    }
}

/// Turn an unresolvable window scope into a structured refusal, or `None` when
/// the scope is one the caller can still be served (issue #2237).
///
/// Refusing is the point: the pre-fix behaviour returned the app's menu bar
/// under the requested `window_id`, which reads as a healthy snapshot and gets
/// clicked by `element_index`. Both refusals name the exact retry, matching the
/// remedy-in-the-refusal shape the rest of the driver uses.
///
/// The owner pid is REPORTED, not followed: `snapshots`, the element-token
/// registry and snapshot-owned screenshot transform are keyed on the caller-supplied pid, so
/// walking under `owner_pid` while echoing the requested pid would hand back
/// indices the caller replays against the wrong key. One retry with the named
/// pid is correct and cheap.
fn window_scope_refusal(
    pid: i32,
    window_id: u32,
    scope: &crate::ax::WindowScope,
) -> Option<ToolResult> {
    use crate::ax::WindowScope;
    match scope {
        // Resolved, or resolvable-as-degraded — the caller gets a response.
        WindowScope::Matched
        | WindowScope::AxUnresolved { .. }
        | WindowScope::SheetOfWindow { .. } => None,
        WindowScope::NotFound => Some(
            ToolResult::error(format!(
                "window_id {window_id} is not a live window (closed, or the id is stale). \
                 Refusing to return an accessibility tree, because the elements reachable \
                 under pid {pid} belong to other surfaces — not to the window you asked \
                 for. Call list_windows for current window_ids."
            ))
            .with_structured(serde_json::json!({
                "code": "window_id_not_found",
                "pid": pid,
                "window_id": window_id,
                "suggestion": "call list_windows for current window_ids; the window may have closed"
            })),
        ),
        WindowScope::OwnerPidMismatch {
            owner_pid,
            owner_app_name,
        } => Some(
            ToolResult::error(format!(
                "window_id {window_id} is owned by pid {owner_pid} (\"{owner_app_name}\"), \
                 not pid {pid}. macOS hosts a sandboxed app's Open/Save panel \
                 out-of-process, so the panel's CGWindowID belongs to the panel service \
                 rather than the app that opened it. Refusing to return pid {pid}'s \
                 accessibility tree for it. Re-call get_window_state with pid={owner_pid} \
                 and the same window_id."
            ))
            .with_structured(serde_json::json!({
                "code": "window_owner_pid_mismatch",
                "pid": pid,
                "window_id": window_id,
                "owner_pid": owner_pid,
                "owner_app_name": owner_app_name,
                "suggestion": format!(
                    "window_id {window_id} is owned by pid {owner_pid}, not pid {pid} \
                     (macOS hosts sandboxed Open/Save panels out-of-process). Re-call \
                     get_window_state with pid={owner_pid} and the same window_id."
                )
            })),
        ),
    }
}

/// Which degradation rung a snapshot lands on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Degradation {
    /// Clean snapshot — no `degraded` field is emitted.
    None,
    /// A walk ran and produced no actionable elements.
    AxTreeEmpty,
    /// The requested window is live and owned by this pid, but no AXWindow
    /// claims its CGWindowID, so the walk deliberately covered nothing.
    AxWindowUnresolved {
        ax_window_count: usize,
        ax_windows_error: Option<crate::ax::bindings::AXError>,
    },
    /// The window scope is unresolved because the app is still launching and
    /// did not answer accessibility within the caller's budget.
    AxAppLaunching,
    /// The session's screen is locked (screen saver, display sleep or a
    /// lock). macOS then reports no AXWindows for any app, so an empty or
    /// unresolved tree has this cause rather than the app's own state.
    ScreenLocked,
    /// The requested window is a sheet attached to `parent_window_id`; its
    /// controls are read and acted on through that window.
    SheetOfWindow { parent_window_id: u32 },
}

/// Name the locked screen as the cause of an empty or unresolved tree.
/// `locked` is only probed when the walk already degraded.
fn explain_locked_screen(degradation: Degradation, locked: bool) -> Degradation {
    if locked && degradation != Degradation::None {
        Degradation::ScreenLocked
    } else {
        degradation
    }
}

/// Decide the degradation rung. Pure: `walk_attempted` is false in the
/// screenshot-only path (an empty tree is expected there, not degraded), and
/// the unresolved-scope rung outranks the generic empty-tree rung because it
/// explains *why* the tree is empty.
fn degradation_for(
    walk_attempted: bool,
    element_count: usize,
    scope: Option<&crate::ax::WindowScope>,
    app_lookup_timed_out: bool,
) -> Degradation {
    if !walk_attempted {
        return Degradation::None;
    }
    if let Some(crate::ax::WindowScope::AxUnresolved {
        ax_window_count,
        ax_windows_error,
    }) = scope
    {
        if app_lookup_timed_out {
            return Degradation::AxAppLaunching;
        }
        return Degradation::AxWindowUnresolved {
            ax_window_count: *ax_window_count,
            ax_windows_error: *ax_windows_error,
        };
    }
    if let Some(crate::ax::WindowScope::SheetOfWindow { parent_window_id }) = scope {
        return Degradation::SheetOfWindow {
            parent_window_id: *parent_window_id,
        };
    }
    if element_count == 0 {
        return Degradation::AxTreeEmpty;
    }
    Degradation::None
}

fn ax_window_unresolved_reason(
    window_id: u32,
    pid: i32,
    ax_window_count: usize,
    ax_windows_error: Option<crate::ax::bindings::AXError>,
) -> String {
    let evidence = match ax_windows_error {
        Some(error) => format!(
            "reading that pid's AXWindows failed with AXError {error} ({})",
            crate::ax::bindings::ax_error_name(error)
        ),
        None => format!(
            "none of the {ax_window_count} AXWindow element(s) under that pid reports this \
             CGWindowID"
        ),
    };
    format!(
        "ax_window_unresolved: window_id {window_id} exists and is owned by pid {pid}, but \
         {evidence}. The tree is returned EMPTY on purpose: the accessibility elements \
         reachable under this pid belong to other surfaces (the menu bar, other windows), \
         not to the requested window, so presenting them would misground the next action."
    )
}

/// Render the actionable nodes from the AX walk into the
/// `structuredContent.elements` array shape described on the tool: one entry
/// per node with an `element_index`, carrying role, label (built from
/// title/description/value/identifier), frame, parent_index, depth, and —
/// Surface 6 — an opaque `element_token` for the same row.
///
/// Order matches the markdown rendering exactly (DFS, same indices). Only
/// nodes that received an `element_index` (i.e. are addressable via
/// click(element_index=N)) appear — non-actionable display-only rows are
/// omitted to match the contract on the tool description.
pub(crate) fn build_elements_array_with_token(
    nodes: &[crate::ax::tree::AXNode],
    snapshot_id: Option<u32>,
) -> Vec<serde_json::Value> {
    nodes
        .iter()
        .enumerate()
        .filter_map(|(index, node)| {
            node.element_index?;
            Some(element_entry(
                node,
                snapshot_id,
                inherited_row_label(nodes, index),
            ))
        })
        .collect()
}

/// Full node projection used by GOAT's internal verification reads.
pub(crate) fn build_observation_elements_array(
    nodes: &[crate::ax::tree::AXNode],
) -> Vec<serde_json::Value> {
    nodes
        .iter()
        .enumerate()
        .map(|(index, node)| element_entry(node, None, inherited_row_label(nodes, index)))
        .collect()
}

/// The walk's display-only rows (static text, labels, read-only values) as
/// `observations`, in DFS order. They carry no `element_index` or
/// `element_token` because no action can target them; they let a caller and
/// `verify_state` read text only a display node holds, such as Calculator's
/// result (#2958) or a label-less AXStaticText whose content lives in AXValue
/// (#4526).
pub(crate) fn build_observations(
    nodes: &[crate::ax::tree::AXNode],
) -> Vec<cua_driver_contract::WindowObservation> {
    nodes
        .iter()
        .filter(|node| node.element_index.is_none())
        .filter_map(|node| {
            let value = node
                .value_state
                .clone()
                .or_else(|| node.value.clone())
                .filter(|value| !value.is_empty());
            let label = node
                .title
                .clone()
                .or_else(|| node.description.clone())
                .or_else(|| node.value.clone())
                .or_else(|| node.identifier.clone());
            // An unindexed window or sheet row is kept in the tree for
            // structure; with no text it has nothing to observe.
            (label.is_some() || value.is_some()).then(|| cua_driver_contract::WindowObservation {
                role: node.role.clone(),
                depth: node.depth as u32,
                label,
                value,
                frame: node
                    .frame
                    .map(|[x, y, w, h]| cua_driver_contract::ElementFrame { x, y, w, h }),
                parent_index: node.parent_element_index.map(|index| index as u64),
                in_web_content: node.in_web_content.then_some(true),
            })
        })
        .collect()
}

/// Whether `elements` lists every node the walk of the requested window
/// visited, so a selector that matches none of them names nothing in the
/// window. Only `verify_state`'s exhaustive read can say so: an ordinary read
/// collapses layout containers, drops unlabelled rows and folds text rows,
/// and its public array lists only the addressable rows.
/// Whether a read walks the accessibility tree. A screenshot request
/// (`include_accessibility_tree:false`) captures the window only: no walk, no
/// rows, and the window's current snapshot keeps its tokens.
fn wants_tree(args: &Value) -> bool {
    args.get("include_accessibility_tree")
        .and_then(|v| v.as_bool())
        != Some(false)
}

fn response_content(
    window_id: u32,
    pid: i32,
    tree: Option<&crate::ax::tree::TreeWalkResult>,
    screenshot: Option<(&[u8], bool, u32, u32)>,
    jpeg: bool,
) -> Vec<Content> {
    let mut content = Vec::new();
    if let Some((bytes, has_file, width, height)) = screenshot {
        if !has_file {
            use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
            content.push(if jpeg {
                Content::image_jpeg(BASE64.encode(bytes))
            } else {
                Content::image_png(BASE64.encode(bytes))
            });
        }
        let element_count = tree.map_or(0, |result| {
            result
                .nodes
                .iter()
                .filter(|node| node.element_index.is_some())
                .count()
        });
        let summary = if let Some(result) = tree {
            format!("window_id={window_id} pid={pid} size={width}x{height} elements={element_count}\n\n{}", result.tree_markdown)
        } else {
            format!("window_id={window_id} pid={pid} size={width}x{height}")
        };
        content.push(Content::text(summary));
    } else if let Some(result) = tree {
        let element_count = result
            .nodes
            .iter()
            .filter(|node| node.element_index.is_some())
            .count();
        content.push(Content::text(format!(
            "window_id={window_id} pid={pid} elements={element_count}\n\n{}",
            result.tree_markdown
        )));
    }
    content
}

fn apply_screenshot_dimensions(
    structured: &mut Value,
    dimensions: Option<(u32, u32)>,
    mime_type: &str,
) {
    if let Some((width, height)) = dimensions {
        structured["screenshot_width"] = serde_json::json!(width);
        structured["screenshot_height"] = serde_json::json!(height);
        structured["screenshot_mime_type"] = serde_json::json!(mime_type);
    }
}

#[allow(clippy::too_many_arguments)]
fn tree_output_fields(
    window_id: u32,
    pid: i32,
    element_count: usize,
    filtered_element_count: usize,
    elements_complete: bool,
    tree_md: String,
    elements_json: Vec<Value>,
    queried: bool,
    tree: Option<&crate::ax::tree::TreeWalkResult>,
    snapshot_id: Option<u32>,
    requested_pid: i32,
    external_panel: Option<PanelAttestation>,
) -> Value {
    let mut structured = serde_json::json!({
        "window_id": window_id,
        "pid": pid,
        "element_count": element_count,
        "total_element_count": element_count,
        "returned_element_count": filtered_element_count,
        "elements_complete": elements_complete,
        "tree_markdown": tree_md,
        "elements": elements_json,
        "_note": "Prefer `elements` — `tree_markdown` will continue to work \
            but new fields will only be added to the structured side. \
            Issue #22865: use `max_elements` / `max_depth` to bound the \
            AX walk on apps with very large trees."
    });
    if let Some(attestation) = external_panel {
        structured["requested_pid"] = serde_json::json!(requested_pid);
        structured["ax_pid"] = serde_json::json!(attestation.owner_pid);
        structured["external_panel_service"] = serde_json::json!(OPEN_SAVE_PANEL_SERVICE);
    }
    if queried {
        structured["filtered_element_count"] = serde_json::json!(filtered_element_count);
    }
    if let Some(tree) = tree {
        let returned_indices: std::collections::HashSet<u64> = structured["elements"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|element| element.get("element_index").and_then(Value::as_u64))
            .collect();
        let mut owners = std::collections::HashMap::new();
        let mut ambiguous = std::collections::HashSet::new();
        for node in &tree.nodes {
            let Some(index) = node.element_index.map(|index| index as u64) else {
                continue;
            };
            if node.element_ptr == 0 || !returned_indices.contains(&index) {
                continue;
            }
            let owner = node.element_ptr as u64;
            if owners
                .insert(owner, index)
                .is_some_and(|previous| previous != index)
            {
                ambiguous.insert(owner);
            }
        }
        for owner in ambiguous {
            owners.remove(&owner);
        }
        tree.walk.apply_with_owner_mapping(&mut structured, &owners);
        apply_offscreen_rows(&mut structured, &tree.offscreen_rows);
        let redaction = summarize_tree_redactions(&tree.nodes);
        if !redaction.is_empty() {
            structured["redaction"] = serde_json::json!(redaction);
        }
    } else {
        structured["observation_complete"] = serde_json::json!(false);
        structured["observation_incomplete_reasons"] = serde_json::json!([
            {"kind": "unknown", "detail": "not_asserted"}
        ]);
    }
    if let Some(sid) = snapshot_id {
        structured["snapshot_id"] =
            serde_json::json!(cua_driver_core::element_token::format_snapshot_id(sid));
    }
    structured
}

/// Collect a deduplicated, value-free [`RedactionSummary`] across redacted
/// nodes in a macOS AX walk. Never inspects or retains raw secret text.
fn summarize_tree_redactions(
    nodes: &[crate::ax::tree::AXNode],
) -> cua_driver_core::snapshot_compaction::RedactionSummary {
    use cua_driver_core::snapshot_compaction::{
        classify_secure_field_rule, FieldSecurityMeta, RedactionSummary, REDACTED_VALUE,
        REDACTION_RULE_SECURE_FIELD,
    };

    let mut summary = RedactionSummary::default();
    for node in nodes {
        let was_redacted = node.value.as_deref() == Some(REDACTED_VALUE)
            || node.value_state.as_deref() == Some(REDACTED_VALUE);
        if !was_redacted {
            continue;
        }
        let meta = FieldSecurityMeta {
            role: &node.role,
            subrole: node.subrole.as_deref(),
            title: node.title.as_deref(),
            description: node.description.as_deref(),
            placeholder: node.placeholder.as_deref(),
            identifier: node.identifier.as_deref(),
            help: node.help.as_deref(),
            is_password_flag: false,
        };
        let rule = classify_secure_field_rule(&meta).unwrap_or(REDACTION_RULE_SECURE_FIELD);
        summary.record(rule);
    }
    summary
}

/// A read that left offscreen list rows unwalked says so: `partial_walk`, and
/// each skipped run's range among its collection's children, beside the
/// `(offscreen rows: N; ...)` line the tree text carries for it.
fn apply_offscreen_rows(
    structured: &mut serde_json::Value,
    runs: &[crate::ax::dense_rows::OffscreenRows],
) {
    if runs.is_empty() {
        return;
    }
    structured["partial_walk"] = serde_json::json!(true);
    structured["truncated_children"] = serde_json::json!(true);
    if let Some(first) = runs.first() {
        structured["next_child_offset"] = serde_json::json!(first.first_position);
    }
    structured["omitted_offscreen_rows"] = runs
        .iter()
        .map(|run| {
            serde_json::json!({
                "parent_index": run.parent_index,
                "first_position": run.first_position,
                "last_position": run.last_position,
                "count": run.count,
            })
        })
        .collect();
}

/// Annotate dense containers in `elements` whose children were truncated during
/// the walk with additive `truncated_children: true` and `next_child_offset`.
fn annotate_truncated_container_pagination(
    elements: &mut [Value],
    runs: &[crate::ax::dense_rows::OffscreenRows],
) {
    if runs.is_empty() {
        return;
    }
    let mut by_parent: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    for run in runs {
        let Some(parent_index) = run.parent_index else {
            continue;
        };
        by_parent
            .entry(parent_index)
            .and_modify(|existing| *existing = (*existing).min(run.first_position))
            .or_insert(run.first_position);
    }
    for entry in elements.iter_mut() {
        let Some(idx) = entry
            .get("element_index")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
        else {
            continue;
        };
        if let Some(&next_offset) = by_parent.get(&idx) {
            entry["truncated_children"] = serde_json::json!(true);
            entry["next_child_offset"] = serde_json::json!(next_offset);
        }
    }
}

fn parse_child_offset(value: Option<&Value>) -> Result<Option<u32>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(num)) => num
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .map(Some)
            .ok_or_else(|| "child_offset must be a non-negative 32-bit integer".to_owned()),
        Some(_) => Err("child_offset must be a non-negative 32-bit integer".to_owned()),
    }
}

fn pagination_refusal(code: &str, message: String) -> ToolResult {
    ToolResult::error(message.clone()).with_structured(serde_json::json!({
        "code": code,
        "message": message,
    }))
}

/// Validate pagination token + optional `snapshot_id` consistency before
/// resolving the retained container element from snapshot `S`.
fn validate_pagination_token_and_snapshot(
    root_element_token: Option<&str>,
    requested_snapshot_id: Option<&str>,
) -> Result<(String, u32), ToolResult> {
    let Some(token) = root_element_token.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(pagination_refusal(
            "invalid_element_token",
            "child_offset pagination requires root_element_token from the active snapshot.".into(),
        ));
    };
    let Some((token_sid, _elem_idx)) = cua_driver_core::element_token::parse_token(token) else {
        return Err(pagination_refusal(
            "invalid_element_token",
            format!("root_element_token `{token}` is not a valid snapshot-qualified token."),
        ));
    };
    let formatted_token_sid = cua_driver_core::element_token::format_snapshot_id(token_sid);
    if let Some(req_sid) = requested_snapshot_id {
        if req_sid != formatted_token_sid {
            return Err(pagination_refusal(
                "stale_snapshot",
                format!(
                    "snapshot_id `{req_sid}` does not match root_element_token snapshot `{formatted_token_sid}`."
                ),
            ));
        }
    }
    Ok((token.to_owned(), token_sid))
}

impl GetWindowStateTool {
    async fn invoke_child_offset_page(
        &self,
        args: &Value,
        pid: i32,
        window_id: u32,
        child_offset: u32,
        requested_snapshot_id: Option<&str>,
    ) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let root_token = args.opt_str("root_element_token");
        let (token, token_sid) =
            match validate_pagination_token_and_snapshot(root_token.as_deref(), requested_snapshot_id)
            {
                Ok(parsed) => parsed,
                Err(refusal) => return refusal,
            };
        let session_id = args.opt_str("_session_id");
        let mut lookup = serde_json::json!({
            "window_id": u64::from(window_id),
            "element_token": token,
        });
        if let Some(ref sid) = session_id {
            lookup["_session_id"] = serde_json::json!(sid);
        }
        let retained = match self.state.snapshots.resolve(pid, &lookup) {
            Ok(cua_driver_core::element_token::ResolvedElement::Element { element, .. }) => element,
            Ok(cua_driver_core::element_token::ResolvedElement::None) => {
                return pagination_refusal(
                    "stale_snapshot",
                    "Active snapshot not found for child_offset pagination; call get_window_state first.".into(),
                );
            }
            Err(refusal) => return refusal,
        };
        let page_size = args
            .get("max_elements")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .filter(|&v| v > 0)
            .unwrap_or(crate::ax::dense_rows::MANY_CHILDREN);
        let page = match latency::spawn_blocking(move || {
            let ptr = retained.as_ptr();
            if ptr == 0 {
                return None;
            }
            Some(unsafe {
                crate::ax::tree::walk_container_children_page(
                    ptr as crate::ax::bindings::AXUIElementRef,
                    child_offset,
                    page_size,
                )
            })
        })
        .await
        {
            Ok(Some(page)) => page,
            Ok(None) => {
                return pagination_refusal(
                    "stale_snapshot",
                    "Target container element handle is no longer valid in the active snapshot.".into(),
                );
            }
            Err(e) => return ToolResult::error(format!("child_offset pagination failed: {e}")),
        };
        let sid_str = cua_driver_core::element_token::format_snapshot_id(token_sid);
        let markdown = page
            .items
            .iter()
            .map(|item| {
                let mut line = format!("- [child:{}] {}", item.child_index, item.role);
                if let Some(ref label) = item.label {
                    line.push_str(&format!(" \"{label}\""));
                }
                if let Some(ref val) = item.value {
                    line.push_str(&format!(" = \"{val}\""));
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut structured = serde_json::json!({
            "window_id": window_id,
            "pid": pid,
            "snapshot_id": sid_str,
            "snapshot_reused": true,
            "child_offset": child_offset,
            "total_children": page.slice.total,
            "truncated_children": page.slice.truncated_children,
            "paginated_children": page.items,
            "element_count": 0,
            "total_element_count": 0,
            "returned_element_count": 0,
            "elements_complete": false,
            "elements": [],
            "tree_markdown": markdown,
        });
        if let Some(next_offset) = page.slice.next_child_offset {
            structured["next_child_offset"] = serde_json::json!(next_offset);
        }
        ToolResult {
            content: vec![Content::text(format!(
                "window_id={window_id} pid={pid} snapshot_id={sid_str} child_offset={child_offset} returned={} total={}\n\n{markdown}",
                page.items.len(),
                page.slice.total,
            ))],
            is_error: None,
            structured_content: Some(structured),
            ..Default::default()
        }
    }
}

/// Compact window-state signature used to reuse the active `snapshot_id` on
/// unchanged screenshot reads without churning tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WindowReadSignature {
    pid: i32,
    window_id: u32,
    tree_hash: u64,
    bounds_tenths: Option<[i64; 4]>,
    scale_bits: Option<u64>,
}

type WindowSignatureKey = (Option<String>, i32, u32);

static LAST_WINDOW_SIGNATURES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<WindowSignatureKey, WindowReadSignature>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn compute_window_read_signature(
    pid: i32,
    window_id: u32,
    tree_markdown: Option<&str>,
    screenshot_frame: Option<&(crate::windows::WindowBounds, f64)>,
) -> Option<WindowReadSignature> {
    let md = tree_markdown?;
    let (bounds, scale) = screenshot_frame?;
    Some(WindowReadSignature {
        pid,
        window_id,
        tree_hash: fnv1a_64(md.as_bytes()),
        bounds_tenths: Some([
            (bounds.x * 10.0).round() as i64,
            (bounds.y * 10.0).round() as i64,
            (bounds.width * 10.0).round() as i64,
            (bounds.height * 10.0).round() as i64,
        ]),
        scale_bits: Some(scale.to_bits()),
    })
}

fn should_reuse_snapshot_for_signature(
    previous: Option<&WindowReadSignature>,
    current: &WindowReadSignature,
) -> bool {
    previous == Some(current)
}

fn matches_last_window_signature(session_id: Option<&str>, current: &WindowReadSignature) -> bool {
    LAST_WINDOW_SIGNATURES
        .lock()
        .ok()
        .is_some_and(|map| {
            should_reuse_snapshot_for_signature(
                map.get(&(session_id.map(str::to_owned), current.pid, current.window_id)),
                current,
            )
        })
}

fn record_window_signature(session_id: Option<&str>, sig: WindowReadSignature) {
    if let Ok(mut map) = LAST_WINDOW_SIGNATURES.lock() {
        if map.len() >= 64 {
            map.clear();
        }
        map.insert((session_id.map(str::to_owned), sig.pid, sig.window_id), sig);
    }
}

fn elements_complete(
    tree: Option<&crate::ax::tree::TreeWalkResult>,
    scope_matched: bool,
    exhaustive: bool,
) -> bool {
    let Some(tree) = tree else {
        return false;
    };
    exhaustive && scope_matched && !tree.truncated && !tree.nodes_skipped
}

fn inherited_row_label(nodes: &[crate::ax::tree::AXNode], row_index: usize) -> Option<&str> {
    let row = &nodes[row_index];
    if !matches!(row.role.as_str(), "AXRow" | "AXCell" | "AXOutlineRow") {
        return None;
    }
    let has_label = [
        row.title.as_deref(),
        row.description.as_deref(),
        row.value.as_deref(),
        row.identifier.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|text| !text.trim().is_empty());
    if has_label {
        return None;
    }

    row.owned_row_label
        .as_ref()
        .and_then(|label| label.as_deref())
}

pub(crate) fn element_entry(
    node: &crate::ax::tree::AXNode,
    snapshot_id: Option<u32>,
    inherited_label: Option<&str>,
) -> serde_json::Value {
    // `label` is a best-effort human-readable string: title first,
    // then description, then value, then identifier. Mirrors what
    // a human reading the markdown row would call this element.
    let label = node
        .title
        .clone()
        .or_else(|| node.description.clone())
        .or_else(|| node.value.clone())
        .or_else(|| node.identifier.clone())
        .filter(|label| !label.trim().is_empty())
        .or_else(|| inherited_label.map(str::to_owned));
    let frame = node
        .frame
        .map(|[x, y, w, h]| serde_json::json!({ "x": x, "y": y, "w": w, "h": h }));
    let mut entry = serde_json::json!({
        "role": node.role,
        "depth": node.depth,
    });
    if let Some(idx) = node.element_index {
        entry["element_index"] = serde_json::json!(idx);
        // Surface 6: opaque token paired to the integer index.
        // Tools accept either; the token has explicit validity
        // (invalidated when the next snapshot supersedes this
        // one in the per-pid LRU). See cua-driver-core's
        // `element_token` module.
        if let Some(sid) = snapshot_id {
            entry["element_token"] =
                serde_json::json!(cua_driver_core::element_token::token_for(sid, idx));
        }
    } else {
        entry["display_only"] = serde_json::Value::Bool(true);
    }
    if let Some(label) = label {
        entry["label"] = serde_json::Value::String(label);
    }
    for (key, value) in [
        ("title", node.title.as_deref()),
        ("description", node.description.as_deref()),
        ("placeholder", node.placeholder.as_deref()),
        ("subrole", node.subrole.as_deref()),
    ] {
        if let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) {
            entry[key] = serde_json::Value::String(value.to_owned());
        }
    }
    if let Some(identifier) = node
        .identifier
        .as_deref()
        .map(str::trim)
        .filter(|identifier| !identifier.is_empty())
    {
        entry["identifier"] = serde_json::Value::String(identifier.to_owned());
    }
    // Surface the element's AXValue separately from `label`. `label`
    // collapses title→description→value→identifier into one display
    // string, so on a control that has BOTH a title/description AND a
    // value (e.g. a "Compose message" text field holding typed text),
    // the value is shadowed and invisible to a caller reading the
    // structured side — it only showed up in `tree_markdown`, forcing a
    // markdown grep to verify what landed. Emit it explicitly so the
    // verify-then-escalate loop can read the typed text structurally.
    // `value_state` widens the string-only AXValue read to all CF
    // types (CFNumber sliders → "8", CFBoolean checkboxes/radios →
    // "1"/"0") — controls whose state was previously invisible here.
    // Falls back to `value` so the field never regresses for
    // string-valued elements.
    if let Some(value) = node
        .value_state
        .clone()
        .or_else(|| node.value.clone())
        .filter(|v| !v.is_empty())
    {
        entry["value"] = serde_json::Value::String(value);
    }
    if let Some(desc) = node.value_description.clone() {
        entry["value_description"] = serde_json::Value::String(desc);
    }
    // Only surface a real range: WebKit reports AXMinValue/AXMaxValue
    // as 0.0/0.0 on non-range controls (checkboxes, radios), which
    // would be pure noise on every two-state element.
    if let (Some(min), Some(max)) = (node.min_value, node.max_value) {
        if max > min {
            entry["min"] = serde_json::json!(min);
            entry["max"] = serde_json::json!(max);
        }
    }
    if let Some(enabled) = node.enabled {
        entry["enabled"] = serde_json::Value::Bool(enabled);
    }
    let selected = node.selected.or_else(|| {
        let role = node.role.to_ascii_lowercase();
        if role.contains("checkbox") || role.contains("radiobutton") {
            node.value_state.as_deref().and_then(|value| match value {
                "1" | "true" | "on" => Some(true),
                "0" | "false" | "off" => Some(false),
                _ => None,
            })
        } else {
            None
        }
    });
    if let Some(selected) = selected {
        entry["selected"] = serde_json::Value::Bool(selected);
    }
    if let Some(role) = crate::ax::vocabulary::canonical_role(
        node.canonical.role_read.then_some(node.role.as_str()),
        &node.canonical.subrole,
        node.in_web_content,
    ) {
        entry["role_canonical"] = serde_json::json!(role);
    }
    if let Some(states) = crate::ax::vocabulary::canonical_states(
        &node.role,
        &node.canonical,
        node.enabled,
        selected,
        false,
    ) {
        entry["states"] = serde_json::json!(states);
    }
    if !node.actions.is_empty() {
        let actions: Vec<&str> = node
            .actions
            .iter()
            .map(|action| {
                crate::input::ax_actions::custom_action_display_name(action)
                    .unwrap_or(action.as_str())
            })
            .collect();
        entry["actions"] = serde_json::json!(actions);
    }
    if !node.custom_actions.is_empty() {
        entry["custom_actions"] = serde_json::Value::Array(
            node.custom_actions
                .iter()
                .map(|action| {
                    serde_json::json!({
                        "name": action.name,
                        "raw": action.raw,
                    })
                })
                .collect::<Vec<_>>(),
        );
    }
    if node.in_web_content {
        entry["in_web_content"] = serde_json::Value::Bool(true);
    }
    // A link's navigation target (AXURL). Without it a caller reading
    // web content could see a link's text but not where it leads, and
    // would have to press it to find out.
    if let Some(url) = node.url.clone() {
        entry["url"] = serde_json::Value::String(url);
    }
    if let Some(frame) = frame {
        entry["frame"] = frame;
    }
    if let Some(parent) = node.parent_element_index {
        entry["parent_index"] = serde_json::json!(parent);
    }
    entry
}

fn selection_observation_for_nodes(
    pid: i32,
    nodes: &[crate::ax::tree::AXNode],
    deadline: std::time::Instant,
) -> std::collections::HashMap<usize, serde_json::Value> {
    use crate::ax::bindings::{copy_element_attr, AXUIElementCreateApplication};
    use core_foundation::base::{CFEqual, CFRelease, CFTypeRef};
    let mut observations = std::collections::HashMap::new();
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return observations;
        }
        crate::ax::bindings::AXUIElementSetMessagingTimeout(app, 0.25);
        let focused = copy_element_attr(app, "AXFocusedUIElement");
        for node in nodes {
            if std::time::Instant::now() >= deadline {
                break;
            }
            let (Some(index), false) = (node.element_index, node.element_ptr == 0) else {
                continue;
            };
            let element = node.element_ptr as crate::ax::bindings::AXUIElementRef;
            crate::ax::bindings::AXUIElementSetMessagingTimeout(element, 0.25);
            let mut entry = serde_json::json!({});
            if focused
                .is_some_and(|focused| CFEqual(element as CFTypeRef, focused as CFTypeRef) != 0)
            {
                entry["focused"] = serde_json::Value::Bool(true);
            }
            let (selected_text, range) = if may_carry_selected_text(&node.role) {
                crate::ax::tree::selected_text_if_allowed(element)
            } else {
                (None, None)
            };
            crate::ax::bindings::AXUIElementSetMessagingTimeout(element, 0.0);
            if let Some(selected_text) = selected_text {
                entry["selected_text"] = serde_json::Value::String(selected_text);
            }
            if let Some(range) = range {
                entry["selected_text_range"] = serde_json::json!({
                    "location": range.location,
                    "length": range.length,
                    "units": "utf16"
                });
            }
            if !entry.as_object().is_some_and(|object| object.is_empty()) {
                observations.insert(index, entry);
            }
        }
        if let Some(focused) = focused {
            CFRelease(focused as CFTypeRef);
        }
        CFRelease(app as CFTypeRef);
    }
    observations
}

/// Whether a row the walk read as `role` can report a text selection.
/// `selected_text_if_allowed` reads seven attributes before it looks at the
/// role and answers only for text fields, text areas and combo boxes, so a row
/// the walk already read as another role is not asked again. A role the walk
/// could not read (empty, or `AXUnknown`) is still asked.
fn may_carry_selected_text(role: &str) -> bool {
    crate::ax::tree::is_selection_text_role(role) || role == "AXUnknown" || role.trim().is_empty()
}

fn apply_selection_observation(
    elements: &mut [serde_json::Value],
    observations: &std::collections::HashMap<usize, serde_json::Value>,
) {
    for entry in elements {
        let Some(index) = entry.get("element_index").and_then(Value::as_u64) else {
            continue;
        };
        if let Some(observation) = observations.get(&(index as usize)) {
            if let (Some(entry), Some(observation)) =
                (entry.as_object_mut(), observation.as_object())
            {
                entry.extend(observation.clone());
                if observation.get("focused").and_then(Value::as_bool) == Some(true) {
                    let states = entry
                        .entry("states")
                        .or_insert_with(|| serde_json::json!([]));
                    if let Some(states) = states.as_array_mut() {
                        if !states.iter().any(|state| state == "focused") {
                            states.insert(0, serde_json::json!("focused"));
                        }
                    }
                }
            }
        }
    }
}

/// Keep the structured response aligned with a query-filtered markdown tree.
///
/// The AX walker deliberately keeps the complete node/cache snapshot so the
/// original element indices remain valid. The rendered markdown already holds
/// the exact matching rows and ancestor chain, so use its indices as the
/// projection source of truth instead of duplicating query matching over the
/// structured fields.
#[cfg(test)]
mod prefetch_generation_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn prefetch_generation_failure_is_not_recaptured() {
        let calls = Cell::new(0);
        let bounds = crate::windows::WindowBounds {
            x: 0.0,
            y: 0.0,
            width: 4.0,
            height: 4.0,
        };
        let error = verified_capture(
            7,
            Some(Err(anyhow::anyhow!("capture_generation_changed"))),
            false,
            &bounds,
            || {
                calls.set(calls.get() + 1);
                Err(anyhow::anyhow!("recaptured"))
            },
        )
        .expect_err("prefetch generation error is terminal");
        assert!(format!("{error:?}").contains("capture_generation_changed"));
        assert_eq!(calls.get(), 0);
    }
}

#[cfg(test)]
mod window_scope_contract_tests {
    use super::*;
    use crate::ax::WindowScope;

    fn panel_mismatch() -> WindowScope {
        WindowScope::OwnerPidMismatch {
            owner_pid: 900,
            owner_app_name: "Open and Save Panel Service".into(),
        }
    }

    fn structured(result: ToolResult) -> serde_json::Value {
        assert_eq!(result.is_error, Some(true), "must be an error result");
        result
            .structured_content
            .expect("refusals carry structured content")
    }

    #[test]
    fn stale_window_id_is_a_structured_not_found() {
        let s = structured(
            window_scope_refusal(800, 67340, &WindowScope::NotFound).expect("must refuse"),
        );
        assert_eq!(s["code"], "window_id_not_found");
        assert_eq!(s["pid"], 800);
        assert_eq!(s["window_id"], 67340);
        assert!(s["suggestion"].as_str().unwrap().contains("list_windows"));
    }

    /// Issue #2237's reported case: TextEdit's Open panel window belongs to the
    /// out-of-process panel service. The refusal must name the real owner pid
    /// so the caller can retry, and must NOT redirect on its own (the element
    /// caches are keyed on the caller-supplied pid).
    #[test]
    fn owner_pid_mismatch_names_the_owner_and_the_retry() {
        let refusal = window_scope_refusal(800, 67340, &panel_mismatch()).expect("must refuse");
        let text = format!("{:?}", refusal.content);
        let s = structured(refusal);
        assert_eq!(s["code"], "window_owner_pid_mismatch");
        assert_eq!(s["owner_pid"], 900);
        assert_eq!(s["owner_app_name"], "Open and Save Panel Service");
        assert_eq!(s["pid"], 800, "the requested pid is echoed, not replaced");
        assert!(
            s["suggestion"].as_str().unwrap().contains("pid=900"),
            "the retry must name the owner pid: {}",
            s["suggestion"]
        );
        assert!(
            !text.contains("AXMenuBar"),
            "the refusal must never carry menu-bar content"
        );
    }

    #[test]
    fn resolvable_scopes_are_not_refused() {
        assert!(window_scope_refusal(800, 11, &WindowScope::Matched).is_none());
        assert!(
            window_scope_refusal(
                800,
                11,
                &WindowScope::AxUnresolved {
                    ax_window_count: 2,
                    ax_windows_error: None
                }
            )
            .is_none(),
            "a live same-pid window degrades; it does not error"
        );
    }

    /// The reported failure signature: a wrong-surface walk returns a healthy
    /// non-zero element count, so the pre-fix `element_count == 0` rung stayed
    /// silent. An unresolved scope now degrades on its own evidence.
    #[test]
    fn unresolved_scope_degrades_with_its_own_reason() {
        assert_eq!(
            degradation_for(
                true,
                0,
                Some(&WindowScope::AxUnresolved {
                    ax_window_count: 3,
                    ax_windows_error: None
                }),
                false
            ),
            Degradation::AxWindowUnresolved {
                ax_window_count: 3,
                ax_windows_error: None
            }
        );
    }

    #[test]
    fn an_ax_windows_read_error_is_named_instead_of_a_zero_window_count() {
        let error = Some(crate::ax::bindings::kAXErrorCannotComplete);
        let degradation = degradation_for(
            true,
            0,
            Some(&WindowScope::AxUnresolved {
                ax_window_count: 0,
                ax_windows_error: error,
            }),
            false,
        );
        assert_eq!(
            degradation,
            Degradation::AxWindowUnresolved {
                ax_window_count: 0,
                ax_windows_error: error
            }
        );
        let reason = ax_window_unresolved_reason(800, 11, 0, error);
        assert!(reason.contains("AXError -25204 (kAXErrorCannotComplete)"));
        assert!(!reason.contains("none of the 0 AXWindow"));
        assert!(ax_window_unresolved_reason(800, 11, 2, None).contains("none of the 2 AXWindow"));
    }

    /// DSH-29: a Save sheet read by its own window id points at the document
    /// window holding it instead of reading as an unresolved empty window.
    #[test]
    fn a_sheet_read_by_its_own_id_points_at_its_window() {
        let scope = WindowScope::SheetOfWindow {
            parent_window_id: 11,
        };
        assert!(window_scope_refusal(800, 22, &scope).is_none());
        assert!(scope.is_matched());
        assert_eq!(
            degradation_for(true, 0, Some(&scope), false),
            Degradation::SheetOfWindow {
                parent_window_id: 11
            }
        );
    }

    /// A window that exists before its app answers accessibility is not an
    /// unscoped window: the degradation names the launch instead.
    #[test]
    fn a_launch_that_outlasts_the_budget_degrades_as_app_launching() {
        assert_eq!(
            degradation_for(
                true,
                0,
                Some(&WindowScope::AxUnresolved {
                    ax_window_count: 0,
                    ax_windows_error: None
                }),
                true
            ),
            Degradation::AxAppLaunching
        );
        // A walk cut short for another reason after resolving keeps its rung.
        assert_eq!(
            degradation_for(true, 0, Some(&WindowScope::Matched), true),
            Degradation::AxTreeEmpty
        );
    }

    /// Screen saver or display sleep: every AXWindows list is empty, so the
    /// window reads as unresolved. The reason names the lock instead, and a
    /// healthy tree is never relabelled.
    #[test]
    fn a_locked_screen_explains_an_empty_or_unresolved_tree() {
        let unresolved = degradation_for(
            true,
            0,
            Some(&WindowScope::AxUnresolved {
                ax_window_count: 0,
                ax_windows_error: None,
            }),
            false,
        );
        assert_eq!(
            explain_locked_screen(unresolved, true),
            Degradation::ScreenLocked
        );
        assert_eq!(explain_locked_screen(unresolved, false), unresolved);
        assert_eq!(
            explain_locked_screen(Degradation::None, true),
            Degradation::None
        );
    }

    #[test]
    fn empty_tree_still_degrades_as_ax_tree_empty() {
        // Back-compat with the pre-existing rung.
        assert_eq!(
            degradation_for(true, 0, Some(&WindowScope::Matched), false),
            Degradation::AxTreeEmpty
        );
    }

    #[test]
    fn resolved_window_with_elements_is_not_degraded() {
        assert_eq!(
            degradation_for(true, 42, Some(&WindowScope::Matched), false),
            Degradation::None
        );
    }

    #[test]
    fn screenshot_only_path_does_not_degrade() {
        assert_eq!(degradation_for(false, 0, None, false), Degradation::None);
    }

    #[test]
    fn schema_advertises_the_window_scope_error_codes() {
        let description = def().description.clone();
        for code in [
            "window_id_not_found",
            "window_owner_pid_mismatch",
            "ax_window_unresolved",
            "ax_app_launching",
            "app_lookup_timeout",
        ] {
            assert!(
                description.contains(code),
                "tool description must advertise {code}"
            );
        }
    }

    /// The capture-only fold-in: get_window_state advertises the new
    /// `include_accessibility_tree` / `max_dimension` controls, keeps pid +
    /// window_id required (schema not loosened), and documents the degenerate
    /// both-false case in its description.
    #[test]
    fn schema_advertises_capture_only_controls() {
        let d = def();
        let props = &d.input_schema["properties"];
        assert!(
            props.get("include_accessibility_tree").is_some(),
            "schema must advertise include_accessibility_tree"
        );
        assert!(
            props.get("max_dimension").is_some(),
            "schema must advertise max_dimension"
        );
        assert_eq!(props["max_image_dimension"]["minimum"], 0);
        let required: Vec<&str> = d.input_schema["required"]
            .as_array()
            .expect("required array")
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(
            required.contains(&"pid") && required.contains(&"window_id"),
            "pid and window_id must stay required: {required:?}"
        );
        assert!(
            d.description.contains("include_accessibility_tree:false")
                && d.description.contains("include_screenshot:false"),
            "description must document the both-false error"
        );
    }

    #[test]
    fn schema_advertises_single_tree_and_diff_controls() {
        let d = def();
        let props = &d.input_schema["properties"];
        assert_eq!(
            props["tree_format"]["enum"],
            serde_json::json!(["markdown", "elements", "both"])
        );
        for name in ["since", "verbose", "full_output"] {
            assert!(props.get(name).is_some(), "schema must advertise {name}");
        }
        assert_eq!(d.input_schema["additionalProperties"], false);
        for needle in [
            "at most 250 nodes",
            "since:",
            "full_output:true",
            "tree_format",
        ] {
            assert!(
                d.description.contains(needle),
                "description must mention {needle}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_published_read_records_its_frame_and_an_unpublished_one_does_not() {
        assert_eq!(
            super::published_read_frame(true, Some(("bounds", (200, 100)))),
            Some(("bounds", (200, 100)))
        );
        assert_eq!(
            super::published_read_frame(false, Some(("bounds", (200, 100)))),
            None
        );
        assert_eq!(super::published_read_frame::<&str>(true, None), None);
    }

    #[test]
    fn verified_capture_reuses_or_recovers_prefetch() {
        use super::super::px_frame::PxFrameError;
        use std::{cell::Cell, io::Cursor};

        let png = |w, h| {
            let mut bytes = Cursor::new(Vec::new());
            image::DynamicImage::new_rgba8(w, h)
                .write_to(&mut bytes, image::ImageFormat::Png)
                .unwrap();
            bytes.into_inner()
        };
        let bounds = crate::windows::WindowBounds {
            x: 0.0,
            y: 0.0,
            width: 4.0,
            height: 4.0,
        };
        use crate::capture::CapturedImage;
        let valid = CapturedImage::Png(png(4, 4));
        for (prefetched, expected_calls) in [
            (Some(Ok(valid.clone())), 0),
            (Some(Err(anyhow::anyhow!("prefetch failed"))), 1),
            (Some(Ok(CapturedImage::Png(png(3, 4)))), 1),
            (Some(Ok(CapturedImage::Png(vec![0]))), 1),
            (None, 1),
        ] {
            let calls = Cell::new(0);
            let frame = verified_capture(7, prefetched, false, &bounds, || {
                calls.set(calls.get() + 1);
                Ok(valid.clone())
            })
            .unwrap();
            assert_eq!(frame, (valid.clone(), 4, 4, 1.0));
            assert_eq!(calls.get(), expected_calls);
        }
        let raw = |w: u32, h: u32| {
            CapturedImage::Rgba(cua_driver_core::image_utils::RgbaFrame {
                width: w,
                height: h,
                rgba: vec![0; (w * h * 4) as usize],
            })
        };
        let calls = Cell::new(0);
        let frame = verified_capture(7, Some(Ok(raw(4, 4))), false, &bounds, || {
            calls.set(calls.get() + 1);
            Ok(valid.clone())
        })
        .unwrap();
        assert_eq!(frame, (raw(4, 4), 4, 4, 1.0));
        assert_eq!(calls.get(), 0);
        let calls = Cell::new(0);
        let frame = verified_capture(7, Some(Ok(raw(3, 4))), false, &bounds, || {
            calls.set(calls.get() + 1);
            Ok(valid.clone())
        })
        .unwrap();
        assert_eq!(frame, (valid.clone(), 4, 4, 1.0));
        assert_eq!(calls.get(), 1);
        let calls = Cell::new(0);
        let error = verified_capture(7, Some(Ok(raw(3, 4))), false, &bounds, || {
            calls.set(calls.get() + 1);
            Ok(raw(3, 4))
        })
        .unwrap_err();
        assert_eq!(
            error,
            PxFrameError::FrameMismatch {
                window_id: 7,
                bounds_width: 4.0,
                bounds_height: 4.0,
                capture_width: 3,
                capture_height: 4,
                scale_x: 0.75,
                scale_y: 1.0,
            }
        );
        assert_eq!(calls.get(), 1);
        for prefetched in [Some(Err(anyhow::anyhow!("old error"))), None] {
            let calls = Cell::new(0);
            let error = verified_capture(7, prefetched, false, &bounds, || {
                calls.set(calls.get() + 1);
                Err(anyhow::anyhow!("fresh error"))
            })
            .unwrap_err();
            assert_eq!(
                error,
                PxFrameError::CaptureUnavailable {
                    window_id: 7,
                    reason: "fresh error".into(),
                }
            );
            assert_eq!(calls.get(), 1);
        }
    }

    /// A prefetch that timed out left its native worker behind. Capturing
    /// again in the same read left a second one, and two abandoned workers
    /// turn native capture off for the driver process after a single read.
    #[test]
    fn a_prefetch_that_timed_out_is_not_captured_again_in_the_same_read() {
        use std::cell::Cell;
        let bounds = crate::windows::WindowBounds {
            x: 0.0,
            y: 0.0,
            width: 4.0,
            height: 4.0,
        };
        for reason in [
            "ScreenCaptureKit capture timed out after 3000 ms; SkyLight capture: \
             SLSHWCaptureWindowList returned no image for window 7",
            "capture_backend_stalled: 2 earlier native captures never completed",
        ] {
            let calls = Cell::new(0);
            let error = verified_capture(
                7,
                Some(Err(anyhow::anyhow!("{reason}"))),
                false,
                &bounds,
                || {
                    calls.set(calls.get() + 1);
                    Err(anyhow::anyhow!("captured again"))
                },
            )
            .unwrap_err();
            assert_eq!(calls.get(), 0, "{reason}");
            assert_eq!(
                error,
                super::super::px_frame::PxFrameError::CaptureUnavailable {
                    window_id: 7,
                    reason: reason.into(),
                }
            );
        }

        // ScreenCaptureKit timed out, SkyLight then returned bytes, and the
        // window resized before they were checked: the timeout no longer shows
        // in any error, but its worker is still behind.
        let mut mismatched = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(3, 4)
            .write_to(&mut mismatched, image::ImageFormat::Png)
            .unwrap();
        let calls = Cell::new(0);
        let error = verified_capture(
            7,
            Some(Ok(crate::capture::CapturedImage::Png(
                mismatched.into_inner(),
            ))),
            true,
            &bounds,
            || {
                calls.set(calls.get() + 1);
                Err(anyhow::anyhow!("captured again"))
            },
        )
        .unwrap_err();
        assert_eq!(calls.get(), 0);
        assert!(
            !matches!(
                error,
                super::super::px_frame::PxFrameError::CaptureUnavailable { .. }
            ),
            "{error:?}"
        );
    }

    #[test]
    fn a_capture_is_prefetched_only_when_a_tree_walk_can_overlap_it() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            assert!(prefetch_capture(true, false, || 1).is_none());
            assert!(prefetch_capture(false, true, || 1).is_none());
            assert!(prefetch_capture(false, false, || 1).is_none());
            let handle = prefetch_capture(true, true, || 7).expect("prefetched");
            assert_eq!(handle.await.unwrap(), 7);
        });
    }

    /// Each side waits for the other to have started. They can only both
    /// finish if the capture is running while the walk runs; a capture that
    /// follows the walk would leave both waiting out the timeout.
    #[test]
    fn a_prefetched_capture_overlaps_the_tree_walk() {
        use std::sync::mpsc;
        use std::time::Duration;
        const LIMIT: Duration = Duration::from_secs(10);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (capture_started, capture_seen) = mpsc::channel::<()>();
        let (walk_started, walk_seen) = mpsc::channel::<()>();
        let (capture_ok, walk_ok) = rt.block_on(async {
            let capture = prefetch_capture(true, true, move || {
                capture_started.send(()).unwrap();
                walk_seen.recv_timeout(LIMIT).is_ok()
            })
            .unwrap();
            let walk = tokio::task::spawn_blocking(move || {
                walk_started.send(()).unwrap();
                capture_seen.recv_timeout(LIMIT).is_ok()
            })
            .await
            .unwrap();
            (capture.await.unwrap(), walk)
        });
        assert!(capture_ok, "the capture never saw the walk start");
        assert!(walk_ok, "the walk never saw the capture start");
    }

    #[test]
    fn only_off_space_chromium_windows_get_the_staleness_note() {
        assert!(off_space_staleness_note(Some(false), true, false).is_some());
        assert!(off_space_staleness_note(Some(false), false, false).is_none());
        assert!(off_space_staleness_note(Some(true), true, false).is_none());
        assert!(off_space_staleness_note(None, true, false).is_none());
    }

    #[test]
    fn an_off_space_own_renderer_window_gets_a_pixels_only_note() {
        let note = off_space_staleness_note(Some(false), false, true).unwrap();
        assert!(note.contains("accessibility tree is the better signal but can lag too"));
        assert!(off_space_staleness_note(Some(true), false, true).is_none());
        assert!(off_space_staleness_note(Some(false), true, true)
            .unwrap()
            .contains("Chromium"));
    }

    /// WeChat 4 bundles ANGLE and no Qt; TextEdit bundles nothing.
    #[test]
    fn bundled_angle_electron_cef_or_qt_marks_an_own_renderer() {
        let wechat = [
            "andromeda.framework",
            "libEGL.dylib",
            "libGLESv2.dylib",
            "owl.framework",
        ];
        assert!(bundles_own_renderer(wechat));
        assert!(bundles_own_renderer(["Electron Framework.framework"]));
        assert!(bundles_own_renderer([
            "QtGui.framework",
            "QtCore.framework"
        ]));
        assert!(!bundles_own_renderer(["Sparkle.framework"]));
        assert!(!bundles_own_renderer(std::iter::empty()));
    }
    use crate::ax::tree::AXNode;
    use serde_json::json;

    // T3 Code feature-detects the preview mode from this schema property.
    #[test]
    fn display_only_is_advertised() {
        let tool = GetWindowStateTool::new(Arc::new(ToolState::new(false, false, None)));
        assert_eq!(
            tool.def().input_schema["properties"]["display_only"]["type"],
            "boolean"
        );
    }

    #[tokio::test]
    async fn display_only_refuses_accessibility_snapshot_requests() {
        let tool = GetWindowStateTool::new(Arc::new(ToolState::new(false, false, None)));
        for tree in [None, Some(true)] {
            let mut args = serde_json::json!({"pid": 42, "window_id": 7, "display_only": true});
            if let Some(tree) = tree {
                args["include_accessibility_tree"] = serde_json::json!(tree);
            }
            let result = tool.invoke(args).await;
            assert_eq!(
                serde_json::to_value(result).unwrap(),
                serde_json::to_value(cua_driver_core::protocol::ToolResult::error(
                    "display_only requires include_accessibility_tree:false"
                ))
                .unwrap()
            );
        }
    }

    fn node(
        idx: Option<usize>,
        role: &str,
        title: Option<&str>,
        depth: usize,
        parent: Option<usize>,
        frame: Option<[f64; 4]>,
        actions: Vec<String>,
    ) -> AXNode {
        AXNode {
            owned_row_label: None,
            canonical: Default::default(),
            element_index: idx,
            role: role.into(),
            title: title.map(|s| s.to_string()),
            value: None,
            description: None,
            placeholder: None,
            subrole: None,
            identifier: None,
            help: None,
            actions,
            custom_actions: vec![],
            element_ptr: 0,
            depth,
            parent_element_index: parent,
            frame,
            value_state: None,
            value_description: None,
            min_value: None,
            max_value: None,
            enabled: None,
            selected: None,
            url: None,
            in_web_content: false,
        }
    }

    #[test]
    fn elements_match_indexed_node_count() {
        // Mix of indexed + non-indexed nodes; only indexed should surface.
        let nodes = vec![
            node(
                Some(0),
                "AXWindow",
                Some("Doc"),
                0,
                None,
                Some([0.0, 0.0, 800.0, 600.0]),
                vec![],
            ),
            node(None, "AXStaticText", Some("hint"), 1, Some(0), None, vec![]),
            node(
                Some(1),
                "AXButton",
                Some("OK"),
                1,
                Some(0),
                Some([10.0, 20.0, 60.0, 24.0]),
                vec![],
            ),
            node(
                Some(2),
                "AXButton",
                Some("Cancel"),
                1,
                Some(0),
                Some([80.0, 20.0, 60.0, 24.0]),
                vec![],
            ),
        ];
        let elements = build_elements_array_with_token(&nodes, None);
        assert_eq!(
            elements.len(),
            3,
            "non-actionable rows must be filtered out"
        );
        let indices: Vec<u64> = elements
            .iter()
            .map(|e| e["element_index"].as_u64().unwrap())
            .collect();
        assert_eq!(
            indices,
            vec![0, 1, 2],
            "ordering must match DFS / element_index assignment"
        );
    }

    #[test]
    fn observation_elements_include_display_only_rows_in_dfs_order() {
        // #4526: verify_state must be able to read a label-less static text
        // whose content lives in AXValue. The public array omits it; the
        // observation-only array keeps it, marked display-only and without
        // an element_index.
        let mut text = node(None, "AXStaticText", None, 1, Some(0), None, vec![]);
        text.value = Some("Saved".into());
        let nodes = vec![
            node(Some(0), "AXGroup", Some("Form"), 0, None, None, vec![]),
            text,
            node(Some(1), "AXButton", Some("OK"), 1, Some(0), None, vec![]),
        ];

        assert_eq!(build_elements_array_with_token(&nodes, None).len(), 2);
        let observed = build_observation_elements_array(&nodes);
        assert_eq!(observed.len(), 3);
        assert_eq!(observed[0]["element_index"], 0);
        let display = &observed[1];
        assert_eq!(display["role"], "AXStaticText");
        assert_eq!(display["label"], "Saved");
        assert_eq!(display["value"], "Saved");
        assert_eq!(display["display_only"], true);
        assert_eq!(display["parent_index"], 0);
        assert!(display.get("element_index").is_none());
        assert!(display.get("element_token").is_none());
        assert_eq!(observed[2]["element_index"], 1);
        assert!(observed[2].get("display_only").is_none());
    }

    #[test]
    fn display_only_rows_are_observations_without_action_handles() {
        // #2958 / #4526: a label-less static text whose content lives in
        // AXValue is not addressable, so it stays out of `elements` and is
        // published as an observation instead.
        let mut text = node(None, "AXStaticText", None, 1, Some(0), None, vec![]);
        text.value = Some("\u{200e}6".into());
        text.frame = Some([10.0, 20.0, 30.0, 40.0]);
        let mut sheet = node(None, "AXSheet", None, 1, Some(0), None, vec![]);
        sheet.title = None;
        let nodes = vec![
            node(Some(0), "AXGroup", Some("Form"), 0, None, None, vec![]),
            text,
            sheet,
            node(Some(1), "AXButton", Some("OK"), 1, Some(0), None, vec![]),
        ];

        let elements = build_elements_array_with_token(&nodes, Some(3));
        assert_eq!(elements.len(), 2);
        assert!(elements.iter().all(|e| e.get("display_only").is_none()));

        let observations = build_observations(&nodes);
        assert_eq!(
            observations.len(),
            1,
            "a text-less sheet row is not an observation"
        );
        let wire = serde_json::to_value(&observations[0]).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({
                "role": "AXStaticText",
                "depth": 1,
                "label": "\u{200e}6",
                "value": "\u{200e}6",
                "frame": {"x": 10.0, "y": 20.0, "w": 30.0, "h": 40.0},
                "parent_index": 0
            })
        );
    }

    #[test]
    fn elements_shape_carries_role_label_frame_parent_depth() {
        let nodes = vec![node(
            Some(7),
            "AXButton",
            Some("Go"),
            3,
            Some(2),
            Some([1.5, 2.5, 33.0, 44.0]),
            vec![],
        )];
        let entry = &build_elements_array_with_token(&nodes, None)[0];
        assert_eq!(entry["element_index"], 7);
        assert_eq!(entry["role"], "AXButton");
        assert_eq!(entry["label"], "Go");
        assert_eq!(entry["depth"], 3);
        assert_eq!(entry["parent_index"], 2);
        let frame = &entry["frame"];
        assert_eq!(frame["x"], 1.5);
        assert_eq!(frame["y"], 2.5);
        assert_eq!(frame["w"], 33.0);
        assert_eq!(frame["h"], 44.0);
    }

    #[test]
    fn elements_surface_value_separately_from_label() {
        // A field with BOTH a title and a value (e.g. WhatsApp's "Compose
        // message" box holding typed text): label is the title, but the typed
        // value must ALSO be exposed so the caller can verify what landed.
        let mut nodes = vec![node(
            Some(0),
            "AXTextArea",
            Some("Compose message"),
            1,
            None,
            None,
            vec![],
        )];
        nodes[0].value = Some("i love u".into());
        let entry = &build_elements_array_with_token(&nodes, None)[0];
        assert_eq!(entry["label"], "Compose message", "label stays the title");
        assert_eq!(
            entry["value"], "i love u",
            "value must be surfaced separately"
        );
    }

    #[test]
    fn text_area_value_keeps_hangul_and_symbols_beside_the_row_fields() {
        let typed = "안녕하세요, 세계! — ₩1,000 · ✓ <a&b> \"인용\" 😀";
        let mut nodes = vec![node(
            Some(0),
            "AXTextArea",
            Some("메모"),
            1,
            None,
            Some([10.0, 20.0, 300.0, 120.0]),
            vec!["AXConfirm".into()],
        )];
        nodes[0].value = Some(typed.into());
        nodes[0].value_state = Some(typed.into());
        nodes[0].identifier = Some("note-body".into());
        nodes[0].enabled = Some(true);
        nodes[0].selected = Some(false);
        let mut elements = build_elements_array_with_token(&nodes, None);
        apply_selection_observation(
            &mut elements,
            &[(0, serde_json::json!({"focused": true}))].into(),
        );
        let entry = &elements[0];
        assert_eq!(entry["role"], "AXTextArea");
        assert_eq!(entry["label"], "메모");
        assert_eq!(entry["value"], typed, "the typed text survives unchanged");
        assert_eq!(entry["identifier"], "note-body");
        assert!(entry["frame"].is_object(), "frame: {entry}");
        assert_eq!(entry["enabled"], true);
        assert_eq!(entry["selected"], false);
        assert_eq!(entry["focused"], true);
    }

    #[test]
    fn chromium_browsers_are_named_by_executable_or_bundle_id() {
        assert!(chromium_identity("Google Chrome", "com.google.Chrome"));
        assert!(chromium_identity("Brave Browser", ""));
        assert!(chromium_identity("Microsoft Edge", "com.microsoft.edgemac"));
        assert!(chromium_identity("Arc", "company.thebrowser.Browser"));
        assert!(!chromium_identity("Calculator", "com.apple.calculator"));
        assert!(!chromium_identity("Safari", "com.apple.Safari"));
        // A token inside a longer word does not count.
        assert!(!chromium_identity("Searchlight", "com.example.archive"));
    }

    #[test]
    fn a_screenshot_request_walks_no_tree() {
        // The arguments a screenshot sends: capture only.
        let screenshot = serde_json::json!({
            "pid": 1, "window_id": 2, "include_accessibility_tree": false,
            "include_screenshot": true, "max_elements": 4096
        });
        assert!(!wants_tree(&screenshot));
        // Nothing overlaps a capture-only read, so no capture is prefetched
        // for a walk either.
        assert!(prefetch_capture(true, wants_tree(&screenshot), || ()).is_none());
        // Without a walk there are no rows and no tree to report.
        assert!(!elements_complete(None, true, true));
        // An observe, and a read that does not say, walk the tree.
        assert!(wants_tree(&serde_json::json!({
            "include_accessibility_tree": true, "tree_format": "both"
        })));
        assert!(wants_tree(&serde_json::json!({})));
    }

    #[test]
    fn a_partial_walk_names_each_skipped_offscreen_range() {
        let mut structured = serde_json::json!({});
        apply_offscreen_rows(&mut structured, &[]);
        assert!(structured.get("partial_walk").is_none());
        assert!(structured.get("omitted_offscreen_rows").is_none());

        apply_offscreen_rows(
            &mut structured,
            &[
                crate::ax::dense_rows::OffscreenRows {
                    parent_index: Some(3),
                    first_position: 0,
                    last_position: 49,
                    count: 50,
                },
                crate::ax::dense_rows::OffscreenRows {
                    parent_index: Some(3),
                    first_position: 60,
                    last_position: 199,
                    count: 140,
                },
            ],
        );
        assert_eq!(structured["partial_walk"], true);
        assert_eq!(
            structured["omitted_offscreen_rows"],
            serde_json::json!([
                {"parent_index": 3, "first_position": 0, "last_position": 49, "count": 50},
                {"parent_index": 3, "first_position": 60, "last_position": 199, "count": 140},
            ])
        );
    }

    #[test]
    fn elements_surface_control_state_fields() {
        // A slider whose AXValue is a CFNumber: `value` comes from the
        // coerced value_state, alongside value_description, min/max,
        // enabled, and selected.
        let mut nodes = vec![node(
            Some(0),
            "AXSlider",
            Some("Stationary noise suppression"),
            1,
            None,
            None,
            vec![],
        )];
        nodes[0].value_state = Some("8".into());
        nodes[0].value_description = Some("8 dB".into());
        nodes[0].min_value = Some(2.0);
        nodes[0].max_value = Some(8.0);
        nodes[0].enabled = Some(true);
        nodes[0].selected = Some(false);
        let entry = &build_elements_array_with_token(&nodes, None)[0];
        assert_eq!(
            entry["value"], "8",
            "numeric AXValue surfaces via value_state"
        );
        assert_eq!(entry["value_description"], "8 dB");
        assert_eq!(entry["min"], 2.0);
        assert_eq!(entry["max"], 8.0);
        assert_eq!(entry["enabled"], true);
        assert_eq!(entry["selected"], false);
    }

    #[test]
    fn elements_publish_a_disabled_control() {
        let mut nodes = vec![node(
            Some(0),
            "AXCheckBox",
            Some("Reset"),
            1,
            None,
            Some([10.0, 20.0, 16.0, 16.0]),
            vec!["AXPress".into()],
        )];
        nodes[0].enabled = Some(false);
        let elements = build_elements_array_with_token(&nodes, Some(3));
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0]["label"], "Reset");
        assert_eq!(elements[0]["enabled"], false);
        assert_eq!(elements[0]["element_token"], "s00000003:0");
        assert!(elements[0]["frame"].is_object());
    }

    #[test]
    fn elements_surface_inherited_web_content_trust_marker() {
        let mut nodes = vec![node(
            Some(0),
            "AXButton",
            Some("Renderer button"),
            2,
            None,
            None,
            vec![],
        )];
        nodes[0].in_web_content = true;
        let entry = &build_elements_array_with_token(&nodes, None)[0];
        assert_eq!(entry["in_web_content"], true);
    }

    #[test]
    fn elements_surface_link_url() {
        let mut nodes = vec![node(
            Some(0),
            "AXLink",
            Some("Background mode"),
            2,
            None,
            None,
            vec!["AXPress".into()],
        )];
        nodes[0].url = Some("https://example.com/docs/guides/background".into());
        let entry = &build_elements_array_with_token(&nodes, None)[0];
        assert_eq!(entry["url"], "https://example.com/docs/guides/background");
    }

    #[test]
    fn checkbox_value_state_normalizes_to_selected() {
        let mut nodes = vec![node(
            Some(0),
            "AXCheckBox",
            Some("I agree"),
            0,
            None,
            None,
            vec![],
        )];
        nodes[0].value_state = Some("0".into());
        let entry = &build_elements_array_with_token(&nodes, None)[0];
        assert_eq!(entry["selected"], false);
    }

    #[test]
    fn elements_control_state_fields_omitted_when_absent() {
        // Stock behaviour is unchanged for elements without control state.
        let nodes = vec![node(Some(0), "AXButton", Some("OK"), 0, None, None, vec![])];
        let entry = &build_elements_array_with_token(&nodes, None)[0];
        for key in [
            "value_description",
            "min",
            "max",
            "enabled",
            "selected",
            "url",
        ] {
            assert!(entry.get(key).is_none(), "{key} must be omitted");
        }
    }

    #[test]
    fn search_field_identities_survive_protocol_conformance() {
        let mut search = node(Some(0), "AXTextField", None, 1, None, None, vec![]);
        search.title = Some("  Search title  ".into());
        search.description = Some("\nSearch description\t".into());
        search.placeholder = Some("  Search chatrooms, participants\n".into());
        search.subrole = Some("\tAXSearchField  ".into());
        search.value = Some("Search-like AXValue".into());
        search.value_state = search.value.clone();

        let entry = element_entry(&search, None, None);
        let wire = cua_driver_core::mcp_result::conforming_tool_result(
            "get_window_state",
            serde_json::json!({
                "content": [],
                "isError": false,
                "structuredContent": {
                    "pid": 7,
                    "window_id": 9,
                    "elements": [entry],
                }
            }),
        );
        assert_eq!(wire["isError"], false, "{wire}");
        let element = &wire["structuredContent"]["elements"][0];
        assert_eq!(element["title"], "Search title");
        assert_eq!(element["description"], "Search description");
        assert_eq!(element["placeholder"], "Search chatrooms, participants");
        assert_eq!(element["subrole"], "AXSearchField");
        assert_eq!(element["value"], "Search-like AXValue");
    }

    #[test]
    fn search_field_names_and_send_guard_negatives_keep_distinct_identities() {
        let placeholder_only = {
            let mut field = node(Some(0), "AXTextField", None, 1, None, None, vec![]);
            field.placeholder = Some(" Search chatrooms, participants ".into());
            element_entry(&field, None, None)
        };
        assert_eq!(
            placeholder_only["placeholder"],
            "Search chatrooms, participants"
        );
        assert!(placeholder_only.get("title").is_none());
        assert!(placeholder_only.get("description").is_none());
        assert!(placeholder_only.get("subrole").is_none());

        let subrole_only = {
            let mut field = node(Some(1), "AXTextField", None, 1, None, None, vec![]);
            field.subrole = Some(" AXSearchField ".into());
            element_entry(&field, None, None)
        };
        assert_eq!(subrole_only["subrole"], "AXSearchField");
        assert!(subrole_only.get("placeholder").is_none());

        let composer = {
            let mut field = node(
                Some(2),
                "AXTextArea",
                Some("Enter public message"),
                1,
                None,
                None,
                vec![],
            );
            field.placeholder = Some(" Message ".into());
            field.value = Some("Search chatrooms, participants".into());
            field.value_state = field.value.clone();
            element_entry(&field, None, None)
        };
        assert_eq!(composer["label"], "Enter public message");
        assert_eq!(composer["title"], "Enter public message");
        assert_eq!(composer["placeholder"], "Message");
        assert_eq!(composer["value"], "Search chatrooms, participants");
        assert!(composer.get("subrole").is_none());

        let unnamed = {
            let mut field = node(Some(3), "AXTextField", None, 1, None, None, vec![]);
            field.value = Some("Search chatrooms, participants".into());
            field.value_state = field.value.clone();
            element_entry(&field, None, None)
        };
        assert_eq!(unnamed["label"], "Search chatrooms, participants");
        assert_eq!(unnamed["value"], "Search chatrooms, participants");
        for key in ["title", "description", "placeholder", "subrole"] {
            assert!(
                unnamed.get(key).is_none(),
                "{key} must not come from AXValue"
            );
        }

        let send_button = element_entry(
            &node(
                Some(4),
                "AXButton",
                Some("Send"),
                1,
                None,
                Some([600.0, 800.0, 44.0, 32.0]),
                vec!["AXPress".into()],
            ),
            None,
            None,
        );
        assert_eq!(send_button["role"], "AXButton");
        assert_eq!(send_button["title"], "Send");
        assert_eq!(
            send_button["frame"],
            serde_json::json!({"x":600.0,"y":800.0,"w":44.0,"h":32.0})
        );
        for key in ["description", "placeholder", "subrole"] {
            assert!(send_button.get(key).is_none());
        }
    }

    #[test]
    fn elements_omit_degenerate_min_max_range() {
        // WebKit reports AXMinValue/AXMaxValue as 0.0/0.0 on non-range
        // controls (checkboxes, radios) — a degenerate range is omitted.
        let mut nodes = vec![node(
            Some(0),
            "AXCheckBox",
            Some("On"),
            0,
            None,
            None,
            vec![],
        )];
        nodes[0].min_value = Some(0.0);
        nodes[0].max_value = Some(0.0);
        let entry = &build_elements_array_with_token(&nodes, None)[0];
        assert!(entry.get("min").is_none(), "degenerate min must be omitted");
        assert!(entry.get("max").is_none(), "degenerate max must be omitted");
    }

    #[test]
    fn elements_value_state_falls_back_to_string_value() {
        // String-valued elements keep their `value` even with no value_state.
        let mut nodes = vec![node(Some(0), "AXComboBox", None, 0, None, None, vec![])];
        nodes[0].value = Some("Search".into());
        let entry = &build_elements_array_with_token(&nodes, None)[0];
        assert_eq!(entry["value"], "Search");
    }

    #[test]
    fn elements_omit_empty_value() {
        // An empty AXValue must not emit a `value` field (matches the other
        // optional fields' omit-when-absent contract).
        let mut nodes = vec![node(Some(0), "AXButton", Some("OK"), 0, None, None, vec![])];
        nodes[0].value = Some(String::new());
        let entry = &build_elements_array_with_token(&nodes, None)[0];
        assert!(entry.get("value").is_none(), "empty value must be omitted");
    }

    #[test]
    fn elements_omit_optional_fields_when_missing() {
        let nodes = vec![node(Some(0), "AXUnknown", None, 0, None, None, vec![])];
        let entry = &build_elements_array_with_token(&nodes, None)[0];
        assert!(
            entry.get("label").is_none(),
            "label must be omitted when title/value/desc/id are all empty"
        );
        assert!(
            entry.get("frame").is_none(),
            "frame must be omitted when no rect was captured"
        );
        assert!(
            entry.get("parent_index").is_none(),
            "parent_index must be omitted at the root"
        );
        assert_eq!(entry["role"], "AXUnknown");
        assert_eq!(entry["depth"], 0);
    }

    #[test]
    fn elements_label_fallback_chain() {
        // title missing → description → value → identifier
        let nodes = vec![
            node(Some(0), "AXButton", None, 0, None, None, vec![]),
            node(Some(1), "AXButton", None, 0, None, None, vec![]),
            node(Some(2), "AXButton", None, 0, None, None, vec![]),
        ];
        let mut nodes = nodes;
        nodes[0].description = Some("from-desc".into());
        nodes[1].value = Some("from-val".into());
        nodes[2].identifier = Some("from-id".into());
        let elements = build_elements_array_with_token(&nodes, None);
        assert_eq!(elements[0]["label"], "from-desc");
        assert_eq!(elements[1]["label"], "from-val");
        assert_eq!(elements[2]["label"], "from-id");
    }

    #[test]
    fn wave_400b_identifier_is_structured_independently_of_label() {
        let mut button = node(Some(0), "AXButton", Some("OK"), 0, None, None, vec![]);
        button.identifier = Some("  OKButton  ".into());
        let entry = &build_elements_array_with_token(&[button], None)[0];
        assert_eq!(entry["label"], "OK");
        assert_eq!(entry["identifier"], "OKButton");

        let mut blank = node(Some(1), "AXButton", None, 0, None, None, vec![]);
        blank.identifier = Some(" \n ".into());
        let entry = &build_elements_array_with_token(&[blank], None)[0];
        assert!(entry.get("identifier").is_none());
        assert!(entry.get("label").is_none());
    }

    #[test]
    fn wave_400b_structured_actions_use_custom_display_names() {
        let button = node(
            Some(0),
            "AXButton",
            Some("Next"),
            0,
            None,
            None,
            vec![
                "Name:Move Next\nTarget:0x0\nSelector:(null)".into(),
                "AXPress".into(),
            ],
        );
        let entry = &build_elements_array_with_token(&[button], None)[0];
        assert_eq!(entry["actions"], json!(["Move Next", "AXPress"]));
    }

    #[test]
    fn wave_400b_rows_inherit_the_first_descendant_text_without_crossing_rows() {
        let mut row = node(Some(0), "AXRow", None, 1, None, None, vec![]);
        row.owned_row_label = Some(Some("Sender".into()));
        let mut text = node(None, "AXStaticText", None, 2, Some(0), None, vec![]);
        text.value = Some("Sender".into());
        let next = node(Some(1), "AXRow", Some("Next row"), 1, None, None, vec![]);
        let nodes = vec![row, text, next];

        let public = build_elements_array_with_token(&nodes, None);
        assert_eq!(public[0]["label"], "Sender");
        assert_eq!(public[1]["label"], "Next row");

        let observed = build_observation_elements_array(&nodes);
        assert_eq!(observed[0]["label"], "Sender");
        assert_eq!(observed[1]["label"], "Sender");
        assert_eq!(observed[2]["label"], "Next row");
    }

    #[test]
    fn wave_400b_actionless_rows_stay_out_of_the_public_action_array() {
        let mut row = node(None, "AXCell", None, 1, None, None, vec![]);
        row.owned_row_label = Some(Some("Cell value".into()));
        let mut text = node(None, "AXTextField", None, 2, None, None, vec![]);
        text.description = Some("Cell value".into());
        let nodes = vec![row, text];
        assert!(build_elements_array_with_token(&nodes, None).is_empty());
        let observed = build_observation_elements_array(&nodes);
        assert_eq!(observed[0]["label"], "Cell value");
    }

    #[test]
    fn wave_400b_outline_rows_inherit_a_text_field_title() {
        let mut row = node(Some(0), "AXOutlineRow", None, 1, None, None, vec![]);
        row.owned_row_label = Some(Some("Outline value".into()));
        let text = node(
            None,
            "AXTextField",
            Some("Outline value"),
            2,
            Some(0),
            None,
            vec![],
        );
        let entry = &build_elements_array_with_token(&[row, text], None)[0];
        assert_eq!(entry["label"], "Outline value");
    }

    #[test]
    fn build_elements_array_with_token_emits_actions_when_present() {
        let nodes = vec![node(
            Some(0),
            "AXButton",
            Some("OK"),
            1,
            None,
            None,
            vec!["AXPress".to_owned(), "AXShowMenu".to_owned()],
        )];
        let entries = build_elements_array_with_token(&nodes, None);
        assert_eq!(entries[0]["actions"], json!(["AXPress", "AXShowMenu"]));
    }

    /// DSH-08: a walk of the matched window that finished without skipping a
    /// node proves its observation elements complete, so verify_state can
    /// answer `unsatisfied` instead of `unknown` for an absent control.
    /// Review round 5: in a verify read a scrollable area labelled only by its
    /// identifier keeps that label; the bar position is its structured value.
    #[test]
    fn a_verify_read_scroll_area_keeps_its_identifier_label() {
        let mut area = node(Some(0), "AXScrollArea", None, 1, None, None, vec![]);
        area.identifier = Some("editor-scroll".into());
        area.value_state = Some("0.000".into());
        let entry = element_entry(&area, None, None);
        assert_eq!(entry["label"], "editor-scroll");
        assert_eq!(entry["value"], "0.000");
    }

    #[test]
    fn a_finished_walk_proves_its_elements_complete() {
        let nodes = || {
            vec![
                node(Some(0), "AXButton", Some("OK"), 1, None, None, vec![]),
                node(None, "AXStaticText", Some("Saved"), 1, None, None, vec![]),
            ]
        };
        let finished = crate::ax::tree::TreeWalkResult::for_test(String::new(), nodes());
        assert!(super::elements_complete(Some(&finished), true, true));
        // An ordinary read compacts its rows, so it proves nothing.
        assert!(!super::elements_complete(Some(&finished), true, false));
        // Another surface, or no tree at all, proves nothing.
        assert!(!super::elements_complete(Some(&finished), false, true));
        assert!(!super::elements_complete(None, true, true));

        let mut skipped = crate::ax::tree::TreeWalkResult::for_test(String::new(), nodes());
        skipped.nodes_skipped = true;
        assert!(!super::elements_complete(Some(&skipped), true, true));

        let mut truncated = crate::ax::tree::TreeWalkResult::for_test(String::new(), nodes());
        truncated.truncated = true;
        assert!(!super::elements_complete(Some(&truncated), true, true));
    }

    #[test]
    fn build_elements_array_with_token_omits_actions_when_empty() {
        let nodes = vec![node(Some(0), "AXButton", Some("OK"), 1, None, None, vec![])];
        let entries = build_elements_array_with_token(&nodes, None);
        assert!(entries[0].get("actions").is_none());
    }

    #[test]
    fn build_elements_array_with_token_emits_element_token_per_row() {
        let cache = crate::ax::snapshot::Snapshots::new();
        let pid = 0x6abc_0001_i32;
        let nodes = vec![
            node(Some(0), "AXButton", Some("A"), 1, None, None, vec![]),
            node(Some(1), "AXButton", Some("B"), 1, None, None, vec![]),
            node(Some(2), "AXButton", Some("C"), 1, None, None, vec![]),
        ];
        let sid = cache.publish(pid, 9, crate::ax::snapshot::AxSnapshot::from_nodes(&nodes));
        let entries = build_elements_array_with_token(&nodes, Some(sid));
        assert_eq!(entries.len(), 3);
        // Every entry must have BOTH fields (additive contract).
        for e in &entries {
            assert!(
                e.get("element_index").is_some(),
                "element_index must remain"
            );
            let tok = e
                .get("element_token")
                .and_then(|v| v.as_str())
                .expect("element_token must be a string");
            assert!(tok.starts_with('s'), "token must use the 's' prefix: {tok}");
            assert!(tok.contains(':'), "token must be `s{{hex}}:{{idx}}`: {tok}");
        }
        for e in &entries {
            let idx = e["element_index"].as_u64().unwrap() as usize;
            let tok = e["element_token"].as_str().unwrap();
            let (resolved_idx, wid, _) = cache
                .resolve(pid, &serde_json::json!({ "element_token": tok }))
                .expect("token must resolve")
                .into_parts(None);
            assert_eq!(wid, Some(9));
            assert_eq!(resolved_idx, Some(idx));
        }
    }

    #[test]
    fn build_elements_array_with_token_observation_only_has_actions_no_token() {
        let nodes = vec![node(
            Some(0),
            "AXButton",
            Some("OK"),
            1,
            None,
            None,
            vec!["AXPress".to_owned(), "AXShowMenu".to_owned()],
        )];
        let entries = build_elements_array_with_token(&nodes, None);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["actions"], json!(["AXPress", "AXShowMenu"]));
        assert!(
            entries[0].get("element_token").is_none(),
            "observation-only entries must not emit unregistered element_token: {}",
            entries[0]
        );
    }

    #[test]
    fn a_model_sized_screenshot_defaults_to_jpeg_80_and_honours_what_the_caller_chose() {
        use cua_driver_core::image_utils::ScreenshotEncoding as E;
        let png = serde_json::json!("png");
        let jpeg = serde_json::json!("jpeg");
        let q90 = serde_json::json!(90);
        assert_eq!(screenshot_encoding(false, None, None), Ok(E::Png));
        assert_eq!(
            screenshot_encoding(true, None, None),
            Ok(E::Jpeg { quality: 80 })
        );
        assert_eq!(
            screenshot_encoding(true, None, Some(&q90)),
            Ok(E::Jpeg { quality: 90 })
        );
        assert_eq!(screenshot_encoding(true, Some(&png), None), Ok(E::Png));
        assert_eq!(
            screenshot_encoding(true, Some(&jpeg), None),
            Ok(E::Jpeg { quality: 85 }),
            "an explicit format keeps the format's own default quality"
        );
        assert!(screenshot_encoding(true, Some(&png), Some(&q90)).is_err());
    }

    #[test]
    fn the_schema_advertises_the_model_fit() {
        let props = &def().input_schema["properties"]["screenshot_fit"];
        assert_eq!(props["enum"], serde_json::json!(["native", "model"]));
    }
}

#[cfg(test)]
mod row_label_tests {
    use super::*;
    use crate::ax::tree::AXNode;

    fn row(index: usize, owned: Option<Option<&str>>) -> AXNode {
        let mut node = AXNode::for_test(Some(index), 0);
        node.role = "AXRow".into();
        node.owned_row_label = owned.map(|label| label.map(str::to_owned));
        node
    }

    fn text(value: &str, depth: usize) -> AXNode {
        let mut node = AXNode::for_test(None, 0);
        node.role = "AXStaticText".into();
        node.value = Some(value.into());
        node.depth = depth;
        node
    }

    #[test]
    fn new_rows_use_only_the_structurally_owned_label() {
        let nodes = vec![row(4, Some(Some("Applications"))), text("foreign", 1)];
        assert_eq!(inherited_row_label(&nodes, 0), Some("Applications"));
        let nodes = vec![row(4, Some(None)), text("foreign", 1)];
        assert_eq!(inherited_row_label(&nodes, 0), None);
    }

    #[test]
    fn rows_without_ownership_evidence_do_not_inherit() {
        let nodes = vec![row(4, None), text("legacy", 1)];
        assert_eq!(inherited_row_label(&nodes, 0), None);
    }

    #[test]
    fn a_text_node_never_borrows_a_token() {
        let nodes = vec![row(4, Some(Some("Applications"))), text("Applications", 1)];
        let entries = build_elements_array_with_token(&nodes, None);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["element_index"], 4);
        assert_eq!(entries[0]["label"], "Applications");
    }

    #[test]
    fn a_query_for_the_row_label_keeps_the_row_in_structured_elements() {
        let nodes = vec![row(4, Some(Some("Applications"))), text("Applications", 1)];
        let (nodes, markdown) = crate::ax::tree::test_fold_and_filter(nodes, "Applications");
        let entries = build_elements_array_with_token(&nodes, None);
        let entries = cua_driver_core::element_query::project_elements_for_query(
            entries,
            Some("Applications"),
            &markdown,
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["element_index"], 4);
        assert_eq!(entries[0]["label"], "Applications");
    }
}

#[cfg(test)]
mod evidence_refactor_output_tests;

#[cfg(test)]
mod completeness_output_tests {
    use super::*;
    use crate::ax::tree::verify_assertion_requested;
    use serde_json::json;

    #[test]
    fn verified_query_projection_never_asserts_complete() {
        for query in [Some("Beta"), Some("")] {
            assert!(!verify_assertion_requested(true, false, false, query));
        }
        assert!(verify_assertion_requested(true, false, false, None));
        assert!(!verify_assertion_requested(false, false, false, None));
        assert!(!verify_assertion_requested(true, true, false, None));
        assert!(!verify_assertion_requested(true, false, true, None));
        let tree = crate::ax::tree::verify_output_fixture(Some("Window"), false);
        let elements = build_observation_elements_array(&tree.nodes);
        let projected = cua_driver_core::element_query::project_elements_for_query(
            elements,
            Some("Window"),
            &tree.tree_markdown,
        );
        assert!(!projected.is_empty());
        let mut payload = tree_output_fields(
            91001,
            42,
            tree.nodes.len(),
            projected.len(),
            elements_complete(Some(&tree), true, true),
            tree.tree_markdown.clone(),
            projected,
            true,
            Some(&tree),
            None,
            42,
            None,
        );
        let context = cua_driver_core::window_state_view::ViewContext {
            session: None,
            pid: 42,
            window_id: 91001,
            key: cua_driver_core::window_state_view::ViewKey {
                query: Some("Window".into()),
                max_elements: 100,
                max_depth: None,
            },
            focus_probe: None,
        };
        let options = cua_driver_core::window_state_view::ViewOptions::from_args(
            &json!({"tree_format":"both"}),
        )
        .unwrap();
        let mut content = response_content(91001, 42, Some(&tree), None, false);
        cua_driver_core::window_state_view::apply(&options, &context, &mut content, &mut payload);
        assert_eq!(payload["observation_complete"], false);
        assert_eq!(
            payload["observation_incomplete_reasons"],
            json!([{"kind":"unknown", "detail":"not_asserted"}])
        );
        assert!(!payload["elements"].as_array().unwrap().is_empty());
        assert!(payload["tree_markdown"]
            .as_str()
            .unwrap()
            .contains("Window"));
    }

    #[test]
    fn verify_output_uses_final_walk_outcome() {
        for failure in [false, true] {
            let tree = crate::ax::tree::verify_output_fixture(None, failure);
            let elements = build_observation_elements_array(&tree.nodes);
            let payload = tree_output_fields(
                91002,
                42,
                tree.nodes.len(),
                elements.len(),
                elements_complete(Some(&tree), true, true),
                tree.tree_markdown.clone(),
                elements,
                false,
                Some(&tree),
                None,
                42,
                None,
            );
            assert_eq!(payload["observation_complete"], !failure);
            if failure {
                assert!(payload["observation_incomplete_reasons"]
                    .as_array()
                    .unwrap()
                    .contains(&json!({"kind":"provider_failure", "detail":"untrusted_provider"})));
            } else {
                assert_eq!(payload["observation_incomplete_reasons"], json!([]));
            }
        }
    }

    fn since_pair(window: u64, first_meta: Value, next_meta: Value) -> Value {
        use cua_driver_core::window_state_view::{self, ViewContext, ViewKey, ViewOptions};
        let context = ViewContext {
            session: None,
            pid: 42,
            window_id: window,
            key: ViewKey {
                query: None,
                max_elements: 100,
                max_depth: None,
            },
            focus_probe: None,
        };
        let make = |snapshot, metadata: Value| {
            let mut payload = tree_output_fields(
                window as u32,
                42,
                1,
                1,
                false,
                "- [0] AXButton \"Open\"\n".into(),
                vec![json!({"element_index":0, "role":"AXButton", "label":"Open"})],
                false,
                None,
                Some(snapshot),
                42,
                None,
            );
            for (key, value) in metadata.as_object().unwrap() {
                payload[key] = value.clone();
            }
            payload
        };
        let base = (window as u32) << 4;
        let mut first = make(base, first_meta);
        let mut first_content = vec![Content::text("first")];
        window_state_view::apply(
            &ViewOptions::from_args(&json!({"tree_format":"both"})).unwrap(),
            &context,
            &mut first_content,
            &mut first,
        );
        let mut next = make(base + 1, next_meta);
        let mut next_content = vec![Content::text("next")];
        window_state_view::apply(&ViewOptions::from_args(&json!({
            "tree_format":"both", "since":cua_driver_core::element_token::format_snapshot_id(base)
        })).unwrap(), &context, &mut next_content, &mut next);
        next
    }

    #[test]
    fn completeness_only_change_is_a_since_diff() {
        let output = since_pair(
            91011,
            json!({"observation_complete":false, "observation_incomplete_reasons":[]}),
            json!({"observation_complete":true, "observation_incomplete_reasons":[]}),
        );
        assert_eq!(output["since_status"], "diff");
        assert!(output["tree_diff"]
            .as_str()
            .unwrap()
            .contains("observation_complete"));
    }

    #[test]
    fn reason_only_change_is_a_since_diff() {
        let output = since_pair(
            91012,
            json!({"observation_complete":false, "observation_incomplete_reasons":[{"kind":"budget", "detail":"node_budget"}]}),
            json!({"observation_complete":false, "observation_incomplete_reasons":[{"kind":"budget", "detail":"time_budget"}]}),
        );
        assert_eq!(output["since_status"], "diff");
        assert!(output["tree_diff"]
            .as_str()
            .unwrap()
            .contains("time_budget"));
    }

    #[test]
    fn scope_exclusion_only_change_is_a_since_diff() {
        let output = since_pair(
            91013,
            json!({}),
            json!({"observation_scope_exclusions":[{"kind":"closed_menus_not_expanded", "element_indices":[0]}]}),
        );
        assert_eq!(output["since_status"], "diff");
        assert!(output["tree_diff"]
            .as_str()
            .unwrap()
            .contains("observation_scope_exclusions"));
    }

    #[test]
    fn unchanged_completeness_is_no_change() {
        let metadata = json!({"observation_complete":false, "observation_incomplete_reasons":[{"kind":"unknown", "detail":"not_asserted"}]});
        let output = since_pair(91014, metadata.clone(), metadata);
        assert_eq!(output["since_status"], "no_change");
    }

    #[test]
    fn tokens_indices_and_legacy_fields_are_unchanged() {
        let (tree, _) = crate::ax::tree::evidence_output_fixture(true, true);
        let elements = build_elements_array_with_token(&tree.nodes, Some(7));
        let elements = cua_driver_core::element_query::project_elements_for_query(
            elements,
            Some("Beta"),
            &tree.tree_markdown,
        );
        let payload = tree_output_fields(
            99,
            42,
            4,
            elements.len(),
            false,
            tree.tree_markdown.clone(),
            elements,
            true,
            Some(&tree),
            Some(7),
            42,
            None,
        );
        assert_eq!(payload["snapshot_id"], "s00000007");
        assert_eq!(payload["element_count"], 4);
        assert_eq!(payload["filtered_element_count"], 2);
        assert_eq!(payload["elements"][0]["element_token"], "s00000007:0");
        assert_eq!(payload["elements"][1]["element_token"], "s00000007:3");
        assert_eq!(payload["elements"][1]["element_index"], 3);
        assert_eq!(payload["tree_markdown"], tree.tree_markdown);
        assert!(payload.get("_note").is_some());
    }

    #[test]
    fn query_full_output_display_only_keep_typed_reasons() {
        use cua_driver_core::window_state_view::{self, ViewContext, ViewKey, ViewOptions};
        let tree = crate::ax::tree::evidence_deadline_fixture();
        for args in [
            json!({"query":"Window", "tree_format":"both"}),
            json!({"full_output":true}),
            json!({"display_only":true, "include_accessibility_tree":false}),
        ] {
            let mut payload = tree_output_fields(
                99,
                42,
                0,
                0,
                false,
                tree.tree_markdown.clone(),
                vec![],
                args.get("query").is_some(),
                Some(&tree),
                None,
                42,
                None,
            );
            if args["display_only"] == true {
                window_state_view::mark_display_only(&mut payload);
            }
            let context = ViewContext {
                session: None,
                pid: 42,
                window_id: 99,
                key: ViewKey {
                    query: None,
                    max_elements: 100,
                    max_depth: None,
                },
                focus_probe: None,
            };
            let mut content = vec![Content::text("partial")];
            window_state_view::apply(
                &ViewOptions::from_args(&args).unwrap(),
                &context,
                &mut content,
                &mut payload,
            );
            assert_eq!(payload["observation_complete"], false);
            assert!(
                payload["observation_incomplete_reasons"]
                    .as_array()
                    .unwrap()
                    .contains(&json!({"kind":"budget", "detail":"time_budget"})),
                "args={args}: {payload}"
            );
        }
    }

    #[test]
    fn failed_setup_success_has_substantive_reason_not_only_not_asserted() {
        let tree = crate::ax::tree::failed_setup_output_fixture();
        let payload = tree_output_fields(
            99,
            42,
            0,
            0,
            false,
            tree.tree_markdown.clone(),
            vec![],
            false,
            Some(&tree),
            None,
            42,
            None,
        );
        assert_eq!(payload["observation_complete"], false);
        assert!(payload["observation_incomplete_reasons"]
            .as_array()
            .unwrap()
            .contains(
                &json!({"kind":"provider_failure", "detail":"enumeration_error_unclassified"})
            ));
    }

    #[test]
    fn scope_exclusion_owner_maps_after_deferred_renumbering() {
        let (mut tree, _) = crate::ax::tree::evidence_output_fixture(true, true);
        let owner = tree
            .nodes
            .iter()
            .find(|node| node.element_ptr == 4)
            .unwrap();
        assert_eq!(owner.element_index, Some(3));
        let mut budget = cua_driver_core::walk_budget::WalkBudget::nodes_only(100);
        budget.record_scope_exclusion(
            cua_driver_contract::ScopeExclusionKind::ClosedMenusNotExpanded,
            Some(4),
        );
        tree.walk = budget.outcome();
        let elements = build_elements_array_with_token(&tree.nodes, Some(7));
        let elements = cua_driver_core::element_query::project_elements_for_query(
            elements,
            Some("Beta"),
            &tree.tree_markdown,
        );
        assert!(elements.iter().any(|entry| entry["element_index"] == 3));
        let payload = tree_output_fields(
            99,
            42,
            4,
            elements.len(),
            false,
            tree.tree_markdown.clone(),
            elements,
            true,
            Some(&tree),
            Some(7),
            42,
            None,
        );
        assert_eq!(
            payload["observation_scope_exclusions"],
            json!([{
                "kind":"closed_menus_not_expanded", "element_indices":[3]
            }])
        );
    }

    fn exclusion_output(owners: &[u64], returned: &[u64]) -> Value {
        let nodes = vec![
            crate::ax::tree::AXNode::for_test(Some(1), 10),
            crate::ax::tree::AXNode::for_test(Some(3), 20),
        ];
        let mut tree = crate::ax::tree::TreeWalkResult::for_test(String::new(), nodes);
        let mut budget = cua_driver_core::walk_budget::WalkBudget::nodes_only(100);
        for &owner in owners {
            budget.record_scope_exclusion(
                cua_driver_contract::ScopeExclusionKind::ClosedMenusNotExpanded,
                Some(owner),
            );
        }
        tree.walk = budget.outcome();
        let elements = returned
            .iter()
            .map(|index| json!({"element_index": index}))
            .collect::<Vec<_>>();
        tree_output_fields(
            99,
            42,
            2,
            elements.len(),
            false,
            String::new(),
            elements,
            false,
            Some(&tree),
            None,
            42,
            None,
        )
    }

    #[test]
    fn dropped_or_unmapped_owner_preserves_exclusion_with_unknown_ownership() {
        for owners in [vec![10, 20], vec![10, 99]] {
            let payload = exclusion_output(&owners, &[1]);
            assert_eq!(
                payload["observation_scope_exclusions"],
                json!([{
                    "kind":"closed_menus_not_expanded"
                }])
            );
            assert_eq!(payload["observation_complete"], false);
        }
    }

    #[test]
    fn multiple_exclusions_deduplicate_final_owner_indices() {
        let payload = exclusion_output(&[20, 10, 20], &[1, 3]);
        assert_eq!(
            payload["observation_scope_exclusions"],
            json!([{
                "kind":"closed_menus_not_expanded", "element_indices":[1, 3]
            }])
        );
    }

    #[test]
    fn owner_mapping_uses_final_projected_elements_only() {
        let payload = exclusion_output(&[20], &[1]);
        assert_eq!(
            payload["observation_scope_exclusions"],
            json!([{
                "kind":"closed_menus_not_expanded"
            }])
        );
        let returned = exclusion_output(&[20], &[3]);
        assert_eq!(
            returned["observation_scope_exclusions"],
            json!([{
                "kind":"closed_menus_not_expanded", "element_indices":[3]
            }])
        );
    }

    #[test]
    fn no_walk_success_modes_report_explicit_false() {
        for args in [
            json!({"include_accessibility_tree": false}),
            json!({"include_accessibility_tree": false, "full_output": true}),
            json!({"include_accessibility_tree": false, "display_only": true}),
            json!({"include_accessibility_tree": false, "display_only": true, "full_output": true}),
        ] {
            assert!(!wants_tree(&args));
            let mut payload = tree_output_fields(
                99,
                42,
                0,
                0,
                false,
                String::new(),
                vec![],
                false,
                None,
                None,
                42,
                None,
            );
            if cua_driver_core::window_state_view::display_only(&args).unwrap() {
                cua_driver_core::window_state_view::mark_display_only(&mut payload);
            }
            let options =
                cua_driver_core::window_state_view::ViewOptions::from_args(&args).unwrap();
            let context = cua_driver_core::window_state_view::ViewContext {
                session: None,
                pid: 42,
                window_id: 99,
                key: cua_driver_core::window_state_view::ViewKey {
                    query: None,
                    max_elements: 100,
                    max_depth: None,
                },
                focus_probe: None,
            };
            cua_driver_core::window_state_view::apply(&options, &context, &mut [], &mut payload);
            assert_eq!(payload["observation_complete"], false, "args={args}");
            assert_eq!(
                payload["observation_incomplete_reasons"],
                json!([{"kind":"unknown", "detail":"not_asserted"}]),
                "args={args}"
            );
        }
    }
}

#[cfg(test)]
mod canonical_output_tests {
    use super::*;

    #[test]
    fn ordinary_button_emits_canonical_role() {
        let (node, _) = crate::ax::tree::canonical_test_node(false, None);
        let entry = element_entry(&node, None, None);
        assert_eq!(entry["role_canonical"], "button");
    }

    #[test]
    fn disabled_control_emits_disabled_state() {
        let (node, _) = crate::ax::tree::canonical_test_node(false, Some(false));
        let entry = element_entry(&node, None, None);
        assert_eq!(entry["states"], serde_json::json!(["disabled"]));
    }

    #[test]
    fn secure_field_emits_secure_without_value_request() {
        let (node, trace) = crate::ax::tree::canonical_test_node(true, None);
        assert!(!trace.iter().any(|item| item == "value 1"));
        let entry = element_entry(&node, None, None);
        assert_eq!(entry["states"], serde_json::json!(["secure"]));
    }

    #[test]
    fn focused_observation_reaches_states_after_merge() {
        let (node, _) = crate::ax::tree::canonical_test_node(false, None);
        let mut elements = build_elements_array_with_token(&[node], None);
        apply_selection_observation(
            &mut elements,
            &[(0, serde_json::json!({"focused": true}))].into(),
        );
        assert_eq!(elements[0]["states"], serde_json::json!(["focused"]));
    }

    #[test]
    fn omission_empty_and_existing_json_compatibility() {
        let (mut node, _) = crate::ax::tree::canonical_test_node(false, None);
        let mut entry = element_entry(&node, None, None);
        assert_eq!(entry["states"], serde_json::json!([]));
        entry.as_object_mut().unwrap().remove("role_canonical");
        entry.as_object_mut().unwrap().remove("states");
        assert_eq!(
            entry,
            serde_json::json!({"role":"AXButton", "depth":0, "element_index":0, "label":"Example", "title":"Example", "actions":["AXPress"]})
        );
        node.canonical = Default::default();
        let entry = element_entry(&node, None, None);
        assert!(entry.get("states").is_none());
        assert!(entry.get("role_canonical").is_none());
    }

    #[test]
    fn batch_and_settable_are_each_called_at_most_once() {
        let (node, trace) = crate::ax::tree::canonical_walk_and_collect();
        let entry = element_entry(&node, None, None);
        assert_eq!(entry["role_canonical"], "button");
        assert_eq!(entry["states"], serde_json::json!(["required"]));
        assert_eq!(trace.iter().filter(|s| s.starts_with("batch ")).count(), 1);
        let (_, trace) = crate::ax::tree::canonical_metadata_fixture("AXTextField", "ok");
        assert_eq!(trace.iter().filter(|s| s.starts_with("batch ")).count(), 1);
        assert_eq!(
            trace
                .iter()
                .filter(|s| s.starts_with("value_settable "))
                .count(),
            1
        );
        assert!(!trace.iter().any(|s| s.starts_with("value ")));
        let (e, trace) = crate::ax::tree::canonical_metadata_fixture("AXButton", "failure");
        assert_eq!(trace.iter().filter(|s| s.starts_with("batch ")).count(), 1);
        assert!(matches!(
            e.states.attributes[0],
            crate::ax::vocabulary::Observation::Failed(_)
        ));
        assert!(!trace.iter().any(|s| s.starts_with("value_settable ")));
        let (_, trace) = crate::ax::tree::canonical_metadata_fixture("AXTextField", "reuse");
        assert!(!trace.iter().any(|s| s.starts_with("value_settable ")));
        let (e, _) = crate::ax::tree::canonical_metadata_fixture("AXButton", "mixed");
        let states =
            crate::ax::vocabulary::canonical_states("AXButton", &e, None, None, false).unwrap();
        assert_eq!(
            states,
            vec![
                cua_driver_contract::State::Invalid,
                cua_driver_contract::State::Haspopup
            ]
        );
        let (e, _) = crate::ax::tree::canonical_metadata_fixture("AXButton", "numeric");
        assert!(matches!(
            e.states.attributes[0],
            crate::ax::vocabulary::Observation::WrongType
        ));
        assert_eq!(
            crate::ax::vocabulary::canonical_states("AXButton", &e, None, None, false),
            Some(vec![cua_driver_contract::State::Required])
        );
        let (e, trace) =
            crate::ax::tree::canonical_metadata_fixture("AXTextField", "late_settable");
        assert_eq!(
            trace
                .iter()
                .filter(|s| s.starts_with("value_settable "))
                .count(),
            1
        );
        assert!(matches!(
            e.states.value_settable,
            crate::ax::vocabulary::Observation::Expired
        ));
    }

    #[test]
    fn no_metadata_read_after_deadline() {
        let (e, trace) = crate::ax::tree::canonical_metadata_fixture("AXTextField", "before");
        assert!(!trace
            .iter()
            .any(|s| s.starts_with("batch ") || s.starts_with("value_settable ")));
        assert!(matches!(
            e.states.attributes[0],
            crate::ax::vocabulary::Observation::Expired
        ));
        let (e, _) = crate::ax::tree::canonical_metadata_fixture("AXTextField", "reuse_late");
        assert!(matches!(
            e.states.value_settable,
            crate::ax::vocabulary::Observation::Expired
        ));
    }

    #[test]
    fn late_batch_is_discarded_and_query_projection_is_preserved() {
        let (e, trace) = crate::ax::tree::canonical_metadata_fixture("AXTextField", "late");
        assert_eq!(trace.iter().filter(|s| s.starts_with("batch ")).count(), 1);
        assert!(!trace.iter().any(|s| s.starts_with("value_settable ")));
        assert!(matches!(
            e.states.attributes[0],
            crate::ax::vocabulary::Observation::Expired
        ));
        let (node, _) = crate::ax::tree::canonical_test_node(false, None);
        let entries = build_elements_array_with_token(&[node], None);
        let projected = cua_driver_core::element_query::project_elements_for_query(
            entries.clone(),
            Some("Example"),
            "- [0] AXButton \"Example\"\n",
        );
        assert_eq!(projected, entries);

        use cua_driver_core::window_state_view::{apply, ViewContext, ViewKey, ViewOptions};
        let md = "- [0] AXButton \"Example\"\n";
        let ctx = ViewContext {
            session: None,
            pid: 91811,
            window_id: 81811,
            key: ViewKey {
                query: None,
                max_elements: 100,
                max_depth: None,
            },
            focus_probe: None,
        };
        let first_id = "s34ab1801";
        let second_id = "s34ab1802";
        let mut first = serde_json::json!({"window_id":81811,"pid":91811,"snapshot_id":first_id,"tree_markdown":md,"elements":entries});
        apply(
            &ViewOptions::from_args(&serde_json::json!({"tree_format":"elements"})).unwrap(),
            &ctx,
            &mut [],
            &mut first,
        );
        let mut changed = projected;
        changed[0]["states"] = serde_json::json!(["disabled"]);
        let mut second = serde_json::json!({"window_id":81811,"pid":91811,"snapshot_id":second_id,"tree_markdown":md,"elements":changed});
        apply(
            &ViewOptions::from_args(
                &serde_json::json!({"since":first_id,"tree_format":"elements"}),
            )
            .unwrap(),
            &ctx,
            &mut [],
            &mut second,
        );
        assert_eq!(second["since_status"], "no_change");
        assert_eq!(
            second["elements"][0]["states"],
            serde_json::json!(["disabled"])
        );
    }

    #[test]
    fn get_window_state_emits_value_free_redaction_summary_only_when_redacted() {
        fn make_node(
            role: &str,
            subrole: Option<&str>,
            title: Option<&str>,
            value: Option<&str>,
        ) -> crate::ax::tree::AXNode {
            crate::ax::tree::AXNode {
                owned_row_label: None,
                canonical: Default::default(),
                element_index: Some(0),
                role: role.into(),
                title: title.map(str::to_owned),
                value: value.map(str::to_owned),
                description: None,
                placeholder: None,
                subrole: subrole.map(str::to_owned),
                identifier: None,
                help: None,
                actions: vec![],
                custom_actions: vec![],
                element_ptr: 0,
                depth: 0,
                parent_element_index: None,
                frame: None,
                value_state: value.map(str::to_owned),
                value_description: None,
                min_value: None,
                max_value: None,
                enabled: Some(true),
                selected: None,
                url: None,
                in_web_content: false,
            }
        }

        // Plain tree: no redacted fields -> `redaction` key omitted.
        let plain_tree = crate::ax::tree::TreeWalkResult {
            tree_markdown: "- [0] AXTextField \"Search\" = \"hello\"\n".into(),
            nodes: vec![make_node("AXTextField", None, Some("Search"), Some("hello"))],
            truncated: false,
            nodes_skipped: false,
            depth_truncated: false,
            walk: cua_driver_core::walk_budget::WalkBudget::new(1000, 100).outcome(),
            window_scope: Some(crate::ax::window_scope::WindowScope::Matched),
            ax_enumeration: None,
            offscreen_rows: vec![],
        };
        let plain_out = tree_output_fields(
            10,
            100,
            1,
            1,
            true,
            plain_tree.tree_markdown.clone(),
            vec![],
            false,
            Some(&plain_tree),
            None,
            100,
            None,
        );
        assert!(plain_out.get("redaction").is_none());

        // Redacted tree: deduplicated value-free summary emitted and contract-valid.
        let secret_sentinel = "NEVER_LEAK_SECRET_TOKEN_994411";
        let redacted_tree = crate::ax::tree::TreeWalkResult {
            tree_markdown: "- [0] AXTextField = \"[redacted]\"\n".into(),
            nodes: vec![
                make_node(
                    "AXTextField",
                    Some("AXSecureTextField"),
                    Some("Password"),
                    Some("[redacted]"),
                ),
                make_node(
                    "AXTextField",
                    Some("AXSecureTextField"),
                    Some("Confirm Password"),
                    Some("[redacted]"),
                ),
                make_node(
                    "AXTextField",
                    None,
                    Some("One-time code"),
                    Some("[redacted]"),
                ),
            ],
            truncated: false,
            nodes_skipped: false,
            depth_truncated: false,
            walk: cua_driver_core::walk_budget::WalkBudget::new(1000, 100).outcome(),
            window_scope: Some(crate::ax::window_scope::WindowScope::Matched),
            ax_enumeration: None,
            offscreen_rows: vec![],
        };
        let redacted_elements: Vec<Value> = redacted_tree
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let mut node = n.clone();
                node.element_index = Some(i);
                element_entry(&node, None, None)
            })
            .collect();
        let redacted_out = tree_output_fields(
            10,
            100,
            3,
            3,
            true,
            redacted_tree.tree_markdown.clone(),
            redacted_elements,
            false,
            Some(&redacted_tree),
            None,
            100,
            None,
        );
        assert_eq!(
            redacted_out["redaction"],
            serde_json::json!({
                "redacted_count": 3,
                "rules": ["otp_code", "secure_field"]
            })
        );
        let serialized = serde_json::to_string(&redacted_out).unwrap();
        assert!(!serialized.contains(secret_sentinel));
        assert!(
            cua_driver_contract::validate_success_output("get_window_state", redacted_out).unwrap(),
            "get_window_state output with additive redaction summary must satisfy contract schema"
        );
    }

    #[test]
    fn additive_tree_diff_compact_and_settle_inputs_are_advertised() {
        let props = &def().input_schema["properties"];
        assert_eq!(props["diff_from_snapshot_id"]["type"], "string");
        assert_eq!(props["compact_tree"]["type"], "boolean");
        assert_eq!(props["settle_before_read_ms"]["type"], "integer");
        assert_eq!(props["settle_before_read_ms"]["minimum"], 0);
        assert_eq!(props["settle_before_read_ms"]["maximum"], 500);
        assert_eq!(parse_settle_before_read_ms(None), Ok(0));
        assert_eq!(
            parse_settle_before_read_ms(Some(&serde_json::json!(900))),
            Ok(500)
        );
        assert!(parse_settle_before_read_ms(Some(&serde_json::json!(-1))).is_err());
        assert_eq!(
            crate::ax::settle::settle_target_ax(0, 0, false),
            crate::ax::settle::SettleOutcome::Quiet {
                elapsed_ms: 0,
                events_seen: 0
            }
        );
    }

    #[test]
    fn compact_tree_preserves_indexed_nodes_and_incomplete_reasons() {
        let mut budget = cua_driver_core::walk_budget::WalkBudget::new(1000, 100);
        budget.record_skip(cua_driver_contract::IncompleteReason {
            kind: cua_driver_contract::IncompleteReasonKind::PolicyOmission,
            detail: cua_driver_contract::IncompleteReasonDetail::Offscreen,
        });
        let make = |role: &str, depth: usize, index: Option<usize>, title: Option<&str>| {
            crate::ax::tree::AXNode {
                owned_row_label: None,
                canonical: crate::ax::vocabulary::CanonicalEvidence::default(),
                element_index: index,
                role: role.to_owned(),
                title: title.map(str::to_owned),
                value: None,
                description: None,
                placeholder: None,
                subrole: None,
                identifier: None,
                help: None,
                actions: index.map(|_| vec!["AXPress".to_owned()]).unwrap_or_default(),
                custom_actions: Vec::new(),
                element_ptr: 0,
                depth,
                parent_element_index: None,
                frame: Some([0.0, 0.0, 80.0, 24.0]),
                value_state: None,
                value_description: None,
                min_value: None,
                max_value: None,
                enabled: Some(true),
                selected: None,
                url: None,
                in_web_content: false,
            }
        };
        let mut tree = crate::ax::tree::TreeWalkResult {
            tree_markdown: String::new(),
            nodes: vec![
                make("AXGroup", 0, None, None),
                make("AXImage", 1, None, None),
                make("AXButton", 1, Some(1), Some("Submit")),
            ],
            truncated: false,
            nodes_skipped: true,
            depth_truncated: false,
            walk: budget.outcome(),
            window_scope: Some(crate::ax::window_scope::WindowScope::Matched),
            ax_enumeration: None,
            offscreen_rows: Vec::new(),
        };
        let stats = crate::ax::tree::apply_compact_tree(&mut tree, None);
        assert!(stats.total_removed() >= 2);
        assert_eq!(tree.nodes.len(), 1);
        assert_eq!(tree.nodes[0].element_index, Some(1));
        assert!(tree.nodes_skipped);
        let out = tree_output_fields(
            10,
            100,
            1,
            1,
            false,
            tree.tree_markdown.clone(),
            Vec::new(),
            false,
            Some(&tree),
            None,
            100,
            None,
        );
        assert!(
            out["observation_incomplete_reasons"]
                .as_array()
                .is_some_and(|arr| !arr.is_empty()),
            "compact_tree must preserve observation_incomplete_reasons: {out:?}"
        );
        assert!(tree.tree_markdown.contains("[1] AXButton \"Submit\""));
    }

    #[test]
    fn stateful_tree_diff_outputs_satisfy_get_window_state_contract() {
        let store = cua_driver_core::tree_diff::SnapshotBaselineStore::with_capacity(8);
        let scope = cua_driver_core::tree_diff::BaselineScopeKey {
            session_id: Some("sess-a".to_owned()),
            pid: 100,
            window_id: 10,
            root_element_token: None,
            query: None,
            compact_tree: false,
            generation: 0,
        };
        let build_md = |label: &str| {
            let mut rows = vec!["- [1] AXWindow \"Editor\"".to_owned()];
            for i in 2..=18 {
                if i == 9 {
                    rows.push(format!("  - [{i}] AXButton \"{label}\""));
                } else {
                    rows.push(format!(
                        "  - [{i}] AXButton \"Toolbar Action Button Number {i}\""
                    ));
                }
            }
            rows.join("\n")
        };
        let md1 = build_md("Save Draft");
        let md2 = build_md("Saved");
        let mut content1 = vec![Content::text(format!("window_id=10 pid=100\n\n{md1}"))];
        let mut out1 = tree_output_fields(
            10,
            100,
            0,
            0,
            true,
            md1.clone(),
            Vec::new(),
            false,
            None,
            Some(1),
            100,
            None,
        );
        apply_stateful_tree_diff(
            &store,
            None,
            "s1",
            scope.clone(),
            &md1,
            true,
            &mut content1,
            &mut out1,
        );
        assert!(out1.get("diff").is_none());

        let mut content2 = vec![Content::text(format!("window_id=10 pid=100\n\n{md2}"))];
        let mut out2 = tree_output_fields(
            10,
            100,
            0,
            0,
            true,
            md2.clone(),
            Vec::new(),
            false,
            None,
            Some(2),
            100,
            None,
        );
        apply_stateful_tree_diff(
            &store,
            Some("s1"),
            "s2",
            scope.clone(),
            &md2,
            true,
            &mut content2,
            &mut out2,
        );
        assert_eq!(out2["diff_base_snapshot_id"], "s1");
        assert!(out2["diff"].is_object());
        assert!(out2.get("diff_fallback_reason").is_none());
        assert!(
            cua_driver_contract::validate_success_output("get_window_state", out2).unwrap(),
            "get_window_state output with additive diff must satisfy contract schema"
        );

        // Consumed s1 triggers fallback with diff_fallback_reason.
        let mut content3 = vec![Content::text(format!("window_id=10 pid=100\n\n{md2}"))];
        let mut out3 = tree_output_fields(
            10,
            100,
            0,
            0,
            true,
            md2.clone(),
            Vec::new(),
            false,
            None,
            Some(3),
            100,
            None,
        );
        apply_stateful_tree_diff(
            &store,
            Some("s1"),
            "s3",
            scope,
            &md2,
            true,
            &mut content3,
            &mut out3,
        );
        assert_eq!(out3["diff_base_snapshot_id"], "s1");
        assert_eq!(out3["diff_fallback_reason"], "unknown_base");
        assert!(out3.get("diff").is_none());
        assert!(
            cua_driver_contract::validate_success_output("get_window_state", out3).unwrap(),
            "get_window_state output with diff_fallback_reason must satisfy contract schema"
        );
    }

    #[test]
    fn chromium_web_wake_retry_triggers_only_on_empty_chromium_web_area() {
        let empty_web_node = crate::ax::tree::AXNode {
            owned_row_label: None,
            canonical: crate::ax::vocabulary::CanonicalEvidence::default(),
            element_index: None,
            role: "AXWebArea".to_owned(),
            title: None,
            value: None,
            description: None,
            placeholder: None,
            subrole: None,
            identifier: None,
            help: None,
            actions: Vec::new(),
            custom_actions: Vec::new(),
            element_ptr: 0,
            depth: 1,
            parent_element_index: None,
            frame: None,
            value_state: None,
            value_description: None,
            min_value: None,
            max_value: None,
            enabled: Some(true),
            selected: None,
            url: None,
            in_web_content: true,
        };
        let tree = crate::ax::tree::TreeWalkResult {
            tree_markdown: String::new(),
            nodes: vec![empty_web_node],
            truncated: false,
            nodes_skipped: false,
            depth_truncated: false,
            walk: cua_driver_core::walk_budget::WalkBudget::new(1000, 100).outcome(),
            window_scope: Some(crate::ax::window_scope::WindowScope::Matched),
            ax_enumeration: None,
            offscreen_rows: Vec::new(),
        };
        assert!(should_retry_chromium_web_wake(&tree, true));
        assert!(!should_retry_chromium_web_wake(&tree, false));

        // Electron/Chromium chrome-only walk (AXWindow + buttons, no AXWebArea yet)
        // also warrants one wake retry (`P-D04`), whereas a populated AXWebArea does not.
        let mut window_only = tree.nodes[0].clone();
        window_only.role = "AXWindow".to_owned();
        let chrome_only_tree = crate::ax::tree::TreeWalkResult {
            nodes: vec![window_only.clone()],
            ..tree
        };
        assert!(should_retry_chromium_web_wake(&chrome_only_tree, true));

        let mut web_root = window_only.clone();
        web_root.role = "AXWebArea".to_owned();
        web_root.depth = 1;
        let mut web_child = window_only;
        web_child.role = "AXStaticText".to_owned();
        web_child.depth = 2;
        let populated_tree = crate::ax::tree::TreeWalkResult {
            nodes: vec![web_root, web_child],
            ..chrome_only_tree
        };
        assert!(!should_retry_chromium_web_wake(&populated_tree, true));
    }

    #[test]
    fn caret_query_schema_parsing_and_contract_output() {
        let props = &def().input_schema["properties"];
        assert_eq!(props["caret_query"]["type"], "object");
        let parsed = parse_caret_query(Some(&serde_json::json!({
            "element_index": 2,
            "char_index": 5,
            "char_length": 1
        })))
        .unwrap()
        .unwrap();
        assert_eq!(parsed.element_index, Some(2));
        assert_eq!(parsed.char_index, Some(5));
        assert_eq!(parsed.char_length, 1);

        struct MockSrc;
        impl crate::ax::text_geometry::TextGeometrySource for MockSrc {
            fn range_for_position(
                &self,
                _x: f64,
                _y: f64,
            ) -> Result<(usize, usize), crate::ax::text_geometry::TextGeometryError> {
                Ok((5, 1))
            }
            fn bounds_for_range(
                &self,
                _location: usize,
                _length: usize,
            ) -> Result<
                crate::ax::text_geometry::TextRect,
                crate::ax::text_geometry::TextGeometryError,
            > {
                Ok(crate::ax::text_geometry::TextRect {
                    x: 120.0,
                    y: 240.0,
                    width: 8.0,
                    height: 16.0,
                })
            }
            fn bounds_for_text_marker_range(
                &self,
            ) -> Result<
                crate::ax::text_geometry::TextRect,
                crate::ax::text_geometry::TextGeometryError,
            > {
                Err(crate::ax::text_geometry::TextGeometryError::AttributeUnsupported)
            }
            fn element_frame(&self) -> Option<crate::ax::text_geometry::TextRect> {
                Some(crate::ax::text_geometry::TextRect {
                    x: 100.0,
                    y: 200.0,
                    width: 300.0,
                    height: 100.0,
                })
            }
        }
        let geom = evaluate_caret_query(&MockSrc, &parsed, None, (100.0, 200.0), 2.0).unwrap();
        let mut out = tree_output_fields(
            10,
            100,
            0,
            0,
            true,
            String::new(),
            Vec::new(),
            false,
            None,
            Some(1),
            100,
            None,
        );
        out["caret_geometry"] = serde_json::to_value(&geom).unwrap();
        assert_eq!(out["caret_geometry"]["caret"]["screenshot_x"], 48.0);
        assert_eq!(out["caret_geometry"]["caret"]["screenshot_y"], 96.0);
        assert!(
            cua_driver_contract::validate_success_output("get_window_state", out).unwrap(),
            "get_window_state output with additive caret_geometry must satisfy contract schema"
        );
    }

    #[test]
    fn child_offset_pagination_slices_without_duplicates_and_rejects_stale_snapshot() {
        let p0 = crate::ax::tree::paginate_children_slice(120, 0, 50);
        assert_eq!((p0.start, p0.end), (0, 50));
        assert!(p0.truncated_children);
        assert_eq!(p0.next_child_offset, Some(50));

        let p1 = crate::ax::tree::paginate_children_slice(120, p0.next_child_offset.unwrap(), 50);
        assert_eq!((p1.start, p1.end), (50, 100));
        assert!(p1.truncated_children);
        assert_eq!(p1.next_child_offset, Some(100));

        let p2 = crate::ax::tree::paginate_children_slice(120, p1.next_child_offset.unwrap(), 50);
        assert_eq!((p2.start, p2.end), (100, 120));
        assert!(!p2.truncated_children);
        assert_eq!(p2.next_child_offset, None);

        // Out-of-bounds offset clamps cleanly to an empty final page.
        let oob = crate::ax::tree::paginate_children_slice(120, 500, 50);
        assert_eq!((oob.start, oob.end), (120, 120));
        assert!(!oob.truncated_children);
        assert_eq!(oob.next_child_offset, None);

        // Dense container element entries get truncated_children + next_child_offset.
        let mut elems = vec![serde_json::json!({"element_index": 3, "role": "AXTable"})];
        let runs = vec![crate::ax::dense_rows::OffscreenRows {
            parent_index: Some(3),
            first_position: 50,
            last_position: 119,
            count: 70,
        }];
        annotate_truncated_container_pagination(&mut elems, &runs);
        assert_eq!(elems[0]["truncated_children"], true);
        assert_eq!(elems[0]["next_child_offset"], 50);

        // Mismatched or missing snapshot/token fails closed.
        let token = cua_driver_core::element_token::token_for(7, 3);
        assert!(validate_pagination_token_and_snapshot(Some(&token), None).is_ok());
        assert!(validate_pagination_token_and_snapshot(
            Some(&token),
            Some(&cua_driver_core::element_token::format_snapshot_id(7))
        )
        .is_ok());
        let stale = validate_pagination_token_and_snapshot(
            Some(&token),
            Some(&cua_driver_core::element_token::format_snapshot_id(99)),
        )
        .unwrap_err();
        assert_eq!(
            stale.structured_content.unwrap()["code"],
            "stale_snapshot"
        );
        assert!(validate_pagination_token_and_snapshot(None, None).is_err());

        // Stable window-read signature enables snapshot_id reuse on unchanged reads.
        let bounds = crate::windows::WindowBounds {
            x: 10.0,
            y: 20.0,
            width: 800.0,
            height: 600.0,
        };
        let s1 = compute_window_read_signature(42, 7, Some("- [0] AXButton \"OK\""), Some(&(bounds.clone(), 2.0))).unwrap();
        let s2 = compute_window_read_signature(42, 7, Some("- [0] AXButton \"OK\""), Some(&(bounds.clone(), 2.0))).unwrap();
        let s3 = compute_window_read_signature(42, 7, Some("- [0] AXButton \"Cancel\""), Some(&(bounds, 2.0))).unwrap();
        assert!(should_reuse_snapshot_for_signature(Some(&s1), &s2));
        assert!(!should_reuse_snapshot_for_signature(Some(&s1), &s3));
    }
}
