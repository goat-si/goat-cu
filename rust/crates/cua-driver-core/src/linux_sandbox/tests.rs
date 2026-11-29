// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use std::os::unix::net::{UnixListener, UnixStream};

use super::*;

const DENIED: u32 = SECCOMP_RET_ERRNO | (libc::EPERM as u32 & 0xffff);
const UNAVAILABLE: u32 = SECCOMP_RET_ERRNO | (libc::ENOSYS as u32 & 0xffff);

/// Run a classic BPF program against one syscall, as the kernel would.
fn evaluate(filter: &[SockFilter], arch: u32, syscall: libc::c_long, arg0: u32) -> u32 {
    let mut accumulator = 0_u32;
    let mut pc = 0_usize;
    loop {
        let instruction = filter[pc];
        match instruction.code {
            code if code == BPF_LD | BPF_W | BPF_ABS => {
                accumulator = match instruction.k {
                    SECCOMP_DATA_ARCH => arch,
                    SECCOMP_DATA_NR => syscall as u32,
                    SECCOMP_DATA_ARG0_LOW => arg0,
                    offset => panic!("unexpected seccomp_data offset {offset}"),
                };
                pc += 1;
            }
            code if code == BPF_JMP | BPF_JEQ | BPF_K => {
                pc += 1 + usize::from(if accumulator == instruction.k {
                    instruction.jt
                } else {
                    instruction.jf
                });
            }
            #[cfg(target_arch = "x86_64")]
            code if code == BPF_JMP | BPF_JGE | BPF_K => {
                pc += 1 + usize::from(if accumulator >= instruction.k {
                    instruction.jt
                } else {
                    instruction.jf
                });
            }
            code if code == BPF_ALU | BPF_AND | BPF_K => {
                accumulator &= instruction.k;
                pc += 1;
            }
            code if code == BPF_RET | BPF_K => return instruction.k,
            code => panic!("unexpected BPF instruction {code:#x}"),
        }
    }
}

fn verdict(profile: SandboxProfile, syscall: libc::c_long, arg0: u32) -> u32 {
    let filter =
        assemble_seccomp_filter(profile, SignalScope::PidNamespace, SECCOMP_RET_KILL_PROCESS);
    evaluate(&filter.instructions, AUDIT_ARCH, syscall, arg0)
}

const PROFILES: [SandboxProfile; 3] = [
    SandboxProfile::Worker,
    SandboxProfile::Helper,
    SandboxProfile::Browser,
];

#[test]
fn every_profile_denies_io_uring_file_handles_and_kernel_administration() {
    for profile in PROFILES {
        for syscall in kernel_interface_syscalls()
            .into_iter()
            .chain(cross_process_syscalls())
        {
            assert_eq!(
                verdict(profile, syscall, 0),
                DENIED,
                "{profile:?} admits syscall {syscall}"
            );
        }
    }
}

#[test]
fn every_profile_kills_a_foreign_architecture() {
    for profile in PROFILES {
        let filter =
            assemble_seccomp_filter(profile, SignalScope::ThreadGroup, SECCOMP_RET_KILL_PROCESS);
        assert_eq!(
            evaluate(&filter.instructions, 0x4000_0003, libc::SYS_read, 0),
            SECCOMP_RET_KILL_PROCESS
        );
        #[cfg(target_arch = "x86_64")]
        assert_eq!(
            evaluate(
                &filter.instructions,
                AUDIT_ARCH,
                (X32_SYSCALL_BIT | libc::SYS_read as u32) as libc::c_long,
                0
            ),
            SECCOMP_RET_KILL_PROCESS,
            "{profile:?} lets an x32 syscall through"
        );
    }
}

#[test]
fn the_worker_has_no_socket_no_new_process_and_no_way_out() {
    let worker = SandboxProfile::Worker;
    for syscall in [
        libc::SYS_socket,
        libc::SYS_socketpair,
        libc::SYS_connect,
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_unshare,
        libc::SYS_mount,
        libc::SYS_kill,
        libc::SYS_tkill,
        libc::SYS_setsid,
        libc::SYS_setpgid,
    ] {
        assert_eq!(
            verdict(worker, syscall, 0),
            DENIED,
            "worker admits syscall {syscall}"
        );
    }
    #[cfg(target_arch = "x86_64")]
    assert_eq!(verdict(worker, libc::SYS_fork, 0), DENIED);
    assert_eq!(verdict(worker, libc::SYS_clone3, 0), UNAVAILABLE);
    assert_eq!(
        verdict(worker, libc::SYS_clone, libc::SIGCHLD as u32),
        DENIED
    );
    assert_eq!(
        verdict(
            worker,
            libc::SYS_clone,
            libc::CLONE_THREAD as u32 | libc::CLONE_VM as u32
        ),
        SECCOMP_RET_ALLOW,
        "runtime threads must stay available"
    );
    assert_eq!(
        verdict(worker, libc::SYS_prctl, libc::PR_SET_PDEATHSIG as u32),
        DENIED
    );
    assert_eq!(
        verdict(worker, libc::SYS_prctl, libc::PR_SET_NAME as u32),
        SECCOMP_RET_ALLOW
    );
    assert_eq!(verdict(worker, libc::SYS_read, 0), SECCOMP_RET_ALLOW);
}

#[test]
fn worker_signals_reach_only_its_own_thread_group() {
    let mut filter = assemble_seccomp_filter(
        SandboxProfile::Worker,
        SignalScope::ThreadGroup,
        SECCOMP_RET_KILL_PROCESS,
    );
    let index = filter.thread_group_instruction.expect("a TGID comparison");
    let check = filter.instructions[index];
    assert_eq!(check.code, BPF_JMP | BPF_JEQ | BPF_K);
    assert_eq!((check.jt, check.jf, check.k), (1, 0, 0));
    filter.instructions[index].k = 4242;
    let run = |syscall, arg0| evaluate(&filter.instructions, AUDIT_ARCH, syscall, arg0);
    assert_eq!(run(libc::SYS_tgkill, 4242), SECCOMP_RET_ALLOW);
    assert_eq!(run(libc::SYS_tgkill, 4243), DENIED);
    assert_eq!(run(libc::SYS_tkill, 4242), DENIED);
    assert_eq!(run(libc::SYS_kill, 4242), DENIED);
    assert_eq!(run(libc::SYS_rt_sigqueueinfo, 4242), DENIED);
    assert_eq!(run(libc::SYS_rt_tgsigqueueinfo, 4242), DENIED);

    // Inside bubblewrap's PID namespace there is no TGID to patch.
    let namespaced = assemble_seccomp_filter(
        SandboxProfile::Worker,
        SignalScope::PidNamespace,
        SECCOMP_RET_KILL_PROCESS,
    );
    assert_eq!(namespaced.thread_group_instruction, None);
    assert_eq!(
        evaluate(&namespaced.instructions, AUDIT_ARCH, libc::SYS_tgkill, 7),
        SECCOMP_RET_ALLOW
    );
    assert_eq!(
        evaluate(&namespaced.instructions, AUDIT_ARCH, libc::SYS_kill, 7),
        DENIED
    );
}

#[test]
fn a_helper_keeps_sockets_and_children_but_cannot_leave_its_domain() {
    let helper = SandboxProfile::Helper;
    for syscall in [
        libc::SYS_socket,
        libc::SYS_connect,
        libc::SYS_sendmsg,
        libc::SYS_kill,
        libc::SYS_setsid,
        libc::SYS_clone3,
    ] {
        assert_eq!(
            verdict(helper, syscall, 0),
            SECCOMP_RET_ALLOW,
            "helper denies {syscall}"
        );
    }
    assert_eq!(
        verdict(helper, libc::SYS_clone, libc::SIGCHLD as u32),
        SECCOMP_RET_ALLOW
    );
    for syscall in isolation_syscalls() {
        assert_eq!(
            verdict(helper, syscall, 0),
            DENIED,
            "helper admits {syscall}"
        );
    }
    assert_eq!(
        verdict(helper, libc::SYS_prctl, libc::PR_SET_PDEATHSIG as u32),
        DENIED
    );
}

#[test]
fn a_browser_keeps_what_its_own_renderer_sandbox_needs() {
    let browser = SandboxProfile::Browser;
    for syscall in [
        libc::SYS_socket,
        libc::SYS_connect,
        libc::SYS_clone3,
        libc::SYS_unshare,
        libc::SYS_chroot,
        libc::SYS_seccomp,
        libc::SYS_kill,
    ] {
        assert_eq!(
            verdict(browser, syscall, 0),
            SECCOMP_RET_ALLOW,
            "browser denies {syscall}"
        );
    }
    assert_eq!(
        verdict(browser, libc::SYS_clone, libc::SIGCHLD as u32),
        SECCOMP_RET_ALLOW
    );
    assert_eq!(
        verdict(browser, libc::SYS_prctl, libc::PR_SET_PDEATHSIG as u32),
        SECCOMP_RET_ALLOW
    );
}

#[test]
fn every_program_fits_the_kernel_ceiling_with_its_fixed_jump_layout() {
    for profile in PROFILES {
        for signals in [SignalScope::ThreadGroup, SignalScope::PidNamespace] {
            let filter = assemble_seccomp_filter(profile, signals, SECCOMP_RET_KILL_PROCESS);
            assert!(filter.instructions.len() < 4096);
            assert!(
                filter
                    .instructions
                    .iter()
                    .all(|instruction| instruction.jt <= 4 && instruction.jf <= 4),
                "a jump offset outside the fixed layout would land on the wrong instruction"
            );
            assert_eq!(*filter.instructions.last().unwrap(), ret(SECCOMP_RET_ALLOW));
        }
    }
}

#[test]
fn the_bubblewrap_program_is_the_raw_instruction_array() {
    let filter = assemble_seccomp_filter(
        SandboxProfile::Worker,
        SignalScope::PidNamespace,
        SECCOMP_RET_KILL_PROCESS,
    );
    let bytes = seccomp_program_bytes(&filter.instructions);
    assert_eq!(
        bytes.len(),
        filter.instructions.len() * std::mem::size_of::<SockFilter>()
    );
    let first = filter.instructions[0];
    assert_eq!(&bytes[..2], &first.code.to_ne_bytes());
    assert_eq!((bytes[2], bytes[3]), (first.jt, first.jf));
    assert_eq!(&bytes[4..8], &first.k.to_ne_bytes());
}

fn policy(profile: SandboxProfile) -> SandboxPolicy {
    SandboxPolicy {
        readable: vec![PathBuf::from("/srv/model")],
        writable: vec![PathBuf::from("/srv/work")],
        executables: vec![PathBuf::from("/srv/bin/worker")],
        devices: vec![PathBuf::from("/dev/dri/renderD128")],
        ..SandboxPolicy::new(profile)
    }
}

fn rule_for<'a>(rules: &'a [LandlockRule], path: &str) -> Option<&'a LandlockRule> {
    rules.iter().find(|rule| rule.path == Path::new(path))
}

#[test]
fn writable_trees_are_never_executable_and_reads_need_a_grant() {
    for profile in [SandboxProfile::Worker, SandboxProfile::Helper] {
        assert_eq!(profile.handled_access(), LANDLOCK_ALL_ACCESS);
        let rules = landlock_rules(&policy(profile));
        let work = rule_for(&rules, "/srv/work").unwrap();
        assert_eq!(work.access, LANDLOCK_WRITABLE_TREE);
        assert_eq!(work.access & LANDLOCK_ACCESS_FS_EXECUTE, 0);
        assert!(work.required);
        let model = rule_for(&rules, "/srv/model").unwrap();
        assert_eq!(model.access, LANDLOCK_READ_TREE);
        let worker = rule_for(&rules, "/srv/bin/worker").unwrap();
        assert_eq!(worker.access, LANDLOCK_EXECUTABLE_FILE);
        let loader = rule_for(&rules, "/usr/lib").unwrap();
        assert!(!loader.required);
        assert_ne!(loader.access & LANDLOCK_ACCESS_FS_EXECUTE, 0);
        assert_eq!(loader.access & LANDLOCK_ACCESS_FS_WRITE_FILE, 0);
        let render = rule_for(&rules, "/dev/dri/renderD128").unwrap();
        assert_eq!(render.access, LANDLOCK_DEVICE_ACCESS);
        assert!(render.required);
        // Nothing grants a whole system tree that holds user data or devices.
        for rule in &rules {
            assert!(
                !matches!(
                    rule.path.to_str().unwrap(),
                    "/" | "/etc" | "/proc" | "/sys" | "/dev" | "/home" | "/tmp" | "/dev/mem"
                ),
                "{profile:?} grants {}",
                rule.path.display()
            );
        }
    }
}

#[test]
fn a_browser_ruleset_only_confines_modification() {
    let profile = SandboxProfile::Browser;
    let handled = profile.handled_access();
    assert_eq!(handled & LANDLOCK_ACCESS_FS_READ_FILE, 0);
    assert_eq!(handled & LANDLOCK_ACCESS_FS_READ_DIR, 0);
    assert_eq!(handled & LANDLOCK_ACCESS_FS_EXECUTE, 0);
    assert_ne!(handled & LANDLOCK_ACCESS_FS_WRITE_FILE, 0);
    assert_ne!(handled & LANDLOCK_ACCESS_FS_TRUNCATE, 0);
    let rules = landlock_rules(&policy(profile));
    // Read and execute grants would be meaningless and are not emitted.
    assert!(rule_for(&rules, "/srv/model").is_none());
    assert!(rule_for(&rules, "/srv/bin/worker").is_none());
    assert!(rule_for(&rules, "/usr/lib").is_none());
    assert_eq!(
        rule_for(&rules, "/srv/work").unwrap().access,
        LANDLOCK_WRITABLE_TREE & handled
    );
    assert_eq!(
        rule_for(&rules, "/dev/null").unwrap().access,
        (LANDLOCK_ACCESS_FS_WRITE_FILE | LANDLOCK_ACCESS_FS_TRUNCATE)
    );
    for rule in &rules {
        assert_eq!(
            rule.access & !handled,
            0,
            "a rule grants an unhandled right"
        );
    }
}

#[test]
fn the_default_device_allowlist_never_names_a_directory_or_raw_memory() {
    for node in DEVICE_NODES {
        assert!(
            !matches!(
                *node,
                "/dev" | "/dev/mem" | "/dev/kmem" | "/dev/port" | "/dev/shm"
            ),
            "{node} must not be in the default device allowlist"
        );
    }
}

fn capabilities(landlock_abi: Option<u32>, bubblewrap: BubblewrapStatus) -> SandboxCapabilities {
    SandboxCapabilities {
        landlock_abi,
        landlock_sufficient: landlock_abi.is_some_and(|abi| abi >= MINIMUM_LANDLOCK_ABI),
        seccomp_filter: true,
        seccomp_kill_process: true,
        architecture_supported: true,
        bubblewrap,
    }
}

#[test]
fn admission_fails_closed_for_every_missing_layer() {
    let usable = BubblewrapStatus::Usable {
        path: PathBuf::from("/usr/bin/bwrap"),
    };
    let worker = policy(SandboxProfile::Worker);
    let with_bubblewrap = SandboxPolicy {
        bubblewrap: BubblewrapMode::Required,
        ..worker.clone()
    };

    assert!(capabilities(Some(4), BubblewrapStatus::Missing)
        .admits(&worker)
        .is_ok());
    assert!(matches!(
        capabilities(None, usable.clone()).admits(&worker),
        Err(SandboxError::LandlockUnavailable)
    ));
    assert!(matches!(
        capabilities(Some(2), usable.clone()).admits(&worker),
        Err(SandboxError::LandlockAbiTooOld { abi: 2 })
    ));
    let no_seccomp = SandboxCapabilities {
        seccomp_filter: false,
        ..capabilities(Some(6), usable.clone())
    };
    assert!(matches!(
        no_seccomp.admits(&with_bubblewrap),
        Err(SandboxError::SeccompUnavailable)
    ));
    let foreign = SandboxCapabilities {
        architecture_supported: false,
        ..capabilities(Some(6), usable.clone())
    };
    assert!(matches!(
        foreign.admits(&worker),
        Err(SandboxError::UnsupportedArchitecture)
    ));

    // bubblewrap replaces the Landlock layer, so it is admitted without one,
    // and refused whenever it cannot run.
    assert!(capabilities(None, usable.clone())
        .admits(&with_bubblewrap)
        .is_ok());
    for status in [
        BubblewrapStatus::Missing,
        BubblewrapStatus::Untrusted {
            path: PathBuf::from("/bin/bwrap"),
        },
        BubblewrapStatus::Unusable {
            path: PathBuf::from("/usr/bin/bwrap"),
            reason: "setting up uid map: Permission denied".to_owned(),
        },
    ] {
        let Err(SandboxError::BubblewrapUnavailable { status: reported }) =
            capabilities(Some(6), status.clone()).admits(&with_bubblewrap)
        else {
            panic!("bubblewrap {status:?} was admitted");
        };
        assert_eq!(reported, status);
    }
    let browser_in_bubblewrap = SandboxPolicy {
        bubblewrap: BubblewrapMode::Required,
        ..policy(SandboxProfile::Browser)
    };
    assert!(matches!(
        capabilities(Some(6), usable).admits(&browser_in_bubblewrap),
        Err(SandboxError::BubblewrapUnsupportedProfile(
            SandboxProfile::Browser
        ))
    ));
}

#[test]
fn relative_or_nul_paths_are_refused_before_anything_is_built() {
    for bad in [PathBuf::from("relative/dir"), PathBuf::from("/a\0b")] {
        let mut candidate = SandboxPolicy::new(SandboxProfile::Worker);
        candidate.writable.push(bad);
        assert!(matches!(
            prepare(&candidate),
            Err(SandboxError::InvalidPath)
        ));
    }
}

fn bubblewrap_arguments(profile: SandboxProfile) -> Vec<String> {
    BubblewrapPlan::for_policy(&policy(profile))
        .arguments(9)
        .into_iter()
        .map(|argument| argument.into_string().unwrap())
        .collect()
}

fn has_triple(arguments: &[String], flag: &str, source: &str, destination: &str) -> bool {
    arguments
        .windows(3)
        .any(|window| window[0] == flag && window[1] == source && window[2] == destination)
}

#[test]
fn a_bubblewrap_view_contains_only_granted_paths() {
    let worker = bubblewrap_arguments(SandboxProfile::Worker);
    let helper = bubblewrap_arguments(SandboxProfile::Helper);
    for arguments in [&worker, &helper] {
        for flag in [
            "--die-with-parent",
            "--new-session",
            "--unshare-user",
            "--unshare-pid",
            "--unshare-ipc",
        ] {
            assert!(
                arguments.iter().any(|argument| argument == flag),
                "missing {flag}"
            );
        }
        assert!(has_triple(arguments, "--bind", "/srv/work", "/srv/work"));
        assert!(has_triple(
            arguments,
            "--ro-bind",
            "/srv/model",
            "/srv/model"
        ));
        assert!(has_triple(
            arguments,
            "--ro-bind",
            "/srv/bin/worker",
            "/srv/bin/worker"
        ));
        assert!(has_triple(
            arguments,
            "--dev-bind",
            "/dev/dri/renderD128",
            "/dev/dri/renderD128"
        ));
        assert!(!has_triple(arguments, "--bind", "/", "/"));
        assert!(!has_triple(arguments, "--ro-bind", "/", "/"));
        assert!(!has_triple(arguments, "--dev-bind", "/dev", "/dev"));
        assert!(!arguments.iter().any(|argument| argument == "--share-net"));
        // The private /tmp is mounted before any bind that may land inside it.
        let tmpfs = arguments
            .iter()
            .position(|argument| argument == "--tmpfs")
            .unwrap();
        let first_bind = arguments
            .iter()
            .position(|argument| argument.starts_with("--ro-bind") || argument == "--bind")
            .unwrap();
        assert!(tmpfs < first_bind);
        assert_eq!(
            &arguments[arguments.len() - 2..],
            &["--seccomp".to_owned(), "9".to_owned()]
        );
    }
    assert!(worker.iter().any(|argument| argument == "--unshare-net"));
    assert!(!helper.iter().any(|argument| argument == "--unshare-net"));
}

#[test]
fn probed_capabilities_are_structured_and_match_the_ci_requirements() {
    let probed = probe();
    let json = serde_json::to_value(&probed).unwrap();
    for key in [
        "landlock_abi",
        "landlock_sufficient",
        "seccomp_filter",
        "seccomp_kill_process",
        "architecture_supported",
        "bubblewrap",
    ] {
        assert!(json.get(key).is_some(), "missing {key} in {json}");
    }
    assert!(json["bubblewrap"]["state"].is_string());
    eprintln!("linux sandbox capabilities: {json}");
    if required("CUA_TEST_REQUIRE_LANDLOCK") {
        assert!(
            probed.landlock_sufficient,
            "Landlock ABI 3+ is required: {json}"
        );
    }
    if required("CUA_TEST_REQUIRE_SECCOMP") {
        assert!(
            probed.seccomp_filter && probed.architecture_supported,
            "{json}"
        );
    }
    if required("CUA_TEST_REQUIRE_BWRAP") {
        assert!(
            matches!(probed.bubblewrap, BubblewrapStatus::Usable { .. }),
            "bubblewrap is required: {json}"
        );
    }
}

// Live launches ---------------------------------------------------------------
//
// Each test below re-runs this test binary as a sandboxed child, filtered to
// [`sandboxed_child_probe`], which checks from the inside what the kernel
// denies. A host without the facility skips with a message unless the
// matching `CUA_TEST_REQUIRE_*` variable is `1`, as it is in CI.

const CHILD_MODE: &str = "CUA_LINUX_SANDBOX_CHILD";
const CHILD_WRITABLE: &str = "CUA_LINUX_SANDBOX_WRITABLE";
const CHILD_OUTSIDE: &str = "CUA_LINUX_SANDBOX_OUTSIDE";
const CHILD_SOCKET: &str = "CUA_LINUX_SANDBOX_SOCKET";
const CHILD_DISPLAY_SOCKET: &str = "CUA_LINUX_SANDBOX_DISPLAY_SOCKET";
const CHILD_TEST: &str = "linux_sandbox::tests::sandboxed_child_probe";

fn required(variable: &str) -> bool {
    std::env::var(variable).as_deref() == Ok("1")
}

struct Fixture {
    writable: tempfile::TempDir,
    outside: tempfile::TempDir,
    _listener: UnixListener,
    socket: PathBuf,
}

fn fixture() -> Fixture {
    let writable = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), b"not for the sandbox").unwrap();
    let socket = outside.path().join("display.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    Fixture {
        writable,
        outside,
        _listener: listener,
        socket,
    }
}

/// The compositor socket of the session the test runs in, if any.
fn display_socket() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let display = std::env::var_os("WAYLAND_DISPLAY")?;
    let path = Path::new(&runtime).join(display);
    path.exists().then_some(path)
}

/// Launch the child probe under `policy`. Returns `None` when the host lacks
/// a facility and the test may skip.
fn run_child(mode: &str, mut policy: SandboxPolicy, fixture: &Fixture) -> Option<()> {
    let executable = std::env::current_exe().unwrap().canonicalize().unwrap();
    let writable = fixture.writable.path().canonicalize().unwrap();
    policy.executables.push(executable.clone());
    policy.writable.push(writable.clone());
    let prepared = match prepare(&policy) {
        Ok(prepared) => prepared,
        Err(error) => {
            let facility = match &error {
                SandboxError::LandlockUnavailable | SandboxError::LandlockAbiTooOld { .. } => {
                    "CUA_TEST_REQUIRE_LANDLOCK"
                }
                SandboxError::SeccompUnavailable | SandboxError::UnsupportedArchitecture => {
                    "CUA_TEST_REQUIRE_SECCOMP"
                }
                SandboxError::BubblewrapUnavailable { .. } => "CUA_TEST_REQUIRE_BWRAP",
                other => panic!("preparing the {mode} sandbox failed: {other}"),
            };
            assert!(!required(facility), "{facility}=1 but: {error}");
            eprintln!("skipping the live {mode} launch: {error}");
            return None;
        }
    };
    let launch = prepared.launch(&executable);
    let mut command = std::process::Command::new(&launch.program);
    command
        .args(&launch.leading_arguments)
        .args([
            "--exact",
            CHILD_TEST,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env_clear()
        .env(CHILD_MODE, mode)
        .env(CHILD_WRITABLE, &writable)
        .env(CHILD_OUTSIDE, fixture.outside.path())
        .env(CHILD_SOCKET, &fixture.socket)
        .env("TMPDIR", &writable)
        .stdin(std::process::Stdio::null());
    if let Some(display) = display_socket() {
        command.env(CHILD_DISPLAY_SOCKET, display);
    }
    prepared.install(&mut command);
    let output = command.output().expect("launch the sandboxed child");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "the {mode} child failed ({}):\n{stdout}\n{stderr}",
        output.status
    );
    Some(())
}

#[test]
fn a_live_worker_has_no_socket_no_child_and_no_path_outside_its_grants() {
    let fixture = fixture();
    run_child(
        "worker",
        SandboxPolicy::new(SandboxProfile::Worker),
        &fixture,
    );
}

#[test]
fn a_live_helper_reaches_sockets_but_not_paths_outside_its_grants() {
    let fixture = fixture();
    run_child(
        "helper",
        SandboxPolicy::new(SandboxProfile::Helper),
        &fixture,
    );
}

#[test]
fn a_live_browser_reads_anywhere_but_writes_only_its_grants() {
    let fixture = fixture();
    let policy = SandboxPolicy {
        kill_on_parent_death: false,
        ..SandboxPolicy::new(SandboxProfile::Browser)
    };
    run_child("browser", policy, &fixture);
}

#[test]
fn a_live_worker_inside_bubblewrap_sees_only_its_mount_view() {
    let fixture = fixture();
    let policy = SandboxPolicy {
        bubblewrap: BubblewrapMode::Required,
        ..SandboxPolicy::new(SandboxProfile::Worker)
    };
    if run_child("bubblewrap-worker", policy, &fixture).is_none() {
        // Without bubblewrap the launch must have been refused, which the
        // admission tests pin; record why for the log.
        eprintln!("bubblewrap status: {}", bubblewrap_status());
    }
}

#[test]
fn a_browser_cannot_be_placed_inside_bubblewrap() {
    let policy = SandboxPolicy {
        bubblewrap: BubblewrapMode::Required,
        ..SandboxPolicy::new(SandboxProfile::Browser)
    };
    match prepare(&policy) {
        Err(SandboxError::BubblewrapUnsupportedProfile(SandboxProfile::Browser)) => {}
        // A host without seccomp refuses earlier, which is also closed.
        Err(SandboxError::SeccompUnavailable | SandboxError::UnsupportedArchitecture) => {}
        Err(other) => panic!("unexpected refusal: {other}"),
        Ok(_) => panic!("a browser was admitted into bubblewrap"),
    }
}

fn errno_of<T>(result: std::io::Result<T>) -> Option<i32> {
    result.err().and_then(|error| error.raw_os_error())
}

fn last_errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn path_var(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("{name} is unset")))
}

/// Can this process start a child? Reaps it when it can.
fn fork_succeeds() -> bool {
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        unsafe { libc::_exit(0) };
    }
    if pid < 0 {
        return false;
    }
    let mut status = 0;
    unsafe { libc::waitpid(pid, &mut status, 0) };
    true
}

/// Runs only inside a launch from the tests above.
#[test]
#[ignore = "runs inside a sandboxed launch from the live tests"]
fn sandboxed_child_probe() {
    let Ok(mode) = std::env::var(CHILD_MODE) else {
        return;
    };
    let writable = path_var(CHILD_WRITABLE);
    let outside = path_var(CHILD_OUTSIDE);
    let socket = path_var(CHILD_SOCKET);

    // Every profile can use its writable grant, and nothing written there is
    // executable.
    let written = writable.join("written");
    std::fs::write(&written, b"ok").expect("write inside the writable grant");
    assert_eq!(std::fs::read(&written).unwrap(), b"ok");
    // Every profile is denied io_uring, kernel keyrings and debugger
    // attachment; the last would reach same-user processes outside the
    // sandbox.
    assert_eq!(
        unsafe { libc::syscall(libc::SYS_io_uring_setup, 1, std::ptr::null_mut::<u8>()) },
        -1
    );
    assert_eq!(last_errno(), libc::EPERM);
    assert_eq!(unsafe { libc::syscall(libc::SYS_keyctl, 0, 0, 0) }, -1);
    assert_eq!(last_errno(), libc::EPERM);
    let parent = unsafe { libc::getppid() };
    assert_eq!(
        unsafe { libc::ptrace(libc::PTRACE_ATTACH, parent, 0, 0) },
        -1
    );
    assert_eq!(last_errno(), libc::EPERM);
    let mut byte = 0_u8;
    let local = libc::iovec {
        iov_base: (&mut byte as *mut u8).cast(),
        iov_len: 1,
    };
    let remote = libc::iovec {
        iov_base: std::ptr::null_mut(),
        iov_len: 1,
    };
    assert_eq!(
        unsafe { libc::process_vm_readv(parent, &local, 1, &remote, 1, 0) },
        -1
    );
    assert_eq!(last_errno(), libc::EPERM);

    let outside_write = std::fs::write(outside.join("planted"), b"x");
    match mode.as_str() {
        "worker" | "bubblewrap-worker" => {
            assert!(
                outside_write.is_err(),
                "the worker wrote outside its grants"
            );
            assert!(std::fs::read(outside.join("secret")).is_err());
            assert!(std::fs::read("/etc/hostname").is_err());
            assert_eq!(
                unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) },
                -1
            );
            assert_eq!(last_errno(), libc::EPERM);
            assert!(UnixStream::connect(&socket).is_err());
            if let Some(display) = std::env::var_os(CHILD_DISPLAY_SOCKET) {
                assert!(
                    UnixStream::connect(display).is_err(),
                    "the worker reached the compositor"
                );
            }
            assert!(!fork_succeeds(), "the worker started a process");
            assert_eq!(unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) }, -1);
            // Threads remain available to the runtime.
            std::thread::spawn(|| ()).join().unwrap();
            if mode == "bubblewrap-worker" {
                // The secret is absent from the mount view, not merely denied.
                assert_eq!(
                    errno_of(std::fs::metadata(outside.join("secret"))),
                    Some(libc::ENOENT)
                );
                assert_eq!(std::process::id(), 2, "expected a fresh PID namespace");
            } else {
                assert_eq!(errno_of(outside_write), Some(libc::EACCES));
            }
        }
        "helper" => {
            assert_eq!(errno_of(outside_write), Some(libc::EACCES));
            assert_eq!(
                errno_of(std::fs::read(outside.join("secret"))),
                Some(libc::EACCES)
            );
            UnixStream::connect(&socket).expect("a helper reaches a socket");
            assert!(fork_succeeds(), "a helper may start processes");
            assert_eq!(unsafe { libc::unshare(libc::CLONE_NEWUSER) }, -1);
            assert_eq!(last_errno(), libc::EPERM);
            assert_eq!(unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) }, -1);
            assert_eq!(last_errno(), libc::EPERM);
        }
        "browser" => {
            assert_eq!(errno_of(outside_write), Some(libc::EACCES));
            assert_eq!(
                std::fs::read(outside.join("secret")).expect("a browser reads anywhere"),
                b"not for the sandbox"
            );
            assert!(
                std::fs::remove_file(outside.join("secret")).is_err(),
                "the browser deleted a file outside its grants"
            );
            UnixStream::connect(&socket).expect("a browser reaches a socket");
            assert!(fork_succeeds(), "a browser may start processes");
        }
        other => panic!("unknown child mode {other}"),
    }
}
