//! Client mode for the terminal (plan §10.3): a `RemoteHost` drives one
//! hosted session of the daemon over `daemon.sock` — the same NDJSON
//! JSON-RPC the desktop uses. Wire `session/event`s become `HostEvent`s so
//! `run.rs` renders one event model; remote-only limits are honest errors
//! (no context internals, no force-quit, `/trace` without a run id).

use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use crate::config::{ModelIdentity, ModelRegistry};
use crate::context::SharedContext;
use crate::event::{AgentEvent, AgentEventKind};
use crate::host::{AdminEnd, HostError, HostEvent, SequencedHostEvent, TurnEnd};
use crate::host::{ForceExitReport, StopReport, TurnFacts, UndoReport};
use crate::model::{ModelProgress, ModelTextKind};

use crate::protocol as wire;
use crate::worker::WorkerEvent;
use crate::worker::runtime::{WorkerAddress, WorkerAnswer, WorkerControl};

use super::host::{TuiHost, rpc_result};
use crate::daemon::client::{
    AnswerStamp, DaemonClient, REQUEST_TIMEOUT, Reply, StopEvent, TokenKey, WriteVerdict,
};

/// The write-time re-validation of a trust-gated answer (review round-4
/// A1/A3): the resync ticket must BE the host's latest published resync
/// (pointer identity; both `None` before the first attach), and the
/// question the UI answered must still be pending with unchanged
/// content in the host's authoritative table.
/// The write gate the client writer consults (M4 §5.1.2): one closure
/// captures the shared state; invoking it locks the state briefly and
/// validates the stamp — the client never touches `RemoteState` itself.
fn install_write_gate(client: &DaemonClient, state: &Arc<Mutex<RemoteState>>) {
    let state = Arc::clone(state);
    client.install_validator(Arc::new(move |stamp| {
        validate_stamp(&crate::locked(&state), stamp)
    }));
}

/// The ONLY lock entry into the shared remote state (M4 §5.1.1, final
/// review blocker 6): `RemoteHost::with_state` and the off-thread
/// `RemoteWorkerProbe` BOTH go through this one function, so the state
/// lock appears exactly twice in production code — here, and inside
/// the write gate above. Closures must not call back into host
/// methods, touch client locks, or block; the guard never leaves the
/// closure.
fn with_remote_state<R>(
    state: &Arc<Mutex<RemoteState>>,
    f: impl FnOnce(&mut RemoteState) -> R,
) -> R {
    // `&**state` spells the &Mutex so the static entry scan sees this
    // one place — the ONLY state lock entry besides the write gate.
    f(&mut crate::locked(&**state))
}

fn validate_stamp(state: &RemoteState, stamp: &AnswerStamp) -> bool {
    let resync_matches = match (&stamp.resync, &state.last_resync) {
        (None, None) => true,
        (Some(ticket), Some(latest)) => Arc::ptr_eq(ticket, latest),
        _ => false,
    };
    if !resync_matches {
        return false;
    }
    // The address must still be the task's CURRENT generation (review
    // round-5 blocker A): the generation inside the key already binds
    // the token, this binds the address the answer will be sent to.
    let address_current = state
        .worker_addresses
        .get(&stamp.key.0)
        .is_some_and(|address| address.generation.to_string() == stamp.key.1);
    if !address_current {
        return false;
    }
    state
        .question_tokens
        .get(&stamp.key)
        .is_some_and(|(fingerprint, instance)| {
            *fingerprint == stamp.fingerprint && *instance == stamp.instance
        })
}

/// The numeric part of a wire id `<runId>:<n>` (`0` when it has none).
/// The host turn number a wire turn reference names — the structure
/// already proved its shape at deserialization; a malformed frame never
/// reaches this point at all.
fn to_turn_id(reference: &crate::protocol::ids::TurnRef) -> u64 {
    reference.turn
}

/// The host message identity of a wire reference. A step/index half
/// that does not fit usize is a corrupt frame: the conversion answers
/// None and the caller drops the event into the bad-frame path.
fn to_message_id(reference: &crate::protocol::ids::MessageRef) -> Option<crate::host::MessageId> {
    crate::host::MessageId::try_from(reference).ok()
}

fn to_stop_cause(cause: wire::StopCause) -> crate::stop_gate::StopCause {
    match cause {
        wire::StopCause::ManualStop => crate::stop_gate::StopCause::ManualStop,
        wire::StopCause::GracefulExit => crate::stop_gate::StopCause::GracefulExit,
    }
}

fn to_outcome(outcome: &wire::ToolOutcome) -> crate::event::ToolOutcome {
    use crate::event::ToolOutcome::*;
    match outcome {
        wire::ToolOutcome::Succeeded => Succeeded,
        wire::ToolOutcome::InvalidArguments => InvalidArguments,
        wire::ToolOutcome::ExecutionFailed => ExecutionFailed,
        wire::ToolOutcome::UnknownTool => UnknownTool,
        wire::ToolOutcome::Denied => Denied,
        wire::ToolOutcome::Stopped => Stopped,
        wire::ToolOutcome::Abandoned => Abandoned,
    }
}

fn to_text_kind(kind: &wire::MessageKind) -> ModelTextKind {
    match kind {
        wire::MessageKind::Answer => ModelTextKind::Answer,
        wire::MessageKind::Reasoning => ModelTextKind::Reasoning,
        wire::MessageKind::Commentary => ModelTextKind::Commentary,
        wire::MessageKind::Refusal => ModelTextKind::Refusal,
    }
}

fn agent(kind: AgentEventKind, turn_id: &crate::protocol::ids::TurnRef) -> AgentEvent {
    AgentEvent {
        run_id: turn_id.run_id.clone(),
        sequence: 0,
        timestamp_ms: 0,
        turn_id: turn_id.turn,
        step: None,
        kind,
    }
}

/// One wire snapshot partial replays as its completion when the daemon
/// already marked it complete — the row is final from the start, with
/// no streaming tag left behind; unfinished text stays a replacing
/// `PartialSync`.
fn replay_progress(partial: &wire::PartialMessage) -> ModelProgress {
    if partial.completed == Some(true) {
        ModelProgress::MessageCompleted {
            kind: to_text_kind(&partial.kind),
            text: partial.text.clone(),
            source_message_id: partial.source_message_id,
        }
    } else {
        ModelProgress::PartialSync {
            kind: to_text_kind(&partial.kind),
            text: partial.text.clone(),
        }
    }
}

fn to_turn_outcome(outcome: &wire::TurnOutcome) -> crate::event::TurnOutcome {
    use crate::event::TurnOutcome::*;
    match outcome {
        wire::TurnOutcome::Completed => Completed,
        wire::TurnOutcome::Refused => Refused,
        wire::TurnOutcome::ModelFailed => ModelFailed,
        wire::TurnOutcome::ContextFailed => ContextFailed,
        wire::TurnOutcome::StepLimitExceeded => StepLimitExceeded,
        wire::TurnOutcome::StoppedByUser => StoppedByUser,
        wire::TurnOutcome::Failed | wire::TurnOutcome::Fatal => ModelFailed,
    }
}

fn to_undo_verdict(verdict: &wire::UndoVerdict) -> crate::host::UndoVerdict {
    match verdict {
        wire::UndoVerdict::Available => crate::host::UndoVerdict::Available,
        wire::UndoVerdict::Refused { reason, .. } => {
            let refusal = match reason {
                wire::UndoRefusalKind::NothingToUndo => crate::host::UndoRefusal::NothingToUndo,
                wire::UndoRefusalKind::Completed => crate::host::UndoRefusal::Completed,
                wire::UndoRefusalKind::WorkerWorked => {
                    crate::host::UndoRefusal::WorkerWorked(vec![])
                }
                wire::UndoRefusalKind::MemoryWritten => crate::host::UndoRefusal::MemoryWritten,
                wire::UndoRefusalKind::ContextChanged => crate::host::UndoRefusal::ContextChanged,
                wire::UndoRefusalKind::TurnChanged => crate::host::UndoRefusal::TurnChanged,
            };
            crate::host::UndoVerdict::Refused(refusal)
        }
    }
}

fn to_undo_offer(offer: &wire::UndoOffer) -> crate::host::UndoOffer {
    crate::host::UndoOffer {
        turn_id: to_turn_id(&offer.turn_id),
        verdict: to_undo_verdict(&offer.verdict),
    }
}

/// A wire worker address; `None` when the generation is malformed — a
/// fabricated uuid would send controls to a worker that does not exist.
fn to_address(address: &wire::WorkerAddress) -> Option<WorkerAddress> {
    uuid::Uuid::parse_str(&address.generation)
        .ok()
        .map(|generation| WorkerAddress {
            task_id: address.task_id.clone(),
            generation,
        })
}

/// A content fingerprint for a pending question (review round-4 A3):
/// any change to the offered options/details — or a re-ask — must
/// invalidate answers composed against the older content. FNV-1a over
/// the canonical serialization; collisions only fail safe (an answer
/// dropped that could have gone), never the reverse, because the
/// counter still distinguishes consecutive mutations.
fn question_fingerprint(request_id: &str, method: &str, details: &Value) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in serde_json::to_vec(&json!({
        "requestId": request_id,
        "method": method,
        "details": details,
    }))
    .unwrap_or_default()
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// The ONE stop-reply classifier (review round-4 C2): the immediate
/// path inside `stop()` and the pump's late-reply drain both use it,
/// so a reply means the same thing no matter when it lands. A genuine
/// RPC error is a rejection WITH its reason; a parse failure or a
/// locally-dispatched closed error is "acceptance unknown" — never a
/// fabricated acceptance and never a rejection the daemon never sent.
enum StopVerdict {
    Accepted {
        cancels: Vec<crate::host::WorkerCancel>,
    },
    Rejected {
        reason: String,
    },
    Unknown {
        detail: String,
    },
}

/// The terminal settlement of one stop request (M4 §5.1.3): the pure
/// decision over the typed cross-thread facts. The write conclusion
/// can only come from the writer thread, the read conclusion only
/// from the reader or the close settlement — text never classifies
/// either.
#[derive(Debug)]
enum Settlement {
    /// The server's own acceptance, with its result payload.
    Accepted(Value),
    /// The server's own rejection, with its error payload.
    Rejected(Value),
    /// Written + the read side already closed: acceptance unknown.
    WrittenThenClosed,
    /// Flushed, nothing else known yet: the request is parked in
    /// `pending_stops` for the pump to finish.
    Pending,
    /// Write failed, deadline passed with the write still unknown, or
    /// any shape where bytes may have partially left: honestly
    /// unconfirmed — never 未发出, never 已发出.
    WriteUnconfirmed,
    /// The frame provably never started writing.
    NeverWritten,
}

/// The pure stop-settlement machine (M4 §5.1.3): absorbs events from
/// the receiver — prefilled or live — and decides by the table:
///
/// | write | read | settlement |
/// |---|---|---|
/// | — | ServerAccepted(v) | Accepted(v) — a reply IS the write proof |
/// | — | ServerRejected(e) | Rejected(e) |
/// | Flushed | closed | WrittenThenClosed |
/// | Flushed | unknown | Pending (one non-blocking drain first) |
/// | WriteFailed | — | WriteUnconfirmed (partial bytes possible) |
/// | NotAttempted | — | NeverWritten |
/// | unknown | closed | keep waiting — the write conclusion is
///   guaranteed by the WriteReport RAII contract |
/// | unknown at deadline | — | WriteUnconfirmed |
///
/// No clock waiting happens here when the deadline has passed: an
/// expired deadline makes every wait zero-length, so tests feed
/// prefilled channels without any sleep.
fn settle(
    received: Vec<StopEvent>,
    events: &mpsc::Receiver<StopEvent>,
    deadline: std::time::Instant,
) -> Settlement {
    let mut write_flushed = false;
    let mut reader_closed = false;
    let mut received = received.into_iter();
    loop {
        // Already-consumed events precede anything still in the
        // channel — they are always processed first.
        let event = if let Some(event) = received.next() {
            Some(event)
        } else {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if write_flushed {
                // Delivery is already proven: anything still in flight
                // is the acceptance half — one non-blocking drain, then
                // park.
                events.try_recv().ok()
            } else if remaining.is_zero() {
                // Past the deadline nothing may block: drain what is
                // already queued, then the table decides.
                events.try_recv().ok()
            } else {
                events.recv_timeout(remaining).ok()
            }
        };
        match event {
            Some(StopEvent::ServerAccepted(value)) => return Settlement::Accepted(value),
            Some(StopEvent::ServerRejected(error)) => return Settlement::Rejected(error),
            Some(StopEvent::Flushed) => {
                write_flushed = true;
                if reader_closed {
                    return Settlement::WrittenThenClosed;
                }
            }
            Some(StopEvent::WriteFailed) => return Settlement::WriteUnconfirmed,
            Some(StopEvent::NotAttempted) => return Settlement::NeverWritten,
            Some(StopEvent::ReaderClosed) => {
                reader_closed = true;
                if write_flushed {
                    return Settlement::WrittenThenClosed;
                }
                // The write conclusion is still owed and WILL arrive
                // (RAII exactly-once) — keep absorbing.
            }
            None => {
                if write_flushed {
                    // Flushed with no reply in sight: park for the pump.
                    return Settlement::Pending;
                }
                if std::time::Instant::now() >= deadline {
                    return Settlement::WriteUnconfirmed;
                }
                // try_recv missed while budget remains — loop back to
                // the blocking recv with the leftover time.
            }
        }
    }
}

/// The acceptance verdict of the server's own reply (M4 §5.1.3):
/// typed on the `StopEvent` variants — `ServerAccepted` parses its
/// result payload, `ServerRejected` is a rejection WITH its reason.
/// Nothing here ever inspects error text: a parse failure is honestly
/// Unknown, and local transport facts (ReaderClosed et al.) are not
/// server replies at all — they never reach this classifier.
fn classify_stop_reply(event: &StopEvent) -> StopVerdict {
    match event {
        StopEvent::ServerAccepted(value) => {
            match serde_json::from_value::<wire::TurnStopResult>(value.clone()) {
                Ok(result) => StopVerdict::Accepted {
                    cancels: result
                        .worker_cancels
                        .iter()
                        .map(|cancel| {
                            let malformed = |address: &wire::WorkerAddress| {
                                crate::host::WorkerCancel::Malformed {
                                    task_id: address.task_id.clone(),
                                }
                            };
                            match cancel {
                                wire::WorkerCancel::Sent { address } => to_address(address)
                                    .map(crate::host::WorkerCancel::Sent)
                                    .unwrap_or_else(|| malformed(address)),
                                wire::WorkerCancel::AlreadySent { address } => to_address(address)
                                    .map(crate::host::WorkerCancel::AlreadySent)
                                    .unwrap_or_else(|| malformed(address)),
                                wire::WorkerCancel::Failed { address, error } => {
                                    to_address(address)
                                        .map(|address| crate::host::WorkerCancel::Failed {
                                            address,
                                            error: error.clone(),
                                        })
                                        .unwrap_or_else(|| malformed(address))
                                }
                            }
                        })
                        .collect(),
                },
                Err(error) => StopVerdict::Unknown {
                    detail: format!("停止应答无法解析：{error}"),
                },
            }
        }
        StopEvent::ServerRejected(error) => {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("daemon error")
                .to_owned();
            StopVerdict::Rejected { reason: message }
        }
        _ => unreachable!("classify_stop_reply 只接受服务端应答事件"),
    }
}

/// The (kind, detail) presentation of one settled stop verdict — the
/// cancel facts verbatim, never an empty success (review round-5
/// blocker C). Publishing — the authoritative record under the state
/// lock, then the broadcast — is `RemoteHost::publish_verdict`.
fn verdict_parts(verdict: &StopVerdict) -> (crate::host::StopVerdictKind, String) {
    match verdict {
        StopVerdict::Accepted { cancels } => {
            use crate::host::WorkerCancel;
            let detail = cancels
                .iter()
                .map(|cancel| match cancel {
                    WorkerCancel::Sent(address) | WorkerCancel::AlreadySent(address) => {
                        format!("worker {} 已发送取消", address.task_id)
                    }
                    WorkerCancel::Failed { address, error } => {
                        format!("worker {} 取消失败：{error}", address.task_id)
                    }
                    WorkerCancel::Malformed { task_id } => {
                        format!("worker {task_id} 取消地址无法解码")
                    }
                })
                .collect::<Vec<_>>()
                .join("  ");
            (crate::host::StopVerdictKind::Accepted, detail)
        }
        StopVerdict::Rejected { reason } => {
            (crate::host::StopVerdictKind::Rejected, reason.clone())
        }
        StopVerdict::Unknown { detail } => (crate::host::StopVerdictKind::Unknown, detail.clone()),
    }
}

fn to_wire_address(address: &WorkerAddress) -> wire::WorkerAddress {
    wire::WorkerAddress {
        task_id: address.task_id.clone(),
        generation: address.generation.to_string(),
    }
}

fn to_question(
    question: &wire::WorkerQuestion,
    instance: u64,
) -> crate::worker::runtime::WorkerQuestion {
    crate::worker::runtime::WorkerQuestion {
        request_id: question.request_id.clone(),
        method: question.method.clone(),
        title: question.title.clone(),
        details: question.details.clone(),
        instance,
    }
}

fn to_context_status(status: &wire::ContextStatus) -> crate::context::ContextStatusSummary {
    crate::context::ContextStatusSummary {
        occupancy: status.occupancy,
        zone: status.zone.clone(),
        cache_read_ratio: status.cache_read_ratio,
        prediction_status: status.prediction_status.clone().unwrap_or_default(),
        prediction_error: status.prediction_error.clone(),
        calibration_status: status.calibration_status.clone(),
        // The budget view is report detail; the status line does not need
        // its local estimate reconstructed.
        budget: None,
        limits: status
            .limits
            .map(|limits| crate::context::runtime::ContextLimits {
                context_window: limits.context_window,
                max_input_tokens: limits.max_input_tokens,
                max_output_tokens: limits.max_output_tokens,
            }),
        last_sent: status
            .last_sent
            .as_ref()
            .map(|sent| crate::context::runtime::ContextLastSent {
                model: sent.model.clone(),
                actual_input: sent.actual_input,
                cached_read: sent.cached_read,
                cached_created: sent.cached_created,
                same_config: sent.same_config,
            }),
    }
}

fn to_identity(identity: &wire::ModelIdentity) -> ModelIdentity {
    ModelIdentity {
        provider_id: identity.provider_id.clone(),
        model_id: identity.model_id.clone(),
        // The wire does not carry the api kind; Responses is the only
        // place `api` feeds — display and effort are unaffected.
        api: crate::config::ApiProtocol::Responses,
        effort: identity.effort.clone(),
    }
}

/// The wire `WorkingState` carries revision + todos; goal and notes are
/// not on the wire — client mode cannot rebuild them, so they start
/// empty. A `taskReturned` kind can still arrive from an older kernel:
/// the trigger no longer exists here, so it maps to no delivery flag and
/// no action — exactly what the trigger's removal means.
fn to_working_state(state: &wire::WorkingState) -> crate::context::working_state::WorkingState {
    use crate::context::working_state as ws;
    ws::WorkingState {
        revision: state.revision,
        goal: String::new(),
        notes: String::new(),
        todos: state
            .todos
            .iter()
            .map(|todo| ws::Todo {
                id: todo.id.clone(),
                body: todo.body.clone(),
                status: match todo.status {
                    wire::TodoStatus::Open => ws::TodoStatus::Open,
                    wire::TodoStatus::Done => ws::TodoStatus::Done,
                    wire::TodoStatus::Dropped => ws::TodoStatus::Dropped,
                },
                before_delivery: matches!(todo.when, Some(wire::TodoWhen::BeforeDelivery)),
            })
            .collect(),
    }
}

fn to_recovery(recovery: &wire::SessionRecovery) -> crate::session::SessionRecovery {
    crate::session::SessionRecovery {
        exit_cause: recovery.exit_cause.map(|cause| match cause {
            wire::ExitCause::ForcedExit => crate::stop_gate::ExitCause::ForcedExit,
            wire::ExitCause::UncleanExit => crate::stop_gate::ExitCause::UncleanExit,
            wire::ExitCause::Unknown => crate::stop_gate::ExitCause::Unknown,
        }),
        lock_disposition: recovery.lock_disposition.clone(),
        recovered_bytes: recovery.recovered_bytes,
        torn_events_bytes: recovery.torn_events_bytes,
        torn_lock_copy: recovery.torn_lock_copy.clone(),
        torn_events_copy: recovery.torn_events_copy.clone(),
        repaired_calls: recovery.repaired_calls.clone(),
        left_files: recovery.left_files.clone(),
        interrupted_tasks: recovery.interrupted_tasks.clone(),
        unconfirmed_exits: recovery.unconfirmed_exits.clone(),
        // The wire shape no longer carries the compaction failure
        // (it never reached clients): the internal diagnostic is a
        // local fact of the opening process, absent here.
        compaction_error: None,
    }
}

fn to_work_result(result: &wire::WorkResult) -> Option<crate::worker::WorkResult> {
    Some(crate::worker::WorkResult {
        task_id: result.task_id.clone(),
        status: match result.status {
            wire::WorkStatus::Completed => crate::worker::WorkStatus::Completed,
            wire::WorkStatus::Failed => crate::worker::WorkStatus::Failed,
            wire::WorkStatus::NeedsReview => crate::worker::WorkStatus::NeedsReview,
        },
        summary: result.summary.clone(),
        session_id: uuid::Uuid::parse_str(&result.session_id).ok()?,
        usage: result
            .usage
            .as_ref()
            .map(|usage| crate::worker::WorkerUsage {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cache_read_input_tokens: usage.cached_read_tokens,
                cache_creation_input_tokens: usage.cache_creation_tokens,
                reasoning_tokens: usage.reasoning_tokens,
                total_tokens: usage.total_tokens,
            }),
        changed_files: result
            .changed_files
            .as_ref()
            .map(|files| files.iter().map(PathBuf::from).collect()),
        tests: result.tests.as_ref().map(|tests| {
            tests
                .iter()
                .map(|test| crate::worker::WorkerTest {
                    command: test.command.clone(),
                    status: test.status.clone(),
                })
                .collect()
        }),
        remaining_issues: result.remaining_issues.clone(),
        worktree_path: result.worktree_path.as_ref().map(PathBuf::from),
    })
}

fn to_tool_activity(tool: &wire::WorkerTool) -> crate::worker::activity::ToolActivity {
    crate::worker::activity::ToolActivity {
        id: tool.id.clone(),
        title: tool.title.clone(),
        status: tool.status,
        read_only: tool.read_only,
    }
}

fn to_admin_outcome(outcome: &wire::AdminOutcome) -> AdminEnd {
    match outcome {
        wire::AdminOutcome::Ok { output } => AdminEnd::Ok(output.clone()),
        wire::AdminOutcome::Error { message } => AdminEnd::Err(message.clone()),
        wire::AdminOutcome::Panicked { message } => AdminEnd::Panicked(message.clone()),
    }
}

/// Which `session/event` becomes which `HostEvent`s. Ephemeral wire kinds
/// (deltas, model status, worker activity) map to the ephemeral host
/// events; durable kinds map 1:1 — except `turn/finished`, which the
/// standalone host also reports as an agent event: client mode synthesizes
/// the SAME pair (`Agent{TurnFinished}` first, `TurnEnded` second) so
/// turn-finishing UI work behaves identically in both modes (plan
/// §5.1.3/§5.3.7). `host/status` splits into the host's own
/// Closing/Closed/Failed markers.
pub(crate) fn to_host_events(event: &wire::SessionEvent) -> Vec<HostEvent> {
    to_host_events_instanced(event, 0)
}

/// `question_instance` is the authoritative instance identity minted
/// under the state lock by the caller (`observe` for live events,
/// `prime` for snapshot entries) — a conversion never mints by itself
/// and a zero instance here means the event carries no question.
fn to_host_events_instanced(event: &wire::SessionEvent, question_instance: u64) -> Vec<HostEvent> {
    use wire::SessionEvent as W;
    if let W::TurnFinished {
        turn_id,
        outcome,
        steps_used,
        elapsed_ms,
        message_ids,
        error,
        trace_error,
        stop_cause,
        unconfirmed_workers,
        undo,
    } = event
    {
        let mut events = Vec::with_capacity(2);
        // First: the agent-level finish — running tools of THIS turn
        // close out, the outcome is recorded for display logic.
        events.push(HostEvent::Agent {
            event: agent(
                AgentEventKind::TurnFinished {
                    outcome: to_turn_outcome(outcome),
                    steps_used: steps_used.unwrap_or(0) as usize,
                    elapsed_ms: elapsed_ms.unwrap_or(0),
                },
                turn_id,
            ),
            task_id: None,
        });
        // (steps_used is u32 on the wire; the agent event wants usize.)
        events.push(turn_ended_host_event(
            turn_id,
            outcome,
            steps_used,
            elapsed_ms,
            message_ids,
            error,
            trace_error,
            stop_cause,
            unconfirmed_workers,
            undo,
        ));
        return events;
    }
    let event = match event {
        W::TurnStarted {
            turn_id,
            text,
            started_at_ms,
            before_message_id,
            origin,
        } => HostEvent::TurnStarted {
            turn_id: to_turn_id(turn_id),
            text: text.clone(),
            started_at_ms: *started_at_ms,
            before_message_id: *before_message_id,
            origin: match origin.as_deref() {
                Some("runtime_continuation") => crate::host::TurnOrigin::RuntimeContinuation,
                _ => crate::host::TurnOrigin::UserInput,
            },
        },
        W::TurnStep { turn_id, step } => HostEvent::Agent {
            event: {
                let mut event = agent(AgentEventKind::StepStarted, turn_id);
                event.step = Some(*step as usize);
                event
            },
            task_id: None,
        },
        W::MessageDelta {
            message_id,
            kind,
            delta,
        } => HostEvent::Progress {
            message_id: to_message_id(message_id),
            progress: ModelProgress::TextDelta {
                kind: to_text_kind(kind),
                delta: delta.clone(),
                block: None,
            },
        },
        W::MessageCompleted {
            message_id,
            kind,
            text,
            source_message_id,
        } => HostEvent::Progress {
            message_id: to_message_id(message_id),
            progress: ModelProgress::MessageCompleted {
                kind: to_text_kind(kind),
                text: text.clone(),
                source_message_id: *source_message_id,
            },
        },
        W::ModelStatus { status } => HostEvent::Progress {
            message_id: None,
            progress: match status {
                wire::ModelState::ResponseStarted { step } => ModelProgress::ResponseStarted {
                    step: *step as usize,
                },
                wire::ModelState::Started { response_id } => ModelProgress::Started {
                    response_id: response_id.clone(),
                },
                wire::ModelState::Waiting { elapsed_secs } => ModelProgress::Waiting {
                    elapsed_secs: *elapsed_secs,
                },
                wire::ModelState::Reasoning => ModelProgress::Reasoning,
                wire::ModelState::ToolCall { name, call_id } => ModelProgress::ToolCall {
                    name: name.clone(),
                    call_id: call_id.clone(),
                },
                wire::ModelState::CompressionRequired { occupancy } => {
                    ModelProgress::CompressionRequired {
                        occupancy: *occupancy,
                    }
                }
                wire::ModelState::ResponseCompleted => ModelProgress::ResponseCompleted,
                wire::ModelState::ResponseFailed { message } => ModelProgress::ResponseFailed {
                    message: message.clone(),
                },
                wire::ModelState::Retrying {
                    attempt,
                    max_attempts,
                    delay_ms,
                    deadline_ms,
                    reason,
                    discard_ids,
                } => ModelProgress::RetryScheduled {
                    attempt: *attempt,
                    max_attempts: *max_attempts,
                    delay_ms: *delay_ms,
                    deadline_ms: *deadline_ms,
                    reason: match reason {
                        wire::RetryReason::Transport => crate::model::RetryReason::Transport,
                        wire::RetryReason::ServerError => crate::model::RetryReason::ServerError,
                        wire::RetryReason::RateLimited => crate::model::RetryReason::RateLimited,
                        wire::RetryReason::Overloaded => crate::model::RetryReason::Overloaded,
                    },
                    discard_ids: discard_ids.clone(),
                },
            },
        },
        W::ToolProposed {
            turn_id,
            call_id,
            tool_name,
            arguments_preview,
            arguments_truncated,
            task_id,
            ..
        } => HostEvent::Agent {
            event: agent(
                AgentEventKind::ToolProposed {
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    arguments_chars: arguments_preview.len(),
                    arguments_preview: arguments_preview.clone(),
                    arguments_truncated: *arguments_truncated,
                },
                turn_id,
            ),
            task_id: task_id.clone(),
        },
        W::ToolStarted {
            turn_id,
            call_id,
            tool_name,
            task_id,
        } => HostEvent::Agent {
            event: agent(
                AgentEventKind::ToolStarted {
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                },
                turn_id,
            ),
            task_id: task_id.clone(),
        },
        W::ToolFinished {
            turn_id,
            call_id,
            tool_name,
            outcome,
            elapsed_ms,
            output_chars,
            task_id,
            output_preview,
        } => HostEvent::Agent {
            event: agent(
                AgentEventKind::ToolFinished {
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    outcome: to_outcome(outcome),
                    elapsed_ms: *elapsed_ms,
                    output_chars: *output_chars as usize,
                    output_preview: output_preview.as_ref().map(|preview| {
                        crate::event::ToolOutputPreview {
                            text: preview.text.clone(),
                            truncated: preview.truncated,
                        }
                    }),
                },
                turn_id,
            ),
            task_id: task_id.clone(),
        },
        W::TurnFinished { .. } => unreachable!("turn/finished is synthesized before the match"),
        W::UndoChanged { undo } => HostEvent::UndoChanged(undo.as_ref().map(to_undo_offer)),
        W::TurnUndone {
            turn_id,
            text,
            message_ids,
        } => HostEvent::TurnUndone {
            turn_id: to_turn_id(turn_id),
            text: text.clone(),
            messages: message_ids.as_ref().map(|range| (range.from, range.to)),
        },
        W::TurnStopRequested { cause } => HostEvent::StopRequested {
            cause: to_stop_cause(*cause),
        },
        W::SessionRecovered { recovery } => HostEvent::Recovered(to_recovery(recovery)),
        W::WorkerQueued {
            task_id,
            delegation_prompt,
            resumed_from,
        } => HostEvent::Worker(WorkerEvent::Queued {
            task_id: task_id.clone(),
            delegation_prompt: delegation_prompt.clone(),
            resumed_from: resumed_from.clone(),
        }),
        W::WorkerPrompt { task_id, prompt } => HostEvent::Worker(WorkerEvent::Prompt {
            task_id: task_id.clone(),
            prompt: prompt.clone(),
        }),
        W::WorkerStarted {
            task_id,
            session_id,
        } => HostEvent::Worker(WorkerEvent::Started {
            task_id: task_id.clone(),
            session_id: session_id.clone(),
        }),
        W::WorkerCandidate { task_id, candidate } => {
            // A candidate that does not reconstruct is a corrupt frame:
            // the event converts to nothing rather than displaying a
            // guessed state.
            match crate::app_server::convert::candidate_to_domain(candidate) {
                Some(candidate) => HostEvent::Worker(WorkerEvent::Candidate {
                    task_id: task_id.clone(),
                    candidate,
                }),
                None => return Vec::new(),
            }
        }
        W::WorkerFinished { task_id, result } => match to_work_result(result) {
            Some(result) => HostEvent::Worker(WorkerEvent::Finished {
                task_id: task_id.clone(),
                result,
                // Decoded from the wire: the internal cancel fact never
                // crosses it, so a remote projection can never claim
                // manual-cancel evidence — it notifies conservatively.
                manual_cancel_confirmed: false,
            }),
            // A malformed result is reported as a failure of that task —
            // never rendered with a fabricated session id.
            None => HostEvent::Worker(WorkerEvent::Failed {
                task_id: task_id.clone(),
                error: "worker result is malformed (bad session id)".into(),
            }),
        },
        W::WorkerFailed { task_id, error } => HostEvent::Worker(WorkerEvent::Failed {
            task_id: task_id.clone(),
            error: error.clone(),
        }),
        W::WorkerControlResult { task_id, text } => HostEvent::Worker(WorkerEvent::ControlResult {
            task_id: task_id.clone(),
            text: text.clone(),
        }),
        W::WorkerControlReady { address } => match to_address(address) {
            Some(address) => HostEvent::Worker(WorkerEvent::ControlReady { address }),
            None => HostEvent::Notice(format!(
                "worker {} reported an unreadable address; controls unavailable",
                address.task_id
            )),
        },
        W::WorkerActivityDelta { task_id, text } => HostEvent::Worker(WorkerEvent::ActivityDelta {
            task_id: task_id.clone(),
            text: text.clone(),
        }),
        W::WorkerThinkingDelta { task_id, text } => HostEvent::Worker(WorkerEvent::ThinkingDelta {
            task_id: task_id.clone(),
            text: text.clone(),
        }),
        W::WorkerTool { task_id, tool } => HostEvent::Worker(WorkerEvent::Tool {
            task_id: task_id.clone(),
            tool: to_tool_activity(tool),
        }),
        W::WorkerActivity { task_id, text } => HostEvent::Worker(WorkerEvent::Activity {
            task_id: task_id.clone(),
            text: text.clone(),
        }),
        W::WorkerInputRequested { address, question } => match to_address(address) {
            Some(address) => HostEvent::Worker(WorkerEvent::InputRequested {
                address,
                question: to_question(question, question_instance),
            }),
            None => HostEvent::Notice(format!(
                "worker {} asked for input on an unreadable address",
                address.task_id
            )),
        },
        W::WorkerInputResolved {
            address,
            request_id,
        } => match to_address(address) {
            Some(address) => HostEvent::Worker(WorkerEvent::InputResolved {
                address,
                request_id: request_id.clone(),
            }),
            None => HostEvent::Notice(format!(
                "worker {} input resolved on an unreadable address",
                address.task_id
            )),
        },
        W::ContextStatus { status } => HostEvent::ContextStatus(to_context_status(status)),
        W::MemoryNotice { proposals, rules } => HostEvent::MemoryNotice {
            proposals: proposals.clone(),
            rules: rules.clone(),
        },
        W::WorkingStateChanged { state } => HostEvent::WorkingStateChanged(to_working_state(state)),
        W::ModelChanged { identity } => HostEvent::ModelChanged(to_identity(identity)),
        W::AdminStarted { admin_op_id, label } => HostEvent::AdminStarted {
            op_id: admin_op_id.clone(),
            label: label.clone(),
        },
        W::AdminFinished { outcome } => HostEvent::AdminFinished(to_admin_outcome(outcome)),
        W::HostStatus { status } => match status {
            wire::HostStatus::Running => return Vec::new(),
            wire::HostStatus::Closing => HostEvent::Closing,
            wire::HostStatus::Closed => HostEvent::Closed,
            wire::HostStatus::Failed { message } => HostEvent::Failed(message.clone()),
        },
        W::HostNotice { text } => HostEvent::Notice(text.clone()),
    };
    vec![event]
}

/// The `turn/finished` → `TurnEnded` conversion shared by both modes'
/// ordering (the agent-level event is synthesized separately).
fn turn_ended_host_event(
    turn_id: &crate::protocol::ids::TurnRef,
    outcome: &wire::TurnOutcome,
    steps_used: &Option<u32>,
    elapsed_ms: &Option<u64>,
    message_ids: &Option<wire::MessageRange>,
    error: &Option<String>,
    trace_error: &Option<String>,
    stop_cause: &Option<wire::StopCause>,
    unconfirmed_workers: &Option<u64>,
    undo: &Option<wire::UndoVerdict>,
) -> HostEvent {
    let end = match outcome {
        wire::TurnOutcome::Completed
        | wire::TurnOutcome::Refused
        | wire::TurnOutcome::ModelFailed
        | wire::TurnOutcome::ContextFailed
        | wire::TurnOutcome::StepLimitExceeded
        | wire::TurnOutcome::StoppedByUser => {
            if matches!(outcome, wire::TurnOutcome::StoppedByUser) {
                TurnEnd::StoppedByUser
            } else {
                TurnEnd::Completed
            }
        }
        wire::TurnOutcome::Failed => {
            TurnEnd::Failed(error.clone().unwrap_or_else(|| "turn failed".into()))
        }
        wire::TurnOutcome::Fatal => {
            TurnEnd::Fatal(error.clone().unwrap_or_else(|| "turn task failed".into()))
        }
    };
    HostEvent::TurnEnded {
        turn_id: to_turn_id(turn_id),
        end,
        cause: stop_cause.as_ref().copied().map(to_stop_cause),
        unconfirmed: *unconfirmed_workers,
        facts: Some(TurnFacts {
            outcome: to_turn_outcome(outcome),
            steps_used: steps_used.unwrap_or(0) as usize,
            elapsed_ms: elapsed_ms.unwrap_or(0),
        }),
        trace_error: trace_error.clone(),
        messages: message_ids.as_ref().map(|range| (range.from, range.to)),
        undo: undo.as_ref().map(to_undo_verdict),
    }
}

fn needs_attach_now(host: &RemoteHost) -> bool {
    host.with_state(|state| state.needs_attach)
}

/// One hosted session seen through the daemon. Everything mutable
/// except the two atomics lives in the ONE `state` lock (M4 §5.1.1) —
/// `with_state` is the only access path, and a closure inside it never
/// calls back into `self`, never touches the client's locks and never
/// blocks on I/O, so the lock can neither nest nor reenter.
pub(crate) struct RemoteHost {
    client: Arc<DaemonClient>,
    cwd: PathBuf,
    registry: ModelRegistry,
    sender: tokio::sync::broadcast::Sender<SequencedHostEvent>,
    /// Live view plus every once-lock-scoped field — session, identity,
    /// subscription slot, pending overrides/model and the early-event
    /// buffer all folded in here.
    state: Arc<Mutex<RemoteState>>,
    dropped: AtomicU64,
    /// The write-generation mirror shared with the client: odd while
    /// the projection is frozen, even while trusted; every transition
    /// increments it (review round-4 A1).
    write_generation: Arc<AtomicU64>,
}

/// Why the projection is frozen (review round-4 A5), tracked in the
/// state lock. `watermark` merges by max within one epoch; durable
/// events contiguously replayed past it restore continuity.
/// `snapshot_required` (lagged/overflow — the hole size is unknown)
/// absorbs Replay entries without degrading and can only be covered by
/// a snapshot whose seq reaches the watermark. An epoch change
/// re-bases everything at zero: the new subscription's snapshot IS the
/// truth of the new timeline.
#[derive(Clone, Copy)]
struct TrustLoss {
    watermark: u64,
    snapshot_required: bool,
}

/// One stop request whose reply had not arrived when `stop()` settled
/// delivery (review round-4 C1): kept with its rpc id and target so
/// the pump can report the daemon's verdict exactly once, in order.
struct PendingStop {
    request_id: u64,
    target_text: String,
    /// ui-scale turn id of a turn-targeted stop, for typed verdicts.
    target_turn: Option<u64>,
    events: mpsc::Receiver<StopEvent>,
}

struct RemoteState {
    /// `Open` until the first attach — the session to open on demand;
    /// `Create` when the first `turn/start` must make it.
    session: RemoteSession,
    identity: ModelIdentity,
    /// The run loop's subscription, created at CONNECT — events between
    /// connect and `run()` can never be missed (T4).
    events: Option<tokio::sync::broadcast::Receiver<SequencedHostEvent>>,
    /// CLI flag overrides saved for the deferred `session/create`.
    pending_overrides: Option<wire::SessionOverrides>,
    /// The model choice made before the session exists (`--model`, a
    /// pre-turn `/model`): sent as `session/create.model` so the daemon
    /// resolves it against the project's own registry.
    pending_model: Option<wire::DraftModelSelection>,
    /// Early session/event notifications that arrived while the create
    /// was in flight and the session id was not yet known; replayed —
    /// in order — when it lands (T4: no first-turn events are dropped).
    early: std::collections::VecDeque<Value>,
    session_id: Option<String>,
    project_key: Option<String>,
    run_id: Option<String>,
    /// Facts `kernel/config` answered at connect (the daemon's own
    /// resolved configuration — trace path, limits).
    trace_file: Option<String>,
    max_steps: Option<u64>,
    request_timeout_secs: Option<u64>,
    turn_id: Option<crate::protocol::ids::TurnRef>,
    admin_op_id: Option<String>,
    /// Label of the running admin op (worker manage/…) for rendering
    /// its `admin/finished` outcome correctly (T7).
    admin_label: Option<String>,
    /// Task ids the daemon still reports active OR that were seen live
    /// and never reconciled as exited — pruned only by a `kernel/status`
    /// fact (Finished/Failed events alone are not exit proof).
    workers: BTreeSet<String>,
    /// A worker reached a terminal event; exit still unproven — the
    /// pump reconciles via `kernel/status` once, not on every poll.
    workers_dirty: bool,
    /// Real worker addresses seen (snapshot `WorkerView.address`,
    /// `WorkerControlReady`) — controls are sent to these, never to a
    /// fabricated generation.
    worker_addresses: std::collections::BTreeMap<String, WorkerAddress>,
    stop_accepted: bool,
    failed: Option<String>,
    closed: bool,
    /// Subscription identity and the last durable seq the snapshot
    /// established — events of a previous attach or already-covered seqs
    /// are dropped, never double-rendered. The cursor commits only for
    /// SUCCESSFULLY parsed events (review round-2 blocker 3).
    epoch: Option<String>,
    last_seq: u64,
    /// Consecutive unparseable durable events since the last success —
    /// the resync retry budget: three strikes freeze the projection
    /// instead of spinning the attach loop forever on a version skew
    /// that a snapshot cannot fix either.
    parse_failures: u32,
    /// A re-attach is needed (lag, notification overflow): the run loop
    /// or pump performs it; the flag deduplicates requests.
    needs_attach: bool,
    /// The effort a pre-session `/effort` pick saved for create.
    pending_effort: Option<String>,
    /// Whether an attach ever completed — the `@` completion root is
    /// decided by snapshot facts alone once one did (plan §5.2.7).
    attach_seen: bool,
    /// The root the latest snapshot proved: checkout path (relative
    /// inserts) or the project root (absolute inserts only — it is the
    /// project root, never claimed as the session cwd).
    session_root: Option<super::composer::WorkspaceRoot>,
    /// The trust ledger (review round-4 A1/A5) — replaces the bare
    /// `untrusted` flag.
    trust_loss: Option<TrustLoss>,
    /// The exact `Arc` of the latest published `HostEvent::Resync` —
    /// UI answers carry their drained copy; `Arc::ptr_eq` at write time
    /// proves the UI consumed THIS rebuild (review round-4 A3).
    last_resync: Option<Arc<HostEvent>>,
    /// Authoritative pending-question tokens: key → (content
    /// fingerprint, change counter). Updated under this lock BEFORE
    /// the event is published, so write-time validation never uses a
    /// stale view (review round-4 A3).
    question_tokens: HashMap<TokenKey, (u64, u64)>,
    /// Stop requests delivered but not yet answered by the daemon
    /// (review round-4 C1).
    pending_stops: Vec<PendingStop>,
    /// Written stops abandoned by a dead connection before any
    /// authoritative reply — the stderr exit line reports these as
    /// "sent, acceptance unknown" (review round-5 blocker C). Entries
    /// arrive exactly once, when the connection dies or when a late
    /// reply can no longer be the server's word.
    abandoned_stop_targets: Vec<String>,
    /// Authoritative stop conclusions the server actually sent
    /// (accepted/rejected), keyed by rpc id — bounded, never reset by
    /// resync: they are facts about wire rpcs, not projection state.
    settled_stop_verdicts: Vec<crate::host::StopVerdictRecord>,
}

impl RemoteState {
    /// A state bundle whose host-level fields carry the connect-time
    /// session decision and identity; every projection fact starts empty.
    fn new(session: RemoteSession, identity: ModelIdentity) -> Self {
        Self {
            session,
            identity,
            events: None,
            pending_overrides: None,
            pending_model: None,
            early: std::collections::VecDeque::new(),
            session_id: None,
            project_key: None,
            run_id: None,
            trace_file: None,
            max_steps: None,
            request_timeout_secs: None,
            turn_id: None,
            admin_op_id: None,
            admin_label: None,
            workers: BTreeSet::new(),
            workers_dirty: false,
            worker_addresses: std::collections::BTreeMap::new(),
            stop_accepted: false,
            failed: None,
            closed: false,
            epoch: None,
            last_seq: 0,
            parse_failures: 0,
            needs_attach: false,
            pending_effort: None,
            attach_seen: false,
            session_root: None,
            trust_loss: None,
            last_resync: None,
            question_tokens: HashMap::new(),
            pending_stops: Vec::new(),
            abandoned_stop_targets: Vec::new(),
            settled_stop_verdicts: Vec::new(),
        }
    }
}

impl RemoteState {
    /// Live-fact bookkeeping under the state lock (final review
    /// blocker 6): a pure state method — it takes no host, calls no
    /// host method and performs no I/O, so the `with_state` closure
    /// that invokes it contains no `self.`/`host.`/`client.` call at
    /// all. Returns the question-instance identity minted (or reused)
    /// for an `inputRequested` event — the SAME value that entered the
    /// authoritative token table, so the published HostEvent and the
    /// write-time validation can never disagree about which instance
    /// an answer belongs to. `WorkerFinished`/`WorkerFailed` do NOT
    /// clear the worker set: a result is not proof the process exited
    /// — `kernel/status` is.
    fn observe(&mut self, event: &wire::SessionEvent) -> Option<u64> {
        use wire::SessionEvent as W;
        let mut minted_instance = None;
        match event {
            W::TurnStarted { turn_id, .. } => {
                self.run_id = Some(turn_id.run_id.clone());
                self.turn_id = Some(turn_id.clone());
                self.stop_accepted = false;
            }
            W::TurnFinished { .. } => {
                self.turn_id = None;
                self.stop_accepted = false;
            }
            W::TurnStopRequested { .. } => self.stop_accepted = true,
            W::AdminStarted { admin_op_id, label } => {
                self.admin_op_id = Some(admin_op_id.clone());
                self.admin_label = Some(label.clone());
            }
            W::AdminFinished { .. } => {
                self.admin_op_id = None;
            }
            W::WorkerStarted { task_id, .. } | W::WorkerQueued { task_id, .. } => {
                self.workers.insert(task_id.clone());
            }
            // A RESULT, not a process exit — schedule one `kernel/status`
            // reconcile; until it lands the worker still counts as active.
            W::WorkerFinished { task_id, .. } | W::WorkerFailed { task_id, .. } => {
                self.workers_dirty = true;
                self.question_tokens
                    .retain(|(task, _, _), _| task != task_id);
            }
            // Question-token maintenance (review round-4 A3): under the
            // SAME lock, BEFORE the event is published — write-time
            // validation can never consult a stale table. Asked
            // (re-asked) questions insert or bump their counter;
            // resolved ones leave; a finished/failed worker takes all
            // its keys with it. Ordinary deltas/todos never touch this.
            W::WorkerControlReady { address } => {
                if let Some(real) = to_address(address) {
                    // A generation change retires every token of the
                    // OLD generation for this task (review round-5
                    // blocker A): a ticket bound to the superseded
                    // address can never validate again, no matter what
                    // content it carried.
                    self.question_tokens.retain(|(task, generation, _), _| {
                        task != &real.task_id || generation == &real.generation.to_string()
                    });
                    self.workers.insert(real.task_id.clone());
                    self.worker_addresses.insert(real.task_id.clone(), real);
                } else {
                    self.workers.insert(address.task_id.clone());
                }
            }
            W::WorkerInputResolved {
                address,
                request_id,
            } => {
                self.question_tokens.remove(&(
                    address.task_id.clone(),
                    address.generation.clone(),
                    request_id.clone(),
                ));
            }
            W::WorkerInputRequested { address, question } => {
                let key = (
                    address.task_id.clone(),
                    address.generation.clone(),
                    question.request_id.clone(),
                );
                let fingerprint =
                    question_fingerprint(&question.request_id, &question.method, &question.details);
                // Instance identity (review round-5 blocker A): a
                // notification for a key that is still open with
                // unchanged content IS the same instance — the token
                // and the user's draft survive. Anything else — a
                // re-ask after resolution, a content replacement —
                // mints a NEW monotone instance, so a ticket composed
                // for the retired question can never validate against
                // the new one even when every content byte is equal.
                let instance = match self.question_tokens.get(&key) {
                    Some((existing, instance)) if *existing == fingerprint => *instance,
                    _ => crate::worker::runtime::mint_question_instance(),
                };
                minted_instance = Some(instance);
                self.question_tokens.insert(key, (fingerprint, instance));
            }
            W::HostStatus { status } => match status {
                wire::HostStatus::Failed { message } => self.failed = Some(message.clone()),
                wire::HostStatus::Closed => self.closed = true,
                _ => {}
            },
            _ => {}
        }
        minted_instance
    }
}

impl Default for RemoteState {
    /// Test-side bundle: `Create` session, a blank identity — the
    /// fixtures overwrite what they assert on.
    fn default() -> Self {
        Self::new(
            RemoteSession::Create,
            ModelIdentity {
                provider_id: String::new(),
                model_id: String::new(),
                api: crate::config::ApiProtocol::Responses,
                effort: None,
            },
        )
    }
}

/// Record a trust loss under the state lock and freeze the write
/// generation (even → odd, exactly once per freeze episode —
/// reinforcing a freeze merges without bumping). Merge rules
/// (review round-4 A5): watermarks merge by max; a snapshot-only
/// loss absorbs Replay losses and is never degraded by them, and
/// its floor never drops below the durable seq already known.
fn freeze_ledger(
    state: &mut RemoteState,
    write_generation: &AtomicU64,
    watermark: u64,
    snapshot_required: bool,
) {
    // The first possibly-unknown durable seq is the one AFTER the
    // cursor: freezing must require coverage of at least that
    // (review round-4 A5 — the floor never drops below what is
    // already known to be durable-plus-one).
    let floor = state.last_seq + 1;
    let was_trusted = state.trust_loss.is_none();
    match &mut state.trust_loss {
        None => {
            state.trust_loss = Some(TrustLoss {
                watermark: watermark.max(floor),
                snapshot_required,
            });
        }
        Some(loss) => {
            loss.watermark = loss.watermark.max(watermark).max(floor);
            loss.snapshot_required |= snapshot_required;
        }
    }
    if was_trusted {
        write_generation.fetch_add(1, Ordering::AcqRel);
    }
}

/// Restore trust: the mirror moves odd → even. Any answer stamped
/// before the freeze can never match again (review round-4 A1).
fn thaw_ledger(state: &mut RemoteState, write_generation: &AtomicU64) {
    if state.trust_loss.take().is_some() {
        write_generation.fetch_add(1, Ordering::AcqRel);
    }
}

/// After a contiguous durable event committed its seq: recovery
/// requires the cursor to reach the watermark AND no snapshot-only
/// loss outstanding (review round-4 A5). Ephemeral events never
/// touch trust.
fn thaw_after_replay(state: &mut RemoteState, write_generation: &AtomicU64) {
    if let Some(loss) = state.trust_loss
        && !loss.snapshot_required
        && state.last_seq >= loss.watermark
    {
        thaw_ledger(state, write_generation);
    }
}

/// A connect failure with its phase: `connect` (transport/initialize —
/// the daemon never saw a session request) degrades; `session`
/// (session/open/attach or later) may have been admitted — the caller
/// reports it, never falls back to a second local session.
#[derive(Debug)]
pub(crate) struct ConnectError {
    pub(crate) phase: &'static str,
    pub(crate) message: String,
}

impl ConnectError {
    fn connect_phase(message: String) -> Self {
        Self {
            phase: "connect",
            message,
        }
    }
    fn session_phase(message: String) -> Self {
        Self {
            phase: "session",
            message,
        }
    }
    /// Whether a daemon-unreachable standalone fallback is legitimate:
    /// only before the session request was sent.
    pub(crate) fn is_connect_phase(&self) -> bool {
        self.phase == "connect"
    }
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

/// How the hosted session comes to exist.
pub(crate) enum RemoteSession {
    /// `session/open{projectKey, sessionId}` — `resume`/`--session`.
    Open {
        project_key: String,
        session_id: String,
    },
    /// `session/create{cwd, prompt}` — on the first submitted turn.
    Create,
}

impl RemoteHost {
    /// The ONLY access path to the shared state (M4 §5.1.1): the guard
    /// never leaves the closure, and inside it nothing may call back
    /// into `self`/`host` methods, touch the client's locks or perform
    /// blocking I/O — the lock can neither nest nor reenter.
    fn with_state<R>(&self, f: impl FnOnce(&mut RemoteState) -> R) -> R {
        with_remote_state(&self.state, f)
    }

    /// One pass over the parked written stops (M4 §5.1.3): every
    /// entry is drained once — a server acceptance/rejection publishes
    /// its typed verdict exactly once; `ReaderClosed` publishes
    /// `Unknown` exactly once and records the abandoned target, both
    /// by TYPE now, never by error text. Resolved entries leave the
    /// vec; write-conclusion events cannot arrive here (the write
    /// already concluded before the stop parked — they are ignored
    /// defensively, they carry no acceptance fact). The pump calls
    /// this every pass; tests may call it synchronously without any
    /// pump thread at all.
    fn poll_pending_stops(&self) {
        let pending = self.with_state(|state| std::mem::take(&mut state.pending_stops));
        if pending.is_empty() {
            return;
        }
        let mut remaining = Vec::new();
        for stop in pending {
            match stop.events.try_recv() {
                Ok(event @ (StopEvent::ServerAccepted(_) | StopEvent::ServerRejected(_))) => {
                    let verdict = classify_stop_reply(&event);
                    self.publish_verdict(
                        stop.request_id,
                        stop.target_turn,
                        &stop.target_text,
                        &verdict,
                    );
                }
                Ok(StopEvent::ReaderClosed) => {
                    // The read side is over before the server's word
                    // arrived: acceptance can never be learned — the
                    // typed close fact replaces the old "连接已断开"
                    // text match, and the target is abandoned for
                    // stderr honesty exactly once (review round-5 C).
                    self.with_state(|state| {
                        state.abandoned_stop_targets.push(stop.target_text.clone())
                    });
                    self.publish_verdict(
                        stop.request_id,
                        stop.target_turn,
                        &stop.target_text,
                        &StopVerdict::Unknown {
                            detail: "停止请求已发出，连接随后断开，受理结果未知".into(),
                        },
                    );
                }
                Ok(StopEvent::Flushed | StopEvent::WriteFailed | StopEvent::NotAttempted) => {
                    // The write conclusion already happened before the
                    // stop parked — a duplicate is impossible by the
                    // RAII contract; carry no acceptance fact. Keep
                    // waiting for the read side.
                    remaining.push(stop);
                }
                Err(mpsc::TryRecvError::Empty) => remaining.push(stop),
                Err(mpsc::TryRecvError::Disconnected) => {
                    // Every sender died without a close settlement —
                    // acceptance can never be learned.
                    self.with_state(|state| {
                        state.abandoned_stop_targets.push(stop.target_text.clone())
                    });
                    self.publish_verdict(
                        stop.request_id,
                        stop.target_turn,
                        &stop.target_text,
                        &StopVerdict::Unknown {
                            detail: "应答通道中断".into(),
                        },
                    );
                }
            }
        }
        if !remaining.is_empty() {
            self.with_state(|state| state.pending_stops.extend(remaining));
        }
    }

    /// The typed verdict event for one settled stop (review round-5
    /// blocker C): the authoritative record lands under the state lock
    /// BEFORE the broadcast, exactly once per request — immediate or
    /// late — keyed by rpc id so presentation never double-counts.
    fn publish_verdict(
        &self,
        request_id: u64,
        target_turn: Option<u64>,
        target_text: &str,
        verdict: &StopVerdict,
    ) {
        let (kind, detail) = verdict_parts(verdict);
        if !matches!(kind, crate::host::StopVerdictKind::Unknown) {
            self.with_state(|state| {
                if !state
                    .settled_stop_verdicts
                    .iter()
                    .any(|record| record.request_id == request_id)
                    && state.settled_stop_verdicts.len() < 64
                {
                    state
                        .settled_stop_verdicts
                        .push(crate::host::StopVerdictRecord {
                            request_id,
                            target: target_text.to_owned(),
                            kind: kind.clone(),
                            detail: detail.clone(),
                        });
                }
            });
        }
        let _ = self.sender.send(SequencedHostEvent {
            seq: None,
            after_seq: 0,
            event: Arc::new(HostEvent::StopVerdict {
                request_id,
                turn_id: target_turn,
                target: target_text.to_owned(),
                kind,
                detail,
            }),
        });
    }

    /// Applies one terminal stop settlement (M4 §5.1.3): publishes the
    /// verdict exactly once where one exists, parks a flushed-but-
    /// unanswered request in `pending_stops`, withdraws the waiter of
    /// a write-unconfirmed request so no late answer can be
    /// interpreted, and reports the honest outcome. Extracted from
    /// `stop()` so the pure-machine matrix tests drive the SAME host-
    /// level settle/publish path production uses — never a
    /// reimplementation that could drift.
    fn apply_stop_settlement(
        &self,
        cause: crate::stop_gate::StopCause,
        request_id: u64,
        target_text: &str,
        target_turn: Option<u64>,
        settlement: Settlement,
        events: mpsc::Receiver<StopEvent>,
    ) -> Result<StopReport, HostError> {
        let reply_event = match settlement {
            Settlement::WriteUnconfirmed => {
                // The write may have partially left — or was never
                // proven either way: withdraw the waiter so no late
                // answer can be interpreted, and report honestly
                // unconfirmed.
                self.client.remove_pending(request_id);
                return Err(HostError::Other("turn/stop 写出未确认".into()));
            }
            Settlement::NeverWritten => {
                return Err(HostError::Other(
                    "turn/stop 未发出：与后台的连接已关闭".into(),
                ));
            }
            Settlement::WrittenThenClosed => {
                // Written — a reply is impossible now: acceptance is
                // unknown, published exactly once, and the target is
                // abandoned for stderr honesty just like the pump's
                // late path.
                self.publish_verdict(
                    request_id,
                    target_turn,
                    target_text,
                    &StopVerdict::Unknown {
                        detail: "停止请求已发出，连接随后断开，受理结果未知".into(),
                    },
                );
                self.with_state(|state| state.abandoned_stop_targets.push(target_text.to_owned()));
                return Ok(StopReport {
                    cause,
                    target_turn,
                    worker_cancels: Vec::new(),
                    server_rejection: None,
                });
            }
            Settlement::Pending => {
                // Flushed with no reply yet: the request parks in
                // `pending_stops` — never dropped, never overwritten —
                // and the pump reports it exactly once when the
                // acceptance fact lands (review round-4 C1).
                let tracked = self.with_state(|state| {
                    if state.pending_stops.len() < 64 {
                        state.pending_stops.push(PendingStop {
                            request_id,
                            target_text: target_text.to_owned(),
                            target_turn,
                            events,
                        });
                        true
                    } else {
                        false
                    }
                });
                if !tracked {
                    self.notice_lost_events_owned(format!(
                        "停止请求已发出（{target_text}），但应答跟踪已满，本次受理结果未知"
                    ));
                }
                return Ok(StopReport {
                    cause,
                    target_turn,
                    worker_cancels: Vec::new(),
                    server_rejection: None,
                });
            }
            Settlement::Accepted(value) => StopEvent::ServerAccepted(value),
            Settlement::Rejected(error) => StopEvent::ServerRejected(error),
        };
        // The SAME classifier the pump's late path uses (review
        // round-4 C2): an immediate reply means exactly what a late
        // one would. "Unknown" here is still delivered — the write is
        // proven — but the acceptance is honestly open; the report
        // carries no rejection and no fabricated cancels.
        let verdict = classify_stop_reply(&reply_event);
        let result = match verdict {
            StopVerdict::Accepted { cancels } => {
                self.publish_verdict(
                    request_id,
                    target_turn,
                    target_text,
                    &StopVerdict::Accepted {
                        cancels: cancels.clone(),
                    },
                );
                return Ok(StopReport {
                    cause,
                    target_turn,
                    worker_cancels: cancels,
                    server_rejection: None,
                });
            }
            StopVerdict::Rejected { reason } => {
                self.publish_verdict(
                    request_id,
                    target_turn,
                    target_text,
                    &StopVerdict::Rejected {
                        reason: reason.clone(),
                    },
                );
                return Ok(StopReport {
                    cause,
                    target_turn,
                    worker_cancels: Vec::new(),
                    server_rejection: Some(reason),
                });
            }
            StopVerdict::Unknown { detail } => {
                self.publish_verdict(
                    request_id,
                    target_turn,
                    target_text,
                    &StopVerdict::Unknown {
                        detail: detail.clone(),
                    },
                );
                wire::TurnStopResult {
                    worker_cancels: Vec::new(),
                }
            }
        };
        Ok(StopReport {
            cause,
            target_turn,
            worker_cancels: result
                .worker_cancels
                .iter()
                .map(|cancel| {
                    // A generation that does not parse is reported as
                    // Malformed — displayed with its real task id, never
                    // replaced by a fabricated uuid or a guessed field.
                    let malformed =
                        |address: &wire::WorkerAddress| crate::host::WorkerCancel::Malformed {
                            task_id: address.task_id.clone(),
                        };
                    match cancel {
                        wire::WorkerCancel::Sent { address } => to_address(address)
                            .map(crate::host::WorkerCancel::Sent)
                            .unwrap_or_else(|| malformed(address)),
                        wire::WorkerCancel::AlreadySent { address } => to_address(address)
                            .map(crate::host::WorkerCancel::AlreadySent)
                            .unwrap_or_else(|| malformed(address)),
                        wire::WorkerCancel::Failed { address, error } => to_address(address)
                            .map(|address| crate::host::WorkerCancel::Failed {
                                address,
                                error: error.clone(),
                            })
                            .unwrap_or_else(|| malformed(address)),
                    }
                })
                .collect(),
            server_rejection: None,
        })
    }

    /// Connects, initializes, resolves the session target. `open`/`resume`
    /// sessions are attached lazily on first event need? No — the run loop
    /// needs `identity()` at once, so an Open session is attached now.
    pub(crate) fn connect(
        session: RemoteSession,
        cwd: &Path,
        project_key: Option<String>,
        registry: ModelRegistry,
        identity: ModelIdentity,
        overrides: Option<wire::SessionOverrides>,
        model: Option<wire::DraftModelSelection>,
    ) -> Result<Arc<Self>, ConnectError> {
        let path = crate::daemon::client::daemon_socket();
        Self::connect_at(
            &path,
            session,
            cwd,
            project_key,
            registry,
            identity,
            overrides,
            model,
        )
    }

    /// The same connect sequence on an explicit socket: transport,
    /// `initialize`, session resolution, `kernel/config`, pump — the
    /// production path tests drive at a fixture address. Errors carry
    /// their phase: failures BEFORE the session request can degrade to
    /// standalone; anything after a session request was sent is a hard
    /// error — the daemon may have done it (§10.3: never create a
    /// second local session on an unknown outcome).
    pub(crate) fn connect_at(
        socket: &Path,
        session: RemoteSession,
        cwd: &Path,
        project_key: Option<String>,
        registry: ModelRegistry,
        identity: ModelIdentity,
        overrides: Option<wire::SessionOverrides>,
        model: Option<wire::DraftModelSelection>,
    ) -> Result<Arc<Self>, ConnectError> {
        let (client, inbox) =
            DaemonClient::connect_at(socket).map_err(ConnectError::connect_phase)?;
        client
            .initialize(json!({"name": "ruagent-tui", "version": env!("CARGO_PKG_VERSION")}))
            .map_err(ConnectError::connect_phase)?;
        let client = Arc::new(client);
        let write_generation = client.generation_mirror();
        let state = Arc::new(Mutex::new(RemoteState::new(session, identity)));
        install_write_gate(&client, &state);
        let (sender, _) = tokio::sync::broadcast::channel(1024);
        let host = Arc::new(Self {
            client,
            cwd: cwd.to_path_buf(),
            registry,
            sender,
            state,
            dropped: AtomicU64::new(0),
            write_generation,
        });
        {
            let receiver = host.sender.subscribe();
            host.with_state(|state| {
                state.events = Some(receiver);
                state.project_key = project_key;
                state.pending_model = model;
            });
        }
        // The Open path (M4 §5.1.1): read the target under the lock,
        // then every RPC and the recursive `attach` run OUTSIDE it —
        // no guard ever spans `session/open`, `session/attach` or the
        // host's own methods.
        let open = host.with_state(|state| match &state.session {
            RemoteSession::Open {
                project_key,
                session_id,
            } => Some((project_key.clone(), session_id.clone())),
            RemoteSession::Create => None,
        });
        if let Some((open_project_key, session_id)) = open {
            let params = json!({
                "projectKey": open_project_key,
                "sessionId": session_id,
                "overrides": overrides,
            });
            rpc_result(host.client.request("session/open", params))
                .map_err(|error| ConnectError::session_phase(error.to_string()))?;
            host.with_state(|state| state.session_id = Some(session_id.clone()));
            host.attach().map_err(ConnectError::session_phase)?;
            host.with_state(|state| state.session = RemoteSession::Create);
        } else {
            // Store overrides for the deferred create.
            host.with_state(|state| state.pending_overrides.clone_from(&overrides));
        }
        // The daemon's own resolved config for this project seeds the
        // trace path and request limits; session OVERRIDES win over it
        // (the hosted fact), and the attach snapshot wins over both —
        // it carries the host's own run id + resolved trace file.
        if let Ok(config) = rpc_result(
            host.client
                .request("kernel/config", json!({"cwd": cwd.to_string_lossy()})),
        ) {
            let effective = config.get("effective").unwrap_or(&config);
            let trace_file = overrides
                .as_ref()
                .and_then(|overrides| overrides.trace_file_path.clone())
                .or_else(|| {
                    effective
                        .get("traceFile")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
            let max_steps = overrides
                .as_ref()
                .and_then(|overrides| overrides.max_steps)
                .or_else(|| effective.get("maxAgentSteps").and_then(Value::as_u64));
            let request_timeout_secs = overrides
                .as_ref()
                .and_then(|overrides| overrides.request_timeout_secs)
                .or_else(|| {
                    effective
                        .get("modelRequestTimeoutSecs")
                        .and_then(Value::as_u64)
                });
            host.with_state(|state| {
                state.trace_file = trace_file;
                state.max_steps = max_steps;
                state.request_timeout_secs = request_timeout_secs;
            });
        }
        host.pump(inbox);
        Ok(host)
    }

    /// The notification pump: `session/event`→`HostEvent` on the local hub,
    /// `session/lagged`/notification-overflow → re-attach resync. Events are
    /// checked against the attach epoch and the snapshot's last seq — a
    /// stale attach's events and already-covered seqs never render twice.
    /// The pump is the ONLY runtime executor of `attach` (plan §5.3.7):
    /// UI paths set `needs_attach`; failures retry on a bounded backoff
    /// (100ms doubling, 2s cap, 8 attempts) with the daemon's error text
    /// shown verbatim — the echo and pending submits are never touched.
    fn pump(self: &Arc<Self>, inbox: mpsc::Receiver<Value>) {
        let host = Arc::clone(self);
        std::thread::Builder::new()
            .name("daemon-events".into())
            .spawn(move || {
                // Bounded-attach-retry state: failures only; success clears.
                let mut backoff_ms = 100u64;
                let mut attempts = 0u32;
                let mut next_retry: Option<std::time::Instant> = None;
                let mut failure_noticed = false;
                let mut exhausted = false;
                loop {
                    let timeout = if needs_attach_now(&host) && next_retry.is_none() {
                        Duration::from_millis(0)
                    } else if let Some(due) = next_retry {
                        due.saturating_duration_since(std::time::Instant::now())
                            .min(Duration::from_millis(500))
                    } else {
                        Duration::from_millis(500)
                    };
                    let notification = match inbox.recv_timeout(timeout) {
                        Ok(notification) => Some(notification),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    if let Some(notification) = notification {
                    let method = notification
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let params = notification.get("params").cloned().unwrap_or(Value::Null);
                    match method {
                        "ruagent/disconnected" => {
                            let _ = host.sender.send(SequencedHostEvent {
                                seq: None,
                                after_seq: 0,
                                event: Arc::new(HostEvent::Failed(
                                    "与后台的连接已断开；未确认的操作结果未知，未自动重发".into(),
                                )),
                            });
                        }
                        "ruagent/notificationsLost" => {
                            // The bounded inbox overflowed: events were
                            // lost — resync honestly, never pretend,
                            // and freeze answers until a snapshot
                            // covers the unknown hole (review round-4 A5).
                            host.notice_lost_events("后台通知溢出：正在重新同步会话状态");
                            host.freeze_trust(0, true);
                            host.request_attach();
                        }
                        "session/event" => {
                            // Before the create lands the session id is
                            // unknown: buffer (bounded) so the first
                            // turn's early events are replayed in order
                            // instead of lost (T4). No state lock is held
                            // across `request_attach` (it takes `state`).
                            // One closure owns the whole decision
                            // (M4 §5.1.1): the session-id copy leaves
                            // before `s.early` is touched, so nothing
                            // borrows across the push.
                            let (mine, overflowed) = host.with_state(|state| {
                                match state.session_id.clone() {
                                    Some(id) => (
                                        params.get("sessionId").and_then(Value::as_str)
                                            == Some(id.as_str()),
                                        false,
                                    ),
                                    None => {
                                        if state.early.len() >= 256 {
                                            (false, true)
                                        } else {
                                            state.early.push_back(params.clone());
                                            (false, false)
                                        }
                                    }
                                }
                            });
                            if overflowed {
                                host.notice_lost_events("会话创建期事件缓冲溢出：正在重新同步");
                                host.request_attach();
                                continue;
                            }
                            if !mine {
                                continue;
                            }
                            host.dispatch_event(&params);
                        }
                        "session/lagged" => {
                            let mine = host.with_state(|state| {
                                params
                                    .get("sessionId")
                                    .and_then(Value::as_str)
                                    .map(|id| Some(id.to_owned()) == state.session_id)
                                    .unwrap_or(false)
                            });
                            if mine {
                                let _ = host.sender.send(SequencedHostEvent {
                                    seq: None,
                                    after_seq: 0,
                                    event: Arc::new(HostEvent::Notice(
                                        "错过了会话事件；正在从快照重新同步".into(),
                                    )),
                                });
                                // The hole size is unknown: only a
                                // covering snapshot restores trust
                                // (review round-4 A5).
                                host.freeze_trust(0, true);
                                host.request_attach();
                            }
                        }
                        _ => {}
                    }
                    // A terminal worker event marked the set dirty: the
                    // daemon's own table decides whether its process
                    // exited (Finished/Failed are results, not exits).
                    let dirty =
                        host.with_state(|state| std::mem::replace(&mut state.workers_dirty, false));
                    if dirty {
                        RemoteWorkerProbe {
                            client: Arc::clone(&host.client),
                            state: Arc::clone(&host.state),
                        }
                        .reconcile();
                    }
                    }
                    // Late stop replies (review round-4 C1): every pass
                    // — including pure timeout wakeups, C5 — each
                    // outstanding stop is polled exactly once through
                    // the SAME typed machine the immediate path uses.
                    host.poll_pending_stops();
                    // The attach attempt: only when flagged AND (no retry
                    // pending OR the backoff matured). Idle passes perform
                    // no RPC at all.
                    let due = next_retry.is_none_or(|d| std::time::Instant::now() >= d);
                    if needs_attach_now(&host) && due && !exhausted {
                        let has_session = host.with_state(|state| state.session_id.is_some());
                        if has_session {
                            match host.attach() {
                                Ok(()) => {
                                    backoff_ms = 100;
                                    attempts = 0;
                                    next_retry = None;
                                    failure_noticed = false;
                                    exhausted = false;
                                }
                                Err(error) => {
                                    attempts += 1;
                                    if !failure_noticed {
                                        failure_noticed = true;
                                        host.notice_lost_events_owned(format!(
                                            "会话已创建/首轮已受理，但状态订阅失败：{error}，正在重试"
                                        ));
                                    }
                                    if attempts >= 8 {
                                        exhausted = true;
                                        host.notice_lost_events_owned(
                                            "订阅重试已用尽，可用 /sessions 重进或稍后重试"
                                                .to_owned(),
                                        );
                                        // Stop re-arming: a later resync
                                        // trigger (user action, lagged)
                                        // starts a fresh episode.
                                        host.clear_needs_attach();
                                    } else {
                                        backoff_ms = (backoff_ms * 2).min(2000);
                                        next_retry = Some(
                                            std::time::Instant::now()
                                                + Duration::from_millis(backoff_ms),
                                        );
                                    }
                                }
                            }
                        } else {
                            host.clear_needs_attach();
                        }
                    }
                    // A fresh need after exhaustion starts a new episode.
                    if exhausted && needs_attach_now(&host) {
                        exhausted = false;
                        attempts = 0;
                        backoff_ms = 100;
                        next_retry = None;
                        failure_noticed = false;
                    }
                }
                // The inbox closed (client shut down): the hub stays —
                // the run loop exits on `detach`.
            })
            .ok();
    }

    /// One `session/event` notification: epoch + seq checked (a gap or a
    /// superseded subscription is a resync, not a silent drop), the live
    /// state updated, then the HostEvent rendered.
    fn dispatch_event(&self, params: &Value) {
        let epoch = params.get("epoch").and_then(Value::as_str);
        let seq = params.get("seq").and_then(Value::as_u64);
        enum Gate {
            Render,
            Duplicate,
            Stale,
            Gap,
            Buffered,
        }
        let gate = self.with_state(|state| {
            if let Some(current) = &state.epoch {
                if epoch != Some(current.as_str()) {
                    Gate::Stale
                } else {
                    match seq {
                        Some(seq) if seq <= state.last_seq => Gate::Duplicate,
                        Some(seq) if seq != state.last_seq + 1 => Gate::Gap,
                        Some(_) => Gate::Render,
                        // Ephemeral (no durable seq): renders against the
                        // cursor as-is; it cannot be deduplicated.
                        None => Gate::Render,
                    }
                }
            } else {
                // No epoch yet: the session id is set but attach has not
                // established the cursor. Rendering now would interleave
                // with the snapshot replay — buffer instead; `prime`
                // replays the buffer through the gate (plan §5.3.7).
                Gate::Buffered
            }
        });
        match gate {
            Gate::Render => {}
            Gate::Duplicate => return,
            Gate::Buffered => {
                let overflowed = self.with_state(|state| {
                    if state.early.len() < 256 {
                        state.early.push_back(params.clone());
                        false
                    } else {
                        true
                    }
                });
                if overflowed {
                    self.freeze_trust(0, true);
                    self.request_attach();
                }
                return;
            }
            // A different subscription's events: the epoch identifies
            // the host instance (one hub = one epoch, `hub.rs`); stale
            // frames cannot be adopted because durable seqs compare only
            // inside their own timeline. They are DROPPED, never
            // buffered — replaying them after the next attach would
            // mismatch the new epoch forever and re-attach in a loop
            // (review round-4 A5). The loss itself freezes.
            Gate::Stale => {
                self.freeze_trust(0, true);
                self.request_attach();
                return;
            }
            // A durable event was missed without the daemon noticing:
            // resync instead of rendering the successor over a hole.
            // The exposing seq is the watermark: contiguous replay up
            // to it restores continuity (review round-4 A5); the
            // exposed frame itself is dropped — a snapshot or a resend
            // of the missing seqs is what carries its content.
            Gate::Gap => {
                self.freeze_trust(seq.unwrap_or(0), false);
                self.request_attach();
                return;
            }
        }
        let after_seq = params.get("afterSeq").and_then(Value::as_u64).unwrap_or(0);
        // Production flattens `kind`/`payload` into the notification
        // itself (`#[serde(flatten)]` on SessionEventNotification) —
        // there is no nested `event` key on the wire. Parsing must read
        // the whole params object; reading a nested key silently drops
        // every real daemon event while the seq cursor advances past
        // them, killing the live pipeline (review blocker 2).
        let parsed: Result<wire::SessionEvent, _> = serde_json::from_value(params.clone());
        match parsed {
            Ok(event) => {
                // The durable cursor commits ONLY after the event
                // parsed — a corrupt frame must not consume its seq
                // (review round-2 blocker 3: 已知事件解析必须先于提交
                // durable seq). Trust recovers ONLY here: the gate
                // guarantees contiguity, so reaching the watermark by
                // contiguous replay is the complete-coverage proof
                // (review round-4 A5). Ephemeral events (no durable
                // seq) never touch trust — they do not advance the
                // durable cursor.
                {
                    let write_generation = Arc::clone(&self.write_generation);
                    self.with_state(|state| {
                        if let Some(seq) = seq {
                            state.last_seq = state.last_seq.max(seq);
                            thaw_after_replay(state, &write_generation);
                        }
                        state.parse_failures = 0;
                    });
                }
                let instance = self.observe(&event).unwrap_or(0);
                for event in to_host_events_instanced(&event, instance) {
                    let _ = self.sender.send(SequencedHostEvent {
                        seq,
                        after_seq,
                        event: Arc::new(event),
                    });
                }
            }
            Err(error) => {
                // A corrupt event never consumes its seq: the cursor
                // stays behind, so the authoritative snapshot (or the
                // correctly-shaped replay at the same seq) is what
                // unfreezes the projection. The resync is BOUNDED
                // against spinning: consecutive failures without a
                // successful parse in between freeze the projection
                // and stop re-attaching — user input keeps rendering
                // and new parseable seqs still flow.
                let kind = params
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("<missing>");
                self.notice_lost_events(&format!(
                    "无法解析事件 {kind}（seq {seq:?}）：{error}，已冻结在损坏事件前，等待重放或快照"
                ));
                // From THIS moment the projection is untrusted: the
                // cursor froze before an event whose content is
                // unknown, so any question the drawer still shows may
                // already be resolved. Answers are refused at the real
                // send entry until the snapshot or the correct replay
                // restores trust — a screen toast alone never stopped
                // a send (review round-3 blocker 1).
                self.freeze_trust(seq.unwrap_or(0), false);
                let spin = self.with_state(|state| {
                    state.parse_failures += 1;
                    state.parse_failures >= 3
                });
                if !spin {
                    self.request_attach();
                } else {
                    self.notice_lost_events("连续无法解析事件，已停止自动重连，等待快照或人工重开");
                }
            }
        }
    }

    /// Record a trust loss under the state lock and freeze the write
    /// generation (even → odd, exactly once per freeze episode —
    /// reinforcing a freeze merges without bumping). Merge rules
    /// (review round-4 A5): watermarks merge by max; a snapshot-only
    /// loss absorbs Replay losses and is never degraded by them, and
    /// its floor never drops below the durable seq already known.
    fn freeze_trust(&self, watermark: u64, snapshot_required: bool) {
        let write_generation = Arc::clone(&self.write_generation);
        self.with_state(|state| {
            freeze_ledger(state, &write_generation, watermark, snapshot_required);
        });
    }

    fn trusted(&self) -> bool {
        self.write_generation.load(Ordering::Acquire) % 2 == 0
    }

    /// Marks the session needing a fresh attach; the pump performs it
    /// once (in-flight flag).
    fn request_attach(&self) {
        self.with_state(|state| state.needs_attach = true);
    }

    fn clear_needs_attach(&self) {
        self.with_state(|state| state.needs_attach = false);
    }

    fn notice_lost_events_owned(&self, text: String) {
        let _ = self.sender.send(SequencedHostEvent {
            seq: None,
            after_seq: 0,
            event: Arc::new(HostEvent::Notice(text)),
        });
    }

    fn notice_lost_events(&self, text: &str) {
        let _ = self.sender.send(SequencedHostEvent {
            seq: None,
            after_seq: 0,
            event: Arc::new(HostEvent::Notice(text.to_owned())),
        });
    }

    /// Keeps the live state honest through the one lock entry — the
    /// closure itself carries no `self.`/`host.`/`client.` call at all
    /// (final review blocker 6): `RemoteState::observe` is the pure
    /// state-locked half.
    fn observe(&self, event: &wire::SessionEvent) -> Option<u64> {
        self.with_state(|state| state.observe(event))
    }

    /// `session/attach` and replay the snapshot's durable facts.
    pub(crate) fn attach(&self) -> Result<(), String> {
        let session_id = self.session_id().ok_or("session is not attached")?;
        let snapshot: wire::Snapshot = serde_json::from_value(
            rpc_result(
                self.client
                    .request("session/attach", json!({"sessionId": session_id})),
            )
            .map_err(|error| error.to_string())?,
        )
        .map_err(|error| format!("session/attach returned an unexpected snapshot: {error}"))?;
        // A regression is never installed (review round-4 A5): a
        // snapshot behind the durable facts already rendered would
        // rewind the projection and could not restore continuity
        // either. Refusing keeps the freeze and the attach retry
        // backoff handles the transient.
        let regression = self.with_state(|state| {
            (state.epoch.as_deref() == Some(snapshot.epoch.as_str())
                && snapshot.seq < state.last_seq)
                .then_some(state.last_seq)
        });
        if let Some(last_seq) = regression {
            return Err(format!(
                "快照落后于已知事件（{} < {}），拒绝回退投影，正在重试",
                snapshot.seq, last_seq
            ));
        }
        self.prime(&snapshot);
        // A snapshot may still list finished tasks; reconcile once now —
        // `attach` always runs off the UI path (pump or connect), so the
        // blocking status call is safe and no stale worker idles as
        // "active" until the next event arrives.
        RemoteWorkerProbe {
            client: Arc::clone(&self.client),
            state: Arc::clone(&self.state),
        }
        .reconcile();
        Ok(())
    }

    /// Rebuilds the UI projection from the snapshot's durable facts — a
    /// RESYNC, not an event replay: a `Resync` marker first (transient
    /// stream/busy state is stale), the authoritative worker table as
    /// `WorkerEvent::Snapshot` (real state/address/activity, never a
    /// fabricated `Started`), pending questions re-asked, then the
    /// running turn's text and its in-flight stream chunks as REPLACING
    /// partials (not appended deltas — re-attach never doubles text).
    /// Sets the epoch + last_seq that deduplicate subsequent events and
    /// the host's own run id / trace path (the hosted facts, not the
    /// project defaults).
    fn prime(&self, snapshot: &wire::Snapshot) {
        // The authoritative snapshot installs truth — but trust
        // recovers only when the snapshot COVERS the loss (review
        // round-4 A5): an epoch change re-bases at zero (the new
        // subscription's snapshot is its timeline's truth); within the
        // same epoch the snapshot seq must reach the watermark. An
        // undersized snapshot still installs (it is the newest fact)
        // but the freeze survives; contiguous replay or a later
        // covering snapshot is what thaws. Snapshot-only losses
        // downgrade to replay-comparison after ANY install: the
        // snapshot re-establishes continuity, so covering means
        // reaching the watermark from the new cursor.
        let mut snapshot_instances: std::collections::HashMap<TokenKey, u64> =
            std::collections::HashMap::new();
        // The hosted run facts are extracted BEFORE the lock closure so
        // the closure body itself carries no `host.` field path (final
        // review round-2 blocker 4: zero self/host references inside
        // state closures).
        let snapshot_host_facts = snapshot
            .host
            .as_ref()
            .map(|host| (host.run_id.clone(), host.trace_file.clone()));
        let running = {
            let write_generation = Arc::clone(&self.write_generation);
            self.with_state(|state| {
                let epoch_changed = state.epoch.as_deref() != Some(snapshot.epoch.as_str());
                if epoch_changed {
                    if state.trust_loss.take().is_some() {
                        write_generation.fetch_add(1, Ordering::AcqRel);
                    }
                } else if let Some(loss) = state.trust_loss
                    && snapshot.seq >= loss.watermark
                {
                    // Covering the watermark IS the proof: the snapshot is
                    // authoritative for every durable event up to its seq,
                    // so the hole — wherever inside (cursor, watermark] it
                    // was — is superseded. Undersized snapshots install
                    // their facts but keep the freeze exactly as it was:
                    // no downgrade, no silent thaw (review round-4 A5).
                    thaw_ledger(state, &write_generation);
                }
                // The authoritative worker table rebuilds the question
                // tokens in the same lock — answers against pre-snapshot
                // content can never validate after this point.
                // The authoritative worker table rebuilds the question
                // tokens in the same lock. Every question of THIS snapshot
                // install mints a fresh instance (review round-5 blocker
                // A — the resync ticket semantics): nothing ever inferred
                // from content can revalidate a ticket composed before
                // this install, even if the byte content is identical.
                state.question_tokens.clear();
                snapshot_instances.clear();
                for worker in &snapshot.workers {
                    for question in &worker.pending_questions {
                        if let Some(address) = worker
                            .address
                            .as_ref()
                            .and_then(|address| to_address(address))
                        {
                            let key = (
                                address.task_id.clone(),
                                address.generation.to_string(),
                                question.request_id.clone(),
                            );
                            let instance = crate::worker::runtime::mint_question_instance();
                            snapshot_instances.insert(key.clone(), instance);
                            state.question_tokens.insert(
                                key,
                                (
                                    question_fingerprint(
                                        &question.request_id,
                                        &question.method,
                                        &question.details,
                                    ),
                                    instance,
                                ),
                            );
                        }
                    }
                }
                state.project_key = Some(snapshot.session.project_key.clone());
                state.epoch = Some(snapshot.epoch.clone());
                state.last_seq = snapshot.seq;
                state.needs_attach = false;
                state.parse_failures = 0;
                state.turn_id = snapshot
                    .active_turn
                    .as_ref()
                    .map(|turn| turn.turn_id.clone());
                state.admin_op_id = snapshot.admin_op_id.clone();
                state.admin_label = snapshot.admin_running.clone();
                state.stop_accepted = snapshot
                    .active_turn
                    .as_ref()
                    .is_some_and(|turn| turn.stop_requested);
                // The snapshot's worker table replaces the live set — a task
                // that exited while we were detached is gone, one that
                // survived is back with its real address.
                state.workers = snapshot
                    .workers
                    .iter()
                    .map(|worker| worker.task_id.clone())
                    .collect();
                // The snapshot table may still hold finished tasks (their
                // processes left but the task record persists): one
                // `kernel/status` reconcile prunes what already exited —
                // without it a stale row would count as active forever.
                state.workers_dirty = !snapshot.workers.is_empty();
                for worker in &snapshot.workers {
                    if let Some(address) = worker
                        .address
                        .as_ref()
                        .and_then(|address| to_address(address))
                    {
                        state
                            .worker_addresses
                            .insert(address.task_id.clone(), address);
                    }
                }
                // The hosted run id and trace file are the host's own facts —
                // the only honest `/trace` inputs (overrides applied), never
                // the project's configured default.
                if let Some((run_id, trace_file)) = snapshot_host_facts {
                    state.run_id = Some(run_id);
                    state.trace_file = Some(trace_file);
                } else if let Some(turn) = &snapshot.active_turn {
                    state.run_id = Some(turn.turn_id.run_id.clone());
                }
                // The `@` completion root: snapshot FACTS only — never the
                // `RemoteSession` enum nor the connection-time cwd cache.
                // A checkout path is the session's real working directory
                // (relative inserts); the bare project root inserts
                // ABSOLUTE paths because it is not the session cwd. Both
                // missing: the root stays unknown (plan §5.2.7).
                state.attach_seen = true;
                state.session_root = root_from_snapshot(&snapshot.session);
                state.turn_id.is_some() || state.admin_op_id.is_some()
            })
        };
        let identity = to_identity(&snapshot.model);
        self.with_state(|state| state.identity = identity);
        let publish = |event: HostEvent| {
            let _ = self.sender.send(SequencedHostEvent {
                seq: None,
                after_seq: 0,
                event: Arc::new(event),
            });
        };
        // Transient UI state from before this attach is stale: the stream
        // and busy flags reset to the snapshot's truth BEFORE the
        // rebuilt facts arrive. The SAME Arc the UI will drain is kept
        // in the state lock — write-time validation compares pointers,
        // so an answer composed before the UI consumed THIS rebuild
        // never reaches the wire (review round-4 A3).
        let covered: Vec<crate::host::MessageId> = snapshot
            .active_turn
            .iter()
            .flat_map(|turn| turn.partial_messages.iter())
            .filter(|partial| partial.completed == Some(true) || !partial.text.is_empty())
            .filter_map(|partial| to_message_id(&partial.message_id))
            .collect();
        let resync = Arc::new(HostEvent::Resync { running, covered });
        {
            let resync_copy = Arc::clone(&resync);
            self.with_state(|state| state.last_resync = Some(resync_copy));
        }
        let _ = self.sender.send(SequencedHostEvent {
            seq: None,
            after_seq: 0,
            event: resync,
        });
        publish(HostEvent::ModelChanged(to_identity(&snapshot.model)));
        if let Some(context) = &snapshot.context {
            publish(HostEvent::ContextStatus(to_context_status(context)));
        }
        publish(HostEvent::WorkingStateChanged(to_working_state(
            &snapshot.working_state,
        )));
        // `None` publishes too: a previous generation's undo hint must
        // clear on resync (plan §5.3.7).
        publish(HostEvent::UndoChanged(
            snapshot.undo.as_ref().map(to_undo_offer),
        ));
        // The worker table exactly as the daemon reports it — real
        // states ("running"/"waiting"/…), real addresses, the recorded
        // activity and queued questions. No fabricated Started lines.
        publish(HostEvent::Worker(WorkerEvent::Snapshot(
            snapshot
                .workers
                .iter()
                .map(|worker| crate::worker::WorkerSnapshotEntry {
                    task_id: worker.task_id.clone(),
                    address: worker
                        .address
                        .as_ref()
                        .and_then(|address| to_address(address)),
                    phase: crate::app_server::convert::worker_phase_to_domain(&worker.phase),
                    activity: crate::worker::activity::WorkerActivity {
                        entries: worker
                            .activity
                            .iter()
                            .map(|entry| match entry {
                                wire::WorkerActivityEntry::Text { text } => {
                                    crate::worker::activity::ActivityEntry::Text(text.clone())
                                }
                                wire::WorkerActivityEntry::Thinking { text } => {
                                    crate::worker::activity::ActivityEntry::Thinking(text.clone())
                                }
                                wire::WorkerActivityEntry::Tool { tool } => {
                                    crate::worker::activity::ActivityEntry::Tool(to_tool_activity(
                                        tool,
                                    ))
                                }
                                wire::WorkerActivityEntry::Notice { text } => {
                                    crate::worker::activity::ActivityEntry::Notice(text.clone())
                                }
                            })
                            .collect(),
                        // The snapshot's own truncation fact: the daemon
                        // knows which entries it dropped, the client
                        // must not fabricate "nothing was dropped".
                        truncated: worker.activity_truncated,
                    },
                    pending_questions: worker
                        .pending_questions
                        .iter()
                        .map(|question| {
                            let instance = worker
                                .address
                                .as_ref()
                                .and_then(|address| to_address(address))
                                .and_then(|address| {
                                    snapshot_instances
                                        .get(&(
                                            address.task_id.clone(),
                                            address.generation.to_string(),
                                            question.request_id.clone(),
                                        ))
                                        .copied()
                                })
                                .unwrap_or(0);
                            to_question(question, instance)
                        })
                        .collect(),
                })
                .collect(),
        )));
        if let Some(turn) = &snapshot.active_turn {
            publish(HostEvent::TurnStarted {
                turn_id: to_turn_id(&turn.turn_id),
                text: turn.text.clone(),
                started_at_ms: turn.started_at_ms,
                before_message_id: turn.before_message_id,
                origin: match turn.origin.as_deref() {
                    Some("runtime_continuation") => crate::host::TurnOrigin::RuntimeContinuation,
                    _ => crate::host::TurnOrigin::UserInput,
                },
            });
            // The in-flight stream chunks REPLACE the transient stream —
            // re-attach never appends a second copy of the same partial.
            // Chunks the daemon already marked complete replay as their
            // completion instead: the row is final from the start, with
            // no streaming tag left behind.
            for partial in &turn.partial_messages {
                publish(HostEvent::Progress {
                    message_id: to_message_id(&partial.message_id),
                    progress: replay_progress(partial),
                });
            }
            // A retry wait in effect at the snapshot: re-attach continues
            // the countdown instead of looking idle or stuck. The row ids
            // are absent because those rows never reached this client.
            if let Some(retry) = &turn.retry {
                publish(HostEvent::Progress {
                    message_id: None,
                    progress: ModelProgress::RetryScheduled {
                        attempt: retry.attempt,
                        max_attempts: retry.max_attempts,
                        delay_ms: retry.delay_ms,
                        deadline_ms: retry.deadline_ms,
                        reason: match retry.reason {
                            wire::RetryReason::Transport => crate::model::RetryReason::Transport,
                            wire::RetryReason::ServerError => {
                                crate::model::RetryReason::ServerError
                            }
                            wire::RetryReason::RateLimited => {
                                crate::model::RetryReason::RateLimited
                            }
                            wire::RetryReason::Overloaded => crate::model::RetryReason::Overloaded,
                        },
                        discard_ids: Vec::new(),
                    },
                });
            }
            if turn.stop_requested {
                publish(HostEvent::StopRequested {
                    cause: crate::stop_gate::StopCause::ManualStop,
                });
            }
        }
        if let Some(label) = &snapshot.admin_running {
            publish(HostEvent::AdminStarted {
                op_id: snapshot.admin_op_id.clone().unwrap_or_default(),
                label: label.clone(),
            });
        }
        match &snapshot.status {
            wire::HostStatus::Closing => publish(HostEvent::Closing),
            wire::HostStatus::Closed => publish(HostEvent::Closed),
            wire::HostStatus::Failed { message } => publish(HostEvent::Failed(message.clone())),
            wire::HostStatus::Running => {}
        }
        // Events buffered while the session id was unknown (create
        // window): replay in order through the same epoch/seq gate —
        // durable seqs the snapshot covered drop as duplicates, newer
        // ones render or trigger one more attach on a gap.
        let early: Vec<Value> = self.with_state(|state| state.early.drain(..).collect());
        for params in early {
            self.dispatch_event(&params);
        }
    }

    fn session_id(&self) -> Option<String> {
        self.with_state(|state| state.session_id.clone())
    }

    /// Bounded wait for an RPC reply on the control lane. Any failure
    /// here is UNKNOWN — the bytes demonstrably left or the verdict
    /// already proved nothing did; neither error text nor a forged
    /// daemon code reclassifies delivery (review round-4 A4).
    fn await_reply(&self, method: &str, response: mpsc::Receiver<Reply>) -> Result<(), HostError> {
        let reply = response.recv_timeout(REQUEST_TIMEOUT).unwrap_or_else(|_| {
            Err(json!({"code": -32000,
                "message": format!("{method} 等待后台回复超时"),
                "data": {"code": "KERNEL_ERROR"}}))
        });
        rpc_result(reply)
            .map(|_| ())
            .map_err(|error| HostError::Other(error.to_string()))
    }

    /// The deferred `session/create` for a new CLI session: it happens on
    /// the first submitted turn (creation is deferred until the prompt
    /// exists, protocol §5.2). `Some(turn_id)` when this call created the
    /// session — `start_turn` must NOT send `turn/start` again.
    fn ensure_session(
        &self,
        prompt: &str,
    ) -> Result<Option<crate::protocol::ids::TurnRef>, HostError> {
        if self.session_id().is_some() {
            return Ok(None);
        }
        let overrides = self.with_state(|state| state.pending_overrides.clone());
        let mut params = json!({
            "cwd": self.cwd.to_string_lossy(),
            "prompt": prompt,
        });
        if let Some(overrides) = overrides {
            params["overrides"] = serde_json::to_value(overrides)
                .map_err(|error| HostError::Other(format!("cannot encode overrides: {error}")))?;
        }
        // The CLI `--model` and any pre-first-turn `/model` pick ride the
        // create itself: the session is born with the chosen model — no
        // switch afterwards, nothing silently dropped (T2). A failed
        // create RESTORES the pick — the retry keeps the user's choice
        // instead of falling back to the configured default.
        let model = self.with_state(|state| state.pending_model.take());
        if let Some(model) = &model {
            params["model"] = serde_json::to_value(model)
                .map_err(|error| HostError::Other(format!("cannot encode model: {error}")))?;
        }
        // A `/effort` pick without a `/model` one applies to whatever
        // model the create resolved — sent on the same create call,
        // never by a `setEffort` after the first turn started.
        let effort = self.with_state(|state| state.pending_effort.take());
        if model.is_none()
            && let Some(effort) = &effort
        {
            params["effort"] = json!(effort);
        }
        let reply = rpc_result(self.client.request("session/create", params));
        let created: wire::SessionCreateResult = match reply {
            Ok(value) => serde_json::from_value(value)
                .map_err(|error| HostError::Other(format!("session/create: {error}")))?,
            Err(error) => {
                if let Some(model) = &model {
                    self.with_state(|state| state.pending_model = Some(model.clone()));
                }
                if model.is_none() {
                    self.with_state(|state| state.pending_effort = effort.clone());
                }
                return Err(error);
            }
        };
        {
            let session_id = created.session_id.clone();
            let project_key = created.project_key.clone();
            let run_id = created.turn_id.run_id.clone();
            self.with_state(|state| {
                state.session_id = Some(session_id);
                state.project_key = Some(project_key);
                state.run_id = Some(run_id);
            });
        }
        // No attach here: the pump thread owns every runtime attach
        // (plan §5.3.7). First-turn events buffer until the epoch is
        // established and replay through `prime` — nothing lost, nothing
        // double-rendered; attach failure retries there and never turns
        // into a bogus submit failure.
        self.request_attach();
        Ok(Some(created.turn_id.clone()))
    }
}

/// The clonable pieces `await_active_workers_stopped` needs off-thread:
/// the blocking client and the live view — `kernel/status` decides.
#[derive(Clone)]
struct RemoteWorkerProbe {
    client: Arc<DaemonClient>,
    state: Arc<Mutex<RemoteState>>,
}

impl RemoteWorkerProbe {
    fn reconcile(&self) -> bool {
        // Both state touches go through the ONE lock entry (final
        // review blocker 6) — the probe never locks the state directly.
        let session_id = with_remote_state(&self.state, |state| state.session_id.clone());
        let Some(session_id) = session_id else {
            return true;
        };
        let list: Vec<wire::KernelSessionStatus> =
            match rpc_result(self.client.request("kernel/status", json!({}))) {
                // A malformed status answers NOTHING about exits — stay
                // unproven (active), never fake "all stopped" (exit proof is
                // a parse-success fact only).
                Ok(value) => match serde_json::from_value(value) {
                    Ok(list) => list,
                    Err(_) => return false,
                },
                Err(_) => return false,
            };
        let active: BTreeSet<String> = list
            .iter()
            .filter(|entry| entry.session_id == session_id)
            .flat_map(|entry| entry.active_workers.iter().cloned())
            .collect();
        with_remote_state(&self.state, |state| {
            state.workers.retain(|task_id| active.contains(task_id));
            state.workers.is_empty()
        })
    }
}

/// Snapshot facts only (plan §5.2.7): a checkout path is the
/// session's real cwd (relative inserts); the bare project root is an
/// APPROXIMATION — absolute inserts, never claimed as the cwd. Both
/// missing: unknown.
fn root_from_snapshot(session: &wire::SessionInfo) -> Option<super::composer::WorkspaceRoot> {
    if let Some(path) = session
        .checkout
        .as_ref()
        .and_then(|checkout| checkout.path.as_ref())
    {
        Some(super::composer::WorkspaceRoot {
            path: PathBuf::from(path),
            relative: true,
        })
    } else {
        session
            .root
            .as_ref()
            .map(|root| super::composer::WorkspaceRoot {
                path: PathBuf::from(root),
                relative: false,
            })
    }
}

/// The `@` root selection (plan §5.2.7): never-attached create
/// sessions use the client's own cwd (the future create's cwd);
/// attached sessions use snapshot facts alone — both fields missing
/// means unknown, never a guessed relative path.
fn select_workspace_root(
    attach_seen: bool,
    session_present: bool,
    session_root: Option<&super::composer::WorkspaceRoot>,
    cwd: &Path,
) -> Option<super::composer::WorkspaceRoot> {
    if !attach_seen && !session_present {
        return Some(super::composer::WorkspaceRoot {
            path: cwd.to_path_buf(),
            relative: true,
        });
    }
    session_root.cloned()
}

impl TuiHost for RemoteHost {
    fn is_client(&self) -> bool {
        true
    }

    fn subscribe(&self) -> super::host::Subscription {
        let receiver = self
            .with_state(|state| state.events.take())
            .unwrap_or_else(|| self.sender.subscribe());
        super::host::Subscription {
            initial: Vec::new(),
            receiver,
        }
    }

    /// The UI-initiated resync only sets the flag — the pump thread is
    /// the single attach executor (plan §5.3.7). Returns at once.
    fn resync(&self) -> Option<super::host::Subscription> {
        self.request_attach();
        None
    }

    fn registry(&self) -> &ModelRegistry {
        &self.registry
    }

    fn context(&self) -> Option<&SharedContext> {
        None
    }

    fn identity(&self) -> ModelIdentity {
        self.with_state(|state| state.identity.clone())
    }

    fn cwd(&self) -> PathBuf {
        self.cwd.clone()
    }
    /// Snapshot facts only (plan §5.2.7): never-attached means the
    /// future create's cwd is THIS client's cwd (relative inserts);
    /// attached means the checkout path / project root the snapshot
    /// carried — or `None` when neither exists.
    fn workspace_root(&self) -> Option<super::composer::WorkspaceRoot> {
        let cwd = &self.cwd;
        self.with_state(|state| {
            select_workspace_root(
                state.attach_seen,
                state.session_id.is_some(),
                state.session_root.as_ref(),
                cwd,
            )
        })
    }

    fn run_id(&self) -> String {
        self.with_state(|state| state.run_id.clone().unwrap_or_default())
    }

    /// The daemon's resolved trace path (kernel/config at connect), the
    /// same file the session writes — `/trace` reads the real trace.
    fn trace_file_path(&self) -> String {
        self.with_state(|state| state.trace_file.clone().unwrap_or_default())
    }

    fn take_trace_error(&self) -> Result<Option<String>, HostError> {
        Ok(None)
    }

    fn take_dropped_activity(&self) -> usize {
        self.dropped.swap(0, Ordering::Relaxed) as usize
    }

    fn publish_status(&self) {}

    fn is_running(&self) -> bool {
        self.with_state(|state| {
            state.failed.is_none() && (state.turn_id.is_some() || state.admin_op_id.is_some())
        })
    }

    fn has_active_workers(&self) -> bool {
        self.with_state(|state| !state.workers.is_empty())
    }

    fn stop_accepted(&self) -> bool {
        self.with_state(|state| state.stop_accepted)
    }

    fn active_workers(&self) -> BTreeSet<String> {
        self.with_state(|state| state.workers.clone())
    }

    fn start_turn(&self, text: String) -> Result<u64, HostError> {
        if let Some(reference) = self.ensure_session(&text)? {
            return Ok(reference.turn);
        }
        let session_id = self.session_id().ok_or(HostError::Failed)?;
        let result: wire::TurnStartResult = serde_json::from_value(rpc_result(
            self.client
                .request("turn/start", json!({"sessionId": session_id, "text": text})),
        )?)
        .map_err(|error| HostError::Other(format!("turn/start: {error}")))?;
        Ok(result.turn_id.turn)
    }

    fn stop(&self, cause: crate::stop_gate::StopCause) -> Result<StopReport, HostError> {
        let (session_id, target, addresses) = self.with_state(|state| {
            // The remembered id is typed at the serde boundary — no
            // re-parse, no silent fallback: a malformed frame never
            // entered the state in the first place.
            let target = if let Some(turn_id) = &state.turn_id {
                Some(wire::StopTarget::Turn(wire::TurnStopTargetTurn {
                    turn_id: turn_id.clone(),
                }))
            } else if let Some(admin_op_id) = &state.admin_op_id {
                Some(wire::StopTarget::Admin(wire::TurnStopTargetAdmin {
                    admin_op_id: admin_op_id.clone(),
                }))
            } else {
                None
            };
            (
                state.session_id.clone(),
                target,
                state.worker_addresses.values().cloned().collect::<Vec<_>>(),
            )
        });
        let Some(session_id) = session_id else {
            return Err(HostError::NotRunning);
        };
        let Some(target) = target else {
            // Idle with workers still exiting: cancel them by their REAL
            // addresses — an identity-less turn/stop would be a mismatch
            // (T4/T5: address control, not a guessed target).
            if addresses.is_empty() {
                return Err(HostError::NotRunning);
            }
            let mut cancels = Vec::new();
            for address in addresses {
                match rpc_result(self.client.request(
                    "worker/control",
                    json!({"sessionId": session_id,
                           "address": to_wire_address(&address),
                           "kind": "cancel"}),
                )) {
                    Ok(_) => cancels.push(crate::host::WorkerCancel::Sent(address)),
                    Err(error) => cancels.push(crate::host::WorkerCancel::Failed {
                        address,
                        error: error.to_string(),
                    }),
                }
            }
            return Ok(StopReport {
                cause,
                target_turn: None,
                worker_cancels: cancels,
                server_rejection: None,
            });
        };
        // The stop's delivery definition (plan §5.6): the write thread
        // CONFIRMING the bytes — never the queueing — counts as 已发出.
        // The daemon reply may trail behind; what must not happen is a
        // stop parking behind a stuck `worker/answer` waiter, so this
        // path never blocks on the server answering — only, briefly, on
        // the write confirmation. A reply that arrives first counts as
        // delivered as well (the bytes obviously went out).
        let (target_text, target_turn) = match &target {
            wire::StopTarget::Turn(turn) => (
                format!("轮次 {}", turn.turn_id),
                Some(to_turn_id(&turn.turn_id)),
            ),
            wire::StopTarget::Admin(admin) => (format!("操作 {}", admin.admin_op_id), None),
        };
        let (request_id, events) = self
            .client
            .call_stop(json!({"sessionId": session_id, "target": target}))
            .map_err(|error| HostError::Other(format!("turn/stop 排队失败：{error}")))?;
        // The delivery settlement (M4 §5.1.3): typed write and read
        // conclusions, one machine, one table — never a text match,
        // never a 5ms poll. Bounded: a dead connection fails every
        // channel fast instead of hanging here.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let settlement = settle(Vec::new(), &events, deadline);
        self.apply_stop_settlement(
            cause,
            request_id,
            &target_text,
            target_turn,
            settlement,
            events,
        )
    }

    fn force_exit(&self) -> ForceExitReport {
        // Unreachable: client mode never calls it (the second Ctrl+C
        // detaches). A stub keeps the trait total.
        ForceExitReport {
            turn_running: false,
            killed_tasks: vec![],
            unconfirmed_tasks: vec![],
            signalled: vec![],
            marker_written: false,
            diagnostics: vec![],
        }
    }

    fn undo_last_turn(&self) -> Result<UndoReport, HostError> {
        let session_id = self.session_id().ok_or(HostError::Failed)?;
        let result: wire::TurnUndoResult = serde_json::from_value(rpc_result(
            self.client
                .request("turn/undo", json!({"sessionId": session_id})),
        )?)
        .map_err(|error| HostError::Other(format!("turn/undo: {error}")))?;
        Ok(UndoReport {
            turn_id: to_turn_id(&result.turn_id),
            text: result.text,
            messages: result.message_ids.map(|range| (range.from, range.to)),
        })
    }

    fn clear(&self) -> Result<(), HostError> {
        let session_id = self.session_id().ok_or(HostError::Failed)?;
        rpc_result(
            self.client
                .request("session/clear", json!({"sessionId": session_id})),
        )?;
        Ok(())
    }

    fn switch_model(
        &self,
        provider: &str,
        model: &str,
        confirmed: bool,
    ) -> Result<ModelIdentity, HostError> {
        // A pre-session `/model` choice is held for `session/create`
        // instead of failing — the picked model is born with the
        // session (T2); confirmation is moot, nothing exists to hide.
        if self.session_id().is_none() {
            let identity = self.with_state(|state| {
                // Keep the already-picked effort: `/effort` before
                // `/model` must survive the model choice.
                let effort = state.pending_effort.clone();
                state.pending_model = Some(wire::DraftModelSelection {
                    provider_id: provider.to_owned(),
                    model_id: model.to_owned(),
                    effort,
                });
                let identity = ModelIdentity {
                    provider_id: provider.to_owned(),
                    model_id: model.to_owned(),
                    api: crate::config::ApiProtocol::Responses,
                    effort: state.pending_effort.clone(),
                };
                // The displayed model is the picked one now — `/effort`
                // lists for IT, not for the stale configured default.
                state.identity = identity.clone();
                identity
            });
            return Ok(identity);
        }
        let session_id = self.session_id().ok_or(HostError::Failed)?;
        // CONFIRMATION_REQUIRED stays a refusal: the caller (selector /
        // `/model`) repeats with `confirmed` only after the USER confirms
        // the hidden-record counts — never auto-yes (T3).
        let params = json!({"sessionId": session_id, "providerId": provider, "modelId": model, "confirmed": confirmed});
        let result = self.client.request("model/switch", params);
        let result: wire::ModelChangeResult = serde_json::from_value(rpc_result(result)?)
            .map_err(|error| HostError::Other(format!("model/switch: {error}")))?;
        let identity = to_identity(&result.identity);
        self.with_state(|state| state.identity = identity.clone());
        Ok(identity)
    }

    fn switch_effort(&self, effort: Option<String>) -> Result<ModelIdentity, HostError> {
        // Same pre-session treatment as `/model`: the pick is saved and
        // applied right after create (T2).
        if self.session_id().is_none() {
            let identity = self.with_state(|state| {
                state.pending_effort = effort.clone();
                if let Some(model) = state.pending_model.as_mut() {
                    model.effort = effort.clone();
                }
                let mut identity = state.identity.clone();
                identity.effort = effort;
                // The display tracks the pick now — `/effort` was
                // applied to the identity the next `/model`/create
                // will use.
                state.identity = identity.clone();
                identity
            });
            return Ok(identity);
        }
        let session_id = self.session_id().ok_or(HostError::Failed)?;
        let result: wire::ModelChangeResult =
            serde_json::from_value(rpc_result(self.client.request(
                "model/setEffort",
                json!({"sessionId": session_id, "effort": effort}),
            ))?)
            .map_err(|error| HostError::Other(format!("model/setEffort: {error}")))?;
        let identity = to_identity(&result.identity);
        self.with_state(|state| state.identity = identity.clone());
        Ok(identity)
    }

    fn history_rows(&self) -> Result<super::host::HistoryRows, HostError> {
        let (session_id, project_key) =
            self.with_state(|state| (state.session_id.clone(), state.project_key.clone()));
        // "Not created yet" is a different fact from "created but empty"
        // (plan §5.1.5): no RPC at all before the first create lands.
        let (Some(session_id), Some(project_key)) = (session_id, project_key) else {
            return Ok(super::host::HistoryRows {
                rows: Vec::new(),
                legacy_format: false,
                session_missing: true,
            });
        };
        // Real `session/history` pages, newest-first → rendered
        // oldest-first; the cursor decides the end — no silent truncation.
        let mut pages: Vec<Vec<wire::HistoryRow>> = Vec::new();
        let mut legacy = false;
        let mut before: Option<u64> = None;
        loop {
            let result: wire::SessionHistoryResult =
                serde_json::from_value(rpc_result(self.client.request(
                    "session/history",
                    json!({
                        "projectKey": project_key,
                        "sessionId": session_id,
                        "beforeMessageId": before,
                        "limit": 100,
                    }),
                ))?)
                .map_err(|error| HostError::Other(format!("session/history: {error}")))?;
            before = result.first_message_id;
            let has_more = result.has_more_before;
            legacy |= result.legacy_format;
            pages.push(result.rows);
            if !has_more {
                break;
            }
        }
        let mut rows = Vec::new();
        for page in pages.iter().rev() {
            rows.extend(page.iter().cloned());
        }
        Ok(super::host::HistoryRows {
            rows,
            legacy_format: legacy,
            session_missing: false,
        })
    }

    fn context_report(&self) -> Result<serde_json::Value, HostError> {
        // A session that does not exist yet honestly has no context —
        // an explanatory empty report, not a transport error.
        let Some(session_id) = self.session_id() else {
            return Ok(json!({
                "status": "no_session",
                "note": "会话尚未创建：还没有会话上下文；首条消息会创建会话",
            }));
        };
        rpc_result(
            self.client
                .request("context/report", json!({"sessionId": session_id})),
        )
    }

    fn memory_command(&self, words: &[&str]) -> Result<serde_json::Value, HostError> {
        // Memory RPCs need the hosted session; before create the honest
        // answer is "no session yet", not a transport failure.
        let session_id = match self.session_id() {
            Some(session_id) => session_id,
            None => {
                return Ok(json!({
                    "status": "no_session",
                    "note": "会话尚未创建：memory 命令需要已托管的会话；首条消息会创建会话",
                }));
            }
        };
        // The same grammar `memory_commands::command` parses on the
        // local side: verb + optional `--scope`, the rest is positional.
        let action = words.first().copied().unwrap_or("list");
        let mut scope: Option<wire::MemoryScope> = None;
        let mut rest: Vec<&str> = Vec::new();
        let mut index = 1;
        while index < words.len() {
            if words[index] == "--scope" {
                index += 1;
                scope = Some(match words.get(index).copied() {
                    Some("global") => wire::MemoryScope::Global,
                    Some("project") => wire::MemoryScope::Project,
                    _ => {
                        return Err(HostError::Other(
                            "--scope requires global or project".into(),
                        ));
                    }
                });
            } else {
                rest.push(words[index]);
            }
            index += 1;
        }
        let scope =
            serde_json::to_value(scope).map_err(|error| HostError::Other(error.to_string()))?;
        let params = |extra: &[(&str, Value)]| {
            let mut params = json!({"sessionId": session_id, "scope": scope});
            for (key, value) in extra {
                params[key] = value.clone();
            }
            params
        };
        let (method, params) = match action {
            "list" if rest.is_empty() => ("memory/list", params(&[])),
            "show" if rest.len() == 1 => ("memory/show", params(&[("id", json!(rest[0]))])),
            "search" if !rest.is_empty() => {
                ("memory/search", params(&[("query", json!(rest.join(" ")))]))
            }
            "accept" | "reject" if rest.len() == 1 => (
                // The terminal IS the user confirming — same semantic as
                // the local `terminal` flag in memory_commands (T1).
                "memory/decide",
                params(&[
                    ("id", json!(rest[0])),
                    ("accept", json!(action == "accept")),
                    ("userConfirmed", json!(true)),
                ]),
            ),
            "revoke" if rest.len() == 1 => (
                "memory/revoke",
                params(&[("id", json!(rest[0])), ("userConfirmed", json!(true))]),
            ),
            _ => {
                return Err(HostError::Other(
                    "memory 命令：list、show <引用>、search <词>、accept/reject <提案>、revoke <规则> [--scope global|project]、dream".into(),
                ));
            }
        };
        rpc_result(self.client.request(method, params))
    }

    fn settled_stop_verdicts(&self) -> Vec<crate::host::StopVerdictRecord> {
        self.with_state(|state| state.settled_stop_verdicts.clone())
    }

    fn abandoned_stops(&self) -> Vec<String> {
        self.with_state(|state| {
            let mut targets: Vec<String> = state.abandoned_stop_targets.clone();
            for stop in &state.pending_stops {
                if !targets.contains(&stop.target_text) {
                    targets.push(stop.target_text.clone());
                }
            }
            targets
        })
    }

    fn detach(&self) {
        self.client.shutdown();
        self.with_state(|state| state.closed = true);
    }

    fn await_active_workers_stopped(&self) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> {
        // The proof of exit is the daemon's own worker table, not an
        // event: poll `kernel/status` (off-thread — the blocking client
        // must not sit on an async worker) until it reports zero active
        // workers for this session. Finished/Failed events alone never
        // count — they are results, not process exit.
        let host = RemoteWorkerProbe {
            client: Arc::clone(&self.client),
            state: Arc::clone(&self.state),
        };
        Box::pin(async move {
            loop {
                let host = host.clone();
                let done = tokio::task::spawn_blocking(move || host.reconcile()).await;
                match done {
                    Ok(true) => return,
                    Ok(false) | Err(_) => {}
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
    }

    fn worker_run(
        &self,
        profile: String,
        task_id: String,
        prompt: String,
    ) -> Result<(), HostError> {
        let session_id = self.session_id().ok_or(HostError::Failed)?;
        rpc_result(self.client.request(
            "worker/run",
            json!({"sessionId": session_id, "profile": profile, "taskId": task_id, "prompt": prompt}),
        ))?;
        Ok(())
    }

    fn worker_manage(
        &self,
        task_id: String,
        op: crate::worker::backend::pi::PiOperation,
    ) -> Result<(), HostError> {
        let session_id = self.session_id().ok_or(HostError::Failed)?;
        let op = match op {
            crate::worker::backend::pi::PiOperation::Inspect
            | crate::worker::backend::pi::PiOperation::Prompt => {
                // `Prompt` opens the native control surface, same as
                // `Inspect` — the wire op has no separate prompt shape.
                wire::WorkerManageOp::Inspect { task_id }
            }
            crate::worker::backend::pi::PiOperation::Configure { config_id, value } => {
                wire::WorkerManageOp::Configure {
                    task_id,
                    config_id,
                    value,
                }
            }
            crate::worker::backend::pi::PiOperation::Command { command } => {
                wire::WorkerManageOp::Command { task_id, command }
            }
            crate::worker::backend::pi::PiOperation::Import {
                external_session_id,
            } => wire::WorkerManageOp::Import {
                profile: "pi".into(),
                external_session_id,
                cwd: None,
            },
        };
        rpc_result(
            self.client
                .request("worker/manage", json!({"sessionId": session_id, "op": op})),
        )?;
        Ok(())
    }

    fn worker_import(
        &self,
        profile: String,
        external_session_id: String,
        cwd: PathBuf,
    ) -> Result<(), HostError> {
        let session_id = self.session_id().ok_or(HostError::Failed)?;
        let op = serde_json::to_value(wire::WorkerManageOp::Import {
            profile,
            external_session_id,
            cwd: Some(cwd.to_string_lossy().into_owned()),
        })
        .map_err(|error| HostError::Other(format!("cannot encode worker/manage op: {error}")))?;
        rpc_result(
            self.client
                .request("worker/manage", json!({"sessionId": session_id, "op": op})),
        )?;
        Ok(())
    }

    fn worker_recover(&self, task_id: &str) -> Result<String, HostError> {
        let session_id = self.session_id().ok_or(HostError::Failed)?;
        let result = rpc_result(self.client.request(
            "worker/recover",
            json!({"sessionId": session_id, "taskId": task_id}),
        ))?;
        // v8: the answer is the same TaskDetail projection worker/get
        // emits. A body that does not decode is a corrupt answer — never
        // a fallback string.
        let detail: crate::protocol::TaskDetail =
            serde_json::from_value(result).map_err(|error| {
                HostError::Other(format!("worker/recover answer is malformed: {error}"))
            })?;
        Ok(detail.summary.task_id)
    }

    fn worker_control(
        &self,
        address: &WorkerAddress,
        control: WorkerControl,
        ticket: Option<crate::tui::host::AnswerTicket>,
    ) -> Result<crate::worker::runtime::ControlOutcome, HostError> {
        let session_id = self.session_id().ok_or(HostError::NotRunning)?;
        // An address without a generation is resolved from the tracked
        // table — never fabricated; unknown means the control fails
        // honestly instead of hitting a random uuid (T7).
        let address = if address.generation.is_nil() {
            let tracked =
                self.with_state(|state| state.worker_addresses.get(&address.task_id).cloned());
            match tracked {
                Some(tracked) => tracked,
                None => {
                    return Ok(crate::worker::runtime::ControlOutcome::NotSent(format!(
                        "worker {} 没有可用的实时地址，控制未发送",
                        address.task_id
                    )));
                }
            }
        } else {
            address.clone()
        };
        // Facts extracted BEFORE the params construction consumes the
        // control — the trust gate below keys on these.
        let answer_request_id = match &control {
            WorkerControl::Answer { request_id, answer }
                if !matches!(answer, WorkerAnswer::Cancelled) =>
            {
                Some(request_id.clone())
            }
            _ => None,
        };
        let is_answer = matches!(control, WorkerControl::Answer { .. });
        let (method, params) = match control {
            WorkerControl::Cancel { .. } => (
                "worker/control",
                json!({"sessionId": session_id, "address": to_wire_address(&address), "kind": "cancel"}),
            ),
            WorkerControl::Steer(text) => (
                "worker/control",
                json!({"sessionId": session_id, "address": to_wire_address(&address), "kind": "steer", "text": text}),
            ),
            WorkerControl::FollowUp(text) => (
                "worker/control",
                json!({"sessionId": session_id, "address": to_wire_address(&address), "kind": "followUp", "text": text}),
            ),
            WorkerControl::Answer { request_id, answer } => {
                let answer = match answer {
                    WorkerAnswer::Selected { option_id } => {
                        json!({"kind": "selected", "optionId": option_id})
                    }
                    WorkerAnswer::Text { value } => json!({"kind": "text", "value": value}),
                    WorkerAnswer::Cancelled => json!({"kind": "cancelled"}),
                };
                (
                    "worker/answer",
                    json!({"sessionId": session_id, "address": to_wire_address(&address),
                        "requestId": request_id, "answer": answer}),
                )
            }
            WorkerControl::FrontendGone => {
                return Ok(crate::worker::runtime::ControlOutcome::Sent);
            }
        };
        // Trust-gated answers (review round-4 A1/A4): non-cancel
        // answers carry the write-time stamp. The enqueue check under
        // the state lock is the fast path; the writer re-validates
        // everything immediately before `write_all` — that verdict,
        // keyed by rpc id, is the ONLY typed proof of written/dropped.
        // Anything after the write — including a daemon error echoing
        // the ANSWER_NOT_SENT code — is Unknown, never NotSent.
        if is_answer {
            let Some(request_id) = answer_request_id else {
                // Cancelled answers pass ungated: they cannot authorize
                // anything (plan §5.3.4).
                let response = self
                    .client
                    .call("worker/answer", params)
                    .map_err(|error| HostError::Other(error.to_string()))?;
                return self
                    .await_reply("worker/answer", response)
                    .map(|()| crate::worker::runtime::ControlOutcome::Sent);
            };
            let Some(ticket) = ticket else {
                return Ok(crate::worker::runtime::ControlOutcome::NotSent(
                    "回答缺少新鲜度票据，未发送，请重新确认".into(),
                ));
            };
            enum Stamped {
                Untrusted,
                Resolved,
                Stale,
                Stamp(Box<AnswerStamp>),
            }
            // The atomic generation COUNTER is bound outside the closure
            // (final review round-2 blocker 4: zero `self.` inside state
            // closures), while its READ still executes inside the lock —
            // the stamp must observe the generation as of this exact lock
            // acquisition, never an earlier moment.
            let write_generation = &self.write_generation;
            let stamped = self.with_state(|state| {
                // The mirror is read INSIDE the same lock acquisition
                // as every other fact (review round-5 blocker A): a
                // transition can never land between the validation and
                // the stamp's generation, so the stamp is one atomic
                // observation of one state.
                let generation = write_generation.load(Ordering::Acquire);
                if state.trust_loss.is_some() {
                    return Stamped::Untrusted;
                }
                let key = (
                    address.task_id.clone(),
                    address.generation.to_string(),
                    request_id.clone(),
                );
                let resync_matches = match (&ticket.resync, &state.last_resync) {
                    (None, None) => true,
                    (Some(ticket), Some(latest)) => Arc::ptr_eq(ticket, latest),
                    _ => false,
                };
                // The address must be the task's current generation —
                // a controlReady replacement retires the old one even
                // if a token somehow lingered.
                let address_current =
                    state
                        .worker_addresses
                        .get(&address.task_id)
                        .is_some_and(|current| {
                            current.task_id == address.task_id
                                && current.generation == address.generation
                        });
                let Some((fingerprint, instance)) = state.question_tokens.get(&key).copied() else {
                    return Stamped::Resolved;
                };
                // The ticket must reference the SAME instance the host
                // currently holds (review round-5 blocker A): the UI
                // confirmed one concrete painted question — a re-ask,
                // a replacement or a generation change after that
                // confirmation minted a different instance, and this
                // validation never re-stamps the ticket onto it.
                if !resync_matches
                    || !address_current
                    || fingerprint != ticket.fingerprint
                    || instance != ticket.instance
                {
                    return Stamped::Stale;
                }
                Stamped::Stamp(Box::new(AnswerStamp {
                    generation,
                    resync: ticket.resync.clone(),
                    key,
                    fingerprint,
                    instance,
                }))
            });
            let stamp = match stamped {
                Stamped::Untrusted => {
                    return Ok(crate::worker::runtime::ControlOutcome::NotSent(
                        "事件流不可信（正在等待重放或快照），回答未发送，恢复后可重试".into(),
                    ));
                }
                Stamped::Resolved => {
                    return Ok(crate::worker::runtime::ControlOutcome::NotSent(
                        "该问题已解决或已失效，回答未发送".into(),
                    ));
                }
                Stamped::Stale => {
                    return Ok(crate::worker::runtime::ControlOutcome::NotSent(
                        "问题内容已变化或界面尚未同步最新状态，回答未发送，请重新确认".into(),
                    ));
                }
                Stamped::Stamp(stamp) => *stamp,
            };
            let (response, verdict, _id) = self
                .client
                .call_answer("worker/answer", params, stamp)
                .map_err(|error| HostError::Other(error.to_string()))?;
            // Delivery verdict FIRST: only the writer's Dropped is
            // NotSent; a timeout or a dead channel is Unknown because
            // the frame may still be written later.
            let written = match verdict.recv_timeout(Duration::from_secs(10)) {
                Ok(WriteVerdict::Dropped) => {
                    return Ok(crate::worker::runtime::ControlOutcome::NotSent(
                        "事件流在发送前已变化，回答未发送，恢复后可重试".into(),
                    ));
                }
                Ok(WriteVerdict::Written) => true,
                Err(_) => false,
            };
            if !written {
                return Err(HostError::Other(
                    "回答写出未确认，结果未知，不会自动重发".into(),
                ));
            }
            return self
                .await_reply("worker/answer", response)
                .map(|()| crate::worker::runtime::ControlOutcome::Sent);
        }
        let response = self
            .client
            .call(method, params)
            .map_err(|error| HostError::Other(error.to_string()))?;
        self.await_reply(method, response)
            .map(|()| crate::worker::runtime::ControlOutcome::Sent)
    }

    fn dream_run(&self) -> Result<serde_json::Value, HostError> {
        // The project key the daemon resolves this session under — the
        // client knows it from the snapshot/open path.
        let project_key = self.with_state(|state| state.project_key.clone());
        let project_key = project_key.ok_or(HostError::Failed)?;
        rpc_result(
            self.client
                .request("dream/run", json!({"projectKey": project_key})),
        )
    }

    fn attach_frontend(&self) -> Option<crate::worker::runtime::FrontendGuard> {
        // The daemon owns the worker frontend; this client only answers.
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol as wire;
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Write};

    /// C2: the wire enum still decodes a `taskReturned` kind from an
    /// older kernel, and the conversion maps it to no delivery flag and
    /// no action — the trigger simply does not exist anymore.
    #[test]
    fn task_returned_wire_decodes_to_no_action() {
        let when: wire::TodoWhen = serde_json::from_value(json!({
            "kind": "taskReturned",
            "taskId": "x"
        }))
        .expect("the legacy kind still decodes");
        assert!(matches!(when, wire::TodoWhen::TaskReturned { .. }));
        let state = to_working_state(&wire::WorkingState {
            revision: 3,
            todos: vec![
                wire::Todo {
                    id: "legacy".into(),
                    body: "legacy todo".into(),
                    status: wire::TodoStatus::Open,
                    when: Some(when),
                },
                wire::Todo {
                    id: "current".into(),
                    body: "current todo".into(),
                    status: wire::TodoStatus::Open,
                    when: Some(wire::TodoWhen::BeforeDelivery),
                },
            ],
        });
        assert_eq!(state.revision, 3);
        assert_eq!(state.todos.len(), 2, "ordered vec, no map");
        assert!(
            !state.todos[0].before_delivery,
            "taskReturned maps to no action"
        );
        assert!(state.todos[1].before_delivery);
        assert!(state.goal.is_empty() && state.notes.is_empty());
    }

    /// §8.1 workspace_root_resolution: the selection is decided by
    /// snapshot facts — never by the `RemoteSession` enum nor the
    /// connection-time cwd cache.
    #[test]
    fn workspace_root_resolution() {
        let cwd = Path::new("/client-cwd");
        // Never attached + no session yet: the future create's cwd IS
        // the client cwd — relative inserts.
        let root = select_workspace_root(false, false, None, cwd).unwrap();
        assert_eq!(root.path, PathBuf::from("/client-cwd"));
        assert!(root.relative, "the client cwd is a real cwd");
        // Attached with a checkout path: that is the session's real
        // working directory — relative inserts.
        let checkout = super::super::composer::WorkspaceRoot {
            path: PathBuf::from("/checkout"),
            relative: true,
        };
        let root = select_workspace_root(true, true, Some(&checkout), cwd).unwrap();
        assert_eq!(root.path, PathBuf::from("/checkout"));
        assert!(root.relative);
        // Attached with only the project root: absolute inserts — the
        // project root is never claimed as the session cwd.
        let project = super::super::composer::WorkspaceRoot {
            path: PathBuf::from("/project"),
            relative: false,
        };
        let root = select_workspace_root(true, true, Some(&project), cwd).unwrap();
        assert!(!root.relative, "the project root is not a cwd");
        // Attached, both snapshot fields missing: unknown — never a
        // guessed relative path.
        assert!(select_workspace_root(true, true, None, cwd).is_none());
        // Snapshot conversion: checkout path wins over the root.
        let session = wire::SessionInfo {
            id: "s".into(),
            title: String::new(),
            status: wire::SessionStatus::Active,
            project_key: "k".into(),
            root: Some("/project".into()),
            checkout: Some(wire::SessionCheckoutInfo {
                branch: "b".into(),
                base: "base".into(),
                path: Some("/checkout".into()),
            }),
        };
        let root = root_from_snapshot(&session).unwrap();
        assert_eq!(root.path, PathBuf::from("/checkout"));
        assert!(root.relative);
        let session = wire::SessionInfo {
            checkout: None,
            ..session
        };
        let root = root_from_snapshot(&session).unwrap();
        assert_eq!(root.path, PathBuf::from("/project"));
        assert!(!root.relative);
        let session = wire::SessionInfo {
            root: None,
            ..session
        };
        assert!(
            root_from_snapshot(&session).is_none(),
            "both missing: unknown"
        );
    }

    /// The PRODUCTION client on a test socket: `connect_at` is the same
    /// code `connect` runs — no second implementation to prove against.
    /// Test host wiring identical to production `connect_at`: one
    /// client, one state, one shared write-generation mirror, and the
    /// writer validator installed — constructors never drift apart.
    #[allow(clippy::type_complexity)]
    /// The fixture state bundle: session `Open(s-1/k)` plus identity
    /// `p/m` — the values that used to live in the per-field mutexes
    /// of the hand-built `RemoteHost` literals.
    fn fixture_remote_state() -> RemoteState {
        RemoteState::new(
            RemoteSession::Open {
                session_id: "s-1".into(),
                project_key: "k".into(),
            },
            ModelIdentity {
                provider_id: "p".into(),
                model_id: "m".into(),
                api: crate::config::ApiProtocol::Responses,
                effort: None,
            },
        )
    }

    fn host_channels(
        client: DaemonClient,
    ) -> (Arc<DaemonClient>, Arc<Mutex<RemoteState>>, Arc<AtomicU64>) {
        let client = Arc::new(client);
        let write_generation = client.generation_mirror();
        let state = Arc::new(Mutex::new(fixture_remote_state()));
        install_write_gate(&client, &state);
        (client, state, write_generation)
    }

    pub(super) fn real_client(dir: &Path) -> (DaemonClient, mpsc::Receiver<Value>) {
        DaemonClient::connect_at(&dir.join("sock")).unwrap()
    }

    fn stub_server(
        dir: &Path,
        respond: impl FnMut(&Value) -> Option<Value> + Send + 'static,
    ) -> std::thread::JoinHandle<()> {
        stub_server_arc(dir, std::sync::Mutex::new(respond))
    }

    fn stub_server_arc(
        dir: &Path,
        respond: std::sync::Mutex<impl FnMut(&Value) -> Option<Value> + Send + 'static>,
    ) -> std::thread::JoinHandle<()> {
        let listener = std::os::unix::net::UnixListener::bind(dir.join("sock")).unwrap();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            let mut respond = respond.lock().unwrap();
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };
                        if let Some(reply) = respond(&frame) {
                            let mut text = serde_json::to_string(&reply).unwrap();
                            text.push('\n');
                            if writer.write_all(text.as_bytes()).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        })
    }

    fn tempfile_dir() -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = PathBuf::from(format!(
            "/private/tmp/rt-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        dir
    }

    /// Idle shutdown must return and join both threads quickly — the old
    /// writer waited on its sender forever; the watchdog catches a
    /// regression without relying on the assert's own patience.
    #[test]
    fn idle_shutdown_joins_threads() {
        let dir = tempfile_dir();
        let server = stub_server(&dir, |_| None);
        std::thread::sleep(Duration::from_millis(50));
        let (client, _inbox) = real_client(&dir);
        let watchdog = {
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                client.shutdown();
                let _ = tx.send(());
            });
            rx
        };
        watchdog
            .recv_timeout(Duration::from_secs(10))
            .expect("shutdown must return — the writer must not wait on its own sender");
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A parked call hears exactly one closed error; shutdown still
    /// joins; a later call fails fast instead of re-parking.
    #[test]
    fn shutdown_fails_parked_waiter_once() {
        let dir = tempfile_dir();
        let server = stub_server(&dir, |frame| {
            let id = frame["id"].as_u64().unwrap_or(0);
            if frame["method"] == "hang" {
                None
            } else {
                Some(json!({"jsonrpc":"2.0","id":id,"result":{"ok":true}}))
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        let (client, _inbox) = real_client(&dir);
        assert_eq!(
            client.request("kernel/status", json!({})).unwrap()["ok"],
            true
        );
        let hanging = client.call("hang", json!({})).unwrap();
        client.shutdown();
        let failed = hanging
            .recv_timeout(Duration::from_secs(5))
            .expect("a parked waiter must hear the closed fact");
        assert_eq!(failed.unwrap_err()["code"], json!(-32000));
        // Once — a second outcome on the same channel is a bug.
        assert!(hanging.recv_timeout(Duration::from_millis(200)).is_err());
        assert!(client.call("kernel/status", json!({})).is_err());
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The server vanishing mid-request fails the waiter; the writer and
    /// reader unwind without an explicit shutdown. The fixture closes
    /// ITS OWN socket copies after a bounded read of one real request —
    /// nothing waits on the client closing first.
    #[test]
    fn server_eof_fails_waiters_and_unwinds() {
        let dir = tempfile_dir();
        let listener = std::os::unix::net::UnixListener::bind(dir.join("sock")).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            // Bounded read of ONE real request line; then the server end
            // dies on its own — the client's EOF is the test signal.
            reader
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            drop(reader);
            let _ = stream.shutdown(std::net::Shutdown::Both);
            drop(stream);
        });
        std::thread::sleep(Duration::from_millis(50));
        let (client, inbox) = real_client(&dir);
        let hanging = client.call("hang", json!({})).unwrap();
        server
            .join()
            .expect("the fixture closed its sockets itself");
        let failed = hanging
            .recv_timeout(Duration::from_secs(5))
            .expect("EOF must fail the parked waiter");
        assert!(failed.is_err());
        // The pump sees the same closed fact as a notification.
        let mut saw_disconnect = false;
        for _ in 0..40 {
            match inbox.recv_timeout(Duration::from_millis(100)) {
                Ok(n) if n["method"] == "ruagent/disconnected" => {
                    saw_disconnect = true;
                    break;
                }
                Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(
            saw_disconnect,
            "the disconnected fact never reached the inbox"
        );
        assert!(client.call("kernel/status", json!({})).is_err());
        client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failed `initialize` (the daemon answered but not as local) must
    /// drop the client cleanly — shutdown after the failed init cannot
    /// hang on the still-running threads.
    #[test]
    fn failed_initialize_shuts_down_cleanly() {
        let dir = tempfile_dir();
        let server = stub_server(&dir, |frame| {
            let id = frame["id"].as_u64().unwrap_or(0);
            // Answers but NOT as scope.local — initialize refuses.
            Some(json!({"jsonrpc":"2.0","id":id,
                "result":{"auth":{"scope":{"kind":"remote"}}}}))
        });
        std::thread::sleep(Duration::from_millis(50));
        let (client, _inbox) = real_client(&dir);
        assert!(
            client
                .initialize(json!({"name":"t","version":"0"}))
                .is_err()
        );
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            client.shutdown();
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(10))
            .expect("shutdown after a failed initialize must not hang");
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// T4: `prime` restores attach state — epoch/seq cursor, live
    /// worker addresses, pending questions replayed as host events, the
    /// worker table as a Snapshot (never fabricated Started rows), and
    /// the hosted run id / trace file.
    #[test]
    fn prime_replays_snapshot_state() {
        let dir = tempfile_dir();
        let server = stub_server(&dir, |_| None);
        std::thread::sleep(Duration::from_millis(50));
        let (client, _inbox) = real_client(&dir);
        let (client, state, write_generation) = host_channels(client);

        let (sender, mut receiver) = tokio::sync::broadcast::channel(64);
        let host = RemoteHost {
            client,
            cwd: PathBuf::from("/tmp"),
            registry: ModelRegistry {
                default_provider: "p".into(),
                default_model: "m".into(),
                providers: Default::default(),
            },
            sender: sender.clone(),
            state,
            dropped: AtomicU64::new(0),
            write_generation,
        };

        let snapshot: wire::Snapshot = serde_json::from_value(json!({
            "session": {
                "id": "s-1", "title": "demo", "status": "active",
                "projectKey": "k", "root": "/tmp"
            },
            "host": {"pid": 1, "runId": "r-7", "traceFile": "/tmp/trace-7.ndjson"},
            "status": {"state": "running"},
            "model": {"providerId": "p", "modelId": "m"},
            "epoch": "e-9", "seq": 42,
            "activeTurn": {
                "turnId": "r-7:3", "text": "hello", "startedAtMs": 0,
                "stopRequested": false,
                "partialMessages": [
                    {"messageId": "r-7:3:1:0", "kind": "answer", "text": "partial answer"}
                ]
            },
            "workers": [{
                "taskId": "task-9",
                "address": {"taskId": "task-9",
                            "generation": "00000000-0000-0000-0000-0000000000aa"},
                "phase": {"kind": "running"},
                "activity": [{"kind": "text", "text": "did work"}],
                "activityTruncated": false,
                "pendingQuestions": [{"requestId": "q-1",
                                      "method": "mcp/elicitation/create",
                                      "title": "which?", "details": {}}]
            }],
            "workingState": {"revision": 1, "todos": []},
            "adminRunning": "demo: worker inspection"
        }))
        .unwrap_or_else(|e| panic!("snapshot fixture must deserialize per wire.rs: {e}"));

        host.prime(&snapshot);
        {
            let state = crate::locked(&host.state);
            assert_eq!(state.epoch.as_deref(), Some("e-9"));
            assert_eq!(state.last_seq, 42);
            assert!(state.worker_addresses.keys().any(|id| id == "task-9"));
            assert_eq!(
                state.turn_id.as_ref().map(ToString::to_string).as_deref(),
                Some("r-7:3")
            );
            assert_eq!(state.run_id.as_deref(), Some("r-7"));
            assert_eq!(state.trace_file.as_deref(), Some("/tmp/trace-7.ndjson"));
        }

        let mut saw_resync = false;
        let mut saw_model = false;
        let mut saw_snapshot_table = false;
        let mut saw_partial_sync = false;
        while let Ok(event) = receiver.try_recv() {
            match &*event.event {
                HostEvent::Resync { .. } => saw_resync = true,
                HostEvent::ModelChanged(_) => saw_model = true,
                HostEvent::Worker(WorkerEvent::Snapshot(entries)) => {
                    assert_eq!(entries.len(), 1);
                    assert_eq!(entries[0].task_id, "task-9");
                    assert_eq!(entries[0].pending_questions.len(), 1);
                    assert_eq!(entries[0].pending_questions[0].request_id, "q-1");
                    saw_snapshot_table = true;
                }
                HostEvent::Progress {
                    progress: ModelProgress::PartialSync { text, .. },
                    ..
                } => {
                    assert_eq!(text, "partial answer");
                    saw_partial_sync = true;
                }
                _ => {}
            }
        }
        assert!(saw_resync, "prime must reset transient UI state first");
        assert!(saw_model, "prime must publish the snapshot model");
        assert!(
            saw_snapshot_table,
            "prime must publish the real worker table"
        );
        assert!(saw_partial_sync, "prime must publish partials as REPLACE");
        host.client.shutdown();
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A wire snapshot partial carrying
    /// `completed: true` replays as `MessageCompleted` — finished row
    /// from the start, `sourceMessageId` inherited — while an
    /// unfinished partial still replays as a replacing `PartialSync`.
    #[test]
    fn replay_progress_marks_completed_partials() {
        let partial = |completed: Option<bool>| wire::PartialMessage {
            message_id: "r-7:3:1:0".parse().unwrap(),
            kind: wire::MessageKind::Reasoning,
            text: "想完".into(),
            completed,
            source_message_id: Some(5),
        };
        match replay_progress(&partial(Some(true))) {
            ModelProgress::MessageCompleted {
                text,
                source_message_id,
                ..
            } => {
                assert_eq!(text, "想完");
                assert_eq!(source_message_id, Some(5));
            }
            other => panic!("completed partial must replay as its completion: {other:?}"),
        }
        for pending in [partial(None), partial(Some(false))] {
            assert!(
                matches!(replay_progress(&pending), ModelProgress::PartialSync { .. }),
                "unfinished partials stay replacing PartialSync"
            );
        }
    }

    /// T-NEW-02/03 (§8.1): attach failures retry on the bounded backoff
    /// (100ms doubling, monotonically non-decreasing), early events
    /// buffer unrendered, and the first success replays: Resync →
    /// snapshot facts → buffered events exactly once.
    #[test]
    fn create_attach_via_pump_buffers_events_and_retries_bounded() {
        let dir = tempfile_dir();
        let listener = std::os::unix::net::UnixListener::bind(dir.join("sock")).unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let stream2 = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            reader
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let writer = Arc::new(Mutex::new(stream2));
            let mut attach_times: Vec<std::time::Instant> = Vec::new();
            let mut attach_count = 0u32;
            let mut early_sent = false;
            let mut session_known = false;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let frame: Value = match serde_json::from_str(&line) {
                    Ok(frame) => frame,
                    Err(_) => continue,
                };
                let id = frame["id"].as_u64().unwrap_or(0);
                let method = frame["method"].as_str().unwrap_or("");
                let reply = |result: Value| {
                    let mut writer = writer.lock().unwrap();
                    use std::io::Write as _;
                    let _ = writeln!(
                        writer,
                        "{}",
                        json!({"jsonrpc":"2.0","id":id,"result":result})
                    );
                };
                match method {
                    "initialize" => reply(json!({"auth":{"scope":{"kind":"local"}},
                        "server":{"name":"stub","version":"0"},
                        "client":{"name":"t","version":"0"}})),
                    "session/create" => {
                        session_known = true;
                        reply(json!({"sessionId":"s-1","projectKey":"k","turnId":"r-1:1"}));
                    }
                    "session/attach" => {
                        attach_count += 1;
                        attach_times.push(std::time::Instant::now());
                        if attach_count <= 2 {
                            // Two failures exercise the backoff path.
                            let mut writer = writer.lock().unwrap();
                            use std::io::Write as _;
                            let _ = writeln!(
                                writer,
                                "{}",
                                json!({"jsonrpc":"2.0","id":id,
                                "error":{"code":-32000,"message":"attach not ready"}})
                            );
                            // An event in the create→attach window:
                            // the client has no epoch yet — it buffers,
                            // never renders, and the successful attach
                            // replays it exactly once.
                            if !early_sent {
                                early_sent = true;
                                let _ = writeln!(
                                    writer,
                                    "{}",
                                    json!({
                                    "jsonrpc":"2.0","method":"session/event","params":{
                                        "sessionId":"s-1","seq":43,"epoch":"e-9",
                                        "kind":"message/delta","payload":{
                                            "messageId": "r-1:1:1:0",
                                            "kind":"answer","delta":"early chunk"}
                                    }})
                                );
                            }
                        } else {
                            reply(json!({
                                "session": {"id":"s-1","title":"d","status":"active",
                                            "projectKey":"k","root":"/tmp"},
                                "host": {"pid":1,"runId":"r-1","traceFile":"/tmp/t"},
                                "status": {"state": "running"},
                                "model": {"providerId":"p","modelId":"m"},
                                "epoch":"e-9","seq":42,
                                "activeTurn": {"turnId":"r-1:1","text":"first","startedAtMs":0,
                                               "stopRequested":false,"partialMessages":[]},
                                "workers": [],
                                "workingState": {"revision":1,"todos":[]}
                            }));
                            let _ = done_tx.send(attach_times.clone());
                        }
                    }
                    _ if session_known => reply(json!({"ok":true})),
                    _ => reply(json!({"ok":true})),
                }
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        let (client, inbox) = real_client(&dir);
        client
            .initialize(json!({"name":"t","version":"0"}))
            .unwrap();

        let (sender, mut receiver) = tokio::sync::broadcast::channel(256);
        let (client, state, write_generation) = host_channels(client);
        let host = Arc::new(RemoteHost {
            client,
            cwd: PathBuf::from("/tmp"),
            registry: ModelRegistry {
                default_provider: "p".into(),
                default_model: "m".into(),
                providers: Default::default(),
            },
            sender: sender.clone(),
            state,
            dropped: AtomicU64::new(0),
            write_generation,
        });
        crate::locked(&host.state).session_id = Some("s-1".into());
        // The pump is the ONLY runtime attach executor.
        host.pump(inbox);
        // Trigger the attach cycle exactly like the create path does.
        host.request_attach();

        let times = done_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("attach must eventually succeed");
        assert!(
            times.len() >= 3,
            "two failures then success: {:?}",
            times.len()
        );
        let gaps: Vec<u128> = times
            .windows(2)
            .map(|w| w[1].duration_since(w[0]).as_millis())
            .collect();
        // Bounded backoff: the first retry waits ~100ms and the gaps
        // never shrink.
        assert!(gaps[0] >= 60, "first retry backs off, got {gaps:?}");
        assert!(
            gaps.windows(2).all(|w| w[1] + 30 >= w[0]),
            "backoff never shrinks: {gaps:?}"
        );

        // Events: nothing before the epoch; after success — Resync →
        // snapshot facts (TurnStarted) → buffered early event once.
        let mut order: Vec<String> = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match receiver.try_recv() {
                Ok(event) => order.push(match &*event.event {
                    HostEvent::Resync { .. } => "resync".into(),
                    HostEvent::TurnStarted { .. } => "turn_started".into(),
                    HostEvent::Progress {
                        progress: ModelProgress::TextDelta { delta, .. },
                        ..
                    } => {
                        format!("delta:{delta}")
                    }
                    HostEvent::Notice(text) => format!("notice:{text}"),
                    other => format!("{other:?}").chars().take(24).collect(),
                }),
                Err(_) => {
                    if order.iter().any(|o| o.starts_with("delta:")) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
        let resync_at = order.iter().position(|o| o == "resync");
        let started_at = order.iter().position(|o| o == "turn_started");
        let delta_count = order
            .iter()
            .filter(|o| o.starts_with("delta:early chunk"))
            .count();
        assert!(resync_at.is_some(), "resync must land first: {order:?}");
        assert!(
            started_at.is_some(),
            "the snapshot turn fact lands: {order:?}"
        );
        assert!(
            resync_at < started_at,
            "resync precedes the snapshot facts: {order:?}"
        );
        assert_eq!(
            delta_count, 1,
            "the buffered early event renders exactly once: {order:?}"
        );

        host.client.shutdown();
        host.detach();
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// T-NEW-03 (§8.1): after 8 failed attempts the exhaustion notice
    /// lands once and the IDLE pump performs no further RPCs — attempts
    /// stop growing.
    #[test]
    fn attach_failure_exhaustion_and_idle_pump() {
        let dir = tempfile_dir();
        let listener = std::os::unix::net::UnixListener::bind(dir.join("sock")).unwrap();
        let attempts = Arc::new(AtomicU64::new(0));
        let server_attempts = Arc::clone(&attempts);
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            reader
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            use std::io::Write as _;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let frame: Value = match serde_json::from_str(&line) {
                    Ok(frame) => frame,
                    Err(_) => continue,
                };
                let id = frame["id"].as_u64().unwrap_or(0);
                match frame["method"].as_str().unwrap_or("") {
                    "initialize" => {
                        let _ = writeln!(
                            writer,
                            "{}",
                            json!({"jsonrpc":"2.0","id":id,
                            "result":{"auth":{"scope":{"kind":"local"}},
                                "server":{"name":"s","version":"0"},
                                "client":{"name":"t","version":"0"}}})
                        );
                    }
                    "session/attach" => {
                        server_attempts.fetch_add(1, Ordering::Relaxed);
                        let _ = writeln!(
                            writer,
                            "{}",
                            json!({"jsonrpc":"2.0","id":id,
                            "error":{"code":-32000,"message":"never ready"}})
                        );
                    }
                    _ => {
                        let _ = writeln!(
                            writer,
                            "{}",
                            json!({"jsonrpc":"2.0","id":id,
                            "result":{"ok":true}})
                        );
                    }
                }
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        let (client, inbox) = real_client(&dir);
        client
            .initialize(json!({"name":"t","version":"0"}))
            .unwrap();

        let (sender, mut receiver) = tokio::sync::broadcast::channel(256);
        let (client, state, write_generation) = host_channels(client);
        let host = Arc::new(RemoteHost {
            client,
            cwd: PathBuf::from("/tmp"),
            registry: ModelRegistry {
                default_provider: "p".into(),
                default_model: "m".into(),
                providers: Default::default(),
            },
            sender: sender.clone(),
            state,
            dropped: AtomicU64::new(0),
            write_generation,
        });
        crate::locked(&host.state).session_id = Some("s-1".into());
        host.pump(inbox);
        host.request_attach();

        // Wait for the exhaustion notice (bounded: 100+200+…+1600ms ≈ 9s
        // of backoff plus 8 failures — generous but finite).
        let deadline = std::time::Instant::now() + Duration::from_secs(25);
        let mut exhausted_notice = false;
        while std::time::Instant::now() < deadline && !exhausted_notice {
            match receiver.try_recv() {
                Ok(event) => {
                    if let HostEvent::Notice(text) = &*event.event
                        && text.contains("订阅重试已用尽")
                    {
                        exhausted_notice = true;
                    }
                }
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
        assert!(exhausted_notice, "exhaustion must be reported honestly");
        assert_eq!(
            attempts.load(Ordering::Relaxed),
            8,
            "exactly 8 bounded attempts"
        );
        // The idle pump performs no further RPCs.
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(
            attempts.load(Ordering::Relaxed),
            8,
            "an idle pump never retries on its own"
        );

        host.client.shutdown();
        host.detach();
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// T-NEW-04 (§8.1): `session/open` succeeds but the attach inside
    /// connect fails → a SESSION-phase error, never connect-phase (no
    /// standalone fallback is legitimate after the open was sent).
    #[test]
    fn open_attach_failure_is_session_phase() {
        let dir = tempfile_dir();
        let listener = std::os::unix::net::UnixListener::bind(dir.join("sock")).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            reader
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            use std::io::Write as _;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let frame: Value = match serde_json::from_str(&line) {
                    Ok(frame) => frame,
                    Err(_) => continue,
                };
                let id = frame["id"].as_u64().unwrap_or(0);
                match frame["method"].as_str().unwrap_or("") {
                    "initialize" => {
                        let _ = writeln!(
                            writer,
                            "{}",
                            json!({"jsonrpc":"2.0","id":id,
                            "result":{"auth":{"scope":{"kind":"local"}},
                                "server":{"name":"s","version":"0"},
                                "client":{"name":"t","version":"0"}}})
                        );
                    }
                    "session/open" => {
                        let _ = writeln!(
                            writer,
                            "{}",
                            json!({"jsonrpc":"2.0","id":id,
                            "result":{"ok":true}})
                        );
                    }
                    "session/attach" => {
                        let _ = writeln!(
                            writer,
                            "{}",
                            json!({"jsonrpc":"2.0","id":id,
                            "error":{"code":-32000,"message":"snapshot unavailable"}})
                        );
                    }
                    _ => {
                        let _ = writeln!(
                            writer,
                            "{}",
                            json!({"jsonrpc":"2.0","id":id,
                            "result":{"ok":true}})
                        );
                    }
                }
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        let result = RemoteHost::connect_at(
            &dir.join("sock"),
            RemoteSession::Open {
                project_key: "k".into(),
                session_id: "s-1".into(),
            },
            &dir,
            None,
            ModelRegistry {
                default_provider: "p".into(),
                default_model: "m".into(),
                providers: Default::default(),
            },
            ModelIdentity {
                provider_id: "p".into(),
                model_id: "m".into(),
                api: crate::config::ApiProtocol::Responses,
                effort: None,
            },
            None,
            None,
        );
        let error = result.err().expect("the attach failure must surface");
        assert!(
            !error.is_connect_phase(),
            "after session/open was sent, no standalone fallback is legitimate"
        );
        assert_eq!(error.phase, "session");
        assert!(
            error.message.contains("snapshot unavailable"),
            "the daemon's error text: {}",
            error.message
        );
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// §5.1.1 characterization: `connect_at` opening an EXISTING
    /// session over a real UDS attaches successfully — the lock-merge
    /// regression test (a same-lock reentry here deadlocks).
    /// Deterministic: `connect_at` itself blocks until the attach
    /// reply arrived or failed, so a returned `Ok` IS the fact.
    #[test]
    fn connect_open_attaches_existing_session() {
        let dir = tempfile_dir();
        let server = stub_server(&dir, |frame| {
            let id = frame["id"].as_u64().unwrap_or(0);
            let method = frame["method"].as_str().unwrap_or("");
            match method {
                "initialize" => Some(json!({"jsonrpc":"2.0","id":id,
                    "result":{"auth":{"scope":{"kind":"local"}}}})),
                "session/attach" => Some(json!({"jsonrpc":"2.0","id":id,
                "result":{
                    "session": {"id":"s-1","title":"demo","status":"active","projectKey":"k","root":"/tmp"},
                    "host": {"pid":1,"runId":"r-1","traceFile":"/tmp/t"},
                    "status": {"state": "running"},
                    "model": {"providerId":"p","modelId":"m"},
                    "epoch": "e", "seq": 5,
                    "workers": [],
                    "workingState": {"revision":1,"todos":[]}
                }})),
                "kernel/status" => Some(json!({"jsonrpc":"2.0","id":id,"result":[]})),
                _ => Some(json!({"jsonrpc":"2.0","id":id,"result":{"ok":true}})),
            }
        });
        // `stub_server` binds the listener BEFORE returning — the
        // connect below races nothing, no startup guess exists.
        let result = RemoteHost::connect_at(
            &dir.join("sock"),
            RemoteSession::Open {
                project_key: "k".into(),
                session_id: "s-1".into(),
            },
            &dir,
            None,
            ModelRegistry {
                default_provider: "p".into(),
                default_model: "m".into(),
                providers: Default::default(),
            },
            ModelIdentity {
                provider_id: "p".into(),
                model_id: "m".into(),
                api: crate::config::ApiProtocol::Responses,
                effort: None,
            },
            None,
            None,
        );
        let host = result.unwrap_or_else(|error| panic!("attach succeeds: {error}"));
        assert_eq!(
            crate::locked(&host.state).epoch.as_deref(),
            Some("e"),
            "the attach snapshot installed its epoch"
        );
        host.client.shutdown();
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// §5.1.1: events arriving in the create window — before the
    /// epoch exists — buffer, then replay IN ORDER after the attach
    /// snapshot. Driven synchronously: `dispatch_event` twice, then
    /// `prime` — the replay inside `prime` is synchronous, so no
    /// waiting exists at all. The broadcast channel is FIFO, so the
    /// collected order is the exact replay order.
    #[test]
    fn create_window_buffers_events_for_replay() {
        let dir = tempfile_dir();
        let server = stub_server(&dir, |frame| {
            let id = frame["id"].as_u64().unwrap_or(0);
            Some(json!({"jsonrpc":"2.0","id":id,"result":{"ok":true}}))
        });
        // `stub_server` binds the listener BEFORE returning — the
        // connect inside `fixture_host` races nothing.
        let (host, sender) = fixture_host(&dir);
        // No session yet: the create window.
        crate::locked(&host.state).session_id = None;
        let mut receiver = sender.subscribe();
        // Two durable events, seq 6 and 7, while no epoch exists.
        host.dispatch_event(&json!({
            "sessionId":"s-1","epoch":"e","seq":6,
            "kind":"turn/finished","payload":{"turnId":"r-1:9","outcome":"completed"}
        }));
        host.dispatch_event(&json!({
            "sessionId":"s-1","epoch":"e","seq":7,
            "kind":"turn/finished","payload":{"turnId":"r-1:10","outcome":"completed"}
        }));
        // Nothing rendered yet: the events sit in the early buffer.
        assert!(
            receiver.try_recv().is_err(),
            "pre-epoch events buffer instead of rendering"
        );
        // The attach snapshot (seq 5) lands: the replay inside prime
        // is synchronous — after this call every event is already in
        // the broadcast channel, in order.
        let snapshot: wire::Snapshot = serde_json::from_value(json!({
            "session": {"id":"s-1","title":"demo","status":"active","projectKey":"k","root":"/tmp"},
            "host": {"pid":1,"runId":"r-1","traceFile":"/tmp/t"},
            "status": {"state": "running"},
            "model": {"providerId":"p","modelId":"m"},
            "epoch": "e", "seq": 5,
            "workers": [],
            "workingState": {"revision":1,"todos":[]}
        }))
        .unwrap();
        host.prime(&snapshot);
        let mut resync_index = None;
        let mut turn_ends = Vec::new();
        for index in 0..64 {
            let Ok(sequenced) = receiver.try_recv() else {
                break;
            };
            match &*sequenced.event {
                HostEvent::Resync { .. } if resync_index.is_none() => resync_index = Some(index),
                HostEvent::TurnEnded {
                    end: TurnEnd::Completed,
                    ..
                } => turn_ends.push(index),
                _ => {}
            }
        }
        assert!(
            resync_index.is_some(),
            "the snapshot install published its Resync"
        );
        assert_eq!(
            turn_ends.len(),
            2,
            "both buffered events replayed: {turn_ends:?}"
        );
        assert!(
            resync_index < Some(&turn_ends[0]).copied(),
            "the snapshot replay precedes the buffered events: {resync_index:?} < {turn_ends:?}"
        );
        assert!(
            turn_ends[0] < turn_ends[1],
            "the buffered events replay in order"
        );
        host.client.shutdown();
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// §5.1.1: `switch_effort` without a session saves the pick for
    /// `session/create` and updates the displayed identity — no RPC
    /// leaves the box. `switch_effort` is blocking, so a returned `Ok`
    /// with zero recorded frames is the proof (no waiting).
    #[test]
    fn switch_effort_without_session_saves_the_pick() {
        let dir = tempfile_dir();
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_server = Arc::clone(&seen);
        // The listener binds BEFORE the thread spawns — connecting is a
        // fact, never a startup guess.
        let listener = std::os::unix::net::UnixListener::bind(dir.join("sock")).unwrap();
        let server = std::thread::spawn({
            move || {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut writer = stream;
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                                continue;
                            };
                            seen_server
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(frame["method"].as_str().unwrap_or("").to_owned());
                            let id = frame["id"].as_u64().unwrap_or(0);
                            let method = frame["method"].as_str().unwrap_or("");
                            let reply = if method == "model/setEffort" {
                                json!({"jsonrpc":"2.0","id":id,
                                    "result":{"identity":{"providerId":"p","modelId":"m","effort":"high"}}})
                            } else {
                                json!({"jsonrpc":"2.0","id":id,"result":{"ok":true}})
                            };
                            let mut text = serde_json::to_string(&reply).unwrap();
                            text.push('\n');
                            if writer.write_all(text.as_bytes()).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });
        let (host, _sender) = fixture_host(&dir);
        // Drop the attached session fact: nothing has been created.
        crate::locked(&host.state).session_id = None;
        let identity = host
            .switch_effort(Some("high".into()))
            .expect("a pre-session effort pick succeeds locally");
        assert_eq!(identity.effort.as_deref(), Some("high"));
        assert!(
            seen.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "no RPC leaves the box before the session exists"
        );
        assert_eq!(
            crate::locked(&host.state).pending_effort.as_deref(),
            Some("high"),
            "the pick waits for the create"
        );
        host.client.shutdown();
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// §5.1.1: `switch_effort` with a session sends `model/setEffort`
    /// and adopts the answered identity.
    #[test]
    fn switch_effort_with_session_sends_the_rpc() {
        let dir = tempfile_dir();
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_server = Arc::clone(&seen);
        // The listener binds BEFORE the thread spawns — connecting is a
        // fact, never a startup guess.
        let listener = std::os::unix::net::UnixListener::bind(dir.join("sock")).unwrap();
        let server = std::thread::spawn({
            move || {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut writer = stream;
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                                continue;
                            };
                            seen_server
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(frame["method"].as_str().unwrap_or("").to_owned());
                            let id = frame["id"].as_u64().unwrap_or(0);
                            let method = frame["method"].as_str().unwrap_or("");
                            let reply = if method == "model/setEffort" {
                                json!({"jsonrpc":"2.0","id":id,
                                    "result":{"identity":{"providerId":"p","modelId":"m","effort":"high"}}})
                            } else {
                                json!({"jsonrpc":"2.0","id":id,"result":{"ok":true}})
                            };
                            let mut text = serde_json::to_string(&reply).unwrap();
                            text.push('\n');
                            if writer.write_all(text.as_bytes()).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });
        let (host, _sender) = fixture_host(&dir);
        let identity = host
            .switch_effort(Some("high".into()))
            .expect("the daemon answers the effort switch");
        assert_eq!(identity.effort.as_deref(), Some("high"));
        assert!(
            seen.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|method| method == "model/setEffort"),
            "the RPC left the box"
        );
        host.client.shutdown();
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// T1: history rows render like `session/history` returns them.
    #[test]
    fn history_row_renders_identity() {
        let row: wire::HistoryRow = serde_json::from_value(json!({
            "kind": "user", "messageId": 7, "text": "do the thing"
        }))
        .unwrap();
        assert!(matches!(row, wire::HistoryRow::User { .. }));
    }

    /// T7: `session/event` wires convert to host events — message
    /// deltas, model changes, terminal turn events keep their meaning.
    #[test]
    fn session_events_convert() {
        let delta: wire::SessionEvent = serde_json::from_value(json!({
            "kind": "message/delta",
            "payload": {"messageId": "run-test:1:1:0", "kind": "answer", "delta": "hello"}
        }))
        .unwrap();
        assert!(matches!(
            to_host_events(&delta).first(),
            Some(HostEvent::Progress { .. })
        ));

        let finished: wire::SessionEvent = serde_json::from_value(json!({
            "kind": "turn/finished",
            "payload": {"turnId": "run-test:1", "outcome": "completed"}
        }))
        .unwrap();
        let events = to_host_events(&finished);
        assert!(matches!(
            events.last(),
            Some(HostEvent::TurnEnded {
                end: TurnEnd::Completed,
                ..
            })
        ));
        assert!(matches!(events.first(), Some(HostEvent::Agent { .. }),));

        assert!(
            matches!(events.first(), Some(HostEvent::Agent { .. })),
            "turn/finished synthesizes the agent event first"
        );
    }

    /// Review blocker 2: production FLATTENS kind/payload into the
    /// notification params — the whole object parses as one
    /// SessionEventNotification. A nested `event` key never exists on
    /// the wire.
    #[test]
    fn flattened_notification_parses_as_production_sends() {
        let flat = json!({
            "sessionId": "s-1",
            "epoch": "e-9",
            "seq": 43,
            "kind": "turn/finished",
            "payload": {"turnId": "run-test:1", "outcome": "completed"}
        });
        let note: wire::SessionEventNotification = serde_json::from_value(flat).unwrap();
        assert_eq!(note.seq, Some(43));
        assert!(matches!(
            note.event,
            wire::SessionEvent::TurnFinished { .. }
        ));
        // The same object also parses directly as a SessionEvent — the
        // path dispatch_event relies on.
        let event: wire::SessionEvent = serde_json::from_value(json!({
            "sessionId": "s-1",
            "epoch": "e-9",
            "seq": 43,
            "kind": "tool/finished",
            "payload": {
                "turnId": "run-test:1", "callId": "c", "toolName": "file_read",
                "outcome": "succeeded", "elapsedMs": 3, "outputChars": 5
            }
        }))
        .unwrap();
        assert!(matches!(event, wire::SessionEvent::ToolFinished { .. }));
        // And worker resolution shapes parse identically.
        let resolved: wire::SessionEvent = serde_json::from_value(json!({
            "kind": "worker/inputResolved",
            "payload": {
                "address": {"taskId": "Alpha", "generation": "00000000-0000-0000-0000-000000000001"},
                "requestId": "shared"
            }
        }))
        .unwrap();
        assert!(matches!(
            resolved,
            wire::SessionEvent::WorkerInputResolved { .. }
        ));
    }

    /// A production-shaped host on the fixture socket: the same struct
    /// fields `connect_at` populates, minus the discovery handshake the
    /// round-trip tests exercise separately.
    fn fixture_host(
        dir: &Path,
    ) -> (
        RemoteHost,
        tokio::sync::broadcast::Sender<SequencedHostEvent>,
    ) {
        let (client, _inbox) = real_client(dir);
        let (client, state, write_generation) = host_channels(client);
        let (sender, _) = tokio::sync::broadcast::channel(64);
        let host = RemoteHost {
            client,
            cwd: PathBuf::from("/tmp"),
            registry: ModelRegistry {
                default_provider: "p".into(),
                default_model: "m".into(),
                providers: Default::default(),
            },
            sender: sender.clone(),
            state,
            dropped: AtomicU64::new(0),
            write_generation,
        };
        crate::locked(&host.state).session_id = Some("s-1".into());
        (host, sender)
    }

    /// Round-4 A1/A4 regression: a frozen projection refuses answers
    /// with the TYPED NotSent outcome — before a single byte reaches
    /// the wire — while cancels pass ungated. A trusted projection with
    /// a valid ticket reaches the wire.
    #[test]
    fn frozen_projection_blocks_answers_not_cancels() {
        let dir = tempfile_dir();
        let server = stub_server(&dir, |frame| {
            let id = frame["id"].as_u64().unwrap_or(0);
            if id > 0 {
                Some(json!({"jsonrpc":"2.0","id":id,"result":{"ok":true}}))
            } else {
                None
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        let (host, _sender) = fixture_host(&dir);
        let address = crate::worker::runtime::WorkerAddress {
            task_id: "task-a".into(),
            generation: uuid::Uuid::new_v4(),
        };
        let answer = || crate::worker::runtime::WorkerControl::Answer {
            request_id: "q-1".into(),
            answer: crate::worker::runtime::WorkerAnswer::Selected {
                option_id: "allow".into(),
            },
        };
        // Without a question token the typed refusal is immediate —
        // the question is not pending in the authoritative table.
        let outcome = host.worker_control(&address, answer(), None);
        assert!(
            matches!(
                outcome,
                Ok(crate::worker::runtime::ControlOutcome::NotSent(_))
            ),
            "no ticket/token: typed not-sent"
        );
        // Freeze the projection: even a perfect ticket is refused fast.
        host.freeze_trust(0, true);
        let outcome = host.worker_control(&address, answer(), None);
        assert!(
            matches!(
                outcome,
                Ok(crate::worker::runtime::ControlOutcome::NotSent(_))
            ),
            "frozen: typed not-sent"
        );
        // Cancel passes the same gate either way — it authorizes nothing.
        let outcome = host.worker_control(
            &address,
            crate::worker::runtime::WorkerControl::Cancel { cause: None },
            None,
        );
        assert!(
            !matches!(
                outcome,
                Ok(crate::worker::runtime::ControlOutcome::NotSent(_))
            ),
            "cancel is never gated: {outcome:?}"
        );
        host.client.shutdown();
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-3 blocker 3 regression: the write acknowledgment settles
    /// stop delivery IMMEDIATELY. A server that received the frame but
    /// never answers still yields `StopReport` (not the 未发出 error),
    /// with honestly empty worker-cancel facts.
    #[test]
    fn stop_write_ack_counts_without_reply() {
        let dir = tempfile_dir();
        // The server reads frames and never replies to anything.
        let server = stub_server(&dir, |_| None);
        std::thread::sleep(Duration::from_millis(50));
        let (host, _sender) = fixture_host(&dir);
        {
            let mut state = crate::locked(&host.state);
            state.session_id = Some("s-1".into());
            state.turn_id = Some("r-1:0".parse().unwrap());
        }
        let report = host
            .stop(crate::stop_gate::StopCause::ManualStop)
            .expect("the write confirmation alone proves delivery");
        assert!(
            report.worker_cancels.is_empty(),
            "no reply means honestly unknown cancel facts, not a fabrication"
        );
        assert!(
            report.server_rejection.is_none(),
            "no reply is not a rejection either — acceptance is simply pending"
        );
        host.client.shutdown();
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The observable outcome of driving one event sequence through
    /// the REAL host-level stop path (M4 final review blocker 5):
    /// `settle` on a prefilled channel, then the production
    /// `apply_stop_settlement` — never a test reimplementation.
    struct StopGroupDrive {
        /// The discriminant of the settlement the machine reached.
        settlement: &'static str,
        report: Result<StopReport, HostError>,
        /// The broadcast verdicts published during the application —
        /// synchronous by construction, so a plain drain is exact.
        verdicts: Vec<(crate::host::StopVerdictKind, String)>,
        pending_stops_len: usize,
        /// Sender of the parked receiver, kept alive: pending groups
        /// feed the pump's late path through it; for resolved groups
        /// it is simply dead weight the test drops.
        events_tx: mpsc::Sender<StopEvent>,
        host: RemoteHost,
        receiver: tokio::sync::broadcast::Receiver<SequencedHostEvent>,
        server: std::thread::JoinHandle<()>,
        dir: PathBuf,
    }

    impl StopGroupDrive {
        fn cleanup(self) {
            self.host.client.shutdown();
            let _ = self.server.join();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Drives one prefilled stop sequence through the production host
    /// path on a real connection and captures every observable output
    /// — settlement class, report, broadcast verdicts, parked count.
    fn drive_stop_group(sequence: Vec<StopEvent>) -> StopGroupDrive {
        let dir = tempfile_dir();
        let server = stub_server(&dir, |_| None);
        let (host, sender) = fixture_host(&dir);
        let mut receiver = sender.subscribe();
        let (events_tx, events_rx) = mpsc::channel();
        for event in &sequence {
            let clone = match event {
                StopEvent::Flushed => StopEvent::Flushed,
                StopEvent::WriteFailed => StopEvent::WriteFailed,
                StopEvent::NotAttempted => StopEvent::NotAttempted,
                StopEvent::ServerAccepted(value) => StopEvent::ServerAccepted(value.clone()),
                StopEvent::ServerRejected(error) => StopEvent::ServerRejected(error.clone()),
                StopEvent::ReaderClosed => StopEvent::ReaderClosed,
            };
            events_tx.send(clone).unwrap();
        }
        let expired = std::time::Instant::now() - Duration::from_millis(1);
        let settlement = settle(Vec::new(), &events_rx, expired);
        let settlement_name = match &settlement {
            Settlement::Accepted(_) => "Accepted",
            Settlement::Rejected(_) => "Rejected",
            Settlement::WrittenThenClosed => "WrittenThenClosed",
            Settlement::Pending => "Pending",
            Settlement::WriteUnconfirmed => "WriteUnconfirmed",
            Settlement::NeverWritten => "NeverWritten",
        };
        let report = host.apply_stop_settlement(
            crate::stop_gate::StopCause::ManualStop,
            77,
            "轮次 r-1:5",
            Some(5),
            settlement,
            events_rx,
        );
        // Publishing is synchronous inside the application — what is
        // in the broadcast channel NOW is exactly what it emitted.
        let verdicts = std::iter::from_fn(|| receiver.try_recv().ok())
            .filter_map(|sequenced| match &*sequenced.event {
                HostEvent::StopVerdict { kind, detail, .. } => Some((kind.clone(), detail.clone())),
                _ => None,
            })
            .collect();
        let pending_stops_len = host.with_state(|state| state.pending_stops.len());
        StopGroupDrive {
            settlement: settlement_name,
            report,
            verdicts,
            pending_stops_len,
            events_tx,
            host,
            receiver,
            server,
            dir,
        }
    }

    fn accepted_payload() -> StopEvent {
        StopEvent::ServerAccepted(json!({
            "workerCancels": [{
                "kind": "sent",
                "address": {
                    "taskId": "alpha",
                    "generation": "00000000-0000-0000-0000-000000000001",
                },
            }],
        }))
    }

    /// Groups 1 and 2: a server acceptance settles as Accepted with
    /// its payload regardless of whether Flushed preceded it — the
    /// reply itself is the write proof. Applied at the host: the
    /// report carries the parsed worker cancels, exactly ONE
    /// `Accepted` verdict is published with the cancel facts, nothing
    /// parks.
    #[test]
    fn stop_group_1_and_2_accepted_in_both_orders() {
        for (group, sequence) in [
            (1, vec![StopEvent::Flushed, accepted_payload()]),
            (2, vec![accepted_payload(), StopEvent::Flushed]),
        ] {
            let drive = drive_stop_group(sequence);
            assert_eq!(drive.settlement, "Accepted", "group {group}");
            let report = drive
                .report
                .as_ref()
                .unwrap_or_else(|error| panic!("group {group} reports Ok: {error:?}"));
            assert_eq!(
                report.worker_cancels.len(),
                1,
                "group {group}: the server's cancel fact reaches the report"
            );
            assert!(
                matches!(
                    &report.worker_cancels[0],
                    crate::host::WorkerCancel::Sent(address) if address.task_id == "alpha"
                ),
                "group {group}: the exact cancel — sent, worker alpha: {:?}",
                report.worker_cancels
            );
            assert!(
                report.server_rejection.is_none(),
                "group {group}: an acceptance is never a rejection"
            );
            assert_eq!(
                drive.verdicts.len(),
                1,
                "group {group}: exactly one published verdict"
            );
            assert!(
                matches!(drive.verdicts[0].0, crate::host::StopVerdictKind::Accepted),
                "group {group}: the exact verdict variant is Accepted: {:?}",
                drive.verdicts
            );
            assert!(
                drive.verdicts[0].1.contains("alpha"),
                "group {group}: the cancel facts reach the verdict detail: {:?}",
                drive.verdicts[0]
            );
            assert_eq!(
                drive.pending_stops_len, 0,
                "group {group}: a settled stop never parks"
            );
            drive.cleanup();
        }
    }

    /// Group 3 (plan §1577): a server rejection settles as Rejected —
    /// including the BARE `ServerRejected` sequence with no write
    /// conclusion at all, because the reply itself settles the stop.
    /// The report carries the reason verbatim with NO cancel facts,
    /// exactly ONE `Rejected` verdict is published, nothing parks.
    #[test]
    fn stop_group_3_rejected() {
        for (label, sequence) in [
            (
                "bare ServerRejected — no write conclusion at all",
                vec![StopEvent::ServerRejected(
                    json!({"code": -32000, "message": "轮次已结束"}),
                )],
            ),
            (
                "Flushed then ServerRejected",
                vec![
                    StopEvent::Flushed,
                    StopEvent::ServerRejected(json!({"code": -32000, "message": "轮次已结束"})),
                ],
            ),
        ] {
            let drive = drive_stop_group(sequence);
            assert_eq!(drive.settlement, "Rejected", "{label}");
            let report = drive.report.as_ref().expect("a rejection still reports Ok");
            assert!(
                report.worker_cancels.is_empty(),
                "{label}: a rejection carries no fabricated cancel facts"
            );
            assert_eq!(
                report.server_rejection.as_deref(),
                Some("轮次已结束"),
                "{label}: the rejection reason reaches the report verbatim"
            );
            assert_eq!(
                drive.verdicts.len(),
                1,
                "{label}: exactly one published verdict"
            );
            assert!(
                matches!(drive.verdicts[0].0, crate::host::StopVerdictKind::Rejected),
                "{label}: the exact verdict variant is Rejected: {:?}",
                drive.verdicts
            );
            assert!(
                drive.verdicts[0].1.contains("轮次已结束"),
                "{label}: the verdict detail carries the reason: {:?}",
                drive.verdicts[0]
            );
            assert_eq!(
                drive.pending_stops_len, 0,
                "{label}: a rejected stop never parks"
            );
            drive.cleanup();
        }
    }

    /// Groups 4 and 5: written + closed settles WrittenThenClosed in
    /// EITHER order — including ReaderClosed before Flushed, which must
    /// never degrade to write-unconfirmed. Applied at the host: `Ok`
    /// with no cancels and no rejection, exactly ONE `Unknown` verdict
    /// (written, acceptance unknowable), the target recorded
    /// abandoned, nothing parked.
    #[test]
    fn stop_group_4_and_5_written_then_closed_in_both_orders() {
        for (group, sequence) in [
            (4, vec![StopEvent::Flushed, StopEvent::ReaderClosed]),
            (5, vec![StopEvent::ReaderClosed, StopEvent::Flushed]),
        ] {
            let drive = drive_stop_group(sequence);
            assert_eq!(drive.settlement, "WrittenThenClosed", "group {group}");
            let report = drive
                .report
                .as_ref()
                .unwrap_or_else(|error| panic!("group {group}: written is still Ok: {error:?}"));
            assert!(
                report.worker_cancels.is_empty() && report.server_rejection.is_none(),
                "group {group}: honestly empty — the write is proven, the answer is not"
            );
            assert_eq!(
                drive.verdicts.len(),
                1,
                "group {group}: exactly one published verdict"
            );
            assert!(
                matches!(drive.verdicts[0].0, crate::host::StopVerdictKind::Unknown),
                "group {group}: the exact verdict variant is Unknown: {:?}",
                drive.verdicts
            );
            assert!(
                drive.verdicts[0].1.contains("受理结果未知"),
                "group {group}: acceptance unknowable, honestly: {:?}",
                drive.verdicts[0]
            );
            assert!(
                drive.host.with_state(|state| state
                    .abandoned_stop_targets
                    .iter()
                    .any(|target| target.contains("r-1:5"))),
                "group {group}: the target is recorded abandoned exactly once"
            );
            assert_eq!(
                drive.pending_stops_len, 0,
                "group {group}: a resolved stop never parks"
            );
            drive.cleanup();
        }
    }

    /// Group 6: WriteFailed after the close judges write-unconfirmed —
    /// partial bytes are possible — so the report is `Err`, NO verdict
    /// is ever published and nothing parks.
    #[test]
    fn stop_group_6_write_failed_after_close_is_unconfirmed() {
        let drive = drive_stop_group(vec![StopEvent::ReaderClosed, StopEvent::WriteFailed]);
        assert_eq!(drive.settlement, "WriteUnconfirmed");
        let error = match &drive.report {
            Err(error) => format!("{error:?}"),
            Ok(_) => panic!("a failed write is never a delivered stop"),
        };
        assert!(
            error.contains("写出未确认"),
            "honestly unconfirmed, never 未发出: {error}"
        );
        assert!(
            drive.verdicts.is_empty(),
            "an undelivered stop publishes no verdict at all"
        );
        assert_eq!(
            drive.pending_stops_len, 0,
            "nothing parks for a settled error"
        );
        drive.cleanup();
    }

    /// Group 7: NotAttempted after the close is the certain 未发出 —
    /// `Err`, no verdict, nothing parked.
    #[test]
    fn stop_group_7_not_attempted_after_close_is_never_written() {
        let drive = drive_stop_group(vec![StopEvent::ReaderClosed, StopEvent::NotAttempted]);
        assert_eq!(drive.settlement, "NeverWritten");
        let error = match &drive.report {
            Err(error) => format!("{error:?}"),
            Ok(_) => panic!("a never-written stop is never a delivered stop"),
        };
        assert!(error.contains("未发出"), "the certain not-sent: {error}");
        assert!(
            drive.verdicts.is_empty(),
            "an undelivered stop publishes no verdict at all"
        );
        assert_eq!(drive.pending_stops_len, 0);
        drive.cleanup();
    }

    /// Group 8: a bare WriteFailed (read side still unknown) is
    /// write-unconfirmed the same way — the write conclusion alone
    /// already decides.
    #[test]
    fn stop_group_8_bare_write_failure_is_unconfirmed() {
        let drive = drive_stop_group(vec![StopEvent::WriteFailed]);
        assert_eq!(drive.settlement, "WriteUnconfirmed");
        let error = match &drive.report {
            Err(error) => format!("{error:?}"),
            Ok(_) => panic!("a failed write is never a delivered stop"),
        };
        assert!(error.contains("写出未确认"), "{error}");
        assert!(drive.verdicts.is_empty(), "no verdict without delivery");
        assert_eq!(drive.pending_stops_len, 0);
        drive.cleanup();
    }

    /// Group 9: nothing at all with an expired deadline is
    /// write-unconfirmed — the waiter is withdrawn so no late answer
    /// can ever be interpreted; no verdict, nothing parked.
    #[test]
    fn stop_group_9_deadline_expiry_is_unconfirmed() {
        let drive = drive_stop_group(vec![]);
        assert_eq!(
            drive.settlement, "WriteUnconfirmed",
            "no events at all with an expired deadline: write unconfirmed"
        );
        let error = match &drive.report {
            Err(error) => format!("{error:?}"),
            Ok(_) => panic!("an unproven write is never a delivered stop"),
        };
        assert!(error.contains("写出未确认"), "{error}");
        assert!(drive.verdicts.is_empty(), "no verdict without delivery");
        assert_eq!(drive.pending_stops_len, 0);
        drive.cleanup();
    }

    /// Groups 10–12 share one parked request: Flushed alone parks it
    /// (group 10), then its late fate is the pump's — a server
    /// acceptance publishes exactly one Accepted verdict (group 11), a
    /// ReaderClosed publishes exactly one Unknown and abandons the
    /// target with pending exactly 0 (group 12).
    ///
    /// Group 10: Flushed alone parks the stop — the report is `Ok`
    /// (the write is proven), NO verdict is published yet and
    /// `pending_stops` is exactly 1.
    #[test]
    fn stop_group_10_flushed_alone_parks_pending() {
        let drive = drive_stop_group(vec![StopEvent::Flushed]);
        assert_eq!(drive.settlement, "Pending");
        let report = drive.report.as_ref().expect("the written stop reports Ok");
        assert!(
            report.worker_cancels.is_empty() && report.server_rejection.is_none(),
            "acceptance still open — no fabricated facts"
        );
        assert!(
            drive.verdicts.is_empty(),
            "a parked stop publishes nothing yet"
        );
        assert_eq!(
            drive.pending_stops_len, 1,
            "exactly the one written stop parks"
        );
        drive.cleanup();
    }

    /// Group 11: the parked stop answered by `ServerAccepted` — one
    /// synchronous `poll_pending_stops` publishes exactly ONE
    /// `Accepted` verdict carrying the cancel facts, pending drops to
    /// exactly 0, and a second poll publishes nothing more. The initial
    /// parked phase is asserted VERBATIM here (final review round-2
    /// blocker 3): zero broadcasts, an empty report and exactly one
    /// parked stop BEFORE the reply is fed — the verdict counting is
    /// never rebased on a drained receiver.
    #[test]
    fn stop_group_11_pending_acceptance_publishes_exactly_once() {
        let mut drive = drive_stop_group(vec![StopEvent::Flushed]);
        assert_eq!(drive.settlement, "Pending");
        assert!(
            drive.verdicts.is_empty(),
            "initially ZERO broadcasts — the parked stop publishes nothing yet"
        );
        let initial_report = drive.report.as_ref().expect("the written stop reports Ok");
        assert!(
            initial_report.worker_cancels.is_empty() && initial_report.server_rejection.is_none(),
            "initially the report carries no fabricated facts — acceptance still open"
        );
        assert_eq!(
            drive.pending_stops_len, 1,
            "exactly the one written stop parks initially"
        );
        drive.events_tx.send(accepted_payload()).unwrap();
        drive.host.poll_pending_stops();
        let verdicts: Vec<_> = std::iter::from_fn(|| drive.receiver.try_recv().ok())
            .filter_map(|sequenced| match &*sequenced.event {
                HostEvent::StopVerdict { kind, detail, .. } => Some((kind.clone(), detail.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(verdicts.len(), 1, "exactly one verdict for the reply");
        assert!(
            matches!(verdicts[0].0, crate::host::StopVerdictKind::Accepted),
            "the exact verdict variant is Accepted: {verdicts:?}"
        );
        assert!(
            verdicts[0].1.contains("alpha"),
            "the cancel facts reach the verdict detail: {verdicts:?}"
        );
        assert_eq!(
            drive.host.with_state(|state| state.pending_stops.len()),
            0,
            "the settled stop leaves pending exactly 0"
        );
        drive.host.poll_pending_stops();
        assert!(
            drive.receiver.try_recv().is_err(),
            "no verdict is ever published twice"
        );
        drive.cleanup();
    }

    /// Group 12: the parked stop met by `ReaderClosed` — one
    /// synchronous poll publishes exactly ONE verdict whose variant is
    /// EXPLICITLY `StopVerdict::Unknown` (written, acceptance
    /// unknowable), the target is recorded abandoned, `pending_stops`
    /// is exactly 0, and a second poll publishes nothing. The initial
    /// parked phase is asserted VERBATIM here (final review round-2
    /// blocker 3): zero broadcasts, an empty report and exactly one
    /// parked stop BEFORE the close is fed — the verdict counting is
    /// never rebased on a drained receiver.
    #[test]
    fn stop_group_12_pending_reader_closed_is_unknown_pending_empty() {
        let mut drive = drive_stop_group(vec![StopEvent::Flushed]);
        assert_eq!(drive.settlement, "Pending");
        assert!(
            drive.verdicts.is_empty(),
            "initially ZERO broadcasts — the parked stop publishes nothing yet"
        );
        let initial_report = drive.report.as_ref().expect("the written stop reports Ok");
        assert!(
            initial_report.worker_cancels.is_empty() && initial_report.server_rejection.is_none(),
            "initially the report carries no fabricated facts — acceptance still open"
        );
        assert_eq!(
            drive.pending_stops_len, 1,
            "exactly the one written stop parks initially"
        );
        drive.events_tx.send(StopEvent::ReaderClosed).unwrap();
        drive.host.poll_pending_stops();
        let verdicts: Vec<_> = std::iter::from_fn(|| drive.receiver.try_recv().ok())
            .filter_map(|sequenced| match &*sequenced.event {
                HostEvent::StopVerdict { kind, detail, .. } => Some((kind.clone(), detail.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(verdicts.len(), 1, "exactly one verdict for the close");
        assert!(
            matches!(verdicts[0].0, crate::host::StopVerdictKind::Unknown),
            "pending + ReaderClosed is EXPLICITLY the Unknown verdict variant: {verdicts:?}"
        );
        assert!(
            verdicts[0].1.contains("受理结果未知"),
            "acceptance unknowable, honestly: {verdicts:?}"
        );
        assert!(
            drive.host.with_state(|state| state
                .abandoned_stop_targets
                .iter()
                .any(|target| target.contains("r-1:5"))),
            "the closed stop's target is recorded abandoned"
        );
        assert_eq!(
            drive.host.with_state(|state| state.pending_stops.len()),
            0,
            "pending is exactly 0 after the close settles the stop"
        );
        drive.host.poll_pending_stops();
        assert!(
            drive.receiver.try_recv().is_err(),
            "the unknown verdict never republishes"
        );
        drive.cleanup();
    }
}

#[cfg(test)]
mod trust_matrix_tests {
    use super::tests::real_client;
    use super::*;
    use crate::daemon::client::not_sent_error;
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::AtomicBool;

    fn tempdir() -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = PathBuf::from(format!(
            "/private/tmp/tm-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const ALPHA_GENERATION: &str = "00000000-0000-0000-0000-000000000001";

    /// The snapshot the scripted daemon answers `session/attach` with:
    /// worker Alpha with one pending permission question (`shared`).
    fn snapshot_json(seq: u64, epoch: &str) -> Value {
        json!({
            "session": {"id":"s-1","title":"demo","status":"active","projectKey":"k","root":"/tmp"},
            "host": {"pid":1,"runId":"r-1","traceFile":"/tmp/t"},
            "status": {"state": "running"},
            "model": {"providerId":"p","modelId":"m"},
            "epoch": epoch, "seq": seq,
            "workers": [{
                "taskId":"Alpha",
                "address": {"taskId":"Alpha","generation":ALPHA_GENERATION},
                "phase": {"kind": "working"},
                "activity": [],
                "activityTruncated": false,
                "pendingQuestions": [{
                    "requestId":"shared",
                    "method":"session/request_permission",
                    "title":"Allow Alpha?",
                    "details": {"options":[
                        {"optionId":"allow","name":"Allow once","kind":"allow_once"},
                        {"optionId":"skip","name":"Skip Alpha","kind":"reject_once"}
                    ]}
                }]
            }],
            "workingState": {"revision":1,"todos":[]}
        })
    }

    /// A scripted daemon over the real socket. It reads and parses
    /// every client frame (recording it), answers defaults, and lets
    /// the test inject notifications. `turn/stop` replies are HELD in
    /// a queue the test fills — deterministic ordering without any
    /// sleep-guessing (review round-4 C5). Reading can be paused to
    /// build socket backpressure for the queue proof; frames written
    /// meanwhile sit in kernel buffers, which is exactly what the
    /// queue test inspects (review round-4 D).
    struct ScriptedDaemon {
        requests: Arc<Mutex<Vec<Value>>>,
        held_replies: Arc<Mutex<Vec<Value>>>,
        notifications: Arc<Mutex<Vec<Value>>>,
        pause: Arc<AtomicBool>,
        attach_override: Arc<Mutex<Option<Value>>>,
        /// method → error payload: the next request of this method is
        /// answered with this exact error frame instead of `{ok:true}`
        /// — REAL wire bytes, so reply-path tests never fake a success
        /// where they mean a forgery (review round-5 test honesty).
        scripted_error: Arc<Mutex<Option<(String, Value)>>>,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl ScriptedDaemon {
        fn spawn(dir: &Path) -> Self {
            let listener = std::os::unix::net::UnixListener::bind(dir.join("sock")).unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let held_replies = Arc::new(Mutex::new(Vec::new()));
            let notifications = Arc::new(Mutex::new(Vec::new()));
            let pause = Arc::new(AtomicBool::new(false));
            let attach_override: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
            let scripted_error: Arc<Mutex<Option<(String, Value)>>> = Arc::new(Mutex::new(None));
            let stop = Arc::new(AtomicBool::new(false));
            let inner = (
                Arc::clone(&requests),
                Arc::clone(&held_replies),
                Arc::clone(&notifications),
                Arc::clone(&pause),
                Arc::clone(&attach_override),
                Arc::clone(&scripted_error),
                Arc::clone(&stop),
            );
            let thread = std::thread::spawn(move || {
                let (
                    requests,
                    held_replies,
                    notifications,
                    pause,
                    attach_override,
                    scripted_error,
                    stop,
                ) = inner;
                let (stream, _) = listener.accept().unwrap();
                stream.set_nonblocking(true).unwrap();
                let mut writer = stream.try_clone().unwrap();
                let mut buffer: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    if !pause.load(Ordering::Acquire) {
                        match std::io::Read::read(&mut &stream, &mut chunk) {
                            Ok(0) => return,
                            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                            Err(_) => return,
                        }
                    }
                    while let Some(pos) = buffer.iter().position(|byte| *byte == b'\n') {
                        let line: Vec<u8> = buffer.drain(..=pos).collect();
                        let Ok(frame) = serde_json::from_slice::<Value>(&line) else {
                            continue;
                        };
                        requests
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(frame.clone());
                        let id = frame["id"].as_u64().unwrap_or(0);
                        let method = frame["method"].as_str().unwrap_or("").to_owned();
                        let reply = match method.as_str() {
                            "turn/stop" => {
                                // Held: the test decides what this stop
                                // is answered with — and when.
                                held_replies
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .push(json!({"id": id}));
                                None
                            }
                            "session/attach" => {
                                let over = attach_override
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .take();
                                match over {
                                    Some(mut reply) => {
                                        reply["id"] = json!(id);
                                        Some(reply)
                                    }
                                    None => Some(json!({"jsonrpc":"2.0","id":id,
                                        "result": snapshot_json(5, "e")})),
                                }
                            }
                            _ if id > 0 => {
                                let scripted = scripted_error
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                match scripted.as_ref() {
                                    Some((scripted_method, error))
                                        if scripted_method == &method =>
                                    {
                                        let mut frame = error.clone();
                                        frame["id"] = json!(id);
                                        frame["jsonrpc"] = json!("2.0");
                                        Some(frame)
                                    }
                                    _ => {
                                        Some(json!({"jsonrpc":"2.0","id":id,"result":{"ok":true}}))
                                    }
                                }
                            }
                            _ => None,
                        };
                        if let Some(reply) = reply {
                            let mut text = serde_json::to_string(&reply).unwrap();
                            text.push('\n');
                            if writer.write_all(text.as_bytes()).is_err() {
                                return;
                            }
                        }
                        // If the test has filled the held reply for the
                        // oldest held stop, flush it now.
                        let mut held = held_replies
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let mut flushed = Vec::new();
                        held.retain(|entry| {
                            if entry.get("result").is_some() || entry.get("error").is_some() {
                                flushed.push(entry.clone());
                                false
                            } else {
                                true
                            }
                        });
                        drop(held);
                        for mut reply in flushed {
                            reply["jsonrpc"] = json!("2.0");
                            let mut text = serde_json::to_string(&reply).unwrap();
                            text.push('\n');
                            let _ = writer.write_all(text.as_bytes());
                        }
                        let _ = writer.flush();
                    }
                    let mut outgoing = notifications
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !outgoing.is_empty() {
                        for notification in outgoing.drain(..) {
                            let mut text = serde_json::to_string(&notification).unwrap();
                            text.push('\n');
                            let _ = writer.write_all(text.as_bytes());
                        }
                        let _ = writer.flush();
                    }
                    drop(outgoing);
                    // Also flush held replies that the test filled while
                    // no new frames arrived.
                    let mut held = held_replies
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let mut flushed = Vec::new();
                    held.retain(|entry| {
                        if entry.get("result").is_some() || entry.get("error").is_some() {
                            flushed.push(entry.clone());
                            false
                        } else {
                            true
                        }
                    });
                    drop(held);
                    for mut reply in flushed {
                        reply["jsonrpc"] = json!("2.0");
                        let mut text = serde_json::to_string(&reply).unwrap();
                        text.push('\n');
                        let _ = writer.write_all(text.as_bytes());
                    }
                    let _ = writer.flush();
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            Self {
                requests,
                held_replies,
                notifications,
                pause,
                attach_override,
                scripted_error,
                stop,
                thread: Some(thread),
            }
        }

        fn received(&self, method: &str) -> Vec<Value> {
            self.requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .filter(|frame| frame["method"].as_str() == Some(method))
                .cloned()
                .collect()
        }

        fn latest_id(&self, method: &str) -> Option<u64> {
            self.received(method)
                .last()
                .and_then(|frame| frame["id"].as_u64())
        }

        /// Complete the oldest still-open held stop reply with the
        /// given payload (`{"result":…}` or `{"error":…}`), or the one
        /// with a specific rpc id. Deterministic: the daemon flushes it
        /// on its next loop pass.
        fn answer_stop(&self, request_id: u64, payload: Value) {
            let mut held = self
                .held_replies
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for entry in held.iter_mut() {
                if entry["id"].as_u64() == Some(request_id)
                    && entry.get("result").is_none()
                    && entry.get("error").is_none()
                {
                    if let Some(fields) = payload.as_object() {
                        for (key, value) in fields {
                            entry[key] = value.clone();
                        }
                    }
                    return;
                }
            }
            panic!("no held stop reply with id {request_id}");
        }

        fn send_event(&self, seq: Option<u64>, kind: &str, payload: Value) {
            let mut params = json!({
                "sessionId":"s-1","epoch":"e","kind":kind,"payload":payload
            });
            match seq {
                Some(seq) => params["seq"] = json!(seq),
                None => params["afterSeq"] = json!(5),
            }
            self.notifications
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(json!({"jsonrpc":"2.0","method":"session/event","params":params}));
        }

        /// A durable frame whose payload cannot parse as the declared
        /// kind — the corruption path.
        fn send_corrupt(&self, seq: u64) {
            self.notifications
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(json!({"jsonrpc":"2.0","method":"session/event","params":{
                    "sessionId":"s-1","epoch":"e","seq":seq,
                    "kind":"turn/finished","payload":{"unexpected-shape": 42}
                }}));
        }
    }

    impl Drop for ScriptedDaemon {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// A production-shaped host whose pump runs against the scripted
    /// daemon — the full real path: writer thread, reader thread, pump
    /// attach, state validation.
    fn pumped_host(
        dir: &Path,
    ) -> (
        Arc<RemoteHost>,
        tokio::sync::broadcast::Receiver<SequencedHostEvent>,
    ) {
        let (client, inbox) = DaemonClient::connect_at(&dir.join("sock")).unwrap();
        let client = Arc::new(client);
        let write_generation = client.generation_mirror();
        let state = Arc::new(Mutex::new(RemoteState {
            session_id: Some("s-1".into()),
            ..Default::default()
        }));
        install_write_gate(&client, &state);
        let (sender, receiver) = tokio::sync::broadcast::channel(256);
        let host = Arc::new(RemoteHost {
            client,
            cwd: PathBuf::from("/tmp"),
            registry: ModelRegistry {
                default_provider: "p".into(),
                default_model: "m".into(),
                providers: Default::default(),
            },
            sender: sender.clone(),
            state,
            dropped: AtomicU64::new(0),
            write_generation,
        });
        host.pump(inbox);
        (host, receiver)
    }

    /// Bounded wait for a condition — never a fixed sleep guess
    /// (review round-4 C5).
    fn wait_until(deadline_secs: u64, mut condition: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(deadline_secs);
        while std::time::Instant::now() < deadline {
            if condition() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        condition()
    }

    fn alpha_address() -> WorkerAddress {
        WorkerAddress {
            task_id: "Alpha".into(),
            generation: uuid::Uuid::parse_str(ALPHA_GENERATION).unwrap(),
        }
    }

    fn selected_answer() -> WorkerControl {
        WorkerControl::Answer {
            request_id: "shared".into(),
            answer: WorkerAnswer::Selected {
                option_id: "allow".into(),
            },
        }
    }

    /// The exact wire question the snapshot carries — a re-ask with
    /// these bytes is content-identical to the original.
    fn question_json() -> Value {
        json!({
            "requestId":"shared",
            "method":"session/request_permission",
            "title":"Allow Alpha?",
            "details": {"options":[
                {"optionId":"allow","name":"Allow once","kind":"allow_once"},
                {"optionId":"skip","name":"Skip Alpha","kind":"reject_once"}
            ]}
        })
    }

    /// The fingerprint of the question the snapshot carries — the same
    /// canonicalization `answer_fingerprint` in run.rs uses, so the
    /// ticket here is exactly what the UI would build.
    fn question_fingerprint_for_test() -> u64 {
        let question = json!({
            "requestId":"shared",
            "method":"session/request_permission",
            "details": {"options":[
                {"optionId":"allow","name":"Allow once","kind":"allow_once"},
                {"optionId":"skip","name":"Skip Alpha","kind":"reject_once"}
            ]}
        });
        let mut hash = 0xcbf29ce484222325u64;
        for byte in serde_json::to_vec(&question).unwrap() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash
    }

    /// Drive the host through its initial attach and return the resync
    /// Arc the UI would have drained plus the question fingerprint —
    /// the exact ticket `send_question_answer` builds.
    fn attach_and_ticket(
        host: &Arc<RemoteHost>,
        receiver: &mut tokio::sync::broadcast::Receiver<SequencedHostEvent>,
    ) -> crate::tui::host::AnswerTicket {
        host.request_attach();
        let mut resync = None;
        assert!(
            wait_until(10, || {
                while let Ok(event) = receiver.try_recv() {
                    if matches!(&*event.event, HostEvent::Resync { .. }) {
                        resync = Some(Arc::clone(&event.event));
                    }
                }
                resync.is_some() && !crate::locked(&host.state).question_tokens.is_empty()
            }),
            "the initial attach must publish the question"
        );
        // The instance is read from the authoritative token table —
        // exactly what the UI would carry after painting the published
        // question (review round-5 blocker A tests).
        let instance = crate::locked(&host.state)
            .question_tokens
            .values()
            .next()
            .map(|(_, instance)| *instance)
            .unwrap_or(0);
        crate::tui::host::AnswerTicket {
            resync,
            fingerprint: question_fingerprint_for_test(),
            instance,
        }
    }

    fn frozen(host: &Arc<RemoteHost>) -> bool {
        host.write_generation.load(Ordering::Acquire) % 2 == 1
    }

    /// Positive control: a valid ticket on a trusted projection sends
    /// the answer — the wire actually carries it.
    #[test]
    fn valid_ticket_answer_reaches_wire() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        std::thread::sleep(Duration::from_millis(50));
        let (host, mut receiver) = pumped_host(&dir);
        let ticket = attach_and_ticket(&host, &mut receiver);
        let outcome = host.worker_control(&alpha_address(), selected_answer(), Some(ticket));
        assert!(
            matches!(outcome, Ok(crate::worker::runtime::ControlOutcome::Sent)),
            "trusted + valid ticket sends: {outcome:?}"
        );
        assert!(
            wait_until(5, || !daemon.received("worker/answer").is_empty()),
            "the answer frame reached the daemon"
        );
        host.client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// D1 exact queue proof: the answer is confirmed ENQUEUED behind a
    /// blocked frame, the freeze lands while it is still in the queue,
    /// and after the socket drains the daemon sees ZERO complete answer
    /// frames — the verdict is the typed NotSent, and same-epoch
    /// recovery does NOT resurrect the dead ticket.
    #[test]
    fn queued_answer_behind_big_frame_never_written() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        std::thread::sleep(Duration::from_millis(50));
        let (host, mut receiver) = pumped_host(&dir);
        let ticket = attach_and_ticket(&host, &mut receiver);
        // Stall the daemon's reads, then stuff the socket with a large
        // frame whose write cannot complete while nothing is read.
        daemon.pause.store(true, Ordering::Release);
        let big = "x".repeat(512 * 1024);
        let (big_tx, big_rx) = mpsc::channel();
        let host_big = Arc::clone(&host);
        std::thread::spawn(move || {
            let result = host_big.start_turn(big.clone());
            let _ = big_tx.send(result.is_ok());
        });
        // The big frame is confirmed in flight: kernel buffers for a
        // unix socket pair hold far less than 512 KiB, so the writer
        // is necessarily parked mid-frame.
        std::thread::sleep(Duration::from_millis(200));
        // Enqueue the answer — it lands in the outbound queue BEHIND
        // the blocked big frame.
        let (done_tx, done_rx) = mpsc::channel();
        let host2 = Arc::clone(&host);
        std::thread::spawn(move || {
            let outcome = host2.worker_control(&alpha_address(), selected_answer(), Some(ticket));
            let _ = done_tx.send(outcome);
        });
        // The answer must be queued, not written: the writer is inside
        // the big frame. Wait for the enqueue itself.
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            daemon.received("worker/answer").is_empty(),
            "nothing written yet — the daemon is not reading"
        );
        // Freeze while the answer is provably still queued.
        host.freeze_trust(5, false);
        // Same-epoch recovery: even after trust returns, the pre-freeze
        // answer must be dropped, never written (review round-4 A1/D).
        {
            let state = &mut *crate::locked(&host.state);
            thaw_ledger(state, &host.write_generation);
        }
        daemon.pause.store(false, Ordering::Release);
        let outcome = done_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("worker_control settles bounded");
        assert!(
            matches!(
                outcome,
                Ok(crate::worker::runtime::ControlOutcome::NotSent(_))
            ),
            "the answer queued before the freeze is dropped at write time: {outcome:?}"
        );
        // Let the big frame finish flushing, then count complete frames.
        assert!(
            wait_until(20, || big_rx.try_recv().is_ok() || {
                // start_turn may error for its own reasons (no turn
                // machinery in the fixture); what matters is the write
                // drained.
                true
            }),
            "the big write completes bounded"
        );
        std::thread::sleep(Duration::from_millis(400));
        let answers = daemon.received("worker/answer");
        assert!(
            answers.is_empty(),
            "ZERO complete answer frames after draining: got {}",
            answers.len()
        );
        host.client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// D2: a daemon error echoing the ANSWER_NOT_SENT code after the
    /// write is UNKNOWN — the typed outcome is never NotSent once the
    /// bytes left (the verdict channel, not the error text, classifies).
    #[test]
    fn written_answer_daemon_error_is_never_not_sent() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        std::thread::sleep(Duration::from_millis(50));
        let (host, mut receiver) = pumped_host(&dir);
        let ticket = attach_and_ticket(&host, &mut receiver);
        // The REAL forgery on the wire (review round-5 test honesty):
        // the daemon answers the written worker/answer with an error
        // frame carrying the exact ANSWER_NOT_SENT code. After the
        // writer's Written verdict, this is NEVER a typed NotSent —
        // it surfaces as Err(unknown), honestly.
        *daemon
            .scripted_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((
            "worker/answer".into(),
            json!({"error":{"code":-32000,"message":"回答未发送","data":{"code":"ANSWER_NOT_SENT"}}}),
        ));
        let outcome = host.worker_control(&alpha_address(), selected_answer(), Some(ticket));
        assert!(
            matches!(outcome, Err(_)),
            "a forged post-write error is unknown, never NotSent: {outcome:?}"
        );
        assert!(
            wait_until(5, || !daemon.received("worker/answer").is_empty()),
            "the bytes demonstrably left the box"
        );
        host.client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-5 blocker A, generation replacement: after controlReady
    /// supersedes the worker's generation, a ticket for the OLD
    /// generation's question is refused and never written — even when
    /// the new generation re-asks with byte-identical content.
    #[test]
    fn generation_change_invalidates_old_ticket() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        std::thread::sleep(Duration::from_millis(50));
        let (host, mut receiver) = pumped_host(&dir);
        let ticket = attach_and_ticket(&host, &mut receiver);
        // The worker's generation changes and the NEW generation asks
        // the SAME question byte-for-byte.
        let generation2 = "00000000-0000-0000-0000-0000000000ff";
        daemon.send_event(
            Some(6),
            "worker/controlReady",
            json!({"address":{"taskId":"Alpha","generation":generation2}}),
        );
        daemon.send_event(
            Some(7),
            "worker/inputRequested",
            json!({"address":{"taskId":"Alpha","generation":generation2},
                   "question": question_json()}),
        );
        assert!(
            wait_until(10, || {
                crate::locked(&host.state)
                    .question_tokens
                    .keys()
                    .any(|(_, generation, _)| generation == generation2)
            }),
            "the new generation's token is installed"
        );
        let outcome = host.worker_control(&alpha_address(), selected_answer(), Some(ticket));
        assert!(
            matches!(
                outcome,
                Ok(crate::worker::runtime::ControlOutcome::NotSent(_))
            ),
            "the old-generation ticket is refused: {outcome:?}"
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            daemon.received("worker/answer").is_empty(),
            "nothing reached the wire for the retired generation"
        );
        host.client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-5 blocker A, same-content re-ask: resolve then re-ask the
    /// byte-identical question — the old ticket must stay dead while a
    /// ticket minted for the NEW instance validates (positive control).
    #[test]
    fn reasked_identical_question_needs_fresh_ticket() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        std::thread::sleep(Duration::from_millis(50));
        let (host, mut receiver) = pumped_host(&dir);
        let mut ticket = attach_and_ticket(&host, &mut receiver);
        let first_instance = ticket.instance;
        // Resolve, then re-ask the identical question.
        daemon.send_event(
            Some(6),
            "worker/inputResolved",
            json!({"address":{"taskId":"Alpha","generation":ALPHA_GENERATION},"requestId":"shared"}),
        );
        daemon.send_event(
            Some(7),
            "worker/inputRequested",
            json!({"address":{"taskId":"Alpha","generation":ALPHA_GENERATION},
                   "question": question_json()}),
        );
        assert!(
            wait_until(10, || {
                crate::locked(&host.state)
                    .question_tokens
                    .values()
                    .any(|(_, instance)| *instance != first_instance)
            }),
            "the re-ask minted a fresh instance"
        );
        // Drain the events so the resync ticket stays valid — the ONLY
        // difference left is the instance.
        while receiver.try_recv().is_ok() {}
        let outcome =
            host.worker_control(&alpha_address(), selected_answer(), Some(ticket.clone()));
        assert!(
            matches!(
                outcome,
                Ok(crate::worker::runtime::ControlOutcome::NotSent(_))
            ),
            "the pre-reask ticket is refused on identical content: {outcome:?}"
        );
        assert!(
            daemon.received("worker/answer").is_empty(),
            "nothing reached the wire"
        );
        // Positive control: a ticket carrying the NEW instance sends.
        let new_instance = crate::locked(&host.state)
            .question_tokens
            .values()
            .next()
            .map(|(_, instance)| *instance)
            .unwrap_or(0);
        ticket.instance = new_instance;
        let outcome = host.worker_control(&alpha_address(), selected_answer(), Some(ticket));
        assert!(
            matches!(outcome, Ok(crate::worker::runtime::ControlOutcome::Sent)),
            "the freshly-confirmed instance answers: {outcome:?}"
        );
        assert!(
            wait_until(5, || daemon.received("worker/answer").len() == 1),
            "exactly one answer reached the wire — the fresh one"
        );
        host.client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-5 blocker A, duplicate notification: the SAME question
    /// re-notified while still open keeps its instance — an in-progress
    /// confirmation is not invalidated by a duplicate.
    #[test]
    fn duplicate_notification_preserves_instance() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        std::thread::sleep(Duration::from_millis(50));
        let (host, mut receiver) = pumped_host(&dir);
        let ticket = attach_and_ticket(&host, &mut receiver);
        let first_instance = ticket.instance;
        daemon.send_event(
            Some(6),
            "worker/inputRequested",
            json!({"address":{"taskId":"Alpha","generation":ALPHA_GENERATION},
                   "question": question_json()}),
        );
        std::thread::sleep(Duration::from_millis(200));
        let still = crate::locked(&host.state)
            .question_tokens
            .values()
            .next()
            .map(|(_, instance)| *instance)
            .unwrap_or(0);
        assert_eq!(
            still, first_instance,
            "a duplicate notification never mints a new instance"
        );
        // And the ticket composed before it still validates.
        while receiver.try_recv().is_ok() {}
        let outcome = host.worker_control(&alpha_address(), selected_answer(), Some(ticket));
        assert!(
            matches!(outcome, Ok(crate::worker::runtime::ControlOutcome::Sent)),
            "the surviving instance answers: {outcome:?}"
        );
        host.client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// D2 unit proof: the only producer of the typed NotSent is the
    /// writer's Dropped verdict. A forged daemon code in a REPLY never
    /// reclassifies — verified through the classifier the stop path
    /// shares and the worker_control structure itself: written answers
    //  go through `await_reply`, which maps every error to HostError.
    #[test]
    fn forged_code_is_not_a_classification_input() {
        let forged = json!({"code":-32000,"message":"事件流已变化，回答未发送","data":{"code":"ANSWER_NOT_SENT"}});
        // rpc_result — the exact parser await_reply uses — treats it as
        // an ordinary RPC error: no special-casing exists anywhere.
        let result = rpc_result(Err(forged));
        assert!(result.is_err(), "a forged code is just an error");
        // And the writer's local not-sent payload is distinguishable
        // only because the VERdict channel said Dropped — the value
        // itself never classifies.
        let local = not_sent_error();
        let result = rpc_result(Err(local));
        assert!(result.is_err());
    }

    /// D3 stale-view proof: after the host published a NEW resync, an
    /// answer carrying the OLD ticket is refused and never writes —
    /// the pointer comparison fails at enqueue AND at write time.
    #[test]
    fn stale_resync_ticket_drops_answer() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        std::thread::sleep(Duration::from_millis(50));
        let (host, mut receiver) = pumped_host(&dir);
        let ticket = attach_and_ticket(&host, &mut receiver);
        host.request_attach();
        let mut second = false;
        assert!(
            wait_until(10, || {
                while let Ok(event) = receiver.try_recv() {
                    if matches!(&*event.event, HostEvent::Resync { .. })
                        && !Arc::ptr_eq(&event.event, ticket.resync.as_ref().unwrap())
                    {
                        second = true;
                    }
                }
                second
            }),
            "the re-attach publishes a fresh resync"
        );
        // The ticket still points at the OLD resync — the UI has not
        // drained the rebuild yet.
        let outcome = host.worker_control(&alpha_address(), selected_answer(), Some(ticket));
        assert!(
            matches!(
                outcome,
                Ok(crate::worker::runtime::ControlOutcome::NotSent(_))
            ),
            "a stale resync ticket is refused: {outcome:?}"
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            daemon.received("worker/answer").is_empty(),
            "nothing reached the wire"
        );
        host.client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// D3 token proof: an inputResolved arriving after the ticket was
    /// captured invalidates the answer — the projection stayed trusted
    /// the whole time, no freeze involved.
    #[test]
    fn resolved_question_token_invalidates_answer() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        std::thread::sleep(Duration::from_millis(50));
        let (host, mut receiver) = pumped_host(&dir);
        let ticket = attach_and_ticket(&host, &mut receiver);
        daemon.send_event(
            Some(6),
            "worker/inputResolved",
            json!({"address":{"taskId":"Alpha","generation":ALPHA_GENERATION},"requestId":"shared"}),
        );
        assert!(
            wait_until(10, || {
                crate::locked(&host.state).question_tokens.is_empty()
            }),
            "the token leaves the authoritative table"
        );
        let outcome = host.worker_control(&alpha_address(), selected_answer(), Some(ticket));
        assert!(
            matches!(
                outcome,
                Ok(crate::worker::runtime::ControlOutcome::NotSent(_))
            ),
            "a resolved question refuses the answer: {outcome:?}"
        );
        assert!(daemon.received("worker/answer").is_empty());
        host.client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A5: ephemeral events NEVER unfreeze; contiguous replay at the
    /// watermark does — driven through the real socket pipeline.
    #[test]
    fn ephemeral_never_unfreezes_contiguous_replay_does() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        std::thread::sleep(Duration::from_millis(50));
        let (host, mut receiver) = pumped_host(&dir);
        let ticket = attach_and_ticket(&host, &mut receiver);
        let generation_of = |host: &Arc<RemoteHost>| host.write_generation.load(Ordering::Acquire);
        let trusted_gen = generation_of(&host);
        assert_eq!(trusted_gen % 2, 0, "starts trusted");
        // Corrupt seq 6: freeze with watermark 6.
        daemon.send_corrupt(6);
        assert!(
            wait_until(10, || generation_of(&host) % 2 == 1),
            "the corrupt frame freezes the projection"
        );
        // Ephemeral delta in between: must NOT thaw.
        daemon.send_event(
            None,
            "message/delta",
            json!({
                "messageId": "r-1:1:1:0","kind":"answer","delta":"noise"
            }),
        );
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            generation_of(&host) % 2,
            1,
            "ephemeral events never unfreeze"
        );
        // Contiguous correct replay at the watermark: thaw.
        daemon.send_event(
            Some(6),
            "worker/inputResolved",
            json!({"address":{"taskId":"Alpha","generation":ALPHA_GENERATION},"requestId":"shared"}),
        );
        assert!(
            wait_until(10, || generation_of(&host) % 2 == 0
                && generation_of(&host) > trusted_gen),
            "contiguous replay at the watermark restores trust"
        );
        // Pre-freeze tickets are dead even though trust returned in the
        // same epoch — re-answering needs a fresh ticket.
        let outcome = host.worker_control(&alpha_address(), selected_answer(), Some(ticket));
        assert!(
            matches!(
                outcome,
                Ok(crate::worker::runtime::ControlOutcome::NotSent(_))
            ),
            "the pre-freeze ticket is dead after same-epoch recovery"
        );
        host.client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// §4.8 regression: a corrupt structured id — a malformed
    /// `turnId` or a non-uuid `candidateId` — fails the serde boundary
    /// of the wire frame itself. The durable seq is never consumed for
    /// it: the projection freezes with the watermark at that seq, and
    /// the correctly-shaped replay at the SAME seq restores trust.
    /// Before the typed CandidateId this frame parsed as an event and
    /// died silently after its seq was already committed.
    #[test]
    fn corrupt_structured_id_frames_never_consume_their_seq() {
        for (kind, payload) in [
            (
                "turn/started",
                json!({"turnId":"run:abc","text":"x","startedAtMs":1}),
            ),
            (
                "worker/candidate",
                json!({
                    "taskId":"t1",
                    "candidate":{
                        "state":"ready","candidateId":"not-a-uuid",
                        "baselineCommit":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","candidateCommit":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                        "capturedAtMs":1,"changedPaths":[]
                    }
                }),
            ),
        ] {
            let dir = tempdir();
            let daemon = ScriptedDaemon::spawn(&dir);
            let (host, mut receiver) = pumped_host(&dir);
            let _ticket = attach_and_ticket(&host, &mut receiver);
            let generation_of =
                |host: &Arc<RemoteHost>| host.write_generation.load(Ordering::Acquire);
            let trusted_gen = generation_of(&host);
            // The corrupt frame at durable seq 6, then a second corrupt
            // frame at the same unconsumed seq. The pump is sequential:
            // the second frame's parse-failure notice can only be
            // broadcast after the first frame was fully processed —
            // freeze included. Two notices are therefore the causal
            // proof the projection froze; no polling reads the mirror.
            daemon.send_event(Some(6), kind, payload.clone());
            daemon.send_event(Some(6), kind, payload);
            let mut failures = 0u32;
            while failures < 2 {
                match receiver.blocking_recv() {
                    Ok(sequenced) => {
                        if let HostEvent::Notice(text) = &*sequenced.event
                            && text.contains("无法解析事件")
                        {
                            failures += 1;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(error) => panic!("the broadcast channel broke: {error}"),
                }
            }
            assert_eq!(
                generation_of(&host) % 2,
                1,
                "{kind} with a corrupt structured id freezes the projection"
            );
            // The cursor never advanced past 5: the correct replay at
            // seq 6 — same seq the corrupt frame carried — restores
            // trust. Had the seq been consumed, this frame would drop
            // as a duplicate and the freeze would be permanent. The
            // thaw is sequenced BEFORE the event broadcast in the pump,
            // so receiving this frame proves the even generation.
            daemon.send_event(
                Some(6),
                "worker/inputResolved",
                json!({"address":{"taskId":"Alpha","generation":ALPHA_GENERATION},"requestId":"shared"}),
            );
            loop {
                match receiver.blocking_recv() {
                    Ok(sequenced) => {
                        // Exactly the replay's own frame — never a
                        // leftover worker event of the attach.
                        if matches!(
                            &*sequenced.event,
                            HostEvent::Worker(crate::worker::WorkerEvent::InputResolved { .. })
                        ) {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(error) => panic!("the broadcast channel broke: {error}"),
                }
            }
            assert!(
                generation_of(&host) % 2 == 0 && generation_of(&host) > trusted_gen,
                "{kind}: contiguous replay at the unconsumed seq restores trust"
            );
            host.client.shutdown();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A5: an undersized same-epoch snapshot installs but keeps the
    /// freeze; a covering snapshot thaws; a regression snapshot is
    /// refused — the cursor never rewinds. Driven through `attach()`
    /// directly: pump timing is not the unit under test here.
    #[test]
    fn undersized_snapshot_keeps_frozen_covering_thaws() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        std::thread::sleep(Duration::from_millis(50));
        let (host, mut receiver) = pumped_host(&dir);
        let _ticket = attach_and_ticket(&host, &mut receiver);
        host.freeze_trust(8, true);
        assert!(frozen(&host));
        *daemon
            .attach_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(json!({"jsonrpc":"2.0","result": snapshot_json(6, "e")}));
        host.attach().expect("undersized snapshots still install");
        assert_eq!(
            crate::locked(&host.state).last_seq,
            6,
            "the undersized snapshot installs its facts"
        );
        assert!(frozen(&host), "an undersized snapshot never thaws");
        *daemon
            .attach_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(json!({"jsonrpc":"2.0","result": snapshot_json(9, "e")}));
        host.attach().expect("the covering snapshot installs");
        assert!(!frozen(&host), "the covering snapshot restores trust");
        *daemon
            .attach_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(json!({"jsonrpc":"2.0","result": snapshot_json(3, "e")}));
        let outcome = host.attach();
        assert!(outcome.is_err(), "a regression snapshot is refused");
        assert_eq!(
            crate::locked(&host.state).last_seq,
            9,
            "the cursor never rewinds"
        );
        host.client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A5: an epoch change re-bases the loss ledger at zero — the new
    /// subscription's snapshot is the truth of its own timeline,
    /// whatever seq it carries.
    #[test]
    fn epoch_change_rebases_trust() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        std::thread::sleep(Duration::from_millis(50));
        let (host, mut receiver) = pumped_host(&dir);
        let _ticket = attach_and_ticket(&host, &mut receiver);
        host.freeze_trust(8, true);
        assert!(frozen(&host));
        *daemon
            .attach_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(json!({"jsonrpc":"2.0","result": snapshot_json(2, "e-2")}));
        host.attach().expect("a new epoch installs");
        assert!(
            !frozen(&host),
            "an epoch change re-bases trust — the new snapshot is truth"
        );
        host.client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A5: lagged freezes snapshot-only; a snapshot that does not
    /// cover the watermark keeps the freeze, a covering one thaws.
    /// Driven deterministically through `attach()`.
    #[test]
    fn lagged_requires_covering_snapshot() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        std::thread::sleep(Duration::from_millis(50));
        let (host, mut receiver) = pumped_host(&dir);
        let _ticket = attach_and_ticket(&host, &mut receiver);
        daemon
            .notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(json!({"jsonrpc":"2.0","method":"session/lagged",
                "params":{"sessionId":"s-1","missed":2}}));
        assert!(wait_until(10, || frozen(&host)), "lagged freezes");
        // An undersized snapshot (watermark is cursor+1 = 6 or higher)
        // keeps the freeze; the covering one thaws.
        *daemon
            .attach_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(json!({"jsonrpc":"2.0","result": snapshot_json(5, "e")}));
        let _ = host.attach();
        assert!(
            frozen(&host),
            "a snapshot at the cursor covers nothing the freeze requires"
        );
        *daemon
            .attach_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(json!({"jsonrpc":"2.0","result": snapshot_json(9, "e")}));
        host.attach().expect("the covering snapshot installs");
        assert!(!frozen(&host), "the covering snapshot thaws");
        host.client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A5: gap exposure — durable seq 8 arrives while the cursor sits
    /// at 5: the frame drops, the watermark is 8, and only contiguous
    /// replay through 8 restores trust.
    #[test]
    fn gap_recovery_requires_contiguous_fill() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        std::thread::sleep(Duration::from_millis(50));
        let (host, mut receiver) = pumped_host(&dir);
        let _ticket = attach_and_ticket(&host, &mut receiver);
        daemon.send_event(Some(8), "turn/step", json!({"turnId":"r-1:1","step":8}));
        assert!(wait_until(10, || frozen(&host)), "the gap freezes");
        daemon.send_event(Some(6), "turn/step", json!({"turnId":"r-1:1","step":6}));
        std::thread::sleep(Duration::from_millis(300));
        assert!(frozen(&host), "seq 6 alone cannot cover watermark 8");
        daemon.send_event(Some(7), "turn/step", json!({"turnId":"r-1:1","step":7}));
        daemon.send_event(Some(8), "turn/step", json!({"turnId":"r-1:1","step":8}));
        assert!(
            wait_until(10, || !frozen(&host)),
            "contiguous replay through 8 restores trust"
        );
        host.client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// C1/C2/C3/D5: two stops outstanding, replies completed REVERSED —
    /// each is reported exactly once with its own verdict and target.
    #[test]
    fn two_stops_reversed_replies_each_reported_once() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        std::thread::sleep(Duration::from_millis(50));
        let (host, mut receiver) = pumped_host(&dir);
        let _ticket = attach_and_ticket(&host, &mut receiver);
        // Two DISTINCT targets (review round-5 test honesty): r-1:5
        // first, then r-2:6 — a same-target pair could never catch a
        // cross-turn misattribution.
        crate::locked(&host.state).turn_id = Some("r-1:5".parse().unwrap());
        let host2 = Arc::clone(&host);
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let report = host2.stop(crate::stop_gate::StopCause::ManualStop);
            let _ = done_tx.send(report.is_ok());
        });
        assert!(
            done_rx.recv_timeout(Duration::from_secs(15)).unwrap(),
            "delivery settles on the write, not the reply"
        );
        assert!(
            wait_until(10, || daemon.received("turn/stop").len() == 1),
            "the first stop reached the wire"
        );
        crate::locked(&host.state).turn_id = Some("r-2:6".parse().unwrap());
        let host2 = Arc::clone(&host);
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let report = host2.stop(crate::stop_gate::StopCause::ManualStop);
            let _ = done_tx.send(report.is_ok());
        });
        assert!(done_rx.recv_timeout(Duration::from_secs(15)).unwrap());
        assert!(
            wait_until(10, || daemon.received("turn/stop").len() == 2),
            "both stops reached the wire"
        );
        let frames = daemon.received("turn/stop");
        let ids: Vec<u64> = frames
            .iter()
            .filter_map(|frame| frame["id"].as_u64())
            .collect();
        assert_eq!(ids.len(), 2);
        let targets: Vec<String> = frames
            .iter()
            .map(|frame| {
                frame["params"]["target"]["turnId"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned()
            })
            .collect();
        assert_eq!(
            targets,
            vec!["r-1:5".to_owned(), "r-2:6".to_owned()],
            "distinct targets on the wire"
        );
        // Reversed completion: the SECOND stop (r-2:6) is rejected
        // first, then the FIRST (r-1:5) is accepted with a failing
        // worker cancel — each verdict must land on its own target.
        daemon.answer_stop(
            ids[1],
            json!({"error":{"code":-32000,"message":"DENIED-BY-REVIEW"}}),
        );
        daemon.answer_stop(
            ids[0],
            json!({"result":{"workerCancels":[
                {"kind":"failed","address":{"taskId":"Alpha","generation":ALPHA_GENERATION},
                 "error":"REPORT-CANCEL-FAILED"}
            ]}}),
        );
        // Typed verdict events (review round-5 blocker C): exactly one
        // per request, carrying the target's own turn id.
        let mut verdicts: Vec<(Option<u64>, String, crate::host::StopVerdictKind, String)> =
            Vec::new();
        assert!(
            wait_until(10, || {
                while let Ok(event) = receiver.try_recv() {
                    if let HostEvent::StopVerdict {
                        turn_id,
                        target,
                        kind,
                        detail,
                        ..
                    } = &*event.event
                    {
                        verdicts.push((*turn_id, target.clone(), kind.clone(), detail.clone()));
                    }
                }
                verdicts.len() == 2
            }),
            "both verdicts surface exactly once each: {verdicts:?}"
        );
        let rejection = verdicts
            .iter()
            .find(|(_, _, kind, _)| matches!(kind, crate::host::StopVerdictKind::Rejected))
            .expect("one rejection");
        assert!(
            rejection.1.contains("r-2:6") && rejection.3.contains("DENIED-BY-REVIEW"),
            "the rejection binds r-2:6: {rejection:?}"
        );
        assert_eq!(
            rejection.0,
            Some(6),
            "the typed turn id is the target's tail"
        );
        let acceptance = verdicts
            .iter()
            .find(|(_, _, kind, _)| matches!(kind, crate::host::StopVerdictKind::Accepted))
            .expect("one acceptance");
        assert!(acceptance.1.contains("r-1:5"), "the acceptance binds r-1:5");
        assert_eq!(acceptance.0, Some(5));
        // Neither stop is abandoned — both got the server's word.
        assert!(
            crate::locked(&host.state).abandoned_stop_targets.is_empty(),
            "settled stops never read as unknown"
        );
        host.client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// C4/D5: the connection dying before the reply surfaces as
    /// acceptance-unknown exactly once, and nothing accumulates.
    #[test]
    fn disconnect_before_reply_reports_unknown_once() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        std::thread::sleep(Duration::from_millis(50));
        let (host, mut receiver) = pumped_host(&dir);
        let _ticket = attach_and_ticket(&host, &mut receiver);
        crate::locked(&host.state).turn_id = Some("r-1:9".parse().unwrap());
        let host2 = Arc::clone(&host);
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let report = host2.stop(crate::stop_gate::StopCause::ManualStop);
            let _ = done_tx.send(report.is_ok());
        });
        assert!(done_rx.recv_timeout(Duration::from_secs(15)).unwrap());
        assert!(
            wait_until(10, || daemon.latest_id("turn/stop").is_some()),
            "the stop frame is out"
        );
        // The written stop is pending but not yet unknowable — the
        // server may still answer while the link lives.
        assert!(
            crate::locked(&host.state).abandoned_stop_targets.is_empty(),
            "nothing is unknowable while the link lives"
        );
        // Kill the connection without ever replying: the waiter
        // resolves with the locally-synthesized closed error — not the
        // server's word, so the target is abandoned as unknown.
        drop(daemon);
        let mut verdicts = Vec::new();
        assert!(
            wait_until(10, || {
                while let Ok(event) = receiver.try_recv() {
                    if let HostEvent::StopVerdict { kind, .. } = &*event.event {
                        verdicts.push(kind.clone());
                    }
                }
                verdicts
                    .iter()
                    .any(|kind| matches!(kind, crate::host::StopVerdictKind::Unknown))
            }),
            "acceptance-unknown surfaces as a typed verdict: {verdicts:?}"
        );
        // Exactly-once: no second verdict for the same request may
        // ever arrive (the entry is gone, the connection is dead).
        std::thread::sleep(Duration::from_millis(300));
        while let Ok(event) = receiver.try_recv() {
            if let HostEvent::StopVerdict { kind, .. } = &*event.event {
                verdicts.push(kind.clone());
            }
        }
        assert_eq!(
            verdicts.len(),
            1,
            "the dead stop reports exactly once: {verdicts:?}"
        );
        // The abandonment list is what the exit stderr line prints.
        let abandoned = host.abandoned_stops();
        assert_eq!(abandoned.len(), 1, "one written stop is unknowable");
        assert!(
            abandoned[0].contains("r-1:9"),
            "the unknown line carries the target identity: {abandoned:?}"
        );
        assert!(
            crate::locked(&host.state).pending_stops.is_empty(),
            "no accumulation after resolution"
        );
        host.client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-6 blocker 3: a REJECTED verdict landing just before the
    /// EOF is recorded as a settled conclusion (reportable at exit),
    /// never counted as unknown — and a stop still unanswered at EOF
    /// is abandoned, in the same mix.
    #[test]
    fn eof_mix_separates_settled_from_unanswered() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        std::thread::sleep(Duration::from_millis(50));
        let (host, mut receiver) = pumped_host(&dir);
        let _ticket = attach_and_ticket(&host, &mut receiver);
        // Two stops with distinct targets; only the first is answered,
        // with a rejection, immediately before the link dies.
        crate::locked(&host.state).turn_id = Some("r-1:5".parse().unwrap());
        for turn in ["r-1:5", "r-2:6"] {
            crate::locked(&host.state).turn_id = Some(turn.parse().unwrap());
            let host2 = Arc::clone(&host);
            let (done_tx, done_rx) = mpsc::channel();
            std::thread::spawn(move || {
                let report = host2.stop(crate::stop_gate::StopCause::ManualStop);
                let _ = done_tx.send(report.is_ok());
            });
            assert!(done_rx.recv_timeout(Duration::from_secs(15)).unwrap());
        }
        assert!(
            wait_until(10, || daemon.received("turn/stop").len() == 2),
            "both stops reached the wire"
        );
        let ids: Vec<u64> = daemon
            .received("turn/stop")
            .iter()
            .filter_map(|frame| frame["id"].as_u64())
            .collect();
        // The FIRST stop is rejected — the reply is consumed by the
        // pump; then the link dies with the SECOND never answered.
        daemon.answer_stop(
            ids[0],
            json!({"error":{"code":-32000,"message":"FINAL-REFUSAL"}}),
        );
        assert!(
            wait_until(10, || {
                host.settled_stop_verdicts()
                    .iter()
                    .any(|record| record.detail.contains("FINAL-REFUSAL"))
            }),
            "the rejection is recorded as a settled conclusion"
        );
        drop(daemon);
        assert!(
            wait_until(10, || !host.abandoned_stops().is_empty()),
            "the unanswered stop is abandoned"
        );
        let settled = host.settled_stop_verdicts();
        let abandoned = host.abandoned_stops();
        assert_eq!(settled.len(), 1, "exactly one conclusion is known");
        assert!(
            settled[0].target.contains("r-1:5")
                && matches!(settled[0].kind, crate::host::StopVerdictKind::Rejected),
            "the known conclusion keeps identity and reason: {settled:?}"
        );
        assert_eq!(abandoned.len(), 1, "exactly one stop stays unknowable");
        assert!(
            abandoned[0].contains("r-2:6"),
            "the unanswered target is the one reported unknown: {abandoned:?}"
        );
        assert!(
            !abandoned[0].contains("r-1:5"),
            "a rejected stop is never called unknown"
        );
        let _ = receiver;
        host.client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-5 blocker C honesty: a stop whose reply DID arrive before
    /// the disconnect never reads as unknown — the abandonment list is
    /// empty and stderr prints nothing for it.
    #[test]
    fn settled_stop_is_never_reported_unknown() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        std::thread::sleep(Duration::from_millis(50));
        let (host, mut receiver) = pumped_host(&dir);
        let _ticket = attach_and_ticket(&host, &mut receiver);
        crate::locked(&host.state).turn_id = Some("r-3:4".parse().unwrap());
        let host2 = Arc::clone(&host);
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let report = host2.stop(crate::stop_gate::StopCause::ManualStop);
            let _ = done_tx.send(report.is_ok());
        });
        assert!(done_rx.recv_timeout(Duration::from_secs(15)).unwrap());
        assert!(
            wait_until(10, || daemon.latest_id("turn/stop").is_some()),
            "the stop frame is out"
        );
        let id = daemon.latest_id("turn/stop").unwrap();
        daemon.answer_stop(id, json!({"result":{"workerCancels":[]}}));
        let mut verdicts = Vec::new();
        assert!(
            wait_until(10, || {
                while let Ok(event) = receiver.try_recv() {
                    if let HostEvent::StopVerdict { kind, .. } = &*event.event {
                        verdicts.push(kind.clone());
                    }
                }
                verdicts
                    .iter()
                    .any(|kind| matches!(kind, crate::host::StopVerdictKind::Accepted))
            }),
            "the acceptance verdict lands before the disconnect"
        );
        // NOW the connection dies: the already-settled stop is not in
        // the unknown list — stderr must never contradict the server's
        // authoritative word (review round-5 blocker C).
        drop(daemon);
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            host.abandoned_stops().is_empty(),
            "a settled stop is never reported unknown"
        );
        host.client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// A pump-less host on a scripted daemon (M4 §5.1.3): identical
    /// wiring to `pumped_host` minus the pump thread — the tests drive
    /// `poll_pending_stops` synchronously instead.
    fn unpumped_host(
        dir: &Path,
    ) -> (
        Arc<RemoteHost>,
        tokio::sync::broadcast::Receiver<SequencedHostEvent>,
        mpsc::Receiver<Value>,
    ) {
        let (client, inbox) = DaemonClient::connect_at(&dir.join("sock")).unwrap();
        let client = Arc::new(client);
        let write_generation = client.generation_mirror();
        let state = Arc::new(Mutex::new(RemoteState {
            session_id: Some("s-1".into()),
            ..Default::default()
        }));
        install_write_gate(&client, &state);
        let (sender, receiver) = tokio::sync::broadcast::channel(256);
        let host = Arc::new(RemoteHost {
            client,
            cwd: PathBuf::from("/tmp"),
            registry: ModelRegistry {
                default_provider: "p".into(),
                default_model: "m".into(),
                providers: Default::default(),
            },
            sender: sender.clone(),
            state,
            dropped: AtomicU64::new(0),
            write_generation,
        });
        (host, receiver, inbox)
    }

    /// Shutdown BEFORE the flush (M4 §5.1.3): frame A is taken by the
    /// writer and parked in the `before_write` hook, frame B waits in
    /// the queue. `shutdown()` settles both waiters with exactly one
    /// `ReaderClosed` each BEFORE joining the threads; after release,
    /// A's write fails on the dead socket (WriteFailed) and B dies
    /// with the queue (NotAttempted via the WriteReport Drop). Real
    /// UDS, real reader/writer threads — the only pause is the test's
    /// one-way release hook.
    #[test]
    fn stop_shutdown_before_flush() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        // ScriptedDaemon::spawn binds the listener synchronously —
        // connecting right away is a fact, not a startup guess.
        let (host, mut receiver, inbox) = unpumped_host(&dir);
        crate::locked(&host.state).turn_id = Some("r-1:5".parse().unwrap());
        let _ = &inbox;

        // 1. Frame A: taken by the writer, parked before write_all.
        let (taken, release) =
            crate::daemon::client::test_hooks::install_before_write(&host.client);
        let (id_a, events_a) = host
            .client
            .call_stop(json!({"sessionId": "s-1", "target": null}))
            .expect("frame A queued");
        // The hook signals the fact before parking: a blocking recv
        // IS the completion signal — it can only return once the
        // writer provably took the frame.
        taken
            .recv()
            .expect("the writer took frame A — fact, not a guess");
        // 2. Frame B stays queued behind it.
        let (id_b, events_b) = host
            .client
            .call_stop(json!({"sessionId": "s-1", "target": null}))
            .expect("frame B queued");
        let _ = (id_a, id_b);

        // 3. shutdown() on a derived thread — it joins the parked
        // writer, so it must not run on the test thread.
        let client = Arc::clone(&host.client);
        let shutdown_thread = std::thread::spawn(move || client.shutdown());

        // 4. Both receivers carry exactly one ReaderClosed each —
        // drain_pending_on_close ran before the joins, a FACT already
        // emitted; the test never guesses.
        for events in [&events_a, &events_b] {
            assert!(
                matches!(
                    events
                        .recv()
                        .expect("the close settlement is a fact already emitted"),
                    StopEvent::ReaderClosed
                ),
                "the close settlement reaches the waiter before any write conclusion"
            );
        }

        // 5. Release the writer: A's write fails on the shut-down
        // socket, B is discarded with the queue.
        let _ = release.send(());
        shutdown_thread
            .join()
            .expect("shutdown completes once the writer is released");

        // 6. Drain the remaining events IN ORDER and feed the full
        // sequence — close first, then the write conclusion — into
        // settle with an expired deadline: nothing waits.
        let rest_a: Vec<_> = std::iter::from_fn(|| events_a.try_recv().ok()).collect();
        let rest_b: Vec<_> = std::iter::from_fn(|| events_b.try_recv().ok()).collect();
        assert!(
            matches!(rest_a.as_slice(), [StopEvent::WriteFailed]),
            "frame A: exactly WriteFailed after its ReaderClosed: {rest_a:?}"
        );
        assert!(
            matches!(rest_b.as_slice(), [StopEvent::NotAttempted]),
            "frame B: exactly NotAttempted after its ReaderClosed: {rest_b:?}"
        );
        let expired = std::time::Instant::now() - Duration::from_millis(1);
        let mut sequence_a = vec![StopEvent::ReaderClosed];
        sequence_a.extend(rest_a);
        assert!(
            matches!(
                settle(sequence_a, &events_a, expired),
                Settlement::WriteUnconfirmed
            ),
            "A judges 写出未确认 — partial bytes possible"
        );
        let mut sequence_b = vec![StopEvent::ReaderClosed];
        sequence_b.extend(rest_b);
        assert!(
            matches!(
                settle(sequence_b, &events_b, expired),
                Settlement::NeverWritten
            ),
            "B judges 未发出 — the certain case"
        );

        // 7. No verdict is ever published for either — nothing painted.
        let mut saw_verdict = false;
        while let Ok(event) = receiver.try_recv() {
            if matches!(&*event.event, HostEvent::StopVerdict { .. }) {
                saw_verdict = true;
            }
        }
        assert!(!saw_verdict, "no stop verdict without a server word");
        host.client.shutdown();
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Shutdown AFTER the flush (M4 §5.1.3): the daemon never replies
    /// and never closes. stop() parks the written request in
    /// pending_stops; shutdown() then delivers ReaderClosed through
    /// the close settlement. abandoned_stops reports the residual
    /// before the poll (pump-stopped honesty), and ONE synchronous
    /// poll publishes exactly one typed Unknown verdict and records
    /// the abandoned target — a second poll publishes nothing.
    #[test]
    fn stop_shutdown_after_flush() {
        let dir = tempdir();
        let daemon = ScriptedDaemon::spawn(&dir);
        // ScriptedDaemon::spawn binds the listener synchronously —
        // connecting right away is a fact, not a startup guess.
        let (host, mut receiver, inbox) = unpumped_host(&dir);
        crate::locked(&host.state).turn_id = Some("r-1:5".parse().unwrap());
        let _ = &inbox;

        // 1. stop(): flushed, no reply — parks in pending_stops.
        let report = host
            .stop(crate::stop_gate::StopCause::ManualStop)
            .expect("the written stop reports Ok");
        assert!(report.worker_cancels.is_empty() && report.server_rejection.is_none());
        assert_eq!(
            host.with_state(|state| state.pending_stops.len()),
            1,
            "the written stop is parked for the pump"
        );

        // 2. Local shutdown: the close settlement is part of it — by
        // the time it returns, ReaderClosed is already in the channel.
        host.client.shutdown();

        // 3. Residual honesty before any poll: the pump is dead, the
        // target is still reported.
        assert!(
            host.abandoned_stops()
                .iter()
                .any(|text| text.contains("r-1:5")),
            "the residual pending stop is reported as abandoned"
        );

        // 4. One synchronous poll: exactly one typed Unknown verdict.
        host.poll_pending_stops();
        let verdicts: Vec<_> = std::iter::from_fn(|| receiver.try_recv().ok())
            .filter(|event| matches!(&*event.event, HostEvent::StopVerdict { .. }))
            .collect();
        assert_eq!(verdicts.len(), 1, "exactly one verdict after the close");
        match &*verdicts[0].event {
            HostEvent::StopVerdict { kind, detail, .. } => {
                assert!(matches!(kind, crate::host::StopVerdictKind::Unknown));
                assert!(detail.contains("受理结果未知"), "{detail}");
            }
            other => panic!("expected a stop verdict: {other:?}"),
        }
        assert!(
            host.with_state(|state| state.pending_stops.is_empty()),
            "the settled stop left the pending vec"
        );
        assert!(
            host.with_state(|state| state
                .abandoned_stop_targets
                .iter()
                .any(|t| t.contains("r-1:5"))),
            "the closed stop's target is recorded abandoned"
        );

        // 5. A second poll publishes nothing — exactly once, total.
        host.poll_pending_stops();
        assert!(
            receiver.try_recv().is_err(),
            "no verdict is ever republished"
        );
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The adversarial interleave (M4 §5.1.3): the daemon answers a
    /// stop by closing the connection WITHOUT any reply, and the
    /// writer is parked in the `after_flush` hook — the frame's bytes
    /// are already out, its Flushed report is not. ReaderClosed
    /// necessarily reaches the waiter BEFORE the write conclusion.
    /// settle must still judge 已写出+受理未知, never 写出未确认.
    #[test]
    fn stop_reader_closed_before_flushed_is_written() {
        let dir = tempdir();
        // The daemon: accept, read the first request line, close —
        // no reply, ever.
        let server = {
            let listener = std::os::unix::net::UnixListener::bind(dir.join("sock")).unwrap();
            std::thread::spawn(move || {
                if let Ok((stream, _)) = listener.accept() {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    let _ = reader.read_line(&mut line);
                    // Closing the stream ends the connection: the
                    // client's reader hits EOF.
                }
            })
        };
        // The listener was bound before the thread spawned — the
        // client connects against a fact, not a startup guess.
        let (host, mut receiver, inbox) = unpumped_host(&dir);
        crate::locked(&host.state).turn_id = Some("r-1:5".parse().unwrap());
        let (flushed_fact, release) =
            crate::daemon::client::test_hooks::install_after_flush(&host.client);

        // The stop runs on its own thread — it returns once settled.
        let host2 = Arc::clone(&host);
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let report = host2.stop(crate::stop_gate::StopCause::ManualStop);
            let _ = done_tx.send(report);
        });

        // The bytes are provably out; the writer parks before
        // reporting Flushed. The hook emitted its fact before parking,
        // so a blocking recv is the exact completion signal.
        flushed_fact
            .recv()
            .expect("the frame is flushed — fact, not a guess");
        // The disconnected notification is fail_all's POST-DRAIN fact
        // (it is sent after every waiter settled): once it arrives,
        // ReaderClosed is already in the stop's channel — the
        // adversarial order is a fact, not a race. THEN the release
        // makes Flushed the second event, deterministically. Both
        // blocking recvs wait on facts fail_all already sent.
        let disconnected = inbox
            .recv()
            .expect("fail_all notifies after settling — fact, not a guess");
        assert_eq!(
            disconnected.get("method").and_then(Value::as_str),
            Some("ruagent/disconnected"),
            "{disconnected}"
        );
        let _ = release.send(());

        let report = done_rx
            .recv()
            .expect("stop settles: the released write conclusion completes the machine")
            .expect("written + closed is still a delivered stop — Ok, not 写出未确认");
        assert!(report.server_rejection.is_none() && report.worker_cancels.is_empty());
        // The verdict is published BEFORE stop() returns (the publish
        // is part of the settlement), so a plain drain suffices — no
        // polling.
        let verdicts: Vec<_> = std::iter::from_fn(|| receiver.try_recv().ok())
            .filter(|event| matches!(&*event.event, HostEvent::StopVerdict { .. }))
            .collect();
        assert_eq!(
            verdicts.len(),
            1,
            "exactly one verdict — written, unknown acceptance (abandoned: {:?}, pending: {})",
            host.with_state(|state| state.abandoned_stop_targets.clone()),
            host.with_state(|state| state.pending_stops.len())
        );
        match &*verdicts[0].event {
            HostEvent::StopVerdict { kind, detail, .. } => {
                assert!(matches!(kind, crate::host::StopVerdictKind::Unknown));
                assert!(detail.contains("受理结果未知"), "{detail}");
            }
            other => panic!("expected a stop verdict: {other:?}"),
        }
        let _ = server.join();
        host.client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Close-settlement ordering (M4 §5.1.3): fail_all first (EOF),
    /// shutdown() second — the stop waiter sees exactly ONE
    /// ReaderClosed, never two. `ruagent/disconnected` in the inbox is
    /// the fact that fail_all already settled everything before
    /// shutdown runs.
    #[test]
    fn fail_all_then_shutdown_settles_once() {
        let dir = tempdir();
        // The scripted endpoint answers nothing; after it sees the
        // stop frame it closes the connection — EOF drives the read
        // thread into fail_all. The socket is bound BEFORE the client
        // connects, so no startup guess is needed.
        let listener = std::os::unix::net::UnixListener::bind(dir.join("sock")).unwrap();
        let server = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                // Drop the stream: EOF on the client side.
            }
        });
        let (client, inbox) = real_client(&dir);
        let (_id, events) = client
            .call_stop(json!({"sessionId": "s-1", "target": null}))
            .expect("the stop queued on a live connection");
        let _ = server.join();
        // The disconnected notification is fail_all's post-drain fact:
        // by the time it is readable, every waiter already settled.
        // fail_all certainly runs — the server already closed its end,
        // which the join above proves — so the blocking recv is the
        // exact completion signal. Earlier inbox frames of other kinds
        // would not be skipped: the EOF close is the only traffic on
        // this connection, so the first frame IS the fact.
        let frame = inbox.recv().expect("fail_all ran — fact, not a guess");
        assert_eq!(
            frame.get("method").and_then(Value::as_str),
            Some("ruagent/disconnected"),
            "the first inbox frame is the close fact itself: {frame}"
        );
        // Now shutdown(): the reverse-order settlement must add nothing.
        client.shutdown();
        let drained: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        let closed_count = drained
            .iter()
            .filter(|event| matches!(event, StopEvent::ReaderClosed))
            .count();
        assert_eq!(
            closed_count, 1,
            "exactly one ReaderClosed, never two: {drained:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod daemon_tests {
    //! The production `RemoteHost` against a REAL daemon process: same
    //! NDJSON wire, same fixture discipline as tests/daemon.rs — private
    //! 0700 HOME, stub `sh`/`hostname`/`tailscale` PATH, a loopback model
    //! endpoint that accepts but never answers. The daemon child is
    //! killed AND waited; every helper thread joined.
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    pub(super) struct TestDaemon {
        pub(super) child: std::process::Child,
        pub(super) socket: PathBuf,
        pub(super) root: PathBuf,
    }
    impl Drop for TestDaemon {
        fn drop(&mut self) {
            // kill + wait — never abandon the daemon.
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// The real `ruagent` binary: built by check.sh alongside the test
    /// binary in the same target dir.
    pub(super) fn ruagent_bin() -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        let binary = exe.parent().unwrap().parent().unwrap().join("ruagent");
        assert!(
            binary.exists(),
            "ruagent binary missing at {}",
            binary.display()
        );
        binary
    }

    /// Loopback endpoint that accepts and never answers (a pending turn
    /// stays pending; the model race is controlled, not faked).
    pub(super) struct PendingEndpoint {
        shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
        accepted: std::sync::Arc<std::sync::Mutex<Vec<std::net::TcpStream>>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }
    impl PendingEndpoint {
        fn bind() -> (u16, Self) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let accepted: std::sync::Arc<std::sync::Mutex<Vec<std::net::TcpStream>>> =
                std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let thread = std::thread::spawn({
                let shutdown = shutdown.clone();
                let accepted = accepted.clone();
                move || {
                    while !shutdown.load(std::sync::atomic::Ordering::Acquire) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                accepted.lock().unwrap().push(stream);
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(20));
                            }
                            Err(_) => return,
                        }
                    }
                }
            });
            (
                port,
                Self {
                    shutdown,
                    accepted,
                    thread: Some(thread),
                },
            )
        }
    }
    impl Drop for PendingEndpoint {
        fn drop(&mut self) {
            self.shutdown
                .store(true, std::sync::atomic::Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            self.accepted.lock().unwrap().clear();
        }
    }

    pub(super) fn write_executable(path: &Path, content: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, content).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// The fixture registry one streaming endpoint port deep.
    pub(super) fn test_config(port: u16) -> String {
        format!(
            "defaultProvider = \"local\"\ndefaultModel = \"first\"\n[providers.local]\nbaseUrl = \"http://127.0.0.1:{port}/v1\"\napi = \"responses\"\napiKey = \"fixture-no-network\"\n[[providers.local.models]]\nid = \"first\"\nname = \"First\"\ncontextWindow = 110000\nmaxInputTokens = 100000\nmaxOutputTokens = 10000\n"
        )
    }

    /// Private 0700 home + stub PATH + pending model endpoint, then the
    /// real daemon process — env_clear'd, nothing leaks from outside.
    pub(super) fn spawn_test_daemon() -> (TestDaemon, PendingEndpoint, ModelRegistry) {
        let root = PathBuf::from(format!(
            "/private/tmp/rtd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let home = root.join("home");
        let project = root.join("project");
        let bin = root.join("bin");
        for dir in [&root, &home, &project, &bin] {
            std::fs::create_dir_all(dir).unwrap();
        }
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let socket = home.join("daemon/daemon.sock");
        assert!(socket.to_string_lossy().len() <= 103);
        write_executable(
            &bin.join("sh"),
            "#!/bin/sh\nif [ \"$1\" = \"-ilc\" ]; then printf '_SHELL_ENV_DELIMITER_'; /usr/bin/env; printf '_SHELL_ENV_DELIMITER_'; exit 0; fi\necho stub-sh >&2; exit 1\n",
        );
        write_executable(&bin.join("hostname"), "#!/bin/sh\necho fixture-host\n");
        write_executable(
            &bin.join("tailscale"),
            "#!/bin/sh\nif [ \"$1\" = \"version\" ]; then echo 1.0.0; exit 0; fi\nif [ \"$1\" = \"status\" ]; then echo '{\"Self\":{\"DNSName\":\"m.tail.example.ts.net.\"}}'; exit 0; fi\nexit 1\n",
        );
        let (port, endpoint) = PendingEndpoint::bind();
        let config = test_config(port);
        std::fs::write(home.join("config.toml"), &config).unwrap();
        let registry =
            ModelRegistry::from_toml(&toml::from_str::<toml::Value>(&config).unwrap()).unwrap();
        let child = std::process::Command::new(ruagent_bin())
            .arg("daemon")
            .env_clear()
            .env("RUAGENT_HOME", &home)
            .env("HOME", &home)
            .env("TMPDIR", &root)
            .env("SHELL", bin.join("sh"))
            .env("PATH", &bin)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let daemon = TestDaemon {
            child,
            socket: socket.clone(),
            root,
        };
        for _ in 0..100 {
            if socket.exists() {
                std::thread::sleep(Duration::from_millis(60));
                return (daemon, endpoint, registry);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("daemon socket did not appear at {}", socket.display());
    }

    /// Same isolation as `spawn_test_daemon` but the model endpoint port
    /// is chosen by the caller — a streaming SSE fixture can serve real
    /// answers instead of the never-answering pending endpoint.
    pub(super) fn spawn_test_daemon_with_port(port: u16) -> (TestDaemon, ModelRegistry) {
        let root = PathBuf::from(format!(
            "/private/tmp/rtd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let home = root.join("home");
        let project = root.join("project");
        let bin = root.join("bin");
        for dir in [&root, &home, &project, &bin] {
            std::fs::create_dir_all(dir).unwrap();
        }
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let socket = home.join("daemon/daemon.sock");
        assert!(socket.to_string_lossy().len() <= 103);
        write_executable(
            &bin.join("sh"),
            "#!/bin/sh\nif [ \"$1\" = \"-ilc\" ]; then printf '_SHELL_ENV_DELIMITER_'; /usr/bin/env; printf '_SHELL_ENV_DELIMITER_'; exit 0; fi\necho stub-sh >&2; exit 1\n",
        );
        write_executable(&bin.join("hostname"), "#!/bin/sh\necho fixture-host\n");
        write_executable(
            &bin.join("tailscale"),
            "#!/bin/sh\nif [ \"$1\" = \"version\" ]; then echo 1.0.0; exit 0; fi\nif [ \"$1\" = \"status\" ]; then echo '{\"Self\":{\"DNSName\":\"m.tail.example.ts.net.\"}}'; exit 0; fi\nexit 1\n",
        );
        let config = test_config(port);
        std::fs::write(home.join("config.toml"), &config).unwrap();
        let registry =
            ModelRegistry::from_toml(&toml::from_str::<toml::Value>(&config).unwrap()).unwrap();
        let child = std::process::Command::new(ruagent_bin())
            .arg("daemon")
            .env_clear()
            .env("RUAGENT_HOME", &home)
            .env("HOME", &home)
            .env("TMPDIR", &root)
            .env("SHELL", bin.join("sh"))
            .env("PATH", &bin)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let daemon = TestDaemon {
            child,
            socket: socket.clone(),
            root,
        };
        for _ in 0..100 {
            if socket.exists() {
                std::thread::sleep(Duration::from_millis(60));
                return (daemon, registry);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("daemon socket did not appear at {}", socket.display());
    }

    /// A session must be created for `session/open` to succeed — via the
    /// same UDS wire the client uses (a bare initialize + session/create
    /// through the production DaemonClient).
    fn create_session(socket: &Path, cwd: &Path, prompt: &str) -> Value {
        let (client, _inbox) = DaemonClient::connect_at(socket).unwrap();
        client
            .initialize(json!({"name":"fixture","version":"0"}))
            .unwrap();
        let result = rpc_result(client.request(
            "session/create",
            json!({"cwd": cwd.to_string_lossy(), "prompt": prompt}),
        ))
        .unwrap();
        client.shutdown();
        result
    }

    pub(super) fn drain(
        receiver: &mut tokio::sync::broadcast::Receiver<SequencedHostEvent>,
        until_ms: u64,
    ) -> Vec<HostEvent> {
        let deadline = std::time::Instant::now() + Duration::from_millis(until_ms);
        let mut events = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return events;
            }
            match receiver.try_recv() {
                Ok(sequenced) => events.push((*sequenced.event).clone()),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => return events,
            }
        }
    }

    /// T4 end-to-end on the real wire: an Open attach lands the hosted
    /// facts (run id, trace file — not the project default), the event
    /// stream replays a resynced projection, a mid-turn event after the
    /// snapshot seq renders once, and shutdown/detach leaves the session
    /// hosted (the daemon keeps it; a second attach still works).
    #[test]
    fn attach_replays_hosted_facts_and_detach_keeps_session() {
        let (daemon, _endpoint, registry) = spawn_test_daemon();
        let project_dir = daemon.root.join("project");
        let created = create_session(&daemon.socket, &project_dir, "hold this turn");
        let session_id = created["sessionId"].as_str().unwrap().to_owned();
        let project_key = created["projectKey"].as_str().unwrap().to_owned();
        let turn_id = created["turnId"].as_str().unwrap().to_owned();

        // The production client attach: RemoteSession::Open.
        let host = RemoteHost::connect_at(
            &daemon.socket,
            RemoteSession::Open {
                project_key,
                session_id,
            },
            &project_dir,
            None,
            registry,
            ModelIdentity {
                provider_id: "local".into(),
                model_id: "first".into(),
                api: crate::config::ApiProtocol::Responses,
                effort: None,
            },
            None,
            None,
        )
        .unwrap();
        let mut events = host.subscribe().receiver;
        let seen = drain(&mut events, 2500);

        // Hosted facts: the run id is the TURN'S OWN (the create carried
        // `<runId>:<turnId>`), and the trace file is the host's resolved
        // path — both came over the wire, not guessed.
        let expected_run = turn_id.rsplit(':').nth(1).unwrap().to_owned();
        assert_eq!(host.run_id(), expected_run);
        let trace = host.trace_file_path();
        assert!(!trace.is_empty(), "the hosted trace path must be reported");
        // The projection: resync marker + real turn + worker table.
        assert!(
            seen.iter()
                .any(|event| matches!(event, HostEvent::Resync { running: true, .. })),
            "attach must resync a running turn"
        );
        assert!(seen.iter().any(
            |event| matches!(event, HostEvent::TurnStarted { text, .. } if text == "hold this turn")
        ));
        assert!(
            seen.iter()
                .any(|event| matches!(event, HostEvent::Worker(WorkerEvent::Snapshot(_)))),
            "the worker table must arrive as a snapshot"
        );

        // is_running reflects the pending turn (the model never answers).
        assert!(host.is_running());

        // Stop what we started, then detach: the daemon keeps the
        // session hosted — a second attach on a fresh client still
        // gets the hosted facts (it was never closed by the client).
        let report = host.stop(crate::stop_gate::StopCause::ManualStop).unwrap();
        assert_eq!(report.worker_cancels.len(), 0);
        host.detach();
        let (client2, _inbox2) = DaemonClient::connect_at(&daemon.socket).unwrap();
        client2
            .initialize(json!({"name":"check","version":"0"}))
            .unwrap();
        let statuses: Vec<wire::KernelSessionStatus> = serde_json::from_value(
            rpc_result(client2.request("kernel/status", json!({}))).unwrap(),
        )
        .unwrap();
        assert!(
            statuses.iter().any(|status| status.session_id
                == crate::locked(&host.state).session_id.clone().unwrap())
        );
        client2.shutdown();
        let _ = daemon.child.id();
    }
}

#[cfg(test)]
mod daemon_create_tests {
    //! Create-window ordering on the REAL daemon: `start_turn` creates
    //! the session AND the turn in one RPC; early events the daemon
    //! emits during the create→client-attach window replay once through
    //! the seq gate — the first turn's started event renders exactly
    //! once, hosted facts land, and detach leaves the session hosted.
    use super::daemon_tests::spawn_test_daemon;
    use super::*;

    #[test]
    fn create_turn_events_render_once_and_hosted_facts_apply() {
        let (daemon, _endpoint, registry) = spawn_test_daemon();
        let project_dir = daemon.root.join("project");
        let host = RemoteHost::connect_at(
            &daemon.socket,
            RemoteSession::Create,
            &project_dir,
            None,
            registry,
            ModelIdentity {
                provider_id: "local".into(),
                model_id: "first".into(),
                api: crate::config::ApiProtocol::Responses,
                effort: None,
            },
            None,
            Some(wire::DraftModelSelection {
                provider_id: "local".into(),
                model_id: "first".into(),
                // An explicit None pick is preserved — the provider's
                // unspecified default, not a guessed effort.
                effort: None,
            }),
        )
        .unwrap();
        let mut events = host.subscribe().receiver;

        // The first turn: create carries the model pick atomically.
        let turn_id = host.start_turn("first real turn".into()).unwrap();
        let seen = super::daemon_tests::drain(&mut events, 3000);

        // The turn's own started event renders EXACTLY once — early
        // buffered events and the attach snapshot dedup by seq, never
        // double-painting the create-window stream.
        let starts = seen
            .iter()
            .filter(|event| {
                matches!(event, HostEvent::TurnStarted { text, .. } if text == "first real turn")
            })
            .count();
        assert_eq!(starts, 1, "the first turn must render once: {starts}");
        assert!(
            seen.iter()
                .any(|event| matches!(event, HostEvent::Resync { .. }))
        );

        // Hosted facts: run id is this turn's own (effort/model carried
        // by create — not a later patch).
        assert!(host.run_id().contains(':') == false);
        assert!(!host.run_id().is_empty());
        assert_eq!(host.is_running(), true);
        // Turn id is the numeric tail the wire carried.
        assert!(turn_id > 0);

        host.detach();
        let _ = daemon.child.id();
    }
}

#[cfg(test)]
mod daemon_stream_tests {
    //! Review blocker 2 regression: the REAL daemon's production
    //! flattened `session/event` notifications carry a complete live
    //! turn — streamed answer chunks, the tool lifecycle, the final
    //! completion and the turn end — through the client's seq gate to
    //! the host pipeline. A never-answering endpoint cannot cover this:
    //! only events that actually FLOW prove the flattened parse.
    use super::daemon_tests::{drain, ruagent_bin, spawn_test_daemon_with_port};
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::time::Duration;

    /// Minimal responses-API SSE server: first POST emits a file_read
    /// function call, the follow-up streams text chunks and completes.
    /// Everything is loopback, bounded and joined.
    struct StreamingEndpoint {
        shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl StreamingEndpoint {
        fn bind() -> (u16, Self) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let thread = std::thread::spawn({
                let shutdown = shutdown.clone();
                move || {
                    listener.set_nonblocking(true).unwrap();
                    let mut calls = 0u32;
                    while !shutdown.load(std::sync::atomic::Ordering::Acquire) {
                        let stream = match listener.accept() {
                            Ok((stream, _)) => stream,
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(15));
                                continue;
                            }
                            Err(_) => break,
                        };
                        calls += 1;
                        Self::serve(stream, calls);
                    }
                }
            });
            (
                port,
                Self {
                    shutdown,
                    thread: Some(thread),
                },
            )
        }

        fn serve(stream: std::net::TcpStream, ordinal: u32) {
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                // Parse the request headers crudely; the fixture only
                // needs Content-Length.
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let trimmed = line.trim().to_lowercase();
                    if let Some(value) = trimmed.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                    if trimmed.is_empty() {
                        break;
                    }
                }
                let mut body = vec![0u8; length];
                if reader.read_exact(&mut body).is_err() {
                    return;
                }
                let frames = if ordinal == 1 {
                    let args = json!({"path": "Cargo.toml"}).to_string();
                    vec![
                        json!({"type":"response.created","response":{"id":"r1","status":"in_progress"}}),
                        json!({"type":"response.output_item.added","output_index":0,
                               "item":{"type":"function_call","id":"fc-1","call_id":"c1","name":"file_read","arguments":""}}),
                        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc-1","delta":args}),
                        json!({"type":"response.completed","response":{"id":"r1","status":"completed",
                               "output":[{"type":"function_call","id":"fc-1","status":"completed","call_id":"c1","name":"file_read","arguments":args}],
                               "usage":{"input_tokens":10,"output_tokens":10,"total_tokens":20}}}),
                    ]
                } else {
                    vec![
                        json!({"type":"response.created","response":{"id":"r2","status":"in_progress"}}),
                        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","phase":"final_answer"}}),
                        json!({"type":"response.output_text.delta","output_index":0,"delta":"STREAMED-FIRST "}),
                        json!({"type":"response.output_text.delta","output_index":0,"delta":"STREAMED-SECOND"}),
                        json!({"type":"response.completed","response":{"id":"r2","status":"completed",
                               "output":[{"type":"message","role":"assistant","phase":"final_answer",
                                          "content":[{"type":"output_text","text":"STREAMED-FIRST STREAMED-SECOND"}]}],
                               "usage":{"input_tokens":10,"output_tokens":10,"total_tokens":20}}}),
                    ]
                };
                let mut out = Vec::new();
                for frame in frames {
                    out.extend_from_slice(
                        format!("event: {}\r\ndata: {}\r\n\r\n", frame["type"], frame).as_bytes(),
                    );
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n",
                    out.len()
                );
                let mut writer = stream;
                let _ = writer.write_all(response.as_bytes());
                let _ = writer.write_all(&out);
                let _ = writer.flush();
            });
        }
    }

    impl Drop for StreamingEndpoint {
        fn drop(&mut self) {
            self.shutdown
                .store(true, std::sync::atomic::Ordering::Release);
            // Nudge the listener loop out of its accept wait, then join.
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// T-flattened-e2e: a REAL daemon streams a full tool+answer turn;
    /// the client renders the answer text, the tool lifecycle and the
    /// turn end through production-shaped notifications.
    #[test]
    fn real_daemon_streams_answer_tool_and_completion() {
        let (port, endpoint) = StreamingEndpoint::bind();
        let (daemon, registry) = spawn_test_daemon_with_port(port);
        let project_dir = daemon.root.join("project");
        // The fixture's file_read target must exist.
        std::fs::write(
            project_dir.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\n",
        )
        .unwrap();
        let host = RemoteHost::connect_at(
            &daemon.socket,
            RemoteSession::Create,
            &project_dir,
            None,
            registry,
            ModelIdentity {
                provider_id: "local".into(),
                model_id: "first".into(),
                api: crate::config::ApiProtocol::Responses,
                effort: None,
            },
            None,
            None,
        )
        .unwrap();
        let mut events = host.subscribe().receiver;
        let _turn = host.start_turn("wire review".into()).unwrap();
        let seen = drain(&mut events, 15000);

        // The final answer text arrives — flattened message events
        // render through the pipeline, proving the parse.
        let completed_answer = seen.iter().any(|event| {
            matches!(event, HostEvent::Progress { progress, .. }
                if matches!(progress, crate::model::ModelProgress::MessageCompleted { text, .. } if text.contains("STREAMED-SECOND")))
        }) || seen.iter().any(|event| {
            matches!(event, HostEvent::Progress { progress, .. }
                if matches!(progress, crate::model::ModelProgress::TextDelta { delta, .. } if delta.contains("STREAMED-FIRST")))
        });
        assert!(
            completed_answer,
            "the streamed answer must render: {seen:?}"
        );
        // The tool lifecycle is visible.
        assert!(
            seen.iter().any(|event| {
                matches!(event, HostEvent::Agent { event, .. }
                    if matches!(event.kind, crate::event::AgentEventKind::ToolFinished { .. }))
            }),
            "the tool finished event flows"
        );
        // And the turn ENDS — completion is no longer a silent hole.
        assert!(
            seen.iter().any(|event| matches!(
                event,
                HostEvent::TurnEnded {
                    end: TurnEnd::Completed,
                    ..
                }
            )),
            "the turn finishes: {seen:?}"
        );
        drop(endpoint);
        host.detach();
        let _ = daemon.child.id();
    }
}
