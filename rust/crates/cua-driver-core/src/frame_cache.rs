// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Memory-capped LRU cache of native backing-scale window frames for zero-capture
//! sub-rectangle zoom.
//!
//! Pure standard-library implementation (no image codec dependencies) so
//! `cua-driver-core` builds cleanly under `--no-default-features`. Platform
//! backends populate the cache on verified window captures and encode cropped
//! RGBA buffers to JPEG/PNG on cached zoom requests.

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};

use serde::Serialize;

/// Maximum cached frames retained per `(session_id, window_id)`.
pub const MAX_FRAMES_PER_WINDOW: usize = 2;
/// Default total memory cap across all cached backing frames (32 MiB).
pub const DEFAULT_MAX_CACHE_BYTES: usize = 32 * 1024 * 1024;
/// Maximum effective zoom magnification over the downscaled delivered canvas.
pub const MAX_CACHED_ZOOM_FACTOR: f64 = 4.0;

const BOUNDS_TOLERANCE_PT: f64 = 0.5;
const DPI_TOLERANCE: f64 = 0.01;

/// Raw native-resolution pixel payload stored in the backing frame cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackingFramePixels {
    Rgba(Vec<u8>),
    Png(Vec<u8>),
}

impl BackingFramePixels {
    pub fn byte_len(&self) -> usize {
        match self {
            Self::Rgba(bytes) | Self::Png(bytes) => bytes.len(),
        }
    }
}

/// One cached native-resolution backing frame for a window.
#[derive(Debug, Clone, PartialEq)]
pub struct CachedBackingFrame {
    pub session_id: Option<String>,
    pub pid: i32,
    pub window_id: u64,
    pub source_snapshot_id: Option<String>,
    pub native_width: u32,
    pub native_height: u32,
    pub delivered_width: u32,
    pub delivered_height: u32,
    /// Window bounds in screen points: `[x, y, width, height]`.
    pub window_bounds: [f64; 4],
    pub dpi_scale: f64,
    pub pixels: BackingFramePixels,
}

impl CachedBackingFrame {
    pub fn byte_len(&self) -> usize {
        self.pixels.byte_len()
    }

    pub fn geometry_matches(&self, bounds: [f64; 4], dpi_scale: f64) -> bool {
        if !dpi_scale.is_finite() || !self.dpi_scale.is_finite() {
            return false;
        }
        if (self.dpi_scale - dpi_scale).abs() > DPI_TOLERANCE {
            return false;
        }
        self.window_bounds
            .iter()
            .zip(bounds.iter())
            .all(|(a, b)| a.is_finite() && b.is_finite() && (*a - *b).abs() <= BOUNDS_TOLERANCE_PT)
    }
}

/// Typed error for cached native-scale zoom requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CachedZoomError {
    /// Cache has no valid frame or the window resized/changed DPI — caller must
    /// take a fresh screenshot first.
    ScreenshotRequired { reason: &'static str },
    /// Requested sub-rectangle or frame geometry is invalid.
    InvalidRegion(String),
}

impl CachedZoomError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::ScreenshotRequired { .. } => "screenshot_required",
            Self::InvalidRegion(_) => "invalid_region",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::ScreenshotRequired { reason } => format!(
                "No valid cached native screenshot is available ({reason}); call get_window_state to capture a fresh screenshot first."
            ),
            Self::InvalidRegion(detail) => detail.clone(),
        }
    }
}

/// Exact crop geometry and coordinate transform metadata for a cached zoom.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CachedZoomPlan {
    pub src_x: u32,
    pub src_y: u32,
    pub src_w: u32,
    pub src_h: u32,
    pub out_w: u32,
    pub out_h: u32,
    /// Top-left of the cropped region in delivered screenshot pixel coordinates.
    pub crop_origin: [f64; 2],
    /// Delivered screenshot pixels per output crop pixel along X.
    pub scale_x: f64,
    /// Delivered screenshot pixels per output crop pixel along Y.
    pub scale_y: f64,
    /// Native backing-frame origin in native pixels (for `ZoomContext` parity).
    pub native_origin: [f64; 2],
    /// Native backing pixels per output crop pixel.
    pub native_scale_inv: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_snapshot_id: Option<String>,
}

/// Compute a 4x-capped HiDPI crop plan from delivered screenshot coordinates
/// `(x1, y1)–(x2, y2)` onto `frame`'s native backing pixels.
pub fn plan_cached_zoom(
    frame: &CachedBackingFrame,
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
    max_output_width: u32,
) -> Result<CachedZoomPlan, CachedZoomError> {
    if !x1.is_finite() || !y1.is_finite() || !x2.is_finite() || !y2.is_finite() {
        return Err(CachedZoomError::InvalidRegion(
            "zoom region coordinates must be finite".into(),
        ));
    }
    if x2 <= x1 || y2 <= y1 {
        return Err(CachedZoomError::InvalidRegion(
            "x2 must be > x1 and y2 must be > y1".into(),
        ));
    }
    if frame.native_width == 0
        || frame.native_height == 0
        || frame.delivered_width == 0
        || frame.delivered_height == 0
    {
        return Err(CachedZoomError::ScreenshotRequired {
            reason: "empty_cached_frame",
        });
    }

    let sx = f64::from(frame.native_width) / f64::from(frame.delivered_width);
    let sy = f64::from(frame.native_height) / f64::from(frame.delivered_height);

    let left_native = (x1 * sx).floor().clamp(0.0, f64::from(frame.native_width - 1)) as u32;
    let top_native = (y1 * sy).floor().clamp(0.0, f64::from(frame.native_height - 1)) as u32;
    let right_native = (x2 * sx)
        .ceil()
        .clamp(f64::from(left_native + 1), f64::from(frame.native_width)) as u32;
    let bottom_native = (y2 * sy)
        .ceil()
        .clamp(f64::from(top_native + 1), f64::from(frame.native_height)) as u32;

    let src_w = right_native.saturating_sub(left_native).max(1);
    let src_h = bottom_native.saturating_sub(top_native).max(1);

    // Cap effective magnification at 4x over the downscaled delivered canvas,
    // never upscaling beyond the native backing crop, and respecting max_output_width.
    let delivered_crop_w = (f64::from(src_w) / sx).max(1.0);
    let delivered_crop_h = (f64::from(src_h) / sy).max(1.0);
    let cap_w_4x = (delivered_crop_w * MAX_CACHED_ZOOM_FACTOR)
        .round()
        .max(1.0) as u32;
    let cap_h_4x = (delivered_crop_h * MAX_CACHED_ZOOM_FACTOR)
        .round()
        .max(1.0) as u32;

    let mut scale_down = 1.0_f64;
    if src_w > cap_w_4x {
        scale_down = scale_down.min(f64::from(cap_w_4x) / f64::from(src_w));
    }
    if src_h > cap_h_4x {
        scale_down = scale_down.min(f64::from(cap_h_4x) / f64::from(src_h));
    }
    if max_output_width > 0 && (f64::from(src_w) * scale_down) > f64::from(max_output_width) {
        scale_down = f64::from(max_output_width) / f64::from(src_w);
    }

    let out_w = ((f64::from(src_w) * scale_down).round() as u32).clamp(1, src_w);
    let out_h = ((f64::from(src_h) * scale_down).round() as u32).clamp(1, src_h);

    let crop_origin = [f64::from(left_native) / sx, f64::from(top_native) / sy];
    let scale_x = (f64::from(src_w) / sx) / f64::from(out_w);
    let scale_y = (f64::from(src_h) / sy) / f64::from(out_h);
    let native_scale_inv = f64::from(src_w) / f64::from(out_w);

    Ok(CachedZoomPlan {
        src_x: left_native,
        src_y: top_native,
        src_w,
        src_h,
        out_w,
        out_h,
        crop_origin,
        scale_x,
        scale_y,
        native_origin: [f64::from(left_native), f64::from(top_native)],
        native_scale_inv,
        source_snapshot_id: frame.source_snapshot_id.clone(),
    })
}

/// Crop and resize a raw RGBA8 buffer according to `plan` with zero external
/// image codec dependencies.
pub fn crop_rgba_region(
    rgba: &[u8],
    native_w: u32,
    native_h: u32,
    plan: &CachedZoomPlan,
) -> Result<Vec<u8>, CachedZoomError> {
    let expected = (native_w as usize)
        .checked_mul(native_h as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| CachedZoomError::InvalidRegion("frame dimensions overflow".into()))?;
    if rgba.len() < expected {
        return Err(CachedZoomError::ScreenshotRequired {
            reason: "corrupt_cached_frame",
        });
    }
    if plan.src_x.saturating_add(plan.src_w) > native_w
        || plan.src_y.saturating_add(plan.src_h) > native_h
    {
        return Err(CachedZoomError::InvalidRegion(
            "crop rectangle exceeds cached frame dimensions".into(),
        ));
    }

    let mut out = vec![0u8; (plan.out_w as usize) * (plan.out_h as usize) * 4];
    if plan.out_w == plan.src_w && plan.out_h == plan.src_h {
        let src_stride = (native_w as usize) * 4;
        let row_bytes = (plan.src_w as usize) * 4;
        for row in 0..(plan.src_h as usize) {
            let s = ((plan.src_y as usize) + row) * src_stride + (plan.src_x as usize) * 4;
            let d = row * row_bytes;
            out[d..d + row_bytes].copy_from_slice(&rgba[s..s + row_bytes]);
        }
        return Ok(out);
    }

    let rx = f64::from(plan.src_w) / f64::from(plan.out_w);
    let ry = f64::from(plan.src_h) / f64::from(plan.out_h);
    let src_stride = (native_w as usize) * 4;
    for y in 0..plan.out_h {
        let sy = plan.src_y
            + (((f64::from(y) + 0.5) * ry - 0.5).clamp(0.0, f64::from(plan.src_h - 1))) as u32;
        let src_row = (sy as usize) * src_stride;
        let dst_row = (y as usize) * (plan.out_w as usize) * 4;
        for x in 0..plan.out_w {
            let sx = plan.src_x
                + (((f64::from(x) + 0.5) * rx - 0.5).clamp(0.0, f64::from(plan.src_w - 1))) as u32;
            let s = src_row + (sx as usize) * 4;
            let d = dst_row + (x as usize) * 4;
            out[d..d + 4].copy_from_slice(&rgba[s..s + 4]);
        }
    }
    Ok(out)
}

type WindowCacheKey = (Option<String>, u64);

#[derive(Debug)]
struct CacheEntry {
    seq: u64,
    key: WindowCacheKey,
    frame: CachedBackingFrame,
}

#[derive(Debug, Default)]
struct CacheInner {
    next_seq: u64,
    total_bytes: usize,
    by_window: HashMap<WindowCacheKey, VecDeque<u64>>,
    entries: HashMap<u64, CacheEntry>,
    lru: VecDeque<u64>,
}

/// Bounded LRU cache of native backing-scale window frames.
pub struct BackingFrameCache {
    max_frames_per_window: usize,
    max_total_bytes: usize,
    inner: Mutex<CacheInner>,
}

static GLOBAL_FRAME_CACHE: LazyLock<BackingFrameCache> = LazyLock::new(|| {
    BackingFrameCache::new(MAX_FRAMES_PER_WINDOW, DEFAULT_MAX_CACHE_BYTES)
});

/// Process-wide backing frame cache for zero-capture sub-rect zoom.
pub fn global() -> &'static BackingFrameCache {
    &GLOBAL_FRAME_CACHE
}

impl BackingFrameCache {
    pub fn new(max_frames_per_window: usize, max_total_bytes: usize) -> Self {
        Self {
            max_frames_per_window: max_frames_per_window.max(1),
            max_total_bytes,
            inner: Mutex::new(CacheInner::default()),
        }
    }

    pub fn total_bytes(&self) -> usize {
        self.inner.lock().map(|g| g.total_bytes).unwrap_or(0)
    }

    pub fn len(&self) -> usize {
        self.inner.lock().map(|g| g.entries.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Insert a newly captured native backing frame, enforcing both the
    /// per-window frame limit (`1..=2`) and the global memory byte cap.
    /// Returns `false` when the single frame exceeds `max_total_bytes`.
    pub fn insert(&self, frame: CachedBackingFrame) -> bool {
        let frame_bytes = frame.byte_len();
        if frame_bytes == 0 || frame_bytes > self.max_total_bytes {
            return false;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (frame.session_id.clone(), frame.window_id);

        // If window geometry or DPI changed compared to cached frames for this
        // window, invalidate stale frames for that window first.
        let geometry_changed = inner
            .by_window
            .get(&key)
            .and_then(|seqs| seqs.back().copied())
            .and_then(|seq| inner.entries.get(&seq))
            .is_some_and(|prev| !prev.frame.geometry_matches(frame.window_bounds, frame.dpi_scale));
        if geometry_changed {
            Self::remove_window_locked(&mut inner, &key);
        }

        // Enforce per-window frame cap.
        while inner
            .by_window
            .get(&key)
            .is_some_and(|seqs| seqs.len() >= self.max_frames_per_window)
        {
            if let Some(old_seq) = inner
                .by_window
                .get_mut(&key)
                .and_then(VecDeque::pop_front)
            {
                Self::remove_seq_locked(&mut inner, old_seq);
            } else {
                break;
            }
        }

        // Enforce global memory cap via LRU eviction.
        while inner.total_bytes.saturating_add(frame_bytes) > self.max_total_bytes {
            let Some(evict_seq) = inner.lru.pop_front() else {
                break;
            };
            Self::remove_seq_locked(&mut inner, evict_seq);
        }

        inner.next_seq = inner.next_seq.saturating_add(1);
        let seq = inner.next_seq;
        inner.total_bytes = inner.total_bytes.saturating_add(frame_bytes);
        inner.entries.insert(
            seq,
            CacheEntry {
                seq,
                key: key.clone(),
                frame,
            },
        );
        inner.by_window.entry(key).or_default().push_back(seq);
        inner.lru.push_back(seq);
        true
    }

    /// Retrieve the most recent cached frame for `(session_id, window_id)` only
    /// if its bounds and DPI scale still match `current_bounds` and
    /// `current_dpi_scale`. Evicts stale frames and returns
    /// [`CachedZoomError::ScreenshotRequired`] on any mismatch or miss.
    pub fn get_if_geometry_matches(
        &self,
        session_id: Option<&str>,
        window_id: u64,
        current_bounds: Option<[f64; 4]>,
        current_dpi_scale: Option<f64>,
    ) -> Result<CachedBackingFrame, CachedZoomError> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (session_id.map(str::to_owned), window_id);
        let Some(seq) = inner
            .by_window
            .get(&key)
            .and_then(|seqs| seqs.back().copied())
        else {
            return Err(CachedZoomError::ScreenshotRequired {
                reason: "no_cached_frame",
            });
        };
        let Some(entry) = inner.entries.get(&seq) else {
            return Err(CachedZoomError::ScreenshotRequired {
                reason: "no_cached_frame",
            });
        };
        let matches = match (current_bounds, current_dpi_scale) {
            (Some(bounds), Some(dpi)) => entry.frame.geometry_matches(bounds, dpi),
            (Some(bounds), None) => entry.frame.geometry_matches(bounds, entry.frame.dpi_scale),
            (None, Some(dpi)) => entry.frame.geometry_matches(entry.frame.window_bounds, dpi),
            (None, None) => true,
        };
        if !matches {
            Self::remove_window_locked(&mut inner, &key);
            return Err(CachedZoomError::ScreenshotRequired {
                reason: "window_geometry_changed",
            });
        }
        let frame = entry.frame.clone();
        // Refresh LRU recency.
        inner.lru.retain(|&s| s != seq);
        inner.lru.push_back(seq);
        Ok(frame)
    }

    /// Evict all cached frames for a single session.
    pub fn invalidate_session(&self, session_id: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let keys: Vec<WindowCacheKey> = inner
            .by_window
            .keys()
            .filter(|(sid, _)| sid.as_deref() == Some(session_id))
            .cloned()
            .collect();
        for key in keys {
            Self::remove_window_locked(&mut inner, &key);
        }
    }

    /// Evict all cached frames across all sessions/windows.
    pub fn invalidate_all(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.entries.clear();
            inner.by_window.clear();
            inner.lru.clear();
            inner.total_bytes = 0;
        }
    }

    fn remove_window_locked(inner: &mut CacheInner, key: &WindowCacheKey) {
        if let Some(seqs) = inner.by_window.remove(key) {
            for seq in seqs {
                Self::remove_seq_locked(inner, seq);
            }
        }
    }

    fn remove_seq_locked(inner: &mut CacheInner, seq: u64) {
        if let Some(entry) = inner.entries.remove(&seq) {
            inner.total_bytes = inner.total_bytes.saturating_sub(entry.frame.byte_len());
            inner.lru.retain(|&s| s != entry.seq);
            if let Some(seqs) = inner.by_window.get_mut(&entry.key) {
                seqs.retain(|&s| s != entry.seq);
                if seqs.is_empty() {
                    inner.by_window.remove(&entry.key);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_frame(
        session: Option<&str>,
        window_id: u64,
        native: (u32, u32),
        delivered: (u32, u32),
        bounds: [f64; 4],
        dpi: f64,
        snap: &str,
    ) -> CachedBackingFrame {
        let mut rgba = vec![0u8; (native.0 as usize) * (native.1 as usize) * 4];
        for y in 0..native.1 {
            for x in 0..native.0 {
                let off = ((y * native.0 + x) * 4) as usize;
                rgba[off] = (x % 256) as u8;
                rgba[off + 1] = (y % 256) as u8;
                rgba[off + 2] = 128;
                rgba[off + 3] = 255;
            }
        }
        CachedBackingFrame {
            session_id: session.map(str::to_owned),
            pid: 42,
            window_id,
            source_snapshot_id: Some(snap.to_owned()),
            native_width: native.0,
            native_height: native.1,
            delivered_width: delivered.0,
            delivered_height: delivered.1,
            window_bounds: bounds,
            dpi_scale: dpi,
            pixels: BackingFramePixels::Rgba(rgba),
        }
    }

    #[test]
    fn hidpi_crop_math_and_4x_cap_preserve_exact_coordinate_transform() {
        // 800x600 native backing frame downscaled to 100x75 delivered canvas (8x ratio).
        // Requesting 20x15 in delivered canvas maps to 160x120 native pixels,
        // which the 4x magnification cap clamps to 80x60 output pixels.
        let frame = make_frame(
            Some("s1"),
            10,
            (800, 600),
            (100, 75),
            [0.0, 0.0, 400.0, 300.0],
            2.0,
            "s00000001",
        );
        let plan = plan_cached_zoom(&frame, 10.0, 20.0, 30.0, 35.0, 500).unwrap();
        assert_eq!((plan.src_x, plan.src_y, plan.src_w, plan.src_h), (80, 160, 160, 120));
        assert_eq!((plan.out_w, plan.out_h), (80, 60));
        assert_eq!(plan.crop_origin, [10.0, 20.0]);
        assert!((plan.scale_x - 0.25).abs() < 1e-6);
        assert!((plan.scale_y - 0.25).abs() < 1e-6);
        assert_eq!(plan.source_snapshot_id.as_deref(), Some("s00000001"));

        let BackingFramePixels::Rgba(ref rgba) = frame.pixels else {
            unreachable!()
        };
        let cropped = crop_rgba_region(rgba, 800, 600, &plan).unwrap();
        assert_eq!(cropped.len(), 80 * 60 * 4);
        // Verify inverse transform maps crop center back to delivered center (20, 27.5).
        let deliv_cx = plan.crop_origin[0] + (f64::from(plan.out_w) / 2.0) * plan.scale_x;
        let deliv_cy = plan.crop_origin[1] + (f64::from(plan.out_h) / 2.0) * plan.scale_y;
        assert!((deliv_cx - 20.0).abs() < 1e-6);
        assert!((deliv_cy - 27.5).abs() < 1e-6);
    }

    #[test]
    fn cache_enforces_per_window_cap_memory_cap_and_geometry_invalidation() {
        // Each 100x100 RGBA frame is 40_000 bytes; allow 100_000 bytes total (max 2 frames).
        let cache = BackingFrameCache::new(2, 100_000);
        let bounds = [10.0, 20.0, 50.0, 50.0];

        assert!(cache.insert(make_frame(Some("s1"), 1, (100, 100), (50, 50), bounds, 2.0, "snap1")));
        assert!(cache.insert(make_frame(Some("s1"), 1, (100, 100), (50, 50), bounds, 2.0, "snap2")));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 80_000);

        // Inserting a 3rd frame for window 1 evicts snap1 (per-window cap = 2).
        assert!(cache.insert(make_frame(Some("s1"), 1, (100, 100), (50, 50), bounds, 2.0, "snap3")));
        assert_eq!(cache.len(), 2);
        let hit = cache
            .get_if_geometry_matches(Some("s1"), 1, Some(bounds), Some(2.0))
            .unwrap();
        assert_eq!(hit.source_snapshot_id.as_deref(), Some("snap3"));

        // Inserting a frame for window 2 evicts LRU from window 1 to stay <= 100_000 bytes.
        assert!(cache.insert(make_frame(Some("s1"), 2, (100, 100), (50, 50), bounds, 2.0, "snap4")));
        assert!(cache.total_bytes() <= 100_000);

        // Resize invalidates window 2 and returns screenshot_required.
        let resized = cache.get_if_geometry_matches(
            Some("s1"),
            2,
            Some([10.0, 20.0, 60.0, 50.0]),
            Some(2.0),
        );
        assert_eq!(
            resized,
            Err(CachedZoomError::ScreenshotRequired {
                reason: "window_geometry_changed"
            })
        );
        // Subsequent lookup on window 2 sees empty cache (already evicted).
        assert_eq!(
            cache.get_if_geometry_matches(Some("s1"), 2, Some(bounds), Some(2.0)),
            Err(CachedZoomError::ScreenshotRequired {
                reason: "no_cached_frame"
            })
        );

        // Session invalidation drops all remaining frames for s1.
        cache.invalidate_session("s1");
        assert!(cache.is_empty());
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn oversize_frame_is_not_cached_and_missing_frame_returns_screenshot_required() {
        let cache = BackingFrameCache::new(2, 1_000);
        let big = make_frame(Some("s1"), 9, (100, 100), (50, 50), [0.0, 0.0, 50.0, 50.0], 2.0, "big");
        assert!(!cache.insert(big));
        assert!(cache.is_empty());
        let err = cache
            .get_if_geometry_matches(Some("s1"), 9, None, None)
            .unwrap_err();
        assert_eq!(err.code(), "screenshot_required");
    }
}
