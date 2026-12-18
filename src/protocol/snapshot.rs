use super::{
    ModelIdentity, RetryState, SessionStatus, UndoOffer, WorkerActivityEntry, WorkerAddress,
    WorkerQuestion, WorkingState,
};
use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum MessageKind {
    Answer,
    Reasoning,
    Commentary,
    Refusal,
}

/// Budget facts behind the status line; absent fields are unknown.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContextStatus {
    /// (estimate + estimation margin) / capacity. Older kernels sent
    /// `pressure` instead, which is not read: their occupancy is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) occupancy: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) zone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) cache_read_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) prediction_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) prediction_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) calibration_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) budget: Option<ContextBudget>,
    /// The active model's explicit limits; absent until a model is
    /// configured. Clients decompose capacity as
    /// `min(contextWindow - maxOutputTokens, maxInputTokens)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) limits: Option<ContextLimits>,
    /// The newest sent request's provider usage: that request's complete
    /// input count, never the current context size. `sameConfig` is the
    /// full model-configuration identity comparison; when false the
    /// numbers belong to another configuration and no ratio is shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) last_sent: Option<ContextLastSent>,
}

/// The active model's explicit limits, as configured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContextLimits {
    pub(crate) context_window: u64,
    pub(crate) max_input_tokens: u64,
    pub(crate) max_output_tokens: u64,
}

/// The newest sent request's provider usage, cache read and cache create
/// being distinct fields that may independently be unreported. `sameConfig`
/// is three-valued: true same full configuration, false a known mismatch,
/// absent when either identity is unknown — an older manifest never proves
/// a change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContextLastSent {
    pub(crate) model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) actual_input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) cached_read: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) cached_created: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) same_config: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContextBudget {
    pub(crate) local_estimate: u64,
    pub(crate) estimate: u64,
    pub(crate) capacity: u64,
    /// The estimation margin: what `estimate` may fall short by.
    pub(crate) safety_margin: u64,
    /// Room for tool results, counted only by the send check.
    pub(crate) tool_reserve: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionInfo {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) status: SessionStatus,
    pub(crate) project_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) root: Option<String>,
    /// Isolated sessions: branch and base commit; `path` is stripped for
    /// remote clients (local-only fact).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) checkout: Option<SessionCheckoutInfo>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionCheckoutInfo {
    pub(crate) branch: String,
    pub(crate) base: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) path: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostInfo {
    pub(crate) pid: u32,
    /// The hosted session's own run id — the `<runId>` prefix every event
    /// id and trace row of THIS host carries; a client must not guess it
    /// from project config (plan §10.3 `/trace`).
    pub(crate) run_id: String,
    /// The trace file THIS host writes, after session overrides — the
    /// only honest source for a client's `/trace` (kernel/config is the
    /// project's default, not the hosted fact).
    pub(crate) trace_file: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum HostStatus {
    Running,
    Closing,
    Closed,
    Failed { message: String },
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialMessage {
    pub(crate) message_id: crate::protocol::ids::MessageRef,
    pub(crate) kind: MessageKind,
    pub(crate) text: String,
    /// `true` once `message/completed` landed for this id; absent on
    /// kernels before the in-place completion change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) completed: Option<bool>,
    /// The persisted message this completion is the display of (same
    /// meaning as `message/completed.sourceMessageId`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) source_message_id: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ActiveTurn {
    pub(crate) turn_id: crate::protocol::ids::TurnRef,
    pub(crate) text: String,
    pub(crate) started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) step: Option<u32>,
    pub(crate) stop_requested: bool,
    /// Text of the turn not yet in history; `message/completed` replaces a
    /// partial message with the same id.
    pub(crate) partial_messages: Vec<PartialMessage>,
    /// `lastMessageId` when the turn was claimed; the turn's input is
    /// `beforeMessageId + 1`. Absent on kernels before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) before_message_id: Option<u64>,
    /// The retry wait in effect at the snapshot, if any: reconnecting
    /// clients continue the countdown from `deadlineMs` instead of
    /// looking idle or stuck.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) retry: Option<RetryState>,
    /// Who the input is attributed to (§3.2): `user_input` or
    /// `runtime_continuation`. Absent on kernels before this field —
    /// those sessions only ever ran user input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) origin: Option<String>,
}

/// The wire shape of the worker phase — the same closed machine every
/// end runs, tagged for the object notation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum WorkerPhase {
    Queued,
    Running,
    Working,
    Finished { status: crate::protocol::WorkStatus },
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkerView {
    pub(crate) task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) address: Option<WorkerAddress>,
    pub(crate) phase: WorkerPhase,
    /// The newest activity entries, up to 64 KiB of text; the full record
    /// is the event log of `worker/get`.
    pub(crate) activity: Vec<WorkerActivityEntry>,
    /// Older entries were dropped to keep the snapshot within its byte
    /// budget — clients note it instead of presenting the visible head
    /// as the beginning of the record.
    pub(crate) activity_truncated: bool,
    pub(crate) pending_questions: Vec<WorkerQuestion>,
}

/// `session/attach` (plan §5.4). Apply only durable events with `seq`
/// greater than `seq`; on a gap, an epoch change or `session/lagged`,
/// attach again.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    pub(crate) session: SessionInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) host: Option<HostInfo>,
    pub(crate) status: HostStatus,
    pub(crate) model: ModelIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) active_turn: Option<ActiveTurn>,
    /// Label of the running worker operation (`worker/run`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) admin_running: Option<String>,
    /// Identity of the running admin operation, for targeted `turn/stop`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) admin_op_id: Option<String>,
    pub(crate) workers: Vec<WorkerView>,
    /// The latest finished turn and whether it can be undone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) undo: Option<UndoOffer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) context: Option<ContextStatus>,
    pub(crate) working_state: WorkingState,
    pub(crate) epoch: String,
    pub(crate) seq: u64,
}

#[cfg(test)]
mod tests {
    /// The v8 worker view wire shape: the tagged phase object, the
    /// address structure and the pending questions all deserialize
    /// exactly as the snapshot emits them — a regression here is a wire
    /// break, never a silent display fallback.
    #[test]
    fn worker_view_wire_roundtrip() {
        let text = r#"{
            "taskId": "task-9",
            "address": {"taskId": "task-9", "generation": "00000000-0000-0000-0000-0000000000aa"},
            "phase": {"kind": "running"},
            "activity": [{"kind": "text", "text": "did work"}],
            "activityTruncated": false,
            "pendingQuestions": [{"requestId": "q-1", "method": "mcp/elicitation/create", "title": "which?", "details": {}}]
        }"#;
        let view: crate::protocol::WorkerView =
            serde_json::from_str(text).expect("the v8 wire shape deserializes");
        assert!(matches!(view.phase, crate::protocol::WorkerPhase::Running));
        let roundtrip = serde_json::to_value(&view).expect("serializes");
        assert_eq!(roundtrip["phase"], serde_json::json!({"kind": "running"}));
    }
}
