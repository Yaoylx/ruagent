use crate::config::{AppConfig, ModelConfig, ModelIdentity, ModelRegistry};
use crate::context::exchange::Message;
use crate::context::{ContextRuntime, ContextState, SharedContext, shared_context};
use crate::event::{JsonlEventSink, create_run_id};
use crate::model::{Model, ModelBackend, build_model};

use crate::project::{ProjectIdentity, RuagentPaths};
use crate::session::{SessionGuard, SessionMetadata};
use crate::tool::workspace::Workspace;
use crate::tool::{
    CompressContextTool, ContextStatusTool, ListFilesTool, ReadFileTool, ResumeWorkAgentTool,
    SearchFilesTool, ToolRegistry, WorkAgentRunner, WorkAgentTool,
};
use crate::worker::WorkerEventReceiver;
use crate::worker::task::WorkTaskStore;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Everything one open session needs. Built once, then owned by a
/// `SessionHost` (terminal) or used directly (console mode).
pub(crate) struct SessionRuntime {
    pub(crate) paths: RuagentPaths,
    pub(crate) project: ProjectIdentity,
    pub(crate) session_id: String,
    pub(crate) guard: SessionGuard,
    pub(crate) cwd: PathBuf,
    pub(crate) registry: ModelRegistry,
    pub(crate) identity: ModelIdentity,
    pub(crate) model: ModelBackend,
    pub(crate) tools: ToolRegistry,
    pub(crate) history: Vec<Message>,
    pub(crate) trace: JsonlEventSink,
    pub(crate) trace_file_path: String,
    pub(crate) context: SharedContext,
    pub(crate) runner: Arc<WorkAgentRunner>,
    pub(crate) worker_runtime: crate::worker::runtime::WorkerRuntime,
    pub(crate) worker_events: WorkerEventReceiver,
    /// What opening the session found and repaired; `None` for a new
    /// session or a clean reopen with nothing left behind.
    pub(crate) recovery: Option<crate::session::SessionRecovery>,
    /// The session's slot for abandoned read-only calls.
    pub(crate) abandon: Arc<crate::stop_gate::AbandonSlot>,
    pub(crate) run_id: String,
    pub(crate) max_steps: usize,
    pub(crate) model_timeout: Duration,
    pub(crate) worker_timeout: Duration,
}

/// `Reported` failures are printed by the caller as `[label] message` and
/// end the program normally, as before the split; `Io` failures propagate.
#[derive(Debug)]
pub(crate) enum BootstrapError {
    Reported {
        label: &'static str,
        message: String,
    },
    Io(io::Error),
}

impl From<io::Error> for BootstrapError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

fn reported(label: &'static str, error: impl std::fmt::Display) -> BootstrapError {
    BootstrapError::Reported {
        label,
        message: error.to_string(),
    }
}

/// An already selected and locked session with the configuration it opens
/// with.
pub(crate) struct OpenSession {
    pub(crate) paths: RuagentPaths,
    pub(crate) project: ProjectIdentity,
    pub(crate) config: AppConfig,
    pub(crate) model_config: ModelConfig,
    pub(crate) identity: ModelIdentity,
    pub(crate) metadata: SessionMetadata,
    pub(crate) guard: SessionGuard,
    /// The context `session::mark_resumed` loaded; `None` for a new session.
    pub(crate) context: Option<ContextState>,
    /// The journal writer cache the resume scan produced, keeping the
    /// first save incremental instead of replaying the whole store.
    pub(crate) context_writer: Option<crate::context::journal::WriterState>,
    /// What the resume's R1–R5 recovery found; `None` for a new session.
    pub(crate) recovery: Option<crate::session::SessionRecovery>,
}

/// What the agent's memory write tool is: an ordinary session writes
/// entries with `memory_write`; the dream session publishes wiki
/// versions with `publish_wiki` instead (§3.2).
pub(crate) enum MemoryWrite {
    Write(crate::memory::MemoryService),
    Publish(crate::tool::PublishBinding),
}

/// The one tool table every agent session runs (§3.2): ordinary
/// sessions and dream sessions differ exactly in the memory-write slot.
/// The dreaming runner reuses this per run — rebinding means rebuilding
/// the registry, never mutating tools in place.
pub(crate) fn build_tools(
    runner: &Arc<WorkAgentRunner>,
    workspace: &Workspace,
    context: &crate::context::SharedContext,
    queries: &Arc<crate::context::query_service::QueryService>,
    memory_write: MemoryWrite,
) -> ToolRegistry {
    let mut tools = ToolRegistry::new();
    tools.register(Box::new(WorkAgentTool::new(
        Arc::clone(runner),
        workspace.clone(),
    )));
    tools.register(Box::new(ResumeWorkAgentTool::new(runner.clone())));
    tools.register(Box::new(
        ReadFileTool::new(workspace.clone()).with_context(context.clone()),
    ));
    tools.register(Box::new(
        ListFilesTool::new(workspace.clone()).with_context(context.clone()),
    ));
    tools.register(Box::new(
        SearchFilesTool::new(workspace.clone()).with_context(context.clone()),
    ));
    match memory_write {
        MemoryWrite::Write(memory) => {
            tools.register(Box::new(crate::tool::MemoryTool::new(
                memory,
                context.clone(),
                queries.clone(),
            )));
        }
        MemoryWrite::Publish(binding) => {
            tools.register(Box::new(crate::tool::PublishWikiTool::new(
                context.clone(),
                binding,
            )));
        }
    }
    tools.register(Box::new(crate::tool::WorkingStateUpdateTool::new(
        context.clone(),
    )));
    tools.register(Box::new(CompressContextTool::new(context.clone())));
    tools.register(Box::new(ContextStatusTool::new(context.clone())));
    for name in [
        "context_outline",
        "search_context",
        "read_context",
        "read_delivery",
    ] {
        tools.register(Box::new(crate::tool::ContextQueryTool::new(
            name,
            context.clone(),
            queries.clone(),
        )));
    }
    tools
}

/// Where the trace goes. A configured absolute path is used as-is; a
/// configured relative path resolves against the host's actual working
/// directory (an isolated session's checkout); an unconfigured trace
/// goes to the session's own directory.
pub(crate) fn resolve_trace_path(
    configured: Option<&str>,
    host_cwd: &Path,
    session_dir: &Path,
) -> PathBuf {
    match configured {
        Some(trace) => {
            let path = Path::new(trace);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                host_cwd.join(path)
            }
        }
        None => session_dir.join("trace.jsonl"),
    }
}

/// The trace file and the `events.jsonl` mirror must never be the same
/// file: an existing target is compared by file identity (device +
/// inode, covering symlinks and hard links), a non-existing target by
/// its canonicalized parent directory and file name.
fn ensure_trace_not_events(trace_path: &Path, events_path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let conflict = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "trace file {} is the session event log {}; choose a different traceFilePath",
                trace_path.display(),
                events_path.display()
            ),
        )
    };
    match (
        std::fs::metadata(trace_path),
        std::fs::metadata(events_path),
    ) {
        (Ok(trace_meta), Ok(events_meta))
            if trace_meta.dev() == events_meta.dev() && trace_meta.ino() == events_meta.ino() =>
        {
            return Err(conflict());
        }
        (Ok(_), _) => return Ok(()),
        (Err(error), _) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    // The trace target does not exist yet: compare the canonicalized
    // parent directory plus the file name.
    let normalized = |path: &Path| -> io::Result<Option<PathBuf>> {
        let Some(parent) = path.parent() else {
            return Ok(None);
        };
        let Some(name) = path.file_name() else {
            return Ok(None);
        };
        match std::fs::canonicalize(parent) {
            Ok(parent) => Ok(Some(parent.join(name))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    };
    if let (Some(trace), Some(events)) = (normalized(trace_path)?, normalized(events_path)?)
        && trace == events
    {
        return Err(conflict());
    }
    Ok(())
}

/// Opens the runtime of an already selected and locked session. All paths
/// are explicit; nothing here reads the process working directory. A
/// relative `traceFilePath` is resolved against `cwd`; an unconfigured
/// trace goes to the session directory.
pub(crate) fn open_session_runtime(
    session: OpenSession,
    cwd: &Path,
    report_trace_errors: bool,
) -> Result<SessionRuntime, BootstrapError> {
    let OpenSession {
        paths,
        project,
        config,
        model_config,
        identity,
        metadata,
        guard,
        context,
        context_writer,
        recovery,
    } = session;
    // Every caller of a v2 session must already have resolved the verified
    // checkout (open/mark_resumed both enforce it). Assert it here so no
    // path can bootstrap an isolated session against the main directory —
    // tools, the runtime tail and worker default cwds all derive from
    // `cwd` while the lease is bound to the checkout.
    if let Some(checkout) = &metadata.checkout {
        let expected = std::path::Path::new(&checkout.path);
        if cwd != expected {
            return Err(BootstrapError::Io(std::io::Error::other(format!(
                "isolated session {} must open at its checkout {}, not {}",
                metadata.id,
                expected.display(),
                cwd.display()
            ))));
        }
    }
    let mut recovery = recovery;
    let session_context_path = paths
        .session_dir(&project, &metadata.id)
        .join(crate::context::journal::LEGACY_NAME);
    let AppConfig {
        registry,
        model_request_timeout,
        worker_run_timeout,
        workers: configured_workers,
        trace_file_path,
        max_agent_steps,
        ..
    } = config;
    let session_dir = paths.session_dir(&project, &metadata.id);
    let trace_file_path = resolve_trace_path(trace_file_path.as_deref(), cwd, &session_dir)
        .to_string_lossy()
        .into_owned();
    ensure_trace_not_events(
        Path::new(&trace_file_path),
        &session_dir.join("events.jsonl"),
    )
    .map_err(|error| reported("trace", error))?;

    let session_dir_for_store = paths.session_dir(&project, &metadata.id);
    let slot = match &metadata.checkout {
        Some(checkout) => crate::worker::checkout::CheckoutSlot::Isolated {
            session_id: metadata.id.clone(),
            root: std::path::PathBuf::from(&checkout.path),
        },
        None => crate::worker::checkout::CheckoutSlot::Main {
            root: project.root.clone(),
        },
    };
    // Only a forked session carries the frozen grants; an ordinary session
    // keeps the unrestricted behavior of before.
    let grants = crate::session::read_fork_record(&session_dir_for_store)
        .map_err(|error| reported("fork record", error))?
        .map(|record| {
            record
                .resume_grants
                .iter()
                .map(|grant| (grant.native_session_id, grant.task_id.clone()))
                .collect::<Vec<_>>()
        });
    let task_store = WorkTaskStore::open_with(
        &paths,
        project.clone(),
        Some(metadata.id.clone()),
        Some(slot.clone()),
        grants.clone(),
    )
    .map_err(|error| reported("task storage", error))?;
    let workspace =
        Workspace::new(cwd).map_err(|error| reported("workspace configuration", error))?;
    let mut context_runtime = match context {
        Some(state) => {
            ContextRuntime::from_loaded_with_writer(&session_context_path, state, context_writer)
        }
        None => ContextRuntime::open(&session_context_path)
            .map_err(|error| reported("context initialization", error))?,
    };
    // Compaction is the runtime's own maintenance at exactly one point —
    // opening the session under its lock, before any commit — keeping
    // the write volume bounded without touching the hot path. A session
    // that needs no compaction costs one size comparison. Compaction
    // failure never blocks the open (plan §6.2): a contended write lock
    // or any io trouble only means the maintenance is deferred to the
    // next open, so it becomes a recovery notice. Genuine store
    // corruption is different — the compactor then cannot even scan what
    // the session is built on — and still fails the open closed.
    // Whether this open carried genuine crash recovery: fabricated below
    // for a compaction notice it does NOT re-enable the repair pass.
    let had_recovery = recovery.is_some();
    {
        let session_dir = paths.session_dir(&project, &metadata.id);
        match crate::context::journal::compact_if_needed(&session_dir) {
            Ok(Some(writer)) => context_runtime.adopt_writer(writer),
            Ok(None) => {}
            Err(error) if crate::context::journal::is_corruption(&error) => {
                return Err(reported("context compaction", error));
            }
            Err(error) => {
                let notice = recovery.get_or_insert_with(|| crate::session::SessionRecovery {
                    exit_cause: None,
                    lock_disposition: None,
                    recovered_bytes: 0,
                    torn_events_bytes: 0,
                    torn_lock_copy: None,
                    torn_events_copy: None,
                    repaired_calls: Vec::new(),
                    left_files: Vec::new(),
                    interrupted_tasks: Vec::new(),
                    unconfirmed_exits: Vec::new(),
                    compaction_error: None,
                });
                notice.compaction_error = Some(error.to_string());
            }
        }
    }
    context_runtime.mount_sources(paths.clone(), project.clone());
    let tail_note = match &metadata.checkout {
        Some(checkout) => Some(format!(
            concat!(
                "Isolated checkout: branch {} (base {}); the main project directory {} does not belong to this session. ",
                "Before delivering changes, commit them on this branch and leave the working tree clean, then report the branch name and the full tip OID; a main-directory session performs the merge. ",
                "This session cannot use Grok workers."
            ),
            checkout.branch,
            checkout.base,
            project.root.display()
        )),
        None if project.is_git => Some(format!(
            concat!(
                "Merging an isolated session's branch: from this session, dispatch a current-directory worker to follow {}/session-merge.md at the project root, ",
                "with the branch name and the delivered full tip OID in the task brief; when the branch has been accepted and has no conflicts, merge into the working tree only and check the Git state, without rerunning the branch's existing tests and without committing automatically."
            ),
            paths.root().display()
        )),
        None => None,
    };
    context_runtime.set_workspace(workspace.root().to_path_buf(), tail_note);
    context_runtime.set_session_lineage(crate::session::session_lineage(
        &paths,
        &project,
        &metadata.id,
    )?);
    // Only records this session's lineage called are read; an unrelated
    // damaged record elsewhere in the project cannot stop startup. The
    // membership data is copied out and the files are read without the
    // context lock — bootstrap runs before the runtime is shared, but
    // keeps the same reading discipline as the RPC paths.
    // Dream binding (§3.2): a session of the dreaming project that a
    // source project's dream state names rebinds before anything
    // worker- or memory-related is configured — its workers come from
    // the SOURCE project's configuration, its formal-memory write is
    // publish_wiki instead of memory_write.
    // Dream identity (§3.2): sessions living in the dreaming project
    // exist ONLY as dream sessions — their formal-memory write is
    // publish_wiki, never memory_write. The scan answers one of three:
    // bound (named by a source project's state), corrupt (a state file
    // is unreadable — the truth cannot be told), unbound. Corrupt or
    // unbound in the dreaming project fails the open: falling back to
    // memory_write would write formal memory to the wrong scope.
    let dreaming_key = crate::memory::dream::dreaming_project(paths.root())
        .map(|identity| identity.key)
        .unwrap_or_default();
    let in_dreaming_project = project.key == dreaming_key;
    let scan = crate::memory::dream::binding_scan(&paths, &metadata.id);
    let dream = match scan {
        crate::memory::dream::DreamBindingScan::Bound(binding) if in_dreaming_project => {
            if binding.source.is_none() {
                return Err(BootstrapError::Io(io::Error::other(format!(
                    "dream session {} lost its source project registration",
                    metadata.id
                ))));
            }
            Some(binding)
        }
        crate::memory::dream::DreamBindingScan::Bound(_) => None,
        crate::memory::dream::DreamBindingScan::Corrupt(error) if in_dreaming_project => {
            return Err(BootstrapError::Io(io::Error::other(format!(
                "dream session {} cannot be bound: {error}",
                metadata.id
            ))));
        }
        crate::memory::dream::DreamBindingScan::Corrupt(_) => None,
        crate::memory::dream::DreamBindingScan::Unbound if in_dreaming_project => {
            return Err(BootstrapError::Io(io::Error::other(format!(
                "session {} of the dreaming project is not recorded as any source project's dream session",
                metadata.id
            ))));
        }
        crate::memory::dream::DreamBindingScan::Unbound => None,
    };
    if dream.is_some() {
        context_runtime.set_dream_role();
    }
    let mut workers = configured_workers;
    if let Some(binding) = &dream
        && let Some(source) = binding.source.clone()
    {
        let source_config = crate::config::AppConfig::load(
            &paths.root().join("config.toml"),
            &source.root.join(".ruagent/config.toml"),
            &[],
        )
        .map_err(|error| reported("source project configuration", error))?;
        workers = source_config.workers;
    }
    let lineage_records = context_runtime
        .task_membership(Vec::new())
        .records()
        .map_err(io::Error::other)?;
    context_runtime.configure_workers(&workers, &lineage_records);
    if workers
        .profiles
        .values()
        .any(|profile| matches!(profile, crate::config::workers::WorkerProfile::Grok { .. }))
    {
        crate::prompt::write_grok_merge_guide(paths.root())
            .map_err(|error| reported("Grok merge guide", error))?;
    }
    crate::prompt::write_session_merge_guide(paths.root())
        .map_err(|error| reported("session merge guide", error))?;
    let memory_service =
        crate::memory::MemoryService::new(&paths, &project).with_session_id(&metadata.id);
    // One-time migration of the global development preference into the
    // global wiki (§1.4): a held lock merely defers the attempt.
    memory_service
        .ensure_global_wiki()
        .map_err(io::Error::other)?;
    context_runtime
        .mount_memory(memory_service)
        .map_err(io::Error::other)?;
    // R6: interrupted tool calls get an Interrupted result — but only the
    // safe trailing batch; anything else fails the open, it is not
    // silently dropped and never replayed. The repair pass belongs to
    // genuine crash recovery only: a recovery fabricated just to carry
    // the compaction notice does not re-enable it, but its notice is
    // still recorded through the same boundary events.
    if had_recovery {
        if let Some(recovery) = recovery.as_mut() {
            let tasks = WorkTaskStore::open_with(
                &paths,
                project.clone(),
                Some(metadata.id.clone()),
                Some(slot.clone()),
                grants.clone(),
            )
            .map_err(io::Error::other)
            .map_err(|error| reported("work task store", error))?;
            let repaired = context_runtime
                .repair_unanswered_calls(
                    recovery
                        .exit_cause
                        .unwrap_or(crate::stop_gate::ExitCause::Unknown),
                    &tasks,
                )
                .map_err(|error| reported("interrupted context", error))?;
            recovery.repaired_calls = repaired;
            record_recovery(&paths, &project, &metadata.id, recovery)
                .map_err(|error| reported("session recovery", error))?;
        }
    } else if let Some(recovery) = recovery.as_ref()
        && recovery.compaction_error.is_some()
    {
        record_recovery(&paths, &project, &metadata.id, recovery)
            .map_err(|error| reported("session recovery", error))?;
    }
    let context = shared_context(context_runtime);

    let model = build_model(model_config, context.clone(), model_request_timeout)
        .map_err(|error| reported("model initialization", error))?;

    let run_id = create_run_id();
    let trace = JsonlEventSink::with_error_output(&trace_file_path, report_trace_errors)
        .with_session_mirror(session_dir.join("events.jsonl"))?;
    let (worker_event_tx, worker_events) = crate::worker::worker_event_channel(512);
    let worker_runtime = crate::worker::runtime::WorkerRuntime::default();
    let runner = Arc::new(
        WorkAgentRunner::new(
            workers,
            worker_runtime.clone(),
            paths.root().to_path_buf(),
            worker_run_timeout,
            task_store,
            run_id.clone(),
            worker_event_tx,
        )
        .with_context(context.clone()),
    );

    // The multi-source read-only view of the dream (§3.2): one service
    // per source project, mounted on the runtime so working_state
    // reference validation and compression read the same scope the
    // query tools answer from. Ordinary sessions query their own
    // project only.
    let queries = match &dream {
        Some(binding) => {
            let source = binding.source.clone().expect("dream binding checked");
            Arc::new(
                crate::context::query_service::QueryService::multi_readonly(
                    paths.clone(),
                    project.clone(),
                    &[source.clone()],
                    None,
                )
                .map_err(|error| reported("multi-source read-only view", error))?,
            )
        }
        None => Arc::new(crate::context::query_service::QueryService::new(
            paths.clone(),
            project.clone(),
        )),
    };
    if dream.is_some() {
        context
            .lock()
            .map_err(|_| reported("query mount", "context lock poisoned"))?
            .mount_query(queries.clone());
    }
    // Worker rules come from the source project's memory (§3.2) —
    // never from the dreaming project's own scope.
    if let Some(binding) = &dream {
        let source = binding.source.clone().expect("dream binding checked");
        let rules_memory = crate::memory::MemoryService::multi_source(&paths, &[source]);
        context
            .lock()
            .map_err(|_| reported("worker rules memory", "context lock poisoned"))?
            .mount_worker_rules_memory(Some(rules_memory));
    }
    let publish_binding = crate::tool::empty_binding();
    // Cold-open binding recovery (§3.2): a dream session reopened by
    // session/open or after a daemon restart rebinds its publish tool
    // to the MOST RECENT run recorded in the source project's dream
    // state — the same binding a hot session still carries, rebuilt
    // from the persisted run manifest rather than inherited from any
    // older generation. A missing or unreadable manifest leaves the
    // binding empty: publish_wiki then reports there is no active run
    // instead of writing into the wrong target.
    if let Some(binding) = &dream
        && let Some(source) = binding.source.clone()
    {
        let dream_dir = crate::memory::dream::dream_dir(paths.root(), &source);
        if let Ok(state) = crate::memory::dream::DreamState::load(&dream_dir)
            && let Some(run_id) = &state.last_run_id
        {
            // The authoritative manifest is the source project's formal
            // one (§3.1) — the scratch copy inside the dreaming
            // workspace is expendable and may already be gone.
            let formal = crate::memory::dream::dream_dir(paths.root(), &source)
                .join("runs")
                .join(run_id);
            let run_dir = crate::memory::dream::run_dir(paths.root(), &source.key, run_id);
            match crate::memory::dream::RunManifest::load(&formal) {
                Ok(manifest) => {
                    *crate::tool::publish_locked(&publish_binding) =
                        Some(std::sync::Arc::new(crate::tool::PublishTarget {
                            paths: paths.clone(),
                            source: source.clone(),
                            dreaming: project.clone(),
                            run_id: run_id.clone(),
                            run_dir,
                            manifest: std::sync::Arc::new(std::sync::Mutex::new(manifest)),
                        }));
                }
                Err(error) => eprintln!(
                    "[dream] session {}: run {run_id} manifest unreadable ({error}); publish stays unbound",
                    metadata.id
                ),
            }
        }
    }
    let tools = build_tools(
        &runner,
        &workspace,
        &context,
        &queries,
        if dream.is_some() {
            MemoryWrite::Publish(publish_binding.clone())
        } else {
            MemoryWrite::Write(
                crate::memory::MemoryService::new(&paths, &project).with_session_id(&metadata.id),
            )
        },
    );

    if let Err(error) = model.preview(&tools.definitions()) {
        // Model construction succeeded. A display-only prediction must not
        // prevent opening the session; seed/register publish the failure.
        context
            .lock()
            .map_err(|_| reported("context prediction", "context lock poisoned"))?
            .fail_context_prediction(crate::context::ContextError::InvalidMessage(
                error.to_string(),
            ));
        eprintln!("[context prediction unavailable] {error}");
    }
    let abandon = crate::stop_gate::AbandonRegistry::global().slot(&project.key, &metadata.id);

    Ok(SessionRuntime {
        session_id: metadata.id,
        paths,
        project,
        guard,
        cwd: cwd.to_path_buf(),
        registry,
        identity,
        model,
        tools,
        history: Vec::new(),
        trace,
        trace_file_path,
        context,
        runner,
        worker_runtime,
        worker_events,
        recovery,
        abandon,
        run_id,
        max_steps: max_agent_steps,
        model_timeout: model_request_timeout,
        worker_timeout: worker_run_timeout,
    })
}

/// Persists the recovery verdict once — `session_recovered` (with the
/// repaired call ids) and `tool_results_repaired` — then `session_resumed`
/// as the boundary record. `session_resumed` is appended LAST: the next
/// open's R1 reads "since the last resume", so a recovery that fails
/// before this point keeps its exit cause for the retry and nothing is
/// marked recovered that was not.
fn record_recovery(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    session_id: &str,
    recovery: &crate::session::SessionRecovery,
) -> io::Result<()> {
    if recovery.recordable() {
        crate::session::append_event(
            paths,
            project,
            session_id,
            "session_recovered",
            serde_json::to_value(recovery).map_err(io::Error::other)?,
        )?;
        if !recovery.repaired_calls.is_empty() {
            crate::session::append_event(
                paths,
                project,
                session_id,
                "tool_results_repaired",
                serde_json::json!({"call_ids": recovery.repaired_calls}),
            )?;
        }
    }
    crate::session::append_event(
        paths,
        project,
        session_id,
        "session_resumed",
        serde_json::json!({}),
    )
}

#[cfg(test)]
mod trace_path_tests {
    use super::{ensure_trace_not_events, resolve_trace_path};
    use std::path::Path;

    fn test_root() -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("ruagent-trace-path-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::canonicalize(root).unwrap()
    }

    #[test]
    fn unconfigured_trace_goes_to_the_session_directory() {
        let resolved = resolve_trace_path(None, Path::new("/host"), Path::new("/sessions/abc"));
        assert_eq!(resolved, Path::new("/sessions/abc/trace.jsonl"));
    }

    #[test]
    fn relative_override_resolves_against_the_host_cwd() {
        let resolved = resolve_trace_path(
            Some("trace/out.jsonl"),
            Path::new("/host/checkout"),
            Path::new("/sessions/abc"),
        );
        assert_eq!(resolved, Path::new("/host/checkout/trace/out.jsonl"));
    }

    #[test]
    fn absolute_override_is_used_as_is() {
        let resolved = resolve_trace_path(
            Some("/var/log/t.jsonl"),
            Path::new("/host"),
            Path::new("/s"),
        );
        assert_eq!(resolved, Path::new("/var/log/t.jsonl"));
    }

    #[test]
    fn same_resolved_trace_for_create_and_reopen() {
        // The host cwd is identical between create and a later open, so a
        // relative override resolves identically — this is what
        // `matches_overrides` compares.
        let first = resolve_trace_path(Some("t.jsonl"), Path::new("/p"), Path::new("/s/1"));
        let second = resolve_trace_path(Some("t.jsonl"), Path::new("/p"), Path::new("/s/1"));
        assert_eq!(first, second);
        assert_ne!(
            first,
            resolve_trace_path(None, Path::new("/p"), Path::new("/s/1"))
        );
    }

    #[test]
    fn trace_symlinked_to_events_is_refused() {
        let root = test_root();
        let events = root.join("events.jsonl");
        std::fs::write(&events, b"").unwrap();
        let trace = root.join("trace.jsonl");
        std::os::unix::fs::symlink(&events, &trace).unwrap();
        assert!(ensure_trace_not_events(&trace, &events).is_err());
    }

    #[test]
    fn trace_hardlinked_to_events_is_refused() {
        let root = test_root();
        let events = root.join("events.jsonl");
        std::fs::write(&events, b"").unwrap();
        let trace = root.join("trace.jsonl");
        std::fs::hard_link(&events, &trace).unwrap();
        assert!(ensure_trace_not_events(&trace, &events).is_err());
    }

    #[test]
    fn missing_trace_at_the_events_path_is_refused() {
        // The trace target does not exist yet, but through a symlinked
        // parent its canonicalized directory + file name is exactly the
        // events file.
        let root = test_root();
        let real_dir = root.join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let events = real_dir.join("events.jsonl");
        std::fs::write(&events, b"").unwrap();
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&real_dir, &alias).unwrap();
        // Neither file exists yet (a fresh session): file identity cannot
        // run, so the canonicalized parent + file name decides.
        std::fs::remove_file(&events).unwrap();
        let trace = alias.join("events.jsonl");
        assert!(std::fs::metadata(&trace).is_err());
        assert!(ensure_trace_not_events(&trace, &events).is_err());
    }

    #[test]
    fn distinct_paths_pass() {
        let root = test_root();
        let events = root.join("events.jsonl");
        std::fs::write(&events, b"").unwrap();
        let trace = root.join("trace.jsonl");
        assert!(ensure_trace_not_events(&trace, &events).is_ok());
        std::fs::write(&trace, b"").unwrap();
        assert!(ensure_trace_not_events(&trace, &events).is_ok());
    }
}
