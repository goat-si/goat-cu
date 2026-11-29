// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Off-screen window pixels through the X Composite extension.
//!
//! `GetImage`/`ShmGetImage` on a window drawable returns what the screen
//! shows in that rectangle: overlapping windows' pixels where the target is
//! covered, and `BadMatch` when part of the window lies outside the root.
//! Composite gives each redirected window its own backing pixmap holding the
//! window's full contents, readable without raising or focusing it.
//!
//! Under a compositing manager every top-level is already redirected, so an
//! extra automatic redirect from us is cheap and the named pixmap is complete.
//! Without one, a fresh redirect starts from a copy of the screen and makes
//! the client repaint twice; then the pixmap is only used when the window
//! extends past the root, where the window drawable cannot be read at all.

use anyhow::{anyhow, Result};

/// The X calls the pixmap guard needs, split out so ownership and teardown
/// order are testable without an X server.
pub(super) trait CompositeOps {
    fn redirect(&self, window: u32) -> Result<()>;
    fn name_pixmap(&self, window: u32) -> Result<u32>;
    fn free_pixmap(&self, pixmap: u32);
    fn unredirect(&self, window: u32);
}

/// A window's backing pixmap, named for one capture. Dropping it frees the
/// pixmap and removes this client's redirect, which only exists when the
/// redirect request succeeded.
pub(super) struct CompositePixmapGuard<'a, O: CompositeOps> {
    ops: &'a O,
    window: u32,
    pixmap: Option<u32>,
    redirected: bool,
}

impl<'a, O: CompositeOps> CompositePixmapGuard<'a, O> {
    pub(super) fn acquire(ops: &'a O, window: u32) -> Result<Self> {
        let mut guard = Self {
            ops,
            window,
            pixmap: None,
            redirected: false,
        };
        ops.redirect(window)?;
        guard.redirected = true;
        // On failure `guard` drops here and undoes the redirect.
        guard.pixmap = Some(ops.name_pixmap(window)?);
        Ok(guard)
    }

    pub(super) fn pixmap(&self) -> u32 {
        self.pixmap.expect("acquired guard always names a pixmap")
    }
}

impl<O: CompositeOps> Drop for CompositePixmapGuard<'_, O> {
    fn drop(&mut self) {
        if let Some(pixmap) = self.pixmap.take() {
            self.ops.free_pixmap(pixmap);
        }
        if self.redirected {
            self.ops.unredirect(self.window);
        }
    }
}

/// Facts that decide whether a capture reads the backing pixmap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct CompositeFacts {
    pub extension: bool,
    pub viewable: bool,
    pub compositor_active: bool,
    pub within_root: bool,
}

/// Read the backing pixmap when the extension is present, the window is
/// mapped (unmapped windows have no pixmap), and either a compositing manager
/// keeps the pixmap complete or the window drawable cannot be read because it
/// extends past the root.
pub(super) fn prefer_backing_pixmap(facts: CompositeFacts) -> bool {
    facts.extension && facts.viewable && (facts.compositor_active || !facts.within_root)
}

/// Whether `(x, y, w, h)` (root coordinates, border included) lies inside a
/// root of `root_w` x `root_h`.
pub(super) fn within_root(rect: (i32, i32, u32, u32), root_w: u16, root_h: u16) -> bool {
    let (x, y, w, h) = (
        i64::from(rect.0),
        i64::from(rect.1),
        i64::from(rect.2),
        i64::from(rect.3),
    );
    x >= 0 && y >= 0 && x + w <= i64::from(root_w) && y + h <= i64::from(root_h)
}

pub(super) mod x11 {
    use super::*;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
    use x11rb::protocol::xproto::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    pub(in crate::capture) struct X11Composite<'a>(pub &'a RustConnection);

    impl CompositeOps for X11Composite<'_> {
        fn redirect(&self, window: u32) -> Result<()> {
            self.0
                .composite_redirect_window(window, Redirect::AUTOMATIC)
                .map_err(|e| anyhow!("composite_redirect_window request: {e}"))?
                .check()
                .map_err(|e| anyhow!("composite_redirect_window: {e}"))
        }

        fn name_pixmap(&self, window: u32) -> Result<u32> {
            let pixmap = self
                .0
                .generate_id()
                .map_err(|e| anyhow!("generate_id for window pixmap: {e}"))?;
            self.0
                .composite_name_window_pixmap(window, pixmap)
                .map_err(|e| anyhow!("composite_name_window_pixmap request: {e}"))?
                .check()
                .map_err(|e| anyhow!("composite_name_window_pixmap: {e}"))?;
            Ok(pixmap)
        }

        fn free_pixmap(&self, pixmap: u32) {
            if let Ok(cookie) = self.0.free_pixmap(pixmap) {
                cookie.ignore_error();
            }
        }

        fn unredirect(&self, window: u32) {
            if let Ok(cookie) = self
                .0
                .composite_unredirect_window(window, Redirect::AUTOMATIC)
            {
                cookie.ignore_error();
            }
            let _ = self.0.flush();
        }
    }

    /// Composite 0.2+ (NameWindowPixmap) is available on `conn`.
    pub(in crate::capture) fn extension_available(conn: &RustConnection) -> bool {
        let Ok(cookie) = conn.composite_query_version(0, 4) else {
            return false;
        };
        cookie
            .reply()
            .is_ok_and(|v| v.major_version > 0 || v.minor_version >= 2)
    }

    /// A compositing manager owns `_NET_WM_CM_S<screen>`.
    pub(in crate::capture) fn compositor_active(conn: &RustConnection, screen: usize) -> bool {
        let name = format!("_NET_WM_CM_S{screen}");
        let Some(atom) = conn
            .intern_atom(true, name.as_bytes())
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.atom)
            .filter(|atom| *atom != x11rb::NONE)
        else {
            return false;
        };
        conn.get_selection_owner(atom)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|reply| reply.owner != x11rb::NONE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Fake {
        fail_redirect: bool,
        fail_name: bool,
        calls: RefCell<Vec<String>>,
    }

    impl CompositeOps for Fake {
        fn redirect(&self, window: u32) -> Result<()> {
            self.calls.borrow_mut().push(format!("redirect {window}"));
            if self.fail_redirect {
                return Err(anyhow!("BadAccess"));
            }
            Ok(())
        }
        fn name_pixmap(&self, window: u32) -> Result<u32> {
            self.calls.borrow_mut().push(format!("name {window}"));
            if self.fail_name {
                return Err(anyhow!("BadMatch"));
            }
            Ok(77)
        }
        fn free_pixmap(&self, pixmap: u32) {
            self.calls.borrow_mut().push(format!("free {pixmap}"));
        }
        fn unredirect(&self, window: u32) {
            self.calls.borrow_mut().push(format!("unredirect {window}"));
        }
    }

    #[test]
    fn guard_frees_the_pixmap_before_dropping_its_redirect() {
        let fake = Fake::default();
        {
            let guard = CompositePixmapGuard::acquire(&fake, 5).unwrap();
            assert_eq!(guard.pixmap(), 77);
        }
        assert_eq!(
            *fake.calls.borrow(),
            ["redirect 5", "name 5", "free 77", "unredirect 5"]
        );
    }

    #[test]
    fn failed_redirect_is_never_undone() {
        let fake = Fake {
            fail_redirect: true,
            ..Default::default()
        };
        assert!(CompositePixmapGuard::acquire(&fake, 5).is_err());
        assert_eq!(*fake.calls.borrow(), ["redirect 5"]);
    }

    #[test]
    fn failed_naming_still_removes_the_redirect() {
        let fake = Fake {
            fail_name: true,
            ..Default::default()
        };
        assert!(CompositePixmapGuard::acquire(&fake, 5).is_err());
        assert_eq!(
            *fake.calls.borrow(),
            ["redirect 5", "name 5", "unredirect 5"]
        );
    }

    #[test]
    fn backing_pixmap_needs_a_compositor_or_an_unreadable_window_drawable() {
        let base = CompositeFacts {
            extension: true,
            viewable: true,
            compositor_active: true,
            within_root: true,
        };
        assert!(prefer_backing_pixmap(base));
        // No compositor: only when the window drawable cannot be read.
        let bare = CompositeFacts {
            compositor_active: false,
            ..base
        };
        assert!(!prefer_backing_pixmap(bare));
        assert!(prefer_backing_pixmap(CompositeFacts {
            within_root: false,
            ..bare
        }));
        // Unmapped windows have no pixmap; no extension, no route.
        assert!(!prefer_backing_pixmap(CompositeFacts {
            viewable: false,
            ..base
        }));
        assert!(!prefer_backing_pixmap(CompositeFacts {
            extension: false,
            ..base
        }));
    }

    #[test]
    fn root_containment_counts_every_edge() {
        assert!(within_root((0, 0, 1920, 1080), 1920, 1080));
        assert!(!within_root((-1, 0, 100, 100), 1920, 1080));
        assert!(!within_root((1900, 0, 100, 100), 1920, 1080));
        assert!(!within_root((0, 1000, 100, 100), 1920, 1080));
    }
}
