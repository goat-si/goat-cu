// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Entry {
    pub hwnd: u64,
    pub pid: u32,
    pub thread_id: u32,
    pub process_start: u64,
    pub state: State,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Pending,
    Applied,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Journal {
    pub owner_pid: u32,
    pub owner_start: u64,
    pub entries: Vec<Entry>,
}

/// Unknown owners and unconfirmed restorations remain available for retry.
pub(crate) fn sweep_entries(
    journal: &mut Journal,
    owner_dead: impl FnOnce(&Journal) -> bool,
    mut restore: impl FnMut(&Entry) -> bool,
) {
    if owner_dead(journal) {
        journal.entries.retain(|entry| !restore(entry));
    }
}

pub(crate) fn matches_identity(
    entry: &Entry,
    pid: u32,
    thread_id: u32,
    start: Option<u64>,
) -> bool {
    pid == entry.pid && thread_id == entry.thread_id && start == Some(entry.process_start)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn journal(state: State) -> Journal {
        Journal {
            owner_pid: 5,
            owner_start: 10,
            entries: vec![Entry {
                hwnd: 42,
                pid: 7,
                thread_id: 8,
                process_start: 9,
                state,
            }],
        }
    }

    #[test]
    fn dead_owner_pending_and_applied_are_restored() {
        for state in [State::Pending, State::Applied] {
            let mut j = journal(state);
            let mut restored = Vec::new();
            sweep_entries(
                &mut j,
                |_| true,
                |entry| {
                    restored.push(entry.hwnd);
                    true
                },
            );
            assert_eq!(restored, [42]);
            assert!(j.entries.is_empty());
        }
    }

    #[test]
    fn live_owner_and_failed_or_mismatched_restore_remain() {
        let mut live = journal(State::Applied);
        sweep_entries(
            &mut live,
            |_| false,
            |_| panic!("live owner's window was touched"),
        );
        assert_eq!(live.entries.len(), 1);
        let mut mismatched = journal(State::Pending);
        sweep_entries(
            &mut mismatched,
            |_| true,
            |entry| matches_identity(entry, 99, 8, Some(9)),
        );
        assert_eq!(mismatched.entries.len(), 1);
        let entry = &mismatched.entries[0];
        assert!(!matches_identity(entry, 7, 9, Some(9)));
        assert!(!matches_identity(entry, 7, 8, Some(10)));
        assert!(!matches_identity(entry, 7, 8, None));
        assert!(matches_identity(entry, 7, 8, Some(9)));
        let mut failed = journal(State::Applied);
        sweep_entries(&mut failed, |_| true, |_| false);
        assert_eq!(failed.entries.len(), 1);
    }
}
