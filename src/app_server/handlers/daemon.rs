//! Daemon-only methods (plan §4.2): pairing, project import/grants,
//! remote listener configuration and process lifecycle. Every method here
//! is Local-only — the dispatch gate rejects them for remote clients.

use crate::app_server::connection::Connection;
use crate::protocol::*;
use std::sync::Arc;

fn daemon(connection: &Connection) -> Result<Arc<crate::daemon::Daemon>, RpcError> {
    connection.server.daemon().cloned().ok_or_else(|| {
        RpcError::server(
            ErrorCode::NotAuthorized,
            "this method requires a daemon server",
        )
    })
}

pub(crate) fn pair_invite(connection: &Connection) -> Result<PairInviteResult, RpcError> {
    Ok(daemon(connection)?.invite())
}

pub(crate) fn pair_status(
    connection: &Connection,
    params: PairInviteIdParams,
) -> Result<PairStatusResult, RpcError> {
    Ok(daemon(connection)?.invite_status(&params.invite_id))
}

pub(crate) fn pair_approve(
    connection: &Connection,
    params: PairInviteIdParams,
) -> Result<PairApproveResult, RpcError> {
    let result = daemon(connection)?.approve(&params.invite_id, params.pending_id.as_deref())?;
    connection.server.catalog_changed();
    Ok(result)
}

pub(crate) fn pair_deny(
    connection: &Connection,
    params: PairInviteIdParams,
) -> Result<PairInviteIdParams, RpcError> {
    daemon(connection)?.deny(&params.invite_id, params.pending_id.as_deref())?;
    Ok(params)
}

pub(crate) fn pair_list(connection: &Connection) -> Result<Vec<PairedDeviceSummary>, RpcError> {
    Ok(daemon(connection)?.devices())
}

pub(crate) fn pair_revoke(
    connection: &Connection,
    params: DeviceIdParams,
) -> Result<DeviceIdParams, RpcError> {
    daemon(connection)?.revoke(&params.device_id)?;
    // The push registration dies with the pairing (plan
    // stop-notifications): a revoked device must never receive another
    // notification, and re-pairing starts from a clean registration.
    if let Some(center) = connection.server.notify_center()
        && let Some(state) = &center.state
        && let Err(error) = state.remove_device(&params.device_id)
    {
        eprintln!("[notify] cannot drop push registration of the revoked device: {error}");
    }
    connection.server.catalog_changed();
    Ok(params)
}

pub(crate) async fn project_import(
    connection: &Connection,
    params: ProjectImportParams,
) -> Result<ImportedProject, RpcError> {
    let result = daemon(connection)?.import_project(&params.cwd).await?;
    connection.server.catalog_changed();
    Ok(result)
}

pub(crate) fn project_grant(
    connection: &Connection,
    params: ProjectGrantParams,
) -> Result<ProjectGrantRecord, RpcError> {
    let result = daemon(connection)?.grant(&params.device_id, &params.project_key)?;
    connection.server.catalog_changed();
    Ok(result)
}

pub(crate) fn project_revoke(
    connection: &Connection,
    params: ProjectGrantParams,
) -> Result<ProjectGrantParams, RpcError> {
    daemon(connection)?.revoke_grant(&params.device_id, &params.project_key)?;
    connection.server.catalog_changed();
    Ok(params)
}

/// `remote/configure` is the single enable path for the loopback listener
/// (plan §3.2). `apply_remote` binds the port first — a busy port fails
/// the call with nothing persisted, so `enabled:true` is never reported
/// for a listener that does not exist.
pub(crate) fn remote_configure(
    connection: &Connection,
    params: RemoteConfigureParams,
) -> Result<RemoteConfigResult, RpcError> {
    let daemon = daemon(connection)?;
    // One admission point: `apply_remote` binds the port before it
    // persists anything — a failed call changes no state and reports
    // the failure (plan §3.2).
    crate::daemon::serve::apply_remote(
        &daemon,
        crate::daemon::RemoteConfig {
            enabled: params.enabled,
            port: params.port,
        },
    )
    .map_err(RpcError::kernel)?;
    let (tailscale_installed, tailscale_status) = daemon.tailscale_probe();
    let config = daemon.remote_config();
    Ok(RemoteConfigResult {
        enabled: config.enabled,
        port: config.port,
        listen_addr: config.enabled.then(|| format!("127.0.0.1:{}", config.port)),
        tailscale_installed,
        tailscale_status,
        // Official Serve proxy: the tailnet root fronts the loopback
        // listener as-is; the phone still dials wss://<host>/ruagent
        // because the daemon serves the WS at that path (plan §3.2).
        tailscale_serve_command: format!(
            "tailscale serve --bg --https=443 http://127.0.0.1:{}",
            config.port
        ),
    })
}

pub(crate) fn access_status(connection: &Connection) -> Result<AccessStatusResult, RpcError> {
    let daemon = daemon(connection)?;
    let (tailscale_installed, tailscale_status) = daemon.tailscale_probe();
    let config = daemon.remote_config();
    let (imported_projects, grants) = daemon.access();
    Ok(AccessStatusResult {
        notify: super::notify::access_notify(connection),
        remote: RemoteConfigResult {
            enabled: config.enabled,
            port: config.port,
            listen_addr: config.enabled.then(|| format!("127.0.0.1:{}", config.port)),
            tailscale_installed,
            tailscale_status,
            tailscale_serve_command: format!(
                "tailscale serve --bg --https=443 http://127.0.0.1:{}",
                config.port
            ),
        },
        devices: daemon.devices(),
        imported_projects,
        grants,
    })
}

pub(crate) fn daemon_status(connection: &Connection) -> Result<DaemonStatusResult, RpcError> {
    let daemon = daemon(connection)?;
    let remote = daemon.remote_config();
    Ok(DaemonStatusResult {
        pid: std::process::id(),
        protocol_version: PROTOCOL_VERSION,
        kernel_version: env!("CARGO_PKG_VERSION").to_owned(),
        build_id: option_env!("RUAGENT_BUILD_ID").map(str::to_owned),
        draining: connection.server.draining(),
        // Observable truth: enabled = a listener is actually bound.
        // `remoteConfigured` stays the persisted wish so the operator
        // sees the difference and can repair it via remote/configure.
        remote_enabled: daemon.remote_listening(),
        remote_port: remote.port,
        hosted_sessions: connection.server.all_visible().len() as u32,
        sock_path: daemon.socket_path.to_string_lossy().into_owned(),
        log_path: daemon.log_path.to_string_lossy().into_owned(),
        exe_path: std::env::current_exe()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default(),
    })
}

/// `daemon/activity` (Local-only, plan nov29-mac-service): the real
/// activity census for the desktop's stop/restart confirmation. Unlike
/// `kernel/status` this uses `server.all()` — sessions still being
/// created are reported as `starting` instead of invisible.
pub(crate) fn daemon_activity(connection: &Connection) -> Result<DaemonActivityResult, RpcError> {
    lifecycle_gate(connection)?;
    let server = &connection.server;
    let sessions: Vec<DaemonActivitySession> = server
        .all()
        .into_iter()
        .map(|hosted| {
            let turn_running = hosted.host.turn_running();
            DaemonActivitySession {
                session_id: hosted.host.session_id().to_owned(),
                project_key: hosted.host.project().key.clone(),
                turn_running,
                // is_running covers Turn|Admin; subtracting the turn
                // leaves exactly the admin operation.
                admin_running: hosted.host.is_running() && !turn_running,
                active_workers: hosted
                    .host
                    .worker_runtime()
                    .active()
                    .into_iter()
                    .map(|address| address.task_id)
                    .collect(),
                pending_questions: hosted.host.pending_questions() as u32,
                starting: !hosted.dispatchable(),
            }
        })
        .collect();
    let active_sessions = sessions
        .iter()
        .filter(|session| {
            session.turn_running
                || session.admin_running
                || !session.active_workers.is_empty()
                || session.pending_questions > 0
        })
        .count() as u32;
    let remote_connections = server
        .connections()
        .iter()
        .filter(|conn| conn.is_remote() && conn.auth().is_some() && !conn.is_dead())
        .count() as u32;
    Ok(DaemonActivityResult {
        sessions,
        remote_connections,
        active_sessions,
    })
}

/// `daemon/shutdown` (Local-only, plan nov29-mac-service): the managed
/// stop. No transactions, no rollback: set the draining fence and let
/// the SIGTERM drain loop (`serve.rs`) do the orderly close. When the
/// daemon is already draining, the repeated call re-raises SIGTERM,
/// which is exactly the drain-retry trigger `wait_for_drain_signal`
/// waits on. forceExit is untouched and remains the separate escape.
/// Lifecycle control is only meaningful — and only permitted — on the
/// daemon's own local UDS. A stdio app-server (no daemon state) or any
/// non-local transport must never reach it: raising a drain against a
/// non-daemon process would be a category error, and the transport gate
/// alone does not cover the server-shape half.
fn lifecycle_gate(connection: &Connection) -> Result<(), RpcError> {
    if connection.server.daemon().is_none() {
        return Err(RpcError::server(
            ErrorCode::NotAuthorized,
            "lifecycle methods exist only on the daemon server",
        ));
    }
    if connection.transport != crate::app_server::connection::Transport::Local {
        return Err(RpcError::server(
            ErrorCode::NotAuthorized,
            "lifecycle methods are local-UDS only",
        ));
    }
    Ok(())
}

/// The target validation for `daemon/shutdown`, used at ADMISSION time
/// in `handle` — a wrong-target request must be refused without changing
/// any state, and only a validated one produces the drain trigger.
pub(crate) fn validate_shutdown_target(connection: &Connection) -> Result<(), RpcError> {
    lifecycle_gate(connection)
}

pub(crate) fn daemon_shutdown(connection: &Connection) -> Result<DaemonShutdownResult, RpcError> {
    lifecycle_gate(connection)?;
    // The drain trigger fired at admission, before this handler ran —
    // never here. This handler only constructs the reply for dispatch
    // paths that bypass admission (none today); the status mirrors the
    // live flag, since the admission snapshot is not available here.
    let already = connection.server.draining();
    Ok(DaemonShutdownResult {
        status: if already {
            crate::protocol::DaemonShutdownStatus::AlreadyDraining
        } else {
            crate::protocol::DaemonShutdownStatus::Draining
        },
    })
}

/// `daemon/forceExit` (Local-only, plan §9.3): single-shot process exit.
/// The accepted call starts an independent ≈10s deadline thread and a
/// best-effort task that drains admission, stops every host without
/// waiting, and kills verified workers — then `process::exit`. No session
/// marker is written; recovery reads the locks and events that remain.
pub(crate) fn daemon_force_exit(
    connection: &Connection,
) -> Result<DaemonForceExitResult, RpcError> {
    let daemon = daemon(connection)?;
    if daemon
        .force_started
        .swap(true, std::sync::atomic::Ordering::AcqRel)
    {
        return Ok(DaemonForceExitResult {
            status: crate::protocol::DaemonForceExitStatus::AlreadyStarted,
        });
    }
    let server = connection.server.clone();
    // The deadline is independent of anything the best-effort task may
    // block on (plan §9.3).
    std::thread::Builder::new()
        .name("daemon-force-deadline".into())
        .spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(10));
            std::process::exit(0);
        })
        .map_err(RpcError::kernel)?;
    std::thread::Builder::new()
        .name("daemon-force-exit".into())
        .spawn(move || {
            server.set_draining();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            for hosted in server.all() {
                let _ = hosted.host.stop(crate::stop_gate::StopCause::GracefulExit);
            }
            for hosted in server.all() {
                hosted.host.kill_workers_best_effort(deadline);
            }
            std::process::exit(0);
        })
        .map_err(RpcError::kernel)?;
    Ok(DaemonForceExitResult {
        status: crate::protocol::DaemonForceExitStatus::Started,
    })
}
