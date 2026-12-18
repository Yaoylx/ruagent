use crate::config::workers::PiProfileIdentity;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(crate) enum PiOperation {
    #[default]
    Prompt,
    Inspect,
    Configure {
        config_id: String,
        value: String,
    },
    Command {
        command: String,
    },
    Import {
        external_session_id: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PiSessionBinding {
    pub(crate) identity: PiProfileIdentity,
    pub(crate) external_session_id: String,
    pub(crate) cwd: PathBuf,
    pub(crate) session_file: PathBuf,
    pub(crate) leaf_id: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PiPhase {
    #[default]
    Opening,
    Ready,
    Dispatching,
    Running,
    Cancelling,
    Finalizing,
    Finished,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PiTermination {
    Returned,
    Cancelled,
    Timeout,
    Interrupted,
    NeedsInput,
    Failed,
}

/// Exact internal marker of the pre-dispatch cancel decision — created
/// nowhere else, so matching it at outcome construction is a typed
/// channel, not text scraping.
const PI_CANCELLED_BEFORE_DISPATCH: &str = "cancelled before task dispatch";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PiOutcome {
    /// Cancellation accepted before any prompt was dispatched: the
    /// native side provably never ran a turn. Set only when the exact
    /// internal pre-dispatch marker (produced solely at the dispatch
    /// decision point) reaches the outcome with a cancel intent — never
    /// from free text.
    #[serde(default)]
    pub(crate) cancelled_before_dispatch: bool,
    pub(crate) termination: PiTermination,
    pub(crate) cancellation_requested: Option<PiTermination>,
    pub(crate) stop_reason: Option<String>,
    pub(crate) native_outcome: String,
    pub(crate) native_stop_reason: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) protocol_error: Option<RpcError>,
    #[serde(default)]
    pub(crate) maintenance_errors: Vec<String>,
    pub(crate) delivery: String,
    pub(crate) final_message: Option<String>,
    pub(crate) truncated: bool,
    pub(crate) report_status: String,
    pub(crate) report_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PiControlRecord {
    pub(crate) method: String,
    pub(crate) message: String,
    pub(crate) outcome: String,
    pub(crate) error: Option<String>,
}

/// The display conversion of one Pi frame, shared verbatim by the live
/// dispatch below and the lookback replay of the persisted records: the
/// `session/load` transcript (`replay` stamp) converts nothing, every
/// other stamp converts ungated, server requests never do, and the
/// update conversion — tool-state merge included — runs exactly once
/// per frame. Only `current`-phase text joins the delivery, a rule the
/// live caller keeps at the delivery write, outside this conversion.
pub(crate) fn project(
    tools: &mut crate::worker::activity::ToolCalls,
    frame: crate::worker::activity::Frame<'_>,
) -> Option<crate::worker::activity::DisplayDelta> {
    if frame.stamp == crate::worker::activity::Stamp::Phase("replay") {
        return None;
    }
    if crate::worker::activity::is_server_request(frame.message) {
        return None;
    }
    let update = frame.message.pointer("/params/update")?;
    crate::worker::activity::display_delta(tools, update)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct PiTaskRecord {
    pub(crate) binding: Option<PiSessionBinding>,
    #[serde(default)]
    pub(crate) binding_invalid: bool,
    pub(crate) phase: PiPhase,
    #[serde(default)]
    pub(crate) controls: Vec<PiControlRecord>,
    pub(crate) agent_info: Option<Value>,
    pub(crate) negotiated_capabilities: Option<Value>,
    #[serde(default)]
    pub(crate) verification: PiVerification,
    pub(crate) process: Option<crate::process::ProcessIdentity>,
    /// The invocation's operation runs a turn (`session/prompt` or
    /// `_pi/command` driving the session). False for the control and
    /// import operations. Non-turn operations execute inside Pi proper,
    /// which is not terminated by the adapter exiting — so their records
    /// can never release a checkout on process evidence alone.
    #[serde(default)]
    pub(crate) turn_capable: bool,
    /// No live process is attributed to this run. Set when a run ends with
    /// the adapter closed and no receipt process still running — and also
    /// when nothing ever ran (admission of a fresh state, a spawn failure)
    /// or by `/worker recover`, whose verdict may rest on a prior
    /// confirmation or a reboot rather than any exit observation. It never
    /// covers descendant processes the receipt never recorded.
    pub(crate) cleanup_confirmed: bool,
    pub(crate) external_advancement: Option<bool>,
    pub(crate) outcome: Option<PiOutcome>,
    /// Why this invocation's native business operation is KNOWN to be
    /// over — written inside the run at the business boundary itself:
    /// the turn-running request's RPC response arrived (result,
    /// cancellation or application-level error alike), a non-prompt
    /// operation completed, or the invocation provably never dispatched
    /// a turn. Absent exactly when the end is unproven: a timeout or
    /// transport end of the turn-running request. Never copied by
    /// `next_run`; checkout dispatch release reads this, nothing else.
    #[serde(default)]
    pub(crate) end_proof: Option<String>,
    pub(crate) event_log: Option<PathBuf>,
    pub(crate) events_truncated: bool,
    pub(crate) before: Option<crate::worker::observation::GitObservation>,
    pub(crate) after: Option<crate::worker::observation::GitObservation>,
    pub(crate) control_result: Option<Value>,
    pub(crate) ownership_path: Option<PathBuf>,
    pub(crate) ownership_token: Option<String>,
    pub(crate) ownership_receipt: Option<crate::process::OwnershipReceipt>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PiVerification {
    pub(crate) report_source: String,
    pub(crate) tool_evidence: String,
    pub(crate) independent_checks: Vec<String>,
}
impl Default for PiVerification {
    fn default() -> Self {
        Self {
            report_source: "worker_statement".into(),
            tool_evidence: "native_tool_events_in_event_log".into(),
            independent_checks: Vec::new(),
        }
    }
}

impl PiTaskRecord {
    pub(crate) fn next_run(&self) -> Self {
        Self {
            binding: self.binding.clone(),
            // Admission may fail before run() starts. No new process exists yet;
            // preserve the source's cleanup proof until spawning the adapter.
            cleanup_confirmed: self.cleanup_confirmed,
            ..Self::default()
        }
    }
}

use crate::config::workers::{AdapterBuild, WorkerProfile};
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
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::Write;
use std::time::Duration;
use tokio::time::Instant;

/// The fixed configuration note when a persisted Pi session/profile
/// binding does not match the invocation — written verbatim into
/// `last_error`. Exported so the remote row projection can recognize
/// exactly this user-facing reason.
pub(crate) const PI_BINDING_MISMATCH_NOTE: &str =
    "Pi session/profile binding does not match this invocation; no replacement session was created";

const MAX_DELIVERY: usize = 1024 * 1024;
const MAX_EVENTS: usize = 8 * 1024 * 1024;

struct PendingInput {
    id: Value,
    method: String,
    options: Vec<Value>,
}
struct Execution<'a> {
    request: &'a WorkRequest,
    task: &'a mut WorkTaskGuard,
    state: PiTaskRecord,
    transport: AcpTransport,
    runtime: WorkerRuntime,
    lease: &'a mut WorkerLease,
    events: WorkerEventSender,
    questions: HashMap<String, PendingInput>,
    next_question: usize,
    control_tasks: tokio::task::JoinSet<(usize, Result<Value, RpcError>)>,
    controls_settled: bool,
    log: File,
    log_bytes: usize,
    replay: bool,
    delivery: String,
    truncated: bool,
    cancellation: Option<PiTermination>,
    cancel_deadline: Option<Instant>,
    grace: Duration,
    tools: ToolCalls,
    /// Set exactly once, when the business request (`session/prompt` or
    /// `_pi/command`, the only requests that can run a native turn) is
    /// handed to the wire. Before it is set, no turn of this invocation
    /// can exist on the native side, whatever happens later.
    turn_dispatched: bool,
    /// Requests that reached the wire without ever receiving a valid
    /// terminal response. Any non-zero count blocks the negative proof:
    /// what the adapter did with them is unknown. Never decremented — a
    /// request gets exactly one response.
    unanswered: u32,
}

pub(crate) async fn run(
    request: &WorkRequest,
    profile: &WorkerProfile,
    store: &crate::worker::task::WorkTaskStore,
    task: &mut WorkTaskGuard,
    runtime: WorkerRuntime,
    lease: &mut WorkerLease,
    events: WorkerEventSender,
    timeout: Duration,
) -> Result<WorkResult, WorkAgentError> {
    let WorkerProfile::Pi {
        build_manifest,
        pi_command,
        env,
        cancel_grace_secs,
    } = profile
    else {
        return Err(WorkAgentError::Configuration(
            "expected Pi worker profile".into(),
        ));
    };
    if request.checkout_mode != crate::worker::CheckoutMode::CurrentDirectory {
        return Err(WorkAgentError::Configuration(
            "Pi works only in the project directory".into(),
        ));
    }
    let mut prepared = match task.backend() {
        Some(crate::worker::task::BackendState::Pi(state)) => state.as_ref().clone(),
        _ => Default::default(),
    };
    prepared.cleanup_confirmed = true;
    task.set_backend(crate::worker::task::BackendState::Pi(Box::new(
        prepared.clone(),
    )))
    .map_err(|error| WorkAgentError::Configuration(error.to_string()))?;
    let build = AdapterBuild::load(build_manifest).map_err(WorkAgentError::Configuration)?;
    let mut environment = env.clone();
    environment.insert(
        "PI_ACP_PI_COMMAND".into(),
        pi_command.to_string_lossy().into_owned(),
    );
    let agent_dir = resolve_data_dir(&environment, "PI_CODING_AGENT_DIR", || {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|path| path.join(".pi/agent"))
    })
    .map_err(WorkAgentError::Configuration)?;
    let adapter_data_dir = resolve_data_dir(&environment, "PI_ACP_DATA_DIR", || {
        Some(store.home().join("pi-acp"))
    })
    .map_err(WorkAgentError::Configuration)?;
    environment.insert(
        "PI_CODING_AGENT_DIR".into(),
        agent_dir.to_string_lossy().into_owned(),
    );
    environment.insert(
        "PI_ACP_DATA_DIR".into(),
        adapter_data_dir.to_string_lossy().into_owned(),
    );
    let version = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::process::Command::new(pi_command)
            .arg("--version")
            .envs(&environment)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| WorkAgentError::Configuration("Pi version check timed out".into()))?
    .map_err(|error| {
        WorkAgentError::Configuration(format!("cannot inspect Pi version: {error}"))
    })?;
    let pi_version = String::from_utf8_lossy(&version.stdout).trim().to_owned();
    if !version.status.success() || pi_version != build.upstream.pi_version {
        return Err(WorkAgentError::Configuration(format!(
            "Pi version mismatch: adapter validated with {}, observed {}; select a compatible installed Pi or update the adapter build",
            build.upstream.pi_version, pi_version
        )));
    }
    let identity = PiProfileIdentity {
        profile_id: request
            .worker_profile
            .clone()
            .ok_or_else(|| WorkAgentError::Configuration("Pi profile is missing".into()))?,
        build_id: build.build_id,
        pi_command: pi_command.clone(),
        agent_dir,
        adapter_data_dir,
        pi_version,
    };
    let mut state = match task.backend() {
        Some(crate::worker::task::BackendState::Pi(state)) => state.as_ref().clone(),
        _ => Default::default(),
    };
    state.turn_capable = matches!(
        request.pi_operation,
        PiOperation::Prompt | PiOperation::Command { .. }
    );
    if let PiOperation::Import {
        external_session_id,
    } = &request.pi_operation
    {
        store
            .ensure_unique_pi_import(task.task_id(), &identity, external_session_id)
            .map_err(|error| WorkAgentError::Configuration(error.to_string()))?;
    }
    if let Some(binding) = &state.binding {
        if binding.identity != identity
            || binding.cwd != request.cwd
            || !matches!(request.session, WorkerSession::Resume { .. })
        {
            return Err(WorkAgentError::Configuration(
                PI_BINDING_MISMATCH_NOTE.into(),
            ));
        }
    } else if !matches!(request.session, WorkerSession::New { .. }) {
        return Err(WorkAgentError::Configuration(
            "resume has no Pi session binding".into(),
        ));
    }
    state.event_log = Some(task.event_log_path(crate::worker::Backend::Pi));
    state.before = Some(crate::worker::observation::GitObservation::capture(&request.cwd).await);
    let log = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(task.event_log_path(crate::worker::Backend::Pi))
        .map_err(|error| {
            WorkAgentError::Configuration(format!("cannot create Pi event log: {error}"))
        })?;
    let ownership_path = task.ownership_path();
    let ownership_token = uuid::Uuid::new_v4().to_string();
    state.ownership_path = Some(ownership_path.clone());
    state.ownership_token = Some(ownership_token.clone());
    environment.insert(
        "PI_ACP_RUNTIME_FILE".into(),
        ownership_path.to_string_lossy().into_owned(),
    );
    environment.insert("PI_ACP_OWNER_TOKEN".into(), ownership_token);
    state.cleanup_confirmed = false;
    task.set_backend(crate::worker::task::BackendState::Pi(Box::new(
        state.clone(),
    )))
    .map_err(|error| WorkAgentError::Protocol(error.to_string()))?;
    let transport =
        match AcpTransport::spawn(&build.command, &build.args, &request.cwd, &environment) {
            Ok(transport) => transport,
            Err(error) => {
                state.cleanup_confirmed = true;
                task.set_backend(crate::worker::task::BackendState::Pi(Box::new(
                    state.clone(),
                )))
                .map_err(|error| WorkAgentError::Protocol(error.to_string()))?;
                return Err(WorkAgentError::Launch(error));
            }
        };
    // Automatic release of the checkout depends on this identity, so it is
    // written before any work is dispatched and a missing one stops here.
    let spawned = match transport.pid() {
        Some(pid) => match crate::process::query_process_start(pid) {
            Ok(Some(start_token)) => Ok(crate::process::ProcessIdentity { pid, start_token }),
            Ok(None) => Err(format!(
                "Pi adapter process {pid} exited before its start time was read"
            )),
            Err(error) => Err(format!(
                "cannot read Pi adapter process {pid} start time: {error}"
            )),
        },
        None => Err("Pi adapter has no process id after spawn".to_owned()),
    }
    .and_then(|process| {
        state.process = Some(process);
        task.set_backend(crate::worker::task::BackendState::Pi(Box::new(
            state.clone(),
        )))
        .map_err(|error| format!("cannot persist Pi adapter identity: {error}"))
    });
    let mut transport = transport;
    if let Err(error) = spawned {
        return Err(WorkAgentError::Launch(
            match transport.close(Duration::from_secs(5)).await {
                Ok(()) => error,
                Err(close) => format!("{error}; adapter close was not confirmed: {close}"),
            },
        ));
    }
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
        control_tasks: tokio::task::JoinSet::new(),
        controls_settled: false,
        log,
        log_bytes: 0,
        replay: false,
        delivery: String::new(),
        truncated: false,
        cancellation: None,
        cancel_deadline: None,
        grace: Duration::from_secs(*cancel_grace_secs),
        tools: ToolCalls::default(),
        turn_dispatched: false,
        unanswered: 0,
    };
    let result = execution.perform(identity, timeout).await;
    // Answer evidence was already stamped and persisted inline when the
    // response frame arrived — before any drain, close or report step
    // could fail or the invocation could be dropped. What remains is the
    // negative shape: nothing turn-capable was ever dispatched AND every
    // request that reached the wire got its response. A request that was
    // sent and never validly answered — no matter whether it can start a
    // turn — keeps the invocation unproven: its effects on the native
    // side are unknown.
    if execution.state.end_proof.is_none()
        && !execution.turn_dispatched
        && execution.unanswered == 0
    {
        execution.state.end_proof = Some(
            "the invocation ended before any turn-running request was dispatched; no turn exists on the native side"
                .into(),
        );
    }
    if execution.state.end_proof.is_some()
        && let Err(error) = execution.persist()
    {
        execution.notice(format!("end evidence persistence failed: {error}"));
    }
    execution.lease.close_controls();
    if let Err(error) = execution.settle_controls().await {
        execution.notice(format!("Control finalization: {error}"));
    }
    execution.state.phase = PiPhase::Finalizing;
    let finalizing_error = execution.persist().err();
    execution.control_tasks.abort_all();
    for control in &mut execution.state.controls {
        if control.outcome == "pending" {
            control.outcome = "unknown".into();
            control.error = Some("Invocation ended before this native control was acknowledged; do not replay automatically".into());
        }
    }
    let _ = execution.cancel_questions().await;
    let cleanup = execution
        .transport
        .close(Duration::from_secs(5))
        .await
        .and_then(|_| {
            let receipt = crate::process::confirm_cleanup(
                execution
                    .state
                    .ownership_path
                    .as_deref()
                    .expect("ownership path"),
                execution
                    .state
                    .ownership_token
                    .as_deref()
                    .expect("ownership token"),
                execution.state.process.as_ref().map(|process| process.pid),
            )
            .map_err(|error| error.to_string())?;
            execution.state.ownership_receipt = Some(receipt);
            Ok(())
        });
    execution.state.cleanup_confirmed = cleanup.is_ok();
    execution.state.after =
        Some(crate::worker::observation::GitObservation::capture(&request.cwd).await);
    let mut outcome = match result {
        Ok(response) => {
            execution
                .task
                .save_received("native_result", &response)
                .map_err(|error| crate::worker::WorkAgentError::Protocol(error.to_string()))?;
            let metadata = response.pointer("/_meta/piAcp");
            if let Some(text) = metadata.and_then(|meta| meta.get("finalText")) {
                execution
                    .task
                    .save_received("final_message", text)
                    .map_err(|error| crate::worker::WorkAgentError::Protocol(error.to_string()))?;
            }
            let mut final_message = metadata
                .and_then(|meta| meta.get("finalText"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Some(text) = &mut final_message
                && text.len() > MAX_DELIVERY
            {
                let mut end = MAX_DELIVERY;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
                execution.truncated = true;
            }
            execution.truncated |= metadata
                .and_then(|meta| meta.get("finalTextTruncated"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let stop = response
                .get("stopReason")
                .and_then(Value::as_str)
                .map(str::to_owned);
            PiOutcome {
                cancelled_before_dispatch: false,
                termination: if matches!(execution.cancellation, Some(PiTermination::NeedsInput)) {
                    PiTermination::NeedsInput
                } else if stop.as_deref() == Some("cancelled") {
                    execution
                        .cancellation
                        .clone()
                        .unwrap_or(PiTermination::Cancelled)
                } else {
                    PiTermination::Returned
                },
                cancellation_requested: execution.cancellation.clone(),
                stop_reason: stop,
                native_outcome: metadata
                    .and_then(|meta| meta.get("outcome"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .into(),
                native_stop_reason: metadata
                    .and_then(|meta| meta.get("nativeStopReason"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                error: None,
                protocol_error: None,
                maintenance_errors: metadata
                    .and_then(|meta| meta.get("maintenanceErrors"))
                    .and_then(Value::as_array)
                    .map(|errors| {
                        errors
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default(),
                delivery: execution.delivery.clone(),
                final_message,
                truncated: execution.truncated,
                report_status: "absent".into(),
                report_error: None,
            }
        }
        Err(error) => {
            let native_outcome = match &error {
                RpcError::Remote { data, .. } => data
                    .pointer("/piAcp/outcome")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
                _ => "unknown",
            }
            .to_owned();
            let termination =
                error_termination(&error, &native_outcome, execution.cancellation.as_ref());
            let cancelled_before_dispatch = matches!(
                &error,
                RpcError::Transport { message } if message == PI_CANCELLED_BEFORE_DISPATCH
            ) && execution.cancellation.is_some();
            PiOutcome {
                cancelled_before_dispatch,
                termination,
                cancellation_requested: execution.cancellation.clone(),
                stop_reason: None,
                native_outcome,
                native_stop_reason: None,
                error: Some(error.to_string()),
                protocol_error: Some(error),
                maintenance_errors: Vec::new(),
                delivery: execution.delivery.clone(),
                final_message: None,
                truncated: execution.truncated,
                report_status: "absent".into(),
                report_error: None,
            }
        }
    };
    if let Some(error) = finalizing_error {
        outcome.error = Some(format!("could not persist finalizing phase: {error}"));
    }
    if let Err(error) = cleanup {
        outcome.error = Some(format!(
            "{}; {error}",
            outcome.error.as_deref().unwrap_or("execution ended")
        ));
    }
    let mut result = make_result(request, &mut outcome);
    if let Some(control) = &execution.state.control_result {
        if outcome.error.is_none() {
            result.status = WorkStatus::Completed;
            result.summary = serde_json::to_string_pretty(control).unwrap_or_default();
            outcome.native_outcome = "control_completed".into();
        }
    }
    for control in &execution.state.controls {
        if control.outcome != "accepted" {
            if matches!(result.status, WorkStatus::Completed) {
                result.status = WorkStatus::NeedsReview;
            }
            result.remaining_issues.push(format!(
                "{} control {}: {}",
                control.method,
                control.outcome,
                control
                    .error
                    .as_deref()
                    .unwrap_or("inspect the saved control message before continuing")
            ));
        }
    }
    execution.state.outcome = Some(outcome);
    execution.state.phase = PiPhase::Finished;
    execution
        .log
        .sync_all()
        .map_err(|error| WorkAgentError::Protocol(format!("cannot sync Pi event log: {error}")))?;
    execution.persist().map_err(WorkAgentError::Protocol)?;
    Ok(result)
}

fn resolve_data_dir(
    env: &BTreeMap<String, String>,
    key: &str,
    fallback: impl FnOnce() -> Option<PathBuf>,
) -> Result<PathBuf, String> {
    let path = env
        .get(key)
        .map(PathBuf::from)
        .or_else(|| std::env::var_os(key).map(PathBuf::from))
        .or_else(fallback)
        .ok_or_else(|| format!("{key} is not configured"))?;
    if !path.is_absolute() {
        return Err(format!("{key} must be absolute"));
    }
    fs::create_dir_all(&path).map_err(|error| error.to_string())?;
    fs::canonicalize(path).map_err(|error| error.to_string())
}

impl Execution<'_> {
    fn verify_native_identity(&mut self, state: &Value, expected: &str) -> Result<(), RpcError> {
        if state.pointer("/state/sessionId").and_then(Value::as_str) != Some(expected) {
            self.state.binding_invalid = true;
            self.persist()?;
            return Err("Pi changed its native session identity during the operation; explicitly import the new session rather than resuming this binding".into());
        }
        Ok(())
    }

    fn persist(&mut self) -> Result<(), String> {
        self.task
            .set_backend(crate::worker::task::BackendState::Pi(Box::new(
                self.state.clone(),
            )))
            .map_err(|error| error.to_string())
    }
    fn control_notice(&self, text: String) {
        let text = bounded_diagnostic(text);
        let _ = self.events.send(WorkerEvent::ControlResult {
            task_id: self.request.task_id.clone(),
            text,
        });
    }

    fn notice(&self, text: String) {
        let _ = self.events.send(WorkerEvent::Activity {
            task_id: self.request.task_id.clone(),
            text,
        });
    }

    async fn perform(
        &mut self,
        identity: PiProfileIdentity,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        self.persist()?;
        let init = self
            .exchange(
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{"_meta":{"piAcp":{"version":1}}}}),
                Duration::from_secs(30),
            )
            .await?;
        self.state.agent_info = init.get("agentInfo").cloned();
        self.state.negotiated_capabilities = init.get("agentCapabilities").cloned();
        self.persist()?;
        if init
            .pointer("/agentCapabilities/_meta/piAcp/version")
            .and_then(Value::as_u64)
            != Some(1)
        {
            return Err("adapter did not negotiate Pi native bridge version 1".into());
        }
        if init
            .pointer("/agentCapabilities/_meta/piAcp/processOwnership")
            .and_then(Value::as_bool)
            != Some(true)
        {
            return Err(
                "adapter lacks native process ownership support; rebuild the pinned adapter".into(),
            );
        }
        let configuration;
        let external_id = if let Some(binding) = &self.state.binding {
            let id = binding.external_session_id.clone();
            self.replay = true;
            configuration = self
                .exchange(
                    "session/load",
                    json!({"sessionId":id,"cwd":self.request.cwd,"mcpServers":[]}),
                    Duration::from_secs(30),
                )
                .await?;
            self.replay = false;
            id
        } else if let PiOperation::Import {
            external_session_id,
        } = &self.request.pi_operation
        {
            let id = external_session_id.clone();
            self.replay = true;
            configuration = self
                .exchange(
                    "session/load",
                    json!({"sessionId":id,"cwd":self.request.cwd,"mcpServers":[]}),
                    Duration::from_secs(30),
                )
                .await?;
            self.replay = false;
            id
        } else {
            let opened = self
                .exchange(
                    "session/new",
                    json!({"cwd":self.request.cwd,"mcpServers":[]}),
                    Duration::from_secs(30),
                )
                .await?;
            configuration = opened.clone();
            opened
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or("adapter returned no external session ID")?
                .to_owned()
        };
        let native = self
            .exchange(
                "_pi/state",
                json!({"sessionId":external_id}),
                Duration::from_secs(15),
            )
            .await?;
        self.verify_native_identity(&native, &external_id)?;
        let session_file = native
            .pointer("/state/sessionFile")
            .and_then(Value::as_str)
            .ok_or("Pi returned no native session file")?;
        let leaf_id = native
            .get("leafId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        self.state.external_advancement = self
            .state
            .binding
            .as_ref()
            .map(|binding| binding.leaf_id != leaf_id);
        self.state.binding = Some(PiSessionBinding {
            identity,
            external_session_id: external_id.clone(),
            cwd: self.request.cwd.clone(),
            session_file: session_file.into(),
            leaf_id,
        });
        self.state.phase = PiPhase::Ready;
        self.persist()?;
        let _ = self.events.send(WorkerEvent::Started {
            task_id: self.request.task_id.clone(),
            session_id: external_id.clone(),
        });
        if self.cancellation.is_some() {
            return Err(PI_CANCELLED_BEFORE_DISPATCH.into());
        }
        if !matches!(self.request.pi_operation, PiOperation::Prompt) {
            let operation = self.request.pi_operation.clone();
            self.state.phase = PiPhase::Dispatching;
            self.persist()?;
            let result = match operation {
                PiOperation::Inspect | PiOperation::Import { .. } => {
                    let commands = self
                        .business_exchange(
                            "_pi/commands",
                            json!({"sessionId":external_id}),
                            Duration::from_secs(15),
                            false,
                        )
                        .await?;
                    json!({"state":native,"commands":commands,"configuration":configuration,"agentInfo":self.state.agent_info,"capabilities":self.state.negotiated_capabilities})
                }
                PiOperation::Configure { config_id, value } => {
                    self.business_exchange(
                        "session/set_config_option",
                        json!({"sessionId":external_id,"configId":config_id,"value":value}),
                        Duration::from_secs(30),
                        false,
                    )
                    .await?
                }
                PiOperation::Command { command } => {
                    let result = self
                        .business_exchange(
                            "_pi/command",
                            json!({"sessionId":external_id,"command":command}),
                            timeout,
                            true,
                        )
                        .await?;
                    self.cancel_deadline = None;
                    if let Ok(current) = self
                        .exchange(
                            "_pi/state",
                            json!({"sessionId":external_id}),
                            Duration::from_secs(15),
                        )
                        .await
                    {
                        self.verify_native_identity(&current, &external_id)?;
                        if let Some(binding) = &mut self.state.binding {
                            binding.leaf_id = current
                                .get("leafId")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                        }
                    }
                    return Ok(result);
                }
                PiOperation::Prompt => unreachable!(),
            };
            let current = self
                .exchange(
                    "_pi/state",
                    json!({"sessionId":external_id}),
                    Duration::from_secs(15),
                )
                .await?;
            self.verify_native_identity(&current, &external_id)?;
            if let Some(binding) = &mut self.state.binding {
                binding.leaf_id = current
                    .get("leafId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            self.state.control_result = Some(result);
            return Ok(Value::Null);
        }
        self.state.phase = PiPhase::Dispatching;
        self.persist()?;
        if let Some(hash) = &self.request.rules_hash {
            self.task
                .save_delivered_rules_hash(hash)
                .map_err(|error| error.to_string())?;
        }
        let _ = self.events.send(WorkerEvent::Prompt {
            task_id: self.request.task_id.clone(),
            prompt: self.request.prompt.clone(),
        });
        let response = self.business_exchange("session/prompt", json!({"sessionId":external_id,"prompt":[{"type":"text","text":self.request.prompt}]}), timeout, true).await;
        self.cancel_deadline = None;
        self.lease.close_controls();
        if let Err(error) = self.settle_controls().await {
            self.notice(format!("Control finalization: {error}"));
        }
        if response.is_ok() {
            if let Ok(native) = self
                .exchange(
                    "_pi/state",
                    json!({"sessionId":external_id}),
                    Duration::from_secs(5),
                )
                .await
            {
                self.verify_native_identity(&native, &external_id)?;
                if let Some(binding) = &mut self.state.binding {
                    binding.leaf_id = native
                        .get("leafId")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
            }
        }
        response
    }

    fn record_control_result(
        &mut self,
        index: usize,
        result: Result<Value, RpcError>,
    ) -> Result<(), String> {
        let control = self
            .state
            .controls
            .get_mut(index)
            .ok_or("native control record is missing")?;
        match result {
            Ok(_) => control.outcome = "accepted".into(),
            Err(error) => {
                control.outcome = if matches!(error, RpcError::Remote { code: -32602, .. }) {
                    "rejected"
                } else {
                    "unknown"
                }
                .into();
                control.error = Some(bounded_diagnostic(error.to_string()));
            }
        }
        let notice = format!(
            "{}: {}{}",
            control.method,
            control.outcome,
            control
                .error
                .as_deref()
                .map(|error| format!(" · {error}"))
                .unwrap_or_default()
        );
        self.persist()?;
        self.control_notice(notice);
        Ok(())
    }

    async fn settle_controls(&mut self) -> Result<(), String> {
        if self.controls_settled {
            return Ok(());
        }
        self.controls_settled = true;
        // Capture inputs admitted before the runtime closed; do not send them
        // into a process whose main invocation has already finished.
        while let Ok(control) = self.lease.receiver.try_recv() {
            let method = match &control {
                WorkerControl::Steer(_) => "_pi/steer",
                _ => "_pi/follow_up",
            };
            match control {
                WorkerControl::Steer(message) | WorkerControl::FollowUp(message) => {
                    self.control_notice(format!("Late {method} input was not sent; the full text is saved in the task record"));
                    self.state.controls.push(PiControlRecord {
                        method: method.into(),
                        message,
                        outcome: "not_sent".into(),
                        error: Some("The invocation finished before dispatch".into()),
                    });
                }
                WorkerControl::Cancel { cause } => {
                    let _ = self.task.save_stop_request(cause);
                    if self.cancellation.is_none() {
                        self.cancellation = Some(PiTermination::Cancelled);
                    }
                }
                _ => self.control_notice("Input request is no longer pending".into()),
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.control_tasks.is_empty() {
            tokio::select! {
                joined = self.control_tasks.join_next() => {
                    if let Some(Ok((index,result))) = joined { self.record_control_result(index,result)?; }
                }
                event = self.transport.events.recv() => {
                    match event { Some(AcpEvent::Closed(_)) | None => break, Some(event) => self.event(event).await? }
                }
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }
        if let Some(binding) = &self.state.binding {
            if self
                .state
                .controls
                .iter()
                .any(|control| control.outcome == "accepted")
            {
                let id = binding.external_session_id.clone();
                let state = self
                    .exchange("_pi/state", json!({"sessionId":id}), Duration::from_secs(5))
                    .await;
                let drained = state
                    .as_ref()
                    .ok()
                    .and_then(|state| state.pointer("/state/pendingMessageCount"))
                    .and_then(Value::as_u64)
                    == Some(0);
                if !drained {
                    for control in &mut self.state.controls {
                        if control.outcome == "accepted" {
                            control.outcome = "delivery_unconfirmed".into();
                            control.error = Some("Native queue delivery could not be confirmed; inspect the saved control text and continue explicitly".into());
                        }
                    }
                }
            }
        }
        self.persist()
    }

    /// The exchange of the invocation's business request. Its answer —
    /// ANY response frame, error included — is the end of the operation
    /// and is recorded exactly here, never re-derived later. `turn_capable`
    /// marks the only requests that can run a native turn; handing one to
    /// the wire ends the provable no-turn-exists state, whatever happens
    /// to the write afterwards (a write failure can leave partial bytes).
    async fn business_exchange(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
        turn_capable: bool,
    ) -> Result<Value, RpcError> {
        if turn_capable {
            self.turn_dispatched = true;
        }
        let result = self.exchange(method, params, timeout).await;
        if valid_terminal_answer(method, &result) {
            // The evidence is stamped and persisted immediately, inside
            // the observation: an abort, a dropped invocation or a failed
            // finalizing write afterwards can no longer erase that the
            // answer was received. A failed write here is surfaced in the
            // maintenance notes, never silently swallowed.
            let proof = if turn_capable {
                "the prompt's RPC response (result, cancellation or application error) ended the turn"
            } else {
                "the non-prompt operation completed with its RPC response"
            };
            self.state.end_proof = Some(proof.into());
            if let Err(error) = self.persist() {
                self.notice(format!("end evidence persistence failed: {error}"));
            }
        }
        result
    }

    async fn exchange(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let rpc = self.transport.rpc.clone();
        let prompt = matches!(method, "session/prompt" | "_pi/command");
        let run_deadline = Instant::now() + timeout;
        // Counted at dispatch time: a request that never receives a valid
        // terminal answer — whatever interrupts the exchange — has an
        // unknown native-side effect and blocks the never-dispatched proof.
        self.unanswered += 1;
        let response = rpc.request(
            method,
            params,
            if prompt {
                timeout + self.grace + Duration::from_secs(5)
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
                    if !self.runtime.has_frontend() { self.cancel(PiTermination::NeedsInput).await?; }
                }
                _ = tokio::time::sleep_until(run_deadline), if prompt && self.cancellation.is_none() => {
                    self.cancel(PiTermination::Timeout).await?;
                }
                result = &mut response => {
                    // A valid terminal answer discharges the request that
                    // was counted unanswered at dispatch; anything else —
                    // timeout, transport end or a malformed frame — leaves
                    // the native-side effect unknown.
                    if valid_terminal_answer(method, &result) {
                        self.unanswered = self.unanswered.saturating_sub(1);
                    }
                    // All preceding wire events were queued before the response.
                    // Drain only the current snapshot: later notifications must not
                    // keep a finished request in an unbounded drain loop.
                    for _ in 0..self.transport.events.len() {
                        if let Ok(event) = self.transport.events.try_recv() {
                            match event {
                                AcpEvent::Closed(error) => self.notice(format!("After ACP response: {error}")),
                                event => self.event(event).await?,
                            }
                        }
                    }
                    if prompt && matches!(result, Err(RpcError::Timeout { .. })) {
                        self.cancel(PiTermination::Timeout).await?;
                    }
                    return result;
                }
                event = self.transport.events.recv() => self.event(event.ok_or("ACP event stream closed")?).await?,
                control = self.lease.receiver.recv() => {
                    if let Some(control) = control { self.control(control).await?; }
                }
                result = self.control_tasks.join_next(), if !self.control_tasks.is_empty() => {
                    if let Some(Ok((index, result))) = result { self.record_control_result(index, result)?; }
                }
                _ = tokio::time::sleep_until(deadline), if self.cancel_deadline.is_some() => {
                    return Err("Pi cancellation grace expired; closing adapter".into());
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
        let phase = if self.replay {
            "replay"
        } else if !matches!(
            self.state.phase,
            PiPhase::Dispatching | PiPhase::Running | PiPhase::Cancelling
        ) {
            "startup"
        } else if message
            .pointer("/params/update/_meta/piAcp/control")
            .is_some()
        {
            "control"
        } else {
            "current"
        };
        self.task
            .save_received("event", &json!({"phase":phase,"message":message}))
            .map_err(|error| error.to_string())?;
        let encoded = serde_json::to_vec(&json!({"phase":phase,"message":message}))
            .map_err(|error| error.to_string())?;
        if self.log_bytes + encoded.len() < MAX_EVENTS {
            self.log
                .write_all(&encoded)
                .and_then(|_| self.log.write_all(b"\n"))
                .map_err(|error| error.to_string())?;
            self.log_bytes += encoded.len() + 1;
        } else {
            self.state.events_truncated = true;
        }
        if self.state.phase == PiPhase::Dispatching
            && message
                .pointer("/params/update/_meta/piAcp/running")
                .and_then(Value::as_bool)
                == Some(true)
        {
            self.state.phase = PiPhase::Running;
            self.persist()?;
        }
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        if let Some(id) = message.get("id") {
            if !matches!(method, "session/request_permission" | "_pi/input") {
                return self.transport.rpc.send(&json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unsupported client method"}})).await;
            }
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            if self.questions.len() >= 32 {
                return Err("too many pending Pi input requests".into());
            }
            self.next_question += 1;
            let request_id = format!("q{}", self.next_question);
            self.questions.insert(
                request_id.clone(),
                PendingInput {
                    id: id.clone(),
                    method: method.into(),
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
                        .get("title")
                        .or_else(|| params.pointer("/toolCall/title"))
                        .and_then(Value::as_str)
                        .unwrap_or("Pi needs input")
                        .into(),
                    details: params,
                },
            });
            if !self.runtime.has_frontend() || self.cancellation.is_some() {
                self.cancel(PiTermination::NeedsInput).await?;
            }
            return Ok(());
        }
        if let Some(queue) = message.pointer("/params/update/_meta/piAcp/queue")
            && !self.replay
            && message
                .pointer("/params/update/sessionUpdate")
                .and_then(Value::as_str)
                == Some("session_info_update")
        {
            self.notice(format!("Native Pi queue · {queue}"));
        }
        let frame = crate::worker::activity::Frame {
            message: &message,
            stamp: crate::worker::activity::Stamp::Phase(phase),
            binding: None,
        };
        if let Some(delta) = project(&mut self.tools, frame) {
            if let DisplayDelta::Text(text) = &delta {
                if phase == "current" {
                    self.task
                        .save_received("delivery_chunk", &Value::String(text.clone()))
                        .map_err(|error| error.to_string())?;
                    append_bounded(&mut self.delivery, text, &mut self.truncated);
                }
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
                self.cancel(PiTermination::Cancelled).await
            }
            WorkerControl::FrontendGone => {
                if self.questions.is_empty() {
                    Ok(())
                } else {
                    self.cancel(PiTermination::NeedsInput).await
                }
            }
            WorkerControl::Answer { request_id, answer } => {
                let Some(pending) = self.questions.get(&request_id) else {
                    self.control_notice("Input request is no longer pending".into());
                    return Ok(());
                };
                let result = match (&answer, pending.method.as_str()) {
                    (WorkerAnswer::Selected { option_id }, "session/request_permission")
                        if pending.options.iter().any(|option| {
                            option.get("optionId").and_then(Value::as_str) == Some(option_id)
                        }) =>
                    {
                        json!({"outcome":{"outcome":"selected","optionId":option_id}})
                    }
                    (WorkerAnswer::Text { value }, "_pi/input") if value.len() <= MAX_DELIVERY => {
                        json!({"value":value})
                    }
                    (WorkerAnswer::Cancelled, "session/request_permission") => {
                        json!({"outcome":{"outcome":"cancelled"}})
                    }
                    (WorkerAnswer::Cancelled, _) => json!({"cancelled":true}),
                    _ => {
                        self.control_notice(
                            "Answer does not match the pending input or its options".into(),
                        );
                        return Ok(());
                    }
                };
                let pending = self.questions.remove(&request_id).expect("checked request");
                self.transport.rpc.respond(pending.id, result).await?;
                let _ = self.events.send(WorkerEvent::InputResolved {
                    address: self.lease.address.clone(),
                    request_id,
                });
                Ok(())
            }
            control => {
                let (method, message) = match control {
                    WorkerControl::Steer(message) => ("_pi/steer", message),
                    WorkerControl::FollowUp(message) => ("_pi/follow_up", message),
                    _ => unreachable!(),
                };
                if self.state.controls.len() >= 128
                    || self
                        .state
                        .controls
                        .iter()
                        .map(|control| control.message.len())
                        .sum::<usize>()
                        + message.len()
                        > MAX_DELIVERY
                {
                    self.control_notice(
                        "Native control history reached its limit; this input was not sent".into(),
                    );
                    return Ok(());
                }
                let reason = if self.control_tasks.len() >= 32 {
                    Some("Too many pending Pi controls")
                } else if self.state.binding.is_none() {
                    Some("Pi session is still opening")
                } else {
                    None
                };
                let index = self.state.controls.len();
                self.state.controls.push(PiControlRecord {
                    method: method.into(),
                    message: message.clone(),
                    outcome: if reason.is_some() {
                        "not_sent"
                    } else {
                        "pending"
                    }
                    .into(),
                    error: reason.map(str::to_owned),
                });
                self.persist()?;
                if let Some(reason) = reason {
                    self.control_notice(format!("{reason}; input was saved but not sent"));
                    return Ok(());
                }
                let id = &self
                    .state
                    .binding
                    .as_ref()
                    .expect("checked binding")
                    .external_session_id;
                let params = json!({"sessionId":id,"message":message});
                let peer = self.transport.rpc.clone();
                self.control_tasks.spawn(async move {
                    (
                        index,
                        peer.request(method, params, Duration::from_secs(30)).await,
                    )
                });
                Ok(())
            }
        }
    }

    async fn cancel(&mut self, reason: PiTermination) -> Result<(), String> {
        if self.cancellation.is_none() {
            self.cancellation = Some(reason);
            self.state.phase = PiPhase::Cancelling;
            self.persist()?;
        }
        self.cancel_questions().await?;
        if let Some(binding) = &self.state.binding {
            if self.cancel_deadline.is_none() {
                self.cancel_deadline = Some(Instant::now() + self.grace);
                self.transport
                    .rpc
                    .notify(
                        "session/cancel",
                        json!({"sessionId":binding.external_session_id}),
                    )
                    .await?;
            }
        }
        Ok(())
    }

    async fn cancel_questions(&mut self) -> Result<(), String> {
        for (request_id, pending) in self.questions.drain() {
            let result = if pending.method == "session/request_permission" {
                json!({"outcome":{"outcome":"cancelled"}})
            } else {
                json!({"cancelled":true})
            };
            self.transport.rpc.respond(pending.id, result).await?;
            let _ = self.events.send(WorkerEvent::InputResolved {
                address: self.lease.address.clone(),
                request_id,
            });
        }
        Ok(())
    }
}

fn bounded_diagnostic(mut text: String) -> String {
    if text.len() > 8192 {
        let mut end = 8192;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str(" [diagnostic truncated]");
    }
    text
}

/// Whether a response frame is the valid terminal answer of `method`'s
/// business operation. An application-level `Remote` error is a response
/// the adapter produced for the request — it ends the operation. A
/// success frame is only terminal when it is well-formed for the method:
/// turn-running operations must carry their `stopReason` — a frame
/// without it is malformed, not proof of anything.
pub(crate) fn valid_terminal_answer(method: &str, result: &Result<Value, RpcError>) -> bool {
    match result {
        // An application-level error response is a wire answer — EXCEPT
        // when it carries the adapter's `interrupted` outcome: the pi
        // bridge produces exactly that frame from `process_error` shapes
        // (native output overflow, truncated JSON lines), where the
        // native turn was torn down mid-flight without a terminal state,
        // so nothing about the turn is proven. `failed` and frames
        // without the metadata are genuine terminal answers.
        Err(RpcError::Remote { data, .. }) => {
            data.pointer("/piAcp/outcome").and_then(Value::as_str) != Some("interrupted")
        }
        Ok(value) => {
            if matches!(method, "session/prompt" | "_pi/command") {
                value.get("stopReason").and_then(Value::as_str).is_some()
            } else {
                true
            }
        }
        Err(_) => false,
    }
}

fn error_termination(
    error: &RpcError,
    native: &str,
    intent: Option<&PiTermination>,
) -> PiTermination {
    match error {
        RpcError::Remote { .. } if native == "interrupted" => PiTermination::Interrupted,
        RpcError::Remote { .. } => PiTermination::Failed,
        RpcError::Timeout { .. } => PiTermination::Timeout,
        RpcError::Transport { message }
            if message == "Pi cancellation grace expired; closing adapter"
                || message == "cancelled before task dispatch" =>
        {
            intent.cloned().unwrap_or(PiTermination::Interrupted)
        }
        RpcError::Transport { .. } => PiTermination::Interrupted,
    }
}

fn append_bounded(target: &mut String, text: &str, truncated: &mut bool) {
    let mut count = text.len().min(MAX_DELIVERY.saturating_sub(target.len()));
    while !text.is_char_boundary(count) {
        count -= 1;
    }
    target.push_str(&text[..count]);
    *truncated |= count < text.len();
}

fn make_result(request: &WorkRequest, outcome: &mut PiOutcome) -> WorkResult {
    let mut status = if matches!(outcome.termination, PiTermination::Failed) {
        WorkStatus::Failed
    } else {
        WorkStatus::NeedsReview
    };
    let mut summary = outcome
        .final_message
        .clone()
        .unwrap_or_else(|| outcome.delivery.clone());
    let mut remaining = outcome.error.clone().into_iter().collect::<Vec<_>>();
    remaining.extend(
        outcome
            .maintenance_errors
            .iter()
            .map(|error| format!("Pi maintenance: {error}")),
    );
    if !matches!(outcome.termination, PiTermination::Returned) {
        remaining.push(format!(
            "Pi termination: {:?}; inspect native history before continuing",
            outcome.termination
        ));
    }
    let mut changed_files = None;
    let mut tests = None;
    if !outcome.truncated
        && matches!(outcome.termination, PiTermination::Returned)
        && outcome.final_message.is_some()
    {
        let text = outcome.final_message.as_deref().unwrap_or("");
        let parsed = serde_json::from_str::<crate::worker::WorkerReport>(text)
            .map_err(|error| error.to_string())
            .and_then(|report| {
                if !matches!(
                    report.status.as_str(),
                    "completed" | "failed" | "needs_review"
                ) || report.summary.trim().is_empty()
                    || report.tests.iter().any(|test| {
                        test.command.trim().is_empty()
                            || !matches!(test.status.as_str(), "passed" | "failed" | "skipped")
                    })
                {
                    return Err(
                        "Report has an invalid status, empty summary, or invalid test statement"
                            .into(),
                    );
                }
                Ok(report)
            });
        match parsed {
            Ok(report) => {
                status = match report.status.as_str() {
                    "completed" => WorkStatus::Completed,
                    "failed" => WorkStatus::Failed,
                    _ => WorkStatus::NeedsReview,
                };
                summary = report.summary;
                changed_files = Some(report.changed_files);
                tests = Some(report.tests);
                remaining.extend(report.remaining_issues);
                remaining.push("Structured report and tests are worker statements; no independent verification is implied".into());
                outcome.report_status = "valid".into();
                if outcome.stop_reason.as_deref() != Some("end_turn")
                    || outcome.native_outcome != "settled"
                    || outcome.native_stop_reason.as_deref() == Some("length")
                {
                    status = WorkStatus::NeedsReview;
                    remaining.push(
                        "The structured report does not establish a normal native completion"
                            .into(),
                    );
                }
            }
            Err(error) if text.trim_start().starts_with('{') => {
                outcome.report_status = "invalid".into();
                outcome.report_error = Some(error);
            }
            Err(_) => outcome.report_status = "absent".into(),
        }
    }

    if outcome.error.is_some() && matches!(status, WorkStatus::Completed) {
        status = WorkStatus::NeedsReview;
    }
    if summary.is_empty() {
        summary =
            "Pi returned no final assistant text; inspect the event log and native session".into();
    }
    if outcome.truncated {
        remaining
            .push("Pi delivery was truncated; a complete structured report is unavailable".into());
    }
    WorkResult {
        task_id: request.task_id.clone(),
        status,
        summary,
        session_id: request.session.target_id(),
        usage: None,
        changed_files,
        tests,
        remaining_issues: remaining,
        worktree_path: None,
    }
}
