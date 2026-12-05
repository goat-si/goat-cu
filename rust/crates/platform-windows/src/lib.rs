// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows platform backend for cua-driver-rs.
//!
//! Background automation on Windows via:
//! - UI Automation (UIA / MSAA) for accessibility tree walking
//! - PostMessage(WM_LBUTTONDOWN/WM_LBUTTONUP) for background mouse injection
//! - PostMessage(WM_CHAR / WM_KEYDOWN/UP) for keyboard events
//! - Win32 EnumWindows / CreateToolhelp32Snapshot for enumeration
//! - PrintWindow / GDI BitBlt for screenshots
//!
//! ## Provenance
//!
//! Derived in part from Interface-Agent (MIT) and trope-cua (MIT); see
//! THIRD_PARTY_NOTICES.md.

// Off Windows the crate still builds its stubs (so workspace-wide checks
// compile on every host) but the Win32 code is cfg'd out, which strands the
// shared helpers and parameters it uses. They are live on Windows, where these
// lints stay enforced.
#![cfg_attr(not(target_os = "windows"), allow(dead_code, unused_variables))]
// Tool helpers return `Result<_, ToolResult>`: the error arm is the finished
// tool reply (see the note in cua-driver-core), not a propagated error.
#![allow(clippy::result_large_err)]

use cua_driver_core::tool::ToolRegistry;

#[cfg(any(target_os = "windows", test))]
mod desktop_target;

pub mod diagnostics;
pub mod display_awake;
#[cfg(target_os = "windows")]
pub mod dpi;
pub mod health_report;
/// Text grounding from window pixels through the system text recognizer;
/// ranking and the stale-window guard are pure and build on every host.
pub mod ocr;
pub mod overlay;
pub mod recording_hooks;
pub mod terminal;
pub mod tools;

// Cross-platform: pure math for MOUSEEVENTF_VIRTUALDESK absolute-coord
// normalization. Lives outside the Windows-only `input` module so its
// unit tests run on any host (no Win32 runtime needed) — see issue #1979,
// where the multi-monitor normalization bug was diagnosable by pure math.
pub mod virtualdesk;

#[cfg(any(target_os = "windows", test))]
mod actionability;

#[cfg(any(target_os = "windows", test))]
mod keyboard_dispatch;

#[cfg(any(target_os = "windows", test))]
mod keycodes;

#[cfg(any(target_os = "windows", test))]
mod key_release;

// Cross-platform: pure math for packing `(x, y)` into the `LPARAM` payload
// every `WM_MOUSE*` / `WM_*BUTTON*` message carries. Lives outside the
// Windows-only `input` module for the same reason as `virtualdesk` — the
// receiver-side `GET_X_LPARAM` sign-extension contract is a pure-math
// property we want to pin with cross-platform unit tests (the #1979 audit
// pass that lives in this commit).
pub mod lparam;

#[cfg(target_os = "windows")]
mod basis_click;
#[cfg(target_os = "windows")]
mod basis_decision;

/// UIA / `WM_NCHITTEST` / `IDC_*` -> cursor shape tables for presence (pure,
/// every host).
pub mod pointer_shape_map;

#[cfg(target_os = "windows")]
pub mod pointer_shape;

/// Install the Windows presence pointer-shape backend (UIA hit-test,
/// `GetCursorInfo` readout, `SetCursorPos` warp) into
/// `cua_driver_core::pointer_shape`. Returns false off Windows or when a
/// backend was already installed.
pub fn install_pointer_shape_backend() -> bool {
    #[cfg(target_os = "windows")]
    {
        pointer_shape::install()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

#[cfg(any(target_os = "windows", test))]
mod process_instance;

#[cfg(any(target_os = "windows", test))]
mod window_state_core;

#[cfg(any(target_os = "windows", test))]
mod process_selection;

#[cfg(any(target_os = "windows", test))]
mod process_termination;

#[cfg(any(target_os = "windows", test))]
mod uia_mutation;

#[cfg(any(target_os = "windows", test))]
mod uia_root;

#[cfg(any(target_os = "windows", test))]
mod walk_completeness;

// Pure sibling visit priority for the budgeted UIA walk; tested on any host.
#[cfg(any(target_os = "windows", test))]
mod uia_sibling_priority;

#[cfg(any(target_os = "windows", test))]
mod value_append;

#[cfg(any(target_os = "windows", test))]
mod secure_field;

#[cfg(any(target_os = "windows", test))]
mod combo_privacy;

#[cfg(any(target_os = "windows", test))]
mod page_privacy;

// Pure restore rule for foreground input turns; runs its table test on any host.
#[cfg(any(target_os = "windows", test))]
mod typing_turn;
#[cfg(target_os = "windows")]
pub mod win32;

#[cfg(target_os = "windows")]
pub mod history;

#[cfg(target_os = "windows")]
pub mod browser_platform;

// Pure isolated-browser selection decision; cfg-independent so its unit
// tests run on any host.
#[cfg(any(target_os = "windows", test))]
mod browser_isolated_selection;

// Machine policy that forces extensions on an isolated browser; the key
// choice and policy assembly are cfg-independent so their unit tests run on
// any host.
#[cfg(any(target_os = "windows", test))]
mod browser_managed_policy;

// Pure path normalization and reparse-point resolution for the isolated
// browser installation check; cfg-independent so its unit tests run on any
// host.
#[cfg(any(target_os = "windows", test))]
mod browser_installation_path;

// Pure launch-token decision and command-line quoting for isolated browsers;
// cfg-independent so its unit tests run on any host.
#[cfg(any(target_os = "windows", test))]
mod browser_launch_token;

#[cfg(target_os = "windows")]
mod browser_standard_user;

// De-elevated `launch_app` for an elevated Driver (#3607).
#[cfg(target_os = "windows")]
pub mod standard_user_launch;

#[cfg(target_os = "windows")]
mod browser_consent_ui;
#[cfg(target_os = "windows")]
mod browser_setup_ui;

#[cfg(target_os = "windows")]
pub mod uia;

#[cfg(target_os = "windows")]
pub mod msaa;

#[cfg(target_os = "windows")]
pub mod input;
#[cfg(all(test, target_os = "windows"))]
mod w32_fixture_tests;
#[cfg(not(target_os = "windows"))]
pub mod input {
    pub mod delivery;
    pub mod guarded_dispatch;
    pub mod observed_drops;
    pub mod swallow_probe;
    #[cfg(test)]
    pub mod uipi;
}

#[cfg(all(test, not(target_os = "windows")))]
#[path = "input/escape_abort.rs"]
mod escape_abort;
#[cfg(all(test, not(target_os = "windows")))]
#[path = "input/held_journal.rs"]
mod held_journal;

// Typed refusals for input stopped before anything is sent, and the checks
// that produce them. The decisions are cfg-independent so their unit tests
// run on any host; the Win32 probes inside are Windows-only.
#[cfg(target_os = "windows")]
mod input_preflight;
#[cfg(any(target_os = "windows", test))]
pub mod input_refusal;
#[cfg(any(target_os = "windows", test))]
mod save_panel;
#[cfg(any(target_os = "windows", test))]
mod security_prompt;

#[cfg(any(target_os = "windows", test))]
pub mod capture;
mod capture_admission;
#[cfg(any(target_os = "windows", test))]
mod clipboard;

#[cfg(target_os = "windows")]
pub mod wgc;

// DXGI Desktop Duplication fast path for fullscreen flip-model Direct3D
// windows, whose content DWM does not keep up to date for PrintWindow.
#[cfg(target_os = "windows")]
mod dxgi_duplication;

#[cfg(target_os = "windows")]
pub mod launch_uwp;

pub fn register_tools() -> ToolRegistry {
    #[cfg(all(target_os = "windows", not(test)))]
    input::held_journal::startup();
    #[cfg(target_os = "windows")]
    display_awake::install();
    tools::build_registry(false)
}

/// `compat` is a legacy Claude Code compatibility flag with no current
/// tool-surface effect. It remains accepted for launch compatibility.
pub fn register_tools_with_cursor(cfg: cursor_overlay::CursorConfig, compat: bool) -> ToolRegistry {
    register_tools_with_cursor_and_provider(None, cfg, compat)
}

pub fn register_tools_with_cursor_and_provider(
    provider: Option<std::sync::Arc<dyn cua_driver_core::consent::ProtectedConsentProvider>>,
    cfg: cursor_overlay::CursorConfig,
    compat: bool,
) -> ToolRegistry {
    #[cfg(all(target_os = "windows", not(test)))]
    input::held_journal::startup();
    #[cfg(target_os = "windows")]
    display_awake::install();
    if cfg.enabled {
        overlay::init(cfg.clone());
        overlay::run_on_thread();
    }
    tools::build_registry_with_provider(compat, provider)
}

#[cfg(any(target_os = "windows", test))]
mod window_geometry;
