// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! O(N log N) Longest Increasing Subsequence (LIS) AX tree diff.
//!
//! Compares two rendered accessibility snapshots by pairing surviving elements
//! in monotonic order, emitting compact updates (`~`), insertions (`+`), and
//! range-compressed removed IDs (`16-18, 20-21`). When the total change count
//! exceeds the caller's budget, [`diff_trees`] returns `None` so callers fall
//! back to sending the full snapshot.

use std::collections::{HashMap, HashSet, VecDeque};

use super::tree::AXNode;

/// One rendered line of an AX snapshot prepared for structural diffing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub id: u32,
    pub depth: u16,
    pub fingerprint: u64,
    pub rendered: String,
}

/// One atomic change in a [`TreeDiff`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffChange {
    Update { at: usize, line: DiffLine },
    Insert { at: usize, lines: Vec<DiffLine> },
    Remove { removed_ids: Vec<u32> },
}

/// Compact representation of the delta between two AX snapshots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeDiff {
    pub changes: Vec<DiffChange>,
    pub preserved_count: usize,
    pub removed_ids: Vec<u32>,
}

impl TreeDiff {
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// Render the diff as a compact human/LLM-readable delta block.
    pub fn format_compact(&self) -> String {
        let mut out = Vec::new();
        for change in &self.changes {
            match change {
                DiffChange::Update { line, .. } => {
                    let indent = "  ".repeat(usize::from(line.depth));
                    out.push(format!("~ {indent}{}", line.rendered));
                }
                DiffChange::Insert { lines, .. } => {
                    for line in lines {
                        let indent = "  ".repeat(usize::from(line.depth));
                        out.push(format!("+ {indent}{}", line.rendered));
                    }
                }
                DiffChange::Remove { removed_ids } => {
                    if !removed_ids.is_empty() {
                        out.push(format!("- removed: {}", format_id_ranges(removed_ids)));
                    }
                }
            }
        }
        out.join("\n")
    }
}

/// Deterministic 64-bit FNV-1a fingerprint for an AX node's semantic identity.
pub fn fingerprint_node(
    role: &str,
    title: Option<&str>,
    value: Option<&str>,
    description: Option<&str>,
    depth: u16,
) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut hash = OFFSET_BASIS;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(PRIME);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(PRIME);
    };

    feed(&depth.to_le_bytes());
    feed(role.as_bytes());
    feed(title.unwrap_or_default().as_bytes());
    feed(value.unwrap_or_default().as_bytes());
    feed(description.unwrap_or_default().as_bytes());
    hash
}

/// High-bit tag separating synthetic unindexed container IDs from real
/// interactive `element_index` IDs so the two namespaces never collide.
pub const UNINDEXED_ID_BIT: u32 = 1 << 31;

fn is_unindexed_id(id: u32) -> bool {
    (id & UNINDEXED_ID_BIT) != 0
}

/// Build [`DiffLine`] entries from walked [`AXNode`]s and rendered lines.
pub fn diff_lines_from_nodes(nodes: &[AXNode], rendered_lines: &[String]) -> Vec<DiffLine> {
    nodes
        .iter()
        .enumerate()
        .map(|(idx, node)| {
            let id = node
                .element_index
                .and_then(|i| u32::try_from(i).ok())
                .filter(|&i| i < UNINDEXED_ID_BIT)
                .unwrap_or_else(|| {
                    UNINDEXED_ID_BIT | (u32::try_from(idx).unwrap_or(u32::MAX) & !UNINDEXED_ID_BIT)
                });
            let depth = u16::try_from(node.depth).unwrap_or(u16::MAX);
            let rendered = rendered_lines.get(idx).cloned().unwrap_or_default();
            DiffLine {
                id,
                depth,
                fingerprint: fingerprint_node(
                    &node.role,
                    node.title.as_deref(),
                    node.value.as_deref(),
                    node.description.as_deref(),
                    depth,
                ),
                rendered,
            }
        })
        .collect()
}

/// Compress sorted unique IDs into hyphenated runs (e.g. `"16-18, 20-21"`).
pub fn format_id_ranges(ids: &[u32]) -> String {
    let mut sorted: Vec<u32> = ids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for id in sorted {
        match runs.last_mut() {
            Some((_, end)) if id == *end + 1 => *end = id,
            _ => runs.push((id, id)),
        }
    }
    runs.into_iter()
        .map(|(a, b)| {
            if a == b {
                a.to_string()
            } else {
                format!("{a}-{b}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// O(N log N) longest strictly increasing subsequence.
///
/// Returns the indices into `seq` belonging to a longest strictly increasing
/// subsequence, in strictly increasing order.
pub fn longest_increasing_subsequence_indices(seq: &[usize]) -> Vec<usize> {
    if seq.is_empty() {
        return Vec::new();
    }
    // `tail_indices[len - 1]` holds the index in `seq` of the smallest tail
    // element ending an increasing subsequence of length `len`.
    let mut tail_indices: Vec<usize> = Vec::new();
    let mut prev_index: Vec<Option<usize>> = vec![None; seq.len()];

    for (i, &val) in seq.iter().enumerate() {
        let pos = tail_indices.partition_point(|&tail_i| seq[tail_i] < val);
        if pos > 0 {
            prev_index[i] = Some(tail_indices[pos - 1]);
        }
        if pos == tail_indices.len() {
            tail_indices.push(i);
        } else {
            tail_indices[pos] = i;
        }
    }

    let mut lis = Vec::with_capacity(tail_indices.len());
    let mut cursor = tail_indices.last().copied();
    while let Some(idx) = cursor {
        lis.push(idx);
        cursor = prev_index[idx];
    }
    lis.reverse();
    lis
}

/// Compute an O(N log N) LIS-based diff between `prev` and `next`.
///
/// Returns `None` when total changes (`updates + inserted lines + removed IDs`)
/// exceed `budget`, signaling the caller to emit the full snapshot instead.
pub fn diff_trees(prev: &[DiffLine], next: &[DiffLine], budget: usize) -> Option<TreeDiff> {
    // 1. Index previous lines by exact (id, depth, fingerprint), bare id, and
    //    (depth, fingerprint) so duplicate IDs never steal an exact match.
    let mut prev_by_exact: HashMap<(u32, u16, u64), VecDeque<usize>> = HashMap::new();
    let mut prev_by_id: HashMap<u32, VecDeque<usize>> = HashMap::new();
    let mut prev_by_fp: HashMap<(u16, u64), VecDeque<usize>> = HashMap::new();
    for (idx, line) in prev.iter().enumerate() {
        prev_by_exact
            .entry((line.id, line.depth, line.fingerprint))
            .or_default()
            .push_back(idx);
        prev_by_id.entry(line.id).or_default().push_back(idx);
        prev_by_fp
            .entry((line.depth, line.fingerprint))
            .or_default()
            .push_back(idx);
    }

    // 2. Pair each `next` line with a unique `prev` index:
    //    (a) exact (id, depth, fingerprint),
    //    (b) bare id (updated element keeping its stable id),
    //    (c) (depth, fingerprint) structural anchor fallback.
    let mut used_prev = vec![false; prev.len()];
    let mut paired_prev: Vec<Option<usize>> = vec![None; next.len()];

    for (next_idx, line) in next.iter().enumerate() {
        if let Some(queue) = prev_by_exact.get_mut(&(line.id, line.depth, line.fingerprint)) {
            while let Some(candidate) = queue.pop_front() {
                if !used_prev[candidate] {
                    used_prev[candidate] = true;
                    paired_prev[next_idx] = Some(candidate);
                    break;
                }
            }
        }
    }

    for (next_idx, line) in next.iter().enumerate() {
        if paired_prev[next_idx].is_some() {
            continue;
        }
        if let Some(queue) = prev_by_id.get_mut(&line.id) {
            while let Some(candidate) = queue.pop_front() {
                if !used_prev[candidate] {
                    used_prev[candidate] = true;
                    paired_prev[next_idx] = Some(candidate);
                    break;
                }
            }
        }
    }

    for (next_idx, line) in next.iter().enumerate() {
        if paired_prev[next_idx].is_some() {
            continue;
        }
        if let Some(queue) = prev_by_fp.get_mut(&(line.depth, line.fingerprint)) {
            while let Some(candidate) = queue.pop_front() {
                if !used_prev[candidate] {
                    used_prev[candidate] = true;
                    paired_prev[next_idx] = Some(candidate);
                    break;
                }
            }
        }
    }

    // 3. Extract the longest order-preserving subsequence of paired elements
    //    via O(N log N) LIS so surviving siblings keep their relative order.
    let paired_next_positions: Vec<(usize, usize)> = paired_prev
        .iter()
        .enumerate()
        .filter_map(|(next_idx, opt)| opt.map(|prev_idx| (next_idx, prev_idx)))
        .collect();
    let prev_seq: Vec<usize> = paired_next_positions.iter().map(|&(_, p)| p).collect();
    let lis_positions = longest_increasing_subsequence_indices(&prev_seq);

    let mut anchored_next: HashSet<usize> = HashSet::with_capacity(lis_positions.len());
    let mut anchored_prev: HashSet<usize> = HashSet::with_capacity(lis_positions.len());
    for pos in lis_positions {
        let (next_idx, prev_idx) = paired_next_positions[pos];
        anchored_next.insert(next_idx);
        anchored_prev.insert(prev_idx);
    }

    // 4. Emit Updates for anchored lines whose content changed, grouped Inserts
    //    for newly added or reordered lines, and a single Remove for vanished IDs.
    let mut changes: Vec<DiffChange> = Vec::new();
    let mut preserved_count = 0usize;
    let mut change_cost = 0usize;
    let mut pending_insert: Option<(usize, Vec<DiffLine>)> = None;

    let flush_insert = |pending: &mut Option<(usize, Vec<DiffLine>)>,
                        out: &mut Vec<DiffChange>,
                        cost: &mut usize| {
        if let Some((at, lines)) = pending.take() {
            *cost += lines.len();
            out.push(DiffChange::Insert { at, lines });
        }
    };

    for (next_idx, line) in next.iter().enumerate() {
        if anchored_next.contains(&next_idx) {
            flush_insert(&mut pending_insert, &mut changes, &mut change_cost);
            let prev_idx = paired_prev[next_idx].expect("anchored line must be paired");
            let old = &prev[prev_idx];
            if old.rendered == line.rendered
                && old.depth == line.depth
                && old.fingerprint == line.fingerprint
            {
                preserved_count += 1;
            } else {
                change_cost += 1;
                changes.push(DiffChange::Update {
                    at: next_idx,
                    line: line.clone(),
                });
            }
        } else {
            match pending_insert.as_mut() {
                Some((_, lines)) => lines.push(line.clone()),
                None => pending_insert = Some((next_idx, vec![line.clone()])),
            }
        }
    }
    flush_insert(&mut pending_insert, &mut changes, &mut change_cost);

    // Track IDs still anchored in `prev` so duplicate-ID lines never falsely
    // claim a still-live ID was removed; deduplicate and skip synthetic
    // unindexed container tags in the reported removed-ID list.
    let anchored_prev_ids: HashSet<u32> = anchored_prev.iter().map(|&idx| prev[idx].id).collect();
    let mut seen_removed = HashSet::new();
    let mut removed_ids: Vec<u32> = Vec::new();
    let mut unanchored_unindexed_removals = 0usize;
    for (idx, line) in prev.iter().enumerate() {
        if anchored_prev.contains(&idx) {
            continue;
        }
        if is_unindexed_id(line.id) {
            unanchored_unindexed_removals += 1;
        } else if !anchored_prev_ids.contains(&line.id) && seen_removed.insert(line.id) {
            removed_ids.push(line.id);
        }
    }
    change_cost += removed_ids.len() + unanchored_unindexed_removals;
    if !removed_ids.is_empty() {
        changes.push(DiffChange::Remove {
            removed_ids: removed_ids.clone(),
        });
    }

    if change_cost > budget {
        return None;
    }

    Some(TreeDiff {
        changes,
        preserved_count,
        removed_ids,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(id: u32, depth: u16, rendered: &str) -> DiffLine {
        DiffLine {
            id,
            depth,
            fingerprint: fingerprint_node("AXButton", Some(rendered), None, None, depth),
            rendered: rendered.to_owned(),
        }
    }

    #[test]
    fn format_id_ranges_compresses_runs_and_deduplicates() {
        assert_eq!(format_id_ranges(&[16, 17, 18, 20, 21]), "16-18, 20-21");
        assert_eq!(format_id_ranges(&[]), "");
        assert_eq!(format_id_ranges(&[7]), "7");
        assert_eq!(format_id_ranges(&[5, 3, 4, 3, 1, 9, 10]), "1, 3-5, 9-10");
    }

    #[test]
    fn lis_finds_longest_increasing_subsequence_in_order() {
        let seq = [3, 10, 2, 1, 20, 4, 5, 6];
        let indices = longest_increasing_subsequence_indices(&seq);
        let values: Vec<usize> = indices.iter().map(|&i| seq[i]).collect();
        assert_eq!(values.len(), 4);
        assert!(values.windows(2).all(|w| w[0] < w[1]));

        // Already sorted preserves all elements.
        let sorted: Vec<usize> = (0..500).collect();
        assert_eq!(longest_increasing_subsequence_indices(&sorted), sorted);

        // Strictly decreasing picks length 1.
        let rev: Vec<usize> = (0..50).rev().collect();
        assert_eq!(longest_increasing_subsequence_indices(&rev).len(), 1);
    }

    #[test]
    fn diff_trees_preserves_lis_order_and_emits_updates_inserts_and_removes() {
        let prev = vec![
            line(1, 0, "- [1] AXWindow \"App\""),
            line(2, 1, "- [2] AXButton \"Back\""),
            line(3, 1, "- [3] AXButton \"Reload\""),
            line(16, 1, "- [16] AXStaticText = \"Row 1\""),
            line(17, 1, "- [17] AXStaticText = \"Row 2\""),
            line(18, 1, "- [18] AXStaticText = \"Row 3\""),
        ];
        let next = vec![
            line(1, 0, "- [1] AXWindow \"App\""),
            line(2, 1, "- [2] AXButton \"Back (2)\""),
            line(3, 1, "- [3] AXButton \"Reload\""),
            line(99, 1, "- [99] AXButton \"New Tab\""),
        ];

        let diff = diff_trees(&prev, &next, 16).expect("within budget");
        assert_eq!(diff.preserved_count, 2); // ids 1 and 3 unchanged
        assert_eq!(diff.removed_ids, vec![16, 17, 18]);

        let compact = diff.format_compact();
        assert!(compact.contains("~   - [2] AXButton \"Back (2)\""));
        assert!(compact.contains("+   - [99] AXButton \"New Tab\""));
        assert!(compact.contains("- removed: 16-18"));
    }

    #[test]
    fn diff_trees_returns_none_when_change_cost_exceeds_budget() {
        let prev = vec![
            line(1, 0, "A"),
            line(2, 0, "B"),
            line(3, 0, "C"),
            line(4, 0, "D"),
        ];
        let next = vec![line(10, 0, "X"), line(11, 0, "Y")];
        assert_eq!(diff_trees(&prev, &next, 3), None);
        assert!(diff_trees(&prev, &next, 6).is_some());
    }

    #[test]
    fn diff_trees_handles_reordered_siblings_using_lis() {
        let prev = vec![
            line(1, 1, "A"),
            line(2, 1, "B"),
            line(3, 1, "C"),
            line(4, 1, "D"),
        ];
        // Move D before A; LIS is [A, B, C] (length 3), only D is re-inserted.
        let next = vec![
            line(4, 1, "D"),
            line(1, 1, "A"),
            line(2, 1, "B"),
            line(3, 1, "C"),
        ];
        let diff = diff_trees(&prev, &next, 8).expect("within budget");
        assert_eq!(diff.preserved_count, 3);
        assert_eq!(diff.removed_ids, vec![4]);
        assert!(diff.changes.iter().any(|c| matches!(
            c,
            DiffChange::Insert { at: 0, lines } if lines.len() == 1 && lines[0].id == 4
        )));
    }

    #[test]
    fn diff_lines_from_nodes_separates_unindexed_containers_from_element_indices() {
        use crate::ax::vocabulary::CanonicalEvidence;

        let make = |role: &str, title: &str, depth: usize, element_index: Option<usize>| AXNode {
            owned_row_label: None,
            canonical: CanonicalEvidence::default(),
            element_index,
            role: role.to_owned(),
            title: Some(title.to_owned()),
            value: None,
            description: None,
            placeholder: None,
            subrole: None,
            identifier: None,
            help: None,
            actions: Vec::new(),
            custom_actions: Vec::new(),
            element_ptr: 0,
            depth,
            parent_element_index: None,
            frame: None,
            value_state: None,
            value_description: None,
            min_value: None,
            max_value: None,
            enabled: None,
            selected: None,
            url: None,
            in_web_content: false,
        };

        let prev_nodes = vec![
            make("AXWindow", "App", 0, None),
            make("AXGroup", "Toolbar", 1, None),
            make("AXButton", "Save", 2, Some(0)),
            make("AXButton", "Cancel", 2, Some(1)),
        ];
        let prev_rendered = vec![
            "- AXWindow \"App\"".into(),
            "- AXGroup \"Toolbar\"".into(),
            "- [0] AXButton \"Save\"".into(),
            "- [1] AXButton \"Cancel\"".into(),
        ];
        let next_nodes = vec![
            make("AXWindow", "App", 0, None),
            make("AXButton", "Save", 1, Some(0)),
            make("AXButton", "Close", 1, Some(1)),
        ];
        let next_rendered = vec![
            "- AXWindow \"App\"".into(),
            "- [0] AXButton \"Save\"".into(),
            "- [1] AXButton \"Close\"".into(),
        ];

        let prev_lines = diff_lines_from_nodes(&prev_nodes, &prev_rendered);
        let next_lines = diff_lines_from_nodes(&next_nodes, &next_rendered);
        assert_ne!(
            prev_lines[0].id, prev_lines[2].id,
            "unindexed idx 0 must never collide with element_index 0"
        );
        assert_eq!(prev_lines[2].id, 0);
        assert_eq!(prev_lines[3].id, 1);

        let diff = diff_trees(&prev_lines, &next_lines, 16).expect("within budget");
        assert!(
            diff.removed_ids.is_empty(),
            "live indexed elements [0] and [1] must not be reported as removed: {:?}",
            diff.removed_ids
        );
    }
}
