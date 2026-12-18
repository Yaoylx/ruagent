//! `dream/status`, `dream/configure`, `dream/run` (§3.5, introduced in protocol v6):
//! the wire surface of the daemon's dreaming runner — LOCAL-ONLY: the
//! remote whitelist admits none of them, and `dream/changed` is
//! emitted to initialized local connections only. Diagnostics
//! (`lastResult` details, the workspace root, session ids) may
//! therefore carry local information freely — they never cross a
//! remote boundary. The reads run on the blocking pool because they
//! scan memory and git.

use super::super::{connection::Connection, server::Server};
use crate::memory::dream::{DreamConfig, DreamState, DreamStrategy, dream_dir};
use crate::protocol::*;
use std::sync::Arc;

fn wire_strategy(strategy: DreamStrategy) -> DreamStrategyWire {
    match strategy {
        DreamStrategy::Off => DreamStrategyWire::Off,
        DreamStrategy::Notes => DreamStrategyWire::Notes,
        DreamStrategy::NotesAndBranch => DreamStrategyWire::NotesAndBranch,
    }
}

fn wire_head(head: crate::memory::ReviewedHead) -> DreamHead {
    DreamHead {
        reference: head.reference,
        oid: head.oid,
    }
}

/// The project key must name a real source project — never the dreaming
/// workspace itself, which is internal infrastructure (§3.5) and does
/// not dream.
fn source_project(
    connection: &Connection,
    project_key: &str,
) -> Result<crate::project::ProjectIdentity, RpcError> {
    connection.require_project(project_key)?;
    let project = super::workers::project_by_key(&connection.server, project_key)?;
    let dreaming = crate::memory::dream::dreaming_project(connection.server.paths.root())
        .map(|identity| identity.key)
        .unwrap_or_default();
    if project.key == dreaming {
        return Err(RpcError::invalid_params(
            "the dreaming workspace does not dream",
        ));
    }
    Ok(project)
}

/// The runner the daemon started. The legacy stdio sidecar has none —
/// dreaming is daemon infrastructure, and the honest answer is a
/// refusal, not a fake queue.
fn runner(server: &Server) -> Result<Arc<super::super::dream_runner::DreamRunner>, RpcError> {
    server.dream_runner().ok_or_else(|| {
        RpcError::kernel("dreaming runs on the daemon; this server does not host the dream runner")
    })
}

/// Everything `dream/status` reports, gathered on the blocking pool:
/// config and state files, the wiki's CURRENT facts, undigested notes,
/// branch candidates and tips — all disk and git facts.
fn gather_status(
    server: &Server,
    project: &crate::project::ProjectIdentity,
) -> Result<DreamStatusResult, String> {
    let dir = dream_dir(server.paths.root(), project);
    let configured = dir.join("config.toml").is_file();
    let config = DreamConfig::load(&dir).map_err(|error| error.to_string())?;
    let state = DreamState::load(&dir).map_err(|error| error.to_string())?;
    let service = crate::memory::MemoryService::new(&server.paths, project);
    let (undigested, _) = service
        .undigested_notes(&project.key)
        .map_err(|error| error.to_string())?;
    let wiki = service
        .read_wiki_meta(crate::memory::Scope::Project, Some(&project.key))
        .map_err(|error| error.to_string())?;
    let (wiki_version, content_version, reviewed_head) = match wiki {
        Some((version, publish, _)) => (
            Some(version),
            publish.content_version,
            publish.reviewed_head.map(wire_head),
        ),
        None => (None, None, None),
    };
    let branch_candidates = crate::memory::dream::branch_candidates(&project.root)
        .map_err(|error| error.to_string())?
        .map(|candidates| DreamBranchCandidates {
            candidates: candidates.candidates,
            reliable: candidates.reliable,
        });
    let current_head = if config.strategy == DreamStrategy::NotesAndBranch {
        config
            .branch
            .as_deref()
            .filter(|reference| crate::memory::dream::valid_branch_binding(reference))
            .and_then(|reference| {
                crate::memory::dream::ref_tip(&project.root, reference)
                    .ok()
                    .flatten()
                    .map(|oid| DreamHead {
                        reference: reference.to_owned(),
                        oid,
                    })
            })
    } else {
        None
    };
    // The dreaming workspace project: the desktop needs its key and
    // root to open the continuous dream session (§5). This answer is
    // local-only by the dispatch whitelist, so the local root is
    // reportable here — it never crosses a remote boundary because no
    // remote call reaches this handler at all.
    let dreaming_project = crate::memory::dream::dreaming_project(server.paths.root())
        .ok()
        .map(|identity| DreamingProjectInfo {
            key: identity.key,
            root: Some(identity.root.to_string_lossy().into_owned()),
            display_name: identity.display_name,
            is_git: identity.is_git,
        });
    let last_result = state.last_result.as_ref().map(|outcome| match outcome {
        crate::memory::dream::RunOutcome::Published { version } => {
            format!("published v{version:04}")
        }
        crate::memory::dream::RunOutcome::NoPublish { detail } => detail.clone(),
    });
    Ok(DreamStatusResult {
        project_key: project.key.clone(),
        configured,
        strategy: wire_strategy(config.strategy),
        recommended: DreamStrategyWire::Notes,
        branch: config.branch.clone(),
        branch_candidates,
        run: DreamRunState {
            running: state.running.is_some(),
            pending_manual: state.pending.manual,
            pending_auto: state.pending.auto,
            last_result,
        },
        content_version,
        wiki_version,
        undigested_notes: undigested.len() as u32,
        reviewed_head,
        current_head,
        session_id: state.session_id.clone(),
        dreaming_project,
    })
}

pub(crate) async fn status(
    connection: &Connection,
    params: DreamProjectParams,
) -> Result<DreamStatusResult, RpcError> {
    let project = source_project(connection, &params.project_key)?;
    let server = connection.server.clone();
    tokio::task::spawn_blocking(move || gather_status(&server, &project))
        .await
        .map_err(|error| RpcError::kernel(format!("dream/status task: {error}")))?
        .map_err(RpcError::kernel)
}

pub(crate) async fn configure(
    connection: &Connection,
    params: DreamConfigureParams,
) -> Result<DreamConfigureResult, RpcError> {
    let project = source_project(connection, &params.project_key)?;
    let server = connection.server.clone();
    let runner = runner(&server)?;
    let strategy = match params.strategy {
        DreamStrategyWire::Off => DreamStrategy::Off,
        DreamStrategyWire::Notes => DreamStrategy::Notes,
        DreamStrategyWire::NotesAndBranch => DreamStrategy::NotesAndBranch,
    };
    // `notes_and_branch` requires the binding (§3.4); a stray branch on
    // the other strategies is meaningless input, not a silent default.
    let config = DreamConfig {
        strategy,
        branch: params.branch.clone(),
    };
    if strategy != DreamStrategy::NotesAndBranch && params.branch.is_some() {
        return Err(RpcError::invalid_params(
            "branch is meaningful only with notes_and_branch",
        ));
    }
    let key = project.key.clone();
    tokio::task::spawn_blocking(move || {
        super::super::dream_runner::configure(&server, &runner, &project, &config)
    })
    .await
    .map_err(|error| RpcError::kernel(format!("dream/configure task: {error}")))?
    .map_err(RpcError::kernel)?;
    super::super::dream_runner::emit_dream_changed(&connection.server, &key).await;
    Ok(DreamConfigureResult { project_key: key })
}

pub(crate) async fn run(
    connection: &Connection,
    params: DreamProjectParams,
) -> Result<DreamRunResult, RpcError> {
    let project = source_project(connection, &params.project_key)?;
    let server = connection.server.clone();
    let runner = runner(&server)?;
    let key = project.key.clone();
    // Persist AND admission inside ONE hold of the admission mutex
    // (§3.5): the bit this request writes can only ever be consumed
    // inside that same lock, so the receipt is exact — `started` means
    // this very request's bit fed the turn that just started; two
    // concurrent same-project runs can never both answer `started`
    // for a single run. `queued` means the bit is still armed at
    // receipt time: exactly one follow-up run is owed, and runs
    // queued while another run is in flight merge into that one
    // follow-up. The lock never crosses a model round trip — the
    // attempt ends where the turn starts; preparation is local
    // disk-and-process work.
    let attempt = super::super::dream_runner::admit_manual(&server, &runner, &project)
        .await
        .map_err(RpcError::kernel)?;
    let result = match attempt {
        super::super::dream_runner::Attempt::Claimed => DreamRunAdmission::Started,
        super::super::dream_runner::Attempt::HostBusy
        | super::super::dream_runner::Attempt::SlotBusy
        | super::super::dream_runner::Attempt::ForeignRunning
        | super::super::dream_runner::Attempt::NotWanted => DreamRunAdmission::Queued,
        super::super::dream_runner::Attempt::Failed(detail) => {
            // The bit persists even here — the receipt is an error,
            // not a queueing promise, and the detail explains why.
            return Err(RpcError::kernel(format!("the run cannot start: {detail}")));
        }
    };
    // The request's persistence and the verdict are both state
    // changes (§3.5): clients watching the project learn of it once,
    // after the decision — never a queued-then-vanished ghost. The
    // emission and the dispatcher wake happen outside the lock.
    super::super::dream_runner::emit_dream_changed(&server, &key).await;
    runner.wake();
    Ok(DreamRunResult { result })
}
