//! The workers pane ownership group: the pinned `WorkerView` rows,
//! the detail pane's scroll, fold and layout caches.

use crate::worker::{WorkResult, activity::WorkerActivity};
use std::time::Instant;

pub(in crate::tui) const MAX_WORKERS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum WorkerTab {
    Delegation,
    Execution,
    Activity,
    Result,
}

/// The display state of one worker row — derived, never stored. The
/// strings are the exact legacy text the wire `state` carried, so
/// rendering, grouping and tests keep their bytes.
pub(in crate::tui) fn worker_display(worker: &WorkerView) -> String {
    use crate::worker::activity::WorkerPhase;
    if worker.detached {
        return "finished (detached)".into();
    }
    match worker.track.phase {
        WorkerPhase::Finished(status) => format!("worker {status:?}"),
        WorkerPhase::Error => "error".into(),
        _ if worker.track.waiting() => "waiting for your input".into(),
        WorkerPhase::Queued => "queued".into(),
        WorkerPhase::Running => match &worker.session_short {
            Some(short) => format!("running  {short}"),
            None => "running".into(),
        },
        WorkerPhase::Working => "working".into(),
    }
}

pub(in crate::tui) struct WorkerView {
    /// The shared transition-table row. `address` and `questions` of the
    /// old flat shape are `track.address` and `track.pending_questions`;
    /// the display state derives from phase, waiting and the two local
    /// facts below — never a stored string.
    pub track: crate::worker::activity::WorkerTrack,
    /// The TUI-local rendering suffix of a Started row: the session's
    /// short id. Dropped by snapshot rebuilds, which carry no session id.
    pub session_short: Option<String>,
    /// The TUI-local detached marker of rows a rebuild dropped.
    pub detached: bool,
    pub delegation_prompt: String,
    pub execution_prompt: String,
    pub resumed_from: Option<String>,
    /// The same entries a client gets from the host snapshot; sanitized
    /// when rendered.
    pub activity: WorkerActivity,
    pub result: Option<WorkResult>,
    pub error: Option<String>,
    pub candidate: Option<String>,
    /// Real start proof: only the live `Queued` event carries one;
    /// snapshot rows never fabricate a start time (plan §5.3.3).
    pub started: Option<Instant>,
    pub finished_at: Option<Instant>,
    pub active: bool,
    /// Bumped by every mutation; the detail-layout cache keys on it.
    pub revision: u64,
}

/// The workers pane group of `Ui` — the sidebar list plus the detail
/// pane's scroll, fold and cache state.
pub(in crate::tui) struct WorkersPane {
    pub(in crate::tui) workers: Vec<WorkerView>,
    pub(in crate::tui) selected_worker: usize,
    pub(in crate::tui) worker_tab: WorkerTab,
    pub(in crate::tui) detail_scroll: crate::tui::state::ScrollPosition,
    pub(in crate::tui) detail_max: usize,
    /// Expanded fold items of the worker detail pane `(task, item)` —
    /// cleared on task/tab switches (plan §5.4.4/§5.4.6).
    pub(in crate::tui) detail_folds: crate::tui::sidebar::DetailFolds,
    /// The detail-pane fold item n/p highlights (its item index).
    pub(in crate::tui) detail_fold_highlight: Option<u32>,
    /// Detail-pane row cache keyed by (task, tab, width, theme, revision).
    pub(in crate::tui) detail_cache: crate::tui::sidebar::DetailCache,
}

impl WorkersPane {
    pub(crate) fn new() -> Self {
        Self {
            workers: Vec::new(),
            selected_worker: 0,
            worker_tab: WorkerTab::Delegation,
            detail_scroll: crate::tui::state::ScrollPosition::Offset(0),
            detail_max: 0,
            detail_folds: std::collections::HashSet::new(),
            detail_fold_highlight: None,
            detail_cache: crate::tui::sidebar::DetailCache::default(),
        }
    }
}
