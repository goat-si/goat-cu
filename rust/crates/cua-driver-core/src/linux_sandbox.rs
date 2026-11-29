// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Reusable Linux sandbox primitives for subprocesses the driver launches.
//!
//! Three unprivileged kernel facilities are combined into named profiles:
//!
//! - **Landlock** confines which paths a process may read, execute or modify.
//!   Rulesets are built in the parent and applied with
//!   `landlock_restrict_self` between `fork` and `exec`.
//! - **seccomp-bpf** denies whole syscall families (sockets, `io_uring`,
//!   debugger attachment, namespaces, kernel administration) that no path
//!   policy can express.
//! - **bubblewrap** (`bwrap`), when a policy asks for it, adds fresh user,
//!   PID, IPC, UTS, cgroup and (for workers) network namespaces plus a mount
//!   view that contains only the granted paths. bubblewrap must mount, which a
//!   Landlock domain forbids, so a bubblewrap launch replaces the Landlock
//!   layer with its mount view and hands the seccomp program to bubblewrap,
//!   which installs it immediately before the final `exec`.
//!
//! Every layer a policy names is mandatory. [`prepare`] probes the kernel and
//! the bubblewrap install before anything is forked and returns a
//! [`SandboxError`] when any layer is missing, so a caller can refuse the
//! launch instead of running a weaker process. [`probe`] reports the same
//! facts as structured, serializable [`SandboxCapabilities`].
//!
//! Profiles:
//!
//! | Profile | Reads | Writes | Execute | Network | New processes |
//! |---|---|---|---|---|---|
//! | [`SandboxProfile::Worker`] | allowlist | allowlist | exact files | denied | denied |
//! | [`SandboxProfile::Helper`] | allowlist | allowlist | exact files | allowed | allowed |
//! | [`SandboxProfile::Browser`] | unrestricted | allowlist | unrestricted | allowed | allowed |
//!
//! No profile may attach a debugger to, read or write the memory of, or take
//! descriptors from another process. Under bubblewrap, "exact files" widens
//! to everything in the mount view: bubblewrap cannot bind a writable tree
//! `noexec`, so a file the process writes there can be executed (see
//! [`BubblewrapMode::Required`]).
//!
//! Policy construction (Landlock rules, BPF programs, bubblewrap arguments)
//! is pure and unit tested; the live tests launch a real sandboxed child for
//! each profile.

use std::ffi::{CString, OsString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::Serialize;

const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;
const SYS_CLOSE_RANGE: libc::c_long = 436;
const CLOSE_RANGE_CLOEXEC: u32 = 1 << 2;
// musl's libc crate lacks the number.
#[cfg(target_arch = "x86_64")]
const SYS_KEXEC_FILE_LOAD: libc::c_long = 320;
#[cfg(target_arch = "aarch64")]
const SYS_KEXEC_FILE_LOAD: libc::c_long = 294;

const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 1 << 8;
const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
/// Landlock ABI 2.
const LANDLOCK_ACCESS_FS_REFER: u64 = 1 << 13;
/// Landlock ABI 3.
const LANDLOCK_ACCESS_FS_TRUNCATE: u64 = 1 << 14;

/// The oldest Landlock ABI any profile accepts. ABI 3 is the first that can
/// restrict truncation; without it a "read-only" file could still be emptied.
pub const MINIMUM_LANDLOCK_ABI: u32 = 3;

/// Every filesystem right Landlock ABI 1-3 can restrict.
const LANDLOCK_ALL_ACCESS: u64 = LANDLOCK_ACCESS_FS_EXECUTE
    | LANDLOCK_ACCESS_FS_WRITE_FILE
    | LANDLOCK_ACCESS_FS_READ_FILE
    | LANDLOCK_ACCESS_FS_READ_DIR
    | LANDLOCK_ACCESS_FS_REMOVE_DIR
    | LANDLOCK_ACCESS_FS_REMOVE_FILE
    | LANDLOCK_ACCESS_FS_MAKE_CHAR
    | LANDLOCK_ACCESS_FS_MAKE_DIR
    | LANDLOCK_ACCESS_FS_MAKE_REG
    | LANDLOCK_ACCESS_FS_MAKE_SOCK
    | LANDLOCK_ACCESS_FS_MAKE_FIFO
    | LANDLOCK_ACCESS_FS_MAKE_BLOCK
    | LANDLOCK_ACCESS_FS_MAKE_SYM
    | LANDLOCK_ACCESS_FS_REFER
    | LANDLOCK_ACCESS_FS_TRUNCATE;

/// Every right that changes the filesystem. A profile that handles only these
/// leaves reads and execution to the process's ordinary permissions.
const LANDLOCK_MODIFY_ACCESS: u64 = LANDLOCK_ALL_ACCESS
    & !(LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR);

/// Read a directory tree without making every file beneath it executable.
const LANDLOCK_READ_TREE: u64 = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;
/// Immutable system trees contain the ELF interpreter used during `execve`.
/// They remain executable, while caller-controlled readable/writable roots do
/// not acquire this right.
const LANDLOCK_SYSTEM_READ_TREE: u64 = LANDLOCK_READ_TREE | LANDLOCK_ACCESS_FS_EXECUTE;
/// Read a single file. Directory-only rights would make `landlock_add_rule`
/// reject a rule whose target is not a directory.
const LANDLOCK_READ_FILE_ONLY: u64 = LANDLOCK_ACCESS_FS_READ_FILE;
/// Execute one exact, prevalidated entry point.
const LANDLOCK_EXECUTABLE_FILE: u64 = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_EXECUTE;
/// Writable trees remain readable and may create/remove entries, but code
/// written there must never become executable inside the sandbox.
const LANDLOCK_WRITABLE_TREE: u64 = LANDLOCK_ALL_ACCESS & !LANDLOCK_ACCESS_FS_EXECUTE;
/// Read and write one character device, without being able to create, replace
/// or remove anything beside it.
const LANDLOCK_DEVICE_ACCESS: u64 =
    LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE | LANDLOCK_ACCESS_FS_TRUNCATE;

/// Immutable system directories the native loader and common runtimes read.
/// Each is optional: a distribution that does not have one simply contributes
/// no rule. None of them expose user data.
const SYSTEM_READ_TREES: &[&str] = &[
    "/lib",
    "/lib64",
    "/usr/lib",
    "/usr/lib64",
    "/usr/lib32",
    "/usr/libexec",
    "/etc/ld.so.conf.d",
    "/sys/devices/system/cpu",
];

/// Exact system files the loader and allocator read. Whole-directory rules for
/// `/etc`, `/proc` and `/sys` would expose credentials and other processes, so
/// only these files are granted.
const SYSTEM_READ_FILES: &[&str] = &[
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.preload",
    "/proc/cpuinfo",
    "/proc/meminfo",
    "/proc/stat",
    "/proc/sys/vm/overcommit_memory",
    "/proc/sys/vm/max_map_count",
];

/// The only devices a sandboxed process may open by default. A rule beneath
/// `/dev` itself would let a process running as root reach `/dev/mem` or a raw
/// block device.
const DEVICE_NODES: &[&str] = &[
    "/dev/null",
    "/dev/zero",
    "/dev/full",
    "/dev/random",
    "/dev/urandom",
];

/// Fixed install locations searched for bubblewrap. The search path is never
/// taken from the environment, and a candidate must be root-owned and not
/// group/world-writable, so an unprivileged writer cannot substitute it.
const BUBBLEWRAP_CANDIDATES: &[&str] = &["/usr/bin/bwrap", "/bin/bwrap"];

const SECCOMP_SET_MODE_FILTER: libc::c_ulong = 1;
const SECCOMP_GET_ACTION_AVAIL: libc::c_ulong = 2;

const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_KILL_THREAD: u32 = 0x0000_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;

const BPF_LD: u16 = 0x00;
const BPF_W: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
const BPF_ALU: u16 = 0x04;
const BPF_AND: u16 = 0x50;
const BPF_JMP: u16 = 0x05;
const BPF_JEQ: u16 = 0x10;
// Only x86_64 needs an ordered compare (the x32 syscall-number range check).
#[cfg(target_arch = "x86_64")]
const BPF_JGE: u16 = 0x30;
const BPF_K: u16 = 0x00;
const BPF_RET: u16 = 0x06;

/// Offsets into `struct seccomp_data`.
const SECCOMP_DATA_NR: u32 = 0;
const SECCOMP_DATA_ARCH: u32 = 4;
/// Low half of `args[0]` on a little-endian target.
const SECCOMP_DATA_ARG0_LOW: u32 = 16;

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xC000_00B7;
/// x32 shares `AUDIT_ARCH_X86_64` but renumbers its syscalls, so a filter
/// written against the 64-bit table does not describe it.
#[cfg(target_arch = "x86_64")]
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

#[repr(C)]
struct LandlockRulesetAttr {
    handled_access_fs: u64,
}

// The kernel declares `landlock_path_beneath_attr` as packed; an unpacked
// layout would add four bytes of tail padding and be rejected.
#[repr(C, packed)]
struct LandlockPathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

/// What a sandboxed subprocess is, which decides every layer's shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxProfile {
    /// Untrusted code that only computes: reads, writes and executes an exact
    /// allowlist, opens no socket of any kind, creates no process and can only
    /// signal its own threads.
    Worker,
    /// A driver-owned helper that must talk to the desktop (compositor, D-Bus)
    /// and may start children: the same filesystem allowlist as a worker, but
    /// sockets and process creation stay available. Debugger attachment,
    /// cross-process memory, namespaces, mounts and kernel administration are
    /// denied.
    Helper,
    /// A Chromium-family browser on a driver-owned profile. Chromium builds its
    /// own namespace and seccomp sandbox for renderers, which needs `clone`,
    /// `unshare` and `chroot`, and it reads fonts, configuration and
    /// libraries from all over the system. The profile therefore confines only
    /// where the browser may write, and denies cross-process access and the
    /// kernel interfaces a browser never needs. Cross-process access includes
    /// `ptrace`, so a crash reporter cannot attach to a crashed renderer.
    Browser,
}

impl SandboxProfile {
    /// Whether Landlock confines reads (and execution) to an allowlist.
    pub const fn confines_reads(self) -> bool {
        !matches!(self, Self::Browser)
    }

    /// Whether the seccomp filter denies every socket.
    pub const fn denies_network(self) -> bool {
        matches!(self, Self::Worker)
    }

    /// Whether the seccomp filter denies creating another process.
    pub const fn denies_process_creation(self) -> bool {
        matches!(self, Self::Worker)
    }

    /// Whether the profile can run inside bubblewrap. A browser cannot: its own
    /// renderer sandbox needs namespaces bubblewrap has already consumed.
    pub const fn supports_bubblewrap(self) -> bool {
        !matches!(self, Self::Browser)
    }

    const fn handled_access(self) -> u64 {
        if self.confines_reads() {
            LANDLOCK_ALL_ACCESS
        } else {
            LANDLOCK_MODIFY_ACCESS
        }
    }
}

/// Whether a launch adds the bubblewrap namespace layer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BubblewrapMode {
    /// Landlock and seccomp only.
    #[default]
    Off,
    /// Namespaces and a bubblewrap mount view, plus seccomp. The launch fails
    /// when bubblewrap is missing or cannot create namespaces on this host.
    ///
    /// The mount view replaces Landlock, because a Landlock domain forbids the
    /// mounts bubblewrap makes. Reads and writes stay confined to the granted
    /// paths and the system trees, and paths outside the view do not exist.
    /// Execution is weaker than with Landlock: bubblewrap cannot bind a
    /// writable tree `noexec`, so a file written there can be executed. Use
    /// [`BubblewrapMode::Off`] when exact-file execution matters more than
    /// namespace isolation.
    Required,
}

/// One sandboxed launch: a profile and the paths it may use.
///
/// Every path must be absolute. Callers should canonicalize paths they derive
/// from untrusted input; symlinks are followed when rules are created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxPolicy {
    pub profile: SandboxProfile,
    /// Directories the process may read (profiles that confine reads).
    pub readable: Vec<PathBuf>,
    /// Directories the process may read and modify; never executable.
    pub writable: Vec<PathBuf>,
    /// Exact files the process may execute (profiles that confine reads).
    pub executables: Vec<PathBuf>,
    /// Character devices beyond the fixed `/dev/null`-style set, for example a
    /// GPU render node. Each must already exist.
    pub devices: Vec<PathBuf>,
    pub bubblewrap: BubblewrapMode,
    /// Deliver `SIGKILL` to the sandboxed process when its parent exits.
    pub kill_on_parent_death: bool,
}

impl SandboxPolicy {
    pub fn new(profile: SandboxProfile) -> Self {
        Self {
            profile,
            readable: Vec::new(),
            writable: Vec::new(),
            executables: Vec::new(),
            devices: Vec::new(),
            bubblewrap: BubblewrapMode::Off,
            kill_on_parent_death: true,
        }
    }
}

/// Why a sandbox could not be prepared. Every variant means the process must
/// not be started.
#[derive(Debug)]
pub enum SandboxError {
    /// The kernel has no Landlock, or it is disabled.
    LandlockUnavailable,
    /// Landlock is older than [`MINIMUM_LANDLOCK_ABI`].
    LandlockAbiTooOld { abi: u32 },
    /// The kernel cannot install seccomp filters.
    SeccompUnavailable,
    /// No seccomp program exists for this CPU architecture.
    UnsupportedArchitecture,
    /// The policy asks for bubblewrap and this host cannot provide it.
    BubblewrapUnavailable { status: BubblewrapStatus },
    /// The profile cannot run inside bubblewrap.
    BubblewrapUnsupportedProfile(SandboxProfile),
    /// A policy path is relative or contains a NUL byte.
    InvalidPath,
    /// A kernel call failed while building the sandbox.
    Os {
        operation: SandboxOperation,
        source: std::io::Error,
    },
}

/// The step that failed in [`SandboxError::Os`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxOperation {
    CreateRuleset,
    AddRule,
    OpenPath,
    PrepareSeccompProgram,
}

impl std::fmt::Display for SandboxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LandlockUnavailable => {
                f.write_str("this Linux kernel does not provide Landlock filesystem containment")
            }
            Self::LandlockAbiTooOld { abi } => write!(
                f,
                "this Linux kernel provides Landlock ABI {abi}; ABI {MINIMUM_LANDLOCK_ABI} or later is required to restrict file truncation"
            ),
            Self::SeccompUnavailable => {
                f.write_str("this Linux kernel does not provide seccomp filtering")
            }
            Self::UnsupportedArchitecture => {
                f.write_str("there is no seccomp sandbox for this Linux architecture")
            }
            Self::BubblewrapUnavailable { status } => {
                write!(f, "bubblewrap is required but {status}")
            }
            Self::BubblewrapUnsupportedProfile(profile) => {
                write!(f, "the {profile:?} sandbox profile cannot run inside bubblewrap")
            }
            Self::InvalidPath => {
                f.write_str("a sandbox path is relative or contains an interior NUL")
            }
            Self::Os { operation, source } => {
                let operation = match operation {
                    SandboxOperation::CreateRuleset => "create the Landlock ruleset",
                    SandboxOperation::AddRule => "grant a path in the Landlock ruleset",
                    SandboxOperation::OpenPath => "open a sandbox path",
                    SandboxOperation::PrepareSeccompProgram => "prepare the seccomp program",
                };
                write!(f, "failed to {operation}: {source}")
            }
        }
    }
}

impl std::error::Error for SandboxError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Os { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Whether bubblewrap can be used on this host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum BubblewrapStatus {
    /// No bubblewrap binary is installed at a trusted location.
    Missing,
    /// A binary exists but is not root-owned or is writable by others.
    Untrusted {
        path: PathBuf,
    },
    /// The binary could not create the namespaces a worker launch needs, for
    /// example because unprivileged user namespaces are disabled or restricted
    /// by a security module. `reason` is bubblewrap's own first error line.
    Unusable {
        path: PathBuf,
        reason: String,
    },
    Usable {
        path: PathBuf,
    },
}

impl std::fmt::Display for BubblewrapStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("no trusted bubblewrap binary is installed"),
            Self::Untrusted { path } => write!(
                f,
                "{} is not root-owned or is writable by other users",
                path.display()
            ),
            Self::Unusable { path, reason } => {
                write!(
                    f,
                    "{} cannot create namespaces here: {reason}",
                    path.display()
                )
            }
            Self::Usable { path } => write!(f, "{} is usable", path.display()),
        }
    }
}

/// Which sandbox layers this host can install, as probed from the kernel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SandboxCapabilities {
    /// The kernel's Landlock ABI version, or `None` without Landlock.
    pub landlock_abi: Option<u32>,
    /// Whether that ABI meets [`MINIMUM_LANDLOCK_ABI`].
    pub landlock_sufficient: bool,
    /// Whether the kernel accepts seccomp filter programs.
    pub seccomp_filter: bool,
    /// Whether the kernel can kill a whole process on a filter mismatch (Linux
    /// 4.14+); older kernels fall back to killing the offending thread.
    pub seccomp_kill_process: bool,
    /// Whether a seccomp program exists for this CPU architecture.
    pub architecture_supported: bool,
    pub bubblewrap: BubblewrapStatus,
}

impl SandboxCapabilities {
    /// Whether a launch with `policy` would be admitted. [`prepare`] makes
    /// exactly these checks before it builds anything.
    pub fn admits(&self, policy: &SandboxPolicy) -> Result<(), SandboxError> {
        if !self.architecture_supported {
            return Err(SandboxError::UnsupportedArchitecture);
        }
        if !self.seccomp_filter {
            return Err(SandboxError::SeccompUnavailable);
        }
        match policy.bubblewrap {
            BubblewrapMode::Required => {
                if !policy.profile.supports_bubblewrap() {
                    return Err(SandboxError::BubblewrapUnsupportedProfile(policy.profile));
                }
                if !matches!(self.bubblewrap, BubblewrapStatus::Usable { .. }) {
                    return Err(SandboxError::BubblewrapUnavailable {
                        status: self.bubblewrap.clone(),
                    });
                }
            }
            BubblewrapMode::Off => match self.landlock_abi {
                None => return Err(SandboxError::LandlockUnavailable),
                Some(abi) if abi < MINIMUM_LANDLOCK_ABI => {
                    return Err(SandboxError::LandlockAbiTooOld { abi })
                }
                Some(_) => {}
            },
        }
        Ok(())
    }
}

/// Probe every layer. The bubblewrap probe launches bubblewrap once per
/// process and caches the answer; the kernel probes are system calls.
pub fn probe() -> SandboxCapabilities {
    kernel_capabilities(bubblewrap_status().clone())
}

fn kernel_capabilities(bubblewrap: BubblewrapStatus) -> SandboxCapabilities {
    let landlock_abi = landlock_abi();
    SandboxCapabilities {
        landlock_abi,
        landlock_sufficient: landlock_abi.is_some_and(|abi| abi >= MINIMUM_LANDLOCK_ABI),
        seccomp_filter: seccomp_action_available(SECCOMP_RET_ALLOW),
        seccomp_kill_process: seccomp_action_available(SECCOMP_RET_KILL_PROCESS),
        architecture_supported: cfg!(any(target_arch = "x86_64", target_arch = "aarch64")),
        bubblewrap,
    }
}

/// A sandbox built in the parent, ready to be installed into one command.
pub struct PreparedSandbox {
    layers: PreparedLayers,
    filter: SeccompFilter,
    kill_on_parent_death: bool,
}

enum PreparedLayers {
    Landlock {
        ruleset: OwnedFd,
    },
    Bubblewrap {
        executable: PathBuf,
        arguments: Vec<OsString>,
        program: OwnedFd,
    },
}

/// The program and leading arguments a sandboxed launch must execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxLaunch {
    pub program: OsString,
    /// Arguments that precede the target's own arguments.
    pub leading_arguments: Vec<OsString>,
}

/// Probe the host and build every layer `policy` names, failing closed.
///
/// Nothing is forked here (apart from the one-time bubblewrap probe), so a
/// missing facility surfaces as a [`SandboxError`] rather than an opaque
/// `pre_exec` failure.
pub fn prepare(policy: &SandboxPolicy) -> Result<PreparedSandbox, SandboxError> {
    validate_paths(policy)?;
    // Only a bubblewrap launch pays for the bubblewrap probe.
    let bubblewrap = match policy.bubblewrap {
        BubblewrapMode::Off => BubblewrapStatus::Missing,
        BubblewrapMode::Required => bubblewrap_status().clone(),
    };
    let capabilities = kernel_capabilities(bubblewrap);
    capabilities.admits(policy)?;
    let mismatch = if capabilities.seccomp_kill_process {
        SECCOMP_RET_KILL_PROCESS
    } else {
        SECCOMP_RET_KILL_THREAD
    };

    let (layers, filter) = match capabilities.bubblewrap {
        BubblewrapStatus::Usable { path } if policy.bubblewrap == BubblewrapMode::Required => {
            // Inside a PID namespace the sandboxed process cannot see any
            // process outside it, so signals need no TGID check, which the
            // prebuilt program bubblewrap installs could not carry anyway.
            let filter = seccomp_filter(policy.profile, SignalScope::PidNamespace, mismatch)?;
            let program = seccomp_program_file(&filter.instructions)?;
            // The program descriptor keeps its own number in the child, so
            // nothing the spawn machinery holds open is overwritten.
            let arguments = BubblewrapPlan::for_policy(policy).arguments(program.as_raw_fd());
            (
                PreparedLayers::Bubblewrap {
                    executable: path,
                    arguments,
                    program,
                },
                filter,
            )
        }
        _ => {
            let filter = seccomp_filter(policy.profile, SignalScope::ThreadGroup, mismatch)?;
            let ruleset = build_landlock_ruleset(policy)?;
            (PreparedLayers::Landlock { ruleset }, filter)
        }
    };
    Ok(PreparedSandbox {
        layers,
        filter,
        kill_on_parent_death: policy.kill_on_parent_death,
    })
}

impl PreparedSandbox {
    /// What to execute for `target`: the target itself, or bubblewrap with
    /// the target after its `--`.
    pub fn launch(&self, target: &Path) -> SandboxLaunch {
        match &self.layers {
            PreparedLayers::Landlock { .. } => SandboxLaunch {
                program: target.as_os_str().to_owned(),
                leading_arguments: Vec::new(),
            },
            PreparedLayers::Bubblewrap {
                executable,
                arguments,
                ..
            } => {
                let mut leading_arguments = arguments.clone();
                leading_arguments.push(OsString::from("--"));
                leading_arguments.push(target.as_os_str().to_owned());
                SandboxLaunch {
                    program: executable.as_os_str().to_owned(),
                    leading_arguments,
                }
            }
        }
    }

    /// Whether the launch goes through bubblewrap.
    pub fn uses_bubblewrap(&self) -> bool {
        matches!(self.layers, PreparedLayers::Bubblewrap { .. })
    }

    /// Install the sandbox into `command`, whose program and leading
    /// arguments must come from [`Self::launch`].
    ///
    /// The `pre_exec` hook sets the parent-death signal (when the policy asks
    /// for it) and `PR_SET_NO_NEW_PRIVS`, marks every descriptor above stdio
    /// close-on-exec, and then either applies the Landlock ruleset and
    /// installs the seccomp filter, or leaves only the filter's descriptor open
    /// for bubblewrap. Hooks registered earlier run before it and are not
    /// subject to the filter; register any hook that needs a denied syscall
    /// first.
    pub fn install(self, command: &mut std::process::Command) {
        let PreparedSandbox {
            layers,
            mut filter,
            kill_on_parent_death,
        } = self;
        // The process that will fork. Captured now, because a child that
        // first reads its parent after the fork cannot tell an exited parent
        // from the process that adopted it.
        let parent = std::process::id() as libc::pid_t;
        // Runs between fork and exec. Every call below is a raw syscall and
        // nothing allocates: the ruleset, the program descriptor and the
        // filter were all materialized before the fork.
        unsafe {
            command.pre_exec(move || {
                if kill_on_parent_death {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    // The parent may have exited before the prctl, in which
                    // case the death signal was already missed.
                    if libc::getppid() != parent {
                        libc::raise(libc::SIGKILL);
                    }
                }
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                match &layers {
                    PreparedLayers::Landlock { ruleset } => {
                        if libc::syscall(
                            SYS_LANDLOCK_RESTRICT_SELF,
                            ruleset.as_raw_fd(),
                            0 as libc::c_ulong,
                        ) != 0
                        {
                            return Err(std::io::Error::last_os_error());
                        }
                        // Mark every non-stdio descriptor close-on-exec,
                        // including any inherited from the host, so no open
                        // file or socket survives into the sandbox.
                        if libc::syscall(SYS_CLOSE_RANGE, 3_u32, u32::MAX, CLOSE_RANGE_CLOEXEC) != 0
                        {
                            return Err(std::io::Error::last_os_error());
                        }
                        if let Some(index) = filter.thread_group_instruction {
                            // Classic BPF cannot compare an argument with the
                            // caller's dynamic TGID, so the prebuilt comparison
                            // is patched after fork.
                            filter.instructions[index].k = libc::getpid() as u32;
                        }
                        let program = SockFprog {
                            len: filter.instructions.len() as u16,
                            filter: filter.instructions.as_ptr(),
                        };
                        if libc::syscall(
                            libc::SYS_seccomp,
                            SECCOMP_SET_MODE_FILTER,
                            0 as libc::c_ulong,
                            &program as *const SockFprog,
                        ) != 0
                        {
                            return Err(std::io::Error::last_os_error());
                        }
                    }
                    PreparedLayers::Bubblewrap { program, .. } => {
                        let raw = program.as_raw_fd();
                        // Every other descriptor above stdio closes on exec;
                        // the program's descriptor (never stdio: it was opened
                        // while stdio was in place) survives for bubblewrap.
                        let below = raw as u32;
                        if below > 3
                            && libc::syscall(SYS_CLOSE_RANGE, 3_u32, below - 1, CLOSE_RANGE_CLOEXEC)
                                != 0
                        {
                            return Err(std::io::Error::last_os_error());
                        }
                        if libc::syscall(SYS_CLOSE_RANGE, below + 1, u32::MAX, CLOSE_RANGE_CLOEXEC)
                            != 0
                        {
                            return Err(std::io::Error::last_os_error());
                        }
                        if libc::fcntl(raw, libc::F_SETFD, 0) != 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                    }
                }
                Ok(())
            });
        }
    }
}

fn validate_paths(policy: &SandboxPolicy) -> Result<(), SandboxError> {
    let all = policy
        .readable
        .iter()
        .chain(&policy.writable)
        .chain(&policy.executables)
        .chain(&policy.devices);
    for path in all {
        if !path.is_absolute() || path.as_os_str().as_bytes().contains(&0) {
            return Err(SandboxError::InvalidPath);
        }
    }
    Ok(())
}

// Landlock --------------------------------------------------------------------

/// One `landlock_add_rule` call.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LandlockRule {
    path: PathBuf,
    access: u64,
    /// A missing required path fails the launch; a missing optional one adds
    /// no rule.
    required: bool,
}

/// The rules a policy grants, in the order they are added. Pure so the policy
/// can be asserted on any host.
fn landlock_rules(policy: &SandboxPolicy) -> Vec<LandlockRule> {
    let handled = policy.profile.handled_access();
    let mut rules = Vec::new();
    let mut push = |path: &Path, access: u64, required: bool| {
        // A rule may only grant rights the ruleset handles.
        let access = access & handled;
        if access != 0 {
            rules.push(LandlockRule {
                path: path.to_path_buf(),
                access,
                required,
            });
        }
    };
    // Writable roots are readable but intentionally non-executable, so bytes
    // the process created can be mapped without becoming code.
    for path in &policy.writable {
        push(path, LANDLOCK_WRITABLE_TREE, true);
    }
    if policy.profile.confines_reads() {
        for path in &policy.readable {
            push(path, LANDLOCK_READ_TREE, true);
        }
        for path in &policy.executables {
            push(path, LANDLOCK_EXECUTABLE_FILE, true);
        }
        for path in SYSTEM_READ_TREES {
            push(Path::new(path), LANDLOCK_SYSTEM_READ_TREE, false);
        }
        for path in SYSTEM_READ_FILES {
            push(Path::new(path), LANDLOCK_READ_FILE_ONLY, false);
        }
    }
    for path in DEVICE_NODES {
        push(Path::new(path), LANDLOCK_DEVICE_ACCESS, false);
    }
    for path in &policy.devices {
        push(path, LANDLOCK_DEVICE_ACCESS, true);
    }
    rules
}

fn landlock_abi() -> Option<u32> {
    let abi = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            std::ptr::null::<LandlockRulesetAttr>(),
            0 as libc::size_t,
            LANDLOCK_CREATE_RULESET_VERSION as libc::c_ulong,
        )
    };
    u32::try_from(abi).ok().filter(|abi| *abi >= 1)
}

fn os_error(operation: SandboxOperation) -> SandboxError {
    SandboxError::Os {
        operation,
        source: std::io::Error::last_os_error(),
    }
}

fn build_landlock_ruleset(policy: &SandboxPolicy) -> Result<OwnedFd, SandboxError> {
    let attribute = LandlockRulesetAttr {
        handled_access_fs: policy.profile.handled_access(),
    };
    let ruleset = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            &attribute as *const LandlockRulesetAttr,
            std::mem::size_of::<LandlockRulesetAttr>() as libc::size_t,
            0 as libc::c_ulong,
        )
    };
    let ruleset = RawFd::try_from(ruleset)
        .ok()
        .filter(|fd| *fd >= 0)
        .ok_or_else(|| os_error(SandboxOperation::CreateRuleset))?;
    let ruleset = unsafe { OwnedFd::from_raw_fd(ruleset) };
    for rule in landlock_rules(policy) {
        add_rule(&ruleset, &rule)?;
    }
    Ok(ruleset)
}

fn add_rule(ruleset: &OwnedFd, rule: &LandlockRule) -> Result<(), SandboxError> {
    let Some(parent) = open_path(&rule.path, rule.required)? else {
        return Ok(());
    };
    let attribute = LandlockPathBeneathAttr {
        allowed_access: rule.access,
        parent_fd: parent.as_raw_fd(),
    };
    let added = unsafe {
        libc::syscall(
            SYS_LANDLOCK_ADD_RULE,
            ruleset.as_raw_fd(),
            LANDLOCK_RULE_PATH_BENEATH as libc::c_ulong,
            &attribute as *const LandlockPathBeneathAttr,
            0 as libc::c_ulong,
        )
    };
    if added != 0 {
        return Err(os_error(SandboxOperation::AddRule));
    }
    Ok(())
}

fn open_path(path: &Path, required: bool) -> Result<Option<OwnedFd>, SandboxError> {
    let raw = CString::new(path.as_os_str().as_bytes()).map_err(|_| SandboxError::InvalidPath)?;
    // `O_PATH` resolves the object without opening it for I/O. Symlinks are
    // followed deliberately: system directories are symlinks to their
    // merged-`/usr` targets on most distributions.
    let fd = unsafe { libc::open(raw.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        if !required {
            return Ok(None);
        }
        return Err(os_error(SandboxOperation::OpenPath));
    }
    Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }))
}

// seccomp ---------------------------------------------------------------------

/// How the filter bounds signals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SignalScope {
    /// `tgkill` only reaches the sandboxed process's own thread group; the
    /// TGID is patched into the program after fork.
    ThreadGroup,
    /// A PID namespace already hides every outside process.
    PidNamespace,
}

struct SeccompFilter {
    instructions: Vec<SockFilter>,
    /// The comparison that receives the TGID after fork, when present.
    thread_group_instruction: Option<usize>,
}

/// Kernel interfaces no profile needs: `io_uring` (seccomp cannot see the
/// operations submitted through a ring), file handles that bypass path
/// resolution, eBPF and performance counters, keyrings, kernel modules,
/// kexec, reboot, the kernel log, accounting, swap and quotas.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn kernel_interface_syscalls() -> [libc::c_long; 21] {
    [
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        libc::SYS_name_to_handle_at,
        libc::SYS_open_by_handle_at,
        libc::SYS_bpf,
        libc::SYS_perf_event_open,
        libc::SYS_add_key,
        libc::SYS_keyctl,
        libc::SYS_request_key,
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_delete_module,
        libc::SYS_kexec_load,
        SYS_KEXEC_FILE_LOAD,
        libc::SYS_reboot,
        libc::SYS_syslog,
        libc::SYS_acct,
        libc::SYS_swapon,
        libc::SYS_swapoff,
        libc::SYS_quotactl,
    ]
}

/// Debugger attachment and cross-process memory or descriptor access. A
/// same-user process outside the sandbox has none of its restrictions, so
/// reaching into one would undo all of them; every profile denies these.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn cross_process_syscalls() -> [libc::c_long; 5] {
    [
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_kcmp,
        libc::SYS_pidfd_getfd,
    ]
}

/// Mounts, namespaces and execution-environment changes: what would let a
/// confined helper or worker change what its Landlock paths refer to. A
/// browser keeps them for its own renderer sandbox.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn isolation_syscalls() -> [libc::c_long; 8] {
    [
        // A mount changes what a Landlock path even refers to.
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_chroot,
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_userfaultfd,
        // Execution-environment changes, including disabling ASLR.
        libc::SYS_personality,
    ]
}

/// The syscalls a profile denies with `EPERM`.
///
/// The worker's network group is complete rather than domain-filtered: an
/// `AF_UNIX` endpoint reaches the X11, Wayland, D-Bus and `ssh-agent`
/// sockets, which is desktop capture, input injection and credential
/// authority, so a worker gets no socket at all.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn denied_syscalls(profile: SandboxProfile) -> Vec<libc::c_long> {
    let mut denied: Vec<libc::c_long> = kernel_interface_syscalls().to_vec();
    denied.extend(cross_process_syscalls());
    if profile == SandboxProfile::Browser {
        return denied;
    }
    denied.extend(isolation_syscalls());
    if profile == SandboxProfile::Helper {
        return denied;
    }
    denied.extend([
        // Sockets: creation, connection and every operation on one.
        libc::SYS_socket,
        libc::SYS_socketpair,
        libc::SYS_connect,
        libc::SYS_bind,
        libc::SYS_listen,
        libc::SYS_accept,
        libc::SYS_accept4,
        libc::SYS_sendto,
        libc::SYS_recvfrom,
        libc::SYS_sendmsg,
        libc::SYS_recvmsg,
        libc::SYS_sendmmsg,
        libc::SYS_recvmmsg,
        libc::SYS_getsockname,
        libc::SYS_getpeername,
        libc::SYS_setsockopt,
        libc::SYS_getsockopt,
        libc::SYS_shutdown,
        // Other processes' descriptors and signals. `tgkill` is handled
        // separately so only the worker's own TGID is admitted; `tkill` has no
        // TGID argument and therefore cannot be constrained safely.
        libc::SYS_pidfd_open,
        libc::SYS_pidfd_send_signal,
        libc::SYS_kill,
        libc::SYS_tkill,
        libc::SYS_rt_sigqueueinfo,
        libc::SYS_rt_tgsigqueueinfo,
        // The worker must remain its own process-group leader so its guard
        // can always reap it.
        libc::SYS_setsid,
        libc::SYS_setpgid,
    ]);
    // Process creation. Runtime threads stay available through the
    // `CLONE_THREAD` rule in the assembled filter.
    #[cfg(target_arch = "x86_64")]
    denied.extend([libc::SYS_fork, libc::SYS_vfork]);
    denied
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn seccomp_filter(
    _profile: SandboxProfile,
    _signals: SignalScope,
    _mismatch: u32,
) -> Result<SeccompFilter, SandboxError> {
    Err(SandboxError::UnsupportedArchitecture)
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn seccomp_filter(
    profile: SandboxProfile,
    signals: SignalScope,
    mismatch: u32,
) -> Result<SeccompFilter, SandboxError> {
    Ok(assemble_seccomp_filter(profile, signals, mismatch))
}

/// Assemble the BPF program. Free of host probes so its behaviour can be
/// asserted on any machine. A foreign architecture means the syscall numbers
/// do not describe the calling ABI, so `mismatch` stops the process rather
/// than letting an unfiltered syscall through.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn assemble_seccomp_filter(
    profile: SandboxProfile,
    signals: SignalScope,
    mismatch: u32,
) -> SeccompFilter {
    let denied = SECCOMP_RET_ERRNO | (libc::EPERM as u32 & 0xffff);
    let unavailable = SECCOMP_RET_ERRNO | (libc::ENOSYS as u32 & 0xffff);

    let mut filter = vec![
        load(SECCOMP_DATA_ARCH),
        jump_equal(AUDIT_ARCH, 1, 0),
        ret(mismatch),
        load(SECCOMP_DATA_NR),
    ];
    #[cfg(target_arch = "x86_64")]
    filter.extend([jump_at_least(X32_SYSCALL_BIT, 0, 1), ret(mismatch)]);
    for number in denied_syscalls(profile) {
        filter.extend([jump_equal(number as u32, 0, 1), ret(denied)]);
    }
    let mut thread_group_instruction = None;
    if profile == SandboxProfile::Worker && signals == SignalScope::ThreadGroup {
        filter.extend([
            jump_equal(libc::SYS_tgkill as u32, 0, 4),
            load(SECCOMP_DATA_ARG0_LOW),
            // Filled with the TGID between fork and filter installation.
            jump_equal(0, 1, 0),
            ret(denied),
            load(SECCOMP_DATA_NR),
        ]);
        thread_group_instruction = Some(filter.len() - 3);
    }
    if profile != SandboxProfile::Browser {
        // Do not let the process clear the parent-death signal installed
        // before this filter. Other prctl operations (thread names, for
        // example) remain available.
        filter.extend([
            jump_equal(libc::SYS_prctl as u32, 0, 4),
            load(SECCOMP_DATA_ARG0_LOW),
            jump_equal(libc::PR_SET_PDEATHSIG as u32, 0, 1),
            ret(denied),
            load(SECCOMP_DATA_NR),
        ]);
    }
    if profile.denies_process_creation() {
        filter.extend([
            // Returning ENOSYS for clone3 makes pthread implementations fall
            // back to clone, whose flags seccomp can inspect directly.
            jump_equal(libc::SYS_clone3 as u32, 0, 1),
            ret(unavailable),
            jump_equal(libc::SYS_clone as u32, 0, 4),
            load(SECCOMP_DATA_ARG0_LOW),
            and(libc::CLONE_THREAD as u32),
            jump_equal(libc::CLONE_THREAD as u32, 1, 0),
            ret(denied),
            load(SECCOMP_DATA_NR),
        ]);
    }
    filter.push(ret(SECCOMP_RET_ALLOW));
    SeccompFilter {
        instructions: filter,
        thread_group_instruction,
    }
}

fn seccomp_action_available(action: u32) -> bool {
    unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            SECCOMP_GET_ACTION_AVAIL,
            0 as libc::c_ulong,
            &action as *const u32,
        ) == 0
    }
}

/// The raw program bubblewrap reads from its `--seccomp` descriptor.
fn seccomp_program_bytes(instructions: &[SockFilter]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(instructions.len() * 8);
    for instruction in instructions {
        bytes.extend_from_slice(&instruction.code.to_ne_bytes());
        bytes.push(instruction.jt);
        bytes.push(instruction.jf);
        bytes.extend_from_slice(&instruction.k.to_ne_bytes());
    }
    bytes
}

/// Write the program into an anonymous file positioned at its start.
fn seccomp_program_file(instructions: &[SockFilter]) -> Result<OwnedFd, SandboxError> {
    use std::io::{Seek as _, Write as _};

    let fd = unsafe { libc::memfd_create(c"sandbox-seccomp".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(os_error(SandboxOperation::PrepareSeccompProgram));
    }
    let mut file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    file.write_all(&seccomp_program_bytes(instructions))
        .and_then(|()| file.seek(std::io::SeekFrom::Start(0)).map(drop))
        .map_err(|source| SandboxError::Os {
            operation: SandboxOperation::PrepareSeccompProgram,
            source,
        })?;
    Ok(OwnedFd::from(file))
}

fn load(offset: u32) -> SockFilter {
    SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: offset,
    }
}

fn jump_equal(value: u32, jt: u8, jf: u8) -> SockFilter {
    SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt,
        jf,
        k: value,
    }
}

#[cfg(target_arch = "x86_64")]
fn jump_at_least(value: u32, jt: u8, jf: u8) -> SockFilter {
    SockFilter {
        code: BPF_JMP | BPF_JGE | BPF_K,
        jt,
        jf,
        k: value,
    }
}

fn and(value: u32) -> SockFilter {
    SockFilter {
        code: BPF_ALU | BPF_AND | BPF_K,
        jt: 0,
        jf: 0,
        k: value,
    }
}

fn ret(action: u32) -> SockFilter {
    SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: action,
    }
}

// bubblewrap ------------------------------------------------------------------

/// One entry in a bubblewrap mount view.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Mount {
    ReadOnly(PathBuf),
    /// Bound read-only only when the source exists.
    ReadOnlyIfPresent(PathBuf),
    ReadWrite(PathBuf),
    /// Recreates a symlinked system directory (`/lib -> usr/lib`).
    Symlink {
        target: PathBuf,
        link: PathBuf,
    },
    Device(PathBuf),
}

/// The namespaces and mount view of one bubblewrap launch.
#[derive(Clone, Debug, PartialEq, Eq)]
struct BubblewrapPlan {
    unshare_network: bool,
    mounts: Vec<Mount>,
}

impl BubblewrapPlan {
    /// Inspects the host only to tell symlinked system directories from real
    /// ones.
    fn for_policy(policy: &SandboxPolicy) -> Self {
        let mut mounts = Vec::new();
        for path in SYSTEM_READ_TREES.iter().chain(SYSTEM_READ_FILES) {
            let path = Path::new(path);
            // /proc is mounted fresh for the new PID namespace.
            if path.starts_with("/proc") {
                continue;
            }
            match std::fs::read_link(path) {
                Ok(target) => mounts.push(Mount::Symlink {
                    target,
                    link: path.to_path_buf(),
                }),
                Err(_) => mounts.push(Mount::ReadOnlyIfPresent(path.to_path_buf())),
            }
        }
        for path in policy.readable.iter().chain(&policy.executables) {
            mounts.push(Mount::ReadOnly(path.clone()));
        }
        for path in &policy.writable {
            mounts.push(Mount::ReadWrite(path.clone()));
        }
        for path in &policy.devices {
            mounts.push(Mount::Device(path.clone()));
        }
        Self {
            unshare_network: policy.profile.denies_network(),
            mounts,
        }
    }

    /// `seccomp_fd` is the descriptor bubblewrap reads the program from.
    fn arguments(&self, seccomp_fd: RawFd) -> Vec<OsString> {
        let mut arguments: Vec<OsString> = [
            "--die-with-parent",
            // A fresh session: no controlling terminal to inject input into.
            "--new-session",
            "--unshare-user",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--unshare-cgroup-try",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        if self.unshare_network {
            arguments.push("--unshare-net".into());
        }
        // A minimal /dev (null, zero, full, random, urandom, tty), a /proc for
        // the new PID namespace only, and an empty private /tmp.
        for argument in ["--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp"] {
            arguments.push(argument.into());
        }
        for mount in &self.mounts {
            let (flag, source, destination) = match mount {
                Mount::ReadOnly(path) => ("--ro-bind", path, path),
                Mount::ReadOnlyIfPresent(path) => ("--ro-bind-try", path, path),
                Mount::ReadWrite(path) => ("--bind", path, path),
                Mount::Symlink { target, link } => ("--symlink", target, link),
                Mount::Device(path) => ("--dev-bind", path, path),
            };
            arguments.push(flag.into());
            arguments.push(source.as_os_str().to_owned());
            arguments.push(destination.as_os_str().to_owned());
        }
        arguments.push("--seccomp".into());
        arguments.push(seccomp_fd.to_string().into());
        arguments
    }
}

fn bubblewrap_status() -> &'static BubblewrapStatus {
    static STATUS: OnceLock<BubblewrapStatus> = OnceLock::new();
    STATUS.get_or_init(probe_bubblewrap)
}

fn probe_bubblewrap() -> BubblewrapStatus {
    let Some(path) = BUBBLEWRAP_CANDIDATES
        .iter()
        .map(Path::new)
        .find(|path| path.is_file())
    else {
        return BubblewrapStatus::Missing;
    };
    let path = path.to_path_buf();
    let trusted = std::fs::metadata(&path)
        .is_ok_and(|metadata| metadata.uid() == 0 && metadata.mode() & 0o022 == 0);
    if !trusted {
        return BubblewrapStatus::Untrusted { path };
    }
    // Create every namespace a worker launch creates, under the same
    // `PR_SET_NO_NEW_PRIVS` a real launch sets, so a setuid-only install or a
    // security module that strips namespace capabilities is reported here.
    let mut command = std::process::Command::new(&path);
    command
        .args([
            "--die-with-parent",
            "--new-session",
            "--unshare-user",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--unshare-cgroup-try",
            "--unshare-net",
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--",
        ])
        .arg(&path)
        .arg("--version")
        .env_clear()
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    match command.output() {
        Ok(output) if output.status.success() => BubblewrapStatus::Usable { path },
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let mut reason = stderr.lines().next().unwrap_or("").trim().to_owned();
            if reason.is_empty() {
                reason = output.status.to_string();
            }
            reason.truncate(200);
            BubblewrapStatus::Unusable { path, reason }
        }
        Err(error) => BubblewrapStatus::Unusable {
            path,
            reason: error.to_string(),
        },
    }
}

#[cfg(test)]
mod tests;
