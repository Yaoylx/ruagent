use super::budget::{METHOD, estimate};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;

/// Occupancy is (estimate + estimation margin) / capacity. From
/// `WARNING_PERCENT` of the capacity a request is in the warning zone; above
/// `COMPRESSION_PERCENT` it is in the high zone, where the runtime reminds
/// and reports; only when a request can no longer fit is a restricted
/// compression-only request sent instead.
pub(crate) const WARNING_PERCENT: u64 = 80;
pub(crate) const COMPRESSION_PERCENT: u64 = 90;
/// How much of the input the provider has not counted yet a local estimate
/// may fall short by: through the gateway on 2026-11-22, Claude counted at
/// most 14.9% more than UTF-8 JSON bytes / 3 on ordinary text and code
/// samples, which needs a 17.5% margin and 20% covers; a real request
/// dominated by system prompt and tool definitions overcounted by 27%
/// (about 22% after subtracting what the gateway adds), which 20% does not
/// cover.
const ESTIMATE_ERROR_PERCENT: u64 = 20;
const MIN_MARGIN: u64 = 1024;
/// The tool reserve of a compression-only request.
const MAINTENANCE_RESERVE: u64 = 4000;

/// Where one request's input estimate comes from. The single private
/// decision point of `BudgetState`: the estimate formula, the calibration
/// note/status and the inverse derivation all consume it.
#[derive(Clone, Copy, Debug)]
enum EstimateRatio {
    /// `actual / local` of the newest valid usage sample.
    Sample { actual: u64, local: u64 },
    /// The protocol default percent, the fallback without a valid sample.
    ProtocolDefault { percent: u64 },
    /// Raw local estimate.
    Local,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct BudgetConfig {
    pub context_window: u64,
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Measurement {
    pub local: u64,
    pub estimated_before_send: u64,
    pub actual: u64,
}
/// Calibration is scoped to the active configuration: the samples are saved
/// with the session and read back, and `configure` drops them when the
/// identity differs (another provider, endpoint, model, protocol, estimation
/// method, limits or model options).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct BudgetState {
    pub identity: String,
    pub samples: VecDeque<Measurement>,
    /// Protocol default estimate as a percent of the local estimate
    /// (`ApiProtocol::fixed_estimate_percent`). It is the fallback only:
    /// a valid usage sample outranks it whenever calibration is enabled.
    /// `None` (including state persisted before this field existed) means
    /// there is no protocol default at all.
    #[serde(default)]
    pub estimate_percent: Option<u64>,
    #[serde(skip)]
    sent_request_id: Option<String>,
    #[serde(skip)]
    pending_attempt_id: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct BudgetReport {
    pub method: String,
    pub local_estimate: u64,
    pub calibrated: bool,
    pub calibration_note: String,
    /// Absent in older persisted manifests; never infer a setting from it.
    #[serde(default)]
    pub calibration_status: Option<String>,
    pub estimate: u64,
    pub capacity: u64,
    /// Estimation margin: `ESTIMATE_ERROR_PERCENT` of the part of `estimate`
    /// the provider has not counted for the last request, at least `MIN_MARGIN`.
    pub safety_margin: u64,
    /// Room for this request's tool results; only the send check counts it.
    pub tool_reserve: u64,
    /// Occupancy, (estimate + safety_margin) / capacity. The key stays
    /// `pressure` so that older builds still read the file; in files written
    /// before 2026-11-22 it holds the old pressure (with a 15% capacity margin
    /// and the tool reserve), only shown, never used for a decision.
    #[serde(rename = "pressure")]
    pub occupancy: f64,
    pub zone: String,
    // The context envelope flattens ViewState. Serde's intermediate content
    // deserializer does not implement deserialize_i128, so decode the JSON
    // integer explicitly while retaining wide arithmetic for budget checks.
    #[serde(deserialize_with = "deserialize_remaining")]
    pub remaining: i128,
    pub allowed: bool,
}
fn deserialize_remaining<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<i128, D::Error> {
    let number = serde_json::Number::deserialize(deserializer)?;
    number
        .as_i64()
        .map(i128::from)
        .or_else(|| number.as_u64().map(i128::from))
        .ok_or_else(|| serde::de::Error::custom("budget remaining must be a JSON integer"))
}

/// Everything the first attempt of one prepared request commits
/// atomically (§2.1): the send manifest plus the memory candidate —
/// prefix freeze and persistent notices — that this exact request
/// carries. Retries pass nothing; a maintenance fallback carries its
/// own pair, so the ordinary candidate's notices simply never land.
pub(crate) struct PreparedSend {
    pub(crate) manifest: RequestManifest,
    pub(crate) memory: super::memory_prefix::MemoryRequestCandidate,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Partition {
    pub name: String,
    pub estimated_tokens: u64,
    pub bytes: usize,
    pub reference: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct UsageRecord {
    pub request_id: String,
    pub model: String,
    pub protocol: String,
    pub method: String,
    pub local_estimate: u64,
    pub normalized_input: Option<u64>,
    pub raw_usage: Option<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct RequestManifest {
    pub request_id: String,
    pub model: String,
    pub protocol: String,
    pub policy_version: String,
    pub capability_version: String,
    pub view_revision: u64,
    pub memory_snapshot_revision: u64,
    pub partitions: Vec<Partition>,
    pub total_estimate: u64,
    pub budget: BudgetReport,
    pub request_hash: String,
    pub raw_usage: Option<Value>,
    pub actual_input: Option<u64>,
    pub cached_read: Option<u64>,
    pub cached_created: Option<u64>,
    pub maintenance: bool,
    pub input_items: Vec<(String, u64)>,
    pub first_changed_position: Option<usize>,
    pub estimated_reprocess_tokens: u64,
    /// Frozen projected records (complete assistant/result groups for Anthropic,
    /// referenced by the group's first record), not the later raw history.
    #[serde(default)]
    pub largest: Vec<Partition>,
    /// Full model-configuration identity hash the request was assembled under
    /// (the same digest `configure_model` applies). Absent in manifests
    /// persisted before this field existed; absence never compares equal to a
    /// current identity, so no ratio is shown for an unknown configuration.
    #[serde(default)]
    pub model_identity: Option<String>,
}

/// Whether a request's manifest was assembled under the model configuration
/// the runtime is on now. `Some(true)` only for identical full-configuration
/// digests; `Some(false)` is a known mismatch; `None` means the comparison
/// is impossible because either identity is unknown (a manifest persisted
/// before identities were recorded is unknown, not a mismatch).
pub(crate) fn same_configuration(
    manifest_identity: Option<&str>,
    current: Option<&str>,
) -> Option<bool> {
    match (manifest_identity, current) {
        (Some(sent), Some(now)) if !sent.is_empty() => Some(sent == now),
        _ => None,
    }
}
impl BudgetConfig {
    pub(crate) fn capacity(&self) -> Result<u64, String> {
        let available = self
            .context_window
            .checked_sub(self.max_output_tokens)
            .filter(|capacity| *capacity > 0)
            .ok_or(
                "InvalidArguments: context window must leave positive input capacity after output reservation",
            )?;
        let capacity = available.min(self.max_input_tokens);
        if capacity == 0 {
            return Err("InvalidArguments: max_input_tokens must be positive".into());
        }
        Ok(capacity)
    }
}
impl BudgetState {
    /// `configure` stores no identity when calibration is off.
    pub(crate) fn calibration_enabled(&self) -> bool {
        !self.identity.is_empty()
    }

    pub(crate) fn configure(
        &mut self,
        identity: String,
        enabled: bool,
        estimate_percent: Option<u64>,
    ) -> bool {
        let identity = if enabled { identity } else { String::new() };
        if self.identity == identity {
            self.estimate_percent = estimate_percent;
            return false;
        }
        *self = Self {
            identity,
            estimate_percent,
            ..Default::default()
        };
        true
    }

    /// A preview or a persisted manifest is not a live HTTP attempt.
    pub(crate) fn prepare_send(&mut self, request_id: &str) {
        self.sent_request_id = (!self.identity.is_empty()).then(|| request_id.to_owned());
        self.pending_attempt_id = None;
    }

    pub(crate) fn begin_attempt(&mut self, previous_id: &str, request_id: &str) {
        self.pending_attempt_id = None;
        if self.sent_request_id.as_deref() == Some(previous_id) {
            self.sent_request_id = Some(request_id.to_owned());
            self.pending_attempt_id = Some(request_id.to_owned());
        }
    }

    pub(crate) fn observe(
        &mut self,
        request_id: &str,
        local: u64,
        estimated_before_send: u64,
        actual: u64,
    ) {
        if local == 0 || actual == 0 || self.pending_attempt_id.as_deref() != Some(request_id) {
            return;
        }
        self.samples.push_back(Measurement {
            local,
            estimated_before_send,
            actual,
        });
        while self.samples.len() > 20 {
            self.samples.pop_front();
        }
        self.pending_attempt_id = None;
    }

    /// The most recent VALID sample, scanning back from the tail: an
    /// invalid trailing entry (a zero that predates validation hardening,
    /// or local/actual of 0) never hides the valid sample before it. An
    /// empty identity (calibration off) yields no sample at all.
    fn calibration_sample(&self) -> Option<&Measurement> {
        if self.identity.is_empty() {
            return None;
        }
        self.samples
            .iter()
            .rev()
            .find(|sample| sample.local > 0 && sample.actual > 0)
    }

    /// The ONE decision of where the input estimate comes from; the
    /// estimate formula, the report note/status and the inverse derivation
    /// in `available_local_input` all consume this same choice, so they can
    /// never diverge. A valid usage sample outranks the protocol default
    /// whenever calibration is enabled; the protocol default applies with
    /// or without calibration as the documented fallback; raw local is the
    /// floor.
    fn estimate_ratio(&self) -> EstimateRatio {
        if let Some(sample) = self.calibration_sample() {
            return EstimateRatio::Sample {
                actual: sample.actual,
                local: sample.local,
            };
        }
        if let Some(percent) = self.estimate_percent {
            return EstimateRatio::ProtocolDefault { percent };
        }
        EstimateRatio::Local
    }

    /// The status string of one ratio decision: `calibrated` when the
    /// newest valid usage sample decides, `fixed` when the protocol
    /// default fallback applies (with or without calibration enabled —
    /// the note distinguishes), `pending`/`disabled` for the raw-local
    /// floor.
    fn ratio_status(&self, ratio: EstimateRatio) -> &'static str {
        match ratio {
            EstimateRatio::Sample { .. } => "calibrated",
            EstimateRatio::ProtocolDefault { .. } => "fixed",
            EstimateRatio::Local if self.identity.is_empty() => "disabled",
            EstimateRatio::Local => "pending",
        }
    }

    /// The estimation method of `evaluate`.
    pub(crate) fn calibration_status(&self) -> &'static str {
        self.ratio_status(self.estimate_ratio())
    }

    fn ratio_note(&self, ratio: EstimateRatio) -> String {
        match ratio {
            EstimateRatio::Sample { .. } => "previous actual/local ratio".to_string(),
            EstimateRatio::ProtocolDefault { percent } if self.identity.is_empty() => format!(
                "protocol default estimate at {percent}% of local; usage calibration disabled"
            ),
            EstimateRatio::ProtocolDefault { percent } => format!(
                "protocol default estimate at {percent}% of local; no valid usage sample yet"
            ),
            EstimateRatio::Local if self.identity.is_empty() => {
                "usage calibration disabled; local estimate only".to_string()
            }
            EstimateRatio::Local => "no valid paired usage sample; local estimate only".to_string(),
        }
    }

    /// What the last request was counted at by the provider; 0 without a sample.
    fn measured(&self) -> u64 {
        self.calibration_sample().map_or(0, |sample| sample.actual)
    }

    /// Local units for an additional result, consuming the existing tool reserve
    /// but leaving room for a compression-only request after it. The next
    /// complete send is checked separately, with a new tool reserve.
    pub(crate) fn available_local_input(
        &self,
        config: &BudgetConfig,
        base: u64,
    ) -> Result<u64, String> {
        let capacity = config.capacity()?;
        let usable = capacity
            .checked_sub(MAINTENANCE_RESERVE)
            .and_then(|room| largest_estimate(room, self.measured()))
            .ok_or("BudgetExceeded: estimation margin exhausts input capacity")?;
        let (actual, local) = match self.estimate_ratio() {
            EstimateRatio::Sample { actual, local } => (u128::from(actual), u128::from(local)),
            EstimateRatio::ProtocolDefault { percent } => (u128::from(percent), 100u128),
            EstimateRatio::Local => (1u128, 1u128),
        };
        if actual == 0 {
            return Err(
                "BudgetExceeded: protocol default estimate percent must be positive".into(),
            );
        }
        let limit = u128::from(usable)
            .checked_mul(local)
            .ok_or("BudgetExceeded: local input limit overflow")?
            / actual;
        let limit =
            u64::try_from(limit).map_err(|_| "BudgetExceeded: local input limit overflow")?;
        limit
            .checked_sub(base)
            .ok_or_else(|| "BudgetExceeded: known input already exceeds result capacity".into())
    }

    pub(crate) fn evaluate(
        &self,
        config: &BudgetConfig,
        local: u64,
        recovery: bool,
    ) -> Result<BudgetReport, String> {
        let capacity = config.capacity()?;
        let ratio = self.estimate_ratio();
        let estimate = match ratio {
            EstimateRatio::Sample {
                actual,
                local: sample_local,
            } => u64::try_from(
                (u128::from(local) * u128::from(actual)).div_ceil(u128::from(sample_local)),
            )
            .map_err(|_| "BudgetExceeded: ratio estimate overflow")?,
            EstimateRatio::ProtocolDefault { percent } => u64::try_from(
                u128::from(local)
                    .checked_mul(u128::from(percent))
                    .ok_or("BudgetExceeded: ratio estimate overflow")?
                    .div_ceil(100),
            )
            .map_err(|_| "BudgetExceeded: ratio estimate overflow")?,
            EstimateRatio::Local => local,
        };
        let percent = |rate: u64| -> u64 {
            // capacity and rate are bounded u64 values; this result cannot exceed capacity.
            ((u128::from(capacity) * u128::from(rate)).div_ceil(100)) as u64
        };
        let margin = estimate_margin(estimate, self.measured());
        let base = 8192.min(1024.max(percent(8)));
        let reserve = if recovery { MAINTENANCE_RESERVE } else { base };
        let upper = u128::from(estimate) + u128::from(margin);
        let occupancy = upper as f64 / capacity as f64;
        let remaining =
            i128::from(capacity) - i128::from(estimate) - i128::from(margin) - i128::from(reserve);
        Ok(BudgetReport {
            method: METHOD.into(),
            local_estimate: local,
            calibrated: !matches!(ratio, EstimateRatio::Local),
            calibration_status: Some(self.ratio_status(ratio).into()),
            calibration_note: self.ratio_note(ratio),
            estimate,
            capacity,
            safety_margin: margin,
            tool_reserve: reserve,
            occupancy,
            zone: if upper * 100 < u128::from(capacity) * u128::from(WARNING_PERCENT) {
                "normal"
            } else if upper * 100 <= u128::from(capacity) * u128::from(COMPRESSION_PERCENT) {
                "warning"
            } else {
                "high"
            }
            .into(),
            remaining,
            allowed: remaining >= 0,
        })
    }
}

/// `ESTIMATE_ERROR_PERCENT` of what `estimate` holds beyond the `measured`
/// input of the last request, at least `MIN_MARGIN`.
fn estimate_margin(estimate: u64, measured: u64) -> u64 {
    let unmeasured = u128::from(estimate.saturating_sub(measured));
    // at most a fifth of a u64
    MIN_MARGIN.max((unmeasured * u128::from(ESTIMATE_ERROR_PERCENT)).div_ceil(100) as u64)
}

/// The largest estimate whose estimate + margin fits in `room`:
/// `E + 1024 <= room` and, above `measured`, `E + p(E - A)/100 <= room`.
fn largest_estimate(room: u64, measured: u64) -> Option<u64> {
    let floor = room.checked_sub(MIN_MARGIN)?;
    let p = u128::from(ESTIMATE_ERROR_PERCENT);
    let proportional = (u128::from(room) * 100 + p * u128::from(measured)) / (100 + p);
    // the floor bound is a u64, so the minimum is one
    Some(u128::from(floor).min(proportional) as u64)
}

pub(crate) fn maintenance_tool(name: &str) -> bool {
    matches!(name, "context_outline" | "compress_context")
}
/// What the budget slot of `<runtime>` is filled with: the upper-bound
/// placeholder (first assembly) or a real report (second assembly).
#[derive(Clone, Copy, Debug)]
pub(crate) enum BudgetSlot<'a> {
    Placeholder,
    Report(&'a BudgetReport),
}

fn budget_warning(upper: &str, capacity: &str, whole: &str, fraction: &str) -> String {
    format!(
        "Context occupancy is about {whole}.{fraction}% (input upper bound about {upper} / effective input capacity {capacity} tokens; input upper bound = input prediction + estimation error). Choose complete ranges that are settled and of low marginal value to the current task, compress them, then continue the same task; do not end early or simplify the task because of the budget."
    )
}

const BUDGET_HIGH_SUFFIX: &str = " Occupancy is above 90%: compress settled ranges before growing the context further; if the request no longer fits, the program sends a restricted request that carries only the compression tools instead.";

/// The budget line sent to the model, or `None` below 80% occupancy.
/// The placeholder is the longest form (high zone) with 20/20/22-digit
/// numbers, so a filled line never exceeds it: estimate + margin is at most
/// 2*u64::MAX (20 digits), capacity a u64 (20 digits) and the whole percent
/// at most 200*u64::MAX (22 digits).
pub(crate) fn budget_text(slot: BudgetSlot<'_>) -> Result<Option<String>, String> {
    let report = match slot {
        BudgetSlot::Placeholder => {
            let mut text = budget_warning(&"9".repeat(20), &"9".repeat(20), &"9".repeat(22), "99");
            text.push_str(BUDGET_HIGH_SUFFIX);
            return Ok(Some(text));
        }
        BudgetSlot::Report(report) => report,
    };
    let high = match report.zone.as_str() {
        "normal" => return Ok(None),
        "warning" => false,
        "high" => true,
        other => return Err(format!("unknown budget zone: {other}")),
    };
    let upper = u128::from(report.estimate) + u128::from(report.safety_margin);
    let hundredths = upper * 10000 / u128::from(report.capacity.max(1));
    let mut text = budget_warning(
        &upper.to_string(),
        &report.capacity.to_string(),
        &(hundredths / 100).to_string(),
        &format!("{:02}", hundredths % 100),
    );
    if high {
        text.push_str(BUDGET_HIGH_SUFFIX);
    }
    Ok(Some(text))
}

pub(crate) fn input_estimate(input: &Value) -> Result<u64, String> {
    estimate(input).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_is_window_minus_output_capped_by_input() {
        let config = BudgetConfig {
            context_window: 262144,
            max_input_tokens: 128000,
            max_output_tokens: 128000,
        };
        assert_eq!(config.capacity().unwrap(), 128000);
        // The full headroom case: window minus output is the binding limit.
        let wide = BudgetConfig {
            context_window: 262144,
            max_input_tokens: 200000,
            max_output_tokens: 128000,
        };
        assert_eq!(wide.capacity().unwrap(), 134144);
    }

    #[test]
    fn same_configuration_requires_matching_present_identities() {
        assert_eq!(same_configuration(Some("abc"), Some("abc")), Some(true));
        assert_eq!(same_configuration(Some("abc"), Some("abd")), Some(false));
        // An unknown identity is no comparison at all, not a mismatch.
        assert_eq!(same_configuration(None, Some("abc")), None);
        assert_eq!(same_configuration(Some("abc"), None), None);
        assert_eq!(same_configuration(Some(""), Some("")), None);
    }

    /// The first assembly reserves the placeholder's bytes for the
    /// budget line, so no real report may render longer: the largest
    /// numbers a report can carry, in both warning zones, stay within
    /// the placeholder, and a normal-zone report renders nothing.
    #[test]
    fn budget_placeholder_is_never_shorter_than_a_real_report() {
        let placeholder = budget_text(BudgetSlot::Placeholder).unwrap().unwrap();
        let mut report = sample_manifest().budget;
        assert_eq!(budget_text(BudgetSlot::Report(&report)).unwrap(), None);
        for (zone, estimate, margin, capacity) in [
            ("warning", 9, 1, 10),
            ("high", u64::MAX, u64::MAX, 1),
            ("high", u64::MAX, u64::MAX, u64::MAX),
            ("warning", u64::MAX / 2, 1024, u64::MAX),
        ] {
            report.zone = zone.into();
            report.estimate = estimate;
            report.safety_margin = margin;
            report.capacity = capacity;
            let text = budget_text(BudgetSlot::Report(&report)).unwrap().unwrap();
            assert!(
                text.len() <= placeholder.len(),
                "{zone} report ({} bytes) exceeds the placeholder ({} bytes): {text}",
                text.len(),
                placeholder.len()
            );
            assert_eq!(text.ends_with(BUDGET_HIGH_SUFFIX), zone == "high", "{text}");
        }
    }

    fn sample_manifest() -> RequestManifest {
        RequestManifest {
            request_id: "r".into(),
            model: "m".into(),
            protocol: "responses".into(),
            policy_version: "p".into(),
            capability_version: "c".into(),
            view_revision: 0,
            memory_snapshot_revision: 0,
            partitions: Vec::new(),
            total_estimate: 10,
            budget: BudgetReport {
                method: METHOD.into(),
                local_estimate: 10,
                calibrated: false,
                calibration_note: String::new(),
                calibration_status: None,
                estimate: 10,
                capacity: 128000,
                safety_margin: 1024,
                tool_reserve: 1024,
                occupancy: 0.1,
                zone: "normal".into(),
                remaining: 1,
                allowed: true,
            },
            request_hash: "h".into(),
            raw_usage: None,
            actual_input: Some(10),
            cached_read: Some(4),
            cached_created: Some(2),
            maintenance: false,
            input_items: Vec::new(),
            first_changed_position: None,
            estimated_reprocess_tokens: 0,
            largest: Vec::new(),
            model_identity: Some("cfg".into()),
        }
    }

    #[test]
    fn manifest_without_identity_deserializes_as_unknown_configuration() {
        let manifest = sample_manifest();
        let mut value = serde_json::to_value(&manifest).unwrap();
        value.as_object_mut().unwrap().remove("model_identity");
        let legacy: RequestManifest = serde_json::from_value(value).unwrap();
        assert!(legacy.model_identity.is_none());
        // An unknown manifest identity yields no comparison, not a mismatch.
        assert_eq!(
            same_configuration(legacy.model_identity.as_deref(), Some("cfg")),
            None
        );
    }

    #[test]
    fn manifest_identity_roundtrips_with_usage_fields_distinct() {
        let manifest = sample_manifest();
        let value = serde_json::to_value(&manifest).unwrap();
        let back: RequestManifest = serde_json::from_value(value).unwrap();
        assert_eq!(back.model_identity.as_deref(), Some("cfg"));
        assert_eq!(back.actual_input, Some(10));
        // Cache read and cache creation are distinct provider usage fields.
        assert_eq!(back.cached_read, Some(4));
        assert_eq!(back.cached_created, Some(2));
    }

    #[test]
    fn occupancy_is_estimate_plus_margin_over_capacity() {
        let mut state = BudgetState::default();
        state.configure("cfg".into(), true, Some(100));
        let config = BudgetConfig {
            context_window: 262144,
            max_input_tokens: 128000,
            max_output_tokens: 128000,
        };
        let report = state.evaluate(&config, 50000, false).unwrap();
        assert_eq!(report.capacity, 128000);
        let upper = report.estimate + report.safety_margin;
        let expected = upper as f64 / report.capacity as f64;
        assert!((report.occupancy - expected).abs() < 1e-12);
    }

    fn test_config() -> BudgetConfig {
        BudgetConfig {
            context_window: 110000,
            max_input_tokens: 100000,
            max_output_tokens: 10000,
        }
    }

    /// Pairs one attempt the way `record_generation_attempt`/`apply_usage`
    /// do in production: prepare the send, begin the attempt, observe its
    /// complete usage.
    fn observe_pair(state: &mut BudgetState, send: &str, attempt: &str, local: u64, actual: u64) {
        state.prepare_send(send);
        state.begin_attempt(send, attempt);
        state.observe(attempt, local, local, actual);
    }

    #[test]
    fn sample_ratio_overrides_protocol_default() {
        let mut state = BudgetState::default();
        state.configure("cfg".into(), true, Some(35));
        observe_pair(&mut state, "s1", "a1", 100000, 50000);
        let report = state.evaluate(&test_config(), 80000, false).unwrap();
        // ceil(80000 * 50000 / 100000), never the protocol default 28000.
        assert_eq!(report.estimate, 40000);
        assert_eq!(report.calibration_status.as_deref(), Some("calibrated"));
        assert!(report.calibrated);
        // A ratio above 1 is not capped: the provider counting more than the
        // local estimate is reported, not clamped.
        let mut state = BudgetState::default();
        state.configure("cfg".into(), true, Some(35));
        observe_pair(&mut state, "s1", "a1", 1000, 2000);
        let report = state.evaluate(&test_config(), 500, false).unwrap();
        assert_eq!(report.estimate, 1000);
    }

    #[test]
    fn protocol_default_only_without_sample() {
        // Enabled, no sample: the protocol default applies.
        let mut state = BudgetState::default();
        state.configure("cfg".into(), true, Some(35));
        let report = state.evaluate(&test_config(), 80000, false).unwrap();
        assert_eq!(report.estimate, 28000);
        assert_eq!(report.calibration_status.as_deref(), Some("fixed"));
        assert!(report.calibration_note.contains("no valid usage sample"));
        // Disabled calibration still uses the protocol default (established
        // behavior) and the note says calibration is disabled rather than
        // waiting for a sample.
        let mut state = BudgetState::default();
        state.configure("cfg".into(), false, Some(35));
        let report = state.evaluate(&test_config(), 80000, false).unwrap();
        assert_eq!(report.estimate, 28000);
        assert_eq!(report.calibration_status.as_deref(), Some("fixed"));
        assert!(
            report
                .calibration_note
                .contains("usage calibration disabled")
        );
        // Disabled without a protocol default: raw local, established behavior.
        let mut state = BudgetState::default();
        state.configure("cfg".into(), false, None);
        let report = state.evaluate(&test_config(), 80000, false).unwrap();
        assert_eq!(report.estimate, 80000);
        assert_eq!(report.calibration_status.as_deref(), Some("disabled"));
        // Enabled, no default, no sample: pending raw local (Anthropic shape).
        let mut state = BudgetState::default();
        state.configure("cfg".into(), true, None);
        let report = state.evaluate(&test_config(), 80000, false).unwrap();
        assert_eq!(report.estimate, 80000);
        assert_eq!(report.calibration_status.as_deref(), Some("pending"));
    }

    #[test]
    fn newest_valid_sample_wins_and_zero_tail_does_not_hide_it() {
        let mut state = BudgetState::default();
        state.configure("cfg".into(), true, None);
        observe_pair(&mut state, "s1", "a1", 100000, 50000);
        observe_pair(&mut state, "s2", "a2", 100000, 80000);
        let report = state.evaluate(&test_config(), 80000, false).unwrap();
        // The LAST valid sample decides, not the first.
        assert_eq!(report.estimate, 64000, "newest sample ratio applies");
        // A zero-actual observation is rejected at observe time; and even a
        // zero entry inside the deque must not hide the valid sample before it.
        observe_pair(&mut state, "s3", "a3", 100000, 0);
        assert!(
            state.samples.iter().all(|sample| sample.actual != 0),
            "zero-actual usage never becomes a sample"
        );
        state.samples.push_back(Measurement {
            local: 0,
            estimated_before_send: 0,
            actual: 0,
        });
        let report = state.evaluate(&test_config(), 80000, false).unwrap();
        assert_eq!(
            report.estimate, 64000,
            "an invalid tail entry does not hide the valid sample before it"
        );
        assert_eq!(report.calibration_status.as_deref(), Some("calibrated"));
    }

    #[test]
    fn mismatched_or_missing_usage_leaves_previous_sample() {
        let mut state = BudgetState::default();
        state.configure("cfg".into(), true, None);
        observe_pair(&mut state, "s1", "a1", 100000, 50000);
        // A usage reported for an attempt id that is not pending is dropped.
        state.observe("someone-else", 90000, 90000, 99000);
        let report = state.evaluate(&test_config(), 80000, false).unwrap();
        assert_eq!(report.estimate, 40000, "mismatched usage never overwrites");
        // A zero local estimate cannot divide and is rejected at observe.
        state.prepare_send("s2");
        state.begin_attempt("s2", "a2");
        state.observe("a2", 0, 0, 99000);
        assert_eq!(
            state.samples.len(),
            1,
            "zero-local usage never becomes a sample"
        );
    }

    /// The gate test: synthetic values where the protocol default (35%) lands
    /// in the normal zone while the actual sample ratio crosses the 90%
    /// line. Only the sample-calibrated estimate may decide the zone —
    /// otherwise the UI shows the new estimate while the old ratio still
    /// lets an oversized request go out.
    #[test]
    fn zone_and_gate_follow_sample_ratio() {
        // The clean synthetic case uses a ratio ABOVE 1 (the provider counts
        // more than the local bytes/3 estimate — exactly what usage
        // calibration exists for), which the protocol default can never produce.
        let mut state = BudgetState::default();
        state.configure("cfg".into(), true, Some(35));
        observe_pair(&mut state, "s1", "a1", 50000, 60000);
        // Ratio 1.2: E = ceil(75000 * 60000 / 50000) = 90000, margin = 20% of
        // (90000 - 60000) = 6000, upper = 96000 > 90% of capacity (90000).
        let report = state.evaluate(&test_config(), 75000, false).unwrap();
        assert_eq!(report.estimate, 90000);
        assert_eq!(report.safety_margin, 6000);
        assert_eq!(report.zone, "high");
        // remaining = 100000 - 90000 - 6000 - 8192 < 0: the send gate refuses too.
        assert!(
            !report.allowed,
            "the gate must refuse: {}",
            report.remaining
        );
        // Counterfactual with the SAME local input: the protocol default
        // (E = 26250, no measured sample, margin 5250, upper 31500) lands in
        // the normal zone and is sendable — proving the decision difference
        // comes from the ratio source alone.
        let mut default_state = BudgetState::default();
        default_state.configure("cfg".into(), true, Some(35));
        let counterfactual = default_state
            .evaluate(&test_config(), 75000, false)
            .unwrap();
        assert_eq!(counterfactual.zone, "normal");
        assert!(counterfactual.allowed);
    }

    #[test]
    fn available_local_input_boundary_with_sample_ratio() {
        let mut state = BudgetState::default();
        state.configure("cfg".into(), true, Some(35));
        observe_pair(&mut state, "s1", "a1", 80000, 80000);
        // capacity 100000 - MAINTENANCE_RESERVE 4000 = room 96000; ratio 1.0
        // and measured 80000: largest estimate E with E + margin <= 96000 is
        // (96000*100 + 20*80000)/120 = 93333. With a ratio of 1.0 the local
        // inverse is the same number; +1 must not fit.
        let fits = state.available_local_input(&test_config(), 0).unwrap();
        assert_eq!(fits, 93333);
        let check = |local: u64| -> bool {
            let report = state.evaluate(&test_config(), local, false).unwrap();
            report.estimate + report.safety_margin <= 96000
        };
        assert!(check(fits), "the boundary itself fits");
        assert!(
            !check(fits + 1),
            "one token above the boundary does not fit"
        );
    }

    #[test]
    fn samples_survive_serialization_and_identity_reset_drops_them() {
        let mut state = BudgetState::default();
        state.configure("cfg".into(), true, Some(35));
        observe_pair(&mut state, "s1", "a1", 100000, 50000);
        let restored: BudgetState =
            serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
        let report = restored.evaluate(&test_config(), 80000, false).unwrap();
        assert_eq!(
            report.estimate, 40000,
            "the sample ratio survives round-trip"
        );
        assert_eq!(restored.calibration_status(), "calibrated");
        // Reconfiguring the SAME identity keeps the sample (session reopen).
        let mut same = restored.clone();
        assert!(!same.configure("cfg".into(), true, Some(35)));
        let report = same.evaluate(&test_config(), 80000, false).unwrap();
        assert_eq!(report.estimate, 40000);
        // A different identity drops the samples; switching back never
        // restores them.
        let mut other = same;
        assert!(other.configure("cfg-b".into(), true, Some(35)));
        let report = other.evaluate(&test_config(), 80000, false).unwrap();
        assert_eq!(
            report.estimate, 28000,
            "samples are dropped on identity change"
        );
        assert!(other.configure("cfg".into(), true, Some(35)));
        let report = other.evaluate(&test_config(), 80000, false).unwrap();
        assert_eq!(
            report.estimate, 28000,
            "switching back never restores samples"
        );
    }
}
