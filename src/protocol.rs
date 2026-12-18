//! Wire types of the app-server protocol (plan §5). They are defined apart
//! from the internal types and converted explicitly, so a change of an
//! internal persisted format does not change the protocol by accident.
//! `generate-ts` exports every type here to TypeScript.

mod context;
mod events;
pub(crate) mod export_ts;
mod history;
pub(crate) mod ids;
mod memory;
mod methods;
mod model;
mod notice;
mod session;
mod snapshot;
mod worker;

pub(crate) use context::*;
pub(crate) use events::*;
pub(crate) use history::*;
pub(crate) use memory::*;
pub(crate) use methods::*;
pub(crate) use model::*;
pub(crate) use notice::*;
pub(crate) use session::*;
pub(crate) use snapshot::*;
pub(crate) use worker::*;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Bumped on every incompatible change; `initialize` rejects any other
/// version (`PROTOCOL_MISMATCH`), there is no compatibility layer.
/// v4: multi-client daemon protocol — `initialize` auth/redeem,
/// `turn/stop` target identity (`turnId` | `adminOpId`), remote
/// authorization/projection error codes (`NotAuthorized`, `DeviceRevoked`,
/// `GrantStale`, `TurnMismatch`, `Draining`), pairing/access/daemon methods,
/// `catalog/changed`.
/// v5: single-step compression — `ContextStatus.compression` (the forced
/// compression state machine is gone) and `commitClaimed` everywhere (the
/// checkpoint commit race is gone) removed.
/// v6: dreaming — `dream/status`, `dream/configure`, `dream/run` and the
/// `dream/changed` notification; `daemonManaged` on kernel/catalog session
/// entries; the interactive history-inspection method is retired.
/// v7: unifies dreaming with the id-window catalog — `session/window`,
/// the `sessionIds` selector of `session/list`, `worker/window`,
/// `worker/rows` and on-demand worker lookback `worker/activity`.
/// It also includes terminal notifications (`notify/status`, local `notify/setMacBanner`,
/// remote `device/pushRegister`, `device/pushEnabled`, `device/pushUnregister`,
/// and `notify/event`). Initialize requires exactly v7.
/// v8: typed states, ids and results — worker rows carry `phase`
/// (the shared transition table), tool status is the five-value closed
/// enum including `cancelled`, worker candidates are the tagged state,
/// turn/message ids are strict structured strings, APNs and daemon
/// answers are closed enums, the seven serde_json::Value results are
/// typed, `context/report` is local-only with `context/summary` for
/// remote, and `worker/recover` answers TaskDetail. Initialize requires
/// exactly v8.
pub(crate) const PROTOCOL_VERSION: u32 = 8;

pub(crate) const PARSE_ERROR: i64 = -32700;
pub(crate) const INVALID_REQUEST: i64 = -32600;
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;
pub(crate) const INVALID_PARAMS: i64 = -32602;
pub(crate) const INTERNAL_ERROR: i64 = -32603;
/// Every business error; `data.code` says which.
pub(crate) const SERVER_ERROR: i64 = -32000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum ErrorCode {
    NotInitialized,
    ProtocolMismatch,
    NotAuthorized,
    DeviceRevoked,
    GrantStale,
    TurnMismatch,
    Draining,
    SessionOwned,
    SessionNotHosted,
    SessionNotAttached,
    TurnRunning,
    NotRunning,
    /// `turn/undo`: the latest turn cannot be undone; `message` says why.
    UndoRefused,
    ConfirmationRequired,
    WorkerNotActive,
    WorkerGenerationChanged,
    InvalidPath,
    LimitExceeded,
    KernelError,
    /// The fixed recognizable category of `-32602` errors: the JSON-RPC
    /// code already says the params are invalid, this tag lets a remote
    /// client classify it identically through the projection (the
    /// templated message alone cannot).
    InvalidParams,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RpcErrorData {
    pub(crate) code: ErrorCode,
    /// `SESSION_OWNED`: who holds the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) owner: Option<SessionOwner>,
    /// `CONFIRMATION_REQUIRED` of `model/switch`: records the switch hides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) hidden_thinking: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) hidden_reasoning: Option<u32>,
    /// `session/create`: session id when directory creation succeeded before
    /// bootstrap or initial `start_turn` failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) session_id: Option<String>,
    /// A targeted worker read (`worker/rows`, `worker/get`): the task id
    /// whose record the error is about — a validated kernel identifier,
    /// never parsed out of free text and never carrying detail itself.
    /// It survives the remote error projection so the phone can mark the
    /// exact row failed without seeing the local diagnostic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) task_id: Option<String>,
    /// `TURN_MISMATCH`: the currently active turn id, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) current_turn_id: Option<String>,
    /// `TURN_MISMATCH`: the currently active admin op id, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) current_admin_op_id: Option<String>,
    /// `session/create` post-admission failures: true when the session
    /// exists AND the first turn was admitted (attach/subscribe failed
    /// after) — the error must not read as "nothing was created".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) turn_admitted: Option<bool>,
    /// `CONFIRMATION_REQUIRED` of `session/delete`: the current delete
    /// report — nothing was deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    /// Boxed: the report is large and rides only rare errors; keeping it
    /// out of the inline size keeps every RPC error small (clippy
    /// result_large_err / large_enum_variant parity with baseline).
    pub(crate) delete_report: Option<Box<DeleteReport>>,
    /// Numeric parameter bounds of an `INVALID_PARAMS` rejection — the
    /// `[min, max]` range the offending parameter must stay inside
    /// (`worker/activity` maxBytes is the first user). Typed bare
    /// numbers, never formatted text and never anything path- or
    /// host-shaped; they survive the remote error projection verbatim
    /// because the phone enforces the same range client-side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) min: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) max: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) server_protocol_version: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
pub(crate) struct RpcError {
    pub(crate) code: i64,
    pub(crate) message: String,
    /// Boxed: the data struct rides rare business errors only, and an
    /// inline copy made EVERY `Result<T, RpcError>` in the daemon
    /// triple-digit bytes wide (clippy result_large_err). The wire
    /// bytes are identical — serde never sees the box.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) data: Option<Box<RpcErrorData>>,
}

impl RpcError {
    pub(crate) fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// A business error (`-32000`) with `data.code`.
    pub(crate) fn server(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code: SERVER_ERROR,
            message: message.into(),
            data: Some(Box::new(RpcErrorData {
                code,
                server_protocol_version: None,
                owner: None,
                hidden_thinking: None,
                hidden_reasoning: None,
                session_id: None,
                task_id: None,
                current_turn_id: None,
                current_admin_op_id: None,
                turn_admitted: None,
                delete_report: None,
                min: None,
                max: None,
            })),
        }
    }

    pub(crate) fn with_session_id(mut self, session_id: String) -> Self {
        if let Some(data) = self.data.as_mut() {
            data.session_id = Some(session_id);
        }
        self
    }

    /// Binds the error to the task id it is about. The id is re-validated
    /// HERE (not assumed validated at the read or call site): a task id
    /// may originate in the client's own params, and `data.taskId`
    /// survives the remote error projection, so a non-conforming id is
    /// never bound — an invalid id never leaves the daemon in either the
    /// structured field or the templated remote message.
    pub(crate) fn with_task_id(mut self, task_id: &str) -> Self {
        if let Some(data) = self.data.as_mut()
            && is_valid_task_id(task_id)
        {
            data.task_id = Some(task_id.to_owned());
        }
        self
    }

    pub(crate) fn kernel(error: impl std::fmt::Display) -> Self {
        Self::server(ErrorCode::KernelError, error.to_string())
    }

    /// The baseline `-32602` shape — no structured data — unchanged
    /// for every existing method of the desktop and TUI. Only
    /// `worker/activity` uses `invalid_params_typed`.
    pub(crate) fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }

    /// `-32602` with structured data, scoped to `worker/activity`:
    /// the fixed recognizable `INVALID_PARAMS` category, the typed
    /// numeric `[min, max]` bounds the parameter must stay inside and
    /// the validated task id — everything a remote client needs, and
    /// nothing any existing method's error shape changes over. The
    /// remote projection keys off `data.code`, which is exactly why
    /// the category must be here: a bare `-32602` without data is
    /// templated as KERNEL_ERROR on the wire.
    pub(crate) fn invalid_params_typed(
        message: impl Into<String>,
        bounds: Option<(u64, u64)>,
    ) -> Self {
        let mut error = Self::server(ErrorCode::InvalidParams, message);
        error.code = INVALID_PARAMS;
        if let (Some(data), Some((min, max))) = (error.data.as_mut(), bounds) {
            data.min = Some(min);
            data.max = Some(max);
        }
        error
    }
}

/// Request ids are numbers or strings (JSON-RPC 2.0); notifications have none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(untagged)]
pub(crate) enum RequestId {
    Number(i64),
    Text(String),
}

/// The shape of one task id on the wire: lowercase, digits, `-`/`_`, at
/// most 64 bytes — the same rule the task store applies to directory
/// names, so a malformed id can never reach disk logic.
pub(crate) fn is_valid_task_id(task_id: &str) -> bool {
    !task_id.is_empty()
        && task_id.len() <= 64
        && task_id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
}
