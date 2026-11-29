// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Batched child enumeration through `org.a11y.atspi.Cache.GetItems`.
//!
//! A tree walk normally pays two round trips per container (`ChildCount`
//! then `GetChildren`). GTK publishes its whole accessible cache in one
//! `GetItems` reply, so a walk of a GTK application can read every
//! container's children from one call and fall back to the live calls only
//! where the cache does not describe a node completely.
//!
//! The batch is gated by toolkit. Qt5's bridge mishandles `Properties` calls
//! it does not expect (see the `CacheProperties::No` notes in `native.rs`),
//! and Qt5/Qt6 publish a legacy cache shape, so Qt and unidentified toolkits
//! never receive `GetItems`; their walks keep the per-node path unchanged.

use std::collections::HashMap;

use atspi::zbus;
use zbus::zvariant::OwnedObjectPath;

use crate::text_write_policy::Toolkit;

/// AT-SPI path of the cache object every application exports.
pub(crate) const CACHE_PATH: &str = "/org/a11y/atspi/cache";

/// Whether a walk may ask an application of `toolkit` for its cache. Only
/// GTK is allowed: Qt must keep per-property reads, and toolkits we cannot
/// identify have never been checked against the call.
pub(crate) fn batching_allowed(toolkit: Toolkit) -> bool {
    matches!(toolkit, Toolkit::Gtk)
}

type WireRef = (String, OwnedObjectPath);
/// Current `GetItems` element: `((so)(so)(so)iiassusau)`.
type WireItem = (
    WireRef,
    WireRef,
    WireRef,
    i32,
    i32,
    Vec<String>,
    String,
    u32,
    String,
    Vec<u32>,
);
/// Older `GetItems` element: `((so)(so)(so)a(so)assusau)`.
type LegacyWireItem = (
    WireRef,
    WireRef,
    WireRef,
    Vec<WireRef>,
    Vec<String>,
    String,
    u32,
    String,
    Vec<u32>,
);

/// One cached accessible in the current reply shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CachedNode {
    pub bus: String,
    pub path: String,
    pub parent_bus: String,
    pub parent_path: String,
    pub index_in_parent: i32,
    pub child_count: i32,
}

/// Children of each container of one application, in `GetChildren` order.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ChildIndex {
    bus: String,
    children: HashMap<String, Vec<String>>,
}

impl ChildIndex {
    /// Build from the current reply shape. A container is indexed only when
    /// its cached children are exactly indices `0..child_count`, all on the
    /// application's own bus; anything else (a child exported by another
    /// process, a missing or duplicate index) leaves it to the live calls.
    pub(crate) fn from_nodes(bus: &str, nodes: impl IntoIterator<Item = CachedNode>) -> Self {
        let mut counts: HashMap<String, i32> = HashMap::new();
        let mut slots: HashMap<String, Vec<(i32, String)>> = HashMap::new();
        let mut foreign_parents: Vec<String> = Vec::new();
        for node in nodes {
            if node.bus != bus {
                if node.parent_bus == bus {
                    foreign_parents.push(node.parent_path.clone());
                }
                continue;
            }
            counts.insert(node.path.clone(), node.child_count);
            if node.parent_bus == bus {
                slots
                    .entry(node.parent_path)
                    .or_default()
                    .push((node.index_in_parent, node.path));
            }
        }
        let mut children = HashMap::new();
        for (path, count) in counts {
            if count < 0 || foreign_parents.contains(&path) {
                continue;
            }
            let mut listed = slots.remove(&path).unwrap_or_default();
            listed.sort_unstable_by_key(|(index, _)| *index);
            let contiguous = listed.len() == count as usize
                && listed
                    .iter()
                    .enumerate()
                    .all(|(position, (index, _))| *index == position as i32);
            if contiguous {
                children.insert(path, listed.into_iter().map(|(_, path)| path).collect());
            }
        }
        Self {
            bus: bus.to_owned(),
            children,
        }
    }

    /// Build from the legacy reply shape, which lists each node's children
    /// directly. A node with any child on another bus is left unindexed.
    pub(crate) fn from_legacy(
        bus: &str,
        nodes: impl IntoIterator<Item = (String, String, Vec<(String, String)>)>,
    ) -> Self {
        let mut children = HashMap::new();
        for (node_bus, path, listed) in nodes {
            if node_bus != bus || listed.iter().any(|(child_bus, _)| child_bus != bus) {
                continue;
            }
            children.insert(path, listed.into_iter().map(|(_, path)| path).collect());
        }
        Self {
            bus: bus.to_owned(),
            children,
        }
    }

    /// Children of `(bus, path)`, or `None` when the cache does not describe
    /// that node completely and the caller must ask the application.
    pub(crate) fn children(&self, bus: &str, path: &str) -> Option<&[String]> {
        if bus != self.bus {
            return None;
        }
        self.children.get(path).map(Vec::as_slice)
    }

    pub(crate) fn len(&self) -> usize {
        self.children.len()
    }
}

/// Read the application's cache in one call. Tries the current reply shape,
/// then the legacy one; any failure returns the error so the caller keeps the
/// per-node path. The caller bounds the call's duration.
pub(crate) async fn fetch_child_index(
    conn: &zbus::Connection,
    bus: &str,
) -> anyhow::Result<ChildIndex> {
    let proxy = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(conn)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .destination(bus)?
        .path(CACHE_PATH)?
        .interface("org.a11y.atspi.Cache")?
        .build()
        .await?;
    let reply = proxy.call_method("GetItems", &()).await?;
    let body = reply.body();
    if let Ok(items) = body.deserialize::<Vec<WireItem>>() {
        return Ok(ChildIndex::from_nodes(
            bus,
            items.into_iter().map(|item| CachedNode {
                bus: item.0 .0,
                path: item.0 .1.to_string(),
                parent_bus: item.2 .0,
                parent_path: item.2 .1.to_string(),
                index_in_parent: item.3,
                child_count: item.4,
            }),
        ));
    }
    let items = body
        .deserialize::<Vec<LegacyWireItem>>()
        .map_err(|e| anyhow::anyhow!("unrecognised Cache.GetItems reply: {e}"))?;
    Ok(ChildIndex::from_legacy(
        bus,
        items.into_iter().map(|item| {
            (
                item.0 .0,
                item.0 .1.to_string(),
                item.3
                    .into_iter()
                    .map(|(name, path)| (name, path.to_string()))
                    .collect(),
            )
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(path: &str, parent: &str, index: i32, children: i32) -> CachedNode {
        CachedNode {
            bus: ":1.5".into(),
            path: path.into(),
            parent_bus: ":1.5".into(),
            parent_path: parent.into(),
            index_in_parent: index,
            child_count: children,
        }
    }

    #[test]
    fn only_gtk_may_receive_get_items() {
        assert!(batching_allowed(Toolkit::Gtk));
        assert!(!batching_allowed(Toolkit::Qt));
        assert!(!batching_allowed(Toolkit::Gecko));
        assert!(!batching_allowed(Toolkit::Unknown));
    }

    #[test]
    fn children_follow_index_order_regardless_of_reply_order() {
        let index = ChildIndex::from_nodes(
            ":1.5",
            [
                node("/w", "/root", 0, 3),
                node("/c", "/w", 2, 0),
                node("/a", "/w", 0, 0),
                node("/b", "/w", 1, 0),
            ],
        );
        assert_eq!(
            index.children(":1.5", "/w"),
            Some(&["/a".to_string(), "/b".into(), "/c".into()][..])
        );
        assert_eq!(index.children(":1.5", "/a"), Some(&[][..]));
    }

    #[test]
    fn incomplete_or_gapped_containers_fall_back_to_live_calls() {
        let index = ChildIndex::from_nodes(
            ":1.5",
            [
                node("/short", "/root", 0, 2),
                node("/x", "/short", 0, 0),
                node("/gap", "/root", 1, 2),
                node("/y", "/gap", 0, 0),
                node("/z", "/gap", 2, 0),
            ],
        );
        assert_eq!(index.children(":1.5", "/short"), None);
        assert_eq!(index.children(":1.5", "/gap"), None);
        // A node absent from the cache is unknown, not childless.
        assert_eq!(index.children(":1.5", "/missing"), None);
    }

    #[test]
    fn containers_with_children_on_another_bus_are_not_indexed() {
        let mut embedded = node("/doc", "/frame", 0, 0);
        embedded.bus = ":1.9".into();
        let index = ChildIndex::from_nodes(":1.5", [node("/frame", "/root", 0, 1), embedded]);
        assert_eq!(index.children(":1.5", "/frame"), None);
        assert_eq!(index.children(":1.9", "/doc"), None);
    }

    #[test]
    fn legacy_shape_indexes_same_bus_children_only() {
        let index = ChildIndex::from_legacy(
            ":1.5",
            [
                (
                    ":1.5".to_string(),
                    "/w".to_string(),
                    vec![(":1.5".to_string(), "/a".to_string())],
                ),
                (
                    ":1.5".to_string(),
                    "/mixed".to_string(),
                    vec![(":1.7".to_string(), "/p".to_string())],
                ),
            ],
        );
        assert_eq!(index.children(":1.5", "/w"), Some(&["/a".to_string()][..]));
        assert_eq!(index.children(":1.5", "/mixed"), None);
        assert_eq!(index.len(), 1);
    }
}
