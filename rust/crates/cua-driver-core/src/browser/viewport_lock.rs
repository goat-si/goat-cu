// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! RAII background viewport lock and lifecycle wake registry for driver-owned
//! browser tabs.
//!
//! Strict ownership gate: `Page.setWebLifecycleState("active")` and
//! `Emulation.setDeviceMetricsOverride(1440, 900, 1, false)` run **only** on
//! [`EndpointAccessClass::DriverOwned`] tabs when the viewport is smaller than
//! `960x540` or the tab is not yet rendered. They never run on
//! [`EndpointAccessClass::ExistingProfileApproved`] or
//! [`EndpointAccessClass::EmbeddedApplication`] targets. Every acquired lock
//! unconditionally sends `Emulation.clearDeviceMetricsOverride` on session end,
//! target detach, or registry drop.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;

use super::cdp_ws::CdpConnection;
use super::types::EndpointAccessClass;

pub(crate) const DEFAULT_BG_VIEWPORT_WIDTH: u32 = 1_440;
pub(crate) const DEFAULT_BG_VIEWPORT_HEIGHT: u32 = 900;
pub(crate) const MIN_BG_VIEWPORT_WIDTH: f64 = 960.0;
pub(crate) const MIN_BG_VIEWPORT_HEIGHT: f64 = 540.0;

const CLEAR_OVERRIDE_TIMEOUT: Duration = Duration::from_millis(500);

/// Returns `true` when the tab's viewport is below the `960x540` floor,
/// missing/non-finite, or Chrome has not rendered the background tab.
pub(crate) fn viewport_needs_stabilization(
    viewport_width: Option<f64>,
    viewport_height: Option<f64>,
    not_rendered: bool,
) -> bool {
    if not_rendered {
        return true;
    }
    let width_small = viewport_width
        .is_none_or(|width| !width.is_finite() || width < MIN_BG_VIEWPORT_WIDTH);
    let height_small = viewport_height
        .is_none_or(|height| !height.is_finite() || height < MIN_BG_VIEWPORT_HEIGHT);
    width_small || height_small
}

#[derive(Clone)]
struct ViewportLockEntry {
    conn: Arc<CdpConnection>,
    cdp_session: String,
}

#[derive(Default)]
pub(crate) struct ViewportLockRegistry {
    /// session_id -> (cdp_target_id -> lock entry)
    locks: Mutex<HashMap<String, HashMap<String, ViewportLockEntry>>>,
}

impl ViewportLockRegistry {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Stabilizes a driver-owned background tab when its viewport is below
    /// `960x540` or `not_rendered`. Returns `true` when stabilization was
    /// applied on this call, `false` otherwise (including unconditionally
    /// `false` with zero CDP traffic for non-driver-owned access classes).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn stabilize_if_driver_owned(
        &self,
        session: &str,
        access_class: EndpointAccessClass,
        conn: &Arc<CdpConnection>,
        cdp_session: &str,
        cdp_target_id: &str,
        viewport_width: Option<f64>,
        viewport_height: Option<f64>,
        not_rendered: bool,
    ) -> bool {
        if access_class != EndpointAccessClass::DriverOwned {
            return false;
        }
        if !viewport_needs_stabilization(viewport_width, viewport_height, not_rendered) {
            return false;
        }

        // Best-effort lifecycle wake: older/mock endpoints may not implement this method.
        let _ = conn
            .call(
                Some(cdp_session),
                "Page.setWebLifecycleState",
                json!({ "state": "active" }),
            )
            .await;

        let override_result = conn
            .call(
                Some(cdp_session),
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": DEFAULT_BG_VIEWPORT_WIDTH,
                    "height": DEFAULT_BG_VIEWPORT_HEIGHT,
                    "deviceScaleFactor": 1,
                    "mobile": false,
                }),
            )
            .await;
        if override_result.is_err() {
            return false;
        }

        self.locks
            .lock()
            .unwrap()
            .entry(session.to_owned())
            .or_default()
            .insert(
                cdp_target_id.to_owned(),
                ViewportLockEntry {
                    conn: Arc::clone(conn),
                    cdp_session: cdp_session.to_owned(),
                },
            );
        true
    }

    pub(crate) fn is_locked(&self, session: &str, cdp_target_id: &str) -> bool {
        self.locks
            .lock()
            .unwrap()
            .get(session)
            .is_some_and(|targets| targets.contains_key(cdp_target_id))
    }

    /// Release one acquired target lock and clear its device metrics override.
    /// Sends zero CDP commands if no lock was held for `(session, cdp_target_id)`.
    #[allow(dead_code)]
    pub(crate) async fn release_target(&self, session: &str, cdp_target_id: &str) {
        let entry = {
            let mut guard = self.locks.lock().unwrap();
            let removed = guard
                .get_mut(session)
                .and_then(|targets| targets.remove(cdp_target_id));
            if guard
                .get(session)
                .is_some_and(HashMap::is_empty)
            {
                guard.remove(session);
            }
            removed
        };
        if let Some(entry) = entry {
            clear_entry_override(entry).await;
        }
    }

    /// Synchronously detach and clear every acquired lock belonging to `session`
    /// (wired to the session-end hook). Sends zero CDP calls when `session` held
    /// no locks.
    pub(crate) fn release_session_sync(&self, session: &str) {
        let entries: Vec<ViewportLockEntry> = self
            .locks
            .lock()
            .unwrap()
            .remove(session)
            .map(|targets| targets.into_values().collect())
            .unwrap_or_default();
        if entries.is_empty() {
            return;
        }
        clear_entries_in_background(entries);
    }
}

impl Drop for ViewportLockRegistry {
    fn drop(&mut self) {
        let entries: Vec<ViewportLockEntry> = self
            .locks
            .get_mut()
            .ok()
            .map(|sessions| {
                sessions
                    .drain()
                    .flat_map(|(_, targets)| targets.into_values())
                    .collect()
            })
            .unwrap_or_default();
        if !entries.is_empty() {
            clear_entries_in_background(entries);
        }
    }
}

async fn clear_entry_override(entry: ViewportLockEntry) {
    let _ = entry
        .conn
        .call_with_timeout(
            Some(&entry.cdp_session),
            "Emulation.clearDeviceMetricsOverride",
            json!({}),
            CLEAR_OVERRIDE_TIMEOUT,
        )
        .await;
}

fn clear_entries_in_background(entries: Vec<ViewportLockEntry>) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            for entry in entries {
                clear_entry_override(entry).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stabilization_threshold_checks_960x540_floor_and_not_rendered() {
        assert!(!viewport_needs_stabilization(Some(1440.0), Some(900.0), false));
        assert!(!viewport_needs_stabilization(Some(960.0), Some(540.0), false));
        assert!(viewport_needs_stabilization(Some(959.0), Some(600.0), false));
        assert!(viewport_needs_stabilization(Some(1280.0), Some(539.0), false));
        assert!(viewport_needs_stabilization(Some(1440.0), Some(900.0), true));
        assert!(viewport_needs_stabilization(None, Some(900.0), false));
        assert!(viewport_needs_stabilization(Some(f64::NAN), Some(900.0), false));
    }
}
