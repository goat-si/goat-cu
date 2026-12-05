// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Point ownership for element clicks.
//!
//! A snapshot frame is where the toolkit *said* an element is; a real pointer
//! press lands on whatever the toolkit *draws* there. The two disagree when a
//! view that is not on screen still reports its rows with frames: Qt's
//! `QAccessibleTableCell::state()` never derives `invisible` from its view, so
//! the QListView of a QFileDialog in Detail mode (a QStackedWidget page that is
//! not current) lists every row over the visible QTreeView. Pressing the
//! list-row centre hit the tree's "Name" column header and flipped the sort
//! order instead of selecting the file (VLC "Convert / Save", round 7).
//!
//! Before a press, ask the toolkit's own `GetAccessibleAtPoint` who owns the
//! resolved point. The observed object (or an ancestor of the deepest hit)
//! owning it means the press is honest. Otherwise look for the same-named
//! selectable item of the table-like container the point really belongs to
//! (the visible tree row) and press that; failing that the caller falls back
//! to the element's AT-SPI action or refuses with the owner named.

use super::*;

/// The accessible that owns a screen point, as the toolkit answers it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PointOwner {
    pub object_ref: ObjectRef,
    pub role: String,
    pub name: String,
}

impl PointOwner {
    /// `tree item "Desktop"` / `column header` (unnamed).
    pub fn describe(&self) -> String {
        if self.name.is_empty() {
            format!("{} (unnamed)", self.role)
        } else {
            format!("{} \"{}\"", self.role, self.name)
        }
    }
}

/// What a hit-test of an element's press point found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PointOwnership {
    /// The element itself, or one of its descendants, owns the point.
    Owned,
    /// Another object owns the point, but a same-named selectable item of a
    /// table-like container on the owner's chain has a point of its own.
    Redirect {
        owner: PointOwner,
        target: PointOwner,
        /// Screen centre of `target`.
        screen_point: (i32, i32),
    },
    /// Another object owns the point and no equivalent item was found.
    Mismatch { owner: PointOwner },
    /// The toolkit could not be asked (Wayland, no application, no
    /// `GetAccessibleAtPoint` answer, timeout): the press proceeds unchecked.
    Unknown,
}

/// Rows of a table-like container the name lookup may redirect to.
fn is_row_container_role(role_lower: &str) -> bool {
    matches!(role_lower, "tree" | "tree table" | "table" | "list")
}

/// Children a redirect lookup reads from one container at most.
const REDIRECT_CHILDREN_CAP: usize = 512;

/// Smallest visible span (px) worth pressing; a sliver at the viewport edge
/// is too easy to miss by a rounding pixel.
const MIN_VISIBLE_SPAN: i32 = 2;

/// Press point for an item of a table-like container: the centre of the part
/// of `item` inside `viewport` (both `(x, y, width, height)` in screen
/// pixels). Rows of a large, scrolled table report their full extents, so the
/// raw centre of a wide or partly scrolled-out row can sit outside the visible
/// viewport and land on another control. `None` when the item is not visible
/// in the viewport; an unknown viewport keeps the item's own centre.
fn visible_press_point(
    item: (i32, i32, i32, i32),
    viewport: Option<(i32, i32, i32, i32)>,
) -> Option<(i32, i32)> {
    if item.2 <= 0 || item.3 <= 0 {
        return None;
    }
    let (x, y, w, h) = match viewport {
        None => item,
        Some(view) => {
            let left = item.0.max(view.0);
            let top = item.1.max(view.1);
            let right = item
                .0
                .saturating_add(item.2)
                .min(view.0.saturating_add(view.2));
            let bottom = item
                .1
                .saturating_add(item.3)
                .min(view.1.saturating_add(view.3));
            (left, top, right - left, bottom - top)
        }
    };
    (w >= MIN_VISIBLE_SPAN && h >= MIN_VISIBLE_SPAN).then(|| (x + w / 2, y + h / 2))
}

/// Trusted screen extents of `acc`, when it has a Component.
async fn trusted_screen_extents(
    acc: &AccessibleProxy<'_>,
    display: Option<(u32, u32)>,
) -> Option<(i32, i32, i32, i32)> {
    let proxies = call(acc.proxies()).await?.ok()?;
    let component = call(proxies.component()).await?.ok()?;
    let raw = call(component.get_extents(CoordType::Screen)).await?.ok()?;
    screen_extents_trusted(raw, display).then_some(raw)
}

async fn describe_node(node: &HitNode<'_>) -> PointOwner {
    let role = call(node.acc.get_role_name())
        .await
        .and_then(Result::ok)
        .unwrap_or_default();
    let name = reportable_name(&node.acc, &role.to_ascii_lowercase()).await;
    PointOwner {
        object_ref: ObjectRef {
            bus: node.oref.name.clone(),
            path: node.oref.path.clone(),
        },
        role,
        name,
    }
}

/// The same-named selectable item among the children of the table-like
/// containers on `chain` (deepest first), with its trusted screen centre.
async fn same_named_item_on_chain(
    conn: &AccessibilityConnection,
    chain: &[HitNode<'_>],
    name: &str,
    display: Option<(u32, u32)>,
) -> Option<(PointOwner, (i32, i32))> {
    for node in chain.iter().rev().skip(1) {
        let Some(Ok(role)) = call(node.acc.get_role_name()).await else {
            continue;
        };
        if !is_row_container_role(&role.trim().to_ascii_lowercase()) {
            continue;
        }
        let viewport = trusted_screen_extents(&node.acc, display).await;
        let Some(Ok(children)) = call(raw_children(conn.connection(), &node.oref)).await else {
            continue;
        };
        for child in children.iter().take(REDIRECT_CHILDREN_CAP) {
            let Some(Ok(acc)) = call(accessible_for(conn, child)).await else {
                continue;
            };
            let Some(Ok(child_name)) = call(acc.name()).await else {
                continue;
            };
            if child_name != name {
                continue;
            }
            let Some(Ok(child_role)) = call(acc.get_role_name()).await else {
                continue;
            };
            if !is_selectable_item_role(&child_role) {
                continue;
            }
            let Some(raw) = trusted_screen_extents(&acc, display).await else {
                continue;
            };
            let Some(centre) = visible_press_point(raw, viewport) else {
                continue;
            };
            return Some((
                PointOwner {
                    object_ref: ObjectRef {
                        bus: child.name.clone(),
                        path: child.path.clone(),
                    },
                    role: child_role,
                    name: child_name,
                },
                centre,
            ));
        }
    }
    None
}

/// Screen point to toolkit `Window` coordinates for `GetAccessibleAtPoint`.
///
/// GTK4 snapshot frames are `screen = client_origin + gtk_inset + window_xy`
/// (`window_to_screen_offset`): `GetExtents(Screen)` collapses to `(0, 0)`, so
/// the driver rebuilds them from `CoordType::Window` plus `_GTK_FRAME_EXTENTS`.
/// Asking at-point with only `client_origin` subtracted lands one shadow away,
/// on the neighbouring control — GNOME Calculator's "1" was reported as owned
/// by the "." label, and the press was refused. Drop the inset when that
/// collapse is what the snapshot used. Trusted Screen extents (GTK3, Qt, GTK
/// 4.6) were stored unchanged, so `screen_extents_collapsed` stays false and
/// the inset is not removed from a point that never had it added.
fn window_coords_for_hit(
    screen: (i32, i32),
    client_origin: (i32, i32),
    gtk_inset: Option<(i32, i32)>,
    screen_extents_collapsed: bool,
) -> (i32, i32) {
    let (mut x, mut y) = (
        screen.0.saturating_sub(client_origin.0),
        screen.1.saturating_sub(client_origin.1),
    );
    if screen_extents_collapsed {
        if let Some((left, top)) = gtk_inset {
            x = x.saturating_sub(left);
            y = y.saturating_sub(top);
        }
    }
    (x, y)
}

/// `true` when this element's `GetExtents(Screen)` is the GTK4 `(0, 0)`
/// collapse (or otherwise unusable): the snapshot then rebuilt the frame from
/// `Window` coordinates plus `_GTK_FRAME_EXTENTS`. A failed query returns
/// `false`. Subtracting an inset we did not confirm would move a correct
/// GTK3/Qt point onto a neighbour.
async fn gtk_screen_extents_collapsed(
    conn: &AccessibilityConnection,
    observed: &RawObjectRef,
    display: Option<(u32, u32)>,
) -> bool {
    let Some(Ok(acc)) = call(accessible_for(conn, observed)).await else {
        return false;
    };
    let Some(Ok(proxies)) = call(acc.proxies()).await else {
        return false;
    };
    let Some(Ok(component)) = call(proxies.component()).await else {
        return false;
    };
    let Some(Ok(raw)) = call(component.get_extents(CoordType::Screen)).await else {
        return false;
    };
    !screen_extents_trusted(raw, display)
}

/// Who owns screen point `(sx, sy)` of window `xid` in `pid`'s application,
/// relative to the snapshot object `observed` a click is about to press.
/// Blocking; bounded by [`INPUT_QUERY_BUDGET`]. Never errors: an unanswered
/// question is [`PointOwnership::Unknown`].
pub fn point_ownership(
    pid: u32,
    xid: u64,
    observed: &ObjectRef,
    sx: i32,
    sy: i32,
) -> PointOwnership {
    if crate::wayland::is_wayland() {
        return PointOwnership::Unknown;
    }
    let Some(client_origin) = x11_window_origin(xid) else {
        return PointOwnership::Unknown;
    };
    // Read on this blocking thread. The async hit-test below only consumes it.
    let gtk_inset = gtk_frame_extents(xid);
    let display = x11_display_size();
    let observed_raw = raw_ref(observed);
    let result: Result<PointOwnership> = bounded_for(
        INPUT_QUERY_BUDGET,
        async {
            let _bus = shared_connection().await?;
            let conn: &AccessibilityConnection = &_bus;
            let Some(app) = app_for_pid(conn, pid).await? else {
                return Ok(PointOwnership::Unknown);
            };
            let seeds: Vec<RawObjectRef> = match call(app.get_children()).await {
                Some(Ok(children)) => children
                    .into_iter()
                    .filter_map(|child| RawObjectRef::from_atspi(&child))
                    .collect(),
                _ => return Ok(PointOwnership::Unknown),
            };
            let scoped = resolve_window_frame(conn, pid, xid, &seeds).await;
            // GTK is not a frame-coordinate toolkit, so the VCL rebase below is
            // a no-op there and the CSD inverse above it does not disturb VCL
            // (LibreOffice has no `_GTK_FRAME_EXTENTS`).
            let collapsed = gtk_inset.is_some()
                && gtk_screen_extents_collapsed(conn, &observed_raw, display).await;
            let (win_x, win_y) =
                window_coords_for_hit((sx, sy), client_origin, gtk_inset, collapsed);
            let (hit_x, hit_y) = match scoped {
                Some(ordinal) => {
                    let frame_origin = decoration_frame_origin(conn, &app, &seeds[ordinal]).await;
                    at_point_toolkit_coords((win_x, win_y), Some(client_origin), frame_origin)
                }
                None => (win_x, win_y),
            };
            let ordered: Vec<RawObjectRef> = match scoped {
                Some(ordinal) => seeds.get(ordinal).cloned().into_iter().collect(),
                None => seeds,
            };
            let stacking = SiblingStacking::of_app(&app).await;
            for seed in ordered {
                let chain = descend_at_point(conn, seed, hit_x, hit_y, stacking).await;
                if chain.len() <= 1 {
                    continue;
                }
                if chain.iter().any(|node| node.oref == observed_raw) {
                    return Ok(PointOwnership::Owned);
                }
                let deepest = chain.last().expect("chain has more than one node");
                // The toolkit stopped at one of the target's own containers
                // (a web document answers with its `panel` / `filler`): it
                // cannot resolve the point any deeper, which is not evidence
                // that a different control owns it.
                if is_ancestor_of(conn, &deepest.oref, &observed_raw).await {
                    return Ok(PointOwnership::Unknown);
                }
                // GTK4 buttons wrap a slightly smaller inner label, and
                // GetAccessibleAtPoint returns that label without the button
                // on the descent chain. The label is still inside the control
                // the snapshot named, so the press is honest. A sibling (the
                // "." next to "1") is not an ancestor match and stays a mismatch.
                if is_ancestor_of(conn, &observed_raw, &deepest.oref).await {
                    return Ok(PointOwnership::Owned);
                }
                let owner = describe_node(deepest).await;
                let observed_name = match call(accessible_for(conn, &observed_raw)).await {
                    Some(Ok(acc)) => call(acc.name())
                        .await
                        .and_then(Result::ok)
                        .unwrap_or_default(),
                    _ => String::new(),
                };
                if !observed_name.is_empty() {
                    if let Some((target, screen_point)) =
                        same_named_item_on_chain(conn, &chain, &observed_name, display).await
                    {
                        if target.object_ref != observed.clone() {
                            return Ok(PointOwnership::Redirect {
                                owner,
                                target,
                                screen_point,
                            });
                        }
                    }
                }
                return Ok(PointOwnership::Mismatch { owner });
            }
            Ok(PointOwnership::Unknown)
        },
        || Ok(PointOwnership::Unknown),
    );
    result.unwrap_or(PointOwnership::Unknown)
}

/// Whether `ancestor` is on `node`'s parent chain (bounded).
async fn is_ancestor_of(
    conn: &AccessibilityConnection,
    ancestor: &RawObjectRef,
    node: &RawObjectRef,
) -> bool {
    let same = |a: &RawObjectRef, b: &RawObjectRef| a.name == b.name && a.path == b.path;
    let mut current = node.clone();
    for _ in 0..32 {
        let Some(Ok(acc)) = call(accessible_for(conn, &current)).await else {
            return false;
        };
        let Some(Ok(parent)) = call(acc.parent()).await else {
            return false;
        };
        let Some(parent) = RawObjectRef::from_atspi(&parent) else {
            return false;
        };
        if same(&parent, ancestor) {
            return true;
        }
        if same(&parent, &current) {
            return false;
        }
        current = parent;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_description_names_role_and_name() {
        let owner = PointOwner {
            object_ref: ObjectRef {
                bus: ":1.9".into(),
                path: "/a".into(),
            },
            role: "column header".into(),
            name: String::new(),
        };
        assert_eq!(owner.describe(), "column header (unnamed)");
        let named = PointOwner {
            name: "Desktop".into(),
            role: "tree item".into(),
            ..owner
        };
        assert_eq!(named.describe(), "tree item \"Desktop\"");
    }

    #[test]
    fn row_containers_are_the_table_like_roles() {
        assert!(is_row_container_role("tree"));
        assert!(is_row_container_role("tree table"));
        assert!(is_row_container_role("list"));
        assert!(!is_row_container_role("panel"));
        assert!(!is_row_container_role("menu"));
    }

    #[test]
    fn fully_visible_item_is_pressed_at_its_centre() {
        let view = Some((0, 0, 800, 600));
        assert_eq!(
            visible_press_point((100, 100, 200, 20), view),
            Some((200, 110))
        );
        assert_eq!(
            visible_press_point((100, 100, 200, 20), None),
            Some((200, 110))
        );
    }

    #[test]
    fn row_wider_than_the_viewport_is_pressed_inside_it() {
        // A 3000 px row in a 600 px wide table: the raw centre (1500) is off
        // to the right of the viewport.
        assert_eq!(
            visible_press_point((0, 300, 3000, 20), Some((0, 0, 600, 600))),
            Some((300, 310))
        );
    }

    #[test]
    fn row_scrolled_past_a_corner_is_pressed_in_the_visible_corner() {
        // Row hangs off the bottom-right corner of the viewport.
        assert_eq!(
            visible_press_point((500, 580, 400, 40), Some((0, 0, 600, 600))),
            Some((550, 590))
        );
    }

    #[test]
    fn row_outside_or_at_a_sliver_of_the_viewport_is_not_pressed() {
        let view = Some((0, 0, 600, 600));
        assert_eq!(visible_press_point((0, 700, 600, 20), view), None);
        assert_eq!(visible_press_point((0, 599, 600, 20), view), None);
        assert_eq!(visible_press_point((0, 0, 0, 20), view), None);
    }

    #[test]
    fn gtk4_csd_inset_comes_back_off_a_collapsed_screen_point() {
        // `_GTK_FRAME_EXTENTS` left/top of 61/55 (the parser fixture) and a
        // GNOME calculator button about 64×44. Snapshot stored
        // screen = client + inset + window. At-point must recover window.
        assert_eq!(
            window_coords_for_hit((504, 506), (400, 40), Some((61, 55)), true),
            (43, 411)
        );
    }

    #[test]
    fn trusted_screen_extents_do_not_subtract_the_gtk_inset() {
        // GTK3 / Qt / GTK 4.6 keep the real Screen extent. Removing the shadow
        // would slide the press onto the next control.
        assert_eq!(
            window_coords_for_hit((504, 506), (400, 40), Some((61, 55)), false),
            (104, 466)
        );
        assert_eq!(
            window_coords_for_hit((504, 506), (400, 40), None, true),
            (104, 466)
        );
    }

    #[test]
    fn no_display_is_unknown_not_an_error() {
        let observed = ObjectRef {
            bus: ":1.9".into(),
            path: "/org/a11y/atspi/accessible/1".into(),
        };
        let display = crate::test_env::unreachable_x11_display();
        let ownership = point_ownership(1, 0x1234, &observed, 10, 10);
        drop(display);
        assert_eq!(ownership, PointOwnership::Unknown);
    }
}
