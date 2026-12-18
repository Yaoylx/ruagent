//! The terminal-notification wire vocabulary (§5) — closed enum of event
//! kinds and the one fan-out unit every channel publishes. `Notice::body`
//! stays in `notify.rs` as an inherent impl (same crate, any module).

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// What the notification says happened. Client- and channel-visible, so it
/// is a closed wire enum; the body text is a generic template per kind —
/// never user input, model output, paths or session titles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum NoticeKind {
    TurnCompleted,
    TurnStopped,
    TurnFailed,
    TurnRefused,
    TurnFatal,
    WorkerRunCompleted,
    WorkerRunFailed,
    WorkerRunNeedsReview,
    InputRequested,
    /// The previous process died uncleanly and this open repaired the
    /// session. The event is NOT realtime: it reports a past death, which
    /// the body text says explicitly.
    Recovered,
}

/// One terminal fact, fan-out unit of every channel. `id` is opaque and
/// stable (`ntf-<seq>` within one session run, run-scoped in `userInfo`):
/// it is the dedupe/retract key on both platforms.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Notice {
    pub(crate) id: String,
    pub(crate) kind: NoticeKind,
    pub(crate) session_id: String,
    pub(crate) project_key: String,
    pub(crate) created_at_ms: u64,
}
