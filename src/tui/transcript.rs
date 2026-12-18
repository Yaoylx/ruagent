//! The transcript entry model: one row pipeline for drawing, measuring,
//! scrolling and (P5) hit-testing/copying. Every entry carries its own
//! layout cache keyed by `(width, theme_rev, revision)`; rows are the
//! ONLY text the conversation pane ever paints (plan §3.3–§3.6).

use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::theme::Palette;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct EntryId(pub u64);

pub(super) struct Entry {
    pub id: EntryId,
    pub kind: EntryKind,
    /// The original text (unsanitized): `/copy` and code extraction use it.
    pub source: String,
    /// Sanitized display text.
    pub text: String,
    /// Archive tag (e.g. 未提交的回复): any streaming kind can carry one.
    pub tag: Option<&'static str>,
    pub expanded: bool,
    /// Any content/visibility change bumps this; the row-index generation
    /// hashes it so an equal-height replacement still invalidates
    /// selections (plan §3.6).
    pub revision: u64,
    /// The host-assigned display identity of the streamed message this
    /// row renders: deltas/continuations/completions
    /// of one block all address THIS row by id — never by text, kind or
    /// position. `None` for user/notice/tool/history rows and for events
    /// without display identity (legacy producers).
    pub message_id: Option<crate::host::MessageId>,
    /// True while the host may still write to this row (streamed or
    /// detached, unconfirmed). Completions and deliberate archives
    /// (failure/retry/stop) clear it; a resync drops in-flight rows but
    /// never an archived or finished one.
    pub in_flight: bool,
    pub layout: Option<EntryLayout>,
}

pub(super) struct EntryLayout {
    pub width: u16,
    pub theme_rev: u64,
    pub revision: u64,
    pub rows: Vec<Row>,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct LiveKey {
    pub run_id: String,
    pub turn_id: u64,
    pub call_id: String,
}

#[derive(Clone)]
pub(super) struct ToolCard {
    /// Live cards only; history-replayed cards have `None` and can never
    /// be matched (or overwritten) by a live event.
    pub live: Option<LiveKey>,
    #[allow(dead_code)] // P5 copy/inspect reads the call id
    pub call_id: String,
    pub name: String,
    pub args_preview: String,
    pub args_truncated: bool,
    /// `task <id>` suffix for worker-tool history rows.
    pub task_id: Option<String>,
    pub phase: ToolPhase,
}

#[derive(Clone)]
pub(super) enum ToolPhase {
    Proposed,
    Running,
    Finished {
        outcome: crate::event::ToolOutcome,
        elapsed_ms: u64,
        output_chars: usize,
        output: Option<crate::event::ToolOutputPreview>,
    },
    /// Live card the turn ended before finishing.
    Unfinished,
    /// History row: `None` means no result was persisted.
    Replayed {
        result: Option<ReplayResult>,
    },
}

#[derive(Clone)]
pub(super) struct ReplayResult {
    pub preview: String,
    pub truncated: bool,
    pub is_error: bool,
}

#[derive(Clone)]
pub(super) enum EntryKind {
    User,
    Answer,
    Thinking { commentary: bool, hidden: bool },
    Refusal,
    Tool(ToolCard),
    Notice(NoticeLevel),
    Json,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NoticeLevel {
    Info,
    Warning,
    Error,
}

// ---------------------------------------------------------------- rows

/// One visual row of the conversation pane. `decor` never enters copy;
/// `spans` are the copyable content with per-span copy rules.
#[derive(Clone)]
pub(super) struct Row {
    pub origin: RowOrigin,
    pub decor: Vec<Span<'static>>,
    pub decor_width: u16,
    pub spans: Vec<RowSpan>,
    /// Row-level background fill: when set, the conversation renderer
    /// paints this color across the row's full heart width before the
    /// spans (user-message band, code well). `None` leaves the canvas.
    pub bg: Option<ratatui::style::Color>,
    /// Columns the background fill extends LEFT of the decor end
    /// (user-message band 3, code well 1). Zero for plain rows.
    pub bg_bleed: u16,
    /// The next row continues this logical line: copy joins without a
    /// newline.
    #[allow(dead_code)] // P5 selection joins on this
    pub soft_wrap: bool,
    pub copy: RowCopy,
    #[allow(dead_code)] // P5 mouse hit-testing reads the target
    pub target: Option<RowTarget>,
    /// Which graphemes of the logical line this visual row covers
    /// (anchor restore, plan §3.6).
    pub graphemes: std::ops::Range<u32>,
}

impl Row {
    /// One blank spacing row — paragraph separation in the splice of
    /// a streamed prefix+tail (markdown render_stream).
    pub(super) fn blank() -> Self {
        Self {
            origin: RowOrigin {
                segment: 0,
                line: 0,
                grapheme: 0,
            },
            decor: Vec::new(),
            decor_width: 0,
            spans: vec![RowSpan {
                span: Span::raw(""),
                copy: SpanCopy::Text,
                width: 0,
            }],
            bg: None,
            bg_bleed: 0,
            soft_wrap: false,
            copy: RowCopy::Spans,
            target: None,
            graphemes: 0..0,
        }
    }
}

#[derive(Clone)]
pub(super) struct RowSpan {
    pub span: Span<'static>,
    pub copy: SpanCopy,
    /// Display width of this span's content in cells.
    pub width: u16,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SpanCopy {
    Text,
    Skip,
    /// Copy as a fixed replacement once when any cell is selected:
    /// an expanded tab copies back as `\t`.
    As(&'static str),
}

#[derive(Clone, PartialEq)]
pub(super) enum RowCopy {
    Spans,
    /// Nothing copied, no newline contributed (grid lines, "还有 N 行").
    Skip,
    /// One visual row of a table logical row; when the selection covers
    /// the whole logical row's content the group yields one TSV line.
    TableRow {
        group: u32,
        cells: std::sync::Arc<Vec<String>>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RowTarget {
    ToggleFold,
    ShowMore,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct RowOrigin {
    pub segment: u32,
    pub line: u32,
    pub grapheme: u32,
}

/// One logical line before soft wrapping: the markdown pipeline and the
/// plain-text renderers both produce these; `wrap_line` splits them.
pub(super) struct LgLine {
    pub spans: Vec<(Span<'static>, SpanCopy)>,
    pub copy: RowCopy,
    #[allow(dead_code)] // P5 mouse hit-testing reads the target
    pub target: Option<RowTarget>,
    pub segment: u32,
}

impl LgLine {
    pub(super) fn text(segment: u32, text: impl Into<String>, style: Style) -> Self {
        Self {
            spans: vec![(Span::styled(text.into(), style), SpanCopy::Text)],
            copy: RowCopy::Spans,
            target: None,
            segment,
        }
    }
    pub(super) fn empty(segment: u32) -> Self {
        Self {
            spans: vec![(Span::raw(""), SpanCopy::Text)],
            copy: RowCopy::Spans,
            target: None,
            segment,
        }
    }
}

/// Width-aware soft wrapping (plan §3.5): break after the last space
/// when one fits (the space stays on this row); otherwise break at a
/// grapheme. A grapheme wider than the width becomes a lone `�` row.
/// `SpanCopy::As` units (expanded tabs) are atomic: they never split.
pub(super) fn wrap_line(line: &LgLine, width: u16, origin_line: u32) -> Vec<Row> {
    let width = width.max(1) as usize;
    // Flatten to units: graphemes, except atomic As(_) spans.
    let mut units: Vec<(String, Style, SpanCopy, usize)> = Vec::new();
    for (span, copy) in &line.spans {
        let style = span.style;
        if matches!(copy, SpanCopy::As(_)) {
            units.push((
                span.content.to_string(),
                style,
                *copy,
                UnicodeWidthStr::width(span.content.as_ref()),
            ));
        } else {
            for grapheme in span.content.as_ref().graphemes(true) {
                units.push((
                    grapheme.to_owned(),
                    style,
                    *copy,
                    UnicodeWidthStr::width(grapheme),
                ));
            }
        }
    }
    if units.is_empty() {
        return vec![Row {
            origin: RowOrigin {
                segment: line.segment,
                line: origin_line,
                grapheme: 0,
            },
            decor: Vec::new(),
            decor_width: 0,
            spans: vec![RowSpan {
                span: Span::raw(""),
                copy: SpanCopy::Text,
                width: 0,
            }],
            bg: None,
            bg_bleed: 0,
            soft_wrap: false,
            copy: line.copy.clone(),
            target: line.target,
            graphemes: 0..0,
        }];
    }
    struct Run {
        start: usize,
        end: usize,
    }
    let mut runs: Vec<Run> = Vec::new();
    let mut cur = 0usize;
    let mut curw = 0usize;
    let mut last_space: Option<usize> = None; // grapheme index of last space in run
    let mut i = 0usize;
    while i < units.len() {
        let gw = units[i].3;
        if gw > width {
            if i > cur {
                runs.push(Run { start: cur, end: i });
            }
            runs.push(Run {
                start: i,
                end: i + 1,
            });
            cur = i + 1;
            curw = 0;
            last_space = None;
            i += 1;
            continue;
        }
        if curw > 0 && curw + gw > width {
            if let Some(sp) = last_space
                && sp + 1 > cur
            {
                runs.push(Run {
                    start: cur,
                    end: sp + 1,
                });
                cur = sp + 1;
                curw = 0;
                last_space = None;
                for j in cur..i {
                    curw += units[j].3;
                    if units[j].0 == " " {
                        last_space = Some(j);
                    }
                }
                continue;
            }
            runs.push(Run { start: cur, end: i });
            cur = i;
            curw = 0;
            last_space = None;
            continue;
        }
        curw += gw;
        if units[i].0 == " " {
            last_space = Some(i);
        }
        i += 1;
    }
    if cur < units.len() {
        runs.push(Run {
            start: cur,
            end: units.len(),
        });
    }
    let count = runs.len();
    runs.into_iter()
        .enumerate()
        .map(|(index, run)| {
            let mut spans: Vec<RowSpan> = Vec::new();
            for (text, style, copy, w) in &units[run.start..run.end] {
                let atomic = matches!(copy, SpanCopy::As(_));
                match spans.last_mut() {
                    Some(last) if last.span.style == *style && last.copy == *copy && !atomic => {
                        let merged = format!("{}{}", last.span.content, text);
                        last.span = Span::styled(merged, *style);
                        last.width = last.width.saturating_add(*w as u16);
                    }
                    _ => spans.push(RowSpan {
                        span: Span::styled(text.clone(), *style),
                        copy: *copy,
                        width: *w as u16,
                    }),
                }
            }
            Row {
                origin: RowOrigin {
                    segment: line.segment,
                    line: origin_line,
                    grapheme: run.start as u32,
                },
                decor: Vec::new(),
                decor_width: 0,
                spans,
                bg: None,
                bg_bleed: 0,
                soft_wrap: index + 1 < count,
                copy: line.copy.clone(),
                target: line.target,
                graphemes: run.start as u32..run.end as u32,
            }
        })
        .collect()
}

/// Applies the entry decoration (left bar, indent) to every row:
/// copied never, painted always.
pub(super) fn decorate(rows: &mut [Row], decor: Vec<Span<'static>>, width: u16) {
    if width == 0 && decor.is_empty() {
        return;
    }
    for row in rows {
        // Decoration COMPOSES: an entry-level indent must prepend to —
        // never replace — structural decor the markdown renderer already
        // applied (code block bars, blockquote lines), otherwise closing
        // a fence or quoting loses its left line (review defect).
        if row.decor_width > 0 || !row.decor.is_empty() {
            let mut composed = decor.clone();
            composed.extend(row.decor.iter().cloned());
            row.decor = composed;
            row.decor_width += width;
        } else {
            row.decor = decor.clone();
            row.decor_width = width;
        }
    }
}

// ------------------------------------------------------------ row index

pub(super) enum RowRef {
    Separator(EntryId),
    Row(EntryId, usize),
}

/// Global row numbers across the pane. Separators count; a rebuild
/// hashes every entry's revision, so same-height content replacement
/// still bumps the generation (plan §3.6).
pub(super) struct RowIndex {
    pub starts: Vec<usize>,
    pub ids: std::collections::HashMap<EntryId, usize>,
    pub lens: Vec<usize>,
    pub total: usize,
    pub generation: u64,
}

impl RowIndex {
    pub(super) fn empty() -> Self {
        Self {
            starts: Vec::new(),
            ids: std::collections::HashMap::new(),
            lens: Vec::new(),
            total: 0,
            generation: 0,
        }
    }

    pub(super) fn build(entries: &[Entry], generation: u64) -> Self {
        let mut starts = Vec::with_capacity(entries.len());
        let mut lens = Vec::with_capacity(entries.len());
        let mut ids = std::collections::HashMap::with_capacity(entries.len());
        let mut total = 0usize;
        for (index, entry) in entries.iter().enumerate() {
            if index > 0 && !adjacent_tools(entries, index) {
                total += 1; // separator row
            }
            ids.insert(entry.id, index);
            starts.push(total);
            let len = entry.layout.as_ref().map_or(0, |l| l.rows.len());
            lens.push(len);
            total += len;
        }
        Self {
            starts,
            ids,
            lens,
            total,
            generation,
        }
    }

    /// A fingerprint over entry identities, row counts and revisions.
    #[allow(dead_code)] // tests exercise it; P5 selection invalidation will call it
    pub(super) fn fingerprint(entries: &[Entry]) -> u64 {
        Self::prefix_fingerprint(entries, entries.len(), entries.len() as u64)
    }

    pub(super) fn prefix_fingerprint(entries: &[Entry], prefix_len: usize, salt: u64) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        salt.hash(&mut hasher);
        for entry in entries.iter().take(prefix_len) {
            entry.id.0.hash(&mut hasher);
            entry.revision.hash(&mut hasher);
            entry
                .layout
                .as_ref()
                .map_or(0, |l| l.rows.len())
                .hash(&mut hasher);
        }
        hasher.finish()
    }

    pub(super) fn row_at(&self, entries: &[Entry], global: usize) -> Option<RowRef> {
        if entries.is_empty() || global >= self.total {
            return None;
        }
        // The index is a snapshot: entries may have grown since it was
        // built (batched input processes several events before the
        // next relayout). Indexing past `starts` would panic, so the
        // binary search is confined to the snapshotted prefix — rows
        // of newer entries simply resolve to `None` until the next
        // frame rebuilds the index.
        let mut lo = 0usize;
        let mut hi = entries.len().min(self.starts.len());
        while lo + 1 < hi {
            let mid = (lo + hi) / 2;
            if self.starts[mid] <= global {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        if global < self.starts[lo] {
            return Some(RowRef::Separator(entries[lo].id));
        }
        let local = global - self.starts[lo];
        if local < self.lens[lo] {
            return Some(RowRef::Row(entries[lo].id, local));
        }
        entries.get(lo + 1).map(|next| RowRef::Separator(next.id))
    }
}

fn adjacent_tools(entries: &[Entry], index: usize) -> bool {
    matches!(entries[index].kind, EntryKind::Tool(_))
        && index > 0
        && matches!(entries[index - 1].kind, EntryKind::Tool(_))
}

// ------------------------------------------------------------- selection

/// Extracts copy text for a selection over global rows. `a`/`b` are
/// `(global_row, content_column)` endpoints in display cells, already
/// ordered. Table groups covered in full collapse to one TSV line each;
/// `Skip` rows contribute nothing at all, separators yield empty lines,
/// and soft-wrapped continuations join without a newline (plan §5.4.5).
#[allow(dead_code)] // P5 mouse selection copies through this; tests cover it now
pub(super) fn select(
    entries: &[Entry],
    index: &RowIndex,
    a: (usize, u16),
    b: (usize, u16),
) -> String {
    let mut lines: Vec<(String, bool)> = Vec::new();
    let mut tables_done: std::collections::HashSet<u32> = std::collections::HashSet::new();
    for global in a.0..=b.0 {
        match index.row_at(entries, global) {
            Some(RowRef::Separator(_)) => lines.push((String::new(), false)),
            Some(RowRef::Row(id, local)) => {
                let Some(&ei) = index.ids.get(&id) else {
                    continue;
                };
                let Some(layout) = entries[ei].layout.as_ref() else {
                    continue;
                };
                let Some(row) = layout.rows.get(local) else {
                    continue;
                };
                if matches!(row.copy, RowCopy::Skip) {
                    continue;
                }
                let col_start = if global == a.0 { a.1 } else { 0 };
                let col_end = if global == b.0 { b.1 } else { u16::MAX };
                if let Some(text) = row_copy_text(row, col_start, col_end, &mut tables_done) {
                    lines.push((text, row.soft_wrap));
                }
            }
            None => continue,
        }
    }
    join_copy_lines(&lines)
}

/// Row-level selection extraction over any uniform row list (the
/// worker detail pane has no entry index): the same copy rules as
/// `select` — TSV groups collapse on full coverage, `Skip` rows
/// contribute nothing, soft-wraps join without newlines. There are no
/// separators here, so uncovered rows are simply empty.
pub(super) fn select_rows(rows: &[Row], a: (usize, u16), b: (usize, u16)) -> String {
    let mut lines: Vec<(String, bool)> = Vec::new();
    let mut tables_done: std::collections::HashSet<u32> = std::collections::HashSet::new();
    for global in a.0..=b.0.min(rows.len().saturating_sub(1)) {
        let Some(row) = rows.get(global) else {
            continue;
        };
        if matches!(row.copy, RowCopy::Skip) {
            continue;
        }
        let col_start = if global == a.0 { a.1 } else { 0 };
        let col_end = if global == b.0 { b.1 } else { u16::MAX };
        if let Some(text) = row_copy_text(row, col_start, col_end, &mut tables_done) {
            lines.push((text, row.soft_wrap));
        }
    }
    join_copy_lines(&lines)
}

/// One row's copy text for the `[col_start, col_end]` cell range:
/// `None` when a fully-covered table row already emitted its TSV line
/// or the row copies nothing; the per-span grapheme math lives here
/// alone so entries and detail rows share it exactly.
fn row_copy_text(
    row: &Row,
    col_start: u16,
    col_end: u16,
    tables_done: &mut std::collections::HashSet<u32>,
) -> Option<String> {
    if let RowCopy::TableRow { group, cells } = &row.copy {
        let row_width: u16 = row.spans.iter().map(|span| span.width).sum();
        let full = col_start == 0 && col_end >= row_width.saturating_sub(1) && row_width > 0;
        if full {
            if tables_done.insert(*group) {
                return Some(cells.join("\t"));
            }
            return None;
        }
    }
    let mut x = 0u16;
    let mut text = String::new();
    for span in &row.spans {
        let span_end = x.saturating_add(span.width);
        if col_end >= x && col_start < span_end {
            match span.copy {
                SpanCopy::Skip => {}
                SpanCopy::As(fixed) => text.push_str(fixed),
                SpanCopy::Text => {
                    text.push_str(&span_slice(span, x, col_start, col_end));
                }
            }
        }
        x = span_end;
    }
    Some(text)
}

fn join_copy_lines(lines: &[(String, bool)]) -> String {
    let mut out = String::new();
    let mut prev_soft = false;
    for (n, (text, soft)) in lines.iter().enumerate() {
        if n > 0 && !prev_soft {
            out.push('\n');
        }
        out.push_str(text);
        prev_soft = *soft;
    }
    out
}

/// The selected characters of one span: a double-width grapheme is
/// taken whole when either of its cells is inside the selection.
fn span_slice(span: &RowSpan, base_x: u16, col_start: u16, col_end: u16) -> String {
    if col_start <= base_x && col_end >= base_x.saturating_add(span.width).saturating_sub(1) {
        return span.span.content.to_string();
    }
    let mut out = String::new();
    let mut x = base_x;
    for grapheme in span.span.content.as_ref().graphemes(true) {
        let w = UnicodeWidthStr::width(grapheme) as u16;
        let end = x.saturating_add(w.max(1));
        if col_end >= x && col_start < end {
            out.push_str(grapheme);
        }
        x = end;
    }
    out
}

// ---------------------------------------------------------------- anchor

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Anchor {
    pub entry: EntryId,
    pub segment: u32,
    pub line: u32,
    pub grapheme: u32,
}

/// The anchor for the current viewport top: the row at `first_row`,
/// or — for a separator — the first row of the entry it precedes.
pub(super) fn anchor_at(entries: &[Entry], index: &RowIndex, first_row: usize) -> Option<Anchor> {
    let (id, local) = match index.row_at(entries, first_row) {
        Some(RowRef::Row(id, local)) => (id, local),
        Some(RowRef::Separator(id)) => (id, 0),
        None => return None,
    };
    let &ei = index.ids.get(&id)?;
    let row = entries[ei].layout.as_ref()?.rows.get(local)?;
    Some(Anchor {
        entry: id,
        segment: row.origin.segment,
        line: row.origin.line,
        grapheme: row.origin.grapheme,
    })
}

/// Restores the viewport top after a relayout: the row containing the
/// anchor grapheme on its logical line; the largest line at or below it
/// otherwise; the entry's first visible row as the final fallback (plan
/// §3.6). `None` when the entry is gone — the caller clamps instead.
pub(super) fn restore_anchor(
    entries: &[Entry],
    index: &RowIndex,
    anchor: &Anchor,
) -> Option<usize> {
    let &ei = index.ids.get(&anchor.entry)?;
    let layout = entries[ei].layout.as_ref()?;
    let start = *index.starts.get(ei)?;
    for (local, row) in layout.rows.iter().enumerate() {
        if row.origin.segment == anchor.segment
            && row.origin.line == anchor.line
            && row.graphemes.contains(&anchor.grapheme)
        {
            return Some(start + local);
        }
    }
    let mut best: Option<usize> = None;
    let mut best_line = 0u32;
    for (local, row) in layout.rows.iter().enumerate() {
        if row.origin.segment != anchor.segment || row.origin.line > anchor.line {
            continue;
        }
        if row.graphemes.contains(&anchor.grapheme) || row.graphemes.start == anchor.grapheme {
            if best.is_none() || row.origin.line >= best_line {
                best = Some(local);
                best_line = row.origin.line;
            }
        }
    }
    if let Some(local) = best {
        return Some(start + local);
    }
    Some(start)
}

// ------------------------------------------------------------ constructors

impl Entry {
    pub(super) fn new(id: EntryId, kind: EntryKind, source: String) -> Self {
        let text = super::state::sanitize(&source);
        Self {
            id,
            kind,
            source,
            text,
            tag: None,
            expanded: false,
            revision: 0,
            message_id: None,
            in_flight: false,
            layout: None,
        }
    }
}

pub(super) enum IconTone {
    Success,
    Neutral,
    Danger,
    Accent,
}

/// `✓`/`▪`/`✗` icon for a tool outcome (plan §5.1.3).
pub(super) fn outcome_icon(outcome: &crate::event::ToolOutcome) -> (&'static str, IconTone) {
    use crate::event::ToolOutcome as O;
    match outcome {
        O::Succeeded => ("✓", IconTone::Success),
        O::Stopped | O::Abandoned => ("▪", IconTone::Neutral),
        _ => ("✗", IconTone::Danger),
    }
}

pub(super) fn outcome_label(outcome: &crate::event::ToolOutcome) -> &'static str {
    use crate::event::ToolOutcome as O;
    match outcome {
        O::Succeeded => "成功",
        O::InvalidArguments => "参数无效",
        O::ExecutionFailed => "执行失败",
        O::UnknownTool => "未知工具",
        O::Denied => "已拒绝",
        O::Stopped => "未执行（已停止）",
        O::Abandoned => "已放到后台，输出未保存",
    }
}

/// `12秒` / `3分05秒` / `1时02分` (plan §4.6).
pub(super) fn format_elapsed_ms(ms: u64) -> String {
    let seconds = ms / 1000;
    if seconds < 60 {
        // Sub-second precision for fast tools — a bare `0秒` for a
        // 230ms read erases the difference the design's own example
        // (`0.2 秒`) keeps.
        if ms < 1000 {
            return format!("{:.1}秒", ms as f64 / 1000.0);
        }
        return format!("{seconds}秒");
    }
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;
    if hours > 0 {
        format!("{hours}时{minutes:02}分")
    } else {
        format!("{minutes}分{secs:02}秒")
    }
}

// --------------------------------------------------------- entry layout

/// Lays out one entry into rows at `width` columns (already minus the
/// scrollbar column). Pure; the cache decision lives in `Ui`.
pub(super) fn layout_entry(entry: &Entry, width: u16, palette: &Palette) -> Vec<Row> {
    let mut rows = Vec::new();
    if let Some(tag) = entry.tag {
        let mut tag_rows = wrap_line(
            &LgLine::text(0, tag, Style::default().fg(palette.faint)),
            width,
            0,
        );
        for row in &mut tag_rows {
            row.copy = RowCopy::Skip;
        }
        rows.append(&mut tag_rows);
    }
    let body = match &entry.kind {
        EntryKind::User => {
            // The `› ` decor with its leading padding cell consumes
            // three columns of EVERY row, and §5.2 mandates ONE padding
            // cell at the band's RIGHT edge as well — text wraps at
            // width − 3 (left decor) − 1 (right padding) or trailing
            // glyphs would sit inside the padding column.
            let wrap_w = width.saturating_sub(4).max(1);
            let mut rows = plain_rows(
                &entry.text,
                wrap_w,
                1,
                Style::default().fg(palette.fg_primary),
                RowCopy::Spans,
                None,
            );
            // The slightly-darker paper band (§5.2): the whole row
            // carries bg_surface; the renderer fills the heart width.
            for row in &mut rows {
                row.bg = Some(palette.bg_surface);
                row.bg_bleed = 3;
            }
            rows
        }
        EntryKind::Answer | EntryKind::Json => {
            // The entry decoration indents three columns plus one
            // right padding column: the markdown pipeline's width
            // budget is the content width minus both.
            super::markdown::render(&entry.source, width.saturating_sub(4).max(1), palette)
        }
        EntryKind::Thinking { commentary, hidden } => {
            let label = if *commentary { "说明" } else { "思考" };
            if *hidden {
                let mut rows = plain_rows(
                    "[加密的思考内容，不可显示]",
                    width.saturating_sub(6).max(1),
                    1,
                    Style::default()
                        .fg(palette.faint)
                        .add_modifier(Modifier::ITALIC),
                    RowCopy::Spans,
                    None,
                );
                thinking_body_indent(&mut rows);
                rows
            } else if !entry.expanded {
                let line_count = entry.text.lines().count();
                let live = entry.tag.is_none() && entry.text.is_empty();
                let mut rows = wrap_line(
                    &LgLine {
                        spans: if live {
                            vec![(
                                Span::styled(
                                    format!("▾ ∴ {label}中"),
                                    Style::default().fg(palette.fg_secondary),
                                ),
                                SpanCopy::Skip,
                            )]
                        } else {
                            vec![
                                (
                                    Span::styled(
                                        "▸ ".to_owned(),
                                        Style::default().fg(palette.muted),
                                    ),
                                    SpanCopy::Skip,
                                ),
                                (
                                    Span::styled(
                                        format!("∴ {label}"),
                                        Style::default().fg(palette.fg_secondary),
                                    ),
                                    SpanCopy::Skip,
                                ),
                                (
                                    Span::styled(
                                        format!("  {line_count} 行"),
                                        Style::default().fg(palette.muted),
                                    ),
                                    SpanCopy::Skip,
                                ),
                            ]
                        },
                        copy: RowCopy::Skip,
                        target: Some(RowTarget::ToggleFold),
                        segment: 0,
                    },
                    width.saturating_sub(2).max(1),
                    0,
                );
                if live || (!entry.text.is_empty() && entry.tag.is_none()) {
                    let mut tail = plain_rows(
                        &tail_lines(&entry.text, 2),
                        width.saturating_sub(6).max(1),
                        1,
                        Style::default()
                            .fg(palette.faint)
                            .add_modifier(Modifier::ITALIC),
                        RowCopy::Spans,
                        None,
                    );
                    thinking_body_indent(&mut tail);
                    rows.append(&mut tail);
                }
                rows
            } else {
                let mut rows = plain_rows(
                    &entry.text,
                    width.saturating_sub(6).max(1),
                    1,
                    Style::default()
                        .fg(palette.faint)
                        .add_modifier(Modifier::ITALIC),
                    RowCopy::Spans,
                    None,
                );
                thinking_body_indent(&mut rows);
                rows
            }
        }
        EntryKind::Refusal => plain_rows(
            &entry.text,
            width.saturating_sub(4).max(1),
            1,
            Style::default().fg(palette.danger),
            RowCopy::Spans,
            None,
        ),
        EntryKind::Notice(level) => {
            let style = match level {
                NoticeLevel::Info => Style::default().fg(palette.faint),
                NoticeLevel::Warning => Style::default().fg(palette.warning),
                NoticeLevel::Error => Style::default().fg(palette.danger),
            };
            let mut rows = Vec::new();
            for (n, hard) in entry.text.split('\n').enumerate() {
                // Only the Info level's two blank alignment columns
                // are display-only; the ⚠/✗ MARKERS belong to the
                // message itself and stay in the copied text.
                let (prefix, marker_copy): (&str, SpanCopy) = match level {
                    NoticeLevel::Info => ("  ", SpanCopy::Skip),
                    NoticeLevel::Warning => ("⚠ ", SpanCopy::Text),
                    NoticeLevel::Error => ("✗ ", SpanCopy::Text),
                };
                let line = LgLine {
                    spans: vec![
                        (Span::styled(prefix.to_owned(), style), marker_copy),
                        (Span::styled(hard.to_owned(), style), SpanCopy::Text),
                    ],
                    copy: RowCopy::Spans,
                    target: None,
                    segment: 1,
                };
                rows.extend(wrap_line(&line, width.saturating_sub(2).max(1), n as u32));
            }
            if entry.text.is_empty() {
                rows.extend(wrap_line(
                    &LgLine::empty(1),
                    width.saturating_sub(2).max(1),
                    0,
                ));
            }
            rows
        }
        EntryKind::Tool(card) => tool_rows(card, width, palette, entry.expanded),
    };
    rows.extend(body);
    apply_kind_decor(entry, &mut rows, palette);
    rows
}

fn tail_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines
        .iter()
        .skip(lines.len().saturating_sub(count))
        .copied()
        .collect::<Vec<_>>()
        .join("\n")
}

/// Adds the 4-column line-level indent of thinking bodies: composed
/// decor, prepended before the entry-level one lands on top.
fn thinking_body_indent(rows: &mut [Row]) {
    decorate(rows, vec![Span::raw("    ".to_owned())], 4);
}

/// Plain text laid out by `wrap_line` per hard line.
pub(super) fn plain_rows(
    text: &str,
    width: u16,
    segment: u32,
    style: Style,
    copy: RowCopy,
    target: Option<RowTarget>,
) -> Vec<Row> {
    let mut rows = Vec::new();
    for (n, hard) in text.split('\n').enumerate() {
        let line = LgLine {
            spans: vec![(Span::styled(hard.to_owned(), style), SpanCopy::Text)],
            copy: copy.clone(),
            target,
            segment,
        };
        rows.extend(wrap_line(&line, width, n as u32));
    }
    if text.is_empty() {
        rows.extend(wrap_line(&LgLine::empty(segment), width, 0));
    }
    rows
}

/// The category label of a registered tool name (plan §5.3 — verified
/// against `src/tool/*.rs` `fn name` and the group tests registry).
/// Unknown names — including worker-side tools like `file_edit` — print
/// verbatim; nothing is invented.
pub(super) fn tool_category(name: &str) -> &str {
    match name {
        "file_read" => "读取",
        "search_files" => "检索",
        "list_files" => "列举",
        "context_outline" | "read_context" | "read_delivery" | "search_context" => "上下文",
        "context_status" => "状态",
        "compress_context" => "压缩",
        "working_state_update" => "待办",
        "memory_write" => "记忆",
        "work_agent" => "派工",
        "resume_work_agent" => "续派",
        other => other,
    }
}

/// `3.1k 字` / `640 字` — the output-size format of the design.
fn format_output_chars(chars: usize) -> String {
    if chars >= 1000 {
        let k = chars as f64 / 1000.0;
        format!("{k:.1}k 字")
    } else {
        format!("{chars} 字")
    }
}

fn tool_rows(card: &ToolCard, width: u16, palette: &Palette, expanded: bool) -> Vec<Row> {
    use super::theme::{FOLD_CLOSED, FOLD_OPEN};
    let fold = if expanded { FOLD_OPEN } else { FOLD_CLOSED };
    let (icon, tone) = match &card.phase {
        ToolPhase::Proposed => ("⋯", IconTone::Neutral),
        // No animation anywhere (plan §8): a STATIC accent dot marks the
        // running tool; the status line's real timer proves liveness.
        ToolPhase::Running => ("●", IconTone::Accent),
        ToolPhase::Finished { outcome, .. } => outcome_icon(outcome),
        ToolPhase::Unfinished => ("▪", IconTone::Neutral),
        ToolPhase::Replayed { result } => match result {
            Some(result) if result.is_error => ("✗", IconTone::Danger),
            Some(_) => ("✓", IconTone::Success),
            None => ("▪", IconTone::Neutral),
        },
    };
    let icon_color = match tone {
        IconTone::Success => palette.success,
        IconTone::Neutral => palette.muted,
        IconTone::Danger => palette.danger,
        IconTone::Accent => palette.accent,
    };
    // Layered typesetting (§5.3): icon (semantic), category,
    // args (secondary), metadata (muted), everything flowing
    // inline — nothing is right-aligned and no data is invented.
    let category = tool_category(&card.name).to_owned();
    let mut args = one_line(&card.args_preview);
    if card.args_truncated {
        args.push('…');
    }
    let mut meta: Vec<String> = Vec::new();
    if let Some(task) = &card.task_id {
        meta.push(format!("task {task}"));
    }
    match &card.phase {
        ToolPhase::Running => meta.push("运行中".to_owned()),
        ToolPhase::Finished {
            outcome,
            elapsed_ms,
            output_chars,
            ..
        } => {
            meta.push(format!("输出 {}", format_output_chars(*output_chars)));
            meta.push(format_elapsed_ms(*elapsed_ms));
            if !matches!(outcome, crate::event::ToolOutcome::Succeeded) {
                meta.push(outcome_label(outcome).to_owned());
            }
        }
        ToolPhase::Unfinished => meta.push("未完成".into()),
        ToolPhase::Replayed { result } => match result {
            Some(_) => meta.push("历史".into()),
            None => meta.push("无结果".into()),
        },
        ToolPhase::Proposed => {}
    }
    let mut head_spans: Vec<(Span<'static>, SpanCopy)> = vec![
        (
            Span::styled(format!("{fold} "), Style::default().fg(palette.muted)),
            SpanCopy::Skip,
        ),
        (
            Span::styled(format!("{icon} "), Style::default().fg(icon_color)),
            SpanCopy::Skip,
        ),
        (
            Span::styled(category, Style::default().fg(palette.tool)),
            SpanCopy::Text,
        ),
    ];
    if !args.is_empty() {
        // The separator between copied fields renders as two
        // spaces but copies as a single space — a copied tool title
        // stays usable text instead of fusing fields (A6).
        head_spans.push((Span::raw("  ".to_owned()), SpanCopy::As(" ")));
        head_spans.push((
            Span::styled(args, Style::default().fg(palette.fg_secondary)),
            SpanCopy::Text,
        ));
    }
    if !meta.is_empty() {
        head_spans.push((Span::raw("  ".to_owned()), SpanCopy::As(" ")));
        head_spans.push((
            Span::styled(meta.join("  "), Style::default().fg(palette.muted)),
            SpanCopy::Text,
        ));
    }
    let mut rows = Vec::new();
    let head = LgLine {
        spans: head_spans,
        copy: RowCopy::Spans,
        target: Some(RowTarget::ToggleFold),
        segment: 1,
    };
    rows.extend(wrap_line(&head, width.saturating_sub(2).max(1), 0));
    let preview = match &card.phase {
        ToolPhase::Finished { output, .. } => {
            output.as_ref().map(|o| (o.text.clone(), o.truncated))
        }
        ToolPhase::Replayed { result } => result.as_ref().map(|r| (r.preview.clone(), r.truncated)),
        _ => None,
    };
    if let Some((text, truncated)) = preview {
        let lines: Vec<&str> = text.lines().collect();
        let shown = if expanded {
            lines.len()
        } else {
            lines.len().min(3)
        };
        let body = lines[..shown].join("\n");
        let preview_style = Style::default().fg(palette.muted);
        let mut n = 0u32;
        for (index, hard) in body.split('\n').enumerate() {
            // Indent 4; `⎿` only on the FIRST preview line (§5.3).
            let prefix = if index == 0 { "  ⎿ " } else { "    " };
            let line = LgLine {
                spans: vec![
                    (
                        Span::styled(prefix.to_owned(), preview_style),
                        SpanCopy::Skip,
                    ),
                    (Span::styled(hard.to_owned(), preview_style), SpanCopy::Text),
                ],
                copy: RowCopy::Spans,
                target: None,
                segment: 1,
            };
            rows.extend(wrap_line(&line, width.saturating_sub(2).max(1), 1 + n));
            n += 1;
        }
        let hidden = lines.len().saturating_sub(shown);
        if hidden > 0 && !expanded {
            let more = LgLine {
                spans: vec![(
                    Span::styled(
                        format!("    … 还有 {hidden} 行   Ctrl+O 展开"),
                        Style::default().fg(palette.muted),
                    ),
                    SpanCopy::Skip,
                )],
                copy: RowCopy::Skip,
                target: Some(RowTarget::ShowMore),
                segment: 1,
            };
            rows.extend(wrap_line(&more, width.saturating_sub(2).max(1), 1 + n));
        } else if truncated && expanded {
            let note = LgLine {
                spans: vec![(
                    Span::styled(
                        "    （输出已截断，完整内容在会话记录里）".to_owned(),
                        Style::default().fg(palette.muted),
                    ),
                    SpanCopy::Skip,
                )],
                copy: RowCopy::Skip,
                target: None,
                segment: 1,
            };
            rows.extend(wrap_line(&note, width.saturating_sub(2).max(1), 1 + n));
        }
    }
    rows
}

fn one_line(text: &str) -> String {
    text.split('\n').next().unwrap_or("").to_owned()
}

/// Entry-level decorations (plan §4.4): user bar, answer indent,
/// thinking indent. Decorations never enter copy.
fn apply_kind_decor(entry: &Entry, rows: &mut [Row], palette: &Palette) {
    let (decor, width): (Vec<Span<'static>>, u16) = match &entry.kind {
        EntryKind::User => (
            vec![
                Span::styled(
                    " ".to_owned(),
                    Style::default()
                        .fg(palette.fg_primary)
                        .bg(palette.bg_surface),
                ),
                Span::styled(
                    "› ".to_owned(),
                    Style::default().fg(palette.accent).bg(palette.bg_surface),
                ),
            ],
            3,
        ),
        EntryKind::Answer | EntryKind::Json | EntryKind::Refusal => {
            (vec![Span::raw("   ".to_owned())], 3)
        }
        EntryKind::Thinking { .. } => (vec![Span::raw(" ".to_owned())], 1),
        EntryKind::Tool(_) | EntryKind::Notice(_) => (vec![Span::raw(" ".to_owned())], 1),
    };
    decorate(rows, decor, width);
}

// ---------------------------------------------------------------- tests
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::{ColorDepth, Palette, ThemeMode};

    fn palette() -> Palette {
        Palette::resolve(ThemeMode::Dark, ColorDepth::TrueColor)
    }

    fn make_entry(kind: EntryKind, source: &str, width: u16) -> Entry {
        let mut entry = Entry::new(EntryId(1), kind, source.to_owned());
        entry.text = source.to_owned();
        entry.layout = Some(EntryLayout {
            width,
            theme_rev: 0,
            revision: entry.revision,
            rows: layout_entry(&entry, width, &palette()),
        });
        entry
    }

    /// §8.1 复制模型: decorations never copy; soft-wrapped rows join
    /// without a newline; hard lines keep theirs.
    #[test]
    fn copy_excludes_decor_and_joins_soft_wraps() {
        // A user entry carries the `┃ ` bar decor; a long line wraps.
        let long = "x".repeat(30);
        let entry = make_entry(EntryKind::User, &long, 10);
        let entries = vec![entry];
        let index = RowIndex::build(&entries, 1);
        // Select everything across the wrapped rows.
        let copied = select(&entries, &index, (0, 0), (index.total - 1, u16::MAX));
        assert_eq!(
            copied, long,
            "soft-wrapped rows join into the original line"
        );
        assert!(!copied.contains('┃'), "the decor bar never copies");

        // Two hard lines keep their newline.
        let entry = make_entry(EntryKind::Answer, "line one\n\nline two", 40);
        let entries = vec![entry];
        let index = RowIndex::build(&entries, 1);
        let copied = select(&entries, &index, (0, 0), (index.total - 1, u16::MAX));
        assert_eq!(
            copied, "line one\n\nline two",
            "paragraph break copies with its blank line"
        );
    }

    /// §8.1: a full-width selection of a grid table yields ONE TSV line
    /// per logical row — exact export, never re-wrapped fragments.
    #[test]
    fn table_copy_is_tsv() {
        let md = "| a | b |\n| --- | --- |\n| 1 | 2 |\n";
        let rows = crate::tui::markdown::render(md, 50, &palette());
        let mut entry = Entry::new(EntryId(1), EntryKind::Answer, md.to_owned());
        entry.text = md.to_owned();
        entry.layout = Some(EntryLayout {
            width: 50,
            theme_rev: 0,
            revision: entry.revision,
            rows,
        });
        let entries = vec![entry];
        let index = RowIndex::build(&entries, 1);
        // Select the data row in full.
        for global in 0..index.total {
            if let Some(RowRef::Row(id, local)) = index.row_at(&entries, global) {
                let ei = index.ids[&id];
                let row = &entries[ei].layout.as_ref().unwrap().rows[local];
                if let RowCopy::TableRow { cells, .. } = &row.copy
                    && cells.first().is_some_and(|cell| cell == "1")
                {
                    let copied = select(&entries, &index, (global, 0), (global, u16::MAX));
                    assert_eq!(copied, "1\t2", "one TSV line: {copied:?}");
                    return;
                }
            }
        }
        panic!("no table data row found");
    }

    /// §8.1 锚点: after a width change the viewport lands on the row
    /// containing the anchor grapheme — not merely the entry top.
    #[test]
    fn anchor_survives_width_change() {
        let long = "word ".repeat(60); // 300 cells of wrappable text
        let entry = make_entry(EntryKind::Answer, &long, 40);
        let entries = vec![entry];
        let index = RowIndex::build(&entries, 1);
        // Anchor at some middle row.
        let anchor = anchor_at(&entries, &index, 5).expect("row 5 exists");
        // Now relayout at a different width.
        let mut entry2 = make_entry(EntryKind::Answer, &long, 20);
        entry2.id = anchor.entry;
        let entries2 = vec![entry2];
        let index2 = RowIndex::build(&entries2, 2);
        let restored = restore_anchor(&entries2, &index2, &anchor);
        assert!(restored.is_some(), "the anchor entry still exists");
        // The restored row must be inside the same logical line.
        let global = restored.unwrap();
        if let Some(RowRef::Row(id, local)) = index2.row_at(&entries2, global) {
            let ei = index2.ids[&id];
            let row = &entries2[ei].layout.as_ref().unwrap().rows[local];
            assert_eq!(row.origin.line, anchor.line, "same logical line");
        } else {
            panic!("restored position must be a content row");
        }
    }

    /// §8.1 行号世代: an equal-height replacement still bumps the
    /// generation (the revision feeds the fingerprint).
    #[test]
    fn generation_counts_revisions_not_just_heights() {
        let a = make_entry(EntryKind::Answer, "same height text", 40);
        let mut b = make_entry(EntryKind::Answer, "same height text", 40);
        b.id = a.id;
        // An in-place update bumps the revision — equal text, equal
        // height, still a new generation (plan §3.6).
        b.revision = a.revision + 1;
        let entries = vec![a];
        let g1 = RowIndex::fingerprint(&entries);
        let entries2 = vec![b];
        let g2 = RowIndex::fingerprint(&entries2);
        assert_ne!(
            g1, g2,
            "equal-height replacement must change the fingerprint"
        );
    }

    /// §8.1 耗时格式: `12秒` / `3分05秒` / `1时02分`, no decimals.
    #[test]
    fn elapsed_format_is_chinese_units() {
        assert_eq!(format_elapsed_ms(12_345), "12秒");
        assert_eq!(format_elapsed_ms(185_000), "3分05秒");
        assert_eq!(format_elapsed_ms(3_720_000), "1时02分");
    }

    /// §8.1 工具卡片: a collapsed card with a long output shows the
    /// fold row; the output preview is capped and the "还有 N 行" row
    /// copies nothing.
    #[test]
    fn tool_card_fold_shows_capped_preview() {
        let card = ToolCard {
            live: None,
            call_id: "c1".into(),
            name: "bash".into(),
            args_preview: "ls".into(),
            args_truncated: false,
            task_id: None,
            phase: ToolPhase::Finished {
                outcome: crate::event::ToolOutcome::Succeeded,
                elapsed_ms: 1200,
                output_chars: 100,
                output: Some(crate::event::ToolOutputPreview {
                    text: "l1\nl2\nl3\nl4\nl5".into(),
                    truncated: false,
                }),
            },
        };
        let mut entry = Entry::new(EntryId(1), EntryKind::Tool(card), String::new());
        entry.layout = None;
        let rows = layout_entry(&entry, 60, &palette());
        let texts: Vec<String> = rows
            .iter()
            .map(|row| {
                row.spans
                    .iter()
                    .map(|s| s.span.content.to_string())
                    .collect::<String>()
            })
            .collect();
        assert!(texts.iter().any(|line| line.contains("l3")), "{texts:?}");
        assert!(
            !texts.iter().any(|line| line.trim() == "l4"),
            "collapsed caps at 3 lines: {texts:?}"
        );
        let more = rows.iter().find(|row| {
            matches!(row.copy, RowCopy::Skip)
                && row
                    .spans
                    .iter()
                    .any(|s| s.span.content.contains("还有 2 行"))
        });
        assert!(more.is_some(), "the fold hint row exists: {texts:?}");
        // Expanded shows everything.
        entry.expanded = true;
        let rows = layout_entry(&entry, 60, &palette());
        let texts: Vec<String> = rows
            .iter()
            .map(|row| {
                row.spans
                    .iter()
                    .map(|s| s.span.content.to_string())
                    .collect::<String>()
            })
            .collect();
        assert!(
            texts.iter().any(|line| line.contains("l5")),
            "expanded shows all: {texts:?}"
        );
    }
}
