// SPDX-License-Identifier: Apache-2.0
#![allow(unsafe_code)]

//! Phase 8-6-L1: sync the per-app `AppleLanguages` preference with the in-app
//! language setting so AppKit standard dialogs (open/save/overwrite panels)
//! follow the app language as closely as the OS allows.
//!
//! Scope guarantees:
//! - Only the main bundle's own preferences domain is touched
//!   (`CFPreferences` application ID = bundle identifier), and only the single
//!   `AppleLanguages` key. The global/system language is never modified.
//! - A write happens only when the current value's first entry differs from the
//!   desired language (or no value exists), so steady state is write-free.
//! - Fallback preservation (Phase 8-6-L1-R1): a write moves the desired language
//!   to the front and keeps every other existing entry (de-duplicated), e.g.
//!   `["en","ja","fr"]` + ja -> `["ja","en","fr"]`. Any unreadable, non-string,
//!   empty, or over-large existing value aborts the write entirely so a valid
//!   existing setting is never silently destroyed.
//! - Every failure falls back to "system language" behaviour: the caller ignores
//!   the outcome and the app keeps working. Nothing here can fail a save.
//! - No new dependency: the small CoreFoundation C surface is declared directly
//!   (the framework is already linked for gpui). All CF objects follow the
//!   Create/Copy (+1) / CFRelease rule; each object is released exactly once.

use crate::settings::Language;

/// Outcome of a bundle-language synchronization attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BundleLanguageSync {
    Changed,
    Unchanged,
    /// Existing value was anomalous (non-array, over-large, non-string,
    /// unreadable or empty entries): the sync aborted WITHOUT writing so the
    /// existing setting is preserved intact. Distinct from `Unchanged`, which
    /// means the value was read successfully and already matches (L1R1-01).
    Aborted,
    /// Main bundle has no identifier (e.g. bare dev executable): nothing written.
    NoBundleId,
    /// Platform/framework failure: caller falls back to system language.
    Failed,
}

/// The `AppleLanguages` entry representing an in-app language.
pub(crate) fn apple_languages_value(language: Language) -> &'static str {
    match language {
        Language::Japanese => "ja",
        Language::English => "en",
    }
}

/// Pure decision: must the preference be written?
/// `current` is the existing `AppleLanguages` array (None = unset or not an
/// array). A non-array existing value is left untouched by the caller, so this
/// helper is only consulted for array/absent values: keep when the first entry
/// already matches the desired language.
pub(crate) fn apple_languages_needs_write(current: Option<&[String]>, desired: &str) -> bool {
    match current {
        None => true,
        Some([first, ..]) => first != desired,
        Some([]) => true,
    }
}

/// Pure merge for a write (Phase 8-6-L1-R1): desired language first, then every
/// existing entry except exact duplicates of the desired language or of an
/// already-kept entry. Region-qualified tags (e.g. `en-US`) are distinct entries
/// and are preserved in their original relative order.
pub(crate) fn apple_languages_merged(current: &[String], desired: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(current.len() + 1);
    out.push(desired.to_string());
    for entry in current {
        // L1R1-02: the merged array never exceeds the entry cap; surplus
        // trailing fallbacks (beyond practical language lists) are dropped
        // only at the cap boundary.
        if out.len() >= APPLE_LANGUAGES_MAX_ENTRIES as usize {
            break;
        }
        if entry != desired && !out.contains(entry) {
            out.push(entry.clone());
        }
    }
    out
}

/// Upper bound on the byte length of a single existing language entry; longer
/// entries abort the sync without writing (L1R1-03 applies to both the fast
/// pointer path and the bounded-copy fallback).
pub(crate) const APPLE_LANGUAGES_MAX_ENTRY_BYTES: usize = 256;

/// Upper bound on existing `AppleLanguages` entries we are willing to preserve;
/// larger arrays abort the sync without writing.
pub(crate) const APPLE_LANGUAGES_MAX_ENTRIES: isize = 64;

#[cfg(target_os = "macos")]
mod macos {
    use super::{
        APPLE_LANGUAGES_MAX_ENTRIES, APPLE_LANGUAGES_MAX_ENTRY_BYTES, BundleLanguageSync,
        apple_languages_merged, apple_languages_needs_write, apple_languages_value,
    };
    use crate::settings::Language;
    use std::ffi::{CString, c_char, c_void};

    const KEY: &std::ffi::CStr = c"AppleLanguages";
    const ENCODING_UTF8: u32 = 0x0800_0100; // kCFStringEncodingUTF8

    type CfRef = *const c_void;

    #[allow(non_camel_case_types)]
    unsafe extern "C" {
        fn CFBundleGetMainBundle() -> CfRef;
        fn CFBundleGetInfoDictionary(bundle: CfRef) -> CfRef;
        fn CFDictionaryGetValue(dict: CfRef, key: CfRef) -> CfRef;
        fn CFRetain(cf: CfRef) -> CfRef;
        fn CFPreferencesCopyAppValue(key: CfRef, application_id: CfRef) -> *mut c_void;
        fn CFPreferencesSetAppValue(key: CfRef, value: CfRef, application_id: CfRef);
        fn CFPreferencesAppSynchronize(application_id: CfRef) -> u8;
        fn CFStringCreateWithCString(
            alloc: CfRef,
            c_string: *const c_char,
            encoding: u32,
        ) -> *mut c_void;
        fn CFStringGetCStringPtr(string: CfRef, encoding: u32) -> *const c_char;
        fn CFStringGetCString(
            string: CfRef,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFArrayCreate(
            alloc: CfRef,
            values: *const CfRef,
            num_values: isize,
            callbacks: *const c_void,
        ) -> *mut c_void;
        fn CFArrayGetCount(array: CfRef) -> isize;
        fn CFArrayGetValueAtIndex(array: CfRef, index: isize) -> CfRef;
        fn CFGetTypeID(cf: CfRef) -> usize;
        fn CFStringGetTypeID() -> usize;
        fn CFArrayGetTypeID() -> usize;
        fn CFRelease(cf: CfRef);
        static kCFTypeArrayCallBacks: c_void;
    }

    /// Reads a CFString as an owned String. Fast path via `CFStringGetCStringPtr`;
    /// a NULL result there does NOT mean the string is absent (it only means no
    /// internal UTF-8 buffer exists), so we fall back to the bounded copying API
    /// `CFStringGetCString` (Phase 8-6-L1-R1). Returns None when the value is not
    /// a CFString, cannot be represented in UTF-8 within the bounded buffer, or
    /// is empty; callers must then abort the write (never silently drop entries).
    fn string_value(cf: CfRef) -> Option<String> {
        if cf.is_null() || unsafe { CFGetTypeID(cf) } != unsafe { CFStringGetTypeID() } {
            return None;
        }
        // SAFETY: cf is a live CFString owned by the caller for this call.
        let ptr = unsafe { CFStringGetCStringPtr(cf, ENCODING_UTF8) };
        if !ptr.is_null() {
            // SAFETY: ptr is a NUL-terminated C string valid while cf is alive.
            let bytes = unsafe { std::ffi::CStr::from_ptr(ptr) }.to_bytes();
            // L1R1-03: the fast path is subject to the same entry-size cap as
            // the bounded-copy fallback; over-long entries abort the sync.
            if bytes.is_empty() || bytes.len() > APPLE_LANGUAGES_MAX_ENTRY_BYTES {
                return None;
            }
            return Some(String::from_utf8_lossy(bytes).into_owned());
        }
        // Bounded fallback copy (512 bytes incl. NUL is far beyond any language tag).
        let mut buffer = [0_u8; 512];
        // SAFETY: cf is a live CFString; buffer is writable for its full length.
        let ok = unsafe {
            CFStringGetCString(
                cf,
                buffer.as_mut_ptr().cast::<c_char>(),
                buffer.len() as isize,
                ENCODING_UTF8,
            )
        };
        if ok == 0 {
            return None;
        }
        // SAFETY: on success the copy API NUL-terminates within the buffer.
        let bytes =
            unsafe { std::ffi::CStr::from_ptr(buffer.as_ptr().cast::<c_char>()) }.to_bytes();
        if bytes.is_empty() || bytes.len() > APPLE_LANGUAGES_MAX_ENTRY_BYTES {
            None
        } else {
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
    }

    /// Synchronizes `AppleLanguages` in the main bundle's preferences domain.
    pub(crate) fn sync(language: Language) -> BundleLanguageSync {
        let desired = apple_languages_value(language);
        // SAFETY: CFBundleGetMainBundle returns a borrowed singleton (never NULL
        // in a macOS app process); Copy rule applies to the identifier below.
        let bundle = unsafe { CFBundleGetMainBundle() };
        if bundle.is_null() {
            return BundleLanguageSync::Failed;
        }
        // The bundle identifier is read from the main bundle's Info dictionary
        // (CFBundleCopyBundleIdentifier has no linkable symbol on this SDK).
        // SAFETY: bundle is the live main bundle; the dictionary is borrowed.
        let info = unsafe { CFBundleGetInfoDictionary(bundle) };
        if info.is_null() {
            return BundleLanguageSync::Failed;
        }
        // SAFETY: static NUL-terminated key string.
        let id_key = unsafe {
            CFStringCreateWithCString(
                std::ptr::null(),
                c"CFBundleIdentifier".as_ptr(),
                ENCODING_UTF8,
            )
        };
        if id_key.is_null() {
            return BundleLanguageSync::Failed;
        }
        // SAFETY: info/id_key are live CF objects for this call; the value is
        // borrowed (unretained) from the dictionary.
        let borrowed_id = unsafe { CFDictionaryGetValue(info, id_key as CfRef) };
        // SAFETY: id_key is +1 from Create; released exactly once here.
        unsafe { CFRelease(id_key as CfRef) };
        if borrowed_id.is_null() {
            return BundleLanguageSync::NoBundleId;
        }
        // SAFETY: borrowed_id is a live CFString inside the info dictionary;
        // retain it (+1) so it stays alive for the sync below.
        let bundle_id = unsafe { CFRetain(borrowed_id) };
        let result = sync_with_bundle_id(bundle_id, desired);
        // SAFETY: bundle_id holds our CFRetain (+1); released exactly once.
        unsafe { CFRelease(bundle_id) };
        result
    }

    fn sync_with_bundle_id(bundle_id: CfRef, desired: &str) -> BundleLanguageSync {
        // SAFETY: KEY is a static NUL-terminated C string.
        let key =
            unsafe { CFStringCreateWithCString(std::ptr::null(), KEY.as_ptr(), ENCODING_UTF8) };
        if key.is_null() {
            return BundleLanguageSync::Failed;
        }
        let outcome = sync_inner(key as CfRef, bundle_id, desired);
        // SAFETY: key came from Create (+1); released exactly once here.
        unsafe { CFRelease(key as CfRef) };
        outcome
    }

    fn sync_inner(key: CfRef, bundle_id: CfRef, desired: &str) -> BundleLanguageSync {
        // SAFETY: key/bundle_id are live CFString objects owned by the caller.
        let current = unsafe { CFPreferencesCopyAppValue(key, bundle_id) };
        // Existing entries, fully and strictly read. Any anomaly (non-array,
        // over-large, non-string/unreadable/empty entry) aborts WITHOUT writing:
        // a valid existing setting must never be silently destroyed (L1-R1).
        let mut existing: Vec<String> = Vec::new();
        let mut abort = false;
        let mut present = false;
        if !current.is_null() {
            present = true;
            // SAFETY: current is +1 from CopyAppValue; released exactly once below.
            let is_array =
                unsafe { CFGetTypeID(current as CfRef) } == unsafe { CFArrayGetTypeID() };
            if !is_array {
                abort = true;
            } else {
                // SAFETY: current is a live CFArray.
                let count = unsafe { CFArrayGetCount(current as CfRef) };
                if !(0..=APPLE_LANGUAGES_MAX_ENTRIES).contains(&count) {
                    abort = true;
                } else {
                    for i in 0..count {
                        // SAFETY: index is within the array count just read.
                        let item = unsafe { CFArrayGetValueAtIndex(current as CfRef, i) };
                        match string_value(item) {
                            Some(s) => existing.push(s),
                            None => {
                                abort = true;
                                break;
                            }
                        }
                    }
                }
            }
            // SAFETY: current is released exactly once on every path past this point.
            unsafe { CFRelease(current as CfRef) };
        }
        if abort {
            // L1R1-01: anomaly-abort is distinct from a successful no-change.
            return BundleLanguageSync::Aborted;
        }
        let current_slice = if present {
            Some(existing.as_slice())
        } else {
            None
        };
        if !apple_languages_needs_write(current_slice, desired) {
            return BundleLanguageSync::Unchanged;
        }
        // Fallback-preserving merge: desired first, all other entries kept.
        let merged = apple_languages_merged(&existing, desired);
        // Build one CFString per merged entry (+1 each), then one CFArray.
        let mut cf_strings: Vec<CfRef> = Vec::with_capacity(merged.len());
        for entry in &merged {
            let c = match CString::new(entry.as_str()) {
                Ok(c) => c,
                Err(_) => {
                    for s in &cf_strings {
                        // SAFETY: each held string is +1 from Create, released once.
                        unsafe { CFRelease(*s) };
                    }
                    return BundleLanguageSync::Failed;
                }
            };
            // SAFETY: c is NUL-terminated and alive for this call.
            let cf =
                unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), ENCODING_UTF8) };
            if cf.is_null() {
                for s in &cf_strings {
                    // SAFETY: each held string is +1 from Create, released once.
                    unsafe { CFRelease(*s) };
                }
                return BundleLanguageSync::Failed;
            }
            cf_strings.push(cf as CfRef);
        }
        // SAFETY: cf_strings points to live CFStrings; callbacks are the standard
        // kCFTypeArrayCallBacks for an immutable CFArray of CFTypeRefs.
        let array = unsafe {
            CFArrayCreate(
                std::ptr::null(),
                cf_strings.as_ptr(),
                cf_strings.len() as isize,
                &raw const kCFTypeArrayCallBacks,
            )
        };
        // The array retained every element; release our +1 references exactly once.
        for s in &cf_strings {
            // SAFETY: each string is +1 from Create; the array holds its own retain.
            unsafe { CFRelease(*s) };
        }
        if array.is_null() {
            return BundleLanguageSync::Failed;
        }
        // SAFETY: key/bundle_id/array are live for this call; SetAppValue retains
        // the value, so our +1 array reference is released right after.
        unsafe { CFPreferencesSetAppValue(key, array as CfRef, bundle_id) };
        // SAFETY: array is +1 from CFArrayCreate; released exactly once here.
        unsafe { CFRelease(array as CfRef) };
        // SAFETY: bundle_id is a live CFString.
        let synced = unsafe { CFPreferencesAppSynchronize(bundle_id) };
        if synced != 0 {
            BundleLanguageSync::Changed
        } else {
            BundleLanguageSync::Failed
        }
    }
}

/// Synchronizes the bundle `AppleLanguages` preference with the in-app language.
/// Never panics and never affects save safety: any failure is reported as an
/// outcome the caller may ignore (system-language fallback).
pub(crate) fn sync_bundle_apple_languages(language: Language) -> BundleLanguageSync {
    #[cfg(target_os = "macos")]
    {
        macos::sync(language)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = language;
        BundleLanguageSync::Failed
    }
}

#[cfg(test)]
mod tests {
    use super::{apple_languages_merged, apple_languages_needs_write, apple_languages_value};
    use crate::settings::Language;

    #[test]
    fn l1_values_map_both_languages() {
        assert_eq!(apple_languages_value(Language::Japanese), "ja");
        assert_eq!(apple_languages_value(Language::English), "en");
    }

    #[test]
    fn l1_needs_write_decision_matrix() {
        // Absent value -> write.
        assert!(apple_languages_needs_write(None, "ja"));
        // Empty array -> write.
        assert!(apple_languages_needs_write(Some(&[]), "ja"));
        // First entry already desired -> keep (including multi-entry fallbacks).
        assert!(!apple_languages_needs_write(
            Some(&["ja".to_string()]),
            "ja"
        ));
        assert!(!apple_languages_needs_write(
            Some(&["en".to_string(), "ja".to_string()]),
            "en"
        ));
        // Mismatch (incl. region-qualified tags from the OS) -> write canonical.
        assert!(apple_languages_needs_write(
            Some(&["en-US".to_string()]),
            "ja"
        ));
        assert!(apple_languages_needs_write(Some(&["ja".to_string()]), "en"));
    }

    #[test]
    fn l1r1_merged_preserves_fallbacks_in_order() {
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // Task example: ["en","ja","fr"] + ja -> ["ja","en","fr"]
        assert_eq!(
            apple_languages_merged(&v(&["en", "ja", "fr"]), "ja"),
            v(&["ja", "en", "fr"])
        );
        // Empty existing -> just the desired language.
        assert_eq!(apple_languages_merged(&v(&[]), "en"), v(&["en"]));
        // Region-qualified tags are distinct entries, preserved after the front.
        assert_eq!(
            apple_languages_merged(&v(&["en-US", "ja"]), "en"),
            v(&["en", "en-US", "ja"])
        );
        // Exact duplicates collapse; relative order of the rest is kept.
        assert_eq!(
            apple_languages_merged(&v(&["en", "en", "fr", "fr"]), "ja"),
            v(&["ja", "en", "fr"])
        );
        // Desired already present mid-array: moved to front, others preserved.
        assert_eq!(
            apple_languages_merged(&v(&["fr", "en", "ja"]), "ja"),
            v(&["ja", "fr", "en"])
        );
    }

    #[test]
    fn l1r1_merged_never_exceeds_entry_cap() {
        // L1R1-02: 70 existing fallbacks + a new desired language stays <= cap,
        // with the desired language first and order otherwise preserved.
        let current: Vec<String> = (0..70).map(|i| format!("x{i}")).collect();
        let merged = apple_languages_merged(&current, "ja");
        assert_eq!(merged.len(), super::APPLE_LANGUAGES_MAX_ENTRIES as usize);
        assert_eq!(merged[0], "ja");
        assert_eq!(merged[1], "x0");
        assert_eq!(merged[63], "x62");
    }
}
