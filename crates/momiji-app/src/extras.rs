// SPDX-License-Identifier: Apache-2.0

//! Phase 4-R1 supplementary Sakura-compatible application services (B-06):
//! - S03: Recent files, favorites, display/real path separation
//! - S04: Companion C/C++ header/source lookup
//! - S18: Anchor-tracked jump history and modified-line navigation
//! - S48: Keymap listing export
//! - S61: Offline help and version information

use std::path::{Path, PathBuf};

use momiji_core::{Anchor, AnchorAffinity, Applied, BytePos, EditError, LineIndex, Snapshot};

use crate::CommandId;

// ---------------------------------------------------------------------------
// S03: Recent files, favorites, and path formatting
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct RecentAndFavorites {
    recent: Vec<PathBuf>,
    favorites: Vec<PathBuf>,
    max_recent: usize,
}

impl Default for RecentAndFavorites {
    fn default() -> Self {
        Self {
            recent: Vec::new(),
            favorites: Vec::new(),
            max_recent: 32,
        }
    }
}

impl RecentAndFavorites {
    pub fn with_max_recent(max_recent: usize) -> Self {
        Self {
            max_recent: max_recent.max(1),
            ..Self::default()
        }
    }

    /// Records a path as most recently used, deduplicating prior occurrences.
    pub fn record_recent(&mut self, path: PathBuf) {
        // Phase 8-8-3: one entry per file even when reached by a relative path (lexical only,
        // no file-system access).
        let path = std::path::absolute(&path).unwrap_or(path);
        self.recent.retain(|p| p != &path);
        self.recent.insert(0, path);
        self.recent.truncate(self.max_recent);
    }

    pub fn recent(&self) -> &[PathBuf] {
        &self.recent
    }

    pub fn clear_recent(&mut self) {
        self.recent.clear();
    }

    /// Phase 8-8-3: removes one recent entry (the file itself is never touched).
    pub fn remove_recent(&mut self, path: &Path) -> bool {
        let before = self.recent.len();
        self.recent.retain(|p| p != path);
        self.recent.len() != before
    }

    /// Toggles favorite status for `path`. Returns true if now favorited.
    pub fn toggle_favorite(&mut self, path: PathBuf) -> bool {
        if let Some(idx) = self.favorites.iter().position(|p| p == &path) {
            self.favorites.remove(idx);
            false
        } else {
            self.favorites.push(path);
            true
        }
    }

    pub fn favorites(&self) -> &[PathBuf] {
        &self.favorites
    }

    /// Returns a display-safe file name/path separated from the canonical filesystem path.
    pub fn display_path(path: &Path) -> String {
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned())
    }

    pub fn full_path(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    pub fn parent_dir_path(path: &Path) -> String {
        path.parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Serializes recent files and favorites to a simple line-oriented format (S03).
    pub fn serialize(&self) -> String {
        let mut out = String::from("# momiji-recent-v1\n");
        for p in &self.recent {
            if let Some(s) = p.to_str()
                && !s.contains('\n')
                && !s.contains('\r')
            {
                out.push_str("R\t");
                out.push_str(s);
                out.push('\n');
            }
        }
        for p in &self.favorites {
            if let Some(s) = p.to_str()
                && !s.contains('\n')
                && !s.contains('\r')
            {
                out.push_str("F\t");
                out.push_str(s);
                out.push('\n');
            }
        }
        out
    }

    /// Restores recent files and favorites from serialized text (S03).
    pub fn deserialize(text: &str) -> Self {
        let mut out = Self::default();
        for line in text.lines() {
            if let Some(path) = line.strip_prefix("R\t")
                && !path.is_empty()
            {
                let pb = PathBuf::from(path);
                if !out.recent.contains(&pb) && out.recent.len() < out.max_recent {
                    out.recent.push(pb);
                }
            } else if let Some(path) = line.strip_prefix("F\t")
                && !path.is_empty()
            {
                let pb = PathBuf::from(path);
                if !out.favorites.contains(&pb) {
                    out.favorites.push(pb);
                }
            }
        }
        out
    }

    pub fn save_to_file(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, self.serialize())
    }

    pub fn load_from_file(path: &Path) -> std::io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Ok(Self::deserialize(&text))
    }
}

// ---------------------------------------------------------------------------
// S47: Local user completion dictionary (offline, Unicode/Japanese safe)
// ---------------------------------------------------------------------------

/// Offline local completion dictionary (one word per line, `#` comments ignored).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LocalDictionary {
    path: Option<PathBuf>,
    words: Vec<String>,
}

impl LocalDictionary {
    pub fn words(&self) -> &[String] {
        &self.words
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Parses newline-delimited words, stripping whitespace, ignoring `#` comments,
    /// deduplicating, and rejecting NUL-containing binary input.
    pub fn parse(text: &str) -> Result<Vec<String>, &'static str> {
        if text.contains('\0') {
            return Err("dictionary file contains NUL bytes (binary input rejected)");
        }
        let mut set = std::collections::BTreeSet::new();
        for raw in text.lines() {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some(first_word) = trimmed.split_whitespace().next()
                && first_word.len() <= 128
            {
                set.insert(first_word.to_owned());
            }
        }
        Ok(set.into_iter().collect())
    }

    pub fn load_from_file(path: &Path) -> Result<Self, String> {
        let bytes = momiji_storage::read_regular_file_limited(path, 2 * 1024 * 1024)
            .map_err(|e| format!("failed to read dictionary: {e}"))?
            .0;
        let decoded = momiji_storage::DecodedText::decode(bytes, None);
        if decoded.first_invalid_byte().is_some() {
            return Err("dictionary file has invalid encoding bytes".to_owned());
        }
        let words = Self::parse(&decoded.text()).map_err(str::to_owned)?;
        Ok(Self {
            path: Some(path.to_path_buf()),
            words,
        })
    }

    pub fn from_words(words: Vec<String>) -> Self {
        let mut set = std::collections::BTreeSet::new();
        for w in words {
            let t = w.trim();
            if !t.is_empty() {
                set.insert(t.to_owned());
            }
        }
        Self {
            path: None,
            words: set.into_iter().collect(),
        }
    }
}

// ---------------------------------------------------------------------------
// S04: Companion C/C++ header/source lookup
// ---------------------------------------------------------------------------

const C_SOURCE_EXTS: &[&str] = &["c", "cc", "cpp", "cxx", "m", "mm"];
const C_HEADER_EXTS: &[&str] = &["h", "hh", "hpp", "hxx"];

/// Finds companion C/C++ header/source files for `path`, prioritizing the same directory
/// and sibling `include/` / `src/` relative paths without modifying the current document.
pub fn find_companion_cpp_files(path: &Path) -> Vec<PathBuf> {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return Vec::new();
    };
    let lower = ext.to_ascii_lowercase();
    let target_exts = if C_SOURCE_EXTS.contains(&lower.as_str()) {
        C_HEADER_EXTS
    } else if C_HEADER_EXTS.contains(&lower.as_str()) {
        C_SOURCE_EXTS
    } else {
        return Vec::new();
    };
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    let Some(parent) = path.parent() else {
        return Vec::new();
    };

    let mut search_dirs = vec![parent.to_path_buf()];
    if let Some(grand) = parent.parent() {
        for sub in ["include", "src", "inc", "source"] {
            let candidate_dir = grand.join(sub);
            if candidate_dir != parent && candidate_dir.is_dir() {
                search_dirs.push(candidate_dir);
            }
        }
    }

    let mut found = Vec::new();
    for dir in search_dirs {
        for &target_ext in target_exts {
            let candidate = dir.join(format!("{stem}.{target_ext}"));
            if candidate.is_file() && !found.contains(&candidate) {
                found.push(candidate);
            }
        }
    }
    found
}

// ---------------------------------------------------------------------------
// S18: Anchor-tracked jump history and modified-line tracker
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct JumpHistory {
    entries: Vec<Anchor>,
    cursor: usize,
    max_entries: usize,
}

impl Default for JumpHistory {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            cursor: 0,
            max_entries: 64,
        }
    }
}

impl JumpHistory {
    pub fn record(&mut self, snapshot: &Snapshot, pos: BytePos) -> Result<(), EditError> {
        let anchor = snapshot.anchor(pos, AnchorAffinity::Before)?;
        if self.cursor < self.entries.len() {
            self.entries.truncate(self.cursor);
        }
        if self.entries.last().is_some_and(|a| a.position == pos) {
            return Ok(());
        }
        self.entries.push(anchor);
        if self.entries.len() > self.max_entries {
            let drop = self.entries.len() - self.max_entries;
            self.entries.drain(..drop);
        }
        self.cursor = self.entries.len();
        Ok(())
    }

    pub fn back(&mut self, snapshot: &Snapshot, current: BytePos) -> Option<BytePos> {
        if self.entries.is_empty() {
            return None;
        }
        if self.cursor == self.entries.len()
            && self.entries.last().is_some_and(|a| a.position != current)
            && let Ok(anchor) = snapshot.anchor(current, AnchorAffinity::Before)
        {
            self.entries.push(anchor);
            self.cursor = self.entries.len() - 1;
        }
        if self.cursor == 0 {
            return None;
        }
        self.cursor -= 1;
        self.entries.get(self.cursor).map(|a| a.position)
    }

    pub fn forward(&mut self) -> Option<BytePos> {
        if self.cursor + 1 >= self.entries.len() {
            return None;
        }
        self.cursor += 1;
        self.entries.get(self.cursor).map(|a| a.position)
    }

    pub fn rebase(&mut self, applied: &Applied, snapshot: &Snapshot) {
        let mut updated = Vec::with_capacity(self.entries.len());
        for anchor in self.entries.drain(..) {
            if let Ok(rebased) = applied.rebase_anchor(anchor, snapshot) {
                updated.push(rebased);
            }
        }
        self.entries = updated;
        self.cursor = self.cursor.min(self.entries.len());
    }
}

#[derive(Clone, Debug, Default)]
pub struct ModifiedLines {
    anchors: Vec<Anchor>,
}

impl ModifiedLines {
    /// Phase 8-10-1: moves the marks across a change another program made; the changed lines
    /// are not marked as the user's.
    pub(crate) fn rebase(&mut self, applied: &Applied, snapshot: &Snapshot) {
        self.anchors = self
            .anchors
            .drain(..)
            .filter_map(|anchor| applied.rebase_anchor(anchor, snapshot).ok())
            .collect();
    }

    pub fn record_applied(&mut self, applied: &Applied, snapshot: &Snapshot) {
        // First rebase existing modified-line anchors.
        let mut updated = Vec::with_capacity(self.anchors.len());
        for anchor in self.anchors.drain(..) {
            if let Ok(rebased) = applied.rebase_anchor(anchor, snapshot) {
                updated.push(rebased);
            }
        }
        // Record every edited region's line in the new snapshot. Phase 8-8-4: the lines that
        // already carry an anchor are kept in a set, so a transaction with thousands of
        // changes (indent / comment of a whole document) is not quadratic (same result as
        // scanning `updated` for each change).
        let mut marked: std::collections::BTreeSet<LineIndex> = updated
            .iter()
            .filter_map(|a| snapshot.byte_to_line(a.position).ok())
            .collect();
        for change in &applied.changes {
            let pos = change.after.start;
            if let Ok(line) = snapshot.byte_to_line(pos)
                && !marked.contains(&line)
                && let Ok(lr) = snapshot.line_range(line, false)
                && let Ok(anchor) = snapshot.anchor(lr.start, AnchorAffinity::Before)
            {
                marked.insert(line);
                updated.push(anchor);
            }
        }
        updated.sort_by_key(|a| a.position);
        self.anchors = updated;
    }

    pub fn lines(&self, snapshot: &Snapshot) -> Vec<LineIndex> {
        let mut out: Vec<LineIndex> = self
            .anchors
            .iter()
            .filter_map(|a| snapshot.byte_to_line(a.position).ok())
            .collect();
        out.sort();
        out.dedup();
        out
    }

    pub fn next(&self, snapshot: &Snapshot, current: LineIndex) -> Option<LineIndex> {
        let lines = self.lines(snapshot);
        lines
            .iter()
            .copied()
            .find(|&l| l > current)
            .or_else(|| lines.first().copied())
    }

    pub fn previous(&self, snapshot: &Snapshot, current: LineIndex) -> Option<LineIndex> {
        let lines = self.lines(snapshot);
        lines
            .iter()
            .rev()
            .copied()
            .find(|&l| l < current)
            .or_else(|| lines.last().copied())
    }

    pub fn clear(&mut self) {
        self.anchors.clear();
    }
}

// ---------------------------------------------------------------------------
// S48: Keymap export
// ---------------------------------------------------------------------------

pub fn format_keymap_report(bindings: &[(CommandId, String, &'static str)]) -> String {
    let mut out = String::from("# Momiji Editor Keymap\n\nCommand\tShortcut\tOrigin\n");
    for (cmd, key, origin) in bindings {
        out.push_str(&format!("{}\t{key}\t{origin}\n", cmd.key()));
    }
    out
}

// ---------------------------------------------------------------------------
// S61: Offline help and version information
// ---------------------------------------------------------------------------

pub fn format_version_and_help(japanese: bool) -> String {
    let ver = env!("CARGO_PKG_VERSION");
    if japanese {
        format!(
            "Momiji Editor（モミジエディタ） v{ver}\n\
             ライセンス: Apache-2.0\n\
             動作モード: 完全オフライン（ネットワーク送信なし）\n\n\
             【主なショートカット】\n\
             - Cmd+F: 検索パネル（現在文書の簡易Grep：一致行/非一致行抽出を含む）\n\
             - Cmd+Option+F: 置換パネル\n\
             - Cmd+Shift+F: フォルダGrep\n\
             - Cmd+L: 指定行へ移動\n\
             - F2 / Shift+F2 / Cmd+F2: 次/前のブックマーク・ブックマーク切替\n\
             - Cmd+Shift+D: 行複製 / Option+Up,Down: 行移動\n\
             - Cmd+,: 設定・キーバインドパネル\n\n\
             【正規表現の仕様】\n\
             - Rust regex 1.13.2（線形時間・ReDoS耐性）を使用。\n\
             - 後方参照（\\1）および先読み/後読み（(?=...) 等）は非対応でエラー表示されます。\n"
        )
    } else {
        format!(
            "Momiji Editor v{ver}\n\
             License: Apache-2.0\n\
             Mode: Fully offline (zero network traffic)\n\n\
             [Key Shortcuts]\n\
             - Cmd+F: Find panel (includes in-document Simple Grep: Extract Matching / Non-Matching)\n\
             - Cmd+Option+F: Replace panel\n\
             - Cmd+Shift+F: Folder Grep\n\
             - Cmd+L: Go to Line\n\
             - F2 / Shift+F2 / Cmd+F2: Next/Previous/Toggle Bookmark\n\
             - Cmd+Shift+D: Duplicate Line / Option+Up,Down: Move Line\n\
             - Cmd+,: Settings & Keymap panel\n\n\
             [Regex Notes]\n\
             - Uses Rust regex 1.13.2 (linear-time, ReDoS-safe).\n\
             - Backreferences (\\1) and lookaround ((?=...)) are unsupported and rejected safely.\n"
        )
    }
}

#[cfg(test)]
mod phase_8_8_3_recent_tests {
    use super::RecentAndFavorites;
    use std::path::PathBuf;

    #[test]
    fn recent_entries_are_unique_and_removable_one_by_one() {
        // On Windows `/tmp` has no drive yet and is stored with one.
        let abs = |p: &str| std::path::absolute(p).unwrap();
        let mut rf = RecentAndFavorites::default();
        rf.record_recent(abs("/tmp/a.txt"));
        rf.record_recent(abs("/tmp/b.txt"));
        // The same file again moves to the top instead of duplicating.
        rf.record_recent(abs("/tmp/a.txt"));
        assert_eq!(rf.recent(), &[abs("/tmp/a.txt"), abs("/tmp/b.txt")]);
        // A relative spelling is stored as an absolute path (lexically, no file access).
        rf.record_recent(PathBuf::from("rel.txt"));
        assert!(rf.recent()[0].is_absolute());
        assert!(rf.remove_recent(&abs("/tmp/b.txt")));
        assert!(!rf.remove_recent(&abs("/tmp/b.txt")));
        assert_eq!(rf.recent().len(), 2);
        rf.clear_recent();
        assert!(rf.recent().is_empty());
    }
}
