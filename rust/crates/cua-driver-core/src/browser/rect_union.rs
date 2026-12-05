// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Bounded disjoint axis-aligned rectangle union for multi-overlay page
//! occlusion checks.
//!
//! Each inserted rectangle is decomposed against existing pieces so stored
//! pieces remain pairwise disjoint and capped at [`MAX_OCCLUSION_RECTS`].
//! Saturation is conservative: once saturated, callers fall back to
//! single-rectangle coverage rather than falsely marking visible nodes
//! occluded.

use serde_json::Value;

/// Upper bound on disjoint pieces retained by [`RectUnion`].
pub(crate) const MAX_OCCLUSION_RECTS: usize = 5_000;

/// Edge tolerance in CSS pixels for subpixel layout rounding and seams.
pub(crate) const OCCLUSION_EDGE_EPSILON: f64 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Rect {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) width: f64,
    pub(crate) height: f64,
}

impl Rect {
    pub(crate) fn from_value(value: &Value) -> Option<Self> {
        let values = value.as_array()?;
        let rect = Self {
            x: values.first()?.as_f64()?,
            y: values.get(1)?.as_f64()?,
            width: values.get(2)?.as_f64()?,
            height: values.get(3)?.as_f64()?,
        };
        (rect.x.is_finite()
            && rect.y.is_finite()
            && rect.width.is_finite()
            && rect.height.is_finite()
            && (rect.x + rect.width).is_finite()
            && (rect.y + rect.height).is_finite())
        .then_some(rect)
    }

    pub(crate) fn right(self) -> f64 {
        self.x + self.width
    }

    pub(crate) fn bottom(self) -> f64 {
        self.y + self.height
    }

    pub(crate) fn has_area(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width > 0.0
            && self.height > 0.0
            && self.right().is_finite()
            && self.bottom().is_finite()
    }

    pub(crate) fn intersects(self, other: Self) -> bool {
        self.has_area()
            && other.has_area()
            && self.x < other.right()
            && self.right() > other.x
            && self.y < other.bottom()
            && self.bottom() > other.y
    }

    pub(crate) fn expanded(self, margin: f64) -> Self {
        Self {
            x: self.x - margin,
            y: self.y - margin,
            width: self.width + margin * 2.0,
            height: self.height + margin * 2.0,
        }
    }

    pub(crate) fn covers(self, other: Self) -> bool {
        self.has_area()
            && other.has_area()
            && self.x <= other.x
            && self.y <= other.y
            && self.right() >= other.right()
            && self.bottom() >= other.bottom()
    }

    pub(crate) fn covers_with_epsilon(self, other: Self, epsilon: f64) -> bool {
        if !self.has_area() || !other.has_area() {
            return false;
        }
        let tol = epsilon
            .max(0.0)
            .min(other.width * 0.25)
            .min(other.height * 0.25);
        self.x <= other.x + tol
            && self.y <= other.y + tol
            && self.right() >= other.right() - tol
            && self.bottom() >= other.bottom() - tol
    }
}

/// Subtract `cut` from `base`, appending up to 4 disjoint residual strips
/// representing `base \ cut`.
fn subtract_rect(base: Rect, cut: Rect, out: &mut Vec<Rect>) {
    if !base.intersects(cut) {
        out.push(base);
        return;
    }

    let bx0 = base.x;
    let by0 = base.y;
    let bx1 = base.right();
    let by1 = base.bottom();

    let ix0 = bx0.max(cut.x);
    let iy0 = by0.max(cut.y);
    let ix1 = bx1.min(cut.right());
    let iy1 = by1.min(cut.bottom());

    // Top strip
    if iy0 > by0 {
        out.push(Rect {
            x: bx0,
            y: by0,
            width: bx1 - bx0,
            height: iy0 - by0,
        });
    }
    // Bottom strip
    if iy1 < by1 {
        out.push(Rect {
            x: bx0,
            y: iy1,
            width: bx1 - bx0,
            height: by1 - iy1,
        });
    }
    // Left strip (clamped vertically to [iy0, iy1])
    if ix0 > bx0 {
        out.push(Rect {
            x: bx0,
            y: iy0,
            width: ix0 - bx0,
            height: iy1 - iy0,
        });
    }
    // Right strip (clamped vertically to [iy0, iy1])
    if ix1 < bx1 {
        out.push(Rect {
            x: ix1,
            y: iy0,
            width: bx1 - ix1,
            height: iy1 - iy0,
        });
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct RectUnion {
    rects: Vec<Rect>,
    saturated: bool,
}

impl RectUnion {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_saturated(&self) -> bool {
        self.saturated
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.rects.len()
    }

    /// Insert `rect` into the disjoint union. Ignores NaN, infinite, and
    /// zero-area rectangles. Marks the union saturated if inserting would
    /// exceed [`MAX_OCCLUSION_RECTS`].
    pub(crate) fn insert(&mut self, rect: Rect) {
        if !rect.has_area() || self.saturated {
            return;
        }
        if self.rects.iter().any(|existing| existing.covers(rect)) {
            return;
        }

        let mut next = Vec::with_capacity(self.rects.len() + 1);
        for &existing in &self.rects {
            if !existing.intersects(rect) {
                next.push(existing);
            } else {
                subtract_rect(existing, rect, &mut next);
            }
            if next.len() >= MAX_OCCLUSION_RECTS {
                self.saturated = true;
                return;
            }
        }
        next.push(rect);
        if next.len() > MAX_OCCLUSION_RECTS {
            self.saturated = true;
            return;
        }
        self.rects = next;
    }

    /// Returns `true` when the union completely covers `target` within
    /// [`OCCLUSION_EDGE_EPSILON`]. Returns `false` for invalid/zero-area
    /// targets, empty unions, or saturated unions (safe fallback).
    pub(crate) fn fully_covers(&self, target: Rect) -> bool {
        if !target.has_area() || self.saturated || self.rects.is_empty() {
            return false;
        }
        let eps = OCCLUSION_EDGE_EPSILON
            .min(target.width * 0.25)
            .min(target.height * 0.25);

        let mut remaining = vec![target];
        let mut scratch = Vec::with_capacity(4);
        for &cover in &self.rects {
            if !cover.intersects(target) {
                continue;
            }
            let mut next_remaining = Vec::with_capacity(remaining.len());
            for piece in remaining {
                if !piece.intersects(cover) {
                    next_remaining.push(piece);
                } else {
                    scratch.clear();
                    subtract_rect(piece, cover, &mut scratch);
                    for residual in scratch.drain(..) {
                        if residual.width > eps && residual.height > eps {
                            next_remaining.push(residual);
                        }
                    }
                }
                if next_remaining.len() > MAX_OCCLUSION_RECTS {
                    return false;
                }
            }
            remaining = next_remaining;
            if remaining.is_empty() {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn composite_multi_overlay_coverage_handles_split_and_subpixel_seams() {
        let mut union = RectUnion::new();
        // Left and right panels jointly cover [10..110, 10..40] with a 0.3px seam.
        union.insert(r(0.0, 0.0, 59.8, 100.0));
        union.insert(r(60.1, 0.0, 60.0, 100.0));
        assert!(!union.is_saturated());
        assert!(union.fully_covers(r(10.0, 10.0, 100.0, 30.0)));

        // A 2px visible gap must NOT be treated as covered.
        let mut gapped = RectUnion::new();
        gapped.insert(r(0.0, 0.0, 58.0, 100.0));
        gapped.insert(r(60.0, 0.0, 60.0, 100.0));
        assert!(!gapped.fully_covers(r(10.0, 10.0, 100.0, 30.0)));
    }

    #[test]
    fn guards_nan_infinite_and_zero_area_rects() {
        let mut union = RectUnion::new();
        for bad in [
            r(f64::NAN, 0.0, 10.0, 10.0),
            r(0.0, f64::INFINITY, 10.0, 10.0),
            r(0.0, 0.0, 0.0, 10.0),
            r(0.0, 0.0, 10.0, -5.0),
        ] {
            union.insert(bad);
        }
        assert_eq!(union.len(), 0);
        assert!(!union.fully_covers(r(0.0, 0.0, 10.0, 10.0)));
        assert!(!union.fully_covers(r(f64::NAN, 0.0, 10.0, 10.0)));
        assert!(!union.fully_covers(r(0.0, 0.0, 0.0, 10.0)));
    }

    #[test]
    fn saturation_stops_growth_and_never_falsely_covers() {
        let mut union = RectUnion::new();
        for i in 0..(MAX_OCCLUSION_RECTS + 25) {
            let x = (i as f64) * 3.0;
            union.insert(r(x, 0.0, 1.0, 1.0));
        }
        assert!(union.is_saturated());
        assert!(union.len() <= MAX_OCCLUSION_RECTS);
        assert!(
            !union.fully_covers(r(0.0, 0.0, 1.0, 1.0)),
            "saturated union must decline composite coverage so caller falls back safely"
        );
    }

    #[test]
    fn empty_union_never_covers_subpixel_target() {
        let union = RectUnion::new();
        assert!(!union.fully_covers(r(10.0, 10.0, 0.25, 0.25)));
    }
}
