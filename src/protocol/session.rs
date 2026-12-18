use super::{HistoryRow, ModelOption, Snapshot};
use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ClientInfo {
    pub(crate) name: String,
    pub(crate) version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) device_name: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct InitializeRedeem {
    pub(crate) invite_id: String,
    pub(crate) secret: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct InitializeParams {
    pub(crate) client_info: ClientInfo,
    pub(crate) protocol_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) device_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) redeem: Option<InitializeRedeem>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AuthInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) device_token: Option<String>,
    pub(crate) scope: AuthScope,
    pub(crate) server_role: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum AuthScope {
    Local,
    Remote { granted_project_keys: Vec<String> },
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InitializeResult {
    pub(crate) protocol_version: u32,
    pub(crate) kernel_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) build_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) pid: Option<u32>,
    pub(crate) auth: AuthInfo,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectSummary {
    pub(crate) key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) is_git: Option<bool>,
    pub(crate) display_name: String,
    /// Sessions that are not archived.
    pub(crate) session_count: u32,
    /// Newest `updatedAt` of the project's sessions (UTC RFC 3339,
    /// milliseconds, `Z`): the time of its newest conversation message.
    pub(crate) last_updated: String,
}

/// Who holds a session's lock, read without taking it (`probe_owner`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum SessionOwner {
    None,
    ThisServer,
    Process {
        pid: u32,
    },
    /// Remote projection for `Process` or `OtherHost` without leaking pid/hostname.
    HeldByOther,
    /// The recorded process is gone; `session/open` may attempt the takeover.
    /// `pid` is omitted in Remote projections.
    Stale {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pid: Option<u32>,
    },
    OtherHost {
        hostname: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SessionStatus {
    Active,
    Stopped,
    Archived,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SessionListParams {
    pub(crate) project_key: String,
    #[serde(default)]
    #[ts(optional)]
    pub(crate) include_archived: Option<bool>,
    /// Targeted rows (≤ 50): only these sessions are located, read and
    /// probed — once per unique id — answered in the request order of
    /// first occurrences. Ids whose directory no longer exists are
    /// absent; a directory that persists unreadable fails the request.
    /// Archived sessions follow the same `includeArchived` filter as
    /// `session/window`: excluded unless it is explicitly true.
    /// Omitted: the unchanged full project listing.
    #[serde(default)]
    #[ts(optional)]
    pub(crate) session_ids: Option<Vec<String>>,
}

/// `session/window` params: the first request of one pass through a
/// project's session list. `rows` is the count of leading rows the same
/// reply carries (0–50); `rows: 0` is the pure id check.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SessionWindowParams {
    pub(crate) project_key: String,
    #[serde(default)]
    #[ts(optional)]
    pub(crate) include_archived: Option<bool>,
    /// Leading row count, 0–50.
    pub(crate) rows: u32,
}

/// `session/window` result: `ids` is the COMPLETE ordering of the
/// project's sessions — `(updatedAt desc, id desc)` — and `rows` the
/// `SessionSummary` of the first `rows` of them, the only sessions this
/// call probes. Every id the window lists can be re-read individually
/// through `session/list{sessionIds}` with the same `includeArchived`.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionWindowResult {
    pub(crate) ids: Vec<String>,
    pub(crate) rows: Vec<SessionSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionSummary {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) status: SessionStatus,
    /// Time of the session's last conversation message (UTC RFC 3339,
    /// milliseconds, `Z`); its creation time while it has none. Opening,
    /// closing or renaming the session does not move it.
    pub(crate) updated_at: String,
    pub(crate) model: String,
    pub(crate) tags: Vec<String>,
    pub(crate) owner: SessionOwner,
    /// Present for isolated sessions: the branch only — never the path,
    /// which stays local-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) isolation: Option<SessionIsolation>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionIsolation {
    pub(crate) branch: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SessionHistoryParams {
    pub(crate) project_key: String,
    pub(crate) session_id: String,
    /// Only messages with a smaller id; omit for the newest page.
    #[serde(default)]
    #[ts(optional)]
    pub(crate) before_message_id: Option<u64>,
    /// 1 to 100.
    pub(crate) limit: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionHistoryResult {
    pub(crate) rows: Vec<HistoryRow>,
    /// Smallest message id of this page; pass it as `beforeMessageId`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) first_message_id: Option<u64>,
    /// Largest message id of this page: with `firstMessageId` it bounds
    /// the tail range this page covers. Kernels before this change do not
    /// send it; clients must not guess a bound then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) last_message_id: Option<u64>,
    pub(crate) has_more_before: bool,
    /// The session predates message origins: runtime continuations show as
    /// user messages.
    pub(crate) legacy_format: bool,
}

/// Params of methods that take none.
#[derive(Clone, Debug, Default, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub(crate) struct NoParams {}

/// A draft session's model pick: `session/create` resolves it against the
/// project registry before the session or its first turn exists.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DraftModelSelection {
    pub(crate) provider_id: String,
    pub(crate) model_id: String,
    /// `null` sends no effort at all (the provider's unspecified default),
    /// not the registry's `defaultEffort`.
    pub(crate) effort: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SessionOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) max_steps: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) request_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) worker_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) trace_file_path: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SessionCreateParams {
    /// Local only: absolute working directory; its project is discovered from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) cwd: Option<String>,
    /// Remote only: authorized project key; server resolves root from grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) project_key: Option<String>,
    /// The first message: creation is deferred until it is sent.
    pub(crate) prompt: String,
    /// The draft's model pick; absent: the project's configured default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) model: Option<DraftModelSelection>,
    /// An effort picked without an explicit model (the client's pre-turn
    /// `/effort`): applied to the resolved default model at create, like
    /// `model.effort` — never by a second call after the first turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) effort: Option<String>,
    /// Local only: session-level configuration overrides (from TUI flags).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) overrides: Option<SessionOverrides>,
    /// Local only: create as an isolated session in the managed worktree
    /// of this project. Remote clients are rejected in the dispatch gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) isolation: Option<SessionIsolationKind>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SessionIsolationKind {
    Worktree,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SessionOpenParams {
    pub(crate) project_key: String,
    pub(crate) session_id: String,
    /// Local only: session-level configuration overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) overrides: Option<SessionOverrides>,
}

/// The creating connection is attached before the first turn starts, so it
/// receives every event of that turn after `snapshot.seq`.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionCreateResult {
    pub(crate) session_id: String,
    pub(crate) project_key: String,
    pub(crate) turn_id: crate::protocol::ids::TurnRef,
    pub(crate) snapshot: Snapshot,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SessionRef {
    pub(crate) project_key: String,
    pub(crate) session_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SessionIdParams {
    pub(crate) session_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ContextReportParams {
    pub(crate) session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) retry_failed: Option<bool>,
}

// ---------- context projection page (local hosted sessions only) ----------

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ContextProjectionParams {
    pub(crate) session_id: String,
}

/// What one `context/projectionItems` request reads: one page of a piece
/// or block scope (limit 1 to 100), the exact rows of one message, the
/// rows of the message owning one call (focused on that call), or the
/// summary of one block. The message read takes an optional
/// `fallbackCallId` hint for the lone-result case: only when the
/// message's OWN history rows are empty (a pure paired ToolResult
/// projects to zero rows — the result is displayed with its call), and
/// the hint is exactly the one ToolResult reference of the message AND
/// pairs to an existing call, the answer is the call's rows focused on
/// it. A message with rows of its own (Opaque thinking, mixed content)
/// is always answered with those rows — the hint never discards
/// content. Without a validated unique pairing there is no guessing:
/// the message's (empty) rows are returned as-is.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum ItemsRequest {
    Page {
        scope: ItemsScope,
        cursor: ItemsCursor,
        limit: u32,
    },
    Message {
        message_id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        fallback_call_id: Option<String>,
    },
    Call {
        call_id: String,
    },
    /// Active or replaced blocks alike: a replaced block's summary is
    /// still the record of what it compressed.
    Summary {
        block_id: String,
    },
}

/// Where a page reads: the contiguous messages of one current piece (its
/// exact bounds, re-validated against the segmentation), or every member
/// of one compression block (its `message_ids`, gaps never included).
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum ItemsScope {
    Piece { start_id: u64, end_id: u64 },
    Block { block_id: String },
}

/// Cursor positions are message ids inside the scope. `After`/`Before`
/// are exclusive of the cursor message (the paging direction's already
/// seen edge); `Around` centers it.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum ItemsCursor {
    Start,
    After { id: u64 },
    Before { id: u64 },
    Around { id: u64 },
}

/// `expected_revision` is the `revision` of the overview this request
/// reads against: the answer is `stale` whenever the content moved on —
/// the client discards the child response and reloads the overview.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ContextProjectionItemsParams {
    pub(crate) session_id: String,
    pub(crate) expected_revision: String,
    pub(crate) request: ItemsRequest,
}

/// The answer of `context/projectionItems`. Every variant carries the
/// revision it was read at; `stale` instead carries the CURRENT one and
/// nothing else. `Option` fields serialize as explicit `null`.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum ContextProjectionItemsResult {
    Stale {
        revision: String,
    },
    Page {
        revision: String,
        items: Vec<crate::context::projection_view::ProjectionItem>,
        has_before: bool,
        has_after: bool,
    },
    Rows {
        revision: String,
        message_id: u64,
        focus_call_id: Option<String>,
        rows: Vec<HistoryRow>,
    },
    Summary {
        revision: String,
        block_id: String,
        topic: String,
        summary: String,
        covered_messages: u32,
        active: bool,
    },
}

/// Result of methods whose effect is all there is to report.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionIdResult {
    pub(crate) session_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionCloseResult {
    pub(crate) session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TurnStopTargetTurn {
    pub(crate) turn_id: crate::protocol::ids::TurnRef,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TurnStopTargetAdmin {
    pub(crate) admin_op_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(untagged)]
pub(crate) enum StopTarget {
    Turn(TurnStopTargetTurn),
    Admin(TurnStopTargetAdmin),
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TurnStopParams {
    pub(crate) session_id: String,
    pub(crate) target: StopTarget,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SessionCloseParams {
    pub(crate) session_id: String,
    /// While a turn runs: `false` fails with `TURN_RUNNING`; `true` stops
    /// the turn and cancels the worker first, like the terminal's exit.
    pub(crate) cancel_workers: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SessionRenameParams {
    pub(crate) project_key: String,
    pub(crate) session_id: String,
    pub(crate) title: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TurnStartParams {
    pub(crate) session_id: String,
    pub(crate) text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurnStartResult {
    /// `<runId>:<turnId>`, as in every event of the turn.
    pub(crate) turn_id: crate::protocol::ids::TurnRef,
}

/// `turn/undo` parameters. `targetTurnId` pins the undo to the exact
/// offered turn (`<runId>:<turnId>`, as in every event of the turn): the
/// kernel refuses with `turnChanged` when another turn started or
/// finished since the client read the offer. Omitted, the latest turn is
/// undone — the terminal's path.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TurnUndoParams {
    pub(crate) session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) target_turn_id: Option<String>,
}

/// What `turn/undo` undid. The text is the message the turn began with.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurnUndoResult {
    pub(crate) turn_id: crate::protocol::ids::TurnRef,
    pub(crate) text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) message_ids: Option<super::MessageRange>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PlansListParams {
    pub(crate) project_key: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlanFile {
    pub(crate) name: String,
    pub(crate) bytes: u64,
    /// Unix milliseconds.
    pub(crate) modified_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PlansReadParams {
    pub(crate) project_key: String,
    pub(crate) name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlanText {
    pub(crate) name: String,
    pub(crate) text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KernelSessionStatus {
    pub(crate) session_id: String,
    pub(crate) project_key: String,
    /// Daemon-managed dream session (§3.5): no automatic attach — the
    /// desktop subscribes only while the user is looking at it.
    pub(crate) daemon_managed: bool,
    pub(crate) turn_running: bool,
    /// Task ids of the workers that run now; several run at once when the
    /// main agent dispatches them in one response.
    pub(crate) active_workers: Vec<String>,
    pub(crate) pending_questions: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct KernelConfigParams {
    /// Absolute directory; its project is discovered from it.
    pub(crate) cwd: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkerProfileSummary {
    pub(crate) name: String,
    /// `grok`, `generic_agent`, `pi`, `claude_code` or `codex`, as in config.toml.
    pub(crate) backend: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EffectiveConfig {
    pub(crate) sources: Vec<String>,
    pub(crate) model: String,
    /// Every registered model a new session can start with; `current`
    /// marks `model`.
    pub(crate) models: Vec<ModelOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) default_worker: Option<String>,
    pub(crate) worker_profiles: Vec<WorkerProfileSummary>,
    pub(crate) model_request_timeout_secs: u64,
    pub(crate) worker_run_timeout_secs: u64,
    pub(crate) max_agent_steps: u64,
    pub(crate) trace_file: String,
}

/// `kernel/config`: what `ruagent config` prints for a project, plus the
/// file paths. A configuration that fails to load is reported in `error`
/// (the text `session/create` would fail with), not as a request error, so
/// the paths to fix stay available.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KernelConfig {
    pub(crate) home: String,
    pub(crate) global_config_path: String,
    pub(crate) project_config_path: String,
    pub(crate) project_key: String,
    pub(crate) project_root: String,
    pub(crate) project_display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) effective: Option<EffectiveConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PairInviteResult {
    pub(crate) invite_id: String,
    pub(crate) secret: String,
    pub(crate) expires_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) suggested_host: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PairInviteIdParams {
    pub(crate) invite_id: String,
    /// When set, binds approve/deny to the exact pending request the UI
    /// displayed (from `pair/status.pendingId`): a swapped-out pending
    /// is rejected instead of approving a replacement (plan §5).
    #[serde(default)]
    #[ts(optional)]
    pub(crate) pending_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum PairInviteState {
    Waiting,
    Redeemed,
    Approved,
    Denied,
    Expired,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PairStatusResult {
    pub(crate) state: PairInviteState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) device_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) device_id: Option<String>,
    /// The held pending request's unique id when state==redeemed —
    /// the client echoes it in pair/approve to confirm THIS request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) pending_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PairApproveResult {
    pub(crate) device_id: String,
    pub(crate) name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PairedDeviceSummary {
    pub(crate) device_id: String,
    pub(crate) name: String,
    pub(crate) created_at: String,
    pub(crate) last_seen: String,
    pub(crate) revoked: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DeviceIdParams {
    pub(crate) device_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ProjectImportParams {
    pub(crate) cwd: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImportedProject {
    pub(crate) project_key: String,
    pub(crate) root: String,
    pub(crate) display_name: String,
    pub(crate) is_git: bool,
    pub(crate) imported_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ProjectGrantParams {
    pub(crate) device_id: String,
    pub(crate) project_key: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectGrantRecord {
    pub(crate) grant_id: String,
    pub(crate) device_id: String,
    pub(crate) project_key: String,
    pub(crate) root: String,
    pub(crate) display_name: String,
    pub(crate) granted_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ProjectConfigParams {
    pub(crate) project_key: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RemoteProjectConfig {
    pub(crate) project_key: String,
    pub(crate) display_name: String,
    pub(crate) models: Vec<ModelOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) default_worker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RemoteConfigureParams {
    pub(crate) enabled: bool,
    pub(crate) port: u16,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RemoteConfigResult {
    pub(crate) enabled: bool,
    pub(crate) port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) listen_addr: Option<String>,
    pub(crate) tailscale_installed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) tailscale_status: Option<String>,
    pub(crate) tailscale_serve_command: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AccessStatusResult {
    pub(crate) remote: RemoteConfigResult,
    pub(crate) devices: Vec<PairedDeviceSummary>,
    pub(crate) imported_projects: Vec<ImportedProject>,
    pub(crate) grants: Vec<ProjectGrantRecord>,
    /// Machine-level notification capability truth (plan stop-notifications:
    /// `access/status.notify` is the canonical capability surface; the
    /// remote `notify/status` only projects a device's own registration
    /// on top). Local-only method, so the machine's facts never cross to
    /// paired phones beyond what they strictly need.
    pub(crate) notify: AccessNotifyStatus,
}

/// The machine-level notification facts inside `access/status`.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AccessNotifyStatus {
    pub(crate) mac_banner: MacBannerState,
    pub(crate) apns: ApnsState,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DaemonStatusResult {
    pub(crate) pid: u32,
    pub(crate) protocol_version: u32,
    pub(crate) kernel_version: String,
    pub(crate) draining: bool,
    pub(crate) remote_enabled: bool,
    pub(crate) remote_port: u16,
    pub(crate) hosted_sessions: u32,
    pub(crate) sock_path: String,
    pub(crate) log_path: String,
    /// The daemon binary's own path — the desktop pins the managed
    /// instance's identity with it (plan nov29-mac-service). Empty when
    /// the path cannot be determined.
    #[serde(default)]
    pub(crate) exe_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) build_id: Option<String>,
}

/// The force-exit answer: this call started the process exit or the
/// exit was already underway.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum DaemonForceExitStatus {
    Started,
    AlreadyStarted,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DaemonForceExitResult {
    pub(crate) status: DaemonForceExitStatus,
}

/// The shutdown answer: this call initiated the drain or re-triggered
/// the retry of a drain already running.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum DaemonShutdownStatus {
    Draining,
    AlreadyDraining,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DaemonShutdownResult {
    /// `draining` when this call initiated the drain, `alreadyDraining`
    /// when it only re-triggered the drain retry.
    pub(crate) status: DaemonShutdownStatus,
}

/// One hosted session's real activity, for the desktop's stop/restart
/// confirmation (plan nov29-mac-service). Unlike `kernel/status` this
/// covers every hosted session including ones still being created.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DaemonActivitySession {
    pub(crate) session_id: String,
    pub(crate) project_key: String,
    pub(crate) turn_running: bool,
    /// An admin operation (`worker/manage`) is in progress.
    pub(crate) admin_running: bool,
    pub(crate) active_workers: Vec<String>,
    pub(crate) pending_questions: u32,
    /// The session is still being created/opened: its activity state is
    /// not fully observable yet.
    pub(crate) starting: bool,
}

// ---------- terminal-state notifications (v7, plan stop-notifications) ----------

/// The macOS banner capability of THIS daemon as the connection should
/// present it. `remote` — the concept does not apply to a phone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum MacBannerState {
    Enabled,
    Disabled,
    /// The daemon is a bare CLI install outside the desktop bundle: no
    /// bundle identity exists and nothing may be impersonated.
    UnavailableCli,
    /// The notification state file is corrupt: delivery is off until it
    /// is repaired; nothing was overwritten.
    StateCorrupt,
    /// This connection is remote; macOS banners are not its business.
    Remote,
}

/// The APNs capability honestly: unconfigured/ready/error. `detail`
/// describes the configuration or key problem WITHOUT any secret.
/// The APNs capability, one of exactly four states. `missing` names
/// only fields, never values; `detail` is the error class — neither
/// ever contains key material, tokens or paths.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum ApnsState {
    Unconfigured,
    Incomplete { missing: Vec<String> },
    Ready,
    Error { detail: String },
}

/// The notification capability projection of `notify/status`; remote
/// connections additionally see their own device's registration state.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NotifyStatusResult {
    pub(crate) mac_banner: MacBannerState,
    pub(crate) apns: ApnsState,
    /// Remote only: this device has a push token registered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) push_registered: Option<bool>,
    /// Remote only: this device's own push switch (server-persisted, the
    /// user's choice survives reinstalls of other clients).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) push_enabled: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct NotifySetMacBannerParams {
    pub(crate) enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DevicePushRegisterParams {
    /// The APNs device token as hex, exactly as
    /// `didRegisterForRemoteNotifications` delivered it. `None` means
    /// a CAPABILITY-ONLY refresh: the install has no token (a plain
    /// build overwriting a push-capable one — it must report its
    /// lost capability without inventing a carrier) and only the
    /// facts below update.
    #[serde(default)]
    pub(crate) token: Option<String>,
    pub(crate) enabled: bool,
    /// Whether THIS install can receive pushes at all (false for the
    /// plain build without the push entitlement). Absent means true —
    /// pre-field clients only existed in the push-capable world. It is
    /// a capability FACT of the current install, not a user preference:
    /// it refreshes with every registration, while `enabled` is written
    /// only at the first registration of a device.
    #[serde(default = "default_true")]
    pub(crate) push_capable: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DevicePushEnabledParams {
    pub(crate) enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DaemonActivityResult {
    pub(crate) sessions: Vec<DaemonActivitySession>,
    /// Authenticated remote devices connected right now (phones).
    pub(crate) remote_connections: u32,
    /// Sessions with any real activity (turn, admin op, active worker or
    /// pending question). Hosted-but-idle sessions do not count.
    pub(crate) active_sessions: u32,
}

// ---------- dreaming (§3.5, introduced in protocol v6) ----------

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DreamProjectParams {
    pub(crate) project_key: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DreamStrategyWire {
    Off,
    Notes,
    NotesAndBranch,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DreamHead {
    pub(crate) reference: String,
    pub(crate) oid: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DreamBranchCandidates {
    /// Ordered candidate refs (`refs/heads/…`), the remote-HEAD hit first.
    pub(crate) candidates: Vec<String>,
    /// Exactly one remote HEAD or exactly one candidate: B may preselect.
    pub(crate) reliable: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DreamingProjectInfo {
    pub(crate) key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) root: Option<String>,
    pub(crate) display_name: String,
    pub(crate) is_git: bool,
}

/// `dream/run`'s admission decision (§3.5): exactly two values exist
/// on the wire. `started` means the global slot was free AND the dream
/// session's claim succeeded AND the scheduled turn actually started
/// as a consequence of this request. `queued` means the request is
/// persisted (it can never be lost) but nothing started for it — the
/// slot was held by another run, or the dream session was occupied.
/// A hard failure is an RPC error, never a third string.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DreamRunAdmission {
    Started,
    Queued,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DreamRunResult {
    pub(crate) result: DreamRunAdmission,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DreamConfigureResult {
    pub(crate) project_key: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DreamConfigureParams {
    pub(crate) project_key: String,
    pub(crate) strategy: DreamStrategyWire,
    /// `refs/heads/<name>`; required for `notes_and_branch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) branch: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DreamRunState {
    /// A run is in flight for this project right now.
    pub(crate) running: bool,
    pub(crate) pending_manual: bool,
    pub(crate) pending_auto: bool,
    /// Human-readable one-line outcome of the last finished run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) last_result: Option<String>,
}

/// `dream/status` (§3.5): everything the dreaming page renders.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DreamStatusResult {
    pub(crate) project_key: String,
    /// `configured` is false when no config.toml exists — the strategy
    /// reports `off` and the page offers "recommended: notes".
    pub(crate) configured: bool,
    pub(crate) strategy: DreamStrategyWire,
    /// The interface recommendation for an unconfigured project (§3.4).
    pub(crate) recommended: DreamStrategyWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) branch: Option<String>,
    /// Integration-branch candidates of the source project; absent for
    /// a non-Git project (B is unselectable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) branch_candidates: Option<DreamBranchCandidates>,
    pub(crate) run: DreamRunState,
    /// Wiki `content_version` of CURRENT, if a publication exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) content_version: Option<String>,
    /// Wiki version number of CURRENT; absent before the first build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) wiki_version: Option<u32>,
    /// Count of notes the wiki has not digested yet.
    pub(crate) undigested_notes: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) reviewed_head: Option<DreamHead>,
    /// The bound branch's current tip; absent when no branch is bound
    /// or it no longer resolves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) current_head: Option<DreamHead>,
    /// The continuous dream session's id, once one exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) session_id: Option<String>,
    /// The dreaming workspace's registered project identity. Local
    /// connections get the root; remote never do (no local paths).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) dreaming_project: Option<DreamingProjectInfo>,
}

/// `dream/changed` — local initialized connections only; the page pulls
/// `dream/status` for the facts (§3.5).
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DreamChangedNotification {
    pub(crate) project_key: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum WorkerManageOp {
    Inspect {
        task_id: String,
    },
    Configure {
        task_id: String,
        config_id: String,
        value: String,
    },
    Command {
        task_id: String,
        command: String,
    },
    Import {
        profile: String,
        external_session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        cwd: Option<String>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkerManageParams {
    pub(crate) session_id: String,
    pub(crate) op: WorkerManageOp,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AdminStartedResult {
    pub(crate) admin_op_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CatalogSessionChange {
    pub(crate) session_id: String,
    pub(crate) project_key: String,
    /// Daemon-managed dream session (§3.5): the desktop never attaches
    /// automatically; quitting does not close it.
    pub(crate) daemon_managed: bool,
    pub(crate) running: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CatalogChangedNotification {
    pub(crate) project_keys: Vec<String>,
    pub(crate) sessions: Vec<CatalogSessionChange>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SessionDeleteParams {
    pub(crate) project_key: String,
    pub(crate) session_id: String,
    /// Inspect only: nothing is deleted, the report carries the facts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) inspect: Option<bool>,
    /// Confirmed deletion bound to the inspected digest; `branch` only for
    /// unproven branches ("keep" | "delete").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) confirm: Option<SessionDeleteConfirm>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SessionDeleteConfirm {
    pub(crate) digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) branch: Option<String>,
}

/// The delete report is protocol-shaped JSON produced by the kernel; the
/// exact wire shape follows the kernel structs (serde JSON).
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionDeleteResult {
    pub(crate) session_id: String,
    pub(crate) deleted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) report: Option<DeleteReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) retained_branch: Option<RetainedBranch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) leftover: Option<String>,
    /// Non-fatal warnings of an otherwise successful deletion.
    #[serde(default)]
    pub(crate) warnings: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SessionForkParams {
    pub(crate) project_key: String,
    pub(crate) session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) title: Option<String>,
    /// Fork into a new isolated checkout instead of the main directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) isolation: Option<SessionIsolationKind>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionForkResult {
    pub(crate) session_id: String,
    pub(crate) project_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) checkout: Option<SessionIsolation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DeleteBranchChoice {
    Keep,
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DeleteReportKind {
    Plain,
    Ready,
    Unmerged,
    Dirty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DeleteCheckoutState {
    Present,
    Gone,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeleteCheckoutReport {
    pub(crate) state: DeleteCheckoutState,
    pub(crate) path: String,
    pub(crate) branch: String,
    pub(crate) base: String,
    /// HEAD of the checkout itself, when present.
    pub(crate) head: Option<String>,
    /// Tip of the session branch; `None` when the branch is gone.
    pub(crate) tip: Option<String>,
    /// Main directory's branch and commit; `None` when detached/unborn.
    pub(crate) target: Option<DeleteTarget>,
    /// Display-only ahead count target..tip.
    pub(crate) ahead: Option<u64>,
    /// Tip proven merged into the main directory target with no upstream.
    pub(crate) proven: bool,
    pub(crate) upstream_set: bool,
    /// Why `proven` is false, for the dialog.
    pub(crate) unproven_reason: Option<String>,
    /// Dirty display entries, at most 20.
    pub(crate) dirty: Vec<String>,
    pub(crate) dirty_total: usize,
    /// Ignored entries, at most 20.
    pub(crate) ignored: Vec<String>,
    pub(crate) ignored_total: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeleteTarget {
    pub(crate) name: String,
    pub(crate) oid: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeleteReport {
    pub(crate) kind: DeleteReportKind,
    pub(crate) title: String,
    /// True on a confirmation answer whose digest no longer matched: the
    /// facts changed between inspection and confirmation.
    pub(crate) changed: bool,
    pub(crate) digest: Option<String>,
    pub(crate) checkout: Option<DeleteCheckoutReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RetainedBranch {
    pub(crate) name: String,
    /// The branch tip re-read after the outcome; `None` = unknown.
    pub(crate) tip: Option<String>,
    pub(crate) reason: String,
    pub(crate) title: String,
}
