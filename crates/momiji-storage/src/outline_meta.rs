// SPDX-License-Identifier: Apache-2.0

//! Safe persistence for outline sidecar metadata (`.outline.toml`), folder+Markdown
//! multi-file save coordination, and lossless portable single-file outline bundles (Phase 5 / 5-R1).
//!
//! All disk writes reuse `LoadedFile::open` / `LoadedFile::save` / `save_as_new_with_encoding`
//! and `SafeDir`, preserving existing symlink, external-change, and original-file contracts.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};

use crate::{
    Encoding, FileError, LoadedFile, SafeDir, SafeReadError, SaveError, save_as_new_with_encoding,
};

/// Maximum permitted `.outline.toml` sidecar size (1 MiB).
pub const MAX_OUTLINE_SIDECAR_BYTES: u64 = 1024 * 1024;
/// Current sidecar format version.
pub const OUTLINE_META_VERSION: u32 = 1;

const PORTABLE_BEGIN: &str = "\n<!-- momiji-outline-meta:v1\n";
const PORTABLE_END: &str = "-->";

/// Serializable outline sidecar metadata stored alongside a document.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutlineSidecarMeta {
    pub version: u32,
    pub parse_mode: String,
    pub view_mode: String,
    pub selected_node_id: Option<String>,
    pub collapsed_node_ids: Vec<String>,
    pub linked_documents: Vec<String>,
    pub source_revision_hint: u64,
    /// Verified `(old_id_hex, current_id_hex)` rename aliases persisted across restarts (B-R2-01).
    /// Optional for full backward compatibility with existing `.outline.toml` files.
    pub node_id_aliases: Vec<(String, String)>,
    /// Tombstoned node IDs deleted from the document so reused titles never hijack old links (B-R2-01).
    pub deleted_node_ids: Vec<String>,
}

impl Default for OutlineSidecarMeta {
    fn default() -> Self {
        Self {
            version: OUTLINE_META_VERSION,
            parse_mode: "auto".to_owned(),
            view_mode: "text".to_owned(),
            selected_node_id: None,
            collapsed_node_ids: Vec::new(),
            linked_documents: Vec::new(),
            source_revision_hint: 0,
            node_id_aliases: Vec::new(),
            deleted_node_ids: Vec::new(),
        }
    }
}

/// Baseline handle for `.outline.toml` captured at document open/load time (B-P5-02).
///
/// Retaining this handle across edits ensures `save_outline_sidecar_checked` verifies
/// against the originally observed disk state rather than silently reopening and
/// clobbering external changes, same-size rewrites, replacements, deletions, or late
/// creations.
#[derive(Clone)]
pub enum OutlineSidecarHandle {
    Missing(PathBuf),
    Existing(Box<LoadedFile>),
}

impl fmt::Debug for OutlineSidecarHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(path) => f.debug_tuple("Missing").field(path).finish(),
            Self::Existing(loaded) => f.debug_tuple("Existing").field(&loaded.path()).finish(),
        }
    }
}

impl OutlineSidecarHandle {
    pub fn path(&self) -> &Path {
        match self {
            Self::Missing(p) => p.as_path(),
            Self::Existing(l) => l.path(),
        }
    }

    pub fn existed_on_load(&self) -> bool {
        matches!(self, Self::Existing(_))
    }
}

/// Non-fatal outcome when loading optional `.outline.toml` sidecar metadata.
/// A missing, corrupted, or refused sidecar MUST NEVER prevent opening or editing the body.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OutlineSidecarLoadResult {
    Loaded(OutlineSidecarMeta),
    Missing,
    Corrupted(String),
    Refused(String),
}

/// Errors returned by outline metadata persistence or portable bundle validation.
#[derive(Debug)]
pub enum OutlineMetaError {
    InvalidPath(String),
    CorruptedMetadata(String),
    UnsupportedVersion(u32),
    OpenExisting(FileError),
    Save(SaveError),
}

impl fmt::Display for OutlineMetaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(msg) => write!(f, "invalid outline path reference: {msg}"),
            Self::CorruptedMetadata(msg) => write!(f, "corrupted outline metadata: {msg}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported outline metadata version: {v}"),
            Self::OpenExisting(e) => write!(f, "failed to inspect existing outline metadata: {e}"),
            Self::Save(e) => write!(f, "failed to save outline metadata: {e}"),
        }
    }
}

impl std::error::Error for OutlineMetaError {}

/// Explicit outcome of saving a document body together with its `.outline.toml` sidecar.
/// Never conflates single-file atomic rename with cross-file atomicity.
#[derive(Debug)]
pub enum MultiFileSaveOutcome {
    BothSaved,
    BodySavedMetaFailed { meta_error: OutlineMetaError },
    BodyFailed { body_error: SaveError },
}

/// Computes the sidecar path `<doc_path>.outline.toml` in the same parent directory.
pub fn sidecar_path_for(doc_path: &Path) -> Result<PathBuf, OutlineMetaError> {
    let file_name = doc_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            OutlineMetaError::InvalidPath("document path has no valid file name".into())
        })?;
    let parent = doc_path.parent().ok_or_else(|| {
        OutlineMetaError::InvalidPath("document path has no parent directory".into())
    })?;
    Ok(parent.join(format!("{file_name}.outline.toml")))
}

/// Validates a relative linked-document path: rejects empty paths, absolute paths,
/// parent traversal (`..`), and NUL bytes.
pub fn validate_relative_doc_ref(rel: &str) -> Result<(), OutlineMetaError> {
    if rel.is_empty() || rel.contains('\0') {
        return Err(OutlineMetaError::InvalidPath(
            "empty or NUL path reference".into(),
        ));
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err(OutlineMetaError::InvalidPath(format!(
            "absolute path not allowed: {rel}"
        )));
    }
    for comp in p.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(OutlineMetaError::InvalidPath(format!(
                    "parent/root traversal not allowed: {rel}"
                )));
            }
        }
    }
    Ok(())
}

fn validate_hex_node_id(s: &str) -> Result<(), OutlineMetaError> {
    if s.len() != 16 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(OutlineMetaError::CorruptedMetadata(format!(
            "invalid 16-hex outline node id: '{s}'"
        )));
    }
    Ok(())
}

/// Validates node ID alias pairs: strict 16-hex format, no self-loops, no duplicate keys,
/// and no cycles (B-R2-01).
pub fn validate_node_id_aliases(aliases: &[(String, String)]) -> Result<(), OutlineMetaError> {
    let mut map: HashMap<&str, &str> = HashMap::with_capacity(aliases.len());
    for (old, new) in aliases {
        validate_hex_node_id(old)?;
        validate_hex_node_id(new)?;
        if old == new {
            return Err(OutlineMetaError::CorruptedMetadata(format!(
                "self-referential node_id_alias: '{old}'"
            )));
        }
        if map.insert(old.as_str(), new.as_str()).is_some() {
            return Err(OutlineMetaError::CorruptedMetadata(format!(
                "duplicate node_id_alias source: '{old}'"
            )));
        }
    }
    // Cycle detection across alias chains
    for &start in map.keys() {
        let mut seen = HashSet::new();
        let mut cur = start;
        while let Some(&next) = map.get(cur) {
            if !seen.insert(cur) {
                return Err(OutlineMetaError::CorruptedMetadata(format!(
                    "cyclic node_id_alias detected involving '{start}'"
                )));
            }
            cur = next;
        }
    }
    Ok(())
}

/// Serializes [`OutlineSidecarMeta`] to a minimal, deterministic TOML subset.
pub fn serialize_outline_meta(meta: &OutlineSidecarMeta) -> Result<String, OutlineMetaError> {
    for rel in &meta.linked_documents {
        validate_relative_doc_ref(rel)?;
    }
    validate_node_id_aliases(&meta.node_id_aliases)?;
    for del in &meta.deleted_node_ids {
        validate_hex_node_id(del)?;
    }
    let mut out = String::new();
    out.push_str(&format!("version = {}\n", meta.version));
    out.push_str(&format!(
        "parse_mode = \"{}\"\n",
        escape_toml(&meta.parse_mode)
    ));
    out.push_str(&format!(
        "view_mode = \"{}\"\n",
        escape_toml(&meta.view_mode)
    ));
    out.push_str(&format!(
        "source_revision_hint = {}\n",
        meta.source_revision_hint
    ));
    if let Some(ref sel) = meta.selected_node_id {
        out.push_str(&format!("selected_node_id = \"{}\"\n", escape_toml(sel)));
    }
    out.push_str("collapsed_node_ids = [");
    for (i, id) in meta.collapsed_node_ids.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push('"');
        out.push_str(&escape_toml(id));
        out.push('"');
    }
    out.push_str("]\n");
    out.push_str("linked_documents = [");
    for (i, rel) in meta.linked_documents.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push('"');
        out.push_str(&escape_toml(rel));
        out.push('"');
    }
    out.push_str("]\n");
    if !meta.node_id_aliases.is_empty() {
        let mut sorted = meta.node_id_aliases.clone();
        sorted.sort();
        out.push_str("node_id_aliases = [");
        for (i, (old, new)) in sorted.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push('"');
            out.push_str(old);
            out.push(':');
            out.push_str(new);
            out.push('"');
        }
        out.push_str("]\n");
    }
    if !meta.deleted_node_ids.is_empty() {
        let mut sorted = meta.deleted_node_ids.clone();
        sorted.sort();
        sorted.dedup();
        out.push_str("deleted_node_ids = [");
        for (i, id) in sorted.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push('"');
            out.push_str(id);
            out.push('"');
        }
        out.push_str("]\n");
    }
    Ok(out)
}

/// Parses [`OutlineSidecarMeta`] from TOML text, rejecting unsupported versions or unsafe paths.
pub fn parse_outline_meta(text: &str) -> Result<OutlineSidecarMeta, OutlineMetaError> {
    let (meta, _) = parse_outline_meta_internal(text)?;
    Ok(meta)
}

fn parse_outline_meta_internal(
    text: &str,
) -> Result<(OutlineSidecarMeta, Option<usize>), OutlineMetaError> {
    let mut meta = OutlineSidecarMeta::default();
    let mut saw_version = false;
    let mut body_bytes: Option<usize> = None;

    for (line_no, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            return Err(OutlineMetaError::CorruptedMetadata(format!(
                "line {}: missing '='",
                line_no + 1
            )));
        };
        let key = key.trim();
        let val = val.trim();
        match key {
            "version" => {
                let v: u32 = val.parse().map_err(|_| {
                    OutlineMetaError::CorruptedMetadata(format!(
                        "line {}: invalid version",
                        line_no + 1
                    ))
                })?;
                if v != OUTLINE_META_VERSION {
                    return Err(OutlineMetaError::UnsupportedVersion(v));
                }
                meta.version = v;
                saw_version = true;
            }
            "body_bytes" => {
                let n: usize = val.parse().map_err(|_| {
                    OutlineMetaError::CorruptedMetadata(format!(
                        "line {}: invalid body_bytes",
                        line_no + 1
                    ))
                })?;
                body_bytes = Some(n);
            }
            "parse_mode" => meta.parse_mode = unquote_toml_string(val, line_no + 1)?,
            "view_mode" => meta.view_mode = unquote_toml_string(val, line_no + 1)?,
            "selected_node_id" => {
                let s = unquote_toml_string(val, line_no + 1)?;
                meta.selected_node_id = if s.is_empty() { None } else { Some(s) };
            }
            "source_revision_hint" => {
                meta.source_revision_hint = val.parse().map_err(|_| {
                    OutlineMetaError::CorruptedMetadata(format!(
                        "line {}: invalid source_revision_hint",
                        line_no + 1
                    ))
                })?;
            }
            "collapsed_node_ids" => {
                meta.collapsed_node_ids = parse_toml_string_array(val, line_no + 1)?;
            }
            "linked_documents" => {
                let list = parse_toml_string_array(val, line_no + 1)?;
                for rel in &list {
                    validate_relative_doc_ref(rel)?;
                }
                meta.linked_documents = list;
            }
            "node_id_aliases" => {
                let raw_list = parse_toml_string_array(val, line_no + 1)?;
                let mut pairs = Vec::with_capacity(raw_list.len());
                for item in raw_list {
                    let Some((old, new)) = item.split_once(':') else {
                        return Err(OutlineMetaError::CorruptedMetadata(format!(
                            "line {}: invalid node_id_alias entry '{item}' (expected old:new)",
                            line_no + 1
                        )));
                    };
                    pairs.push((old.to_owned(), new.to_owned()));
                }
                validate_node_id_aliases(&pairs)?;
                meta.node_id_aliases = pairs;
            }
            "deleted_node_ids" => {
                let list = parse_toml_string_array(val, line_no + 1)?;
                for id in &list {
                    validate_hex_node_id(id)?;
                }
                meta.deleted_node_ids = list;
            }
            _ => {}
        }
    }

    if !saw_version {
        return Err(OutlineMetaError::CorruptedMetadata(
            "missing required 'version' field".into(),
        ));
    }
    Ok((meta, body_bytes))
}

/// Safely loads the optional `.outline.toml` sidecar for `doc_path` via `SafeDir` and
/// returns a baseline [`OutlineSidecarHandle`] for subsequent external-change-checked saves.
pub fn load_outline_sidecar_with_handle(
    doc_path: &Path,
) -> (OutlineSidecarLoadResult, Option<OutlineSidecarHandle>) {
    // Phase 8-6-NAS-FREEZE: no I/O on a path under a known network mount.
    if crate::mount::known_network_mount(doc_path).is_some() {
        return (
            OutlineSidecarLoadResult::Refused("network location (not supported)".to_owned()),
            None,
        );
    }
    let sidecar = match sidecar_path_for(doc_path) {
        Ok(p) => p,
        Err(e) => return (OutlineSidecarLoadResult::Refused(e.to_string()), None),
    };
    let Some(parent) = sidecar.parent() else {
        return (OutlineSidecarLoadResult::Missing, None);
    };
    let Some(name) = sidecar.file_name() else {
        return (OutlineSidecarLoadResult::Missing, None);
    };
    let dir = match SafeDir::open_root(parent) {
        Ok(d) => d,
        Err(e) => return (OutlineSidecarLoadResult::Refused(e.to_string()), None),
    };
    match dir.read_file_limited(name, MAX_OUTLINE_SIDECAR_BYTES) {
        Ok((bytes, _)) => {
            // Capture the LoadedFile baseline immediately at load time (B-P5-02).
            let handle = match LoadedFile::open(&sidecar, Some(Encoding::Utf8)) {
                Ok(loaded) => Some(OutlineSidecarHandle::Existing(Box::new(loaded))),
                Err(e) => return (OutlineSidecarLoadResult::Refused(e.to_string()), None),
            };
            let result = match String::from_utf8(bytes) {
                Ok(text) => match parse_outline_meta(&text) {
                    Ok(meta) => OutlineSidecarLoadResult::Loaded(meta),
                    Err(e) => OutlineSidecarLoadResult::Corrupted(e.to_string()),
                },
                Err(e) => OutlineSidecarLoadResult::Corrupted(format!("non-UTF-8 sidecar: {e}")),
            };
            (result, handle)
        }
        Err(SafeReadError::Io(ref io_err)) if io_err.kind() == std::io::ErrorKind::NotFound => (
            OutlineSidecarLoadResult::Missing,
            Some(OutlineSidecarHandle::Missing(sidecar)),
        ),
        Err(SafeReadError::Symlink) => (
            OutlineSidecarLoadResult::Refused("refused symlink sidecar".into()),
            None,
        ),
        Err(SafeReadError::SpecialFile) => (
            OutlineSidecarLoadResult::Refused("refused special file sidecar".into()),
            None,
        ),
        Err(SafeReadError::TooLarge) => (
            OutlineSidecarLoadResult::Refused("sidecar exceeds 1 MiB safety limit".into()),
            None,
        ),
        Err(e) => (OutlineSidecarLoadResult::Refused(e.to_string()), None),
    }
}

/// Safely loads the optional `.outline.toml` sidecar for `doc_path`.
pub fn load_outline_sidecar(doc_path: &Path) -> OutlineSidecarLoadResult {
    load_outline_sidecar_with_handle(doc_path).0
}

/// Saves `.outline.toml` against a previously captured [`OutlineSidecarHandle`] baseline (B-P5-02).
///
/// - Never reopens an existing file to silently adopt external modifications as the new baseline.
/// - Detects external modification, same-size overwrite, replacement, deletion, symlink swap,
///   and late file creation at a previously missing path via `momiji-storage`.
/// - On success, advances `handle` to the newly committed baseline so subsequent saves work cleanly.
pub fn save_outline_sidecar_checked(
    handle: &mut OutlineSidecarHandle,
    meta: &OutlineSidecarMeta,
) -> Result<(), OutlineMetaError> {
    let serialized = serialize_outline_meta(meta)?;
    let bytes = serialized.as_bytes();
    match handle {
        OutlineSidecarHandle::Missing(path) => {
            let loaded = save_as_new_with_encoding(path.as_path(), bytes, Some(Encoding::Utf8))
                .map_err(OutlineMetaError::Save)?;
            *handle = OutlineSidecarHandle::Existing(Box::new(loaded));
            Ok(())
        }
        OutlineSidecarHandle::Existing(loaded) => {
            loaded.save(bytes).map_err(OutlineMetaError::Save)
        }
    }
}

/// Explicit reload of a sidecar baseline **before** presenting an overwrite confirmation
/// dialog to the user (B-P5-R1-01).
///
/// The caller MUST retain this prepared handle and pass the exact same handle to
/// [`save_outline_sidecar_checked`] after user confirmation — never refresh again after
/// approval, so any external change, same-size rewrite, replacement, deletion, late creation,
/// or symlink swap occurring while the confirmation dialog is open is deterministically rejected.
pub fn refresh_outline_sidecar_handle(
    doc_path: &Path,
) -> Result<OutlineSidecarHandle, OutlineMetaError> {
    let sidecar = sidecar_path_for(doc_path)?;
    match std::fs::symlink_metadata(&sidecar) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Ok(OutlineSidecarHandle::Missing(sidecar))
        }
        Ok(_) => {
            let loaded = LoadedFile::open(&sidecar, Some(Encoding::Utf8))
                .map_err(OutlineMetaError::OpenExisting)?;
            Ok(OutlineSidecarHandle::Existing(Box::new(loaded)))
        }
        Err(err) => Err(OutlineMetaError::OpenExisting(FileError::Io(err))),
    }
}

/// Resolves the safe [`OutlineSidecarHandle`] to use when saving a document at `doc_path`
/// (B-P5-R1-02).
///
/// If `existing` belongs to a different document path (e.g. after Save As from `A.md` to
/// `B.md`), the old handle is **never** reused for the new destination; instead a fresh
/// [`OutlineSidecarHandle::Missing`] baseline for `doc_path`'s own sidecar is returned so
/// any pre-existing or late-created sidecar at `B.md.outline.toml` is protected against
/// silent overwrite.
pub fn resolve_sidecar_handle_for_path(
    existing: Option<&OutlineSidecarHandle>,
    doc_path: &Path,
) -> Result<OutlineSidecarHandle, OutlineMetaError> {
    let expected_sidecar = sidecar_path_for(doc_path)?;
    match existing {
        Some(handle) if handle.path() == expected_sidecar.as_path() => Ok(handle.clone()),
        _ => Ok(OutlineSidecarHandle::Missing(expected_sidecar)),
    }
}

/// Convenience helper for one-shot sidecar creation/save (used by tests or explicit overwrite
/// after user confirmation). Production GUI uses [`load_outline_sidecar_with_handle`] +
/// [`save_outline_sidecar_checked`] to preserve open-time baselines.
pub fn save_outline_sidecar(
    doc_path: &Path,
    meta: &OutlineSidecarMeta,
) -> Result<(), OutlineMetaError> {
    let mut handle = refresh_outline_sidecar_handle(doc_path)?;
    save_outline_sidecar_checked(&mut handle, meta)
}

/// Two-stage save for a document body and its `.outline.toml` sidecar using the open-time
/// sidecar baseline handle (B-P5-02).
pub fn save_document_with_outline_sidecar_checked(
    body_file: &mut LoadedFile,
    body_bytes: &[u8],
    sidecar_handle: &mut OutlineSidecarHandle,
    meta: &OutlineSidecarMeta,
) -> MultiFileSaveOutcome {
    if let Err(body_error) = body_file.save(body_bytes) {
        return MultiFileSaveOutcome::BodyFailed { body_error };
    }
    match save_outline_sidecar_checked(sidecar_handle, meta) {
        Ok(()) => MultiFileSaveOutcome::BothSaved,
        Err(meta_error) => MultiFileSaveOutcome::BodySavedMetaFailed { meta_error },
    }
}

/// Two-stage save helper when no prior sidecar handle is supplied.
pub fn save_document_with_outline_sidecar(
    body_file: &mut LoadedFile,
    body_bytes: &[u8],
    meta: &OutlineSidecarMeta,
) -> MultiFileSaveOutcome {
    if let Err(body_error) = body_file.save(body_bytes) {
        return MultiFileSaveOutcome::BodyFailed { body_error };
    }
    let path = body_file.path().to_path_buf();
    match save_outline_sidecar(&path, meta) {
        Ok(()) => MultiFileSaveOutcome::BothSaved,
        Err(meta_error) => MultiFileSaveOutcome::BodySavedMetaFailed { meta_error },
    }
}

/// Exports a lossless UTF-8 portable single-file Markdown document with embedded validated
/// outline metadata (B-P5-02 / Phase 5-R2 §5.3).
///
/// ## Encoding, BOM, and Line-Ending Contract
/// - **Guaranteed lossless at the UTF-8 string level**: exact UTF-8 text content, LF/CRLF/CR/mixed
///   line endings, presence/absence of trailing newline, empty documents, emoji/combining
///   characters, and literal marker text inside `body` are verified via `body_bytes = body.len()`.
/// - **Not a raw-byte container for legacy encodings or BOM**: non-UTF-8 encodings (e.g. Shift_JIS,
///   EUC-JP, UTF-16LE/BE) and original BOM bytes are decoded to UTF-8 on open and are NOT preserved
///   as raw source bytes inside the single-file UTF-8 portable bundle. To preserve original file
///   encoding and BOM bytes verbatim, use normal document save alongside `.outline.toml` sidecar.
pub fn export_portable_outline(
    body: &str,
    meta: &OutlineSidecarMeta,
) -> Result<String, OutlineMetaError> {
    let toml = serialize_outline_meta(meta)?;
    let mut out = String::with_capacity(body.len() + toml.len() + 80);
    out.push_str(body);
    out.push_str(PORTABLE_BEGIN);
    out.push_str(&format!("body_bytes = {}\n", body.len()));
    out.push_str(&toml);
    out.push_str(PORTABLE_END);
    Ok(out)
}

/// Imports a portable single-file outline bundle with strict lossless verification (B-P5-02).
///
/// - If `PORTABLE_BEGIN` does not appear, returns `Ok((raw.to_owned(), None))` untouched.
/// - If `PORTABLE_BEGIN` appears, requires the file to end strictly with `PORTABLE_END` (`-->`),
///   parses the trailing metadata block, and verifies `body_bytes == body.len()`.
/// - Rejects truncated metadata, trailing content after `-->`, or byte-length mismatches with
///   `Err(OutlineMetaError::CorruptedMetadata(_))` so body content is never silently discarded.
pub fn import_portable_outline(
    raw: &str,
) -> Result<(String, Option<OutlineSidecarMeta>), OutlineMetaError> {
    let Some(start) = raw.rfind(PORTABLE_BEGIN) else {
        return Ok((raw.to_owned(), None));
    };
    if !raw.ends_with(PORTABLE_END) {
        return Err(OutlineMetaError::CorruptedMetadata(
            "portable outline metadata is truncated or has trailing content after end marker"
                .into(),
        ));
    }
    let meta_start = start + PORTABLE_BEGIN.len();
    let meta_end = raw.len() - PORTABLE_END.len();
    if meta_start > meta_end {
        return Err(OutlineMetaError::CorruptedMetadata(
            "malformed portable outline metadata bounds".into(),
        ));
    }
    let meta_str = &raw[meta_start..meta_end];
    let (meta, expected_body_bytes) = parse_outline_meta_internal(meta_str)?;
    let Some(expected_len) = expected_body_bytes else {
        return Err(OutlineMetaError::CorruptedMetadata(
            "missing required 'body_bytes' field in portable outline metadata".into(),
        ));
    };
    if expected_len != start {
        return Err(OutlineMetaError::CorruptedMetadata(format!(
            "portable outline body_bytes mismatch (expected {expected_len}, actual {start})"
        )));
    }
    Ok((raw[..start].to_owned(), Some(meta)))
}

fn escape_toml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn unquote_toml_string(val: &str, line_no: usize) -> Result<String, OutlineMetaError> {
    let Some(inner) = val.strip_prefix('"').and_then(|v| v.strip_suffix('"')) else {
        return Err(OutlineMetaError::CorruptedMetadata(format!(
            "line {line_no}: expected quoted string"
        )));
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                _ => {
                    return Err(OutlineMetaError::CorruptedMetadata(format!(
                        "line {line_no}: invalid escape sequence"
                    )));
                }
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

fn parse_toml_string_array(val: &str, line_no: usize) -> Result<Vec<String>, OutlineMetaError> {
    let Some(inner) = val.strip_prefix('[').and_then(|v| v.strip_suffix(']')) else {
        return Err(OutlineMetaError::CorruptedMetadata(format!(
            "line {line_no}: expected array"
        )));
    };
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in trimmed.chars() {
        if in_quotes {
            cur.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if ch == '"' {
            in_quotes = true;
            cur.push(ch);
        } else if ch == ',' {
            let item = cur.trim();
            if !item.is_empty() {
                out.push(unquote_toml_string(item, line_no)?);
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    if in_quotes {
        return Err(OutlineMetaError::CorruptedMetadata(format!(
            "line {line_no}: unterminated string in array"
        )));
    }
    let last = cur.trim();
    if !last.is_empty() {
        out.push(unquote_toml_string(last, line_no)?);
    }
    Ok(out)
}
