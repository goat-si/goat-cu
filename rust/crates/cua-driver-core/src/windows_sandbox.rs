// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Reusable AppContainer sandbox primitives for Windows worker processes.
//!
//! An AppContainer (LowBox) token with an empty capability set is the
//! documented Windows primitive that denies a process the network, the user
//! profile, the credential store and every securable object that does not
//! grant the container's SID. A worker is placed in one by creating a profile
//! (`CreateAppContainerProfile`), passing its SID through
//! `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES` with zero capabilities, and
//! deleting the profile once the worker is gone.
//!
//! This module owns those mechanics so any worker launcher can use them; the
//! policy around them (profile naming, recovery journals, filesystem grants,
//! job limits, desktops) stays with each caller. Errors carry the raw HRESULT
//! or OS error so callers can report them in their own vocabulary.
//!
//! Name validation and delete-result classification are pure and tested on
//! every host.

/// The longest profile name Windows accepts, in UTF-16 code units.
pub const APP_CONTAINER_PROFILE_NAME_MAX: usize = 64;

/// `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`: the exact handles a child inherits.
pub const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;

/// `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`: the AppContainer a child
/// starts in.
pub const PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES: usize = 0x0002_0009;

/// Why a profile name cannot be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileNameError {
    Empty,
    TooLong,
    /// Holds a character outside ASCII letters, digits, `.`, `_` and `-`.
    InvalidCharacter,
}

impl std::fmt::Display for ProfileNameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Empty => "the AppContainer profile name is empty",
            Self::TooLong => "the AppContainer profile name exceeds the Windows limit",
            Self::InvalidCharacter => "the AppContainer profile name has an unsupported character",
        })
    }
}

impl std::error::Error for ProfileNameError {}

/// Check a profile name against the Windows length limit and a conservative
/// character set. Windows tolerates more characters, but a name restricted to
/// these can never be confused with a path, a SID string or another profile's
/// moniker.
pub fn validate_app_container_profile_name(name: &str) -> Result<(), ProfileNameError> {
    if name.is_empty() {
        return Err(ProfileNameError::Empty);
    }
    if name.encode_utf16().count() > APP_CONTAINER_PROFILE_NAME_MAX {
        return Err(ProfileNameError::TooLong);
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(ProfileNameError::InvalidCharacter);
    }
    Ok(())
}

/// Classify a `DeleteAppContainerProfile` HRESULT. Deleting a profile that is
/// already gone succeeds, so cleanup is idempotent; any other failure is
/// returned as the raw HRESULT.
pub fn classify_app_container_delete(status: i32) -> Result<(), i32> {
    // HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND) and HRESULT_FROM_WIN32(ERROR_NOT_FOUND).
    const HRESULT_FILE_NOT_FOUND: i32 = -2_147_024_894;
    const HRESULT_NOT_FOUND: i32 = -2_147_023_728;

    if status >= 0 || matches!(status, HRESULT_FILE_NOT_FOUND | HRESULT_NOT_FOUND) {
        Ok(())
    } else {
        Err(status)
    }
}

/// Why an AppContainer profile could not be created.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppContainerCreateError {
    InvalidName(ProfileNameError),
    /// `CreateAppContainerProfile` failed with this HRESULT.
    Create(i32),
    /// Windows reported success but returned no SID; the profile was deleted.
    EmptySid,
}

impl std::fmt::Display for AppContainerCreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidName(cause) => cause.fmt(f),
            Self::Create(status) => {
                write!(
                    f,
                    "failed to create the AppContainer profile (hresult {status:#010x})"
                )
            }
            Self::EmptySid => f.write_str("the AppContainer profile returned an empty SID"),
        }
    }
}

impl std::error::Error for AppContainerCreateError {}

#[cfg(target_os = "windows")]
pub use windows_impl::{
    delete_app_container_profile, AppContainerProfile, AttributeListError, ProcThreadAttributeList,
    SecurityCapabilities,
};

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::ffi::c_void;

    use super::{
        classify_app_container_delete, validate_app_container_profile_name, AppContainerCreateError,
    };

    #[link(name = "userenv")]
    extern "system" {
        fn CreateAppContainerProfile(
            name: *const u16,
            display_name: *const u16,
            description: *const u16,
            capabilities: *mut c_void,
            capability_count: u32,
            sid: *mut *mut c_void,
        ) -> i32;
        fn DeleteAppContainerProfile(name: *const u16) -> i32;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn FreeSid(sid: *mut c_void) -> *mut c_void;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn InitializeProcThreadAttributeList(
            list: *mut c_void,
            attribute_count: u32,
            flags: u32,
            size: *mut usize,
        ) -> i32;
        fn UpdateProcThreadAttribute(
            list: *mut c_void,
            flags: u32,
            attribute: usize,
            value: *mut c_void,
            size: usize,
            previous_value: *mut c_void,
            return_size: *mut usize,
        ) -> i32;
        fn DeleteProcThreadAttributeList(list: *mut c_void);
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// A zero-capability AppContainer profile and its SID.
    ///
    /// Dropping it makes one best-effort attempt to delete a profile that was
    /// not deleted explicitly, then frees the SID. Callers that need retries
    /// or reporting call [`AppContainerProfile::delete_profile`] first.
    pub struct AppContainerProfile {
        sid: *mut c_void,
        name: Vec<u16>,
        profile_deleted: bool,
    }

    // The SID is an owned allocation released by `FreeSid`; no thread-local
    // state is associated with the pointer.
    unsafe impl Send for AppContainerProfile {}

    impl AppContainerProfile {
        /// Create a profile with no capabilities.
        pub fn create(
            name: &str,
            display_name: &str,
            description: &str,
        ) -> Result<Self, AppContainerCreateError> {
            validate_app_container_profile_name(name)
                .map_err(AppContainerCreateError::InvalidName)?;
            let name = wide(name);
            let display_name = wide(display_name);
            let description = wide(description);
            let mut sid: *mut c_void = std::ptr::null_mut();
            let status = unsafe {
                CreateAppContainerProfile(
                    name.as_ptr(),
                    display_name.as_ptr(),
                    description.as_ptr(),
                    std::ptr::null_mut(),
                    0,
                    &mut sid,
                )
            };
            if status < 0 {
                return Err(AppContainerCreateError::Create(status));
            }
            if sid.is_null() {
                unsafe {
                    DeleteAppContainerProfile(name.as_ptr());
                }
                return Err(AppContainerCreateError::EmptySid);
            }
            Ok(Self {
                sid,
                name,
                profile_deleted: false,
            })
        }

        /// The container SID, valid for the lifetime of this value.
        pub fn sid(&self) -> *mut c_void {
            self.sid
        }

        /// Whether the profile has been deleted.
        pub fn is_deleted(&self) -> bool {
            self.profile_deleted
        }

        /// Delete the profile. Idempotent; a failure returns the HRESULT and
        /// can be retried.
        pub fn delete_profile(&mut self) -> Result<(), i32> {
            if self.profile_deleted {
                return Ok(());
            }
            classify_app_container_delete(unsafe {
                DeleteAppContainerProfile(self.name.as_ptr())
            })?;
            self.profile_deleted = true;
            Ok(())
        }
    }

    impl Drop for AppContainerProfile {
        fn drop(&mut self) {
            let _ = self.delete_profile();
            unsafe {
                FreeSid(self.sid);
            }
        }
    }

    /// Delete a profile by name, for recovery when no handle survived.
    pub fn delete_app_container_profile(name: &str) -> Result<(), i32> {
        let name = wide(name);
        classify_app_container_delete(unsafe { DeleteAppContainerProfile(name.as_ptr()) })
    }

    /// `SECURITY_CAPABILITIES` as `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`
    /// reads it.
    #[repr(C)]
    pub struct SecurityCapabilities {
        pub app_container_sid: *mut c_void,
        pub capabilities: *mut c_void,
        pub capability_count: u32,
        pub reserved: u32,
    }

    impl SecurityCapabilities {
        /// The container with no capabilities: no network, no user libraries,
        /// no device access.
        pub fn zero_capability(app_container_sid: *mut c_void) -> Self {
            Self {
                app_container_sid,
                capabilities: std::ptr::null_mut(),
                capability_count: 0,
                reserved: 0,
            }
        }
    }

    /// Why a process attribute list could not be built.
    #[derive(Debug)]
    pub enum AttributeListError {
        Size(std::io::Error),
        Initialize(std::io::Error),
    }

    /// A `PROC_THREAD_ATTRIBUTE_LIST` in a pointer-aligned allocation.
    pub struct ProcThreadAttributeList {
        storage: Vec<usize>,
    }

    impl ProcThreadAttributeList {
        pub fn new(count: u32) -> Result<Self, AttributeListError> {
            let mut size: usize = 0;
            unsafe {
                InitializeProcThreadAttributeList(std::ptr::null_mut(), count, 0, &mut size);
            }
            if size == 0 {
                return Err(AttributeListError::Size(std::io::Error::last_os_error()));
            }
            // `Vec<usize>` guarantees the pointer alignment the attribute list
            // requires; a byte vector does not. The list is only wrapped once it
            // initializes, so `Drop` never deletes an unformed list.
            let mut storage = vec![0_usize; size.div_ceil(std::mem::size_of::<usize>())];
            if unsafe {
                InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), count, 0, &mut size)
            } == 0
            {
                return Err(AttributeListError::Initialize(
                    std::io::Error::last_os_error(),
                ));
            }
            Ok(Self { storage })
        }

        /// The list pointer for `STARTUPINFOEXW::lpAttributeList`.
        pub fn as_mut_ptr(&mut self) -> *mut c_void {
            self.storage.as_mut_ptr().cast()
        }

        /// Add one attribute.
        ///
        /// # Safety
        ///
        /// `value` must point to `size` readable bytes of the type `attribute`
        /// expects, and must stay valid until the process is created.
        pub unsafe fn set(
            &mut self,
            attribute: usize,
            value: *mut c_void,
            size: usize,
        ) -> std::io::Result<()> {
            let list = self.as_mut_ptr();
            if unsafe {
                UpdateProcThreadAttribute(
                    list,
                    0,
                    attribute,
                    value,
                    size,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        }
    }

    impl Drop for ProcThreadAttributeList {
        fn drop(&mut self) {
            unsafe {
                DeleteProcThreadAttributeList(self.storage.as_mut_ptr().cast());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleting_a_missing_profile_is_success() {
        assert_eq!(classify_app_container_delete(0), Ok(()));
        assert_eq!(classify_app_container_delete(1), Ok(()));
        assert_eq!(classify_app_container_delete(-2_147_024_894), Ok(()));
        assert_eq!(classify_app_container_delete(-2_147_023_728), Ok(()));
        // E_ACCESSDENIED and a generic failure are real errors.
        assert_eq!(
            classify_app_container_delete(-2_147_024_891),
            Err(-2_147_024_891)
        );
        assert_eq!(classify_app_container_delete(-1), Err(-1));
    }

    #[test]
    fn profile_names_respect_the_windows_limit_and_character_set() {
        assert_eq!(validate_app_container_profile_name(&"a".repeat(64)), Ok(()));
        assert_eq!(
            validate_app_container_profile_name(&"a".repeat(65)),
            Err(ProfileNameError::TooLong)
        );
        assert_eq!(
            validate_app_container_profile_name(""),
            Err(ProfileNameError::Empty)
        );
        assert_eq!(
            validate_app_container_profile_name("worker.sandbox_1-a"),
            Ok(())
        );
        for bad in ["a b", "a\\b", "a/b", "S-1-15-2-1;x", "naïve", "a\0b"] {
            assert_eq!(
                validate_app_container_profile_name(bad),
                Err(ProfileNameError::InvalidCharacter),
                "{bad:?}"
            );
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn zero_capability_profile_round_trips() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("cua.sandbox.test.{}.{nanos}", std::process::id());
        let mut profile =
            AppContainerProfile::create(&name, "sandbox test", "sandbox helper test").unwrap();
        assert!(!profile.sid().is_null());
        let capabilities = SecurityCapabilities::zero_capability(profile.sid());
        assert_eq!(capabilities.capability_count, 0);
        assert!(capabilities.capabilities.is_null());
        profile.delete_profile().unwrap();
        assert!(profile.is_deleted());
        // A second delete, by handle or by name, finds nothing and succeeds.
        profile.delete_profile().unwrap();
        delete_app_container_profile(&name).unwrap();
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn attribute_list_accepts_security_capabilities() {
        let mut list = ProcThreadAttributeList::new(1).unwrap();
        assert!(!list.as_mut_ptr().is_null());
        let mut capabilities = SecurityCapabilities::zero_capability(std::ptr::null_mut());
        unsafe {
            list.set(
                PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
                std::ptr::addr_of_mut!(capabilities).cast(),
                std::mem::size_of::<SecurityCapabilities>(),
            )
        }
        .unwrap();
    }
}
