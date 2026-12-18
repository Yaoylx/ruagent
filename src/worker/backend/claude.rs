//! Claude Code worker through the pinned `@agentclientprotocol/claude-agent-acp`
//! adapter (integrations/claude-agent-acp). One adapter process per invocation:
//! initialize, `session/new` or `session/resume`, `session/set_mode`, one
//! `session/prompt`, then close. Stop confirmation uses the adapter identity
//! saved with `WorkTaskGuard::save_process` and its process group.
use crate::config::workers::{ClaudePermissionMode, WorkerProfile};
use crate::worker::acp::{AcpEvent, AcpTransport, RpcError};
use crate::worker::activity::{DisplayDelta, ToolCalls};
use crate::worker::runtime::{
    WorkerAnswer, WorkerControl, WorkerLease, WorkerQuestion, WorkerRuntime,
};
use crate::worker::task::WorkTaskGuard;
use crate::worker::{
    WorkAgentError, WorkRequest, WorkResult, WorkStatus, WorkerEvent, WorkerEventSender,
    WorkerSession,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;
use tokio::time::Instant;

/// Adapter version whose behaviour this module was validated against
/// (integrations/claude-agent-acp/TESTING.md).
pub(crate) const CLAUDE_AGENT_ACP_VERSION: &str = "0.117.1";
const ADAPTER_NAME: &str = "@agentclientprotocol/claude-agent-acp";
/// The adapter forces a cancelled turn to settle after 30 s.
const CANCEL_GRACE: Duration = Duration::from_secs(35);
const MAX_DELIVERY: usize = 1024 * 1024;
const MAX_EVENTS: usize = 8 * 1024 * 1024;
const MAX_QUESTIONS: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ClaudeBinding {
    pub(crate) profile_id: String,
    pub(crate) external_session_id: String,
    pub(crate) cwd: PathBuf,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ClaudePhase {
    #[default]
    Opening,
    Ready,
    Running,
    Cancelling,
    Finalizing,
    Finished,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ClaudeTermination {
    Returned,
    Cancelled,
    Timeout,
    Interrupted,
    NeedsInput,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ClaudeOutcome {
    /// Cancellation accepted before any prompt was dispatched: the
    /// native side provably never ran a turn — typed proof, never
    /// inferred from transport strings.
    #[serde(default)]
    pub(crate) cancelled_before_dispatch: bool,
    pub(crate) termination: ClaudeTermination,
    pub(crate) cancellation_requested: Option<ClaudeTermination>,
    pub(crate) stop_reason: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) protocol_error: Option<RpcError>,
    pub(crate) final_message: Option<String>,
    pub(crate) delivery: String,
    pub(crate) truncated: bool,
}

/// The display conversion of one Claude frame, shared verbatim by the
/// live dispatch below and the lookback replay of the persisted
/// records: only prompt-time notifications convert, server requests
/// never do, and the update conversion — tool-state merge included —
/// runs exactly once per frame, where the live path reached
/// `ToolCalls::observe`.
pub(crate) fn project(
    tools: &mut crate::worker::activity::ToolCalls,
    frame: crate::worker::activity::Frame<'_>,
) -> Option<crate::worker::activity::DisplayDelta> {
    if frame.stamp != crate::worker::activity::Stamp::Prompt(true) {
        return None;
    }
    if crate::worker::activity::is_server_request(frame.message) {
        return None;
    }
    let update = frame.message.pointer("/params/update")?;
    crate::worker::activity::display_delta(tools, update)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct ClaudeTaskRecord {
    pub(crate) binding: Option<ClaudeBinding>,
    pub(crate) phase: ClaudePhase,
    pub(crate) agent_info: Option<Value>,
    pub(crate) permission_mode: Option<String>,
    /// No live process is attributed to this run. Set when a run ends with
    /// the adapter closed and its process group empty — and also when the
    /// adapter never spawned (spawn failure) or by `/worker recover`, whose
    /// verdict may rest on a prior confirmation or a reboot rather than any
    /// exit observation. It never covers processes outside the adapter
    /// group.
    pub(crate) cleanup_confirmed: bool,
    pub(crate) outcome: Option<ClaudeOutcome>,
    /// Why this invocation's turn is KNOWN to be over — see
    /// `pi_worker::PiTaskRecord::end_proof`; same meaning here. Never
    /// copied by `next_run`.
    #[serde(default)]
    pub(crate) end_proof: Option<String>,
    pub(crate) event_log: Option<PathBuf>,
    pub(crate) events_truncated: bool,
    pub(crate) before: Option<crate::worker::observation::GitObservation>,
    pub(crate) after: Option<crate::worker::observation::GitObservation>,
}

impl ClaudeTaskRecord {
    pub(crate) fn next_run(&self) -> Self {
        Self {
            binding: self.binding.clone(),
            // Admission may fail before run() starts; keep the source proof
            // until a new adapter is spawned.
            cleanup_confirmed: self.cleanup_confirmed,
            ..Self::default()
        }
    }
}

/// `_meta` of `session/new` and `session/resume`. Disallowing EnterPlanMode
/// keeps ExitPlanMode's context-clearing choices, which rotate the session id
/// without telling the client (claude-agent-acp issue #906), out of reach.
pub(crate) fn session_meta() -> Value {
    json!({"claudeCode": {"options": {"disallowedTools": ["EnterPlanMode"]}}})
}

/// The adapter version must be the pinned one before any session request.
pub(crate) fn check_agent_info(agent_info: Option<&Value>) -> Result<(), String> {
    let name = agent_info
        .and_then(|info| info.get("name"))
        .and_then(Value::as_str);
    let version = agent_info
        .and_then(|info| info.get("version"))
        .and_then(Value::as_str);
    if name != Some(ADAPTER_NAME) || version != Some(CLAUDE_AGENT_ACP_VERSION) {
        return Err(format!(
            "Claude Code adapter mismatch: expected {ADAPTER_NAME} {CLAUDE_AGENT_ACP_VERSION}, observed {} {}; run `npm ci` in integrations/claude-agent-acp",
            name.unwrap_or("<missing>"),
            version.unwrap_or("<missing>")
        ));
    }
    Ok(())
}

/// Text of agent message chunks, and the text of the last assistant message,
/// grouped by the `messageId` the adapter puts on every chunk.
#[derive(Debug, Default)]
pub(crate) struct Delivery {
    pub(crate) all: String,
    pub(crate) last_message_id: Option<String>,
    pub(crate) last_message: String,
    pub(crate) truncated: bool,
}

impl Delivery {
    pub(crate) fn push(&mut self, message_id: Option<&str>, text: &str) {
        append_bounded(&mut self.all, text, &mut self.truncated);
        if self.last_message_id.as_deref() != message_id {
            self.last_message.clear();
            self.last_message_id = message_id.map(str::to_owned);
        }
        append_bounded(&mut self.last_message, text, &mut self.truncated);
    }
}

struct PendingInput {
    id: Value,
    options: Vec<Value>,
}

struct Execution<'a> {
    request: &'a WorkRequest,
    task: &'a mut WorkTaskGuard,
    state: ClaudeTaskRecord,
    transport: AcpTransport,
    runtime: WorkerRuntime,
    lease: &'a mut WorkerLease,
    events: WorkerEventSender,
    questions: HashMap<String, PendingInput>,
    next_question: usize,
    log: File,
    log_bytes: usize,
    in_prompt: bool,
    delivery: Delivery,
    cancellation: Option<ClaudeTermination>,
    cancel_deadline: Option<Instant>,
    session_id: Option<String>,
    tools: ToolCalls,
    /// Set when `session/prompt` is handed to the wire; before that, no
    /// turn of this invocation exists on the native side.
    turn_dispatched: bool,
    /// Set when the prompt's response frame — result or application
    /// error alike — was received: the turn boundary itself.
    turn_answered: bool,
    /// Requests that reached the wire without ever receiving a valid
    /// terminal response. Any non-zero count blocks the negative proof:
    /// what the adapter did with them is unknown. Never decremented — a
    /// request gets exactly one response.
    unanswered: u32,
}

/// A failure before the prompt is a configuration or setup fault; a failure
/// of the exchange keeps its protocol shape.
enum Failure {
    Setup(String),
    Rpc(RpcError),
    /// Cancellation accepted before any prompt was dispatched — the
    /// native side provably never ran a turn. Typed so the outcome
    /// never infers this shape from a transport string.
    CancelledBeforeDispatch,
}

impl From<RpcError> for Failure {
    fn from(error: RpcError) -> Self {
        Self::Rpc(error)
    }
}

impl From<String> for Failure {
    fn from(error: String) -> Self {
        Self::Rpc(error.into())
    }
}

pub(crate) async fn run(
    request: &WorkRequest,
    profile: &WorkerProfile,
    task: &mut WorkTaskGuard,
    runtime: WorkerRuntime,
    lease: &mut WorkerLease,
    events: WorkerEventSender,
    timeout: Duration,
) -> Result<WorkResult, WorkAgentError> {
    let WorkerProfile::ClaudeCode {
        command,
        permission_mode,
        env,
    } = profile
    else {
        return Err(WorkAgentError::Configuration(
            "expected Claude Code worker profile".into(),
        ));
    };
    if request.checkout_mode != crate::worker::CheckoutMode::CurrentDirectory {
        return Err(WorkAgentError::Configuration(
            "Claude Code works only in the project directory".into(),
        ));
    }
    if std::env::var_os("CLAUDE_CODE_EXECUTABLE").is_some() {
        return Err(WorkAgentError::Configuration(
            "CLAUDE_CODE_EXECUTABLE is set in the ruagent environment; unset it so the pinned adapter runs its bundled Claude Code".into(),
        ));
    }
    let profile_id = request
        .worker_profile
        .clone()
        .ok_or_else(|| WorkAgentError::Configuration("Claude Code profile is missing".into()))?;
    let mut state = match task.backend() {
        Some(crate::worker::task::BackendState::Claude(state)) => state.as_ref().clone(),
        _ => Default::default(),
    };
    match (&state.binding, &request.session) {
        (Some(binding), WorkerSession::Resume { .. }) => {
            if binding.profile_id != profile_id || binding.cwd != request.cwd {
                return Err(WorkAgentError::Configuration(
                    "Claude Code session binding does not match this invocation; no replacement session was created".into(),
                ));
            }
        }
        (None, WorkerSession::New { .. }) => {}
        (None, _) => {
            return Err(WorkAgentError::Configuration(
                "resume has no Claude Code session binding".into(),
            ));
        }
        (Some(_), _) => {
            return Err(WorkAgentError::Configuration(
                "a Claude Code session binding can only be resumed".into(),
            ));
        }
    }
    let event_log = task.event_log_path(crate::worker::Backend::Claude);
    state.event_log = Some(event_log.clone());
    state.permission_mode = Some(permission_mode.as_str().into());
    state.before = Some(crate::worker::observation::GitObservation::capture(&request.cwd).await);
    let log = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&event_log)
        .map_err(|error| {
            WorkAgentError::Configuration(format!("cannot create Claude Code event log: {error}"))
        })?;
    state.cleanup_confirmed = false;
    task.set_backend(crate::worker::task::BackendState::Claude(Box::new(
        state.clone(),
    )))
    .map_err(|error| WorkAgentError::Protocol(error.to_string()))?;
    let transport = match AcpTransport::spawn(command, &[], &request.cwd, env) {
        Ok(transport) => transport,
        Err(error) => {
            state.cleanup_confirmed = true;
            task.set_backend(crate::worker::task::BackendState::Claude(Box::new(
                state.clone(),
            )))
            .map_err(|error| WorkAgentError::Protocol(error.to_string()))?;
            return Err(WorkAgentError::Launch(error));
        }
    };
    // The stop check after a crash depends on this identity, so it is saved
    // before any request and a missing one stops here.
    let spawned = match transport.pid() {
        Some(pid) => match crate::process::query_process_start(pid) {
            Ok(Some(start_token)) => Ok(crate::process::ProcessIdentity { pid, start_token }),
            Ok(None) => Err(format!(
                "Claude Code adapter process {pid} exited before its start time was read"
            )),
            Err(error) => Err(format!(
                "cannot read Claude Code adapter process {pid} start time: {error}"
            )),
        },
        None => Err("Claude Code adapter has no process id after spawn".to_owned()),
    }
    .and_then(|identity| {
        task.save_process(identity.clone())
            .map(|()| identity)
            .map_err(|error| format!("cannot persist Claude Code adapter identity: {error}"))
    });
    let mut transport = transport;
    let identity = match spawned {
        Ok(identity) => identity,
        Err(error) => {
            return Err(WorkAgentError::Launch(
                match transport.close(Duration::from_secs(5)).await {
                    Ok(()) => error,
                    Err(close) => format!("{error}; adapter close was not confirmed: {close}"),
                },
            ));
        }
    };
    let mut execution = Execution {
        request,
        task,
        state,
        transport,
        runtime,
        lease,
        events,
        questions: HashMap::new(),
        next_question: 0,
        log,
        log_bytes: 0,
        in_prompt: false,
        delivery: Delivery::default(),
        cancellation: None,
        cancel_deadline: None,
        session_id: None,
        tools: ToolCalls::default(),
        turn_dispatched: false,
        turn_answered: false,
        unanswered: 0,
    };
    let result = execution
        .perform(&profile_id, *permission_mode, timeout)
        .await;
    if execution.state.end_proof.is_none() {
        execution.state.end_proof = turn_end_proof(
            execution.turn_answered,
            execution.turn_dispatched,
            execution.unanswered,
        );
    }
    if execution.state.end_proof.is_some()
        && let Err(error) = execution.persist()
    {
        execution.notice(format!("end evidence persistence failed: {error}"));
    }
    execution.lease.close_controls();
    execution.state.phase = ClaudePhase::Finalizing;
    let finalizing_error = execution.persist().err();
    let answered = execution.cancel_questions().await;
    let cleanup = match execution.transport.close(Duration::from_secs(5)).await {
        Ok(()) => group_exited(identity.pid).await,
        Err(error) => Err(error),
    };
    execution.state.cleanup_confirmed = cleanup.is_ok();
    execution.state.after =
        Some(crate::worker::observation::GitObservation::capture(&request.cwd).await);
    let mut outcome = execution.outcome(result);
    for error in [
        finalizing_error.map(|error| format!("could not persist finalizing phase: {error}")),
        answered
            .err()
            .map(|error| format!("could not withdraw pending input: {error}")),
        cleanup.err(),
    ]
    .into_iter()
    .flatten()
    {
        outcome.error = Some(match outcome.error.take() {
            Some(previous) => format!("{previous}; {error}"),
            None => error,
        });
    }
    if let Some(text) = &outcome.final_message {
        execution
            .task
            .save_received("final_message", &Value::String(text.clone()))
            .map_err(|error| WorkAgentError::Protocol(error.to_string()))?;
    }
    let result = make_result(request, &outcome);
    execution.state.outcome = Some(outcome);
    execution.state.phase = ClaudePhase::Finished;
    execution.log.sync_all().map_err(|error| {
        WorkAgentError::Protocol(format!("cannot sync Claude Code event log: {error}"))
    })?;
    execution.persist().map_err(WorkAgentError::Protocol)?;
    Ok(result)
}

impl Execution<'_> {
    fn persist(&mut self) -> Result<(), String> {
        self.task
            .set_backend(crate::worker::task::BackendState::Claude(Box::new(
                self.state.clone(),
            )))
            .map_err(|error| error.to_string())
    }

    fn notice(&self, text: String) {
        let _ = self.events.send(WorkerEvent::Activity {
            task_id: self.request.task_id.clone(),
            text,
        });
    }

    async fn perform(
        &mut self,
        profile_id: &str,
        permission_mode: ClaudePermissionMode,
        timeout: Duration,
    ) -> Result<Value, Failure> {
        let init = self
            .exchange(
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{}}),
                Duration::from_secs(30),
            )
            .await?;
        self.state.agent_info = init.get("agentInfo").cloned();
        self.persist().map_err(Failure::Setup)?;
        check_agent_info(init.get("agentInfo")).map_err(Failure::Setup)?;
        let meta = session_meta();
        // The worker instructions are the session's system prompt. The adapter
        // keeps the one recorded when the session was created and ignores a
        // different one on resume; it is sent again for installs that do not
        // record it.
        let instructions = self
            .request
            .system_prompt
            .clone()
            .ok_or_else(|| Failure::Setup("Claude Code task has no system prompt".into()))?;
        let system_prompt =
            json!({"mode":"append","content":[{"type":"text","text":instructions}]});
        let resumed = self.state.binding.is_some();
        let opened = if let Some(binding) = self.state.binding.clone() {
            let opened = self
                .exchange(
                    "session/resume",
                    json!({"sessionId":binding.external_session_id,"cwd":self.request.cwd,"mcpServers":[],"systemPrompt":system_prompt,"_meta":meta}),
                    Duration::from_secs(60),
                )
                .await?;
            self.session_id = Some(binding.external_session_id);
            opened
        } else {
            let opened = self
                .exchange(
                    "session/new",
                    json!({"cwd":self.request.cwd,"mcpServers":[],"systemPrompt":system_prompt,"_meta":meta}),
                    Duration::from_secs(60),
                )
                .await?;
            let id = opened
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| Failure::Setup("adapter returned no session id".into()))?
                .to_owned();
            self.state.binding = Some(ClaudeBinding {
                profile_id: profile_id.into(),
                external_session_id: id.clone(),
                cwd: self.request.cwd.clone(),
            });
            self.session_id = Some(id);
            opened
        };
        let session_id = self.session_id.clone().expect("session id set above");
        let wanted = permission_mode.as_str();
        let current = opened
            .pointer("/modes/currentModeId")
            .and_then(Value::as_str);
        if current != Some(wanted) {
            let available = opened
                .pointer("/modes/availableModes")
                .and_then(Value::as_array)
                .is_some_and(|modes| {
                    modes
                        .iter()
                        .any(|mode| mode.get("id").and_then(Value::as_str) == Some(wanted))
                });
            if !available {
                return Err(Failure::Setup(format!(
                    "Claude Code does not offer permission mode {wanted} in this environment (bypassPermissions is unavailable to root); configure another permissionMode"
                )));
            }
            self.exchange(
                "session/set_mode",
                json!({"sessionId":session_id,"modeId":wanted}),
                Duration::from_secs(30),
            )
            .await?;
        }
        self.state.phase = ClaudePhase::Ready;
        self.persist().map_err(Failure::Setup)?;
        let _ = self.events.send(WorkerEvent::Started {
            task_id: self.request.task_id.clone(),
            session_id: session_id.clone(),
        });
        if self.cancellation.is_some() {
            return Err(Failure::CancelledBeforeDispatch);
        }
        self.state.phase = ClaudePhase::Running;
        self.persist().map_err(Failure::Setup)?;
        if let Some(hash) = &self.request.rules_hash {
            self.task
                .save_delivered_rules_hash(hash)
                .map_err(|error| Failure::Setup(error.to_string()))?;
        }
        let _ = self.events.send(WorkerEvent::Prompt {
            task_id: self.request.task_id.clone(),
            prompt: if resumed {
                self.request.prompt.clone()
            } else {
                format!("{instructions}\n{}", self.request.prompt)
            },
        });
        self.in_prompt = true;
        self.turn_dispatched = true;
        let response = self
            .exchange(
                "session/prompt",
                json!({"sessionId":session_id,"prompt":[{"type":"text","text":self.request.prompt}]}),
                timeout,
            )
            .await;
        self.in_prompt = false;
        if crate::worker::backend::pi::valid_terminal_answer("session/prompt", &response) {
            // Evidence is stamped and persisted at the observation point:
            // a later abort, drop or failed finalizing write cannot erase
            // a received answer, and a failed write is surfaced in the
            // maintenance notes rather than silently swallowed.
            self.turn_answered = true;
            self.state.end_proof = Some(
                "the prompt's RPC response (result, cancellation or application error) ended the turn"
                    .into(),
            );
            if let Err(error) = self.persist() {
                self.notice(format!("end evidence persistence failed: {error}"));
            }
        }
        Ok(response?)
    }

    async fn exchange(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let rpc = self.transport.rpc.clone();
        let prompt = method == "session/prompt";
        let run_deadline = Instant::now() + timeout;
        // Counted at dispatch time: a request that never receives a valid
        // terminal answer — whatever interrupts the exchange — has an
        // unknown native-side effect and blocks the never-dispatched proof.
        self.unanswered += 1;
        let response = rpc.request(
            method,
            params,
            if prompt {
                timeout + CANCEL_GRACE + Duration::from_secs(5)
            } else {
                timeout
            },
        );
        tokio::pin!(response);
        let mut frontend_check = tokio::time::interval(Duration::from_millis(250));
        frontend_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let deadline = self
                .cancel_deadline
                .unwrap_or_else(|| Instant::now() + timeout + Duration::from_secs(1));
            tokio::select! {
                _ = frontend_check.tick(), if !self.questions.is_empty() => {
                    if !self.runtime.has_frontend() { self.cancel(ClaudeTermination::NeedsInput).await?; }
                }
                _ = tokio::time::sleep_until(run_deadline), if prompt && self.cancellation.is_none() => {
                    self.cancel(ClaudeTermination::Timeout).await?;
                }
                result = &mut response => {
                    // A request that completes without a valid terminal
                    // answer — timeout, transport end or a malformed frame —
                    // was sent and its native-side effect is unknown.
                    // A valid terminal answer discharges the request that
                    // was counted unanswered when it was sent; anything
                    // else — timeout, transport end, malformed frame —
                    // leaves the count as it is.
                    if crate::worker::backend::pi::valid_terminal_answer(method, &result) {
                        self.unanswered = self.unanswered.saturating_sub(1);
                    }
                    // Notifications queued before the response belong to it.
                    for _ in 0..self.transport.events.len() {
                        if let Ok(event) = self.transport.events.try_recv() {
                            match event {
                                AcpEvent::Closed(error) => self.notice(format!("After ACP response: {error}")),
                                event => self.event(event).await?,
                            }
                        }
                    }
                    if prompt && matches!(result, Err(RpcError::Timeout { .. })) {
                        self.cancel(ClaudeTermination::Timeout).await?;
                    }
                    return result;
                }
                event = self.transport.events.recv() => self.event(event.ok_or("ACP event stream closed")?).await?,
                control = self.lease.receiver.recv() => {
                    if let Some(control) = control { self.control(control).await?; }
                }
                _ = tokio::time::sleep_until(deadline), if self.cancel_deadline.is_some() => {
                    return Err("Claude Code cancellation grace expired; closing adapter".into());
                }
            }
        }
    }

    async fn event(&mut self, event: AcpEvent) -> Result<(), String> {
        let message = match event {
            AcpEvent::Message { value, .. } => value,
            AcpEvent::Closed(error) => return Err(error),
            // Replies stay off the event channel for this peer.
            AcpEvent::Reply { .. } => return Err("unexpected ACP reply event".into()),
        };
        let record = json!({"prompt": self.in_prompt, "message": message});
        self.task
            .save_received("event", &record)
            .map_err(|error| error.to_string())?;
        let encoded = serde_json::to_vec(&record).map_err(|error| error.to_string())?;
        if self.log_bytes + encoded.len() < MAX_EVENTS {
            self.log
                .write_all(&encoded)
                .and_then(|()| self.log.write_all(b"\n"))
                .map_err(|error| error.to_string())?;
            self.log_bytes += encoded.len() + 1;
        } else if !self.state.events_truncated {
            self.state.events_truncated = true;
            self.persist()?;
        }
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        if let Some(id) = message.get("id") {
            if method != "session/request_permission" {
                return self.transport.rpc.send(&json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unsupported client method"}})).await;
            }
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            if self.questions.len() >= MAX_QUESTIONS {
                return Err("too many pending Claude Code permission requests".into());
            }
            self.next_question += 1;
            let request_id = format!("q{}", self.next_question);
            self.questions.insert(
                request_id.clone(),
                PendingInput {
                    id: id.clone(),
                    options: params
                        .get("options")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                },
            );
            let _ = self.events.send(WorkerEvent::InputRequested {
                address: self.lease.address.clone(),
                question: WorkerQuestion {
                    instance: crate::worker::runtime::mint_question_instance(),
                    request_id,
                    method: method.into(),
                    title: params
                        .pointer("/toolCall/title")
                        .and_then(Value::as_str)
                        .unwrap_or("Claude Code permission request")
                        .into(),
                    details: params,
                },
            });
            if !self.runtime.has_frontend() || self.cancellation.is_some() {
                self.cancel(ClaudeTermination::NeedsInput).await?;
            }
            return Ok(());
        }
        let frame = crate::worker::activity::Frame {
            message: &message,
            stamp: crate::worker::activity::Stamp::Prompt(self.in_prompt),
            binding: None,
        };
        if let Some(delta) = project(&mut self.tools, frame) {
            if let DisplayDelta::Text(text) = &delta {
                self.task
                    .save_received("delivery_chunk", &Value::String(text.clone()))
                    .map_err(|error| error.to_string())?;
                self.delivery.push(
                    message
                        .pointer("/params/update/messageId")
                        .and_then(Value::as_str),
                    text,
                );
            }
            let _ = self
                .events
                .send(WorkerEvent::display(&self.request.task_id, delta));
        }
        Ok(())
    }

    async fn control(&mut self, control: WorkerControl) -> Result<(), String> {
        match control {
            WorkerControl::Cancel { cause } => {
                let _ = self.task.save_stop_request(cause);
                self.cancel(ClaudeTermination::Cancelled).await
            }
            WorkerControl::FrontendGone => {
                if self.questions.is_empty() {
                    Ok(())
                } else {
                    self.cancel(ClaudeTermination::NeedsInput).await
                }
            }
            WorkerControl::Answer { request_id, answer } => {
                let Some(pending) = self.questions.get(&request_id) else {
                    self.notice("Input request is no longer pending".into());
                    return Ok(());
                };
                let Some(result) = permission_answer(&pending.options, &answer) else {
                    self.notice(
                        "Answer does not match the pending permission request or its options"
                            .into(),
                    );
                    return Ok(());
                };
                let pending = self.questions.remove(&request_id).expect("checked request");
                self.transport.rpc.respond(pending.id, result).await?;
                let _ = self.events.send(WorkerEvent::InputResolved {
                    address: self.lease.address.clone(),
                    request_id,
                });
                Ok(())
            }
            WorkerControl::Steer(_) | WorkerControl::FollowUp(_) => {
                self.notice("Claude Code worker does not accept steering or follow-up".into());
                Ok(())
            }
        }
    }

    async fn cancel(&mut self, reason: ClaudeTermination) -> Result<(), String> {
        if self.cancellation.is_none() {
            self.cancellation = Some(reason);
            self.state.phase = ClaudePhase::Cancelling;
            self.persist()?;
        }
        self.cancel_questions().await?;
        if let Some(session_id) = &self.session_id
            && self.cancel_deadline.is_none()
        {
            self.cancel_deadline = Some(Instant::now() + CANCEL_GRACE);
            self.transport
                .rpc
                .notify("session/cancel", json!({"sessionId":session_id}))
                .await?;
        }
        Ok(())
    }

    async fn cancel_questions(&mut self) -> Result<(), String> {
        for (request_id, pending) in self.questions.drain() {
            self.transport
                .rpc
                .respond(pending.id, json!({"outcome":{"outcome":"cancelled"}}))
                .await?;
            let _ = self.events.send(WorkerEvent::InputResolved {
                address: self.lease.address.clone(),
                request_id,
            });
        }
        Ok(())
    }

    fn outcome(&mut self, result: Result<Value, Failure>) -> ClaudeOutcome {
        let delivery = std::mem::take(&mut self.delivery);
        let final_message = (!delivery.last_message.is_empty()).then_some(delivery.last_message);
        let (termination, stop_reason, error, protocol_error, cancelled_before_dispatch) =
            match result {
                Ok(response) => {
                    let stop = response
                        .get("stopReason")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    (
                        stop_termination(stop.as_deref(), self.cancellation),
                        stop,
                        None,
                        None,
                        false,
                    )
                }
                Err(Failure::Setup(error)) => {
                    (ClaudeTermination::Failed, None, Some(error), None, false)
                }
                Err(Failure::CancelledBeforeDispatch) => (
                    ClaudeTermination::Cancelled,
                    None,
                    Some("cancelled before task dispatch".into()),
                    None,
                    true,
                ),
                Err(Failure::Rpc(error)) => (
                    error_termination(&error, self.cancellation),
                    None,
                    Some(error.to_string()),
                    Some(error),
                    false,
                ),
            };
        ClaudeOutcome {
            termination,
            cancellation_requested: self.cancellation,
            stop_reason,
            error,
            protocol_error,
            final_message,
            delivery: delivery.all,
            truncated: delivery.truncated,
            cancelled_before_dispatch,
        }
    }
}

/// The ACP reply to a permission request, or None when the answer does not
/// fit the request.
pub(crate) fn permission_answer(options: &[Value], answer: &WorkerAnswer) -> Option<Value> {
    match answer {
        WorkerAnswer::Selected { option_id }
            if options.iter().any(|option| {
                option.get("optionId").and_then(Value::as_str) == Some(option_id)
            }) =>
        {
            Some(json!({"outcome":{"outcome":"selected","optionId":option_id}}))
        }
        WorkerAnswer::Cancelled => Some(json!({"outcome":{"outcome":"cancelled"}})),
        _ => None,
    }
}

pub(crate) fn stop_termination(
    stop_reason: Option<&str>,
    cancellation: Option<ClaudeTermination>,
) -> ClaudeTermination {
    match (stop_reason, cancellation) {
        (_, Some(ClaudeTermination::NeedsInput)) => ClaudeTermination::NeedsInput,
        (Some("cancelled"), intent) => intent.unwrap_or(ClaudeTermination::Cancelled),
        _ => ClaudeTermination::Returned,
    }
}

pub(crate) fn error_termination(
    error: &RpcError,
    intent: Option<ClaudeTermination>,
) -> ClaudeTermination {
    match error {
        RpcError::Remote { .. } => ClaudeTermination::Failed,
        RpcError::Timeout { .. } => ClaudeTermination::Timeout,
        RpcError::Transport { message }
            if message == "Claude Code cancellation grace expired; closing adapter"
                || message == "cancelled before task dispatch" =>
        {
            intent.unwrap_or(ClaudeTermination::Interrupted)
        }
        RpcError::Transport { .. } => ClaudeTermination::Interrupted,
    }
}

pub(crate) fn make_result(request: &WorkRequest, outcome: &ClaudeOutcome) -> WorkResult {
    let status = if outcome.termination == ClaudeTermination::Failed {
        WorkStatus::Failed
    } else {
        WorkStatus::NeedsReview
    };
    let mut remaining = outcome.error.clone().into_iter().collect::<Vec<_>>();
    if outcome.termination != ClaudeTermination::Returned {
        remaining.push(format!(
            "Claude Code termination: {:?}; inspect the event log and native session before continuing",
            outcome.termination
        ));
    } else if let Some(stop) = outcome
        .stop_reason
        .as_deref()
        .filter(|stop| *stop != "end_turn")
    {
        remaining.push(format!("Claude Code stop reason: {stop}"));
    }
    if outcome.truncated {
        remaining.push("Claude Code delivery was truncated at 1 MiB".into());
    }
    let mut summary = outcome
        .final_message
        .clone()
        .unwrap_or_else(|| outcome.delivery.clone());
    if summary.is_empty() {
        summary = "Claude Code returned no assistant text; inspect the event log".into();
    }
    WorkResult {
        task_id: request.task_id.clone(),
        status,
        summary,
        session_id: request.session.target_id(),
        usage: None,
        changed_files: None,
        tests: None,
        remaining_issues: remaining,
        worktree_path: None,
    }
}

/// The adapter exits before the Claude Code CLI and MCP servers in its group
/// have finished shutting down (the SDK gives the CLI 2 s, then SIGTERM and
/// 5 s later SIGKILL). Wait that long for the group to empty.
const GROUP_EXIT_WAIT: Duration = Duration::from_secs(10);

async fn group_exited(pid: u32) -> Result<(), String> {
    let deadline = Instant::now() + GROUP_EXIT_WAIT;
    loop {
        if !crate::process::is_executing(pid, true).map_err(|error| error.to_string())? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "Claude Code adapter process group {pid} still has processes {}s after the adapter exited",
                GROUP_EXIT_WAIT.as_secs()
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The durable end evidence of one invocation. The positive proof is
/// stamped inline where the prompt's valid terminal response is observed;
/// what this computes afterwards is only the negative shape: the prompt
/// never reached the wire AND every request that did was validly answered.
/// A request — any request — that was sent and never validly answered
/// leaves the invocation unproven: its native-side effect is unknown.
#[allow(clippy::too_many_arguments)]
pub(crate) fn turn_end_proof(
    turn_answered: bool,
    turn_dispatched: bool,
    unanswered: u32,
) -> Option<String> {
    if turn_answered {
        return Some(
            "the prompt's RPC response (result, cancellation or application error) ended the turn"
                .into(),
        );
    }
    if !turn_dispatched && unanswered == 0 {
        return Some(
            "the invocation ended before the prompt was dispatched; no turn exists on the native side"
                .into(),
        );
    }
    None
}

fn append_bounded(target: &mut String, text: &str, truncated: &mut bool) {
    let mut count = text.len().min(MAX_DELIVERY.saturating_sub(target.len()));
    while !text.is_char_boundary(count) {
        count -= 1;
    }
    target.push_str(&text[..count]);
    *truncated |= count < text.len();
}
