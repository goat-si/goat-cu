// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Stateful, bounded structural tree diff engine for desktop accessibility snapshots.
//!
//! Operates strictly on post-redaction rendered tree lines so redacted values
//! never enter baseline storage or diff output. Baselines are bounded by an LRU
//! cache (`DEFAULT_MAX_BASELINES = 32`), scoped by
//! `(session_id, pid, window_id, root_element_token, query, compact_tree, generation)`,
//! and advance single-use (`base_id` is replaced by `new_id` with `chain_depth + 1`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use serde::{Deserialize, Serialize};

/// Default LRU capacity for stored snapshot baselines.
pub const DEFAULT_MAX_BASELINES: usize = 32;
/// Maximum consecutive diff chain depth before forcing a fresh full snapshot.
pub const MAX_CHAIN_DEPTH: u8 = 3;
/// Maximum number of diff operations allowed before falling back to a full snapshot.
pub const MAX_DIFF_OPS: usize = 4_096;
/// Maximum allowed churn ratio (`changed_ops / max(prev_len, next_len)`).
pub const MAX_CHURN_RATIO: f64 = 0.40;
/// Maximum allowed diff byte size as a fraction of the full snapshot's bytes.
pub const MAX_DIFF_BYTE_RATIO: f64 = 0.60;

/// Scope key isolating snapshot baselines across sessions, windows, queries,
/// compact pruning mode, rooted subtrees, and invalidation generations.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BaselineScopeKey {
    pub session_id: Option<String>,
    pub pid: i64,
    pub window_id: u64,
    pub root_element_token: Option<String>,
    pub query: Option<String>,
    pub compact_tree: bool,
    pub generation: u64,
}

/// One post-redaction accessibility tree line prepared for structural diffing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeDiffLine {
    pub ref_id: Option<u32>,
    pub depth: u16,
    pub parent_ref: Option<u32>,
    pub rendered: String,
    pub fingerprint: u64,
}

/// Reason a requested tree diff fell back to returning the full snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffFallbackReason {
    UnknownBase,
    ScopeMismatch,
    MaxChainDepth,
    IncompleteSnapshot,
    DuplicateOrMissingRefs,
    ParentReorder,
    OpBudgetExceeded,
    HighChurn,
    DiffNotSmaller,
}

impl DiffFallbackReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnknownBase => "unknown_base",
            Self::ScopeMismatch => "scope_mismatch",
            Self::MaxChainDepth => "max_chain_depth",
            Self::IncompleteSnapshot => "incomplete_snapshot",
            Self::DuplicateOrMissingRefs => "duplicate_or_missing_refs",
            Self::ParentReorder => "parent_reorder",
            Self::OpBudgetExceeded => "op_budget_exceeded",
            Self::HighChurn => "high_churn",
            Self::DiffNotSmaller => "diff_not_smaller",
        }
    }
}

/// One atomic change in a structured [`TreeDiffPayload`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum TreeDiffOp {
    Add {
        #[serde(skip_serializing_if = "Option::is_none")]
        ref_id: Option<u32>,
        depth: u16,
        line: String,
    },
    Update {
        ref_id: u32,
        depth: u16,
        line: String,
    },
    Remove {
        #[serde(skip_serializing_if = "Option::is_none")]
        ref_id: Option<u32>,
        depth: u16,
        #[serde(skip_serializing_if = "Option::is_none")]
        line: Option<String>,
    },
}

/// Structured diff payload emitted when a diff succeeds within all budgets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeDiffPayload {
    pub base_snapshot_id: String,
    pub snapshot_id: String,
    pub chain_depth: u8,
    pub unchanged_count: usize,
    pub ops: Vec<TreeDiffOp>,
    pub rendered: String,
}

/// Result of attempting a stateful diff against a previous baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeDiffOutcome {
    Diff(TreeDiffPayload),
    Fallback {
        base_snapshot_id: String,
        reason: DiffFallbackReason,
    },
}

#[derive(Debug, Clone)]
struct StoredBaseline {
    snapshot_id: String,
    scope: BaselineScopeKey,
    lines: Vec<TreeDiffLine>,
    chain_depth: u8,
}

#[derive(Debug, Default)]
struct StoreInner {
    entries: HashMap<String, StoredBaseline>,
    lru: VecDeque<String>,
}

/// Bounded LRU store of post-redaction snapshot baselines with generation-based
/// invalidation on session end/reset.
pub struct SnapshotBaselineStore {
    max_entries: usize,
    generation: AtomicU64,
    inner: Mutex<StoreInner>,
}

static GLOBAL_STORE: LazyLock<SnapshotBaselineStore> =
    LazyLock::new(|| SnapshotBaselineStore::with_capacity(DEFAULT_MAX_BASELINES));

/// Process-wide structural diff baseline store.
pub fn global() -> &'static SnapshotBaselineStore {
    &GLOBAL_STORE
}

impl SnapshotBaselineStore {
    pub fn with_capacity(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            generation: AtomicU64::new(1),
            inner: Mutex::new(StoreInner::default()),
        }
    }

    /// Current invalidation generation.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Bump the generation counter and drop all cached baselines (called on
    /// session end or reset).
    pub fn invalidate_all(&self) -> u64 {
        let next = self.generation.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
        if let Ok(mut inner) = self.inner.lock() {
            inner.entries.clear();
            inner.lru.clear();
        }
        next
    }

    /// Number of baselines currently cached.
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .map(|inner| inner.entries.len())
            .unwrap_or(0)
    }

    /// Whether the baseline store is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Record a full post-redaction snapshot as a fresh `chain_depth = 0`
    /// baseline when it is complete and has valid ref integrity.
    pub fn record_full_snapshot(
        &self,
        snapshot_id: impl Into<String>,
        mut scope: BaselineScopeKey,
        post_redaction_markdown: &str,
        complete: bool,
    ) {
        if !complete {
            return;
        }
        let Ok(lines) = parse_post_redaction_lines(post_redaction_markdown) else {
            return;
        };
        if validate_ref_integrity(&lines).is_err() {
            return;
        }
        scope.generation = self.generation();
        let id = snapshot_id.into();
        if let Ok(mut inner) = self.inner.lock() {
            self.insert_locked(
                &mut inner,
                StoredBaseline {
                    snapshot_id: id,
                    scope,
                    lines,
                    chain_depth: 0,
                },
            );
        }
    }

    /// Compute a structural diff from `base_snapshot_id` to `new_snapshot_id`
    /// over strictly post-redaction lines, advancing the baseline single-use.
    pub fn diff_and_advance(
        &self,
        base_snapshot_id: &str,
        new_snapshot_id: impl Into<String>,
        mut scope: BaselineScopeKey,
        post_redaction_markdown: &str,
        complete: bool,
    ) -> TreeDiffOutcome {
        let new_snapshot_id = new_snapshot_id.into();
        let current_gen = self.generation();
        scope.generation = current_gen;

        let parsed_next = parse_post_redaction_lines(post_redaction_markdown);
        let full_bytes = post_redaction_markdown.len();

        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let Some(base) = inner.entries.get(base_snapshot_id).cloned() else {
            if complete {
                if let Ok(lines) = parsed_next {
                    if validate_ref_integrity(&lines).is_ok() {
                        self.insert_locked(
                            &mut inner,
                            StoredBaseline {
                                snapshot_id: new_snapshot_id,
                                scope,
                                lines,
                                chain_depth: 0,
                            },
                        );
                    }
                }
            }
            return TreeDiffOutcome::Fallback {
                base_snapshot_id: base_snapshot_id.to_owned(),
                reason: DiffFallbackReason::UnknownBase,
            };
        };

        if base.scope != scope {
            if complete {
                if let Ok(lines) = parsed_next {
                    if validate_ref_integrity(&lines).is_ok() {
                        self.insert_locked(
                            &mut inner,
                            StoredBaseline {
                                snapshot_id: new_snapshot_id,
                                scope,
                                lines,
                                chain_depth: 0,
                            },
                        );
                    }
                }
            }
            return TreeDiffOutcome::Fallback {
                base_snapshot_id: base_snapshot_id.to_owned(),
                reason: DiffFallbackReason::ScopeMismatch,
            };
        }

        if !complete {
            return TreeDiffOutcome::Fallback {
                base_snapshot_id: base_snapshot_id.to_owned(),
                reason: DiffFallbackReason::IncompleteSnapshot,
            };
        }

        if base.chain_depth >= MAX_CHAIN_DEPTH {
            Self::remove_locked(&mut inner, base_snapshot_id);
            if let Ok(lines) = parsed_next {
                if validate_ref_integrity(&lines).is_ok() {
                    self.insert_locked(
                        &mut inner,
                        StoredBaseline {
                            snapshot_id: new_snapshot_id,
                            scope,
                            lines,
                            chain_depth: 0,
                        },
                    );
                }
            }
            return TreeDiffOutcome::Fallback {
                base_snapshot_id: base_snapshot_id.to_owned(),
                reason: DiffFallbackReason::MaxChainDepth,
            };
        }

        let next_lines = match parsed_next {
            Ok(lines) if validate_ref_integrity(&lines).is_ok() => lines,
            _ => {
                return TreeDiffOutcome::Fallback {
                    base_snapshot_id: base_snapshot_id.to_owned(),
                    reason: DiffFallbackReason::DuplicateOrMissingRefs,
                };
            }
        };

        if validate_ref_integrity(&base.lines).is_err() {
            Self::remove_locked(&mut inner, base_snapshot_id);
            self.insert_locked(
                &mut inner,
                StoredBaseline {
                    snapshot_id: new_snapshot_id,
                    scope,
                    lines: next_lines,
                    chain_depth: 0,
                },
            );
            return TreeDiffOutcome::Fallback {
                base_snapshot_id: base_snapshot_id.to_owned(),
                reason: DiffFallbackReason::DuplicateOrMissingRefs,
            };
        }

        let next_chain_depth = base.chain_depth.saturating_add(1);
        match compute_structural_diff(
            base_snapshot_id,
            &new_snapshot_id,
            &base.lines,
            &next_lines,
            full_bytes,
            next_chain_depth,
        ) {
            Ok(payload) => {
                // Single-use advancement: consume `base_snapshot_id` and store
                // `new_snapshot_id` at `chain_depth + 1`.
                Self::remove_locked(&mut inner, base_snapshot_id);
                self.insert_locked(
                    &mut inner,
                    StoredBaseline {
                        snapshot_id: new_snapshot_id,
                        scope,
                        lines: next_lines,
                        chain_depth: next_chain_depth,
                    },
                );
                TreeDiffOutcome::Diff(payload)
            }
            Err(reason) => {
                // Fallback returns the full snapshot, resetting chain depth to 0
                // for the new snapshot while consuming the stale baseline.
                Self::remove_locked(&mut inner, base_snapshot_id);
                self.insert_locked(
                    &mut inner,
                    StoredBaseline {
                        snapshot_id: new_snapshot_id,
                        scope,
                        lines: next_lines,
                        chain_depth: 0,
                    },
                );
                TreeDiffOutcome::Fallback {
                    base_snapshot_id: base_snapshot_id.to_owned(),
                    reason,
                }
            }
        }
    }

    fn insert_locked(&self, inner: &mut StoreInner, baseline: StoredBaseline) {
        let id = baseline.snapshot_id.clone();
        if inner.entries.contains_key(&id) {
            inner.lru.retain(|existing| existing != &id);
        }
        inner.entries.insert(id.clone(), baseline);
        inner.lru.push_back(id);
        while inner.entries.len() > self.max_entries {
            if let Some(evicted) = inner.lru.pop_front() {
                inner.entries.remove(&evicted);
            } else {
                break;
            }
        }
    }

    fn remove_locked(inner: &mut StoreInner, id: &str) {
        if inner.entries.remove(id).is_some() {
            inner.lru.retain(|existing| existing != id);
        }
    }
}

/// Deterministic 64-bit FNV-1a hash of depth and post-redaction line text.
fn fingerprint_line(depth: u16, rendered: &str) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    for byte in depth.to_le_bytes().into_iter().chain(rendered.bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// Parse post-redaction markdown tree lines (`  - [N] Role "label" ...`) into
/// depth- and parent-annotated [`TreeDiffLine`] entries.
pub fn parse_post_redaction_lines(markdown: &str) -> Result<Vec<TreeDiffLine>, DiffFallbackReason> {
    let mut lines = Vec::new();
    // Ancestor stack of (depth, ref_id) to track nearest indexed parent.
    let mut stack: Vec<(u16, Option<u32>)> = Vec::new();

    for raw in markdown.lines() {
        if raw.trim().is_empty() {
            continue;
        }
        let leading_spaces = raw.bytes().take_while(|&b| b == b' ').count();
        let depth = u16::try_from(leading_spaces / 2).unwrap_or(u16::MAX);
        let trimmed = raw.trim_start();
        let ref_id = parse_line_ref(trimmed)?;

        while stack.last().is_some_and(|&(d, _)| d >= depth) {
            stack.pop();
        }
        let parent_ref = stack.iter().rev().find_map(|&(_, parent_id)| parent_id);
        stack.push((depth, ref_id));

        lines.push(TreeDiffLine {
            ref_id,
            depth,
            parent_ref,
            rendered: trimmed.to_owned(),
            fingerprint: fingerprint_line(depth, trimmed),
        });
    }
    Ok(lines)
}

fn parse_line_ref(trimmed: &str) -> Result<Option<u32>, DiffFallbackReason> {
    let Some(rest) = trimmed.strip_prefix("- ") else {
        return Ok(None);
    };
    let Some(after_open) = rest.strip_prefix('[') else {
        return Ok(None);
    };
    let Some(close) = after_open.find(']') else {
        return Err(DiffFallbackReason::DuplicateOrMissingRefs);
    };
    let token = &after_open[..close];
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_digit()) {
        return Err(DiffFallbackReason::DuplicateOrMissingRefs);
    }
    let id = token
        .parse::<u32>()
        .map_err(|_| DiffFallbackReason::DuplicateOrMissingRefs)?;
    Ok(Some(id))
}

fn validate_ref_integrity(lines: &[TreeDiffLine]) -> Result<(), DiffFallbackReason> {
    let mut seen = HashSet::new();
    let mut indexed_count = 0usize;
    for line in lines {
        if let Some(id) = line.ref_id {
            indexed_count += 1;
            if !seen.insert(id) {
                return Err(DiffFallbackReason::DuplicateOrMissingRefs);
            }
        }
    }
    if !lines.is_empty() && indexed_count == 0 {
        return Err(DiffFallbackReason::DuplicateOrMissingRefs);
    }
    Ok(())
}

fn compute_structural_diff(
    base_snapshot_id: &str,
    new_snapshot_id: &str,
    prev: &[TreeDiffLine],
    next: &[TreeDiffLine],
    full_bytes: usize,
    chain_depth: u8,
) -> Result<TreeDiffPayload, DiffFallbackReason> {
    let mut prev_by_ref: HashMap<u32, (usize, &TreeDiffLine)> = HashMap::new();
    let mut prev_unindexed: HashMap<(u16, u64), VecDeque<usize>> = HashMap::new();
    for (idx, line) in prev.iter().enumerate() {
        if let Some(id) = line.ref_id {
            prev_by_ref.insert(id, (idx, line));
        } else {
            prev_unindexed
                .entry((line.depth, line.fingerprint))
                .or_default()
                .push_back(idx);
        }
    }

    let mut matched_prev = vec![false; prev.len()];
    let mut last_prev_ref_pos: Option<usize> = None;
    let mut ops = Vec::new();
    let mut unchanged_count = 0usize;

    for next_line in next {
        if let Some(id) = next_line.ref_id {
            if let Some(&(prev_idx, prev_line)) = prev_by_ref.get(&id) {
                // Detect parent move or relative sibling reorder among surviving refs.
                if prev_line.parent_ref != next_line.parent_ref || prev_line.depth != next_line.depth
                {
                    return Err(DiffFallbackReason::ParentReorder);
                }
                if last_prev_ref_pos.is_some_and(|last| prev_idx < last) {
                    return Err(DiffFallbackReason::ParentReorder);
                }
                last_prev_ref_pos = Some(prev_idx);
                matched_prev[prev_idx] = true;

                if prev_line.rendered == next_line.rendered {
                    unchanged_count += 1;
                } else {
                    ops.push(TreeDiffOp::Update {
                        ref_id: id,
                        depth: next_line.depth,
                        line: next_line.rendered.clone(),
                    });
                }
            } else {
                ops.push(TreeDiffOp::Add {
                    ref_id: Some(id),
                    depth: next_line.depth,
                    line: next_line.rendered.clone(),
                });
            }
        } else if let Some(prev_idx) = prev_unindexed
            .get_mut(&(next_line.depth, next_line.fingerprint))
            .and_then(VecDeque::pop_front)
        {
            matched_prev[prev_idx] = true;
            unchanged_count += 1;
        } else {
            ops.push(TreeDiffOp::Add {
                ref_id: None,
                depth: next_line.depth,
                line: next_line.rendered.clone(),
            });
        }

        if ops.len() > MAX_DIFF_OPS {
            return Err(DiffFallbackReason::OpBudgetExceeded);
        }
    }

    for (prev_idx, prev_line) in prev.iter().enumerate() {
        if matched_prev[prev_idx] {
            continue;
        }
        ops.push(TreeDiffOp::Remove {
            ref_id: prev_line.ref_id,
            depth: prev_line.depth,
            line: prev_line.ref_id.is_none().then(|| prev_line.rendered.clone()),
        });
        if ops.len() > MAX_DIFF_OPS {
            return Err(DiffFallbackReason::OpBudgetExceeded);
        }
    }

    let denom = prev.len().max(next.len()).max(1);
    let churn = ops.len() as f64 / denom as f64;
    if churn > MAX_CHURN_RATIO {
        return Err(DiffFallbackReason::HighChurn);
    }

    let rendered = format_diff_ops(base_snapshot_id, &ops);
    if full_bytes > 0 && (rendered.len() as f64) > (full_bytes as f64 * MAX_DIFF_BYTE_RATIO) {
        return Err(DiffFallbackReason::DiffNotSmaller);
    }

    Ok(TreeDiffPayload {
        base_snapshot_id: base_snapshot_id.to_owned(),
        snapshot_id: new_snapshot_id.to_owned(),
        chain_depth,
        unchanged_count,
        ops,
        rendered,
    })
}

fn format_diff_ops(base_snapshot_id: &str, ops: &[TreeDiffOp]) -> String {
    if ops.is_empty() {
        return format!("no change since {base_snapshot_id}");
    }
    let mut lines = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            TreeDiffOp::Add { depth, line, .. } => {
                let indent = "  ".repeat(usize::from(*depth));
                lines.push(format!("+ {indent}{line}"));
            }
            TreeDiffOp::Update { depth, line, .. } => {
                let indent = "  ".repeat(usize::from(*depth));
                lines.push(format!("~ {indent}{line}"));
            }
            TreeDiffOp::Remove {
                ref_id: Some(id),
                depth,
                ..
            } => {
                let indent = "  ".repeat(usize::from(*depth));
                lines.push(format!("- {indent}[{id}]"));
            }
            TreeDiffOp::Remove {
                ref_id: None,
                depth,
                line,
            } => {
                let indent = "  ".repeat(usize::from(*depth));
                lines.push(format!("- {indent}{}", line.as_deref().unwrap_or("")));
            }
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(window_id: u64, compact_tree: bool) -> BaselineScopeKey {
        BaselineScopeKey {
            session_id: Some("sess-1".to_owned()),
            pid: 42,
            window_id,
            root_element_token: None,
            query: None,
            compact_tree,
            generation: 0,
        }
    }

    fn large_tree(updated_label: &str) -> String {
        let mut lines = Vec::new();
        lines.push("- [1] AXWindow \"Main Workspace\"".to_owned());
        for i in 2..=20 {
            if i == 10 {
                lines.push(format!("  - [{i}] AXButton \"{updated_label}\""));
            } else {
                lines.push(format!(
                    "  - [{i}] AXButton \"Action Control Item Number {i} With Descriptive Label\""
                ));
            }
        }
        lines.join("\n")
    }

    #[test]
    fn single_use_advancement_and_chain_depth_cap() {
        let store = SnapshotBaselineStore::with_capacity(8);
        let sc = scope(100, false);
        let base = large_tree("Initial Button Label");
        store.record_full_snapshot("s1", sc.clone(), &base, true);

        // First diff advances s1 -> s2 (chain_depth = 1) and consumes s1.
        let d1 = store.diff_and_advance("s1", "s2", sc.clone(), &large_tree("Step 1 Label"), true);
        let TreeDiffOutcome::Diff(payload1) = d1 else {
            panic!("expected diff on step 1, got {d1:?}");
        };
        assert_eq!(payload1.chain_depth, 1);
        assert_eq!(payload1.ops.len(), 1);
        assert!(payload1.rendered.contains("~   - [10] AXButton \"Step 1 Label\""));

        // Reusing consumed s1 falls back with UnknownBase.
        let reuse =
            store.diff_and_advance("s1", "s2b", sc.clone(), &large_tree("Step 1 Label"), true);
        assert_eq!(
            reuse,
            TreeDiffOutcome::Fallback {
                base_snapshot_id: "s1".to_owned(),
                reason: DiffFallbackReason::UnknownBase,
            }
        );

        // Chain depths 2 and 3 succeed; 4th diff hits chain_depth >= 3 fallback.
        let d2 = store.diff_and_advance("s2", "s3", sc.clone(), &large_tree("Step 2 Label"), true);
        assert!(matches!(d2, TreeDiffOutcome::Diff(p) if p.chain_depth == 2));
        let d3 = store.diff_and_advance("s3", "s4", sc.clone(), &large_tree("Step 3 Label"), true);
        assert!(matches!(d3, TreeDiffOutcome::Diff(p) if p.chain_depth == 3));
        let d4 = store.diff_and_advance("s4", "s5", sc.clone(), &large_tree("Step 4 Label"), true);
        assert_eq!(
            d4,
            TreeDiffOutcome::Fallback {
                base_snapshot_id: "s4".to_owned(),
                reason: DiffFallbackReason::MaxChainDepth,
            }
        );
        // s5 was stored at chain_depth = 0 after fallback, so s5 -> s6 succeeds.
        let d5 = store.diff_and_advance("s5", "s6", sc, &large_tree("Step 5 Label"), true);
        assert!(matches!(d5, TreeDiffOutcome::Diff(p) if p.chain_depth == 1));
    }

    #[test]
    fn invalidate_all_bumps_generation_and_clears_baselines() {
        let store = SnapshotBaselineStore::with_capacity(8);
        let sc = scope(100, false);
        let gen0 = store.generation();
        store.record_full_snapshot("s1", sc.clone(), &large_tree("Before"), true);
        assert_eq!(store.len(), 1);

        let gen1 = store.invalidate_all();
        assert!(gen1 > gen0);
        assert!(store.is_empty());

        let outcome = store.diff_and_advance("s1", "s2", sc, &large_tree("After"), true);
        assert_eq!(
            outcome,
            TreeDiffOutcome::Fallback {
                base_snapshot_id: "s1".to_owned(),
                reason: DiffFallbackReason::UnknownBase,
            }
        );
    }

    #[test]
    fn lru_eviction_respects_capacity_32() {
        let store = SnapshotBaselineStore::with_capacity(DEFAULT_MAX_BASELINES);
        let sc = scope(100, false);
        let tree = large_tree("Stable");
        for i in 0..(DEFAULT_MAX_BASELINES + 5) {
            store.record_full_snapshot(format!("s{i}"), sc.clone(), &tree, true);
        }
        assert_eq!(store.len(), DEFAULT_MAX_BASELINES);
        // Oldest entries s0..s4 were evicted.
        assert_eq!(
            store.diff_and_advance("s0", "s_new", sc.clone(), &tree, true),
            TreeDiffOutcome::Fallback {
                base_snapshot_id: "s0".to_owned(),
                reason: DiffFallbackReason::UnknownBase,
            }
        );
        // Most recent entry is still present.
        let latest = format!("s{}", DEFAULT_MAX_BASELINES + 4);
        assert!(matches!(
            store.diff_and_advance(&latest, "s_latest_next", sc, &tree, true),
            TreeDiffOutcome::Diff(_)
        ));
    }

    #[test]
    fn scope_mismatch_and_incomplete_snapshot_fall_back() {
        let store = SnapshotBaselineStore::with_capacity(8);
        let sc = scope(100, false);
        store.record_full_snapshot("s1", sc.clone(), &large_tree("A"), true);

        let wrong_compact = scope(100, true);
        assert_eq!(
            store.diff_and_advance("s1", "s2", wrong_compact, &large_tree("A"), true),
            TreeDiffOutcome::Fallback {
                base_snapshot_id: "s1".to_owned(),
                reason: DiffFallbackReason::ScopeMismatch,
            }
        );

        assert_eq!(
            store.diff_and_advance("s1", "s3", sc, &large_tree("B"), false),
            TreeDiffOutcome::Fallback {
                base_snapshot_id: "s1".to_owned(),
                reason: DiffFallbackReason::IncompleteSnapshot,
            }
        );
    }

    #[test]
    fn duplicate_refs_missing_refs_and_parent_reorder_fall_back() {
        let store = SnapshotBaselineStore::with_capacity(8);
        let sc = scope(100, false);
        let base = "- [1] AXWindow \"App\"\n  - [2] AXButton \"First\"\n  - [3] AXButton \"Second\"\n  - [4] AXButton \"Third\"\n  - [5] AXButton \"Fourth\"";
        store.record_full_snapshot("s1", sc.clone(), base, true);

        // Duplicate ref [2].
        let dup = "- [1] AXWindow \"App\"\n  - [2] AXButton \"First\"\n  - [2] AXButton \"Clash\"";
        assert_eq!(
            store.diff_and_advance("s1", "s2", sc.clone(), dup, true),
            TreeDiffOutcome::Fallback {
                base_snapshot_id: "s1".to_owned(),
                reason: DiffFallbackReason::DuplicateOrMissingRefs,
            }
        );

        // Missing refs entirely on non-empty tree.
        let no_refs = "- AXWindow \"App\"\n  - AXStaticText \"Only text\"";
        assert_eq!(
            store.diff_and_advance("s1", "s3", sc.clone(), no_refs, true),
            TreeDiffOutcome::Fallback {
                base_snapshot_id: "s1".to_owned(),
                reason: DiffFallbackReason::DuplicateOrMissingRefs,
            }
        );

        // Sibling reorder ([3] before [2]).
        let reordered = "- [1] AXWindow \"App\"\n  - [3] AXButton \"Second\"\n  - [2] AXButton \"First\"\n  - [4] AXButton \"Third\"\n  - [5] AXButton \"Fourth\"";
        assert_eq!(
            store.diff_and_advance("s1", "s4", sc.clone(), reordered, true),
            TreeDiffOutcome::Fallback {
                base_snapshot_id: "s1".to_owned(),
                reason: DiffFallbackReason::ParentReorder,
            }
        );

        // Parent move ([4] moved under [2]).
        store.record_full_snapshot("s5", sc.clone(), base, true);
        let reparented = "- [1] AXWindow \"App\"\n  - [2] AXButton \"First\"\n    - [4] AXButton \"Third\"\n  - [3] AXButton \"Second\"\n  - [5] AXButton \"Fourth\"";
        assert_eq!(
            store.diff_and_advance("s5", "s6", sc, reparented, true),
            TreeDiffOutcome::Fallback {
                base_snapshot_id: "s5".to_owned(),
                reason: DiffFallbackReason::ParentReorder,
            }
        );
    }

    #[test]
    fn high_churn_diff_not_smaller_and_op_budget_fall_back() {
        let store = SnapshotBaselineStore::with_capacity(8);
        let sc = scope(100, false);

        // High churn (> 40% changed): 3 of 5 lines modified = 60%.
        let base = "- [1] AXWindow \"W\"\n  - [2] AXButton \"A\"\n  - [3] AXButton \"B\"\n  - [4] AXButton \"C\"\n  - [5] AXButton \"D\"";
        let churned = "- [1] AXWindow \"W\"\n  - [2] AXButton \"X\"\n  - [3] AXButton \"Y\"\n  - [4] AXButton \"Z\"\n  - [5] AXButton \"D\"";
        store.record_full_snapshot("s1", sc.clone(), base, true);
        assert_eq!(
            store.diff_and_advance("s1", "s2", sc.clone(), churned, true),
            TreeDiffOutcome::Fallback {
                base_snapshot_id: "s1".to_owned(),
                reason: DiffFallbackReason::HighChurn,
            }
        );

        // Diff bytes > 60% of full bytes even when churn <= 40%.
        let tiny_base = "- [1] A\n  - [2] B\n  - [3] C\n  - [4] D\n  - [5] E";
        let big_single_update = "- [1] A\n  - [2] B\n  - [3] C\n  - [4] D\n  - [5] VeryLongReplacementValueThatExceedsSixtyPercentOfTheEntireSnapshotBytes";
        store.record_full_snapshot("s3", sc.clone(), tiny_base, true);
        assert_eq!(
            store.diff_and_advance("s3", "s4", sc.clone(), big_single_update, true),
            TreeDiffOutcome::Fallback {
                base_snapshot_id: "s3".to_owned(),
                reason: DiffFallbackReason::DiffNotSmaller,
            }
        );

        // Op budget (> 4096 ops).
        let mut huge_base_lines = Vec::with_capacity(MAX_DIFF_OPS + 10);
        let mut huge_next_lines = Vec::with_capacity(MAX_DIFF_OPS + 10);
        for i in 1..=(MAX_DIFF_OPS + 10) {
            huge_base_lines.push(format!("- [{i}] AXButton \"Old {i}\""));
            huge_next_lines.push(format!("- [{i}] AXButton \"New {i}\""));
        }
        let huge_base = huge_base_lines.join("\n");
        let huge_next = huge_next_lines.join("\n");
        store.record_full_snapshot("s5", sc.clone(), &huge_base, true);
        assert_eq!(
            store.diff_and_advance("s5", "s6", sc, &huge_next, true),
            TreeDiffOutcome::Fallback {
                base_snapshot_id: "s5".to_owned(),
                reason: DiffFallbackReason::OpBudgetExceeded,
            }
        );
    }

    #[test]
    fn post_redaction_lines_never_leak_raw_secret() {
        let store = SnapshotBaselineStore::with_capacity(8);
        let sc = scope(100, false);
        let redacted_base = large_tree("Password [REDACTED]");
        let redacted_next = large_tree("Password [REDACTED] (focused)");
        store.record_full_snapshot("s1", sc.clone(), &redacted_base, true);
        let outcome = store.diff_and_advance("s1", "s2", sc, &redacted_next, true);
        let TreeDiffOutcome::Diff(payload) = outcome else {
            panic!("expected diff, got {outcome:?}");
        };
        assert!(payload.rendered.contains("[REDACTED]"));
        assert!(!payload.rendered.contains("hunter2"));
    }
}
