//! The daemon's run loop: single-instance lock, UDS listener, optional
//! loopback WebSocket listener, SIGTERM drain and LaunchAgent plist text.

use crate::app_server::connection::{Connection, Transport, serve_conn};
use crate::app_server::server::Server;
use crate::app_server::stdio::Frame;
use crate::daemon::{Daemon, PersistOutcome};
use crate::project::RuagentPaths;
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

const NDJSON_LIMIT: usize = 64 * 1024 * 1024;
const WS_UNAUTH_LIMIT: usize = 16 * 1024;
const WS_AUTH_LIMIT: usize = 1024 * 1024;
const UNAUTH_REMOTE_LIMIT: usize = 16;

/// `daemon.lock` guards one live daemon per data directory. `try_lock`
/// uses the same semantics as session locks (plan §9.1).
fn acquire_instance_lock(dir: &std::path::Path) -> io::Result<std::fs::File> {
    let path = dir.join("daemon.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&path)?;
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::WouldBlock,
            "another ruagent daemon holds daemon.lock in this data directory",
        ),
        std::fs::TryLockError::Error(error) => error,
    })?;
    Ok(file)
}

/// The plist `ruagent daemon --install-agent` prints; the user runs the
/// `launchctl` commands themselves (plan §9.1). RunAtLoad only — no
/// KeepAlive, so nothing resurrects a force-exited daemon.
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// The daemon's log directory as `RUAGENT_HOME` would resolve it —
/// honored so the printed plist matches the daemon it would run.
fn agent_log_dir() -> String {
    std::env::var("RUAGENT_HOME")
        .map(|root| format!("{root}/daemon"))
        .unwrap_or_else(|_| {
            format!(
                "{}/.ruagent/daemon",
                std::env::var("HOME").unwrap_or_else(|_| "~".to_owned())
            )
        })
}

fn agent_plist() -> String {
    let exe = std::env::current_exe()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "ruagent".to_owned());
    let log_dir = agent_log_dir();
    // launchd does NOT inherit the caller's environment: a custom
    // RUAGENT_HOME must be an explicit EnvironmentVariables entry or
    // the launched daemon resolves the default home while the plist
    // logs under the custom one.
    let ruagent_home = std::env::var("RUAGENT_HOME").ok();
    let env_block = ruagent_home
        .map(|home| {
            format!(
                "    <key>EnvironmentVariables</key>\n    <dict>\n        <key>RUAGENT_HOME</key>\n        <string>{}</string>\n    </dict>\n",
                xml_escape(&home)
            )
        })
        .unwrap_or_default();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>ru.agent.daemon</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>daemon</string>
    </array>
{}    <key>RunAtLoad</key>
    <true/>
    <key>StandardOutPath</key>
    <string>{}/daemon.log</string>
    <key>StandardErrorPath</key>
    <string>{}/daemon.log</string>
</dict>
</plist>
"#,
        xml_escape(&exe),
        env_block,
        xml_escape(&log_dir),
        xml_escape(&log_dir)
    )
}

pub(crate) fn print_agent() {
    print!("{}", agent_plist());
    eprintln!();
    eprintln!("Install: save the plist above to ~/Library/LaunchAgents/ru.agent.daemon.plist,");
    eprintln!("create the daemon log directory (the path the plist logs to), then bootstrap:");
    // Single-quote the path so spaces/specials in a custom
    // RUAGENT_HOME survive the user's shell paste.
    eprintln!("  mkdir -p '{}'", agent_log_dir().replace('\'', "'\\''"));
    eprintln!("  launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/ru.agent.daemon.plist");
    eprintln!("Reload after a stop:");
    eprintln!("  launchctl kickstart -k gui/$(id -u)/ru.agent.daemon");
}

pub(crate) fn log_line(daemon: &Daemon, line: &str) {
    let stamped = format!(
        "{} {line}\n",
        chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f")
    );
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&daemon.log_path)
    {
        let _ = file.write_all(stamped.as_bytes());
    }
    eprint!("[daemon] {stamped}");
}

/// A managed-launch failure is reported where launchd does not swallow
/// it: stderr AND a fixed last-error file the shell can read back (the
/// daemon directory may not exist yet, e.g. corrupt prefs before home
/// resolution). Best effort — the exit code is the real signal.
fn record_managed_failure(message: &str) {
    eprintln!("[daemon] managed launch refused: {message}");
    if let Ok(prefs) = crate::daemon::managed::prefs_path()
        && let Some(dir) = prefs.parent()
        && std::fs::create_dir_all(dir).is_ok()
    {
        let _ = std::fs::write(
            dir.join("managed-last-error.log"),
            format!(
                "{} {message}\n",
                chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f")
            ),
        );
    }
}

/// `ruagent daemon --managed` pre-runtime gate (plan nov29-mac-service).
/// Runs in `main` BEFORE the tokio runtime exists, so pinning the resolved
/// home into `RUAGENT_HOME` — the only way `RuagentPaths::discover` can
/// follow it — is single-threaded and sound. Gate order: prefs (corrupt →
/// refuse) → home (conflict → refuse) → daemon dir (create/0700, failure →
/// refuse) → flock probe (only WouldBlock authorizes an explicit start) →
/// login gate. The bare CLI never reaches this; every later read of the
/// home (hosts, workers, locks) goes through the same `discover`.
pub(crate) fn managed_preflight() -> io::Result<ManagedEntry> {
    use crate::daemon::managed::{
        PrefsRead, StartGate, ensure_daemon_dir, probe_start_lock, read_prefs, resolve_home,
    };
    let prefs = match read_prefs()? {
        PrefsRead::Absent(prefs) | PrefsRead::Present(prefs) => prefs,
        PrefsRead::Corrupt(detail) => {
            record_managed_failure(&format!(
                "managed prefs corrupt, refusing to start: {detail}"
            ));
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "managed prefs corrupt",
            ));
        }
    };
    let home = match resolve_home(&prefs) {
        Ok(home) => home,
        Err(error) => {
            record_managed_failure(&format!("home resolution refused: {error}"));
            return Err(error);
        }
    };
    let dir = match ensure_daemon_dir(&home.root) {
        Ok(dir) => dir,
        Err(error) => {
            record_managed_failure(&format!("daemon directory setup failed: {error}"));
            return Err(error);
        }
    };
    match probe_start_lock(&dir) {
        Ok(StartGate::ExplicitStart) => {}
        Ok(StartGate::LoginBoot) => {
            if !prefs.launch_at_login {
                if let Ok(file) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join("daemon.log"))
                {
                    use std::io::Write as _;
                    let mut file = file;
                    let _ = writeln!(
                        file,
                        "{} login launch skipped: launchAtLogin is off",
                        chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f")
                    );
                }
                return Ok(ManagedEntry::Declined);
            }
        }
        Err(error) => {
            record_managed_failure(&format!("start-lock probe failed: {error}"));
            return Err(error);
        }
    }
    // Single-threaded here: pinning the launchd-inherited empty
    // environment to the resolved home is the whole point of the gate.
    unsafe { std::env::set_var("RUAGENT_HOME", &home.root) };
    Ok(ManagedEntry::Authorized)
}

pub enum ManagedEntry {
    Authorized,
    /// Login gate declined: a clean exit, not an error.
    Declined,
}

/// Public pre-runtime entries for `main` (plan nov29-mac-service): the
/// managed gate runs before the tokio runtime exists.
pub fn daemon_managed_preflight() -> io::Result<ManagedEntry> {
    managed_preflight()
}

/// PATH repair failed pre-runtime: the refusal is recorded where it is
/// visible without touching any DATA directory — stderr (launchd captures
/// it) plus the fixed last-error file for the managed entry.
pub fn daemon_path_repair_failed(detail: &str, managed: bool) {
    if managed {
        record_managed_failure(&format!("PATH repair failed: {detail}"));
    } else {
        eprintln!("[daemon] not started: PATH repair failed: {detail}");
    }
}

/// `ruagent daemon [--install-agent] [--managed]`. The `--managed` gate
/// already ran pre-runtime (`managed_preflight` in `main`) and either
/// pinned RUAGENT_HOME or declined the launch; here both entries resolve
/// the home through the SAME `RuagentPaths::discover` — hosts, workers,
/// locks all read that one home.
pub(crate) async fn run(args: &[String]) -> io::Result<()> {
    match args {
        [] => {}
        [flag] if flag == "--install-agent" => {
            print_agent();
            return Ok(());
        }
        [flag] if flag == "--managed" => {}
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "usage: ruagent daemon [--install-agent] [--managed]",
            ));
        }
    }
    let paths = RuagentPaths::discover()?;
    let dir = {
        let dir = paths.root().join("daemon");
        std::fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // The daemon dir holds tokens; a permission failure refuses
            // startup rather than running world-readable (plan §3.2).
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).map_err(
                |error| {
                    io::Error::other(format!(
                        "cannot restrict {} to 0700: {error}",
                        dir.display()
                    ))
                },
            )?;
        }
        dir
    };
    let daemon = Daemon::load(dir)?;
    // Held for the process lifetime; a second daemon exits here.
    let _instance_lock = acquire_instance_lock(&daemon.dir)?;
    log_line(
        &daemon,
        &format!(
            "starting daemon (pid {}, protocol {})",
            std::process::id(),
            crate::protocol::PROTOCOL_VERSION
        ),
    );

    // Crash-window leftovers of the worker-activity lookback (design
    // §6): generations are unlinked at creation, so the only files that
    // can ever exist by name are the empty UUID files of a create-
    // unlink window cut short by a crash. The sweep removes exactly
    // those — no session or owner probing at all, because a removal
    // during a concurrent creation performs the creator's own unlink
    // harmlessly early and nothing ever uses these names again. Off
    // the runtime worker because it is disk IO.
    let sweep_paths = paths.clone();
    let sweep = tokio::task::spawn_blocking(move || {
        crate::worker::lookback::cache::sweep_crash_leftovers(&sweep_paths)
    })
    .await
    .map_err(|error| io::Error::other(format!("lookback cache sweep: {error}")))?;
    match sweep {
        Ok(report) => log_line(
            &daemon,
            &format!(
                "activity cache sweep: {} leftovers removed, {} foreign entries skipped",
                report.removed, report.skipped
            ),
        ),
        Err(error) => log_line(
            &daemon,
            &format!("activity cache sweep failed, caches left in place: {error}"),
        ),
    }

    let server = Arc::new(Server::with_daemon(paths.clone(), daemon.clone()));
    daemon.bind_server(&server);
    // Sessions saved before the last-message index existed get it once, in
    // the background: lists show their legacy time until the pass ends,
    // then `catalog/changed` delivers the corrected times. Failures are
    // logged per session and never stop the daemon.
    {
        let index_server = server.clone();
        let log_daemon = daemon.clone();
        tokio::spawn(async move {
            if let Err(error) = index_server
                .run_message_index(|line| log_line(&log_daemon, line))
                .await
            {
                log_line(
                    &log_daemon,
                    &format!("last-message backfill failed: {error}"),
                );
            }
        });
    }
    // Terminal-state notifications (plan stop-notifications): classifier
    // plus fan-out. Delivery narrows honestly (corrupt state file, CLI
    // install, missing APNs key) instead of failing the daemon; nothing
    // about tokens or keys is ever logged.
    {
        let grants_daemon = daemon.clone();
        let log_daemon = daemon.clone();
        let live_server = server.clone();
        let center = crate::notify::deliver::start(
            paths.root(),
            Box::new(move |device_id: &str| grants_daemon.granted_projects(device_id)),
            Box::new(move |notice, route| live_server.notify_event(notice, route)),
            Box::new(move |line: &str| log_line(&log_daemon, line)),
        );
        server.install_notify(center);
    }
    // The dreaming runner (§3.2/§3.4): restart reconciliation first,
    // then the pending scans and the periodic checks — one global run
    // slot inside the daemon.
    crate::app_server::dream_runner::start(&server);

    // Signal handling is installed BEFORE any client can connect: the
    // forwarder turns SIGTERM/SIGINT into the same internal drain trigger
    // `daemon/shutdown` uses. A shutdown that arrives at the first instant
    // of availability therefore can never hit an unhandled default action.
    {
        let server = server.clone();
        tokio::spawn(async move {
            signal_forwarder(server).await;
        });
    }

    // UDS listener: remove a stale socket left by a dead daemon, then serve
    // every connection as a Local transport.
    let socket = daemon.socket_path.clone();
    let _ = std::fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket)
        .map_err(|error| io::Error::other(format!("cannot bind {}: {error}", socket.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).map_err(
            |error| {
                io::Error::other(format!(
                    "cannot restrict {} to 0600: {error}",
                    socket.display()
                ))
            },
        )?;
    }
    // One-shot readiness, written through the same channel every daemon
    // message uses (the log file AND stderr): a supervisor or test can
    // wait for exactly one fact — the UDS listener is bound and the
    // accept loop is being entered — instead of probing the socket file
    // or racing a connect. It is not a protocol surface.
    log_line(
        &daemon,
        &format!("unix listener ready on {}", socket.display()),
    );
    let uds_server = server.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let server = uds_server.clone();
                    tokio::spawn(async move {
                        serve_uds(server, stream).await;
                    });
                }
                Err(error) => {
                    eprintln!("[daemon] unix accept failed: {error}");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
    });

    let desired_remote = daemon.remote_config();
    if let Err(error) = apply_remote(&daemon, desired_remote) {
        // The persisted remote config may predate this run; a bind
        // failure is logged (the daemon still serves UDS) — the next
        // successful `remote/configure` re-binds.
        log_line(&daemon, &format!("remote listener not started: {error}"));
    }

    // The drain loop is driven by the internal trigger (plan §9.4): the
    // signal forwarder and `daemon/shutdown` feed the same notify. First
    // trigger drains; a failed drain stays up in draining state (new work
    // refused, `daemon/forceExit` still the guaranteed escape) and every
    // further trigger retries — no transactions, no epochs.
    server.drain_signaled().await;
    log_line(&daemon, "drain requested; draining");
    server.set_draining();
    loop {
        let failures = drain_and_close(&server).await;
        if failures == 0 {
            break;
        }
        log_line(
            &daemon,
            &format!(
                "{failures} session(s) did not close cleanly; staying up in draining state — retry close, or forceExit"
            ),
        );
        server.drain_signaled().await;
        log_line(&daemon, "retrying the drain");
    }
    // Bounded flush of everything the notification pipeline still owes:
    // the last terminal facts of the drained sessions must not be
    // abandoned on the floor of a NORMAL exit. Order matters (Codex
    // errata round 4): first the classifier FIFO barrier — proving every
    // published fact was consumed by the fan-out — then the fan-out
    // flush, which counts BOTH in-flight pushes and the serial poster
    // queue. One shared deadline across both phases: slow posters share
    // the budget with APNs retries instead of doubling it. The producers
    // are long since quiet (every session closed), so the event pipeline
    // itself is never blocked by any of this; a timeout is reported
    // honestly into the daemon's real log instead of silently dropping.
    if let Some(center) = server.notify_center() {
        let deadline = std::time::Duration::from_secs(15);
        let start = std::time::Instant::now();
        // Phase 1: the classifier queue drains in publish order.
        let barrier = center.notifier.barrier();
        let barrier_ok = tokio::time::timeout(deadline, barrier).await;
        if barrier_ok.is_err() {
            log_line(
                &daemon,
                "notification classifier queue did not drain before the exit deadline; the last notifications may be missing",
            );
        }
        // Phase 2: whatever the fan-out already dispatched finishes,
        // within the REMAINING budget.
        if let Some(fanout) = &center.fanout {
            let remaining = deadline.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                log_line(
                    &daemon,
                    "notification exit deadline exhausted by the classifier barrier; deliveries may be missing",
                );
            } else {
                let flushed = fanout.flush(remaining).await;
                if !flushed {
                    log_line(
                        &daemon,
                        "notification pushes still in flight at exit deadline; the last notifications may be missing",
                    );
                }
            }
        }
    }
    log_line(&daemon, "all sessions closed; exiting");
    Ok(())
}

/// Forwards process signals into the internal drain trigger. Installed
/// before the listener serves, so a drain request can never hit the
/// default terminate action; runaway registration failure only stops
/// forwarding, never the drain path itself.
#[cfg(unix)]
async fn signal_forwarder(server: Arc<Server>) {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut terminate), Ok(mut interrupt)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        eprintln!("[daemon] signal handler registration failed; signals will not drain");
        return;
    };
    loop {
        tokio::select! {
            _ = terminate.recv() => {},
            _ = interrupt.recv() => {},
        }
        server.trigger_drain();
    }
}

#[cfg(not(unix))]
async fn signal_forwarder(server: Arc<Server>) {
    loop {
        let _ = tokio::signal::ctrl_c().await;
        server.trigger_drain();
    }
}

/// A UDS connection: async NDJSON reader + writer tasks over tokio, same
/// `Frame` pipeline as stdio.
async fn serve_uds(server: Arc<Server>, stream: tokio::net::UnixStream) {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::with_capacity(64 * 1024, reader);
    let (frames, frame_rx) = mpsc::channel::<Frame>(64);
    let (outbound, mut out_rx) = mpsc::channel::<Vec<u8>>(128);
    let connection = Connection::new(server, Transport::Local, outbound);
    let reader_conn = connection.clone();
    let reader_task = tokio::spawn(async move {
        let mut length = 0usize;
        let mut line = Vec::new();
        // Register dead-interest before the loop so a mark_dead between
        // iterations is still observed; `enable()` re-arms each round.
        let mut dead = std::pin::pin!(reader_conn.dead_notify.notified());
        dead.as_mut().enable();
        if reader_conn.is_dead() {
            return;
        }
        loop {
            let available = tokio::select! {
                result = reader.fill_buf() => match result {
                    Ok(available) => available,
                    Err(error) => {
                        eprintln!("[daemon] unix read failed: {error}");
                        reader_conn.mark_dead();
                        return;
                    }
                },
                _ = &mut dead => return,
            };
            dead.as_mut().enable();
            if reader_conn.is_dead() {
                return;
            }
            if available.is_empty() {
                if length > 0 {
                    let _ = frames
                        .send(if length > NDJSON_LIMIT {
                            Frame::Oversized(length)
                        } else {
                            Frame::Line(line)
                        })
                        .await;
                }
                return;
            }
            let (chunk, done) = match available.iter().position(|byte| *byte == b'\n') {
                Some(end) => (&available[..end], Some(end + 1)),
                None => (available, None),
            };
            length += chunk.len();
            if length <= NDJSON_LIMIT {
                line.extend_from_slice(chunk);
            } else {
                line = Vec::new();
            }
            let consumed = done.unwrap_or(available.len());
            reader.consume(consumed);
            if done.is_some() {
                if length > 0
                    && frames
                        .send(if length > NDJSON_LIMIT {
                            Frame::Oversized(length)
                        } else {
                            Frame::Line(std::mem::take(&mut line))
                        })
                        .await
                        .is_err()
                {
                    return;
                }
                length = 0;
            }
        }
    });
    let writer_conn = connection.clone();
    let writer_task = tokio::spawn(async move {
        let mut dead = std::pin::pin!(writer_conn.dead_notify.notified());
        dead.as_mut().enable();
        if writer_conn.is_dead() {
            return;
        }
        loop {
            tokio::select! {
                frame = out_rx.recv() => {
                    let Some(mut frame) = frame else { return };
                    dead.as_mut().enable();
                    writer_conn.outbound_sent(frame.len());
                    // A revoke/overflow that raced the dequeue still must
                    // not leave the socket: queued-after-death output
                    // stays unsent (plan §4.3).
                    if writer_conn.is_dead() {
                        return;
                    }
                    frame.push(b'\n');
                    // A blocked write must not pin the connection: dead
                    // interrupts the send; a write failure marks dead so
                    // the reader/pump unwind instead of waiting on a
                    // dead socket.
                    let failed = tokio::select! {
                        result = async {
                            match writer.write_all(&frame).await {
                                Ok(()) => writer.flush().await,
                                Err(error) => Err(error),
                            }
                        } => result.is_err(),
                        _ = &mut dead => true,
                    };
                    if failed {
                        writer_conn.mark_dead();
                        return;
                    }
                }
                _ = &mut dead => return,
            }
        }
    });
    let _ = serve_conn(connection, frame_rx).await;
    reader_task.abort();
    writer_task.abort();
}

/// Stops the current remote listener and every connection it ever
/// accepted (M4 §5.2): the task slot is taken, its lifetime token is
/// revoked FIRST — an in-flight upgrade queued on the dead listener
/// registers a connection that is dead at birth — then the accept task
/// is aborted and every registered remote connection is marked dead.
/// Both `apply_remote` branches share this exact sequence; the
/// revoke-before-abort ordering is the invariant (plan §3.2).
fn stop_remote_listener(daemon: &Daemon) {
    if let Some((task, alive)) = daemon
        .remote_task
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        alive.store(false, Ordering::Release);
        task.abort();
    }
    if let Some(server) = daemon.server() {
        for connection in server.connections() {
            if connection.is_remote() {
                connection.mark_dead();
            }
        }
    }
}

/// (Re)applies a desired `remote.enabled`/`remote.port` (plan §3.2):
/// enabling binds the port FIRST — a busy or invalid port fails the call
/// before any state changes, so `enabled:true` is never persisted or
/// reported for a listener that does not exist. Disabling persists first,
/// then drops the accept task and every remote connection that is still
/// alive from the previous listener.
pub(crate) fn apply_remote(
    daemon: &Arc<Daemon>,
    desired: crate::daemon::RemoteConfig,
) -> io::Result<()> {
    // One admission interval for the whole bind→persist→swap→store
    // sequence: concurrent `remote/configure` calls serialize here so a
    // later request can never resurrect a listener an earlier disable
    // already killed, or leak a second bind on the same port.
    let _admission = daemon
        .remote_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(server) = daemon.server() else {
        return Err(io::Error::other(
            "remote enabled before the server was bound",
        ));
    };
    if desired.enabled {
        if desired.port == 0 {
            return Err(io::Error::other(
                "remote port 0 is not a connectable address; pass an explicit port",
            ));
        }
        let current = daemon.remote_config();
        let live = daemon
            .remote_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|(task, _)| !task.is_finished());
        // Same config already live → success with NO disk write at all
        // (re-persisting was an invented "refresh mtime" semantic — the
        // plan never asked for it) and without disturbing connections.
        if current == desired && live {
            return Ok(());
        }
        let address = std::net::SocketAddr::from(([127, 0, 0, 1], desired.port));
        let listener = std::net::TcpListener::bind(address).map_err(|error| {
            io::Error::other(format!("bind 127.0.0.1:{} failed: {error}", desired.port))
        })?;
        listener
            .set_nonblocking(true)
            .map_err(|error| io::Error::other(format!("listener setup: {error}")))?;
        let listener = tokio::net::TcpListener::from_std(listener)
            .map_err(|error| io::Error::other(format!("listener setup: {error}")))?;
        // Bound: commit the config, then swap the listener task.
        let port = desired.port;
        // A committed-but-unsynced persist STILL applies the runtime —
        // the config reached disk; only the durability warning rides
        // back to the caller after the swap completes.
        let committed_warning = match daemon.set_remote_outcome(desired) {
            Ok(()) => None,
            Err(PersistOutcome::Committed(error)) => Some(error),
            Err(PersistOutcome::Failed(error)) => {
                return Err(io::Error::other(format!(
                    "persist remote config failed: {error}"
                )));
            }
        };
        // Kill the old listener AND its registered remote connections
        // before the new one accepts. Revoking the lifetime token makes
        // an in-flight upgrade queued on the dead listener register a
        // connection that is dead at birth — it can never slip past the
        // swap (plan §3.2).
        stop_remote_listener(daemon);
        log_line(
            daemon,
            &format!("remote WebSocket listener on 127.0.0.1:{port}"),
        );
        // The listener's lifetime token: `apply_remote` kills it on
        // disable/port-change BEFORE swapping the task, so an upgrade
        // that was already queued inside the dead listener registers a
        // connection that is dead at birth — it can never outlive the
        // listener it came from (plan §3.2).
        let alive = std::sync::Arc::new(AtomicBool::new(true));
        let app_alive = alive.clone();
        let task = tokio::spawn(async move {
            let app =
                axum::Router::new()
                    .route(
                        "/ruagent",
                        axum::routing::get(
                            |upgrade: axum::extract::WebSocketUpgrade,
                             state: axum::extract::State<(
                                Arc<Server>,
                                std::sync::Arc<AtomicBool>,
                            )>| async move {
                                // Resource bounds (plan §3.2), stated
                                // honestly: the transport caps ANY frame and
                                // the reassembled message at 1 MiB — frames
                                // can't fragment past that.
                                // The 16 KiB unauthenticated bound is
                                // protocol-layer (serve_conn measures each
                                // complete text message before dispatch and
                                // kills the socket on the first oversized
                                // one): a hostile pre-auth connection can
                                // make us buffer ≤1 MiB exactly once, not
                                // per message.
                                let server = state.0.0.clone();
                                let alive = state.0.1.clone();
                                upgrade
                                    .max_frame_size(WS_AUTH_LIMIT)
                                    .max_message_size(WS_AUTH_LIMIT)
                                    .on_upgrade(move |socket| serve_ws(server, socket, alive))
                            },
                        ),
                    )
                    .with_state((server, app_alive));
            if let Err(error) = axum::serve(listener, app).await {
                eprintln!("[daemon] remote listener stopped: {error}");
            }
        });
        *daemon
            .remote_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((task, alive));
        return match committed_warning {
            // Runtime applied; report the truth — the caller sees the
            // warning, the listener is live.
            Some(error) => Err(io::Error::other(format!(
                "remote enabled and committed to disk, but commit confirmation failed: {error}"
            ))),
            None => Ok(()),
        };
    }
    // Disabled: persist the off state, then stop accepting and drop
    // every remote connection the old listener still had — including
    // upgrades it queued before aborting. Committed-but-unsynced still
    // kills the listener (disk shows disabled; a live listener would
    // contradict it).
    let committed_warning = match daemon.set_remote_outcome(desired) {
        Ok(()) => None,
        Err(PersistOutcome::Committed(error)) => Some(error),
        Err(PersistOutcome::Failed(error)) => {
            return Err(io::Error::other(format!(
                "persist remote config failed: {error}"
            )));
        }
    };
    stop_remote_listener(daemon);
    match committed_warning {
        Some(error) => Err(io::Error::other(format!(
            "remote disabled and committed to disk, but commit confirmation failed: {error}"
        ))),
        None => Ok(()),
    }
}

/// Unauthenticated remote connections in flight (plan §3.2).
static UNAUTH_REMOTE: AtomicUsize = AtomicUsize::new(0);

/// A remote WebSocket: one text message = one JSON-RPC object. Limits:
/// 16 KiB unauthenticated / 1 MiB authenticated inbound messages, ≤16
/// unauthenticated connections total (plan §3.2).
async fn serve_ws(
    server: Arc<Server>,
    socket: axum::extract::ws::WebSocket,
    alive: std::sync::Arc<AtomicBool>,
) {
    use axum::extract::ws::Message;
    use futures_util::{SinkExt, StreamExt};
    let (mut sink, mut stream) = socket.split();
    let (frames, frame_rx) = mpsc::channel::<Frame>(64);
    let (outbound, mut out_rx) = mpsc::channel::<Vec<u8>>(128);
    let connection = Connection::new(server, Transport::Remote, outbound);
    // A delayed upgrade from a disabled/replaced listener: the token
    // was revoked before the swap — this connection is dead at birth,
    // never counted and never able to serve requests.
    if !alive.load(Ordering::Acquire) {
        connection.mark_dead();
        connection.server.unregister_connection(connection.id);
        return;
    }

    // Take the unauth slot BEFORE touching anything else. A new
    // Connection is always unauthenticated, so this is unconditional;
    // the guard releases the slot exactly once — on the first
    // `release()` call — whether the cause is authentication or EOF.
    // No spawned watcher: the release sites are deterministic (serve_ws
    // teardown + the auth fast-path below + the loop-exit).
    let count = UNAUTH_REMOTE.fetch_add(1, Ordering::AcqRel) + 1;
    if count > UNAUTH_REMOTE_LIMIT {
        UNAUTH_REMOTE.fetch_sub(1, Ordering::AcqRel);
        connection.mark_dead();
        connection.server.unregister_connection(connection.id);
        return;
    }
    // Exactly-once slot release shared by the auth path (a one-shot
    // hook `set_auth` invokes — no watcher task, no notify-before-wait
    // race) and the EOF/teardown path below. CAS makes the first call
    // win; a socket that never authenticates still releases here.
    let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release_slot = {
        let released = released.clone();
        move || {
            if !released.swap(true, Ordering::AcqRel) {
                UNAUTH_REMOTE.fetch_sub(1, Ordering::AcqRel);
            }
        }
    };
    {
        let release_slot = release_slot.clone();
        *connection
            .on_auth_once
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(release_slot));
    }
    // Auth can't race ahead of the hook: a brand-new connection has no
    // auth until serve_conn dispatches its initialize.
    debug_assert!(connection.auth().is_none());

    let reader_conn = connection.clone();
    let reader_task = tokio::spawn(async move {
        // Register interest BEFORE the loop: a mark_dead that lands
        // between two iterations is still observed — `notified()`
        // created outside select polls registers eagerly.
        let mut dead = std::pin::pin!(reader_conn.dead_notify.notified());
        dead.as_mut().enable();
        if reader_conn.is_dead() {
            return;
        }
        loop {
            let message = tokio::select! {
                message = stream.next() => match message {
                    Some(message) => message,
                    None => return,
                },
                _ = &mut dead => return,
            };
            // Re-arm for the next iteration before handling the message.
            dead.as_mut().enable();
            if reader_conn.is_dead() {
                return;
            }
            match message {
                Ok(Message::Text(text)) => {
                    let bytes = text.as_bytes().to_vec();
                    let limit = if reader_conn.auth().is_some() {
                        WS_AUTH_LIMIT
                    } else {
                        WS_UNAUTH_LIMIT
                    };
                    let frame = if bytes.len() > limit {
                        Frame::Oversized(bytes.len())
                    } else {
                        Frame::Line(bytes)
                    };
                    if frames.send(frame).await.is_err() {
                        return;
                    }
                }
                // The protocol is JSON text frames only; binary is a
                // protocol violation, not a byte-limit bypass (plan §3.2).
                Ok(Message::Binary(_)) => {
                    reader_conn
                        .fail_protocol("binary frames are not part of the protocol")
                        .await;
                    return;
                }
                Ok(Message::Ping(_) | Message::Pong(_)) => {}
                Ok(Message::Close(_)) | Err(_) => return,
            }
        }
    });
    let writer_conn = connection.clone();
    let writer_task = tokio::spawn(async move {
        let mut dead = std::pin::pin!(writer_conn.dead_notify.notified());
        dead.as_mut().enable();
        if writer_conn.is_dead() {
            return;
        }
        loop {
            tokio::select! {
                frame = out_rx.recv() => {
                    let Some(frame) = frame else { return };
                    dead.as_mut().enable();
                    writer_conn.outbound_sent(frame.len());
                    if writer_conn.is_dead() {
                        return;
                    }
                    let text = match String::from_utf8(frame) {
                        Ok(text) => text,
                        Err(_) => return,
                    };
                    // A dead socket never accepts more sends; the write
                    // itself races `dead` so a blocked sink can never pin
                    // the task, and a write failure marks dead so the
                    // reader/pump also unwind.
                    let failed = tokio::select! {
                        result = sink.send(Message::Text(text.into())) => result.is_err(),
                        _ = &mut dead => true,
                    };
                    if writer_conn.is_dead() || failed {
                        writer_conn.mark_dead();
                        return;
                    }
                }
                _ = &mut dead => return,
            }
        }
    });
    let _ = serve_conn(connection.clone(), frame_rx).await;
    // Exactly-once slot release: authenticated connections released
    // inside serve_conn's auth transition; a socket that died still
    // pending releases here.
    release_slot();
    reader_task.abort();
    writer_task.abort();
}

/// SIGTERM drain (plan §9.4): `opening` covers in-flight create/open while
/// a hosted snapshot is taken, then every session runs its close
/// coordinator concurrently — daemon-owned, never gated by a client.
/// Returns the number of sessions whose close failed so the exit log
/// reports the truth instead of "all closed".
pub(crate) async fn drain_and_close(server: &Arc<Server>) -> usize {
    let hosted = {
        let _opening = server.opening.lock().await;
        server.all()
    };
    let mut tasks = tokio::task::JoinSet::new();
    for hosted in hosted {
        tasks.spawn(crate::app_server::handlers::sessions::coordinated_close(
            server.clone(),
            hosted,
            true, // cancel_workers: a drain stops turns, it doesn't refuse
        ));
    }
    // Inner close results are not swallowed: a failed close is logged
    // per session before the process exits — the error detail reaches
    // the daemon log instead of vanishing behind "close task failed".
    let mut failures = 0usize;
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                failures += 1;
                eprintln!(
                    "[daemon] session close failed during drain: {}",
                    error.message
                );
            }
            Err(error) => {
                failures += 1;
                eprintln!("[daemon] close task failed: {error}");
            }
        }
    }
    if failures > 0 {
        eprintln!("[daemon] {failures} session(s) did not close cleanly during drain");
    }
    failures
}
