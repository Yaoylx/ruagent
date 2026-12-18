//! The TUI's view of a session host: the local `SessionHost` (standalone
//! mode) or a `RemoteHost` client of the daemon (plan §10.3). Everything
//! `run.rs` needs is here; methods return the daemon's own error text when
//! the call is remote.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use crate::config::ModelIdentity;
use crate::config::ModelRegistry;
use crate::context::SharedContext;
use crate::host::{
    ForceExitReport, HostError, HostEvent, SequencedHostEvent, SessionHost, StopReport, UndoReport,
};

use crate::worker::runtime::{FrontendGuard, WorkerAddress, WorkerControl};

/// The answer's freshness ticket (review round-4 A3): the UI captures
/// the newest resync it has DRAINED plus the question content it saw;
/// the daemon client re-validates both against the host's authoritative
/// state immediately before the bytes hit the socket, so an answer
/// composed against a stale projection never authorizes anything.
#[derive(Clone)]
pub(crate) struct AnswerTicket {
    /// The newest `HostEvent::Resync` the UI consumed — compared by
    /// `Arc::ptr_eq` against the host's latest published one. `None`
    /// when the UI never saw a resync (or fell behind and dropped it).
    pub(crate) resync: Option<std::sync::Arc<crate::host::HostEvent>>,
    /// Fingerprint of the question content the UI validated against.
    pub(crate) fingerprint: u64,
    /// The instance of the question the user actually confirmed
    /// (review round-5 blocker A): copied from the question as the UI
    /// painted it. The host compares it against its authoritative
    /// token table — it never re-stamps a newer instance onto a ticket
    /// the user did not confirm.
    pub(crate) instance: u64,
}

/// A host subscription: the snapshot-converted initial events plus the
/// live receiver, taken under one lock so nothing is lost or doubled
/// (plan §5.3.2).
pub(crate) struct Subscription {
    pub initial: Vec<HostEvent>,
    pub receiver: tokio::sync::broadcast::Receiver<SequencedHostEvent>,
}

/// `/history` rows in wire form (the daemon's projection is the single
/// shape both modes render). `session_missing` distinguishes "the
/// session does not exist yet" from "it exists but is empty".
pub(crate) struct HistoryRows {
    pub rows: Vec<crate::protocol::HistoryRow>,
    pub legacy_format: bool,
    pub session_missing: bool,
}

/// The full event set a snapshot replays, in the plan §5.3.7 order —
/// the standalone subscribe path and the client's `prime` emit the same
/// facts the same way, so the UI handles one sequence shape.
pub(crate) fn snapshot_events(snapshot: &crate::host::Snapshot) -> Vec<HostEvent> {
    use crate::host::HostStatus;
    let mut events = Vec::new();
    let running = snapshot.active_turn.is_some() || snapshot.admin_op_id.is_some();
    let covered: Vec<crate::host::MessageId> = snapshot
        .active_turn
        .iter()
        .flat_map(|turn| turn.partial.iter())
        .filter(|partial| partial.completed || !partial.text.is_empty())
        .map(|partial| partial.message_id.clone())
        .collect();
    events.push(HostEvent::Resync { running, covered });
    if let Some(model) = &snapshot.model {
        events.push(HostEvent::ModelChanged(model.clone()));
    }
    if let Some(context) = &snapshot.context {
        events.push(HostEvent::ContextStatus(context.clone()));
    }
    if let Some(working) = &snapshot.working_state {
        events.push(HostEvent::WorkingStateChanged(working.clone()));
    }
    // `None` publishes too — otherwise a previous generation's undo
    // hint never clears (plan §5.3.7).
    events.push(HostEvent::UndoChanged(snapshot.undo.clone()));
    events.push(HostEvent::Worker(crate::worker::WorkerEvent::Snapshot(
        snapshot
            .workers
            .iter()
            .map(|worker| crate::worker::WorkerSnapshotEntry {
                task_id: worker.track.task_id.clone(),
                address: worker.track.address.clone(),
                phase: worker.track.phase,
                activity: worker.activity.clone(),
                pending_questions: worker.track.pending_questions.clone(),
            })
            .collect(),
    )));
    if let Some(turn) = &snapshot.active_turn {
        events.push(HostEvent::TurnStarted {
            turn_id: turn.turn_id,
            text: turn.text.clone(),
            started_at_ms: turn.started_at_ms,
            before_message_id: turn.before_message_id,
            origin: turn.origin,
        });
        for partial in &turn.partial {
            // A completed partial replays as its completion: the row is
            // final from the start — no streaming tag, no transient
            // stream — and the keyed replacement stays idempotent
            // against rows this client already has. Only
            // unfinished text replays as a replacing
            // PartialSync.
            let progress = if partial.completed {
                crate::model::ModelProgress::MessageCompleted {
                    kind: partial.kind,
                    text: partial.text.clone(),
                    source_message_id: partial.source_message_id,
                }
            } else {
                crate::model::ModelProgress::PartialSync {
                    kind: partial.kind,
                    text: partial.text.clone(),
                }
            };
            events.push(HostEvent::Progress {
                message_id: Some(partial.message_id.clone()),
                progress,
            });
        }
        if let Some(retry) = &turn.retry {
            events.push(HostEvent::Progress {
                message_id: None,
                progress: crate::model::ModelProgress::RetryScheduled {
                    attempt: retry.attempt,
                    max_attempts: retry.max_attempts,
                    delay_ms: retry.delay_ms,
                    deadline_ms: retry.deadline_ms,
                    reason: match retry.reason {
                        crate::model::RetryReason::Transport => {
                            crate::model::RetryReason::Transport
                        }
                        crate::model::RetryReason::ServerError => {
                            crate::model::RetryReason::ServerError
                        }
                        crate::model::RetryReason::RateLimited => {
                            crate::model::RetryReason::RateLimited
                        }
                        crate::model::RetryReason::Overloaded => {
                            crate::model::RetryReason::Overloaded
                        }
                    },
                    discard_ids: Vec::new(),
                },
            });
        }
        if turn.stop_requested {
            events.push(HostEvent::StopRequested {
                cause: crate::stop_gate::StopCause::ManualStop,
            });
        }
    }
    if let Some(label) = &snapshot.admin {
        events.push(HostEvent::AdminStarted {
            op_id: snapshot.admin_op_id.clone().unwrap_or_default(),
            label: label.clone(),
        });
    }
    match &snapshot.status {
        HostStatus::Running => {}
        HostStatus::Closing => events.push(HostEvent::Closing),
        HostStatus::Closed => events.push(HostEvent::Closed),
        HostStatus::Failed(message) => events.push(HostEvent::Failed(message.clone())),
    }
    events
}

/// What a host does for the terminal. Remote hosts expose fewer internals:
/// `context()`/`runner()` are `None`, `force_exit` is unreachable (the
/// second Ctrl+C only detaches), and `history()` is served from the wire
/// instead of the model's memory.
pub(crate) trait TuiHost: Send + Sync {
    /// Client mode: no local session ownership, no force-quit.
    fn is_client(&self) -> bool;

    /// Snapshot-initial events plus the live receiver (plan §5.3.2).
    /// Standalone takes both under the hub lock; the client's initial
    /// list is empty because `prime` already publishes through the
    /// receiver.
    fn subscribe(&self) -> Subscription;
    /// UI-initiated resync: the client implementation only sets the
    /// attach flag (the pump thread owns attach, plan §5.3.7) and
    /// returns `None`; standalone re-subscribes and returns the fresh
    /// subscription for the UI to swap in.
    fn resync(&self) -> Option<Subscription>;
    fn registry(&self) -> &ModelRegistry;
    /// The session's shared context; `None` in client mode (it lives in
    /// the daemon).
    fn context(&self) -> Option<&SharedContext>;
    fn identity(&self) -> ModelIdentity;
    fn cwd(&self) -> PathBuf;
    /// The `@` completion root (plan §5.2.7). Standalone: the session
    /// cwd, paths insert relative. Client: SNAPSHOT FACTS ONLY — the
    /// checkout path when the snapshot carries one (relative inserts),
    /// otherwise the project root (ABSOLUTE inserts — it is the project
    /// root, never claimed as the session cwd). Both fields missing:
    /// `None`, and the completion must never insert a relative path.
    /// The default covers hosts without a remote snapshot (standalone).
    fn workspace_root(&self) -> Option<crate::tui::composer::WorkspaceRoot> {
        Some(crate::tui::composer::WorkspaceRoot {
            path: self.cwd(),
            relative: true,
        })
    }
    fn run_id(&self) -> String;
    fn trace_file_path(&self) -> String;

    fn take_trace_error(&self) -> Result<Option<String>, HostError>;
    fn take_dropped_activity(&self) -> usize;
    fn publish_status(&self);
    fn is_running(&self) -> bool;
    fn has_active_workers(&self) -> bool;
    fn stop_accepted(&self) -> bool;
    /// Task ids of workers still active (for the `/worker` commands).
    fn active_workers(&self) -> BTreeSet<String>;

    fn start_turn(&self, text: String) -> Result<u64, HostError>;
    fn stop(&self, cause: crate::stop_gate::StopCause) -> Result<StopReport, HostError>;
    /// Standalone only; `run.rs` never calls it in client mode.
    fn force_exit(&self) -> ForceExitReport;
    fn undo_last_turn(&self) -> Result<UndoReport, HostError>;
    fn clear(&self) -> Result<(), HostError>;
    /// `confirmed` is the user's answer to CONFIRMATION_REQUIRED
    /// (hidden thinking/reasoning counts the error carried) — never an
    /// automatic yes.
    fn switch_model(
        &self,
        provider: &str,
        model: &str,
        confirmed: bool,
    ) -> Result<ModelIdentity, HostError>;
    fn switch_effort(&self, effort: Option<String>) -> Result<ModelIdentity, HostError>;
    fn await_active_workers_stopped(&self) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;

    /// `/worker run <profile> <task_id> <prompt>` — an admin operation.
    fn worker_run(&self, profile: String, task_id: String, prompt: String)
    -> Result<(), HostError>;
    /// `/worker inspect|command|config` — an admin operation.
    fn worker_manage(
        &self,
        task_id: String,
        op: crate::worker::backend::pi::PiOperation,
    ) -> Result<(), HostError>;
    /// `/worker import <profile> <native-session-id> [cwd]`.
    fn worker_import(
        &self,
        profile: String,
        external_session_id: String,
        cwd: PathBuf,
    ) -> Result<(), HostError>;
    /// `/worker recover <task_id>` — synchronous cleanup confirmation.
    fn worker_recover(&self, task_id: &str) -> Result<String, HostError>;
    /// `/worker cancel|steer|follow-up|answer|select|dismiss`.
    /// The freshness ticket (review round-4 A3) travels with answers:
    /// client mode re-validates it before the bytes hit the socket;
    /// standalone ignores it (its runtime errors are pre-send facts).
    /// `ControlOutcome::NotSent` is the TYPED proof nothing was
    /// transmitted — the UI may unlock and retry; any `Err` is unknown.
    fn worker_control(
        &self,
        address: &WorkerAddress,
        control: WorkerControl,
        ticket: Option<crate::tui::host::AnswerTicket>,
    ) -> Result<crate::worker::runtime::ControlOutcome, HostError>;
    /// `/memory dream` requests a run for the current project through the daemon.
    fn dream_run(&self) -> Result<serde_json::Value, HostError>;
    /// `/context`: the daemon's `context/report` in client mode; the
    /// local `context_report` (+ its map) standalone. Returns the report
    /// JSON; `context_map` inside is the map payload, if any.
    fn context_report(&self) -> Result<serde_json::Value, HostError>;
    /// `/memory <sub>`: the daemon's memory RPCs in client mode; the
    /// local `memory::command` standalone. Returns the rendered text.
    fn memory_command(&self, words: &[&str]) -> Result<serde_json::Value, HostError>;
    /// `/history`: real rows only, in wire shape. Standalone reads the
    /// persisted context through the same projection the daemon uses
    /// (plan §5.1.5); client mode pages `session/history`.
    fn history_rows(&self) -> Result<HistoryRows, HostError>;
    /// Client-mode disconnect: release threads and the socket, mark the
    /// link closed. Standalone is a no-op.
    fn detach(&self);
    /// Human-readable targets of stops proven WRITTEN whose acceptance
    /// can never be learned — either still unsettled when the connection
    /// died, or abandoned by the dead link. Empty when every written
    /// stop already got the server's authoritative word (review round-5
    /// blocker C: stderr must never claim unknown for a settled stop).
    fn abandoned_stops(&self) -> Vec<String> {
        Vec::new()
    }
    /// Authoritative stop conclusions the server actually sent, keyed
    /// by rpc id (review round-6 blocker 3): the disconnect exit path
    /// reports the ones the UI never painted, so a rejection or an
    /// accepted-cancel that arrived in the same instant as the EOF is
    /// still visible to the user exactly once.
    fn settled_stop_verdicts(&self) -> Vec<crate::host::StopVerdictRecord> {
        Vec::new()
    }
    fn attach_frontend(&self) -> Option<FrontendGuard>;
}

impl TuiHost for SessionHost {
    fn is_client(&self) -> bool {
        false
    }

    fn workspace_root(&self) -> Option<crate::tui::composer::WorkspaceRoot> {
        // Standalone: the runtime cwd — an isolated session's checkout
        // path IS the cwd (`app.rs`), so relative inserts resolve
        // correctly in both cases (plan §5.2.7).
        Some(crate::tui::composer::WorkspaceRoot {
            path: self.cwd().to_path_buf(),
            relative: true,
        })
    }

    fn subscribe(&self) -> Subscription {
        // The standalone TUI is a real local frontend: it consumes the
        // one-shot startup notice (compaction maintenance) exactly the
        // way a daemon-attached local client does.
        let inner = SessionHost::subscribe_frontend(self);
        Subscription {
            initial: snapshot_events(&inner.snapshot),
            receiver: inner.receiver,
        }
    }

    fn resync(&self) -> Option<Subscription> {
        Some(TuiHost::subscribe(self))
    }

    fn registry(&self) -> &ModelRegistry {
        self.registry()
    }

    fn context(&self) -> Option<&SharedContext> {
        Some(self.context())
    }

    fn identity(&self) -> ModelIdentity {
        self.identity()
    }

    fn cwd(&self) -> PathBuf {
        self.cwd().to_path_buf()
    }

    fn run_id(&self) -> String {
        self.run_id().to_owned()
    }

    fn trace_file_path(&self) -> String {
        self.trace_file_path().to_owned()
    }

    fn take_trace_error(&self) -> Result<Option<String>, HostError> {
        self.take_trace_error()
    }

    fn take_dropped_activity(&self) -> usize {
        self.take_dropped_activity()
    }

    fn publish_status(&self) {
        self.publish_status()
    }

    fn is_running(&self) -> bool {
        SessionHost::is_running(self)
    }

    fn has_active_workers(&self) -> bool {
        SessionHost::has_active_workers(self)
    }

    fn stop_accepted(&self) -> bool {
        self.stop_accepted()
    }

    fn active_workers(&self) -> BTreeSet<String> {
        self.worker_runtime()
            .active()
            .iter()
            .map(|address| address.task_id.clone())
            .collect()
    }

    fn start_turn(&self, text: String) -> Result<u64, HostError> {
        SessionHost::start_turn(self, text)
    }

    fn stop(&self, cause: crate::stop_gate::StopCause) -> Result<StopReport, HostError> {
        SessionHost::stop(self, cause)
    }

    fn force_exit(&self) -> ForceExitReport {
        SessionHost::force_exit(self)
    }

    fn undo_last_turn(&self) -> Result<UndoReport, HostError> {
        SessionHost::undo_last_turn(self)
    }

    fn clear(&self) -> Result<(), HostError> {
        SessionHost::clear(self)
    }

    fn switch_model(
        &self,
        provider: &str,
        model: &str,
        _confirmed: bool,
    ) -> Result<ModelIdentity, HostError> {
        SessionHost::switch_model(self, provider, model)
    }

    fn switch_effort(&self, effort: Option<String>) -> Result<ModelIdentity, HostError> {
        SessionHost::switch_effort(self, effort)
    }

    fn await_active_workers_stopped(&self) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> {
        let host = self.clone();
        Box::pin(async move { host.await_active_workers_stopped().await })
    }

    fn worker_run(
        &self,
        profile: String,
        task_id: String,
        prompt: String,
    ) -> Result<(), HostError> {
        let runner = self.runner().clone();
        let cwd = self.cwd().to_path_buf();
        self.run_admin("Starting selected worker", async move {
            crate::host::run_worker(runner, &cwd, &profile, &task_id, &prompt).await
        })
    }

    fn worker_manage(
        &self,
        task_id: String,
        op: crate::worker::backend::pi::PiOperation,
    ) -> Result<(), HostError> {
        let runner = self.runner().clone();
        self.run_admin("Opening native Pi session control", async move {
            runner
                .manage_pi(&task_id, op)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn worker_import(
        &self,
        profile: String,
        external_session_id: String,
        cwd: PathBuf,
    ) -> Result<(), HostError> {
        let runner = self.runner().clone();
        self.run_admin("Importing native Pi session", async move {
            runner
                .import_pi(&profile, &external_session_id, &cwd)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn worker_recover(&self, task_id: &str) -> Result<String, HostError> {
        self.runner()
            .recover(task_id)
            .map_err(|error| HostError::Other(error.to_string()))
            .map(|record| record.task_id)
    }

    fn worker_control(
        &self,
        address: &WorkerAddress,
        control: WorkerControl,
        _ticket: Option<crate::tui::host::AnswerTicket>,
    ) -> Result<crate::worker::runtime::ControlOutcome, HostError> {
        // Every error branch of `WorkerRuntime::send` fires BEFORE
        // `try_send` (v5 §5.3.4): an error here is a proven non-send,
        // so the typed NotSent outcome is honest — the draft may be
        // retried. A success is Sent.
        match self.worker_runtime().send(address, control) {
            Ok(()) => Ok(crate::worker::runtime::ControlOutcome::Sent),
            Err(error) => Ok(crate::worker::runtime::ControlOutcome::NotSent(error)),
        }
    }

    fn dream_run(&self) -> Result<serde_json::Value, HostError> {
        // Standalone has no daemon: `run.rs` refuses `/memory dream`
        // before this is ever called.
        Err(HostError::Other(
            "做梦由后台(daemon)执行；独立模式下不可用".into(),
        ))
    }

    fn context_report(&self) -> Result<serde_json::Value, HostError> {
        let context = self.context().clone();
        let mut runtime = context
            .lock()
            .map_err(|_| HostError::Other("context lock poisoned".into()))?;
        // The same document shape every local consumer sees: the typed
        // domain report serialized, plus the map the report itself
        // never carries — exactly the keys the client-mode RPC answers.
        let mut report = serde_json::to_value(
            runtime
                .context_report()
                .map_err(|error| HostError::Other(error.to_string()))?,
        )
        .map_err(|error| HostError::Other(error.to_string()))?;
        report["context_map"] = serde_json::to_value(runtime.context_map())
            .map_err(|error| HostError::Other(error.to_string()))?;
        Ok(report)
    }

    fn memory_command(&self, words: &[&str]) -> Result<serde_json::Value, HostError> {
        let context = self.context().clone();
        let service = context
            .lock()
            .map_err(|_| HostError::Other("context lock poisoned".into()))?
            .memory_service()
            .ok_or_else(|| HostError::Other("memory service unavailable".into()))?;
        let result = crate::memory::commands::command(&service, words, true)
            .map_err(|error| HostError::Other(error))?;
        context
            .lock()
            .map_err(|_| HostError::Other("context lock poisoned".into()))?
            .invalidate_prediction_pub();
        Ok(result)
    }

    fn history_rows(&self) -> Result<HistoryRows, HostError> {
        // The same read the daemon's `session/history` handler performs
        // (`app_server/handlers/sessions.rs`): persisted context →
        // `project_history` → wire rows. Restored sessions therefore
        // show their full history instead of only this process's memory.
        let session_dir = self.paths().session_dir(self.project(), self.session_id());
        let state = crate::context::journal::load_session(&session_dir)
            .map_err(|error| HostError::Other(error.to_string()))?
            .state;
        let page = crate::host::project_history(&state, None, usize::MAX);
        let result = crate::app_server::convert::history_page(page);
        Ok(HistoryRows {
            rows: result.rows,
            legacy_format: result.legacy_format,
            session_missing: false,
        })
    }

    fn detach(&self) {}

    fn attach_frontend(&self) -> Option<FrontendGuard> {
        Some(self.worker_runtime().attach_frontend())
    }
}

/// Converts the wire `RpcError`/`HostError` style error into `HostError`.
pub(crate) fn rpc_error(error: &serde_json::Value) -> HostError {
    let code = error
        .get("data")
        .and_then(|data| data.get("code"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let message = error
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("request failed");
    match code {
        "TURN_RUNNING" => HostError::TurnRunning,
        "ADMIN_RUNNING" => HostError::AdminRunning,
        "NOT_RUNNING" => HostError::NotRunning,
        "CLOSED" | "CLOSING" => HostError::Closing,
        "SESSION_FAILED" => HostError::Failed,
        "CONFIRMATION_REQUIRED" => HostError::ConfirmationRequired {
            hidden_thinking: error
                .get("data")
                .and_then(|data| data.get("hiddenThinking"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0) as usize,
            hidden_reasoning: error
                .get("data")
                .and_then(|data| data.get("hiddenReasoning"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0) as usize,
        },
        "TURN_MISMATCH" => HostError::TurnMismatch {
            current_turn_id: error
                .get("data")
                .and_then(|data| data.get("currentTurnId"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            current_admin_op_id: error
                .get("data")
                .and_then(|data| data.get("currentAdminOpId"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
        },
        _ => HostError::Other(format!("{code} {message}").trim().to_owned()),
    }
}

/// The daemon's answer to a blocking call, in `HostError` terms.
pub(crate) fn rpc_result(
    result: Result<serde_json::Value, serde_json::Value>,
) -> Result<serde_json::Value, HostError> {
    result.map_err(|error| rpc_error(&error))
}

#[cfg(test)]
mod tests {
    //! §8.1 resync replay order: the standalone snapshot events land in
    //! the §5.3.7 order — Resync FIRST, durable facts, partials as
    //! replacing PartialSync — and `undo=None` publishes so a previous
    //! generation's hint clears.
    use super::*;

    #[test]
    fn snapshot_events_replay_order_is_fixed() {
        let snapshot = crate::host::Snapshot {
            active_turn: Some(crate::host::projection::ActiveTurn {
                turn_id: 9,
                text: "the prompt".into(),
                started_at_ms: 1,
                before_message_id: Some(3),
                origin: crate::host::TurnOrigin::UserInput,
                step: None,
                stop_requested: true,
                partial: vec![crate::host::projection::PartialMessage {
                    message_id: crate::host::MessageId {
                        run_id: "r-1".into(),
                        turn_id: 9,
                        step: 0,
                        index: 0,
                    },
                    kind: crate::model::ModelTextKind::Answer,
                    text: "part".into(),
                    completed: false,
                    source_message_id: None,
                }],
                retry: None,
            }),
            workers: Vec::new(),
            context: None,
            working_state: None,
            model: Some(ModelIdentity {
                provider_id: "p".into(),
                model_id: "m".into(),
                api: crate::config::ApiProtocol::Responses,
                effort: None,
            }),
            admin: None,
            admin_op_id: None,
            status: crate::host::HostStatus::Running,
            undo: None,
        };
        let events = snapshot_events(&snapshot);
        let kinds: Vec<&str> = events
            .iter()
            .map(|event| match event {
                HostEvent::Resync { .. } => "resync",
                HostEvent::ModelChanged(_) => "model",
                HostEvent::UndoChanged(_) => "undo",
                HostEvent::Worker(_) => "workers",
                HostEvent::TurnStarted { .. } => "turn_started",
                HostEvent::Progress {
                    progress: crate::model::ModelProgress::PartialSync { .. },
                    ..
                } => "partial",
                HostEvent::StopRequested { .. } => "stop",
                other => panic!("unexpected event in the snapshot replay: {other:?}"),
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                "resync",
                "model",
                "undo",
                "workers",
                "turn_started",
                "partial",
                "stop"
            ],
            "the replay order of §5.3.7"
        );
        assert!(matches!(
            events.first(),
            Some(HostEvent::Resync { running: true, .. })
        ));
        assert!(
            matches!(events[2], HostEvent::UndoChanged(None)),
            "undo=None publishes so stale hints clear"
        );
    }
}
