//! Wire shape of the memory answers — the typed results the v8 protocol
//! substitutes for untyped JSON. The vocabulary mirrors exactly the
//! fields `memory::commands` and the remote projection have always
//! emitted: the keys stay the historical snake_case document, nothing
//! optional in the data is renamed on the wire.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// One memory entry row — list, search and show share the type
/// (`MemoryEntry` of the plan): body/sources/revision are absent when
/// the answer path never carried them, so a remote list stays exactly
/// the whitelist it always was.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub(crate) struct MemoryEntry {
    #[serde(rename = "ref")]
    pub(crate) reference: String,
    pub(crate) kind: String,
    pub(crate) title: String,
    pub(crate) status: String,
    pub(crate) updated: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) sources: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) revision: Option<String>,
}

/// Proposal counters of `memory/list`: active proposals per scope and
/// the total, so a client can badge without scanning.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub(crate) struct PendingProposals {
    pub(crate) global: u64,
    pub(crate) project: u64,
    pub(crate) total: u64,
}

/// The `memory/list` answer. `warnings` carries read failures of
/// individual files; rows that did load are the answer. A remote call
/// answers project-scope rows only — the shape is the same either way,
/// with the proposal counters and warnings absent remotely exactly as
/// the untyped document never carried them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub(crate) struct MemoryListResult {
    pub(crate) entries: Vec<MemoryEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) pending_proposals: Option<PendingProposals>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) warnings: Option<Vec<String>>,
}

/// The `memory/search` answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub(crate) struct MemorySearchResult {
    pub(crate) entries: Vec<MemoryEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub(crate) warnings: Option<Vec<String>>,
}

/// The `memory/decide` answer. `lesson_ref` is `null` on a rejection,
/// exactly the key the untyped document always emitted — never omitted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub(crate) struct MemoryDecideResult {
    pub(crate) accepted: bool,
    pub(crate) lesson_ref: Option<String>,
    pub(crate) proposal_ref: String,
}

/// `revoked` when this call invalidated the entry, `unchanged` when it
/// already was.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MemoryRevokeState {
    Unchanged,
    Revoked,
}

/// The `memory/revoke` answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub(crate) struct MemoryRevokeResult {
    pub(crate) state: MemoryRevokeState,
    #[serde(rename = "ref")]
    pub(crate) reference: String,
}
