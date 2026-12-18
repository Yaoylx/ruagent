//! Codex worker through the pinned `@agentclientprotocol/codex-acp` adapter
//! (integrations/codex-acp), which runs the Codex app-server it bundles. One
//! adapter process per invocation: initialize, `session/new` with the worker
//! instructions as system prompt (or `session/resume`, which keeps the
//! instructions written into the session when it was created),
//! `session/set_mode`, one `session/prompt`, then close.
//!
//! Codex starts each command in a new process group, which the adapter group
//! check does not cover; the leaders of those groups are recorded in
//! `later_processes` while the task runs and stopped at close.
use crate::config::workers::{CodexMode, WorkerProfile};
use crate::process::ProcessIdentity;
use crate::worker::acp::{AcpEvent, AcpTransport, RpcError};
use crate::worker::activity::{DisplayDelta, ToolCalls};
use crate::worker::backend::claude::{Delivery, permission_answer};
use crate::worker::runtime::{WorkerControl, WorkerLease, WorkerQuestion, WorkerRuntime};
use crate::worker::task::WorkTaskGuard;
use crate::worker::{
    WorkAgentError, WorkRequest, WorkResult, WorkStatus, WorkerEvent, WorkerEventSender,
    WorkerSession,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::Instant;

/// Adapter version whose behaviour this module was validated against
/// (integrations/codex-acp/README.md).
pub(crate) const CODEX_ACP_VERSION: &str = "2.14.1";
const ADAPTER_NAME: &str = "@agentclientprotocol/codex-acp";
/// codex-acp answers a cancelled prompt within milliseconds; this is a margin.
const CANCEL_GRACE: Duration = Duration::from_secs(15);
const HOUSEKEEPING: Duration = Duration::from_secs(2);
const MAX_EVENTS: usize = 8 * 1024 * 1024;
const MAX_QUESTIONS: usize = 32;
const GROUP_EXIT_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CodexBinding {
    pub(crate) profile_id: String,
    pub(crate) external_session_id: String,
    pub(crate) cwd: PathBuf,
    pub(crate) codex_home: PathBuf,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CodexPhase {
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
pub(crate) enum CodexTermination {
    Returned,
    Cancelled,
    Timeout,
    Interrupted,
    NeedsInput,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CodexOutcome {
    /// Cancellation accepted before any prompt was dispatched: the
    /// native side provably never ran a turn — typed proof, never
    /// inferred from transport strings.
    #[serde(default)]
    pub(crate) cancelled_before_dispatch: bool,
    pub(crate) termination: CodexTermination,
    pub(crate) cancellation_requested: Option<CodexTermination>,
    pub(crate) stop_reason: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) protocol_error: Option<RpcError>,
    pub(crate) final_message: Option<String>,
    pub(crate) delivery: String,
    pub(crate) truncated: bool,
}

/// The display conversion of one Codex frame, shared verbatim by the
/// live dispatch below and the lookback replay: only in-run
/// notifications convert, server requests never do, and the update
/// conversion — tool-state merge included — runs exactly once per
/// frame. The execute-process bookkeeping is NOT part of this
/// conversion: live records the groups before converting, ungated by
/// `in_run`, exactly as the replay never sees it.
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
pub(crate) struct CodexTaskRecord {
    pub(crate) binding: Option<CodexBinding>,
    pub(crate) phase: CodexPhase,
    pub(crate) agent_info: Option<Value>,
    pub(crate) mode: Option<String>,
    /// No live process is attributed to this run. Set when a run ends with
    /// the adapter group and every command group the ppid scan recorded all
    /// empty — and also when the adapter never spawned (spawn failure) or by
    /// `/worker recover`, whose verdict may rest on a prior confirmation or
    /// a reboot rather than any exit observation. It never covers descendant
    /// processes the scan never recorded.
    pub(crate) cleanup_confirmed: bool,
    pub(crate) outcome: Option<CodexOutcome>,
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

impl CodexTaskRecord {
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

/// codexHome in canonical form (Codex compares its own managed paths
/// literally, so `/tmp` must become `/private/tmp` on macOS). It must exist
/// and be a directory. Whether it is a dedicated directory or the user's
/// own `~/.codex` is the user's configuration choice — sessions and threads
/// simply go to whichever home is configured, visible to any other Codex
/// client reading that same home.
pub(crate) fn resolve_codex_home(configured: &Path) -> Result<PathBuf, String> {
    let resolved = fs::canonicalize(configured).map_err(|error| {
        format!(
            "Codex codexHome {} cannot be resolved: {error}; create it and put the provider configuration or a login there",
            configured.display()
        )
    })?;
    if !resolved.is_dir() {
        return Err(format!(
            "Codex codexHome {} is not a directory",
            resolved.display()
        ));
    }
    Ok(resolved)
}

/// The adapter version must be the pinned one before any session request.
pub(crate) fn check_agent_info(agent_info: Option<&Value>) -> Result<(), String> {
    let name = agent_info
        .and_then(|info| info.get("name"))
        .and_then(Value::as_str);
    let version = agent_info
        .and_then(|info| info.get("version"))
        .and_then(Value::as_str);
    if name != Some(ADAPTER_NAME) || version != Some(CODEX_ACP_VERSION) {
        return Err(format!(
            "Codex adapter mismatch: expected {ADAPTER_NAME} {CODEX_ACP_VERSION}, observed {} {}; run `npm ci` in integrations/codex-acp",
            name.unwrap_or("<missing>"),
            version.unwrap_or("<missing>")
        ));
    }
    Ok(())
}

/// Session errors that have a known cause; the others keep their protocol form.
pub(crate) fn open_error(error: &RpcError) -> Option<String> {
    match error {
        RpcError::Remote { code: -32000, .. } => Some(
            "Codex requires authentication: put a model provider in codexHome/config.toml or log in with `CODEX_HOME=<codexHome> codex login`".into(),
        ),
        RpcError::Remote { code: -32600, data, .. }
            if data.get("reason").and_then(Value::as_str) == Some("thread_active_writer") =>
        {
            Some("the Codex session is open in another Codex client; close it there and resume again. No replacement session was created".into())
        }
        // "no rollout found" for an id Codex never knew; "thread not found"
        // for a known thread whose rollout file is gone.
        RpcError::Remote { code: -32603, data, .. }
            if data.get("details").and_then(Value::as_str).is_some_and(|details| {
                details.starts_with("no rollout found") || details.starts_with("thread not found")
            }) =>
        {
            Some("the Codex session no longer exists in codexHome; no replacement session was created".into())
        }
        _ => None,
    }
}

/// Descendants of `root` that lead their own process group (not `root`'s).
/// Codex starts each command and its code-mode host this way.
#[cfg(unix)]
pub(crate) fn descendant_group_leaders(
    system: &mut sysinfo::System,
    root: u32,
) -> Result<Vec<u32>, String> {
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::All,
        true,
        sysinfo::ProcessRefreshKind::nothing(),
    );
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, process) in system.processes() {
        if let Some(parent) = process.parent() {
            children
                .entry(parent.as_u32())
                .or_default()
                .push(pid.as_u32());
        }
    }
    let root_group = unsafe { libc::getpgid(root as libc::pid_t) };
    let mut leaders = Vec::new();
    let mut pending = children.get(&root).cloned().unwrap_or_default();
    let mut seen = HashSet::new();
    while let Some(pid) = pending.pop() {
        if !seen.insert(pid) {
            continue;
        }
        let group = unsafe { libc::getpgid(pid as libc::pid_t) };
        if group == pid as libc::pid_t && group != root_group {
            leaders.push(pid);
        }
        pending.extend(children.get(&pid).cloned().unwrap_or_default());
    }
    leaders.sort_unstable();
    Ok(leaders)
}

#[cfg(not(unix))]
pub(crate) fn descendant_group_leaders(
    _system: &mut sysinfo::System,
    _root: u32,
) -> Result<Vec<u32>, String> {
    Err("Codex process group tracking is supported on Unix only".into())
}

/// SIGTERM, then SIGKILL after 2 s, to a process group that still has
/// processes. A group that is already empty gets no signal.
#[cfg(unix)]
async fn stop_group(pgid: u32) -> Result<(), String> {
    let executing =
        |pgid| crate::process::is_executing(pgid, true).map_err(|error| error.to_string());
    if !executing(pgid)? {
        return Ok(());
    }
    for signal in [libc::SIGTERM, libc::SIGKILL] {
        if unsafe { libc::kill(-(pgid as libc::pid_t), signal) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(format!("cannot signal process group {pgid}: {error}"));
            }
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if !executing(pgid)? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
async fn stop_group(_pgid: u32) -> Result<(), String> {
    Err("Codex process group cleanup is supported on Unix only".into())
}

/// Stops what is left of the adapter group and of every recorded command
/// group, then waits until all of them are empty. A recorded group whose
/// leader was replaced by an unrelated process (PID reuse) is not signalled.
async fn stop_groups(
    adapter: &ProcessIdentity,
    recorded: &[ProcessIdentity],
) -> Result<(), String> {
    let all = std::iter::once(adapter).chain(recorded).collect::<Vec<_>>();
    let busy = |identities: &[&ProcessIdentity]| -> Result<Vec<u32>, String> {
        // One reading judges every identity at the same moment; a token
        // that no longer matches means the pid was reassigned, which the
        // kernel only does after the original group ended (POSIX 4.17).
        let table = crate::process::ProcessTable::capture().map_err(|error| error.to_string())?;
        let mut busy = Vec::new();
        for identity in identities {
            if table
                .executing(crate::process::Recorded {
                    pid: identity.pid,
                    group: true,
                    start_token: Some(&identity.start_token),
                    exited: false,
                })
                .map_err(|error| error.to_string())?
            {
                busy.push(identity.pid);
            }
        }
        Ok(busy)
    };
    // A normal close ends the commands itself shortly after the adapter exits.
    let settle = Instant::now() + Duration::from_secs(3);
    while Instant::now() < settle && !busy(&all)?.is_empty() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let pending = busy(&all)?;
    if pending.is_empty() {
        return Ok(());
    }
    for identity in all
        .iter()
        .filter(|identity| pending.contains(&identity.pid))
    {
        // Fresh per identity: the previous `stop_group(..).await` may have
        // waited seconds, during which this group's leader can exit and
        // leave orphans; a stale table would still show it alive and its
        // unreadable start time would wrongly block the orphan cleanup.
        let table = crate::process::ProcessTable::capture().map_err(|error| error.to_string())?;
        if table
            .may_signal_group(identity.pid, &identity.start_token)
            .map_err(|error| error.to_string())?
        {
            stop_group(identity.pid).await?;
        }
    }
    let deadline = Instant::now() + GROUP_EXIT_WAIT;
    loop {
        let busy = busy(&all)?;
        if busy.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "Codex process groups {busy:?} still have processes {}s after cleanup",
                GROUP_EXIT_WAIT.as_secs()
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

struct PendingInput {
    id: Value,
    options: Vec<Value>,
}

struct Execution<'a> {
    request: &'a WorkRequest,
    task: &'a mut WorkTaskGuard,
    state: CodexTaskRecord,
    transport: AcpTransport,
    runtime: WorkerRuntime,
    lease: &'a mut WorkerLease,
    events: WorkerEventSender,
    codex_home: PathBuf,
    adapter: ProcessIdentity,
    system: sysinfo::System,
    recorded: Vec<ProcessIdentity>,
    running_exec: HashSet<String>,
    questions: HashMap<String, PendingInput>,
    next_question: usize,
    log: File,
    log_bytes: usize,
    /// From the prompt until the run ends.
    in_run: bool,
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
    delivery: Delivery,
    cancellation: Option<CodexTermination>,
    cancel_deadline: Option<Instant>,
    session_id: Option<String>,
    tools: ToolCalls,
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
    let WorkerProfile::Codex {
        command,
        codex_home,
        mode,
        env,
        ..
    } = profile
    else {
        return Err(WorkAgentError::Configuration(
            "expected Codex worker profile".into(),
        ));
    };
    if request.checkout_mode != crate::worker::CheckoutMode::CurrentDirectory {
        return Err(WorkAgentError::Configuration(
            "Codex works only in the project directory".into(),
        ));
    }
    for key in ["CODEX_PATH", "INITIAL_AGENT_MODE"] {
        if std::env::var_os(key).is_some() {
            return Err(WorkAgentError::Configuration(format!(
                "{key} is set in the ruagent environment; unset it so the pinned adapter runs its bundled Codex in the configured mode"
            )));
        }
    }
    let codex_home = resolve_codex_home(codex_home).map_err(WorkAgentError::Configuration)?;
    let profile_id = request
        .worker_profile
        .clone()
        .ok_or_else(|| WorkAgentError::Configuration("Codex profile is missing".into()))?;
    let mut state = match task.backend() {
        Some(crate::worker::task::BackendState::Codex(state)) => state.as_ref().clone(),
        _ => Default::default(),
    };
    match (&state.binding, &request.session) {
        (Some(binding), WorkerSession::Resume { .. }) => {
            if binding.profile_id != profile_id
                || binding.cwd != request.cwd
                || binding.codex_home != codex_home
            {
                return Err(WorkAgentError::Configuration(
                    "Codex session binding does not match this invocation (profile, cwd or codexHome); no replacement session was created".into(),
                ));
            }
        }
        (None, WorkerSession::New { .. }) => {}
        (None, _) => {
            return Err(WorkAgentError::Configuration(
                "resume has no Codex session binding".into(),
            ));
        }
        (Some(_), _) => {
            return Err(WorkAgentError::Configuration(
                "a Codex session binding can only be resumed".into(),
            ));
        }
    }
    let system = sysinfo::System::new().map_err(|error| {
        WorkAgentError::Configuration(format!("cannot read the process table: {error}"))
    })?;
    let event_log = task.event_log_path(crate::worker::Backend::Codex);
    state.event_log = Some(event_log.clone());
    state.mode = Some(mode.as_str().into());
    state.before = Some(crate::worker::observation::GitObservation::capture(&request.cwd).await);
    let log = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&event_log)
        .map_err(|error| {
            WorkAgentError::Configuration(format!("cannot create Codex event log: {error}"))
        })?;
    state.cleanup_confirmed = false;
    task.set_backend(crate::worker::task::BackendState::Codex(Box::new(
        state.clone(),
    )))
    .map_err(|error| WorkAgentError::Protocol(error.to_string()))?;
    let mut adapter_env = env.clone();
    adapter_env.insert(
        "CODEX_HOME".into(),
        codex_home
            .to_str()
            .ok_or_else(|| WorkAgentError::Configuration("codexHome is not valid UTF-8".into()))?
            .into(),
    );
    // Codex offers its goal tools to the model by default; a goal left active
    // would keep running with nobody to pause it.
    adapter_env.insert(
        "CODEX_CONFIG".into(),
        json!({"features":{"goals":false}}).to_string(),
    );
    let transport = match AcpTransport::spawn(command, &[], &request.cwd, &adapter_env) {
        Ok(transport) => transport,
        Err(error) => {
            state.cleanup_confirmed = true;
            task.set_backend(crate::worker::task::BackendState::Codex(Box::new(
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
            Ok(Some(start_token)) => Ok(ProcessIdentity { pid, start_token }),
            Ok(None) => Err(format!(
                "Codex adapter process {pid} exited before its start time was read"
            )),
            Err(error) => Err(format!(
                "cannot read Codex adapter process {pid} start time: {error}"
            )),
        },
        None => Err("Codex adapter has no process id after spawn".to_owned()),
    }
    .and_then(|identity| {
        task.save_process(identity.clone())
            .map(|()| identity)
            .map_err(|error| format!("cannot persist Codex adapter identity: {error}"))
    });
    let mut transport = transport;
    let adapter = match spawned {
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
        codex_home,
        adapter,
        system,
        recorded: Vec::new(),
        running_exec: HashSet::new(),
        questions: HashMap::new(),
        next_question: 0,
        log,
        log_bytes: 0,
        in_run: false,
        turn_dispatched: false,
        turn_answered: false,
        unanswered: 0,
        delivery: Delivery::default(),
        cancellation: None,
        cancel_deadline: None,
        session_id: None,
        tools: ToolCalls::default(),
    };
    let result = execution.perform(&profile_id, *mode, timeout).await;
    if execution.state.end_proof.is_none() {
        execution.state.end_proof = crate::worker::backend::claude::turn_end_proof(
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
    execution.finish(result).await
}

impl Execution<'_> {
    async fn finish(
        mut self,
        result: Result<Value, Failure>,
    ) -> Result<WorkResult, WorkAgentError> {
        self.lease.close_controls();
        self.state.phase = CodexPhase::Finalizing;
        let finalizing_error = self.persist().err();
        let answered = self.cancel_questions().await;
        let snapshot = self.record_groups();
        let close = self.transport.close(Duration::from_secs(5)).await;
        let cleanup = stop_groups(&self.adapter, &self.recorded).await;
        self.state.cleanup_confirmed = cleanup.is_ok();
        // The transport reports an unclean adapter exit as unconfirmed
        // cleanup; here the process groups decide that.
        let close = close.map_err(|error| match &cleanup {
            Ok(()) => format!(
                "the Codex adapter did not close on its own and was stopped; the adapter group and every recorded command group exited afterwards ({error})"
            ),
            Err(_) => error,
        });
        self.state.after =
            Some(crate::worker::observation::GitObservation::capture(&self.request.cwd).await);
        let mut outcome = self.outcome(result);
        for error in [
            finalizing_error.map(|error| format!("could not persist finalizing phase: {error}")),
            answered
                .err()
                .map(|error| format!("could not withdraw pending input: {error}")),
            snapshot
                .err()
                .map(|error| format!("could not record command process groups: {error}")),
            close.err(),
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
            self.task
                .save_received("final_message", &Value::String(text.clone()))
                .map_err(|error| WorkAgentError::Protocol(error.to_string()))?;
        }
        let result = make_result(self.request, &outcome);
        self.state.outcome = Some(outcome);
        self.state.phase = CodexPhase::Finished;
        self.log.sync_all().map_err(|error| {
            WorkAgentError::Protocol(format!("cannot sync Codex event log: {error}"))
        })?;
        self.persist().map_err(WorkAgentError::Protocol)?;
        Ok(result)
    }

    fn persist(&mut self) -> Result<(), String> {
        self.task
            .set_backend(crate::worker::task::BackendState::Codex(Box::new(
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
        mode: CodexMode,
        timeout: Duration,
    ) -> Result<Value, Failure> {
        let init = self
            .exchange(
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{}}),
                Duration::from_secs(60),
            )
            .await?;
        self.state.agent_info = init.get("agentInfo").cloned();
        self.persist().map_err(Failure::Setup)?;
        check_agent_info(init.get("agentInfo")).map_err(Failure::Setup)?;
        let instructions = self
            .request
            .system_prompt
            .clone()
            .ok_or_else(|| Failure::Setup("Codex task has no system prompt".into()))?;
        let resumed = self.state.binding.is_some();
        let opened = if let Some(binding) = self.state.binding.clone() {
            // The instructions written into the session's history when it was
            // created stay in effect; sending them again changes nothing.
            let response = self
                .exchange(
                    "session/resume",
                    json!({"sessionId":binding.external_session_id,"cwd":self.request.cwd,"mcpServers":[]}),
                    Duration::from_secs(60),
                )
                .await?;
            self.session_id = Some(binding.external_session_id);
            response
        } else {
            let system_prompt =
                json!({"mode":"append","content":[{"type":"text","text":instructions}]});
            let response = self
                .exchange(
                    "session/new",
                    json!({"cwd":self.request.cwd,"mcpServers":[],"systemPrompt":system_prompt}),
                    Duration::from_secs(60),
                )
                .await?;
            let id = response
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| Failure::Setup("adapter returned no session id".into()))?
                .to_owned();
            self.state.binding = Some(CodexBinding {
                profile_id: profile_id.into(),
                external_session_id: id.clone(),
                cwd: self.request.cwd.clone(),
                codex_home: self.codex_home.clone(),
            });
            self.session_id = Some(id);
            response
        };
        let session_id = self.session_id.clone().expect("session id set above");
        let wanted = mode.as_str();
        if opened
            .pointer("/modes/currentModeId")
            .and_then(Value::as_str)
            != Some(wanted)
        {
            let available = opened
                .pointer("/modes/availableModes")
                .and_then(Value::as_array)
                .is_some_and(|modes| {
                    modes
                        .iter()
                        .any(|m| m.get("id").and_then(Value::as_str) == Some(wanted))
                });
            if !available {
                return Err(Failure::Setup(format!(
                    "Codex does not offer mode {wanted}"
                )));
            }
            self.exchange(
                "session/set_mode",
                json!({"sessionId":session_id,"modeId":wanted}),
                Duration::from_secs(30),
            )
            .await?;
        }
        self.state.phase = CodexPhase::Ready;
        self.persist().map_err(Failure::Setup)?;
        let _ = self.events.send(WorkerEvent::Started {
            task_id: self.request.task_id.clone(),
            session_id: session_id.clone(),
        });
        if self.cancellation.is_some() {
            return Err(Failure::CancelledBeforeDispatch);
        }
        self.state.phase = CodexPhase::Running;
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
        self.in_run = true;
        self.turn_dispatched = true;
        let response = self
            .exchange(
                "session/prompt",
                json!({"sessionId":session_id,"prompt":[{"type":"text","text":self.request.prompt}]}),
                timeout,
            )
            .await;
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
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                self.in_run = false;
                return Err(error.into());
            }
        };
        self.in_run = false;
        Ok(response)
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
        let mut housekeeping = tokio::time::interval(HOUSEKEEPING);
        housekeeping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let cancel_deadline = self.cancel_deadline.unwrap_or(run_deadline);
            tokio::select! {
                _ = frontend_check.tick(), if !self.questions.is_empty() => self.check_frontend().await?,
                _ = housekeeping.tick() => self.housekeeping()?,
                _ = tokio::time::sleep_until(run_deadline), if prompt && self.cancellation.is_none() => {
                    self.cancel(CodexTermination::Timeout).await?;
                }
                result = &mut response => {
                    // A valid terminal answer discharges the request counted
                    // unanswered at dispatch; anything else leaves the
                    // native-side effect unknown.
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
                        self.cancel(CodexTermination::Timeout).await?;
                    }
                    return result;
                }
                event = self.transport.events.recv() => self.event(event.ok_or("ACP event stream closed")?).await?,
                control = self.lease.receiver.recv() => {
                    if let Some(control) = control { self.control(control).await?; }
                }
                _ = tokio::time::sleep_until(cancel_deadline), if self.cancel_deadline.is_some() => {
                    return Err("Codex cancellation grace expired; closing adapter".into());
                }
            }
        }
    }

    fn housekeeping(&mut self) -> Result<(), String> {
        if !self.running_exec.is_empty() {
            self.record_groups()?;
        }
        Ok(())
    }

    async fn cancel(&mut self, reason: CodexTermination) -> Result<(), String> {
        if self.cancellation.is_none() {
            self.cancellation = Some(reason);
            self.state.phase = CodexPhase::Cancelling;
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

    /// Saves the leaders of command process groups not saved yet, so a stop
    /// check after a crash covers them (`worker_stop::backend_stop`).
    fn record_groups(&mut self) -> Result<(), String> {
        for pid in descendant_group_leaders(&mut self.system, self.adapter.pid)? {
            let Some(start_token) =
                crate::process::query_process_start(pid).map_err(|error| error.to_string())?
            else {
                continue;
            };
            let identity = ProcessIdentity { pid, start_token };
            if self.recorded.contains(&identity) {
                continue;
            }
            self.task
                .save_process(identity.clone())
                .map_err(|error| format!("cannot persist Codex command process group: {error}"))?;
            self.recorded.push(identity);
        }
        Ok(())
    }

    async fn event(&mut self, event: AcpEvent) -> Result<(), String> {
        let message = match event {
            AcpEvent::Message { value, .. } => value,
            AcpEvent::Closed(error) => return Err(error),
            // Replies stay off the event channel for this peer.
            AcpEvent::Reply { .. } => return Err("unexpected ACP reply event".into()),
        };
        let record = json!({"prompt": self.in_run, "message": message});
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
                return Err("too many pending Codex permission requests".into());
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
                        .unwrap_or("Codex permission request")
                        .into(),
                    details: params,
                },
            });
            if !self.runtime.has_frontend() || self.cancellation.is_some() {
                self.cancel(CodexTermination::NeedsInput).await?;
            }
            return Ok(());
        }
        let update = message.pointer("/params/update");
        if let Some(update) = update {
            let kind = update.get("sessionUpdate").and_then(Value::as_str);
            if let Some(kind @ ("tool_call" | "tool_call_update")) = kind {
                let id = update
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let status = update.get("status").and_then(Value::as_str);
                let finished = matches!(status, Some("completed" | "failed"));
                let execute = if kind == "tool_call" {
                    update.get("kind").and_then(Value::as_str) == Some("execute")
                } else {
                    self.running_exec.contains(&id)
                };
                if execute {
                    // The command may start after its tool_call arrives, so
                    // every update of it records the groups again.
                    if kind == "tool_call" && !finished {
                        self.running_exec.insert(id.clone());
                    }
                    self.record_groups()?;
                    if finished {
                        self.running_exec.remove(&id);
                    }
                }
            }
        }
        let frame = crate::worker::activity::Frame {
            message: &message,
            stamp: crate::worker::activity::Stamp::Prompt(self.in_run),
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
                self.cancel(CodexTermination::Cancelled).await
            }
            WorkerControl::FrontendGone => {
                if self.questions.is_empty() {
                    Ok(())
                } else {
                    self.cancel(CodexTermination::NeedsInput).await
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
                self.notice("Codex worker does not accept steering or follow-up".into());
                Ok(())
            }
        }
    }

    async fn check_frontend(&mut self) -> Result<(), String> {
        if !self.runtime.has_frontend() {
            self.cancel(CodexTermination::NeedsInput).await?;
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

    fn outcome(&mut self, result: Result<Value, Failure>) -> CodexOutcome {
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
                    (CodexTermination::Failed, None, Some(error), None, false)
                }
                Err(Failure::CancelledBeforeDispatch) => (
                    CodexTermination::Cancelled,
                    None,
                    Some("cancelled before task dispatch".into()),
                    None,
                    true,
                ),
                // A deleted session passes `session/resume` and fails at the
                // prompt, so the known causes are named for every request.
                Err(Failure::Rpc(error)) => (
                    error_termination(&error, self.cancellation),
                    None,
                    Some(match open_error(&error) {
                        Some(cause) => format!("{cause} ({error})"),
                        None => error.to_string(),
                    }),
                    Some(error),
                    false,
                ),
            };
        CodexOutcome {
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

pub(crate) fn stop_termination(
    stop_reason: Option<&str>,
    cancellation: Option<CodexTermination>,
) -> CodexTermination {
    match (stop_reason, cancellation) {
        (_, Some(intent)) => intent,
        (Some("cancelled"), None) => CodexTermination::Cancelled,
        _ => CodexTermination::Returned,
    }
}

pub(crate) fn error_termination(
    error: &RpcError,
    intent: Option<CodexTermination>,
) -> CodexTermination {
    match error {
        RpcError::Remote { .. } => CodexTermination::Failed,
        RpcError::Timeout { .. } => CodexTermination::Timeout,
        RpcError::Transport { message }
            if message == "Codex cancellation grace expired; closing adapter"
                || message == "cancelled before task dispatch" =>
        {
            intent.unwrap_or(CodexTermination::Interrupted)
        }
        RpcError::Transport { .. } => CodexTermination::Interrupted,
    }
}

pub(crate) fn make_result(request: &WorkRequest, outcome: &CodexOutcome) -> WorkResult {
    let status = if outcome.termination == CodexTermination::Failed {
        WorkStatus::Failed
    } else {
        WorkStatus::NeedsReview
    };
    let mut remaining = outcome.error.clone().into_iter().collect::<Vec<_>>();
    if outcome.termination != CodexTermination::Returned {
        remaining.push(format!(
            "Codex termination: {:?}; inspect the event log and native session before continuing",
            outcome.termination
        ));
    } else if let Some(stop) = outcome
        .stop_reason
        .as_deref()
        .filter(|stop| *stop != "end_turn")
    {
        remaining.push(format!("Codex stop reason: {stop}"));
    }
    if outcome.truncated {
        remaining.push("Codex delivery was truncated at 1 MiB".into());
    }
    let mut summary = outcome
        .final_message
        .clone()
        .unwrap_or_else(|| outcome.delivery.clone());
    if summary.is_empty() {
        summary = "Codex returned no assistant text; inspect the event log".into();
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

#[cfg(all(test, unix))]
mod tests {
    //! `stop_groups` with real test-owned processes: a recorded command
    //! group whose leader pid a stranger now occupies is neither busy nor
    //! signalled. Every child is a `/bin/sleep 30` this test spawned and
    //! `Owned` reaps in `Drop`.

    use super::*;
    use std::os::unix::process::CommandExt;

    /// A unique temporary root for codexHome resolution fixtures.
    fn fixture_root(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("ruagent-codexhome-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// The user's own Codex home (a `<home>/.codex` shape) is a valid
    /// codexHome: sharing it is the user's configuration choice, and the
    /// resolver must not second-guess it. Any existing login and settings
    /// there are reused by Codex itself.
    #[test]
    fn resolve_codex_home_accepts_the_users_own_codex_home() {
        let root = fixture_root("userhome");
        let home = root.join("home");
        let codex = home.join(".codex");
        std::fs::create_dir_all(&codex).unwrap();
        let resolved = resolve_codex_home(&codex)
            .expect("the user's own ~/.codex must be an accepted codexHome");
        assert_eq!(resolved, fs::canonicalize(&codex).unwrap());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A dedicated directory of course stays accepted.
    #[test]
    fn resolve_codex_home_accepts_a_dedicated_home() {
        let root = fixture_root("dedicated");
        let home = root.join("home");
        let dedicated = root.join("codex-home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&dedicated).unwrap();
        let resolved = resolve_codex_home(&dedicated).unwrap();
        assert_eq!(resolved, fs::canonicalize(&dedicated).unwrap());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A symlink alias of the same directory canonicalizes to the real
    /// path: bindings compare canonical paths, so an alias and its target
    /// are the same codexHome (this is what the literal-path comparison
    /// inside Codex needs).
    #[cfg(unix)]
    #[test]
    fn resolve_codex_home_canonicalizes_symlink_aliases() {
        let root = fixture_root("symlink");
        let home = root.join("home");
        let real = root.join("real-codex");
        let alias = root.join("alias-codex");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let resolved = resolve_codex_home(&alias).unwrap();
        assert_eq!(resolved, fs::canonicalize(&real).unwrap());
        assert_ne!(resolved, alias);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Missing paths and non-directories stay rejected.
    #[test]
    fn resolve_codex_home_rejects_missing_paths_and_files() {
        let root = fixture_root("invalid");
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let missing = root.join("does-not-exist");
        let error = resolve_codex_home(&missing).expect_err("a missing codexHome must be rejected");
        assert!(error.contains("cannot be resolved"), "{error}");
        let file = root.join("a-file");
        std::fs::write(&file, "x").unwrap();
        let error =
            resolve_codex_home(&file).expect_err("a non-directory codexHome must be rejected");
        assert!(error.contains("is not a directory"), "{error}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    struct Owned(std::process::Child);

    impl Owned {
        fn pid(&self) -> u32 {
            self.0.id()
        }

        fn token(&self) -> String {
            crate::process::query_process_start(self.pid())
                .unwrap()
                .expect("a live child has a start time")
        }

        fn terminate(mut self) {
            self.0.kill().unwrap();
            self.0.wait().unwrap();
        }
    }

    impl Drop for Owned {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn_group_leader() -> Owned {
        Owned(
            std::process::Command::new("/bin/sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap(),
        )
    }

    #[tokio::test]
    async fn stop_groups_neither_waits_for_nor_signals_a_reused_leader() {
        let adapter = spawn_group_leader();
        let dead = ProcessIdentity {
            pid: adapter.pid(),
            start_token: adapter.token(),
        };
        adapter.terminate();

        // The reuser: a live leader of its own process group, recorded with
        // a token (`0:0`) that matches nothing — a stranger.
        let reuser = spawn_group_leader();
        let reused = ProcessIdentity {
            pid: reuser.pid(),
            start_token: "0:0".into(),
        };

        stop_groups(&dead, std::slice::from_ref(&reused))
            .await
            .expect("a reused leader is not busy: the settle phase ends at once");

        // A process table row proves the stranger is alive and not a
        // zombie — and no row would exist at all had it been signalled.
        // (`ProcessTable::row` is private to `process.rs`, so the plain
        // no-identity `executing` check — true exactly for a live
        // non-zombie row — stands in for it.)
        let table = crate::process::ProcessTable::capture().unwrap();
        assert!(
            table
                .executing(crate::process::Recorded {
                    pid: reuser.pid(),
                    group: false,
                    start_token: None,
                    exited: false,
                })
                .unwrap(),
            "the stranger must still run: no signal may have been sent"
        );
        reuser.terminate();
    }
}
