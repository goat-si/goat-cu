// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Linux worker containment: process group, parent-death signal, resource
//! limits, `PR_SET_NO_NEW_PRIVS`, and the [`crate::linux_sandbox`] worker
//! profile — a Landlock ruleset that confines reads, executes and writes to an
//! exact allowlist, and a seccomp filter that denies every socket, `io_uring`,
//! process creation, debugger attachment and cross-process memory access.
//!
//! Landlock and seccomp are the two unprivileged kernel facilities a parent can
//! install on a child without root, a namespace or a helper binary. Neither is
//! sufficient alone:
//!
//! - Landlock has no hook for `unix_stream_connect` through ABI 5, so it cannot
//!   stop the worker from reaching the X11, Wayland, D-Bus or `ssh-agent`
//!   sockets. The seccomp filter denies socket creation outright instead, which
//!   removes every route — local and external — because the worker also
//!   inherits no descriptors.
//! - seccomp cannot express a path policy, and it does not see `io_uring`'s
//!   asynchronous operations at all, which is why `io_uring_setup` is denied
//!   rather than filtered.
//!
//! Both are prepared in the parent so that a kernel without them fails the
//! launch with a stable error instead of degrading silently.

use std::os::unix::process::CommandExt;
use std::path::Path;

use cua_driver_contract::VisualParseError;

use crate::linux_sandbox::{self, SandboxError, SandboxOperation, SandboxPolicy, SandboxProfile};

use super::unix::{apply_resource_limits, base_command, ProcessGroupGuard};
use super::{
    containment_error, os_detail, spawn_error, unsupported_error, ContainedChild,
    ContainmentLimits, FilesystemBoundary,
};

pub(super) type Guard = ProcessGroupGuard;
pub(super) type Process = super::unix::Process;
pub(super) type WorkerStdin = tokio::process::ChildStdin;
pub(super) type WorkerStdout = tokio::process::ChildStdout;

pub(super) async fn spawn(
    executable: &Path,
    args: &[String],
    working_directory: &Path,
    boundary: &FilesystemBoundary,
    limits: &ContainmentLimits,
) -> Result<ContainedChild, VisualParseError> {
    // Both layers are built in the parent so an unsupported kernel or
    // architecture is reported explicitly rather than as an opaque
    // `pre_exec` failure after the point of no return.
    let sandbox = linux_sandbox::prepare(&worker_policy(boundary)).map_err(worker_error)?;
    let launch = sandbox.launch(executable);

    let mut command = base_command(Path::new(&launch.program), working_directory);
    command
        .args(&launch.leading_arguments)
        .args(args)
        .current_dir(working_directory);
    command.process_group(0);

    let max_memory_bytes = limits.max_memory_bytes;
    let max_cpu_seconds = limits.max_cpu_seconds();
    let max_open_files = limits.max_open_files;
    // Runs between fork and exec, before the sandbox hook below. It only
    // makes raw syscalls and allocates nothing.
    unsafe {
        command.as_std_mut().pre_exec(move || {
            apply_resource_limits(Some(max_memory_bytes), max_cpu_seconds, max_open_files)
        });
    }
    // Sets the parent-death signal and no-new-privileges, applies Landlock,
    // marks inherited descriptors close-on-exec and installs seccomp.
    sandbox.install(command.as_std_mut());

    let mut child = command.spawn().map_err(spawn_error)?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    // seccomp denies `fork`, `clone` without `CLONE_THREAD`, `setsid` and
    // `setpgid`, so the worker is provably the only member of its process
    // group and the group is empty once it is reaped.
    let guard = ProcessGroupGuard::new(child.id(), false);
    Ok(ContainedChild {
        guard,
        process: Process::new(child),
        stdin,
        stdout,
    })
}

/// The worker's sandbox: its own boundary, the worker profile, and no
/// bubblewrap layer, which would add a helper binary this contract does not
/// require.
fn worker_policy(boundary: &FilesystemBoundary) -> SandboxPolicy {
    SandboxPolicy {
        readable: boundary.readable.clone(),
        writable: boundary.writable.clone(),
        executables: boundary.executables.clone(),
        ..SandboxPolicy::new(SandboxProfile::Worker)
    }
}

/// Report a sandbox failure in the perception worker's vocabulary. Detail is
/// limited to an operating-system status: paths never reach the caller.
fn worker_error(error: SandboxError) -> VisualParseError {
    match error {
        SandboxError::LandlockUnavailable => unsupported_error(
            "this Linux kernel does not provide the Landlock filesystem containment the perception worker requires",
        ),
        SandboxError::LandlockAbiTooOld { .. } => unsupported_error(
            "this Linux kernel cannot restrict file truncation for the perception worker",
        ),
        SandboxError::SeccompUnavailable => unsupported_error(
            "this Linux kernel does not provide the seccomp containment the perception worker requires",
        ),
        SandboxError::UnsupportedArchitecture => unsupported_error(
            "the perception worker has no seccomp containment for this Linux architecture",
        ),
        SandboxError::InvalidPath => containment_error(
            "a path for the Linux worker sandbox contains an interior NUL",
            None,
        ),
        SandboxError::Os { operation, source } => containment_error(
            match operation {
                SandboxOperation::CreateRuleset => {
                    "failed to create the Landlock ruleset for the perception worker"
                }
                SandboxOperation::AddRule => {
                    "failed to grant a path in the Landlock ruleset for the perception worker"
                }
                SandboxOperation::OpenPath => "failed to open a path for the Linux worker sandbox",
                SandboxOperation::PrepareSeccompProgram => {
                    "failed to prepare the seccomp filter for the perception worker"
                }
            },
            os_detail(&source),
        ),
        // The worker policy never asks for bubblewrap.
        SandboxError::BubblewrapUnavailable { .. }
        | SandboxError::BubblewrapUnsupportedProfile(_) => containment_error(
            "the perception worker sandbox requested an unavailable layer",
            None,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_contract::VisualParseErrorCode;

    #[test]
    fn the_worker_policy_is_the_strict_profile_over_the_exact_boundary() {
        let boundary = FilesystemBoundary {
            readable: vec!["/models/a".into()],
            writable: vec!["/run/worker".into()],
            executables: vec!["/opt/worker/bin".into()],
        };
        let policy = worker_policy(&boundary);
        assert_eq!(policy.profile, SandboxProfile::Worker);
        assert_eq!(policy.bubblewrap, linux_sandbox::BubblewrapMode::Off);
        assert!(policy.kill_on_parent_death);
        assert_eq!(policy.readable, boundary.readable);
        assert_eq!(policy.writable, boundary.writable);
        assert_eq!(policy.executables, boundary.executables);
        assert!(policy.devices.is_empty());
    }

    #[test]
    fn a_missing_kernel_facility_is_an_unsupported_platform() {
        for error in [
            SandboxError::LandlockUnavailable,
            SandboxError::LandlockAbiTooOld { abi: 2 },
            SandboxError::SeccompUnavailable,
            SandboxError::UnsupportedArchitecture,
        ] {
            assert_eq!(
                worker_error(error).code,
                VisualParseErrorCode::UnsupportedPlatform
            );
        }
        let failed = worker_error(SandboxError::Os {
            operation: SandboxOperation::AddRule,
            source: std::io::Error::from_raw_os_error(libc::EBADF),
        });
        assert_eq!(failed.code, VisualParseErrorCode::WorkerLaunchFailed);
    }
}
