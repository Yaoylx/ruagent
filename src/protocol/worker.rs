use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// The wire-exact budget of `worker/activity`: JSON integers arrive
/// exact (`Signed` below zero, `Unsigned` at and above it), integral
/// floats arrive integral. Serde_json parses integer literals beyond
/// the u64 range as floats, so `Unsigned` covers the full exact
/// unsigned range `[0, u64::MAX]` — the half-open band `(i64::MAX,
/// u64::MAX]` that a plain `i64` would silently lose — and integral
/// floats beyond it still classify as the same out-of-range verdict
/// instead of dying in shapeless deserialization. `before` stays a
/// plain u64: negative cursors fail there exactly like any other
/// invalid type, which is correct because no negative byte position
/// is ever a parameter RANGE question. Non-integral or non-numeric
/// input is not representable here at all and stays the baseline
/// generic invalid-params parse error of every other method.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ActivityBudget {
    Signed(i64),
    Unsigned(u64),
    /// Integral float beyond the exact-integer range (including every
    /// magnitude past u64::MAX): out of range by construction, kept
    /// for the verdict message.
    IntegralFloat(f64),
}

impl ActivityBudget {
    /// The exact non-negative value, or `None` when the budget cannot
    /// represent one (negative or beyond u64::MAX) — both are the
    /// activity-specific typed range verdict of the handler, with the
    /// two bounds and the valid taskId, identical locally and through
    /// the remote projection.
    pub(crate) fn as_u64(self) -> Option<u64> {
        match self {
            Self::Signed(value) => u64::try_from(value).ok(),
            Self::Unsigned(value) => Some(value),
            Self::IntegralFloat(_) => None,
        }
    }
}

impl std::fmt::Display for ActivityBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Signed(value) => write!(f, "{value}"),
            Self::Unsigned(value) => write!(f, "{value}"),
            Self::IntegralFloat(value) => write!(f, "{value}"),
        }
    }
}

impl Serialize for ActivityBudget {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Signed(value) => serializer.serialize_i64(*value),
            Self::Unsigned(value) => serializer.serialize_u64(*value),
            Self::IntegralFloat(value) => serializer.serialize_f64(*value),
        }
    }
}

impl<'de> Deserialize<'de> for ActivityBudget {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = ActivityBudget;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an integer byte budget")
            }
            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                Ok(ActivityBudget::Signed(value))
            }
            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(ActivityBudget::Unsigned(value))
            }
            fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Self::Value, E> {
                // Integral floats are wire-expressible numbers the
                // typed range verdict honestly covers (TS `number`
                // has no integer type); non-integral ones are simply
                // not a byte budget.
                if value.is_finite() && value.fract() == 0.0 {
                    if value >= 0.0 && value < 18_446_744_073_709_551_616.0 {
                        return Ok(ActivityBudget::Unsigned(value as u64));
                    }
                    if value < 0.0 && value >= -9_223_372_036_854_775_808.0 {
                        return Ok(ActivityBudget::Signed(value as i64));
                    }
                    return Ok(ActivityBudget::IntegralFloat(value));
                }
                Err(E::custom("maxBytes must be an integer"))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

impl TS for ActivityBudget {
    type WithoutGenerics = Self;
    type OptionInnerType = Self;
    fn name(_: &ts_rs::Config) -> String {
        "number".to_owned()
    }
    fn inline(cfg: &ts_rs::Config) -> String {
        <Self as TS>::name(cfg)
    }
    fn inline_flattened(_: &ts_rs::Config) -> String {
        panic!("a budget cannot be flattened")
    }
    fn decl(_: &ts_rs::Config) -> String {
        panic!("a budget cannot be declared")
    }
    fn decl_concrete(_: &ts_rs::Config) -> String {
        panic!("a budget cannot be declared")
    }
}

/// A worker's control channel: `generation` changes when a new worker of
/// the same task registers, so a stale control is rejected.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkerAddress {
    pub(crate) task_id: String,
    pub(crate) generation: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkerQuestion {
    pub(crate) request_id: String,
    /// `session/request_permission`, `_pi/input`, `_ga/input`, …
    pub(crate) method: String,
    pub(crate) title: String,
    /// The backend's request as it sent it.
    pub(crate) details: serde_json::Value,
}

/// The closed ACP tool-status vocabulary — five values, exactly as the
/// backends emit them. `cancelled` is a terminal state antigravity uses;
/// treating it as terminal removes the tool from the open-calls table
/// (baseline kept it forever).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ToolStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
    Failed,
    Cancelled,
}

impl ToolStatus {
    pub(crate) fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// The wire string → the enum. Anything outside the closed
    /// vocabulary is a protocol violation, not a state.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "pending" => Some(Self::Pending),
            "in_progress" => Some(Self::InProgress),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// One tool call of a worker, in one line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkerTool {
    /// The ACP `toolCallId`; a later `worker/tool` with the same id
    /// replaces the entry.
    pub(crate) id: String,
    /// What the call does: the backend's title, plus the path or script it
    /// acts on when the title does not name it.
    pub(crate) title: String,
    /// The ACP status: one of the five closed-vocabulary values.
    pub(crate) status: ToolStatus,
    /// ACP kind `read` or `search`.
    pub(crate) read_only: bool,
}

/// One entry of a worker's activity. Message text and thinking extend the
/// last entry of their kind; tool output is not part of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum WorkerActivityEntry {
    Text { text: String },
    Thinking { text: String },
    Tool { tool: WorkerTool },
    Notice { text: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum WorkStatus {
    Completed,
    Failed,
    NeedsReview,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkerUsage {
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cached_read_tokens: u64,
    pub(crate) cache_creation_tokens: u64,
    pub(crate) reasoning_tokens: u64,
    pub(crate) total_tokens: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkerTest {
    pub(crate) command: String,
    pub(crate) status: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkResult {
    pub(crate) task_id: String,
    pub(crate) status: WorkStatus,
    pub(crate) summary: String,
    pub(crate) session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) usage: Option<WorkerUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) changed_files: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) tests: Option<Vec<WorkerTest>>,
    pub(crate) remaining_issues: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) worktree_path: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TaskStatus {
    Pending,
    Running,
    Completed,
    Failed,
    NeedsReview,
    Interrupted,
    Unknown,
    Abandoned,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum CandidateState {
    NotApplicable,
    Pending,
    Ready {
        /// Validated at the serde boundary: a malformed uuid is a
        /// corrupt frame the client rejects wholesale, never a
        /// silently dropped event after its seq was consumed.
        candidate_id: crate::protocol::ids::CandidateId,
        baseline_commit: String,
        candidate_commit: String,
        captured_at_ms: u64,
        /// One entry per change, such as `M src/a.rs` or `R100 old -> new`.
        changed_paths: Vec<String>,
        /// The baseline-to-candidate patch file; empty for records written
        /// before it existed. Omitted in Remote projections.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        patch_path: Option<String>,
    },
    NoChanges {
        baseline_commit: String,
    },
    Failed {
        error: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TaskSummary {
    pub(crate) task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) profile: Option<String>,
    pub(crate) status: TaskStatus,
    pub(crate) attempt: u32,
    pub(crate) created_at_ms: u64,
    pub(crate) updated_at_ms: u64,
    /// The delegation prompt as the main agent wrote it.
    pub(crate) prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) result: Option<WorkResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) last_error: Option<String>,
    pub(crate) candidate: CandidateState,
}

/// The backend's own task record, in ruagent's internal format (plan §5.1):
/// native binding, outcome, Git observations before and after, and its
/// event log path.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(
    tag = "backend",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum BackendRecord {
    Pi {
        record: serde_json::Value,
    },
    ClaudeCode {
        record: serde_json::Value,
    },
    Codex {
        record: serde_json::Value,
    },
    Antigravity {
        record: serde_json::Value,
    },
    GenericAgent {
        record: serde_json::Value,
    },
    Grok {
        record: serde_json::Value,
    },
    /// Records written before their backend kept one (older Grok tasks).
    None,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TaskDetail {
    pub(crate) summary: TaskSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) worktree_path: Option<String>,
    /// The worker's event log (`*.events.jsonl`), if the backend keeps one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) event_log: Option<String>,
    pub(crate) backend: BackendRecord,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkerTaskParams {
    pub(crate) session_id: String,
    pub(crate) task_id: String,
}

/// One light row of the worker list: everything a list cell needs,
/// never the full delegation prompt or a `WorkResult` — those stay with
/// `worker/get`. `promptPreview` is the beginning of the prompt, `result`
/// the beginning of the terminal result summary or error; both bounded on
/// character boundaries by the kernel.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkerRow {
    pub(crate) task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) profile: Option<String>,
    pub(crate) status: TaskStatus,
    pub(crate) created_at_ms: u64,
    pub(crate) updated_at_ms: u64,
    /// The beginning of the delegation prompt, bounded in characters.
    pub(crate) prompt_preview: String,
    /// Terminal tasks only: the beginning of the result summary or the
    /// error, never both and never the complete record. Absent while the
    /// task is pending or running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) result: Option<String>,
}

/// `worker/window` params: the first request of one pass through a
/// session's worker list. `rows` is the count of leading rows the same
/// reply carries (0–50).
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkerWindowParams {
    pub(crate) session_id: String,
    /// Leading row count, 0–50.
    pub(crate) rows: u32,
}

/// `worker/window` result: `ids` is the COMPLETE ordering of the
/// session's member tasks — `(createdAtMs desc, taskId desc)`, a total
/// order that never changes with status or rounds — and `rows` the
/// `WorkerRow` of the first `rows` of them, projected in the same single
/// scan the ordering came from. Every id the window lists can be re-read
/// individually through `worker/rows`.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkerWindowResult {
    pub(crate) ids: Vec<String>,
    pub(crate) rows: Vec<WorkerRow>,
}

/// `worker/rows` params: later batches and targeted re-reads of a
/// worker window. At most 50 ids; duplicates read once and answer their
/// first occurrence, in the request order. Tasks that are not members
/// of the session are absent; a read failure fails the batch and names
/// the task id in the error.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkerRowsParams {
    pub(crate) session_id: String,
    pub(crate) task_ids: Vec<String>,
}

/// `worker/activity` params: one backwards page of a task's derived
/// lookback file (iphone-loading-design-20261203 §6). `before` is the
/// byte position the previous page answered as its `b`; omitting it
/// pages from the committed end. `maxBytes` bounds the raw bytes of the
/// page, newline bytes included, and must be inside `[F, 64 KiB]` where
/// F = 16384 is the longest encoded fragment line — outside that range
/// the request is a parameter error and no page is returned.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkerActivityParams {
    pub(crate) session_id: String,
    pub(crate) task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) before: Option<u64>,
    /// Kept wire-exact (signed negatives and the full unsigned integer
    /// range survive deserialization) so out-of-range values reach the
    /// activity-specific typed range verdict instead of the shapeless
    /// parse failure — see `ActivityBudget`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub(crate) max_bytes: Option<ActivityBudget>,
}

/// One complete fragment line of the derived file, by its start
/// position. `raw` is the line exactly as written — newline terminator
/// included — so the client can byte-account positions without
/// re-encoding anything.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkerActivityLine {
    pub(crate) position: u64,
    pub(crate) raw: String,
}

/// The typed kind of persistence gap the task record proves for the
/// lookback source — decided by the authoritative backend of the
/// record read after the source length was measured, never by the
/// profile name or guessed from flags (design §1/§6). The two real
/// shapes need different wording: grok's gaps are at unknown positions
/// with later content still written; antigravity's missing content is
/// everything after the stop point. Neither knows a stop position —
/// the client must never claim one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum WorkerSourceGap {
    /// Grok skipped the lines that did not fit its per-line budget but
    /// kept writing smaller ones: gaps at unknown positions.
    SkippedLines,
    /// Antigravity stopped saving (combined budget or a write
    /// failure): everything after the stop is missing.
    StoppedSaving,
}

/// `worker/activity` result: one page of complete lines of the task's
/// derived file plus the build facts the phone needs to render the
/// lookback honestly (design §6). `lines` are in file order; `[b, e)` is
/// the byte interval they tile, `e` the `before` they were read at. The
/// next older page is requested with `before: b`; `b == 0` means the
/// start of the file. `derived` is the generation identity: it changes
/// when the generation is rebuilt, and lines of different generations
/// must never be merged. `end` is the committed length this build
/// published, `readThrough` the millisecond time the length the build
/// read to was measured. `complete` says the task record proved the
/// writers released and everything to the last complete line is
/// projected. The source flags distinguish the honest empty cases:
/// `sourceMissing` the file did not exist at this build (with
/// `neverStarted` telling whether the record proves the task never
/// ran), `sourceLen` the physical length the build read against,
/// `trailingPartial` write debris after the last complete line of a
/// terminal read, `eventsTruncated` the backend's recorded gap in its
/// own event persistence (grok/antigravity only) — with `sourceGap`
/// naming which of the two real gap shapes the record's backend
/// proves, absent whenever the flag is false.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkerActivityResult {
    pub(crate) lines: Vec<WorkerActivityLine>,
    pub(crate) b: u64,
    pub(crate) e: u64,
    pub(crate) end: u64,
    pub(crate) derived: String,
    pub(crate) read_through: u64,
    pub(crate) complete: bool,
    pub(crate) source_missing: bool,
    pub(crate) never_started: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) source_len: Option<u64>,
    pub(crate) trailing_partial: bool,
    pub(crate) events_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) source_gap: Option<WorkerSourceGap>,
}

/// Starts a worker directly, like the terminal's `/worker run` (D7: a
/// protocol method only, no UI). Completion arrives as `admin/finished`.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkerRunParams {
    pub(crate) session_id: String,
    pub(crate) profile: String,
    pub(crate) task_id: String,
    pub(crate) prompt: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum WorkerControlKind {
    Cancel,
    Steer,
    FollowUp,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkerControlParams {
    pub(crate) session_id: String,
    pub(crate) address: WorkerAddress,
    pub(crate) kind: WorkerControlKind,
    /// Required for `steer` and `followUp`.
    #[serde(default)]
    #[ts(optional)]
    pub(crate) text: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum WorkerAnswer {
    Selected { option_id: String },
    Text { value: String },
    Cancelled,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkerAnswerParams {
    pub(crate) session_id: String,
    pub(crate) address: WorkerAddress,
    pub(crate) request_id: String,
    pub(crate) answer: WorkerAnswer,
}

/// The control was put on the worker's channel; whether a question was
/// resolved shows in `worker/inputResolved`.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ControlSent {
    pub(crate) task_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum WorkerCancel {
    Sent {
        address: WorkerAddress,
    },
    AlreadySent {
        address: WorkerAddress,
    },
    Failed {
        address: WorkerAddress,
        error: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurnStopResult {
    /// One entry per active worker; empty when none was running.
    pub(crate) worker_cancels: Vec<WorkerCancel>,
}
