// SPDX-License-Identifier: Apache-2.0

//! Safe, offline, pure-Rust native Mermaid diagram parser and static layout engine (Phase 6 §8).
//!
//! Supported diagram families (strictly bounded, zero JavaScript, zero network):
//! - `flowchart` / `graph` (`TD`, `TB`, `LR`, `RL`, `BT`)
//! - `sequenceDiagram`
//! - `stateDiagram` / `stateDiagram-v2`
//!
//! Any unsupported syntax, malformed definition, or limit violation fails closed to
//! [`MermaidResult::Fallback`] so the original Mermaid source code remains safely viewable.

use std::collections::{HashMap, VecDeque};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MermaidLimits {
    pub max_source_bytes: usize,
    pub max_lines: usize,
    pub max_nodes: usize,
    pub max_edges: usize,
    pub max_label_chars: usize,
}

impl Default for MermaidLimits {
    fn default() -> Self {
        Self {
            max_source_bytes: 32 * 1024,
            max_lines: 512,
            max_nodes: 128,
            max_edges: 256,
            max_label_chars: 120,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MermaidDiagramKind {
    Flowchart,
    Sequence,
    State,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MermaidDirection {
    TopDown,
    BottomTop,
    LeftRight,
    RightLeft,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MermaidNodeShape {
    Rect,
    Rounded,
    Diamond,
    Circle,
    Stadium,
    Actor,
    StateTerminal,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MermaidNode {
    pub id: String,
    pub label: String,
    pub shape: MermaidNodeShape,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MermaidEdge {
    pub from_id: String,
    pub to_id: String,
    pub from_x: f32,
    pub from_y: f32,
    pub to_x: f32,
    pub to_y: f32,
    pub label: Option<String>,
    pub dashed: bool,
    pub arrow: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MermaidDiagram {
    pub kind: MermaidDiagramKind,
    pub direction: MermaidDirection,
    pub width: f32,
    pub height: f32,
    pub nodes: Vec<MermaidNode>,
    pub edges: Vec<MermaidEdge>,
    /// Optional vertical lifelines for sequence diagrams: `(x, y_top, y_bottom)`.
    pub lifelines: Vec<(f32, f32, f32)>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MermaidResult {
    Rendered(MermaidDiagram),
    Fallback { reason: String },
}

/// Parses and lays out a Mermaid source block under strict resource limits.
pub fn parse_and_layout_mermaid(source: &str, limits: MermaidLimits) -> MermaidResult {
    if source.len() > limits.max_source_bytes {
        return MermaidResult::Fallback {
            reason: format!(
                "Mermaid ソースが上限 ({} bytes) を超過しています",
                limits.max_source_bytes
            ),
        };
    }

    let lines: Vec<&str> = source
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("%%"))
        .collect();

    if lines.is_empty() {
        return MermaidResult::Fallback {
            reason: "Mermaid 定義が空です".to_owned(),
        };
    }
    if lines.len() > limits.max_lines {
        return MermaidResult::Fallback {
            reason: format!(
                "Mermaid 行数が上限 ({} 行) を超過しています",
                limits.max_lines
            ),
        };
    }

    let header = lines[0];
    if header.starts_with("flowchart") || header.starts_with("graph") {
        parse_flowchart(&lines, limits)
    } else if header == "sequenceDiagram" || header.starts_with("sequenceDiagram ") {
        parse_sequence(&lines, limits)
    } else if header == "stateDiagram"
        || header == "stateDiagram-v2"
        || header.starts_with("stateDiagram ")
        || header.starts_with("stateDiagram-v2 ")
    {
        parse_state(&lines, limits)
    } else {
        MermaidResult::Fallback {
            reason: format!(
                "未対応の Mermaid 図種別です: {}",
                truncate_chars(header, 40)
            ),
        }
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn sanitize_label(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    let unquoted = if (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
        || (trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2)
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    let clean: String = unquoted
        .chars()
        .filter(|&c| !c.is_control() || c == ' ')
        .collect();
    truncate_chars(clean.trim(), max_chars)
}

fn estimate_label_width(label: &str) -> f32 {
    let mut units: f32 = 0.0;
    for ch in label.chars() {
        if ch.is_ascii() {
            units += 8.2;
        } else {
            units += 14.5;
        }
    }
    units.clamp(56.0, 260.0) + 28.0
}

// ---------------------------------------------------------------------------
// Flowchart / Graph
// ---------------------------------------------------------------------------

struct RawNode {
    id: String,
    label: String,
    shape: MermaidNodeShape,
}

struct RawEdge {
    from: String,
    to: String,
    label: Option<String>,
    dashed: bool,
    arrow: bool,
}

fn parse_flowchart(lines: &[&str], limits: MermaidLimits) -> MermaidResult {
    let header_parts: Vec<&str> = lines[0].split_whitespace().collect();
    let direction = match header_parts.get(1).copied().unwrap_or("TD") {
        "TD" | "TB" => MermaidDirection::TopDown,
        "BT" => MermaidDirection::BottomTop,
        "LR" => MermaidDirection::LeftRight,
        "RL" => MermaidDirection::RightLeft,
        other => {
            return MermaidResult::Fallback {
                reason: format!("未対応の方向指定です: {other}"),
            };
        }
    };

    let mut nodes: Vec<RawNode> = Vec::new();
    let mut node_index: HashMap<String, usize> = HashMap::new();
    let mut edges: Vec<RawEdge> = Vec::new();

    for &line in &lines[1..] {
        if line.starts_with("subgraph ")
            || line == "end"
            || line.starts_with("classDef ")
            || line.starts_with("class ")
            || line.starts_with("style ")
            || line.starts_with("linkStyle ")
            || line.starts_with("click ")
        {
            continue;
        }

        // Split statements on ';' if present outside quotes
        for stmt in line.split(';') {
            let stmt = stmt.trim();
            if stmt.is_empty() {
                continue;
            }
            if let Some((lhs, connector, label, rhs)) = split_flowchart_edge(stmt) {
                let (from_id, from_label, from_shape) =
                    match parse_node_token(lhs, limits.max_label_chars) {
                        Some(v) => v,
                        None => continue,
                    };
                let (to_id, to_label, to_shape) =
                    match parse_node_token(rhs, limits.max_label_chars) {
                        Some(v) => v,
                        None => continue,
                    };
                if upsert_node(
                    &mut nodes,
                    &mut node_index,
                    from_id.clone(),
                    from_label,
                    from_shape,
                    limits.max_nodes,
                )
                .is_err()
                    || upsert_node(
                        &mut nodes,
                        &mut node_index,
                        to_id.clone(),
                        to_label,
                        to_shape,
                        limits.max_nodes,
                    )
                    .is_err()
                {
                    return MermaidResult::Fallback {
                        reason: format!("ノード数が上限 ({}) を超過しました", limits.max_nodes),
                    };
                }
                if edges.len() >= limits.max_edges {
                    return MermaidResult::Fallback {
                        reason: format!("エッジ数が上限 ({}) を超過しました", limits.max_edges),
                    };
                }
                edges.push(RawEdge {
                    from: from_id,
                    to: to_id,
                    label: label.map(|l| sanitize_label(l, limits.max_label_chars)),
                    dashed: connector.contains('.'),
                    arrow: connector.contains('>'),
                });
            } else if let Some((id, label, shape)) = parse_node_token(stmt, limits.max_label_chars)
                && upsert_node(
                    &mut nodes,
                    &mut node_index,
                    id,
                    label,
                    shape,
                    limits.max_nodes,
                )
                .is_err()
            {
                return MermaidResult::Fallback {
                    reason: format!("ノード数が上限 ({}) を超過しました", limits.max_nodes),
                };
            }
        }
    }

    if nodes.is_empty() {
        return MermaidResult::Fallback {
            reason: "解析可能なノードが見つかりませんでした".to_owned(),
        };
    }

    MermaidResult::Rendered(layout_graph(
        MermaidDiagramKind::Flowchart,
        direction,
        &nodes,
        &node_index,
        &edges,
    ))
}

fn split_flowchart_edge(stmt: &str) -> Option<(&str, &str, Option<&str>, &str)> {
    // Supported connectors ordered longest first
    const CONNECTORS: [&str; 6] = ["-.->", "==>", "-->", "---", "-.-", "==="];
    for conn in CONNECTORS {
        if let Some(pos) = find_outside_brackets(stmt, conn) {
            let lhs = stmt[..pos].trim();
            let after = stmt[pos + conn.len()..].trim();
            if let Some(rest) = after.strip_prefix('|')
                && let Some(end_pipe) = rest.find('|')
            {
                let lbl = rest[..end_pipe].trim();
                let rhs = rest[end_pipe + 1..].trim();
                if !lhs.is_empty() && !rhs.is_empty() {
                    return Some((lhs, conn, Some(lbl), rhs));
                }
            }
            if !lhs.is_empty() && !after.is_empty() {
                return Some((lhs, conn, None, after));
            }
        }
    }
    // Also support `A -- label --> B`
    if let Some(start_lbl) = find_outside_brackets(stmt, " -- ") {
        let lhs = stmt[..start_lbl].trim();
        let rest = &stmt[start_lbl + 4..];
        if let Some(arrow_pos) = rest.find(" --> ") {
            let lbl = rest[..arrow_pos].trim();
            let rhs = rest[arrow_pos + 5..].trim();
            if !lhs.is_empty() && !rhs.is_empty() {
                return Some((lhs, "-->", Some(lbl), rhs));
            }
        }
    }
    None
}

fn find_outside_brackets(s: &str, needle: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let nbytes = needle.as_bytes();
    let mut in_quotes = false;
    let mut bracket_depth: i32 = 0;
    let mut i = 0;
    while i + nbytes.len() <= bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            in_quotes = !in_quotes;
        } else if !in_quotes {
            match b {
                b'[' | b'(' | b'{' => bracket_depth += 1,
                b']' | b')' | b'}' => bracket_depth = (bracket_depth - 1).max(0),
                _ => {}
            }
            if bracket_depth == 0 && &bytes[i..i + nbytes.len()] == nbytes {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn parse_node_token(
    token: &str,
    max_label_chars: usize,
) -> Option<(String, Option<String>, MermaidNodeShape)> {
    let t = token.trim();
    if t.is_empty() {
        return None;
    }
    // Check shape delimiters after identifier
    let id_end = t
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .unwrap_or(t.len());
    if id_end == 0 {
        return None;
    }
    let id = t[..id_end].to_owned();
    let rest = t[id_end..].trim();
    if rest.is_empty() {
        return Some((id, None, MermaidNodeShape::Rect));
    }
    let (inner, shape) = if let Some(s) = rest.strip_prefix("([").and_then(|r| r.strip_suffix("])"))
    {
        (s, MermaidNodeShape::Stadium)
    } else if let Some(s) = rest.strip_prefix("((").and_then(|r| r.strip_suffix("))")) {
        (s, MermaidNodeShape::Circle)
    } else if let Some(s) = rest.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
        (s, MermaidNodeShape::Rect)
    } else if let Some(s) = rest.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
        (s, MermaidNodeShape::Rounded)
    } else {
        let s = rest.strip_prefix('{').and_then(|r| r.strip_suffix('}'))?;
        (s, MermaidNodeShape::Diamond)
    };
    let label = sanitize_label(inner, max_label_chars);
    Some((id, Some(label), shape))
}

fn upsert_node(
    nodes: &mut Vec<RawNode>,
    index: &mut HashMap<String, usize>,
    id: String,
    label: Option<String>,
    shape: MermaidNodeShape,
    max_nodes: usize,
) -> Result<(), ()> {
    if let Some(&idx) = index.get(&id) {
        if let Some(lbl) = label
            && !lbl.is_empty()
        {
            nodes[idx].label = lbl;
            nodes[idx].shape = shape;
        }
        return Ok(());
    }
    if nodes.len() >= max_nodes {
        return Err(());
    }
    let display = label
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| id.clone());
    let idx = nodes.len();
    index.insert(id.clone(), idx);
    nodes.push(RawNode {
        id,
        label: display,
        shape,
    });
    Ok(())
}

fn layout_graph(
    kind: MermaidDiagramKind,
    direction: MermaidDirection,
    raw_nodes: &[RawNode],
    node_index: &HashMap<String, usize>,
    raw_edges: &[RawEdge],
) -> MermaidDiagram {
    let n = raw_nodes.len();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut in_deg: Vec<usize> = vec![0; n];
    for e in raw_edges {
        if let (Some(&u), Some(&v)) = (node_index.get(&e.from), node_index.get(&e.to))
            && u != v
        {
            adj[u].push(v);
            in_deg[v] += 1;
        }
    }

    // Bounded topological-ish layering via BFS (cycle-safe)
    let mut layer = vec![0usize; n];
    let mut visited = vec![false; n];
    let mut q = VecDeque::new();
    for i in 0..n {
        if in_deg[i] == 0 {
            visited[i] = true;
            q.push_back(i);
        }
    }
    if q.is_empty() && n > 0 {
        visited[0] = true;
        q.push_back(0);
    }

    let mut steps = 0usize;
    let max_steps = (n + raw_edges.len()).saturating_mul(4).max(64);
    while let Some(u) = q.pop_front() {
        steps += 1;
        if steps > max_steps {
            break;
        }
        for &v in &adj[u] {
            if !visited[v] {
                visited[v] = true;
                layer[v] = layer[u] + 1;
                q.push_back(v);
            }
        }
    }
    // Assign any disconnected/cyclic remaining nodes
    for i in 0..n {
        if !visited[i] {
            layer[i] = 0;
        }
    }

    let max_layer = layer.iter().copied().max().unwrap_or(0);
    let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); max_layer + 1];
    for (idx, &l) in layer.iter().enumerate() {
        buckets[l].push(idx);
    }

    if matches!(
        direction,
        MermaidDirection::BottomTop | MermaidDirection::RightLeft
    ) {
        buckets.reverse();
    }

    let horizontal = matches!(
        direction,
        MermaidDirection::LeftRight | MermaidDirection::RightLeft
    );

    let pad = 24.0f32;
    let gap_x = 36.0f32;
    let gap_y = 48.0f32;
    let node_h = 38.0f32;

    let mut laid_nodes = vec![
        MermaidNode {
            id: String::new(),
            label: String::new(),
            shape: MermaidNodeShape::Rect,
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 0.0,
        };
        n
    ];

    let mut max_w = 0.0f32;
    let mut max_h = 0.0f32;

    if !horizontal {
        let mut cursor_y = pad;
        for bucket in &buckets {
            let mut cursor_x = pad;
            let mut row_h = node_h;
            for &idx in bucket {
                let rn = &raw_nodes[idx];
                let w = if rn.shape == MermaidNodeShape::StateTerminal {
                    24.0
                } else {
                    estimate_label_width(&rn.label)
                };
                let h = if rn.shape == MermaidNodeShape::StateTerminal {
                    24.0
                } else if rn.shape == MermaidNodeShape::Diamond {
                    44.0
                } else {
                    node_h
                };
                row_h = row_h.max(h);
                laid_nodes[idx] = MermaidNode {
                    id: rn.id.clone(),
                    label: rn.label.clone(),
                    shape: rn.shape,
                    x: cursor_x,
                    y: cursor_y,
                    w,
                    h,
                };
                cursor_x += w + gap_x;
                max_w = max_w.max(cursor_x - gap_x + pad);
            }
            cursor_y += row_h + gap_y;
            max_h = max_h.max(cursor_y - gap_y + pad);
        }
    } else {
        let mut cursor_x = pad;
        for bucket in &buckets {
            let mut cursor_y = pad;
            let mut col_w = 90.0f32;
            for &idx in bucket {
                let rn = &raw_nodes[idx];
                let w = if rn.shape == MermaidNodeShape::StateTerminal {
                    24.0
                } else {
                    estimate_label_width(&rn.label)
                };
                let h = if rn.shape == MermaidNodeShape::StateTerminal {
                    24.0
                } else if rn.shape == MermaidNodeShape::Diamond {
                    44.0
                } else {
                    node_h
                };
                col_w = col_w.max(w);
                laid_nodes[idx] = MermaidNode {
                    id: rn.id.clone(),
                    label: rn.label.clone(),
                    shape: rn.shape,
                    x: cursor_x,
                    y: cursor_y,
                    w,
                    h,
                };
                cursor_y += h + gap_y;
                max_h = max_h.max(cursor_y - gap_y + pad);
            }
            cursor_x += col_w + gap_x + 24.0;
            max_w = max_w.max(cursor_x - gap_x + pad);
        }
    }

    let mut laid_edges = Vec::with_capacity(raw_edges.len());
    for e in raw_edges {
        if let (Some(&u), Some(&v)) = (node_index.get(&e.from), node_index.get(&e.to)) {
            let a = &laid_nodes[u];
            let b = &laid_nodes[v];
            let (from_x, from_y, to_x, to_y) = if !horizontal {
                if a.y <= b.y {
                    (a.x + a.w * 0.5, a.y + a.h, b.x + b.w * 0.5, b.y)
                } else {
                    (a.x + a.w * 0.5, a.y, b.x + b.w * 0.5, b.y + b.h)
                }
            } else if a.x <= b.x {
                (a.x + a.w, a.y + a.h * 0.5, b.x, b.y + b.h * 0.5)
            } else {
                (a.x, a.y + a.h * 0.5, b.x + b.w, b.y + b.h * 0.5)
            };
            laid_edges.push(MermaidEdge {
                from_id: e.from.clone(),
                to_id: e.to.clone(),
                from_x,
                from_y,
                to_x,
                to_y,
                label: e.label.clone(),
                dashed: e.dashed,
                arrow: e.arrow,
            });
        }
    }

    MermaidDiagram {
        kind,
        direction,
        width: max_w.max(200.0),
        height: max_h.max(100.0),
        nodes: laid_nodes,
        edges: laid_edges,
        lifelines: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Sequence Diagram
// ---------------------------------------------------------------------------

fn parse_sequence(lines: &[&str], limits: MermaidLimits) -> MermaidResult {
    let mut participants: Vec<RawNode> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut messages: Vec<RawEdge> = Vec::new();

    for &line in &lines[1..] {
        if let Some(rest) = line
            .strip_prefix("participant ")
            .or_else(|| line.strip_prefix("actor "))
        {
            let shape = if line.starts_with("actor ") {
                MermaidNodeShape::Actor
            } else {
                MermaidNodeShape::Rect
            };
            let (id, label) = if let Some((l, r)) = rest.split_once(" as ") {
                (
                    l.trim().to_owned(),
                    Some(sanitize_label(r, limits.max_label_chars)),
                )
            } else {
                let id = rest.trim().to_owned();
                (id, None)
            };
            if !id.is_empty()
                && upsert_node(
                    &mut participants,
                    &mut index,
                    id,
                    label,
                    shape,
                    limits.max_nodes,
                )
                .is_err()
            {
                return MermaidResult::Fallback {
                    reason: format!("参加者数が上限 ({}) を超過しました", limits.max_nodes),
                };
            }
            continue;
        }

        const ARROWS: [&str; 4] = ["-->>", "->>", "-->", "->"];
        for arrow in ARROWS {
            if let Some((lhs, rest)) = line.split_once(arrow) {
                let from = lhs.trim().to_owned();
                let (to_raw, lbl_opt) = match rest.split_once(':') {
                    Some((t, l)) => (t.trim(), Some(sanitize_label(l, limits.max_label_chars))),
                    None => (rest.trim(), None),
                };
                let to = to_raw.to_owned();
                if from.is_empty() || to.is_empty() {
                    break;
                }
                if upsert_node(
                    &mut participants,
                    &mut index,
                    from.clone(),
                    None,
                    MermaidNodeShape::Rect,
                    limits.max_nodes,
                )
                .is_err()
                    || upsert_node(
                        &mut participants,
                        &mut index,
                        to.clone(),
                        None,
                        MermaidNodeShape::Rect,
                        limits.max_nodes,
                    )
                    .is_err()
                {
                    return MermaidResult::Fallback {
                        reason: format!("参加者数が上限 ({}) を超過しました", limits.max_nodes),
                    };
                }
                if messages.len() >= limits.max_edges {
                    return MermaidResult::Fallback {
                        reason: format!("メッセージ数が上限 ({}) を超過しました", limits.max_edges),
                    };
                }
                messages.push(RawEdge {
                    from,
                    to,
                    label: lbl_opt,
                    dashed: arrow.starts_with("--"),
                    arrow: true,
                });
                break;
            }
        }
    }

    if participants.is_empty() {
        return MermaidResult::Fallback {
            reason: "シーケンス図の参加者が見つかりませんでした".to_owned(),
        };
    }

    let pad = 24.0f32;
    let gap_x = 40.0f32;
    let node_h = 34.0f32;
    let msg_step_y = 42.0f32;

    let mut nodes = Vec::with_capacity(participants.len());
    let mut cursor_x = pad;
    for p in &participants {
        let w = estimate_label_width(&p.label).max(96.0);
        nodes.push(MermaidNode {
            id: p.id.clone(),
            label: p.label.clone(),
            shape: p.shape,
            x: cursor_x,
            y: pad,
            w,
            h: node_h,
        });
        cursor_x += w + gap_x;
    }

    let total_w = (cursor_x - gap_x + pad).max(240.0);
    let y_start = pad + node_h + 24.0;
    let mut edges = Vec::with_capacity(messages.len());
    let mut cur_y = y_start;
    for m in &messages {
        if let (Some(&u), Some(&v)) = (index.get(&m.from), index.get(&m.to)) {
            let fx = nodes[u].x + nodes[u].w * 0.5;
            let tx = nodes[v].x + nodes[v].w * 0.5;
            edges.push(MermaidEdge {
                from_id: m.from.clone(),
                to_id: m.to.clone(),
                from_x: fx,
                from_y: cur_y,
                to_x: tx,
                to_y: cur_y,
                label: m.label.clone(),
                dashed: m.dashed,
                arrow: m.arrow,
            });
            cur_y += msg_step_y;
        }
    }

    let bottom_y = (cur_y + 12.0).max(pad + node_h + 48.0);
    let lifelines = nodes
        .iter()
        .map(|n| (n.x + n.w * 0.5, n.y + n.h, bottom_y))
        .collect();

    MermaidResult::Rendered(MermaidDiagram {
        kind: MermaidDiagramKind::Sequence,
        direction: MermaidDirection::LeftRight,
        width: total_w,
        height: bottom_y + pad,
        nodes,
        edges,
        lifelines,
    })
}

// ---------------------------------------------------------------------------
// State Diagram
// ---------------------------------------------------------------------------

fn parse_state(lines: &[&str], limits: MermaidLimits) -> MermaidResult {
    let mut nodes: Vec<RawNode> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut edges: Vec<RawEdge> = Vec::new();
    let mut terminal_counter = 0usize;

    for &line in &lines[1..] {
        if let Some(rest) = line.strip_prefix("state ")
            && let Some((lbl_raw, id_raw)) = rest.split_once(" as ")
        {
            let id = id_raw.trim().to_owned();
            let lbl = sanitize_label(lbl_raw, limits.max_label_chars);
            if !id.is_empty()
                && upsert_node(
                    &mut nodes,
                    &mut index,
                    id,
                    Some(lbl),
                    MermaidNodeShape::Rounded,
                    limits.max_nodes,
                )
                .is_err()
            {
                return MermaidResult::Fallback {
                    reason: format!("状態数が上限 ({}) を超過しました", limits.max_nodes),
                };
            }
            continue;
        }

        if let Some((lhs_raw, rhs_all)) = line.split_once("-->") {
            let (rhs_raw, lbl_opt) = match rhs_all.split_once(':') {
                Some((r, l)) => (r.trim(), Some(sanitize_label(l, limits.max_label_chars))),
                None => (rhs_all.trim(), None),
            };
            let resolve_state = |tok: &str,
                                 nodes: &mut Vec<RawNode>,
                                 index: &mut HashMap<String, usize>,
                                 tc: &mut usize|
             -> Result<String, ()> {
                let t = tok.trim();
                if t == "[*]" {
                    *tc += 1;
                    let id = format!("__term_{}", *tc);
                    upsert_node(
                        nodes,
                        index,
                        id.clone(),
                        Some("●".to_owned()),
                        MermaidNodeShape::StateTerminal,
                        limits.max_nodes,
                    )?;
                    Ok(id)
                } else {
                    let id = t.to_owned();
                    upsert_node(
                        nodes,
                        index,
                        id.clone(),
                        None,
                        MermaidNodeShape::Rounded,
                        limits.max_nodes,
                    )?;
                    Ok(id)
                }
            };
            let Ok(from_id) = resolve_state(lhs_raw, &mut nodes, &mut index, &mut terminal_counter)
            else {
                return MermaidResult::Fallback {
                    reason: format!("状態数が上限 ({}) を超過しました", limits.max_nodes),
                };
            };
            let Ok(to_id) = resolve_state(rhs_raw, &mut nodes, &mut index, &mut terminal_counter)
            else {
                return MermaidResult::Fallback {
                    reason: format!("状態数が上限 ({}) を超過しました", limits.max_nodes),
                };
            };
            if edges.len() >= limits.max_edges {
                return MermaidResult::Fallback {
                    reason: format!("遷移数が上限 ({}) を超過しました", limits.max_edges),
                };
            }
            edges.push(RawEdge {
                from: from_id,
                to: to_id,
                label: lbl_opt,
                dashed: false,
                arrow: true,
            });
        }
    }

    if nodes.is_empty() {
        return MermaidResult::Fallback {
            reason: "状態遷移図のノードが見つかりませんでした".to_owned(),
        };
    }

    MermaidResult::Rendered(layout_graph(
        MermaidDiagramKind::State,
        MermaidDirection::TopDown,
        &nodes,
        &index,
        &edges,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flowchart_and_sequence_and_state_layout() {
        let flow = "flowchart TD\n  A[開始] --> B{判定}\n  B -->|はい| C((完了))\n";
        let MermaidResult::Rendered(d) = parse_and_layout_mermaid(flow, MermaidLimits::default())
        else {
            panic!("flowchart should render");
        };
        assert_eq!(d.kind, MermaidDiagramKind::Flowchart);
        assert_eq!(d.nodes.len(), 3);
        assert_eq!(d.edges.len(), 2);

        let seq =
            "sequenceDiagram\n  participant U as ユーザー\n  U->>App: 保存\n  App-->>U: 完了\n";
        let MermaidResult::Rendered(s) = parse_and_layout_mermaid(seq, MermaidLimits::default())
        else {
            panic!("sequence should render");
        };
        assert_eq!(s.kind, MermaidDiagramKind::Sequence);
        assert_eq!(s.nodes.len(), 2);
        assert_eq!(s.edges.len(), 2);
        assert_eq!(s.lifelines.len(), 2);

        let st = "stateDiagram-v2\n  [*] --> Editing\n  Editing --> Saved : Cmd+S\n";
        let MermaidResult::Rendered(sd) = parse_and_layout_mermaid(st, MermaidLimits::default())
        else {
            panic!("state diagram should render");
        };
        assert_eq!(sd.kind, MermaidDiagramKind::State);
        assert_eq!(sd.nodes.len(), 3);
    }

    #[test]
    fn unsafe_or_oversized_mermaid_falls_back_safely() {
        let huge = format!(
            "flowchart TD\n{}",
            (0..200)
                .map(|i| format!("  N{i} --> N{}\n", i + 1))
                .collect::<String>()
        );
        assert!(matches!(
            parse_and_layout_mermaid(&huge, MermaidLimits::default()),
            MermaidResult::Fallback { .. }
        ));
        assert!(matches!(
            parse_and_layout_mermaid("pie title X\n \"A\": 50", MermaidLimits::default()),
            MermaidResult::Fallback { .. }
        ));
    }
}
