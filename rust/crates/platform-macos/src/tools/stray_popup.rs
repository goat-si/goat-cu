//! Close popup menus the agent left open in a background app.
//!
//! A pointer or key action aimed at a background app can open a popup menu
//! there (a dropdown, a context menu). The menu window sits at the popup
//! layer above every app, and menu tracking takes the keyboard, so a menu
//! left behind covers and steals input from whatever the person is doing.
//!
//! Only a menu that appeared during a successful action is the agent's; a
//! menu that was already open, or one left after a refused or failed call,
//! belongs to someone else and is never recorded.
//!
//! The menu is the agent's for as long as the agent keeps working in that
//! app: the next action there may pick an item from it. It becomes stray when
//! the agent's next pointer or key action targets another app. Then, if the
//! menu is still open and its app is still in the background, it is closed
//! with `AXCancel`. When the person brought that app to the front, the menu is
//! theirs now and is left alone.

use std::sync::Mutex;

use async_trait::async_trait;
use cua_driver_core::protocol::ToolResult;
use cua_driver_core::tool::{ProtectedResourceOwnership, Tool, ToolDef};
use serde_json::Value;

/// The window layer of popup menus.
const POPUP_MENU_LAYER: i32 = 101;

/// Popup menu windows of one app, left open by the agent's last action there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpenPopups {
    pub pid: i32,
    pub window_ids: Vec<u32>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StrayDecision {
    /// Leave the record as it is.
    Keep,
    /// Close these menus and drop the record.
    Close(OpenPopups),
    /// Drop the record without touching anything.
    Forget,
}

/// What to do with the recorded menus before an action aimed at
/// `next_target`. `frontmost` is the front app now (`None` when unreadable)
/// and `still_open` the popup windows the recorded app has on screen now.
pub(crate) fn stray_popup_decision(
    recorded: Option<&OpenPopups>,
    next_target: Option<i32>,
    frontmost: Option<i32>,
    still_open: &[u32],
) -> StrayDecision {
    let Some(recorded) = recorded else {
        return StrayDecision::Keep;
    };
    // The agent keeps working in that app and may use the menu.
    if next_target == Some(recorded.pid) {
        return StrayDecision::Keep;
    }
    match frontmost {
        // The person switched to the app; its menu is theirs.
        Some(front) if front == recorded.pid => return StrayDecision::Forget,
        Some(_) => {}
        // Without the front app the menu may be the person's: try again later.
        None => return StrayDecision::Keep,
    }
    // A popup of that app the agent did not record may be the person's, and
    // AXCancel reaches every menu of the app: close nothing.
    if still_open
        .iter()
        .any(|id| !recorded.window_ids.contains(id))
    {
        return StrayDecision::Forget;
    }
    let open: Vec<u32> = recorded
        .window_ids
        .iter()
        .copied()
        .filter(|id| still_open.contains(id))
        .collect();
    if open.is_empty() {
        StrayDecision::Forget
    } else {
        StrayDecision::Close(OpenPopups {
            pid: recorded.pid,
            window_ids: open,
        })
    }
}

/// The record after a successful action aimed at `pid` while it is in the
/// background: menus recorded for it earlier that are still open, plus menus
/// that appeared during the action. `before` is `None` when the windows were
/// not read before the action; then nothing new is claimed.
pub(crate) fn record_after_action(
    previous: Option<&OpenPopups>,
    pid: i32,
    before: Option<&[u32]>,
    after: &[u32],
) -> Option<OpenPopups> {
    let mut window_ids: Vec<u32> = previous
        .filter(|previous| previous.pid == pid)
        .map(|previous| {
            previous
                .window_ids
                .iter()
                .copied()
                .filter(|id| after.contains(id))
                .collect()
        })
        .unwrap_or_default();
    if let Some(before) = before {
        for &id in after {
            if !before.contains(&id) && !window_ids.contains(&id) {
                window_ids.push(id);
            }
        }
    }
    (!window_ids.is_empty()).then_some(OpenPopups { pid, window_ids })
}

static RECORD: Mutex<Option<OpenPopups>> = Mutex::new(None);

fn record() -> std::sync::MutexGuard<'static, Option<OpenPopups>> {
    RECORD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// On-screen popup menu windows owned by `pid`.
fn popup_window_ids(pid: i32) -> Vec<u32> {
    crate::windows::on_screen_windows_any_layer()
        .into_iter()
        .filter(|window| window.pid == pid && window.layer == POPUP_MENU_LAYER)
        .map(|window| window.window_id)
        .collect()
}

/// Bounded AX IPC timeout for closing stray menus so a hung background app
/// cannot block input dispatch for macOS's default 6-second AX timeout.
const CANCEL_MENU_AX_TIMEOUT_SECS: f32 = 0.5;

/// Send `AXCancel` to each open menu that is a direct child of `pid`'s
/// application element. Returns how many menus accepted it.
fn cancel_app_menus(pid: i32) -> usize {
    use crate::ax::bindings::{
        copy_children_checked, copy_string_attr, perform_action, AXUIElementCreateApplication,
        AXUIElementSetMessagingTimeout,
    };
    use core_foundation::base::{CFRelease, CFTypeRef};
    // SAFETY: every element created or copied here is released before return.
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return 0;
        }
        AXUIElementSetMessagingTimeout(app, CANCEL_MENU_AX_TIMEOUT_SECS);
        let mut cancelled = 0;
        for child in copy_children_checked(app).unwrap_or_default() {
            AXUIElementSetMessagingTimeout(child, CANCEL_MENU_AX_TIMEOUT_SECS);
            if copy_string_attr(child, "AXRole").as_deref() == Some("AXMenu")
                && perform_action(child, "AXCancel") == 0
            {
                cancelled += 1;
            }
            CFRelease(child as CFTypeRef);
        }
        CFRelease(app as CFTypeRef);
        cancelled
    }
}

/// Before an action aimed at `target`: close the menus the previous action
/// left open in another background app.
fn sweep_before(target: Option<i32>) {
    let Some(recorded) = record().clone() else {
        return;
    };
    if target == Some(recorded.pid) {
        return;
    }
    let frontmost = crate::apps::frontmost_pid();
    let still_open = popup_window_ids(recorded.pid);
    let decision = stray_popup_decision(Some(&recorded), target, frontmost, &still_open);
    let mut slot = record();
    // Another action may have replaced the record while windows were read.
    if slot.as_ref() != Some(&recorded) {
        return;
    }
    match decision {
        StrayDecision::Keep => {}
        StrayDecision::Forget => *slot = None,
        StrayDecision::Close(popups) => {
            *slot = None;
            drop(slot);
            // The person may have switched to the app since it was read.
            if crate::apps::frontmost_pid() == Some(popups.pid) {
                return;
            }
            let cancelled = cancel_app_menus(popups.pid);
            tracing::debug!(
                pid = popups.pid,
                windows = ?popups.window_ids,
                cancelled,
                "closed popup menus left open in a background app"
            );
        }
    }
}

/// Before an action aimed at `pid`: the popup menus it already has open while
/// it is in the background. `None` when it is frontmost (nothing is read).
fn popups_before(pid: i32) -> Option<Vec<u32>> {
    (crate::apps::frontmost_pid() != Some(pid)).then(|| popup_window_ids(pid))
}

/// After a successful action aimed at `pid`: update the record with
/// [`record_after_action`]. `before` is what [`popups_before`] read.
fn record_after(pid: i32, before: Option<Vec<u32>>) {
    if crate::apps::frontmost_pid() == Some(pid) {
        *record() = None;
        return;
    }
    let after = popup_window_ids(pid);
    let mut slot = record();
    *slot = record_after_action(slot.as_ref(), pid, before.as_deref(), &after);
}

/// Runs the stray-menu sweep around a pid-targeted pointer or key tool.
pub(crate) struct StrayPopupSweep {
    inner: Box<dyn Tool>,
}

impl StrayPopupSweep {
    pub(crate) fn new(inner: Box<dyn Tool>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl Tool for StrayPopupSweep {
    fn def(&self) -> &ToolDef {
        self.inner.def()
    }

    fn has_independent_input_lane(&self, args: &Value) -> bool {
        self.inner.has_independent_input_lane(args)
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> ProtectedResourceOwnership {
        self.inner
            .protected_resource_ownership(adapter_id, args)
            .await
    }

    async fn protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, cua_driver_core::tool::ProtectedResourceScopeError> {
        self.inner.protected_resource_scope(adapter_id, args).await
    }

    async fn validate_protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
        approved_scope: &Value,
    ) -> Result<(), cua_driver_core::tool::ProtectedResourceScopeError> {
        self.inner
            .validate_protected_resource_scope(adapter_id, args, approved_scope)
            .await
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let target = args
            .get("pid")
            .and_then(Value::as_i64)
            .and_then(|pid| i32::try_from(pid).ok());
        if record().is_some() {
            let _ = crate::goat::action_latency::spawn_blocking(move || sweep_before(target)).await;
        }
        let before = match target {
            Some(pid) => crate::goat::action_latency::spawn_blocking(move || {
                crate::input::held_journal::sweep_if_pending();
                popups_before(pid)
            })
            .await
            .ok()
            .flatten(),
            None => {
                let _ = crate::goat::action_latency::spawn_blocking(
                    crate::input::held_journal::sweep_if_pending,
                )
                .await;
                None
            }
        };
        let result = self.inner.invoke(args).await;
        // A refused or failed call opened nothing the agent can claim.
        if let (Some(pid), false) = (target, result.is_error == Some(true)) {
            let _ = crate::goat::action_latency::spawn_blocking(move || record_after(pid, before))
                .await;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn left_open(pid: i32, ids: &[u32]) -> OpenPopups {
        OpenPopups {
            pid,
            window_ids: ids.to_vec(),
        }
    }

    #[test]
    fn a_menu_stays_while_the_agent_works_in_its_app() {
        let recorded = left_open(10, &[5]);
        assert_eq!(
            stray_popup_decision(Some(&recorded), Some(10), Some(99), &[5]),
            StrayDecision::Keep
        );
    }

    #[test]
    fn a_menu_left_in_a_background_app_closes_when_the_agent_moves_on() {
        let recorded = left_open(10, &[5, 6]);
        assert_eq!(
            stray_popup_decision(Some(&recorded), Some(20), Some(99), &[6]),
            StrayDecision::Close(left_open(10, &[6]))
        );
        // A desktop action without a pid moves on too.
        assert_eq!(
            stray_popup_decision(Some(&recorded), None, Some(99), &[5]),
            StrayDecision::Close(left_open(10, &[5]))
        );
    }

    #[test]
    fn a_menu_in_an_app_the_person_brought_forward_is_left_alone() {
        let recorded = left_open(10, &[5]);
        assert_eq!(
            stray_popup_decision(Some(&recorded), Some(20), Some(10), &[5]),
            StrayDecision::Forget
        );
    }

    #[test]
    fn closed_menus_and_unreadable_front_apps_close_nothing() {
        let recorded = left_open(10, &[5]);
        assert_eq!(
            stray_popup_decision(Some(&recorded), Some(20), Some(99), &[]),
            StrayDecision::Forget
        );
        assert_eq!(
            stray_popup_decision(Some(&recorded), Some(20), None, &[5]),
            StrayDecision::Keep
        );
        assert_eq!(
            stray_popup_decision(None, Some(20), Some(99), &[5]),
            StrayDecision::Keep
        );
    }

    /// A menu that was open before the action is not the agent's, and one the
    /// agent opened stays recorded while it keeps working in that app.
    #[test]
    fn only_menus_that_appeared_during_the_action_are_recorded() {
        assert_eq!(
            record_after_action(None, 10, Some(&[5]), &[5, 6]),
            Some(left_open(10, &[6]))
        );
        assert_eq!(record_after_action(None, 10, Some(&[5]), &[5]), None);
        // Windows not read before the action: nothing new is claimed.
        assert_eq!(record_after_action(None, 10, None, &[7]), None);
        // A later action in the same app keeps the agent's menu still open.
        let earlier = left_open(10, &[6]);
        assert_eq!(
            record_after_action(Some(&earlier), 10, Some(&[6]), &[6]),
            Some(left_open(10, &[6]))
        );
        assert_eq!(
            record_after_action(Some(&earlier), 10, Some(&[6]), &[6, 8]),
            Some(left_open(10, &[6, 8]))
        );
        // Closed since, or recorded for another app: dropped.
        assert_eq!(
            record_after_action(Some(&earlier), 10, Some(&[]), &[]),
            None
        );
        assert_eq!(
            record_after_action(Some(&earlier), 20, Some(&[]), &[]),
            None
        );
    }

    /// AXCancel reaches every menu of an app, so a menu the agent did not
    /// open keeps the whole app untouched.
    #[test]
    fn an_unrecorded_menu_in_the_app_closes_nothing() {
        let recorded = left_open(10, &[5]);
        assert_eq!(
            stray_popup_decision(Some(&recorded), Some(20), Some(99), &[5, 9]),
            StrayDecision::Forget
        );
    }
}
