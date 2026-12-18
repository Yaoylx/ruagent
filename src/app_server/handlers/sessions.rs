use super::{host_error, io_error};
use crate::app_server::connection::{Attach, Connection, strip_owner, strip_snapshot};
use crate::app_server::convert;
use crate::app_server::server::{CloseAdmission, CloseShared, Hosted, Server};
use crate::host::{HostCloseOutcome, HostError, SessionHost};
use crate::protocol::*;
use crate::session::SessionOwner as Owner;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Local `project/list`: every project that ever had a session. Remote:
/// the device's grant set is the root of the listing — a granted project
/// with zero sessions still appears (plan §6).
pub(crate) async fn project_list(connection: &Connection) -> Result<Vec<ProjectSummary>, RpcError> {
    let server = &connection.server;
    let remote_grants = connection.granted_projects();
    // The dreaming workspace is daemon infrastructure (§3.5): it never
    // appears as a user project — not in the list, not in the catalog's
    // project keys. Its sessions still answer session/list by key.
    let dreaming_key = crate::memory::dream::dreaming_project(server.paths.root())
        .map(|identity| identity.key)
        .unwrap_or_default();
    let _opening = server.opening.lock().await;
    let mut projects: BTreeMap<String, ProjectSummary> = BTreeMap::new();
    for (project, metadata) in
        crate::session::read_sessions(&server.paths, None).map_err(RpcError::kernel)?
    {
        if project.key == dreaming_key {
            continue;
        }
        if let Some(grants) = &remote_grants
            && !grants.contains(&project.key)
        {
            continue;
        }
        let remote = remote_grants.is_some();
        let entry = projects
            .entry(project.key.clone())
            .or_insert_with(|| ProjectSummary {
                key: project.key.clone(),
                root: if remote {
                    None
                } else {
                    Some(project.root.to_string_lossy().into_owned())
                },
                is_git: if remote { None } else { Some(project.is_git) },
                display_name: project.display_name.clone(),
                session_count: 0,
                last_updated: String::new(),
            });
        if metadata.status != crate::session::SessionStatus::Archived {
            entry.session_count += 1;
        }
        let listed_at =
            crate::session::list_time(&server.paths, &metadata).map_err(RpcError::kernel)?;
        if listed_at > entry.last_updated {
            entry.last_updated = listed_at;
        }
    }
    // A granted project with no session yet is still listable (plan §6).
    // The dreaming workspace never is (§3.5) — even when a grant names
    // it, internal infrastructure does not become a user project.
    if let (Some(daemon), Some(grants)) = (server.daemon(), &remote_grants) {
        let dreaming_key = crate::memory::dream::dreaming_project(server.paths.root())
            .map(|identity| identity.key)
            .unwrap_or_default();
        for key in grants {
            if *key == dreaming_key {
                continue;
            }
            if !projects.contains_key(key)
                && let Some(grant) = daemon.grant_by_key(key)
            {
                projects.insert(
                    key.clone(),
                    ProjectSummary {
                        key: grant.project_key.clone(),
                        root: None,
                        is_git: None,
                        display_name: grant.display_name.clone(),
                        session_count: 0,
                        last_updated: String::new(),
                    },
                );
            }
        }
    }
    let mut projects = projects.into_values().collect::<Vec<_>>();
    projects.sort_by(|a, b| b.last_updated.cmp(&a.last_updated));
    Ok(projects)
}

/// Probes the owner and projects one metadata record into its summary;
/// the owner comes from `probe_owner`, which never locks, so listing
/// cannot make a terminal's concurrent resume fail (plan §7.3).
/// `listed_at` is the session's `list_time`, read once by the caller
/// before it ordered the sessions.
fn summary(
    server: &Server,
    remote: bool,
    project: &crate::project::ProjectIdentity,
    metadata: crate::session::SessionMetadata,
    listed_at: String,
) -> Result<SessionSummary, RpcError> {
    let owner = crate::session::probe_owner(&server.paths, project, &metadata.id)
        .map_err(RpcError::kernel)?;
    let mut owner = convert::owner(owner);
    if remote {
        strip_owner(&mut owner);
    }
    Ok(SessionSummary {
        status: convert::session_status(&metadata.status),
        owner,
        isolation: metadata
            .checkout
            .as_ref()
            .map(|checkout| crate::protocol::SessionIsolation {
                branch: checkout.branch.clone(),
            }),
        id: metadata.id,
        title: metadata.title,
        updated_at: listed_at,
        model: metadata.model,
        tags: metadata.tags,
    })
}

/// Read-only: the owner comes from `probe_owner`, which never locks, so
/// listing cannot make a terminal's concurrent resume fail (plan §7.3).
/// `opening` is held across the disk enumeration so a `Starting` create is
/// never half-visible (plan §8.3).
///
/// With `sessionIds` the call is targeted: only those sessions are
/// located (no scan), read and probed once each — the request order is
/// kept and a repeated id answers its first occurrence only. Ids whose
/// directory is gone (or never existed under this project) do not
/// appear; a directory that is still there but unreadable fails the
/// batch — damage is never read as disappearance. Archived sessions
/// follow the same explicit `includeArchived` filter the window uses.
/// Without `sessionIds` the answer is exactly the full listing the
/// desktop always consumed. Both branches run under the same single
/// `opening` hold (plan §8.3): a `Starting` create is never half-visible
/// to either of them, and the lock is taken once per call.
pub(crate) async fn session_list(
    connection: &Connection,
    params: SessionListParams,
) -> Result<Vec<SessionSummary>, RpcError> {
    let server = &connection.server;
    connection.require_project(&params.project_key)?;
    let remote = connection.is_remote();
    let include_archived = params.include_archived.unwrap_or(false);
    let _opening = server.opening.lock().await;
    if let Some(ids) = params.session_ids {
        if ids.len() > 50 {
            return Err(RpcError::invalid_params("sessionIds is limited to 50"));
        }
        let mut sessions = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for id in ids {
            if uuid::Uuid::parse_str(&id).is_err() {
                return Err(RpcError::invalid_params(format!(
                    "invalid session id `{id}`"
                )));
            }
            // A repeated id neither reads nor probes a second time; the
            // request order is the order of first occurrences.
            if !seen.insert(id.clone()) {
                continue;
            }
            let located = crate::session::locate(&server.paths, &params.project_key, &id);
            let (project, metadata) = match located {
                Ok(pair) => pair,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // Only a directory that is actually gone counts as
                    // disappearance — the catalog may have moved since
                    // the client learned the id. A directory that is
                    // still THERE but unreadable is damage: the batch
                    // fails with the real error below.
                    let raw_dir = server
                        .paths
                        .root()
                        .join("projects")
                        .join(&params.project_key)
                        .join("sessions")
                        .join(&id);
                    if !raw_dir.exists() {
                        continue;
                    }
                    return Err(io_error(error));
                }
                Err(error) => return Err(io_error(error)),
            };
            if !include_archived && metadata.status == crate::session::SessionStatus::Archived {
                continue;
            }
            let listed_at =
                crate::session::list_time(&server.paths, &metadata).map_err(io_error)?;
            sessions.push(summary(server, remote, &project, metadata, listed_at)?);
        }
        return Ok(sessions);
    }
    let mut sessions = Vec::new();
    for (project, metadata) in
        crate::session::read_sessions(&server.paths, Some(&params.project_key))
            .map_err(RpcError::kernel)?
    {
        if !include_archived && metadata.status == crate::session::SessionStatus::Archived {
            continue;
        }
        let listed_at =
            crate::session::list_time(&server.paths, &metadata).map_err(RpcError::kernel)?;
        sessions.push(summary(server, remote, &project, metadata, listed_at)?);
    }
    // Each summary carries the list time read once above; the order is
    // the one `session/window` answers.
    sessions.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    Ok(sessions)
}

/// `session/window`: one pass through a project's sessions starts here.
/// The reply carries the COMPLETE ordering — `(updatedAt desc, id desc)`,
/// `updatedAt` being the session's list time — and the first `rows`
/// summaries; only those leading sessions are probed, so a damaged lock
/// further down the list cannot fail a window the caller can already
/// read. Every candidate's list time is read once (the ordering needs
/// it) and the rows reuse it, so `ids` and `rows` never disagree;
/// `rows: 0` probes nothing — the pure id check.
pub(crate) async fn session_window(
    connection: &Connection,
    params: SessionWindowParams,
) -> Result<SessionWindowResult, RpcError> {
    let server = &connection.server;
    connection.require_project(&params.project_key)?;
    let remote = connection.is_remote();
    if params.rows > 50 {
        return Err(RpcError::invalid_params("rows must be 0 to 50"));
    }
    let include_archived = params.include_archived.unwrap_or(false);
    let _opening = server.opening.lock().await;
    let mut entries: Vec<(
        String,
        crate::project::ProjectIdentity,
        crate::session::SessionMetadata,
    )> = Vec::new();
    for (project, metadata) in
        crate::session::read_sessions(&server.paths, Some(&params.project_key))
            .map_err(RpcError::kernel)?
    {
        if !include_archived && metadata.status == crate::session::SessionStatus::Archived {
            continue;
        }
        let listed_at =
            crate::session::list_time(&server.paths, &metadata).map_err(RpcError::kernel)?;
        entries.push((listed_at, project, metadata));
    }
    entries.sort_by(|a, b| crate::session::list_order((&a.0, &a.2), (&b.0, &b.2)));
    let ids = entries
        .iter()
        .map(|(_, _, metadata)| metadata.id.clone())
        .collect();
    let mut rows = Vec::new();
    for (listed_at, project, metadata) in entries.into_iter().take(params.rows as usize) {
        rows.push(summary(server, remote, &project, metadata, listed_at)?);
    }
    Ok(SessionWindowResult { ids, rows })
}

/// Read-only projection of context.json; the session need not be hosted and
/// takes no admission ticket (plan §9.3). A session this server hosts and
/// whose host still holds the session lock is projected from its loaded
/// state in memory — after every save memory equals the file — instead of
/// paying a full read and parse per page. Everything else (not hosted,
/// closing, closing-done, poisoned context lock, other project) falls
/// back to the cold read, which runs on the blocking pool under one of
/// the server's bulk-read permits.
// RpcError is large everywhere in this crate; the read closures inside
// are where clippy counts it anew.
#[allow(clippy::result_large_err)]
pub(crate) async fn history(
    connection: &Connection,
    params: SessionHistoryParams,
) -> Result<SessionHistoryResult, RpcError> {
    connection.require_project(&params.project_key)?;
    let server = &connection.server;
    if params.limit == 0 || params.limit > 100 {
        return Err(RpcError::invalid_params("limit must be 1 to 100"));
    }
    let before = params.before_message_id;
    let limit = params.limit as usize;
    // Remote project-level connections never see global rule content
    // (§2.2): memory-change notices are redacted in their projection —
    // the placeholder keeps the messages and ids, the global bodies
    // stay on the host. Both the hot (in-memory) and the cold path use
    // the same redacted projection.
    let redact = connection.is_remote();
    if let Some(hosted) = server
        .get(&params.session_id)
        .filter(|hosted| hosted.host.project().key == params.project_key)
    {
        let page = tokio::task::spawn_blocking(move || -> Option<crate::host::HistoryPage> {
            // Guard first, context lock second — never nested. A close
            // that already took the guard, or a poisoned context lock,
            // falls back to the cold read: the file is authoritative and
            // always complete (every save lands before memory changes).
            if !hosted.host.holds_session_lock() {
                return None;
            }
            let runtime = hosted.host.context().lock().ok()?;
            Some(if redact {
                crate::host::project_history_redacted(runtime.loaded_state(), before, limit)
            } else {
                crate::host::project_history(runtime.loaded_state(), before, limit)
            })
        })
        .await
        .map_err(|error| RpcError::kernel(format!("history task: {error}")))?;
        if let Some(page) = page {
            return Ok(convert::history_page(page));
        }
    }
    let paths = server.paths.clone();
    let page = server
        .bounded_read("history task", move || cold_page(&paths, &params, redact))
        .await?;
    Ok(convert::history_page(page))
}

/// The cold read: locate, load and parse the whole context.json, project
/// the page. Error mapping is unchanged from the pre-bounding
/// implementation. The whole parsed state lives and dies inside this
/// closure — nothing is cached.
// RpcError is large everywhere in this crate; new fn boundary.
#[allow(clippy::result_large_err)]
fn cold_page(
    paths: &crate::project::RuagentPaths,
    params: &SessionHistoryParams,
    redact: bool,
) -> Result<crate::host::HistoryPage, RpcError> {
    let (project, metadata) =
        crate::session::locate(paths, &params.project_key, &params.session_id).map_err(io_error)?;
    let state = crate::context::journal::load_session(&paths.session_dir(&project, &metadata.id))
        .map_err(RpcError::kernel)?
        .state;
    Ok(if redact {
        crate::host::project_history_redacted(
            &state,
            params.before_message_id,
            params.limit as usize,
        )
    } else {
        crate::host::project_history(&state, params.before_message_id, params.limit as usize)
    })
}

/// The snapshot for `session/attach` and the subscription it was taken with.
/// `begin_attach` admits a live op so `session/close` waits for the
/// registration to finish (plan §9.3). `dream` sessions take a per-
/// subscription frontend guard (§3.2); ordinary sessions hold their
/// resident one in the `Hosted` entry instead.
pub(crate) fn subscribe(
    host: &SessionHost,
    remote: bool,
    dream: bool,
) -> Result<(Snapshot, Attach), RpcError> {
    let metadata = crate::session::load(host.paths(), host.project(), host.session_id())
        .map_err(RpcError::kernel)?;
    // Remote attaches subscribe but never consume the one-shot
    // startup notice — it is reserved for a real local frontend
    // (mobile does not render host notices, so a remote consumer
    // would silently destroy it).
    let (ticket, subscription) = host.begin_attach(!remote).map_err(host_error)?;
    let fallback = host.identity();
    let mut snapshot = convert::snapshot(
        convert::SnapshotSource {
            metadata: &metadata,
            project: host.project(),
            run_id: host.run_id(),
            trace_file: host.trace_file_path(),
            fallback_model: &fallback,
            epoch: subscription.epoch,
            seq: subscription.seq,
        },
        &subscription.snapshot,
    );
    if remote {
        strip_snapshot(&mut snapshot);
    }
    // The guard is created HERE, before the response is even built:
    // a replacement attach then destroys the old task's guard strictly
    // after this one exists, so the worker's frontend count never dips
    // to zero across the swap (§3.2).
    let frontend = dream.then(|| host.worker_runtime().attach_frontend());
    let attach = Attach {
        session_id: host.session_id().to_owned(),
        run_id: host.run_id().to_owned(),
        epoch: subscription.epoch,
        receiver: subscription.receiver,
        ticket: Some(ticket),
        frontend,
    };
    Ok((snapshot, attach))
}

pub(crate) fn attach(
    connection: &Connection,
    session_id: &str,
) -> Result<(Snapshot, Attach), RpcError> {
    let hosted = connection.hosted_scoped(session_id)?;
    subscribe(&hosted.host, connection.is_remote(), hosted.dream)
}

pub(crate) fn detach(
    connection: &Connection,
    params: SessionIdParams,
) -> Result<SessionIdResult, RpcError> {
    connection.hosted_scoped(&params.session_id)?;
    if !connection.detach(&params.session_id) {
        return Err(RpcError::server(
            ErrorCode::SessionNotAttached,
            format!("session {} is not attached", params.session_id),
        ));
    }
    Ok(SessionIdResult {
        session_id: params.session_id,
    })
}

/// Registers a started host, publishes the status and memory notices a
/// client listening from now on has not seen, and emits the catalog change.
fn register(server: &Arc<Server>, host: &SessionHost) -> Arc<Hosted> {
    register_as(server, host, false)
}

/// `register` for sessions whose dream identity is known at open time
/// (§3.2): dream sessions must not carry the resident frontend guard —
/// with zero subscriptions a worker question ends immediately instead
/// of waiting for a desktop that may never come.
fn register_as(server: &Arc<Server>, host: &SessionHost, dream: bool) -> Arc<Hosted> {
    let hosted = server.insert_dream(host.clone(), dream);
    // Terminal-state notifications cover user-facing sessions only
    // (plan stop-notifications): dream/maintenance sessions are daemon
    // infrastructure, never something the user is waiting on.
    if !dream && let Some(center) = server.notify_center() {
        center
            .notifier
            .watch_session(host, &host.project().key, host.recovery_nontrivial());
    }
    host.publish_status();
    spawn_catalog_pump(server, &hosted);
    hosted
}

/// The runner reuses the catalog pump for daemon-created sessions.
pub(crate) fn spawn_catalog_pump_pub(server: &Arc<Server>, hosted: &Arc<Hosted>) {
    spawn_catalog_pump(server, hosted);
}

/// `catalog/changed` on the events that actually change the catalog
/// (plan §11): turn/admin lifecycle (running flags), worker
/// lifecycle/question counts, and every change of the session's
/// published list time (a conversation message persisted, an undo, a
/// clear) — NOT streamed activity/thinking/tool deltas, which arrive on
/// `session/event` and would otherwise trigger a full project+session
/// re-scan per fragment. The pump ends when the host's broadcast closes
/// (after `Closed`).
fn spawn_catalog_pump(server: &Arc<Server>, hosted: &Arc<Hosted>) {
    let server = Arc::downgrade(server);
    let mut receiver = hosted.host.subscribe().receiver;
    let mut list_time = hosted.host.last_message_changes();
    tokio::spawn(async move {
        // The list-time sender lives in the host's context; once it is
        // gone the branch stays off instead of answering at once forever.
        let mut list_time_open = true;
        loop {
            let event = tokio::select! {
                event = receiver.recv() => event,
                changed = list_time.changed(), if list_time_open => {
                    match changed {
                        Ok(()) => {
                            if let Some(server) = server.upgrade() {
                                server.catalog_changed();
                            }
                        }
                        Err(_) => list_time_open = false,
                    }
                    continue;
                }
            };
            match event {
                Ok(sequenced) => {
                    use crate::host::HostEvent;
                    use crate::worker::WorkerEvent;
                    let notify = match sequenced.event.as_ref() {
                        HostEvent::TurnStarted { .. }
                        | HostEvent::TurnEnded { .. }
                        | HostEvent::StopRequested { .. }
                        | HostEvent::AdminStarted { .. }
                        | HostEvent::AdminFinished(_)
                        | HostEvent::Closed
                        | HostEvent::Failed(_) => true,
                        HostEvent::Worker(event) => matches!(
                            event,
                            WorkerEvent::Queued { .. }
                                | WorkerEvent::Started { .. }
                                | WorkerEvent::Candidate { .. }
                                | WorkerEvent::Finished { .. }
                                | WorkerEvent::Failed { .. }
                                | WorkerEvent::InputRequested { .. }
                                | WorkerEvent::InputResolved { .. }
                                | WorkerEvent::ControlReady { .. }
                                | WorkerEvent::ControlResult { .. }
                        ),
                        _ => false,
                    };
                    if notify {
                        if let Some(server) = server.upgrade() {
                            server.catalog_changed();
                        }
                    }
                    if matches!(sequenced.event.as_ref(), HostEvent::Closed) {
                        return;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    });
}

/// Applies a draft's model pick to the loaded configuration before the
/// session exists: resolve the model against the project registry and
/// validate the effort, like `model/switch` + `model/setEffort` do for a
/// hosted session. Errors fail the create; nothing falls back to the
/// default silently.
fn apply_draft_model(
    configured: &mut crate::app_server::server::Configured,
    selection: &DraftModelSelection,
) -> Result<(), RpcError> {
    let registry = &configured.config.registry;
    if configured.identity.provider_id != selection.provider_id
        || configured.identity.model_id != selection.model_id
    {
        let (model_config, identity) = registry
            .resolve_model(&selection.provider_id, &selection.model_id)
            .map_err(RpcError::kernel)?;
        configured.model_config = model_config;
        configured.identity = identity;
    }
    let options = registry
        .effort_options(
            &configured.identity.provider_id,
            &configured.identity.model_id,
        )
        .map_err(RpcError::kernel)?;
    if !options.contains(&selection.effort) {
        return Err(RpcError::kernel(format!(
            "unsupported effort {:?} for {}",
            selection.effort,
            configured.identity.display_name()
        )));
    }
    configured.model_config.effort = selection.effort.clone();
    configured.identity.effort = selection.effort.clone();
    Ok(())
}

/// Session-level overrides (TUI flags) applied to the loaded configuration
/// before the host is built (plan §10.3). Local-only; remote rejects in the
/// dispatch gate.
fn apply_overrides(
    configured: &mut crate::app_server::server::Configured,
    overrides: &SessionOverrides,
) {
    if let Some(steps) = overrides.max_steps {
        configured.config.max_agent_steps = steps as usize;
    }
    if let Some(secs) = overrides.request_timeout_secs {
        configured.config.model_request_timeout = std::time::Duration::from_secs(secs);
    }
    if let Some(secs) = overrides.worker_timeout_secs {
        configured.config.worker_run_timeout = std::time::Duration::from_secs(secs);
    }
    if let Some(trace) = &overrides.trace_file_path {
        // Kept raw: bootstrap resolves it against the host's final
        // working directory, which differs from `cwd` for an isolated
        // checkout.
        configured.config.trace_file_path = Some(trace.clone());
    }
}

/// Deferred creation (plan §7.2): the first message creates the session,
/// hosts it, attaches this connection and starts the turn. Atomic per plan
/// §8.3: the host registers `Starting` (invisible to every external lookup)
/// before the first turn, `mark_ready` linearizes visibility, and a failed
/// `start_turn` closes the host explicitly — the pump does not die with a
/// dropped handle.
pub(crate) async fn create(
    connection: &Connection,
    params: SessionCreateParams,
) -> Result<(SessionCreateResult, Attach), RpcError> {
    if params.prompt.trim().is_empty() {
        return Err(RpcError::invalid_params("prompt must not be empty"));
    }
    let server = &connection.server;
    let remote = connection.is_remote();
    // Resolve the working directory: local clients send `cwd`, remote
    // clients send a granted `projectKey` the server resolves (plan §6);
    // sending both or neither is invalid.
    let (cwd, project) = match (params.cwd, params.project_key, remote) {
        (Some(cwd), None, false) => {
            let requested = std::path::Path::new(&cwd);
            if !requested.is_absolute() {
                return Err(RpcError::server(
                    ErrorCode::InvalidPath,
                    "cwd must be absolute",
                ));
            }
            let cwd = std::fs::canonicalize(requested)
                .ok()
                .filter(|path| path.is_dir())
                .ok_or_else(|| {
                    RpcError::server(ErrorCode::InvalidPath, format!("{cwd} is not a directory"))
                })?;
            let project = crate::project::ProjectIdentity::discover(&cwd)
                .await
                .map_err(|error| RpcError::kernel(format!("[project discovery] {error}")))?;
            (cwd, project)
        }
        (None, Some(project_key), true) => {
            connection.require_project(&project_key)?;
            let Some(daemon) = server.daemon() else {
                return Err(RpcError::kernel("remote access is not enabled"));
            };
            let grant = daemon.grant_for(
                &match connection.auth() {
                    Some(crate::app_server::connection::Auth::Remote { device_id }) => device_id,
                    _ => return Err(RpcError::kernel("remote identity missing")),
                },
                &project_key,
            )?;
            let cwd = std::fs::canonicalize(&grant.root)
                .ok()
                .filter(|path| path.is_dir())
                .ok_or_else(|| {
                    RpcError::server(
                        ErrorCode::GrantStale,
                        "the granted project root no longer exists",
                    )
                })?;
            let project = crate::project::ProjectIdentity::discover(&cwd)
                .await
                .map_err(|error| RpcError::kernel(format!("[project discovery] {error}")))?;
            if project.key != project_key {
                return Err(RpcError::server(
                    ErrorCode::GrantStale,
                    "the granted project root no longer resolves to the granted project",
                ));
            }
            (cwd, project)
        }
        _ => {
            return Err(RpcError::invalid_params(
                "local create sends cwd; remote create sends projectKey — exactly one",
            ));
        }
    };
    crate::session::checkout::refuse_managed(&server.paths, &cwd)
        .map_err(|error| RpcError::server(ErrorCode::InvalidPath, error.to_string()))?;
    // The `opening` lock is NOT held yet: plan §2.1 has every pure
    // validation and the git worktree/branch operations outside it — on
    // a large repository `git worktree add` must not serialize all opens
    // and creates. The lock is taken just before `session::create`,
    // where draining is re-checked.
    let mut configured = server.configure(&project)?;
    if let Some(selection) = &params.model {
        apply_draft_model(&mut configured, selection)?;
    }
    // A bare `effort` (no explicit model pick): applied to the resolved
    // default model through the same validation — the client's pre-turn
    // `/effort` choice, atomically with create, not a later setEffort.
    if params.model.is_none()
        && let Some(effort) = &params.effort
    {
        let selection = DraftModelSelection {
            provider_id: configured.identity.provider_id.clone(),
            model_id: configured.identity.model_id.clone(),
            effort: Some(effort.clone()),
        };
        apply_draft_model(&mut configured, &selection)?;
    }
    if let Some(overrides) = &params.overrides {
        apply_overrides(&mut configured, overrides);
    }
    let title = params
        .prompt
        .split_whitespace()
        .take(8)
        .collect::<Vec<_>>()
        .join(" ");
    // Isolated creation: every pure validation runs before any Git
    // object exists, and the Git operations run outside the `opening`
    // lock — a failure after the branch exists rolls back by
    // OID-conditional delete or reports leftover state.
    let isolation = matches!(
        params.isolation,
        Some(crate::protocol::SessionIsolationKind::Worktree)
    );
    if isolation && connection.is_remote() {
        return Err(RpcError::server(
            ErrorCode::NotAuthorized,
            "isolated sessions cannot be created by remote clients",
        ));
    }
    if isolation && !project.is_git {
        return Err(RpcError::invalid_params(
            "isolated sessions require a Git project",
        ));
    }
    if isolation {
        crate::session::checkout::refuse_managed(&server.paths, &cwd)
            .map_err(|error| RpcError::server(ErrorCode::InvalidPath, error.to_string()))?;
    }
    let session_id = uuid::Uuid::new_v4().to_string();
    let (host_cwd, checkout) = if isolation {
        // The HEAD probe is a blocking Git call like the worktree
        // creation itself: both go to the blocking pool, never onto the
        // async handler's executor thread.
        let base = tokio::task::spawn_blocking({
            let root = project.root.clone();
            move || crate::session::checkout::main_head_commit(&root)
        })
        .await
        .map_err(|error| RpcError::kernel(format!("HEAD probe task: {error}")))?
        .map_err(RpcError::kernel)?
        .ok_or_else(|| {
            RpcError::invalid_params(
                "the project main directory has no HEAD commit; isolated sessions start from committed content",
            )
        })?;
        let checkout = tokio::task::spawn_blocking({
            let paths = server.paths.clone();
            let project = project.clone();
            let session_id = session_id.clone();
            move || crate::session::checkout::prepare(&paths, &project, &session_id, &base)
        })
        .await
        .map_err(|error| RpcError::kernel(format!("checkout preparation task: {error}")))?
        .map_err(RpcError::kernel)?;
        let host_cwd = std::path::PathBuf::from(&checkout.path);
        // A bootstrap or start failure after this point must roll the
        // checkout back: the guard carries the rollback facts.
        (host_cwd, Some(checkout))
    } else {
        (cwd.clone(), None)
    };
    // Publishable state is prepared; the opening lock now serializes
    // host admission. Draining is re-checked inside it so a create
    // admitted before SIGTERM cannot register a host after the fence —
    // a prepared checkout is rolled back instead (plan §2.1 step H).
    let opening = server.opening.lock().await;
    if server.draining() {
        drop(opening);
        if let Some(checkout) = &checkout {
            let p = std::path::PathBuf::from(&checkout.path);
            let base = checkout.base.clone();
            let root = project.root.clone();
            let rollback_paths = server.paths.clone();
            let rollback = tokio::task::spawn_blocking(move || {
                let w = crate::session::checkout::unresolved_worktree_root(&rollback_paths)?;
                crate::session::checkout::rollback(&w, &root, &p, &session_id, &base)
            })
            .await
            .map_err(|join| join.to_string())
            .and_then(|result| result.map_err(|error| error.to_string()));
            if let Err(rollback) = rollback {
                return Err(RpcError::server(
                    ErrorCode::Draining,
                    format!(
                        "the daemon is shutting down; isolated checkout rollback also failed: {rollback}"
                    ),
                ));
            }
        }
        return Err(RpcError::server(
            ErrorCode::Draining,
            "the daemon is shutting down",
        ));
    }
    let created = crate::session::create(
        &server.paths,
        &project,
        &host_cwd,
        &configured.identity.display_with_effort(),
        &title,
        &session_id,
        checkout.clone(),
    );
    let (metadata, guard) = match created {
        Ok(created) => created,
        Err(error) => {
            // The opening lock is released BEFORE the rollback: the Git
            // operations of a rollback can take real time on a large
            // repository, and unrelated host admissions must not wait
            // for them (the rollback only touches this session's
            // checkout, which no admission depends on).
            drop(opening);
            if let Some(checkout) = &checkout {
                let p = std::path::PathBuf::from(&checkout.path);
                let base = checkout.base.clone();
                let root = project.root.clone();
                let rollback_paths = server.paths.clone();
                if let Err(rollback) = tokio::task::spawn_blocking(move || {
                    let w = crate::session::checkout::unresolved_worktree_root(&rollback_paths)?;
                    crate::session::checkout::rollback(&w, &root, &p, &session_id, &base)
                })
                .await
                .map_err(|join| join.to_string())
                .and_then(|result| result.map_err(|error| error.to_string()))
                {
                    return Err(RpcError::kernel(format!(
                        "{error}; isolated checkout rollback also failed: {rollback}"
                    )));
                }
            }
            return Err(RpcError::kernel(error));
        }
    };
    let session_id = metadata.id.clone();
    // Branch ② of plan §8.3: the directory exists; a bootstrap failure
    // before `insert` reports the sessionId and the guard's Drop finishes
    // the lock cleanly.
    let host = server
        .start_host(
            project.clone(),
            configured,
            metadata,
            guard,
            None,
            None,
            None,
            &host_cwd,
        )
        .map_err(|error| error.with_session_id(session_id.clone()))?;
    let hosted = register(&connection.server, &host);
    // Branch ③ of plan §8.3: the host and its pump are up but the first
    // turn could not start. A dropped handle does not stop the pump —
    // close explicitly, unregister, keep the session on disk.
    let turn = match host.start_turn(params.prompt) {
        Ok(turn) => turn,
        Err(error) => {
            // The turn was NOT admitted but the session directory and
            // host exist: cleanup errors are reported on the daemon log,
            // never swallowed, and the reply keeps data.sessionId so the
            // client can see the session was created (plan §8.3 ③).
            if let Err(close_error) = host.close().await {
                eprintln!(
                    "[app-server] create cleanup: host.close failed for {session_id}: {close_error}"
                );
            }
            let _released = hosted
                .frontend
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            server.remove(&session_id);
            return Err(host_error(error).with_session_id(session_id));
        }
    };
    hosted.mark_ready();
    server.catalog_changed();
    let (snapshot, attach) = match subscribe(&host, remote, false) {
        Ok(pair) => pair,
        Err(error) => {
            // The session exists AND the first turn was admitted — the
            // error must not read as "nothing was created". The client
            // can session/attach with data.sessionId (plan §8.3).
            let mut error = error.with_session_id(session_id);
            if let Some(data) = error.data.as_mut() {
                data.turn_admitted = Some(true);
            }
            return Err(error);
        }
    };
    let turn = convert::turn_id(host.run_id(), turn);
    Ok((
        SessionCreateResult {
            session_id,
            project_key: project.key,
            turn_id: turn,
            snapshot,
        },
        attach,
    ))
}

/// `SESSION_OWNED` with the holder, if a live process or another host holds
/// the session.
fn owned_error(
    server: &Server,
    project: &crate::project::ProjectIdentity,
    id: &str,
) -> Result<(), RpcError> {
    let owner =
        crate::session::probe_owner(&server.paths, project, id).map_err(RpcError::kernel)?;
    match owner {
        Owner::None | Owner::Stale { .. } => Ok(()),
        owner => {
            let owner = convert::owner(owner);
            let mut error = RpcError::server(
                ErrorCode::SessionOwned,
                format!("session {id} is held by {owner:?}"),
            );
            if let Some(data) = error.data.as_mut() {
                data.owner = Some(owner);
            }
            Err(error)
        }
    }
}

/// Hosts a stopped session (takes its lock). Already hosted: verifies the
/// project key and, for local opens with `overrides`, that they match the
/// running host's configuration — a mismatch is refused, never silently
/// dropped (plan §6/§10.3).
pub(crate) async fn open(
    connection: &Connection,
    params: SessionOpenParams,
) -> Result<SessionIdResult, RpcError> {
    let server = &connection.server;
    connection.require_project(&params.project_key)?;
    let _opening = server.opening.lock().await;
    if server.draining() {
        return Err(RpcError::server(
            ErrorCode::Draining,
            "the daemon is shutting down",
        ));
    }
    if let Some(hosted) = server.get(&params.session_id) {
        if hosted.host.project().key != params.project_key {
            return Err(RpcError::invalid_params(format!(
                "session {} does not belong to project {}",
                params.session_id, params.project_key
            )));
        }
        if hosted.host.is_closing() {
            return Err(RpcError::server(
                ErrorCode::SessionNotHosted,
                format!("session {} is closing", params.session_id),
            ));
        }
        if let Some(overrides) = &params.overrides
            && !hosted.host.matches_overrides(
                overrides.max_steps,
                overrides.request_timeout_secs,
                overrides.worker_timeout_secs,
                overrides.trace_file_path.as_deref(),
            )
        {
            return Err(RpcError::invalid_params(
                "the hosted session was opened with different overrides",
            ));
        }
        return Ok(SessionIdResult {
            session_id: params.session_id,
        });
    }
    let (project, metadata) =
        crate::session::locate(&server.paths, &params.project_key, &params.session_id)
            .map_err(io_error)?;
    owned_error(server, &project, &metadata.id)?;
    let (guard, acquire) = match crate::session::acquire(&server.paths, &project, &metadata.id) {
        Ok(acquired) => acquired,
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
            // Taken between the probe and the lock.
            owned_error(server, &project, &metadata.id)?;
            return Err(RpcError::kernel(error));
        }
        Err(error) => return Err(RpcError::kernel(error)),
    };
    // Re-read under the lock: the pre-lock copy may be stale.
    let metadata =
        crate::session::load(&server.paths, &project, &metadata.id).map_err(RpcError::kernel)?;
    // v1 resumes in its recorded directory; v2 verifies its managed
    // checkout and never falls back to the main directory.
    let cwd = crate::session::checkout_cwd(&server.paths, &project, &metadata)
        .map_err(|error| RpcError::server(ErrorCode::InvalidPath, error.to_string()))?;
    // A remote open must stay inside the granted root for v1 sessions;
    // an isolated session accepts only its own verified checkout path —
    // never a `w/` prefix match.
    if connection.is_remote() {
        let inside = if metadata.checkout.is_some() {
            true // checkout_cwd already verified exactly this path
        } else {
            std::fs::canonicalize(&cwd)
                .map(|canonical| canonical.starts_with(&project.root))
                .unwrap_or(false)
        };
        if !inside {
            return Err(RpcError::server(
                ErrorCode::InvalidPath,
                "the session directory is outside the granted project root",
            ));
        }
    }
    let resumed =
        crate::session::mark_resumed(&server.paths, &project, metadata, &guard, &acquire, &cwd)
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    RpcError::server(
                        ErrorCode::InvalidPath,
                        format!(
                            "session directory {} is unavailable: {error}",
                            cwd.display()
                        ),
                    )
                } else {
                    RpcError::kernel(error)
                }
            })?;
    let cwd = std::path::PathBuf::from(&resumed.metadata.last_cwd);
    let mut configured = server.configure(&project)?;
    if let Some(overrides) = &params.overrides {
        apply_overrides(&mut configured, overrides);
    }
    // Dream sessions of the dreaming project open with their identity
    // (§3.2): the worker frontend is the set of live subscriptions,
    // not a resident daemon guard.
    let dream = project.key
        == crate::memory::dream::dreaming_project(server.paths.root())
            .map(|identity| identity.key)
            .unwrap_or_default();
    let host = server.start_host(
        project,
        configured,
        resumed.metadata,
        guard,
        Some(resumed.context),
        resumed.context_writer,
        Some(resumed.recovery),
        &cwd,
    )?;
    let hosted = register_as(&connection.server, &host, dream);
    hosted.mark_ready();
    server.catalog_changed();
    Ok(SessionIdResult {
        session_id: params.session_id,
    })
}

/// The daemon-owned close sequence (plan §9.3): fence is already set by
/// `request_close`; stop first — waiting turns/admins see the gate — then
/// drain admitted tickets, wait for the turn, close the host, release the
/// frontend guard (workers see Cancel before losing their frontend, §9.2).
async fn run_close(hosted: &Arc<Hosted>) -> Result<Option<String>, String> {
    // Test-only fault: lets drain-failure paths run against a real host
    // without corrupting any session on disk. cfg(test) only — the
    // shipped daemon cannot fail a close this way.
    #[cfg(test)]
    if CLOSE_TEST_FAIL.swap(false, std::sync::atomic::Ordering::AcqRel) {
        return Err("injected close failure".to_owned());
    }
    match hosted.host.stop(crate::stop_gate::StopCause::GracefulExit) {
        Ok(_) | Err(HostError::NotRunning) | Err(HostError::Failed) | Err(HostError::Closing) => {}
        Err(error) => return Err(error.to_string()),
    }
    hosted.host.wait_inflight_zero().await;
    hosted.host.wait_idle().await;
    let outcome = hosted
        .host
        .close_with_outcome()
        .await
        .map_err(|error| error.to_string())?;
    // After `close` the host cannot run again; release the worker frontend
    // so backend processes see the close through their usual semantics.
    let _released = hosted
        .frontend
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    match outcome {
        HostCloseOutcome::Clean => Ok(None),
        HostCloseOutcome::GuardStopWarning(warning) => Ok(Some(warning)),
    }
}

/// Admits a close and spawns the daemon-owned runner when this caller won
/// the runner slot; returns the shared outcome to wait on, or the finished
/// warning when the session was already closed.
pub(crate) async fn coordinated_close(
    server: Arc<Server>,
    hosted: Arc<Hosted>,
    cancel_workers: bool,
) -> Result<Option<String>, RpcError> {
    let shared = match hosted.request_close(cancel_workers)? {
        CloseAdmission::AlreadyClosed(warning) => return Ok(warning),
        CloseAdmission::Runner(shared) => {
            let runner_hosted = hosted.clone();
            let runner = shared.clone();
            let runner_server = server.clone();
            tokio::spawn(async move {
                let result = run_close(&runner_hosted).await;
                // The runner alone does the registry teardown — a
                // waiter that learned "closed" first must not remove a
                // session that was re-opened under the same id while
                // this close still ran (plan §9.3).
                if result.is_ok() {
                    {
                        // Remove + detach inside ONE `opening` hold: a
                        // session/open on the same id queues behind the
                        // close teardown (create/open take `opening`), so
                        // no new host can be attached and then severed
                        // by this runner's detach (plan §9.3).
                        let _opening = runner_server.opening.lock().await;
                        runner_server.remove_same(&runner_hosted);
                        runner_server.detach_all(runner_hosted.host.session_id());
                    }
                    runner_server.catalog_changed();
                }
                // Publish AFTER real teardown, under the busy lock —
                // the same serialization close_admission used — so a
                // `Done` never advertises "closed" while the registry
                // still shows the host, and a `Done(Err)` stays
                // retryable under the closing fence.
                runner_hosted.host.under_busy_lock(|| {
                    {
                        let mut slot = runner
                            .result
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *slot = Some(result.clone());
                    }
                    {
                        let mut slot = runner_hosted
                            .close
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *slot = crate::app_server::server::CloseSlot::Done(result);
                    }
                });
                runner.notify.notify_waiters();
            });
            shared
        }
        CloseAdmission::Waiter(shared) => shared,
    };
    // Waiters only read the shared result — the runner already did the
    // registry teardown before publishing it.
    await_close(&shared).await.map_err(RpcError::kernel)
}

/// `session/close` (Local): admission under the host busy mutex, then a
/// daemon-owned runner finishes regardless of the caller's connection
/// (plan §9.3). Concurrent closes share the runner's result.
pub(crate) async fn close(
    connection: &Connection,
    params: SessionCloseParams,
) -> Result<SessionCloseResult, RpcError> {
    let server = connection.server.clone();
    let hosted = server.hosted(&params.session_id)?;
    let warning = coordinated_close(server, hosted, params.cancel_workers).await?;
    Ok(SessionCloseResult {
        session_id: params.session_id,
        warning,
    })
}

async fn await_close(shared: &Arc<CloseShared>) -> Result<Option<String>, String> {
    loop {
        let notified = shared.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if let Some(result) = shared
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return result;
        }
        notified.await;
    }
}

/// Force-quit for the desktop's second Ctrl+C / quit-without-confirmation:
/// kills every verified worker of the session, persists the `forced_exit`
/// marker, and replies. The caller exits the process right after; nothing
/// is auto-resumed — the next open recovers context from the facts left
/// behind. Legacy stdio only; the daemon rejects it in the dispatch gate
/// (plan §9.3: the daemon-level escape is `daemon/forceExit`).
pub(crate) async fn force_exit(
    connection: &Connection,
    params: SessionIdParams,
) -> Result<SessionIdResult, RpcError> {
    let server = &connection.server;
    let hosted = {
        let _opening = server.opening.lock().await;
        server.hosted(&params.session_id)?
    };
    let session_id = hosted.host.session_id().to_owned();
    let host = hosted.host.clone();
    // The verification reads live process state; do it off the async
    // worker so a wedged ps/proc read cannot stall the quit path.
    tokio::task::spawn_blocking(move || host.force_exit())
        .await
        .map_err(|error| RpcError::kernel(error.to_string()))?;
    Ok(SessionIdResult { session_id })
}

/// Legacy stdio shutdown: the sidecar's client is gone (stdin EOF) and
/// every hosted session closes in the §9.3 order.
pub(crate) async fn shutdown_all(connection: &Connection) -> Vec<String> {
    let server = &connection.server;
    let hosted = {
        let _opening = server.opening.lock().await;
        let hosted = server.all();
        for entry in &hosted {
            server.remove(entry.host.session_id());
        }
        hosted
    };
    let mut failures = Vec::new();
    for entry in hosted {
        if let Err(error) = run_close(&entry).await {
            let failure = format!(
                "closing session {} failed: {}",
                entry.host.session_id(),
                error
            );
            eprintln!("[app-server] {failure}");
            failures.push(failure);
        }
    }
    failures
}

/// Locks a session this server does not host, or fails with
/// `SESSION_OWNED`.
fn lock_unhosted(
    server: &Server,
    params: &SessionRef,
) -> Result<
    (
        crate::project::ProjectIdentity,
        crate::session::SessionGuard,
    ),
    RpcError,
> {
    let (project, metadata) =
        crate::session::locate(&server.paths, &params.project_key, &params.session_id)
            .map_err(io_error)?;
    owned_error(server, &project, &metadata.id)?;
    let (guard, _recovery) = crate::session::acquire(&server.paths, &project, &metadata.id)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::WouldBlock {
                RpcError::server(ErrorCode::SessionOwned, error.to_string())
            } else {
                RpcError::kernel(error)
            }
        })?;
    Ok((project, guard))
}

fn hosted_here(server: &Server, params: &SessionRef) -> Result<Option<Arc<Hosted>>, RpcError> {
    let Some(hosted) = server.get(&params.session_id) else {
        return Ok(None);
    };
    if hosted.host.project().key != params.project_key {
        return Err(RpcError::invalid_params(format!(
            "session {} does not belong to project {}",
            params.session_id, params.project_key
        )));
    }
    Ok(Some(hosted))
}

pub(crate) fn rename(
    connection: &Connection,
    params: SessionRenameParams,
) -> Result<SessionIdResult, RpcError> {
    let server = &connection.server;
    if params.title.trim().is_empty() {
        return Err(RpcError::invalid_params("title must not be empty"));
    }
    let reference = SessionRef {
        project_key: params.project_key,
        session_id: params.session_id,
    };
    match hosted_here(server, &reference)? {
        // The host already holds the lock; `rename` takes a live ticket.
        Some(hosted) => hosted.host.rename(&params.title).map_err(host_error)?,
        None => {
            let (project, guard) = lock_unhosted(server, &reference)?;
            crate::session::rename_locked(
                &server.paths,
                &project,
                &reference.session_id,
                &guard,
                &params.title,
            )
            .map_err(RpcError::kernel)?;
            guard.stop().map_err(RpcError::kernel)?;
        }
    }
    server.catalog_changed();
    Ok(SessionIdResult {
        session_id: reference.session_id,
    })
}

fn refuse_hosted(server: &Server, params: &SessionRef) -> Result<(), RpcError> {
    if hosted_here(server, params)?.is_some() {
        let mut error = RpcError::server(
            ErrorCode::SessionOwned,
            "this server hosts the session; close it first",
        );
        if let Some(data) = error.data.as_mut() {
            data.owner = Some(SessionOwner::ThisServer);
        }
        return Err(error);
    }
    Ok(())
}

pub(crate) fn archive(
    connection: &Connection,
    params: SessionRef,
) -> Result<SessionIdResult, RpcError> {
    let server = &connection.server;
    refuse_hosted(server, &params)?;
    let (project, guard) = lock_unhosted(server, &params)?;
    crate::session::archive_locked(&server.paths, &project, &params.session_id, &guard)
        .map_err(RpcError::kernel)?;
    guard.stop().map_err(RpcError::kernel)?;
    server.catalog_changed();
    Ok(SessionIdResult {
        session_id: params.session_id,
    })
}

/// Permanently deletes an unhosted session. The kernel decides the
/// inspect/confirm semantics (§2.5): isolated sessions answer a bare
/// delete with `CONFIRMATION_REQUIRED` and the report, never with a
/// mistaken `deleted: true`. Runs on the blocking pool; the `opening`
/// lock is never held, so a user reading a report cannot stall creation.
pub(crate) async fn delete(
    connection: &Connection,
    params: SessionDeleteParams,
) -> Result<SessionDeleteResult, RpcError> {
    let server = &connection.server;
    let reference = SessionRef {
        project_key: params.project_key.clone(),
        session_id: params.session_id.clone(),
    };
    refuse_hosted(server, &reference)?;
    if params.inspect == Some(true) && params.confirm.is_some() {
        return Err(RpcError::invalid_params(
            "inspect and confirm are mutually exclusive",
        ));
    }
    let request = if params.inspect == Some(true) {
        crate::session::DeleteRequest::Inspect
    } else if let Some(confirm) = &params.confirm {
        if confirm.digest.trim().is_empty() {
            return Err(RpcError::invalid_params("confirm.digest is required"));
        }
        let branch = match confirm.branch.as_deref() {
            None => None,
            Some("keep") => Some(crate::session::DeleteBranchChoice::Keep),
            Some("delete") => Some(crate::session::DeleteBranchChoice::Delete),
            Some(_) => {
                return Err(RpcError::invalid_params(
                    "confirm.branch must be `keep` or `delete`",
                ));
            }
        };
        crate::session::DeleteRequest::Confirm {
            digest: confirm.digest.clone(),
            branch,
        }
    } else {
        crate::session::DeleteRequest::Bare
    };
    let paths = server.paths.clone();
    let project_key = params.project_key.clone();
    let session_id = params.session_id.clone();
    let outcome = tokio::task::spawn_blocking(
        move || -> Result<crate::session::DeleteOutcome, crate::session::DeleteError> {
            let (project, _metadata) = crate::session::locate(&paths, &project_key, &session_id)
                .map_err(crate::session::DeleteError::Io)?;
            crate::session::delete(&paths, &project, &session_id, request)
        },
    )
    .await
    .map_err(|error| RpcError::kernel(format!("delete task: {error}")))?;
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(crate::session::DeleteError::ConfirmationRequired { report }) => {
            let mut error = RpcError::server(
                ErrorCode::ConfirmationRequired,
                "this deletion needs a confirmation bound to the current state digest; nothing was deleted",
            );
            if let Some(data) = error.data.as_mut() {
                data.delete_report = Some(report);
            }
            return Err(error);
        }
        Err(crate::session::DeleteError::InvalidParams(message)) => {
            return Err(RpcError::invalid_params(message));
        }
        Err(crate::session::DeleteError::Io(error)) => return Err(RpcError::kernel(error)),
    };
    if outcome.deleted {
        server.catalog_changed();
    }
    Ok(SessionDeleteResult {
        session_id: params.session_id,
        deleted: outcome.deleted,
        report: outcome.report,
        retained_branch: outcome.retained_branch,
        leftover: outcome.leftover,
        warnings: outcome.warnings,
    })
}

/// Tail fork of a session (local only). Hosted idle sources go through
/// the host's admin claim; unhosted sources are locked directly. Sources
/// with pending recovery are refused: open the source once first.
pub(crate) async fn fork(
    connection: &Connection,
    params: SessionForkParams,
) -> Result<SessionForkResult, RpcError> {
    let server = &connection.server;
    if connection.is_remote() {
        return Err(RpcError::server(
            ErrorCode::NotAuthorized,
            "session/fork is not available to remote clients",
        ));
    }
    let reference = SessionRef {
        project_key: params.project_key.clone(),
        session_id: params.session_id.clone(),
    };
    let target = if matches!(
        params.isolation,
        Some(crate::protocol::SessionIsolationKind::Worktree)
    ) {
        crate::session::ForkTarget::Worktree
    } else {
        crate::session::ForkTarget::MainDirectory
    };
    // Hosted source: the host's own admin claim takes the snapshot, so a
    // busy turn is a clean Busy answer instead of a lock race.
    if let Some(hosted) = server.get(&params.session_id) {
        if hosted.host.project().key != params.project_key {
            return Err(RpcError::invalid_params(format!(
                "session {} does not belong to project {}",
                params.session_id, params.project_key
            )));
        }
        let title = params.title.clone();
        let host = hosted.host.clone();
        let forked = tokio::task::spawn_blocking(move || {
            host.fork_source_blocking(title.as_deref(), target)
        })
        .await
        .map_err(|error| RpcError::kernel(format!("fork task: {error}")))?
        .map_err(host_error)?;
        server.catalog_changed();
        return Ok(SessionForkResult {
            session_id: forked.metadata.id,
            project_key: params.project_key,
            checkout: forked
                .checkout
                .map(|checkout| crate::protocol::SessionIsolation {
                    branch: checkout.branch,
                }),
        });
    }
    refuse_hosted(server, &reference)?;
    let paths = server.paths.clone();
    let project_key = params.project_key.clone();
    let session_id = params.session_id.clone();
    let title = params.title.clone();
    let paths2 = server.paths.clone();
    let project_key2 = params.project_key.clone();
    let session_id2 = params.session_id.clone();
    let forked = tokio::task::spawn_blocking(move || {
        let (project, _metadata) = crate::session::locate(&paths, &project_key, &session_id)?;
        crate::session::cli_fork::fork_unmanaged(
            &paths,
            &project,
            &session_id,
            title.as_deref(),
            target,
        )
    })
    .await
    .map_err(|error| RpcError::kernel(format!("fork task: {error}")))?
    .map_err(|error| {
        // A live external holder (another process owns the flock) is
        // SESSION_OWNED with the owner probe — not a kernel error: the
        // session is healthy, it is just not ours to fork right now.
        if error.kind() == std::io::ErrorKind::WouldBlock {
            let mut rpc = RpcError::server(ErrorCode::SessionOwned, error.to_string());
            if let Ok((project, _)) = crate::session::locate(&paths2, &project_key2, &session_id2)
                && let Ok(owner) = crate::session::probe_owner(&paths2, &project, &session_id2)
            {
                let owner = convert::owner(owner);
                if let Some(data) = rpc.data.as_mut() {
                    data.owner = Some(owner);
                }
            }
            rpc
        } else {
            RpcError::kernel(error)
        }
    })?;
    server.catalog_changed();
    Ok(SessionForkResult {
        session_id: forked.metadata.id,
        project_key: params.project_key,
        checkout: forked
            .checkout
            .map(|checkout| crate::protocol::SessionIsolation {
                branch: checkout.branch,
            }),
    })
}

/// Test-only: arms a one-shot failure of the next `run_close` — the
/// drain/retry paths (B4) are exercised against a real hosted session
/// without touching its data.
#[cfg(test)]
static CLOSE_TEST_FAIL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
pub(crate) fn arm_close_failure() {
    CLOSE_TEST_FAIL.store(true, std::sync::atomic::Ordering::Release);
}

#[cfg(test)]
mod tests {
    /// B4: an injected close failure is counted by the drain — and the
    /// next drain retries the same session instead of the daemon having
    /// exited around a fake "closed". The fixture host is real; the
    /// fault flips only the close outcome.
    #[tokio::test]
    async fn drain_failure_is_counted_and_retried() {
        let fixture = crate::host::test_host_fixture();
        let server = std::sync::Arc::new(crate::app_server::server::Server::new(
            fixture.paths.clone(),
        ));
        let hosted = server.insert(fixture.host.clone());
        hosted.mark_ready();

        super::arm_close_failure();
        let failures = crate::daemon::serve::drain_and_close(&server).await;
        assert_eq!(failures, 1, "the injected close failure was not counted");

        // The session is still hosted (nothing was torn down) and the
        // retry — the path the daemon takes after another signal —
        // closes it for real.
        assert!(server.hosted(fixture.host.session_id()).is_ok());
        let failures = crate::daemon::serve::drain_and_close(&server).await;
        assert_eq!(failures, 0, "the retried close did not succeed");
        assert!(server.hosted(fixture.host.session_id()).is_err());
    }
    /// A real git project + home + server fixture for the create
    /// rollback tests: the create handler runs the real validation, the
    /// real prepare, and the real rollback.
    struct CreateFixture {
        scratch: std::path::PathBuf,
        project_root: std::path::PathBuf,
        paths: crate::project::RuagentPaths,
        server: std::sync::Arc<crate::app_server::server::Server>,
    }

    impl Drop for CreateFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.scratch);
        }
    }

    fn create_fixture() -> CreateFixture {
        use std::os::unix::fs::PermissionsExt;
        let scratch = std::env::temp_dir().join(format!("ruagent-ut-{}", uuid::Uuid::new_v4()));
        let home = scratch.join("home");
        let project_root = scratch.join("project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project_root).unwrap();
        let project_root = std::fs::canonicalize(&project_root).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            home.join("config.toml"),
            "defaultProvider = \"local\"\ndefaultModel = \"first\"\n\
             [providers.local]\nbaseUrl = \"http://127.0.0.1:1/v1\"\n\
             api = \"responses\"\napiKey = \"ut-no-network\"\n\
             [[providers.local.models]]\nid = \"first\"\nname = \"First\"\n\
             contextWindow = 110000\nmaxInputTokens = 100000\nmaxOutputTokens = 10000\n",
        )
        .unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&project_root)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {:?}: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(project_root.join("file"), "one").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);
        let paths = crate::project::RuagentPaths::from_root_for_test(home);
        let server = std::sync::Arc::new(crate::app_server::server::Server::new(paths.clone()));
        CreateFixture {
            scratch,
            project_root,
            paths,
            server,
        }
    }

    /// Leftover check: only a confirmed NotFound means the namespace is
    /// empty; any other read error fails honestly instead of reporting
    /// zero leftovers.
    fn worktree_leftovers(w: &std::path::Path) -> usize {
        match std::fs::read_dir(w) {
            Ok(entries) => entries
                .map(|entry| entry.expect("unreadable leftover entry"))
                .count(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => panic!("cannot read the managed namespace {}: {error}", w.display()),
        }
    }

    /// stage1 review P2 (item 6, create rollback): a draining create
    /// rolls the prepared checkout back in a blocking task WITHOUT the
    /// `opening` lock held. The probe runs once, synchronously, inside
    /// the REAL rollback entry, keyed by this fixture's project root —
    /// non-blocking `try_lock` on `server.opening`, result sent one-way;
    /// the rollback never waits for the test. The observer has one total
    /// deadline and panics straight away on timeout.
    #[tokio::test]
    async fn draining_create_rolls_back_without_the_opening_lock() {
        let fixture = create_fixture();
        let paths = fixture.paths.clone();
        let project_root = fixture.project_root.clone();
        let server = fixture.server.clone();
        let (outbound, mut drops) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
        let connection = crate::app_server::connection::Connection::new(
            server.clone(),
            crate::app_server::connection::Transport::Local,
            outbound,
        );
        server.set_draining();
        // The probe: keyed by THIS fixture's canonical project root, one
        // non-blocking `try_lock` probe inside the real rollback entry,
        // result sent one-way. The rollback never waits for the test.
        let (tx, rx) = std::sync::mpsc::channel();
        let server_probe = server.clone();
        crate::session::checkout::install_rollback_probe(
            &project_root,
            Box::new(move || {
                let free = server_probe.opening.try_lock().is_ok();
                let _ = tx.send(free);
            }),
        );
        let prompt = "isolated create during drain".to_owned();
        let creating = tokio::spawn({
            let connection = connection.clone();
            let cwd = project_root.to_string_lossy().into_owned();
            async move {
                super::create(
                    &connection,
                    crate::protocol::SessionCreateParams {
                        cwd: Some(cwd),
                        project_key: None,
                        model: None,
                        effort: None,
                        overrides: None,
                        isolation: Some(crate::protocol::SessionIsolationKind::Worktree),
                        prompt,
                    },
                )
                .await
            }
        });
        // ONE total deadline; a timeout is the failure itself — never a
        // join of the create first.
        let opening_free = tokio::task::spawn_blocking(move || {
            rx.recv_timeout(std::time::Duration::from_secs(15))
        })
        .await
        .unwrap()
        .expect("the rollback probe never ran — the draining create never rolled back");
        assert!(
            opening_free,
            "the opening lock must be free at the moment the rollback executes"
        );
        let outcome = creating.await.unwrap();
        assert!(outcome.is_err(), "a draining create never succeeds");
        let w = paths.root().join("w");
        assert_eq!(
            worktree_leftovers(&w),
            0,
            "the rolled-back checkout must be gone"
        );
        drop(drops);
    }

    /// stage1 recheck C: the `session::create`-FAILURE rollback branch
    /// (the one draining never exercises) runs without the `opening`
    /// lock. The create error is real: the sessions directory is made
    /// unwritable after prepare, so `session::create` genuinely fails —
    /// while the checkout is real and its rollback really runs. Deleting
    /// the handler's `drop(opening)` must turn this test red.
    #[tokio::test]
    async fn create_failure_rolls_back_without_the_opening_lock() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = create_fixture();
        let paths = fixture.paths.clone();
        let project_root = fixture.project_root.clone();
        let server = fixture.server.clone();
        let (outbound, mut drops) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
        let connection = crate::app_server::connection::Connection::new(
            server.clone(),
            crate::app_server::connection::Transport::Local,
            outbound,
        );
        // The probe: same discipline as the draining test.
        let (tx, rx) = std::sync::mpsc::channel();
        let server_probe = server.clone();
        crate::session::checkout::install_rollback_probe(
            &project_root,
            Box::new(move || {
                let free = server_probe.opening.try_lock().is_ok();
                let _ = tx.send(free);
            }),
        );
        // Sabotage the session store AFTER prepare would succeed but
        // BEFORE create runs: the project sessions directory exists (the
        // prepare path does not need it) and is read-only, so the real
        // `session::create` fails with a real io error.
        let key = crate::project::ProjectIdentity::from_recorded_root(&project_root, true)
            .unwrap()
            .key;
        let sessions_dir = paths.root().join("projects").join(&key).join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::set_permissions(&sessions_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let prompt = "isolated create failing inside the store".to_owned();
        let creating = tokio::spawn({
            let connection = connection.clone();
            let cwd = project_root.to_string_lossy().into_owned();
            async move {
                super::create(
                    &connection,
                    crate::protocol::SessionCreateParams {
                        cwd: Some(cwd),
                        project_key: None,
                        model: None,
                        effort: None,
                        overrides: None,
                        isolation: Some(crate::protocol::SessionIsolationKind::Worktree),
                        prompt,
                    },
                )
                .await
            }
        });
        // ONE total deadline; timeout is the failure itself.
        let opening_free = tokio::task::spawn_blocking(move || {
            rx.recv_timeout(std::time::Duration::from_secs(15))
        })
        .await
        .unwrap()
        .expect("the rollback probe never ran — the create failure never rolled back");
        assert!(
            opening_free,
            "the opening lock must be free at the moment the rollback executes —              deleting the handler's drop(opening) must turn this red"
        );
        let outcome = creating.await.unwrap();
        // Restore write permission before checking the leftovers (the
        // fixture cleanup needs it too).
        std::fs::set_permissions(&sessions_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            outcome.is_err(),
            "create against an unwritable session store must fail"
        );
        // The checkout was real and is really rolled back.
        let w = paths.root().join("w");
        assert_eq!(
            worktree_leftovers(&w),
            0,
            "the rolled-back checkout must be gone"
        );
        drop(drops);
    }
}
