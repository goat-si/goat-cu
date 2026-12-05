// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use cua_driver_core::{
    protocol::{Content, ToolResult},
    tool::{Tool, ToolDef},
};
use serde_json::Value;
use std::sync::Arc;

use super::{ToolState, ZoomContext};

pub struct ZoomTool {
    pub state: Arc<ToolState>,
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "zoom".into(),
        description: "Capture a cropped JPEG of a window region (x1,y1)–(x2,y2) in screenshot \
            pixel coordinates, with 20% padding added on each side. The output image is at most \
            500 px wide. Corners, not a size: x1,y1 is the top-left and x2,y2 the bottom-right (x,y,width,height is also accepted and converted).\n\n\
            After a zoom, pass `from_zoom=true` to click/type_text to auto-translate coordinates \
            back to full-window space. Coordinate actions return `screenshot_context_missing` \
            when no current snapshot contains a screenshot owned by this session. \
            `from_zoom` actions return `zoom_context_missing` when the zoom was never created or \
            was replaced; call `get_window_state`, then `zoom`, again on the same connection.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "required": ["window_id", "x1", "y1", "x2", "y2"],
            "properties": {
                "window_id": { "type": "integer", "description": "CGWindowID from list_windows." },
                "pid":       { "type": "integer", "description": "Optional target pid. When omitted, the driver resolves the unique current snapshot for this session and window." },
                "x1": { "type": "number", "description": "Left edge of region in screenshot pixels." },
                "y1": { "type": "number", "description": "Top edge of region in screenshot pixels." },
                "x2": { "type": "number", "description": "Right edge of region in screenshot pixels." },
                "y2": { "type": "number", "description": "Bottom edge of region in screenshot pixels." },
                "cached_zoom": {
                    "type": "boolean",
                    "description": "Default false. When true, crops directly from the cached native-resolution backing frame captured by get_window_state (up to 4x over the downscaled canvas) with zero new OS captures, returning crop_origin, scale_x, scale_y, and source_snapshot_id, or refusing with screenshot_required when the cache is absent or the window resized."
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
impl Tool for ZoomTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let mut args = args;
        super::default_window_for_pid(&mut args);
        if ["x1", "y1", "x2", "y2"]
            .iter()
            .all(|key| args.get(*key).is_none())
        {
            return ToolResult::error(
                "zoom needs a region of the window's screenshot: x1,y1 (top-left) and x2,y2 \
                 (bottom-right) in screenshot pixels, or x,y,width,height. To see the whole \
                 window, call get_window_state (it returns the screenshot).",
            );
        }
        let window_id = match args.require_u32("window_id") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let requested_pid = match args.get("pid") {
            None => None,
            Some(value) => match value.as_i64().and_then(|pid| i32::try_from(pid).ok()) {
                Some(pid) => Some(pid),
                None => return ToolResult::error("pid must be a 32-bit integer"),
            },
        };
        let session_id = args.opt_str("_session_id");
        let (pid, screenshot) = match self.state.snapshots.screenshot_context_for_zoom(
            requested_pid,
            u64::from(window_id),
            session_id.as_deref(),
        ) {
            Ok(context) => context,
            Err(refusal) => return refusal,
        };
        let x1 = match args.require_f64("x1") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let y1 = match args.require_f64("y1") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let x2 = match args.require_f64("x2") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let y2 = match args.require_f64("y2") {
            Ok(v) => v,
            Err(e) => return e,
        };

        if x2 <= x1 || y2 <= y1 {
            return ToolResult::error("x2 must be > x1 and y2 must be > y1");
        }

        let cached_zoom = match args.get("cached_zoom") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(v)) => *v,
            Some(_) => return ToolResult::error("cached_zoom must be a boolean"),
        };
        if cached_zoom {
            let live_bounds = crate::windows::window_bounds_by_id(window_id)
                .map(|b| [b.x, b.y, b.width, b.height]);
            return match execute_cached_zoom(
                cua_driver_core::frame_cache::global(),
                session_id.as_deref(),
                window_id,
                live_bounds,
                None,
                x1,
                y1,
                x2,
                y2,
            ) {
                Ok((jpeg_bytes, plan)) => {
                    if let Err(refusal) = self.state.snapshots.set_zoom(
                        pid,
                        session_id.as_deref(),
                        ZoomContext {
                            screenshot,
                            origin_x: plan.native_origin[0],
                            origin_y: plan.native_origin[1],
                            scale_inv: plan.native_scale_inv,
                        },
                    ) {
                        return refusal;
                    }
                    cached_zoom_tool_result(jpeg_bytes, plan, x1, y1, x2, y2)
                }
                Err(err) => cached_zoom_error_result(window_id, err),
            };
        }

        let (x1, y1, x2, y2) = (
            x1 * screenshot.scale,
            y1 * screenshot.scale,
            x2 * screenshot.scale,
            y2 * screenshot.scale,
        );
        let state = self.state.clone();
        let result = tokio::task::spawn_blocking(move || {
            let png_bytes = crate::capture::screenshot_window_bytes(window_id)?;
            cursor_overlay::capture_utils::crop_png_to_jpeg(&png_bytes, x1, y1, x2, y2, 500)
        })
        .await;

        match result {
            Ok(Ok(crop)) => {
                // Store zoom context so from_zoom clicks can translate back.
                if let Err(refusal) = state.snapshots.set_zoom(
                    pid,
                    session_id.as_deref(),
                    ZoomContext {
                        screenshot,
                        origin_x: crop.origin_x,
                        origin_y: crop.origin_y,
                        scale_inv: crop.scale_inv,
                    },
                ) {
                    return refusal;
                }
                let (w, h) = (crop.out_w, crop.out_h);
                let b64 = BASE64.encode(&crop.jpeg_bytes);
                ToolResult {
                    content: vec![
                        Content::image_jpeg(b64),
                        Content::text(format!(
                            "Zoom region ({x1:.0},{y1:.0})–({x2:.0},{y2:.0}) → {w}×{h} px JPEG."
                        )),
                    ],
                    is_error: None,
                    structured_content: Some(serde_json::json!({
                        // `format` stays for back-compat. `mime_type` is the
                        // Surface-7 addition that mirrors the MCP image part's
                        // `mimeType` onto the structured payload, so consumers
                        // don't have to translate "jpeg" → "image/jpeg" or
                        // sniff base64 magic bytes.
                        "width": w, "height": h, "format": "jpeg",
                        "mime_type": "image/jpeg"
                    })),
                    ..Default::default()
                }
            }
            Ok(Err(e)) => ToolResult::error(format!("Zoom failed: {e}")),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_cached_zoom(
    cache: &cua_driver_core::frame_cache::BackingFrameCache,
    session_id: Option<&str>,
    window_id: u32,
    current_bounds: Option<[f64; 4]>,
    current_dpi_scale: Option<f64>,
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
) -> Result<(Vec<u8>, cua_driver_core::frame_cache::CachedZoomPlan), cua_driver_core::frame_cache::CachedZoomError> {
    use cua_driver_core::frame_cache::{
        crop_rgba_region, plan_cached_zoom, BackingFramePixels, CachedZoomError,
    };

    let frame = cache.get_if_geometry_matches(
        session_id,
        u64::from(window_id),
        current_bounds,
        current_dpi_scale,
    )?;
    let plan = plan_cached_zoom(&frame, x1, y1, x2, y2, 500)?;
    let cropped_rgba = match &frame.pixels {
        BackingFramePixels::Rgba(rgba) => {
            crop_rgba_region(rgba, frame.native_width, frame.native_height, &plan)?
        }
        BackingFramePixels::Png(png) => {
            let decoded = image::load_from_memory(png)
                .map_err(|_| CachedZoomError::ScreenshotRequired {
                    reason: "corrupt_cached_frame",
                })?
                .to_rgba8();
            let (nw, nh) = decoded.dimensions();
            crop_rgba_region(decoded.as_raw(), nw, nh, &plan)?
        }
    };
    let mut rgb = Vec::with_capacity((plan.out_w as usize) * (plan.out_h as usize) * 3);
    for px in cropped_rgba.chunks_exact(4) {
        rgb.extend_from_slice(&px[..3]);
    }
    let mut jpeg_bytes = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_bytes, 85);
    enc.encode(&rgb, plan.out_w, plan.out_h, image::ColorType::Rgb8.into())
        .map_err(|e| CachedZoomError::InvalidRegion(format!("JPEG encode failed: {e}")))?;
    Ok((jpeg_bytes, plan))
}

fn cached_zoom_tool_result(
    jpeg_bytes: Vec<u8>,
    plan: cua_driver_core::frame_cache::CachedZoomPlan,
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
) -> ToolResult {
    let b64 = BASE64.encode(&jpeg_bytes);
    let mut structured = serde_json::json!({
        "width": plan.out_w,
        "height": plan.out_h,
        "format": "jpeg",
        "mime_type": "image/jpeg",
        "cached": true,
        "crop_origin": plan.crop_origin,
        "scale_x": plan.scale_x,
        "scale_y": plan.scale_y,
    });
    if let Some(ref sid) = plan.source_snapshot_id {
        structured["source_snapshot_id"] = serde_json::json!(sid);
    }
    ToolResult {
        content: vec![
            Content::image_jpeg(b64),
            Content::text(format!(
                "Cached zoom region ({x1:.0},{y1:.0})–({x2:.0},{y2:.0}) → {}×{} px JPEG (zero OS capture).",
                plan.out_w, plan.out_h
            )),
        ],
        is_error: None,
        structured_content: Some(structured),
        ..Default::default()
    }
}

fn cached_zoom_error_result(
    window_id: u32,
    err: cua_driver_core::frame_cache::CachedZoomError,
) -> ToolResult {
    ToolResult::error(err.message()).with_structured(serde_json::json!({
        "code": err.code(),
        "window_id": window_id,
        "message": err.message(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_keeps_pid_optional_for_window_owned_zoom_lookup() {
        let required = def().input_schema["required"].as_array().unwrap();
        assert!(!required.iter().any(|field| field == "pid"));
        assert!(def().input_schema["properties"].get("pid").is_some());
        assert_eq!(
            def().input_schema["properties"]["cached_zoom"]["type"],
            "boolean"
        );
    }

    #[test]
    fn cached_zoom_crops_from_cache_without_os_calls_and_refuses_when_missing_or_resized() {
        use cua_driver_core::frame_cache::{
            BackingFrameCache, BackingFramePixels, CachedBackingFrame,
        };

        let cache = BackingFrameCache::new(2, 8 * 1024 * 1024);
        let bounds = [50.0, 60.0, 200.0, 150.0];

        // Cache miss -> typed screenshot_required refusal.
        let miss = execute_cached_zoom(&cache, Some("sess-z"), 77, Some(bounds), Some(2.0), 10.0, 10.0, 60.0, 50.0)
            .unwrap_err();
        let miss_res = cached_zoom_error_result(77, miss);
        assert_eq!(miss_res.is_error, Some(true));
        assert_eq!(
            miss_res.structured_content.unwrap()["code"],
            "screenshot_required"
        );

        // Populate a 400x300 native RGBA frame (delivered at 200x150 -> 2x HiDPI).
        let rgba = vec![180u8; 400 * 300 * 4];
        assert!(cache.insert(CachedBackingFrame {
            session_id: Some("sess-z".to_owned()),
            pid: 99,
            window_id: 77,
            source_snapshot_id: Some("s00000007".to_owned()),
            native_width: 400,
            native_height: 300,
            delivered_width: 200,
            delivered_height: 150,
            window_bounds: bounds,
            dpi_scale: 2.0,
            pixels: BackingFramePixels::Rgba(rgba),
        }));

        let (jpeg, plan) = execute_cached_zoom(
            &cache,
            Some("sess-z"),
            77,
            Some(bounds),
            Some(2.0),
            20.0,
            30.0,
            70.0,
            80.0,
        )
        .unwrap();
        assert!(jpeg.starts_with(&[0xFF, 0xD8]), "output must be valid JPEG");
        assert_eq!((plan.out_w, plan.out_h), (100, 100));
        assert_eq!(plan.crop_origin, [20.0, 30.0]);
        assert!((plan.scale_x - 0.5).abs() < 1e-6);
        assert!((plan.scale_y - 0.5).abs() < 1e-6);
        let result = cached_zoom_tool_result(jpeg, plan, 20.0, 30.0, 70.0, 80.0);
        let sc = result.structured_content.unwrap();
        assert_eq!(sc["cached"], true);
        assert_eq!(sc["source_snapshot_id"], "s00000007");
        assert_eq!(sc["crop_origin"], serde_json::json!([20.0, 30.0]));

        // Window resize invalidates cache -> typed screenshot_required refusal.
        let resized_bounds = [50.0, 60.0, 240.0, 150.0];
        let err = execute_cached_zoom(
            &cache,
            Some("sess-z"),
            77,
            Some(resized_bounds),
            Some(2.0),
            20.0,
            30.0,
            70.0,
            80.0,
        )
        .unwrap_err();
        assert_eq!(err.code(), "screenshot_required");
    }
}
