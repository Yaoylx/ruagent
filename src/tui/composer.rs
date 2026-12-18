//! The input composer (plan §5.2): grapheme-segmented pieces, atomic
//! paste blocks, editing keys, input history with draft preservation,
//! `/` and `@` completion helpers, and the external editor harness.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// One segment of the draft: either exactly ONE grapheme cluster
/// (`G` — enforced by resegmentation, never a partial cluster) or an
/// atomic paste block that editing keys treat as a single unit.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Piece {
    G(String),
    Paste {
        text: std::sync::Arc<str>,
        label: String,
    },
}

impl Piece {
    pub(super) fn text(&self) -> &str {
        match self {
            Piece::G(text) => text,
            Piece::Paste { text, .. } => text,
        }
    }
    fn display_width(&self) -> usize {
        match self {
            Piece::G(text) => UnicodeWidthStr::width(text.as_str()),
            Piece::Paste { label, .. } => UnicodeWidthStr::width(label.as_str()),
        }
    }
}

/// Paste atoms: the threshold uses the NORMALIZED text — grapheme
/// count for characters and logical lines (`\n`-separated).
pub(super) const PASTE_ATOM_LINES: usize = 5;
pub(super) const PASTE_ATOM_CHARS: usize = 400;

pub(super) fn atom_label(lines: usize, chars: usize) -> String {
    if lines > PASTE_ATOM_LINES {
        format!("[粘贴 {lines} 行]")
    } else {
        format!("[粘贴 {chars} 字]")
    }
}

/// The paste normalization: CRLF/CR → LF, tab → four spaces, other
/// control characters dropped (plan §5.2.3).
pub(super) fn normalize_paste(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    for c in normalized.chars() {
        if c == '\t' {
            out.push_str("    ");
        } else if c == '\n' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

fn is_atom(text: &str) -> bool {
    let lines = text.split('\n').count();
    let chars = text.graphemes(true).count();
    lines > PASTE_ATOM_LINES || chars > PASTE_ATOM_CHARS
}

/// Builds pieces from a whole text, applying the paste-atom rule:
/// over the threshold the WHOLE text collapses into one atom.
pub(super) fn pieces_from_text(text: &str) -> Vec<Piece> {
    if text.is_empty() {
        return Vec::new();
    }
    if is_atom(text) {
        let lines = text.split('\n').count();
        let chars = text.graphemes(true).count();
        return vec![Piece::Paste {
            text: text.into(),
            label: atom_label(lines, chars),
        }];
    }
    text.graphemes(true)
        .map(|grapheme| Piece::G(grapheme.to_owned()))
        .collect()
}

pub(super) struct Composer {
    pub(super) pieces: Vec<Piece>,
    /// Piece-index cursor: always at a piece boundary, never inside an
    /// atom (`len` = after the last piece).
    cursor: usize,
    /// The byte offset of `pieces[i]` in the concatenated text,
    /// recomputed after every structural edit. `offsets.len() ==
    /// pieces.len() + 1`; `offsets.last()` is the total byte length.
    offsets: Vec<usize>,
    /// Internal scroll for the visible window (visual rows).
    pub(super) scroll: u16,
    /// Inputs this terminal submitted (newest last).
    pub history: Vec<String>,
    history_pos: Option<usize>,
    /// The pre-recall draft, saved when recall starts and restored
    /// when it walks past the newest entry again (plan §5.2.2).
    draft: Option<Vec<Piece>>,
    /// Bumped on every content/structure change; layout keys on it.
    revision: u64,
}

impl Composer {
    pub(super) fn new() -> Self {
        Self {
            pieces: Vec::new(),
            cursor: 0,
            offsets: vec![0],
            scroll: 0,
            history: Vec::new(),
            history_pos: None,
            draft: None,
            revision: 0,
        }
    }

    // ------------------------------------------------------- inspection

    pub(super) fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }

    /// The cursor as a piece index (tests and layout inspection).
    #[allow(dead_code)]
    pub(super) fn cursor(&self) -> usize {
        self.cursor
    }

    /// The full submitted text — atoms restore their original content.
    pub(super) fn text(&self) -> String {
        let mut out = String::new();
        for piece in &self.pieces {
            out.push_str(piece.text());
        }
        out
    }

    fn recompute_offsets(&mut self) {
        self.offsets.clear();
        let mut acc = 0;
        for piece in &self.pieces {
            self.offsets.push(acc);
            acc += piece.text().len();
        }
        self.offsets.push(acc);
    }

    /// The piece index of the boundary at or before `byte` (rounding
    /// backward: never lands inside an atom).
    fn index_at_byte(&self, byte: usize) -> usize {
        match self.offsets.binary_search(&byte) {
            Ok(index) => index,
            Err(insert) => insert - 1,
        }
    }

    /// The piece index of the boundary at or after `byte` (rounding
    /// forward); atoms in the way step over as one unit.
    fn index_after_byte(&self, byte: usize) -> usize {
        match self.offsets.binary_search(&byte) {
            Ok(index) => index,
            Err(insert) => insert,
        }
    }

    /// The cursor position as a byte offset in `text()`.
    pub(super) fn cursor_byte(&self) -> usize {
        self.offsets[self.cursor]
    }

    // ----------------------------------------------------------- edits

    /// The low-level edit: replaces the byte range `[start, end)` of
    /// the concatenated text with `replacement`. Atoms overlapped even
    /// partially are swallowed whole — they are atomic for every edit.
    /// The longest contiguous G run covering the edit is re-split into
    /// graphemes (plan §5.2.2); the cursor lands on the boundary at or
    /// after the original byte target.
    pub(super) fn replace_bytes(&mut self, start: usize, end: usize, replacement: &str) {
        let total = *self.offsets.last().unwrap_or(&0);
        let mut start = start.min(total);
        let mut end = end.min(total).max(start);
        // Extend over partially overlapped atoms until stable.
        loop {
            let mut extended = false;
            let mut byte = 0;
            for piece in &self.pieces {
                let piece_start = byte;
                let piece_end = byte + piece.text().len();
                byte = piece_end;
                if let Piece::Paste { .. } = piece
                    && piece_start < end
                    && piece_end > start
                    && (piece_start < start || piece_end > end)
                {
                    start = start.min(piece_start);
                    end = end.max(piece_end);
                    extended = true;
                }
            }
            if !extended {
                break;
            }
        }
        // The maximal contiguous G run covering [start, end).
        let mut run_start = start;
        let mut run_end = end;
        {
            let mut byte = 0;
            let mut spans = Vec::with_capacity(self.pieces.len());
            for piece in &self.pieces {
                spans.push((
                    byte,
                    byte + piece.text().len(),
                    matches!(piece, Piece::Paste { .. }),
                ));
                byte += piece.text().len();
            }
            // The run must cover every G piece it OVERLAPS — otherwise
            // the splice below would drop the uncovered part of the
            // piece — and every piece it merely TOUCHES, so combining
            // marks / ZWJ sequences / RI pairs straddling the edit
            // re-pair correctly (plan §5.2.2).
            loop {
                let mut grew = false;
                for &(ps, pe, atom) in &spans {
                    if atom || pe == ps {
                        continue;
                    }
                    let overlaps = ps < run_end && pe > run_start;
                    let touches = pe == run_start || ps == run_end;
                    if (overlaps || touches) && (ps < run_start || pe > run_end) {
                        run_start = run_start.min(ps);
                        run_end = run_end.max(pe);
                        grew = true;
                    }
                }
                if !grew {
                    break;
                }
            }
        }
        // Rebuild the run text locally.
        let whole = self.text();
        let mut local = String::new();
        local.push_str(&whole[run_start..start]);
        local.push_str(replacement);
        local.push_str(&whole[end..run_end]);
        let local_cursor = start - run_start + replacement.len();
        // Re-segment the whole run into single graphemes.
        let mut new_pieces: Vec<Piece> = local
            .graphemes(true)
            .map(|grapheme| Piece::G(grapheme.to_owned()))
            .collect();
        // Drop empty-piece artifacts — a grapheme is never empty.
        new_pieces.retain(|piece| !piece.text().is_empty());
        // Splice: which piece indices did [run_start, run_end) cover?
        let first = self.index_at_byte(run_start);
        let mut last = first;
        while last < self.pieces.len() && self.offsets[last] < run_end {
            last += 1;
        }
        // `last` is the first piece starting at or after run_end; when
        // a piece starts exactly at run_end it is NOT part of the run.
        if last < self.pieces.len() && self.offsets[last] == run_end {
            // untouched — the run ends exactly at its start
        }
        self.pieces.splice(first..last, new_pieces);
        self.recompute_offsets();
        // The cursor lands on the first boundary NOT EARLIER than the
        // original byte position (inside the rebuilt run).
        let target_byte = run_start + local_cursor;
        self.cursor = self.index_after_byte(target_byte).min(self.pieces.len());
        self.revision = self.revision.wrapping_add(1);
    }

    /// Any manual edit ends the history recall (the typed content
    /// survives — only the recall position is forgotten).
    fn end_recall(&mut self) {
        if self.history_pos.is_some() {
            self.history_pos = None;
            self.draft = None;
        }
    }

    pub(super) fn insert_str(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.end_recall();
        let at = self.cursor_byte();
        self.replace_bytes(at, at, text);
    }

    pub(super) fn insert_char(&mut self, c: char) {
        let mut buf = [0u8; 4];
        self.insert_str(c.encode_utf8(&mut buf));
    }

    /// A bracketed paste: normalized, then either one atom (over the
    /// threshold) or plain graphemes (plan §5.2.3).
    pub(super) fn paste(&mut self, raw: &str) {
        self.end_recall();
        let normalized = normalize_paste(raw);
        if normalized.is_empty() {
            return;
        }
        if is_atom(&normalized) {
            let lines = normalized.split('\n').count();
            let chars = normalized.graphemes(true).count();
            let atom = Piece::Paste {
                text: normalized.into(),
                label: atom_label(lines, chars),
            };
            let index = self.cursor;
            self.pieces.insert(index, atom);
            self.recompute_offsets();
            self.cursor = index + 1;
            self.revision = self.revision.wrapping_add(1);
        } else {
            let at = self.cursor_byte();
            self.replace_bytes(at, at, &normalized);
        }
    }

    /// Rebuilds the entire draft from text, applying the atom rule —
    /// submit-failure draft restore and editor write-back (plan §5.2.2).
    pub(super) fn set_text(&mut self, text: &str) {
        self.end_recall();
        self.pieces = pieces_from_text(text);
        self.recompute_offsets();
        self.cursor = self.pieces.len();
        self.scroll = 0;
        self.revision = self.revision.wrapping_add(1);
    }

    /// `/undo` restore: the recovered text goes IN FRONT of the current
    /// draft with a newline separator; the cursor sits at the end of
    /// the restored segment even when it is a single atom (plan §5.2.2).
    pub(super) fn restore_front(&mut self, restored: &str) {
        self.end_recall();
        let mut front = pieces_from_text(restored);
        let count = front.len();
        if !self.pieces.is_empty() {
            front.push(Piece::G("\n".to_owned()));
        }
        front.append(&mut self.pieces);
        self.pieces = front;
        self.recompute_offsets();
        self.cursor = count;
        self.scroll = 0;
        self.revision = self.revision.wrapping_add(1);
    }

    /// Ctrl+U: clears the entire input box (unchanged baseline rule).
    pub(super) fn clear(&mut self) {
        self.end_recall();
        self.pieces.clear();
        self.recompute_offsets();
        self.cursor = 0;
        self.scroll = 0;
        self.revision = self.revision.wrapping_add(1);
    }

    // ------------------------------------------------------ navigation

    pub(super) fn move_left(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
        }
    }

    pub(super) fn move_right(&mut self) {
        if self.cursor < self.pieces.len() {
            self.cursor += 1;
        }
    }

    /// The byte offset of the previous/next word boundary (Unicode
    /// word segmentation), stepping over atoms as units.
    fn word_backward_byte(&self) -> usize {
        let text = self.text();
        let at = self.cursor_byte().min(text.len());
        let mut last = 0;
        for (index, _) in text.split_word_bound_indices() {
            if index < at {
                last = index;
            } else {
                break;
            }
        }
        last
    }

    fn word_forward_byte(&self) -> usize {
        let text = self.text();
        let at = self.cursor_byte().min(text.len());
        for (index, _) in text.split_word_bound_indices() {
            if index > at {
                return index;
            }
        }
        text.len()
    }

    pub(super) fn move_word_left(&mut self) {
        let byte = self.word_backward_byte();
        self.cursor = self.index_at_byte(byte).min(self.pieces.len());
    }

    pub(super) fn move_word_right(&mut self) {
        let byte = self.word_forward_byte();
        self.cursor = self.index_after_byte(byte).min(self.pieces.len());
    }

    /// The byte offset of the logical line start/end around the cursor.
    fn line_edges(&self) -> (usize, usize) {
        let text = self.text();
        let at = self.cursor_byte().min(text.len());
        let start = text[..at].rfind('\n').map_or(0, |index| index + 1);
        let end = text[at..].find('\n').map_or(text.len(), |index| at + index);
        (start, end)
    }

    /// Home/Ctrl+A or End/Ctrl+E: logical line edges, not visual rows.
    pub(super) fn move_line_edge(&mut self, end: bool) {
        let (start, stop) = self.line_edges();
        let byte = if end { stop } else { start };
        self.cursor = self.index_at_byte(byte).min(self.pieces.len());
    }

    // ------------------------------------------------------- deletions

    pub(super) fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.end_recall();
        let start = self.offsets[self.cursor - 1];
        let end = self.offsets[self.cursor];
        self.replace_bytes(start, end, "");
    }

    pub(super) fn delete_forward(&mut self) {
        if self.cursor >= self.pieces.len() {
            return;
        }
        self.end_recall();
        let start = self.offsets[self.cursor];
        let end = self.offsets[self.cursor + 1];
        self.replace_bytes(start, end, "");
    }

    /// Ctrl+W / Alt+Backspace: delete the previous word — an atom in
    /// the way is swallowed whole (plan §5.2.3).
    pub(super) fn delete_word_back(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.end_recall();
        let end = self.cursor_byte();
        let start = self.word_backward_byte();
        if start < end {
            self.replace_bytes(start, end, "");
        }
    }

    /// Ctrl+K: delete to the end of the LOGICAL line.
    pub(super) fn delete_to_line_end(&mut self) {
        self.end_recall();
        let at = self.cursor_byte();
        let (_, stop) = self.line_edges();
        if stop > at {
            self.replace_bytes(at, stop, "");
        }
    }

    // ------------------------------------------------- visual movement

    /// Soft-wrapped layout at `width` (visual rows). Computed fresh —
    /// the draft is short and the caller caches by width+revision.
    pub(super) fn layout(&self, width: usize) -> ComposerLayout {
        let width = width.max(1);
        let mut lines: Vec<Vec<Unit>> = vec![Vec::new()];
        let mut x = 0usize;
        let mut cursor = (0usize, 0usize);
        let mut cursor_found = false;
        for (index, piece) in self.pieces.iter().enumerate() {
            match piece {
                Piece::Paste { .. } => {
                    let w = piece.display_width();
                    if x + w > width && x > 0 {
                        lines.push(Vec::new());
                        x = 0;
                    }
                    // The boundary BEFORE this unit belongs to the row
                    // the unit lands on — the wrap decision comes first.
                    if index == self.cursor && !cursor_found {
                        cursor = (lines.len() - 1, x);
                        cursor_found = true;
                    }
                    lines.last_mut().unwrap().push(Unit {
                        piece: index,
                        text: piece_display(piece),
                        width: w,
                        atom: true,
                    });
                    x += w;
                }
                Piece::G(text) => {
                    if text == "\n" {
                        // The boundary AT the newline itself closes the
                        // row; the row AFTER it starts empty.
                        if index == self.cursor && !cursor_found {
                            cursor = (lines.len() - 1, x);
                            cursor_found = true;
                        }
                        lines.push(Vec::new());
                        x = 0;
                        continue;
                    }
                    let w = piece.display_width();
                    if x + w > width && x > 0 {
                        lines.push(Vec::new());
                        x = 0;
                    }
                    if index == self.cursor && !cursor_found {
                        cursor = (lines.len() - 1, x);
                        cursor_found = true;
                    }
                    lines.last_mut().unwrap().push(Unit {
                        piece: index,
                        text: piece_display(piece),
                        width: w,
                        atom: false,
                    });
                    x += w;
                }
            }
        }
        if !cursor_found {
            cursor = (lines.len() - 1, x);
        }
        // A row filled EXACTLY to the width leaves the cursor at
        // column `width` — outside the text area and, worse, on the
        // continuation cell when the row's last glyph is double-width.
        // The cursor moves to the start of the next visual row, which
        // is where the next keystroke lands anyway.
        if cursor.1 == width {
            cursor = (cursor.0 + 1, 0);
        }
        // Guarantee the cursor row exists for callers that index it.
        while lines.len() <= cursor.0 {
            lines.push(Vec::new());
        }
        ComposerLayout {
            lines,
            cursor_x: cursor.1,
            cursor_y: cursor.0,
        }
    }

    /// Up/Down between VISUAL rows. Returns `None` when the cursor is
    /// already on the first (up) or last (down) visual row — the input
    /// layer turns that into history recall (plan §5.2.4).
    pub(super) fn move_visual(&mut self, width: usize, delta: isize) -> Option<()> {
        let layout = self.layout(width.max(1));
        let target = if delta < 0 {
            if layout.cursor_y == 0 {
                return None;
            }
            layout.cursor_y - 1
        } else {
            if layout.cursor_y + 1 >= layout.lines.len() {
                return None;
            }
            layout.cursor_y + 1
        };
        // Map the target visual row + desired x back to a piece
        // boundary: the unit whose cell range covers x, or the row end.
        let line = &layout.lines[target];
        let mut x = 0usize;
        let desired = layout.cursor_x;
        for unit in line {
            if desired < x + unit.width {
                // Inside this unit: piece boundaries are atomic, so the
                // cursor snaps to the unit's own start boundary.
                self.cursor = unit.piece;
                return Some(());
            }
            x += unit.width;
        }
        // Past the row end (or an empty row): the boundary after the
        // row's last piece — the newline end or the text end.
        self.cursor = match line.last() {
            Some(unit) => (unit.piece + 1).min(self.pieces.len()),
            None => {
                // Empty visual row: it exists only right after a `\n`
                // piece — find it by scanning: the piece index of the
                // first unit of the NEXT non-empty row minus 1.
                let mut boundary = self.pieces.len();
                for next in layout.lines.iter().skip(target + 1) {
                    if let Some(first) = next.first() {
                        boundary = first.piece;
                        break;
                    }
                }
                boundary
            }
        };
        Some(())
    }

    // --------------------------------------------------------- history

    /// Up/Down past the first/last visual row walks the input history:
    /// the draft is saved when recall starts and restored when it
    /// walks past the newest entry again (plan §5.2.4).
    pub(super) fn recall_step(&mut self, delta: isize) {
        if self.history.is_empty() {
            return;
        }
        match (self.history_pos, delta) {
            (None, -1) => {
                self.draft = Some(self.pieces.clone());
                let index = self.history.len() - 1;
                self.history_pos = Some(index);
                let text = self.history[index].clone();
                self.pieces = pieces_from_text(&text);
                self.recompute_offsets();
                self.cursor = self.pieces.len();
                self.revision = self.revision.wrapping_add(1);
            }
            (None, _) => {}
            (Some(index), -1) if index > 0 => {
                let index = index - 1;
                self.history_pos = Some(index);
                let text = self.history[index].clone();
                self.pieces = pieces_from_text(&text);
                self.recompute_offsets();
                self.cursor = self.pieces.len();
                self.revision = self.revision.wrapping_add(1);
            }
            (Some(index), 1) => {
                if index + 1 >= self.history.len() {
                    // Past the newest entry: restore the saved draft.
                    self.history_pos = None;
                    if let Some(draft) = self.draft.take() {
                        self.pieces = draft;
                    } else {
                        self.pieces = Vec::new();
                    }
                    self.recompute_offsets();
                    self.cursor = self.pieces.len();
                    self.revision = self.revision.wrapping_add(1);
                } else {
                    let index = index + 1;
                    self.history_pos = Some(index);
                    let text = self.history[index].clone();
                    self.pieces = pieces_from_text(&text);
                    self.recompute_offsets();
                    self.cursor = self.pieces.len();
                    self.revision = self.revision.wrapping_add(1);
                }
            }
            _ => {}
        }
    }

    /// Recall state after manual edits — true while walking history.
    pub(super) fn recalling(&self) -> bool {
        self.history_pos.is_some()
    }

    /// Ctrl+C step one cancels an active recall and RESTORES the
    /// pre-recall draft (baseline behavior).
    pub(super) fn cancel_recall(&mut self) -> bool {
        if self.history_pos.take().is_some() {
            if let Some(draft) = self.draft.take() {
                self.pieces = draft;
                self.recompute_offsets();
                self.cursor = self.pieces.len();
                self.revision = self.revision.wrapping_add(1);
            }
            true
        } else {
            self.draft = None;
            false
        }
    }

    /// A successful submit: the text enters the history, any recall ends.
    pub(super) fn push_history(&mut self, text: String) {
        self.history.push(text);
        self.history_pos = None;
        self.draft = None;
    }

    #[allow(dead_code)] // layout caching key (P4+ reuse)
    pub(super) fn revision(&self) -> u64 {
        self.revision
    }
}

impl Default for Composer {
    fn default() -> Self {
        Self::new()
    }
}

fn piece_display(piece: &Piece) -> String {
    match piece {
        Piece::G(text) => text.clone(),
        Piece::Paste { label, .. } => label.clone(),
    }
}

/// One display unit of a visual row.
#[derive(Clone)]
pub(super) struct Unit {
    pub piece: usize,
    pub text: String,
    pub width: usize,
    pub atom: bool,
}

#[derive(Clone)]
pub(super) struct ComposerLayout {
    pub lines: Vec<Vec<Unit>>,
    pub cursor_x: usize,
    pub cursor_y: usize,
}

// ------------------------------------------------------- completion

/// The static slash-command table with Chinese descriptions — the full
/// §6.2 set, in display order.
pub(super) const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/help", "命令与快捷键帮助"),
    ("/model", "选择或切换模型（/model <provider> <model_id>）"),
    ("/effort", "选择思考强度"),
    ("/context", "查看上下文占用"),
    ("/memory", "经验管理（/memory dream 发起做梦）"),
    ("/theme", "明暗主题（auto/light/dark/terminal）"),
    ("/mouse", "鼠标开关（on/off）"),
    ("/copy", "复制对话内容"),
    ("/clear", "清空对话与待办"),
    ("/undo", "撤回最新一条消息"),
    ("/history", "重放会话历史"),
    ("/trace", "查看轮次事件（/trace <turn_id>）"),
    ("/stop", "停止当前任务"),
    ("/exit", "退出（client 只断开，后台会话继续）"),
    ("/worker", "worker 管理（/worker help 查看全部）"),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum CompletionKind {
    Slash,
    At,
}

/// One computed completion view (recomputed whenever the draft or the
/// trigger context changes).
#[derive(Clone, Debug)]
pub(super) struct CompletionView {
    pub kind: CompletionKind,
    /// The byte offset where the replaceable token starts (`/` or `@`).
    pub trigger_byte: usize,
    /// The text typed after the trigger up to the cursor.
    pub filter: String,
    /// Candidates in display order (already ranked, capped at 8).
    pub candidates: Vec<String>,
    /// Exact command-name match: the popup shows its description and
    /// Enter submits normally (no candidate replacement, plan §5.2.7).
    pub exact_command: Option<String>,
}

impl CompletionView {
    /// Whether Enter/Tab may accept a candidate right now — with an
    /// exact command name and no other candidate the command submits
    /// normally instead (plan §5.2.7).
    pub(super) fn replaceable(&self) -> bool {
        !self.candidates.is_empty()
    }
}

/// Detects the completion trigger for the current draft/cursor.
/// Slash: the text starts with `/` and nothing before the cursor is
/// whitespace. `@`: a `@` at the text start or after whitespace.
pub(super) fn completion_trigger(
    text: &str,
    cursor_byte: usize,
) -> Option<(CompletionKind, usize, String)> {
    let before = &text[..cursor_byte.min(text.len())];
    // `/` at the very start, no whitespace before the cursor.
    if before.starts_with('/') && !before[1..].chars().any(char::is_whitespace) {
        return Some((CompletionKind::Slash, 0, before[1..].to_owned()));
    }
    // `@` at start or after whitespace: the LAST `@` before the cursor
    // whose predecessor is start/whitespace, with no whitespace in
    // between.
    if let Some(at) = before.rfind('@') {
        let after = &before[at + 1..];
        let preceded = at == 0 || before[..at].chars().last().is_some_and(char::is_whitespace);
        if preceded && !after.chars().any(char::is_whitespace) {
            return Some((CompletionKind::At, at, after.to_owned()));
        }
    }
    None
}

/// Slash candidates: prefix matches first, then substring matches
/// (plan §5.2.7).
pub(super) fn slash_candidates(filter: &str) -> (Vec<String>, Option<String>) {
    let filter = filter.trim_start_matches('/');
    let mut prefix = Vec::new();
    let mut substring = Vec::new();
    let mut exact = None;
    for (command, _) in SLASH_COMMANDS {
        let body = &command[1..];
        if body == filter {
            exact = Some((*command).to_owned());
        }
        if body.starts_with(filter) {
            if body != filter {
                prefix.push((*command).to_owned());
            }
        } else if !filter.is_empty() && body.contains(filter) {
            substring.push((*command).to_owned());
        }
    }
    let mut candidates = prefix;
    candidates.extend(substring);
    candidates.truncate(8);
    (candidates, exact)
}

/// The description line of an exactly-named command.
pub(super) fn slash_description(command: &str) -> Option<&'static str> {
    SLASH_COMMANDS
        .iter()
        .find(|(name, _)| *name == command)
        .map(|(_, description)| *description)
}

/// Case-insensitive subsequence score: lower is better. The file-name
/// prefix hit scores best; then earlier match position; the caller
/// breaks ties by shorter path.
pub(super) fn subsequence_score(query: &str, path: &str) -> Option<(usize, usize)> {
    if query.is_empty() {
        return Some((0, 0));
    }
    let query_lower: String = query.chars().flat_map(char::to_lowercase).collect();
    let query_chars: Vec<char> = query_lower.chars().collect();
    let path_chars: Vec<char> = path.chars().flat_map(char::to_lowercase).collect();
    let mut wanted = query_chars.iter().peekable();
    let mut first_hit = None;
    for (index, c) in path_chars.iter().enumerate() {
        if wanted.peek().is_some_and(|w| **w == *c) {
            if first_hit.is_none() {
                first_hit = Some(index);
            }
            wanted.next();
        }
    }
    if wanted.peek().is_some() {
        return None;
    }
    let first = first_hit?;
    // File-name prefix hit bonus: the basename itself starts with the
    // query (plan §5.2.7 文件名前缀命中加分).
    let basename = path.rsplit('/').next().unwrap_or(path);
    let basename_lower: String = basename.chars().flat_map(char::to_lowercase).collect();
    let prefix_bonus = if basename_lower.starts_with(query_lower.as_str()) {
        0
    } else {
        1
    };
    Some((prefix_bonus, first))
}

/// Ranks `@` candidates: subsequence match, file-name prefix bonus,
/// shorter paths first; at most 8 (plan §5.2.7).
pub(super) fn rank_at_candidates(query: &str, paths: &[String]) -> Vec<String> {
    // Ranking: file-name prefix hit first, then shorter paths, then
    // the earlier match position (plan §5.2.7).
    let mut scored: Vec<((usize, usize, usize), &String)> = paths
        .iter()
        .filter_map(|path| {
            subsequence_score(query, path).map(|(bonus, first)| ((bonus, path.len(), first), path))
        })
        .collect();
    scored.sort_by_key(|(key, _)| *key);
    scored
        .into_iter()
        .take(8)
        .map(|(_, path)| path.clone())
        .collect()
}

// ------------------------------------------------------- file index

/// The workspace root for `@` completion (plan §5.2.7): path plus
/// whether inserted paths may be relative (true for an actual cwd,
/// false for the project-root approximation — absolute paths then).
#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceRoot {
    pub path: std::path::PathBuf,
    pub relative: bool,
}

/// The background file index: a generation-counter rebuild protocol —
/// late results of a superseded generation are dropped, never merged
/// (plan §5.2.7).
pub(super) struct FileIndex {
    pub generation: u64,
    pub root: Option<std::path::PathBuf>,
    pub entries: Vec<String>,
    /// Entries cap reached (20000) vs depth overflow — two different
    /// user-facing messages.
    pub entries_capped: bool,
    pub depth_overflow: bool,
    pub building: bool,
    pub stale: bool,
    pub missing_root: bool,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    receiver: Option<std::sync::mpsc::Receiver<IndexResult>>,
    /// Last root resolution failure text (root unknown / missing).
    pub notice: Option<String>,
}

pub(super) struct IndexResult {
    pub generation: u64,
    pub root: std::path::PathBuf,
    pub entries: Vec<String>,
    pub entries_capped: bool,
    pub depth_overflow: bool,
}

impl Default for FileIndex {
    fn default() -> Self {
        Self {
            generation: 0,
            root: None,
            entries: Vec::new(),
            entries_capped: false,
            depth_overflow: false,
            building: false,
            stale: true,
            missing_root: false,
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            receiver: None,
            notice: None,
        }
    }
}

impl FileIndex {
    /// Invalidates the index (files may have changed): the generation
    /// bumps and any in-flight build is cancelled — its late result
    /// can never be accepted (plan §5.2.7).
    pub(super) fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.cancel
            .store(true, std::sync::atomic::Ordering::Release);
        self.building = false;
        self.receiver = None;
        self.stale = true;
    }

    /// The root changed: same invalidation, plus the root is forgotten.
    pub(super) fn root_changed(&mut self) {
        self.invalidate();
        self.root = None;
    }

    /// Starts a rebuild for `root` when none is in flight; the result
    /// message carries THIS generation and is only accepted while the
    /// generation still matches. `relative` decides whether stored
    /// paths are root-relative or absolute.
    pub(super) fn rebuild(&mut self, root: &WorkspaceRoot) {
        if self.building || !self.stale {
            return;
        }
        self.missing_root = !root.path.is_dir();
        if self.missing_root {
            self.entries.clear();
            self.notice = Some(format!("工作目录不存在：{}", root.path.display()));
            self.stale = false;
            return;
        }
        self.notice = None;
        self.building = true;
        self.root = Some(root.path.clone());
        let generation = self.generation;
        let (sender, receiver) = std::sync::mpsc::channel();
        self.receiver = Some(receiver);
        self.cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel = self.cancel.clone();
        let root_path = root.path.clone();
        let relative = root.relative;
        std::thread::spawn(move || {
            let collected =
                crate::tool::file_walk::collect(&root_path, false, false, true, Some(&cancel));
            let message = match collected {
                Ok((paths, overflow)) => {
                    let entries_capped = paths.len() >= crate::tool::file_walk::MAX_ENTRIES;
                    let mut entries: Vec<String> = paths
                        .iter()
                        .filter_map(|path| {
                            let text = if relative {
                                path.strip_prefix(&root_path)
                                    .ok()
                                    .map(|rel| rel.to_string_lossy().into_owned())
                            } else {
                                Some(path.to_string_lossy().into_owned())
                            }?;
                            Some(if path.is_dir() {
                                format!("{text}/")
                            } else {
                                text
                            })
                        })
                        .collect();
                    entries.retain(|entry| !entry.is_empty());
                    IndexResult {
                        generation,
                        root: root_path.clone(),
                        entries,
                        entries_capped,
                        depth_overflow: overflow && !entries_capped,
                    }
                }
                Err(_) => IndexResult {
                    generation,
                    root: root_path.clone(),
                    entries: Vec::new(),
                    entries_capped: false,
                    depth_overflow: false,
                },
            };
            let _ = sender.send(message);
        });
    }

    /// Accepts a finished build ONLY when its generation is current —
    /// a late result of a superseded root/turn is dropped (plan §5.2.7).
    pub(super) fn poll(&mut self) {
        let Some(receiver) = &self.receiver else {
            return;
        };
        match receiver.try_recv() {
            Ok(result) => {
                self.building = false;
                self.receiver = None;
                if result.generation != self.generation || Some(&result.root) != self.root.as_ref()
                {
                    // Superseded: dropped, never merged.
                    return;
                }
                self.entries = result.entries;
                self.entries_capped = result.entries_capped;
                self.depth_overflow = result.depth_overflow;
                self.stale = false;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.building = false;
                self.receiver = None;
            }
        }
    }

    /// The user-facing truncation notice, if any.
    pub(super) fn truncation_notice(&self) -> Option<&'static str> {
        if self.entries_capped {
            Some("已达上限 20000 个条目")
        } else if self.depth_overflow {
            Some("部分目录超过深度 32，未列出")
        } else {
            None
        }
    }
}

// ------------------------------------------------ external editor

/// `Ctrl+G` preconditions as a pure function (plan §5.2.6): every
/// listed busy state blocks the editor.
pub(super) fn editor_allowed(
    busy: bool,
    host_running: bool,
    lane_normal_busy: bool,
    lane_control_busy: bool,
    overlay_or_selection_open: bool,
    exit_requested: bool,
    quit_after_turn: bool,
) -> bool {
    !(busy
        || host_running
        || lane_normal_busy
        || lane_control_busy
        || overlay_or_selection_open
        || exit_requested
        || quit_after_turn)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn composer(text: &str) -> Composer {
        let mut composer = Composer::new();
        composer.set_text(text);
        composer
    }

    /// §8.1: inserting U+0301 after `e` merges them into ONE grapheme
    /// and the cursor lands after it.
    #[test]
    fn resegment_after_combining_insert() {
        let mut c = composer("e");
        // Cursor is at the end (after `e`); insert the combining mark.
        c.insert_str("\u{0301}");
        assert_eq!(c.pieces.len(), 1, "e + combining mark = one grapheme");
        assert_eq!(c.pieces[0].text(), "e\u{0301}");
        assert_eq!(c.cursor(), 1, "cursor after the merged grapheme");
    }

    /// §8.1: regional indicator pairs re-pair after an insertion in the
    /// middle — the pairing follows Unicode rules.
    #[test]
    fn resegment_regional_indicators() {
        let mut c = composer("🇺🇸🇬🇧");
        assert_eq!(c.pieces.len(), 2, "two flags");
        // Insert ONE regional indicator scalar between the two flags:
        // U S F G B — five scalars re-pair as 🇺🇸 🇫🇬 🇧(unpaired).
        c.cursor = 1;
        c.insert_str("\u{1F1EB}");
        let texts: Vec<String> = c.pieces.iter().map(|p| p.text().to_owned()).collect();
        assert_eq!(
            texts,
            vec![
                "🇺🇸".to_string(),
                "\u{1F1EB}\u{1F1EC}".to_string(),
                "\u{1F1E7}".to_string()
            ],
            "the pairing recomputes across the insertion"
        );
        assert_eq!(c.cursor(), 2, "cursor after the inserted RI's grapheme");
    }

    /// §8.1: deleting the ZWJ inside 👨‍👩‍👧 re-splits the sequence.
    #[test]
    fn resegment_after_zwj_delete() {
        let mut c = composer("👨\u{200d}👩\u{200d}👧");
        assert_eq!(c.pieces.len(), 1, "the family is one grapheme");
        // Delete one ZWJ by byte surgery (test-only — key deletion is
        // per-grapheme).
        let text = c.text();
        let zwj = text.find('\u{200d}').unwrap();
        c.replace_bytes(zwj, zwj + "\u{200d}".len(), "");
        let joined = c.text();
        assert_eq!(joined, "👨👩\u{200d}👧");
        let expected: Vec<&str> = joined.graphemes(true).collect();
        assert_eq!(
            c.pieces.len(),
            expected.len(),
            "the sequence re-splits into {:?}",
            expected
        );
    }

    /// §8.1: paste atom thresholds — 5 lines/400 chars stay plain, 6
    /// lines/401 chars collapse.
    #[test]
    fn paste_atom_threshold_and_atomicity() {
        let mut c = Composer::new();
        let five = (1..=5)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        c.paste(&five);
        assert!(
            c.pieces.iter().all(|p| matches!(p, Piece::G(_))),
            "5 lines stay plain graphemes"
        );
        let mut c = Composer::new();
        let six = (1..=6)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        c.paste(&six);
        assert_eq!(c.pieces.len(), 1);
        assert!(
            matches!(&c.pieces[0], Piece::Paste { label, .. } if label == "[粘贴 6 行]"),
            "6 lines collapse into a labeled atom: {:?}",
            c.pieces[0]
        );
        let mut c = Composer::new();
        c.paste(&"x".repeat(400));
        assert!(
            c.pieces.iter().all(|p| matches!(p, Piece::G(_))),
            "400 chars stay plain"
        );
        let mut c = Composer::new();
        c.paste(&"x".repeat(401));
        assert!(
            matches!(&c.pieces[0], Piece::Paste { label, .. } if label == "[粘贴 401 字]"),
            "401 chars collapse: {:?}",
            c.pieces.first()
        );
        // Atomicity: the cursor steps over the atom in ONE move;
        // backspace deletes it whole; text() restores the content.
        let mut c = Composer::new();
        c.insert_str("ab");
        c.paste(&six);
        let before = c.cursor();
        c.move_left();
        assert_eq!(c.cursor(), before - 1, "one step crosses the whole atom");
        assert_eq!(c.cursor(), 2, "after the two plain graphemes");
        c.move_right();
        c.backspace();
        assert_eq!(c.text(), "ab", "backspace removed the atom whole");
        let mut c = Composer::new();
        c.paste(&six);
        assert_eq!(c.text(), six, "text() restores the atom's content");
    }

    /// §8.1: restoring 600 chars in front of a draft — the restored
    /// part is one atom, then the newline, then the old draft; the
    /// cursor sits right after the atom.
    #[test]
    fn restore_front_cursor_after_atom() {
        let mut c = composer("draft");
        let restored = "r".repeat(600);
        c.restore_front(&restored);
        assert!(
            matches!(&c.pieces[0], Piece::Paste { .. }),
            "restored collapses to one atom"
        );
        assert_eq!(c.pieces[1].text(), "\n");
        assert_eq!(c.cursor(), 1, "cursor at the end of the restored segment");
        assert_eq!(c.text(), format!("{restored}\ndraft"));
    }

    /// §8.1: line editing keys — Ctrl+K, Ctrl+W, word moves.
    #[test]
    fn line_edit_shortcuts() {
        let mut c = composer("hello world foo");
        c.delete_to_line_end();
        assert_eq!(
            c.text(),
            "hello world foo",
            "at the end, Ctrl+K deletes nothing"
        );
        c.move_line_edge(false);
        assert_eq!(c.cursor(), 0);
        c.move_word_right();
        assert_eq!(c.cursor(), 5, "after 'hello'");
        c.delete_word_back();
        assert_eq!(c.text(), " world foo", "the first word is gone");
        c.delete_to_line_end();
        assert_eq!(c.text(), "", "Ctrl+K eats the rest of the logical line");
        // Ctrl+W respects atom atomicity.
        let six = (1..=6)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let mut c = Composer::new();
        c.paste(&six);
        c.insert_str(" tail");
        c.delete_word_back();
        assert_eq!(c.text(), format!("{six} "), "only the word goes");
        // Multi-line Ctrl+K stops at the newline: from the FIRST
        // logical line the rest of that line goes, the newline and the
        // next line survive.
        let mut c = composer("one\ntwo");
        c.cursor = 1; // inside the first line
        c.move_line_edge(false);
        assert_eq!(c.cursor_byte(), 0);
        c.delete_to_line_end();
        assert_eq!(c.text(), "\ntwo");
        // End/Home on the second line: the initial cursor is at the
        // end of the text, which sits on line two.
        let mut c = composer("one\ntwo");
        assert_eq!(c.cursor_byte(), "one\ntwo".len());
        c.move_line_edge(false);
        assert_eq!(c.cursor_byte(), 4, "start of the second logical line");
    }

    /// §8.1: history recall saves and restores the draft.
    #[test]
    fn history_keeps_draft() {
        let mut c = Composer::new();
        c.push_history("first".into());
        c.push_history("second".into());
        c.insert_str("my draft");
        c.recall_step(-1);
        assert_eq!(c.text(), "second");
        c.recall_step(-1);
        assert_eq!(c.text(), "first");
        c.recall_step(1);
        assert_eq!(c.text(), "second");
        c.recall_step(1);
        assert_eq!(c.text(), "my draft", "the pre-recall draft returns");
        assert!(!c.recalling());
    }

    /// §8.1: cursor coordinates in a soft-wrapped CJK draft — wide
    /// characters never split across rows.
    #[test]
    fn cursor_position_with_cjk_wrap() {
        // 6 CJK chars at width 5 → 2 per row (4 cells, one cell left
        // that a wide char cannot use); the cursor ends on row 3.
        let mut c = composer("汉字汉字汉字");
        let layout = c.layout(5);
        assert_eq!(layout.lines.len(), 3, "2 wide chars per row");
        assert_eq!(layout.cursor_y, 2);
        assert_eq!(layout.cursor_x, 4, "two wide chars = 4 cells");
        for line in &layout.lines {
            let width: usize = line.iter().map(|unit| unit.width).sum();
            assert!(width <= 5);
        }
        // Width 10 fits 5 chars per row — the row count follows the
        // actual width, never a fixed char count.
        assert_eq!(c.layout(10).lines.len(), 2);
        // Move to the start: visual down crosses rows.
        c.cursor = 0;
        assert!(c.move_visual(5, 1).is_some());
        let layout = c.layout(5);
        assert_eq!(layout.cursor_y, 1, "moved one visual row down");
        // Already on the LAST row: visual down returns None (the input
        // layer turns that into history recall).
        c.cursor = c.pieces.len();
        assert!(c.move_visual(5, 1).is_none());
    }

    /// §8.1: the visual line count that drives the height clamp —
    /// typed newlines are hard rows, long lines soft-wrap.
    #[test]
    fn input_height_layout_counts() {
        let mut c = Composer::new();
        c.insert_str("x");
        assert_eq!(c.layout(20).lines.len(), 1);
        let mut c = Composer::new();
        // Typed text (never atomized — only pastes/restores atomize).
        c.insert_str(
            &(0..20)
                .map(|n| format!("line{n}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        assert_eq!(c.layout(20).lines.len(), 20, "20 hard lines");
        // Soft wrap: 200 chars at width 20 → 10 rows of text, and the
        // cursor of the exactly-full last row sits on an 11th row —
        // the cursor cell must exist inside the text area.
        let mut c = Composer::new();
        c.insert_str(&"x".repeat(200));
        assert_eq!(c.layout(20).lines.len(), 11);
        assert_eq!(c.layout(20).lines[10].len(), 0);
    }

    /// §8.1: editor preconditions as a pure function.
    #[test]
    fn editor_allowed_conditions() {
        let idle = editor_allowed(false, false, false, false, false, false, false);
        assert!(idle);
        assert!(
            !editor_allowed(true, false, false, false, false, false, false),
            "busy"
        );
        assert!(
            !editor_allowed(false, true, false, false, false, false, false),
            "host running"
        );
        assert!(
            !editor_allowed(false, false, true, false, false, false, false),
            "normal lane"
        );
        assert!(
            !editor_allowed(false, false, false, true, false, false, false),
            "control lane"
        );
        assert!(
            !editor_allowed(false, false, false, false, true, false, false),
            "overlay"
        );
        assert!(
            !editor_allowed(false, false, false, false, false, true, false),
            "exit requested"
        );
        assert!(
            !editor_allowed(false, false, false, false, false, false, true),
            "quit after turn"
        );
    }

    /// §8.1: completion triggers and rankings.
    #[test]
    fn slash_completion_lists_commands() {
        let trigger = completion_trigger("/mo", 3).unwrap();
        assert_eq!(trigger.0, CompletionKind::Slash);
        assert_eq!(trigger.2, "mo");
        let (candidates, exact) = slash_candidates("mo");
        assert_eq!(
            candidates.first().map(String::as_str),
            Some("/model"),
            "{candidates:?}"
        );
        assert!(exact.is_none());
        let (_, exact) = slash_candidates("theme");
        assert_eq!(exact.as_deref(), Some("/theme"));
        // `/theme` exactly: no candidates to replace.
        let (candidates, _) = slash_candidates("theme");
        assert!(candidates.is_empty(), "{candidates:?}");
        // `/x` substring matches: /context, /trace, /copy...
        let (candidates, _) = slash_candidates("xt");
        assert!(candidates.iter().any(|c| c == "/context"), "{candidates:?}");
        // No trigger after whitespace.
        assert!(completion_trigger("/model x", 8).is_none());
    }

    #[test]
    fn at_completion_ranks_and_inserts() {
        let paths = vec![
            "src/tui/render.rs".to_string(),
            "src/render_helper.rs".to_string(),
            "src/tui/input.rs".to_string(),
        ];
        let ranked = rank_at_candidates("rend", &paths);
        assert_eq!(
            ranked.first().map(String::as_str),
            Some("src/tui/render.rs"),
            "basename-prefix hit, shorter path first: {ranked:?}"
        );
        // A query that hits no basename prefix still matches as a
        // subsequence somewhere in the path.
        let ranked = rank_at_candidates("tui", &paths);
        assert!(!ranked.is_empty());
        assert_eq!(
            ranked.first().map(String::as_str),
            Some("src/tui/input.rs"),
            "shorter paths win ties: {ranked:?}"
        );
        // Trigger detection for `@`.
        let trigger = completion_trigger("hello @rend", 11).unwrap();
        assert_eq!(trigger.0, CompletionKind::At);
        assert_eq!(trigger.1, 6);
        assert_eq!(trigger.2, "rend");
        // At the very start.
        assert!(completion_trigger("@rend", 5).is_some());
        // Not after a non-whitespace char.
        assert!(completion_trigger("x@rend", 6).is_none());
    }

    /// §8.1: index generation discards superseded results.
    #[test]
    fn index_generation_discards_stale_results() {
        let mut index = FileIndex::default();
        index.generation = 1;
        let (sender, receiver) = std::sync::mpsc::channel();
        index.receiver = Some(receiver);
        index.building = true;
        index.root = Some(std::path::PathBuf::from("/old"));
        // Invalidate (root change / turn end): generation +1.
        index.invalidate();
        assert_eq!(index.generation, 2);
        // The late result of generation 1 arrives.
        index.receiver = Some({
            let (s, r) = std::sync::mpsc::channel();
            s.send(IndexResult {
                generation: 1,
                root: std::path::PathBuf::from("/old"),
                entries: vec!["stale.rs".into()],
                entries_capped: false,
                depth_overflow: false,
            })
            .unwrap();
            r
        });
        index.building = true;
        index.poll();
        assert!(
            !index.entries.iter().any(|entry| entry == "stale.rs"),
            "the superseded result is dropped"
        );
        // A current-generation result IS accepted.
        index.generation = 2;
        index.root = Some(std::path::PathBuf::from("/new"));
        let (s, r) = std::sync::mpsc::channel();
        s.send(IndexResult {
            generation: 2,
            root: std::path::PathBuf::from("/new"),
            entries: vec!["fresh.rs".into()],
            entries_capped: false,
            depth_overflow: false,
        })
        .unwrap();
        index.receiver = Some(r);
        index.building = true;
        index.stale = true;
        index.poll();
        assert_eq!(index.entries, vec!["fresh.rs".to_string()]);
        assert!(!index.stale);
        let _ = sender;
    }

    /// §8.1: truncation notices distinguish the two overflow kinds.
    #[test]
    fn index_truncation_messages() {
        let mut index = FileIndex::default();
        index.entries_capped = true;
        assert_eq!(index.truncation_notice(), Some("已达上限 20000 个条目"));
        index.entries_capped = false;
        index.depth_overflow = true;
        assert_eq!(
            index.truncation_notice(),
            Some("部分目录超过深度 32，未列出")
        );
    }

    /// §8.1: the index build honors .gitignore (real filesystem walk).
    #[test]
    fn file_index_respects_gitignore() {
        let root =
            std::env::temp_dir().join(format!("ruagent-index-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(root.join("ignored.txt"), "x").unwrap();
        std::fs::write(root.join("src/kept.rs"), "x").unwrap();
        let collected = crate::tool::file_walk::collect(&root, false, false, true, None).unwrap();
        let names: Vec<String> = collected
            .0
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().any(|n| n == "kept.rs"), "{names:?}");
        assert!(!names.iter().any(|n| n == "ignored.txt"), "{names:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
