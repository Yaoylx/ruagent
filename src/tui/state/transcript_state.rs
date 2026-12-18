//! The transcript's ownership group: the entry history, its row
//! layout, the live stream mirror and the conversation pane's scroll
//! state. Everything keyed by transcript rows lives here.

use crate::tui::transcript::RowIndex;

/// The transcript group of `Ui` — what the conversation pane owns.
pub(in crate::tui) struct TranscriptState {
    /// The transcript: index semantics are unchanged — `PendingSubmit.row`,
    /// `turn_rows`, echo removal and `/undo` all keep working by index.
    /// Caches, hit maps, anchors and selections use `EntryId` instead.
    pub(in crate::tui) history: Vec<crate::tui::transcript::Entry>,
    pub(in crate::tui) next_entry_id: u64,
    /// The row layout of the last render pass: built by `ensure_layout`.
    pub(in crate::tui) row_index: RowIndex,
    /// The content width the current layout was built at (panel minus
    /// the scrollbar column), or 0 before the first layout.
    pub(in crate::tui) row_width: u16,
    /// Bumped when the theme changes: layout caches key on it.
    pub(in crate::tui) theme_rev: u64,
    /// The fold item `n`/`p` currently highlights, as an `EntryId` for
    /// the conversation or a detail-row index — positions never
    /// survive relayout, ids do (plan §5.4.6).
    pub(in crate::tui) fold_highlight: Option<crate::tui::transcript::EntryId>,
    /// New content arrived while the user reads an offset position —
    /// the jump-to-bottom hint switches to `↓ 有新内容`.
    pub(in crate::tui) new_since_scroll: bool,
    /// The streaming model text, UNSANITIZED (the entry pipeline
    /// sanitizes for display); the streaming entry mirrors it.
    pub(in crate::tui) stream: String,
    pub(in crate::tui) stream_kind: Option<crate::model::ModelTextKind>,
    pub(in crate::tui) stream_truncated: bool,
    pub(in crate::tui) history_stream: Option<usize>,
    /// Keyed-row index: message id → history position. Maintained ONLY
    /// inside the mutation helpers below (`push`/`insert_row`/
    /// `remove_row`/`drain_rows`/`clear`), so every remove/insert of the
    /// transcript adjusts it together with `history_stream`,
    /// `pending_submits` and `turn_rows` in one place — a streamed delta
    /// can never land in an unrelated row after an echo removal
    /// — a streamed delta can never land in an unrelated row.
    pub(in crate::tui) keyed_rows: std::collections::HashMap<crate::host::MessageId, usize>,
    /// Raw byte length of `stream` already mirrored into the streaming
    /// row's `source`/`text` pair. Streamed text is append-only between
    /// replacements, and sanitizing is a per-character mapping, so the
    /// mirror and the detach path only ever map the suffix beyond this
    /// baseline — never the whole accumulated prefix. Attach seeds it
    /// from the row's existing text, replacements zero it.
    pub(in crate::tui) stream_mirror_len: usize,
    /// Stable-prefix markdown cache of the streaming answer (plan §3.6).
    pub(in crate::tui) stream_cache: Option<crate::tui::markdown::StreamCache>,
    /// Ctrl+O: every tool card shows its full output.
    pub(in crate::tui) tools_expanded_all: bool,
    /// Ctrl+T: every thinking entry shows its full text.
    pub(in crate::tui) thinking_expanded_all: bool,
    /// Pure-append detection state for `ensure_layout`.
    pub(in crate::tui) prev_layout_len: usize,
    pub(in crate::tui) prev_layout_fp: u64,
    pub(in crate::tui) conversation_scroll: crate::tui::state::ScrollPosition,
    pub(in crate::tui) conversation_max: usize,
    /// The rows the latest turn added: where they start, and where they end
    /// once the turn is over. `/undo` removes exactly these.
    pub(in crate::tui) turn_rows: Option<(usize, Option<usize>)>,
}

impl TranscriptState {
    pub(crate) fn new() -> Self {
        Self {
            history: Vec::new(),
            next_entry_id: 0,
            row_index: RowIndex::empty(),
            row_width: 0,
            theme_rev: 0,
            fold_highlight: None,
            new_since_scroll: false,
            stream: String::new(),
            stream_kind: None,
            stream_truncated: false,
            history_stream: None,
            keyed_rows: std::collections::HashMap::new(),
            stream_mirror_len: 0,
            stream_cache: None,
            tools_expanded_all: false,
            thinking_expanded_all: false,
            prev_layout_len: 0,
            prev_layout_fp: 0,
            conversation_scroll: crate::tui::state::ScrollPosition::Tail,
            conversation_max: 0,
            turn_rows: None,
        }
    }
}
