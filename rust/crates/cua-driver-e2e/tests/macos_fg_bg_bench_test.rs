// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Automated macOS FG+BG regression & benchmark CI gate.
//!
//! Two execution tiers live in this file:
//! 1. **Deterministic PR CI gates** (non-ignored): validate release-gate
//!    thresholds (`bg_pass_rate >= 0.95`, `fg_pass_rate >= 0.98`,
//!    `focus_steals == 0`, `stuck_modifiers == 0`, `security_false_negatives == 0`,
//!    all `security`/`capture` cases passing, finite median step latency),
//!    report aggregation/serialization, and cross-crate macOS step-pacing,
//!    security-prompt, and overlay-exclusion contracts without requiring live
//!    GUI windows or TCC grants.
//! 2. **Live-GUI FG+BG benchmark harness** (`#[ignore]`): drives an installed,
//!    TCC-authorized `cua-driver` daemon against real TextEdit and Finder
//!    windows, measures BG pass rate, FG pass rate, focus steals (sampled
//!    continuously during each BG step and checked after), stuck HID modifiers,
//!    security false negatives, and median per-step latency, emits a JSON
//!    report, and enforces the release gates.
//!
//! Run deterministic unit/contract gates (no GUI needed):
//! `cargo test -p cua-driver-e2e --test macos_fg_bg_bench_test`
//!
//! Run live-GUI benchmark on an unlocked, TCC-authorized macOS host:
//! `cargo test -p cua-driver-e2e --test macos_fg_bg_bench_test -- --ignored --nocapture --test-threads=1`

#![cfg(target_os = "macos")]

use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cua_driver_core::security_prompt::{macos_prompt_owner, PromptOwner};
use cua_driver_core::step_pacing::{
    glide_wait_limit, report_window, scope, StepPacing, BATCH_GLIDE_WAIT, BATCH_REPORT_WINDOW,
};
use cua_driver_testkit::{Driver, McpDriver};
use cursor_overlay::capture_exclusion::{
    capture_excluding_overlays, AgentOverlayCaptureStatus, ExclusionStart, OverlayCaptureExcluder,
    ResidualCheck,
};
use serde::{Deserialize, Serialize};

const MIN_BG_PASS_RATE: f64 = 0.95;
const MIN_FG_PASS_RATE: f64 = 0.98;

const FINDER_BUNDLE: &str = "com.apple.finder";
const TEXTEDIT_BUNDLE: &str = "com.apple.TextEdit";

// CGEventFlags bitmasks for Shift, Control, Option/Alt, and Command.
const CG_FLAG_SHIFT: u64 = 1 << 17;
const CG_FLAG_CONTROL: u64 = 1 << 18;
const CG_FLAG_ALTERNATE: u64 = 1 << 19;
const CG_FLAG_COMMAND: u64 = 1 << 20;
const CG_EVENT_SOURCE_COMBINED_SESSION_STATE: i32 = 0;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventSourceFlagsState(state_id: i32) -> u64;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct BenchCaseResult {
    id: String,
    lane: String, // "bg" | "fg" | "security" | "capture"
    passed: bool,
    focus_steals: u32,
    stuck_modifiers: u32,
    p50_ms: f64,
    notes: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct MacosBenchReport {
    as_of: String,
    goat_cu_sha: String,
    macos_version: String,
    cases: Vec<BenchCaseResult>,
    bg_pass_rate: f64,
    fg_pass_rate: f64,
    security_false_negatives: u32,
    median_step_ms: f64,
}

#[derive(Debug, Clone, PartialEq)]
enum GateViolation {
    EmptyCases,
    BgPassRate { actual: f64, required: f64 },
    FgPassRate { actual: f64, required: f64 },
    SecurityFalseNegatives { count: u32 },
    BgFocusSteal { case_id: String, count: u32 },
    StuckModifiers { case_id: String, count: u32 },
    RequiredLaneCaseFailed { case_id: String, lane: String },
    UnknownLane { case_id: String, lane: String },
    InvalidCaseLatency { case_id: String, value: f64 },
    InvalidReportLatency { value: f64 },
}

fn median_ms(samples: &[f64]) -> Option<f64> {
    if samples.is_empty() || samples.iter().any(|v| !v.is_finite() || *v < 0.0) {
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

fn lane_pass_rate(cases: &[BenchCaseResult], lane: &str) -> f64 {
    let mut total = 0usize;
    let mut passed = 0usize;
    for case in cases {
        if case.lane == lane {
            total += 1;
            if case.passed {
                passed += 1;
            }
        }
    }
    if total == 0 {
        0.0
    } else {
        passed as f64 / total as f64
    }
}

impl MacosBenchReport {
    fn from_cases(
        as_of: impl Into<String>,
        goat_cu_sha: impl Into<String>,
        macos_version: impl Into<String>,
        cases: Vec<BenchCaseResult>,
        security_false_negatives: u32,
    ) -> Self {
        let bg_pass_rate = lane_pass_rate(&cases, "bg");
        let fg_pass_rate = lane_pass_rate(&cases, "fg");
        let step_latencies: Vec<f64> = cases
            .iter()
            .filter(|c| c.lane == "bg" || c.lane == "fg")
            .map(|c| c.p50_ms)
            .collect();
        let median_step_ms = median_ms(&step_latencies).unwrap_or(f64::NAN);
        Self {
            as_of: as_of.into(),
            goat_cu_sha: goat_cu_sha.into(),
            macos_version: macos_version.into(),
            cases,
            bg_pass_rate,
            fg_pass_rate,
            security_false_negatives,
            median_step_ms,
        }
    }
}

/// Evaluate all macOS FG+BG release-gate invariants without panicking.
fn evaluate_release_gates(report: &MacosBenchReport) -> Result<(), Vec<GateViolation>> {
    let mut violations = Vec::new();
    if report.cases.is_empty() {
        violations.push(GateViolation::EmptyCases);
    }
    if !report.bg_pass_rate.is_finite() || report.bg_pass_rate < MIN_BG_PASS_RATE {
        violations.push(GateViolation::BgPassRate {
            actual: report.bg_pass_rate,
            required: MIN_BG_PASS_RATE,
        });
    }
    if !report.fg_pass_rate.is_finite() || report.fg_pass_rate < MIN_FG_PASS_RATE {
        violations.push(GateViolation::FgPassRate {
            actual: report.fg_pass_rate,
            required: MIN_FG_PASS_RATE,
        });
    }
    if report.security_false_negatives != 0 {
        violations.push(GateViolation::SecurityFalseNegatives {
            count: report.security_false_negatives,
        });
    }
    if !report.median_step_ms.is_finite() || report.median_step_ms < 0.0 {
        violations.push(GateViolation::InvalidReportLatency {
            value: report.median_step_ms,
        });
    }
    for case in &report.cases {
        match case.lane.as_str() {
            "bg" => {
                if case.focus_steals != 0 {
                    violations.push(GateViolation::BgFocusSteal {
                        case_id: case.id.clone(),
                        count: case.focus_steals,
                    });
                }
            }
            "fg" => {}
            "security" | "capture" => {
                if !case.passed {
                    violations.push(GateViolation::RequiredLaneCaseFailed {
                        case_id: case.id.clone(),
                        lane: case.lane.clone(),
                    });
                }
            }
            _ => {
                violations.push(GateViolation::UnknownLane {
                    case_id: case.id.clone(),
                    lane: case.lane.clone(),
                });
            }
        }
        if !case.p50_ms.is_finite() || case.p50_ms < 0.0 {
            violations.push(GateViolation::InvalidCaseLatency {
                case_id: case.id.clone(),
                value: case.p50_ms,
            });
        }
        if case.stuck_modifiers != 0 {
            violations.push(GateViolation::StuckModifiers {
                case_id: case.id.clone(),
                count: case.stuck_modifiers,
            });
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

/// CI gate assertion:
/// - `bg_pass_rate >= 0.95` and `focus_steals == 0` on every BG case
/// - `fg_pass_rate >= 0.98` and `stuck_modifiers == 0` on every case
/// - `security_false_negatives == 0`
/// - every `"security"` and `"capture"` case must pass
/// - finite non-negative median step latency
fn assert_release_gates(report: &MacosBenchReport) {
    if let Err(violations) = evaluate_release_gates(report) {
        panic!("macOS FG+BG release gates failed: {violations:#?}\nreport: {report:#?}");
    }
}

fn count_held_modifier_bits(flags: u64) -> u32 {
    [
        CG_FLAG_SHIFT,
        CG_FLAG_CONTROL,
        CG_FLAG_ALTERNATE,
        CG_FLAG_COMMAND,
    ]
    .into_iter()
    .filter(|mask| (flags & mask) != 0)
    .count() as u32
}

// ── Deterministic PR CI regression gates (no live GUI required) ──────────────

fn sample_passing_report() -> MacosBenchReport {
    MacosBenchReport::from_cases(
        "2026-11-29",
        "unit-fixture",
        "unit-fixture",
        vec![
            BenchCaseResult {
                id: "BG-01-handback-batch".into(),
                lane: "bg".into(),
                passed: true,
                focus_steals: 0,
                stuck_modifiers: 0,
                p50_ms: 42.0,
                notes: "ok".into(),
            },
            BenchCaseResult {
                id: "FG-01-window-hotkey".into(),
                lane: "fg".into(),
                passed: true,
                focus_steals: 0,
                stuck_modifiers: 0,
                p50_ms: 68.0,
                notes: "ok".into(),
            },
            BenchCaseResult {
                id: "SEC-01-prompt-and-panel-guards".into(),
                lane: "security".into(),
                passed: true,
                focus_steals: 0,
                stuck_modifiers: 0,
                p50_ms: 1.5,
                notes: "ok".into(),
            },
            BenchCaseResult {
                id: "CAP-01-compositor-mask-and-dpi".into(),
                lane: "capture".into(),
                passed: true,
                focus_steals: 0,
                stuck_modifiers: 0,
                p50_ms: 2.0,
                notes: "ok".into(),
            },
        ],
        0,
    )
}

#[test]
fn release_gate_invariants_accept_passing_fg_bg_report() {
    let report = sample_passing_report();
    assert!((report.bg_pass_rate - 1.0).abs() < f64::EPSILON);
    assert!((report.fg_pass_rate - 1.0).abs() < f64::EPSILON);
    assert!((report.median_step_ms - 55.0).abs() < f64::EPSILON);
    assert_release_gates(&report);

    let json = serde_json::to_string(&report).expect("serialize MacosBenchReport");
    let decoded: MacosBenchReport =
        serde_json::from_str(&json).expect("deserialize MacosBenchReport");
    assert_eq!(decoded, report);
}

#[test]
fn release_gate_invariants_reject_focus_steal_and_security_bypass() {
    let mut stolen = sample_passing_report();
    stolen.cases[0].focus_steals = 1;
    let err = evaluate_release_gates(&stolen).expect_err("BG focus steal must fail gate");
    assert!(err.contains(&GateViolation::BgFocusSteal {
        case_id: "BG-01-handback-batch".into(),
        count: 1,
    }));

    let mut sec_bypass = sample_passing_report();
    sec_bypass.security_false_negatives = 1;
    let err = evaluate_release_gates(&sec_bypass).expect_err("security bypass must fail gate");
    assert!(err.contains(&GateViolation::SecurityFalseNegatives { count: 1 }));
}

#[test]
fn release_gate_invariants_reject_failed_security_capture_or_unknown_lane() {
    let mut failed_sec = sample_passing_report();
    failed_sec.cases[2].passed = false;
    let err = evaluate_release_gates(&failed_sec).expect_err("failed security case must fail gate");
    assert!(err.contains(&GateViolation::RequiredLaneCaseFailed {
        case_id: "SEC-01-prompt-and-panel-guards".into(),
        lane: "security".into(),
    }));

    let mut failed_cap = sample_passing_report();
    failed_cap.cases[3].passed = false;
    let err = evaluate_release_gates(&failed_cap).expect_err("failed capture case must fail gate");
    assert!(err.contains(&GateViolation::RequiredLaneCaseFailed {
        case_id: "CAP-01-compositor-mask-and-dpi".into(),
        lane: "capture".into(),
    }));

    let mut unknown = sample_passing_report();
    unknown.cases[3].lane = "experimental".into();
    let err = evaluate_release_gates(&unknown).expect_err("unknown lane must fail gate");
    assert!(err.contains(&GateViolation::UnknownLane {
        case_id: "CAP-01-compositor-mask-and-dpi".into(),
        lane: "experimental".into(),
    }));
}

#[test]
fn release_gate_invariants_reject_low_pass_rates_stuck_modifiers_and_bad_latency() {
    let mut low_bg = sample_passing_report();
    low_bg.bg_pass_rate = 0.94;
    let err = evaluate_release_gates(&low_bg).expect_err("BG < 95% must fail gate");
    assert!(err.contains(&GateViolation::BgPassRate {
        actual: 0.94,
        required: MIN_BG_PASS_RATE,
    }));

    let mut low_fg = sample_passing_report();
    low_fg.fg_pass_rate = 0.97;
    let err = evaluate_release_gates(&low_fg).expect_err("FG < 98% must fail gate");
    assert!(err.contains(&GateViolation::FgPassRate {
        actual: 0.97,
        required: MIN_FG_PASS_RATE,
    }));

    let mut stuck = sample_passing_report();
    stuck.cases[1].stuck_modifiers = 2;
    let err = evaluate_release_gates(&stuck).expect_err("stuck modifiers must fail gate");
    assert!(err.contains(&GateViolation::StuckModifiers {
        case_id: "FG-01-window-hotkey".into(),
        count: 2,
    }));

    let mut bad_latency = sample_passing_report();
    bad_latency.cases[0].p50_ms = f64::NAN;
    bad_latency.median_step_ms = -1.0;
    let err = evaluate_release_gates(&bad_latency).expect_err("invalid latency must fail gate");
    assert!(err
        .iter()
        .any(|v| matches!(v, GateViolation::InvalidCaseLatency { .. })));
    assert!(err
        .iter()
        .any(|v| matches!(v, GateViolation::InvalidReportLatency { .. })));

    let empty = MacosBenchReport::from_cases("2026-11-29", "sha", "unit", Vec::new(), 0);
    let err = evaluate_release_gates(&empty).expect_err("empty report must fail gate");
    assert!(err.contains(&GateViolation::EmptyCases));
}

#[test]
fn median_and_modifier_bit_helpers_are_deterministic() {
    assert_eq!(median_ms(&[]), None);
    assert_eq!(median_ms(&[-0.1]), None);
    assert_eq!(median_ms(&[f64::NAN, 12.0]), None);
    assert_eq!(median_ms(&[f64::INFINITY, 12.0]), None);
    assert_eq!(median_ms(&[18.0]), Some(18.0));
    assert_eq!(median_ms(&[90.0, 10.0, 45.0]), Some(45.0));
    assert_eq!(median_ms(&[80.0, 20.0, 40.0, 60.0]), Some(50.0));

    assert_eq!(count_held_modifier_bits(0), 0);
    assert_eq!(count_held_modifier_bits(CG_FLAG_COMMAND), 1);
    assert_eq!(
        count_held_modifier_bits(CG_FLAG_COMMAND | CG_FLAG_SHIFT | CG_FLAG_CONTROL),
        3
    );
    assert_eq!(
        count_held_modifier_bits(
            CG_FLAG_SHIFT | CG_FLAG_CONTROL | CG_FLAG_ALTERNATE | CG_FLAG_COMMAND
        ),
        4
    );
}

#[test]
fn core_step_pacing_security_prompt_and_overlay_exclusion_contracts_hold() {
    // 1. Step-pacing contract: batched steps cap glide and window-watch waits
    // strictly below direct step waits.
    let direct_glide = Duration::from_millis(450);
    let direct_watch = Duration::from_millis(350);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("build current-thread runtime");
    let (single_glide, single_watch) = rt.block_on(scope(StepPacing::Single, async {
        (glide_wait_limit(direct_glide), report_window(direct_watch))
    }));
    let (batched_glide, batched_watch) = rt.block_on(scope(StepPacing::Batched, async {
        (glide_wait_limit(direct_glide), report_window(direct_watch))
    }));
    assert_eq!(single_glide, direct_glide);
    assert_eq!(single_watch, direct_watch);
    assert_eq!(batched_glide, BATCH_GLIDE_WAIT);
    assert_eq!(batched_watch, BATCH_REPORT_WINDOW);
    assert!(batched_glide < single_glide);
    assert!(batched_watch < single_watch);

    // 2. macOS security prompt classifier must recognize every system auth/TCC
    // owner with zero false negatives and never flag ordinary apps.
    let mut security_false_negatives = 0u32;
    for (bundle, process) in [
        ("com.apple.SecurityAgent", "SecurityAgent"),
        ("com.apple.LocalAuthentication.UIAgent", "coreautha"),
        (
            "com.apple.LocalAuthenticationRemoteService",
            "LocalAuthenticationRemoteService",
        ),
        (
            "com.apple.accessibility.universalAccessAuthWarn",
            "universalAccessAuthWarn",
        ),
        ("com.apple.coreservices.uiagent", "CoreServicesUIAgent"),
        ("com.apple.CoreLocationAgent", "CoreLocationAgent"),
    ] {
        if macos_prompt_owner(Some(bundle), Some(process)) != PromptOwner::Always {
            security_false_negatives += 1;
        }
    }
    assert_eq!(security_false_negatives, 0);
    assert_eq!(
        macos_prompt_owner(Some(TEXTEDIT_BUNDLE), Some("TextEdit")),
        PromptOwner::None
    );

    // 3. Overlay capture-exclusion contract: clean exclusion reports `Excluded`,
    // residual pixels report `NotExcluded`, and restore always runs once.
    struct MockExcluder {
        restored: std::sync::atomic::AtomicUsize,
    }
    impl OverlayCaptureExcluder for MockExcluder {
        type Hidden = u32;

        fn exclude(&self) -> ExclusionStart<Self::Hidden> {
            ExclusionStart::Excluded {
                method: "sck-window-filter",
                hidden: 77,
            }
        }

        fn restore(&self, hidden: Self::Hidden) {
            assert_eq!(hidden, 77);
            self.restored.fetch_add(1, Ordering::SeqCst);
        }
    }

    let excluder = MockExcluder {
        restored: std::sync::atomic::AtomicUsize::new(0),
    };
    let (pixels, clean_meta) = capture_excluding_overlays(&excluder, |hidden| {
        assert_eq!(hidden, Some(&77));
        Ok::<_, ()>((vec![0u8; 4], ResidualCheck::Clean))
    })
    .expect("clean capture");
    assert_eq!(pixels.len(), 4);
    assert_eq!(clean_meta.status, AgentOverlayCaptureStatus::Excluded);
    assert_eq!(excluder.restored.load(Ordering::SeqCst), 1);

    let (_, residual_meta) = capture_excluding_overlays(&excluder, |_| {
        Ok::<_, ()>((
            vec![0u8; 4],
            ResidualCheck::Residual {
                reason: "overlay visible in fallback".into(),
            },
        ))
    })
    .expect("residual capture");
    assert_eq!(residual_meta.status, AgentOverlayCaptureStatus::NotExcluded);
    assert_eq!(excluder.restored.load(Ordering::SeqCst), 2);
}

// ── Live-GUI FG+BG benchmark harness (macOS desktop + TCC required) ──────────

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

fn runtime_utc_date() -> String {
    if let Ok(explicit) = std::env::var("CUA_MACOS_BENCH_AS_OF") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    let output = Command::new("date").args(["-u", "+%Y-%m-%d"]).output();
    match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        _ => "unknown".to_owned(),
    }
}

fn runtime_git_sha() -> String {
    if let Ok(sha) = std::env::var("GITHUB_SHA") {
        let trimmed = sha.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    let output = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output();
    match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        _ => "local-dev".to_owned(),
    }
}

fn sw_vers_string() -> String {
    let output = Command::new("sw_vers").arg("-productVersion").output();
    match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        _ => "unknown".to_owned(),
    }
}

fn lsappinfo(args: &[&str]) -> Option<String> {
    let output = Command::new("lsappinfo").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn parse_pid(info: &str) -> Option<i64> {
    let (_, rest) = info.split_once("pid")?;
    let digits: String = rest
        .trim_start_matches(|c: char| c == '"' || c == '=' || c.is_whitespace())
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

fn front_pid() -> Option<i64> {
    let asn = lsappinfo(&["front"])?;
    let info = lsappinfo(&["info", "-only", "pid", &asn])?;
    parse_pid(&info)
}

fn osascript(script: &str) -> String {
    let output = Command::new("osascript")
        .args(["-e", script])
        .output()
        .expect("run osascript");
    assert!(
        output.status.success(),
        "osascript failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn frontmost_bundle_id() -> String {
    osascript(
        r#"tell application "System Events" to bundle identifier of first application process whose frontmost is true"#,
    )
}

fn ensure_frontmost(bundle_id: &str) {
    const FRONT_SETTLE: Duration = Duration::from_millis(800);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut stable_since: Option<Instant> = None;
    while Instant::now() < deadline {
        if frontmost_bundle_id() == bundle_id {
            let since = *stable_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= FRONT_SETTLE {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        } else {
            stable_since = None;
            osascript(&format!(r#"tell application id "{bundle_id}" to activate"#));
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    panic!(
        "could not settle {bundle_id} in front; frontmost is {}",
        frontmost_bundle_id()
    );
}

fn wait_for_frontmost(bundle_id: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if frontmost_bundle_id() == bundle_id {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Continuously monitors `front_pid()` on a background thread while a BG action
/// executes, counting any transient or post-action deviation from `expected_pid`.
struct FrontFocusWatcher {
    stop: Arc<AtomicBool>,
    steals: Arc<AtomicU32>,
    expected_pid: i64,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl FrontFocusWatcher {
    fn start(expected_pid: i64) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let steals = Arc::new(AtomicU32::new(0));
        let stop_bg = Arc::clone(&stop);
        let steals_bg = Arc::clone(&steals);
        let handle = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                if front_pid() != Some(expected_pid) {
                    steals_bg.fetch_add(1, Ordering::Relaxed);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        Self {
            stop,
            steals,
            expected_pid,
            handle: Some(handle),
        }
    }

    fn finish(mut self) -> u32 {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            if handle.join().is_err() {
                self.steals.fetch_add(1, Ordering::Relaxed);
            }
        }
        let mut count = self.steals.load(Ordering::Relaxed);
        if front_pid() != Some(self.expected_pid) {
            count += 1;
        }
        count
    }
}

impl Drop for FrontFocusWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct LiveTextEditDoc {
    pid: i64,
    window_id: u64,
    element_token: String,
}

fn launch_textedit_document(driver: &mut McpDriver) -> LiveTextEditDoc {
    let launch = driver.call(
        "launch_app",
        serde_json::json!({ "bundle_id": TEXTEDIT_BUNDLE }),
    );
    assert!(
        !launch.is_error(),
        "could not launch TextEdit: {}",
        launch.text()
    );
    let pid = launch.structured()["pid"].as_i64().expect("TextEdit pid");
    let mut windows = launch.structured()["windows"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        windows.sort_by_key(|w| !w["is_on_screen"].as_bool().unwrap_or(false));
        let editor = windows
            .iter()
            .filter_map(|w| w["window_id"].as_u64())
            .find_map(|window_id| {
                let state = driver.call(
                    "get_window_state",
                    serde_json::json!({
                        "pid": pid,
                        "window_id": window_id,
                        "capture_mode": "ax"
                    }),
                );
                state.structured()["elements"]
                    .as_array()
                    .and_then(|elements| {
                        elements
                            .iter()
                            .find(|el| el["role"] == "AXTextArea")
                            .and_then(|el| el["element_token"].as_str())
                    })
                    .map(|token| (window_id, token.to_owned()))
            });
        if let Some((window_id, element_token)) = editor {
            return LiveTextEditDoc {
                pid,
                window_id,
                element_token,
            };
        }
        assert!(
            Instant::now() < deadline,
            "TextEdit opened no window containing an AXTextArea: {windows:?}"
        );
        std::thread::sleep(Duration::from_millis(250));
        let listed = driver.call("list_windows", serde_json::json!({ "pid": pid }));
        windows = listed.structured()["windows"]
            .as_array()
            .cloned()
            .unwrap_or_default();
    }
}

/// Poll `get_window_state` until `accept(value)` holds or `timeout` expires,
/// always refreshing `doc.element_token` whenever an `AXTextArea` is observed
/// so subsequent steps never inherit a retired snapshot token.
fn wait_for_editor_state(
    driver: &mut McpDriver,
    doc: &mut LiveTextEditDoc,
    timeout: Duration,
    accept: impl Fn(&str) -> bool,
) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    let mut last_value: Option<String> = None;
    loop {
        let state = driver.call(
            "get_window_state",
            serde_json::json!({
                "pid": doc.pid,
                "window_id": doc.window_id,
                "capture_mode": "ax"
            }),
        );
        if let Some(el) = state.structured()["elements"]
            .as_array()
            .and_then(|els| els.iter().find(|el| el["role"] == "AXTextArea"))
        {
            if let Some(token) = el["element_token"].as_str() {
                doc.element_token = token.to_owned();
            }
            let value = el["value"].as_str().unwrap_or_default().to_owned();
            if accept(&value) {
                return Ok(value);
            }
            last_value = Some(value);
        }
        if Instant::now() >= deadline {
            return Err(match last_value {
                Some(v) => format!("AXTextArea did not satisfy predicate; last value={v:?}"),
                None => format!(
                    "could not observe AXTextArea within {timeout:?}: {}",
                    state.text()
                ),
            });
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

fn live_stuck_modifier_count() -> u32 {
    // SAFETY: `CGEventSourceFlagsState` is a read-only CoreGraphics query.
    let flags = unsafe { CGEventSourceFlagsState(CG_EVENT_SOURCE_COMBINED_SESSION_STATE) };
    count_held_modifier_bits(flags)
}

#[test]
#[ignore = "requires an unlocked macOS desktop and a TCC-authorized driver; runs live FG+BG benchmark"]
fn live_macos_fg_bg_benchmark_meets_release_gates() {
    let bg_iters = env_usize("CUA_MACOS_BENCH_BG_ITERS", 5);
    let fg_iters = env_usize("CUA_MACOS_BENCH_FG_ITERS", 3);

    let mut driver = McpDriver::spawn_macos_daemon_proxy_named("macos-fg-bg-bench")
        .expect("start installed macOS daemon proxy");
    let mut doc = launch_textedit_document(&mut driver);

    let mut cases = Vec::new();
    let run_nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock after epoch")
        .as_millis();

    // ── BG lane: non-intrusive TextEdit AX writes while Finder holds front ───
    for i in 0..bg_iters {
        ensure_frontmost(FINDER_BUNDLE);
        let finder_pid = front_pid().expect("Finder frontmost pid");
        let marker = format!("bg_{run_nonce}_{i}");

        let watcher = FrontFocusWatcher::start(finder_pid);
        let started = Instant::now();
        let resp = driver.call(
            "type_text",
            serde_json::json!({
                "pid": doc.pid,
                "window_id": doc.window_id,
                "element_token": doc.element_token,
                "text": marker,
                "delivery_mode": "background"
            }),
        );
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let focus_steals = watcher.finish();
        let stuck_modifiers = live_stuck_modifier_count();

        let (passed, notes) = if resp.is_error() {
            (false, format!("type_text error: {}", resp.text()))
        } else if focus_steals != 0 {
            (
                false,
                format!("background type_text stole focus from Finder ({focus_steals} samples)"),
            )
        } else {
            match wait_for_editor_state(&mut driver, &mut doc, Duration::from_secs(5), |v| {
                v.contains(&marker)
            }) {
                Ok(_) => (true, "ax background write confirmed".to_owned()),
                Err(err) => (false, err),
            }
        };
        cases.push(BenchCaseResult {
            id: format!("BG-{:02}-textedit-ax-write", i + 1),
            lane: "bg".into(),
            passed,
            focus_steals,
            stuck_modifiers,
            p50_ms: elapsed_ms,
            notes,
        });
    }

    // ── FG lane: seed text -> foreground cmd+a -> replace -> verify hand-back ─
    for i in 0..fg_iters {
        let seed = format!("fg_seed_{run_nonce}_{i}");
        let replacement = format!("fg_repl_{run_nonce}_{i}");

        // Explicitly seed non-empty text so cmd+a selection replacement is proven
        // rather than trivially passing against an empty editor.
        let seeded = driver.call(
            "type_text",
            serde_json::json!({
                "pid": doc.pid,
                "window_id": doc.window_id,
                "element_token": doc.element_token,
                "text": seed,
                "delivery_mode": "background"
            }),
        );
        let seed_ok = !seeded.is_error()
            && wait_for_editor_state(&mut driver, &mut doc, Duration::from_secs(5), |v| {
                v.contains(&seed)
            })
            .is_ok();

        ensure_frontmost(FINDER_BUNDLE);
        let started = Instant::now();
        let hotkey = driver.call(
            "hotkey",
            serde_json::json!({
                "pid": doc.pid,
                "window_id": doc.window_id,
                "keys": ["cmd", "a"],
                "delivery_mode": "foreground"
            }),
        );
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let finder_restored = wait_for_frontmost(FINDER_BUNDLE, Duration::from_secs(3));
        let stuck_modifiers = live_stuck_modifier_count();

        let (passed, notes) = if !seed_ok {
            (
                false,
                format!("failed to seed marker {seed:?} before FG hotkey"),
            )
        } else if hotkey.is_error() {
            (false, format!("hotkey error: {}", hotkey.text()))
        } else if !finder_restored {
            (
                false,
                format!(
                    "Finder did not recover front; front={}",
                    frontmost_bundle_id()
                ),
            )
        } else {
            let typed = driver.call(
                "type_text",
                serde_json::json!({
                    "pid": doc.pid,
                    "window_id": doc.window_id,
                    "element_token": doc.element_token,
                    "text": replacement,
                    "delivery_mode": "background"
                }),
            );
            if typed.is_error() {
                (
                    false,
                    format!("replacement type_text error: {}", typed.text()),
                )
            } else {
                match wait_for_editor_state(&mut driver, &mut doc, Duration::from_secs(5), |v| {
                    v.contains(&replacement) && !v.contains(&seed)
                }) {
                    Ok(_) => (
                        true,
                        "foreground hotkey replaced seeded text + Finder hand-back verified"
                            .to_owned(),
                    ),
                    Err(err) => (false, err),
                }
            }
        };

        cases.push(BenchCaseResult {
            id: format!("FG-{:02}-textedit-hotkey-handback", i + 1),
            lane: "fg".into(),
            passed,
            focus_steals: u32::from(!finder_restored),
            stuck_modifiers,
            p50_ms: elapsed_ms,
            notes,
        });
    }

    // ── Security lane: verify macOS security-prompt owner classification ─────
    let sec_started = Instant::now();
    let mut security_false_negatives = 0u32;
    for (bundle, process) in [
        ("com.apple.SecurityAgent", "SecurityAgent"),
        ("com.apple.LocalAuthentication.UIAgent", "coreautha"),
        (
            "com.apple.LocalAuthenticationRemoteService",
            "LocalAuthenticationRemoteService",
        ),
    ] {
        if macos_prompt_owner(Some(bundle), Some(process)) != PromptOwner::Always {
            security_false_negatives += 1;
        }
    }
    cases.push(BenchCaseResult {
        id: "SEC-01-macos-prompt-owners".into(),
        lane: "security".into(),
        passed: security_false_negatives == 0,
        focus_steals: 0,
        stuck_modifiers: live_stuck_modifier_count(),
        p50_ms: sec_started.elapsed().as_secs_f64() * 1000.0,
        notes: "SecurityAgent + LocalAuthentication owner guard check".into(),
    });

    let report = MacosBenchReport::from_cases(
        runtime_utc_date(),
        runtime_git_sha(),
        sw_vers_string(),
        cases,
        security_false_negatives,
    );
    let json = serde_json::to_string_pretty(&report).expect("serialize live MacosBenchReport");
    println!("{json}");
    if let Ok(path) = std::env::var("CUA_MACOS_BENCH_REPORT_PATH") {
        std::fs::write(&path, &json).expect("write CUA_MACOS_BENCH_REPORT_PATH");
    }

    assert_release_gates(&report);
}
