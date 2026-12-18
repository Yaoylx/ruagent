use crate::config::workers::WorkerProfile;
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
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

const MAX_TEXT: usize = 1024 * 1024;
const MAX_EVENTS: usize = 8 * MAX_TEXT;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct GenericBinding {
    pub(crate) profile_id: String,
    pub(crate) local_session_id: Uuid,
    pub(crate) external_session_id: String,
    pub(crate) instance_id: String,
    pub(crate) launch_identity: String,
    pub(crate) native_cwd: PathBuf,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct GenericTaskRecord {
    pub(crate) binding: Option<GenericBinding>,
    pub(crate) phase: String,
    pub(crate) termination: String,
    /// Why this invocation's native operation is KNOWN to be over —
    /// see `pi_worker::PiTaskRecord::end_proof`; same meaning here.
    /// GenericAgent has no resume, so it never crosses invocations.
    #[serde(default)]
    pub(crate) end_proof: Option<String>,
    #[serde(default)]
    pub(crate) cancellation_requested: Option<String>,
    /// The NATIVE side itself reported the prompt cancelled — the real
    /// result frame carrying outcome "cancelled" (which includes the
    /// pre-dispatch shape, where cancellation provably ended the run
    /// before any turn existed). Never set by intent, by the error
    /// fallback, by a timeout or by idle/exit observation: those are
    /// uncertainties and keep their notification.
    #[serde(default)]
    pub(crate) cancelled_natively: bool,
    /// What the frontend itself observed: set when nothing was ever
    /// dispatched to the native session, or when the native state query
    /// reports nativeIdle with no uncertain operations and every
    /// frontend-reported child process is confirmed inactive. Never a
    /// kernel-level stop verdict — that is stop_confirmed, from the
    /// adapter process, its process group and the ownership receipt.
    pub(crate) idle_confirmed: bool,
    pub(crate) session_lost: bool,
    pub(crate) delivery: String,
    pub(crate) final_message: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) question: Option<Value>,
    pub(crate) native_result: Option<Value>,
    pub(crate) event_log: Option<PathBuf>,
    pub(crate) browser_journal: Option<PathBuf>,
    #[serde(default)]
    pub(crate) browser_target: Option<Value>,
    pub(crate) truncated: bool,
    pub(crate) agent_info: Option<Value>,
    pub(crate) capabilities: Option<Value>,
    #[serde(default)]
    pub(crate) adapter_pid: Option<u32>,
    #[serde(default)]
    pub(crate) adapter_start_token: Option<String>,
    #[serde(default)]
    pub(crate) owned_processes: Vec<crate::process::OwnedProcess>,
    #[serde(default)]
    pub(crate) ownership_path: Option<PathBuf>,
    #[serde(default)]
    pub(crate) ownership_token: Option<String>,
    #[serde(default)]
    pub(crate) inputs: Vec<GenericInputRecord>,
    #[serde(default)]
    pub(crate) observations: Vec<Value>,
    #[serde(default)]
    pub(crate) artifact_directory: Option<PathBuf>,
    #[serde(default)]
    pub(crate) model: Option<Value>,
    /// Set at the end of the task when the adapter process has exited and
    /// its process group and every process in the ownership receipt are
    /// gone, or by `/worker recover` or a later claim — whose verdict may
    /// rest on a reboot or a prior confirmation rather than any exit
    /// observation. Frontend-reported process events are not part of this
    /// confirmation; what the frontend itself observed belongs to
    /// idle_confirmed. Processes that were never recorded are not covered.
    /// It says nothing about the browser outcome.
    #[serde(default)]
    pub(crate) stop_confirmed: bool,
    /// The task's work notes, next to the browser journal. A later task can
    /// read them to continue this task's work.
    #[serde(default)]
    pub(crate) notes_file: Option<PathBuf>,
}

impl GenericTaskRecord {
    fn set_browser_journal(&mut self, path: &str) {
        let journal = PathBuf::from(path);
        self.notes_file = Some(journal.with_extension("notes.md"));
        self.browser_journal = Some(journal);
    }
}

fn append_error(state: &mut GenericTaskRecord, error: String) {
    state.error = Some(match state.error.take() {
        Some(previous) => format!("{previous}; {error}"),
        None => error,
    });
}

/// How long the adapter's process group and the processes it started get to
/// exit after the adapter was closed.
const STOP_WAIT: Duration = Duration::from_secs(10);

async fn confirm_stopped_after_close(state: &GenericTaskRecord) -> Result<(), String> {
    let deadline = Instant::now() + STOP_WAIT;
    loop {
        match crate::worker::stop::generic_stopped(state).map_err(|error| error.to_string())? {
            Ok(()) => return Ok(()),
            Err(reason) if Instant::now() >= deadline => return Err(reason),
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct GenericInputRecord {
    pub(crate) question_id: String,
    pub(crate) answer: Value,
    pub(crate) disposition: String,
}

struct LiveSession {
    transport: AcpTransport,
    binding: GenericBinding,
    agent_info: Value,
    capabilities: Value,
}

struct BrowserLease {
    _lock: File,
    marker: PathBuf,
    owner: String,
    /// The previous occupancy this claim released, if any.
    released: Option<Value>,
}

/// Verifies a previous browser occupancy: `(project_key, task_id, claimed_at)`.
type BrowserVerify<'a> = dyn FnOnce(&str, &str, std::time::SystemTime) -> io::Result<crate::worker::stop::StopEvidence>
    + 'a;

/// The ordinary verifier: read (never write) the records of the project and
/// task named by the marker and confirm that task stopped.
fn verify_browser_owner(
    home: &Path,
    project_key: &str,
    task_id: &str,
    claimed_at: std::time::SystemTime,
) -> io::Result<crate::worker::stop::StopEvidence> {
    let store = crate::worker::task::WorkTaskStore::read_only_recorded(home, project_key)?;
    crate::worker::stop::confirm_stopped(&store, task_id, claimed_at)
}

impl BrowserLease {
    fn claim(
        home: &Path,
        resource: &str,
        owner: String,
        project_key: &str,
        task_id: &str,
        verify: Box<BrowserVerify<'_>>,
    ) -> Result<Self, String> {
        let directory = home.join("browser-resources");
        fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
        let key = crate::persist::sha256_hex(resource.as_bytes());
        let marker = directory.join(format!("{key}.json"));
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join(format!("{key}.lock")))
            .map_err(|e| e.to_string())?;
        lock.try_lock()
            .map_err(|_| format!("Browser {resource} is occupied by another worker"))?;
        let mut released = None;
        if marker.exists() {
            let previous: Value =
                serde_json::from_slice(&fs::read(&marker).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
            if previous["active"] == true {
                let claimed_at = match previous["claimed_at_ms"].as_u64() {
                    Some(ms) => std::time::UNIX_EPOCH + Duration::from_millis(ms),
                    // Active markers are only written by claim, so the file
                    // time is when the occupancy began.
                    None => fs::metadata(&marker)
                        .and_then(|m| m.modified())
                        .map_err(|e| e.to_string())?,
                };
                let previous_task = previous["task_id"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| previous["owner"].to_string());
                let evidence = match (
                    previous["project_key"].as_str(),
                    previous["task_id"].as_str(),
                ) {
                    (Some(key), Some(task)) => verify(key, task, claimed_at),
                    // An old marker names no project or task; it cannot be
                    // traced to a record, so only a reboot proves a stop.
                    _ => match crate::worker::stop::booted_after(claimed_at) {
                        Ok(true) => Ok(crate::worker::stop::StopEvidence::rebooted()),
                        Ok(false) => {
                            return Err(format!(
                                "浏览器 {resource} 仍被任务 {} 占用，这个旧标记没有记下项目和任务，只能在系统重启以后自动释放",
                                previous["owner"]
                            ));
                        }
                        Err(error) => Err(error),
                    },
                };
                match evidence.map_err(|e| {
                    format!("cannot verify browser {resource} occupancy by {previous_task}: {e}")
                })? {
                    crate::worker::stop::StopEvidence::Confirmed(proof) => {
                        released = Some(json!({
                            "released": "processes_stopped",
                            "previous_owner": previous["owner"],
                            "previous_task_id": previous["task_id"],
                            "proof": proof.reason.as_str(),
                        }));
                    }
                    crate::worker::stop::StopEvidence::Unconfirmed {
                        task_id: _,
                        unconfirmed,
                        releases_when,
                    } => {
                        return Err(format!(
                            "Browser {resource} is still occupied by task {previous_task}: {unconfirmed}; it will be released automatically when {releases_when}"
                        ));
                    }
                }
            }
        }
        let claimed_at_ms = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .as_millis(),
        )
        .map_err(|e| e.to_string())?;
        crate::persist::atomic_write(
            &marker,
            &json!({"active":true,"owner":owner,"resource":resource,
                "project_key":project_key,"task_id":task_id,"claimed_at_ms":claimed_at_ms})
            .to_string(),
        )
        .map_err(|e| e.to_string())?;
        Ok(Self {
            _lock: lock,
            marker,
            owner,
            released,
        })
    }

    fn finish(self) -> Result<(), String> {
        crate::persist::atomic_write(
            &self.marker,
            &json!({"active":false,"owner":self.owner}).to_string(),
        )
        .map_err(|e| e.to_string())
    }
}

async fn open(profile: &WorkerProfile, request: &WorkRequest) -> Result<LiveSession, String> {
    let WorkerProfile::GenericAgent {
        command,
        args,
        launch_directory,
        env,
        browser_resource,
        ..
    } = profile
    else {
        return Err("Expected GenericAgent profile".into());
    };
    let identity = crate::persist::sha256_hex(
        serde_json::to_vec(&(command, args, launch_directory)).map_err(|e| e.to_string())?,
    );
    let mut transport = AcpTransport::spawn(command, args, launch_directory, env)?;
    let result = async {
        let init = transport.rpc.request("initialize", json!({"protocolVersion":1,"clientCapabilities":{"_meta":{"genericAgent":{"inputRequests":true}}}}), Duration::from_secs(30)).await.map_err(|e|e.to_string())?;
        let caps = init.pointer("/agentCapabilities/_meta/genericAgent").ok_or("GA frontend does not advertise native outcome/input support; install a compatible frontend")?;
        if caps["version"] != 1 || caps["nativeOutcome"] != true || caps["state"] != true {
            return Err("GA frontend lacks the required versioned native state contract".into());
        }
        if caps["browserResource"].as_str() != Some(browser_resource.as_str()) {
            return Err("Configured browserResource does not match the native browser service identity".into());
        }
        let native_cwd = PathBuf::from(caps["nativeCwd"].as_str().ok_or("GA nativeCwd is missing")?);
        if !native_cwd.is_absolute() { return Err("GA nativeCwd must be absolute".into()); }
        let created = transport.rpc.request("session/new", json!({"cwd":native_cwd,"mcpServers":[]}), Duration::from_secs(30)).await.map_err(|e|e.to_string())?;
        let external_session_id = created["sessionId"].as_str().filter(|id| !id.is_empty() && id.len()<=512).ok_or("GA session identity missing")?.to_owned();
        let binding = GenericBinding { profile_id:request.worker_profile.clone().ok_or("GA requires a profile")?,
            local_session_id:request.session.target_id(), external_session_id,
            instance_id:caps["instanceId"].as_str().ok_or("GA instance identity missing")?.into(), launch_identity:identity, native_cwd };
        Ok((binding, init["agentInfo"].clone(), init["agentCapabilities"].clone()))
    }.await;
    match result {
        Ok((binding, agent_info, capabilities)) => Ok(LiveSession {
            transport,
            binding,
            agent_info,
            capabilities,
        }),
        Err(error) => {
            let _ = transport.close(Duration::from_secs(8)).await;
            Err(error)
        }
    }
}

pub(crate) async fn run(
    request: &WorkRequest,
    profile: &WorkerProfile,
    home: &Path,
    task: &mut WorkTaskGuard,
    runtime: WorkerRuntime,
    lease: &mut WorkerLease,
    events: WorkerEventSender,
    timeout: Duration,
) -> Result<WorkResult, WorkAgentError> {
    let WorkerProfile::GenericAgent {
        browser_resource, ..
    } = profile
    else {
        return Err(WorkAgentError::Configuration("Expected GA profile".into()));
    };
    if request.checkout_mode != crate::worker::CheckoutMode::TaskDirectory {
        return Err(WorkAgentError::Configuration(
            "GenericAgent tasks run in their own task directory, outside every checkout".into(),
        ));
    }
    if !matches!(request.session, WorkerSession::New { .. }) {
        return Err(WorkAgentError::Configuration(
            "GenericAgent keeps no session between tasks; every task starts a new session".into(),
        ));
    }
    let mut state = match task.backend() {
        Some(crate::worker::task::BackendState::Generic(state)) => state.as_ref().clone(),
        _ => Default::default(),
    };
    // The first line's exact format is parsed by the integration
    // contract probe; only the sentences after it may change.
    let prompt = format!(
        "[ruagent task context]\nTask directory and default artifact directory: {}\nWrite requested deliverables under this task directory with absolute paths, or to another destination outside the project when the assignment names one. Do not create, modify or delete files in the developer's project directory or its git worktrees: other workers may be editing them at the same time. Reading files the assignment names is fine. GenericAgent's native working directory, memory and SOP paths retain their native meaning.\n\n[assignment]\n{}",
        request.cwd.display(),
        request.prompt
    );
    if prompt.len() > MAX_TEXT {
        return Err(WorkAgentError::Configuration(
            "GenericAgent prompt plus task context exceeds 1 MiB".into(),
        ));
    }
    state.artifact_directory = Some(request.cwd.clone());
    state.idle_confirmed = true;
    state.phase = "opening".into();
    task.set_backend(crate::worker::task::BackendState::Generic(Box::new(
        state.clone(),
    )))
    .map_err(|e| WorkAgentError::Configuration(e.to_string()))?;
    // Started is sent only after the browser lease is won: a dispatch
    // that fails on an occupied browser never looked started.
    let browser = BrowserLease::claim(
        home,
        browser_resource,
        format!("{}/{}", request.session.target_id(), request.task_id),
        task.project_key(),
        task.task_id(),
        Box::new(|key: &str, task: &str, claimed_at| {
            verify_browser_owner(home, key, task, claimed_at)
        }),
    )
    .map_err(WorkAgentError::Configuration)?;
    let _ = events.send(WorkerEvent::Started {
        task_id: request.task_id.clone(),
        session_id: request.session.target_id().to_string(),
    });
    let mut live = match open(profile, request).await {
        Ok(live) => live,
        Err(error) => {
            browser.finish().map_err(WorkAgentError::Configuration)?;
            return Err(WorkAgentError::Launch(error));
        }
    };
    state.binding = Some(live.binding.clone());
    state.agent_info = Some(live.agent_info.clone());
    state.capabilities = Some(live.capabilities.clone());
    state.adapter_pid = live.transport.pid();
    state.adapter_start_token = state
        .adapter_pid
        .and_then(|pid| crate::process::query_process_start(pid).ok().flatten());
    let dispatched = AtomicBool::new(false);
    let driven = drive(Drive {
        request,
        task: &mut *task,
        runtime: &runtime,
        lease: &mut *lease,
        events: &events,
        timeout,
        prompt: &prompt,
        live: &mut live,
        state: &mut state,
        browser: &browser,
        dispatched: &dispatched,
    })
    .await;
    // Every way out of the task, finished or failed, ends here: the adapter is
    // closed, the processes it started are checked, the state is saved and the
    // browser is released once nothing of the task is left running.
    if let Err(error) = &driven {
        append_error(&mut state, error.to_string());
        if state.termination.is_empty() {
            state.termination = "failed".into();
        }
    }
    if !dispatched.load(Ordering::Relaxed) {
        // Nothing reached the native session: it holds no receipt and runs nothing.
        state.idle_confirmed = true;
        state.ownership_path = None;
        state.ownership_token = None;
    }
    // The native session ends with the task; a later task starts a new one.
    state.session_lost = true;
    if let Err(error) = live.transport.close(Duration::from_secs(8)).await {
        append_error(&mut state, error);
    }
    if !state.idle_confirmed {
        match confirm_stopped_after_close(&state).await {
            Ok(()) => state.stop_confirmed = true,
            Err(reason) => append_error(&mut state, reason),
        }
    }
    // GenericAgent writes notes only when it has something to note.
    if let Some(path) = state.notes_file.clone() {
        match path.try_exists() {
            Ok(true) => {}
            Ok(false) => state.notes_file = None,
            Err(error) => append_error(
                &mut state,
                format!("notes file {}: {error}", path.display()),
            ),
        }
    }
    state.phase = "finished".into();
    let saved = task
        .set_backend(crate::worker::task::BackendState::Generic(Box::new(
            state.clone(),
        )))
        .map_err(|e| WorkAgentError::Protocol(e.to_string()));
    let released = if state.idle_confirmed || state.stop_confirmed {
        browser.finish().map_err(WorkAgentError::Protocol)
    } else {
        Ok(())
    };
    driven?;
    saved?;
    released?;
    Ok(work_result(request, &state))
}

fn work_result(request: &WorkRequest, state: &GenericTaskRecord) -> WorkResult {
    let summary = state
        .final_message
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| state.delivery.clone());
    WorkResult {
        task_id: request.task_id.clone(),
        status: if state.termination == "failed" {
            WorkStatus::Failed
        } else {
            WorkStatus::NeedsReview
        },
        summary,
        session_id: request.session.target_id(),
        usage: None,
        changed_files: None,
        tests: None,
        remaining_issues: state
            .error
            .clone()
            .into_iter()
            .chain(
                (state.termination != "returned")
                    .then(|| format!("GA outcome: {}", state.termination)),
            )
            .collect(),
        worktree_path: None,
    }
}

struct Drive<'a> {
    request: &'a WorkRequest,
    task: &'a mut WorkTaskGuard,
    runtime: &'a WorkerRuntime,
    lease: &'a mut WorkerLease,
    events: &'a WorkerEventSender,
    timeout: Duration,
    prompt: &'a str,
    live: &'a mut LiveSession,
    state: &'a mut GenericTaskRecord,
    browser: &'a BrowserLease,
    dispatched: &'a AtomicBool,
}

/// The task between opening the native session and its end: sends the prompt,
/// relays what the session does, and records the outcome in `state`. It does
/// not close the adapter or release anything; `run` does that on every exit.
async fn drive(drive: Drive<'_>) -> Result<(), WorkAgentError> {
    let Drive {
        request,
        task,
        runtime,
        lease,
        events,
        timeout,
        prompt,
        live,
        state,
        browser,
        dispatched,
    } = drive;
    state.event_log = Some(task.event_log_path(crate::worker::Backend::Generic));
    if let Err(error) = task.set_backend(crate::worker::task::BackendState::Generic(Box::new(
        state.clone(),
    ))) {
        return Err(WorkAgentError::Configuration(error.to_string()));
    }
    let mut log = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(state.event_log.as_ref().unwrap())
    {
        Ok(file) => file,
        Err(error) => {
            return Err(WorkAgentError::Configuration(error.to_string()));
        }
    };
    if let Some(released) = &browser.released {
        let line =
            serde_json::to_vec(released).map_err(|e| WorkAgentError::Protocol(e.to_string()))?;
        log.write_all(&line)
            .and_then(|_| log.write_all(b"\n"))
            .map_err(|e| WorkAgentError::Protocol(e.to_string()))?;
    }
    state.phase = "dispatching".into();
    state.idle_confirmed = false;
    let owner_token = Uuid::new_v4().to_string();
    state.ownership_path = Some(
        live.binding
            .native_cwd
            .join("acp-runtime")
            .join(format!("{owner_token}.ownership.json")),
    );
    state.ownership_token = Some(owner_token.clone());
    if let Err(error) = task.set_backend(crate::worker::task::BackendState::Generic(Box::new(
        state.clone(),
    ))) {
        state.idle_confirmed = true;
        let _ = task.set_backend(crate::worker::task::BackendState::Generic(Box::new(
            state.clone(),
        )));
        return Err(WorkAgentError::Configuration(error.to_string()));
    }
    let params = json!({"sessionId":live.binding.external_session_id,"prompt":[{"type":"text","text":prompt}],
        "_meta":{"genericAgent":{"ownerToken":owner_token}}});
    let peer = live.transport.rpc.clone();
    // Requests are lazy futures. A cancellation queued while opening must not
    // precede a later prompt that clears the native frontend's cancel flag.
    let response = async {
        // The other backends announce the task message the same way, right
        // before it is sent; a turn counts a worker as having worked from it.
        let _ = events.send(WorkerEvent::Prompt {
            task_id: request.task_id.clone(),
            prompt: prompt.to_owned(),
        });
        dispatched.store(true, Ordering::Relaxed);
        peer.request("session/prompt", params, timeout + Duration::from_secs(10))
            .await
    };
    tokio::pin!(response);
    let deadline = Instant::now() + timeout;
    let mut cancel_deadline = None;
    let mut cancel_kind = None;
    let mut questions: BTreeMap<String, (Value, Vec<String>)> = BTreeMap::new();
    let mut children = HashMap::<u32, bool>::new();
    let mut next_question = 0;
    let mut tools = ToolCalls::default();
    let mut log_bytes = 0;
    let mut frontend_tick = tokio::time::interval(Duration::from_millis(200));
    let mut completed_response = None;
    let result: Result<Value, RpcError> = loop {
        // The transport enqueues notifications before delivering the subsequent
        // response. Drain them before attributing output and checking ownership.
        if completed_response.is_some() && live.transport.events.is_empty() {
            break completed_response.take().expect("completed response");
        }
        tokio::select! {
            biased;
            control=lease.receiver.recv() => if let Some(control)=control {
                match control {
                    WorkerControl::Cancel {cause} => {
                        let _=task.save_stop_request(cause);
                        if cancel_kind.is_none() {cancel_kind=Some("cancelled"); cancel_deadline=Some(Instant::now()+Duration::from_secs(8));}
                        if !dispatched.load(Ordering::Relaxed) {
                            break Ok(json!({"stopReason":"cancelled","_meta":{"genericAgent":{
                                "outcome":"cancelled","finalText":""}}}));
                        }
                        peer.notify("session/cancel",json!({"sessionId":live.binding.external_session_id})).await.map_err(WorkAgentError::Protocol)?;
                    }
                    WorkerControl::Answer {request_id,answer} => {
                        if let Some((rid,choices))=questions.get(&request_id) {
                            let value=match answer {
                                WorkerAnswer::Text {value}=>Some(json!({"value":value})),
                                WorkerAnswer::Cancelled=>Some(json!({"cancelled":true})),
                                WorkerAnswer::Selected {option_id}=>option_id.strip_prefix("choice-").and_then(|n|n.parse::<usize>().ok()).and_then(|i|choices.get(i)).map(|value|json!({"value":value})),
                            };
                            if let Some(value)=value {
                                let question_id=state.question.as_ref().and_then(|q|q["questionId"].as_str()).unwrap_or(&request_id).to_owned();
                                state.inputs.push(GenericInputRecord {question_id,answer:value.clone(),disposition:"dispatching".into()});
                                task.set_backend(crate::worker::task::BackendState::Generic(Box::new(state.clone()))).map_err(|e|WorkAgentError::Protocol(e.to_string()))?;
                                peer.respond(rid.clone(),value).await.map_err(WorkAgentError::Protocol)?;
                                state.inputs.last_mut().expect("input record").disposition="sent".into();
                                task.set_backend(crate::worker::task::BackendState::Generic(Box::new(state.clone()))).map_err(|e|WorkAgentError::Protocol(e.to_string()))?;
                                questions.remove(&request_id);
                                let _=events.send(WorkerEvent::InputResolved {address:lease.address.clone(),request_id});
                            }
                        }
                    }
                    WorkerControl::FrontendGone=>{},
                    WorkerControl::Steer(_)|WorkerControl::FollowUp(_)=>notice(events,request,"GA native queued input is not available".into()),
                }
            },
            _=frontend_tick.tick()=> {
                if !runtime.has_frontend() || cancel_kind.is_some() {
                    for (request_id,(rid,_)) in std::mem::take(&mut questions) {peer.respond(rid,json!({"cancelled":true})).await.map_err(WorkAgentError::Protocol)?; let _=events.send(WorkerEvent::InputResolved {address:lease.address.clone(),request_id});}
                }
                if cancel_kind.is_none() && Instant::now()>=deadline {
                    cancel_kind=Some("timeout"); cancel_deadline=Some(Instant::now()+Duration::from_secs(8));
                    if !dispatched.load(Ordering::Relaxed) {
                        break Ok(json!({"stopReason":"cancelled","_meta":{"genericAgent":{
                            "outcome":"cancelled","finalText":""}}}));
                    }
                    peer.notify("session/cancel",json!({"sessionId":live.binding.external_session_id})).await.map_err(WorkAgentError::Protocol)?;
                }
                if cancel_deadline.is_some_and(|deadline|Instant::now()>=deadline) {break Err("GA did not settle after cancellation".into());}
            }
            result = &mut response, if completed_response.is_none() => {
                // The terminal verdict is judged and persisted AT the
                // response point: the drain of queued notifications, the
                // close of the controls, an EOF arriving later and every
                // finalizing write come after, and none of them may erase
                // that this response was received. A malformed success
                // frame (no terminal outcome) is not proof; an error frame
                // carrying the bridge's own metadata counts only when the
                // receipt synchronously shows the native side settled —
                // which ties the verdict to this prompt's token without
                // claiming to identify which producer wrote the frame.
                completed_response=Some(result);
                if let Some(result) = completed_response.as_ref()
                    && ga_terminal_answer(result, state)
                {
                    state.end_proof = Some(
                        "the prompt's RPC response carrying the native outcome ended the operation".into()
                    );
                    if let Err(error) = task.set_backend(crate::worker::task::BackendState::Generic(Box::new(state.clone()))) {
                        notice(events, request, format!("end evidence persistence failed: {error}"));
                    }
                }
                lease.close_controls();
            },
            event = live.transport.events.recv() => {
                match event {
                    Some(AcpEvent::Message {value,..}) => {
                        task.save_received("event",&value).map_err(|e|WorkAgentError::Protocol(e.to_string()))?;
                        let line = serde_json::to_vec(&value).map_err(|e|WorkAgentError::Protocol(e.to_string()))?;
                        if log_bytes+line.len()+1<=MAX_EVENTS { log.write_all(&line).and_then(|_|log.write_all(b"\n")).map_err(|e|WorkAgentError::Protocol(e.to_string()))?; log_bytes+=line.len()+1; }
                        else {state.truncated=true;}
                        if value["method"] == "_ga/input" {
                            next_question+=1;
                            let id=format!("q{next_question}");
                            let params=&value["params"];
                            let choices=params["candidates"].as_array().map(|values|values.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>()).unwrap_or_default();
                            state.question=Some(params.clone());
                            task.set_backend(crate::worker::task::BackendState::Generic(Box::new(state.clone()))).map_err(|e|WorkAgentError::Protocol(e.to_string()))?;
                            if !runtime.has_frontend() || cancel_kind.is_some() {
                                peer.respond(value["id"].clone(),json!({"cancelled":true})).await.map_err(WorkAgentError::Protocol)?;
                            } else {
                                questions.insert(id.clone(),(value["id"].clone(),choices.clone()));
                                let _=events.send(WorkerEvent::InputRequested { address:lease.address.clone(), question:WorkerQuestion {
                instance: crate::worker::runtime::mint_question_instance(),
                                    request_id:id, method:"_ga/input".into(), title:params["question"].as_str().unwrap_or("GenericAgent needs input").into(),
                                    details:json!({"question":params["question"],"options":choices.iter().enumerate().map(|(i,c)|json!({"optionId":format!("choice-{i}"),"name":c})).collect::<Vec<_>>()}) }});
                            }
                        } else if value["method"] == "session/update" {
                            let update=&value["params"]["update"];
                            state.truncated |= update["_meta"]["genericAgent"]["truncated"]==true;
                            let frame=crate::worker::activity::Frame{message:&value,stamp:crate::worker::activity::Stamp::Raw,binding:None};
                            if let Some(delta)=project(&mut tools,frame) {
                                if let DisplayDelta::Text(text)=&delta {
                                    task.save_received("delivery_chunk", &Value::String(text.clone()))
                                        .map_err(|error| WorkAgentError::Protocol(error.to_string()))?;
                                    append(&mut state.delivery,text,&mut state.truncated);
                                }
                                let _=events.send(WorkerEvent::display(&request.task_id,delta));
                            }
                            if update["sessionUpdate"]=="tool_call_update" {
                                let observation=json!({"source":"native_tool_result","callId":update["toolCallId"],"tool":update["title"],"status":update["status"],"content":update["content"]});
                                task.save_received("observation", &observation)
                                    .map_err(|error| WorkAgentError::Protocol(error.to_string()))?;
                                let used=state.observations.iter().map(|v|v.to_string().len()).sum::<usize>();
                                if state.observations.len()<64 && used+observation.to_string().len()<=512*1024 {
                                    state.observations.push(observation);
                                } else {state.truncated=true;}
                            }
                            match update["sessionUpdate"].as_str() {
                                Some("agent_message_chunk") | Some("agent_thought_chunk") | Some("tool_call"|"tool_call_update") => {}
                                Some("session_info_update") => {
                                    let meta=&update["_meta"]["genericAgent"];
                                    if let Some(path)=meta["browserJournal"].as_str() {state.set_browser_journal(path);}
                                    if let Some(id)=meta["questionAnswered"].as_str() {
                                        if let Some(input)=state.inputs.iter_mut().rev().find(|input|input.question_id==id) {input.disposition="acknowledged".into();}
                                        state.question=None;
                                    }
                                    let event=&meta["event"];
                                    if event["kind"]=="model" {
                                        state.model=Some(event.clone());
                                        notice(events,request,format!("Native model · {}",event["name"].as_str().unwrap_or("unknown")));
                                    }
                                    if event["kind"]=="browser_target" {
                                        state.browser_target=Some(event.clone());
                                        notice(events,request,format!("Browser target · {} · {}",event["targetId"],event["url"].as_str().unwrap_or("")));
                                    }
                                    if event["kind"]=="process" {
                                        if let Some(pid)=event["pid"].as_u64().filter(|pid|*pid>0 && *pid<=i32::MAX as u64) {
                                            children.insert(pid as u32,event["group"]==true);
                                            if let Some(process)=state.owned_processes.iter_mut().find(|p|p.pid==pid as u32) {process.exited=event["started"]==false;}
                                            else {let start_token=if event["started"]==true {crate::process::query_process_start(pid as u32).ok().flatten()} else {None};state.owned_processes.push(crate::process::OwnedProcess {pid:pid as u32,group:event["group"]==true,kind:"child".into(),exited:event["started"]==false,start_token});}
                                        }
                                    }
                                    task.set_backend(crate::worker::task::BackendState::Generic(Box::new(state.clone()))).map_err(|e|WorkAgentError::Protocol(e.to_string()))?;
                                }
                                _=>{}
                            }
                        }
                    }
                    Some(AcpEvent::Closed(error)) => {
                        // A transport end AFTER the response was received
                        // does not overwrite it: the answer — and the proof
                        // already persisted from it — stands. Without a
                        // completed response the close is the outcome.
                        if let Some(result) = completed_response.take() {
                            break result;
                        }
                        break Err(error.into());
                    }
                    // Replies stay off the event channel for this peer.
                    Some(AcpEvent::Reply { .. }) => {}
                    None => break Err("GA connection closed".into()),
                }
            }
        }
    };
    // The positive proof was already stamped inside the response arm
    // above; whatever happened since — a drain error, an EOF overwriting
    // the local result, a failed report write — cannot revise it away.
    // What remains is the negative shape: a pre-dispatch end, where the
    // fabricated cancellation results of the pre-dispatch paths land in
    // the same proof through `!dispatched`.
    let dispatched_now = dispatched.load(Ordering::Relaxed);
    if state.end_proof.is_none() && !dispatched_now {
        state.end_proof = Some("the invocation ended before any turn-running request was dispatched; no turn exists on the native side".into());
    }
    if state.end_proof.is_some()
        && let Err(error) = task.set_backend(crate::worker::task::BackendState::Generic(Box::new(
            state.clone(),
        )))
    {
        notice(
            events,
            request,
            format!("end evidence persistence failed: {error}"),
        );
    }
    lease.close_controls();
    let dispatched = dispatched_now;
    let observed = if dispatched {
        Some(
            peer.request(
                "_ga/state",
                json!({"sessionId":live.binding.external_session_id}),
                Duration::from_secs(5),
            )
            .await,
        )
    } else {
        None
    };
    let native_state = observed.as_ref().and_then(|result| result.as_ref().ok());
    state.idle_confirmed = !dispatched
        || (native_state.is_some_and(|s| {
            s["nativeIdle"] == true
                && s["ownedChildrenExited"] == true
                && s["uncertainOperations"]
                    .as_array()
                    .is_some_and(Vec::is_empty)
        }) && children.iter().all(|(pid, group)| {
            crate::process::is_executing(*pid, *group).is_ok_and(|active| !active)
        }));
    if dispatched {
        match confirm_native_idle(state) {
            Ok(processes) => state.owned_processes = processes,
            Err(error) => {
                state.idle_confirmed = false;
                state.error = Some(error);
            }
        }
    } else {
        state.ownership_path = None;
        state.ownership_token = None;
    }
    if let Some(s) = native_state {
        state.question = s.get("question").filter(|v| !v.is_null()).cloned();
        if let Some(path) = s["browserJournal"].as_str() {
            state.set_browser_journal(path);
        }
    }
    match result {
        Ok(value) => {
            task.save_received("native_result", &value)
                .map_err(|e| WorkAgentError::Protocol(e.to_string()))?;
            let meta = &value["_meta"]["genericAgent"];
            if let Some(text) = meta.get("finalText") {
                task.save_received("final_message", text)
                    .map_err(|e| WorkAgentError::Protocol(e.to_string()))?;
            }
            let outcome = meta["outcome"].as_str().unwrap_or("unknown");
            let timeout_cancelled = outcome == "cancelled" && cancel_kind == Some("timeout");
            state.termination = if timeout_cancelled {
                "timeout"
            } else {
                outcome
            }
            .into();
            // Native evidence, never intent: the reply frame itself
            // carries outcome "cancelled" (the pre-dispatch break shapes
            // the same frame — cancellation provably ended the run
            // before any turn existed, equally certain). A timeout
            // shaped like a cancel is uncertain and never silences.
            state.cancelled_natively = outcome == "cancelled" && !timeout_cancelled;
            state.final_message = meta["finalText"].as_str().map(str::to_owned);
            state.truncated |= meta["truncated"] == true;
            state.native_result = dispatched.then_some(value);
        }
        Err(error) => {
            state.termination = if matches!(error, RpcError::Remote { .. }) {
                "failed"
            } else {
                cancel_kind.unwrap_or("failed")
            }
            .into();
            state.error = Some(error.to_string());
        }
    }
    state.cancellation_requested = cancel_kind.map(str::to_owned);
    if !state.idle_confirmed {
        state.termination = "needs_review".into();
    }
    Ok(())
}

fn append(target: &mut String, text: &str, truncated: &mut bool) {
    let mut end = text.len().min(MAX_TEXT.saturating_sub(target.len()));
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    target.push_str(&text[..end]);
    *truncated |= end < text.len();
}

/// Whether the task's ownership receipt synchronously proves the native
/// side settled its prompt — the receipt is written BEFORE the answer
/// frame is sent, so reading it when the frame arrives is evidence from
/// the same native operation, never a post-hoc close write. This is how
/// a native `FAILED` (which settles) is told apart from a bridge-side
/// processing failure (which keeps `running`) when both produce the
/// same error frame shape. Records whose receipt cannot be verified are
/// treated as unsettled — the conservative legacy behaviour.
/// Whether the prompt's own response frame is valid terminal evidence:
/// a success frame carrying any outcome the official patch emits (the
/// bridge writes success frames only after the native side settled), or
/// an error frame that is either a plain wire answer or — when it
/// carries the bridge's `genericAgent` metadata — backed by the
/// synchronously-settled ownership receipt of THIS prompt's token.
/// The receipt association proves the same operation is over; it does
/// not by itself identify which side produced the error frame, and it
/// is never consulted while the receipt still says `running`.
fn ga_terminal_answer(result: &Result<Value, RpcError>, state: &GenericTaskRecord) -> bool {
    match result {
        Ok(value) => matches!(
            value
                .pointer("/_meta/genericAgent/outcome")
                .and_then(Value::as_str),
            Some(
                "returned"
                    | "cancelled"
                    | "needs_input"
                    | "limit_reached"
                    | "needs_review"
                    | "interrupted"
            )
        ),
        Err(RpcError::Remote { data, .. }) => {
            if data.get("genericAgent").is_some() {
                native_settled(state)
            } else {
                true
            }
        }
        Err(_) => false,
    }
}

fn native_settled(state: &GenericTaskRecord) -> bool {
    let (Some(path), Some(token)) = (&state.ownership_path, &state.ownership_token) else {
        return false;
    };
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let Ok(receipt) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    receipt.get("token").and_then(Value::as_str) == Some(token.as_str())
        && receipt.get("phase").and_then(Value::as_str) == Some("settled")
}

fn notice(events: &WorkerEventSender, request: &WorkRequest, text: String) {
    let _ = events.send(WorkerEvent::Activity {
        task_id: request.task_id.clone(),
        text,
    });
}

/// GA's bridge sends a tool call's arguments as JSON text in the first
/// content block instead of `rawInput` (patches/0001-native-acp-browser.patch,
/// `bounded(args)`); the copy returned carries them as `rawInput`, so
/// `ToolCalls::observe` finds the path or script. Arguments the bridge cut
/// at its size limit (`truncated`), or that are not a JSON object, carry no
/// subject: the call shows its tool name alone.
/// The display conversion of one Generic frame, shared verbatim by the
/// live dispatch below and the lookback replay of the persisted
/// records: dispatch is by method alone — a `session/update` message
/// converts regardless of an `id` — and only the tool kinds take the
/// bridge adaptation of `ga_tool_input` before conversion. Frames of
/// any other method convert nothing.
pub(crate) fn project(
    tools: &mut crate::worker::activity::ToolCalls,
    frame: crate::worker::activity::Frame<'_>,
) -> Option<crate::worker::activity::DisplayDelta> {
    if frame
        .message
        .get("method")
        .and_then(serde_json::Value::as_str)
        != Some("session/update")
    {
        return None;
    }
    let update = frame.message.pointer("/params/update")?;
    if matches!(
        update
            .get("sessionUpdate")
            .and_then(serde_json::Value::as_str),
        Some("tool_call" | "tool_call_update")
    ) {
        crate::worker::activity::display_delta(tools, &ga_tool_input(update))
    } else {
        crate::worker::activity::display_delta(tools, update)
    }
}

pub(crate) fn ga_tool_input(update: &Value) -> Value {
    let mut update = update.clone();
    if update["sessionUpdate"] == "tool_call"
        && update["_meta"]["genericAgent"]["truncated"] != true
        && let Some(args) = update["content"][0]["content"]["text"]
            .as_str()
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .filter(Value::is_object)
    {
        update["rawInput"] = args;
    }
    update
}

/// The receipt path and token of a dispatched GA invocation. `Ok(None)`: the
/// invocation was never dispatched, so no receipt exists.
pub(crate) fn ownership_identity(
    state: &GenericTaskRecord,
) -> Result<Option<(PathBuf, String)>, String> {
    let Some(path) = state.ownership_path.as_ref() else {
        return Ok(None);
    };
    let token = state
        .ownership_token
        .as_ref()
        .ok_or("GA task has no ownership token")?;
    let binding = state
        .binding
        .as_ref()
        .ok_or("GA task has no native binding")?;
    if Uuid::parse_str(token).is_err()
        || *path
            != binding
                .native_cwd
                .join("acp-runtime")
                .join(format!("{token}.ownership.json"))
    {
        return Err("GA ownership receipt identity mismatch".into());
    }
    Ok(Some((path.clone(), token.clone())))
}

pub(crate) fn confirm_native_idle(
    state: &GenericTaskRecord,
) -> Result<Vec<crate::process::OwnedProcess>, String> {
    use std::io::Read;
    let (path, token) =
        ownership_identity(state)?.ok_or("GA task has no native ownership receipt")?;
    let mut bytes = Vec::new();
    File::open(&path)
        .map_err(|e| e.to_string())?
        .take(MAX_TEXT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > MAX_TEXT {
        return Err("GA ownership receipt exceeds 1 MiB".into());
    }
    let receipt: crate::process::OwnershipReceipt =
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if receipt.version != 1
        || receipt.token != token
        || receipt.phase != "settled"
        || Some(receipt.adapter_pid) != state.adapter_pid
    {
        return Err("GA receipt does not confirm this invocation settled".into());
    }
    for process in &receipt.processes {
        if process.kind != "child"
            || crate::process::is_executing(process.pid, process.group)
                .map_err(|e| e.to_string())?
        {
            return Err(format!(
                "Native GA tool {} may still be executing",
                process.pid
            ));
        }
    }
    Ok(receipt.processes)
}

/// BrowserLease unit tests (ga-checkout-decoupling §7.3): flock mutual
/// exclusion on real file descriptors of one process, evidence-driven
/// release of a stale occupancy, and the record shapes the occupancy
/// verification must read. The verification closures either answer
/// scripted evidence or run the production `verify_browser_owner`
/// against real store records — nothing mocks the lease itself.
#[cfg(test)]
mod browser_lease_tests {
    use super::*;
    use crate::project::{ProjectIdentity, RuagentPaths};
    use crate::worker::stop::StopEvidence;
    use crate::worker::task::{BackendField, BackendState, WorkTaskStatus, WorkTaskStore};
    use crate::worker::{CheckoutMode, WorkRequest, WorkerSession};

    struct Fx {
        /// Held, never read: the RAII guard of the scratch tree — its
        /// Drop removes every file the fixture wrote.
        #[allow(dead_code)]
        tree: crate::testing::util::TempTree,
        home: PathBuf,
        project_root: PathBuf,
        paths: RuagentPaths,
        project: ProjectIdentity,
    }

    impl Fx {
        fn new(label: &str) -> Self {
            let tree = crate::testing::util::TempTree::unique(label);
            let home = tree.path().join("home");
            let project_root = tree.path().join("project");
            fs::create_dir_all(&home).unwrap();
            fs::create_dir_all(&project_root).unwrap();
            let project_root = fs::canonicalize(&project_root).unwrap();
            let paths = RuagentPaths::from_root_for_test(home.clone());
            let project = ProjectIdentity::from_recorded_root(&project_root, true).unwrap();
            Self {
                tree,
                home,
                project_root,
                paths,
                project,
            }
        }

        /// A Running GenericAgent task record of the given checkout
        /// shape with `idle_confirmed` — the state the occupancy
        /// verification meets after the owning host is gone. Written
        /// through the record's own serialization because the current
        /// shape cannot be written through `set_backend`.
        fn running_generic(&self, task_id: &str, mode: CheckoutMode) {
            let session = uuid::Uuid::new_v4();
            let store = WorkTaskStore::open(
                &self.paths,
                self.project.clone(),
                Some(uuid::Uuid::new_v4().to_string()),
            )
            .unwrap();
            store
                .create_pending(&WorkRequest {
                    worker_profile: Some("ga-main".into()),
                    pi_operation: Default::default(),
                    task_id: task_id.into(),
                    prompt: "p".into(),
                    cwd: self.project_root.clone(),
                    session_cwd: None,
                    session: WorkerSession::New {
                        session_id: session,
                    },
                    checkout_mode: mode,
                    baseline: None,
                    system_prompt: None,
                    rules_hash: None,
                })
                .unwrap();
            let mut record = store.load(task_id).unwrap().unwrap();
            record.status = WorkTaskStatus::Running;
            record.backend =
                BackendField(Some(BackendState::Generic(Box::new(GenericTaskRecord {
                    idle_confirmed: true,
                    ..Default::default()
                }))));
            let path = self
                .paths
                .task_dir(&self.project)
                .join(format!("{task_id}.json"));
            crate::persist::atomic_write(&path, &serde_json::to_string_pretty(&record).unwrap())
                .unwrap();
        }

        /// An active browser occupancy marker of `resource` pointing at
        /// `task_id` of this fixture's project. The claim time is NOW:
        /// a reboot verdict would trivialize the stop check without
        /// ever reading the task record, and these tests exist exactly
        /// to exercise the record-reading verification.
        fn write_active_marker(&self, resource: &str, task_id: &str) {
            let directory = self.home.join("browser-resources");
            fs::create_dir_all(&directory).unwrap();
            let key = crate::persist::sha256_hex(resource.as_bytes());
            let claimed_at_ms = crate::persist::now_ms().expect("a clock reading");
            crate::persist::atomic_write(
                &directory.join(format!("{key}.json")),
                &json!({
                    "active": true,
                    "owner": format!("session/{task_id}"),
                    "resource": resource,
                    "project_key": self.project.key,
                    "task_id": task_id,
                    "claimed_at_ms": claimed_at_ms,
                })
                .to_string(),
            )
            .unwrap();
        }
    }

    /// The production verifier closure of one home.
    fn real_verify(home: PathBuf) -> Box<BrowserVerify<'static>> {
        Box::new(move |key, task, claimed_at| verify_browser_owner(&home, key, task, claimed_at))
    }

    fn confirmed(_key: &str, _task: &str, _at: std::time::SystemTime) -> io::Result<StopEvidence> {
        Ok(StopEvidence::rebooted())
    }

    fn unconfirmed(_key: &str, task: &str, _at: std::time::SystemTime) -> io::Result<StopEvidence> {
        Ok(StopEvidence::Unconfirmed {
            task_id: task.into(),
            unconfirmed: "processes may still run".into(),
            releases_when: "they verifiably exit".into(),
        })
    }

    /// B1/B2: the flock is the mutual exclusion — a second claim of the
    /// same resource in the same process fails immediately, a different
    /// resource is unhindered.
    #[test]
    fn browser_lock_excludes_same_resource_only() {
        let fx = Fx::new("browser-lock");
        let first = BrowserLease::claim(
            &fx.home,
            "res-a",
            "owner-1".into(),
            "key",
            "task-1",
            Box::new(confirmed),
        )
        .expect("the first claim wins");
        let error = match BrowserLease::claim(
            &fx.home,
            "res-a",
            "owner-2".into(),
            "key",
            "task-2",
            Box::new(confirmed),
        ) {
            Ok(_) => panic!("the same resource is occupied"),
            Err(error) => error,
        };
        assert!(error.contains("occupied"), "the refusal: {error}");
        let second = BrowserLease::claim(
            &fx.home,
            "res-b",
            "owner-3".into(),
            "key",
            "task-3",
            Box::new(confirmed),
        )
        .expect("a different resource is unhindered");
        first.finish().expect("the first lease releases");
        second.finish().expect("the second lease releases");
    }

    /// B3: an active stale occupancy releases on confirmed stop
    /// evidence and is refused while the evidence is unconfirmed.
    #[test]
    fn stale_active_marker_releases_on_evidence_only() {
        let fx = Fx::new("browser-stale");
        fx.write_active_marker("res-stale", "old-task");
        // Unconfirmed: the claim is refused and the marker untouched.
        let error = match BrowserLease::claim(
            &fx.home,
            "res-stale",
            "owner-new".into(),
            "key",
            "new-task",
            Box::new(unconfirmed),
        ) {
            Ok(_) => panic!("unconfirmed occupancy holds"),
            Err(error) => error,
        };
        assert!(
            error.contains("still occupied"),
            "the refusal names the continuing occupancy: {error}"
        );
        // Confirmed: the claim wins and reports the released occupancy.
        let claimed = BrowserLease::claim(
            &fx.home,
            "res-stale",
            "owner-new".into(),
            "key",
            "new-task",
            Box::new(confirmed),
        )
        .expect("confirmed occupancy releases");
        let released = claimed.released.clone().expect("the release is reported");
        assert_eq!(released["previous_task_id"], json!("old-task"));
        claimed.finish().expect("the new lease releases");
    }

    /// B4 + L3: the production `verify_browser_owner` reads the real
    /// store records of BOTH shapes — the new task-directory record and
    /// the legacy current-directory one — and releases the occupancy
    /// their idle-confirmed stop proves.
    #[test]
    fn browser_marker_releases_through_real_records_of_both_shapes() {
        let fx = Fx::new("browser-shapes");
        for (task_id, mode) in [
            ("ga-td", CheckoutMode::TaskDirectory),
            ("ga-cd", CheckoutMode::CurrentDirectory),
        ] {
            fx.running_generic(task_id, mode);
            let resource = format!("res-{task_id}");
            fx.write_active_marker(&resource, task_id);
            let claimed = BrowserLease::claim(
                &fx.home,
                &resource,
                "owner-new".into(),
                &fx.project.key,
                "new-task",
                real_verify(fx.home.clone()),
            )
            .unwrap_or_else(|error| {
                panic!("{task_id} ({mode:?}): the real verification must release: {error}")
            });
            let released = claimed.released.clone().expect("the release is reported");
            assert_eq!(
                released["previous_task_id"],
                json!(task_id),
                "{task_id}: the released occupancy is the old record's"
            );
            claimed.finish().expect("the new lease releases");
        }
    }
}
