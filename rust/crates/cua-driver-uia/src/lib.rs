// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Testable authorization policy for the Windows UIAccess worker.
//!
//! The production binary carries a `uiAccess=true` manifest and therefore
//! cannot be launched by an unelevated test runner. Keeping the pure policy in
//! this library lets CI execute the security checks without weakening the
//! production manifest. Nothing here touches Win32, so the tests run on every
//! host.
//!
//! Two layers decide who may talk to the worker's named pipe:
//!
//! - The pipe's security descriptor ([`current_user_pipe_sddl`]) admits only the
//!   worker's own user, with read and write access only, and its mandatory
//!   label refuses both reads and writes from anything below medium integrity.
//! - Every connection must then come from the exact process that launched the
//!   worker ([`verify_parent_proof`]): same process id, same creation time (a
//!   reused process id has a different one), same executable, same user, at
//!   medium integrity or above.

/// `SECURITY_MANDATORY_MEDIUM_RID`: the integrity of an ordinary user process.
pub const SECURITY_MANDATORY_MEDIUM_RID: u32 = 0x2000;

/// A string that is not a well-formed SID, so formatting it into a security
/// descriptor could change the descriptor's meaning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SddlError;

impl std::fmt::Display for SddlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the worker user SID is not a well-formed SID string")
    }
}

impl std::error::Error for SddlError {}

fn is_sid_string(sid: &str) -> bool {
    sid.strip_prefix("S-1-").is_some_and(|rest| {
        rest.split('-')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    })
}

/// Security descriptor for the worker's pipe: only `sid` gets access.
///
/// `GRGW` (generic read and write) is all either side needs. For a pipe,
/// generic write includes `FILE_CREATE_PIPE_INSTANCE` (the same bit as
/// `FILE_APPEND_DATA`), so the worker can keep creating instances; clients only
/// read and write messages. The mandatory label `ME` with `NWNR` refuses both
/// writes and reads from callers below medium integrity, so a low-integrity
/// or AppContainer process of the same user cannot open the pipe at all.
/// The SID is validated first so no input can inject further ACEs.
pub fn current_user_pipe_sddl(sid: &str) -> Result<String, SddlError> {
    if !is_sid_string(sid) {
        return Err(SddlError);
    }
    Ok(format!("D:P(A;;GRGW;;;{sid})S:(ML;;NWNR;;;ME)"))
}

/// What identifies one running process beyond its reusable id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthorizedParentProof {
    pub pid: u32,
    /// Process creation time as a `FILETIME` (100 ns intervals since 1601).
    pub creation_time: u64,
    /// Full Win32 path of the process image.
    pub image_path: String,
    /// The process token's user SID as a string.
    pub user_sid: String,
    /// The process token's mandatory integrity RID.
    pub integrity_rid: u32,
}

/// Which part of a proof did not match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParentProofMismatch {
    /// The connecting process could not be identified.
    Unavailable,
    Pid,
    /// Same id, different process: the id was reused.
    CreationTime,
    ImagePath,
    UserSid,
    IntegrityBelowMedium,
    /// The launch named a creation time the parent does not have.
    LaunchCreationTime,
}

impl std::fmt::Display for ParentProofMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "the connecting process could not be identified",
            Self::Pid => "the connecting process is not the authorized parent",
            Self::CreationTime => "the authorized parent's process id was reused",
            Self::ImagePath => "the connecting process runs a different executable",
            Self::UserSid => "the connecting process runs as a different user",
            Self::IntegrityBelowMedium => "the connecting process is below medium integrity",
            Self::LaunchCreationTime => {
                "the authorized parent's creation time does not match the launch arguments"
            }
        })
    }
}

impl std::error::Error for ParentProofMismatch {}

/// Windows paths compare case-insensitively, and the same file may be named
/// with or without the `\\?\` prefix.
fn normalize_image_path(path: &str) -> String {
    path.strip_prefix(r"\\?\").unwrap_or(path).to_lowercase()
}

/// Accept a pipe client only if it is exactly the process captured at launch.
pub fn verify_parent_proof(
    expected: &AuthorizedParentProof,
    observed: Option<&AuthorizedParentProof>,
) -> Result<(), ParentProofMismatch> {
    let observed = observed.ok_or(ParentProofMismatch::Unavailable)?;
    if observed.pid != expected.pid {
        return Err(ParentProofMismatch::Pid);
    }
    if observed.creation_time != expected.creation_time {
        return Err(ParentProofMismatch::CreationTime);
    }
    if normalize_image_path(&observed.image_path) != normalize_image_path(&expected.image_path) {
        return Err(ParentProofMismatch::ImagePath);
    }
    if observed.user_sid != expected.user_sid {
        return Err(ParentProofMismatch::UserSid);
    }
    if observed.integrity_rid < SECURITY_MANDATORY_MEDIUM_RID {
        return Err(ParentProofMismatch::IntegrityBelowMedium);
    }
    Ok(())
}

/// Check the parent captured at startup before trusting it: it must run as
/// the worker's own user at medium integrity or above, and when the launcher
/// passed its creation time, it must be that process and not a later one that
/// reused its id.
pub fn verify_startup_parent(
    parent: &AuthorizedParentProof,
    launch: &AuthorizedParentArgs,
    worker_user_sid: &str,
) -> Result<(), ParentProofMismatch> {
    if parent.pid != launch.pid {
        return Err(ParentProofMismatch::Pid);
    }
    if launch
        .creation_time
        .is_some_and(|created| created != parent.creation_time)
    {
        return Err(ParentProofMismatch::LaunchCreationTime);
    }
    if parent.user_sid != worker_user_sid {
        return Err(ParentProofMismatch::UserSid);
    }
    if parent.integrity_rid < SECURITY_MANDATORY_MEDIUM_RID {
        return Err(ParentProofMismatch::IntegrityBelowMedium);
    }
    Ok(())
}

/// The parent identity named on the worker's command line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthorizedParentArgs {
    pub pid: u32,
    /// `--authorized-parent-created`: the parent's creation `FILETIME`, when
    /// the launcher supplies it to close the window between its exit and the
    /// worker's startup.
    pub creation_time: Option<u64>,
}

/// Parse `--authorized-parent-pid <pid>` (required) and
/// `--authorized-parent-created <filetime>` (optional).
pub fn parse_authorized_parent<I>(args: I) -> Result<AuthorizedParentArgs, String>
where
    I: IntoIterator<Item = String>,
{
    let mut pid = None;
    let mut creation_time = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--authorized-parent-pid" => {
                let value = args
                    .next()
                    .ok_or("--authorized-parent-pid requires a value")?;
                let parsed = value
                    .parse::<u32>()
                    .ok()
                    .filter(|pid| *pid != 0)
                    .ok_or("--authorized-parent-pid must be a positive process id")?;
                pid = Some(parsed);
            }
            "--authorized-parent-created" => {
                let value = args
                    .next()
                    .ok_or("--authorized-parent-created requires a value")?;
                let parsed = value
                    .parse::<u64>()
                    .ok()
                    .filter(|created| *created != 0)
                    .ok_or("--authorized-parent-created must be a positive FILETIME")?;
                creation_time = Some(parsed);
            }
            _ => {}
        }
    }
    let pid = pid.ok_or(
        "missing --authorized-parent-pid; the UIAccess worker may only be launched by cua-driver serve",
    )?;
    Ok(AuthorizedParentArgs { pid, creation_time })
}

#[cfg(test)]
mod authorization_tests {
    use super::*;

    const SID: &str = "S-1-5-21-1004336348-1177238915-682003330-512";

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn parent() -> AuthorizedParentProof {
        AuthorizedParentProof {
            pid: 4242,
            creation_time: 133_000_000_000_000_000,
            image_path: r"C:\Program Files\Cua\cua-driver.exe".to_owned(),
            user_sid: SID.to_owned(),
            integrity_rid: SECURITY_MANDATORY_MEDIUM_RID,
        }
    }

    #[test]
    fn pipe_descriptor_grants_read_write_to_the_user_only() {
        assert_eq!(
            current_user_pipe_sddl(SID).unwrap(),
            format!("D:P(A;;GRGW;;;{SID})S:(ML;;NWNR;;;ME)")
        );
        assert!(current_user_pipe_sddl("S-1-5-18").is_ok());
    }

    #[test]
    fn pipe_descriptor_refuses_anything_but_a_sid() {
        for bad in [
            "",
            "S-1-",
            "s-1-5-21",
            "S-1--5",
            "S-1-5-",
            "S-1-5-21-1)(A;;GA;;;WD",
            "S-1-5;21",
            "S-1-5-21)",
            "WD",
            "S-1-5-21 ",
            "S-1-5-2a",
        ] {
            assert_eq!(current_user_pipe_sddl(bad), Err(SddlError), "{bad:?}");
        }
    }

    #[test]
    fn launch_requires_explicit_parent_pid() {
        assert!(parse_authorized_parent(args(&[])).is_err());
        assert!(parse_authorized_parent(args(&["--authorized-parent-pid"])).is_err());
        assert!(parse_authorized_parent(args(&["--authorized-parent-pid", "0"])).is_err());
        assert!(parse_authorized_parent(args(&["--authorized-parent-pid", "-1"])).is_err());
        assert_eq!(
            parse_authorized_parent(args(&["--authorized-parent-pid", "4242"])).unwrap(),
            AuthorizedParentArgs {
                pid: 4242,
                creation_time: None
            }
        );
        assert_eq!(
            parse_authorized_parent(args(&[
                "--authorized-parent-created",
                "133000000000000000",
                "--authorized-parent-pid",
                "4242",
            ]))
            .unwrap(),
            AuthorizedParentArgs {
                pid: 4242,
                creation_time: Some(133_000_000_000_000_000)
            }
        );
        assert!(parse_authorized_parent(args(&[
            "--authorized-parent-pid",
            "4242",
            "--authorized-parent-created",
            "soon",
        ]))
        .is_err());
    }

    #[test]
    fn the_exact_parent_is_accepted() {
        assert_eq!(verify_parent_proof(&parent(), Some(&parent())), Ok(()));
        let mut elevated = parent();
        elevated.integrity_rid = 0x3000;
        assert_eq!(verify_parent_proof(&parent(), Some(&elevated)), Ok(()));
    }

    #[test]
    fn image_paths_compare_like_windows_paths() {
        let mut observed = parent();
        observed.image_path = r"\\?\c:\program files\CUA\CUA-DRIVER.EXE".to_owned();
        assert_eq!(verify_parent_proof(&parent(), Some(&observed)), Ok(()));
        observed.image_path = r"C:\Users\Public\cua-driver.exe".to_owned();
        assert_eq!(
            verify_parent_proof(&parent(), Some(&observed)),
            Err(ParentProofMismatch::ImagePath)
        );
    }

    #[test]
    fn every_identity_difference_is_refused() {
        let expected = parent();
        let mismatch = |edit: fn(&mut AuthorizedParentProof)| {
            let mut observed = parent();
            edit(&mut observed);
            verify_parent_proof(&expected, Some(&observed))
        };
        assert_eq!(
            verify_parent_proof(&expected, None),
            Err(ParentProofMismatch::Unavailable)
        );
        assert_eq!(mismatch(|p| p.pid = 4243), Err(ParentProofMismatch::Pid));
        // A process that reused the parent's id has a later creation time.
        assert_eq!(
            mismatch(|p| p.creation_time += 1),
            Err(ParentProofMismatch::CreationTime)
        );
        assert_eq!(
            mismatch(|p| p.user_sid = "S-1-5-21-1-2-3-1001".to_owned()),
            Err(ParentProofMismatch::UserSid)
        );
        assert_eq!(
            mismatch(|p| p.integrity_rid = 0x1000),
            Err(ParentProofMismatch::IntegrityBelowMedium)
        );
        assert_eq!(
            mismatch(|p| p.integrity_rid = 0x1FFF),
            Err(ParentProofMismatch::IntegrityBelowMedium)
        );
    }

    #[test]
    fn startup_parent_must_be_the_launching_user_and_process() {
        let launch = AuthorizedParentArgs {
            pid: 4242,
            creation_time: None,
        };
        assert_eq!(verify_startup_parent(&parent(), &launch, SID), Ok(()));
        let pinned = AuthorizedParentArgs {
            creation_time: Some(parent().creation_time),
            ..launch
        };
        assert_eq!(verify_startup_parent(&parent(), &pinned, SID), Ok(()));
        let reused = AuthorizedParentArgs {
            creation_time: Some(parent().creation_time - 1),
            ..launch
        };
        assert_eq!(
            verify_startup_parent(&parent(), &reused, SID),
            Err(ParentProofMismatch::LaunchCreationTime)
        );
        assert_eq!(
            verify_startup_parent(&parent(), &launch, "S-1-5-21-9-9-9-1001"),
            Err(ParentProofMismatch::UserSid)
        );
        let mut low = parent();
        low.integrity_rid = 0x1000;
        assert_eq!(
            verify_startup_parent(&low, &launch, SID),
            Err(ParentProofMismatch::IntegrityBelowMedium)
        );
        let other = AuthorizedParentArgs { pid: 1, ..launch };
        assert_eq!(
            verify_startup_parent(&parent(), &other, SID),
            Err(ParentProofMismatch::Pid)
        );
    }
}
