// SPDX-License-Identifier: Apache-2.0

//! Phase 8-5-2: OS credential store abstraction (`CredentialStore`), macOS Keychain backend,
//! `SecretString` with `ZeroizeOnDrop` and `[REDACTED]` formatting, and fail-closed fallback.
//!
//! Security invariants (`phase-8-5-security.md` §4):
//! - Max secret length is strictly 1,024 B (fits within the 5 KiB credential+header coexistence
//!   reservation in `AiRuntime`).
//! - `SecretString` never leaks its contents via `Debug` or `Display`.
//! - No plaintext file fallback on any platform.
//! - Temporary `"Bearer "` assembly buffer is zeroized on drop immediately after building the
//!   sensitive `http::HeaderValue`.

use std::fmt;

use http::HeaderValue;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::ai_settings::validate_profile_id;

pub const AI_MAX_CREDENTIAL_SECRET_BYTES: usize = 1024;
/// The name of the entries in the Keychain and in the Credential Manager. Phase 10-3 changed it;
/// entries under the earlier name are neither read nor removed (the user enters the key again).
pub const AI_KEYCHAIN_SERVICE_DEFAULT: &str = "org.momijieditor.credentials";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CredentialError {
    EmptySecret,
    SecretTooLong { len: usize, max: usize },
    InvalidSecretCharacters,
    InvalidProfileId,
    Unavailable(String),
    BackendFailure(String),
}

impl fmt::Display for CredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySecret => write!(f, "credential secret must not be empty"),
            Self::SecretTooLong { len, max } => {
                write!(
                    f,
                    "credential secret length {len} exceeds maximum {max} bytes"
                )
            }
            Self::InvalidSecretCharacters => {
                write!(
                    f,
                    "credential secret contains disallowed control characters"
                )
            }
            Self::InvalidProfileId => write!(f, "invalid profile id for credential store"),
            Self::Unavailable(msg) => write!(f, "OS credential store unavailable: {msg}"),
            Self::BackendFailure(msg) => write!(f, "OS credential store operation failed: {msg}"),
        }
    }
}

impl std::error::Error for CredentialError {}

/// App-owned secret string that zeroizes on drop and always redacts `Debug` / `Display`.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct SecretString {
    inner: String,
}

impl SecretString {
    pub fn new(raw: String) -> Result<Self, CredentialError> {
        let mut raw = raw;
        if raw.is_empty() {
            raw.zeroize();
            return Err(CredentialError::EmptySecret);
        }
        if raw.len() > AI_MAX_CREDENTIAL_SECRET_BYTES {
            let len = raw.len();
            raw.zeroize();
            return Err(CredentialError::SecretTooLong {
                len,
                max: AI_MAX_CREDENTIAL_SECRET_BYTES,
            });
        }
        // Reject CR, LF, NUL, and non-visible ASCII control characters to prevent header injection.
        if raw.bytes().any(|b| b < 0x20 || b == 0x7F) {
            raw.zeroize();
            return Err(CredentialError::InvalidSecretCharacters);
        }
        Ok(Self { inner: raw })
    }

    pub fn expose_secret(&self) -> &str {
        &self.inner
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Zeroize, ZeroizeOnDrop)]
struct ZeroizingString(String);

/// Builds a sensitive `Authorization: Bearer <secret>` header value and immediately zeroizes
/// the temporary assembly buffer before returning.
pub fn build_bearer_header(secret: &SecretString) -> Result<HeaderValue, CredentialError> {
    let mut buf = ZeroizingString(String::with_capacity("Bearer ".len() + secret.len()));
    buf.0.push_str("Bearer ");
    buf.0.push_str(secret.expose_secret());
    let mut hv =
        HeaderValue::from_str(&buf.0).map_err(|_| CredentialError::InvalidSecretCharacters)?;
    hv.set_sensitive(true);
    drop(buf);
    Ok(hv)
}

/// Platform-neutral OS credential store trait (`phase-8-5-security.md` §4.1).
pub trait CredentialStore: Send + Sync {
    fn set_secret(&self, profile_id: &str, secret: &SecretString) -> Result<(), CredentialError>;
    fn get_secret(&self, profile_id: &str) -> Result<Option<SecretString>, CredentialError>;
    fn delete_secret(&self, profile_id: &str) -> Result<(), CredentialError>;
    fn has_secret(&self, profile_id: &str) -> Result<bool, CredentialError>;
}

fn keychain_account_name(profile_id: &str) -> Result<String, CredentialError> {
    validate_profile_id(profile_id).map_err(|_| CredentialError::InvalidProfileId)?;
    Ok(format!("profile:{profile_id}"))
}

/// Fail-closed credential store used when no OS keystore is available (no plaintext fallback).
#[derive(Clone, Debug, Default)]
pub struct UnavailableCredentialStore;

impl CredentialStore for UnavailableCredentialStore {
    fn set_secret(&self, _profile_id: &str, _secret: &SecretString) -> Result<(), CredentialError> {
        Err(CredentialError::Unavailable(
            "OS credential store not available on this platform".to_owned(),
        ))
    }

    fn get_secret(&self, _profile_id: &str) -> Result<Option<SecretString>, CredentialError> {
        Err(CredentialError::Unavailable(
            "OS credential store not available on this platform".to_owned(),
        ))
    }

    fn delete_secret(&self, _profile_id: &str) -> Result<(), CredentialError> {
        Err(CredentialError::Unavailable(
            "OS credential store not available on this platform".to_owned(),
        ))
    }

    fn has_secret(&self, _profile_id: &str) -> Result<bool, CredentialError> {
        Err(CredentialError::Unavailable(
            "OS credential store not available on this platform".to_owned(),
        ))
    }
}

/// macOS Keychain Services credential store (`kSecClassGenericPassword`, local-only default).
#[cfg(target_os = "macos")]
#[derive(Clone, Debug)]
pub struct MacOsKeychainStore {
    service_name: String,
}

#[cfg(target_os = "macos")]
impl Default for MacOsKeychainStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "macos")]
impl MacOsKeychainStore {
    pub fn new() -> Self {
        Self {
            service_name: AI_KEYCHAIN_SERVICE_DEFAULT.to_owned(),
        }
    }

    /// Creates a store bound to a specific service name (e.g. isolated test-only dummy service).
    pub fn with_service_name(service_name: impl Into<String>) -> Self {
        Self {
            service_name: service_name.into(),
        }
    }

    pub fn service_name(&self) -> &str {
        &self.service_name
    }
}

#[cfg(target_os = "macos")]
impl CredentialStore for MacOsKeychainStore {
    fn set_secret(&self, profile_id: &str, secret: &SecretString) -> Result<(), CredentialError> {
        let account = keychain_account_name(profile_id)?;
        security_framework::passwords::set_generic_password(
            &self.service_name,
            &account,
            secret.expose_secret().as_bytes(),
        )
        .map_err(|e| {
            CredentialError::BackendFailure(format!("Keychain set error (code {})", e.code()))
        })
    }

    fn get_secret(&self, profile_id: &str) -> Result<Option<SecretString>, CredentialError> {
        let account = keychain_account_name(profile_id)?;
        match security_framework::passwords::get_generic_password(&self.service_name, &account) {
            Ok(mut bytes) => {
                if bytes.len() > AI_MAX_CREDENTIAL_SECRET_BYTES {
                    let len = bytes.len();
                    bytes.zeroize();
                    return Err(CredentialError::SecretTooLong {
                        len,
                        max: AI_MAX_CREDENTIAL_SECRET_BYTES,
                    });
                }
                let s = match String::from_utf8(bytes) {
                    Ok(s) => s,
                    Err(e) => {
                        let mut bad = e.into_bytes();
                        bad.zeroize();
                        return Err(CredentialError::InvalidSecretCharacters);
                    }
                };
                Ok(Some(SecretString::new(s)?))
            }
            Err(e) if e.code() == -25300 /* errSecItemNotFound */ => Ok(None),
            Err(e) => Err(CredentialError::BackendFailure(format!(
                "Keychain get error (code {})",
                e.code()
            ))),
        }
    }

    fn delete_secret(&self, profile_id: &str) -> Result<(), CredentialError> {
        let account = keychain_account_name(profile_id)?;
        match security_framework::passwords::delete_generic_password(&self.service_name, &account) {
            Ok(()) => Ok(()),
            Err(e) if e.code() == -25300 /* errSecItemNotFound */ => Ok(()),
            Err(e) => Err(CredentialError::BackendFailure(format!(
                "Keychain delete error (code {})",
                e.code()
            ))),
        }
    }

    fn has_secret(&self, profile_id: &str) -> Result<bool, CredentialError> {
        Ok(self.get_secret(profile_id)?.is_some())
    }
}

#[cfg(windows)]
pub use windows_store::WindowsCredentialStore;

/// Phase 9-3: the Windows Credential Manager (generic credentials of the signed-in user).
///
/// Windows keeps them encrypted with the user's own key, so another user of the computer cannot
/// read them. They stay on this computer (`CRED_PERSIST_LOCAL_MACHINE`: no roaming). Like the
/// Keychain items they are named `<service>/profile:<profile id>`. Other programs of the same
/// user can read them; Windows offers no narrower protection for a program without a package.
#[cfg(windows)]
#[allow(unsafe_code)] // Windows calls only; each has its reason.
mod windows_store {
    use super::*;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::{ERROR_NO_SUCH_LOGON_SESSION, ERROR_NOT_FOUND, FILETIME, GetLastError},
        Security::Credentials::{
            CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree,
            CredReadW, CredWriteW,
        },
    };

    #[derive(Clone, Debug)]
    pub struct WindowsCredentialStore {
        service_name: String,
    }

    impl Default for WindowsCredentialStore {
        fn default() -> Self {
            Self::with_service_name(AI_KEYCHAIN_SERVICE_DEFAULT)
        }
    }

    /// Only the number is told: neither the name nor the secret.
    fn failure(what: &str, code: u32) -> CredentialError {
        if code == ERROR_NO_SUCH_LOGON_SESSION {
            return CredentialError::Unavailable(format!(
                "Credential Manager needs an ordinary sign-in (code {code})"
            ));
        }
        CredentialError::BackendFailure(format!("Credential Manager {what} error (code {code})"))
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    /// What `CredReadW` returned: the secret in it is wiped before Windows frees it.
    struct Read(*mut CREDENTIALW);

    impl Read {
        fn blob(&mut self) -> &mut [u8] {
            // SAFETY: `CredReadW` succeeded, so the pointer is a valid credential that this value
            // owns until `CredFree`; the blob has the size it names (it can be null when empty).
            unsafe {
                let c = &*self.0;
                if c.CredentialBlob.is_null() {
                    &mut []
                } else {
                    std::slice::from_raw_parts_mut(c.CredentialBlob, c.CredentialBlobSize as usize)
                }
            }
        }
    }

    impl Drop for Read {
        fn drop(&mut self) {
            self.blob().zeroize();
            // SAFETY: the pointer came from `CredReadW` and is freed once.
            unsafe { CredFree(self.0.cast()) };
        }
    }

    impl WindowsCredentialStore {
        /// Creates a store with its own service name (tests use an isolated one).
        pub fn with_service_name(service_name: impl Into<String>) -> Self {
            Self {
                service_name: service_name.into(),
            }
        }

        fn target(&self, profile_id: &str) -> Result<Vec<u16>, CredentialError> {
            let account = keychain_account_name(profile_id)?;
            Ok(wide(&format!("{}/{account}", self.service_name)))
        }

        fn read(&self, profile_id: &str) -> Result<Option<Read>, CredentialError> {
            let target = self.target(profile_id)?;
            let mut found: *mut CREDENTIALW = null_mut();
            // SAFETY: `target` ends with NUL and `found` receives the credential.
            if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut found) } != 0 {
                return Ok(Some(Read(found)));
            }
            // SAFETY: no arguments.
            match unsafe { GetLastError() } {
                ERROR_NOT_FOUND => Ok(None),
                code => Err(failure("get", code)),
            }
        }
    }

    impl CredentialStore for WindowsCredentialStore {
        fn set_secret(
            &self,
            profile_id: &str,
            secret: &SecretString,
        ) -> Result<(), CredentialError> {
            let mut target = self.target(profile_id)?;
            let mut user = wide(&keychain_account_name(profile_id)?);
            let bytes = secret.expose_secret().as_bytes();
            let credential = CREDENTIALW {
                Flags: 0,
                Type: CRED_TYPE_GENERIC,
                TargetName: target.as_mut_ptr(),
                Comment: null_mut(),
                LastWritten: FILETIME {
                    dwLowDateTime: 0,
                    dwHighDateTime: 0,
                },
                CredentialBlobSize: bytes.len() as u32,
                // Windows only reads it; the field has no const pointer.
                CredentialBlob: bytes.as_ptr().cast_mut(),
                Persist: CRED_PERSIST_LOCAL_MACHINE,
                AttributeCount: 0,
                Attributes: null_mut(),
                TargetAlias: null::<u16>().cast_mut(),
                UserName: user.as_mut_ptr(),
            };
            // SAFETY: every pointer is valid during the call; a credential of the same name is
            // replaced as a whole.
            if unsafe { CredWriteW(&credential, 0) } != 0 {
                return Ok(());
            }
            // SAFETY: no arguments.
            Err(failure("set", unsafe { GetLastError() }))
        }

        fn get_secret(&self, profile_id: &str) -> Result<Option<SecretString>, CredentialError> {
            let Some(mut found) = self.read(profile_id)? else {
                return Ok(None);
            };
            let blob = found.blob();
            if blob.len() > AI_MAX_CREDENTIAL_SECRET_BYTES {
                return Err(CredentialError::SecretTooLong {
                    len: blob.len(),
                    max: AI_MAX_CREDENTIAL_SECRET_BYTES,
                });
            }
            let text =
                std::str::from_utf8(blob).map_err(|_| CredentialError::InvalidSecretCharacters)?;
            Ok(Some(SecretString::new(text.to_owned())?))
        }

        fn delete_secret(&self, profile_id: &str) -> Result<(), CredentialError> {
            let target = self.target(profile_id)?;
            // SAFETY: `target` ends with NUL.
            if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } != 0 {
                return Ok(());
            }
            // SAFETY: no arguments.
            match unsafe { GetLastError() } {
                ERROR_NOT_FOUND => Ok(()),
                code => Err(failure("delete", code)),
            }
        }

        fn has_secret(&self, profile_id: &str) -> Result<bool, CredentialError> {
            Ok(self.read(profile_id)?.is_some())
        }
    }
}

/// Creates the default store of the system: the Keychain on macOS, the Credential Manager on
/// Windows, and one that refuses elsewhere.
pub fn default_credential_store() -> Box<dyn CredentialStore> {
    #[cfg(target_os = "macos")]
    {
        Box::new(MacOsKeychainStore::new())
    }
    #[cfg(windows)]
    {
        Box::new(WindowsCredentialStore::default())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Box::new(UnavailableCredentialStore)
    }
}

/// Phase 10-3: the real Keychain, with made-up values under service names of the test alone:
/// `cargo test -p momiji-app --features native -- --ignored macos_keychain`.
#[cfg(all(test, target_os = "macos"))]
mod macos_keychain_tests {
    use super::*;

    /// Removes what the test stored, also when it fails.
    struct Own(MacOsKeychainStore);
    impl Drop for Own {
        fn drop(&mut self) {
            for id in ["one", "two"] {
                let _ = self.0.delete_secret(id);
            }
        }
    }

    fn own(name: &str) -> Own {
        let service = format!("momiji-editor.test.{name}.{}", std::process::id());
        Own(MacOsKeychainStore::with_service_name(service))
    }

    fn stored(own: &Own, id: &str) -> Option<String> {
        let found = own.0.get_secret(id).unwrap();
        found.map(|s| s.expose_secret().to_owned())
    }

    #[test]
    #[ignore = "writes made-up entries to the real Keychain"]
    fn macos_keychain_keeps_profiles_and_service_names_apart() {
        let (earlier, now) = (own("earlier"), own("now"));
        let secret = |text: &str| SecretString::new(text.to_owned()).unwrap();
        earlier
            .0
            .set_secret("one", &secret("synthetic-old"))
            .unwrap();
        // A key stored under another service name is not taken over.
        assert_eq!(stored(&now, "one"), None);
        now.0.set_secret("one", &secret("synthetic-1")).unwrap();
        now.0.set_secret("two", &secret("合成の値 2")).unwrap();
        now.0.set_secret("one", &secret("short")).unwrap();
        assert_eq!(stored(&now, "one").as_deref(), Some("short"));
        assert_eq!(stored(&now, "two").as_deref(), Some("合成の値 2"));
        now.0.delete_secret("one").unwrap();
        now.0.delete_secret("one").unwrap(); // Nothing left to delete is no error.
        assert_eq!(stored(&now, "one"), None);
        assert!(now.0.has_secret("two").unwrap());
        // And it is not removed or changed either.
        assert_eq!(stored(&earlier, "one").as_deref(), Some("synthetic-old"));
    }
}

/// Phase 9-3: the real Credential Manager, under a service name of the test alone. Windows has no
/// credentials for a network logon (SSH), so these run in the user's own session:
/// `momiji_app-*.exe --ignored windows_credential`.
#[cfg(all(test, windows))]
mod windows_credential_tests {
    use super::*;

    /// Removes what the test stored, also when it fails.
    struct Own(WindowsCredentialStore, &'static [&'static str]);
    impl Drop for Own {
        fn drop(&mut self) {
            for id in self.1 {
                let _ = self.0.delete_secret(id);
            }
        }
    }

    fn own(name: &str, ids: &'static [&'static str]) -> Own {
        let service = format!("momiji-editor.test.{name}.{}", std::process::id());
        Own(WindowsCredentialStore::with_service_name(service), ids)
    }

    fn secret(text: &str) -> SecretString {
        SecretString::new(text.to_owned()).unwrap()
    }

    fn stored(own: &Own, id: &str) -> Option<String> {
        own.0
            .get_secret(id)
            .unwrap()
            .map(|s| s.expose_secret().to_owned())
    }

    #[test]
    #[ignore = "needs an ordinary Windows sign-in"]
    fn windows_credential_set_replace_delete_by_profile() {
        let s = own("round", &["one", "two"]);
        assert_eq!(stored(&s, "one"), None);
        assert!(!s.0.has_secret("one").unwrap());
        s.0.set_secret("one", &secret("synthetic-value-1")).unwrap();
        s.0.set_secret("two", &secret("合成の値 2")).unwrap();
        assert_eq!(stored(&s, "one").as_deref(), Some("synthetic-value-1"));
        assert_eq!(stored(&s, "two").as_deref(), Some("合成の値 2"));
        s.0.set_secret("one", &secret("short")).unwrap();
        assert_eq!(stored(&s, "one").as_deref(), Some("short"));
        s.0.delete_secret("one").unwrap();
        s.0.delete_secret("one").unwrap(); // Nothing left to delete is no error.
        assert_eq!(stored(&s, "one"), None);
        assert!(s.0.has_secret("two").unwrap());
        // Another service name sees none of it.
        assert_eq!(stored(&own("other", &[]), "two"), None);
    }

    #[test]
    #[ignore = "needs an ordinary Windows sign-in"]
    fn windows_credential_limits_and_bad_values() {
        let s = own("limit", &["one"]);
        let longest = "x".repeat(AI_MAX_CREDENTIAL_SECRET_BYTES);
        s.0.set_secret("one", &secret(&longest)).unwrap();
        assert_eq!(stored(&s, "one"), Some(longest));
        for id in ["", "a/b", "a\0b"] {
            assert_eq!(
                s.0.set_secret(id, &secret("x")),
                Err(CredentialError::InvalidProfileId)
            );
            assert!(s.0.get_secret(id).is_err() && s.0.delete_secret(id).is_err());
        }
    }

    /// Every call that fails says so with a number only.
    #[test]
    fn windows_credential_failure_is_told_without_the_value() {
        let s = WindowsCredentialStore::with_service_name("n".repeat(40_000));
        let error = s
            .set_secret("one", &secret("synthetic-value-1"))
            .unwrap_err();
        let text = format!("{error} {error:?}");
        assert!(text.contains("code"), "{text}");
        assert!(!text.contains("synthetic") && !text.contains("nnnn"));
        assert!(s.get_secret("one").is_err());
    }
}

/// Deterministic in-memory credential store for tests & `gui-test` harnesses only.
/// Tracks exact `get_secret` call counts so tests can assert 0 Keychain accesses when AI is OFF
/// or when initial pre-send re-verification fails.
#[cfg(any(test, feature = "gui-test"))]
pub mod test_store {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    pub struct InMemoryCredentialStore {
        entries: Mutex<BTreeMap<String, SecretString>>,
        get_calls: AtomicUsize,
        set_calls: AtomicUsize,
        delete_calls: AtomicUsize,
    }

    impl InMemoryCredentialStore {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn get_call_count(&self) -> usize {
            self.get_calls.load(Ordering::SeqCst)
        }

        pub fn set_call_count(&self) -> usize {
            self.set_calls.load(Ordering::SeqCst)
        }

        pub fn delete_call_count(&self) -> usize {
            self.delete_calls.load(Ordering::SeqCst)
        }
    }

    impl CredentialStore for InMemoryCredentialStore {
        fn set_secret(
            &self,
            profile_id: &str,
            secret: &SecretString,
        ) -> Result<(), CredentialError> {
            self.set_calls.fetch_add(1, Ordering::SeqCst);
            let account = keychain_account_name(profile_id)?;
            let cloned = SecretString::new(secret.expose_secret().to_owned())?;
            let mut guard = self
                .entries
                .lock()
                .map_err(|_| CredentialError::BackendFailure("lock poisoned".to_owned()))?;
            guard.insert(account, cloned);
            Ok(())
        }

        fn get_secret(&self, profile_id: &str) -> Result<Option<SecretString>, CredentialError> {
            self.get_calls.fetch_add(1, Ordering::SeqCst);
            let account = keychain_account_name(profile_id)?;
            let guard = self
                .entries
                .lock()
                .map_err(|_| CredentialError::BackendFailure("lock poisoned".to_owned()))?;
            match guard.get(&account) {
                Some(s) => Ok(Some(SecretString::new(s.expose_secret().to_owned())?)),
                None => Ok(None),
            }
        }

        fn delete_secret(&self, profile_id: &str) -> Result<(), CredentialError> {
            self.delete_calls.fetch_add(1, Ordering::SeqCst);
            let account = keychain_account_name(profile_id)?;
            let mut guard = self
                .entries
                .lock()
                .map_err(|_| CredentialError::BackendFailure("lock poisoned".to_owned()))?;
            guard.remove(&account);
            Ok(())
        }

        fn has_secret(&self, profile_id: &str) -> Result<bool, CredentialError> {
            let account = keychain_account_name(profile_id)?;
            let guard = self
                .entries
                .lock()
                .map_err(|_| CredentialError::BackendFailure("lock poisoned".to_owned()))?;
            Ok(guard.contains_key(&account))
        }
    }
}
