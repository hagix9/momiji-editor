// SPDX-License-Identifier: Apache-2.0

//! Revision-tracked document bookmarks (S37).

use momiji_core::{Anchor, AnchorAffinity, Applied, EditError, LineIndex, Snapshot};

#[derive(Clone, Debug, Default)]
pub struct Bookmarks {
    anchors: Vec<Anchor>,
}

impl Bookmarks {
    pub fn toggle(&mut self, snapshot: &Snapshot, line: LineIndex) -> Result<bool, EditError> {
        let pos = snapshot.line_range(line, false)?.start;
        if let Some(idx) = self
            .anchors
            .iter()
            .position(|a| snapshot.byte_to_line(a.position).ok() == Some(line))
        {
            self.anchors.remove(idx);
            return Ok(false);
        }
        let anchor = snapshot.anchor(pos, AnchorAffinity::Before)?;
        self.anchors.push(anchor);
        self.anchors.sort_by_key(|a| a.position);
        Ok(true)
    }

    pub fn rebase(&mut self, applied: &Applied, snapshot: &Snapshot) {
        let mut updated = Vec::with_capacity(self.anchors.len());
        for anchor in self.anchors.drain(..) {
            if let Ok(rebased) = applied.rebase_anchor(anchor, snapshot) {
                let line = snapshot.byte_to_line(rebased.position).ok();
                if !updated
                    .iter()
                    .any(|a: &Anchor| snapshot.byte_to_line(a.position).ok() == line)
                {
                    updated.push(rebased);
                }
            }
        }
        updated.sort_by_key(|a| a.position);
        self.anchors = updated;
    }

    /// Phase 8-10-1: the same bookmarks at the positions `map` gives them in `snapshot` (the
    /// text an external reload brings); a line is marked once.
    pub(crate) fn remapped(
        &self,
        snapshot: &Snapshot,
        map: impl Fn(momiji_core::BytePos) -> momiji_core::BytePos,
    ) -> Self {
        let mut lines = std::collections::BTreeSet::new();
        for anchor in &self.anchors {
            if let Ok(line) = snapshot.byte_to_line(map(anchor.position)) {
                lines.insert(line);
            }
        }
        Self {
            anchors: lines
                .into_iter()
                .filter_map(|line| {
                    let start = snapshot.line_range(line, false).ok()?.start;
                    snapshot.anchor(start, AnchorAffinity::Before).ok()
                })
                .collect(),
        }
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

    /// Returns `(line, preview_text)` for every bookmarked line in order (S37).
    pub fn list_entries(&self, snapshot: &Snapshot) -> Vec<(LineIndex, String)> {
        self.lines(snapshot)
            .into_iter()
            .map(|line| {
                let text = snapshot
                    .line_range(line, false)
                    .and_then(|r| snapshot.text(r))
                    .unwrap_or_default();
                (line, text)
            })
            .collect()
    }

    /// Bookmarks every line matching `query` (S37 pattern bookmarking).
    pub fn set_by_pattern(
        &mut self,
        snapshot: &Snapshot,
        query: &momiji_core::SearchQuery,
    ) -> Result<usize, momiji_core::SearchError> {
        let extracted = query.extract_lines(
            snapshot,
            None,
            momiji_core::ExtractMode::MatchingLines,
            50_000,
            usize::MAX,
            None,
        )?;
        let mut added = 0usize;
        for entry in extracted.lines {
            let line = entry.line;
            if !self
                .anchors
                .iter()
                .any(|a| snapshot.byte_to_line(a.position).ok() == Some(line))
            {
                let pos = snapshot.line_range(line, false)?.start;
                let anchor = snapshot.anchor(pos, AnchorAffinity::Before)?;
                self.anchors.push(anchor);
                added += 1;
            }
        }
        self.anchors.sort_by_key(|a| a.position);
        Ok(added)
    }
}
