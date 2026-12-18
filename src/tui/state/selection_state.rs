//! The selection ownership group: mouse and keyboard selection state
//! and the tmux clipboard hint that belongs to the copy pipeline.

/// The selection group of `Ui` — text selection by mouse or keyboard,
/// nothing else.
pub(in crate::tui) struct SelectionState {
    /// The visible selection highlight `(anchor, head, generation)` —
    /// a copy leaves it on screen for verification until Esc or a new
    /// drag clears it (plan §5.4.3). The full invalidation matrix of
    /// plan §5.4.4 funnels through `invalidate_selection`.
    pub(in crate::tui) selection: Option<((usize, u16), (usize, u16), u64)>,
    /// The pane the current selection belongs to (conversation rows
    /// and detail rows share the `(row, cell)` coordinate shape).
    pub(in crate::tui) selection_pane: crate::tui::hitmap::Pane,
    /// The keyboard selection mode (`v` — plan §5.4.6).
    pub(in crate::tui) kbd_select: Option<crate::tui::mouse::KbdSelect>,
    /// An in-progress mouse drag (button still down).
    pub(in crate::tui) drag: Option<crate::tui::mouse::Drag>,
    /// The press position of a potential click (resolves on release).
    /// `(x, y, press_target)`: the press position AND the semantic
    /// target captured at press time — `None` means the press landed
    /// on dead space, which mismatches every interactive release.
    pub(in crate::tui) pending_click: Option<(u16, u16, Option<crate::tui::hitmap::HitTarget>)>,
    /// The tmux `set-clipboard` hint ships exactly once per session
    /// (plan §5.4.5).
    pub(in crate::tui) tmux_hint_given: bool,
}

impl SelectionState {
    pub(crate) fn new() -> Self {
        Self {
            selection: None,
            selection_pane: crate::tui::hitmap::Pane::Conversation,
            kbd_select: None,
            drag: None,
            pending_click: None,
            tmux_hint_given: false,
        }
    }
}
