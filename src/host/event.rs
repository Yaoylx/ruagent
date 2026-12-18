use super::undo::{UndoOffer, UndoVerdict};
use crate::config::ModelIdentity;
use crate::context::ContextStatusSummary;
use crate::context::working_state::WorkingState;
use crate::event::{AgentEvent, AgentEventKind, TurnOutcome};
use crate::model::ModelProgress;
use crate::worker::WorkerEvent;
use std::sync::Arc;

/// Streamed model text has no id of its own. The host splits it the way the
/// terminal does: a new message at every response start and at every change
/// of text kind.
// Ordering is the TUI's insertion discipline only (tuple order matches
// first-appearance allocation order); it changes no protocol semantics.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct MessageId {
    pub(crate) run_id: String,
    pub(crate) turn_id: u64,
    pub(crate) step: usize,
    pub(crate) index: usize,
}

impl std::fmt::Display for MessageId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{}:{}:{}:{}",
            self.run_id, self.turn_id, self.step, self.index
        )
    }
}

/// Who started a turn (§3.2): a real user's input, or a scheduled
/// background request such as a dream run. The distinction is durable —
/// it reaches the context record's `Origin` — and travels with the
/// turn events so a reconnecting client renders the same attribution.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TurnOrigin {
    #[default]
    UserInput,
    RuntimeContinuation,
}

impl TurnOrigin {
    /// The context record origin this input commits as.
    pub(crate) fn context_origin(self) -> crate::context::Origin {
        match self {
            Self::UserInput => crate::context::Origin::UserInput,
            Self::RuntimeContinuation => crate::context::Origin::RuntimeContinuation,
        }
    }

    pub(crate) fn wire(self) -> &'static str {
        match self {
            Self::UserInput => "user_input",
            Self::RuntimeContinuation => "runtime_continuation",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum TurnEnd {
    Completed,
    StoppedByUser,
    Failed(String),
    /// The turn task itself failed (panic); the session must not continue.
    Fatal(String),
}

/// What `run_agent` reported in its `TurnFinished` event. Absent when the
/// turn failed before emitting it.
#[derive(Clone, Debug)]
pub(crate) struct TurnFacts {
    pub(crate) outcome: TurnOutcome,
    pub(crate) steps_used: usize,
    pub(crate) elapsed_ms: u64,
}

#[derive(Clone, Debug)]
pub(crate) enum HostEvent {
    /// `task_id` is the task of a `work_agent`/`resume_work_agent` tool
    /// event, read from the persisted tool call.
    Agent {
        event: AgentEvent,
        task_id: Option<String>,
    },
    Progress {
        message_id: Option<MessageId>,
        progress: ModelProgress,
    },
    Worker(WorkerEvent),
    TurnStarted {
        turn_id: u64,
        text: String,
        started_at_ms: u64,
        /// `last_message_id` at the moment the turn was claimed: the
        /// turn's input commits before its first request as the very
        /// next message id. `None` on a brand-new empty context.
        before_message_id: Option<u64>,
        /// Who the input is attributed to; ordinary client turns are
        /// always `UserInput`, scheduled daemon turns
        /// `RuntimeContinuation` (§3.2).
        origin: TurnOrigin,
    },
    /// The stop was accepted; `cause` is its reason. A stop is never
    /// withdrawn: the turn ends after the running step.
    StopRequested {
        cause: crate::stop_gate::StopCause,
    },
    /// Published after the model, tools and history are back in the host, so
    /// a client seeing it can start the next turn at once.
    TurnEnded {
        turn_id: u64,
        end: TurnEnd,
        /// The cause of the accepted stop, when one was accepted.
        cause: Option<crate::stop_gate::StopCause>,
        /// Workers the stop did not reach or that had not confirmed an end.
        unconfirmed: Option<u64>,
        facts: Option<TurnFacts>,
        trace_error: Option<String>,
        /// First and last id of the messages this turn persisted, if any.
        messages: Option<(u64, u64)>,
        /// Whether the turn can be undone; `None` when the turn task failed.
        undo: Option<UndoVerdict>,
    },
    /// What can be undone changed without a turn: `None` means nothing.
    UndoChanged(Option<UndoOffer>),
    /// The latest turn was undone; `text` is the message it began with and
    /// `messages` the ids it had persisted, which later messages reuse.
    TurnUndone {
        turn_id: u64,
        text: String,
        messages: Option<(u64, u64)>,
    },
    ContextStatus(ContextStatusSummary),
    MemoryNotice {
        proposals: Vec<serde_json::Value>,
        rules: Vec<serde_json::Value>,
    },
    WorkingStateChanged(WorkingState),
    /// The model or its effort changed (also published once at start).
    ModelChanged(ModelIdentity),
    /// A worker management operation (`/worker run`, recover, …) started.
    AdminStarted {
        op_id: String,
        label: String,
    },
    /// A worker management operation finished. `Err` is the operation's
    /// error; `Panicked` means its task failed.
    AdminFinished(AdminEnd),
    /// A host-side fact the user must see, e.g. a failed stop cancellation.
    Notice(String),
    /// A written stop's acceptance verdict arrived (late or immediate,
    /// one per request — review round-5 blocker C): the target identity
    /// is typed so the UI can match it against the live turn and update
    /// state honestly instead of painting a refused turn as stopping.
    StopVerdict {
        /// The rpc id of the stop request this verdict settles —
        /// identity for exactly-once presentation bookkeeping (review
        /// round-6 blocker 3).
        request_id: u64,
        /// ui-scale turn id of a turn-targeted stop; `None` otherwise.
        turn_id: Option<u64>,
        /// Human-readable target identity for the transcript.
        target: String,
        /// The verdict kind; `detail` is the server's own text.
        kind: StopVerdictKind,
        detail: String,
    },
    /// A re-attach replaced the client's projection with a fresh
    /// snapshot: transient state from before the resync (in-flight
    /// stream, busy flags) is stale — `running` is the snapshot's truth.
    /// `covered` lists the message ids the snapshot itself replays right
    /// after this marker (non-empty or completed partials): rows carrying
    /// them keep their position and EntryId through the reset, only
    /// UNCOVERED in-flight rows are dropped. Local conversion and the
    /// client pump both fill it; it never crosses the wire.
    Resync {
        running: bool,
        covered: Vec<MessageId>,
    },
    /// What opening this session found and repaired (crash recovery);
    /// durable, published once before clients attach.
    Recovered(crate::session::SessionRecovery),
    /// `close` began: no new turn or operation is accepted.
    Closing,
    Closed,
    /// The turn task panicked; the model and tools are gone.
    Failed(String),
}

#[derive(Clone, Debug)]
pub(crate) enum AdminEnd {
    Ok(String),
    Err(String),
    Panicked(String),
}

impl HostEvent {
    /// Durable events carry a sequence number and reach every client as a
    /// `session/event` with `seq`. Ephemeral ones are display only: streamed
    /// deltas, worker activity, and the agent events that exist for the
    /// trace and the terminal but have no protocol event of their own
    /// (turn start/finish arrive as `TurnStarted`/`TurnEnded`).
    pub(crate) fn durable(&self) -> bool {
        match self {
            Self::Progress { progress, .. } => {
                matches!(progress, ModelProgress::MessageCompleted { .. })
            }
            Self::Agent { event, .. } => matches!(
                event.kind,
                AgentEventKind::StepStarted
                    | AgentEventKind::ToolProposed { .. }
                    | AgentEventKind::ToolStarted { .. }
                    | AgentEventKind::ToolFinished { .. }
            ),
            Self::Worker(
                WorkerEvent::ActivityDelta { .. }
                | WorkerEvent::ThinkingDelta { .. }
                | WorkerEvent::Tool { .. }
                | WorkerEvent::Activity { .. },
            ) => false,
            _ => true,
        }
    }
}

/// One published event. `seq` is set for durable events; ephemeral events
/// carry `after_seq`, the last durable sequence they follow.
#[derive(Clone, Debug)]
pub(crate) struct SequencedHostEvent {
    pub(crate) seq: Option<u64>,
    pub(crate) after_seq: u64,
    pub(crate) event: Arc<HostEvent>,
}

/// The acceptance verdict of a written stop (review round-5 blocker C).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StopVerdictKind {
    Accepted,
    Rejected,
    Unknown,
}

/// One settled stop verdict as the host recorded it (review round-6
/// blocker 3): the authoritative server conclusion keyed by request
/// id, so the exit path can report what the UI never painted.
#[derive(Clone, Debug)]
pub(crate) struct StopVerdictRecord {
    pub(crate) request_id: u64,
    pub(crate) target: String,
    pub(crate) kind: StopVerdictKind,
    pub(crate) detail: String,
}
