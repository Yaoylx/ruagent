//! Grok worker through `grok agent stdio` (ACP). One process, one session and
//! one git worktree per task. A new task creates the worktree from its
//! baseline with `_x.ai/git/worktree/create_from_worktree_sync`
//! (`worktreeType: "git"`) and records its path before anything else; a
//! resume checks that the worktree still exists and that Grok still records
//! it for this session, then calls `session/resume`. The Grok-specific
//! fields relied on here are checked exactly; a mismatch fails the task with
//! the raw reply and the agent version, because Grok updates itself.
use crate::config::workers::WorkerProfile;
use crate::worker::acp::{AcpEvent, AcpTransport, RpcError};
use crate::worker::activity::{DisplayDelta, ToolCalls};
use crate::worker::runtime::{WorkerControl, WorkerLease};
use crate::worker::task::WorkTaskGuard;
use crate::worker::{
    CheckoutMode, WorkAgentError, WorkRequest, WorkResult, WorkStatus, WorkerEvent,
    WorkerEventSender, WorkerSession, WorkerUsage,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const WORKTREE_TIMEOUT: Duration = Duration::from_secs(300);
/// A cancelled prompt answered within milliseconds in tests against Grok
/// 1.0.92; the grace only bounds a Grok that stops answering.
const CANCEL_GRACE: Duration = Duration::from_secs(30);
const CLOSE_GRACE: Duration = Duration::from_secs(10);
const MAX_DELIVERY: usize = 1024 * 1024;
const MAX_EVENTS: usize = 8 * 1024 * 1024;
/// Newest activity entries kept; older ones are counted in `dropped`.
pub(crate) const MAX_ACTIVITY: usize = 100;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct GrokBinding {
    pub(crate) session_id: Uuid,
    /// The worktree's id in Grok's registry (`_x.ai/git/worktree/show`).
    pub(crate) worktree_id: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GrokPhase {
    #[default]
    Opening,
    Running,
    Cancelling,
    Finalizing,
    Finished,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GrokTermination {
    Returned,
    Cancelled,
    Timeout,
    Interrupted,
    Failed,
}

/// One finished tool call that matters for review, in completion order.
/// `seq` grows by one per entry over the whole task, so a test command can
/// be compared with the last file edit even after older entries are dropped.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum GrokActivity {
    /// A shell command (`rawOutput.type == "Bash"`).
    Command {
        seq: u64,
        command: String,
        exit_code: Option<i64>,
        timed_out: bool,
        current_dir: String,
    },
    /// A file write or edit made with Grok's edit tools. Files changed by a
    /// shell command appear only as that command.
    Edit { seq: u64, paths: Vec<String> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct GrokOutcome {
    /// Cancellation accepted before any prompt was dispatched: the
    /// native side provably never ran a turn — typed proof, never
    /// inferred from transport strings.
    #[serde(default)]
    pub(crate) cancelled_before_dispatch: bool,
    pub(crate) termination: GrokTermination,
    pub(crate) cancellation_requested: Option<GrokTermination>,
    pub(crate) stop_reason: Option<String>,
    pub(crate) cancellation_category: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) final_message: Option<String>,
    pub(crate) truncated: bool,
}

/// The display conversion of one Grok frame, shared verbatim by the
/// live dispatch below and the lookback replay of the persisted log:
/// only in-prompt notifications convert, server requests never do, the
/// notification must carry a string session id exactly equal to the
/// task's own — `None` never matches — and only the exact method
/// `session/update` reaches the conversion; `_x.ai/session_notification`
/// and everything else feeds the delivery record, never the display and
/// never the tool state.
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
    let bound = frame
        .message
        .pointer("/params/sessionId")
        .and_then(serde_json::Value::as_str)?;
    if Some(bound) != frame.binding {
        return None;
    }
    if frame
        .message
        .get("method")
        .and_then(serde_json::Value::as_str)
        != Some("session/update")
    {
        return None;
    }
    let update = frame.message.pointer("/params/update")?;
    crate::worker::activity::display_delta(tools, update)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct GrokTaskRecord {
    pub(crate) binding: Option<GrokBinding>,
    /// `_meta.agentVersion` of `initialize`.
    pub(crate) agent_version: Option<String>,
    pub(crate) phase: GrokPhase,
    /// No live process is attributed to this run. Set when a run ends with
    /// the grok process exited and, only if a session was actually opened,
    /// `session/close` successful — and also when the process never spawned
    /// (spawn failure) or by `/worker recover`, whose verdict may rest on a
    /// prior confirmation or a reboot rather than any exit observation. It
    /// never covers processes the grok process may itself have spawned.
    pub(crate) cleanup_confirmed: bool,
    pub(crate) outcome: Option<GrokOutcome>,
    /// Why this invocation's turn is KNOWN to be over — see
    /// `pi_worker::PiTaskRecord::end_proof`; same meaning here. Never
    /// copied by `next_run`.
    #[serde(default)]
    pub(crate) end_proof: Option<String>,
    pub(crate) activity: Vec<GrokActivity>,
    /// Activity entries dropped beyond `MAX_ACTIVITY`.
    pub(crate) activity_dropped: u64,
    /// Finished execute or edit calls whose frames did not have the shape
    /// above; the event log has them.
    pub(crate) activity_unparsed: u64,
    pub(crate) event_log: Option<PathBuf>,
    pub(crate) events_truncated: bool,
}

impl GrokTaskRecord {
    pub(crate) fn next_run(&self) -> Self {
        Self {
            binding: self.binding.clone(),
            // Admission may fail before run() starts; keep the source proof
            // until a new process is spawned.
            cleanup_confirmed: self.cleanup_confirmed,
            ..Self::default()
        }
    }
}

/// Builds the activity record from tool frames. Only a frame with
/// `status: "completed"` adds an entry: running frames carry a placeholder
/// `exit_code` of 0, and a command that exits non-zero still completes.
#[derive(Default)]
pub(crate) struct ActivityLog {
    pub(crate) entries: Vec<GrokActivity>,
    pub(crate) dropped: u64,
    pub(crate) unparsed: u64,
    next_seq: u64,
    pending: HashMap<String, PendingTool>,
}

#[derive(Default)]
struct PendingTool {
    edit: bool,
    execute: bool,
    paths: Vec<String>,
}

impl ActivityLog {
    /// Folds one `tool_call` or `tool_call_update`.
    pub(crate) fn observe(&mut self, update: &Value) {
        let Some(id) = update.get("toolCallId").and_then(Value::as_str) else {
            return;
        };
        let pending = self.pending.entry(id.to_owned()).or_default();
        let kind = update.get("kind").and_then(Value::as_str);
        let tool_kind = update
            .pointer("/_meta/x.ai~1tool/kind")
            .and_then(Value::as_str);
        if kind == Some("edit") || matches!(tool_kind, Some("write" | "edit")) {
            pending.edit = true;
        }
        if kind == Some("execute") || tool_kind == Some("execute") {
            pending.execute = true;
        }
        for path in update
            .get("locations")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|location| location.get("path").and_then(Value::as_str))
        {
            if !pending.paths.iter().any(|known| known == path) {
                pending.paths.push(path.to_owned());
            }
        }
        match update.get("status").and_then(Value::as_str) {
            Some("completed") => {}
            Some("failed") => {
                self.pending.remove(id);
                return;
            }
            _ => return,
        }
        let pending = self.pending.remove(id).unwrap_or_default();
        let raw = update.get("rawOutput");
        let entry = if raw.and_then(|raw| raw.get("type")).and_then(Value::as_str) == Some("Bash") {
            raw.and_then(command_entry)
        } else if pending.edit {
            (!pending.paths.is_empty()).then_some(Entry::Edit(pending.paths))
        } else if pending.execute {
            None
        } else {
            // Reads, searches and listings are not recorded.
            return;
        };
        match entry {
            Some(entry) => self.push(entry),
            None => self.unparsed += 1,
        }
    }

    fn push(&mut self, entry: Entry) {
        self.next_seq += 1;
        let seq = self.next_seq;
        self.entries.push(match entry {
            Entry::Command {
                command,
                exit_code,
                timed_out,
                current_dir,
            } => GrokActivity::Command {
                seq,
                command,
                exit_code,
                timed_out,
                current_dir,
            },
            Entry::Edit(paths) => GrokActivity::Edit { seq, paths },
        });
        if self.entries.len() > MAX_ACTIVITY {
            self.entries.remove(0);
            self.dropped += 1;
        }
    }
}

enum Entry {
    Command {
        command: String,
        exit_code: Option<i64>,
        timed_out: bool,
        current_dir: String,
    },
    Edit(Vec<String>),
}

fn command_entry(raw: &Value) -> Option<Entry> {
    let exit_code = match raw.get("exit_code")? {
        Value::Null => None,
        value => Some(value.as_i64()?),
    };
    Some(Entry::Command {
        command: raw.get("command")?.as_str()?.to_owned(),
        exit_code,
        timed_out: raw.get("timed_out")?.as_bool()?,
        current_dir: raw.get("current_dir")?.as_str()?.to_owned(),
    })
}

/// Assistant text of the prompt. `_x.ai/session_notification` with
/// `response_completed` ends each model response; the delivery is the text
/// of the last one.
#[derive(Default)]
pub(crate) struct Delivery {
    current: String,
    last_completed: Option<String>,
    pub(crate) boundaries: usize,
    pub(crate) truncated: bool,
}

impl Delivery {
    pub(crate) fn push(&mut self, text: &str) {
        let mut count = text
            .len()
            .min(MAX_DELIVERY.saturating_sub(self.current.len()));
        while !text.is_char_boundary(count) {
            count -= 1;
        }
        self.current.push_str(&text[..count]);
        self.truncated |= count < text.len();
    }

    pub(crate) fn complete(&mut self) {
        self.last_completed = Some(std::mem::take(&mut self.current));
        self.boundaries += 1;
    }

    pub(crate) fn final_text(&self) -> Option<String> {
        if self.current.is_empty() {
            self.last_completed.clone().filter(|text| !text.is_empty())
        } else {
            Some(self.current.clone())
        }
    }
}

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

const CANCEL_EXPIRED: &str = "Grok cancellation grace expired; closing the process";
const CANCELLED_BEFORE_DISPATCH: &str = "cancelled before task dispatch";

struct Execution<'a> {
    request: &'a WorkRequest,
    task: &'a mut WorkTaskGuard,
    state: GrokTaskRecord,
    transport: AcpTransport,
    lease: &'a mut WorkerLease,
    events: WorkerEventSender,
    log: File,
    log_bytes: usize,
    in_prompt: bool,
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
    session_open: bool,
    delivery: Delivery,
    activity: ActivityLog,
    tools: ToolCalls,
    cancellation: Option<GrokTermination>,
    cancel_deadline: Option<Instant>,
    permission_requests: usize,
    worktree: Option<PathBuf>,
}

pub(crate) async fn run(
    request: &WorkRequest,
    profile: &WorkerProfile,
    task: &mut WorkTaskGuard,
    lease: &mut WorkerLease,
    events: WorkerEventSender,
    timeout: Duration,
) -> Result<WorkResult, WorkAgentError> {
    let WorkerProfile::Grok { command } = profile else {
        return Err(WorkAgentError::Configuration(
            "expected a Grok worker profile".into(),
        ));
    };
    if request.checkout_mode != CheckoutMode::Worktree {
        return Err(WorkAgentError::Configuration(
            "Grok works only in its own git worktree".into(),
        ));
    }
    let mut state = match task.backend() {
        Some(crate::worker::task::BackendState::Grok(state)) => state.as_ref().clone(),
        _ => Default::default(),
    };
    match (&state.binding, &request.session) {
        (Some(_), WorkerSession::Resume { .. }) => {
            let path = request.session_cwd.as_deref().ok_or_else(|| {
                WorkAgentError::Configuration("Grok resume has no worktree path".into())
            })?;
            existing_worktree(path).map_err(WorkAgentError::Configuration)?;
        }
        (None, WorkerSession::New { .. }) => {}
        (None, WorkerSession::Resume { .. }) => {
            return Err(WorkAgentError::Configuration(
                "resume has no Grok session binding".into(),
            ));
        }
        (Some(_), WorkerSession::New { .. }) => {
            return Err(WorkAgentError::Configuration(
                "a Grok session binding can only be resumed".into(),
            ));
        }
    }
    let event_log = task.event_log_path(crate::worker::Backend::Grok);
    let log = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&event_log)
        .map_err(|error| {
            WorkAgentError::Configuration(format!("cannot create Grok event log: {error}"))
        })?;
    state.event_log = Some(event_log);
    state.phase = GrokPhase::Opening;
    state.cleanup_confirmed = false;
    task.set_backend(crate::worker::task::BackendState::Grok(Box::new(
        state.clone(),
    )))
    .map_err(|error| WorkAgentError::Protocol(error.to_string()))?;
    let args = ["agent", "--no-leader", "--always-approve", "stdio"].map(String::from);
    let mut transport = match AcpTransport::spawn(command, &args, &request.cwd, &Default::default())
    {
        Ok(transport) => transport,
        Err(error) => {
            state.cleanup_confirmed = true;
            task.set_backend(crate::worker::task::BackendState::Grok(Box::new(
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
                "Grok process {pid} exited before its start time was read"
            )),
            Err(error) => Err(format!(
                "cannot read Grok process {pid} start time: {error}"
            )),
        },
        None => Err("Grok has no process id after spawn".to_owned()),
    }
    .and_then(|identity| {
        task.save_process(identity)
            .map_err(|error| format!("cannot persist Grok process identity: {error}"))
    });
    if let Err(error) = spawned {
        return Err(WorkAgentError::Launch(
            match transport.close(Duration::from_secs(5)).await {
                Ok(()) => error,
                Err(close) => format!("{error}; Grok close was not confirmed: {close}"),
            },
        ));
    }
    let mut execution = Execution {
        request,
        task,
        state,
        transport,
        lease,
        events,
        log,
        log_bytes: 0,
        in_prompt: false,
        turn_dispatched: false,
        turn_answered: false,
        unanswered: 0,
        session_open: false,
        delivery: Delivery::default(),
        activity: ActivityLog::default(),
        tools: ToolCalls::default(),
        cancellation: None,
        cancel_deadline: None,
        permission_requests: 0,
        worktree: None,
    };
    let result = execution.perform(timeout).await;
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
    execution.lease.close_controls();
    execution.state.phase = GrokPhase::Finalizing;
    let finalizing_error = execution.persist().err();
    let closed = if execution.session_open {
        execution.close_session().await
    } else {
        Ok(())
    };
    let exited = execution.transport.close(CLOSE_GRACE).await;
    execution.state.cleanup_confirmed = closed.is_ok() && exited.is_ok();
    let usage = result
        .as_ref()
        .ok()
        .and_then(|response| response.pointer("/_meta/usage"))
        .and_then(|usage| serde_json::from_value::<WorkerUsage>(usage.clone()).ok());
    let mut outcome = execution.outcome(result);
    for error in [
        finalizing_error.map(|error| format!("could not persist finalizing phase: {error}")),
        closed.err(),
        exited.err(),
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
    execution.state.activity = std::mem::take(&mut execution.activity.entries);
    execution.state.activity_dropped = execution.activity.dropped;
    execution.state.activity_unparsed = execution.activity.unparsed;
    let result = make_result(
        request,
        &outcome,
        &execution.state,
        execution.permission_requests,
        execution.worktree.clone(),
        usage,
    );
    execution.state.outcome = Some(outcome);
    execution.state.phase = GrokPhase::Finished;
    execution.log.sync_all().map_err(|error| {
        WorkAgentError::Protocol(format!("cannot sync Grok event log: {error}"))
    })?;
    execution.persist().map_err(WorkAgentError::Protocol)?;
    Ok(result)
}

/// The worktree of a resumed task must still be the directory it was.
fn existing_worktree(path: &Path) -> Result<(), String> {
    let canonical = fs::canonicalize(path).map_err(|error| {
        format!(
            "worktree {} no longer exists ({error}); start a new task with work_agent",
            path.display()
        )
    })?;
    if canonical != path || !canonical.is_dir() {
        return Err(format!(
            "worktree {} is not the recorded directory; start a new task with work_agent",
            path.display()
        ));
    }
    Ok(())
}

/// The reply of `create_from_worktree_sync`, as observed for Grok 1.0.92:
/// `{"result": {"status": "created", "worktreePath", "commit",
/// "copiedChanges": {...}, "strategy": {"resolvedStrategy": "git"}}}`.
fn created_worktree(reply: &Value, baseline: &str, project_root: &Path) -> Result<PathBuf, String> {
    let created = reply.get("result").ok_or("reply has no result")?;
    if created.get("status").and_then(Value::as_str) != Some("created") {
        return Err("status is not \"created\"".into());
    }
    if created.get("commit").and_then(Value::as_str) != Some(baseline) {
        return Err("commit is not the baseline".into());
    }
    if created
        .pointer("/strategy/resolvedStrategy")
        .and_then(Value::as_str)
        != Some("git")
    {
        return Err("resolved strategy is not \"git\"".into());
    }
    let copied = created
        .get("copiedChanges")
        .and_then(Value::as_object)
        .ok_or("copiedChanges is missing")?;
    for (name, value) in copied {
        let clean = match value {
            Value::Number(number) => number.as_u64() == Some(0),
            Value::Array(items) => items.is_empty(),
            _ => false,
        };
        if !clean {
            return Err(format!("copiedChanges.{name} is not empty"));
        }
    }
    let path = created
        .get("worktreePath")
        .and_then(Value::as_str)
        .ok_or("worktreePath is missing")?;
    let path = fs::canonicalize(path).map_err(|error| format!("worktreePath {path}: {error}"))?;
    if !path.is_dir() || path.starts_with(project_root) {
        return Err(format!(
            "worktreePath {} is not a directory outside the project",
            path.display()
        ));
    }
    Ok(path)
}

/// The reply of `_x.ai/git/worktree/show`: the registry row of `path`, made
/// for `session_id`, still alive. Returns the registry id.
fn registered_worktree(reply: &Value, path: &Path, session_id: Uuid) -> Result<String, String> {
    let row = reply.get("result").ok_or("reply has no result")?;
    if row.get("path").and_then(Value::as_str) != path.to_str() {
        return Err("registered path differs".into());
    }
    if row.get("session_id").and_then(Value::as_str) != Some(session_id.to_string().as_str()) {
        return Err("registered session differs".into());
    }
    if row.get("status").and_then(Value::as_str) != Some("alive") {
        return Err("registry status is not \"alive\"".into());
    }
    row.get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "registry id is missing".into())
}

impl Execution<'_> {
    fn persist(&mut self) -> Result<(), String> {
        self.task
            .set_backend(crate::worker::task::BackendState::Grok(Box::new(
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

    /// A Grok reply that does not have the shape this module expects.
    fn unexpected(&self, method: &str, problem: String, reply: &Value) -> Failure {
        Failure::Setup(format!(
            "Grok {} {method}: {problem}; reply: {reply}",
            self.state
                .agent_version
                .as_deref()
                .unwrap_or("<unknown version>")
        ))
    }

    async fn perform(&mut self, timeout: Duration) -> Result<Value, Failure> {
        let init = self
            .exchange(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
                    "clientInfo": {"name": "ruagent", "version": env!("CARGO_PKG_VERSION")}
                }),
                REQUEST_TIMEOUT,
            )
            .await?;
        self.state.agent_version = init
            .pointer("/_meta/agentVersion")
            .and_then(Value::as_str)
            .map(str::to_owned);
        self.persist().map_err(Failure::Setup)?;
        if init.get("protocolVersion") != Some(&json!(1)) {
            return Err(self.unexpected("initialize", "protocolVersion is not 1".into(), &init));
        }
        if init
            .pointer("/agentCapabilities/sessionCapabilities/resume")
            .is_none()
        {
            return Err(self.unexpected(
                "initialize",
                "sessionCapabilities.resume is missing".into(),
                &init,
            ));
        }
        let session_id = self.request.session.target_id();
        let session = session_id.to_string();
        match &self.request.session {
            WorkerSession::New { .. } => {
                let baseline = self
                    .request
                    .baseline
                    .as_ref()
                    .ok_or_else(|| Failure::Setup("new Grok task has no baseline".into()))?
                    .snapshot
                    .commit_id
                    .clone();
                let method = "_x.ai/git/worktree/create_from_worktree_sync";
                let created = self
                    .exchange(
                        method,
                        json!({
                            "sourceWorktreePath": self.request.cwd,
                            "newSessionId": session,
                            "gitRef": baseline,
                            "worktreeType": "git"
                        }),
                        WORKTREE_TIMEOUT,
                    )
                    .await?;
                let path = created_worktree(&created, &baseline, &self.request.cwd)
                    .map_err(|problem| self.unexpected(method, problem, &created))?;
                let worktree_id = self.registry_id(&path, session_id).await?;
                self.state.binding = Some(GrokBinding {
                    session_id,
                    worktree_id,
                });
                self.task
                    .save_grok_worktree(&path, &self.state)
                    .map_err(|error| {
                        Failure::Setup(format!(
                            "cannot record worktree {}: {error}",
                            path.display()
                        ))
                    })?;
                self.worktree = Some(path.clone());
                let opened = self
                    .exchange(
                        "session/new",
                        json!({"cwd": path, "mcpServers": [], "_meta": {"sessionId": session, "yoloMode": true}}),
                        REQUEST_TIMEOUT,
                    )
                    .await?;
                if opened.get("sessionId").and_then(Value::as_str) != Some(session.as_str()) {
                    return Err(self.unexpected(
                        "session/new",
                        "sessionId differs".into(),
                        &opened,
                    ));
                }
            }
            WorkerSession::Resume { .. } => {
                let path = self
                    .request
                    .session_cwd
                    .clone()
                    .ok_or_else(|| Failure::Setup("Grok resume has no worktree path".into()))?;
                let worktree_id = self.registry_id(&path, session_id).await?;
                if self
                    .state
                    .binding
                    .as_ref()
                    .is_some_and(|binding| binding.worktree_id != worktree_id)
                {
                    return Err(Failure::Setup(format!(
                        "Grok registry id of {} changed; start a new task with work_agent",
                        path.display()
                    )));
                }
                self.worktree = Some(path.clone());
                let opened = self
                    .exchange(
                        "session/resume",
                        json!({"sessionId": session, "cwd": path, "mcpServers": [], "_meta": {"yoloMode": true}}),
                        REQUEST_TIMEOUT,
                    )
                    .await?;
                if opened.pointer("/_meta/sessionId").and_then(Value::as_str)
                    != Some(session.as_str())
                {
                    return Err(self.unexpected(
                        "session/resume",
                        "_meta.sessionId differs".into(),
                        &opened,
                    ));
                }
            }
        }
        self.session_open = true;
        let _ = self.events.send(WorkerEvent::Started {
            task_id: self.request.task_id.clone(),
            session_id: session.clone(),
        });
        if self.cancellation.is_some() {
            return Err(Failure::CancelledBeforeDispatch);
        }
        self.state.phase = GrokPhase::Running;
        self.persist().map_err(Failure::Setup)?;
        if let Some(hash) = &self.request.rules_hash {
            self.task
                .save_delivered_rules_hash(hash)
                .map_err(|error| Failure::Setup(error.to_string()))?;
        }
        let _ = self.events.send(WorkerEvent::Prompt {
            task_id: self.request.task_id.clone(),
            prompt: self.request.prompt.clone(),
        });
        self.in_prompt = true;
        self.turn_dispatched = true;
        let response = self
            .exchange(
                "session/prompt",
                json!({"sessionId": session, "prompt": [{"type": "text", "text": self.request.prompt}]}),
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

    async fn registry_id(&mut self, path: &Path, session_id: Uuid) -> Result<String, Failure> {
        let method = "_x.ai/git/worktree/show";
        let shown = self
            .exchange(method, json!({"idOrPath": path}), REQUEST_TIMEOUT)
            .await?;
        registered_worktree(&shown, path, session_id)
            .map_err(|problem| self.unexpected(method, problem, &shown))
    }

    async fn close_session(&mut self) -> Result<(), String> {
        let params = json!({"sessionId": self.request.session.target_id()});
        self.write_log(
            json!({"prompt": false, "sent": {"method": "session/close", "params": params}}),
        )?;
        let reply = self
            .transport
            .rpc
            .request("session/close", params, REQUEST_TIMEOUT)
            .await;
        self.log_reply("session/close", &reply)?;
        let reply = reply.map_err(|error| format!("Grok session/close failed: {error}"))?;
        if reply
            .pointer("/_meta/x.ai~1closeOutcome")
            .and_then(Value::as_str)
            != Some("closed")
        {
            return Err(format!(
                "Grok session/close did not report closeOutcome \"closed\": {reply}"
            ));
        }
        self.session_open = false;
        Ok(())
    }

    async fn exchange(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let rpc = self.transport.rpc.clone();
        self.write_log(
            json!({"prompt": self.in_prompt, "sent": {"method": method, "params": params}}),
        )?;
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
        loop {
            let grace = self
                .cancel_deadline
                .unwrap_or_else(|| Instant::now() + timeout + Duration::from_secs(1));
            tokio::select! {
                _ = tokio::time::sleep_until(run_deadline), if prompt && self.cancellation.is_none() => {
                    self.cancel(GrokTermination::Timeout).await?;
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
                    self.log_reply(method, &result)?;
                    return result;
                }
                event = self.transport.events.recv() => self.event(event.ok_or("ACP event stream closed")?).await?,
                control = self.lease.receiver.recv() => {
                    if let Some(control) = control { self.control(control).await?; }
                }
                _ = tokio::time::sleep_until(grace), if self.cancel_deadline.is_some() => {
                    return Err(CANCEL_EXPIRED.into());
                }
            }
        }
    }

    /// Appends one line to the event log: a frame from Grok (`message`), a
    /// request or notification sent to it (`sent`), or the reply to a sent
    /// request (`reply`, with the result or the error text).
    fn write_log(&mut self, record: Value) -> Result<(), String> {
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
        Ok(())
    }

    fn log_reply(&mut self, method: &str, reply: &Result<Value, RpcError>) -> Result<(), String> {
        let reply = match reply {
            Ok(result) => json!({"method": method, "result": result}),
            Err(error) => json!({"method": method, "error": error.to_string()}),
        };
        self.write_log(json!({"prompt": self.in_prompt, "reply": reply}))
    }

    async fn event(&mut self, event: AcpEvent) -> Result<(), String> {
        let message = match event {
            AcpEvent::Message { value, .. } => value,
            AcpEvent::Closed(error) => return Err(error),
            // Replies stay off the event channel for this peer.
            AcpEvent::Reply { .. } => return Err("unexpected ACP reply event".into()),
        };
        self.write_log(json!({"prompt": self.in_prompt, "message": message}))?;
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        if let Some(id) = message.get("id") {
            // yoloMode approves tools inside Grok; a permission request is
            // unexpected and is refused rather than approved here.
            let reply = if method == "session/request_permission" {
                self.permission_requests += 1;
                self.notice("Grok asked for a permission; refused".into());
                json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}})
            } else {
                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unsupported client method"}})
            };
            self.write_log(json!({"prompt": self.in_prompt, "sent": reply}))?;
            return self.transport.rpc.send(&reply).await;
        }
        let session = self.request.session.target_id().to_string();
        // The activity record tracks the wire exactly like the display
        // conversion does — the same gate, applied to the update frame.
        let gated = self.in_prompt
            && message.pointer("/params/sessionId").and_then(Value::as_str)
                == Some(session.as_str());
        if gated
            && method == "session/update"
            && let Some(update) = message.pointer("/params/update")
            && matches!(
                update.get("sessionUpdate").and_then(Value::as_str),
                Some("tool_call" | "tool_call_update")
            )
        {
            self.activity.observe(update);
        }
        if gated
            && method == "_x.ai/session_notification"
            && message
                .pointer("/params/update/sessionUpdate")
                .and_then(Value::as_str)
                == Some("response_completed")
        {
            self.delivery.complete();
        }
        let frame = crate::worker::activity::Frame {
            message: &message,
            stamp: crate::worker::activity::Stamp::Prompt(self.in_prompt),
            binding: Some(&session),
        };
        if let Some(delta) = project(&mut self.tools, frame) {
            if let DisplayDelta::Text(text) = &delta {
                self.delivery.push(text);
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
                self.cancel(GrokTermination::Cancelled).await
            }
            // Grok asks nothing of the user here, so a closed frontend leaves
            // nothing to cancel.
            WorkerControl::FrontendGone => Ok(()),
            WorkerControl::Answer { .. } => {
                self.notice("Grok has no pending input request".into());
                Ok(())
            }
            WorkerControl::Steer(_) | WorkerControl::FollowUp(_) => {
                self.notice("Grok worker does not accept steering or follow-up".into());
                Ok(())
            }
        }
    }

    async fn cancel(&mut self, reason: GrokTermination) -> Result<(), String> {
        if self.cancellation.is_none() {
            self.cancellation = Some(reason);
            self.state.phase = GrokPhase::Cancelling;
            self.persist()?;
        }
        if self.in_prompt && self.cancel_deadline.is_none() {
            self.cancel_deadline = Some(Instant::now() + CANCEL_GRACE);
            let params = json!({"sessionId": self.request.session.target_id()});
            self.write_log(
                json!({"prompt": true, "sent": {"method": "session/cancel", "params": params}}),
            )?;
            self.transport.rpc.notify("session/cancel", params).await?;
        }
        Ok(())
    }

    fn outcome(&mut self, result: Result<Value, Failure>) -> GrokOutcome {
        let final_message = self.delivery.final_text();
        let (termination, stop_reason, cancellation_category, error, cancelled_before_dispatch) =
            match result {
                Ok(response) => {
                    let stop = response
                        .get("stopReason")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let category = response
                        .pointer("/_meta/cancellationCategory")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    match returned_termination(
                        stop.as_deref(),
                        self.delivery.boundaries,
                        self.cancellation,
                    ) {
                        Ok(termination) => (termination, stop, category, None, false),
                        Err(problem) => (
                            GrokTermination::Failed,
                            stop,
                            category,
                            Some(format!(
                                "Grok {} {problem}: {response}",
                                self.state
                                    .agent_version
                                    .as_deref()
                                    .unwrap_or("<unknown version>")
                            )),
                            false,
                        ),
                    }
                }
                Err(Failure::Setup(error)) => {
                    (GrokTermination::Failed, None, None, Some(error), false)
                }
                Err(Failure::CancelledBeforeDispatch) => (
                    GrokTermination::Cancelled,
                    None,
                    Some("cancelled before task dispatch".into()),
                    None,
                    true,
                ),
                Err(Failure::Rpc(error)) => {
                    let termination = match &error {
                        RpcError::Remote { .. } => GrokTermination::Failed,
                        RpcError::Timeout { .. } => GrokTermination::Timeout,
                        RpcError::Transport { message }
                            if message == CANCEL_EXPIRED
                                || message == CANCELLED_BEFORE_DISPATCH =>
                        {
                            self.cancellation.unwrap_or(GrokTermination::Interrupted)
                        }
                        RpcError::Transport { .. } => GrokTermination::Interrupted,
                    };
                    (termination, None, None, Some(error.to_string()), false)
                }
            };
        GrokOutcome {
            termination,
            cancellation_requested: self.cancellation,
            stop_reason,
            cancellation_category,
            error,
            final_message,
            truncated: self.delivery.truncated,
            cancelled_before_dispatch,
        }
    }
}

/// How a prompt that Grok answered ended. `boundaries` counts the
/// `response_completed` notifications: a normal end without any leaves the
/// delivery undelimited, which means Grok changed its protocol.
fn returned_termination(
    stop: Option<&str>,
    boundaries: usize,
    cancellation: Option<GrokTermination>,
) -> Result<GrokTermination, String> {
    match stop {
        Some("cancelled") => Ok(cancellation.unwrap_or(GrokTermination::Cancelled)),
        Some("end_turn") if boundaries == 0 => Err(
            "ended the turn without any response_completed notification; the delivery cannot be delimited"
                .into(),
        ),
        Some(_) => Ok(GrokTermination::Returned),
        None => Err("answered session/prompt without a stopReason".into()),
    }
}

fn make_result(
    request: &WorkRequest,
    outcome: &GrokOutcome,
    state: &GrokTaskRecord,
    permission_requests: usize,
    worktree: Option<PathBuf>,
    usage: Option<WorkerUsage>,
) -> WorkResult {
    let status = if outcome.termination == GrokTermination::Failed {
        WorkStatus::Failed
    } else {
        WorkStatus::NeedsReview
    };
    let mut remaining = outcome.error.clone().into_iter().collect::<Vec<_>>();
    if outcome.termination != GrokTermination::Returned {
        remaining.push(format!(
            "Grok termination: {:?}; inspect the event log and the worktree before continuing",
            outcome.termination
        ));
    } else if let Some(stop) = outcome
        .stop_reason
        .as_deref()
        .filter(|stop| *stop != "end_turn")
    {
        remaining.push(format!("Grok stop reason: {stop}"));
    }
    if outcome.truncated {
        remaining.push("Grok delivery was truncated at 1 MiB".into());
    }
    if permission_requests > 0 {
        remaining.push(format!(
            "Grok asked for {permission_requests} permission(s), which were refused"
        ));
    }
    if state.activity_dropped > 0 || state.activity_unparsed > 0 {
        remaining.push(format!(
            "Activity record: {} older entries dropped, {} tool frames unparsed; the event log has them",
            state.activity_dropped, state.activity_unparsed
        ));
    }
    WorkResult {
        task_id: request.task_id.clone(),
        status,
        summary: outcome
            .final_message
            .clone()
            .unwrap_or_else(|| "Grok returned no assistant text; inspect the event log".into()),
        session_id: request.session.target_id(),
        usage,
        changed_files: None,
        tests: None,
        remaining_issues: remaining,
        worktree_path: worktree,
    }
}

const MAX_TAIL_ENTRIES: usize = 20;
const MAX_TAIL_PATHS: usize = 20;

fn not_ok(exit_code: Option<i64>, timed_out: bool) -> bool {
    exit_code != Some(0) || timed_out
}

/// The activity audit summary: counts over the whole log plus the verbatim
/// tail from the last edit (bounded), so verification can answer "did the
/// tests run after the last edit" without reading the full log.
pub(crate) fn activity_summary(entries: &[GrokActivity], dropped: u64, unparsed: u64) -> Value {
    let commands = entries
        .iter()
        .filter(|entry| matches!(entry, GrokActivity::Command { .. }))
        .count();
    let edits = entries
        .iter()
        .filter(|entry| matches!(entry, GrokActivity::Edit { .. }))
        .count();
    let last_edit = entries
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, entry)| match entry {
            GrokActivity::Edit { seq, .. } => Some((index, *seq)),
            _ => None,
        });
    let last_edit_seq = last_edit.map(|(_, seq)| seq);
    let after_last_edit = |seq: u64| last_edit_seq.is_none_or(|last| seq > last);
    let commands_after_last_edit = entries
        .iter()
        .filter(|entry| match entry {
            GrokActivity::Command { seq, .. } => after_last_edit(*seq),
            _ => false,
        })
        .count();
    let not_ok_after_last_edit = entries
        .iter()
        .filter(|entry| match entry {
            GrokActivity::Command {
                seq,
                exit_code,
                timed_out,
                ..
            } => after_last_edit(*seq) && not_ok(*exit_code, *timed_out),
            _ => false,
        })
        .count();
    let tail_start = match last_edit {
        Some((position, _)) if entries.len() - position <= MAX_TAIL_ENTRIES => position,
        _ => entries.len().saturating_sub(MAX_TAIL_ENTRIES),
    };
    let before_tail_not_ok = entries[..tail_start]
        .iter()
        .filter(|entry| match entry {
            GrokActivity::Command {
                exit_code,
                timed_out,
                ..
            } => not_ok(*exit_code, *timed_out),
            _ => false,
        })
        .count();
    let mut tail = Vec::new();
    for entry in &entries[tail_start..] {
        tail.push(match entry {
            GrokActivity::Edit { seq, paths } => {
                if paths.len() > MAX_TAIL_PATHS {
                    json!({
                        "kind": "edit",
                        "seq": seq,
                        "paths": paths[..MAX_TAIL_PATHS],
                        "paths_omitted": paths.len() - MAX_TAIL_PATHS,
                    })
                } else {
                    json!({"kind": "edit", "seq": seq, "paths": paths})
                }
            }
            GrokActivity::Command {
                seq,
                command,
                exit_code,
                timed_out,
                current_dir,
            } => {
                let (command_text, truncated) = truncate_command(command);
                let mut item = json!({
                    "kind": "command",
                    "seq": seq,
                    "command": command_text,
                    "exit_code": exit_code,
                    "timed_out": timed_out,
                    "current_dir": current_dir,
                });
                if truncated {
                    item["command_truncated"] = json!(true);
                }
                item
            }
        });
    }
    json!({
        "entries": entries.len(),
        "commands": commands,
        "edits": edits,
        "last_edit_seq": last_edit_seq,
        "commands_after_last_edit": commands_after_last_edit,
        "not_ok_after_last_edit": not_ok_after_last_edit,
        "before_tail_not_ok": before_tail_not_ok,
        "omitted_entries": tail_start,
        "dropped": dropped,
        "unparsed": unparsed,
        "tail_entries": tail,
    })
}

/// Commands longer than 500 characters keep head-300 plus tail-200 on
/// UTF-8 character boundaries, so a trailing `; echo` / `|` / `|| true`
/// stays visible in the audit summary.
fn truncate_command(command: &str) -> (String, bool) {
    if command.chars().count() <= 500 {
        return (command.to_owned(), false);
    }
    let head: String = command.chars().take(300).collect();
    let tail: String = command
        .chars()
        .rev()
        .take(200)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    (format!("{head}\n...[truncated]...\n{tail}"), true)
}
