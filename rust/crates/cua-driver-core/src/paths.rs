// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Where the driver keeps its own per-user files.
//!
//! [`AppPaths`] is the one place that reads `HOME`, `USERPROFILE`,
//! `LOCALAPPDATA` and the XDG base directories to locate driver state. Paths
//! that find other apps (installed-app discovery, browser profiles) stay in
//! the platform crates.
//!
//! Each field keeps the exact rule its old call site used, including the
//! fallbacks, so moving a caller here changes no resolved path.

use std::ffi::OsString;
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;

/// Stable error token returned when no private per-user lease root is available.
pub const LEASE_ROOT_UNAVAILABLE_CODE: &str = "lease_root_unavailable";

/// Namespace of the released product.
pub const RELEASE_NAMESPACE: &str = "cua-driver";
/// Namespace of the explicitly installed source build.
pub const LOCAL_NAMESPACE: &str = "cua-driver-local";
/// Maximum byte length of a portable Unix domain socket path (`sun_path` is
/// 104 bytes including NUL on BSD/macOS and 108 bytes on Linux).
pub const MAX_UNIX_SOCKET_PATH_BYTES: usize = 103;

/// Overrides every product-home location that honors it.
const DRIVER_HOME_OVERRIDE: &str = "CUA_DRIVER_RS_HOME";
/// Overrides the telemetry directory only.
const TELEMETRY_HOME_OVERRIDE: &str = "CUA_DRIVER_TELEMETRY_HOME";

/// The driver's per-user locations for one installed-product namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppPaths {
    /// The user's home: `HOME`, else `USERPROFILE`.
    pub user_home: Option<PathBuf>,
    /// The product home, `<user_home>/.<namespace>`.
    pub home: Option<PathBuf>,
    /// The package home the installers lay `packages/` and
    /// `release-channel` into: `CUA_DRIVER_RS_HOME` when it is not empty,
    /// else `.<namespace>` under `USERPROFILE` on Windows and `HOME`
    /// elsewhere.
    pub package_home: Option<PathBuf>,
    /// Per-user cache directory that holds the socket and pid file.
    pub cache_dir: PathBuf,
    /// Per-user state directory.
    pub state_dir: PathBuf,
    /// `<home>/config.json`.
    pub config_file: Option<PathBuf>,
    /// Daemon socket path, or the named pipe on Windows.
    pub socket: String,
    /// Daemon pid file.
    pub pid_file: String,
    /// Lock the daemon holds on [`Self::socket`] while it runs.
    pub pipe_lock: PathBuf,
    /// Telemetry identity and markers: `CUA_DRIVER_TELEMETRY_HOME`, else
    /// [`Self::home`].
    pub telemetry_dir: Option<PathBuf>,
    /// Local skill-pack stage: `CUA_DRIVER_RS_HOME/skills`, else the product
    /// home's `skills`. On Windows this product home is under `USERPROFILE`
    /// even when `HOME` is set.
    pub skills_dir: Option<PathBuf>,
    /// Computer-history store: `CUA_DRIVER_RS_HOME/computer-history`, else
    /// [`Self::state_dir`]'s.
    pub history_root: PathBuf,
}

impl AppPaths {
    /// Resolve every location for `namespace` from the process environment.
    pub fn for_namespace(namespace: &str) -> Self {
        Self::from_env(namespace, &process_env)
    }

    /// Resolve every location for `namespace`, reading variables through
    /// `env`.
    pub fn from_env(namespace: &str, env: &dyn Fn(&str) -> Option<OsString>) -> Self {
        let user_home = env("HOME")
            .or_else(|| env("USERPROFILE"))
            .map(PathBuf::from);
        let home = user_home
            .as_ref()
            .map(|user_home| user_home.join(format!(".{namespace}")));
        let cache_dir = cache_dir(namespace, env);
        let socket = socket(namespace, &cache_dir, env);
        let pid_file = pid_file(namespace, &cache_dir);
        let state_dir = state_dir(namespace, env);
        let history_root = env(DRIVER_HOME_OVERRIDE)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| state_dir.clone())
            .join("computer-history");
        let skills_dir = skills_home(namespace, env).map(|home| home.join("skills"));
        let package_home = package_home(namespace, env);
        Self {
            config_file: home.as_ref().map(|home| home.join("config.json")),
            telemetry_dir: env(TELEMETRY_HOME_OVERRIDE)
                .map(PathBuf::from)
                .or_else(|| home.clone()),
            pipe_lock: pipe_lock(&socket, env),
            cache_dir: PathBuf::from(cache_dir),
            user_home,
            home,
            package_home,
            state_dir,
            socket,
            pid_file,
            skills_dir,
            history_root,
        }
    }

    /// The lock a daemon holds on an arbitrary `socket` path, such as one
    /// given with `--socket`.
    pub fn pipe_lock_for(socket: &str) -> PathBuf {
        pipe_lock(socket, &process_env)
    }
}

fn process_env(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

/// A variable as UTF-8, the way `std::env::var(..).ok()` reads it.
fn var_string(env: &dyn Fn(&str) -> Option<OsString>, name: &str) -> Option<String> {
    env(name).and_then(|value| value.into_string().ok())
}

fn cache_dir(namespace: &str, env: &dyn Fn(&str) -> Option<OsString>) -> String {
    #[cfg(target_os = "macos")]
    {
        let home = var_string(env, "HOME").unwrap_or_else(|| "/tmp".into());
        format!("{home}/Library/Caches/{namespace}")
    }
    #[cfg(target_os = "linux")]
    {
        let home = var_string(env, "HOME").unwrap_or_else(|| "/tmp".into());
        format!("{home}/.cache/{namespace}")
    }
    #[cfg(target_os = "windows")]
    {
        let local = var_string(env, "LOCALAPPDATA").unwrap_or_else(|| "C:/Temp".into());
        format!("{local}/{namespace}")
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (namespace, env);
        "/tmp".to_owned()
    }
}

fn socket(namespace: &str, cache_dir: &str, env: &dyn Fn(&str) -> Option<OsString>) -> String {
    #[cfg(target_os = "macos")]
    {
        let _ = env;
        format!("{cache_dir}/{namespace}.sock")
    }
    #[cfg(target_os = "linux")]
    {
        let primary = format!("{cache_dir}/{namespace}.sock");
        if primary.len() <= MAX_UNIX_SOCKET_PATH_BYTES {
            return primary;
        }
        // Only probe runtime directories when the primary path overflows
        // `sun_path`, and accept only validated private (0700, euid-owned,
        // non-symlink, non-/tmp) directories.
        let euid = unsafe { libc::geteuid() };
        let private_xdg = var_string(env, "XDG_RUNTIME_DIR")
            .filter(|dir| validate_private_dir_for_uid(Path::new(dir), euid).is_ok());
        let run_user_candidate = format!("/run/user/{euid}");
        let private_run_user = validate_private_dir_for_uid(Path::new(&run_user_candidate), euid)
            .ok()
            .map(|()| run_user_candidate);
        resolve_linux_unix_socket_path(
            namespace,
            cache_dir,
            private_xdg.as_deref(),
            private_run_user.as_deref(),
        )
    }
    #[cfg(target_os = "windows")]
    {
        let _ = (cache_dir, env);
        format!(r"\\.\pipe\{namespace}")
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (cache_dir, env);
        format!("/tmp/{namespace}.sock")
    }
}

/// Resolve the Linux daemon Unix domain socket path, keeping
/// `{cache_dir}/{namespace}.sock` when it fits within
/// [`MAX_UNIX_SOCKET_PATH_BYTES`] (103 bytes, leaving room for the trailing
/// NUL in portable 104-byte `sun_path`) and deterministically falling back to
/// `$XDG_RUNTIME_DIR` or a validated private `/run/user/<euid>` directory with
/// a short hash of the primary path when `{cache_dir}/{namespace}.sock` would
/// overflow `sun_path`.
///
/// Never falls back into world-writable `/tmp` or `/var/tmp` (which would
/// allow local IPC hijacking or lock-file DoS by another user): if no private
/// short runtime directory is available, returns the original `primary` path
/// so daemon startup and connect fail closed with a clear `sun_path` error.
#[cfg(any(target_os = "linux", all(unix, test)))]
pub fn resolve_linux_unix_socket_path(
    namespace: &str,
    cache_dir: &str,
    xdg_runtime_dir: Option<&str>,
    private_run_user_dir: Option<&str>,
) -> String {
    let primary = format!("{cache_dir}/{namespace}.sock");
    if primary.len() <= MAX_UNIX_SOCKET_PATH_BYTES {
        return primary;
    }

    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(primary.as_bytes());
    let tag = format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    );

    let try_private_dir = |dir: &str| -> Option<String> {
        let trimmed = dir.trim_end_matches('/');
        if trimmed.is_empty() || !trimmed.starts_with('/') || is_world_tmp_path(Path::new(trimmed))
        {
            return None;
        }
        let named = format!("{trimmed}/{namespace}-{tag}.sock");
        if named.len() <= MAX_UNIX_SOCKET_PATH_BYTES {
            return Some(named);
        }
        let compact = format!("{trimmed}/cua-{tag}.sock");
        if compact.len() <= MAX_UNIX_SOCKET_PATH_BYTES {
            return Some(compact);
        }
        None
    };

    if let Some(xdg) = xdg_runtime_dir {
        if let Some(short) = try_private_dir(xdg) {
            return short;
        }
    }
    if let Some(run_user) = private_run_user_dir {
        if let Some(short) = try_private_dir(run_user) {
            return short;
        }
    }
    // Fail closed rather than placing a deterministic IPC socket/lock in
    // world-writable `/tmp`.
    primary
}

fn pid_file(namespace: &str, cache_dir: &str) -> String {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        format!("{cache_dir}/{namespace}.pid")
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (namespace, cache_dir);
        "/tmp/cua-driver.pid".to_owned()
    }
}

fn state_dir(namespace: &str, env: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    #[cfg(target_os = "macos")]
    let root = env("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("Library")
        .join("Application Support");
    #[cfg(target_os = "linux")]
    let root = env("XDG_STATE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    #[cfg(target_os = "windows")]
    let root = env("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:/Temp"));
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let root = {
        let _ = env;
        PathBuf::from("/tmp")
    };
    root.join(namespace)
}

fn skills_home(namespace: &str, env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if let Some(home) = var_string(env, DRIVER_HOME_OVERRIDE) {
        return Some(PathBuf::from(home));
    }
    let user_home = if cfg!(windows) {
        var_string(env, "USERPROFILE")
    } else {
        var_string(env, "HOME")
    }?;
    Some(PathBuf::from(user_home).join(format!(".{namespace}")))
}

fn package_home(namespace: &str, env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if let Some(home) = env(DRIVER_HOME_OVERRIDE).filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(home));
    }
    let user_home = if cfg!(windows) {
        env("USERPROFILE")
    } else {
        env("HOME")
    }?;
    Some(PathBuf::from(user_home).join(format!(".{namespace}")))
}

fn pipe_lock(socket: &str, env: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        // `%LOCALAPPDATA%` stays the same across a user's sessions where
        // `%TEMP%` may not. The file name is a fixed-length digest of the
        // uppercased name, because Windows compares pipe names
        // case-insensitively and a name can outgrow a path component.
        use sha2::Digest as _;
        let base = env("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let digest = sha2::Sha256::digest(socket.to_uppercase().as_bytes());
        base.join("cua-driver-pipe-locks")
            .join(format!("{digest:x}.lock"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = env;
        PathBuf::from(format!("{socket}.lock"))
    }
}

/// Resolve and validate the private per-user runtime directory used for
/// cross-process desktop lease locks.
///
/// - macOS: resolves `_CS_DARWIN_USER_CACHE_DIR` via `confstr` (ignoring
///   mutable `TMPDIR`), verifies `st_uid == geteuid()`, `O_NOFOLLOW`, and
///   mode `0700`, and fails closed (`lease_root_unavailable`) on any error.
/// - Linux: resolves `$XDG_RUNTIME_DIR` or `/run/user/<euid>` with the same
///   ownership/mode/symlink invariants. On logind hosts (`/run/systemd/seats`
///   present), fails closed if absent; otherwise allows a `0700` private
///   fallback under the user's cache directory. Never falls back to `/tmp`.
#[cfg(unix)]
pub fn resolve_private_lease_root() -> io::Result<PathBuf> {
    let euid = unsafe { libc::geteuid() };
    #[cfg(target_os = "macos")]
    {
        resolve_macos_lease_root_with(darwin_user_cache_dir, euid)
    }
    #[cfg(target_os = "linux")]
    {
        let xdg_runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let run_user = PathBuf::from(format!("/run/user/{euid}"));
        let has_logind_seats = Path::new("/run/systemd/seats").exists();
        let fallback_base = linux_private_fallback_base(&process_env);
        resolve_linux_lease_root_with(
            xdg_runtime.as_deref(),
            &run_user,
            has_logind_seats,
            fallback_base.as_deref(),
            euid,
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = euid;
        Err(lease_root_unavailable(
            "private per-user lease root is unsupported on this Unix platform",
        ))
    }
}

#[cfg(unix)]
fn lease_root_unavailable(reason: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{LEASE_ROOT_UNAVAILABLE_CODE}: {reason}"),
    )
}

#[cfg(unix)]
fn strip_trailing_slashes(path: &Path) -> PathBuf {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let mut bytes = path.as_os_str().as_bytes().to_vec();
    while bytes.len() > 1 && bytes.last() == Some(&b'/') {
        bytes.pop();
    }
    PathBuf::from(OsString::from_vec(bytes))
}

#[cfg(unix)]
fn is_world_tmp_path(path: &Path) -> bool {
    let clean = strip_trailing_slashes(path);
    clean == Path::new("/tmp")
        || clean == Path::new("/private/tmp")
        || clean == Path::new("/var/tmp")
        || clean == Path::new("/private/var/tmp")
}

/// Validate that `dir` exists, is not a symlink (`O_NOFOLLOW`), is a real
/// directory, is owned by `expected_uid`, and grants zero group/other bits
/// (`mode & 0o077 == 0`).
#[cfg(unix)]
pub fn validate_private_dir_for_uid(dir: &Path, expected_uid: u32) -> io::Result<()> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let clean = strip_trailing_slashes(dir);
    if !clean.is_absolute() {
        return Err(lease_root_unavailable("lease root path must be absolute"));
    }
    if is_world_tmp_path(&clean) {
        return Err(lease_root_unavailable(
            "world-writable temporary directory cannot serve as a lease root",
        ));
    }
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&clean)
        .map_err(|error| {
            lease_root_unavailable(format!(
                "open private directory {}: {error}",
                clean.display()
            ))
        })?;
    let fd_meta = opened.metadata().map_err(|error| {
        lease_root_unavailable(format!("stat private directory fd: {error}"))
    })?;
    let path_meta = std::fs::symlink_metadata(&clean).map_err(|error| {
        lease_root_unavailable(format!(
            "lstat private directory {}: {error}",
            clean.display()
        ))
    })?;
    if !fd_meta.is_dir()
        || !path_meta.file_type().is_dir()
        || fd_meta.uid() != expected_uid
        || path_meta.uid() != expected_uid
        || (fd_meta.mode() & 0o077) != 0
        || (path_meta.mode() & 0o077) != 0
        || fd_meta.dev() != path_meta.dev()
        || fd_meta.ino() != path_meta.ino()
    {
        return Err(lease_root_unavailable(format!(
            "unsafe private directory {} (expected uid {expected_uid}, mode 0700)",
            clean.display()
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn ensure_private_subdir(root: &Path, child: &str, expected_uid: u32) -> io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;

    let clean_root = strip_trailing_slashes(root);
    validate_private_dir_for_uid(&clean_root, expected_uid)?;
    let subdir = clean_root.join(child);
    match std::fs::DirBuilder::new().mode(0o700).create(&subdir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(lease_root_unavailable(format!(
                "create private lease directory {}: {error}",
                subdir.display()
            )));
        }
    }
    validate_private_dir_for_uid(&subdir, expected_uid)?;
    Ok(subdir)
}

#[cfg(target_os = "macos")]
fn darwin_user_cache_dir() -> io::Result<PathBuf> {
    use std::ffi::CStr;
    const MAX_CONFSTR_BUFFER: usize = 65_536;

    // SAFETY: with a null buffer and zero length `confstr` only reports the
    // required buffer size including the terminating NUL byte.
    let needed = unsafe { libc::confstr(libc::_CS_DARWIN_USER_CACHE_DIR, std::ptr::null_mut(), 0) };
    if needed == 0 || needed > MAX_CONFSTR_BUFFER {
        return Err(lease_root_unavailable(
            "confstr(_CS_DARWIN_USER_CACHE_DIR) unavailable",
        ));
    }
    let mut buf = vec![0 as libc::c_char; needed];
    // SAFETY: `buf` has length `needed`.
    let written =
        unsafe { libc::confstr(libc::_CS_DARWIN_USER_CACHE_DIR, buf.as_mut_ptr(), needed) };
    if written == 0 || written > needed {
        return Err(lease_root_unavailable(
            "confstr(_CS_DARWIN_USER_CACHE_DIR) read failed",
        ));
    }
    // SAFETY: `confstr` NUL-terminates within `needed` bytes.
    let raw = unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_str()
        .map_err(|_| lease_root_unavailable("darwin user cache dir is not valid UTF-8"))?;
    let clean = strip_trailing_slashes(Path::new(raw));
    if !clean.is_absolute() {
        return Err(lease_root_unavailable(
            "darwin user cache dir is not absolute",
        ));
    }
    Ok(clean)
}

#[cfg(unix)]
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn resolve_macos_lease_root_with(
    lookup: impl FnOnce() -> io::Result<PathBuf>,
    expected_uid: u32,
) -> io::Result<PathBuf> {
    let root = lookup().map_err(|error| {
        if error.to_string().contains(LEASE_ROOT_UNAVAILABLE_CODE) {
            error
        } else {
            lease_root_unavailable(error)
        }
    })?;
    ensure_private_subdir(&root, RELEASE_NAMESPACE, expected_uid)
}

#[cfg(target_os = "linux")]
fn linux_private_fallback_base(env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if let Some(cache_home) = env("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(cache_home);
        if path.is_absolute() {
            return Some(path);
        }
    }
    env("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|home| home.join(".cache"))
}

#[cfg(unix)]
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn resolve_linux_lease_root_with(
    xdg_runtime_dir: Option<&Path>,
    run_user_dir: &Path,
    has_logind_seats: bool,
    fallback_base: Option<&Path>,
    expected_uid: u32,
) -> io::Result<PathBuf> {
    if let Some(runtime_dir) = xdg_runtime_dir {
        return ensure_private_subdir(runtime_dir, RELEASE_NAMESPACE, expected_uid);
    }

    match std::fs::symlink_metadata(run_user_dir) {
        Ok(_) => return ensure_private_subdir(run_user_dir, RELEASE_NAMESPACE, expected_uid),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(lease_root_unavailable(format!(
                "inspect {}: {error}",
                run_user_dir.display()
            )));
        }
    }

    if has_logind_seats {
        return Err(lease_root_unavailable(format!(
            "XDG_RUNTIME_DIR unset and {} absent on logind host",
            run_user_dir.display()
        )));
    }

    let Some(base) = fallback_base else {
        return Err(lease_root_unavailable(
            "no private fallback directory available without XDG_RUNTIME_DIR",
        ));
    };
    let clean_base = strip_trailing_slashes(base);
    if !clean_base.is_absolute() || is_world_tmp_path(&clean_base) {
        return Err(lease_root_unavailable(
            "unsafe private fallback base directory",
        ));
    }
    std::fs::create_dir_all(&clean_base).map_err(|error| {
        lease_root_unavailable(format!(
            "create fallback cache base {}: {error}",
            clean_base.display()
        ))
    })?;
    let runtime_root = clean_base.join(format!("{RELEASE_NAMESPACE}-runtime-{expected_uid}"));
    {
        use std::os::unix::fs::DirBuilderExt;
        match std::fs::DirBuilder::new().mode(0o700).create(&runtime_root) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(lease_root_unavailable(format!(
                    "create private fallback root {}: {error}",
                    runtime_root.display()
                )));
            }
        }
    }
    ensure_private_subdir(&runtime_root, RELEASE_NAMESPACE, expected_uid)
}

#[cfg(all(test, unix))]
mod lease_root_tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn make_private_dir(path: &Path) {
        std::fs::create_dir_all(path).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn rejects_symlink_world_writable_and_foreign_uid_dirs() {
        let euid = unsafe { libc::geteuid() };
        let tmp = tempfile::tempdir().unwrap();

        // 0777 directory fails closed.
        let wide = tmp.path().join("wide");
        std::fs::create_dir(&wide).unwrap();
        std::fs::set_permissions(&wide, std::fs::Permissions::from_mode(0o777)).unwrap();
        let err = validate_private_dir_for_uid(&wide, euid).unwrap_err();
        assert!(err.to_string().contains(LEASE_ROOT_UNAVAILABLE_CODE), "{err}");

        // Symlink to a valid 0700 directory fails closed (O_NOFOLLOW).
        let target = tmp.path().join("real");
        make_private_dir(&target);
        let link = tmp.path().join("link");
        symlink(&target, &link).unwrap();
        let err = validate_private_dir_for_uid(&link, euid).unwrap_err();
        assert!(err.to_string().contains(LEASE_ROOT_UNAVAILABLE_CODE), "{err}");

        // Foreign UID fails closed.
        let foreign_uid = euid.wrapping_add(1);
        let err = validate_private_dir_for_uid(&target, foreign_uid).unwrap_err();
        assert!(err.to_string().contains(LEASE_ROOT_UNAVAILABLE_CODE), "{err}");

        // /tmp itself is always rejected.
        let err = validate_private_dir_for_uid(Path::new("/tmp"), euid).unwrap_err();
        assert!(err.to_string().contains(LEASE_ROOT_UNAVAILABLE_CODE), "{err}");
    }

    #[test]
    fn macos_resolver_fails_closed_on_lookup_error_never_falls_back_to_tmp() {
        let euid = unsafe { libc::geteuid() };
        let err = resolve_macos_lease_root_with(
            || Err(io::Error::other("confstr lookup failed")),
            euid,
        )
        .unwrap_err();
        assert!(err.to_string().contains(LEASE_ROOT_UNAVAILABLE_CODE), "{err}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_lease_root_ignores_tmpdir_override() {
        let baseline = resolve_private_lease_root().expect("confstr lease root");
        assert!(
            !baseline.starts_with("/tmp") && !baseline.starts_with("/private/tmp"),
            "lease root must not live in /tmp: {}",
            baseline.display()
        );
        let prior = std::env::var_os("TMPDIR");
        std::env::set_var("TMPDIR", "/tmp/cua-tmpdir-override-test");
        let after = resolve_private_lease_root().expect("confstr lease root under TMPDIR override");
        match prior {
            Some(value) => std::env::set_var("TMPDIR", value),
            None => std::env::remove_var("TMPDIR"),
        }
        assert_eq!(baseline, after);
    }

    #[test]
    fn linux_logind_host_fails_closed_without_runtime_dir_and_allows_private_fallback_only_without_logind() {
        let euid = unsafe { libc::geteuid() };
        let tmp = tempfile::tempdir().unwrap();
        let missing_run_user = tmp.path().join("missing-run-user");
        let fallback_base = tmp.path().join("cache-base");

        // Logind host (/run/systemd/seats present) with no XDG_RUNTIME_DIR or /run/user/<euid>: fail closed.
        let err = resolve_linux_lease_root_with(
            None,
            &missing_run_user,
            true,
            Some(&fallback_base),
            euid,
        )
        .unwrap_err();
        assert!(err.to_string().contains(LEASE_ROOT_UNAVAILABLE_CODE), "{err}");

        // Non-logind host (/run/systemd/seats absent): creates 0700 private fallback under cache base.
        let resolved = resolve_linux_lease_root_with(
            None,
            &missing_run_user,
            false,
            Some(&fallback_base),
            euid,
        )
        .expect("non-logind private fallback");
        assert!(resolved.starts_with(&fallback_base));
        validate_private_dir_for_uid(&resolved, euid).unwrap();

        // Explicit XDG_RUNTIME_DIR with 0777 fails closed even on non-logind hosts.
        let wide_xdg = tmp.path().join("wide-xdg");
        std::fs::create_dir(&wide_xdg).unwrap();
        std::fs::set_permissions(&wide_xdg, std::fs::Permissions::from_mode(0o777)).unwrap();
        let err = resolve_linux_lease_root_with(
            Some(&wide_xdg),
            &missing_run_user,
            false,
            Some(&fallback_base),
            euid,
        )
        .unwrap_err();
        assert!(err.to_string().contains(LEASE_ROOT_UNAVAILABLE_CODE), "{err}");

        // Valid 0700 XDG_RUNTIME_DIR succeeds.
        let good_xdg = tmp.path().join("good-xdg");
        make_private_dir(&good_xdg);
        let resolved = resolve_linux_lease_root_with(
            Some(&good_xdg),
            &missing_run_user,
            true,
            None,
            euid,
        )
        .expect("valid XDG_RUNTIME_DIR");
        assert_eq!(resolved, good_xdg.join(RELEASE_NAMESPACE));
        validate_private_dir_for_uid(&resolved, euid).unwrap();
    }

    #[test]
    fn linux_socket_path_keeps_short_cache_path_and_falls_back_when_overlong() {
        // Normal short path stays unchanged under cache_dir.
        let short = resolve_linux_unix_socket_path(
            RELEASE_NAMESPACE,
            "/home/alice/.cache/cua-driver",
            Some("/run/user/1000"),
            Some("/run/user/1000"),
        );
        assert_eq!(short, "/home/alice/.cache/cua-driver/cua-driver.sock");
        assert!(short.len() <= MAX_UNIX_SOCKET_PATH_BYTES);

        // Overlong cache_dir (> 103 bytes total) falls back deterministically to XDG_RUNTIME_DIR.
        let long_cache = format!("/home/{}/.cache/cua-driver", "a".repeat(80));
        let long_primary = format!("{long_cache}/{RELEASE_NAMESPACE}.sock");
        assert!(long_primary.len() > MAX_UNIX_SOCKET_PATH_BYTES);

        let xdg_fallback = resolve_linux_unix_socket_path(
            RELEASE_NAMESPACE,
            &long_cache,
            Some("/run/user/1000/"),
            None,
        );
        assert!(xdg_fallback.starts_with("/run/user/1000/cua-driver-"));
        assert!(xdg_fallback.ends_with(".sock"));
        assert!(xdg_fallback.len() <= MAX_UNIX_SOCKET_PATH_BYTES);
        // Deterministic across daemon and client invocations.
        assert_eq!(
            xdg_fallback,
            resolve_linux_unix_socket_path(
                RELEASE_NAMESPACE,
                &long_cache,
                Some("/run/user/1000"),
                None,
            )
        );

        // Distinct long homes get distinct fallback paths (no collision).
        let other_long_cache = format!("/home/{}/.cache/cua-driver", "b".repeat(80));
        let other_fallback = resolve_linux_unix_socket_path(
            RELEASE_NAMESPACE,
            &other_long_cache,
            Some("/run/user/1000"),
            None,
        );
        assert_ne!(xdg_fallback, other_fallback);

        // Unset or relative XDG_RUNTIME_DIR uses validated private /run/user/<euid>.
        let run_user_fallback = resolve_linux_unix_socket_path(
            RELEASE_NAMESPACE,
            &long_cache,
            Some("relative/dir"),
            Some("/run/user/1000"),
        );
        assert_eq!(run_user_fallback, xdg_fallback);

        // World-writable /tmp XDG_RUNTIME_DIR is rejected, falling back to private /run/user/<euid>.
        let rejected_tmp_xdg = resolve_linux_unix_socket_path(
            RELEASE_NAMESPACE,
            &long_cache,
            Some("/tmp"),
            Some("/run/user/1000"),
        );
        assert_eq!(rejected_tmp_xdg, xdg_fallback);

        // Overlong namespace still fits in private /run/user/<euid> via compact `cua-<tag>.sock`.
        let huge_ns = "n".repeat(100);
        let bounded = resolve_linux_unix_socket_path(
            &huge_ns,
            &long_cache,
            Some("/run/user/1000"),
            None,
        );
        assert!(bounded.starts_with("/run/user/1000/cua-"));
        assert!(bounded.len() <= MAX_UNIX_SOCKET_PATH_BYTES);

        // When no private runtime dir fits or is available, never fall back to world-writable /tmp:
        // return the overlong primary path so serve/connect fail closed with a clear diagnostic.
        let fail_closed =
            resolve_linux_unix_socket_path(RELEASE_NAMESPACE, &long_cache, None, None);
        assert_eq!(fail_closed, long_primary);
        assert!(!fail_closed.starts_with("/tmp"));

        let huge_xdg = format!("/run/user/{}", "x".repeat(95));
        let fail_closed_huge_xdg = resolve_linux_unix_socket_path(
            RELEASE_NAMESPACE,
            &long_cache,
            Some(&huge_xdg),
            None,
        );
        assert_eq!(fail_closed_huge_xdg, long_primary);
    }
}
