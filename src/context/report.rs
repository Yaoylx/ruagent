//! The domain shape of the local `context/report` document — what the
//! runtime assembles before any boundary serializes it. The historical
//! report is a snake_case JSON document whose null-valued keys are
//! real answers (no data yet), so every optional field here serializes
//! its `null` explicitly; nothing is ever omitted. The model's
//! `context_status` tool and the RPC handler both derive their output
//! from this one value, byte-for-byte what the untyped document was.

use serde::Serialize;

/// One partition of a manifest as displayed — the persisted shape
/// minus nothing.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct ManifestPartition {
    pub(crate) name: String,
    pub(crate) estimated_tokens: u64,
    pub(crate) bytes: u64,
    pub(crate) reference: Option<String>,
}

/// The budget of one manifest as displayed: the persisted `pressure`
/// key answered under its display name `occupancy`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct ManifestBudget {
    pub(crate) method: String,
    pub(crate) local_estimate: u64,
    pub(crate) calibrated: bool,
    pub(crate) calibration_note: String,
    pub(crate) calibration_status: Option<String>,
    pub(crate) estimate: u64,
    pub(crate) capacity: u64,
    pub(crate) safety_margin: u64,
    pub(crate) tool_reserve: u64,
    pub(crate) occupancy: f64,
    pub(crate) zone: String,
    pub(crate) remaining: i128,
    pub(crate) allowed: bool,
}

/// The full content of one displayed manifest: the persisted manifest
/// minus `input_items`, its budget's `pressure` answered as
/// `occupancy`. Null-valued keys are real answers — never omitted.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ManifestContent {
    pub(crate) request_id: String,
    pub(crate) model: String,
    pub(crate) protocol: String,
    pub(crate) policy_version: String,
    pub(crate) capability_version: String,
    pub(crate) view_revision: u64,
    pub(crate) memory_snapshot_revision: u64,
    pub(crate) partitions: Vec<ManifestPartition>,
    pub(crate) total_estimate: u64,
    pub(crate) budget: ManifestBudget,
    pub(crate) request_hash: String,
    pub(crate) raw_usage: Option<serde_json::Value>,
    pub(crate) actual_input: Option<u64>,
    pub(crate) cached_read: Option<u64>,
    pub(crate) cached_created: Option<u64>,
    pub(crate) maintenance: bool,
    pub(crate) first_changed_position: Option<u64>,
    pub(crate) estimated_reprocess_tokens: u64,
    pub(crate) largest: Vec<ManifestPartition>,
    pub(crate) model_identity: Option<String>,
}

impl Serialize for ManifestContent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(20))?;
        map.serialize_entry("request_id", &self.request_id)?;
        map.serialize_entry("model", &self.model)?;
        map.serialize_entry("protocol", &self.protocol)?;
        map.serialize_entry("policy_version", &self.policy_version)?;
        map.serialize_entry("capability_version", &self.capability_version)?;
        map.serialize_entry("view_revision", &self.view_revision)?;
        map.serialize_entry("memory_snapshot_revision", &self.memory_snapshot_revision)?;
        map.serialize_entry("partitions", &self.partitions)?;
        map.serialize_entry("total_estimate", &self.total_estimate)?;
        map.serialize_entry("budget", &self.budget)?;
        map.serialize_entry("request_hash", &self.request_hash)?;
        map.serialize_entry("raw_usage", &self.raw_usage)?;
        map.serialize_entry("actual_input", &self.actual_input)?;
        map.serialize_entry("cached_read", &self.cached_read)?;
        map.serialize_entry("cached_created", &self.cached_created)?;
        map.serialize_entry("maintenance", &self.maintenance)?;
        map.serialize_entry("first_changed_position", &self.first_changed_position)?;
        map.serialize_entry(
            "estimated_reprocess_tokens",
            &self.estimated_reprocess_tokens,
        )?;
        map.serialize_entry("largest", &self.largest)?;
        map.serialize_entry("model_identity", &self.model_identity)?;
        map.end()
    }
}

/// One request manifest as the report carries it: `input_items`
/// stripped, the budget's `pressure` renamed `occupancy`, every
/// null-valued key kept explicitly.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct ManifestView {
    #[serde(flatten)]
    pub(crate) content: ManifestContent,
}

/// The historical document never emitted a bare `null` for a manifest
/// slot: the untyped code serialized `Option<&RequestManifest>` and
/// then reached into the value through serde_json's mutable indexing,
/// whose auto-vivification turned the missing manifest's `null` into
/// `{"budget": null}` — the degenerate stub the persisted document
/// carries for pre-manifest entries. This serializer reproduces that
/// exact shape: `None` writes `{"budget": null}`, `Some` writes the
/// full manifest content.
fn serialize_manifest_slot<S: serde::Serializer>(
    view: &Option<ManifestView>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match view {
        Some(view) => view.serialize(serializer),
        None => {
            use serde::ser::SerializeMap;
            let mut map = serializer.serialize_map(Some(1))?;
            map.serialize_entry("budget", &Option::<()>::None)?;
            map.end()
        }
    }
}

/// A protection-reasons record of the report.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct ProtectedRecord {
    #[serde(rename = "ref")]
    pub(crate) reference: String,
    pub(crate) protection_reasons: Vec<String>,
}

impl From<&super::request_budget::Partition> for ManifestPartition {
    fn from(partition: &super::request_budget::Partition) -> Self {
        Self {
            name: partition.name.clone(),
            estimated_tokens: partition.estimated_tokens,
            bytes: partition.bytes as u64,
            reference: partition.reference.clone(),
        }
    }
}

impl From<&super::request_budget::BudgetReport> for ManifestBudget {
    fn from(budget: &super::request_budget::BudgetReport) -> Self {
        Self {
            method: budget.method.clone(),
            local_estimate: budget.local_estimate,
            calibrated: budget.calibrated,
            calibration_note: budget.calibration_note.clone(),
            calibration_status: budget.calibration_status.clone(),
            estimate: budget.estimate,
            capacity: budget.capacity,
            safety_margin: budget.safety_margin,
            tool_reserve: budget.tool_reserve,
            occupancy: budget.occupancy,
            zone: budget.zone.clone(),
            remaining: budget.remaining,
            allowed: budget.allowed,
        }
    }
}

impl From<&super::request_budget::RequestManifest> for ManifestView {
    fn from(manifest: &super::request_budget::RequestManifest) -> Self {
        Self {
            content: ManifestContent {
                request_id: manifest.request_id.clone(),
                model: manifest.model.clone(),
                protocol: manifest.protocol.clone(),
                policy_version: manifest.policy_version.clone(),
                capability_version: manifest.capability_version.clone(),
                view_revision: manifest.view_revision,
                memory_snapshot_revision: manifest.memory_snapshot_revision,
                partitions: manifest.partitions.iter().map(Into::into).collect(),
                total_estimate: manifest.total_estimate,
                budget: (&manifest.budget).into(),
                request_hash: manifest.request_hash.clone(),
                raw_usage: manifest.raw_usage.clone(),
                actual_input: manifest.actual_input,
                cached_read: manifest.cached_read,
                cached_created: manifest.cached_created,
                maintenance: manifest.maintenance,
                first_changed_position: manifest.first_changed_position.map(|p| p as u64),
                estimated_reprocess_tokens: manifest.estimated_reprocess_tokens,
                largest: manifest.largest.iter().map(Into::into).collect(),
                model_identity: manifest.model_identity.clone(),
            },
        }
    }
}

/// Message/block count pairs.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct CountPair {
    pub(crate) raw: u64,
    pub(crate) visible: u64,
}

/// Active/inactive compression block counts.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct BlockCountPair {
    pub(crate) active: u64,
    pub(crate) inactive: u64,
}

/// The domain context report — every key the historical document
/// carried, `null` where the untyped document emitted `null`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct ContextReport {
    pub(crate) snapshot_revision: u64,
    #[serde(serialize_with = "serialize_manifest_slot")]
    pub(crate) last_sent: Option<ManifestView>,
    #[serde(serialize_with = "serialize_manifest_slot")]
    pub(crate) next_preview: Option<ManifestView>,
    pub(crate) calibration_status: Option<String>,
    pub(crate) next_preview_status: String,
    pub(crate) pending_tool_results: u64,
    pub(crate) message_counts: CountPair,
    pub(crate) block_counts: BlockCountPair,
    pub(crate) last_ref: Option<String>,
    pub(crate) latest_real_user_ref: Option<String>,
    pub(crate) active_ranges: Vec<super::runtime::ContextBlockStatus>,
    pub(crate) uncompressed_ranges: Vec<super::runtime::ContextMessageRange>,
    pub(crate) protected_records: Vec<ProtectedRecord>,
    pub(crate) largest: Vec<ManifestPartition>,
    /// `actual_input - total_estimate` of the newest sent request —
    /// wide arithmetic exactly like the untyped document computed it.
    pub(crate) actual_minus_estimate: Option<i128>,
    pub(crate) cache_read_ratio: Option<f64>,
    pub(crate) partition_denominator: String,
    pub(crate) warning_occupancy: f64,
    pub(crate) compression_occupancy: f64,
    pub(crate) before_delivery_intents: Vec<serde_json::Value>,
    /// The task_returned reminder machinery is gone; this stays a fixed
    /// empty array for clients rendering the block (§2.6).
    pub(crate) intent_reminders: Vec<String>,
    pub(crate) warnings: Vec<String>,
    pub(crate) new_long_term_rules: Vec<serde_json::Value>,
}
