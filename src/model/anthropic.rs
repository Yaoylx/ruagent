use super::{Model, ModelOutput, ModelProgress, ModelUsage};
use crate::config::{ThinkingMode, validate_thinking_budget};
use crate::context::exchange::{
    Message, MessageContent, ModelResponse, Role, ToolResult, canonical_from_messages,
};
use crate::context::{ContextError, SharedContext};
use crate::model::ModelError;
use crate::model::wire::anthropic::{
    self, ANTHROPIC_VERSION, ClaudeSse, MessagesRequest, MessagesResponse,
};
use crate::model::wire::tools::ToolDefinition;
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const UNKNOWN_REMOTE_OUTCOME: &str =
    "server execution outcome is unknown; the request may still be running or billable";

pub(crate) struct AnthropicMessagesModel {
    client: reqwest::Client,
    endpoint: String,
    api_key: String,
    model: String,
    context: SharedContext,
    max_output_tokens: u64,
    thinking_budget_tokens: Option<u64>,
    request_timeout: Duration,
    effort: Option<String>,
    thinking_mode: Option<ThinkingMode>,
    retry_schedule: super::RetrySchedule,
}
impl AnthropicMessagesModel {
    pub(crate) fn new(
        endpoint: String,
        api_key: String,
        model: String,
        _max_input_tokens: u64,
        max_output_tokens: u64,
        thinking_budget_tokens: Option<u64>,
        request_timeout: Duration,
        context: SharedContext,
    ) -> Result<Self, ModelError> {
        let thinking_budget_tokens =
            validate_thinking_budget(thinking_budget_tokens, max_output_tokens)?;
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(request_timeout)
            .retry(reqwest::retry::never())
            .build()
            .map_err(|e| ModelError::Http(e.to_string()))?;
        Ok(Self {
            client,
            endpoint,
            api_key,
            model,
            context,
            max_output_tokens,
            thinking_budget_tokens,
            request_timeout,
            effort: None,
            thinking_mode: None,
            retry_schedule: super::RetrySchedule::default(),
        })
    }

    /// Test-only schedule compression (cfg(test), in-library tests only —
    /// no production switch exists).
    #[cfg(test)]
    pub(crate) fn set_retry_schedule_for_test(&mut self, delays_ms: Vec<u64>, window_ms: u64) {
        self.retry_schedule = super::RetrySchedule {
            delays_ms,
            window_ms,
        };
    }
    pub(super) fn set_options(
        &mut self,
        effort: Option<String>,
        thinking_mode: Option<ThinkingMode>,
    ) {
        self.effort = effort;
        self.thinking_mode = thinking_mode;
    }

    fn context_error(error: ContextError) -> ModelError {
        match error {
            ContextError::Persistence(e) => ModelError::Persistence(e),
            other => ModelError::Serialization(other.to_string()),
        }
    }
    /// P-step boundary check (design §3.2): a stop accepted before the
    /// named stage means no more preparation runs and no request exists.
    /// Stages themselves are never interrupted — P2 is an atomic write,
    /// P3–P6 hold the context lock the stop path needs too.
    fn reject_if_stopped(stop: &crate::stop_gate::StopGate, stage: &str) -> Result<(), ModelError> {
        if stop.is_stopped() {
            return Err(ModelError::stopped(format!(
                "request rejected after {stage}; no request was sent"
            )));
        }
        Ok(())
    }

    /// The thinking parameter of both request shapes and the installed
    /// template: one construction so the three sites cannot drift. None
    /// means no thinking key at all; inside the template json! it
    /// serializes as null, which the forecast reads as not-enabled.
    fn thinking_param(&self) -> Option<serde_json::Value> {
        match self.thinking_mode {
            Some(ThinkingMode::Adaptive) => Some(serde_json::json!({"type":"adaptive"})),
            Some(ThinkingMode::Disabled) => Some(serde_json::json!({"type":"disabled"})),
            Some(ThinkingMode::Enabled) | None => self.thinking_budget_tokens.map(|budget_tokens| {
                serde_json::json!({"type":"enabled","budget_tokens": budget_tokens})
            }),
        }
    }

    pub(super) fn prepare(
        &self,
        new_messages: &[Message],
        tools: &[ToolDefinition],
        stop: &crate::stop_gate::StopGate,
    ) -> Result<
        (
            MessagesRequest,
            crate::context::memory_prefix::MemoryRequestCandidate,
        ),
        ModelError,
    > {
        self.prepare_origin(new_messages, tools, stop, crate::context::Origin::UserInput)
    }

    pub(super) fn prepare_origin(
        &self,
        new_messages: &[Message],
        tools: &[ToolDefinition],
        stop: &crate::stop_gate::StopGate,
        input_origin: crate::context::Origin,
    ) -> Result<
        (
            MessagesRequest,
            crate::context::memory_prefix::MemoryRequestCandidate,
        ),
        ModelError,
    > {
        self.prepare_mode_origin(new_messages, tools, false, stop, input_origin)
    }

    pub(super) fn prepare_mode(
        &self,
        new_messages: &[Message],
        tools: &[ToolDefinition],
        compression_only: bool,
        stop: &crate::stop_gate::StopGate,
    ) -> Result<
        (
            MessagesRequest,
            crate::context::memory_prefix::MemoryRequestCandidate,
        ),
        ModelError,
    > {
        self.prepare_mode_origin(
            new_messages,
            tools,
            compression_only,
            stop,
            crate::context::Origin::UserInput,
        )
    }

    pub(super) fn prepare_mode_origin(
        &self,
        new_messages: &[Message],
        tools: &[ToolDefinition],
        compression_only: bool,
        stop: &crate::stop_gate::StopGate,
        input_origin: crate::context::Origin,
    ) -> Result<
        (
            MessagesRequest,
            crate::context::memory_prefix::MemoryRequestCandidate,
        ),
        ModelError,
    > {
        let incoming = crate::context::exchange::canonical_from_messages_origin(
            new_messages,
            0,
            input_origin,
        )?;
        let mut runtime = self
            .context
            .lock()
            .map_err(|_| ModelError::Persistence("context runtime lock is poisoned".into()))?;
        let mut prepared = if incoming.is_empty() {
            runtime.prepare_request(&[]).map_err(Self::context_error)?
        } else {
            runtime
                .append_input_and_prepare(&incoming)
                .map_err(Self::context_error)?
        };
        if prepared.records.is_empty() {
            return Err(ModelError::EmptyHistory);
        }
        // P2 boundary: the input commit finished (or there was nothing
        // to commit); a stop now stops before P3–P4 run.
        Self::reject_if_stopped(stop, "the input commit")?;
        // The memory candidate of exactly this request, computed inside
        // the SAME lock as the projection: its loaded hash is the hash
        // of the state this projection was built from. A restricted
        // (maintenance) candidate never carries new notices — they wait
        // for the next ordinary shape. The notices join the prepared
        // records AFTER the tool results of the step — they are the
        // request tail.
        let memory_candidate = runtime
            .memory_request_candidate(
                !compression_only,
                crate::context::memory_prefix::WikiDetail::Full,
            )
            .map_err(Self::context_error)?;
        let prefix_text = memory_candidate.prefix_text.clone();
        prepared
            .records
            .extend(memory_candidate.notices.iter().cloned());
        let clock = runtime.request_clock();
        // One body per request: both assemblies below reuse it.
        let body = runtime.runtime_body(&clock).map_err(Self::context_error)?;
        let thinking = self.thinking_param();
        // The waterline strip is a continuous front strip. A restricted
        // (compression-only) request strips everything. `enabled` exempts
        // BOTH the restricted strip and the compression waterline:
        // budget-mode models require the tool-turn thinking back and do
        // not check the prefix.
        // `foreign_cutoff` — the line of the newest cross-upstream
        // (non-Anthropic) model output — is checked BEFORE the `enabled`
        // exemption inside `ThinkingStrip::strips`, so it strips every
        // thinking block at or below it in every mode, `enabled`
        // included: crossing providers or relays can make old signatures
        // fail validation at some upstreams, so the switch-back policy
        // strips the pre-switch blocks uniformly.
        let strip = anthropic::ThinkingStrip {
            cutoff: runtime.thinking_cutoff(),
            strip_all: compression_only,
            keep_enabled: thinking.as_ref().is_some_and(|t| t["type"] == "enabled"),
            foreign_cutoff: runtime.foreign_thinking_cutoff(),
        };
        let (historical_system, mut messages) =
            anthropic::anthropic_context_with_clock(&prepared.records, &clock, &strip)?;
        // P4 boundary: the full projection finished.
        Self::reject_if_stopped(stop, "request assembly")?;
        anthropic::prepend_front(&mut messages, &historical_system, prefix_text.as_deref())
            .map_err(ModelError::Serialization)?;
        let instructions = runtime.agent_policy().stable_text();
        let mut wire_tools = anthropic::anthropic_tools(tools)?;
        let mut system = vec![serde_json::json!({"type":"text","text":instructions})];
        crate::context::cache::anthropic_breakpoints(
            &mut wire_tools,
            &mut system,
            &mut messages,
            runtime.cache_anchors(),
        )
        .map_err(ModelError::Serialization)?;
        let stable_messages = messages.clone();
        let placeholder = runtime
            .runtime_block(
                &body,
                crate::context::request_budget::BudgetSlot::Placeholder,
                compression_only,
            )
            .map_err(Self::context_error)?;
        anthropic::append_runtime_tail(&mut messages, &placeholder)?;
        let bound_bytes = serde_json::to_vec(
            &serde_json::json!({"system":system,"messages":messages,"tools":wire_tools}),
        )
        .map_err(|error| ModelError::Serialization(error.to_string()))?
        .len();
        let bound = crate::context::budget::estimate_bytes(bound_bytes);
        let report = runtime
            .evaluate_budget(bound, compression_only)
            .map_err(Self::context_error)?;
        messages = stable_messages;
        let tail = runtime
            .runtime_block(
                &body,
                crate::context::request_budget::BudgetSlot::Report(&report),
                compression_only,
            )
            .map_err(Self::context_error)?;
        anthropic::append_runtime_tail(&mut messages, &tail)?;
        let final_bytes = serde_json::to_vec(
            &serde_json::json!({"system":system,"messages":messages,"tools":wire_tools}),
        )
        .map_err(|error| ModelError::Serialization(error.to_string()))?
        .len();
        if final_bytes > bound_bytes {
            return Err(ModelError::Serialization(
                "fixed budget slot overflow".into(),
            ));
        }
        Ok((
            MessagesRequest {
                model: self.model.clone(),
                max_tokens: self.max_output_tokens,
                system,
                messages,
                tools: wire_tools,
                thinking,
                tool_choice: (!tools.is_empty()).then(|| serde_json::json!({"type":"auto"})),
                stop_sequences: None,
                temperature: None,
                top_p: None,
                top_k: None,
                metadata: None,
                output_config: self
                    .effort
                    .as_ref()
                    .map(|effort| serde_json::json!({"effort": effort})),
                service_tier: None,
                stream: true,
            },
            memory_candidate,
        ))
    }
    /// One attempt. Transport failures (send errors, chunk read errors,
    /// EOF before `message_stop`) are transient; stream-protocol
    /// violations (invalid JSON, event/type disagreement, `pause_turn`)
    /// and permanent provider errors never retry — an SSE `error` event
    /// is classified by its structured `error_kind`.
    async fn send_once(
        &self,
        request: &MessagesRequest,
        attempt: u32,
        progress: &mut (dyn FnMut(ModelProgress) + Send),
    ) -> Result<MessagesResponse, super::AttemptError> {
        let sending = self
            .client
            .post(&self.endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(request)
            .send();
        tokio::pin!(sending);
        let started = Instant::now();
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        heartbeat.tick().await;
        let response = loop {
            tokio::select! {
                result = &mut sending => break result,
                _ = heartbeat.tick() => progress(ModelProgress::Waiting { elapsed_secs: started.elapsed().as_secs() }),
            }
        };
        let mut response = match response {
            Ok(response) => response,
            Err(error) => {
                // Classified by origin: a builder error is a local
                // construction problem that never reached the network
                // (terminal); everything else in the send phase is
                // genuine transport and transient.
                let local = error.is_builder();
                let error = ModelError::Http(format!(
                    "Anthropic HTTP request failed on attempt {attempt}: {error}"
                ));
                return Err(if local {
                    super::AttemptError::terminal(error)
                } else {
                    super::AttemptError::retryable(error, super::RetryReason::Transport, None)
                });
            }
        };
        let status = response.status();
        if status.is_success() {
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if content_type
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("text/event-stream")
            {
                let mut parser = ClaudeSse::default();
                loop {
                    let chunk = match response.chunk().await {
                        Ok(chunk) => chunk,
                        Err(error) => {
                            return Err(super::AttemptError::retryable(
                                parser.interrupted(format!(
                                    "Anthropic stream read failed: {error}; {UNKNOWN_REMOTE_OUTCOME}"
                                )),
                                super::RetryReason::Transport,
                                None,
                            ));
                        }
                    };
                    let Some(chunk) = chunk else {
                        return match parser.finish() {
                            Ok(response) => Ok(response),
                            Err(error) => Err(classify_eof_or_protocol(error)),
                        };
                    };
                    match parser.push_with_progress(&chunk, &mut |event| {
                        progress(event);
                    }) {
                        Ok(Some(completed)) => return Ok(completed),
                        Ok(None) => {}
                        Err(error) => return Err(classify_stream_error(error)),
                    }
                }
            }
            let body = response.text().await.map_err(|e| {
                super::AttemptError::retryable(
                    ModelError::response(
                        format!("Anthropic JSON response body read failed: {e}"),
                        serde_json::json!({"raw_event":e.to_string()}),
                        None,
                    ),
                    super::RetryReason::Transport,
                    None,
                )
            })?;
            let parsed =
                anthropic::parse_json_response(&body).map_err(super::AttemptError::terminal)?;
            progress(ModelProgress::Started {
                response_id: parsed.id.clone(),
            });
            return Ok(parsed);
        }
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| super::parse_retry_after(v, super::unix_now_ms()));
        let request_id = response
            .headers()
            .get("request-id")
            .and_then(|v| v.to_str().ok())
            .or_else(|| {
                response
                    .headers()
                    .get("x-request-id")
                    .and_then(|v| v.to_str().ok())
            })
            .map(str::to_owned);
        // A permanent status is terminal even when its body cannot be
        // read: retrying a 401 because the error page got truncated
        // would burn the budget on a request that can never succeed.
        let body = match response.text().await {
            Ok(body) => body,
            Err(read) => {
                let error = ModelError::Http(format!(
                    "Anthropic HTTP {status} error body read failed: {read}"
                ));
                if matches!(
                    status.as_u16(),
                    408 | 429 | 500 | 502 | 503 | 504 | 524 | 529
                ) {
                    return Err(super::AttemptError::retryable(
                        error,
                        super::RetryReason::Transport,
                        retry_after,
                    ));
                }
                return Err(super::AttemptError::terminal(error));
            }
        };
        let raw = serde_json::from_str::<serde_json::Value>(&body)
            .unwrap_or_else(|_| serde_json::Value::String(body.clone()));
        let request_id = request_id
            .or_else(|| {
                raw.get("request_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            })
            .or_else(|| {
                raw.get("request-id")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "unknown".to_owned());
        self.context
            .lock()
            .map_err(|_| ModelError::Persistence("context lock poisoned".into()))
            .and_then(|mut runtime| {
                runtime
                    .record_http_error_usage(&raw, crate::config::ApiProtocol::AnthropicMessages)
                    .map_err(Self::context_error)
            })
            .map_err(super::AttemptError::terminal)?;
        let error_type = raw["error"]["type"]
            .as_str()
            .unwrap_or("unknown")
            .to_owned();
        let error_message = raw["error"]["message"]
            .as_str()
            .unwrap_or("unstructured API error")
            .to_owned();
        let outcome = if status.as_u16() == 504 || status.as_u16() == 408 {
            format!("; {UNKNOWN_REMOTE_OUTCOME}")
        } else {
            String::new()
        };
        let error = ModelError::response(
            format!(
                "Anthropic HTTP {status} request_id={request_id} after {attempt} attempt(s): {error_type}: {error_message}{outcome}"
            ),
            raw.clone(),
            None,
        );
        Err(classify_http_error(
            status.as_u16(),
            &raw,
            error,
            retry_after,
        ))
    }

    async fn send(
        &self,
        request: &MessagesRequest,
        prepared_send: crate::context::request_budget::PreparedSend,
        progress: &mut (dyn FnMut(ModelProgress) + Send),
        stop: &crate::stop_gate::StopGate,
    ) -> Result<MessagesResponse, ModelError> {
        let mut sent = Some(prepared_send);
        let mut first_failure: Option<Instant> = None;
        let mut attempt: u32 = 0;
        loop {
            attempt += 1;
            // The gate numbers the attempt: rejected after a stop, no
            // attempt record and no HTTP request exist for it.
            stop.begin_attempt().map_err(|stopped| {
                ModelError::stopped(format!(
                    "attempt {attempt} rejected by stop gate (cause={})",
                    stopped.cause.as_str()
                ))
            })?;
            self.context
                .lock()
                .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?
                .record_generation_attempt(sent.take())
                .map_err(Self::context_error)?;
            if attempt > 1 {
                // The backoff wait is over and the redispatch starts now:
                // report it immediately instead of letting the retrying
                // state linger until the 15s heartbeat.
                progress(ModelProgress::Waiting { elapsed_secs: 0 });
            }
            match self.send_once(request, attempt, progress).await {
                Ok(response) => return Ok(response),
                Err(attempt_error) => {
                    let super::AttemptError { error, verdict } = attempt_error;
                    let super::RetryVerdict::Retry { reason, hint_ms } = verdict else {
                        return Err(error);
                    };
                    let first = *first_failure.get_or_insert_with(Instant::now);
                    let window_ms = self.retry_schedule.window_ms;
                    let Some(delay_ms) = super::schedule_retry(
                        &self.context,
                        progress,
                        &error,
                        attempt,
                        first,
                        &self.retry_schedule,
                        hint_ms,
                        reason,
                    )?
                    else {
                        return Err(error);
                    };
                    // The wait is a cancellable sleep, no timer primitive
                    // of our own: the outer dispatch/stop select drops
                    // this future on stop, and the stop gate rejects any
                    // further attempt regardless.
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    // Re-check AFTER waking: sleep or a system suspend may
                    // have crossed the window — a deadline is a deadline,
                    // not a best effort.
                    if !super::window_allows_redispatch(first, window_ms) {
                        return Err(error);
                    }
                }
            }
        }
    }

    fn append_response(
        &self,
        response: &MessagesResponse,
    ) -> Result<(ModelResponse, Option<ModelUsage>, Option<u64>), ModelError> {
        let (model_response, records) = response.model_response()?;
        let usage = response.usage_model();
        let mut runtime = self
            .context
            .lock()
            .map_err(|_| ModelError::Persistence("context runtime lock is poisoned".into()))?;
        let record_count = records.len();
        runtime
            .append_output(&records, usage.as_ref())
            .map_err(Self::context_error)?;
        // Inside the SAME append lock: the commit added exactly one
        // assistant record (`vec![record]` in `model_response`), so the
        // high-water id IS that record's id. If the invariant ever
        // breaks, stamp nothing rather than a wrong id.
        let source_message_id = if record_count == 1 {
            runtime.last_message_id()
        } else {
            None
        };
        Ok((model_response, usage, source_message_id))
    }
}
/// Non-2xx classification: explicit structured permanence — provider
/// error types, `error.code`, or the shared billing/quota codes —
/// refuses before any status-based retry (a 429 or even a 503 carrying
/// a billing/auth error burns no budget). Among the retryable statuses,
/// 429 is rate limiting and the rest are server-side; 529 overload is
/// its own reason. Never inferred from arbitrary message text.
fn classify_http_error(
    status: u16,
    raw: &serde_json::Value,
    error: ModelError,
    hint_ms: Option<u64>,
) -> super::AttemptError {
    // Unified predicate on the real error object: any explicit
    // permanent code OR type — authentication, permission, quota,
    // invalid-request, content-policy — refuses before the status-based
    // retry, whether it sits in `type` or `code`.
    if super::is_permanent_error_object(&raw["error"]) {
        return super::AttemptError::terminal(error);
    }
    if matches!(status, 408 | 429 | 500 | 502 | 503 | 504 | 524 | 529) {
        let reason = if status == 429 {
            super::RetryReason::RateLimited
        } else if status == 529 {
            super::RetryReason::Overloaded
        } else {
            super::RetryReason::ServerError
        };
        return super::AttemptError::retryable(error, reason, hint_ms);
    }
    super::AttemptError::terminal(error)
}

/// SSE `error` events carry the structured `error_kind`; everything else
/// here is a protocol violation (invalid JSON, event/type disagreement,
/// `pause_turn`, duplicate event fields) and terminal.
fn classify_stream_error(error: ModelError) -> super::AttemptError {
    let Some(diagnostic) = error.diagnostic() else {
        return super::AttemptError::terminal(error);
    };
    // Permanence dominates the error_kind retry table: a rate_limit_error
    // envelope whose nested `error.code` is insufficient_quota must not
    // retry. The nested error object inside raw_event is the provider's
    // real error position; the envelope root is checked for events that
    // carry the code at the top level.
    if super::is_permanent_error_object(&diagnostic.body["raw_event"]["error"])
        || super::is_permanent_error_object(&diagnostic.body["raw_event"])
    {
        return super::AttemptError::terminal(error);
    }
    let verdict = match diagnostic.body["error_kind"].as_str() {
        Some("overloaded_error") => Some(super::RetryReason::Overloaded),
        Some("rate_limit_error") => Some(super::RetryReason::RateLimited),
        Some("api_error") => Some(super::RetryReason::ServerError),
        _ => None,
    };
    match verdict {
        Some(reason) => super::AttemptError::retryable(error, reason, None),
        None => super::AttemptError::terminal(error),
    }
}

/// EOF at the end of the connection: `"eof": true` marks a truncation
/// (transient); without it the error is a protocol violation reported
/// while decoding the final bytes (terminal).
fn classify_eof_or_protocol(error: ModelError) -> super::AttemptError {
    let is_eof = error
        .diagnostic()
        .is_some_and(|diagnostic| diagnostic.body["eof"] == serde_json::Value::Bool(true));
    if is_eof {
        super::AttemptError::retryable(error, super::RetryReason::Transport, None)
    } else {
        super::AttemptError::terminal(error)
    }
}

impl Model for AnthropicMessagesModel {
    type Prepared = PreparedMessages;
    fn preview(&self, tools: &[ToolDefinition]) -> Result<(), ModelError> {
        let tools = anthropic::anthropic_tools(tools)?;
        let mut runtime = self
            .context
            .lock()
            .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?;
        runtime.install_request_template(
            serde_json::json!({"model":self.model,"tools":tools,"thinking": self.thinking_param().unwrap_or(serde_json::Value::Null)}),
            crate::config::ApiProtocol::AnthropicMessages,
        );
        runtime
            .ensure_context_prediction()
            .map_err(Self::context_error)
    }
    fn context(&self) -> SharedContext {
        self.context.clone()
    }
    fn clear_context(&mut self) -> Result<(), ModelError> {
        self.context
            .lock()
            .map_err(|_| ModelError::Persistence("context runtime lock is poisoned".into()))?
            .clear_and_persist()
            .map_err(Self::context_error)
    }
    fn append_tool_result(&mut self, result: &ToolResult) -> Result<(), ModelError> {
        let message = Message {
            role: Role::Tool,
            content: MessageContent::ToolResult(result.clone()),
        };
        let records = canonical_from_messages(&[message], 0)?;
        self.context
            .lock()
            .map_err(|_| ModelError::Persistence("context runtime lock is poisoned".into()))?
            .append_and_persist(&records)
            .map_err(Self::context_error)
    }
    fn prepare_response(
        &mut self,
        new_messages: &[Message],
        tools: &[ToolDefinition],
        progress: &mut (dyn FnMut(ModelProgress) + Send),
        stop: &crate::stop_gate::StopGate,
        input_origin: crate::context::Origin,
    ) -> Result<Self::Prepared, ModelError> {
        let (mut request, mut memory_candidate) =
            self.prepare_origin(new_messages, tools, stop, input_origin)?;
        Self::reject_if_stopped(stop, "preparation")?;
        let wire =
            serde_json::to_value(&request).map_err(|e| ModelError::Serialization(e.to_string()))?;
        let mut manifest = self
            .context
            .lock()
            .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?
            .preview_request(
                &wire,
                crate::config::ApiProtocol::AnthropicMessages,
                false,
                memory_candidate.attribution_sections.as_deref(),
            )
            .map_err(Self::context_error)?;
        // P6 boundary: the provider preview finished.
        Self::reject_if_stopped(stop, "the provider preview")?;
        // The high zone only reminds and reports: the ordinary request
        // still goes out as long as it fits. Only a request that cannot
        // fit is replaced by the restricted compression-only one.
        if manifest.budget.zone == "high" {
            progress(ModelProgress::CompressionRequired {
                occupancy: manifest.budget.occupancy,
            });
        }
        // P8 boundary: the zone report is out; a stop stops the
        // restricted path before it starts.
        Self::reject_if_stopped(stop, "compression selection")?;
        if !manifest.budget.allowed {
            let compression_tools = tools
                .iter()
                .filter(|tool| crate::context::request_budget::maintenance_tool(&tool.name))
                .cloned()
                .collect::<Vec<_>>();
            // The ordinary candidate's memory parts are discarded as a
            // whole: its notices never persist — they ride whatever
            // request actually goes out, here the restricted one, which
            // carries a fresh candidate of its own.
            (request, memory_candidate) = self.prepare_mode(&[], &compression_tools, true, stop)?;
            let wire = serde_json::to_value(&request)
                .map_err(|e| ModelError::Serialization(e.to_string()))?;
            manifest = self
                .context
                .lock()
                .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?
                .preview_request(
                    &wire,
                    crate::config::ApiProtocol::AnthropicMessages,
                    true,
                    memory_candidate.attribution_sections.as_deref(),
                )
                .map_err(Self::context_error)?;
            // P8 step boundary: the restricted preview finished; there is
            // no further fallback — a restricted request that cannot fit
            // blocks the turn.
            Self::reject_if_stopped(stop, "the maintenance preview")?;
            if !manifest.budget.allowed {
                return Err(ModelError::Configuration(format!(
                    "BudgetBlocked: restricted compression request cannot fit: {}",
                    serde_json::to_string(&manifest.budget)
                        .map_err(|e| ModelError::Serialization(e.to_string()))?
                )));
            }
        }
        Ok(PreparedMessages {
            request,
            manifest,
            memory: memory_candidate,
        })
    }
    async fn dispatch(
        &mut self,
        prepared: Self::Prepared,
        progress: &mut (dyn FnMut(ModelProgress) + Send),
        stop: &crate::stop_gate::StopGate,
    ) -> Result<ModelOutput, ModelError> {
        let started = Instant::now();
        let PreparedMessages {
            request,
            manifest,
            memory,
        } = prepared;
        let response = self
            .send(
                &request,
                crate::context::request_budget::PreparedSend { manifest, memory },
                progress,
                stop,
            )
            .await?;
        let (model_response, usage, source_message_id) = self.append_response(&response)?;
        // Display-only authoritative final text of every visible text
        // block, keyed by content block index: blocks that never streamed
        // a delta are shown too. Emitted before the aggregate completions
        // so the host can suppress those for its clients; CLI/TUI ignore
        // this record and keep consuming the aggregates below.
        let blocks: Vec<(
            crate::model::TextBlockId,
            crate::model::ModelTextKind,
            String,
        )> = response
            .content
            .iter()
            .enumerate()
            .filter_map(|(index, block)| {
                let (kind, text) = match block {
                    anthropic::ContentBlock::Thinking { thinking, .. } => {
                        (crate::model::ModelTextKind::Reasoning, thinking)
                    }
                    anthropic::ContentBlock::Text { text } => {
                        (crate::model::ModelTextKind::Answer, text)
                    }
                    _ => return None,
                };
                if text.is_empty() {
                    return None;
                }
                Some((
                    crate::model::TextBlockId {
                        output: index as u64,
                        content: 0,
                    },
                    kind,
                    text.clone(),
                ))
            })
            .collect();
        if !blocks.is_empty() {
            progress(ModelProgress::ResponseBlocks {
                blocks,
                source_message_id,
            });
        }
        let reasoning = response
            .content
            .iter()
            .filter_map(|block| match block {
                anthropic::ContentBlock::Thinking { thinking, .. } => Some(thinking.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if !reasoning.is_empty() {
            progress(ModelProgress::MessageCompleted {
                kind: super::ModelTextKind::Reasoning,
                text: reasoning,
                source_message_id,
            });
        }
        if let ModelResponse::ToolCalls(_) = &model_response {
            let text = response
                .content
                .iter()
                .filter_map(|block| match block {
                    anthropic::ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>();
            if !text.is_empty() {
                progress(ModelProgress::MessageCompleted {
                    kind: super::ModelTextKind::Answer,
                    text,
                    source_message_id,
                });
            }
        }
        if let ModelResponse::ToolCalls(calls) = &model_response {
            for call in calls {
                progress(ModelProgress::ToolCall {
                    name: call.name.clone(),
                    call_id: call.id.clone(),
                });
            }
        }
        let native_closed = response.stop_reason.as_deref() == Some("end_turn")
            && matches!(
                &model_response,
                ModelResponse::FinalAnswer(_) | ModelResponse::Commentary(_)
            );
        Ok(ModelOutput {
            source_message_id,
            native_closed,
            response: model_response,
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            usage,
        })
    }
}

/// Everything P2–P8 decided for one request; `dispatch` only sends it.
/// The memory candidate travels with the request (§2.1): prefix freeze
/// and persistent notices commit atomically when this exact request —
/// ordinary or its maintenance replacement — actually goes out.
pub(crate) struct PreparedMessages {
    request: MessagesRequest,
    manifest: crate::context::request_budget::RequestManifest,
    memory: crate::context::memory_prefix::MemoryRequestCandidate,
}
