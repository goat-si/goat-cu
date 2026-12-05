use super::*;
use std::cell::Cell;

struct FakeEnv {
    available: bool,
    focus: Cell<u32>,
    belief: bool,
    records: Cell<usize>,
    ax_writes: Cell<usize>,
    key_posts: Cell<usize>,
}

impl FakeEnv {
    fn new(available: bool, focus: u32, belief: bool) -> Self {
        Self {
            available,
            focus: Cell::new(focus),
            belief,
            records: Cell::new(0),
            ax_writes: Cell::new(0),
            key_posts: Cell::new(0),
        }
    }
}

impl KeyEnv for FakeEnv {
    fn post_spi_available(&self) -> bool {
        self.available
    }
    fn key_focus(&self, _: pid_t) -> KeyFocus {
        KeyFocus {
            window: Some(self.focus.get()),
            element_window: Some(self.focus.get()),
        }
    }
    fn window_order(&self, _: pid_t) -> Vec<u32> {
        vec![1, 2]
    }
    fn post_records(
        &self,
        _: pid_t,
        _: Option<u32>,
        target: u32,
        _: RecordStyle,
    ) -> Option<RecordPosts> {
        self.records.set(self.records.get() + 1);
        self.focus.set(target);
        Some(RecordPosts {
            posted: 4,
            failed: 0,
        })
    }
    fn await_focus(&self, _: pid_t, _: u32, _: std::time::Duration, _: FocusPollMode) {}
    fn needs_full_records(&self, _: pid_t) -> bool {
        false
    }
    fn note_needs_full_records(&self, _: pid_t) {}
    fn set_focused_window(&self, _: pid_t, wid: u32) -> bool {
        self.ax_writes.set(self.ax_writes.get() + 1);
        self.focus.set(wid);
        true
    }
    fn belief_match(&self, _: pid_t, _: u32) -> BeliefMatch {
        if self.belief {
            BeliefMatch::FreshKeyAndActive
        } else {
            BeliefMatch::Stale
        }
    }
    fn belief_ticket(&self, _: pid_t) -> Option<Ticket> {
        None
    }
    fn belief_now(&self) -> std::time::Instant {
        std::time::Instant::now()
    }
    fn prepare_belief(&self, _: Ticket, _: u32, _: KeyFocus) -> bool {
        false
    }
    fn publish_belief(&self, _: Ticket, _: u32, _: KeyFocus, _: std::time::Instant) {}
}

fn exercise(env: &FakeEnv, eligibility: FastPathEligibility) -> Result<(), ScopeEntryError> {
    let ops = ScopeOps {
        window_order: |_| vec![1, 2],
        hand_back: |_, _, _, _| HandBack::Restored,
    };
    let mut scope = enter_scope_with(env, ops, -99_124, 2, eligibility)?;
    env.key_posts.set(env.key_posts.get() + 1);
    scope.done = true;
    Ok(())
}

#[test]
fn missing_post_spi_refuses_before_records_or_ax_focus_write() {
    let _serial = key_scope_tests_serial();
    let env = FakeEnv::new(false, 1, false);
    let result = exercise(&env, FastPathEligibility::Ineligible);
    assert!(result.is_err());
    assert_eq!(
        (env.key_posts.get(), env.records.get(), env.ax_writes.get()),
        (0, 0, 0)
    );
}

#[test]
fn missing_post_spi_refuses_already_key_and_belief() {
    let _serial = key_scope_tests_serial();
    for belief in [false, true] {
        let env = FakeEnv::new(false, 2, belief);
        let result = exercise(&env, FastPathEligibility::Eligible);
        assert!(result.is_err(), "belief={belief}");
        assert_eq!(
            (env.key_posts.get(), env.records.get(), env.ax_writes.get()),
            (0, 0, 0)
        );
    }
}

#[test]
fn available_post_spi_keeps_existing_entry() {
    let _serial = key_scope_tests_serial();
    let env = FakeEnv::new(true, 1, false);
    assert!(exercise(&env, FastPathEligibility::Ineligible).is_ok());
    assert_eq!(
        (env.key_posts.get(), env.records.get(), env.ax_writes.get()),
        (1, 1, 0)
    );
}

#[test]
fn hand_back_waits_for_drain_probe_after_last_key_post() {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    let _serial = key_scope_tests_serial();
    let timeline: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let probe_log = Arc::clone(&timeline);
    let hand_back_log = Arc::clone(&timeline);

    static PROBE_EVENTS: std::sync::Mutex<Option<Arc<Mutex<Vec<&'static str>>>>> =
        std::sync::Mutex::new(None);
    static HAND_BACK_EVENTS: std::sync::Mutex<Option<Arc<Mutex<Vec<&'static str>>>>> =
        std::sync::Mutex::new(None);

    *PROBE_EVENTS.lock().unwrap() = Some(probe_log);
    *HAND_BACK_EVENTS.lock().unwrap() = Some(hand_back_log);

    fn drain_probe(_pid: pid_t, _budget: Duration) -> KeyFocus {
        if let Some(log) = PROBE_EVENTS.lock().unwrap().as_ref() {
            log.lock().unwrap().push("drain_probe");
        }
        KeyFocus {
            window: Some(2),
            element_window: Some(2),
        }
    }

    fn record_hand_back(_pid: pid_t, _target: u32, _primed: KeyPrime, _previous: u32) -> HandBack {
        if let Some(log) = HAND_BACK_EVENTS.lock().unwrap().as_ref() {
            log.lock().unwrap().push("hand_back_post");
        }
        HandBack::Restored
    }

    let env = FakeEnv::new(true, 1, false);
    let ops = ScopeOps {
        window_order: |_| vec![1, 2],
        hand_back: record_hand_back,
    };
    let mut scope = enter_scope_with(&env, ops, -99_130, 2, FastPathEligibility::Ineligible)
        .expect("enter scope");
    scope.set_drain_probe(drain_probe);
    scope.set_drain_policy(HandBackDrainPolicy {
        ax_echo_budget: Duration::from_millis(40),
        min_settle_after_key_up: Duration::from_millis(12),
        keep_for_batch_window: None,
    });
    timeline.lock().unwrap().push("key_up");
    scope.note_key_post_at(Instant::now());
    let outcome = scope.finish();
    assert!(await_key_restores_for_pid(Some(-99_130), Duration::from_secs(2)));
    assert!(
        matches!(outcome, HandBack::DeferredAfterDrain { .. }),
        "expected DeferredAfterDrain, got {outcome:?}"
    );
    assert_eq!(
        *timeline.lock().unwrap(),
        vec!["key_up", "drain_probe", "hand_back_post"]
    );
}

#[test]
fn drain_probe_still_runs_when_settle_exceeds_ax_echo_budget() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    let _serial = key_scope_tests_serial();
    static PROBE_CALLS: AtomicUsize = AtomicUsize::new(0);
    PROBE_CALLS.store(0, Ordering::SeqCst);

    fn count_probe(_pid: pid_t, budget: Duration) -> KeyFocus {
        assert!(
            budget >= Duration::from_millis(10),
            "drain probe timeout must keep 10ms floor, got {budget:?}"
        );
        PROBE_CALLS.fetch_add(1, Ordering::SeqCst);
        KeyFocus {
            window: Some(2),
            element_window: Some(2),
        }
    }

    let env = FakeEnv::new(true, 1, false);
    let ops = ScopeOps {
        window_order: |_| vec![1, 2],
        hand_back: |_, _, _, _| HandBack::Restored,
    };
    let mut scope = enter_scope_with(&env, ops, -99_135, 2, FastPathEligibility::Ineligible)
        .expect("enter scope");
    scope.set_drain_probe(count_probe);
    // Simulate scheduler oversleep past ax_echo_budget during min_settle_after_key_up.
    scope.set_drain_policy(HandBackDrainPolicy {
        ax_echo_budget: Duration::from_millis(5),
        min_settle_after_key_up: Duration::from_millis(15),
        keep_for_batch_window: None,
    });
    scope.note_key_post_at(Instant::now());
    let outcome = scope.finish();
    assert!(await_key_restores_for_pid(
        Some(-99_135),
        Duration::from_secs(2)
    ));
    assert!(matches!(outcome, HandBack::DeferredAfterDrain { .. }));
    assert_eq!(
        PROBE_CALLS.load(Ordering::SeqCst),
        1,
        "oversleeping settle must not skip the main-thread AX drain fence"
    );
}

#[test]
fn already_key_skips_records_for_non_vcl_when_element_window_absent() {
    let _serial = key_scope_tests_serial();
    let focus = KeyFocus {
        window: Some(2),
        element_window: None,
    };
    assert!(focus.settled_for(2, false));
    assert!(!focus.settled_for(2, true));

    struct NonVclEnv {
        requires_element_prime: bool,
        focus: Cell<KeyFocus>,
        records: Cell<usize>,
        ax_writes: Cell<usize>,
    }

    impl KeyEnv for NonVclEnv {
        fn post_spi_available(&self) -> bool {
            true
        }
        fn requires_element_prime(&self, _: pid_t) -> bool {
            self.requires_element_prime
        }
        fn key_focus(&self, _: pid_t) -> KeyFocus {
            self.focus.get()
        }
        fn window_order(&self, _: pid_t) -> Vec<u32> {
            vec![1, 2]
        }
        fn post_records(
            &self,
            _: pid_t,
            _: Option<u32>,
            target: u32,
            _: RecordStyle,
        ) -> Option<RecordPosts> {
            self.records.set(self.records.get() + 1);
            self.focus.set(KeyFocus {
                window: Some(target),
                element_window: Some(target),
            });
            Some(RecordPosts {
                posted: 4,
                failed: 0,
            })
        }
        fn await_focus(&self, _: pid_t, _: u32, _: std::time::Duration, _: FocusPollMode) {}
        fn needs_full_records(&self, _: pid_t) -> bool {
            false
        }
        fn note_needs_full_records(&self, _: pid_t) {}
        fn set_focused_window(&self, _: pid_t, wid: u32) -> bool {
            self.ax_writes.set(self.ax_writes.get() + 1);
            self.focus.set(KeyFocus {
                window: Some(wid),
                element_window: Some(wid),
            });
            true
        }
        fn belief_match(&self, _: pid_t, _: u32) -> BeliefMatch {
            BeliefMatch::Stale
        }
        fn belief_ticket(&self, _: pid_t) -> Option<Ticket> {
            None
        }
        fn belief_now(&self) -> std::time::Instant {
            std::time::Instant::now()
        }
        fn prepare_belief(&self, _: Ticket, _: u32, _: KeyFocus) -> bool {
            false
        }
        fn publish_belief(&self, _: Ticket, _: u32, _: KeyFocus, _: std::time::Instant) {}
    }

    let ops = ScopeOps {
        window_order: |_| vec![1, 2],
        hand_back: |_, _, _, _| HandBack::Restored,
    };

    // Non-VCL app with AXFocusedWindow == target and element_window == None skips records.
    let non_vcl = NonVclEnv {
        requires_element_prime: false,
        focus: Cell::new(focus),
        records: Cell::new(0),
        ax_writes: Cell::new(0),
    };
    let scope = enter_scope_with(&non_vcl, ops, -99_131, 2, FastPathEligibility::Ineligible)
        .expect("non-VCL already key");
    assert_eq!(scope.primed(), KeyPrime::AlreadyKey);
    assert_eq!((non_vcl.records.get(), non_vcl.ax_writes.get()), (0, 0));
    assert_eq!(scope.finish(), HandBack::NotMoved);

    // VCL app with element_window == None keeps CUA-1767 record priming.
    let vcl = NonVclEnv {
        requires_element_prime: true,
        focus: Cell::new(focus),
        records: Cell::new(0),
        ax_writes: Cell::new(0),
    };
    let mut scope = enter_scope_with(&vcl, ops, -99_132, 2, FastPathEligibility::Ineligible)
        .expect("VCL primes");
    assert_eq!(scope.primed(), KeyPrime::KeyRecords);
    assert_eq!(vcl.records.get(), 1);
    scope.done = true;
}

#[test]
fn batch_hold_suppresses_intermediate_hand_back_and_restores_on_cell_end() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let _serial = key_scope_tests_serial();
    static HAND_BACKS: AtomicUsize = AtomicUsize::new(0);
    HAND_BACKS.store(0, Ordering::SeqCst);

    fn count_hand_back(_pid: pid_t, _target: u32, _primed: KeyPrime, _previous: u32) -> HandBack {
        HAND_BACKS.fetch_add(1, Ordering::SeqCst);
        HandBack::Restored
    }

    let env = FakeEnv::new(true, 1, false);
    let ops = ScopeOps {
        window_order: |_| vec![1, 2],
        hand_back: count_hand_back,
    };
    let batch_policy = HandBackDrainPolicy {
        ax_echo_budget: Duration::from_millis(40),
        min_settle_after_key_up: Duration::from_millis(0),
        keep_for_batch_window: Some(Duration::from_millis(250)),
    };

    // Simulate 5 consecutive calls in one batch: intermediate calls keep key without hand-back.
    let mut pending_batch_scope = None;
    for step in 0..5 {
        let mut scope = if let Some(held) = pending_batch_scope.take() {
            held
        } else {
            let mut entered =
                enter_scope_with(&env, ops, -99_133, 2, FastPathEligibility::Ineligible)
                    .expect("enter batch scope");
            entered.set_drain_probe(|_, _| KeyFocus {
                window: Some(2),
                element_window: Some(2),
            });
            entered
        };
        scope.set_drain_policy(batch_policy);
        env.key_posts.set(env.key_posts.get() + 1);
        scope.note_key_post_at(std::time::Instant::now());
        if step < 4 {
            assert_eq!(scope.try_keep_for_batch(), HandBack::KeptForBatch);
            pending_batch_scope = Some(scope);
        } else {
            // Final call in the cell releases the batch hold and restores once.
            scope.clear_batch_hold();
            let outcome = scope.finish();
            assert!(matches!(outcome, HandBack::DeferredAfterDrain { .. }));
        }
    }
    assert!(await_key_restores_for_pid(Some(-99_133), Duration::from_secs(2)));
    assert_eq!(env.key_posts.get(), 5);
    assert_eq!(HAND_BACKS.load(Ordering::SeqCst), 1);
}

#[test]
fn batch_hold_window_expiry_and_finish_never_spawn_duplicate_hand_back() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let _serial = key_scope_tests_serial();
    static DUP_HAND_BACKS: AtomicUsize = AtomicUsize::new(0);
    DUP_HAND_BACKS.store(0, Ordering::SeqCst);

    fn count_dup(_pid: pid_t, _target: u32, _primed: KeyPrime, _previous: u32) -> HandBack {
        DUP_HAND_BACKS.fetch_add(1, Ordering::SeqCst);
        HandBack::Restored
    }

    let env = FakeEnv::new(true, 1, false);
    let ops = ScopeOps {
        window_order: |_| vec![1, 2],
        hand_back: count_dup,
    };
    let mut scope = enter_scope_with(&env, ops, -99_134, 2, FastPathEligibility::Ineligible)
        .expect("enter scope");
    scope.set_drain_probe(|_, _| KeyFocus {
        window: Some(2),
        element_window: Some(2),
    });
    // Zero-duration batch window expires immediately and hands back once.
    scope.set_drain_policy(HandBackDrainPolicy {
        ax_echo_budget: Duration::from_millis(40),
        min_settle_after_key_up: Duration::ZERO,
        keep_for_batch_window: Some(Duration::ZERO),
    });
    let first = scope.try_keep_for_batch();
    assert_eq!(first, HandBack::Deferred);
    // Subsequent calls and finish() must be idempotent no-ops.
    assert_eq!(scope.try_keep_for_batch(), HandBack::NotMoved);
    assert_eq!(scope.finish(), HandBack::NotMoved);
    assert!(await_key_restores_for_pid(Some(-99_134), Duration::from_secs(2)));
    assert_eq!(DUP_HAND_BACKS.load(Ordering::SeqCst), 1);
}

#[test]
fn batch_key_lease_guard_keeps_same_target_steps_and_drains_on_target_change_cap_or_drop() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let _serial = key_scope_tests_serial();
    static LEASE_HAND_BACKS: AtomicUsize = AtomicUsize::new(0);
    LEASE_HAND_BACKS.store(0, Ordering::SeqCst);

    fn count_lease_hb(_pid: pid_t, _target: u32, _primed: KeyPrime, _previous: u32) -> HandBack {
        LEASE_HAND_BACKS.fetch_add(1, Ordering::SeqCst);
        HandBack::Restored
    }

    let env = FakeEnv::new(true, 1, false);
    let ops = ScopeOps {
        window_order: |_| vec![1, 2, 3],
        hand_back: count_lease_hb,
    };
    let session = cua_driver_core::batch_tools::BatchKeyLeaseSession::new();

    // 1. Consecutive same-(pid, window_id) steps keep lease parked (HandBack::KeptForBatch).
    let mut scope1 = enter_scope_with(&env, ops, -99_135, 2, FastPathEligibility::Ineligible)
        .expect("enter scope 1");
    scope1.set_drain_probe(|_, _| KeyFocus {
        window: Some(2),
        element_window: Some(2),
    });
    let lease1 = ScopedKeyLease::new(-99_135, 2, scope1, None, Some(session.clone()), true);
    assert_eq!(lease1.complete_ok(), HandBack::KeptForBatch);
    assert_eq!(LEASE_HAND_BACKS.load(Ordering::SeqCst), 0);

    // Next step on same (pid, wid) checks out the parked scope without re-priming.
    let (scope2, guard2) = checkout_batch_key_scope(Some(&session), -99_135, 2)
        .expect("must reuse parked scope for same (pid, wid)");
    let lease2 = ScopedKeyLease::new(
        -99_135,
        2,
        scope2,
        Some(guard2),
        Some(session.clone()),
        true,
    );
    assert_eq!(lease2.complete_ok(), HandBack::KeptForBatch);
    assert_eq!(LEASE_HAND_BACKS.load(Ordering::SeqCst), 0);

    // 2. Target change immediately drains and restores the prior window lease.
    assert!(
        checkout_batch_key_scope(Some(&session), -99_135, 3).is_none(),
        "different window_id must drain previous lease and miss"
    );
    assert!(await_key_restores_for_pid(Some(-99_135), Duration::from_secs(2)));
    assert_eq!(LEASE_HAND_BACKS.load(Ordering::SeqCst), 1);

    // 3. Step cap (16) forces drain on the 16th step.
    let env_cap = FakeEnv::new(true, 1, false);
    let mut scope_cap = enter_scope_with(&env_cap, ops, -99_136, 2, FastPathEligibility::Ineligible)
        .expect("enter cap scope");
    scope_cap.set_drain_probe(|_, _| KeyFocus {
        window: Some(2),
        element_window: Some(2),
    });
    let mut guard_cap = BatchKeyLeaseGuard::new(-99_136, 2, None);
    for step in 1..=BATCH_KEY_LEASE_MAX_STEPS {
        let now = std::time::Instant::now();
        let outcome = guard_cap.return_scope_for_batch(scope_cap, now);
        if step < BATCH_KEY_LEASE_MAX_STEPS {
            assert_eq!(outcome, HandBack::KeptForBatch, "step {step} kept");
            scope_cap = guard_cap.take_scope().expect("parked scope");
        } else {
            assert_ne!(outcome, HandBack::KeptForBatch, "step 16 must drain");
            break;
        }
    }
    assert!(await_key_restores_for_pid(Some(-99_136), Duration::from_secs(2)));
    assert_eq!(LEASE_HAND_BACKS.load(Ordering::SeqCst), 2);

    // 4. Error / Drop without complete_ok unconditionally drains and restores.
    let env_err = FakeEnv::new(true, 1, false);
    let mut scope_err = enter_scope_with(&env_err, ops, -99_137, 2, FastPathEligibility::Ineligible)
        .expect("enter err scope");
    scope_err.set_drain_probe(|_, _| KeyFocus {
        window: Some(2),
        element_window: Some(2),
    });
    let lease_err = ScopedKeyLease::new(-99_137, 2, scope_err, None, Some(session.clone()), true);
    drop(lease_err);
    assert!(await_key_restores_for_pid(Some(-99_137), Duration::from_secs(2)));
    assert_eq!(LEASE_HAND_BACKS.load(Ordering::SeqCst), 3);
}
