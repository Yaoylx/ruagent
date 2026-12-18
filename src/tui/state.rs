use crate::{
    model::ModelTextKind,
    worker::{WorkerEvent, activity::WorkerActivity},
};
use std::time::Instant;
use unicode_width::UnicodeWidthStr;

use super::transcript::{
    self, Entry, EntryId, EntryKind, LiveKey, NoticeLevel, RowIndex, ToolCard,
};

mod composer_state;
mod modal;
mod selection_state;
mod status_line;
mod transcript_state;
mod workers_pane;

pub(super) use composer_state::ComposerState;
pub(super) use modal::{ConfirmArm, EffortSelectionState, Modal, ModelSelectionState};
pub(super) use selection_state::SelectionState;
pub(super) use status_line::StatusLine;
pub(super) use transcript_state::TranscriptState;
pub(super) use workers_pane::{MAX_WORKERS, WorkerTab, WorkerView, WorkersPane, worker_display};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Focus {
    Input,
    Conversation,
    WorkerList,
    WorkerDetails,
    /// The question drawer owns the keys (plan §5.3.4).
    Questions,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScrollPosition {
    Tail,
    Offset(usize),
}

/// An optimistic echo waiting for its admission: which history row it
/// painted, and the turn id its `turn/started` event claimed. The row
/// index — never the text — is what the error path removes.
pub(super) struct PendingSubmit {
    pub row: usize,
    pub text: String,
    /// The `turn/started` id that text-matched this submit while its
    /// reply was in flight; the reply verifies it.
    pub event_id: Option<u64>,
}

pub(super) struct Ui {
    // ---- ownership groups (the submodules of `state/`) ----
    /// The input draft group: composer, completion and the `@` index.
    pub(in crate::tui) input: ComposerState,
    /// The transcript group: history, row layout, stream mirror and
    /// the conversation pane's scroll.
    pub(in crate::tui) transcript: TranscriptState,
    /// The selection group: mouse and keyboard selection state.
    pub(in crate::tui) selecting: SelectionState,
    /// The workers pane group: the pinned rows and the detail pane's
    /// scroll, fold and cache state.
    pub(in crate::tui) worker_pane: WorkersPane,
    /// The one open modal dialog, if any — the selectors and the armed
    /// confirmation are mutually exclusive by construction.
    pub(in crate::tui) modal: Option<Modal>,
    /// The status line group: toast, context meter and model display.
    pub(in crate::tui) status_line: StatusLine,

    // ---- session-level state ----
    pub(in crate::tui) registry: Option<crate::config::ModelRegistry>,
    pub(in crate::tui) focus: Focus,
    pub(in crate::tui) running_tools: std::collections::BTreeMap<String, String>,
    pub(in crate::tui) pending_model_switch: Option<String>,
    pub(in crate::tui) busy: bool,
    /// The host still tracks worker processes whose exit is unconfirmed:
    /// the first Ctrl+C here is a manual stop, not a normal exit.
    pub(in crate::tui) active_workers: bool,
    pub(in crate::tui) exit_requested: bool,
    pub(in crate::tui) should_exit: bool,
    /// The detach-exit verdict the tail prints to stderr after the
    /// terminal restore: the stop never left the box (review round-2).
    pub(in crate::tui) detach_stop_undelivered: bool,
    pub(in crate::tui) narrow: bool,
    /// Proof-of-visibility of the focused question's selected option:
    /// set by the drawer renderer only when the selected row is really
    /// painted — with its full formatted label — inside the visible
    /// area this frame, keyed by OPTION IDENTITY (never the array
    /// index, review round-4 B). The submit path refuses a selection
    /// that was never painted.
    pub(in crate::tui) painted_selection: Option<(crate::tui::hitmap::QuestionKey, String)>,
    /// Every option row painted recognizably THIS frame, as
    /// `(question key, option id)` — keyboard, mouse and explicit
    /// commands all validate against the rows of the ACTUAL target
    /// question, never against "some row of some question" (review
    /// round-5 blocker B).
    pub(in crate::tui) painted_rows: Vec<(crate::tui::hitmap::QuestionKey, String)>,
    /// The question whose allow-always scope warning painted COMPLETE
    /// this frame — bound to the key so one question's warning never
    /// authorizes another question's option (review round-5 blocker B).
    pub(in crate::tui) painted_scope: Option<crate::tui::hitmap::QuestionKey>,

    /// The newest `HostEvent::Resync` this UI actually drained — the
    /// freshness ticket answers carry (review round-4 A3). Cleared when
    /// the UI falls behind the host broadcast.
    pub(in crate::tui) last_resync: Option<std::sync::Arc<crate::host::HostEvent>>,
    pub(in crate::tui) show_workers: bool,
    /// Ctrl+B hides the sidebar in side-by-side layouts (plan §5.3.1);
    /// switching focus to the worker panes reveals it again.
    pub(in crate::tui) sidebar_hidden: bool,
    /// The `/help`/`/context` overlay; the model/effort selectors live
    /// in `modal` (plan §5.3.5).
    pub(in crate::tui) overlay: Option<super::overlay::Overlay>,
    /// Where the focus returns when an overlay or the drawer closes
    /// (plan §5.6: 关闭某一层后，焦点回到 focus_before_layer).
    pub(in crate::tui) focus_before_layer: Option<Focus>,
    /// The question drawer queue (plan §5.3.4).
    pub(in crate::tui) questions: super::sidebar::QuestionQueue,
    /// The frame hit map of the last render pass (plan §5.4.2): click
    /// paths revalidate targets against live state, never positions.
    pub(in crate::tui) hitmap: super::hitmap::HitMap,
    pub(in crate::tui) quit_after_turn: bool,
    /// The second consecutive Ctrl+C was pressed while a stop was pending:
    /// the run loop force-quits the process after restoring the terminal.
    /// (P3 keymap consumes it; kept for the input-routing completion.)
    #[allow(dead_code)]
    pub(in crate::tui) want_second_ctrl_c: bool,
    /// A first Ctrl+C during work armed the second press; any other key
    /// or paste disarms it ("consecutive" means no key in between).
    pub(in crate::tui) ctrl_c_armed: bool,
    pub(in crate::tui) turn_error: Option<String>,
    /// The outcome the latest `TurnFinished` carried: display logic
    /// never parses status strings (plan §4.6).
    pub(in crate::tui) turn_outcome: Option<crate::event::TurnOutcome>,
    /// A manual stop was sent during this turn (Ctrl+C or `/stop`).
    pub(in crate::tui) stop_command_sent: bool,
    /// The ui-scale id of the turn currently running (host events are
    /// the only source) — stop verdicts match their target against it,
    /// so a refusal of an old turn never clears a new turn's state
    /// (review round-5 blocker C). `None` while idle.
    pub(in crate::tui) live_turn_id: Option<u64>,
    /// Stop verdicts in the transcript but not yet inside a
    /// successfully drawn frame — keyed by rpc id, the value is the
    /// stable `EntryId` of the actual notice entry the text lives in,
    /// so presentation can be judged per entry, per frame (review
    /// round-7 blocker: a frame carrying NO visible part of the
    /// verdict must never count it as presented).
    pub(in crate::tui) stop_verdicts_unpainted:
        std::collections::HashMap<u64, super::transcript::EntryId>,
    /// Stop verdicts the user has actually seen in a painted frame —
    /// the disconnect stderr report must never repeat these.
    pub(in crate::tui) stop_verdicts_presented: std::collections::HashSet<u64>,
    /// Per-frame evidence of actually painted conversation rows:
    /// entry id → (layout row index, screen y, painted x-end) for the
    /// CURRENT frame only — reset at the start of every `draw`.
    pub(in crate::tui) frame_entry_rows:
        std::collections::HashMap<super::transcript::EntryId, Vec<(usize, u16, u16, u16)>>,
    /// Screen rectangles of THIS frame that paint OVER conversation
    /// content (completion popup, jump-to-bottom hint, selectors,
    /// overlays) — a painted row intersecting one is not evidence the
    /// user could read it.
    pub(in crate::tui) frame_occlusions: Vec<ratatui::layout::Rect>,
    /// Painted elapsed-second candidates of the LAST frame (rereview
    /// ①): (real start instant, y, x_start, x_end) for every worker
    /// elapsed that actually painted — list rows and the detail
    /// headline alike. `timer_probe` folds only the rows surviving
    /// the frame's GEOMETRIC occlusion rectangles, so hidden,
    /// scrolled-off or covered seconds never manufacture repaints,
    /// while a small centered popup that misses the row leaves the
    /// tick visible.
    pub(in crate::tui) painted_worker_rows: Vec<(std::time::Instant, u16, u16, u16)>,
    /// Geometric occlusion rectangles only (popup/overlay/hint
    /// bounds) — unlike `frame_occlusions`, which also carries the
    /// conservative whole-frame rect for verdict judgments, this set
    /// is exactly what physically covers pixels.
    pub(in crate::tui) frame_geo_occlusions: Vec<ratatui::layout::Rect>,
    pub(in crate::tui) dropped_activity: usize,
    pub(in crate::tui) dropped_deltas: usize,
    pub(in crate::tui) activity_started: Instant,
    /// Turns THIS client submitted and has not seen resolved.
    pub(in crate::tui) pending_submits: std::collections::VecDeque<PendingSubmit>,
    /// Turn ids this client OWNS (admitted by the daemon).
    pub(in crate::tui) own_ids: std::collections::BTreeSet<u64>,
    /// Turn ids whose echo already landed (any client): a resync replay
    /// never doubles them (plan §5.3.7). Never cleared on resync — ids
    /// are never reused within a daemon process.
    pub(in crate::tui) seen_turn_starts: std::collections::HashSet<u64>,
    /// Label of the running admin op (from `admin/started`).
    pub(in crate::tui) admin_label: Option<String>,
    /// Client mode exit: detach from the daemon and leave at once —
    /// the session stays alive behind.
    pub(in crate::tui) client_detach: bool,
    /// `client` when the session is hosted by the daemon; the status bar
    /// shows which mode the terminal is in.
    pub(in crate::tui) client_mode: bool,
    /// The working-state todos, exactly as published (plan §5.3.2).
    pub(in crate::tui) todos: Vec<crate::context::working_state::Todo>,

    /// Rendered cells changed since the last drawn frame; the loop only
    /// repaints when this is set (plus the once-per-second timer tick
    /// while busy — a CONTENT change, not an animation).
    pub(in crate::tui) dirty: bool,
    pub(in crate::tui) last_frame: std::time::Instant,
    pub(in crate::tui) palette: crate::tui::theme::Palette,
    /// How the effective theme was decided, surfaced in `/theme` output
    /// so no-clue terminals never pretend a measured background.
    pub(in crate::tui) theme_source: crate::tui::theme::ThemeSource,
    /// Injected clock — the elapsed-time display and the wait
    /// deadlines read it; tests advance it manually (§8.2).
    pub(in crate::tui) clock: Clock,
    /// Whether THIS frame renders the sidebar side-by-side — the
    /// conversation measure centers only when it does not (§5.1).
    pub(in crate::tui) side_by_side_frame: bool,
    pub(in crate::tui) theme_choice: crate::config::ThemeChoice,
    /// True while mouse capture sequences are enabled.
    pub(in crate::tui) mouse: bool,
}

/// Whether a painted conversation row is covered by any occlusion
/// rectangle of this frame — a true two-dimensional half-open
/// rectangle intersection (review round-8 blocker): rows below the
/// occlusion's FIRST row are covered too; rows on its exclusive
/// bottom/right edge are not, and zero-area rectangles cover nothing.
/// A row that painted zero width has no visible segment at all, so it
/// can never be evidence of a covered reading either way — it is
/// simply not intersected.
/// Whether a painted segment is COMPLETELY covered by occlusion
/// rectangles (rereview ①): partial coverage leaves the uncovered
/// cells genuinely visible — a ticking second counts as visible
/// unless every cell of it is covered.
fn segment_fully_occluded(
    y: u16,
    x_start: u16,
    x_end: u16,
    occlusions: &[ratatui::layout::Rect],
) -> bool {
    if x_end <= x_start {
        return true;
    }
    (x_start..x_end).all(|x| {
        occlusions.iter().any(|rect| {
            rect.width > 0
                && rect.height > 0
                && x >= rect.x
                && x < rect.x + rect.width
                && y >= rect.y
                && y < rect.y + rect.height
        })
    })
}

fn row_is_occluded(y: u16, x_start: u16, x_end: u16, occlusions: &[ratatui::layout::Rect]) -> bool {
    if x_end <= x_start {
        return false;
    }
    let row = ratatui::layout::Rect {
        x: x_start,
        y,
        width: x_end - x_start,
        height: 1,
    };
    occlusions
        .iter()
        .filter(|rect| rect.width > 0 && rect.height > 0)
        .any(|rect| row.intersects(*rect))
}

impl Ui {
    pub fn new() -> Self {
        Self {
            input: ComposerState::new(),
            transcript: TranscriptState::new(),
            selecting: SelectionState::new(),
            worker_pane: WorkersPane::new(),
            modal: None,
            status_line: StatusLine::new(),
            registry: None,
            focus: Focus::Input,
            running_tools: Default::default(),
            pending_model_switch: None,
            busy: false,
            active_workers: false,
            exit_requested: false,
            should_exit: false,
            narrow: false,
            detach_stop_undelivered: false,
            painted_selection: None,
            painted_rows: Vec::new(),
            painted_scope: None,
            last_resync: None,
            show_workers: false,
            sidebar_hidden: false,
            overlay: None,
            focus_before_layer: None,
            questions: super::sidebar::QuestionQueue::default(),
            hitmap: super::hitmap::HitMap::new(),
            quit_after_turn: false,
            want_second_ctrl_c: false,
            ctrl_c_armed: false,
            turn_error: None,
            turn_outcome: None,
            stop_command_sent: false,
            live_turn_id: None,
            stop_verdicts_unpainted: std::collections::HashMap::new(),
            stop_verdicts_presented: std::collections::HashSet::new(),
            frame_entry_rows: std::collections::HashMap::new(),
            frame_occlusions: Vec::new(),
            painted_worker_rows: Vec::new(),
            frame_geo_occlusions: Vec::new(),
            dropped_activity: 0,
            dropped_deltas: 0,
            activity_started: Instant::now(),
            pending_submits: std::collections::VecDeque::new(),
            own_ids: std::collections::BTreeSet::new(),
            seen_turn_starts: std::collections::HashSet::new(),
            admin_label: None,
            client_detach: false,
            client_mode: false,
            todos: Vec::new(),
            dirty: true,
            last_frame: std::time::Instant::now(),
            palette: crate::tui::theme::Palette::resolve(
                crate::tui::theme::ThemeMode::Adaptive,
                crate::tui::theme::ColorDepth::Ansi16,
            ),
            clock: Clock::default(),
            side_by_side_frame: false,
            theme_source: crate::tui::theme::ThemeSource::AdaptiveFallback,
            theme_choice: crate::config::ThemeChoice::Auto,
            mouse: false,
        }
    }

    // ------------------------------------------------------- constructors

    fn alloc_id(&mut self) -> EntryId {
        let id = EntryId(self.transcript.next_entry_id);
        self.transcript.next_entry_id += 1;
        id
    }

    fn push(&mut self, kind: EntryKind, source: String) -> usize {
        let id = self.alloc_id();
        self.transcript.history.push(Entry::new(id, kind, source));
        self.note_transcript_growth();
        self.transcript.history.len() - 1
    }

    /// New content entered the transcript: free-reading users (an
    /// Offset position) get the "new content" hint. Tail-followers
    /// never see it — their viewport tracks the growth itself.
    pub(crate) fn note_transcript_growth(&mut self) {
        if matches!(
            self.transcript.conversation_scroll,
            ScrollPosition::Offset(_)
        ) {
            self.transcript.new_since_scroll = true;
        }
    }

    /// The streaming text grows: raw append plus the growth note —
    /// the ONLY way the run loop may extend `stream` (redesign §3.5).
    pub(crate) fn append_stream(&mut self, delta: &str) {
        self.transcript.stream.push_str(delta);
        self.note_transcript_growth();
    }

    /// The composer layout at `width`, cached per (width, revision) —
    /// the input budget computation and the painter MUST share one
    /// layout per frame (review note: never compute it twice).
    pub(super) fn cached_composer_layout(
        &self,
        width: usize,
    ) -> std::cell::Ref<'_, super::composer::ComposerLayout> {
        {
            let cache = self.input.composer_layout_cache.borrow();
            let hit = cache.as_ref().is_some_and(|(w, rev, cursor, _)| {
                *w == width
                    && *rev == self.input.composer.revision()
                    && *cursor == self.input.composer.cursor()
            });
            if !hit {
                drop(cache);
                let layout = self.input.composer.layout(width);
                *self.input.composer_layout_cache.borrow_mut() = Some((
                    width,
                    self.input.composer.revision(),
                    self.input.composer.cursor(),
                    layout,
                ));
            }
        }
        std::cell::Ref::map(self.input.composer_layout_cache.borrow(), |cache| {
            &cache.as_ref().unwrap().3
        })
    }

    pub fn push_user(&mut self, text: &str) -> usize {
        self.push(EntryKind::User, text.to_owned())
    }

    pub fn push_answer(&mut self, text: &str) -> usize {
        self.push(EntryKind::Answer, text.to_owned())
    }

    pub fn push_thinking(&mut self, text: &str, commentary: bool, hidden: bool) -> usize {
        self.push(EntryKind::Thinking { commentary, hidden }, text.to_owned())
    }

    #[allow(dead_code)] // refusal entries land with the first refusing model turn (§3.3)
    pub fn push_refusal(&mut self, text: &str) -> usize {
        self.push(EntryKind::Refusal, text.to_owned())
    }

    pub fn push_notice(&mut self, level: NoticeLevel, text: impl Into<String>) -> usize {
        self.push(EntryKind::Notice(level), text.into())
    }

    pub fn push_json(&mut self, text: impl Into<String>) -> usize {
        self.push(EntryKind::Json, text.into())
    }

    pub fn push_tool(&mut self, card: ToolCard) -> usize {
        self.push(EntryKind::Tool(card), String::new())
    }

    #[allow(dead_code)] // P4 fold interactions address entries by index
    pub fn entry_at(&mut self, index: usize) -> Option<&mut Entry> {
        self.transcript.history.get_mut(index)
    }

    /// Presentation settlement for stop verdicts (review round-7
    /// blocker): a verdict counts as presented ONLY when this frame's
    /// painted-row evidence shows EVERY layout row of its notice entry
    /// inside the conversation viewport, with no painted row
    /// intersecting an occlusion rectangle (completion popup,
    /// jump-to-bottom hint, selectors, overlays). Entries that are
    /// missing, unlaid-out or folded to nothing, partially visible or
    /// partially covered stay unpainted — the disconnect report would
    /// rather re-print a verdict than pretend it was read.
    pub fn settle_painted_verdicts(&mut self) {
        if self.stop_verdicts_unpainted.is_empty() {
            return;
        }
        let mut presented = Vec::new();
        for (request_id, entry_id) in &self.stop_verdicts_unpainted {
            let Some(&index) = self.transcript.row_index.ids.get(entry_id) else {
                continue;
            };
            let Some(entry) = self.transcript.history.get(index) else {
                continue;
            };
            let Some(layout) = entry.layout.as_ref() else {
                continue;
            };
            if layout.rows.is_empty() {
                continue;
            }
            let Some(painted) = self.frame_entry_rows.get(entry_id) else {
                continue;
            };
            let mut complete = true;
            for row_index in 0..layout.rows.len() {
                let Some((_, y, x_start, x_end)) =
                    painted.iter().find(|(row, _, _, _)| *row == row_index)
                else {
                    complete = false;
                    break;
                };
                if row_is_occluded(*y, *x_start, *x_end, &self.frame_occlusions) {
                    complete = false;
                    break;
                }
            }
            if complete {
                presented.push(*request_id);
            }
        }
        for request_id in presented {
            self.stop_verdicts_unpainted.remove(&request_id);
            self.stop_verdicts_presented.insert(request_id);
        }
    }

    // ------------------------------------------------------------ streams

    fn stream_kind_for(kind: ModelTextKind) -> EntryKind {
        match kind {
            ModelTextKind::Answer => EntryKind::Answer,
            ModelTextKind::Reasoning => EntryKind::Thinking {
                commentary: false,
                hidden: false,
            },
            ModelTextKind::Commentary => EntryKind::Thinking {
                commentary: true,
                hidden: false,
            },
            ModelTextKind::Refusal => EntryKind::Refusal,
        }
    }

    // ------------------------------------------- message-id keyed rows

    /// Every index-bearing structure shifts together when rows move:
    /// the keyed-row map, the live stream link, pending echo submits and
    /// the undo span. Callers MUST go through the mutation helpers —
    /// touching `self.history` directly is how the echo removal used to
    /// strand `history_stream` on the wrong row.
    fn reindex(&mut self, cut: usize, delta: isize, include_cut: bool) {
        let shift = |index: usize| -> usize {
            let shifted = index as isize + delta;
            shifted.max(0) as usize
        };
        let moves = |index: usize| -> bool {
            if include_cut {
                index >= cut
            } else {
                index > cut
            }
        };
        self.transcript.keyed_rows.values_mut().for_each(|index| {
            if moves(*index) {
                *index = shift(*index);
            }
        });
        if let Some(index) = self.transcript.history_stream.as_mut()
            && moves(*index)
        {
            *index = shift(*index);
        }
        for submit in self.pending_submits.iter_mut() {
            if moves(submit.row) {
                submit.row = shift(submit.row);
            }
        }
        if let Some((start, end)) = self.transcript.turn_rows.as_mut() {
            if moves(*start) {
                *start = shift(*start);
            }
            // The span end is EXCLUSIVE: a row inserted exactly AT the
            // boundary lands outside the span, so an insertion (`delta`
            // positive) only moves `end` when it is strictly inside.
            if let Some(end) = end.as_mut() {
                let moves_end = if delta > 0 { *end > cut } else { moves(*end) };
                if moves_end {
                    *end = shift(*end);
                }
            }
        }
    }

    /// Removes the row at `index`; the caller has already settled any
    /// stream state pointing at it. Adjusts every live row reference.
    pub(crate) fn remove_row(&mut self, index: usize) {
        if index >= self.transcript.history.len() {
            return;
        }
        let entry = self.transcript.history.remove(index);
        if let Some(id) = entry.message_id.as_ref() {
            self.transcript.keyed_rows.remove(id);
        }
        self.reindex(index, -1, false);
    }

    /// Inserts `entry` at `at`. Tail insertion — the common streaming
    /// case — is a plain push: nothing moves, no reindex pass.
    fn insert_row(&mut self, at: usize, entry: Entry) -> usize {
        let at = at.min(self.transcript.history.len());
        if at == self.transcript.history.len() {
            let id = entry.message_id.clone();
            self.transcript.history.push(entry);
            if let Some(id) = id {
                self.transcript.keyed_rows.insert(id, at);
            }
        } else {
            self.transcript.history.insert(at, entry);
            self.reindex(at, 1, true);
            if let Some(id) = self.transcript.history[at].message_id.clone() {
                self.transcript.keyed_rows.insert(id, at);
            }
        }
        self.note_transcript_growth();
        at
    }

    /// Removes rows `[start, end)` (undo); indexes at/after `end` shift
    /// left by the width, indexes inside the span dangle — callers must
    /// not hold them (the span by definition covers finished turns).
    pub(crate) fn drain_rows(&mut self, start: usize, end: usize) {
        if start >= end || end > self.transcript.history.len() {
            return;
        }
        for entry in self.transcript.history.drain(start..end) {
            if let Some(id) = entry.message_id.as_ref() {
                self.transcript.keyed_rows.remove(id);
            }
        }
        self.reindex(end, -((end - start) as isize), true);
    }

    /// O(1) keyed lookup — the per-token hot path never scans history.
    pub(crate) fn row_for_message(&self, message_id: &crate::host::MessageId) -> Option<usize> {
        self.transcript.keyed_rows.get(message_id).copied()
    }

    /// The display id of the live streaming row, if it carries one.
    pub(crate) fn stream_message_id(&self) -> Option<&crate::host::MessageId> {
        self.transcript
            .history_stream
            .and_then(|index| self.transcript.history.get(index))
            .and_then(|entry| entry.message_id.as_ref())
    }

    /// Where a NEW row for `id` belongs: before the first keyed row with
    /// a greater id. Message ids allocate in first-appearance order, so
    /// tuple order reproduces the true stream order even when an empty
    /// opening delta delayed a row past its successors.
    /// Where a NEW row for `id` belongs: before the first same-run keyed
    /// row with a greater id (ids allocate in first-appearance order, so
    /// an empty-opened block still lands ahead of its successors); tail
    /// when none exists. Ids of OTHER runs are never compared — their
    /// allocation order says nothing about display order. The backward
    /// scan exits at the first same-run keyed row not greater than `id`:
    /// in-order row creation costs one keyed comparison, not a full scan.
    fn keyed_insert_position(&self, id: &crate::host::MessageId) -> usize {
        let mut best = None;
        for (index, entry) in self.transcript.history.iter().enumerate().rev() {
            let Some(other) = entry.message_id.as_ref() else {
                continue;
            };
            if other.run_id != id.run_id {
                continue;
            }
            if other > id {
                best = Some(index);
            } else {
                break;
            }
        }
        best.unwrap_or(self.transcript.history.len())
    }

    /// Creates the keyed row for `id` in id order. `in_flight` marks
    /// rows the host may still write to — completions and deliberate
    /// archives clear it, a resync drops only in-flight rows.
    pub(crate) fn insert_keyed_row(
        &mut self,
        kind: ModelTextKind,
        source: String,
        id: crate::host::MessageId,
        in_flight: bool,
    ) -> usize {
        let at = self.keyed_insert_position(&id);
        let entry_id = self.alloc_id();
        let mut entry = Entry::new(entry_id, Self::stream_kind_for(kind), source);
        entry.message_id = Some(id);
        entry.in_flight = in_flight;
        self.insert_row(at, entry)
    }

    /// Opens a keyed streaming row; no live stream may exist when this
    /// is called (the caller detaches first).
    pub(crate) fn open_keyed_stream(&mut self, kind: ModelTextKind, id: crate::host::MessageId) {
        let index = self.insert_keyed_row(kind, String::new(), id, true);
        self.transcript.history_stream = Some(index);
    }

    /// The one row-finalizing write: authoritative completions,
    /// deliberate archives and detach all go through here. `authoritative`
    /// texts that actually GROW the row light the new-content hint for
    /// free-reading users. `in_flight` survives only a
    /// detach — completions and failure/retry/stop archives seal the row.
    fn finalize_row(
        &mut self,
        index: usize,
        kind: ModelTextKind,
        final_text: String,
        label: Option<&str>,
        in_flight: bool,
        authoritative: bool,
    ) {
        let entry_kind = Self::stream_kind_for(kind);
        let grew = self
            .transcript
            .history
            .get(index)
            .is_some_and(|entry| authoritative && final_text.len() > entry.source.len());
        if grew {
            self.note_transcript_growth();
        }
        if let Some(entry) = self.transcript.history.get_mut(index) {
            entry.kind = entry_kind;
            entry.text = sanitize(&final_text);
            entry.source = final_text;
            entry.tag = label.map(tag_for);
            entry.in_flight = in_flight;
            entry.revision = entry.revision.wrapping_add(1);
            entry.layout = None;
        }
    }

    /// Seals every still-in-flight row under `label` (response start,
    /// failure, stop, turn end): the live stream's text syncs into its
    /// row first, and completed/archived rows are never touched.
    pub(crate) fn seal_in_flight_rows(&mut self, label: &str) {
        let kind = self.transcript.stream_kind.unwrap_or(ModelTextKind::Answer);
        if let Some(index) = self.transcript.history_stream.take() {
            let text = self.transcript.stream.clone();
            self.finalize_row(index, kind, text, Some(label), false, false);
        }
        let targets: Vec<usize> = self
            .transcript
            .history
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| entry.in_flight.then_some(index))
            .collect();
        for index in targets {
            let kind = match &self.transcript.history[index].kind {
                EntryKind::Answer => ModelTextKind::Answer,
                EntryKind::Thinking { commentary, .. } => {
                    if *commentary {
                        ModelTextKind::Commentary
                    } else {
                        ModelTextKind::Reasoning
                    }
                }
                EntryKind::Refusal => ModelTextKind::Refusal,
                _ => ModelTextKind::Answer,
            };
            let text = self.transcript.history[index].source.clone();
            self.finalize_row(index, kind, text, Some(label), false, false);
        }
        self.transcript.stream.clear();
        self.transcript.stream_mirror_len = 0;
        self.transcript.stream_kind = None;
        self.transcript.stream_truncated = false;
        self.transcript.stream_cache = None;
    }

    /// Detaches the live stream WITHOUT losing its text: bookkeeping is
    /// unconditional — the `history_stream` link always clears even when
    /// the partial text is empty, so a following keyed open can never
    /// inherit the previous block's row.
    /// The row stays `in_flight`: the host may still complete it.
    pub(crate) fn detach_keyed_stream(&mut self, label: &str) {
        if let Some(index) = self.transcript.history_stream.take() {
            let kind = self.transcript.stream_kind.unwrap_or(ModelTextKind::Answer);
            // Move, don't clone: the stream buffer becomes the row's
            // authoritative text in one transfer. The mirror's sanitized
            // prefix is reused — only the never-mirrored remainder maps.
            let text = std::mem::take(&mut self.transcript.stream);
            let base = std::mem::take(&mut self.transcript.stream_mirror_len);
            let entry = &mut self.transcript.history[index];
            // The row's text already covers `base` raw bytes of the
            // stream; the remainder — usually just the last delta —
            // is the only part that still needs mapping.
            let sanitized = if base > 0 && base <= text.len() {
                let mut out = std::mem::take(&mut entry.text);
                out.push_str(&sanitize(&text[base..]));
                out
            } else {
                sanitize(&text)
            };
            entry.kind = Self::stream_kind_for(kind);
            entry.source = text;
            entry.text = sanitized;
            entry.tag = Some(tag_for(label));
            entry.in_flight = true;
            entry.revision = entry.revision.wrapping_add(1);
            entry.layout = None;
        }
        self.transcript.stream.clear();
        self.transcript.stream_mirror_len = 0;
        self.transcript.stream_kind = None;
        self.transcript.stream_truncated = false;
        self.transcript.stream_cache = None;
    }

    /// Archives the rows the router proved unconfirmed in a failed
    /// attempt (`discard_ids`), skipping anything already completed or
    /// deliberately archived — finished rows never change.
    /// Wire ids stringify exactly like `MessageId`.
    pub(crate) fn seal_keyed_rows(&mut self, ids: &[String], label: &str) {
        let targets: Vec<usize> = self
            .transcript
            .history
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let id = entry.message_id.as_ref()?;
                (entry.in_flight && ids.iter().any(|wire| wire == &id.to_string())).then_some(index)
            })
            .collect();
        for index in targets {
            let kind = match &self.transcript.history[index].kind {
                EntryKind::Answer => ModelTextKind::Answer,
                EntryKind::Thinking { commentary, .. } => {
                    if *commentary {
                        ModelTextKind::Commentary
                    } else {
                        ModelTextKind::Reasoning
                    }
                }
                EntryKind::Refusal => ModelTextKind::Refusal,
                _ => ModelTextKind::Answer,
            };
            let is_live = self.transcript.history_stream == Some(index);
            let text = if is_live {
                self.transcript.stream.clone()
            } else {
                self.transcript.history[index].source.clone()
            };
            self.finalize_row(index, kind, text, Some(label), false, false);
            if is_live {
                self.transcript.history_stream = None;
                self.transcript.stream.clear();
                self.transcript.stream_kind = None;
                self.transcript.stream_truncated = false;
                self.transcript.stream_cache = None;
            }
        }
    }

    /// Keyed resync partial: the block's own row becomes the live stream
    /// with REPLACED text — re-attach never appends a second copy. The
    /// row keeps its position; a longer replacement lights the growth
    /// hint; an identical re-attach echo is not growth.
    pub(crate) fn resync_keyed_stream(&mut self, kind: ModelTextKind, text: &str, index: usize) {
        if self.transcript.history_stream != Some(index) {
            self.detach_keyed_stream("streamed message");
            self.attach_stream_row(index, kind);
        }
        if *text != self.transcript.stream {
            self.transcript.stream = text.to_owned();
            self.transcript.stream_mirror_len = 0;
            self.note_transcript_growth();
        }
        self.transcript.stream_cache = None;
    }

    /// Re-attaches an existing row as the live stream: the archive tag
    /// drops (the row is a live message again), the streamed text
    /// resumes from the row's content, and revision/layout invalidate
    /// so repaint, copy and hit-testing see the restored row.
    pub(crate) fn attach_stream_row(&mut self, index: usize, kind: ModelTextKind) {
        // The row hands its source to the stream WITHOUT copying, and
        // its text already IS that source sanitized, so the mirror
        // baseline transfers with it — re-attaching maps nothing. The
        // mirror in `ensure_layout` writes the source back before the
        // row is ever read for layout or copy.
        if let Some(entry) = self.transcript.history.get_mut(index) {
            self.transcript.stream_mirror_len = entry.source.len();
            self.transcript.stream = std::mem::take(&mut entry.source);
            entry.tag = None;
            entry.in_flight = true;
            entry.revision = entry.revision.wrapping_add(1);
            entry.layout = None;
        }
        self.transcript.stream_kind = Some(kind);
        self.transcript.history_stream = Some(index);
        self.transcript.stream_cache = None;
    }

    /// A completion finalizes the row carrying `id` IN PLACE: the
    /// authoritative text replaces the streamed prefix, the archive tag
    /// clears, revision/layout invalidate — the live stream (of another
    /// block) is not touched. Unknown ids insert in id order.
    pub(crate) fn complete_keyed_row(
        &mut self,
        kind: ModelTextKind,
        text: &str,
        id: crate::host::MessageId,
    ) {
        if let Some(index) = self.row_for_message(&id) {
            self.finalize_row(index, kind, text.to_owned(), None, false, true);
            if self.transcript.history_stream == Some(index) {
                self.transcript.stream.clear();
                self.transcript.stream_kind = None;
                self.transcript.stream_truncated = false;
                self.transcript.stream_cache = None;
                self.transcript.history_stream = None;
            }
        } else {
            self.insert_keyed_row(kind, text.to_owned(), id, false);
        }
    }

    /// The streaming state resets (resync). In-flight rows the snapshot
    /// does NOT cover are dropped, so an uncovered transient prefix never
    /// displaces the last confirmed answer under `/copy` (the original
    /// snapshot contract); rows the snapshot replays keep their EntryId
    /// and exact position — relative to notices, tool cards and echoes
    /// too — and the replayed events update them in place. Finished and
    /// deliberately archived rows survive untouched either way.
    pub fn reset_stream(&mut self, covered: &[crate::host::MessageId]) {
        let doomed: Vec<usize> = self
            .transcript
            .history
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let id = entry.message_id.as_ref()?;
                (entry.in_flight && !covered.contains(id)).then_some(index)
            })
            .collect();
        for index in doomed.into_iter().rev() {
            self.remove_row(index);
        }
        // The live stream link drops everywhere: the replay re-attaches
        // covered rows as streams or finalizes them as completions.
        self.transcript.stream.clear();
        self.transcript.stream_mirror_len = 0;
        self.transcript.stream_kind = None;
        self.transcript.stream_truncated = false;
        self.transcript.stream_cache = None;
        self.transcript.history_stream = None;
    }

    // ------------------------------------------------------------- undo

    /// The latest turn was undone: its entries go, entries added after
    /// it stay, and its message goes back in front of the input box.
    pub fn undo_turn(&mut self, text: &str) {
        if let Some((start, Some(end))) = self.transcript.turn_rows.take() {
            self.drain_rows(start, end);
        }
        // The restored text goes IN FRONT of the draft (atom rules
        // apply); the cursor lands at the end of the restored segment
        // even when it collapsed into a paste atom (plan §5.2.2).
        self.input.composer.restore_front(text);
        self.turn_error = None;
    }

    pub fn clear_conversation(&mut self) {
        self.transcript.turn_rows = None;
        self.transcript.history.clear();
        self.transcript.keyed_rows.clear();
        self.transcript.row_index = RowIndex::empty();
        self.transcript.row_width = 0;
        self.transcript.conversation_scroll = ScrollPosition::Tail;
        self.transcript.conversation_max = 0;
        self.worker_pane.detail_scroll = ScrollPosition::Offset(0);
        self.worker_pane.detail_max = 0;
        self.transcript.history_stream = None;
        self.transcript.stream.clear();
        self.transcript.stream_mirror_len = 0;
        self.transcript.stream_kind = None;
        self.transcript.stream_cache = None;
        self.transcript.new_since_scroll = false;
    }

    // ---------------------------------------------------- fold navigation

    /// `n`/`p` moves the fold highlight across foldable entries
    /// (tool cards and thinking entries) in the conversation — the
    /// keyboard equivalent of clicking a fold row (plan §5.4.6).
    /// `WorkerDetails` navigation uses the same stepper over the
    /// detail rows' fold targets.
    pub fn fold_navigate(&mut self, dir: isize) {
        if self.focus == crate::tui::state::Focus::WorkerDetails {
            // Detail-pane fold navigation (plan §5.4.6: 活动中的工具和
            // 思考): steps the fold items of the current detail rows.
            let items: Vec<u32> = self
                .worker_pane
                .detail_cache
                .fold_items
                .iter()
                .map(|(item, _)| *item)
                .collect();
            if items.is_empty() {
                return;
            }
            let current = self
                .worker_pane
                .detail_fold_highlight
                .and_then(|item| items.iter().position(|candidate| *candidate == item));
            let next = match (current, dir) {
                (None, 1) => 0,
                (None, _) => items.len() - 1,
                (Some(index), 1) => (index + 1).min(items.len() - 1),
                (Some(index), _) => index.saturating_sub(1),
            };
            self.worker_pane.detail_fold_highlight = Some(items[next]);
            if let Some((_, row)) = self
                .worker_pane
                .detail_cache
                .fold_items
                .iter()
                .find(|(item, _)| *item == items[next])
            {
                self.worker_pane.detail_scroll =
                    ScrollPosition::Offset((*row).min(self.worker_pane.detail_max));
            }
            return;
        }
        let foldable: Vec<transcript::EntryId> = self
            .transcript
            .history
            .iter()
            .filter(|entry| {
                matches!(
                    entry.kind,
                    EntryKind::Tool(_) | EntryKind::Thinking { hidden: false, .. }
                )
            })
            .map(|entry| entry.id)
            .collect();
        if foldable.is_empty() {
            self.transcript.fold_highlight = None;
            return;
        }
        let current = self
            .transcript
            .fold_highlight
            .and_then(|id| foldable.iter().position(|candidate| *candidate == id));
        let next = match (current, dir) {
            (None, 1) => 0,
            (None, _) => foldable.len() - 1,
            (Some(index), 1) => (index + 1).min(foldable.len() - 1),
            (Some(index), _) => index.saturating_sub(1),
        };
        self.transcript.fold_highlight = Some(foldable[next]);
        // The highlighted item scrolls into view.
        if let Some(&ei) = self.transcript.row_index.ids.get(&foldable[next])
            && let Some(&start) = self.transcript.row_index.starts.get(ei)
        {
            self.transcript.conversation_scroll =
                ScrollPosition::Offset(start.min(self.transcript.conversation_max));
        }
    }

    /// Enter toggles the highlighted fold item (plan §5.4.6).
    pub fn fold_toggle_highlighted(&mut self) {
        if self.focus == crate::tui::state::Focus::WorkerDetails {
            let Some(item) = self.worker_pane.detail_fold_highlight else {
                return;
            };
            let Some(task) = self
                .worker_pane
                .workers
                .get(
                    self.worker_pane
                        .selected_worker
                        .min(self.worker_pane.workers.len().saturating_sub(1)),
                )
                .map(|worker| worker.track.task_id.clone())
            else {
                return;
            };
            self.toggle_detail_fold(&task, item);
            return;
        }
        let Some(id) = self.transcript.fold_highlight else {
            return;
        };
        if let Some(&index) = self.transcript.row_index.ids.get(&id) {
            if let Some(entry) = self.transcript.history.get_mut(index) {
                entry.expanded = !entry.expanded;
                entry.revision = entry.revision.wrapping_add(1);
                entry.layout = None;
            }
            self.invalidate_selection();
        }
    }

    /// Toggles one detail-pane fold item: the cache rebuilds on the
    /// next frame through the worker revision bump — and selections
    /// in the pane clear (plan §5.4.4).
    pub fn toggle_detail_fold(&mut self, task: &str, item: u32) {
        let key = (task.to_owned(), item);
        if !self.worker_pane.detail_folds.remove(&key) {
            self.worker_pane.detail_folds.insert(key);
        }
        if let Some(worker) = self
            .worker_pane
            .workers
            .iter_mut()
            .rev()
            .find(|w| w.track.task_id == task)
        {
            worker.revision = worker.revision.wrapping_add(1);
        }
        self.invalidate_selection();
    }

    // --------------------------------------------------------- tool cards

    /// Finds the live card of exactly this key — history replay cards
    /// (`live == None`) are never matched (plan §5.1.3).
    pub fn find_live_tool(&mut self, key: &LiveKey) -> Option<usize> {
        self.transcript
            .history
            .iter()
            .position(|entry| match &entry.kind {
                EntryKind::Tool(card) => card.live.as_ref() == Some(key),
                _ => false,
            })
    }

    pub fn tool_card_mut(&mut self, index: usize) -> Option<&mut ToolCard> {
        match self
            .transcript
            .history
            .get_mut(index)
            .map(|entry| &mut entry.kind)
        {
            Some(EntryKind::Tool(card)) => Some(card),
            _ => None,
        }
    }

    pub fn bump_entry(&mut self, index: usize) {
        if let Some(entry) = self.transcript.history.get_mut(index) {
            entry.revision = entry.revision.wrapping_add(1);
        }
    }

    /// Ctrl+O / Ctrl+T sweep (plan §5.6): expands or folds EVERY tool
    /// card / thinking entry — a one-time mutation keyed by revision,
    /// so relayout and cache invalidation follow the normal path.
    pub fn expand_all(&mut self, tools: bool) {
        if tools {
            self.transcript.tools_expanded_all = !self.transcript.tools_expanded_all;
        } else {
            self.transcript.thinking_expanded_all = !self.transcript.thinking_expanded_all;
        }
        let target = if tools {
            self.transcript.tools_expanded_all
        } else {
            self.transcript.thinking_expanded_all
        };
        for entry in &mut self.transcript.history {
            let relevant = if tools {
                matches!(entry.kind, EntryKind::Tool(_))
            } else {
                matches!(entry.kind, EntryKind::Thinking { .. })
            };
            if relevant && entry.expanded != target {
                entry.expanded = target;
                entry.revision = entry.revision.wrapping_add(1);
                entry.layout = None;
            }
        }
        // Folding anywhere clears selections in the pane (§5.4.4).
        self.invalidate_selection();
    }

    // ------------------------------------------------------------ layout

    /// Lays out every entry whose cache key `(width, theme_rev, revision)`
    /// changed and rebuilds the row index when the fingerprint moved.
    /// On a width change the viewport anchor is captured and restored
    /// (plan §3.6). Returns whether the row-index generation bumped
    /// (selection invalidation signal).
    pub fn ensure_layout(&mut self, width: u16) -> bool {
        if width == 0 {
            return false;
        }
        let width = width.max(1);
        let width_changed = self.transcript.row_width != width;
        let anchor = if width_changed {
            match self.transcript.conversation_scroll {
                ScrollPosition::Offset(n) => {
                    transcript::anchor_at(&self.transcript.history, &self.transcript.row_index, n)
                }
                ScrollPosition::Tail => None,
            }
        } else {
            None
        };
        // The streaming entry mirrors the raw stream, extending the
        // already-mapped prefix: only the bytes past `stream_mirror_len`
        // are sanitized. A replaced stream zeroes the baseline and maps
        // in full exactly once.
        if let Some(index) = self.transcript.history_stream
            && index < self.transcript.history.len()
            && (self.transcript.history[index].source != self.transcript.stream
                // An empty stream replacing a live row leaves the
                // source equal-but-stale display text behind — the
                // mirror must still wash it away.
                || (self.transcript.stream.is_empty() && !self.transcript.history[index].text.is_empty()))
        {
            let stream = std::mem::take(&mut self.transcript.stream);
            let base = self.transcript.stream_mirror_len;
            let entry = &mut self.transcript.history[index];
            if base > 0 && base <= stream.len() {
                entry.text.push_str(&sanitize(&stream[base..]));
            } else {
                entry.text = sanitize(&stream);
            }
            entry.source = stream.clone();
            entry.revision = entry.revision.wrapping_add(1);
            entry.layout = None;
            self.transcript.stream_mirror_len = stream.len();
            self.transcript.stream = stream;
        }
        // Pure-append detection: the fingerprint of the prefix that
        // existed at the previous rebuild. Tail appends keep the
        // generation (scrolling content does not move); every other
        // change — including equal-height replacements, because the
        // revision is hashed in — bumps it (plan §3.6).
        let prev_len = self.transcript.prev_layout_len;
        let prev_fp = self.transcript.prev_layout_fp;
        let palette = self.palette;
        let theme_rev = self.transcript.theme_rev;
        let stream_index = self.transcript.history_stream;
        let expand_tools = self.transcript.tools_expanded_all;
        let expand_thinking = self.transcript.thinking_expanded_all;
        let mut stream_cache = self.transcript.stream_cache.take();
        for (index, entry) in self.transcript.history.iter_mut().enumerate() {
            // Ctrl+O / Ctrl+T expand every card / thinking entry — the
            // per-entry manual fold overrides are OR-ed in (plan §5.6).
            let expanded = expand_tools || expand_thinking || entry.expanded;
            if expanded != entry.expanded {
                entry.expanded = expanded;
                entry.revision = entry.revision.wrapping_add(1);
                entry.layout = None;
            }
            // No entry animates (§8): a layout is stale only when the
            // width, theme or content actually changed.
            let stale = entry.layout.as_ref().is_none_or(|layout| {
                layout.width != width
                    || layout.theme_rev != theme_rev
                    || layout.revision != entry.revision
            });
            if !stale {
                continue;
            }
            let rows = if Some(index) == stream_index
                && matches!(entry.kind, EntryKind::Answer)
                && entry.tag.is_none()
            {
                // The streaming answer uses the stable-prefix cache: the
                // hash guards equal-length replacements (plan §3.6).
                let mut rows = super::markdown::render_stream(
                    &entry.source,
                    width.saturating_sub(2).max(1),
                    &palette,
                    theme_rev,
                    &mut stream_cache,
                );
                transcript::decorate(&mut rows, vec![ratatui::text::Span::raw("  ")], 2);
                rows
            } else {
                transcript::layout_entry(entry, width, &palette)
            };
            entry.layout = Some(transcript::EntryLayout {
                width,
                theme_rev,
                revision: entry.revision,
                rows,
            });
        }
        self.transcript.stream_cache = stream_cache;
        let prefix_same = self.transcript.history.len() >= prev_len
            && prev_len > 0
            && RowIndex::prefix_fingerprint(&self.transcript.history, prev_len, 0) == prev_fp;
        let pure_append = self.transcript.history.len() > prev_len && prefix_same;
        // An UNCHANGED transcript — same entries, same revisions, same
        // row counts — never bumps the generation, pure-append or not:
        // otherwise every idle frame after the first append would
        // mint a fresh generation and drop live selections (the
        // fingerprint covers revisions, so equal-height replacements
        // still bump, plan §3.6/§5.4.4).
        let unchanged = self.transcript.history.len() == prev_len && prefix_same && !width_changed;
        let generation = if pure_append || unchanged {
            self.transcript.row_index.generation
        } else {
            self.transcript.row_index.generation.wrapping_add(1)
        };
        let generation_bumped = generation != self.transcript.row_index.generation || width_changed;
        self.transcript.row_index = RowIndex::build(&self.transcript.history, generation);
        self.transcript.row_width = width;
        self.transcript.prev_layout_len = self.transcript.history.len();
        self.transcript.prev_layout_fp = RowIndex::prefix_fingerprint(
            &self.transcript.history,
            self.transcript.history.len(),
            0,
        );
        if width_changed && let Some(anchor) = anchor {
            if let Some(top) = transcript::restore_anchor(
                &self.transcript.history,
                &self.transcript.row_index,
                &anchor,
            ) {
                self.transcript.conversation_scroll = ScrollPosition::Offset(top);
            }
            // Entry gone: the render clamps the offset into range.
        }
        generation_bumped
    }
}

/// Injectable clock (§8.2): production uses `Instant::now`; tests
/// share a manually-advanced fake. NOT a mocking framework — a
/// closure field, nothing else.
pub(crate) struct Clock(pub(crate) Box<dyn Fn() -> std::time::Instant + Send>);

impl Clock {
    pub(crate) fn now(&self) -> std::time::Instant {
        (self.0)()
    }
}

impl Default for Clock {
    fn default() -> Self {
        Clock(Box::new(std::time::Instant::now))
    }
}

impl Ui {
    /// The whole-second timer probe (§8.2): the turn elapsed PLUS the
    /// real elapsed of exactly the workers whose rows painted visible
    /// in the last frame (rereview ① — the painter is the only
    /// authority; no hand-computed mirror of the window math exists).
    /// `None` when nothing ticks — an idle UI never repaints for time.
    pub(crate) fn timer_probe(&self, host_running: bool) -> Option<u64> {
        let now = self.clock.now();
        let mut probe: Option<u64> = None;
        if self.busy || host_running {
            probe = Some(
                now.saturating_duration_since(self.activity_started)
                    .as_secs(),
            );
        }
        // Worker seconds: the probe reads the LAST frame's painted
        // proof — the actual list rows and detail headline, filtered
        // by the frame's true occlusion rectangles (rereview ①). No
        // hand-computed window exists here: the painter is the only
        // authority on what is visible. Hidden sidebars, scrolled-off
        // rows, narrow conversation pages and overlay covers all fall
        // out of the paint evidence for free; a centered popup that
        // leaves the row outside its rectangle does NOT silence the
        // tick. Layout changes repaint anyway (dirty), so the proof of
        // the previous frame is the correct prediction of this one.
        let mut starts: Vec<std::time::Instant> = self
            .painted_worker_rows
            .iter()
            .filter(|(_, y, x0, x1)| {
                !segment_fully_occluded(*y, *x0, *x1, &self.frame_geo_occlusions)
            })
            .map(|(started, _, _, _)| *started)
            .collect();
        starts.sort();
        starts.dedup();
        for started in starts {
            let secs = now.saturating_duration_since(started).as_secs();
            probe = Some(
                probe
                    .unwrap_or(0)
                    .wrapping_mul(1_000_003)
                    .wrapping_add(secs),
            );
        }
        probe
    }
}

pub(super) fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|c| match c {
            '\n' => c,
            '\t' => ' ',
            '\r' => ' ',
            '\u{1b}' => '�',
            c if c.is_control() => '�',
            c => c,
        })
        .collect()
}

fn model_kind_of(kind: &EntryKind) -> ModelTextKind {
    match kind {
        EntryKind::Answer => ModelTextKind::Answer,
        EntryKind::Thinking { commentary, .. } => {
            if *commentary {
                ModelTextKind::Commentary
            } else {
                ModelTextKind::Reasoning
            }
        }
        EntryKind::Refusal => ModelTextKind::Refusal,
        _ => ModelTextKind::Answer,
    }
}

fn tag_for(label: &str) -> &'static str {
    match label {
        "partial response" => "部分回复",
        "uncommitted response (retry)" => "未提交的回复（重试）",
        "streamed message" => "流式消息",
        _ => "未提交的回复",
    }
}

impl Ui {
    pub fn event(&mut self, event: WorkerEvent) {
        match event {
            WorkerEvent::ControlResult { task_id, text } => {
                self.push_notice(
                    NoticeLevel::Info,
                    format!("Pi control  {task_id}  {}", sanitize(&text)),
                );
            }
            WorkerEvent::ControlReady { address } => {
                let task_id = address.task_id.clone();
                let mut generation_changed = false;
                self.with_worker(&task_id, |worker| {
                    // A generation change invalidates everything bound
                    // to the old one (plan §5.3.3).
                    if worker.track.address.as_ref().map(|a| &a.generation)
                        != Some(&address.generation)
                        && worker.track.address.is_some()
                    {
                        worker.track.pending_questions.clear();
                        worker.result = None;
                        worker.candidate = None;
                        generation_changed = true;
                    }
                    worker.track.address = Some(address);
                    worker.revision = worker.revision.wrapping_add(1);
                });
                if generation_changed {
                    // Keys bound to the old generation are dead —
                    // focus, drafts and inflight flags die with them.
                    self.questions
                        .remove_stale_generations(&self.worker_pane.workers);
                }
            }
            WorkerEvent::InputRequested { address, question } => {
                let task_id = address.task_id.clone();
                let track_event = WorkerEvent::InputRequested {
                    address: address.clone(),
                    question: question.clone(),
                };
                let mut enqueued = false;
                self.with_worker(&task_id, |worker| {
                    if worker.track.apply(&track_event) {
                        worker.revision = worker.revision.wrapping_add(1);
                        enqueued = true;
                    }
                });
                if enqueued {
                    // The notice follows the acceptance gate — a
                    // rejected request (foreign generation, terminal
                    // row, no control address) never nags the user
                    // about a question that does not exist for them.
                    self.push_notice(
                        NoticeLevel::Warning,
                        format!("worker {task_id} 请求输入：{}", sanitize(&question.title)),
                    );
                    // Only a row whose address matches EXACTLY carries
                    // the question into the drawer — an answer may
                    // never land on another generation (plan §5.3.4).
                    self.questions.enqueue(
                        super::hitmap::QuestionKey {
                            address: address.clone(),
                            request_id: question.request_id.clone(),
                        },
                        question,
                    );
                    self.questions.open = true;
                    // An empty input draft means nothing is lost by the
                    // drawer taking focus; otherwise it only SHOWS —
                    // Ctrl+Q or Tab moves in deliberately (plan §5.3.4).
                    if self.focus == Focus::Input && self.input.composer.is_empty() {
                        self.focus_before_layer = Some(self.focus);
                        self.focus = Focus::Questions;
                    }
                }
            }
            WorkerEvent::InputResolved {
                address,
                request_id,
            } => {
                let track_event = WorkerEvent::InputResolved {
                    address: address.clone(),
                    request_id: request_id.clone(),
                };
                self.with_worker(&address.task_id, |worker| {
                    if worker.track.apply(&track_event) {
                        worker.revision = worker.revision.wrapping_add(1);
                    }
                });
                // The ONLY ordinary queue release: the worker accepted
                // the answer — key, drafts and inflight flags leave
                // together (plan §5.3.4).
                self.questions.resolve(&super::hitmap::QuestionKey {
                    address: address.clone(),
                    request_id: request_id.clone(),
                });
            }
            WorkerEvent::Queued {
                task_id,
                delegation_prompt,
                resumed_from,
            } => {
                if self
                    .worker_pane
                    .workers
                    .iter()
                    .any(|worker| worker.track.task_id == task_id)
                {
                    return;
                }
                if self.worker_pane.workers.len() >= MAX_WORKERS {
                    if let Some(old) = self.worker_pane.workers.iter().position(|w| !w.active) {
                        self.worker_pane.workers.remove(old);
                        self.worker_pane.selected_worker = self
                            .worker_pane
                            .selected_worker
                            .saturating_sub(usize::from(old < self.worker_pane.selected_worker));
                    } else {
                        self.status_line.status =
                            "Worker list is full; active tasks remain in task storage".into();
                        self.push_notice(
                            NoticeLevel::Info,
                            format!("worker  {task_id} is persisted but not pinned because all {MAX_WORKERS} UI task slots are active"),
                        );
                        return;
                    }
                }
                self.worker_pane.workers.push(WorkerView {
                    track: crate::worker::activity::WorkerTrack::new(task_id),
                    session_short: None,
                    detached: false,
                    delegation_prompt,
                    execution_prompt: String::new(),
                    resumed_from,
                    activity: WorkerActivity::default(),
                    result: None,
                    error: None,
                    candidate: None,
                    started: Some(Instant::now()),
                    finished_at: None,
                    active: true,
                    revision: 0,
                });
                self.worker_pane.selected_worker = self.worker_pane.workers.len() - 1;
                self.worker_pane.worker_tab = WorkerTab::Delegation;
                self.show_workers = true;
            }
            WorkerEvent::Prompt { task_id, prompt } => self.with_worker(&task_id, |w| {
                if w.active {
                    w.execution_prompt = prompt;
                    w.revision = w.revision.wrapping_add(1);
                }
            }),
            WorkerEvent::Started {
                task_id,
                session_id,
            } => {
                let short = session_id.chars().take(8).collect::<String>();
                self.with_worker(&task_id, |w| {
                    if w.active {
                        // The session suffix is TUI-local: snapshots do
                        // not carry session ids, and a terminal row
                        // never picks one up — the track gates first.
                        if w.track.apply(&WorkerEvent::Started {
                            task_id: task_id.clone(),
                            session_id: session_id.clone(),
                        }) {
                            w.session_short = Some(short);
                        }
                        w.revision = w.revision.wrapping_add(1);
                    }
                })
            }
            WorkerEvent::ActivityDelta { ref task_id, .. }
            | WorkerEvent::ThinkingDelta { ref task_id, .. }
            | WorkerEvent::Tool { ref task_id, .. }
            | WorkerEvent::Activity { ref task_id, .. } => {
                let task_id = task_id.clone();
                self.with_worker(&task_id, |w| {
                    if w.active {
                        // The shared table gates the phase; open
                        // questions keep the row waiting — the display
                        // derives that, never a stored string.
                        w.track.apply(&event);
                        w.activity.apply(&event);
                        w.revision = w.revision.wrapping_add(1);
                    }
                })
            }
            WorkerEvent::Candidate { task_id, candidate } => self.with_worker(&task_id, |w| {
                if w.active {
                    w.candidate = Some(sanitize(&candidate.summary()));
                    w.revision = w.revision.wrapping_add(1);
                }
            }),
            WorkerEvent::Finished {
                task_id, result, ..
            } => {
                self.with_worker(&task_id, |w| {
                    if w.active {
                        w.active = false;
                        w.finished_at = Some(Instant::now());
                        w.track.apply(&WorkerEvent::Finished {
                            task_id: task_id.clone(),
                            result: result.clone(),
                            manual_cancel_confirmed: false,
                        });
                        w.result = Some(result);
                        w.revision = w.revision.wrapping_add(1);
                    }
                });
                self.questions.remove_task(&task_id);
            }
            WorkerEvent::Failed { task_id, error } => {
                self.with_worker(&task_id, |w| {
                    if w.active {
                        w.active = false;
                        w.finished_at = Some(Instant::now());
                        w.track.apply(&WorkerEvent::Failed {
                            task_id: task_id.clone(),
                            error: error.clone(),
                        });
                        w.error = Some(sanitize(&error));
                        w.revision = w.revision.wrapping_add(1);
                    }
                });
                self.questions.remove_task(&task_id);
            }
            WorkerEvent::Snapshot(entries) => {
                self.sync_workers(&entries);
                // The authoritative table rebuilds the drawer: keys
                // still pending keep their order, dead generations go
                // (plan §5.3.4). Snapshots never touch todos. A drawer
                // focus survives exactly when questions survive —
                // routing digits into the prompt instead was review
                // blocker 4; an EMPTY rebuild drops the focus honestly.
                self.questions.rebuild(&self.worker_pane.workers);
                if self.focus == Focus::Questions && self.questions.is_empty() {
                    self.focus = Focus::Input;
                }
            }
        }
    }

    fn with_worker(&mut self, task_id: &str, update: impl FnOnce(&mut WorkerView)) {
        if let Some(w) = self
            .worker_pane
            .workers
            .iter_mut()
            .rev()
            .find(|w| w.track.task_id == task_id)
        {
            update(w);
        }
    }

    /// Rebuilds the worker table from a resync snapshot: rows not in the
    /// snapshot are done, rows in it get their REAL state/address/activity
    /// — never a fabricated "running" (plan §5.3.3).
    pub(super) fn sync_workers(&mut self, entries: &[crate::worker::WorkerSnapshotEntry]) {
        let ids: std::collections::BTreeSet<&str> =
            entries.iter().map(|entry| entry.task_id.as_str()).collect();
        for worker in &mut self.worker_pane.workers {
            if !ids.contains(worker.track.task_id.as_str()) && worker.active {
                worker.active = false;
                worker.track.pending_questions.clear();
                worker.finished_at = Some(Instant::now());
                worker.detached = true;
                worker.revision = worker.revision.wrapping_add(1);
            }
        }
        for entry in entries {
            if let Some(worker) = self
                .worker_pane
                .workers
                .iter_mut()
                .rev()
                .find(|w| w.track.task_id == entry.task_id)
            {
                // A generation change invalidates every generation-bound
                // fact: questions, result, timer, candidate (plan §5.3.3).
                let generation_changed = worker.track.address.as_ref().map(|a| a.generation)
                    != entry.address.as_ref().map(|a| a.generation);
                if generation_changed {
                    worker.track.pending_questions.clear();
                    worker.result = None;
                    worker.candidate = None;
                    worker.started = None;
                    // A new generation never inherits the old one's
                    // questions: keys, focus, drafts and inflight
                    // flags of this task die with it (plan §5.3.3).
                    self.questions.remove_task(&worker.track.task_id.clone());
                }
                // A row the authoritative snapshot carries is NOT
                // detached — it may have reappeared after a rebuild
                // dropped it once; the stale marker must not freeze
                // its display at `finished (detached)`.
                worker.detached = false;
                // The snapshot row is authoritative: phase, address and
                // questions replace wholesale, and the generation-aware
                // invalidation above already cleared what it must.
                worker.track.phase = entry.phase;
                // The snapshot address ALWAYS replaces — a `None` means the
                // worker is currently uncontrollable; keeping a stale
                // generation would steer controls at the wrong lifetime.
                worker.track.address = entry.address.clone();
                worker.activity = entry.activity.clone();
                worker.track.pending_questions = entry.pending_questions.clone();
                if entry.phase.is_terminal() {
                    if worker.active {
                        worker.active = false;
                        worker.finished_at = Some(Instant::now());
                    }
                } else {
                    worker.active = true;
                }
                worker.revision = worker.revision.wrapping_add(1);
            } else if self.worker_pane.workers.len() < MAX_WORKERS {
                self.worker_pane.workers.push(WorkerView {
                    track: crate::worker::activity::WorkerTrack {
                        task_id: entry.task_id.clone(),
                        address: entry.address.clone(),
                        phase: entry.phase,
                        pending_questions: entry.pending_questions.clone(),
                    },
                    session_short: None,
                    detached: false,
                    delegation_prompt: String::new(),
                    execution_prompt: String::new(),
                    resumed_from: None,
                    activity: entry.activity.clone(),
                    result: None,
                    error: None,
                    candidate: None,
                    started: None,
                    finished_at: None,
                    active: !entry.phase.is_terminal(),
                    revision: 0,
                });
            }
        }
    }
}

/// Display-width measurement for the worker detail pane (P4 replaces
/// `Paragraph::wrap`/`line_count` fully; P2 already dropped the
/// `unstable-rendered-line-info` dependency).
pub(super) fn wrapped_line_count(text: &str, width: u16) -> usize {
    let width = width.max(1) as usize;
    let mut lines = 0usize;
    for hard in text.split('\n') {
        let mut remaining = UnicodeWidthStr::width(hard);
        lines += 1;
        while remaining > width {
            remaining -= width;
            lines += 1;
        }
    }
    lines.max(1)
}

#[cfg(test)]
mod undo_tests {
    use super::*;

    /// §8.1 undo_removes_turn_entries_and_restores_atom_text: the
    /// turn's entries go, later entries survive, and a long restored
    /// text collapses into a paste atom with the cursor at its end.
    #[test]
    fn undo_removes_turn_entries_and_restores_atom_text() {
        let mut ui = Ui::new();
        // An entry from BEFORE the turn.
        ui.push_notice(NoticeLevel::Info, "earlier");
        // The turn: user echo + answer.
        let start = ui.transcript.history.len();
        ui.push_user("the prompt");
        ui.push_answer("the answer");
        ui.transcript.turn_rows = Some((start, Some(ui.transcript.history.len())));
        // An entry added AFTER the turn — never removed by undo.
        ui.push_notice(NoticeLevel::Info, "after");
        // A draft in progress.
        ui.input.composer.set_text("draft");
        let restored = "r".repeat(600);
        ui.undo_turn(&restored);
        let texts: Vec<&str> = ui
            .transcript
            .history
            .iter()
            .map(|e| e.text.as_str())
            .collect();
        assert!(texts.iter().any(|t| t.contains("earlier")), "{texts:?}");
        assert!(
            texts.iter().any(|t| t.contains("after")),
            "post-turn entries stay: {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.contains("the prompt")),
            "turn entries removed: {texts:?}"
        );
        assert!(!texts.iter().any(|t| t.contains("the answer")), "{texts:?}");
        // The composer: atom + newline + the old draft; the cursor sits
        // at the end of the restored atom.
        assert!(
            matches!(
                ui.input.composer.pieces[0],
                crate::tui::composer::Piece::Paste { .. }
            ),
            "600 chars collapse into an atom"
        );
        assert_eq!(
            ui.input.composer.cursor(),
            1,
            "cursor at the end of the restored segment"
        );
        assert_eq!(ui.input.composer.text(), format!("{restored}\ndraft"));
    }
}

#[cfg(test)]
mod occlusion_geometry_tests {
    //! Half-open rectangle semantics for the presentation intersection:
    //! interior rows are covered, rows on the exclusive bottom or right
    //! edge are NOT, and zero-area rectangles cover nothing.
    use super::row_is_occluded;
    use ratatui::layout::Rect;

    fn occlusion() -> Vec<Rect> {
        // Covers x in [10, 20), y in [5, 9) — rows 5..=8.
        vec![Rect {
            x: 10,
            y: 5,
            width: 10,
            height: 4,
        }]
    }

    #[test]
    fn interior_rows_are_covered_and_edges_are_not() {
        // Interior rows of the multi-row rect are covered — including
        // rows BELOW its first row (the round-8 regression branch).
        assert!(row_is_occluded(5, 0, 30, &occlusion()));
        assert!(row_is_occluded(7, 0, 30, &occlusion()));
        assert!(row_is_occluded(8, 0, 30, &occlusion()));
        // The exclusive bottom edge row is NOT covered.
        assert!(!row_is_occluded(9, 0, 30, &occlusion()));
        assert!(!row_is_occluded(4, 0, 30, &occlusion()));
        // Rows ending exactly at the rect's left edge (x_end == x) do
        // not intersect; rows starting at its right edge neither.
        assert!(!row_is_occluded(6, 0, 10, &occlusion()));
        assert!(!row_is_occluded(6, 20, 30, &occlusion()));
        // One cell of overlap is enough.
        assert!(row_is_occluded(6, 19, 21, &occlusion()));
        // A zero-width painted row has no visible segment — nothing to
        // cover, nothing to prove.
        assert!(!row_is_occluded(6, 15, 15, &occlusion()));
    }

    #[test]
    fn zero_area_occlusions_cover_nothing() {
        let zero_width = vec![Rect {
            x: 5,
            y: 3,
            width: 0,
            height: 6,
        }];
        let zero_height = vec![Rect {
            x: 5,
            y: 3,
            width: 30,
            height: 0,
        }];
        assert!(!row_is_occluded(4, 0, 40, &zero_width));
        assert!(!row_is_occluded(3, 0, 40, &zero_height));
    }
}

#[cfg(test)]
mod timer_probe_tests {
    use super::*;

    fn worker(id: &str, active: bool, started: Option<Instant>) -> WorkerView {
        WorkerView {
            track: crate::worker::activity::WorkerTrack {
                task_id: id.to_string(),
                address: None,
                phase: if active {
                    crate::worker::activity::WorkerPhase::Working
                } else {
                    crate::worker::activity::WorkerPhase::Finished(
                        crate::worker::WorkStatus::Completed,
                    )
                },
                pending_questions: Vec::new(),
            },
            session_short: None,
            detached: false,
            delegation_prompt: String::new(),
            execution_prompt: String::new(),
            resumed_from: None,
            activity: crate::worker::activity::WorkerActivity::default(),
            result: None,
            error: None,
            candidate: None,
            started,
            finished_at: None,
            active,
            revision: 0,
        }
    }

    /// B2: an active worker WITHOUT a real start proof never joins the
    /// probe — snapshot rows fabricate no elapsed time. Paint-driven
    /// (rereview ①): no painted rows exist, so nothing ticks.
    #[test]
    fn active_worker_without_start_proof_ticks_nothing() {
        let mut ui = Ui::new();
        ui.worker_pane.workers.push(worker("w1", true, None));
        assert_eq!(ui.timer_probe(false), None);
    }

    /// Rereview ① core: the probe folds EXACTLY the painted rows of
    /// the last frame — nothing hand-computed. A worker whose row
    /// painted (recorded proof) ticks; one that never painted does
    /// not, regardless of sidebar state flags.
    #[test]
    fn probe_folds_only_painted_rows() {
        let start = Instant::now();
        let mut ui = Ui::new();
        ui.worker_pane.workers.push(worker("w1", true, Some(start)));
        // No paint has happened: nothing ticks.
        assert_eq!(ui.timer_probe(false), None);
        // Simulate the painted proof of a frame at 10s elapsed.
        ui.painted_worker_rows.push((start, 5, 40, 90));
        let probe = ui.timer_probe(false);
        assert!(probe.is_some(), "a painted row ticks the probe");
        // Remove the proof (next frame hid/scrolled the row): the tick stops.
        ui.painted_worker_rows.clear();
        assert_eq!(ui.timer_probe(false), None);
    }

    /// Rereview ① occlusion: a row covered by a GEOMETRIC occlusion
    /// rectangle (the popup actually over it) does not tick; a row
    /// outside a small centered popup's rectangle keeps ticking.
    #[test]
    fn geometric_occlusion_gates_the_tick() {
        let start = Instant::now();
        let mut ui = Ui::new();
        ui.worker_pane.workers.push(worker("w1", true, Some(start)));
        // The row painted at y=5, x 40..90 (a sidebar at the right).
        ui.painted_worker_rows.push((start, 5, 40, 90));
        // A small centered popup nowhere near the row: tick survives.
        ui.frame_geo_occlusions.push(ratatui::layout::Rect {
            x: 10,
            y: 2,
            width: 20,
            height: 2,
        });
        assert!(
            ui.timer_probe(false).is_some(),
            "an uncovered row keeps ticking behind a small popup"
        );
        // The popup covers the row: the tick stops.
        ui.frame_geo_occlusions.clear();
        ui.frame_geo_occlusions.push(ratatui::layout::Rect {
            x: 30,
            y: 4,
            width: 70,
            height: 3,
        });
        assert_eq!(
            ui.timer_probe(false),
            None,
            "a covered row never manufactures a repaint"
        );
    }
}

#[cfg(test)]
mod worker_phase_fixture_tests {
    //! The shared `worker-phase-sequences.json` replayed through the
    //! TUI's own `Ui::event` — the display facts (track phase, waiting
    //! derivation, question drawer) must match the fixture fact for
    //! fact, exactly like the kernel host and the desktop reducer.
    use super::*;

    #[test]
    fn tui_worker_phase_sequences_match_the_shared_fixture() {
        use crate::app_server::worker_phase_fixture_tests as shared;
        for case in shared::load_cases() {
            let name = case["name"].as_str().expect("every case is named");
            let events = shared::parse_events(&case);
            let expected = shared::expected_of(&case);
            let mut ui = Ui::new();
            for (index, (event, want)) in events.iter().zip(expected.iter()).enumerate() {
                ui.event(event.clone());
                let worker = ui
                    .worker_pane
                    .workers
                    .iter()
                    .rev()
                    .find(|worker| worker.track.task_id == "t1")
                    .unwrap_or_else(|| panic!("{name} step {index}: the TUI row exists"));
                assert!(
                    shared::phase_matches(worker.track.phase, &want.phase),
                    "{name} step {index}: TUI phase {:?} != {:?}",
                    worker.track.phase,
                    want.phase
                );
                assert_eq!(
                    worker.track.waiting(),
                    want.waiting,
                    "{name} step {index}: TUI waiting"
                );
                let pending: Vec<String> = worker
                    .track
                    .pending_questions
                    .iter()
                    .map(|question| question.request_id.clone())
                    .collect();
                assert_eq!(pending, want.pending, "{name} step {index}: TUI track ids");
                // The question DRAWER mirrors the track: exactly the
                // same requests, in the same order — an accepted
                // question the drawer missed would strand the user.
                let drawer: Vec<String> = ui
                    .questions
                    .order
                    .iter()
                    .filter(|key| key.address.task_id == "t1")
                    .map(|key| key.request_id.clone())
                    .collect();
                assert_eq!(drawer, want.pending, "{name} step {index}: TUI drawer ids");
            }
        }
    }
}

#[cfg(test)]
mod worker_detached_tests {
    use super::*;

    fn snapshot_entry(
        task: &str,
        phase: crate::worker::activity::WorkerPhase,
    ) -> crate::worker::WorkerSnapshotEntry {
        crate::worker::WorkerSnapshotEntry {
            task_id: task.into(),
            address: None,
            phase,
            activity: crate::worker::activity::WorkerActivity::default(),
            pending_questions: Vec::new(),
        }
    }

    /// A row that disappears from one authoritative snapshot and
    /// REAPPEARS in the next is live again: the snapshot's own facts
    /// replace it wholesale, and the stale `detached` marker of the
    /// interim snapshot must NOT freeze its display at
    /// `finished (detached)`.
    #[test]
    fn snapshot_reappearance_clears_detached() {
        let mut ui = Ui::new();
        ui.event(crate::worker::WorkerEvent::Snapshot(vec![snapshot_entry(
            "task-a",
            crate::worker::activity::WorkerPhase::Working,
        )]));
        assert!(!ui.worker_pane.workers[0].detached);
        // The worker vanishes from one snapshot: detached.
        ui.sync_workers(&[]);
        assert!(
            ui.worker_pane.workers[0].detached,
            "the dropped row is detached"
        );
        assert_eq!(
            worker_display(&ui.worker_pane.workers[0]),
            "finished (detached)"
        );
        // ... and comes back in the next — the marker dies with the
        // snapshot that set it, the real phase shows again.
        ui.sync_workers(&[snapshot_entry(
            "task-a",
            crate::worker::activity::WorkerPhase::Working,
        )]);
        assert!(
            !ui.worker_pane.workers[0].detached,
            "the reappeared row is live again"
        );
        assert_eq!(worker_display(&ui.worker_pane.workers[0]), "working");
    }
}
