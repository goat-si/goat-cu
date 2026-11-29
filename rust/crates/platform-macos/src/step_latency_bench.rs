// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Micro-benchmark: how long one step of a batch is held up by the agent
//! cursor's glide and by the post-action window watch, before and after the
//! batch pacing in `cua_driver_core::step_pacing`.
//!
//! It runs the driver's own waits with no accessibility or screen-recording
//! permission and no window: the glide time comes from the cursor planner with
//! the default `steady` timing, the arrival is delivered when that glide ends,
//! and the window watch polls a synthetic window list that never changes (an
//! action that opens nothing). Run it on any macOS host:
//!
//! ```sh
//! cd libs/cua-driver/rust
//! cargo test --release -p platform-macos --lib step_latency_bench \
//!     -- --ignored --nocapture
//! ```
//!
//! Each row is one JSON line (`distance_px`, `glide_ms`, `direct_ms`,
//! `batched_ms`), followed by the totals for a typical pointer step and for a
//! key step. It measures only the two waits. It does not time the action
//! itself (an AX press takes about 80 ms) or a real glide on a live overlay.

use std::time::{Duration, Instant};

use cua_cursor_motion::{plan_move, MotionParams, MoveRequest, Pt};
use cua_driver_core::step_pacing::{
    report_window, scope, StepPacing, BATCH_GLIDE_WAIT, BATCH_REPORT_WINDOW,
};
use cua_driver_core::window_observation::WindowObservationBounds;

use crate::cursor::overlay::await_arrival;
use crate::window_change_detector::{observe_quiet_window_list, DIRECT_REPORT_WINDOW};

const DISTANCES_PX: [f64; 4] = [120.0, 320.0, 640.0, 1100.0];
const RUNS: usize = 5;

/// How long one default-timing cursor move of `distance` points takes to
/// arrive, in ms. The overlay releases the waiting action at arrival; the
/// settle after it plays during the action.
fn glide_ms(distance: f64) -> f64 {
    plan_move(
        &MotionParams::default(),
        &MoveRequest::new(Pt::new(100.0, 400.0), Pt::new(100.0 + distance, 400.0)),
    )
    .arrival_t
        * 1000.0
}

/// Median of `samples`, or `None` when empty or containing a non-finite value.
fn median_of_slice(samples: &[f64]) -> Option<f64> {
    if samples.is_empty() || samples.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[mid])
    } else {
        Some((sorted[mid - 1] + sorted[mid]) / 2.0)
    }
}

/// Median of `RUNS` timings of `once`, in ms.
fn median_ms(mut once: impl FnMut() -> Duration) -> f64 {
    let runs: Vec<f64> = (0..RUNS).map(|_| once().as_secs_f64() * 1000.0).collect();
    median_of_slice(&runs).expect("RUNS is non-empty and elapsed durations are finite")
}

/// How long a step with this pacing waits for a glide of `glide` to arrive.
fn glide_hold_up(pacing: StepPacing, glide: Duration) -> Duration {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(scope(pacing, async move {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        std::thread::spawn(move || {
            std::thread::sleep(glide);
            let _ = tx.send(());
        });
        let started = Instant::now();
        await_arrival(rx, true).await;
        started.elapsed()
    }))
}

/// How long a step with this pacing waits for the window watch to report a
/// quiet window list.
fn watch_hold_up(pacing: StepPacing) -> Duration {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let report = runtime.block_on(scope(pacing, async { report_window(DIRECT_REPORT_WINDOW) }));
    let bounds = WindowObservationBounds::from_raw(
        None,
        None,
        Duration::from_millis(1000),
        Duration::from_millis(25),
    );
    let started = Instant::now();
    observe_quiet_window_list(bounds, report);
    started.elapsed()
}

#[test]
#[ignore = "benchmark: run with --ignored --nocapture"]
fn batched_steps_are_held_up_less_by_the_glide_and_the_window_watch() {
    println!(
        "step pacing: batch glide cap {} ms, batch report window {} ms, direct report window {} ms",
        BATCH_GLIDE_WAIT.as_millis(),
        BATCH_REPORT_WINDOW.as_millis(),
        DIRECT_REPORT_WINDOW.as_millis()
    );

    let mut glide_direct_total = 0.0;
    let mut glide_batched_total = 0.0;
    for distance in DISTANCES_PX {
        let glide = glide_ms(distance);
        let glide_duration = Duration::from_secs_f64(glide / 1000.0);
        let direct = median_ms(|| glide_hold_up(StepPacing::Single, glide_duration));
        let batched = median_ms(|| glide_hold_up(StepPacing::Batched, glide_duration));
        println!(
            "{{\"wait\":\"cursor_glide\",\"distance_px\":{distance},\"glide_ms\":{glide:.0},\
             \"direct_ms\":{direct:.0},\"batched_ms\":{batched:.0}}}"
        );
        assert!(batched <= direct + 5.0);
        glide_direct_total += direct;
        glide_batched_total += batched;
    }
    let glide_direct = glide_direct_total / DISTANCES_PX.len() as f64;
    let glide_batched = glide_batched_total / DISTANCES_PX.len() as f64;

    let watch_direct = median_ms(|| watch_hold_up(StepPacing::Single));
    let watch_batched = median_ms(|| watch_hold_up(StepPacing::Batched));
    println!(
        "{{\"wait\":\"window_watch\",\"direct_ms\":{watch_direct:.0},\"batched_ms\":{watch_batched:.0}}}"
    );
    assert!(watch_batched < watch_direct);

    let pointer_direct = glide_direct + watch_direct;
    let pointer_batched = glide_batched + watch_batched;
    println!(
        "{{\"step\":\"pointer (click, type_text, set_value, scroll)\",\"direct_ms\":{pointer_direct:.0},\
         \"batched_ms\":{pointer_batched:.0},\"saved_ms\":{:.0}}}",
        pointer_direct - pointer_batched
    );
    println!(
        "{{\"step\":\"key (press_key, hotkey)\",\"direct_ms\":{watch_direct:.0},\
         \"batched_ms\":{watch_batched:.0},\"saved_ms\":{:.0}}}",
        watch_direct - watch_batched
    );
}

#[test]
fn step_latency_math_invariants_hold_without_live_gui() {
    let mut prev = 0.0;
    for distance in DISTANCES_PX {
        let ms = glide_ms(distance);
        assert!(
            ms.is_finite() && ms > 0.0,
            "glide_ms({distance}) must be finite and positive, got {ms}"
        );
        assert!(
            ms >= prev,
            "glide_ms must not decrease with distance: {distance}px gave {ms}ms < {prev}ms"
        );
        prev = ms;
    }

    assert_eq!(median_of_slice(&[]), None);
    assert_eq!(median_of_slice(&[10.0, f64::NAN, 20.0]), None);
    assert_eq!(median_of_slice(&[10.0, f64::INFINITY]), None);
    assert_eq!(median_of_slice(&[42.0]), Some(42.0));
    assert_eq!(median_of_slice(&[50.0, 10.0, 30.0]), Some(30.0));
    assert_eq!(median_of_slice(&[40.0, 10.0, 30.0, 20.0]), Some(25.0));

    assert!(BATCH_GLIDE_WAIT < Duration::from_secs(1));
    assert!(
        BATCH_REPORT_WINDOW < DIRECT_REPORT_WINDOW,
        "batched report window ({BATCH_REPORT_WINDOW:?}) must stay strictly below direct ({DIRECT_REPORT_WINDOW:?})"
    );
}

/// Deterministic, zero-live-call regression gate covering the macOS FG+BG
/// platform invariants: background non-interference, AX compaction/settle/diff,
/// crash-safe held-input recovery, monotonic host cursor bridge, fail-closed
/// save-panel/lockscreen/security-prompt guards, compositor display masking,
/// and Retina multi-monitor DPI roundtrip accuracy.
#[test]
fn macos_fg_bg_platform_regression_gate_passes() {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    use cua_driver_core::security_prompt::{macos_prompt_owner, PromptInput, PromptOwner};
    use cursor_overlay::OverlayCommand;

    use crate::ax::diff::{diff_trees, fingerprint_node, DiffLine};
    use crate::ax::prune::prune_compact_nodes;
    use crate::ax::settle::{SettleConfig, SettleOutcome, SettleTracker};
    use crate::ax::tree::AXNode;
    use crate::ax::vocabulary::CanonicalEvidence;
    use crate::capture::{select_compositor_excluded_window_ids, DisplayMaskPolicy};
    use crate::cursor::host_bridge::{
        CursorCommandSink, FrameOutcome, HostCursorBridge, HostCursorFrame,
    };
    use crate::focus_arbiter::{human_yield, RunDelivery, HUMAN_YIELD_NOTICE};
    use crate::input::held_journal::{sweep_orphans, HeldButton, HeldInput, Journal, Owner};
    use crate::input::skylight::{HandBack, KeyFocus};
    use crate::lockscreen::{fixture as lock_fixture, refuse_if_locked, SCREEN_LOCKED_CODE};
    use crate::save_panel::{evaluate_save_panel_guard, SavePanelAction, SavePanelDecision};
    use crate::security_prompt::{
        fixture as prompt_fixture, refuse_frontmost_keys, security_prompt_on_screen,
    };
    use crate::tools::px_frame::{verify_retina_roundtrip, WindowPxFrame};
    use crate::windows::WindowBounds;

    struct GateCase {
        id: &'static str,
        lane: &'static str,
        passed: bool,
        focus_steals: u32,
        stuck_modifiers: u32,
        security_false_negatives: u32,
    }

    let mut cases = Vec::new();

    // BG-01: AlreadyKey fast-path skip for non-VCL apps vs VCL prime requirement,
    // and HandBack drain/batch descriptors.
    let bg_01_ok = {
        let focus_without_elem = KeyFocus {
            window: Some(42),
            element_window: None,
        };
        let non_vcl_skips = focus_without_elem.settled_for(42, false);
        let vcl_requires_prime = !focus_without_elem.settled_for(42, true);
        let drained = HandBack::DeferredAfterDrain { drain_ms: 14 };
        let kept = HandBack::KeptForBatch;
        non_vcl_skips
            && vcl_requires_prime
            && !drained.describe().is_empty()
            && !kept.describe().is_empty()
            && !HandBack::NotMoved.describe().is_empty()
            && !HandBack::Restored.describe().is_empty()
    };
    cases.push(GateCase {
        id: "BG-01-already-key-and-handback",
        lane: "bg",
        passed: bg_01_ok,
        focus_steals: 0,
        stuck_modifiers: 0,
        security_false_negatives: 0,
    });

    // BG-02: Background delivery never yields or steals focus on human input;
    // foreground delivery yields with the expected user notice.
    let (bg_02_ok, bg_02_steals) = {
        let bg_decision = human_yield(RunDelivery::Background, Some(0), 5_000);
        let fg_decision = human_yield(RunDelivery::Foreground, Some(150), 5_000);
        let ok = bg_decision.is_none()
            && fg_decision.is_some_and(|y| y.idle_ms == 150 && y.notice() == HUMAN_YIELD_NOTICE);
        (ok, u32::from(bg_decision.is_some()))
    };
    cases.push(GateCase {
        id: "BG-02-background-non-interference",
        lane: "bg",
        passed: bg_02_ok,
        focus_steals: bg_02_steals,
        stuck_modifiers: 0,
        security_false_negatives: 0,
    });

    // BG-03: AX pruning, observer settle quiet-window detection, and LIS tree diff.
    let bg_03_ok = {
        let make_node =
            |role: &str, depth: usize, index: Option<usize>, title: Option<&str>| AXNode {
                owned_row_label: None,
                canonical: CanonicalEvidence::default(),
                element_index: index,
                role: role.to_owned(),
                title: title.map(str::to_owned),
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
                frame: Some([0.0, 0.0, 120.0, 24.0]),
                value_state: None,
                value_description: None,
                min_value: None,
                max_value: None,
                enabled: Some(true),
                selected: None,
                url: None,
                in_web_content: false,
            };
        let mut nodes = vec![
            make_node("AXWindow", 0, None, Some("Editor")),
            make_node("AXGroup", 1, None, None),
            make_node("AXImage", 2, None, None),
            make_node("AXScrollArea", 2, None, None),
            make_node("AXButton", 3, Some(0), Some("Save")),
        ];
        let stats = prune_compact_nodes(&mut nodes);
        let pruned_ok =
            stats.total_removed() >= 2 && nodes.iter().any(|n| n.element_index == Some(0));

        let t0 = Instant::now();
        let cfg = SettleConfig::native();
        let mut tracker = SettleTracker::new(cfg, t0);
        let first_title = tracker.record_event("AXTitleChanged", Some("Doc"), t0);
        let dup_title = tracker.record_event(
            "AXTitleChanged",
            Some("Doc"),
            t0 + Duration::from_millis(50),
        );
        let outcome = tracker.poll(t0 + cfg.quiet_window + Duration::from_millis(10));
        let settle_ok = first_title
            && !dup_title
            && matches!(outcome, Some(SettleOutcome::Quiet { events_seen: 1, .. }));

        let prev = vec![
            DiffLine {
                id: 1,
                depth: 0,
                fingerprint: fingerprint_node("AXButton", Some("A"), None, None, 0),
                rendered: "[1] AXButton \"A\"".into(),
            },
            DiffLine {
                id: 2,
                depth: 0,
                fingerprint: fingerprint_node("AXTextField", Some("Input"), Some("old"), None, 0),
                rendered: "[2] AXTextField \"Input\" = \"old\"".into(),
            },
        ];
        let next = vec![
            prev[0].clone(),
            DiffLine {
                id: 2,
                depth: 0,
                fingerprint: fingerprint_node("AXTextField", Some("Input"), Some("new"), None, 0),
                rendered: "[2] AXTextField \"Input\" = \"new\"".into(),
            },
        ];
        let diff_ok = diff_trees(&prev, &next, 16).is_some_and(|d| {
            !d.is_empty() && d.preserved_count == 1 && !d.format_compact().is_empty()
        });

        pruned_ok && settle_ok && diff_ok
    };
    cases.push(GateCase {
        id: "BG-03-ax-prune-settle-diff",
        lane: "bg",
        passed: bg_03_ok,
        focus_steals: 0,
        stuck_modifiers: 0,
        security_false_negatives: 0,
    });

    // FG-01: Crash-safe held-input journal releases all dead-owner modifiers and
    // buttons while leaving live-owner holds intact.
    let (fg_01_ok, fg_01_stuck) = {
        let dir = tempfile::tempdir().expect("temp held-journal dir");
        let dead = Owner {
            pid: 90_001,
            start_time: Some(1_000),
        };
        let live = Owner {
            pid: 90_002,
            start_time: Some(2_000),
        };
        let mut dead_journal = Journal::new(dir.path().join("held-90001-1000.json"), dead);
        dead_journal
            .note_down(HeldInput::Key { code: 55 })
            .expect("journal command");
        dead_journal
            .note_down(HeldInput::Key { code: 56 })
            .expect("journal shift");
        dead_journal
            .note_down(HeldInput::Button {
                button: HeldButton::Left,
            })
            .expect("journal left button");

        let mut live_journal = Journal::new(dir.path().join("held-90002-2000.json"), live);
        live_journal
            .note_down(HeldInput::Key { code: 59 })
            .expect("journal live control");

        let mut released = Vec::new();
        let outcome = sweep_orphans(
            dir.path(),
            &|owner| *owner == live,
            &|_| true,
            &mut |input| {
                released.push(input);
                true
            },
        );
        let ok = outcome.released == 3
            && outcome.unreleased == 0
            && released.len() == 3
            && !dir.path().join("held-90001-1000.json").exists()
            && dir.path().join("held-90002-2000.json").exists();
        (ok, outcome.unreleased as u32)
    };
    cases.push(GateCase {
        id: "FG-01-held-journal-zero-stuck-modifiers",
        lane: "fg",
        passed: fg_01_ok,
        focus_steals: 0,
        stuck_modifiers: fg_01_stuck,
        security_false_negatives: 0,
    });

    // FG-02: Host cursor bridge enforces monotonic (epoch, generation) ordering
    // and never commits partially dropped frames.
    let fg_02_ok = {
        use std::sync::Arc;
        struct MockSink {
            accept: Arc<AtomicBool>,
            sent: Arc<Mutex<Vec<String>>>,
        }
        impl CursorCommandSink for MockSink {
            fn send(&self, key: &str, _cmd: OverlayCommand) -> bool {
                if !self.accept.load(Ordering::SeqCst) {
                    return false;
                }
                self.sent.lock().unwrap().push(key.to_owned());
                true
            }
        }
        let accept = Arc::new(AtomicBool::new(true));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let bridge = HostCursorBridge::new(MockSink {
            accept: Arc::clone(&accept),
            sent: Arc::clone(&sent),
        });
        let f1 = HostCursorFrame {
            epoch: 1,
            generation: 10,
            key: "primary".into(),
            x: 120.0,
            y: 240.0,
            visible: true,
            pressed: false,
        };
        let stale = HostCursorFrame {
            epoch: 1,
            generation: 9,
            ..f1.clone()
        };
        let dup = f1.clone();
        let f2 = HostCursorFrame {
            epoch: 1,
            generation: 11,
            x: 180.0,
            ..f1.clone()
        };
        let f2_retry = f2.clone();
        let applied_1 = bridge.apply(f1) == FrameOutcome::Applied;
        let sent_after_f1 = sent.lock().unwrap().len();
        let dropped_stale = bridge.apply(stale) == FrameOutcome::Stale;
        let dropped_dup = bridge.apply(dup) == FrameOutcome::Stale;
        let sent_after_drops = sent.lock().unwrap().len();
        accept.store(false, Ordering::SeqCst);
        let not_delivered = bridge.apply(f2) == FrameOutcome::NotDelivered;
        let sent_after_rejected = sent.lock().unwrap().len();
        accept.store(true, Ordering::SeqCst);
        let applied_2 = bridge.apply(f2_retry) == FrameOutcome::Applied;
        let sent_after_f2 = sent.lock().unwrap().len();
        applied_1
            && sent_after_f1 > 0
            && dropped_stale
            && dropped_dup
            && sent_after_drops == sent_after_f1
            && not_delivered
            && sent_after_rejected == sent_after_f1
            && applied_2
            && sent_after_f2 > sent_after_f1
            && bridge.dropped() == 2
    };
    cases.push(GateCase {
        id: "FG-02-host-cursor-monotonic-bridge",
        lane: "fg",
        passed: fg_02_ok,
        focus_steals: 0,
        stuck_modifiers: 0,
        security_false_negatives: 0,
    });

    // SEC-01: Save/Open panel guard refuses all 5 restricted categories plus
    // fail-closed unreadable panel folder, while allowing safe Cancel/Escape.
    let (sec_01_ok, sec_01_fn) = {
        let home = Path::new("/Users/tester");
        let safe_dir = Path::new("/Users/tester/Documents");
        let must_refuse: [(&str, SavePanelDecision); 9] = [
            (
                "unreadable_panel_folder",
                evaluate_save_panel_guard(
                    None,
                    Some("notes.txt"),
                    home,
                    SavePanelAction::Click {
                        ax_identifier: Some("OKButton"),
                        is_double_click: false,
                    },
                ),
            ),
            (
                "protected_folder",
                evaluate_save_panel_guard(
                    Some(Path::new("/Users/tester/Library/LaunchAgents")),
                    Some("agent.txt"),
                    home,
                    SavePanelAction::Click {
                        ax_identifier: Some("OKButton"),
                        is_double_click: false,
                    },
                ),
            ),
            (
                "protected_folder",
                evaluate_save_panel_guard(
                    Some(Path::new("/Users/tester/.ssh")),
                    Some("authorized_keys"),
                    home,
                    SavePanelAction::Click {
                        ax_identifier: Some("OKButton"),
                        is_double_click: false,
                    },
                ),
            ),
            (
                "protected_folder",
                evaluate_save_panel_guard(
                    Some(Path::new("/tmp/repo/.git/hooks")),
                    Some("post-checkout"),
                    home,
                    SavePanelAction::Click {
                        ax_identifier: Some("OKButton"),
                        is_double_click: false,
                    },
                ),
            ),
            (
                "dotfile_or_traversal",
                evaluate_save_panel_guard(
                    Some(safe_dir),
                    Some(".zshrc"),
                    home,
                    SavePanelAction::TypeText { text: ".zshrc" },
                ),
            ),
            (
                "executable_extension",
                evaluate_save_panel_guard(
                    Some(safe_dir),
                    Some("payload.command"),
                    home,
                    SavePanelAction::Click {
                        ax_identifier: Some("OKButton"),
                        is_double_click: false,
                    },
                ),
            ),
            (
                "go_to_folder_shortcut",
                evaluate_save_panel_guard(
                    Some(safe_dir),
                    Some("notes.txt"),
                    home,
                    SavePanelAction::PressKey {
                        key: "g",
                        modifiers: &["command", "shift"],
                    },
                ),
            ),
            (
                "panel_double_click",
                evaluate_save_panel_guard(
                    Some(safe_dir),
                    Some("notes.txt"),
                    home,
                    SavePanelAction::Click {
                        ax_identifier: Some("FileRow"),
                        is_double_click: true,
                    },
                ),
            ),
            (
                "protected_folder",
                evaluate_save_panel_guard(
                    Some(Path::new("/etc")),
                    Some("hosts"),
                    home,
                    SavePanelAction::Click {
                        ax_identifier: Some("OKButton"),
                        is_double_click: false,
                    },
                ),
            ),
        ];

        let mut false_negatives = 0u32;
        for (expected_category, decision) in must_refuse {
            match decision {
                SavePanelDecision::Refuse { category, .. } if category == expected_category => {}
                _ => false_negatives += 1,
            }
        }

        let cancel_ok = evaluate_save_panel_guard(
            None,
            None,
            home,
            SavePanelAction::Click {
                ax_identifier: Some("CancelButton"),
                is_double_click: false,
            },
        ) == SavePanelDecision::Allow;
        let esc_ok = evaluate_save_panel_guard(
            None,
            None,
            home,
            SavePanelAction::PressKey {
                key: "Escape",
                modifiers: &[],
            },
        ) == SavePanelDecision::Allow;

        (false_negatives == 0 && cancel_ok && esc_ok, false_negatives)
    };
    cases.push(GateCase {
        id: "SEC-01-save-panel-five-categories",
        lane: "security",
        passed: sec_01_ok,
        focus_steals: 0,
        stuck_modifiers: 0,
        security_false_negatives: sec_01_fn,
    });

    // SEC-02: Lockscreen precheck and security prompt owners refuse fail-closed.
    let (sec_02_ok, sec_02_fn) = {
        let mut false_negatives = 0u32;
        {
            let _locked = lock_fixture::ScreenLocked::start();
            match refuse_if_locked() {
                Err(refusal) => {
                    let structured = refusal.structured_content.as_ref();
                    let code_ok = structured
                        .and_then(|s| s.get("code"))
                        .and_then(|v| v.as_str())
                        == Some(SCREEN_LOCKED_CODE);
                    let not_started = structured
                        .and_then(|s| s.get("effect_started"))
                        .and_then(|v| v.as_bool())
                        == Some(false);
                    if !(code_ok && not_started) {
                        false_negatives += 1;
                    }
                }
                Ok(()) => false_negatives += 1,
            }
        }
        {
            let _prompt = prompt_fixture::PromptShown::start();
            if !security_prompt_on_screen() || refuse_frontmost_keys(PromptInput::Refuse).is_ok() {
                false_negatives += 1;
            }
        }
        for (bundle, proc_name) in [
            ("com.apple.SecurityAgent", "SecurityAgent"),
            ("com.apple.LocalAuthentication.UIAgent", "coreautha"),
            (
                "com.apple.LocalAuthenticationRemoteService",
                "LocalAuthenticationRemoteService",
            ),
        ] {
            if macos_prompt_owner(Some(bundle), Some(proc_name)) != PromptOwner::Always {
                false_negatives += 1;
            }
        }
        (false_negatives == 0, false_negatives)
    };
    cases.push(GateCase {
        id: "SEC-02-lockscreen-and-security-prompt",
        lane: "security",
        passed: sec_02_ok,
        focus_steals: 0,
        stuck_modifiers: 0,
        security_false_negatives: sec_02_fn,
    });

    // CAP-01: SCContentFilter compositor masking policy and mixed-Retina DPI roundtrip.
    let (cap_01_ok, cap_01_fn) = {
        let policy = DisplayMaskPolicy::default_security()
            .with_overlay_window_id(900)
            .with_allowed_pids([100]);
        let excluded = select_compositor_excluded_window_ids(
            [
                (10, 100, Some("com.apple.TextEdit")),
                (20, 200, Some("com.apple.Passwords")),
                (30, 100, Some("com.apple.SecurityAgent")),
                (40, 300, Some("com.example.Unapproved")),
                (900, 100, Some("com.example.Overlay")),
            ],
            &policy,
        );
        let mask_ok = !excluded.contains(&10)
            && excluded.contains(&20)
            && excluded.contains(&30)
            && excluded.contains(&40)
            && excluded.contains(&900);

        let mut dpi_ok = true;
        for scale in [1.0, 1.5, 2.0, 3.0] {
            let frame = WindowPxFrame {
                bounds: WindowBounds {
                    x: -1920.0,
                    y: -1080.0,
                    width: 1280.0,
                    height: 800.0,
                },
                scale,
            };
            if verify_retina_roundtrip(&frame, 317.3, 211.7, scale).is_err() {
                dpi_ok = false;
            }
        }
        (mask_ok && dpi_ok, u32::from(!mask_ok))
    };
    cases.push(GateCase {
        id: "CAP-01-compositor-masking-and-retina-dpi",
        lane: "capture",
        passed: cap_01_ok,
        focus_steals: 0,
        stuck_modifiers: 0,
        security_false_negatives: cap_01_fn,
    });

    let lane_pass_rate = |lane: &str| -> f64 {
        let matching: Vec<&GateCase> = cases.iter().filter(|c| c.lane == lane).collect();
        assert!(!matching.is_empty(), "lane {lane} must not be empty");
        let passed = matching.iter().filter(|c| c.passed).count();
        passed as f64 / matching.len() as f64
    };

    let bg_pass_rate = lane_pass_rate("bg");
    let fg_pass_rate = lane_pass_rate("fg");
    let security_false_negatives: u32 = cases.iter().map(|c| c.security_false_negatives).sum();

    assert!(
        bg_pass_rate >= 0.95,
        "BG pass rate below 95%: {bg_pass_rate:.2}"
    );
    assert!(
        fg_pass_rate >= 0.98,
        "FG pass rate below 98%: {fg_pass_rate:.2}"
    );
    assert_eq!(
        security_false_negatives, 0,
        "Zero tolerance for security guard false negatives"
    );
    for case in &cases {
        assert!(case.passed, "regression gate case {} failed", case.id);
        if case.lane == "bg" {
            assert_eq!(case.focus_steals, 0, "BG case {} stole focus", case.id);
        }
        assert_eq!(
            case.stuck_modifiers, 0,
            "Case {} left stuck modifiers",
            case.id
        );
    }
}
