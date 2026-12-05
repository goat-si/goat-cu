// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS character-box and caret geometry grounding via parameterized AX attributes.
//!
//! Resolves text ranges and character/caret bounding rectangles through
//! `AXRangeForPosition`, `AXBoundsForRange`, and `AXBoundsForTextMarkerRange`
//! behind an injectable [`TextGeometrySource`] seam so all fallback, clamping,
//! and HiDPI coordinate-transform logic is unit-tested with zero live OS calls.

use std::ffi::c_void;

use core_foundation::base::{CFRelease, CFTypeRef, TCFType};
use core_foundation::string::CFString;
use serde::Serialize;

use super::bindings::{
    element_screen_rect, kAXErrorAttributeUnsupported, kAXErrorNoValue,
    kAXErrorParameterizedAttributeUnsupported, kAXErrorSuccess, kAXValueCFRangeType,
    kAXValueCGPointType, kAXValueCGRectType, AXError, AXUIElementCopyAttributeValue,
    AXUIElementCopyParameterizedAttributeValue, AXUIElementRef, AXValueCreate, AXValueGetValue,
    AXValueRef, CFRange,
};

/// Axis-aligned rectangle in screen points (top-left origin).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct TextRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl TextRect {
    pub fn is_finite(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width >= 0.0
            && self.height >= 0.0
    }

    pub fn right(self) -> f64 {
        self.x + self.width
    }

    pub fn bottom(self) -> f64 {
        self.y + self.height
    }

    pub fn center(self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    /// Intersect two rectangles, returning `None` when disjoint or non-finite.
    pub fn intersect(self, other: Self) -> Option<Self> {
        if !self.is_finite() || !other.is_finite() {
            return None;
        }
        let left = self.x.max(other.x);
        let top = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        if right < left || bottom < top {
            return None;
        }
        Some(Self {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        })
    }

    /// Clamp a screen point strictly inside this rectangle, returning
    /// `(clamped_x, clamped_y, was_clamped)`.
    pub fn clamp_point(self, x: f64, y: f64) -> (f64, f64, bool) {
        let cx = x.clamp(self.x, self.right());
        let cy = y.clamp(self.y, self.bottom());
        let clamped = (cx - x).abs() > f64::EPSILON || (cy - y).abs() > f64::EPSILON;
        (cx, cy, clamped)
    }

    /// Clamp another rectangle inside this clipping rectangle.
    pub fn clamp_rect(self, inner: Self) -> (Self, bool) {
        let left = inner.x.clamp(self.x, self.right());
        let top = inner.y.clamp(self.y, self.bottom());
        let right = inner.right().clamp(self.x, self.right());
        let bottom = inner.bottom().clamp(self.y, self.bottom());
        let out = Self {
            x: left,
            y: top,
            width: (right - left).max(0.0),
            height: (bottom - top).max(0.0),
        };
        let clamped = (out.x - inner.x).abs() > f64::EPSILON
            || (out.y - inner.y).abs() > f64::EPSILON
            || (out.width - inner.width).abs() > f64::EPSILON
            || (out.height - inner.height).abs() > f64::EPSILON;
        (out, clamped)
    }
}

/// Resolved caret anchor in both screen points and delivered screenshot pixels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct CaretPoint {
    pub x: f64,
    pub y: f64,
    pub screenshot_x: f64,
    pub screenshot_y: f64,
}

/// Which geometry fallback path produced the resolved caret box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TextGeometryFallback {
    None,
    TextMarkerRange,
    ElementBoundsCenter,
}

/// Typed failure while reading parameterized AX text geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextGeometryError {
    AttributeUnsupported,
    ParameterizedAttributeUnsupported,
    NoValue,
    NonFiniteGeometry,
    Failed(AXError),
}

impl TextGeometryError {
    pub fn is_unsupported_or_absent(self) -> bool {
        matches!(
            self,
            Self::AttributeUnsupported | Self::ParameterizedAttributeUnsupported | Self::NoValue
        )
    }

    pub fn from_ax_error(err: AXError) -> Self {
        if err == kAXErrorAttributeUnsupported {
            Self::AttributeUnsupported
        } else if err == kAXErrorParameterizedAttributeUnsupported {
            Self::ParameterizedAttributeUnsupported
        } else if err == kAXErrorNoValue {
            Self::NoValue
        } else {
            Self::Failed(err)
        }
    }
}

/// Resolved character-box / caret geometry in screen and screenshot space.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CaretGeometryResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range_location: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range_length: Option<usize>,
    pub rect: TextRect,
    pub caret: CaretPoint,
    pub clamped: bool,
    pub fallback: TextGeometryFallback,
}

/// Injectable source for parameterized AX text-geometry queries.
pub trait TextGeometrySource {
    fn range_for_position(&self, x: f64, y: f64) -> Result<(usize, usize), TextGeometryError>;
    fn bounds_for_range(&self, location: usize, length: usize) -> Result<TextRect, TextGeometryError>;
    fn bounds_for_text_marker_range(&self) -> Result<TextRect, TextGeometryError>;
    fn element_frame(&self) -> Option<TextRect>;
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NativeCGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NativeCGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NativeCGRect {
    origin: NativeCGPoint,
    size: NativeCGSize,
}

/// Live macOS `AXUIElementRef` text-geometry reader.
pub struct NativeAxTextGeometry {
    element: AXUIElementRef,
}

impl NativeAxTextGeometry {
    /// # Safety
    ///
    /// `element` must be a valid, live `AXUIElementRef` for the lifetime of this wrapper.
    pub unsafe fn new(element: AXUIElementRef) -> Self {
        Self { element }
    }
}

impl TextGeometrySource for NativeAxTextGeometry {
    fn range_for_position(&self, x: f64, y: f64) -> Result<(usize, usize), TextGeometryError> {
        if !x.is_finite() || !y.is_finite() {
            return Err(TextGeometryError::NonFiniteGeometry);
        }
        unsafe {
            let point = NativeCGPoint { x, y };
            let param = AXValueCreate(kAXValueCGPointType, (&point as *const NativeCGPoint).cast());
            if param.is_null() {
                return Err(TextGeometryError::NoValue);
            }
            let attr = CFString::new("AXRangeForPosition");
            let mut out: CFTypeRef = std::ptr::null();
            let err = AXUIElementCopyParameterizedAttributeValue(
                self.element,
                attr.as_concrete_TypeRef(),
                param as CFTypeRef,
                &mut out,
            );
            CFRelease(param as CFTypeRef);
            if err != kAXErrorSuccess {
                return Err(TextGeometryError::from_ax_error(err));
            }
            if out.is_null() {
                return Err(TextGeometryError::NoValue);
            }
            let mut range = CFRange {
                location: 0,
                length: 0,
            };
            let ok = AXValueGetValue(
                out as AXValueRef,
                kAXValueCFRangeType,
                (&mut range as *mut CFRange).cast::<c_void>(),
            );
            CFRelease(out);
            if !ok || range.location < 0 || range.length < 0 {
                return Err(TextGeometryError::NoValue);
            }
            Ok((range.location as usize, range.length as usize))
        }
    }

    fn bounds_for_range(
        &self,
        location: usize,
        length: usize,
    ) -> Result<TextRect, TextGeometryError> {
        let cf_loc = isize::try_from(location).map_err(|_| TextGeometryError::NoValue)?;
        let cf_len = isize::try_from(length).map_err(|_| TextGeometryError::NoValue)?;
        unsafe {
            let range = CFRange {
                location: cf_loc,
                length: cf_len,
            };
            let param = AXValueCreate(kAXValueCFRangeType, (&range as *const CFRange).cast());
            if param.is_null() {
                return Err(TextGeometryError::NoValue);
            }
            let attr = CFString::new("AXBoundsForRange");
            let mut out: CFTypeRef = std::ptr::null();
            let err = AXUIElementCopyParameterizedAttributeValue(
                self.element,
                attr.as_concrete_TypeRef(),
                param as CFTypeRef,
                &mut out,
            );
            CFRelease(param as CFTypeRef);
            if err != kAXErrorSuccess {
                return Err(TextGeometryError::from_ax_error(err));
            }
            extract_text_rect_and_release(out)
        }
    }

    fn bounds_for_text_marker_range(&self) -> Result<TextRect, TextGeometryError> {
        unsafe {
            let marker_attr = CFString::new("AXSelectedTextMarkerRange");
            let mut marker_range: CFTypeRef = std::ptr::null();
            let err = AXUIElementCopyAttributeValue(
                self.element,
                marker_attr.as_concrete_TypeRef(),
                &mut marker_range,
            );
            if err != kAXErrorSuccess {
                return Err(TextGeometryError::from_ax_error(err));
            }
            if marker_range.is_null() {
                return Err(TextGeometryError::NoValue);
            }
            let bounds_attr = CFString::new("AXBoundsForTextMarkerRange");
            let mut out: CFTypeRef = std::ptr::null();
            let bounds_err = AXUIElementCopyParameterizedAttributeValue(
                self.element,
                bounds_attr.as_concrete_TypeRef(),
                marker_range,
                &mut out,
            );
            CFRelease(marker_range);
            if bounds_err != kAXErrorSuccess {
                return Err(TextGeometryError::from_ax_error(bounds_err));
            }
            extract_text_rect_and_release(out)
        }
    }

    fn element_frame(&self) -> Option<TextRect> {
        let [x, y, width, height] = unsafe { element_screen_rect(self.element)? };
        let rect = TextRect {
            x,
            y,
            width,
            height,
        };
        rect.is_finite().then_some(rect)
    }
}

unsafe fn extract_text_rect_and_release(out: CFTypeRef) -> Result<TextRect, TextGeometryError> {
    if out.is_null() {
        return Err(TextGeometryError::NoValue);
    }
    let mut cg_rect = NativeCGRect {
        origin: NativeCGPoint { x: 0.0, y: 0.0 },
        size: NativeCGSize {
            width: 0.0,
            height: 0.0,
        },
    };
    let ok = AXValueGetValue(
        out as AXValueRef,
        kAXValueCGRectType,
        (&mut cg_rect as *mut NativeCGRect).cast::<c_void>(),
    );
    CFRelease(out);
    if !ok {
        return Err(TextGeometryError::NoValue);
    }
    let rect = TextRect {
        x: cg_rect.origin.x,
        y: cg_rect.origin.y,
        width: cg_rect.size.width,
        height: cg_rect.size.height,
    };
    if !rect.is_finite() {
        return Err(TextGeometryError::NonFiniteGeometry);
    }
    Ok(rect)
}

fn effective_clip(
    element_frame: Option<TextRect>,
    visible_clip: Option<TextRect>,
) -> Option<TextRect> {
    match (element_frame.filter(|r| r.is_finite()), visible_clip.filter(|r| r.is_finite())) {
        (Some(elem), Some(clip)) => elem.intersect(clip).or(Some(clip)),
        (Some(elem), None) => Some(elem),
        (None, Some(clip)) => Some(clip),
        (None, None) => None,
    }
}

fn finalize_geometry(
    range: Option<(usize, usize)>,
    raw_rect: TextRect,
    fallback: TextGeometryFallback,
    element_frame: Option<TextRect>,
    visible_clip: Option<TextRect>,
    window_origin: (f64, f64),
    screenshot_scale: f64,
) -> Result<CaretGeometryResult, TextGeometryError> {
    if !raw_rect.is_finite()
        || !window_origin.0.is_finite()
        || !window_origin.1.is_finite()
        || !screenshot_scale.is_finite()
        || screenshot_scale <= 0.0
    {
        return Err(TextGeometryError::NonFiniteGeometry);
    }
    let clip = effective_clip(element_frame, visible_clip);
    let (rect, rect_clamped) = match clip {
        Some(bounds) => bounds.clamp_rect(raw_rect),
        None => (raw_rect, false),
    };
    let (raw_cx, raw_cy) = rect.center();
    let (cx, cy, pt_clamped) = match clip {
        Some(bounds) => bounds.clamp_point(raw_cx, raw_cy),
        None => (raw_cx, raw_cy, false),
    };
    let screenshot_x = ((cx - window_origin.0) * screenshot_scale).max(0.0);
    let screenshot_y = ((cy - window_origin.1) * screenshot_scale).max(0.0);
    Ok(CaretGeometryResult {
        range_location: range.map(|(loc, _)| loc),
        range_length: range.map(|(_, len)| len),
        rect,
        caret: CaretPoint {
            x: cx,
            y: cy,
            screenshot_x,
            screenshot_y,
        },
        clamped: rect_clamped || pt_clamped,
        fallback,
    })
}

/// Resolve character-box / caret geometry for a character `(location, length)`
/// range, gracefully falling back from `AXBoundsForRange` ->
/// `AXBoundsForTextMarkerRange` -> clamped element center.
pub fn resolve_range_geometry<S: TextGeometrySource>(
    source: &S,
    location: usize,
    length: usize,
    visible_clip: Option<TextRect>,
    window_origin: (f64, f64),
    screenshot_scale: f64,
) -> Result<CaretGeometryResult, TextGeometryError> {
    let elem_frame = source.element_frame();
    let (raw_rect, fallback) = match source.bounds_for_range(location, length) {
        Ok(rect) => (rect, TextGeometryFallback::None),
        Err(err) if err.is_unsupported_or_absent() => match source.bounds_for_text_marker_range() {
            Ok(rect) => (rect, TextGeometryFallback::TextMarkerRange),
            Err(marker_err) if marker_err.is_unsupported_or_absent() => {
                let frame = elem_frame.ok_or(marker_err)?;
                (frame, TextGeometryFallback::ElementBoundsCenter)
            }
            Err(other) => return Err(other),
        },
        Err(other) => return Err(other),
    };
    finalize_geometry(
        Some((location, length)),
        raw_rect,
        fallback,
        elem_frame,
        visible_clip,
        window_origin,
        screenshot_scale,
    )
}

/// Resolve character-box / caret geometry at a screen point `(screen_x, screen_y)`
/// via `AXRangeForPosition` -> `AXBoundsForRange`, falling back gracefully when
/// parameterized attributes are unsupported.
pub fn resolve_position_geometry<S: TextGeometrySource>(
    source: &S,
    screen_x: f64,
    screen_y: f64,
    visible_clip: Option<TextRect>,
    window_origin: (f64, f64),
    screenshot_scale: f64,
) -> Result<CaretGeometryResult, TextGeometryError> {
    if !screen_x.is_finite() || !screen_y.is_finite() {
        return Err(TextGeometryError::NonFiniteGeometry);
    }
    match source.range_for_position(screen_x, screen_y) {
        Ok((loc, len)) => resolve_range_geometry(
            source,
            loc,
            len,
            visible_clip,
            window_origin,
            screenshot_scale,
        ),
        Err(err) if err.is_unsupported_or_absent() => {
            let elem_frame = source.element_frame();
            let (raw_rect, fallback) = match source.bounds_for_text_marker_range() {
                Ok(rect) => (rect, TextGeometryFallback::TextMarkerRange),
                Err(marker_err) if marker_err.is_unsupported_or_absent() => {
                    let frame = elem_frame.ok_or(marker_err)?;
                    (frame, TextGeometryFallback::ElementBoundsCenter)
                }
                Err(other) => return Err(other),
            };
            finalize_geometry(
                None,
                raw_rect,
                fallback,
                elem_frame,
                visible_clip,
                window_origin,
                screenshot_scale,
            )
        }
        Err(other) => Err(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockTextGeometry {
        range_for_pos: Result<(usize, usize), TextGeometryError>,
        bounds_for_range: Result<TextRect, TextGeometryError>,
        marker_bounds: Result<TextRect, TextGeometryError>,
        frame: Option<TextRect>,
    }

    impl TextGeometrySource for MockTextGeometry {
        fn range_for_position(&self, _x: f64, _y: f64) -> Result<(usize, usize), TextGeometryError> {
            self.range_for_pos
        }

        fn bounds_for_range(
            &self,
            _location: usize,
            _length: usize,
        ) -> Result<TextRect, TextGeometryError> {
            self.bounds_for_range
        }

        fn bounds_for_text_marker_range(&self) -> Result<TextRect, TextGeometryError> {
            self.marker_bounds
        }

        fn element_frame(&self) -> Option<TextRect> {
            self.frame
        }
    }

    #[test]
    fn resolves_character_box_and_maps_hidpi_screenshot_coordinates() {
        let source = MockTextGeometry {
            range_for_pos: Ok((4, 1)),
            bounds_for_range: Ok(TextRect {
                x: 150.0,
                y: 220.0,
                width: 10.0,
                height: 18.0,
            }),
            marker_bounds: Err(TextGeometryError::AttributeUnsupported),
            frame: Some(TextRect {
                x: 100.0,
                y: 200.0,
                width: 400.0,
                height: 120.0,
            }),
        };
        let window_clip = TextRect {
            x: 100.0,
            y: 150.0,
            width: 800.0,
            height: 600.0,
        };
        // 2x Retina backing scale -> screen (155, 229) relative to (100, 150) = (110, 158) px.
        let res = resolve_position_geometry(
            &source,
            154.0,
            228.0,
            Some(window_clip),
            (100.0, 150.0),
            2.0,
        )
        .unwrap();
        assert_eq!(res.range_location, Some(4));
        assert_eq!(res.range_length, Some(1));
        assert_eq!(res.fallback, TextGeometryFallback::None);
        assert!(!res.clamped);
        assert_eq!(res.caret.x, 155.0);
        assert_eq!(res.caret.y, 229.0);
        assert_eq!(res.caret.screenshot_x, 110.0);
        assert_eq!(res.caret.screenshot_y, 158.0);
    }

    #[test]
    fn clamps_offscreen_character_box_strictly_inside_visible_element_clip() {
        let source = MockTextGeometry {
            range_for_pos: Ok((99, 1)),
            bounds_for_range: Ok(TextRect {
                x: 950.0,
                y: 780.0,
                width: 12.0,
                height: 16.0,
            }),
            marker_bounds: Err(TextGeometryError::AttributeUnsupported),
            frame: Some(TextRect {
                x: 100.0,
                y: 200.0,
                width: 400.0,
                height: 100.0,
            }),
        };
        let window_clip = TextRect {
            x: 100.0,
            y: 150.0,
            width: 300.0,
            height: 400.0,
        };
        // Effective clip is [100..400] x [200..300].
        let res = resolve_range_geometry(&source, 99, 1, Some(window_clip), (100.0, 150.0), 1.5)
            .unwrap();
        assert!(res.clamped);
        assert!(res.caret.x >= 100.0 && res.caret.x <= 400.0);
        assert!(res.caret.y >= 200.0 && res.caret.y <= 300.0);
        assert_eq!(res.caret.x, 400.0);
        assert_eq!(res.caret.y, 300.0);
        assert_eq!(res.caret.screenshot_x, 450.0);
        assert_eq!(res.caret.screenshot_y, 225.0);
    }

    #[test]
    fn falls_back_to_text_marker_range_then_element_center_on_unsupported_attributes() {
        // Unsupported AXBoundsForRange -> falls back to AXBoundsForTextMarkerRange.
        let marker_source = MockTextGeometry {
            range_for_pos: Err(TextGeometryError::ParameterizedAttributeUnsupported),
            bounds_for_range: Err(TextGeometryError::ParameterizedAttributeUnsupported),
            marker_bounds: Ok(TextRect {
                x: 210.0,
                y: 310.0,
                width: 2.0,
                height: 20.0,
            }),
            frame: Some(TextRect {
                x: 200.0,
                y: 300.0,
                width: 300.0,
                height: 50.0,
            }),
        };
        let res =
            resolve_range_geometry(&marker_source, 0, 1, None, (200.0, 300.0), 2.0).unwrap();
        assert_eq!(res.fallback, TextGeometryFallback::TextMarkerRange);
        assert_eq!(res.caret.x, 211.0);
        assert_eq!(res.caret.y, 320.0);
        assert_eq!(res.caret.screenshot_x, 22.0);
        assert_eq!(res.caret.screenshot_y, 40.0);

        // Both unsupported -> falls back to clamped element center.
        let elem_only = MockTextGeometry {
            range_for_pos: Err(TextGeometryError::AttributeUnsupported),
            bounds_for_range: Err(TextGeometryError::AttributeUnsupported),
            marker_bounds: Err(TextGeometryError::AttributeUnsupported),
            frame: Some(TextRect {
                x: 200.0,
                y: 300.0,
                width: 100.0,
                height: 40.0,
            }),
        };
        let res2 =
            resolve_position_geometry(&elem_only, 220.0, 310.0, None, (200.0, 300.0), 1.0).unwrap();
        assert_eq!(res2.fallback, TextGeometryFallback::ElementBoundsCenter);
        assert_eq!(res2.caret.x, 250.0);
        assert_eq!(res2.caret.y, 320.0);
        assert_eq!(res2.caret.screenshot_x, 50.0);
        assert_eq!(res2.caret.screenshot_y, 20.0);
    }

    #[test]
    fn maps_ax_unsupported_error_codes_and_rejects_non_finite_geometry() {
        assert_eq!(
            TextGeometryError::from_ax_error(kAXErrorAttributeUnsupported),
            TextGeometryError::AttributeUnsupported
        );
        assert_eq!(
            TextGeometryError::from_ax_error(kAXErrorParameterizedAttributeUnsupported),
            TextGeometryError::ParameterizedAttributeUnsupported
        );
        let nan_source = MockTextGeometry {
            range_for_pos: Ok((0, 1)),
            bounds_for_range: Ok(TextRect {
                x: f64::NAN,
                y: 10.0,
                width: 5.0,
                height: 5.0,
            }),
            marker_bounds: Err(TextGeometryError::AttributeUnsupported),
            frame: None,
        };
        assert_eq!(
            resolve_range_geometry(&nan_source, 0, 1, None, (0.0, 0.0), 1.0),
            Err(TextGeometryError::NonFiniteGeometry)
        );
    }
}
