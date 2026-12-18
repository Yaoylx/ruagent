//! The frame hit map (plan §5.4.2, P4 landing for the P4 panes):
//! every interactive region the render pass paints is registered here
//! with a STABLE semantic target — entry ids, task ids and full
//! question keys, never buffer positions or history indexes. P5 turns
//! mouse bytes into `hit` lookups; P4 already exposes them so a click
//! path can be tested against real frames, and so the P5 work never
//! needs to guess what a region means.

use ratatui::layout::Rect;

use super::state::WorkerTab;
use super::transcript::EntryId;
use crate::worker::runtime::WorkerAddress;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct QuestionKey {
    pub address: WorkerAddress,
    pub request_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pane {
    Conversation,
    Input,
    Todo,
    WorkerList,
    WorkerDetails,
    Drawer,
    Overlay,
    StatusBar,
}

/// One hit-testable region of the frame. A click reads the TARGET, not
/// the position: the target revalidates against live state before any
/// action, so a stale frame can never authorize the wrong question or
/// toggle the wrong card (plan §5.4.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum HitTarget {
    Pane(Pane),
    /// The rightmost column of a scrollable pane.
    Scrollbar(Pane),
    /// The `↓ 回到底部` hint at the conversation's bottom-right.
    JumpToBottom,
    Toggle(EntryId),
    ShowMore(EntryId),
    /// A fold row inside the worker detail pane — `item` counts the
    /// fold rows of the current tab in row order.
    DetailToggle {
        task: String,
        item: u32,
    },
    Worker(String),
    Tab(WorkerTab),
    OverlayItem(usize),
    QuestionOption {
        key: QuestionKey,
        option_id: String,
        /// The instance of the question as painted in THIS frame
        /// (review round-6 blocker 1): a press captures it and the
        /// release must match the CURRENT question's instance — an
        /// identical-looking re-ask never inherits the gesture.
        instance: u64,
    },
    QuestionFocus(QuestionKey),
    /// The drawer's single-line/raw-input foldout.
    QuestionDetail(QuestionKey),
}

/// The screen geometry of one scrollable pane in one frame: selection
/// coordinates, scrollbar math and drag clamping all derive from it
/// (plan §5.4.2/§5.4.3). `first_row` counts global rows INCLUDING the
/// separators; `content_w` excludes the permanent scrollbar column.
#[derive(Clone, Copy, Debug)]
pub(super) struct PaneGeom {
    pub rect: Rect,
    pub first_row: usize,
    pub content_w: u16,
    /// `(top_row_within_rect, length)` of the scrollbar thumb, when a
    /// scrollbar exists at all (scroll range > 0).
    pub thumb: Option<(u16, u16)>,
}

pub(super) struct HitMap {
    entries: Vec<(Rect, HitTarget)>,
    geoms: Vec<PaneGeomEntry>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PaneGeomEntry {
    pub pane: Pane,
    pub geom: PaneGeom,
}

impl HitMap {
    pub(super) fn new() -> Self {
        Self {
            entries: Vec::new(),
            geoms: Vec::new(),
        }
    }

    /// Test-only iteration over the registered hit entries.
    #[cfg(test)]
    pub(super) fn entries(&self) -> &[(Rect, HitTarget)] {
        &self.entries
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.geoms.clear();
    }

    pub(super) fn push_geom(&mut self, pane: Pane, geom: PaneGeom) {
        self.geoms.retain(|entry| entry.pane != pane);
        self.geoms.push(PaneGeomEntry { pane, geom });
    }

    pub(super) fn geom(&self, pane: Pane) -> Option<&PaneGeom> {
        self.geoms
            .iter()
            .find(|entry| entry.pane == pane)
            .map(|entry| &entry.geom)
    }

    pub(super) fn push(&mut self, rect: Rect, target: HitTarget) {
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        self.entries.push((rect, target));
    }

    /// The most recently registered rect of one target kind (later
    /// registrations win, the same semantics as `hit`).
    pub(super) fn rect_of(&self, target: &HitTarget) -> Option<Rect> {
        self.entries
            .iter()
            .rev()
            .find(|(_, t)| t == target)
            .map(|(rect, _)| *rect)
    }

    /// The topmost target at `(x, y)`: registrations later in the frame
    /// (overlays, drawer) win over the panes underneath (plan §8.1
    /// `hitmap_prefers_overlay`).
    pub(super) fn hit(&self, x: u16, y: u16) -> Option<&HitTarget> {
        self.entries
            .iter()
            .rev()
            .find(|(rect, _)| {
                x >= rect.x
                    && x < rect.x.saturating_add(rect.width)
                    && y >= rect.y
                    && y < rect.y.saturating_add(rect.height)
            })
            .map(|(_, target)| target)
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}
