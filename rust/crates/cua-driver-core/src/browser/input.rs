// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Ref-to-point resolution shared by the browser input tools.
//!
//! A trusted CDP mouse event lands on whatever the page renders at the point,
//! not on the ref it was computed from. [`trusted_ref_point`] proves the point
//! is inside the frame's visible viewport, verifies layout stability, and
//! hit-tests to the ref (or one of its composed descendants — or an
//! unambiguous associated `<label>` for a 0x0 checkbox/radio input) before any
//! trusted event is sent, so an off-screen, unstable, or covered element is
//! refused instead of silently missed.

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::cdp_ws::CdpConnection;
use super::refusal::{BrowserRefusal, BrowserRefusalCode};
use super::store::{BrowserStore, FrameRef};

/// Walks from the hit node up through parents and shadow hosts. `this` is the
/// ref's node; nodes from another frame's JavaScript world fail to pass in,
/// which the caller treats as a miss.
const REF_HIT_ANCESTRY_CHECK: &str = "function(node) { /* cua_trusted_ref_hit */ \
    while (node) { \
        if (node === this) return true; \
        const root = node.getRootNode ? node.getRootNode() : null; \
        node = node.parentNode || (root && root.host) || null; \
    } \
    return false; \
}";

/// Centers an element in its scroll container without smooth-scroll animation
/// when an initial `DOM.scrollIntoViewIfNeeded` left it covered near a top or
/// bottom viewport edge (for example, under a sticky header or footer).
const CENTER_SCROLL_INTO_VIEW_JS: &str = "function() { /* cua_center_scroll */ \
    if (this && typeof this.scrollIntoView === 'function') { \
        this.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' }); \
        return true; \
    } \
    return false; \
}";

/// Resolves an unambiguous visible `<label>` associated with a 0x0
/// `<input type=\"checkbox|radio\">`. Returns `null` when the target is not a
/// checkbox/radio or when zero or multiple distinct visible labels match.
const RESOLVE_ASSOCIATED_LABEL_JS: &str = "function() { /* cua_resolve_associated_label */ \
    if (!this || String(this.tagName || '').toUpperCase() !== 'INPUT') return null; \
    const t = String(this.type || '').toLowerCase(); \
    if (t !== 'checkbox' && t !== 'radio') return null; \
    const visible = (el) => { \
        if (!el || !el.isConnected) return false; \
        const view = el.ownerDocument && el.ownerDocument.defaultView; \
        const cs = view && view.getComputedStyle ? view.getComputedStyle(el) : null; \
        if (cs && (cs.display === 'none' || cs.visibility === 'hidden' || parseFloat(cs.opacity) === 0)) { \
            return false; \
        } \
        const r = el.getBoundingClientRect ? el.getBoundingClientRect() : null; \
        return Boolean(r && r.width > 0 && r.height > 0); \
    }; \
    const candidates = []; \
    if (this.labels && this.labels.length > 0) { \
        for (const label of this.labels) { \
            if (visible(label) && !candidates.includes(label)) candidates.push(label); \
        } \
    } \
    const ancestor = this.closest ? this.closest('label') : null; \
    if (ancestor && ancestor.control === this && visible(ancestor) && !candidates.includes(ancestor)) { \
        candidates.push(ancestor); \
    } \
    return candidates.length === 1 ? candidates[0] : null; \
}";

const STABILITY_SAMPLE_INTERVAL: Duration = Duration::from_millis(30);
const STABILITY_MAX_SAMPLES: usize = 3;
const STABILITY_MAX_TOTAL: Duration = Duration::from_millis(120);
const STABILITY_MAX_DRIFT_PX: f64 = 1.0;
const EDGE_MARGIN_FRACTION: f64 = 0.20;
const QUADRANT_MIN_INSET_PX: f64 = 2.0;

/// Context for resolving sanitized metadata about an intercepting element in
/// the tab's latest snapshot when a trusted hit test reports `Covered`.
pub(crate) struct InterceptLookup<'a> {
    pub(crate) store: &'a BrowserStore,
    pub(crate) session: &'a str,
    pub(crate) target_id: &'a str,
    pub(crate) tab_id: &'a str,
    pub(crate) frame: &'a FrameRef,
}

/// A proved trusted input point together with the backend node id that must be
/// re-confirmed after entering focus emulation (normally the ref's own node,
/// or its unambiguous associated `<label>` for a 0x0 checkbox/radio).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ResolvedRefPoint {
    pub(crate) point: (f64, f64),
    pub(crate) hit_backend_node_id: i64,
}

/// Why a trusted point did not provably hit its ref.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefHitMiss {
    /// The point is outside the frame's visible viewport after scrolling.
    OutsideViewport,
    /// Nothing, or another element, is rendered at the point.
    Covered { hit_backend_node_id: Option<i64> },
    /// Consecutive layout samples drifted by more than 1 CSS px.
    Unstable,
}

impl RefHitMiss {
    fn as_str(self) -> &'static str {
        match self {
            Self::OutsideViewport => "outside_viewport",
            Self::Covered { .. } => "covered",
            Self::Unstable => "unstable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct QuadBox {
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
    center: (f64, f64),
}

impl QuadBox {
    fn from_box_model(box_model: &Value) -> Option<Self> {
        let quad = box_model.get("model")?.get("content")?.as_array()?;
        let values = quad
            .iter()
            .take(8)
            .map(Value::as_f64)
            .collect::<Option<Vec<_>>>()?;
        if values.len() < 8 || values.iter().any(|v| !v.is_finite()) {
            return None;
        }
        let xs = [values[0], values[2], values[4], values[6]];
        let ys = [values[1], values[3], values[5], values[7]];
        let min_x = xs.into_iter().fold(f64::INFINITY, f64::min);
        let max_x = xs.into_iter().fold(f64::NEG_INFINITY, f64::max);
        let min_y = ys.into_iter().fold(f64::INFINITY, f64::min);
        let max_y = ys.into_iter().fold(f64::NEG_INFINITY, f64::max);
        let center = (
            (values[0] + values[2] + values[4] + values[6]) / 4.0,
            (values[1] + values[3] + values[5] + values[7]) / 4.0,
        );
        if !center.0.is_finite() || !center.1.is_finite() {
            return None;
        }
        Some(Self {
            min_x,
            min_y,
            max_x,
            max_y,
            center,
        })
    }

    fn has_area(self) -> bool {
        (self.max_x - self.min_x) > 0.0 && (self.max_y - self.min_y) > 0.0
    }
}

/// Scroll the ref into view (best effort) and return its content-box center
/// in the frame's viewport CSS pixels.
pub(crate) async fn ref_point(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
) -> Result<(f64, f64), BrowserRefusal> {
    // Older Chromium lacks this method; the trusted hit test below catches a
    // ref it leaves off screen.
    let _ = conn
        .call(
            Some(cdp_session),
            "DOM.scrollIntoViewIfNeeded",
            json!({ "backendNodeId": backend_node_id }),
        )
        .await;
    ref_box(conn, cdp_session, backend_node_id)
        .await
        .map(|quad| quad.center)
}

async fn ref_box(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
) -> Result<QuadBox, BrowserRefusal> {
    let model = conn
        .call(
            Some(cdp_session),
            "DOM.getBoxModel",
            json!({ "backendNodeId": backend_node_id }),
        )
        .await
        .map_err(|_| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserRefStale,
                "the ref's node has no layout box; it left the DOM or is hidden",
            )
        })?;
    QuadBox::from_box_model(&model).ok_or_else(|| {
        BrowserRefusal::new(
            BrowserRefusalCode::BrowserRefStale,
            "the ref's node returned an unusable layout box",
        )
    })
}

async fn resolve_associated_label_backend(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
) -> Option<i64> {
    let input_obj = resolve_object(conn, cdp_session, backend_node_id).await?;
    let reply = conn
        .call(
            Some(cdp_session),
            "Runtime.callFunctionOn",
            json!({
                "objectId": input_obj,
                "functionDeclaration": RESOLVE_ASSOCIATED_LABEL_JS,
                "returnByValue": false,
            }),
        )
        .await
        .ok()?;
    let label_obj = reply.pointer("/result/objectId").and_then(Value::as_str)?;
    let described = conn
        .call(
            Some(cdp_session),
            "DOM.describeNode",
            json!({ "objectId": label_obj }),
        )
        .await
        .ok()?;
    let label_backend = described.pointer("/node/backendNodeId")?.as_i64()?;
    (label_backend != backend_node_id).then_some(label_backend)
}

async fn center_scroll_node(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
) -> bool {
    let Some(object_id) = resolve_object(conn, cdp_session, backend_node_id).await else {
        return false;
    };
    conn.call(
        Some(cdp_session),
        "Runtime.callFunctionOn",
        json!({
            "objectId": object_id,
            "functionDeclaration": CENTER_SCROLL_INTO_VIEW_JS,
            "returnByValue": true,
        }),
    )
    .await
    .ok()
    .and_then(|reply| reply.pointer("/result/value").and_then(Value::as_bool))
    == Some(true)
}

fn centers_stable(a: (f64, f64), b: (f64, f64)) -> bool {
    (a.0 - b.0).hypot(a.1 - b.1) <= STABILITY_MAX_DRIFT_PX
}

async fn stabilize_ref_box(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
    first_sample: QuadBox,
    intercept: Option<&InterceptLookup<'_>>,
) -> Result<QuadBox, BrowserRefusal> {
    let started = Instant::now();
    let mut prev = first_sample;
    for _ in 1..STABILITY_MAX_SAMPLES {
        let remaining = STABILITY_MAX_TOTAL.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(STABILITY_SAMPLE_INTERVAL.min(remaining)).await;
        let current = ref_box(conn, cdp_session, backend_node_id).await?;
        if centers_stable(prev.center, current.center) {
            return Ok(current);
        }
        prev = current;
    }
    let point = (prev.center.0.floor(), prev.center.1.floor());
    Err(miss_refusal(RefHitMiss::Unstable, point, intercept))
}

async fn sample_stable_ref_box(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
    intercept: Option<&InterceptLookup<'_>>,
) -> Result<QuadBox, BrowserRefusal> {
    let first = ref_box(conn, cdp_session, backend_node_id).await?;
    stabilize_ref_box(conn, cdp_session, backend_node_id, first, intercept).await
}

/// Scroll the ref into view, verify layout stability, and prove a trusted
/// mouse event at a clipped candidate point reaches the ref (or an unambiguous
/// associated `<label>` for a 0x0 checkbox/radio).
pub(crate) async fn trusted_ref_point(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
    intercept: Option<&InterceptLookup<'_>>,
) -> Result<ResolvedRefPoint, BrowserRefusal> {
    let _ = conn
        .call(
            Some(cdp_session),
            "DOM.scrollIntoViewIfNeeded",
            json!({ "backendNodeId": backend_node_id }),
        )
        .await;

    let (active_backend, initial_box) = match ref_box(conn, cdp_session, backend_node_id).await {
        Ok(quad) if quad.has_area() => (backend_node_id, quad),
        original => {
            if let Some(label_backend) =
                resolve_associated_label_backend(conn, cdp_session, backend_node_id).await
            {
                let _ = conn
                    .call(
                        Some(cdp_session),
                        "DOM.scrollIntoViewIfNeeded",
                        json!({ "backendNodeId": label_backend }),
                    )
                    .await;
                let label_box = ref_box(conn, cdp_session, label_backend).await?;
                (label_backend, label_box)
            } else {
                match original {
                    Ok(quad) => (backend_node_id, quad),
                    Err(refusal) => return Err(refusal),
                }
            }
        }
    };

    let stable_box =
        stabilize_ref_box(conn, cdp_session, active_backend, initial_box, intercept).await?;
    match probe_box_points(conn, cdp_session, active_backend, stable_box).await? {
        ProbeOutcome::Hit(point) => Ok(ResolvedRefPoint {
            point,
            hit_backend_node_id: active_backend,
        }),
        ProbeOutcome::Miss {
            miss: RefHitMiss::Covered {
                hit_backend_node_id,
            },
            point,
            viewport,
        } if viewport.is_near_vertical_edge(point.1) => {
            if center_scroll_node(conn, cdp_session, active_backend).await {
                let re_box =
                    sample_stable_ref_box(conn, cdp_session, active_backend, intercept).await?;
                match probe_box_points(conn, cdp_session, active_backend, re_box).await? {
                    ProbeOutcome::Hit(hit_pt) => Ok(ResolvedRefPoint {
                        point: hit_pt,
                        hit_backend_node_id: active_backend,
                    }),
                    ProbeOutcome::Miss { miss, point, .. } => {
                        Err(miss_refusal(miss, point, intercept))
                    }
                }
            } else {
                Err(miss_refusal(
                    RefHitMiss::Covered {
                        hit_backend_node_id,
                    },
                    point,
                    intercept,
                ))
            }
        }
        ProbeOutcome::Miss { miss, point, .. } => Err(miss_refusal(miss, point, intercept)),
    }
}

/// [`trusted_ref_point`] without scrolling: for a point that a later scroll
/// (another ref's) may have moved.
pub(crate) async fn trusted_ref_point_in_place(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
    intercept: Option<&InterceptLookup<'_>>,
) -> Result<ResolvedRefPoint, BrowserRefusal> {
    let quad = ref_box(conn, cdp_session, backend_node_id).await?;
    match probe_box_points(conn, cdp_session, backend_node_id, quad).await? {
        ProbeOutcome::Hit(point) => Ok(ResolvedRefPoint {
            point,
            hit_backend_node_id: backend_node_id,
        }),
        ProbeOutcome::Miss { miss, point, .. } => Err(miss_refusal(miss, point, intercept)),
    }
}

/// Prove again that a point [`trusted_ref_point`] returned still hits its ref.
/// Entering focus emulation runs page focus handlers, which can draw an
/// overlay over the point, so this runs after that and right before dispatch.
pub(crate) async fn confirm_ref_point(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
    point: (f64, f64),
    intercept: Option<&InterceptLookup<'_>>,
) -> Result<(), BrowserRefusal> {
    let viewport = fetch_viewport(conn, cdp_session).await?;
    match ref_hit_with_viewport(conn, cdp_session, backend_node_id, point, viewport).await {
        None => Ok(()),
        Some(miss) => Err(miss_refusal(miss, point, intercept)),
    }
}

/// Leave focus emulation after [`confirm_ref_point`] refused, and say so in
/// the refusal when that fails, because the page then stays focus-emulated.
pub(crate) async fn refuse_in_focus_emulation(
    conn: &CdpConnection,
    cdp_session: &str,
    mut refusal: BrowserRefusal,
) -> BrowserRefusal {
    let Err(error) = conn
        .call(
            Some(cdp_session),
            "Emulation.setFocusEmulationEnabled",
            json!({ "enabled": false }),
        )
        .await
    else {
        return refusal;
    };
    refusal.message = format!(
        "{} Focus emulation could not be restored afterwards ({error}).",
        refusal.message
    );
    let mut detail = refusal.detail.take().unwrap_or_else(|| json!({}));
    detail["focus_emulation_restored"] = json!(false);
    refusal.with_detail(detail)
}

enum ProbeOutcome {
    Hit((f64, f64)),
    Miss {
        miss: RefHitMiss,
        point: (f64, f64),
        viewport: FrameViewport,
    },
}

async fn fetch_viewport(
    conn: &CdpConnection,
    cdp_session: &str,
) -> Result<FrameViewport, BrowserRefusal> {
    let metrics = conn
        .call(Some(cdp_session), "Page.getLayoutMetrics", json!({}))
        .await
        .map_err(|error| check_failed(format!("Page.getLayoutMetrics failed: {error}")))?;
    FrameViewport::parse(&metrics)
        .ok_or_else(|| check_failed("Page.getLayoutMetrics returned no usable viewport".to_owned()))
}

fn candidate_probe_points(quad: QuadBox, viewport: FrameViewport) -> Vec<(f64, f64)> {
    let vx0 = viewport.visible_x;
    let vy0 = viewport.visible_y;
    let vx1 = viewport.visible_x + viewport.width;
    let vy1 = viewport.visible_y + viewport.height;

    let cx0 = quad.min_x.max(vx0);
    let cy0 = quad.min_y.max(vy0);
    let cx1 = quad.max_x.min(vx1);
    let cy1 = quad.max_y.min(vy1);
    let cw = cx1 - cx0;
    let ch = cy1 - cy0;
    if cw <= 0.0 || ch <= 0.0 {
        return Vec::new();
    }

    let dx = (cw * 0.25).max(QUADRANT_MIN_INSET_PX).min(cw * 0.49);
    let dy = (ch * 0.25).max(QUADRANT_MIN_INSET_PX).min(ch * 0.49);

    let raw_candidates = [
        ((cx0 + cx1) * 0.5, (cy0 + cy1) * 0.5),
        (cx0 + dx, cy0 + dy),
        (cx1 - dx, cy0 + dy),
        (cx0 + dx, cy1 - dy),
        (cx1 - dx, cy1 - dy),
    ];

    let mut out = Vec::with_capacity(5);
    for (rx, ry) in raw_candidates {
        let mut x = rx.floor();
        let mut y = ry.floor();
        if x >= vx1 {
            x = (vx1 - 1.0).floor();
        }
        if y >= vy1 {
            y = (vy1 - 1.0).floor();
        }
        if x < vx0 {
            x = vx0.ceil();
        }
        if y < vy0 {
            y = vy0.ceil();
        }
        let pt = (x, y);
        if viewport.contains(pt) && !out.contains(&pt) {
            out.push(pt);
        }
    }
    out
}

async fn probe_box_points(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
    quad: QuadBox,
) -> Result<ProbeOutcome, BrowserRefusal> {
    let viewport = fetch_viewport(conn, cdp_session).await?;
    let candidates = candidate_probe_points(quad, viewport);
    if candidates.is_empty() {
        let fallback = (quad.center.0.floor(), quad.center.1.floor());
        return Ok(ProbeOutcome::Miss {
            miss: RefHitMiss::OutsideViewport,
            point: fallback,
            viewport,
        });
    }

    let primary_point = candidates[0];
    let mut first_hit_backend: Option<i64> = None;
    for pt in candidates {
        match ref_hit_with_viewport(conn, cdp_session, backend_node_id, pt, viewport).await {
            None => return Ok(ProbeOutcome::Hit(pt)),
            Some(RefHitMiss::Covered {
                hit_backend_node_id,
            }) => {
                if first_hit_backend.is_none() {
                    first_hit_backend = hit_backend_node_id;
                }
            }
            Some(RefHitMiss::OutsideViewport | RefHitMiss::Unstable) => {}
        }
    }
    Ok(ProbeOutcome::Miss {
        miss: RefHitMiss::Covered {
            hit_backend_node_id: first_hit_backend,
        },
        point: primary_point,
        viewport,
    })
}

async fn ref_hit_with_viewport(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
    point: (f64, f64),
    viewport: FrameViewport,
) -> Option<RefHitMiss> {
    if !viewport.contains(point) {
        return Some(RefHitMiss::OutsideViewport);
    }

    // Chromium hit-tests this method in document coordinates: at a scrolled
    // offset, viewport coordinates report "No node found".
    let (doc_x, doc_y) = viewport.to_document(point);
    let hit = match conn
        .call(
            Some(cdp_session),
            "DOM.getNodeForLocation",
            json!({
                "x": doc_x as i64,
                "y": doc_y as i64,
                "includeUserAgentShadowDOM": false,
                "ignorePointerEventsNone": false,
            }),
        )
        .await
    {
        Ok(hit) => hit,
        // Chromium answers an empty point with an error, not an empty result.
        Err(_) => {
            return Some(RefHitMiss::Covered {
                hit_backend_node_id: None,
            })
        }
    };
    let Some(hit_backend) = hit.get("backendNodeId").and_then(Value::as_i64) else {
        return Some(RefHitMiss::Covered {
            hit_backend_node_id: None,
        });
    };
    if hit_backend == backend_node_id {
        return None;
    }

    let (Some(target), Some(hit_object)) = (
        resolve_object(conn, cdp_session, backend_node_id).await,
        resolve_object(conn, cdp_session, hit_backend).await,
    ) else {
        return Some(RefHitMiss::Covered {
            hit_backend_node_id: Some(hit_backend),
        });
    };
    let contained = conn
        .call(
            Some(cdp_session),
            "Runtime.callFunctionOn",
            json!({
                "objectId": target,
                "functionDeclaration": REF_HIT_ANCESTRY_CHECK,
                "arguments": [{ "objectId": hit_object }],
                "returnByValue": true,
            }),
        )
        .await
        .ok()
        .and_then(|reply| reply.pointer("/result/value").and_then(Value::as_bool))
        == Some(true);
    (!contained).then_some(RefHitMiss::Covered {
        hit_backend_node_id: Some(hit_backend),
    })
}

/// The frame's visible region, in the viewport CSS pixels `DOM.getBoxModel`
/// reports, plus the layout viewport's document scroll offset.
#[derive(Debug, Clone, Copy, PartialEq)]
struct FrameViewport {
    visible_x: f64,
    visible_y: f64,
    width: f64,
    height: f64,
    scroll_x: f64,
    scroll_y: f64,
}

impl FrameViewport {
    fn parse(metrics: &Value) -> Option<Self> {
        let number = |path: &str| {
            metrics
                .pointer(path)
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite())
        };
        let viewport = Self {
            // Pinch zoom shifts the visible region inside the layout viewport.
            visible_x: number("/cssVisualViewport/offsetX").unwrap_or(0.0),
            visible_y: number("/cssVisualViewport/offsetY").unwrap_or(0.0),
            width: number("/cssVisualViewport/clientWidth")?,
            height: number("/cssVisualViewport/clientHeight")?,
            scroll_x: number("/cssLayoutViewport/pageX")?,
            scroll_y: number("/cssLayoutViewport/pageY")?,
        };
        (viewport.width > 0.0 && viewport.height > 0.0).then_some(viewport)
    }

    fn contains(self, (x, y): (f64, f64)) -> bool {
        x.is_finite()
            && y.is_finite()
            && x >= self.visible_x
            && y >= self.visible_y
            && x < self.visible_x + self.width
            && y < self.visible_y + self.height
    }

    fn is_near_vertical_edge(self, y: f64) -> bool {
        let margin = self.height * EDGE_MARGIN_FRACTION;
        y <= self.visible_y + margin || y >= self.visible_y + self.height - margin
    }

    fn to_document(self, (x, y): (f64, f64)) -> (f64, f64) {
        (x + self.scroll_x, y + self.scroll_y)
    }
}

fn miss_refusal(
    miss: RefHitMiss,
    (x, y): (f64, f64),
    intercept: Option<&InterceptLookup<'_>>,
) -> BrowserRefusal {
    let reason = match miss {
        RefHitMiss::OutsideViewport => "is outside the visible viewport",
        RefHitMiss::Covered { .. } => {
            "does not hit the ref's element (another element covers it)"
        }
        RefHitMiss::Unstable => "moved while sampling its layout box (unstable animation or reflow)",
    };
    let mut detail = json!({
        "requested_route": "trusted",
        "hit_test": miss.as_str(),
        "x": x,
        "y": y,
        "alternative_route": "dom_event",
        "alternative_requires_ref": true,
        "trusted_delivery_attempted": false,
    });
    if let (
        RefHitMiss::Covered {
            hit_backend_node_id: Some(hit_backend),
        },
        Some(lookup),
    ) = (miss, intercept)
    {
        if let Some(info) = lookup.store.lookup_node_in_latest_snapshot(
            lookup.session,
            lookup.target_id,
            lookup.tab_id,
            lookup.frame,
            hit_backend,
        ) {
            if let Some(intercepted_json) = info.to_json() {
                detail["intercepted_by"] = intercepted_json;
            }
        }
    }
    BrowserRefusal::new(
        BrowserRefusalCode::BrowserInputTrustUnavailable,
        format!(
            "the ref's trusted input point ({x:.0}, {y:.0}) {reason}, so a trusted event would \
             land elsewhere; nothing was sent. Refresh page state, or use \
             input_route=\"dom_event\" to dispatch on the element itself"
        ),
    )
    .with_detail(detail)
}

fn check_failed(message: String) -> BrowserRefusal {
    BrowserRefusal::new(
        BrowserRefusalCode::BrowserInputTrustUnavailable,
        format!("the trusted input hit test could not run ({message}); nothing was sent"),
    )
    .with_detail(json!({ "trusted_delivery_attempted": false }))
}

async fn resolve_object(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
) -> Option<String> {
    conn.call(
        Some(cdp_session),
        "DOM.resolveNode",
        json!({ "backendNodeId": backend_node_id }),
    )
    .await
    .ok()?
    .pointer("/object/objectId")?
    .as_str()
    .map(str::to_owned)
}

/// Center of the content quad from a `DOM.getBoxModel` result.
#[cfg(test)]
pub(crate) fn quad_center(box_model: &Value) -> Option<(f64, f64)> {
    QuadBox::from_box_model(box_model).map(|quad| quad.center)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quad_center_rejects_malformed_models() {
        assert_eq!(
            quad_center(&json!({ "model": { "content": [0, 0, 10, 0, 10, 20, 0, 20] } })),
            Some((5.0, 10.0))
        );
        assert_eq!(
            quad_center(&json!({ "model": { "content": [0, 0] } })),
            None
        );
        assert_eq!(
            quad_center(&json!({ "model": { "content": [0, 0, "x", 0, 10, 20, 0, 20] } })),
            None
        );
    }

    fn metrics(offset_y: f64, height: f64, page_y: f64) -> Value {
        json!({
            "cssVisualViewport": {
                "offsetX": 0.0, "offsetY": offset_y,
                "clientWidth": 800.0, "clientHeight": height,
            },
            "cssLayoutViewport": { "pageX": 0.0, "pageY": page_y },
        })
    }

    #[test]
    fn viewport_excludes_the_far_edges() {
        let viewport = FrameViewport::parse(&metrics(0.0, 725.0, 0.0)).unwrap();
        assert!(viewport.contains((442.0, 685.0)));
        assert!(!viewport.contains((442.0, 725.0)));
        assert!(!viewport.contains((800.0, 10.0)));
        assert!(!viewport.contains((-1.0, 10.0)));
        assert!(!viewport.contains((f64::NAN, 10.0)));
    }

    #[test]
    fn pinch_zoom_moves_the_visible_region() {
        let viewport = FrameViewport::parse(&metrics(300.0, 319.0, 0.0)).unwrap();
        assert!(!viewport.contains((10.0, 100.0)));
        assert!(viewport.contains((10.0, 400.0)));
        assert!(!viewport.contains((10.0, 619.0)));
    }

    #[test]
    fn hit_test_points_are_document_coordinates() {
        let viewport = FrameViewport::parse(&metrics(0.0, 600.0, 1211.0)).unwrap();
        assert_eq!(viewport.to_document((100.0, 319.0)), (100.0, 1530.0));
    }

    #[test]
    fn viewport_metrics_without_a_size_are_unusable() {
        assert_eq!(FrameViewport::parse(&json!({})), None);
        assert_eq!(FrameViewport::parse(&metrics(0.0, 0.0, 0.0)), None);
    }

    #[test]
    fn candidate_points_clip_to_viewport_and_order_center_then_inset_quadrants() {
        let viewport = FrameViewport::parse(&metrics(0.0, 600.0, 0.0)).unwrap();
        // Partially offscreen on top: y=-20..60 clips to 0..60.
        let quad = QuadBox {
            min_x: 100.0,
            min_y: -20.0,
            max_x: 200.0,
            max_y: 60.0,
            center: (150.0, 20.0),
        };
        let pts = candidate_probe_points(quad, viewport);
        assert_eq!(pts[0], (150.0, 30.0), "clipped center must be probed first");
        assert_eq!(pts.len(), 5);
        assert_eq!(pts[1], (125.0, 15.0));
        assert_eq!(pts[2], (175.0, 15.0));
        assert_eq!(pts[3], (125.0, 45.0));
        assert_eq!(pts[4], (175.0, 45.0));
    }

    #[test]
    fn edge_margin_detects_top_and_bottom_twenty_percent_bands() {
        let viewport = FrameViewport::parse(&metrics(0.0, 500.0, 0.0)).unwrap();
        assert!(viewport.is_near_vertical_edge(50.0));
        assert!(viewport.is_near_vertical_edge(100.0));
        assert!(!viewport.is_near_vertical_edge(250.0));
        assert!(viewport.is_near_vertical_edge(400.0));
        assert!(viewport.is_near_vertical_edge(480.0));
    }
}
