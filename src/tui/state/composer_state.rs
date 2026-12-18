//! The input draft's ownership group: the composer itself, its layout
//! cache, the completion popup state and the `@` file index. Nothing
//! outside the TUI reads these; they live and die with the editing
//! surface of one session.

/// The composer group of `Ui` — editing state only. Turn lifecycle,
/// workers and presentation state never live here.
pub(in crate::tui) struct ComposerState {
    /// The input draft: grapheme pieces + atomic paste blocks (plan §5.2).
    pub(in crate::tui) composer: crate::tui::composer::Composer,
    /// One-layout-per-frame cache (width, revision) — the budget
    /// computation and the painter share it so wrapping is never
    /// computed twice with one width (review note).
    /// Cache key: (width, revision, cursor) — the cursor position
    /// changes the layout WITHOUT bumping the content revision
    /// (cursor-only moves), so it must key the cache or a Left/Right
    /// move paints the terminal cursor at the stale cell (Codex
    /// rereview defect ③).
    pub(in crate::tui) composer_layout_cache:
        std::cell::RefCell<Option<(usize, u64, usize, crate::tui::composer::ComposerLayout)>>,
    /// The completion popup view computed after each input event
    /// (`None` when nothing triggers or the user dismissed it).
    pub(in crate::tui) completion: Option<crate::tui::composer::CompletionView>,
    /// The completion the user closed with Esc: the same trigger+filter
    /// does not re-open until the draft changes (plan §5.2.7).
    pub(in crate::tui) completion_dismissed:
        Option<(crate::tui::composer::CompletionKind, usize, String)>,
    /// Highlighted candidate row in the completion popup.
    pub(in crate::tui) completion_selected: usize,
    /// The `@` file index with its generation protocol (plan §5.2.7).
    pub(in crate::tui) file_index: crate::tui::composer::FileIndex,
    /// The resolved workspace root this session's `@` completion uses
    /// — root changes invalidate the index.
    pub(in crate::tui) workspace_root: Option<Option<crate::tui::composer::WorkspaceRoot>>,
    /// The input content width of the last render (for caret visual
    /// movement before the first frame: a sane default).
    pub(in crate::tui) input_width: usize,
}

impl ComposerState {
    pub(crate) fn new() -> Self {
        Self {
            composer: crate::tui::composer::Composer::new(),
            composer_layout_cache: std::cell::RefCell::new(None),
            completion: None,
            completion_dismissed: None,
            completion_selected: 0,
            file_index: crate::tui::composer::FileIndex::default(),
            workspace_root: None,
            input_width: 40,
        }
    }
}
