//! Lossless source-byte provenance, explicit encoding conversion, and local save operations.

mod codec;
pub mod external_watch;
mod file;
pub mod folder_compare;
mod jis0212_table;
pub mod kept_ledger;
pub mod large_compare;
pub mod large_file;
pub mod local_time;
pub mod mount;
pub mod os_meta;
pub mod outline_meta;
#[cfg(target_os = "macos")]
#[cfg(not(windows))]
pub mod received;
#[cfg(windows)]
#[path = "received_windows.rs"]
pub mod received;
pub mod recovery;
pub mod sha256;
pub mod sync;

/// Peak resident set size of this process in bytes (monotonic high-water mark).
///
/// On macOS this reads `getrusage(RUSAGE_SELF).ru_maxrss` (reported in bytes), which is a
/// high-water mark: reading it at checkpoints never misses a transient peak and needs no
/// sampling thread. Returns 0 where unavailable.
pub fn process_peak_rss_bytes() -> u64 {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: getrusage initializes the struct on success.
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
        if rc == 0 {
            // SAFETY: getrusage returned successfully.
            let usage = unsafe { usage.assume_init() };
            return u64::try_from(usage.ru_maxrss).unwrap_or(0);
        }
        0
    }
    #[cfg(windows)]
    {
        // The peak working set is the nearest value; it is not the same measure as on macOS.
        use windows_sys::Win32::System::{ProcessStatus as ps, Threading::GetCurrentProcess};
        let mut counters = ps::PROCESS_MEMORY_COUNTERS::default();
        // SAFETY: the pseudo handle needs no closing; `counters` is writable for its size.
        let ok = unsafe {
            ps::GetProcessMemoryInfo(
                GetCurrentProcess(),
                &mut counters,
                std::mem::size_of_val(&counters) as u32,
            )
        };
        if ok != 0 {
            counters.PeakWorkingSetSize as u64
        } else {
            0
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        0
    }
}

pub use codec::{
    CodecError, DecodedCapacityBreakdown, DecodedText, Detection, DetectionReason, Encoding,
    FixedByteSource, LineEnding, LineEndings, OriginalBytes, SaveByteSource, SaveStreamError,
    SnapshotSaveSource, TextEdit, TrackedText, boundary_entry_size_bytes, check_encodable, detect,
    detect_with_preference, encode, max_boundary_table_bytes, preferred_legacy_japanese,
    set_preferred_legacy_japanese, validate_representable, worst_case_decoded_utf8_bytes,
};
pub use external_watch::{
    DEFAULT_HASH_THRESHOLD_BYTES, ExternalChangeKind, ExternalConflictAction,
    ExternalConflictPolicy, ExternalFileWatcher, FileFingerprint, SelfSaveExpectation,
};
pub use file::{
    Conflict, DirEntryKind, DirEntryMeta, DiskLook, DiskStamp, FileError, KEPT_TEMPORARIES_MAX,
    KeptKind, LoadedFile, OwnedPrintPdf, PRINT_MANIFEST_FILENAME, PRINT_TEMP_PREFIX,
    PrintTempError, SafeDir, SafeDirTempFile, SafeReadError, SafeWriteError, SaveError, SaveStage,
    SaveSteps, cleanup_stale_print_pdfs, interrupted_save_name, leftover_saves,
    prepare_secure_print_dir, read_interrupted_save, read_regular_file_limited,
    read_safe_relative_asset, remove_interrupted_save_name, remove_print_pdf_safely, save_as_new,
    save_as_new_with_encoding, save_as_new_with_encoding_and_mount_probe,
    save_as_new_with_expected_mount_and_probe, save_as_new_with_expected_mount_and_steps,
    save_as_new_with_expected_mount_and_stream_steps, save_as_overwrite_with_approved_and_steps,
    save_as_overwrite_with_approved_and_stream_steps, take_kept_temporaries,
    write_secure_print_pdf, write_secure_print_pdf_at, write_secure_print_pdf_at_with_before_save,
};
pub use large_file::{
    DEFAULT_INDEX_STRIDE_BYTES, DEFAULT_MAX_CACHED_WINDOWS, DEFAULT_MAX_EDITABLE_BYTES,
    DEFAULT_MAX_LINE_SEGMENT_BYTES, DEFAULT_MAX_SEARCH_MATCHES, DEFAULT_MAX_SEARCH_MEMORY_BYTES,
    DEFAULT_VIEWPORT_WINDOW_BYTES, FileIdentity, IndexCheckpoint, IndexProgress, LargeFileError,
    LargeFileLimits, LargeFileOpenMode, LargeFileView, LargeSearchMatch, LargeSearchOptions,
    LargeSearchResult, LineSegment, LogTailFollower, SearchCompleteness, SparseLineIndex,
    TailEvent, ViewportSlice, decode_file_streaming, search_large_file,
};
pub use mount::{
    MAX_MOUNT_FS_TYPE_BYTES, MAX_MOUNT_POINT_BYTES, MAX_MOUNT_SOURCE_BYTES, MountChangeReason,
    MountIdentity, MountKind, MountProbe, NetworkProtocol, OsMountProbe, classify_fs_type,
    is_network_uncertainty_error, is_under_any, known_network_mount, network_location_error,
    network_mount_points_under, probe_mount, refuse_known_network, sanitize_mount_source,
    verify_mount_unchanged, verify_mount_unchanged_with, verify_verified_mount_with,
};
pub use recovery::{
    AutosaveMeta, DEFAULT_MAX_BACKUP_GENERATIONS, DEFAULT_MAX_BACKUP_TOTAL_BYTES,
    DEFAULT_MAX_RECOVERY_GENERATIONS_PER_DOC, DraftSource, DraftTicket, InstanceLock,
    RecoveryCandidate, RecoveryCandidateStatus, RecoveryError, RecoveryStage, RecoveryStore,
    RestoredDiffTab, RestoredDiffTabStatus, RestoredFolderCompareTab, RestoredFolderTabStatus,
    RestoredSession, RestoredTab, RestoredTabStatus, SessionDiffSide, SessionDiffTab,
    SessionFolderCompareTab, SessionState, SessionStore, SessionTab, WindowRect, clamp_window_rect,
};
pub use sha256::{Sha256, encode_hex, sha256_bytes, sha256_file_streaming, sha256_hex};

pub use sync::{
    ConflictScanOutcome, DocumentResolution, MAX_CONFLICT_CANDIDATES, MAX_CONFLICT_SCAN_ENTRIES,
    MAX_SYNC_PATH_BYTES, MAX_SYNC_ROOTS, SyncDirIdentity, SyncDisplayState, SyncRoot,
    SyncRootError, SyncService, ValidatedSyncRoot, allocated_size_path, allocated_size_str,
    allocated_size_vec, allocation_upper_bound, allocation_upper_bound_vec, conflict_candidates,
    protected_overlap, resolve_document_membership, resolve_document_path,
    revalidate_root_identity, revalidate_sync_root, scan_conflict_candidates, validate_sync_root,
};
