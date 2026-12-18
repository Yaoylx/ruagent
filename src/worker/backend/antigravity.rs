//! Antigravity worker: runs the user-installed official `agy acp` stdio
//! server directly, reusing the user's existing CLI login and settings. One
//! CLI process per task: initialize at ACP protocol version 1, `session/new`
//! (or `session/resume` for a resumable task), one `session/prompt`, an
//! optional `session/close` when the server advertises that capability, then
//! shutdown.
//!
//! Instructions and user rules travel inside the first message
//! (`prompt::uses_system_prompt` is false for this backend); the session's
//! modes, models and configuration options returned by the server are
//! recorded and left at their server defaults.
//!
//! Commands the CLI runs may lead their own process groups; those leaders
//! are recorded in `later_processes` while the task runs and stopped at
//! close. A group leader whose identity cannot be verified sets
//! `ownership_gap`, which blocks the shared stop check until a reboot
//! invalidates every process identity.
use crate::config::workers::WorkerProfile;
use crate::process::ProcessIdentity;
use crate::worker::acp::{AcpEvent, AcpTransport, RpcError};
use crate::worker::activity::{DisplayDelta, ToolCalls};
use crate::worker::backend::claude::{Delivery, permission_answer};
use crate::worker::runtime::{WorkerControl, WorkerLease, WorkerQuestion, WorkerRuntime};
use crate::worker::task::WorkTaskGuard;
use crate::worker::{
    WorkAgentError, WorkRequest, WorkResult, WorkStatus, WorkerEvent, WorkerEventSender,
    WorkerSession, WorkerUsage,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::Instant;

/// The ACP protocol version this backend speaks and requires in the
/// server's reply.
const PROTOCOL_VERSION: u64 = 1;
/// The prompt cancellation is a notification without its own reply; the
/// grace is the margin for the original prompt to answer `cancelled`.
const CANCEL_GRACE: Duration = Duration::from_secs(15);
const SETUP_DEADLINE: Duration = Duration::from_secs(60);
const HOUSEKEEPING: Duration = Duration::from_secs(2);
const MAX_EVENTS: usize = 8 * 1024 * 1024;
const MAX_QUESTIONS: usize = 32;
const GROUP_EXIT_WAIT: Duration = Duration::from_secs(10);
const MAX_SESSION_ID: usize = 512;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct AntigravityBinding {
    pub(crate) profile_id: String,
    pub(crate) external_session_id: String,
    pub(crate) local_session_id: uuid::Uuid,
    pub(crate) cwd: PathBuf,
    pub(crate) command: PathBuf,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AntigravityPhase {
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
pub(crate) enum AntigravityTermination {
    Returned,
    Cancelled,
    Timeout,
    Interrupted,
    NeedsInput,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AntigravityOutcome {
    /// Cancellation accepted before any prompt was dispatched: the
    /// native side provably never ran a turn — typed proof, never
    /// inferred from transport strings.
    #[serde(default)]
    pub(crate) cancelled_before_dispatch: bool,
    pub(crate) termination: AntigravityTermination,
    pub(crate) cancellation_requested: Option<AntigravityTermination>,
    pub(crate) stop_reason: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) protocol_error: Option<RpcError>,
    /// None: the observed chunks carry no reliable message boundary, so the
    /// run keeps the whole bounded delivery as the assistant text.
    pub(crate) final_message: Option<String>,
    pub(crate) delivery: String,
    pub(crate) truncated: bool,
    pub(crate) usage: Option<WorkerUsage>,
}

/// The display conversion of one Antigravity frame, shared verbatim by
/// the live dispatch below and the lookback replay of the persisted
/// records: only in-run notifications convert, server requests never
/// do, a notification naming another session is foreign traffic, and a
/// prompt-time frame converts nothing without the binding id to
/// attribute it — the writer only persisted prompt-true frames once the
/// session existed, so replay must fail rather than accept the empty
/// output as a valid page. The execute-process and open-tools
/// bookkeeping is NOT part of this conversion: live records it before
/// converting, ungated by `in_run`.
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
    let session = frame.binding?;
    if let Some(other) = frame
        .message
        .pointer("/params/sessionId")
        .and_then(serde_json::Value::as_str)
        && other != session
    {
        return None;
    }
    let update = frame.message.pointer("/params/update")?;
    crate::worker::activity::display_delta(tools, update)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct AntigravityTaskRecord {
    pub(crate) binding: Option<AntigravityBinding>,
    pub(crate) phase: AntigravityPhase,
    pub(crate) agent_info: Option<Value>,
    pub(crate) protocol_version: Option<u64>,
    pub(crate) capabilities: Option<Value>,
    pub(crate) auth_methods: Option<Value>,
    /// Session models/modes/configOptions exactly as the server reported
    /// them; they are informational and never written back.
    pub(crate) session_options: Option<Value>,
    pub(crate) session_title: Option<String>,
    /// Resolved executable used for this run.
    pub(crate) command: Option<PathBuf>,
    /// The CLI's own diagnostic log for this task (`--log-file`).
    pub(crate) cli_log: Option<PathBuf>,
    /// `closed` / `error: …` when `sessionCapabilities.close` was
    /// advertised and the request was sent, `not advertised` otherwise.
    pub(crate) session_close: Option<String>,
    /// Set when a descendant group leader was observed but its identity
    /// could not be verified. The shared stop check fails while this is
    /// set; only a reboot (which invalidates every recorded process
    /// identity) clears it.
    #[serde(default)]
    pub(crate) ownership_gap: bool,
    /// No live process is attributed to this run. Set when a run ends with
    /// the adapter group and every command group the ppid scan recorded all
    /// empty, no ownership gap and no scan error — and also when the CLI
    /// never spawned (spawn failure) or by `/worker recover`, whose verdict
    /// may rest on a prior confirmation or a reboot rather than any exit
    /// observation. It never covers descendant processes the scan never
    /// recorded.
    pub(crate) cleanup_confirmed: bool,
    pub(crate) cleanup_error: Option<String>,
    pub(crate) outcome: Option<AntigravityOutcome>,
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

impl AntigravityTaskRecord {
    pub(crate) fn next_run(&self) -> Self {
        Self {
            binding: self.binding.clone(),
            // Admission may fail before run() starts; keep the source proof
            // until a new CLI is spawned.
            cleanup_confirmed: self.cleanup_confirmed,
            ..Self::default()
        }
    }
}

/// `sessionCapabilities.<name>` of an initialize reply. The server answers
/// a resume it cannot fulfil with an error, so resuming requires the
/// capability to be advertised as an object.
pub(crate) fn session_capability(capabilities: &Value, name: &str) -> bool {
    capabilities
        .get("sessionCapabilities")
        .and_then(|caps| caps.get(name))
        .is_some_and(Value::is_object)
}

/// Errors whose cause is known; the others keep their protocol form.
/// The hint is fixed text: the remote message is server-controlled and
/// may carry a login URL, so it is not embedded here.
pub(crate) fn open_error(error: &RpcError) -> Option<String> {
    match error {
        RpcError::Remote {
            code: -32000,
            message,
            ..
        } if message.to_ascii_lowercase().contains("auth") => Some(
            "Antigravity reported an authentication problem; sign in with the installed agy CLI's own login flow and retry"
                .into(),
        ),
        _ => None,
    }
}

/// The smallest useful diagnosis of an RPC error for the record: remote
/// errors keep only their code and a URL-stripped message — never `data`,
/// which the server controls freely; the known auth cause replaces the
/// message with the fixed hint.
pub(crate) fn recordable_error(error: &RpcError) -> RpcError {
    match error {
        RpcError::Remote { code, message, .. } => RpcError::Remote {
            code: *code,
            message: open_error(error).unwrap_or_else(|| sanitize_error(message)),
            data: Value::Null,
        },
        _ => error.clone(),
    }
}

/// Error text persisted to records and the event log must not carry URLs
/// (a login link would otherwise be presented as if ruagent issued it).
pub(crate) fn sanitize_error(text: &str) -> String {
    let mut cleaned = text.to_owned();
    for marker in ["https://", "http://"] {
        while let Some(start) = cleaned.find(marker) {
            let end = cleaned[start..]
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
                .map(|n| start + n)
                .unwrap_or(cleaned.len());
            cleaned.replace_range(start..end, "[url]");
        }
    }
    cleaned
}

/// The executable must resolve to a regular executable file; a symlink is
/// followed to its target.
pub(crate) fn resolve_command(configured: &Path) -> Result<PathBuf, String> {
    let resolved = fs::canonicalize(configured).map_err(|error| {
        format!(
            "Antigravity command {} cannot be resolved: {error}",
            configured.display()
        )
    })?;
    if !resolved.is_file() {
        return Err(format!(
            "Antigravity command {} is not a regular file",
            resolved.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&resolved)
            .map_err(|error| error.to_string())?
            .permissions()
            .mode();
        if mode & 0o111 == 0 {
            return Err(format!(
                "Antigravity command {} is not executable",
                resolved.display()
            ));
        }
    }
    Ok(resolved)
}

/// The `sessionId` of a new-session response: required, non-empty and
/// bounded.
pub(crate) fn session_id_of(response: &Value) -> Result<String, String> {
    response
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= MAX_SESSION_ID)
        .map(str::to_owned)
        .ok_or_else(|| {
            format!("Antigravity session id is missing or exceeds {MAX_SESSION_ID} characters")
        })
}

/// Validates a resume response and returns the session id to adopt.
/// The reported cwd is checked first, so a response for a different
/// working directory fails before its id can reach the saved binding.
pub(crate) fn resume_identity(
    binding: &AntigravityBinding,
    response: &Value,
) -> Result<String, String> {
    if let Some(reported) = response.get("cwd").and_then(Value::as_str)
        && Path::new(reported) != binding.cwd
    {
        return Err(format!(
            "Antigravity resumed a different working directory ({reported}); the returned session id was not adopted and no new session was created"
        ));
    }
    Ok(resumed_session_id_of(response)?.unwrap_or_else(|| binding.external_session_id.clone()))
}

/// The `sessionId` of a resume response: optional; absent means the server
/// kept the requested id.
pub(crate) fn resumed_session_id_of(response: &Value) -> Result<Option<String>, String> {
    match response.get("sessionId") {
        None | Some(Value::Null) => Ok(None),
        Some(id) => Ok(Some(session_id_of(&json!({"sessionId": id}))?)),
    }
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
    Err("Antigravity process group cleanup is supported on Unix only".into())
}

/// Stops what is left of the CLI group and of every recorded command
/// group, then waits until all of them are empty. A recorded group whose
/// leader was replaced by an unrelated process (PID reuse) is not
/// signalled.
async fn stop_groups(cli: &ProcessIdentity, recorded: &[ProcessIdentity]) -> Result<(), String> {
    let all = std::iter::once(cli).chain(recorded).collect::<Vec<_>>();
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
    // A normal close ends the commands itself shortly after the CLI exits.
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
                "Antigravity process groups {busy:?} still have processes {}s after cleanup",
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
    state: AntigravityTaskRecord,
    transport: AcpTransport,
    runtime: WorkerRuntime,
    lease: &'a mut WorkerLease,
    events: WorkerEventSender,
    cli: ProcessIdentity,
    system: sysinfo::System,
    /// Group leaders whose identity was persisted; the only set the
    /// stop check can prove.
    recorded: Vec<ProcessIdentity>,
    /// Observed leaders whose save has not succeeded yet; retried every
    /// scan and kept in `recorded` so cleanup still covers them.
    pending_groups: Vec<ProcessIdentity>,
    /// Leaders observed in a scan whose start identity could not be
    /// read; while any of these is unresolved the descendant set is
    /// unproven, which the persisted ownership_gap carries across a
    /// restart.
    unverifiable_pids: HashSet<u32>,
    running_exec: HashSet<String>,
    /// Tool calls whose last observed status is not terminal
    /// (pending/in_progress). A turn ends only when this and `questions`
    /// are empty after the prompt response arrived.
    open_tools: HashSet<String>,
    questions: HashMap<String, PendingInput>,
    next_question: usize,
    log: File,
    /// From the prompt until the run loop decides the turn ended.
    in_run: bool,
    /// Set when `session/prompt` is handed to the wire; before that, no
    /// turn of this invocation exists on the native side.
    turn_dispatched: bool,
    delivery: Delivery,
    cancellation: Option<AntigravityTermination>,
    cancel_deadline: Option<Instant>,
    /// Set once a `session/cancel` notification was sent; further
    /// cancellations must not repeat it.
    cancel_notified: bool,
    session_id: Option<String>,
    /// Whether the server advertised `sessionCapabilities.close`.
    close_advertised: bool,
    /// A process-group scan that failed; the descendant set is then
    /// unverified, which blocks cleanup confirmation.
    scan_error: Option<String>,
    /// A failed `session/close` request; merged into both the record's
    /// cleanup_error and the outcome error.
    session_close_error: Option<String>,
    /// The final drain never saw the stream's EOF report; late frames
    /// may be missing, so the run is not a clean return.
    drain_incomplete: Option<String>,
    /// The reason inside the reader's `Closed` report once it was
    /// consumed anywhere — during an exchange, the session/close wait,
    /// or the final drain. `ACP_EOF_REASON` is a clean end of stream;
    /// any other reason is a read or protocol failure.
    stream_close: Option<String>,
    /// The adapter process was reaped (`child.wait` returned). Its pid
    /// may be recycled for an unrelated process, so no descendant
    /// discovery may run against it again.
    cli_reaped: bool,
    /// The last live parent-tree scan could not enumerate the
    /// descendants. Sticky once the adapter is reaped — post-reap the
    /// set can never be re-proven — but cleared by a successful scan
    /// while the adapter is alive.
    discovery_gap: bool,
    /// Assistant text, tool activity or a permission request observed
    /// after the prompt had already settled.
    late_activity: bool,
    /// Any execute tool call was ever observed; a failed final scan then
    /// leaves an unverifiable descendant set.
    commands_observed: bool,
    /// The prompt exchange returned a final answer; events afterwards are
    /// late evidence, not delivery.
    settled: bool,
    /// Requests sent without ever receiving a valid terminal response;
    /// any non-zero count blocks the negative never-dispatched proof.
    unanswered: u32,
    /// Bytes written to `received` for raw events and delivery chunks;
    /// crossing `MAX_EVENTS` truncates the log and ends the run.
    received_bytes: usize,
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
    let WorkerProfile::Antigravity {
        command,
        env,
        sandbox,
        dangerously_skip_permissions,
        ..
    } = profile
    else {
        return Err(WorkAgentError::Configuration(
            "expected Antigravity worker profile".into(),
        ));
    };
    if request.checkout_mode != crate::worker::CheckoutMode::CurrentDirectory {
        return Err(WorkAgentError::Configuration(
            "Antigravity works only in the project directory".into(),
        ));
    }
    let command = resolve_command(command).map_err(WorkAgentError::Configuration)?;
    let profile_id = request
        .worker_profile
        .clone()
        .ok_or_else(|| WorkAgentError::Configuration("Antigravity profile is missing".into()))?;
    let cwd = fs::canonicalize(&request.cwd).map_err(|error| {
        WorkAgentError::Configuration(format!(
            "Antigravity working directory {} cannot be resolved: {error}",
            request.cwd.display()
        ))
    })?;
    let mut state = match task.backend() {
        Some(crate::worker::task::BackendState::Antigravity(state)) => state.as_ref().clone(),
        _ => Default::default(),
    };
    match (&state.binding, &request.session) {
        (Some(binding), WorkerSession::Resume { .. }) => {
            if binding.profile_id != profile_id
                || binding.cwd != request.cwd
                || binding.command != command
                || binding.local_session_id != request.session.target_id()
            {
                return Err(WorkAgentError::Configuration(
                    "Antigravity session binding does not match this invocation (profile, cwd, command or session); no replacement session was created".into(),
                ));
            }
        }
        (None, WorkerSession::New { .. }) => {}
        (None, _) => {
            return Err(WorkAgentError::Configuration(
                "resume has no Antigravity session binding".into(),
            ));
        }
        (Some(_), _) => {
            return Err(WorkAgentError::Configuration(
                "an Antigravity session binding can only be resumed".into(),
            ));
        }
    }
    let system = sysinfo::System::new().map_err(|error| {
        WorkAgentError::Configuration(format!("cannot read the process table: {error}"))
    })?;
    let event_log = task.event_log_path(crate::worker::Backend::Antigravity);
    state.event_log = Some(event_log.clone());
    state.command = Some(command.clone());
    state.cli_log = Some(task.antigravity_cli_log_path());
    state.before = Some(crate::worker::observation::GitObservation::capture(&cwd).await);
    let mut open_options = fs::OpenOptions::new();
    open_options.write(true).create_new(true);
    #[cfg(unix)]
    {
        // Raw ACP events can carry session content; keep the log private.
        use std::os::unix::fs::OpenOptionsExt;
        open_options.mode(0o600);
    }
    let log = open_options.open(&event_log).map_err(|error| {
        WorkAgentError::Configuration(format!("cannot create Antigravity event log: {error}"))
    })?;
    state.cleanup_confirmed = false;
    task.set_backend(crate::worker::task::BackendState::Antigravity(Box::new(
        state.clone(),
    )))
    .map_err(|error| WorkAgentError::Protocol(error.to_string()))?;
    let mut args = vec!["acp".to_owned()];
    if *sandbox {
        args.push("--sandbox".into());
    }
    if *dangerously_skip_permissions {
        args.push("--dangerously-skip-permissions".into());
    }
    if let Some(cli_log) = &state.cli_log {
        args.push("--log-file".into());
        args.push(
            cli_log
                .to_str()
                .ok_or_else(|| {
                    WorkAgentError::Configuration("Antigravity log path is not valid UTF-8".into())
                })?
                .to_owned(),
        );
    }
    // One ordered stream for replies and notifications: the reader
    // emits a boundary event right after each response frame. The flag
    // is set inside spawn, before the reader can see a response.
    let transport =
        match AcpTransport::spawn_with_reply_boundaries(&command, &args, &cwd, env, true) {
            Ok(transport) => transport,
            Err(error) => {
                state.cleanup_confirmed = true;
                task.set_backend(crate::worker::task::BackendState::Antigravity(Box::new(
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
                "Antigravity process {pid} exited before its start time was read"
            )),
            Err(error) => Err(format!(
                "cannot read Antigravity process {pid} start time: {error}"
            )),
        },
        None => Err("Antigravity process has no process id after spawn".to_owned()),
    }
    .and_then(|identity| {
        task.save_group(&identity)
            .map(|()| identity)
            .map_err(|error| format!("cannot persist Antigravity process identity: {error}"))
    });
    let mut transport = transport;
    let cli = match spawned {
        Ok(identity) => identity,
        Err(error) => {
            return Err(WorkAgentError::Launch(
                match transport.close_with_exit(Duration::from_secs(5)).await {
                    Ok(()) => error,
                    Err(close) => format!("{error}; Antigravity close was not confirmed: {close}"),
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
        cli,
        system,
        recorded: Vec::new(),
        pending_groups: Vec::new(),
        unverifiable_pids: HashSet::new(),
        running_exec: HashSet::new(),
        open_tools: HashSet::new(),
        questions: HashMap::new(),
        next_question: 0,
        log,
        in_run: false,
        turn_dispatched: false,
        delivery: Delivery::default(),
        cancellation: None,
        cancel_deadline: None,
        cancel_notified: false,
        session_id: None,
        close_advertised: false,
        scan_error: None,
        session_close_error: None,
        drain_incomplete: None,
        stream_close: None,
        cli_reaped: false,
        discovery_gap: false,
        late_activity: false,
        commands_observed: false,
        settled: false,
        unanswered: 0,
        received_bytes: 0,
        tools: ToolCalls::default(),
    };
    let result = execution.perform(&profile_id, cwd, timeout).await;
    // `settled` is the accepted prompt reply — exactly the turn boundary,
    // since premature replies are rejected as not final. Application
    // error replies pass through the same `settle_reply` acceptance, so
    // they settle too.
    if execution.state.end_proof.is_none() {
        execution.state.end_proof = crate::worker::backend::claude::turn_end_proof(
            execution.settled,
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
        self.state.phase = AntigravityPhase::Finalizing;
        let finalizing_error = self.persist().err();
        let answered = self.cancel_questions().await;
        // The server ends an idle CLI itself when the session is closed;
        // only a declared capability gets the request. Inbound events keep
        // being processed while the request is in flight.
        if self.close_advertised
            && let Some(session_id) = self.session_id.clone()
        {
            // The same ordered reply path as `exchange`: the reply for
            // this request id is awaited on the event channel itself.
            let close: Result<Value, RpcError> = match self
                .transport
                .rpc
                .send_request("session/close", json!({"sessionId": session_id}))
                .await
            {
                Err(error) => Err(RpcError::Transport { message: error }),
                Ok(close_id) => {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let mut events_closed = false;
                    loop {
                        tokio::select! {
                            _ = tokio::time::sleep_until(deadline) => {
                                break Err(RpcError::Timeout {
                                    method: "session/close".into(),
                                });
                            }
                            event = self.transport.events.recv(), if !events_closed => {
                                match event {
                                    Some(AcpEvent::Reply { request_id, result, .. })
                                        if request_id == close_id =>
                                    {
                                        break result;
                                    }
                                    Some(AcpEvent::Closed(error)) => {
                                        self.stream_close = Some(error.clone());
                                        break Err(RpcError::Transport { message: error });
                                    }
                                    Some(event) => {
                                        if let Err(error) = self.event(event).await {
                                            self.notice(format!(
                                                "could not record a late event: {error}"
                                            ));
                                        }
                                    }
                                    None => events_closed = true,
                                }
                            }
                        }
                    }
                }
            };
            self.session_close_error = match close {
                Ok(_) => None,
                Err(error) => Some(sanitize_error(&format!(
                    "session/close: {}",
                    recordable_error(&error)
                ))),
            };
            self.state.cleanup_error = self.session_close_error.clone();
            self.state.session_close = Some(match &self.session_close_error {
                Some(error) => format!("error: {error}"),
                None => "closed".into(),
            });
        } else {
            self.state.session_close = Some("not advertised".into());
        }
        // Closing stdin lets the CLI flush and exit. The exit wait and
        // ordered event consumption overlap for the whole grace — while
        // the adapter may still write, a consumer stays attached so the
        // bounded channel and the OS pipe never backpressure the writer
        // into an avoidable kill — and after the process exits the tail
        // is still consumed to the reader's Closed report or the
        // absolute close deadline. The scan runs first: a descendant is
        // only attributable while the adapter is alive, before its
        // children reparent away from it.
        let snapshot = self.record_groups();
        self.transport.rpc.stop_writing().await;
        // Absolute bound for the drain loop only: it limits how long
        // ordered consumption overlaps the exit grace and the tail read,
        // so a session cannot stall on frames alone. The TERM/KILL
        // ladder completed after the loop and the group stops carry
        // their own bounds — finish as a whole is not nine seconds.
        let drain_deadline = Instant::now() + Duration::from_secs(9);
        let exit = self.transport.wait_for_exit(Duration::from_secs(5));
        tokio::pin!(exit);
        let mut exit_result = None;
        loop {
            let stream_done = self.stream_close.is_some();
            let exited = exit_result.is_some();
            if (stream_done && exited) || Instant::now() >= drain_deadline {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep_until(drain_deadline) => break,
                result = &mut exit, if !exited => {
                    exit_result = Some(result);
                    // wait() reaped the adapter: its pid may be recycled,
                    // so descendant discovery must not use it again.
                    self.cli_reaped = true;
                }
                event = self.transport.events.recv(), if !stream_done => {
                    match event {
                        Some(AcpEvent::Closed(reason)) => {
                            self.stream_close = Some(reason);
                        }
                        Some(event) => {
                            if let Err(error) = self.event(event).await {
                                self.notice(format!(
                                    "could not record a late event: {error}"
                                ));
                            }
                        }
                        // The reader is gone; whether or not it already
                        // reported Closed, nothing more can arrive on
                        // this channel.
                        None => break,
                    }
                }
            }
        }
        let close = match exit_result {
            Some(result) => result,
            // The stream deadline passed with the process still running:
            // finish its kill ladder rather than leaving it unowned.
            None => {
                let result = exit.await;
                self.cli_reaped = true;
                result
            }
        };
        self.transport.stop_readers().await;
        self.drain_incomplete = match &self.stream_close {
            Some(reason) if reason == crate::worker::acp::ACP_EOF_REASON => None,
            Some(reason) => Some(format!(
                "the adapter's stream ended before EOF ({reason}); late frames may be missing"
            )),
            // No Closed was consumed anywhere — either it never arrived
            // (the stream never ended inside the bound) or the reader
            // died without reporting; the tail is unproven either way.
            None => Some(
                "the adapter's stream did not report EOF before the close deadline; late frames may be missing"
                    .into(),
            ),
        };
        if let Some(incomplete) = &self.drain_incomplete {
            self.notice(incomplete.clone());
        }
        // A last scan reconciles what tail frames recorded while the
        // adapter was exiting; the earlier scan already caught what
        // only a live parent could reveal. Its result supersedes the
        // earlier scan: retried saves that became durable clear their
        // transient error — except when a live-parent scan failure left
        // the descendant set unproven, which reconcile cannot fix.
        let reconcile = self.record_groups();
        let snapshot = if reconcile.is_ok() && self.discovery_gap {
            snapshot
        } else {
            reconcile
        };
        // The last scan settles this run's unverifiable-scan state: a
        // failure enters the same cleanup gate as any earlier scan error;
        // a success clears it. Only a scan failure after real command
        // activity persists the shared ownership_gap (no permanent block
        // without an observed descendant set).
        match &snapshot {
            Ok(()) => self.scan_error = None,
            Err(error) => {
                self.scan_error = Some(error.clone());
                if self.commands_observed && !self.state.ownership_gap {
                    self.state.ownership_gap = true;
                    if let Err(error) = self.persist() {
                        self.notice(format!("could not persist ownership gap: {error}"));
                    }
                }
            }
        }
        let cleanup = stop_groups(&self.cli, &self.recorded).await;
        // A recorded ownership gap or an unverifiable scan means the
        // descendant set is unproven: cleanup stays unconfirmed even when
        // every recorded group already exited.
        self.state.cleanup_confirmed =
            cleanup.is_ok() && !self.state.ownership_gap && self.scan_error.is_none();
        self.state.cleanup_error = match (
            &self.state.cleanup_error,
            &cleanup,
            self.state.ownership_gap,
            &self.scan_error,
        ) {
            (previous, Ok(()), gap, scan) if gap || scan.is_some() => Some(format!(
                "{}{}{}",
                previous
                    .as_deref()
                    .map(|e| format!("{e}; "))
                    .unwrap_or_default(),
                if gap {
                    "unverifiable process group recorded"
                } else {
                    ""
                },
                scan.as_deref()
                    .map(|e| format!("process-group scan failed: {e}"))
                    .unwrap_or_default()
            )),
            (Some(close), Err(cleanup), _, _) => {
                Some(format!("{close}; process groups: {cleanup}"))
            }
            (None, Err(cleanup), _, _) => Some(cleanup.to_string()),
            (previous, Ok(()), _, _) => previous.clone(),
        };
        let close = close.map_err(|error| match &cleanup {
            Ok(()) => format!(
                "the Antigravity CLI did not close on its own and was stopped; every recorded process group exited afterwards ({error})"
            ),
            Err(_) => error,
        });
        self.state.after =
            Some(crate::worker::observation::GitObservation::capture(&self.request.cwd).await);
        let mut outcome = self.outcome(result);
        // Assistant text or activity that arrived after the prompt settled
        // is evidence of an unfinished turn, not delivery: the result
        // cannot be called cleanly returned.
        if self.late_activity {
            outcome.error = Some(match outcome.error.take() {
                Some(previous) => format!(
                    "{previous}; assistant activity arrived after the prompt settled; the turn is treated as unfinished"
                ),
                None => "assistant activity arrived after the prompt settled; the turn is treated as unfinished".into(),
            });
            if outcome.termination == AntigravityTermination::Returned {
                outcome.termination = AntigravityTermination::Interrupted;
            }
        }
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
            self.session_close_error.clone(),
            self.drain_incomplete.clone(),
        ]
        .into_iter()
        .flatten()
        {
            outcome.error = Some(match outcome.error.take() {
                Some(previous) => format!("{previous}; {error}"),
                None => error,
            });
        }

        let result = make_result(self.request, &outcome);
        self.state.outcome = Some(outcome);
        self.state.phase = AntigravityPhase::Finished;
        self.log.sync_all().map_err(|error| {
            WorkAgentError::Protocol(format!("cannot sync Antigravity event log: {error}"))
        })?;
        self.persist().map_err(WorkAgentError::Protocol)?;
        Ok(result)
    }

    fn persist(&mut self) -> Result<(), String> {
        self.task
            .set_backend(crate::worker::task::BackendState::Antigravity(Box::new(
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
        cwd: PathBuf,
        timeout: Duration,
    ) -> Result<Value, Failure> {
        let init = self
            .exchange(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "clientInfo": {"name":"ruagent","version":env!("CARGO_PKG_VERSION")},
                    "clientCapabilities": {
                        "fs": {"readTextFile": false, "writeTextFile": false},
                        "terminal": false
                    }
                }),
                SETUP_DEADLINE,
            )
            .await?;
        if init.get("protocolVersion").and_then(Value::as_u64) != Some(PROTOCOL_VERSION) {
            return Err(Failure::Setup(format!(
                "Antigravity answered protocol version {:?}; only {PROTOCOL_VERSION} is supported",
                init.get("protocolVersion")
            )));
        }
        let capabilities = init
            .get("agentCapabilities")
            .cloned()
            .unwrap_or(Value::Null);
        self.state.agent_info = init.get("agentInfo").cloned();
        self.state.protocol_version = Some(PROTOCOL_VERSION);
        self.state.auth_methods = init.get("authMethods").cloned();
        self.close_advertised = session_capability(&capabilities, "close");
        self.state.capabilities = Some(capabilities.clone());
        self.persist().map_err(Failure::Setup)?;
        // A cancel that arrived during `initialize` ends setup here: no
        // session/new or session/resume is sent for a cancelled run.
        // A cancel seen at the flag or already queued on the control
        // channel ends setup here: no session/new or session/resume is
        // sent for a cancelled run.
        self.absorb_queued_controls().await?;
        if self.cancellation.is_some() {
            return Err(Failure::Rpc("cancelled before session setup".into()));
        }
        let opened = if let Some(binding) = self.state.binding.clone() {
            if !session_capability(&capabilities, "resume") {
                return Err(Failure::Setup(
                    "this Antigravity CLI does not advertise session/resume; the saved session was not touched and no new session was created".into(),
                ));
            }
            let response = self
                .exchange(
                    "session/resume",
                    json!({"sessionId":binding.external_session_id,"cwd":cwd,"mcpServers":[]}),
                    SETUP_DEADLINE,
                )
                .await?;
            // The returned cwd must match before the response is
            // adopted: a session id returned for a different working
            // directory is rejected without touching the saved binding.
            let id = resume_identity(&binding, &response).map_err(Failure::Setup)?;
            if id != binding.external_session_id {
                self.notice(format!(
                    "Antigravity reopened the session as {id} (was {})",
                    binding.external_session_id
                ));
                if let Some(binding) = self.state.binding.as_mut() {
                    binding.external_session_id = id.clone();
                }
                self.persist().map_err(Failure::Setup)?;
            }
            self.session_id = Some(id);
            response
        } else {
            let response = self
                .exchange(
                    "session/new",
                    json!({"cwd":cwd,"mcpServers":[]}),
                    SETUP_DEADLINE,
                )
                .await?;
            let id = session_id_of(&response).map_err(Failure::Setup)?;
            self.state.binding =
                Some(AntigravityBinding {
                    profile_id: profile_id.into(),
                    external_session_id: id.clone(),
                    local_session_id: self.request.session.target_id(),
                    cwd: self.request.cwd.clone(),
                    command: self.state.command.clone().ok_or_else(|| {
                        Failure::Setup("resolved command was not recorded".into())
                    })?,
                });
            self.session_id = Some(id);
            response
        };
        self.state.session_options = Some({
            let mut options = serde_json::Map::new();
            for key in ["models", "modes", "configOptions"] {
                if let Some(value) = opened.get(key) {
                    options.insert(key.into(), value.clone());
                }
            }
            Value::Object(options)
        });
        self.persist().map_err(Failure::Setup)?;
        let session_id = self.session_id.clone().expect("session id set above");
        // A cancel that arrived during session setup — or is still
        // queued on the control channel — ends the run before it is
        // announced or dispatched; the session is still closed in
        // finish since it may exist on the server side.
        self.absorb_queued_controls().await?;
        if self.cancellation.is_some() {
            return Err(Failure::CancelledBeforeDispatch);
        }
        self.state.phase = AntigravityPhase::Ready;
        self.persist().map_err(Failure::Setup)?;
        let _ = self.events.send(WorkerEvent::Started {
            task_id: self.request.task_id.clone(),
            session_id: session_id.clone(),
        });
        self.state.phase = AntigravityPhase::Running;
        self.persist().map_err(Failure::Setup)?;
        let _ = self.events.send(WorkerEvent::Prompt {
            task_id: self.request.task_id.clone(),
            prompt: self.request.prompt.clone(),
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
        self.in_run = false;
        let response = response?;
        // The rules hash means "the rules the hash names reached the
        // session"; it is only true once the prompt carrying them was
        // delivered, so a failed prompt leaves it unmarked and the next
        // resume carries them again.
        if let Some(hash) = &self.request.rules_hash {
            self.task
                .save_delivered_rules_hash(hash)
                .map_err(|error| Failure::Setup(error.to_string()))?;
        }
        Ok(response)
    }

    /// True while a tool call has no terminal status or a server request is
    /// still unanswered. The prompt response only ends the turn when no
    /// such activity is left.
    fn open_activity(&self) -> bool {
        !self.open_tools.is_empty() || !self.questions.is_empty()
    }

    async fn exchange(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        // Counted at dispatch time: a request that never receives a valid
        // terminal answer — whatever interrupts the exchange — has an
        // unknown native-side effect and blocks the negative proof.
        self.unanswered += 1;
        let result = self.exchange_inner(method, params, timeout).await;
        if crate::worker::backend::pi::valid_terminal_answer(method, &result) {
            self.unanswered = self.unanswered.saturating_sub(1);
        }
        result
    }

    async fn exchange_inner(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let prompt = method == "session/prompt";
        let run_deadline = Instant::now() + timeout;
        // The residual hard deadline for a cancelled prompt run: the
        // cancel deadline normally ends the exchange first.
        let hard_deadline = if prompt {
            run_deadline + CANCEL_GRACE + Duration::from_secs(5)
        } else {
            run_deadline
        };
        // One ordered response path: the request carries a unique wire
        // id, the write is bounded inside `send`, and the reply is
        // awaited on the same event channel as notifications, matched
        // by id. A queued reply therefore reaches this loop even as the
        // process exits, and `Closed` is the deterministic alternative
        // to a reply — there is no oneshot that a dropped sender could
        // turn into a spurious failure.
        let request_id = self
            .transport
            .rpc
            .send_request(method, params)
            .await
            .map_err(|message| RpcError::Transport { message })?;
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
                    self.cancel(AntigravityTermination::Timeout).await?;
                }
                _ = tokio::time::sleep_until(hard_deadline), if !prompt || self.cancellation.is_some() => {
                    return Err(RpcError::Timeout { method: method.into() });
                }
                event = self.transport.events.recv() => {
                    match event.ok_or("ACP event stream closed")? {
                        AcpEvent::Reply { request_id: replied, result, .. }
                            if replied == request_id =>
                        {
                            if let Some(result) = self.settle_reply(prompt, result).await? {
                                return result;
                            }
                        }
                        event => self.event(event).await?,
                    }
                }
                control = self.lease.receiver.recv() => {
                    if let Some(control) = control { self.control(control).await?; }
                }
                _ = tokio::time::sleep_until(cancel_deadline), if self.cancel_deadline.is_some() => {
                    return Err("Antigravity cancellation grace expired; closing CLI".into());
                }
            }
        }
    }

    fn housekeeping(&mut self) -> Result<(), String> {
        if !self.running_exec.is_empty()
            && let Err(error) = self.record_groups()
        {
            // A scan that fails leaves the descendant set unverifiable;
            // this is recorded as a scan error, which blocks cleanup
            // confirmation without being an unrecoverable gap.
            self.scan_error = Some(error.clone());
            self.notice(format!(
                "could not scan Antigravity process groups: {error}"
            ));
        }
        Ok(())
    }

    /// Drains controls already queued on the lease channel so a
    /// Cancel sent before a dispatch point cannot be overtaken by a
    /// reply that resolves first.
    async fn absorb_queued_controls(&mut self) -> Result<(), String> {
        while let Ok(control) = self.lease.receiver.try_recv() {
            self.control(control).await?;
        }
        Ok(())
    }

    async fn cancel(&mut self, reason: AntigravityTermination) -> Result<(), String> {
        if self.cancellation.is_none() {
            self.cancellation = Some(reason);
            self.state.phase = AntigravityPhase::Cancelling;
            self.persist()?;
        }
        self.cancel_questions().await?;
        // The grace deadline bounds whatever exchange is in flight —
        // including a session/new or session/resume still waiting for
        // its reply — while the cancel notification itself can only be
        // sent once a session id exists, and only once.
        if self.cancel_deadline.is_none() {
            self.cancel_deadline = Some(Instant::now() + CANCEL_GRACE);
        }
        if let Some(session_id) = &self.session_id
            && !self.cancel_notified
        {
            self.cancel_notified = true;
            self.transport
                .rpc
                .notify("session/cancel", json!({"sessionId":session_id}))
                .await?;
        }
        Ok(())
    }

    /// Saves the leaders of command process groups not saved yet, so a
    /// stop check after a crash covers them (`worker_stop::backend_stop`).
    /// The scan runs inside a conservative bracket: while any observed
    /// leader lacks a durable identity (still pending a write, or its
    /// start identity could never be read), `ownership_gap` is persisted
    /// before the new identities are committed, so a crash between the
    /// two successful writes leaves the gap — not a stale, gap-free
    /// record — on disk. Writes are not atomic together: if persisting
    /// the gap itself fails, the disk keeps the last committed state
    /// until a retry succeeds, and the error is reported instead of
    /// claimed durable.
    /// An unverifiable pid is sticky for the rest of the run: a later
    /// identical pid with a readable start token cannot prove it is the
    /// same group (the pid may have been reused), so the gap only
    /// clears once pending saves have caught up.
    fn record_groups(&mut self) -> Result<(), String> {
        let mut errors = Vec::new();
        // The conservative bracket: persist the already-known gap before
        // the scan can add unproven identities on top of a clean record.
        if !self.state.ownership_gap
            && (!self.pending_groups.is_empty() || !self.unverifiable_pids.is_empty())
        {
            self.state.ownership_gap = true;
            if let Err(error) = self.persist() {
                errors.push(format!("cannot persist ownership gap: {error}"));
            }
        }
        let pending = std::mem::take(&mut self.pending_groups);
        for identity in pending {
            if let Err(error) = self.save_group(&identity) {
                self.pending_groups.push(identity);
                errors.push(error);
            }
        }
        // Discovery requires the adapter to be unreaped: it only
        // matches children by pid, so after wait() returns the pid could
        // belong to an unrelated process whose children must never enter
        // this task's cleanup table. Post-reap this function is a
        // reconcile of already-observed identities only.
        let leaders = if self.cli_reaped {
            Vec::new()
        } else {
            match crate::worker::backend::codex::descendant_group_leaders(
                &mut self.system,
                self.cli.pid,
            ) {
                Ok(leaders) => {
                    self.discovery_gap = false;
                    leaders
                }
                Err(error) => {
                    self.discovery_gap = true;
                    self.state.ownership_gap = true;
                    if let Err(persist) = self.persist() {
                        errors.push(format!("cannot persist ownership gap: {persist}"));
                    }
                    errors.push(error);
                    return Err(errors.join("; "));
                }
            }
        };
        for pid in leaders {
            if self.unverifiable_pids.contains(&pid) {
                continue;
            }
            let identity = match crate::process::query_process_start(pid) {
                Ok(Some(start_token)) => ProcessIdentity { pid, start_token },
                Ok(None) => {
                    // Observed but already unverifiable: the group can
                    // never be proven stopped, so the pid stays in the
                    // sticky set even if a later scan can read a token.
                    if self.unverifiable_pids.insert(pid) {
                        self.notice(format!(
                            "Antigravity descendant process group leader {pid} has no readable start identity; its exit cannot be proven"
                        ));
                    }
                    continue;
                }
                Err(error) => {
                    if self.unverifiable_pids.insert(pid) {
                        self.notice(format!(
                            "Antigravity descendant process group leader {pid} start identity could not be read: {error}"
                        ));
                    }
                    continue;
                }
            };
            if self.recorded.contains(&identity) {
                continue;
            }
            self.recorded.push(identity.clone());
            if let Err(error) = self.save_group(&identity) {
                self.pending_groups.push(identity);
                errors.push(error);
            }
        }
        // The persisted gap means the descendant set is unproven; it
        // clears only when every observed leader has a durable identity.
        // Once the adapter is reaped, a scan that failed while it was
        // alive can never be re-proven by reconcile — an empty post-reap
        // list is not evidence of coverage.
        let gap = !self.unverifiable_pids.is_empty()
            || !self.pending_groups.is_empty()
            || (self.cli_reaped && self.discovery_gap);
        if gap != self.state.ownership_gap {
            self.state.ownership_gap = gap;
            if let Err(error) = self.persist() {
                errors.push(format!("cannot persist ownership gap: {error}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    /// Idempotent save of a group leader identity: `save_process`
    /// serializes the record before it writes, so a failed write may
    /// have already appended the pid in memory; a retry must not append
    /// it again on disk or in the in-memory record.
    fn save_group(&mut self, identity: &ProcessIdentity) -> Result<(), String> {
        self.task
            .save_group(identity)
            .map_err(|error| format!("cannot persist Antigravity process group: {error}"))
    }

    /// Writes one received record to the task's `received/` content and,
    /// for raw `event` records, the event log line. The budget is checked
    /// against the true serialized bytes of every destination (envelope
    /// plus newline each) before anything is written, so a record never
    /// lands in one copy only. Crossing the budget marks
    /// `events_truncated` once and writes nothing; the caller still
    /// dispatches the message (permission replies, session checks) on a
    /// truncated log.
    fn save_received(
        &mut self,
        field: &str,
        value: &Value,
        log_line: Option<&Value>,
    ) -> Result<(), String> {
        if self.state.events_truncated {
            return Ok(());
        }
        let envelope = serde_json::to_vec(&json!({"field":field,"value":value}))
            .map_err(|error| error.to_string())?;
        let log_line = log_line
            .map(serde_json::to_vec)
            .transpose()
            .map_err(|error| error.to_string())?;
        let total = envelope.len() + 1 + log_line.as_ref().map_or(0, |line| line.len() + 1);
        if self.received_bytes + total > MAX_EVENTS {
            self.state.events_truncated = true;
            self.persist()?;
            self.notice(format!(
                "Antigravity persisted event log exceeds {MAX_EVENTS} bytes; further records are not written"
            ));
            return Ok(());
        }
        // The budget is committed before the writes so a later failure
        // cannot re-admit the stream; a write failure truncates it rather
        // than aborting permission replies or the turn end.
        self.received_bytes += total;
        if let Err(error) = self.task.save_received(field, value) {
            self.state.events_truncated = true;
            self.persist()?;
            self.notice(format!("could not record the ACP event: {error}"));
            return Ok(());
        }
        if let Some(line) = log_line
            && self
                .log
                .write_all(&line)
                .and_then(|()| self.log.write_all(b"\n"))
                .is_err()
        {
            self.state.events_truncated = true;
            self.persist()?;
            self.notice(
                "the Antigravity event log could not be written; further records are not persisted"
                    .into(),
            );
        }
        Ok(())
    }

    /// Decides whether a resolved exchange result ends the exchange.
    /// For a prompt, a reply that arrives while tool calls or permission
    /// requests are still open contradicts the observed turn ordering:
    /// it is kept as evidence but is not accepted as the turn end, and
    /// the exchange continues to the run deadline.
    async fn settle_reply(
        &mut self,
        prompt: bool,
        result: Result<Value, RpcError>,
    ) -> Result<Option<Result<Value, RpcError>>, String> {
        if prompt && self.open_activity() {
            self.notice(
                "Antigravity prompt reply arrived while tool calls or permission requests are still open; it is not accepted as the turn end"
                    .into(),
            );
            let evidence = match &result {
                Ok(value) => value.clone(),
                Err(error) => {
                    json!({"error": sanitize_error(&recordable_error(error).to_string())})
                }
            };
            self.save_received("premature_prompt_reply", &evidence, None)?;
            self.late_activity = true;
            return Ok(None);
        }
        if prompt && crate::worker::backend::pi::valid_terminal_answer("session/prompt", &result) {
            // Evidence is stamped and persisted at the observation
            // point, only for a VALID terminal frame: a success frame
            // without stopReason is malformed and proves nothing, just
            // as the exchange accounting already treats it. A later
            // abort, drop or failed finalizing write cannot erase a
            // received answer, and a failed write is surfaced in the
            // maintenance notes, never swallowed.
            self.settled = true;
            self.state.end_proof = Some(
                "the prompt's RPC response (result, cancellation or application error) ended the turn"
                    .into(),
            );
            if let Err(error) = self.persist() {
                self.notice(format!("end evidence persistence failed: {error}"));
            }
        }
        Ok(Some(result))
    }

    async fn event(&mut self, event: AcpEvent) -> Result<(), String> {
        let message = match event {
            AcpEvent::Message { value, .. } => value,
            // A reply for another request id: transport data, not a
            // session event, so it is not recorded or dispatched.
            AcpEvent::Reply { .. } => return Ok(()),
            AcpEvent::Closed(error) => {
                self.stream_close = Some(error.clone());
                return Err(error);
            }
        };
        let record = json!({"prompt": self.in_run, "message": message});
        self.save_received("event", &record, Some(&record))?;
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        // A notification bound to a different session id is foreign
        // traffic: logged above, never acted on. Requests are not covered
        // here — they are answered inside the request branch below (a
        // permission request from another session gets `cancelled`).
        if message.get("id").is_none()
            && let Some(other) = message
                .get("params")
                .and_then(|params| params.get("sessionId"))
                .and_then(Value::as_str)
            && self
                .session_id
                .as_deref()
                .is_some_and(|session| session != other)
        {
            self.notice("Antigravity update for a different session ignored".into());
            return Ok(());
        }
        if let Some(id) = message.get("id") {
            if method != "session/request_permission" {
                return self
                    .transport
                    .rpc
                    .send(&json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unsupported client method"}}))
                    .await;
            }
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            // A permission request is only answerable while the prompt it
            // belongs to is still open for this session: before the
            // session exists, for a foreign session id, or after the run
            // settled (finalizing and the queued drain included), it gets
            // a protocol `cancelled` reply and never reaches the frontend
            // as an answerable card.
            let bound = params.get("sessionId").and_then(Value::as_str);
            if !self.in_run
                || self.cancellation.is_some()
                || self.session_id.is_none()
                || bound != self.session_id.as_deref()
            {
                // A request for this session arriving after the turn
                // settled is late activity, not a clean end. The flag
                // is set before answering: once stdin is closed the
                // cancelled reply itself can no longer be written, and
                // that write failure must not hide the lateness.
                if bound == self.session_id.as_deref() {
                    self.late_activity = true;
                }
                self.transport
                    .rpc
                    .respond(id.clone(), json!({"outcome":{"outcome":"cancelled"}}))
                    .await?;
                self.notice(format!(
                    "Antigravity permission request answered cancelled ({})",
                    if self.session_id.is_none() {
                        "session not established"
                    } else if !self.in_run {
                        "turn already settled"
                    } else if self.cancellation.is_some() {
                        "cancellation in progress"
                    } else {
                        "different session"
                    }
                ));
                return Ok(());
            }
            if self.questions.len() >= MAX_QUESTIONS {
                return Err("too many pending Antigravity permission requests".into());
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
                        .or_else(|| params.pointer("/tool_call/title"))
                        .and_then(Value::as_str)
                        .unwrap_or("Antigravity permission request")
                        .into(),
                    details: params,
                },
            });
            if !self.runtime.has_frontend() || self.cancellation.is_some() {
                self.cancel(AntigravityTermination::NeedsInput).await?;
            }
            return Ok(());
        }
        let update = message.pointer("/params/update");
        if let Some(update) = update {
            let session_update = update.get("sessionUpdate").and_then(Value::as_str);
            // Assistant text or tool activity after the prompt settled proves
            // the reported turn end was premature: the result is marked
            // unfinished rather than delivered as clean.
            if self.settled
                && matches!(
                    session_update,
                    Some("agent_message_chunk")
                        | Some("tool_call")
                        | Some("tool_call_update")
                        | Some("user_message_chunk")
                )
            {
                self.late_activity = true;
            }
            if let Some(title) = (match session_update {
                Some("session_info_update") => update.get("title").and_then(Value::as_str),
                _ => None,
            }) && !title.is_empty()
            {
                self.state.session_title = Some(title.into());
            }
            if let Some(kind @ ("tool_call" | "tool_call_update")) = session_update {
                let id = update
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let status = update
                    .get("status")
                    .and_then(Value::as_str)
                    .and_then(crate::protocol::ToolStatus::parse);
                let finished = status.is_some_and(crate::protocol::ToolStatus::is_terminal);
                if kind == "tool_call" && !id.is_empty() && !finished {
                    self.open_tools.insert(id.clone());
                }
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
                        self.commands_observed = true;
                    }
                    if let Err(error) = self.record_groups() {
                        self.scan_error = Some(error.clone());
                        self.notice(format!(
                            "could not scan Antigravity process groups: {error}"
                        ));
                    }
                    if finished {
                        self.running_exec.remove(&id);
                    }
                }
                if finished && !id.is_empty() {
                    self.open_tools.remove(&id);
                }
            }
        }
        let frame = crate::worker::activity::Frame {
            message: &message,
            stamp: crate::worker::activity::Stamp::Prompt(self.in_run),
            binding: self.session_id.as_deref(),
        };
        if let Some(delta) = project(&mut self.tools, frame) {
            if let DisplayDelta::Text(text) = &delta {
                self.save_received("delivery_chunk", &Value::String(text.clone()), None)?;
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
                self.cancel(AntigravityTermination::Cancelled).await
            }
            WorkerControl::FrontendGone => {
                if self.questions.is_empty() {
                    Ok(())
                } else {
                    self.cancel(AntigravityTermination::NeedsInput).await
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
                self.notice("Antigravity worker does not accept steering or follow-up".into());
                Ok(())
            }
        }
    }

    async fn check_frontend(&mut self) -> Result<(), String> {
        if !self.runtime.has_frontend() {
            self.cancel(AntigravityTermination::NeedsInput).await?;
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

    fn outcome(&mut self, result: Result<Value, Failure>) -> AntigravityOutcome {
        let delivery = std::mem::take(&mut self.delivery);
        let (termination, stop_reason, error, protocol_error, usage, cancelled_before_dispatch) =
            match result {
                Ok(response) => {
                    let stop = response
                        .get("stopReason")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    // A stop reason that is absent or outside the known set
                    // cannot be declared a clean return.
                    let stop_error = match stop.as_deref() {
                    None => Some(
                        "Antigravity prompt response carried no stopReason; the turn is treated as unfinished"
                            .into(),
                    ),
                    Some(reason) => {
                        if matches!(
                            reason,
                            "end_turn"
                                | "max_tokens"
                                | "max_turn_requests"
                                | "refusal"
                                | "cancelled"
                        ) {
                            None
                        } else {
                            Some(format!(
                                "Antigravity prompt response carried unknown stopReason `{reason}`; the turn is treated as unfinished"
                            ))
                        }
                    }
                };
                    (
                        stop_termination(stop.as_deref(), self.cancellation),
                        stop,
                        stop_error,
                        None,
                        response.get("usage").and_then(usage_of),
                        false,
                    )
                }
                Err(Failure::Setup(error)) => (
                    AntigravityTermination::Failed,
                    None,
                    Some(error),
                    None,
                    None,
                    false,
                ),
                Err(Failure::CancelledBeforeDispatch) => (
                    AntigravityTermination::Cancelled,
                    None,
                    Some("cancelled before task dispatch".into()),
                    None,
                    None,
                    true,
                ),
                // A deleted session passes `session/resume` and fails at the
                // prompt, so the known causes are named for every request.
                Err(Failure::Rpc(error)) => (
                    error_termination(&error, self.cancellation),
                    None,
                    Some(match open_error(&error) {
                        Some(cause) => cause,
                        // The display form embeds remote `data`; the
                        // recordable copy carries only code and a
                        // URL-stripped message.
                        None => sanitize_error(&recordable_error(&error).to_string()),
                    }),
                    Some(recordable_error(&error)),
                    None,
                    false,
                ),
            };
        AntigravityOutcome {
            termination,
            cancellation_requested: self.cancellation,
            stop_reason,
            error,
            protocol_error,
            final_message: None,
            delivery: delivery.all,
            truncated: delivery.truncated,
            usage,
            cancelled_before_dispatch,
        }
    }
}

pub(crate) fn usage_of(usage: &Value) -> Option<WorkerUsage> {
    // A usage object that cannot even report the core counts carries no
    // evidence; absent optional fields stay zero.
    if !usage.is_object()
        || ["inputTokens", "outputTokens", "totalTokens"]
            .iter()
            .any(|key| usage.get(key).and_then(Value::as_u64).is_none())
    {
        return None;
    }
    let get = |key| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    Some(WorkerUsage {
        input_tokens: get("inputTokens"),
        output_tokens: get("outputTokens"),
        cache_read_input_tokens: get("cachedReadTokens"),
        cache_creation_input_tokens: get("cachedWriteTokens"),
        reasoning_tokens: get("thoughtTokens"),
        total_tokens: get("totalTokens"),
    })
}

pub(crate) fn stop_termination(
    stop_reason: Option<&str>,
    cancellation: Option<AntigravityTermination>,
) -> AntigravityTermination {
    match (stop_reason, cancellation) {
        (_, Some(intent)) => intent,
        (Some("cancelled"), None) => AntigravityTermination::Cancelled,
        (Some("end_turn" | "max_tokens" | "max_turn_requests" | "refusal"), None) => {
            AntigravityTermination::Returned
        }
        // Missing or unknown stop reasons cannot be declared a clean
        // return; they end as unaccounted terminations.
        _ => AntigravityTermination::Interrupted,
    }
}

pub(crate) fn error_termination(
    error: &RpcError,
    intent: Option<AntigravityTermination>,
) -> AntigravityTermination {
    match error {
        RpcError::Remote { .. } => AntigravityTermination::Failed,
        RpcError::Timeout { .. } => AntigravityTermination::Timeout,
        RpcError::Transport { message }
            if message == "Antigravity cancellation grace expired; closing CLI"
                || message == "cancelled before task dispatch" =>
        {
            intent.unwrap_or(AntigravityTermination::Interrupted)
        }
        RpcError::Transport { .. } => AntigravityTermination::Interrupted,
    }
}

pub(crate) fn make_result(request: &WorkRequest, outcome: &AntigravityOutcome) -> WorkResult {
    let status = if outcome.termination == AntigravityTermination::Failed {
        WorkStatus::Failed
    } else {
        WorkStatus::NeedsReview
    };
    let mut remaining = outcome.error.clone().into_iter().collect::<Vec<_>>();
    if outcome.termination != AntigravityTermination::Returned {
        remaining.push(format!(
            "Antigravity termination: {:?}; inspect the event log and native session before continuing",
            outcome.termination
        ));
    } else if let Some(stop) = outcome
        .stop_reason
        .as_deref()
        .filter(|stop| *stop != "end_turn")
    {
        remaining.push(format!("Antigravity stop reason: {stop}"));
    }
    if outcome.truncated {
        remaining.push("Antigravity delivery was truncated at 1 MiB".into());
    }
    let mut summary = outcome.delivery.clone();
    if summary.is_empty() {
        summary = "Antigravity returned no assistant text; inspect the event log".into();
    }
    WorkResult {
        task_id: request.task_id.clone(),
        status,
        summary,
        session_id: request.session.target_id(),
        usage: outcome.usage.clone(),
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
        let cli = spawn_group_leader();
        let dead = ProcessIdentity {
            pid: cli.pid(),
            start_token: cli.token(),
        };
        cli.terminate();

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
