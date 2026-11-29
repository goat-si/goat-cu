// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Deterministic compact AX tree pruning passes.
//!
//! Operates purely on flat depth-annotated AX node lists without mutating
//! indexed/actionable elements or summary boundaries. Every pass is idempotent
//! and preserves DFS ordering.

use super::tree::AXNode;

/// Roles treated as pure layout wrappers when they carry no label, value,
/// actions, or element index.
const ELIDABLE_WRAPPER_ROLES: &[&str] = &[
    "AXGroup",
    "AXGenericElement",
    "AXScrollArea",
    "AXSplitGroup",
    "AXLayoutArea",
    "AXLayoutItem",
    "AXUnknown",
];

/// Decorative leaf roles that contribute no semantic information when they have
/// no label, value, help, actions, or element index.
const DECORATIVE_LEAF_ROLES: &[&str] = &[
    "AXImage",
    "AXSplitter",
    "AXGrowArea",
    "AXRuler",
    "AXRulerMarker",
    "AXStaticText",
];

/// Counters describing what [`prune_compact_nodes`] removed or normalized.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PruneStats {
    pub dropped_decorative_leaves: usize,
    pub collapsed_wrappers: usize,
    pub dropped_empty_containers: usize,
    pub dropped_echo_texts: usize,
    pub normalized_depths: usize,
}

impl PruneStats {
    pub fn total_removed(&self) -> usize {
        self.dropped_decorative_leaves
            + self.collapsed_wrappers
            + self.dropped_empty_containers
            + self.dropped_echo_texts
    }
}

fn non_empty_trimmed(opt: Option<&str>) -> Option<&str> {
    opt.map(str::trim).filter(|s| !s.is_empty())
}

fn has_semantic_payload(node: &AXNode) -> bool {
    node.element_index.is_some()
        || !node.actions.is_empty()
        || !node.custom_actions.is_empty()
        || node.owned_row_label.is_some()
        || non_empty_trimmed(node.title.as_deref()).is_some()
        || non_empty_trimmed(node.value.as_deref()).is_some()
        || non_empty_trimmed(node.description.as_deref()).is_some()
        || non_empty_trimmed(node.help.as_deref()).is_some()
        || non_empty_trimmed(node.url.as_deref()).is_some()
}

fn is_zero_area(frame: Option<[f64; 4]>) -> bool {
    matches!(frame, Some([_, _, w, h]) if w <= 0.0 || h <= 0.0)
}

fn parent_index_of(nodes: &[AXNode], index: usize) -> Option<usize> {
    let depth = nodes[index].depth;
    if depth == 0 {
        return None;
    }
    nodes[..index].iter().rposition(|n| n.depth < depth)
}

/// Pass 1: drop unindexed, payload-free decorative leaves (including zero-area
/// unindexed leaves with no children).
fn drop_decorative_leaves(nodes: &mut Vec<AXNode>) -> usize {
    let mut keep = vec![true; nodes.len()];
    let mut removed = 0;
    for i in 0..nodes.len() {
        let is_leaf = nodes
            .get(i + 1)
            .is_none_or(|next| next.depth <= nodes[i].depth);
        if !is_leaf || has_semantic_payload(&nodes[i]) {
            continue;
        }
        let decorative =
            DECORATIVE_LEAF_ROLES.contains(&nodes[i].role.as_str()) || is_zero_area(nodes[i].frame);
        if decorative {
            keep[i] = false;
            removed += 1;
        }
    }
    retain_by_mask(nodes, &keep);
    removed
}

/// Pass 2: drop unindexed `AXStaticText` leaf echoes whose trimmed value
/// repeats their immediate parent's title, description, value, or help while
/// carrying no distinct metadata (`title`, `description`, `help`, `url`, or
/// custom actions).
fn drop_echo_static_texts(nodes: &mut Vec<AXNode>) -> usize {
    let mut keep = vec![true; nodes.len()];
    let mut removed = 0;
    for i in 0..nodes.len() {
        let node = &nodes[i];
        if node.role != "AXStaticText"
            || node.element_index.is_some()
            || !node.actions.is_empty()
            || !node.custom_actions.is_empty()
            || node.owned_row_label.is_some()
            || non_empty_trimmed(node.title.as_deref()).is_some()
            || non_empty_trimmed(node.description.as_deref()).is_some()
            || non_empty_trimmed(node.help.as_deref()).is_some()
            || non_empty_trimmed(node.url.as_deref()).is_some()
        {
            continue;
        }
        let is_leaf = nodes.get(i + 1).is_none_or(|next| next.depth <= node.depth);
        if !is_leaf {
            continue;
        }
        let Some(text) = non_empty_trimmed(node.value.as_deref()) else {
            continue;
        };
        let Some(parent_idx) = parent_index_of(nodes, i) else {
            continue;
        };
        let parent = &nodes[parent_idx];
        let repeats = [
            non_empty_trimmed(parent.title.as_deref()),
            non_empty_trimmed(parent.description.as_deref()),
            non_empty_trimmed(parent.value.as_deref()),
            non_empty_trimmed(parent.help.as_deref()),
        ]
        .into_iter()
        .flatten()
        .any(|candidate| candidate == text);
        if repeats {
            keep[i] = false;
            removed += 1;
        }
    }
    retain_by_mask(nodes, &keep);
    removed
}

/// Pass 3: drop unindexed payload-free layout containers that have no surviving
/// descendants.
fn drop_empty_containers(nodes: &mut Vec<AXNode>) -> usize {
    let mut keep = vec![true; nodes.len()];
    let mut removed = 0;
    for i in 0..nodes.len() {
        let is_leaf = nodes
            .get(i + 1)
            .is_none_or(|next| next.depth <= nodes[i].depth);
        if is_leaf
            && !has_semantic_payload(&nodes[i])
            && ELIDABLE_WRAPPER_ROLES.contains(&nodes[i].role.as_str())
        {
            keep[i] = false;
            removed += 1;
        }
    }
    retain_by_mask(nodes, &keep);
    removed
}

/// Pass 4: collapse single-child unnamed layout wrapper chains in O(N) time,
/// promoting each collapsed wrapper's descendants without reparenting them
/// under preceding siblings.
fn collapse_single_child_wrappers(nodes: &mut Vec<AXNode>) -> usize {
    let len = nodes.len();
    if len == 0 {
        return 0;
    }
    // Single O(N) pass: count direct children per node via ancestor stack.
    let mut direct_children = vec![0usize; len];
    let mut stack: Vec<(usize, usize)> = Vec::new(); // (index, depth)
    for (i, node) in nodes.iter().enumerate() {
        while stack.last().is_some_and(|&(_, d)| d >= node.depth) {
            stack.pop();
        }
        if let Some(&(parent_idx, _)) = stack.last() {
            direct_children[parent_idx] += 1;
        }
        stack.push((i, node.depth));
    }

    let mut keep = vec![true; len];
    let mut collapsed = 0;
    for (i, node) in nodes.iter().enumerate() {
        if direct_children[i] == 1
            && !has_semantic_payload(node)
            && ELIDABLE_WRAPPER_ROLES.contains(&node.role.as_str())
        {
            keep[i] = false;
            collapsed += 1;
        }
    }
    if collapsed == 0 {
        return 0;
    }

    // Single O(N) pass: track active depth shift contributed by collapsed
    // wrapper ancestors and apply it to each kept descendant before retaining.
    let mut shift_stack: Vec<(usize, usize)> = Vec::new(); // (orig_depth, shift_contribution)
    let mut active_shift = 0usize;
    let orig_depths: Vec<usize> = nodes.iter().map(|n| n.depth).collect();
    for i in 0..len {
        let orig = orig_depths[i];
        while shift_stack.last().is_some_and(|&(d, _)| d >= orig) {
            let (_, contrib) = shift_stack.pop().unwrap();
            active_shift = active_shift.saturating_sub(contrib);
        }
        if keep[i] {
            nodes[i].depth = orig.saturating_sub(active_shift);
            shift_stack.push((orig, 0));
        } else {
            let child_depth = orig_depths.get(i + 1).copied().unwrap_or(orig);
            let contrib = child_depth.saturating_sub(orig);
            active_shift += contrib;
            shift_stack.push((orig, contrib));
        }
    }
    retain_by_mask(nodes, &keep);
    collapsed
}

/// Pass 5: normalize depths so no node sits more than one level deeper than its
/// immediate structural predecessor (preventing depth gaps).
fn normalize_depths(nodes: &mut [AXNode]) -> usize {
    let mut adjusted = 0;
    let mut stack: Vec<(usize, usize)> = Vec::new(); // (original_depth, normalized_depth)
    for node in nodes.iter_mut() {
        let orig = node.depth;
        while stack
            .last()
            .is_some_and(|&(prev_orig, _)| prev_orig >= orig)
        {
            stack.pop();
        }
        let target = match stack.last() {
            None => 0,
            Some(&(_, parent_norm)) => parent_norm + 1,
        };
        if node.depth != target {
            node.depth = target;
            adjusted += 1;
        }
        stack.push((orig, target));
    }
    adjusted
}

fn retain_by_mask<T>(items: &mut Vec<T>, keep: &[bool]) {
    let mut idx = 0;
    items.retain(|_| {
        let k = keep[idx];
        idx += 1;
        k
    });
}

/// Run the full deterministic compact AX pruning pipeline on `nodes` in place
/// to a fixed point so the transformation is strictly idempotent.
///
/// Preserves every indexed/actionable node, every node with an owned row label,
/// and the relative DFS order of all surviving nodes.
pub fn prune_compact_nodes(nodes: &mut Vec<AXNode>) -> PruneStats {
    let mut stats = PruneStats::default();
    loop {
        let decorative = drop_decorative_leaves(nodes);
        let echo = drop_echo_static_texts(nodes);
        let empty = drop_empty_containers(nodes);
        let collapsed = collapse_single_child_wrappers(nodes);
        stats.dropped_decorative_leaves += decorative;
        stats.dropped_echo_texts += echo;
        stats.dropped_empty_containers += empty;
        stats.collapsed_wrappers += collapsed;
        if decorative + echo + empty + collapsed == 0 {
            break;
        }
    }
    stats.normalized_depths += normalize_depths(nodes);
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ax::vocabulary::CanonicalEvidence;

    fn make_node(role: &str, depth: usize, index: Option<usize>) -> AXNode {
        AXNode {
            owned_row_label: None,
            canonical: CanonicalEvidence::default(),
            element_index: index,
            role: role.to_owned(),
            title: None,
            value: None,
            description: None,
            placeholder: None,
            subrole: None,
            identifier: None,
            help: None,
            actions: index
                .map(|_| vec!["AXPress".to_owned()])
                .unwrap_or_default(),
            custom_actions: Vec::new(),
            element_ptr: 0,
            depth,
            parent_element_index: None,
            frame: Some([0.0, 0.0, 100.0, 24.0]),
            value_state: None,
            value_description: None,
            min_value: None,
            max_value: None,
            enabled: Some(true),
            selected: None,
            url: None,
            in_web_content: false,
        }
    }

    #[test]
    fn collapses_nested_unnamed_wrappers_and_preserves_indexed_button() {
        let mut window = make_node("AXWindow", 0, None);
        window.title = Some("Main".into());
        let g1 = make_node("AXGroup", 1, None);
        let g2 = make_node("AXScrollArea", 2, None);
        let mut button = make_node("AXButton", 3, Some(0));
        button.title = Some("Submit".into());

        let mut nodes = vec![window, g1, g2, button];
        let stats = prune_compact_nodes(&mut nodes);

        assert_eq!(stats.collapsed_wrappers, 2);
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].role, "AXWindow");
        assert_eq!(nodes[0].depth, 0);
        assert_eq!(nodes[1].role, "AXButton");
        assert_eq!(nodes[1].element_index, Some(0));
        assert_eq!(nodes[1].depth, 1);
    }

    #[test]
    fn drops_decorative_leaves_empty_containers_and_echo_text() {
        let mut window = make_node("AXWindow", 0, None);
        window.title = Some("Editor".into());

        let empty_group = make_node("AXGroup", 1, None);
        let empty_img = make_node("AXImage", 2, None);

        let mut button = make_node("AXButton", 1, Some(0));
        button.title = Some("Save".into());
        let mut echo = make_node("AXStaticText", 2, None);
        echo.value = Some("Save".into());
        let mut distinct = make_node("AXStaticText", 2, None);
        distinct.value = Some("Cmd+S".into());

        let mut zero_area = make_node("AXStaticText", 1, None);
        zero_area.frame = Some([0.0, 0.0, 0.0, 0.0]);

        let mut nodes = vec![
            window,
            empty_group,
            empty_img,
            button,
            echo,
            distinct,
            zero_area,
        ];
        let stats = prune_compact_nodes(&mut nodes);

        assert_eq!(stats.dropped_decorative_leaves, 2);
        assert_eq!(stats.dropped_echo_texts, 1);
        assert_eq!(stats.dropped_empty_containers, 1);
        let roles: Vec<(&str, usize)> = nodes.iter().map(|n| (n.role.as_str(), n.depth)).collect();
        assert_eq!(
            roles,
            vec![("AXWindow", 0), ("AXButton", 1), ("AXStaticText", 2)]
        );
        assert_eq!(nodes[2].value.as_deref(), Some("Cmd+S"));
    }

    #[test]
    fn pruning_is_idempotent_and_normalizes_depth_gaps() {
        let mut root = make_node("AXWindow", 2, None);
        root.title = Some("Doc".into());
        let mut field = make_node("AXTextField", 6, Some(0));
        field.value = Some("hello".into());
        let mut child_text = make_node("AXStaticText", 10, None);
        child_text.value = Some("hint".into());

        let mut nodes = vec![root, field, child_text];
        let first = prune_compact_nodes(&mut nodes);
        assert_eq!(first.normalized_depths, 3);
        assert_eq!(
            nodes.iter().map(|n| n.depth).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );

        let second = prune_compact_nodes(&mut nodes);
        assert_eq!(second, PruneStats::default());
    }

    #[test]
    fn preserves_indexed_empty_group_and_owned_row_label() {
        let mut root = make_node("AXWindow", 0, None);
        root.title = Some("List".into());
        let indexed_group = make_node("AXGroup", 1, Some(0));
        let mut owned_row = make_node("AXGroup", 1, None);
        owned_row.owned_row_label = Some(None);

        let mut nodes = vec![root, indexed_group, owned_row];
        let stats = prune_compact_nodes(&mut nodes);
        assert_eq!(stats.total_removed(), 0);
        assert_eq!(nodes.len(), 3);
    }

    #[test]
    fn fixed_point_pruning_drops_revealed_echoes_nested_decorative_leaves_and_keeps_metadata() {
        let mut button = make_node("AXButton", 0, Some(0));
        button.title = Some("Save".into());
        let wrapper = make_node("AXGroup", 1, None);
        let mut wrapped_echo = make_node("AXStaticText", 2, None);
        wrapped_echo.value = Some("Save".into());

        // Static text whose value matches parent title but carries extra help must stay.
        let mut annotated_echo = make_node("AXStaticText", 1, None);
        annotated_echo.value = Some("Save".into());
        annotated_echo.help = Some("Saves the current document".into());

        // Nested decorative images must both vanish in a single call.
        let img_outer = make_node("AXImage", 1, None);
        let img_inner = make_node("AXImage", 2, None);

        let mut nodes = vec![
            button,
            wrapper,
            wrapped_echo,
            annotated_echo,
            img_outer,
            img_inner,
        ];
        let first = prune_compact_nodes(&mut nodes);
        assert_eq!(first.collapsed_wrappers, 1);
        assert_eq!(first.dropped_echo_texts, 1);
        assert_eq!(first.dropped_decorative_leaves, 2);
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[1].help.as_deref(), Some("Saves the current document"));

        // Strictly idempotent on second call.
        assert_eq!(prune_compact_nodes(&mut nodes), PruneStats::default());
    }

    #[test]
    fn collapsing_wrapper_after_sibling_preserves_sibling_depth() {
        let mut window = make_node("AXWindow", 0, None);
        window.title = Some("Toolbar".into());
        let mut btn_a = make_node("AXButton", 1, Some(0));
        btn_a.title = Some("A".into());
        let wrapper = make_node("AXGroup", 1, None);
        let mut btn_b = make_node("AXButton", 2, Some(1));
        btn_b.title = Some("B".into());
        let mut btn_c = make_node("AXButton", 1, Some(2));
        btn_c.title = Some("C".into());

        let mut nodes = vec![window, btn_a, wrapper, btn_b, btn_c];
        let stats = prune_compact_nodes(&mut nodes);
        assert_eq!(stats.collapsed_wrappers, 1);
        let summary: Vec<(&str, usize)> = nodes
            .iter()
            .map(|n| (n.title.as_deref().unwrap_or(""), n.depth))
            .collect();
        assert_eq!(summary, vec![("Toolbar", 0), ("A", 1), ("B", 1), ("C", 1)]);
    }
}
