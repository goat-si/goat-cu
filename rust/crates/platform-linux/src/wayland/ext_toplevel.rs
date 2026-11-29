// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Generic staging `ext-foreign-toplevel-list-v1` window enumeration.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use wayland_client::{
    event_created_child, protocol::wl_registry, Connection, Dispatch, Proxy, QueueHandle,
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self as ext_handle, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{
        self as ext_list, ExtForeignToplevelListV1, EVT_TOPLEVEL_OPCODE,
    },
};

use crate::x11::WindowInfo;

/// Synthetic ext-toplevel IDs must survive the existing `window_id as u32`
/// element-token paths. Keep them in a high, nonzero u32 namespace and reserve
/// `u32::MAX` as an exhaustion sentinel rather than emitting it.
const EXT_ID_NAMESPACE_START: u32 = 0xF000_0000;
const EXT_ID_NAMESPACE_END: u32 = 0xFFFF_FFFE;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ToplevelRecord {
    identifier: String,
    title: String,
    app_id: String,
}

#[derive(Default)]
struct PendingRecord {
    identifier: Option<String>,
    title: Option<String>,
    app_id: Option<String>,
}

#[derive(Default)]
struct State {
    manager: Option<ExtForeignToplevelListV1>,
    pending: HashMap<u32, PendingRecord>,
    toplevels: HashMap<u32, ToplevelRecord>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if interface == ExtForeignToplevelListV1::interface().name {
                state.manager = Some(registry.bind::<ExtForeignToplevelListV1, _, _>(
                    name,
                    version.min(1),
                    qh,
                    (),
                ));
            }
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ExtForeignToplevelListV1,
        _: ext_list::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(State, ExtForeignToplevelListV1, [
        EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: ext_handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let protocol_id = handle.id().protocol_id();
        match event {
            ext_handle::Event::Title { title } => {
                state.pending.entry(protocol_id).or_default().title = Some(title);
            }
            ext_handle::Event::AppId { app_id } => {
                state.pending.entry(protocol_id).or_default().app_id = Some(app_id);
            }
            ext_handle::Event::Identifier { identifier } => {
                state.pending.entry(protocol_id).or_default().identifier = Some(identifier);
            }
            ext_handle::Event::Done => {
                let pending = state.pending.remove(&protocol_id).unwrap_or_default();
                let record = state.toplevels.entry(protocol_id).or_default();
                if let Some(identifier) = pending.identifier {
                    record.identifier = identifier;
                }
                if let Some(title) = pending.title {
                    record.title = title;
                }
                if let Some(app_id) = pending.app_id {
                    record.app_id = app_id;
                }
            }
            ext_handle::Event::Closed => {
                state.pending.remove(&protocol_id);
                state.toplevels.remove(&protocol_id);
                handle.destroy();
            }
            _ => {}
        }
    }
}

struct IdRegistry {
    by_identifier: HashMap<String, u32>,
    by_id: HashMap<u32, String>,
    next: Option<u32>,
}

impl Default for IdRegistry {
    fn default() -> Self {
        Self {
            by_identifier: HashMap::new(),
            by_id: HashMap::new(),
            next: Some(EXT_ID_NAMESPACE_START),
        }
    }
}

impl IdRegistry {
    fn id_for(&mut self, identifier: &str) -> anyhow::Result<u64> {
        if let Some(id) = self.by_identifier.get(identifier) {
            if self.by_id.get(id).is_some_and(|known| known == identifier) {
                return Ok(u64::from(*id));
            }
            anyhow::bail!("ext toplevel id registry collision for identifier {identifier:?}");
        }

        let mut id = self
            .next
            .ok_or_else(|| anyhow::anyhow!("ext toplevel numeric id space exhausted"))?;
        while self.by_id.contains_key(&id) {
            id = id
                .checked_add(1)
                .filter(|candidate| *candidate <= EXT_ID_NAMESPACE_END)
                .ok_or_else(|| anyhow::anyhow!("ext toplevel numeric id space exhausted"))?;
        }
        self.next = (id < EXT_ID_NAMESPACE_END).then_some(id + 1);
        self.by_identifier.insert(identifier.to_owned(), id);
        self.by_id.insert(id, identifier.to_owned());
        Ok(u64::from(id))
    }

    fn identifier_for(&self, window_id: u64) -> Option<String> {
        let id = u32::try_from(window_id).ok()?;
        self.by_id.get(&id).cloned()
    }
}

fn id_registry() -> &'static Mutex<IdRegistry> {
    static REGISTRY: OnceLock<Mutex<IdRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(IdRegistry::default()))
}

fn stable_id(identifier: &str) -> anyhow::Result<u64> {
    id_registry()
        .lock()
        .map_err(|_| anyhow::anyhow!("ext toplevel id registry lock poisoned"))?
        .id_for(identifier)
}

/// Whether `window_id` is in the synthetic id range this module assigns.
pub(crate) fn is_ext_window_id(window_id: u64) -> bool {
    u32::try_from(window_id)
        .is_ok_and(|id| (EXT_ID_NAMESPACE_START..=EXT_ID_NAMESPACE_END).contains(&id))
}

/// The compositor identifier behind a window id that [`list_windows`]
/// returned in this process, or `None` for ids it never assigned.
pub fn identifier_for_window_id(window_id: u64) -> Option<String> {
    id_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .identifier_for(window_id)
}

/// Whether the compositor can capture a listed toplevel by itself: the
/// toplevel list, its image capture-source manager, the copy-capture
/// manager, and `wl_shm` are all advertised.
pub fn supports_ext_toplevel_capture() -> bool {
    super::probe_ext_interfaces().is_ok_and(|probe| probe.toplevel_capture())
}

/// Enumerate ext toplevels and enrich them with AT-SPI pid and geometry data.
pub fn list_windows() -> anyhow::Result<Vec<WindowInfo>> {
    let mut native = Vec::new();
    for record in records()? {
        native.push((stable_id(&record.identifier)?, record));
    }
    // No toplevel listed: an empty result, so a caller tries the next
    // provider instead of taking accessible windows alone for this list.
    if native.is_empty() {
        return Ok(Vec::new());
    }
    native.sort_unstable_by_key(|(id, _)| *id);
    Ok(merge_atspi_records(
        native,
        crate::atspi::list_windows(None),
    ))
}

/// The toplevels the compositor lists now, each with its identifier.
fn records() -> anyhow::Result<Vec<ToplevelRecord>> {
    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = State::default();
    queue.roundtrip(&mut state)?;
    if state.manager.is_none() {
        anyhow::bail!("compositor does not expose ext_foreign_toplevel_list_v1");
    }
    for _ in 0..3 {
        queue.roundtrip(&mut state)?;
    }

    Ok(state
        .toplevels
        .into_values()
        .filter(|record| {
            if record.identifier.is_empty() {
                tracing::warn!("ignoring ext toplevel whose done batch had no identifier");
            }
            !record.identifier.is_empty()
        })
        .collect())
}

/// The current title and app id of the toplevel behind ext id `window_id`,
/// when no other toplevel shares both: a toplevel found by that pair through
/// another protocol can then only be this one. `None` when the toplevel is
/// gone, the list cannot be read, or the pair is not distinct.
pub(crate) fn distinct_identity(window_id: u64) -> Option<(String, String)> {
    let identifier = identifier_for_window_id(window_id)?;
    distinct_identity_in(&records().ok()?, &identifier)
}

fn distinct_identity_in(records: &[ToplevelRecord], identifier: &str) -> Option<(String, String)> {
    let record = records
        .iter()
        .find(|record| record.identifier == identifier)?;
    if record.title.is_empty() && record.app_id.is_empty() {
        return None;
    }
    let sharing = records
        .iter()
        .filter(|other| other.title == record.title && other.app_id == record.app_id)
        .count();
    (sharing == 1).then(|| (record.title.clone(), record.app_id.clone()))
}

fn merge_atspi_records(
    native: Vec<(u64, ToplevelRecord)>,
    atspi: Vec<WindowInfo>,
) -> Vec<WindowInfo> {
    let mut claimed = vec![false; atspi.len()];
    let mut out = Vec::with_capacity(native.len() + atspi.len());
    let mut native_titles: HashMap<&str, usize> = HashMap::new();
    let mut native_app_ids: HashMap<&str, usize> = HashMap::new();
    for (_, record) in &native {
        *native_titles.entry(record.title.as_str()).or_default() += 1;
        *native_app_ids.entry(record.app_id.as_str()).or_default() += 1;
    }
    let native_titles: HashMap<String, usize> = native_titles
        .into_iter()
        .map(|(title, n)| (title.to_owned(), n))
        .collect();
    let native_app_ids: HashMap<String, usize> = native_app_ids
        .into_iter()
        .map(|(app_id, n)| (app_id.to_owned(), n))
        .collect();

    for (id, record) in native {
        // A title names one window only when no other toplevel and no other
        // accessible window has it: a guess would give a window another
        // process's pid and geometry.
        let exact_title = (!record.title.is_empty()
            && native_titles.get(&record.title) == Some(&1))
        .then(|| unique_match(&atspi, &claimed, |window| window.title == record.title))
        .flatten()
        // The one window with the title must also name the same app.
        .filter(|&index| apps_identical(&record.app_id, &atspi[index].app_name));
        let matching_atspi = exact_title.or_else(|| {
            // The same holds for an app id: only one toplevel and one
            // accessible window may carry it.
            if native_app_ids.get(&record.app_id) != Some(&1) {
                return None;
            }
            unique_match(&atspi, &claimed, |window| {
                !record.app_id.is_empty() && window.app_name == record.app_id
            })
        });

        let mut window = WindowInfo {
            xid: id,
            pid: None,
            app_name: record.app_id,
            title: record.title,
            is_on_screen: true,
            z_index: None,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        if let Some(index) = matching_atspi {
            claimed[index] = true;
            let enrichment = &atspi[index];
            window.pid = enrichment.pid;
            window.is_on_screen = enrichment.is_on_screen;
            window.z_index = enrichment.z_index;
            window.x = enrichment.x;
            window.y = enrichment.y;
            window.width = enrichment.width;
            window.height = enrichment.height;
            if window.app_name.is_empty() {
                window.app_name = enrichment.app_name.clone();
            }
            if window.title.is_empty() {
                window.title = enrichment.title.clone();
            }
        }
        out.push(window);
    }

    out.extend(
        atspi
            .into_iter()
            .enumerate()
            .filter_map(|(index, window)| (!claimed[index]).then_some(window)),
    );
    out
}

/// Whether a Wayland app id (`org.example.browser`) and an accessible
/// application name (`Browser`) could name one app: their letters and digits,
/// lowercased, one containing the other, or the app id's last dotted part.
/// Either one missing is no evidence for it.
pub(crate) fn apps_compatible(app_id: &str, app_name: &str) -> bool {
    let squash = |text: &str| -> String {
        text.chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let (id, name) = (squash(app_id), squash(app_name));
    if id.is_empty() || name.is_empty() {
        return false;
    }
    let last = squash(app_id.rsplit('.').next().unwrap_or(app_id));
    id.contains(&name) || name.contains(&id) || (!last.is_empty() && name.contains(&last))
}

/// Whether an accessible application name is a Wayland app id itself or its
/// last dotted part (`Browser` for `org.example.browser`), ignoring case and
/// punctuation. Strict enough to give a toplevel that window's owner, unlike
/// [`apps_compatible`], which only widens a search.
fn apps_identical(app_id: &str, app_name: &str) -> bool {
    let squash = |text: &str| -> String {
        text.chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let name = squash(app_name);
    !name.is_empty()
        && (name == squash(app_id) || name == squash(app_id.rsplit('.').next().unwrap_or("")))
}

/// The one window `predicate` picks out of all `windows`, claimed or not,
/// when it is still unclaimed. A value two windows share names neither, even
/// once one of them is claimed.
fn unique_match(
    windows: &[WindowInfo],
    claimed: &[bool],
    predicate: impl Fn(&WindowInfo) -> bool,
) -> Option<usize> {
    let mut matches = windows
        .iter()
        .enumerate()
        .filter(|(_, window)| predicate(window));
    let (index, _) = matches.next()?;
    (matches.next().is_none() && !claimed[index]).then_some(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(identifier: &str, title: &str, app_id: &str) -> ToplevelRecord {
        ToplevelRecord {
            identifier: identifier.to_owned(),
            title: title.to_owned(),
            app_id: app_id.to_owned(),
        }
    }

    #[test]
    fn only_a_live_toplevel_with_a_distinct_title_and_app_id_has_an_identity() {
        let now = vec![
            record("a", "Notes", "editor"),
            record("b", "Notes", "editor"),
            record("c", "Report", "editor"),
        ];
        // Its title is current, not the one listed earlier.
        assert_eq!(
            distinct_identity_in(&now, "c"),
            Some(("Report".to_owned(), "editor".to_owned()))
        );
        // Another toplevel shares the pair: no handle can be told apart.
        assert_eq!(distinct_identity_in(&now, "a"), None);
        // The listed toplevel closed.
        assert_eq!(distinct_identity_in(&now, "gone"), None);
    }

    fn atspi(xid: u64, pid: u32, title: &str, app_name: &str, x: i32) -> WindowInfo {
        WindowInfo {
            xid,
            pid: Some(pid),
            app_name: app_name.to_owned(),
            title: title.to_owned(),
            is_on_screen: true,
            z_index: None,
            x,
            y: 20,
            width: 800,
            height: 600,
        }
    }

    #[test]
    fn id_registry_is_stable_and_bijective() {
        let mut registry = IdRegistry::default();
        let first = registry.id_for("opaque-a").unwrap();
        let second = registry.id_for("opaque-b").unwrap();
        assert_eq!(registry.id_for("opaque-a").unwrap(), first);
        assert_ne!(first, second);
        assert_eq!(
            registry
                .by_id
                .get(&u32::try_from(first).unwrap())
                .map(String::as_str),
            Some("opaque-a")
        );
        assert_eq!(
            registry
                .by_id
                .get(&u32::try_from(second).unwrap())
                .map(String::as_str),
            Some("opaque-b")
        );
    }

    #[test]
    fn assigned_ids_map_back_to_their_identifier_and_others_do_not() {
        let mut registry = IdRegistry::default();
        let id = registry.id_for("opaque-a").unwrap();
        assert!(is_ext_window_id(id));
        assert_eq!(registry.identifier_for(id).as_deref(), Some("opaque-a"));
        assert_eq!(registry.identifier_for(id + 1), None);
        assert_eq!(registry.identifier_for(u64::from(u32::MAX) + 1), None);
        // X11 / wlroots handles live below the synthetic range.
        assert!(!is_ext_window_id(0x0400_0001));
        assert!(!is_ext_window_id(u64::from(u32::MAX)));
    }

    #[test]
    fn merge_recovers_metadata_and_preserves_unmatched_records() {
        let native = vec![
            (
                u64::from(EXT_ID_NAMESPACE_START),
                record("a", "Editor", "org.editor"),
            ),
            (
                u64::from(EXT_ID_NAMESPACE_START + 1),
                record("b", "Other", "org.viewer"),
            ),
            (
                u64::from(EXT_ID_NAMESPACE_START + 2),
                record("c", "Native only", "org.native"),
            ),
        ];
        let merged = merge_atspi_records(
            native,
            vec![
                atspi(11, 101, "Editor", "editor", 10),
                atspi(12, 202, "Different title", "org.viewer", 30),
                atspi(13, 303, "AT-SPI only", "org.extra", 50),
            ],
        );

        assert_eq!(merged.len(), 4);
        assert_eq!(
            (merged[0].xid, merged[0].pid, merged[0].x),
            (u64::from(EXT_ID_NAMESPACE_START), Some(101), 10)
        );
        assert_eq!(merged[1].pid, Some(202));
        assert_eq!(merged[2].pid, None);
        assert_eq!((merged[3].xid, merged[3].pid), (13, Some(303)));
    }

    #[test]
    fn merge_does_not_guess_ambiguous_app_ids() {
        let merged = merge_atspi_records(
            vec![(
                u64::from(EXT_ID_NAMESPACE_START),
                record("a", "", "org.same"),
            )],
            vec![
                atspi(11, 101, "One", "org.same", 10),
                atspi(12, 202, "Two", "org.same", 30),
            ],
        );
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].pid, None);
        assert_eq!(merged[1].pid, Some(101));
        assert_eq!(merged[2].pid, Some(202));
    }

    #[test]
    fn merge_does_not_guess_between_repeated_titles() {
        let merged = merge_atspi_records(
            vec![
                (
                    u64::from(EXT_ID_NAMESPACE_START),
                    record("a", "Document", ""),
                ),
                (
                    u64::from(EXT_ID_NAMESPACE_START + 1),
                    record("b", "Document", ""),
                ),
            ],
            vec![
                atspi(11, 101, "Document", "first", 10),
                atspi(12, 202, "Document", "second", 30),
            ],
        );
        // Neither toplevel can be told apart, so neither borrows a pid; the
        // accessible windows stay listed under their own ids and pids.
        assert_eq!(merged.len(), 4);
        assert_eq!((merged[0].pid, merged[1].pid), (None, None));
        assert_eq!((merged[2].xid, merged[2].pid), (11, Some(101)));
        assert_eq!((merged[3].xid, merged[3].pid), (12, Some(202)));

        // One toplevel, two accessible windows with its title.
        let merged = merge_atspi_records(
            vec![(
                u64::from(EXT_ID_NAMESPACE_START),
                record("a", "Document", ""),
            )],
            vec![
                atspi(11, 101, "Document", "first", 10),
                atspi(12, 202, "Document", "second", 30),
            ],
        );
        assert_eq!(merged[0].pid, None);
    }

    #[test]
    fn a_unique_title_of_an_unrelated_app_is_not_a_match() {
        assert!(apps_compatible("org.example.browser", "Browser"));
        assert!(apps_compatible(
            "org.example.TextEditor",
            "example-text-editor"
        ));
        assert!(!apps_compatible("kitty", ""));
        assert!(!apps_compatible("org.example.terminal", "Browser"));
        assert!(apps_identical("org.example.browser", "Browser"));
        assert!(apps_identical("kitty", "Kitty"));
        assert!(!apps_identical("org.example.editor", "Editor Preview"));
        assert!(!apps_identical("kitty", ""));
        let merged = merge_atspi_records(
            vec![(
                u64::from(EXT_ID_NAMESPACE_START),
                record("a", "Notes", "org.example.editor"),
            )],
            vec![atspi(11, 101, "Notes", "Editor Preview", 10)],
        );
        assert_eq!(merged[0].pid, None);
        let merged = merge_atspi_records(
            vec![(
                u64::from(EXT_ID_NAMESPACE_START),
                record("a", "Untitled", "org.example.terminal"),
            )],
            vec![atspi(11, 101, "Untitled", "Browser", 10)],
        );
        assert_eq!(merged[0].pid, None);
        // A second window with the title, from an unrelated app, still makes
        // the title name no single window.
        let merged = merge_atspi_records(
            vec![(
                u64::from(EXT_ID_NAMESPACE_START),
                record("a", "Doc", "org.ed"),
            )],
            vec![
                atspi(11, 101, "Doc", "ed", 10),
                atspi(12, 202, "Doc", "Browser", 30),
            ],
        );
        assert_eq!(merged[0].pid, None);
    }

    #[test]
    fn a_claimed_window_does_not_make_its_twin_unique() {
        // "Doc" claims the first org.ed window by title; the second org.ed
        // window must not then pass as the only one with that app id.
        let merged = merge_atspi_records(
            vec![
                (
                    u64::from(EXT_ID_NAMESPACE_START),
                    record("a", "Doc", "org-ed"),
                ),
                (
                    u64::from(EXT_ID_NAMESPACE_START + 1),
                    record("b", "Untitled", "org.ed"),
                ),
            ],
            vec![
                atspi(11, 101, "Doc", "org.ed", 10),
                atspi(12, 202, "Other", "org.ed", 30),
            ],
        );
        assert_eq!(merged[0].pid, Some(101));
        assert_eq!(merged[1].pid, None);
    }

    #[test]
    fn merge_does_not_guess_between_toplevels_sharing_an_app_id() {
        // Two toplevels of one app, only one with an accessible window, and
        // no title to tell them apart by.
        let merged = merge_atspi_records(
            vec![
                (
                    u64::from(EXT_ID_NAMESPACE_START),
                    record("a", "Inbox", "org.mail"),
                ),
                (
                    u64::from(EXT_ID_NAMESPACE_START + 1),
                    record("b", "Compose", "org.mail"),
                ),
            ],
            vec![atspi(11, 101, "Mail", "org.mail", 10)],
        );
        assert_eq!(merged.len(), 3);
        assert_eq!((merged[0].pid, merged[1].pid), (None, None));
        assert_eq!((merged[2].xid, merged[2].pid), (11, Some(101)));
    }

    #[test]
    fn id_registry_skips_collisions_and_reports_exhaustion() {
        let mut registry = IdRegistry::default();
        registry
            .by_id
            .insert(EXT_ID_NAMESPACE_START, "already-used".to_owned());
        assert_eq!(
            registry.id_for("next").unwrap(),
            u64::from(EXT_ID_NAMESPACE_START + 1)
        );

        registry.next = Some(EXT_ID_NAMESPACE_END);
        assert_eq!(
            registry.id_for("last").unwrap(),
            u64::from(EXT_ID_NAMESPACE_END)
        );
        assert!(registry.id_for("exhausted").is_err());
    }
}
