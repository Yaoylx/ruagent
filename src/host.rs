//! One session's runtime, shared by every client of the session.
//!
//! The terminal UI and the app-server never own the model, tools or
//! history. They call `SessionHost` and render `HostEvent`s, so the main
//! agent loop, worker runtime, context and session lock exist once.

mod admin;
mod bootstrap;
mod error;
mod event;
mod force_exit;
mod history;
pub(crate) mod hub;
#[cfg(test)]
mod hub_display_tests;
pub(crate) mod projection;
mod session;
#[cfg(test)]
pub(crate) use session::tests::{TestFixture, test_host as test_host_fixture};
// Test-only surface: the TUI keyed-row regression tests feed the REAL
// publish chain (`HostSink` → `MessageRouter` → `EventHub`); production
// callers outside `host` never touch these internals.
#[cfg(test)]
pub(crate) mod testing {
    pub(crate) use super::hub::{EventHub, HostSink, SeenNotices};
    pub(crate) use super::worker_events::WorkerEventSource;
}
mod turn;
mod undo;
mod worker_events;

pub(crate) use admin::run_worker;
pub(crate) use bootstrap::{
    BootstrapError, MemoryWrite, OpenSession, SessionRuntime, build_tools, open_session_runtime,
};
pub(crate) use error::HostError;
pub(crate) use event::{
    AdminEnd, HostEvent, MessageId, SequencedHostEvent, StopVerdictKind, StopVerdictRecord,
    TurnEnd, TurnFacts, TurnOrigin,
};
pub(crate) use force_exit::ForceExitReport;
pub(crate) use history::{
    HistoryPage, HistoryRow, message_rows, project_history, project_history_redacted,
};
pub(crate) use hub::EventHub;
pub(crate) use projection::{HostStatus, Snapshot};
pub(crate) use session::{
    HostCloseOutcome, HostTicket, SessionHost, StopReport, StopTarget, WorkerCancel,
};
pub(crate) use undo::{UndoOffer, UndoRefusal, UndoReport, UndoVerdict};
