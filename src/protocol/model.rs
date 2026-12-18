use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ModelIdentity {
    pub(crate) provider_id: String,
    pub(crate) model_id: String,
    /// Absent: the provider's default effort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) effort: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ModelOption {
    pub(crate) provider_id: String,
    pub(crate) model_id: String,
    pub(crate) name: String,
    pub(crate) context_window: u64,
    /// Selectable efforts; `null` is the provider default.
    pub(crate) efforts: Vec<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) default_effort: Option<String>,
    pub(crate) current: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ModelSwitchParams {
    pub(crate) session_id: String,
    pub(crate) provider_id: String,
    pub(crate) model_id: String,
    /// The switch hides thinking or reasoning records the target API cannot
    /// carry: without `true` it fails with `CONFIRMATION_REQUIRED` and the
    /// counts, like the terminal's repeated `/model`.
    pub(crate) confirmed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ModelSetEffortParams {
    pub(crate) session_id: String,
    /// `null` selects the provider default.
    #[serde(default)]
    pub(crate) effort: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ModelChangeResult {
    pub(crate) identity: ModelIdentity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TodoStatus {
    Open,
    Done,
    Dropped,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum TodoWhen {
    /// Never produced by this server: the task_returned trigger was
    /// removed from working state. Kept so older clients, snapshots of
    /// older kernels and a TUI attached to an older kernel still decode.
    TaskReturned {
        task_id: String,
    },
    BeforeDelivery,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Todo {
    pub(crate) id: String,
    pub(crate) body: String,
    pub(crate) status: TodoStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) when: Option<TodoWhen>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkingState {
    pub(crate) revision: u64,
    pub(crate) todos: Vec<Todo>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum MemoryScope {
    Global,
    Project,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct MemoryListParams {
    pub(crate) session_id: String,
    #[serde(default)]
    #[ts(optional)]
    pub(crate) scope: Option<MemoryScope>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct MemoryShowParams {
    pub(crate) session_id: String,
    #[serde(default)]
    #[ts(optional)]
    pub(crate) scope: Option<MemoryScope>,
    /// Entry id or full reference.
    pub(crate) id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct MemorySearchParams {
    pub(crate) session_id: String,
    #[serde(default)]
    #[ts(optional)]
    pub(crate) scope: Option<MemoryScope>,
    pub(crate) query: String,
}

/// `memory/decide` and `memory/revoke`. `userConfirmed` must be `true`: the
/// desktop shell sets it only after its native confirmation dialog (D3).
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct MemoryDecideParams {
    pub(crate) session_id: String,
    #[serde(default)]
    #[ts(optional)]
    pub(crate) scope: Option<MemoryScope>,
    pub(crate) id: String,
    /// `memory/decide` only: accept or reject the proposal.
    #[serde(default)]
    #[ts(optional)]
    pub(crate) accept: Option<bool>,
    pub(crate) user_confirmed: bool,
}
