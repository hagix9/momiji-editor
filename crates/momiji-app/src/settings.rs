// SPDX-License-Identifier: Apache-2.0

use crate::CommandId;
use momiji_storage::{
    Conflict, Encoding, FileError, LoadedFile, SafeDir, SafeReadError, SaveError,
    save_as_new_with_encoding,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

pub const SETTINGS_SCHEMA_VERSION: u32 = 1;
const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;

/// Errors returned when safely loading or persisting user settings (B-FINAL-02 / B-R1-01).
#[derive(Debug)]
pub enum SettingsFileError {
    UnsupportedSchemaVersion(u32),
    Corrupted(String),
    UnserializableValue(String),
    UnsafePath(String),
    Open(FileError),
    Save(SaveError),
    Io(std::io::Error),
}

impl fmt::Display for SettingsFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchemaVersion(v) => {
                write!(
                    f,
                    "unsupported settings schema_version {v} (refused to overwrite)"
                )
            }
            Self::Corrupted(msg) => write!(f, "corrupted or unsupported settings file: {msg}"),
            Self::UnserializableValue(msg) => {
                write!(f, "cannot safely serialize settings value: {msg}")
            }
            Self::UnsafePath(msg) => write!(f, "unsafe settings path: {msg}"),
            Self::Open(e) => write!(f, "failed to open settings safely: {e}"),
            Self::Save(e) => write!(f, "failed to save settings safely: {e}"),
            Self::Io(e) => write!(f, "settings I/O error: {e}"),
        }
    }
}

impl std::error::Error for SettingsFileError {}

/// Baseline handle for user settings captured at load time, preventing silent overwrites
/// on external changes, symlink swaps, or concurrent instances (B-FINAL-02).
#[derive(Clone)]
pub enum SettingsFileHandle {
    Missing(PathBuf),
    Existing(Box<LoadedFile>),
}

impl fmt::Debug for SettingsFileHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(p) => f.debug_tuple("Missing").field(p).finish(),
            Self::Existing(l) => f.debug_tuple("Existing").field(&l.path()).finish(),
        }
    }
}

impl SettingsFileHandle {
    pub fn path(&self) -> &Path {
        match self {
            Self::Missing(p) => p.as_path(),
            Self::Existing(l) => l.path(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OperatingSystem {
    MacOs,
    Windows,
    Linux,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Language {
    Japanese,
    English,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Theme {
    System,
    Sakura,
    Light,
    Dark,
}

impl Theme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Sakura => "sakura",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MarkdownInitialMode {
    Text,
    #[default]
    Edit,
    Split,
    Preview,
}

impl MarkdownInitialMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Edit => "edit",
            Self::Split => "split",
            Self::Preview => "preview",
        }
    }
}

/// Phase 8-11-1: how the main toolbar is shown (`view.toolbar`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ToolbarStyle {
    /// Icons only (the default).
    #[default]
    Icons,
    /// Icons with their names.
    IconsText,
    /// No toolbar.
    Hidden,
}

impl ToolbarStyle {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Icons => "icons",
            Self::IconsText => "icons_text",
            Self::Hidden => "hidden",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "icons" => Some(Self::Icons),
            "icons_text" => Some(Self::IconsText),
            "hidden" => Some(Self::Hidden),
            _ => None,
        }
    }

    /// The next style in the settings screen's cycle.
    pub const fn next(self) -> Self {
        match self {
            Self::Icons => Self::IconsText,
            Self::IconsText => Self::Hidden,
            Self::Hidden => Self::Icons,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MarkdownPreviewTheme {
    System,
    #[default]
    Light,
    Dark,
}

impl MarkdownPreviewTheme {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompatibilityProfile {
    Momiji,
    Sakura,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompatibilityStatus {
    Inactive,
    Unmeasured,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Source {
    Momiji,
    OsStandard(OperatingSystem),
    User,
    FileType,
    Workspace,
    Document,
    View,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Effective<T> {
    pub value: T,
    pub source: Source,
}

/// Stores unknown keys and original values unchanged. A future file codec can
/// serialize the source layer rather than a flattened view of known settings.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettingsLayer {
    version: u32,
    entries: BTreeMap<String, String>,
    /// Tracks keys whose original TOML value was a quoted string so string-typed values
    /// like `"123"` or `"true"` are never silently coerced to integers/booleans on save (B-R1-01).
    quoted_keys: BTreeSet<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UnsupportedSettingsVersion(pub u32);

impl fmt::Display for UnsupportedSettingsVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unsupported settings schema version {}", self.0)
    }
}

impl std::error::Error for UnsupportedSettingsVersion {}

impl SettingsLayer {
    pub fn new(
        version: u32,
        entries: BTreeMap<String, String>,
    ) -> Result<Self, UnsupportedSettingsVersion> {
        if version != SETTINGS_SCHEMA_VERSION {
            return Err(UnsupportedSettingsVersion(version));
        }
        Ok(Self {
            version,
            entries,
            quoted_keys: BTreeSet::new(),
        })
    }

    pub fn version(&self) -> u32 {
        self.version
    }

    pub fn entries(&self) -> &BTreeMap<String, String> {
        &self.entries
    }

    pub fn entries_mut(&mut self) -> &mut BTreeMap<String, String> {
        &mut self.entries
    }

    /// Safely loads a `SettingsLayer` via a single atomic `LoadedFile::open_limited` snapshot,
    /// ensuring parsed bytes and the save-baseline [`SettingsFileHandle`] always originate from
    /// the exact same file descriptor and disk version (B-FINAL-02 / B-R1-01).
    ///
    /// - Refuses symlinks, special files, hardlinks, and oversized (> 1 MiB) files.
    /// - Rejects mid-read external modifications via `momiji-storage`'s `observe` verification.
    /// - Rejects unsupported future `schema_version` values and unsupported TOML constructs
    ///   without overwriting the file.
    /// - Preserves all unknown keys, values, and string-vs-scalar types verbatim.
    pub fn load_checked(
        path: &Path,
    ) -> Result<(Option<Self>, SettingsFileHandle), SettingsFileError> {
        let Some(parent) = path.parent() else {
            return Err(SettingsFileError::UnsafePath(
                "settings path has no parent directory".into(),
            ));
        };
        if path.file_name().is_none() {
            return Err(SettingsFileError::UnsafePath(
                "settings path has no file name".into(),
            ));
        }
        if !parent.exists() {
            return Ok((None, SettingsFileHandle::Missing(path.to_path_buf())));
        }
        let loaded = match LoadedFile::open_limited(path, Some(Encoding::Utf8), MAX_SETTINGS_BYTES)
        {
            Ok(loaded) => loaded,
            Err(FileError::Conflict(Conflict::MissingTarget)) => {
                return Ok((None, SettingsFileHandle::Missing(path.to_path_buf())));
            }
            Err(FileError::Conflict(Conflict::UnsafePath | Conflict::ParentChanged)) => {
                return Err(SettingsFileError::UnsafePath(
                    "refused symlink, special file, or unsafe settings parent directory".into(),
                ));
            }
            Err(FileError::TooLarge { .. }) => {
                return Err(SettingsFileError::Corrupted(
                    "settings file exceeds 1 MiB limit".into(),
                ));
            }
            Err(other) => return Err(SettingsFileError::Open(other)),
        };
        let bytes = loaded.decoded().original_bytes();
        let content = std::str::from_utf8(bytes)
            .map_err(|e| SettingsFileError::Corrupted(format!("non-UTF-8: {e}")))?;
        let layer = Self::parse_toml_subset(content)?;
        Ok((Some(layer), SettingsFileHandle::Existing(Box::new(loaded))))
    }

    /// Parses the strict flat TOML v1.0.0 subset supported by Momiji Editor settings (B-R2-02):
    /// - Supported: top-level `key = value` pairs with bare keys (`[A-Za-z0-9_-]+`) or single
    ///   quoted keys (`"..."` / `'...'`), booleans, strict decimal integers (no leading zeros),
    ///   strict decimal finite floats, basic strings with standard TOML escapes, literal strings,
    ///   blank lines, and `#` comments.
    /// - Explicitly rejected (preserving the original file byte-for-byte without overwriting):
    ///   duplicate keys, duplicate `schema_version`, dotted hierarchical keys (`a.b`, `"a".b`),
    ///   leading-zero numbers (`01`), malformed floats (`.5`, `1.`, `01.5`, `nan`, `inf`),
    ///   string concatenation (`"a" "b"`), invalid escapes, raw control characters/NUL,
    ///   tables (`[section]`), arrays (`[...]`), inline tables (`{...}`), multiline strings,
    ///   and datetimes.
    fn parse_toml_subset(content: &str) -> Result<Self, SettingsFileError> {
        let mut entries = BTreeMap::new();
        let mut quoted_keys = BTreeSet::new();
        let mut schema_version: Option<u32> = None;
        for (idx, line) in content.lines().enumerate() {
            let line_no = idx + 1;
            // TOML v1.0.0 forbids raw control characters (other than TAB 0x09) anywhere on a line.
            if let Some(ch) = line.chars().find(|&c| {
                let code = c as u32;
                (code < 0x20 && c != '\t') || code == 0x7F
            }) {
                return Err(SettingsFileError::Corrupted(format!(
                    "line {line_no}: disallowed control character U+{:04X}",
                    ch as u32
                )));
            }
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if trimmed.starts_with('[') {
                return Err(SettingsFileError::Corrupted(format!(
                    "line {line_no}: unsupported TOML table/array header"
                )));
            }
            let (key, raw_rhs) = split_toml_key_value(trimmed)
                .map_err(|msg| SettingsFileError::Corrupted(format!("line {line_no}: {msg}")))?;
            if key.is_empty() {
                return Err(SettingsFileError::Corrupted(format!(
                    "line {line_no}: empty key"
                )));
            }
            let raw_val = strip_toml_inline_comment(raw_rhs)
                .map_err(|msg| SettingsFileError::Corrupted(format!("line {line_no}: {msg}")))?;
            if raw_val.is_empty() {
                return Err(SettingsFileError::Corrupted(format!(
                    "line {line_no}: missing value"
                )));
            }
            if raw_val.starts_with("\"\"\"")
                || raw_val.starts_with("'''")
                || raw_val.starts_with('[')
                || raw_val.starts_with('{')
            {
                return Err(SettingsFileError::Corrupted(format!(
                    "line {line_no}: unsupported TOML value syntax"
                )));
            }
            if key == "schema_version" {
                if schema_version.is_some() {
                    return Err(SettingsFileError::Corrupted(format!(
                        "line {line_no}: duplicate schema_version"
                    )));
                }
                if !is_strict_toml_unsigned_int(raw_val) {
                    return Err(SettingsFileError::Corrupted(format!(
                        "line {line_no}: invalid schema_version '{raw_val}'"
                    )));
                }
                let parsed: u32 = raw_val.parse().map_err(|_| {
                    SettingsFileError::Corrupted(format!("line {line_no}: invalid schema_version"))
                })?;
                if parsed != SETTINGS_SCHEMA_VERSION {
                    return Err(SettingsFileError::UnsupportedSchemaVersion(parsed));
                }
                schema_version = Some(parsed);
                continue;
            }
            if entries.contains_key(&key) {
                return Err(SettingsFileError::Corrupted(format!(
                    "line {line_no}: duplicate key '{key}'"
                )));
            }
            let (val, was_quoted) = parse_toml_value(raw_val)
                .map_err(|m| SettingsFileError::Corrupted(format!("line {line_no}: {m}")))?;
            if was_quoted {
                quoted_keys.insert(key.clone());
            } else {
                quoted_keys.remove(&key);
            }
            entries.insert(key, val);
        }
        Ok(Self {
            version: schema_version.unwrap_or(SETTINGS_SCHEMA_VERSION),
            entries,
            quoted_keys,
        })
    }

    /// Serializes this `SettingsLayer` as valid TOML, escaping newlines, tabs, quotes,
    /// backslashes, and Unicode cleanly. Refuses the entire save with
    /// [`SettingsFileError::UnserializableValue`] if any key/value contains NUL or
    /// disallowed control characters rather than silently dropping entries (B-R1-01).
    pub fn serialize_toml(&self) -> Result<String, SettingsFileError> {
        let mut out = format!("schema_version = {}\n", self.version);
        for (k, v) in &self.entries {
            if k.is_empty() {
                return Err(SettingsFileError::UnserializableValue(
                    "empty settings key".into(),
                ));
            }
            validate_serializable_text("key", k)?;
            validate_serializable_text("value", v)?;
            let key_repr = if k
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                k.clone()
            } else {
                format!("\"{}\"", escape_toml_string(k))
            };
            let val_repr = if !self.quoted_keys.contains(k) && is_valid_toml_scalar(v) {
                v.clone()
            } else {
                format!("\"{}\"", escape_toml_string(v))
            };
            out.push_str(&key_repr);
            out.push_str(" = ");
            out.push_str(&val_repr);
            out.push('\n');
        }
        Ok(out)
    }

    /// Atomically saves this `SettingsLayer` against `handle` using `momiji-storage`'s
    /// exclusive temp-file, symlink-safe, fsync + atomic-rename pipeline (B-FINAL-02 / B-R1-01).
    pub fn save_checked(&self, handle: &mut SettingsFileHandle) -> Result<(), SettingsFileError> {
        if self.version != SETTINGS_SCHEMA_VERSION {
            return Err(SettingsFileError::UnsupportedSchemaVersion(self.version));
        }
        let serialized = self.serialize_toml()?;
        let path = handle.path().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(SettingsFileError::Io)?;
            let _ = SafeDir::open_root(parent).map_err(|e| match e {
                SafeReadError::Symlink => SettingsFileError::UnsafePath(
                    "refused symlink in settings parent directory".into(),
                ),
                other => SettingsFileError::UnsafePath(other.to_string()),
            })?;
        }
        let bytes = serialized.as_bytes();
        match handle {
            SettingsFileHandle::Missing(p) => {
                let loaded = save_as_new_with_encoding(p.as_path(), bytes, Some(Encoding::Utf8))
                    .map_err(SettingsFileError::Save)?;
                *handle = SettingsFileHandle::Existing(Box::new(loaded));
                Ok(())
            }
            SettingsFileHandle::Existing(loaded) => {
                // Phase 10-4: every quit saves the settings. The same content in an untouched file
                // is not written again; that made the quit wait for a busy disk.
                if loaded.baseline_sha256() == momiji_storage::sha256_hex(bytes)
                    && loaded.verify_current().is_ok()
                {
                    return Ok(());
                }
                loaded.save(bytes).map_err(SettingsFileError::Save)
            }
        }
    }

    /// Convenience wrapper over [`Self::load_checked`] for callers that do not keep a handle.
    pub fn load_from_file(path: &Path) -> Result<Option<Self>, SettingsFileError> {
        Ok(Self::load_checked(path)?.0)
    }

    /// Convenience wrapper over [`Self::load_checked`] + [`Self::save_checked`].
    pub fn save_to_file(&self, path: &Path) -> Result<(), SettingsFileError> {
        let (_, mut handle) = Self::load_checked(path)?;
        self.save_checked(&mut handle)
    }
}

/// Formats a user-facing Japanese or English status notice for settings save failures,
/// explicitly distinguishing external content modification (`Conflict::FileChanged`) from
/// macOS/OS attribute or permission preservation failures (`Conflict::UnsupportedAttributes`)
/// and other conflicts or I/O errors without weakening any safety protection.
pub fn format_settings_save_error(err: &SettingsFileError, japanese: bool) -> String {
    let t = |ja: &'static str, en: &'static str| if japanese { ja } else { en };
    match err {
        SettingsFileError::Save(momiji_storage::SaveError::Conflict(
            momiji_storage::Conflict::FileChanged,
        )) => t(
            "設定ファイルが外部で変更されたため保存を中止しました",
            "Settings save aborted: file was modified externally",
        )
        .to_owned(),
        SettingsFileError::Save(momiji_storage::SaveError::Conflict(
            momiji_storage::Conflict::UnsupportedAttributes,
        )) => t(
            "設定ファイルの属性・権限（com.apple.provenance 等）を保全できないため保存を中止しました",
            "Settings save aborted: cannot preserve file attributes or permissions (e.g. com.apple.provenance)",
        )
        .to_owned(),
        SettingsFileError::Save(momiji_storage::SaveError::Conflict(conflict)) => format!(
            "{} ({conflict:?})",
            t(
                "設定ファイルの競合または安全でない状態を検知したため保存を中止しました",
                "Settings save aborted: conflict or unsafe file state detected",
            )
        ),
        SettingsFileError::UnsupportedSchemaVersion(v) => format!(
            "{} (v{v})",
            t(
                "上位バージョンの設定ファイルのため上書きを中止しました",
                "Settings save aborted: unsupported newer schema version",
            )
        ),
        other => format!(
            "{}: {other}",
            t("設定の保存に失敗しました", "Failed to save settings")
        ),
    }
}

fn validate_serializable_text(kind: &str, s: &str) -> Result<(), SettingsFileError> {
    for ch in s.chars() {
        let code = ch as u32;
        if ch == '\0' || (code < 0x20 && !matches!(ch, '\n' | '\r' | '\t')) || code == 0x7F {
            return Err(SettingsFileError::UnserializableValue(format!(
                "disallowed control character U+{code:04X} in settings {kind}"
            )));
        }
    }
    Ok(())
}

fn is_strict_toml_unsigned_int(v: &str) -> bool {
    let b = v.as_bytes();
    if b.is_empty() || !b.iter().all(|c| c.is_ascii_digit()) {
        return false;
    }
    if b.len() > 1 && b[0] == b'0' {
        return false;
    }
    true
}

fn is_strict_toml_int(v: &str) -> bool {
    let rest = v
        .strip_prefix('+')
        .or_else(|| v.strip_prefix('-'))
        .unwrap_or(v);
    is_strict_toml_unsigned_int(rest) && v.parse::<i64>().is_ok()
}

fn is_strict_toml_float(v: &str) -> bool {
    if !v.contains('.') && !v.contains('e') && !v.contains('E') {
        return false;
    }
    let rest = v
        .strip_prefix('+')
        .or_else(|| v.strip_prefix('-'))
        .unwrap_or(v);
    let (mantissa, exp_opt) = match rest.find(['e', 'E']) {
        Some(idx) => (&rest[..idx], Some(&rest[idx + 1..])),
        None => (rest, None),
    };
    let (int_part, frac_opt) = match mantissa.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (mantissa, None),
    };
    if !is_strict_toml_unsigned_int(int_part) {
        return false;
    }
    if let Some(frac) = frac_opt
        && (frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    if let Some(exp) = exp_opt {
        let exp_digits = exp
            .strip_prefix('+')
            .or_else(|| exp.strip_prefix('-'))
            .unwrap_or(exp);
        if exp_digits.is_empty() || !exp_digits.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    v.parse::<f64>().is_ok_and(|f| f.is_finite())
}

fn is_valid_toml_scalar(v: &str) -> bool {
    v == "true" || v == "false" || is_strict_toml_int(v) || is_strict_toml_float(v)
}

fn parse_toml_value(raw_val: &str) -> Result<(String, bool), &'static str> {
    let bytes = raw_val.as_bytes();
    if bytes.first() == Some(&b'"') {
        // Scan for the exact matching closing quote; reject trailing tokens or `"a" "b"` concat.
        let mut i = 1usize;
        let mut escaped = false;
        while i < bytes.len() {
            let b = bytes[i];
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                if i + 1 != bytes.len() {
                    return Err("unexpected characters after closing quote");
                }
                let decoded = unescape_toml_string(&raw_val[1..i])?;
                return Ok((decoded, true));
            }
            i += 1;
        }
        Err("unterminated basic string")
    } else if bytes.first() == Some(&b'\'') {
        let mut i = 1usize;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                if i + 1 != bytes.len() {
                    return Err("unexpected characters after closing literal quote");
                }
                return Ok((raw_val[1..i].to_owned(), true));
            }
            i += 1;
        }
        Err("unterminated literal string")
    } else if is_valid_toml_scalar(raw_val) {
        Ok((raw_val.to_owned(), false))
    } else {
        Err("invalid or unsupported bare TOML value")
    }
}

fn split_toml_key_value(line: &str) -> Result<(String, &str), &'static str> {
    let bytes = line.as_bytes();
    if bytes.first() == Some(&b'"') {
        let mut i = 1usize;
        let mut escaped = false;
        while i < bytes.len() {
            let b = bytes[i];
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                let raw_key = &line[1..i];
                let rest = line[i + 1..].trim_start();
                if rest.starts_with('.') {
                    return Err("unsupported dotted hierarchical key");
                }
                let rhs = rest.strip_prefix('=').ok_or("expected '=' after key")?;
                let key = unescape_toml_string(raw_key)?;
                return Ok((key, rhs.trim()));
            }
            i += 1;
        }
        Err("unterminated quoted key")
    } else if bytes.first() == Some(&b'\'') {
        let mut i = 1usize;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                let raw_key = &line[1..i];
                let rest = line[i + 1..].trim_start();
                if rest.starts_with('.') {
                    return Err("unsupported dotted hierarchical key");
                }
                let rhs = rest.strip_prefix('=').ok_or("expected '=' after key")?;
                return Ok((raw_key.to_owned(), rhs.trim()));
            }
            i += 1;
        }
        Err("unterminated literal quoted key")
    } else {
        let (k, v) = line.split_once('=').ok_or("missing '='")?;
        let key = k.trim();
        if key.is_empty() {
            return Err("empty key");
        }
        if key.contains('.') {
            return Err("unsupported dotted hierarchical key (quote single keys containing '.')");
        }
        if !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err("invalid bare key characters");
        }
        Ok((key.to_owned(), v.trim()))
    }
}

fn strip_toml_inline_comment(rhs: &str) -> Result<&str, &'static str> {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in rhs.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return Ok(rhs[..idx].trim_end()),
                _ => {}
            }
        }
    }
    if in_double || in_single {
        return Err("unterminated string literal");
    }
    Ok(rhs.trim_end())
}

fn escape_toml_string(s: &str) -> String {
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

fn unescape_toml_string(s: &str) -> Result<String, &'static str> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('b') => out.push('\u{0008}'),
                Some('f') => out.push('\u{000C}'),
                Some('u') => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if hex.len() != 4 {
                        return Err("incomplete \\uXXXX escape");
                    }
                    let code = u32::from_str_radix(&hex, 16)
                        .map_err(|_| "invalid hex in \\uXXXX escape")?;
                    let decoded =
                        char::from_u32(code).ok_or("invalid Unicode scalar in \\uXXXX")?;
                    out.push(decoded);
                }
                Some('U') => {
                    let hex: String = chars.by_ref().take(8).collect();
                    if hex.len() != 8 {
                        return Err("incomplete \\UXXXXXXXX escape");
                    }
                    let code = u32::from_str_radix(&hex, 16)
                        .map_err(|_| "invalid hex in \\UXXXXXXXX escape")?;
                    let decoded =
                        char::from_u32(code).ok_or("invalid Unicode scalar in \\UXXXXXXXX")?;
                    out.push(decoded);
                }
                _ => return Err("unsupported escape sequence in TOML string"),
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

/// Named slots enforce precedence independently of caller iteration order.
#[derive(Default)]
pub struct SettingsLayers<'a> {
    pub user: Option<&'a SettingsLayer>,
    pub file_type: Option<&'a SettingsLayer>,
    pub workspace: Option<&'a SettingsLayer>,
    pub document: Option<&'a SettingsLayer>,
    pub view: Option<&'a SettingsLayer>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Issue {
    UnknownKey,
    InvalidValue,
    PolicySetting,
    ReservedShortcut,
    ConflictingShortcut,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Diagnostic {
    pub key: String,
    pub source: Source,
    pub issue: Issue,
}

pub const LANGUAGE_KEY: &str = "ui.language";
pub const THEME_KEY: &str = "ui.theme";
pub const TAB_WIDTH_KEY: &str = "editor.tab_width";
pub const FONT_SIZE_KEY: &str = "editor.font_size";
pub const SOFT_WRAP_KEY: &str = "editor.soft_wrap";
/// Phase 8-8-2: `true` opens documents that Shift_JIS and CP932 read identically as
/// Shift_JIS; `false` (default) as CP932.
pub const PREFER_SHIFT_JIS_KEY: &str = "encoding.prefer_shift_jis";
pub const SHOW_RULER_KEY: &str = "editor.show_ruler";
pub const SHOW_LINE_NUMBERS_KEY: &str = "editor.show_line_numbers";
pub const SHOW_WHITESPACE_KEY: &str = "editor.show_whitespace";
pub const SHOW_SPACES_KEY: &str = "editor.show_spaces";
pub const SHOW_FULLWIDTH_SPACES_KEY: &str = "editor.show_fullwidth_spaces";
pub const SHOW_TABS_KEY: &str = "editor.show_tabs";
pub const SHOW_NEWLINES_KEY: &str = "editor.show_newlines";
pub const SHOW_EOF_KEY: &str = "editor.show_eof";
pub const HIGHLIGHT_CURRENT_LINE_KEY: &str = "editor.highlight_current_line";
pub const MATCH_BRACKETS_KEY: &str = "editor.match_brackets";
pub const SYNTAX_HIGHLIGHT_KEY: &str = "editor.syntax_highlight";
/// Phase 8-8-4 B-1: Enter copies the line's indentation.
pub const AUTO_INDENT_KEY: &str = "editor.auto_indent";
/// Phase 8-8-7: Vi key handling in the plain-text editor (default off).
pub const VI_MODE_KEY: &str = "editor.vi_mode";
/// Phase 8-8-4 B-2: Tab / Indent insert `tab_width` spaces instead of a tab.
pub const INDENT_WITH_SPACES_KEY: &str = "editor.indent_with_spaces";
/// Phase 8-8-4 F: dropping exactly two files compares them (off: both open as tabs).
pub const DROP_TWO_FILES_COMPARE_KEY: &str = "drop.two_files_compare";
/// Phase 8-10-1: an unmodified open document follows its file when another program changes it
/// (off: the change is only reported).
pub const AUTO_RELOAD_EXTERNAL_KEY: &str = "files.auto_reload_external";
// B-FINAL-01: Independent display settings for Outline mode
pub const OUTLINE_SHOW_RULER_KEY: &str = "outline.show_ruler";
pub const OUTLINE_SHOW_LINE_NUMBERS_KEY: &str = "outline.show_line_numbers";
pub const OUTLINE_SHOW_WHITESPACE_KEY: &str = "outline.show_whitespace";
pub const OUTLINE_SHOW_SPACES_KEY: &str = "outline.show_spaces";
pub const OUTLINE_SHOW_FULLWIDTH_SPACES_KEY: &str = "outline.show_fullwidth_spaces";
pub const OUTLINE_SHOW_TABS_KEY: &str = "outline.show_tabs";
pub const OUTLINE_SHOW_NEWLINES_KEY: &str = "outline.show_newlines";
pub const OUTLINE_SHOW_EOF_KEY: &str = "outline.show_eof";
pub const OUTLINE_HIGHLIGHT_CURRENT_LINE_KEY: &str = "outline.highlight_current_line";
// S41: File tree persistence keys
pub const FILE_TREE_ROOT_KEY: &str = "file_tree.root";
pub const FILE_TREE_SHOW_HIDDEN_KEY: &str = "file_tree.show_hidden";
pub const FILE_TREE_EXCLUDE_KEY: &str = "file_tree.exclude";
// Phase 6: Native Markdown editor & viewer preferences
pub const MARKDOWN_INITIAL_MODE_KEY: &str = "markdown.initial_mode";
pub const MARKDOWN_PREVIEW_THEME_KEY: &str = "markdown.preview_theme";
pub const MARKDOWN_PREVIEW_FONT_SIZE_KEY: &str = "markdown.preview_font_size";
pub const MARKDOWN_SPLIT_RATIO_KEY: &str = "markdown.split_ratio";
pub const MARKDOWN_SYNC_SCROLL_KEY: &str = "markdown.sync_scroll";
pub const MARKDOWN_ALLOW_LOCAL_IMAGES_KEY: &str = "markdown.allow_local_images";
pub const MARKDOWN_EXPORT_THEME_KEY: &str = "markdown.export_theme";
/// Phase 8-11-1: `icons`, `icons_text` or `hidden`.
pub const TOOLBAR_STYLE_KEY: &str = "view.toolbar";
pub const KEYBINDING_PREFIX: &str = "keys.";
// Phase 8-6-NAS-FREEZE: the frozen NAS feature's keys (`smb.save.*`,
// `smb.direct.*`) are no longer read. Settings files that still contain them
// load normally and keep them verbatim (unknown keys are preserved), but they
// have no effect: nothing in the product resolves a save mode or a dedicated
// connection from them any more.
pub const FROZEN_NAS_KEY_PREFIXES: [&str; 2] = ["smb.save.", "smb.direct."];

pub const DEFAULT_FONT_SIZE: u8 = 15;
pub const MIN_FONT_SIZE: u8 = 10;
pub const MAX_FONT_SIZE: u8 = 36;
pub const DEFAULT_FILE_TREE_EXCLUDE: &str = ".git,target,node_modules";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedSettings {
    pub language: Effective<Language>,
    pub theme: Effective<Theme>,
    pub tab_width: Effective<u8>,
    pub font_size: Effective<u8>,
    pub soft_wrap: Effective<bool>,
    pub prefer_shift_jis: Effective<bool>,
    pub show_ruler: Effective<bool>,
    pub show_line_numbers: Effective<bool>,
    pub show_whitespace: Effective<bool>,
    pub show_spaces: Effective<bool>,
    pub show_fullwidth_spaces: Effective<bool>,
    pub show_tabs: Effective<bool>,
    pub show_newlines: Effective<bool>,
    pub show_eof: Effective<bool>,
    pub highlight_current_line: Effective<bool>,
    pub match_brackets: Effective<bool>,
    pub syntax_highlight: Effective<bool>,
    pub auto_indent: Effective<bool>,
    pub vi_mode: Effective<bool>,
    pub indent_with_spaces: Effective<bool>,
    pub drop_two_files_compare: Effective<bool>,
    pub auto_reload_external: Effective<bool>,
    // B-FINAL-01: Outline mode independent display defaults (ruler & visible marks default OFF,
    // user can explicitly toggle them ON and they persist independently of Text mode).
    pub outline_show_ruler: Effective<bool>,
    pub outline_show_line_numbers: Effective<bool>,
    pub outline_show_whitespace: Effective<bool>,
    pub outline_show_spaces: Effective<bool>,
    pub outline_show_fullwidth_spaces: Effective<bool>,
    pub outline_show_tabs: Effective<bool>,
    pub outline_show_newlines: Effective<bool>,
    pub outline_show_eof: Effective<bool>,
    pub outline_highlight_current_line: Effective<bool>,
    // S41: File tree preferences
    pub file_tree_root: Effective<Option<String>>,
    pub file_tree_show_hidden: Effective<bool>,
    pub file_tree_exclude: Effective<String>,
    // Phase 6: Markdown preferences (independent of Sakura text editor settings)
    pub markdown_initial_mode: Effective<MarkdownInitialMode>,
    pub markdown_preview_theme: Effective<MarkdownPreviewTheme>,
    pub markdown_preview_font_size: Effective<u8>,
    pub markdown_split_ratio: Effective<u8>,
    pub markdown_sync_scroll: Effective<bool>,
    pub markdown_allow_local_images: Effective<bool>,
    pub markdown_export_theme: Effective<MarkdownPreviewTheme>,
    pub toolbar_style: Effective<ToolbarStyle>,
    pub compatibility: CompatibilityStatus,
    pub shortcuts: BTreeMap<CommandId, Effective<Option<String>>>,
    pub diagnostics: Vec<Diagnostic>,
}

impl ResolvedSettings {
    pub fn resolve(
        os: OperatingSystem,
        profile: CompatibilityProfile,
        layers: SettingsLayers<'_>,
    ) -> Self {
        let mut result = Self {
            language: Effective {
                value: Language::Japanese,
                source: Source::Momiji,
            },
            theme: Effective {
                value: Theme::System,
                source: Source::Momiji,
            },
            tab_width: Effective {
                value: 4,
                source: Source::Momiji,
            },
            font_size: Effective {
                value: DEFAULT_FONT_SIZE,
                source: Source::Momiji,
            },
            soft_wrap: Effective {
                value: false,
                source: Source::Momiji,
            },
            prefer_shift_jis: Effective {
                value: false,
                source: Source::Momiji,
            },
            show_ruler: Effective {
                value: true,
                source: Source::Momiji,
            },
            show_line_numbers: Effective {
                value: true,
                source: Source::Momiji,
            },
            show_whitespace: Effective {
                value: true,
                source: Source::Momiji,
            },
            show_spaces: Effective {
                value: true,
                source: Source::Momiji,
            },
            show_fullwidth_spaces: Effective {
                value: true,
                source: Source::Momiji,
            },
            show_tabs: Effective {
                value: true,
                source: Source::Momiji,
            },
            show_newlines: Effective {
                value: true,
                source: Source::Momiji,
            },
            show_eof: Effective {
                value: true,
                source: Source::Momiji,
            },
            highlight_current_line: Effective {
                value: true,
                source: Source::Momiji,
            },
            match_brackets: Effective {
                value: true,
                source: Source::Momiji,
            },
            auto_indent: Effective {
                value: true,
                source: Source::Momiji,
            },
            vi_mode: Effective {
                value: false,
                source: Source::Momiji,
            },
            indent_with_spaces: Effective {
                value: false,
                source: Source::Momiji,
            },
            drop_two_files_compare: Effective {
                value: false,
                source: Source::Momiji,
            },
            auto_reload_external: Effective {
                value: true,
                source: Source::Momiji,
            },
            syntax_highlight: Effective {
                value: true,
                source: Source::Momiji,
            },
            outline_show_ruler: Effective {
                value: false,
                source: Source::Momiji,
            },
            outline_show_line_numbers: Effective {
                value: true,
                source: Source::Momiji,
            },
            outline_show_whitespace: Effective {
                value: false,
                source: Source::Momiji,
            },
            outline_show_spaces: Effective {
                value: false,
                source: Source::Momiji,
            },
            outline_show_fullwidth_spaces: Effective {
                value: false,
                source: Source::Momiji,
            },
            outline_show_tabs: Effective {
                value: false,
                source: Source::Momiji,
            },
            outline_show_newlines: Effective {
                value: false,
                source: Source::Momiji,
            },
            outline_show_eof: Effective {
                value: false,
                source: Source::Momiji,
            },
            outline_highlight_current_line: Effective {
                value: true,
                source: Source::Momiji,
            },
            file_tree_root: Effective {
                value: None,
                source: Source::Momiji,
            },
            file_tree_show_hidden: Effective {
                value: false,
                source: Source::Momiji,
            },
            file_tree_exclude: Effective {
                value: DEFAULT_FILE_TREE_EXCLUDE.to_owned(),
                source: Source::Momiji,
            },
            markdown_initial_mode: Effective {
                value: MarkdownInitialMode::Edit,
                source: Source::Momiji,
            },
            markdown_preview_theme: Effective {
                value: MarkdownPreviewTheme::Light,
                source: Source::Momiji,
            },
            markdown_preview_font_size: Effective {
                value: DEFAULT_FONT_SIZE,
                source: Source::Momiji,
            },
            markdown_split_ratio: Effective {
                value: 50,
                source: Source::Momiji,
            },
            markdown_sync_scroll: Effective {
                value: true,
                source: Source::Momiji,
            },
            markdown_allow_local_images: Effective {
                value: true,
                source: Source::Momiji,
            },
            markdown_export_theme: Effective {
                value: MarkdownPreviewTheme::Light,
                source: Source::Momiji,
            },
            toolbar_style: Effective {
                value: ToolbarStyle::Icons,
                source: Source::Momiji,
            },
            compatibility: match profile {
                CompatibilityProfile::Momiji => CompatibilityStatus::Inactive,
                CompatibilityProfile::Sakura => CompatibilityStatus::Unmeasured,
            },
            shortcuts: standard_keys(os),
            diagnostics: Vec::new(),
        };
        for (source, layer) in [
            (Source::User, layers.user),
            (Source::FileType, layers.file_type),
            (Source::Workspace, layers.workspace),
            (Source::Document, layers.document),
            (Source::View, layers.view),
        ] {
            if let Some(layer) = layer {
                result.apply_layer(os, source, layer);
            }
        }
        result
    }

    fn apply_layer(&mut self, os: OperatingSystem, source: Source, layer: &SettingsLayer) {
        let mut shortcuts = Vec::new();
        for (key, value) in layer.entries() {
            let value = value.trim();
            let applied = match key.as_str() {
                LANGUAGE_KEY => assign(&mut self.language, parse_language(value), source),
                THEME_KEY => assign(&mut self.theme, parse_theme(value), source),
                TAB_WIDTH_KEY => assign(
                    &mut self.tab_width,
                    value.parse::<u8>().ok().filter(|n| (1..=32).contains(n)),
                    source,
                ),
                FONT_SIZE_KEY => assign(
                    &mut self.font_size,
                    value
                        .parse::<f32>()
                        .ok()
                        .filter(|v| v.is_finite())
                        .map(|v| v.round() as i32)
                        .filter(|&v| v >= i32::from(MIN_FONT_SIZE) && v <= i32::from(MAX_FONT_SIZE))
                        .map(|v| v as u8),
                    source,
                ),
                SOFT_WRAP_KEY => assign(&mut self.soft_wrap, value.parse().ok(), source),
                PREFER_SHIFT_JIS_KEY => {
                    assign(&mut self.prefer_shift_jis, value.parse().ok(), source)
                }
                SHOW_RULER_KEY => assign(&mut self.show_ruler, value.parse().ok(), source),
                SHOW_LINE_NUMBERS_KEY => {
                    assign(&mut self.show_line_numbers, value.parse().ok(), source)
                }
                SHOW_WHITESPACE_KEY => {
                    assign(&mut self.show_whitespace, value.parse().ok(), source)
                }
                SHOW_SPACES_KEY => assign(&mut self.show_spaces, value.parse().ok(), source),
                SHOW_FULLWIDTH_SPACES_KEY => {
                    assign(&mut self.show_fullwidth_spaces, value.parse().ok(), source)
                }
                SHOW_TABS_KEY => assign(&mut self.show_tabs, value.parse().ok(), source),
                SHOW_NEWLINES_KEY => assign(&mut self.show_newlines, value.parse().ok(), source),
                SHOW_EOF_KEY => assign(&mut self.show_eof, value.parse().ok(), source),
                HIGHLIGHT_CURRENT_LINE_KEY => {
                    assign(&mut self.highlight_current_line, value.parse().ok(), source)
                }
                MATCH_BRACKETS_KEY => assign(&mut self.match_brackets, value.parse().ok(), source),
                AUTO_INDENT_KEY => assign(&mut self.auto_indent, value.parse().ok(), source),
                VI_MODE_KEY => assign(&mut self.vi_mode, value.parse().ok(), source),
                INDENT_WITH_SPACES_KEY => {
                    assign(&mut self.indent_with_spaces, value.parse().ok(), source)
                }
                AUTO_RELOAD_EXTERNAL_KEY => {
                    assign(&mut self.auto_reload_external, value.parse().ok(), source)
                }
                DROP_TWO_FILES_COMPARE_KEY => {
                    assign(&mut self.drop_two_files_compare, value.parse().ok(), source)
                }
                SYNTAX_HIGHLIGHT_KEY => {
                    assign(&mut self.syntax_highlight, value.parse().ok(), source)
                }
                OUTLINE_SHOW_RULER_KEY => {
                    assign(&mut self.outline_show_ruler, value.parse().ok(), source)
                }
                OUTLINE_SHOW_LINE_NUMBERS_KEY => assign(
                    &mut self.outline_show_line_numbers,
                    value.parse().ok(),
                    source,
                ),
                OUTLINE_SHOW_WHITESPACE_KEY => assign(
                    &mut self.outline_show_whitespace,
                    value.parse().ok(),
                    source,
                ),
                OUTLINE_SHOW_SPACES_KEY => {
                    assign(&mut self.outline_show_spaces, value.parse().ok(), source)
                }
                OUTLINE_SHOW_FULLWIDTH_SPACES_KEY => assign(
                    &mut self.outline_show_fullwidth_spaces,
                    value.parse().ok(),
                    source,
                ),
                OUTLINE_SHOW_TABS_KEY => {
                    assign(&mut self.outline_show_tabs, value.parse().ok(), source)
                }
                OUTLINE_SHOW_NEWLINES_KEY => {
                    assign(&mut self.outline_show_newlines, value.parse().ok(), source)
                }
                OUTLINE_SHOW_EOF_KEY => {
                    assign(&mut self.outline_show_eof, value.parse().ok(), source)
                }
                OUTLINE_HIGHLIGHT_CURRENT_LINE_KEY => assign(
                    &mut self.outline_highlight_current_line,
                    value.parse().ok(),
                    source,
                ),
                FILE_TREE_ROOT_KEY => {
                    let root = if value.is_empty() {
                        None
                    } else {
                        Some(value.to_owned())
                    };
                    assign(&mut self.file_tree_root, Some(root), source)
                }
                FILE_TREE_SHOW_HIDDEN_KEY => {
                    assign(&mut self.file_tree_show_hidden, value.parse().ok(), source)
                }
                FILE_TREE_EXCLUDE_KEY => {
                    assign(&mut self.file_tree_exclude, Some(value.to_owned()), source)
                }
                MARKDOWN_INITIAL_MODE_KEY => assign(
                    &mut self.markdown_initial_mode,
                    parse_markdown_initial_mode(value),
                    source,
                ),
                MARKDOWN_PREVIEW_THEME_KEY => assign(
                    &mut self.markdown_preview_theme,
                    parse_markdown_preview_theme(value),
                    source,
                ),
                MARKDOWN_PREVIEW_FONT_SIZE_KEY => assign(
                    &mut self.markdown_preview_font_size,
                    value
                        .parse::<f32>()
                        .ok()
                        .filter(|v| v.is_finite())
                        .map(|v| v.round() as i32)
                        .filter(|&v| v >= i32::from(MIN_FONT_SIZE) && v <= i32::from(MAX_FONT_SIZE))
                        .map(|v| v as u8),
                    source,
                ),
                MARKDOWN_SPLIT_RATIO_KEY => assign(
                    &mut self.markdown_split_ratio,
                    value.parse::<u8>().ok().filter(|n| (20..=80).contains(n)),
                    source,
                ),
                MARKDOWN_SYNC_SCROLL_KEY => {
                    assign(&mut self.markdown_sync_scroll, value.parse().ok(), source)
                }
                MARKDOWN_ALLOW_LOCAL_IMAGES_KEY => assign(
                    &mut self.markdown_allow_local_images,
                    value.parse().ok(),
                    source,
                ),
                MARKDOWN_EXPORT_THEME_KEY => assign(
                    &mut self.markdown_export_theme,
                    parse_markdown_preview_theme(value),
                    source,
                ),
                TOOLBAR_STYLE_KEY => {
                    assign(&mut self.toolbar_style, ToolbarStyle::parse(value), source)
                }
                _ if key.starts_with("permissions.") => Err(Issue::PolicySetting),
                // Phase 8-5 AI settings (`ai.*`) are parsed by `AiSettings::from_settings_layer`.
                _ if key.starts_with("ai.") => Ok(()),
                _ if key.starts_with(KEYBINDING_PREFIX) => {
                    let id = &key[KEYBINDING_PREFIX.len()..];
                    // Phase 8-8-5: GUI key bindings of commands outside `CommandId` are
                    // validated and applied by `crate::keymap`.
                    if CommandId::from_key(id).is_none() && crate::keymap::find(id).is_some() {
                        continue;
                    }
                    match CommandId::from_key(id)
                        .ok_or(Issue::UnknownKey)
                        .and_then(|command| {
                            let binding = parse_shortcut(value).ok_or(Issue::InvalidValue)?;
                            if binding.as_deref().is_some_and(|key| reserved(os, key)) {
                                return Err(Issue::ReservedShortcut);
                            }
                            shortcuts.push((command, key, binding));
                            Ok(())
                        }) {
                        Ok(()) => continue,
                        Err(issue) => Err(issue),
                    }
                }
                _ => Err(Issue::UnknownKey),
            };
            if let Err(issue) = applied {
                self.diagnostics.push(Diagnostic {
                    key: key.clone(),
                    source,
                    issue,
                });
            }
        }
        self.apply_shortcuts(source, shortcuts);
    }

    fn apply_shortcuts(
        &mut self,
        source: Source,
        mut updates: Vec<(CommandId, &String, Option<String>)>,
    ) {
        // Evaluate each layer simultaneously so a user can swap two bindings.
        // Remove conflicts and repeat with the previous binding of rejected keys.
        loop {
            let mut owners = BTreeMap::<&str, usize>::new();
            for (command, old) in &self.shortcuts {
                let binding = updates.iter().find(|(id, _, _)| id == command);
                if let Some(key) = binding.map_or(old.value.as_deref(), |(_, _, v)| v.as_deref()) {
                    *owners.entry(key).or_default() += 1;
                }
            }
            for (command, _, value) in &updates {
                if !self.shortcuts.contains_key(command)
                    && let Some(key) = value.as_deref()
                {
                    *owners.entry(key).or_default() += 1;
                }
            }
            let conflicts: Vec<_> = updates
                .iter()
                .map(|(_, _, value)| value.as_deref().is_some_and(|key| owners[key] > 1))
                .collect();
            if !conflicts.contains(&true) {
                for (command, _, value) in updates {
                    self.shortcuts.insert(command, Effective { value, source });
                }
                break;
            }
            updates = updates
                .into_iter()
                .zip(conflicts)
                .filter_map(|(update, conflict)| {
                    if conflict {
                        self.diagnostics.push(Diagnostic {
                            key: update.1.clone(),
                            source,
                            issue: Issue::ConflictingShortcut,
                        });
                        None
                    } else {
                        Some(update)
                    }
                })
                .collect();
        }
    }
}

fn assign<T>(slot: &mut Effective<T>, value: Option<T>, source: Source) -> Result<(), Issue> {
    *slot = Effective {
        value: value.ok_or(Issue::InvalidValue)?,
        source,
    };
    Ok(())
}

fn parse_language(value: &str) -> Option<Language> {
    match value {
        "ja" => Some(Language::Japanese),
        "en" => Some(Language::English),
        _ => None,
    }
}

fn parse_theme(value: &str) -> Option<Theme> {
    match value {
        "system" => Some(Theme::System),
        "sakura" => Some(Theme::Sakura),
        "light" => Some(Theme::Light),
        "dark" => Some(Theme::Dark),
        _ => None,
    }
}

fn parse_markdown_initial_mode(value: &str) -> Option<MarkdownInitialMode> {
    match value {
        "text" => Some(MarkdownInitialMode::Text),
        "edit" => Some(MarkdownInitialMode::Edit),
        "split" => Some(MarkdownInitialMode::Split),
        "preview" => Some(MarkdownInitialMode::Preview),
        _ => None,
    }
}

fn parse_markdown_preview_theme(value: &str) -> Option<MarkdownPreviewTheme> {
    match value {
        "system" => Some(MarkdownPreviewTheme::System),
        "light" => Some(MarkdownPreviewTheme::Light),
        "dark" => Some(MarkdownPreviewTheme::Dark),
        _ => None,
    }
}

fn standard_keys(os: OperatingSystem) -> BTreeMap<CommandId, Effective<Option<String>>> {
    let primary = match os {
        OperatingSystem::MacOs => "Cmd",
        OperatingSystem::Windows | OperatingSystem::Linux => "Ctrl",
    };
    let redo = match os {
        OperatingSystem::Windows => "Ctrl+Y".into(),
        _ => format!("{primary}+Shift+Z"),
    };
    [
        (CommandId::Undo, format!("{primary}+Z")),
        (CommandId::Redo, redo),
        (CommandId::Save, format!("{primary}+S")),
        (CommandId::Find, format!("{primary}+F")),
        (CommandId::Replace, format!("{primary}+Alt+F")),
        (CommandId::Grep, format!("{primary}+Shift+F")),
        (CommandId::GotoLine, format!("{primary}+G")),
        (CommandId::DuplicateLines, format!("{primary}+D")),
        (CommandId::ToggleBookmark, "F2".into()),
        (CommandId::NextBookmark, format!("{primary}+F2")),
        // Phase 6: Verified non-conflicting Markdown / View mode shortcuts (§4.3)
        (CommandId::ModeText, format!("{primary}+1")),
        (CommandId::ModeOutline, format!("{primary}+2")),
        (CommandId::ModeMarkdownEdit, format!("{primary}+3")),
        (
            CommandId::ToggleMarkdownPreview,
            format!("{primary}+Shift+V"),
        ),
        (CommandId::ToggleMarkdownSplit, format!("{primary}+K V")),
    ]
    .into_iter()
    .map(|(command, key)| {
        (
            command,
            Effective {
                value: Some(key),
                source: Source::OsStandard(os),
            },
        )
    })
    .collect()
}

fn parse_shortcut(value: &str) -> Option<Option<String>> {
    if value == "none" {
        return Some(None);
    }
    let strokes: Vec<&str> = value.split_whitespace().collect();
    if strokes.is_empty() || strokes.len() > 2 {
        return None;
    }
    let mut normalized = Vec::with_capacity(strokes.len());
    for stroke in strokes {
        normalized.push(parse_single_stroke(stroke)?);
    }
    Some(Some(normalized.join(" ")))
}

fn parse_single_stroke(value: &str) -> Option<String> {
    let mut parts = value.split('+').peekable();
    let mut modifiers = [false; 4];
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            let key = part.to_ascii_uppercase();
            let key = match key.as_str() {
                "SPACE" => "Space",
                "TAB" => "Tab",
                "ESC" => "Esc",
                "ENTER" => "Enter",
                "BACKSPACE" => "Backspace",
                "DELETE" => "Delete",
                "LEFT" => "Left",
                "RIGHT" => "Right",
                "UP" => "Up",
                "DOWN" => "Down",
                _ if key.len() == 1 && key.as_bytes()[0].is_ascii_alphanumeric() => key.as_str(),
                _ if key
                    .strip_prefix('F')
                    .filter(|number| !number.starts_with('0'))
                    .is_some_and(|n| n.parse::<u8>().is_ok_and(|n| (1..=24).contains(&n))) =>
                {
                    key.as_str()
                }
                _ => return None,
            };
            let mut result = String::new();
            for (modifier, enabled) in ["Cmd", "Ctrl", "Alt", "Shift"].into_iter().zip(modifiers) {
                if enabled {
                    result.push_str(modifier);
                    result.push('+');
                }
            }
            result.push_str(key);
            return Some(result);
        }
        let index = match part.to_ascii_lowercase().as_str() {
            "cmd" => 0,
            "ctrl" => 1,
            "alt" => 2,
            "shift" => 3,
            _ => return None,
        };
        if std::mem::replace(&mut modifiers[index], true) {
            return None;
        }
    }
    None
}

fn reserved(os: OperatingSystem, key: &str) -> bool {
    match os {
        OperatingSystem::MacOs => matches!(key, "Cmd+Space" | "Cmd+Tab" | "Cmd+Alt+Esc"),
        OperatingSystem::Windows => matches!(key, "Ctrl+Alt+Delete" | "Alt+Tab" | "Alt+F4"),
        OperatingSystem::Linux => matches!(key, "Alt+Tab" | "Alt+F4"),
    }
}

#[cfg(test)]
mod nas_freeze_settings_tests {
    use super::*;

    /// Old settings with the frozen NAS keys still load, resolve and
    /// serialize; the keys are preserved verbatim and nothing reads them.
    #[test]
    fn frozen_nas_keys_are_preserved_and_inert() {
        let text = "schema_version = 1\n\
                    \"ui.language\" = \"en\"\n\
                    \"smb.save.0123abcd\" = \"nas-create\"\n\
                    \"smb.direct.0123abcd.server\" = \"nas.example\"\n\
                    \"smb.direct.0123abcd.user\" = \"someone\"\n";
        let layer = SettingsLayer::parse_toml_subset(text).expect("old settings parse");
        assert_eq!(
            layer.entries().get("smb.save.0123abcd").map(String::as_str),
            Some("nas-create")
        );
        let resolved = ResolvedSettings::resolve(
            OperatingSystem::MacOs,
            CompatibilityProfile::Momiji,
            SettingsLayers {
                user: Some(&layer),
                file_type: None,
                workspace: None,
                document: None,
                view: None,
            },
        );
        assert_eq!(resolved.language.value, Language::English);
        let out = layer.serialize_toml().expect("serialize");
        for key in [
            "smb.save.0123abcd",
            "smb.direct.0123abcd.server",
            "smb.direct.0123abcd.user",
        ] {
            assert!(out.contains(key), "{key} must be preserved: {out}");
            assert!(FROZEN_NAS_KEY_PREFIXES.iter().any(|p| key.starts_with(p)));
        }
    }
}
