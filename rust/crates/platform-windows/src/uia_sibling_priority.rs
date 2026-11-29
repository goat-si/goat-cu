// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Sibling visit priority for the budgeted UIA walk.
//!
//! The cached walk visits children in document order and stops when its node
//! or time budget runs out. A text input at the bottom of a window (a message
//! composer below a long history list, a search box below a results table) is
//! the control an agent most often needs, yet it is the last sibling visited.
//! Dense collections already defer their rows, but that deferral is off in web
//! content and does not cover row items or collections nested under ordinary
//! containers, so the budget can still run out before the input is reached.
//!
//! Children therefore fall into three buckets: text entry (`Edit`,
//! `Document`), ordinary controls, and dense collections or their rows. When a
//! text-entry child follows a dense sibling, the walk visits it first and
//! splices its output back at its document-order position, so the rendered
//! tree keeps its order while the input claims budget before the rows do.
//! Pure, so it is tested on every host.

use cua_driver_core::snapshot_compaction::{is_uia_dense_collection, is_uia_row_control};

/// Visit priority of one child; lower buckets are visited first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum SiblingBucket {
    /// Editable text surfaces an agent types into.
    TextEntry = 0,
    /// Every control that is neither text entry nor a dense collection.
    Ordinary = 1,
    /// Dense collections and their row items, which can be arbitrarily large.
    DenseCollection = 2,
}

/// Bucket a UIA control type name as the walk projects it (for example
/// `"Edit"` or `"ListItem"`).
pub(crate) fn child_walk_priority(control_type: &str) -> SiblingBucket {
    let normalized = control_type.trim();
    if normalized.eq_ignore_ascii_case("edit") || normalized.eq_ignore_ascii_case("document") {
        SiblingBucket::TextEntry
    } else if is_uia_dense_collection(normalized) || is_uia_row_control(normalized) {
        SiblingBucket::DenseCollection
    } else {
        SiblingBucket::Ordinary
    }
}

/// Indices of kept text-entry children that come after the first kept dense
/// sibling, in document order. Document-order traversal would reach those only
/// after a dense sibling had consumed budget; text entries before every dense
/// sibling are already reached first.
pub(crate) fn text_entry_prewalk_indices(
    buckets: &[SiblingBucket],
    keep: impl Fn(usize) -> bool,
) -> Vec<usize> {
    let Some(first_dense) = buckets
        .iter()
        .enumerate()
        .position(|(index, bucket)| *bucket == SiblingBucket::DenseCollection && keep(index))
    else {
        return Vec::new();
    };
    buckets
        .iter()
        .enumerate()
        .skip(first_dense + 1)
        .filter(|(index, bucket)| **bucket == SiblingBucket::TextEntry && keep(*index))
        .map(|(index, _)| index)
        .collect()
}

/// Rebase a deferred-row anchor recorded in a pre-walked child's own buffer
/// onto the parent buffer the child's output is appended to.
pub(crate) fn rebase_prewalked_anchor(
    child_anchor: usize,
    parent_len_before_append: usize,
) -> usize {
    parent_len_before_append + child_anchor
}

/// Whether the indexed nodes carry strictly increasing element indices in
/// buffer order. A pre-walk assigns a later sibling's indices first, which
/// this detects so the walk can renumber; an unreordered walk never needs it.
pub(crate) fn element_indices_in_document_order(
    indices: impl IntoIterator<Item = Option<usize>>,
) -> bool {
    let mut previous: Option<usize> = None;
    for index in indices.into_iter().flatten() {
        if previous.is_some_and(|previous| index <= previous) {
            return false;
        }
        previous = Some(index);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::SiblingBucket::{DenseCollection, Ordinary, TextEntry};
    use super::*;

    #[test]
    fn control_types_fall_into_three_buckets() {
        for text_entry in ["Edit", "edit", " Document ", "DOCUMENT"] {
            assert_eq!(child_walk_priority(text_entry), TextEntry, "{text_entry:?}");
        }
        for dense in [
            "List", "DataGrid", "Table", "Tree", "ListItem", "DataItem", "TreeItem", " list ",
        ] {
            assert_eq!(child_walk_priority(dense), DenseCollection, "{dense:?}");
        }
        for ordinary in ["Button", "Pane", "Group", "Text", "ComboBox", "", "Editor"] {
            assert_eq!(child_walk_priority(ordinary), Ordinary, "{ordinary:?}");
        }
        assert!(TextEntry < Ordinary && Ordinary < DenseCollection);
    }

    #[test]
    fn text_entry_below_a_dense_sibling_is_prewalked() {
        // Toolbar, history list, composer: the composer must not wait for the list.
        let buckets = [Ordinary, DenseCollection, Ordinary, TextEntry];
        assert_eq!(text_entry_prewalk_indices(&buckets, |_| true), vec![3]);
    }

    #[test]
    fn text_entry_above_every_dense_sibling_keeps_document_order() {
        let buckets = [TextEntry, Ordinary, DenseCollection, Ordinary];
        assert!(text_entry_prewalk_indices(&buckets, |_| true).is_empty());
        let no_dense = [Ordinary, TextEntry, Ordinary, TextEntry];
        assert!(text_entry_prewalk_indices(&no_dense, |_| true).is_empty());
        assert!(text_entry_prewalk_indices(&[], |_| true).is_empty());
    }

    #[test]
    fn several_text_entries_are_prewalked_in_document_order() {
        let buckets = [
            TextEntry,
            DenseCollection,
            TextEntry,
            DenseCollection,
            TextEntry,
        ];
        assert_eq!(text_entry_prewalk_indices(&buckets, |_| true), vec![2, 4]);
    }

    #[test]
    fn children_dropped_by_compaction_are_ignored() {
        let buckets = [DenseCollection, TextEntry, DenseCollection, TextEntry];
        // The first dense sibling is compacted away; the next kept one opens the window.
        assert_eq!(
            text_entry_prewalk_indices(&buckets, |index| index != 0),
            vec![3]
        );
        // A compacted text entry is never walked, so it is never pre-walked.
        assert_eq!(
            text_entry_prewalk_indices(&buckets, |index| index != 1),
            vec![3]
        );
        assert!(text_entry_prewalk_indices(&buckets, |index| index % 2 == 1).is_empty());
    }

    #[test]
    fn prewalked_anchors_move_by_the_parent_prefix() {
        assert_eq!(rebase_prewalked_anchor(0, 7), 7);
        assert_eq!(rebase_prewalked_anchor(3, 7), 10);
        assert_eq!(rebase_prewalked_anchor(2, 0), 2);
    }

    #[test]
    fn document_order_check_flags_only_reordered_indices() {
        assert!(element_indices_in_document_order([]));
        assert!(element_indices_in_document_order([
            Some(0),
            None,
            Some(1),
            Some(2)
        ]));
        // Indices offset by an earlier walk into a shared buffer stay in order.
        assert!(element_indices_in_document_order([
            Some(5),
            Some(6),
            None,
            Some(9)
        ]));
        // Toolbar 0, list 1, then a composer walked first took index 0 earlier.
        assert!(!element_indices_in_document_order([
            Some(1),
            Some(2),
            Some(0)
        ]));
        assert!(!element_indices_in_document_order([Some(3), Some(3)]));
    }
}
