// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Read-only macOS code-signing identity verification with bounded `(path, mtime, size)`
//! caching (`<= 60 s` TTL).
//!
//! Uses `SecStaticCodeCreateWithPath` and `SecCodeCopyGuestWithAttributes` via
//! `Security.framework` strictly in read-only mode — never launches the target
//! application, never prompts the user, and never performs network revocation
//! lookups. All OS calls sit behind [`CodeIdentityReader`] so unit tests verify
//! caching, invalidation, TTL expiry, and fail-closed mismatch handling with
//! zero live OS calls.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use cua_driver_core::app_policy::{ObservedCodeIdentity, SigningIdentityVerifier};

/// Hard upper bound on cache freshness for observed code-signing identities.
pub const MAX_CODE_IDENTITY_CACHE_TTL: Duration = Duration::from_secs(60);

/// Upper bound on cached file entries so long-lived daemons keep bounded memory.
pub const MAX_CODE_IDENTITY_CACHE_ENTRIES: usize = 256;

/// File-stat cache key invalidated automatically when a binary is replaced or modified.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CodeIdentityCacheKey {
    pub path: PathBuf,
    pub mtime_nanos: u128,
    pub size: u64,
}

#[derive(Debug, Clone)]
struct CachedIdentity {
    identity: ObservedCodeIdentity,
    cached_at: Instant,
}

/// Low-level seam separating filesystem/Security.framework reads from caching
/// and verification logic so unit tests stay deterministic with zero live calls.
pub trait CodeIdentityReader: Send + Sync {
    /// Resolve `path` to its canonical file metadata `(canonical_path, mtime_nanos, size)`.
    fn stat_file(&self, path: &Path) -> Result<CodeIdentityCacheKey, String>;

    /// Read the code-signing identity for `canonical_path` (and optionally live `pid`)
    /// in strictly read-only mode.
    fn read_identity(
        &self,
        canonical_path: &Path,
        pid: Option<i64>,
    ) -> Result<ObservedCodeIdentity, String>;
}

/// Production read-only macOS code-signing reader backed by `Security.framework`.
#[derive(Debug, Default, Clone, Copy)]
pub struct LiveMacosCodeIdentityReader;

impl CodeIdentityReader for LiveMacosCodeIdentityReader {
    fn stat_file(&self, path: &Path) -> Result<CodeIdentityCacheKey, String> {
        let canonical = std::fs::canonicalize(path)
            .map_err(|error| format!("failed to canonicalize '{}': {error}", path.display()))?;
        let metadata = std::fs::metadata(&canonical)
            .map_err(|error| format!("failed to stat '{}': {error}", canonical.display()))?;
        if !metadata.is_file() {
            return Err(format!("'{}' is not a regular file", canonical.display()));
        }
        let mtime_nanos = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos())
            .ok_or_else(|| format!("unable to read mtime for '{}'", canonical.display()))?;
        Ok(CodeIdentityCacheKey {
            path: canonical,
            mtime_nanos,
            size: metadata.len(),
        })
    }

    fn read_identity(
        &self,
        canonical_path: &Path,
        pid: Option<i64>,
    ) -> Result<ObservedCodeIdentity, String> {
        read_macos_signing_identity(canonical_path, pid)
    }
}

/// Read-only signing identity verifier caching verified identities by
/// `(canonical_path, mtime_nanos, size)` for at most [`MAX_CODE_IDENTITY_CACHE_TTL`].
pub struct CachedCodeIdentityVerifier<R: CodeIdentityReader> {
    reader: R,
    ttl: Duration,
    max_entries: usize,
    cache: Mutex<HashMap<CodeIdentityCacheKey, CachedIdentity>>,
}

impl CachedCodeIdentityVerifier<LiveMacosCodeIdentityReader> {
    /// Construct the production macOS verifier with a 60 s cache TTL.
    pub fn live() -> Self {
        Self::new(LiveMacosCodeIdentityReader, MAX_CODE_IDENTITY_CACHE_TTL)
    }
}

impl<R: CodeIdentityReader> CachedCodeIdentityVerifier<R> {
    /// Construct a verifier with `reader` and a TTL clamped to `<= 60 s`.
    pub fn new(reader: R, ttl: Duration) -> Self {
        Self::with_capacity(reader, ttl, MAX_CODE_IDENTITY_CACHE_ENTRIES)
    }

    /// Construct a verifier with custom entry cap and a TTL clamped to `<= 60 s`.
    pub fn with_capacity(reader: R, ttl: Duration, max_entries: usize) -> Self {
        Self {
            reader,
            ttl: ttl.min(MAX_CODE_IDENTITY_CACHE_TTL),
            max_entries: max_entries.max(1),
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Effective TTL (always `<= 60 s`).
    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Inspect `executable_path` (and optional running `pid`) at timestamp `now`.
    /// Failed reads are never cached so errors always fail closed.
    pub fn inspect_executable_at(
        &self,
        executable_path: &Path,
        pid: Option<i64>,
        now: Instant,
    ) -> Result<ObservedCodeIdentity, String> {
        let key = self.reader.stat_file(executable_path)?;

        {
            let mut cache = self.cache.lock().unwrap();
            if let Some(entry) = cache.get(&key) {
                if now.saturating_duration_since(entry.cached_at) < self.ttl {
                    return Ok(entry.identity.clone());
                }
                cache.remove(&key);
            }
        }

        let identity = self.reader.read_identity(&key.path, pid)?;
        {
            let mut cache = self.cache.lock().unwrap();
            cache.retain(|_, entry| now.saturating_duration_since(entry.cached_at) < self.ttl);
            if cache.len() >= self.max_entries && !cache.contains_key(&key) {
                if let Some(oldest_key) = cache
                    .iter()
                    .min_by_key(|(_, entry)| entry.cached_at)
                    .map(|(k, _)| k.clone())
                {
                    cache.remove(&oldest_key);
                }
            }
            cache.insert(
                key,
                CachedIdentity {
                    identity: identity.clone(),
                    cached_at: now,
                },
            );
        }
        Ok(identity)
    }

    /// Number of currently cached identities.
    pub fn cached_len(&self) -> usize {
        self.cache.lock().unwrap().len()
    }
}

impl<R: CodeIdentityReader> SigningIdentityVerifier for CachedCodeIdentityVerifier<R> {
    fn inspect_executable(
        &self,
        executable_path: &Path,
        pid: Option<i64>,
    ) -> Result<ObservedCodeIdentity, String> {
        self.inspect_executable_at(executable_path, pid, Instant::now())
    }
}

/// Install the read-only macOS signing-identity verifier as the process-wide
/// verifier in `cua_driver_core::app_policy`.
pub fn install() -> bool {
    cua_driver_core::app_policy::install_signing_identity_verifier(Arc::new(
        CachedCodeIdentityVerifier::live(),
    ))
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn read_macos_signing_identity(
    canonical_path: &Path,
    pid: Option<i64>,
) -> Result<ObservedCodeIdentity, String> {
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::data::CFData;
    use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
    use core_foundation::string::{CFString, CFStringRef};
    use core_foundation::url::{kCFURLPOSIXPathStyle, CFURL};
    use security_framework::os::macos::code_signing::{
        Flags, GuestAttributes, SecCode, SecStaticCode,
    };
    use std::ffi::c_void;
    use std::mem::MaybeUninit;

    // `<Security/SecCode.h>`: `kSecCSSigningInformation = 1 << 1`.
    const K_SEC_CS_SIGNING_INFORMATION: u32 = 1 << 1;

    #[link(name = "Security", kind = "framework")]
    extern "C" {
        static kSecCodeInfoIdentifier: CFStringRef;
        static kSecCodeInfoTeamIdentifier: CFStringRef;
        static kSecCodeInfoUnique: CFStringRef;

        fn SecCodeCopyStaticCode(
            code: *mut c_void,
            flags: u32,
            static_code: *mut *mut c_void,
        ) -> i32;

        fn SecCodeCopySigningInformation(
            code: *mut c_void,
            flags: u32,
            information: *mut CFDictionaryRef,
        ) -> i32;
    }

    // Prefer dynamic guest lookup when a live PID is provided so we inspect the
    // exact running image; fall back to on-disk `SecStaticCodeCreateWithPath`
    // only when no PID was supplied. If the running PID's code path disagrees
    // with `canonical_path`, fail closed.
    let static_code = if let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()).filter(|p| *p > 0)
    {
        let mut attrs = GuestAttributes::new();
        attrs.set_pid(pid as libc::pid_t);
        let guest = SecCode::copy_guest_with_attribues(None, &attrs, Flags::NONE)
            .map_err(|error| format!("SecCodeCopyGuestWithAttributes(pid={pid}) failed: {error}"))?;
        let guest_url = guest
            .path(Flags::NONE)
            .map_err(|error| format!("SecCodeCopyPath(pid={pid}) failed: {error}"))?;
        let guest_path = PathBuf::from(guest_url.get_file_system_path(kCFURLPOSIXPathStyle).to_string());
        let guest_canonical = std::fs::canonicalize(&guest_path).unwrap_or(guest_path);
        if guest_canonical != canonical_path {
            return Err(format!(
                "live pid {pid} executable '{}' does not match attested path '{}'",
                guest_canonical.display(),
                canonical_path.display()
            ));
        }
        let mut raw_static: *mut c_void = std::ptr::null_mut();
        let status = unsafe {
            SecCodeCopyStaticCode(
                guest.as_concrete_TypeRef().cast(),
                0,
                &mut raw_static,
            )
        };
        if status != 0 || raw_static.is_null() {
            return Err(format!(
                "SecCodeCopyStaticCode(pid={pid}) failed with OSStatus {status}"
            ));
        }
        unsafe { SecStaticCode::wrap_under_create_rule(raw_static.cast()) }
    } else {
        let cf_url = CFURL::from_path(canonical_path, false).ok_or_else(|| {
            format!(
                "unable to construct CFURL for '{}'",
                canonical_path.display()
            )
        })?;
        SecStaticCode::from_path(&cf_url, Flags::NONE).map_err(|error| {
            format!(
                "SecStaticCodeCreateWithPath('{}') failed: {error}",
                canonical_path.display()
            )
        })?
    };

    let mut info_ref = MaybeUninit::<CFDictionaryRef>::uninit();
    let status = unsafe {
        SecCodeCopySigningInformation(
            static_code.as_concrete_TypeRef().cast(),
            K_SEC_CS_SIGNING_INFORMATION,
            info_ref.as_mut_ptr(),
        )
    };
    if status != 0 {
        return Err(format!(
            "SecCodeCopySigningInformation failed with OSStatus {status}"
        ));
    }
    let info_ptr = unsafe { info_ref.assume_init() };
    if info_ptr.is_null() {
        return Err("SecCodeCopySigningInformation returned null dictionary".to_owned());
    }
    let info: CFDictionary<CFString, CFType> = unsafe { CFDictionary::wrap_under_create_rule(info_ptr) };

    let read_cf_string = |raw_key: CFStringRef| -> Option<String> {
        let key = unsafe { CFString::wrap_under_get_rule(raw_key) };
        let value = info.find(&key)?;
        value
            .downcast::<CFString>()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
    };
    let read_cf_hex = |raw_key: CFStringRef| -> Option<String> {
        let key = unsafe { CFString::wrap_under_get_rule(raw_key) };
        let value = info.find(&key)?;
        value
            .downcast::<CFData>()
            .map(|data| encode_hex_lower(data.bytes()))
            .filter(|hex| !hex.is_empty())
    };

    let team_id = read_cf_string(unsafe { kSecCodeInfoTeamIdentifier });
    let signing_id = read_cf_string(unsafe { kSecCodeInfoIdentifier });
    let cdhash = read_cf_hex(unsafe { kSecCodeInfoUnique });

    if signing_id.is_none() && cdhash.is_none() {
        return Err(format!(
            "executable '{}' carries no readable code-signing identifier or CDHash",
            canonical_path.display()
        ));
    }

    Ok(ObservedCodeIdentity {
        team_id,
        signing_id,
        cdhash,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::app_policy::{
        verify_signing_identity, AppGrantTier, SigningIdentitySpec, APP_IDENTITY_MISMATCH_CODE,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockReader {
        stat: Mutex<Result<CodeIdentityCacheKey, String>>,
        identity: Mutex<Result<ObservedCodeIdentity, String>>,
        read_calls: AtomicUsize,
    }

    impl MockReader {
        fn new(
            path: &str,
            mtime_nanos: u128,
            size: u64,
            identity: Result<ObservedCodeIdentity, String>,
        ) -> Arc<Self> {
            Arc::new(Self {
                stat: Mutex::new(Ok(CodeIdentityCacheKey {
                    path: PathBuf::from(path),
                    mtime_nanos,
                    size,
                })),
                identity: Mutex::new(identity),
                read_calls: AtomicUsize::new(0),
            })
        }

        fn calls(&self) -> usize {
            self.read_calls.load(Ordering::SeqCst)
        }
    }

    impl CodeIdentityReader for Arc<MockReader> {
        fn stat_file(&self, _path: &Path) -> Result<CodeIdentityCacheKey, String> {
            self.stat.lock().unwrap().clone()
        }

        fn read_identity(
            &self,
            _canonical_path: &Path,
            _pid: Option<i64>,
        ) -> Result<ObservedCodeIdentity, String> {
            self.read_calls.fetch_add(1, Ordering::SeqCst);
            self.identity.lock().unwrap().clone()
        }
    }

    fn sample_identity(team: &str, signing: &str, cdhash: &str) -> ObservedCodeIdentity {
        ObservedCodeIdentity {
            team_id: Some(team.to_owned()),
            signing_id: Some(signing.to_owned()),
            cdhash: Some(cdhash.to_owned()),
        }
    }

    #[test]
    fn caches_by_path_mtime_and_size_within_60s_ttl_and_clamps_longer_ttl() {
        let reader = MockReader::new(
            "/Applications/Editor.app/Contents/MacOS/Editor",
            1_000,
            4096,
            Ok(sample_identity(
                "TEAM123456",
                "com.example.editor",
                "0123456789abcdef0123456789abcdef01234567",
            )),
        );
        // Requesting 120s must clamp strictly to <= 60s.
        let verifier =
            CachedCodeIdentityVerifier::new(Arc::clone(&reader), Duration::from_secs(120));
        assert_eq!(verifier.ttl(), MAX_CODE_IDENTITY_CACHE_TTL);

        let t0 = Instant::now();
        let path = Path::new("/Applications/Editor.app/Contents/MacOS/Editor");

        let first = verifier.inspect_executable_at(path, Some(100), t0).unwrap();
        assert_eq!(reader.calls(), 1);
        assert_eq!(first.team_id.as_deref(), Some("TEAM123456"));

        // Cache hit within 60 s TTL does not re-read.
        let second = verifier
            .inspect_executable_at(path, Some(100), t0 + Duration::from_secs(59))
            .unwrap();
        assert_eq!(reader.calls(), 1);
        assert_eq!(second, first);

        // At 60 s boundary, entry expires and re-reads.
        let _ = verifier
            .inspect_executable_at(path, Some(100), t0 + Duration::from_secs(60))
            .unwrap();
        assert_eq!(reader.calls(), 2);

        // Changing mtime invalidates cache immediately.
        reader.stat.lock().unwrap().as_mut().unwrap().mtime_nanos = 2_000;
        let _ = verifier
            .inspect_executable_at(path, Some(100), t0 + Duration::from_secs(61))
            .unwrap();
        assert_eq!(reader.calls(), 3);

        // Changing file size invalidates cache immediately.
        reader.stat.lock().unwrap().as_mut().unwrap().size = 8192;
        let _ = verifier
            .inspect_executable_at(path, Some(100), t0 + Duration::from_secs(62))
            .unwrap();
        assert_eq!(reader.calls(), 4);
    }

    #[test]
    fn fails_closed_on_mismatch_or_unreadable_signature_and_never_caches_errors() {
        let reader = MockReader::new(
            "/Applications/Editor.app/Contents/MacOS/Editor",
            1_000,
            4096,
            Err("signature invalid".into()),
        );
        let verifier =
            CachedCodeIdentityVerifier::new(Arc::clone(&reader), MAX_CODE_IDENTITY_CACHE_TTL);
        let path = Path::new("/Applications/Editor.app/Contents/MacOS/Editor");
        let spec = SigningIdentitySpec {
            team_id: Some("TEAM123456".into()),
            signing_id: Some("com.example.editor".into()),
            cdhash: Some("0123456789abcdef0123456789abcdef01234567".into()),
        }
        .normalized()
        .unwrap();

        // Unreadable signature fails closed and is NOT cached.
        let refusal = verify_signing_identity(
            &spec,
            AppGrantTier::Allowable,
            Some(path),
            Some(77),
            Some(&verifier),
        )
        .unwrap_err();
        assert_eq!(refusal.code, APP_IDENTITY_MISMATCH_CODE);
        assert!(!refusal.effect_started);
        assert_eq!(verifier.cached_len(), 0);
        assert_eq!(reader.calls(), 1);

        // Replaced with wrong Team ID -> fails closed with app_identity_mismatch.
        *reader.identity.lock().unwrap() = Ok(sample_identity(
            "EVIL999999",
            "com.example.editor",
            "0123456789abcdef0123456789abcdef01234567",
        ));
        let refusal = verify_signing_identity(
            &spec,
            AppGrantTier::Allowable,
            Some(path),
            Some(77),
            Some(&verifier),
        )
        .unwrap_err();
        assert_eq!(refusal.code, APP_IDENTITY_MISMATCH_CODE);
        assert!(!refusal.effect_started);
        assert_eq!(reader.calls(), 2);

        // Updated binary (new mtime) with valid signature passes.
        reader.stat.lock().unwrap().as_mut().unwrap().mtime_nanos = 9_999;
        *reader.identity.lock().unwrap() = Ok(sample_identity(
            "TEAM123456",
            "com.example.editor",
            "0123456789ABCDEF0123456789ABCDEF01234567",
        ));
        assert!(verify_signing_identity(
            &spec,
            AppGrantTier::Allowable,
            Some(path),
            Some(77),
            Some(&verifier),
        )
        .is_ok());
        assert_eq!(reader.calls(), 3);
    }

    #[test]
    fn hex_encoder_formats_lowercase_cdhash_bytes() {
        assert_eq!(encode_hex_lower(&[0x00, 0xab, 0xcd, 0xef]), "00abcdef");
    }
}
