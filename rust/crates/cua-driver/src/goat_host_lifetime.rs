//! Lifetime containment for runtimes owned by an embedding host. Standalone
//! daemons deliberately survive their launcher and must never enter this path.

pub struct StartupParent {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pid: libc::pid_t,
}

impl StartupParent {
    pub fn capture() -> Self {
        Self {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            pid: unsafe { libc::getppid() },
        }
    }

    pub fn install(self, command: &crate::cli::Command) -> anyhow::Result<()> {
        if !cua_driver_core::embedded_mode()
            || !matches!(
                command,
                crate::cli::Command::Serve { .. }
                    | crate::cli::Command::Mcp {
                        direct: true,
                        socket: None,
                        ..
                    }
            )
        {
            return Ok(());
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        unix::install(self.pid)?;
        Ok(())
    }

    /// The SDK's `__private-worker` is host-owned although it runs without
    /// `--embedded`: give it the same private group and parent watch.
    /// Windows hosts contain it with a kill-on-close Job Object instead.
    pub fn install_private_worker(self) -> anyhow::Result<()> {
        cua_driver_core::mark_host_owned_runtime();
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            // The SDK names its own pid, so a host running as pid 1 (a
            // container's init) is told apart from an orphaned worker.
            let host = std::env::var(cua_driver_sdk::worker::PRIVATE_WORKER_HOST_PID_ENV)
                .ok()
                .and_then(|value| value.parse::<libc::pid_t>().ok());
            unix::install_with(self.pid, host)?;
        }
        Ok(())
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod unix {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::OnceLock;

    // Only this process holds the writer: CLOEXEC prevents spawned helpers
    // from extending its lifetime. The sentinel reserves our process-group id
    // until cleanup, so a delayed EOF cannot signal a recycled group.
    static LIFETIME_GROUP: OnceLock<cua_driver_core::goat_process_group::ProcessGroupLifetime> =
        OnceLock::new();

    /// How a failed `pidfd_open(parent, 0)` on Linux should be handled.
    ///
    /// We intentionally watch the parent **process** (pidfd with `getppid`
    /// polling fallback), never `PR_SET_PDEATHSIG`. On Linux `PR_SET_PDEATHSIG`
    /// binds to the spawning OS thread rather than the parent process, so an
    /// embedded host that spawns `cua-driver` from a short-lived worker thread
    /// (e.g. Tokio blocking pool or libuv worker) would trigger spurious
    /// `SIGTERM` as soon as that thread exits.
    #[cfg(any(target_os = "linux", test))]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum PidfdOpenFallback {
        /// The parent process already exited (`ESRCH`).
        ParentExited,
        /// Kernel lacks `pidfd_open` (`ENOSYS`) or seccomp blocks it (`EPERM`):
        /// fall back to polling `getppid()` (still process-bound, never thread-bound).
        PollParentPid,
        /// Unexpected OS failure; fail closed rather than running unsupervised.
        Fatal,
    }

    #[cfg(any(target_os = "linux", test))]
    pub(super) fn classify_pidfd_open_error(errno: i32) -> PidfdOpenFallback {
        match errno {
            libc::ESRCH => PidfdOpenFallback::ParentExited,
            libc::ENOSYS | libc::EPERM => PidfdOpenFallback::PollParentPid,
            _ => PidfdOpenFallback::Fatal,
        }
    }

    /// Whether the startup parent shows the runtime was orphaned before it
    /// could install its watch. Without a named host, a parent of pid 1 means
    /// the launcher already died; a named host may itself be pid 1.
    pub(super) fn orphaned_at_startup(parent: libc::pid_t, host: Option<libc::pid_t>) -> bool {
        match host {
            Some(host) => parent != host,
            None => parent <= 1,
        }
    }

    pub(super) fn install(parent: libc::pid_t) -> anyhow::Result<()> {
        install_with(parent, None)
    }

    pub(super) fn install_with(
        parent: libc::pid_t,
        host: Option<libc::pid_t>,
    ) -> anyhow::Result<()> {
        let pid = unsafe { libc::getpid() };
        if unsafe { libc::setpgid(0, 0) } != 0 && unsafe { libc::getpgrp() } != pid {
            return Err(io::Error::last_os_error().into());
        }
        LIFETIME_GROUP
            .set(cua_driver_core::goat_process_group::ProcessGroupLifetime::new(pid)?)
            .map_err(|_| io::Error::other("embedded lifetime already installed"))?;
        if orphaned_at_startup(parent, host) || unsafe { libc::getppid() } != parent {
            terminate_group();
        }
        watch_parent(parent)?;
        Ok(())
    }

    fn terminate_group() -> ! {
        unsafe {
            libc::kill(-libc::getpid(), libc::SIGKILL);
            libc::_exit(1);
        }
    }

    #[cfg(target_os = "linux")]
    fn watch_parent(parent: libc::pid_t) -> io::Result<()> {
        match watch_parent_process(parent) {
            Ok(()) => Ok(()),
            Err(error) => match error.raw_os_error().map(classify_pidfd_open_error) {
                Some(PidfdOpenFallback::ParentExited) => terminate_group(),
                Some(PidfdOpenFallback::PollParentPid) => watch_parent_by_polling(parent),
                Some(PidfdOpenFallback::Fatal) | None => Err(error),
            },
        }
    }

    #[cfg(target_os = "linux")]
    fn watch_parent_by_polling(parent: libc::pid_t) -> io::Result<()> {
        std::thread::Builder::new()
            .name("goat-parent-exit".into())
            .spawn(move || loop {
                if unsafe { libc::getppid() } != parent {
                    terminate_group();
                }
                std::thread::sleep(std::time::Duration::from_millis(250));
            })?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn watch_parent_process(parent: libc::pid_t) -> io::Result<()> {
        // pidfd_open returns a close-on-exec descriptor bound to the parent
        // process (TGID) that becomes readable once the parent process exits,
        // immune to ephemeral spawning-thread exits and inherited SIGTERM masks.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, parent, 0) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let pidfd = unsafe { OwnedFd::from_raw_fd(raw as libc::c_int) };
        // The parent may have exited, and its pid been reused, before the open.
        if unsafe { libc::getppid() } != parent {
            terminate_group();
        }
        std::thread::Builder::new()
            .name("goat-parent-exit".into())
            .spawn(move || loop {
                let mut poll = libc::pollfd {
                    fd: pidfd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let result = unsafe { libc::poll(&mut poll, 1, -1) };
                if result < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                // Parent exit, or a failed watch: both are terminal, as on macOS.
                terminate_group();
            })?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn watch_parent(parent: libc::pid_t) -> io::Result<()> {
        let raw = unsafe { libc::kqueue() };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let queue = unsafe { OwnedFd::from_raw_fd(raw) };
        if unsafe { libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let change = libc::kevent {
            ident: parent as libc::uintptr_t,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        if unsafe { libc::kevent(raw, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) } < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                terminate_group();
            }
            return Err(error);
        }
        if unsafe { libc::getppid() } != parent {
            terminate_group();
        }
        std::thread::Builder::new()
            .name("goat-parent-exit".into())
            .spawn(move || {
                let mut event = std::mem::MaybeUninit::<libc::kevent>::uninit();
                loop {
                    let result = unsafe {
                        libc::kevent(
                            queue.as_raw_fd(),
                            std::ptr::null(),
                            0,
                            event.as_mut_ptr(),
                            1,
                            std::ptr::null(),
                        )
                    };
                    if result < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                    {
                        continue;
                    }
                    // A failed watch is also terminal: continuing would leave
                    // a privileged runtime without its host-lifetime guarantee.
                    terminate_group();
                }
            })?;
        Ok(())
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::unix::{classify_pidfd_open_error, orphaned_at_startup, PidfdOpenFallback};

    #[test]
    fn a_named_host_may_be_pid_one_and_an_unnamed_parent_may_not() {
        // Embedded runtimes and workers from older SDKs name no host.
        assert!(orphaned_at_startup(1, None));
        assert!(!orphaned_at_startup(4242, None));
        // The SDK names its pid; a container init host is pid 1.
        assert!(!orphaned_at_startup(1, Some(1)));
        assert!(!orphaned_at_startup(4242, Some(4242)));
        // Reparented to init (or a subreaper) before startup: orphaned.
        assert!(orphaned_at_startup(1, Some(4242)));
        assert!(orphaned_at_startup(77, Some(4242)));
    }

    #[test]
    fn pidfd_open_error_classification_avoids_thread_bound_pdeathsig() {
        assert_eq!(
            classify_pidfd_open_error(libc::ESRCH),
            PidfdOpenFallback::ParentExited
        );
        assert_eq!(
            classify_pidfd_open_error(libc::ENOSYS),
            PidfdOpenFallback::PollParentPid
        );
        assert_eq!(
            classify_pidfd_open_error(libc::EPERM),
            PidfdOpenFallback::PollParentPid
        );
        assert_eq!(
            classify_pidfd_open_error(libc::EMFILE),
            PidfdOpenFallback::Fatal
        );
    }
}
