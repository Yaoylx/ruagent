//! Wire shape of the context map view (§5) — the types the client renders,
//! defined here so the protocol never imports context internals.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) enum MapClassKey {
    Policy,
    Tools,
    Memory,
    History,
    Conversation,
    Results,
    Runtime,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MapItem {
    pub(crate) name: String,
    /// How many pieces of the request it gathers (a tool's results, the
    /// model's text blocks).
    pub(crate) count: u32,
    pub(crate) tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MapClass {
    pub(crate) key: MapClassKey,
    pub(crate) label: String,
    pub(crate) tokens: u64,
    pub(crate) items: Vec<MapItem>,
}

/// The newest request that was sent, as its manifest tells.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LastSent {
    pub(crate) model: String,
    pub(crate) actual_input: Option<u64>,
    pub(crate) cached_read: Option<u64>,
    pub(crate) cached_created: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContextMapView {
    pub(crate) capacity: u64,
    pub(crate) estimate: u64,
    pub(crate) local_estimate: u64,
    pub(crate) calibration: Option<String>,
    /// The estimation margin: what the estimate may fall short by.
    pub(crate) safety_margin: u64,
    /// Room for tool results, counted only by the send check.
    pub(crate) tool_reserve: u64,
    /// (estimate + safety_margin) / capacity.
    pub(crate) occupancy: f64,
    pub(crate) zone: String,
    pub(crate) warning_occupancy: f64,
    pub(crate) compression_occupancy: f64,
    /// The numbers are those of the last request that could be predicted:
    /// the next one cannot be until every tool result is in.
    pub(crate) stale: bool,
    /// The request is a compression request, whose tools are fewer.
    pub(crate) maintenance: bool,
    pub(crate) classes: Vec<MapClass>,
    pub(crate) last: Option<LastSent>,
    /// The latest requests' inputs, as predicted when they were made, in the
    /// unit of `estimate`; oldest first.
    pub(crate) series: Vec<u64>,
    /// The estimate at which occupancy reaches the 90% reminder line,
    /// at the current estimation margin.
    pub(crate) compress_at: u64,
    pub(crate) headroom_requests: Option<u64>,
}

/// The wire form of one request manifest inside `context/report`: the
/// persisted manifest as displayed — `inputItems` stripped, the
/// budget's `pressure` key answered as `occupancy`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) struct ReportPartition {
    pub(crate) name: String,
    pub(crate) estimated_tokens: u64,
    pub(crate) bytes: u64,
    /// The persisted manifest emits this key even when null — a real
    /// answer, never omitted (context/request_budget.rs has no skip).
    pub(crate) reference: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) struct ReportBudget {
    pub(crate) method: String,
    pub(crate) local_estimate: u64,
    pub(crate) calibrated: bool,
    pub(crate) calibration_note: String,
    /// Older persisted manifests emit it explicitly null (the domain
    /// report's budget view carries no skip either).
    #[serde(default)]
    pub(crate) calibration_status: Option<String>,
    pub(crate) estimate: u64,
    pub(crate) capacity: u64,
    pub(crate) safety_margin: u64,
    pub(crate) tool_reserve: u64,
    /// Occupancy, (estimate + safety_margin) / capacity — the wire key
    /// is `occupancy` (the persisted file still calls it `pressure`).
    pub(crate) occupancy: f64,
    pub(crate) zone: String,
    #[ts(type = "number")]
    pub(crate) remaining: i128,
    pub(crate) allowed: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) struct ReportManifest {
    pub(crate) request_id: String,
    pub(crate) model: String,
    pub(crate) protocol: String,
    pub(crate) policy_version: String,
    pub(crate) capability_version: String,
    pub(crate) view_revision: u64,
    pub(crate) memory_snapshot_revision: u64,
    pub(crate) partitions: Vec<ReportPartition>,
    pub(crate) total_estimate: u64,
    #[serde(default)]
    pub(crate) budget: Option<ReportBudget>,
    pub(crate) request_hash: String,
    #[serde(default)]
    pub(crate) raw_usage: serde_json::Value,
    // The usage nulls are real answers of the display document — the
    // persisted manifest never omitted them (no skip in
    // context/request_budget.rs). `default` only tolerates manifests
    // persisted before these keys existed on the decode side.
    #[serde(default)]
    pub(crate) actual_input: Option<u64>,
    #[serde(default)]
    pub(crate) cached_read: Option<u64>,
    #[serde(default)]
    pub(crate) cached_created: Option<u64>,
    pub(crate) maintenance: bool,
    #[serde(default)]
    pub(crate) first_changed_position: Option<u64>,
    pub(crate) estimated_reprocess_tokens: u64,
    #[serde(default)]
    pub(crate) largest: Vec<ReportPartition>,
    #[serde(default)]
    pub(crate) model_identity: Option<String>,
}

/// A protection-reasons record of the report.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) struct ProtectedRecord {
    #[serde(rename = "ref")]
    pub(crate) reference: String,
    pub(crate) protection_reasons: Vec<String>,
}

/// Message/block count pairs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CountPair {
    pub(crate) raw: u64,
    pub(crate) visible: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct BlockCounts {
    pub(crate) active: u64,
    pub(crate) inactive: u64,
}

/// One message range of the report, exactly the kernel's shape.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) struct MessageRangeView {
    pub(crate) start_ref: String,
    pub(crate) end_ref: String,
    pub(crate) message_count: u64,
}

/// One compression block of the report.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) struct BlockRangeView {
    pub(crate) block_id: String,
    pub(crate) active: bool,
    pub(crate) start_ref: String,
    pub(crate) end_ref: String,
    pub(crate) covered_message_count: u64,
    pub(crate) topic: String,
}

/// A manifest as the report carries it: the full shape, or the
/// degenerate stub persisted before the manifest fields existed
/// (only a budget slot, itself possibly null). Deserialization is
/// handwritten through `serde_json::from_value`: serde's untagged
/// buffering cannot carry the budget's i128 `remaining`, so the enum
/// tries the full shape first and falls back to the stub keys.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub(crate) enum ReportManifestOrStub {
    // Boxed: `Full` outweighs the stub by 300+ bytes, so boxing keeps
    // the enum itself pointer-sized (cloning still deep-clones the
    // boxed record — it only stops copying 300+ bytes on the stack).
    // Untagged serialization is unchanged.
    Full(Box<ReportManifest>),
    Stub {
        #[serde(default)]
        budget: Option<ReportBudget>,
    },
}

impl<'de> Deserialize<'de> for ReportManifestOrStub {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        if let Ok(full) = serde_json::from_value::<ReportManifest>(value.clone()) {
            return Ok(Self::Full(Box::new(full)));
        }
        let budget = if value.get("budget").is_some_and(|b| b.is_null()) {
            None
        } else {
            value
                .get("budget")
                .map(|budget| serde_json::from_value::<ReportBudget>(budget.clone()))
                .transpose()
                .map_err(serde::de::Error::custom)?
        };
        // A stub is exactly the degenerate shape: no manifest keys
        // beyond `budget`. Anything richer that failed the full parse
        // is a corrupt record, never a silently truncated answer.
        let extra = value
            .as_object()
            .map(|object| object.keys().any(|key| key != "budget"))
            .unwrap_or(true);
        if extra {
            return Err(serde::de::Error::custom(
                "manifest is neither the full shape nor the budget stub",
            ));
        }
        Ok(Self::Stub { budget })
    }
}

impl TS for ReportManifestOrStub {
    type WithoutGenerics = Self;
    type OptionInnerType = Self;

    fn name(_cfg: &ts_rs::Config) -> String {
        "ReportManifestOrStub".to_owned()
    }

    fn inline(cfg: &ts_rs::Config) -> String {
        format!(
            "{} | {{ budget: {} | null }}",
            <ReportManifest as TS>::name(cfg),
            <ReportBudget as TS>::name(cfg)
        )
    }

    fn output_path() -> Option<std::path::PathBuf> {
        Some(std::path::PathBuf::from("ReportManifestOrStub.ts"))
    }

    fn decl(cfg: &ts_rs::Config) -> String {
        format!("type ReportManifestOrStub = {};", Self::inline(cfg))
    }

    fn decl_concrete(cfg: &ts_rs::Config) -> String {
        Self::decl(cfg)
    }

    fn dependencies(cfg: &ts_rs::Config) -> Vec<ts_rs::Dependency> {
        // The union references both types by name; ts-rs's default
        // visitor walk picks up exactly what `visit_dependencies`
        // exposes, so `dependencies` and the visitor must agree.
        let mut dependencies = Vec::new();
        struct Visit<'a>(&'a ts_rs::Config, &'a mut Vec<ts_rs::Dependency>);
        impl ts_rs::TypeVisitor for Visit<'_> {
            fn visit<T: TS + 'static + ?Sized>(&mut self) {
                if let Some(dependency) = ts_rs::Dependency::from_ty::<T>(self.0) {
                    self.1.push(dependency);
                }
            }
        }
        let mut visit = Visit(cfg, &mut dependencies);
        <Self as TS>::visit_dependencies(&mut visit);
        dependencies
    }

    fn visit_dependencies(visit: &mut impl ts_rs::TypeVisitor) {
        visit.visit::<ReportManifest>();
        visit.visit::<ReportBudget>();
    }

    fn visit_generics(_: &mut impl ts_rs::TypeVisitor) {}
}

/// The local `context/report` answer — the full inspection document a
/// trusted local client renders. Keys stay exactly the pre-v8 report
/// keys (snake_case, the historical shape of this file).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) struct ContextReportResult {
    pub(crate) snapshot_revision: u64,
    /// Never absent: before the first request (or without a preview)
    /// the answer is the degenerate stub `{"budget": null}` — the
    /// exact shape the pre-v8 document always emitted.
    pub(crate) last_sent: ReportManifestOrStub,
    pub(crate) next_preview: ReportManifestOrStub,
    /// Null until the budget is configured — a real answer, never omitted.
    #[serde(default)]
    pub(crate) calibration_status: Option<String>,
    pub(crate) next_preview_status: String,
    pub(crate) pending_tool_results: u64,
    pub(crate) message_counts: CountPair,
    pub(crate) block_counts: BlockCounts,
    /// Null on an empty session — a real answer, never omitted.
    #[serde(default)]
    pub(crate) last_ref: Option<String>,
    #[serde(default)]
    pub(crate) latest_real_user_ref: Option<String>,
    pub(crate) active_ranges: Vec<BlockRangeView>,
    pub(crate) uncompressed_ranges: Vec<MessageRangeView>,
    pub(crate) protected_records: Vec<ProtectedRecord>,
    pub(crate) largest: Vec<ReportPartition>,
    /// Null before any measured request — a real answer, never
    /// omitted. Wide arithmetic exactly as the report computes it.
    #[ts(type = "number | null")]
    #[serde(default)]
    pub(crate) actual_minus_estimate: Option<i128>,
    #[serde(default)]
    pub(crate) cache_read_ratio: Option<f64>,
    pub(crate) partition_denominator: String,
    pub(crate) warning_occupancy: f64,
    pub(crate) compression_occupancy: f64,
    pub(crate) before_delivery_intents: Vec<serde_json::Value>,
    pub(crate) intent_reminders: Vec<String>,
    pub(crate) warnings: Vec<String>,
    pub(crate) new_long_term_rules: Vec<serde_json::Value>,
    pub(crate) context_map: Option<ContextMapView>,
}

/// The remote context projection — `context/summary` (v8). Only the
/// cached facts a remote device may inspect; keys exactly what the
/// pre-v8 remote branch of `context/report` answered. Reading never
/// predicts, never retries, never publishes. Nulls are real answers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ContextSummaryLimits {
    pub(crate) context_window: u64,
    pub(crate) max_input_tokens: u64,
    pub(crate) max_output_tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ContextSummaryLastSent {
    pub(crate) model: String,
    #[serde(default)]
    pub(crate) actual_input: Option<u64>,
    #[serde(default)]
    pub(crate) cached_read: Option<u64>,
    #[serde(default)]
    pub(crate) cached_created: Option<u64>,
    #[serde(default)]
    pub(crate) same_config: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(rename = "ContextSummary")]
pub(crate) struct ContextSummaryResult {
    pub(crate) block_counts: BlockCounts,
    #[serde(default)]
    pub(crate) occupancy: Option<f64>,
    #[serde(default)]
    pub(crate) zone: Option<String>,
    #[serde(default)]
    pub(crate) cache_read_ratio: Option<f64>,
    #[serde(default)]
    pub(crate) prediction_status: Option<String>,
    #[serde(default)]
    pub(crate) calibration_status: Option<String>,
    #[serde(default)]
    pub(crate) limits: Option<ContextSummaryLimits>,
    #[serde(default)]
    pub(crate) last_sent: Option<ContextSummaryLastSent>,
    #[serde(default)]
    pub(crate) context_map: Option<ContextMapView>,
}
