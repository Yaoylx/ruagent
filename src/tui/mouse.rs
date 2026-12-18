//! Mouse events, drag selection, keyboard selection and OSC 52 copy
//! (plan §5.4). Everything here resolves through the LAST FRAME's hit
//! map and pane geometry — clicks revalidate their targets against
//! live state, so a stale frame can never authorize the wrong action
//! (plan §5.4.2). Selection endpoints are `(global_row, content_cell)`
//! pairs in display cells plus the owning pane and the row-index
//! generation they were taken against; generation mismatches (equal-
//! height replacements included, plan §3.6) invalidate the selection.

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

use super::hitmap::{HitTarget, Pane, QuestionKey};
use super::state::{Focus, ScrollPosition, Ui};
use super::transcript;

/// The copy cap: the payload never exceeds 75,000 bytes (plan §5.4.5).
pub(super) const COPY_LIMIT: usize = 75_000;

/// A selection inside one pane, taken against one row-index
/// generation. Endpoints are unordered; `ordered()` normalizes them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Selection {
    pub pane: Pane,
    pub anchor: (usize, u16),
    pub head: (usize, u16),
    pub generation: u64,
}

impl Selection {
    pub(super) fn ordered(&self) -> ((usize, u16), (usize, u16)) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    /// A zero-width drag on one row copies nothing (plan §5.4.3: 空选区
    /// 原地点击不发送).
    pub(super) fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

/// An in-progress mouse drag: which pane owns it, whether the pointer
/// has actually MOVED (moving is what turns a click into a selection),
/// and the autoscroll clamp state.
#[derive(Clone, Copy, Debug)]
pub(super) struct Drag {
    pub pane: Pane,
    pub moved: bool,
    /// The press position in pane coordinates — the selection anchor
    /// is where the button went DOWN, not where the first motion
    /// landed (plan §5.4.3).
    pub anchor: Option<(usize, u16)>,
    /// Scrollbar drags keep the grab offset inside the thumb (plan
    /// §8.1 `scrollbar_drag_from_thumb_middle`).
    pub scrollbar_grab: Option<u16>,
}

/// The keyboard selection mode (plan §5.4.6): `v` places the cursor,
/// a second `v` drops the anchor, `y`/Enter copies.
#[derive(Clone, Copy, Debug)]
pub(super) struct KbdSelect {
    pub pane: Pane,
    pub cursor: (usize, u16),
    pub anchor: Option<(usize, u16)>,
    pub generation: u64,
}

impl Default for KbdSelect {
    fn default() -> Self {
        Self {
            pane: Pane::Conversation,
            cursor: (0, 0),
            anchor: None,
            generation: 0,
        }
    }
}

/// What a mouse event decided. Copy is emitted by the RUN LOOP — the
/// byte write must sit between frames, never inside the hit logic.
pub(super) enum MouseOutcome {
    Ignored,
    /// Extract this selection's text and send it as OSC 52.
    Copy(Selection),
    /// A question option click revalidated live — the run loop sends
    /// it through the exact keyboard path (plan §5.4.2).
    AnswerOption {
        key: QuestionKey,
        option_id: String,
    },
}

// ------------------------------------------------------------ copy core

/// Encodes the OSC 52 request bytes exactly as crossterm's
/// `CopyToClipboard` does (the PTY tests byte-compare this).
pub(super) fn osc52_bytes(text: &str) -> Vec<u8> {
    use crossterm::Command;
    use crossterm::clipboard::CopyToClipboard;
    let mut encoded = String::new();
    CopyToClipboard::to_clipboard_from(text)
        .write_ansi(&mut encoded)
        .expect("ansi write to a string cannot fail");
    encoded.into_bytes()
}

/// The honest copy feedback (plan §5.4.5): a REQUEST, never a claim of
/// a completed copy; oversized selections are refused. `tmux` reports
/// the set-clipboard hint once per session.
pub(super) fn copy_feedback(chars: usize, bytes: usize, tmux_hint: bool) -> String {
    if bytes == 0 {
        return "选区为空".into();
    }
    if bytes > COPY_LIMIT {
        return "选区过大，未复制".into();
    }
    let mut status = format!("已发送复制请求，{chars} 字符");
    if tmux_hint {
        status.push_str("，tmux 需开启 set-clipboard on");
    }
    status
}

/// Extracts the copy text of a selection: conversation rows go through
/// `transcript::select` (TSV groups, separators, soft-wrap joins); the
/// detail pane copies through the same row-level rules against the
/// detail row cache (plan §5.4.5).
pub(super) fn selection_text(ui: &Ui, selection: &Selection) -> String {
    let (a, b) = selection.ordered();
    match selection.pane {
        Pane::Conversation => {
            transcript::select(&ui.transcript.history, &ui.transcript.row_index, a, b)
        }
        Pane::WorkerDetails => transcript::select_rows(&ui.worker_pane.detail_cache.rows, a, b),
        _ => String::new(),
    }
}

// ------------------------------------------------------- geometry math

/// Converts a screen position inside a conversation-pane geometry to
/// the `(global_row, content_cell)` of plan §5.4.3: the scrollbar
/// column never participates; decor counts as the content start.
pub(super) fn conv_position(
    ui: &Ui,
    geom: &super::hitmap::PaneGeom,
    x: u16,
    y: u16,
) -> Option<(usize, u16)> {
    if x < geom.rect.x
        || x >= geom.rect.x.saturating_add(geom.rect.width)
        || y < geom.rect.y
        || y >= geom.rect.y.saturating_add(geom.rect.height)
    {
        return None;
    }
    let lx = x - geom.rect.x;
    if lx >= geom.content_w {
        // The scrollbar column is not part of any selection.
        return None;
    }
    let ly = (y - geom.rect.y) as usize;
    let global = geom.first_row + ly;
    if global >= ui.transcript.row_index.total {
        return None;
    }
    let row = match ui
        .transcript
        .row_index
        .row_at(&ui.transcript.history, global)
    {
        Some(transcript::RowRef::Row(id, local)) => ui
            .transcript
            .row_index
            .ids
            .get(&id)
            .and_then(|&ei| ui.transcript.history[ei].layout.as_ref())
            .and_then(|layout| layout.rows.get(local)),
        _ => None,
    };
    let decor = row.map_or(0, |row| row.decor_width);
    // Only ONE decor width is subtracted; landing on the decor counts
    // as the content start (plan §5.4.3).
    let col = lx.saturating_sub(decor);
    Some((global, col))
}

/// The same conversion for the worker detail pane — rows come from
/// the detail cache, not the conversation index.
pub(super) fn detail_position(
    ui: &Ui,
    geom: &super::hitmap::PaneGeom,
    x: u16,
    y: u16,
) -> Option<(usize, u16)> {
    if x < geom.rect.x
        || x >= geom.rect.x.saturating_add(geom.rect.width)
        || y < geom.rect.y
        || y >= geom.rect.y.saturating_add(geom.rect.height)
    {
        return None;
    }
    let lx = x - geom.rect.x;
    if lx >= geom.content_w {
        return None;
    }
    let global = geom.first_row + (y - geom.rect.y) as usize;
    let row = ui.worker_pane.detail_cache.rows.get(global);
    let decor = row.map_or(0, |row| row.decor_width);
    Some((global, lx.saturating_sub(decor)))
}

/// The graphemes of one pane row as `(start_cell, width)` pairs —
/// keyboard selection moves in GRAPHEMES (never raw cells, plan
/// §5.4.6), so a wide glyph is one step wherever it lands.
fn row_graphemes(ui: &Ui, pane: Pane, global: usize) -> Vec<(u16, u16)> {
    row_grapheme_texts(ui, pane, global)
        .into_iter()
        .map(|(start, width, _)| (start, width))
        .collect()
}

/// Graphemes of one pane row with their TEXT — word motion classifies
/// blanks and word characters from this (plan §5.4.6).
fn row_grapheme_texts(ui: &Ui, pane: Pane, global: usize) -> Vec<(u16, u16, String)> {
    let spans_of = |row: &crate::tui::transcript::Row| {
        let mut out = Vec::new();
        let mut x = 0u16;
        for span in &row.spans {
            if matches!(span.copy, crate::tui::transcript::SpanCopy::Skip) {
                x = x.saturating_add(span.width);
                continue;
            }
            if matches!(span.copy, crate::tui::transcript::SpanCopy::As(_)) {
                // Atomic units (expanded tabs): blank, one step.
                let w = span.width.max(1);
                out.push((x, w, " ".repeat(w as usize)));
                x = x.saturating_add(w);
                continue;
            }
            for grapheme in unicode_segmentation::UnicodeSegmentation::graphemes(
                span.span.content.as_ref(),
                true,
            ) {
                let w = (unicode_width::UnicodeWidthStr::width(grapheme) as u16).max(1);
                out.push((x, w, grapheme.to_owned()));
                x = x.saturating_add(w);
            }
        }
        out
    };
    match pane {
        Pane::Conversation => match ui
            .transcript
            .row_index
            .row_at(&ui.transcript.history, global)
        {
            Some(crate::tui::transcript::RowRef::Row(id, local)) => ui
                .transcript
                .row_index
                .ids
                .get(&id)
                .and_then(|&ei| ui.transcript.history[ei].layout.as_ref())
                .and_then(|layout| layout.rows.get(local))
                .map(spans_of)
                .unwrap_or_default(),
            _ => Vec::new(),
        },
        Pane::WorkerDetails => ui
            .worker_pane
            .detail_cache
            .rows
            .get(global)
            .map(spans_of)
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Row content end in cells — the cursor never passes it.
fn row_end(ui: &Ui, pane: Pane, global: usize) -> u16 {
    row_graphemes(ui, pane, global)
        .last()
        .map(|(start, width)| start.saturating_add(*width).saturating_sub(1))
        .unwrap_or(0)
}

// ------------------------------------------------------------ wheel batch

/// Rows one wheel event scrolls its pane. macOS terminals already
/// translate trackpad/wheel distance (system-accelerated) into one
/// SGR event per row — multiplying again triples every flick.
pub(super) const WHEEL_LINES: i32 = 1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WheelTarget {
    Conversation,
    WorkerDetails,
    WorkerList,
    Overlay,
}

#[derive(Debug)]
struct WheelSlot {
    target: WheelTarget,
    lines: i32,
    limit: i32,
}

/// The panel a wheel event at some hit target scrolls (redesign §3.3):
/// semantic targets resolve to their OWNING pane; the input surface,
/// the status bar and the question drawer scroll the conversation;
/// the todo pane is inert.
fn wheel_pane(hit: Option<&HitTarget>) -> Option<WheelTarget> {
    match hit {
        Some(HitTarget::Pane(Pane::Conversation))
        | Some(HitTarget::Scrollbar(Pane::Conversation))
        | Some(HitTarget::Toggle(_) | HitTarget::ShowMore(_) | HitTarget::JumpToBottom) => {
            Some(WheelTarget::Conversation)
        }
        Some(HitTarget::Pane(Pane::WorkerDetails))
        | Some(HitTarget::Scrollbar(Pane::WorkerDetails))
        | Some(HitTarget::Tab(_) | HitTarget::DetailToggle { .. }) => {
            Some(WheelTarget::WorkerDetails)
        }
        Some(HitTarget::Pane(Pane::WorkerList)) | Some(HitTarget::Worker(_)) => {
            Some(WheelTarget::WorkerList)
        }
        Some(HitTarget::Pane(Pane::Overlay)) | Some(HitTarget::OverlayItem(_)) => {
            Some(WheelTarget::Overlay)
        }
        Some(HitTarget::Pane(Pane::Input))
        | Some(HitTarget::Pane(Pane::StatusBar))
        | Some(HitTarget::Pane(Pane::Drawer))
        | Some(
            HitTarget::QuestionOption { .. }
            | HitTarget::QuestionFocus(_)
            | HitTarget::QuestionDetail(_),
        ) => Some(WheelTarget::Conversation),
        _ => None,
    }
}

/// One batch of wheel events, accumulated per panel against the LAST
/// PAINTED frame's hitmap and applied once at the batch's end. Any
/// discrete event (key, paste, click, drag, resize, editor) discards
/// the pending displacement first — the painted frame is the only
/// reference the user can see (redesign §3.2/§4.2).
#[derive(Default)]
pub(super) struct WheelBatch {
    slots: Vec<WheelSlot>,
}

impl WheelBatch {
    /// Reads `ui` only: resolves the event's panel through the last
    /// frame's hitmap and accumulates. Direction reversals RESET the
    /// pending displacement to the newest event (an instant stop);
    /// displacement never exceeds `max(visible - 2, 1)` per batch.
    pub(super) fn push(&mut self, ui: &Ui, event: &MouseEvent) {
        let negative = matches!(event.kind, MouseEventKind::ScrollUp);
        let delta = if negative { -WHEEL_LINES } else { WHEEL_LINES };
        let Some(target) = wheel_pane(ui.hitmap.hit(event.column, event.row)) else {
            return;
        };
        if let Some(slot) = self.slots.iter_mut().find(|slot| slot.target == target) {
            if slot.lines.signum() != 0 && delta.signum() != slot.lines.signum() {
                slot.lines = delta;
            } else {
                slot.lines = (slot.lines + delta).clamp(-slot.limit, slot.limit);
            }
            return;
        }
        let visible = match target {
            WheelTarget::Conversation => ui.hitmap.geom(Pane::Conversation).map(|g| g.rect.height),
            WheelTarget::WorkerDetails => {
                ui.hitmap.geom(Pane::WorkerDetails).map(|g| g.rect.height)
            }
            WheelTarget::Overlay => ui
                .hitmap
                .rect_of(&HitTarget::Pane(Pane::Overlay))
                .map(|rect| rect.height),
            WheelTarget::WorkerList => Some(ui.worker_pane.workers.len().min(6) as u16),
        };
        let Some(visible) = visible else {
            return;
        };
        let limit = (visible as i32 - 2).max(1);
        self.slots.push(WheelSlot {
            target,
            lines: delta.clamp(-limit, limit),
            limit,
        });
    }

    /// Drops every pending displacement (the discrete-event brake).
    pub(super) fn discard(&mut self) {
        self.slots.clear();
    }

    /// Applies the accumulated displacement; true only when some
    /// panel's position actually changed (at the ends further wheeling
    /// stays silent — no repaint, zero bytes while idle).
    pub(super) fn apply(&mut self, ui: &mut Ui) -> bool {
        let mut changed = false;
        for slot in self.slots.drain(..) {
            if slot.lines == 0 {
                continue;
            }
            match slot.target {
                WheelTarget::Conversation => {
                    let before = ui.transcript.conversation_scroll;
                    ui.scroll_by(slot.lines as isize);
                    changed |= ui.transcript.conversation_scroll != before;
                }
                WheelTarget::WorkerDetails => {
                    let before = ui.worker_pane.detail_scroll;
                    ui.scroll_detail_pub(slot.lines as isize);
                    changed |= ui.worker_pane.detail_scroll != before;
                }
                WheelTarget::WorkerList => {
                    changed |= ui.select_worker_clamped(slot.lines);
                }
                WheelTarget::Overlay => {
                    let before = ui.overlay.as_ref().map(|o| match o {
                        super::overlay::Overlay::Help { scroll } => *scroll,
                        super::overlay::Overlay::Context { scroll, .. } => *scroll,
                    });
                    ui.scroll_overlay(slot.lines as isize);
                    let after = ui.overlay.as_ref().map(|o| match o {
                        super::overlay::Overlay::Help { scroll } => *scroll,
                        super::overlay::Overlay::Context { scroll, .. } => *scroll,
                    });
                    changed |= before != after;
                }
            }
        }
        changed
    }
}

// ----------------------------------------------------------- Ui pieces

impl Ui {
    /// Every invalidation path of plan §5.4.4 ends here: selections,
    /// drag state and keyboard selection die together.
    pub(super) fn invalidate_selection(&mut self) {
        self.selecting.selection = None;
        self.selecting.kbd_select = None;
        self.selecting.drag = None;
    }

    /// The geometry of one pane in the last frame, if it was visible.
    pub(super) fn pane_geom(&self, pane: Pane) -> Option<&super::hitmap::PaneGeom> {
        self.hitmap.geom(pane)
    }

    /// Generates the copy outcome for a finished drag/keyboard copy:
    /// non-empty selections only. The caller writes the bytes.
    pub(super) fn copy_selection_outcome(&mut self, selection: Selection) -> MouseOutcome {
        if selection.is_empty() {
            self.selecting.selection = None;
            return MouseOutcome::Ignored;
        }
        // The highlight STAYS after the copy — the user verifies what
        // went out; Esc or a new drag clears it (plan §5.4.3).
        self.selecting.selection_pane = selection.pane;
        self.selecting.selection = Some((selection.anchor, selection.head, selection.generation));
        MouseOutcome::Copy(selection)
    }

    /// The main mouse dispatch (plan §5.4.1–§5.4.3).
    pub(super) fn mouse(&mut self, event: MouseEvent) -> MouseOutcome {
        use MouseEventKind as Kind;
        let x = event.column;
        let y = event.row;
        match event.kind {
            Kind::ScrollUp | Kind::ScrollDown => {
                // Single events take the exact same path the run
                // loop's batching takes — one panel-resolution, one
                // per-panel scroll implementation (redesign §3.3).
                let mut batch = WheelBatch::default();
                batch.push(self, &event);
                batch.apply(self);
                MouseOutcome::Ignored
            }
            Kind::ScrollLeft | Kind::ScrollRight => {
                // Horizontal wheeling is inert but never disturbs a
                // vertical batch (redesign B4).
                MouseOutcome::Ignored
            }
            Kind::Down(MouseButton::Left) => {
                self.mouse_down(x, y);
                MouseOutcome::Ignored
            }
            Kind::Drag(MouseButton::Left) => {
                self.mouse_dragged(x, y);
                MouseOutcome::Ignored
            }
            Kind::Up(MouseButton::Left) => self.mouse_up(x, y),
            _ => MouseOutcome::Ignored,
        }
    }

    /// Button press: records the drag state (scrollbar grabs keep
    /// their thumb offset), clears a previous selection highlight —
    /// and captures the SEMANTIC target under the press. The release
    /// may only dispatch the identical target: a rebuilt frame that
    /// slides another worker, another question generation or another
    /// fold row under the pointer can never be authorized by a press
    /// that started elsewhere (plan §5.4.2 — press binds, release
    /// verifies).
    fn mouse_down(&mut self, x: u16, y: u16) {
        self.selecting.selection = None;
        self.selecting.kbd_select = None;
        match self.hitmap.hit(x, y).cloned() {
            Some(HitTarget::Scrollbar(pane)) => {
                let geom = self.hitmap.geom(pane);
                // Grab-vs-track classification must happen BEFORE the
                // subtraction: `then_some(ly - top)` evaluates the
                // subtraction even when the guard is false, panicking
                // debug builds on clicks above the thumb.
                let grab = geom.and_then(|geom| {
                    geom.thumb.and_then(|(top, len)| {
                        let ly = y.checked_sub(geom.rect.y)?;
                        if ly >= top && ly < top + len {
                            Some(ly - top)
                        } else {
                            None
                        }
                    })
                });
                self.selecting.drag = Some(Drag {
                    pane,
                    moved: false,
                    anchor: None,
                    scrollbar_grab: Some(grab.unwrap_or(0)),
                });
                // A bare track click pages to the clicked position.
                if grab.is_none()
                    && let Some(geom) = self.hitmap.geom(pane).cloned()
                {
                    self.scrollbar_to(pane, &geom, y);
                }
            }
            Some(HitTarget::Pane(pane @ (Pane::Conversation | Pane::WorkerDetails))) => {
                let anchor = self.press_position(pane, x, y);
                self.selecting.drag = Some(Drag {
                    pane,
                    moved: false,
                    anchor,
                    scrollbar_grab: None,
                });
                // A press on plain content is ALSO a click candidate:
                // the unmoved release focuses the pane so keyboard
                // selection keys land where the user clicked instead
                // of leaking into the input box (review blocker 4).
                self.selecting.pending_click = Some((x, y, Some(HitTarget::Pane(pane))));
            }
            Some(target @ (HitTarget::Toggle(_) | HitTarget::ShowMore(_))) => {
                // Fold rows live inside the conversation: a press on
                // one can still become a text drag; the CLICK decides
                // on release (unmoved press). The press target is
                // captured — a fold whose row slid away since the
                // press must not toggle whatever landed there.
                let anchor = self.press_position(Pane::Conversation, x, y);
                self.selecting.drag = Some(Drag {
                    pane: Pane::Conversation,
                    moved: false,
                    anchor,
                    scrollbar_grab: None,
                });
                self.selecting.pending_click = Some((x, y, Some(target)));
            }
            Some(target) => {
                // Interactive targets (workers, tabs, questions…)
                // capture their semantic identity NOW. `QuestionOption`
                // keys include the generation, so cross-generation
                // reuse of the same pixels mismatches by construction.
                self.selecting.drag = None;
                self.selecting.pending_click = Some((x, y, Some(target)));
            }
            None => {
                // A press on nothing can never become a click: a
                // release landing on an interactive target mismatches
                // the recorded dead zone and stays inert.
                self.selecting.drag = None;
                self.selecting.pending_click = Some((x, y, None));
            }
        }
    }

    /// Drag motion: scrollbar drags scroll; content drags extend the
    /// selection. Leaving the pane at the top/bottom scrolls one row
    /// per drag event and clamps the endpoint inside (plan §5.4.3).
    fn mouse_dragged(&mut self, x: u16, y: u16) {
        let Some(drag) = self.selecting.drag else {
            return;
        };
        let Some(geom) = self.hitmap.geom(drag.pane).cloned() else {
            return;
        };
        if drag.scrollbar_grab.is_some() {
            self.scrollbar_to(drag.pane, &geom, y);
            return;
        }
        // Above/below the pane: autoscroll one row, then clamp the
        // endpoint to the pane's own rows — the selection never leaks
        // into another pane (plan §8.1 drag_selection_stays_in_pane).
        if y < geom.rect.y {
            self.scroll_pane(drag.pane, -1);
        } else if y >= geom.rect.y + geom.rect.height {
            self.scroll_pane(drag.pane, 1);
        }
        let Some(geom) = self.hitmap.geom(drag.pane).cloned() else {
            return;
        };
        // Both axes clamp INTO the pane: a drag leaking sideways or
        // vertically still selects inside the owning pane (plan
        // §8.1 drag_selection_stays_in_pane).
        let cy = y.clamp(
            geom.rect.y,
            geom.rect.y + geom.rect.height.saturating_sub(1),
        );
        // The scrollbar column never participates: clamp into CONTENT cells.
        let cx = x.clamp(geom.rect.x, geom.rect.x + geom.content_w.saturating_sub(1));
        let pos = match drag.pane {
            Pane::Conversation => conv_position(self, &geom, cx, cy),
            Pane::WorkerDetails => detail_position(self, &geom, cx, cy),
            _ => None,
        };
        let Some(pos) = pos else {
            return;
        };
        // Detail selections rely on invalidation rather than the
        // conversation's generation counter (plan §5.4.4).
        let generation = if drag.pane == Pane::Conversation {
            self.transcript.row_index.generation
        } else {
            0
        };
        if let Some(d) = self.selecting.drag.as_mut()
            && !d.moved
        {
            d.moved = true;
            // The anchor is the press position; without one (a press
            // on a separator's dead zone) the motion start anchors.
            let anchor = d.anchor.unwrap_or(pos);
            self.selecting.selection = Some((anchor, pos, generation));
        } else if let Some((anchor, _, generation)) = self.selecting.selection {
            self.selecting.selection = Some((anchor, pos, generation));
        }
    }

    /// The pane-coordinate position of a press, for anchor capture.
    fn press_position(&self, pane: Pane, x: u16, y: u16) -> Option<(usize, u16)> {
        let geom = self.hitmap.geom(pane)?;
        match pane {
            Pane::Conversation => conv_position(self, geom, x, y),
            Pane::WorkerDetails => detail_position(self, geom, x, y),
            _ => None,
        }
    }

    /// Button release: a MOVED drag copies its selection; an unmoved
    /// one is a click and dispatches the hit target.
    fn mouse_up(&mut self, x: u16, y: u16) -> MouseOutcome {
        let drag = self.selecting.drag.take();
        let click = self.selecting.pending_click.take();
        if let Some(drag) = drag
            && drag.moved
        {
            if let Some((anchor, head, generation)) = self.selecting.selection {
                let selection = Selection {
                    pane: drag.pane,
                    anchor,
                    head,
                    generation,
                };
                return self.copy_selection_outcome(selection);
            }
            return MouseOutcome::Ignored;
        }
        // A click dispatches only when the release resolves the exact
        // SAME semantic target the press captured — including the
        // question generation inside `QuestionKey` and the worker id
        // inside worker rows. A rebuilt frame sliding different content
        // under the pointer, a press that started on dead space, a
        // drag that slipped off the target or a lone release without
        // any press all mismatch and stay inert (plan §5.4.2).
        let Some((press_x, press_y, press_target)) = click else {
            return MouseOutcome::Ignored;
        };
        let _ = (press_x, press_y);
        let Some(hit) = self.hitmap.hit(x, y).cloned() else {
            return MouseOutcome::Ignored;
        };
        if press_target.as_ref() != Some(&hit) {
            return MouseOutcome::Ignored;
        }
        match Some(hit) {
            Some(HitTarget::Pane(Pane::Conversation | Pane::WorkerDetails)) => {
                // An unmoved click on pane content is a no-op beyond
                // the press-side selection clearing — clicks NEVER
                // move the focus away from the input box (redesign
                // §4.6: typing must always land in the composer).
                MouseOutcome::Ignored
            }
            Some(HitTarget::JumpToBottom) => {
                self.jump_to_latest();
                self.focus = Focus::Input;
                self.show_workers = false;
                MouseOutcome::Ignored
            }
            Some(HitTarget::Toggle(id)) => {
                if let Some(&index) = self.transcript.row_index.ids.get(&id) {
                    self.toggle_fold(index);
                }
                MouseOutcome::Ignored
            }
            Some(HitTarget::ShowMore(id)) => {
                if let Some(&index) = self.transcript.row_index.ids.get(&id) {
                    self.toggle_fold(index);
                }
                MouseOutcome::Ignored
            }
            Some(HitTarget::DetailToggle { task, item }) => {
                // Revalidate: the item must still be a fold item of the
                // CURRENT detail rows (the frame may be a generation
                // behind).
                let still_live = self
                    .worker_pane
                    .detail_cache
                    .fold_items
                    .iter()
                    .any(|(candidate, _)| *candidate == item);
                if still_live {
                    self.toggle_detail_fold(&task, item);
                }
                MouseOutcome::Ignored
            }
            Some(HitTarget::Worker(task)) => {
                // Clicking a worker row selects it and shows its
                // detail — the focus stays wherever it was (redesign
                // §4.6, H3).
                if let Some(index) = self
                    .worker_pane
                    .workers
                    .iter()
                    .position(|w| w.track.task_id == task)
                {
                    self.select_worker_quiet(
                        index as isize - self.worker_pane.selected_worker as isize,
                    );
                }
                MouseOutcome::Ignored
            }
            Some(HitTarget::Tab(tab)) => {
                self.worker_pane.worker_tab = tab;
                self.worker_pane.detail_scroll = ScrollPosition::Offset(0);
                self.invalidate_selection();
                MouseOutcome::Ignored
            }
            Some(HitTarget::QuestionFocus(key)) => {
                if self.questions.order.contains(&key) {
                    self.questions.focus = Some(key);
                    self.focus = Focus::Questions;
                }
                MouseOutcome::Ignored
            }
            Some(HitTarget::QuestionDetail(key)) => {
                if let Some(draft) = self.questions.drafts.get_mut(&key) {
                    draft.raw_expanded = !draft.raw_expanded;
                }
                MouseOutcome::Ignored
            }
            Some(HitTarget::QuestionOption {
                key,
                option_id,
                instance,
            }) => {
                // Execution-time validation (plan §5.4.2, review round-6
                // blocker 1): the key must still exist, the method must
                // allow Selected, the option must still be listed — AND
                // the question instance the press captured must BE the
                // current question's instance. An identical-looking
                // re-ask is a different instance: the gesture dies here,
                // nothing is re-ticketed onto the new question downstream.
                let question = self.questions.questions.get(&key).cloned();
                match question {
                    Some(question) if question.instance == instance => {
                        let answer = crate::worker::runtime::WorkerAnswer::Selected {
                            option_id: option_id.clone(),
                        };
                        if super::sidebar::allowed_answer(&question, &answer).is_ok() {
                            MouseOutcome::AnswerOption { key, option_id }
                        } else {
                            MouseOutcome::Ignored
                        }
                    }
                    _ => MouseOutcome::Ignored,
                }
            }
            Some(HitTarget::Scrollbar(_) | HitTarget::OverlayItem(_)) => {
                // Scrollbar releases end a drag (handled above); a
                // plain scrollbar click already paged on press.
                MouseOutcome::Ignored
            }
            Some(HitTarget::Pane(pane)) => {
                // A bare pane click moves the focus — the keyboard
                // equivalent of Tab (plan §5.6 table). An open overlay
                // clicked OUTSIDE its rect closes (Esc equivalent).
                if self.overlay.is_some() && pane != Pane::Overlay {
                    self.close_overlay();
                    return MouseOutcome::Ignored;
                }
                match pane {
                    Pane::Input => self.focus = Focus::Input,
                    Pane::Drawer => {
                        if !self.questions.is_empty() {
                            self.focus = Focus::Questions;
                        }
                    }
                    Pane::Conversation
                    | Pane::WorkerList
                    | Pane::WorkerDetails
                    | Pane::Overlay
                    | Pane::StatusBar
                    | Pane::Todo => {}
                }
                MouseOutcome::Ignored
            }
            None => {
                // Outside every region with an overlay open: close it
                // (the mouse twin of Esc, plan §5.6 table).
                if self.overlay.is_some() {
                    self.close_overlay();
                }
                MouseOutcome::Ignored
            }
        }
    }

    /// Scrolls one pane without touching the focus.
    fn scroll_pane(&mut self, pane: Pane, delta: isize) {
        match pane {
            Pane::Conversation => self.scroll_by(delta),
            Pane::WorkerDetails => self.scroll_detail_pub(delta),
            _ => {}
        }
    }

    /// A scrollbar drag/track click maps the pointer row onto the
    /// scroll range: `target = (ly − grab) × max ÷ track` (plan §8.1
    /// scrollbar_drag_from_thumb_middle — the thumb never jumps to
    /// the pointer).
    fn scrollbar_to(&mut self, pane: Pane, geom: &super::hitmap::PaneGeom, y: u16) {
        let track = geom.rect.height.max(1) as usize;
        let grab = self
            .selecting
            .drag
            .and_then(|drag| drag.scrollbar_grab)
            .unwrap_or(0) as usize;
        let ly = y.saturating_sub(geom.rect.y) as usize;
        let max = match pane {
            Pane::Conversation => self.transcript.conversation_max,
            Pane::WorkerDetails => self.worker_pane.detail_max,
            _ => return,
        };
        if max == 0 {
            return;
        }
        let target = ly.saturating_sub(grab) * max / track.max(1);
        let target = target.min(max);
        let position = if target == max {
            ScrollPosition::Tail
        } else {
            ScrollPosition::Offset(target)
        };
        match pane {
            Pane::Conversation => self.transcript.conversation_scroll = position,
            Pane::WorkerDetails => self.worker_pane.detail_scroll = position,
            _ => {}
        }
    }

    /// Fold/unfold one entry and invalidate the pane selection (plan
    /// §5.4.4: any fold clears selections).
    pub(super) fn toggle_fold(&mut self, index: usize) {
        if let Some(entry) = self.transcript.history.get_mut(index) {
            let relevant = matches!(
                entry.kind,
                transcript::EntryKind::Tool(_) | transcript::EntryKind::Thinking { .. }
            );
            if relevant {
                entry.expanded = !entry.expanded;
                entry.revision = entry.revision.wrapping_add(1);
                entry.layout = None;
                self.invalidate_selection();
            }
        }
    }

    /// Wheel-driven worker selection: moves the selection by whole
    /// net steps and STOPS at both ends — never wraps (the keyboard's
    /// `select_worker` keeps its intentional wraparound). Returns true
    /// when the selection actually moved.
    pub(super) fn select_worker_clamped(&mut self, lines: i32) -> bool {
        if self.worker_pane.workers.is_empty() {
            return false;
        }
        let last = self.worker_pane.workers.len() as i64 - 1;
        let next =
            (self.worker_pane.selected_worker as i64 + i64::from(lines)).clamp(0, last) as usize;
        if next == self.worker_pane.selected_worker {
            return false;
        }
        self.worker_pane.selected_worker = next;
        self.worker_pane.detail_scroll = ScrollPosition::Offset(0);
        self.invalidate_selection();
        true
    }

    /// Worker-list navigation WITHOUT stealing the focus (wheel over
    /// the list must not move the user's focus, plan §5.4).
    pub(super) fn select_worker_quiet(&mut self, delta: isize) {
        if self.worker_pane.workers.is_empty() {
            return;
        }
        let n = self.worker_pane.workers.len() as isize;
        let next = (self.worker_pane.selected_worker as isize + delta).rem_euclid(n) as usize;
        if next != self.worker_pane.selected_worker {
            self.worker_pane.selected_worker = next;
            self.worker_pane.detail_scroll = ScrollPosition::Offset(0);
            // A worker switch clears detail selections (plan §5.4.4).
            self.invalidate_selection();
        }
    }

    // ------------------------------------------------ keyboard selection

    /// The keyboard-selection mode keys (plan §5.4.6): returns true
    /// when the key was consumed. `v` enters and anchors, `y`/Enter
    /// copies through the same extraction the mouse uses.
    pub(super) fn kbd_select_key(&mut self, k: crossterm::event::KeyEvent) -> Option<MouseOutcome> {
        use crossterm::event::KeyCode;
        let Some(state) = self.selecting.kbd_select else {
            return Some(MouseOutcome::Ignored);
        };
        let pane = state.pane;
        let total = match pane {
            Pane::Conversation => self.transcript.row_index.total,
            Pane::WorkerDetails => self.worker_pane.detail_cache.rows.len(),
            _ => 0,
        };
        let move_cursor = |cursor: &mut (usize, u16), drow: isize, dcol: isize| {
            if drow != 0 {
                cursor.0 = cursor
                    .0
                    .saturating_add_signed(drow)
                    .min(total.saturating_sub(1));
            }
            if dcol != 0 {
                cursor.1 = cursor.1.saturating_add_signed(dcol as i16);
            }
        };
        match k.code {
            KeyCode::Esc => {
                self.selecting.kbd_select = None;
                self.selecting.selection = None;
            }
            KeyCode::Char('v') => {
                if state.anchor.is_none() {
                    // The anchor drops where the cursor stands; further
                    // motion extends the selection.
                    self.selecting.kbd_select = Some(KbdSelect {
                        anchor: Some(state.cursor),
                        ..state
                    });
                } else {
                    self.selecting.kbd_select = None;
                    self.selecting.selection = None;
                }
            }
            KeyCode::Char('y') | KeyCode::Enter => {
                if let Some(anchor) = state.anchor {
                    let selection = Selection {
                        pane,
                        anchor,
                        head: state.cursor,
                        generation: state.generation,
                    };
                    self.selecting.kbd_select = None;
                    return Some(self.copy_selection_outcome(selection));
                }
                // No anchor: a plain Enter inside keyboard selection is
                // inert (fold navigation lives outside this mode).
                return Some(MouseOutcome::Ignored);
            }
            KeyCode::Left => {
                // One GRAPHEME back — a wide glyph is a single step,
                // never a raw cell (plan §5.4.6).
                let mut cursor = state.cursor;
                let graphemes = row_graphemes(self, pane, cursor.0);
                if let Some(prev) = graphemes
                    .iter()
                    .filter(|(start, _)| *start < cursor.1)
                    .last()
                {
                    cursor.1 = prev.0;
                } else {
                    cursor.1 = 0;
                }
                self.selecting.kbd_select = Some(KbdSelect { cursor, ..state });
            }
            KeyCode::Right => {
                let mut cursor = state.cursor;
                let graphemes = row_graphemes(self, pane, cursor.0);
                if let Some((start, width)) = graphemes
                    .iter()
                    .find(|(start, width)| {
                        cursor.1 < start.saturating_add(*width) && cursor.1 >= *start
                    })
                    .copied()
                {
                    cursor.1 = start.saturating_add(width);
                } else if let Some((start, _)) = graphemes
                    .iter()
                    .find(|(start, _)| *start > cursor.1)
                    .copied()
                {
                    cursor.1 = start;
                }
                cursor.1 = cursor.1.min(row_end(self, pane, cursor.0));
                self.selecting.kbd_select = Some(KbdSelect { cursor, ..state });
            }
            KeyCode::Char('w') | KeyCode::Char('b') => {
                // Word motion (plan §5.4.6): words are runs of
                // alphanumeric graphemes; blanks and punctuation are
                // separators. `w` moves to the next word's start,
                // `b` to the previous word's start, crossing rows.
                let forward = k.code == KeyCode::Char('w');
                let total_rows = total.max(1);
                let mut cursor = state.cursor;
                let word_starts = |ui: &Ui, row: usize| -> Vec<u16> {
                    let graphemes = row_grapheme_texts(ui, pane, row);
                    let mut starts = Vec::new();
                    let mut in_word = false;
                    for (start, _, text) in &graphemes {
                        let word_char = text.chars().any(|c| c.is_alphanumeric());
                        if word_char && !in_word {
                            starts.push(*start);
                        }
                        in_word = word_char;
                    }
                    starts
                };
                if forward {
                    // The strictness of the comparison differs between
                    // the starting row and rows hopped INTO: on a fresh
                    // row the cursor sits at column 0 and a word that
                    // STARTS at column 0 is a legal landing — `>` would
                    // skip exactly that word (review defect: cross-row
                    // `w` jumped past the new row's first word).
                    let mut strict = true;
                    'rows: loop {
                        let starts = word_starts(self, cursor.0);
                        let hit = if strict {
                            starts.iter().find(|col| **col > cursor.1)
                        } else {
                            starts.iter().find(|col| **col >= cursor.1)
                        };
                        if let Some(&col) = hit {
                            cursor.1 = col;
                            break;
                        }
                        if cursor.0 + 1 >= total_rows {
                            cursor.1 = row_end(self, pane, cursor.0);
                            break;
                        }
                        cursor.0 += 1;
                        cursor.1 = 0;
                        strict = false;
                    }
                } else {
                    'rows: loop {
                        let starts = word_starts(self, cursor.0);
                        if let Some(&col) = starts.iter().rev().find(|col| **col < cursor.1) {
                            cursor.1 = col;
                            break;
                        }
                        if cursor.0 == 0 {
                            cursor.1 = 0;
                            break;
                        }
                        cursor.0 -= 1;
                        cursor.1 = row_end(self, pane, cursor.0).saturating_add(1);
                        if word_starts(self, cursor.0).is_empty() {
                            continue 'rows;
                        }
                        // Re-scan this row with the cursor at its end.
                        let starts = word_starts(self, cursor.0);
                        if let Some(&col) = starts.iter().rev().find(|col| **col < cursor.1) {
                            cursor.1 = col;
                            break;
                        }
                        continue 'rows;
                    }
                }
                self.selecting.kbd_select = Some(KbdSelect { cursor, ..state });
            }
            KeyCode::Up => {
                let mut cursor = state.cursor;
                move_cursor(&mut cursor, -1, 0);
                self.selecting.kbd_select = Some(KbdSelect { cursor, ..state });
                // Cursor past the viewport top scrolls (plan §5.4.6).
                self.scroll_pane(pane, -1);
                self.selecting.kbd_select = Some(KbdSelect { cursor, ..state });
            }
            KeyCode::Down => {
                let mut cursor = state.cursor;
                move_cursor(&mut cursor, 1, 0);
                self.selecting.kbd_select = Some(KbdSelect { cursor, ..state });
                self.scroll_pane(pane, 1);
                self.selecting.kbd_select = Some(KbdSelect { cursor, ..state });
            }
            KeyCode::Home => {
                self.selecting.kbd_select = Some(KbdSelect {
                    cursor: (state.cursor.0, 0),
                    ..state
                });
            }
            KeyCode::End => {
                // The row's real content end — never a magic large
                // number (review: End set column 32767).
                let end = row_end(self, pane, state.cursor.0);
                self.selecting.kbd_select = Some(KbdSelect {
                    cursor: (state.cursor.0, end),
                    ..state
                });
            }
            KeyCode::PageUp => {
                let page = self.page_len(pane);
                let mut cursor = state.cursor;
                move_cursor(&mut cursor, -(page as isize), 0);
                self.selecting.kbd_select = Some(KbdSelect { cursor, ..state });
                self.scroll_pane(pane, -(page as isize));
            }
            KeyCode::PageDown => {
                let page = self.page_len(pane);
                let mut cursor = state.cursor;
                move_cursor(&mut cursor, page as isize, 0);
                self.selecting.kbd_select = Some(KbdSelect { cursor, ..state });
                self.scroll_pane(pane, page as isize);
            }
            _ => {
                // Unbound keys are NOT consumed: the caller exits the
                // selection and either refocuses the input (printable
                // editing keys) or redispatches at the current focus
                // (Tab, Ctrl+D, …) — redesign §4.3.
                return None;
            }
        }
        Some(MouseOutcome::Ignored)
    }

    /// One page of a scrollable pane: `max(visible - 2, 1)` rows of
    /// the LAST painted frame; 1 when the pane was not visible.
    pub(super) fn page_len(&self, pane: Pane) -> u16 {
        self.hitmap
            .geom(pane)
            .map(|geom| geom.rect.height.saturating_sub(2).max(1))
            .unwrap_or(1)
    }

    /// `v` enters keyboard selection in the focused scrollable pane
    /// (plan §5.4.6): the cursor lands at the viewport's first row.
    pub(super) fn enter_kbd_select(&mut self) {
        let (pane, first, generation) = match self.focus {
            Focus::Conversation => {
                let first = match self.transcript.conversation_scroll {
                    ScrollPosition::Tail => self.transcript.conversation_max,
                    ScrollPosition::Offset(n) => n,
                };
                (
                    Pane::Conversation,
                    first,
                    self.transcript.row_index.generation,
                )
            }
            Focus::WorkerDetails => {
                let first = match self.worker_pane.detail_scroll {
                    ScrollPosition::Tail => self.worker_pane.detail_max,
                    ScrollPosition::Offset(n) => n,
                };
                (
                    Pane::WorkerDetails,
                    first,
                    self.transcript.row_index.generation,
                )
            }
            _ => return,
        };
        self.selecting.selection = None;
        self.selecting.kbd_select = Some(KbdSelect {
            pane,
            cursor: (first, 0),
            anchor: None,
            generation,
        });
    }
}

// ================================================================ tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::state::{Focus, Ui};
    use crate::tui::transcript::{EntryKind, RowCopy, RowTarget};
    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::layout::Rect;

    fn layout(ui: &mut Ui, width: u16) {
        ui.ensure_layout(width);
    }

    fn geom(rect: Rect, first_row: usize, content_w: u16) -> crate::tui::hitmap::PaneGeom {
        crate::tui::hitmap::PaneGeom {
            rect,
            first_row,
            content_w,
            thumb: None,
        }
    }

    fn press(x: u16, y: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }
    }
    fn drag_to(x: u16, y: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }
    }
    fn release(x: u16, y: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// §8.1 pane_coordinate_formula: the scrollbar column never
    /// participates, decor counts as content start, separators count
    /// as global rows, and both cells of a wide glyph copy whole.
    #[test]
    fn pane_coordinate_formula() {
        let mut ui = Ui::new();
        ui.push_answer("汉字abc 英");
        ui.push_answer("second");
        layout(&mut ui, 40);
        let rect = Rect {
            x: 2,
            y: 1,
            width: 42,
            height: 20,
        };
        let g = geom(rect, 0, 40);
        // Inside content: row 0, decor of an answer is 2 cells — a
        // click on the decor reads col 0, inside the text reads lx−2.
        assert_eq!(
            conv_position(&ui, &g, 2, 1),
            Some((0, 0)),
            "decor counts as content start"
        );
        // Answer decor is three blank cells (redesign §2.1): a click
        // inside the decor still reads col 0, the text reads lx−3.
        assert_eq!(conv_position(&ui, &g, 2 + 3, 1), Some((0, 0)));
        assert_eq!(conv_position(&ui, &g, 2 + 3 + 2, 1), Some((0, 2)));
        // The scrollbar column (lx == content_w) yields nothing.
        assert_eq!(
            conv_position(&ui, &g, 2 + 40, 1),
            None,
            "scrollbar column excluded"
        );
        // Row below the entry: the second entry follows a separator —
        // total rows are row-index global rows.
        let sep_row = ui.transcript.row_index.starts[1] - 1;
        let y_sep = 1 + sep_row as u16;
        assert_eq!(
            conv_position(&ui, &g, 4, y_sep).map(|(row, _)| row),
            Some(sep_row),
            "separator rows count in global numbering"
        );
        // Outside the rect: nothing.
        assert_eq!(conv_position(&ui, &g, 1, 1), None);
        assert_eq!(conv_position(&ui, &g, 2, 0), None);
    }

    /// §8.1 empty_pane_and_zero_scroll_range: no panics, no state
    /// changes on clicks/drags/scrolls over empty or unscrollable
    /// panes.
    #[test]
    fn empty_pane_and_zero_scroll_range() {
        let mut ui = Ui::new();
        layout(&mut ui, 40);
        let rect = Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 20,
        };
        ui.hitmap.push_geom(Pane::Conversation, geom(rect, 0, 39));
        ui.hitmap.push(rect, HitTarget::Pane(Pane::Conversation));
        for event in [press(5, 5), drag_to(8, 8), release(8, 8)] {
            let outcome = ui.mouse(event);
            assert!(matches!(outcome, MouseOutcome::Ignored));
        }
        // Scroll on an empty pane: still in range, never negative.
        ui.mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        assert!(matches!(
            ui.transcript.conversation_scroll,
            ScrollPosition::Tail | ScrollPosition::Offset(0)
        ));
    }

    /// §8.1 scrollbar_drag_from_thumb_middle: grabbing the middle of
    /// the thumb keeps the grab offset — the thumb never jumps to the
    /// pointer.
    #[test]
    fn scrollbar_drag_from_thumb_middle() {
        let mut ui = Ui::new();
        for n in 0..30 {
            ui.push_answer(&format!("answer number {n}"));
        }
        layout(&mut ui, 40);
        let rect = Rect {
            x: 0,
            y: 0,
            width: 41,
            height: 20,
        };
        let total = ui.transcript.row_index.total;
        let max = total.saturating_sub(20);
        assert!(max > 0, "content scrolls");
        ui.transcript.conversation_max = max;
        // Thumb: len = 20*20/total; top at scroll 0 is 0.
        let len = ((20usize * 20) / total.max(1)).max(1).min(20) as u16;
        let mut g = geom(rect, 0, 40);
        g.thumb = Some((0, len));
        ui.hitmap.push_geom(Pane::Conversation, g);
        let sx = rect.x + 40;
        ui.hitmap.push(
            Rect {
                x: sx,
                y: 0,
                width: 1,
                height: 20,
            },
            HitTarget::Scrollbar(Pane::Conversation),
        );
        // Grab INSIDE the thumb at offset 1 (row 1 of the track when
        // the thumb starts at 0 and len ≥ 2).
        assert!(len >= 2, "test needs a multi-row thumb");
        ui.mouse(press(sx, 1));
        let drag = ui.selecting.drag.expect("a scrollbar drag started");
        assert_eq!(
            drag.scrollbar_grab,
            Some(1),
            "the grab offset inside the thumb is kept"
        );
        // Drag to track row 4: target = (4−1)×max/track — NOT the
        // position of row 4 itself.
        ui.mouse(drag_to(sx, 4));
        let target = (4usize - 1) * max / 20;
        match ui.transcript.conversation_scroll {
            ScrollPosition::Offset(n) => {
                assert_eq!(n, target.min(max), "thumb keeps its grab offset")
            }
            ScrollPosition::Tail => assert_eq!(max, target.min(max)),
        }
    }

    /// §8.1 selection_across_separator_rows: two entries copy with one
    /// empty line between them.
    #[test]
    fn selection_across_separator_rows() {
        let mut ui = Ui::new();
        ui.push_answer("first answer");
        ui.push_answer("second answer");
        layout(&mut ui, 60);
        let total = ui.transcript.row_index.total;
        let copied = crate::tui::transcript::select(
            &ui.transcript.history,
            &ui.transcript.row_index,
            (0, 0),
            (total - 1, u16::MAX),
        );
        assert_eq!(
            copied, "first answer\n\nsecond answer",
            "one empty separator line"
        );
    }

    /// C1 geometry consistency: a drag released AFTER an unpainted
    /// transcript append still extracts exactly the painted rows the
    /// user saw — the row index is a snapshot of the last frame, so
    /// the copy neither shifts into the new entry nor panics nor
    /// fabricates rows for content never painted.
    #[test]
    fn drag_spanning_unpainted_append_copies_painted_content() {
        let mut ui = Ui::new();
        ui.push_answer("painted row zero");
        ui.push_answer("painted row one");
        layout(&mut ui, 60);
        // Snapshot the index state the painted frame used.
        let painted_total = ui.transcript.row_index.total;
        // Rows visible before relayout: two answers, one separator
        // between → total 3.
        assert_eq!(painted_total, 3, "two entries plus separator");
        // An append arrives but no frame paints it yet (batched input
        // or a host event mid-batch).
        ui.push_answer("UNPAINTED newcomer");
        assert!(
            ui.transcript.row_index.total < ui.transcript.history.len() + 2,
            "the index still describes the painted frame"
        );
        // The drag the user completed spans exactly the painted rows.
        let copied = crate::tui::transcript::select(
            &ui.transcript.history,
            &ui.transcript.row_index,
            (0, 0),
            (painted_total - 1, u16::MAX),
        );
        assert_eq!(
            copied, "painted row zero\n\npainted row one",
            "extraction is the painted content, exactly"
        );
        assert!(
            !copied.contains("UNPAINTED"),
            "unpainted content never leaks into a copy"
        );
        // Coordinates BEYOND the painted frame resolve to nothing —
        // the user could not have seen those rows.
        assert_eq!(
            crate::tui::transcript::select(
                &ui.transcript.history,
                &ui.transcript.row_index,
                (painted_total + 1, 0),
                (painted_total + 2, u16::MAX),
            ),
            "",
            "rows beyond the painted frame copy nothing"
        );
    }

    /// §8.1 click_after_layout_change_uses_entry_id: a click resolves
    /// the target ENTRY, not the position — rows deleted after the
    /// frame cannot redirect it.
    #[test]
    fn click_after_layout_change_uses_entry_id() {
        use crate::tui::transcript::{ToolCard, ToolPhase};
        let mut ui = Ui::new();
        ui.push_notice(crate::tui::transcript::NoticeLevel::Info, "a notice");
        let card_index = ui.push_tool(ToolCard {
            live: None,
            call_id: "c1".into(),
            name: "bash".into(),
            args_preview: "ls".into(),
            args_truncated: false,
            task_id: None,
            phase: ToolPhase::Finished {
                outcome: crate::event::ToolOutcome::Succeeded,
                elapsed_ms: 10,
                output_chars: 3,
                output: Some(crate::event::ToolOutputPreview {
                    text: "out".into(),
                    truncated: false,
                }),
            },
        });
        layout(&mut ui, 60);
        let card_id = ui.transcript.history[card_index].id;
        // Delete the notice ABOVE the card — the index shifts.
        ui.transcript.history.remove(0);
        layout(&mut ui, 60);
        // A click carrying the card's EntryId still toggles the CARD.
        let before = ui.transcript.history[0].expanded;
        if let Some(&index) = ui.transcript.row_index.ids.get(&card_id) {
            ui.toggle_fold(index);
        }
        assert_ne!(
            ui.transcript.history[0].expanded, before,
            "the card toggled by id"
        );
        assert!(
            matches!(ui.transcript.history[0].kind, EntryKind::Tool(_)),
            "the id lands on the card"
        );
        assert!(
            ui.selecting.selection.is_none(),
            "folding invalidates selections"
        );
    }

    /// §8.1 selection_cleared_on_invalidation: resize, folds, tab
    /// switches, deletions, snapshots and equal-height replacements
    /// clear; pure tail appends keep the selection.
    #[test]
    fn selection_cleared_on_invalidation() {
        let mut ui = Ui::new();
        ui.push_answer("base answer");
        layout(&mut ui, 60);
        let generation = ui.transcript.row_index.generation;
        ui.selecting.selection = Some(((0, 0), (0, 5), generation));
        // Pure tail append keeps the generation — selection survives.
        ui.push_answer("appended");
        let bumped = ui.ensure_layout(60);
        if !bumped {
            assert!(
                ui.selecting.selection.is_some(),
                "pure append keeps the selection"
            );
        }
        // Equal-height replacement bumps the generation: cleared.
        let generation2 = ui.transcript.row_index.generation;
        ui.selecting.selection = Some(((0, 0), (0, 5), generation2));
        ui.transcript.history[0].source = "xxxx xxxxxxx".into();
        ui.transcript.history[0].text = "xxxx xxxxxxx".into();
        ui.transcript.history[0].revision = ui.transcript.history[0].revision.wrapping_add(1);
        ui.transcript.history[0].layout = None;
        let bumped = ui.ensure_layout(60);
        assert!(bumped, "equal-height replacement bumps the generation");
        // The render-time guard clears stale selections.
        if let Some((_, _, sel_gen)) = ui.selecting.selection
            && sel_gen != ui.transcript.row_index.generation
        {
            ui.selecting.selection = None;
        }
        assert!(
            ui.selecting.selection.is_none(),
            "stale-generation selection cleared"
        );
        // Direct invalidation paths.
        ui.selecting.selection = Some(((0, 0), (0, 5), ui.transcript.row_index.generation));
        ui.invalidate_selection();
        assert!(
            ui.selecting.selection.is_none()
                && ui.selecting.kbd_select.is_none()
                && ui.selecting.drag.is_none()
        );
    }

    /// §8.1 keyboard_selection_copies: `v` + movement + `y` extracts
    /// exactly what the same-range mouse selection would.
    #[test]
    fn keyboard_selection_copies() {
        let mut ui = Ui::new();
        ui.push_answer("keyboard copy test line");
        layout(&mut ui, 60);
        ui.focus = Focus::Conversation;
        ui.enter_kbd_select();
        assert!(ui.selecting.kbd_select.is_some());
        // Move right three cells, anchor, move right three more, copy.
        for key in [
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        ] {
            ui.kbd_select_key(key);
        }
        let outcome = ui.kbd_select_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        let Some(super::MouseOutcome::Copy(selection)) = outcome else {
            panic!("y copies the selection");
        };
        let text = selection_text(&ui, &selection);
        // Columns 3..6 of the answer body — the mouse twin is the
        // same range through transcript::select.
        let expected = crate::tui::transcript::select(
            &ui.transcript.history,
            &ui.transcript.row_index,
            (0, 3),
            (0, 6),
        );
        assert_eq!(text, expected, "keyboard and mouse extractions agree");
        assert!(!text.is_empty());
    }

    /// §8.1 detail_fold_navigation: n/Enter toggles activity fold
    /// items in the detail focus.
    #[test]
    fn detail_fold_navigation() {
        use crate::worker::activity::{ActivityEntry, ToolActivity, WorkerActivity};
        let mut ui = Ui::new();
        ui.event(crate::worker::WorkerEvent::Queued {
            task_id: "task".into(),
            delegation_prompt: "do".into(),
            resumed_from: None,
        });
        ui.worker_pane.workers[0].activity = WorkerActivity {
            entries: vec![
                ActivityEntry::Tool(ToolActivity {
                    id: "t1".into(),
                    title: "read file".into(),
                    status: crate::protocol::ToolStatus::Completed,
                    read_only: true,
                }),
                ActivityEntry::Thinking("deep thought".into()),
            ],
            truncated: false,
        };
        ui.worker_pane.worker_tab = crate::tui::state::WorkerTab::Activity;
        ui.focus = Focus::WorkerDetails;
        let rows = crate::tui::sidebar::detail_rows(
            &ui.worker_pane.workers[0],
            ui.worker_pane.worker_tab,
            60,
            &ui.palette,
            &ui.worker_pane.detail_folds,
            std::time::Instant::now(),
        )
        .rows;
        let mut items = Vec::new();
        let mut item = 0u32;
        for (row_index, row) in rows.iter().enumerate() {
            if row.target == Some(RowTarget::ToggleFold) {
                items.push((item, row_index));
                item += 1;
            }
        }
        ui.worker_pane.detail_cache.rows = rows;
        ui.worker_pane.detail_cache.fold_items = items;
        assert_eq!(
            ui.worker_pane.detail_cache.fold_items.len(),
            2,
            "tool and thinking are fold items"
        );
        ui.fold_navigate(1);
        assert_eq!(ui.worker_pane.detail_fold_highlight, Some(0));
        ui.fold_toggle_highlighted();
        assert!(
            ui.worker_pane
                .detail_folds
                .contains(&("task".to_owned(), 0u32)),
            "enter toggles the highlighted detail fold"
        );
    }

    /// §8.1 mouse_up_copies_nonempty_selection: drag-release copies
    /// with honest feedback state; a bare click sends nothing and
    /// clears nothing.
    #[test]
    fn mouse_up_copies_nonempty_selection() {
        let mut ui = Ui::new();
        ui.push_answer("drag me across the pane");
        layout(&mut ui, 60);
        let rect = Rect {
            x: 0,
            y: 0,
            width: 61,
            height: 20,
        };
        ui.hitmap.push(rect, HitTarget::Pane(Pane::Conversation));
        ui.hitmap.push_geom(Pane::Conversation, geom(rect, 0, 60));
        // A bare click: nothing copies.
        ui.mouse(press(5, 0));
        let outcome = ui.mouse(release(5, 0));
        assert!(
            matches!(outcome, MouseOutcome::Ignored),
            "a click copies nothing"
        );
        // A real drag: the copy outcome carries the selection.
        ui.mouse(press(4, 0));
        ui.mouse(drag_to(12, 0));
        let outcome = ui.mouse(release(12, 0));
        let MouseOutcome::Copy(selection) = outcome else {
            panic!("a non-empty drag copies on release");
        };
        let text = selection_text(&ui, &selection);
        assert!(!text.is_empty(), "the drag extracted text");
        // The highlight stays on screen after the copy.
        assert!(
            ui.selecting.selection.is_some(),
            "the highlight persists for verification"
        );
        // Esc clears it.
        ui.selecting.selection = None;
    }

    /// §8.1 copy_emits_osc52_and_honest_feedback: bytes match
    /// crossterm's encoding exactly, the feedback never claims a
    /// completed copy, and the tmux hint ships once.
    #[test]
    fn copy_emits_osc52_and_honest_feedback() {
        use base64::Engine;
        let bytes = osc52_bytes("abc");
        let expected_payload = base64::engine::general_purpose::STANDARD.encode("abc");
        let expected = format!("\x1b]52;c;{expected_payload}\x1b\\").into_bytes();
        assert_eq!(
            bytes, expected,
            "exact CopyToClipboard encoding incl. terminator"
        );
        assert!(copy_feedback(3, 3, false).starts_with("已发送复制请求"));
        assert!(copy_feedback(3, 3, true).contains("set-clipboard on"));
        assert_eq!(copy_feedback(0, 0, false), "选区为空");
        assert_eq!(copy_feedback(1, COPY_LIMIT + 1, false), "选区过大，未复制");
    }

    /// §8.1 hitmap_prefers_overlay: registrations later in the frame
    /// win the hit lookup.
    #[test]
    fn hitmap_prefers_overlay() {
        let mut hitmap = crate::tui::hitmap::HitMap::new();
        let big = Rect {
            x: 0,
            y: 0,
            width: 50,
            height: 20,
        };
        hitmap.push(big, HitTarget::Pane(Pane::Conversation));
        let overlay_rect = Rect {
            x: 10,
            y: 5,
            width: 20,
            height: 6,
        };
        hitmap.push(overlay_rect, HitTarget::Pane(Pane::Overlay));
        assert_eq!(
            hitmap.hit(15, 7),
            Some(&HitTarget::Pane(Pane::Overlay)),
            "the overlay wins inside its rect"
        );
        assert_eq!(
            hitmap.hit(1, 1),
            Some(&HitTarget::Pane(Pane::Conversation)),
            "the pane wins outside it"
        );
    }

    /// §8.1 wheel_scrolls_pane_under_cursor: scrolling over the detail
    /// pane never moves the conversation, focus notwithstanding.
    #[test]
    fn wheel_scrolls_pane_under_cursor() {
        let mut ui = Ui::new();
        for n in 0..20 {
            ui.push_answer(&format!("row {n}"));
        }
        layout(&mut ui, 40);
        ui.transcript.conversation_max = 10;
        ui.worker_pane.detail_max = 7;
        ui.focus = Focus::Input;
        let conv_rect = Rect {
            x: 0,
            y: 0,
            width: 30,
            height: 15,
        };
        let detail_rect = Rect {
            x: 31,
            y: 0,
            width: 30,
            height: 15,
        };
        ui.hitmap
            .push(conv_rect, HitTarget::Pane(Pane::Conversation));
        ui.hitmap
            .push(detail_rect, HitTarget::Pane(Pane::WorkerDetails));
        // The batch reads the LAST PAINTED frame's geometry for its
        // per-batch limit — register the pane geoms the frame would.
        ui.hitmap
            .push_geom(Pane::Conversation, geom(conv_rect, 0, 28));
        ui.hitmap
            .push_geom(Pane::WorkerDetails, geom(detail_rect, 0, 28));
        let wheel_down = |x, y| MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        };
        // Over the detail pane: the detail scrolls, the conversation
        // does not.
        // One row per wheel event (WHEEL_LINES = 1, redesign §3.3).
        ui.mouse(wheel_down(35, 5));
        assert_eq!(ui.worker_pane.detail_scroll, ScrollPosition::Offset(1));
        assert!(matches!(
            ui.transcript.conversation_scroll,
            ScrollPosition::Tail
        ));
        // Over the conversation: scrolling UP moves it off the tail;
        // the detail stays untouched.
        let wheel_up = |x, y| MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        };
        ui.mouse(wheel_up(5, 5));
        assert_eq!(
            ui.worker_pane.detail_scroll,
            ScrollPosition::Offset(1),
            "detail untouched"
        );
        assert!(matches!(
            ui.transcript.conversation_scroll,
            ScrollPosition::Offset(_)
        ));
    }

    /// §8.1 click_toggles_tool_card: the fold row click flips the
    /// card's expansion.
    #[test]
    fn click_toggles_tool_card() {
        use crate::tui::transcript::{ToolCard, ToolPhase};
        let mut ui = Ui::new();
        let index = ui.push_tool(ToolCard {
            live: None,
            call_id: "c1".into(),
            name: "bash".into(),
            args_preview: "ls".into(),
            args_truncated: false,
            task_id: None,
            phase: ToolPhase::Replayed { result: None },
        });
        layout(&mut ui, 60);
        let id = ui.transcript.history[index].id;
        let rect = Rect {
            x: 0,
            y: 0,
            width: 61,
            height: 20,
        };
        ui.hitmap.push(rect, HitTarget::Pane(Pane::Conversation));
        ui.hitmap.push_geom(Pane::Conversation, geom(rect, 0, 60));
        ui.hitmap.push(
            Rect {
                x: 0,
                y: 0,
                width: 60,
                height: 1,
            },
            HitTarget::Toggle(id),
        );
        // A click (press + release without motion) toggles the fold.
        ui.mouse(press(5, 0));
        let outcome = ui.mouse(release(5, 0));
        assert!(matches!(outcome, MouseOutcome::Ignored));
        assert!(
            ui.transcript.history[index].expanded,
            "the click expanded the card"
        );
    }

    /// §8.1 drag_selection_stays_in_pane: dragging past the pane edge
    /// clamps the endpoint inside and autoscrolls one row per event.
    #[test]
    fn drag_selection_stays_in_pane() {
        let mut ui = Ui::new();
        for n in 0..30 {
            ui.push_answer(&format!("line {n}"));
        }
        layout(&mut ui, 60);
        let rect = Rect {
            x: 0,
            y: 0,
            width: 61,
            height: 10,
        };
        ui.transcript.conversation_max = ui.transcript.row_index.total.saturating_sub(10);
        ui.hitmap.push(rect, HitTarget::Pane(Pane::Conversation));
        ui.hitmap.push_geom(Pane::Conversation, geom(rect, 0, 60));
        ui.mouse(press(4, 2));
        // Drag BELOW the pane bottom (y = 30): autoscroll + clamped end.
        ui.mouse(drag_to(70, 30));
        if let Some((anchor, head, _)) = ui.selecting.selection {
            assert!(
                head.0 < ui.transcript.row_index.total,
                "the endpoint stays inside the pane rows"
            );
            let _ = anchor;
        } else {
            panic!("the drag produced a selection");
        }
        // The conversation scrolled by the autoscroll step.
        assert!(
            !matches!(ui.transcript.conversation_scroll, ScrollPosition::Offset(0))
                || ui.transcript.conversation_max == 0,
            "the out-of-pane drag autoscrolled"
        );
    }

    /// §8.1 click_question_option_revalidates: a click on a stale
    /// question sends nothing; a live one flows as AnswerOption.
    #[test]
    fn click_question_option_revalidates() {
        // The full revalidation chain is covered by the P4 drawer
        // tests; here the mouse layer must NEVER emit an answer for
        // an unknown key.
        let mut ui = Ui::new();
        let key = crate::tui::hitmap::QuestionKey {
            address: crate::worker::runtime::WorkerAddress {
                task_id: "ghost".into(),
                generation: uuid::Uuid::new_v4(),
            },
            request_id: "q1".into(),
        };
        ui.hitmap.push(
            Rect {
                x: 0,
                y: 0,
                width: 30,
                height: 1,
            },
            HitTarget::QuestionOption {
                instance: 1,
                key: key.clone(),
                option_id: "allow".into(),
            },
        );
        ui.mouse(press(3, 0));
        let outcome = ui.mouse(release(3, 0));
        assert!(
            matches!(outcome, MouseOutcome::Ignored),
            "a resolved/unknown key never emits an answer"
        );
        // A live permission question with a listed option DOES flow.
        let question = crate::worker::runtime::WorkerQuestion {
            instance: 1,
            request_id: "q1".into(),
            method: "session/request_permission".into(),
            title: "allow?".into(),
            details: serde_json::json!({
                "options": [{"optionId": "allow", "kind": "allow_once"}]
            }),
        };
        ui.questions.enqueue(key.clone(), question);
        ui.mouse(press(3, 0));
        let outcome = ui.mouse(release(3, 0));
        assert!(
            matches!(outcome, MouseOutcome::AnswerOption { key: k, option_id } if k == key && option_id == "allow"),
            "a live listed option flows through the keyboard path"
        );
    }

    /// §5.4.5 wide-glyph copy: an endpoint on the right half of a
    /// double-width character copies the WHOLE glyph.
    #[test]
    fn wide_glyph_copies_whole() {
        let mut ui = Ui::new();
        ui.push_answer("汉字ab");
        layout(&mut ui, 60);
        // 汉 occupies cells 0-1 (inside the answer decor the content
        // starts at col 0 for select()). Selecting cells 1..2 must
        // include BOTH halves of 汉 but not 字's second cell logic —
        // graphemes copy whole when either cell is inside.
        let copied = crate::tui::transcript::select(
            &ui.transcript.history,
            &ui.transcript.row_index,
            (0, 1),
            (0, 2),
        );
        assert_eq!(
            copied, "汉字",
            "whole glyphs, never torn halves: {copied:?}"
        );
    }

    /// §5.4.5 partial table selection copies only the covered cells'
    /// display text — never the box lines.
    #[test]
    fn table_partial_selection_copies_only_covered_cells() {
        let md = "| aa | bb |\n| --- | --- |\n| 11 | 22 |\n";
        let rows = crate::tui::markdown::render(md, 50, &ui_palette());
        let mut entry = crate::tui::transcript::Entry::new(
            crate::tui::transcript::EntryId(1),
            EntryKind::Answer,
            md.to_owned(),
        );
        entry.text = md.to_owned();
        entry.layout = Some(crate::tui::transcript::EntryLayout {
            width: 50,
            theme_rev: 0,
            revision: entry.revision,
            rows,
        });
        let entries = vec![entry];
        let index = crate::tui::transcript::RowIndex::build(&entries, 1);
        // A narrow column selection over the data row: only covered
        // glyphs, no box characters.
        for global in 0..index.total {
            if let Some(crate::tui::transcript::RowRef::Row(id, local)) =
                index.row_at(&entries, global)
            {
                let ei = index.ids[&id];
                let row = &entries[ei].layout.as_ref().unwrap().rows[local];
                if let RowCopy::TableRow { cells, .. } = &row.copy
                    && cells.first().is_some_and(|cell| cell == "11")
                {
                    let copied =
                        crate::tui::transcript::select(&entries, &index, (global, 2), (global, 3));
                    assert!(
                        !copied.contains('│'),
                        "no box lines in a partial selection: {copied:?}"
                    );
                    return;
                }
            }
        }
        panic!("no table data row found");
    }

    fn ui_palette() -> crate::tui::theme::Palette {
        crate::tui::theme::Palette::resolve(
            crate::tui::theme::ThemeMode::Dark,
            crate::tui::theme::ColorDepth::TrueColor,
        )
    }
    /// Review blocker 1: press on Alpha's option, frame rebuilds with
    /// ONLY Beta's question at the same coordinates, release — nothing
    /// may be answered: press and release targets mismatch.
    #[test]
    fn click_release_must_match_press_target() {
        use crate::worker::runtime::{WorkerAddress, WorkerQuestion};
        use uuid::Uuid;
        let alpha = crate::tui::hitmap::QuestionKey {
            address: WorkerAddress {
                task_id: "Alpha".into(),
                generation: Uuid::nil(),
            },
            request_id: "shared".into(),
        };
        let beta = crate::tui::hitmap::QuestionKey {
            address: WorkerAddress {
                task_id: "Beta".into(),
                generation: Uuid::nil(),
            },
            request_id: "shared".into(),
        };
        let rect = Rect {
            x: 0,
            y: 0,
            width: 30,
            height: 1,
        };
        let mut ui = Ui::new();
        for key in [alpha.clone(), beta.clone()] {
            ui.questions.enqueue(
                key,
                WorkerQuestion {
                    instance: 1,
                    request_id: "shared".into(),
                    method: "session/request_permission".into(),
                    title: "q".into(),
                    details: serde_json::json!({
                        "options": [{"optionId": "decline", "kind": "reject_once"}]
                    }),
                },
            );
        }
        // Press resolves Alpha's option.
        ui.hitmap.push(
            rect,
            HitTarget::QuestionOption {
                instance: 1,
                key: alpha.clone(),
                option_id: "decline".into(),
            },
        );
        ui.mouse(press(3, 0));
        // The frame rebuilds: the SAME pixels now name Beta.
        ui.hitmap.clear();
        ui.hitmap.push(
            rect,
            HitTarget::QuestionOption {
                instance: 1,
                key: beta.clone(),
                option_id: "decline".into(),
            },
        );
        let outcome = ui.mouse(release(3, 0));
        assert!(
            matches!(outcome, MouseOutcome::Ignored),
            "press/release target mismatch never answers"
        );
    }

    /// The press target survives only while identical: SAME question,
    /// SAME option, SAME generation flows through.
    #[test]
    fn click_release_same_target_dispatches() {
        use crate::worker::runtime::{WorkerAddress, WorkerQuestion};
        use uuid::Uuid;
        let key = crate::tui::hitmap::QuestionKey {
            address: WorkerAddress {
                task_id: "Alpha".into(),
                generation: Uuid::nil(),
            },
            request_id: "shared".into(),
        };
        let rect = Rect {
            x: 0,
            y: 0,
            width: 30,
            height: 1,
        };
        let mut ui = Ui::new();
        ui.questions.enqueue(
            key.clone(),
            WorkerQuestion {
                instance: 1,
                request_id: "shared".into(),
                method: "session/request_permission".into(),
                title: "q".into(),
                details: serde_json::json!({
                    "options": [{"optionId": "decline", "kind": "reject_once"}]
                }),
            },
        );
        ui.hitmap.push(
            rect,
            HitTarget::QuestionOption {
                instance: 1,
                key: key.clone(),
                option_id: "decline".into(),
            },
        );
        ui.mouse(press(3, 0));
        let outcome = ui.mouse(release(3, 0));
        assert!(
            matches!(outcome, MouseOutcome::AnswerOption { .. }),
            "same-target click answers"
        );
    }

    /// Review round-6 blocker 1: press on the OLD instance, release
    /// after an identical-looking re-ask — the gesture is dead even
    /// though key, option id and every content byte match.
    #[test]
    fn split_click_across_identical_reask_never_answers() {
        use crate::worker::runtime::{WorkerAddress, WorkerQuestion};
        use uuid::Uuid;
        let key = crate::tui::hitmap::QuestionKey {
            address: WorkerAddress {
                task_id: "Alpha".into(),
                generation: Uuid::nil(),
            },
            request_id: "shared".into(),
        };
        let rect = Rect {
            x: 0,
            y: 0,
            width: 30,
            height: 1,
        };
        let build_question = |instance: u64| WorkerQuestion {
            instance,
            request_id: "shared".into(),
            method: "session/request_permission".into(),
            title: "q".into(),
            details: serde_json::json!({
                "options": [{"optionId": "decline", "kind": "allow_once"}]
            }),
        };
        let mut ui = Ui::new();
        ui.questions.enqueue(key.clone(), build_question(1));
        ui.hitmap.push(
            rect,
            HitTarget::QuestionOption {
                instance: 1,
                key: key.clone(),
                option_id: "decline".into(),
            },
        );
        ui.mouse(press(3, 0));
        // The server resolves the old question and re-asks the SAME
        // bytes — a NEW instance (2). The frame rebuilds with it.
        ui.questions.questions.remove(&key);
        ui.questions.enqueue(key.clone(), build_question(2));
        ui.hitmap.clear();
        ui.hitmap.push(
            rect,
            HitTarget::QuestionOption {
                instance: 2,
                key: key.clone(),
                option_id: "decline".into(),
            },
        );
        let outcome = ui.mouse(release(3, 0));
        assert!(
            matches!(outcome, MouseOutcome::Ignored),
            "a gesture spanning a re-ask never answers the new instance"
        );
        // Positive control: a fresh full click on the new instance
        // answers normally.
        ui.mouse(press(3, 0));
        let outcome = ui.mouse(release(3, 0));
        assert!(
            matches!(outcome, MouseOutcome::AnswerOption { .. }),
            "a fresh click on the new instance answers"
        );
    }

    /// Round-6 blocker 1 boundary: same instance re-rendered (an
    /// unrelated turn/step arrived between press and release) — the
    /// gesture still completes, exactly like crv5h's no-change case.
    #[test]
    fn split_click_same_instance_still_answers() {
        use crate::worker::runtime::{WorkerAddress, WorkerQuestion};
        use uuid::Uuid;
        let key = crate::tui::hitmap::QuestionKey {
            address: WorkerAddress {
                task_id: "Alpha".into(),
                generation: Uuid::nil(),
            },
            request_id: "shared".into(),
        };
        let rect = Rect {
            x: 0,
            y: 0,
            width: 30,
            height: 1,
        };
        let mut ui = Ui::new();
        ui.questions.enqueue(
            key.clone(),
            WorkerQuestion {
                instance: 7,
                request_id: "shared".into(),
                method: "session/request_permission".into(),
                title: "q".into(),
                details: serde_json::json!({
                    "options": [{"optionId": "decline", "kind": "allow_once"}]
                }),
            },
        );
        ui.hitmap.push(
            rect,
            HitTarget::QuestionOption {
                instance: 7,
                key: key.clone(),
                option_id: "decline".into(),
            },
        );
        ui.mouse(press(3, 0));
        let outcome = ui.mouse(release(3, 0));
        assert!(
            matches!(outcome, MouseOutcome::AnswerOption { .. }),
            "an unchanged instance never kills the gesture"
        );
    }

    /// A press on dead space released over an interactive target is
    /// inert — and a lone release without any press does nothing.
    #[test]
    fn dead_press_and_lone_release_are_inert() {
        use crate::worker::runtime::{WorkerAddress, WorkerQuestion};
        use uuid::Uuid;
        let key = crate::tui::hitmap::QuestionKey {
            address: WorkerAddress {
                task_id: "Alpha".into(),
                generation: Uuid::nil(),
            },
            request_id: "q".into(),
        };
        let mut ui = Ui::new();
        ui.questions.enqueue(
            key.clone(),
            WorkerQuestion {
                instance: 1,
                request_id: "q".into(),
                method: "session/request_permission".into(),
                title: "q".into(),
                details: serde_json::json!({
                    "options": [{"optionId": "decline", "kind": "reject_once"}]
                }),
            },
        );
        // Press at (3, 5) where NOTHING is registered; release where
        // an option lives.
        ui.mouse(press(3, 5));
        ui.hitmap.push(
            Rect {
                x: 0,
                y: 0,
                width: 30,
                height: 1,
            },
            HitTarget::QuestionOption {
                instance: 1,
                key,
                option_id: "decline".into(),
            },
        );
        assert!(matches!(ui.mouse(release(3, 0)), MouseOutcome::Ignored));
        // Lone release: no press at all.
        let mut ui = Ui::new();
        assert!(matches!(ui.mouse(release(3, 0)), MouseOutcome::Ignored));
    }

    /// Review blocker 3a: a click ABOVE the scrollbar thumb must page
    /// WITHOUT overflowing — debug arithmetic panic regression.
    #[test]
    fn scrollbar_click_above_thumb_never_panics() {
        let mut ui = Ui::new();
        for n in 0..30 {
            ui.push_answer(format!("row-{n}").as_str());
        }
        layout(&mut ui, 40);
        let total = ui.transcript.row_index.total;
        let max = total.saturating_sub(20);
        ui.transcript.conversation_max = max;
        // Scroll into the middle so the thumb sits BELOW the top.
        ui.transcript.conversation_scroll = ScrollPosition::Offset(max / 2);
        // Register the geometry the render pass would: thumb well
        // below the click position.
        let geom = super::super::hitmap::PaneGeom {
            rect: Rect {
                x: 0,
                y: 0,
                width: 41,
                height: 20,
            },
            first_row: 0,
            content_w: 40,
            thumb: Some((10, 4)),
        };
        ui.hitmap.push_geom(Pane::Conversation, geom);
        ui.hitmap.push(
            Rect {
                x: 40,
                y: 0,
                width: 1,
                height: 20,
            },
            HitTarget::Scrollbar(Pane::Conversation),
        );
        // Click row 2 — above the thumb start 10. This subtraction
        // underflowed before the fix.
        ui.mouse(press(40, 2));
        ui.mouse(release(40, 2));
    }

    // ================= redesign §6.2-B: WheelBatch =================

    fn wheel_event(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// 20 wheel-up events accumulate to exactly 20 rows of net
    /// displacement applied in ONE batch.
    #[test]
    fn wheel_batch_twenty_events_move_twenty_rows() {
        let mut ui = Ui::new();
        for n in 0..40 {
            ui.push_answer(format!("row-{n}").as_str());
        }
        layout(&mut ui, 40);
        ui.transcript.conversation_max = 30;
        let rect = Rect {
            x: 0,
            y: 0,
            width: 30,
            height: 22,
        };
        ui.hitmap.push(rect, HitTarget::Pane(Pane::Conversation));
        ui.hitmap.push_geom(Pane::Conversation, geom(rect, 0, 28));
        let mut batch = WheelBatch::default();
        for _ in 0..20 {
            batch.push(&ui, &wheel_event(MouseEventKind::ScrollUp, 5, 5));
        }
        assert!(batch.apply(&mut ui));
        // visible 22 → limit 20, 20 ≤ limit: exact 20 rows.
        assert_eq!(
            ui.transcript.conversation_scroll,
            ScrollPosition::Offset(10)
        );
    }

    /// 200 wheel-up events clamp to the per-batch limit
    /// `max(visible − 2, 1)` — the burst settles in one frame.
    #[test]
    fn wheel_batch_burst_caps_at_visible_minus_two() {
        let mut ui = Ui::new();
        for n in 0..40 {
            ui.push_answer(format!("row-{n}").as_str());
        }
        layout(&mut ui, 40);
        ui.transcript.conversation_max = 30;
        let rect = Rect {
            x: 0,
            y: 0,
            width: 30,
            height: 22,
        };
        ui.hitmap.push(rect, HitTarget::Pane(Pane::Conversation));
        ui.hitmap.push_geom(Pane::Conversation, geom(rect, 0, 28));
        let mut batch = WheelBatch::default();
        for _ in 0..200 {
            batch.push(&ui, &wheel_event(MouseEventKind::ScrollUp, 5, 5));
        }
        batch.apply(&mut ui);
        // limit = 22 − 2 = 20 rows, never more.
        assert_eq!(
            ui.transcript.conversation_scroll,
            ScrollPosition::Offset(10)
        );
    }

    /// Direction reversal RESETS the pending displacement to the
    /// newest event: starting mid-scroll at Offset(20), up 10 then
    /// down 3 in one batch moves exactly DOWN 3 (to Offset(23)) —
    /// the ten upward events vanish, they do not net out.
    #[test]
    fn wheel_batch_reversal_resets_to_newest_direction() {
        let mut ui = Ui::new();
        for n in 0..60 {
            ui.push_answer(format!("row-{n}").as_str());
        }
        layout(&mut ui, 40);
        ui.transcript.conversation_max = 40;
        ui.transcript.conversation_scroll = ScrollPosition::Offset(20);
        let rect = Rect {
            x: 0,
            y: 0,
            width: 30,
            height: 22,
        };
        ui.hitmap.push(rect, HitTarget::Pane(Pane::Conversation));
        ui.hitmap.push_geom(Pane::Conversation, geom(rect, 0, 28));
        let mut batch = WheelBatch::default();
        for _ in 0..10 {
            batch.push(&ui, &wheel_event(MouseEventKind::ScrollUp, 5, 5));
        }
        for _ in 0..3 {
            batch.push(&ui, &wheel_event(MouseEventKind::ScrollDown, 5, 5));
        }
        assert!(batch.apply(&mut ui));
        assert_eq!(
            ui.transcript.conversation_scroll,
            ScrollPosition::Offset(23),
            "reversal resets: net down 3, not up 7"
        );
    }

    /// A batch discarded between push and apply moves nothing — the
    /// discrete-event brake (the run loop calls `discard()` for every
    /// key/paste/click before dispatching it).
    #[test]
    fn wheel_batch_discard_leaves_position_untouched() {
        let mut ui = Ui::new();
        for n in 0..60 {
            ui.push_answer(format!("row-{n}").as_str());
        }
        layout(&mut ui, 40);
        ui.transcript.conversation_max = 40;
        let rect = Rect {
            x: 0,
            y: 0,
            width: 30,
            height: 22,
        };
        ui.hitmap.push(rect, HitTarget::Pane(Pane::Conversation));
        ui.hitmap.push_geom(Pane::Conversation, geom(rect, 0, 28));
        let mut batch = WheelBatch::default();
        for _ in 0..8 {
            batch.push(&ui, &wheel_event(MouseEventKind::ScrollUp, 5, 5));
        }
        // The run loop's discrete-event brake: a keypress or click
        // landing in the same input batch discards the pending
        // displacement BEFORE the key is handled.
        batch.discard();
        assert!(!batch.apply(&mut ui), "nothing applies after the brake");
        assert_eq!(ui.transcript.conversation_scroll, ScrollPosition::Tail);
        // And the panel-resolution state is empty — further wheeling
        // starts a fresh batch, never inherits stale lines.
        for _ in 0..2 {
            batch.push(&ui, &wheel_event(MouseEventKind::ScrollUp, 5, 5));
        }
        assert!(batch.apply(&mut ui));
        assert_eq!(
            ui.transcript.conversation_scroll,
            ScrollPosition::Offset(38),
            "a fresh batch after the discard moves exactly its own 2 rows"
        );
    }

    /// Integrated event-sequence test (redesign §3.1 batching order):
    /// a wheel burst accumulates in the batch, then a discrete event
    /// — key or click — lands in the SAME input batch. Following the
    /// run loop's exact order, `discard()` fires BEFORE the discrete
    /// event is dispatched. Proves: ① the accumulated displacement
    /// never applies, ② a click still resolves against the
    /// PRE-SCROLL hitmap — the worker row at its old screen position
    /// selects its worker, ③ a keypress lands in the draft
    /// immediately.
    #[test]
    fn wheel_batch_discrete_event_sequence_brakes_and_dispatches() {
        use crossterm::event::{KeyCode, KeyEvent, MouseButton};
        let build = || {
            let mut ui = Ui::new();
            for n in 0..60 {
                ui.push_answer(format!("row-{n}").as_str());
            }
            layout(&mut ui, 40);
            ui.transcript.conversation_max = 40;
            ui.hitmap.push(
                Rect {
                    x: 0,
                    y: 0,
                    width: 30,
                    height: 22,
                },
                HitTarget::Pane(Pane::Conversation),
            );
            ui.hitmap.push_geom(
                Pane::Conversation,
                geom(
                    Rect {
                        x: 0,
                        y: 0,
                        width: 30,
                        height: 22,
                    },
                    0,
                    28,
                ),
            );
            ui
        };
        let burst = |ui: &Ui, batch: &mut WheelBatch| {
            for _ in 0..8 {
                batch.push(ui, &wheel_event(MouseEventKind::ScrollUp, 5, 5));
            }
        };

        // ---- sequence A: wheel burst, then a KEY in the same batch ----
        let mut ui = build();
        ui.focus = crate::tui::state::Focus::Input;
        let mut batch = WheelBatch::default();
        burst(&ui, &mut batch);
        // The run loop now drains a Key event: brake first.
        batch.discard();
        ui.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert_eq!(
            ui.transcript.conversation_scroll,
            ScrollPosition::Tail,
            "1. the braked wheel displacement never applies"
        );
        assert_eq!(
            ui.input.composer.text(),
            "x",
            "3. the keypress lands in the draft immediately"
        );
        assert!(!batch.apply(&mut ui), "nothing left to apply afterwards");

        // ---- sequence B: wheel burst, then a CLICK in the same batch ----
        let mut ui = build();
        for id in ["w1", "w2"] {
            ui.event(crate::worker::WorkerEvent::Queued {
                task_id: id.into(),
                delegation_prompt: "task".into(),
                resumed_from: None,
            });
        }
        ui.worker_pane.selected_worker = 0;
        ui.focus = crate::tui::state::Focus::Input;
        // The worker row registered at its PRE-SCROLL screen position
        // (rows never moved — the displacement was pending only).
        ui.hitmap.push(
            Rect {
                x: 40,
                y: 3,
                width: 20,
                height: 1,
            },
            HitTarget::Worker("w2".into()),
        );
        let mut batch = WheelBatch::default();
        burst(&ui, &mut batch);
        // The run loop drains a click: brake first, then dispatch
        // against the unchanged (pre-scroll) hitmap.
        batch.discard();
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            ui.mouse(crossterm::event::MouseEvent {
                kind,
                column: 45,
                row: 3,
                modifiers: KeyModifiers::NONE,
            });
        }
        assert_eq!(
            ui.transcript.conversation_scroll,
            ScrollPosition::Tail,
            "1. the braked wheel displacement never applies"
        );
        assert_eq!(
            ui.worker_pane
                .workers
                .get(ui.worker_pane.selected_worker)
                .map(|w| w.track.task_id.as_str()),
            Some("w2"),
            "2. the click hit its target at the pre-scroll position"
        );
    }

    /// The status-bar wheel resolution end-to-end through a REAL
    /// frame: draw() registers Pane(StatusBar) and the batch resolves
    /// wheeling there to the conversation — no hand-built hitmap.
    #[test]
    fn wheel_batch_statusbar_resolution_uses_real_frame_hitmap() {
        use crate::tui::theme::{ColorDepth, Palette, ThemeMode};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let mut ui = Ui::new();
        ui.palette = Palette::resolve(ThemeMode::Light, ColorDepth::TrueColor);
        for n in 0..60 {
            ui.push_answer(format!("row-{n}").as_str());
        }
        ui.focus = crate::tui::state::Focus::Input;
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| ui.draw(frame)).unwrap();
        // The real frame registered the status row target; wheel over
        // it (last screen row) and the conversation must move.
        let mut batch = WheelBatch::default();
        for _ in 0..3 {
            batch.push(&ui, &wheel_event(MouseEventKind::ScrollUp, 10, 23));
        }
        assert!(
            batch.apply(&mut ui),
            "wheeling the real status row scrolls the conversation"
        );
        assert!(matches!(
            ui.transcript.conversation_scroll,
            ScrollPosition::Offset(_)
        ));

        // The INPUT surface resolves the same way: wheeling anywhere
        // over the composer rows (registered as Pane(Input) by the
        // real frame) scrolls the conversation — never the draft.
        let input_row = (0..23u16)
            .rev()
            .find(|&y| matches!(ui.hitmap.hit(10, y), Some(HitTarget::Pane(Pane::Input))));
        let input_row = input_row.expect("the real frame registered Pane(Input) rows");
        let before = ui.transcript.conversation_scroll;
        let mut batch = WheelBatch::default();
        for _ in 0..3 {
            batch.push(&ui, &wheel_event(MouseEventKind::ScrollUp, 10, input_row));
        }
        assert!(
            batch.apply(&mut ui),
            "wheeling the input surface scrolls the conversation"
        );
        match (before, ui.transcript.conversation_scroll) {
            (ScrollPosition::Offset(a), ScrollPosition::Offset(b)) => {
                assert!(
                    b < a,
                    "input-surface wheeling keeps scrolling up: {a} -> {b}"
                );
            }
            other => panic!("continuous upward scrolling expected, got {other:?}"),
        }
    }

    /// WorkerList wheeling through the batch: net steps move the
    /// selection, both ends stop without wrapping.
    #[test]
    fn wheel_batch_worker_list_net_steps_and_ends() {
        let mut ui = Ui::new();
        for id in ["w1", "w2", "w3", "w4"] {
            ui.event(crate::worker::WorkerEvent::Queued {
                task_id: id.into(),
                delegation_prompt: "task".into(),
                resumed_from: None,
            });
        }
        ui.hitmap.push(
            Rect {
                x: 0,
                y: 2,
                width: 20,
                height: 1,
            },
            HitTarget::Worker("w1".into()),
        );
        ui.worker_pane.selected_worker = 1;
        let mut batch = WheelBatch::default();
        for _ in 0..3 {
            batch.push(&ui, &wheel_event(MouseEventKind::ScrollUp, 5, 2));
        }
        // Net up 3 — clamped at row 0.
        assert!(batch.apply(&mut ui));
        assert_eq!(
            ui.worker_pane.selected_worker, 0,
            "clamped at the first row"
        );
        // A second identical batch changes nothing: silent end.
        let mut batch = WheelBatch::default();
        for _ in 0..2 {
            batch.push(&ui, &wheel_event(MouseEventKind::ScrollUp, 5, 2));
        }
        assert!(!batch.apply(&mut ui), "the top end never wraps");
        assert_eq!(ui.worker_pane.selected_worker, 0);
        // Down 5 from row 0: the batch limit is
        // max(workers.min(6) − 2, 1) = 2 rows per batch, so the
        // selection moves exactly 2 — then the next batch completes
        // the travel to the last row and stops there.
        let mut batch = WheelBatch::default();
        for _ in 0..5 {
            batch.push(&ui, &wheel_event(MouseEventKind::ScrollDown, 5, 2));
        }
        assert!(batch.apply(&mut ui));
        assert_eq!(
            ui.worker_pane.selected_worker, 2,
            "the per-batch limit caps at 2 rows"
        );
        let mut batch = WheelBatch::default();
        for _ in 0..5 {
            batch.push(&ui, &wheel_event(MouseEventKind::ScrollDown, 5, 2));
        }
        assert!(batch.apply(&mut ui));
        assert_eq!(ui.worker_pane.selected_worker, 3, "clamped at the last row");
        let mut batch = WheelBatch::default();
        batch.push(&ui, &wheel_event(MouseEventKind::ScrollDown, 5, 2));
        assert!(!batch.apply(&mut ui), "the bottom end never wraps");
    }

    /// A discrete event (key/click) discards the pending displacement.
    #[test]
    fn wheel_batch_discrete_event_discards_pending() {
        let mut ui = Ui::new();
        for n in 0..40 {
            ui.push_answer(format!("row-{n}").as_str());
        }
        layout(&mut ui, 40);
        ui.transcript.conversation_max = 30;
        let rect = Rect {
            x: 0,
            y: 0,
            width: 30,
            height: 22,
        };
        ui.hitmap.push(rect, HitTarget::Pane(Pane::Conversation));
        ui.hitmap.push_geom(Pane::Conversation, geom(rect, 0, 28));
        let mut batch = WheelBatch::default();
        for _ in 0..5 {
            batch.push(&ui, &wheel_event(MouseEventKind::ScrollUp, 5, 5));
        }
        batch.discard();
        assert!(!batch.apply(&mut ui), "nothing applies after a discard");
        assert_eq!(ui.transcript.conversation_scroll, ScrollPosition::Tail);
    }

    /// Wheel over the detail pane moves ONLY the detail.
    #[test]
    fn wheel_batch_detail_only_moves_detail() {
        let mut ui = Ui::new();
        for n in 0..40 {
            ui.push_answer(format!("row-{n}").as_str());
        }
        layout(&mut ui, 40);
        ui.transcript.conversation_max = 30;
        ui.worker_pane.detail_max = 20;
        let conv = Rect {
            x: 0,
            y: 0,
            width: 30,
            height: 20,
        };
        let detail = Rect {
            x: 31,
            y: 0,
            width: 30,
            height: 20,
        };
        ui.hitmap.push(conv, HitTarget::Pane(Pane::Conversation));
        ui.hitmap.push(detail, HitTarget::Pane(Pane::WorkerDetails));
        ui.hitmap.push_geom(Pane::Conversation, geom(conv, 0, 28));
        ui.hitmap
            .push_geom(Pane::WorkerDetails, geom(detail, 0, 28));
        // Start at the tail so upward wheeling has room to move.
        ui.worker_pane.detail_scroll = ScrollPosition::Tail;
        let mut batch = WheelBatch::default();
        for _ in 0..4 {
            batch.push(&ui, &wheel_event(MouseEventKind::ScrollUp, 35, 5));
        }
        assert!(batch.apply(&mut ui));
        assert_eq!(ui.worker_pane.detail_scroll, ScrollPosition::Offset(16));
        assert_eq!(ui.transcript.conversation_scroll, ScrollPosition::Tail);
    }

    /// Wheel over the status bar scrolls the CONVERSATION (§2.11 hit
    /// registration plus §3.3 input-surface resolution).
    #[test]
    fn wheel_batch_statusbar_scrolls_conversation() {
        let mut ui = Ui::new();
        for n in 0..40 {
            ui.push_answer(format!("row-{n}").as_str());
        }
        layout(&mut ui, 40);
        ui.transcript.conversation_max = 30;
        let conv = Rect {
            x: 0,
            y: 0,
            width: 60,
            height: 22,
        };
        let status = Rect {
            x: 0,
            y: 23,
            width: 60,
            height: 1,
        };
        ui.hitmap.push(conv, HitTarget::Pane(Pane::Conversation));
        ui.hitmap.push(status, HitTarget::Pane(Pane::StatusBar));
        ui.hitmap.push_geom(Pane::Conversation, geom(conv, 0, 58));
        let mut batch = WheelBatch::default();
        for _ in 0..3 {
            batch.push(&ui, &wheel_event(MouseEventKind::ScrollUp, 10, 23));
        }
        assert!(batch.apply(&mut ui), "status-bar wheeling scrolls");
        assert_eq!(
            ui.transcript.conversation_scroll,
            ScrollPosition::Offset(27)
        );
    }

    /// Already at the top: further wheeling reports NO change — zero
    /// repaint, zero bytes while idle.
    #[test]
    fn wheel_batch_at_end_stays_silent() {
        let mut ui = Ui::new();
        for n in 0..40 {
            ui.push_answer(format!("row-{n}").as_str());
        }
        layout(&mut ui, 40);
        ui.transcript.conversation_max = 30;
        ui.transcript.conversation_scroll = ScrollPosition::Offset(0);
        let rect = Rect {
            x: 0,
            y: 0,
            width: 30,
            height: 22,
        };
        ui.hitmap.push(rect, HitTarget::Pane(Pane::Conversation));
        ui.hitmap.push_geom(Pane::Conversation, geom(rect, 0, 28));
        let mut batch = WheelBatch::default();
        for _ in 0..5 {
            batch.push(&ui, &wheel_event(MouseEventKind::ScrollUp, 5, 5));
        }
        assert!(!batch.apply(&mut ui), "at the top nothing changes");
    }
}
