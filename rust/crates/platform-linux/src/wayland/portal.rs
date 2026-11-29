// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared xdg-desktop-portal connection helpers.
//!
//! ashpd's convenience constructors cache their first session-bus connection
//! process-wide. That is unsafe for our portal callers because several of them
//! deliberately use short-lived Tokio runtimes: once the first runtime is
//! dropped, the cached zbus connection no longer has a running executor and a
//! later portal call can wait forever. Always give ashpd an explicit
//! connection whose lifetime is owned by the caller's runtime instead.

use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) async fn fresh_session_connection() -> anyhow::Result<zbus::Connection> {
    zbus::Connection::session()
        .await
        .map_err(|e| anyhow::anyhow!("xdg-desktop-portal session bus unreachable: {e}"))
}

/// Per-install portal `restore_token` files. A token lets a portal session
/// with `PersistMode::ExplicitlyRevoked` reuse the user's earlier consent, so
/// the desktop shows the consent dialog once per install rather than once per
/// process. Each portal purpose owns one token because the portal binds the
/// token to the exact sources or devices that were selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(all(feature = "portal-input", feature = "portal-capture")),
    allow(dead_code)
)]
pub enum RestoreToken {
    /// RemoteDesktop keyboard + pointer for the libei input backend.
    RemoteDesktopInput,
    /// ScreenCast monitor stream for full-desktop video recording.
    ScreencastVideo,
    /// ScreenCast monitor stream for single still captures, so repeated
    /// screenshots across turns reuse one consent.
    ScreencastStill,
}

#[cfg_attr(
    not(any(feature = "portal-input", feature = "portal-capture")),
    allow(dead_code)
)]
impl RestoreToken {
    fn file_name(self) -> &'static str {
        match self {
            // Historical name; renaming it would re-prompt every existing install.
            Self::RemoteDesktopInput => "libei-persistent.token",
            Self::ScreencastVideo => "screencast-video.token",
            Self::ScreencastStill => "screencast-still.token",
        }
    }

    fn path(self) -> Option<PathBuf> {
        Some(restore_token_path_in(&dirs::config_dir()?, self))
    }

    pub fn read(self) -> Option<String> {
        read_restore_token_at(&self.path()?)
    }

    pub fn write(self, token: &str) -> anyhow::Result<()> {
        let path = self
            .path()
            .ok_or_else(|| anyhow::anyhow!("no config dir available for portal restore_token"))?;
        write_restore_token_at(&path, token)
    }

    /// Forget the token after the portal rejected it, so the next session
    /// asks for consent once instead of offering it again.
    #[cfg_attr(not(feature = "portal-capture"), allow(dead_code))]
    pub fn clear(self) {
        if let Some(path) = self.path() {
            clear_restore_token_at(&path);
        }
    }
}

fn restore_token_path_in(config_dir: &Path, token: RestoreToken) -> PathBuf {
    config_dir.join("cua-driver").join(token.file_name())
}

fn read_restore_token_at(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg_attr(not(feature = "portal-capture"), allow(dead_code))]
fn clear_restore_token_at(path: &Path) {
    if let Err(error) = std::fs::remove_file(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                "could not remove portal restore_token at {}: {error}",
                path.display()
            );
        }
    }
}

fn write_restore_token_at(path: &Path, token: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            anyhow::anyhow!(
                "failed to create {} for restore_token: {e}",
                parent.display()
            )
        })?;
    }
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| {
            anyhow::anyhow!(
                "failed to open portal restore_token at {}: {e}",
                path.display()
            )
        })?;
    file.write_all(token.as_bytes()).map_err(|e| {
        anyhow::anyhow!(
            "failed to write portal restore_token to {}: {e}",
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn restore_tokens_live_in_distinct_files_under_the_driver_config_dir() {
        let base = Path::new("/cfg");
        let input = restore_token_path_in(base, RestoreToken::RemoteDesktopInput);
        let video = restore_token_path_in(base, RestoreToken::ScreencastVideo);
        let still = restore_token_path_in(base, RestoreToken::ScreencastStill);
        assert_eq!(
            input,
            PathBuf::from("/cfg/cua-driver/libei-persistent.token")
        );
        assert_ne!(input, video);
        assert_ne!(still, video);
        assert_ne!(still, input);
        assert_eq!(video.parent(), input.parent());
        assert_eq!(still.parent(), input.parent());
    }

    #[test]
    fn restore_token_roundtrips_trimmed_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = restore_token_path_in(dir.path(), RestoreToken::ScreencastVideo);

        assert_eq!(read_restore_token_at(&path), None);
        write_restore_token_at(&path, "  tok-123 \n").unwrap();
        assert_eq!(read_restore_token_at(&path).as_deref(), Some("tok-123"));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        write_restore_token_at(&path, "\n").unwrap();
        assert_eq!(read_restore_token_at(&path), None);
    }

    #[test]
    fn cleared_restore_token_is_gone_and_clearing_twice_is_harmless() {
        let dir = tempfile::tempdir().unwrap();
        let path = restore_token_path_in(dir.path(), RestoreToken::ScreencastStill);
        write_restore_token_at(&path, "tok").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        clear_restore_token_at(&path);
        assert_eq!(read_restore_token_at(&path), None);
        clear_restore_token_at(&path);
    }
}
