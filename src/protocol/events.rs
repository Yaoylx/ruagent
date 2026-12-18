use super::{
    ContextStatus, HostStatus, MessageKind, ModelIdentity, WorkResult, WorkerAddress,
    WorkerQuestion, WorkerTool, WorkingState,
};
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Notification `session/event`. Durable events carry `seq` (gapless per
/// epoch); ephemeral ones carry `afterSeq`, the durable event they follow.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionEventNotification {
    pub(crate) session_id: String,
    pub(crate) epoch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) after_seq: Option<u64>,
    #[serde(flatten)]
    pub(crate) event: SessionEvent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum UndoRefusalKind {
    NothingToUndo,
    Completed,
    WorkerWorked,
    MemoryWritten,
    ContextChanged,
    TurnChanged,
}

/// Whether the latest finished turn can be undone, decided by the kernel;
/// `message` is the reason to show.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum UndoVerdict {
    Available,
    Refused {
        reason: UndoRefusalKind,
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UndoOffer {
    pub(crate) turn_id: crate::protocol::ids::TurnRef,
    pub(crate) verdict: UndoVerdict,
}

/// Notification `session/lagged`: this connection missed `missed` events of
/// the session and no longer receives it; attach again.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionLaggedNotification {
    pub(crate) session_id: String,
    pub(crate) missed: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ToolOutcome {
    Succeeded,
    InvalidArguments,
    ExecutionFailed,
    UnknownTool,
    Denied,
    /// The user stopped the turn before this call ran; it was not executed.
    Stopped,
    /// The call was running when the stop arrived; it was left in the
    /// background, its output was not persisted.
    Abandoned,
}

/// Why a stop was requested, first cause wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum StopCause {
    ManualStop,
    GracefulExit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TurnOutcome {
    Completed,
    Refused,
    ModelFailed,
    ContextFailed,
    StepLimitExceeded,
    StoppedByUser,
    /// The turn failed before reporting an outcome; see `error`.
    Failed,
    /// The turn task itself failed; the session cannot continue.
    Fatal,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessageRange {
    pub(crate) from: u64,
    pub(crate) to: u64,
}

/// Why a model retry was scheduled; the raw provider diagnostic never
/// crosses the wire — clients localize this closed set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum RetryReason {
    Transport,
    ServerError,
    RateLimited,
    Overloaded,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum ModelState {
    ResponseStarted {
        step: u32,
    },
    Started {
        response_id: String,
    },
    Waiting {
        elapsed_secs: u64,
    },
    Reasoning,
    ToolCall {
        name: String,
        call_id: String,
    },
    ResponseCompleted,
    ResponseFailed {
        message: String,
    },
    CompressionRequired {
        occupancy: f64,
    },
    /// The failed attempt's uncommitted display rows (`discardIds`) are
    /// dropped atomically with entering the wait; the next dispatch is
    /// due at `deadlineMs` (unix epoch ms) for client-side countdowns.
    Retrying {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        deadline_ms: u64,
        reason: RetryReason,
        discard_ids: Vec<String>,
    },
}

/// Snapshot copy of the retry wait: same countdown facts, no row ids —
/// the rows are already gone from `partialMessages`.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RetryState {
    pub(crate) attempt: u32,
    pub(crate) max_attempts: u32,
    pub(crate) delay_ms: u64,
    pub(crate) deadline_ms: u64,
    pub(crate) reason: RetryReason,
}

/// The display preview of a tool call's output, carried by
/// `tool/finished`. Ephemeral display data only: the durable truth is the
/// persisted tool result the history view reads. Absent on kernels before
/// this field and on replays of a trace (the preview is never persisted
/// anywhere) — an absent preview is NOT an empty output: `text` empty
/// with the preview present is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolOutputPreview {
    pub(crate) text: String,
    pub(crate) truncated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(
    tag = "result",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum AdminOutcome {
    Ok { output: String },
    Error { message: String },
    Panicked { message: String },
}

/// How the previous opening of a session ended, from persisted facts only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ExitCause {
    ForcedExit,
    UncleanExit,
    Unknown,
}

/// What opening a session found and repaired; every field is measured or
/// deduced from files, never guessed.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionRecovery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) exit_cause: Option<ExitCause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) lock_disposition: Option<String>,
    pub(crate) recovered_bytes: u64,
    pub(crate) torn_events_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) torn_lock_copy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) torn_events_copy: Option<String>,
    pub(crate) repaired_calls: Vec<String>,
    pub(crate) left_files: Vec<String>,
    pub(crate) interrupted_tasks: Vec<String>,
    pub(crate) unconfirmed_exits: Vec<String>,
}

/// `kind` and `payload` of a session event (plan §5.3). Durability is
/// stated per kind; durable kinds advance `seq`.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(tag = "kind", content = "payload", rename_all_fields = "camelCase")]
pub(crate) enum SessionEvent {
    /// durable
    #[serde(rename = "turn/started")]
    TurnStarted {
        turn_id: crate::protocol::ids::TurnRef,
        text: String,
        started_at_ms: u64,
        /// `lastMessageId` when the turn was claimed: the turn's input is
        /// the very next persisted message id (`beforeMessageId + 1`).
        /// Absent on kernels before this field — clients dedupe nothing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        before_message_id: Option<u64>,
        /// Who the input is attributed to (§3.2): `user_input` or
        /// `runtime_continuation`; absent on kernels before this field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        origin: Option<String>,
    },
    /// durable
    #[serde(rename = "turn/step")]
    TurnStep {
        turn_id: crate::protocol::ids::TurnRef,
        step: u32,
    },
    /// ephemeral: display only, `message/completed` is authoritative.
    #[serde(rename = "message/delta")]
    MessageDelta {
        message_id: crate::protocol::ids::MessageRef,
        kind: MessageKind,
        delta: String,
    },
    /// durable
    #[serde(rename = "message/completed")]
    MessageCompleted {
        message_id: crate::protocol::ids::MessageRef,
        kind: MessageKind,
        text: String,
        /// The persisted message this completion is the display of.
        /// Absent for legacy/unkeyed producers, notices and kernels
        /// before this field — clients dedupe only on a present source.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        source_message_id: Option<u64>,
    },
    /// ephemeral
    #[serde(rename = "model/status")]
    ModelStatus { status: ModelState },
    /// durable
    #[serde(rename = "tool/proposed")]
    ToolProposed {
        turn_id: crate::protocol::ids::TurnRef,
        step: u32,
        call_id: String,
        tool_name: String,
        arguments_preview: String,
        arguments_truncated: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        task_id: Option<String>,
    },
    /// durable
    #[serde(rename = "tool/started")]
    ToolStarted {
        turn_id: crate::protocol::ids::TurnRef,
        call_id: String,
        tool_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        task_id: Option<String>,
    },
    /// durable
    #[serde(rename = "tool/finished")]
    ToolFinished {
        turn_id: crate::protocol::ids::TurnRef,
        call_id: String,
        tool_name: String,
        outcome: ToolOutcome,
        elapsed_ms: u64,
        output_chars: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        task_id: Option<String>,
        /// Display preview of the output; absent on old kernels and on
        /// events reconstructed from a trace (it is never persisted).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        output_preview: Option<ToolOutputPreview>,
    },
    /// durable
    #[serde(rename = "turn/finished")]
    TurnFinished {
        turn_id: crate::protocol::ids::TurnRef,
        outcome: TurnOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        steps_used: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        elapsed_ms: Option<u64>,
        /// Messages the turn persisted; fetch them with `session/history`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        message_ids: Option<MessageRange>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        trace_error: Option<String>,
        /// The cause of the accepted stop, when one was accepted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        stop_cause: Option<StopCause>,
        /// Workers the stop did not reach or that did not confirm an end.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        unconfirmed_workers: Option<u64>,
        /// Absent when the turn task failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        undo: Option<UndoVerdict>,
    },
    /// durable: what can be undone changed without a turn.
    #[serde(rename = "undo/changed")]
    UndoChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        undo: Option<UndoOffer>,
    },
    /// durable: the latest turn was undone. The next messages reuse the ids
    /// in `messageIds`.
    #[serde(rename = "turn/undone")]
    TurnUndone {
        turn_id: crate::protocol::ids::TurnRef,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        message_ids: Option<MessageRange>,
    },
    /// durable: the stop was accepted; it is never withdrawn. The turn
    /// ends after the step that is already running.
    #[serde(rename = "turn/stopRequested")]
    TurnStopRequested { cause: StopCause },
    /// durable: crash-recovery evidence and what the open repaired; see
    /// `SessionRecovery`. `seq` so every client sees it exactly once.
    #[serde(rename = "session/recovered")]
    SessionRecovered { recovery: SessionRecovery },
    /// durable
    #[serde(rename = "worker/queued")]
    WorkerQueued {
        task_id: String,
        delegation_prompt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        resumed_from: Option<String>,
    },
    /// durable: the prompt the worker actually received.
    #[serde(rename = "worker/prompt")]
    WorkerPrompt { task_id: String, prompt: String },
    /// durable
    #[serde(rename = "worker/started")]
    WorkerStarted { task_id: String, session_id: String },
    /// durable
    #[serde(rename = "worker/candidate")]
    WorkerCandidate {
        task_id: String,
        candidate: crate::protocol::CandidateState,
    },
    /// durable
    #[serde(rename = "worker/finished")]
    WorkerFinished { task_id: String, result: WorkResult },
    /// durable
    #[serde(rename = "worker/failed")]
    WorkerFailed { task_id: String, error: String },
    /// durable
    #[serde(rename = "worker/controlResult")]
    WorkerControlResult { task_id: String, text: String },
    /// durable: the worker accepts controls at this address.
    #[serde(rename = "worker/controlReady")]
    WorkerControlReady { address: WorkerAddress },
    /// ephemeral: message text extending the last text entry.
    #[serde(rename = "worker/activityDelta")]
    WorkerActivityDelta { task_id: String, text: String },
    /// ephemeral: a thinking chunk extending the last thinking entry.
    #[serde(rename = "worker/thinkingDelta")]
    WorkerThinkingDelta { task_id: String, text: String },
    /// ephemeral: a tool call opened or changed; replaces the entry with
    /// the same id.
    #[serde(rename = "worker/tool")]
    WorkerTool { task_id: String, tool: WorkerTool },
    /// ephemeral: a notice entry.
    #[serde(rename = "worker/activity")]
    WorkerActivity { task_id: String, text: String },
    /// durable
    #[serde(rename = "worker/inputRequested")]
    WorkerInputRequested {
        address: WorkerAddress,
        question: WorkerQuestion,
    },
    /// durable
    #[serde(rename = "worker/inputResolved")]
    WorkerInputResolved {
        address: WorkerAddress,
        request_id: String,
    },
    /// durable
    #[serde(rename = "context/status")]
    ContextStatus { status: ContextStatus },
    /// durable: proposals and rules not announced before.
    #[serde(rename = "memory/notice")]
    MemoryNotice {
        proposals: Vec<serde_json::Value>,
        rules: Vec<serde_json::Value>,
    },
    /// durable
    #[serde(rename = "workingState/changed")]
    WorkingStateChanged { state: WorkingState },
    /// durable
    #[serde(rename = "model/changed")]
    ModelChanged { identity: ModelIdentity },
    /// durable
    #[serde(rename = "admin/started")]
    AdminStarted { admin_op_id: String, label: String },
    /// durable: a worker operation (`worker/run`, …) ended.
    #[serde(rename = "admin/finished")]
    AdminFinished { outcome: AdminOutcome },
    /// durable
    #[serde(rename = "host/status")]
    HostStatus { status: HostStatus },
    /// durable: a host-side fact the user must see.
    #[serde(rename = "host/notice")]
    HostNotice { text: String },
}
