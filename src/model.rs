pub(crate) mod error;
pub(crate) mod wire;

pub(crate) use error::ModelError;

use crate::config::{
    ApiProtocol, ModelConfig, ModelIdentity, ModelRegistry, validate_model_options,
};
use crate::context::exchange::{Message, ModelResponse, ToolResult};
use crate::context::{CanonicalBlock, SharedContext};
use crate::model::wire::tools::ToolDefinition;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
mod anthropic;
#[cfg(test)]
mod anthropic_tests;
mod progress;
mod responses;
#[cfg(test)]
mod responses_tests;
#[cfg(test)]
pub(crate) mod test_hooks;
#[cfg(test)]
pub(crate) mod test_server;
#[cfg(test)]
mod tool_concurrency_tests;
#[cfg(test)]
mod tool_schema_wire_tests;

pub(crate) use anthropic::AnthropicMessagesModel;
pub(crate) use progress::{ModelProgress, ModelProgressDisplay, ModelTextKind, TextBlockId};
pub(crate) use responses::ResponsesModel;

/// Full-configuration identity hash: provider id, endpoint digest, model,
/// protocol, estimation method, W/I/O limits and every model option. Any
/// field change is a different identity — no partial matching.
pub(crate) fn model_config_identity(config: &ModelConfig) -> String {
    let endpoint_identity = crate::persist::sha256_hex(config.endpoint.as_bytes());
    let identity_fields = serde_json::json!([
        config.provider_id,
        endpoint_identity,
        config.model,
        format!("{:?}", config.api),
        crate::context::budget::METHOD,
        config.context_window,
        config.max_input_tokens,
        config.max_output_tokens,
        config.effort,
        format!("{:?}", config.thinking_mode),
        config.thinking_budget_tokens,
    ]);
    crate::persist::sha256_hex(identity_fields.to_string().as_bytes())
}

pub(crate) fn build_model(
    config: ModelConfig,
    context: SharedContext,
    timeout: Duration,
) -> Result<ModelBackend, ModelError> {
    validate_model_options(
        config.api,
        &config.supported_efforts,
        config.effort.as_deref(),
        config.thinking_mode,
        config.thinking_budget_tokens,
        config.max_output_tokens,
    )?;
    let budget = crate::context::request_budget::BudgetConfig {
        context_window: config.context_window,
        max_input_tokens: config.max_input_tokens,
        max_output_tokens: config.max_output_tokens,
    };
    budget.capacity().map_err(ModelError::Configuration)?;
    let identity = model_config_identity(&config);
    let shared = context.clone();
    let backend = match config.api {
        ApiProtocol::Responses => ResponsesModel::new(
            config.endpoint,
            config.api_key,
            config.model,
            config.max_input_tokens,
            config.max_output_tokens,
            timeout,
            context,
        )
        .map(|mut model| {
            model.set_effort(config.effort);
            ModelBackend::Responses(model)
        }),
        ApiProtocol::AnthropicMessages => AnthropicMessagesModel::new(
            config.endpoint,
            config.api_key,
            config.model,
            config.max_input_tokens,
            config.max_output_tokens,
            config.thinking_budget_tokens,
            timeout,
            context,
        )
        .map(|mut model| {
            model.set_options(config.effort, config.thinking_mode);
            ModelBackend::Anthropic(model)
        }),
    }?;
    shared
        .lock()
        .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?
        .configure_model(
            identity,
            budget,
            config.usage_calibration,
            config.api.fixed_estimate_percent(),
        );
    Ok(backend)
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SwitchImpact {
    pub(crate) hidden_thinking: usize,
    pub(crate) hidden_reasoning: usize,
}
impl SwitchImpact {
    pub(crate) fn has_warnings(&self) -> bool {
        self.hidden_thinking > 0 || self.hidden_reasoning > 0
    }
}

pub(crate) fn validate_target_projection(
    context: &SharedContext,
    target_api: ApiProtocol,
) -> Result<SwitchImpact, ModelError> {
    let runtime = context
        .lock()
        .map_err(|_| ModelError::Persistence("context runtime lock is poisoned".into()))?;
    let prepared = runtime
        .prepare_request(&[])
        .map_err(|error| ModelError::Persistence(error.to_string()))?;
    match target_api {
        ApiProtocol::AnthropicMessages => {
            crate::model::wire::anthropic::anthropic_context(&prepared.records)?;
        }
        ApiProtocol::Responses => {
            crate::model::wire::responses::responses_input_from_canonical(&prepared.records)
                .map_err(|error| ModelError::Persistence(error.to_string()))?;
        }
    }
    let mut impact = SwitchImpact::default();
    for record in &prepared.records {
        for block in &record.blocks {
            if let CanonicalBlock::Opaque { kind, .. } = block {
                match kind.as_str() {
                    "thinking" | "redacted_thinking" if target_api == ApiProtocol::Responses => {
                        impact.hidden_thinking += 1
                    }
                    "reasoning" if target_api == ApiProtocol::AnthropicMessages => {
                        impact.hidden_reasoning += 1
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(impact)
}

pub(crate) fn switch_model(
    current: &mut ModelBackend,
    registry: &ModelRegistry,
    provider: &str,
    model: &str,
    context: SharedContext,
    timeout: Duration,
) -> Result<(ModelIdentity, SwitchImpact), ModelError> {
    let (config, identity) = registry.resolve_model(provider, model)?;
    let impact = validate_target_projection(&context, config.api)?;
    let replacement = build_model(config, context, timeout)?;
    *current = replacement;
    Ok((identity, impact))
}

pub(crate) fn switch_effort(
    current: &mut ModelBackend,
    registry: &ModelRegistry,
    identity: &ModelIdentity,
    effort: Option<String>,
    context: SharedContext,
    timeout: Duration,
) -> Result<ModelIdentity, ModelError> {
    let options = registry.effort_options(&identity.provider_id, &identity.model_id)?;
    if !options.contains(&effort) {
        return Err(ModelError::Configuration(format!(
            "unsupported effort {effort:?} for {}",
            identity.display_name()
        )));
    }
    let (mut config, mut replacement_identity) =
        registry.resolve_model(&identity.provider_id, &identity.model_id)?;
    if config.api != identity.api {
        return Err(ModelError::Configuration(format!(
            "API protocol for {} changed; use /model to switch models before selecting effort",
            identity.display_name()
        )));
    }
    config.effort = effort.clone();
    replacement_identity.effort = effort;
    validate_target_projection(&context, config.api)?;
    let replacement = build_model(config, context, timeout)?;
    *current = replacement;
    Ok(replacement_identity)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ModelUsage {
    #[serde(default)]
    pub(crate) raw_usage: Option<serde_json::Value>,
    /// Original provider input field; Anthropic excludes cache reads/writes.
    pub(crate) input_tokens: u64,
    /// Full input including cache. Legacy or incomplete usage remains unknown.
    #[serde(default)]
    pub(crate) complete_input_tokens: Option<u64>,
    pub(crate) output_tokens: u64,
    #[serde(default)]
    pub(crate) total_tokens: Option<u64>,
    pub(crate) cached_tokens: Option<u64>,
    pub(crate) cache_write_tokens: Option<u64>,
    pub(crate) reasoning_tokens: Option<u64>,
}
/// Top-level usage fields typed by `ResponseUsage` and `MessagesUsage`.
const TYPED_USAGE_FIELDS: [&str; 6] = [
    "input_tokens",
    "output_tokens",
    "total_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
    "thinking_tokens",
];
/// Typed fields of `ResponseInputTokensDetails` / `ResponseOutputTokensDetails`.
const TYPED_USAGE_DETAILS: [(&str, &[&str]); 2] = [
    (
        "input_tokens_details",
        &["cached_tokens", "cache_write_tokens"],
    ),
    ("output_tokens_details", &["reasoning_tokens"]),
];

/// `raw` usage reduced to the fields the typed usage structs of both
/// protocols declare. Provider extras (attribution tables, billing details)
/// stay only in the model_finished trace event.
pub(crate) fn typed_usage(raw: &serde_json::Value) -> serde_json::Value {
    let Some(fields) = raw.as_object() else {
        return raw.clone();
    };
    let mut typed = serde_json::Map::new();
    for (key, value) in fields {
        if TYPED_USAGE_FIELDS.contains(&key.as_str()) {
            typed.insert(key.clone(), value.clone());
        } else if let Some((_, inner)) = TYPED_USAGE_DETAILS.iter().find(|(name, _)| name == key) {
            if let Some(details) = value.as_object() {
                let kept = details
                    .iter()
                    .filter(|(name, _)| inner.contains(&name.as_str()))
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect();
                typed.insert(key.clone(), serde_json::Value::Object(kept));
            } else {
                typed.insert(key.clone(), value.clone());
            }
        }
    }
    serde_json::Value::Object(typed)
}
/// Where a stream failure ORIGINATED at the parser's local branches —
/// the classifier's evidence of what this diagnostic actually is. Set
/// only by the SSE parser constructors themselves, never inferred from
/// diagnostic keys later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum StreamErrorOrigin {
    /// The parser's own truncation diagnostic: bytes stopped arriving
    /// (EOF or an early `[DONE]`) before the protocol terminal.
    Truncation,
    /// A verified `error` SSE envelope: a genuine error event received
    /// from the provider.
    ErrorEnvelope,
    /// Anything else: invalid JSON, identity mismatches, ordering
    /// violations, structurally broken terminals.
    ProtocolViolation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ResponseDiagnostic {
    pub(crate) body: serde_json::Value,
    pub(crate) usage: Option<ModelUsage>,
    /// Parser-assigned failure origin for stream errors; absent for
    /// non-stream diagnostics (HTTP error bodies, commit errors).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) origin: Option<StreamErrorOrigin>,
}
pub(crate) struct ModelOutput {
    pub(crate) response: ModelResponse,
    /// The persisted record this response committed as, captured inside
    /// the provider's OWN append lock at commit time — producer evidence,
    /// never a later high-water guess. `None` when the commit did not add
    /// exactly one provable assistant record (or the lock was poisoned):
    /// consumers must dedupe nothing without it.
    pub(crate) source_message_id: Option<u64>,
    pub(crate) native_closed: bool,
    pub(crate) elapsed_ms: u64,
    pub(crate) usage: Option<ModelUsage>,
}
/// A request that finished every uninterruptible preparation stage
/// (P2–P8) and is ready to dispatch. Owned data only, so it can cross
/// from preparation into a raced dispatch future.
pub(crate) enum PreparedRequest {
    Messages(Box<anthropic::PreparedMessages>),
    Responses(Box<responses::PreparedResponses>),
}

pub(crate) trait Model: Send {
    type Prepared: Send;
    fn context(&self) -> SharedContext;
    fn preview(&self, tools: &[ToolDefinition]) -> Result<(), ModelError>;
    fn clear_context(&mut self) -> Result<(), ModelError>;
    fn append_tool_result(&mut self, result: &ToolResult) -> Result<(), ModelError>;
    /// P2–P8 synchronously: the input is committed to the context (never
    /// rolled back), every boundary re-checks `stop`, and a rejected
    /// stage returns `ModelError::stopped` before any HTTP request
    /// exists. `Prepared` means preparation completed; it does not mean
    /// anything was sent.
    fn prepare_response(
        &mut self,
        new_messages: &[Message],
        tool_definitions: &[ToolDefinition],
        on_progress: &mut (dyn FnMut(ModelProgress) + Send),
        stop: &crate::stop_gate::StopGate,
        input_origin: crate::context::Origin,
    ) -> Result<Self::Prepared, ModelError>;
    /// Sends the prepared request: every attempt is authorized by the
    /// gate's `begin_attempt` before its attempt record is written, and
    /// a complete streamed response is committed to the context. This
    /// future is what `run_agent` races against `stop.wait_stopped()` —
    /// only the network wait is droppable, never the context writes.
    async fn dispatch(
        &mut self,
        prepared: Self::Prepared,
        on_progress: &mut (dyn FnMut(ModelProgress) + Send),
        stop: &crate::stop_gate::StopGate,
    ) -> Result<ModelOutput, ModelError>;
    /// `prepare` then `dispatch`: the convenience composition callers
    /// that do not need to race the dispatch keep using.
    #[allow(dead_code)]
    // kept as the documented composition (design §3.2); `run_agent`
    // calls the two stages separately to race only the dispatch
    async fn respond(
        &mut self,
        new_messages: &[Message],
        tool_definitions: &[ToolDefinition],
        on_progress: &mut (dyn FnMut(ModelProgress) + Send),
        stop: &crate::stop_gate::StopGate,
    ) -> Result<ModelOutput, ModelError> {
        let prepared = self.prepare_response(
            new_messages,
            tool_definitions,
            &mut *on_progress,
            stop,
            crate::context::Origin::UserInput,
        )?;
        self.dispatch(prepared, on_progress, stop).await
    }
}

pub(crate) enum ModelBackend {
    Responses(ResponsesModel),
    Anthropic(AnthropicMessagesModel),
}
impl Model for ModelBackend {
    type Prepared = PreparedRequest;
    fn preview(&self, tools: &[ToolDefinition]) -> Result<(), ModelError> {
        match self {
            Self::Responses(model) => model.preview(tools),
            Self::Anthropic(model) => model.preview(tools),
        }
    }
    fn context(&self) -> SharedContext {
        match self {
            Self::Responses(model) => model.context(),
            Self::Anthropic(model) => model.context(),
        }
    }
    fn clear_context(&mut self) -> Result<(), ModelError> {
        match self {
            Self::Responses(m) => m.clear_context(),
            Self::Anthropic(m) => m.clear_context(),
        }
    }
    fn append_tool_result(&mut self, result: &ToolResult) -> Result<(), ModelError> {
        match self {
            Self::Responses(m) => m.append_tool_result(result),
            Self::Anthropic(m) => m.append_tool_result(result),
        }
    }
    fn prepare_response(
        &mut self,
        messages: &[Message],
        tools: &[ToolDefinition],
        progress: &mut (dyn FnMut(ModelProgress) + Send),
        stop: &crate::stop_gate::StopGate,
        input_origin: crate::context::Origin,
    ) -> Result<Self::Prepared, ModelError> {
        match self {
            Self::Responses(m) => m
                .prepare_response(messages, tools, progress, stop, input_origin)
                .map(|prepared| PreparedRequest::Responses(Box::new(prepared))),
            Self::Anthropic(m) => m
                .prepare_response(messages, tools, progress, stop, input_origin)
                .map(|prepared| PreparedRequest::Messages(Box::new(prepared))),
        }
    }
    async fn dispatch(
        &mut self,
        prepared: Self::Prepared,
        progress: &mut (dyn FnMut(ModelProgress) + Send),
        stop: &crate::stop_gate::StopGate,
    ) -> Result<ModelOutput, ModelError> {
        match (self, prepared) {
            (Self::Responses(model), PreparedRequest::Responses(prepared)) => {
                model.dispatch(*prepared, progress, stop).await
            }
            (Self::Anthropic(model), PreparedRequest::Messages(prepared)) => {
                model.dispatch(*prepared, progress, stop).await
            }
            _ => Err(ModelError::Serialization(
                "prepared request does not match the model backend".into(),
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// Bounded automatic retry of transient model failures (plan
// model-retry-1128). Shared by both direct backends; the verdict itself is
// produced per protocol where the failure is created — never re-parsed from
// error text.

/// Why a retry was scheduled: a small closed set for localized UI display,
/// never the provider's raw diagnostic text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetryReason {
    Transport,
    ServerError,
    RateLimited,
    Overloaded,
}

/// What one failure verdict allows: either a retry with an optional
/// server-provided wait hint (Retry-After, in either wire form), or a
/// terminal failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetryVerdict {
    Retry {
        reason: RetryReason,
        hint_ms: Option<u64>,
    },
    Terminal,
}

/// One failure of one attempt: the error itself plus the verdict the
/// producer assigned at the failure site.
pub(crate) struct AttemptError {
    pub(crate) error: ModelError,
    pub(crate) verdict: RetryVerdict,
}
impl AttemptError {
    pub(crate) fn terminal(error: ModelError) -> Self {
        Self {
            error,
            verdict: RetryVerdict::Terminal,
        }
    }
    pub(crate) fn retryable(error: ModelError, reason: RetryReason, hint_ms: Option<u64>) -> Self {
        Self {
            error,
            verdict: RetryVerdict::Retry { reason, hint_ms },
        }
    }
}

/// The production retry budget: at most 8 attempts including the first,
/// backoff ladder 2/5/15/30/60/120/120s ±20% jitter, and a 15-minute window
/// from the first retryable failure that only gates NEW dispatches — an
/// attempt already in flight is never cut off by the window.
pub(crate) const RETRY_MAX_ATTEMPTS: u32 = 8;
pub(crate) const RETRY_DELAYS_MS: [u64; 7] =
    [2_000, 5_000, 15_000, 30_000, 60_000, 120_000, 120_000];
pub(crate) const RETRY_WINDOW_MS: u64 = 15 * 60 * 1000;

/// The outcome of the scheduling decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetryDecision {
    /// Dispatch the next attempt after `delay_ms`.
    Retry { delay_ms: u64 },
    /// No more dispatches: the attempt budget or the window is spent.
    Terminal,
}

/// Pure scheduling decision (T0): given the attempts already completed, the
/// dispatch-relative clock (first failure and now, same arbitrary epoch),
/// the backoff ladder, the window and an explicit jitter factor, decide
/// whether another attempt may dispatch and when. Jitter multiplies ONLY the
/// ladder component — the server hint joins the `max` comparison unscaled.
/// The dispatch instant must be strictly before the deadline; at or past it
/// the failure is terminal.
pub(crate) fn retry_decision(
    attempts_completed: u32,
    first_failure_ms: u64,
    now_ms: u64,
    delays_ms: &[u64],
    window_ms: u64,
    jitter: f64,
    hint_ms: Option<u64>,
) -> RetryDecision {
    if attempts_completed >= RETRY_MAX_ATTEMPTS {
        return RetryDecision::Terminal;
    }
    let ladder = delays_ms
        .get((attempts_completed - 1) as usize)
        .or_else(|| delays_ms.last())
        .copied()
        .unwrap_or(0);
    let jittered = (ladder as f64 * jitter) as u64;
    let delay_ms = jittered.max(hint_ms.unwrap_or(0));
    let deadline_ms = first_failure_ms.saturating_add(window_ms);
    let dispatch_at_ms = now_ms.saturating_add(delay_ms);
    if dispatch_at_ms >= deadline_ms {
        RetryDecision::Terminal
    } else {
        RetryDecision::Retry { delay_ms }
    }
}

/// Production jitter in [0.8, 1.2): decorrelated per process clock, not
/// cryptographic — it only spreads retry timing.
pub(crate) fn retry_jitter() -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos())
        .unwrap_or(0);
    0.8 + (nanos % 400) as f64 / 1000.0
}

/// Parses a Retry-After header value: either delta-seconds or an HTTP-date.
/// `now_unix_ms` is the unix epoch milliseconds of receipt — a parameter so
/// the parser stays pure. A date in the past means 0; an unparseable value
/// is no hint at all.
pub(crate) fn parse_retry_after(value: &str, now_unix_ms: u64) -> Option<u64> {
    let trimmed = value.trim();
    if let Ok(seconds) = trimmed.parse::<u64>() {
        return Some(seconds.saturating_mul(1000));
    }
    let date = httpdate::parse_http_date(trimmed).ok()?;
    let date_ms = date
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .ok()?;
    Some(date_ms.saturating_sub(now_unix_ms))
}

pub(crate) fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Usage of a failed attempt that the server reported completely; partial
/// usage is never persisted as if complete.
pub(crate) fn failed_usage(error: &ModelError) -> Option<ModelUsage> {
    error
        .diagnostic()
        .and_then(|diagnostic| diagnostic.usage.clone())
        .filter(|usage| usage.complete_input_tokens.is_some())
}

/// Explicitly permanent error codes/types across both providers —
/// authentication, permission, quota/billing, invalid-request and
/// content-policy families. Matched ONLY against structured `code` /
/// `type` fields of a real error object, never against message text
/// and never by scanning arbitrary body positions. Any of these
/// refuses before every retry decision, regardless of the HTTP status
/// or stream-event family that carried it.
pub(crate) const PERMANENT_PROVIDER_CODES: [&str; 18] = [
    // quota / billing
    "insufficient_quota",
    "credit_balance_exhausted",
    "billing_hard_limit_reached",
    "billing_error",
    "organization_spend_limit_exceeded",
    "project_spend_limit_exceeded",
    "organization_usage_limit_exceeded",
    // authentication / permission
    "invalid_api_key",
    "authentication_error",
    "permission_error",
    "unauthenticated",
    // request shape
    "invalid_request_error",
    "invalid_request",
    "request_too_large",
    "not_found_error",
    // content policy
    "content_policy_violation",
    "content_filter",
    "safety_error",
];

/// True when the structured error OBJECT at `error` carries an
/// explicitly permanent code or type. Reads exactly the two documented
/// fields of the object handed in — callers pass the real error object
/// position of their protocol, so nothing is guessed from arbitrary
/// body text or unrelated positions.
pub(crate) fn is_permanent_error_object(error: &serde_json::Value) -> bool {
    ["code", "type"].iter().any(|field| {
        error[field]
            .as_str()
            .is_some_and(|code| PERMANENT_PROVIDER_CODES.contains(&code))
    })
}

/// Case-insensitive retry-after lookup in a JSON object the provider
/// embeds in a stream event (`error.headers` or the event root's
/// `headers`) — the shape Codex reads in `responses_error.rs`.
pub(crate) fn retry_after_in_json(headers: &serde_json::Value) -> Option<u64> {
    let object = headers.as_object()?;
    let value = object
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))?;
    match &value.1 {
        serde_json::Value::String(text) => parse_retry_after(text, unix_now_ms()),
        serde_json::Value::Number(number) => {
            number.as_u64().map(|seconds| seconds.saturating_mul(1000))
        }
        _ => None,
    }
}

/// The backoff/announce/persist/wait sequence both backends run after a
/// retryable failure, in one shared place. Returns `Some(delay)` when the
/// failure is retryable within budget — the caller sleeps, re-checks the
/// window after waking, and redispatches; `None` means terminal (budget,
/// window, or the usage persistence itself failing).
#[allow(clippy::too_many_arguments)]
pub(crate) fn schedule_retry(
    context: &SharedContext,
    on_progress: &mut (dyn FnMut(ModelProgress) + Send),
    error: &ModelError,
    attempt: u32,
    first_failure: Instant,
    schedule: &RetrySchedule,
    hint_ms: Option<u64>,
    reason: RetryReason,
) -> Result<Option<u64>, ModelError> {
    let decision = retry_decision(
        attempt,
        0,
        u64::try_from(first_failure.elapsed().as_millis()).unwrap_or(u64::MAX),
        &schedule.delays_ms,
        schedule.window_ms,
        retry_jitter(),
        hint_ms,
    );
    let RetryDecision::Retry { delay_ms } = decision else {
        return Ok(None);
    };
    // The failed attempt's usage — when the server reported it completely
    // — persists BEFORE the backoff sleep, so a stop landing in the wait
    // never loses it. A failure of that save is itself terminal:
    // continuing would risk double persistence paths.
    if let Some(usage) = failed_usage(error) {
        let mut runtime = context
            .lock()
            .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?;
        runtime.append_output(&[], Some(&usage)).map_err(|save| {
            ModelError::Persistence(format!(
                "failed attempt usage could not be persisted; retry abandoned: {save}"
            ))
        })?;
    }
    let deadline_ms = unix_now_ms().saturating_add(delay_ms);
    on_progress(ModelProgress::RetryScheduled {
        attempt: attempt + 1,
        max_attempts: RETRY_MAX_ATTEMPTS,
        delay_ms,
        deadline_ms,
        reason,
        discard_ids: Vec::new(),
    });
    Ok(Some(delay_ms))
}

/// After the backoff sleep: the window is re-checked against the CURRENT
/// clock — sleep or a system suspend may have crossed it, and a deadline
/// is a deadline, not a best effort. `true` means the redispatch may
/// proceed.
pub(crate) fn window_allows_redispatch(first_failure: Instant, window_ms: u64) -> bool {
    u64::try_from(first_failure.elapsed().as_millis()).unwrap_or(u64::MAX) < window_ms
}

/// The retry schedule a dispatch runs with. Production uses the constants;
/// tests (cfg(test) only, inside the library) inject compressed ladders.
#[derive(Clone, Debug)]
pub(crate) struct RetrySchedule {
    pub(crate) delays_ms: Vec<u64>,
    pub(crate) window_ms: u64,
}
impl Default for RetrySchedule {
    fn default() -> Self {
        Self {
            delays_ms: RETRY_DELAYS_MS.to_vec(),
            window_ms: RETRY_WINDOW_MS,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ApiProtocol, ThinkingMode};

    fn config() -> ModelConfig {
        ModelConfig {
            provider_id: "local".into(),
            usage_calibration: true,
            endpoint: "http://127.0.0.1:1/v1".into(),
            api_key: "k".into(),
            model: "first".into(),
            api: ApiProtocol::Responses,
            context_window: 262144,
            max_input_tokens: 128000,
            max_output_tokens: 128000,
            thinking_budget_tokens: None,
            supported_efforts: Vec::new(),
            effort: None,
            thinking_mode: None,
        }
    }

    // T0: the scheduling decision is pure — every boundary is asserted
    // synchronously, no sleep, no IO.
    fn decision(
        attempts: u32,
        first: u64,
        now: u64,
        jitter: f64,
        hint: Option<u64>,
    ) -> RetryDecision {
        retry_decision(
            attempts,
            first,
            now,
            &RETRY_DELAYS_MS,
            RETRY_WINDOW_MS,
            jitter,
            hint,
        )
    }

    #[test]
    fn t0_attempt_and_window_boundaries() {
        let first = 1_000_000;
        // Attempts: the 8th total attempt may dispatch (7 completed), the
        // 9th may not (8 completed).
        assert!(matches!(
            decision(7, first, first, 1.0, None),
            RetryDecision::Retry { .. }
        ));
        assert_eq!(
            decision(8, first, first, 1.0, None),
            RetryDecision::Terminal
        );
        // Ladder steps at jitter 1.0.
        assert!(matches!(
            decision(1, first, first, 1.0, None),
            RetryDecision::Retry { delay_ms: 2_000 }
        ));
        assert!(matches!(
            decision(2, first, first, 1.0, None),
            RetryDecision::Retry { delay_ms: 5_000 }
        ));
        assert!(matches!(
            decision(7, first, first, 1.0, None),
            RetryDecision::Retry { delay_ms: 120_000 }
        ));
        // Window: 1ms before the deadline allows, at the deadline and
        // after it refuses. First retry of a fresh window: delay 2000ms,
        // deadline = first + 15min; check the exact boundary instant.
        let deadline = first + RETRY_WINDOW_MS;
        assert!(matches!(
            decision(1, first, deadline - 2_000 - 1, 1.0, None),
            RetryDecision::Retry { .. }
        ));
        assert_eq!(
            decision(1, first, deadline - 2_000, 1.0, None),
            RetryDecision::Terminal
        );
        assert_eq!(
            decision(1, first, deadline, 1.0, None),
            RetryDecision::Terminal
        );
        assert_eq!(
            decision(1, first, deadline + 5_000, 1.0, None),
            RetryDecision::Terminal
        );
    }

    #[test]
    fn t0_jitter_bounds_and_hint_not_jittered() {
        let first = 1_000_000;
        assert!(matches!(
            decision(1, first, first, 0.8, None),
            RetryDecision::Retry { delay_ms: 1_600 }
        ));
        assert!(matches!(
            decision(1, first, first, 1.2, None),
            RetryDecision::Retry { delay_ms: 2_400 }
        ));
        // The hint joins max() unscaled: a 10s hint beats a jittered 2s
        // ladder, and is never itself multiplied by jitter.
        assert!(matches!(
            decision(1, first, first, 0.8, Some(10_000)),
            RetryDecision::Retry { delay_ms: 10_000 }
        ));
        assert!(matches!(
            decision(1, first, first, 1.2, Some(10_000)),
            RetryDecision::Retry { delay_ms: 10_000 }
        ));
        // A hint smaller than the jittered ladder does not shorten it.
        assert!(matches!(
            decision(1, first, first, 1.0, Some(1_000)),
            RetryDecision::Retry { delay_ms: 2_000 }
        ));
        // A hint whose dispatch instant crosses the window is terminal —
        // never dispatched early.
        let deadline = first + RETRY_WINDOW_MS;
        assert_eq!(
            decision(1, first, deadline - 60_000, 1.0, Some(90_000)),
            RetryDecision::Terminal
        );
    }

    #[test]
    fn t0_retry_after_seconds_and_http_date() {
        let now = 1_700_000_000_000;
        assert_eq!(parse_retry_after("4", now), Some(4_000));
        assert_eq!(parse_retry_after(" 17 ", now), Some(17_000));
        // HTTP-date: IMF-fixdate, second precision.
        let date =
            httpdate::fmt_http_date(std::time::UNIX_EPOCH + Duration::from_millis(now + 2_000));
        let parsed = parse_retry_after(&date, now).expect("valid http date");
        assert!(
            parsed <= 2_000 && parsed + 1_000 > 2_000,
            "second precision: {parsed}"
        );
        // A past date means 0, an invalid value is no hint.
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT", now),
            Some(0)
        );
        assert_eq!(parse_retry_after("not-a-date", now), None);
        assert_eq!(parse_retry_after("", now), None);
    }

    #[test]
    fn every_identity_field_change_is_a_different_configuration() {
        let base = config();
        let identity = model_config_identity(&base);
        assert_eq!(model_config_identity(&base), identity, "the hash is stable");
        let variants: Vec<ModelConfig> = [
            ModelConfig {
                provider_id: "other".into(),
                ..base.clone()
            },
            ModelConfig {
                endpoint: "http://127.0.0.1:2/v1".into(),
                ..base.clone()
            },
            ModelConfig {
                model: "second".into(),
                ..base.clone()
            },
            ModelConfig {
                api: ApiProtocol::AnthropicMessages,
                ..base.clone()
            },
            ModelConfig {
                context_window: 200000,
                ..base.clone()
            },
            ModelConfig {
                max_input_tokens: 100000,
                ..base.clone()
            },
            ModelConfig {
                max_output_tokens: 64000,
                ..base.clone()
            },
            ModelConfig {
                effort: Some("low".into()),
                ..base.clone()
            },
            ModelConfig {
                thinking_mode: Some(ThinkingMode::Enabled),
                ..base.clone()
            },
            ModelConfig {
                thinking_budget_tokens: Some(2048),
                ..base.clone()
            },
        ]
        .into();
        for changed in variants {
            assert_ne!(
                model_config_identity(&changed),
                identity,
                "a single changed field must change the full identity"
            );
        }
        // The key is not part of the identity: the endpoint and model define it.
        let mut same = base.clone();
        same.api_key = "other-key".into();
        assert_eq!(model_config_identity(&same), identity);
    }
}
