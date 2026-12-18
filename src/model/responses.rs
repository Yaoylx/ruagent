use super::{Model, ModelOutput, ModelProgress, ModelUsage};
use crate::context::exchange::{Message, ToolResult};
use crate::context::{ContextError, SharedContext};
use crate::model::ModelError;
use crate::model::wire::responses::stream::ResponsesStream;
use crate::model::wire::responses::{
    EffortResponsesRequest, ResponsesReasoning, ResponsesRequest, ResponsesResponse,
    context_messages_from_responses_items, estimate_request_input_tokens,
    responses_input_with_context_status,
};
use crate::model::wire::tools::ToolDefinition;
use std::error::Error as _;
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const UNKNOWN_REMOTE_OUTCOME: &str = "Server execution outcome is unknown; the request may still be running or billable; check provider records before manually repeating the request.";

fn is_retryable_http_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504 | 524)
}
fn is_retryable_http_response(status: reqwest::StatusCode, body: &serde_json::Value) -> bool {
    // Any explicit permanent code/type refuses first — a 503 carrying
    // invalid_request_error or invalid_api_key is not a transient
    // server error regardless of its status family.
    is_retryable_http_status(status) && !super::is_permanent_error_object(&body["error"])
}

fn http_response_error(
    status: reqwest::StatusCode,
    body: serde_json::Value,
    attempt: usize,
) -> ModelError {
    let message = body["error"]["message"]
        .as_str()
        .or_else(|| body.as_str())
        .unwrap_or("unstructured API error; see response diagnostic");
    let code = body["error"]["code"]
        .as_str()
        .or_else(|| body["error"]["type"].as_str())
        .unwrap_or("unknown");
    let mut message = format!("HTTP {status} after {attempt} attempt(s): {code}: {message}");
    if matches!(status.as_u16(), 408 | 504 | 524) {
        message.push_str(&format!("; {UNKNOWN_REMOTE_OUTCOME}"));
    }
    ModelError::response(message, body, None)
}

fn transport_error_message(
    error: &reqwest::Error,
    phase: &str,
    attempt: usize,
    elapsed_ms: u64,
    request_timeout: Duration,
) -> String {
    let kind = if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connect"
    } else if error.is_body() {
        "body"
    } else {
        "request"
    };
    let mut message = format!(
        "HTTP transport failure: phase={phase} attempt={attempt}/{} \
         kind={kind} elapsed_ms={elapsed_ms} request_timeout_ms={}: {error}",
        super::RETRY_MAX_ATTEMPTS,
        request_timeout.as_millis(),
    );
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(&format!("; caused by: {cause}"));
        source = cause.source();
    }
    message.push_str(&format!("; {UNKNOWN_REMOTE_OUTCOME}"));
    message
}

fn elapsed_ms(started_at: &Instant) -> u64 {
    u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Commits the output and returns the id of the single assistant record
/// it added, proven inside the SAME append lock. `None` when the commit
/// added anything but exactly one record (usage-only appends add none):
/// consumers must never dedupe against an unproven source.
fn append_output_for_http(
    context: &SharedContext,
    output: &[serde_json::Value],
    usage: Option<&ModelUsage>,
) -> Result<Option<u64>, ContextError> {
    let mut runtime = context
        .lock()
        .map_err(|_| ContextError::Persistence(String::from("context runtime lock is poisoned")))?;
    let messages = context_messages_from_responses_items(0, output)?;
    let record_count = messages.len();
    runtime.append_output(&messages, usage)?;
    Ok(if record_count == 1 {
        runtime.last_message_id()
    } else {
        None
    })
}

fn model_error_from_context(error: ContextError) -> ModelError {
    let message = error.to_string();
    match error {
        ContextError::Persistence(_) => ModelError::Persistence(message),
        _ => ModelError::Serialization(message),
    }
}

/// P-step boundary check (design §3.2): a stop accepted before the named
/// stage means no more preparation runs and no request exists. Stages
/// themselves are never interrupted — P2 is an atomic write, P3–P6 hold
/// the context lock the stop path needs too.
fn reject_if_stopped(stop: &crate::stop_gate::StopGate, stage: &str) -> Result<(), ModelError> {
    if stop.is_stopped() {
        return Err(ModelError::stopped(format!(
            "request rejected after {stage}; no request was sent"
        )));
    }
    Ok(())
}

pub(crate) struct ResponsesModel {
    client: reqwest::Client,
    endpoint: String,
    api_key: String,
    model: String,
    context: SharedContext,
    max_output_tokens: u64,
    request_timeout: Duration,
    effort: Option<String>,
    retry_schedule: super::RetrySchedule,
}

/// The retry-after hint of a terminal response, already validated at
/// the parse boundary: nested `error.headers` when valid, otherwise
/// the event root's — the two positions Codex reads. Both arrive
/// through the typed `retry_after_hint` side channel.
fn terminal_hint_ms(response: &ResponsesResponse) -> Option<u64> {
    response
        .retry_after_hint
        .as_deref()
        .and_then(|value| super::parse_retry_after(value, super::unix_now_ms()))
}

/// Terminal non-completed responses: permanent structured codes refuse
/// first; only the explicitly transient `error.code` values retry;
/// unknown or missing codes never do.
fn classify_terminal_response(
    response: &ResponsesResponse,
    error: ModelError,
) -> super::AttemptError {
    if response.raw["status"] == "failed" {
        if super::is_permanent_error_object(&response.raw["error"]) {
            return super::AttemptError::terminal(error);
        }
        let code = response.raw["error"]["code"]
            .as_str()
            .or_else(|| response.raw["error"]["type"].as_str());
        let hint_ms = terminal_hint_ms(response);
        let verdict = match code {
            Some("server_error") => Some((super::RetryReason::ServerError, hint_ms)),
            Some("upstream_error") => Some((super::RetryReason::ServerError, hint_ms)),
            Some("server_is_overloaded") => Some((super::RetryReason::Overloaded, hint_ms)),
            Some("rate_limit_exceeded") | Some("slow_down") => {
                Some((super::RetryReason::RateLimited, hint_ms))
            }
            _ => None,
        };
        if let Some((reason, hint_ms)) = verdict {
            return super::AttemptError::retryable(error, reason, hint_ms);
        }
    }
    super::AttemptError::terminal(error)
}

/// Stream-push errors are classified by the failure ORIGIN the parser
/// assigned at its local branches — never by re-reading keys of the
/// diagnostic JSON (a structurally broken terminal can carry any keys
/// the server happened to send, including a retryable-looking code or
/// a forged eof flag):
///   * `Truncation` — the parser's own bytes-stopped diagnostic:
///     transient transport.
///   * `ErrorEnvelope` — a verified `error` SSE event: permanent
///     structured codes in either error position refuse first; only
///     the explicitly transient codes retry; anything else terminal.
///   * `ProtocolViolation` (and diagnostics without an origin):
///     terminal. This covers bad JSON, id mismatches, oversized frames
///     AND structurally broken terminals rejected by `parse_response`.
fn classify_stream_error(error: ModelError) -> super::AttemptError {
    let Some(diagnostic) = error.diagnostic() else {
        return super::AttemptError::terminal(error);
    };
    match diagnostic.origin {
        Some(crate::model::StreamErrorOrigin::Truncation) => {
            super::AttemptError::retryable(error, super::RetryReason::Transport, None)
        }
        Some(crate::model::StreamErrorOrigin::ErrorEnvelope) => {
            // Both real error positions are checked — the envelope root
            // and the nested `error` object — because providers are
            // inconsistent about which one carries the code. Either one
            // being explicitly permanent refuses before any
            // retryable-code lookup below.
            if super::is_permanent_error_object(&diagnostic.body)
                || super::is_permanent_error_object(&diagnostic.body["error"])
            {
                return super::AttemptError::terminal(error);
            }
            let code = diagnostic.body["code"]
                .as_str()
                .or_else(|| diagnostic.body["error"]["code"].as_str());
            let hint_ms = super::retry_after_in_json(&diagnostic.body["error"]["headers"])
                .or_else(|| super::retry_after_in_json(&diagnostic.body["headers"]));
            let verdict = match code {
                Some("server_error") => Some((super::RetryReason::ServerError, hint_ms)),
                Some("upstream_error") => Some((super::RetryReason::ServerError, hint_ms)),
                Some("server_is_overloaded") => Some((super::RetryReason::Overloaded, hint_ms)),
                Some("rate_limit_exceeded") | Some("slow_down") => {
                    Some((super::RetryReason::RateLimited, hint_ms))
                }
                _ => None,
            };
            match verdict {
                Some((reason, hint_ms)) => super::AttemptError::retryable(error, reason, hint_ms),
                None => super::AttemptError::terminal(error),
            }
        }
        _ => super::AttemptError::terminal(error),
    }
}
impl ResponsesModel {
    pub(crate) fn new(
        endpoint: String,
        api_key: String,
        model: String,
        _max_input_tokens: u64,
        max_output_tokens: u64,
        request_timeout: Duration,
        context: SharedContext,
    ) -> Result<Self, ModelError> {
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(request_timeout)
            .retry(reqwest::retry::never())
            .build()
            .map_err(|error| ModelError::Http(error.to_string()))?;
        Ok(Self {
            client,
            endpoint,
            api_key,
            model,
            max_output_tokens,
            request_timeout,
            context,
            effort: None,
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

    pub(super) fn set_effort(&mut self, effort: Option<String>) {
        self.effort = effort;
    }

    fn build_request(
        &self,
        mut prepared_input: Vec<serde_json::Value>,
        tool_definitions: &[ToolDefinition],
        clock: &dyn crate::context::clock::Clock,
        compression_only: bool,
        prefix_text: Option<&str>,
    ) -> Result<EffortResponsesRequest, ModelError> {
        let policy = {
            let runtime = self
                .context
                .lock()
                .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?;
            runtime.agent_policy()
        };
        if let Some(snapshot) = prefix_text {
            prepared_input.insert(
                0,
                serde_json::json!({"role":"developer","content":snapshot}),
            );
        }
        let tools_hash = crate::persist::sha256_hex(
            serde_json::to_vec(tool_definitions)
                .map_err(|e| ModelError::Serialization(e.to_string()))?,
        );
        let cache_group = format!(
            "ruagent:{}:{}:{}",
            policy.policy_version, policy.capability_version, tools_hash
        );
        let cache_key = crate::persist::sha256_hex(cache_group.as_bytes());
        let mut request = ResponsesRequest {
            model: self.model.clone(),
            max_output_tokens: self.max_output_tokens,
            instructions: policy.stable_text(),
            input: prepared_input,
            tools: tool_definitions.iter().map(Into::into).collect(),
            parallel_tool_calls: true,
            store: false,
            stream: true,
            include: vec![String::from("reasoning.encrypted_content")],
            prompt_cache_key: Some(cache_key),
        };

        // One body per request: both assemblies below reuse it.
        let (body, placeholder) = {
            let runtime = self
                .context
                .lock()
                .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?;
            let body = runtime
                .runtime_body(clock)
                .map_err(model_error_from_context)?;
            let placeholder = runtime
                .runtime_block(
                    &body,
                    crate::context::request_budget::BudgetSlot::Placeholder,
                    compression_only,
                )
                .map_err(model_error_from_context)?;
            (body, placeholder)
        };
        let stable_input = request.input.clone();
        request.input = responses_input_with_context_status(&stable_input, &placeholder);
        let bound_bytes = serde_json::to_vec(&request)
            .map_err(|error| ModelError::Serialization(error.to_string()))?
            .len();
        let bound = estimate_request_input_tokens(&request)?;
        let tail = {
            let runtime = self
                .context
                .lock()
                .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?;
            let report = runtime
                .evaluate_budget(bound, compression_only)
                .map_err(model_error_from_context)?;
            runtime
                .runtime_block(
                    &body,
                    crate::context::request_budget::BudgetSlot::Report(&report),
                    compression_only,
                )
                .map_err(model_error_from_context)?
        };
        request.input = responses_input_with_context_status(&stable_input, &tail);
        if serde_json::to_vec(&request)
            .map_err(|error| ModelError::Serialization(error.to_string()))?
            .len()
            > bound_bytes
        {
            return Err(ModelError::Serialization(
                "fixed budget slot overflow".into(),
            ));
        }

        Ok(EffortResponsesRequest {
            request,
            reasoning: self.effort.as_ref().map(|effort| ResponsesReasoning {
                effort: effort.clone(),
            }),
        })
    }

    pub(super) fn prepare_request(
        &self,
        new_messages: &[Message],
        tool_definitions: &[ToolDefinition],
        stop: &crate::stop_gate::StopGate,
    ) -> Result<
        (
            EffortResponsesRequest,
            crate::context::memory_prefix::MemoryRequestCandidate,
        ),
        ModelError,
    > {
        self.prepare_request_mode(new_messages, tool_definitions, false, stop)
    }

    pub(super) fn prepare_request_origin(
        &self,
        new_messages: &[Message],
        tool_definitions: &[ToolDefinition],
        stop: &crate::stop_gate::StopGate,
        input_origin: crate::context::Origin,
    ) -> Result<
        (
            EffortResponsesRequest,
            crate::context::memory_prefix::MemoryRequestCandidate,
        ),
        ModelError,
    > {
        self.prepare_request_mode_origin(new_messages, tool_definitions, false, stop, input_origin)
    }

    pub(super) fn prepare_request_mode(
        &self,
        new_messages: &[Message],
        tool_definitions: &[ToolDefinition],
        compression_only: bool,
        stop: &crate::stop_gate::StopGate,
    ) -> Result<
        (
            EffortResponsesRequest,
            crate::context::memory_prefix::MemoryRequestCandidate,
        ),
        ModelError,
    > {
        self.prepare_request_mode_origin(
            new_messages,
            tool_definitions,
            compression_only,
            stop,
            crate::context::Origin::UserInput,
        )
    }

    pub(super) fn prepare_request_mode_origin(
        &self,
        new_messages: &[Message],
        tool_definitions: &[ToolDefinition],
        compression_only: bool,
        stop: &crate::stop_gate::StopGate,
        input_origin: crate::context::Origin,
    ) -> Result<
        (
            EffortResponsesRequest,
            crate::context::memory_prefix::MemoryRequestCandidate,
        ),
        ModelError,
    > {
        // One lock covers the input commit, the projection AND the
        // memory candidate: the candidate's loaded hash is the hash of
        // exactly the state this projection was built from, so a state
        // that moved since can never ride out on the old projection.
        let (mut prepared, memory_candidate) = {
            let mut runtime = self
                .context
                .lock()
                .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?;
            let messages = crate::context::exchange::canonical_from_messages_origin(
                new_messages,
                0,
                input_origin,
            )?;
            let prepared = if messages.is_empty() {
                runtime
                    .prepare_request(&[])
                    .map_err(model_error_from_context)?
            } else {
                runtime
                    .append_input_and_prepare(&messages)
                    .map_err(model_error_from_context)?
            };
            // The memory candidate of exactly this request: prefix text
            // and change notices. A restricted (maintenance) candidate
            // never carries new notices — they wait for the next
            // ordinary shape. The notices join the prepared records
            // after the step's tool results — they are the request tail.
            let memory_candidate = runtime
                .memory_request_candidate(
                    !compression_only,
                    crate::context::memory_prefix::WikiDetail::Full,
                )
                .map_err(model_error_from_context)?;
            (prepared, memory_candidate)
        };
        #[cfg(test)]
        super::test_hooks::after_input_commit();
        if prepared.records.is_empty() {
            return Err(ModelError::EmptyHistory);
        }
        // P2 boundary: the input commit finished (or there was nothing
        // to commit); a stop now stops before P3–P4 run.
        reject_if_stopped(stop, "the input commit")?;
        let prefix_text = memory_candidate.prefix_text.clone();
        prepared
            .records
            .extend(memory_candidate.notices.iter().cloned());
        let clock = self
            .context
            .lock()
            .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?
            .request_clock();
        let input =
            crate::model::wire::responses::responses_input_with_clock(&prepared.records, &clock)
                .map_err(model_error_from_context)?;
        // P4 boundary: the full projection finished.
        reject_if_stopped(stop, "request assembly")?;
        let request = self.build_request(
            input,
            tool_definitions,
            &clock,
            compression_only,
            prefix_text.as_deref(),
        )?;
        Ok((request, memory_candidate))
    }

    /// One attempt's outcome: either a completed response, or a failure
    /// carrying the verdict assigned at the failure site. Terminal
    /// non-completed responses are classified from the structured
    /// `error.code` — unknown or missing codes never retry.
    async fn send_once(
        &self,
        request: &EffortResponsesRequest,
        attempt: usize,
        on_progress: &mut (dyn FnMut(ModelProgress) + Send),
    ) -> Result<ResponsesResponse, super::AttemptError> {
        let started_at = Instant::now();
        let sending = self
            .client
            .post(self.endpoint.as_str())
            .bearer_auth(self.api_key.as_str())
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(request)
            .send();
        tokio::pin!(sending);
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        heartbeat.tick().await;
        let sent = loop {
            tokio::select! {
                result = &mut sending => break result,
                _ = heartbeat.tick() => on_progress(ModelProgress::Waiting { elapsed_secs: started_at.elapsed().as_secs() }),
            }
        };
        let response = match sent {
            Ok(response) => response,
            Err(error) => {
                // Failures are classified by origin, not uniformly: a
                // builder error is a local configuration problem (invalid
                // URL, unusable redirect policy, bad header value) — it
                // never reached the network, so retrying is pointless.
                // Genuine transport failures (connect errors, timeouts,
                // request/body errors mid-flight) are transient.
                let local = error.is_builder();
                let error = ModelError::Http(transport_error_message(
                    &error,
                    "send",
                    attempt,
                    elapsed_ms(&started_at),
                    self.request_timeout,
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
                .and_then(|value| value.to_str().ok())
                .unwrap_or("");
            if content_type
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("text/event-stream")
            {
                let response = self
                    .read_stream(response, attempt, &started_at, on_progress)
                    .await?;
                if response.raw["status"] == "completed" {
                    return Ok(response);
                }
                // Terminal but not completed: `model_response` provably
                // errors for every non-completed status (the error branch
                // precedes all decoding), so the diagnostic is exactly
                // the one the no-retry terminal path produces.
                let error = response
                    .model_response()
                    .err()
                    .expect("non-completed terminal responses always error in model_response");
                return Err(classify_terminal_response(&response, error));
            }
        }

        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| super::parse_retry_after(value, super::unix_now_ms()));
        let body = match response.text().await {
            Ok(body) => body,
            Err(error) => {
                // The status was already answered: a permanent status is
                // terminal even when its body cannot be read — retrying a
                // 401/403 because the error page got truncated would burn
                // the budget on a request that can never succeed. Only a
                // retryable status makes the read failure transient.
                let error = transport_error_message(
                    &error,
                    "read_body",
                    attempt,
                    elapsed_ms(&started_at),
                    self.request_timeout,
                );
                if is_retryable_http_status(status) {
                    return Err(super::AttemptError::retryable(
                        ModelError::Http(error),
                        super::RetryReason::Transport,
                        retry_after,
                    ));
                }
                return Err(super::AttemptError::terminal(ModelError::Http(error)));
            }
        };

        let body = serde_json::from_str::<serde_json::Value>(&body)
            .unwrap_or(serde_json::Value::String(body));
        self.context
            .lock()
            .map_err(|_| ModelError::Persistence("context lock poisoned".into()))
            .and_then(|mut runtime| {
                runtime
                    .record_http_error_usage(&body, crate::config::ApiProtocol::Responses)
                    .map_err(model_error_from_context)
            })
            .map_err(super::AttemptError::terminal)?;
        if status.is_success() {
            return Err(super::AttemptError::terminal(ModelError::response(
                "Requested stream=true but server did not return text/event-stream; no output committed",
                body,
                None,
            )));
        }
        // Permanent errors first: quota/billing codes in the body refuse
        // before any status-based retry.
        if is_retryable_http_response(status, &body) {
            let reason = if status.as_u16() == 429 {
                super::RetryReason::RateLimited
            } else {
                super::RetryReason::ServerError
            };
            return Err(super::AttemptError::retryable(
                http_response_error(status, body, attempt),
                reason,
                retry_after,
            ));
        }
        Err(super::AttemptError::terminal(http_response_error(
            status, body, attempt,
        )))
    }

    async fn send_request(
        &self,
        request: &EffortResponsesRequest,
        prepared_send: crate::context::request_budget::PreparedSend,
        on_progress: &mut (dyn FnMut(ModelProgress) + Send),
        stop: &crate::stop_gate::StopGate,
    ) -> Result<ResponsesResponse, ModelError> {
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
                .map_err(model_error_from_context)?;
            if attempt > 1 {
                // The backoff wait is over and the redispatch starts now:
                // report it immediately instead of letting the retrying
                // state linger until the 15s heartbeat.
                on_progress(ModelProgress::Waiting { elapsed_secs: 0 });
            }

            match self.send_once(request, attempt as usize, on_progress).await {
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
                        on_progress,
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

    /// Reads one SSE stream: the terminal response, or the failure with
    /// its retry verdict. Transport interruptions (the connection ending
    /// before the protocol terminal) are transient; protocol-integrity
    /// failures (invalid SSE JSON, a changed response id, oversized
    /// frames) never retry; an `error` SSE event is classified by its
    /// structured code.
    async fn read_stream(
        &self,
        mut response: reqwest::Response,
        attempt: usize,
        started_at: &Instant,
        on_progress: &mut (dyn FnMut(ModelProgress) + Send),
    ) -> Result<ResponsesResponse, super::AttemptError> {
        let mut stream = ResponsesStream::default();
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        heartbeat.tick().await;
        let mut last_progress = Instant::now();
        loop {
            let chunk = tokio::select! {
                chunk = response.chunk() => chunk,
                _ = heartbeat.tick() => {
                    if last_progress.elapsed() >= Duration::from_secs(15) {
                        on_progress(ModelProgress::Waiting { elapsed_secs: started_at.elapsed().as_secs() });
                    }
                    continue;
                }
            };
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    return Err(super::AttemptError::retryable(
                        stream.truncated(transport_error_message(
                            &error,
                            "read_stream",
                            attempt,
                            elapsed_ms(started_at),
                            self.request_timeout,
                        )),
                        super::RetryReason::Transport,
                        None,
                    ));
                }
            };
            let Some(chunk) = chunk else {
                // The connection ended before any protocol terminal event:
                // truncated output is transient regardless of how far the
                // stream got.
                return Err(super::AttemptError::retryable(
                    stream
                        .truncated("connection ended before response.completed/failed/incomplete"),
                    super::RetryReason::Transport,
                    None,
                ));
            };
            let pushed = stream.push(&chunk, &mut |progress| {
                last_progress = Instant::now();
                on_progress(progress);
            });
            match pushed {
                Ok(Some(response)) => return Ok(response),
                Ok(None) => {}
                Err(error) => return Err(classify_stream_error(error)),
            }
        }
    }

    fn finish_response(
        &self,
        response: Result<ResponsesResponse, ModelError>,
        elapsed_ms: u64,
    ) -> Result<ModelOutput, ModelError> {
        let response = response.map_err(|error| self.record_failed_usage(error))?;
        let usage = response.usage.clone().map(ModelUsage::from);
        let model_response = response
            .model_response()
            .map_err(|error| self.record_failed_usage(error))?;
        let native_closed = response.raw["status"] == "completed"
            && matches!(
                &model_response,
                crate::context::exchange::ModelResponse::FinalAnswer(_)
                    | crate::context::exchange::ModelResponse::Commentary(_)
            );
        // The record count is proven inside the append lock itself:
        // exactly one assistant record means the high-water id IS its id;
        // anything else yields no source rather than a wrong one.
        let source_message_id = append_output_for_http(
            &self.context,
            &response.output,
            usage.as_ref(),
        )
        .map_err(|error| {
            ModelError::response(
                format!(
                    "Responses response {} could not be committed; no tools executed: {error}",
                    response.id
                ),
                response.raw,
                usage.clone(),
            )
        })?;
        Ok(ModelOutput {
            source_message_id,
            native_closed,
            response: model_response,
            elapsed_ms,
            usage,
        })
    }

    fn record_failed_usage(&self, mut error: ModelError) -> ModelError {
        let usage = error
            .diagnostic()
            .and_then(|diagnostic| diagnostic.usage.clone())
            .filter(|usage| usage.complete_input_tokens.is_some());
        if let Some(usage) = usage
            && let Err(save_error) =
                append_output_for_http(&self.context, &[], Some(&usage)).map(|_| ())
            && let ModelError::Response { message, .. } = &mut error
        {
            message.push_str(&format!(
                "; also failed to persist input usage: {save_error}"
            ));
        }
        error
    }
}
impl Model for ResponsesModel {
    type Prepared = PreparedResponses;
    fn preview(&self, tools: &[ToolDefinition]) -> Result<(), ModelError> {
        let tools: Vec<crate::model::wire::tools::ResponsesToolDefinition> =
            tools.iter().map(Into::into).collect();
        let mut runtime = self
            .context
            .lock()
            .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?;
        runtime.install_request_template(
            serde_json::json!({"model":self.model,"tools":tools}),
            crate::config::ApiProtocol::Responses,
        );
        runtime
            .ensure_context_prediction()
            .map_err(model_error_from_context)
    }
    fn context(&self) -> SharedContext {
        self.context.clone()
    }
    fn clear_context(&mut self) -> Result<(), ModelError> {
        self.context
            .lock()
            .map_err(|_| {
                ContextError::Persistence(String::from("context runtime lock is poisoned"))
            })
            .and_then(|mut runtime| runtime.clear_and_persist())
            .map_err(model_error_from_context)
    }

    fn append_tool_result(&mut self, result: &ToolResult) -> Result<(), ModelError> {
        let canonical = vec![crate::context::ContextMessage {
            origin: crate::context::Origin::ToolOutput,
            id: crate::context::MessageId::new(0),
            role: crate::context::ContextRole::Tool,
            blocks: vec![crate::context::CanonicalBlock::ToolResult {
                call_id: result.call_id.clone(),
                content: serde_json::Value::String(result.output.clone()),
                is_error: Some(result.is_error),
            }],
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        }];
        self.context
            .lock()
            .map_err(|_| {
                ContextError::Persistence(String::from("context runtime lock is poisoned"))
            })
            .and_then(|mut runtime| runtime.append_and_persist(&canonical))
            .map_err(model_error_from_context)
    }
    fn prepare_response(
        &mut self,
        new_messages: &[Message],
        tool_definitions: &[ToolDefinition],
        on_progress: &mut (dyn FnMut(ModelProgress) + Send),
        stop: &crate::stop_gate::StopGate,
        input_origin: crate::context::Origin,
    ) -> Result<Self::Prepared, ModelError> {
        let maintenance_definitions = tool_definitions
            .iter()
            .filter(|tool| crate::context::request_budget::maintenance_tool(&tool.name))
            .cloned()
            .collect::<Vec<_>>();
        let (mut request, mut memory_candidate) =
            self.prepare_request_origin(new_messages, tool_definitions, stop, input_origin)?;
        reject_if_stopped(stop, "preparation")?;
        let wire =
            serde_json::to_value(&request).map_err(|e| ModelError::Serialization(e.to_string()))?;
        let mut manifest = self
            .context
            .lock()
            .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?
            .preview_request(
                &wire,
                crate::config::ApiProtocol::Responses,
                false,
                memory_candidate.attribution_sections.as_deref(),
            )
            .map_err(model_error_from_context)?;
        // P6 boundary: the provider preview finished.
        reject_if_stopped(stop, "the provider preview")?;
        // The high zone only reminds and reports: the ordinary request
        // still goes out as long as it fits. Only a request that cannot
        // fit is replaced by the restricted compression-only one.
        if manifest.budget.zone == "high" {
            on_progress(ModelProgress::CompressionRequired {
                occupancy: manifest.budget.occupancy,
            });
        }
        // P8 boundary: the zone report is out; a stop stops the
        // restricted path before it starts.
        reject_if_stopped(stop, "compression selection")?;
        if !manifest.budget.allowed {
            // The ordinary candidate's memory parts are discarded as a
            // whole; the restricted request carries a fresh candidate.
            (request, memory_candidate) =
                self.prepare_request_mode(&[], &maintenance_definitions, true, stop)?;
            let wire = serde_json::to_value(&request)
                .map_err(|e| ModelError::Serialization(e.to_string()))?;
            manifest = self
                .context
                .lock()
                .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?
                .preview_request(
                    &wire,
                    crate::config::ApiProtocol::Responses,
                    true,
                    memory_candidate.attribution_sections.as_deref(),
                )
                .map_err(model_error_from_context)?;
            // P8 step boundary: the restricted preview finished; there is
            // no further fallback — a restricted request that cannot fit
            // blocks the turn.
            reject_if_stopped(stop, "the maintenance preview")?;
            if !manifest.budget.allowed {
                return Err(ModelError::Configuration(format!(
                    "BudgetBlocked: restricted compression request cannot fit: {}",
                    serde_json::to_string(&manifest.budget)
                        .map_err(|e| ModelError::Serialization(e.to_string()))?
                )));
            }
        }
        Ok(PreparedResponses {
            request,
            manifest,
            memory: memory_candidate,
        })
    }
    async fn dispatch(
        &mut self,
        prepared: Self::Prepared,
        on_progress: &mut (dyn FnMut(ModelProgress) + Send),
        stop: &crate::stop_gate::StopGate,
    ) -> Result<ModelOutput, ModelError> {
        let response_started_at = Instant::now();
        let PreparedResponses {
            request,
            manifest,
            memory,
        } = prepared;
        let response = self
            .send_request(
                &request,
                crate::context::request_budget::PreparedSend { manifest, memory },
                on_progress,
                stop,
            )
            .await;
        let response_elapsed_ms = elapsed_ms(&response_started_at);
        // Keep the output of a successful response for the display-only
        // final block record; `finish_response` consumes the response.
        // The terminal status must be EXPLICITLY `completed`: `finish_
        // response` alone only proves the items decoded and the append
        // succeeded, and a truncated `incomplete` response whose items
        // all completed would otherwise still emit its record — the
        // record is the completion authority, so it must never appear
        // for incomplete/failed/cancelled/stopped responses (T2.2).
        let completed_output = response
            .as_ref()
            .ok()
            .filter(|response| response.raw["status"] == "completed")
            .map(|response| response.output.clone());
        let result = self.finish_response(response, response_elapsed_ms);
        // The record is emitted only after the output committed (Ok), so
        // failed/incomplete/cancelled/stopped responses produce none; its
        // source is the producer's own in-lock evidence, nothing else.
        let source_message_id = result
            .as_ref()
            .ok()
            .and_then(|output| output.source_message_id);
        if result.is_ok()
            && let Some(output) = completed_output
        {
            let blocks = final_block_record(&output);
            if !blocks.is_empty() {
                on_progress(ModelProgress::ResponseBlocks {
                    blocks,
                    source_message_id,
                });
            }
        }
        result
    }
}

/// Display-only authoritative final text of every visible text part of a
/// successful Responses output, keyed by (output index, content index).
/// Items without text (reasoning) and empty text parts are not listed.
fn final_block_record(
    output: &[serde_json::Value],
) -> Vec<(
    crate::model::TextBlockId,
    crate::model::ModelTextKind,
    String,
)> {
    use crate::model::ModelTextKind;
    let mut blocks = Vec::new();
    for (output_index, item) in output.iter().enumerate() {
        if item.get("type").and_then(serde_json::Value::as_str) != Some("message") {
            continue;
        }
        let item_kind =
            if item.get("phase").and_then(serde_json::Value::as_str) == Some("commentary") {
                ModelTextKind::Commentary
            } else {
                ModelTextKind::Answer
            };
        let content = item
            .get("content")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        for (content_index, part) in content.iter().enumerate() {
            let (kind, text) = match part.get("type").and_then(serde_json::Value::as_str) {
                Some("output_text") => (
                    item_kind,
                    part.get("text").and_then(serde_json::Value::as_str),
                ),
                Some("refusal") => (
                    ModelTextKind::Refusal,
                    part.get("refusal").and_then(serde_json::Value::as_str),
                ),
                _ => continue,
            };
            let Some(text) = text else { continue };
            if text.is_empty() {
                continue;
            }
            blocks.push((
                crate::model::TextBlockId {
                    output: output_index as u64,
                    content: content_index as u64,
                },
                kind,
                text.to_owned(),
            ));
        }
    }
    blocks
}

/// Everything P2–P8 decided for one request; `dispatch` only sends it.
/// The memory candidate travels with the request (§2.1): prefix freeze
/// and persistent notices commit atomically when this exact request —
/// ordinary or its maintenance replacement — actually goes out.
pub(crate) struct PreparedResponses {
    request: EffortResponsesRequest,
    manifest: crate::context::request_budget::RequestManifest,
    memory: crate::context::memory_prefix::MemoryRequestCandidate,
}
